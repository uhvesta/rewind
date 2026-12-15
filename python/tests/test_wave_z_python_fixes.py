"""Regression tests for Wave Z Carbon review findings Z-PY-01 through Z-PY-05."""

from __future__ import annotations

import asyncio
import asyncio.tasks
import dataclasses
import enum
import functools
import json
import os
import subprocess
import sys
import textwrap
import time
import types
import uuid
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
# Z-PY-01: asyncio.as_completed() deterministic ordering with object instances
# ---------------------------------------------------------------------------


class _PlainJob:
    def __init__(self, name: str, delay: float, meta: Any = None) -> None:
        self.name = name
        self.delay = delay
        self.meta = meta


class _SlotBase:
    __slots__ = ("tier", "__secret")

    def __init__(self, tier: int, secret: str) -> None:
        self.tier = tier
        self.__secret = secret


class _SlotJob(_SlotBase):
    __slots__ = "label"

    def __init__(self, tier: int, secret: str, label: str) -> None:
        super().__init__(tier, secret)
        self.label = label


class _CyclicNode:
    __slots__ = ("tag", "nxt")

    def __init__(self, tag: int) -> None:
        self.tag = tag
        self.nxt: Any = None


@dataclasses.dataclass
class _DataJob:
    rank: int
    tag: str


@dataclasses.dataclass(slots=True)
class _SlotDataJob:
    rank: int
    tag: str


class _Color(enum.Enum):
    RED = 1
    BLUE = 2


class _SlotCustomAwaitable:
    __slots__ = ("val",)

    def __init__(self, val: int) -> None:
        self.val = val

    def __await__(self) -> Any:
        async def _inner() -> int:
            await asyncio.sleep(0)
            return self.val

        return _inner().__await__()


class _DictCustomAwaitable:
    def __init__(self, label: str) -> None:
        self.label = label

    def __await__(self) -> Any:
        async def _inner() -> str:
            await asyncio.sleep(0)
            return self.label

        return _inner().__await__()


def test_z_py_01_deterministic_awaitable_value_key_instances_cycles_and_bounds(
    tmp_path: Path,
) -> None:
    def _check_keys() -> None:
        sched = scheduler.get_active_scheduler()
        assert sched is not None

        # Plain __dict__ objects with distinct fields produce distinct deterministic keys.
        k1 = patch._deterministic_awaitable_value_key(_PlainJob("a", 0.0), sched, {})
        k2 = patch._deterministic_awaitable_value_key(_PlainJob("b", 0.0), sched, {})
        assert k1 < k2

        # __slots__ (inherited, single-string slot, mangled private slot, unset slot)
        s_a = _SlotJob(1, "alpha", "x")
        s_b = _SlotJob(1, "beta", "x")
        s_unset = _SlotJob.__new__(_SlotJob)
        s_unset.tier = 1
        assert patch._deterministic_awaitable_value_key(s_a, sched, {}) < patch._deterministic_awaitable_value_key(
            s_b, sched, {}
        )
        assert patch._deterministic_awaitable_value_key(s_unset, sched, {}) != patch._deterministic_awaitable_value_key(
            s_a, sched, {}
        )

        # Dataclasses (dict and slots), SimpleNamespace, Enum, bound methods, functions
        assert patch._deterministic_awaitable_value_key(_DataJob(1, "x"), sched, {}) < patch._deterministic_awaitable_value_key(
            _DataJob(2, "x"), sched, {}
        )
        assert patch._deterministic_awaitable_value_key(
            _SlotDataJob(1, "x"), sched, {}
        ) < patch._deterministic_awaitable_value_key(_SlotDataJob(2, "x"), sched, {})
        assert patch._deterministic_awaitable_value_key(
            types.SimpleNamespace(x=1), sched, {}
        ) < patch._deterministic_awaitable_value_key(types.SimpleNamespace(x=2), sched, {})
        assert patch._deterministic_awaitable_value_key(_Color.BLUE, sched, {}) < patch._deterministic_awaitable_value_key(
            _Color.RED, sched, {}
        )

        # Cycle safety: self-cycle and mutual cycle do not recurse infinitely and stay comparable.
        n1 = _CyclicNode(1)
        n1.nxt = n1
        n2 = _CyclicNode(2)
        n2.nxt = n2
        assert patch._deterministic_awaitable_value_key(n1, sched, {}) < patch._deterministic_awaitable_value_key(
            n2, sched, {}
        )

        m1 = _CyclicNode(10)
        m2 = _CyclicNode(20)
        m1.nxt = m2
        m2.nxt = m1
        k_m1 = patch._deterministic_awaitable_value_key(m1, sched, {})
        k_m2 = patch._deterministic_awaitable_value_key(m2, sched, {})
        assert k_m1 != k_m2
        # 'nxt' sorts before 'tag', so m2 (whose nxt.tag is 10) sorts before m1 (whose nxt.tag is 20).
        assert k_m2 < k_m1

        # Depth and wide-DAG bounds terminate cleanly.
        head: Any = _PlainJob("leaf", 0.0)
        for idx in range(20):
            head = _PlainJob(f"n{idx}", 0.0, meta=head)
        deep_key = patch._deterministic_awaitable_value_key(head, sched, {})
        assert isinstance(deep_key, tuple)

        wide = types.SimpleNamespace(**{f"k{i:03d}": i for i in range(150)})
        wide_other = types.SimpleNamespace(**{f"k{i:03d}": (i + 1 if i == 0 else i) for i in range(150)})
        assert patch._deterministic_awaitable_value_key(wide, sched, {}) < patch._deterministic_awaitable_value_key(
            wide_other, sched, {}
        )

    res = _session(tmp_path / "keys_run", seed=0).run(_check_keys)
    assert res.status == "pass", res.failure


