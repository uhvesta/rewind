"""Regression tests for Wave AC Carbon review findings AC-PY-01 through AC-PY-07."""

from __future__ import annotations

import asyncio
import asyncio.tasks
import concurrent.futures
import concurrent.futures._base
import io
import json
import math
import multiprocessing
import os
import subprocess
import sys
import textwrap
import threading
import time
import types
import warnings
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest

from rewindpy import _orig, fork_server, patch, protocol, pytest_plugin, runtime, scheduler, worker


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
# AC-PY-01: Cooperative wait on native-Condition concurrent.futures.Future
# ---------------------------------------------------------------------------


def test_ac_py_01_prepatch_future_cooperative_result_exception_cancel_and_replay(
    tmp_path: Path,
) -> None:
    patch.uninstall_patches()

    def _make_prepatch_futures() -> tuple[Any, Any, Any, Any, Any]:
        f_res = concurrent.futures.Future()
        f_exc = concurrent.futures.Future()
        f_can = concurrent.futures.Future()
        f_prebound = concurrent.futures.Future()
        f_inf = concurrent.futures.Future()
        for f in (f_res, f_exc, f_can, f_prebound, f_inf):
            assert isinstance(f._condition, _orig.orig_Condition)
            assert not isinstance(f._condition, patch.RewindCondition)
        return f_res, f_exc, f_can, f_prebound, f_inf

    def _make_prog(
        f_res: Any,
        f_exc: Any,
        f_can: Any,
        f_prebound: Any,
        prebound_set_result: Any,
        f_inf: Any,
        out: dict[str, Any],
    ) -> Any:
        def _prog() -> None:
            ev_after_prebound = threading.Event()
            shared = [0]

            def _worker() -> None:
                time.sleep(0.02)
                shared[0] = 42
                f_res.set_result("ok-42")
                f_exc.set_exception(ValueError("boom-exc"))
                assert f_can.cancel() is True
                prebound_set_result(99)
                # Ensure waiter wakes even if setter immediately waits on another event.
                assert ev_after_prebound.wait(2.0)
                f_inf.set_result("inf-ok")

            th = threading.Thread(target=_worker)
            th.start()
            assert f_res.result(timeout=1.0) == "ok-42"
            assert shared[0] == 42
            exc = f_exc.exception(timeout=1.0)
            assert isinstance(exc, ValueError) and str(exc) == "boom-exc"
            with pytest.raises(ValueError, match="boom-exc"):
                f_exc.result(timeout=1.0)
            with pytest.raises(concurrent.futures.CancelledError):
                f_can.result(timeout=1.0)
            with pytest.raises(concurrent.futures.CancelledError):
                f_can.exception(timeout=1.0)
            assert f_prebound.result() == 99
            ev_after_prebound.set()
            assert f_inf.result(timeout=float("inf")) == "inf-ok"
            th.join()
            out["done"] = True

        return _prog

    f1 = _make_prepatch_futures()
    out_rec: dict[str, Any] = {}
    rec_dir = tmp_path / "ac1_rec"
    rec = _session(rec_dir, seed=3, detect_races=True).run(
        _make_prog(f1[0], f1[1], f1[2], f1[3], f1[3].set_result, f1[4], out_rec)
    )
    assert rec.status == "pass", rec.failure
    assert out_rec == {"done": True}

    patch.uninstall_patches()
    f2 = _make_prepatch_futures()
    out_rep: dict[str, Any] = {}
    rep = _replay(
        tmp_path / "ac1_rep",
        rec_dir,
        _make_prog(f2[0], f2[1], f2[2], f2[3], f2[3].set_result, f2[4], out_rep),
        seed=3,
        detect_races=True,
    )
    assert rep.status == "pass", rep.failure
    assert rep.event_hash == rec.event_hash
    assert out_rep == out_rec


