"""Regression tests for Wave AE Carbon review findings AE-PY-01 through AE-PY-07."""

from __future__ import annotations

import asyncio
import concurrent.futures
import concurrent.futures._base
import datetime
import importlib
import json
import multiprocessing
import os
import random
import subprocess
import sys
import textwrap
import threading
import time
import types
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest

import rewindpy
from rewindpy import _orig, patch, pytest_plugin, runtime, scheduler, stacklet, worker


SRC_ROOT = str(Path(worker.__file__).resolve().parents[1])


@pytest.fixture(autouse=True)
def _restore_patch_state() -> Any:
    was_patched = patch.is_patched()
    yield
    if patch.is_patched() != was_patched:
        if was_patched:
            patch.install_patches()
        else:
            patch.uninstall_patches()


def _subprocess_env(extra: dict[str, str] | None = None) -> dict[str, str]:
    env = dict(os.environ)
    env["PYTHONPATH"] = SRC_ROOT
    env["PYTEST_DISABLE_PLUGIN_AUTOLOAD"] = "1"
    env.pop("PYTEST_ADDOPTS", None)
    if extra:
        env.update(extra)
    return env


def _write_file(root: Path, rel_path: str, content: str) -> Path:
    p = root / rel_path
    p.parent.mkdir(parents=True, exist_ok=True)
    p.write_text(textwrap.dedent(content).lstrip("\n"), encoding="utf-8")
    return p


def _session(run_dir: Path, **kwargs: Any) -> runtime.RewindSession:
    opts: dict[str, Any] = {
        "mode": "run",
        "strategy": "pct",
        "seed": 1,
        "include_paths": [Path(__file__).parent],
        "project_root": Path(__file__).parent,
        "unmanaged_block_ms": 0,
    }
    opts.update(kwargs)
    return runtime.RewindSession(run_dir=run_dir, **opts)


def _replay(
    run_dir: Path,
    parent_dir: Path,
    prog: Any,
    **kwargs: Any,
) -> Any:
    return _session(
        run_dir,
        mode="replay",
        parent_schedule_path=parent_dir / "schedule.bin",
        parent_events_path=parent_dir / "events.jsonl",
        **kwargs,
    ).run(prog)


def _child_proc_sleep(delay_s: float) -> str:
    _orig.orig_sleep(delay_s)
    return "proc-done"


def _child_proc_tag(delay_s: float, tag: str) -> str:
    _orig.orig_sleep(delay_s)
    return tag


# ---------------------------------------------------------------------------
# AE-PY-01: _AcquireFutures acquires managed before native, releases native before managed
# ---------------------------------------------------------------------------


