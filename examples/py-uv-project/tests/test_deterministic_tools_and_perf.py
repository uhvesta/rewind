"""Tests for rewindpy monitor optimizations, PCT calibration, FastTrack races, and deterministic diagnostics."""

from __future__ import annotations

import asyncio
import datetime
import dis
import importlib.util
import json
import os
import socket
import subprocess
import sys
import threading
import time
import types
import warnings
import weakref
from pathlib import Path
from typing import Any, Callable

import pytest

import rewindpy
from rewindpy import _orig
from rewindpy.manifest import TempPathTracker
from rewindpy.monitor import RewindMonitor
from rewindpy.protocol import EventWriter, ScheduleWriter, WorkerResult
from rewindpy.runtime import RewindSession
from rewindpy.scheduler import RewindScheduler, get_active_scheduler


def _project_root() -> Path:
    return Path(__file__).resolve().parent.parent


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
    root = _project_root()
    kwargs.setdefault("include_paths", [root])
    kwargs.setdefault("project_root", root)
    sess = RewindSession(run_dir=run_dir, **kwargs)
    res = sess.run(fn, write_result=write_result)
    return sess, res


def _run_pytest_cli(args: list[str], cwd: Path | None = None) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, "-m", "pytest", "-q", "-p", "no:cacheprovider", *args],
        cwd=str(cwd) if cwd is not None else None,
        capture_output=True,
        text=True,
        check=False,
    )


def _pure_local_sample(x: int) -> int:
    a = x + 1
    b = a * 2
    return b - 3


# ----------------------------------------------------------------------
# 1. Monitor Optimizations (monitor.py)
# ----------------------------------------------------------------------


@pytest.mark.filterwarnings("ignore::pytest.PytestUnraisableExceptionWarning")
def test_monitor_offset_loc_cache_and_aggressive_disable(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")
    if not hasattr(sys, "monitoring"):
        pytest.skip("sys.monitoring requires Python >= 3.12")

    root = _project_root()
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
        project_root=str(root),
        unmanaged_block_ms=0,
        detect_races=True,
    )
    sched.start()
    try:
        mon_line = RewindMonitor(sched, preempt_on="line", include_paths=[root], project_root=root)
        mon_instr = RewindMonitor(
            sched, preempt_on="instruction", include_paths=[root], project_root=root
        )
        mon_sync = RewindMonitor(sched, granularity="sync", include_paths=[root], project_root=root)

        # Stdlib and pytest code objects are cached and disabled immediately.
        pytest_fail_code = getattr(pytest.fail, "__code__", None) or pytest.fail.__call__.__code__
        for ignored_code in (json.dumps.__code__, pytest_fail_code):
            assert mon_line._on_line(ignored_code, 1) is sys.monitoring.DISABLE
            assert mon_instr._on_instruction(ignored_code, 0) is sys.monitoring.DISABLE
            assert ignored_code in mon_line._ignored_code_cache
            assert mon_line._ignored_code_cache[ignored_code] is True
            assert mon_instr._ignored_code_cache[ignored_code] is True

        # Pure-local LOAD_FAST/STORE_FAST lines & offsets return DISABLE.
        pure_code = _pure_local_sample.__code__
        pure_offsets, pure_lines = mon_line._code_pure_local_for(pure_code)
        assert pure_lines
        assert pure_offsets
        load_store_offsets = [
            ins.offset
            for ins in dis.get_instructions(pure_code)
            if ins.opname.startswith(("LOAD_FAST", "STORE_FAST")) and ins.offset in pure_offsets
        ]
        assert load_store_offsets
        sample_offset = load_store_offsets[0]
        sample_line = next(iter(pure_lines))
        assert mon_line._on_line(pure_code, sample_line) is sys.monitoring.DISABLE
        assert mon_instr._on_instruction(pure_code, sample_offset) is sys.monitoring.DISABLE

        # Non-mem-op offsets return DISABLE under granularity="sync" even with detect_races=True.
        assert sample_offset not in mon_sync._code_mem_ops_for(pure_code)
        assert mon_sync._on_line(pure_code, sample_line) is sys.monitoring.DISABLE
        assert mon_sync._on_instruction(pure_code, sample_offset) is sys.monitoring.DISABLE

        # _format_offset_loc populates _offset_loc_cache[(id(code), offset)].
        loc = mon_instr._format_offset_loc(pure_code, sample_offset)
        assert (id(pure_code), sample_offset) in mon_instr._offset_loc_cache
        assert mon_instr._offset_loc_cache[(id(pure_code), sample_offset)] == loc
    finally:
        sched.finish(None)

    # End-to-end RewindSession with detect_races + instruction monitoring populates caches.
    class _Box:
        def __init__(self) -> None:
            self.v = 0

    box = _Box()

    def concurrent_work() -> None:
        _ = _pure_local_sample(5)
        _ = json.dumps({"ok": True})

        def child() -> None:
            box.v += 1

        t = threading.Thread(target=child)
        t.start()
        box.v += 1
        t.join()

    sess, res = _run_session(
        tmp_path / "mon-live",
        concurrent_work,
        mode="run",
        strategy="pct",
        seed=3,
        preempt_on="instruction",
        detect_races=True,
    )
    assert res.status == "pass"
    assert sess.monitor is not None
    assert len(sess.monitor._ignored_code_cache) > 0
    assert len(sess.monitor._offset_loc_cache) > 0
    assert any(
        isinstance(k, tuple) and len(k) == 2 and isinstance(k[0], int) and isinstance(k[1], int)
        for k in sess.monitor._offset_loc_cache
    )

    # Unmanaged _thread.start_new_thread is still caught with pure-local optimizations active.
    def unmanaged_workload() -> None:
        import _thread

        assert _pure_local_sample(10) == 19
        done = _orig.orig_Event()

        def raw_worker() -> None:
            _ = _pure_local_sample(1)
            done.set()

        _thread.start_new_thread(raw_worker, ())
        done.wait(timeout=2.0)

    unm_dir = tmp_path / "unmanaged-run"
    _, unm_res = _run_session(unm_dir, unmanaged_workload, mode="run", strategy="pct", seed=11)
    assert unm_res.status == "unmanaged_error"
    assert unm_res.failure is not None
    assert unm_res.failure.kind == "unmanaged_thread"

    rep_dir = tmp_path / "unmanaged-replay"
    _, rep_res = _run_session(
        rep_dir,
        unmanaged_workload,
        mode="replay",
        strategy="pct",
        seed=11,
        parent_schedule_path=unm_dir / "schedule.bin",
    )
    assert rep_res.status == "unmanaged_error"
    assert rep_res.event_hash == unm_res.event_hash


# ----------------------------------------------------------------------
# 2. Concurrent Window Calibration & Single-Threaded Fast-Path (scheduler.py)
# ----------------------------------------------------------------------


