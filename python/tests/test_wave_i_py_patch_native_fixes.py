"""Regression tests for Wave I Carbon Python Patch & Native findings."""

from __future__ import annotations

import gc
import importlib.util
import os
import random
import secrets
import shutil
import socket
import sqlite3
import subprocess
import sys
import sysconfig
import threading
import weakref
from pathlib import Path
from typing import Any

import pytest

from rewindpy import _orig, native_bridge, patch, runtime
from rewindpy.capsule_v2 import (
    SLAB_COUNT,
    SLAB_TAG_SITE_TABLE,
    SLAB_TAG_WIRE_FLAGS,
    CapsuleV2,
    CapsuleV2Recorder,
    WireDirection,
    WireFrame,
    WireProtocol,
    set_active_capsule_recorder,
)
from rewindpy.detectors_sota import (
    AsyncSessionConcurrencyGuard,
    NetReplayDivergenceError,
    SotaRuntimeConfig,
    get_active_wire_controller,
    load_net_replay_frames,
    set_sota_config,
    sota_context,
)
from rewindpy.native_bridge import (
    ACTION_MEM_TRACE,
    FLAG_WRITE,
    KIND_ATTR_WRITE,
    RING_CAPACITY,
    NativeRingBuffer,
)
from rewindpy.runtime import RewindSession
from rewindpy.scheduler import get_active_scheduler


@pytest.fixture(autouse=True)
def _clean_runtime_state():
    was_patched = patch._PATCHED
    patch.uninstall_patches()
    get_active_wire_controller().clear()
    set_active_capsule_recorder(None)
    set_sota_config(SotaRuntimeConfig())
    try:
        yield
    finally:
        set_active_capsule_recorder(None)
        try:
            set_sota_config(SotaRuntimeConfig())
        except Exception:
            pass
        get_active_wire_controller().clear()
        patch.uninstall_patches()
        if was_patched:
            patch.install_patches()


@pytest.fixture(scope="module")
def native_c_module(tmp_path_factory: pytest.TempPathFactory) -> Any:
    if native_bridge._native_mod is not None:
        return native_bridge._native_mod

    repo_root = Path(__file__).resolve().parents[2]
    c_src = repo_root / "python" / "native" / "rewindpy_native.c"
    if not c_src.exists():
        pytest.skip("rewindpy_native.c unavailable inside Bazel sandbox runfiles")

    inc_dir = sysconfig.get_path("include")
    cc = shutil.which("clang") or shutil.which("cc") or shutil.which("gcc")
    if not inc_dir or not Path(inc_dir, "Python.h").exists() or cc is None:
        pytest.skip("C compiler or Python.h headers unavailable")

    out_dir = tmp_path_factory.mktemp("native_ext")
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
# I-PY-05: CapsuleV2 WireFrame.peek binary persistence & MSG_PEEK + recv_into()
# ---------------------------------------------------------------------------


def test_i_py_05_capsule_binary_roundtrip_wire_frame_peek_and_backward_compat() -> None:
    frames_with_peek = [
        WireFrame(
            conn_id=7,
            protocol=WireProtocol.TCP,
            direction=WireDirection.INBOUND,
            seq=0,
            payload_bytes=b"HEL",
            peek=True,
        ),
        WireFrame(
            conn_id=7,
            protocol=WireProtocol.TCP,
            direction=WireDirection.INBOUND,
            seq=1,
            payload_bytes=b"HELLO",
            peek=False,
        ),
    ]
    cap_peek = CapsuleV2(wire_frames=frames_with_peek, site_table={1: "mod:fn"})
    encoded = cap_peek.encode_binary()
    slab_count = int.from_bytes(encoded[12:16], "little")
    assert slab_count == SLAB_COUNT + 2

    decoded = CapsuleV2.decode_binary(encoded)
    assert [f.peek for f in decoded.wire_frames] == [True, False]
    assert [f.payload_bytes for f in decoded.wire_frames] == [b"HEL", b"HELLO"]

    # Without any peek=True frames, legacy 5-slab/6-slab header count is preserved.
    cap_no_peek = CapsuleV2(
        wire_frames=[
            WireFrame(
                conn_id=7,
                protocol=WireProtocol.TCP,
                direction=WireDirection.INBOUND,
                seq=0,
                payload_bytes=b"PLAIN",
                peek=False,
            )
        ]
    )
    legacy_encoded = cap_no_peek.encode_binary()
    assert int.from_bytes(legacy_encoded[12:16], "little") == SLAB_COUNT
    legacy_decoded = CapsuleV2.decode_binary(legacy_encoded)
    assert [f.peek for f in legacy_decoded.wire_frames] == [False]
    assert SLAB_TAG_WIRE_FLAGS == 7
    assert SLAB_TAG_SITE_TABLE == 6