def test_ae_py_01_acquire_futures_ordering_and_no_yield_under_native_lock(
    tmp_path: Path,
) -> None:
    def _make_prepatch() -> tuple[Any, Any]:
        patch.uninstall_patches()
        f_nat_done = concurrent.futures.Future()
        f_nat_pending = concurrent.futures.Future()
        f_nat_done.set_result("nat-done")
        assert isinstance(f_nat_done._condition, _orig.orig_Condition)
        assert isinstance(f_nat_pending._condition, _orig.orig_Condition)
        return f_nat_done, f_nat_pending

    # 1. Direct _AcquireFutures enter/exit order + exception rollback + lock-yield invariant.
    nat_done_0, nat_pend_0 = _make_prepatch()

    def _direct_prog() -> None:
        sched = scheduler.get_active_scheduler()
        assert sched is not None

        mgd_1 = concurrent.futures.Future()
        mgd_2 = concurrent.futures.Future()
        assert isinstance(mgd_1._condition, patch.RewindCondition)
        assert isinstance(mgd_2._condition, patch.RewindCondition)

        native_held_during_sched_lock_op: list[str] = []
        orig_lock_acquire = sched.lock_acquire
        orig_lock_release = sched.lock_release

        def _check_no_native_held(op: str) -> None:
            for nf in (nat_done_0, nat_pend_0):
                if nf._condition._is_owned():
                    native_held_during_sched_lock_op.append(op)

        def _spy_acquire(*args: Any, **kwargs: Any) -> bool:
            _check_no_native_held("lock_acquire")
            return orig_lock_acquire(*args, **kwargs)

        def _spy_release(*args: Any, **kwargs: Any) -> None:
            _check_no_native_held("lock_release")
            orig_lock_release(*args, **kwargs)

        sched.lock_acquire = _spy_acquire  # type: ignore[method-assign]
        sched.lock_release = _spy_release  # type: ignore[method-assign]
        try:
            # Verify sorted order puts managed conditions before native conditions.
            acq = concurrent.futures._base._AcquireFutures([nat_done_0, mgd_1, nat_pend_0, mgd_2])
            kinds = [patch._is_native_condition_future(f) for f in acq.futures]
            assert kinds == [False, False, True, True], kinds

            with acq:
                assert mgd_1._condition._is_owned()
                assert mgd_2._condition._is_owned()
                assert nat_done_0._condition._is_owned()
                assert nat_pend_0._condition._is_owned()

            assert not mgd_1._condition._is_owned()
            assert not mgd_2._condition._is_owned()
            assert not nat_done_0._condition._is_owned()
            assert not nat_pend_0._condition._is_owned()
            assert not native_held_during_sched_lock_op

            # Check wait() with early FIRST_EXCEPTION return on mixed futures:
            # f.exception() / _finish() must never acquire/yield RewindRLock while native is held.
            mgd_exc = concurrent.futures.Future()
            mgd_exc.set_exception(RuntimeError("boom"))
            d_exc, nd_exc = concurrent.futures.wait(
                [nat_pend_0, mgd_exc],
                return_when=concurrent.futures.FIRST_EXCEPTION,
            )
            assert set(d_exc) == {mgd_exc}
            assert set(nd_exc) == {nat_pend_0}
            assert not native_held_during_sched_lock_op

            # Partial failure during __enter__ rolls back native before managed.
            events_order: list[str] = []

            class _CondSpy:
                def __init__(self, inner: Any, tag: str, fail_on_enter: bool = False) -> None:
                    self._inner = inner
                    self._tag = tag
                    self._fail = fail_on_enter

                def acquire(self) -> None:
                    events_order.append(f"acq:{self._tag}")
                    if self._fail:
                        raise RuntimeError("boom-enter")
                    self._inner.acquire()

                def release(self) -> None:
                    events_order.append(f"rel:{self._tag}")
                    self._inner.release()

            f_m = SimpleNamespace(_condition=_CondSpy(patch.RewindCondition(), "m"))
            f_n1 = SimpleNamespace(
                _rewind_process_future=True,
                _condition=_CondSpy(_orig.orig_Condition(), "n1"),
            )
            f_n2 = SimpleNamespace(
                _rewind_process_future=True,
                _condition=_CondSpy(_orig.orig_Condition(), "n2", fail_on_enter=True),
            )
            # Bypass _prepare_cf_futures sort so self.futures deliberately interleaves.
            cm = object.__new__(concurrent.futures._base._AcquireFutures)
            cm.futures = [f_n1, f_m, f_n2]
            with pytest.raises(RuntimeError, match="boom-enter"):
                cm.__enter__()
            assert events_order == ["acq:m", "acq:n1", "acq:n2", "rel:n1", "rel:m"]
        finally:
            sched.lock_acquire = orig_lock_acquire  # type: ignore[method-assign]
            sched.lock_release = orig_lock_release  # type: ignore[method-assign]

    res_direct = _session(tmp_path / "ae1_direct", seed=1).run(_direct_prog)
    assert res_direct.status == "pass", res_direct.failure

    # 2. Contended peer thread acquiring native/managed conditions concurrently during wait & as_completed.
    def _make_contended_prog(nat_f: Any, out: dict[str, Any]) -> Any:
        def _prog() -> None:
            mgd_f = concurrent.futures.Future()
            mgd_f2 = concurrent.futures.Future()
            done_flag = [False]

            def _peer() -> None:
                # Hold mgd_f._condition briefly and yield inside it while T0 might enter wait(),
                # and repeatedly probe nat_f.done() (would OS-deadlock if T0 yielded under nat_f).
                with mgd_f._condition:
                    time.sleep(0.005)
                for _ in range(15):
                    _ = nat_f.done()
                    time.sleep(0.001)
                mgd_f.set_result("m1")
                time.sleep(0.005)
                nat_f.set_result("n1")
                time.sleep(0.005)
                mgd_f2.set_result("m2")
                done_flag[0] = True

            t = threading.Thread(target=_peer)
            t.start()

            d, nd = concurrent.futures.wait(
                [nat_f, mgd_f], return_when=concurrent.futures.ALL_COMPLETED
            )
            assert {f.result() for f in d} == {"n1", "m1"}
            assert not nd

            got_ac = [
                f.result()
                for f in concurrent.futures.as_completed([nat_f, mgd_f2], timeout=2.0)
            ]
            assert set(got_ac) == {"n1", "m2"}
            t.join()
            out["done"] = done_flag[0]

        return _prog

    for seed in (0, 1, 2, 3):
        out_rec: dict[str, Any] = {}
        patch.uninstall_patches()
        nat_rec = concurrent.futures.Future()
        rec_dir = tmp_path / f"ae1_rec_{seed}"
        res_rec = _session(rec_dir, seed=seed).run(_make_contended_prog(nat_rec, out_rec))
        assert res_rec.status == "pass", (seed, res_rec.failure)
        assert out_rec == {"done": True}

    out_rep: dict[str, Any] = {}
    patch.uninstall_patches()
    nat_rep = concurrent.futures.Future()
    res_rep = _replay(
        tmp_path / "ae1_rep",
        tmp_path / "ae1_rec_2",
        _make_contended_prog(nat_rep, out_rep),
        seed=2,
    )
    assert res_rep.status == "pass", res_rep.failure
    assert res_rep.event_hash == _session(tmp_path / "ae1_rec_2_chk", seed=2).run(
        _make_contended_prog(
            (patch.uninstall_patches(), concurrent.futures.Future())[1], {}
        )
    ).event_hash


# ---------------------------------------------------------------------------
# AE-PY-02: Completed process Futures excluded & _ProcessWaitEvent cooperative time advance
# ---------------------------------------------------------------------------


