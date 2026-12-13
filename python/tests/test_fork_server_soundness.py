"""Soundness of the warm fork server (F-PY-07): it must never return a result it did not earn."""

import _thread
import gc
import io
import json
import os
import random
import signal
import subprocess
import sys
import threading
import time
from pathlib import Path

import pytest

from rewindpy import fork_server, patch, stacklet
from rewindpy.protocol import read_probe_outcome
from rewindpy.runtime import RewindSession
from rewindpy.scheduler import get_active_scheduler

posix_fork = pytest.mark.skipif(os.name != "posix" or not hasattr(os, "fork"), reason="requires POSIX os.fork")

TARGETS = """
import os, random, signal, sys

def test_ok():
    assert 1 + 1 == 2

def test_exit3():
    os._exit(3)

def test_sigkill():
    os.kill(os.getpid(), signal.SIGKILL)

def test_pollute():
    import fork_marker_mod  # noqa: F401
    os.environ["REWIND_F02_POLLUTED"] = "1"
    os.chdir(os.path.dirname(os.path.abspath(__file__)))
    random.seed(999)
    print("TARGET-PRINT", flush=True)
    os.write(1, b"RAW-STDOUT\\n")
    assert sys.stdin.read() == ""

def _lock_steps():
    import threading
    lk = threading.Lock()
    for _ in range(20):
        with lk:
            pass

def test_locks_then_ok():
    _lock_steps()

def test_block_before_checkpoint():
    import ctypes
    ctypes.CDLL(None).sleep(60)

def test_block_after_checkpoint():
    import ctypes
    _lock_steps()
    ctypes.CDLL(None).sleep(60)
"""


@pytest.fixture(autouse=True)
def restore_patches(monkeypatch):
    monkeypatch.setenv("REWIND_WALL_TIMEOUT_MS", "20000")
    monkeypatch.delenv("REWIND_PROBE_OUTCOME_PATH", raising=False)
    installed = patch._PATCHED
    patch.uninstall_patches()
    try:
        yield
    finally:
        patch.uninstall_patches()
        if installed:
            patch.install_patches()
        _assert_no_children()


def _assert_no_children() -> None:
    """Every child the server forked or spawned has been reaped."""
    if os.name != "posix":
        return
    try:
        pid, _ = os.waitpid(-1, os.WNOHANG)
    except ChildProcessError:
        return
    pytest.fail(f"a child process was left behind (waitpid(-1, WNOHANG) -> pid {pid})")


@pytest.fixture
def proj(tmp_path):
    (tmp_path / "tgt_fork_soundness.py").write_text(TARGETS, encoding="utf-8")
    (tmp_path / "fork_marker_mod.py").write_text("MARK = 1\n", encoding="utf-8")
    return tmp_path


def _cfg(proj: Path, run_dir: Path, name: str, seed: int = 1, **extra) -> dict:
    cfg = {
        "runId": f"r-{name}-{seed}",
        "runDir": str(run_dir),
        "mode": "run",
        "strategy": "pct",
        "seed": seed,
        "target": f"{proj / 'tgt_fork_soundness.py'}::{name}",
        "targetKind": "pytest",
        "projectRoot": str(proj),
    }
    cfg.update(extra)
    return cfg


def _serve(proj: Path, reqs: list[dict], *, allow_fork: bool = True) -> list[dict]:
    lines = "".join(json.dumps(r) + "\n" for r in [*reqs, {"op": "shutdown"}])
    out = io.StringIO()
    assert fork_server.serve(stdin=io.StringIO(lines), stdout=out, project_root=proj, allow_fork=allow_fork) == 0
    resps = [json.loads(ln) for ln in out.getvalue().splitlines() if ln.strip()]
    assert resps[-1]["type"] == "shutdown"
    return resps[:-1]


# F01: a stale result from an earlier attempt is never returned after a crash.


