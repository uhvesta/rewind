"""Unit and integration tests for subprocess, multiprocessing, worker protocol, OSS-hunt fixes, and probes."""

from __future__ import annotations

import _thread
import concurrent.futures
import datetime
import functools
import http.server
import importlib.util
import json
import multiprocessing
import multiprocessing.pool
import os
import queue
import subprocess
import sys
import threading
import time
import types
import urllib.request
from pathlib import Path
from typing import Any, Callable
from unittest.mock import MagicMock

import pytest

from rewindpy import _orig
from rewindpy.manifest import capture_static_mutation_snapshot, diff_static_mutation_snapshots
from rewindpy.patch import install_patches, is_patched, uninstall_patches
from rewindpy.protocol import FailureInfo, WorkerResult
from rewindpy.runtime import RewindSession
from rewindpy.scheduler import get_active_scheduler

_PROJECT_ROOT = Path(__file__).resolve().parent.parent


# ---------------------------------------------------------------------------
# Top-level picklable multiprocessing helpers (required for "spawn" context)
# ---------------------------------------------------------------------------


def _mp_square(x: int) -> int:
    return x * x


def _mp_echo_env(key: str) -> str | None:
    return os.environ.get(key)


def _mp_slow_sleep(secs: float) -> int:
    time.sleep(secs)
    return 1


def _mp_sleep_forever(secs: float) -> None:
    time.sleep(secs)


# ---------------------------------------------------------------------------
# Local test helpers
# ---------------------------------------------------------------------------


def _skip_if_active_scheduler() -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")


def _new_session(run_dir: Path, **kwargs: Any) -> RewindSession:
    defaults: dict[str, Any] = {
        "run_dir": run_dir,
        "mode": "run",
        "strategy": "pct",
        "seed": 0,
        "depth": 3,
        "include_paths": [_PROJECT_ROOT],
        "project_root": _PROJECT_ROOT,
    }
    defaults.update(kwargs)
    return RewindSession(**defaults)


def _run_session(run_dir: Path, fn: Callable[[], Any], **kwargs: Any) -> WorkerResult:
    return _new_session(run_dir, **kwargs).run(fn)


def _run_worker_cfg(
    work_dir: Path,
    cfg_payload: dict[str, Any] | str,
    *,
    env_overrides: dict[str, str] | None = None,
    stdin: Any = subprocess.DEVNULL,
    timeout: float = 15.0,
) -> tuple[subprocess.CompletedProcess[str], Path]:
    work_dir.mkdir(parents=True, exist_ok=True)
    cfg_path = work_dir / ".worker_config.json"
    if isinstance(cfg_payload, str):
        cfg_path.write_text(cfg_payload, encoding="utf-8")
        run_dir = work_dir
    else:
        run_dir = Path(cfg_payload["runDir"])
        cfg_path.write_text(json.dumps(cfg_payload), encoding="utf-8")
    env = dict(os.environ)
    env["REWIND_CONFIG"] = str(cfg_path)
    if env_overrides:
        env.update(env_overrides)
    cp = subprocess.run(
        [sys.executable, "-m", "rewindpy.worker"],
        env=env,
        stdin=stdin,
        capture_output=True,
        text=True,
        timeout=timeout,
    )
    return cp, run_dir / ".worker_result.json"


class _PingHandler(http.server.BaseHTTPRequestHandler):
    """Minimal HTTP handler replying with b'pong' and suppressing stderr logs."""

    def do_GET(self) -> None:
        body = b"pong"
        self.send_response(200)
        self.send_header("Content-Type", "text/plain")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
        return


# ---------------------------------------------------------------------------
# 1. Subprocess (Item #4 Part 1)
# ---------------------------------------------------------------------------


def test_subprocess_run_timeout_30_probe() -> None:
    cp = subprocess.run(
        [sys.executable, "-c", "import time; time.sleep(0.05); print('ok')"],
        timeout=30,
        capture_output=True,
        text=True,
    )
    assert cp.returncode == 0
    assert cp.stdout.strip() == "ok"