def test_ae_py_02_completed_process_future_and_sleeping_producer_advance(
    tmp_path: Path,
) -> None:
    # 1. Completed process future mixed with pending managed future must NOT use _ProcessWaitEvent,
    #    allowing virtual time sleep AND managed deadlock detection to work normally.
    def _done_proc_plus_sleeping_managed() -> None:
        done_proc = concurrent.futures.Future()
        done_proc._rewind_process_future = True  # type: ignore[attr-defined]
        done_proc.set_result("proc-already-done")

        pending_mgd = concurrent.futures.Future()

        # Verify _patched_create_and_install_waiters chooses RewindEvent (not _ProcessWaitEvent).
        with concurrent.futures._base._AcquireFutures([done_proc, pending_mgd]):
            waiter = concurrent.futures._base._create_and_install_waiters(
                [done_proc, pending_mgd], concurrent.futures.ALL_COMPLETED
            )
            try:
                assert isinstance(waiter.event, patch.RewindEvent)
                assert not isinstance(waiter.event, patch._ProcessWaitEvent)
                assert not getattr(waiter, "_rewind_native_waiter", False)
            finally:
                for f in (done_proc, pending_mgd):
                    with f._condition:
                        if waiter in f._waiters:
                            f._waiters.remove(waiter)

        def _producer() -> None:
            time.sleep(3.0)
            pending_mgd.set_result("mgd-done")

        t = threading.Thread(target=_producer)
        t.start()
        wall_t0 = _orig.orig_monotonic()
        done, not_done = concurrent.futures.wait(
            [done_proc, pending_mgd],
            return_when=concurrent.futures.ALL_COMPLETED,
        )
        wall_elapsed = _orig.orig_monotonic() - wall_t0
        assert {f.result() for f in done} == {"proc-already-done", "mgd-done"}
        assert not not_done
        assert wall_elapsed < 1.0, f"virtual sleep leaked into wall time: {wall_elapsed:.2f}s"
        t.join()

    res_done_proc = _session(tmp_path / "ae2_done_proc", seed=1).run(
        _done_proc_plus_sleeping_managed
    )
    assert res_done_proc.status == "pass", res_done_proc.failure

    # Deadlock on managed future mixed with already-done process future is detected cleanly.
    def _done_proc_plus_deadlock() -> None:
        done_proc = concurrent.futures.Future()
        done_proc._rewind_process_future = True  # type: ignore[attr-defined]
        done_proc.set_result("done")
        pending_mgd = concurrent.futures.Future()
        lk = threading.Lock()

        def _peer() -> None:
            with lk:
                pending_mgd.set_result("x")

        t = threading.Thread(target=_peer)
        with lk:
            t.start()
            concurrent.futures.wait([done_proc, pending_mgd])

    res_dl = _session(tmp_path / "ae2_dl", seed=0).run(_done_proc_plus_deadlock)
    assert res_dl.status == "deadlock", res_dl

    # 2. _ProcessWaitEvent.wait() with pending process future + sleeping managed producer
    #    must advance virtual time cooperatively so sleeping producers are never stranded.
    def _pending_proc_and_sleeping_producer() -> None:
        proc_fut = concurrent.futures.Future()
        proc_fut._condition = _orig.orig_Condition(_orig.orig_raw_RLock())
        proc_fut._rewind_process_future = True  # type: ignore[attr-defined]

        def _sleeping_producer() -> None:
            time.sleep(0.5)
            proc_fut.set_result("slept-then-finished")

        t = threading.Thread(target=_sleeping_producer)
        t.start()
        wall_t0 = _orig.orig_monotonic()
        done, not_done = concurrent.futures.wait(
            [proc_fut],
            timeout=2.0,
            return_when=concurrent.futures.ALL_COMPLETED,
        )
        wall_elapsed = _orig.orig_monotonic() - wall_t0
        assert [f.result() for f in done] == ["slept-then-finished"]
        assert not not_done
        assert wall_elapsed < 1.0
        t.join()

    res_proc_sleep = _session(tmp_path / "ae2_proc_sleep", seed=1).run(
        _pending_proc_and_sleeping_producer
    )
    assert res_proc_sleep.status == "pass", res_proc_sleep.failure

    # 3. End-to-end ProcessPoolExecutor + sleeping managed thread completing a peer Future in wait() and as_completed().
    if hasattr(os, "fork"):
        def _e2e_mixed_pool() -> None:
            mgd_f = concurrent.futures.Future()

            def _mgd_producer() -> None:
                time.sleep(0.2)
                mgd_f.set_result("mgd-ok")

            with concurrent.futures.ProcessPoolExecutor(
                1, mp_context=multiprocessing.get_context("fork")
            ) as pool:
                proc_f = pool.submit(_child_proc_sleep, 0.02)
                t = threading.Thread(target=_mgd_producer)
                t.start()
                done, not_done = concurrent.futures.wait(
                    [proc_f, mgd_f],
                    timeout=5.0,
                    return_when=concurrent.futures.ALL_COMPLETED,
                )
                assert {f.result() for f in done} == {"proc-done", "mgd-ok"}
                assert not not_done
                t.join()

                mgd_f2 = concurrent.futures.Future()

                def _mgd_producer2() -> None:
                    time.sleep(0.2)
                    mgd_f2.set_result("mgd-ac-ok")

                proc_f2 = pool.submit(_child_proc_sleep, 0.02)
                t2 = threading.Thread(target=_mgd_producer2)
                t2.start()
                got = [
                    f.result()
                    for f in concurrent.futures.as_completed([proc_f2, mgd_f2], timeout=5.0)
                ]
                assert set(got) == {"proc-done", "mgd-ac-ok"}
                t2.join()

        res_e2e = _session(tmp_path / "ae2_e2e", seed=1).run(_e2e_mixed_pool)
        assert res_e2e.status == "pass", res_e2e.failure


# ---------------------------------------------------------------------------
# AE-PY-03: Single real deadline & expiration propagation in _iter_cf_as_completed
# ---------------------------------------------------------------------------


