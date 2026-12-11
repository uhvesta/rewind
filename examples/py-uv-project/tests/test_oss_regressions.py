"""Regression tests for stdlib compatibility bugs uncovered during OSS testing."""

from __future__ import annotations

import json
import os
import queue
import subprocess
import sys
import threading
import wsgiref.headers
from pathlib import Path

import pytest

import rewindpy
from rewindpy.patch import RewindRLock, RewindThread, install_patches, is_patched, uninstall_patches
from rewindpy.runtime import RewindSession
from rewindpy.scheduler import get_active_scheduler


@rewindpy.check(seeds=20, strategy="pct", depth=3)
def test_current_thread_and_enumerate_in_managed_thread() -> None:
    observed: dict[str, object] = {}
    entered = threading.Event()
    release = threading.Event()

    def worker() -> None:
        ct = threading.current_thread()
        observed["ct"] = ct
        observed["name"] = ct.name
        observed["ident"] = ct.ident
        observed["in_enum"] = ct in threading.enumerate()
        entered.set()
        release.wait(timeout=5.0)

    t = threading.Thread(target=worker, name="worker-alpha")
    t.start()
    assert entered.wait(timeout=5.0)
    assert t in threading.enumerate()
    release.set()
    t.join()

    assert observed["ct"] is t
    assert observed["name"] == "worker-alpha"
    assert observed["ident"] is not None
    assert observed["in_enum"] is True
    assert t not in threading.enumerate()


@rewindpy.check(seeds=10, strategy="pct", depth=2)
def test_rlock_recursion_count() -> None:
    rl = threading.RLock()
    assert rl._recursion_count() == 0  # type: ignore[attr-defined]
    other_count: list[int] = []

    with rl:
        assert rl._recursion_count() == 1  # type: ignore[attr-defined]
        with rl:
            assert rl._recursion_count() == 2  # type: ignore[attr-defined]
        assert rl._recursion_count() == 1  # type: ignore[attr-defined]

        def probe() -> None:
            other_count.append(rl._recursion_count())  # type: ignore[attr-defined]

        t = threading.Thread(target=probe)
        t.start()
        t.join()

    assert rl._recursion_count() == 0  # type: ignore[attr-defined]
    assert other_count == [0]


@rewindpy.check(seeds=30, strategy="pct", depth=3)
def test_condition_with_non_reentrant_lock_no_lost_wakeup() -> None:
    lock = threading.Lock()
    cond = threading.Condition(lock)
    waiting = threading.Event()
    done = False
    result: list[str] = []

    def waiter() -> None:
        with lock:
            while not done:
                waiting.set()
                assert cond.wait(timeout=5.0)
            result.append("woken")

    t = threading.Thread(target=waiter)
    t.start()
    assert waiting.wait(timeout=5.0)
    with lock:
        done = True
        cond.notify_all()
    t.join(timeout=5.0)
    assert not t.is_alive()
    assert result == ["woken"]


def test_queue_classes_subscriptable_after_install_patches() -> None:
    install_patches()
    for q_cls in (queue.Queue, queue.LifoQueue, queue.PriorityQueue, queue.SimpleQueue):
        alias = q_cls[int]  # type: ignore[index]
        assert alias is not None


def test_dummy_thread_compatible_with_rewind_thread() -> None:
    install_patches()
    assert isinstance(RewindThread()._started, object)
    assert hasattr(RewindThread()._started, "set")
    assert hasattr(RewindRLock(), "_recursion_count")


def test_no_pytest_assert_rewrite_warning_when_preimported() -> None:
    assert "PYTEST_DONT_REWRITE" in (rewindpy.__doc__ or "")
    rc = pytest.main(["-q", "--no-header", "--no-summary", "-W", "error", "--version"])
    assert rc == 0


