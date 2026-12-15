"""Deterministic tests for Rewind v2 chaos modes, strategies, asyncio/futures interleaving, and context leak checks."""

from __future__ import annotations

import asyncio
import asyncio.locks
import asyncio.queues
import asyncio.runners
import asyncio.tasks
import concurrent.futures
import concurrent.futures._base
import concurrent.futures.thread
import contextvars
import json
import os
import queue
import subprocess
import sys
import threading
from pathlib import Path
from typing import Any, Callable

import pytest

import rewindpy
from rewindpy import _orig
from rewindpy.patch import install_patches, uninstall_patches
from rewindpy.protocol import VALID_STRATEGIES, WorkerResult, read_worker_config
from rewindpy.runtime import RewindSession
from rewindpy.scheduler import get_active_scheduler


def _project_root() -> Path:
    return Path(__file__).resolve().parent.parent


def _read_events(run_dir: Path) -> list[dict[str, Any]]:
    lines = (run_dir / "events.jsonl").read_text(encoding="utf-8").splitlines()
    return [json.loads(line) for line in lines if line.strip()]


def _run_session(
    run_dir: Path,
    fn: Callable[[], Any],
    *,
    mode: str = "run",
    strategy: str = "pct",
    seed: int = 0,
    depth: int = 3,
    fork_from_step: int | None = None,
    parent_schedule_path: Path | None = None,
    preempt_on: str | None = None,
    spurious_wakeups: bool = False,
    stale_reads: bool = False,
    timeout_chaos: bool = False,
    interrupt_chaos: bool = False,
    check_resource_leaks: bool = False,
    fault_inject: list[str] | None = None,
) -> WorkerResult:
    root = _project_root()
    extra_kwargs: dict[str, Any] = {}
    if preempt_on is not None:
        extra_kwargs["preempt_on"] = preempt_on
    if fault_inject:
        extra_kwargs["fault_inject"] = fault_inject
    return RewindSession(
        run_dir=run_dir,
        mode=mode,
        strategy=strategy,
        seed=seed,
        depth=depth,
        include_paths=[root],
        project_root=root,
        fork_from_step=fork_from_step,
        parent_schedule_path=parent_schedule_path,
        spurious_wakeups=spurious_wakeups,
        stale_reads=stale_reads,
        timeout_chaos=timeout_chaos,
        interrupt_chaos=interrupt_chaos,
        check_resource_leaks=check_resource_leaks,
        **extra_kwargs,
    ).run(fn)


def _assert_replay_parity(
    run_dir: Path,
    orig_res: WorkerResult,
    fn: Callable[[], Any],
    replay_dir: Path,
    **session_kwargs: Any,
) -> None:
    rep = _run_session(
        replay_dir,
        fn,
        mode="replay",
        parent_schedule_path=run_dir / "schedule.bin",
        **session_kwargs,
    )
    assert rep.status == orig_res.status
    assert rep.event_hash == orig_res.event_hash
    assert rep.event_count == orig_res.event_count
    assert (replay_dir / "schedule.bin").read_bytes() == (run_dir / "schedule.bin").read_bytes()


# ----------------------------------------------------------------------
# 1. Config, Decorator, Worker, and CLI Parsing
# ----------------------------------------------------------------------


def test_worker_config_and_decorator_v2_fields(tmp_path: Path) -> None:
    assert "starve" in VALID_STRATEGIES

    cfg_default = tmp_path / "default.json"
    cfg_default.write_text(
        json.dumps(
            {
                "runId": "r-def",
                "runDir": str(tmp_path / "r-def"),
                "target": "tests/test_counter.py",
            }
        ),
        encoding="utf-8",
    )
    parsed_def = read_worker_config(cfg_default)
    assert parsed_def.spurious_wakeups is False
    assert parsed_def.stale_reads is False
    assert parsed_def.timeout_chaos is False
    assert parsed_def.interrupt_chaos is False

    cfg_full = tmp_path / "full.json"
    cfg_full.write_text(
        json.dumps(
            {
                "runId": "r-full",
                "runDir": str(tmp_path / "r-full"),
                "strategy": "starve",
                "target": "tests/test_counter.py",
                "spuriousWakeups": True,
                "staleReads": True,
                "timeoutChaos": True,
                "interruptChaos": True,
            }
        ),
        encoding="utf-8",
    )
    parsed_full = read_worker_config(cfg_full)
    assert parsed_full.strategy == "starve"
    assert parsed_full.spurious_wakeups is True
    assert parsed_full.stale_reads is True
    assert parsed_full.timeout_chaos is True
    assert parsed_full.interrupt_chaos is True

    @rewindpy.check(
        seeds=2,
        strategy="starve",
        spurious_wakeups=True,
        stale_reads=True,
        timeout_chaos=True,
        interrupt_chaos=True,
    )
    def sample() -> None:
        pass

    cfg = getattr(sample, "_rewind_config")
    assert cfg["strategy"] == "starve"
    assert cfg["spurious_wakeups"] is True
    assert cfg["stale_reads"] is True
    assert cfg["timeout_chaos"] is True
    assert cfg["interrupt_chaos"] is True


