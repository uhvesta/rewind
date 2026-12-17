"""Regression tests for F-PY-05, F-PY-08, F-PY-09, F-PY-10, F-PY-11, and F-TRUST-07."""

from __future__ import annotations

import asyncio
import base64
import json
import os
from pathlib import Path
import random
import socket
import subprocess
import sys
import threading
import time
from typing import Any, Callable

import pytest

from rewindpy import _orig, bootstrap, patch, runtime
from rewindpy.bootstrap import (
    SESSION_REPORT_SCHEMA,
    activate_from_env,
    deactivate,
    get_active_bootstrap,
    is_auto_patch_enabled,
)
from rewindpy.capsule_v2 import (
    CapsuleV2,
    CapsuleV2Recorder,
    WireDirection,
    WireFrame,
    WireProtocol,
    set_active_capsule_recorder,
)
from rewindpy.detectors_sota import (
    SotaRuntimeConfig,
    WireFrameNetController,
    get_active_wire_controller,
    load_net_replay_frames,
    set_sota_config,
    sota_context,
)
from rewindpy.protocol import read_worker_config
from rewindpy.runtime import RewindSession

_TESTS_DIR = Path(__file__).resolve().parent
_REWINDPY_PKG_DIR = Path(bootstrap.__file__).resolve().parent
_PYTHON_SRC_DIR = _REWINDPY_PKG_DIR.parent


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
# F-PY-05: WireFrame recording, net_replay socket isolation, & WorkerConfig
# ---------------------------------------------------------------------------


def test_f_py_05_wire_record_with_active_capsule_recorder() -> None:
    recorder = CapsuleV2Recorder()
    ctrl = WireFrameNetController()
    set_active_capsule_recorder(recorder)
    try:
        frame = ctrl.record(4, WireProtocol.TCP, WireDirection.INBOUND, b"hello")
        assert frame.conn_id == 4
        assert frame.protocol == WireProtocol.TCP
        assert frame.direction == WireDirection.INBOUND
        assert frame.seq == 0
        assert frame.payload_bytes == b"hello"

        capsule = recorder.freeze_on_failure(
            target_id="wire-test",
            exception_class="AssertionError",
            message="boom",
            sample_threads=False,
        )
        assert len(capsule.wire_frames) == 1
        recorded = capsule.wire_frames[0]
        assert recorded.conn_id == 4
        assert recorded.protocol == WireProtocol.TCP
        assert recorded.direction == WireDirection.INBOUND
        assert recorded.seq == 0
        assert recorded.payload_bytes == b"hello"
    finally:
        set_active_capsule_recorder(None)
        ctrl.clear()


def test_f_py_05_net_replay_no_live_io_and_short_recv_peek_eof(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    def _forbid_live_io(*_args: Any, **_kwargs: Any) -> Any:
        raise AssertionError("live OS network I/O must not be called in net_replay")

    monkeypatch.setattr(_orig, "orig_socket_connect", _forbid_live_io)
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
            payload_bytes=b"ABCDEF",
        )
    ]

    patch.install_patches()
    try:
        with sota_context(
            net_replay=True,
            net_replay_frames=frames,
            net_replay_allow_unrecorded_outbound=True,
        ):
            sock = socket.create_connection(("203.0.113.1", 9999))
            try:
                sock.sendall(b"GET /")
                assert sock.recv(2, socket.MSG_PEEK) == b"AB"
                assert sock.recv(2) == b"AB"
                buf = bytearray(2)
                assert sock.recv_into(buf) == 2
                assert bytes(buf) == b"CD"
                assert sock.recv(10) == b"EF"
                assert sock.recv(10) == b""
            finally:
                sock.close()
    finally:
        get_active_wire_controller().clear()
        patch.uninstall_patches()


