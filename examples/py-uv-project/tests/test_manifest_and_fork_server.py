"""Tests for rewind-manifest/v1 recording, protocol fields, strategy parity, fork_server, and patch symmetry."""

from __future__ import annotations

import asyncio
import builtins
import datetime
import hashlib
import io
import json
import os
import random
import socket
import subprocess
import sys
import time
import uuid
import weakref
from pathlib import Path
from typing import Any, Callable

import pytest

import rewindpy
from rewindpy import _orig, fork_server
from rewindpy.patch import install_patches, is_patched, uninstall_patches
from rewindpy.protocol import VALID_STRATEGIES, FailureInfo, WorkerResult, read_worker_config
from rewindpy.runtime import RewindSession
from rewindpy.scheduler import get_active_scheduler


def _write_json(path: Path, payload: dict[str, Any]) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
    return path


def _base_config_dict(run_dir: Path, target: str, *, project_root: Path | None = None, seed: int = 0) -> dict[str, Any]:
    cfg: dict[str, Any] = {
        "runId": f"run-{seed}",
        "runDir": str(run_dir),
        "mode": "run",
        "strategy": "pct",
        "seed": seed,
        "target": target,
    }
    if project_root is not None:
        cfg["projectRoot"] = str(project_root)
    return cfg


def _run_session(
    run_dir: Path,
    fn: Callable[[], Any],
    *,
    project_root: Path,
    include_paths: list[Path] | None = None,
    mode: str = "run",
    strategy: str = "pct",
    seed: int = 0,
    depth: int = 3,
    parent_schedule_path: Path | None = None,
    record_manifest: bool = True,
) -> WorkerResult:
    was_patched = is_patched()
    try:
        return RewindSession(
            run_dir=run_dir,
            mode=mode,
            strategy=strategy,
            seed=seed,
            depth=depth,
            include_paths=include_paths if include_paths is not None else [project_root],
            project_root=project_root,
            parent_schedule_path=parent_schedule_path,
            record_manifest=record_manifest,
        ).run(fn)
    finally:
        if not was_patched and is_patched():
            uninstall_patches()


# ----------------------------------------------------------------------
# 1. Protocol & Strategy Compatibility
# ----------------------------------------------------------------------


def test_worker_config_track12_fields_and_defaults(tmp_path: Path) -> None:
    minimal_cfg = _write_json(
        tmp_path / "minimal.json",
        _base_config_dict(tmp_path / "run_min", "tests/dummy.py"),
    )
    cfg = read_worker_config(minimal_cfg)
    assert cfg.record_manifest is True
    assert cfg.collection_shuffle is False
    assert cfg.check_static_mutation is False
    assert cfg.detect_port_leaks is False
    assert cfg.detect_check_then_act is False
    assert cfg.detect_fragile_asserts is False
    assert cfg.detect_temp_collisions is False
    assert cfg.first_concurrent_step is None
    assert cfg.last_concurrent_step is None

    full_payload = {
        **_base_config_dict(tmp_path / "run_full", "tests/dummy.py"),
        "collectionShuffle": True,
        "checkStaticMutation": True,
        "detectPortLeaks": True,
        "detectCheckThenAct": True,
        "detectFragileAsserts": True,
        "detectTempCollisions": True,
        "firstConcurrentStep": 7,
        "lastConcurrentStep": 42,
        "recordManifest": False,
    }
    full_cfg = read_worker_config(_write_json(tmp_path / "full.json", full_payload))
    assert full_cfg.collection_shuffle is True
    assert full_cfg.check_static_mutation is True
    assert full_cfg.detect_port_leaks is True
    assert full_cfg.detect_check_then_act is True
    assert full_cfg.detect_fragile_asserts is True
    assert full_cfg.detect_temp_collisions is True
    assert full_cfg.first_concurrent_step == 7
    assert full_cfg.last_concurrent_step == 42
    assert full_cfg.record_manifest is False

    empty_steps_cfg = read_worker_config(
        _write_json(
            tmp_path / "empty_steps.json",
            {
                **_base_config_dict(tmp_path / "run_empty", "tests/dummy.py"),
                "firstConcurrentStep": "",
                "lastConcurrentStep": "   ",
            },
        )
    )
    assert empty_steps_cfg.first_concurrent_step is None
    assert empty_steps_cfg.last_concurrent_step is None

    for bad_key in ("firstConcurrentStep", "lastConcurrentStep"):
        bad_path = _write_json(
            tmp_path / f"bad_{bad_key}.json",
            {**_base_config_dict(tmp_path / f"run_{bad_key}", "tests/dummy.py"), bad_key: -1},
        )
        with pytest.raises(ValueError, match=bad_key):
            read_worker_config(bad_path)

    res_default = WorkerResult(
        status="pass",
        exit_code=0,
        steps=10,
        virtual_time_ns=100,
        event_count=5,
        event_hash="sha256:" + "a" * 64,
    )
    d_default = res_default.to_dict()
    assert d_default["firstConcurrentStep"] is None
    assert d_default["lastConcurrentStep"] is None

    res_window = WorkerResult(
        status="fail",
        exit_code=1,
        steps=20,
        virtual_time_ns=200,
        event_count=12,
        event_hash="sha256:" + "b" * 64,
        failure=FailureInfo(kind="assertion", message="boom", step=15),
        first_concurrent_step=4,
        last_concurrent_step=18,
    )
    d_window = res_window.to_dict()
    assert d_window["firstConcurrentStep"] == 4
    assert d_window["lastConcurrentStep"] == 18


