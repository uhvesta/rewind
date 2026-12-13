"""Deterministic asyncio task scheduling, virtual-time timers, and replay tests."""

from __future__ import annotations

import asyncio
from pathlib import Path

import pytest

import rewindpy
from rewindpy._orig import orig_BaseEventLoop_run_once, orig_monotonic
from rewindpy.patch import install_patches, uninstall_patches
from rewindpy.runtime import RewindSession
from rewindpy.scheduler import get_active_scheduler


def test_asyncio_counter_buggy() -> None:
    """Await-point read/sleep/write pattern that CPython's FIFO loop can never interleave badly.

    It passes unpatched and under rewindpy's default (CPython-faithful) loop; only the
    opt-in ``asyncio-order-chaos`` fault mode manufactures the lost update (see below).
    """

    async def main() -> None:
        state = {"n": 0}

        async def worker(*, warmup_yields: int = 0) -> None:
            for _ in range(warmup_yields):
                await asyncio.sleep(0)
            for _ in range(5):
                val = state["n"]
                await asyncio.sleep(0)
                state["n"] = val + 1

        t1 = asyncio.create_task(worker(warmup_yields=0))
        t2 = asyncio.create_task(worker(warmup_yields=5))
        await asyncio.gather(t1, t2)
        assert state["n"] == 10, f"Lost update: expected 10, got {state['n']}"

    asyncio.run(main())


@rewindpy.check(seeds=50, strategy="pct", depth=3)
def test_asyncio_counter_fixed() -> None:
    """Same await-point counter protected by asyncio.Lock passes 50/50 seeds."""

    async def main() -> None:
        state = {"n": 0}
        lock = asyncio.Lock()

        async def worker() -> None:
            for _ in range(5):
                async with lock:
                    val = state["n"]
                    await asyncio.sleep(0)
                    state["n"] = val + 1

        t1 = asyncio.create_task(worker())
        t2 = asyncio.create_task(worker())
        await asyncio.gather(t1, t2)
        assert state["n"] == 10, f"Expected 10, got {state['n']}"

    asyncio.run(main())


