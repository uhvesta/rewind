"""Conformance smoke tests and Wave 5 integration tests for rewindpy."""

from __future__ import annotations

import asyncio
import dis
import inspect
import json
import os
import queue
import re
import subprocess
import sys
import threading
import time
from pathlib import Path
from types import SimpleNamespace
from typing import Any, Callable

import pluggy
import pytest

import rewindpy
from rewindpy._orig import orig_monotonic, orig_sleep
from rewindpy.monitor import RewindMonitor
from rewindpy.protocol import EventWriter, ScheduleWriter, WorkerResult, read_worker_config
from rewindpy.runtime import RewindSession
from rewindpy.scheduler import RewindScheduler, get_active_scheduler

_PROJECT_ROOT = Path(__file__).resolve().parent.parent


def _read_events(run_dir: Path) -> list[dict[str, Any]]:
    lines = (run_dir / "events.jsonl").read_text(encoding="utf-8").splitlines()
    return [json.loads(line) for line in lines if line.strip()]


def _run_session(
    run_dir: Path,
    fn: Callable[[], Any],
    *,
    write_result: bool = False,
    **kwargs: Any,
) -> tuple[RewindSession, WorkerResult]:
    kwargs.setdefault("include_paths", [_PROJECT_ROOT])
    kwargs.setdefault("project_root", _PROJECT_ROOT)
    sess = RewindSession(run_dir=run_dir, **kwargs)
    res = sess.run(fn, write_result=write_result)
    return sess, res


def _assert_replay_parity(
    orig_dir: Path,
    orig_res: WorkerResult,
    fn: Callable[[], Any],
    replay_dir: Path,
    **kwargs: Any,
) -> WorkerResult:
    _, rep = _run_session(
        replay_dir,
        fn,
        mode="replay",
        parent_schedule_path=orig_dir / "schedule.bin",
        **kwargs,
    )
    assert rep.status == orig_res.status
    assert rep.event_hash == orig_res.event_hash
    assert rep.event_count == orig_res.event_count
    assert (replay_dir / "schedule.bin").read_bytes() == (orig_dir / "schedule.bin").read_bytes()
    return rep


def _write_worker_config(
    cfg_path: Path,
    run_dir: Path,
    target: str,
    *,
    target_kind: str = "script",
    seed: int = 0,
    project_root: Path | None = None,
    **extra: Any,
) -> Path:
    payload: dict[str, Any] = {
        "runId": cfg_path.stem,
        "runDir": str(run_dir),
        "mode": "run",
        "strategy": "pct",
        "seed": seed,
        "target": target,
        "targetKind": target_kind,
        "projectRoot": str(project_root or _PROJECT_ROOT),
    }
    payload.update(extra)
    cfg_path.parent.mkdir(parents=True, exist_ok=True)
    cfg_path.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
    return cfg_path


def _site_for_marker(fn: Callable[..., Any], marker: str) -> str:
    src_lines, start_lineno = inspect.getsourcelines(fn)
    offset = next(idx for idx, line in enumerate(src_lines) if marker in line)
    return f"{Path(__file__).name}:{start_lineno + offset}"


# ----------------------------------------------------------------------
# 1. CPython Concurrency Conformance Smoke
# ----------------------------------------------------------------------


