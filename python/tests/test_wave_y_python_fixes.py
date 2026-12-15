"""Regression tests for Wave Y Carbon review findings Y-PY-01 through Y-PY-03."""

from __future__ import annotations

import asyncio
import asyncio.tasks
import json
import os
import secrets
import subprocess
import sys
import tempfile
import textwrap
import types
from pathlib import Path
from typing import Any

import pytest

from rewindpy import _orig, patch, prng, runtime, scheduler, worker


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
# Y-PY-01: secrets.randbelow() arbitrary-size bounds (> 2**64)
# ---------------------------------------------------------------------------


def test_y_py_01_prng_next_bound_arbitrary_size_and_parity() -> None:
    # Edge cases <= 1 do not advance state and return 0.
    for bound in (-5, 0, 1):
        new_state, val = prng.next_bound(42, bound)
        assert new_state == 42
        assert val == 0

    # Existing 64-bit SplitMix64 golden vectors remain unchanged.
    rng = prng.SplitMix64(42)
    for _ in range(5):
        rng.next_u64()
    assert rng.next_bound(3) == 0
    assert rng.next_bound(5) == 0

    # Exact 2**64 boundary succeeds in one u64 step and preserves full 64-bit output.
    s_u64, v_u64 = prng.next_bound(42, 1 << 64)
    exp_s, exp_v = prng.next_u64(42)
    assert (s_u64, v_u64) == (exp_s, exp_v)

    # Arbitrary bounds > 2**64 terminate immediately, stay in [0, bound), and vary across high bits.
    large_bounds = [
        (1 << 64) + 1,
        (1 << 128) - 1,
        1 << 128,
        (1 << 128) + 9876543210123456789,
        10**50,
        1 << 512,
    ]
    for bound in large_bounds:
        r1 = prng.SplitMix64(12345)
        r2 = prng.SplitMix64(12345)
        r3 = prng.SplitMix64(54321)
        draws1 = [r1.next_bound(bound) for _ in range(32)]
        draws2 = [r2.next_bound(bound) for _ in range(32)]
        draws3 = [r3.next_bound(bound) for _ in range(32)]
        assert draws1 == draws2
        assert draws1 != draws3
        assert all(0 <= v < bound for v in draws1)
        # Ensure high bits above 2**64 are exercised when bound has substantial range >= 2**64.
        if bound >= (1 << 65):
            assert any(v >= (1 << 64) for v in draws1), f"no >= 2**64 value for bound={bound}"


