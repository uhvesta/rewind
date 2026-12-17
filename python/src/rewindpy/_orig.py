"""Captured original unpatched stdlib primitives for scheduler/runtime internal use."""

from __future__ import annotations

import asyncio as _asyncio
import asyncio.base_events as _asyncio_base_events
import asyncio.futures as _asyncio_futures
import asyncio.locks as _asyncio_locks
import asyncio.queues as _asyncio_queues
import asyncio.runners as _asyncio_runners
import asyncio.selector_events as _asyncio_selector_events
import asyncio.tasks as _asyncio_tasks
import builtins as _builtins
import concurrent.futures
import concurrent.futures._base
import concurrent.futures.thread
import datetime as _datetime
import glob as _glob
import io as _io
import multiprocessing.connection as _mp_connection
import multiprocessing.pool as _mp_pool
import multiprocessing.process as _mp_process
import multiprocessing.queues as _mp_queues
import multiprocessing.resource_tracker as _mp_resource_tracker
import multiprocessing.util as _mp_util
import os as _os
import pathlib as _pathlib
import queue as _queue
import random as _random
import secrets as _secrets
import select as _select
import selectors as _selectors
import socket as _socket
import subprocess as _subprocess
import sys as _sys
import _thread as _raw_thread
import concurrent.futures.process as _cf_process
import ssl as _ssl
from typing import Any

try:
    import _queue as _c_queue
except ImportError:
    _c_queue = None
try:
    import sqlite3 as _sqlite3
except ImportError:
    _sqlite3 = None
import threading as _threading
import time as _time
import uuid as _uuid
import weakref as _weakref

# BlockBuster thread-local suspension helpers
def _bb_suspend() -> tuple[Any, bool] | None:
    mod = _sys.modules.get("blockbuster.blockbuster")
    if mod is None:
        return None
    skip = getattr(mod, "_skip", None)
    if skip is None:
        return None
    prev = bool(getattr(skip, "value", False))
    skip.value = True
    return (skip, prev)


def _bb_restore(token: tuple[Any, bool] | None) -> None:
    if token is not None:
        token[0].value = token[1]


class _SuspendBlockBuster:
    __slots__ = ("_token",)

    def __init__(self) -> None:
        self._token: tuple[Any, bool] | None = None

    def __enter__(self) -> None:
        self._token = _bb_suspend()

    def __exit__(self, exc_type: Any, exc_val: Any, exc_tb: Any) -> None:
        _bb_restore(self._token)
        self._token = None


def suspend_blockbuster() -> _SuspendBlockBuster:
    return _SuspendBlockBuster()


# Original threading primitives
orig_Thread = _threading.Thread
orig_Thread_start = _threading.Thread.start
orig_Thread_join = _threading.Thread.join
orig_Thread_is_alive = _threading.Thread.is_alive
orig_Timer = _threading.Timer
orig_raw_RLock = getattr(_raw_thread, "RLock", None)
orig_c_SimpleQueue = getattr(_c_queue, "SimpleQueue", None)
orig_sqlite3_connect = getattr(_sqlite3, "connect", None)
orig_ssl_methods = {
    name: getattr(_ssl.SSLSocket, name)
    for name in ("do_handshake", "read", "recv", "recv_into", "write", "send")
}
orig_Lock = _raw_thread.allocate_lock
orig_stdlib_Lock = _threading.Lock
orig_RLock = _threading.RLock
orig_Condition = _threading.Condition
orig_Semaphore = _threading.Semaphore
orig_BoundedSemaphore = _threading.BoundedSemaphore
orig_Barrier = _threading.Barrier
orig_stdlib_Event = _threading.Event
orig_Event_type = type(_threading.Event())
orig_current_thread = _threading.current_thread
orig_get_ident = _raw_thread.get_ident
orig_start_new_thread = _raw_thread.start_new_thread
orig_get_native_id = _threading.get_native_id
orig_main_thread = _threading.main_thread
orig_enumerate = _threading.enumerate
orig_active_count = _threading.active_count
orig_local = _threading.local


class RawCondition(orig_Condition):  # type: ignore[misc]
    """Condition wrapper that suspends BlockBuster while acquiring or waiting."""

    def __enter__(self) -> Any:
        token = _bb_suspend()
        try:
            return self._lock.__enter__()
        finally:
            _bb_restore(token)

    def wait(self, timeout: float | None = None) -> bool:
        token = _bb_suspend()
        try:
            return super().wait(timeout)
        finally:
            _bb_restore(token)