def test_exhaustive_and_guided_strategies_run_and_replay_parity(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    assert "exhaustive" in VALID_STRATEGIES
    assert "guided" in VALID_STRATEGIES

    @rewindpy.check(strategy="exhaustive", seeds=10)
    def _decorated_exhaustive() -> None:
        pass

    @rewindpy.check(strategy="guided", seeds=10)
    def _decorated_guided() -> None:
        pass

    assert _decorated_exhaustive._rewind_config["strategy"] == "exhaustive"  # type: ignore[attr-defined]
    assert _decorated_guided._rewind_config["strategy"] == "guided"  # type: ignore[attr-defined]

    def racy_counter() -> None:
        import threading

        state = {"count": 0}

        def worker() -> None:
            for _ in range(5):
                cur = state["count"]
                state["count"] = cur + 1

        t1 = threading.Thread(target=worker)
        t2 = threading.Thread(target=worker)
        t1.start()
        t2.start()
        t1.join()
        t2.join()
        assert state["count"] == 10, f"lost update: {state['count']}"

    test_dir = Path(__file__).resolve().parent
    for strategy in ("exhaustive", "guided"):
        failing_dir: Path | None = None
        failing_res: WorkerResult | None = None
        failing_seed = 0
        for seed in range(25):
            run_dir = tmp_path / strategy / f"seed_{seed}"
            res = _run_session(
                run_dir,
                racy_counter,
                project_root=tmp_path,
                include_paths=[tmp_path, test_dir],
                strategy=strategy,
                seed=seed,
            )
            if res.status == "fail":
                failing_dir = run_dir
                failing_res = res
                failing_seed = seed
                break
        assert failing_res is not None and failing_dir is not None, (
            f"Strategy {strategy!r} failed to catch counter race within 25 seeds"
        )

        replay_dir = tmp_path / strategy / "replay"
        rep = _run_session(
            replay_dir,
            racy_counter,
            project_root=tmp_path,
            include_paths=[tmp_path, test_dir],
            mode="replay",
            strategy=strategy,
            seed=failing_seed,
            parent_schedule_path=failing_dir / "schedule.bin",
        )
        assert rep.status == failing_res.status == "fail"
        assert rep.event_hash == failing_res.event_hash
        assert rep.event_count == failing_res.event_count
        assert (replay_dir / "schedule.bin").read_bytes() == (failing_dir / "schedule.bin").read_bytes()


# ----------------------------------------------------------------------
# 2. Per-Test Input Manifest (manifest.json, schema rewind-manifest/v1)
# ----------------------------------------------------------------------


def test_manifest_v1_records_all_fields_and_never_perturbs_event_hash(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    proj_dir = tmp_path / "proj"
    data_dir = proj_dir / "data"
    data_dir.mkdir(parents=True, exist_ok=True)
    input_file = data_dir / "sample.txt"
    input_bytes = b"deterministic-manifest-payload\n"
    input_file.write_bytes(input_bytes)

    helper_file = proj_dir / "helper_manifest_mod.py"
    helper_file.write_text("HELPER_VALUE = 123\n", encoding="utf-8")

    monkeypatch.syspath_prepend(str(proj_dir))
    monkeypatch.setenv("REWIND_MANIFEST_TEST_VAR", "manifest_ok")
    monkeypatch.delenv("REWIND_MANIFEST_UNSET_VAR", raising=False)
    monkeypatch.setattr(sys, "dont_write_bytecode", True)

    kept_procs: list[subprocess.Popen[Any]] = []

    def workload() -> None:
        import threading

        import helper_manifest_mod  # type: ignore[import-not-found]

        assert helper_manifest_mod.HELPER_VALUE == 123

        with open(input_file, "r", encoding="utf-8") as fp:
            assert fp.read() == "deterministic-manifest-payload\n"

        assert os.getenv("REWIND_MANIFEST_TEST_VAR") == "manifest_ok"
        assert os.environ["REWIND_MANIFEST_TEST_VAR"] == "manifest_ok"
        assert os.getenv("REWIND_MANIFEST_UNSET_VAR") is None

        _ = time.time()
        _ = time.monotonic()
        _ = datetime.datetime.now()

        _ = random.random()
        _ = os.urandom(8)
        _ = uuid.uuid4()

        srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        srv.bind(("127.0.0.1", 0))
        srv.listen(1)
        port = srv.getsockname()[1]

        connected = threading.Event()
        done = threading.Event()
        sub_rc: list[int] = []

        def client_and_proc_worker() -> None:
            cli = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            cli.connect(("127.0.0.1", port))
            cli.sendall(b"ok")
            connected.set()
            done.wait()
            cli.close()
            # Keep Popen reference alive until manifest serialization reads proc.returncode
            proc = subprocess.Popen([sys.executable, "-c", "pass"])
            kept_procs.append(proc)
            sub_rc.append(proc.wait())
            run_res = subprocess.run([sys.executable, "-c", "import sys; sys.exit(0)"], check=True)
            sub_rc.append(run_res.returncode)

        t = threading.Thread(target=client_and_proc_worker)
        t.start()
        connected.wait()
        conn, _ = srv.accept()
        assert conn.recv(2) == b"ok"
        conn.close()
        done.set()
        t.join()
        srv.close()
        assert sub_rc == [0, 0]

    sys.modules.pop("helper_manifest_mod", None)
    run_with_manifest = tmp_path / "run_with_manifest"
    res_with = _run_session(
        run_with_manifest,
        workload,
        project_root=proj_dir,
        seed=3,
        record_manifest=True,
    )
    assert res_with.status == "pass", res_with.failure
    kept_procs.clear()

    manifest_path = run_with_manifest / "manifest.json"
    assert manifest_path.is_file()
    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))

    assert manifest["schema"] == "rewind-manifest/v1"

    expected_sha = hashlib.sha256(input_bytes).hexdigest()
    files_by_path = {entry["path"]: entry for entry in manifest["files_read"]}
    assert "data/sample.txt" in files_by_path
    assert files_by_path["data/sample.txt"] == {
        "path": "data/sample.txt",
        "sha256": expected_sha,
        "size": len(input_bytes),
    }
    assert [e["path"] for e in manifest["files_read"]] == sorted(files_by_path)

    env_read = manifest["env_read"]
    assert env_read["REWIND_MANIFEST_TEST_VAR"] == "manifest_ok"
    assert env_read["REWIND_MANIFEST_UNSET_VAR"] is None
    assert list(env_read.keys()) == sorted(env_read.keys())

    clock_reads = manifest["clock_reads"]
    assert clock_reads["count"] >= 3
    assert {"time.time", "time.monotonic", "datetime.now"}.issubset(set(clock_reads["apis"]))
    assert clock_reads["apis"] == sorted(clock_reads["apis"])

    assert manifest["entropy_reads"] >= 3

    connect_eps = [
        ep
        for ep in manifest["network_endpoints"]
        if ep["direction"] == "connect" and ep["host"] == "127.0.0.1"
    ]
    assert len(connect_eps) == 1
    assert connect_eps[0]["loopback_owned_by_tree"] is True
    assert "net:loopback" in manifest["capabilities"]

    assert any(
        sp["argv"] == [sys.executable, "-c", "pass"] and sp["exit_code"] == 0 and isinstance(sp["cwd"], str)
        for sp in manifest["subprocesses"]
    )
    assert any(
        sp["argv"] == [sys.executable, "-c", "import sys; sys.exit(0)"]
        and sp["exit_code"] == 0
        and isinstance(sp["cwd"], str)
        for sp in manifest["subprocesses"]
    )
    exe_badge = f"exec:{os.path.basename(sys.executable)}"
    assert exe_badge in manifest["capabilities"]

    assert "helper_manifest_mod" in manifest["modules_loaded"]
    assert manifest["modules_loaded"] == sorted(manifest["modules_loaded"])
    assert manifest["capabilities"] == sorted(manifest["capabilities"])

    # Identical execution without manifest recording must yield identical eventHash & schedule.bin
    sys.modules.pop("helper_manifest_mod", None)
    run_without_manifest = tmp_path / "run_without_manifest"
    res_without = _run_session(
        run_without_manifest,
        workload,
        project_root=proj_dir,
        seed=3,
        record_manifest=False,
    )
    assert res_without.status == "pass", res_without.failure
    assert not (run_without_manifest / "manifest.json").exists()
    kept_procs.clear()
    assert res_without.event_hash == res_with.event_hash
    assert res_without.event_count == res_with.event_count
    assert (run_without_manifest / "schedule.bin").read_bytes() == (
        run_with_manifest / "schedule.bin"
    ).read_bytes()

    # Deterministic replay with manifest disabled also preserves exact hash & schedule
    sys.modules.pop("helper_manifest_mod", None)
    run_replay = tmp_path / "run_replay"
    res_replay = _run_session(
        run_replay,
        workload,
        project_root=proj_dir,
        mode="replay",
        seed=3,
        parent_schedule_path=run_with_manifest / "schedule.bin",
        record_manifest=False,
    )
    assert res_replay.status == "pass", res_replay.failure
    assert res_replay.event_hash == res_with.event_hash
    assert (run_replay / "schedule.bin").read_bytes() == (run_with_manifest / "schedule.bin").read_bytes()


