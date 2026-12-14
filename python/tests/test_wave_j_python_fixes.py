"""Regression tests for Wave J Neon Python findings (J-PY-01..11)."""

from __future__ import annotations

import contextvars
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

from rewindpy import _orig, capsule_v2, detectors_sota, native_bridge, patch, protocol, runtime, worker
from rewindpy.capsule_v2 import (
    CapsuleV2,
    CapsuleV2Recorder,
    ClockRngEntry,
    ClockRngKind,
    EntropyHeader,
    EnvFileTable,
    FailureAnchor,
    SampledThread,
    SyncOpKind,
    SyncRingEntry,
    WireDirection,
    WireFrame,
    WireProtocol,
    escape_surrogate_str,
    unescape_surrogate_str,
)
from rewindpy.detectors_sota import (
    NetReplayDivergenceError,
    SotaRuntimeConfig,
    WireFrameNetController,
    get_active_wire_controller,
    get_sota_config,
    reset_sota_detectors,
    set_sota_config,
    sota_context,
)
from rewindpy.monitor import RewindMonitor, _is_pure_property_getter
from rewindpy.native_bridge import (
    FLAG_WRITE,
    KIND_ATTR_WRITE,
    CodeActionTable,
    NativeRingBuffer,
    RING_CAPACITY,
    _IdentityWeakCache,
    _IdentityWeakSet,
)
from rewindpy.protocol import decode_uleb128, encode_uleb128
from rewindpy.runtime import RewindSession, get_active_session
from rewindpy.scheduler import RewindScheduler, get_active_scheduler


@pytest.fixture(autouse=True)
def _clean_runtime_state():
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
    if native_bridge._native_mod is not None:
        return native_bridge._native_mod

    repo_root = Path(__file__).resolve().parents[2]
    c_src = repo_root / "python" / "native" / "rewindpy_native.c"
    if not c_src.exists():
        # Check built bazel-bin .so when invoked outside Bazel sandbox or via workspace path.
        for candidate in (
            repo_root / "bazel-bin" / "python" / "rewindpy_native.so",
        ):
            if candidate.exists():
                spec = importlib.util.spec_from_file_location("rewindpy_native", candidate)
                if spec is not None and spec.loader is not None:
                    mod = importlib.util.module_from_spec(spec)
                    spec.loader.exec_module(mod)
                    return mod
        pytest.skip("rewindpy_native.c / .so unavailable inside Bazel sandbox runfiles")

    inc_dir = sysconfig.get_path("include")
    cc = shutil.which("clang") or shutil.which("cc") or shutil.which("gcc")
    if not inc_dir or not Path(inc_dir, "Python.h").exists() or cc is None:
        pytest.skip("C compiler or Python.h headers unavailable")

    out_dir = tmp_path_factory.mktemp("wave_j_native_ext")
    out_so = out_dir / f"rewindpy_native_{sys.version_info[0]}{sys.version_info[1]}.so"
    cmd = [
        cc,
        "-std=c11",
        "-O2",
        "-Wall",
        "-Wextra",
        "-Werror",
        f"-I{inc_dir}",
        "-shared",
        str(c_src),
        "-o",
        str(out_so),
    ]
    if sys.platform == "darwin":
        cmd.extend(["-undefined", "dynamic_lookup"])
    else:
        cmd.append("-fPIC")
    subprocess.run(cmd, check=True)

    spec = importlib.util.spec_from_file_location("rewindpy_native", out_so)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    assert mod.is_native() is True
    return mod


# ---------------------------------------------------------------------------
# J-PY-01: Condition.wait notification ticket before releasing external/wrapped locks
# ---------------------------------------------------------------------------