def test_f_py_05_net_replay_without_frames_fails_closed_and_send_errors_not_masked(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    def _forbid_connect(*_args: Any, **_kwargs: Any) -> Any:
        raise AssertionError("live OS network I/O must not be called in net_replay")

    def _raise_broken_pipe(*_args: Any, **_kwargs: Any) -> Any:
        raise BrokenPipeError("real error")

    patch.install_patches()
    try:
        get_active_wire_controller().clear()
        monkeypatch.setattr(_orig, "orig_socket_connect", _forbid_connect)

        with sota_context(net_replay=True):
            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            try:
                with pytest.raises(OSError):
                    sock.connect(("203.0.113.1", 80))
            finally:
                sock.close()

        monkeypatch.setattr(patch, "_ORIG_SOCKET_SEND", _raise_broken_pipe)
        monkeypatch.setattr(patch, "_ORIG_SOCKET_SENDALL", _raise_broken_pipe)
        with sota_context(net_replay=False):
            sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            try:
                with pytest.raises(BrokenPipeError, match="real error"):
                    sock.send(b"x")
                with pytest.raises(BrokenPipeError, match="real error"):
                    sock.sendall(b"x")
            finally:
                sock.close()
    finally:
        get_active_wire_controller().clear()
        patch.uninstall_patches()


def test_f_py_05_worker_config_parses_net_replay_path_and_frames(tmp_path: Path) -> None:
    frames = [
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
            direction=WireDirection.INBOUND,
            seq=1,
            payload_bytes=b"PONG",
        ),
    ]
    capsule_path = tmp_path / "capsule.bin"
    CapsuleV2(wire_frames=frames).write_binary_file(capsule_path)

    json_frames_path = tmp_path / "frames.json"
    json_frames_path.write_text(
        json.dumps(
            {
                "wireFrames": [
                    {
                        "connId": 2,
                        "protocol": "TCP",
                        "direction": "INBOUND",
                        "seq": 0,
                        "payloadB64": base64.b64encode(b"JSON_FRAME").decode("ascii"),
                    }
                ]
            }
        ),
        encoding="utf-8",
    )

    cfg_bin_path = tmp_path / "worker_bin.worker_config.json"
    cfg_bin_path.write_text(
        json.dumps(
            {
                "runDir": str(tmp_path / "run_bin"),
                "runId": "run-bin",
                "target": "dummy_target.py",
                "netReplayPath": str(capsule_path),
            }
        ),
        encoding="utf-8",
    )
    cfg_bin = read_worker_config(cfg_bin_path)
    assert cfg_bin.net_replay is True
    assert cfg_bin.net_replay_path == capsule_path
    decoded_bin = load_net_replay_frames(cfg_bin.net_replay_path)
    assert len(decoded_bin) == 2
    assert decoded_bin[0].payload_bytes == b"PING"
    assert decoded_bin[1].payload_bytes == b"PONG"

    cfg_json_path = tmp_path / "worker_json.worker_config.json"
    cfg_json_path.write_text(
        json.dumps(
            {
                "runDir": str(tmp_path / "run_json"),
                "runId": "run-json",
                "target": "dummy_target.py",
                "netReplayPath": str(json_frames_path),
            }
        ),
        encoding="utf-8",
    )
    cfg_json = read_worker_config(cfg_json_path)
    assert cfg_json.net_replay is True
    assert cfg_json.net_replay_path == json_frames_path
    decoded_json = load_net_replay_frames(cfg_json.net_replay_path)
    assert len(decoded_json) == 1
    assert decoded_json[0].conn_id == 2
    assert decoded_json[0].payload_bytes == b"JSON_FRAME"

    inline_frames = [
        {
            "connId": 3,
            "protocol": "TCP",
            "direction": "INBOUND",
            "seq": 0,
            "payload": "INLINE_FRAME",
        }
    ]
    cfg_frames_path = tmp_path / "worker_frames.worker_config.json"
    cfg_frames_path.write_text(
        json.dumps(
            {
                "runDir": str(tmp_path / "run_frames"),
                "runId": "run-frames",
                "target": "dummy_target.py",
                "netReplayFrames": inline_frames,
            }
        ),
        encoding="utf-8",
    )
    cfg_frames = read_worker_config(cfg_frames_path)
    assert cfg_frames.net_replay is True
    assert cfg_frames.net_replay_frames == inline_frames
    decoded_inline = load_net_replay_frames(cfg_frames.net_replay_frames)
    assert len(decoded_inline) == 1
    assert decoded_inline[0].conn_id == 3
    assert decoded_inline[0].payload_bytes == b"INLINE_FRAME"


# ---------------------------------------------------------------------------
# F-PY-08: Replay divergence, fork reseed determinism, & turbo prefix history
# ---------------------------------------------------------------------------


def _program_p() -> None:
    lk = threading.Lock()
    results: list[str] = []

    def _worker(tag: str) -> None:
        with lk:
            time.sleep(0.001)
            results.append(tag)

    t1 = threading.Thread(target=_worker, args=("a",))
    t2 = threading.Thread(target=_worker, args=("b",))
    t1.start()
    t2.start()
    t1.join()
    t2.join()


def _program_p_modified() -> None:
    ev = threading.Event()

    def _worker() -> None:
        time.sleep(0.002)
        ev.set()

    t = threading.Thread(target=_worker)
    t.start()
    ev.wait()
    t.join()