def test_asyncio_lost_update_exploration_and_replay(tmp_path: Path) -> None:
    """Default mode keeps CPython's FIFO loop (no lost update on any seed); the opt-in
    asyncio-order-chaos mode explores non-FIFO orders, finds it, and replays bit-exact."""
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    project_root = Path(__file__).resolve().parent.parent

    def buggy_workload() -> None:
        async def main() -> None:
            state = {"n": 0}

            async def worker(*, warmup_yields: int = 0) -> None:
                for _ in range(warmup_yields):
                    await asyncio.sleep(0)
                for _ in range(5):
                    val = state["n"]
                    await asyncio.sleep(0)
                    state["n"] = val + 1

            t1 = asyncio.create_task(worker(warmup_yields=0))
            t2 = asyncio.create_task(worker(warmup_yields=5))
            await asyncio.gather(t1, t2)
            assert state["n"] == 10, f"Lost update: expected 10, got {state['n']}"

        asyncio.run(main())

    # Default mode: CPython semantics (call_soon FIFO), so the race cannot occur.
    for seed in range(20):
        res = RewindSession(
            run_dir=tmp_path / f"default-{seed}",
            mode="run",
            strategy="pct",
            seed=seed,
            depth=3,
            include_paths=[project_root],
            project_root=project_root,
        ).run(buggy_workload)
        assert res.status == "pass", f"seed {seed}: default mode must match CPython FIFO"

    chaos = ["asyncio-order-chaos"]
    hashes: set[str] = set()
    failing_seed = None
    failing_res = None
    failing_dir = None
    passing_count = 0

    for seed in range(20):
        rdir = tmp_path / f"run-{seed}"
        res = RewindSession(
            run_dir=rdir,
            mode="run",
            strategy="pct",
            seed=seed,
            depth=3,
            include_paths=[project_root],
            project_root=project_root,
            fault_inject=chaos,
        ).run(buggy_workload)
        hashes.add(res.event_hash)
        if res.status == "fail" and failing_res is None:
            failing_seed = seed
            failing_res = res
            failing_dir = rdir
        elif res.status == "pass":
            passing_count += 1

    assert len(hashes) >= 2, "Expected rewindpy to explore multiple distinct asyncio interleavings"
    assert failing_seed is not None and failing_res is not None and failing_dir is not None, (
        "Expected at least one seed to catch lost update"
    )
    assert passing_count >= 1, "Expected at least one passing interleaving too"

    # Bit-exact replay parity
    orig_sched_bytes = (failing_dir / "schedule.bin").read_bytes()
    rep_dir = tmp_path / "replay"
    rep_res = RewindSession(
        run_dir=rep_dir,
        mode="replay",
        strategy="pct",
        seed=failing_seed,
        include_paths=[project_root],
        project_root=project_root,
        parent_schedule_path=failing_dir / "schedule.bin",
        fault_inject=chaos,
    ).run(buggy_workload)

    assert rep_res.status == "fail"
    assert rep_res.event_hash == failing_res.event_hash
    assert rep_res.event_count == failing_res.event_count
    assert (rep_dir / "schedule.bin").read_bytes() == orig_sched_bytes

    # Fork from midpoint step produces a valid deterministic run
    fork_step = max(1, failing_res.steps // 2)
    fork_res = RewindSession(
        run_dir=tmp_path / "fork",
        mode="fork",
        strategy="pct",
        seed=999,
        depth=3,
        fork_from_step=fork_step,
        parent_schedule_path=failing_dir / "schedule.bin",
        include_paths=[project_root],
        project_root=project_root,
        fault_inject=chaos,
    ).run(buggy_workload)
    assert fork_res.status in ("pass", "fail")


@rewindpy.check(seeds=10, strategy="pct", depth=3)
def test_asyncio_virtual_time_sleep_and_wait_for() -> None:
    """asyncio.sleep(10.0), wait_for(timeout=1.0), call_later, and call_at run on virtual clock."""

    async def main() -> None:
        loop = asyncio.get_running_loop()
        wall_start = orig_monotonic()

        # 1. wait_for times out deterministically after ~1.0s virtual time
        t0 = loop.time()
        with pytest.raises(TimeoutError):
            await asyncio.wait_for(asyncio.sleep(10.0), timeout=1.0)
        dt_timeout = loop.time() - t0
        assert 0.99 <= dt_timeout < 2.0

        # 2. Direct asyncio.sleep(10.0) advances virtual clock without real delay
        t1 = loop.time()
        await asyncio.sleep(10.0)
        dt_sleep = loop.time() - t1
        assert dt_sleep >= 9.99

        # 3. call_later / call_at fire in virtual time order
        fired: list[str] = []
        done = asyncio.Event()
        now = loop.time()
        loop.call_at(now + 2.0, lambda: (fired.append("at"), done.set()))
        loop.call_later(0.5, fired.append, "later")
        await done.wait()
        assert fired == ["later", "at"]

        wall_elapsed = orig_monotonic() - wall_start
        assert wall_elapsed < 0.5, f"Expected virtual-time asyncio timers < 0.5s wall time, got {wall_elapsed:.3f}s"

    asyncio.run(main())


@rewindpy.check(seeds=20, strategy="pct", depth=3)
def test_asyncio_queue_producer_consumer() -> None:
    """Multi-task asyncio.Queue producer/consumer completes cleanly across deterministic interleavings."""

    async def main() -> None:
        q: asyncio.Queue[int] = asyncio.Queue(maxsize=2)
        consumed: list[int] = []

        async def producer(start: int, count: int) -> None:
            for item in range(start, start + count):
                await q.put(item)
                await asyncio.sleep(0)

        async def consumer() -> None:
            while True:
                item = await q.get()
                try:
                    if item < 0:
                        return
                    consumed.append(item)
                    await asyncio.sleep(0)
                finally:
                    q.task_done()

        c1 = asyncio.create_task(consumer())
        c2 = asyncio.create_task(consumer())
        p1 = asyncio.create_task(producer(0, 5))
        p2 = asyncio.create_task(producer(5, 5))

        await asyncio.gather(p1, p2)
        await q.join()
        await q.put(-1)
        await q.put(-1)
        await asyncio.gather(c1, c2)

        assert sorted(consumed) == list(range(10))

    asyncio.run(main())


def test_asyncio_uninstall_restores_run_once() -> None:
    """uninstall_patches() restores asyncio.BaseEventLoop._run_once cleanly."""
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    install_patches()
    assert asyncio.BaseEventLoop._run_once is not orig_BaseEventLoop_run_once
    uninstall_patches()
    try:
        assert asyncio.BaseEventLoop._run_once is orig_BaseEventLoop_run_once
    finally:
        install_patches()