def test_j_py_01_cond_wait_preregisters_ticket_and_cleans_up_on_release_error(
    tmp_path: Path,
) -> None:
    patch.install_patches()

    class _CustomWrappedLock:
        """Custom lock whose release() yields/allows another thread to notify before returning."""

        def __init__(self, *, use_save_restore: bool = False, return_none_save: bool = False) -> None:
            self._inner = threading.Lock()
            self._use_save_restore = use_save_restore
            self._return_none_save = return_none_save
            self.restore_calls: list[Any] = []
            self.on_release_hook: Any = None
            self.fail_release = False
            if use_save_restore:
                self._release_save = self._impl_release_save
                self._acquire_restore = self._impl_acquire_restore

        def acquire(self, blocking: bool = True, timeout: float = -1) -> bool:
            return self._inner.acquire(blocking, timeout)

        def release(self) -> None:
            if self.fail_release:
                raise RuntimeError("release boom")
            self._inner.release()
            if self.on_release_hook is not None:
                hook = self.on_release_hook
                self.on_release_hook = None
                hook()

        def __enter__(self) -> bool:
            return self.acquire()

        def __exit__(self, *args: Any) -> None:
            self.release()

        def _is_owned(self) -> bool:
            return self._inner._is_owned()

        def _impl_release_save(self) -> Any:
            if self.fail_release:
                raise RuntimeError("release_save boom")
            self._inner.release()
            if self.on_release_hook is not None:
                hook = self.on_release_hook
                self.on_release_hook = None
                hook()
            return None if self._return_none_save else ("saved", 1)

        def _impl_acquire_restore(self, state: Any) -> None:
            self.restore_calls.append(state)
            self._inner.acquire()

    def _run_session_cases() -> None:
        # 1. Pre-notify during external release() without _release_save must NOT be lost.
        lock1 = _CustomWrappedLock(use_save_restore=False)
        cond1 = threading.Condition(lock1)
        signaled = [False]

        def _trigger_notifier_during_release() -> None:
            def _notifier() -> None:
                with lock1:
                    signaled[0] = True
                    cond1.notify()

            t = threading.Thread(target=_notifier)
            t.start()
            t.join()

        lock1.on_release_hook = _trigger_notifier_during_release
        with lock1:
            assert cond1.wait(timeout=1.0) is True
            assert signaled[0] is True
            assert lock1._is_owned() is True

        # 2. Custom _release_save() returning None with timeout=0 still delivers pre-notification
        #    and restores via _acquire_restore(None) rather than calling acquire().
        lock2 = _CustomWrappedLock(use_save_restore=True, return_none_save=True)
        cond2 = threading.Condition(lock2)

        def _self_notify_during_save() -> None:
            lock2._inner.acquire()
            try:
                cond2.notify()
            finally:
                lock2._inner.release()

        lock2.on_release_hook = _self_notify_during_save
        with lock2:
            assert cond2.wait(timeout=0) is True
            assert lock2.restore_calls == [None]

        # 3. Failing release() / _release_save() cleans up ticket so subsequent notify(1)
        #    still wakes a genuine blocked waiter.
        sched = get_active_scheduler()
        assert sched is not None
        lock3 = _CustomWrappedLock(use_save_restore=False)
        cond3 = threading.Condition(lock3)
        lock3.acquire()
        lock3.fail_release = True
        try:
            with pytest.raises(RuntimeError, match="release boom"):
                cond3.wait()
            cst = sched._get_cond_state(cond3)
            assert len(cst.waiters) == 0
        finally:
            lock3.fail_release = False
            lock3.release()

        woke = [False]

        def _real_waiter() -> None:
            with lock3:
                woke[0] = cond3.wait(timeout=1.0)

        wt = threading.Thread(target=_real_waiter)
        wt.start()
        sched.sleep(0.01)
        with lock3:
            cond3.notify(1)
        wt.join()
        assert woke[0] is True

    res = RewindSession(
        run_dir=tmp_path / "sess_j_py_01",
        seed=1,
        detect_races=True,
        suppress_exceptions=False,
    ).run(_run_session_cases)
    assert res.status == "pass", res.failure

    # 4. Fallback path (outside active RewindSession): failed release cleans _fallback_waiters
    #    and _release_save returning None still invokes _acquire_restore(None).
    fb_lock = _CustomWrappedLock(use_save_restore=True, return_none_save=True)
    fb_cond = threading.Condition(fb_lock)
    fb_lock.acquire()
    fb_lock.fail_release = True
    try:
        with pytest.raises(RuntimeError, match="release_save boom"):
            fb_cond.wait()
        assert fb_cond._fallback_waiters == []
    finally:
        fb_lock.fail_release = False
        fb_lock.release()

    def _fb_notify_during_save() -> None:
        fb_lock._inner.acquire()
        try:
            fb_cond.notify()
        finally:
            fb_lock._inner.release()

    fb_lock.on_release_hook = _fb_notify_during_save
    with fb_lock:
        assert fb_cond.wait(timeout=1.0) is True
        assert fb_lock.restore_calls == [None]
        assert fb_cond._fallback_waiters == []


# ---------------------------------------------------------------------------
# J-PY-02: Rollback scheduler & thread wrapper state when OS thread creation fails
# ---------------------------------------------------------------------------


