import _queue
import _thread
import asyncio
import concurrent.futures as futures
import multiprocessing
import os
import queue
import select
import sqlite3
import ssl
import sys
import threading
from types import SimpleNamespace
from unittest import mock

import pytest

from rewindpy import _orig, patch, runtime, scheduler


@pytest.fixture(autouse=True)
def restore_patches():
    installed = patch._PATCHED
    patch.uninstall_patches()
    try:
        yield
    finally:
        patch.uninstall_patches()
        if installed:
            patch.install_patches()


def session(path, **options):
    return runtime.RewindSession(run_dir=path, suppress_exceptions=False, include_paths=[path], **options)


@pytest.mark.skipif(os.name != "posix", reason="POSIX pipe")
def test_watchdog_survives_capture(monkeypatch):
    saved = os.dup(0)
    reader, writer = os.pipe()
    monkeypatch.setattr(sys, "stdin", SimpleNamespace(fileno=lambda: 0))
    # Keep the watchdog synchronous so a regression cannot terminate pytest.
    monkeypatch.setattr(_orig, "orig_start_new_thread", lambda *args: None)
    try:
        os.dup2(reader, 0)
        wd = scheduler.ProcessWatchdog(watch_stdin=True, wall_timeout_ms=125)
        fd = wd._stdin_fd
        assert fd != 0 and not os.get_inheritable(fd)
        assert wd.wall_timeout_s == 2.125
        with open(os.devnull) as null:
            os.dup2(null.fileno(), 0)
        assert not wd._is_stdin_eof()
        wd._done.set()
        wd.stop()
        wd.stop()
        with pytest.raises(OSError):
            os.fstat(fd)
        borrowed = scheduler.ProcessWatchdog()
        borrowed._stdin_fd = reader
        borrowed.stop()
        os.fstat(reader)
    finally:
        os.dup2(saved, 0)
        for fd in (saved, reader, writer):
            os.close(fd)


def test_deferred_events_no_leak(tmp_path):
    for seed in range(1, 6):
        with session(tmp_path / str(seed), seed=seed, pass_fast=True, check_resource_leaks=True) as run:
            sched = run.scheduler
            writer = sched.event_writer
            writer.emit(0, 0, "T0", "STEP", detail="a" * 300_000)
            fp = writer._spool_fp
            assert fp.fileno() not in sched._snapshot_open_fds()
        assert run.result.status == "pass"
        assert fp.closed


@pytest.mark.skipif(not hasattr(os, "fork"), reason="requires fork")
def test_fork_and_pid_guard(monkeypatch):
    fake = SimpleNamespace(_owner_pid=-1)
    monkeypatch.setattr(scheduler, "_active_scheduler", fake)
    assert scheduler.get_active_scheduler() is None
    fake._owner_pid = os.getpid()
    monkeypatch.setattr(scheduler, "_active_process_watchdog", object())
    monkeypatch.setattr(scheduler, "_TRACKED_CHILD_PIDS", {123: None})
    monkeypatch.setattr(scheduler, "_INTERNAL_OS_IDENTS", {42})
    monkeypatch.setattr(runtime, "_ACTIVE_SESSION_STACK", [object()])
    pid = os.fork()
    if not pid:
        dirty = (scheduler._active_scheduler or scheduler.get_active_process_watchdog()
                 or scheduler._TRACKED_CHILD_PIDS or scheduler._INTERNAL_OS_IDENTS
                 or runtime.get_active_session())
        os._exit(int(bool(dirty)))
    assert os.waitpid(pid, 0)[1] == 0
    assert scheduler.get_active_scheduler() is fake


@pytest.mark.parametrize("mode", ["same", "gated", "different"])
def test_lock_order(tmp_path, mode):
    with session(tmp_path, detect_lock_cycles=True) as run:
        a, b, gate = threading.Lock(), threading.Lock(), threading.Lock()

        def acquire(first, second):
            with first, second:
                pass

        def act(first, second):
            if mode == "gated":
                with gate:
                    acquire(first, second)
            else:
                acquire(first, second)

        act(a, b)
        if mode == "same":
            act(b, a)
        else:
            thread = threading.Thread(target=act, args=(b, a))
            thread.start()
            thread.join()
        assert bool(run.scheduler._reported_lock_cycles) == (mode == "different")
    assert ("diag.lock_cycle" in (tmp_path / "events.jsonl").read_text()) == (mode == "different")


