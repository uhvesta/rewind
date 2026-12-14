"""Regression tests for Wave S Carbon Python findings (S-PY-01..03)."""

from __future__ import annotations

import socket
import sys
import threading
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest

from rewindpy import _orig, capsule_v2, patch, worker
from rewindpy.capsule_v2 import CapsuleV2, CapsuleV2Recorder, SyncOpKind
from rewindpy.protocol import EventWriter, ScheduleWriter
from rewindpy.runtime import RewindSession
from rewindpy.scheduler import RewindScheduler


@pytest.fixture(autouse=True)
def _clean_wave_s_state():
    was_patched = patch._PATCHED
    prev_rec = capsule_v2.get_active_capsule_recorder()
    patch.uninstall_patches()
    capsule_v2.set_active_capsule_recorder(None)
    try:
        yield
    finally:
        capsule_v2.set_active_capsule_recorder(prev_rec)
        patch.uninstall_patches()
        if was_patched:
            patch.install_patches()


def _make_sched(tmp_path: Path, *, seed: int = 1) -> RewindScheduler:
    tmp_path.mkdir(parents=True, exist_ok=True)
    return RewindScheduler(
        mode="run",
        strategy="pct",
        seed=seed,
        depth=2,
        max_steps=50_000,
        timeout_virtual_ns=5_000_000_000,
        schedule_writer=ScheduleWriter(tmp_path / "schedule.bin", seed=seed),
        event_writer=EventWriter(tmp_path / "events.jsonl"),
        detect_races=False,
        unmanaged_block_ms=0,
        record_manifest=False,
    )


# ---------------------------------------------------------------------------
# S-PY-01: _without_pytest() collects all pytest-default startswith("test")
# ---------------------------------------------------------------------------


