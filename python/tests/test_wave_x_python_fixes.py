"""Regression tests for Wave X Carbon review findings X-PY-01 through X-PY-04."""

from __future__ import annotations

import asyncio
import asyncio.futures
import concurrent.futures
import functools
import json
import os
import random
import subprocess
import sys
import textwrap
import types
from pathlib import Path
from typing import Any

import pytest

from rewindpy import _orig, patch, runtime, scheduler, worker


SRC_ROOT = str(Path(worker.__file__).resolve().parents[1])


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


# ---------------------------------------------------------------------------
# X-PY-01: random.binomialvariate() determinism, isolation, rebind & restore
# ---------------------------------------------------------------------------


def test_x_py_01_binomialvariate_determinism_isolation_rebind_and_restore(
    tmp_path: Path,
) -> None:
    if sys.version_info >= (3, 12):
        assert hasattr(random, "binomialvariate")
    else:
        pytest.skip("random.binomialvariate was added in Python 3.12")

    assert "binomialvariate" in _orig.orig_random_funcs
    orig_bino = _orig.orig_random_funcs["binomialvariate"]
    rebind_map = patch._build_stdlib_rebind_map()
    assert id(orig_bino) in rebind_map
    assert rebind_map[id(orig_bino)][0] is orig_bino
    assert rebind_map[id(orig_bino)][1] == getattr(patch._rewind_random_inst, "binomialvariate")

    alias_mod = types.ModuleType("_rewind_x_py_01_random_aliases")
    alias_mod.binomialvariate = orig_bino  # type: ignore[attr-defined]
    alias_mod.orig_binomialvariate = orig_bino  # type: ignore[attr-defined]
    sys.modules[alias_mod.__name__] = alias_mod

    was_patched = patch.is_patched()
    try:
        if was_patched:
            patch.uninstall_patches()

        # Seed host random instance deterministically and verify it is never disturbed.
        _orig.orig_random_inst.seed(987654)
        host_state_before = _orig.orig_random_inst.getstate()

        def _run_bino_suite(out: dict[str, Any]) -> None:
            # Exercise n=1, n*p<10 (BG), BTRS (n*p>=10), and p>0.5 (recursive branch).
            seq_a = [
                random.binomialvariate(1, 0.4),
                random.binomialvariate(15, 0.2),
                random.binomialvariate(100, 0.3),
                random.binomialvariate(100, 0.8),
                alias_mod.binomialvariate(40, 0.6),  # type: ignore[attr-defined]
            ]
            # Explicit seed must use isolated scheduler explicit RNG, matching Random(123).
            random.seed(123)
            seeded_vals = [
                random.binomialvariate(50, 0.25),
                random.binomialvariate(50, 0.75),
            ]
            # Reset to session RNG via seed(None) and verify alias preserved orig_.
            random.seed(None)
            seq_b = [random.binomialvariate(30, 0.5) for _ in range(4)]
            out["seq_a"] = seq_a
            out["seeded_vals"] = seeded_vals
            out["seq_b"] = seq_b
            out["orig_preserved"] = alias_mod.orig_binomialvariate is orig_bino

        out1: dict[str, Any] = {}
        out2: dict[str, Any] = {}
        out_diff: dict[str, Any] = {}

        res1 = _session(tmp_path / "bino_run1", seed=17, record_manifest=True).run(
            lambda: _run_bino_suite(out1)
        )
        assert res1.status == "pass", res1.failure

        # Host RNG state must remain completely untouched after session execution.
        assert _orig.orig_random_inst.getstate() == host_state_before

        # Uninstall must restore both random.binomialvariate and module aliases.
        patch.uninstall_patches()
        assert random.binomialvariate is orig_bino
        assert alias_mod.binomialvariate is orig_bino

        res2 = _session(tmp_path / "bino_run2", seed=17).run(
            lambda: _run_bino_suite(out2)
        )
        assert res2.status == "pass", res2.failure
        assert out1 == out2
        assert out1["orig_preserved"] is True

        expected_seeded = random.Random(123)
        assert out1["seeded_vals"] == [
            expected_seeded.binomialvariate(50, 0.25),
            expected_seeded.binomialvariate(50, 0.75),
        ]

        # Different session seeds explore distinct outcomes (testing multiple seeds avoids
        # single-draw coincidence).
        distinct_draws: set[tuple[int, ...]] = set()
        for s in range(1, 12):
            cur: dict[str, Any] = {}
            r = _session(tmp_path / f"bino_seed_{s}", seed=s).run(
                lambda c=cur: c.update(
                    draws=tuple(random.binomialvariate(200, 0.45) for _ in range(5))
                )
            )
            assert r.status == "pass", r.failure
            distinct_draws.add(cur["draws"])
        assert len(distinct_draws) > 1

        # Entropy manifest tracking records binomialvariate calls.
        manifest = json.loads((tmp_path / "bino_run1" / "manifest.json").read_text(encoding="utf-8"))
        assert manifest["entropy_reads"] > 0, manifest

        # Replay of identical binomialvariate workload passes cleanly with matching event_hash.
        out_rep: dict[str, Any] = {}
        rep_res = _replay(
            tmp_path / "bino_replay",
            tmp_path / "bino_run1",
            lambda: _run_bino_suite(out_rep),
            seed=17,
        )
        assert rep_res.status == "pass", rep_res.failure
        assert rep_res.event_hash == res1.event_hash
        assert out_rep == out1
        assert _orig.orig_random_inst.getstate() == host_state_before
        del out_diff
    finally:
        patch.uninstall_patches()
        if was_patched:
            patch.install_patches()
        sys.modules.pop(alias_mod.__name__, None)

    # Pre-imported `from random import binomialvariate` inside marker-only pytest subprocess.
    _write_file(
        tmp_path,
        "test_bino_pytest_plugin.py",
        """
        import random
        from random import binomialvariate
        import pytest

        orig_bino = binomialvariate
        seen = []

        @pytest.mark.rewind(seeds=3)
        def test_preimported_binomialvariate():
            val = binomialvariate(100, 0.5)
            assert isinstance(val, int)
            assert 0 <= val <= 100
            seen.append(val)

        def test_unmarked_restored():
            assert random.binomialvariate is orig_bino
            assert binomialvariate is orig_bino
            assert len(seen) == 3
        """,
    )
    proc = subprocess.run(
        [sys.executable, "-m", "pytest", "-p", "rewindpy.pytest_plugin", "-p", "no:cacheprovider", "-q"],
        cwd=str(tmp_path),
        env=_subprocess_env(),
        capture_output=True,
        text=True,
        timeout=20,
    )
    assert proc.returncode == 0, proc.stdout + proc.stderr