def test_f_py_08_replay_diverges_on_modified_program(tmp_path: Path) -> None:
    run_dir_1 = tmp_path / "r1"
    run_dir_2 = tmp_path / "r2"

    res1 = _session(run_dir_1, mode="run", seed=1, suppress_exceptions=True).run(_program_p)
    assert res1.status == "pass"
    assert res1.steps > 0

    res2 = _session(
        run_dir_2,
        mode="replay",
        parent_schedule_path=run_dir_1 / "schedule.bin",
        suppress_exceptions=True,
    ).run(_program_p_modified)
    assert res2.status == "divergence"


def test_f_py_08_replay_diverges_on_incomplete_prefix(tmp_path: Path) -> None:
    run_dir_1 = tmp_path / "r1"
    run_dir_2 = tmp_path / "r2"

    res1 = _session(run_dir_1, mode="run", seed=1, suppress_exceptions=True).run(_program_p)
    assert res1.status == "pass"
    assert res1.steps > 0

    def _early_return() -> None:
        return None

    res2 = _session(
        run_dir_2,
        mode="replay",
        parent_schedule_path=run_dir_1 / "schedule.bin",
        suppress_exceptions=True,
    ).run(_early_return)
    assert res2.status == "divergence"


def _make_fork_rng_program(out: list[float]) -> Callable[[], None]:
    def _prog() -> None:
        def _worker() -> None:
            time.sleep(0.01)

        t = threading.Thread(target=_worker)
        t.start()
        time.sleep(0.01)
        time.sleep(0.01)
        t.join()
        out.extend(random.random() for _ in range(5))

    return _prog


def test_f_py_08_fork_reseed_replays_identical_post_fork_rng(tmp_path: Path) -> None:
    run1 = tmp_path / "run1"
    run2 = tmp_path / "run2"
    run3 = tmp_path / "run3"
    run4 = tmp_path / "run4"

    run1_vals: list[float] = []
    res1 = _session(run1, mode="run", seed=11).run(_make_fork_rng_program(run1_vals))
    assert res1.status == "pass"
    assert res1.steps >= 3
    assert len(run1_vals) == 5

    fork_vals: list[float] = []
    res2 = _session(
        run2,
        mode="fork",
        fork_from_step=2,
        seed=777,
        parent_schedule_path=run1 / "schedule.bin",
    ).run(_make_fork_rng_program(fork_vals))
    assert res2.status == "pass"
    assert len(fork_vals) == 5

    meta_path = run2 / "schedule_meta.json"
    assert meta_path.is_file()
    meta = json.loads(meta_path.read_text(encoding="utf-8"))
    assert meta["replayReseedAfterStep"] == 2
    assert meta["replayReseedSeed"] == 777

    run2_events = _read_events(run2)
    assert any(ev.get("op") == "replay.reseed" for ev in run2_events)

    replay_vals_auto: list[float] = []
    res3 = _session(
        run3,
        mode="replay",
        parent_schedule_path=run2 / "schedule.bin",
    ).run(_make_fork_rng_program(replay_vals_auto))
    assert res3.status == "pass"
    assert replay_vals_auto == fork_vals

    replay_vals_explicit: list[float] = []
    res4 = _session(
        run4,
        mode="replay",
        parent_schedule_path=run2 / "schedule.bin",
        replay_reseed_after_step=2,
        seed=777,
    ).run(_make_fork_rng_program(replay_vals_explicit))
    assert res4.status == "pass"
    assert replay_vals_explicit == fork_vals

    cfg_path = tmp_path / "reseed.worker_config.json"
    cfg_path.write_text(
        json.dumps(
            {
                "runDir": str(tmp_path / "cfg_run"),
                "runId": "cfg-reseed",
                "target": "dummy.py",
                "replayReseedAfterStep": 2,
                "replayReseedSeed": 777,
            }
        ),
        encoding="utf-8",
    )
    cfg = read_worker_config(cfg_path)
    assert cfg.replay_reseed_after_step == 2
    assert cfg.replay_reseed_seed == 777


