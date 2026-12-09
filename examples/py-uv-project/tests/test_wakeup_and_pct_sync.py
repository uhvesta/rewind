"""Tests for wakeup-eager (`wakeup`) and sync-focused PCT (`pct-sync`) strategies."""

from __future__ import annotations

import asyncio
import json
import queue
import threading
from pathlib import Path

import pytest

import rewindpy
from rewindpy.protocol import read_worker_config
from rewindpy.runtime import RewindSession
from rewindpy.scheduler import get_active_scheduler


def _producer_consumer_needle_event() -> None:
    """500+ thread-local setup lines before write_1; event.set(); write_2."""
    shared: dict[str, int] = {}
    observed: dict[str, int] = {}
    ev = threading.Event()

    def consumer() -> None:
        ev.wait()
        observed.update(shared)

    def producer() -> None:
        acc = 0
        # 300 loop iterations => 600+ thread-local LINE events before the handoff
        for i in range(300):
            acc = (acc + i * 3 + 1) & 0xFFFF
        _ = acc
        shared["write_1"] = 1
        ev.set()
        shared["write_2"] = 2

    c = threading.Thread(target=consumer)
    p = threading.Thread(target=producer)
    c.start()
    p.start()
    c.join()
    p.join()
    assert observed.get("write_1") == 1, f"Missing write_1: {observed}"
    assert observed.get("write_2") == 2, (
        f"Caught producer-consumer window between event.set() and write_2: {observed}"
    )


def _producer_consumer_delayed_window() -> None:
    """Race only triggers if consumer runs 2..5 steps AFTER event.set() and BEFORE commit."""
    shared: dict[str, int] = {"ready": 0, "unsafe": 0}
    observed: list[int] = []
    ev = threading.Event()

    def consumer() -> None:
        ev.wait()
        observed.append(shared["unsafe"])

    def producer() -> None:
        acc = 0
        for i in range(260):
            acc += i
        _ = acc
        shared["ready"] = 1
        ev.set()
        step_a = 1
        step_b = step_a + 1
        shared["unsafe"] = step_b  # transient bad state after event.set()
        shared["unsafe"] = 0       # restored right after

    c = threading.Thread(target=consumer)
    p = threading.Thread(target=producer)
    c.start()
    p.start()
    c.join()
    p.join()
    assert observed == [0], f"Consumer observed transient unsafe window: {observed}"


def _sync_window_two_stage_race() -> None:
    """Two-stage sync race buried after 500+ thread-local lines per thread.

    Both producer and consumer execute 500+ thread-local lines first so standard
    line-based PCT burns its priority-change budget before reaching the sync window.
    In the sync window, producer publishes under lock, notifies/sets event, and
    commits in a subsequent step while consumer checks consistency immediately
    after the handoff.
    """
    shared: dict[str, int] = {"stage": 0, "committed": 0}
    observed: dict[str, int] = {}
    gate = threading.Event()
    handoff = threading.Event()
    lock = threading.Lock()

    def consumer() -> None:
        local = 0
        for i in range(260):
            local += i
        _ = local
        gate.set()
        handoff.wait()
        with lock:
            observed.update(shared)

    def producer() -> None:
        local = 0
        for i in range(260):
            local += i
        _ = local
        gate.wait()
        with lock:
            shared["stage"] = 1
        handoff.set()
        with lock:
            shared["committed"] = 1

    p = threading.Thread(target=producer)
    c = threading.Thread(target=consumer)
    p.start()
    c.start()
    p.join()
    c.join()
    if observed.get("stage") == 1:
        assert observed.get("committed") == 1, (
            f"Caught sync-window race before commit: {observed}"
        )


