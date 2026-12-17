"""Regression tests for Wave AF Carbon review findings AF-PY-01 through AF-PY-07."""

from __future__ import annotations

import _thread
import asyncio
import builtins
import concurrent.futures
import datetime
import errno
import glob
import importlib
import io
import json
import multiprocessing
import multiprocessing.connection as mp_connection
import multiprocessing.util as mp_util
import os
import queue
import random
import secrets
import select
import socket
import sqlite3
import subprocess
import sys
import textwrap
import threading
import time
import types
import uuid
import weakref
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest

from rewindpy import _orig, detectors_sota, patch, pytest_plugin, runtime, scheduler, worker
from rewindpy.capsule_v2 import WireDirection, WireFrame, WireProtocol
from rewindpy.detectors_sota import (
    NetReplayDivergenceError,
    SotaRuntimeConfig,
    WireFrameNetController,
    get_active_async_detectors,
    get_active_wire_controller,
    sota_context,
)


SRC_ROOT = str(Path(worker.__file__).resolve().parents[1])


@pytest.fixture(autouse=True)
def _restore_patch_and_hook_state() -> Any:
    was_patched = patch.is_patched()
    prev_hooks = sys.get_asyncgen_hooks()
    prev_coro_depth = sys.get_coroutine_origin_tracking_depth()
    yield
    get_active_wire_controller().clear()
    det = get_active_async_detectors()
    det.clear()
    sys.set_asyncgen_hooks(firstiter=prev_hooks.firstiter, finalizer=prev_hooks.finalizer)
    sys.set_coroutine_origin_tracking_depth(prev_coro_depth)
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


def _child_proc_sleep_and_set(delay_s: float) -> str:
    _orig.orig_sleep(delay_s)
    return "proc-ok"


# ---------------------------------------------------------------------------
# AF-PY-01: Reject unrecorded outbound connections & unexpected outbound bytes
# ---------------------------------------------------------------------------