# ---------------------------------------------------------------------------
# X-PY-02: asyncio.Future creation IDs & deterministic asyncio.wait() ordering
# ---------------------------------------------------------------------------


def test_x_py_02_asyncio_wait_deterministic_future_ordering_and_replay(
    tmp_path: Path,
) -> None:
    rebind_map = patch._build_stdlib_rebind_map()
    assert id(_orig.orig_asyncio_Future) in rebind_map
    assert rebind_map[id(_orig.orig_asyncio_Future)][1] is patch._RewindAsyncioFuture

    alias_mod = types.ModuleType("_rewind_x_py_02_asyncio_aliases")
    alias_mod.Future = _orig.orig_asyncio_Future  # type: ignore[attr-defined]
    alias_mod.orig_Future = _orig.orig_asyncio_Future  # type: ignore[attr-defined]
    sys.modules[alias_mod.__name__] = alias_mod

    was_patched = patch.is_patched()
    try:
        if was_patched:
            patch.uninstall_patches()

        for detect_races in (False, True):
            observed: dict[str, Any] = {}

            def _prog() -> None:
                async def _main() -> None:
                    loop = asyncio.get_running_loop()

                    # Test loop.create_future(), asyncio.Future(), and pre-imported Future alias.
                    f1 = loop.create_future()
                    f2 = asyncio.Future()
                    f3 = alias_mod.Future()  # type: ignore[attr-defined]
                    f4 = loop.create_future()

                    assert isinstance(f1, asyncio.Future)
                    assert isinstance(f2, asyncio.Future)
                    assert asyncio.isfuture(f1) and asyncio.isfuture(f2)
                    assert issubclass(asyncio.Task, asyncio.Future)

                    class CustomFuture(asyncio.Future):
                        pass

                    cf = CustomFuture()
                    assert isinstance(cf, asyncio.Future)
                    assert isinstance(cf, CustomFuture)
                    assert not isinstance(f1, CustomFuture)

                    f1.set_result("r1")
                    f2.set_result("r2")
                    f3.set_result("r3")
                    f4.set_result("r4")

                    # Pass unordered / reversed futures and an unordered set to asyncio.wait().
                    done_rev, pend_rev = await asyncio.wait([f4, f3, f2, f1])
                    assert isinstance(done_rev, patch._DeterministicTaskSet)
                    assert isinstance(pend_rev, patch._DeterministicTaskSet)
                    assert [f.result() for f in done_rev] == ["r1", "r2", "r3", "r4"]
                    assert list(pend_rev) == []

                    done_set, _ = await asyncio.wait({f3, f1, f4, f2})
                    assert [f.result() for f in done_set] == ["r1", "r2", "r3", "r4"]

                    # Test FIRST_COMPLETED with non-empty done and pending sets.
                    p1 = loop.create_future()
                    p2 = asyncio.Future()
                    p3 = loop.create_future()
                    p4 = asyncio.Future()
                    p2.set_result("p2")
                    p4.set_result("p4")
                    done_fc, pend_fc = await asyncio.wait(
                        [p4, p3, p2, p1], return_when=asyncio.FIRST_COMPLETED
                    )
                    assert isinstance(done_fc, patch._DeterministicTaskSet)
                    assert isinstance(pend_fc, patch._DeterministicTaskSet)
                    assert [f.result() for f in done_fc] == ["p2", "p4"]
                    assert list(pend_fc) == [p1, p3]
                    p1.set_result("p1")
                    p3.set_result("p3")

                    # Mixed asyncio.Future and asyncio.Task instances preserve deterministic creation order.
                    m_f1 = loop.create_future()
                    m_t1 = asyncio.create_task(asyncio.sleep(0, result="mt1"))
                    m_f2 = asyncio.Future()
                    m_t2 = asyncio.create_task(asyncio.sleep(0, result="mt2"))
                    m_f1.set_result("mf1")
                    m_f2.set_result("mf2")
                    done_mix, _ = await asyncio.wait([m_t2, m_f2, m_t1, m_f1])
                    assert [x.result() for x in done_mix] == ["mf1", "mt1", "mf2", "mt2"]

                    observed["done"] = [f.result() for f in done_rev]
                    observed["fc_done"] = [f.result() for f in done_fc]
                    observed["mix"] = [x.result() for x in done_mix]
                    observed["orig_preserved"] = alias_mod.orig_Future is _orig.orig_asyncio_Future

                asyncio.run(_main())

            rec_dir = tmp_path / f"rec_races_{detect_races}"
            rec = _session(rec_dir, seed=0, detect_races=detect_races).run(_prog)
            assert rec.status == "pass", (detect_races, rec.failure)
            assert observed["orig_preserved"] is True

            rep = _replay(tmp_path / f"rep_races_{detect_races}", rec_dir, _prog, seed=0, detect_races=detect_races)
            assert rep.status == "pass", (detect_races, rep.failure)
            assert rep.event_hash == rec.event_hash

            # uninstall_patches() restores asyncio.Future, asyncio.futures.Future, and aliases.
            patch.uninstall_patches()
            assert asyncio.Future is _orig.orig_asyncio_Future
            assert asyncio.futures.Future is _orig.orig_asyncio_futures_Future
            assert alias_mod.Future is _orig.orig_asyncio_Future

        # Adversarial raw-set order check (single-run): pick two futures whose raw CPython set
        # order is reversed (b before a), and verify asyncio.wait still yields [a, b].
        def _adv_asyncio_wait_prog() -> None:
            async def _main() -> None:
                loop = asyncio.get_running_loop()
                pool_futs = [loop.create_future() for _ in range(16)]
                for idx_f, pf in enumerate(pool_futs):
                    pf.set_result(idx_f)
                adv_pair = next(
                    (
                        (pool_futs[i], pool_futs[j])
                        for i in range(len(pool_futs))
                        for j in range(i + 1, len(pool_futs))
                        if _orig.orig_builtins_list(
                            _orig.orig_builtins_set((pool_futs[i], pool_futs[j]))
                        )
                        == [pool_futs[j], pool_futs[i]]
                    ),
                    None,
                )
                assert adv_pair is not None
                raw_adv = _orig.orig_builtins_set((adv_pair[0], adv_pair[1]))
                adv_done, _ = await asyncio.wait(raw_adv)
                assert list(adv_done) == [adv_pair[0], adv_pair[1]]

            asyncio.run(_main())

        adv_res = _session(tmp_path / "adv_asyncio_wait", seed=0).run(_adv_asyncio_wait_prog)
        assert adv_res.status == "pass", adv_res.failure
    finally:
        patch.uninstall_patches()
        if was_patched:
            patch.install_patches()
        sys.modules.pop(alias_mod.__name__, None)

    # Cross-process determinism: force reversed object memory addresses across two subprocesses
    # by permuting allocator padding and PYTHONHASHSEED, and verify identical order & event_hash.
    script_path = _write_file(
        tmp_path,
        "asyncio_wait_cross_proc.py",
        """
        import asyncio
        import json
        import sys
        from pathlib import Path
        from rewindpy import runtime

        run_dir = Path(sys.argv[1])
        pad_count = int(sys.argv[2])
        _pad = [object() for _ in range(pad_count)]

        orders = {}

        def prog():
            async def main():
                loop = asyncio.get_running_loop()
                f_a = loop.create_future()
                f_b = asyncio.Future()
                f_c = loop.create_future()
                f_a.set_result("A")
                f_b.set_result("B")
                f_c.set_result("C")
                done, pending = await asyncio.wait([f_c, f_a, f_b])
                assert len(pending) == 0
                orders["done"] = [f.result() for f in done]

            asyncio.run(main())

        res = runtime.RewindSession(
            run_dir=run_dir,
            mode="run",
            strategy="pct",
            seed=1,
            include_paths=[Path(__file__).parent],
            project_root=Path(__file__).parent,
            unmanaged_block_ms=0,
        ).run(prog)
        assert res.status == "pass", res.failure
        print(json.dumps({"orders": orders["done"], "event_hash": res.event_hash}))
        """,
    )
    results = []
    for idx, (hashseed, pad) in enumerate([("1", "3"), ("99999", "47")]):
        proc = subprocess.run(
            [sys.executable, str(script_path), str(tmp_path / f"sub_aw_{idx}"), pad],
            cwd=str(tmp_path),
            env=_subprocess_env({"PYTHONHASHSEED": hashseed}),
            capture_output=True,
            text=True,
            timeout=20,
        )
        assert proc.returncode == 0, proc.stdout + proc.stderr
        results.append(json.loads(proc.stdout.strip().splitlines()[-1]))
    assert results[0]["orders"] == ["A", "B", "C"]
    assert results[1]["orders"] == ["A", "B", "C"]
    assert results[0]["event_hash"] == results[1]["event_hash"]


