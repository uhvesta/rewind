"""Regression tests for Wave U Carbon audit fixes U-PY-01 through U-PY-08."""

from __future__ import annotations

import asyncio
import hashlib
import json
import os
import subprocess
import sys
import textwrap
import threading
import time
from pathlib import Path
from typing import Any

import pytest

from rewindpy import _orig, fork_server, patch, protocol, pytest_plugin, runtime, stacklet, worker


SRC_ROOT = str(Path(worker.__file__).resolve().parents[1])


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


def _serve_fork_rpc(proj_root: Path, requests: list[dict[str, Any]], *, allow_fork: bool = True) -> list[dict[str, Any]]:
    import io

    lines = [json.dumps(req) for req in requests] + [json.dumps({"op": "shutdown"})]
    out = io.StringIO()
    rc = fork_server.serve(
        stdin=io.StringIO("\n".join(lines) + "\n"),
        stdout=out,
        project_root=proj_root,
        allow_fork=allow_fork,
    )
    assert rc == 0
    responses = [json.loads(ln) for ln in out.getvalue().splitlines() if ln.strip()]
    assert responses and responses[-1].get("type") == "shutdown"
    return responses[:-1]


# ---------------------------------------------------------------------------
# U-PY-01: Checkpoint probes with omitted probes preserve replay artifacts
# ---------------------------------------------------------------------------


