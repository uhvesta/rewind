"""Regression tests for Wave W Carbon review findings W-PY-01 through W-PY-04."""

from __future__ import annotations

import asyncio
import fcntl
import functools
import hashlib
import json
import os
import subprocess
import sys
import textwrap
import threading
import time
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
# W-PY-01: Asyncio callback descriptors distinguish partial args/kwargs & byte contents
# ---------------------------------------------------------------------------


def test_w_py_01_partial_args_kwargs_and_nested_callbacks_replay_validation(tmp_path: Path) -> None:
    def _make_partial_args_prog(first: str, second: str) -> Any:
        def _prog() -> None:
            async def _main() -> None:
                loop = asyncio.get_running_loop()
                out: list[str] = []
                loop.call_soon(functools.partial(out.append, first))
                loop.call_soon(functools.partial(out.append, second))
                await asyncio.sleep(0)
                assert out == [first, second]

            asyncio.run(_main())

        return _prog

    rec_dir = tmp_path / "partial_args_rec"
    rec = _session(rec_dir, seed=0).run(_make_partial_args_prog("A", "B"))
    assert rec.status == "pass", rec.failure

    exact = _replay(tmp_path / "partial_args_exact", rec_dir, _make_partial_args_prog("A", "B"), seed=0)
    assert exact.status == "pass", exact.failure
    assert exact.event_hash == rec.event_hash

    rev = _replay(tmp_path / "partial_args_rev", rec_dir, _make_partial_args_prog("B", "A"), seed=0)
    assert rev.status == "divergence", rev
    assert rev.failure is not None
    assert rev.failure.kind == "divergence"

    # Bound keywords on functools.partial (including nested partials and call_at timers) must also diverge.
    def _record_kw(out: list[str], *, tag: str) -> None:
        out.append(tag)

    def _make_partial_kw_prog(first: str, second: str, *, use_call_at: bool) -> Any:
        def _prog() -> None:
            async def _main() -> None:
                loop = asyncio.get_running_loop()
                out: list[str] = []
                cb1 = functools.partial(functools.partial(_record_kw, out), tag=first)
                cb2 = functools.partial(functools.partial(_record_kw, out), tag=second)
                if use_call_at:
                    now = loop.time()
                    loop.call_at(now + 0.01, cb1)
                    loop.call_at(now + 0.01, cb2)
                    await asyncio.sleep(0.02)
                else:
                    loop.call_soon(cb1)
                    loop.call_soon(cb2)
                    await asyncio.sleep(0)

            asyncio.run(_main())

        return _prog

    for use_call_at in (False, True):
        tag = "call_at" if use_call_at else "call_soon"
        kw_dir = tmp_path / f"partial_kw_{tag}_rec"
        kw_rec = _session(kw_dir, seed=0).run(_make_partial_kw_prog("alpha", "beta", use_call_at=use_call_at))
        assert kw_rec.status == "pass", kw_rec.failure

        kw_exact = _replay(
            tmp_path / f"partial_kw_{tag}_exact",
            kw_dir,
            _make_partial_kw_prog("alpha", "beta", use_call_at=use_call_at),
            seed=0,
        )
        assert kw_exact.status == "pass", kw_exact.failure
        assert kw_exact.event_hash == kw_rec.event_hash

        kw_rev = _replay(
            tmp_path / f"partial_kw_{tag}_rev",
            kw_dir,
            _make_partial_kw_prog("beta", "alpha", use_call_at=use_call_at),
            seed=0,
        )
        assert kw_rev.status == "divergence", (tag, kw_rev)
        assert kw_rev.failure is not None
        assert kw_rev.failure.kind == "divergence"

    # Partial with >4 bound positional arguments differing only at the 5th arg, or passed as an arg.
    def _sink(*_args: Any) -> None:
        return None

    def _call_cb(cb: Any) -> None:
        cb()

    def _make_many_args_prog(tail_a: str, tail_b: str) -> Any:
        def _prog() -> None:
            async def _main() -> None:
                loop = asyncio.get_running_loop()
                loop.call_soon(_call_cb, functools.partial(_sink, 1, 2, 3, 4, tail_a))
                loop.call_soon(_call_cb, functools.partial(_sink, 1, 2, 3, 4, tail_b))
                await asyncio.sleep(0)

            asyncio.run(_main())

        return _prog

    many_dir = tmp_path / "many_args_rec"
    many_rec = _session(many_dir, seed=0).run(_make_many_args_prog("fifth_a", "fifth_b"))
    assert many_rec.status == "pass", many_rec.failure
    many_rev = _replay(
        tmp_path / "many_args_rev", many_dir, _make_many_args_prog("fifth_b", "fifth_a"), seed=0
    )
    assert many_rev.status == "divergence", many_rev


