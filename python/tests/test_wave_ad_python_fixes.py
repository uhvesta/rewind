"""Regression tests for Wave AD Carbon review findings AD-PY-01 through AD-PY-09."""

from __future__ import annotations

import asyncio
import asyncio.tasks
import concurrent.futures
import concurrent.futures._base
import io
import json
import logging
import multiprocessing
import os
import subprocess
import sys
import textwrap
import threading
import time
import types
import unittest.mock
import warnings
from pathlib import Path
from typing import Any

import pytest

from rewindpy import _orig, fork_server, patch, protocol, runtime, scheduler, worker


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


def _read_events(run_dir: Path) -> list[dict[str, Any]]:
    lines = (run_dir / "events.jsonl").read_text(encoding="utf-8").splitlines()
    return [json.loads(line) for line in lines if line.strip()]


# ---------------------------------------------------------------------------
# AD-PY-01: Native-condition (pre-patch) Futures in bulk concurrent.futures.wait()
# ---------------------------------------------------------------------------


def test_ad_py_01_bulk_cf_wait_prepatch_futures_no_lock_inversion_and_replay(
    tmp_path: Path,
) -> None:
    def _make_prepatch_bundle() -> tuple[Any, ...]:
        patch.uninstall_patches()
        f1 = concurrent.futures.Future()
        f2 = concurrent.futures.Future()
        f3 = concurrent.futures.Future()
        f_exc = concurrent.futures.Future()
        f_can = concurrent.futures.Future()
        f_prebound = concurrent.futures.Future()
        for f in (f1, f2, f3, f_exc, f_can, f_prebound):
            assert isinstance(f._condition, _orig.orig_Condition)
            assert not isinstance(f._condition, patch.RewindCondition)
        return f1, f2, f3, f_exc, f_can, f_prebound, f_prebound.set_result

    def _make_prog(bundle: tuple[Any, ...], out: dict[str, Any]) -> Any:
        f1, f2, f3, f_exc, f_can, f_prebound, prebound_set_result = bundle

        def _prog() -> None:
            shared = [0]
            gate_second = threading.Event()
            # Also mix a post-patch RewindCondition Future with a pre-patch Future.
            post_fut = concurrent.futures.Future()
            assert isinstance(post_fut._condition, patch.RewindCondition)

            # Verify event_set is NEVER invoked while any native _condition lock is held.
            sched = scheduler.get_active_scheduler()
            assert sched is not None
            orig_event_set = sched.event_set
            lock_held_during_event_set: list[bool] = []

            def _guarded_event_set(event_obj: Any, loc: str = "") -> None:
                for nat_f in (f1, f2, f3, f_exc, f_can, f_prebound):
                    # Non-blocking probe on another condition or check _is_owned on native Condition.
                    is_owned = getattr(nat_f._condition, "_is_owned", None)
                    if callable(is_owned) and is_owned():
                        lock_held_during_event_set.append(True)
                orig_event_set(event_obj, loc=loc)

            sched.event_set = _guarded_event_set  # type: ignore[method-assign]
            try:

                def _setter() -> None:
                    time.sleep(0.01)
                    shared[0] = 123
                    f1.set_result("v1")
                    assert gate_second.wait(2.0)
                    shared[0] = 456
                    f2.set_result("v2")
                    post_fut.set_result("post")
                    f_exc.set_exception(RuntimeError("boom-wait"))
                    assert f_can.cancel() is True
                    assert f_can.set_running_or_notify_cancel() is False
                    prebound_set_result("prebound-ok")
                    f3.set_result("v3")

                def _observer() -> None:
                    # Repeatedly probe native _condition from a peer thread; would deadlock
                    # if _setter yielded the scheduler token while holding f._condition.
                    for _ in range(20):
                        _ = f1.done()
                        _ = f2.done()
                        time.sleep(0.001)

                t_set = threading.Thread(target=_setter)
                t_obs = threading.Thread(target=_observer)
                t_set.start()
                t_obs.start()

                # 1. FIRST_COMPLETED on pre-patch future
                d1, p1 = concurrent.futures.wait(
                    [f1, f2], return_when=concurrent.futures.FIRST_COMPLETED
                )
                assert list(d1) == [f1]
                assert list(p1) == [f2]
                assert shared[0] == 123
                gate_second.set()

                # 2. ALL_COMPLETED on mixed [f2 (pre-patch), post_fut (post-patch)]
                d2, p2 = concurrent.futures.wait(
                    [f2, post_fut], return_when=concurrent.futures.ALL_COMPLETED
                )
                assert set(d2) == {f2, post_fut}
                assert list(d2) == [post_fut, f2]
                assert list(p2) == []
                assert shared[0] == 456

                # 3. FIRST_EXCEPTION + cancelled/notified + prebound set_result
                d3, _p3 = concurrent.futures.wait(
                    [f_exc, f_can], return_when=concurrent.futures.FIRST_EXCEPTION
                )
                assert f_exc in d3

                d_can, p_can = concurrent.futures.wait([f_can])
                assert list(d_can) == [f_can] and not p_can and f_can.cancelled()

                d4, p4 = concurrent.futures.wait(
                    [f_prebound, f3], return_when=concurrent.futures.ALL_COMPLETED
                )
                assert [x.result() for x in d4] == ["prebound-ok", "v3"]
                assert not p4

                t_set.join()
                t_obs.join()
                assert not lock_held_during_event_set
                out["done"] = True
            finally:
                sched.event_set = orig_event_set  # type: ignore[method-assign]

        return _prog

    out_rec: dict[str, Any] = {}
    rec_dir = tmp_path / "ad1_rec"
    rec = _session(rec_dir, seed=2, detect_races=True).run(
        _make_prog(_make_prepatch_bundle(), out_rec)
    )
    assert rec.status == "pass", rec.failure
    assert out_rec == {"done": True}

    out_rep: dict[str, Any] = {}
    rep = _replay(
        tmp_path / "ad1_rep",
        rec_dir,
        _make_prog(_make_prepatch_bundle(), out_rep),
        seed=2,
        detect_races=True,
    )
    assert rep.status == "pass", rep.failure
    assert rep.event_hash == rec.event_hash
    assert out_rep == out_rec