def test_y_py_01_secrets_randbelow_large_bounds_and_replay(tmp_path: Path) -> None:
    rebind_map = patch._build_stdlib_rebind_map()
    assert id(_orig.orig_secrets_randbelow) in rebind_map
    assert rebind_map[id(_orig.orig_secrets_randbelow)][1] is patch._rewind_secrets_randbelow

    alias_mod = types.ModuleType("_rewind_y_py_01_secrets_alias")
    alias_mod.randbelow = _orig.orig_secrets_randbelow  # type: ignore[attr-defined]
    alias_mod.orig_randbelow = _orig.orig_secrets_randbelow  # type: ignore[attr-defined]
    sys.modules[alias_mod.__name__] = alias_mod

    was_patched = patch.is_patched()
    try:
        if was_patched:
            patch.uninstall_patches()

        bounds = [
            1,
            (1 << 64) - 1,
            1 << 64,
            (1 << 64) + 1,
            1 << 128,
            (1 << 192) + 42,
            1 << 512,
        ]

        for seed_entropy in (False, True):
            out_a: dict[str, Any] = {}
            out_b: dict[str, Any] = {}
            out_other: dict[str, Any] = {}

            def _run_prog(dest: dict[str, Any]) -> None:
                vals = [secrets.randbelow(b) for b in bounds]
                alias_val = alias_mod.randbelow(1 << 128)  # type: ignore[attr-defined]
                assert secrets.randbelow(True) == 0
                with pytest.raises(ValueError, match="Upper bound must be positive"):
                    secrets.randbelow(0)
                with pytest.raises(ValueError, match="Upper bound must be positive"):
                    secrets.randbelow(-7)
                with pytest.raises(AttributeError):
                    secrets.randbelow(1.5)  # type: ignore[arg-type]
                dest["vals"] = vals
                dest["alias_val"] = alias_val
                dest["orig_preserved"] = alias_mod.orig_randbelow is _orig.orig_secrets_randbelow

            rec_dir = tmp_path / f"rb_rec_ent_{seed_entropy}"
            res_a = _session(
                rec_dir,
                seed=19,
                seed_entropy=seed_entropy,
                record_manifest=True,
            ).run(lambda: _run_prog(out_a))
            assert res_a.status == "pass", res_a.failure
            assert out_a["orig_preserved"] is True
            for b, v in zip(bounds, out_a["vals"]):
                assert 0 <= v < b
            assert 0 <= out_a["alias_val"] < (1 << 128)
            assert any(v >= (1 << 64) for v in out_a["vals"])

            manifest = json.loads((rec_dir / "manifest.json").read_text(encoding="utf-8"))
            assert manifest["entropy_reads"] > 0, manifest

            # Replay produces bit-identical large-bound secrets.randbelow values and event_hash.
            rep_res = _replay(
                tmp_path / f"rb_rep_ent_{seed_entropy}",
                rec_dir,
                lambda: _run_prog(out_b),
                seed=19,
                seed_entropy=seed_entropy,
            )
            assert rep_res.status == "pass", rep_res.failure
            assert rep_res.event_hash == res_a.event_hash
            assert out_b == out_a

            # Different seed produces distinct large-bound outputs.
            res_other = _session(
                tmp_path / f"rb_other_ent_{seed_entropy}",
                seed=77,
                seed_entropy=seed_entropy,
            ).run(lambda: _run_prog(out_other))
            assert res_other.status == "pass", res_other.failure
            assert out_other["vals"] != out_a["vals"]

            patch.uninstall_patches()
            assert secrets.randbelow is _orig.orig_secrets_randbelow
            assert alias_mod.randbelow is _orig.orig_secrets_randbelow
    finally:
        patch.uninstall_patches()
        if was_patched:
            patch.install_patches()
        sys.modules.pop(alias_mod.__name__, None)


# ---------------------------------------------------------------------------
# Y-PY-02: asyncio.as_completed() deterministic ordering & replay
# ---------------------------------------------------------------------------


