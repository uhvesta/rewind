"""Stress tests for rewindpy cooperative primitives, virtual time, replay parity, and pytest edge cases."""

from __future__ import annotations

import concurrent.futures
import queue
import threading
import time
from pathlib import Path

import pytest

import rewindpy
from rewindpy._orig import orig_monotonic
from rewindpy.runtime import RewindSession
from rewindpy.scheduler import get_active_scheduler


# ----------------------------------------------------------------------
# 1. threading.Timer
# ----------------------------------------------------------------------


def test_timer_fires_and_cancels() -> None:
    fired: list[tuple[int, str]] = []
    done = threading.Event()

    def on_fire(x: int, *, tag: str) -> None:
        fired.append((x, tag))
        done.set()

    # Cancel a long timer before it fires (must not wait 10s wall time)
    cancelled_calls: list[str] = []
    t_cancel = threading.Timer(10.0, lambda: cancelled_calls.append("bad"))
    t_cancel.start()
    t_cancel.cancel()
    t_cancel.join(timeout=2.0)
    assert not t_cancel.is_alive()
    assert cancelled_calls == []

    # Cancel before start
    t_pre_cancel = threading.Timer(10.0, lambda: cancelled_calls.append("bad2"))
    t_pre_cancel.cancel()
    t_pre_cancel.start()
    t_pre_cancel.join(timeout=2.0)
    assert cancelled_calls == []

    # Normal timer with args/kwargs
    t_fire = threading.Timer(0.02, on_fire, args=(42,), kwargs={"tag": "ok"})
    t_fire.start()
    assert done.wait(timeout=2.0)
    t_fire.join(timeout=2.0)
    assert fired == [(42, "ok")]

    # Zero / negative interval fires immediately
    imm: list[int] = []
    t_zero = threading.Timer(0.0, lambda: imm.append(1))
    t_neg = threading.Timer(-0.5, lambda: imm.append(2))
    t_zero.start()
    t_neg.start()
    t_zero.join(timeout=2.0)
    t_neg.join(timeout=2.0)
    assert sorted(imm) == [1, 2]


@rewindpy.check(seeds=10, strategy="pct", depth=3)
def test_timer_virtual_clock_no_wall_delay() -> None:
    wall_start = orig_monotonic()
    v_start = time.monotonic()
    events: list[str] = []
    done = threading.Event()

    t_cancelled = threading.Timer(8.0, lambda: events.append("cancelled"))
    t_delayed = threading.Timer(5.0, lambda: (events.append("fired"), done.set()))

    t_cancelled.start()
    t_delayed.start()

    time.sleep(0.5)
    t_cancelled.cancel()
    t_cancelled.join()

    assert done.wait(timeout=10.0)
    t_delayed.join()

    v_elapsed = time.monotonic() - v_start
    wall_elapsed = orig_monotonic() - wall_start
    assert events == ["fired"]
    assert v_elapsed >= 5.0
    assert wall_elapsed < 2.0


# ----------------------------------------------------------------------
# 2. queue.Queue
# ----------------------------------------------------------------------


def test_queue_producer_consumer_join() -> None:
    q: queue.Queue[int] = queue.Queue(maxsize=2)
    consumed: list[int] = []
    lock = threading.Lock()
    producers_done = threading.Event()

    def producer(start: int, count: int) -> None:
        for i in range(start, start + count):
            q.put(i, timeout=2.0)

    def consumer() -> None:
        while True:
            try:
                item = q.get(timeout=0.1)
            except queue.Empty:
                if producers_done.is_set() and q.empty():
                    return
                continue
            try:
                with lock:
                    consumed.append(item)
            finally:
                q.task_done()

    p1 = threading.Thread(target=producer, args=(0, 4))
    p2 = threading.Thread(target=producer, args=(10, 4))
    c1 = threading.Thread(target=consumer)
    c2 = threading.Thread(target=consumer)

    for t in (p1, p2, c1, c2):
        t.start()

    p1.join()
    p2.join()
    producers_done.set()
    q.join()
    c1.join()
    c2.join()

    assert sorted(consumed) == [0, 1, 2, 3, 10, 11, 12, 13]

    # Test floating-point remaining timeout edge case (0.7 + 0.1 in virtual time)
    time.sleep(0.7)
    with pytest.raises(queue.Empty):
        q.get(timeout=0.1)


def _queue_missing_task_done_deadlock() -> None:
    q: queue.Queue[int] = queue.Queue()
    q.put(1)

    def bad_consumer() -> None:
        _ = q.get(timeout=1.0)
        # Forgot q.task_done()!

    t = threading.Thread(target=bad_consumer)
    t.start()
    t.join()
    q.join()


