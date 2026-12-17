"""Regression tests for OSS stress-test fixes (OSS-P0-2, OSS-P0-7, OSS-P0-9a, OSS-P0-9b)."""

from __future__ import annotations

import asyncio
import errno
import json
import os
from pathlib import Path
import socket
import sys
import types
from typing import Any

import pytest

from rewindpy import _orig, bootstrap, patch
from rewindpy.bootstrap import deactivate, get_active_bootstrap
from rewindpy.capsule_v2 import (
    WireDirection,
    WireFrame,
    WireProtocol,
    set_active_capsule_recorder,
)
from rewindpy.detectors_sota import (
    SotaRuntimeConfig,
    get_active_wire_controller,
    set_sota_config,
    sota_context,
)
from rewindpy.manifest import ManifestRecorder
from rewindpy.protocol import (
    EventWriter,
    ProbeOutcome,
    WorkerResult,
    invalidate_probe_outcome,
    open_raw_fd_file,
    read_probe_outcome,
    write_probe_outcome,
    write_worker_result,
)
from rewindpy.runtime import RewindSession

_TESTS_DIR = Path(__file__).resolve().parent


class _SharedBox:
    """User-defined mutable object monitored by RewindMonitor race checks."""

    def __init__(self) -> None:
        self.val = 0


@pytest.fixture(autouse=True)
def _isolate_rewind_state():
    installed = patch._PATCHED
    patch.uninstall_patches()
    set_active_capsule_recorder(None)
    get_active_wire_controller().clear()
    set_sota_config(SotaRuntimeConfig())
    try:
        yield
    finally:
        try:
            if get_active_bootstrap() is not None:
                deactivate()
        finally:
            set_active_capsule_recorder(None)
            get_active_wire_controller().clear()
            set_sota_config(SotaRuntimeConfig())
            patch.uninstall_patches()
            if installed:
                patch.install_patches()


def _session(path: Path, **options: Any) -> RewindSession:
    options.setdefault("suppress_exceptions", False)
    options.setdefault("include_paths", [_TESTS_DIR])
    return RewindSession(run_dir=path, **options)


def _read_events(run_dir: Path) -> list[dict[str, Any]]:
    events_path = run_dir / "events.jsonl"
    if not events_path.is_file():
        return []
    return [
        json.loads(line)
        for line in events_path.read_text(encoding="utf-8").splitlines()
        if line.strip()
    ]


# ---------------------------------------------------------------------------
# 1. OSS-P0-2: F-PY-10 asyncio lockset & HB tracking
# ---------------------------------------------------------------------------


def test_oss_p0_2_asyncio_lock_no_false_positive_race_or_cta(tmp_path: Path) -> None:
    for seed in (0, 1, 2):
        run_dir = tmp_path / f"seed_{seed}"
        data = {"x": 0}
        box = _SharedBox()

        async def _main() -> None:
            lock = asyncio.Lock()

            async def _worker() -> None:
                async with lock:
                    cur = data["x"]
                    await asyncio.sleep(0)
                    data["x"] = cur + 1
                    b = box.val
                    await asyncio.sleep(0)
                    box.val = b + 1

            tasks = [asyncio.create_task(_worker()) for _ in range(3)]
            await asyncio.gather(*tasks)

        res = _session(
            run_dir,
            seed=seed,
            detect_races=True,
            detect_check_then_act=True,
        ).run(_main)
        assert res.status == "pass"
        assert data["x"] == 3
        assert box.val == 3

        events = _read_events(run_dir)
        race_events = [ev for ev in events if ev.get("op") == "diag.data_race"]
        cta_events = [ev for ev in events if ev.get("op") == "diag.check_then_act"]
        assert race_events == []
        assert cta_events == []


