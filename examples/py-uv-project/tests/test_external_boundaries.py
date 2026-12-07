"""Hermetic tests for opt-in external-boundary auditing and deterministic fault/latency injection."""

from __future__ import annotations

import json
import os
import socket
import subprocess
import sys
import time
from pathlib import Path
from typing import Any

import pytest

from rewindpy.protocol import read_worker_config
from rewindpy.runtime import RewindSession
from rewindpy.scheduler import get_active_scheduler


def _read_events(run_dir: Path) -> list[dict[str, Any]]:
    lines = (run_dir / "events.jsonl").read_text(encoding="utf-8").splitlines()
    return [json.loads(line) for line in lines if line.strip()]


def _loopback_connect_and_accept(*, use_create_connection: bool = False) -> int:
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.bind(("127.0.0.1", 0))
    srv.listen(1)
    port = int(srv.getsockname()[1])
    try:
        if use_create_connection:
            with socket.create_connection(("127.0.0.1", port), timeout=2.0):
                conn, _ = srv.accept()
                conn.close()
        else:
            with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as cli:
                cli.connect(("127.0.0.1", port))
                conn, _ = srv.accept()
                conn.close()
    finally:
        srv.close()
    return port


def test_worker_config_parses_external_io_fields(tmp_path: Path) -> None:
    cfg_default = tmp_path / "default.json"
    cfg_default.write_text(
        json.dumps(
            {
                "runId": "r1",
                "runDir": str(tmp_path / "r1"),
                "target": "tests/test_counter.py",
            }
        ),
        encoding="utf-8",
    )
    parsed_default = read_worker_config(cfg_default)
    assert parsed_default.detect_external_io is False
    assert parsed_default.fail_on_external_io is False
    assert parsed_default.fault_inject == []

    cfg_full = tmp_path / "full.json"
    cfg_full.write_text(
        json.dumps(
            {
                "runId": "r2",
                "runDir": str(tmp_path / "r2"),
                "target": "tests/test_counter.py",
                "detectExternalIo": True,
                "failOnExternalIo": True,
                "faultInject": ["net-latency", "proc-error"],
            }
        ),
        encoding="utf-8",
    )
    parsed_full = read_worker_config(cfg_full)
    assert parsed_full.detect_external_io is True
    assert parsed_full.fail_on_external_io is True
    assert parsed_full.fault_inject == ["net-latency", "proc-error"]