def test_z_py_01_as_completed_instance_args_adversarial_and_cross_proc(
    tmp_path: Path,
) -> None:
    def _make_adversarial_prog(out: dict[str, Any]) -> Any:
        def _prog() -> None:
            async def _worker(job: Any) -> tuple[str, Any]:
                await asyncio.sleep(0)
                sched = scheduler.get_active_scheduler()
                t = asyncio.current_task()
                assert sched is not None and t is not None
                return sched.get_asyncio_task_label(t), job.name if hasattr(job, "name") else job.label

            async def _main() -> None:
                plain_jobs = [_PlainJob(f"p{i:02d}", 0.0, meta=_DataJob(i, f"t{i}")) for i in range(4)]
                raw_plain_set = _orig.orig_builtins_set(_worker(j) for j in reversed(plain_jobs))
                plain_res = [await fut for fut in asyncio.as_completed(raw_plain_set)]

                slot_jobs = [_SlotJob(i, f"sec{i}", f"s{i:02d}") for i in range(4)]
                slot_coros = _orig.orig_builtins_set(_worker(sj) for sj in reversed(slot_jobs))
                slot_res = [await t async for t in asyncio.as_completed(slot_coros)]

                # Custom __slots__ and __dict__ awaitables in unordered sets.
                slot_aws = _orig.orig_builtins_set(_SlotCustomAwaitable(i) for i in (3, 1, 2))
                slot_aw_res = [await t async for t in asyncio.as_completed(slot_aws)]
                dict_aws = _orig.orig_builtins_set(_DictCustomAwaitable(s) for s in ("c", "a", "b"))
                dict_aw_res = [await c for c in asyncio.as_completed(dict_aws)]

                out["plain"] = plain_res
                out["slot"] = slot_res
                out["slot_aw"] = slot_aw_res
                out["dict_aw"] = dict_aw_res

            asyncio.run(_main())

        return _prog

    for collection_shuffle in (False, True):
        out_rec: dict[str, Any] = {}
        out_rep: dict[str, Any] = {}
        rec_dir = tmp_path / f"z1_rec_{int(collection_shuffle)}"
        rec = _session(rec_dir, seed=3, collection_shuffle=collection_shuffle).run(
            _make_adversarial_prog(out_rec)
        )
        assert rec.status == "pass", rec.failure
        assert [lbl for _, lbl in out_rec["plain"]] == ["p00", "p01", "p02", "p03"]
        assert [lbl for _, lbl in out_rec["slot"]] == ["s00", "s01", "s02", "s03"]
        assert out_rec["slot_aw"] == [1, 2, 3]
        assert out_rec["dict_aw"] == ["a", "b", "c"]

        rep = _replay(
            tmp_path / f"z1_rep_{int(collection_shuffle)}",
            rec_dir,
            _make_adversarial_prog(out_rep),
            seed=3,
            collection_shuffle=collection_shuffle,
        )
        assert rep.status == "pass", rep.failure
        assert rep.event_hash == rec.event_hash
        assert out_rep == out_rec

    # Adversarial raw-set order test: find two coroutines whose raw CPython set order is reversed.
    def _adv_coro_set_prog() -> None:
        async def _worker(job: _PlainJob) -> str:
            await asyncio.sleep(0)
            return job.name

        async def _main() -> None:
            pool = [_worker(_PlainJob(f"adv{i:02d}", 0.0, meta=_DataJob(i, "m"))) for i in range(16)]
            adv_pair = next(
                (
                    (pool[i], pool[j])
                    for i in range(len(pool))
                    for j in range(i + 1, len(pool))
                    if _orig.orig_builtins_list(_orig.orig_builtins_set((pool[i], pool[j])))
                    == [pool[j], pool[i]]
                ),
                None,
            )
            assert adv_pair is not None
            for c in pool:
                if c not in adv_pair:
                    c.close()
            raw_adv = _orig.orig_builtins_set((adv_pair[1], adv_pair[0]))
            res_plain = [await c for c in asyncio.as_completed(raw_adv)]
            assert res_plain == sorted(res_plain)

        asyncio.run(_main())

    adv_res = _session(tmp_path / "z1_adv_raw", seed=0).run(_adv_coro_set_prog)
    assert adv_res.status == "pass", adv_res.failure

    # Cross-process determinism under different PYTHONHASHSEED & allocator padding.
    script = _write_file(
        tmp_path,
        "z_py_01_cross_proc.py",
        """
        import asyncio
        import dataclasses
        import json
        import sys
        from pathlib import Path
        from rewindpy import _orig, runtime, scheduler

        run_dir = Path(sys.argv[1])
        rep_dir = Path(sys.argv[2])
        pad = [object() for _ in range(int(sys.argv[3]))]

        @dataclasses.dataclass(slots=True)
        class Payload:
            seq: int
            kind: str

        class DictObj:
            def __init__(self, name, payload):
                self.name = name
                self.payload = payload

        captured = {}

        def prog():
            async def work(obj):
                await asyncio.sleep(0)
                sched = scheduler.get_active_scheduler()
                t = asyncio.current_task()
                return sched.get_asyncio_task_label(t), obj.name, obj.payload.seq

            async def main():
                objs = [DictObj(f"n{i}", Payload(i, "k")) for i in range(5)]
                raw_set = _orig.orig_builtins_set(work(o) for o in reversed(objs))
                res = [await t async for t in asyncio.as_completed(raw_set)]
                captured["res"] = res

            asyncio.run(main())

        rec = runtime.RewindSession(
            run_dir=run_dir,
            mode="run",
            strategy="pct",
            seed=11,
            include_paths=[Path(__file__).parent],
            project_root=Path(__file__).parent,
            unmanaged_block_ms=0,
        ).run(prog)
        assert rec.status == "pass", rec.failure
        rec_out = dict(captured)
        captured.clear()

        rep = runtime.RewindSession(
            run_dir=rep_dir,
            mode="replay",
            strategy="pct",
            seed=11,
            parent_schedule_path=run_dir / "schedule.bin",
            parent_events_path=run_dir / "events.jsonl",
            include_paths=[Path(__file__).parent],
            project_root=Path(__file__).parent,
            unmanaged_block_ms=0,
        ).run(prog)
        assert rep.status == "pass", rep.failure
        assert rep.event_hash == rec.event_hash
        assert captured == rec_out
        print(json.dumps({"out": rec_out, "event_hash": rec.event_hash}))
        """,
    )
    outputs = []
    for idx, (hashseed, pad_n) in enumerate([("1", "7"), ("424242", "97")]):
        proc = subprocess.run(
            [
                sys.executable,
                str(script),
                str(tmp_path / f"cp_z1_rec_{idx}"),
                str(tmp_path / f"cp_z1_rep_{idx}"),
                pad_n,
            ],
            cwd=str(tmp_path),
            env=_subprocess_env({"PYTHONHASHSEED": hashseed}),
            capture_output=True,
            text=True,
            timeout=20,
        )
        assert proc.returncode == 0, proc.stdout + proc.stderr
        outputs.append(json.loads(proc.stdout.strip().splitlines()[-1]))
    assert outputs[0] == outputs[1]
    assert [x[1] for x in outputs[0]["out"]["res"]] == ["n0", "n1", "n2", "n3", "n4"]


