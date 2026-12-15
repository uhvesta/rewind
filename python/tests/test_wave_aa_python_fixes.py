"""Regression tests for Wave AA Carbon review findings AA-PY-01 through AA-PY-05."""

from __future__ import annotations

import asyncio
import asyncio.locks
import asyncio.queues
import asyncio.tasks
import concurrent.futures
import functools
import json
import os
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


def _read_events(run_dir: Path) -> list[dict[str, Any]]:
    lines = (run_dir / "events.jsonl").read_text(encoding="utf-8").splitlines()
    return [json.loads(line) for line in lines if line.strip()]


# ---------------------------------------------------------------------------
# AA-PY-01: asyncio.as_completed() deterministic ordering (bytearray / memoryview)
# ---------------------------------------------------------------------------


class _BufferAwaitable:
    def __init__(self, buf: Any) -> None:
        self.buf = buf

    def __await__(self) -> Any:
        async def _inner() -> bytes:
            await asyncio.sleep(0)
            if isinstance(self.buf, memoryview):
                return self.buf.tobytes()
            return bytes(self.buf)

        return _inner().__await__()


class _SlotBufferAwaitable:
    __slots__ = ("buf",)

    def __init__(self, buf: Any) -> None:
        self.buf = buf

    def __await__(self) -> Any:
        async def _inner() -> bytes:
            await asyncio.sleep(0)
            if isinstance(self.buf, memoryview):
                return self.buf.tobytes()
            return bytes(self.buf)

        return _inner().__await__()


def test_aa_py_01_awaitable_value_key_bytearray_and_memoryview(tmp_path: Path) -> None:
    def _check_keys() -> None:
        sched = scheduler.get_active_scheduler()
        assert sched is not None

        ba_a = bytearray(b"alpha")
        ba_b = bytearray(b"beta")
        mv_a = memoryview(b"alpha")
        mv_b = memoryview(b"beta")
        mv_slice_1 = memoryview(b"abcdef")[1:3]
        mv_slice_2 = memoryview(b"abcdef")[2:4]
        mv_cast_b = memoryview(b"abcd").cast("B")
        mv_cast_h = memoryview(b"abcd").cast("H")
        mv_rel = memoryview(b"gone")
        mv_rel.release()

        k_bytes = patch._deterministic_awaitable_value_key(b"alpha", sched, {})
        k_ba_a = patch._deterministic_awaitable_value_key(ba_a, sched, {})
        k_ba_b = patch._deterministic_awaitable_value_key(ba_b, sched, {})
        k_mv_a = patch._deterministic_awaitable_value_key(mv_a, sched, {})
        k_mv_b = patch._deterministic_awaitable_value_key(mv_b, sched, {})
        k_mv_s1 = patch._deterministic_awaitable_value_key(mv_slice_1, sched, {})
        k_mv_s2 = patch._deterministic_awaitable_value_key(mv_slice_2, sched, {})
        k_mv_cb = patch._deterministic_awaitable_value_key(mv_cast_b, sched, {})
        k_mv_ch = patch._deterministic_awaitable_value_key(mv_cast_h, sched, {})
        k_mv_rel = patch._deterministic_awaitable_value_key(mv_rel, sched, {})

        assert k_ba_a < k_ba_b
        assert k_mv_a < k_mv_b
        assert k_mv_s1 < k_mv_s2
        assert k_mv_cb != k_mv_ch
        assert len({k_bytes, k_ba_a, k_mv_a}) == 3
        # All tag-5 keys remain mutually comparable even with a released memoryview.
        ordered = sorted([k_mv_rel, k_mv_b, k_bytes, k_ba_b, k_ba_a, k_mv_a])
        assert len(ordered) == 6

    res = _session(tmp_path / "aa1_keys", seed=0).run(_check_keys)
    assert res.status == "pass", res.failure