@posix_fork
def test_f01_stale_json_pass_not_returned_after_crash(proj):
    run_dir = proj / "run"
    first, second = _serve(
        proj,
        [
            {"type": "run", "config": _cfg(proj, run_dir, "test_ok")},
            {"type": "run", "config": _cfg(proj, run_dir, "test_exit3", seed=2)},
        ],
    )
    assert first["status"] == "pass"
    assert second["status"] == "error"
    assert "exited with code 3" in second["failure"]["message"]
    on_disk = json.loads((run_dir / ".worker_result.json").read_text(encoding="utf-8"))
    assert on_disk["status"] == "error"


@posix_fork
def test_f01_stale_probe_slot_pass_not_returned_after_crash(proj):
    slot = proj / "slots.bin"
    first, second = _serve(
        proj,
        [
            {"op": "fork_at_step", "config": _cfg(proj, proj / "a", "test_ok"), "checkpointStep": 0,
             "probeOutcomePath": str(slot), "probeOutcomeSlot": 0},
            {"op": "fork_at_step", "config": _cfg(proj, proj / "b", "test_sigkill", seed=2), "checkpointStep": 0,
             "probeOutcomePath": str(slot), "probeOutcomeSlot": 0},
        ],
    )
    assert first["probes"][0]["status"] == "pass"
    assert second["probes"][0]["status"] == "error"
    assert "SIGKILL" in second["probes"][0]["failure"]["message"]
    assert read_probe_outcome(slot, slot_index=0).status == "error"


def test_f01_subprocess_stale_pass_not_returned_after_crash(proj):
    run_dir = proj / "sub"
    (first,) = _serve(proj, [{"type": "run", "config": _cfg(proj, run_dir, "test_ok")}])
    assert first["status"] == "pass"
    cfg_path, cfg, extra_env = fork_server._parse_run_request({"config": _cfg(proj, run_dir, "test_exit3", seed=2)})
    resp = fork_server._execute_subprocess(cfg_path, cfg, extra_env, proj)
    assert resp["mode"] == "subprocess_fallback"
    assert resp["status"] == "error"
    assert "exited with code 3" in resp["failure"]["message"]


@posix_fork
def test_f01_published_pass_then_signal_death_is_an_error(proj, monkeypatch):
    real = fork_server.execute_worker_config

    def publish_then_die(cfg, write_result=True):
        res = real(cfg, write_result=write_result)
        os.kill(os.getpid(), signal.SIGKILL)
        return res

    monkeypatch.setattr(fork_server, "execute_worker_config", publish_then_die)
    run_dir = proj / "pd"
    (resp,) = _serve(proj, [{"type": "run", "config": _cfg(proj, run_dir, "test_ok")}])
    assert resp["mode"] == "fork"
    assert resp["status"] == "error"
    msg = resp["failure"]["message"]
    assert "status='pass'" in msg and "SIGKILL" in msg
    assert json.loads((run_dir / ".worker_result.json").read_text(encoding="utf-8"))["status"] == "error"


# F02: the server never executes a target inside its own process.


def test_f02_no_fork_request_does_not_touch_server_state(proj):
    env0, cwd0, rnd0 = dict(os.environ), os.getcwd(), random.getstate()
    assert "fork_marker_mod" not in sys.modules
    (resp,) = _serve(proj, [{"type": "run", "config": _cfg(proj, proj / "nofork", "test_pollute")}], allow_fork=False)
    assert resp["mode"] == "subprocess_fallback"
    assert resp["status"] == "pass", resp.get("failure")
    assert resp["pid"] != os.getpid()
    assert dict(os.environ) == env0
    assert os.getcwd() == cwd0
    assert "fork_marker_mod" not in sys.modules
    assert random.getstate() == rnd0
    log = (proj / "nofork" / "worker.stdout.log").read_text(encoding="utf-8")
    assert "TARGET-PRINT" in log and "RAW-STDOUT" in log