def test_ac_py_01_prepatch_future_timeouts_races_external_and_deadlock(
    tmp_path: Path,
) -> None:
    patch.uninstall_patches()
    f_timeout = concurrent.futures.Future()
    f_timeout_exc = concurrent.futures.Future()
    f_done = concurrent.futures.Future()
    f_done.set_result("already")
    f_zero = concurrent.futures.Future()
    f_nan = concurrent.futures.Future()

    # 1. Virtual-time timeout on result() & exception() while another managed thread sleeps longer.
    def _timeout_prog() -> None:
        gate = threading.Event()

        def _slow_setter() -> None:
            time.sleep(0.5)
            gate.set()

        th = threading.Thread(target=_slow_setter)
        th.start()

        with pytest.raises(TimeoutError):
            f_timeout.result(timeout=0.05)
        with pytest.raises(TimeoutError):
            f_timeout_exc.exception(timeout=0.05)
        with pytest.raises(TimeoutError):
            f_zero.result(timeout=0)
        with pytest.raises(TimeoutError):
            f_zero.exception(timeout=-1)
        with pytest.raises(TimeoutError):
            f_nan.result(timeout=float("nan"))
        assert f_done.result(timeout=0) == "already"
        assert f_done.exception(timeout=0) is None
        with pytest.raises(TypeError):
            f_zero.result(timeout="bad")  # type: ignore[arg-type]

        assert gate.wait(2.0)
        th.join()

    res_to = _session(tmp_path / "ac1_to", seed=1).run(_timeout_prog)
    assert res_to.status == "pass", res_to.failure

    # 2. Pre-patch future completed by a pre-session ThreadPoolExecutor (strict session)
    #    and by an unmanaged OS thread (with unmanaged_policy="ignore").
    patch.uninstall_patches()
    pre_pool = concurrent.futures.ThreadPoolExecutor(max_workers=1)
    try:
        pre_pool_fut = pre_pool.submit(int, "123")

        def _pre_pool_prog() -> None:
            assert pre_pool_fut.result(timeout=2.0) == 123

        res_pre_pool = _session(
            tmp_path / "ac1_prepool", seed=1, include_paths=[]
        ).run(_pre_pool_prog)
        assert res_pre_pool.status == "pass", res_pre_pool.failure

        patch.uninstall_patches()
        unmanaged_fut = concurrent.futures.Future()

        def _ext_prog() -> None:
            done_flag = [False]

            def _ext_setter() -> None:
                _orig.orig_sleep(0.02)
                unmanaged_fut.set_result("from-unmanaged")

            def _managed_peer() -> None:
                time.sleep(0.01)
                done_flag[0] = True

            _orig.orig_start_new_thread(_ext_setter, ())
            th = threading.Thread(target=_managed_peer)
            th.start()
            assert unmanaged_fut.result(timeout=2.0) == "from-unmanaged"
            th.join()
            assert done_flag[0] is True

        res_ext = _session(
            tmp_path / "ac1_ext",
            seed=1,
            project_root=tmp_path,
            include_paths=[tmp_path],
            fail_on_unmanaged=False,
            unmanaged_policy="ignore",
        ).run(_ext_prog)
        assert res_ext.status == "pass", res_ext.failure
    finally:
        pre_pool.shutdown(wait=True)

    # 3. Genuine managed deadlock involving a pre-patch Future is still caught cleanly.
    patch.uninstall_patches()
    f_dl = concurrent.futures.Future()

    def _deadlock_prog() -> None:
        lk = threading.Lock()

        def _peer() -> None:
            with lk:
                f_dl.set_result(1)

        th = threading.Thread(target=_peer)
        with lk:
            th.start()
            f_dl.result()

    res_dl = _session(tmp_path / "ac1_dl", seed=0).run(_deadlock_prog)
    assert res_dl.status == "deadlock", res_dl


@pytest.mark.skipif(not hasattr(os, "fork"), reason="requires fork")
def test_ac_py_01_process_pool_future_does_not_starve_managed_threads(tmp_path: Path) -> None:
    def _prog() -> None:
        peer_done = threading.Event()
        with concurrent.futures.ProcessPoolExecutor(
            1, mp_context=multiprocessing.get_context("fork")
        ) as pool:
            fut = pool.submit(abs, -17)
            th = threading.Thread(target=peer_done.set)
            th.start()
            assert fut.result(timeout=5.0) == 17
            assert peer_done.wait(timeout=2.0)
            th.join()

    res = _session(tmp_path / "ac1_proc", seed=1).run(_prog)
    assert res.status == "pass", res.failure