def test_wakeup_catches_needle_race_quickly_and_replays_bit_exact(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    project_root = Path(__file__).resolve().parent.parent

    # seed=0 is pure eager wakeup: catches immediate event.set() -> consumer handoff on seed 0
    failing_seed = None
    failing_dir = None
    failing_res = None
    for seed in range(5):
        rdir = tmp_path / f"wakeup-{seed}"
        res = RewindSession(
            run_dir=rdir,
            mode="run",
            strategy="wakeup",
            seed=seed,
            depth=3,
            include_paths=[project_root],
            project_root=project_root,
        ).run(_producer_consumer_needle_event)
        if res.status == "fail":
            failing_seed = seed
            failing_dir = rdir
            failing_res = res
            break

    assert failing_seed is not None and failing_dir is not None and failing_res is not None, (
        "Expected wakeup strategy to catch needle-in-a-haystack race within 5 seeds"
    )
    assert failing_seed == 0, f"Expected pure eager wakeup (seed=0) to catch on first seed, got seed={failing_seed}"

    # Bit-exact replay parity
    orig_sched_bytes = (failing_dir / "schedule.bin").read_bytes()
    for i in range(5):
        rep_dir = tmp_path / f"wakeup-replay-{i}"
        rep_res = RewindSession(
            run_dir=rep_dir,
            mode="replay",
            strategy="wakeup",
            seed=failing_seed,
            depth=3,
            include_paths=[project_root],
            project_root=project_root,
            parent_schedule_path=failing_dir / "schedule.bin",
        ).run(_producer_consumer_needle_event)
        assert rep_res.status == "fail"
        assert rep_res.event_hash == failing_res.event_hash
        assert rep_res.event_count == failing_res.event_count
        assert (rep_dir / "schedule.bin").read_bytes() == orig_sched_bytes


def test_wakeup_seeded_skip_catches_post_handoff_window(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    project_root = Path(__file__).resolve().parent.parent

    # seed=0 runs consumer immediately before `shared["unsafe"] = step_b`, so it passes;
    # seed>0 explores bounded skip counts (1..K producer steps after event.set()) and catches it!
    r0 = RewindSession(
        run_dir=tmp_path / "delay-0",
        mode="run",
        strategy="wakeup",
        seed=0,
        depth=3,
        include_paths=[project_root],
        project_root=project_root,
    ).run(_producer_consumer_delayed_window)
    assert r0.status == "pass", f"Expected seed=0 pure eager wakeup to pass delayed window, got {r0}"

    failing_seed = None
    failing_dir = None
    failing_res = None
    for seed in range(1, 30):
        rdir = tmp_path / f"delay-{seed}"
        res = RewindSession(
            run_dir=rdir,
            mode="run",
            strategy="wakeup",
            seed=seed,
            depth=3,
            include_paths=[project_root],
            project_root=project_root,
        ).run(_producer_consumer_delayed_window)
        if res.status == "fail":
            failing_seed = seed
            failing_dir = rdir
            failing_res = res
            break

    assert failing_seed is not None and failing_dir is not None and failing_res is not None, (
        "Expected wakeup strategy (seed > 0) to catch 2..5 step post-handoff race"
    )

    rep_res = RewindSession(
        run_dir=tmp_path / "delay-replay",
        mode="replay",
        strategy="wakeup",
        seed=failing_seed,
        depth=3,
        include_paths=[project_root],
        project_root=project_root,
        parent_schedule_path=failing_dir / "schedule.bin",
    ).run(_producer_consumer_delayed_window)
    assert rep_res.status == "fail"
    assert rep_res.event_hash == failing_res.event_hash


def test_pct_sync_catches_sync_window_race_and_replays_bit_exact(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    project_root = Path(__file__).resolve().parent.parent

    failing_seed = None
    failing_dir = None
    failing_res = None
    sync_steps_seen: list[int] = []
    total_steps_seen: list[int] = []

    for seed in range(40):
        rdir = tmp_path / f"pct-sync-{seed}"
        sess = RewindSession(
            run_dir=rdir,
            mode="run",
            strategy="pct-sync",
            seed=seed,
            depth=3,
            include_paths=[project_root],
            project_root=project_root,
        )
        res = sess.run(_sync_window_two_stage_race)
        assert sess.scheduler is not None
        sync_steps_seen.append(sess.scheduler.sync_step)
        total_steps_seen.append(sess.scheduler.current_step)
        # Verify PCT change points were drawn in tight sync horizon (16..512)
        assert sess.scheduler._pct_initialized
        for cp in sess.scheduler._pct_change_points:
            assert 1 <= cp <= 512, f"Expected sync-focused horizon <= 512, got {cp}"
        if res.status == "fail" and failing_res is None:
            failing_seed = seed
            failing_dir = rdir
            failing_res = res
            break

    # Verify sync_step ignores thread-local STEP line events
    assert all(s < t for s, t in zip(sync_steps_seen, total_steps_seen)), (
        f"Expected sync_step < current_step, got sync={sync_steps_seen}, total={total_steps_seen}"
    )
    assert max(sync_steps_seen) < 40, f"Expected tight sync_step count, got {sync_steps_seen}"
    assert failing_seed is not None and failing_dir is not None and failing_res is not None, (
        "Expected pct-sync to catch sync-window race reliably"
    )

    # Bit-exact replay parity
    orig_sched_bytes = (failing_dir / "schedule.bin").read_bytes()
    for i in range(5):
        rep_dir = tmp_path / f"pct-sync-replay-{i}"
        rep_res = RewindSession(
            run_dir=rep_dir,
            mode="replay",
            strategy="pct-sync",
            seed=failing_seed,
            depth=3,
            include_paths=[project_root],
            project_root=project_root,
            parent_schedule_path=failing_dir / "schedule.bin",
        ).run(_sync_window_two_stage_race)
        assert rep_res.status == "fail"
        assert rep_res.event_hash == failing_res.event_hash
        assert rep_res.event_count == failing_res.event_count
        assert (rep_dir / "schedule.bin").read_bytes() == orig_sched_bytes

    # Fork from midpoint must replay prefix identically
    fork_step = max(1, failing_res.steps // 2)
    fork_dir = tmp_path / "pct-sync-fork"
    fork_res = RewindSession(
        run_dir=fork_dir,
        mode="fork",
        strategy="pct-sync",
        seed=777,
        depth=3,
        fork_from_step=fork_step,
        include_paths=[project_root],
        project_root=project_root,
        parent_schedule_path=failing_dir / "schedule.bin",
    ).run(_sync_window_two_stage_race)
    assert fork_res.status in ("pass", "fail")


def test_wakeup_covers_all_handoff_primitives_and_asyncio(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    project_root = Path(__file__).resolve().parent.parent

    def multi_handoff_workload() -> None:
        # 1. Condition.notify_all waking multiple waiters
        cond = threading.Condition()
        woken: list[int] = []
        ready_count = 0

        def waiter(idx: int) -> None:
            nonlocal ready_count
            with cond:
                ready_count += 1
                cond.wait()
                woken.append(idx)

        ws = [threading.Thread(target=waiter, args=(i,)) for i in range(2)]
        for w in ws:
            w.start()
        while True:
            with cond:
                if ready_count == 2:
                    cond.notify_all()
                    break
        for w in ws:
            w.join()
        assert sorted(woken) == [0, 1]

        # 2. Semaphore & BoundedSemaphore & Queue & Lock release handoffs
        sem = threading.BoundedSemaphore(1)
        sem.acquire()
        q: queue.Queue[int] = queue.Queue(maxsize=1)
        lock = threading.Lock()
        lock.acquire()

        def helper() -> None:
            sem.acquire()
            q.put(123)
            with lock:
                pass
            sem.release()

        ht = threading.Thread(target=helper)
        ht.start()
        sem.release()
        assert q.get() == 123
        lock.release()
        ht.join()

        # 3. Asyncio task wakeups
        async def async_main() -> None:
            ev = asyncio.Event()
            seen: list[str] = []

            async def t_wait() -> None:
                await ev.wait()
                seen.append("woken")

            async def t_set() -> None:
                await asyncio.sleep(0)
                ev.set()
                await asyncio.sleep(0)
                seen.append("setter")

            await asyncio.gather(t_wait(), t_set())
            assert set(seen) == {"woken", "setter"}

        asyncio.run(async_main())

    for seed in (0, 1, 2):
        r1 = RewindSession(
            run_dir=tmp_path / f"multi-{seed}-a",
            mode="run",
            strategy="wakeup",
            seed=seed,
            include_paths=[project_root],
            project_root=project_root,
        ).run(multi_handoff_workload)
        r2 = RewindSession(
            run_dir=tmp_path / f"multi-{seed}-b",
            mode="run",
            strategy="wakeup",
            seed=seed,
            include_paths=[project_root],
            project_root=project_root,
        ).run(multi_handoff_workload)
        assert r1.status == "pass", f"seed={seed} failed: {r1.failure}"
        assert r1.event_hash == r2.event_hash


def test_worker_config_accepts_wakeup_and_pct_sync(tmp_path: Path) -> None:
    for strat in ("wakeup", "pct-sync"):
        cfg_path = tmp_path / f"cfg-{strat}.json"
        cfg_path.write_text(
            json.dumps(
                {
                    "runId": f"run-{strat}",
                    "runDir": str(tmp_path / f"run-{strat}"),
                    "mode": "run",
                    "strategy": strat,
                    "seed": 0,
                    "depth": 3,
                    "maxSteps": 10000,
                    "timeoutVirtualNs": 1000000000,
                    "target": "tests/test_counter.py",
                }
            ),
            encoding="utf-8",
        )
        cfg = read_worker_config(cfg_path)
        assert cfg.strategy == strat

    bad_cfg = tmp_path / "cfg-bad.json"
    bad_cfg.write_text(
        json.dumps(
            {
                "runId": "run-bad",
                "runDir": str(tmp_path / "run-bad"),
                "strategy": "nonexistent",
                "target": "tests/test_counter.py",
            }
        ),
        encoding="utf-8",
    )
    with pytest.raises(ValueError, match="Unsupported strategy"):
        read_worker_config(bad_cfg)


@rewindpy.check(seeds=4, strategy="wakeup", depth=3)
def test_decorator_wakeup_smoke() -> None:
    ev = threading.Event()
    out: list[int] = []

    def worker() -> None:
        ev.wait()
        out.append(1)

    t = threading.Thread(target=worker)
    t.start()
    ev.set()
    t.join()
    assert out == [1]


@rewindpy.check(seeds=4, strategy="pct-sync", depth=3)
def test_decorator_pct_sync_smoke() -> None:
    lock = threading.Lock()
    out: list[int] = []

    def worker(val: int) -> None:
        with lock:
            out.append(val)

    t1 = threading.Thread(target=worker, args=(1,))
    t2 = threading.Thread(target=worker, args=(2,))
    t1.start()
    t2.start()
    t1.join()
    t2.join()
    assert sorted(out) == [1, 2]