def test_oss_p0_2_unlocked_and_partial_lock_asyncio_tasks_emit_race(
    tmp_path: Path,
) -> None:
    # Case A: unlocked concurrent tasks reading & writing shared dict key
    run_a = tmp_path / "case_a_unlocked"
    data_a = {"x": 0}

    async def _main_a() -> None:
        async def _worker() -> None:
            cur = data_a["x"]
            await asyncio.sleep(0)
            data_a["x"] = cur + 1

        await asyncio.gather(
            asyncio.create_task(_worker()),
            asyncio.create_task(_worker()),
        )

    res_a = _session(
        run_a,
        seed=0,
        detect_races=True,
        detect_check_then_act=True,
    ).run(_main_a)
    assert res_a.status == "pass"
    events_a = _read_events(run_a)
    assert any(ev.get("op") == "diag.data_race" for ev in events_a)

    # Case B: check-then-act across lock release and re-acquire
    run_b = tmp_path / "case_b_cta"
    data_b = {"x": 0}

    async def _main_b() -> None:
        lock = asyncio.Lock()

        async def _task1() -> None:
            async with lock:
                cur = data_b["x"]
            await asyncio.sleep(0)
            async with lock:
                data_b["x"] = cur + 1

        async def _task2() -> None:
            async with lock:
                data_b["x"] = 99

        t1 = asyncio.create_task(_task1())
        t2 = asyncio.create_task(_task2())
        await asyncio.gather(t1, t2)

    res_b = _session(
        run_b,
        seed=0,
        detect_races=True,
        detect_check_then_act=True,
    ).run(_main_b)
    assert res_b.status == "pass"
    events_b = _read_events(run_b)
    assert any(ev.get("op") == "diag.check_then_act" for ev in events_b)

    # Case C: partial lock (Task 1 holds lock, Task 2 accesses shared state unlocked)
    run_c = tmp_path / "case_c_partial"
    data_c = {"x": 0}

    async def _main_c() -> None:
        lock = asyncio.Lock()

        async def _locked_writer() -> None:
            async with lock:
                cur = data_c["x"]
                await asyncio.sleep(0)
                data_c["x"] = cur + 1

        async def _unlocked_writer() -> None:
            cur = data_c["x"]
            data_c["x"] = cur + 10

        t1 = asyncio.create_task(_locked_writer())
        t2 = asyncio.create_task(_unlocked_writer())
        await asyncio.gather(t1, t2)

    res_c = _session(
        run_c,
        seed=0,
        detect_races=True,
        detect_check_then_act=True,
    ).run(_main_c)
    assert res_c.status == "pass"
    events_c = _read_events(run_c)
    assert any(ev.get("op") == "diag.data_race" for ev in events_c)


def test_oss_p0_2_asyncio_semaphore_event_condition_hb(tmp_path: Path) -> None:
    # Sub-case 1: Semaphore(1) establishes mutual exclusion HB -> no data race
    run_sem1 = tmp_path / "sem1"
    data_sem1 = {"k": 0}

    async def _main_sem1() -> None:
        sem = asyncio.Semaphore(1)

        async def _worker() -> None:
            async with sem:
                cur = data_sem1["k"]
                await asyncio.sleep(0)
                data_sem1["k"] = cur + 1

        await asyncio.gather(
            asyncio.create_task(_worker()),
            asyncio.create_task(_worker()),
        )

    res_sem1 = _session(
        run_sem1,
        seed=0,
        detect_races=True,
        detect_check_then_act=True,
    ).run(_main_sem1)
    assert res_sem1.status == "pass"
    assert data_sem1["k"] == 2
    assert [ev for ev in _read_events(run_sem1) if ev.get("op") == "diag.data_race"] == []

    # Sub-case 2: Semaphore(2) allows two concurrent holders -> emits data race
    run_sem2 = tmp_path / "sem2"
    data_sem2 = {"k": 0}

    async def _main_sem2() -> None:
        sem = asyncio.Semaphore(2)

        async def _worker() -> None:
            async with sem:
                cur = data_sem2["k"]
                await asyncio.sleep(0)
                data_sem2["k"] = cur + 1

        await asyncio.gather(
            asyncio.create_task(_worker()),
            asyncio.create_task(_worker()),
        )

    res_sem2 = _session(
        run_sem2,
        seed=0,
        detect_races=True,
        detect_check_then_act=True,
    ).run(_main_sem2)
    assert res_sem2.status == "pass"
    assert any(ev.get("op") == "diag.data_race" for ev in _read_events(run_sem2))

    # Sub-case 3: Event set() -> wait() establishes HB -> no data race
    run_ev = tmp_path / "event"
    data_ev = {"v": 0}

    async def _main_ev() -> None:
        ev = asyncio.Event()

        async def _setter() -> None:
            data_ev["v"] = 42
            ev.set()

        async def _waiter() -> None:
            await ev.wait()
            data_ev["v"] = data_ev["v"] + 1

        await asyncio.gather(
            asyncio.create_task(_waiter()),
            asyncio.create_task(_setter()),
        )

    res_ev = _session(
        run_ev,
        seed=0,
        detect_races=True,
        detect_check_then_act=True,
    ).run(_main_ev)
    assert res_ev.status == "pass"
    assert data_ev["v"] == 43
    assert [ev for ev in _read_events(run_ev) if ev.get("op") == "diag.data_race"] == []

    # Sub-case 4: Condition notify() -> wait() establishes HB -> no data race
    run_cond = tmp_path / "cond"
    data_cond = {"c": 0}

    async def _main_cond() -> None:
        cond = asyncio.Condition()
        ready = False

        async def _waiter() -> None:
            async with cond:
                while not ready:
                    await cond.wait()
                data_cond["c"] += 1

        async def _notifier() -> None:
            nonlocal ready
            async with cond:
                data_cond["c"] = 10
                ready = True
                cond.notify()

        await asyncio.gather(
            asyncio.create_task(_waiter()),
            asyncio.create_task(_notifier()),
        )

    res_cond = _session(
        run_cond,
        seed=0,
        detect_races=True,
        detect_check_then_act=True,
    ).run(_main_cond)
    assert res_cond.status == "pass"
    assert data_cond["c"] == 11
    assert [ev for ev in _read_events(run_cond) if ev.get("op") == "diag.data_race"] == []