def test_ae_py_03_as_completed_real_deadline_and_expiration_propagation(
    tmp_path: Path,
) -> None:
    # 1. Process future timeout in as_completed() raises TimeoutError promptly without
    #    recomputing against the un-advanced virtual clock (no 50,000-iteration hang).
    def _proc_timeout_prog() -> None:
        never_fut = concurrent.futures.Future()
        never_fut._condition = _orig.orig_Condition(_orig.orig_raw_RLock())
        never_fut._rewind_process_future = True  # type: ignore[attr-defined]

        t0 = _orig.orig_monotonic()
        with pytest.raises(TimeoutError, match="1 \\(of 1\\) futures unfinished"):
            list(concurrent.futures.as_completed([never_fut], timeout=0.05))
        elapsed = _orig.orig_monotonic() - t0
        assert elapsed < 0.5, f"as_completed looped past timeout: {elapsed:.2f}s"

    res_proc_to = _session(tmp_path / "ae3_proc_to", seed=1).run(_proc_timeout_prog)
    assert res_proc_to.status == "pass", res_proc_to.failure

    # 2. Multi-future external ThreadPoolExecutor (pre-patch) shares a SINGLE real deadline
    #    across iterations rather than getting a fresh full timeout per future.
    patch.uninstall_patches()
    ext_pool = concurrent.futures.ThreadPoolExecutor(max_workers=2)
    try:
        # 2a. Both expire -> fast TimeoutError (~0.05s)
        f_slow_only = ext_pool.submit(_child_proc_sleep, 0.35)

        def _ext_single_timeout() -> None:
            t0 = _orig.orig_monotonic()
            with pytest.raises(TimeoutError, match="1 \\(of 1\\) futures unfinished"):
                list(concurrent.futures.as_completed([f_slow_only], timeout=0.05))
            elapsed = _orig.orig_monotonic() - t0
            assert elapsed < 0.3, f"native external as_completed looped: {elapsed:.2f}s"

        res_ext1 = _session(tmp_path / "ae3_ext1", seed=1, include_paths=[]).run(
            _ext_single_timeout
        )
        assert res_ext1.status == "pass", res_ext1.failure
        f_slow_only.result(timeout=2.0)

        # 2b. First finishes at ~0.04s real time after start gate, second takes ~0.30s real time;
        #     with total timeout=0.15s, first yields and second MUST time out under shared deadline.
        patch.uninstall_patches()
        start_gate = _orig.orig_Event()

        def _wait_gate_then_tag(delay_s: float, tag: str) -> str:
            start_gate.wait(timeout=5.0)
            _orig.orig_sleep(delay_s)
            return tag

        ext_pool2 = concurrent.futures.ThreadPoolExecutor(max_workers=2)
        try:
            f_fast = ext_pool2.submit(_wait_gate_then_tag, 0.03, "fast")
            f_slow = ext_pool2.submit(_wait_gate_then_tag, 0.30, "slow")

            def _ext_shared_deadline() -> None:
                yielded: list[str] = []
                start_gate.set()
                t0 = _orig.orig_monotonic()
                with pytest.raises(TimeoutError, match="1 \\(of 2\\) futures unfinished"):
                    for fut in concurrent.futures.as_completed([f_fast, f_slow], timeout=0.15):
                        yielded.append(fut.result())
                elapsed = _orig.orig_monotonic() - t0
                assert yielded == ["fast"]
                assert elapsed < 0.28, f"shared deadline exceeded: {elapsed:.2f}s"

            res_ext2 = _session(tmp_path / "ae3_ext2", seed=1, include_paths=[]).run(
                _ext_shared_deadline
            )
            assert res_ext2.status == "pass", res_ext2.failure
            f_slow.result(timeout=2.0)
        finally:
            ext_pool2.shutdown(wait=True)
    finally:
        ext_pool.shutdown(wait=True)

    # 3. ProcessPoolExecutor multi-future shared real deadline across iterations.
    if hasattr(os, "fork"):
        def _proc_shared_deadline() -> None:
            with concurrent.futures.ProcessPoolExecutor(
                2, mp_context=multiprocessing.get_context("fork")
            ) as pool:
                pf1 = pool.submit(_child_proc_tag, 0.06, "p-fast")
                pf2 = pool.submit(_child_proc_tag, 0.40, "p-slow")
                yielded: list[str] = []
                t0 = _orig.orig_monotonic()
                with pytest.raises(TimeoutError, match="1 \\(of 2\\) futures unfinished"):
                    for fut in concurrent.futures.as_completed([pf1, pf2], timeout=0.12):
                        yielded.append(fut.result())
                elapsed = _orig.orig_monotonic() - t0
                assert yielded == ["p-fast"]
                assert elapsed < 0.35, f"process shared deadline exceeded: {elapsed:.2f}s"
                pf2.result(timeout=2.0)

        res_proc_shared = _session(tmp_path / "ae3_proc_shared", seed=1).run(
            _proc_shared_deadline
        )
        assert res_proc_shared.status == "pass", res_proc_shared.failure

    # 4. Managed thread completing native-condition Future in virtual time also enforces timeout.
    patch.uninstall_patches()
    nat_1 = concurrent.futures.Future()
    nat_2 = concurrent.futures.Future()

    def _managed_native_timeout() -> None:
        gate = threading.Event()

        def _worker() -> None:
            time.sleep(0.02)
            nat_1.set_result("n1")
            time.sleep(0.10)
            nat_2.set_result("n2")
            gate.set()

        t = threading.Thread(target=_worker)
        t.start()
        seen: list[str] = []
        with pytest.raises(TimeoutError, match="1 \\(of 2\\) futures unfinished"):
            for fut in concurrent.futures.as_completed([nat_1, nat_2], timeout=0.05):
                seen.append(fut.result())
        assert seen == ["n1"]
        assert gate.wait(2.0)
        t.join()

    res_mgd_nat = _session(tmp_path / "ae3_mgd_nat", seed=1).run(_managed_native_timeout)
    assert res_mgd_nat.status == "pass", res_mgd_nat.failure


# ---------------------------------------------------------------------------
# AE-PY-04: Normalize REWIND_PROJECT_ROOT in ordinary forked & checkpoint children
# ---------------------------------------------------------------------------


