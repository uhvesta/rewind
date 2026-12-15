"""Regression tests for Wave AB Carbon review findings AB-PY-01 through AB-PY-08."""

from __future__ import annotations

import asyncio
import concurrent.futures
import concurrent.futures._base
import functools
import gc
import io
import json
import os
import subprocess
import sys
import textwrap
import types
import weakref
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
# AB-PY-01: Never fall back to id(fut) for pre-patch concurrent.futures.Future
# ---------------------------------------------------------------------------


def test_ab_py_01_prepatch_cf_futures_ordered_deterministic_and_no_id_fallback(
    tmp_path: Path,
) -> None:
    patch.uninstall_patches()
    pre1 = concurrent.futures.Future()
    pre2 = concurrent.futures.Future()
    pre3 = concurrent.futures.Future()
    pre1.set_result("p1")
    pre2.set_result("p2")
    pre3.set_result("p3")
    assert not hasattr(pre1, "_rewind_cf_seq")
    assert not hasattr(pre1, "_rewind_id")

    # Outside an active session, _cf_future_sort_key never falls back to id(fut).
    key1 = patch._cf_future_sort_key(pre1, None)
    key2 = patch._cf_future_sort_key(pre2, None)
    assert key1 != (2, id(pre1)) and key1[1] != id(pre1)
    assert key2 != (2, id(pre2)) and key2[1] != id(pre2)
    assert key1 < key2

    # Ordered inputs inside a session assign stable identities in original iterable order,
    # and subsequent unordered wait() in the same session reuses those stable identities.
    out_rec: dict[str, Any] = {}
    out_rep: dict[str, Any] = {}

    def _make_ordered_prog(dest: dict[str, Any], f_a: Any, f_b: Any, f_c: Any) -> Any:
        def _prog() -> None:
            res_wait = concurrent.futures.wait([f_c, f_a, f_b])
            dest["wait_list"] = [f.result() for f in res_wait.done]
            res_ac = list(concurrent.futures.as_completed((f_c, f_a, f_b)))
            dest["ac_tuple"] = [f.result() for f in res_ac]
            # Already registered in this session -> unordered set is now unambiguous.
            res_set = concurrent.futures.wait(_orig.orig_builtins_set((f_a, f_b, f_c)))
            dest["wait_set_after"] = [f.result() for f in res_set.done]

        return _prog

    rec_dir = tmp_path / "ab1_ord_rec"
    rec = _session(rec_dir, seed=2).run(_make_ordered_prog(out_rec, pre1, pre2, pre3))
    assert rec.status == "pass", rec.failure
    assert out_rec["wait_list"] == ["p3", "p1", "p2"]
    assert out_rec["wait_set_after"] == ["p3", "p1", "p2"]

    # Create fresh pre-patch futures for replay (different addresses) and verify exact replay!
    patch.uninstall_patches()
    rep1 = concurrent.futures.Future()
    rep2 = concurrent.futures.Future()
    rep3 = concurrent.futures.Future()
    rep1.set_result("p1")
    rep2.set_result("p2")
    rep3.set_result("p3")
    rep = _replay(tmp_path / "ab1_ord_rep", rec_dir, _make_ordered_prog(out_rep, rep1, rep2, rep3), seed=2)
    assert rep.status == "pass", rep.failure
    assert rep.event_hash == rec.event_hash
    assert out_rep == out_rec

    # Cross-process check with different PYTHONHASHSEED & heap padding before creating pre-patch futures.
    script = _write_file(
        tmp_path,
        "ab1_cross_proc.py",
        """
        import concurrent.futures
        import json
        import sys
        from pathlib import Path
        from rewindpy import runtime

        run_dir = Path(sys.argv[1])
        pad_n = int(sys.argv[2])
        _pad = [bytearray(64) for _ in range(pad_n)]
        # Created BEFORE install_patches() (no _rewind_cf_seq / _rewind_id).
        pre_pool = [concurrent.futures.Future() for _ in range(4)]
        for i, f in enumerate(pre_pool):
            f.set_result(f"x{i}")

        out = {}
        def prog():
            w = concurrent.futures.wait([pre_pool[3], pre_pool[1], pre_pool[0], pre_pool[2]])
            out["wait"] = [f.result() for f in w.done]
            out["ac"] = [f.result() for f in concurrent.futures.as_completed((pre_pool[3], pre_pool[1], pre_pool[0], pre_pool[2]))]

        res = runtime.RewindSession(
            run_dir=run_dir,
            mode="run",
            strategy="pct",
            seed=2,
            include_paths=[Path(__file__).parent],
            project_root=Path(__file__).parent,
            unmanaged_block_ms=0,
        ).run(prog)
        assert res.status == "pass", res.failure
        print(json.dumps({"out": out, "event_hash": res.event_hash}))
        """,
    )
    proc_results = []
    for idx, (hashseed, pad) in enumerate([("11", "5"), ("999991", "83")]):
        proc = subprocess.run(
            [sys.executable, str(script), str(tmp_path / f"sub_ab1_{idx}"), pad],
            cwd=str(tmp_path),
            env=_subprocess_env({"PYTHONHASHSEED": hashseed}),
            capture_output=True,
            text=True,
            timeout=20,
        )
        assert proc.returncode == 0, proc.stdout + proc.stderr
        proc_results.append(json.loads(proc.stdout.strip().splitlines()[-1]))
    assert proc_results[0]["out"] == proc_results[1]["out"]
    assert proc_results[0]["out"]["wait"] == ["x3", "x1", "x0", "x2"]
    assert proc_results[0]["event_hash"] == proc_results[1]["event_hash"]