def test_snapshot_diff(monkeypatch):
    monkeypatch.setitem(sys.modules, "to_replace", object())
    monkeypatch.setitem(sys.modules, "to_remove", object())
    before = runtime.capture_state_snapshot()
    monkeypatch.setitem(sys.modules, "benign_import", object())
    monkeypatch.setitem(sys.modules, "to_replace", object())
    monkeypatch.delitem(sys.modules, "to_remove")
    active = mock.patch.object(os, "getcwd", wraps=os.getcwd)
    active.start()
    try:
        diff = runtime.diff_state_snapshots(before, runtime.capture_state_snapshot())
    finally:
        active.stop()
    assert "leaked_mock_patches=1" in diff
    assert "sys_modules_replaced=['to_replace']" in diff
    assert "sys_modules_removed=['to_remove']" in diff
    assert "benign_import" not in diff


def test_condition_non_owner():
    condition = patch.RewindCondition(patch.RewindLock())
    seen = []

    def check():
        seen.append(condition._is_owned())
        for fn in (condition.notify, lambda: condition.wait(0)):
            try:
                fn()
            except RuntimeError:
                seen.append("rejected")

    with condition:
        thread = threading.Thread(target=check)
        thread.start()
        thread.join()
    assert seen == [False, "rejected", "rejected"]


def test_managed_native_id_and_epochs(tmp_path):
    with session(tmp_path) as run:
        sched = run.scheduler
        epochs, conflicts, ids = [], [], []

        def epoch(value):
            assert sched._sched_lock.owner_tid != _orig.orig_get_ident()
            epochs.append(value)

        sched.set_monitor(SimpleNamespace(on_concurrency_epoch_changed=epoch,
                                          on_dynamic_conflict_loc_added=conflicts.append))
        t = threading.Thread(target=lambda: ids.append(_orig.orig_get_native_id()))
        t.start()
        t.join()
        assert isinstance(t.native_id, int) and ids == [t.native_id]
        sched.set_active_asyncio_tasks(2)
        sched.set_active_asyncio_tasks(0)
        sched._add_dynamic_conflict_loc("x")
        sched._add_dynamic_conflict_loc("x")
        assert epochs == [True, False, True, False]
        assert conflicts == ["x"]


@pytest.mark.skipif(not hasattr(queue.Queue, "shutdown"), reason="queue.Queue.shutdown requires Python 3.13+")
@pytest.mark.parametrize("immediate", [True, False])
@pytest.mark.parametrize("put", [True, False])
def test_shutdown(immediate, put):
    q = patch.RewindQueue(1)
    if put:
        q.put(1)
    blocked = threading.Event()
    cond = q.not_full if put else q.not_empty
    wait = cond.wait

    def mark(timeout=None):
        blocked.set()
        return wait(timeout)

    cond.wait = mark
    errors = []

    def work():
        try:
            q.put(2, timeout=2) if put else q.get(timeout=2)
        except Exception as exc:
            errors.append(type(exc))

    t = threading.Thread(target=work)
    t.start()
    assert blocked.wait(1)
    q.shutdown(immediate)
    t.join(1)
    assert errors == [getattr(queue, "ShutDown", RuntimeError if put else queue.Empty)]
    if put and not immediate:
        assert q.get_nowait() == 1
        q.task_done()
    assert q.unfinished_tasks == 0
    with pytest.raises(getattr(queue, "ShutDown", queue.Empty)):
        q.get_nowait()


def test_patch_symmetry_and_busy_handler(monkeypatch):
    def snapshot():
        return (_queue.SimpleQueue, _thread.allocate_lock, _thread.RLock, _thread.start_new_thread,
                futures.Future.result, futures.Future.exception,
                sqlite3.connect, futures.ProcessPoolExecutor, futures.process.ProcessPoolExecutor,
                futures.process._ExecutorManagerThread, futures.process.threading, futures._base._create_and_install_waiters,
                *(getattr(ssl.SSLSocket, n) for n in _orig.orig_ssl_methods),
                asyncio.shield, asyncio.tasks.shield, getattr(asyncio, "timeout", None),
                getattr(asyncio, "timeout_at", None), asyncio.BaseEventLoop.time,
                asyncio.BaseEventLoop.call_at, asyncio.BaseEventLoop.run_in_executor)

    before = snapshot()
    patch.install_patches()
    patch.install_patches()
    assert _queue.SimpleQueue is patch.RewindSimpleQueue
    assert isinstance(_thread.allocate_lock(), patch.RewindLock)
    assert isinstance(_thread.RLock(), patch.RewindRLock)
    sqlite3.connect(":memory:").close()
    # F-PY-06: no busy handler (sqlite3 has no set_busy_handler); the coop connection remembers the
    # user's timeout, and a single-thread call keeps the native busy timeout at exactly that value.
    with monkeypatch.context() as m:
        m.setattr(patch, "get_active_scheduler",
                  lambda: SimpleNamespace(_should_bypass_sync=lambda: False, live_thread_count=1))
        conn = sqlite3.connect(":memory:", timeout=.25)
        assert conn._rewind_busy_timeout_s == .25
        assert conn.execute("PRAGMA busy_timeout").fetchone() == (250,)
        conn.close()
    patch.uninstall_patches()
    patch.uninstall_patches()
    assert snapshot() == before