@pytest.mark.skipif(os.name != "posix" or not hasattr(os, "fork"), reason="requires POSIX os.fork")
def test_ae_py_04_fork_server_normalizes_rewind_project_root(
    tmp_path: Path,
) -> None:
    server_cwd = tmp_path / "server_cwd"
    ambient_root = tmp_path / "ambient_root"
    server_root = tmp_path / "server_root"
    explicit_root = tmp_path / "explicit_root"
    rel_sub_root = server_cwd / "rel_project"
    for d in (server_cwd, ambient_root, server_root, explicit_root, rel_sub_root):
        d.mkdir(parents=True, exist_ok=True)

    _write_file(
        server_root,
        "tests/test_env_root.py",
        f"""
        import os
        import threading

        def test_env_matches_server_root():
            assert os.environ.get("REWIND_PROJECT_ROOT") == {str(server_root.resolve())!r}

        def test_checkpoint_env_matches_server_root():
            assert os.environ.get("REWIND_PROJECT_ROOT") == {str(server_root.resolve())!r}
            lk = threading.Lock()
            for _ in range(4):
                with lk:
                    pass
            assert os.environ.get("REWIND_PROJECT_ROOT") == {str(server_root.resolve())!r}
        """,
    )
    _write_file(
        explicit_root,
        "tests/test_env_explicit.py",
        f"""
        import os
        import threading

        def test_env_matches_explicit():
            assert os.environ.get("REWIND_PROJECT_ROOT") == {str(explicit_root.resolve())!r}

        def test_checkpoint_env_matches_explicit():
            assert os.environ.get("REWIND_PROJECT_ROOT") == {str(explicit_root.resolve())!r}
            lk = threading.Lock()
            for _ in range(4):
                with lk:
                    pass
            assert os.environ.get("REWIND_PROJECT_ROOT") == {str(explicit_root.resolve())!r}
        """,
    )
    _write_file(
        rel_sub_root,
        "tests/test_env_rel.py",
        f"""
        import os

        def test_env_matches_rel():
            assert os.environ.get("REWIND_PROJECT_ROOT") == {str(rel_sub_root.resolve())!r}
        """,
    )

    for mode_idx, mode_flags in enumerate((["--no-fork"], [])):
        # 1. Server launched with --project-root server_root while ambient REWIND_PROJECT_ROOT=ambient_root.
        #    Test both ordinary run, explicit projectRoot, relative projectRoot, and mid-exec checkpoint!
        reqs = [
            {
                "type": "run",
                "config": {
                    "runId": f"ae4-srv-{mode_idx}",
                    "runDir": str(tmp_path / f"runs_{mode_idx}_srv"),
                    "mode": "run",
                    "strategy": "pct",
                    "seed": 1,
                    "target": "tests/test_env_root.py::test_env_matches_server_root",
                    "targetKind": "pytest",
                    "unmanagedBlockMs": 0,
                },
            },
            {
                "type": "run",
                "config": {
                    "runId": f"ae4-exp-{mode_idx}",
                    "runDir": str(tmp_path / f"runs_{mode_idx}_exp"),
                    "mode": "run",
                    "strategy": "pct",
                    "seed": 1,
                    "target": "tests/test_env_explicit.py::test_env_matches_explicit",
                    "targetKind": "pytest",
                    "projectRoot": str(explicit_root),
                    "unmanagedBlockMs": 0,
                },
            },
            {
                "type": "run",
                "config": {
                    "runId": f"ae4-rel-{mode_idx}",
                    "runDir": str(tmp_path / f"runs_{mode_idx}_rel"),
                    "mode": "run",
                    "strategy": "pct",
                    "seed": 1,
                    "target": "tests/test_env_rel.py::test_env_matches_rel",
                    "targetKind": "pytest",
                    "projectRoot": "rel_project",
                    "unmanagedBlockMs": 0,
                },
            },
            {
                "op": "fork_at_step",
                "checkpointStep": 2,
                "config": {
                    "runId": f"ae4-ckpt-exp-{mode_idx}",
                    "runDir": str(tmp_path / f"runs_{mode_idx}_ckpt_base"),
                    "mode": "run",
                    "strategy": "pct",
                    "seed": 1,
                    "target": "tests/test_env_explicit.py::test_checkpoint_env_matches_explicit",
                    "targetKind": "pytest",
                    "projectRoot": str(explicit_root),
                    "unmanagedBlockMs": 0,
                },
                "probes": [
                    {"seed": 1, "runDir": str(tmp_path / f"runs_{mode_idx}_ckpt_p1")},
                    {"seed": 2, "runDir": str(tmp_path / f"runs_{mode_idx}_ckpt_p2")},
                ],
            },
            {"op": "shutdown"},
        ]

        proc = subprocess.run(
            [
                sys.executable,
                "-m",
                "rewindpy.fork_server",
                *mode_flags,
                "--project-root",
                str(server_root),
            ],
            cwd=str(server_cwd),
            env=_subprocess_env(
                {
                    "REWIND_PROJECT_ROOT": str(ambient_root),
                    "REWIND_WALL_TIMEOUT_MS": "15000",
                }
            ),
            input="\n".join(json.dumps(r) for r in reqs) + "\n",
            capture_output=True,
            text=True,
            timeout=60,
        )
        assert proc.returncode == 0, proc.stdout + proc.stderr
        resps = [json.loads(ln) for ln in proc.stdout.splitlines() if ln.strip()]
        assert len(resps) == 5, resps
        assert resps[0]["status"] == "pass", resps[0]
        assert resps[1]["status"] == "pass", resps[1]
        assert resps[2]["status"] == "pass", resps[2]
        assert resps[3]["ok"] is True
        if not mode_flags and stacklet.os_thread_count() is not None:
            assert resps[3]["usedMidExecFork"] is True, resps[3]
        assert [p["status"] for p in resps[3]["probes"]] == ["pass", "pass"], resps[3]
        assert resps[4]["type"] == "shutdown"


# ---------------------------------------------------------------------------
# AE-PY-05: Restore stdlib aliases imported into newly loaded modules on uninstall
# ---------------------------------------------------------------------------