# ---------------------------------------------------------------------------
# Z-PY-02: asyncio.wait() on _GatheringFuture deterministically ordered
# ---------------------------------------------------------------------------


def test_z_py_02_gather_futures_wait_rebind_and_cross_proc_replay(tmp_path: Path) -> None:
    rebind_map = patch._build_stdlib_rebind_map()
    assert id(_orig.orig_asyncio_gather) in rebind_map
    assert rebind_map[id(_orig.orig_asyncio_gather)][1] is patch._patched_asyncio_gather
    assert id(_orig.orig_asyncio_tasks_gather) in rebind_map
    assert rebind_map[id(_orig.orig_asyncio_tasks_gather)][1] is patch._patched_asyncio_gather

    alias_mod = types.ModuleType("_rewind_z_py_02_gather_alias")
    alias_mod.gather = _orig.orig_asyncio_gather  # type: ignore[attr-defined]
    alias_mod.orig_gather = _orig.orig_asyncio_gather  # type: ignore[attr-defined]
    sys.modules[alias_mod.__name__] = alias_mod

    was_patched = patch.is_patched()
    try:
        if was_patched:
            patch.uninstall_patches()

        for detect_races in (False, True):
            observed: dict[str, Any] = {}

            def _prog() -> None:
                async def _leaf(tag: str, delay: float) -> str:
                    await asyncio.sleep(delay)
                    return tag

                async def _main() -> None:
                    sched = scheduler.get_active_scheduler()
                    assert sched is not None

                    g1 = asyncio.gather(_leaf("g1", 0.0))
                    g2 = asyncio.gather(_leaf("g2", 0.0))
                    g3 = asyncio.gather(_leaf("g3", 0.0))
                    if asyncio.tasks._GatheringFuture is not None:
                        assert isinstance(g1, asyncio.tasks._GatheringFuture)

                    raw_set = _orig.orig_builtins_set((g3, g1, g2))
                    done_wait, pending_wait = await asyncio.wait(raw_set)
                    assert not pending_wait
                    ordered_labels = [
                        (sched.get_asyncio_sync_label(f, "afut"), await f) for f in done_wait
                    ]
                    assert [val for _, val in ordered_labels] == [["g1"], ["g2"], ["g3"]]

                    # Empty gather() and pre-imported gather alias also register deterministically.
                    g_empty = alias_mod.gather()  # type: ignore[attr-defined]
                    g_nonempty = alias_mod.gather(_leaf("alias", 0.0))  # type: ignore[attr-defined]
                    done_alias, _ = await asyncio.wait(_orig.orig_builtins_set((g_nonempty, g_empty)))
                    assert [await f for f in done_alias] == [[], ["alias"]]

                    # asyncio.as_completed() over set of _GatheringFuture objects is also ordered.
                    ga = asyncio.gather(_leaf("ga", 0.0))
                    gb = asyncio.gather(_leaf("gb", 0.0))
                    ac_vals = [await c async for c in asyncio.as_completed(_orig.orig_builtins_set((gb, ga)))]
                    assert ac_vals == [["ga"], ["gb"]]

                    observed["labels"] = ordered_labels
                    observed["orig_preserved"] = alias_mod.orig_gather is _orig.orig_asyncio_gather

                asyncio.run(_main())

            rec_dir = tmp_path / f"z2_rec_r{int(detect_races)}"
            rec = _session(rec_dir, seed=5, detect_races=detect_races).run(_prog)
            assert rec.status == "pass", (detect_races, rec.failure)
            assert observed["orig_preserved"] is True
            rec_obs = dict(observed)

            observed.clear()
            rep = _replay(
                tmp_path / f"z2_rep_r{int(detect_races)}",
                rec_dir,
                _prog,
                seed=5,
                detect_races=detect_races,
            )
            assert rep.status == "pass", (detect_races, rep.failure)
            assert rep.event_hash == rec.event_hash
            assert observed == rec_obs

            patch.uninstall_patches()
            assert asyncio.gather is _orig.orig_asyncio_gather
            assert asyncio.tasks.gather is _orig.orig_asyncio_tasks_gather
            assert alias_mod.gather is _orig.orig_asyncio_gather
            if _orig.orig_asyncio_GatheringFuture is not None:
                assert (
                    _orig.orig_asyncio_GatheringFuture.__init__
                    is _orig.orig_asyncio_GatheringFuture_init
                )
        # Adversarial raw-set order test: force reversed CPython set order for _GatheringFuture.
        def _adv_gather_wait_prog() -> None:
            async def _leaf(tag: str) -> str:
                await asyncio.sleep(0)
                return tag

            async def _main() -> None:
                g_pool = [asyncio.gather(_leaf(f"g{i}")) for i in range(16)]
                adv_pair = next(
                    (
                        (i, j)
                        for i in range(len(g_pool))
                        for j in range(i + 1, len(g_pool))
                        if _orig.orig_builtins_list(
                            _orig.orig_builtins_set((g_pool[i], g_pool[j]))
                        )
                        == [g_pool[j], g_pool[i]]
                    ),
                    None,
                )
                assert adv_pair is not None
                i_idx, j_idx = adv_pair
                for idx, gf in enumerate(g_pool):
                    if idx not in (i_idx, j_idx):
                        await gf
                raw_adv = _orig.orig_builtins_set((g_pool[j_idx], g_pool[i_idx]))
                done, pending = await asyncio.wait(raw_adv)
                assert not pending
                assert [await f for f in done] == [[f"g{i_idx}"], [f"g{j_idx}"]]

            asyncio.run(_main())

        adv_wait_res = _session(tmp_path / "z2_adv_raw", seed=0).run(_adv_gather_wait_prog)
        assert adv_wait_res.status == "pass", adv_wait_res.failure
    finally:
        patch.uninstall_patches()
        if was_patched:
            patch.install_patches()
        sys.modules.pop(alias_mod.__name__, None)

    # Cross-process replay check with different PYTHONHASHSEED & allocator padding.
    script = _write_file(
        tmp_path,
        "z_py_02_cross_proc.py",
        """
        import asyncio
        import json
        import sys
        from pathlib import Path
        from rewindpy import _orig, runtime

        run_dir = Path(sys.argv[1])
        rep_dir = Path(sys.argv[2])
        _pad = [object() for _ in range(int(sys.argv[3]))]

        out = {}

        def prog():
            async def work(tag):
                await asyncio.sleep(0)
                return tag

            async def main():
                g1 = asyncio.gather(work("first"))
                g2 = asyncio.gather(work("second"))
                g3 = asyncio.gather(work("third"))
                done, pending = await asyncio.wait(_orig.orig_builtins_set((g3, g1, g2)))
                assert not pending
                out["done"] = [await f for f in done]

            asyncio.run(main())

        rec = runtime.RewindSession(
            run_dir=run_dir,
            mode="run",
            strategy="pct",
            seed=9,
            include_paths=[Path(__file__).parent],
            project_root=Path(__file__).parent,
            unmanaged_block_ms=0,
        ).run(prog)
        assert rec.status == "pass", rec.failure
        rec_out = dict(out)
        out.clear()

        rep = runtime.RewindSession(
            run_dir=rep_dir,
            mode="replay",
            strategy="pct",
            seed=9,
            parent_schedule_path=run_dir / "schedule.bin",
            parent_events_path=run_dir / "events.jsonl",
            include_paths=[Path(__file__).parent],
            project_root=Path(__file__).parent,
            unmanaged_block_ms=0,
        ).run(prog)
        assert rep.status == "pass", rep.failure
        assert rep.event_hash == rec.event_hash
        assert out == rec_out
        print(json.dumps({"out": rec_out, "event_hash": rec.event_hash}))
        """,
    )
    cp_results = []
    for idx, (hashseed, pad_n) in enumerate([("11", "3"), ("99999", "61")]):
        proc = subprocess.run(
            [
                sys.executable,
                str(script),
                str(tmp_path / f"cp_z2_rec_{idx}"),
                str(tmp_path / f"cp_z2_rep_{idx}"),
                pad_n,
            ],
            cwd=str(tmp_path),
            env=_subprocess_env({"PYTHONHASHSEED": hashseed}),
            capture_output=True,
            text=True,
            timeout=20,
        )
        assert proc.returncode == 0, proc.stdout + proc.stderr
        cp_results.append(json.loads(proc.stdout.strip().splitlines()[-1]))
    assert cp_results[0] == cp_results[1]
    assert cp_results[0]["out"]["done"] == [["first"], ["second"], ["third"]]