def test_y_py_02_asyncio_as_completed_determinism_rebind_and_replay(
    tmp_path: Path,
) -> None:
    rebind_map = patch._build_stdlib_rebind_map()
    assert id(_orig.orig_asyncio_as_completed) in rebind_map
    assert rebind_map[id(_orig.orig_asyncio_as_completed)][1] is patch._patched_asyncio_as_completed
    assert id(_orig.orig_asyncio_tasks_as_completed) in rebind_map
    assert rebind_map[id(_orig.orig_asyncio_tasks_as_completed)][1] is patch._patched_asyncio_as_completed

    alias_mod = types.ModuleType("_rewind_y_py_02_as_completed_alias")
    alias_mod.as_completed = _orig.orig_asyncio_as_completed  # type: ignore[attr-defined]
    alias_mod.orig_as_completed = _orig.orig_asyncio_as_completed  # type: ignore[attr-defined]
    sys.modules[alias_mod.__name__] = alias_mod

    was_patched = patch.is_patched()
    try:
        if was_patched:
            patch.uninstall_patches()

        for detect_races in (False, True):
            for collection_shuffle in (False, True):
                observed: dict[str, Any] = {}

                def _prog() -> None:
                    async def _work(label: str, delay: float) -> str:
                        await asyncio.sleep(delay)
                        return label

                    async def _boom() -> str:
                        await asyncio.sleep(0)
                        raise RuntimeError("boom-as-completed")

                    async def _main() -> None:
                        loop = asyncio.get_running_loop()

                        # 1. Already-done futures in reversed list order preserve list order.
                        f1 = loop.create_future()
                        f2 = loop.create_future()
                        f3 = loop.create_future()
                        f4 = loop.create_future()
                        f1.set_result("f1")
                        f2.set_result("f2")
                        f3.set_result("f3")
                        f4.set_result("f4")
                        done_list = [await c for c in asyncio.as_completed([f4, f3, f2, f1])]
                        assert done_list == ["f4", "f3", "f2", "f1"]

                        # 2. Already-done futures in raw set order sort deterministically by creation order.
                        raw_set = _orig.orig_builtins_set((f3, f1, f4, f2))
                        done_set = [await fut for fut in alias_mod.as_completed(raw_set)]  # type: ignore[attr-defined]
                        assert done_set == ["f1", "f2", "f3", "f4"]

                        # 3. Duplicates in ordered input are deduplicated preserving first-seen order.
                        dup_res = [await c for c in asyncio.as_completed([f2, f1, f2])]
                        assert dup_res == ["f2", "f1"]

                        # 4. Unscheduled coroutines via plain `for` and 3.13 `async for`:
                        #    task creation & completion order remain identical across runs/replays.
                        plain_coro_res = [
                            await c
                            for c in asyncio.as_completed(
                                [_work("c0", 0.002), _work("c1", 0.001), _work("c2", 0.003)]
                            )
                        ]
                        assert plain_coro_res == ["c1", "c0", "c2"]

                        sched = scheduler.get_active_scheduler()
                        assert sched is not None
                        async_tasks_yielded: list[tuple[str, str]] = []
                        async for t in asyncio.as_completed(
                            [_work("a0", 0.003), _work("a1", 0.001), _work("a2", 0.002)]
                        ):
                            assert isinstance(t, asyncio.Task)
                            async_tasks_yielded.append((sched.get_asyncio_task_label(t), await t))
                        assert [v for _, v in async_tasks_yielded] == ["a1", "a2", "a0"]

                        # 5. Unordered set of coroutines materializes deterministically.
                        set_coro_res: list[str] = []
                        async for t in asyncio.as_completed(
                            _orig.orig_builtins_set((_work("s2", 0.002), _work("s0", 0.001), _work("s1", 0.003)))
                        ):
                            set_coro_res.append(await t)
                        assert set_coro_res == ["s0", "s2", "s1"]

                        # 6. Empty input and invalid awaitable input match CPython semantics.
                        assert [await c for c in asyncio.as_completed([])] == []
                        empty_async = [f async for f in asyncio.as_completed(())]
                        assert empty_async == []
                        bad_coro = _work("unused", 0)
                        try:
                            with pytest.raises(TypeError, match="iterable of awaitables"):
                                asyncio.as_completed(bad_coro)  # type: ignore[arg-type]
                        finally:
                            bad_coro.close()

                        # 7. Exception propagation in both plain `for` and `async for`.
                        with pytest.raises(RuntimeError, match="boom-as-completed"):
                            for c in asyncio.as_completed([_boom()]):
                                await c
                        with pytest.raises(RuntimeError, match="boom-as-completed"):
                            async for t in asyncio.as_completed([_boom()]):
                                await t

                        # 8. Timeout raises TimeoutError cleanly in both modes.
                        timed_results: list[str] = []
                        with pytest.raises(TimeoutError):
                            for c in asyncio.as_completed(
                                [_work("fast", 0.001), _work("slow", 0.050)],
                                timeout=0.010,
                            ):
                                timed_results.append(await c)
                        assert timed_results == ["fast"]

                        async_timed_results: list[str] = []
                        with pytest.raises(TimeoutError):
                            async for t in asyncio.as_completed(
                                [_work("afast", 0.001), _work("aslow", 0.050)],
                                timeout=0.010,
                            ):
                                async_timed_results.append(await t)
                        assert async_timed_results == ["afast"]

                        observed["plain_coro"] = plain_coro_res
                        observed["async_tasks"] = async_tasks_yielded
                        observed["set_coro"] = set_coro_res
                        observed["orig_preserved"] = (
                            alias_mod.orig_as_completed is _orig.orig_asyncio_as_completed
                        )

                    asyncio.run(_main())

                rec_dir = tmp_path / f"ac_rec_r{int(detect_races)}_cs{int(collection_shuffle)}"
                rec = _session(
                    rec_dir,
                    seed=0,
                    detect_races=detect_races,
                    collection_shuffle=collection_shuffle,
                ).run(_prog)
                assert rec.status == "pass", (detect_races, collection_shuffle, rec.failure)
                assert observed["orig_preserved"] is True
                rec_snapshot = dict(observed)

                observed.clear()
                rep = _replay(
                    tmp_path / f"ac_rep_r{int(detect_races)}_cs{int(collection_shuffle)}",
                    rec_dir,
                    _prog,
                    seed=0,
                    detect_races=detect_races,
                    collection_shuffle=collection_shuffle,
                )
                assert rep.status == "pass", (detect_races, collection_shuffle, rep.failure)
                assert rep.event_hash == rec.event_hash
                assert observed == rec_snapshot

                patch.uninstall_patches()
                assert asyncio.as_completed is _orig.orig_asyncio_as_completed
                assert asyncio.tasks.as_completed is _orig.orig_asyncio_tasks_as_completed
                assert alias_mod.as_completed is _orig.orig_asyncio_as_completed

        # Adversarial raw-set order test: find two futures whose raw CPython set order is reversed.
        def _adv_as_completed_prog() -> None:
            async def _main() -> None:
                loop = asyncio.get_running_loop()
                pool = [loop.create_future() for _ in range(16)]
                for idx_f, pf in enumerate(pool):
                    pf.set_result(idx_f)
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
                raw_adv = _orig.orig_builtins_set((adv_pair[0], adv_pair[1]))
                yielded_plain = [await c for c in asyncio.as_completed(raw_adv)]
                assert yielded_plain == [adv_pair[0].result(), adv_pair[1].result()]
                yielded_async = [f async for f in asyncio.as_completed(raw_adv)]
                assert yielded_async == [adv_pair[0], adv_pair[1]]

            asyncio.run(_main())

        adv_res = _session(tmp_path / "adv_as_completed", seed=0).run(_adv_as_completed_prog)
        assert adv_res.status == "pass", adv_res.failure
    finally:
        patch.uninstall_patches()
        if was_patched:
            patch.install_patches()
        sys.modules.pop(alias_mod.__name__, None)

    # Cross-process determinism: force different ASLR/hash/allocator layouts across subprocesses
    # and verify identical task creation order, completion order, and replay event_hash.
    script_path = _write_file(
        tmp_path,
        "asyncio_as_completed_cross_proc.py",
        """
        import asyncio
        import json
        import sys
        from pathlib import Path
        from rewindpy import runtime, scheduler

        run_dir = Path(sys.argv[1])
        replay_dir = Path(sys.argv[2])
        pad_count = int(sys.argv[3])
        _pad = [object() for _ in range(pad_count)]

        captured = {}
        raw_names = {}

        def prog():
            async def work(tag):
                await asyncio.sleep(0)
                sched = scheduler.get_active_scheduler()
                t = asyncio.current_task()
                return f"{tag}:{sched.get_asyncio_task_label(t)}", f"{tag}:{t.get_name()}"

            async def main():
                loop = asyncio.get_running_loop()
                f1 = loop.create_future()
                f2 = loop.create_future()
                f3 = loop.create_future()
                f1.set_result("F1")
                f2.set_result("F2")
                f3.set_result("F3")

                done_set = [f.result() async for f in asyncio.as_completed({f3, f1, f2})]
                coro_seq = [await c for c in asyncio.as_completed([work("A"), work("B"), work("C")])]
                coro_set = [await t async for t in asyncio.as_completed({work("X"), work("Y"), work("Z")})]
                captured["done_set"] = done_set
                captured["coro_seq"] = [x[0] for x in coro_seq]
                captured["coro_set"] = [x[0] for x in coro_set]
                raw_names["coro_seq"] = [x[1] for x in coro_seq]
                raw_names["coro_set"] = [x[1] for x in coro_set]

            asyncio.run(main())

        rec = runtime.RewindSession(
            run_dir=run_dir,
            mode="run",
            strategy="pct",
            seed=5,
            include_paths=[Path(__file__).parent],
            project_root=Path(__file__).parent,
            unmanaged_block_ms=0,
        ).run(prog)
        assert rec.status == "pass", rec.failure
        rec_out = dict(captured)
        rec_raw = dict(raw_names)

        captured.clear()
        raw_names.clear()
        rep = runtime.RewindSession(
            run_dir=replay_dir,
            mode="replay",
            strategy="pct",
            seed=5,
            parent_schedule_path=run_dir / "schedule.bin",
            parent_events_path=run_dir / "events.jsonl",
            include_paths=[Path(__file__).parent],
            project_root=Path(__file__).parent,
            unmanaged_block_ms=0,
        ).run(prog)
        assert rep.status == "pass", rep.failure
        assert rep.event_hash == rec.event_hash
        assert captured == rec_out
        print(json.dumps({"out": rec_out, "raw": rec_raw, "rep_raw": raw_names, "event_hash": rec.event_hash}))
        """,
    )
    proc_results = []
    for idx, (hashseed, pad) in enumerate([("1", "5"), ("98765", "53")]):
        proc = subprocess.run(
            [
                sys.executable,
                str(script_path),
                str(tmp_path / f"sub_ac_rec_{idx}"),
                str(tmp_path / f"sub_ac_rep_{idx}"),
                pad,
            ],
            cwd=str(tmp_path),
            env=_subprocess_env({"PYTHONHASHSEED": hashseed}),
            capture_output=True,
            text=True,
            timeout=20,
        )
        assert proc.returncode == 0, proc.stdout + proc.stderr
        proc_results.append(json.loads(proc.stdout.strip().splitlines()[-1]))
    assert proc_results[0] == proc_results[1]
    assert proc_results[0]["out"]["done_set"] == ["F1", "F2", "F3"]