def test_ab_py_01_unordered_multiple_unregistered_cf_futures_rejected_non_replayable(
    tmp_path: Path,
) -> None:
    patch.uninstall_patches()
    pre_a = concurrent.futures.Future()
    pre_b = concurrent.futures.Future()
    pre_a.set_result("a")
    pre_b.set_result("b")

    # 1. Unordered set of 2 unregistered pre-patch futures in wait(), as_completed(), and _AcquireFutures().
    def _make_unordered_prog(api_kind: str, *, catch_exc: bool = False) -> Any:
        def _prog() -> None:
            raw_set = _orig.orig_builtins_set((pre_a, pre_b))
            try:
                if api_kind == "wait":
                    concurrent.futures.wait(raw_set)
                elif api_kind == "as_completed":
                    list(concurrent.futures.as_completed(raw_set))
                elif api_kind == "frozenset_wait":
                    concurrent.futures.wait(_orig.orig_builtins_frozenset((pre_a, pre_b)))
                elif api_kind == "acquire":
                    with concurrent.futures._base._AcquireFutures(raw_set):
                        pass
                else:
                    raise AssertionError(api_kind)
            except Exception:
                if not catch_exc:
                    raise

        return _prog

    for idx, (kind, catch_exc) in enumerate(
        [
            ("wait", False),
            ("wait", True),
            ("as_completed", False),
            ("frozenset_wait", False),
            ("acquire", False),
        ]
    ):
        run_dir = tmp_path / f"ab1_unord_{idx}"
        res = _session(run_dir, seed=0).run(_make_unordered_prog(kind, catch_exc=catch_exc))
        assert res.replayable is False, (kind, res)
        assert res.status == "unmanaged_error", (kind, res)
        assert res.failure is not None
        assert res.failure.kind == "unmanaged_error"
        evs = _read_events(run_dir)
        assert any(ev.get("kind") == "UNMANAGED" for ev in evs), evs

    # 2. Single unregistered future in a set (even mixed with patched futures) is NOT ambiguous.
    def _single_unreg_prog() -> None:
        in1 = concurrent.futures.Future()
        in1.set_result("in1")
        w = concurrent.futures.wait(_orig.orig_builtins_set((pre_a, in1)))
        assert len(w.done) == 2

    res_single = _session(tmp_path / "ab1_single_unreg", seed=0).run(_single_unreg_prog)
    assert res_single.status == "pass", res_single.failure
    assert res_single.replayable is True

    # 3. Verify pre-imported `from concurrent.futures import as_completed` is rebound & restored.
    patch.uninstall_patches()
    alias_mod = types.ModuleType("_rewind_ab_py_01_cf_ac_alias")
    alias_mod.as_completed = _orig.orig_cf_as_completed  # type: ignore[attr-defined]
    sys.modules[alias_mod.__name__] = alias_mod
    try:
        patch.install_patches()
        assert alias_mod.as_completed is patch._patched_cf_as_completed  # type: ignore[attr-defined]
        patch.uninstall_patches()
        assert alias_mod.as_completed is _orig.orig_cf_as_completed  # type: ignore[attr-defined]
    finally:
        sys.modules.pop(alias_mod.__name__, None)


# ---------------------------------------------------------------------------
# AB-PY-02: _describe_asyncio_receiver_locked distinguishes instances like C(1).go vs C(2).go
# ---------------------------------------------------------------------------


