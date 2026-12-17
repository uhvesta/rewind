"""Regression tests for Wave AH Carbon Python findings AH-PY-01 through AH-PY-12."""

from __future__ import annotations

import asyncio
import concurrent.futures
import errno
import gc
import json
import os
import queue
import select
import selectors
import socket
import sqlite3
import subprocess
import sys
import textwrap
import threading
import time
import types
import weakref
from pathlib import Path
from typing import Any

import pytest

from rewindpy import _orig, detectors_sota, fork_server, patch, runtime, scheduler, worker
from rewindpy.capsule_v2 import WireDirection, WireFrame, WireProtocol
from rewindpy.detectors_sota import (
    SotaRuntimeConfig,
    SqlRowShuffler,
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


def _subprocess_env(extra: dict[str, str] | None = None) -> dict[str, str]:
    env = dict(os.environ)
    env["PYTHONPATH"] = os.pathsep.join(p for p in (SRC_ROOT, env.get("PYTHONPATH")) if p)
    env["PYTEST_DISABLE_PLUGIN_AUTOLOAD"] = "1"
    env.pop("PYTEST_ADDOPTS", None)
    if extra:
        env.update(extra)
    return env


# ---------------------------------------------------------------------------
# AH-PY-01: Cooperative pipe/FIFO os.read & os.write + rebind skip invariant
# ---------------------------------------------------------------------------


@pytest.mark.skipif(os.name != "posix", reason="POSIX pipes and FIFOs required")
def test_ah_py_01_cooperative_pipe_and_fifo_io(tmp_path: Path) -> None:
    # 1. Large pipe write (> OS pipe buffer) + blocking read across managed threads never deadlocks.
    payload = b"PIPE_DATA_" * 30_000  # 300 KB > 64 KB POSIX pipe buffer
    for strategy, seed in (("pct", 1), ("pct", 2), ("random", 3)):
        received = bytearray()

        def _pipe_prog() -> None:
            r_fd, w_fd = os.pipe()
            assert os.get_blocking(r_fd) is True
            assert os.get_blocking(w_fd) is True

            def _writer() -> None:
                try:
                    written = os.write(w_fd, payload)
                    assert written == len(payload)
                    assert os.get_blocking(w_fd) is True
                finally:
                    os.close(w_fd)

            def _reader() -> None:
                try:
                    while True:
                        chunk = os.read(r_fd, 8192)
                        assert os.get_blocking(r_fd) is True
                        if not chunk:
                            break
                        received.extend(chunk)
                finally:
                    os.close(r_fd)

            # Start reader and writer in opposing schedule orders across seeds.
            t_w = threading.Thread(target=_writer)
            t_r = threading.Thread(target=_reader)
            t_r.start()
            t_w.start()
            t_w.join()
            t_r.join()

        res = _session(tmp_path / f"pipe_{strategy}_{seed}", strategy=strategy, seed=seed).run(_pipe_prog)
        assert res.status == "pass", (strategy, seed, res.failure)
        assert bytes(received) == payload

    # 2. Named FIFO cooperative read + EOF and nonblocking preservation.
    fifo_path = tmp_path / "test.fifo"
    os.mkfifo(fifo_path)
    fifo_seen: list[bytes] = []

    def _fifo_prog() -> None:
        nonlocal fifo_seen
        r_fd = os.open(fifo_path, os.O_RDONLY | os.O_NONBLOCK)
        w_fd = os.open(fifo_path, os.O_WRONLY)
        try:
            # Non-blocking fd keeps immediate BlockingIOError and flag state.
            assert os.get_blocking(r_fd) is False
            with pytest.raises(BlockingIOError):
                os.read(r_fd, 16)
            assert os.get_blocking(r_fd) is False

            # Restore blocking mode on reader for cooperative wait + EOF.
            os.set_blocking(r_fd, True)
            assert os.get_blocking(r_fd) is True

            def _fifo_writer() -> None:
                time.sleep(0.01)
                assert os.write(w_fd, b"hello-fifo") == 10
                os.close(w_fd)

            t = threading.Thread(target=_fifo_writer)
            t.start()
            try:
                fifo_seen.append(os.read(r_fd, 64))
                fifo_seen.append(os.read(r_fd, 64))
            finally:
                t.join()
        finally:
            os.close(r_fd)

    res_fifo = _session(tmp_path / "fifo_run", seed=7).run(_fifo_prog)
    assert res_fifo.status == "pass", res_fifo.failure
    assert fifo_seen == [b"hello-fifo", b""]

    # 3. Nonblocking pipe preserves partial write + BlockingIOError and fd flags;
    #    mid-write BrokenPipeError after >0 bytes written returns the partial count.
    partial_results: list[int] = []

    def _partial_prog() -> None:
        r_fd, w_fd = os.pipe()
        os.set_blocking(w_fd, False)
        try:
            n = os.write(w_fd, b"Z" * 300_000)
            assert 0 < n < 300_000
            assert os.get_blocking(w_fd) is False
            with pytest.raises(BlockingIOError):
                os.write(w_fd, b"Z" * 4096)
        finally:
            os.close(r_fd)
            os.close(w_fd)

        r2, w2 = os.pipe()
        reader_closed = threading.Event()

        def _early_close_reader() -> None:
            chunk = os.read(r2, 4096)
            assert len(chunk) > 0
            os.close(r2)
            reader_closed.set()

        t = threading.Thread(target=_early_close_reader)
        t.start()
        try:
            n2 = os.write(w2, b"P" * 300_000)
            partial_results.append(n2)
            assert 0 < n2 < 300_000
            reader_closed.wait()
            with pytest.raises(BrokenPipeError):
                os.write(w2, b"after-close")
        finally:
            t.join()
            os.close(w2)

    res_partial = _session(tmp_path / "partial_run", seed=5).run(_partial_prog)
    assert res_partial.status == "pass", res_partial.failure
    assert len(partial_results) == 1 and partial_results[0] > 0


def test_ah_py_01_rebind_skips_orig_and_real_prefixes() -> None:
    mod_name = "_rewind_test_rebind_skip_mod"
    mod = types.ModuleType(mod_name)
    mod.__dict__["os_read_alias"] = _orig.orig_os_read
    mod.__dict__["orig_os_read"] = _orig.orig_os_read
    mod.__dict__["_orig_os_read"] = _orig.orig_os_read
    mod.__dict__["real_os_read"] = _orig.orig_os_read
    mod.__dict__["_real_os_read"] = _orig.orig_os_read
    sys.modules[mod_name] = mod
    try:
        patch.install_patches()
        assert mod.__dict__["os_read_alias"] is patch._patched_os_read
        assert mod.__dict__["orig_os_read"] is _orig.orig_os_read
        assert mod.__dict__["_orig_os_read"] is _orig.orig_os_read
        assert mod.__dict__["real_os_read"] is _orig.orig_os_read
        assert mod.__dict__["_real_os_read"] is _orig.orig_os_read
    finally:
        patch.uninstall_patches()
        sys.modules.pop(mod_name, None)


# ---------------------------------------------------------------------------
# AH-PY-02: RawEvent.wait() generation semantics & RewindEvent fallback sync
# ---------------------------------------------------------------------------


def test_ah_py_02_raw_event_set_then_clear_wakes_waiters_and_fallback_sync() -> None:
    ev = _orig.RawEvent()
    in_wait = _orig.RawEvent()
    cleared_before_wake = _orig.RawEvent()
    orig_cond = ev._cond

    class _RaceCondProxy:
        def __init__(self, inner: Any) -> None:
            self._inner = inner

        def __enter__(self) -> Any:
            return self._inner.__enter__()

        def __exit__(self, *args: Any) -> Any:
            return self._inner.__exit__(*args)

        def notify_all(self) -> None:
            self._inner.notify_all()

        def wait(self, timeout: float | None = None) -> bool:
            in_wait.set()
            res = self._inner.wait(timeout)
            # Wait until main thread called clear() before RawEvent.wait() re-checks state.
            cleared_before_wake.wait(timeout=2.0)
            return res

    ev._cond = _RaceCondProxy(orig_cond)
    results: list[bool] = []

    def _waiter() -> None:
        results.append(ev.wait(timeout=2.0))

    t = _orig.orig_Thread(target=_waiter)
    t.start()
    assert in_wait.wait(timeout=2.0)
    ev.set()
    ev.clear()
    assert ev.is_set() is False
    cleared_before_wake.set()
    t.join(timeout=2.0)
    assert not t.is_alive()
    assert results == [True]

    # Wait after clear() must time out as False instead of reusing stale generation.
    assert ev.wait(timeout=0.01) is False

    # RewindEvent fallback concurrent wait + set + clear must never drop notifications.
    patch.uninstall_patches()
    for _ in range(25):
        rev = patch.RewindEvent()
        ready = _orig.RawEvent()
        got: list[bool] = []

        def _rev_waiter() -> None:
            ready.set()
            got.append(rev.wait(timeout=2.0))

        wt = _orig.orig_Thread(target=_rev_waiter)
        wt.start()
        assert ready.wait(timeout=2.0)
        _orig.orig_sleep(0.001)
        rev.set()
        rev.clear()
        wt.join(timeout=2.0)
        assert got == [True]


# ---------------------------------------------------------------------------
# AH-PY-03: Replay endpoint identity before first recv/send in select
# ---------------------------------------------------------------------------


def test_ah_py_03_select_sees_virtual_readiness_before_recv_send(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    def _forbid(*_a: Any, **_kw: Any) -> Any:
        raise AssertionError("live OS network I/O forbidden during net_replay")

    real_connect = _orig.orig_socket_connect
    monkeypatch.setattr(_orig, "orig_socket_connect", _forbid)
    monkeypatch.setattr(patch, "_ORIG_SOCKET_SEND", _forbid)
    monkeypatch.setattr(patch, "_ORIG_SOCKET_SENDALL", _forbid)
    monkeypatch.setattr(_orig, "orig_socket_recv", _forbid)

    frames = [
        WireFrame(
            conn_id=1,
            protocol=WireProtocol.TCP,
            direction=WireDirection.INBOUND,
            seq=0,
            payload_bytes=b"FIRST",
        ),
    ]
    patch.install_patches()

    # 1. socketpair created inside sota_context: select([a]) before recv/send returns [a].
    with sota_context(net_replay=True, net_replay_frames=frames):
        a, b = socket.socketpair()
        try:
            r, w, x = select.select([a], [], [], 0)
            assert r == [a] and w == [] and x == []
            assert a.recv(16) == b"FIRST"
        finally:
            a.close()
            b.close()

    # 2. select([b]) (second endpoint touched first) and fileno() int target + DefaultSelector.
    with sota_context(net_replay=True, net_replay_frames=frames):
        a, b = socket.socketpair()
        sel = selectors.DefaultSelector()
        try:
            r_fd, _, _ = select.select([b.fileno()], [], [], 0)
            assert r_fd == [b.fileno()]
            sel.register(b, selectors.EVENT_READ, data="b")
            evs = sel.select(0)
            assert [(k.data, ev) for k, ev in evs] == [("b", selectors.EVENT_READ)]
            assert b.recv(16) == b"FIRST"
        finally:
            sel.close()
            a.close()
            b.close()

    # 3. socketpair created BEFORE sota_context (even with peer closed) still resolves virtually.
    pre_a, pre_b = socket.socketpair()
    pre_b.close()
    try:
        with sota_context(net_replay=True, net_replay_frames=frames):
            r, _, _ = select.select([pre_a], [], [], 0)
            assert r == [pre_a]
            assert pre_a.recv(16) == b"FIRST"
    finally:
        pre_a.close()

    # 4. accept() establishes replay endpoint identity before first recv/send.
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    cli_real = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    try:
        srv.bind(("127.0.0.1", 0))
        srv.listen(1)
        with sota_context(net_replay=True, net_replay_frames=frames):
            # Listening socket stays real (not virtualized) both before and after incoming connect.
            assert select.select([srv], [], [], 0) == ([], [], [])
            real_connect(cli_real, srv.getsockname())
            assert select.select([srv], [], [], 0.2) == ([srv], [], [])
            conn, _addr = srv.accept()
            try:
                assert select.select([conn], [], [], 0) == ([conn], [], [])
                assert conn.recv(16) == b"FIRST"
            finally:
                conn.close()
    finally:
        cli_real.close()
        srv.close()


# ---------------------------------------------------------------------------
# AH-PY-04: Identity-validated weakref socket tracking & guarded finalizer
# ---------------------------------------------------------------------------


def test_ah_py_04_weakref_validated_socket_tracking_avoids_id_reuse() -> None:
    class _SockObj:
        pass

    ctrl = WireFrameNetController()
    s1 = _SockObj()
    s1_id = id(s1)
    cid1 = ctrl.get_or_assign_conn_id(s1)
    assert cid1 == 1
    old_ref = ctrl._sock_refs[s1_id]

    # Simulate s1 being GC'd without close(), then s2 reusing s1's memory address
    # before s1's weakref finalizer callback runs.
    fake_dead_ref = weakref.ref(_SockObj())
    gc.collect()
    assert fake_dead_ref() is None

    s2 = _SockObj()
    # Force s1's slot to hold a dead weakref for the same sock_key as s2.
    s2_key = id(s2)
    with ctrl._lock:
        ctrl._sock_refs[s2_key] = fake_dead_ref
        ctrl._conn_id_by_sock[s2_key] = 99
        ctrl._closed_socks[s2_key] = fake_dead_ref

    assert ctrl.is_closed_virtual_socket(s2) is False
    cid2 = ctrl.get_or_assign_conn_id(s2)
    assert cid2 == 2

    # Delayed finalizer for old_ref / fake_dead_ref must NOT delete s2's new mapping.
    ctrl._on_sock_finalized(s2_key, fake_dead_ref)
    assert ctrl.get_or_assign_conn_id(s2) == 2

    # Real GC address reuse test with actual sockets too.
    frames = [
        WireFrame(conn_id=1, protocol=WireProtocol.TCP, direction=WireDirection.INBOUND, seq=0, payload_bytes=b"A"),
        WireFrame(conn_id=2, protocol=WireProtocol.TCP, direction=WireDirection.INBOUND, seq=0, payload_bytes=b"B"),
    ]
    ctrl.load_replay_frames(frames)
    sock_a = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    id_a = id(sock_a)
    assert ctrl.replay_connect(sock_a, ("127.0.0.1", 1)) == 1
    ctrl.close_virtual_socket(sock_a)
    _orig.orig_socket_close(sock_a)
    del sock_a
    gc.collect()

    reused: Any = None
    allocated: list[Any] = []
    try:
        for _ in range(256):
            cand = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            allocated.append(cand)
            if id(cand) == id_a:
                reused = cand
                break
        if reused is not None:
            assert ctrl.is_closed_virtual_socket(reused) is False
            assert ctrl.replay_connect(reused, ("127.0.0.1", 2)) == 2
    finally:
        for s in allocated:
            _orig.orig_socket_close(s)
        ctrl.clear()


# ---------------------------------------------------------------------------
# AH-PY-05: Intermediate fixture teardown errors stay out of call-phase xfail
# ---------------------------------------------------------------------------


def test_ah_py_05_intermediate_fixture_teardown_does_not_mask_strict_xfail(tmp_path: Path) -> None:
    test_file = tmp_path / "test_xfail_teardown.py"
    test_file.write_text(
        textwrap.dedent(
            """
            import pytest

            @pytest.fixture
            def boom_teardown():
                yield
                raise ValueError("teardown boom")

            @pytest.mark.xfail(raises=ValueError, strict=True)
            def test_strict_xfail_teardown_error(boom_teardown):
                pass
            """
        ).lstrip("\n"),
        encoding="utf-8",
    )
    proc_strict = subprocess.run(
        [
            sys.executable,
            "-m",
            "pytest",
            "-v",
            "-p",
            "rewindpy.pytest_plugin",
            "--rewind",
            "--rewind-seeds=2",
            str(test_file),
        ],
        cwd=tmp_path,
        env=_subprocess_env(),
        capture_output=True,
        text=True,
        timeout=30,
    )
    out = proc_strict.stdout + proc_strict.stderr
    assert proc_strict.returncode == 1, out
    assert "[XPASS(strict)]" in out, out

    # Normal non-xfail test with intermediate fixture teardown error fails in teardown, not call.
    normal_file = tmp_path / "test_normal_teardown.py"
    normal_file.write_text(
        textwrap.dedent(
            """
            import pytest

            @pytest.fixture
            def boom_teardown():
                yield
                raise ValueError("teardown boom")

            def test_normal_passes_call_fails_teardown(boom_teardown):
                assert True
            """
        ).lstrip("\n"),
        encoding="utf-8",
    )
    proc_normal = subprocess.run(
        [
            sys.executable,
            "-m",
            "pytest",
            "-v",
            "-p",
            "rewindpy.pytest_plugin",
            "--rewind",
            "--rewind-seeds=2",
            str(normal_file),
        ],
        cwd=tmp_path,
        env=_subprocess_env(),
        capture_output=True,
        text=True,
        timeout=30,
    )
    out_normal = proc_normal.stdout + proc_normal.stderr
    assert proc_normal.returncode == 1, out_normal
    assert "ERROR at teardown of test_normal_passes_call_fails_teardown" in out_normal, out_normal

    # Body raising expected ValueError still XFAILs cleanly.
    body_xfail = tmp_path / "test_body_xfail.py"
    body_xfail.write_text(
        textwrap.dedent(
            """
            import pytest

            @pytest.fixture
            def ok_fx():
                yield

            @pytest.mark.xfail(raises=ValueError, strict=True)
            def test_body_raises(ok_fx):
                raise ValueError("expected body failure")
            """
        ).lstrip("\n"),
        encoding="utf-8",
    )
    proc_body = subprocess.run(
        [
            sys.executable,
            "-m",
            "pytest",
            "-v",
            "-p",
            "rewindpy.pytest_plugin",
            "--rewind",
            "--rewind-seeds=2",
            str(body_xfail),
        ],
        cwd=tmp_path,
        env=_subprocess_env(),
        capture_output=True,
        text=True,
        timeout=30,
    )
    out_body = proc_body.stdout + proc_body.stderr
    assert proc_body.returncode == 0, out_body
    assert "1 xfailed" in out_body, out_body

    # Non-strict xfail still reports XPASS for the call phase instead of swallowing teardown ValueError.
    nonstrict_file = tmp_path / "test_nonstrict_xfail.py"
    nonstrict_file.write_text(
        textwrap.dedent(
            """
            import pytest

            @pytest.fixture
            def boom_teardown():
                yield
                raise ValueError("teardown boom")

            @pytest.mark.xfail(raises=ValueError, strict=False)
            def test_nonstrict_teardown_error(boom_teardown):
                pass
            """
        ).lstrip("\n"),
        encoding="utf-8",
    )
    proc_ns = subprocess.run(
        [
            sys.executable,
            "-m",
            "pytest",
            "-v",
            "-p",
            "rewindpy.pytest_plugin",
            "--rewind",
            "--rewind-seeds=2",
            str(nonstrict_file),
        ],
        cwd=tmp_path,
        env=_subprocess_env(),
        capture_output=True,
        text=True,
        timeout=30,
    )
    out_ns = proc_ns.stdout + proc_ns.stderr
    assert proc_ns.returncode == 0, out_ns
    assert "XPASS" in out_ns, out_ns


# ---------------------------------------------------------------------------
# AH-PY-06: Barrier action vector clock happens-before
# ---------------------------------------------------------------------------


class _Box:
    def __init__(self, val: int = 0) -> None:
        self.val = val


def test_ah_py_06_barrier_action_vector_clock_hb(tmp_path: Path) -> None:
    for seed in (1, 2, 3, 4):
        run_dir = tmp_path / f"barrier_hb_{seed}"
        observed: dict[str, int] = {}

        def _prog() -> None:
            pre_box = _Box(0)
            action_box = _Box(0)

            def _action() -> None:
                observed["from_pre"] = pre_box.val
                action_box.val = 42

            barrier = threading.Barrier(2, action=_action)

            def _worker1() -> None:
                pre_box.val = 11
                barrier.wait()
                observed["w1_after"] = action_box.val

            def _worker2() -> None:
                # Delay slightly on some seeds so worker1 arrives first and waits,
                # forcing worker2 to be the final participant running _action().
                time.sleep(0.005)
                barrier.wait()
                observed["w2_after"] = action_box.val

            t1 = threading.Thread(target=_worker1)
            t2 = threading.Thread(target=_worker2)
            t1.start()
            t2.start()
            t1.join()
            t2.join()

        res = _session(run_dir, seed=seed, detect_races=True).run(_prog)
        assert res.status == "pass", res.failure
        assert observed == {"from_pre": 11, "w1_after": 42, "w2_after": 42}
        race_events = [e for e in _read_events(run_dir) if e.get("op") == "diag.data_race"]
        assert race_events == [], race_events


# ---------------------------------------------------------------------------
# AH-PY-07: Queue HB vector clocks tagged with _session_gen
# ---------------------------------------------------------------------------


def test_ah_py_07_queue_hb_does_not_leak_across_sessions(tmp_path: Path) -> None:
    # Module/fixture-scoped queues surviving across scheduler sessions.
    persistent_q: queue.Queue[str] = queue.Queue()
    persistent_async_q: asyncio.Queue[str] = asyncio.Queue()

    # Session 1 puts items from T1 (higher T1 vector clock) without draining them.
    def _sess1_prog() -> None:
        def _t1() -> None:
            for _ in range(5):
                threading.Lock().acquire()
            persistent_q.put("stale_sync")

        t = threading.Thread(target=_t1)
        t.start()
        t.join()

        async def _amain() -> None:
            persistent_async_q.put_nowait("stale_async")

        asyncio.run(_amain())

    res1 = _session(tmp_path / "q_s1", seed=1, detect_races=True).run(_sess1_prog)
    assert res1.status == "pass", res1.failure

    # Session 2 pops stale items from Session 1. The stale Session-1 clocks MUST NOT
    # be merged into Session 2's T0 clock to mask a genuine data race with Session 2's T1.
    def _sess2_prog() -> None:
        assert persistent_q.get_nowait() == "stale_sync"
        assert persistent_async_q.get_nowait() == "stale_async"
        shared = _Box(0)

        def _racer() -> None:
            shared.val = 99

        t = threading.Thread(target=_racer)
        t.start()
        _ = shared.val
        t.join()

    run_dir2 = tmp_path / "q_s2"
    res2 = _session(run_dir2, seed=1, detect_races=True).run(_sess2_prog)
    assert res2.status == "pass", res2.failure
    races2 = [e for e in _read_events(run_dir2) if e.get("op") == "diag.data_race"]
    assert races2, "stale Session-1 queue clock masked real Session-2 data race"


# ---------------------------------------------------------------------------
# AH-PY-08: Unhashable asyncio.PriorityQueue subclass does not raise TypeError
# ---------------------------------------------------------------------------


def test_ah_py_08_unhashable_asyncio_priority_queue_subclass(tmp_path: Path) -> None:
    class UnhashablePQ(asyncio.PriorityQueue):
        def __eq__(self, other: object) -> bool:
            return self is other

    observed: list[Any] = []

    def _prog() -> None:
        async def _main() -> None:
            pq = UnhashablePQ()
            with pytest.raises(TypeError, match="unhashable"):
                hash(pq)
            pq.put_nowait((2, "two"))
            pq.put_nowait((1, "one"))
            observed.append(await pq.get())
            observed.append(pq.get_nowait())

        asyncio.run(_main())

    res = _session(tmp_path / "unhashable_pq", seed=1, detect_races=True).run(_prog)
    assert res.status == "pass", res.failure
    assert observed == [(1, "one"), (2, "two")]
    assert patch._TRACKED_PRIO_HB_QUEUES == {}


# ---------------------------------------------------------------------------
# AH-PY-09: InterpreterPoolExecutor excluded from run_in_executor closure wrapping
# ---------------------------------------------------------------------------


def _shareable_add_one(x: int) -> int:
    return x + 1


def test_ah_py_09_interpreter_pool_executor_not_wrapped(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    real_interp = getattr(concurrent.futures, "InterpreterPoolExecutor", None)
    submitted_funcs: list[Any] = []

    class _FakeInterpreterPoolExecutor(concurrent.futures.Executor):
        def submit(self, fn: Any, /, *args: Any, **kwargs: Any) -> concurrent.futures.Future[Any]:
            submitted_funcs.append(fn)
            if getattr(fn, "__closure__", None):
                raise RuntimeError("NotShareableError: closure cannot cross interpreter boundary")
            fut: concurrent.futures.Future[Any] = concurrent.futures.Future()
            fut.set_result(fn(*args, **kwargs))
            return fut

    with monkeypatch.context() as m:
        m.setattr(
            concurrent.futures,
            "InterpreterPoolExecutor",
            _FakeInterpreterPoolExecutor,
            raising=False,
        )

        results: list[int] = []

        def _prog() -> None:
            async def _main() -> None:
                loop = asyncio.get_running_loop()
                with _FakeInterpreterPoolExecutor() as ex:
                    results.append(await loop.run_in_executor(ex, _shareable_add_one, 41))

            asyncio.run(_main())

        res = _session(tmp_path / "interp_exec", seed=1, detect_races=True).run(_prog)
        assert res.status == "pass", res.failure
        assert results == [42]
        assert submitted_funcs == [_shareable_add_one]

    # Also exercise real InterpreterPoolExecutor when running on Python 3.14+.
    if isinstance(real_interp, type):
        real_results: list[int] = []

        def _real_prog() -> None:
            async def _main() -> None:
                loop = asyncio.get_running_loop()
                with real_interp(max_workers=1) as ex:
                    real_results.append(await loop.run_in_executor(ex, _shareable_add_one, 9))

            asyncio.run(_main())

        res_real = _session(tmp_path / "real_interp_exec", seed=1, detect_races=True).run(_real_prog)
        assert res_real.status == "pass", res_real.failure
        assert real_results == [10]


# ---------------------------------------------------------------------------
# AH-PY-10: _execute_forked does not reap unrelated embedding child processes
# ---------------------------------------------------------------------------


@pytest.mark.skipif(os.name != "posix" or not hasattr(os, "fork"), reason="requires POSIX os.fork")
def test_ah_py_10_execute_forked_does_not_reap_unrelated_children(tmp_path: Path) -> None:
    target_mod = tmp_path / "tgt_ah10.py"
    target_mod.write_text("def test_ok():\n    assert True\n", encoding="utf-8")

    run_dir = tmp_path / "fork_run"
    cfg_path, cfg, extra_env = fork_server._parse_run_request(
        {
            "config": {
                "runId": "ah10",
                "runDir": str(run_dir),
                "mode": "run",
                "strategy": "pct",
                "seed": 1,
                "target": f"{target_mod}::test_ok",
                "targetKind": "pytest",
                "projectRoot": str(tmp_path),
            }
        }
    )

    # Spawn an unrelated child that exits immediately (becomes a zombie awaiting its own owner).
    unrelated_pid = os.fork()
    if unrelated_pid == 0:
        os._exit(7)

    try:
        # Wait until unrelated_pid has exited into zombie state before _execute_forked runs.
        deadline = time.monotonic() + 5.0
        while time.monotonic() < deadline:
            res_info = subprocess.run(
                ["ps", "-o", "stat=", "-p", str(unrelated_pid)],
                capture_output=True,
                text=True,
                check=False,
            )
            if "Z" in res_info.stdout:
                break
            time.sleep(0.01)

        resp = fork_server._execute_forked(cfg, extra_env, sys.stdout, cfg_path=cfg_path)
        assert resp["status"] == "pass", resp

        # Unrelated zombie MUST still belong to us and NOT have been reaped by _execute_forked.
        reaped_pid, status = os.waitpid(unrelated_pid, os.WNOHANG)
        assert reaped_pid == unrelated_pid
        assert os.waitstatus_to_exitcode(status) == 7
        unrelated_pid = -1
    finally:
        if unrelated_pid > 0:
            try:
                os.waitpid(unrelated_pid, 0)
            except ChildProcessError:
                pass


# ---------------------------------------------------------------------------
# AH-PY-11: Zero-length send(b"") / sendall(b"") does not allocate ordinal
# ---------------------------------------------------------------------------


def test_ah_py_11_empty_send_does_not_shift_replay_ordinals(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    patch.install_patches()

    # 1. Record: s1 only does empty send(b"") / sendall(b""); s2 sends b"HELLO" and receives b"WORLD".
    s1_a, s1_b = socket.socketpair()
    s2_cli, s2_srv = socket.socketpair()
    try:
        with sota_context(net_record=True):
            wire = get_active_wire_controller()
            assert s1_a.send(b"") == 0
            assert s1_a.sendall(b"") is None
            assert s2_cli.sendall(b"HELLO") is None
            assert patch._ORIG_SOCKET_SENDALL(s2_srv, b"WORLD", 0) is None
            assert s2_cli.recv(16) == b"WORLD"
            recorded = wire.recorded_frames
            assert [f.conn_id for f in recorded] == [1, 1]
    finally:
        for s in (s1_a, s1_b, s2_cli, s2_srv):
            s.close()

    # 2. Replay: forbid live OS network I/O and verify r1's empty sends do not steal conn_id=1.
    def _forbid(*_a: Any, **_kw: Any) -> Any:
        raise AssertionError("live OS network I/O forbidden during net_replay")

    real_connect = _orig.orig_socket_connect
    monkeypatch.setattr(_orig, "orig_socket_connect", _forbid)
    monkeypatch.setattr(patch, "_ORIG_SOCKET_SEND", _forbid)
    monkeypatch.setattr(patch, "_ORIG_SOCKET_SENDALL", _forbid)
    monkeypatch.setattr(_orig, "orig_socket_recv", _forbid)

    with sota_context(net_replay=True, net_replay_frames=recorded):
        r1 = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        r2 = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        try:
            assert r1.send(b"") == 0
            assert r1.sendall(b"") is None
            assert r2.sendall(b"HELLO") is None
            assert r2.recv(16) == b"WORLD"
        finally:
            r1.close()
            r2.close()


# ---------------------------------------------------------------------------
# AH-PY-12: _ShufflingCursorProxy.__next__() preserves legitimate None rows
# ---------------------------------------------------------------------------


def test_ah_py_12_shuffling_cursor_iter_preserves_none_rows() -> None:
    conn = sqlite3.connect(":memory:")
    try:
        conn.execute("CREATE TABLE items (v INTEGER)")
        conn.executemany("INSERT INTO items VALUES (?)", [(1,), (2,), (3,)])

        shuffler = SqlRowShuffler(seed=7)
        wrapped = shuffler.wrap_connection(conn)
        cur = wrapped.cursor()
        cur.row_factory = lambda _c, row: None if row[0] == 2 else row[0]
        cur.execute("SELECT v FROM items")
        rows = list(cur)
        assert len(rows) == 3
        assert rows.count(None) == 1
        assert sorted(r for r in rows if r is not None) == [1, 3]
    finally:
        conn.close()
