"""Regression tests for Wave L Carbon Python findings (L-PY-01..12)."""

from __future__ import annotations

import asyncio
import collections
import dis
import functools
import gc
import importlib.util
import json
import os
import shutil
import socket
import subprocess
import sys
import sysconfig
import threading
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
    patch,
    protocol,
    worker,
)
from rewindpy.bytecode_engine import build_action_bitmap
from rewindpy.capsule_v2 import (
    SLAB_COUNT,
    SLAB_TAG_WIRE_META,
    CapsuleV2,
    CapsuleV2Recorder,
    WireDirection,
    WireFrame,
    WireProtocol,
)
from rewindpy.detectors_sota import (
    SotaRuntimeConfig,
    WireFrameNetController,
    get_active_wire_controller,
    get_sota_config,
    load_net_replay_frames,
    reset_sota_detectors,
    set_sota_config,
    sota_context,
)
from rewindpy.protocol import EventWriter, ScheduleWriter, _canonical_event_json, load_parent_events
from rewindpy.runtime import RewindSession
from rewindpy.scheduler import (
    RewindScheduler,
    get_active_scheduler,
    is_safe_race_key_primitive,
    normalize_subscript_key,
    resolve_clock_epoch_preset,
)


@pytest.fixture(autouse=True)
def _clean_wave_l_state():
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


def _compile_fresh_native_module(tmp_path: Path, name: str = "rewindpy_native_fresh") -> Any:
    repo_root = Path(__file__).resolve().parents[2]
    c_src = repo_root / "python" / "native" / "rewindpy_native.c"
    if not c_src.exists():
        so_src = repo_root / "bazel-bin" / "python" / "rewindpy_native.so"
        if so_src.exists():
            ext_suffix = sysconfig.get_config_var("EXT_SUFFIX") or ".so"
            copied_so = tmp_path / f"{name}{ext_suffix}"
            shutil.copy2(so_src, copied_so)
            spec = importlib.util.spec_from_file_location("_native", copied_so)
            assert spec is not None and spec.loader is not None
            mod = importlib.util.module_from_spec(spec)
            spec.loader.exec_module(mod)
            return mod
        pytest.skip("rewindpy_native.c / .so unavailable inside sandbox runfiles")

    cc = os.environ.get("CC") or shutil.which("cc") or shutil.which("clang") or shutil.which("gcc")
    if not cc:
        pytest.skip("C compiler unavailable for compiling rewindpy_native.c")

    inc = sysconfig.get_path("include")
    ext_suffix = sysconfig.get_config_var("EXT_SUFFIX") or ".so"
    out_so = tmp_path / f"{name}{ext_suffix}"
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
    spec = importlib.util.spec_from_file_location("_native", out_so)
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
# L-PY-01: _build_exception_failure runs outside _sched_lock with safe str(exc)
# ---------------------------------------------------------------------------


def test_l_py_01_exception_diagnostics_outside_sched_lock_and_safe_str(tmp_path: Path) -> None:
    lock_states_in_str: list[bool] = []

    class LockAndBoomStrError(Exception):
        def __init__(self, *, raise_in_str: bool = True) -> None:
            super().__init__("raw")
            self._raise_in_str = raise_in_str

        def __str__(self) -> str:
            sched = get_active_scheduler()
            if sched is not None:
                lock_states_in_str.append(sched._sched_lock.owner_tid == _orig.orig_get_ident())
            if self._raise_in_str:
                raise RuntimeError("str exploded")
            return "safe text"

    # 1. Child thread uncaught exception with crashing __str__ must not hold _sched_lock or crash.
    def child_raises_bad_str() -> None:
        def worker_fn() -> None:
            raise LockAndBoomStrError(raise_in_str=True)

        t = threading.Thread(target=worker_fn)
        t.start()
        t.join()

    res_child = RewindSession(
        run_dir=tmp_path / "l_py_01_child",
        seed=1,
        suppress_exceptions=True,
    ).run(child_raises_bad_str)
    assert res_child.status == "fail"
    assert res_child.failure is not None
    assert res_child.failure.message == "LockAndBoomStrError"
    assert lock_states_in_str == [False]

    # 2. Custom threading.excepthook failure with monitored lock + crashing __str__ must not deadlock.
    lock_states_in_str.clear()
    orig_hook = threading.excepthook
    hook_lock_observations: list[bool] = []

    class HookStrError(Exception):
        def __str__(self) -> str:
            sched = get_active_scheduler()
            if sched is not None:
                hook_lock_observations.append(sched._sched_lock.owner_tid == _orig.orig_get_ident())
            # Perform a monitored Lock operation inside __str__ to verify no _sched_lock re-entry deadlock.
            probe = threading.Lock()
            with probe:
                pass
            raise ValueError("hook __str__ failed")

    def custom_hook(_args: Any) -> None:
        raise HookStrError()

    def child_with_custom_hook() -> None:
        threading.excepthook = custom_hook
        try:
            t = threading.Thread(target=lambda: (_ for _ in ()).throw(RuntimeError("child boom")))
            t.start()
            t.join()
        finally:
            threading.excepthook = orig_hook

    res_hook = RewindSession(
        run_dir=tmp_path / "l_py_01_hook",
        seed=1,
        suppress_exceptions=True,
    ).run(child_with_custom_hook)
    assert res_hook.status == "fail"
    assert res_hook.failure is not None
    assert res_hook.failure.message == "HookStrError"
    assert hook_lock_observations == [False]

    # 3. Main thread T0 exception in finish() also builds diagnostics safely outside _sched_lock.
    lock_states_in_str.clear()
    res_t0 = RewindSession(
        run_dir=tmp_path / "l_py_01_t0",
        seed=1,
        suppress_exceptions=True,
    ).run(lambda: (_ for _ in ()).throw(LockAndBoomStrError(raise_in_str=True)))
    assert res_t0.status == "fail"
    assert res_t0.failure is not None
    assert res_t0.failure.message == "LockAndBoomStrError"
    assert lock_states_in_str and all(held is False for held in lock_states_in_str)


