"""Regression tests for Wave N Carbon Python findings (N-PY-01..09) and OSS-01 / OSS-03."""

from __future__ import annotations

import asyncio
import collections
import glob
import json
import os
import sys
import threading
import unittest
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest

from rewindpy import _orig, monitor, patch, runtime, worker
from rewindpy.monitor import _MISSING, RewindMonitor, _eval_mem_expr
from rewindpy.protocol import EventWriter, ScheduleWriter, WorkerConfig
from rewindpy.runtime import RewindSession
from rewindpy.scheduler import (
    _CANONICAL_MISSING,
    ManagedThread,
    RewindAbortError,
    RewindScheduler,
    canonicalize_safe_race_key,
    resolve_nonprimitive_race_key,
)


@pytest.fixture(autouse=True)
def _clean_wave_n_state():
    was_patched = patch._PATCHED
    prev_trace = sys.gettrace()
    prev_threading_trace = threading.gettrace() if hasattr(threading, "gettrace") else None
    patch.uninstall_patches()
    try:
        yield
    finally:
        patch.uninstall_patches()
        sys.settrace(prev_trace)
        threading.settrace(prev_threading_trace)
        if was_patched:
            patch.install_patches()


def _make_sched(
    tmp_path: Path,
    *,
    seed: int = 1,
    detect_races: bool = False,
    gc_chaos: bool = False,
    listdir_shuffle: bool = False,
) -> RewindScheduler:
    return RewindScheduler(
        mode="run",
        strategy="pct",
        seed=seed,
        depth=2,
        max_steps=50_000,
        timeout_virtual_ns=5_000_000_000,
        schedule_writer=ScheduleWriter(tmp_path / "schedule.bin", seed=seed),
        event_writer=EventWriter(tmp_path / "events.jsonl"),
        detect_races=detect_races,
        gc_chaos=gc_chaos,
        listdir_shuffle=listdir_shuffle,
        unmanaged_block_ms=0,
        record_manifest=False,
    )


def _read_events(run_dir: Path) -> list[dict[str, Any]]:
    events_path = run_dir / "events.jsonl"
    if not events_path.is_file():
        return []
    return [
        json.loads(line)
        for line in events_path.read_text(encoding="utf-8").splitlines()
        if line.strip()
    ]


# ---------------------------------------------------------------------------
# OSS-01: Python 3.14 glob._StringGlobber.scandir 3-tuple compatibility
# ---------------------------------------------------------------------------