def test_ad_py_01_bulk_wait_as_completed_timeout_deadlock_and_external_thread(
    tmp_path: Path,
) -> None:
    # 1. as_completed on pending pre-patch futures + virtual-time timeout on wait()
    patch.uninstall_patches()
    ac_f1 = concurrent.futures.Future()
    ac_f2 = concurrent.futures.Future()
    to_f = concurrent.futures.Future()

    def _prog_ac_and_timeout() -> None:
        gate = threading.Event()

        def _worker() -> None:
            time.sleep(0.01)
            ac_f1.set_result("a1")
            time.sleep(0.01)
            ac_f2.set_result("a2")
            time.sleep(0.5)
            gate.set()

        th = threading.Thread(target=_worker)
        th.start()
        got = [f.result() for f in concurrent.futures.as_completed([ac_f1, ac_f2], timeout=2.0)]
        assert got == ["a1", "a2"]

        done, not_done = concurrent.futures.wait([to_f], timeout=0.05)
        assert list(done) == []
        assert list(not_done) == [to_f]
        assert gate.wait(2.0)
        th.join()

    res_ac = _session(tmp_path / "ad1_ac_to", seed=1).run(_prog_ac_and_timeout)
    assert res_ac.status == "pass", res_ac.failure

    # 2. Genuine managed deadlock in bulk concurrent.futures.wait([pre_fut]) is detected.
    patch.uninstall_patches()
    dl_f = concurrent.futures.Future()

    def _prog_deadlock() -> None:
        lk = threading.Lock()

        def _peer() -> None:
            with lk:
                dl_f.set_result(1)

        th = threading.Thread(target=_peer)
        with lk:
            th.start()
            concurrent.futures.wait([dl_f])

    res_dl = _session(tmp_path / "ad1_dl", seed=0).run(_prog_deadlock)
    assert res_dl.status == "deadlock", res_dl

    # 3. Unmanaged / pre-session ThreadPoolExecutor completing pre-patch futures in wait().
    patch.uninstall_patches()
    pool = concurrent.futures.ThreadPoolExecutor(max_workers=2)
    try:
        pf1 = pool.submit(lambda: (time.sleep(0.01), "p1")[1])
        pf2 = pool.submit(lambda: (time.sleep(0.02), "p2")[1])

        def _prog_pool() -> None:
            done, not_done = concurrent.futures.wait([pf1, pf2], timeout=2.0)
            assert [f.result() for f in done] == ["p1", "p2"]
            assert not not_done

        res_pool = _session(tmp_path / "ad1_pool", seed=1, include_paths=[]).run(_prog_pool)
        assert res_pool.status == "pass", res_pool.failure
    finally:
        pool.shutdown(wait=True)


# ---------------------------------------------------------------------------
# AD-PY-02: Detect ambiguous unregistered asyncio futures BEFORE assigning seqs
# ---------------------------------------------------------------------------