class RawEvent:
    """Unpatched OS-level Event using only _thread.allocate_lock and Condition(Lock())."""

    __slots__ = ("_lock", "_cond", "_flag", "_set_gen")

    def __init__(self) -> None:
        self._lock = orig_Lock()
        self._cond = RawCondition(self._lock)
        self._flag = False
        self._set_gen = 0

    def is_set(self) -> bool:
        return self._flag

    def set(self) -> None:
        token = _bb_suspend()
        try:
            with self._cond:
                self._flag = True
                self._set_gen += 1
                self._cond.notify_all()
        finally:
            _bb_restore(token)

    def clear(self) -> None:
        token = _bb_suspend()
        try:
            with self._cond:
                self._flag = False
        finally:
            _bb_restore(token)

    def wait(self, timeout: float | None = None) -> bool:
        token = _bb_suspend()
        try:
            with self._cond:
                if self._flag:
                    return True
                if timeout is not None and timeout <= 0:
                    return False
                entry_gen = self._set_gen
                if timeout is None:
                    while not self._flag and self._set_gen == entry_gen:
                        self._cond.wait()
                    return True
                deadline = orig_monotonic() + timeout
                while not self._flag and self._set_gen == entry_gen:
                    rem = deadline - orig_monotonic()
                    if rem <= 0:
                        return bool(self._flag or self._set_gen != entry_gen)
                    self._cond.wait(rem)
                return True
        finally:
            _bb_restore(token)


orig_Event = RawEvent

# Original time functions
orig_sleep = _time.sleep
orig_time = _time.time
orig_time_ns = _time.time_ns
orig_monotonic = _time.monotonic
orig_monotonic_ns = _time.monotonic_ns
orig_perf_counter = _time.perf_counter
orig_perf_counter_ns = _time.perf_counter_ns
orig_clock_gettime = getattr(_time, "clock_gettime", None)
orig_clock_gettime_ns = getattr(_time, "clock_gettime_ns", None)
orig_localtime = _time.localtime
orig_gmtime = _time.gmtime
orig_ctime = _time.ctime
orig_asctime = _time.asctime
orig_strftime = _time.strftime

# Original queue classes
orig_Queue = _queue.Queue
orig_LifoQueue = _queue.LifoQueue
orig_PriorityQueue = _queue.PriorityQueue
orig_SimpleQueue = _queue.SimpleQueue
orig_queue_time = getattr(_queue, "time", _time.monotonic)

# Original concurrent.futures
orig_ProcessPoolExecutor = concurrent.futures.ProcessPoolExecutor
orig_cf_ProcessPoolExecutor = _cf_process.ProcessPoolExecutor
orig_ExecutorManagerThread = _cf_process._ExecutorManagerThread
orig_process_threading = _cf_process.threading
orig_Future_result = concurrent.futures.Future.result
orig_Future_exception = concurrent.futures.Future.exception
orig_Future_set_result = concurrent.futures.Future.set_result
orig_Future_set_exception = concurrent.futures.Future.set_exception
orig_Future_cancel = concurrent.futures.Future.cancel
orig_Future_set_running_or_notify_cancel = concurrent.futures.Future.set_running_or_notify_cancel
orig_ThreadPoolExecutor = concurrent.futures.ThreadPoolExecutor
orig_cf_ThreadPoolExecutor = concurrent.futures.thread.ThreadPoolExecutor
orig_cf_thread_threading = concurrent.futures.thread.threading
orig_cf_thread_queue = concurrent.futures.thread.queue
orig_cf_base_threading = concurrent.futures._base.threading
orig_cf_global_shutdown_lock = concurrent.futures.thread._global_shutdown_lock
orig_cf_Future = concurrent.futures.Future
orig_Future_init = concurrent.futures._base.Future.__init__
orig_Future_hash = concurrent.futures._base.Future.__hash__
orig_Future_invoke_callbacks = concurrent.futures._base.Future._invoke_callbacks
orig_AcquireFutures_init = concurrent.futures._base._AcquireFutures.__init__
orig_AcquireFutures_enter = concurrent.futures._base._AcquireFutures.__enter__
orig_AcquireFutures_exit = concurrent.futures._base._AcquireFutures.__exit__
orig_cf_yield_finished_futures = getattr(concurrent.futures._base, "_yield_finished_futures", None)
orig_create_and_install_waiters = concurrent.futures._base._create_and_install_waiters
orig_cf_wait = concurrent.futures.wait
orig_cf_base_wait = concurrent.futures._base.wait
orig_cf_as_completed = concurrent.futures.as_completed
orig_cf_base_as_completed = concurrent.futures._base.as_completed