def test_f_py_08_turbo_prefix_preserves_detector_history(tmp_path: Path) -> None:
    parent_dir = tmp_path / "parent"
    replay_dir = tmp_path / "replay"

    def _run_racy_program() -> None:
        box = _SharedBox()
        ready = threading.Event()

        def _prefix_writer() -> None:
            box.val = 1
            ready.set()

        def _suffix_writer() -> None:
            time.sleep(0.02)
            time.sleep(0.02)
            box.val = 2

        t1 = threading.Thread(target=_prefix_writer)
        t2 = threading.Thread(target=_suffix_writer)
        t1.start()
        t2.start()
        ready.wait()
        t1.join()
        t2.join()

    res_parent = _session(
        parent_dir,
        mode="run",
        seed=1,
        detect_races=True,
    ).run(_run_racy_program)
    assert res_parent.status == "pass"

    turbo_states: list[bool] = []
    with _session(
        replay_dir,
        mode="replay",
        parent_schedule_path=parent_dir / "schedule.bin",
        turbo_prefix_until_step=100,
        detect_races=True,
    ) as sess:
        assert sess.scheduler is not None
        turbo_states.append(sess.scheduler._is_in_turbo_prefix_locked())
        _run_racy_program()
        turbo_states.append(sess.scheduler._is_in_turbo_prefix_locked())

    assert turbo_states == [False, False]
    replay_events = _read_events(replay_dir)
    assert any(ev.get("op") == "diag.data_race" for ev in replay_events)


# ---------------------------------------------------------------------------
# F-PY-09: Pre-activation sync primitive state & argument validation
# ---------------------------------------------------------------------------


def test_f_py_09_preactivation_event_lock_rlock_semaphore_state_preserved(
    tmp_path: Path,
) -> None:
    patch.install_patches()
    try:
        ev = threading.Event()
        ev.set()
        lk = threading.Lock()
        assert lk.acquire() is True
        rlk = threading.RLock()
        assert rlk.acquire() is True
        assert rlk.acquire() is True
        sem = threading.Semaphore(1)
        assert sem.acquire(False) is True

        with _session(tmp_path / "s", mode="run", seed=0):
            assert ev.is_set() is True
            assert ev.wait(timeout=0) is True
            assert lk.locked() is True
            assert lk.acquire(False) is False
            assert rlk._is_owned() is True  # type: ignore[attr-defined]
            assert rlk._recursion_count() == 2  # type: ignore[attr-defined]
            assert sem.acquire(False) is False

            lk.release()
            rlk.release()
            rlk.release()
            sem.release()
            ev.clear()

            assert lk.locked() is False
            assert ev.is_set() is False
            assert sem.acquire(False) is True
            sem.release()

        assert lk.locked() is False
        assert ev.is_set() is False
    finally:
        patch.uninstall_patches()


def test_f_py_09_lock_acquire_validates_args_before_fast_path_and_bypass(
    tmp_path: Path,
) -> None:
    with _session(tmp_path / "s", mode="run", seed=0) as sess:
        lk = threading.Lock()
        with pytest.raises(ValueError):
            lk.acquire(False, 1)
        with pytest.raises(ValueError):
            lk.acquire(True, -2)

        rlk = threading.RLock()
        with pytest.raises(ValueError):
            rlk.acquire(False, 1)
        assert rlk.acquire() is True
        try:
            with pytest.raises(ValueError):
                rlk.acquire(False, 1)
        finally:
            rlk.release()

        sem = threading.Semaphore(1)
        with pytest.raises(ValueError):
            sem.acquire(False, 1)

        held_lock = threading.Lock()
        assert held_lock.acquire() is True
        try:
            sched = sess.scheduler
            assert sched is not None
            with sched._sched_lock:
                assert (
                    sched.lock_acquire(
                        held_lock,
                        is_reentrant=False,
                        blocking=False,
                    )
                    is False
                )
        finally:
            held_lock.release()


# ---------------------------------------------------------------------------
# F-PY-10: Asyncio task-level data race and check-then-act detection
# ---------------------------------------------------------------------------


def test_f_py_10_asyncio_task_check_then_act_and_race_detected(tmp_path: Path) -> None:
    run_dir = tmp_path / "r"
    shared: dict[str, int] = {}
    box = _SharedBox()

    async def _worker(tag: int) -> None:
        if "k" not in shared:
            await asyncio.sleep(0)
            shared["k"] = tag
        if box.val == 0:
            await asyncio.sleep(0)
            box.val = tag

    async def _main() -> None:
        t1 = asyncio.create_task(_worker(1))
        t2 = asyncio.create_task(_worker(2))
        await t1
        await t2

    res = _session(
        run_dir,
        mode="run",
        seed=0,
        detect_races=True,
        detect_check_then_act=True,
    ).run(_main)
    assert res.status == "pass"

    events = _read_events(run_dir)
    race_events = [ev for ev in events if ev.get("op") == "diag.data_race"]
    cta_events = [ev for ev in events if ev.get("op") == "diag.check_then_act"]

    assert race_events, "expected diag.data_race for concurrent asyncio tasks"
    assert cta_events, "expected diag.check_then_act for concurrent asyncio tasks"
    assert any(":task:" in ev.get("detail", "") for ev in race_events)
    assert any(":task:" in ev.get("detail", "") for ev in cta_events)


