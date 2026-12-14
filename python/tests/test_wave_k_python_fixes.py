"""Regression tests for Wave K Carbon Python findings (K-PY-01..14)."""

from __future__ import annotations

import asyncio
import collections
import concurrent.futures
import dis
import functools
import gc
import hashlib
import importlib.util
import json
import os
import shutil
import subprocess
import sys
import sysconfig
import threading
import types
import unittest
import weakref
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest

from rewindpy import (
    _orig,
    capsule_v2,
    detectors_sota,
    native_bridge,
    patch,
    protocol,
    runtime,
    worker,
)
from rewindpy.bytecode_engine import ACTION_MEM_TRACE, build_action_bitmap
from rewindpy.capsule_v2 import CapsuleV2, CapsuleV2Recorder
from rewindpy.detectors_sota import (
    SotaRuntimeConfig,
    WireFrameNetController,
    _decode_wire_payload,
    get_active_wire_controller,
    get_sota_config,
    reset_sota_detectors,
    set_sota_config,
)
from rewindpy.native_bridge import CodeActionTable, _IdentityWeakCache
from rewindpy.protocol import EventWriter, ScheduleWriter, encode_uleb128, load_parent_events
from rewindpy.runtime import RewindSession
from rewindpy.scheduler import RewindScheduler, normalize_subscript_key


@pytest.fixture(autouse=True)
def _clean_wave_k_state():
    was_patched = patch._PATCHED
    prev_sota = get_sota_config()
    prev_rec = capsule_v2.get_active_capsule_recorder()
    patch.uninstall_patches()
    reset_sota_detectors()
    set_sota_config(SotaRuntimeConfig())
    get_active_wire_controller().clear()
    capsule_v2.set_active_capsule_recorder(None)
    try:
        yield
    finally:
        capsule_v2.set_active_capsule_recorder(prev_rec)
        try:
            reset_sota_detectors()
            set_sota_config(prev_sota)
        except Exception:
            set_sota_config(SotaRuntimeConfig())
        get_active_wire_controller().clear()
        patch.uninstall_patches()
        if was_patched:
            patch.install_patches()


def _load_native_c_module(tmp_path_factory: pytest.TempPathFactory) -> Any:
    if native_bridge._native_mod is not None and hasattr(
        native_bridge._native_mod, "RewindBitmapTable"
    ):
        return native_bridge._native_mod

    repo_root = Path(__file__).resolve().parents[2]
    c_src = repo_root / "python" / "native" / "rewindpy_native.c"
    if not c_src.exists():
        for candidate in (repo_root / "bazel-bin" / "python" / "rewindpy_native.so",):
            if candidate.exists():
                spec = importlib.util.spec_from_file_location("rewindpy_native", candidate)
                if spec is not None and spec.loader is not None:
                    mod = importlib.util.module_from_spec(spec)
                    spec.loader.exec_module(mod)
                    return mod
        pytest.skip("rewindpy_native.c / .so unavailable inside Bazel sandbox runfiles")

    cc = os.environ.get("CC") or shutil.which("cc") or shutil.which("clang") or shutil.which("gcc")
    if not cc:
        pytest.skip("C compiler unavailable for compiling rewindpy_native.c")

    inc = sysconfig.get_path("include")
    ext_suffix = sysconfig.get_config_var("EXT_SUFFIX") or ".so"
    out_dir = tmp_path_factory.mktemp("native_c_wave_k")
    out_so = out_dir / f"rewindpy_native{ext_suffix}"
    cmd = [
        cc,
        "-std=c11",
        "-Wall",
        "-Wextra",
        "-Werror",
        "-shared",
        "-fPIC",
        f"-I{inc}",
        str(c_src),
        "-o",
        str(out_so),
    ]
    if sys.platform == "darwin":
        cmd.extend(["-undefined", "dynamic_lookup"])
    subprocess.run(cmd, check=True, capture_output=True, text=True)
    spec = importlib.util.spec_from_file_location("rewindpy_native", out_so)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def _make_sched(tmp_path: Path, *, seed: int = 1, detect_races: bool = False) -> RewindScheduler:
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
        unmanaged_block_ms=0,
        record_manifest=False,
    )


# ---------------------------------------------------------------------------
# K-PY-01: _decode_wire_payload recognizes payloadBytes & validates bytes
# ---------------------------------------------------------------------------


def test_k_py_01_decode_wire_payload_recognizes_payloadBytes_and_validates_bytes() -> None:
    assert _decode_wire_payload({"payloadBytes": [72, 105, 33]}) == b"Hi!"
    assert _decode_wire_payload({"payload_bytes": [65, 66]}) == b"AB"
    assert _decode_wire_payload({"payload": [1, 2, 255]}) == b"\x01\x02\xff"
    assert _decode_wire_payload({"payloadBytes": b"raw"}) == b"raw"
    assert _decode_wire_payload({"payload_hex": "deadbeef"}) == b"\xde\xad\xbe\xef"
    assert _decode_wire_payload({"payload_b64": "aGVsbG8="}) == b"hello"

    # Precedence matches CapsuleV2.from_dict / wire format without silently substituting b"".
    assert _decode_wire_payload({"payloadBytes": []}) == b""
    assert _decode_wire_payload({"payloadBytes": [65], "payload": [66]}) == b"A"

    for bad_val in ([256], [-1], [True], ["x"], [1.5], 123):
        for bad_field in ("payloadBytes", "payload_bytes", "payload"):
            with pytest.raises(ValueError):
                _decode_wire_payload({bad_field: bad_val})
    with pytest.raises(ValueError):
        _decode_wire_payload({"payloadBytes": "not-a-list"})

    # WireFrameNetController JSON replay with payloadBytes replays exact bytes (not b"").
    ctrl = WireFrameNetController()
    ctrl.load_replay_frames(
        [
            {
                "connId": 1,
                "protocol": "TCP",
                "direction": "INBOUND",
                "seq": 0,
                "payloadBytes": [80, 79, 78, 71],
            }
        ]
    )
    sock = SimpleNamespace()
    assert ctrl.replay_recv(sock, 16) == b"PONG"
    ctrl.validate_session_complete()

    # CapsuleV2.from_dict uses the same strict byte validation.
    with pytest.raises(ValueError, match="out of range"):
        CapsuleV2.from_dict(
            {
                "schemaVersion": "rewind-capsule/v2",
                "wireFrames": [
                    {
                        "connId": 1,
                        "protocol": "TCP",
                        "direction": "INBOUND",
                        "seq": 0,
                        "payloadBytes": [300],
                    }
                ],
            }
        )