def _queue_timeout_race_buggy() -> None:
    q: queue.Queue[int] = queue.Queue()

    def slow_producer() -> None:
        time.sleep(0.09)
        q.put(123)

    t = threading.Thread(target=slow_producer)
    t.start()
    try:
        val = q.get(timeout=0.10)
        assert val == 123
        q.task_done()
        q.join()
    finally:
        t.join()


def test_queue_deadlock_and_race_detection(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    project_root = Path(__file__).resolve().parent.parent

    # Deterministic deadlock detection on q.join()
    dl_res = RewindSession(
        run_dir=tmp_path / "q-deadlock",
        mode="run",
        strategy="pct",
        seed=0,
        include_paths=[project_root],
        project_root=project_root,
    ).run(_queue_missing_task_done_deadlock)
    assert dl_res.status == "deadlock"
    assert dl_res.failure is not None
    assert dl_res.failure.kind == "deadlock"

    # Deterministic race detection on Queue.get(timeout=0.10) vs sleep(0.09 + jitter)
    failing_res = None
    failing_dir = None
    for s in range(30):
        rdir = tmp_path / f"q-race-{s}"
        res = RewindSession(
            run_dir=rdir,
            mode="run",
            strategy="pct",
            seed=s,
            sleep_jitter_pct=25,
            include_paths=[project_root],
            project_root=project_root,
        ).run(_queue_timeout_race_buggy)
        if res.status == "fail":
            failing_res = res
            failing_dir = rdir
            break
    assert failing_res is not None and failing_dir is not None

    # Replay the failing race deterministically
    rep = RewindSession(
        run_dir=tmp_path / "q-race-replay",
        mode="replay",
        strategy="pct",
        seed=0,
        sleep_jitter_pct=25,
        include_paths=[project_root],
        project_root=project_root,
        parent_schedule_path=failing_dir / "schedule.bin",
    ).run(_queue_timeout_race_buggy)
    assert rep.status == "fail"
    assert rep.event_hash == failing_res.event_hash


# ----------------------------------------------------------------------
# 3. threading.Condition.wait_for
# ----------------------------------------------------------------------


def test_condition_wait_for_notify_and_notify_all() -> None:
    cond = threading.Condition()
    state = {"step": 0}
    woke_order: list[int] = []

    def waiter(target: int) -> None:
        with cond:
            ok = cond.wait_for(lambda: state["step"] >= target, timeout=5.0)
            assert ok is True
            woke_order.append(target)

    t1 = threading.Thread(target=waiter, args=(1,))
    t2 = threading.Thread(target=waiter, args=(2,))
    t3 = threading.Thread(target=waiter, args=(2,))
    for t in (t1, t2, t3):
        t.start()

    # Wait until waiter threads have had a chance to block, then advance step=1 with notify(1)
    time.sleep(0.02)
    with cond:
        state["step"] = 1
        cond.notify(1)

    time.sleep(0.02)
    with cond:
        state["step"] = 2
        cond.notify_all()

    for t in (t1, t2, t3):
        t.join()

    assert sorted(woke_order) == [1, 2, 2]

    # Timeout when predicate stays False (including non-reentrant Lock)
    cond_lock = threading.Condition(threading.Lock())
    with cond_lock:
        assert cond_lock.wait_for(lambda: False, timeout=0.02) is False
        assert cond_lock.wait_for(lambda: False, timeout=0.0) is False


# ----------------------------------------------------------------------
# 4. threading.RLock deep re-entrancy
# ----------------------------------------------------------------------


def test_rlock_deep_reentrancy() -> None:
    rl = threading.RLock()
    acquired_3x = threading.Event()
    timeline: list[str] = []

    def holder() -> None:
        assert rl.acquire()
        assert rl.acquire()
        assert rl.acquire()
        timeline.append("holder:acquired_3x")
        acquired_3x.set()
        time.sleep(0.01)
        timeline.append("holder:rel1")
        rl.release()
        time.sleep(0.01)
        timeline.append("holder:rel2")
        rl.release()
        time.sleep(0.01)
        timeline.append("holder:rel3")
        rl.release()

    def contender() -> None:
        acquired_3x.wait()
        with rl:
            timeline.append("contender:acquired")

    t1 = threading.Thread(target=holder)
    t2 = threading.Thread(target=contender)
    t1.start()
    t2.start()
    t1.join()
    t2.join()

    assert timeline.index("holder:rel3") < timeline.index("contender:acquired")

    # Verify _release_save / _acquire_restore preserves recursion depth=3 with Condition
    cond = threading.Condition(rl)
    ready = {"ok": False}

    def notifier() -> None:
        with cond:
            ready["ok"] = True
            cond.notify()

    with rl:
        with rl:
            with rl:
                t3 = threading.Thread(target=notifier)
                t3.start()
                assert cond.wait_for(lambda: ready["ok"], timeout=2.0)
                t3.join()
                # Must still hold depth=3 here so another thread cannot acquire yet
                blocked_flag = {"acquired": False}

                def try_nonblocking() -> None:
                    if rl.acquire(blocking=False):
                        blocked_flag["acquired"] = True
                        rl.release()

                t4 = threading.Thread(target=try_nonblocking)
                t4.start()
                t4.join()
                assert blocked_flag["acquired"] is False


# ----------------------------------------------------------------------
# 5. threading.Barrier (parties=3, action, reset, abort)
# ----------------------------------------------------------------------


def test_barrier_parties_action_and_reset_abort() -> None:
    # Two clean rounds with parties=3 and action
    action_calls = 0
    log: list[str] = []
    log_lock = threading.Lock()

    def on_barrier() -> None:
        nonlocal action_calls
        action_calls += 1
        with log_lock:
            log.append(f"action:{action_calls}")

    barrier = threading.Barrier(3, action=on_barrier)
    round_indices: list[list[int]] = [[], []]

    def runner(tid: int) -> None:
        for r in range(2):
            idx = barrier.wait()
            with log_lock:
                round_indices[r].append(idx)
                log.append(f"after:{r}:{tid}")

    threads = [threading.Thread(target=runner, args=(i,)) for i in range(3)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()

    assert action_calls == 2
    assert sorted(round_indices[0]) == [0, 1, 2]
    assert sorted(round_indices[1]) == [0, 1, 2]
    # Action for round 1 must complete BEFORE any thread logs "after:0:*"
    first_after_0 = min(i for i, entry in enumerate(log) if entry.startswith("after:0:"))
    assert log.index("action:1") < first_after_0
    first_after_1 = min(i for i, entry in enumerate(log) if entry.startswith("after:1:"))
    assert log.index("action:2") < first_after_1

    # reset() breaks currently waiting threads AND allows reuse afterward
    reset_errors: list[bool] = []
    waiting_started = threading.Event()

    def waiter_for_reset(idx: int) -> None:
        if idx == 0:
            waiting_started.set()
        try:
            barrier.wait()
            reset_errors.append(False)
        except threading.BrokenBarrierError:
            reset_errors.append(True)

    rw1 = threading.Thread(target=waiter_for_reset, args=(0,))
    rw2 = threading.Thread(target=waiter_for_reset, args=(1,))
    rw1.start()
    rw2.start()
    waiting_started.wait()
    time.sleep(0.01)
    barrier.reset()
    rw1.join()
    rw2.join()
    assert reset_errors == [True, True]
    assert not barrier.broken

    # Barrier works again after reset()
    reuse_ok: list[int] = []
    reuse_threads = [threading.Thread(target=lambda: reuse_ok.append(barrier.wait())) for _ in range(3)]
    for t in reuse_threads:
        t.start()
    for t in reuse_threads:
        t.join()
    assert sorted(reuse_ok) == [0, 1, 2]

    # abort() breaks waiting threads and subsequent wait() until reset()
    abort_errors: list[bool] = []
    abort_started = threading.Event()

    def waiter_for_abort(idx: int) -> None:
        if idx == 0:
            abort_started.set()
        try:
            barrier.wait()
            abort_errors.append(False)
        except threading.BrokenBarrierError:
            abort_errors.append(True)

    aw1 = threading.Thread(target=waiter_for_abort, args=(0,))
    aw2 = threading.Thread(target=waiter_for_abort, args=(1,))
    aw1.start()
    aw2.start()
    abort_started.wait()
    time.sleep(0.01)
    barrier.abort()
    aw1.join()
    aw2.join()
    assert abort_errors == [True, True]
    assert barrier.broken
    with pytest.raises(threading.BrokenBarrierError):
        barrier.wait()


# ----------------------------------------------------------------------
# 6. concurrent.futures.ThreadPoolExecutor
# ----------------------------------------------------------------------


def test_thread_pool_executor_all_apis() -> None:
    def compute(x: int) -> int:
        time.sleep(0.01 * (x % 3))
        return x * x

    def slow_task() -> str:
        time.sleep(0.2)
        return "done"

    with concurrent.futures.ThreadPoolExecutor(max_workers=3) as pool:
        # Concurrent submit() from multiple threads exercises _global_shutdown_lock
        submitted: list[concurrent.futures.Future[int]] = []
        sub_lock = threading.Lock()

        def submitter(start: int) -> None:
            for i in range(start, start + 3):
                f = pool.submit(compute, i)
                with sub_lock:
                    submitted.append(f)

        s1 = threading.Thread(target=submitter, args=(0,))
        s2 = threading.Thread(target=submitter, args=(3,))
        s1.start()
        s2.start()
        s1.join()
        s2.join()

        completed_vals = [f.result(timeout=2.0) for f in concurrent.futures.as_completed(submitted)]
        assert sorted(completed_vals) == [0, 1, 4, 9, 16, 25]

        # map()
        mapped = list(pool.map(compute, [1, 2, 3, 4], timeout=2.0))
        assert mapped == [1, 4, 9, 16]

        # Future.result(timeout=...) raising TimeoutError then succeeding
        slow_fut = pool.submit(slow_task)
        with pytest.raises(TimeoutError):
            slow_fut.result(timeout=0.01)
        assert slow_fut.result(timeout=2.0) == "done"


# ----------------------------------------------------------------------
# 7. @pytest.mark.parametrize
# ----------------------------------------------------------------------


@pytest.mark.parametrize(
    ("a", "b", "expected"),
    [
        pytest.param(1, 2, 3, id="case1"),
        pytest.param(10, 20, 30, id="case2"),
    ],
)
def test_param(a: int, b: int, expected: int) -> None:
    q: queue.Queue[int] = queue.Queue()
    lock = threading.Lock()
    acc = {"sum": 0}

    def worker(val: int) -> None:
        with lock:
            acc["sum"] += val
        q.put(val)

    t1 = threading.Thread(target=worker, args=(a,))
    t2 = threading.Thread(target=worker, args=(b,))
    t1.start()
    t2.start()
    got = q.get(timeout=2.0) + q.get(timeout=2.0)
    q.task_done()
    q.task_done()
    q.join()
    t1.join()
    t2.join()

    assert got == expected
    assert acc["sum"] == expected


# ----------------------------------------------------------------------
# 8. Multi-primitive pipeline + 10x replay eventHash parity
# ----------------------------------------------------------------------


def test_multi_primitive_pipeline() -> None:
    q: queue.Queue[int] = queue.Queue(maxsize=4)
    cond = threading.Condition()
    rl = threading.RLock()
    barrier = threading.Barrier(2)
    timer_fired = threading.Event()
    results: list[int] = []

    timer = threading.Timer(0.05, timer_fired.set)
    timer.start()

    def stage_worker(item: int) -> int:
        with rl:
            with rl:
                time.sleep(0.01)
                return item * 3

    def consumer() -> None:
        barrier.wait()
        while True:
            val = q.get(timeout=2.0)
            q.task_done()
            if val < 0:
                break
            with cond:
                results.append(val)
                cond.notify_all()

    c = threading.Thread(target=consumer)
    c.start()

    with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
        futs = [pool.submit(stage_worker, i) for i in range(1, 5)]
        barrier.wait()
        for f in concurrent.futures.as_completed(futs):
            q.put(f.result(timeout=2.0))
        q.put(-1)

    with cond:
        assert cond.wait_for(lambda: len(results) == 4, timeout=2.0)

    q.join()
    c.join()
    assert timer_fired.wait(timeout=2.0)
    timer.join()
    assert sorted(results) == [3, 6, 9, 12]


def test_multi_primitive_10x_replay_event_hash(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    project_root = Path(__file__).resolve().parent.parent
    orig_dir = tmp_path / "orig"
    orig_res = RewindSession(
        run_dir=orig_dir,
        mode="run",
        strategy="pct",
        seed=123,
        depth=3,
        include_paths=[project_root],
        project_root=project_root,
    ).run(test_multi_primitive_pipeline)
    assert orig_res.status == "pass"

    orig_sched_bytes = (orig_dir / "schedule.bin").read_bytes()
    for i in range(10):
        rep_dir = tmp_path / f"replay-{i}"
        rep_res = RewindSession(
            run_dir=rep_dir,
            mode="replay",
            strategy="pct",
            seed=123,
            depth=3,
            include_paths=[project_root],
            project_root=project_root,
            parent_schedule_path=orig_dir / "schedule.bin",
        ).run(test_multi_primitive_pipeline)
        assert rep_res.status == "pass"
        assert rep_res.event_hash == orig_res.event_hash
        assert (rep_dir / "schedule.bin").read_bytes() == orig_sched_bytes