# Original random
orig_Random = _random.Random
orig_Random_init = _random.Random.__init__
orig_random_inst = _random._inst
orig_random_funcs: dict[str, object] = {}
for _name in (
    "seed",
    "random",
    "uniform",
    "triangular",
    "randint",
    "choice",
    "randrange",
    "sample",
    "shuffle",
    "choices",
    "normalvariate",
    "lognormvariate",
    "expovariate",
    "vonmisesvariate",
    "gammavariate",
    "gauss",
    "betavariate",
    "paretovariate",
    "weibullvariate",
    "binomialvariate",
    "getstate",
    "setstate",
    "getrandbits",
    "randbytes",
):
    if hasattr(_random, _name):
        orig_random_funcs[_name] = getattr(_random, _name)

# Original uuid / secrets / entropy
orig_uuid1 = _uuid.uuid1
orig_uuid4 = _uuid.uuid4
orig_os_urandom = _os.urandom
orig_secrets_token_bytes = _secrets.token_bytes
orig_secrets_token_hex = _secrets.token_hex
orig_secrets_token_urlsafe = _secrets.token_urlsafe
orig_secrets_randbelow = _secrets.randbelow
orig_secrets_choice = _secrets.choice

# Original asyncio BaseEventLoop / runners / locks / queues / taskgroups
orig_BaseEventLoop_run_once = _asyncio.BaseEventLoop._run_once
orig_BaseEventLoop_run_until_complete = _asyncio.BaseEventLoop.run_until_complete
orig_BaseEventLoop_close = _asyncio.BaseEventLoop.close
_asyncio_BaseSelectorEventLoop = getattr(_asyncio_selector_events, "BaseSelectorEventLoop", None)
orig_BaseSelectorEventLoop_make_self_pipe = (
    getattr(_asyncio_BaseSelectorEventLoop, "_make_self_pipe", None)
    if _asyncio_BaseSelectorEventLoop is not None
    else None
)
orig_BaseSelectorEventLoop_close_self_pipe = (
    getattr(_asyncio_BaseSelectorEventLoop, "_close_self_pipe", None)
    if _asyncio_BaseSelectorEventLoop is not None
    else None
)
orig_BaseEventLoop_create_task = _asyncio.BaseEventLoop.create_task
orig_BaseEventLoop_set_task_factory = _asyncio.BaseEventLoop.set_task_factory
orig_BaseEventLoop_get_task_factory = _asyncio.BaseEventLoop.get_task_factory
orig_BaseEventLoop_create_future = _asyncio.BaseEventLoop.create_future
orig_asyncio_Future = _asyncio.Future
orig_asyncio_futures_Future = _asyncio_futures.Future
orig_asyncio_Task = _asyncio.Task
orig_asyncio_tasks_Task = _asyncio_tasks.Task
orig_asyncio_PyTask = getattr(_asyncio_tasks, "_PyTask", None)
orig_asyncio_PyTask_init = (
    getattr(orig_asyncio_PyTask, "__init__", None)
    if orig_asyncio_PyTask is not None and orig_asyncio_PyTask is not orig_asyncio_Task
    else None
)
orig_asyncio_eager_task_factory = getattr(_asyncio, "eager_task_factory", None)
orig_asyncio_tasks_eager_task_factory = getattr(_asyncio_tasks, "eager_task_factory", None)
orig_asyncio_create_eager_task_factory = getattr(_asyncio, "create_eager_task_factory", None)
orig_asyncio_tasks_create_eager_task_factory = getattr(_asyncio_tasks, "create_eager_task_factory", None)
orig_BaseEventLoop_call_at = _asyncio.BaseEventLoop.call_at
orig_BaseEventLoop_time = _asyncio.BaseEventLoop.time
orig_BaseEventLoop_run_in_executor = _asyncio.BaseEventLoop.run_in_executor
orig_asyncio_to_thread = getattr(_asyncio, "to_thread", None)
orig_asyncio_shield = _asyncio.shield
orig_asyncio_tasks_shield = _asyncio_tasks.shield
orig_asyncio_timeout = getattr(_asyncio, "timeout", None)
orig_asyncio_timeout_at = getattr(_asyncio, "timeout_at", None)
orig_BaseEventLoop_call_later = _asyncio.BaseEventLoop.call_later
orig_asyncio_sleep = _asyncio.sleep
orig_asyncio_tasks_sleep = _asyncio_tasks.sleep
orig_asyncio_cancel_all_tasks = getattr(_asyncio_runners, "_cancel_all_tasks", None)
orig_asyncio_wait_for = _asyncio.wait_for
orig_asyncio_tasks_wait_for = _asyncio_tasks.wait_for
orig_asyncio_wait = _asyncio.wait
orig_asyncio_tasks_wait = _asyncio_tasks.wait
orig_asyncio_tasks_wait_impl = getattr(_asyncio_tasks, "_wait", None)
orig_asyncio_as_completed = _asyncio.as_completed
orig_asyncio_tasks_as_completed = _asyncio_tasks.as_completed
orig_asyncio_all_tasks = _asyncio.all_tasks
orig_asyncio_tasks_all_tasks = _asyncio_tasks.all_tasks
orig_asyncio_gather = _asyncio.gather
orig_asyncio_tasks_gather = _asyncio_tasks.gather
orig_asyncio_GatheringFuture = getattr(_asyncio_tasks, "_GatheringFuture", None)
orig_asyncio_GatheringFuture_init = (
    getattr(orig_asyncio_GatheringFuture, "__init__", None)
    if orig_asyncio_GatheringFuture is not None
    else None
)
orig_asyncio_Lock_init = _asyncio_locks.Lock.__init__
orig_asyncio_Lock_acquire = _asyncio_locks.Lock.acquire
orig_asyncio_Lock_release = _asyncio_locks.Lock.release
orig_asyncio_Lock_wake_up_first = _asyncio_locks.Lock._wake_up_first
orig_asyncio_Event_init = _asyncio_locks.Event.__init__
orig_asyncio_Event_wait = _asyncio_locks.Event.wait
orig_asyncio_Event_set = _asyncio_locks.Event.set
orig_asyncio_Event_clear = _asyncio_locks.Event.clear
orig_asyncio_Event_is_set = _asyncio_locks.Event.is_set
orig_asyncio_Condition_init = _asyncio_locks.Condition.__init__
orig_asyncio_Condition_notify = getattr(_asyncio_locks.Condition, "_notify", None) or getattr(
    _asyncio_locks.Condition, "notify", None
)
# The member that actually wakes waiters: private ``_notify`` on 3.13+, public ``notify`` on 3.10-3.12.
orig_asyncio_Condition_notify_attr = "_notify" if hasattr(_asyncio_locks.Condition, "_notify") else "notify"
orig_asyncio_Condition_wait = _asyncio_locks.Condition.wait
orig_asyncio_Semaphore_init = _asyncio_locks.Semaphore.__init__
orig_asyncio_BoundedSemaphore_init = _asyncio_locks.BoundedSemaphore.__dict__.get("__init__")
orig_asyncio_Semaphore_acquire = _asyncio_locks.Semaphore.acquire
orig_asyncio_Semaphore_release = _asyncio_locks.Semaphore.release
orig_asyncio_Semaphore_wake_up_next = _asyncio_locks.Semaphore._wake_up_next
orig_asyncio_Barrier_cls = getattr(_asyncio_locks, "Barrier", None)
orig_asyncio_Barrier_init = (
    orig_asyncio_Barrier_cls.__dict__.get("__init__")
    if orig_asyncio_Barrier_cls is not None
    else None
)
orig_asyncio_Barrier_release = (
    getattr(orig_asyncio_Barrier_cls, "_release", None)
    if orig_asyncio_Barrier_cls is not None
    else None
)
orig_asyncio_Queue_init = _asyncio_queues.Queue.__init__
orig_asyncio_LifoQueue_init = _asyncio_queues.LifoQueue.__dict__.get("__init__")
orig_asyncio_PriorityQueue_init = _asyncio_queues.PriorityQueue.__dict__.get("__init__")
orig_asyncio_Queue_wakeup_next = _asyncio_queues.Queue._wakeup_next
orig_asyncio_Queue_put_nowait = _asyncio_queues.Queue.put_nowait
orig_asyncio_Queue_get_nowait = _asyncio_queues.Queue.get_nowait
orig_asyncio_TaskGroup_cls = getattr(_asyncio, "TaskGroup", None)
orig_asyncio_TaskGroup_create_task = (
    getattr(orig_asyncio_TaskGroup_cls, "create_task", None)
    if orig_asyncio_TaskGroup_cls is not None
    else None
)
orig_asyncio_TaskGroup_abort = (
    getattr(orig_asyncio_TaskGroup_cls, "_abort", None)
    if orig_asyncio_TaskGroup_cls is not None
    else None
)