def test_oss_01_glob_string_globber_314_tuple_scandir_and_313_compat(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    files_dir = tmp_path / "files"
    files_dir.mkdir()
    (files_dir / "a.txt").write_text("a", encoding="utf-8")
    (files_dir / "b.txt").write_text("b", encoding="utf-8")
    (files_dir / "c.txt").write_text("c", encoding="utf-8")

    # 1. Simulate CPython 3.14 glob._StringGlobber.scandir yielding (entry, name, path) 3-tuples
    #    and calling os.scandir(path) internally.
    class Fake314StringGlobber:
        @staticmethod
        def scandir(path: Any):
            with os.scandir(path) as entries:
                for entry in entries:
                    yield entry, entry.name, entry.path

    orig_314_scandir = Fake314StringGlobber.scandir
    monkeypatch.setattr(_orig, "_glob_StringGlobber", Fake314StringGlobber)
    monkeypatch.setattr(_orig, "orig_glob_StringGlobber_scandir", orig_314_scandir)

    patch.install_patches()
    try:
        # Must NOT overwrite 3.14's 3-tuple generator with raw _patched_scandir.
        assert Fake314StringGlobber.scandir is orig_314_scandir

        seen_orders: list[list[tuple[str, str]]] = []
        for seed in (1, 2, 3):
            def _run_314_glob() -> None:
                got = [(name, path) for _e, name, path in Fake314StringGlobber.scandir(str(files_dir))]
                seen_orders.append(got)

            res = RewindSession(
                run_dir=tmp_path / f"run_314_{seed}",
                seed=seed,
                listdir_shuffle=True,
                suppress_exceptions=False,
            ).run(_run_314_glob)
            assert res.status == "pass", res.failure
        assert all(sorted(name for name, _ in items) == ["a.txt", "b.txt", "c.txt"] for items in seen_orders)
    finally:
        patch.uninstall_patches()
        assert Fake314StringGlobber.scandir is orig_314_scandir

    # 2. On Python 3.13 (where _StringGlobber.scandir is os.scandir), install/uninstall still works.
    if getattr(glob, "_StringGlobber", None) is not None:
        orig_cls = glob._StringGlobber
        orig_fn = orig_cls.scandir
        monkeypatch.setattr(_orig, "_glob_StringGlobber", orig_cls)
        monkeypatch.setattr(_orig, "orig_glob_StringGlobber_scandir", orig_fn)
        patch.install_patches()
        try:
            if orig_fn is _orig.orig_scandir:
                assert orig_cls.scandir is patch._patched_scandir
            glob_got: list[str] = []

            def _run_313_glob() -> None:
                glob_got.extend(sorted(glob.glob(str(files_dir / "*.txt"))))

            res_glob = RewindSession(
                run_dir=tmp_path / "run_glob",
                seed=1,
                listdir_shuffle=True,
                suppress_exceptions=False,
            ).run(_run_313_glob)
            assert res_glob.status == "pass", res_glob.failure
            assert glob_got == [
                str(files_dir / "a.txt"),
                str(files_dir / "b.txt"),
                str(files_dir / "c.txt"),
            ]
        finally:
            patch.uninstall_patches()
            assert orig_cls.scandir is orig_fn


# ---------------------------------------------------------------------------
# OSS-03: Nonexistent pytest node ID never reports status='pass'
# ---------------------------------------------------------------------------


def test_oss_03_nonexistent_pytest_nodeid_reports_harness_error_not_pass(
    tmp_path: Path,
) -> None:
    proj = tmp_path / "proj"
    (proj / "tests").mkdir(parents=True)
    # Include module-level threading lock usage so import during collection produces steps > 0
    # (verifying triage/runner also cannot fall into deterministic_failure or contradictory pass).
    (proj / "tests" / "test_sample.py").write_text(
        """
import threading

_lk = threading.Lock()
with _lk:
    _INIT = 1

def test_existing():
    assert _INIT == 1
""",
        encoding="utf-8",
    )

    for idx, target in enumerate(
        (
            "tests/test_sample.py::test_nonexistent_node",
            "tests/nonexistent_file.py::test_anything",
        )
    ):
        run_dir = tmp_path / f"run_missing_{idx}"
        cfg = WorkerConfig(
            run_id=f"oss03-{idx}",
            run_dir=run_dir,
            mode="run",
            strategy="pct",
            seed=1,
            depth=2,
            max_steps=50_000,
            timeout_virtual_ns=5_000_000_000,
            fork_from_step=None,
            parent_schedule_path=None,
            parent_events_path=None,
            target=target,
            target_kind="pytest",
            preempt_on="shared-op",
            debug=False,
            unmanaged_block_ms=0,
            project_root=proj,
        )
        res = worker.execute_worker_config(cfg, write_result=True)
        assert res.status == "harness_error", (target, res)
        assert res.status != "pass"
        assert res.exit_code == 1
        assert res.target_reached is False
        assert res.valid_completion is False
        assert res.failure is not None
        assert res.failure.kind == "harness_error"
        assert "not found" in res.failure.message.lower()
        assert res.target_name is not None and "no tests collected" in res.target_name

        raw_json = json.loads((run_dir / ".worker_result.json").read_text(encoding="utf-8"))
        assert raw_json["status"] == "harness_error"
        assert raw_json["targetReached"] is False
        assert raw_json["failure"]["kind"] == "harness_error"


# ---------------------------------------------------------------------------
# N-PY-01: Finished OS thread identities are removed and rejected
# ---------------------------------------------------------------------------


def test_n_py_01_finished_os_tid_removed_and_rejected(tmp_path: Path) -> None:
    child_ident_box: list[int] = []
    cleanup_checks: dict[str, Any] = {}

    def _program() -> None:
        sched = runtime.get_active_session().scheduler
        assert sched is not None

        def _worker() -> None:
            child_ident_box.append(_orig.orig_get_ident())

        t = threading.Thread(target=_worker)
        t.start()
        t.join()

        cid = child_ident_box[0]
        cleanup_checks["in_os_to_managed_after_join"] = cid in sched._os_to_managed
        cleanup_checks["is_managed_after_join"] = sched.is_managed_os_thread(cid)
        cleanup_checks["get_managed_after_join"] = sched.get_managed_thread(cid)

        # Even if a stale finished ManagedThread remains in _os_to_managed (simulating a race
        # or OS TID reuse before cleanup), managed-thread validation rejects finished callers.
        stale_ident = 999_888_777
        stale_mt = ManagedThread(
            tid=99,
            name="T99",
            cond=_orig.RawCondition(sched._sched_lock),
            os_thread_ident=stale_ident,
            state="finished",
        )
        sched._os_to_managed[stale_ident] = stale_mt
        try:
            cleanup_checks["stale_is_managed"] = sched.is_managed_os_thread(stale_ident)
            cleanup_checks["stale_get_managed"] = sched.get_managed_thread(stale_ident)
        finally:
            sched._os_to_managed.pop(stale_ident, None)

    res = RewindSession(
        run_dir=tmp_path / "npy01",
        seed=1,
        suppress_exceptions=False,
    ).run(_program)
    assert res.status == "pass", res.failure
    assert cleanup_checks["in_os_to_managed_after_join"] is False
    assert cleanup_checks["is_managed_after_join"] is False
    assert cleanup_checks["get_managed_after_join"] is None
    assert cleanup_checks["stale_is_managed"] is False
    assert cleanup_checks["stale_get_managed"] is None

    # Verify _require_caller_locked and RewindMonitor callbacks reject a finished ManagedThread.
    sched = _make_sched(tmp_path / "npy01_direct")
    sched.start()
    try:
        cur_ident = _orig.orig_get_ident()
        t0 = sched._os_to_managed[cur_ident]
        t0.state = "finished"
        with sched._sched_lock:
            with pytest.raises(RewindAbortError):
                sched._require_caller_locked()

        mon = RewindMonitor(sched, include_paths=[__file__])

        def _dummy() -> None:
            pass

        with pytest.raises(RewindAbortError):
            mon._on_py_start(_dummy.__code__, 0)
    finally:
        sched.finish()


# ---------------------------------------------------------------------------
# N-PY-02: Child bootstrap exceptions signal ready_event and propagate to parent
# ---------------------------------------------------------------------------


def test_n_py_02_child_bootstrap_exception_signals_ready_and_propagates(tmp_path: Path) -> None:
    def _program_caught() -> None:
        class BadGetAttrThread(threading.Thread):
            def __init__(self) -> None:
                super().__init__()
                # Ensure hasattr(thread_obj, "_ident") in _child_thread_entry invokes
                # __getattr__ on both RewindThread and orig_Thread subclasses.
                self.__dict__.pop("_ident", None)

            def __getattr__(self, name: str) -> Any:
                # Execute a couple of lines under monitor before raising to verify
                # the child is already registered as managed and does not deadlock.
                marker = name
                if marker == "_ident":
                    raise RuntimeError("boom in BadGetAttrThread.__getattr__")
                raise AttributeError(name)

        t = BadGetAttrThread()
        with pytest.raises(RuntimeError, match="boom in BadGetAttrThread.__getattr__"):
            t.start()

        sched = runtime.get_active_session().scheduler
        assert sched is not None
        assert sched.live_thread_count == 1
        assert len(sched._threads) == 1
        assert list(sched._os_to_managed.keys()) == [_orig.orig_get_ident()]

        # A subsequent normal thread still runs cleanly.
        ran: list[int] = []
        ok = threading.Thread(target=lambda: ran.append(1))
        ok.start()
        ok.join()
        assert ran == [1]

    res = RewindSession(
        run_dir=tmp_path / "npy02_caught",
        seed=1,
        preempt_on="line",
        include_paths=[__file__],
        suppress_exceptions=False,
    ).run(_program_caught)
    assert res.status == "pass", res.failure
    events = _read_events(tmp_path / "npy02_caught")
    # Failed child bootstrap rolled back _next_tid without emitting orphan THREAD_END,
    # so the subsequent normal thread got T1 and has exactly one balanced THREAD_CREATE..THREAD_END.
    t1_kinds = [e.get("kind") for e in events if e.get("tid") == "T1" or e.get("res") == "T1"]
    assert t1_kinds.count("THREAD_CREATE") == 1
    assert t1_kinds.count("THREAD_END") == 1
    assert t1_kinds[0] == "THREAD_CREATE"
    assert t1_kinds[-1] == "THREAD_END"

    def _program_uncaught() -> None:
        class BadSetAttrThread(threading.Thread):
            def __init__(self, **kw: Any) -> None:
                super().__init__(**kw)
                self.__dict__["_ident"] = None

            def __setattr__(self, name: str, value: Any) -> None:
                if name == "_ident" and value is not None:
                    raise ValueError("boom in BadSetAttrThread.__setattr__")
                super().__setattr__(name, value)

        t = BadSetAttrThread(target=lambda: None)
        t.start()

    res_uncaught = RewindSession(
        run_dir=tmp_path / "npy02_uncaught",
        seed=1,
        suppress_exceptions=True,
    ).run(_program_uncaught)
    assert res_uncaught.status == "fail"
    assert res_uncaught.failure is not None
    assert "boom in BadSetAttrThread.__setattr__" in res_uncaught.failure.message
    uncaught_events = _read_events(tmp_path / "npy02_uncaught")
    assert [e for e in uncaught_events if e.get("tid") == "T1" or e.get("res") == "T1"] == []


# ---------------------------------------------------------------------------
# N-PY-03: PEP 669 arms already-running frame when initial epoch is active
# ---------------------------------------------------------------------------


@pytest.mark.skipif(not hasattr(sys, "monitoring"), reason="requires PEP 669 sys.monitoring")
def test_n_py_03_pep669_arms_existing_frame_on_initial_concurrent_epoch(tmp_path: Path) -> None:
    def _direct_context_body() -> tuple[int, bool, int, int]:
        with RewindSession(
            run_dir=tmp_path / "npy03",
            seed=1,
            preempt_on="instruction",
            include_paths=[__file__],
            suppress_exceptions=False,
        ) as sess:
            x = 1
            y = x + 2
            z = y * 3
            mon = sess.monitor
            sched = sess.scheduler
            assert mon is not None and sched is not None
            cur_code = sys._getframe().f_code
            local_ev = sys.monitoring.get_local_events(mon._tool_id, cur_code)
            return z, (cur_code in mon._armed_codes), local_ev, sched._progress_counter

    z, armed, local_ev, prog = _direct_context_body()
    assert z == 9
    assert armed is True
    assert (local_ev & sys.monitoring.events.INSTRUCTION) != 0
    assert prog > 0


# ---------------------------------------------------------------------------
# N-PY-04: _start_settrace() arms existing frames and restores local trace state
# ---------------------------------------------------------------------------


def test_n_py_04_settrace_arms_existing_frames_and_restores_previous_state(tmp_path: Path) -> None:
    sched = _make_sched(tmp_path / "npy04")
    sched.start()
    prev_trace_calls: list[str] = []

    def _prev_local(frame: Any, event: str, arg: Any) -> Any:
        prev_trace_calls.append(event)
        return _prev_local

    def _prev_dispatch(frame: Any, event: str, arg: Any) -> Any:
        return _prev_local

    try:
        sys.settrace(_prev_dispatch)

        def _inner_with_existing_frame() -> tuple[int, Any, bool, int]:
            cur_frame = sys._getframe()
            assert cur_frame.f_trace is _prev_local
            assert cur_frame.f_trace_opcodes is False

            mon = RewindMonitor(
                sched,
                preempt_on="shared-op",
                include_paths=[__file__],
                force_settrace=True,
            )
            mon.start()
            try:
                assert cur_frame.f_trace == mon._trace_local
                assert cur_frame.f_trace_opcodes is True
                box = SimpleNamespace(val=0)
                box.val = 42  # shared-op in the already-running frame!
                prog_during = sched._progress_counter
            finally:
                mon.stop()
            return box.val, cur_frame.f_trace, cur_frame.f_trace_opcodes, prog_during

        val, restored_trace, restored_opcodes, prog_during = _inner_with_existing_frame()
        assert val == 42
        assert prog_during > 0
        assert restored_trace is _prev_local
        assert restored_opcodes is False
        assert sys.gettrace() is _prev_dispatch
    finally:
        sys.settrace(None)
        sched.finish()


# ---------------------------------------------------------------------------
# N-PY-05: _eval_mem_expr avoids user __hash__/__eq__/__missing__ in monitor
# ---------------------------------------------------------------------------


def test_n_py_05_eval_mem_expr_avoids_user_hash_eq_missing_in_monitor(tmp_path: Path) -> None:
    hook_calls: list[str] = []

    class SpyKey:
        def __init__(self, tag: int) -> None:
            self.tag = tag

        def __hash__(self) -> int:
            hook_calls.append("SpyKey.__hash__")
            return self.tag

        def __eq__(self, other: object) -> bool:
            hook_calls.append("SpyKey.__eq__")
            return isinstance(other, SpyKey) and self.tag == other.tag

    class SpyDefaultDict(dict):
        def __missing__(self, key: Any) -> Any:
            hook_calls.append(f"__missing__:{key!r}")
            val = {"count": 0}
            self[key] = val
            return val

    k = SpyKey(7)
    d = {k: {"count": 0}}
    dd = SpyDefaultDict()
    plain = {"a": {"count": 1}}
    hook_calls.clear()

    frame = sys._getframe()
    assert _eval_mem_expr(("subscr", ("local", "d"), ("local", "k")), frame) is _MISSING
    assert _eval_mem_expr(("subscr", ("local", "dd"), ("const", "miss")), frame) is _MISSING
    assert _eval_mem_expr(("subscr", ("local", "plain"), ("const", "a")), frame) == {"count": 1}
    assert hook_calls == []

    # End-to-end RewindSession with detect_races=True must not invoke extra __hash__/__eq__/__missing__.
    def _program() -> None:
        key = SpyKey(11)
        nested: dict[Any, dict[str, int]] = {key: {"count": 0}}
        dd_local = SpyDefaultDict()
        dd_local["x"]["count"] = 1

        def _w() -> None:
            nested[key]["count"] = 1

        def _r() -> None:
            _ = nested[key]["count"]

        t1 = threading.Thread(target=_w)
        t2 = threading.Thread(target=_r)
        t1.start()
        t2.start()
        t1.join()
        t2.join()

    hook_calls.clear()
    res = RewindSession(
        run_dir=tmp_path / "npy05",
        seed=1,
        detect_races=True,
        suppress_exceptions=False,
    ).run(_program)
    assert res.status == "pass", res.failure
    # Program itself does:
    # - 1 hash in `{key: ...}` literal
    # - 1 __missing__ for `dd_local["x"]`
    # - 1 hash in `nested[key]["count"] = 1`
    # - 1 hash in `nested[key]["count"]`
    # Monitor must add ZERO extra __hash__, __eq__, or __missing__ calls.
    assert hook_calls.count("SpyKey.__hash__") == 3
    assert hook_calls.count("SpyKey.__eq__") == 0
    assert hook_calls == [
        "SpyKey.__hash__",
        "__missing__:'x'",
        "SpyKey.__hash__",
        "SpyKey.__hash__",
    ] or sorted(hook_calls) == sorted(
        ["SpyKey.__hash__", "__missing__:'x'", "SpyKey.__hash__", "SpyKey.__hash__"]
    )


# ---------------------------------------------------------------------------
# N-PY-06: Canonicalize immutable built-in keys and wildcard other non-primitives
# ---------------------------------------------------------------------------


def test_n_py_06_canonical_immutable_keys_and_conservative_custom_key_races(
    tmp_path: Path,
) -> None:
    fs_a = frozenset([1, 2])
    fs_b = frozenset([2, 1])
    assert fs_a is not fs_b
    assert canonicalize_safe_race_key(fs_a) == canonicalize_safe_race_key(fs_b) == frozenset({1, 2})
    assert resolve_nonprimitive_race_key(fs_a) == resolve_nonprimitive_race_key(fs_b)

    long_t1 = tuple(range(15))
    long_t2 = tuple(range(15))
    assert long_t1 is not long_t2
    assert canonicalize_safe_race_key(long_t1) == canonicalize_safe_race_key(long_t2) == long_t1
    assert canonicalize_safe_race_key(range(0, 2, 2)) == canonicalize_safe_race_key(range(0, 1))

    class EqCustomKey:
        def __init__(self, v: int) -> None:
            self.v = v

        def __hash__(self) -> int:
            return self.v

        def __eq__(self, other: object) -> bool:
            return isinstance(other, EqCustomKey) and self.v == other.v

    assert canonicalize_safe_race_key(EqCustomKey(1)) is _CANONICAL_MISSING
    assert resolve_nonprimitive_race_key(EqCustomKey(1)) == "*"
    assert resolve_nonprimitive_race_key((1, EqCustomKey(1))) == "*"
    assert resolve_nonprimitive_race_key(frozenset([EqCustomKey(1)])) == "*"

    def _run_race(fn: Any, name: str) -> list[dict[str, Any]]:
        run_dir = tmp_path / name
        res = RewindSession(
            run_dir=run_dir,
            seed=1,
            detect_races=True,
            suppress_exceptions=False,
        ).run(fn)
        assert res.status == "pass", res.failure
        return [ev for ev in _read_events(run_dir) if ev.get("op") == "diag.data_race"]

    # 1. Equal distinct frozenset([1]) keys trigger data race detection.
    def _fs_race() -> None:
        d = {frozenset([1]): 0}

        def w() -> None:
            d[frozenset([1])] = 10

        def r() -> None:
            _ = d[frozenset([1])]

        t1 = threading.Thread(target=w)
        t2 = threading.Thread(target=r)
        t1.start()
        t2.start()
        t1.join()
        t2.join()

    assert _run_race(_fs_race, "npy06_fs_race")

    # 2. Disjoint frozenset keys do NOT report false positive races.
    def _fs_disjoint() -> None:
        d = {frozenset([1]): 0, frozenset([2]): 0}

        def w1() -> None:
            d[frozenset([1])] = 10

        def w2() -> None:
            d[frozenset([2])] = 20

        t1 = threading.Thread(target=w1)
        t2 = threading.Thread(target=w2)
        t1.start()
        t2.start()
        t1.join()
        t2.join()

    assert _run_race(_fs_disjoint, "npy06_fs_disjoint") == []

    # 3. Equal distinct long tuples and equal distinct custom key instances trigger data races.
    def _long_tuple_race() -> None:
        d = {tuple(range(12)): 0}

        def w() -> None:
            d[tuple(range(12))] = 1

        def r() -> None:
            _ = d[tuple(range(12))]

        t1 = threading.Thread(target=w)
        t2 = threading.Thread(target=r)
        t1.start()
        t2.start()
        t1.join()
        t2.join()

    assert _run_race(_long_tuple_race, "npy06_tuple_race")

    def _custom_eq_race() -> None:
        d = {EqCustomKey(1): 0}

        def w() -> None:
            d[EqCustomKey(1)] = 1

        def r() -> None:
            _ = d[EqCustomKey(1)]

        t1 = threading.Thread(target=w)
        t2 = threading.Thread(target=r)
        t1.start()
        t2.start()
        t1.join()
        t2.join()

    assert _run_race(_custom_eq_race, "npy06_custom_eq_race")


# ---------------------------------------------------------------------------
# N-PY-07: _without_pytest() runs both pytest-style items and unittest.TestCase
# ---------------------------------------------------------------------------


def test_n_py_07_without_pytest_discovers_mixed_unittest_and_pytest_items(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    (tmp_path / "mixed_both.py").write_text(
        """
import unittest

RAN = []

def test_py_func():
    RAN.append("py_func")

class TestPyClass:
    def test_py_method(self):
        RAN.append("py_method")

class MyUnitCase(unittest.TestCase):
    def test_ut_method(self):
        RAN.append("ut_method")
""",
        encoding="utf-8",
    )
    (tmp_path / "mixed_unsupported.py").write_text(
        """
import unittest

RAN = []

def test_needs_fixture(tmp_path):
    RAN.append("should_not_run")

class MyUnitCase(unittest.TestCase):
    def test_ut_method(self):
        RAN.append("ut_should_not_silently_pass")
""",
        encoding="utf-8",
    )

    monkeypatch.syspath_prepend(str(tmp_path))
    monkeypatch.setattr(worker.importlib.util, "find_spec", lambda _name: None)

    sys.modules.pop("mixed_both", None)
    fn_both, inc_both = worker._build_target_callable(
        SimpleNamespace(target_kind="pytest", target="mixed_both.py"), tmp_path
    )
    res_both = RewindSession(
        run_dir=tmp_path / "npy07_both",
        seed=1,
        include_paths=inc_both,
        project_root=tmp_path,
        track_target_reached=True,
        suppress_exceptions=False,
    ).run(fn_both)
    assert res_both.status == "pass", res_both.failure
    assert res_both.target_reached is True
    assert set(sys.modules["mixed_both"].RAN) == {"py_func", "py_method", "ut_method"}

    sys.modules.pop("mixed_unsupported", None)
    fn_bad, inc_bad = worker._build_target_callable(
        SimpleNamespace(target_kind="pytest", target="mixed_unsupported.py"), tmp_path
    )
    res_bad = RewindSession(
        run_dir=tmp_path / "npy07_bad",
        seed=1,
        include_paths=inc_bad,
        project_root=tmp_path,
        track_target_reached=True,
        suppress_exceptions=True,
    ).run(fn_bad)
    assert res_bad.status == "harness_error"
    assert res_bad.target_reached is False
    assert res_bad.failure is not None and res_bad.failure.kind == "harness_error"
    assert sys.modules["mixed_unsupported"].RAN == []


# ---------------------------------------------------------------------------
# N-PY-08: _without_pytest() setup_module/teardown_module and setup_class/teardown_class
# ---------------------------------------------------------------------------


def test_n_py_08_without_pytest_module_and_class_lifecycle_hooks(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    (tmp_path / "npy08_hooks.py").write_text(
        """
LOG = []

def setup_module(mod):
    LOG.append(("setup_module", mod.__name__))

def teardown_module(mod):
    LOG.append(("teardown_module", mod.__name__))

def setup_function(fn):
    LOG.append(("setup_function", fn.__name__))

def teardown_function(fn):
    LOG.append(("teardown_function", fn.__name__))

def test_fn():
    LOG.append(("body", "test_fn"))

class TestClassHooks:
    @classmethod
    def setup_class(cls):
        LOG.append(("setup_class", cls.__name__))

    @classmethod
    def teardown_class(cls):
        LOG.append(("teardown_class", cls.__name__))

    def setup_method(self, method):
        LOG.append(("setup_method", method.__name__))

    def teardown_method(self, method):
        LOG.append(("teardown_method", method.__name__))

    def test_m1(self):
        LOG.append(("body", "test_m1"))

    async def test_m2(self):
        LOG.append(("body", "test_m2"))
""",
        encoding="utf-8",
    )

    (tmp_path / "npy08_fail_mod_setup.py").write_text(
        """
LOG = []

def setup_module(mod):
    LOG.append("setup_module_fail")
    raise RuntimeError("mod setup boom")

def teardown_module(mod):
    LOG.append("teardown_module_should_not_run")

def test_body():
    LOG.append("body_should_not_run")
""",
        encoding="utf-8",
    )

    (tmp_path / "npy08_fail_cls_setup.py").write_text(
        """
LOG = []

def setup_module(mod):
    LOG.append("setup_module")

def teardown_module(mod):
    LOG.append("teardown_module")

class TestBrokenClass:
    def setup_class(cls):
        LOG.append("setup_class_fail")
        raise RuntimeError("cls setup boom")

    def teardown_class(cls):
        LOG.append("teardown_class_should_not_run")

    def test_m(self):
        LOG.append("body_should_not_run")
""",
        encoding="utf-8",
    )

    monkeypatch.syspath_prepend(str(tmp_path))

    # 1. Whole-module execution runs module + class + method/function hooks in pytest order.
    sys.modules.pop("npy08_hooks", None)
    fn_all, inc_all = worker._without_pytest("npy08_hooks.py", tmp_path)
    res_all = RewindSession(
        run_dir=tmp_path / "npy08_all",
        seed=1,
        include_paths=inc_all,
        project_root=tmp_path,
        track_target_reached=True,
    ).run(fn_all)
    assert res_all.status == "pass", res_all.failure
    assert sys.modules["npy08_hooks"].LOG == [
        ("setup_module", "npy08_hooks"),
        ("setup_function", "test_fn"),
        ("body", "test_fn"),
        ("teardown_function", "test_fn"),
        ("setup_class", "TestClassHooks"),
        ("setup_method", "test_m1"),
        ("body", "test_m1"),
        ("teardown_method", "test_m1"),
        ("setup_method", "test_m2"),
        ("body", "test_m2"),
        ("teardown_method", "test_m2"),
        ("teardown_class", "TestClassHooks"),
        ("teardown_module", "npy08_hooks"),
    ]

    # 2. Targeted single class method also runs module + class + method hooks.
    sys.modules["npy08_hooks"].LOG.clear()
    fn_m, inc_m = worker._without_pytest("npy08_hooks.py::TestClassHooks::test_m2", tmp_path)
    res_m = RewindSession(
        run_dir=tmp_path / "npy08_method",
        seed=1,
        include_paths=inc_m,
        project_root=tmp_path,
        track_target_reached=True,
    ).run(fn_m)
    assert res_m.status == "pass", res_m.failure
    assert sys.modules["npy08_hooks"].LOG == [
        ("setup_module", "npy08_hooks"),
        ("setup_class", "TestClassHooks"),
        ("setup_method", "test_m2"),
        ("body", "test_m2"),
        ("teardown_method", "test_m2"),
        ("teardown_class", "TestClassHooks"),
        ("teardown_module", "npy08_hooks"),
    ]

    # 3. setup_module failure skips teardown_module and keeps target_reached=False.
    sys.modules.pop("npy08_fail_mod_setup", None)
    fn_fm, inc_fm = worker._without_pytest("npy08_fail_mod_setup.py", tmp_path)
    res_fm = RewindSession(
        run_dir=tmp_path / "npy08_fail_mod",
        seed=1,
        include_paths=inc_fm,
        project_root=tmp_path,
        track_target_reached=True,
        suppress_exceptions=True,
    ).run(fn_fm)
    assert res_fm.status == "fail"
    assert res_fm.target_reached is False
    assert sys.modules["npy08_fail_mod_setup"].LOG == ["setup_module_fail"]

    # 4. setup_class failure skips class body & teardown_class, keeps target_reached=False,
    #    and STILL runs teardown_module.
    sys.modules.pop("npy08_fail_cls_setup", None)
    fn_fc, inc_fc = worker._without_pytest("npy08_fail_cls_setup.py::TestBrokenClass::test_m", tmp_path)
    res_fc = RewindSession(
        run_dir=tmp_path / "npy08_fail_cls",
        seed=1,
        include_paths=inc_fc,
        project_root=tmp_path,
        track_target_reached=True,
        suppress_exceptions=True,
    ).run(fn_fc)
    assert res_fc.status == "fail"
    assert res_fc.target_reached is False
    assert sys.modules["npy08_fail_cls_setup"].LOG == [
        "setup_module",
        "setup_class_fail",
        "teardown_module",
    ]


# ---------------------------------------------------------------------------
# N-PY-09: Async module-item unconsumed returns are never discarded by later items
# ---------------------------------------------------------------------------


def test_n_py_09_without_pytest_async_module_item_unconsumed_return_not_discarded(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, recwarn: pytest.WarningsRecorder
) -> None:
    (tmp_path / "npy09_async_mod.py").write_text(
        """
HITS = []

async def _inner_never_awaited():
    HITS.append("inner_ran")

async def test_leaky_first():
    HITS.append("leaky_outer")
    return _inner_never_awaited()

def test_passing_second():
    HITS.append("passing_second")
""",
        encoding="utf-8",
    )

    monkeypatch.syspath_prepend(str(tmp_path))
    sys.modules.pop("npy09_async_mod", None)
    fn, inc = worker._without_pytest("npy09_async_mod.py", tmp_path)
    res = RewindSession(
        run_dir=tmp_path / "npy09",
        seed=1,
        include_paths=inc,
        project_root=tmp_path,
        track_target_reached=True,
    ).run(fn)
    assert res.status == "harness_error", res
    assert res.exit_code == 1
    assert res.failure is not None and res.failure.kind == "harness_error"
    assert res.target_reached is False
    assert res.valid_completion is False
    assert sys.modules["npy09_async_mod"].HITS == ["leaky_outer"]
    assert [w for w in recwarn if "never awaited" in str(w.message)] == []