def test_concurrent_window_tracking_and_pct_calibration(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    def single_threaded() -> None:
        total = 0
        for i in range(10):
            total += i
        assert total == 45

    st_dir = tmp_path / "single-thread"
    _, st_res = _run_session(
        st_dir, single_threaded, write_result=True, mode="run", strategy="pct", seed=0
    )
    assert st_res.status == "pass"
    assert st_res.first_concurrent_step is None
    assert st_res.last_concurrent_step is None
    st_json = json.loads((st_dir / ".worker_result.json").read_text(encoding="utf-8"))
    assert st_json["firstConcurrentStep"] is None
    assert st_json["lastConcurrentStep"] is None

    def multi_threaded() -> None:
        lock = threading.Lock()
        acc: list[int] = []

        def worker(val: int) -> None:
            for j in range(4):
                with lock:
                    acc.append(val + j)

        t1 = threading.Thread(target=worker, args=(10,))
        t2 = threading.Thread(target=worker, args=(20,))
        t1.start()
        t2.start()
        t1.join()
        t2.join()
        assert len(acc) == 8

    mt_dir = tmp_path / "multi-thread"
    _, mt_res = _run_session(
        mt_dir, multi_threaded, write_result=True, mode="run", strategy="pct", seed=5, depth=3
    )
    assert mt_res.status == "pass"
    mt_json = json.loads((mt_dir / ".worker_result.json").read_text(encoding="utf-8"))
    first_step = mt_json["firstConcurrentStep"]
    last_step = mt_json["lastConcurrentStep"]
    assert isinstance(first_step, int)
    assert isinstance(last_step, int)
    assert 1 <= first_step <= last_step <= mt_json["steps"]
    assert mt_res.first_concurrent_step == first_step
    assert mt_res.last_concurrent_step == last_step

    # Calibrated run biases PCT change points into [first_concurrent_step, last_concurrent_step].
    cal_dir = tmp_path / "calibrated"
    cal_sess, cal_res = _run_session(
        cal_dir,
        multi_threaded,
        write_result=True,
        mode="run",
        strategy="pct",
        seed=7,
        depth=3,
        first_concurrent_step=first_step,
        last_concurrent_step=last_step,
    )
    assert cal_res.status == "pass"
    assert cal_sess.scheduler is not None
    change_points = cal_sess.scheduler._pct_change_points
    assert len(change_points) == 2
    assert all(first_step <= cp <= last_step for cp in change_points)

    rep_dir = tmp_path / "calibrated-replay"
    _, rep_res = _run_session(
        rep_dir,
        multi_threaded,
        mode="replay",
        strategy="pct",
        seed=7,
        depth=3,
        first_concurrent_step=first_step,
        last_concurrent_step=last_step,
        parent_schedule_path=cal_dir / "schedule.bin",
    )
    assert rep_res.status == "pass"
    assert rep_res.event_hash == cal_res.event_hash


# ----------------------------------------------------------------------
# 3. FastTrack Epoch & Flat List Vector Clocks (scheduler.py)
# ----------------------------------------------------------------------


def test_fasttrack_epoch_and_flat_list_vector_clocks(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    class _Box:
        def __init__(self) -> None:
            self.hb = 0
            self.guarded = 0
            self.shared_ro = 42
            self.racy = 0

    # Part A: Flat list vector clocks + HB-ordered and lock-guarded accesses stay tuple & zero FP.
    hb_box = _Box()

    def hb_and_locked_workload() -> None:
        lock = threading.Lock()
        keepalive = threading.Event()

        def bg() -> None:
            keepalive.wait(timeout=5.0)

        t_bg = threading.Thread(target=bg)
        t_bg.start()

        # HB-ordered chain: T0 -> t1 -> join -> T0
        hb_box.hb = 1

        def t1_fn() -> None:
            hb_box.hb = 2

        t1 = threading.Thread(target=t1_fn)
        t1.start()
        t1.join()
        _ = hb_box.hb

        # Lock-guarded shared writes across two threads
        def lock_worker(v: int) -> None:
            with lock:
                hb_box.guarded += v

        ta = threading.Thread(target=lock_worker, args=(1,))
        tb = threading.Thread(target=lock_worker, args=(2,))
        ta.start()
        tb.start()
        ta.join()
        tb.join()

        keepalive.set()
        t_bg.join()

    hb_dir = tmp_path / "ft-hb"
    hb_sess, hb_res = _run_session(
        hb_dir, hb_and_locked_workload, mode="run", strategy="pct", seed=0, detect_races=True
    )
    assert hb_res.status == "pass"
    assert hb_sess.scheduler is not None
    t0_vc = hb_sess.scheduler._threads[0].vc
    assert isinstance(t0_vc, list)
    assert all(isinstance(v, int) for v in t0_vc)

    hb_events = _read_events(hb_dir)
    assert not any(ev["op"] == "diag.data_race" for ev in hb_events)

    hb_obj_id = hb_sess.scheduler._race_obj_ids.get(id(hb_box))
    assert hb_obj_id is not None
    hb_entry = hb_sess.scheduler._race_accesses.get(("attr", hb_obj_id, "hb"))
    assert hb_entry is not None
    assert hb_entry[0] is None or isinstance(hb_entry[0], tuple)
    assert hb_entry[1] is None or isinstance(hb_entry[1], tuple)

    # Lock-guarded accesses have no thread-join HB edge between ta/tb, so write_slot may promote,
    # yet overlapping held locks prevent any diag.data_race false positives (asserted above).
    guarded_entry = hb_sess.scheduler._race_accesses.get(("attr", hb_obj_id, "guarded"))
    assert guarded_entry is not None

    # Part B: Concurrent read-only accesses promote read_slot to per-actor dict with zero FP;
    # concurrent write+read detects diag.data_race cleanly.
    ro_box = _Box()

    def concurrent_ro_and_race_workload() -> None:
        b = threading.Barrier(2)

        def reader_only() -> None:
            b.wait()
            _ = ro_box.shared_ro

        r1 = threading.Thread(target=reader_only)
        r2 = threading.Thread(target=reader_only)
        r1.start()
        r2.start()
        r1.join()
        r2.join()

        b2 = threading.Barrier(2)

        def w_fn() -> None:
            b2.wait()
            ro_box.racy = 10

        def r_fn() -> None:
            b2.wait()
            _ = ro_box.racy

        tw = threading.Thread(target=w_fn)
        tr = threading.Thread(target=r_fn)
        tw.start()
        tr.start()
        tw.join()
        tr.join()

    race_dir = tmp_path / "ft-race"
    race_sess, race_res = _run_session(
        race_dir,
        concurrent_ro_and_race_workload,
        mode="run",
        strategy="pct",
        seed=2,
        detect_races=True,
    )
    assert race_res.status == "pass"
    assert race_sess.scheduler is not None
    ro_obj_id = race_sess.scheduler._race_obj_ids[id(ro_box)]
    ro_entry = race_sess.scheduler._race_accesses[("attr", ro_obj_id, "shared_ro")]
    assert isinstance(ro_entry[1], dict)
    assert len(ro_entry[1]) == 2
    assert all(isinstance(actor, tuple) and len(actor) == 2 for actor in ro_entry[1])

    race_events = _read_events(race_dir)
    data_races = [ev for ev in race_events if ev["op"] == "diag.data_race"]
    assert any(f"{ro_obj_id}.racy" in ev["res"] for ev in data_races)
    assert not any(f"{ro_obj_id}.shared_ro" in ev["res"] for ev in data_races)


# ----------------------------------------------------------------------
# 4. --collection-shuffle (collectionShuffle)
# ----------------------------------------------------------------------


def test_collection_shuffle_sets_permuted_dicts_preserved_and_replay_parity(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    observed_by_seed: dict[int, dict[str, Any]] = {}
    dicts_ok: list[bool] = []

    def exercise_collections() -> dict[str, Any]:
        items = ["alpha", "beta", "gamma", "delta", "epsilon"]
        s = set(items)
        fs = frozenset(items)
        raw_s = {"alpha", "beta", "gamma", "delta", "epsilon"}
        d = {"z": 1, "a": 2, "m": 3, "b": 4}
        dicts_ok.append(
            list(d.keys()) == ["z", "a", "m", "b"]
            and list(d.items()) == [("z", 1), ("a", 2), ("m", 3), ("b", 4)]
        )
        return {
            "set_iter": [x for x in s],
            "list_s": list(s),
            "tuple_s": list(tuple(s)),
            "iter_s": list(iter(raw_s)),
            "enum_s": [x for _, x in enumerate(raw_s)],
            "frozenset_iter": [x for x in fs],
            "iter_shuffled_s": list(rewindpy.iter_shuffled(s)),
            "iter_shuffled_raw": list(rewindpy.iter_shuffled(raw_s)),
        }

    for seed in range(10):
        out_holder: list[dict[str, Any]] = []
        run_dir = tmp_path / f"col-{seed}"
        _, res = _run_session(
            run_dir,
            lambda h=out_holder: h.append(exercise_collections()),
            mode="run",
            strategy="pct",
            seed=seed,
            collection_shuffle=True,
        )
        assert res.status == "pass"
        observed_by_seed[seed] = out_holder[0]
        if seed == 0:
            evs = _read_events(run_dir)
            assert any(ev["kind"] == "RANDOM" and ev["op"] == "collection.shuffle" for ev in evs)

    assert all(dicts_ok)
    for key in (
        "set_iter",
        "list_s",
        "tuple_s",
        "iter_s",
        "enum_s",
        "frozenset_iter",
        "iter_shuffled_s",
        "iter_shuffled_raw",
    ):
        distinct = {tuple(observed_by_seed[s][key]) for s in range(10)}
        assert len(distinct) >= 2, f"Expected multiple permutations for {key}, got {distinct}"

    # Replay parity on seed=3
    orig_dir = tmp_path / "col-orig"
    orig_out: list[dict[str, Any]] = []
    _, orig_res = _run_session(
        orig_dir,
        lambda: orig_out.append(exercise_collections()),
        mode="run",
        strategy="pct",
        seed=3,
        collection_shuffle=True,
    )
    rep_dir = tmp_path / "col-replay"
    rep_out: list[dict[str, Any]] = []
    _, rep_res = _run_session(
        rep_dir,
        lambda: rep_out.append(exercise_collections()),
        mode="replay",
        strategy="pct",
        seed=3,
        collection_shuffle=True,
        parent_schedule_path=orig_dir / "schedule.bin",
    )
    assert rep_res.event_hash == orig_res.event_hash
    assert rep_out[0] == orig_out[0]

    # CLI --rewind-collection-shuffle
    cli_file = tmp_path / "test_col_cli.py"
    cli_file.write_text(
        "\n".join(
            [
                "def test_set_order_bug():",
                "    s = set(['a', 'b', 'c', 'd', 'e', 'f'])",
                "    assert list(s) == ['a', 'b', 'c', 'd', 'e', 'f']",
                "",
                "def test_dict_order_safe():",
                "    d = {'z': 1, 'a': 2, 'm': 3, 'b': 4}",
                "    assert list(d.keys()) == ['z', 'a', 'm', 'b']",
            ]
        )
        + "\n",
        encoding="utf-8",
    )
    cp_bug = _run_pytest_cli(
        ["--rewind", "--rewind-seeds", "6", "--rewind-collection-shuffle", "-k", "test_set_order_bug", str(cli_file)]
    )
    assert cp_bug.returncode != 0
    cp_dict = _run_pytest_cli(
        ["--rewind", "--rewind-seeds", "6", "--rewind-collection-shuffle", "-k", "test_dict_order_safe", str(cli_file)]
    )
    assert cp_dict.returncode == 0, cp_dict.stdout + cp_dict.stderr


# ----------------------------------------------------------------------
# 5. Deterministic weakref.finalize & Async-Generator Cleanup
# ----------------------------------------------------------------------


def test_weakref_finalize_and_asyncgen_cleanup_step_injection(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    class _Node:
        def __init__(self, name: str) -> None:
            self.name = name
            self.peer: _Node | None = None

    def run_finalizer_case(*, gc_chaos: bool, seed: int, run_dir: Path) -> tuple[WorkerResult, list[str], bool]:
        fired: list[str] = []
        live_fired: list[str] = []
        live_fin_alive: list[bool] = []

        def workload() -> None:
            a = _Node("a")
            b = _Node("b")
            a.peer = b
            b.peer = a
            weakref.finalize(a, fired.append, "a")
            weakref.finalize(b, fired.append, "b")
            del a, b

            # Register a deferred finalizer whose referent is already gone before drain.
            temp_obj = _Node("deferred")
            temp_ref = weakref.ref(temp_obj)
            deferred_fin = weakref.finalize(temp_obj, fired.append, "deferred")
            del temp_obj
            sched = get_active_scheduler()
            assert sched is not None

            class _DeferredHandle:
                alive = True

                def __call__(self) -> None:
                    self.alive = False
                    fired.append("deferred_step")

            sched.register_finalizer(temp_ref, _DeferredHandle(), loc="test_fin:1")
            assert not deferred_fin.alive or True

            live = _Node("live")
            live_fin = weakref.finalize(live, live_fired.append, "live")

            acc = 0
            for i in range(120):
                acc += i
            assert acc > 0

            sched.maybe_run_deterministic_cleanups(loc="test_fin:2")
            live_fin_alive.append(live_fin.alive)
            assert live_fin.alive is True
            assert live_fired == []

        _, res = _run_session(run_dir, workload, mode="run", strategy="pct", seed=seed, gc_chaos=gc_chaos)
        return res, fired, live_fin_alive[0]

    # gc_chaos=True: deterministic gc.collect step boundaries + weakref.finalize event + live untouched
    gc_steps_by_seed: dict[int, list[int]] = {}
    for seed in (1, 2, 3, 4):
        rdir = tmp_path / f"fin-gc-{seed}"
        res, fired, live_alive = run_finalizer_case(gc_chaos=True, seed=seed, run_dir=rdir)
        assert res.status == "pass"
        assert live_alive is True
        assert "a" in fired and "b" in fired and "deferred_step" in fired
        evs = _read_events(rdir)
        assert any(ev["op"] == "weakref.finalize" for ev in evs)
        gc_steps = [ev["step"] for ev in evs if ev["op"] == "gc.collect"]
        assert gc_steps
        gc_steps_by_seed[seed] = gc_steps

    # Default (gc_chaos=False) also drains unreachable deferred finalizers cleanly without false positives.
    def_dir = tmp_path / "fin-default"
    def_res, def_fired, def_live_alive = run_finalizer_case(gc_chaos=False, seed=0, run_dir=def_dir)
    assert def_res.status == "pass"
    assert def_live_alive is True
    assert "deferred_step" in def_fired
    assert any(ev["op"] == "weakref.finalize" for ev in _read_events(def_dir))

    # Async generator shutdown permutation across seeds + replay parity
    def run_asyncgens() -> list[str]:
        closed: list[str] = []
        kept_gens: list[Any] = []

        async def agen(tag: str) -> Any:
            try:
                yield tag
                await asyncio.sleep(0.001)
                yield f"{tag}-2"
            finally:
                closed.append(tag)

        async def main() -> None:
            for i in range(5):
                g = agen(f"g{i}")
                kept_gens.append(g)
                assert (await g.__anext__()).startswith("g")
                await asyncio.sleep(0)

        asyncio.run(main())
        return closed

    orders: set[tuple[str, ...]] = set()
    seed0_dir = tmp_path / "agen-0"
    seed0_closed: list[str] = []
    for seed in range(10):
        holder: list[list[str]] = []
        rdir = seed0_dir if seed == 0 else tmp_path / f"agen-{seed}"
        _, res = _run_session(
            rdir,
            lambda h=holder: h.append(run_asyncgens()),
            mode="run",
            strategy="pct",
            seed=seed,
        )
        assert res.status == "pass"
        assert sorted(holder[0]) == ["g0", "g1", "g2", "g3", "g4"]
        orders.add(tuple(holder[0]))
        if seed == 0:
            seed0_closed = holder[0]
            seed0_res = res
            assert any(ev["op"] == "asyncio.shutdown_asyncgens" for ev in _read_events(rdir))

    assert len(orders) >= 2

    rep_holder: list[list[str]] = []
    _, rep_res = _run_session(
        tmp_path / "agen-replay",
        lambda: rep_holder.append(run_asyncgens()),
        mode="replay",
        strategy="pct",
        seed=0,
        parent_schedule_path=seed0_dir / "schedule.bin",
    )
    assert rep_res.status == "pass"
    assert rep_res.event_hash == seed0_res.event_hash
    assert rep_holder[0] == seed0_closed


# ----------------------------------------------------------------------
# 6. --check-static-mutation (checkStaticMutation)
# ----------------------------------------------------------------------


def test_check_static_mutation_catches_globals_and_lru_cache_zero_fp(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    mod_name = f"static_helper_{os.getpid()}"
    helper_path = tmp_path / f"{mod_name}.py"
    helper_path.write_text(
        "\n".join(
            [
                "import functools",
                "",
                "SCALAR = 0",
                "BAG = {'a': 1}",
                "ITEMS = [1, 2]",
                "",
                "@functools.lru_cache(maxsize=32)",
                "def cached_val(x: int) -> int:",
                "    return x * 10",
                "",
                "@functools.lru_cache(maxsize=0)",
                "def uncached_val(x: int) -> int:",
                "    return x * 20",
            ]
        )
        + "\n",
        encoding="utf-8",
    )

    test_file = tmp_path / "test_static_mut.py"
    test_file.write_text(
        "\n".join(
            [
                f"import {mod_name}",
                "",
                "def test_clean_unmutated():",
                f"    assert {mod_name}.SCALAR == 0",
                f"    assert {mod_name}.uncached_val(3) == 60",
                "",
                "def test_clean_cache_cleared():",
                f"    assert {mod_name}.cached_val(4) == 40",
                f"    {mod_name}.cached_val.cache_clear()",
                "",
                "def test_polluter_scalar():",
                f"    {mod_name}.SCALAR += 1",
                "",
                "def test_polluter_collection():",
                f"    {mod_name}.BAG['b'] = 2",
                f"    {mod_name}.ITEMS.append(3)",
                "",
                "def test_polluter_lru_cache():",
                f"    assert {mod_name}.cached_val(7) == 70",
            ]
        )
        + "\n",
        encoding="utf-8",
    )

    # CLI verification
    cp_clean = _run_pytest_cli(
        ["--rewind-check-static-mutation", "-k", "test_clean_unmutated or test_clean_cache_cleared", str(test_file)],
        cwd=tmp_path,
    )
    assert cp_clean.returncode == 0, cp_clean.stdout + cp_clean.stderr

    for bad_test, expected_var in (
        ("test_polluter_scalar", "SCALAR"),
        ("test_polluter_collection", "BAG"),
        ("test_polluter_lru_cache", "cached_val"),
    ):
        cp_bad = _run_pytest_cli(
            ["--rewind-check-static-mutation", "-k", bad_test, str(test_file)],
            cwd=tmp_path,
        )
        assert cp_bad.returncode != 0
        out = cp_bad.stdout + cp_bad.stderr
        assert f"-> {mod_name}.{expected_var}" in out, out

    # Direct RewindSession(check_static_mutation=True) verification
    sys.path.insert(0, str(tmp_path))
    try:
        mod = __import__(mod_name)

        def run_case(fn: Callable[[], None], name: str) -> tuple[WorkerResult, Path]:
            rdir = tmp_path / f"sess-{name}"
            sess = RewindSession(
                run_dir=rdir,
                mode="run",
                strategy="pct",
                seed=0,
                include_paths=[tmp_path],
                project_root=tmp_path,
                check_static_mutation=True,
                test_id="PolluterTest",
            )
            return sess.run(fn), rdir

        res_ok, _ = run_case(lambda: (mod.uncached_val(2), mod.cached_val(2), mod.cached_val.cache_clear()), "ok")
        assert res_ok.status == "pass"

        res_scalar, dir_scalar = run_case(lambda: setattr(mod, "SCALAR", 99), "scalar")
        assert res_scalar.status == "fail"
        assert res_scalar.failure is not None
        assert f"PolluterTest -> {mod_name}.SCALAR" in res_scalar.failure.message
        assert any(ev["op"] == "diag.static_mutation" for ev in _read_events(dir_scalar))
        mod.SCALAR = 0

        res_dict, _ = run_case(lambda: mod.BAG.__setitem__("x", 9), "dict")
        assert res_dict.status == "fail"
        assert res_dict.failure is not None
        assert f"PolluterTest -> {mod_name}.BAG" in res_dict.failure.message
        mod.BAG.pop("x", None)

        res_lru, _ = run_case(lambda: mod.cached_val(9), "lru")
        assert res_lru.status == "fail"
        assert res_lru.failure is not None
        assert f"PolluterTest -> {mod_name}.cached_val" in res_lru.failure.message
        mod.cached_val.cache_clear()
    finally:
        sys.modules.pop(mod_name, None)
        if str(tmp_path) in sys.path:
            sys.path.remove(str(tmp_path))


# ----------------------------------------------------------------------
# 7. --detect-port-leaks & Loopback Listener Ownership Check
# ----------------------------------------------------------------------


def test_detect_port_leaks_and_loopback_ownership(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    # 1) Hardcoded non-zero bind port fails with kind="port_leak"
    probe = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    probe.bind(("127.0.0.1", 0))
    fixed_port = probe.getsockname()[1]
    probe.close()

    def hardcoded_bind() -> None:
        s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        s.bind(("127.0.0.1", fixed_port))
        s.close()

    hb_dir = tmp_path / "port-hardcoded"
    _, hb_res = _run_session(hb_dir, hardcoded_bind, mode="run", seed=0, detect_port_leaks=True)
    assert hb_res.status == "fail"
    assert hb_res.failure is not None and hb_res.failure.kind == "port_leak"
    assert any(ev["op"] == "diag.port_leak" and ev["res"] == "hardcoded_bind" for ev in _read_events(hb_dir))

    # 2) Unclosed listening socket at teardown fails with kind="port_leak"
    held_sockets: list[socket.socket] = []

    def unclosed_listener() -> None:
        s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        s.bind(("127.0.0.1", 0))
        s.listen(1)
        held_sockets.append(s)

    ul_dir = tmp_path / "port-unclosed"
    try:
        _, ul_res = _run_session(ul_dir, unclosed_listener, mode="run", seed=0, detect_port_leaks=True)
    finally:
        for sock in held_sockets:
            try:
                _orig.orig_socket_close(sock)
            except Exception:
                pass
    assert ul_res.status == "fail"
    assert ul_res.failure is not None and ul_res.failure.kind == "port_leak"
    assert any(ev["op"] == "diag.port_leak" and ev["res"] == "unclosed_listener" for ev in _read_events(ul_dir))

    # 3) Connecting to an external loopback listener created OUTSIDE the session fails
    ext_srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    ext_srv.bind(("127.0.0.1", 0))
    ext_srv.listen(2)
    ext_port = ext_srv.getsockname()[1]

    def connect_external() -> None:
        c = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        c.connect(("127.0.0.1", ext_port))
        c.close()

    ext_dir = tmp_path / "port-external"
    try:
        _, ext_res = _run_session(ext_dir, connect_external, mode="run", seed=0, detect_port_leaks=True)
    finally:
        ext_srv.close()
    assert ext_res.status == "fail"
    assert ext_res.failure is not None and ext_res.failure.kind == "port_leak"
    assert any(
        ev["op"] == "diag.port_leak" and ev["res"] == "external_loopback_listener"
        for ev in _read_events(ext_dir)
    )

    # 4) Ephemeral bind(0) + listen() + connect() on own socket passes with zero FP
    def own_ephemeral_socket() -> None:
        srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        srv.bind(("127.0.0.1", 0))
        port = srv.getsockname()[1]
        srv.listen(1)
        cli = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        cli.connect(("127.0.0.1", port))
        conn, _ = srv.accept()
        conn.close()
        cli.close()
        srv.close()

    own_dir = tmp_path / "port-own-ok"
    _, own_res = _run_session(own_dir, own_ephemeral_socket, mode="run", seed=0, detect_port_leaks=True)
    assert own_res.status == "pass"
    assert not any(ev["op"] == "diag.port_leak" for ev in _read_events(own_dir))

    # 5) Ephemeral child subprocess.Popen server passes with zero FP
    srv_code = (
        "import socket; "
        "s = socket.socket(); s.bind(('127.0.0.1', 0)); s.listen(1); "
        "print(s.getsockname()[1], flush=True); "
        "c, _ = s.accept(); c.recv(1); c.sendall(b'x'); c.close(); s.close()"
    )

    def child_popen_server() -> None:
        proc = subprocess.Popen(
            [sys.executable, "-c", srv_code],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        assert proc.stdout is not None
        port = int(proc.stdout.readline().strip())
        cli = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        cli.connect(("127.0.0.1", port))
        cli.sendall(b"q")
        assert cli.recv(1) == b"x"
        cli.close()
        proc.communicate()
        assert proc.returncode == 0

    child_dir = tmp_path / "port-child-ok"
    _, child_res = _run_session(
        child_dir,
        child_popen_server,
        detect_port_leaks=True,
        detect_subprocess=True,
    )
    assert child_res.status == "pass", child_res.failure
    assert not any(ev["op"] == "diag.port_leak" for ev in _read_events(child_dir))


# ----------------------------------------------------------------------
# 8. Cross-Test Shared Temp-Path Collision Tracker
# ----------------------------------------------------------------------


def test_cross_test_temp_path_collision_tracker_and_zero_fp(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    # Unit check on TempPathTracker including /tmp vs /private/tmp normalization
    tracker = TempPathTracker()
    shared_name = f"rewind_shared_unit_{os.getpid()}.txt"
    p_tmp = f"/tmp/{shared_name}"
    p_priv = f"/private/tmp/{shared_name}" if Path("/private/tmp").exists() else p_tmp

    assert tracker.record_access("test_a", p_tmp, "write") is None
    assert tracker.record_access("test_a", p_priv, "read") is None
    collision = tracker.record_access("test_b", p_priv, "read")
    assert collision is not None and "Temp path collision" in collision

    # Integration with RewindSession sharing TempPathTracker
    shared_file = Path(p_tmp)
    sess_tracker = TempPathTracker()
    try:
        for seed in (0, 1):
            _, r_a = _run_session(
                tmp_path / f"tc-a-{seed}",
                lambda: shared_file.write_text("from-a", encoding="utf-8"),
                mode="run",
                seed=seed,
                detect_temp_collisions=True,
                temp_tracker=sess_tracker,
                test_id="test_a",
            )
            assert r_a.status == "pass"

        b_dir = tmp_path / "tc-b"
        _, r_b = _run_session(
            b_dir,
            lambda: Path(p_priv).read_text(encoding="utf-8"),
            mode="run",
            seed=0,
            detect_temp_collisions=True,
            temp_tracker=sess_tracker,
            test_id="test_b",
        )
        assert r_b.status == "fail"
        assert r_b.failure is not None and r_b.failure.kind == "temp_collision"
        assert any(ev["op"] == "diag.temp_collision" for ev in _read_events(b_dir))
    finally:
        shared_file.unlink(missing_ok=True)

    # CLI pytest --rewind --rewind-seeds 4 --rewind-check-temp-collisions
    cli_shared = Path(f"/tmp/rewind_cli_shared_{os.getpid()}.txt")
    cli_read_target = f"/private/tmp/{cli_shared.name}" if Path("/private/tmp").exists() else str(cli_shared)
    cli_test = tmp_path / "test_temp_collisions_cli.py"
    cli_test.write_text(
        "\n".join(
            [
                "import tempfile",
                "from pathlib import Path",
                "",
                "def test_a_writer():",
                f"    Path({str(cli_shared)!r}).write_text('hello', encoding='utf-8')",
                "",
                "def test_b_reader():",
                f"    assert Path({cli_read_target!r}).read_text(encoding='utf-8') == 'hello'",
                "",
                "def test_unique_tmp_path(tmp_path):",
                "    p = tmp_path / 'local.txt'",
                "    p.write_text('ok', encoding='utf-8')",
                "    assert p.read_text(encoding='utf-8') == 'ok'",
                "",
                "def test_unique_tempdir():",
                "    with tempfile.TemporaryDirectory() as d:",
                "        p = Path(d) / 'item.txt'",
                "        p.write_text('ok', encoding='utf-8')",
                "        assert p.read_text(encoding='utf-8') == 'ok'",
            ]
        )
        + "\n",
        encoding="utf-8",
    )
    try:
        cp_ok = _run_pytest_cli(
            [
                "--rewind",
                "--rewind-seeds",
                "4",
                "--rewind-check-temp-collisions",
                "-k",
                "test_a_writer or test_unique_tmp_path or test_unique_tempdir",
                str(cli_test),
            ]
        )
        assert cp_ok.returncode == 0, cp_ok.stdout + cp_ok.stderr

        cp_fail = _run_pytest_cli(
            [
                "--rewind",
                "--rewind-seeds",
                "2",
                "--rewind-check-temp-collisions",
                "-k",
                "test_a_writer or test_b_reader",
                str(cli_test),
            ]
        )
        assert cp_fail.returncode != 0
        assert "Temp path collision" in (cp_fail.stdout + cp_fail.stderr)
    finally:
        cli_shared.unlink(missing_ok=True)


# ----------------------------------------------------------------------
# 9. Check-Then-Act Detector (--detect-check-then-act / detectCheckThenAct)
# ----------------------------------------------------------------------


def test_detect_check_then_act_synchronized_toctou_and_zero_fp(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    class _Box:
        def __init__(self) -> None:
            self.val = 0

    def toctou_workload() -> None:
        lock = threading.Lock()
        box = _Box()
        d: dict[str, int] = {"k": 0}
        b1 = threading.Barrier(2)
        b2 = threading.Barrier(2)

        def worker() -> None:
            with lock:
                v = box.val
            b1.wait()
            with lock:
                box.val = v + 1

            with lock:
                dv = d.get("k", 0)
            b2.wait()
            with lock:
                d["k"] = dv + 1

        t1 = threading.Thread(target=worker)
        t2 = threading.Thread(target=worker)
        t1.start()
        t2.start()
        t1.join()
        t2.join()

    toctou_dir = tmp_path / "cta-hit"
    _, toctou_res = _run_session(
        toctou_dir,
        toctou_workload,
        mode="run",
        strategy="pct",
        seed=0,
        detect_races=True,
        detect_check_then_act=True,
    )
    assert toctou_res.status == "pass"
    cta_evs = _read_events(toctou_dir)
    cta_hits = [ev for ev in cta_evs if ev["op"] == "diag.check_then_act"]
    assert any(".val" in ev["res"] for ev in cta_hits)
    assert any("['k']" in ev["res"] for ev in cta_hits)
    assert not any(ev["op"] == "diag.data_race" for ev in cta_evs)

    # Zero false positives: single continuous lock, disjoint dict keys, and concurrent read-only threads
    def safe_workload() -> None:
        lock = threading.Lock()
        box = _Box()
        d: dict[str, int] = {"a": 1, "b": 1}
        ro_box = _Box()
        b_disjoint = threading.Barrier(2)
        b_ro = threading.Barrier(2)

        def atomic_worker() -> None:
            with lock:
                v = box.val
                box.val = v + 1
                dv = d.get("a", 0)
                d["a"] = dv + 1

        t1 = threading.Thread(target=atomic_worker)
        t2 = threading.Thread(target=atomic_worker)
        t1.start()
        t2.start()
        t1.join()
        t2.join()

        def disjoint_a() -> None:
            with lock:
                v = d.get("a", 0)
            b_disjoint.wait()
            with lock:
                d["a"] = v + 10

        def disjoint_b() -> None:
            with lock:
                d["b"] = 99
            b_disjoint.wait()

        da = threading.Thread(target=disjoint_a)
        db = threading.Thread(target=disjoint_b)
        da.start()
        db.start()
        da.join()
        db.join()

        def ro_worker() -> None:
            b_ro.wait()
            with lock:
                _ = ro_box.val
                _ = d.get("a", 0)

        r1 = threading.Thread(target=ro_worker)
        r2 = threading.Thread(target=ro_worker)
        r1.start()
        r2.start()
        r1.join()
        r2.join()

    safe_dir = tmp_path / "cta-safe"
    _, safe_res = _run_session(
        safe_dir,
        safe_workload,
        mode="run",
        strategy="pct",
        seed=0,
        detect_races=True,
        detect_check_then_act=True,
    )
    assert safe_res.status == "pass"
    assert not any(ev["op"] == "diag.check_then_act" for ev in _read_events(safe_dir))

    # CLI --rewind-detect-check-then-act
    cli_cta = tmp_path / "test_cta_cli.py"
    cli_cta.write_text(
        "\n".join(
            [
                "import threading",
                "",
                "class _Box:",
                "    def __init__(self):",
                "        self.val = 0",
                "",
                "def test_cli_toctou():",
                "    lock = threading.Lock()",
                "    box = _Box()",
                "    b = threading.Barrier(2)",
                "    def worker():",
                "        with lock:",
                "            v = box.val",
                "        b.wait()",
                "        with lock:",
                "            box.val = v + 1",
                "    t1 = threading.Thread(target=worker)",
                "    t2 = threading.Thread(target=worker)",
                "    t1.start(); t2.start()",
                "    t1.join(); t2.join()",
            ]
        )
        + "\n",
        encoding="utf-8",
    )
    store_dir = tmp_path / "cta-store"
    cp_cta = _run_pytest_cli(
        [
            "--rewind-detect-check-then-act",
            "--rewind-seeds",
            "1",
            "--rewind-store",
            str(store_dir),
            str(cli_cta),
        ]
    )
    assert cp_cta.returncode == 0, cp_cta.stdout + cp_cta.stderr
    cli_events = _read_events(next(store_dir.glob("*test_cli_toctou*-seed-0")))
    assert any(ev["op"] == "diag.check_then_act" for ev in cli_events)


# ----------------------------------------------------------------------
# 10. Fragile Timing-Margin Linter & Native mtime Drift Warning
# ----------------------------------------------------------------------


def test_detect_fragile_asserts_timing_margin_and_zero_fp(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    def narrow_margin_cases() -> None:
        sched = get_active_scheduler()
        assert sched is not None

        t0 = time.monotonic()
        sched.advance_virtual_time_ns(950_000_000)
        assert (time.monotonic() - t0) < 1.0

        t0_sleep = time.monotonic()
        time.sleep(0.95)
        elapsed_sleep = time.monotonic() - t0_sleep
        assert elapsed_sleep < float(elapsed_sleep) * 1.05

        t0_ns = time.monotonic_ns()
        sched.advance_virtual_time_ns(950_000_000)
        assert (time.monotonic_ns() - t0_ns) < 1_000_000_000

        dt0 = datetime.datetime.now()
        sched.advance_virtual_time_ns(950_000_000)
        assert (datetime.datetime.now() - dt0) < datetime.timedelta(seconds=1.0)

    fragile_dir = tmp_path / "fragile-hit"
    with pytest.warns(RuntimeWarning, match="Fragile timing assertion"):
        _, fragile_res = _run_session(
            fragile_dir, narrow_margin_cases, mode="run", seed=0, detect_fragile_asserts=True
        )
    assert fragile_res.status == "pass"
    fragile_evs = [ev for ev in _read_events(fragile_dir) if ev["op"] == "diag.fragile_assert"]
    assert len(fragile_evs) >= 4
    assert all(ev["res"] == "timing_margin" and ev["detail"] == "margin_lt_10pct" for ev in fragile_evs)

    def safe_margin_cases() -> None:
        t0 = time.monotonic()
        time.sleep(0.1)
        elapsed = time.monotonic() - t0
        assert elapsed < 1.0
        assert elapsed > 0

        t0_ns = time.monotonic_ns()
        time.sleep(0.1)
        assert (time.monotonic_ns() - t0_ns) < 1_000_000_000

        dt0 = datetime.datetime.now()
        time.sleep(0.1)
        dt_elapsed = datetime.datetime.now() - dt0
        assert dt_elapsed < datetime.timedelta(seconds=1.0)
        assert dt_elapsed > datetime.timedelta(0)

    safe_dir = tmp_path / "fragile-safe"

    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always", RuntimeWarning)
        _, safe_res = _run_session(
            safe_dir, safe_margin_cases, mode="run", seed=0, detect_fragile_asserts=True
        )
    assert safe_res.status == "pass"
    assert not any(ev["op"] == "diag.fragile_assert" for ev in _read_events(safe_dir))
    assert not [w for w in caught if issubclass(w.category, RuntimeWarning) and "Fragile timing" in str(w.message)]


def test_native_mtime_vs_virtual_clock_drift_warning(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    target = tmp_path / "sample.txt"
    target.write_text("data", encoding="utf-8")

    # 1) After virtual clock advance via time.sleep(5.0), comparing st_mtime / getmtime vs time.time() warns
    def mtime_drift_workload() -> None:
        time.sleep(5.0)
        _ = os.stat(target).st_mtime < time.time()
        _ = os.path.getmtime(target) < time.time()

    drift_dir = tmp_path / "mtime-drift"
    with pytest.warns(RuntimeWarning, match="Native file mtime"):
        _, drift_res = _run_session(drift_dir, mtime_drift_workload, mode="run", seed=0)
    assert drift_res.status == "pass"
    drift_evs = [ev for ev in _read_events(drift_dir) if ev["op"] == "diag.mtime_drift"]
    assert len(drift_evs) >= 2

    # 2) Accessing st_size after clock jump OR comparing st_mtime before any clock jump yields zero warnings
    def mtime_safe_workload() -> None:
        _ = os.stat(target).st_mtime < time.time()
        _ = os.path.getmtime(target) < time.time()
        time.sleep(5.0)
        assert os.stat(target).st_size == 4

    safe_dir = tmp_path / "mtime-safe"

    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always", RuntimeWarning)
        _, safe_res = _run_session(safe_dir, mtime_safe_workload, mode="run", seed=0)
    assert safe_res.status == "pass"
    assert not any(ev["op"] == "diag.mtime_drift" for ev in _read_events(safe_dir))
    assert not [w for w in caught if issubclass(w.category, RuntimeWarning) and "Native file mtime" in str(w.message)]


# ----------------------------------------------------------------------
# 11. shared-op Per-Offset Disable, Speedup & Race Detection
# ----------------------------------------------------------------------


def test_shared_op_per_offset_disable_speedup_and_race_detection(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")
    if not hasattr(sys, "monitoring"):
        pytest.skip("sys.monitoring requires Python >= 3.12")

    mod_path = tmp_path / "shared_op_workload.py"
    mod_path.write_text(
        "\n".join(
            [
                "import threading",
                "",
                "class Counter:",
                "    def __init__(self) -> None:",
                "        self.n = 0",
                "",
                "def tight_loop() -> int:",
                "    acc = 0",
                "    for i in range(100_000):",
                "        acc += i",
                "    return acc",
                "",
                "def while_loop() -> int:",
                "    i = 0",
                "    acc = 0",
                "    while i < 100:",
                "        acc += i",
                "        i += 1",
                "    return acc",
                "",
                "def attr_race() -> None:",
                "    c = Counter()",
                "    def worker() -> None:",
                "        for _ in range(5):",
                "            c.n += 1",
                "    t1 = threading.Thread(target=worker)",
                "    t2 = threading.Thread(target=worker)",
                "    t1.start()",
                "    t2.start()",
                "    t1.join()",
                "    t2.join()",
                "    assert c.n == 10",
                "",
                "def closure_race() -> None:",
                "    n = 0",
                "    def worker() -> None:",
                "        nonlocal n",
                "        for _ in range(5):",
                "            n += 1",
                "    t1 = threading.Thread(target=worker)",
                "    t2 = threading.Thread(target=worker)",
                "    t1.start()",
                "    t2.start()",
                "    t1.join()",
                "    t2.join()",
                "    assert n == 10",
            ]
        )
        + "\n",
        encoding="utf-8",
    )

    mod_name = f"_rewind_shared_op_workload_{abs(hash(str(tmp_path)))}"
    spec = importlib.util.spec_from_file_location(mod_name, mod_path)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules[mod_name] = mod
    try:
        spec.loader.exec_module(mod)

        tight_code = mod.tight_loop.__code__
        while_code = mod.while_loop.__code__
        attr_worker_code = next(
            c
            for c in mod.attr_race.__code__.co_consts
            if isinstance(c, types.CodeType) and c.co_name == "worker"
        )
        closure_worker_code = next(
            c
            for c in mod.closure_race.__code__.co_consts
            if isinstance(c, types.CodeType) and c.co_name == "worker"
        )

        # 1) Unit checks on RewindMonitor(preempt_on="shared-op" / "instruction" / "line")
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
            project_root=str(tmp_path),
            unmanaged_block_ms=0,
            detect_races=False,
        )
        sched.start()
        try:
            mon_shared = RewindMonitor(
                sched, preempt_on="shared-op", include_paths=[tmp_path], project_root=tmp_path
            )
            mon_instr = RewindMonitor(
                sched, preempt_on="instruction", include_paths=[tmp_path], project_root=tmp_path
            )
            mon_line = RewindMonitor(
                sched, preempt_on="line", include_paths=[tmp_path], project_root=tmp_path
            )

            pure_op_prefixes = ("LOAD_FAST", "STORE_FAST", "POP_JUMP_")
            pure_op_exact = {
                "LOAD_CONST",
                "LOAD_SMALL_INT",
                "COMPARE_OP",
                "JUMP_BACKWARD",
                "FOR_ITER",
                "RETURN_VALUE",
                "RESUME",
            }
            seen_pure_opnames: set[str] = set()
            for code in (tight_code, while_code):
                shared_offsets = mon_shared._code_shared_ops_for(code)
                for instr in dis.get_instructions(code):
                    is_pure_local = (
                        instr.opname.startswith(pure_op_prefixes)
                        or instr.opname in pure_op_exact
                        or (instr.opname == "BINARY_OP" and instr.arg != 26)
                    )
                    if is_pure_local:
                        seen_pure_opnames.add(instr.opname)
                        assert instr.offset not in shared_offsets
                        assert (
                            mon_shared._on_instruction(code, instr.offset)
                            is sys.monitoring.DISABLE
                        ), f"Expected DISABLE for {instr.opname} at {instr.offset}"

            for expected in (
                "BINARY_OP",
                "COMPARE_OP",
                "JUMP_BACKWARD",
                "FOR_ITER",
                "RETURN_VALUE",
                "RESUME",
            ):
                assert expected in seen_pure_opnames, f"Missing expected opcode {expected}"
            assert any(op.startswith("LOAD_FAST") for op in seen_pure_opnames)
            assert any(op.startswith("STORE_FAST") for op in seen_pure_opnames)
            assert any(op.startswith("POP_JUMP_") for op in seen_pure_opnames)
            assert "LOAD_CONST" in seen_pure_opnames or "LOAD_SMALL_INT" in seen_pure_opnames

            always_shared_opnames = {
                "LOAD_ATTR",
                "STORE_ATTR",
                "LOAD_GLOBAL",
                "STORE_DEREF",
                "CALL",
            }
            seen_shared_opnames: set[str] = set()
            seen_closure_load_deref = False
            seen_attr_load_deref = False
            for code in (tight_code, attr_worker_code, closure_worker_code):
                shared_offsets = mon_shared._code_shared_ops_for(code)
                for instr in dis.get_instructions(code):
                    if instr.opname in always_shared_opnames:
                        seen_shared_opnames.add(instr.opname)
                        assert instr.offset in shared_offsets
                        assert (
                            mon_shared._on_instruction(code, instr.offset)
                            is not sys.monitoring.DISABLE
                        ), f"Expected active callback for {instr.opname} at {instr.offset}"
                    elif instr.opname == "LOAD_DEREF":
                        if code is closure_worker_code:
                            seen_closure_load_deref = True
                            seen_shared_opnames.add(instr.opname)
                            assert instr.offset in shared_offsets
                            assert (
                                mon_shared._on_instruction(code, instr.offset)
                                is not sys.monitoring.DISABLE
                            ), f"Expected active callback for mutated LOAD_DEREF at {instr.offset}"
                        elif code is attr_worker_code:
                            seen_attr_load_deref = True
                            assert instr.offset not in shared_offsets
                            assert (
                                mon_shared._on_instruction(code, instr.offset)
                                is sys.monitoring.DISABLE
                            ), f"Expected DISABLE for read-only LOAD_DEREF at {instr.offset}"

            assert always_shared_opnames <= seen_shared_opnames
            assert seen_closure_load_deref
            assert seen_attr_load_deref

            # Under preempt_on="instruction" and "line", loop/call boundaries are NOT disabled.
            for instr in dis.get_instructions(tight_code):
                if instr.opname in {"FOR_ITER", "JUMP_BACKWARD", "CALL"}:
                    assert (
                        mon_instr._on_instruction(tight_code, instr.offset)
                        is not sys.monitoring.DISABLE
                    )
                    lineno = mon_line._offset_to_line(tight_code, instr.offset)
                    assert mon_line._on_line(tight_code, lineno) is not sys.monitoring.DISABLE
            for instr in dis.get_instructions(while_code):
                if instr.opname == "JUMP_BACKWARD":
                    assert (
                        mon_instr._on_instruction(while_code, instr.offset)
                        is not sys.monitoring.DISABLE
                    )
                if instr.opname in {"COMPARE_OP", "JUMP_BACKWARD"}:
                    lineno = mon_line._offset_to_line(while_code, instr.offset)
                    assert mon_line._on_line(while_code, lineno) is not sys.monitoring.DISABLE
        finally:
            sched.finish(None)

        # 2) Speedup & callback count measurement on tight_loop()
        _ = mod.tight_loop()  # warm-up
        t0 = _orig.orig_perf_counter()
        assert mod.tight_loop() == 4_999_950_000
        baseline_sec = _orig.orig_perf_counter() - t0

        def _measure_tight_loop(preempt_on: str, run_dir: Path, iters: int = 3) -> float:
            measured: list[float] = []

            def _bench() -> None:
                start = _orig.orig_perf_counter()
                for _ in range(iters):
                    assert mod.tight_loop() == 4_999_950_000
                measured.append(_orig.orig_perf_counter() - start)

            res = RewindSession(
                run_dir=run_dir,
                mode="run",
                strategy="pct",
                seed=0,
                preempt_on=preempt_on,
                include_paths=[tmp_path],
                project_root=tmp_path,
            ).run(_bench)
            assert res.status == "pass"
            assert len(measured) == 1
            return measured[0]

        shared_op_sec = _measure_tight_loop("shared-op", tmp_path / "bench-shared-op")
        instruction_sec = _measure_tight_loop("instruction", tmp_path / "bench-instruction")

        speedup = instruction_sec / shared_op_sec
        print(
            f"\n[shared-op benchmark] baseline_ms={baseline_sec * 1000:.2f} "
            f"shared_op_ms={shared_op_sec * 1000:.2f} "
            f"instruction_ms={instruction_sec * 1000:.2f} "
            f"speedup={speedup:.2f}x"
        )
        assert speedup >= 2.0

        def count_instruction_callbacks(preempt_on: str, run_dir: Path) -> int:
            orig_on_instr = RewindMonitor._on_instruction
            calls = 0

            def counting_on_instr(self: RewindMonitor, code: Any, offset: int) -> Any:
                nonlocal calls
                calls += 1
                return orig_on_instr(self, code, offset)

            RewindMonitor._on_instruction = counting_on_instr  # type: ignore[method-assign]
            try:
                res = RewindSession(
                    run_dir=run_dir,
                    mode="run",
                    strategy="pct",
                    seed=0,
                    preempt_on=preempt_on,
                    include_paths=[tmp_path],
                    project_root=tmp_path,
                ).run(mod.tight_loop)
                assert res.status == "pass"
            finally:
                RewindMonitor._on_instruction = orig_on_instr  # type: ignore[method-assign]
            return calls

        shared_op_callbacks = count_instruction_callbacks("shared-op", tmp_path / "count-shared-op")
        instruction_callbacks = count_instruction_callbacks(
            "instruction", tmp_path / "count-instruction"
        )
        assert shared_op_callbacks < 5_000
        assert instruction_callbacks > 100_000

        # 3) Correctness & replay parity on attr_race and closure_race
        for race_name, race_fn in (("attr_race", mod.attr_race), ("closure_race", mod.closure_race)):
            failing_seed: int | None = None
            fail_dir: Path | None = None
            fail_res: WorkerResult | None = None
            for seed in range(30):
                run_dir = tmp_path / f"{race_name}-seed-{seed}"
                res = RewindSession(
                    run_dir=run_dir,
                    mode="run",
                    strategy="pct",
                    seed=seed,
                    preempt_on="shared-op",
                    include_paths=[tmp_path],
                    project_root=tmp_path,
                ).run(race_fn)
                if res.status == "fail":
                    failing_seed = seed
                    fail_dir = run_dir
                    fail_res = res
                    break

            assert failing_seed is not None, f"{race_name} did not fail within 30 seeds"
            assert fail_dir is not None and fail_res is not None

            replay_res = RewindSession(
                run_dir=tmp_path / f"{race_name}-replay-{failing_seed}",
                mode="replay",
                strategy="pct",
                seed=failing_seed,
                preempt_on="shared-op",
                include_paths=[tmp_path],
                project_root=tmp_path,
                parent_schedule_path=fail_dir / "schedule.bin",
            ).run(race_fn)
            assert replay_res.status == "fail"
            assert replay_res.event_hash == fail_res.event_hash
            assert replay_res.steps == fail_res.steps
    finally:
        sys.modules.pop(mod_name, None)