# ---------------------------------------------------------------------------
# L-PY-02: IsolatedAsyncioTestCase rejects generator/asyncgen/unconsumed returns
# ---------------------------------------------------------------------------


def test_l_py_02_isolated_asyncio_testcase_rejects_generators_and_unconsumed_returns(
    tmp_path: Path, recwarn: pytest.WarningsRecorder, monkeypatch: pytest.MonkeyPatch
) -> None:
    test_file = tmp_path / "test_l_py_02_cases.py"
    test_file.write_text(
        """
import asyncio
import functools
import unittest

HITS = []

def _sync_adapter(coro_fn):
    @functools.wraps(coro_fn)
    def wrapper(self):
        return asyncio.run(coro_fn(self))
    return wrapper

def _leaky_adapter(coro_fn):
    @functools.wraps(coro_fn)
    def wrapper(self):
        return coro_fn(self)
    return wrapper

async def _unused_coro():
    HITS.append("unused_coro_ran")
    return 1

class BadIsolatedCases(unittest.IsolatedAsyncioTestCase):
    def test_gen(self):
        HITS.append("gen_ran")
        yield 1

    async def test_async_gen(self):
        HITS.append("async_gen_ran")
        yield 1

    def test_returns_gen(self):
        return (x for x in [1, 2])

    async def test_async_returns_gen(self):
        return (x for x in [1, 2])

    async def test_async_returns_coro(self):
        return _unused_coro()

    @_leaky_adapter
    async def test_leaky_sync_adapter(self):
        HITS.append("leaky_ran")

class GoodIsolatedCases(unittest.IsolatedAsyncioTestCase):
    @_sync_adapter
    async def test_sync_adapter_ok(self):
        await asyncio.sleep(0)
        HITS.append("sync_adapter_ok")

    async def test_async_ok(self):
        await asyncio.sleep(0)
        HITS.append("async_ok")

    async def test_async_fail(self):
        await asyncio.sleep(0)
        self.fail("real isolated failure")
""",
        encoding="utf-8",
    )

    bad_methods = (
        "test_gen",
        "test_async_gen",
        "test_returns_gen",
        "test_async_returns_gen",
        "test_async_returns_coro",
        "test_leaky_sync_adapter",
    )
    for runner_kind in ("unittest", "pytest"):
        for meth in bad_methods:
            extra_variants = ("", " -p rewindpy.pytest_plugin") if runner_kind == "pytest" else ("",)
            for extra in extra_variants:
                target = f"test_l_py_02_cases.py::BadIsolatedCases::{meth}{extra}"
                fn, inc = worker._build_target_callable(
                    SimpleNamespace(target_kind=runner_kind, target=target), tmp_path
                )
                res = RewindSession(
                    run_dir=tmp_path / f"l02_{runner_kind}_{meth}_{bool(extra)}",
                    seed=1,
                    include_paths=inc,
                    project_root=tmp_path,
                    track_target_reached=True,
                    target_name=target,
                    suppress_exceptions=True,
                ).run(fn)
                assert res.status == "fail", (target, res)
                assert res.target_reached is False, (target, res)
                assert res.valid_completion is False, (target, res)
                assert res.failure is not None
                assert "IsolatedAsyncioTestCase" in res.failure.message

        for ok_meth in ("test_sync_adapter_ok", "test_async_ok"):
            ok_target = f"test_l_py_02_cases.py::GoodIsolatedCases::{ok_meth}"
            fn_ok, inc_ok = worker._build_target_callable(
                SimpleNamespace(target_kind=runner_kind, target=ok_target), tmp_path
            )
            res_ok = RewindSession(
                run_dir=tmp_path / f"l02_ok_{runner_kind}_{ok_meth}",
                seed=1,
                include_paths=inc_ok,
                project_root=tmp_path,
                track_target_reached=True,
                target_name=ok_target,
                suppress_exceptions=False,
            ).run(fn_ok)
            assert res_ok.status == "pass", (runner_kind, ok_meth, res_ok.failure)
            assert res_ok.target_reached is True

        fail_target = "test_l_py_02_cases.py::GoodIsolatedCases::test_async_fail"
        fn_fail, inc_fail = worker._build_target_callable(
            SimpleNamespace(target_kind=runner_kind, target=fail_target), tmp_path
        )
        res_fail = RewindSession(
            run_dir=tmp_path / f"l02_fail_{runner_kind}",
            seed=1,
            include_paths=inc_fail,
            project_root=tmp_path,
            track_target_reached=True,
            target_name=fail_target,
            suppress_exceptions=True,
        ).run(fn_fail)
        assert res_fail.status == "fail"
        assert res_fail.target_reached is True
        assert res_fail.failure is not None
        assert "real isolated failure" in res_fail.failure.message

    # Verify generator / async-generator methods fail BEFORE mark_active_target_reached is ever called.
    reached_calls: list[str] = []
    monkeypatch.setattr(worker, "mark_active_target_reached", reached_calls.append)
    monkeypatch.syspath_prepend(str(tmp_path))
    mod = sys.modules["test_l_py_02_cases"]
    for gen_meth in ("test_gen", "test_async_gen"):
        with worker._guard_sync_unittest_methods():
            res = unittest.TextTestRunner(stream=open(os.devnull, "w")).run(
                mod.BadIsolatedCases(gen_meth)
            )
            assert not res.wasSuccessful()
    assert reached_calls == []

    assert "gen_ran" not in mod.HITS
    assert "async_gen_ran" not in mod.HITS
    assert "unused_coro_ran" not in mod.HITS
    assert "leaky_ran" not in mod.HITS
    assert "sync_adapter_ok" in mod.HITS
    assert "async_ok" in mod.HITS
    assert [w for w in recwarn if "never awaited" in str(w.message)] == []


# ---------------------------------------------------------------------------
# L-PY-03: Sync unittest lifecycle methods (setUp/tearDown/addCleanup) validation
# ---------------------------------------------------------------------------