def test_j_py_02_thread_start_failure_rolls_back_scheduler_and_wrapper_state(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    patch.install_patches()

    # Create a raw stdlib Thread before running inside session to test _patched_orig_Thread_start too.
    raw_thread_executed: list[str] = []
    raw_t = _orig.orig_Thread(target=lambda: raw_thread_executed.append("ran"))
    raw_t._started = patch.RewindEvent()  # type: ignore[attr-defined]

    def _program() -> None:
        sched = get_active_scheduler()
        assert sched is not None
        assert sched.live_thread_count == 1
        threads_before = dict(sched._threads)
        ordered_before = list(sched._threads_ordered)
        done_before = list(sched._worker_done_events)
        next_tid_before = sched._next_tid

        ran_wrapped: list[str] = []
        wt = threading.Thread(target=lambda: ran_wrapped.append("ok"))

        real_start_new = _orig.orig_start_new_thread

        def _boom_start_new(fn: Any, args: Any, kwargs: Any = None) -> int:
            raise RuntimeError("can't start new thread")

        monkeypatch.setattr(_orig, "orig_start_new_thread", _boom_start_new)

        # 1. RewindThread.start() rollback inside active session
        with pytest.raises(RuntimeError, match="can't start new thread"):
            wt.start()
        assert sched.live_thread_count == 1
        assert sched._threads == threads_before
        assert sched._threads_ordered == ordered_before
        assert sched._worker_done_events == done_before
        assert sched._next_tid == next_tid_before
        assert (next_tid_before, 0) not in sched._actor_vcs
        assert wt._managed is None
        assert wt._rewind_started is False
        assert not wt._started.is_set()
        wt.daemon = True
        with pytest.raises(RuntimeError, match="cannot join thread before it is started"):
            wt.join()

        # 2. _patched_orig_Thread_start rollback including RewindEvent _started restoration
        orig_ev = raw_t._started
        with pytest.raises(RuntimeError, match="can't start new thread"):
            raw_t.start()
        assert sched.live_thread_count == 1
        assert sched._threads == threads_before
        assert sched._threads_ordered == ordered_before
        assert sched._worker_done_events == done_before
        assert getattr(raw_t, "_rewind_managed", None) is None
        assert getattr(raw_t, "_managed", None) is None
        assert raw_t._started is orig_ev
        assert not raw_t._started.is_set()

        # Restore orig_start_new_thread and verify both threads can now start and finish cleanly!
        monkeypatch.setattr(_orig, "orig_start_new_thread", real_start_new)
        wt.start()
        wt.join()
        raw_t.start()
        raw_t.join()
        assert ran_wrapped == ["ok"]
        assert raw_thread_executed == ["ran"]
        assert sched.live_thread_count == 1

    res = RewindSession(
        run_dir=tmp_path / "sess_j_py_02",
        seed=5,
        detect_races=True,
        suppress_exceptions=False,
    ).run(_program)
    assert res.status == "pass", res.failure

    # 3. Standalone RewindThread.start() outside session also rolls back if orig Thread start fails.
    real_orig_thread = _orig.orig_Thread

    class _FailingStartThread(real_orig_thread):  # type: ignore[valid-type, misc]
        def start(self) -> None:
            raise RuntimeError("standalone thread start failed")

    monkeypatch.setattr(_orig, "orig_Thread", _FailingStartThread)
    standalone_ran: list[str] = []
    st = threading.Thread(target=lambda: standalone_ran.append("standalone"))
    with pytest.raises(RuntimeError, match="standalone thread start failed"):
        st.start()
    assert st._orig_thread is None
    assert st._rewind_started is False
    assert not st._started.is_set()
    monkeypatch.setattr(_orig, "orig_Thread", real_orig_thread)
    st.start()
    st.join()
    assert standalone_ran == ["standalone"]


# ---------------------------------------------------------------------------
# J-PY-03: Reject coroutine/generator/asyncgen on sync unittest.TestCase
# ---------------------------------------------------------------------------


def test_j_py_03_rejects_async_and_gen_on_sync_unittest_preserves_async_runners(
    tmp_path: Path, recwarn: pytest.WarningsRecorder
) -> None:
    test_file = tmp_path / "test_j_py_03_cases.py"
    test_file.write_text(
        """
import asyncio
import functools
import unittest

HITS = []

async def _helper_coro():
    HITS.append("helper_coro")

def _async_decorator(fn):
    @functools.wraps(fn)
    async def wrapper(self):
        return await fn(self)
    return wrapper

class SyncInvalidCases(unittest.TestCase):
    async def test_coro(self):
        HITS.append("coro_body")
        assert False

    def test_gen(self):
        HITS.append("gen_body")
        yield 1

    async def test_asyncgen(self):
        HITS.append("asyncgen_body")
        yield 1

    def test_returns_coro(self):
        return _helper_coro()

    def test_returns_gen(self):
        return (x for x in [1, 2])

    @_async_decorator
    async def test_wrapped_coro(self):
        HITS.append("wrapped_coro")

    @unittest.expectedFailure
    async def test_xfail_coro(self):
        HITS.append("xfail_coro")

class MixedSyncAndAsync(unittest.TestCase):
    def test_sync_ok(self):
        HITS.append("mixed_sync_ok")

    async def test_bad_async(self):
        HITS.append("mixed_bad_async")

class ValidAsyncioCases(unittest.IsolatedAsyncioTestCase):
    async def test_ok(self):
        await asyncio.sleep(0)
        HITS.append("isolated_ok")

    async def test_fail(self):
        await asyncio.sleep(0)
        self.fail("expected isolated failure")

class CustomAsyncRunnerCase(unittest.TestCase):
    def _callTestMethod(self, method):
        res = method()
        if hasattr(res, "__await__"):
            asyncio.run(res)

    async def test_custom_async(self):
        await asyncio.sleep(0)
        HITS.append("custom_async_ok")
""",
        encoding="utf-8",
    )

    bad_methods = (
        "test_coro",
        "test_gen",
        "test_asyncgen",
        "test_returns_coro",
        "test_returns_gen",
        "test_wrapped_coro",
        "test_xfail_coro",
    )

    for runner_kind in ("unittest", "pytest"):
        for meth in bad_methods:
            target = f"test_j_py_03_cases.py::SyncInvalidCases::{meth}"
            cfg = SimpleNamespace(target_kind=runner_kind, target=target)
            fn, inc = worker._build_target_callable(cfg, tmp_path)
            sess = RewindSession(
                run_dir=tmp_path / f"run_{runner_kind}_{meth}",
                seed=1,
                include_paths=inc,
                project_root=tmp_path,
                track_target_reached=True,
                target_name=target,
                suppress_exceptions=True,
            )
            res = sess.run(fn)
            assert res.status == "fail", (runner_kind, meth, res)
            assert res.target_reached is False, (runner_kind, meth, res)
            assert res.valid_completion is False, (runner_kind, meth, res)
            assert res.failure is not None
            assert "Synchronous unittest.TestCase method" in res.failure.message

        # Mixed suite: one sync test passes + one async test invalid -> must still reject!
        mixed_target = "test_j_py_03_cases.py::MixedSyncAndAsync"
        fn_mix, inc_mix = worker._build_target_callable(
            SimpleNamespace(target_kind=runner_kind, target=mixed_target),
            tmp_path,
        )
        res_mix = RewindSession(
            run_dir=tmp_path / f"mixed_{runner_kind}",
            seed=1,
            include_paths=inc_mix,
            project_root=tmp_path,
            track_target_reached=True,
            target_name=mixed_target,
            suppress_exceptions=True,
        ).run(fn_mix)
        assert res_mix.status == "fail", (runner_kind, res_mix)
        assert res_mix.failure is not None
        assert "Synchronous unittest.TestCase method" in res_mix.failure.message

        # Valid IsolatedAsyncioTestCase continues to pass and fail normally!
        ok_target = "test_j_py_03_cases.py::ValidAsyncioCases::test_ok"
        fn_ok, inc_ok = worker._build_target_callable(
            SimpleNamespace(target_kind=runner_kind, target=ok_target),
            tmp_path,
        )
        res_ok = RewindSession(
            run_dir=tmp_path / f"iatc_ok_{runner_kind}",
            seed=1,
            include_paths=inc_ok,
            project_root=tmp_path,
            track_target_reached=True,
            target_name=ok_target,
            suppress_exceptions=False,
        ).run(fn_ok)
        assert res_ok.status == "pass", (runner_kind, res_ok.failure)
        assert res_ok.target_reached is True

        fail_target = "test_j_py_03_cases.py::ValidAsyncioCases::test_fail"
        fn_fail, inc_fail = worker._build_target_callable(
            SimpleNamespace(target_kind=runner_kind, target=fail_target),
            tmp_path,
        )
        res_fail = RewindSession(
            run_dir=tmp_path / f"iatc_fail_{runner_kind}",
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
        assert "expected isolated failure" in res_fail.failure.message

        # Custom TestCase overriding _callTestMethod is also preserved!
        custom_target = "test_j_py_03_cases.py::CustomAsyncRunnerCase::test_custom_async"
        fn_custom, inc_custom = worker._build_target_callable(
            SimpleNamespace(target_kind=runner_kind, target=custom_target),
            tmp_path,
        )
        res_custom = RewindSession(
            run_dir=tmp_path / f"custom_{runner_kind}",
            seed=1,
            include_paths=inc_custom,
            project_root=tmp_path,
            track_target_reached=True,
            target_name=custom_target,
            suppress_exceptions=False,
        ).run(fn_custom)
        assert res_custom.status == "pass", (runner_kind, res_custom.failure)
        assert res_custom.target_reached is True

    # No RuntimeWarning ("coroutine '...' was never awaited") leaked.
    coro_warnings = [w for w in recwarn if "never awaited" in str(w.message)]
    assert coro_warnings == []


# ---------------------------------------------------------------------------
# J-PY-04: Preserve deferred outbound mismatch from close_virtual_socket on caught exception
# ---------------------------------------------------------------------------


def test_j_py_04_deferred_outbound_mismatch_preserved_when_exception_caught(
    tmp_path: Path,
) -> None:
    outbound_frames = [
        WireFrame(
            conn_id=1,
            protocol=WireProtocol.TCP,
            direction=WireDirection.OUTBOUND,
            seq=0,
            payload_bytes=b"HELLO_WORLD",
        ),
    ]
    patch.install_patches()

    # 1. sota_context: close() during caught RuntimeError must not mask RuntimeError inside try/except,
    #    AND must fail with NetReplayDivergenceError once sota_context exits normally.
    with pytest.raises(NetReplayDivergenceError, match="LLO_WORLD"):
        with sota_context(net_replay=True, net_replay_frames=outbound_frames):
            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            sock.connect(("198.51.100.1", 9000))
            sock.send(b"HE")
            caught = False
            try:
                try:
                    raise RuntimeError("transient error")
                finally:
                    sock.close()
            except RuntimeError:
                caught = True
            assert caught is True

    # 2. RewindSession: same caught exception during close() must result in status="divergence".
    def _caught_close_in_session() -> None:
        sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        sock.connect(("198.51.100.1", 9000))
        sock.send(b"HE")
        try:
            try:
                raise ValueError("handled inside test")
            finally:
                sock.close()
        except ValueError:
            pass

    res = RewindSession(
        run_dir=tmp_path / "sess_j_py_04",
        seed=1,
        net_replay=True,
        net_replay_frames=outbound_frames,
        suppress_exceptions=True,
    ).run(_caught_close_in_session)
    assert res.status == "divergence"
    assert res.failure is not None and res.failure.kind == "divergence"


# ---------------------------------------------------------------------------
# J-PY-05: Identity-keyed validated weak-ref caches prevent CodeType structural collisions
# ---------------------------------------------------------------------------


def test_j_py_05_identity_weak_caches_never_collide_on_structurally_equal_codes(
    tmp_path: Path,
) -> None:
    stdlib_dir = Path(sysconfig.get_path("stdlib")).resolve()
    fake_stdlib_file = str(stdlib_dir / "_synthetic_j_py_05_mod.py")
    user_dir = tmp_path / "user_pkg"
    user_dir.mkdir()
    user_file = str(user_dir / "user_mod.py")

    src = "def fn(obj):\n    obj.x = 1\n    return obj.x\n"
    ns_std: dict[str, Any] = {}
    ns_usr: dict[str, Any] = {}
    exec(compile(src, fake_stdlib_file, "exec"), ns_std)
    exec(compile(src, user_file, "exec"), ns_usr)
    code_std = ns_std["fn"].__code__
    code_usr = ns_usr["fn"].__code__

    # CPython CodeType.__eq__ and __hash__ ignore co_filename!
    assert code_std == code_usr
    assert hash(code_std) == hash(code_usr)
    assert code_std is not code_usr

    # 1. Unit test _IdentityWeakCache & _IdentityWeakSet directly.
    cache: _IdentityWeakCache[Any, str] = _IdentityWeakCache()
    wset: _IdentityWeakSet[Any] = _IdentityWeakSet()
    cache[code_std] = "std"
    cache[code_usr] = "usr"
    assert cache[code_std] == "std"
    assert cache[code_usr] == "usr"
    wset.add(code_std)
    assert code_std in wset
    assert code_usr not in wset

    # 2. RewindMonitor caches must treat code_std as ignored and code_usr as non-ignored!
    sched = RewindScheduler(
        mode="run",
        strategy="pct",
        seed=1,
        depth=2,
        max_steps=100,
        timeout_virtual_ns=1_000_000_000,
        schedule_writer=protocol.ScheduleWriter(tmp_path / "sched.bin", seed=1),
        event_writer=protocol.EventWriter(tmp_path / "events.jsonl"),
        project_root=tmp_path,
        unmanaged_block_ms=0,
        record_manifest=False,
    )
    try:
        mon = RewindMonitor(sched, include_paths=[user_dir], project_root=tmp_path)
        assert mon._is_ignored_code(code_std) is True
        assert mon._is_ignored_code(code_usr) is False

        assert mon._format_offset_loc(code_std, 0) != mon._format_offset_loc(code_usr, 0)
        mon._armed_codes.add(code_std)
        assert code_std in mon._armed_codes
        assert code_usr not in mon._armed_codes
        mon._tracked_user_codes.add(code_usr)
        assert code_usr in mon._tracked_user_codes
        assert code_std not in mon._tracked_user_codes

        # Pure getter cache separates distinct structurally-equal getters if needed.
        ns_g1: dict[str, Any] = {}
        ns_g2: dict[str, Any] = {}
        exec(compile("def get_v(o):\n    return o.v\n", fake_stdlib_file, "exec"), ns_g1)
        exec(compile("def get_v(o):\n    return o.v\n", user_file, "exec"), ns_g2)
        assert ns_g1["get_v"].__code__ == ns_g2["get_v"].__code__
        assert _is_pure_property_getter(ns_g1["get_v"]) is True
        assert _is_pure_property_getter(ns_g2["get_v"]) is True

        # CodeActionTable pure-Python fallback separates code_std vs code_usr too.
        table = CodeActionTable(prefer_native=False)
        table.set_code_bitmap(code_std, b"\x55\x55")
        assert table.lookup_action(code_std, 0) == 1
        assert table.lookup_action(code_usr, 0) == 0

        # _cached_frame_loc in patch.py separates structurally equal code across files.
        frame_std = SimpleNamespace(f_code=code_std, f_lineno=2)
        frame_usr = SimpleNamespace(f_code=code_usr, f_lineno=2)
        loc_std = patch._cached_frame_loc(sched, frame_std, is_external=False)
        loc_usr = patch._cached_frame_loc(sched, frame_usr, is_external=False)
        assert loc_std != loc_usr
        assert loc_usr.endswith("user_mod.py:2")

        # GC cleanliness: ephemeral code object evicted cleanly.
        ns_tmp: dict[str, Any] = {}
        exec(compile(src, str(user_dir / "ephem.py"), "exec"), ns_tmp)
        ephem_code = ns_tmp.pop("fn").__code__
        ns_tmp.clear()
        wr = weakref.ref(ephem_code)
        cache[ephem_code] = "ephem"
        wset.add(ephem_code)
        del ephem_code
        gc.collect()
        assert wr() is None
        assert len(cache) == 2
        assert len(wset) == 1
    finally:
        sched.rollback()


# ---------------------------------------------------------------------------
# J-PY-06: Atomic expected_session_id check under native cursor_lock & stale clear_ring
# ---------------------------------------------------------------------------


def test_j_py_06_native_expected_session_id_atomic_guard_and_fallback(
    tmp_path_factory: pytest.TempPathFactory, monkeypatch: pytest.MonkeyPatch
) -> None:
    # 1. Exercise compiled C module directly if available in test environment.
    try:
        mod = _load_native_c_module(tmp_path_factory)
    except pytest.skip.Exception:
        mod = None

    if mod is not None:
        sid1 = mod.reset_ring()
        assert mod.record_mem_event(10, 1, 1, 1, 0x1, 0, KIND_ATTR_WRITE, FLAG_WRITE, expected_session_id=sid1) == 0
        assert mod.ring_stats(expected_session_id=sid1) == (1, 0, RING_CAPACITY)

        sid2 = mod.reset_ring()
        assert sid2 != sid1
        assert mod.record_mem_event(20, 2, 1, 2, 0x2, 0, KIND_ATTR_WRITE, FLAG_WRITE, expected_session_id=sid2) == 0

        # Stale sid1 must NOT touch active sid2 state and returns None / False atomically.
        assert mod.record_mem_event(999, 9, 1, 9, 0x9, 0, KIND_ATTR_WRITE, FLAG_WRITE, expected_session_id=sid1) is None
        assert mod.drain_events(expected_session_id=sid1) is None
        assert mod.peek_events(expected_session_id=sid1) is None
        assert mod.ring_stats(expected_session_id=sid1) is None
        assert mod.clear_ring(expected_session_id=sid1) is False

        # Active sid2 remains completely intact!
        assert mod.ring_session_id() == sid2
        assert mod.ring_stats(expected_session_id=sid2) == (1, 0, RING_CAPACITY)
        assert [e[0] for e in mod.peek_events(expected_session_id=sid2)] == [20]

        # Valid clear_ring(expected_session_id=sid2) returns True without bumping session ID.
        assert mod.clear_ring(expected_session_id=sid2) is True
        assert mod.ring_session_id() == sid2
        assert mod.ring_stats(expected_session_id=sid2) == (0, 0, RING_CAPACITY)
        assert mod.clear_ring() is None  # 0-arg compatibility

        # Embedded NUL keyword rejection on new FASTCALL+KEYWORDS methods too.
        with pytest.raises(TypeError):
            mod.clear_ring(**{"expected_session_id\x00x": sid2})
        with pytest.raises(TypeError):
            mod.ring_stats(**{"expected_session_id\x00x": sid2})

        # NativeRingBuffer integration with real C module: stale handle clear_ring stays fallback-only.
        monkeypatch.setattr(native_bridge, "_native_mod", mod)
        monkeypatch.setattr(native_bridge, "HAS_NATIVE", True)
        ring1 = NativeRingBuffer(prefer_native=True)
        ring2 = NativeRingBuffer(prefer_native=True)
        ring2.record_mem_event(200, 1, 1, 1, 0x1, 0, KIND_ATTR_WRITE, FLAG_WRITE)
        ring1.record_mem_event(100, 2, 1, 2, 0x2, 0, KIND_ATTR_WRITE, FLAG_WRITE)
        assert [e.obj_id for e in ring1.peek_events()] == [100]
        ring1.clear_ring()
        assert ring1.peek_events() == []
        assert ring1.ring_stats() == (0, 0, RING_CAPACITY)
        # ring2 MUST remain active and preserve its native event!
        assert [e.obj_id for e in ring2.drain_events()] == [200]

    # 2. Also verify NativeRingBuffer protocol against a strict synthetic C-shim even inside sandbox.
    class _FakeNativeMod:
        def __init__(self) -> None:
            self.sid = 0
            self.events: list[tuple[int, int, int, int, int, int, int, int]] = []
            self.read_idx = 0
            self.calls: list[tuple[str, int | None]] = []

        def reset_ring(self) -> int:
            self.sid += 1
            self.events.clear()
            self.read_idx = 0
            return self.sid

        def ring_session_id(self) -> int:
            return self.sid

        def record_mem_event(
            self, obj_id, key_hash, tid, step, code_id, offset, kind, flags=0, *, expected_session_id=None
        ):
            self.calls.append(("record", expected_session_id))
            if expected_session_id is not None and expected_session_id != self.sid:
                return None
            seq = len(self.events)
            self.events.append((obj_id, key_hash, tid, step, code_id & 0xFFFFFFFF, offset, kind, flags))
            return seq

        def drain_events(self, max_events=0, *, expected_session_id=None):
            self.calls.append(("drain", expected_session_id))
            if expected_session_id is not None and expected_session_id != self.sid:
                return None
            end = len(self.events) if max_events <= 0 else min(len(self.events), self.read_idx + max_events)
            out = self.events[self.read_idx : end]
            self.read_idx = end
            return out

        def peek_events(self, limit=256, *, expected_session_id=None):
            self.calls.append(("peek", expected_session_id))
            if expected_session_id is not None and expected_session_id != self.sid:
                return None
            unread = self.events[self.read_idx :]
            return unread[-limit:] if limit > 0 else []

        def clear_ring(self, *, expected_session_id=None):
            self.calls.append(("clear", expected_session_id))
            if expected_session_id is not None and expected_session_id != self.sid:
                return False
            self.events.clear()
            self.read_idx = 0
            return True

        def ring_stats(self, *, expected_session_id=None):
            self.calls.append(("stats", expected_session_id))
            if expected_session_id is not None and expected_session_id != self.sid:
                return None
            return (len(self.events), self.read_idx, RING_CAPACITY)

    fake = _FakeNativeMod()
    monkeypatch.setattr(native_bridge, "_native_mod", fake)
    monkeypatch.setattr(native_bridge, "HAS_NATIVE", True)

    r1 = NativeRingBuffer(prefer_native=True)
    r2 = NativeRingBuffer(prefer_native=True)
    r2.record_mem_event(222, 1, 1, 1, 0x1, 0, KIND_ATTR_WRITE, FLAG_WRITE)
    r1.record_mem_event(111, 2, 1, 2, 0x2, 0, KIND_ATTR_WRITE, FLAG_WRITE)
    r1.clear_ring()
    assert ("record", 1) in fake.calls
    assert ("clear", 1) in fake.calls
    assert fake.sid == 2
    assert r1.peek_events() == []
    assert [e.obj_id for e in r2.drain_events()] == [222]


# ---------------------------------------------------------------------------
# J-PY-07: RewindSession.__exit__ validates replay before finish() & nested cleanup
# ---------------------------------------------------------------------------


def test_j_py_07_session_validates_replay_before_finish_and_cleans_up_under_nested_finally(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    outbound_frames = [
        WireFrame(
            conn_id=1,
            protocol=WireProtocol.TCP,
            direction=WireDirection.OUTBOUND,
            seq=0,
            payload_bytes=b"REQUIRED",
        )
    ]
    prev_tz = os.environ.get("TZ")
    os.environ["TZ"] = "America/Los_Angeles"
    try:
        # 1. suppress_exceptions=True: net_replay divergence MUST produce status="divergence"
        #    and still restore TZ, chaos controllers, SOTA config, and wire state.
        sess1 = RewindSession(
            run_dir=tmp_path / "sess_j_py_07_suppressed",
            seed=7,
            timezone="UTC",
            tz_chaos=True,
            locale_chaos=True,
            net_replay=True,
            net_replay_frames=outbound_frames,
            suppress_exceptions=True,
        )
        with sess1:
            pass
        assert sess1.result is not None
        assert sess1.result.status == "divergence"
        assert sess1.result.failure is not None
        assert sess1.result.failure.kind == "divergence"
        assert sess1.result.valid_completion is False
        assert os.environ.get("TZ") == "America/Los_Angeles"
        assert sess1._tz_chaos_ctrl is None
        assert sess1._locale_chaos_ctrl is None
        assert sess1._tz_state is None
        assert get_active_session() is None
        assert get_sota_config().net_replay is False
        assert get_active_wire_controller().has_replay_session is False

        # 2. suppress_exceptions=False: raises NetReplayDivergenceError, result STILL says
        #    status="divergence", AND TZ/chaos/SOTA cleanup still runs.
        sess2 = RewindSession(
            run_dir=tmp_path / "sess_j_py_07_unsuppressed",
            seed=8,
            timezone="UTC",
            tz_chaos=True,
            locale_chaos=True,
            net_replay=True,
            net_replay_frames=outbound_frames,
            suppress_exceptions=False,
        )
        with pytest.raises(NetReplayDivergenceError, match="REQUIRED"):
            with sess2:
                pass
        assert sess2.result is not None
        assert sess2.result.status == "divergence"
        assert os.environ.get("TZ") == "America/Los_Angeles"
        assert sess2._tz_chaos_ctrl is None
        assert sess2._locale_chaos_ctrl is None
        assert get_active_wire_controller().has_replay_session is False

        # 3. Even if LocaleChaosController.restore() throws, tz chaos + TZ env still restore.
        monkeypatch.setattr(
            detectors_sota.LocaleChaosController,
            "restore",
            lambda self: (_ for _ in ()).throw(RuntimeError("locale restore fail")),
        )
        sess3 = RewindSession(
            run_dir=tmp_path / "sess_j_py_07_nested",
            seed=9,
            timezone="UTC",
            tz_chaos=True,
            locale_chaos=True,
            suppress_exceptions=True,
        )
        with pytest.raises(RuntimeError, match="locale restore fail"):
            with sess3:
                pass
        assert os.environ.get("TZ") == "America/Los_Angeles"
        assert sess3._tz_chaos_ctrl is None
        assert sess3._tz_state is None
        assert get_active_session() is None
    finally:
        if prev_tz is None:
            os.environ.pop("TZ", None)
        else:
            os.environ["TZ"] = prev_tz


# ---------------------------------------------------------------------------
# J-PY-08: Transactional set_sota_config and sota_context on invalid replay frames
# ---------------------------------------------------------------------------


def test_j_py_08_set_sota_config_and_sota_context_are_transactional(tmp_path: Path) -> None:
    valid_frames = [
        WireFrame(
            conn_id=1,
            protocol=WireProtocol.TCP,
            direction=WireDirection.INBOUND,
            seq=0,
            payload_bytes=b"GOOD_INBOUND",
        )
    ]
    corrupt_path = tmp_path / "corrupt_frames.json"
    corrupt_path.write_text("{invalid json", encoding="utf-8")

    with sota_context(seed=4242, fs_chaos=True, dns_chaos=True, net_replay=True, net_replay_frames=valid_frames):
        # 1. Failed set_sota_config() must NOT overwrite active config or clear wire frames.
        with pytest.raises(Exception):
            set_sota_config(
                SotaRuntimeConfig(
                    seed=9999,
                    fs_chaos=True,
                    net_replay=True,
                    net_replay_path=corrupt_path,
                )
            )
        assert get_sota_config().seed == 4242
        assert get_active_wire_controller().has_replay_frames is True

        # 2. Failed sota_context() entry must restore prev config AND prev FS/DNS chaos controllers.
        with pytest.raises(Exception):
            with sota_context(
                seed=8888,
                fs_chaos=True,
                dns_chaos=True,
                net_replay=True,
                net_replay_path=corrupt_path,
            ):
                pass
        assert get_sota_config().seed == 4242
        assert detectors_sota._ACTIVE_FS_CHAOS._seed == 4242
        assert detectors_sota._ACTIVE_DNS_CHAOS._seed == 4242
        assert get_active_wire_controller().next_replay_payload(1, WireProtocol.TCP) == b"GOOD_INBOUND"


# ---------------------------------------------------------------------------
# J-PY-09: RewindThread context= kwarg & context.run execution (Python 3.14)
# ---------------------------------------------------------------------------


def test_j_py_09_rewind_thread_supports_context_kwarg(tmp_path: Path) -> None:
    patch.install_patches()
    cvar: contextvars.ContextVar[str] = contextvars.ContextVar("j_py_09_var", default="default")
    tok = cvar.set("captured")
    captured_ctx = contextvars.copy_context()
    cvar.reset(tok)
    tok_outer = cvar.set("outer")

    try:
        # 1. Standalone RewindThread outside RewindSession.
        seen_standalone: list[str] = []
        t1 = threading.Thread(target=lambda: seen_standalone.append(cvar.get()), context=captured_ctx)
        t1.start()
        t1.join()
        assert seen_standalone == ["captured"]
        assert cvar.get() == "outer"

        # 2. Inside active RewindSession (both target= and Thread.run subclass).
        seen_session: list[str] = []

        class _CtxThread(threading.Thread):
            def run(self) -> None:
                seen_session.append(f"sub:{cvar.get()}")

        def _prog() -> None:
            t_fn = threading.Thread(
                target=lambda: seen_session.append(f"fn:{cvar.get()}"),
                context=captured_ctx,
            )
            t_sub = _CtxThread(context=captured_ctx)
            t_fn.start()
            t_sub.start()
            t_fn.join()
            t_sub.join()

        res = RewindSession(run_dir=tmp_path / "sess_j_py_09", seed=3, suppress_exceptions=False).run(_prog)
        assert res.status == "pass", res.failure
        assert sorted(seen_session) == ["fn:captured", "sub:captured"]
        assert cvar.get() == "outer"

        # 3. Scheduler._child_thread_entry also honors _context on non-RewindThread objects.
        fake_thread_out: list[str] = []
        sched = RewindScheduler(
            mode="run",
            strategy="pct",
            seed=1,
            depth=2,
            max_steps=100,
            timeout_virtual_ns=1_000_000_000,
            schedule_writer=protocol.ScheduleWriter(tmp_path / "ctx_sched.bin", seed=1),
            event_writer=protocol.EventWriter(tmp_path / "ctx_ev.jsonl"),
            unmanaged_block_ms=0,
            record_manifest=False,
        )
        sched.start()
        try:
            raw_like = SimpleNamespace(
                daemon=False,
                _context=captured_ctx,
                run=lambda: fake_thread_out.append(cvar.get()),
            )
            mt = sched.start_thread(raw_like)
            sched.join_thread(mt)
            assert fake_thread_out == ["captured"]
        finally:
            sched.finish()
    finally:
        cvar.reset(tok_outer)


# ---------------------------------------------------------------------------
# J-PY-10: Deterministic & reversible surrogate escaping for CapsuleV2 binary & JSON
# ---------------------------------------------------------------------------


def test_j_py_10_capsule_v2_surrogate_escape_binary_and_json_roundtrip(tmp_path: Path) -> None:
    bad_path = "tests/\udc80\udcffweird_path.py"
    high_surr = "msg_\ud800_surr"
    env_key = "ENV_\udc81_KEY"
    env_val = "VAL_\udcfe_DATA"
    adversarial = "__rewind_surrogate_v1__:literal\\u1234\\path\udc85"

    # Reversible bijective string helper checks
    for s in ("", "plain/ascii.py", "utf8-\u00e9-\u2603", bad_path, high_surr, adversarial):
        escaped = escape_surrogate_str(s)
        escaped.encode("utf-8")  # Must never raise UnicodeEncodeError!
        assert unescape_surrogate_str(escaped) == s

    cap = CapsuleV2(
        sync_ring=[SyncRingEntry(thread_id=1, lamport_clock=1, op_kind=SyncOpKind.LOCK, resource_id=1, site_id=2)],
        entropy_header=EntropyHeader(timezone="UTC\udc80", locale="C.UTF-8"),
        clock_rng_entries=[ClockRngEntry(seq=1, thread_id=1, kind=ClockRngKind.NANO_TIME, site_id=3, value_u64=5, value_i64=5)],
        wire_frames=[WireFrame(conn_id=1, protocol=WireProtocol.TCP, direction=WireDirection.OUTBOUND, seq=0, payload_bytes=b"hi")],
        env_file_table=EnvFileTable(
            env_vars={env_key: env_val, "Z": adversarial, "A": "ok"},
            sys_props={"sys.\udc99": "v\udc82"},
            workspace_files_read=[bad_path, "normal.py"],
            worker_prefix_tests=[f"{bad_path}::test_x"],
        ),
        failure_anchor=FailureAnchor(
            target_id=bad_path,
            exception_class="OSError",
            message=f"failed reading {bad_path}: {high_surr} {adversarial}",
            stack_frames=[f"{bad_path}:12:fn"],
            frozen_before_teardown=True,
            sampled_threads=[SampledThread(thread_id=1, name="T\udc88", state="RUNNABLE", stack_frames=[f"{bad_path}:12:fn"])],
        ),
        site_table={2: f"{bad_path}:7"},
    )

    cap_path = tmp_path / "surrogate_capsule.bin"
    raw_bin = cap.encode_binary()
    cap.write_binary_file(cap_path)
    assert CapsuleV2.decode_binary(raw_bin) == cap
    assert CapsuleV2.read_binary_file(cap_path) == cap

    raw_json = cap.encode_json()
    assert raw_json == cap.encode_json()  # deterministic
    assert CapsuleV2.decode_json(raw_json) == cap
    cap.failure_signature().encode("utf-8")

    # Recorder flush on failure must succeed without UnicodeEncodeError when POSIX surrogateescape strings occur.
    rec_path = tmp_path / "rec_cap.bin"
    rec = CapsuleV2Recorder(output_path=rec_path, master_entropy_seed=7)
    rec.begin_test(bad_path)
    rec.record_env_var(env_key, env_val)
    rec.record_file_read(bad_path)
    rec.freeze_on_failure(
        target_id=bad_path,
        exception_class="RuntimeError",
        message=f"crash on {bad_path}",
        stack_frames=[f"{bad_path}:42:test_crash"],
        sample_threads=False,
    )
    assert rec.flush_frozen() == rec_path
    loaded = CapsuleV2.read_binary_file(rec_path)
    assert loaded.env_file_table.env_vars[env_key] == env_val
    assert loaded.env_file_table.workspace_files_read == [bad_path]
    assert loaded.failure_anchor.message == f"crash on {bad_path}"


# ---------------------------------------------------------------------------
# J-PY-11: Reject tenth ULEB128 byte > 0x01 when shift == 63
# ---------------------------------------------------------------------------


def test_j_py_11_decode_uleb128_rejects_tenth_byte_overflow() -> None:
    # Valid 10-byte u64 values (10th byte <= 0x01)
    max_u64 = (1 << 64) - 1
    enc_max = encode_uleb128(max_u64)
    assert len(enc_max) == 10 and enc_max[-1] == 0x01
    assert decode_uleb128(enc_max, 0) == (max_u64, 10)

    bit63 = bytes([0x80] * 9 + [0x01])
    assert decode_uleb128(bit63, 0) == (1 << 63, 10)
    non_canon_zero = bytes([0x80] * 9 + [0x00])
    assert decode_uleb128(non_canon_zero, 0) == (0, 10)

    # Overflowing 10th byte (shift == 63 and byte > 0x01) MUST raise ValueError
    for bad_10th in (0x02, 0x03, 0x7F, 0x80, 0xFF):
        bad_buf = bytes([0x80] * 9 + [bad_10th])
        with pytest.raises(ValueError, match="ULEB128 overflow"):
            decode_uleb128(bad_buf, 0)
    with pytest.raises(ValueError, match="ULEB128 overflow"):
        decode_uleb128(bytes([0x80] * 9 + [0x81, 0x01]), 0)