# ---------------------------------------------------------------------------
# X-PY-03: concurrent.futures.wait() returns _DeterministicTaskSet & deterministic schedules
# ---------------------------------------------------------------------------


def test_x_py_03_concurrent_futures_wait_deterministic_sets_and_replay(
    tmp_path: Path,
) -> None:
    from concurrent.futures import wait as preimported_cf_wait

    assert preimported_cf_wait is _orig.orig_cf_wait

    # 1. Verify DoneAndNotDoneFutures uses _DeterministicTaskSet sorted by _rewind_id,
    #    even when futures have reversed memory addresses or were submitted in reversed order.
    observed: dict[str, Any] = {}

    def _cf_prog() -> None:
        # All completed: check FIRST_COMPLETED, FIRST_EXCEPTION, ALL_COMPLETED.
        f1 = concurrent.futures.Future()
        f2 = concurrent.futures.Future()
        f3 = concurrent.futures.Future()
        f1.set_result("f1")
        f3.set_result("f3")

        res_fc = concurrent.futures.wait(
            [f3, f1, f2], return_when=concurrent.futures.FIRST_COMPLETED
        )
        assert isinstance(res_fc.done, patch._DeterministicTaskSet)
        assert isinstance(res_fc.not_done, patch._DeterministicTaskSet)
        assert list(res_fc.done) == [f1, f3]
        assert list(res_fc.not_done) == [f2]

        f2.set_exception(ValueError("boom"))
        res_fe = concurrent.futures.wait(
            {f3, f2, f1}, return_when=concurrent.futures.FIRST_EXCEPTION
        )
        assert isinstance(res_fe.done, patch._DeterministicTaskSet)
        assert isinstance(res_fe.not_done, patch._DeterministicTaskSet)
        assert list(res_fe.done) == [f1, f2, f3]
        assert list(res_fe.not_done) == []

        # Live ThreadPoolExecutor futures exercising waiter.event.wait() and cleanup loop.
        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            tf1 = pool.submit(lambda: "t1")
            tf2 = pool.submit(lambda: "t2")
            tf3 = pool.submit(lambda: "t3")
            res_all = concurrent.futures.wait([tf3, tf1, tf2])
            assert isinstance(res_all.done, patch._DeterministicTaskSet)
            assert isinstance(res_all.not_done, patch._DeterministicTaskSet)
            assert [f.result() for f in res_all.done] == ["t1", "t2", "t3"]
            assert list(res_all.not_done) == []

            # Empty input also returns _DeterministicTaskSet pair.
            res_empty = concurrent.futures.wait([])
            assert isinstance(res_empty.done, patch._DeterministicTaskSet)
            assert isinstance(res_empty.not_done, patch._DeterministicTaskSet)

        observed["done"] = [f.result() for f in res_all.done]

    rec_dir = tmp_path / "cf_wait_rec"
    rec = _session(rec_dir, seed=1).run(_cf_prog)
    assert rec.status == "pass", rec.failure
    assert observed["done"] == ["t1", "t2", "t3"]

    rep = _replay(tmp_path / "cf_wait_rep", rec_dir, _cf_prog, seed=1)
    assert rep.status == "pass", rep.failure
    assert rep.event_hash == rec.event_hash

    # Adversarial raw-set order check (single-run): pick two CF futures whose raw CPython set
    # order is reversed (b before a), and verify concurrent.futures.wait yields [a, b].
    def _adv_cf_wait_prog() -> None:
        pool_cf = [concurrent.futures.Future() for _ in range(16)]
        for idx_cf, cf in enumerate(pool_cf):
            cf.set_result(idx_cf)
        adv_cf = next(
            (
                (pool_cf[i], pool_cf[j])
                for i in range(len(pool_cf))
                for j in range(i + 1, len(pool_cf))
                if _orig.orig_builtins_list(
                    _orig.orig_builtins_set((pool_cf[i], pool_cf[j]))
                )
                == [pool_cf[j], pool_cf[i]]
            ),
            None,
        )
        assert adv_cf is not None
        raw_cf_set = _orig.orig_builtins_set((adv_cf[0], adv_cf[1]))
        adv_cf_res = concurrent.futures.wait(raw_cf_set)
        assert list(adv_cf_res.done) == [adv_cf[0], adv_cf[1]]

    adv_cf_run = _session(tmp_path / "adv_cf_wait", seed=1).run(_adv_cf_wait_prog)
    assert adv_cf_run.status == "pass", adv_cf_run.failure

    # 2. Cross-process test with different PYTHONHASHSEED & heap padding and inverted
    #    _rewind_id vs id() check (patching id-sorted input vs creation-sorted output).
    script_path = _write_file(
        tmp_path,
        "cf_wait_cross_proc.py",
        """
        import concurrent.futures
        import json
        import sys
        from pathlib import Path
        from rewindpy import patch, runtime

        run_dir = Path(sys.argv[1])
        pad_count = int(sys.argv[2])
        _pad = [bytearray(64) for _ in range(pad_count)]

        out = {}

        def prog():
            with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
                f_a = pool.submit(lambda: "A")
                f_b = pool.submit(lambda: "B")
                f_c = pool.submit(lambda: "C")
                res = concurrent.futures.wait({f_c, f_a, f_b})
                assert isinstance(res.done, patch._DeterministicTaskSet)
                assert isinstance(res.not_done, patch._DeterministicTaskSet)
                out["done"] = [f.result() for f in res.done]
                # Iterate done and touch a lock per future to prove schedule stability.
                import threading
                lk = threading.Lock()
                for f in res.done:
                    with lk:
                        out.setdefault("locked", []).append(f.result())

        res = runtime.RewindSession(
            run_dir=run_dir,
            mode="run",
            strategy="pct",
            seed=1,
            include_paths=[Path(__file__).parent],
            project_root=Path(__file__).parent,
            unmanaged_block_ms=0,
        ).run(prog)
        assert res.status == "pass", res.failure
        print(json.dumps({"out": out, "event_hash": res.event_hash}))
        """,
    )
    cf_results = []
    for idx, (hashseed, pad) in enumerate([("11", "5"), ("77777", "61")]):
        proc = subprocess.run(
            [sys.executable, str(script_path), str(tmp_path / f"sub_cf_{idx}"), pad],
            cwd=str(tmp_path),
            env=_subprocess_env({"PYTHONHASHSEED": hashseed}),
            capture_output=True,
            text=True,
            timeout=20,
        )
        assert proc.returncode == 0, proc.stdout + proc.stderr
        cf_results.append(json.loads(proc.stdout.strip().splitlines()[-1]))
    assert cf_results[0]["out"]["done"] == ["A", "B", "C"]
    assert cf_results[1]["out"]["done"] == ["A", "B", "C"]
    assert cf_results[0]["event_hash"] == cf_results[1]["event_hash"]

    # 3. Verify pre-imported `from concurrent.futures import wait` is rebound & restored.
    _write_file(
        tmp_path,
        "test_cf_wait_rebind.py",
        """
        import concurrent.futures
        from concurrent.futures import wait
        import pytest
        from rewindpy import _orig, patch

        orig_wait = wait

        @pytest.mark.rewind(seeds=1)
        def test_preimported_cf_wait():
            f1 = concurrent.futures.Future()
            f2 = concurrent.futures.Future()
            f1.set_result(1)
            f2.set_result(2)
            done, not_done = wait([f2, f1])
            assert isinstance(done, patch._DeterministicTaskSet)
            assert isinstance(not_done, patch._DeterministicTaskSet)
            assert [f.result() for f in done] == [1, 2]

        def test_unmarked_restored():
            assert wait is _orig.orig_cf_wait
            assert wait is orig_wait
            assert concurrent.futures.wait is orig_wait
        """,
    )
    proc = subprocess.run(
        [sys.executable, "-m", "pytest", "-p", "rewindpy.pytest_plugin", "-p", "no:cacheprovider", "-q"],
        cwd=str(tmp_path),
        env=_subprocess_env(),
        capture_output=True,
        text=True,
        timeout=20,
    )
    assert proc.returncode == 0, proc.stdout + proc.stderr