def test_l_py_03_sync_unittest_lifecycle_validation_harness_error(
    tmp_path: Path, recwarn: pytest.WarningsRecorder
) -> None:
    test_file = tmp_path / "test_l_py_03_cases.py"
    test_file.write_text(
        """
import asyncio
import functools
import unittest

HITS = []

async def _unused_coro():
    HITS.append("unused_coro_ran")

async def _async_cleanup():
    HITS.append("async_cleanup_ran")

def _gen_cleanup():
    HITS.append("gen_cleanup_ran")
    yield 1

def _sync_adapter(coro_fn):
    @functools.wraps(coro_fn)
    def wrapper(*args, **kwargs):
        return asyncio.run(coro_fn(*args, **kwargs))
    return wrapper

class AsyncSetUpCase(unittest.TestCase):
    async def setUp(self):
        HITS.append("async_setup_ran")

    def test_body(self):
        HITS.append("body_after_async_setup")

class LeakySetUpCase(unittest.TestCase):
    def setUp(self):
        return _unused_coro()

    def test_body(self):
        HITS.append("body_after_leaky_setup")

class GenSetUpCase(unittest.TestCase):
    def setUp(self):
        HITS.append("gen_setup_ran")
        yield 1

    def test_body(self):
        HITS.append("body_after_gen_setup")

class AsyncTearDownCase(unittest.TestCase):
    def test_body(self):
        HITS.append("body_before_async_td")

    async def tearDown(self):
        HITS.append("async_td_ran")

class LeakyTearDownCase(unittest.TestCase):
    def test_body(self):
        HITS.append("body_before_leaky_td")

    def tearDown(self):
        return _unused_coro()

class AsyncCleanupCase(unittest.TestCase):
    def test_body(self):
        self.addCleanup(_async_cleanup)
        HITS.append("body_before_async_cleanup")

class LeakyCleanupCase(unittest.TestCase):
    def test_body(self):
        self.addCleanup(lambda: _unused_coro())
        HITS.append("body_before_leaky_cleanup")

class GenCleanupCase(unittest.TestCase):
    def test_body(self):
        self.addCleanup(_gen_cleanup)
        HITS.append("body_before_gen_cleanup")

class IsolatedAsyncSyncSetUpCase(unittest.IsolatedAsyncioTestCase):
    async def setUp(self):
        HITS.append("isolated_async_setup_ran")

    async def test_body(self):
        HITS.append("isolated_body_ran")

class ValidWrappedLifecycleCase(unittest.TestCase):
    @_sync_adapter
    async def setUp(self):
        await asyncio.sleep(0)
        self.addCleanup(_sync_adapter(_async_cleanup_ok))
        HITS.append("valid_wrapped_setup")

    def test_body(self):
        HITS.append("valid_wrapped_body")

    @_sync_adapter
    async def tearDown(self):
        await asyncio.sleep(0)
        HITS.append("valid_wrapped_td")

async def _async_cleanup_ok():
    await asyncio.sleep(0)
    HITS.append("valid_wrapped_cleanup")
""",
        encoding="utf-8",
    )

    setup_bad = ("AsyncSetUpCase", "LeakySetUpCase", "GenSetUpCase", "IsolatedAsyncSyncSetUpCase")
    teardown_bad = ("AsyncTearDownCase", "LeakyTearDownCase", "AsyncCleanupCase", "LeakyCleanupCase", "GenCleanupCase")

    for runner_kind in ("unittest", "pytest"):
        extra_variants = ("", " -p rewindpy.pytest_plugin") if runner_kind == "pytest" else ("",)
        for cls_name in setup_bad:
            for extra in extra_variants:
                target = f"test_l_py_03_cases.py::{cls_name}::test_body{extra}"
                fn, inc = worker._build_target_callable(
                    SimpleNamespace(target_kind=runner_kind, target=target), tmp_path
                )
                res = RewindSession(
                    run_dir=tmp_path / f"l03_setup_{runner_kind}_{cls_name}_{bool(extra)}",
                    seed=1,
                    include_paths=inc,
                    project_root=tmp_path,
                    track_target_reached=True,
                    target_name=target,
                    suppress_exceptions=True,
                ).run(fn)
                assert res.status == "harness_error", (target, res)
                assert res.failure is not None and res.failure.kind == "harness_error", (target, res)
                assert res.target_reached is False, (target, res)
                assert res.valid_completion is False, (target, res)

        for cls_name in teardown_bad:
            for extra in extra_variants:
                target = f"test_l_py_03_cases.py::{cls_name}::test_body{extra}"
                fn, inc = worker._build_target_callable(
                    SimpleNamespace(target_kind=runner_kind, target=target), tmp_path
                )
                res = RewindSession(
                    run_dir=tmp_path / f"l03_td_{runner_kind}_{cls_name}_{bool(extra)}",
                    seed=1,
                    include_paths=inc,
                    project_root=tmp_path,
                    track_target_reached=True,
                    target_name=target,
                    suppress_exceptions=True,
                ).run(fn)
                assert res.status == "harness_error", (target, res)
                assert res.failure is not None and res.failure.kind == "harness_error", (target, res)

        # Valid synchronous adapters on setUp, tearDown, addCleanup pass cleanly.
        ok_target = "test_l_py_03_cases.py::ValidWrappedLifecycleCase::test_body"
        fn_ok, inc_ok = worker._build_target_callable(
            SimpleNamespace(target_kind=runner_kind, target=ok_target), tmp_path
        )
        res_ok = RewindSession(
            run_dir=tmp_path / f"l03_ok_{runner_kind}",
            seed=1,
            include_paths=inc_ok,
            project_root=tmp_path,
            track_target_reached=True,
            target_name=ok_target,
            suppress_exceptions=False,
        ).run(fn_ok)
        assert res_ok.status == "pass", (runner_kind, res_ok.failure)
        assert res_ok.target_reached is True

    hits = sys.modules["test_l_py_03_cases"].HITS
    for forbidden in (
        "unused_coro_ran",
        "async_cleanup_ran",
        "gen_cleanup_ran",
        "async_setup_ran",
        "body_after_async_setup",
        "body_after_leaky_setup",
        "gen_setup_ran",
        "body_after_gen_setup",
        "async_td_ran",
        "isolated_async_setup_ran",
        "isolated_body_ran",
    ):
        assert forbidden not in hits
    assert "valid_wrapped_setup" in hits
    assert "valid_wrapped_body" in hits
    assert "valid_wrapped_td" in hits
    assert "valid_wrapped_cleanup" in hits
    assert [w for w in recwarn if "never awaited" in str(w.message)] == []


