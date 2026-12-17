"""Regression tests for Wave AG Carbon review findings AG-PY-01 through AG-PY-13."""

from __future__ import annotations

import asyncio
import errno
import io
import json
import os
import select
import selectors
import socket
import sqlite3
import subprocess
import sys
import textwrap
import threading
import time
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest

from rewindpy import _orig, capsule_v2, detectors_sota, fork_server, patch, pytest_plugin, runtime, scheduler, worker
from rewindpy.capsule_v2 import CapsuleV2, WireDirection, WireFrame, WireProtocol
from rewindpy.detectors_sota import (
    NetReplayDivergenceError,
    SotaRuntimeConfig,
    WireFrameNetController,
    get_active_wire_controller,
    set_sota_config,
    sota_context,
)


SRC_ROOT = str(Path(worker.__file__).resolve().parents[1])


@pytest.fixture(autouse=True)
def _restore_patch_and_sota_state() -> Any:
    was_patched = patch.is_patched()
    prev_sota = detectors_sota.get_sota_config()
    yield
    get_active_wire_controller().clear()
    detectors_sota.set_sota_config(SotaRuntimeConfig())
    detectors_sota.set_sota_config(prev_sota)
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


def _read_events(run_dir: Path) -> list[dict[str, Any]]:
    path = run_dir / "events.jsonl"
    if not path.exists():
        return []
    return [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines() if line.strip()]


# ---------------------------------------------------------------------------
# AG-PY-01: Virtual socket readiness in select.select & selectors
# ---------------------------------------------------------------------------