# ---------------------------------------------------------------------------
# X-PY-04: Asyncio replay distinguishes bound method receivers (Future/Task/CF Future)
# ---------------------------------------------------------------------------


def test_x_py_04_asyncio_replay_distinguishes_bound_future_and_task_receivers(
    tmp_path: Path,
) -> None:
    # 1. asyncio.Future bound methods (call_soon: x.set_result vs y.set_result,
    #    even when ONLY the mutated target is scheduled).
    def _make_future_cb_prog(
        target_idx: int,
        *,
        method: str = "set_result",
        use_call_at: bool = False,
        via_partial: bool = False,
        use_direct_future_ctor: bool = False,
    ) -> Any:
        def _prog() -> None:
            async def _main() -> None:
                loop = asyncio.get_running_loop()
                x = asyncio.Future() if use_direct_future_ctor else loop.create_future()
                y = asyncio.Future() if use_direct_future_ctor else loop.create_future()
                target = x if target_idx == 0 else y
                if method == "set_result":
                    cb = target.set_result
                    arg: Any = 1
                elif method == "set_exception":
                    cb = target.set_exception
                    arg = RuntimeError("boom")
                elif method == "cancel":
                    cb = target.cancel
                    arg = None
                else:
                    raise AssertionError(method)

                if via_partial:
                    bound = cb if arg is None else functools.partial(cb, arg)
                    if use_call_at:
                        loop.call_at(loop.time() + 0.01, bound)
                        await asyncio.sleep(0.02)
                    else:
                        loop.call_soon(bound)
                        await asyncio.sleep(0)
                elif use_call_at:
                    if arg is None:
                        loop.call_at(loop.time() + 0.01, cb)
                    else:
                        loop.call_at(loop.time() + 0.01, cb, arg)
                    await asyncio.sleep(0.02)
                else:
                    if arg is None:
                        loop.call_soon(cb)
                    else:
                        loop.call_soon(cb, arg)
                    await asyncio.sleep(0)

                if method == "set_exception":
                    assert target.done()
                    _ = target.exception()

            asyncio.run(_main())

        return _prog

    cases = [
        ("create_future_set_result", dict(method="set_result", use_call_at=False, via_partial=False, use_direct_future_ctor=False)),
        ("direct_ctor_set_result", dict(method="set_result", use_call_at=False, via_partial=False, use_direct_future_ctor=True)),
        ("set_exception", dict(method="set_exception", use_call_at=False, via_partial=False, use_direct_future_ctor=False)),
        ("cancel", dict(method="cancel", use_call_at=False, via_partial=False, use_direct_future_ctor=False)),
        ("call_at_set_result", dict(method="set_result", use_call_at=True, via_partial=False, use_direct_future_ctor=False)),
        ("partial_set_result", dict(method="set_result", use_call_at=False, via_partial=True, use_direct_future_ctor=False)),
    ]
    for label, kw in cases:
        rec_dir = tmp_path / f"{label}_rec"
        rec = _session(rec_dir, seed=0).run(_make_future_cb_prog(0, **kw))
        assert rec.status == "pass", (label, rec.failure)

        exact = _replay(tmp_path / f"{label}_exact", rec_dir, _make_future_cb_prog(0, **kw), seed=0)
        assert exact.status == "pass", (label, exact.failure)
        assert exact.event_hash == rec.event_hash

        div = _replay(tmp_path / f"{label}_div", rec_dir, _make_future_cb_prog(1, **kw), seed=0)
        assert div.status == "divergence", (label, div)
        assert div.failure is not None
        assert div.failure.kind == "divergence"

    # 2. Future instance or bound method passed as callback arguments also diverge.
    def _consume_fut(_f: Any) -> None:
        return None

    def _make_arg_prog(target_idx: int, *, pass_method: bool) -> Any:
        def _prog() -> None:
            async def _main() -> None:
                loop = asyncio.get_running_loop()
                x = loop.create_future()
                y = loop.create_future()
                chosen = x if target_idx == 0 else y
                loop.call_soon(_consume_fut, chosen.set_result if pass_method else chosen)
                await asyncio.sleep(0)

            asyncio.run(_main())

        return _prog

    for pass_method in (False, True):
        tag = "arg_method" if pass_method else "arg_future"
        rec_dir = tmp_path / f"{tag}_rec"
        rec = _session(rec_dir, seed=0).run(_make_arg_prog(0, pass_method=pass_method))
        assert rec.status == "pass", (tag, rec.failure)

        div = _replay(tmp_path / f"{tag}_div", rec_dir, _make_arg_prog(1, pass_method=pass_method), seed=0)
        assert div.status == "divergence", (tag, div)
        assert div.failure is not None and div.failure.kind == "divergence"

    # 3. asyncio.Task bound method receiver (t1.cancel vs t2.cancel) diverges.
    def _make_task_cb_prog(target_idx: int) -> Any:
        def _prog() -> None:
            async def _sleep_forever() -> None:
                await asyncio.sleep(1.0)

            async def _main() -> None:
                loop = asyncio.get_running_loop()
                t1 = asyncio.create_task(_sleep_forever())
                t2 = asyncio.create_task(_sleep_forever())
                target = t1 if target_idx == 0 else t2
                loop.call_soon(target.cancel)
                await asyncio.sleep(0)
                for t in (t1, t2):
                    if not t.done():
                        t.cancel()
                await asyncio.gather(t1, t2, return_exceptions=True)

            asyncio.run(_main())

        return _prog

    t_rec_dir = tmp_path / "task_cb_rec"
    t_rec = _session(t_rec_dir, seed=0).run(_make_task_cb_prog(0))
    assert t_rec.status == "pass", t_rec.failure
    t_exact = _replay(tmp_path / "task_cb_exact", t_rec_dir, _make_task_cb_prog(0), seed=0)
    assert t_exact.status == "pass", t_exact.failure
    t_div = _replay(tmp_path / "task_cb_div", t_rec_dir, _make_task_cb_prog(1), seed=0)
    assert t_div.status == "divergence", t_div
    assert t_div.failure is not None and t_div.failure.kind == "divergence"

    # 4. concurrent.futures.Future bound method receiver (cf1.set_result vs cf2.set_result) diverges.
    def _make_cf_cb_prog(target_idx: int) -> Any:
        def _prog() -> None:
            async def _main() -> None:
                loop = asyncio.get_running_loop()
                cf1 = concurrent.futures.Future()
                cf2 = concurrent.futures.Future()
                target = cf1 if target_idx == 0 else cf2
                loop.call_soon(target.set_result, 42)
                await asyncio.sleep(0)
                assert target.result() == 42

            asyncio.run(_main())

        return _prog

    cf_rec_dir = tmp_path / "cf_cb_rec"
    cf_rec = _session(cf_rec_dir, seed=0).run(_make_cf_cb_prog(0))
    assert cf_rec.status == "pass", cf_rec.failure
    cf_exact = _replay(tmp_path / "cf_cb_exact", cf_rec_dir, _make_cf_cb_prog(0), seed=0)
    assert cf_exact.status == "pass", cf_exact.failure
    cf_div = _replay(tmp_path / "cf_cb_div", cf_rec_dir, _make_cf_cb_prog(1), seed=0)
    assert cf_div.status == "divergence", cf_div
    assert cf_div.failure is not None and cf_div.failure.kind == "divergence"

    # 5. Pre-session concurrent.futures.Future never leaks raw id(fut) into callback descriptors.
    was_patched = patch.is_patched()
    try:
        if not was_patched:
            patch.install_patches()
        pre_cf = concurrent.futures.Future()
        assert pre_cf._rewind_id != id(pre_cf)  # type: ignore[attr-defined]
        assert pre_cf._rewind_id == pre_cf._rewind_cf_seq  # type: ignore[attr-defined]
    finally:
        if not was_patched:
            patch.uninstall_patches()

    descs: list[str] = []

    def _check_pre_cf_desc() -> None:
        sched = scheduler.get_active_scheduler()
        assert sched is not None
        with sched._sched_lock:
            descs.append(sched._describe_asyncio_callback_locked(None, pre_cf.set_result, (1,)))

    pre_res = _session(tmp_path / "pre_cf_run", seed=0).run(_check_pre_cf_desc)
    assert pre_res.status == "pass", pre_res.failure
    assert len(descs) == 1
    assert str(id(pre_cf)) not in descs[0]
    assert descs[0] == "cfut:1.set_result(1)"