def test_ad_py_02_unordered_unregistered_asyncio_futures_rejected_before_seq_alloc(
    tmp_path: Path,
) -> None:
    def _make_prepatch_futures() -> tuple[Any, Any]:
        patch.uninstall_patches()
        loop = asyncio.new_event_loop()
        f1 = loop.create_future()
        f2 = loop.create_future()
        f1.set_result("f1")
        f2.set_result("f2")
        return loop, f1, f2

    # 1. Direct sort_asyncio_tasks on set of unregistered futures aborts BEFORE allocating IDs.
    loop0, uf1, uf2 = _make_prepatch_futures()
    try:
        def _direct_sort_prog() -> None:
            sched = scheduler.get_active_scheduler()
            assert sched is not None
            before_fnums = dict(sched._asyncio_future_nums)
            before_wseqs = dict(sched._asyncio_waitable_seqs)
            before_next_f = sched._next_asyncio_future_num
            before_next_w = sched._next_asyncio_waitable_seq
            try:
                sched.sort_asyncio_tasks(_orig.orig_builtins_set((uf1, uf2)))
            finally:
                assert sched._asyncio_future_nums == before_fnums
                assert sched._asyncio_waitable_seqs == before_wseqs
                assert sched._next_asyncio_future_num == before_next_f
                assert sched._next_asyncio_waitable_seq == before_next_w

        res_direct = _session(tmp_path / "ad2_direct", seed=0).run(_direct_sort_prog)
        assert res_direct.replayable is False
        assert res_direct.status == "unmanaged_error"
    finally:
        loop0.close()

    # 2. asyncio.wait({uf1, uf2}) and asyncio.as_completed({uf1, uf2}) reject without allocating.
    for mode in ("wait_set", "wait_fset", "wait_iter", "ac_set", "ac_with_coro"):
        lp, af1, af2 = _make_prepatch_futures()
        try:
            def _make_prog(cur_mode: str, cur_loop: Any, a: Any, b: Any) -> Any:
                def _prog() -> None:
                    sched = scheduler.get_active_scheduler()
                    assert sched is not None

                    async def _extra_coro() -> int:
                        return 1

                    async def _run_on_loop() -> None:
                        if cur_mode == "wait_set":
                            await asyncio.wait(_orig.orig_builtins_set((a, b)))
                        elif cur_mode == "wait_fset":
                            await asyncio.wait(_orig.orig_builtins_frozenset((a, b)))
                        elif cur_mode == "wait_iter":
                            await asyncio.wait(
                                _orig.orig_builtins_iter(_orig.orig_builtins_set((a, b)))
                            )
                        elif cur_mode == "ac_set":
                            for item in asyncio.as_completed(_orig.orig_builtins_set((a, b))):
                                await item
                        elif cur_mode == "ac_with_coro":
                            for item in asyncio.as_completed(
                                _orig.orig_builtins_set((a, b, _extra_coro()))
                            ):
                                await item
                        else:
                            raise AssertionError(cur_mode)

                    before_fnums = dict(sched._asyncio_future_nums)
                    before_wseqs = dict(sched._asyncio_waitable_seqs)
                    try:
                        cur_loop.run_until_complete(_run_on_loop())
                    finally:
                        assert id(a) not in sched._asyncio_future_nums
                        assert id(b) not in sched._asyncio_future_nums
                        assert id(a) not in sched._asyncio_waitable_seqs
                        assert id(b) not in sched._asyncio_waitable_seqs
                        assert sched._asyncio_future_nums == before_fnums
                        assert sched._asyncio_waitable_seqs == before_wseqs

                return _prog

            with warnings.catch_warnings(record=True) as caught:
                warnings.simplefilter("always", RuntimeWarning)
                run_dir = tmp_path / f"ad2_{mode}"
                res = _session(run_dir, seed=0).run(_make_prog(mode, lp, af1, af2))
                assert res.replayable is False, (mode, res)
                assert res.status == "unmanaged_error", (mode, res)
                assert any(ev.get("kind") == "UNMANAGED" for ev in _read_events(run_dir))
            unawaited = [w for w in caught if "was never awaited" in str(w.message)]
            assert not unawaited, [str(w.message) for w in unawaited]
        finally:
            lp.close()

    # 3. Ordered list [uf1, uf2] AND single unregistered future mixed with registered future succeed.
    lp_ok, ok1, ok2 = _make_prepatch_futures()
    try:
        def _ok_prog() -> None:
            async def _main() -> None:
                reg = lp_ok.create_future()
                reg.set_result("reg")
                done_ord, _ = await asyncio.wait([ok2, ok1])
                assert [f.result() for f in done_ord] == ["f2", "f1"]

                ok3 = _orig.orig_asyncio_Future(loop=lp_ok)
                ok3.set_result("ok3")
                done_mix, _ = await asyncio.wait(_orig.orig_builtins_set((ok3, reg)))
                assert [f.result() for f in done_mix] == ["reg", "ok3"]

            lp_ok.run_until_complete(_main())

        res_ok = _session(tmp_path / "ad2_ok", seed=0).run(_ok_prog)
        assert res_ok.status == "pass", res_ok.failure
        assert res_ok.replayable is True
    finally:
        lp_ok.close()

    # 4. Unregistered tying asyncio.Tasks with identical (name, coro_name) in unordered set rejected
    #    before assigning sequence numbers.
    patch.uninstall_patches()
    lp_task = asyncio.new_event_loop()

    async def _pre_coro() -> int:
        return 1

    ut1 = lp_task.create_task(_pre_coro(), name="dup-task")
    ut2 = lp_task.create_task(_pre_coro(), name="dup-task")
    lp_task.run_until_complete(asyncio.gather(ut1, ut2))
    try:
        def _utask_prog() -> None:
            sched = scheduler.get_active_scheduler()
            assert sched is not None
            before_tnums = dict(sched._asyncio_task_nums)
            before_wseqs = dict(sched._asyncio_waitable_seqs)
            try:
                lp_task.run_until_complete(asyncio.wait(_orig.orig_builtins_set((ut1, ut2))))
            finally:
                assert id(ut1) not in sched._asyncio_task_nums
                assert id(ut2) not in sched._asyncio_task_nums
                assert sched._asyncio_task_nums == before_tnums
                assert sched._asyncio_waitable_seqs == before_wseqs

        res_ut = _session(tmp_path / "ad2_utask", seed=0).run(_utask_prog)
        assert res_ut.replayable is False
        assert res_ut.status == "unmanaged_error"
    finally:
        lp_task.close()


# ---------------------------------------------------------------------------
# AD-PY-03: Side-effect-free _deterministic_awaitable_value_key()
# ---------------------------------------------------------------------------