def test_subprocess_run_timeout_30_session_and_replay(tmp_path: Path) -> None:
    _skip_if_active_scheduler()
    run_dir = tmp_path / "subproc-run"

    def exercise() -> None:
        cp = subprocess.run(
            [sys.executable, "-c", "import time; time.sleep(0.05); print('ok')"],
            timeout=30,
            capture_output=True,
            text=True,
        )
        assert cp.returncode == 0
        assert cp.stdout.strip() == "ok"

    res = _run_session(run_dir, exercise, seed=7)
    assert res.status == "pass", res.failure
    assert res.virtual_time_ns == 0

    rep_dir = tmp_path / "subproc-replay"
    rep = _run_session(
        rep_dir,
        exercise,
        mode="replay",
        seed=7,
        parent_schedule_path=run_dir / "schedule.bin",
    )
    assert rep.status == "pass", rep.failure
    assert rep.event_hash == res.event_hash
    assert (rep_dir / "schedule.bin").read_bytes() == (run_dir / "schedule.bin").read_bytes()


def test_subprocess_run_real_timeout_expires(tmp_path: Path) -> None:
    _skip_if_active_scheduler()
    timed_out = False

    def exercise() -> None:
        nonlocal timed_out
        with pytest.raises(subprocess.TimeoutExpired):
            subprocess.run(
                [sys.executable, "-c", "import time; time.sleep(2.0)"],
                timeout=0.05,
                capture_output=True,
            )
        timed_out = True

    res = _run_session(tmp_path / "subproc-timeout", exercise, seed=3)
    assert res.status == "pass", res.failure
    assert timed_out is True


def test_subprocess_tracked_child_cleaned_up_on_abort(tmp_path: Path) -> None:
    _skip_if_active_scheduler()
    pids: list[int] = []

    def spawn_and_abort() -> None:
        proc = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(30)"])
        pids.append(proc.pid)
        raise RuntimeError("simulated abort")

    res = _run_session(
        tmp_path / "subproc-abort",
        spawn_and_abort,
        seed=1,
        detect_subprocess=False,
    )
    assert res.status == "fail"
    assert len(pids) == 1
    with pytest.raises(ProcessLookupError):
        os.kill(pids[0], 0)


# ---------------------------------------------------------------------------
# 2. Multiprocessing (Item #4 Part 2)
# ---------------------------------------------------------------------------


def test_multiprocessing_spawn_pool_probe() -> None:
    ctx = multiprocessing.get_context("spawn")
    with ctx.Pool(2) as pool:
        assert pool.map(_mp_square, [1, 2, 3, 4]) == [1, 4, 9, 16]