# ---------------------------------------------------------------------------
# Z-PY-03: Callback argument descriptors include dict/list payloads
# ---------------------------------------------------------------------------


def test_z_py_03_callback_dict_and_list_payloads_detect_replay_divergence(
    tmp_path: Path,
) -> None:
    def _sink(out: list[Any], payload: Any) -> None:
        out.append(payload)

    def _make_prog(first: Any, second: Any, *, mode: str = "direct") -> Any:
        def _prog() -> None:
            async def _main() -> None:
                loop = asyncio.get_running_loop()
                out: list[Any] = []
                if mode == "direct":
                    loop.call_soon(_sink, out, first)
                    loop.call_soon(_sink, out, second)
                    await asyncio.sleep(0)
                elif mode == "timer":
                    loop.call_later(0.001, _sink, out, first)
                    loop.call_later(0.001, _sink, out, second)
                    await asyncio.sleep(0.002)
                elif mode == "partial":
                    loop.call_soon(functools.partial(_sink, out, first))
                    loop.call_soon(functools.partial(_sink, out, second))
                    await asyncio.sleep(0)
                else:
                    raise AssertionError(mode)
                assert len(out) == 2

            asyncio.run(_main())

        return _prog

    cases = [
        ("dict_direct", {"id": 1, "tag": "a"}, {"id": 2, "tag": "b"}, "direct"),
        ("dict_timer", {"k": [1, 2]}, {"k": [2, 1]}, "timer"),
        ("dict_partial", {"nested": {"x": 10}}, {"nested": {"x": 20}}, "partial"),
        ("list_direct", [1, {"a": 1}], [1, {"a": 2}], "direct"),
        ("set_direct", {"items": {1, 2}}, {"items": {1, 3}}, "direct"),
    ]
    for name, p1, p2, mode in cases:
        rec_dir = tmp_path / f"{name}_rec"
        rec = _session(rec_dir, seed=0).run(_make_prog(p1, p2, mode=mode))
        assert rec.status == "pass", (name, rec.failure)

        # Exact replay passes.
        exact = _replay(tmp_path / f"{name}_exact", rec_dir, _make_prog(p1, p2, mode=mode), seed=0)
        assert exact.status == "pass", (name, exact.failure)
        assert exact.event_hash == rec.event_hash

        # Reversed callbacks with different dict/list payloads MUST diverge on replay.
        rev = _replay(tmp_path / f"{name}_rev", rec_dir, _make_prog(p2, p1, mode=mode), seed=0)
        assert rev.status == "divergence", (name, rev)
        assert rev.failure is not None
        assert rev.failure.kind == "divergence"

    # Dict insertion order for semantically identical dicts stays replay-compatible.
    d_rec_dir = tmp_path / "dict_ins_order_rec"
    d_rec = _session(d_rec_dir, seed=0).run(
        _make_prog({"a": 1, "b": 2}, {"c": 3, "d": 4}, mode="direct")
    )
    assert d_rec.status == "pass", d_rec.failure
    d_rep = _replay(
        tmp_path / "dict_ins_order_rep",
        d_rec_dir,
        _make_prog({"b": 2, "a": 1}, {"d": 4, "c": 3}, mode="direct"),
        seed=0,
    )
    assert d_rep.status == "pass", d_rep.failure
    assert d_rep.event_hash == d_rec.event_hash

    # Many-key dict (>4 keys) differs only in tail key -> SHA-256 tail digest catches reversal.
    big_a = {f"k{i:02d}": i for i in range(12)}
    big_b = {f"k{i:02d}": (999 if i == 11 else i) for i in range(12)}
    big_dir = tmp_path / "big_dict_rec"
    big_rec = _session(big_dir, seed=0).run(_make_prog(big_a, big_b, mode="direct"))
    assert big_rec.status == "pass", big_rec.failure
    big_rev = _replay(tmp_path / "big_dict_rev", big_dir, _make_prog(big_b, big_a, mode="direct"), seed=0)
    assert big_rev.status == "divergence", big_rev

    # Cyclic dict, cyclic list, and very large dict (>512 keys) do not crash descriptor logic.
    cyc_dict: dict[str, Any] = {"v": 1}
    cyc_dict["self"] = cyc_dict
    cyc_list: list[Any] = [1]
    cyc_list.append(cyc_list)
    huge_dict = {f"k{i:04d}": i for i in range(600)}

    def _check_cycles_and_large() -> None:
        sched = scheduler.get_active_scheduler()
        assert sched is not None
        with sched._sched_lock:
            d_desc = sched._describe_asyncio_arg_locked(cyc_dict)
            l_desc = sched._describe_asyncio_arg_locked(cyc_list)
            h_desc = sched._describe_asyncio_arg_locked(huge_dict)
        assert "<cycle:dict@" in d_desc
        assert "<cycle:list@" in l_desc
        assert "'k0000':0" in h_desc

    cyc_res = _session(tmp_path / "cyc_arg_run", seed=0).run(_check_cycles_and_large)
    assert cyc_res.status == "pass", cyc_res.failure