def test_aa_py_01_as_completed_bytearray_memoryview_adversarial_and_cross_proc(
    tmp_path: Path,
) -> None:
    def _make_det_prog(out: dict[str, Any]) -> Any:
        def _prog() -> None:
            async def _worker_ba(buf: bytearray) -> tuple[str, bytes]:
                await asyncio.sleep(0)
                sched = scheduler.get_active_scheduler()
                t = asyncio.current_task()
                assert sched is not None and t is not None
                return sched.get_asyncio_task_label(t), bytes(buf)

            async def _worker_mv(buf: memoryview) -> tuple[str, bytes]:
                await asyncio.sleep(0)
                sched = scheduler.get_active_scheduler()
                t = asyncio.current_task()
                assert sched is not None and t is not None
                return sched.get_asyncio_task_label(t), buf.tobytes()

            async def _main() -> None:
                raw_ba_set = _orig.orig_builtins_set(
                    _worker_ba(bytearray(tag)) for tag in (b"ba-02", b"ba-00", b"ba-01")
                )
                ba_res = [await fut for fut in asyncio.as_completed(raw_ba_set)]

                raw_mv_set = _orig.orig_builtins_set(
                    _worker_mv(memoryview(tag)) for tag in (b"mv-02", b"mv-00", b"mv-01")
                )
                mv_res = [await t async for t in asyncio.as_completed(raw_mv_set)]

                # Custom __dict__ and __slots__ awaitables holding bytearray / memoryview.
                obj_set = _orig.orig_builtins_set(
                    _BufferAwaitable(bytearray(s)) for s in (b"z", b"a", b"m")
                )
                obj_res = [await c for c in asyncio.as_completed(obj_set)]

                slot_set = _orig.orig_builtins_set(
                    _SlotBufferAwaitable(memoryview(s)) for s in (b"z", b"a", b"m")
                )
                slot_res = [await c async for c in asyncio.as_completed(slot_set)]

                out["ba"] = ba_res
                out["mv"] = mv_res
                out["obj"] = obj_res
                out["slot"] = slot_res

            asyncio.run(_main())

        return _prog

    out_rec: dict[str, Any] = {}
    out_rep: dict[str, Any] = {}
    rec_dir = tmp_path / "aa1_rec"
    rec = _session(rec_dir, seed=2).run(_make_det_prog(out_rec))
    assert rec.status == "pass", rec.failure
    assert [v for _, v in out_rec["ba"]] == [b"ba-00", b"ba-01", b"ba-02"]
    assert [v for _, v in out_rec["mv"]] == [b"mv-00", b"mv-01", b"mv-02"]
    assert out_rec["obj"] == [b"a", b"m", b"z"]
    assert out_rec["slot"] == [b"a", b"m", b"z"]

    rep = _replay(tmp_path / "aa1_rep", rec_dir, _make_det_prog(out_rep), seed=2)
    assert rep.status == "pass", rep.failure
    assert rep.event_hash == rec.event_hash
    assert out_rep == out_rec

    # Adversarial raw-set test: pick two coroutines whose raw CPython set order is reversed.
    def _adv_raw_prog() -> None:
        async def _worker_ba(buf: bytearray) -> bytes:
            await asyncio.sleep(0)
            return bytes(buf)

        async def _worker_mv(buf: memoryview) -> bytes:
            await asyncio.sleep(0)
            return buf.tobytes()

        async def _main() -> None:
            ba_pool = [_worker_ba(bytearray(f"ba-{i:02d}".encode())) for i in range(16)]
            adv_ba = next(
                (
                    (ba_pool[i], ba_pool[j])
                    for i in range(len(ba_pool))
                    for j in range(i + 1, len(ba_pool))
                    if _orig.orig_builtins_list(
                        _orig.orig_builtins_set((ba_pool[i], ba_pool[j]))
                    )
                    == [ba_pool[j], ba_pool[i]]
                ),
                None,
            )
            assert adv_ba is not None
            for c in ba_pool:
                if c not in adv_ba:
                    c.close()
            raw_ba_set = _orig.orig_builtins_set((adv_ba[1], adv_ba[0]))
            ba_got = [await fut for fut in asyncio.as_completed(raw_ba_set)]
            assert ba_got == sorted(ba_got)

            mv_pool = [_worker_mv(memoryview(f"mv-{i:02d}".encode())) for i in range(16)]
            adv_mv = next(
                (
                    (mv_pool[i], mv_pool[j])
                    for i in range(len(mv_pool))
                    for j in range(i + 1, len(mv_pool))
                    if _orig.orig_builtins_list(
                        _orig.orig_builtins_set((mv_pool[i], mv_pool[j]))
                    )
                    == [mv_pool[j], mv_pool[i]]
                ),
                None,
            )
            assert adv_mv is not None
            for c in mv_pool:
                if c not in adv_mv:
                    c.close()
            raw_mv_set = _orig.orig_builtins_set((adv_mv[1], adv_mv[0]))
            mv_got = [await fut async for fut in asyncio.as_completed(raw_mv_set)]
            assert mv_got == sorted(mv_got)

        asyncio.run(_main())

    adv_res = _session(tmp_path / "aa1_adv_raw", seed=0).run(_adv_raw_prog)
    assert adv_res.status == "pass", adv_res.failure

    # Cross-process determinism under distinct PYTHONHASHSEED + heap padding.
    script = _write_file(
        tmp_path,
        "aa1_cross_proc.py",
        """
        import asyncio
        import json
        import sys
        from pathlib import Path
        from rewindpy import _orig, runtime, scheduler

        run_dir = Path(sys.argv[1])
        pad_n = int(sys.argv[2])
        _pad = [bytearray(32) for _ in range(pad_n)]
        out = {}

        def prog():
            async def worker(buf):
                await asyncio.sleep(0)
                sched = scheduler.get_active_scheduler()
                t = asyncio.current_task()
                val = buf.tobytes() if isinstance(buf, memoryview) else bytes(buf)
                return sched.get_asyncio_task_label(t), val.decode()

            async def main():
                ba_set = _orig.orig_builtins_set(
                    worker(bytearray(tag.encode())) for tag in ("d", "a", "c", "b")
                )
                mv_set = _orig.orig_builtins_set(
                    worker(memoryview(tag.encode())) for tag in ("w", "u", "x", "v")
                )
                out["ba"] = [await c for c in asyncio.as_completed(ba_set)]
                out["mv"] = [await c async for c in asyncio.as_completed(mv_set)]

            asyncio.run(main())

        res = runtime.RewindSession(
            run_dir=run_dir,
            mode="run",
            strategy="pct",
            seed=4,
            include_paths=[Path(__file__).parent],
            project_root=Path(__file__).parent,
            unmanaged_block_ms=0,
        ).run(prog)
        assert res.status == "pass", res.failure
        print(json.dumps({"out": out, "event_hash": res.event_hash}))
        """,
    )
    proc_results = []
    for idx, (hashseed, pad) in enumerate([("7", "5"), ("987654", "73")]):
        proc = subprocess.run(
            [sys.executable, str(script), str(tmp_path / f"sub_aa1_{idx}"), pad],
            cwd=str(tmp_path),
            env=_subprocess_env({"PYTHONHASHSEED": hashseed}),
            capture_output=True,
            text=True,
            timeout=20,
        )
        assert proc.returncode == 0, proc.stdout + proc.stderr
        proc_results.append(json.loads(proc.stdout.strip().splitlines()[-1]))
    assert proc_results[0]["out"]["ba"] == proc_results[1]["out"]["ba"]
    assert [v for _, v in proc_results[0]["out"]["ba"]] == ["a", "b", "c", "d"]
    assert proc_results[0]["out"]["mv"] == proc_results[1]["out"]["mv"]
    assert [v for _, v in proc_results[0]["out"]["mv"]] == ["u", "v", "w", "x"]
    assert proc_results[0]["event_hash"] == proc_results[1]["event_hash"]