def test_ae_py_05_restore_newly_imported_stdlib_aliases_preserving_replacements(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.syspath_prepend(str(tmp_path))

    # Pre-existing module with both normal alias and orig_/real_ preserved aliases.
    _write_file(
        tmp_path,
        "ae5_preexisting.py",
        """
        from time import sleep, sleep as orig_sleep, sleep as _orig_sleep, sleep as real_sleep, sleep as _real_sleep
        from threading import Lock
        """,
    )
    import ae5_preexisting  # type: ignore[import-not-found]

    assert ae5_preexisting.sleep is _orig.orig_sleep
    assert ae5_preexisting.orig_sleep is _orig.orig_sleep

    # Module loaded DURING patching (both normal import and importlib.import_module)
    _write_file(
        tmp_path,
        "ae5_during.py",
        """
        from asyncio import sleep as async_sleep
        from concurrent.futures import as_completed, wait
        from datetime import date, datetime
        from io import open as io_open
        from random import randint
        from threading import Event, Lock
        from time import monotonic, sleep
        from time import sleep as orig_sleep, sleep as _orig_sleep, sleep as real_sleep, sleep as _real_sleep
        """,
    )
    _write_file(
        tmp_path,
        "ae5_replaced.py",
        """
        from threading import Lock
        from time import sleep
        """,
    )

    def _custom_sleep(_secs: float) -> None:
        return None

    class _CustomLock:
        pass

    # Preexisting attribute already holding a patched wrapper before install_patches() is preserved.
    pre_mod = types.ModuleType("ae5_pre_patched_holder")
    pre_mod.keep_lock = patch.RewindLock  # type: ignore[attr-defined]
    sys.modules["ae5_pre_patched_holder"] = pre_mod

    try:
        patch.install_patches()
        try:
            # Pre-existing module rebound, while orig_*/_orig_*/real_*/_real_* were skipped.
            assert ae5_preexisting.sleep is patch._rewind_sleep
            assert ae5_preexisting.Lock is patch.RewindLock
            assert ae5_preexisting.orig_sleep is _orig.orig_sleep
            assert ae5_preexisting._orig_sleep is _orig.orig_sleep
            assert ae5_preexisting.real_sleep is _orig.orig_sleep
            assert ae5_preexisting._real_sleep is _orig.orig_sleep

            import ae5_during  # type: ignore[import-not-found]
            ae5_replaced = importlib.import_module("ae5_replaced")

            assert ae5_during.sleep is patch._rewind_sleep
            assert ae5_during.monotonic is patch._rewind_monotonic
            assert ae5_during.Lock is patch.RewindLock
            assert ae5_during.Event is patch.RewindEvent
            assert ae5_during.wait is patch._patched_cf_wait
            assert ae5_during.as_completed is patch._patched_cf_as_completed
            assert ae5_during.async_sleep is patch._patched_asyncio_sleep
            assert ae5_during.datetime is datetime.datetime
            assert ae5_during.date is datetime.date
            assert ae5_during.io_open is patch._patched_io_open
            assert ae5_during.randint is random.randint

            # User replaces aliases on newly-loaded and pre-existing modules while patched.
            ae5_replaced.sleep = _custom_sleep  # type: ignore[attr-defined]
            ae5_replaced.Lock = _CustomLock  # type: ignore[attr-defined]
        finally:
            patch.uninstall_patches()

        # Newly-loaded module's stdlib aliases are restored!
        assert ae5_during.sleep is _orig.orig_sleep
        assert ae5_during.monotonic is _orig.orig_monotonic
        assert ae5_during.Lock is _orig.orig_stdlib_Lock
        assert ae5_during.Event is _orig.orig_stdlib_Event
        assert ae5_during.wait is _orig.orig_cf_wait
        assert ae5_during.as_completed is _orig.orig_cf_as_completed
        assert ae5_during.async_sleep is _orig.orig_asyncio_sleep
        assert ae5_during.datetime is _orig.orig_datetime
        assert ae5_during.date is _orig.orig_date
        assert ae5_during.io_open is _orig.orig_io_open
        assert ae5_during.randint is _orig.orig_random_funcs["randint"]
        # orig_/real_ in ae5_during stay skipped/untouched
        assert ae5_during.orig_sleep is patch._rewind_sleep
        assert ae5_during._orig_sleep is patch._rewind_sleep
        assert ae5_during.real_sleep is patch._rewind_sleep
        assert ae5_during._real_sleep is patch._rewind_sleep

        # User replacements are preserved!
        assert ae5_replaced.sleep is _custom_sleep
        assert ae5_replaced.Lock is _CustomLock

        # Preexisting patched holder & preexisting module restored properly.
        assert pre_mod.keep_lock is patch.RewindLock  # type: ignore[attr-defined]
        assert ae5_preexisting.sleep is _orig.orig_sleep
        assert ae5_preexisting.Lock is _orig.orig_stdlib_Lock
    finally:
        for mod_name in (
            "ae5_preexisting",
            "ae5_during",
            "ae5_replaced",
            "ae5_pre_patched_holder",
        ):
            sys.modules.pop(mod_name, None)

    # End-to-end pytest isolation: @pytest.mark.rewind test lazily imports helper with
    # `from time import sleep; from threading import Lock`; unmarked test afterwards sees originals.
    _write_file(
        tmp_path,
        "lazy_helper_mod.py",
        """
        from threading import Lock
        from time import monotonic, sleep
        """,
    )
    _write_file(
        tmp_path,
        "test_ae5_e2e.py",
        """
        import pytest

        @pytest.mark.rewind(seeds=2)
        def test_01_marked_imports_lazy_helper():
            import lazy_helper_mod
            t0 = lazy_helper_mod.monotonic()
            lazy_helper_mod.sleep(3.0)
            assert lazy_helper_mod.monotonic() - t0 >= 3.0
            assert type(lazy_helper_mod.Lock()).__name__ == "RewindLock"

        def test_02_unmarked_sees_restored_helper():
            import lazy_helper_mod
            assert type(lazy_helper_mod.Lock()).__name__ != "RewindLock"
            t0 = lazy_helper_mod.monotonic()
            lazy_helper_mod.sleep(0.001)
            assert lazy_helper_mod.monotonic() - t0 >= 0.0
        """,
    )
    wall_t0 = _orig.orig_monotonic()
    proc = subprocess.run(
        [
            sys.executable,
            "-m",
            "pytest",
            "test_ae5_e2e.py",
            "-p",
            "rewindpy.pytest_plugin",
            "-p",
            "no:cacheprovider",
            "-q",
        ],
        cwd=str(tmp_path),
        env=_subprocess_env(),
        capture_output=True,
        text=True,
        timeout=20,
    )
    assert proc.returncode == 0, proc.stdout + proc.stderr
    assert (_orig.orig_monotonic() - wall_t0) < 5.0


# ---------------------------------------------------------------------------
# AE-PY-06: Script target parent directory prepended to sys.path and restored in finally
# ---------------------------------------------------------------------------


def test_ae_py_06_worker_script_target_prepends_parent_and_restores_sys_path(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    _write_file(
        tmp_path,
        "sibling_mod.py",
        """
        SOURCE = "root_decoy"
        """,
    )
    _write_file(
        tmp_path,
        "scripts/sub/sibling_mod.py",
        """
        SOURCE = "script_sibling"
        """,
    )
    _write_file(
        tmp_path,
        "scripts/sub/app.py",
        """
        import sys
        from pathlib import Path
        import sibling_mod

        assert sibling_mod.SOURCE == "script_sibling", sibling_mod.SOURCE
        assert sys.path[0] == str(Path(__file__).resolve().parent)
        """,
    )
    _write_file(
        tmp_path,
        "scripts/sub/fail_app.py",
        """
        import sibling_mod
        assert sibling_mod.SOURCE == "script_sibling"
        raise RuntimeError("script-boom")
        """,
    )

    monkeypatch.setattr(worker, "mark_active_target_reached", lambda _t: None)
    monkeypatch.syspath_prepend(str(tmp_path))
    sys.modules.pop("sibling_mod", None)
    before_path = sys.path[:]
    try:
        cfg_ok = SimpleNamespace(target_kind="script", target="scripts/sub/app.py")
        fn_ok, inc_ok = worker._build_target_callable(cfg_ok, tmp_path)  # type: ignore[arg-type]
        assert (tmp_path / "scripts" / "sub").resolve() in inc_ok
        fn_ok()
        assert sys.path == before_path

        sys.modules.pop("sibling_mod", None)
        cfg_fail = SimpleNamespace(target_kind="script", target="scripts/sub/fail_app.py")
        fn_fail, _ = worker._build_target_callable(cfg_fail, tmp_path)  # type: ignore[arg-type]
        with pytest.raises(RuntimeError, match="script-boom"):
            fn_fail()
        assert sys.path == before_path
    finally:
        sys.modules.pop("sibling_mod", None)

    # Full execute_worker_config execution from project_root
    run_dir = tmp_path / "ae6_worker_run"
    w_cfg = worker.WorkerConfig(
        run_id="ae6",
        run_dir=run_dir,
        mode="run",
        strategy="pct",
        seed=1,
        depth=3,
        max_steps=10_000,
        timeout_virtual_ns=30_000_000_000,
        fork_from_step=None,
        parent_schedule_path=None,
        parent_events_path=None,
        target="scripts/sub/app.py",
        target_kind="script",
        preempt_on="shared-op",
        debug=False,
        unmanaged_block_ms=0,
        project_root=tmp_path,
    )
    res = worker.execute_worker_config(w_cfg, write_result=True)
    assert res.status == "pass", res


# ---------------------------------------------------------------------------
# AE-PY-07: Distinguish explicit seeds= on marker/decorator from bare @pytest.mark.rewind
# ---------------------------------------------------------------------------


def test_ae_py_07_rewind_seed_defaults_to_1_unless_explicit_seeds_given(
    tmp_path: Path,
) -> None:
    def _make_item(
        *,
        cli_options: dict[str, Any] | None = None,
        marker_kwargs: dict[str, Any] | None = None,
        has_marker: bool = False,
        obj: Any = None,
    ) -> Any:
        base_opts: dict[str, Any] = {
            "--rewind": False,
            "--rewind-seed": None,
            "--rewind-seeds": None,
            "--rewind-strategy": "pct",
            "--rewind-depth": 3,
            "--rewind-max-steps": 100_000,
            "--rewind-preempt-on": "shared-op",
            "--rewind-step-cost-ns": None,
            "--rewind-sleep-jitter-pct": None,
            "--rewind-fail-on-unmanaged": False,
            "--rewind-detect-external-io": False,
            "--rewind-fail-on-external-io": False,
            "--rewind-fault-inject": None,
            "--rewind-clock-chaos": False,
            "--rewind-clock-epoch-preset": None,
            "--rewind-listdir-shuffle": False,
            "--rewind-hermetic-fs": False,
            "--rewind-fail-on-unhermetic-fs": False,
            "--rewind-gc-chaos": False,
            "--rewind-test-order-seed": None,
            "--rewind-check-state-leak": False,
            "--rewind-detect-subprocess": False,
            "--rewind-detect-lock-cycles": False,
            "--rewind-detect-races": False,
            "--rewind-check-resource-leaks": False,
            "--rewind-cancel-chaos": False,
            "--rewind-seed-entropy": False,
            "--rewind-pct-horizon": None,
            "--rewind-conflict-site": None,
            "--rewind-spurious-wakeups": False,
            "--rewind-timeout-chaos": False,
            "--rewind-stale-reads": False,
            "--rewind-interrupt-chaos": False,
            "--rewind-collection-shuffle": False,
            "--rewind-check-static-mutation": False,
            "--rewind-detect-port-leaks": False,
            "--rewind-detect-check-then-act": False,
            "--rewind-detect-fragile-asserts": False,
            "--rewind-check-temp-collisions": False,
            "--rewind-no-manifest": False,
            "--rewind-sql-row-shuffle": False,
            "--rewind-detect-fs-case-mismatch": False,
            "--rewind-tz-chaos": False,
            "--rewind-locale-chaos": False,
            "--rewind-fs-chaos": False,
            "--rewind-dns-chaos": False,
            "--rewind-net-record": False,
            "--rewind-net-replay": False,
            "--rewind-detect-async-leaks": False,
        }
        if cli_options:
            base_opts.update(cli_options)
        marker_obj = (
            SimpleNamespace(kwargs=marker_kwargs or {})
            if (has_marker or marker_kwargs is not None)
            else None
        )
        return SimpleNamespace(
            config=SimpleNamespace(getoption=lambda name: base_opts.get(name, False)),
            get_closest_marker=lambda name: marker_obj if name == "rewind" else None,
            obj=obj if obj is not None else object(),
        )

    @rewindpy.check
    def _dec_bare() -> None:
        pass

    @rewindpy.check(strategy="random")
    def _dec_kw_no_seeds() -> None:
        pass

    @rewindpy.check(seeds=7)
    def _dec_explicit_7() -> None:
        pass

    @rewindpy.check(seeds=50)
    def _dec_explicit_50() -> None:
        pass

    assert _dec_bare._rewind_config["seeds"] == 50  # type: ignore[attr-defined]
    assert type(_dec_bare._rewind_config["seeds"]) is int  # type: ignore[attr-defined]
    assert _dec_explicit_50._rewind_config["seeds"] == 50  # type: ignore[attr-defined]

    # With --rewind-seed=42 and NO explicit seed count -> seeds=1
    for item in (
        _make_item(cli_options={"--rewind": True, "--rewind-seed": 42}),
        _make_item(cli_options={"--rewind-seed": 42}, has_marker=True),
        _make_item(
            cli_options={"--rewind-seed": 42},
            marker_kwargs={"strategy": "random"},
        ),
        _make_item(
            cli_options={"--rewind-seed": 42},
            marker_kwargs={"seeds": None},
        ),
        _make_item(cli_options={"--rewind-seed": 42}, obj=_dec_bare),
        _make_item(cli_options={"--rewind-seed": 42}, obj=_dec_kw_no_seeds),
        _make_item(
            cli_options={"--rewind-seed": 42},
            has_marker=True,
            obj=_dec_bare,
        ),
    ):
        opts = pytest_plugin._extract_rewind_options(item)
        assert opts is not None
        assert opts["seed"] == 42
        assert opts["seeds"] == 1, opts

    # Explicit seeds= on marker or decorator is preserved when --rewind-seed=42 is given.
    opts_m5 = pytest_plugin._extract_rewind_options(
        _make_item(cli_options={"--rewind-seed": 42}, marker_kwargs={"seeds": 5})
    )
    assert opts_m5 is not None and opts_m5["seed"] == 42 and opts_m5["seeds"] == 5

    opts_d7 = pytest_plugin._extract_rewind_options(
        _make_item(cli_options={"--rewind-seed": 42}, obj=_dec_explicit_7)
    )
    assert opts_d7 is not None and opts_d7["seed"] == 42 and opts_d7["seeds"] == 7

    opts_d50 = pytest_plugin._extract_rewind_options(
        _make_item(cli_options={"--rewind-seed": 42}, obj=_dec_explicit_50)
    )
    assert opts_d50 is not None and opts_d50["seed"] == 42 and opts_d50["seeds"] == 50

    # Bare marker on top of explicit decorator preserves decorator's explicit seeds=7.
    opts_bare_m_explicit_d = pytest_plugin._extract_rewind_options(
        _make_item(
            cli_options={"--rewind-seed": 42},
            has_marker=True,
            obj=_dec_explicit_7,
        )
    )
    assert opts_bare_m_explicit_d is not None and opts_bare_m_explicit_d["seeds"] == 7

    # Explicit --rewind-seeds always wins.
    opts_cli = pytest_plugin._extract_rewind_options(
        _make_item(
            cli_options={"--rewind-seed": 42, "--rewind-seeds": 3},
            marker_kwargs={"seeds": 5},
            obj=_dec_explicit_7,
        )
    )
    assert opts_cli is not None and opts_cli["seeds"] == 3

    # Without --rewind-seed, bare marker defaults to 20 and bare decorator defaults to 50.
    opts_no_seed_m = pytest_plugin._extract_rewind_options(_make_item(has_marker=True))
    assert opts_no_seed_m is not None and opts_no_seed_m["seeds"] == 20
    opts_no_seed_d = pytest_plugin._extract_rewind_options(_make_item(obj=_dec_bare))
    assert opts_no_seed_d is not None and opts_no_seed_d["seeds"] == 50

    # End-to-end pytest subprocess verifying actual seed counts executed.
    log_file = tmp_path / "seed_log.json"
    _write_file(
        tmp_path,
        "test_ae7_e2e.py",
        f"""
        import json
        from pathlib import Path
        import pytest
        import rewindpy
        from rewindpy.scheduler import get_active_scheduler

        LOG = Path({str(log_file)!r})

        def _rec(name: str) -> None:
            sched = get_active_scheduler()
            assert sched is not None
            data = json.loads(LOG.read_text(encoding="utf-8")) if LOG.exists() else {{}}
            data.setdefault(name, []).append(sched.seed)
            LOG.write_text(json.dumps(data), encoding="utf-8")

        @pytest.mark.rewind
        def test_bare_marker():
            _rec("bare_marker")

        @pytest.mark.rewind(seeds=3)
        def test_explicit_marker():
            _rec("explicit_marker")

        @rewindpy.check
        def test_bare_decorator():
            _rec("bare_decorator")

        @rewindpy.check(seeds=2)
        def test_explicit_decorator():
            _rec("explicit_decorator")
        """,
    )
    proc = subprocess.run(
        [
            sys.executable,
            "-m",
            "pytest",
            "test_ae7_e2e.py",
            "-p",
            "rewindpy.pytest_plugin",
            "-p",
            "no:cacheprovider",
            "--rewind-seed=42",
            "-q",
        ],
        cwd=str(tmp_path),
        env=_subprocess_env(),
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert proc.returncode == 0, proc.stdout + proc.stderr
    recorded = json.loads(log_file.read_text(encoding="utf-8"))
    assert recorded == {
        "bare_marker": [42],
        "explicit_marker": [42, 43, 44],
        "bare_decorator": [42],
        "explicit_decorator": [42, 43],
    }, recorded