def test_w_py_01_bytes_bytearray_memoryview_content_digests_prevent_collisions(tmp_path: Path) -> None:
    def _consume(out: list[bytes], payload: Any) -> None:
        out.append(bytes(payload))

    def _make_buf_prog(kind: str, first: bytes, second: bytes, *, via_partial: bool = False) -> Any:
        def _wrap(b: bytes) -> Any:
            if kind == "bytes":
                return b
            if kind == "bytearray":
                return bytearray(b)
            if kind == "memoryview":
                return memoryview(b)
            if kind == "strided_mv":
                padded = bytearray(b"".join(bytes([ch, ord("_")]) for ch in b))
                return memoryview(padded)[::2]
            raise AssertionError(kind)

        def _prog() -> None:
            async def _main() -> None:
                loop = asyncio.get_running_loop()
                out: list[bytes] = []
                p1 = _wrap(first)
                p2 = _wrap(second)
                if via_partial:
                    loop.call_soon(functools.partial(_consume, out, p1))
                    loop.call_soon(functools.partial(_consume, out, p2))
                else:
                    loop.call_soon(_consume, out, p1)
                    loop.call_soon(_consume, out, p2)
                await asyncio.sleep(0)
                assert out == [first, second]

            asyncio.run(_main())

        return _prog

    for kind in ("bytes", "bytearray", "memoryview", "strided_mv"):
        for via_partial in (False, True):
            tag = f"{kind}_{'partial' if via_partial else 'direct'}"
            rec_dir = tmp_path / f"{tag}_rec"
            rec = _session(rec_dir, seed=0).run(
                _make_buf_prog(kind, b"AAA1", b"BBB2", via_partial=via_partial)
            )
            assert rec.status == "pass", (tag, rec.failure)

            exact = _replay(
                tmp_path / f"{tag}_exact",
                rec_dir,
                _make_buf_prog(kind, b"AAA1", b"BBB2", via_partial=via_partial),
                seed=0,
            )
            assert exact.status == "pass", (tag, exact.failure)
            assert exact.event_hash == rec.event_hash

            # Same byte length (4 bytes), reversed contents -> MUST diverge on replay.
            rev = _replay(
                tmp_path / f"{tag}_rev",
                rec_dir,
                _make_buf_prog(kind, b"BBB2", b"AAA1", via_partial=via_partial),
                seed=0,
            )
            assert rev.status == "divergence", (tag, rev)
            assert rev.failure is not None
            assert rev.failure.kind == "divergence"

    # Released memoryview passed to callback descriptor must not crash.
    mv = memoryview(bytearray(b"abc"))
    mv.release()

    def _check_released_mv() -> None:
        sched = scheduler.get_active_scheduler()
        assert sched is not None
        with sched._sched_lock:
            desc = sched._describe_asyncio_arg_locked(mv)
        assert desc == "memoryview(released)"

    mv_res = _session(tmp_path / "mv_rel_run", seed=0).run(_check_released_mv)
    assert mv_res.status == "pass", mv_res.failure