def test_ab_py_02_receiver_fingerprint_distinguishes_instances_without_execution_order(
    tmp_path: Path,
) -> None:
    class C:
        def __init__(self, val: int) -> None:
            self.val = val

        def go(self) -> None:
            return None

    class SlottedC:
        __slots__ = ("val", "_secret", "unset_slot")

        def __init__(self, val: int) -> None:
            self.val = val
            self._secret = f"s{val}"

        def go(self) -> None:
            return None

    class CyclicC:
        def __init__(self, tag: str) -> None:
            self.tag = tag
            self.self_ref = self
            self.cb = self.go

        def go(self) -> None:
            return None

    class WideC:
        def __init__(self, tail_val: int) -> None:
            for i in range(280):
                setattr(self, f"f_{i:03d}", tail_val if i == 279 else i)

        def go(self) -> None:
            return None

    descs: dict[str, str] = {}

    def _inspect_descs() -> None:
        sched = scheduler.get_active_scheduler()
        assert sched is not None
        c1, c2 = C(1), C(2)
        s1, s2 = SlottedC(1), SlottedC(2)
        cyc1, cyc2 = CyclicC("a"), CyclicC("b")
        w1, w2 = WideC(1), WideC(999)
        with sched._sched_lock:
            descs["c1"] = sched._describe_asyncio_callback_locked(None, c1.go)
            descs["c2"] = sched._describe_asyncio_callback_locked(None, c2.go)
            descs["s1"] = sched._describe_asyncio_callback_locked(None, s1.go)
            descs["s2"] = sched._describe_asyncio_callback_locked(None, s2.go)
            descs["cyc1"] = sched._describe_asyncio_callback_locked(None, cyc1.go)
            descs["cyc2"] = sched._describe_asyncio_callback_locked(None, cyc2.go)
            descs["w1"] = sched._describe_asyncio_callback_locked(None, w1.go)
            descs["w2"] = sched._describe_asyncio_callback_locked(None, w2.go)

    res = _session(tmp_path / "ab2_descs", seed=0).run(_inspect_descs)
    assert res.status == "pass", res.failure
    assert descs["c1"] != descs["c2"]
    assert descs["s1"] != descs["s2"]
    assert descs["cyc1"] != descs["cyc2"]
    assert "<cycle:" in descs["cyc1"]
    assert descs["w1"] != descs["w2"]

    # End-to-end replay check: creating ONLY C(1) in run 1 vs ONLY C(2) in run 2 must diverge!
    # (Tests that receiver identity is NOT assigned solely in callback execution order.)
    for label, cls_ctor in [("dict_cls", C), ("slots_cls", SlottedC)]:
        def _make_prog(val: int, ctor: Any = cls_ctor) -> Any:
            def _prog() -> None:
                async def _main() -> None:
                    loop = asyncio.get_running_loop()
                    inst = ctor(val)
                    loop.call_soon(inst.go)
                    await asyncio.sleep(0)

                asyncio.run(_main())

            return _prog

        rec_dir = tmp_path / f"ab2_{label}_rec"
        rec = _session(rec_dir, seed=0).run(_make_prog(1))
        assert rec.status == "pass", (label, rec.failure)

        exact = _replay(tmp_path / f"ab2_{label}_exact", rec_dir, _make_prog(1), seed=0)
        assert exact.status == "pass", (label, exact.failure)
        assert exact.event_hash == rec.event_hash

        div = _replay(tmp_path / f"ab2_{label}_div", rec_dir, _make_prog(2), seed=0)
        assert div.status == "divergence", (label, div)
        assert div.failure is not None and div.failure.kind == "divergence"


# ---------------------------------------------------------------------------
# AB-PY-03: _deterministic_awaitable_value_key() for functions/closures
# ---------------------------------------------------------------------------


class _FnAwaitable:
    def __init__(self, fn: Any, tag: str = "") -> None:
        self.fn = fn
        self.tag = tag

    def __await__(self) -> Any:
        async def _inner() -> Any:
            await asyncio.sleep(0)
            return self.fn()

        return _inner().__await__()


def test_ab_py_03_awaitable_value_key_functions_closures_and_cycles(tmp_path: Path) -> None:
    def _make_closure(x: int) -> Any:
        def _cb() -> int:
            return x

        return _cb

    def _make_empty_closure() -> Any:
        def _cb() -> Any:
            return missing_var  # type: ignore[name-defined]

        if False:
            missing_var = 1  # pragma: no cover
        return _cb

    def _make_self_cycle() -> Any:
        def _self_fn() -> Any:
            return _self_fn

        return _self_fn

    def _make_mutual_cycle() -> tuple[Any, Any]:
        def _a() -> Any:
            return _b

        def _b() -> Any:
            return _a

        return _a, _b

    def _def_1(x: int = 1) -> int:
        return x

    def _def_2(x: int = 2) -> int:
        return x

    def _kw_1(*, k: int = 1) -> int:
        return k

    def _kw_2(*, k: int = 2) -> int:
        return k

    # Same-line lambdas with different co_consts.
    same_line_a, same_line_b = (lambda: 10, lambda: 20)

    def _check_keys() -> None:
        sched = scheduler.get_active_scheduler()
        assert sched is not None
        c1, c2 = _make_closure(1), _make_closure(2)
        c_empty = _make_empty_closure()
        c_self = _make_self_cycle()
        c_mut_a, c_mut_b = _make_mutual_cycle()

        # Deep closure chain (> depth limit) & cyclic default list.
        deep_fn: Any = lambda: 0  # noqa: E731
        for i in range(8):
            prev = deep_fn
            deep_fn = lambda _i=i, _p=prev: _p()  # noqa: E731
        cyc_lst: list[Any] = []
        cyc_def = lambda x=cyc_lst: x  # noqa: E731
        cyc_lst.append(cyc_def)

        k_c1 = patch._deterministic_awaitable_value_key(c1, sched, {})
        k_c2 = patch._deterministic_awaitable_value_key(c2, sched, {})
        k_empty = patch._deterministic_awaitable_value_key(c_empty, sched, {})
        k_def1 = patch._deterministic_awaitable_value_key(_def_1, sched, {})
        k_def2 = patch._deterministic_awaitable_value_key(_def_2, sched, {})
        k_kw1 = patch._deterministic_awaitable_value_key(_kw_1, sched, {})
        k_kw2 = patch._deterministic_awaitable_value_key(_kw_2, sched, {})
        k_la = patch._deterministic_awaitable_value_key(same_line_a, sched, {})
        k_lb = patch._deterministic_awaitable_value_key(same_line_b, sched, {})
        k_self = patch._deterministic_awaitable_value_key(c_self, sched, {})
        k_ma = patch._deterministic_awaitable_value_key(c_mut_a, sched, {})
        k_mb = patch._deterministic_awaitable_value_key(c_mut_b, sched, {})
        k_deep = patch._deterministic_awaitable_value_key(deep_fn, sched, {})
        k_cyc = patch._deterministic_awaitable_value_key(cyc_def, sched, {})

        assert k_c1 < k_c2
        assert k_c1 != k_empty
        assert k_def1 < k_def2
        assert k_kw1 < k_kw2
        assert k_la < k_lb
        all_keys = [k_c1, k_c2, k_empty, k_def1, k_def2, k_kw1, k_kw2, k_la, k_lb, k_self, k_ma, k_mb, k_deep, k_cyc]
        assert len(sorted(all_keys)) == len(all_keys)

    res = _session(tmp_path / "ab3_keys", seed=0).run(_check_keys)
    assert res.status == "pass", res.failure

    # Adversarial raw set of _FnAwaitable wrapping closures whose CPython set order is non-sorted.
    def _adv_closure_as_completed() -> None:
        def _pick_out_of_order(pool: list[Any]) -> tuple[Any, ...]:
            for i in range(len(pool)):
                for j in range(i + 1, len(pool)):
                    cand = (pool[i], pool[j])
                    if _orig.orig_builtins_list(_orig.orig_builtins_set(cand)) == [
                        pool[j],
                        pool[i],
                    ]:
                        return cand
            for size in range(3, len(pool) + 1):
                cand_n = tuple(pool[:size])
                if _orig.orig_builtins_list(_orig.orig_builtins_set(cand_n)) != list(cand_n):
                    return cand_n
            raise AssertionError("Could not find out-of-order awaitable set")

        async def _main() -> None:
            pool = [_FnAwaitable(_make_closure(i)) for i in range(16)]
            adv_items = _pick_out_of_order(pool)
            raw_set = _orig.orig_builtins_set(adv_items)
            assert _orig.orig_builtins_list(raw_set) != list(adv_items)
            got = [await aw for aw in asyncio.as_completed(raw_set)]
            assert got == sorted(got)

        asyncio.run(_main())

    adv_res = _session(tmp_path / "ab3_adv", seed=1).run(_adv_closure_as_completed)
    assert adv_res.status == "pass", adv_res.failure