# ---------------------------------------------------------------------------
# AC-PY-02: Bound builtin methods/method-wrappers & ambiguous awaitable ties
# ---------------------------------------------------------------------------


def test_ac_py_02_builtin_methods_method_wrappers_and_cycles(tmp_path: Path) -> None:
    def _check_keys() -> None:
        sched = scheduler.get_active_scheduler()
        assert sched is not None

        k_a_up = patch._deterministic_awaitable_value_key("a".upper, sched, {})
        k_b_up = patch._deterministic_awaitable_value_key("b".upper, sched, {})
        k_a_low = patch._deterministic_awaitable_value_key("a".lower, sched, {})
        k_a_len = patch._deterministic_awaitable_value_key("a".__len__, sched, {})
        k_b_len = patch._deterministic_awaitable_value_key("b".__len__, sched, {})
        k_l1_app = patch._deterministic_awaitable_value_key([1].append, sched, {})
        k_l2_app = patch._deterministic_awaitable_value_key([2].append, sched, {})
        k_mod_fn = patch._deterministic_awaitable_value_key(len, sched, {})
        k_desc_s = patch._deterministic_awaitable_value_key(str.upper, sched, {})
        k_desc_b = patch._deterministic_awaitable_value_key(bytes.upper, sched, {})

        assert k_a_up != k_b_up and k_a_up < k_b_up
        assert k_a_len != k_b_len and k_a_len < k_b_len
        assert k_l1_app != k_l2_app and k_l1_app < k_l2_app
        assert k_desc_s != k_desc_b

        # Cycle safety and depth/budget bounds on self-referential bound builtin methods.
        cyc_list: list[Any] = []
        cyc_meth = cyc_list.append
        cyc_list.append(cyc_meth)
        k_cyc_1 = patch._deterministic_awaitable_value_key(cyc_meth, sched, {})

        cyc_list2: list[Any] = []
        cyc_list2.append(cyc_list2.append)
        k_cyc_2 = patch._deterministic_awaitable_value_key(cyc_list2.append, sched, {})
        assert isinstance(k_cyc_1, tuple) and isinstance(k_cyc_2, tuple)

        deep_obj: Any = "leaf".upper
        for _ in range(10):
            deep_obj = [deep_obj].append
        k_deep = patch._deterministic_awaitable_value_key(deep_obj, sched, {})
        assert isinstance(k_deep, tuple)

        # All key variants must be mutually comparable without TypeError.
        all_keys = [
            k_a_up,
            k_b_up,
            k_a_low,
            k_a_len,
            k_b_len,
            k_l1_app,
            k_l2_app,
            k_mod_fn,
            k_desc_s,
            k_desc_b,
            k_cyc_1,
            k_cyc_2,
            k_deep,
        ]
        assert len(sorted(all_keys)) == len(all_keys)

    res = _session(tmp_path / "ac2_keys", seed=0).run(_check_keys)
    assert res.status == "pass", res.failure

    # Adversarial raw set of coroutines distinguished only by bound builtin method / method-wrapper.
    def _make_adv_prog(out: dict[str, Any]) -> Any:
        def _prog() -> None:
            async def _invoke(fn: Any) -> Any:
                await asyncio.sleep(0)
                return fn()

            async def _main() -> None:
                pool = [_invoke(ch.upper) for ch in ("a", "b", "c", "d", "e", "f")]
                adv_set = _orig.orig_builtins_set(reversed(pool))
                out["upper"] = [await c for c in asyncio.as_completed(adv_set)]

                mw_pool = [_invoke(s.__len__) for s in ("x", "xx", "xxx", "xxxx")]
                mw_set = _orig.orig_builtins_set(reversed(mw_pool))
                out["len"] = [await c async for c in asyncio.as_completed(mw_set)]

            asyncio.run(_main())

        return _prog

    out_rec: dict[str, Any] = {}
    out_rep: dict[str, Any] = {}
    rec_dir = tmp_path / "ac2_adv_rec"
    rec = _session(rec_dir, seed=2).run(_make_adv_prog(out_rec))
    assert rec.status == "pass", rec.failure
    assert out_rec["upper"] == ["A", "B", "C", "D", "E", "F"]
    assert out_rec["len"] == [1, 2, 3, 4]

    rep = _replay(tmp_path / "ac2_adv_rep", rec_dir, _make_adv_prog(out_rep), seed=2)
    assert rep.status == "pass", rep.failure
    assert rep.event_hash == rec.event_hash
    assert out_rep == out_rec