# ---------------------------------------------------------------------------
# L-PY-04: Per-connection replay cursor in WireFrameNetController
# ---------------------------------------------------------------------------


def test_l_py_04_wire_frame_per_conn_cursor_ordering_and_peek() -> None:
    ctrl = WireFrameNetController()
    ctrl.load_replay_frames(
        [
            WireFrame(conn_id=1, protocol=WireProtocol.TCP, direction=WireDirection.OUTBOUND, seq=0, payload_bytes=b"REQ1"),
            WireFrame(conn_id=1, protocol=WireProtocol.TCP, direction=WireDirection.INBOUND, seq=1, payload_bytes=b"RESP1"),
            WireFrame(conn_id=1, protocol=WireProtocol.TCP, direction=WireDirection.OUTBOUND, seq=2, payload_bytes=b"REQ2"),
            WireFrame(conn_id=1, protocol=WireProtocol.TCP, direction=WireDirection.INBOUND, seq=3, payload_bytes=b"RESP2"),
            WireFrame(conn_id=2, protocol=WireProtocol.TCP, direction=WireDirection.INBOUND, seq=0, payload_bytes=b"CONN2_BANNER"),
        ]
    )
    sock1 = SimpleNamespace()
    sock2 = SimpleNamespace()
    ctrl.replay_connect(sock1, ("192.0.2.1", 80), protocol=WireProtocol.TCP)
    ctrl.replay_connect(sock2, ("192.0.2.2", 80), protocol=WireProtocol.TCP)

    # 1. Cannot consume RESP1 before REQ1 has been sent at all (including MSG_PEEK).
    assert ctrl.replay_recv(sock1, 16, protocol=WireProtocol.TCP) == b""
    assert ctrl.replay_recv(sock1, 16, flags=socket.MSG_PEEK, protocol=WireProtocol.TCP) == b""

    # 2. Conn 2 is independent and can still read its own inbound frame immediately.
    assert ctrl.replay_recv(sock2, 32, protocol=WireProtocol.TCP) == b"CONN2_BANNER"

    # 3. Partial outbound write leaves REQ1 incomplete -> RESP1 still blocked.
    assert ctrl.replay_send(sock1, b"RE", protocol=WireProtocol.TCP) == 2
    assert ctrl.replay_recv(sock1, 16, protocol=WireProtocol.TCP) == b""

    # 4. Completing REQ1 unblocks RESP1; MSG_PEEK and partial reads preserve bytes.
    assert ctrl.replay_send(sock1, b"Q1", protocol=WireProtocol.TCP) == 2
    assert ctrl.replay_recv(sock1, 2, flags=socket.MSG_PEEK, protocol=WireProtocol.TCP) == b"RE"
    assert ctrl.replay_recv(sock1, 2, protocol=WireProtocol.TCP) == b"RE"
    assert ctrl.replay_recv(sock1, 10, protocol=WireProtocol.TCP) == b"SP1"

    # 5. Cannot consume RESP2 before REQ2 completes.
    assert ctrl.replay_recv(sock1, 16, protocol=WireProtocol.TCP) == b""
    assert ctrl.replay_send(sock1, b"REQ2", protocol=WireProtocol.TCP) == 4
    assert ctrl.replay_recv(sock1, 16, protocol=WireProtocol.TCP) == b"RESP2"
    assert ctrl.replay_recv(sock1, 16, protocol=WireProtocol.TCP) == b""
    ctrl.validate_session_complete()

    # 6. Explicit peek=True frame is also gated behind prerequisite outbound request.
    ctrl.load_replay_frames(
        [
            WireFrame(conn_id=1, protocol=WireProtocol.TCP, direction=WireDirection.OUTBOUND, seq=0, payload_bytes=b"PING"),
            WireFrame(conn_id=1, protocol=WireProtocol.TCP, direction=WireDirection.INBOUND, seq=1, payload_bytes=b"PO", peek=True),
            WireFrame(conn_id=1, protocol=WireProtocol.TCP, direction=WireDirection.INBOUND, seq=2, payload_bytes=b"PONG", peek=False),
        ]
    )
    sock3 = SimpleNamespace()
    ctrl.replay_connect(sock3, ("192.0.2.3", 80), protocol=WireProtocol.TCP)
    assert ctrl.replay_recv(sock3, 2, flags=socket.MSG_PEEK, protocol=WireProtocol.TCP) == b""
    assert ctrl.replay_send(sock3, b"PING", protocol=WireProtocol.TCP) == 4
    assert ctrl.replay_recv(sock3, 2, flags=socket.MSG_PEEK, protocol=WireProtocol.TCP) == b"PO"
    assert ctrl.replay_recv(sock3, 2, protocol=WireProtocol.TCP) == b"PO"
    assert ctrl.replay_recv(sock3, 4, protocol=WireProtocol.TCP) == b"NG"
    ctrl.validate_session_complete()


# ---------------------------------------------------------------------------
# L-PY-05: Track wire-frame eviction & reject incomplete wire histories
# ---------------------------------------------------------------------------