# ---------------------------------------------------------------------------
# W-PY-02: Relative dir_fd operations enforce hermetic FS & manifest recording
# ---------------------------------------------------------------------------


def test_w_py_02_dir_fd_relative_ops_hermetic_and_manifest(tmp_path: Path) -> None:
    assert os.path.exists("/etc/hosts")

    # 1. Pre-opened dir_fd outside workspace/temp: fail_on_unhermetic_fs=True blocks read & write.
    etc_fd = os.open("/etc", os.O_RDONLY)
    try:
        def read_via_dir_fd() -> None:
            fd = os.open("hosts", os.O_RDONLY, dir_fd=etc_fd)
            os.close(fd)

        blocked_read = _session(
            tmp_path / "dir_fd_block_read",
            seed=1,
            fail_on_unhermetic_fs=True,
        ).run(read_via_dir_fd)
        assert blocked_read.status == "fail", blocked_read
        assert blocked_read.failure is not None
        assert "unhermetic filesystem fs.read" in blocked_read.failure.message
        assert "/etc/hosts" in blocked_read.failure.message

        # Write attempt must fail closed BEFORE orig_os_open executes (never PermissionError).
        def write_via_dir_fd() -> None:
            fd = os.open("rewind_w_py_02_should_never_exist", os.O_WRONLY | os.O_CREAT, dir_fd=etc_fd)
            os.close(fd)

        blocked_write = _session(
            tmp_path / "dir_fd_block_write",
            seed=1,
            fail_on_unhermetic_fs=True,
        ).run(write_via_dir_fd)
        assert blocked_write.status == "fail", blocked_write
        assert blocked_write.failure is not None
        assert "RuntimeError" in blocked_write.failure.message
        assert "unhermetic filesystem fs.write" in blocked_write.failure.message

        # Audit mode (hermetic_fs=True, fail_on_unhermetic_fs=False) + manifest recording.
        audit_dir = tmp_path / "dir_fd_audit"
        audit_res = _session(
            audit_dir,
            seed=1,
            hermetic_fs=True,
            fail_on_unhermetic_fs=False,
            record_manifest=True,
        ).run(read_via_dir_fd)
        assert audit_res.status == "pass", audit_res.failure

        events = [
            json.loads(line)
            for line in (audit_dir / "events.jsonl").read_text(encoding="utf-8").splitlines()
            if line.strip()
        ]
        ext_io = [ev for ev in events if ev.get("kind") == "EXTERNAL_IO" and ev.get("op") == "fs.read"]
        assert ext_io, events
        assert any("/etc/hosts" in ev.get("detail", "") for ev in ext_io), ext_io

        manifest = json.loads((audit_dir / "manifest.json").read_text(encoding="utf-8"))
        assert "fs:outside_project" in manifest["capabilities"], manifest
        expected_sha = hashlib.sha256(Path("/etc/hosts").read_bytes()).hexdigest()
        matched_reads = [f for f in manifest["files_read"] if f["sha256"] == expected_sha]
        assert matched_reads, manifest["files_read"]
    finally:
        os.close(etc_fd)

    # 2. Allowed dir_fd inside workspace/temp succeeds under fail_on_unhermetic_fs=True,
    #    while relative '..' escape out of workspace/temp is blocked.
    work_dir = tmp_path / "ws"
    work_dir.mkdir()
    (work_dir / "inside.txt").write_text("ok", encoding="utf-8")
    escape_rel = os.path.relpath("/etc/hosts", work_dir)
    ws_fd = os.open(work_dir, os.O_RDONLY)
    try:
        def inside_ok() -> None:
            fd = os.open("inside.txt", os.O_RDONLY, dir_fd=ws_fd)
            assert os.read(fd, 8) == b"ok"
            os.close(fd)

        ok_res = _session(
            tmp_path / "ws_ok",
            seed=1,
            fail_on_unhermetic_fs=True,
            record_manifest=True,
        ).run(inside_ok)
        assert ok_res.status == "pass", ok_res.failure

        def relative_escape() -> None:
            fd = os.open(escape_rel, os.O_RDONLY, dir_fd=ws_fd)
            os.close(fd)

        esc_res = _session(
            tmp_path / "ws_escape",
            seed=1,
            fail_on_unhermetic_fs=True,
        ).run(relative_escape)
        assert esc_res.status == "fail", esc_res
        assert esc_res.failure is not None
        assert "unhermetic filesystem fs.read" in esc_res.failure.message
        assert "/etc/hosts" in esc_res.failure.message

        # Sibling dir_fd operations (unlink, mkdir, rename) also enforce hermetic FS on relative paths.
        def relative_unlink_escape() -> None:
            os.unlink(escape_rel, dir_fd=ws_fd)

        unlink_esc = _session(
            tmp_path / "ws_unlink_esc",
            seed=1,
            fail_on_unhermetic_fs=True,
        ).run(relative_unlink_escape)
        assert unlink_esc.status == "fail", unlink_esc
        assert unlink_esc.failure is not None
        assert "unhermetic filesystem fs.delete" in unlink_esc.failure.message
    finally:
        os.close(ws_fd)