# ---------------------------------------------------------------------------
# AB-PY-04: Instrument asyncio.eager_task_factory & create_eager_task_factory
# ---------------------------------------------------------------------------


@pytest.mark.skipif(
    not hasattr(asyncio, "eager_task_factory"),
    reason="asyncio.eager_task_factory requires Python 3.12+",
)
def test_ab_py_04_eager_task_factory_instrumented_and_deterministic_names(
    tmp_path: Path,
) -> None:
    alias_mod = types.ModuleType("_rewind_ab_py_04_eager_alias")
    alias_mod.eager_task_factory = _orig.orig_asyncio_eager_task_factory  # type: ignore[attr-defined]
    alias_mod.create_eager_task_factory = _orig.orig_asyncio_create_eager_task_factory  # type: ignore[attr-defined]
    sys.modules[alias_mod.__name__] = alias_mod

    # Also test a factory constructed BEFORE install_patches() via orig create_eager_task_factory!
    patch.uninstall_patches()
    prepatch_std_eager = _orig.orig_asyncio_create_eager_task_factory(_orig.orig_asyncio_Task)  # type: ignore[misc]

    class PrePatchCustomTask(_orig.orig_asyncio_Task):  # type: ignore[misc]
        pass

    try:
        def _make_eager_prog(mode: str, dest: dict[str, Any]) -> Any:
            def _prog() -> None:
                async def _eager_immediate(tag: str) -> tuple[str, str, bool]:
                    t = asyncio.current_task()
                    assert t is not None
                    # Must ALREADY have deterministic per-session Task-<n> name before any await!
                    name_at_start = t.get_name()
                    is_rewind_sub = isinstance(t, patch._RewindAsyncioTask)
                    return tag, name_at_start, is_rewind_sub

                async def _eager_suspending(tag: str) -> tuple[str, str]:
                    t = asyncio.current_task()
                    assert t is not None
                    name_before = t.get_name()
                    await asyncio.sleep(0)
                    assert t.get_name() == name_before
                    return tag, name_before

                async def _main() -> None:
                    loop = asyncio.get_running_loop()
                    if mode == "builtin":
                        loop.set_task_factory(asyncio.eager_task_factory)
                    elif mode == "rebound_alias":
                        loop.set_task_factory(alias_mod.eager_task_factory)  # type: ignore[attr-defined]
                    elif mode == "create_std":
                        loop.set_task_factory(asyncio.create_eager_task_factory(asyncio.Task))
                    elif mode == "prepatch_std":
                        loop.set_task_factory(prepatch_std_eager)
                    elif mode == "create_prepatch_custom":
                        loop.set_task_factory(
                            asyncio.create_eager_task_factory(PrePatchCustomTask)
                        )
                    else:
                        raise AssertionError(mode)

                    main_t = asyncio.current_task()
                    assert main_t is not None
                    t1 = asyncio.create_task(_eager_immediate("imm1"))
                    assert t1.done()
                    t2 = loop.create_task(_eager_suspending("susp2"))
                    t3 = asyncio.create_task(_eager_immediate("explicit3"), name="my-eager")
                    dest["t3_after"] = t3.get_name()
                    t4 = asyncio.create_task(_eager_immediate("imm4"))
                    dest["main"] = main_t.get_name()
                    dest["results"] = await asyncio.gather(t1, t2, t3, t4)

                asyncio.run(_main())

            return _prog

        for mode in ("builtin", "rebound_alias", "create_std", "prepatch_std", "create_prepatch_custom"):
            out_rec: dict[str, Any] = {}
            out_rep: dict[str, Any] = {}
            rec_dir = tmp_path / f"ab4_{mode}_rec"
            rec = _session(rec_dir, seed=1).run(_make_eager_prog(mode, out_rec))
            assert rec.status == "pass", (mode, rec.failure)

            # Bump CPython's unpatched _task_name_counter between record and replay.
            patch.uninstall_patches()

            async def _bump() -> None:
                for _ in range(17):
                    await asyncio.create_task(asyncio.sleep(0))

            asyncio.run(_bump())

            rep = _replay(
                tmp_path / f"ab4_{mode}_rep", rec_dir, _make_eager_prog(mode, out_rep), seed=1
            )
            assert rep.status == "pass", (mode, rep.failure)
            assert rep.event_hash == rec.event_hash
            assert out_rep == out_rec
            assert out_rec["main"] == "Task-1"
            assert out_rec["t3_after"] == "my-eager"
            r1, r2, r3, r4 = out_rec["results"]
            assert r1[1] == "Task-2"
            assert r2[1] == "Task-3"
            assert r3[1] == "Task-4"
            assert r4[1] == "Task-5"
            if mode != "create_prepatch_custom":
                assert r1[2] is True and r4[2] is True

        # Verify clean uninstall restores eager_task_factory & create_eager_task_factory and alias.
        patch.uninstall_patches()
        assert asyncio.eager_task_factory is _orig.orig_asyncio_eager_task_factory
        assert asyncio.tasks.eager_task_factory is _orig.orig_asyncio_tasks_eager_task_factory
        assert asyncio.create_eager_task_factory is _orig.orig_asyncio_create_eager_task_factory
        assert alias_mod.eager_task_factory is _orig.orig_asyncio_eager_task_factory  # type: ignore[attr-defined]
        assert alias_mod.create_eager_task_factory is _orig.orig_asyncio_create_eager_task_factory  # type: ignore[attr-defined]
    finally:
        sys.modules.pop(alias_mod.__name__, None)