def test_cpython_concurrency_conformance_smoke(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    def threading_and_queue_workload() -> None:
        # Lock + RLock + threading.local isolation
        lock = threading.Lock()
        rlock = threading.RLock()
        tls = threading.local()
        tls.tag = "main"
        seen_tls: list[str] = []
        acc: list[int] = []

        def lock_worker(idx: int) -> None:
            assert not hasattr(tls, "tag")
            tls.tag = f"w-{idx}"
            with rlock:
                with rlock:
                    with lock:
                        acc.append(idx)
                        seen_tls.append(tls.tag)

        ts = [threading.Thread(target=lock_worker, args=(i,)) for i in range(3)]
        for t in ts:
            t.start()
        for t in ts:
            t.join()
        assert tls.tag == "main"
        assert sorted(acc) == [0, 1, 2]
        assert sorted(seen_tls) == ["w-0", "w-1", "w-2"]

        # Condition: wait, wait_for, notify, notify_all
        cond = threading.Condition()
        stage = {"val": 0}
        woke: list[str] = []

        def cond_wait_one() -> None:
            with cond:
                while stage["val"] < 1:
                    assert cond.wait(timeout=2.0) is True
                woke.append("wait")

        def cond_wait_for(label: str, target: int) -> None:
            with cond:
                assert cond.wait_for(lambda: stage["val"] >= target, timeout=2.0) is True
                woke.append(label)

        tw1 = threading.Thread(target=cond_wait_one)
        tw1.start()
        with cond:
            stage["val"] = 1
            cond.notify()
        tw1.join()
        assert woke == ["wait"]

        tw2 = threading.Thread(target=cond_wait_for, args=("wf1", 2))
        tw3 = threading.Thread(target=cond_wait_for, args=("wf2", 2))
        for t in (tw2, tw3):
            t.start()
        with cond:
            stage["val"] = 2
            cond.notify_all()
        for t in (tw2, tw3):
            t.join()
        assert woke[0] == "wait"
        assert sorted(woke) == ["wait", "wf1", "wf2"]

        # Event
        ev = threading.Event()
        ev_res: list[bool] = []
        te = threading.Thread(target=lambda: ev_res.append(ev.wait(timeout=2.0)))
        te.start()
        ev.set()
        te.join()
        assert ev_res == [True]

        # Semaphore & BoundedSemaphore
        sem = threading.Semaphore(2)
        bsem = threading.BoundedSemaphore(2)
        active = 0
        max_active = 0
        count_lock = threading.Lock()

        def sem_worker() -> None:
            nonlocal active, max_active
            with sem:
                with bsem:
                    with count_lock:
                        active += 1
                        if active > max_active:
                            max_active = active
                    time.sleep(0.001)
                    with count_lock:
                        active -= 1

        sts = [threading.Thread(target=sem_worker) for _ in range(4)]
        for t in sts:
            t.start()
        for t in sts:
            t.join()
        assert max_active <= 2
        with pytest.raises(ValueError):
            bsem.release()

        # Barrier: parties, phase separation, action runs once
        action_calls: list[int] = []
        bar = threading.Barrier(3, action=lambda: action_calls.append(1))
        phases: list[tuple[int, int]] = []

        def bar_worker(wid: int) -> None:
            p0 = bar.wait(timeout=2.0)
            p1 = bar.wait(timeout=2.0)
            with count_lock:
                phases.append((wid, p0))
                phases.append((wid, p1))

        bts = [threading.Thread(target=bar_worker, args=(i,)) for i in range(3)]
        for t in bts:
            t.start()
        for t in bts:
            t.join()
        assert len(action_calls) == 2
        assert len(phases) == 6

        # queue.Queue (maxsize, FIFO, task_done/join), LifoQueue, PriorityQueue, SimpleQueue
        fq: queue.Queue[int] = queue.Queue(maxsize=2)
        fq_out: list[int] = []

        def fq_prod() -> None:
            for item in (10, 20, 30):
                fq.put(item, timeout=2.0)

        def fq_cons() -> None:
            for _ in range(3):
                fq_out.append(fq.get(timeout=2.0))
                fq.task_done()

        tp = threading.Thread(target=fq_prod)
        tc = threading.Thread(target=fq_cons)
        tp.start()
        tc.start()
        tp.join()
        fq.join()
        tc.join()
        assert fq_out == [10, 20, 30]

        lq: queue.LifoQueue[str] = queue.LifoQueue()
        lq.put("a")
        lq.put("b")
        assert [lq.get_nowait(), lq.get_nowait()] == ["b", "a"]

        pq: queue.PriorityQueue[tuple[int, str]] = queue.PriorityQueue()
        pq.put((3, "low"))
        pq.put((1, "high"))
        pq.put((2, "mid"))
        assert [pq.get_nowait()[1] for _ in range(3)] == ["high", "mid", "low"]

        sq: queue.SimpleQueue[int] = queue.SimpleQueue()
        sq.put(7)
        sq.put(8)
        assert [sq.get(timeout=1.0), sq.get(timeout=1.0)] == [7, 8]

    def asyncio_workload() -> None:
        async def runner() -> None:
            # Lock, Event, Condition, Semaphore
            a_lock = asyncio.Lock()
            a_ev = asyncio.Event()
            a_cond = asyncio.Condition()
            a_sem = asyncio.Semaphore(2)
            a_q: asyncio.Queue[int] = asyncio.Queue(maxsize=2)
            ready = False
            sem_cur = 0
            sem_max = 0

            async def sem_task(val: int) -> None:
                nonlocal sem_cur, sem_max
                async with a_sem:
                    sem_cur += 1
                    if sem_cur > sem_max:
                        sem_max = sem_cur
                    await asyncio.sleep(0.002)
                    sem_cur -= 1
                    async with a_lock:
                        await a_q.put(val)

            async def cond_waiter() -> None:
                async with a_cond:
                    await a_cond.wait_for(lambda: ready)
                a_ev.set()

            drained: list[int] = []

            async def consumer() -> None:
                for _ in range(4):
                    drained.append(await a_q.get())
                    a_q.task_done()

            async with asyncio.TaskGroup() as tg:
                tg.create_task(cond_waiter())
                tg.create_task(consumer())
                for i in range(4):
                    tg.create_task(sem_task(i))
                async with a_cond:
                    ready = True
                    a_cond.notify_all()

            await asyncio.wait_for(a_ev.wait(), timeout=1.0)
            assert sem_max <= 2
            await a_q.join()
            assert sorted(drained) == [0, 1, 2, 3]

            # TaskGroup exception cancellation propagation
            cancelled_flag = False

            async def failing() -> None:
                await asyncio.sleep(0.001)
                raise RuntimeError("boom")

            async def victim() -> None:
                nonlocal cancelled_flag
                try:
                    await asyncio.sleep(5.0)
                except asyncio.CancelledError:
                    cancelled_flag = True
                    raise

            with pytest.raises(ExceptionGroup):
                async with asyncio.TaskGroup() as tg:
                    tg.create_task(failing())
                    tg.create_task(victim())
            assert cancelled_flag is True

            # asyncio.wait_for virtual-time timeout without wall delay
            wall_t0 = orig_monotonic()
            v_t0 = time.monotonic()
            with pytest.raises(TimeoutError):
                await asyncio.wait_for(asyncio.sleep(5.0), timeout=0.25)
            assert (time.monotonic() - v_t0) >= 0.25
            assert (orig_monotonic() - wall_t0) < 1.5

        asyncio.run(runner())

    for label, workload in (
        ("threads_queues", threading_and_queue_workload),
        ("asyncio", asyncio_workload),
    ):
        for seed in (0, 1, 2):
            run_dir = tmp_path / f"{label}-s{seed}"
            _, res = _run_session(run_dir, workload, mode="run", strategy="pct", seed=seed)
            assert res.status == "pass", f"{label} seed={seed} failed: {res.failure}"
            _assert_replay_parity(
                run_dir,
                res,
                workload,
                tmp_path / f"{label}-replay-s{seed}",
                strategy="pct",
                seed=seed,
            )


# ----------------------------------------------------------------------
# 2. shared-op Default Preemption (Deliverable 2)
# ----------------------------------------------------------------------

_GLOBAL_COUNTER = 0


def test_shared_op_default_preemption_races_and_settrace(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    # Default preempt_on == "shared-op" across all public entrypoints
    cfg_path = _write_worker_config(tmp_path / "default_cfg.json", tmp_path / "cfg_run", "tests/dummy.py")
    assert read_worker_config(cfg_path).preempt_on == "shared-op"

    sess_default = RewindSession(run_dir=tmp_path / "sess_default")
    assert sess_default.preempt_on == "shared-op"

    @rewindpy.check
    def _decorated() -> None:
        pass

    assert getattr(_decorated, "_rewind_config")["preempt_on"] == "shared-op"

    sched_dir = tmp_path / "mon-default"
    sched_dir.mkdir(parents=True, exist_ok=True)
    sw = ScheduleWriter(sched_dir / "schedule.bin", seed=0)
    ew = EventWriter(sched_dir / "events.jsonl")
    sched = RewindScheduler(
        mode="run",
        strategy="pct",
        seed=0,
        depth=3,
        max_steps=10_000,
        timeout_virtual_ns=10_000_000_000,
        schedule_writer=sw,
        event_writer=ew,
        project_root=str(_PROJECT_ROOT),
        unmanaged_block_ms=0,
    )
    sched.start()
    try:
        assert RewindMonitor(sched).preempt_on == "shared-op"
    finally:
        sched.finish(None)

    class Counter:
        def __init__(self) -> None:
            self.n = 0

    def attr_race() -> None:
        c = Counter()

        def worker() -> None:
            for _ in range(5):
                c.n += 1

        t1 = threading.Thread(target=worker)
        t2 = threading.Thread(target=worker)
        t1.start()
        t2.start()
        t1.join()
        t2.join()
        assert c.n == 10, f"lost attr update: {c.n}"

    def subscr_race() -> None:
        d = {"n": 0}

        def worker() -> None:
            for _ in range(5):
                d["n"] += 1

        t1 = threading.Thread(target=worker)
        t2 = threading.Thread(target=worker)
        t1.start()
        t2.start()
        t1.join()
        t2.join()
        assert d["n"] == 10, f"lost subscr update: {d['n']}"

    def global_race() -> None:
        global _GLOBAL_COUNTER
        _GLOBAL_COUNTER = 0

        def worker() -> None:
            global _GLOBAL_COUNTER
            for _ in range(5):
                _GLOBAL_COUNTER += 1

        t1 = threading.Thread(target=worker)
        t2 = threading.Thread(target=worker)
        t1.start()
        t2.start()
        t1.join()
        t2.join()
        assert _GLOBAL_COUNTER == 10, f"lost global update: {_GLOBAL_COUNTER}"

    for label, race_fn in (("attr", attr_race), ("subscr", subscr_race), ("global", global_race)):
        fail_dir: Path | None = None
        fail_res: WorkerResult | None = None
        fail_seed = 0
        for seed in range(20):
            rdir = tmp_path / f"{label}-s{seed}"
            _, res = _run_session(rdir, race_fn, mode="run", strategy="pct", seed=seed)
            if res.status == "fail":
                fail_dir = rdir
                fail_res = res
                fail_seed = seed
                break
        assert fail_dir is not None and fail_res is not None, f"{label} race did not fail in 20 seeds"
        events = _read_events(fail_dir)
        assert any(ev["kind"] == "STEP" and ev["op"] == "shared_op" for ev in events)
        _assert_replay_parity(
            fail_dir,
            fail_res,
            race_fn,
            tmp_path / f"{label}-replay",
            strategy="pct",
            seed=fail_seed,
        )

    # force_settrace=True fallback with preempt_on="shared-op" catches c.n += 1
    settrace_fail_dir: Path | None = None
    for seed in range(20):
        rdir = tmp_path / f"settrace-shared-{seed}"

        def run_with_settrace() -> None:
            active_sched = get_active_scheduler()
            assert active_sched is not None
            mon = RewindMonitor(
                active_sched,
                preempt_on="shared-op",
                granularity="full",
                include_paths=[Path(__file__).resolve().parent],
                project_root=_PROJECT_ROOT,
                force_settrace=True,
            )
            mon.start()
            assert sys.gettrace() is not None
            try:
                attr_race()
            finally:
                mon.stop()
                assert sys.gettrace() is None

        _, res = _run_session(
            rdir,
            run_with_settrace,
            mode="run",
            strategy="pct",
            seed=seed,
            granularity="sync",
        )
        if res.status == "fail":
            settrace_fail_dir = rdir
            break
    assert settrace_fail_dir is not None, "settrace shared-op fallback did not catch c.n += 1 in 20 seeds"
    settrace_evs = _read_events(settrace_fail_dir)
    assert any(ev["kind"] == "STEP" and ev["op"] == "shared_op" for ev in settrace_evs)


def test_shared_op_monitor_unit(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")
    if not hasattr(sys, "monitoring"):
        pytest.skip("sys.monitoring requires Python >= 3.12")

    def pure_local_fn(x: int) -> int:
        y = 1
        y += x
        return y

    def shared_ops_fn(obj: Any, mapping: dict[str, Any]) -> Any:
        global _GLOBAL_COUNTER
        _GLOBAL_COUNTER = 1
        val = _GLOBAL_COUNTER
        del _GLOBAL_COUNTER
        obj.x = val
        got = obj.x
        del obj.x
        mapping["k"] = got
        out = mapping["k"]
        del mapping["k"]
        return out

    sched_dir = tmp_path / "mon-unit"
    sched_dir.mkdir(parents=True, exist_ok=True)
    sw = ScheduleWriter(sched_dir / "schedule.bin", seed=0)
    ew = EventWriter(sched_dir / "events.jsonl")
    sched = RewindScheduler(
        mode="run",
        strategy="pct",
        seed=0,
        depth=3,
        max_steps=10_000,
        timeout_virtual_ns=10_000_000_000,
        schedule_writer=sw,
        event_writer=ew,
        project_root=str(_PROJECT_ROOT),
        unmanaged_block_ms=0,
    )
    sched.start()
    try:
        mon = RewindMonitor(
            sched,
            preempt_on="shared-op",
            include_paths=[_PROJECT_ROOT],
            project_root=_PROJECT_ROOT,
        )
        assert mon.preempt_on == "shared-op"

        # Stdlib, pytest, and pluggy code objects return DISABLE immediately
        for ignored in (
            json.dumps.__code__,
            getattr(pytest.fail, "__code__", None) or pytest.fail.__call__.__code__,
            pluggy.HookCaller.__call__.__code__,
        ):
            assert mon._on_instruction(ignored, 0) is sys.monitoring.DISABLE

        # Pure-local opcodes return DISABLE immediately in shared-op mode
        pure_code = pure_local_fn.__code__
        checked_pure_ops: set[str] = set()
        for ins in dis.get_instructions(pure_code):
            if ins.opname in ("LOAD_FAST", "STORE_FAST", "LOAD_CONST", "LOAD_SMALL_INT") or (
                ins.opname == "BINARY_OP" and ins.arg != 26
            ):
                assert mon._on_instruction(pure_code, ins.offset) is sys.monitoring.DISABLE
                checked_pure_ops.add(ins.opname)
        assert "LOAD_FAST" in checked_pure_ops or any(
            op.startswith("LOAD_FAST") for op in checked_pure_ops
        )
        assert "BINARY_OP" in checked_pure_ops

        # Shared opcodes are indexed in _code_shared_ops_for
        shared_code = shared_ops_fn.__code__
        shared_offsets = mon._code_shared_ops_for(shared_code)
        expected_opnames = {
            "LOAD_ATTR",
            "STORE_ATTR",
            "DELETE_ATTR",
            "LOAD_GLOBAL",
            "STORE_GLOBAL",
            "DELETE_GLOBAL",
            "BINARY_SUBSCR",
            "STORE_SUBSCR",
            "DELETE_SUBSCR",
        }
        seen_shared_opnames: set[str] = set()
        for ins in dis.get_instructions(shared_code):
            if ins.opname in expected_opnames or (ins.opname == "BINARY_OP" and ins.arg == 26):
                assert ins.offset in shared_offsets, f"missing shared offset for {ins}"
                seen_shared_opnames.add(ins.opname)
        assert {"LOAD_ATTR", "STORE_ATTR", "DELETE_ATTR", "LOAD_GLOBAL", "STORE_GLOBAL", "DELETE_GLOBAL"} <= seen_shared_opnames
        assert {"STORE_SUBSCR", "DELETE_SUBSCR"} <= seen_shared_opnames
        assert "BINARY_SUBSCR" in seen_shared_opnames or "BINARY_OP" in seen_shared_opnames

        # Verify BINARY_OP arg=26 (NB_SUBSCR) via synthetic dis.Instruction-like stream
        def _dummy_nb_subscr() -> None:
            pass

        monkeypatch.setattr(
            dis,
            "get_instructions",
            lambda _code: [
                SimpleNamespace(opname="BINARY_OP", arg=26, offset=12),
                SimpleNamespace(opname="BINARY_OP", arg=0, offset=16),
            ],
        )
        synth_offsets = mon._code_shared_ops_for(_dummy_nb_subscr.__code__)
        assert synth_offsets == frozenset({12})
    finally:
        sched.finish(None)


# ----------------------------------------------------------------------
# 3. stepCostNs Virtual Time & timing_margin (Deliverable 3)
# ----------------------------------------------------------------------


def test_step_cost_ns_virtual_time_and_timing_margin(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    default_cfg = _write_worker_config(tmp_path / "sc_def.json", tmp_path / "sc_def_run", "tests/dummy.py")
    assert read_worker_config(default_cfg).step_cost_ns is None

    custom_cfg = _write_worker_config(
        tmp_path / "sc_custom.json",
        tmp_path / "sc_custom_run",
        "tests/dummy.py",
        stepCostNs=500_000,
    )
    assert read_worker_config(custom_cfg).step_cost_ns == 500_000

    bad_cfg = _write_worker_config(
        tmp_path / "sc_bad.json",
        tmp_path / "sc_bad_run",
        "tests/dummy.py",
        stepCostNs=-1,
    )
    with pytest.raises(ValueError, match="stepCostNs"):
        read_worker_config(bad_cfg)

    class State:
        def __init__(self) -> None:
            self.woken = False
            self.ticks = 0

    def thread_timing_race() -> None:
        st = State()

        def sleeper() -> None:
            time.sleep(0.005)
            st.woken = True

        t = threading.Thread(target=sleeper)
        t.start()
        try:
            for _ in range(40):
                st.ticks += 1
            assert not st.woken, "sleeper woke due to step_cost_ns virtual-time advancement"
        finally:
            t.join()

    fail_dir: Path | None = None
    fail_res: WorkerResult | None = None
    for seed in range(12):
        rdir = tmp_path / f"step-cost-thread-{seed}"
        _, res = _run_session(
            rdir,
            thread_timing_race,
            mode="run",
            strategy="pct",
            seed=seed,
            step_cost_ns=500_000,
        )
        if res.status == "fail":
            fail_dir = rdir
            fail_res = res
            break
    assert fail_dir is not None and fail_res is not None
    assert fail_res.failure is not None
    assert fail_res.failure.detail is not None and "timing_margin" in fail_res.failure.detail
    assert fail_res.failure.metadata is not None
    assert fail_res.failure.metadata.get("timing_margin") is True
    assert "timing_margin" in fail_res.failure.metadata.get("tags", [])
    thread_evs = _read_events(fail_dir)
    assert any(
        ev["op"] == "step_cost.timing_margin" and ev["res"] == "timing_margin"
        for ev in thread_evs
    )

    # Asyncio sleeper expires from step_cost_ns while busy asyncio loop yields
    def asyncio_timing_race() -> None:
        async def main() -> None:
            woken = False

            async def sleeper() -> None:
                nonlocal woken
                await asyncio.sleep(0.005)
                woken = True

            async def busy() -> None:
                for _ in range(30):
                    await asyncio.sleep(0)
                assert not woken, "asyncio.sleep expired from step_cost_ns"

            async with asyncio.TaskGroup() as tg:
                tg.create_task(sleeper())
                tg.create_task(busy())

        asyncio.run(main())

    aio_dir = tmp_path / "step-cost-asyncio"
    _, aio_res = _run_session(
        aio_dir,
        asyncio_timing_race,
        mode="run",
        strategy="pct",
        seed=0,
        step_cost_ns=500_000,
    )
    assert aio_res.status == "fail"
    assert aio_res.failure is not None
    assert aio_res.failure.detail is not None and "timing_margin" in aio_res.failure.detail
    assert aio_res.failure.metadata is not None and aio_res.failure.metadata.get("timing_margin") is True


# ----------------------------------------------------------------------
# 4. asyncio.sleep & call_later Canonical SLEEP, Scaling, & Timers (Deliverable 4)
# ----------------------------------------------------------------------


def test_asyncio_sleep_call_later_sites_scaling_and_close_timers(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    def canonical_sleep_sites() -> None:
        async def main() -> None:
            loop = asyncio.get_running_loop()
            done = loop.create_future()
            await asyncio.sleep(0)  # zero sleep -> no SLEEP event
            await asyncio.sleep(0.05)  # site: asyncio_sleep_50ms
            loop.call_later(0.05, lambda: done.set_result(True))  # site: call_later_50ms
            await done

        asyncio.run(main())

    sleep_site = _site_for_marker(canonical_sleep_sites, "site: asyncio_sleep_50ms")
    later_site = _site_for_marker(canonical_sleep_sites, "site: call_later_50ms")

    canon_dir = tmp_path / "aio-canon"
    _, canon_res = _run_session(canon_dir, canonical_sleep_sites, mode="run", strategy="pct", seed=0)
    assert canon_res.status == "pass", canon_res.failure
    canon_sleep_evs = [ev for ev in _read_events(canon_dir) if ev["kind"] == "SLEEP"]
    assert len(canon_sleep_evs) == 2
    by_op = {ev["op"]: ev for ev in canon_sleep_evs}
    assert by_op["asyncio.sleep"]["loc"].endswith(sleep_site)
    assert "delta_ns=50000000" in by_op["asyncio.sleep"]["detail"]
    assert by_op["asyncio.call_later"]["loc"].endswith(later_site)
    assert "delta_ns=50000000" in by_op["asyncio.call_later"]["detail"]

    # Sleep scaling (0x, 2x, never) on matching sites while leaving non-matching sites unscaled
    def mixed_sleep_workload() -> None:
        time.sleep(0.05)  # site: thread_target_sleep
        time.sleep(0.05)  # site: thread_other_sleep

        async def main() -> None:
            await asyncio.sleep(0.05)  # site: aio_target_sleep
            await asyncio.sleep(0.05)  # site: aio_other_sleep

        asyncio.run(main())

    t_target_site = _site_for_marker(mixed_sleep_workload, "site: thread_target_sleep")
    t_other_site = _site_for_marker(mixed_sleep_workload, "site: thread_other_sleep")
    a_target_site = _site_for_marker(mixed_sleep_workload, "site: aio_target_sleep")
    a_other_site = _site_for_marker(mixed_sleep_workload, "site: aio_other_sleep")

    monkeypatch.setenv("REWIND_SLEEP_SCALE_SITE", f"{t_target_site},{a_target_site}")
    monkeypatch.setenv("REWIND_SLEEP_SCALE_FACTOR", "0x")
    scale0_dir = tmp_path / "scale-0x"
    _, scale0_res = _run_session(scale0_dir, mixed_sleep_workload, mode="run", strategy="pct", seed=0)
    assert scale0_res.status == "pass", scale0_res.failure
    evs_0x = _read_events(scale0_dir)
    sleep_0x = [ev for ev in evs_0x if ev["kind"] == "SLEEP"]
    # Target sites scaled to 0x emit delta_ns=0 for asyncio.sleep and sleep.zero STEP for time.sleep;
    # non-matching sites stay at 50_000_000 ns.
    assert any(ev["loc"].endswith(t_other_site) and "delta_ns=50000000" in ev["detail"] for ev in sleep_0x)
    assert any(ev["loc"].endswith(a_other_site) and "delta_ns=50000000" in ev["detail"] for ev in sleep_0x)
    assert any(ev["op"] == "sleep.zero" and ev["loc"].endswith(t_target_site) for ev in evs_0x)
    assert any(ev["loc"].endswith(a_target_site) and "delta_ns=0" in ev["detail"] for ev in sleep_0x)

    monkeypatch.delenv("REWIND_SLEEP_SCALE_SITE", raising=False)
    monkeypatch.delenv("REWIND_SLEEP_SCALE_FACTOR", raising=False)
    monkeypatch.setenv("REWIND_SLEEP_SITE", f"{t_target_site},{a_target_site}")
    monkeypatch.setenv("REWIND_SLEEP_SCALE", "2x")
    scale2_dir = tmp_path / "scale-2x"
    _, scale2_res = _run_session(scale2_dir, mixed_sleep_workload, mode="run", strategy="pct", seed=0)
    assert scale2_res.status == "pass", scale2_res.failure
    sleep_2x = [ev for ev in _read_events(scale2_dir) if ev["kind"] == "SLEEP"]
    assert any(ev["loc"].endswith(t_target_site) and "delta_ns=100000000" in ev["detail"] for ev in sleep_2x)
    assert any(ev["loc"].endswith(a_target_site) and "delta_ns=100000000" in ev["detail"] for ev in sleep_2x)
    assert any(ev["loc"].endswith(t_other_site) and "delta_ns=50000000" in ev["detail"] for ev in sleep_2x)
    assert any(ev["loc"].endswith(a_other_site) and "delta_ns=50000000" in ev["detail"] for ev in sleep_2x)

    # "never" scaling on asyncio.sleep (via wait_for timeout) and time.sleep (via virtual timeout)
    def never_asyncio_workload() -> None:
        async def main() -> None:
            with pytest.raises(TimeoutError):
                await asyncio.wait_for(asyncio.sleep(0.05), timeout=0.02)  # site: aio_never

        asyncio.run(main())

    aio_never_site = _site_for_marker(never_asyncio_workload, "site: aio_never")
    monkeypatch.setenv("REWIND_SLEEP_SITE", aio_never_site)
    monkeypatch.setenv("REWIND_SLEEP_SCALE", "never")
    never_aio_dir = tmp_path / "never-aio"
    _, never_aio_res = _run_session(
        never_aio_dir, never_asyncio_workload, mode="run", strategy="pct", seed=0
    )
    assert never_aio_res.status == "pass", never_aio_res.failure
    assert any(
        ev["kind"] == "SLEEP"
        and ev["op"] == "asyncio.sleep"
        and ev["res"] == "duration_ns=never"
        and ev["detail"] == "scale=never"
        for ev in _read_events(never_aio_dir)
    )

    def never_thread_workload() -> None:
        time.sleep(0.05)  # site: thread_never

    thread_never_site = _site_for_marker(never_thread_workload, "site: thread_never")
    monkeypatch.setenv("REWIND_SLEEP_SITE", thread_never_site)
    monkeypatch.setenv("REWIND_SLEEP_SCALE", "never")
    never_thread_dir = tmp_path / "never-thread"
    _, never_thread_res = _run_session(
        never_thread_dir,
        never_thread_workload,
        mode="run",
        strategy="pct",
        seed=0,
        timeout_virtual_ns=200_000_000,
    )
    assert never_thread_res.status == "timeout"
    assert any(
        ev["kind"] == "SLEEP"
        and ev["op"] == "sleep"
        and ev["res"] == "duration_ns=never"
        and ev["detail"] == "scale=never"
        for ev in _read_events(never_thread_dir)
    )

    monkeypatch.delenv("REWIND_SLEEP_SITE", raising=False)
    monkeypatch.delenv("REWIND_SLEEP_SCALE", raising=False)

    # Close-timer permutation (<= 2ms fires in multiple orders; > 2ms preserves strict order)
    def make_close_timer_workload(
        delay_a: float, delay_b: float, out_fired: list[str]
    ) -> Callable[[], None]:
        def workload() -> None:
            async def main() -> None:
                loop = asyncio.get_running_loop()
                done_a = loop.create_future()
                done_b = loop.create_future()
                loop.call_later(delay_a, lambda: (out_fired.append("a"), done_a.set_result(True)))
                loop.call_later(delay_b, lambda: (out_fired.append("b"), done_b.set_result(True)))
                await asyncio.gather(done_a, done_b)

            asyncio.run(main())

        return workload

    chaos = ["asyncio-order-chaos"]

    def run_timers(
        delay_a: float, delay_b: float, seed: int, tag: str, **extra: Any
    ) -> tuple[tuple[str, str], WorkerResult, Path]:
        fired: list[str] = []
        rdir = tmp_path / f"timers-{tag}-s{seed}"
        _, res = _run_session(
            rdir, make_close_timer_workload(delay_a, delay_b, fired), mode="run", strategy="pct", seed=seed,
            **extra,
        )
        assert res.status == "pass", res.failure
        return (fired[0], fired[1]), res, rdir

    # Default mode: distinct deadlines (10 ms vs 11 ms) always fire in CPython's `when` order.
    default_close = {run_timers(0.010, 0.011, s, "close-default")[0] for s in range(16)}
    assert default_close == {("a", "b")}, f"distinct deadlines must not be reordered: {default_close}"

    # Legacy close-timer shuffle (orders CPython never produces) only under asyncio-order-chaos.
    close_orders: set[tuple[str, str]] = set()
    first_close_info: tuple[int, tuple[str, str], WorkerResult, Path] | None = None
    for s in range(16):
        order, res, rdir = run_timers(0.010, 0.011, s, "close", fault_inject=chaos)
        close_orders.add(order)
        if first_close_info is None:
            first_close_info = (s, order, res, rdir)
    assert close_orders == {("a", "b"), ("b", "a")}, f"expected both timer orders, got {close_orders}"

    assert first_close_info is not None
    rep_seed, rep_expected_order, rep_orig_res, rep_orig_dir = first_close_info
    replayed_fired: list[str] = []

    _assert_replay_parity(
        rep_orig_dir,
        rep_orig_res,
        make_close_timer_workload(0.010, 0.011, replayed_fired),
        tmp_path / "timers-close-replay",
        strategy="pct",
        seed=rep_seed,
        fault_inject=chaos,
    )
    assert replayed_fired == list(rep_expected_order)

    far_orders = {run_timers(0.005, 0.020, s, "far")[0] for s in range(8)}
    assert far_orders == {("a", "b")}


# ----------------------------------------------------------------------
# 5. Unified sleepJitterPct, failOnUnmanaged, & replayable: false (Deliverable 5)
# ----------------------------------------------------------------------


def test_sleep_jitter_and_watchdog_handoff_and_fail_on_unmanaged(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    # Default sleepJitterPct is None -> 0 jitter
    def_cfg = _write_worker_config(tmp_path / "sj_def.json", tmp_path / "sj_def_run", "tests/dummy.py")
    assert read_worker_config(def_cfg).sleep_jitter_pct is None

    def exact_sleep() -> None:
        time.sleep(0.05)

    for s in (0, 1, 2):
        rdir = tmp_path / f"no-jitter-{s}"
        _, res = _run_session(rdir, exact_sleep, mode="run", strategy="pct", seed=s)
        assert res.status == "pass"
        assert res.virtual_time_ns == 50_000_000
        sleep_evs = [ev for ev in _read_events(rdir) if ev["kind"] == "SLEEP"]
        assert len(sleep_evs) == 1
        assert "jitter_ns=0" in sleep_evs[0]["detail"]

    # sleep_jitter_pct=25 injects deterministic jitter and replays bit-exact
    jitter_dir: Path | None = None
    jitter_res: WorkerResult | None = None
    jitter_seed = 0
    for s in range(10):
        rdir = tmp_path / f"jitter-{s}"
        _, res = _run_session(
            rdir, exact_sleep, mode="run", strategy="pct", seed=s, sleep_jitter_pct=25
        )
        assert res.status == "pass"
        if res.virtual_time_ns > 50_000_000:
            jitter_dir = rdir
            jitter_res = res
            jitter_seed = s
            break
    assert jitter_dir is not None and jitter_res is not None
    jitter_evs = [ev for ev in _read_events(jitter_dir) if ev["kind"] == "SLEEP"]
    assert "jitter_ns=0" not in jitter_evs[0]["detail"]
    rep_j = _assert_replay_parity(
        jitter_dir,
        jitter_res,
        exact_sleep,
        tmp_path / "jitter-replay",
        strategy="pct",
        seed=jitter_seed,
        sleep_jitter_pct=25,
    )
    assert rep_j.virtual_time_ns == jitter_res.virtual_time_ns

    # Watchdog handoff: T0 blocked in os.read on a pipe while T1 later calls os.write
    handoff_seed: int | None = None
    handoff_dir: Path | None = None
    handoff_res: WorkerResult | None = None

    for s in range(12):
        r_fd, w_fd = os.pipe()
        try:
            def pipe_workload() -> None:
                from rewindpy import _orig
                os_read = _orig.orig_os_read or os.read
                os_write = _orig.orig_os_write or os.write
                t1 = threading.Thread(target=lambda: os_write(w_fd, b"x"))
                t1.start()
                data = os_read(r_fd, 1)
                t1.join()
                assert data == b"x"

            rdir = tmp_path / f"handoff-{s}"
            _, res = _run_session(
                rdir,
                pipe_workload,
                write_result=True,
                mode="run",
                strategy="pct",
                seed=s,
                unmanaged_block_ms=60,
            )
            assert res.status == "pass", res.failure
            if res.had_unmanaged:
                handoff_seed = s
                handoff_dir = rdir
                handoff_res = res
                break
        finally:
            for fd in (r_fd, w_fd):
                try:
                    os.close(fd)
                except OSError:
                    pass

    assert handoff_seed is not None and handoff_dir is not None and handoff_res is not None
    assert handoff_res.had_unmanaged is True
    assert handoff_res.replayable is False
    result_json = json.loads((handoff_dir / ".worker_result.json").read_text(encoding="utf-8"))
    assert result_json["hadUnmanaged"] is True
    assert result_json["replayable"] is False
    handoff_evs = _read_events(handoff_dir)
    assert any(
        ev["kind"] == "UNMANAGED" and ev["detail"] == "watchdog_handoff"
        for ev in handoff_evs
    )

    # fail_on_unmanaged=True in worker subprocess aborts immediately with unmanaged_error
    pipe_script = tmp_path / "pipe_block_target.py"
    pipe_script.write_text(
        "\n".join(
            [
                "import os, threading",
                "from rewindpy import _orig",
                "r_fd, w_fd = os.pipe()",
                "os_read = _orig.orig_os_read or os.read",
                "os_write = _orig.orig_os_write or os.write",
                "t1 = threading.Thread(target=lambda: os_write(w_fd, b'x'))",
                "t1.start()",
                "data = os_read(r_fd, 1)",
                "t1.join()",
                "assert data == b'x'",
            ]
        )
        + "\n",
        encoding="utf-8",
    )
    abort_dir = tmp_path / "fail-on-unmanaged"
    abort_cfg = _write_worker_config(
        tmp_path / "fail_unmanaged.json",
        abort_dir,
        str(pipe_script),
        seed=handoff_seed,
        unmanagedBlockMs=60,
        failOnUnmanaged=True,
    )
    env = os.environ.copy()
    env["REWIND_CONFIG"] = str(abort_cfg)
    env["REWIND_PARENT_PID"] = "0"
    env["REWIND_WALL_TIMEOUT_MS"] = "5000"
    env["REWIND_STDIN_SENTINEL"] = "0"
    proc = subprocess.run(
        [sys.executable, "-m", "rewindpy.worker"],
        cwd=str(_PROJECT_ROOT),
        env=env,
        capture_output=True,
        text=True,
        timeout=10,
        check=False,
    )
    assert proc.returncode == 1
    abort_json = json.loads((abort_dir / ".worker_result.json").read_text(encoding="utf-8"))
    assert abort_json["status"] == "unmanaged_error"
    assert abort_json["hadUnmanaged"] is True
    assert abort_json["replayable"] is False
    abort_evs = _read_events(abort_dir)
    assert any(ev["kind"] == "UNMANAGED" for ev in abort_evs)


# ----------------------------------------------------------------------
# 6. Parent-Death Suicide & Wall-Clock Ceiling (Deliverable 1)
# ----------------------------------------------------------------------


def test_process_watchdog_parent_death_stdin_wall_timeout_and_fork_server(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    stuck_script = tmp_path / "stuck_worker.py"
    stuck_script.write_text(
        "from rewindpy._orig import orig_sleep\norig_sleep(5.0)\n",
        encoding="utf-8",
    )
    slow_ok_script = tmp_path / "slow_ok_worker.py"
    slow_ok_script.write_text(
        "from rewindpy._orig import orig_sleep\norig_sleep(0.28)\n",
        encoding="utf-8",
    )

    def spawn_worker(
        name: str,
        script_path: Path,
        *,
        env_overrides: dict[str, str],
        stdin: Any = subprocess.DEVNULL,
    ) -> subprocess.Popen[str]:
        rdir = tmp_path / f"pw-{name}"
        cfg = _write_worker_config(tmp_path / f"{name}.json", rdir, str(script_path))
        env = os.environ.copy()
        env["REWIND_CONFIG"] = str(cfg)
        env.update(env_overrides)
        return subprocess.Popen(
            [sys.executable, "-m", "rewindpy.worker"],
            cwd=str(_PROJECT_ROOT),
            env=env,
            stdin=stdin,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )

    # 1. REWIND_WALL_TIMEOUT_MS=200 aborts with 137; =0 allows >250ms run to pass
    proc_timeout = spawn_worker(
        "wall-200",
        stuck_script,
        env_overrides={
            "REWIND_WALL_TIMEOUT_MS": "200",
            "REWIND_PARENT_PID": "0",
            "REWIND_STDIN_SENTINEL": "0",
        },
    )
    try:
        assert proc_timeout.wait(timeout=5) == 137
    finally:
        if proc_timeout.poll() is None:
            proc_timeout.kill()
            proc_timeout.wait(timeout=5)

    proc_unlimited = spawn_worker(
        "wall-0",
        slow_ok_script,
        env_overrides={
            "REWIND_WALL_TIMEOUT_MS": "0",
            "REWIND_PARENT_PID": "0",
            "REWIND_STDIN_SENTINEL": "0",
        },
    )
    try:
        assert proc_unlimited.wait(timeout=10) == 0
    finally:
        if proc_unlimited.poll() is None:
            proc_unlimited.kill()
            proc_unlimited.wait(timeout=5)

    # 2. REWIND_PARENT_PID triggers suicide (137) when parent dies
    dummy_parent = subprocess.Popen(
        [sys.executable, "-c", "import time; time.sleep(10)"],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    proc_ppid: subprocess.Popen[str] | None = None
    try:
        proc_ppid = spawn_worker(
            "ppid-watch",
            stuck_script,
            env_overrides={
                "REWIND_PARENT_PID": str(dummy_parent.pid),
                "REWIND_WALL_TIMEOUT_MS": "10000",
                "REWIND_STDIN_SENTINEL": "0",
            },
        )
        orig_sleep(0.15)
        dummy_parent.kill()
        dummy_parent.wait(timeout=5)
        assert proc_ppid.wait(timeout=5) == 137
    finally:
        if dummy_parent.poll() is None:
            dummy_parent.kill()
            dummy_parent.wait(timeout=5)
        if proc_ppid is not None and proc_ppid.poll() is None:
            proc_ppid.kill()
            proc_ppid.wait(timeout=5)

    # 3. REWIND_STDIN_SENTINEL=1 with piped stdin triggers 137 on stdin EOF
    proc_stdin = spawn_worker(
        "stdin-eof",
        stuck_script,
        env_overrides={
            "REWIND_STDIN_SENTINEL": "1",
            "REWIND_PARENT_PID": "0",
            "REWIND_WALL_TIMEOUT_MS": "10000",
        },
        stdin=subprocess.PIPE,
    )
    try:
        assert proc_stdin.stdin is not None
        orig_sleep(0.15)
        proc_stdin.stdin.close()
        assert proc_stdin.wait(timeout=5) == 137
    finally:
        if proc_stdin.poll() is None:
            proc_stdin.kill()
            proc_stdin.wait(timeout=5)

    # 4. fork_server child REWIND_WALL_TIMEOUT_MS=200 exits 137 while parent stays healthy
    if hasattr(os, "fork") and os.name == "posix":
        fs_env = os.environ.copy()
        fs_env["REWIND_PARENT_PID"] = "0"
        fs_env["REWIND_STDIN_SENTINEL"] = "0"
        fs_proc = subprocess.Popen(
            [
                sys.executable,
                "-c",
                (
                    "import os, sys, rewindpy.fork_server as fs; "
                    "os.environ['REWIND_WALL_TIMEOUT_MS'] = '200'; "
                    "raise SystemExit(fs.serve(project_root=sys.argv[1]))"
                ),
                str(tmp_path),
            ],
            cwd=str(_PROJECT_ROOT),
            env=fs_env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            assert fs_proc.stdin is not None and fs_proc.stdout is not None

            def rpc(payload: dict[str, Any]) -> dict[str, Any]:
                assert fs_proc.stdin is not None and fs_proc.stdout is not None
                fs_proc.stdin.write(json.dumps(payload) + "\n")
                fs_proc.stdin.flush()
                line = fs_proc.stdout.readline()
                assert line, f"fork_server EOF; stderr={fs_proc.stderr.read() if fs_proc.stderr else ''}"
                return json.loads(line)

            pong = rpc({"type": "ping"})
            assert pong["ok"] is True
            assert pong["canFork"] is True

            fs_run_dir = tmp_path / "fs-child-timeout"
            resp = rpc(
                {
                    "type": "run",
                    "config": {
                        "runId": "fs-timeout",
                        "runDir": str(fs_run_dir),
                        "mode": "run",
                        "strategy": "pct",
                        "seed": 0,
                        "target": str(stuck_script),
                        "targetKind": "script",
                        "projectRoot": str(tmp_path),
                    },
                }
            )
            assert resp["ok"] is True
            assert resp["mode"] == "fork"
            assert resp["status"] == "error"
            msg = resp["failure"]["message"]
            m = re.search(r"wait_status=(\d+)", msg)
            assert m is not None, f"expected wait_status in message: {msg!r}"
            assert os.waitstatus_to_exitcode(int(m.group(1))) == 137

            pong_after = rpc({"type": "ping"})
            assert pong_after["ok"] is True
            shut = rpc({"type": "shutdown"})
            assert shut == {"ok": True, "type": "shutdown"}
            assert fs_proc.wait(timeout=5) == 0
        finally:
            if fs_proc.poll() is None:
                fs_proc.kill()
                fs_proc.wait(timeout=5)


# ----------------------------------------------------------------------
# 7. Bonus Bugs #1 & #3
# ----------------------------------------------------------------------


def test_bonus_bugs_namedtuple_param_shuffle_and_clock_epoch(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    # Bonus Bug #1: NamedTuple + @pytest.mark.parametrize + pytest.param with collectionShuffle=True
    test_file = tmp_path / "test_namedtuple_param.py"
    test_file.write_text(
        "\n".join(
            [
                "from typing import NamedTuple",
                "import pytest",
                "",
                "class Pair(NamedTuple):",
                "    label: str",
                "    value: int",
                "",
                "@pytest.mark.parametrize(",
                "    'pair',",
                "    [",
                "        pytest.param(Pair('alpha', 1), id='first'),",
                "        pytest.param(Pair('beta', 2), id='second'),",
                "    ],",
                ")",
                "def test_pair(pair: Pair) -> None:",
                "    s = set([pair.label, 'shared'])",
                "    assert tuple(s) != ()",
                "    assert pair.value in (1, 2)",
            ]
        )
        + "\n",
        encoding="utf-8",
    )

    nt_run_dir = tmp_path / "nt-worker-run"
    nt_cfg = _write_worker_config(
        tmp_path / "nt_worker.json",
        nt_run_dir,
        str(test_file),
        target_kind="pytest",
        project_root=tmp_path,
        collectionShuffle=True,
    )
    env = os.environ.copy()
    env["REWIND_CONFIG"] = str(nt_cfg)
    env["REWIND_PARENT_PID"] = "0"
    env["REWIND_STDIN_SENTINEL"] = "0"
    nt_proc = subprocess.run(
        [sys.executable, "-m", "rewindpy.worker"],
        cwd=str(tmp_path),
        env=env,
        capture_output=True,
        text=True,
        timeout=15,
        check=False,
    )
    assert nt_proc.returncode == 0, nt_proc.stdout + nt_proc.stderr
    nt_result = json.loads((nt_run_dir / ".worker_result.json").read_text(encoding="utf-8"))
    assert nt_result["status"] == "pass"

    # Bonus Bug #3: REWIND_CLOCK_EPOCH_NS / REWIND_CLOCK_EPOCH_MS / REWIND_VIRTUAL_EPOCH_MS
    for env_key, raw_val, expected_sec in (
        ("REWIND_CLOCK_EPOCH_NS", "1700000123000000000", 1700000123.0),
        ("REWIND_CLOCK_EPOCH_MS", "1700000456000", 1700000456.0),
        ("REWIND_VIRTUAL_EPOCH_MS", "1700000789000", 1700000789.0),
    ):
        for k in ("REWIND_CLOCK_EPOCH_NS", "REWIND_CLOCK_EPOCH_MS", "REWIND_VIRTUAL_EPOCH_MS"):
            monkeypatch.delenv(k, raising=False)
        monkeypatch.setenv(env_key, raw_val)
        observed: list[float] = []

        def read_epoch() -> None:
            observed.append(time.time())
            time.sleep(0.05)
            observed.append(time.time())

        _, res = _run_session(
            tmp_path / f"epoch-{env_key}",
            read_epoch,
            mode="run",
            strategy="pct",
            seed=0,
        )
        assert res.status == "pass"
        assert observed == [expected_sec, expected_sec + 0.05]