# ---------------------------------------------------------------------------
# AA-PY-02: Replay rejects reversed callbacks with different captures/defaults
# ---------------------------------------------------------------------------


def test_aa_py_02_replay_rejects_reversed_defaults_kwdefaults_and_closures(
    tmp_path: Path,
) -> None:
    def _make_prog(v1: Any, v2: Any, *, kind: str, use_call_at: bool = False) -> Any:
        def _prog() -> None:
            async def _main() -> None:
                loop = asyncio.get_running_loop()
                out: list[Any] = []
                if kind == "lambda_default":
                    cbs = [lambda x=v: out.append(x) for v in (v1, v2)]
                elif kind == "kwdefaults":
                    def _make_kw(val: Any) -> Any:
                        def _cb(*, k: Any = val) -> None:
                            out.append(k)

                        return _cb

                    cbs = [_make_kw(v1), _make_kw(v2)]
                elif kind == "closure":
                    def _make_cl(val: Any) -> Any:
                        def _cb() -> None:
                            out.append(val)

                        return _cb

                    cbs = [_make_cl(v1), _make_cl(v2)]
                elif kind == "closure_partial":
                    def _make_cl_p(val: Any) -> Any:
                        def _cb(tag: str) -> None:
                            out.append((val, tag))

                        return functools.partial(_cb, "ok")

                    cbs = [_make_cl_p(v1), _make_cl_p(v2)]
                elif kind == "closure_as_arg":
                    def _make_inner(val: Any) -> Any:
                        return lambda: val

                    def _runner(fn: Any) -> None:
                        out.append(fn())

                    cbs = [
                        functools.partial(_runner, _make_inner(v1)),
                        functools.partial(_runner, _make_inner(v2)),
                    ]
                elif kind == "tail_defaults":
                    # 8 default args differing only in the 8th (tail SHA-256 digest).
                    def _make_tail(tail_v: Any) -> Any:
                        def _cb(
                            a: int = 1,
                            b: int = 2,
                            c: int = 3,
                            d: int = 4,
                            e: int = 5,
                            f: int = 6,
                            g: int = 7,
                            h: Any = tail_v,
                        ) -> None:
                            out.append((a, h))

                        return _cb

                    cbs = [_make_tail(v1), _make_tail(v2)]
                else:
                    raise AssertionError(kind)

                if use_call_at:
                    now = loop.time()
                    loop.call_at(now + 0.01, cbs[0])
                    loop.call_at(now + 0.02, cbs[1])
                    await asyncio.sleep(0.03)
                else:
                    loop.call_soon(cbs[0])
                    loop.call_soon(cbs[1])
                    await asyncio.sleep(0)
                assert len(out) == 2

            asyncio.run(_main())

        return _prog

    cases = [
        ("lambda_default_soon", "lambda_default", False, 1, 2),
        ("lambda_default_at", "lambda_default", True, 1, 2),
        ("kwdefaults_soon", "kwdefaults", False, "alpha", "beta"),
        ("kwdefaults_at", "kwdefaults", True, "alpha", "beta"),
        ("closure_soon", "closure", False, {"k": 1}, {"k": 2}),
        ("closure_at", "closure", True, [1, 2], [3, 4]),
        ("closure_partial", "closure_partial", False, 10, 20),
        ("closure_as_arg", "closure_as_arg", False, "x", "y"),
        ("tail_defaults", "tail_defaults", False, "tail-a", "tail-b"),
    ]
    for name, kind, use_call_at, v1, v2 in cases:
        rec_dir = tmp_path / f"{name}_rec"
        rec = _session(rec_dir, seed=0).run(
            _make_prog(v1, v2, kind=kind, use_call_at=use_call_at)
        )
        assert rec.status == "pass", (name, rec.failure)

        exact = _replay(
            tmp_path / f"{name}_exact",
            rec_dir,
            _make_prog(v1, v2, kind=kind, use_call_at=use_call_at),
            seed=0,
        )
        assert exact.status == "pass", (name, exact.failure)
        assert exact.event_hash == rec.event_hash

        rev = _replay(
            tmp_path / f"{name}_rev",
            rec_dir,
            _make_prog(v2, v1, kind=kind, use_call_at=use_call_at),
            seed=0,
        )
        assert rev.status == "divergence", (name, rev)
        assert rev.failure is not None
        assert rev.failure.kind == "divergence"