# ---------------------------------------------------------------------------
# AB-PY-05: Large integers (>4300 digits) never raise ValueError in descriptors
# ---------------------------------------------------------------------------


def test_ab_py_05_large_integers_safe_in_descriptors_and_keys(tmp_path: Path) -> None:
    huge_a = 10**4500
    huge_b = 10**4500 + 1
    huge_neg = -(10**4500)

    class Box:
        def __init__(self, n: int) -> None:
            self.n = n

        def run(self) -> None:
            return None

    # Confirm stdlib repr() actually refuses huge_a under default Python limits.
    with pytest.raises(ValueError):
        repr(huge_a)

    descs: dict[str, str] = {}

    def _check_descriptors() -> None:
        sched = scheduler.get_active_scheduler()
        assert sched is not None
        assert sched._describe_asyncio_arg_locked(huge_a) != sched._describe_asyncio_arg_locked(huge_b)
        with sched._sched_lock:
            descs["arg_a"] = sched._describe_asyncio_arg_locked(huge_a)
            descs["arg_b"] = sched._describe_asyncio_arg_locked(huge_b)
            descs["arg_neg"] = sched._describe_asyncio_arg_locked(huge_neg)
            descs["box_a"] = sched._describe_asyncio_callback_locked(None, Box(huge_a).run)
            descs["box_b"] = sched._describe_asyncio_callback_locked(None, Box(huge_b).run)
            descs["lam_a"] = sched._describe_asyncio_callback_locked(None, lambda: 10**4500)
            descs["lam_b"] = sched._describe_asyncio_callback_locked(None, lambda: 10**4501)
            descs["partial_a"] = sched._describe_asyncio_callback_locked(
                None, functools.partial(lambda **kw: None, **{str(1): huge_a})
            )
            descs["partial_b"] = sched._describe_asyncio_callback_locked(
                None, functools.partial(lambda **kw: None, **{str(1): huge_b})
            )
        assert len({descs["arg_a"], descs["arg_b"], descs["arg_neg"]}) == 3
        assert descs["box_a"] != descs["box_b"]
        assert descs["lam_a"] != descs["lam_b"]
        assert descs["partial_a"] != descs["partial_b"]
        assert scheduler._safe_repr(huge_a) != scheduler._safe_repr(huge_b)

        k_neg = patch._deterministic_awaitable_value_key(huge_neg, sched, {})
        k_small = patch._deterministic_awaitable_value_key(42, sched, {})
        k_a = patch._deterministic_awaitable_value_key(huge_a, sched, {})
        k_b = patch._deterministic_awaitable_value_key(huge_b, sched, {})
        assert k_neg < k_small < k_a
        assert k_neg < k_small < k_b
        assert len({k_neg, k_small, k_a, k_b}) == 4
        assert sorted(
            [huge_b, huge_a],
            key=lambda v: patch._deterministic_awaitable_value_key(v, sched, {}),
        ) == sorted(
            [huge_a, huge_b],
            key=lambda v: patch._deterministic_awaitable_value_key(v, sched, {}),
        )

    key_res = _session(tmp_path / "ab5_unit", seed=0).run(_check_descriptors)
    assert key_res.status == "pass", key_res.failure

    # End-to-end asyncio call_soon / call_later with huge ints & divergence on huge_a vs huge_b.
    def _make_prog(val: int) -> Any:
        def _prog() -> None:
            async def _main() -> None:
                loop = asyncio.get_running_loop()
                seen: list[int] = []
                loop.call_soon(seen.append, val)
                loop.call_later(0.01, Box(val).run)
                await asyncio.sleep(0.02)
                assert seen == [val]

            asyncio.run(_main())

        return _prog

    rec_dir = tmp_path / "ab5_rec"
    rec = _session(rec_dir, seed=0).run(_make_prog(huge_a))
    assert rec.status == "pass", rec.failure

    exact = _replay(tmp_path / "ab5_exact", rec_dir, _make_prog(huge_a), seed=0)
    assert exact.status == "pass", exact.failure
    assert exact.event_hash == rec.event_hash

    div = _replay(tmp_path / "ab5_div", rec_dir, _make_prog(huge_b), seed=0)
    assert div.status == "divergence", div
    assert div.failure is not None and div.failure.kind == "divergence"