# Original socket / subprocess / os / select / selectors
orig_select_select = _select.select
orig_socket_init = _socket.socket.__init__
orig_socket_close = _socket.socket.close
orig_socket_detach = _socket.socket.detach
orig_socket_bind = _socket.socket.bind
orig_socket_connect = _socket.socket.connect
orig_socket_connect_ex = _socket.socket.connect_ex
orig_socket_accept = _socket.socket.accept
orig_socket_socketpair = getattr(_socket, "socketpair", None)
orig_socket_recv = _socket.socket.recv
orig_socket_recv_into = _socket.socket.recv_into
orig_create_connection = _socket.create_connection
orig_socket_global_default_timeout = _socket._GLOBAL_DEFAULT_TIMEOUT  # type: ignore[attr-defined]
orig_Popen = _subprocess.Popen
orig_TimeoutExpired = _subprocess.TimeoutExpired
orig_Popen_wait = _subprocess.Popen.wait
orig_Popen_wait_internal = getattr(_subprocess.Popen, "_wait", None)
orig_Popen_communicate = _subprocess.Popen.communicate
orig_Popen_remaining_time = getattr(_subprocess.Popen, "_remaining_time", None)
orig_Popen_check_timeout = getattr(_subprocess.Popen, "_check_timeout", None)
orig_DEVNULL = _subprocess.DEVNULL
orig_os_kill = _os.kill
orig_os_getppid = _os.getppid
orig_os_fstat = _os.fstat
orig_os_read = _os.read
orig_cpu_count = _os.cpu_count
orig_process_cpu_count = getattr(_os, "process_cpu_count", None)
orig_listdir = _os.listdir
orig_scandir = _os.scandir
orig_glob_glob = _glob.glob
orig_glob_iglob = _glob.iglob
_glob_StringGlobber = getattr(_glob, "_StringGlobber", None)
orig_glob_StringGlobber_scandir = (
    getattr(_glob_StringGlobber, "scandir", None) if _glob_StringGlobber is not None else None
)
orig_Path_iterdir = _pathlib.Path.iterdir
orig_Path_glob = _pathlib.Path.glob
orig_Path_rglob = _pathlib.Path.rglob
_pathlib_NormalAccessor = getattr(_pathlib, "_NormalAccessor", None)
orig_Path_NormalAccessor_listdir = (
    getattr(_pathlib_NormalAccessor, "listdir", None) if _pathlib_NormalAccessor is not None else None
)
orig_Path_NormalAccessor_scandir = (
    getattr(_pathlib_NormalAccessor, "scandir", None) if _pathlib_NormalAccessor is not None else None
)
orig_os_getcwd = _os.getcwd
orig_path_abspath = _os.path.abspath
orig_path_relpath = _os.path.relpath
orig_path_realpath = _os.path.realpath
orig_path_normpath = _os.path.normpath
orig_path_isabs = _os.path.isabs
orig_path_join = _os.path.join
orig_path_commonpath = _os.path.commonpath
orig_path_expanduser = _os.path.expanduser