def test_aa_py_02_cyclic_empty_and_bounded_closures(tmp_path: Path) -> None:
    def _check_descriptors() -> None:
        sched = scheduler.get_active_scheduler()
        assert sched is not None

        # Self-referential closure.
        def _make_self() -> Any:
            def _self_cb() -> Any:
                return _self_cb

            return _self_cb

        # Mutually recursive closures.
        def _make_mutual() -> tuple[Any, Any]:
            def _a() -> Any:
                return _b

            def _b() -> Any:
                return _a

            return _a, _b

        # Cyclic list captured via default argument.
        cyc_lst: list[Any] = []
        cyc_default_cb = lambda x=cyc_lst: x  # noqa: E731
        cyc_lst.append(cyc_default_cb)

        # Empty closure cell.
        def _make_empty_cell() -> Any:
            def _empty_cb() -> Any:
                return unbound_var  # type: ignore[name-defined]

            if False:
                unbound_var = 1  # pragma: no cover
            return _empty_cb

        # Deep closure chain (> 6 levels) & wide defaults (> 300).
        fn: Any = lambda: 0  # noqa: E731
        for i in range(8):
            prev = fn
            fn = lambda _i=i, _p=prev: _p()  # noqa: E731

        wide_sig = ", ".join(f"p{i}={i}" for i in range(300))
        wide_sig_other = ", ".join(f"p{i}={999 if i == 299 else i}" for i in range(300))
        ns: dict[str, Any] = {}
        exec(f"def _wide_fn({wide_sig}):\n    return p0\n", ns)
        exec(f"def _wide_fn_other({wide_sig_other}):\n    return p0\n", ns)
        wide_fn = ns["_wide_fn"]
        wide_fn_other = ns["_wide_fn_other"]

        self_cb = _make_self()
        mut_a, mut_b = _make_mutual()
        empty_cb = _make_empty_cell()

        with sched._sched_lock:
            d_self = sched._describe_asyncio_callback_locked(None, self_cb)
            d_mut_a = sched._describe_asyncio_callback_locked(None, mut_a)
            d_mut_b = sched._describe_asyncio_callback_locked(None, mut_b)
            d_cyc_def = sched._describe_asyncio_callback_locked(None, cyc_default_cb)
            d_empty = sched._describe_asyncio_callback_locked(None, empty_cb)
            d_deep = sched._describe_asyncio_callback_locked(None, fn)
            d_wide = sched._describe_asyncio_callback_locked(None, wide_fn)
            d_wide_other = sched._describe_asyncio_callback_locked(None, wide_fn_other)

        assert "<cycle:" in d_self
        assert "<cycle:" in d_mut_a
        assert "<cycle:" in d_mut_b
        assert "<cycle:" in d_cyc_def
        assert "<empty-cell>" in d_empty
        assert isinstance(d_deep, str) and len(d_deep) > 0
        assert "...+253:" in d_wide
        assert d_wide != d_wide_other

    res = _session(tmp_path / "aa2_cycles", seed=0).run(_check_descriptors)
    assert res.status == "pass", res.failure