def test_pipe_and_timer(tmp_path):
    r, w = os.pipe()
    try:
        with session(tmp_path) as run:
            def send():
                _orig.orig_sleep(.005)
                os.write(w, b"x")

            _orig.orig_start_new_thread(send, ())
            assert select.select([r], [], [], 1)[0] == [r]
            assert os.read(r, 1) == b"x"
            start = run.scheduler.virtual_time_ns
            assert select.select([], [], [], 10) == ([], [], [])
            assert run.scheduler.virtual_time_ns == start + 10_000_000_000
    finally:
        os.close(r)
        os.close(w)


def test_asyncio_timers_shield_timeout(tmp_path):
    async def main():
        loop = asyncio.get_running_loop()
        start = loop.time()
        fired = []
        loop.call_at(start + 1.0015, lambda: fired.append(loop.time()))
        loop.call_at(start + 1, lambda: fired.append(loop.time()))
        assert await asyncio.shield(asyncio.sleep(1.1, 42)) == 42
        assert fired == pytest.approx([start + 1, start + 1.0015])
        if hasattr(asyncio, "timeout"):
            for cm in (asyncio.timeout(.1), asyncio.timeout_at(loop.time() + .2)):
                with pytest.raises(TimeoutError):
                    async with cm:
                        await asyncio.sleep(1)

    with session(tmp_path, cancel_chaos=True) as run:
        run.scheduler.maybe_asyncio_cancel_chaos = lambda loop, tasks, **kw: [t.cancel() for t in tasks]
        asyncio.run(main())
        assert run.scheduler._active_asyncio_tasks == 0


def test_executor_happens_before(tmp_path):
    with session(tmp_path, detect_races=True) as run:
        sched = run.scheduler

        def access():
            sched.record_mem_access("shared", "shared", True, "example.py:1")
            return 12

        async def main():
            loop = asyncio.get_running_loop()
            assert await asyncio.to_thread(access) == 12
            access()
            fut = loop.run_in_executor(None, access)
            assert await fut == 12
            assert fut._rewind_done_vc
            access()

        asyncio.run(main())
        assert not sched._reported_races
    assert run.result.status == "pass"


@pytest.mark.skipif(not hasattr(os, "fork"), reason="requires fork")
def test_process_pool_wait(tmp_path):
    with session(tmp_path) as run:
        with futures.ProcessPoolExecutor(1, mp_context=multiprocessing.get_context("fork")) as pool:
            future = pool.submit(abs, -9)
            assert futures.wait([future], timeout=3).done == {future}
            assert future.result(timeout=1) == 9
            assert list(futures.as_completed([future])) == [future]
        assert run.scheduler.get_managed_thread().external_wait_depth == 0
    assert run.result.status == "pass"


def test_rmw_commit_preempts_and_replays(tmp_path):
    def increment_pair(run):
        value = [0]

        def increment():
            old = value[0]
            run.scheduler.yield_point(op="shared_op", loc="counter.py:1", is_rmw_commit=True)
            value[0] = old + 1

        thread = threading.Thread(target=increment)
        thread.start()
        increment()
        thread.join()
        return value[0]

    original = tmp_path / "record"
    replay = tmp_path / "replay"
    with session(original, seed=1) as run:
        assert increment_pair(run) == 1
    with session(replay, seed=1, mode="replay", parent_schedule_path=original / "schedule.bin") as rep:
        assert increment_pair(rep) == 1
    assert run.result.event_hash == rep.result.event_hash
    assert (original / "schedule.bin").read_bytes() == (replay / "schedule.bin").read_bytes()


def test_raw_thread_is_managed(tmp_path):
    with session(tmp_path) as run:
        done = threading.Event()
        seen = []

        def worker():
            seen.append(run.scheduler.get_managed_thread().os_thread_ident)
            done.set()

        ident = _thread.start_new_thread(worker, ())
        assert done.wait(1)
        assert seen == [ident]


def test_max_steps_exhaustion_is_typed_step_budget(tmp_path):
    # A --max-steps stop is censored search-limit data, not a product timeout (F-CORE-01).
    with session(tmp_path, max_steps=5) as run:
        for _ in range(50):
            run.scheduler.yield_point(op="spin", loc="spin.py:1")
    assert run.result.status == "timeout"
    assert run.result.failure is not None
    assert run.result.failure.kind == "step_budget_exhausted"
    assert run.result.failure.message.startswith("Exceeded maxSteps (5)")