def test_default_mode_opt_in_off_has_no_external_io_events(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    project_root = Path(__file__).resolve().parent.parent
    run_dir = tmp_path / "default-off"

    def exercise() -> None:
        _loopback_connect_and_accept(use_create_connection=False)
        _loopback_connect_and_accept(use_create_connection=True)
        proc = subprocess.run(
            [sys.executable, "-c", "print('ok')"],
            check=True,
            capture_output=True,
            text=True,
        )
        assert proc.stdout.strip() == "ok"

    res = RewindSession(
        run_dir=run_dir,
        mode="run",
        seed=0,
        include_paths=[project_root],
        project_root=project_root,
    ).run(exercise)

    assert res.status == "pass"
    events = _read_events(run_dir)
    assert not any(ev["kind"] == "EXTERNAL_IO" for ev in events)


def test_detect_external_io_records_socket_and_subprocess_events(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    project_root = Path(__file__).resolve().parent.parent
    run_dir = tmp_path / "detect-io"
    ports: list[int] = []

    def exercise() -> None:
        ports.append(_loopback_connect_and_accept(use_create_connection=False))
        ports.append(_loopback_connect_and_accept(use_create_connection=True))
        cp = subprocess.run(
            [sys.executable, "-c", "print('hello')"],
            check=True,
            capture_output=True,
            text=True,
        )
        assert cp.stdout.strip() == "hello"

    res = RewindSession(
        run_dir=run_dir,
        mode="run",
        seed=1,
        include_paths=[project_root],
        project_root=project_root,
        detect_external_io=True,
    ).run(exercise)

    assert res.status == "pass"
    events = _read_events(run_dir)
    ext_events = [ev for ev in events if ev["kind"] == "EXTERNAL_IO"]
    # Expect exactly 2 socket.connect events (create_connection must not double-emit) and 1 subprocess.spawn
    net_events = [ev for ev in ext_events if ev["op"] == "socket.connect"]
    proc_events = [ev for ev in ext_events if ev["op"] == "subprocess.spawn"]
    assert len(net_events) == 2
    assert net_events[0]["res"] == "net"
    assert net_events[0]["detail"] == f"addr=127.0.0.1:{ports[0]}"
    assert net_events[1]["res"] == "net"
    assert net_events[1]["detail"] == f"addr=127.0.0.1:{ports[1]}"
    assert len(proc_events) == 1
    assert proc_events[0]["res"] == "proc"
    assert f"cmd={sys.executable} -c print('hello')" == proc_events[0]["detail"]
    assert all(ev["loc"] for ev in ext_events)
    assert not any(ev["op"] == "subprocess.leaked" for ev in ext_events)


def test_detect_external_io_catches_and_cleans_up_leaked_subprocess(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    project_root = Path(__file__).resolve().parent.parent
    run_dir = tmp_path / "leaked-proc"
    spawned: list[subprocess.Popen[Any]] = []

    def spawn_leaked() -> None:
        proc = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(5)"])
        spawned.append(proc)

    res = RewindSession(
        run_dir=run_dir,
        mode="run",
        seed=2,
        include_paths=[project_root],
        project_root=project_root,
        detect_external_io=True,
    ).run(spawn_leaked)

    assert len(spawned) == 1
    assert spawned[0].poll() is not None
    with pytest.raises(ProcessLookupError):
        os.kill(spawned[0].pid, 0)

    assert res.status == "fail"
    assert res.failure is not None
    assert "Leaked subprocess" in res.failure.message

    events = _read_events(run_dir)
    leaked_events = [
        ev for ev in events if ev["kind"] == "EXTERNAL_IO" and ev["op"] == "subprocess.leaked"
    ]
    assert len(leaked_events) == 1
    assert leaked_events[0]["res"] == "proc"
    assert "time.sleep(5)" in leaked_events[0]["detail"]


def test_fail_on_external_io_blocks_socket_and_subprocess(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    project_root = Path(__file__).resolve().parent.parent

    def try_socket() -> None:
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
            s.connect(("127.0.0.1", 9))

    net_res = RewindSession(
        run_dir=tmp_path / "fail-net",
        mode="run",
        seed=0,
        include_paths=[project_root],
        project_root=project_root,
        fail_on_external_io=True,
    ).run(try_socket)
    assert net_res.status == "fail"
    assert net_res.failure is not None
    assert "rewind: unexpected external network I/O to 127.0.0.1:9" in net_res.failure.message

    def try_create_connection() -> None:
        socket.create_connection(("127.0.0.1", 9), timeout=0.5)

    cc_res = RewindSession(
        run_dir=tmp_path / "fail-cc",
        mode="run",
        seed=0,
        include_paths=[project_root],
        project_root=project_root,
        fail_on_external_io=True,
    ).run(try_create_connection)
    assert cc_res.status == "fail"
    assert cc_res.failure is not None
    assert "rewind: unexpected external network I/O to 127.0.0.1:9" in cc_res.failure.message

    def try_subprocess() -> None:
        subprocess.Popen([sys.executable, "-c", "print('should-not-run')"])

    proc_res = RewindSession(
        run_dir=tmp_path / "fail-proc",
        mode="run",
        seed=0,
        include_paths=[project_root],
        project_root=project_root,
        fail_on_external_io=True,
    ).run(try_subprocess)
    assert proc_res.status == "fail"
    assert proc_res.failure is not None
    assert "rewind: unexpected subprocess spawn:" in proc_res.failure.message


def test_fault_inject_net_error_deterministic_and_replays_identically(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    project_root = Path(__file__).resolve().parent.parent
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.bind(("127.0.0.1", 0))
    srv.listen(64)
    port = int(srv.getsockname()[1])

    def connect_once() -> None:
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as cli:
            cli.connect(("127.0.0.1", port))
            conn, _ = srv.accept()
            conn.close()

    try:
        statuses: dict[int, tuple[str, Path, Any]] = {}
        for seed in range(25):
            rdir = tmp_path / f"net-seed-{seed}"
            res = RewindSession(
                run_dir=rdir,
                mode="run",
                seed=seed,
                include_paths=[project_root],
                project_root=project_root,
                fault_inject=["net-error"],
            ).run(connect_once)
            statuses[seed] = (res.status, rdir, res)

        failing = [s for s, (st, _, _) in statuses.items() if st == "fail"]
        passing = [s for s, (st, _, _) in statuses.items() if st == "pass"]
        assert failing, "Expected at least one seed to fail under net-error injection"
        assert passing, "Expected at least one seed to pass under net-error injection"

        fail_seed = failing[0]
        _, fail_dir, fail_res = statuses[fail_seed]
        assert fail_res.failure is not None
        assert (
            "rewind injected network fault" in fail_res.failure.message
            or "rewind injected network timeout" in fail_res.failure.message
        )

        orig_sched = (fail_dir / "schedule.bin").read_bytes()
        for i in range(5):
            rep_dir = tmp_path / f"net-replay-{i}"
            rep_res = RewindSession(
                run_dir=rep_dir,
                mode="replay",
                seed=fail_seed,
                include_paths=[project_root],
                project_root=project_root,
                parent_schedule_path=fail_dir / "schedule.bin",
                fault_inject=["net-error"],
            ).run(connect_once)
            assert rep_res.status == "fail"
            assert rep_res.event_hash == fail_res.event_hash
            assert rep_res.failure is not None
            assert rep_res.failure.message == fail_res.failure.message
            assert (rep_dir / "schedule.bin").read_bytes() == orig_sched
    finally:
        srv.close()


def test_fault_inject_proc_error_deterministic_and_replays_identically(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    project_root = Path(__file__).resolve().parent.parent

    def spawn_once() -> None:
        cp = subprocess.run([sys.executable, "-c", "print('ok')"], check=True, capture_output=True)
        assert cp.returncode == 0

    statuses: dict[int, tuple[str, Path, Any]] = {}
    for seed in range(25):
        rdir = tmp_path / f"proc-seed-{seed}"
        res = RewindSession(
            run_dir=rdir,
            mode="run",
            seed=seed,
            include_paths=[project_root],
            project_root=project_root,
            fault_inject=["proc-error"],
        ).run(spawn_once)
        statuses[seed] = (res.status, rdir, res)

    failing = [s for s, (st, _, _) in statuses.items() if st == "fail"]
    passing = [s for s, (st, _, _) in statuses.items() if st == "pass"]
    assert failing, "Expected at least one seed to fail under proc-error injection"
    assert passing, "Expected at least one seed to pass under proc-error injection"

    fail_seed = failing[0]
    _, fail_dir, fail_res = statuses[fail_seed]
    assert fail_res.failure is not None
    assert "rewind injected subprocess fault" in fail_res.failure.message

    orig_sched = (fail_dir / "schedule.bin").read_bytes()
    for i in range(5):
        rep_dir = tmp_path / f"proc-replay-{i}"
        rep_res = RewindSession(
            run_dir=rep_dir,
            mode="replay",
            seed=fail_seed,
            include_paths=[project_root],
            project_root=project_root,
            parent_schedule_path=fail_dir / "schedule.bin",
            fault_inject=["proc-error"],
        ).run(spawn_once)
        assert rep_res.status == "fail"
        assert rep_res.event_hash == fail_res.event_hash
        assert rep_res.failure is not None
        assert rep_res.failure.message == fail_res.failure.message
        assert (rep_dir / "schedule.bin").read_bytes() == orig_sched


def test_fault_inject_latency_advances_virtual_clock_without_wall_delay(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    project_root = Path(__file__).resolve().parent.parent
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.bind(("127.0.0.1", 0))
    srv.listen(16)
    port = int(srv.getsockname()[1])

    def exercise() -> None:
        with socket.create_connection(("127.0.0.1", port), timeout=2.0):
            conn, _ = srv.accept()
            conn.close()
        subprocess.run([sys.executable, "-c", "pass"], check=True)

    try:
        t0 = time.monotonic()
        rdir1 = tmp_path / "latency-1"
        res1 = RewindSession(
            run_dir=rdir1,
            mode="run",
            seed=42,
            include_paths=[project_root],
            project_root=project_root,
            fault_inject=["net-latency", "proc-latency"],
        ).run(exercise)
        elapsed_wall = time.monotonic() - t0

        assert res1.status == "pass"
        # 2 injections x [10ms..250ms] => at least 20ms virtual time
        assert res1.virtual_time_ns >= 20_000_000
        assert elapsed_wall < 5.0

        rdir2 = tmp_path / "latency-replay"
        res2 = RewindSession(
            run_dir=rdir2,
            mode="replay",
            seed=42,
            include_paths=[project_root],
            project_root=project_root,
            parent_schedule_path=rdir1 / "schedule.bin",
            fault_inject=["net-latency", "proc-latency"],
        ).run(exercise)
        assert res2.status == "pass"
        assert res2.virtual_time_ns == res1.virtual_time_ns
        assert res2.event_hash == res1.event_hash
    finally:
        srv.close()


def test_pytest_cli_external_io_flags(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    test_file = tmp_path / "test_cli_ext.py"
    test_file.write_text(
        "\n".join(
            [
                "import socket",
                "def test_net():",
                "    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:",
                "        s.connect(('127.0.0.1', 9))",
            ]
        )
        + "\n",
        encoding="utf-8",
    )
    cp = subprocess.run(
        [
            sys.executable,
            "-m",
            "pytest",
            "-v",
            "--rewind",
            "--rewind-seeds=1",
            "--rewind-fail-on-external-io",
            str(test_file),
        ],
        capture_output=True,
        text=True,
    )
    assert cp.returncode != 0
    assert "rewind: unexpected external network I/O to 127.0.0.1:9" in (cp.stdout + cp.stderr)


def test_worker_config_end_to_end_external_io(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    script_path = tmp_path / "net_script.py"
    script_path.write_text(
        "\n".join(
            [
                "import socket",
                "with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:",
                "    s.connect(('127.0.0.1', 9))",
            ]
        )
        + "\n",
        encoding="utf-8",
    )
    run_dir = tmp_path / "worker-run"
    cfg_path = tmp_path / ".worker_config.json"
    cfg_path.write_text(
        json.dumps(
            {
                "runId": "worker-ext-1",
                "runDir": str(run_dir),
                "mode": "run",
                "target": str(script_path),
                "targetKind": "script",
                "projectRoot": str(tmp_path),
                "detectExternalIo": True,
                "failOnExternalIo": True,
                "faultInject": ["net-error"],
            }
        ),
        encoding="utf-8",
    )
    cp = subprocess.run(
        [sys.executable, "-m", "rewindpy.worker", str(cfg_path)],
        capture_output=True,
        text=True,
    )
    assert cp.returncode == 1
    result_data = json.loads((run_dir / ".worker_result.json").read_text(encoding="utf-8"))
    assert result_data["status"] == "fail"
    assert "rewind: unexpected external network I/O to 127.0.0.1:9" in result_data["failure"]["message"]
    events = _read_events(run_dir)
    assert any(
        ev["kind"] == "EXTERNAL_IO" and ev["op"] == "socket.connect" and ev["detail"] == "addr=127.0.0.1:9"
        for ev in events
    )