# ---------------------------------------------------------------------------
# AB-PY-06: Track event loops with _rewind_task_factory via weakrefs & restore
# ---------------------------------------------------------------------------


def test_ab_py_06_task_factory_weakref_tracked_and_restored_on_uninstall() -> None:
    patch.uninstall_patches()
    patch.install_patches()

    def custom_factory(loop: Any, coro: Any, **kwargs: Any) -> Any:
        return asyncio.Task(coro, loop=loop, **kwargs)

    def replacement_factory(loop: Any, coro: Any, **kwargs: Any) -> Any:
        return asyncio.Task(coro, loop=loop, **kwargs)

    loop1 = asyncio.new_event_loop()
    loop2 = asyncio.new_event_loop()
    loop3 = asyncio.new_event_loop()
    ephemeral_loop = asyncio.new_event_loop()
    ephemeral_ref = weakref.ref(ephemeral_loop)
    try:
        loop1.set_task_factory(custom_factory)
        wrapped = loop1.get_task_factory()
        assert wrapped is not custom_factory
        assert getattr(wrapped, "_rewind_wrapped_task_factory", False) is True

        # loop2 has wrapper installed, then user replaces it directly bypassing set_task_factory.
        loop2.set_task_factory(custom_factory)
        loop2._task_factory = replacement_factory  # type: ignore[attr-defined]

        # loop3 has wrapper installed, then cleared with None.
        loop3.set_task_factory(custom_factory)
        loop3.set_task_factory(None)

        # Dead loop with wrapper installed must be GC'd cleanly without strong-ref leak.
        ephemeral_loop.set_task_factory(custom_factory)
        ephemeral_loop.close()
        del ephemeral_loop
        gc.collect()
        assert ephemeral_ref() is None

        patch.uninstall_patches()
        assert loop1.get_task_factory() is custom_factory
        assert loop2.get_task_factory() is replacement_factory
        assert loop3.get_task_factory() is None
    finally:
        patch.uninstall_patches()
        for lp in (loop1, loop2, loop3):
            if not lp.is_closed():
                lp.close()


# ---------------------------------------------------------------------------
# AB-PY-07: pytest_plugin tracks plugin-owned patches & releases in unconfigure
# ---------------------------------------------------------------------------


def _dummy_pytest_config(tmp_path: Path, opts: dict[str, Any] | None = None) -> Any:
    options = {
        "--rewind": False,
        "--rewind-always-on": False,
        "--rewind-clock-epoch-preset": None,
        "--rewind-pct-horizon": None,
        "--rewind-step-cost-ns": None,
        "--rewind-sleep-jitter-pct": None,
        "--rewind-seed": None,
    }
    for p in pytest_plugin._PATCH_TRIGGER_PREFIXES:
        options.setdefault(p, False)
    for p in pytest_plugin._SOTA_CLI_OPTIONS:
        options.setdefault(p, False)
    if opts:
        options.update(opts)
    return SimpleNamespace(
        rootpath=tmp_path,
        addinivalue_line=lambda *_a, **_kw: None,
        getoption=lambda key, default=None: options.get(key, default),
    )