def test_ag_py_01_select_and_selectors_virtual_socket_readiness(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    def _forbid(*_a: Any, **_kw: Any) -> Any:
        raise AssertionError("live OS network I/O forbidden during net_replay")

    monkeypatch.setattr(_orig, "orig_socket_connect", _forbid)
    monkeypatch.setattr(patch, "_ORIG_SOCKET_SEND", _forbid)
    monkeypatch.setattr(patch, "_ORIG_SOCKET_SENDALL", _forbid)
    monkeypatch.setattr(_orig, "orig_socket_recv", _forbid)

    frames = [
        WireFrame(
            conn_id=1,
            protocol=WireProtocol.TCP,
            direction=WireDirection.OUTBOUND,
            seq=0,
            payload_bytes=b"REQ",
        ),
        WireFrame(
            conn_id=1,
            protocol=WireProtocol.TCP,
            direction=WireDirection.INBOUND,
            seq=1,
            payload_bytes=b"HELLO",
        ),
        WireFrame(
            conn_id=1,
            protocol=WireProtocol.TCP,
            direction=WireDirection.INBOUND,
            seq=2,
            payload_bytes=b"",
            outcome="eof",
        ),
    ]

    patch.install_patches()
    # 1. Standalone sota_context: select.select & DefaultSelector reflect gated/buffered/EOF state.
    with sota_context(net_replay=True, net_replay_frames=frames):
        sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        sock.setblocking(False)
        sel = selectors.DefaultSelector()
        r_pipe, w_pipe = os.pipe()
        try:
            sock.connect(("198.51.100.1", 80))
            sel.register(sock, selectors.EVENT_READ | selectors.EVENT_WRITE, data="virt")
            sel.register(r_pipe, selectors.EVENT_READ, data="pipe")

            # Before REQ is sent, inbound is gated -> not readable, but writable.
            r, w, x = select.select([sock, r_pipe], [sock], [], 0)
            assert r == [] and w == [sock] and x == []

            events = sel.select(0)
            assert len(events) == 1
            assert events[0][0].data == "virt"
            assert events[0][1] == selectors.EVENT_WRITE

            # Send REQ -> now HELLO inbound frame becomes eligible -> readable.
            assert sock.send(b"REQ") == 3
            r, w, x = select.select([sock, r_pipe], [], [], 0.05)
            assert r == [sock] and w == [] and x == []

            sel.modify(sock, selectors.EVENT_READ, data="virt")
            events = sel.select(0.05)
            assert [(k.data, ev) for k, ev in events] == [("virt", selectors.EVENT_READ)]

            # Partial read leaves buffered bytes -> still readable.
            assert sock.recv(2) == b"HE"
            assert select.select([sock], [], [], 0)[0] == [sock]
            assert [(k.data, ev) for k, ev in sel.select(0)] == [("virt", selectors.EVENT_READ)]

            # Drain remaining data -> eligible EOF frame still readable.
            assert sock.recv(10) == b"LLO"
            assert select.select([sock], [], [], 0)[0] == [sock]
            assert [(k.data, ev) for k, ev in sel.select(0)] == [("virt", selectors.EVENT_READ)]

            # Read EOF -> sticky EOF remains readable.
            assert sock.recv(10) == b""
            assert select.select([sock], [], [], 0)[0] == [sock]

            # Real pipe fd readiness integrates alongside virtual sockets.
            os.write(w_pipe, b"x")
            r_mix, _, _ = select.select([r_pipe, sock], [], [], 0)
            assert r_mix == [r_pipe, sock]
            mix_events = sel.select(0)
            assert {(k.data, ev) for k, ev in mix_events} == {
                ("virt", selectors.EVENT_READ),
                ("pipe", selectors.EVENT_READ),
            }
        finally:
            sel.close()
            os.close(r_pipe)
            os.close(w_pipe)
            sock.close()

    # 2. Multi-threaded cooperative select inside RewindSession waits until peer thread sends REQ.
    observed: list[bytes] = []

    def _coop_select_prog() -> None:
        sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        sock.setblocking(False)
        sock.connect(("198.51.100.2", 80))

        def _sender() -> None:
            time.sleep(0.01)
            sock.send(b"REQ")

        t = threading.Thread(target=_sender)
        t.start()
        try:
            r, _, _ = select.select([sock], [], [], 1.0)
            assert r == [sock]
            observed.append(sock.recv(10))
            assert select.select([sock], [], [], 0.1)[0] == [sock]
            observed.append(sock.recv(10))
        finally:
            t.join()
            sock.close()

    res = _session(
        tmp_path / "ag1_coop",
        net_replay=True,
        net_replay_frames=frames,
    ).run(_coop_select_prog)
    assert res.status == "pass", res.failure
    assert observed == [b"HELLO", b""]

    # 3. Asyncio loop.sock_recv/sock_sendall drives virtual socket via loop._selector during net_replay.
    async_observed: list[bytes] = []

    def _async_sock_prog() -> None:
        async def _main() -> None:
            loop = asyncio.get_running_loop()
            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            sock.setblocking(False)
            sock.connect(("198.51.100.3", 80))
            try:
                await loop.sock_sendall(sock, b"REQ")
                async_observed.append(await loop.sock_recv(sock, 16))
                async_observed.append(await loop.sock_recv(sock, 16))
            finally:
                sock.close()

        asyncio.run(_main())

    res_async = _session(
        tmp_path / "ag1_asyncio",
        net_replay=True,
        net_replay_frames=frames,
    ).run(_async_sock_prog)
    assert res_async.status == "pass", res_async.failure
    assert async_observed == [b"HELLO", b""]


# ---------------------------------------------------------------------------
# AG-PY-02: Distinct EOF, would_block, timeout, and data outcomes
# ---------------------------------------------------------------------------


def test_ag_py_02_wire_history_eof_would_block_timeout_outcomes(tmp_path: Path) -> None:
    # 1. CapsuleV2 binary & JSON round-trip preserves all 4 outcomes.
    sample_frames = [
        WireFrame(conn_id=1, protocol=WireProtocol.TCP, direction=WireDirection.INBOUND, seq=0, payload_bytes=b"", outcome="would_block"),
        WireFrame(conn_id=1, protocol=WireProtocol.TCP, direction=WireDirection.INBOUND, seq=1, payload_bytes=b"OK", outcome="data"),
        WireFrame(conn_id=1, protocol=WireProtocol.TCP, direction=WireDirection.INBOUND, seq=2, payload_bytes=b"", outcome="timeout"),
        WireFrame(conn_id=1, protocol=WireProtocol.TCP, direction=WireDirection.INBOUND, seq=3, payload_bytes=b"", outcome="eof"),
    ]
    cap = CapsuleV2(wire_frames=sample_frames)
    bin_path = tmp_path / "outcomes.capv2"
    cap.write_binary_file(bin_path)
    decoded_bin = CapsuleV2.read_binary_file(bin_path)
    assert [f.outcome for f in decoded_bin.wire_frames] == ["would_block", "data", "timeout", "eof"]
    decoded_json = CapsuleV2.decode_json(cap.encode_json())
    assert [f.outcome for f in decoded_json.wire_frames] == ["would_block", "data", "timeout", "eof"]

    # 2. Live recording captures would_block, data, timeout, and eof on real socketpair.
    # Send/close on the peer socket via unpatched primitives so `recorded` captures only
    # the client endpoint's inbound frames.
    patch.install_patches()
    s_client, s_server = socket.socketpair()
    try:
        with sota_context(net_record=True):
            wire = get_active_wire_controller()
            s_client.setblocking(False)
            with pytest.raises(BlockingIOError):
                s_client.recv(16)

            patch._ORIG_SOCKET_SENDALL(s_server, b"PING", 0)
            assert s_client.recv(16) == b"PING"

            s_client.settimeout(0.01)
            with pytest.raises(TimeoutError):
                s_client.recv(16)

            buf = bytearray(8)
            patch._ORIG_SOCKET_SENDALL(s_server, b"INTO", 0)
            assert s_client.recv_into(buf, 4) == 4
            assert bytes(buf[:4]) == b"INTO"

            _orig.orig_socket_close(s_server)
            assert s_client.recv(16) == b""
            recorded = wire.recorded_frames
            assert [f.outcome for f in recorded] == ["would_block", "data", "timeout", "data", "eof"]
            assert [f.payload_bytes for f in recorded] == [b"", b"PING", b"", b"INTO", b""]
    finally:
        s_client.close()
        try:
            _orig.orig_socket_close(s_server)
        except OSError:
            pass

    # 3. Replay reproduces recorded outcomes accurately, including via recv_into.
    with sota_context(net_replay=True, net_replay_frames=recorded):
        sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        try:
            sock.connect(("198.51.100.3", 80))
            sock.setblocking(False)
            with pytest.raises(BlockingIOError):
                sock.recv(16)
            assert sock.recv(16) == b"PING"

            sock.settimeout(0.05)
            with pytest.raises(TimeoutError):
                sock.recv(16)

            replay_buf = bytearray(8)
            assert sock.recv_into(replay_buf, 4) == 4
            assert bytes(replay_buf[:4]) == b"INTO"

            sock.setblocking(False)
            assert sock.recv(16) == b""
            assert sock.recv(16) == b""
        finally:
            sock.close()

    # 4. Nonblocking socket with only DATA (no EOF frame) raises BlockingIOError, NOT b"".
    data_only = [
        WireFrame(conn_id=1, protocol=WireProtocol.TCP, direction=WireDirection.INBOUND, seq=0, payload_bytes=b"ABC"),
    ]
    with sota_context(net_replay=True, net_replay_frames=data_only):
        nb = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        try:
            nb.connect(("198.51.100.4", 80))
            nb.setblocking(False)
            assert nb.recv(3) == b"ABC"
            with pytest.raises(BlockingIOError):
                nb.recv(3)
        finally:
            nb.close()

    # 5. Outcome divergence: blocking socket on recorded would_block raises NetReplayDivergenceError.
    wb_only = [
        WireFrame(conn_id=1, protocol=WireProtocol.TCP, direction=WireDirection.INBOUND, seq=0, payload_bytes=b"", outcome="would_block"),
    ]
    with sota_context(net_replay=True, net_replay_frames=wb_only):
        blk = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        try:
            blk.connect(("198.51.100.5", 80))
            blk.setblocking(True)
            with pytest.raises(NetReplayDivergenceError, match="would_block"):
                blk.recv(8)
        finally:
            blk.close()


# ---------------------------------------------------------------------------
# AG-PY-03: Exclude asyncio internal self-pipe sockets from wire hooks
# ---------------------------------------------------------------------------


def test_ag_py_03_asyncio_self_pipe_excluded_from_wire_record_and_replay(tmp_path: Path) -> None:
    patch.install_patches()

    # 1. Recording asyncio loop.call_soon_threadsafe produces zero self-pipe frames.
    with sota_context(net_record=True):
        wire = get_active_wire_controller()

        async def _rec_main() -> str:
            loop = asyncio.get_running_loop()
            fut = loop.create_future()

            def _bg() -> None:
                _orig.orig_sleep(0.01)
                loop.call_soon_threadsafe(fut.set_result, "woken")

            t = _orig.orig_Thread(target=_bg)
            t.start()
            res_val = await fut
            t.join()
            return str(res_val)

        assert asyncio.run(_rec_main()) == "woken"
        assert wire.recorded_frames == []

    # 2. Replaying with call_soon_threadsafe + virtual socket works without intercepting _ssock/_csock.
    replay_frames = [
        WireFrame(conn_id=1, protocol=WireProtocol.TCP, direction=WireDirection.OUTBOUND, seq=0, payload_bytes=b"PING"),
        WireFrame(conn_id=1, protocol=WireProtocol.TCP, direction=WireDirection.INBOUND, seq=1, payload_bytes=b"PONG"),
    ]
    seen_data: list[bytes] = []

    def _replay_prog() -> None:
        async def _main() -> None:
            loop = asyncio.get_running_loop()
            ssock = getattr(loop, "_ssock", None)
            csock = getattr(loop, "_csock", None)
            if ssock is not None:
                assert patch._is_internal_wire_socket(ssock) is True
            if csock is not None:
                assert patch._is_internal_wire_socket(csock) is True

            ev = asyncio.Event()

            def _wake() -> None:
                loop.call_soon_threadsafe(ev.set)

            t = threading.Thread(target=_wake)
            t.start()
            await ev.wait()
            t.join()

            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            try:
                sock.connect(("198.51.100.6", 80))
                sock.sendall(b"PING")
                seen_data.append(sock.recv(16))
            finally:
                sock.close()

        asyncio.run(_main())

    res = _session(
        tmp_path / "ag3_replay",
        net_replay=True,
        net_replay_frames=replay_frames,
    ).run(_replay_prog)
    assert res.status == "pass", res.failure
    assert seen_data == [b"PONG"]
    assert patch._INTERNAL_WIRE_SOCKETS == {}


# ---------------------------------------------------------------------------
# AG-PY-04: Independent nested wire controllers & exit validation
# ---------------------------------------------------------------------------


def test_ag_py_04_nested_replay_contexts_isolated_and_validated(tmp_path: Path) -> None:
    patch.install_patches()
    outer_frames = [
        WireFrame(conn_id=1, protocol=WireProtocol.TCP, direction=WireDirection.OUTBOUND, seq=0, payload_bytes=b"OUT1"),
        WireFrame(conn_id=1, protocol=WireProtocol.TCP, direction=WireDirection.INBOUND, seq=1, payload_bytes=b"IN1"),
        WireFrame(conn_id=1, protocol=WireProtocol.TCP, direction=WireDirection.OUTBOUND, seq=2, payload_bytes=b"OUT2"),
    ]
    inner_frames = [
        WireFrame(conn_id=1, protocol=WireProtocol.TCP, direction=WireDirection.OUTBOUND, seq=0, payload_bytes=b"INNER_REQ"),
    ]

    # 1. Nested sota_context validates inner exit even when outer is also net_replay,
    #    and preserves outer connection progress without rewinding.
    with sota_context(net_replay=True, net_replay_frames=outer_frames):
        outer_sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        outer_sock.connect(("198.51.100.10", 80))
        assert outer_sock.send(b"OUT1") == 4
        assert outer_sock.recv(10) == b"IN1"

        with pytest.raises(NetReplayDivergenceError, match="INNER_REQ"):
            with sota_context(net_replay=True, net_replay_frames=inner_frames):
                inner_sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
                inner_sock.connect(("198.51.100.11", 80))
                # Forget to send b"INNER_REQ"

        # Outer socket and cursor are preserved intact (not rewound to OUT1!).
        assert outer_sock.send(b"OUT2") == 4
        outer_sock.close()

    # 2. Nested RewindSession inside outer sota_context(net_replay=True) validates inner outbound too.
    with sota_context(net_replay=True, net_replay_frames=outer_frames):
        outer_sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        outer_sock.connect(("198.51.100.12", 80))
        assert outer_sock.send(b"OUT1") == 4
        assert outer_sock.recv(10) == b"IN1"

        res_inner = _session(
            tmp_path / "ag4_inner_sess",
            net_replay=True,
            net_replay_frames=inner_frames,
            suppress_exceptions=True,
        ).run(lambda: None)
        assert res_inner.status == "divergence"
        assert res_inner.failure is not None and res_inner.failure.kind == "divergence"

        # Outer continues cleanly from OUT2.
        assert outer_sock.send(b"OUT2") == 4
        outer_sock.close()


# ---------------------------------------------------------------------------
# AG-PY-05: check_state_leak failure & defensive sys.path cleanup
# ---------------------------------------------------------------------------


def test_ag_py_05_check_state_leak_exception_still_stops_monitor_and_finishes_scheduler(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    # 1. Non-path entries like None in sys.path must not crash diff_state_snapshots.
    before_sys_path = list(sys.path)
    sys.path.append(None)  # type: ignore[arg-type]
    try:
        res_none = _session(
            tmp_path / "ag5_none_syspath",
            check_state_leak=True,
            _state_leak_threads_only=False,
        ).run(lambda: None)
        assert res_none.status == "pass", res_none.failure
    finally:
        sys.path[:] = before_sys_path

    # 2. Unexpected exception in diff_state_snapshots must still stop monitor and finish scheduler.
    def _boom_diff(*_a: Any, **_kw: Any) -> str:
        raise RuntimeError("injected diff_state_snapshots boom")

    stop_calls: list[Any] = []
    orig_stop = runtime.RewindMonitor.stop

    def _spy_stop(self: Any) -> None:
        stop_calls.append(self)
        orig_stop(self)

    monkeypatch.setattr(runtime, "diff_state_snapshots", _boom_diff)
    monkeypatch.setattr(runtime.RewindMonitor, "stop", _spy_stop)
    sess = _session(tmp_path / "ag5_boom", check_state_leak=True, suppress_exceptions=False)
    with pytest.raises(RuntimeError, match="injected diff_state_snapshots boom"):
        with sess:
            pass
    assert scheduler.get_active_scheduler() is None
    assert runtime._ACTIVE_SESSION_STACK == []
    assert sess.monitor is not None and stop_calls == [sess.monitor]
    assert sess.monitor._tool_id is None and not sess.monitor._use_settrace
    assert sess.scheduler is not None and sess.scheduler._finished is True

    # Subsequent RewindSession must NOT fail with "Nested RewindSession is not supported".
    monkeypatch.undo()
    res_next = _session(tmp_path / "ag5_followup").run(lambda: None)
    assert res_next.status == "pass", res_next.failure


# ---------------------------------------------------------------------------
# AG-PY-06: Preserve Lock/RLock ownership & recursion after session exit
# ---------------------------------------------------------------------------


def test_ag_py_06_lock_and_rlock_state_preserved_after_session_exit(tmp_path: Path) -> None:
    patch.install_patches()
    lk = threading.Lock()
    rlk = threading.RLock()

    def _acquire_and_keep() -> None:
        assert lk.acquire() is True
        assert rlk.acquire() is True
        assert rlk.acquire() is True

    res = _session(tmp_path / "ag6_locks").run(_acquire_and_keep)
    assert res.status == "pass", res.failure
    assert scheduler.get_active_scheduler() is None

    # Lock and RLock acquired in session remain locked/owned after session exit!
    assert lk.locked() is True
    assert lk._is_owned() is True  # type: ignore[attr-defined]
    assert lk.acquire(blocking=False) is False
    lk.release()
    assert lk.locked() is False
    assert lk._is_owned() is False  # type: ignore[attr-defined]

    assert rlk._is_owned() is True  # type: ignore[attr-defined]
    assert rlk._recursion_count() == 2  # type: ignore[attr-defined]
    rlk.release()
    assert rlk._is_owned() is True  # type: ignore[attr-defined]
    assert rlk._recursion_count() == 1  # type: ignore[attr-defined]
    rlk.release()
    assert rlk._is_owned() is False  # type: ignore[attr-defined]
    assert rlk._recursion_count() == 0  # type: ignore[attr-defined]

    # Cross-thread RLock held by a non-T0 worker across session exit preserves owner & blocks T0.
    rlk_other = threading.RLock()
    entered_hold = threading.Event()
    release_gate = _orig.orig_Event()
    worker_errors: list[str] = []

    def _bg_hold_rlock() -> None:
        try:
            assert rlk_other.acquire() is True
            assert rlk_other.acquire() is True
            try:
                entered_hold.set()
                # Yield cooperatively until session aborts/exits, then wait on real gate.
                threading.Event().wait(timeout=5.0)
            except scheduler.RewindAbortError:
                pass
            assert release_gate.wait(timeout=5.0)
            assert rlk_other._is_owned() is True  # type: ignore[attr-defined]
            assert rlk_other._recursion_count() == 2  # type: ignore[attr-defined]
            rlk_other.release()
            rlk_other.release()
            assert rlk_other._is_owned() is False  # type: ignore[attr-defined]
        except BaseException as exc:
            worker_errors.append(repr(exc))

    holder_thread = threading.Thread(target=_bg_hold_rlock, daemon=True)

    def _sess_with_bg_rlock_holder() -> None:
        holder_thread.start()
        assert entered_hold.wait(timeout=5.0)

    res_bg = _session(tmp_path / "ag6_bg_rlock").run(_sess_with_bg_rlock_holder)
    assert res_bg.status == "pass", res_bg.failure
    # Main thread T0 must NOT own rlk_other and cannot acquire/release it while bg holds it.
    assert rlk_other._is_owned() is False  # type: ignore[attr-defined]
    assert rlk_other._recursion_count() == 0  # type: ignore[attr-defined]
    assert rlk_other.acquire(blocking=False) is False
    with pytest.raises(RuntimeError):
        rlk_other.release()
    release_gate.set()
    holder_thread.join(timeout=5.0)
    assert worker_errors == []
    assert rlk_other.acquire(blocking=False) is True
    rlk_other.release()

    # End-to-end pytest fixture teardown releasing a lock acquired in test body.
    _write_file(
        tmp_path,
        "test_ag6_fixture_lock.py",
        """
        import threading
        import pytest

        @pytest.fixture
        def held_lock():
            lk = threading.Lock()
            rlk = threading.RLock()
            yield lk, rlk
            assert lk.locked() is True
            lk.release()
            assert rlk._recursion_count() == 2
            rlk.release()
            rlk.release()

        @pytest.mark.rewind(seeds=2)
        def test_holds_across_teardown(held_lock):
            lk, rlk = held_lock
            assert lk.acquire() is True
            assert rlk.acquire() is True
            assert rlk.acquire() is True
        """,
    )
    proc = subprocess.run(
        [
            sys.executable,
            "-m",
            "pytest",
            "test_ag6_fixture_lock.py",
            "-p",
            "rewindpy.pytest_plugin",
            "-p",
            "no:cacheprovider",
            "-q",
        ],
        cwd=str(tmp_path),
        env=_subprocess_env(),
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert proc.returncode == 0, proc.stdout + proc.stderr


# ---------------------------------------------------------------------------
# AG-PY-07: Preserve original test exception for @pytest.mark.xfail(raises=...)
# ---------------------------------------------------------------------------


def test_ag_py_07_pytest_xfail_raises_preserves_original_exception(tmp_path: Path) -> None:
    _write_file(
        tmp_path,
        "test_ag7_xfail.py",
        """
        import pytest

        @pytest.mark.rewind(seeds=1)
        @pytest.mark.xfail(raises=ValueError, strict=True)
        def test_expected_value_error():
            raise ValueError("expected domain failure")
        """,
    )
    proc_ok = subprocess.run(
        [
            sys.executable,
            "-m",
            "pytest",
            "test_ag7_xfail.py",
            "-p",
            "rewindpy.pytest_plugin",
            "-p",
            "no:cacheprovider",
            "-q",
        ],
        cwd=str(tmp_path),
        env=_subprocess_env(),
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert proc_ok.returncode == 0, proc_ok.stdout + proc_ok.stderr

    # Mismatched raises=TypeError must FAIL (not xfail) and surface the ValueError.
    _write_file(
        tmp_path,
        "test_ag7_xfail_mismatch.py",
        """
        import pytest

        @pytest.mark.rewind(seeds=1)
        @pytest.mark.xfail(raises=TypeError)
        def test_wrong_exception_type():
            raise ValueError("unexpected type failure")
        """,
    )
    proc_fail = subprocess.run(
        [
            sys.executable,
            "-m",
            "pytest",
            "test_ag7_xfail_mismatch.py",
            "-p",
            "rewindpy.pytest_plugin",
            "-p",
            "no:cacheprovider",
            "-q",
        ],
        cwd=str(tmp_path),
        env=_subprocess_env(),
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert proc_fail.returncode != 0
    assert "ValueError: unexpected type failure" in (proc_fail.stdout + proc_fail.stderr)


# ---------------------------------------------------------------------------
# AG-PY-08: asyncio.PriorityQueue does not leak _PriorityHBEnvelope
# ---------------------------------------------------------------------------


def test_ag_py_08_asyncio_priority_queue_no_hb_envelope_leak(tmp_path: Path) -> None:
    patch.install_patches()
    pq_holder: list[asyncio.PriorityQueue[tuple[int, str]]] = []

    def _prog() -> None:
        async def _main() -> None:
            pq: asyncio.PriorityQueue[tuple[int, str]] = asyncio.PriorityQueue()
            pq_holder.append(pq)
            pq.put_nowait((20, "later"))
            pq.put_nowait((10, "first"))
            # User-visible queue payload must never contain _PriorityHBEnvelope.
            assert all(not isinstance(entry, patch._PriorityHBEnvelope) for entry in pq._queue)  # type: ignore[attr-defined]
            assert pq.get_nowait() == (10, "first")

        asyncio.run(_main())

    res = _session(tmp_path / "ag8_prio", detect_races=True).run(_prog)
    assert res.status == "pass", res.failure
    patch.uninstall_patches()

    pq = pq_holder[0]
    assert pq.get_nowait() == (20, "later")


# ---------------------------------------------------------------------------
# AG-PY-09: Zero-length recv(0) does not allocate a connection ordinal
# ---------------------------------------------------------------------------


def test_ag_py_09_recv_zero_does_not_allocate_conn_ordinal() -> None:
    frames = [
        WireFrame(
            conn_id=1,
            protocol=WireProtocol.TCP,
            direction=WireDirection.INBOUND,
            seq=0,
            payload_bytes=b"CONN1",
        ),
    ]
    patch.install_patches()

    with sota_context(net_replay=True, net_replay_frames=frames):
        wire = get_active_wire_controller()
        probe = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        real_sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        try:
            with pytest.raises(ValueError, match="negative"):
                probe.recv(-1)
            assert probe.recv(0) == b""
            assert probe.recv_into(bytearray(0)) == 0
            assert wire.is_virtual_socket(probe) is False

            # Real socket still gets ordinal 1 (not shifted to 2).
            real_sock.connect(("198.51.100.20", 80))
            assert wire.replay_connect(real_sock, ("198.51.100.20", 80)) == 1
            assert real_sock.recv(10) == b"CONN1"

            # Closed socket recv(0) still validates EBADF without allocating an ordinal.
            probe.close()
            with pytest.raises(OSError) as exc_info:
                probe.recv(0)
            assert exc_info.value.errno == errno.EBADF
        finally:
            real_sock.close()


# ---------------------------------------------------------------------------
# AG-PY-10: SQLite connection proxy forwards autocommit & writable attrs
# ---------------------------------------------------------------------------


def test_ag_py_10_sqlite_proxy_forwards_autocommit_and_writable_properties() -> None:
    patch.install_patches()
    with sota_context(sql_row_shuffle=True, seed=7):
        conn = sqlite3.connect(":memory:")
        try:
            if hasattr(sqlite3.Connection, "autocommit"):
                conn.execute("CREATE TABLE t (v INT)")
                conn.commit()
                conn.autocommit = False
                assert conn.autocommit is False
                assert conn._conn.autocommit is False  # type: ignore[attr-defined]
                conn.execute("INSERT INTO t VALUES (1)")
                assert conn.in_transaction is True
                conn.rollback()
                assert conn.execute("SELECT v FROM t").fetchall() == []
                conn.autocommit = True
                assert conn.autocommit is True
                conn.execute("INSERT INTO t VALUES (2)")
                assert conn.in_transaction is False
                assert conn.execute("SELECT v FROM t").fetchall() == [(2,)]

            # Duck-typed connection subclass writable attribute forwarding.
            class _CustomConn:
                def __init__(self) -> None:
                    self.custom_flag = "init"

                def cursor(self) -> Any:
                    return None

            wrapped = detectors_sota.SqlRowShuffler(seed=7).wrap_connection(_CustomConn())
            wrapped.custom_flag = "updated"
            assert wrapped._conn.custom_flag == "updated"  # type: ignore[attr-defined]
            assert wrapped.custom_flag == "updated"
        finally:
            conn.close()


# ---------------------------------------------------------------------------
# AG-PY-11: SQLite shuffled cursor invalidates buffer on close / conn.close
# ---------------------------------------------------------------------------


def test_ag_py_11_sqlite_shuffled_cursor_enforces_close_and_connection_close() -> None:
    patch.install_patches()
    with sota_context(sql_row_shuffle=True, seed=7):
        conn = sqlite3.connect(":memory:")
        try:
            conn.execute("CREATE TABLE items (id INT)")
            conn.executemany("INSERT INTO items VALUES (?)", [(1,), (2,), (3,)])

            cur = conn.execute("SELECT id FROM items")
            assert cur.fetchone() is not None
            cur.close()
            assert cur._buffered_rows is None  # type: ignore[attr-defined]

            with pytest.raises(sqlite3.ProgrammingError):
                cur.fetchone()
            with pytest.raises(sqlite3.ProgrammingError):
                cur.fetchmany(1)
            with pytest.raises(sqlite3.ProgrammingError):
                cur.fetchmany(0)
            with pytest.raises(sqlite3.ProgrammingError):
                cur.fetchall()
            with pytest.raises(sqlite3.ProgrammingError):
                iter(cur)
            with pytest.raises(sqlite3.ProgrammingError):
                next(cur)

            cur2 = conn.execute("SELECT id FROM items")
            assert cur2.fetchone() is not None
            conn.close()

            with pytest.raises(sqlite3.ProgrammingError):
                cur2.fetchone()
            with pytest.raises(sqlite3.ProgrammingError):
                cur2.fetchmany(1)
            with pytest.raises(sqlite3.ProgrammingError):
                cur2.fetchall()
            with pytest.raises(sqlite3.ProgrammingError):
                iter(cur2)
            with pytest.raises(sqlite3.ProgrammingError):
                next(cur2)
        finally:
            try:
                conn.close()
            except Exception:
                pass


# ---------------------------------------------------------------------------
# AG-PY-12: Lock-cycle detector excludes acquire(timeout=0)
# ---------------------------------------------------------------------------


def test_ag_py_12_lock_cycle_detector_excludes_zero_timeout_acquire(tmp_path: Path) -> None:
    def _run_zero_timeout_program() -> None:
        lock_a = threading.Lock()
        lock_b = threading.Lock()
        locked_b = threading.Event()
        phase1 = threading.Event()

        def _worker() -> None:
            with lock_b:
                locked_b.set()
                phase1.wait()
                with lock_a:
                    pass

        t = threading.Thread(target=_worker)
        t.start()
        locked_b.wait()
        with lock_a:
            # Nonblocking zero-timeout try-acquire cannot deadlock -> no lock-order edge.
            assert lock_b.acquire(timeout=0) is False
            assert lock_b.acquire(True, 0.0) is False
        phase1.set()
        t.join()

    run_dir_zero = tmp_path / "ag12_zero"
    res_zero = _session(run_dir_zero, detect_lock_cycles=True).run(_run_zero_timeout_program)
    assert res_zero.status == "pass", res_zero.failure
    cycles_zero = [ev for ev in _read_events(run_dir_zero) if ev.get("op") == "diag.lock_cycle"]
    assert cycles_zero == []

    def _run_positive_timeout_program() -> None:
        lock_a = threading.Lock()
        lock_b = threading.Lock()
        locked_b = threading.Event()
        phase1 = threading.Event()

        def _worker() -> None:
            with lock_b:
                locked_b.set()
                phase1.wait()
                with lock_a:
                    pass

        t = threading.Thread(target=_worker)
        t.start()
        locked_b.wait()
        with lock_a:
            assert lock_b.acquire(timeout=0.001) is False
        phase1.set()
        t.join()

    run_dir_pos = tmp_path / "ag12_pos"
    res_pos = _session(run_dir_pos, detect_lock_cycles=True).run(_run_positive_timeout_program)
    assert res_pos.status == "pass", res_pos.failure
    cycles_pos = [ev for ev in _read_events(run_dir_pos) if ev.get("op") == "diag.lock_cycle"]
    assert len(cycles_pos) >= 1


# ---------------------------------------------------------------------------
# AG-PY-13: fork_server handles invalid UTF-8 request lines without crashing
# ---------------------------------------------------------------------------


def test_ag_py_13_fork_server_survives_invalid_utf8_request_line(tmp_path: Path) -> None:
    r_fd, w_fd = os.pipe()
    out_stream = io.StringIO()
    with os.fdopen(r_fd, "r", encoding="utf-8") as in_stream:
        with os.fdopen(w_fd, "wb") as raw_writer:
            raw_writer.write(b"\xff\xfe\x80\n")
            raw_writer.write(b'{"op":"ping","bad":"\xff"}\n')
            raw_writer.write(b'{"op":"ping"}\n')
            raw_writer.write(b'{"op":"shutdown"}\n')
            raw_writer.flush()
        rc = fork_server.serve(
            stdin=in_stream,
            stdout=out_stream,
            project_root=tmp_path,
            allow_fork=False,
        )
    assert rc == 0
    resps = [json.loads(line) for line in out_stream.getvalue().splitlines() if line.strip()]
    assert len(resps) == 4
    assert resps[0]["ok"] is False and "UTF-8" in resps[0]["error"]
    assert resps[1]["ok"] is False and "UTF-8" in resps[1]["error"]
    assert resps[2]["ok"] is True and resps[2]["type"] == "pong"
    assert resps[3]["ok"] is True and resps[3]["type"] == "shutdown"