def test_worker_and_pytest_cli_v2_chaos_flags(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    # End-to-end python -m rewindpy.worker with all v2 chaos flags + starve
    target_file = tmp_path / "test_worker_v2.py"
    target_file.write_text(
        "\n".join(
            [
                "import threading",
                "def test_smoke():",
                "    cond = threading.Condition()",
                "    lock = threading.Lock()",
                "    started = threading.Event()",
                "    ready = False",
                "    def setter():",
                "        nonlocal ready",
                "        started.wait()",
                "        with cond:",
                "            ready = True",
                "            cond.notify_all()",
                "    t = threading.Thread(target=setter)",
                "    t.start()",
                "    with cond:",
                "        started.set()",
                "        while not ready:",
                "            cond.wait(timeout=0.5)",
                "    t.join()",
                "    # Ensure spurious_wakeup & timeout_chaos fire deterministically on seed=0",
                "    cond2 = threading.Condition()",
                "    with cond2:",
                "        for _ in range(8):",
                "            cond2.wait(timeout=0.001)",
                "    for _ in range(8):",
                "        if lock.acquire(timeout=0.5):",
                "            lock.release()",
            ]
        )
        + "\n",
        encoding="utf-8",
    )

    worker_run_dir = tmp_path / "worker-run"
    cfg_path = tmp_path / "worker-v2.json"
    cfg_path.write_text(
        json.dumps(
            {
                "runId": "worker-v2",
                "runDir": str(worker_run_dir),
                "mode": "run",
                "strategy": "starve",
                "seed": 1,
                "depth": 3,
                "maxSteps": 10000,
                "timeoutVirtualNs": 30_000_000_000,
                "target": str(target_file),
                "targetKind": "pytest",
                "projectRoot": str(tmp_path),
                "spuriousWakeups": True,
                "staleReads": True,
                "timeoutChaos": True,
                "interruptChaos": True,
            }
        ),
        encoding="utf-8",
    )
    env = dict(os.environ)
    env["REWIND_CONFIG"] = str(cfg_path)
    worker_cp = subprocess.run(
        [sys.executable, "-m", "rewindpy.worker"],
        env=env,
        capture_output=True,
        text=True,
    )
    assert worker_cp.returncode == 0, worker_cp.stdout + worker_cp.stderr
    worker_result = json.loads((worker_run_dir / ".worker_result.json").read_text(encoding="utf-8"))
    assert worker_result["status"] == "pass"

    # End-to-end python -m pytest CLI flags
    store_dir = tmp_path / "cli-store"
    cli_cp = subprocess.run(
        [
            sys.executable,
            "-m",
            "pytest",
            "-q",
            "-p",
            "no:cacheprovider",
            "--rewind",
            "--rewind-seed=0",
            "--rewind-seeds=1",
            "--rewind-strategy=starve",
            "--rewind-spurious-wakeups",
            "--rewind-timeout-chaos",
            "--rewind-stale-reads",
            "--rewind-interrupt-chaos",
            f"--rewind-store={store_dir}",
            str(target_file),
        ],
        capture_output=True,
        text=True,
    )
    assert cli_cp.returncode == 0, cli_cp.stdout + cli_cp.stderr
    cli_events = _read_events(next(store_dir.glob("*test_smoke*-seed-0")))
    assert any(ev["op"] == "chaos.spurious_wakeup" for ev in cli_events)
    assert any(ev["op"] == "chaos.timeout" for ev in cli_events)


# ----------------------------------------------------------------------
# 2. Spurious Wakeups (threading.Condition & asyncio.Condition)
# ----------------------------------------------------------------------


def test_spurious_wakeups_threading_and_asyncio_condition(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    def buggy_threading_cond() -> None:
        cond = threading.Condition()
        ready = False

        def notifier() -> None:
            nonlocal ready
            for _ in range(4):
                pass
            with cond:
                ready = True
                cond.notify()

        t = threading.Thread(target=notifier)
        t.start()
        with cond:
            if not ready:
                cond.wait()
            assert ready, "buggy if-instead-of-while woke up before predicate became true"
        t.join()

    def fixed_threading_cond() -> None:
        cond = threading.Condition()
        ready = False

        def notifier() -> None:
            nonlocal ready
            with cond:
                ready = True
                cond.notify_all()

        t = threading.Thread(target=notifier)
        t.start()
        with cond:
            while not ready:
                cond.wait()
            assert cond.wait_for(lambda: ready)
        t.join()

    def buggy_asyncio_cond() -> None:
        async def main() -> None:
            cond = asyncio.Condition()
            ready = False

            async def notifier() -> None:
                nonlocal ready
                await asyncio.sleep(0)
                async with cond:
                    ready = True
                    cond.notify()

            task = asyncio.create_task(notifier())
            async with cond:
                if not ready:
                    await cond.wait()
                assert ready, "asyncio if-instead-of-while woke up before predicate became true"
            await task

        asyncio.run(main())

    def fixed_asyncio_cond() -> None:
        async def main() -> None:
            cond = asyncio.Condition()
            ready = False

            async def notifier() -> None:
                nonlocal ready
                await asyncio.sleep(0)
                async with cond:
                    ready = True
                    cond.notify_all()

            task = asyncio.create_task(notifier())
            async with cond:
                while not ready:
                    await cond.wait()
                assert await cond.wait_for(lambda: ready)
            await task

        asyncio.run(main())

    # Catch threading.Condition bug + replay parity
    th_fail_dir: Path | None = None
    th_fail_res: WorkerResult | None = None
    th_fail_seed = -1
    for seed in range(6):
        rdir = tmp_path / f"spur-th-fail-{seed}"
        res = _run_session(rdir, buggy_threading_cond, seed=seed, spurious_wakeups=True)
        if res.status == "fail":
            th_fail_dir = rdir
            th_fail_res = res
            th_fail_seed = seed
            break
    assert th_fail_dir is not None and th_fail_res is not None
    assert any(ev["op"] == "chaos.spurious_wakeup" for ev in _read_events(th_fail_dir))
    _assert_replay_parity(
        th_fail_dir,
        th_fail_res,
        buggy_threading_cond,
        tmp_path / "spur-th-replay",
        seed=th_fail_seed,
        spurious_wakeups=True,
    )

    # Fixed threading.Condition passes cleanly across seeds
    for seed in range(4):
        res_ok = _run_session(
            tmp_path / f"spur-th-ok-{seed}", fixed_threading_cond, seed=seed, spurious_wakeups=True
        )
        assert res_ok.status == "pass", f"seed={seed}: {res_ok.failure}"

    # Catch asyncio.Condition bug + replay parity
    as_fail_dir: Path | None = None
    as_fail_res: WorkerResult | None = None
    as_fail_seed = -1
    for seed in range(6):
        rdir = tmp_path / f"spur-as-fail-{seed}"
        res = _run_session(rdir, buggy_asyncio_cond, seed=seed, spurious_wakeups=True)
        if res.status == "fail":
            as_fail_dir = rdir
            as_fail_res = res
            as_fail_seed = seed
            break
    assert as_fail_dir is not None and as_fail_res is not None
    assert any(
        ev["op"] == "chaos.spurious_wakeup" and ev["detail"] == "asyncio.Condition.wait"
        for ev in _read_events(as_fail_dir)
    )
    _assert_replay_parity(
        as_fail_dir,
        as_fail_res,
        buggy_asyncio_cond,
        tmp_path / "spur-as-replay",
        seed=as_fail_seed,
        spurious_wakeups=True,
    )

    # Fixed asyncio.Condition passes cleanly
    for seed in range(4):
        res_ok = _run_session(
            tmp_path / f"spur-as-ok-{seed}", fixed_asyncio_cond, seed=seed, spurious_wakeups=True
        )
        assert res_ok.status == "pass", f"seed={seed}: {res_ok.failure}"


# ----------------------------------------------------------------------
# 3. Timeout Chaos (Every Timed Primitive + Replay Parity)
# ----------------------------------------------------------------------


def test_timeout_chaos_covers_all_timed_primitives_and_replays(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    observed_timeouts: set[str] = set()

    def timeout_tolerant_all_primitives() -> None:
        lock = threading.Lock()
        for _ in range(8):
            if not lock.acquire(timeout=1.0):
                observed_timeouts.add("lock")
            else:
                lock.release()

        rlock = threading.RLock()
        for _ in range(8):
            if not rlock.acquire(timeout=1.0):
                observed_timeouts.add("rlock")
            else:
                rlock.release()

        cond = threading.Condition()
        for _ in range(8):
            with cond:
                if not cond.wait(timeout=1.0):
                    observed_timeouts.add("cond.wait")
                if not cond.wait_for(lambda: False, timeout=1.0):
                    observed_timeouts.add("cond.wait_for")

        ev = threading.Event()
        for _ in range(8):
            if not ev.wait(timeout=1.0):
                observed_timeouts.add("event")

        sem = threading.Semaphore(1)
        for _ in range(8):
            if not sem.acquire(timeout=1.0):
                observed_timeouts.add("sem")
            else:
                sem.release()

        q_empty: queue.Queue[int] = queue.Queue(maxsize=1)
        for _ in range(8):
            try:
                q_empty.get(timeout=1.0)
            except queue.Empty:
                observed_timeouts.add("queue.get")

        q_full: queue.Queue[int] = queue.Queue(maxsize=1)
        q_full.put(1)
        for _ in range(8):
            try:
                q_full.put(2, timeout=1.0)
            except queue.Full:
                observed_timeouts.add("queue.put")

        async def async_timeouts() -> None:
            for _ in range(8):
                try:
                    await asyncio.wait_for(asyncio.sleep(10.0), timeout=1.0)
                except (asyncio.TimeoutError, TimeoutError):
                    observed_timeouts.add("asyncio.wait_for")

        asyncio.run(async_timeouts())

    run_dir = tmp_path / "timeout-all"
    res = _run_session(run_dir, timeout_tolerant_all_primitives, seed=3, timeout_chaos=True)
    assert res.status == "pass", res.failure
    assert observed_timeouts == {
        "lock",
        "rlock",
        "cond.wait",
        "cond.wait_for",
        "event",
        "sem",
        "queue.get",
        "queue.put",
        "asyncio.wait_for",
    }

    events = _read_events(run_dir)
    timeout_details = {ev["detail"] for ev in events if ev["op"] == "chaos.timeout"}
    assert {"lock.acquire", "cond.wait", "event.wait", "sem.acquire", "asyncio.wait_for"}.issubset(
        timeout_details
    )

    _assert_replay_parity(
        run_dir,
        res,
        timeout_tolerant_all_primitives,
        tmp_path / "timeout-all-replay",
        seed=3,
        timeout_chaos=True,
    )

    # Unguarded caller assumption must fail under timeout_chaos
    def unguarded_caller() -> None:
        lock = threading.Lock()
        for _ in range(16):
            assert lock.acquire(timeout=1.0), "unguarded lock.acquire(timeout=...) failed"
            lock.release()

    fail_res = _run_session(tmp_path / "timeout-unguarded", unguarded_caller, seed=0, timeout_chaos=True)
    assert fail_res.status == "fail"
    assert fail_res.failure is not None
    assert "unguarded lock.acquire" in fail_res.failure.message


# ----------------------------------------------------------------------
# 4. Starvation Strategy ("starve")
# ----------------------------------------------------------------------


def test_starve_strategy_rotates_victims_catches_race_and_forks(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    def three_worker_trace() -> None:
        bar = threading.Barrier(3)

        def worker() -> None:
            bar.wait()
            acc = 0
            for i in range(45):
                acc += i
            _ = acc

        ts = [threading.Thread(target=worker) for _ in range(3)]
        for t in ts:
            t.start()
        for t in ts:
            t.join()

    # Verify across seeds 0, 1, 2 that a runnable victim is starved 16..64 consecutive steps
    # and the initial victim rotates across seeds.
    first_victims: set[str] = set()
    for seed in (0, 1, 2):
        rdir = tmp_path / f"starve-trace-{seed}"
        res = _run_session(rdir, three_worker_trace, strategy="starve", seed=seed, preempt_on="line")
        assert res.status == "pass", res.failure

        events = _read_events(rdir)
        # Find where the 3rd worker passes the barrier so all 3 workers (T1, T2, T3) are runnable
        barrier_indices = [i for i, ev in enumerate(events) if ev["op"] == "barrier.wait"]
        assert barrier_indices
        start_idx = barrier_indices[-1] + 1
        worker_tids = ("T1", "T2", "T3")
        post_barrier_tids = [
            ev["tid"] for ev in events[start_idx:] if ev["tid"] in worker_tids and ev["kind"] == "STEP"
        ]
        # During the first starvation window, one victim takes 0 steps while siblings advance >= 16 steps
        first_seen_pos = {tid: post_barrier_tids.index(tid) for tid in worker_tids}
        starved_tids = {tid: pos for tid, pos in first_seen_pos.items() if pos >= 16}
        assert starved_tids, (
            f"seed={seed}: expected a runnable victim starved >=16 steps, got {first_seen_pos}"
        )
        victim_tid = min(starved_tids, key=lambda tid: starved_tids[tid])
        first_victims.add(victim_tid)

    assert len(first_victims) == 3, f"Expected victim rotation across seeds 0,1,2, got {first_victims}"

    # Starvation-exposed race: worker_a expects to finish within 50 sibling steps after barrier
    def starvation_race() -> None:
        bar = threading.Barrier(2)
        state = {"done": False, "sibling_ticks": 0}
        errors: list[BaseException] = []

        def worker_a() -> None:
            bar.wait()
            acc = 0
            for i in range(8):
                acc += i
            _ = acc
            state["done"] = True

        def worker_b() -> None:
            bar.wait()
            for _ in range(25):
                state["sibling_ticks"] += 1
            try:
                assert state["done"], (
                    f"Caught starvation race: worker_a still not done after {state['sibling_ticks']} sibling ticks"
                )
            except BaseException as exc:
                errors.append(exc)

        ta = threading.Thread(target=worker_a)
        tb = threading.Thread(target=worker_b)
        ta.start()
        tb.start()
        ta.join()
        tb.join()
        if errors:
            raise errors[0]

    fail_dir: Path | None = None
    fail_res: WorkerResult | None = None
    fail_seed = -1
    for seed in range(4):
        rdir = tmp_path / f"starve-race-{seed}"
        res = _run_session(rdir, starvation_race, strategy="starve", seed=seed)
        if res.status == "fail":
            fail_dir = rdir
            fail_res = res
            fail_seed = seed
            break
    assert fail_dir is not None and fail_res is not None
    _assert_replay_parity(
        fail_dir,
        fail_res,
        starvation_race,
        tmp_path / "starve-race-replay",
        strategy="starve",
        seed=fail_seed,
    )

    # Deterministic FORK before the starvation window with a different seed changes post-fork event_hash
    fork_step = max(1, fail_res.steps // 6)
    fork_a = _run_session(
        tmp_path / "starve-fork-a",
        starvation_race,
        mode="fork",
        strategy="starve",
        seed=fail_seed + 1,
        fork_from_step=fork_step,
        parent_schedule_path=fail_dir / "schedule.bin",
    )
    fork_b = _run_session(
        tmp_path / "starve-fork-b",
        starvation_race,
        mode="fork",
        strategy="starve",
        seed=fail_seed + 1,
        fork_from_step=fork_step,
        parent_schedule_path=fail_dir / "schedule.bin",
    )
    assert fork_a.event_hash == fork_b.event_hash
    assert fork_a.event_hash != fail_res.event_hash


# ----------------------------------------------------------------------
# 5. Asyncio Wait-Queue Interleaving & TaskGroup Cancellation Ordering
# ----------------------------------------------------------------------


def test_asyncio_primitives_interleaving_taskgroup_and_replay(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    # 1. Combined workload covering Lock, Event, Condition, Semaphore, BoundedSemaphore, Queue, Barrier
    def asyncio_primitives_workload() -> dict[str, list[int]]:
        async def main() -> dict[str, list[int]]:
            results: dict[str, list[int]] = {}

            # Lock wait queue
            lock = asyncio.Lock()
            lock_order: list[int] = []
            await lock.acquire()

            async def lock_waiter(idx: int) -> None:
                async with lock:
                    lock_order.append(idx)
                    await asyncio.sleep(0)

            ltasks = [asyncio.create_task(lock_waiter(i)) for i in range(4)]
            while len(getattr(lock, "_waiters", None) or ()) < 4:
                await asyncio.sleep(0)
            lock.release()
            await asyncio.gather(*ltasks)
            results["lock"] = lock_order

            # Event wait queue
            ev = asyncio.Event()
            ev_order: list[int] = []

            async def ev_waiter(idx: int) -> None:
                await ev.wait()
                ev_order.append(idx)

            etasks = [asyncio.create_task(ev_waiter(i)) for i in range(4)]
            await asyncio.sleep(0)
            ev.set()
            await asyncio.gather(*etasks)
            results["event"] = ev_order

            # Condition wait queue
            cond = asyncio.Condition()
            cond_order: list[int] = []
            ready_cnt = 0

            async def cond_waiter(idx: int) -> None:
                nonlocal ready_cnt
                async with cond:
                    ready_cnt += 1
                    await cond.wait()
                    cond_order.append(idx)

            ctasks = [asyncio.create_task(cond_waiter(i)) for i in range(4)]
            while ready_cnt < 4:
                await asyncio.sleep(0)
            async with cond:
                cond.notify_all()
            await asyncio.gather(*ctasks)
            results["cond"] = cond_order

            # Semaphore & BoundedSemaphore wait queues
            for key, sem in (
                ("sem", asyncio.Semaphore(1)),
                ("bsem", asyncio.BoundedSemaphore(1)),
            ):
                s_order: list[int] = []
                await sem.acquire()

                async def sem_waiter(idx: int, s: asyncio.Semaphore = sem, out: list[int] = s_order) -> None:
                    async with s:
                        out.append(idx)

                stasks = [asyncio.create_task(sem_waiter(i)) for i in range(4)]
                await asyncio.sleep(0)
                sem.release()
                await asyncio.gather(*stasks)
                results[key] = s_order

            # Queue getter wait queue
            aq: asyncio.Queue[int] = asyncio.Queue(maxsize=1)
            q_order: list[int] = []

            async def q_getter(idx: int) -> None:
                _ = await aq.get()
                q_order.append(idx)

            qtasks = [asyncio.create_task(q_getter(i)) for i in range(4)]
            await asyncio.sleep(0)
            for val in range(4):
                await aq.put(val)
            await asyncio.gather(*qtasks)
            results["queue"] = q_order

            # Barrier (Python 3.11+)
            if hasattr(asyncio, "Barrier"):
                bar = asyncio.Barrier(3)
                b_order: list[int] = []

                async def b_worker(idx: int) -> None:
                    await bar.wait()
                    b_order.append(idx)

                await asyncio.gather(*(b_worker(i) for i in range(3)))
                results["barrier"] = b_order

            return results

        return asyncio.run(main())

    captured_prims: dict[str, list[int]] = {}

    def run_prims() -> None:
        captured_prims.clear()
        captured_prims.update(asyncio_primitives_workload())

    orders_by_prim: dict[str, set[tuple[int, ...]]] = {}
    first_dir = tmp_path / "asyncio-prims-0"
    first_res: WorkerResult | None = None
    for seed in range(8):
        rdir = tmp_path / f"asyncio-prims-{seed}"
        # CPython wakes these waiters FIFO; permuted wake orders exist only under the opt-in fault mode.
        res = _run_session(rdir, run_prims, seed=seed, fault_inject=["asyncio-order-chaos"])
        assert res.status == "pass", f"seed={seed}: {res.failure}"
        if seed == 0:
            first_res = res
        for key, val in captured_prims.items():
            orders_by_prim.setdefault(key, set()).add(tuple(val))

    for key in ("lock", "event", "cond", "sem", "bsem", "queue"):
        assert len(orders_by_prim[key]) > 1, f"Expected multiple orders for {key}, got {orders_by_prim[key]}"

    events0 = _read_events(first_dir)
    ops0 = {ev["op"] for ev in events0}
    expected_ops = {
        "asyncio.lock_wakeup",
        "asyncio.event_set",
        "asyncio.cond_notify",
        "asyncio.sem_wakeup",
        "asyncio.queue_wakeup",
    }
    if hasattr(asyncio, "Barrier"):
        expected_ops.add("asyncio.barrier_release")
    assert expected_ops.issubset(ops0)

    assert first_res is not None
    _assert_replay_parity(
        first_dir,
        first_res,
        run_prims,
        tmp_path / "asyncio-prims-replay",
        seed=0,
        fault_inject=["asyncio-order-chaos"],
    )

    # 2. TaskGroup sibling cancellation ordering (Python 3.11+)
    if hasattr(asyncio, "TaskGroup"):
        captured_tg: list[int] = []

        def taskgroup_cancel_order() -> None:
            cancel_order: list[int] = []

            async def sibling(idx: int) -> None:
                try:
                    await asyncio.sleep(10.0)
                except asyncio.CancelledError:
                    cancel_order.append(idx)
                    raise

            async def failing() -> None:
                await asyncio.sleep(0)
                raise RuntimeError("trigger tg abort")

            async def main() -> list[int]:
                try:
                    async with asyncio.TaskGroup() as tg:
                        for i in range(4):
                            tg.create_task(sibling(i))
                        tg.create_task(failing())
                except BaseExceptionGroup:
                    pass
                return cancel_order

            captured_tg[:] = asyncio.run(main())

        tg_orders: set[tuple[int, ...]] = set()
        tg_dir0 = tmp_path / "tg-0"
        tg_res0: WorkerResult | None = None
        for seed in range(8):
            rdir = tmp_path / f"tg-{seed}"
            res = _run_session(rdir, taskgroup_cancel_order, seed=seed)
            assert res.status == "pass", res.failure
            if seed == 0:
                tg_res0 = res
            tg_orders.add(tuple(captured_tg))

        assert len(tg_orders) > 1, f"Expected distinct TaskGroup cancel orders, got {tg_orders}"
        assert any(ev["op"] == "asyncio.tg_abort" for ev in _read_events(tg_dir0))
        assert tg_res0 is not None
        _assert_replay_parity(
            tg_dir0,
            tg_res0,
            taskgroup_cancel_order,
            tmp_path / "tg-replay",
            seed=0,
        )


# ----------------------------------------------------------------------
# 6. ContextVar & threading.local() Leak Detection
# ----------------------------------------------------------------------


def test_contextvar_and_tls_leak_detection_threadpool_and_asyncio(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    leaked_cv: contextvars.ContextVar[str] = contextvars.ContextVar("leaked_cv", default="clean")
    user_tls = threading.local()

    # 1. ThreadPoolExecutor worker reuse leaking ContextVar
    def pool_contextvar_leak() -> None:
        def task_dirty() -> None:
            leaked_cv.set("dirty")

        def task_next() -> str:
            return leaked_cv.get()

        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            pool.submit(task_dirty).result()
            pool.submit(task_next).result()

    cv_fail_dir = tmp_path / "pool-cv-leak"
    res_cv = _run_session(cv_fail_dir, pool_contextvar_leak, seed=0, check_resource_leaks=True)
    assert res_cv.status == "fail"
    assert res_cv.failure is not None
    assert res_cv.failure.kind == "resource_leak"
    assert any(ev["op"] == "diag.context_leak" for ev in _read_events(cv_fail_dir))
    _assert_replay_parity(
        cv_fail_dir,
        res_cv,
        pool_contextvar_leak,
        tmp_path / "pool-cv-leak-replay",
        seed=0,
        check_resource_leaks=True,
    )

    # 2. ThreadPoolExecutor worker reuse leaking threading.local() attribute
    def pool_tls_leak() -> None:
        def task_dirty() -> None:
            user_tls.token = "secret"

        def task_next() -> None:
            _ = getattr(user_tls, "token", None)

        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            pool.submit(task_dirty).result()
            pool.submit(task_next).result()

    tls_fail_dir = tmp_path / "pool-tls-leak"
    res_tls = _run_session(tls_fail_dir, pool_tls_leak, seed=0, check_resource_leaks=True)
    assert res_tls.status == "fail"
    assert res_tls.failure is not None
    assert res_tls.failure.kind == "resource_leak"
    assert any(ev["op"] == "diag.context_leak" for ev in _read_events(tls_fail_dir))

    # 3. ThreadPoolExecutor clean reset + asyncio.run() inside worker (no false positive!)
    def pool_clean_and_asyncio_run() -> None:
        def task_clean(idx: int) -> str:
            tok = leaked_cv.set(f"val-{idx}")
            user_tls.temp = idx
            try:
                async def inner() -> str:
                    await asyncio.sleep(0)
                    return leaked_cv.get()

                return asyncio.run(inner())
            finally:
                del user_tls.temp
                leaked_cv.reset(tok)

        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            assert pool.submit(task_clean, 1).result() == "val-1"
            assert pool.submit(task_clean, 2).result() == "val-2"

    res_pool_clean = _run_session(
        tmp_path / "pool-clean", pool_clean_and_asyncio_run, seed=0, check_resource_leaks=True
    )
    assert res_pool_clean.status == "pass", res_pool_clean.failure

    # 4. asyncio shared context= via create_task(..., context=ctx) & asyncio.Runner
    if sys.version_info >= (3, 11):
        def asyncio_shared_create_task_leak() -> None:
            async def main() -> None:
                shared_ctx = contextvars.copy_context()

                async def first() -> None:
                    leaked_cv.set("leaked-async")

                async def second() -> str:
                    return leaked_cv.get()

                await asyncio.create_task(first(), context=shared_ctx)
                await asyncio.create_task(second(), context=shared_ctx)

            asyncio.run(main())

        as_cv_dir = tmp_path / "asyncio-cv-leak"
        res_as_cv = _run_session(
            as_cv_dir, asyncio_shared_create_task_leak, seed=0, check_resource_leaks=True
        )
        assert res_as_cv.status == "fail"
        assert res_as_cv.failure is not None
        assert res_as_cv.failure.kind == "resource_leak"
        assert any(ev["op"] == "diag.context_leak" for ev in _read_events(as_cv_dir))

        if hasattr(asyncio, "Runner"):
            def asyncio_runner_shared_context_leak() -> None:
                shared_ctx = contextvars.copy_context()

                async def first() -> None:
                    leaked_cv.set("runner-leak")

                async def second() -> str:
                    return leaked_cv.get()

                with asyncio.Runner() as runner:
                    runner.run(first(), context=shared_ctx)
                    runner.run(second(), context=shared_ctx)

            runner_dir = tmp_path / "asyncio-runner-leak"
            res_runner = _run_session(
                runner_dir, asyncio_runner_shared_context_leak, seed=0, check_resource_leaks=True
            )
            assert res_runner.status == "fail"
            assert res_runner.failure is not None
            assert res_runner.failure.kind == "resource_leak"
            assert any(ev["op"] == "diag.context_leak" for ev in _read_events(runner_dir))

    # 5. asyncio clean reset and isolated create_task() pass
    def asyncio_clean_and_isolated() -> None:
        async def main() -> None:
            async def isolated_dirty() -> None:
                leaked_cv.set("isolated-only")

            async def isolated_check() -> None:
                assert leaked_cv.get() == "clean"

            await asyncio.create_task(isolated_dirty())
            await asyncio.create_task(isolated_check())

            if sys.version_info >= (3, 11):
                shared_ctx = contextvars.copy_context()

                async def clean_reset() -> None:
                    tok = leaked_cv.set("temporary")
                    try:
                        await asyncio.sleep(0)
                    finally:
                        leaked_cv.reset(tok)

                await asyncio.create_task(clean_reset(), context=shared_ctx)
                await asyncio.create_task(isolated_check(), context=shared_ctx)

        asyncio.run(main())

    res_as_clean = _run_session(
        tmp_path / "asyncio-clean", asyncio_clean_and_isolated, seed=0, check_resource_leaks=True
    )
    assert res_as_clean.status == "pass", res_as_clean.failure


# ----------------------------------------------------------------------
# 7. concurrent.futures (as_completed, add_done_callback, wait)
# ----------------------------------------------------------------------


def test_concurrent_futures_interleaving_and_replay(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    captured_futures: dict[str, list[int]] = {}

    def futures_workload() -> None:
        # 1. Already-done futures yielded by as_completed in permuted order
        futs: list[concurrent.futures.Future[int]] = []
        for i in range(4):
            fut: concurrent.futures.Future[int] = concurrent.futures.Future()
            fut.set_result(i)
            futs.append(fut)
        as_comp_order = [f.result() for f in concurrent.futures.as_completed(futs)]

        # 2. Multiple callbacks on a Future fire in permuted order
        cb_fut: concurrent.futures.Future[str] = concurrent.futures.Future()
        cb_order: list[int] = []
        for i in range(4):
            cb_fut.add_done_callback(lambda _f, idx=i: cb_order.append(idx))
        cb_fut.set_result("done")

        # 3. concurrent.futures.wait emits futures.wait
        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            pool_futs = [pool.submit(lambda x: x * 2, i) for i in range(3)]
            done, not_done = concurrent.futures.wait(pool_futs)
            assert len(done) == 3 and not not_done

        captured_futures["as_completed"] = as_comp_order
        captured_futures["callbacks"] = cb_order

    as_comp_orders: set[tuple[int, ...]] = set()
    cb_orders: set[tuple[int, ...]] = set()
    first_dir = tmp_path / "futures-0"
    first_res: WorkerResult | None = None

    for seed in range(8):
        rdir = tmp_path / f"futures-{seed}"
        res = _run_session(rdir, futures_workload, seed=seed)
        assert res.status == "pass", res.failure
        if seed == 0:
            first_res = res
        as_comp_orders.add(tuple(captured_futures["as_completed"]))
        # Future.add_done_callback documents registration order: kept by default.
        assert captured_futures["callbacks"] == [0, 1, 2, 3], f"seed={seed}"

    for seed in range(8):
        res = _run_session(
            tmp_path / f"futures-chaos-{seed}", futures_workload, seed=seed, fault_inject=["asyncio-order-chaos"]
        )
        assert res.status == "pass", res.failure
        cb_orders.add(tuple(captured_futures["callbacks"]))

    assert len(as_comp_orders) > 1, f"Expected distinct as_completed orders, got {as_comp_orders}"
    assert len(cb_orders) > 1, f"Expected distinct callback orders under asyncio-order-chaos, got {cb_orders}"

    ops = {ev["op"] for ev in _read_events(first_dir)}
    assert {"futures.as_completed", "futures.callbacks", "futures.wait"}.issubset(ops)

    assert first_res is not None
    _assert_replay_parity(
        first_dir,
        first_res,
        futures_workload,
        tmp_path / "futures-replay",
        seed=0,
    )


# ----------------------------------------------------------------------
# 8. Clean uninstall_patches() Restoration of All v2 Hooks
# ----------------------------------------------------------------------


def test_uninstall_patches_restores_all_v2_hooks() -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    install_patches()
    try:
        assert asyncio.BaseEventLoop._run_once is not _orig.orig_BaseEventLoop_run_once
        assert asyncio.BaseEventLoop.run_until_complete is not _orig.orig_BaseEventLoop_run_until_complete
        assert asyncio.BaseEventLoop.close is not _orig.orig_BaseEventLoop_close
        assert asyncio.BaseEventLoop.create_task is not _orig.orig_BaseEventLoop_create_task
        assert asyncio.wait_for is not _orig.orig_asyncio_wait_for
        assert asyncio.tasks.wait_for is not _orig.orig_asyncio_tasks_wait_for
        assert asyncio.locks.Lock._wake_up_first is not _orig.orig_asyncio_Lock_wake_up_first
        assert asyncio.locks.Event.set is not _orig.orig_asyncio_Event_set
        notify_attr = _orig.orig_asyncio_Condition_notify_attr
        assert getattr(asyncio.locks.Condition, notify_attr) is not _orig.orig_asyncio_Condition_notify
        assert asyncio.locks.Condition.wait is not _orig.orig_asyncio_Condition_wait
        assert asyncio.locks.Semaphore._wake_up_next is not _orig.orig_asyncio_Semaphore_wake_up_next
        if _orig.orig_asyncio_Barrier_cls is not None and _orig.orig_asyncio_Barrier_release is not None:
            assert _orig.orig_asyncio_Barrier_cls._release is not _orig.orig_asyncio_Barrier_release
        assert asyncio.queues.Queue._wakeup_next is not _orig.orig_asyncio_Queue_wakeup_next
        if _orig.orig_asyncio_TaskGroup_cls is not None:
            if _orig.orig_asyncio_TaskGroup_create_task is not None:
                assert _orig.orig_asyncio_TaskGroup_cls.create_task is not _orig.orig_asyncio_TaskGroup_create_task
            if _orig.orig_asyncio_TaskGroup_abort is not None:
                assert _orig.orig_asyncio_TaskGroup_cls._abort is not _orig.orig_asyncio_TaskGroup_abort
        assert concurrent.futures.ThreadPoolExecutor is not _orig.orig_ThreadPoolExecutor
        assert concurrent.futures.wait is not _orig.orig_cf_wait
        assert concurrent.futures._base.wait is not _orig.orig_cf_base_wait
        assert concurrent.futures._base.Future.__init__ is not _orig.orig_Future_init
        assert concurrent.futures._base.Future.__hash__ is _orig.orig_Future_hash
        assert concurrent.futures._base.Future._invoke_callbacks is not _orig.orig_Future_invoke_callbacks
        assert concurrent.futures._base._AcquireFutures.__init__ is not _orig.orig_AcquireFutures_init
        if _orig.orig_cf_yield_finished_futures is not None:
            assert (
                concurrent.futures._base._yield_finished_futures
                is not _orig.orig_cf_yield_finished_futures
            )

        uninstall_patches()

        assert asyncio.BaseEventLoop._run_once is _orig.orig_BaseEventLoop_run_once
        assert asyncio.BaseEventLoop.run_until_complete is _orig.orig_BaseEventLoop_run_until_complete
        assert asyncio.BaseEventLoop.close is _orig.orig_BaseEventLoop_close
        assert asyncio.BaseEventLoop.create_task is _orig.orig_BaseEventLoop_create_task
        if _orig.orig_asyncio_cancel_all_tasks is not None:
            assert asyncio.runners._cancel_all_tasks is _orig.orig_asyncio_cancel_all_tasks
        assert asyncio.wait_for is _orig.orig_asyncio_wait_for
        assert asyncio.tasks.wait_for is _orig.orig_asyncio_tasks_wait_for
        assert asyncio.locks.Lock._wake_up_first is _orig.orig_asyncio_Lock_wake_up_first
        assert asyncio.locks.Event.set is _orig.orig_asyncio_Event_set
        assert getattr(asyncio.locks.Condition, notify_attr) is _orig.orig_asyncio_Condition_notify
        assert asyncio.locks.Condition.wait is _orig.orig_asyncio_Condition_wait
        assert asyncio.locks.Semaphore._wake_up_next is _orig.orig_asyncio_Semaphore_wake_up_next
        if _orig.orig_asyncio_Barrier_cls is not None and _orig.orig_asyncio_Barrier_release is not None:
            assert _orig.orig_asyncio_Barrier_cls._release is _orig.orig_asyncio_Barrier_release
        assert asyncio.queues.Queue._wakeup_next is _orig.orig_asyncio_Queue_wakeup_next
        if _orig.orig_asyncio_TaskGroup_cls is not None:
            if _orig.orig_asyncio_TaskGroup_create_task is not None:
                assert _orig.orig_asyncio_TaskGroup_cls.create_task is _orig.orig_asyncio_TaskGroup_create_task
            if _orig.orig_asyncio_TaskGroup_abort is not None:
                assert _orig.orig_asyncio_TaskGroup_cls._abort is _orig.orig_asyncio_TaskGroup_abort
        assert concurrent.futures.ThreadPoolExecutor is _orig.orig_ThreadPoolExecutor
        assert concurrent.futures.thread.ThreadPoolExecutor is _orig.orig_cf_ThreadPoolExecutor
        assert concurrent.futures.wait is _orig.orig_cf_wait
        assert concurrent.futures._base.wait is _orig.orig_cf_base_wait
        assert concurrent.futures._base.Future.__init__ is _orig.orig_Future_init
        assert concurrent.futures._base.Future.__hash__ is _orig.orig_Future_hash
        assert concurrent.futures._base.Future._invoke_callbacks is _orig.orig_Future_invoke_callbacks
        assert concurrent.futures._base._AcquireFutures.__init__ is _orig.orig_AcquireFutures_init
        if _orig.orig_cf_yield_finished_futures is not None:
            assert (
                concurrent.futures._base._yield_finished_futures
                is _orig.orig_cf_yield_finished_futures
            )
    finally:
        install_patches()