def safe_abspath(path: str | _os.PathLike[str]) -> str:
    p = _os.fspath(path)
    if orig_path_isabs(p):
        return orig_path_normpath(p)
    token = _bb_suspend()
    try:
        return orig_path_normpath(orig_path_join(orig_os_getcwd(), p))
    finally:
        _bb_restore(token)


def safe_relpath(path: str | _os.PathLike[str], start: str | _os.PathLike[str] | None = None) -> str:
    abs_path = safe_abspath(path)
    if start is None:
        token = _bb_suspend()
        try:
            abs_start = orig_path_normpath(orig_os_getcwd())
        finally:
            _bb_restore(token)
    else:
        abs_start = safe_abspath(start)
    if _os.name == "nt":
        token = _bb_suspend()
        try:
            return orig_path_relpath(abs_path, abs_start)
        finally:
            _bb_restore(token)
    if abs_path == abs_start:
        return "."
    sep = _os.sep
    start_parts = [p for p in abs_start.split(sep) if p]
    path_parts = [p for p in abs_path.split(sep) if p]
    common = 0
    limit = min(len(start_parts), len(path_parts))
    while common < limit and start_parts[common] == path_parts[common]:
        common += 1
    rel_parts = [".."] * (len(start_parts) - common) + path_parts[common:]
    return sep.join(rel_parts) if rel_parts else "."