def test_wsgiref_headers_type_list_under_all_deterministic(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    was_patched = is_patched()
    try:
        install_patches()
        assert type([]) is list
        assert type(list()) is list

        def run_headers() -> None:
            assert type([]) is list
            assert type(list()) is list
            h1 = wsgiref.headers.Headers([])
            h2 = wsgiref.headers.Headers([("X-Test", "1")])
            assert len(h1) == 0
            assert h2["X-Test"] == "1"

        res = RewindSession(
            run_dir=tmp_path / "wsgiref_session",
            mode="check",
            strategy="pct",
            seed=0,
            project_root=tmp_path,
            include_paths=[tmp_path],
            collection_shuffle=True,
            listdir_shuffle=True,
            detect_races=True,
            detect_lock_cycles=True,
            check_state_leak=True,
            check_static_mutation=True,
            detect_check_then_act=True,
            detect_port_leaks=True,
            detect_fragile_asserts=True,
            detect_temp_collisions=True,
            spurious_wakeups=True,
        ).run(run_headers)
        assert res.status == "pass", res.failure
    finally:
        if not was_patched and is_patched():
            uninstall_patches()

    test_file = tmp_path / "test_wsgiref_cli.py"
    test_file.write_text(
        "\n".join(
            [
                "import wsgiref.headers",
                "",
                "def test_headers_empty():",
                "    assert type([]) is list",
                "    h = wsgiref.headers.Headers([])",
                "    assert len(h) == 0",
                "",
            ]
        ),
        encoding="utf-8",
    )
    proc = subprocess.run(
        [
            sys.executable,
            "-m",
            "pytest",
            str(test_file),
            "--rewind",
            "--rewind-seeds",
            "2",
            "--rewind-collection-shuffle",
            "--rewind-listdir-shuffle",
            "--rewind-detect-races",
            "--rewind-detect-lock-cycles",
            "--rewind-check-state-leak",
        ],
        cwd=str(tmp_path),
        capture_output=True,
        text=True,
        check=False,
    )
    assert proc.returncode == 0, f"stdout:\n{proc.stdout}\nstderr:\n{proc.stderr}"


def test_worker_failing_pytest_emits_short_traceback_and_passing_quiet(tmp_path: Path) -> None:
    test_file = tmp_path / "test_worker_tb.py"
    test_file.write_text(
        "\n".join(
            [
                "from pathlib import Path",
                "",
                "def test_ok() -> None:",
                "    assert 1 + 1 == 2",
                "",
                "def test_fail_with_fixture(tmp_path: Path) -> None:",
                "    assert tmp_path.exists()",
                "    actual_val = 42",
                "    assert actual_val == 99, 'mismatch'",
                "",
                "def test_fail_direct() -> None:",
                "    assert 1 == 2, 'direct mismatch'",
                "",
            ]
        ),
        encoding="utf-8",
    )

    def invoke_worker(name: str, func_name: str) -> tuple[subprocess.CompletedProcess[str], dict[str, object]]:
        run_dir = tmp_path / f"run_{name}"
        run_dir.mkdir(parents=True, exist_ok=True)
        cfg_path = run_dir / ".worker_config.json"
        cfg_path.write_text(
            json.dumps(
                {
                    "runId": f"tb-{name}",
                    "runDir": str(run_dir),
                    "mode": "run",
                    "strategy": "pct",
                    "seed": 0,
                    "target": f"{test_file}::{func_name}",
                    "projectRoot": str(tmp_path),
                },
                indent=2,
            )
            + "\n",
            encoding="utf-8",
        )
        env = dict(os.environ)
        env["REWIND_CONFIG"] = str(cfg_path)
        env["REWIND_PARENT_PID"] = "0"
        env["REWIND_STDIN_SENTINEL"] = "0"
        proc = subprocess.run(
            [sys.executable, "-m", "rewindpy.worker"],
            cwd=str(tmp_path),
            env=env,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            check=False,
        )
        res = json.loads((run_dir / ".worker_result.json").read_text(encoding="utf-8"))
        return proc, res

    ok_proc, ok_res = invoke_worker("ok", "test_ok")
    assert ok_proc.returncode == 0, ok_proc.stderr
    assert ok_res["status"] == "pass"
    assert "Traceback" not in ok_proc.stdout
    assert "FAILURES" not in ok_proc.stdout
    assert "AssertionError" not in ok_proc.stdout

    fix_proc, fix_res = invoke_worker("fixture", "test_fail_with_fixture")
    assert fix_proc.returncode == 1
    assert fix_res["status"] == "fail"
    assert "test_fail_with_fixture" in fix_proc.stdout
    assert "AssertionError" in fix_proc.stdout
    assert "mismatch" in fix_proc.stdout

    dir_proc, dir_res = invoke_worker("direct", "test_fail_direct")
    assert dir_proc.returncode == 1
    assert dir_res["status"] == "fail"
    assert "test_fail_direct" in dir_proc.stdout
    assert "AssertionError" in dir_proc.stdout
    assert "direct mismatch" in dir_proc.stdout