def test_ab_py_07_pytest_plugin_releases_owned_patches_and_preserves_external(
    tmp_path: Path,
) -> None:
    patch.uninstall_patches()
    assert not patch.is_patched()

    # 1. Activated in pytest_load_initial_conftests -> released in pytest_unconfigure.
    cfg1 = _dummy_pytest_config(tmp_path, {"--rewind": True})
    pytest_plugin.pytest_load_initial_conftests(cfg1, None, ["--rewind"])  # type: ignore[arg-type]
    assert patch.is_patched()
    pytest_plugin.pytest_configure(cfg1)  # type: ignore[arg-type]
    assert patch.is_patched()
    pytest_plugin.pytest_unconfigure(cfg1)  # type: ignore[arg-type]
    assert not patch.is_patched()

    # 2. Activated only in pytest_configure (e.g. addopts) -> released in pytest_unconfigure.
    cfg2 = _dummy_pytest_config(tmp_path, {"--rewind-detect-races": True})
    pytest_plugin.pytest_load_initial_conftests(cfg2, None, [])  # type: ignore[arg-type]
    assert not patch.is_patched()
    pytest_plugin.pytest_configure(cfg2)  # type: ignore[arg-type]
    assert patch.is_patched()
    pytest_plugin.pytest_unconfigure(cfg2)  # type: ignore[arg-type]
    assert not patch.is_patched()

    # 3. Activated in early hook, then UsageError raised in pytest_configure -> still released!
    cfg3_early = _dummy_pytest_config(tmp_path, {"--rewind": True})
    cfg3 = _dummy_pytest_config(tmp_path, {"--rewind": True, "--rewind-pct-horizon": 0})
    pytest_plugin.pytest_load_initial_conftests(cfg3_early, None, ["--rewind"])  # type: ignore[arg-type]
    assert patch.is_patched()
    with pytest.raises(pytest.UsageError):
        pytest_plugin.pytest_configure(cfg3)  # type: ignore[arg-type]
    pytest_plugin.pytest_unconfigure(cfg3)  # type: ignore[arg-type]
    assert not patch.is_patched()

    # 4. Externally installed instrumentation BEFORE pytest hooks must be preserved on unconfigure!
    patch.install_patches()
    try:
        cfg_ext = _dummy_pytest_config(tmp_path, {"--rewind": True})
        pytest_plugin.pytest_load_initial_conftests(cfg_ext, None, ["--rewind"])  # type: ignore[arg-type]
        pytest_plugin.pytest_configure(cfg_ext)  # type: ignore[arg-type]
        assert patch.is_patched()
        pytest_plugin.pytest_unconfigure(cfg_ext)  # type: ignore[arg-type]
        assert patch.is_patched()
    finally:
        patch.uninstall_patches()


# ---------------------------------------------------------------------------
# AB-PY-08: fork_server & worker resolve relative configPath and run paths
# ---------------------------------------------------------------------------