def safe_realpath(path: str | _os.PathLike[str]) -> str:
    p = _os.fspath(path)
    token = _bb_suspend()
    try:
        return orig_path_realpath(p)
    finally:
        _bb_restore(token)
orig_builtins_open = _builtins.open
orig_io_open = _io.open
orig_os_open = _os.open
orig_os_remove = _os.remove
orig_os_unlink = _os.unlink
orig_os_rmdir = _os.rmdir
orig_os_mkdir = _os.mkdir
orig_os_makedirs = _os.makedirs
orig_os_rename = _os.rename
orig_os_replace = _os.replace
orig_os_open = _os.open
orig_os_write = _os.write
orig_os_close = _os.close

orig_selector_selects: dict[type, object] = {}
for _sel_name in (
    "DefaultSelector",
    "SelectSelector",
    "PollSelector",
    "EpollSelector",
    "KqueueSelector",
    "DevpollSelector",
):
    _sel_cls = getattr(_selectors, _sel_name, None)
    if _sel_cls is not None and _sel_cls not in orig_selector_selects:
        orig_selector_selects[_sel_cls] = _sel_cls.select

# Original builtins / environ / stat / datetime / weakref / socket / asyncio primitives
orig_builtins_import = _builtins.__import__
orig_builtins_set = _builtins.set
orig_builtins_frozenset = _builtins.frozenset
orig_builtins_iter = _builtins.iter
orig_set_iterator_types: tuple[type, ...] = tuple(
    dict.fromkeys(
        (
            type(orig_builtins_iter(orig_builtins_set())),
            type(orig_builtins_iter(orig_builtins_frozenset())),
        )
    )
)
orig_builtins_list = _builtins.list
orig_builtins_tuple = _builtins.tuple
orig_builtins_enumerate = _builtins.enumerate
orig_os_getenv = _os.getenv
orig_environ_cls = type(_os.environ)
orig_environ_getitem = orig_environ_cls.__getitem__
orig_environ_get = orig_environ_cls.get
orig_environ_contains = orig_environ_cls.__contains__
orig_os_stat = _os.stat
orig_os_path_getmtime = _os.path.getmtime
orig_datetime = _datetime.datetime
orig_date = _datetime.date
orig_timedelta = _datetime.timedelta
orig_weakref_finalize = _weakref.finalize
orig_socket_listen = _socket.socket.listen
orig_BaseEventLoop_shutdown_asyncgens = _asyncio.BaseEventLoop.shutdown_asyncgens

# Original multiprocessing primitives
orig_mp_spawnv_passfds = getattr(_mp_util, "spawnv_passfds", None)
orig_mp_BaseProcess_start = _mp_process.BaseProcess.start
orig_mp_BaseProcess_join = _mp_process.BaseProcess.join
orig_mp_Pool_init = _mp_pool.Pool.__init__
orig_mp_Pool_terminate_pool = _mp_pool.Pool._terminate_pool
orig_mp_ThreadPool = _mp_pool.ThreadPool
orig_mp_ApplyResult_init = _mp_pool.ApplyResult.__init__
orig_mp_ApplyResult_wait = _mp_pool.ApplyResult.wait
orig_mp_IMapIterator_init = _mp_pool.IMapIterator.__init__
orig_mp_IMapIterator_next = _mp_pool.IMapIterator.next
orig_mp_Queue_init = _mp_queues.Queue.__init__
orig_mp_Queue_start_thread = _mp_queues.Queue._start_thread
orig_mp_Queue_get = _mp_queues.Queue.get
orig_mp_SimpleQueue_get = _mp_queues.SimpleQueue.get
orig_mp_conn_wait = _mp_connection.wait
orig_mp_Conn_poll = _mp_connection._ConnectionBase.poll
orig_mp_Conn_recv = _mp_connection._ConnectionBase.recv
orig_mp_Conn_recv_bytes = _mp_connection._ConnectionBase.recv_bytes