def test_ac_py_02_ambiguous_tying_awaitables_in_unordered_set_rejected(
    tmp_path: Path,
) -> None:
    class _OpaqueEmptyAwaitable:
        __slots__ = ()

        def __await__(self) -> Any:
            async def _inner() -> int:
                await asyncio.sleep(0)
                return 1

            return _inner().__await__()

    def _make_ambig_prog(kind: str) -> Any:
        def _prog() -> None:
            async def _no_args() -> int:
                await asyncio.sleep(0)
                return 1

            async def _with_opaque(obj: Any) -> int:
                await asyncio.sleep(0)
                return 1 if obj is not None else 0

            async def _main() -> None:
                if kind == "same_coro":
                    aws: Any = _orig.orig_builtins_set((_no_args(), _no_args()))
                elif kind == "opaque_arg":
                    aws = _orig.orig_builtins_set((_with_opaque(object()), _with_opaque(object())))
                elif kind == "empty_custom":
                    aws = _orig.orig_builtins_set((_OpaqueEmptyAwaitable(), _OpaqueEmptyAwaitable()))
                elif kind == "set_iter":
                    aws = _orig.orig_builtins_iter(
                        _orig.orig_builtins_set((_no_args(), _no_args()))
                    )
                else:
                    raise AssertionError(kind)
                async for item in asyncio.as_completed(aws):
                    await item

            asyncio.run(_main())

        return _prog

    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always", RuntimeWarning)
        for idx, kind in enumerate(("same_coro", "opaque_arg", "empty_custom", "set_iter")):
            run_dir = tmp_path / f"ac2_ambig_{idx}"
            res = _session(run_dir, seed=0).run(_make_ambig_prog(kind))
            assert res.replayable is False, (kind, res)
            assert res.status == "unmanaged_error", (kind, res)
            assert res.failure is not None
            assert res.failure.kind == "unmanaged_error"
            evs = _read_events(run_dir)
            assert any(ev.get("kind") == "UNMANAGED" for ev in evs), evs
    unawaited = [w for w in caught if "was never awaited" in str(w.message)]
    assert not unawaited, [str(w.message) for w in unawaited]


# ---------------------------------------------------------------------------
# AC-PY-03: Native set/frozenset iterators in _prepare_cf_futures()
# ---------------------------------------------------------------------------


def test_ac_py_03_set_iterator_unregistered_prepatch_futures_rejected(
    tmp_path: Path,
) -> None:
    patch.uninstall_patches()
    pre_a = concurrent.futures.Future()
    pre_b = concurrent.futures.Future()
    pre_a.set_result("a")
    pre_b.set_result("b")

    def _make_iter_prog(kind: str) -> Any:
        def _prog() -> None:
            raw_set = _orig.orig_builtins_set((pre_a, pre_b))
            raw_fset = _orig.orig_builtins_frozenset((pre_a, pre_b))
            if kind == "wait_set_iter":
                concurrent.futures.wait(iter(raw_set))
            elif kind == "wait_orig_iter":
                concurrent.futures.wait(_orig.orig_builtins_iter(raw_set))
            elif kind == "wait_fset_iter":
                concurrent.futures.wait(iter(raw_fset))
            elif kind == "ac_set_iter":
                list(concurrent.futures.as_completed(iter(raw_set)))
            elif kind == "acquire_set_iter":
                with concurrent.futures._base._AcquireFutures(iter(raw_set)):
                    pass
            else:
                raise AssertionError(kind)

        return _prog

    for idx, kind in enumerate(
        (
            "wait_set_iter",
            "wait_orig_iter",
            "wait_fset_iter",
            "ac_set_iter",
            "acquire_set_iter",
        )
    ):
        run_dir = tmp_path / f"ac3_{idx}"
        res = _session(run_dir, seed=0).run(_make_iter_prog(kind))
        assert res.replayable is False, (kind, res)
        assert res.status == "unmanaged_error", (kind, res)
        assert res.failure is not None
        assert res.failure.kind == "unmanaged_error"
        evs = _read_events(run_dir)
        assert any(ev.get("kind") == "UNMANAGED" for ev in evs), evs

    # Single unregistered future in iter(set(...)) mixed with a patched future is allowed.
    def _single_unreg() -> None:
        in1 = concurrent.futures.Future()
        in1.set_result("in1")
        w = concurrent.futures.wait(iter(_orig.orig_builtins_set((pre_a, in1))))
        assert len(w.done) == 2

    res_ok = _session(tmp_path / "ac3_single", seed=0).run(_single_unreg)
    assert res_ok.status == "pass", res_ok.failure
    assert res_ok.replayable is True