def test_ad_py_03_awaitable_value_key_side_effect_free_and_rejects_nested_unreg(
    tmp_path: Path,
) -> None:
    patch.uninstall_patches()
    pre_loop = asyncio.new_event_loop()
    unreg_f1 = pre_loop.create_future()
    unreg_f2 = pre_loop.create_future()
    unreg_f1.set_result("u1")
    unreg_f2.set_result("u2")

    async def _pre_task_coro() -> int:
        return 7

    unreg_t1 = pre_loop.create_task(_pre_task_coro(), name="same-name")
    unreg_t2 = pre_loop.create_task(_pre_task_coro(), name="same-name")
    pre_loop.run_until_complete(asyncio.gather(unreg_t1, unreg_t2))
    try:
        # 1. _deterministic_awaitable_value_key never mutates scheduler label/seq maps.
        def _check_side_effect_free() -> None:
            async def _main() -> None:
                sched = scheduler.get_active_scheduler()
                assert sched is not None
                loop = asyncio.get_running_loop()

                reg_futs = [loop.create_future() for _ in range(12)]
                for idx, rf in enumerate(reg_futs):
                    rf.set_result(idx)

                async def _noop() -> int:
                    await asyncio.sleep(0)
                    return 1

                reg_t1 = asyncio.create_task(_noop())
                reg_t2 = asyncio.create_task(_noop())

                snap_sync = dict(sched._asyncio_sync_res_ids)
                snap_tids = dict(sched._asyncio_task_ids)
                snap_fnums = dict(sched._asyncio_future_nums)
                snap_tnums = dict(sched._asyncio_task_nums)
                snap_wseqs = dict(sched._asyncio_waitable_seqs)

                # Compute keys in reverse order and compare against forward order.
                rev_keys = [
                    patch._deterministic_awaitable_value_key(rf, sched, {})
                    for rf in reversed(reg_futs)
                ]
                fwd_keys = [
                    patch._deterministic_awaitable_value_key(rf, sched, {})
                    for rf in reg_futs
                ]
                assert list(reversed(rev_keys)) == fwd_keys
                # Numeric creation seq order holds even past 10!
                assert all(fwd_keys[i] < fwd_keys[i + 1] for i in range(len(fwd_keys) - 1))

                assert patch._deterministic_awaitable_value_key(
                    reg_t1, sched, {}
                ) < patch._deterministic_awaitable_value_key(reg_t2, sched, {})

                ku1 = patch._deterministic_awaitable_value_key(unreg_f1, sched, {})
                ku2 = patch._deterministic_awaitable_value_key(unreg_f2, sched, {})
                # Two unresolved unregistered futures must tie rather than getting hash-order labels.
                assert ku1 == ku2

                kt1 = patch._deterministic_awaitable_value_key(unreg_t1, sched, {})
                kt2 = patch._deterministic_awaitable_value_key(unreg_t2, sched, {})
                assert kt1 == kt2

                # Zero side effects on scheduler identity maps!
                assert sched._asyncio_sync_res_ids == snap_sync
                assert sched._asyncio_task_ids == snap_tids
                assert sched._asyncio_future_nums == snap_fnums
                assert sched._asyncio_task_nums == snap_tnums
                assert sched._asyncio_waitable_seqs == snap_wseqs

                await reg_t1
                await reg_t2

            asyncio.run(_main())

        res_sef = _session(tmp_path / "ad3_sef", seed=0).run(_check_side_effect_free)
        assert res_sef.status == "pass", res_sef.failure

        # 2. Nested registered futures in unordered set sort by creation sequence, not hash order.
        def _make_nested_reg_prog(out: dict[str, Any]) -> Any:
            def _prog() -> None:
                async def _await_fut(f: Any) -> int:
                    return await f

                async def _main() -> None:
                    loop = asyncio.get_running_loop()
                    futs = [loop.create_future() for _ in range(12)]
                    for idx, f in enumerate(futs):
                        f.set_result(idx)
                    # Build coroutines in reverse order inside a raw set.
                    raw_set = _orig.orig_builtins_set(
                        _await_fut(f) for f in reversed(futs)
                    )
                    out["vals"] = [await c for c in asyncio.as_completed(raw_set)]

                asyncio.run(_main())

            return _prog

        out_r: dict[str, Any] = {}
        out_p: dict[str, Any] = {}
        rec_dir = tmp_path / "ad3_reg_rec"
        rec = _session(rec_dir, seed=4).run(_make_nested_reg_prog(out_r))
        assert rec.status == "pass", rec.failure
        assert out_r["vals"] == list(range(12))

        rep = _replay(tmp_path / "ad3_reg_rep", rec_dir, _make_nested_reg_prog(out_p), seed=4)
        assert rep.status == "pass", rep.failure
        assert rep.event_hash == rec.event_hash
        assert out_p == out_r

        # 3. Nested unregistered futures in unordered set tie and are rejected as non-replayable.
        def _nested_unreg_prog() -> None:
            async def _use_fut(f: Any) -> Any:
                return f.result()

            async def _main() -> None:
                raw_set = _orig.orig_builtins_set((_use_fut(unreg_f1), _use_fut(unreg_f2)))
                async for item in asyncio.as_completed(raw_set):
                    await item

            asyncio.run(_main())

        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always", RuntimeWarning)
            res_unreg = _session(tmp_path / "ad3_nested_unreg", seed=0).run(_nested_unreg_prog)
            assert res_unreg.replayable is False
            assert res_unreg.status == "unmanaged_error"
        assert not [w for w in caught if "was never awaited" in str(w.message)]
    finally:
        pre_loop.close()


# ---------------------------------------------------------------------------
# AD-PY-04: _wait_process_future_cooperatively checks deadline before selector_yield
# ---------------------------------------------------------------------------


def _child_proc_sleep(secs: float) -> float:
    time.sleep(secs)
    return secs


def test_ad_py_04_process_future_wait_honors_deadline_with_sleeping_threads(
    tmp_path: Path,
) -> None:
    # 1. Unit test directly exercising _wait_process_future_cooperatively while a peer sleeps 5s.
    def _unit_prog() -> None:
        gate = threading.Event()
        sched = scheduler.get_active_scheduler()
        assert sched is not None

        def _sleeper() -> None:
            time.sleep(5.0)
            gate.set()

        class _FakeProcFuture:
            _rewind_process_future = True

            def __init__(self) -> None:
                self._condition = _orig.orig_Condition(_orig.orig_raw_RLock())
                self._done_callbacks: list[Any] = []

            def add_done_callback(self, cb: Any) -> None:
                with self._condition:
                    self._done_callbacks.append(cb)

            def done(self) -> bool:
                return False

        th = threading.Thread(target=_sleeper)
        th.start()
        # Let sleeper enter virtual sleep.
        time.sleep(0.001)
        assert not sched.has_other_runnable_threads() and sched.has_sleeping_threads()
        t0 = _orig.orig_monotonic()
        completed = patch._wait_process_future_cooperatively(
            _FakeProcFuture(), sched, timeout=0.05, loc="test_ad_py_04"
        )
        elapsed = _orig.orig_monotonic() - t0
        assert completed is False
        assert elapsed < 1.0, f"deadline ignored during sleeping-thread branch: {elapsed:.2f}s"
        assert gate.wait(10.0)
        th.join()

    res_unit = _session(tmp_path / "ad4_unit", seed=1).run(_unit_prog)
    assert res_unit.status == "pass", res_unit.failure

    # 2. End-to-end ProcessPoolExecutor future timeout while a managed peer thread sleeps.
    if hasattr(os, "fork"):
        def _e2e_prog() -> None:
            gate = threading.Event()

            def _sleeper() -> None:
                time.sleep(2.0)
                gate.set()

            with concurrent.futures.ProcessPoolExecutor(
                1, mp_context=multiprocessing.get_context("fork")
            ) as pool:
                fut = pool.submit(_child_proc_sleep, 0.4)
                th = threading.Thread(target=_sleeper)
                th.start()
                time.sleep(0.001)
                t0 = _orig.orig_monotonic()
                with pytest.raises(TimeoutError):
                    fut.result(timeout=0.05)
                elapsed = _orig.orig_monotonic() - t0
                assert elapsed < 1.0
                assert gate.wait(5.0)
                th.join()
                fut.result(timeout=5.0)

        res_e2e = _session(tmp_path / "ad4_e2e", seed=1).run(_e2e_prog)
        assert res_e2e.status == "pass", res_e2e.failure