# ---------------------------------------------------------------------------
# AA-PY-03: Replay distinguishes callbacks targeting different asyncio primitives
# ---------------------------------------------------------------------------


def test_aa_py_03_asyncio_primitives_distinguished_on_creation(tmp_path: Path) -> None:
    def _make_prim_prog(prim_kind: str, target_idx: int, *, via_closure: bool = False) -> Any:
        def _prog() -> None:
            async def _main() -> None:
                loop = asyncio.get_running_loop()
                if prim_kind == "event":
                    p1: Any = asyncio.Event()
                    p2: Any = asyncio.Event()
                    chosen = p1 if target_idx == 0 else p2
                    if via_closure:
                        loop.call_soon(lambda: chosen.set())
                    else:
                        loop.call_soon(chosen.set)
                elif prim_kind == "lock":
                    p1 = asyncio.Lock()
                    p2 = asyncio.Lock()
                    chosen = p1 if target_idx == 0 else p2
                    loop.call_soon(lambda: chosen.locked())
                elif prim_kind == "condition":
                    p1 = asyncio.Condition()
                    p2 = asyncio.Condition()
                    chosen = p1 if target_idx == 0 else p2
                    loop.call_soon(lambda: chosen.locked())
                elif prim_kind == "semaphore":
                    p1 = asyncio.Semaphore(1)
                    p2 = asyncio.BoundedSemaphore(1)
                    await p1.acquire()
                    await p2.acquire()
                    chosen = p1 if target_idx == 0 else p2
                    loop.call_soon(chosen.release)
                elif prim_kind == "queue":
                    p1 = asyncio.Queue()
                    p2 = asyncio.Queue()
                    chosen = p1 if target_idx == 0 else p2
                    loop.call_soon(chosen.put_nowait, 1)
                elif prim_kind == "queue_sub":
                    p1 = asyncio.LifoQueue()
                    p2 = asyncio.PriorityQueue()
                    chosen = p1 if target_idx == 0 else p2
                    loop.call_soon(chosen.put_nowait, 1)
                else:
                    raise AssertionError(prim_kind)
                await asyncio.sleep(0)

            asyncio.run(_main())

        return _prog

    cases = [
        ("event_direct", "event", False),
        ("event_closure", "event", True),
        ("lock", "lock", False),
        ("condition", "condition", False),
        ("semaphore", "semaphore", False),
        ("queue", "queue", False),
        ("queue_sub", "queue_sub", False),
    ]
    for name, kind, via_closure in cases:
        rec_dir = tmp_path / f"aa3_{name}_rec"
        rec = _session(rec_dir, seed=0).run(_make_prim_prog(kind, 0, via_closure=via_closure))
        assert rec.status == "pass", (name, rec.failure)

        exact = _replay(
            tmp_path / f"aa3_{name}_exact",
            rec_dir,
            _make_prim_prog(kind, 0, via_closure=via_closure),
            seed=0,
        )
        assert exact.status == "pass", (name, exact.failure)
        assert exact.event_hash == rec.event_hash

        div = _replay(
            tmp_path / f"aa3_{name}_div",
            rec_dir,
            _make_prim_prog(kind, 1, via_closure=via_closure),
            seed=0,
        )
        assert div.status == "divergence", (name, div)
        assert div.failure is not None
        assert div.failure.kind == "divergence"

    # Also verify Barrier if supported (Python 3.11+) and clean __init__ restore.
    was_patched = patch.is_patched()
    try:
        if was_patched:
            patch.uninstall_patches()
        orig_event_init = asyncio.locks.Event.__init__
        orig_lock_init = asyncio.locks.Lock.__init__
        orig_cond_init = asyncio.locks.Condition.__init__
        orig_sem_init = asyncio.locks.Semaphore.__init__
        orig_queue_init = asyncio.queues.Queue.__init__

        def _check_creation_ids() -> None:
            sched = scheduler.get_active_scheduler()
            assert sched is not None
            ev1 = asyncio.Event()
            ev2 = asyncio.Event()
            lk1 = asyncio.Lock()
            lk2 = asyncio.Lock()
            cd1 = asyncio.Condition()
            cd2 = asyncio.Condition()
            sm1 = asyncio.Semaphore(1)
            bsm = asyncio.BoundedSemaphore(1)
            q1 = asyncio.Queue()
            q2 = asyncio.PriorityQueue()
            b1 = asyncio.Barrier(2) if hasattr(asyncio, "Barrier") else None  # type: ignore[attr-defined]
            b2 = asyncio.Barrier(2) if hasattr(asyncio, "Barrier") else None  # type: ignore[attr-defined]
            with sched._sched_lock:
                assert sched._describe_asyncio_callback_locked(None, ev1.set) == "aevent:1.set"
                assert sched._describe_asyncio_callback_locked(None, ev2.set) == "aevent:2.set"
                assert sched._describe_asyncio_arg_locked(lk1) == "alock:1"
                assert sched._describe_asyncio_arg_locked(lk2) == "alock:2"
                assert sched._describe_asyncio_arg_locked(cd1) == "acond:1"
                assert sched._describe_asyncio_arg_locked(cd2) == "acond:2"
                assert sched._describe_asyncio_arg_locked(sm1) == "asem:1"
                assert sched._describe_asyncio_arg_locked(bsm) == "asem:2"
                assert sched._describe_asyncio_arg_locked(q1) == "aqueue:1"
                assert sched._describe_asyncio_arg_locked(q2) == "aqueue:2"
                if b1 is not None and b2 is not None:
                    assert sched._describe_asyncio_arg_locked(b1) == "abarrier:1"
                    assert sched._describe_asyncio_arg_locked(b2) == "abarrier:2"

        id_res = _session(tmp_path / "aa3_ids", seed=0).run(_check_creation_ids)
        assert id_res.status == "pass", id_res.failure

        patch.uninstall_patches()
        assert asyncio.locks.Event.__init__ is orig_event_init
        assert asyncio.locks.Lock.__init__ is orig_lock_init
        assert asyncio.locks.Condition.__init__ is orig_cond_init
        assert asyncio.locks.Semaphore.__init__ is orig_sem_init
        assert asyncio.queues.Queue.__init__ is orig_queue_init
    finally:
        if was_patched and not patch.is_patched():
            patch.install_patches()