def test_manifest_capabilities_fs_home_outside_project_and_net_external(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    proj_dir = tmp_path / "proj"
    proj_dir.mkdir(parents=True, exist_ok=True)
    fake_home = tmp_path / "fake_home"
    fake_home.mkdir(parents=True, exist_ok=True)
    home_secret = fake_home / ".config_token"
    home_secret.write_text("home-secret\n", encoding="utf-8")

    monkeypatch.setenv("HOME", str(fake_home))

    real_orig_connect = _orig.orig_socket_connect

    def offline_connect(sock: Any, address: Any) -> Any:
        host = address[0] if isinstance(address, tuple) and address else ""
        if host == "192.0.2.1":
            raise ConnectionRefusedError("offline external connect blocked in test")
        return real_orig_connect(sock, address)

    monkeypatch.setattr(_orig, "orig_socket_connect", offline_connect)

    def workload() -> None:
        with open(home_secret, "r", encoding="utf-8") as fp:
            assert fp.read() == "home-secret\n"

        sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        try:
            with pytest.raises(OSError):
                sock.connect(("192.0.2.1", 443))
        finally:
            sock.close()

    run_dir = tmp_path / "run_caps"
    res = _run_session(run_dir, workload, project_root=proj_dir, seed=0, record_manifest=True)
    assert res.status == "pass", res.failure

    manifest = json.loads((run_dir / "manifest.json").read_text(encoding="utf-8"))
    caps = set(manifest["capabilities"])
    assert "fs:home" in caps
    assert "fs:outside_project" in caps
    assert "net:external" in caps

    ext_eps = [ep for ep in manifest["network_endpoints"] if ep["host"] == "192.0.2.1"]
    assert ext_eps == [
        {
            "host": "192.0.2.1",
            "port": 443,
            "direction": "connect",
            "loopback_owned_by_tree": False,
        }
    ]


# ----------------------------------------------------------------------
# 3. Zygote Pre-Import os.fork() Worker Mode (rewindpy.fork_server)
# ----------------------------------------------------------------------


def test_fork_server_rpc_cow_isolation_and_event_hash_parity(tmp_path: Path) -> None:
    if not hasattr(os, "fork") or os.name != "posix":
        pytest.skip("os.fork() requires POSIX")

    proj_dir = tmp_path / "proj"
    proj_dir.mkdir(parents=True, exist_ok=True)
    state_mod = proj_dir / "cow_state_mod.py"
    state_mod.write_text("STATE: list[str] = []\n", encoding="utf-8")

    target_file = proj_dir / "test_fork_target.py"
    target_file.write_text(
        "\n".join(
            [
                "from __future__ import annotations",
                "import threading",
                "import cow_state_mod",
                "",
                "def test_cow_concurrent() -> None:",
                "    print('USER_STDOUT_NOISE')",
                "    assert cow_state_mod.STATE == [], f'leaked STATE: {cow_state_mod.STATE!r}'",
                "    cow_state_mod.STATE.append('visited')",
                "    lock = threading.Lock()",
                "    total = {'n': 0}",
                "    def worker() -> None:",
                "        for _ in range(3):",
                "            with lock:",
                "                total['n'] += 1",
                "    t1 = threading.Thread(target=worker)",
                "    t2 = threading.Thread(target=worker)",
                "    t1.start()",
                "    t2.start()",
                "    t1.join()",
                "    t2.join()",
                "    assert total['n'] == 6",
                "",
            ]
        ),
        encoding="utf-8",
    )

    target_spec = f"{target_file}::test_cow_concurrent"
    run1_dir = tmp_path / "run_fork_1"
    run2_dir = tmp_path / "run_fork_2"
    cfg1_path = _write_json(
        run1_dir / ".worker_config.json",
        _base_config_dict(run1_dir, target_spec, project_root=proj_dir, seed=0),
    )

    proc = subprocess.Popen(
        [
            sys.executable,
            "-m",
            "rewindpy.fork_server",
            "--target-hint",
            "cow_state_mod",
            "--target-hint",
            str(target_file),
            "--project-root",
            str(proj_dir),
        ],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        cwd=str(proj_dir),
    )
    assert proc.stdin is not None and proc.stdout is not None

    try:
        def rpc(payload: dict[str, Any]) -> dict[str, Any]:
            proc.stdin.write(json.dumps(payload) + "\n")  # type: ignore[union-attr]
            proc.stdin.flush()  # type: ignore[union-attr]
            line = proc.stdout.readline()  # type: ignore[union-attr]
            assert line, f"fork_server exited prematurely; stderr={proc.stderr.read() if proc.stderr else ''}"
            assert "USER_STDOUT_NOISE" not in line
            return json.loads(line)

        pong = rpc({"type": "ping"})
        assert pong["ok"] is True
        assert pong["type"] == "pong"
        assert pong["canFork"] is True

        resp1 = rpc({"type": "run", "configPath": str(cfg1_path)})
        resp2 = rpc(
            {
                "type": "run",
                "config": _base_config_dict(run2_dir, target_spec, project_root=proj_dir, seed=1),
            }
        )
        shut = rpc({"type": "shutdown"})
        assert shut == {"ok": True, "type": "shutdown"}
        rc = proc.wait(timeout=15)
        assert rc == 0
        remaining_stdout = proc.stdout.read()
        assert "USER_STDOUT_NOISE" not in remaining_stdout
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=5)

    for resp, rdir in ((resp1, run1_dir), (resp2, run2_dir)):
        assert resp["ok"] is True
        assert resp["mode"] == "fork"
        assert resp["status"] == "pass", resp
        assert resp["exitCode"] == 0
        assert (rdir / ".worker_result.json").is_file()
        assert (rdir / "manifest.json").is_file()
        stdout_log = (rdir / "worker.stdout.log").read_text(encoding="utf-8")
        assert "USER_STDOUT_NOISE" in stdout_log

    # Direct python -m rewindpy.worker with identical config must produce identical eventHash
    direct_dir = tmp_path / "run_direct"
    direct_cfg_path = _write_json(
        direct_dir / ".worker_config.json",
        _base_config_dict(direct_dir, target_spec, project_root=proj_dir, seed=0),
    )
    direct_env = dict(os.environ)
    direct_env["REWIND_CONFIG"] = str(direct_cfg_path)
    direct_proc = subprocess.run(
        [sys.executable, "-m", "rewindpy.worker"],
        cwd=str(proj_dir),
        env=direct_env,
        capture_output=True,
        text=True,
        check=False,
    )
    assert direct_proc.returncode == 0, direct_proc.stderr
    direct_result = json.loads((direct_dir / ".worker_result.json").read_text(encoding="utf-8"))
    assert direct_result["status"] == "pass"
    assert direct_result["eventHash"] == resp1["eventHash"]