def test_l_py_05_capsule_wire_truncation_marker_and_replay_rejection(tmp_path: Path) -> None:
    rec = CapsuleV2Recorder(wire_frame_capacity=3)
    rec.begin_test("wire_trunc")
    for idx in range(5):
        rec.record_wire_frame(
            1,
            WireProtocol.TCP,
            WireDirection.INBOUND,
            f"frame-{idx}".encode("ascii"),
            seq=idx,
        )
    assert rec.wire_frames_dropped == 2
    assert rec.wire_frames_truncated is True

    cap = rec.freeze_on_failure(
        target_id="wire_trunc",
        exception_class="AssertionError",
        message="boom",
        sample_threads=False,
    )
    assert cap.wire_frames_truncated is True
    assert cap.wire_frames_dropped == 2
    assert [f.seq for f in cap.wire_frames] == [2, 3, 4]

    # Binary and JSON round-trips preserve truncation metadata.
    bin_path = tmp_path / "truncated.capv2"
    cap.write_binary_file(bin_path)
    decoded_bin = CapsuleV2.read_binary_file(bin_path)
    assert decoded_bin.wire_frames_truncated is True
    assert decoded_bin.wire_frames_dropped == 2

    json_path = tmp_path / "truncated.json"
    json_path.write_bytes(cap.encode_json())
    decoded_json = CapsuleV2.decode_json(json_path.read_bytes())
    assert decoded_json.wire_frames_truncated is True
    assert decoded_json.wire_frames_dropped == 2

    # Non-truncated capsules keep legacy 5-slab header count.
    clean_cap = CapsuleV2(
        wire_frames=[
            WireFrame(conn_id=1, protocol=WireProtocol.TCP, direction=WireDirection.INBOUND, seq=0, payload_bytes=b"ok")
        ]
    )
    clean_bin = clean_cap.encode_binary()
    assert int.from_bytes(clean_bin[12:16], "little") == SLAB_COUNT
    assert SLAB_TAG_WIRE_META == 8

    # WireFrameNetController / load_net_replay_frames / sota_context reject truncated wire captures.
    ctrl = WireFrameNetController()
    for bad_source in (cap, bin_path, json_path, cap.to_dict()):
        with pytest.raises(ValueError, match="Incomplete wire capture"):
            load_net_replay_frames(bad_source)
        with pytest.raises(ValueError, match="Incomplete wire capture"):
            ctrl.load_replay_frames(bad_source)
    with pytest.raises(ValueError, match="Incomplete wire capture"):
        ctrl.load_replay_frames(cap.wire_frames, truncated=True, dropped_count=2)
    with pytest.raises(ValueError, match="Incomplete wire capture"):
        with sota_context(net_replay=True, net_replay_path=bin_path):
            pass

    # Reset clears truncation counters.
    rec.reset_on_pass(target_id="wire_trunc")
    assert rec.wire_frames_dropped == 0
    assert rec.wire_frames_truncated is False


# ---------------------------------------------------------------------------
# L-PY-06: Native PyCode_AddWatcher stays alive while RewindBitmapTable lives
# ---------------------------------------------------------------------------


def test_l_py_06_native_bitmap_table_keeps_code_watcher_alive_past_module_delete(
    tmp_path: Path,
) -> None:
    mod = _compile_fresh_native_module(tmp_path)
    tbl = mod.RewindBitmapTable()
    lookup = mod.RewindActionLookup(tbl)

    def _compile_fn(tag: int):
        ns: dict[str, Any] = {}
        exec(f"def _l_fn_{tag}(x):\n    x.v = {tag}\n    return x.v\n", ns)
        fn = ns.pop(f"_l_fn_{tag}")
        co = fn.__code__
        ns.clear()
        return co

    co1 = _compile_fn(1)
    bm1 = build_action_bitmap(co1)
    first_active_off = next(i for i in range(0, len(co1.co_code), 2) if bm1.get(i) != 0)
    tbl.set_code_bitmap(co1, bm1.to_bytes())
    assert tbl.lookup_action(co1, first_active_off) == bm1.get(first_active_off)

    # Delete module while table & lookup outlive it!
    wr_mod = weakref.ref(mod)
    del mod
    gc.collect()
    assert wr_mod() is None

    # Watcher MUST still be registered so destroying co1 evicts its slot and never hits stale bitmaps.
    wr_co1 = weakref.ref(co1)
    del co1
    gc.collect()
    assert wr_co1() is None

    fresh_codes = [_compile_fn(10 + i) for i in range(128)]
    for co_new in fresh_codes:
        assert tbl.lookup_action(co_new, first_active_off) == 0
        assert lookup(co_new, first_active_off) == 0

    # A second table created via type(tbl) after module deletion also retains live watcher eviction.
    tbl2 = type(tbl)()
    co2 = _compile_fn(999)
    bm2 = build_action_bitmap(co2)
    off2 = next(i for i in range(0, len(co2.co_code), 2) if bm2.get(i) != 0)
    tbl2.set_code_bitmap(co2, bm2.to_bytes())
    assert tbl2.lookup_action(co2, off2) == bm2.get(off2)
    wr_co2 = weakref.ref(co2)
    del co2
    gc.collect()
    assert wr_co2() is None
    for co_new in [_compile_fn(1000 + i) for i in range(64)]:
        assert tbl2.lookup_action(co_new, off2) == 0

    del fresh_codes, lookup, tbl2, tbl
    gc.collect()


# ---------------------------------------------------------------------------
# L-PY-07: LockState.release_vc synchronization across acquire/restore/cond_wait
# ---------------------------------------------------------------------------