# ---------------------------------------------------------------------------
# AA-PY-04: Deterministic default asyncio task names in same-interpreter replay
# ---------------------------------------------------------------------------


def test_aa_py_04_deterministic_task_names_same_interpreter_replay(tmp_path: Path) -> None:
    alias_mod = types.ModuleType("_rewind_aa_py_04_task_alias")
    alias_mod.Task = _orig.orig_asyncio_Task  # type: ignore[attr-defined]
    alias_mod.create_task = asyncio.create_task  # type: ignore[attr-defined]
    sys.modules[alias_mod.__name__] = alias_mod

    was_patched = patch.is_patched()
    try:
        if was_patched:
            patch.uninstall_patches()

        def _make_task_name_prog(dest: dict[str, Any]) -> Any:
            def _prog() -> None:
                async def _child(tag: str) -> tuple[str, str]:
                    loop = asyncio.get_running_loop()
                    cur = asyncio.current_task()
                    assert cur is not None
                    t_name = cur.get_name()
                    # Exercise _describe_asyncio_arg_locked(str) via call_soon callback args!
                    seen: list[str] = []
                    loop.call_soon(seen.append, t_name)
                    await asyncio.sleep(0)
                    assert seen == [t_name]
                    return tag, t_name

                async def _main() -> None:
                    loop = asyncio.get_running_loop()
                    main_task = asyncio.current_task()
                    assert main_task is not None
                    t1 = asyncio.create_task(_child("create_task"))
                    t2 = loop.create_task(_child("loop_create_task"))
                    t3 = alias_mod.Task(_child("direct_Task"), loop=loop)  # type: ignore[attr-defined]
                    t4 = asyncio.ensure_future(_child("ensure_future"))
                    t5 = asyncio.create_task(_child("explicit"), name="custom-worker")
                    t6 = asyncio.create_task(_child("after_explicit"))
                    assert issubclass(asyncio.Task, asyncio.Future)
                    assert isinstance(t1, asyncio.Task)
                    assert isinstance(t3, asyncio.Task)
                    results = await asyncio.gather(t1, t2, t3, t4, t5, t6)
                    dest["main"] = main_task.get_name()
                    dest["results"] = results

                asyncio.run(_main())

            return _prog

        out_rec: dict[str, Any] = {}
        out_rep: dict[str, Any] = {}
        rec_dir = tmp_path / "aa4_rec"
        rec = _session(rec_dir, seed=1).run(_make_task_name_prog(out_rec))
        assert rec.status == "pass", rec.failure

        # Uninstall patches so CPython's unpatched _task_name_counter advances between runs!
        patch.uninstall_patches()

        async def _bump_global_task_counter() -> None:
            for _ in range(17):
                await asyncio.create_task(asyncio.sleep(0))

        asyncio.run(_bump_global_task_counter())

        rep = _replay(tmp_path / "aa4_rep", rec_dir, _make_task_name_prog(out_rep), seed=1)
        assert rep.status == "pass", rep.failure
        assert rep.event_hash == rec.event_hash
        assert out_rep == out_rec
        assert out_rec["main"] == "Task-1"
        assert [name for _, name in out_rec["results"]] == [
            "Task-2",
            "Task-3",
            "Task-4",
            "Task-5",
            "custom-worker",
            "Task-7",
        ]
        patch.uninstall_patches()
        assert alias_mod.Task is _orig.orig_asyncio_Task  # type: ignore[attr-defined]
        assert asyncio.Task is _orig.orig_asyncio_Task
        assert asyncio.tasks.Task is _orig.orig_asyncio_tasks_Task
    finally:
        sys.modules.pop(alias_mod.__name__, None)
        if was_patched and not patch.is_patched():
            patch.install_patches()