# ---------------------------------------------------------------------------
# Y-PY-03: tempfile._name_sequence isolation & same-interpreter replay
# ---------------------------------------------------------------------------


def test_y_py_03_tempfile_name_sequence_session_isolation_and_replay(tmp_path: Path) -> None:
    was_patched = patch.is_patched()
    prev_seq = getattr(tempfile, "_name_sequence", None)
    prev_dir = getattr(tempfile, "tempdir", None)
    try:
        if was_patched:
            patch.uninstall_patches()

        # Pre-populate host tempfile._name_sequence before any RewindSession runs.
        with tempfile.NamedTemporaryFile(dir=tmp_path) as host_f1:
            host_name1 = Path(host_f1.name).name
        host_seq = getattr(tempfile, "_name_sequence", None)
        assert host_seq is not None

        def _capture_tempfiles(target_dir: Path, out: dict[str, Any]) -> None:
            names: list[str] = []
            with tempfile.NamedTemporaryFile(dir=target_dir) as tf1:
                names.append(Path(tf1.name).name)
            with tempfile.NamedTemporaryFile(dir=target_dir) as tf2:
                names.append(Path(tf2.name).name)
            with tempfile.TemporaryDirectory(dir=target_dir) as td:
                names.append(Path(td).name)
            out["names"] = names

        run1_dir = tmp_path / "tf_run1"
        run1_files_dir = tmp_path / "tf_files_1"
        run1_files_dir.mkdir()
        out_run1: dict[str, Any] = {}
        res1 = _session(
            run1_dir,
            seed=17,
            check_state_leak=True,
            record_manifest=True,
        ).run(lambda: _capture_tempfiles(run1_files_dir, out_run1))
        assert res1.status == "pass", res1.failure
        assert len(out_run1["names"]) == 3

        # Host _name_sequence must be restored after session exit and still work cleanly.
        assert getattr(tempfile, "_name_sequence", None) is host_seq
        with tempfile.NamedTemporaryFile(dir=tmp_path) as host_f2:
            host_name2 = Path(host_f2.name).name
        assert host_name2 != host_name1

        # Replay in the SAME interpreter (after host tempfile advanced) must be bit-identical!
        rep_files_dir = tmp_path / "tf_files_rep"
        rep_files_dir.mkdir()
        out_rep: dict[str, Any] = {}
        rep_res = _replay(
            tmp_path / "tf_rep",
            run1_dir,
            lambda: _capture_tempfiles(rep_files_dir, out_rep),
            seed=17,
        )
        assert rep_res.status == "pass", rep_res.failure
        assert rep_res.event_hash == res1.event_hash
        assert out_rep == out_run1
        assert getattr(tempfile, "_name_sequence", None) is host_seq

        # Fresh session with the same seed in the same interpreter matches bit-identically.
        run2_files_dir = tmp_path / "tf_files_2"
        run2_files_dir.mkdir()
        out_run2: dict[str, Any] = {}
        res2 = _session(tmp_path / "tf_run2", seed=17).run(
            lambda: _capture_tempfiles(run2_files_dir, out_run2)
        )
        assert res2.status == "pass", res2.failure
        assert out_run2 == out_run1
        assert res2.event_hash == res1.event_hash

        # Different seed produces distinct temp filenames.
        run3_files_dir = tmp_path / "tf_files_3"
        run3_files_dir.mkdir()
        out_run3: dict[str, Any] = {}
        res3 = _session(tmp_path / "tf_run3", seed=99).run(
            lambda: _capture_tempfiles(run3_files_dir, out_run3)
        )
        assert res3.status == "pass", res3.failure
        assert out_run3["names"] != out_run1["names"]

        # seed_entropy=True also replays bit-identically.
        ent_dir = tmp_path / "tf_ent_rec"
        ent_files_1 = tmp_path / "tf_ent_files_1"
        ent_files_1.mkdir()
        out_ent1: dict[str, Any] = {}
        res_ent1 = _session(ent_dir, seed=23, seed_entropy=True).run(
            lambda: _capture_tempfiles(ent_files_1, out_ent1)
        )
        assert res_ent1.status == "pass", res_ent1.failure

        ent_files_rep = tmp_path / "tf_ent_files_rep"
        ent_files_rep.mkdir()
        out_ent_rep: dict[str, Any] = {}
        res_ent_rep = _replay(
            tmp_path / "tf_ent_rep",
            ent_dir,
            lambda: _capture_tempfiles(ent_files_rep, out_ent_rep),
            seed=23,
            seed_entropy=True,
        )
        assert res_ent_rep.status == "pass", res_ent_rep.failure
        assert res_ent_rep.event_hash == res_ent1.event_hash
        assert out_ent_rep == out_ent1

        # uninstall_patches() restores host _name_sequence even after standalone install_patches().
        patch.uninstall_patches()
        assert getattr(tempfile, "_name_sequence", None) is host_seq

        patch.install_patches()
        assert getattr(tempfile, "_name_sequence", None) is None
        patch.uninstall_patches()
        assert getattr(tempfile, "_name_sequence", None) is host_seq

        # Exception inside session still restores host _name_sequence cleanly.
        def _failing_prog() -> None:
            with tempfile.NamedTemporaryFile(dir=tmp_path):
                pass
            raise RuntimeError("boom-tempfile")

        fail_res = _session(tmp_path / "tf_fail", seed=5, suppress_exceptions=True).run(_failing_prog)
        assert fail_res.status == "fail"
        assert getattr(tempfile, "_name_sequence", None) is host_seq
    finally:
        patch.uninstall_patches()
        if was_patched:
            patch.install_patches()
        if hasattr(tempfile, "_name_sequence"):
            tempfile._name_sequence = prev_seq  # type: ignore[attr-defined]
        if hasattr(tempfile, "tempdir"):
            tempfile.tempdir = prev_dir

    # Cold-start subprocess test where tempfile._name_sequence starts as None before Session 1.
    cold_script = _write_file(
        tmp_path,
        "tempfile_cold_replay.py",
        """
        import json
        import sys
        import tempfile
        from pathlib import Path
        from rewindpy import runtime

        base = Path(sys.argv[1])
        assert tempfile._name_sequence is None

        def run_once(target_dir):
            out = []
            def prog():
                with tempfile.NamedTemporaryFile(dir=target_dir) as f:
                    out.append(Path(f.name).name)
                with tempfile.NamedTemporaryFile(dir=target_dir) as f2:
                    out.append(Path(f2.name).name)
            return prog, out

        d1 = base / "d1"
        d2 = base / "d2"
        d1.mkdir(parents=True)
        d2.mkdir(parents=True)

        p1, out1 = run_once(d1)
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
        assert tempfile._name_sequence is None

        p2, out2 = run_once(d2)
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
        print(json.dumps({"names": out1, "event_hash": rec.event_hash}))
        """,
    )
    proc = subprocess.run(
        [sys.executable, str(cold_script), str(tmp_path / "cold")],
        cwd=str(tmp_path),
        env=_subprocess_env(),
        capture_output=True,
        text=True,
        timeout=20,
    )
    assert proc.returncode == 0, proc.stdout + proc.stderr
    cold_data = json.loads(proc.stdout.strip().splitlines()[-1])
    assert len(cold_data["names"]) == 2