def test_l_py_07_lock_release_vc_happens_before(tmp_path: Path) -> None:
    def _run_races(target_fn: Any, name: str) -> list[dict[str, Any]]:
        run_dir = tmp_path / name
        res = RewindSession(
            run_dir=run_dir,
            seed=1,
            detect_races=True,
            suppress_exceptions=False,
        ).run(target_fn)
        assert res.status == "pass", (name, res.failure)
        return [
            json.loads(line)
            for line in (run_dir / "events.jsonl").read_text(encoding="utf-8").splitlines()
            if json.loads(line)["op"] == "diag.data_race"
        ]

    # 1. Immediate acquire (uncontended after Thread 1 releases).
    def immediate_acquire_hb() -> None:
        lock = threading.Lock()
        box = SimpleNamespace(val=0)
        done = threading.Event()

        def t1() -> None:
            with lock:
                box.val = 1
            done.set()

        a = threading.Thread(target=t1)
        a.start()
        done.wait()
        # Synchronize via lock (not join) before reading box.val outside lock.
        with lock:
            pass
        assert box.val == 1
        a.join()

    # Wait: Event.set/wait also creates HB! Use a second lock or yield without Event HB:
    def immediate_acquire_no_event_hb() -> None:
        lock = threading.Lock()
        box = SimpleNamespace(val=0)
        flag = [False]

        def t1() -> None:
            with lock:
                box.val = 1
                flag[0] = True

        def t2() -> None:
            while True:
                with lock:
                    if flag[0]:
                        break
                time_mod_sleep = 0.001
                import time
                time.sleep(time_mod_sleep)
            # Read outside lock! Only LockState.release_vc provides HB from T1's box.val write.
            assert box.val == 1

        a = threading.Thread(target=t1)
        b = threading.Thread(target=t2)
        a.start()
        b.start()
        a.join()
        b.join()

    # 2. Resumed acquire (T2 blocks on lock while T1 holds it and writes box.val).
    def resumed_acquire_hb() -> None:
        lock = threading.Lock()
        box = SimpleNamespace(val=0)
        entered = threading.Event()

        def t1() -> None:
            with lock:
                entered.set()
                import time
                time.sleep(0.002)
                box.val = 42

        a = threading.Thread(target=t1)
        a.start()
        entered.wait()
        # T2 blocks on lock until T1 releases, then reads box.val outside lock.
        with lock:
            pass
        assert box.val == 42
        a.join()

    # 3. Recursive lock restore (RLock depth 2 released by Condition.wait -> restored on wakeup).
    def rlock_restore_hb() -> None:
        rlock = threading.RLock()
        cond = threading.Condition(rlock)
        box = SimpleNamespace(val=0)
        ready = False

        def t2() -> None:
            nonlocal ready
            with cond:
                box.val = 77
                ready = True
                cond.notify()

        with rlock:
            with rlock:
                b = threading.Thread(target=t2)
                b.start()
                while not ready:
                    cond.wait()
        # Outside all locks: HB from T2's lock release -> rlock_acquire_restore!
        assert box.val == 77
        b.join()

    # 4. Condition-mediated inline Lock release (Condition(Lock()).wait releases Lock directly).
    def cond_inline_release_hb() -> None:
        lock = threading.Lock()
        cond = threading.Condition(lock)
        box = SimpleNamespace(val=0, out=0)
        waiting = [False]

        def t1() -> None:
            with cond:
                box.val = 99
                waiting[0] = True
                cond.wait()

        def t2() -> None:
            while True:
                with cond:
                    if waiting[0]:
                        cond.notify()
                        break
                import time
                time.sleep(0.001)
            # Read box.val outside lock: HB via Condition.wait()'s inline Lock release!
            box.out = box.val

        a = threading.Thread(target=t1)
        b = threading.Thread(target=t2)
        a.start()
        b.start()
        a.join()
        b.join()
        assert box.out == 99

    # 5. Negative check: post-release write WITHOUT subsequent lock acquire IS still a real race!
    def post_release_real_race() -> None:
        lock = threading.Lock()
        box = SimpleNamespace(val=0)
        flag = [False]

        def t1() -> None:
            with lock:
                flag[0] = True
            box.val = 123  # AFTER lock release!

        def t2() -> None:
            while True:
                with lock:
                    if flag[0]:
                        break
                import time
                time.sleep(0.001)
            _ = box.val

        a = threading.Thread(target=t1)
        b = threading.Thread(target=t2)
        a.start()
        b.start()
        a.join()
        b.join()

    _ = immediate_acquire_hb
    assert _run_races(immediate_acquire_no_event_hb, "l07_imm") == []
    assert _run_races(resumed_acquire_hb, "l07_resumed") == []
    assert _run_races(rlock_restore_hb, "l07_rlock") == []
    assert _run_races(cond_inline_release_hb, "l07_cond") == []
    assert _run_races(post_release_real_race, "l07_real_race") != []


# ---------------------------------------------------------------------------
# L-PY-08: Numeric dict keys (1 vs 1.0) & zero user __hash__/__eq__ under _sched_lock
# ---------------------------------------------------------------------------