@pytest.mark.skipif(os.name != "posix", reason="POSIX pipes")
def test_f02_target_cannot_touch_rpc_streams(proj):
    req = {"type": "run", "config": _cfg(proj, proj / "streams", "test_pollute")}
    proc = subprocess.run(
        [sys.executable, "-m", "rewindpy.fork_server", "--no-fork", "--project-root", str(proj)],
        input=json.dumps(req) + '\n{"op":"ping"}\n{"op":"shutdown"}\n',
        capture_output=True, text=True, timeout=120, cwd=proj,
    )
    assert proc.returncode == 0, proc.stderr
    run, pong, shutdown = map(json.loads, proc.stdout.splitlines())
    assert run["status"] == "pass", run.get("failure")
    assert pong["type"] == "pong" and shutdown["type"] == "shutdown"
    log = (proj / "streams" / "worker.stdout.log").read_text(encoding="utf-8")
    assert "TARGET-PRINT" in log and "RAW-STDOUT" in log


# F03: the checkpoint tree is supervised from outside and can never hold the server.


def _assert_pids_gone(pids, timeout_s: float = 10.0) -> None:
    deadline = time.monotonic() + timeout_s
    for pid in pids:
        while True:
            try:
                os.kill(pid, 0)
            except (ProcessLookupError, PermissionError):
                break
            if time.monotonic() > deadline:
                pytest.fail(f"pid {pid} survived the checkpoint deadline")
            time.sleep(0.05)


@posix_fork
@pytest.mark.parametrize("name", ["test_block_before_checkpoint", "test_block_after_checkpoint"])
def test_f03_native_block_returns_per_probe_errors_within_deadline(proj, monkeypatch, name):
    monkeypatch.setenv("REWIND_WALL_TIMEOUT_MS", "3000")
    # unmanagedBlockMs=0: no in-scheduler block detector, only the wall-clock supervision under test.
    cfg = _cfg(proj, proj / "ckpt", name, unmanagedBlockMs=0)
    start = time.monotonic()
    (resp,) = _serve(proj, [{"op": "fork_at_step", "config": cfg, "checkpointStep": 3,
                             "probes": [{"seed": 1}, {"seed": 2}]}])
    elapsed = time.monotonic() - start
    # base + 2 probes, each bounded by the 3 s wall timeout, plus slack; the target itself blocks 60 s.
    assert elapsed < 30, elapsed
    assert resp["ok"] is True
    assert len(resp["probes"]) == 2
    for rec in resp["probes"]:
        assert rec["status"] == "error", rec
        on_disk = json.loads(Path(rec["resultPath"]).read_text(encoding="utf-8"))
        assert on_disk["status"] == "error"
    _assert_pids_gone([rec["pid"] for rec in resp["probes"] if rec.get("pid")])


# F04: mid-execution fork only at a provably single-OS-threaded point, never GC under the lock.


@posix_fork
def test_f04_raw_thread_blocks_mid_execution_fork():
    gate = _thread.allocate_lock()
    gate.acquire()
    started = _thread.allocate_lock()
    started.acquire()

    def raw():
        started.release()
        gate.acquire()

    _thread.start_new_thread(raw, ())
    try:
        assert started.acquire(timeout=10)
        # threading's registry does not see the raw thread ...
        assert threading.active_count() == len(threading.enumerate())
        # ... but the fork-safety checks must (or, if the OS count is unknown here, refuse anyway).
        assert stacklet.can_fork_mid_execution() is False
        assert stacklet.StackletPool().can_fork_mid_execution() is False
    finally:
        gate.release()
    if stacklet.os_thread_count() is None:
        assert stacklet.can_fork_mid_execution() is False
        return
    deadline = time.monotonic() + 10
    while stacklet.os_thread_count() != 1:
        if time.monotonic() > deadline:
            pytest.skip("another thread of the test process is alive; cannot check the positive case")
        time.sleep(0.01)
    assert stacklet.can_fork_mid_execution() is (threading.active_count() == 1)