def test_fork_server_fallbacks_in_process_and_subprocess(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    proj_dir = tmp_path / "proj"
    proj_dir.mkdir(parents=True, exist_ok=True)
    target_file = proj_dir / "test_simple_target.py"
    target_file.write_text(
        "\n".join(
            [
                "from __future__ import annotations",
                "import threading",
                "",
                "def test_ok() -> None:",
                "    out: list[int] = []",
                "    t = threading.Thread(target=lambda: out.append(1))",
                "    t.start()",
                "    t.join()",
                "    assert out == [1]",
                "",
            ]
        ),
        encoding="utf-8",
    )
    target_spec = f"{target_file}::test_ok"

    was_patched = is_patched()
    monkeypatch.setattr(sys, "path", list(sys.path))

    try:
        # 1. Fresh-exec fallback when fork is disallowed (targets never run inside the server)
        in_proc_dir = tmp_path / "run_in_process"
        in_proc_req = json.dumps(
            {
                "type": "run",
                "config": _base_config_dict(in_proc_dir, target_spec, project_root=proj_dir, seed=0),
            }
        )
        in_stream = io.StringIO(in_proc_req + "\n" + json.dumps({"type": "shutdown"}) + "\n")
        out_stream = io.StringIO()
        rc = fork_server.serve(
            stdin=in_stream,
            stdout=out_stream,
            project_root=proj_dir,
            allow_fork=False,
        )
        assert rc == 0
        lines = [json.loads(ln) for ln in out_stream.getvalue().splitlines() if ln.strip()]
        assert len(lines) == 2
        assert lines[0]["ok"] is True
        assert lines[0]["mode"] == "subprocess_fallback"
        assert lines[0]["status"] == "pass"
        assert (in_proc_dir / ".worker_result.json").is_file()
        assert json.loads((in_proc_dir / ".worker_result.json").read_text(encoding="utf-8"))["status"] == "pass"

        # 2. Subprocess fallback when a live background OS thread exists
        started = _orig.orig_Event()
        stop = _orig.orig_Event()

        def bg_loop() -> None:
            started.set()
            stop.wait(timeout=10.0)

        bg_thread = _orig.orig_Thread(target=bg_loop, daemon=True)
        bg_thread.start()
        assert started.wait(timeout=5.0)
        try:
            sub_dir = tmp_path / "run_subprocess_fallback"
            sub_req = json.dumps(
                {
                    "type": "run",
                    "config": _base_config_dict(sub_dir, target_spec, project_root=proj_dir, seed=0),
                }
            )
            in_stream2 = io.StringIO(sub_req + "\n" + json.dumps({"type": "shutdown"}) + "\n")
            out_stream2 = io.StringIO()
            rc2 = fork_server.serve(
                stdin=in_stream2,
                stdout=out_stream2,
                project_root=proj_dir,
                allow_fork=True,
            )
            assert rc2 == 0
            lines2 = [json.loads(ln) for ln in out_stream2.getvalue().splitlines() if ln.strip()]
            assert len(lines2) == 2
            assert lines2[0]["ok"] is True
            assert lines2[0]["mode"] == "subprocess_fallback"
            assert lines2[0]["status"] == "pass"
            assert (sub_dir / ".worker_result.json").is_file()
            assert json.loads((sub_dir / ".worker_result.json").read_text(encoding="utf-8"))["status"] == "pass"
        finally:
            stop.set()
            bg_thread.join(timeout=5.0)
    finally:
        if not was_patched and is_patched():
            uninstall_patches()


def test_fork_server_check_replay_and_fork_event_hash_parity(tmp_path: Path) -> None:
    if not hasattr(os, "fork") or os.name != "posix":
        pytest.skip("os.fork() requires POSIX")

    proj_dir = tmp_path / "proj"
    proj_dir.mkdir(parents=True, exist_ok=True)
    target_file = proj_dir / "test_fixture_race.py"
    target_file.write_text(
        "\n".join(
            [
                "from __future__ import annotations",
                "import threading",
                "import pytest",
                "",
                "class Counter:",
                "    def __init__(self) -> None:",
                "        self.n = 0",
                "",
                "@pytest.fixture",
                "def counter() -> Counter:",
                "    return Counter()",
                "",
                "def test_shared_counter_race(counter: Counter) -> None:",
                "    def worker() -> None:",
                "        for _ in range(10):",
                "            counter.n += 1",
                "",
                "    t1 = threading.Thread(target=worker)",
                "    t2 = threading.Thread(target=worker)",
                "    t1.start()",
                "    t2.start()",
                "    t1.join()",
                "    t2.join()",
                "    assert counter.n == 20, f'lost update: {counter.n}'",
                "",
            ]
        ),
        encoding="utf-8",
    )
    target_spec = f"{target_file}::test_shared_counter_race"
    run_env = {"REWIND_CLI_PROTOCOL_VERSION": "1", "PYTHONPATH": str(proj_dir)}

    server_env = dict(os.environ)
    server_env["REWIND_PARENT_PID"] = "0"
    server_env["REWIND_STDIN_SENTINEL"] = "0"

    proc = subprocess.Popen(
        [
            sys.executable,
            "-m",
            "rewindpy.fork_server",
            "--project-root",
            str(proj_dir),
        ],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        cwd=str(proj_dir),
        env=server_env,
    )
    assert proc.stdin is not None and proc.stdout is not None

    def make_cfg(
        run_dir: Path,
        *,
        run_id: str,
        mode: str,
        seed: int,
        extra: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        cfg: dict[str, Any] = {
            "runId": run_id,
            "runDir": str(run_dir),
            "mode": mode,
            "strategy": "pct",
            "seed": seed,
            "depth": 3,
            "target": target_spec,
            "projectRoot": str(proj_dir),
        }
        if extra:
            cfg.update(extra)
        return cfg

    try:
        def rpc(payload: dict[str, Any]) -> dict[str, Any]:
            assert proc.stdin is not None and proc.stdout is not None
            proc.stdin.write(json.dumps(payload) + "\n")
            proc.stdin.flush()
            line = proc.stdout.readline()
            assert line, f"fork_server exited prematurely; stderr={proc.stderr.read() if proc.stderr else ''}"
            return json.loads(line)

        pong = rpc({"op": "ping"})
        assert pong["ok"] is True
        assert pong["type"] == "pong"
        assert pong["canFork"] is True

        fail_seed: int | None = None
        fail_dir: Path | None = None
        fail_resp: dict[str, Any] | None = None
        check_extra = {"recordBranchPoints": True}
        for seed in range(30):
            cand_dir = tmp_path / f"fork_check_{seed}"
            resp = rpc(
                {
                    "op": "run",
                    "config": make_cfg(
                        cand_dir,
                        run_id=f"check-{seed}",
                        mode="check",
                        seed=seed,
                        extra=check_extra,
                    ),
                    "env": run_env,
                }
            )
            assert resp["ok"] is True, resp
            assert resp["mode"] == "fork"
            if resp["status"] == "fail":
                fail_seed = seed
                fail_dir = cand_dir
                fail_resp = resp
                break

        assert fail_seed is not None and fail_dir is not None and fail_resp is not None
        assert (fail_dir / ".worker_result.json").is_file()
        assert (fail_dir / "schedule.bin").is_file()
        assert (fail_dir / "events.jsonl").is_file()
        assert int(fail_resp["steps"]) > 1

        bp_payload = json.loads((fail_dir / "branch_points.json").read_text(encoding="utf-8"))
        branch_points = [bp for bp in bp_payload["branchPoints"] if bp.get("alternatives")]
        assert branch_points, f"Expected at least one branch point in {fail_dir / 'branch_points.json'}"
        chosen_bp = branch_points[len(branch_points) // 2]
        fork_step = int(chosen_bp["step"])
        alt_tid = int(chosen_bp["alternatives"][0])

        parent_sched = str(fail_dir / "schedule.bin")
        parent_events = str(fail_dir / "events.jsonl")

        replay_extra: dict[str, Any] = {
            "parentSchedulePath": parent_sched,
            "parentEventsPath": parent_events,
            "turboPrefixUntilStep": max(1, int(fail_resp["steps"]) // 2),
            "passFast": False,
        }
        fork_replay_dir = tmp_path / "fork_replay"
        fork_replay_resp = rpc(
            {
                "op": "run",
                "config": make_cfg(
                    fork_replay_dir,
                    run_id="replay-0",
                    mode="replay",
                    seed=fail_seed,
                    extra=replay_extra,
                ),
                "env": run_env,
            }
        )
        assert fork_replay_resp["ok"] is True, fork_replay_resp
        assert fork_replay_resp["mode"] == "fork"
        assert fork_replay_resp["eventHash"] == fail_resp["eventHash"]

        fork_extra: dict[str, Any] = {
            "parentSchedulePath": parent_sched,
            "parentEventsPath": parent_events,
            "forkFromStep": fork_step,
            "forcedStep": fork_step,
            "forcedTid": alt_tid,
            "turboPrefixUntilStep": fork_step,
            "passFast": True,
        }
        fork_cf_dir = tmp_path / "fork_cf"
        fork_cf_resp = rpc(
            {
                "op": "run",
                "config": make_cfg(
                    fork_cf_dir,
                    run_id="fork-0",
                    mode="fork",
                    seed=fail_seed,
                    extra=fork_extra,
                ),
                "env": run_env,
            }
        )
        assert fork_cf_resp["ok"] is True, fork_cf_resp
        assert fork_cf_resp["mode"] == "fork"

        shut = rpc({"op": "shutdown"})
        assert shut == {"ok": True, "type": "shutdown"}
        assert proc.wait(timeout=15) == 0
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=5)

    def run_cold_worker(run_dir: Path, cfg_dict: dict[str, Any]) -> dict[str, Any]:
        cfg_path = _write_json(run_dir / ".worker_config.json", cfg_dict)
        cold_env = dict(os.environ)
        cold_env.update(run_env)
        cold_env["REWIND_CONFIG"] = str(cfg_path)
        cold_env["REWIND_PARENT_PID"] = "0"
        cold_env["REWIND_STDIN_SENTINEL"] = "0"
        cold_proc = subprocess.run(
            [sys.executable, "-m", "rewindpy.worker"],
            cwd=str(proj_dir),
            env=cold_env,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            check=False,
        )
        res_file = run_dir / ".worker_result.json"
        assert res_file.is_file(), f"cold worker missing result (rc={cold_proc.returncode}): {cold_proc.stderr}"
        return json.loads(res_file.read_text(encoding="utf-8"))

    cold_check_dir = tmp_path / "cold_check"
    cold_check_res = run_cold_worker(
        cold_check_dir,
        make_cfg(cold_check_dir, run_id=f"check-{fail_seed}", mode="check", seed=fail_seed, extra=check_extra),
    )
    cold_replay_dir = tmp_path / "cold_replay"
    cold_replay_res = run_cold_worker(
        cold_replay_dir,
        make_cfg(cold_replay_dir, run_id="replay-0", mode="replay", seed=fail_seed, extra=replay_extra),
    )
    cold_fork_dir = tmp_path / "cold_fork"
    cold_fork_res = run_cold_worker(
        cold_fork_dir,
        make_cfg(cold_fork_dir, run_id="fork-0", mode="fork", seed=fail_seed, extra=fork_extra),
    )

    for label, warm_resp, warm_dir, cold_res in (
        ("check", fail_resp, fail_dir, cold_check_res),
        ("replay", fork_replay_resp, fork_replay_dir, cold_replay_res),
        ("fork", fork_cf_resp, fork_cf_dir, cold_fork_res),
    ):
        warm_disk = json.loads((warm_dir / ".worker_result.json").read_text(encoding="utf-8"))
        for field in ("eventHash", "steps", "status", "failure"):
            assert warm_resp[field] == cold_res[field], f"{label} RPC mismatch on {field}: {warm_resp[field]} != {cold_res[field]}"
            assert warm_disk[field] == cold_res[field], f"{label} disk mismatch on {field}: {warm_disk[field]} != {cold_res[field]}"


# ----------------------------------------------------------------------
# 4. Patch Symmetry
# ----------------------------------------------------------------------


def _snapshot_track12_hooks() -> dict[str, Any]:
    return {
        "builtins.__import__": builtins.__import__,
        "builtins.set": builtins.set,
        "builtins.frozenset": builtins.frozenset,
        "builtins.iter": builtins.iter,
        "builtins.enumerate": builtins.enumerate,
        "os.getenv": os.getenv,
        "os._Environ.__getitem__": os._Environ.__getitem__,  # type: ignore[attr-defined]
        "os._Environ.get": os._Environ.get,  # type: ignore[attr-defined]
        "os._Environ.__contains__": os._Environ.__contains__,  # type: ignore[attr-defined]
        "os.stat": os.stat,
        "os.path.getmtime": os.path.getmtime,
        "datetime.datetime": datetime.datetime,
        "datetime.date": datetime.date,
        "weakref.finalize": weakref.finalize,
        "socket.socket.listen": socket.socket.listen,
        "asyncio.BaseEventLoop.shutdown_asyncgens": asyncio.BaseEventLoop.shutdown_asyncgens,
    }


_ORIG_TRACK12_HOOKS: dict[str, Any] = {
    "builtins.__import__": _orig.orig_builtins_import,
    "builtins.set": _orig.orig_builtins_set,
    "builtins.frozenset": _orig.orig_builtins_frozenset,
    "builtins.iter": _orig.orig_builtins_iter,
    "builtins.enumerate": _orig.orig_builtins_enumerate,
    "os.getenv": _orig.orig_os_getenv,
    "os._Environ.__getitem__": _orig.orig_environ_getitem,
    "os._Environ.get": _orig.orig_environ_get,
    "os._Environ.__contains__": _orig.orig_environ_contains,
    "os.stat": _orig.orig_os_stat,
    "os.path.getmtime": _orig.orig_os_path_getmtime,
    "datetime.datetime": _orig.orig_datetime,
    "datetime.date": _orig.orig_date,
    "weakref.finalize": _orig.orig_weakref_finalize,
    "socket.socket.listen": _orig.orig_socket_listen,
    "asyncio.BaseEventLoop.shutdown_asyncgens": _orig.orig_BaseEventLoop_shutdown_asyncgens,
}


def test_uninstall_patches_restores_all_track12_hooks() -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Active scheduler present (running under --rewind)")

    was_patched = is_patched()
    try:
        if was_patched:
            uninstall_patches()
        assert is_patched() is False

        assert builtins.list is _orig.orig_builtins_list
        assert builtins.tuple is _orig.orig_builtins_tuple
        orig_hooks = _snapshot_track12_hooks()
        for name, expected_orig in _ORIG_TRACK12_HOOKS.items():
            assert orig_hooks[name] is expected_orig, f"{name} unpatched hook does not match _orig"

        install_patches()
        try:
            assert is_patched() is True
            assert builtins.list is _orig.orig_builtins_list
            assert builtins.tuple is _orig.orig_builtins_tuple
            current_hooks = _snapshot_track12_hooks()
            for name, orig_val in orig_hooks.items():
                assert current_hooks[name] is not orig_val, f"{name} was not patched by install_patches()"
        finally:
            uninstall_patches()

        assert is_patched() is False
        assert builtins.list is _orig.orig_builtins_list
        assert builtins.tuple is _orig.orig_builtins_tuple
        restored_hooks = _snapshot_track12_hooks()
        for name, orig_val in orig_hooks.items():
            assert restored_hooks[name] is orig_val, f"{name} was not restored by uninstall_patches()"
            assert restored_hooks[name] is _ORIG_TRACK12_HOOKS[name], f"{name} did not restore to _orig"
    finally:
        if was_patched:
            if not is_patched():
                install_patches()
        elif is_patched():
            uninstall_patches()