def test_ab_py_08_fork_server_and_worker_resolve_server_relative_paths_across_project_root(
    tmp_path: Path,
) -> None:
    server_cwd = tmp_path / "server_cwd"
    project_root = tmp_path / "project_root"
    server_cwd.mkdir()
    project_root.mkdir()

    _write_file(
        project_root,
        "tests/test_rel_proj.py",
        """
        from pathlib import Path
        def test_runs_in_project_root():
            assert Path("marker.txt").read_text(encoding="utf-8") == "inside-project-root"
        """,
    )
    _write_file(project_root, "marker.txt", "inside-project-root")

    # Config file and relative runDir live under server_cwd, NOT project_root.
    rel_cfg_path = Path("runs/run1/cfg.json")
    cfg_file = server_cwd / rel_cfg_path
    cfg_file.parent.mkdir(parents=True, exist_ok=True)
    cfg_file.write_text(
        json.dumps(
            {
                "runId": "rel-run-1",
                "runDir": "runs/run1",
                "mode": "run",
                "strategy": "pct",
                "seed": 1,
                "target": "tests/test_rel_proj.py::test_runs_in_project_root",
                "targetKind": "pytest",
                "projectRoot": str(project_root),
                "probeOutcomePath": "slots.bin",
                "probeOutcomeSlot": 0,
            }
        ),
        encoding="utf-8",
    )

    # 1. Subprocess fallback via fork_server CLI with cwd=server_cwd and --no-fork.
    req = {"type": "run", "configPath": str(rel_cfg_path)}
    proc = subprocess.run(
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
        input=json.dumps(req) + '\n{"op":"shutdown"}\n',
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert proc.returncode == 0, proc.stdout + proc.stderr
    lines = [json.loads(ln) for ln in proc.stdout.splitlines() if ln.strip()]
    assert len(lines) == 2
    run_resp, shutdown_resp = lines
    assert shutdown_resp["type"] == "shutdown"
    assert run_resp["mode"] == "subprocess_fallback"
    assert run_resp["status"] == "pass", run_resp
    assert (server_cwd / "runs/run1/.worker_result.json").is_file()
    assert (server_cwd / "slots.bin").is_file()
    assert protocol.read_probe_outcome(server_cwd / "slots.bin", slot_index=0).status == "pass"
    assert not (project_root / "runs").exists()
    assert not (project_root / "slots.bin").exists()

    # 2. fork_at_step fallback with relative configPath, probeOutcomePath, and probe runDir.
    fork_req = {
        "op": "fork_at_step",
        "configPath": str(rel_cfg_path),
        "checkpointStep": 0,
        "probeOutcomePath": "fork_slots.bin",
        "probes": [{"seed": 2, "runDir": "runs/probe0", "probeOutcomeSlot": 0}],
    }
    proc_fork = subprocess.run(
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
        input=json.dumps(fork_req) + '\n{"op":"shutdown"}\n',
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert proc_fork.returncode == 0, proc_fork.stdout + proc_fork.stderr
    fork_lines = [json.loads(ln) for ln in proc_fork.stdout.splitlines() if ln.strip()]
    assert fork_lines[0]["ok"] is True
    assert fork_lines[0]["probes"][0]["status"] == "pass", fork_lines[0]
    assert (server_cwd / "runs/probe0/.worker_result.json").is_file()
    assert (server_cwd / "fork_slots.bin").is_file()
    assert not (project_root / "runs").exists()

    # 3. Direct worker invocation with cwd=server_cwd, relative REWIND_CONFIG & relative runDir.
    rel_cfg2 = Path("runs/direct/cfg.json")
    (server_cwd / rel_cfg2).parent.mkdir(parents=True, exist_ok=True)
    (server_cwd / rel_cfg2).write_text(
        json.dumps(
            {
                "runId": "direct-rel",
                "runDir": "runs/direct",
                "mode": "run",
                "strategy": "pct",
                "seed": 1,
                "target": "tests/test_rel_proj.py::test_runs_in_project_root",
                "targetKind": "pytest",
                "projectRoot": str(project_root),
            }
        ),
        encoding="utf-8",
    )
    proc_worker = subprocess.run(
        [sys.executable, "-m", "rewindpy.worker"],
        cwd=str(server_cwd),
        env=_subprocess_env({"REWIND_CONFIG": str(rel_cfg2)}),
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert proc_worker.returncode == 0, proc_worker.stdout + proc_worker.stderr
    direct_res = json.loads((server_cwd / "runs/direct/.worker_result.json").read_text(encoding="utf-8"))
    assert direct_res["status"] == "pass", direct_res
    assert not (project_root / "runs").exists()

    # 4. Direct _execute_subprocess exports absolute REWIND_CONFIG even if passed relative cfg_path.
    captured_env: dict[str, str] = {}
    orig_popen = _orig.orig_Popen

    class _FakeProc:
        pid = 99999

        def wait(self) -> int:
            res = protocol.WorkerResult(
                status="pass",
                exit_code=0,
                steps=1,
                virtual_time_ns=0,
                event_count=1,
                event_hash="sha256:" + "0" * 64,
            )
            protocol.write_worker_result(server_cwd / "runs/direct/.worker_result.json", res)
            return 0

    def _fake_popen(cmd: Any, env: dict[str, str] | None = None, **kwargs: Any) -> Any:
        if env is not None:
            captured_env.update(env)
        return _FakeProc()

    prev_cwd = os.getcwd()
    os.chdir(server_cwd)
    try:
        cfg_obj = protocol.read_worker_config(rel_cfg2)
        _orig.orig_Popen = _fake_popen  # type: ignore[assignment]
        resp = fork_server._execute_subprocess(rel_cfg2, cfg_obj, {}, project_root)
    finally:
        _orig.orig_Popen = orig_popen
        os.chdir(prev_cwd)

    assert resp["status"] == "pass"
    assert Path(captured_env["REWIND_CONFIG"]).is_absolute()
    assert Path(captured_env["REWIND_CONFIG"]) == (server_cwd / rel_cfg2).resolve()
    assert Path(captured_env["REWIND_SERVER_CWD"]) == server_cwd.resolve()

    # 5. Fork-capable fork_server (os.fork) with relative configPath, parentSchedulePath & parentEventsPath.
    if hasattr(os, "fork"):
        rel_cfg_replay = Path("runs/replay1/cfg.json")
        (server_cwd / rel_cfg_replay).parent.mkdir(parents=True, exist_ok=True)
        (server_cwd / rel_cfg_replay).write_text(
            json.dumps(
                {
                    "runId": "rel-replay-1",
                    "runDir": "runs/replay1",
                    "mode": "replay",
                    "strategy": "pct",
                    "seed": 1,
                    "parentSchedulePath": "runs/run1/schedule.bin",
                    "parentEventsPath": "runs/run1/events.jsonl",
                    "target": "tests/test_rel_proj.py::test_runs_in_project_root",
                    "targetKind": "pytest",
                    "projectRoot": str(project_root),
                }
            ),
            encoding="utf-8",
        )
        proc_fork_srv = subprocess.run(
            [
                sys.executable,
                "-m",
                "rewindpy.fork_server",
                "--project-root",
                str(project_root),
            ],
            cwd=str(server_cwd),
            env=_subprocess_env(),
            input=json.dumps({"type": "run", "configPath": str(rel_cfg_replay)})
            + '\n{"op":"shutdown"}\n',
            capture_output=True,
            text=True,
            timeout=30,
        )
        assert proc_fork_srv.returncode == 0, proc_fork_srv.stdout + proc_fork_srv.stderr
        srv_lines = [json.loads(ln) for ln in proc_fork_srv.stdout.splitlines() if ln.strip()]
        assert len(srv_lines) == 2
        assert srv_lines[1]["type"] == "shutdown"
        assert srv_lines[0]["status"] == "pass", srv_lines[0]
        assert (server_cwd / "runs/replay1/.worker_result.json").is_file()
        assert not (project_root / "runs").exists()