def test_w_py_02_dir_fd_fallback_tracked_table_and_fail_closed(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    # Disable F_GETPATH and /proc/self/fd resolution to exercise both tracked-table fallback & fail-closed.
    real_fcntl = fcntl.fcntl
    real_readlink = os.readlink

    def _no_getpath(fd: int, cmd: int, arg: Any = 0) -> Any:
        if hasattr(fcntl, "F_GETPATH") and cmd == fcntl.F_GETPATH:
            raise OSError(22, "F_GETPATH disabled for test")
        return real_fcntl(fd, cmd, arg)

    def _no_proc_readlink(path: Any, *args: Any, **kwargs: Any) -> Any:
        if str(path).startswith("/proc/self/fd/"):
            raise FileNotFoundError(str(path))
        return real_readlink(path, *args, **kwargs)

    monkeypatch.setattr(fcntl, "fcntl", _no_getpath)
    monkeypatch.setattr(os, "readlink", _no_proc_readlink)

    # A) Opened via patched os.open inside session -> resolved via tracked fd-to-path table.
    def tracked_outside_open() -> None:
        etc_fd = os.open("/etc", os.O_RDONLY)
        try:
            fd = os.open("hosts", os.O_RDONLY, dir_fd=etc_fd)
            os.close(fd)
        finally:
            os.close(etc_fd)

    tracked_res = _session(
        tmp_path / "tracked_audit",
        seed=1,
        hermetic_fs=True,
        fail_on_unhermetic_fs=False,
        record_manifest=True,
    ).run(tracked_outside_open)
    assert tracked_res.status == "pass", tracked_res.failure
    manifest = json.loads((tmp_path / "tracked_audit" / "manifest.json").read_text(encoding="utf-8"))
    assert "fs:outside_project" in manifest["capabilities"]
    assert any(entry["path"].endswith("/etc/hosts") for entry in manifest["files_read"]), manifest

    # B) Unresolvable dir_fd (opened via orig_os_open before session, with F_GETPATH & /proc disabled)
    #    must fail closed when fail_on_unhermetic_fs=True BEFORE orig_os_open runs.
    raw_etc_fd = _orig.orig_os_open("/etc", os.O_RDONLY)
    try:
        orig_open_called = False
        orig_open_fn = _orig.orig_os_open

        def _spy_open(path: Any, flags: int, mode: int = 0o777, *, dir_fd: int | None = None) -> int:
            nonlocal orig_open_called
            if dir_fd == raw_etc_fd:
                orig_open_called = True
            return orig_open_fn(path, flags, mode, dir_fd=dir_fd)

        monkeypatch.setattr(_orig, "orig_os_open", _spy_open)

        def unresolvable_read() -> None:
            fd = os.open("hosts", os.O_RDONLY, dir_fd=raw_etc_fd)
            os.close(fd)

        closed_res = _session(
            tmp_path / "unresolvable_fail_closed",
            seed=1,
            fail_on_unhermetic_fs=True,
        ).run(unresolvable_read)
        assert closed_res.status == "fail", closed_res
        assert closed_res.failure is not None
        assert "RuntimeError" in closed_res.failure.message
        assert "unhermetic filesystem fs.read" in closed_res.failure.message
        assert orig_open_called is False
    finally:
        _orig.orig_os_close(raw_etc_fd)

    # C) Uninstalled patches restore os.open and os.close cleanly.
    was_patched = patch.is_patched()
    try:
        patch.uninstall_patches()
        assert os.open is _orig.orig_os_open
        assert os.close is _orig.orig_os_close
    finally:
        if was_patched:
            patch.install_patches()


# ---------------------------------------------------------------------------
# W-PY-03: Step-budget exhaustion never masks replay divergence
# ---------------------------------------------------------------------------


def test_w_py_03_step_budget_exhaustion_does_not_mask_replay_divergence(tmp_path: Path) -> None:
    # 1. Parent runs 3 asyncio turns cleanly; variant diverges on callback at step 3 AND
    #    exceeds max_steps=3 on the next turn. Replay must report divergence, not step_budget_exhausted.
    def _make_async_prog(cb_tag: str, extra_turn: bool) -> Any:
        def _prog() -> None:
            async def _main() -> None:
                loop = asyncio.get_running_loop()
                seen: list[str] = []
                loop.call_soon(seen.append, "step1")
                await asyncio.sleep(0)
                loop.call_soon(seen.append, cb_tag)
                await asyncio.sleep(0)
                if extra_turn:
                    loop.call_soon(seen.append, "extra")
                    await asyncio.sleep(0)

            asyncio.run(_main())

        return _prog

    parent_dir = tmp_path / "parent_ok"
    parent_res = _session(parent_dir, seed=0, max_steps=20).run(_make_async_prog("A", extra_turn=False))
    assert parent_res.status == "pass", parent_res.failure
    assert parent_res.steps >= 2

    # Replay a divergent variant with max_steps == parent_res.steps so step budget is exhausted
    # right after the mismatched callback event.
    div_res = _replay(
        tmp_path / "div_vs_max_steps",
        parent_dir,
        _make_async_prog("B", extra_turn=True),
        seed=0,
        max_steps=parent_res.steps,
    )
    assert div_res.status == "divergence", div_res
    assert div_res.failure is not None
    assert div_res.failure.kind == "divergence"

    # 2. Divergent variant that matches prefix up to max_steps < parent.steps (hitting _abort_max_steps_locked
    #    where parent kept running) must also report divergence rather than step_budget_exhausted.
    def lock_loop(n: int) -> None:
        lk = threading.Lock()
        for _ in range(n):
            with lk:
                pass

    long_dir = tmp_path / "parent_long"
    long_res = _session(long_dir, seed=1, max_steps=100).run(lambda: lock_loop(6))
    assert long_res.status == "pass", long_res.failure
    assert long_res.steps >= 6

    short_budget_div = _replay(
        tmp_path / "short_budget_div",
        long_dir,
        lambda: lock_loop(6),
        seed=1,
        max_steps=3,
    )
    assert short_budget_div.status == "divergence", short_budget_div
    assert short_budget_div.failure is not None
    assert short_budget_div.failure.kind == "divergence"

    # 3. Genuine step_budget_exhausted parent replayed with same max_steps STILL reproduces step_budget_exhausted.
    budget_orig_dir = tmp_path / "budget_orig"
    budget_orig = _session(budget_orig_dir, seed=1, max_steps=4).run(lambda: lock_loop(10))
    assert budget_orig.status == "timeout", budget_orig
    assert budget_orig.failure is not None
    assert budget_orig.failure.kind == "step_budget_exhausted"

    budget_rep = _replay(
        tmp_path / "budget_rep",
        budget_orig_dir,
        lambda: lock_loop(10),
        seed=1,
        max_steps=4,
    )
    assert budget_rep.status == "timeout", budget_rep
    assert budget_rep.failure is not None
    assert budget_rep.failure.kind == "step_budget_exhausted"
    assert budget_rep.event_hash == budget_orig.event_hash

    # 4. pick_asyncio_ready_index step-budget check also prioritizes _prefix_validator.mismatch.
    def _make_chaos_prog(first: str, second: str, extra: bool) -> Any:
        def _prog() -> None:
            async def _main() -> None:
                loop = asyncio.get_running_loop()
                out: list[str] = []
                loop.call_soon(out.append, first)
                loop.call_soon(out.append, second)
                await asyncio.sleep(0)
                if extra:
                    loop.call_soon(out.append, "x")
                    loop.call_soon(out.append, "y")
                    await asyncio.sleep(0)

            asyncio.run(_main())

        return _prog

    chaos_dir = tmp_path / "chaos_parent"
    chaos_res = _session(
        chaos_dir,
        seed=1,
        max_steps=50,
        fault_inject=("asyncio-order-chaos",),
    ).run(_make_chaos_prog("A", "B", extra=False))
    assert chaos_res.status == "pass", chaos_res.failure

    chaos_div = _replay(
        tmp_path / "chaos_div",
        chaos_dir,
        _make_chaos_prog("B", "A", extra=True),
        seed=1,
        max_steps=chaos_res.steps,
        fault_inject=("asyncio-order-chaos",),
    )
    assert chaos_div.status == "divergence", chaos_div
    assert chaos_div.failure is not None
    assert chaos_div.failure.kind == "divergence"

    # 5. Direct finish() verification: timeout status with recorded mismatch promotes to divergence.
    def _timeout_after_mismatch() -> None:
        sched = scheduler.get_active_scheduler()
        assert sched is not None
        with sched._sched_lock:
            assert sched._prefix_validator is not None
            sched._prefix_validator.mismatch = (1, "expected_ev", "actual_ev")
            sched.result_status = "timeout"
            sched.failure_info = scheduler.FailureInfo(
                kind="step_budget_exhausted",
                message="Exceeded maxSteps",
                step=1,
            )

    res = _replay(tmp_path / "direct_fin_run", parent_dir, _timeout_after_mismatch, seed=0)
    assert res.status == "divergence", res
    assert res.failure is not None
    assert res.failure.kind == "divergence"
    assert res.failure.divergence is not None
    assert res.failure.divergence.step == 1


# ---------------------------------------------------------------------------
# W-PY-04: clock_gettime, clock_gettime_ns, strftime virtualized + rebound + restored
# ---------------------------------------------------------------------------


def test_w_py_04_clock_gettime_and_strftime_virtualized_and_restored(tmp_path: Path) -> None:
    rebind_map = patch._build_stdlib_rebind_map()
    assert id(_orig.orig_strftime) in rebind_map
    assert rebind_map[id(_orig.orig_strftime)][0] is _orig.orig_strftime
    if _orig.orig_clock_gettime is not None:
        assert id(_orig.orig_clock_gettime) in rebind_map
    if _orig.orig_clock_gettime_ns is not None:
        assert id(_orig.orig_clock_gettime_ns) in rebind_map

    alias_mod = types.ModuleType("_rewind_w_py_04_time_aliases")
    alias_mod.strftime = _orig.orig_strftime  # type: ignore[attr-defined]
    alias_mod.orig_strftime = _orig.orig_strftime  # type: ignore[attr-defined]
    if _orig.orig_clock_gettime is not None:
        alias_mod.clock_gettime = _orig.orig_clock_gettime  # type: ignore[attr-defined]
        alias_mod.real_clock_gettime = _orig.orig_clock_gettime  # type: ignore[attr-defined]
    if _orig.orig_clock_gettime_ns is not None:
        alias_mod.clock_gettime_ns = _orig.orig_clock_gettime_ns  # type: ignore[attr-defined]
    sys.modules[alias_mod.__name__] = alias_mod

    was_patched = patch.is_patched()
    try:
        if was_patched:
            patch.uninstall_patches()

        observed: dict[str, Any] = {}
        mono_clocks = [
            getattr(time, name)
            for name in (
                "CLOCK_MONOTONIC",
                "CLOCK_MONOTONIC_RAW",
                "CLOCK_MONOTONIC_COARSE",
                "CLOCK_UPTIME_RAW",
                "CLOCK_BOOTTIME",
            )
            if hasattr(time, name)
        ]

        def _prog() -> None:
            rt_0 = time.clock_gettime(time.CLOCK_REALTIME)
            rt_ns_0 = time.clock_gettime_ns(time.CLOCK_REALTIME)
            alias_rt_0 = alias_mod.clock_gettime(time.CLOCK_REALTIME)  # type: ignore[attr-defined]
            alias_rt_ns_0 = alias_mod.clock_gettime_ns(time.CLOCK_REALTIME)  # type: ignore[attr-defined]
            mono_0 = {cid: time.clock_gettime(cid) for cid in mono_clocks}
            mono_ns_0 = {cid: time.clock_gettime_ns(cid) for cid in mono_clocks}
            sf_0 = time.strftime("%Y-%m-%d %H:%M:%S")
            sf_alias_0 = alias_mod.strftime("%Y")  # type: ignore[attr-defined]
            sf_explicit = time.strftime("%Y-%m-%d", (2001, 2, 3, 4, 5, 6, 5, 34, 0))

            time.sleep(10.0)

            rt_1 = time.clock_gettime(time.CLOCK_REALTIME)
            rt_ns_1 = time.clock_gettime_ns(time.CLOCK_REALTIME)
            mono_1 = {cid: time.clock_gettime(cid) for cid in mono_clocks}
            mono_ns_1 = {cid: time.clock_gettime_ns(cid) for cid in mono_clocks}
            sf_1 = time.strftime("%Y-%m-%d %H:%M:%S")

            observed.update(
                {
                    "rt_0": rt_0,
                    "rt_ns_0": rt_ns_0,
                    "alias_rt_0": alias_rt_0,
                    "alias_rt_ns_0": alias_rt_ns_0,
                    "rt_1": rt_1,
                    "rt_ns_1": rt_ns_1,
                    "mono_0": mono_0,
                    "mono_ns_0": mono_ns_0,
                    "mono_1": mono_1,
                    "mono_ns_1": mono_ns_1,
                    "sf_0": sf_0,
                    "sf_alias_0": sf_alias_0,
                    "sf_explicit": sf_explicit,
                    "sf_1": sf_1,
                    "orig_sf_preserved": alias_mod.orig_strftime is _orig.orig_strftime,
                    "real_cg_preserved": (
                        alias_mod.real_clock_gettime is _orig.orig_clock_gettime
                        if _orig.orig_clock_gettime is not None
                        else True
                    ),
                }
            )

        run_dir = tmp_path / "clock_run"
        wall_t0 = _orig.orig_monotonic()
        res = _session(
            run_dir,
            seed=1,
            clock_epoch_preset="y2038",
            record_manifest=True,
        ).run(_prog)
        wall_elapsed = _orig.orig_monotonic() - wall_t0
        assert res.status == "pass", res.failure
        assert wall_elapsed < 3.0, f"sleep leaked to wall time: {wall_elapsed:.2f}s"

        assert observed["sf_alias_0"] == "2038"
        assert observed["sf_0"].startswith("2038-")
        assert observed["sf_1"] != observed["sf_0"]
        assert observed["sf_explicit"] == "2001-02-03"
        assert observed["rt_0"] == pytest.approx(observed["alias_rt_0"], rel=0, abs=1e-9)
        assert observed["rt_ns_0"] == observed["alias_rt_ns_0"]
        assert observed["rt_1"] - observed["rt_0"] >= 10.0
        assert observed["rt_ns_1"] - observed["rt_ns_0"] >= 10_000_000_000
        assert _orig.orig_localtime(observed["rt_0"]).tm_year == 2038

        for cid in mono_clocks:
            assert observed["mono_1"][cid] - observed["mono_0"][cid] >= 10.0
            assert observed["mono_ns_1"][cid] - observed["mono_ns_0"][cid] >= 10_000_000_000

        assert observed["orig_sf_preserved"] is True
        assert observed["real_cg_preserved"] is True

        manifest = json.loads((run_dir / "manifest.json").read_text(encoding="utf-8"))
        assert "time.clock_gettime" in manifest["clock_reads"]["apis"]
        assert "time.clock_gettime_ns" in manifest["clock_reads"]["apis"]
        assert "time.strftime" in manifest["clock_reads"]["apis"]

        # Explicit tuple passed to time.strftime must NOT record a clock read.
        explicit_only_dir = tmp_path / "explicit_strftime_only"
        explicit_res = _session(
            explicit_only_dir,
            seed=1,
            record_manifest=True,
        ).run(lambda: time.strftime("%Y-%m-%d", (2001, 2, 3, 4, 5, 6, 5, 34, 0)))
        assert explicit_res.status == "pass", explicit_res.failure
        explicit_manifest = json.loads((explicit_only_dir / "manifest.json").read_text(encoding="utf-8"))
        assert "time.strftime" not in explicit_manifest["clock_reads"]["apis"]

        # Verify uninstall_patches() restored time.* and rebound module aliases.
        patch.uninstall_patches()
        assert time.strftime is _orig.orig_strftime
        assert alias_mod.strftime is _orig.orig_strftime  # type: ignore[attr-defined]
        if _orig.orig_clock_gettime is not None:
            assert time.clock_gettime is _orig.orig_clock_gettime
            assert alias_mod.clock_gettime is _orig.orig_clock_gettime  # type: ignore[attr-defined]
        if _orig.orig_clock_gettime_ns is not None:
            assert time.clock_gettime_ns is _orig.orig_clock_gettime_ns
            assert alias_mod.clock_gettime_ns is _orig.orig_clock_gettime_ns  # type: ignore[attr-defined]

        # Explicit None for t still raises TypeError matching CPython.
        patch.install_patches()
        try:
            with pytest.raises(TypeError):
                time.strftime("%Y", None)  # type: ignore[arg-type]
        finally:
            patch.uninstall_patches()
    finally:
        patch.uninstall_patches()
        if was_patched:
            patch.install_patches()
        sys.modules.pop(alias_mod.__name__, None)

    # Also verify pre-imported aliases work inside a marker-only pytest subprocess and restore cleanly.
    _write_file(
        tmp_path,
        "test_clock_aliases_pytest.py",
        """
        import time
        from time import clock_gettime, clock_gettime_ns, strftime
        import pytest

        orig_strftime = strftime
        real_clock_gettime = clock_gettime

        @pytest.mark.rewind(seeds=2, clock_epoch_preset="y2038")
        def test_preimported_clock_apis():
            assert strftime("%Y") == "2038"
            t0 = clock_gettime(time.CLOCK_REALTIME)
            m0 = clock_gettime_ns(time.CLOCK_MONOTONIC)
            time.sleep(5.0)
            t1 = clock_gettime(time.CLOCK_REALTIME)
            m1 = clock_gettime_ns(time.CLOCK_MONOTONIC)
            assert t1 - t0 >= 5.0
            assert m1 - m0 >= 5_000_000_000
            assert time.localtime(t0).tm_year == 2038

        def test_unmarked_restored():
            assert strftime is orig_strftime
            assert clock_gettime is real_clock_gettime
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