@posix_fork
def test_f04_checkpoint_forks_probes_without_gc_under_scheduler_lock(proj, monkeypatch):
    if stacklet.os_thread_count() is None:
        pytest.skip("OS thread count unknown on this platform: mid-execution fork is refused")
    marker = proj / "gc_calls.txt"
    real_collect = gc.collect

    def recording_collect(*args, **kwargs):
        sched = get_active_scheduler()
        held = sched is not None and sched._sched_lock.locked()
        with open(marker, "a", encoding="utf-8") as fp:
            fp.write("LOCKED\n" if held else "free\n")
        return real_collect(*args, **kwargs)

    monkeypatch.setattr(gc, "collect", recording_collect)
    cfg_path, cfg, extra_env = fork_server._parse_run_request({"config": _cfg(proj, proj / "mid", "test_locks_then_ok")})
    probes = [fork_server._build_probe_config(cfg, {"seed": s}, i, None) for i, s in enumerate((1, 2))]
    used_mid, _frozen, results, _final = fork_server._execute_checkpoint_mid_exec(
        cfg, probes, 3, extra_env, proj, sys.stdout, cfg_path=cfg_path
    )
    # The base's own wall-clock watchdog thread was stopped before the fork, so the fork happened.
    assert used_mid is True
    assert [r["status"] for r in results] == ["pass", "pass"]
    calls = marker.read_text(encoding="utf-8").split() if marker.exists() else []
    assert "LOCKED" not in calls


# F05: a parent schedule that aliases the output schedule is read before it is truncated.


def _threaded_target():
    box = [0]
    lk = threading.Lock()

    def inc():
        for _ in range(3):
            with lk:
                box[0] += 1

    ts = [threading.Thread(target=inc) for _ in range(2)]
    for t in ts:
        t.start()
    for t in ts:
        t.join()


def _session(run_dir, **kw):
    here = Path(__file__).parent
    return RewindSession(run_dir=run_dir, strategy="pct", seed=7, include_paths=[here], project_root=here, **kw).run(
        _threaded_target
    )


@pytest.mark.parametrize("alias", ["same_path", "hard_link", "symlink"])
def test_f05_replay_with_parent_aliasing_output_replays_full_schedule(tmp_path, alias):
    run_dir = tmp_path / "run"
    orig = _session(run_dir, mode="run")
    assert orig.status == "pass" and orig.steps > 0
    parent = run_dir / "schedule.bin"
    if alias != "same_path":
        other = tmp_path / "other"
        other.mkdir()
        if alias == "hard_link":
            os.link(parent, other / "schedule.bin")
        else:
            os.symlink(parent, other / "schedule.bin")
        parent = other / "schedule.bin"
    rep = _session(run_dir, mode="replay", parent_schedule_path=parent)
    assert rep.status == "pass", rep.failure
    assert (rep.steps, rep.event_hash) == (orig.steps, orig.event_hash)
    # And the replay re-recorded the full schedule, so it can be replayed again.
    again = _session(tmp_path / "again", mode="replay", parent_schedule_path=run_dir / "schedule.bin")
    assert (again.status, again.steps, again.event_hash) == ("pass", orig.steps, orig.event_hash)


def test_f05_checkpoint_fallback_honours_fork_mode_when_parent_is_own_output(proj):
    run_dir = proj / "fb"
    (resp,) = _serve(
        proj,
        [{"op": "fork_at_step", "config": _cfg(proj, run_dir, "test_locks_then_ok"), "checkpointStep": 3}],
        allow_fork=False,
    )
    assert resp["usedMidExecFork"] is False
    assert resp["probes"][0]["status"] == "pass", resp["probes"][0].get("failure")
    written = json.loads((run_dir / ".worker_config.json").read_text(encoding="utf-8"))
    assert written["mode"] == "fork" and written["forkFromStep"] == 3
    assert Path(written["parentSchedulePath"]) == run_dir / "schedule.bin"