# ---------------------------------------------------------------------------
# K-PY-02: freeze_on_failure samples threads outside recorder lock
# ---------------------------------------------------------------------------


def test_k_py_02_freeze_on_failure_releases_lock_before_sampling_threads(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    out_path = tmp_path / "frozen.bin"
    rec = CapsuleV2Recorder(output_path=out_path, master_entropy_seed=11)
    assert type(rec._lock) is type(_orig.orig_Lock())

    rec.begin_test("test_reentrant_alive")
    rec.record_env_var("K_ENV", "BEFORE")
    rec.record_file_read("src/before.py")

    lock_held_during_sample: list[bool] = []
    hook_errors: list[BaseException] = []
    other_thread_saw_frozen: list[bool] = []
    reentrant_freeze_ret: list[Any] = []

    concurrent_freeze_out: list[Any] = []
    concurrent_freeze_thread: list[Any] = []

    class HookedThread:
        def __init__(self) -> None:
            self.ident = 424242
            self.name = "HookedAliveThread"

        def is_alive(self) -> bool:
            # Verify the recorder lock is NOT held while iterating/calling Thread.is_alive().
            acquired = rec._lock.acquire(blocking=False)
            lock_held_during_sample.append(not acquired)
            if acquired:
                rec._lock.release()
            try:
                # Re-entrant always-on hooks from inside Thread.is_alive() must NEVER deadlock.
                rec.record_env_var("K_ENV", "AFTER_DURING_SAMPLE")
                rec.record_file_read("src/during_sample.py")
                rec.record_sync(
                    thread_id=2,
                    op_kind=capsule_v2.SyncOpKind.LOCK,
                    resource_id=9,
                    site_id=1,
                )
                # Same-thread re-entrant freeze_on_failure returns snapshot without deadlocking.
                reentrant_cap = rec.freeze_on_failure(
                    target_id="nested",
                    exception_class="RuntimeError",
                    message="nested",
                    sample_threads=False,
                )
                reentrant_freeze_ret.append(reentrant_cap)

                def _probe_other_thread() -> None:
                    other_thread_saw_frozen.append(rec.is_frozen)
                    # Calling record_env_var while frozen must not deadlock either.
                    rec.record_env_var("K_OTHER", "IGNORED")

                t = _orig.orig_Thread(target=_probe_other_thread)
                t.start()
                t.join(timeout=2.0)
                assert not t.is_alive()

                def _concurrent_freeze() -> None:
                    concurrent_freeze_out.append(
                        rec.freeze_on_failure(
                            target_id="concurrent",
                            exception_class="RuntimeError",
                            message="concurrent",
                            sample_threads=False,
                        )
                    )

                tc = _orig.orig_Thread(target=_concurrent_freeze)
                tc.start()
                concurrent_freeze_thread.append(tc)
            except BaseException as exc:
                hook_errors.append(exc)
            return True

    fake_t = HookedThread()
    monkeypatch.setattr(_orig, "orig_enumerate", lambda: [fake_t])

    cap = rec.freeze_on_failure(
        target_id="test_reentrant_alive",
        exception_class="AssertionError",
        message="boom",
        sample_threads=True,
    )
    for tc in concurrent_freeze_thread:
        tc.join(timeout=2.0)
        assert not tc.is_alive()

    assert hook_errors == []
    assert lock_held_during_sample == [False]
    assert other_thread_saw_frozen == [True]
    assert len(reentrant_freeze_ret) == 1 and isinstance(reentrant_freeze_ret[0], CapsuleV2)
    assert reentrant_freeze_ret[0].failure_anchor.sampled_threads == []
    assert concurrent_freeze_out == [cap]
    assert cap.failure_anchor.sampled_threads
    assert cap.failure_anchor.sampled_threads[0].name == "HookedAliveThread"
    assert cap.env_file_table.env_vars["K_ENV"] == "BEFORE"
    assert "K_OTHER" not in cap.env_file_table.env_vars
    assert cap.env_file_table.workspace_files_read == ["src/before.py"]
    assert rec.flush_frozen() == out_path


# ---------------------------------------------------------------------------
# K-PY-03: Reject unconsumed generator / asyncgen / awaitable / return values in pytest
# ---------------------------------------------------------------------------


def test_k_py_03_pytest_rejects_unconsumed_returns_and_promotes_return_not_none(
    tmp_path: Path, recwarn: pytest.WarningsRecorder
) -> None:
    test_file = tmp_path / "test_k_py_03_cases.py"
    test_file.write_text(
        """
import asyncio
import functools

HITS = []

class CustomAwaitable:
    def __await__(self):
        yield
        return "done"

async def _unused_coro():
    HITS.append("unused_coro_body")
    return 1

def test_generator_fn():
    HITS.append("gen_body")
    yield 1

async def test_async_generator_fn():
    HITS.append("asyncgen_body")
    yield 1

def test_returns_generator():
    return (x for x in [1, 2])

def test_returns_coroutine():
    return _unused_coro()

def test_returns_custom_awaitable():
    return CustomAwaitable()

def test_returns_non_none_bool():
    return False

def _sync_adapter_ok(coro_fn):
    @functools.wraps(coro_fn)
    def wrapper():
        return asyncio.run(coro_fn())
    return wrapper

@_sync_adapter_ok
async def test_sync_adapter_ok():
    await asyncio.sleep(0)
    HITS.append("sync_adapter_ran")

async def test_plain_unawaited_coro():
    assert False

def test_ok_body():
    HITS.append("ok_body")
""",
        encoding="utf-8",
    )

    bad_targets = (
        "test_k_py_03_cases.py::test_generator_fn",
        "test_k_py_03_cases.py::test_async_generator_fn",
        "test_k_py_03_cases.py::test_returns_generator",
        "test_k_py_03_cases.py::test_returns_coroutine",
        "test_k_py_03_cases.py::test_returns_custom_awaitable",
        "test_k_py_03_cases.py::test_returns_non_none_bool",
    )
    for target in bad_targets:
        for extra in ("", " -p rewindpy.pytest_plugin"):
            full_target = target + extra
            fn, inc = worker._build_target_callable(
                SimpleNamespace(target_kind="pytest", target=full_target), tmp_path
            )
            res = RewindSession(
                run_dir=tmp_path / f"run_{target.split('::')[-1]}_{bool(extra)}",
                seed=1,
                include_paths=inc,
                project_root=tmp_path,
                track_target_reached=True,
                target_name=full_target,
                suppress_exceptions=True,
            ).run(fn)
            assert res.status == "harness_error", (full_target, res)
            assert res.failure is not None and res.failure.kind == "harness_error", (
                full_target,
                res,
            )
            assert res.target_reached is False, (full_target, res)
            assert res.valid_completion is False, (full_target, res)

    mod = sys.modules["test_k_py_03_cases"]
    assert "gen_body" not in mod.HITS
    assert "asyncgen_body" not in mod.HITS
    assert "unused_coro_body" not in mod.HITS

    # Sync @functools.wraps adapter running asyncio.run() and returning None passes cleanly.
    fn_wrap, inc_wrap = worker._build_target_callable(
        SimpleNamespace(target_kind="pytest", target="test_k_py_03_cases.py::test_sync_adapter_ok"),
        tmp_path,
    )
    res_wrap = RewindSession(
        run_dir=tmp_path / "run_sync_adapter_ok",
        seed=1,
        include_paths=inc_wrap,
        project_root=tmp_path,
        track_target_reached=True,
        suppress_exceptions=False,
    ).run(fn_wrap)
    assert res_wrap.status == "pass"
    assert res_wrap.target_reached is True
    assert "sync_adapter_ran" in mod.HITS

    # Plain `async def` test without async plugin retains existing skip semantics (not harness_error).
    fn_coro, inc_coro = worker._build_target_callable(
        SimpleNamespace(
            target_kind="pytest", target="test_k_py_03_cases.py::test_plain_unawaited_coro"
        ),
        tmp_path,
    )
    res_coro = RewindSession(
        run_dir=tmp_path / "run_plain_coro",
        seed=1,
        include_paths=inc_coro,
        project_root=tmp_path,
        track_target_reached=True,
        suppress_exceptions=True,
    ).run(fn_coro)
    assert res_coro.status == "pass"
    assert res_coro.target_reached is False

    # Mixed passing body + generator test still fails as harness_error while preserving target_reached=True.
    fn_mix, inc_mix = worker._build_target_callable(
        SimpleNamespace(
            target_kind="pytest",
            target="test_k_py_03_cases.py -k 'test_ok_body or test_generator_fn'",
        ),
        tmp_path,
    )
    res_mix = RewindSession(
        run_dir=tmp_path / "run_mixed",
        seed=1,
        include_paths=inc_mix,
        project_root=tmp_path,
        track_target_reached=True,
        suppress_exceptions=True,
    ).run(fn_mix)
    assert res_mix.status == "harness_error"
    assert res_mix.target_reached is True
    assert res_mix.valid_completion is False

    assert [w for w in recwarn if "never awaited" in str(w.message)] == []


# ---------------------------------------------------------------------------
# K-PY-04: Reject remaining returned coroutine/awaitable after asyncio.run()
# ---------------------------------------------------------------------------


def test_k_py_04_session_run_rejects_remaining_coro_or_awaitable_after_asyncio_run(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, recwarn: pytest.WarningsRecorder
) -> None:
    ran: list[str] = []

    class CustomAwaitable:
        def __await__(self):
            yield
            return None

    async def _inner_never_driven():
        ran.append("inner_ran")
        return 123

    async def outer_returns_coro():
        ran.append("outer_ran")
        return _inner_never_driven()

    async def outer_returns_awaitable():
        ran.append("outer_awaitable")
        return CustomAwaitable()

    def sync_wrapper_nested():
        return outer_returns_coro()

    for idx, (target_fn, tracked) in enumerate(
        (
            (outer_returns_coro, True),
            (outer_returns_coro, False),
            (outer_returns_awaitable, True),
            (sync_wrapper_nested, True),
        )
    ):
        res = RewindSession(
            run_dir=tmp_path / f"sess_{idx}",
            seed=1,
            track_target_reached=tracked,
        ).run(target_fn)
        assert res.status == "harness_error", res
        assert res.exit_code == 1
        assert res.failure is not None and res.failure.kind == "harness_error"
        assert res.target_reached is False
        assert res.target_entry is False
        assert res.valid_completion is False
        assert res.assertion_entry is False

    assert "inner_ran" not in ran

    # _without_pytest method fallback drives only one outer coroutine before teardown_method.
    (tmp_path / "nested_coro_suite.py").write_text(
        """
LOG = []

async def _inner():
    LOG.append("inner_should_not_run")

class Suite:
    def setup_method(self, m):
        LOG.append("setup")

    def teardown_method(self, m):
        LOG.append("teardown")

    def test_nested_coro(self):
        async def _outer():
            LOG.append("outer")
            return _inner()
        return _outer()
""",
        encoding="utf-8",
    )
    monkeypatch.syspath_prepend(str(tmp_path))
    fn_suite, inc_suite = worker._without_pytest(
        "nested_coro_suite.py::Suite::test_nested_coro", tmp_path
    )
    res_suite = RewindSession(
        run_dir=tmp_path / "suite_run",
        seed=1,
        include_paths=inc_suite,
        project_root=tmp_path,
        track_target_reached=True,
    ).run(fn_suite)
    assert res_suite.status == "harness_error"
    assert res_suite.target_reached is False
    assert res_suite.valid_completion is False
    assert sys.modules["nested_coro_suite"].LOG == ["setup", "outer", "teardown"]
    assert [w for w in recwarn if "never awaited" in str(w.message)] == []


# ---------------------------------------------------------------------------
# K-PY-05: barrier_wait waits for releasing generation before starting timeout
# ---------------------------------------------------------------------------


def test_k_py_05_barrier_wait_releasing_waits_before_starting_later_timeout(tmp_path: Path) -> None:
    def program() -> None:
        in_action = threading.Event()
        action_done = threading.Event()
        action_runs = 0
        results: dict[str, Any] = {}

        def slow_action() -> None:
            nonlocal action_runs
            action_runs += 1
            in_action.set()
            # Yield & advance virtual clock well beyond the later arrival's 0.01s timeout.
            import time

            time.sleep(0.25)
            action_done.set()

        barrier = threading.Barrier(2, action=slow_action, timeout=5.0)

        def p0() -> None:
            results["p0"] = barrier.wait()

        def p1() -> None:
            results["p1"] = barrier.wait()

        def late_arrival() -> None:
            assert in_action.wait(timeout=2.0)
            try:
                # 0.01s < slow_action's 0.25s sleep: must wait for releasing without breaking gen 0!
                results["p2"] = barrier.wait(timeout=0.01)
            except threading.BrokenBarrierError:
                results["p2"] = "broken_gen1"

        t0 = threading.Thread(target=p0)
        t1 = threading.Thread(target=p1)
        t2 = threading.Thread(target=late_arrival)
        t0.start()
        t1.start()
        t2.start()
        t0.join()
        t1.join()
        t2.join()

        assert action_runs == 1
        assert action_done.is_set()
        assert sorted((results["p0"], results["p1"])) == [0, 1]
        # Only gen 1 (with 1 party and 0.01s timeout after release completes) breaks; gen 0 succeeded.
        assert results["p2"] == "broken_gen1"

    res = RewindSession(run_dir=tmp_path / "barrier_rel", seed=7, suppress_exceptions=False).run(
        program
    )
    assert res.status == "pass"


# ---------------------------------------------------------------------------
# K-PY-06: Restore socket orig_timeout before every selector_yield in accept/recv/send
# ---------------------------------------------------------------------------


def test_k_py_06_cooperative_socket_restores_orig_timeout_before_selector_yield(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    sched = _make_sched(tmp_path)
    sched.start()
    try:
        sched.live_thread_count = 2

        class SpySocket:
            def __init__(self, timeout: float | None) -> None:
                self.timeout = timeout
                self.history: list[float | None] = []
                self.timeouts_at_yield: list[float | None] = []
                self.timeouts_at_io: list[float | None] = []
                self.attempts = 0

            def gettimeout(self) -> float | None:
                return self.timeout

            def settimeout(self, val: float | None) -> None:
                self.timeout = val
                self.history.append(val)

        monkeypatch.setattr(patch, "get_active_scheduler", lambda: sched)
        monkeypatch.setattr(patch, "_caller_loc", lambda _s: "spy.py:1")

        for orig_to in (None, 0.5):
            spy = SpySocket(orig_to)

            def _fake_selector_yield(*, loc: str = "", step_ns: int = 1_000_000) -> None:
                spy.timeouts_at_yield.append(spy.gettimeout())
                sched._advance_clock_locked(step_ns)

            monkeypatch.setattr(sched, "selector_yield", _fake_selector_yield)

            # 1) _patched_socket_accept
            def _fake_accept(self_sock: Any) -> str:
                self_sock.timeouts_at_io.append(self_sock.gettimeout())
                self_sock.attempts += 1
                if self_sock.attempts < 3:
                    raise TimeoutError("retry")
                return "accepted"

            monkeypatch.setattr(_orig, "orig_socket_accept", _fake_accept)
            assert patch._patched_socket_accept(spy) == "accepted"
            assert spy.timeouts_at_yield == [orig_to, orig_to]
            assert spy.timeouts_at_io == [0.001, 0.001, 0.001]
            assert spy.gettimeout() == orig_to

            # 2) _cooperative_socket_recv
            spy_r = SpySocket(orig_to)
            sched_yield_r = spy_r.timeouts_at_yield

            def _fake_yield_r(*, loc: str = "", step_ns: int = 1_000_000) -> None:
                sched_yield_r.append(spy_r.gettimeout())
                sched._advance_clock_locked(step_ns)

            monkeypatch.setattr(sched, "selector_yield", _fake_yield_r)

            def _recv_fn() -> bytes:
                spy_r.timeouts_at_io.append(spy_r.gettimeout())
                spy_r.attempts += 1
                if spy_r.attempts < 3:
                    raise TimeoutError("retry")
                return b"ok"

            assert patch._cooperative_socket_recv(spy_r, _recv_fn) == b"ok"
            assert spy_r.timeouts_at_yield == [orig_to, orig_to]
            assert spy_r.timeouts_at_io == [0.001, 0.001, 0.001]
            assert spy_r.gettimeout() == orig_to

            # 3) _cooperative_socket_send_impl
            spy_s = SpySocket(orig_to)
            sched_yield_s = spy_s.timeouts_at_yield

            def _fake_yield_s(*, loc: str = "", step_ns: int = 1_000_000) -> None:
                sched_yield_s.append(spy_s.gettimeout())
                sched._advance_clock_locked(step_ns)

            monkeypatch.setattr(sched, "selector_yield", _fake_yield_s)
            monkeypatch.setattr(_orig, "orig_select_select", lambda *a, **kw: ([], [spy_s], []))

            def _fake_send(self_sock: Any, chunk: Any, flags: int = 0) -> int:
                self_sock.timeouts_at_io.append(self_sock.gettimeout())
                self_sock.attempts += 1
                if self_sock.attempts < 3:
                    raise BlockingIOError("would block")
                return len(chunk)

            monkeypatch.setattr(patch, "_ORIG_SOCKET_SEND", _fake_send)
            assert patch._cooperative_socket_send_impl(spy_s, b"abcd", 0, send_all=True) == 4
            assert spy_s.timeouts_at_yield == [orig_to, orig_to]
            assert spy_s.timeouts_at_io == [0.0, 0.0, 0.0]
            assert spy_s.gettimeout() == orig_to
    finally:
        sched.finish()


# ---------------------------------------------------------------------------
# K-PY-07 & K-PY-08: Unittest phase/entry tracking & sync wrapper preservation
# ---------------------------------------------------------------------------


def test_k_py_07_and_08_unittest_phases_and_sync_functools_wraps_adapters(tmp_path: Path) -> None:
    test_file = tmp_path / "test_k_py_07_08.py"
    test_file.write_text(
        """
import asyncio
import functools
import unittest

HITS = []

def sync_async_adapter(coro_fn):
    @functools.wraps(coro_fn)
    def wrapper(self):
        return asyncio.run(coro_fn(self))
    return wrapper

def leaky_sync_adapter(coro_fn):
    @functools.wraps(coro_fn)
    def wrapper(self):
        # Returns unawaited coroutine instead of driving it with asyncio.run()!
        return coro_fn(self)
    return wrapper

class SetupRaisesRuntime(unittest.TestCase):
    def setUp(self):
        HITS.append("setup_rt")
        raise RuntimeError("setup exploded")

    def test_body(self):
        HITS.append("body_should_not_run")

class SetupCallsSelfFail(unittest.TestCase):
    def setUp(self):
        self.fail("setup self.fail assertion")

    def test_body(self):
        HITS.append("body_should_not_run_fail")

class SetupCleanupFails(unittest.TestCase):
    def setUp(self):
        self.addCleanup(lambda: (_ for _ in ()).throw(ValueError("cleanup during setup")))
        raise RuntimeError("setup failed first")

    def test_body(self):
        pass

class AsyncSetupFails(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        raise RuntimeError("asyncSetUp failed")

    async def test_body(self):
        HITS.append("async_body_should_not_run")

class BodyFailWithCleanTearDown(unittest.TestCase):
    def test_fail(self):
        self.fail("real body assertion")

    def tearDown(self):
        HITS.append("teardown_after_body_fail")

class TearDownRuntimeError(unittest.TestCase):
    def test_pass(self):
        HITS.append("body_pass_before_td_err")

    def tearDown(self):
        raise RuntimeError("teardown boom")

class TearDownSelfFail(unittest.TestCase):
    def test_pass(self):
        HITS.append("body_pass_before_td_fail")

    def tearDown(self):
        self.fail("teardown fail")

class SyncWrappedAsyncCases(unittest.TestCase):
    @sync_async_adapter
    async def test_ok(self):
        await asyncio.sleep(0)
        HITS.append("wrapped_sync_async_ok")

    @sync_async_adapter
    async def test_assert_fail(self):
        await asyncio.sleep(0)
        self.fail("wrapped sync async body fail")

    @leaky_sync_adapter
    async def test_leaky(self):
        HITS.append("leaky_should_not_run")
""",
        encoding="utf-8",
    )

    for runner_kind in ("unittest", "pytest"):
        # K-PY-07: setUp errors (RuntimeError, self.fail, cleanup, asyncSetUp) -> target_reached=False, kind='exception'
        for cls_name in (
            "SetupRaisesRuntime",
            "SetupCallsSelfFail",
            "SetupCleanupFails",
            "AsyncSetupFails",
        ):
            target = f"test_k_py_07_08.py::{cls_name}::test_body"
            if runner_kind == "pytest":
                target += " -p rewindpy.pytest_plugin"
            fn, inc = worker._build_target_callable(
                SimpleNamespace(target_kind=runner_kind, target=target), tmp_path
            )
            res = RewindSession(
                run_dir=tmp_path / f"run_{runner_kind}_{cls_name}",
                seed=1,
                include_paths=inc,
                project_root=tmp_path,
                track_target_reached=True,
                target_name=target,
                suppress_exceptions=True,
            ).run(fn)
            assert res.status == "fail", (runner_kind, cls_name, res)
            assert res.target_reached is False, (runner_kind, cls_name, res)
            assert res.valid_completion is False, (runner_kind, cls_name, res)
            assert res.assertion_entry is False, (runner_kind, cls_name, res)
            assert res.failure is not None and res.failure.kind == "exception", (
                runner_kind,
                cls_name,
                res,
            )
            assert res.first_blocker is not None and res.first_blocker["phase"] == "setup"

        # Real body assertion with clean tearDown -> target_reached=True, kind='assertion'
        fn_bf, inc_bf = worker._build_target_callable(
            SimpleNamespace(
                target_kind=runner_kind,
                target="test_k_py_07_08.py::BodyFailWithCleanTearDown::test_fail",
            ),
            tmp_path,
        )
        res_bf = RewindSession(
            run_dir=tmp_path / f"run_{runner_kind}_body_fail",
            seed=1,
            include_paths=inc_bf,
            project_root=tmp_path,
            track_target_reached=True,
            suppress_exceptions=True,
        ).run(fn_bf)
        assert res_bf.status == "fail"
        assert res_bf.target_reached is True
        assert res_bf.valid_completion is True
        assert res_bf.failure is not None and res_bf.failure.kind == "assertion"

        # tearDown errors (even self.fail in tearDown) -> body ran (target_reached=True), kind='exception'
        for td_cls in ("TearDownRuntimeError", "TearDownSelfFail"):
            fn_td, inc_td = worker._build_target_callable(
                SimpleNamespace(
                    target_kind=runner_kind,
                    target=f"test_k_py_07_08.py::{td_cls}::test_pass",
                ),
                tmp_path,
            )
            res_td = RewindSession(
                run_dir=tmp_path / f"run_{runner_kind}_{td_cls}",
                seed=1,
                include_paths=inc_td,
                project_root=tmp_path,
                track_target_reached=True,
                suppress_exceptions=True,
            ).run(fn_td)
            assert res_td.status == "fail", (runner_kind, td_cls, res_td)
            assert res_td.target_reached is True, (runner_kind, td_cls, res_td)
            assert res_td.valid_completion is True, (runner_kind, td_cls, res_td)
            assert res_td.failure is not None and res_td.failure.kind == "exception"

        # K-PY-08: synchronous @functools.wraps adapters run normally and validate return value post-call.
        fn_ok, inc_ok = worker._build_target_callable(
            SimpleNamespace(
                target_kind=runner_kind,
                target="test_k_py_07_08.py::SyncWrappedAsyncCases::test_ok",
            ),
            tmp_path,
        )
        res_ok = RewindSession(
            run_dir=tmp_path / f"run_{runner_kind}_wrapped_ok",
            seed=1,
            include_paths=inc_ok,
            project_root=tmp_path,
            track_target_reached=True,
            suppress_exceptions=False,
        ).run(fn_ok)
        assert res_ok.status == "pass"
        assert res_ok.target_reached is True
        assert res_ok.valid_completion is True

        fn_wf, inc_wf = worker._build_target_callable(
            SimpleNamespace(
                target_kind=runner_kind,
                target="test_k_py_07_08.py::SyncWrappedAsyncCases::test_assert_fail",
            ),
            tmp_path,
        )
        res_wf = RewindSession(
            run_dir=tmp_path / f"run_{runner_kind}_wrapped_fail",
            seed=1,
            include_paths=inc_wf,
            project_root=tmp_path,
            track_target_reached=True,
            suppress_exceptions=True,
        ).run(fn_wf)
        assert res_wf.status == "fail"
        assert res_wf.target_reached is True
        assert res_wf.failure is not None and res_wf.failure.kind == "assertion"

        fn_leak, inc_leak = worker._build_target_callable(
            SimpleNamespace(
                target_kind=runner_kind,
                target="test_k_py_07_08.py::SyncWrappedAsyncCases::test_leaky",
            ),
            tmp_path,
        )
        res_leak = RewindSession(
            run_dir=tmp_path / f"run_{runner_kind}_wrapped_leaky",
            seed=1,
            include_paths=inc_leak,
            project_root=tmp_path,
            track_target_reached=True,
            suppress_exceptions=True,
        ).run(fn_leak)
        assert res_leak.status == "fail"
        assert res_leak.target_reached is False
        assert res_leak.failure is not None
        assert "unconsumed coroutine" in res_leak.failure.message

    hits = sys.modules["test_k_py_07_08"].HITS
    assert "body_should_not_run" not in hits
    assert "body_should_not_run_fail" not in hits
    assert "async_body_should_not_run" not in hits
    assert "leaky_should_not_run" not in hits


# ---------------------------------------------------------------------------
# K-PY-09: Normalize negative indices on built-in list & deque; preserve dict
# ---------------------------------------------------------------------------


def test_k_py_09_normalize_negative_indices_list_deque_preserve_dict(tmp_path: Path) -> None:
    lst = [10, 20, 30]
    dq = collections.deque([10, 20, 30])
    d = {-1: "neg", 2: "two"}

    assert normalize_subscript_key(lst, -1) == 2
    assert normalize_subscript_key(lst, -3) == 0
    assert normalize_subscript_key(lst, -4) == -4
    assert normalize_subscript_key([], -1) == -1
    assert normalize_subscript_key(lst, True) is True
    assert normalize_subscript_key(dq, -1) == 2
    assert normalize_subscript_key(dq, -2) == 1
    assert normalize_subscript_key(dq, -4) == -4
    assert normalize_subscript_key(d, -1) == -1

    class CustomList(list):
        pass

    custom = CustomList([1, 2])
    assert normalize_subscript_key(custom, -1) == -1

    # End-to-end race detection on list[-1] vs list[2], deque[-1] vs deque[2], and non-aliasing dict[-1] vs dict[2].
    def _run_race_prog(target_fn: Any, sub_dir: str) -> list[dict[str, Any]]:
        ev_file = tmp_path / sub_dir / "events.jsonl"
        res = RewindSession(
            run_dir=tmp_path / sub_dir,
            seed=1,
            detect_races=True,
            suppress_exceptions=False,
        ).run(target_fn)
        assert res.status == "pass"
        return [json.loads(line) for line in ev_file.read_text(encoding="utf-8").splitlines()]

    def list_neg_pos_race() -> None:
        buf = [10, 20, 30]
        ready = threading.Event()

        def w() -> None:
            buf[-1] = 99
            ready.set()

        t = threading.Thread(target=w)
        t.start()
        ready.wait()
        # No barrier/join yet when T0 reads before join -> or race via concurrent threads:
        _ = buf[2]
        t.join()

    # Wait: Event.set/wait establishes HB! Use unlocked concurrent accesses without HB between write & read:
    def list_neg_pos_unlocked_race() -> None:
        buf = [10, 20, 30]

        def t1() -> None:
            buf[-1] = 99

        def t2() -> None:
            _ = buf[2]

        a = threading.Thread(target=t1)
        b = threading.Thread(target=t2)
        a.start()
        b.start()
        a.join()
        b.join()

    def deque_neg_pos_unlocked_race() -> None:
        buf = collections.deque([10, 20, 30])

        def t1() -> None:
            buf[-1] = 99

        def t2() -> None:
            _ = buf[2]

        a = threading.Thread(target=t1)
        b = threading.Thread(target=t2)
        a.start()
        b.start()
        a.join()
        b.join()

    def dict_neg_vs_pos_no_race() -> None:
        mapping = {-1: 0, 2: 0}

        def t1() -> None:
            mapping[-1] = 99

        def t2() -> None:
            _ = mapping[2]

        a = threading.Thread(target=t1)
        b = threading.Thread(target=t2)
        a.start()
        b.start()
        a.join()
        b.join()

    _ = list_neg_pos_race  # keep reference clear
    evs_list = _run_race_prog(list_neg_pos_unlocked_race, "race_list")
    assert any(ev["op"] == "diag.data_race" and ev["res"].endswith("[2]") for ev in evs_list), evs_list

    evs_deque = _run_race_prog(deque_neg_pos_unlocked_race, "race_deque")
    assert any(
        ev["op"] == "diag.data_race" and ev["res"].endswith("[2]") for ev in evs_deque
    ), evs_deque

    evs_dict = _run_race_prog(dict_neg_vs_pos_no_race, "race_dict")
    assert not any(ev["op"] == "diag.data_race" for ev in evs_dict), evs_dict

    # Verify CONTAINS_OP (-1 in seq) uses wildcard "*" on list/deque while keeping -1 on dict.
    from rewindpy.monitor import RewindMonitor

    def _probe_contains(seq_or_map: Any) -> bool:
        return -1 in seq_or_map

    recorded_keys: list[Any] = []

    class SpySched:
        live_thread_count = 2
        detect_races = True
        detect_check_then_act = False
        gc_chaos = False
        _in_turbo_prefix = False
        _next_tid = 2
        conflict_sites = ()
        _dynamic_conflict_locs: set[str] = set()
        _os_to_managed = {threading.get_ident(): 0}
        watchdog_ident = None

        def yield_point(self, **kw: Any) -> None:
            pass

        def alloc_race_obj_id(self, obj: Any, label: str) -> str:
            return label

        def record_mem_access(self, key: Any, label: str, write: bool, loc: str, **kw: Any) -> None:
            recorded_keys.append(key)

    mon = RewindMonitor(SpySched())  # type: ignore[arg-type]
    contains_off = next(
        ins.offset for ins in dis.get_instructions(_probe_contains.__code__) if ins.opname == "CONTAINS_OP"
    )
    mon._handle_race_instruction(
        _probe_contains.__code__,
        contains_off,
        SimpleNamespace(f_locals={"seq_or_map": lst}, f_globals={}, f_code=_probe_contains.__code__),
    )
    mon._handle_race_instruction(
        _probe_contains.__code__,
        contains_off,
        SimpleNamespace(f_locals={"seq_or_map": d}, f_globals={}, f_code=_probe_contains.__code__),
    )
    assert recorded_keys == [("subscr", "list", "*"), ("subscr", "dict", -1)]


# ---------------------------------------------------------------------------
# K-PY-10: Session-scoped ManagedThread ownership across sessions
# ---------------------------------------------------------------------------


def test_k_py_10_joining_completed_thread_from_earlier_session_safe(tmp_path: Path) -> None:
    stale_threads: list[Any] = []

    def session1_body() -> None:
        t_orig = _orig.orig_Thread(target=lambda: None)
        t_rew = patch.RewindThread(target=lambda: None)
        t_orig.start()
        t_rew.start()
        stale_threads.extend((t_orig, t_rew))
        # Give children a chance to finish while remaining unjoined across session boundary.
        import time

        time.sleep(0.05)

    res1 = RewindSession(
        run_dir=tmp_path / "sess1",
        seed=1,
        detect_races=True,
        suppress_exceptions=False,
    ).run(session1_body)
    assert res1.status == "pass"
    t_orig_old, t_rew_old = stale_threads
    mt_orig_old = t_orig_old._rewind_managed
    mt_rew_old = t_rew_old._managed
    assert mt_orig_old.state == "finished"
    assert mt_rew_old.state == "finished"

    # Simulate stale exit_vc + reused OS thread ident from Session 1.
    mt_orig_old.exit_vc = [0, 999, 888]
    mt_rew_old.exit_vc = [0, 999, 888]
    mt_orig_old.os_thread_ident = _orig.orig_get_ident()

    def session2_body() -> None:
        sched2 = runtime.get_active_session().scheduler
        assert sched2 is not None

        def child_tid1_work() -> None:
            # Child gets tid=1 in Session 2, matching mt_orig_old.tid == 1 from Session 1!
            t_orig_old.join()
            t_rew_old.join()

        t_new1 = threading.Thread(target=child_tid1_work)
        t_new1.start()

        # Also poison Session 2's _actor_vcs[(1, 0)] and verify T0 joining stale threads doesn't merge it!
        sched2._actor_vcs[(1, 0)] = {(1, 0): 777, (2, 0): 666}
        t0_vc_before = list(sched2._threads[0].vc)
        t_orig_old.join()
        t_rew_old.join()
        assert sched2._threads[0].vc == t0_vc_before
        assert (2, 0) not in sched2._actor_vcs.get((0, 0), {})

        # Joining via recycled OS thread ident in Session 2 must also never raise cannot join current thread.
        t_orig_old.join()
        t_new1.join()

    res2 = RewindSession(
        run_dir=tmp_path / "sess2",
        seed=2,
        detect_races=True,
        suppress_exceptions=False,
    ).run(session2_body)
    assert res2.status == "pass"


# ---------------------------------------------------------------------------
# K-PY-11: Instance-owned native RewindBitmapTable & single-owner fallback
# ---------------------------------------------------------------------------


def test_k_py_11_code_action_table_isolation_native_and_mock_single_owner(
    tmp_path_factory: pytest.TempPathFactory, monkeypatch: pytest.MonkeyPatch
) -> None:
    mod = _load_native_c_module(tmp_path_factory)

    def _compile_fn(tag: int):
        ns: dict[str, Any] = {}
        exec(f"def _k_fn_{tag}(x):\n    x.v = {tag}\n    return x.v\n", ns)
        fn = ns.pop(f"_k_fn_{tag}")
        co = fn.__code__
        ns.clear()
        return co

    co1 = _compile_fn(1)
    co2 = _compile_fn(2)
    bm1 = build_action_bitmap(co1)
    first_active_off = next(i for i in range(0, len(co1.co_code), 2) if bm1.get(i) != 0)

    # 1) Direct C11 RewindBitmapTable instances are completely isolated from each other and module global table.
    nt1 = mod.RewindBitmapTable()
    nt2 = mod.RewindBitmapTable()
    lookup1 = mod.RewindActionLookup(nt1)
    lookup2 = mod.RewindActionLookup(nt2)

    nt1.set_code_bitmap(co1, bm1.to_bytes())
    assert nt1.lookup_action(co1, first_active_off) == bm1.get(first_active_off)
    assert lookup1(co1, first_active_off) == bm1.get(first_active_off)
    assert nt2.lookup_action(co1, first_active_off) == 0
    assert lookup2(co1, first_active_off) == 0
    assert mod.lookup_action(co1, first_active_off) == 0

    nt2.clear_code_bitmap(co1)
    nt2.clear_all_bitmaps()
    mod.clear_all_bitmaps()
    assert nt1.lookup_action(co1, first_active_off) == bm1.get(first_active_off)

    # Dynamic code GC cleanup across registered RewindBitmapTable instances.
    wr = weakref.ref(co2)
    nt1.set_code_bitmap(co2, build_action_bitmap(co2).to_bytes())
    del co2
    gc.collect()
    assert wr() is None
    del lookup1, lookup2, nt2
    gc.collect()
    assert nt1.lookup_action(co1, first_active_off) == bm1.get(first_active_off)
    del nt1
    gc.collect()

    # 2) native_bridge.CodeActionTable isolation with real native module (mocking HAS_NATIVE -> mod).
    monkeypatch.setattr(native_bridge, "_native_mod", mod)
    monkeypatch.setattr(native_bridge, "HAS_NATIVE", True)
    t1 = CodeActionTable(prefer_native=True)
    t2 = CodeActionTable(prefer_native=True)
    assert t1.is_native is True and t2.is_native is True
    t1.set_code_bitmap(co1, bm1)
    assert t1.lookup_action(co1, first_active_off) == bm1.get(first_active_off)
    assert t2.lookup_action(co1, first_active_off) == 0
    t2.clear_code_bitmap(co1)
    t2.clear_all()
    assert t1.lookup_action(co1, first_active_off) == bm1.get(first_active_off)
    del t1, t2
    gc.collect()

    # 3) Legacy native module without RewindBitmapTable reserves global table for ONE owner.
    global_backing = _IdentityWeakCache()
    cleared_calls: list[str] = []

    class LegacyGlobalNativeMod:
        @staticmethod
        def set_code_bitmap(code: Any, raw: bytes) -> None:
            global_backing[code] = bytes(raw)

        @staticmethod
        def lookup_action(code: Any, offset: int) -> int:
            raw = global_backing.get(code)
            if raw is None or offset < 0:
                return 0
            word_idx = offset >> 1
            byte_idx = word_idx >> 2
            if byte_idx >= len(raw):
                return 0
            return (raw[byte_idx] >> ((word_idx & 3) << 1)) & 0x3

        @staticmethod
        def clear_code_bitmap(code: Any) -> None:
            global_backing.pop(code, None)

        @staticmethod
        def clear_all_bitmaps() -> None:
            cleared_calls.append("clear")
            global_backing.clear()

    monkeypatch.setattr(native_bridge, "_native_mod", LegacyGlobalNativeMod)
    monkeypatch.setattr(native_bridge, "_GLOBAL_BITMAP_OWNER_REF", None)

    owner1 = CodeActionTable(prefer_native=True)
    owner2 = CodeActionTable(prefer_native=True)
    assert owner1.is_native is True
    assert owner2.is_native is False  # Isolated fallback!
    owner1.set_code_bitmap(co1, bm1)
    assert owner2.lookup_action(co1, first_active_off) == 0
    owner2.clear_code_bitmap(co1)
    owner2.clear_all()
    assert owner1.lookup_action(co1, first_active_off) == bm1.get(first_active_off)

    # Once owner1 is collected, a subsequent CodeActionTable can reclaim global ownership cleanly.
    del owner1
    gc.collect()
    assert cleared_calls == ["clear"]
    owner3 = CodeActionTable(prefer_native=True)
    assert owner3.is_native is True
    assert owner3.lookup_action(co1, first_active_off) == 0


# ---------------------------------------------------------------------------
# K-PY-12: EventWriter & parent-event canonicalization escape lone surrogates
# ---------------------------------------------------------------------------


def test_k_py_12_event_writer_and_parent_events_escape_lone_surrogates(tmp_path: Path) -> None:
    surr_path = "tests/\udc80\udcff_bad.py:12"
    surr_tid = "T_\ud800"
    surr_res = "res_\udcfe"
    surr_detail = "det_\udc99_prefix:__rewind_surrogate_v1__:lit\\u1234"
    ordinary_unicode = "café_☃_Ω_日本語"

    ev_path = tmp_path / "events.jsonl"
    ew = EventWriter(ev_path)
    ew.emit(1, 100, "T0", "STEP", op="line", loc="a.py:1", res=ordinary_unicode, detail="ok")
    ew.emit(
        2,
        200,
        surr_tid,
        "STEP",
        op="fs.open",
        loc=surr_path,
        res="/tmp/\udc81/file",
        detail="/tmp/\udc82/detail",
    )
    ew.emit(3, 300, "T0", "STEP", op="custom", loc="b.py:2", res=surr_res, detail=surr_detail)
    ev_hash = ew.close()

    raw_bytes = ev_path.read_bytes()
    text = raw_bytes.decode("utf-8")  # Must be strict valid UTF-8!
    lines = text.splitlines()
    assert len(lines) == 3

    # Ordinary Unicode encoding remains canonical and byte-exact.
    expected_ordinary = (
        json.dumps(
            {
                "step": 1,
                "t": 100,
                "tid": "T0",
                "kind": "STEP",
                "op": "line",
                "loc": "a.py:1",
                "res": ordinary_unicode,
                "detail": "ok",
            },
            separators=(",", ":"),
            ensure_ascii=False,
        )
    )
    assert lines[0] == expected_ordinary
    assert ev_hash == "sha256:" + hashlib.sha256(raw_bytes).hexdigest()

    # load_parent_events round-trips unescaped fields and preserves valid canonical turbo_raw.
    pdata = load_parent_events(
        parent_events_path=ev_path,
        collect_turbo_raw=True,
        turbo_until=10,
    )
    assert pdata is not None
    assert pdata.events[0] == (1, 100, "T0", "STEP", "line", "a.py:1", ordinary_unicode, "ok")
    assert pdata.events[1][2] == surr_tid
    assert pdata.events[1][5] == surr_path
    assert pdata.events[1][6] == "/tmp/\udc81/file"
    assert pdata.events[2][6] == surr_res
    assert pdata.events[2][7] == surr_detail
    assert pdata.turbo_raw[0] == (lines[0] + "\n").encode("utf-8")
    assert pdata.turbo_raw[1] is None  # fs.* is normalized, not turbo_raw cached
    assert pdata.turbo_raw[2] == (lines[2] + "\n").encode("utf-8")

    # Parent text containing an unescaped raw lone surrogate must not raise UnicodeEncodeError.
    raw_surrogate_jsonl = (
        '{"step":1,"t":10,"tid":"T0","kind":"STEP","op":"line",'
        '"loc":"bad_\udc80.py:1","res":"","detail":""}\n'
    )
    pdata_raw = load_parent_events(
        parent_events_text=raw_surrogate_jsonl,
        collect_turbo_raw=True,
        turbo_until=10,
    )
    assert pdata_raw is not None
    assert pdata_raw.events[0][5] == "bad_\udc80.py:1"
    assert pdata_raw.turbo_raw == [None]


# ---------------------------------------------------------------------------
# K-PY-13: Preserve concurrent.futures.Future.__hash__ across install/uninstall
# ---------------------------------------------------------------------------


def test_k_py_13_future_hash_preserved_across_install_and_uninstall_patches() -> None:
    fut_before = concurrent.futures.Future()
    h_before = hash(fut_before)
    bucket_set = {fut_before}
    bucket_map = {fut_before: "value"}

    patch.install_patches()
    try:
        assert concurrent.futures._base.Future.__hash__ is _orig.orig_Future_hash
        assert hash(fut_before) == h_before
        assert fut_before in bucket_set
        assert bucket_map[fut_before] == "value"

        fut_during = concurrent.futures.Future()
        h_during = hash(fut_during)
        bucket_set.add(fut_during)
        bucket_map[fut_during] = "during"
    finally:
        patch.uninstall_patches()

    assert concurrent.futures._base.Future.__hash__ is _orig.orig_Future_hash
    assert hash(fut_before) == h_before
    assert hash(fut_during) == h_during
    assert fut_before in bucket_set and fut_during in bucket_set
    assert bucket_map[fut_before] == "value" and bucket_map[fut_during] == "during"


# ---------------------------------------------------------------------------
# K-PY-14: encode_uleb128 rejects values > 0xFFFFFFFFFFFFFFFF before generating bytes
# ---------------------------------------------------------------------------


def test_k_py_14_encode_uleb128_rejects_gt_u64_max() -> None:
    max_u64 = 0xFFFFFFFFFFFFFFFF
    enc = encode_uleb128(max_u64)
    assert protocol.decode_uleb128(enc, 0) == (max_u64, 10)

    for bad in (-1, max_u64 + 1, 1 << 64, 1 << 128, 1 << 100_000):
        with pytest.raises(ValueError):
            encode_uleb128(bad)