def test_af_py_01_net_replay_rejects_unrecorded_outbound_and_unexpected_bytes(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    def _forbid(*_a: Any, **_kw: Any) -> Any:
        raise AssertionError("live OS network I/O forbidden during net_replay")

    monkeypatch.setattr(_orig, "orig_socket_connect", _forbid)
    monkeypatch.setattr(patch, "_ORIG_SOCKET_SEND", _forbid)
    monkeypatch.setattr(patch, "_ORIG_SOCKET_SENDALL", _forbid)
    monkeypatch.setattr(_orig, "orig_socket_recv", _forbid)

    patch.install_patches()

    # 1. Empty recording rejects outbound send even if compat opt-in is enabled.
    for allow_compat in (False, True):
        ctrl = WireFrameNetController()
        ctrl.load_replay_frames([], allow_unrecorded_outbound=allow_compat)
        sock = SimpleNamespace()
        ctrl.replay_connect(sock, ("198.51.100.1", 80), protocol=WireProtocol.TCP)
        with pytest.raises(NetReplayDivergenceError, match="unrecorded outbound connection"):
            ctrl.replay_send(sock, b"GET /", protocol=WireProtocol.TCP)

    # 2. Inbound-only recording rejects outbound send by default (both unit and RewindSession).
    inbound_only = [
        WireFrame(
            conn_id=1,
            protocol=WireProtocol.TCP,
            direction=WireDirection.INBOUND,
            seq=0,
            payload_bytes=b"HI",
        )
    ]
    with sota_context(net_replay=True, net_replay_frames=inbound_only):
        sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        try:
            sock.connect(("198.51.100.1", 80))
            with pytest.raises(NetReplayDivergenceError, match="without recorded outbound frames"):
                sock.send(b"PING")
        finally:
            sock.close()

    res_strict = _session(
        tmp_path / "af1_strict",
        net_replay=True,
        net_replay_frames=inbound_only,
        suppress_exceptions=True,
    ).run(
        lambda: (
            (s := socket.socket(socket.AF_INET, socket.SOCK_STREAM)),
            s.connect(("198.51.100.1", 80)),
            s.sendall(b"PING"),
        )
    )
    assert res_strict.status == "divergence"
    assert res_strict.failure is not None and res_strict.failure.kind == "divergence"

    # 3. Explicit compat opt-in allows recorded inbound-only conn_id=1, but STILL rejects
    #    a second unrecorded connection (conn_id=2).
    with sota_context(
        net_replay=True,
        net_replay_frames=inbound_only,
        net_replay_allow_unrecorded_outbound=True,
    ):
        sock1 = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        sock2 = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        try:
            sock1.connect(("198.51.100.1", 80))
            assert sock1.send(b"PING") == 4
            assert sock1.recv(2) == b"HI"

            sock2.connect(("198.51.100.2", 80))
            with pytest.raises(NetReplayDivergenceError, match="unrecorded outbound connection"):
                sock2.send(b"LEAK")
        finally:
            sock1.close()
            sock2.close()

    # 4. Recording WITH outbound frames on conn_id=1 never honors compat opt-in for extra bytes,
    #    for an inbound-only peer conn_id=2, or for an unrecorded conn_id=3.
    mixed_frames = [
        WireFrame(conn_id=1, protocol=WireProtocol.TCP, direction=WireDirection.OUTBOUND, seq=0, payload_bytes=b"REQ1"),
        WireFrame(conn_id=1, protocol=WireProtocol.TCP, direction=WireDirection.INBOUND, seq=1, payload_bytes=b"RESP1"),
        WireFrame(conn_id=2, protocol=WireProtocol.TCP, direction=WireDirection.INBOUND, seq=0, payload_bytes=b"BANNER"),
    ]
    with sota_context(
        net_replay=True,
        net_replay_frames=mixed_frames,
        net_replay_allow_unrecorded_outbound=True,
    ):
        c1 = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        c2 = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        c3 = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        try:
            c1.connect(("198.51.100.10", 80))
            c2.connect(("198.51.100.11", 80))
            c3.connect(("198.51.100.12", 80))
            assert c1.send(b"REQ1") == 4
            assert c1.recv(16) == b"RESP1"
            with pytest.raises(NetReplayDivergenceError, match="end of recorded outbound frames"):
                c1.send(b"EXTRA")
            with pytest.raises(NetReplayDivergenceError, match="without recorded outbound frames"):
                c2.send(b"SURPRISE")
            with pytest.raises(NetReplayDivergenceError, match="unrecorded outbound connection"):
                c3.send(b"UNREC")
        finally:
            c1.close()
            c2.close()
            c3.close()


# ---------------------------------------------------------------------------
# AF-PY-02: Validate pending outbound replay on ordinary target exceptions
# ---------------------------------------------------------------------------


def test_af_py_02_session_exit_validates_pending_outbound_on_ordinary_exception(
    tmp_path: Path,
) -> None:
    patch.install_patches()
    outbound_frames = [
        WireFrame(
            conn_id=1,
            protocol=WireProtocol.TCP,
            direction=WireDirection.OUTBOUND,
            seq=0,
            payload_bytes=b"REQUIRED_PING",
        ),
    ]

    # 1. Ordinary AssertionError without closing socket -> wire divergence takes precedence,
    #    preserving original AssertionError in __context__.
    sess_unclosed = _session(
        tmp_path / "af2_unclosed",
        net_replay=True,
        net_replay_frames=outbound_frames,
        suppress_exceptions=False,
    )
    with pytest.raises(NetReplayDivergenceError, match="UIRED_PING") as exc_unclosed:
        with sess_unclosed:
            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            sock.connect(("198.51.100.20", 80))
            sock.send(b"REQ")
            raise AssertionError("target assertion failed")
    assert isinstance(exc_unclosed.value.__context__, AssertionError)
    assert "target assertion failed" in str(exc_unclosed.value.__context__)
    assert sess_unclosed.result is not None
    assert sess_unclosed.result.status == "divergence"
    assert sess_unclosed.result.failure is not None
    assert sess_unclosed.result.failure.kind == "divergence"

    # 2. Ordinary AssertionError with socket.close() inside try/finally (deferred mismatch) ->
    #    wire divergence takes precedence in both suppress_exceptions=False and True.
    sess_deferred = _session(
        tmp_path / "af2_deferred",
        net_replay=True,
        net_replay_frames=outbound_frames,
        suppress_exceptions=False,
    )
    with pytest.raises(NetReplayDivergenceError, match="UIRED_PING") as exc_def:
        with sess_deferred:
            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            sock.connect(("198.51.100.20", 80))
            try:
                sock.send(b"REQ")
                raise AssertionError("inner assertion boom")
            finally:
                sock.close()
    assert isinstance(exc_def.value.__context__, AssertionError)
    assert "inner assertion boom" in str(exc_def.value.__context__)
    assert sess_deferred.result is not None and sess_deferred.result.status == "divergence"

    def _suppressed_prog() -> None:
        sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        sock.connect(("198.51.100.20", 80))
        try:
            sock.send(b"REQ")
            raise AssertionError("suppressed assertion")
        finally:
            sock.close()

    res_sup = _session(
        tmp_path / "af2_suppressed",
        net_replay=True,
        net_replay_frames=outbound_frames,
        suppress_exceptions=True,
    ).run(_suppressed_prog)
    assert res_sup.status == "divergence"
    assert res_sup.failure is not None and res_sup.failure.kind == "divergence"

    # 3. When all required outbound bytes WERE sent, ordinary AssertionError propagates untouched.
    sess_ok_wire = _session(
        tmp_path / "af2_ok_wire",
        net_replay=True,
        net_replay_frames=outbound_frames,
        suppress_exceptions=False,
    )
    with pytest.raises(AssertionError, match="legit target bug"):
        with sess_ok_wire:
            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            sock.connect(("198.51.100.20", 80))
            sock.sendall(b"REQUIRED_PING")
            sock.close()
            raise AssertionError("legit target bug")
    assert sess_ok_wire.result is not None
    assert sess_ok_wire.result.status == "fail"
    assert sess_ok_wire.result.failure is not None
    assert sess_ok_wire.result.failure.kind == "assertion"

    # 4. Non-ordinary BaseException (e.g. pytest.skip.Exception) is NOT masked by wire validation.
    sess_skip = _session(
        tmp_path / "af2_skip",
        net_replay=True,
        net_replay_frames=outbound_frames,
        suppress_exceptions=False,
    )
    with pytest.raises(pytest.skip.Exception, match="skip requested"):
        with sess_skip:
            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            sock.connect(("198.51.100.20", 80))
            pytest.skip("skip requested")


# ---------------------------------------------------------------------------
# AF-PY-03: Virtual-time advancement for blocked threads with finite deadlines
# ---------------------------------------------------------------------------


def test_af_py_03_virtual_time_advancement_for_blocked_threads_with_finite_deadlines(
    tmp_path: Path,
) -> None:
    # 1. _wait_process_future_cooperatively & _ProcessWaitEvent.wait with Event.wait(0.005)
    #    (blocked with finite deadline, NOT time.sleep).
    def _proc_future_with_timed_event() -> None:
        sched = scheduler.get_active_scheduler()
        assert sched is not None

        unbounded_ev = threading.Event()
        timed_ev = threading.Event()
        proc_fut1 = concurrent.futures.Future()
        proc_fut1._condition = _orig.orig_Condition(_orig.orig_raw_RLock())
        proc_fut1._rewind_process_future = True  # type: ignore[attr-defined]

        proc_fut2 = concurrent.futures.Future()
        proc_fut2._condition = _orig.orig_Condition(_orig.orig_raw_RLock())
        proc_fut2._rewind_process_future = True  # type: ignore[attr-defined]

        def _unbounded_worker() -> None:
            unbounded_ev.wait()

        th_unb = threading.Thread(target=_unbounded_worker)
        th_unb.start()
        time.sleep(0.001)
        assert sched.has_timed_threads() is False
        unbounded_ev.set()
        th_unb.join()

        def _timed_producer_1() -> None:
            assert timed_ev.wait(0.005) is False
            proc_fut1.set_result("proc-single-ok")

        t1 = threading.Thread(target=_timed_producer_1)
        t1.start()
        vt0 = sched.virtual_time_ns
        wt0 = _orig.orig_monotonic()
        assert proc_fut1.result(timeout=2.0) == "proc-single-ok"
        assert (_orig.orig_monotonic() - wt0) < 0.5
        assert sched.virtual_time_ns - vt0 >= 5_000_000
        t1.join()

        def _timed_producer_2() -> None:
            assert timed_ev.wait(0.005) is False
            proc_fut2.set_result("proc-wait-ok")

        t2 = threading.Thread(target=_timed_producer_2)
        t2.start()
        vt1 = sched.virtual_time_ns
        wt1 = _orig.orig_monotonic()
        done, not_done = concurrent.futures.wait([proc_fut2], timeout=2.0)
        assert (_orig.orig_monotonic() - wt1) < 0.5
        assert sched.virtual_time_ns - vt1 >= 5_000_000
        assert [f.result() for f in done] == ["proc-wait-ok"]
        assert not not_done
        t2.join()

    res_proc = _session(tmp_path / "af3_proc", seed=1).run(_proc_future_with_timed_event)
    assert res_proc.status == "pass", res_proc.failure

    # 2. External native-future wait loop (_wait_external_cf_future) advances virtual time
    #    for a managed peer blocked on Event.wait(0.005) before completing the native future.
    patch.uninstall_patches()
    ext3_dir = tmp_path / "ext_pkg_af3"
    _write_file(
        ext3_dir,
        "af3_ext_worker.py",
        """
        def wait_and_set(ev, fut, val):
            ev.wait(2.0)
            fut.set_result(val)
        """,
    )
    sys.path.insert(0, str(ext3_dir))
    import af3_ext_worker  # type: ignore[import-not-found]

    ext_pool = concurrent.futures.ThreadPoolExecutor(max_workers=1)
    try:
        # Warm baseline worker thread into _baseline_os_idents.
        assert ext_pool.submit(int, "1").result() == 1
        nat_fut = concurrent.futures.Future()
        ready_for_pool = _orig.orig_Event()

        def _external_wait_with_timed_blocked_peer() -> None:
            sched = scheduler.get_active_scheduler()
            assert sched is not None
            blocker = threading.Event()

            def _peer() -> None:
                assert blocker.wait(0.005) is False
                ready_for_pool.set()

            th = threading.Thread(target=_peer)
            th.start()
            # Keep pool busy in an unmonitored module outside include_paths so
            # _wait_external_cf_future owns waiting on nat_fut under strict monitoring.
            pool_fut = ext_pool.submit(
                af3_ext_worker.wait_and_set,
                ready_for_pool,
                nat_fut,
                "ext-native-ok",
            )
            vt0 = sched.virtual_time_ns
            wt0 = _orig.orig_monotonic()
            assert nat_fut.result(timeout=2.0) == "ext-native-ok"
            assert (_orig.orig_monotonic() - wt0) < 0.5
            assert sched.virtual_time_ns - vt0 >= 5_000_000
            pool_fut.result(timeout=2.0)
            th.join()

        res_ext = _session(tmp_path / "af3_ext", seed=1).run(
            _external_wait_with_timed_blocked_peer
        )
        assert res_ext.status == "pass", res_ext.failure
    finally:
        ext_pool.shutdown(wait=True)
        sys.modules.pop("af3_ext_worker", None)
        if str(ext3_dir) in sys.path:
            sys.path.remove(str(ext3_dir))

    # 3. End-to-end ProcessPoolExecutor mixed with timed Event.wait(0.005) peer thread.
    if hasattr(os, "fork"):
        def _e2e_proc_pool_mixed() -> None:
            ev = threading.Event()
            mgd_f = concurrent.futures.Future()

            def _peer() -> None:
                ev.wait(0.005)
                mgd_f.set_result("mgd-timed-ok")

            with concurrent.futures.ProcessPoolExecutor(
                1, mp_context=multiprocessing.get_context("fork")
            ) as pool:
                pf = pool.submit(_child_proc_sleep_and_set, 0.01)
                th = threading.Thread(target=_peer)
                th.start()
                done, not_done = concurrent.futures.wait(
                    [pf, mgd_f],
                    timeout=5.0,
                    return_when=concurrent.futures.ALL_COMPLETED,
                )
                assert {f.result() for f in done} == {"proc-ok", "mgd-timed-ok"}
                assert not not_done
                th.join()

        res_e2e = _session(tmp_path / "af3_e2e", seed=1).run(_e2e_proc_pool_mixed)
        assert res_e2e.status == "pass", res_e2e.failure


# ---------------------------------------------------------------------------
# AF-PY-04: Pre-session/baseline OS executor threads with live_thread_count > 1
# ---------------------------------------------------------------------------


def test_af_py_04_baseline_executor_threads_complete_native_futures_with_live_peers(
    tmp_path: Path,
) -> None:
    patch.uninstall_patches()
    # External non-monitored helper module (simulating third-party/C executor code outside project_root).
    ext_dir = tmp_path / "ext_pkg"
    _write_file(
        ext_dir,
        "af4_ext_worker.py",
        """
        import time

        def sleep_and_return(orig_sleep, delay_s, value):
            orig_sleep(delay_s)
            return value

        def sleep_and_set_future(orig_sleep, delay_s, fut, value):
            orig_sleep(delay_s)
            fut.set_result(value)
        """,
    )
    sys.path.insert(0, str(ext_dir))
    import af4_ext_worker  # type: ignore[import-not-found]

    pre_pool = concurrent.futures.ThreadPoolExecutor(max_workers=1)
    try:
        # Spawn worker BEFORE RewindSession starts so worker ident is in _baseline_os_idents.
        assert pre_pool.submit(int, "7").result() == 7

        # 1. timeout=None while managed peer blocks indefinitely (live_thread_count == 2):
        #    must NOT declare deadlock before baseline executor completes future.
        def _prog_no_timeout_blocked_peer() -> None:
            gate = threading.Event()

            def _peer() -> None:
                assert gate.wait()

            th = threading.Thread(target=_peer)
            th.start()
            fut = pre_pool.submit(
                af4_ext_worker.sleep_and_return,
                _orig.orig_sleep,
                0.02,
                "pool-no-timeout",
            )
            try:
                assert fut.result() == "pool-no-timeout"
            finally:
                gate.set()
            th.join()

        res_no_to = _session(tmp_path / "af4_no_to", seed=1).run(
            _prog_no_timeout_blocked_peer
        )
        assert res_no_to.status == "pass", res_no_to.failure

        # 1b. Future submitted BEFORE RewindSession while managed peer blocks indefinitely.
        patch.uninstall_patches()
        pre_sub_fut = pre_pool.submit(
            af4_ext_worker.sleep_and_return,
            _orig.orig_sleep,
            0.02,
            "pre-sub-ok",
        )

        def _prog_pre_submitted_blocked_peer() -> None:
            gate = threading.Event()

            def _peer() -> None:
                assert gate.wait()

            th = threading.Thread(target=_peer)
            th.start()
            try:
                assert pre_sub_fut.result() == "pre-sub-ok"
            finally:
                gate.set()
            th.join()

        res_pre_sub = _session(tmp_path / "af4_pre_sub", seed=1).run(
            _prog_pre_submitted_blocked_peer
        )
        assert res_pre_sub.status == "pass", res_pre_sub.failure

        # 2. Finite timeout while managed peer sleeps / blocks:
        #    must NOT jump straight to virtual timeout before baseline executor finishes.
        def _prog_finite_timeout_sleeping_peer() -> None:
            peer_done = threading.Event()

            def _sleeper() -> None:
                time.sleep(0.5)
                peer_done.set()

            th = threading.Thread(target=_sleeper)
            th.start()
            fut = pre_pool.submit(
                af4_ext_worker.sleep_and_return,
                _orig.orig_sleep,
                0.02,
                "pool-finite",
            )
            assert fut.result(timeout=0.5) == "pool-finite"
            assert peer_done.wait(timeout=2.0)
            th.join()

        res_fin = _session(tmp_path / "af4_fin", seed=1).run(
            _prog_finite_timeout_sleeping_peer
        )
        assert res_fin.status == "pass", res_fin.failure

        # 3. Managed peer submits to baseline executor AFTER caller blocked on bare Future():
        #    _poll_native_cf_waiters_locked must fall back to external wait instead of deadlock/timeout.
        patch.uninstall_patches()
        late_fut = concurrent.futures.Future()

        def _prog_late_submit() -> None:
            gate = threading.Event()

            def _peer() -> None:
                pre_pool.submit(
                    af4_ext_worker.sleep_and_set_future,
                    _orig.orig_sleep,
                    0.02,
                    late_fut,
                    "late-ok",
                )
                assert gate.wait()

            th = threading.Thread(target=_peer)
            th.start()
            try:
                assert late_fut.result(timeout=0.5) == "late-ok"
            finally:
                gate.set()
            th.join()

        res_late = _session(tmp_path / "af4_late", seed=1).run(_prog_late_submit)
        assert res_late.status == "pass", res_late.failure

        # 4. Idle baseline ThreadPoolExecutor must NOT mask genuine managed deadlock.
        patch.uninstall_patches()
        dl_fut = concurrent.futures.Future()

        def _prog_genuine_deadlock_with_idle_pool() -> None:
            lk = threading.Lock()

            def _peer() -> None:
                with lk:
                    dl_fut.set_result(1)

            th = threading.Thread(target=_peer)
            with lk:
                th.start()
                dl_fut.result()

        res_dl = _session(tmp_path / "af4_dl", seed=0).run(
            _prog_genuine_deadlock_with_idle_pool
        )
        assert res_dl.status == "deadlock", res_dl
    finally:
        pre_pool.shutdown(wait=True)
        sys.modules.pop("af4_ext_worker", None)
        if str(ext_dir) in sys.path:
            sys.path.remove(str(ext_dir))


# ---------------------------------------------------------------------------
# AF-PY-05: Shared registry covers all stdlib replacements (forward & reverse)
# ---------------------------------------------------------------------------


def test_af_py_05_shared_stdlib_alias_registry_and_round_trip(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    patch.uninstall_patches()
    fwd = patch._active_stdlib_rebind_map()
    rev = patch._active_stdlib_reverse_map()

    # Shared registry must cover previously missing replacements in both forward & reverse maps.
    expected_pairs: list[tuple[Any, Any]] = [
        (_orig.orig_start_new_thread, patch._patched_start_new_thread),
        (_orig.orig_create_connection, patch._patched_create_connection),
        (_ORIG_SOCKET_GETADDRINFO := patch._ORIG_SOCKET_GETADDRINFO, patch._patched_getaddrinfo),
        (_orig.orig_builtins_set, patch._RewindSet),
        (_orig.orig_builtins_frozenset, patch._RewindFrozenSet),
        (_orig.orig_builtins_iter, patch._patched_builtins_iter),
        (_orig.orig_builtins_enumerate, patch._RewindEnumerate),
        (_orig.orig_builtins_import, patch._patched_builtins_import),
        (_orig.orig_os_stat, patch._patched_os_stat),
        (_orig.orig_os_path_getmtime, patch._patched_os_path_getmtime),
        (_orig.orig_os_close, patch._patched_os_close),
        (_orig.orig_os_read, patch._patched_os_read),
        (patch._ORIG_OS_WRITE, patch._patched_os_write),
        (_orig.orig_os_remove, patch._patched_os_remove),
        (_orig.orig_os_unlink, patch._patched_os_unlink),
        (_orig.orig_os_mkdir, patch._patched_os_mkdir),
        (_orig.orig_os_makedirs, patch._patched_os_makedirs),
        (_orig.orig_os_rmdir, patch._patched_os_rmdir),
        (_orig.orig_os_rename, patch._patched_os_rename),
        (_orig.orig_os_replace, patch._patched_os_replace),
        (_orig.orig_os_getenv, patch._patched_os_getenv),
        (_orig.orig_cpu_count, patch._rewind_cpu_count),
        (_orig.orig_glob_glob, patch._patched_glob_glob),
        (_orig.orig_glob_iglob, patch._patched_glob_iglob),
        (_orig.orig_weakref_finalize, patch._patched_weakref_finalize),
        (_orig.orig_mp_conn_wait, patch._patched_mp_conn_wait),
    ]
    if _orig.orig_sqlite3_connect is not None:
        expected_pairs.append((_orig.orig_sqlite3_connect, patch._patched_sqlite3_connect))
    if _orig.orig_raw_RLock is not None:
        expected_pairs.append((_orig.orig_raw_RLock, patch._patched_raw_RLock))

    for orig_obj, patched_obj in expected_pairs:
        assert id(orig_obj) in fwd, f"missing from forward map: {orig_obj!r}"
        assert fwd[id(orig_obj)][1] is patched_obj
        assert id(patched_obj) in rev, f"missing from reverse map: {patched_obj!r}"
        assert rev[id(patched_obj)][1] is orig_obj

    # Verify colliding originals (_thread.allocate_lock, builtins.open, os.process_cpu_count)
    # map every wrapper back in reverse map.
    assert id(patch._patched_allocate_lock) in rev
    assert rev[id(patch._patched_allocate_lock)][1] is _orig.orig_Lock
    assert id(patch._patched_io_open) in rev
    assert rev[id(patch._patched_io_open)][1] is _orig.orig_io_open
    if _orig.orig_process_cpu_count is not None:
        assert id(patch._rewind_process_cpu_count) in rev
        assert rev[id(patch._rewind_process_cpu_count)][1] is _orig.orig_process_cpu_count

    # Round-trip test for aliases imported BEFORE and DURING patching.
    monkeypatch.syspath_prepend(str(tmp_path))
    _write_file(
        tmp_path,
        "af5_before.py",
        """
        from _thread import start_new_thread, start_new_thread as orig_start_new_thread
        from builtins import set, set as _orig_set, frozenset, iter as builtin_iter, enumerate as builtin_enumerate
        from socket import create_connection, create_connection as real_create_connection, getaddrinfo
        from os import stat, remove, unlink, getenv, cpu_count
        from os.path import getmtime
        from glob import glob
        from sqlite3 import connect as sql_connect
        from weakref import finalize as wk_finalize
        from time import sleep as _real_sleep
        """,
    )
    _write_file(
        tmp_path,
        "af5_during.py",
        """
        from _thread import start_new_thread, allocate_lock, RLock as raw_rlock
        from _thread import start_new_thread as orig_start_new_thread
        from builtins import set, set as real_set, frozenset, iter as builtin_iter, enumerate as builtin_enumerate
        from socket import create_connection, getaddrinfo, create_connection as _real_create_connection
        from io import open as io_open
        from os import stat, remove, unlink, getenv, cpu_count
        from os.path import getmtime
        from glob import glob
        from sqlite3 import connect as sql_connect
        from weakref import finalize as wk_finalize
        """,
    )

    import af5_before  # type: ignore[import-not-found]

    try:
        assert af5_before.start_new_thread is _orig.orig_start_new_thread
        assert af5_before.create_connection is _orig.orig_create_connection
        assert af5_before.set is _orig.orig_builtins_set

        patch.install_patches()
        try:
            # Pre-imported aliases rebound, while orig_*/_orig_*/real_*/_real_* skipped.
            assert af5_before.start_new_thread is patch._patched_start_new_thread
            assert af5_before.orig_start_new_thread is _orig.orig_start_new_thread
            assert af5_before.set is patch._RewindSet
            assert af5_before._orig_set is _orig.orig_builtins_set
            assert af5_before.frozenset is patch._RewindFrozenSet
            assert af5_before.builtin_iter is patch._patched_builtins_iter
            assert af5_before.builtin_enumerate is patch._RewindEnumerate
            assert af5_before.create_connection is patch._patched_create_connection
            assert af5_before.real_create_connection is _orig.orig_create_connection
            assert af5_before.getaddrinfo is patch._patched_getaddrinfo
            assert af5_before.stat is patch._patched_os_stat
            assert af5_before.getmtime is patch._patched_os_path_getmtime
            assert af5_before.remove is patch._patched_os_remove
            assert af5_before.unlink is patch._patched_os_unlink
            assert af5_before.getenv is patch._patched_os_getenv
            assert af5_before.cpu_count is patch._rewind_cpu_count
            assert af5_before.glob is patch._patched_glob_glob
            assert af5_before.sql_connect is patch._patched_sqlite3_connect
            assert af5_before.wk_finalize is patch._patched_weakref_finalize
            assert af5_before._real_sleep is _orig.orig_sleep

            af5_during = importlib.import_module("af5_during")
            assert af5_during.start_new_thread is patch._patched_start_new_thread
            assert af5_during.allocate_lock is patch._patched_allocate_lock
            assert af5_during.raw_rlock is patch._patched_raw_RLock
            assert af5_during.set is patch._RewindSet
            assert af5_during.create_connection is patch._patched_create_connection
            assert af5_during.io_open is patch._patched_io_open
        finally:
            patch.uninstall_patches()

        # Both pre-imported and during-patching aliases restored cleanly.
        assert af5_before.start_new_thread is _orig.orig_start_new_thread
        assert af5_before.set is _orig.orig_builtins_set
        assert af5_before.frozenset is _orig.orig_builtins_frozenset
        assert af5_before.builtin_iter is _orig.orig_builtins_iter
        assert af5_before.builtin_enumerate is _orig.orig_builtins_enumerate
        assert af5_before.create_connection is _orig.orig_create_connection
        assert af5_before.getaddrinfo is _ORIG_SOCKET_GETADDRINFO
        assert af5_before.stat is _orig.orig_os_stat
        assert af5_before.getmtime is _orig.orig_os_path_getmtime
        assert af5_before.remove is _orig.orig_os_remove
        assert af5_before.unlink is _orig.orig_os_unlink
        assert af5_before.getenv is _orig.orig_os_getenv
        assert af5_before.cpu_count is _orig.orig_cpu_count
        assert af5_before.glob is _orig.orig_glob_glob
        assert af5_before.sql_connect is _orig.orig_sqlite3_connect
        assert af5_before.wk_finalize is _orig.orig_weakref_finalize

        assert af5_during.start_new_thread is _orig.orig_start_new_thread
        assert af5_during.allocate_lock is _orig.orig_Lock
        assert af5_during.raw_rlock is _orig.orig_raw_RLock
        assert af5_during.set is _orig.orig_builtins_set
        assert af5_during.frozenset is _orig.orig_builtins_frozenset
        assert af5_during.builtin_iter is _orig.orig_builtins_iter
        assert af5_during.builtin_enumerate is _orig.orig_builtins_enumerate
        assert af5_during.create_connection is _orig.orig_create_connection
        assert af5_during.getaddrinfo is _ORIG_SOCKET_GETADDRINFO
        assert af5_during.io_open is _orig.orig_io_open
        assert af5_during.stat is _orig.orig_os_stat
        assert af5_during.getmtime is _orig.orig_os_path_getmtime
        assert af5_during.remove is _orig.orig_os_remove
        assert af5_during.unlink is _orig.orig_os_unlink
        assert af5_during.getenv is _orig.orig_os_getenv
        assert af5_during.cpu_count is _orig.orig_cpu_count
        assert af5_during.glob is _orig.orig_glob_glob
        assert af5_during.sql_connect is _orig.orig_sqlite3_connect
        assert af5_during.wk_finalize is _orig.orig_weakref_finalize
        # orig_/real_ in af5_during remain untouched.
        assert af5_during.orig_start_new_thread is patch._patched_start_new_thread
        assert af5_during.real_set is patch._RewindSet
        assert af5_during._real_create_connection is patch._patched_create_connection
    finally:
        sys.modules.pop("af5_before", None)
        sys.modules.pop("af5_during", None)


# ---------------------------------------------------------------------------
# AF-PY-06: _find_next_replay_frame_locked stops peek at unread ordinary inbound
# ---------------------------------------------------------------------------


def test_af_py_06_find_next_replay_frame_stops_peek_at_unread_ordinary_inbound() -> None:
    ctrl = WireFrameNetController()

    # 1. Ordinary unread inbound frame followed by a later explicit peek=True frame:
    #    MSG_PEEK must synthesize from unread ordinary bytes and preserve the later peek frame.
    ctrl.load_replay_frames(
        [
            WireFrame(conn_id=1, protocol=WireProtocol.TCP, direction=WireDirection.INBOUND, seq=0, payload_bytes=b"FIRST", peek=False),
            WireFrame(conn_id=1, protocol=WireProtocol.TCP, direction=WireDirection.INBOUND, seq=1, payload_bytes=b"SEC", peek=True),
            WireFrame(conn_id=1, protocol=WireProtocol.TCP, direction=WireDirection.INBOUND, seq=2, payload_bytes=b"SECOND", peek=False),
        ]
    )
    sock = SimpleNamespace()
    ctrl.replay_connect(sock, ("198.51.100.30", 80), protocol=WireProtocol.TCP)

    assert ctrl.replay_recv(sock, 3, flags=socket.MSG_PEEK, protocol=WireProtocol.TCP) == b"FIR"
    assert ctrl.replay_recv(sock, 5, flags=socket.MSG_PEEK, protocol=WireProtocol.TCP) == b"FIRST"
    assert ctrl.replay_recv(sock, 5, protocol=WireProtocol.TCP) == b"FIRST"
    assert ctrl.replay_recv(sock, 3, flags=socket.MSG_PEEK, protocol=WireProtocol.TCP) == b"SEC"
    assert ctrl.replay_recv(sock, 10, protocol=WireProtocol.TCP) == b"SECOND"
    assert ctrl.replay_recv(sock, 10, protocol=WireProtocol.TCP) == b""
    ctrl.validate_session_complete()

    # 2. Consumed explicit peek before unread ordinary frame must NOT bypass the unread frame
    #    to steal a later response segment's explicit peek frame.
    ctrl.load_replay_frames(
        [
            WireFrame(conn_id=1, protocol=WireProtocol.TCP, direction=WireDirection.INBOUND, seq=0, payload_bytes=b"P1", peek=True),
            WireFrame(conn_id=1, protocol=WireProtocol.TCP, direction=WireDirection.INBOUND, seq=1, payload_bytes=b"FIRST", peek=False),
            WireFrame(conn_id=1, protocol=WireProtocol.TCP, direction=WireDirection.INBOUND, seq=2, payload_bytes=b"P2", peek=True),
            WireFrame(conn_id=1, protocol=WireProtocol.TCP, direction=WireDirection.INBOUND, seq=3, payload_bytes=b"SECOND", peek=False),
        ]
    )
    sock2 = SimpleNamespace()
    ctrl.replay_connect(sock2, ("198.51.100.31", 80), protocol=WireProtocol.TCP)
    assert ctrl.replay_recv(sock2, 2, flags=socket.MSG_PEEK, protocol=WireProtocol.TCP) == b"P1"
    assert ctrl.replay_recv(sock2, 2, flags=socket.MSG_PEEK, protocol=WireProtocol.TCP) == b""
    assert ctrl.replay_recv(sock2, 5, protocol=WireProtocol.TCP) == b"FIRST"
    assert ctrl.replay_recv(sock2, 2, flags=socket.MSG_PEEK, protocol=WireProtocol.TCP) == b"P2"
    assert ctrl.replay_recv(sock2, 10, protocol=WireProtocol.TCP) == b"SECOND"
    ctrl.validate_session_complete()


# ---------------------------------------------------------------------------
# AF-PY-07: Per-item detect_async_leaks=True & global hook ownership tracking
# ---------------------------------------------------------------------------


def test_af_py_07_pytest_plugin_detect_async_leaks_per_item_and_ownership(
    tmp_path: Path,
) -> None:
    def _dummy_opts(*, detect_async_leaks: bool) -> dict[str, Any]:
        return {
            "seed": 1,
            "seeds": 1,
            "strategy": "pct",
            "depth": 3,
            "max_steps": 10_000,
            "timeout_virtual_ns": 30_000_000_000,
            "preempt_on": "shared-op",
            "detect_external_io": False,
            "fail_on_external_io": False,
            "fault_inject": [],
            "clock_chaos": False,
            "clock_epoch_preset": None,
            "listdir_shuffle": False,
            "hermetic_fs": False,
            "fail_on_unhermetic_fs": False,
            "gc_chaos": False,
            "test_order_seed": None,
            "check_state_leak": False,
            "detect_subprocess": False,
            "detect_lock_cycles": False,
            "detect_races": False,
            "check_resource_leaks": False,
            "cancel_chaos": False,
            "seed_entropy": False,
            "pct_horizon": None,
            "conflict_sites": [],
            "spurious_wakeups": False,
            "stale_reads": False,
            "timeout_chaos": False,
            "interrupt_chaos": False,
            "collection_shuffle": False,
            "check_static_mutation": False,
            "detect_port_leaks": False,
            "detect_check_then_act": False,
            "detect_fragile_asserts": False,
            "detect_temp_collisions": False,
            "first_concurrent_step": None,
            "last_concurrent_step": None,
            "record_manifest": False,
            "step_cost_ns": None,
            "sleep_jitter_pct": None,
            "fail_on_unmanaged": False,
            "sql_row_shuffle": False,
            "detect_fs_case_mismatch": False,
            "tz_chaos": False,
            "locale_chaos": False,
            "fs_chaos": False,
            "dns_chaos": False,
            "net_record": False,
            "net_replay": False,
            "detect_async_leaks": detect_async_leaks,
        }

    def _make_item(cfg: Any, nodeid: str = "test_mod.py::test_fn") -> Any:
        return SimpleNamespace(
            nodeid=nodeid,
            name="test_fn",
            config=cfg,
            session=SimpleNamespace(),
        )

    # 1. Per-item detect_async_leaks=True installs hooks during run & restores pre-existing state after.
    seen_custom_firstiter: list[str] = []

    def _user_firstiter(agen: Any) -> None:
        seen_custom_firstiter.append(getattr(agen, "__name__", "agen"))

    def _user_finalizer(_agen: Any) -> None:
        pass

    sys.set_coroutine_origin_tracking_depth(3)
    sys.set_asyncgen_hooks(firstiter=_user_firstiter, finalizer=_user_finalizer)

    item_cfg_local = SimpleNamespace(getoption=lambda _opt: False)
    item_local = _make_item(item_cfg_local, "test_af7.py::test_local")
    observed: dict[str, Any] = {}

    def _runtest_local() -> None:
        observed["coro_depth"] = sys.get_coroutine_origin_tracking_depth()
        observed["sota_flag"] = detectors_sota.get_sota_config().detect_async_leaks

        async def _sample() -> int:
            return 1

        coro = _sample()
        observed["cr_origin"] = coro.cr_origin
        coro.close()

        async def _agen() -> Any:
            yield 10

        ag = _agen()
        try:
            ag.__anext__().send(None)
        except StopIteration as stop:
            assert stop.value == 10
        observed["unclosed"] = len(get_active_async_detectors().check_unclosed_asyncgens())
        try:
            ag.aclose().send(None)
        except StopIteration:
            pass

    patch.install_patches()
    try:
        pytest_plugin._run_single_seed(
            item_local,
            _runtest_local,
            tmp_path / "af7_local",
            tmp_path,
            _dummy_opts(detect_async_leaks=True),
            seed=1,
        )
    finally:
        patch.uninstall_patches()

    assert observed["coro_depth"] >= 8
    assert observed["sota_flag"] is True
    assert observed["cr_origin"] is not None
    assert observed["unclosed"] == 1
    assert "_agen" in seen_custom_firstiter
    assert sys.get_coroutine_origin_tracking_depth() == 3
    restored_hooks = sys.get_asyncgen_hooks()
    assert restored_hooks.firstiter is _user_firstiter
    assert restored_hooks.finalizer is _user_finalizer

    # 2. Globally configured hooks survive per-item teardown.
    sys.set_coroutine_origin_tracking_depth(0)
    sys.set_asyncgen_hooks(firstiter=None, finalizer=None)
    patch.install_sota_async_hooks()
    global_hooks_before = sys.get_asyncgen_hooks()
    global_depth_before = sys.get_coroutine_origin_tracking_depth()
    assert global_depth_before >= 8
    assert global_hooks_before.firstiter is not None

    item_cfg_global = SimpleNamespace(
        getoption=lambda _opt: False,
        _rewind_sota_async_hooks=True,
    )
    item_global = _make_item(item_cfg_global, "test_af7.py::test_global")
    patch.install_patches()
    try:
        pytest_plugin._run_single_seed(
            item_global,
            lambda: None,
            tmp_path / "af7_global",
            tmp_path,
            _dummy_opts(detect_async_leaks=True),
            seed=1,
        )
    finally:
        patch.uninstall_patches()

    assert sys.get_coroutine_origin_tracking_depth() == global_depth_before
    assert sys.get_asyncgen_hooks() == global_hooks_before
    patch.uninstall_sota_async_hooks()
    assert sys.get_coroutine_origin_tracking_depth() == 0
    assert sys.get_asyncgen_hooks() == (None, None)

    # 3. End-to-end pytest subprocesses (per-item isolation vs global CLI persistence).
    _write_file(
        tmp_path,
        "test_af7_e2e.py",
        """
        import asyncio
        import sys
        import pytest
        from rewindpy.detectors_sota import get_active_async_detectors, get_sota_config

        @pytest.mark.rewind(seeds=1, detect_async_leaks=True)
        def test_01_marked_detects_async_leaks():
            assert sys.get_coroutine_origin_tracking_depth() >= 8
            assert get_sota_config().detect_async_leaks is True
            assert sys.get_asyncgen_hooks().firstiter is not None

            async def _coro():
                return 1

            c = _coro()
            assert c.cr_origin is not None
            c.close()

            async def _agen():
                yield 1

            ag = _agen()
            try:
                ag.__anext__().send(None)
            except StopIteration as stop:
                assert stop.value == 1
            assert len(get_active_async_detectors().check_unclosed_asyncgens()) == 1
            try:
                ag.aclose().send(None)
            except StopIteration:
                pass

        def test_02_unmarked_observes_expected_hook_state():
            import os
            if os.environ.get("EXPECT_GLOBAL_HOOKS") == "1":
                assert sys.get_coroutine_origin_tracking_depth() >= 8
                assert sys.get_asyncgen_hooks().firstiter is not None
            else:
                assert sys.get_coroutine_origin_tracking_depth() == 0
                assert sys.get_asyncgen_hooks() == (None, None)
        """,
    )

    proc_local = subprocess.run(
        [
            sys.executable,
            "-m",
            "pytest",
            "test_af7_e2e.py",
            "-p",
            "rewindpy.pytest_plugin",
            "-p",
            "no:cacheprovider",
            "-q",
        ],
        cwd=str(tmp_path),
        env=_subprocess_env({"EXPECT_GLOBAL_HOOKS": "0"}),
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert proc_local.returncode == 0, proc_local.stdout + proc_local.stderr

    proc_global = subprocess.run(
        [
            sys.executable,
            "-m",
            "pytest",
            "test_af7_e2e.py",
            "-p",
            "rewindpy.pytest_plugin",
            "-p",
            "no:cacheprovider",
            "--rewind-detect-async-leaks",
            "-q",
        ],
        cwd=str(tmp_path),
        env=_subprocess_env({"EXPECT_GLOBAL_HOOKS": "1"}),
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert proc_global.returncode == 0, proc_global.stdout + proc_global.stderr