def test_s_py_01_without_pytest_collects_non_underscore_test_names(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    (tmp_path / "spy01_helper.py").write_text(
        """
IMPORTED_RUNS = []

def testImported():
    IMPORTED_RUNS.append("imported_should_not_run")
""",
        encoding="utf-8",
    )

    (tmp_path / "spy01_mixed_camel.py").write_text(
        """
from spy01_helper import testImported

RAN = []
testConstantCallable = None

class testLowercaseClass:
    def __call__(self):
        RAN.append("lowercase_class_should_not_run")

def test_passing():
    RAN.append("test_passing")

def testDisabled():
    RAN.append("disabled_should_not_run")
testDisabled.__test__ = False

def testFailure():
    RAN.append("testFailure")
    raise AssertionError("camelCase module test failed")
""",
        encoding="utf-8",
    )

    (tmp_path / "spy01_only_camel.py").write_text(
        """
RAN = []

def testFailure():
    RAN.append("only_camel_fn")
    raise AssertionError("only camelCase function failed")
""",
        encoding="utf-8",
    )

    (tmp_path / "spy01_class_camel.py").write_text(
        """
RAN = []

class TestCamelSuite:
    def test_ok(self):
        RAN.append("method_ok")

    @classmethod
    def testClassMethod(cls):
        RAN.append(("cm", cls.__name__))

    @staticmethod
    def testStaticMethod():
        RAN.append("sm")

    def testDisabled(self):
        RAN.append("disabled_method")
    testDisabled.__test__ = False

    def testMethodFailure(self):
        RAN.append("method_failure")
        raise AssertionError("camelCase method failed")
""",
        encoding="utf-8",
    )

    (tmp_path / "spy01_fixture_camel.py").write_text(
        """
def testNeedsFixture(tmp_path):
    pass
""",
        encoding="utf-8",
    )

    (tmp_path / "spy01_async_camel.py").write_text(
        """
RAN = []

async def testAsyncFailure():
    RAN.append("async_camel")
    raise AssertionError("async camelCase failed")
""",
        encoding="utf-8",
    )

    monkeypatch.syspath_prepend(str(tmp_path))
    monkeypatch.setattr(worker.importlib.util, "find_spec", lambda _name: None)

    # 1. Mixed module with passing test_passing and failing testFailure runs both and fails.
    for mod_name in ("spy01_helper", "spy01_mixed_camel"):
        sys.modules.pop(mod_name, None)
    fn_mixed, inc_mixed = worker._build_target_callable(
        SimpleNamespace(target_kind="pytest", target="spy01_mixed_camel.py"), tmp_path
    )
    res_mixed = RewindSession(
        run_dir=tmp_path / "run_mixed",
        seed=1,
        include_paths=inc_mixed,
        project_root=tmp_path,
        track_target_reached=True,
        suppress_exceptions=True,
    ).run(fn_mixed)
    assert res_mixed.status == "fail"
    assert res_mixed.target_reached is True
    assert res_mixed.failure is not None
    assert "camelCase module test failed" in res_mixed.failure.message
    assert set(sys.modules["spy01_mixed_camel"].RAN) == {"test_passing", "testFailure"}
    assert sys.modules["spy01_helper"].IMPORTED_RUNS == []

    # 2. Module with ONLY testFailure() (no test_* functions and no unittest.TestCase) still runs it.
    sys.modules.pop("spy01_only_camel", None)
    fn_only, inc_only = worker._without_pytest("spy01_only_camel.py", tmp_path)
    res_only = RewindSession(
        run_dir=tmp_path / "run_only",
        seed=1,
        include_paths=inc_only,
        project_root=tmp_path,
        track_target_reached=True,
        suppress_exceptions=True,
    ).run(fn_only)
    assert res_only.status == "fail"
    assert res_only.target_reached is True
    assert res_only.failure is not None
    assert "only camelCase function failed" in res_only.failure.message
    assert sys.modules["spy01_only_camel"].RAN == ["only_camel_fn"]

    # 3. Class-method collector collects testMethodFailure, testClassMethod, testStaticMethod (both module & class target).
    sys.modules.pop("spy01_class_camel", None)
    fn_cls_mod, inc_cls_mod = worker._without_pytest("spy01_class_camel.py", tmp_path)
    res_cls_mod = RewindSession(
        run_dir=tmp_path / "run_cls_mod",
        seed=1,
        include_paths=inc_cls_mod,
        project_root=tmp_path,
        track_target_reached=True,
        suppress_exceptions=True,
    ).run(fn_cls_mod)
    assert res_cls_mod.status == "fail"
    assert res_cls_mod.target_reached is True
    assert res_cls_mod.failure is not None
    assert "camelCase method failed" in res_cls_mod.failure.message
    ran_cls = sys.modules["spy01_class_camel"].RAN
    assert "method_ok" in ran_cls
    assert ("cm", "TestCamelSuite") in ran_cls
    assert "sm" in ran_cls
    assert "method_failure" in ran_cls
    assert "disabled_method" not in ran_cls

    sys.modules["spy01_class_camel"].RAN.clear()
    fn_cls_sel, inc_cls_sel = worker._without_pytest(
        "spy01_class_camel.py::TestCamelSuite", tmp_path
    )
    res_cls_sel = RewindSession(
        run_dir=tmp_path / "run_cls_sel",
        seed=1,
        include_paths=inc_cls_sel,
        project_root=tmp_path,
        track_target_reached=True,
        suppress_exceptions=True,
    ).run(fn_cls_sel)
    assert res_cls_sel.status == "fail"
    assert res_cls_sel.target_reached is True
    assert "method_failure" in sys.modules["spy01_class_camel"].RAN

    # 4. Unsupported camelCase test requiring pytest fixtures fails loudly as harness_error.
    sys.modules.pop("spy01_fixture_camel", None)
    fn_fix, inc_fix = worker._without_pytest("spy01_fixture_camel.py", tmp_path)
    res_fix = RewindSession(
        run_dir=tmp_path / "run_fix",
        seed=1,
        include_paths=inc_fix,
        project_root=tmp_path,
        track_target_reached=True,
        suppress_exceptions=True,
    ).run(fn_fix)
    assert res_fix.status == "harness_error"
    assert res_fix.target_reached is False

    # 5. Async camelCase function is also collected and fails cleanly.
    sys.modules.pop("spy01_async_camel", None)
    fn_async, inc_async = worker._without_pytest("spy01_async_camel.py", tmp_path)
    res_async = RewindSession(
        run_dir=tmp_path / "run_async_camel",
        seed=1,
        include_paths=inc_async,
        project_root=tmp_path,
        track_target_reached=True,
        suppress_exceptions=True,
    ).run(fn_async)
    assert res_async.status == "fail"
    assert res_async.target_reached is True
    assert res_async.failure is not None
    assert "async camelCase failed" in res_async.failure.message
    assert sys.modules["spy01_async_camel"].RAN == ["async_camel"]


# ---------------------------------------------------------------------------
# S-PY-02: Cooperative accept/recv/recv_into check _should_bypass_sync() and managed thread
# ---------------------------------------------------------------------------


def test_s_py_02_coop_socket_accept_recv_recv_into_bypass_when_locked_or_unmanaged(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    class SpySocket:
        type = socket.SOCK_STREAM

        def __init__(self, timeout: float | None = None) -> None:
            self._timeout = timeout
            self.settimeout_calls: list[float | None] = []
            self.timeouts_at_io: list[float | None] = []

        def gettimeout(self) -> float | None:
            return self._timeout

        def settimeout(self, val: float | None) -> None:
            self.settimeout_calls.append(val)
            self._timeout = val

    sched = _make_sched(tmp_path / "sched")
    sched.start()
    try:
        sched.live_thread_count = 2
        sched.inject_tcp_partial_read = True

        with monkeypatch.context() as mp:
            mp.setattr(patch, "get_active_scheduler", lambda: sched)
            mp.setattr(patch, "_caller_loc", lambda _s: "spy.py:1")
            mp.setattr(
                sched,
                "selector_yield",
                lambda **_kw: (_ for _ in ()).throw(
                    AssertionError("selector_yield must not be called when bypassing sync")
                ),
            )
            mp.setattr(
                sched,
                "next_tcp_partial_read_cap",
                lambda *_a, **_kw: (_ for _ in ()).throw(
                    AssertionError("next_tcp_partial_read_cap must not be called when bypassing sync")
                ),
            )
            mp.setattr(
                _orig,
                "orig_socket_accept",
                lambda s: (s.timeouts_at_io.append(s.gettimeout()), ("conn", ("127.0.0.1", 1)))[1],
            )
            mp.setattr(
                _orig,
                "orig_socket_recv",
                lambda s, bufsize, flags=0: (
                    s.timeouts_at_io.append(s.gettimeout()),
                    b"hello"[:bufsize],
                )[1],
            )

            def _fake_recv_into(s: Any, buf: Any, nbytes: int = 0, flags: int = 0) -> int:
                s.timeouts_at_io.append(s.gettimeout())
                mv = memoryview(buf).cast("B")
                payload = b"world"
                n = len(payload) if nbytes <= 0 else min(len(payload), nbytes)
                mv[:n] = payload[:n]
                return n

            mp.setattr(_orig, "orig_socket_recv_into", _fake_recv_into)

            # 1) While _sched_lock is held on the current thread (_should_bypass_sync() == True),
            #    accept / recv / recv_into must bypass cooperative polling and partial-read lock acquisition.
            for init_timeout in (None, 0.5):
                spy_a = SpySocket(init_timeout)
                spy_r = SpySocket(init_timeout)
                spy_ri = SpySocket(init_timeout)
                buf = bytearray(8)
                with sched._sched_lock:
                    assert sched._should_bypass_sync() is True
                    assert patch._patched_socket_accept(spy_a) == ("conn", ("127.0.0.1", 1))
                    assert patch._patched_socket_recv(spy_r, 8) == b"hello"
                    assert patch._patched_socket_recv_into(spy_ri, buf, 8) == 5
                assert bytes(buf[:5]) == b"world"
                assert spy_a.settimeout_calls == []
                assert spy_r.settimeout_calls == []
                assert spy_ri.settimeout_calls == []
                assert spy_a.timeouts_at_io == [init_timeout]
                assert spy_r.timeouts_at_io == [init_timeout]
                assert spy_ri.timeouts_at_io == [init_timeout]

            # 2) On an unmanaged OS thread (get_managed_thread() is None),
            #    accept / recv / recv_into must bypass cooperative polling instead of calling selector_yield.
            unmanaged_errors: list[BaseException] = []

            def _unmanaged_worker() -> None:
                try:
                    assert sched.get_managed_thread() is None
                    assert sched._should_bypass_sync() is False
                    spy_ua = SpySocket(None)
                    spy_ur = SpySocket(0.5)
                    spy_uri = SpySocket(None)
                    ubuf = bytearray(8)
                    assert patch._patched_socket_accept(spy_ua) == ("conn", ("127.0.0.1", 1))
                    assert patch._patched_socket_recv(spy_ur, 8) == b"hello"
                    assert patch._patched_socket_recv_into(spy_uri, ubuf, 8) == 5
                    assert bytes(ubuf[:5]) == b"world"
                    assert spy_ua.settimeout_calls == []
                    assert spy_ur.settimeout_calls == []
                    assert spy_uri.settimeout_calls == []
                except BaseException as exc:
                    unmanaged_errors.append(exc)

            ut = _orig.orig_Thread(target=_unmanaged_worker)
            ut.start()
            ut.join(timeout=3.0)
            assert not ut.is_alive()
            assert unmanaged_errors == []

        # 3) Mid-poll transition: if _should_bypass_sync() becomes True after a poll timeout,
        #    accept / recv fall back to the direct OS call rather than calling selector_yield.
        with monkeypatch.context() as mp:
            mp.setattr(patch, "get_active_scheduler", lambda: sched)
            mp.setattr(patch, "_caller_loc", lambda _s: "spy.py:2")
            mp.setattr(
                sched,
                "selector_yield",
                lambda **_kw: (_ for _ in ()).throw(
                    AssertionError("selector_yield must not run once _should_bypass_sync is True")
                ),
            )

            spy_mid_a = SpySocket(None)
            accept_attempts = 0

            def _mid_accept(self_sock: Any) -> str:
                nonlocal accept_attempts
                accept_attempts += 1
                if accept_attempts == 1:
                    mp.setattr(sched, "_should_bypass_sync", lambda: True)
                    raise TimeoutError("poll timeout")
                return "accepted_after_bypass"

            mp.setattr(_orig, "orig_socket_accept", _mid_accept)
            assert patch._patched_socket_accept(spy_mid_a) == "accepted_after_bypass"
            assert accept_attempts == 2
            assert spy_mid_a.gettimeout() is None

        with monkeypatch.context() as mp:
            mp.setattr(patch, "get_active_scheduler", lambda: sched)
            mp.setattr(patch, "_caller_loc", lambda _s: "spy.py:3")
            mp.setattr(
                sched,
                "selector_yield",
                lambda **_kw: (_ for _ in ()).throw(
                    AssertionError("selector_yield must not run once _should_bypass_sync is True")
                ),
            )

            spy_mid_r = SpySocket(None)
            recv_attempts = 0

            def _mid_recv() -> bytes:
                nonlocal recv_attempts
                recv_attempts += 1
                if recv_attempts == 1:
                    mp.setattr(sched, "_should_bypass_sync", lambda: True)
                    raise TimeoutError("poll timeout")
                return b"mid_ok"

            assert patch._cooperative_socket_recv(spy_mid_r, _mid_recv) == b"mid_ok"
            assert recv_attempts == 2
            assert spy_mid_r.gettimeout() is None

        # 4) End-to-end real socketpair recv/recv_into while _sched_lock is held (no deadlock).
        s1, s2 = socket.socketpair()
        try:
            s2.sendall(b"abcdef")
            got_box: list[tuple[bytes, int, bytes]] = []
            err_box: list[BaseException] = []

            def _locked_socket_io() -> None:
                try:
                    with monkeypatch.context() as mp:
                        mp.setattr(patch, "get_active_scheduler", lambda: sched)
                        with sched._sched_lock:
                            first = patch._patched_socket_recv(s1, 3)
                            buf = bytearray(3)
                            count = patch._patched_socket_recv_into(s1, buf, 3)
                            got_box.append((first, count, bytes(buf[:count])))
                except BaseException as exc:
                    err_box.append(exc)

            # Register current thread for this check or run directly on T0.
            _locked_socket_io()
            assert err_box == []
            assert got_box == [(b"abc", 3, b"def")]
        finally:
            s1.close()
            s2.close()
    finally:
        sched.finish()


# ---------------------------------------------------------------------------
# S-PY-03: os.rename audit hook cannot make older failure A overwrite newer B
# ---------------------------------------------------------------------------


def test_s_py_03_os_rename_audit_hook_nested_flush_frozen_newest_epoch_wins(
    tmp_path: Path,
) -> None:
    out_path = tmp_path / "cap" / "shared.rwcap"
    rec = CapsuleV2Recorder(output_path=out_path, master_entropy_seed=2026)

    audit_active = False
    stage = 0
    rename_events: list[tuple[str, str]] = []
    nested_results: list[Path | None] = []
    cap_b_box: list[CapsuleV2] = []
    cap_c_box: list[CapsuleV2] = []
    publishing_flags_in_hook: list[bool] = []
    reset_after_b_results: list[bool] = []

    def _audit_hook(event: str, args: tuple[Any, ...]) -> None:
        nonlocal stage
        if not audit_active:
            return
        if event == "os.rename" and len(args) >= 2 and Path(args[1]) == out_path:
            rename_events.append((str(args[0]), str(args[1])))
            publishing_flags_in_hook.append(rec._publishing_active)
            if stage == 0:
                stage = 1
                # Trigger failure B inside outer failure A's os.rename audit hook.
                # Verify that nested flush_frozen() defers its os.replace rather than
                # running ahead of A and getting clobbered when A's os.replace finishes.
                rec.begin_test("test_B", output_path=out_path)
                rec.record_sync(SyncOpKind.LOCK, resource_id=20)
                cap_b = rec.freeze_on_failure(
                    target_id="test_B",
                    exception_class="RuntimeError",
                    message="failure-B",
                    sample_threads=False,
                )
                cap_b_box.append(cap_b)
                nested_results.append(rec.flush_frozen())
                # Even if a subsequent passing test runs reset_on_pass inside the hook,
                # B's pending failed destination remains protected.
                rec.begin_test("test_pass_after_B", output_path=out_path)
                reset_after_b_results.append(
                    rec.reset_on_pass(
                        target_id="test_pass_after_B", stale_capsule_path=out_path
                    )
                )
            elif stage == 1:
                stage = 2
                # Chain a second nested failure C while draining B's os.replace!
                rec.begin_test("test_C", output_path=out_path)
                rec.record_sync(SyncOpKind.LOCK, resource_id=30)
                cap_c = rec.freeze_on_failure(
                    target_id="test_C",
                    exception_class="ValueError",
                    message="failure-C",
                    sample_threads=False,
                )
                cap_c_box.append(cap_c)
                nested_results.append(rec.flush_frozen())

    sys.addaudithook(_audit_hook)

    rec.begin_test("test_A", output_path=out_path)
    rec.record_sync(SyncOpKind.LOCK, resource_id=10)
    rec.freeze_on_failure(
        target_id="test_A",
        exception_class="AssertionError",
        message="failure-A",
        sample_threads=False,
    )

    audit_active = True
    try:
        outer_res = rec.flush_frozen()
    finally:
        audit_active = False

    assert outer_res is None
    assert nested_results == [out_path, out_path]
    assert reset_after_b_results == [False]
    assert len(rename_events) == 3
    assert publishing_flags_in_hook == [True, True, True]
    assert len(cap_b_box) == 1 and len(cap_c_box) == 1
    assert CapsuleV2.read_binary_file(out_path) == cap_c_box[0]
    assert CapsuleV2.read_binary_file(out_path).failure_anchor.message == "failure-C"
    assert rec._publishing_active is False
    assert rec._pending_publications == []
    assert rec._pending_failed_paths == set()
    assert [p for p in out_path.parent.iterdir() if ".tmp." in p.name] == []


def test_s_py_03_os_rename_and_os_remove_audit_hooks_reset_and_republish(
    tmp_path: Path,
) -> None:
    # 1. os.rename audit hook calling reset_on_pass() cleans up stale outer A destination.
    stale_dest = tmp_path / "cap" / "reset_during_rename.rwcap"
    rec = CapsuleV2Recorder(output_path=stale_dest, master_entropy_seed=77)
    rec.begin_test("test_A_reset", output_path=stale_dest)
    rec.freeze_on_failure(
        target_id="test_A_reset",
        exception_class="AssertionError",
        message="stale-A",
        sample_threads=False,
    )

    hook_mode = "none"
    new_cap_box: list[CapsuleV2] = []

    def _audit_hook(event: str, args: tuple[Any, ...]) -> None:
        nonlocal hook_mode
        if hook_mode == "rename_reset" and event == "os.rename" and len(args) >= 2:
            if Path(args[1]) == stale_dest:
                hook_mode = "done"
                rec.reset_on_pass(target_id="test_A_reset", stale_capsule_path=stale_dest)
        elif hook_mode == "remove_flush" and event == "os.remove" and len(args) >= 1:
            if Path(args[0]) == stale_dest:
                hook_mode = "done"
                rec.begin_test("test_B_after_unlink", output_path=stale_dest)
                cap = rec.freeze_on_failure(
                    target_id="test_B_after_unlink",
                    exception_class="RuntimeError",
                    message="failure-after-unlink",
                    sample_threads=False,
                )
                new_cap_box.append(cap)
                assert rec.flush_frozen() == stale_dest

    sys.addaudithook(_audit_hook)

    hook_mode = "rename_reset"
    try:
        assert rec.flush_frozen() is None
    finally:
        hook_mode = "none"

    assert not stale_dest.exists()
    assert rec._publishing_active is False
    assert [p for p in stale_dest.parent.iterdir() if ".tmp." in p.name] == []

    # 2. os.remove audit hook inside reset_on_pass() flushing a newer failure publishes cleanly.
    stale_dest.parent.mkdir(parents=True, exist_ok=True)
    stale_dest.write_bytes(b"old-stale-bytes")
    hook_mode = "remove_flush"
    try:
        deleted = rec.reset_on_pass(target_id="test_prev", stale_capsule_path=stale_dest)
    finally:
        hook_mode = "none"

    assert deleted is True
    assert len(new_cap_box) == 1
    assert CapsuleV2.read_binary_file(stale_dest) == new_cap_box[0]
    assert rec._publishing_active is False
    assert rec._pending_publications == []
    assert [p for p in stale_dest.parent.iterdir() if ".tmp." in p.name] == []

    # 3. Multiple flushes queued inside a single os.rename audit hook coalesce per destination.
    coalesce_dest = tmp_path / "cap" / "coalesce.rwcap"
    rec2 = CapsuleV2Recorder(output_path=coalesce_dest, master_entropy_seed=88)
    coalesce_renames: list[tuple[str, str]] = []
    coalesce_cap_c: list[CapsuleV2] = []
    coalesce_active = False
    coalesce_triggered = False

    def _coalesce_hook(event: str, args: tuple[Any, ...]) -> None:
        nonlocal coalesce_triggered
        if not coalesce_active or event != "os.rename" or len(args) < 2:
            return
        if Path(args[1]) != coalesce_dest:
            return
        coalesce_renames.append((str(args[0]), str(args[1])))
        if not coalesce_triggered:
            coalesce_triggered = True
            rec2.begin_test("test_B", output_path=coalesce_dest)
            rec2.freeze_on_failure(
                target_id="test_B",
                exception_class="RuntimeError",
                message="coalesce-B",
                sample_threads=False,
            )
            assert rec2.flush_frozen() == coalesce_dest

            rec2.begin_test("test_C", output_path=coalesce_dest)
            cap_c = rec2.freeze_on_failure(
                target_id="test_C",
                exception_class="ValueError",
                message="coalesce-C",
                sample_threads=False,
            )
            coalesce_cap_c.append(cap_c)
            assert rec2.flush_frozen() == coalesce_dest

    sys.addaudithook(_coalesce_hook)
    rec2.begin_test("test_A", output_path=coalesce_dest)
    rec2.freeze_on_failure(
        target_id="test_A",
        exception_class="AssertionError",
        message="coalesce-A",
        sample_threads=False,
    )
    coalesce_active = True
    try:
        assert rec2.flush_frozen() is None
    finally:
        coalesce_active = False

    assert len(coalesce_renames) == 2
    assert len(coalesce_cap_c) == 1
    assert CapsuleV2.read_binary_file(coalesce_dest) == coalesce_cap_c[0]
    assert rec2._publishing_active is False
    assert rec2._pending_publications == []
    assert rec2._pending_failed_paths == set()
    assert [p for p in coalesce_dest.parent.iterdir() if ".tmp." in p.name] == []