# ---------------------------------------------------------------------------
# AA-PY-05: Pre-session concurrent.futures.Future creation order & replay check
# ---------------------------------------------------------------------------


def test_aa_py_05_pre_session_cf_future_order_and_replay_validation(tmp_path: Path) -> None:
    was_patched = patch.is_patched()
    try:
        if not was_patched:
            patch.install_patches()
        pre1 = concurrent.futures.Future()
        pre2 = concurrent.futures.Future()
        pre3 = concurrent.futures.Future()
        assert pre1._rewind_id != id(pre1)  # type: ignore[attr-defined]
        assert pre1._rewind_cf_seq < pre2._rewind_cf_seq < pre3._rewind_cf_seq  # type: ignore[attr-defined]
    finally:
        if not was_patched:
            patch.uninstall_patches()

    # 1. Mixed pre-session + in-session futures preserve strict creation order (no _rewind_id=1 collision).
    def _mixed_prog() -> None:
        in1 = concurrent.futures.Future()
        in2 = concurrent.futures.Future()
        for idx, f in enumerate((pre1, pre2, pre3, in1, in2), start=1):
            if not f.done():
                f.set_result(f"v{idx}")
        res_wait = concurrent.futures.wait([in2, pre3, in1, pre1, pre2])
        assert list(res_wait.done) == [pre1, pre2, pre3, in1, in2]

    mix_res = _session(tmp_path / "aa5_mixed", seed=0).run(_mixed_prog)
    assert mix_res.status == "pass", mix_res.failure

    # 2. Same-interpreter record & replay with freshly created pre-session futures per run.
    def _make_pre_cf_pair() -> tuple[Any, Any, Any]:
        was_p = patch.is_patched()
        if not was_p:
            patch.install_patches()
        try:
            f1 = concurrent.futures.Future()
            f2 = concurrent.futures.Future()
            f3 = concurrent.futures.Future()
            f1.set_result("f1")
            f2.set_result("f2")
            f3.set_result("f3")
            return f1, f2, f3
        finally:
            if not was_p:
                patch.uninstall_patches()

    def _run_with_pre(f_tuple: tuple[Any, Any, Any], dest: dict[str, Any]) -> Any:
        def _prog() -> None:
            fa, fb, fc = f_tuple
            done_res = concurrent.futures.wait({fc, fa, fb})
            dest["wait"] = [f.result() for f in done_res.done]
            dest["ac"] = [f.result() for f in concurrent.futures.as_completed({fc, fb, fa})]

        return _prog

    pre_rec = _make_pre_cf_pair()
    pre_rep = _make_pre_cf_pair()
    out_rec: dict[str, Any] = {}
    out_rep: dict[str, Any] = {}
    rec_dir = tmp_path / "aa5_same_rec"
    rec = _session(rec_dir, seed=3).run(_run_with_pre(pre_rec, out_rec))
    assert rec.status == "pass", rec.failure
    rep = _replay(tmp_path / "aa5_same_rep", rec_dir, _run_with_pre(pre_rep, out_rep), seed=3)
    assert rep.status == "pass", rep.failure
    assert rep.event_hash == rec.event_hash
    assert out_rep == out_rec
    assert out_rec["wait"] == ["f1", "f2", "f3"]

    # Check recorded futures.as_completed detail uses per-session cfut:* labels (no raw id).
    ac_events = [ev for ev in _read_events(rec_dir) if ev.get("op") == "futures.as_completed"]
    assert len(ac_events) == 1
    assert ac_events[0]["detail"].startswith("order=cfut:")
    for f in pre_rec:
        assert str(id(f)) not in ac_events[0]["detail"]

    # 3. Cross-process test with different PYTHONHASHSEED & heap padding for pre-session futures.
    script = _write_file(
        tmp_path,
        "aa5_cross_proc.py",
        """
        import concurrent.futures
        import json
        import sys
        from pathlib import Path
        from rewindpy import _orig, patch, runtime

        run_dir = Path(sys.argv[1])
        pad_n = int(sys.argv[2])
        _pad = [bytearray(64) for _ in range(pad_n)]

        patch.install_patches()
        try:
            pre_pool = [concurrent.futures.Future() for _ in range(4)]
            for idx, f in enumerate(pre_pool):
                f.set_result(f"p{idx:02d}")
        finally:
            patch.uninstall_patches()

        out = {}

        def prog():
            raw_set = _orig.orig_builtins_set((pre_pool[3], pre_pool[1], pre_pool[0], pre_pool[2]))
            w = concurrent.futures.wait(raw_set)
            out["wait"] = [f.result() for f in w.done]
            out["ac"] = [f.result() for f in concurrent.futures.as_completed(raw_set)]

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
    for idx, (hashseed, pad) in enumerate([("17", "3"), ("888888", "67")]):
        proc = subprocess.run(
            [sys.executable, str(script), str(tmp_path / f"sub_aa5_{idx}"), pad],
            cwd=str(tmp_path),
            env=_subprocess_env({"PYTHONHASHSEED": hashseed}),
            capture_output=True,
            text=True,
            timeout=20,
        )
        assert proc.returncode == 0, proc.stdout + proc.stderr
        proc_results.append(json.loads(proc.stdout.strip().splitlines()[-1]))
    assert proc_results[0]["out"] == proc_results[1]["out"]
    assert proc_results[0]["out"]["wait"] == ["p00", "p01", "p02", "p03"]
    assert proc_results[0]["event_hash"] == proc_results[1]["event_hash"]

    # 4. Replay divergence check for futures.as_completed permutation detail!
    ac_rec_dir = tmp_path / "aa5_ac_div_rec"

    def _ac_prog() -> None:
        f1 = concurrent.futures.Future()
        f2 = concurrent.futures.Future()
        f3 = concurrent.futures.Future()
        f1.set_result(1)
        f2.set_result(2)
        f3.set_result(3)
        got = [f.result() for f in concurrent.futures.as_completed([f1, f2, f3])]
        assert len(got) == 3

    ac_rec = _session(ac_rec_dir, seed=3).run(_ac_prog)
    assert ac_rec.status == "pass", ac_rec.failure

    # Tamper only the `detail` order in parent events.jsonl to simulate a permutation mismatch.
    tampered_dir = tmp_path / "aa5_ac_div_parent"
    tampered_dir.mkdir(parents=True, exist_ok=True)
    (tampered_dir / "schedule.bin").write_bytes((ac_rec_dir / "schedule.bin").read_bytes())
    tampered_lines: list[str] = []
    saw_ac = False
    for ev in _read_events(ac_rec_dir):
        if ev.get("op") == "futures.as_completed":
            saw_ac = True
            items = ev["detail"].split("=", 1)[1].split(",")
            ev["detail"] = "order=" + ",".join(reversed(items))
        tampered_lines.append(json.dumps(ev))
    assert saw_ac
    (tampered_dir / "events.jsonl").write_text("\n".join(tampered_lines) + "\n", encoding="utf-8")

    ac_div = _replay(tmp_path / "aa5_ac_div_rep", tampered_dir, _ac_prog, seed=3)
    assert ac_div.status == "divergence", ac_div
    assert ac_div.failure is not None
    assert ac_div.failure.kind == "divergence"