# ---------------------------------------------------------------------------
# 2. OSS-P0-7: Deterministic asyncio.all_tasks() ordering
# ---------------------------------------------------------------------------


def test_oss_p0_7_asyncio_all_tasks_deterministic_order_and_set_compat(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    dummy_mod = types.ModuleType("_dummy_anyio_backend")
    dummy_mod.all_tasks = _orig.orig_asyncio_all_tasks  # type: ignore[attr-defined]
    monkeypatch.setitem(sys.modules, "_dummy_anyio_backend", dummy_mod)

    names = ["t0", "t1", "t2", "t3", "t4"]
    observed_names: list[str] = []
    alias_type_ok = False

    async def _main() -> None:
        nonlocal alias_type_ok
        gate = asyncio.Event()

        async def _hold() -> None:
            await gate.wait()

        created = [asyncio.create_task(_hold(), name=name) for name in names]
        try:
            tasks = asyncio.all_tasks()
            assert isinstance(tasks, set)
            assert isinstance(tasks, patch._DeterministicTaskSet)

            alias_tasks = dummy_mod.all_tasks()  # type: ignore[attr-defined]
            alias_type_ok = isinstance(alias_tasks, patch._DeterministicTaskSet)

            observed_names.extend(
                t.get_name() for t in list(tasks) if t.get_name() in names
            )

            # Set compatibility operations on a copy
            copy = tasks.copy()
            assert isinstance(copy, set)
            assert len(copy) == len(tasks)
            t0, t1, t2 = created[0], created[1], created[2]
            assert t0 in copy
            copy.discard(t0)
            assert t0 not in copy
            copy.remove(t1)
            assert t1 not in copy
            popped = copy.pop()
            assert popped not in copy
            copy.add(t0)
            assert t0 in copy
            diff = tasks - {t0, t1}
            assert t0 not in diff
            assert t1 not in diff
            assert t2 in diff
        finally:
            gate.set()
            await asyncio.gather(*created)

    res = _session(tmp_path / "run", seed=0).run(_main)
    assert res.status == "pass"
    assert observed_names == names
    assert alias_type_ok is True

    patch.uninstall_patches()
    assert dummy_mod.all_tasks is _orig.orig_asyncio_all_tasks  # type: ignore[attr-defined]


def test_oss_p0_7_asyncio_all_tasks_replay_determinism(tmp_path: Path) -> None:
    worker_names = ["worker-0", "worker-1", "worker-2", "worker-3"]
    observed_runs: list[list[str]] = []

    async def _main() -> None:
        gate = asyncio.Event()
        snapshots: list[str] = []

        async def _worker() -> None:
            await gate.wait()

        async def _wait_all_tasks_blocked_sim() -> None:
            await asyncio.sleep(0)
            for task in asyncio.all_tasks():
                name = task.get_name()
                if name.startswith("worker-"):
                    snapshots.append(name)
            gate.set()

        tasks = [asyncio.create_task(_worker(), name=n) for n in worker_names]
        observer = asyncio.create_task(_wait_all_tasks_blocked_sim(), name="observer")
        await asyncio.gather(*tasks, observer)
        observed_runs.append(snapshots)

    orig_dir = tmp_path / "orig"
    replay_dir = tmp_path / "replay"

    res_orig = _session(orig_dir, mode="run", seed=42).run(_main)
    assert res_orig.status == "pass"

    res_replay = _session(
        replay_dir,
        mode="replay",
        seed=42,
        parent_schedule_path=orig_dir / "schedule.bin",
    ).run(_main)
    assert res_replay.status == "pass"
    assert len(observed_runs) == 2
    assert observed_runs[0] == worker_names
    assert observed_runs[1] == observed_runs[0]
    assert res_replay.event_hash == res_orig.event_hash


# ---------------------------------------------------------------------------
# 3. OSS-P0-9a: blockbuster suspension in artifact writers
# ---------------------------------------------------------------------------


def test_oss_p0_9a_artifact_writers_suspend_blockbuster(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    class BlockingError(Exception):
        pass

    fake_bb = types.ModuleType("blockbuster.blockbuster")
    skip_local = _orig.orig_local()
    skip_local.value = False
    fake_bb._skip = skip_local  # type: ignore[attr-defined]
    monkeypatch.setitem(sys.modules, "blockbuster.blockbuster", fake_bb)

    real_os_stat = _orig.orig_os_stat
    real_os_exists = os.path.exists

    def _in_running_loop() -> bool:
        try:
            asyncio.get_running_loop()
            return True
        except RuntimeError:
            return False

    def _guarded_stat(*args: Any, **kwargs: Any) -> Any:
        if _in_running_loop() and not bool(getattr(fake_bb._skip, "value", False)):
            raise BlockingError("Blocking call to os.stat")
        return real_os_stat(*args, **kwargs)

    def _guarded_exists(path: Any) -> bool:
        if _in_running_loop() and not bool(getattr(fake_bb._skip, "value", False)):
            raise BlockingError("Blocking call to os.stat")
        return real_os_exists(path)

    monkeypatch.setattr(os, "stat", _guarded_stat)
    monkeypatch.setattr(_orig, "orig_os_stat", _guarded_stat)
    monkeypatch.setattr(os.path, "exists", _guarded_exists)

    async def _exercise_writers_in_loop() -> None:
        # Sanity-check that our BlockingError guard trips when _skip is False
        with pytest.raises(BlockingError):
            os.stat(str(tmp_path))

        # 1. open_raw_fd_file on nested non-existent directory
        raw_path = tmp_path / "nested" / "sub" / "f.bin"
        fp = open_raw_fd_file(raw_path)
        try:
            fp.write(b"raw-bytes")
            fp.flush()
        finally:
            fp.close()
        assert fake_bb._skip.value is False

        # 2. EventWriter spooling across _SPOOL_MEM_LIMIT (262,144 bytes)
        ev_path = tmp_path / "ev" / "events.jsonl"
        ew = EventWriter(ev_path, defer_write=True)
        detail_pad = "d" * 250
        for step in range(1500):
            ew.emit(
                step=step,
                t=step * 1000,
                tid="T0",
                kind="STEP",
                op="test.spool",
                loc="test:1",
                res="ok",
                detail=detail_pad,
            )
        ew.materialize()
        ew.close()
        assert fake_bb._skip.value is False

        # 3. Worker result, probe outcome, and manifest writers
        wr_path = tmp_path / "wr" / ".worker_result.json"
        worker_res = WorkerResult(
            status="pass",
            exit_code=0,
            steps=5,
            virtual_time_ns=1234,
            event_count=1,
            event_hash="sha256:" + ("a" * 64),
        )
        write_worker_result(wr_path, worker_res)
        assert fake_bb._skip.value is False

        probe_path = tmp_path / "probe" / ".probe_outcome.bin"
        outcome = ProbeOutcome.from_worker_result(worker_res)
        write_probe_outcome(probe_path, outcome, slot_index=0)
        loaded = read_probe_outcome(probe_path, slot_index=0)
        assert loaded.status == "pass"
        invalidate_probe_outcome(probe_path, slot_index=0)
        assert fake_bb._skip.value is False

        manifest_path = tmp_path / "manifest" / "manifest.json"
        rec = ManifestRecorder(project_root=tmp_path, run_dir=tmp_path / "manifest")
        rec.write_manifest(manifest_path)
        assert fake_bb._skip.value is False

    asyncio.run(_exercise_writers_in_loop())

    assert (tmp_path / "nested" / "sub" / "f.bin").read_bytes() == b"raw-bytes"
    assert (tmp_path / "ev" / "events.jsonl").is_file()
    assert (tmp_path / "wr" / ".worker_result.json").is_file()
    assert (tmp_path / "manifest" / "manifest.json").is_file()

    # 4. Full RewindSession with record_manifest=True and async target
    async def _session_target() -> None:
        async def _child() -> None:
            await asyncio.sleep(0)

        await asyncio.gather(
            asyncio.create_task(_child()),
            asyncio.create_task(_child()),
        )

    res = _session(
        tmp_path / "full_run",
        seed=0,
        record_manifest=True,
    ).run(_session_target)
    assert res.status == "pass"
    assert fake_bb._skip.value is False


def test_oss_p0_9a_real_blockbuster_event_spool_if_installed(tmp_path: Path) -> None:
    bb = pytest.importorskip("blockbuster")

    async def _target() -> None:
        with bb.blockbuster_ctx():
            fp = open_raw_fd_file(tmp_path / "bb_nested" / "sub" / "f.bin")
            try:
                fp.write(b"ok")
                fp.flush()
            finally:
                fp.close()

            async def _worker() -> None:
                await asyncio.sleep(0)

            tasks = [asyncio.create_task(_worker()) for _ in range(8)]
            await asyncio.gather(*tasks)

    res = _session(tmp_path / "real_bb_run", seed=0, record_manifest=True).run(_target)
    assert res.status == "pass"


# ---------------------------------------------------------------------------
# 4. OSS-P0-9b: net_replay socket.connect_ex & socket.close
# ---------------------------------------------------------------------------


def test_oss_p0_9b_net_replay_connect_ex_and_closed_socket_ebadf(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    def _forbid_live_io(*_args: Any, **_kwargs: Any) -> Any:
        raise AssertionError("live OS network I/O forbidden")

    monkeypatch.setattr(_orig, "orig_socket_connect", _forbid_live_io)
    monkeypatch.setattr(_orig, "orig_socket_connect_ex", _forbid_live_io)
    monkeypatch.setattr(_orig, "orig_create_connection", _forbid_live_io)
    monkeypatch.setattr(patch, "_ORIG_SOCKET_SEND", _forbid_live_io)
    monkeypatch.setattr(patch, "_ORIG_SOCKET_SENDALL", _forbid_live_io)
    monkeypatch.setattr(_orig, "orig_socket_recv", _forbid_live_io)
    monkeypatch.setattr(_orig, "orig_socket_recv_into", _forbid_live_io)

    frames = [
        WireFrame(
            conn_id=1,
            protocol=WireProtocol.TCP,
            direction=WireDirection.INBOUND,
            seq=0,
            payload_bytes=b"HELLO",
        )
    ]

    patch.install_patches()
    try:
        # Case 1: net_replay with inbound-only frame (compatibility opt-in) -> connect_ex, send, recv, then close -> EBADF
        with sota_context(
            net_replay=True,
            net_replay_frames=frames,
            net_replay_allow_unrecorded_outbound=True,
        ):
            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            try:
                assert sock.connect_ex(("203.0.113.1", 9999)) == 0
                assert sock.send(b"PING") == 4
                assert sock.recv(5) == b"HELLO"
            finally:
                sock.close()

            with pytest.raises(OSError) as exc_send:
                sock.send(b"after")
            assert exc_send.value.errno == errno.EBADF

            with pytest.raises(OSError) as exc_sendall:
                sock.sendall(b"after")
            assert exc_sendall.value.errno == errno.EBADF

            with pytest.raises(OSError) as exc_recv:
                sock.recv(5)
            assert exc_recv.value.errno == errno.EBADF

            with pytest.raises(OSError) as exc_recv_into:
                sock.recv_into(bytearray(5))
            assert exc_recv_into.value.errno == errno.EBADF

            with pytest.raises(OSError) as exc_connect:
                sock.connect(("203.0.113.1", 9999))
            assert exc_connect.value.errno == errno.EBADF

            assert sock.connect_ex(("203.0.113.1", 9999)) == errno.EBADF

        # Case 2: net_replay with explicit empty frame list -> connect_ex succeeds, close -> EBADF
        with sota_context(net_replay=True, net_replay_frames=[]):
            sock2 = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            try:
                assert sock2.connect_ex(("203.0.113.1", 1)) == 0
            finally:
                sock2.close()

            with pytest.raises(OSError) as exc_send2:
                sock2.send(b"x")
            assert exc_send2.value.errno == errno.EBADF

        # Case 3: net_replay without loaded frames -> fails closed with ENETUNREACH
        get_active_wire_controller().clear()
        with sota_context(net_replay=True):
            sock3 = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            try:
                rc = sock3.connect_ex(("203.0.113.1", 1))
                assert rc == errno.ENETUNREACH
            finally:
                sock3.close()
    finally:
        get_active_wire_controller().clear()
        monkeypatch.undo()
        patch.uninstall_patches()

    assert socket.socket.connect_ex is _orig.orig_socket_connect_ex
    assert socket.socket.close is _orig.orig_socket_close