@pytest.mark.skipif(os.name != "posix" or not hasattr(os, "fork"), reason="requires POSIX os.fork")
def test_u_py_01_checkpoint_omitted_probes_preserves_artifacts(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    if stacklet.os_thread_count() is None:
        pytest.skip("OS thread count unavailable on this platform")

    monkeypatch.setenv("REWIND_WALL_TIMEOUT_MS", "15000")
    target = _write_file(
        tmp_path,
        "test_ckpt_single.py",
        """
        import threading

        def test_locks():
            lk = threading.Lock()
            acc = [0]
            def worker():
                for _ in range(3):
                    with lk:
                        acc[0] += 1
            t = threading.Thread(target=worker)
            for _ in range(3):
                with lk:
                    acc[0] += 1
            t.start()
            t.join()
            assert acc[0] == 6
        """,
    )
    run_dir = tmp_path / "single_probe_run"
    slot_file = tmp_path / "slots.bin"
    cfg = {
        "runId": "u-py-01",
        "runDir": str(run_dir),
        "mode": "run",
        "strategy": "pct",
        "seed": 3,
        "target": f"{target}::test_locks",
        "targetKind": "pytest",
        "projectRoot": str(tmp_path),
        "unmanagedBlockMs": 0,
    }

    (resp,) = _serve_fork_rpc(
        tmp_path,
        [
            {
                "op": "fork_at_step",
                "config": cfg,
                "checkpointStep": 2,
                "probeOutcomePath": str(slot_file),
                "probeOutcomeSlot": 0,
            }
        ],
    )
    assert resp["ok"] is True
    assert resp["usedMidExecFork"] is True
    assert len(resp["probes"]) == 1
    probe = resp["probes"][0]
    assert probe["status"] == "pass", probe

    events_path = run_dir / "events.jsonl"
    sched_path = run_dir / "schedule.bin"
    manifest_path = run_dir / "manifest.json"
    assert events_path.is_file()
    assert sched_path.is_file()
    assert manifest_path.is_file()

    raw_events = events_path.read_bytes()
    parsed_events = [json.loads(line) for line in raw_events.decode("utf-8").splitlines() if line.strip()]
    assert parsed_events[-1]["kind"] == "RUN_END"
    assert parsed_events[-1]["op"] == "pass"
    assert len(parsed_events) == probe["eventCount"]
    assert f"sha256:{hashlib.sha256(raw_events).hexdigest()}" == probe["eventHash"]

    _hdr, decisions = protocol.read_schedule_bin(sched_path)
    assert len(decisions) == probe["steps"]

    # Manifest must remain valid JSON and probe outcome slot must not be overwritten by parent abort.
    json.loads(manifest_path.read_text(encoding="utf-8"))
    po = protocol.read_probe_outcome(slot_file, slot_index=0)
    assert po.status == "pass"

    # Artifacts must replay cleanly with identical schedule decisions and canonical execution events.
    replay_dir = tmp_path / "replay_check"
    replay_cfg = dict(cfg)
    replay_cfg.update(
        {
            "runId": "u-py-01-replay",
            "runDir": str(replay_dir),
            "mode": "replay",
            "parentSchedulePath": str(sched_path),
            "parentEventsPath": str(events_path),
        }
    )
    (replay_resp,) = _serve_fork_rpc(tmp_path, [{"op": "run", "config": replay_cfg}])
    assert replay_resp["ok"] is True, replay_resp
    assert replay_resp["status"] == "pass", replay_resp
    assert replay_resp["steps"] == probe["steps"]

    _rep_hdr, rep_decisions = protocol.read_schedule_bin(replay_dir / "schedule.bin")
    assert rep_decisions == decisions

    rep_raw_events = (replay_dir / "events.jsonl").read_bytes()
    assert f"sha256:{hashlib.sha256(rep_raw_events).hexdigest()}" == replay_resp["eventHash"]
    rep_events = [json.loads(line) for line in rep_raw_events.decode("utf-8").splitlines() if line.strip()]
    assert [e for e in rep_events if e.get("op") != "replay.reseed"] == [
        e for e in parsed_events if e.get("op") != "replay.reseed"
    ]


# ---------------------------------------------------------------------------
# U-PY-02: Checkpoint probes with open user FDs refuse mid-exec fork
# ---------------------------------------------------------------------------


@pytest.mark.skipif(os.name != "posix" or not hasattr(os, "fork"), reason="requires POSIX os.fork")
def test_u_py_02_checkpoint_refuses_mid_exec_fork_when_user_fds_open(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    if stacklet.os_thread_count() is None:
        pytest.skip("OS thread count unavailable on this platform")

    monkeypatch.setenv("REWIND_WALL_TIMEOUT_MS", "15000")
    data_file = tmp_path / "shared_offset.txt"
    data_file.write_text("line1\nline2\nline3\n", encoding="utf-8")

    # 1. Open file across checkpoint step with 2 probes -> must fall back (usedMidExecFork=False)
    #    so neither probe shares kernel file offsets with the other.
    open_target = _write_file(
        tmp_path,
        "test_open_fd.py",
        f"""
        import threading

        DATA_PATH = {str(data_file)!r}

        def test_read_across_checkpoint():
            lk = threading.Lock()
            with open(DATA_PATH, "r", encoding="utf-8") as fp:
                first = fp.readline()
                assert first == "line1\\n"
                for _ in range(4):
                    with lk:
                        pass
                rest = fp.readlines()
                assert rest == ["line2\\n", "line3\\n"], f"Unexpected shared offset read: {{rest!r}}"
        """,
    )
    p1_dir = tmp_path / "open_p1"
    p2_dir = tmp_path / "open_p2"
    cfg_open = {
        "runId": "u-py-02-open",
        "runDir": str(tmp_path / "open_base"),
        "mode": "run",
        "strategy": "pct",
        "seed": 1,
        "target": f"{open_target}::test_read_across_checkpoint",
        "targetKind": "pytest",
        "projectRoot": str(tmp_path),
        "unmanagedBlockMs": 0,
    }
    (resp_open,) = _serve_fork_rpc(
        tmp_path,
        [
            {
                "op": "fork_at_step",
                "config": cfg_open,
                "checkpointStep": 2,
                "probes": [
                    {"seed": 1, "runDir": str(p1_dir)},
                    {"seed": 2, "runDir": str(p2_dir)},
                ],
            }
        ],
    )
    assert resp_open["ok"] is True
    assert resp_open["usedMidExecFork"] is False
    assert [p["status"] for p in resp_open["probes"]] == ["pass", "pass"], resp_open

    # 2. Closed file before checkpoint -> mid-exec fork IS eligible.
    closed_target = _write_file(
        tmp_path,
        "test_closed_fd.py",
        f"""
        import threading

        DATA_PATH = {str(data_file)!r}

        def test_closed_before_checkpoint():
            with open(DATA_PATH, "r", encoding="utf-8") as fp:
                assert fp.readline() == "line1\\n"
            lk = threading.Lock()
            for _ in range(4):
                with lk:
                    pass
        """,
    )
    cfg_closed = {
        "runId": "u-py-02-closed",
        "runDir": str(tmp_path / "closed_base"),
        "mode": "run",
        "strategy": "pct",
        "seed": 1,
        "target": f"{closed_target}::test_closed_before_checkpoint",
        "targetKind": "pytest",
        "projectRoot": str(tmp_path),
        "unmanagedBlockMs": 0,
    }
    (resp_closed,) = _serve_fork_rpc(
        tmp_path,
        [
            {
                "op": "fork_at_step",
                "config": cfg_closed,
                "checkpointStep": 2,
                "probes": [
                    {"seed": 1, "runDir": str(tmp_path / "closed_p1")},
                    {"seed": 2, "runDir": str(tmp_path / "closed_p2")},
                ],
            }
        ],
    )
    assert resp_closed["ok"] is True
    assert resp_closed["usedMidExecFork"] is True
    assert [p["status"] for p in resp_closed["probes"]] == ["pass", "pass"]

    # 3. Direct scheduler/stacklet check with open vs closed user FD.
    baseline = stacklet.list_open_fds()
    assert baseline is not None
    assert stacklet.can_fork_mid_execution(allowed_fds=baseline) is True
    with open(data_file, "r", encoding="utf-8"):
        assert stacklet.can_fork_mid_execution(allowed_fds=baseline) is False
    assert stacklet.can_fork_mid_execution(allowed_fds=baseline) is True


# ---------------------------------------------------------------------------
# U-PY-03: Warm fork_server never pre-imports target test modules
# ---------------------------------------------------------------------------


@pytest.mark.skipif(os.name != "posix" or not hasattr(os, "fork"), reason="requires POSIX os.fork")
def test_u_py_03_warm_fork_server_never_preimports_target_module(tmp_path: Path) -> None:
    target = _write_file(
        tmp_path,
        "smoke.py",
        """
        import os
        import threading
        from time import sleep

        MODE = os.environ.get("WAVE_U_MODE", "unset")
        MOD_LOCK = threading.Lock()

        def test_x():
            expected = os.environ["WAVE_U_EXPECTED"]
            assert MODE == expected, f"MODE={MODE!r} != {expected!r}"
            assert type(MOD_LOCK).__name__ == "RewindLock"
            sleep(0.05)
        """,
    )

    # Unit check: _preimport_target_hints must never load smoke.py regardless of filename/nodeid.
    sys.modules.pop("smoke", None)
    fork_server._preimport_target_hints(["smoke.py::test_x", str(target), "smoke"], tmp_path)
    assert "smoke" not in sys.modules

    proc = subprocess.Popen(
        [
            sys.executable,
            "-m",
            "rewindpy.fork_server",
            "--project-root",
            str(tmp_path),
            "--target-hint",
            "smoke.py::test_x",
        ],
        cwd=str(tmp_path),
        env=_subprocess_env(),
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    assert proc.stdin is not None and proc.stdout is not None
    try:
        def rpc(payload: dict[str, Any]) -> dict[str, Any]:
            proc.stdin.write(json.dumps(payload) + "\n")  # type: ignore[union-attr]
            proc.stdin.flush()  # type: ignore[union-attr]
            line = proc.stdout.readline()  # type: ignore[union-attr]
            assert line, f"fork_server exited: {proc.stderr.read() if proc.stderr else ''}"
            return json.loads(line)

        pong = rpc({"type": "ping"})
        assert pong["ok"] is True

        run1 = rpc(
            {
                "type": "run",
                "config": {
                    "runId": "warm-alpha",
                    "runDir": str(tmp_path / "warm_alpha"),
                    "mode": "run",
                    "strategy": "pct",
                    "seed": 0,
                    "target": "smoke.py::test_x",
                    "targetKind": "pytest",
                    "projectRoot": str(tmp_path),
                },
                "env": {"WAVE_U_MODE": "alpha", "WAVE_U_EXPECTED": "alpha"},
            }
        )
        run2 = rpc(
            {
                "type": "run",
                "config": {
                    "runId": "warm-beta",
                    "runDir": str(tmp_path / "warm_beta"),
                    "mode": "run",
                    "strategy": "pct",
                    "seed": 0,
                    "target": "smoke.py::test_x",
                    "targetKind": "pytest",
                    "projectRoot": str(tmp_path),
                },
                "env": {"WAVE_U_MODE": "beta", "WAVE_U_EXPECTED": "beta"},
            }
        )
        assert rpc({"type": "shutdown"}) == {"ok": True, "type": "shutdown"}
        assert proc.wait(timeout=15) == 0
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=5)

    assert run1["status"] == "pass", run1
    assert run2["status"] == "pass", run2

    # Cold worker must match the warm fork_server result identically.
    cold_dir = tmp_path / "cold_alpha"
    cold_dir.mkdir(parents=True, exist_ok=True)
    cold_cfg = cold_dir / ".worker_config.json"
    cold_cfg.write_text(
        json.dumps(
            {
                "runId": "cold-alpha",
                "runDir": str(cold_dir),
                "mode": "run",
                "strategy": "pct",
                "seed": 0,
                "target": "smoke.py::test_x",
                "targetKind": "pytest",
                "projectRoot": str(tmp_path),
            }
        ),
        encoding="utf-8",
    )
    cold_proc = subprocess.run(
        [sys.executable, "-m", "rewindpy.worker", str(cold_cfg)],
        cwd=str(tmp_path),
        env=_subprocess_env({"WAVE_U_MODE": "alpha", "WAVE_U_EXPECTED": "alpha"}),
        capture_output=True,
        text=True,
        timeout=30,
        check=True,
    )
    assert cold_proc.returncode == 0
    cold_res = json.loads((cold_dir / ".worker_result.json").read_text(encoding="utf-8"))
    assert cold_res["status"] == "pass"
    assert cold_res["eventHash"] == run1["eventHash"]


# ---------------------------------------------------------------------------
# U-PY-04: Replay validates step-0 sync/sleep operations
# ---------------------------------------------------------------------------


def test_u_py_04_replay_validates_step0_sync_and_sleep_events(tmp_path: Path) -> None:
    def recorded_prog() -> None:
        lk = threading.Lock()
        with lk:
            pass
        time.sleep(0.1)

    rec_dir = tmp_path / "rec"
    rec_res = runtime.RewindSession(
        run_dir=rec_dir,
        mode="run",
        strategy="pct",
        seed=1,
        include_paths=[Path(__file__).parent],
        project_root=Path(__file__).parent,
    ).run(recorded_prog)
    assert rec_res.status == "pass", rec_res.failure

    # Exact replay passes (RUN_START is skipped while step-0 sync & sleep match).
    exact_res = runtime.RewindSession(
        run_dir=tmp_path / "exact",
        mode="replay",
        strategy="pct",
        seed=1,
        include_paths=[Path(__file__).parent],
        project_root=Path(__file__).parent,
        parent_schedule_path=rec_dir / "schedule.bin",
        parent_events_path=rec_dir / "events.jsonl",
    ).run(recorded_prog)
    assert exact_res.status == "pass", exact_res.failure

    # Changed step-0 sleep duration must diverge (previously skipped step < 1).
    def diff_sleep_prog() -> None:
        lk = threading.Lock()
        with lk:
            pass
        time.sleep(0.25)

    div_sleep = runtime.RewindSession(
        run_dir=tmp_path / "div_sleep",
        mode="replay",
        strategy="pct",
        seed=1,
        include_paths=[Path(__file__).parent],
        project_root=Path(__file__).parent,
        parent_schedule_path=rec_dir / "schedule.bin",
        parent_events_path=rec_dir / "events.jsonl",
    ).run(diff_sleep_prog)
    assert div_sleep.status == "divergence"
    assert div_sleep.failure is not None
    assert div_sleep.failure.divergence is not None
    assert div_sleep.failure.divergence.step == 0

    # Replaced step-0 lock.acquire with sem.acquire (same step-1 sleep decision!) must diverge.
    def diff_sync_prog() -> None:
        sem = threading.Semaphore(1)
        with sem:
            pass
        time.sleep(0.1)

    div_sync = runtime.RewindSession(
        run_dir=tmp_path / "div_sync",
        mode="replay",
        strategy="pct",
        seed=1,
        include_paths=[Path(__file__).parent],
        project_root=Path(__file__).parent,
        parent_schedule_path=rec_dir / "schedule.bin",
        parent_events_path=rec_dir / "events.jsonl",
    ).run(diff_sync_prog)
    assert div_sync.status == "divergence"
    assert div_sync.failure is not None
    assert div_sync.failure.divergence is not None
    assert div_sync.failure.divergence.step == 0

    # Fork from step 1 must also reject step-0 sync drift.
    div_fork = runtime.RewindSession(
        run_dir=tmp_path / "div_fork",
        mode="fork",
        strategy="pct",
        seed=2,
        fork_from_step=1,
        include_paths=[Path(__file__).parent],
        project_root=Path(__file__).parent,
        parent_schedule_path=rec_dir / "schedule.bin",
        parent_events_path=rec_dir / "events.jsonl",
    ).run(diff_sync_prog)
    assert div_fork.status == "divergence"
    assert div_fork.failure is not None
    assert div_fork.failure.divergence is not None
    assert div_fork.failure.divergence.step == 0


# ---------------------------------------------------------------------------
# U-PY-05: Asyncio loop.time() polling without registered timer terminates
# ---------------------------------------------------------------------------


def test_u_py_05_asyncio_loop_time_polling_without_timer_terminates(tmp_path: Path) -> None:
    def _poll_program(duration_s: float, yields_per_iter: int = 1) -> tuple[float, int]:
        out: dict[str, Any] = {}

        async def main() -> None:
            loop = asyncio.get_running_loop()
            t0 = loop.time()
            deadline = t0 + duration_s
            iters = 0
            while loop.time() < deadline:
                iters += 1
                for _ in range(yields_per_iter):
                    await asyncio.sleep(0)
            out["elapsed"] = loop.time() - t0
            out["iters"] = iters

        asyncio.run(main())
        return float(out["elapsed"]), int(out["iters"])

    # Short 50 ms poll (1 ms resolution, no registered timer).
    box_short: list[tuple[float, int]] = []
    res_short = runtime.RewindSession(
        run_dir=tmp_path / "short",
        mode="run",
        strategy="pct",
        seed=0,
        include_paths=[Path(__file__).parent],
        project_root=Path(__file__).parent,
    ).run(lambda: box_short.append(_poll_program(0.05)))
    assert res_short.status == "pass", res_short.failure
    elapsed_short, iters_short = box_short[0]
    assert 0.05 <= elapsed_short < 0.06
    assert iters_short > 0

    # Multi-yield 50 ms poll (latch_asyncio_clock_read_seq must retain clock read across turns).
    box_multi: list[tuple[float, int]] = []
    res_multi = runtime.RewindSession(
        run_dir=tmp_path / "multi",
        mode="run",
        strategy="pct",
        seed=0,
        include_paths=[Path(__file__).parent],
        project_root=Path(__file__).parent,
    ).run(lambda: box_multi.append(_poll_program(0.05, yields_per_iter=2)))
    assert res_multi.status == "pass", res_multi.failure
    assert 0.05 <= box_multi[0][0] < 0.06

    # Longer 1.5 s poll without any registered timer must finish within default step budget.
    box_long: list[tuple[float, int]] = []
    res_long = runtime.RewindSession(
        run_dir=tmp_path / "long",
        mode="run",
        strategy="pct",
        seed=0,
        max_steps=100_000,
        include_paths=[Path(__file__).parent],
        project_root=Path(__file__).parent,
    ).run(lambda: box_long.append(_poll_program(1.5)))
    assert res_long.status == "pass", res_long.failure
    assert 1.5 <= box_long[0][0] < 1.6
    assert res_long.steps < 20_000

    # Deterministic replay reproduces the exact same spin advances and eventHash.
    res_replay = runtime.RewindSession(
        run_dir=tmp_path / "short_replay",
        mode="replay",
        strategy="pct",
        seed=0,
        include_paths=[Path(__file__).parent],
        project_root=Path(__file__).parent,
        parent_schedule_path=tmp_path / "short" / "schedule.bin",
        parent_events_path=tmp_path / "short" / "events.jsonl",
    ).run(lambda: _poll_program(0.05))
    assert res_replay.status == "pass", res_replay.failure
    assert res_replay.event_hash == res_short.event_hash


# ---------------------------------------------------------------------------
# U-PY-06: Marker-only pytest execution virtualizes from-imported stdlib refs
# ---------------------------------------------------------------------------


def test_u_py_06_marker_only_pytest_virtualizes_from_imports(tmp_path: Path) -> None:
    _write_file(
        tmp_path,
        "test_marker_only.py",
        """
        import asyncio
        from asyncio import sleep as async_sleep
        import threading
        import time
        from threading import Lock
        from time import monotonic, sleep
        import pytest

        @pytest.mark.rewind(seeds=2)
        def test_marked_virtual_sleep():
            t0 = monotonic()
            sleep(5.0)
            assert monotonic() - t0 >= 5.0
            lk = Lock()
            assert type(lk).__name__ == "RewindLock"
            asyncio.run(async_sleep(3.0))
            assert monotonic() - t0 >= 8.0

        def test_unmarked_after_is_unpatched():
            assert type(threading.Lock()).__name__ != "RewindLock"
            assert type(Lock()).__name__ != "RewindLock"
            t0 = time.monotonic()
            sleep(0.001)
            assert time.monotonic() - t0 >= 0.0
        """,
    )
    wall_t0 = _orig.orig_monotonic()
    proc = subprocess.run(
        [sys.executable, "-m", "pytest", "-p", "rewindpy.pytest_plugin", "-p", "no:cacheprovider", "-q"],
        cwd=str(tmp_path),
        env=_subprocess_env(),
        capture_output=True,
        text=True,
        timeout=20,
    )
    wall_elapsed = _orig.orig_monotonic() - wall_t0
    assert proc.returncode == 0, proc.stdout + proc.stderr
    assert wall_elapsed < 5.0, f"virtual sleep leaked to wall time: {wall_elapsed:.2f}s"


# ---------------------------------------------------------------------------
# U-PY-07: Pytest class instances are freshly constructed per seed
# ---------------------------------------------------------------------------


def test_u_py_07_pytest_class_instances_isolated_across_seeds(tmp_path: Path) -> None:
    _write_file(
        tmp_path,
        "test_class_seeds.py",
        """
        import unittest
        import pytest

        SEEN_INSTANCES = []
        UNITTEST_INSTANCES = []

        class TestMutableInstance:
            def setup_method(self):
                self.items = ["init"]

            def teardown_method(self):
                self.items.append("torn")

            @pytest.mark.rewind(seeds=3)
            @pytest.mark.parametrize("tag", ["a"])
            def test_fresh_self(self, tag):
                assert all(prev is not self for prev in SEEN_INSTANCES), "reused test class instance"
                SEEN_INSTANCES.append(self)
                assert not hasattr(self, "leaked"), "self.leaked persisted from earlier seed"
                assert self.items == ["init"], f"stale setup_method state: {self.items!r}"
                self.leaked = True
                self.items.append(tag)

        class TestUnittestCase(unittest.TestCase):
            def setUp(self):
                self.buf = ["setup"]

            @pytest.mark.rewind(seeds=3)
            def test_fresh_testcase(self):
                assert all(prev is not self for prev in UNITTEST_INSTANCES), "reused unittest instance"
                UNITTEST_INSTANCES.append(self)
                assert not hasattr(self, "mutated")
                self.assertEqual(self.buf, ["setup"])
                self.mutated = True
                self.buf.append("ran")
        """,
    )
    proc = subprocess.run(
        [sys.executable, "-m", "pytest", "-p", "rewindpy.pytest_plugin", "-p", "no:cacheprovider", "-q"],
        cwd=str(tmp_path),
        env=_subprocess_env(),
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert proc.returncode == 0, proc.stdout + proc.stderr


# ---------------------------------------------------------------------------
# U-PY-08: Pytest --rewind-store disambiguates identically named tests
# ---------------------------------------------------------------------------


def test_u_py_08_pytest_store_disambiguates_identically_named_tests(tmp_path: Path) -> None:
    _write_file(
        tmp_path,
        "tests/test_alpha.py",
        """
        import threading

        class TestOne:
            def test_same(self):
                lk = threading.Lock()
                with lk:
                    pass

        class TestTwo:
            def test_same(self):
                sem = threading.Semaphore(1)
                with sem:
                    pass
                assert False, "intentional TestTwo failure"
        """,
    )
    _write_file(
        tmp_path,
        "tests/test_beta.py",
        """
        import threading

        def test_same():
            ev = threading.Event()
            ev.set()
            assert ev.wait()
        """,
    )
    store_dir = tmp_path / "store"
    proc = subprocess.run(
        [
            sys.executable,
            "-m",
            "pytest",
            "-p",
            "rewindpy.pytest_plugin",
            "-p",
            "no:cacheprovider",
            "--rewind",
            "--rewind-seeds=2",
            f"--rewind-store={store_dir}",
            "-q",
        ],
        cwd=str(tmp_path),
        env=_subprocess_env(),
        capture_output=True,
        text=True,
        timeout=30,
    )
    # TestTwo::test_same fails on seed-0 (and stops further seeds for that item),
    # while TestOne::test_same and test_beta.py::test_same run both seed-0 and seed-1.
    assert proc.returncode != 0
    assert store_dir.is_dir()
    dirs = sorted(p for p in store_dir.iterdir() if p.is_dir())
    assert len(dirs) == 5, [d.name for d in dirs]

    expected_prefixes = {
        nid: pytest_plugin._sanitize_run_dir_component(nid)
        for nid in (
            "tests/test_alpha.py::TestOne::test_same",
            "tests/test_alpha.py::TestTwo::test_same",
            "tests/test_beta.py::test_same",
        )
    }
    dir_names = {d.name for d in dirs}
    assert dir_names == {
        f"{expected_prefixes['tests/test_alpha.py::TestOne::test_same']}-seed-0",
        f"{expected_prefixes['tests/test_alpha.py::TestOne::test_same']}-seed-1",
        f"{expected_prefixes['tests/test_alpha.py::TestTwo::test_same']}-seed-0",
        f"{expected_prefixes['tests/test_beta.py::test_same']}-seed-0",
        f"{expected_prefixes['tests/test_beta.py::test_same']}-seed-1",
    }

    for d in dirs:
        events_path = d / "events.jsonl"
        sched_path = d / "schedule.bin"
        assert events_path.is_file(), d
        assert sched_path.is_file(), d
        protocol.read_schedule_bin(sched_path)
        events = [json.loads(ln) for ln in events_path.read_text(encoding="utf-8").splitlines() if ln.strip()]
        ops = [ev.get("op") for ev in events]
        if d.name.startswith(expected_prefixes["tests/test_alpha.py::TestOne::test_same"]):
            assert "lock.acquire" in ops
            assert events[-1]["op"] == "pass"
        elif d.name.startswith(expected_prefixes["tests/test_alpha.py::TestTwo::test_same"]):
            assert "sem.acquire" in ops
            assert events[-1]["op"] == "fail"
        else:
            assert d.name.startswith(expected_prefixes["tests/test_beta.py::test_same"])
            assert "event.set" in ops
            assert events[-1]["op"] == "pass"


def test_u_py_06_rebind_preserves_orig_and_real_aliases() -> None:
    import types
    from rewindpy import _orig, patch

    mod = types.ModuleType("_rewind_u_py_06_alias_probe")
    mod.sleep = _orig.orig_sleep  # type: ignore[attr-defined]
    mod.orig_sleep = _orig.orig_sleep  # type: ignore[attr-defined]
    mod._orig_sleep = _orig.orig_sleep  # type: ignore[attr-defined]
    mod.real_monotonic = _orig.orig_monotonic  # type: ignore[attr-defined]
    sys.modules[mod.__name__] = mod
    was_patched = patch.is_patched()
    try:
        if was_patched:
            patch.uninstall_patches()
        patch.install_patches()
        assert mod.sleep is not _orig.orig_sleep
        assert mod.orig_sleep is _orig.orig_sleep
        assert mod._orig_sleep is _orig.orig_sleep
        assert mod.real_monotonic is _orig.orig_monotonic
    finally:
        patch.uninstall_patches()
        if was_patched:
            patch.install_patches()
        sys.modules.pop(mod.__name__, None)