# ---------------------------------------------------------------------------
# F-PY-11: Import-time RNG isolation & per-session gauss_next isolation
# ---------------------------------------------------------------------------


def test_f_py_11_import_patch_does_not_reseed_process_rng() -> None:
    env = dict(os.environ)
    env["PYTHONPATH"] = str(_PYTHON_SRC_DIR)
    code = (
        "import random; "
        "random.seed(456); "
        "before = random.getstate(); "
        "import rewindpy.patch; "
        "after = random.getstate(); "
        "assert before == after"
    )
    proc = subprocess.run(
        [sys.executable, "-c", code],
        env=env,
        capture_output=True,
        text=True,
        check=False,
    )
    assert proc.returncode == 0, proc.stderr


def test_f_py_11_gauss_next_isolated_across_reseed_and_sessions(tmp_path: Path) -> None:
    with _session(tmp_path / "s0", mode="run", seed=7):
        random.seed(2)
        v1 = random.gauss(0, 1)
        random.seed(2)
        v2 = random.gauss(0, 1)
        assert v1 == v2

    g1_holder: list[float] = []
    g2_holder: list[float] = []

    res1 = _session(tmp_path / "s1", mode="run", seed=42).run(
        lambda: g1_holder.append(random.gauss(0, 1))
    )
    res2 = _session(tmp_path / "s2", mode="run", seed=42).run(
        lambda: g2_holder.append(random.gauss(0, 1))
    )
    assert res1.status == "pass"
    assert res2.status == "pass"
    assert len(g1_holder) == 1
    assert g1_holder == g2_holder


# ---------------------------------------------------------------------------
# F-TRUST-07: Env auto-patch bootstrap & session receipt
# ---------------------------------------------------------------------------


def test_f_trust_07_bootstrap_activate_from_env_and_receipt(tmp_path: Path) -> None:
    assert is_auto_patch_enabled({}) is False
    assert activate_from_env(env={}) is None

    report_path = tmp_path / "report.json"
    env = dict(os.environ)
    env["PYTHONPATH"] = f"{_REWINDPY_PKG_DIR}{os.pathsep}{_PYTHON_SRC_DIR}"
    env["REWINDPY_AUTO_PATCH"] = "1"
    env["REWIND_SEED"] = "42"
    env["REWIND_STRATEGY"] = "wakeup"
    env["REWIND_SESSION_REPORT"] = str(report_path)

    snippet = (
        "from rewindpy.scheduler import get_active_scheduler; "
        "sched = get_active_scheduler(); "
        "assert sched is not None; "
        "assert sched.seed == 42; "
        "assert sched.strategy == 'wakeup'"
    )
    proc = subprocess.run(
        [sys.executable, "-c", snippet],
        env=env,
        capture_output=True,
        text=True,
        check=False,
    )
    assert proc.returncode == 0, proc.stderr

    report = json.loads(report_path.read_text(encoding="utf-8"))
    assert report["schema"] == SESSION_REPORT_SCHEMA
    assert report["activationRequested"] is True
    assert report["sessionsStarted"] == 1
    assert report["sessionsEnded"] == 1
    assert report["seed"] == 42
    assert report["strategy"] == "wakeup"
    assert report["unmanagedTestStarts"] == 0


def test_f_trust_07_bootstrap_cli_writes_receipt(tmp_path: Path) -> None:
    report_path = tmp_path / "cli_report.json"
    env = dict(os.environ)
    env["PYTHONPATH"] = str(_PYTHON_SRC_DIR)
    env.pop("REWINDPY_AUTO_PATCH", None)
    env["REWIND_SEED"] = "7"
    env["REWIND_STRATEGY"] = "pct"
    env["REWIND_SESSION_REPORT"] = str(report_path)

    snippet = (
        "from rewindpy.scheduler import get_active_scheduler; "
        "sched = get_active_scheduler(); "
        "assert sched is not None; "
        "assert sched.seed == 7; "
        "assert sched.strategy == 'pct'"
    )
    proc = subprocess.run(
        [sys.executable, "-m", "rewindpy.bootstrap", "-c", snippet],
        env=env,
        capture_output=True,
        text=True,
        check=False,
    )
    assert proc.returncode == 0, proc.stderr

    report = json.loads(report_path.read_text(encoding="utf-8"))
    assert report["schema"] == SESSION_REPORT_SCHEMA
    assert report["activationRequested"] is True
    assert report["sessionsStarted"] == 1
    assert report["sessionsEnded"] == 1
    assert report["seed"] == 7
    assert report["strategy"] == "pct"
    assert report["unmanagedTestStarts"] == 0