# ---------------------------------------------------------------------------
# AD-PY-05: Mock callbacks must never be misclassified as internal cf waiters
# ---------------------------------------------------------------------------


def test_ad_py_05_mock_callbacks_not_misclassified_as_internal_waiters(
    tmp_path: Path,
) -> None:
    def _prog() -> None:
        mock_cb = unittest.mock.Mock(name="user_mock_cb")
        magic_cb = unittest.mock.MagicMock(name="user_magic_cb")
        failing_mock_cb = unittest.mock.Mock(
            name="failing_mock_cb", side_effect=RuntimeError("mock-boom")
        )

        # Identity helper must reject Mock objects without mutating attributes.
        assert not scheduler.is_internal_cf_waiter(mock_cb)
        assert not scheduler.is_internal_cf_waiter(magic_cb)

        fut = concurrent.futures.Future()
        fut.add_done_callback(mock_cb)
        fut.add_done_callback(failing_mock_cb)
        fut.add_done_callback(magic_cb)

        logged: list[str] = []
        logger = concurrent.futures._base.LOGGER
        orig_exception = logger.exception
        logger.exception = lambda msg, *a, **kw: logged.append(str(msg))  # type: ignore[method-assign]
        try:
            fut.set_result("done")
        finally:
            logger.exception = orig_exception  # type: ignore[method-assign]

        mock_cb.assert_called_once_with(fut)
        failing_mock_cb.assert_called_once_with(fut)
        magic_cb.assert_called_once_with(fut)
        # Exception from failing_mock_cb was logged via LOGGER.exception, NOT silently swallowed!
        assert len(logged) == 1

    run_dir = tmp_path / "ad5_mock"
    res = _session(run_dir, seed=3).run(_prog)
    assert res.status == "pass", res.failure
    evs = _read_events(run_dir)
    # All 3 Mock callbacks counted in user callbacks (count=3, not excluded as internal)!
    assert any(ev.get("op") == "futures.callbacks" and ev.get("detail") == "count=3" for ev in evs), evs


# ---------------------------------------------------------------------------
# AD-PY-06: eager_task_factory & create_eager_task_factory accept eager_start & kwargs
# ---------------------------------------------------------------------------


@pytest.mark.skipif(
    not hasattr(asyncio, "eager_task_factory"),
    reason="asyncio.eager_task_factory requires Python 3.12+",
)
def test_ad_py_06_eager_factories_forward_eager_start_and_custom_kwargs(
    tmp_path: Path,
) -> None:
    class _CustomKwTask(_orig.orig_asyncio_Task):  # type: ignore[misc]
        def __init__(
            self,
            coro: Any,
            *,
            loop: Any = None,
            name: Any = None,
            context: Any = None,
            eager_start: bool = False,
            custom_tag: str = "default",
        ) -> None:
            self.custom_tag = custom_tag
            self.seen_eager_start = eager_start
            super().__init__(
                coro, loop=loop, name=name, context=context, eager_start=eager_start
            )

    def _make_prog(out: dict[str, Any]) -> Any:
        def _prog() -> None:
            async def _main() -> None:
                loop = asyncio.get_running_loop()
                order: list[str] = []

                async def _step(tag: str) -> str:
                    order.append(f"start:{tag}")
                    await asyncio.sleep(0)
                    order.append(f"end:{tag}")
                    return tag

                # 1. Built-in patched eager_task_factory with eager_start=False vs True
                loop.set_task_factory(asyncio.eager_task_factory)
                t_lazy = loop.create_task(_step("lazy"), eager_start=False)
                # eager_start=False must NOT run the coroutine body before yielding!
                assert order == []
                t_eager = loop.create_task(_step("eager"))
                assert order == ["start:eager"]
                res_lazy = await t_lazy
                res_eager = await t_eager
                assert (res_lazy, res_eager) == ("lazy", "eager")

                # Direct factory invocation with eager_start=False also respected
                t_direct = asyncio.eager_task_factory(
                    loop, _step("direct_lazy"), eager_start=False
                )
                assert "start:direct_lazy" not in order
                assert await t_direct == "direct_lazy"

                # 2. Custom task factory via create_eager_task_factory forwarding kwargs + eager_start
                custom_factory = asyncio.create_eager_task_factory(_CustomKwTask)
                loop.set_task_factory(custom_factory)
                t_custom_lazy = loop.create_task(
                    _step("custom_lazy"), eager_start=False, custom_tag="alpha"
                )
                assert "start:custom_lazy" not in order
                assert t_custom_lazy.seen_eager_start is False
                assert t_custom_lazy.custom_tag == "alpha"

                t_custom_eager = loop.create_task(
                    _step("custom_eager"), custom_tag="beta"
                )
                assert "start:custom_eager" in order
                assert t_custom_eager.seen_eager_start is True
                assert t_custom_eager.custom_tag == "beta"

                assert await t_custom_lazy == "custom_lazy"
                assert await t_custom_eager == "custom_eager"
                out["order"] = order

            asyncio.run(_main())

        return _prog

    out_rec: dict[str, Any] = {}
    rec_dir = tmp_path / "ad6_rec"
    rec = _session(rec_dir, seed=1).run(_make_prog(out_rec))
    assert rec.status == "pass", rec.failure

    out_rep: dict[str, Any] = {}
    rep = _replay(tmp_path / "ad6_rep", rec_dir, _make_prog(out_rep), seed=1)
    assert rep.status == "pass", rep.failure
    assert rep.event_hash == rec.event_hash
    assert out_rep == out_rec

    # Also test saved factory references invoked after uninstall (bypass path) with eager_start=False.
    patch.install_patches()
    saved_eager = asyncio.eager_task_factory
    saved_custom = asyncio.create_eager_task_factory(_CustomKwTask)
    patch.uninstall_patches()
    loop_u = asyncio.new_event_loop()
    try:
        started: list[str] = []

        async def _probe(tag: str) -> str:
            started.append(tag)
            return tag

        async def _run_u() -> None:
            tu1 = saved_eager(loop_u, _probe("u1"), eager_start=False)
            tu2 = saved_custom(loop_u, _probe("u2"), eager_start=False, custom_tag="unpatched")
            assert started == []
            assert tu2.custom_tag == "unpatched"
            assert await tu1 == "u1"
            assert await tu2 == "u2"

        loop_u.run_until_complete(_run_u())
    finally:
        loop_u.close()