def test_i_py_05_binary_capsule_msg_peek_recv_into_end_to_end(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    recorder = CapsuleV2Recorder()
    cap_path = tmp_path / "peek_replay.capv2"

    patch.install_patches()
    try:
        set_active_capsule_recorder(recorder)
        srv_sock, cli_sock = socket.socketpair()
        try:
            patch._ORIG_SOCKET_SENDALL(srv_sock, b"HELLO", 0)
            with sota_context(net_record=True):
                peek_buf = bytearray(3)
                assert cli_sock.recv_into(peek_buf, 3, socket.MSG_PEEK) == 3
                assert bytes(peek_buf) == b"HEL"

                first = bytearray(3)
                assert cli_sock.recv_into(first, 3) == 3
                assert bytes(first) == b"HEL"

                rest = bytearray(4)
                assert cli_sock.recv_into(rest) == 2
                assert bytes(rest[:2]) == b"LO"
        finally:
            cli_sock.close()
            srv_sock.close()

        capsule = recorder.freeze_on_failure(
            target_id="i-py-05",
            exception_class="AssertionError",
            message="record",
            sample_threads=False,
        )
        assert any(f.peek for f in capsule.wire_frames)
        capsule.write_binary_file(cap_path)
    finally:
        set_active_capsule_recorder(None)
        get_active_wire_controller().clear()

    loaded = load_net_replay_frames(cap_path)
    assert any(f.peek for f in loaded)

    def _forbid(*_a: Any, **_kw: Any) -> Any:
        raise AssertionError("live socket I/O must not run in net_replay")

    monkeypatch.setattr(_orig, "orig_socket_connect", _forbid)
    monkeypatch.setattr(_orig, "orig_socket_recv_into", _forbid)
    monkeypatch.setattr(_orig, "orig_socket_recv", _forbid)

    with sota_context(net_replay=True, net_replay_path=cap_path):
        sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        try:
            sock.connect(("192.0.2.10", 8080))
            peek_buf = bytearray(3)
            assert sock.recv_into(peek_buf, 3, socket.MSG_PEEK) == 3
            assert bytes(peek_buf) == b"HEL"

            part1 = bytearray(3)
            assert sock.recv_into(part1, 3) == 3
            assert bytes(part1) == b"HEL"

            part2 = bytearray(4)
            assert sock.recv_into(part2) == 2
            assert bytes(part2[:2]) == b"LO"

            eof_buf = bytearray(4)
            assert sock.recv_into(eof_buf) == 0
        finally:
            sock.close()


# ---------------------------------------------------------------------------
# I-PY-06: Outbound frame byte completion & close/session validation
# ---------------------------------------------------------------------------


def test_i_py_06_outbound_partial_send_validated_on_close_and_session_end(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    outbound_frames = [
        WireFrame(
            conn_id=1,
            protocol=WireProtocol.TCP,
            direction=WireDirection.OUTBOUND,
            seq=0,
            payload_bytes=b"PING",
        ),
        WireFrame(
            conn_id=1,
            protocol=WireProtocol.TCP,
            direction=WireDirection.OUTBOUND,
            seq=1,
            payload_bytes=b"PONG",
        ),
    ]

    closed_fds: list[int] = []
    real_orig_close = _orig.orig_socket_close

    def _tracking_close(sock_obj: Any) -> Any:
        closed_fds.append(sock_obj.fileno())
        return real_orig_close(sock_obj)

    monkeypatch.setattr(_orig, "orig_socket_close", _tracking_close)

    patch.install_patches()

    # 1. Partial send + socket.close() must detect pending outbound bytes and still close OS FD.
    with sota_context(net_replay=True, net_replay_frames=outbound_frames):
        sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        sock.connect(("198.51.100.1", 9000))
        assert sock.send(b"PI") == 2
        with pytest.raises(NetReplayDivergenceError, match="NGPONG"):
            sock.close()
        assert len(closed_fds) == 1

    # 2. Partial send without socket.close() must fail on sota_context exit.
    with pytest.raises(NetReplayDivergenceError, match="NGPONG"):
        with sota_context(net_replay=True, net_replay_frames=outbound_frames):
            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            sock.connect(("198.51.100.1", 9000))
            assert sock.send(b"PI") == 2

    # 3. Partial / missing outbound send across an entire RewindSession must fail cleanly.
    with pytest.raises(NetReplayDivergenceError):
        with RewindSession(
            run_dir=tmp_path / "sess_i_py_06",
            seed=3,
            net_replay=True,
            net_replay_frames=outbound_frames,
            suppress_exceptions=False,
        ):
            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            sock.connect(("198.51.100.1", 9000))
            sock.send(b"PI")

    # 4. Complete multi-part send across both outbound frames succeeds without divergence.
    with sota_context(net_replay=True, net_replay_frames=outbound_frames):
        sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        sock.connect(("198.51.100.1", 9000))
        assert sock.send(b"PI") == 2
        assert sock.send(b"NG") == 2
        sock.sendall(b"PONG")
        sock.close()

    # 5. Unrelated exception unwinding must not be masked by pending outbound validation.
    with pytest.raises(RuntimeError, match="caller failed"):
        with sota_context(net_replay=True, net_replay_frames=outbound_frames):
            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            sock.connect(("198.51.100.1", 9000))
            try:
                sock.send(b"PI")
                raise RuntimeError("caller failed")
            finally:
                sock.close()


# ---------------------------------------------------------------------------
# I-PY-07: Cooperative socket send() & sendall() polling + timeouts
# ---------------------------------------------------------------------------


def test_i_py_07_cooperative_send_and_sendall_partial_offset_and_timeout(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    yield_calls = 0

    def _counting_yield_wrap(sched_cls_fn: Any) -> Any:
        def _wrapper(self: Any, *args: Any, **kwargs: Any) -> Any:
            nonlocal yield_calls
            yield_calls += 1
            return sched_cls_fn(self, *args, **kwargs)

        return _wrapper

    from rewindpy.scheduler import RewindScheduler

    monkeypatch.setattr(
        RewindScheduler,
        "selector_yield",
        _counting_yield_wrap(RewindScheduler.selector_yield),
    )

    # 1. Partial writes + BlockingIOError on sendall() yield cleanly and never duplicate already-sent prefix.
    with RewindSession(run_dir=tmp_path / "sess_i_py_07_a", seed=11, suppress_exceptions=False):
        s_writer, s_reader = socket.socketpair()
        try:
            orig_send = patch._ORIG_SOCKET_SEND
            write_calls = 0
            saw_zero_timeout_poll = False

            def _mock_backpressure_send(sock_obj: Any, buf: Any, flags: int = 0) -> int:
                nonlocal write_calls, saw_zero_timeout_poll
                if sock_obj is s_writer:
                    write_calls += 1
                    if sock_obj.gettimeout() == 0.0:
                        saw_zero_timeout_poll = True
                    raw = bytes(memoryview(buf).cast("B"))
                    if write_calls == 1:
                        return orig_send(sock_obj, raw[:4], flags)
                    if write_calls == 2:
                        raise BlockingIOError(11, "send buffer full")
                    if write_calls == 3:
                        return orig_send(sock_obj, raw[:3], flags)
                return orig_send(sock_obj, buf, flags)

            monkeypatch.setattr(patch, "_ORIG_SOCKET_SEND", _mock_backpressure_send)

            received = bytearray()

            def _writer() -> None:
                s_writer.settimeout(1.0)
                s_writer.sendall(b"ABCDEFGHIJ")
                assert s_writer.gettimeout() == 1.0

            def _reader() -> None:
                while len(received) < 10:
                    chunk = s_reader.recv(64)
                    if not chunk:
                        break
                    received.extend(chunk)

            t1 = threading.Thread(target=_writer)
            t2 = threading.Thread(target=_reader)
            t1.start()
            t2.start()
            t1.join()
            t2.join()

            assert bytes(received) == b"ABCDEFGHIJ"
            assert saw_zero_timeout_poll
            assert yield_calls >= 1
        finally:
            monkeypatch.setattr(patch, "_ORIG_SOCKET_SEND", orig_send)
            s_writer.close()
            s_reader.close()

    # 2. Cooperative send() & sendall() honor virtual deadlines and preserve non-blocking 0.0 semantics.
    with RewindSession(run_dir=tmp_path / "sess_i_py_07_b", seed=12, suppress_exceptions=False):
        s_w, s_r = socket.socketpair()
        try:
            orig_send = patch._ORIG_SOCKET_SEND

            def _always_full(sock_obj: Any, buf: Any, flags: int = 0) -> int:
                if sock_obj is s_w:
                    raise BlockingIOError(11, "would block")
                return orig_send(sock_obj, buf, flags)

            monkeypatch.setattr(patch, "_ORIG_SOCKET_SEND", _always_full)
            done = threading.Event()
            errors: dict[str, str] = {}

            def _timeout_worker() -> None:
                try:
                    s_w.settimeout(0.0)
                    with pytest.raises(BlockingIOError):
                        s_w.send(b"X")

                    s_w.settimeout(0.01)
                    sched = get_active_scheduler()
                    assert sched is not None
                    t0 = sched.virtual_time_ns
                    with pytest.raises(TimeoutError):
                        s_w.sendall(b"XYZ")
                    assert sched.virtual_time_ns - t0 >= 10_000_000
                    assert s_w.gettimeout() == 0.01

                    t1_ns = sched.virtual_time_ns
                    with pytest.raises(TimeoutError):
                        s_w.send(b"XYZ")
                    assert sched.virtual_time_ns - t1_ns >= 10_000_000
                    assert s_w.gettimeout() == 0.01
                except BaseException as exc:
                    errors["worker"] = repr(exc)
                finally:
                    done.set()

            def _peer() -> None:
                while not done.is_set():
                    threading.Event().wait(0.002)

            t1 = threading.Thread(target=_timeout_worker)
            t2 = threading.Thread(target=_peer)
            t1.start()
            t2.start()
            t1.join()
            t2.join()
            assert errors == {}
        finally:
            monkeypatch.setattr(patch, "_ORIG_SOCKET_SEND", orig_send)
            s_w.close()
            s_r.close()


# ---------------------------------------------------------------------------
# I-PY-10: seed_entropy=True intercepts Random.seed(None), secrets.randbits, SystemRandom
# ---------------------------------------------------------------------------


def test_i_py_10_seed_entropy_determinism_and_clean_uninstall(tmp_path: Path) -> None:
    def _sample_run(tag: str, seed_val: int) -> tuple[Any, ...]:
        with RewindSession(
            run_dir=tmp_path / f"sess_i_py_10_{tag}",
            seed=seed_val,
            seed_entropy=True,
            suppress_exceptions=False,
        ):
            rng = random.Random(1)
            rng.seed(None)
            r_vals = (rng.random(), rng.getrandbits(64))

            s_bits = (secrets.randbits(64), secrets.randbits(128))

            sys_rng = random.SystemRandom()
            sr_vals = (
                sys_rng.random(),
                sys_rng.getrandbits(96),
                sys_rng.randbytes(16),
                sys_rng.randint(1, 10**9),
            )
            return r_vals, s_bits, sr_vals

    out1 = _sample_run("run1", 101)
    out2 = _sample_run("run2", 101)
    out_other = _sample_run("other", 202)
    assert out1 == out2
    assert out1 != out_other

    # Clean restoration on uninstall_patches().
    patch.install_patches()
    assert random.Random.seed is patch._patched_Random_seed
    assert secrets.randbits is patch._rewind_secrets_randbits
    if patch._ORIG_RANDOM_URANDOM is not None:
        assert getattr(random, "_urandom", None) is patch._rewind_os_urandom

    patch.uninstall_patches()
    assert random.Random.seed is patch._ORIG_RANDOM_SEED
    assert secrets.randbits is patch._ORIG_SECRETS_RANDBITS
    if patch._ORIG_RANDOM_URANDOM is not None:
        assert getattr(random, "_urandom", None) is patch._ORIG_RANDOM_URANDOM


# ---------------------------------------------------------------------------
# I-PY-16: Semaphore/BoundedSemaphore committed value + bounded upper limit
# ---------------------------------------------------------------------------


def test_i_py_16_semaphore_persists_committed_value_and_bounded_limit(tmp_path: Path) -> None:
    patch.install_patches()
    sem = threading.Semaphore(2)
    bsem = threading.BoundedSemaphore(2)

    # Session 1 consumes 1 permit from each (committed value = 1).
    with RewindSession(run_dir=tmp_path / "sess_i_py_16_1", seed=1, suppress_exceptions=False):
        assert sem.acquire(blocking=False) is True
        assert bsem.acquire(blocking=False) is True

    # Session 2 must initialize from committed value 1 (NOT initial 2) while keeping bounded max=2.
    with RewindSession(run_dir=tmp_path / "sess_i_py_16_2", seed=2, suppress_exceptions=False):
        assert sem.acquire(blocking=False) is True
        assert sem.acquire(blocking=False) is False
        sem.release()

        # Releasing bsem once restores 1->2; releasing twice must fail at bounded limit 2.
        bsem.release()
        with pytest.raises(ValueError, match="too many times"):
            bsem.release()
        assert bsem.acquire(blocking=False) is True
        assert bsem.acquire(blocking=False) is True
        assert bsem.acquire(blocking=False) is False
        bsem.release()

    # Fallback outside active scheduler also reflects committed value 1 and bounded max 2.
    assert bsem.acquire(blocking=False) is True
    assert bsem.acquire(blocking=False) is False
    bsem.release()
    bsem.release()
    with pytest.raises(ValueError, match="too many times"):
        bsem.release()


# ---------------------------------------------------------------------------
# I-PY-17, I-PY-18, I-PY-19, I-PY-23, I-PY-30: Native C11 & NativeRingBuffer
# ---------------------------------------------------------------------------


def test_i_py_17_18_native_code_bitmap_compat_and_gc_address_reuse(
    native_c_module: Any,
) -> None:
    mod = native_c_module
    mod.clear_all_bitmaps()
    lookup_fast = mod.RewindActionLookup()

    def _compile_code(name: str, tag: int):
        ns: dict[str, Any] = {}
        exec(f"def {name}(x, y):\n    return x + y + {tag}\n", ns)
        fn = ns.pop(name)
        co = fn.__code__
        ns.clear()
        return co

    # Repeatedly allocate, register bitmap, free via GC, and reallocate same-shape code objects
    # so freed+reused addresses are exercised directly (plus rehash purge at > 1024 slots).
    seen_freed_addrs: set[int] = set()
    for idx in range(1, 32):
        co1 = _compile_code("_fn_a", idx)
        addr1 = id(co1)
        bm = bytes([0b01010101] * max(1, (len(co1.co_code) // 8) + 1))
        mod.set_code_bitmap(co1, bm)
        assert mod.lookup_action(co1, 0) == ACTION_MEM_TRACE
        assert lookup_fast(co1, 0) == ACTION_MEM_TRACE

        wr1 = weakref.ref(co1)
        del co1
        gc.collect()
        assert wr1() is None
        seen_freed_addrs.add(addr1)

        co2 = _compile_code("_fn_b", idx + 1000)
        assert mod.lookup_action(co2, 0) == 0
        assert lookup_fast(co2, 0) == 0
        del co2
        gc.collect()

    # Trigger table rehash after stale weakrefs accumulate to verify dead-slot purging.
    for idx in range(100, 1000):
        co_tmp = _compile_code("_fn_rehash", idx)
        mod.set_code_bitmap(co_tmp, b"\x55\x55")
        assert mod.lookup_action(co_tmp, 0) == ACTION_MEM_TRACE
        del co_tmp
    gc.collect()

    co_fresh = _compile_code("_fn_tail", 9999)
    assert mod.lookup_action(co_fresh, 0) == 0
    assert lookup_fast(co_fresh, 0) == 0
    mod.clear_code_bitmap(co_fresh)
    mod.clear_all_bitmaps()


def test_i_py_19_23_30_native_ring_isolation_drain_and_nul_kw_rejection(
    native_c_module: Any, monkeypatch: pytest.MonkeyPatch
) -> None:
    mod = native_c_module

    # I-PY-30: embedded NUL keyword aliases rejected with TypeError on all FASTCALL+KW methods.
    for fn, valid_kwargs, bad_kw in [
        (
            mod.record_mem_event,
            {
                "obj_id": 1,
                "key_hash": 2,
                "tid": 3,
                "step": 4,
                "code_id": 5,
                "offset": 6,
                "kind": KIND_ATTR_WRITE,
                "flags": FLAG_WRITE,
            },
            "flags\x00alias",
        ),
        (mod.drain_events, {"max_events": 1}, "max_events\x00alias"),
        (mod.peek_events, {"limit": 1}, "limit\x00alias"),
        (mod.set_tls_state, {"tid": 1, "step": 2, "in_callback": 0}, "step\x00alias"),
    ]:
        fn(**valid_kwargs)
        bad_kwargs = dict(valid_kwargs)
        bad_kwargs[bad_kw] = 1
        with pytest.raises(TypeError):
            fn(**bad_kwargs)

    # I-PY-23: multi-batch, wrapped, & concurrent drains lose or duplicate zero sequence events.
    mod.reset_ring()
    for i in range(400):
        mod.record_mem_event(1000 + i, i, 1, i, 0x1234, i * 2, KIND_ATTR_WRITE, FLAG_WRITE)

    collected_objs: list[int] = []
    batch = mod.drain_events(max_events=75)
    assert len(batch) == 75
    collected_objs.extend(ev[0] for ev in batch)
    rest = mod.drain_events()
    assert len(rest) == 325
    collected_objs.extend(ev[0] for ev in rest)
    assert collected_objs == list(range(1000, 1400))
    assert mod.drain_events() == []

    # Concurrent multi-thread native record + two-phase drain integrity
    mod.reset_ring()
    drained_chunks: list[list[int]] = [[], []]
    stop_flag = False

    def _producer() -> None:
        for i in range(600):
            mod.record_mem_event(5000 + i, i, 1, i, 0x55, 2, KIND_ATTR_WRITE, FLAG_WRITE)

    def _consumer(slot: int) -> None:
        while not stop_flag:
            evs = mod.drain_events(max_events=17)
            if evs:
                drained_chunks[slot].extend(ev[0] for ev in evs)
        evs = mod.drain_events()
        if evs:
            drained_chunks[slot].extend(ev[0] for ev in evs)

    p = threading.Thread(target=_producer)
    c0 = threading.Thread(target=_consumer, args=(0,))
    c1 = threading.Thread(target=_consumer, args=(1,))
    c0.start()
    c1.start()
    p.start()
    p.join()
    stop_flag = True
    c0.join()
    c1.join()
    remaining = mod.drain_events()
    combined = drained_chunks[0] + drained_chunks[1] + [ev[0] for ev in remaining]
    assert sorted(combined) == list(range(5000, 5600))
    assert len(combined) == 600

    # I-PY-19: NativeRingBuffer resets/isolates across sessions when native module is active.
    monkeypatch.setattr(native_bridge, "_native_mod", mod)
    monkeypatch.setattr(native_bridge, "HAS_NATIVE", True)

    ring1 = NativeRingBuffer(prefer_native=True)
    ring1.record_mem_event(555, 11, 1, 1, 0xAA, 0, KIND_ATTR_WRITE, FLAG_WRITE)
    assert len(ring1.peek_events()) == 1

    ring2 = NativeRingBuffer(prefer_native=True)
    assert ring2.ring_stats() == (0, 0, RING_CAPACITY)
    assert ring2.peek_events() == []
    assert ring2.drain_events() == []

    # Stale handle from session 1 must never observe or contaminate session 2.
    ring2.record_mem_event(777, 22, 2, 3, 0xBB, 4, KIND_ATTR_WRITE, FLAG_WRITE)
    assert ring1.peek_events() == []
    ring1.record_mem_event(999, 33, 9, 9, 0xCC, 8, KIND_ATTR_WRITE, FLAG_WRITE)
    drained2 = ring2.drain_events()
    assert [e.obj_id for e in drained2] == [777]


def test_i_py_19_pure_python_ring_session_isolation_across_sessions() -> None:
    r1 = NativeRingBuffer(prefer_native=False)
    r1.record_mem_event(101, 1, 1, 1, 0x1, 0, KIND_ATTR_WRITE, FLAG_WRITE)
    r2 = NativeRingBuffer(prefer_native=False)
    assert r2.ring_stats() == (0, 0, RING_CAPACITY)
    assert r2.peek_events() == []
    assert r2.drain_events() == []


# ---------------------------------------------------------------------------
# I-PY-21: recv_into() validates buffer before advancing replay state
# ---------------------------------------------------------------------------


def test_i_py_21_recv_into_validates_before_advancing_replay_or_partial_cap() -> None:
    frames = [
        WireFrame(
            conn_id=1,
            protocol=WireProtocol.TCP,
            direction=WireDirection.INBOUND,
            seq=0,
            payload_bytes=b"WXYZ",
        )
    ]
    patch.install_patches()

    with sota_context(net_replay=True, net_replay_frames=frames):
        sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        try:
            sock.connect(("198.51.100.2", 8080))
            with pytest.raises(TypeError):
                sock.recv_into(b"1234")  # readonly
            with pytest.raises((ValueError, BufferError, TypeError)):
                sock.recv_into(memoryview(bytearray(8))[::2])  # non-contiguous
            with pytest.raises(ValueError):
                sock.recv_into(bytearray(4), -1)  # negative nbytes
            with pytest.raises(ValueError):
                sock.recv_into(bytearray(4), 10)  # exceeds buffer capacity
            with pytest.raises(ValueError):
                sock.recv(-1)  # negative bufsize before advancing replay

            # Replay stream must still be intact at byte 0!
            good = bytearray(4)
            assert sock.recv_into(good) == 4
            assert bytes(good) == b"WXYZ"
        finally:
            sock.close()


# ---------------------------------------------------------------------------
# I-PY-22: AsyncSessionConcurrencyGuard per-owner depth map
# ---------------------------------------------------------------------------


def test_i_py_22_async_session_guard_owner_to_depth_mapping() -> None:
    guard = AsyncSessionConcurrencyGuard()
    sess = object()

    assert guard.enter_op(sess, "taskA", "execute") is None
    conflict1 = guard.enter_op(sess, "taskB", "execute")
    assert conflict1 is not None

    # taskA exits; conflicting owner taskB remains registered!
    guard.exit_op(sess, "taskA")

    # Re-entrant call by taskB deepens taskB without removing it on inner exit.
    assert guard.enter_op(sess, "taskB", "scalar") is None
    guard.exit_op(sess, "taskB")

    # taskB is still active at depth 1, so taskC must still be flagged as conflicting!
    conflict2 = guard.enter_op(sess, "taskC", "commit")
    assert conflict2 is not None
    assert "taskB" in conflict2.message or conflict2.details["active_owner_id"] == repr("taskB")

    guard.exit_op(sess, "taskC")
    guard.exit_op(sess, "taskB")

    # Once all active owners exit cleanly, taskD proceeds conflict-free.
    assert guard.enter_op(sess, "taskD", "execute") is None
    guard.exit_op(sess, "taskD")


# ---------------------------------------------------------------------------
# I-PY-25 & I-PY-28: SQLite shuffle proxy arraysize/row_factory & fetchmany(0)
# ---------------------------------------------------------------------------


def test_i_py_25_28_sqlite_proxy_arraysize_row_factory_and_fetchmany_zero() -> None:
    # Probe actual raw sqlite3 behavior on the running Python version.
    raw_conn = sqlite3.connect(":memory:")
    raw_conn.execute("CREATE TABLE t (id INTEGER)")
    raw_conn.executemany("INSERT INTO t (id) VALUES (?)", [(1,), (2,), (3,)])
    raw_initial_zero = raw_conn.execute("SELECT id FROM t").fetchmany(0)
    raw_after_one_cur = raw_conn.execute("SELECT id FROM t")
    raw_after_one_cur.fetchone()
    raw_after_one_zero = raw_after_one_cur.fetchmany(0)
    raw_neg_raises = False
    try:
        raw_conn.execute("SELECT id FROM t").fetchmany(-1)
    except ValueError:
        raw_neg_raises = True
    raw_conn.close()

    patch.install_patches()
    with sota_context(sql_row_shuffle=True, seed=19):
        conn = sqlite3.connect(":memory:")
        conn.execute("CREATE TABLE t (id INTEGER)")
        conn.executemany("INSERT INTO t (id) VALUES (?)", [(1,), (2,), (3,)])

        # I-PY-25: arraysize + row_factory forwarding on cursor proxy.
        cur = conn.execute("SELECT id FROM t")
        assert cur.arraysize == 1
        cur.arraysize = 2
        assert cur.arraysize == 2
        assert cur._cursor.arraysize == 2
        chunk = cur.fetchmany()
        assert len(chunk) == 2

        cur2 = conn.execute("SELECT id FROM t")
        cur2.row_factory = sqlite3.Row
        assert cur2.row_factory is sqlite3.Row
        rows = cur2.fetchall()
        assert all(isinstance(r, sqlite3.Row) for r in rows)
        assert {r["id"] for r in rows} == {1, 2, 3}

        # I-PY-28: fetchmany(0) & arraysize=0 & negative size match running driver semantics.
        c_zero = conn.execute("SELECT id FROM t")
        got_zero = c_zero.fetchmany(0)
        assert len(got_zero) == len(raw_initial_zero)
        assert sorted(r[0] for r in c_zero.fetchall()) == (
            [] if len(got_zero) == 3 else [1, 2, 3]
        )

        c_after_one = conn.execute("SELECT id FROM t")
        c_after_one.fetchone()
        got_after_one = c_after_one.fetchmany(0)
        assert len(got_after_one) == len(raw_after_one_zero)

        c_arr_zero = conn.execute("SELECT id FROM t")
        c_arr_zero.arraysize = 0
        assert len(c_arr_zero.fetchmany()) == len(raw_initial_zero)

        c_neg = conn.execute("SELECT id FROM t")
        if raw_neg_raises:
            with pytest.raises(ValueError):
                c_neg.fetchmany(-1)
        else:
            assert len(c_neg.fetchmany(-1)) == 3
        conn.close()


# ---------------------------------------------------------------------------
# I-PY-29: RewindThread inherits caller daemon status when daemon=None
# ---------------------------------------------------------------------------


def test_i_py_29_rewind_thread_inherits_caller_daemon(tmp_path: Path) -> None:
    patch.install_patches()

    # 1. Standalone outside RewindSession.
    observed: dict[str, bool] = {}

    def _daemon_parent() -> None:
        child_inherit = threading.Thread(target=lambda: None)
        child_explicit = threading.Thread(target=lambda: None, daemon=False)
        observed["standalone_inherit"] = child_inherit.daemon
        observed["standalone_explicit"] = child_explicit.daemon

    parent = threading.Thread(target=_daemon_parent, daemon=True)
    parent.start()
    parent.join()
    assert observed == {"standalone_inherit": True, "standalone_explicit": False}

    # 2. Inside active RewindSession.
    session_observed: dict[str, bool] = {}
    with RewindSession(run_dir=tmp_path / "sess_i_py_29", seed=5, suppress_exceptions=False):

        def _session_daemon_parent() -> None:
            c1 = threading.Thread(target=lambda: None)
            c2 = threading.Thread(target=lambda: None, daemon=False)
            session_observed["session_inherit"] = c1.daemon
            session_observed["session_explicit"] = c2.daemon
            c1.start()
            c2.start()
            c1.join()
            c2.join()

        sp = threading.Thread(target=_session_daemon_parent, daemon=True)
        sp.start()
        sp.join()
    assert session_observed == {"session_inherit": True, "session_explicit": False}