def test_l_py_08_numeric_dict_keys_and_no_user_hash_eq_under_sched_lock(tmp_path: Path) -> None:
    assert is_safe_race_key_primitive(1) is True
    assert is_safe_race_key_primitive(1.0) is True
    assert is_safe_race_key_primitive(1 + 0j) is True
    assert is_safe_race_key_primitive((1, 2.0, 3 + 0j)) is True

    class EvilInt(int):
        pass

    class EvilTuple(tuple):
        pass

    assert is_safe_race_key_primitive(EvilInt(1)) is False
    assert is_safe_race_key_primitive(EvilTuple((1, 2))) is False
    assert is_safe_race_key_primitive((1, EvilInt(2))) is False

    # 1. Numeric equality across int / float / complex / tuple dict keys detects data races.
    def _run_dict_race(target_fn: Any, sub_dir: str) -> list[dict[str, Any]]:
        run_dir = tmp_path / sub_dir
        res = RewindSession(
            run_dir=run_dir,
            seed=1,
            detect_races=True,
            suppress_exceptions=False,
        ).run(target_fn)
        assert res.status == "pass", res.failure
        return [
            json.loads(line)
            for line in (run_dir / "events.jsonl").read_text(encoding="utf-8").splitlines()
            if json.loads(line)["op"] == "diag.data_race"
        ]

    def int_vs_float_race() -> None:
        d = {1: 0}

        def w() -> None:
            d[1] = 10

        def r() -> None:
            _ = d[1.0]

        a = threading.Thread(target=w)
        b = threading.Thread(target=r)
        a.start()
        b.start()
        a.join()
        b.join()

    def complex_vs_int_race() -> None:
        d = {1: 0}

        def w() -> None:
            d[1 + 0j] = 20

        def r() -> None:
            _ = d[1]

        a = threading.Thread(target=w)
        b = threading.Thread(target=r)
        a.start()
        b.start()
        a.join()
        b.join()

    def tuple_numeric_race() -> None:
        d = {(1, 2.0): 0}

        def w() -> None:
            d[(1, 2.0)] = 30

        def r() -> None:
            _ = d[(1.0, 2)]

        a = threading.Thread(target=w)
        b = threading.Thread(target=r)
        a.start()
        b.start()
        a.join()
        b.join()

    def contains_numeric_race() -> None:
        d = {1: 0}

        def w() -> None:
            d[1] = 40

        def r() -> None:
            _ = 1.0 in d

        a = threading.Thread(target=w)
        b = threading.Thread(target=r)
        a.start()
        b.start()
        a.join()
        b.join()

    assert _run_dict_race(int_vs_float_race, "l08_int_float")
    assert _run_dict_race(complex_vs_int_race, "l08_complex_int")
    assert _run_dict_race(tuple_numeric_race, "l08_tuple")
    assert _run_dict_race(contains_numeric_race, "l08_contains")

    # 2. User-defined __hash__/__eq__/__ne__/__lt__/__repr__ must NEVER run while _sched_lock is held.
    locked_invocations: list[str] = []

    def _check_sched_unlocked(hook_name: str) -> None:
        sched = get_active_scheduler()
        if sched is not None and sched._sched_lock.owner_tid == _orig.orig_get_ident():
            locked_invocations.append(hook_name)

    class GuardedIntKey(int):
        def __hash__(self) -> int:
            _check_sched_unlocked("__hash__")
            return super().__hash__()

        def __eq__(self, other: object) -> bool:
            _check_sched_unlocked("__eq__")
            return super().__eq__(other)

        def __ne__(self, other: object) -> bool:
            _check_sched_unlocked("__ne__")
            return super().__ne__(other)

        def __lt__(self, other: object) -> bool:
            _check_sched_unlocked("__lt__")
            return super().__lt__(other)

        def __repr__(self) -> str:
            _check_sched_unlocked("__repr__")
            return super().__repr__()

    def user_key_program() -> None:
        k1 = GuardedIntKey(1)
        k_neg = GuardedIntKey(-1)
        d: dict[Any, int] = {1: 0, k1: 1}
        lst = [10, 20]

        def t1() -> None:
            d[k1] = 2
            _ = lst[k_neg]

        def t2() -> None:
            _ = d[1]
            _ = d[k1]
            _ = lst[-1]

        a = threading.Thread(target=t1)
        b = threading.Thread(target=t2)
        a.start()
        b.start()
        a.join()
        b.join()

    res_u = RewindSession(
        run_dir=tmp_path / "l08_user_key",
        seed=1,
        detect_races=True,
        detect_check_then_act=True,
        suppress_exceptions=False,
    ).run(user_key_program)
    assert res_u.status == "pass", res_u.failure
    assert locked_invocations == []

    # Direct scheduler.record_mem_access path with unsafe GuardedIntKey also never executes under _sched_lock.
    sched = _make_sched(tmp_path / "l08_direct", detect_races=True)
    sched.start()
    try:
        sched._next_tid = 2
        sched.live_thread_count = 2
        k_bad = GuardedIntKey(-1)
        d_raw: dict[Any, int] = {-1: 1}
        lst_raw = [1, 2]
        assert normalize_subscript_key(lst_raw, k_bad) is k_bad
        sched.record_mem_access(("subscr", "dict:9", k_bad), "dict:9[bad]", True, "loc:1", container_id="dict:9", sub_key=k_bad, base_obj=d_raw)
        sched.record_mem_access(("subscr", "dict:9", "*"), "dict:9[*]", False, "loc:2", container_id="dict:9", sub_key="*", base_obj=d_raw)
    finally:
        sched.finish()
    assert locked_invocations == []


# ---------------------------------------------------------------------------
# L-PY-09: Persist committed broken state on RewindBarrier across sessions
# ---------------------------------------------------------------------------


def test_l_py_09_barrier_broken_persists_across_sessions(tmp_path: Path) -> None:
    patch.install_patches()

    # 1. Abort inside Session 1 persists across Session 1 exit and into Session 2; reset clears it.
    b_abort = threading.Barrier(2)
    RewindSession(run_dir=tmp_path / "l09_abort_1", seed=1, suppress_exceptions=False).run(b_abort.abort)
    assert b_abort.broken is True
    with pytest.raises(threading.BrokenBarrierError):
        b_abort.wait(timeout=0.05)

    res_s2 = RewindSession(run_dir=tmp_path / "l09_abort_2", seed=1, suppress_exceptions=True).run(
        lambda: b_abort.wait(timeout=0.05)
    )
    assert res_s2.status == "fail"
    assert res_s2.failure is not None and "BrokenBarrierError" in res_s2.failure.message

    RewindSession(run_dir=tmp_path / "l09_abort_reset", seed=1, suppress_exceptions=False).run(b_abort.reset)
    assert b_abort.broken is False

    # 2. Timeout inside Session 1 persists as broken=True outside and in Session 2.
    b_timeout = threading.Barrier(2)
    res_to = RewindSession(run_dir=tmp_path / "l09_to_1", seed=1, suppress_exceptions=True).run(
        lambda: b_timeout.wait(timeout=0.01)
    )
    assert res_to.status == "fail"
    assert b_timeout.broken is True
    res_to2 = RewindSession(run_dir=tmp_path / "l09_to_2", seed=1, suppress_exceptions=True).run(
        lambda: b_timeout.wait(timeout=0.01)
    )
    assert res_to2.status == "fail"
    assert res_to2.failure is not None and "BrokenBarrierError" in res_to2.failure.message

    # 3. Action failure inside Session 1 persists as broken=True outside and in Session 2.
    def _boom_action() -> None:
        raise ValueError("barrier action exploded")

    b_action = threading.Barrier(1, action=_boom_action)
    res_act = RewindSession(run_dir=tmp_path / "l09_act_1", seed=1, suppress_exceptions=True).run(
        b_action.wait
    )
    assert res_act.status == "fail"
    assert b_action.broken is True
    res_act2 = RewindSession(run_dir=tmp_path / "l09_act_2", seed=1, suppress_exceptions=True).run(
        b_action.wait
    )
    assert res_act2.status == "fail"
    assert res_act2.failure is not None and "BrokenBarrierError" in res_act2.failure.message

    # 4. Abort outside session also initializes BarrierState.broken=True in subsequent session.
    b_pre = threading.Barrier(2)
    b_pre.abort()
    assert b_pre.broken is True
    res_pre = RewindSession(run_dir=tmp_path / "l09_pre", seed=1, suppress_exceptions=True).run(
        lambda: b_pre.wait(timeout=0.05)
    )
    assert res_pre.status == "fail"
    assert res_pre.failure is not None and "BrokenBarrierError" in res_pre.failure.message