# ---------------------------------------------------------------------------
# AD-PY-07: Forward explicit name to task factories on Python >= 3.14, keep < 3.14 compat
# ---------------------------------------------------------------------------


@pytest.mark.skipif(
    not hasattr(asyncio, "eager_task_factory"),
    reason="asyncio.eager_task_factory requires Python 3.12+",
)
def test_ad_py_07_forward_explicit_name_on_314_and_preserve_legacy_compat(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    class _CustomNamedTask(_orig.orig_asyncio_Task):  # type: ignore[misc]
        pass

    # 1. On Python >= 3.14, explicit name is forwarded before construction so eager
    #    coroutines observe it during eager execution (before the first await).
    def _prog_314() -> None:
        async def _main() -> None:
            loop = asyncio.get_running_loop()
            observed: list[tuple[str, str]] = []

            async def _eager_probe(label: str) -> None:
                t = asyncio.current_task()
                assert t is not None
                observed.append((label, t.get_name()))
                await asyncio.sleep(0)

            loop.set_task_factory(asyncio.eager_task_factory)
            t1 = loop.create_task(_eager_probe("builtin"), name="eager-explicit-1")
            assert observed[0] == ("builtin", "eager-explicit-1")
            await t1

            loop.set_task_factory(asyncio.create_eager_task_factory(_CustomNamedTask))
            t2 = loop.create_task(_eager_probe("custom"), name="eager-explicit-2")
            assert observed[1] == ("custom", "eager-explicit-2")
            await t2

            factory_seen_names: list[Any] = []

            def _kwargs_factory(loop_arg: Any, coro_arg: Any, **kw: Any) -> Any:
                factory_seen_names.append(kw.get("name"))
                return _orig.orig_asyncio_Task(coro_arg, loop=loop_arg, **kw)

            loop.set_task_factory(_kwargs_factory)
            t3 = loop.create_task(_eager_probe("kw_tf"), name="explicit-kw-3")
            assert factory_seen_names == ["explicit-kw-3"]
            await t3

        asyncio.run(_main())

    monkeypatch.setattr(sys, "version_info", (3, 14, 0, "final", 0))
    res_314 = _session(tmp_path / "ad7_314", seed=1).run(_prog_314)
    assert res_314.status == "pass", res_314.failure

    # 2. On Python < 3.14, legacy 2-arg task factories without **kwargs / name still work!
    monkeypatch.setattr(sys, "version_info", (3, 13, 2, "final", 0))

    def _prog_legacy() -> None:
        async def _main() -> None:
            loop = asyncio.get_running_loop()

            def _legacy_two_arg_factory(lp: Any, coro: Any) -> Any:
                return _orig.orig_asyncio_Task(coro, loop=lp)

            loop.set_task_factory(_legacy_two_arg_factory)
            t = loop.create_task(asyncio.sleep(0, result=7), name="legacy-named")
            assert t.get_name() == "legacy-named"
            assert await t == 7

        asyncio.run(_main())

    res_legacy = _session(tmp_path / "ad7_legacy", seed=1).run(_prog_legacy)
    assert res_legacy.status == "pass", res_legacy.failure


# ---------------------------------------------------------------------------
# AD-PY-08: Forbid raw coroutines in asyncio.wait() only on >= 3.11; wrap on 3.10
# ---------------------------------------------------------------------------


def test_ad_py_08_asyncio_wait_coroutines_310_wrap_vs_311_forbid(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    # 1. On Python >= 3.11, raw coroutines in asyncio.wait() raise TypeError.
    def _prog_311_forbid() -> None:
        async def _c() -> int:
            return 1

        async def _main() -> None:
            coro = _c()
            try:
                with pytest.raises(
                    TypeError, match="Passing coroutines is forbidden, use tasks explicitly."
                ):
                    await asyncio.wait([coro])
            finally:
                coro.close()

        asyncio.run(_main())

    res_311 = _session(tmp_path / "ad8_311", seed=0).run(_prog_311_forbid)
    assert res_311.status == "pass", res_311.failure

    # 2. On Python 3.10, raw coroutines are deterministically wrapped into Tasks with DeprecationWarning.
    monkeypatch.setattr(sys, "version_info", (3, 10, 14, "final", 0))

    def _make_310_prog(out: dict[str, Any]) -> Any:
        def _prog() -> None:
            async def _work(tag: str) -> str:
                await asyncio.sleep(0)
                return tag

            async def _main() -> None:
                with warnings.catch_warnings(record=True) as caught:
                    warnings.simplefilter("always", DeprecationWarning)
                    done_list, pend_list = await asyncio.wait([_work("a"), _work("b")])
                assert any(
                    issubclass(w.category, DeprecationWarning)
                    and "asyncio.wait()" in str(w.message)
                    for w in caught
                )
                assert not pend_list
                assert all(isinstance(t, asyncio.Task) for t in done_list)
                assert [t.result() for t in done_list] == ["a", "b"]

                # Unordered set of distinguishable coroutines wrapped in deterministic order.
                raw_set = _orig.orig_builtins_set((_work("z"), _work("m"), _work("a")))
                with warnings.catch_warnings(record=True) as caught_set:
                    warnings.simplefilter("always", DeprecationWarning)
                    done_set, _ = await asyncio.wait(raw_set)
                assert any(issubclass(w.category, DeprecationWarning) for w in caught_set)
                assert [t.result() for t in done_set] == ["a", "m", "z"]

                # Deprecated loop kwarg also accepted on 3.10 with DeprecationWarning.
                lp = asyncio.get_running_loop()
                with warnings.catch_warnings(record=True) as caught_lp:
                    warnings.simplefilter("always", DeprecationWarning)
                    done_lp, _ = await asyncio.wait([_work("lp")], loop=lp)  # type: ignore[call-arg]
                assert any("loop argument" in str(w.message) for w in caught_lp)
                assert [t.result() for t in done_lp] == ["lp"]

                out["vals"] = (
                    [t.result() for t in done_list],
                    [t.result() for t in done_set],
                    [t.result() for t in done_lp],
                )

            asyncio.run(_main())

        return _prog

    out_rec: dict[str, Any] = {}
    rec_dir = tmp_path / "ad8_310_rec"
    rec = _session(rec_dir, seed=2).run(_make_310_prog(out_rec))
    assert rec.status == "pass", rec.failure

    out_rep: dict[str, Any] = {}
    rep = _replay(tmp_path / "ad8_310_rep", rec_dir, _make_310_prog(out_rep), seed=2)
    assert rep.status == "pass", rep.failure
    assert rep.event_hash == rec.event_hash
    assert out_rep == out_rec

    # 3. On Python 3.10, indistinguishable coroutines in an unordered set still reject cleanly.
    def _prog_310_ambig() -> None:
        async def _same() -> int:
            await asyncio.sleep(0)
            return 1

        async def _main() -> None:
            with warnings.catch_warnings():
                warnings.simplefilter("ignore", DeprecationWarning)
                await asyncio.wait(_orig.orig_builtins_set((_same(), _same())))

        asyncio.run(_main())

    with warnings.catch_warnings(record=True) as caught_rt:
        warnings.simplefilter("always", RuntimeWarning)
        res_ambig = _session(tmp_path / "ad8_310_ambig", seed=0).run(_prog_310_ambig)
        assert res_ambig.replayable is False
        assert res_ambig.status == "unmanaged_error"
    assert not [w for w in caught_rt if "was never awaited" in str(w.message)]


# ---------------------------------------------------------------------------
# AD-PY-09: Precedence explicit request projectRoot > --project-root > REWIND_PROJECT_ROOT
# ---------------------------------------------------------------------------


def test_ad_py_09_project_root_precedence_in_fork_server_and_worker(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    server_cwd = tmp_path / "srv_cwd"
    server_root = tmp_path / "server_root"
    ambient_root = tmp_path / "ambient_root"
    explicit_root = tmp_path / "explicit_root"
    for d in (server_cwd, server_root, ambient_root, explicit_root):
        d.mkdir(parents=True, exist_ok=True)
        _write_file(d, "marker.txt", d.name)
        _write_file(
            d,
            "tests/test_marker.py",
            f"""
            from pathlib import Path

            def test_read_marker():
                assert Path("marker.txt").read_text(encoding="utf-8") == {d.name!r}
            """,
        )

    # Unit checks for _parse_run_request & resolve_worker_config_paths precedence.
    cfg_no_root = {
        "runId": "u-no-root",
        "runDir": "runs/u1",
        "mode": "run",
        "strategy": "pct",
        "seed": 1,
        "target": "tests/test_marker.py::test_read_marker",
        "targetKind": "pytest",
    }
    cfg_explicit_root = dict(cfg_no_root, runId="u-exp", projectRoot=str(explicit_root))

    monkeypatch.setenv("REWIND_PROJECT_ROOT", str(ambient_root))
    _, parsed_srv, _ = fork_server._parse_run_request(
        {"config": cfg_no_root}, server_cwd=server_cwd, default_project_root=server_root
    )
    assert parsed_srv.project_root == server_root.resolve()

    _, parsed_exp, _ = fork_server._parse_run_request(
        {"config": cfg_explicit_root}, server_cwd=server_cwd, default_project_root=server_root
    )
    assert parsed_exp.project_root == explicit_root.resolve()

    _, parsed_amb, _ = fork_server._parse_run_request(
        {"config": cfg_no_root}, server_cwd=server_cwd, default_project_root=None
    )
    assert parsed_amb.project_root == ambient_root.resolve()

    monkeypatch.delenv("REWIND_PROJECT_ROOT", raising=False)
    _, parsed_none, _ = fork_server._parse_run_request(
        {"config": cfg_no_root}, server_cwd=server_cwd, default_project_root=None
    )
    assert parsed_none.project_root is None

    # End-to-end subprocess checks covering both --no-fork and fork (when supported),
    # with ambient REWIND_PROJECT_ROOT set in the server's environment.
    modes: list[list[str]] = [["--no-fork"]]
    if hasattr(os, "fork"):
        modes.append([])

    for mode_idx, mode_flags in enumerate(modes):
        # A. Server started WITH --project-root while ambient REWIND_PROJECT_ROOT is set:
        #    - Request without projectRoot MUST use --project-root (NOT ambient REWIND_PROJECT_ROOT)
        #    - Request with explicit projectRoot MUST use explicit projectRoot
        req_srv_wins = {
            "type": "run",
            "config": {
                "runId": f"m{mode_idx}-srv",
                "runDir": f"runs/m{mode_idx}_srv",
                "mode": "run",
                "strategy": "pct",
                "seed": 1,
                "target": "tests/test_marker.py::test_read_marker",
                "targetKind": "pytest",
            },
            "env": {"AD_PY_09_RELOAD": "1"},
        }
        req_exp_wins = {
            "type": "run",
            "config": {
                "runId": f"m{mode_idx}-exp",
                "runDir": f"runs/m{mode_idx}_exp",
                "mode": "run",
                "strategy": "pct",
                "seed": 1,
                "target": "tests/test_marker.py::test_read_marker",
                "targetKind": "pytest",
                "projectRoot": str(explicit_root),
            },
            "env": {"AD_PY_09_RELOAD": "1"},
        }
        req_fork_step = {
            "op": "fork_at_step",
            "checkpointStep": 0,
            "config": {
                "runId": f"m{mode_idx}-fork",
                "runDir": f"runs/m{mode_idx}_fork",
                "mode": "run",
                "strategy": "pct",
                "seed": 1,
                "target": "tests/test_marker.py::test_read_marker",
                "targetKind": "pytest",
            },
            "probes": [{"seed": 2, "runDir": f"runs/m{mode_idx}_fork_p0"}],
            "env": {"AD_PY_09_RELOAD": "1"},
        }

        # Pre-seed marker check specifically on server_root for req_srv_wins & req_fork_step:
        # remove tests/test_marker.py expectation ambiguity by asserting exact root name in test!
        _write_file(
            server_root,
            "tests/test_srv_only.py",
            """
            from pathlib import Path

            def test_srv():
                assert Path("marker.txt").read_text(encoding="utf-8") == "server_root"
            """,
        )
        _write_file(
            ambient_root,
            "tests/test_srv_only.py",
            """
            from pathlib import Path

            def test_srv():
                raise AssertionError("ambient_root wrongly overrode --project-root")
            """,
        )
        _write_file(
            explicit_root,
            "tests/test_exp_only.py",
            """
            from pathlib import Path

            def test_exp():
                assert Path("marker.txt").read_text(encoding="utf-8") == "explicit_root"
            """,
        )
        _write_file(
            server_root,
            "tests/test_exp_only.py",
            """
            def test_exp():
                raise AssertionError("server_root wrongly overrode explicit projectRoot")
            """,
        )
        _write_file(
            ambient_root,
            "tests/test_amb_only.py",
            """
            from pathlib import Path

            def test_amb():
                assert Path("marker.txt").read_text(encoding="utf-8") == "ambient_root"
            """,
        )
        _write_file(
            server_cwd,
            "tests/test_amb_only.py",
            """
            def test_amb():
                raise AssertionError("server_cwd wrongly overrode ambient REWIND_PROJECT_ROOT")
            """,
        )

        req_srv_wins["config"]["target"] = "tests/test_srv_only.py::test_srv"  # type: ignore[index]
        req_fork_step["config"]["target"] = "tests/test_srv_only.py::test_srv"  # type: ignore[index]
        req_exp_wins["config"]["target"] = "tests/test_exp_only.py::test_exp"  # type: ignore[index]

        proc_with_flag = subprocess.run(
            [
                sys.executable,
                "-m",
                "rewindpy.fork_server",
                *mode_flags,
                "--project-root",
                str(server_root),
            ],
            cwd=str(server_cwd),
            env=_subprocess_env({"REWIND_PROJECT_ROOT": str(ambient_root)}),
            input="\n".join(
                json.dumps(r) for r in (req_srv_wins, req_exp_wins, req_fork_step, {"op": "shutdown"})
            )
            + "\n",
            capture_output=True,
            text=True,
            timeout=45,
        )
        assert proc_with_flag.returncode == 0, proc_with_flag.stdout + proc_with_flag.stderr
        resps = [json.loads(ln) for ln in proc_with_flag.stdout.splitlines() if ln.strip()]
        assert len(resps) == 4, resps
        assert resps[0]["status"] == "pass", resps[0]
        assert resps[1]["status"] == "pass", resps[1]
        assert resps[2]["ok"] is True and resps[2]["probes"][0]["status"] == "pass", resps[2]
        assert resps[3]["type"] == "shutdown"

        # B. Server started WITHOUT --project-root while ambient REWIND_PROJECT_ROOT is set:
        #    - Request without projectRoot MUST use ambient REWIND_PROJECT_ROOT (over server_cwd)
        req_amb_wins = {
            "type": "run",
            "config": {
                "runId": f"m{mode_idx}-amb",
                "runDir": f"runs/m{mode_idx}_amb",
                "mode": "run",
                "strategy": "pct",
                "seed": 1,
                "target": "tests/test_amb_only.py::test_amb",
                "targetKind": "pytest",
            },
            "env": {"AD_PY_09_RELOAD": "1"},
        }
        proc_no_flag = subprocess.run(
            [
                sys.executable,
                "-m",
                "rewindpy.fork_server",
                *mode_flags,
            ],
            cwd=str(server_cwd),
            env=_subprocess_env({"REWIND_PROJECT_ROOT": str(ambient_root)}),
            input=json.dumps(req_amb_wins) + '\n{"op":"shutdown"}\n',
            capture_output=True,
            text=True,
            timeout=45,
        )
        assert proc_no_flag.returncode == 0, proc_no_flag.stdout + proc_no_flag.stderr
        resps_amb = [json.loads(ln) for ln in proc_no_flag.stdout.splitlines() if ln.strip()]
        assert len(resps_amb) == 2, resps_amb
        assert resps_amb[0]["status"] == "pass", resps_amb[0]
        assert resps_amb[1]["type"] == "shutdown"