# ---------------------------------------------------------------------------
# AC-PY-04: Early cleanup in pytest_plugin on usage/arg errors
# ---------------------------------------------------------------------------


def test_ac_py_04_pytest_early_cleanup_prevents_patch_leak_on_usage_errors(
    tmp_path: Path,
) -> None:
    patch.uninstall_patches()
    assert not patch.is_patched()

    test_file = _write_file(
        tmp_path,
        "test_dummy_ac4.py",
        """
        def test_ok():
            assert True
        """,
    )

    # 1. Real pytest.main with --rewind and an unknown option fails during parsing
    #    after pytest_load_initial_conftests, before pytest_configure.
    rc_bad = pytest.main(
        ["--rewind", "--definitely-invalid-rewind-flag", str(test_file)],
        plugins=[pytest_plugin],
    )
    assert rc_bad != 0
    assert not patch.is_patched()
    assert pytest_plugin._PLUGIN_EARLY_PENDING_OWNERSHIP is False

    # 2. Real pytest.main with --rewind --help exits early before pytest_configure.
    rc_help = pytest.main(
        ["--rewind", "--help"],
        plugins=[pytest_plugin],
    )
    assert rc_help == 0
    assert not patch.is_patched()
    assert pytest_plugin._PLUGIN_EARLY_PENDING_OWNERSHIP is False

    # 3. UsageError inside pytest_configure still releases patches cleanly.
    rc_usage = pytest.main(
        ["--rewind", "--rewind-pct-horizon=0", str(test_file)],
        plugins=[pytest_plugin],
    )
    assert rc_usage != 0
    assert not patch.is_patched()
    assert pytest_plugin._PLUGIN_EARLY_PENDING_OWNERSHIP is False

    # 4. Subsequent normal pytest.main(["--rewind", ...]) still works and cleans up.
    rc_ok = pytest.main(
        ["--rewind", "-q", str(test_file)],
        plugins=[pytest_plugin],
    )
    assert rc_ok == 0
    assert not patch.is_patched()
    assert pytest_plugin._PLUGIN_EARLY_PENDING_OWNERSHIP is False

    # 5. Externally installed patches BEFORE pytest usage error must remain installed.
    patch.install_patches()
    try:
        rc_ext = pytest.main(
            ["--rewind", "--definitely-invalid-rewind-flag", str(test_file)],
            plugins=[pytest_plugin],
        )
        assert rc_ext != 0
        assert patch.is_patched()
        assert pytest_plugin._PLUGIN_EARLY_PENDING_OWNERSHIP is False
    finally:
        patch.uninstall_patches()

    # 6. Direct add_cleanup registration on early_config is idempotent.
    cleanups: list[Any] = []
    early_cfg = SimpleNamespace(add_cleanup=cleanups.append)
    pytest_plugin.pytest_load_initial_conftests(early_cfg, None, ["--rewind"])  # type: ignore[arg-type]
    assert patch.is_patched()
    assert len(cleanups) == 1
    cleanups[0]()
    assert not patch.is_patched()
    assert pytest_plugin._PLUGIN_EARLY_PENDING_OWNERSHIP is False
    cleanups[0]()  # idempotent second call
    assert not patch.is_patched()


# ---------------------------------------------------------------------------
# AC-PY-05: Missing project_root defaults to resolved server root in fork_server & worker
# ---------------------------------------------------------------------------