def test_multiprocessing_spawn_pool_imap_queue_pipe_env_and_threadpool(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    _skip_if_active_scheduler()
    monkeypatch.setenv("REWIND_TEST_STRIP_MARKER", "secret-val")
    monkeypatch.setenv("KEEP_NON_REWIND_MARKER", "kept-val")

    def exercise() -> None:
        ctx = multiprocessing.get_context("spawn")

        with ctx.Pool(2) as pool:
            assert list(pool.imap(_mp_square, [2, 3, 5])) == [4, 9, 25]
            async_res = pool.apply_async(_mp_slow_sleep, (2.0,))
            with pytest.raises((multiprocessing.TimeoutError, TimeoutError)):
                async_res.get(timeout=0.05)

        mp_q = ctx.Queue()
        try:
            mp_q.put("msg-1")
            assert mp_q.get(timeout=2.0) == "msg-1"
            with pytest.raises(queue.Empty):
                mp_q.get(timeout=0.05)
        finally:
            mp_q.close()
            mp_q.join_thread()

        sq = ctx.SimpleQueue()
        sq.put(99)
        assert sq.get() == 99

        recv_conn, send_conn = ctx.Pipe(duplex=False)
        try:
            assert recv_conn.poll(0.05) is False
            send_conn.send("pipe-ok")
            assert recv_conn.poll(2.0) is True
            assert recv_conn.recv() == "pipe-ok"
        finally:
            recv_conn.close()
            send_conn.close()

        with ctx.Pool(1) as env_pool:
            assert env_pool.apply(_mp_echo_env, ("REWIND_TEST_STRIP_MARKER",)) is None
            assert env_pool.apply(_mp_echo_env, ("KEEP_NON_REWIND_MARKER",)) == "kept-val"

        with multiprocessing.pool.ThreadPool(2) as tpool:
            assert tpool.map(_mp_square, [1, 2, 3]) == [1, 4, 9]

    res = _run_session(tmp_path / "mp-full", exercise, seed=5)
    assert res.status == "pass", res.failure


def test_multiprocessing_leaked_process_cleaned_up_on_session_exit(tmp_path: Path) -> None:
    _skip_if_active_scheduler()
    pids: list[int] = []

    def spawn_leaked_mp() -> None:
        ctx = multiprocessing.get_context("spawn")
        proc = ctx.Process(target=_mp_sleep_forever, args=(30.0,))
        proc.start()
        assert proc.pid is not None
        pids.append(proc.pid)
        raise RuntimeError("abort before join")

    res = _run_session(tmp_path / "mp-leak", spawn_leaked_mp, seed=2)
    assert res.status == "fail"
    assert len(pids) == 1
    with pytest.raises(ProcessLookupError):
        os.kill(pids[0], 0)


# ---------------------------------------------------------------------------
# 3. Track A Protocol Integration & Unmanaged-Thread Fields
# ---------------------------------------------------------------------------


def test_worker_protocol_version_and_harness_error(tmp_path: Path) -> None:
    target_script = tmp_path / "ok_script.py"
    target_script.write_text("x = 1 + 1\nassert x == 2\n", encoding="utf-8")

    base_cfg = {
        "runId": "proto-ok",
        "runDir": str(tmp_path / "run-ok"),
        "mode": "run",
        "target": str(target_script),
        "targetKind": "script",
        "projectRoot": str(tmp_path),
        "protocolVersion": 1,
    }
    cp_ok, res_ok_path = _run_worker_cfg(tmp_path / "cfg-ok", base_cfg)
    assert cp_ok.returncode == 0, cp_ok.stdout + cp_ok.stderr
    assert json.loads(res_ok_path.read_text(encoding="utf-8"))["status"] == "pass"

    # Unsupported protocolVersion in config
    bad_pv_cfg = dict(base_cfg, runId="proto-bad-cfg", runDir=str(tmp_path / "run-bad-pv"), protocolVersion=99)
    cp_bad_pv, res_bad_pv_path = _run_worker_cfg(tmp_path / "cfg-bad-pv", bad_pv_cfg)
    assert cp_bad_pv.returncode != 0
    assert json.loads(res_bad_pv_path.read_text(encoding="utf-8"))["status"] == "harness_error"

    # Unsupported REWIND_CLI_PROTOCOL_VERSION in environment
    bad_env_cfg = dict(base_cfg, runId="proto-bad-env", runDir=str(tmp_path / "run-bad-env"))
    cp_bad_env, res_bad_env_path = _run_worker_cfg(
        tmp_path / "cfg-bad-env",
        bad_env_cfg,
        env_overrides={"REWIND_CLI_PROTOCOL_VERSION": "99"},
    )
    assert cp_bad_env.returncode != 0
    assert json.loads(res_bad_env_path.read_text(encoding="utf-8"))["status"] == "harness_error"

    # Malformed JSON config
    cp_malformed, res_malformed_path = _run_worker_cfg(tmp_path / "cfg-malformed", "{not-valid-json")
    assert cp_malformed.returncode != 0
    assert json.loads(res_malformed_path.read_text(encoding="utf-8"))["status"] == "harness_error"

    # FailureInfo location normalization
    with_loc = FailureInfo(kind="exception", message="boom", location="app.py:42").to_dict()
    assert with_loc["location"] == {"file": "app.py", "line": 42, "function": ""}
    without_loc = FailureInfo(kind="exception", message="boom", location=None).to_dict()
    assert without_loc["location"] is None


def test_worker_result_unmanaged_threads_observed_and_omitted_when_zero(tmp_path: Path) -> None:
    clean_script = tmp_path / "clean_script.py"
    clean_script.write_text("val = 40 + 2\nassert val == 42\n", encoding="utf-8")

    clean_cfg = {
        "runId": "unmanaged-zero",
        "runDir": str(tmp_path / "run-clean"),
        "mode": "run",
        "target": str(clean_script),
        "targetKind": "script",
        "projectRoot": str(tmp_path),
    }
    cp_clean, res_clean_path = _run_worker_cfg(tmp_path / "cfg-clean", clean_cfg)
    assert cp_clean.returncode == 0, cp_clean.stdout + cp_clean.stderr
    clean_data = json.loads(res_clean_path.read_text(encoding="utf-8"))
    assert clean_data["status"] == "pass"
    assert "unmanagedThreadsObserved" not in clean_data
    assert "unmanagedThreadNames" not in clean_data

    unmanaged_script = tmp_path / "unmanaged_script.py"
    unmanaged_script.write_text(
        """
import _thread
from rewindpy._orig import orig_Event

done = orig_Event()

def rogue() -> None:
    x = 1 + 2
    done.set()
    _ = x

_thread.start_new_thread(rogue, ())
done.wait(timeout=2.0)
""".lstrip(),
        encoding="utf-8",
    )
    unmanaged_cfg = {
        "runId": "unmanaged-hit",
        "runDir": str(tmp_path / "run-unmanaged"),
        "mode": "run",
        "target": str(unmanaged_script),
        "targetKind": "script",
        "projectRoot": str(tmp_path),
        "unmanagedBlockMs": 1000,
    }
    cp_unmanaged, res_unmanaged_path = _run_worker_cfg(tmp_path / "cfg-unmanaged", unmanaged_cfg)
    assert cp_unmanaged.returncode != 0
    unmanaged_data = json.loads(res_unmanaged_path.read_text(encoding="utf-8"))
    assert unmanaged_data["status"] == "unmanaged_error"
    assert unmanaged_data["unmanagedThreadsObserved"] >= 1
    names = unmanaged_data["unmanagedThreadNames"]
    assert isinstance(names, list) and len(names) >= 1
    assert all(isinstance(n, str) and n and "watchdog" not in n.lower() for n in names)


# ---------------------------------------------------------------------------
# 4. OSS-Hunt Python Gaps
# ---------------------------------------------------------------------------


def test_static_mutation_magicmock_no_crash(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    mod_file = tmp_path / "mock_and_cache_mod.py"
    mod_file.write_text(
        """
import functools
from unittest.mock import MagicMock

global_mock = MagicMock()

@functools.lru_cache(maxsize=16)
def cached_double(x: int) -> int:
    return x * 2
""".lstrip(),
        encoding="utf-8",
    )
    mod_name = "_rewind_test_mock_and_cache_mod"
    spec = importlib.util.spec_from_file_location(mod_name, str(mod_file))
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    monkeypatch.setitem(sys.modules, mod_name, mod)
    spec.loader.exec_module(mod)

    before = capture_static_mutation_snapshot(tmp_path)
    assert mod.cached_double(21) == 42
    assert mod.global_mock.mock_calls == []
    after = capture_static_mutation_snapshot(tmp_path)

    mutations = diff_static_mutation_snapshots(before, after, "TestStaticMock")
    assert mod.global_mock.mock_calls == []
    assert any("cached_double" in m and "lru_cache" in m for m in mutations), mutations


def test_stdin_sentinel_devnull_and_regular_file_not_137_while_pipe_eof_is_137(tmp_path: Path) -> None:
    quick_script = tmp_path / "quick_ok.py"
    quick_script.write_text("assert 1 + 1 == 2\n", encoding="utf-8")

    # 1) stdin=DEVNULL -> exits 0
    cfg_devnull = {
        "runId": "stdin-devnull",
        "runDir": str(tmp_path / "run-devnull"),
        "mode": "run",
        "target": str(quick_script),
        "targetKind": "script",
        "projectRoot": str(tmp_path),
    }
    cp_devnull, _ = _run_worker_cfg(
        tmp_path / "cfg-devnull",
        cfg_devnull,
        env_overrides={"REWIND_STDIN_SENTINEL": "1"},
        stdin=subprocess.DEVNULL,
    )
    assert cp_devnull.returncode == 0, cp_devnull.stdout + cp_devnull.stderr

    # 2) stdin=<regular file> -> exits 0
    reg_file = tmp_path / "stdin_regular.txt"
    reg_file.write_text("input-data\n", encoding="utf-8")
    cfg_file = dict(cfg_devnull, runId="stdin-file", runDir=str(tmp_path / "run-file"))
    with reg_file.open("rb") as fp:
        cp_file, _ = _run_worker_cfg(
            tmp_path / "cfg-file",
            cfg_file,
            env_overrides={"REWIND_STDIN_SENTINEL": "1"},
            stdin=fp,
        )
    assert cp_file.returncode == 0, cp_file.stdout + cp_file.stderr

    # 3) stdin=PIPE closed after worker starts -> exits 137
    ready_marker = tmp_path / "worker_ready.txt"
    wait_script = tmp_path / "wait_stdin_eof.py"
    wait_script.write_text(
        f"""
from pathlib import Path
from rewindpy._orig import orig_sleep

Path({str(ready_marker)!r}).write_text("ready", encoding="utf-8")
orig_sleep(5.0)
""".lstrip(),
        encoding="utf-8",
    )
    pipe_dir = tmp_path / "cfg-pipe"
    pipe_dir.mkdir(parents=True, exist_ok=True)
    pipe_cfg_path = pipe_dir / ".worker_config.json"
    pipe_cfg_path.write_text(
        json.dumps(
            {
                "runId": "stdin-pipe",
                "runDir": str(tmp_path / "run-pipe"),
                "mode": "run",
                "target": str(wait_script),
                "targetKind": "script",
                "projectRoot": str(tmp_path),
                "unmanagedBlockMs": 10000,
            }
        ),
        encoding="utf-8",
    )
    env = dict(os.environ)
    env["REWIND_CONFIG"] = str(pipe_cfg_path)
    env["REWIND_STDIN_SENTINEL"] = "1"
    proc = subprocess.Popen(
        [sys.executable, "-m", "rewindpy.worker"],
        env=env,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    try:
        deadline = time.monotonic() + 5.0
        while not ready_marker.exists() and time.monotonic() < deadline:
            if proc.poll() is not None:
                break
            time.sleep(0.02)
        assert ready_marker.exists(), "Worker did not signal readiness before pipe close"
        assert proc.stdin is not None
        proc.stdin.close()
        rc = proc.wait(timeout=5.0)
        assert rc == 137
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=2.0)


def test_spurious_wakeups_allows_concurrent_futures_future_result(tmp_path: Path) -> None:
    _skip_if_active_scheduler()

    def exercise() -> None:
        def work(n: int) -> int:
            time.sleep(0.01)
            return n * 3

        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            futs = [pool.submit(work, i) for i in range(4)]
            results = [f.result(timeout=5.0) for f in futs]
            assert results == [0, 3, 6, 9]
            immediate = pool.submit(lambda: 99)
            assert immediate.result() == 99

    for seed in range(11):
        res = _run_session(
            tmp_path / f"spurious-{seed}",
            exercise,
            seed=seed,
            spurious_wakeups=True,
        )
        assert res.status == "pass", f"seed={seed} failed: {res.failure}"


def test_worker_direct_nodeid_setup_and_teardown_method_signatures(tmp_path: Path) -> None:
    log_path = tmp_path / "lifecycle.log"
    test_file = tmp_path / "test_lifecycle_sigs.py"
    test_file.write_text(
        f"""
from pathlib import Path

LOG_PATH = Path({str(log_path)!r})

def _append(entry: str) -> None:
    prev = LOG_PATH.read_text(encoding="utf-8") if LOG_PATH.exists() else ""
    LOG_PATH.write_text(prev + entry + "\\n", encoding="utf-8")


class TestZeroArg:
    def setup_method(self) -> None:
        _append("zero:setup")

    def teardown_method(self) -> None:
        _append("zero:teardown")

    def test_ok(self) -> None:
        _append("zero:test")


class TestOneArg:
    def setup_method(self, method) -> None:
        _append(f"one:setup:{{method.__name__}}")

    def teardown_method(self, method) -> None:
        _append(f"one:teardown:{{method.__name__}}")

    def test_ok(self) -> None:
        _append("one:test")
""".lstrip(),
        encoding="utf-8",
    )

    for idx, nodeid in enumerate(
        (f"{test_file}::TestZeroArg::test_ok", f"{test_file}::TestOneArg::test_ok")
    ):
        cfg = {
            "runId": f"nodeid-{idx}",
            "runDir": str(tmp_path / f"run-{idx}"),
            "mode": "run",
            "target": nodeid,
            "targetKind": "pytest",
            "projectRoot": str(tmp_path),
        }
        cp, res_path = _run_worker_cfg(tmp_path / f"cfg-{idx}", cfg)
        assert cp.returncode == 0, cp.stdout + cp.stderr
        assert json.loads(res_path.read_text(encoding="utf-8"))["status"] == "pass"

    assert log_path.read_text(encoding="utf-8").splitlines() == [
        "zero:setup",
        "zero:test",
        "zero:teardown",
        "one:setup:test_ok",
        "one:test",
        "one:teardown:test_ok",
    ]


def test_freezegun_metaclass_conflict_guard(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    _skip_if_active_scheduler()
    was_patched = is_patched()
    uninstall_patches()
    try:
        monkeypatch.setitem(sys.modules, "freezegun", types.ModuleType("freezegun"))
        install_patches()

        class FakeDateMeta(type):
            pass

        class FakeDatetimeMeta(FakeDateMeta):
            pass

        class FakeDate(datetime.date, metaclass=FakeDateMeta):
            pass

        class FakeDatetime(datetime.datetime, metaclass=FakeDatetimeMeta):
            pass

        assert issubclass(FakeDate, datetime.date)
        assert issubclass(FakeDatetime, datetime.datetime)

        captured_now: list[str] = []

        def read_now() -> None:
            captured_now.append(datetime.datetime.now(datetime.timezone.utc).isoformat())

        res1 = _run_session(tmp_path / "fg-1", read_now, seed=11)
        res2 = _run_session(tmp_path / "fg-2", read_now, seed=11)
        assert res1.status == "pass", res1.failure
        assert res2.status == "pass", res2.failure
        assert len(captured_now) == 2 and captured_now[0] == captured_now[1]

        uninstall_patches()
        assert datetime.date is _orig.orig_date
        assert datetime.datetime is _orig.orig_datetime

        # Pre-patched custom-metaclass datetime.date must not be clobbered by install/uninstall
        class CustomDateMeta(type):
            pass

        class CustomDate(_orig.orig_date, metaclass=CustomDateMeta):  # type: ignore[misc]
            pass

        datetime.date = CustomDate  # type: ignore[misc]
        try:
            install_patches()
            assert datetime.date is CustomDate
            uninstall_patches()
            assert datetime.date is CustomDate
        finally:
            datetime.date = _orig.orig_date  # type: ignore[misc]
    finally:
        uninstall_patches()
        monkeypatch.undo()
        if was_patched:
            install_patches()


# ---------------------------------------------------------------------------
# 5. ThreadPoolExecutor and http.server Probes
# ---------------------------------------------------------------------------


def test_threadpoolexecutor_probe() -> None:
    with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
        results = list(pool.map(lambda x: x + 10, [1, 2, 3, 4]))
        assert results == [11, 12, 13, 14]


def test_http_server_roundtrip_probe() -> None:
    srv = http.server.HTTPServer(("127.0.0.1", 0), _PingHandler)
    port = int(srv.server_address[1])
    t = threading.Thread(target=srv.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True)
    t.start()
    try:
        with urllib.request.urlopen(f"http://127.0.0.1:{port}/", timeout=5.0) as resp:
            assert resp.status == 200
            assert resp.read() == b"pong"
    finally:
        srv.shutdown()
        srv.server_close()
        t.join(timeout=5.0)


def test_http_server_async_wait_bug_reproduces(tmp_path: Path) -> None:
    _skip_if_active_scheduler()

    def buggy_server_client_race() -> None:
        state: dict[str, Any] = {"port": None, "srv": None}
        stop_event = threading.Event()

        def run_server() -> None:
            srv = http.server.HTTPServer(("127.0.0.1", 0), _PingHandler)
            srv.timeout = 0.05
            state["srv"] = srv
            state["port"] = int(srv.server_address[1])
            try:
                while not stop_event.is_set():
                    srv.handle_request()
            finally:
                srv.server_close()

        t = threading.Thread(target=run_server, daemon=True)
        t.start()
        try:
            # Missing readiness synchronization: client reads port before server binds on some schedules.
            port = state["port"]
            assert port is not None, "HTTPServer port not bound before client request"
            with urllib.request.urlopen(f"http://127.0.0.1:{port}/", timeout=2.0) as resp:
                assert resp.read() == b"pong"
        finally:
            stop_event.set()
            t.join(timeout=2.0)

    failing_seed: int | None = None
    failing_res: WorkerResult | None = None
    failing_dir: Path | None = None
    for seed in range(20):
        rdir = tmp_path / f"http-race-{seed}"
        res = _run_session(rdir, buggy_server_client_race, seed=seed, strategy="pct", depth=3)
        if res.status == "fail" and res.failure is not None and res.failure.kind == "assertion":
            failing_seed = seed
            failing_res = res
            failing_dir = rdir
            break

    assert failing_seed is not None and failing_res is not None and failing_dir is not None
    assert "HTTPServer port not bound" in failing_res.failure.message
    rep_dir = tmp_path / "http-race-replay"
    rep = _run_session(
        rep_dir,
        buggy_server_client_race,
        mode="replay",
        seed=failing_seed,
        strategy="pct",
        depth=3,
        parent_schedule_path=failing_dir / "schedule.bin",
    )
    assert rep.status == "fail"
    assert rep.event_hash == failing_res.event_hash
    assert (rep_dir / "schedule.bin").read_bytes() == (failing_dir / "schedule.bin").read_bytes()