# ---------------------------------------------------------------------------
# Z-PY-04: time.asctime() virtualized, rebound, and restored
# ---------------------------------------------------------------------------


def test_z_py_04_time_asctime_virtualized_rebound_and_restored(tmp_path: Path) -> None:
    rebind_map = patch._build_stdlib_rebind_map()
    assert id(_orig.orig_asctime) in rebind_map
    assert rebind_map[id(_orig.orig_asctime)] == (_orig.orig_asctime, patch._rewind_asctime)

    alias_mod = types.ModuleType("_rewind_z_py_04_asctime_alias")
    alias_mod.asctime = _orig.orig_asctime  # type: ignore[attr-defined]
    alias_mod.orig_asctime = _orig.orig_asctime  # type: ignore[attr-defined]
    sys.modules[alias_mod.__name__] = alias_mod

    was_patched = patch.is_patched()
    try:
        if was_patched:
            patch.uninstall_patches()

        observed_a: dict[str, Any] = {}
        observed_b: dict[str, Any] = {}

        def _prog(dest: dict[str, Any]) -> None:
            a0 = time.asctime()
            a_alias0 = alias_mod.asctime()  # type: ignore[attr-defined]
            a_explicit = time.asctime((2001, 2, 3, 4, 5, 6, 5, 34, 0))
            time.sleep(5.0)
            a1 = time.asctime()
            dest.update(
                {
                    "a0": a0,
                    "a_alias0": a_alias0,
                    "a_explicit": a_explicit,
                    "a1": a1,
                    "orig_preserved": alias_mod.orig_asctime is _orig.orig_asctime,
                }
            )

        rec_dir = tmp_path / "asctime_rec"
        wall_start = _orig.orig_monotonic()
        rec = _session(
            rec_dir,
            seed=1,
            clock_epoch_preset="y2038",
            record_manifest=True,
        ).run(lambda: _prog(observed_a))
        wall_elapsed = _orig.orig_monotonic() - wall_start
        assert rec.status == "pass", rec.failure
        assert wall_elapsed < 3.0
        assert observed_a["orig_preserved"] is True
        assert observed_a["a0"] == observed_a["a_alias0"]
        assert "2038" in observed_a["a0"]
        assert observed_a["a1"] != observed_a["a0"]
        assert observed_a["a_explicit"] == _orig.orig_asctime((2001, 2, 3, 4, 5, 6, 5, 34, 0))

        manifest = json.loads((rec_dir / "manifest.json").read_text(encoding="utf-8"))
        assert "time.asctime" in manifest["clock_reads"]["apis"]

        rep = _replay(
            tmp_path / "asctime_rep",
            rec_dir,
            lambda: _prog(observed_b),
            seed=1,
            clock_epoch_preset="y2038",
        )
        assert rep.status == "pass", rep.failure
        assert rep.event_hash == rec.event_hash
        assert observed_b == observed_a

        # Explicit tuple argument must NOT record a clock read.
        exp_dir = tmp_path / "asctime_explicit_only"
        exp_res = _session(exp_dir, seed=1, record_manifest=True).run(
            lambda: time.asctime((2001, 2, 3, 4, 5, 6, 5, 34, 0))
        )
        assert exp_res.status == "pass", exp_res.failure
        exp_manifest = json.loads((exp_dir / "manifest.json").read_text(encoding="utf-8"))
        assert "time.asctime" not in exp_manifest["clock_reads"]["apis"]

        # uninstall_patches restores time.asctime and rebound module aliases.
        patch.uninstall_patches()
        assert time.asctime is _orig.orig_asctime
        assert alias_mod.asctime is _orig.orig_asctime

        # Error semantics match CPython for None, invalid types, keyword args, >1 args.
        patch.install_patches()
        try:
            with pytest.raises(TypeError):
                time.asctime(None)  # type: ignore[arg-type]
            with pytest.raises(TypeError):
                time.asctime(123)  # type: ignore[arg-type]
            with pytest.raises(TypeError):
                time.asctime(t=time.localtime(0))  # type: ignore[call-arg]
            with pytest.raises(TypeError):
                time.asctime(time.localtime(0), 1)  # type: ignore[misc]
        finally:
            patch.uninstall_patches()
    finally:
        patch.uninstall_patches()
        if was_patched:
            patch.install_patches()
        sys.modules.pop(alias_mod.__name__, None)

    # Pre-imported `from time import asctime` works inside pytest plugin and restores cleanly.
    _write_file(
        tmp_path,
        "test_asctime_pytest_aliases.py",
        """
        import time
        from time import asctime
        import pytest

        orig_asctime = asctime

        @pytest.mark.rewind(seeds=2, clock_epoch_preset="y2038")
        def test_preimported_asctime():
            val0 = asctime()
            assert "2038" in val0
            time.sleep(2.0)
            assert asctime() != val0

        def test_unmarked_asctime_restored():
            assert asctime is orig_asctime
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
# Z-PY-05: uuid._last_timestamp isolation & uuid.uuid1 virtualization
# ---------------------------------------------------------------------------


def test_z_py_05_uuid1_timestamp_isolation_rebind_and_replay(tmp_path: Path) -> None:
    rebind_map = patch._build_stdlib_rebind_map()
    assert id(_orig.orig_uuid1) in rebind_map
    assert rebind_map[id(_orig.orig_uuid1)] == (_orig.orig_uuid1, patch._rewind_uuid1)

    alias_mod = types.ModuleType("_rewind_z_py_05_uuid1_alias")
    alias_mod.uuid1 = _orig.orig_uuid1  # type: ignore[attr-defined]
    alias_mod.orig_uuid1 = _orig.orig_uuid1  # type: ignore[attr-defined]
    sys.modules[alias_mod.__name__] = alias_mod

    was_patched = patch.is_patched()
    prev_last_ts = getattr(uuid, "_last_timestamp", None)
    try:
        if was_patched:
            patch.uninstall_patches()

        # Pre-populate host uuid._last_timestamp far in the future (e.g. > y2038) to ensure
        # host state does NOT leak into RewindSession and IS restored on exit.
        sentinel_host_ts = 250000000000000000  # well past y2038 in 100-ns UUID ticks
        uuid._last_timestamp = sentinel_host_ts  # type: ignore[attr-defined]

        def _capture_uuids(dest: dict[str, Any]) -> None:
            u1 = uuid.uuid1(node=1, clock_seq=2)
            u2 = uuid.uuid1(node=1, clock_seq=2)
            u_alias = alias_mod.uuid1(node=1, clock_seq=2)  # type: ignore[attr-defined]
            time.sleep(0.01)
            u3 = uuid.uuid1(node=1, clock_seq=2)
            u_default = uuid.uuid1()
            u_rand_seq = uuid.uuid1(node=1)
            u_rand_node = uuid.uuid1(clock_seq=2)
            dest.update(
                {
                    "explicit": [str(u1), str(u2), str(u_alias), str(u3)],
                    "times": [u1.time, u2.time, u_alias.time, u3.time],
                    "default": str(u_default),
                    "rand_seq": str(u_rand_seq),
                    "rand_node": str(u_rand_node),
                    "orig_preserved": alias_mod.orig_uuid1 is _orig.orig_uuid1,
                }
            )

        out_rec: dict[str, Any] = {}
        rec_dir = tmp_path / "uuid1_rec"
        rec = _session(
            rec_dir,
            seed=17,
            check_state_leak=True,
            record_manifest=True,
        ).run(lambda: _capture_uuids(out_rec))
        assert rec.status == "pass", rec.failure
        assert out_rec["orig_preserved"] is True
        # Monotonic increment within the same virtual timestamp, and jump after virtual sleep.
        assert out_rec["times"][1] == out_rec["times"][0] + 1
        assert out_rec["times"][2] == out_rec["times"][1] + 1
        assert out_rec["times"][3] > out_rec["times"][2]
        # Did NOT inherit the future sentinel host timestamp.
        assert out_rec["times"][0] < sentinel_host_ts
        # Default uuid.uuid1() produced valid RFC 4122 v1 UUID.
        u_def_obj = uuid.UUID(out_rec["default"])
        assert u_def_obj.version == 1
        assert u_def_obj.variant == uuid.RFC_4122

        manifest = json.loads((rec_dir / "manifest.json").read_text(encoding="utf-8"))
        assert "uuid.uuid1" in manifest["clock_reads"]["apis"]
        assert manifest["entropy_reads"] > 0

        # Host _last_timestamp must be restored on session exit and advance cleanly outside session.
        assert getattr(uuid, "_last_timestamp", None) == sentinel_host_ts
        host_u = uuid.uuid1(node=1, clock_seq=2)
        assert host_u.time == sentinel_host_ts + 1
        assert getattr(uuid, "_last_timestamp", None) == sentinel_host_ts + 1

        # Replay in the SAME interpreter (even after host advanced _last_timestamp) is bit-identical.
        out_rep: dict[str, Any] = {}
        rep = _replay(
            tmp_path / "uuid1_rep",
            rec_dir,
            lambda: _capture_uuids(out_rep),
            seed=17,
        )
        assert rep.status == "pass", rep.failure
        assert rep.event_hash == rec.event_hash
        assert out_rep == out_rec
        assert getattr(uuid, "_last_timestamp", None) == sentinel_host_ts + 1

        # Different epoch preset (y2038 then default) does NOT leak y2038 timestamp into default epoch.
        y2038_out: dict[str, Any] = {}
        r_2038 = _session(tmp_path / "uuid1_2038", seed=5, clock_epoch_preset="y2038").run(
            lambda: _capture_uuids(y2038_out)
        )
        assert r_2038.status == "pass", r_2038.failure
        default_out: dict[str, Any] = {}
        r_default = _session(tmp_path / "uuid1_default", seed=5).run(
            lambda: _capture_uuids(default_out)
        )
        assert r_default.status == "pass", r_default.failure
        assert default_out["times"][0] < y2038_out["times"][0]

        # seed_entropy=True also replays bit-identically and varies with seed for default uuid1().
        ent_a: dict[str, Any] = {}
        ent_b: dict[str, Any] = {}
        ent_other: dict[str, Any] = {}
        ent_dir = tmp_path / "uuid1_ent_rec"
        r_ent = _session(ent_dir, seed=29, seed_entropy=True).run(lambda: _capture_uuids(ent_a))
        assert r_ent.status == "pass", r_ent.failure
        r_ent_rep = _replay(
            tmp_path / "uuid1_ent_rep",
            ent_dir,
            lambda: _capture_uuids(ent_b),
            seed=29,
            seed_entropy=True,
        )
        assert r_ent_rep.status == "pass", r_ent_rep.failure
        assert r_ent_rep.event_hash == r_ent.event_hash
        assert ent_b == ent_a
        r_ent_other = _session(tmp_path / "uuid1_ent_other", seed=71, seed_entropy=True).run(
            lambda: _capture_uuids(ent_other)
        )
        assert r_ent_other.status == "pass", r_ent_other.failure
        assert ent_other["default"] != ent_a["default"]

        # Exception inside session still restores host uuid._last_timestamp.
        def _boom_prog() -> None:
            uuid.uuid1(node=1, clock_seq=2)
            raise RuntimeError("boom-uuid1")

        boom_res = _session(tmp_path / "uuid1_boom", seed=3, suppress_exceptions=True).run(
            _boom_prog
        )
        assert boom_res.status == "fail"
        assert getattr(uuid, "_last_timestamp", None) == sentinel_host_ts + 1

        # uninstall_patches restores uuid.uuid1 and rebound alias and preserved _last_timestamp.
        patch.uninstall_patches()
        assert uuid.uuid1 is _orig.orig_uuid1
        assert alias_mod.uuid1 is _orig.orig_uuid1
        assert getattr(uuid, "_last_timestamp", None) == sentinel_host_ts + 1

        patch.install_patches()
        assert getattr(uuid, "_last_timestamp", None) is None
        patch.uninstall_patches()
        assert getattr(uuid, "_last_timestamp", None) == sentinel_host_ts + 1
    finally:
        patch.uninstall_patches()
        if was_patched:
            patch.install_patches()
        if hasattr(uuid, "_last_timestamp"):
            uuid._last_timestamp = prev_last_ts  # type: ignore[attr-defined]
        sys.modules.pop(alias_mod.__name__, None)

    # Cold-start subprocess test where uuid._last_timestamp starts as None before Session 1.
    cold_script = _write_file(
        tmp_path,
        "z_py_05_cold_replay.py",
        """
        import json
        import sys
        import uuid
        from pathlib import Path
        from rewindpy import runtime

        base = Path(sys.argv[1])
        assert uuid._last_timestamp is None

        def run_once():
            out = []
            def prog():
                out.append(str(uuid.uuid1(node=1, clock_seq=2)))
                out.append(str(uuid.uuid1(node=1, clock_seq=2)))
            return prog, out

        p1, out1 = run_once()
        rec = runtime.RewindSession(
            run_dir=base / "rec",
            mode="run",
            strategy="pct",
            seed=31,
            include_paths=[Path(__file__).parent],
            project_root=Path(__file__).parent,
            unmanaged_block_ms=0,
        ).run(p1)
        assert rec.status == "pass", rec.failure
        assert uuid._last_timestamp is None

        p2, out2 = run_once()
        rep = runtime.RewindSession(
            run_dir=base / "rep",
            mode="replay",
            strategy="pct",
            seed=31,
            parent_schedule_path=base / "rec" / "schedule.bin",
            parent_events_path=base / "rec" / "events.jsonl",
            include_paths=[Path(__file__).parent],
            project_root=Path(__file__).parent,
            unmanaged_block_ms=0,
        ).run(p2)
        assert rep.status == "pass", rep.failure
        assert rep.event_hash == rec.event_hash
        assert out1 == out2
        assert uuid._last_timestamp is None
        print(json.dumps({"uuids": out1, "event_hash": rec.event_hash}))
        """,
    )
    proc = subprocess.run(
        [sys.executable, str(cold_script), str(tmp_path / "cold_uuid1")],
        cwd=str(tmp_path),
        env=_subprocess_env(),
        capture_output=True,
        text=True,
        timeout=20,
    )
    assert proc.returncode == 0, proc.stdout + proc.stderr
    cold_data = json.loads(proc.stdout.strip().splitlines()[-1])
    assert len(cold_data["uuids"]) == 2