# ---------------------------------------------------------------------------
# L-PY-10: CapsuleV2Recorder.begin_test() snapshots scheduler.base_wall_epoch_ns
# ---------------------------------------------------------------------------


def test_l_py_10_capsule_recorder_snapshots_scheduler_epoch(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    host_times = iter([9_999_000_000_000_000_001, 9_999_000_000_000_000_002])
    monkeypatch.setattr(_orig, "orig_time_ns", lambda: next(host_times))

    # Outside Rewind: uses host _orig.orig_time_ns().
    rec = CapsuleV2Recorder()
    rec.begin_test("host_only")
    cap_host = rec.freeze_on_failure(
        target_id="host_only",
        exception_class="RuntimeError",
        message="host",
        sample_threads=False,
    )
    assert cap_host.entropy_header.virtual_clock_epoch_ns == 9_999_000_000_000_000_001

    # Under Rewind: uses active scheduler's base_wall_epoch_ns instead of host _orig.orig_time_ns().
    expected_epoch = resolve_clock_epoch_preset("y2038")
    captured: list[int] = []

    def under_rewind() -> None:
        sched = get_active_scheduler()
        assert sched is not None
        assert sched.base_wall_epoch_ns == expected_epoch
        rec.begin_test("under_rewind")
        cap = rec.freeze_on_failure(
            target_id="under_rewind",
            exception_class="AssertionError",
            message="deterministic",
            sample_threads=False,
        )
        captured.append(cap.entropy_header.virtual_clock_epoch_ns)

    res = RewindSession(
        run_dir=tmp_path / "l10_sess",
        seed=1,
        clock_epoch_preset="y2038",
        suppress_exceptions=False,
    ).run(under_rewind)
    assert res.status == "pass", res.failure
    assert captured == [expected_epoch]


# ---------------------------------------------------------------------------
# L-PY-11: Pytest 9 generator collection failure in pytest_collectreport
# ---------------------------------------------------------------------------


def test_l_py_11_pytest_collectreport_generator_harness_error(tmp_path: Path) -> None:
    test_file = tmp_path / "test_l_py_11_mod.py"
    test_file.write_text("def test_placeholder():\n    pass\n", encoding="utf-8")

    plugin_file = tmp_path / "conftest.py"
    plugin_file.write_text(
        """
import pytest

def pytest_pycollect_makeitem(collector, name, obj):
    if name == "test_placeholder":
        pytest.fail("'yield' keyword is allowed in fixtures, but not in tests", pytrace=False)
""",
        encoding="utf-8",
    )

    target = str(test_file)
    fn, inc = worker._build_target_callable(
        SimpleNamespace(target_kind="pytest", target=target), tmp_path
    )
    res = RewindSession(
        run_dir=tmp_path / "l11_sess",
        seed=1,
        include_paths=inc,
        project_root=tmp_path,
        track_target_reached=True,
        target_name=target,
        suppress_exceptions=True,
    ).run(fn)
    assert res.status == "harness_error", res
    assert res.failure is not None and res.failure.kind == "harness_error", res
    assert "'yield' keyword is allowed in fixtures, but not in tests" in res.failure.message
    assert res.target_reached is False
    assert res.valid_completion is False


# ---------------------------------------------------------------------------
# L-PY-12: load_parent_events checks line == canonical_line per line
# ---------------------------------------------------------------------------


def test_l_py_12_load_parent_events_per_line_canonical_check() -> None:
    canon_1 = _canonical_event_json(1, 100, "T0", "STEP", "line", "a.py:1", "r1", "d1")
    # Non-canonical line 2: valid JSON event fields, but reordered keys and extra key.
    non_canon_2 = (
        '{"t":200,"step":2,"tid":"T0","kind":"STEP","op":"line",'
        '"loc":"a.py:2","res":"r2","detail":"d2","extra":1}'
    )
    # Non-canonical line 3: valid JSON with ASCII \\u escape for ordinary BMP character 'a'.
    non_canon_3 = (
        '{"step":3,"t":300,"tid":"T0","kind":"STEP","op":"line",'
        '"loc":"a.py:3","res":"\\u0061","detail":"d3"}'
    )
    canon_4 = _canonical_event_json(4, 400, "T0", "STEP", "line", "a.py:4", "r4", "d4")

    text = "\n".join([canon_1, non_canon_2, non_canon_3, canon_4]) + "\n"
    pdata = load_parent_events(
        parent_events_text=text,
        collect_turbo_raw=True,
        turbo_until=10,
    )
    assert pdata is not None
    assert len(pdata.events) == 4
    assert pdata.turbo_raw[0] == (canon_1 + "\n").encode("utf-8")
    assert pdata.turbo_raw[1] is None
    assert pdata.turbo_raw[2] is None
    assert pdata.turbo_raw[3] == (canon_4 + "\n").encode("utf-8")