@pytest.mark.skipif(not hasattr(os, "fork"), reason="requires fork")
def test_ac_py_05_fork_server_defaults_missing_project_root_across_ordinary_and_probe_forks(
    tmp_path: Path,
) -> None:
    server_cwd = tmp_path / "srv_cwd"
    project_root = tmp_path / "proj_root"
    explicit_root = tmp_path / "explicit_root"
    server_cwd.mkdir()
    project_root.mkdir()
    explicit_root.mkdir()

    _write_file(project_root, "root_marker.txt", "from-resolved-root")
    _write_file(explicit_root, "root_marker.txt", "from-explicit-root")
    _write_file(
        project_root,
        "tests/test_proj_default.py",
        """
        import threading
        from pathlib import Path

        def test_default_root():
            res = [None]
            def w():
                res[0] = Path("root_marker.txt").read_text(encoding="utf-8")
            t = threading.Thread(target=w)
            t.start()
            t.join()
            assert res[0] == "from-resolved-root"
        """,
    )
    _write_file(
        explicit_root,
        "tests/test_proj_default.py",
        """
        from pathlib import Path

        def test_explicit_root():
            assert Path("root_marker.txt").read_text(encoding="utf-8") == "from-explicit-root"
        """,
    )

    # Config WITHOUT projectRoot; non-empty env triggers child-side _apply_extra_env_to_cfg reload!
    ord_cfg = server_cwd / "runs/ord/cfg.json"
    ord_cfg.parent.mkdir(parents=True, exist_ok=True)
    ord_cfg.write_text(
        json.dumps(
            {
                "runId": "ac5-ord",
                "runDir": "runs/ord",
                "mode": "run",
                "strategy": "pct",
                "seed": 1,
                "target": "tests/test_proj_default.py::test_default_root",
                "targetKind": "pytest",
            }
        ),
        encoding="utf-8",
    )

    ckpt0_cfg = server_cwd / "runs/ckpt0/cfg.json"
    ckpt0_cfg.parent.mkdir(parents=True, exist_ok=True)
    ckpt0_cfg.write_text(
        json.dumps(
            {
                "runId": "ac5-ckpt0",
                "runDir": "runs/ckpt0",
                "mode": "run",
                "strategy": "pct",
                "seed": 1,
                "target": "tests/test_proj_default.py::test_default_root",
                "targetKind": "pytest",
            }
        ),
        encoding="utf-8",
    )

    ckpt2_cfg = server_cwd / "runs/ckpt2/cfg.json"
    ckpt2_cfg.parent.mkdir(parents=True, exist_ok=True)
    ckpt2_cfg.write_text(
        json.dumps(
            {
                "runId": "ac5-ckpt2",
                "runDir": "runs/ckpt2",
                "mode": "run",
                "strategy": "pct",
                "seed": 1,
                "target": "tests/test_proj_default.py::test_default_root",
                "targetKind": "pytest",
            }
        ),
        encoding="utf-8",
    )

    explicit_cfg = server_cwd / "runs/explicit/cfg.json"
    explicit_cfg.parent.mkdir(parents=True, exist_ok=True)
    explicit_cfg.write_text(
        json.dumps(
            {
                "runId": "ac5-explicit",
                "runDir": "runs/explicit",
                "mode": "run",
                "strategy": "pct",
                "seed": 1,
                "target": "tests/test_proj_default.py::test_explicit_root",
                "targetKind": "pytest",
                "projectRoot": str(explicit_root),
            }
        ),
        encoding="utf-8",
    )

    reqs = [
        {"type": "run", "configPath": "runs/ord/cfg.json", "env": {"AC_PY_05_RELOAD": "1"}},
        {
            "op": "fork_at_step",
            "configPath": "runs/ckpt0/cfg.json",
            "checkpointStep": 0,
            "env": {"AC_PY_05_RELOAD": "1"},
            "probes": [{"seed": 2, "runDir": "runs/ckpt0_p0"}],
        },
        {
            "op": "fork_at_step",
            "configPath": "runs/ckpt2/cfg.json",
            "checkpointStep": 2,
            "env": {"AC_PY_05_RELOAD": "1"},
            "probes": [{"seed": 3, "runDir": "runs/ckpt2_p0"}],
        },
        {"type": "run", "configPath": "runs/explicit/cfg.json", "env": {"AC_PY_05_RELOAD": "1"}},
        {"op": "shutdown"},
    ]

    proc = subprocess.run(
        [sys.executable, "-m", "rewindpy.fork_server", "--project-root", str(project_root)],
        cwd=str(server_cwd),
        env=_subprocess_env(),
        input="\n".join(json.dumps(r) for r in reqs) + "\n",
        capture_output=True,
        text=True,
        timeout=45,
    )
    assert proc.returncode == 0, proc.stdout + proc.stderr
    resps = [json.loads(ln) for ln in proc.stdout.splitlines() if ln.strip()]
    assert len(resps) == 5, resps
    ord_resp, ckpt0_resp, ckpt2_resp, exp_resp, shut_resp = resps
    assert shut_resp["type"] == "shutdown"
    assert ord_resp["mode"] == "fork" and ord_resp["status"] == "pass", ord_resp
    assert ckpt0_resp["ok"] is True and ckpt0_resp["probes"][0]["status"] == "pass", ckpt0_resp
    assert ckpt2_resp["ok"] is True and ckpt2_resp["probes"][0]["status"] == "pass", ckpt2_resp
    assert exp_resp["mode"] == "fork" and exp_resp["status"] == "pass", exp_resp

    # Also test --no-fork subprocess fallback preserving resolved server root without projectRoot in config.
    sub_cfg = server_cwd / "runs/sub/cfg.json"
    sub_cfg.parent.mkdir(parents=True, exist_ok=True)
    sub_cfg.write_text(
        json.dumps(
            {
                "runId": "ac5-sub",
                "runDir": "runs/sub",
                "mode": "run",
                "strategy": "pct",
                "seed": 1,
                "target": "tests/test_proj_default.py::test_default_root",
                "targetKind": "pytest",
            }
        ),
        encoding="utf-8",
    )
    proc_sub = subprocess.run(
        [
            sys.executable,
            "-m",
            "rewindpy.fork_server",
            "--no-fork",
            "--project-root",
            str(project_root),
        ],
        cwd=str(server_cwd),
        env=_subprocess_env(),
        input=json.dumps({"type": "run", "configPath": "runs/sub/cfg.json"})
        + '\n{"op":"shutdown"}\n',
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert proc_sub.returncode == 0, proc_sub.stdout + proc_sub.stderr
    sub_resps = [json.loads(ln) for ln in proc_sub.stdout.splitlines() if ln.strip()]
    assert sub_resps[0]["mode"] == "subprocess_fallback"
    assert sub_resps[0]["status"] == "pass", sub_resps[0]


# ---------------------------------------------------------------------------
# AC-PY-06: Preserve/reconstruct eager factories & translate _RewindAsyncioTask/_PyTask
# ---------------------------------------------------------------------------


@pytest.mark.skipif(
    not hasattr(asyncio, "eager_task_factory"),
    reason="asyncio.eager_task_factory requires Python 3.12+",
)
def test_ac_py_06_eager_factory_reconstruction_and_constructor_translation() -> None:
    patch.uninstall_patches()
    pre_std_factory = asyncio.create_eager_task_factory(asyncio.Task)

    loop_builtin = asyncio.new_event_loop()
    loop_created_task = asyncio.new_event_loop()
    loop_created_pytask = asyncio.new_event_loop()
    loop_pre = asyncio.new_event_loop()

    async def _noop() -> int:
        return 7

    try:
        patch.install_patches()

        saved_eager = asyncio.eager_task_factory
        saved_create = asyncio.create_eager_task_factory
        created_std_while_patched = asyncio.create_eager_task_factory(asyncio.Task)
        py_task_cls = getattr(asyncio.tasks, "_PyTask", None)
        assert py_task_cls is not None
        created_py_while_patched = asyncio.create_eager_task_factory(py_task_cls)

        loop_builtin.set_task_factory(asyncio.eager_task_factory)
        loop_created_task.set_task_factory(created_std_while_patched)
        loop_created_pytask.set_task_factory(created_py_while_patched)
        loop_pre.set_task_factory(pre_std_factory)

        patch.uninstall_patches()
        assert not patch.is_patched()

        # 1. Tracked loops are restored to genuine stdlib eager factories (no _Rewind wrappers).
        assert loop_builtin.get_task_factory() is _orig.orig_asyncio_eager_task_factory
        assert loop_pre.get_task_factory() is pre_std_factory

        restored_std = loop_created_task.get_task_factory()
        assert restored_std is not None
        assert not getattr(restored_std, "_rewind_wrapped_task_factory", False)
        assert not getattr(restored_std, "_rewind_eager_task_factory", False)
        assert restored_std.__code__ is _orig.orig_asyncio_eager_task_factory.__code__  # type: ignore[union-attr]
        assert restored_std.__closure__[0].cell_contents is _orig.orig_asyncio_Task  # type: ignore[index]

        restored_py = loop_created_pytask.get_task_factory()
        assert restored_py is not None
        assert not getattr(restored_py, "_rewind_wrapped_task_factory", False)
        assert not getattr(restored_py, "_rewind_eager_task_factory", False)
        assert restored_py.__code__ is _orig.orig_asyncio_eager_task_factory.__code__  # type: ignore[union-attr]
        assert restored_py.__closure__[0].cell_contents is _orig.orig_asyncio_PyTask  # type: ignore[index]

        # 2. Tasks created on restored loops or via saved factories after uninstall use original ctors.
        for label, tf_or_loop in (
            ("restored_std_loop", loop_created_task),
            ("saved_created_std", created_std_while_patched),
            ("saved_eager", saved_eager),
        ):
            coro = _noop()
            if isinstance(tf_or_loop, asyncio.AbstractEventLoop):
                t = tf_or_loop.create_task(coro)
                tf_or_loop.run_until_complete(t)
            else:
                t = tf_or_loop(loop_builtin, coro)
                loop_builtin.run_until_complete(t)
            assert type(t) is _orig.orig_asyncio_Task, (label, type(t))
            assert type(t) is not patch._RewindAsyncioTask, label

        coro_py_loop = _noop()
        t_py_loop = loop_created_pytask.create_task(coro_py_loop)
        loop_created_pytask.run_until_complete(t_py_loop)
        assert type(t_py_loop) is _orig.orig_asyncio_PyTask
        assert _orig.orig_asyncio_PyTask.__init__ is _orig.orig_asyncio_PyTask_init

        coro_py_saved = _noop()
        t_py_saved = created_py_while_patched(loop_builtin, coro_py_saved)
        loop_builtin.run_until_complete(t_py_saved)
        assert type(t_py_saved) is _orig.orig_asyncio_PyTask

        # 3. Saved create_eager_task_factory reference after uninstall yields pure stdlib factory.
        post_fac = saved_create(patch._RewindAsyncioTask)
        assert post_fac.__code__ is _orig.orig_asyncio_eager_task_factory.__code__  # type: ignore[union-attr]
        assert post_fac.__closure__[0].cell_contents is _orig.orig_asyncio_Task  # type: ignore[index]
        t_post = post_fac(loop_builtin, _noop())
        loop_builtin.run_until_complete(t_post)
        assert type(t_post) is _orig.orig_asyncio_Task
    finally:
        patch.uninstall_patches()
        for lp in (loop_builtin, loop_created_task, loop_created_pytask, loop_pre):
            if not lp.is_closed():
                lp.close()


# ---------------------------------------------------------------------------
# AC-PY-07: _DeterministicTaskSet.symmetric_difference_update deduplication
# ---------------------------------------------------------------------------


def test_ac_py_07_deterministic_task_set_symmetric_difference_update_deduplicates() -> None:
    s = patch._DeterministicTaskSet([1, 2])
    s.symmetric_difference_update([2, 3, 3, 4, 3, 4])
    assert set(s) == {1, 3, 4}
    assert list(s) == [1, 3, 4]
    assert s._ordered == [1, 3, 4]
    assert len(s) == 3

    s.remove(3)
    assert list(s) == [1, 4]
    assert s._ordered == [1, 4]

    # Generator input with duplicates preserves first-occurrence order and keeps _ordered unique.
    s.symmetric_difference_update(x for x in (4, 6, 5, 6, 5, 7, 5))
    assert list(s) == [1, 6, 5, 7]
    assert s._ordered == [1, 6, 5, 7]

    # Self symmetric_difference_update clears cleanly.
    s.symmetric_difference_update(s)
    assert list(s) == []
    assert s._ordered == []
