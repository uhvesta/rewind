"""Deterministic tests for Rewind chaos, hermeticity, test-order, and boundary-detection capabilities."""

from __future__ import annotations

import gc
import io
import json
import os
import queue
import socket
import subprocess
import sys
import threading
import time
import warnings
import weakref
from pathlib import Path
from typing import Any

import pytest

import rewindpy
from rewindpy._orig import (
    orig_builtins_open,
    orig_ctime,
    orig_gmtime,
    orig_io_open,
    orig_listdir,
    orig_localtime,
    orig_os_makedirs,
    orig_os_mkdir,
    orig_os_open,
    orig_os_remove,
    orig_os_rename,
    orig_os_replace,
    orig_os_rmdir,
    orig_os_unlink,
    orig_scandir,
    orig_socket_bind,
)
from rewindpy.patch import install_patches, uninstall_patches
from rewindpy.protocol import read_worker_config
from rewindpy.runtime import RewindSession
from rewindpy.scheduler import get_active_scheduler


def _read_events(run_dir: Path) -> list[dict[str, Any]]:
    lines = (run_dir / "events.jsonl").read_text(encoding="utf-8").splitlines()
    return [json.loads(line) for line in lines if line.strip()]


def test_worker_config_defaults_and_full_chaos_fields(tmp_path: Path) -> None:
    cfg_default = tmp_path / "default.json"
    cfg_default.write_text(
        json.dumps(
            {
                "runId": "r-def",
                "runDir": str(tmp_path / "r-def"),
                "target": "tests/test_counter.py",
                "clockEpochPreset": "",
            }
        ),
        encoding="utf-8",
    )
    parsed_def = read_worker_config(cfg_default)
    assert parsed_def.clock_chaos is False
    assert parsed_def.clock_epoch_preset is None
    assert parsed_def.listdir_shuffle is False
    assert parsed_def.hermetic_fs is False
    assert parsed_def.fail_on_unhermetic_fs is False
    assert parsed_def.gc_chaos is False
    assert parsed_def.test_order_seed is None
    assert parsed_def.check_state_leak is False
    assert parsed_def.detect_subprocess is False

    cfg_full = tmp_path / "full.json"
    cfg_full.write_text(
        json.dumps(
            {
                "runId": "r-full",
                "runDir": str(tmp_path / "r-full"),
                "target": "tests/test_counter.py",
                "clockChaos": True,
                "clockEpochPreset": "y2038",
                "listdirShuffle": True,
                "hermeticFs": True,
                "failOnUnhermeticFs": True,
                "gcChaos": True,
                "testOrderSeed": 12345,
                "checkStateLeak": True,
                "detectSubprocess": True,
                "faultInject": ["tcp_partial_read", "subprocess_slow", "subprocess_fail"],
            }
        ),
        encoding="utf-8",
    )
    parsed_full = read_worker_config(cfg_full)
    assert parsed_full.clock_chaos is True
    assert parsed_full.clock_epoch_preset == "y2038"
    assert parsed_full.listdir_shuffle is True
    assert parsed_full.hermetic_fs is True
    assert parsed_full.fail_on_unhermetic_fs is True
    assert parsed_full.gc_chaos is True
    assert parsed_full.test_order_seed == 12345
    assert parsed_full.check_state_leak is True
    assert parsed_full.detect_subprocess is True
    assert parsed_full.fault_inject == ["tcp_partial_read", "subprocess_slow", "subprocess_fail"]


def test_decorator_exposes_new_chaos_options() -> None:
    @rewindpy.check(
        seeds=3,
        clock_chaos=True,
        clock_epoch_preset="midnight",
        listdir_shuffle=True,
        hermetic_fs=True,
        fail_on_unhermetic_fs=False,
        gc_chaos=True,
        test_order_seed=7,
        check_state_leak=True,
        detect_subprocess=True,
    )
    def sample() -> None:
        pass

    cfg = getattr(sample, "_rewind_config")
    assert cfg["clock_chaos"] is True
    assert cfg["clock_epoch_preset"] == "midnight"
    assert cfg["listdir_shuffle"] is True
    assert cfg["hermetic_fs"] is True
    assert cfg["fail_on_unhermetic_fs"] is False
    assert cfg["gc_chaos"] is True
    assert cfg["test_order_seed"] == 7
    assert cfg["check_state_leak"] is True
    assert cfg["detect_subprocess"] is True


@pytest.mark.parametrize(
    ("preset", "expected_ns"),
    [
        (None, 1_770_000_000_000_000_000),
        ("", 1_770_000_000_000_000_000),
        ("midnight", 1_781_567_999_500_000_000),
        ("leap_day", 1_709_251_199_500_000_000),
        ("leap-day", 1_709_251_199_500_000_000),
        ("y2038", 2_147_483_646_500_000_000),
        ("dst", 1_762_063_199_500_000_000),
    ],
)
def test_clock_epoch_presets_and_monotonic_invariant(
    tmp_path: Path, preset: str | None, expected_ns: int
) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    project_root = Path(__file__).resolve().parent.parent
    observed: dict[str, Any] = {}

    def exercise() -> None:
        observed["wall_ns"] = time.time_ns()
        observed["mono_0"] = time.monotonic_ns()
        observed["perf_0"] = time.perf_counter_ns()
        observed["gm"] = time.gmtime()
        observed["local"] = time.localtime()
        observed["ctime"] = time.ctime()
        observed["mono_1"] = time.monotonic_ns()
        observed["perf_1"] = time.perf_counter_ns()

    res = RewindSession(
        run_dir=tmp_path / f"preset-{preset or 'default'}",
        mode="run",
        seed=0,
        include_paths=[project_root],
        project_root=project_root,
        clock_epoch_preset=preset,
    ).run(exercise)

    assert res.status == "pass"
    assert observed["wall_ns"] == expected_ns
    assert 0 < observed["mono_0"] < observed["mono_1"] < 1_000_000_000
    assert 0 < observed["perf_0"] < observed["perf_1"] < 1_000_000_000
    if preset == "leap_day":
        assert observed["gm"].tm_year == 2024
        assert observed["gm"].tm_mon == 2
        assert observed["gm"].tm_mday == 29
    elif preset == "y2038":
        assert observed["gm"].tm_year == 2038


def test_unknown_clock_epoch_preset_raises(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    with pytest.raises(ValueError, match="clock_epoch_preset"):
        RewindSession(
            run_dir=tmp_path / "bad-preset",
            mode="run",
            seed=0,
            clock_epoch_preset="not_a_real_preset",
        ).run(lambda: None)


def test_clock_chaos_jumps_and_replay_determinism(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    project_root = Path(__file__).resolve().parent.parent

    def run_reads(out_wall: list[int], out_mono: list[int]) -> None:
        for _ in range(8):
            out_wall.append(time.time_ns())
            out_mono.append(time.monotonic_ns())
        # Verify explicit timestamp argument passes through without virtual override
        assert time.gmtime(0).tm_year == 1970

    wall_1: list[int] = []
    mono_1: list[int] = []
    run_dir_1 = tmp_path / "chaos-1"
    res1 = RewindSession(
        run_dir=run_dir_1,
        mode="run",
        seed=17,
        include_paths=[project_root],
        project_root=project_root,
        clock_chaos=True,
        clock_epoch_preset="midnight",
    ).run(lambda: run_reads(wall_1, mono_1))

    assert res1.status == "pass"
    # First read keeps skew=0; second read always jumps
    assert wall_1[0] == 1_781_567_999_500_000_000
    assert wall_1[1] != wall_1[0]
    # Monotonic clock remains strictly increasing and unaffected by wall skew
    assert all(mono_1[i] < mono_1[i + 1] for i in range(len(mono_1) - 1))
    assert mono_1[-1] < 1_000_000_000

    events = _read_events(run_dir_1)
    jumps = [ev for ev in events if ev["kind"] == "CLOCK_JUMP" and ev["op"] == "wall.chaos"]
    assert jumps, "Expected CLOCK_JUMP wall.chaos events"
    assert all(ev["res"].startswith("delta_ns=") for ev in jumps)
    assert all(ev["detail"].startswith("skew_ns=") for ev in jumps)

    # Replay produces identical wall reads and identical eventHash
    wall_2: list[int] = []
    mono_2: list[int] = []
    res2 = RewindSession(
        run_dir=tmp_path / "chaos-replay",
        mode="replay",
        seed=17,
        include_paths=[project_root],
        project_root=project_root,
        parent_schedule_path=run_dir_1 / "schedule.bin",
        clock_chaos=True,
        clock_epoch_preset="midnight",
    ).run(lambda: run_reads(wall_2, mono_2))

    assert res2.status == "pass"
    assert wall_2 == wall_1
    assert res2.event_hash == res1.event_hash


def test_listdir_shuffle_determinism_and_wrappers(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    project_root = Path(__file__).resolve().parent.parent
    sample_dir = tmp_path / "entries"
    sample_dir.mkdir()
    for name in ("a.txt", "b.txt", "c.txt", "d.txt", "e.txt", "f.txt"):
        (sample_dir / name).write_text(name, encoding="utf-8")

    def read_dirs(out: dict[str, list[str]]) -> None:
        out["listdir"] = os.listdir(sample_dir)
        with os.scandir(sample_dir) as it:
            entries = list(it)
        assert all(e.is_file() for e in entries)
        out["scandir"] = [e.name for e in entries]
        out["iterdir"] = [p.name for p in sample_dir.iterdir()]

    out_s1_a: dict[str, list[str]] = {}
    dir1 = tmp_path / "fs-s1-a"
    res1 = RewindSession(
        run_dir=dir1,
        mode="run",
        seed=11,
        include_paths=[project_root],
        project_root=project_root,
        listdir_shuffle=True,
    ).run(lambda: read_dirs(out_s1_a))
    assert res1.status == "pass"

    out_s1_b: dict[str, list[str]] = {}
    res1b = RewindSession(
        run_dir=tmp_path / "fs-s1-b",
        mode="run",
        seed=11,
        include_paths=[project_root],
        project_root=project_root,
        listdir_shuffle=True,
    ).run(lambda: read_dirs(out_s1_b))
    assert res1b.status == "pass"
    assert out_s1_a == out_s1_b
    assert res1b.event_hash == res1.event_hash

    out_s2: dict[str, list[str]] = {}
    res2 = RewindSession(
        run_dir=tmp_path / "fs-s2",
        mode="run",
        seed=99,
        include_paths=[project_root],
        project_root=project_root,
        listdir_shuffle=True,
    ).run(lambda: read_dirs(out_s2))
    assert res2.status == "pass"
    assert out_s2 != out_s1_a

    events = _read_events(dir1)
    fs_events = [ev for ev in events if ev["kind"] == "RANDOM" and ev["op"] == "fs.listdir_shuffle"]
    assert len(fs_events) == 3
    assert all(ev["detail"] == "count=6" for ev in fs_events)


def test_hermetic_fs_and_fail_on_unhermetic_fs(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    project_root = Path(__file__).resolve().parent.parent
    outside_read = Path("/etc/hosts")
    outside_write = Path("/nonexistent_rewind_hermetic_test_dir/out.txt")

    def allowed_ops() -> None:
        local_file = tmp_path / "allowed.txt"
        local_file.write_text("ok", encoding="utf-8")
        assert local_file.read_text(encoding="utf-8") == "ok"
        with open("/dev/null", "wb") as dn:
            dn.write(b"x")
        fd = os.open(local_file, os.O_RDONLY)
        os.close(fd)
        # Stdlib read-only access should remain allowed
        _ = Path(json.__file__).read_text(encoding="utf-8")[:16]

    allowed_dir = tmp_path / "hermetic-allowed"
    res_allowed = RewindSession(
        run_dir=allowed_dir,
        mode="run",
        seed=0,
        include_paths=[project_root],
        project_root=project_root,
        hermetic_fs=True,
        fail_on_unhermetic_fs=True,
    ).run(allowed_ops)
    assert res_allowed.status == "pass"
    assert not any(ev["kind"] == "EXTERNAL_IO" for ev in _read_events(allowed_dir))

    def audit_outside() -> None:
        if outside_read.exists():
            with open(outside_read, "r", encoding="utf-8") as fp:
                fp.read(16)
        try:
            os.makedirs("/nonexistent_rewind_hermetic_test_dir/a/b")
        except OSError:
            pass
        try:
            with io.open(outside_write, "w", encoding="utf-8"):
                pass
        except OSError:
            pass

    audit_dir = tmp_path / "hermetic-audit"
    res_audit = RewindSession(
        run_dir=audit_dir,
        mode="run",
        seed=0,
        include_paths=[project_root],
        project_root=project_root,
        hermetic_fs=True,
    ).run(audit_outside)
    assert res_audit.status == "pass"
    fs_events = [ev for ev in _read_events(audit_dir) if ev["kind"] == "EXTERNAL_IO"]
    ops = [ev["op"] for ev in fs_events]
    assert "fs.mkdir" in ops
    assert ops.count("fs.mkdir") == 1  # os.makedirs must not double-emit via os.mkdir
    assert "fs.write" in ops
    if outside_read.exists():
        assert "fs.read" in ops

    def fail_outside() -> None:
        with open(outside_write, "w", encoding="utf-8"):
            pass

    res_fail = RewindSession(
        run_dir=tmp_path / "hermetic-fail",
        mode="run",
        seed=0,
        include_paths=[project_root],
        project_root=project_root,
        fail_on_unhermetic_fs=True,
    ).run(fail_outside)
    assert res_fail.status == "fail"
    assert res_fail.failure is not None
    assert "rewind: unhermetic filesystem fs.write outside workspace/temp" in res_fail.failure.message


def test_gc_chaos_catches_weakref_eviction_and_no_deadlock(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    project_root = Path(__file__).resolve().parent.parent

    class Item:
        pass

    def weakref_bug() -> None:
        cache: weakref.WeakValueDictionary[str, Item] = weakref.WeakValueDictionary()

        def populate() -> None:
            obj = Item()
            cache["k"] = obj

        populate()
        acc = 0
        for i in range(250):
            acc += i
        assert "k" in cache, f"cache entry evicted by GC (acc={acc})"

    failing_runs: list[tuple[int, Any]] = []
    for seed in range(10):
        rdir = tmp_path / f"gc-weak-{seed}"
        res = RewindSession(
            run_dir=rdir,
            mode="run",
            seed=seed,
            include_paths=[project_root],
            project_root=project_root,
            gc_chaos=True,
        ).run(weakref_bug)
        if res.status == "fail":
            failing_runs.append((seed, rdir))
            break

    assert failing_runs, "Expected gc_chaos to evict unreferenced WeakValueDictionary entry"
    fail_seed, fail_dir = failing_runs[0]
    gc_events = [
        ev for ev in _read_events(fail_dir) if ev["kind"] == "STEP" and ev["op"] == "gc.collect"
    ]
    assert gc_events

    # Multi-threaded run with __del__ acquiring a RewindLock must never deadlock under gc_chaos
    def multithread_del_with_lock() -> None:
        lock = threading.Lock()

        class Guarded:
            def __del__(self) -> None:
                with lock:
                    pass

        def worker() -> None:
            for _ in range(40):
                g = Guarded()
                del g
                with lock:
                    time.sleep(0)

        threads = [threading.Thread(target=worker) for _ in range(2)]
        for t in threads:
            t.start()
        for t in threads:
            t.join()

    mt_res = RewindSession(
        run_dir=tmp_path / "gc-mt-safe",
        mode="run",
        seed=fail_seed,
        include_paths=[project_root],
        project_root=project_root,
        gc_chaos=True,
    ).run(multithread_del_with_lock)
    assert mt_res.status == "pass"


def test_test_order_seed_and_check_state_leak_cli_and_worker(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    order_test_file = tmp_path / "test_order_sample.py"
    order_log = tmp_path / "order.txt"
    order_test_file.write_text(
        "\n".join(
            [
                "from pathlib import Path",
                f"LOG = Path({str(order_log)!r})",
                "def _rec(name):",
                "    prev = LOG.read_text() if LOG.exists() else ''",
                "    LOG.write_text(prev + name + '\\n')",
                "def test_alpha(): _rec('alpha')",
                "def test_beta(): _rec('beta')",
                "def test_gamma(): _rec('gamma')",
                "def test_delta(): _rec('delta')",
                "def test_epsilon(): _rec('epsilon')",
                "def test_zeta(): _rec('zeta')",
            ]
        )
        + "\n",
        encoding="utf-8",
    )

    def run_order(seed: int) -> list[str]:
        if order_log.exists():
            order_log.unlink()
        cp = subprocess.run(
            [
                sys.executable,
                "-m",
                "pytest",
                "-q",
                "-p",
                "no:cacheprovider",
                f"--rewind-test-order-seed={seed}",
                str(order_test_file),
            ],
            capture_output=True,
            text=True,
        )
        assert cp.returncode == 0, cp.stdout + cp.stderr
        return order_log.read_text().splitlines()

    o1_a = run_order(42)
    o1_b = run_order(42)
    o2 = run_order(99)
    assert o1_a == o1_b
    assert set(o1_a) == {"alpha", "beta", "gamma", "delta", "epsilon", "zeta"}
    assert o1_a != o2

    # checkStateLeak: monkeypatch fixture must NOT false-positive, whereas leaked env/sys.path/thread fails
    leak_file = tmp_path / "test_state_leak_cases.py"
    leak_file.write_text(
        "\n".join(
            [
                "import os",
                "import sys",
                "def test_clean_monkeypatch(monkeypatch, tmp_path):",
                "    monkeypatch.setenv('REWIND_TEMP_VAR', 'ok')",
                "    monkeypatch.chdir(tmp_path)",
                "    monkeypatch.syspath_prepend(str(tmp_path))",
                "def test_env_leak():",
                "    os.environ['REWIND_LEAKED_ENV'] = 'oops'",
            ]
        )
        + "\n",
        encoding="utf-8",
    )
    cp_clean = subprocess.run(
        [
            sys.executable,
            "-m",
            "pytest",
            "-q",
            "-p",
            "no:cacheprovider",
            "--rewind-check-state-leak",
            "-k",
            "test_clean_monkeypatch",
            str(leak_file),
        ],
        capture_output=True,
        text=True,
    )
    assert cp_clean.returncode == 0, cp_clean.stdout + cp_clean.stderr

    cp_leak = subprocess.run(
        [
            sys.executable,
            "-m",
            "pytest",
            "-q",
            "-p",
            "no:cacheprovider",
            "--rewind-check-state-leak",
            "-k",
            "test_env_leak",
            str(leak_file),
        ],
        capture_output=True,
        text=True,
    )
    assert cp_leak.returncode != 0
    assert "State leak detected" in (cp_leak.stdout + cp_leak.stderr)
    assert "REWIND_LEAKED_ENV" in (cp_leak.stdout + cp_leak.stderr)

    # Direct RewindSession check_state_leak catches unjoined non-daemon RewindThread
    project_root = Path(__file__).resolve().parent.parent
    run_dir = tmp_path / "session-thread-leak"
    stop_ev = threading.Event()

    def leak_thread() -> None:
        t = threading.Thread(target=lambda: stop_ev.wait(5.0), daemon=False)
        t.start()
        # Intentionally omit t.join()

    res_thread_leak = RewindSession(
        run_dir=run_dir,
        mode="run",
        seed=0,
        include_paths=[project_root],
        project_root=project_root,
        check_state_leak=True,
    ).run(leak_thread)
    stop_ev.set()
    assert res_thread_leak.status == "fail"
    assert res_thread_leak.failure is not None
    assert "State leak detected" in res_thread_leak.failure.message
    assert any(
        ev["kind"] == "STEP" and ev["op"] == "state.leak" for ev in _read_events(run_dir)
    )

    # WorkerConfig end-to-end testOrderSeed + checkStateLeak
    order_log.unlink()
    worker_run_dir = tmp_path / "worker-order-run"
    cfg_path = tmp_path / "worker_order.json"
    cfg_path.write_text(
        json.dumps(
            {
                "runId": "order-1",
                "runDir": str(worker_run_dir),
                "mode": "run",
                "strategy": "pct",
                "seed": 0,
                "depth": 3,
                "maxSteps": 100000,
                "timeoutVirtualNs": 30000000000,
                "target": str(order_test_file),
                "targetKind": "pytest",
                "projectRoot": str(tmp_path),
                "testOrderSeed": 42,
                "checkStateLeak": True,
            }
        ),
        encoding="utf-8",
    )
    env = dict(os.environ)
    env["REWIND_CONFIG"] = str(cfg_path)
    worker_cp = subprocess.run(
        [sys.executable, "-m", "rewindpy.worker"],
        env=env,
        capture_output=True,
        text=True,
    )
    assert worker_cp.returncode == 0, worker_cp.stdout + worker_cp.stderr
    assert order_log.read_text().splitlines() == o1_a
    assert any(
        ev["kind"] == "RANDOM" and ev["op"] == "test.order_shuffle" and ev["detail"] == "seed=42"
        for ev in _read_events(worker_run_dir)
    )


def test_detect_subprocess_orphan_killed_and_fails(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")
    if os.name != "posix":
        pytest.skip("POSIX process-group orphan detection test")

    project_root = Path(__file__).resolve().parent.parent
    pid_file = tmp_path / "orphan.pid"
    run_dir = tmp_path / "orphan-run"

    def spawn_orphan() -> None:
        code = (
            "import subprocess, sys, pathlib; "
            f"p = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(30)']); "
            f"pathlib.Path({str(pid_file)!r}).write_text(str(p.pid))"
        )
        cp = subprocess.run([sys.executable, "-c", code], check=True)
        assert cp.returncode == 0

    res = RewindSession(
        run_dir=run_dir,
        mode="run",
        seed=0,
        include_paths=[project_root],
        project_root=project_root,
        detect_subprocess=True,
    ).run(spawn_orphan)

    orphan_pid = int(pid_file.read_text(encoding="utf-8").strip())
    # Give OS brief moment if reaping; orphan must be dead
    dead = False
    for _ in range(20):
        try:
            os.kill(orphan_pid, 0)
            time.sleep(0.05)
        except ProcessLookupError:
            dead = True
            break
    assert dead, f"Orphan process {orphan_pid} should have been terminated"

    assert res.status == "fail"
    assert res.failure is not None
    assert res.failure.kind == "external_io"
    assert "Orphan subprocess detected" in res.failure.message
    orphan_events = [
        ev for ev in _read_events(run_dir) if ev["kind"] == "EXTERNAL_IO" and ev["op"] == "subprocess.orphan"
    ]
    assert len(orphan_events) == 1
    assert f"pid={orphan_pid}" in orphan_events[0]["detail"]


def test_hardcoded_bind_port_flagged_and_ephemeral_allowed(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    project_root = Path(__file__).resolve().parent.parent

    # Find an ephemeral free port first, then release it for deterministic hardcoded bind test
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as probe:
        probe.bind(("127.0.0.1", 0))
        fixed_port = int(probe.getsockname()[1])

    def bind_ephemeral_only() -> None:
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
            s.bind(("127.0.0.1", 0))

    eph_dir = tmp_path / "bind-ephemeral"
    res_eph = RewindSession(
        run_dir=eph_dir,
        mode="run",
        seed=0,
        include_paths=[project_root],
        project_root=project_root,
        fail_on_external_io=True,
    ).run(bind_ephemeral_only)
    assert res_eph.status == "pass"
    assert not any(ev["kind"] == "EXTERNAL_IO" for ev in _read_events(eph_dir))

    def bind_hardcoded() -> None:
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
            s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            s.bind(("127.0.0.1", fixed_port))

    detect_dir = tmp_path / "bind-detect"
    res_det = RewindSession(
        run_dir=detect_dir,
        mode="run",
        seed=0,
        include_paths=[project_root],
        project_root=project_root,
        detect_external_io=True,
    ).run(bind_hardcoded)
    assert res_det.status == "pass"
    bind_evs = [
        ev for ev in _read_events(detect_dir) if ev["kind"] == "EXTERNAL_IO" and ev["op"] == "socket.bind"
    ]
    assert len(bind_evs) == 1
    assert f"hardcoded_port={fixed_port}" in bind_evs[0]["detail"]

    res_fail = RewindSession(
        run_dir=tmp_path / "bind-fail",
        mode="run",
        seed=0,
        include_paths=[project_root],
        project_root=project_root,
        fail_on_external_io=True,
    ).run(bind_hardcoded)
    assert res_fail.status == "fail"
    assert res_fail.failure is not None
    assert "hardcoded socket.bind" in res_fail.failure.message


def test_tcp_partial_read_and_subprocess_synonyms_and_udp_untouched(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    project_root = Path(__file__).resolve().parent.parent
    payload = b"A" * 128

    def make_tcp_naive_read(port: int, srv: socket.socket) -> Any:
        def tcp_naive_read() -> None:
            with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as cli:
                cli.connect(("127.0.0.1", port))
                conn, _ = srv.accept()
                try:
                    conn.sendall(payload)
                    chunk = cli.recv(1024)
                    assert len(chunk) == len(payload), f"partial read: got {len(chunk)} bytes"
                finally:
                    conn.close()
        return tcp_naive_read

    srv_ephemeral = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv_ephemeral.bind(("127.0.0.1", 0))
    srv_ephemeral.listen(4)
    eph_port = int(srv_ephemeral.getsockname()[1])
    tcp_naive_read = make_tcp_naive_read(eph_port, srv_ephemeral)

    try:
        fail_dir = tmp_path / "tcp-partial-1"
        res_tcp = RewindSession(
            run_dir=fail_dir,
            mode="run",
            seed=5,
            include_paths=[project_root],
            project_root=project_root,
            fault_inject=["tcp_partial_read"],
        ).run(tcp_naive_read)
        assert res_tcp.status == "fail"
        assert res_tcp.failure is not None
        assert "partial read" in res_tcp.failure.message
        assert any(
            ev["kind"] == "EXTERNAL_IO" and ev["op"] == "socket.partial_read"
            for ev in _read_events(fail_dir)
        )

        # Replay identically
        res_tcp_rep = RewindSession(
            run_dir=tmp_path / "tcp-partial-replay",
            mode="replay",
            seed=5,
            include_paths=[project_root],
            project_root=project_root,
            parent_schedule_path=fail_dir / "schedule.bin",
            fault_inject=["tcp-partial-read"],
        ).run(tcp_naive_read)
        assert res_tcp_rep.status == "fail"
        assert res_tcp_rep.event_hash == res_tcp.event_hash
        assert res_tcp_rep.failure is not None
        assert res_tcp_rep.failure.message == res_tcp.failure.message
    finally:
        srv_ephemeral.close()

    # recv_into also respects partial read, while SOCK_DGRAM UDP is never truncated
    def tcp_recv_into_and_udp() -> None:
        srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        srv.bind(("127.0.0.1", 0))
        srv.listen(1)
        port = int(srv.getsockname()[1])
        try:
            with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as cli:
                cli.connect(("127.0.0.1", port))
                conn, _ = srv.accept()
                try:
                    conn.sendall(payload)
                    buf = bytearray(128)
                    n = cli.recv_into(buf)
                    assert 1 <= n < 128
                finally:
                    conn.close()
        finally:
            srv.close()

        # UDP datagram must NOT be truncated
        u_srv = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        u_srv.bind(("127.0.0.1", 0))
        u_port = int(u_srv.getsockname()[1])
        try:
            with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as u_cli:
                u_cli.sendto(payload, ("127.0.0.1", u_port))
                got = u_srv.recv(1024)
                assert got == payload
        finally:
            u_srv.close()

    res_udp = RewindSession(
        run_dir=tmp_path / "tcp-recv-into-udp",
        mode="run",
        seed=5,
        include_paths=[project_root],
        project_root=project_root,
        fault_inject=["tcp_partial_read"],
    ).run(tcp_recv_into_and_udp)
    assert res_udp.status == "pass"

    # subprocess_slow advances virtual time; subprocess_fail injects OSError deterministically
    t0 = time.monotonic()
    res_slow = RewindSession(
        run_dir=tmp_path / "subproc-slow",
        mode="run",
        seed=1,
        include_paths=[project_root],
        project_root=project_root,
        fault_inject=["subprocess_slow"],
    ).run(lambda: subprocess.run([sys.executable, "-c", "pass"], check=True))
    assert res_slow.status == "pass"
    assert res_slow.virtual_time_ns >= 10_000_000
    assert (time.monotonic() - t0) < 5.0

    saw_fail = False
    for seed in range(25):
        r_fail = RewindSession(
            run_dir=tmp_path / f"subproc-fail-{seed}",
            mode="run",
            seed=seed,
            include_paths=[project_root],
            project_root=project_root,
            fault_inject=["subprocess_fail"],
        ).run(lambda: subprocess.run([sys.executable, "-c", "pass"], check=True))
        if r_fail.status == "fail":
            assert r_fail.failure is not None
            assert "rewind injected subprocess fault" in r_fail.failure.message
            saw_fail = True
            break
    assert saw_fail


def test_uninstall_patches_restores_all_new_hooks() -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    install_patches()
    try:
        assert time.localtime is not orig_localtime
        assert os.listdir is not orig_listdir
        assert os.scandir is not orig_scandir
        assert socket.socket.bind is not orig_socket_bind
    finally:
        uninstall_patches()

    assert time.localtime is orig_localtime
    assert time.gmtime is orig_gmtime
    assert time.ctime is orig_ctime
    assert os.listdir is orig_listdir
    assert os.scandir is orig_scandir
    assert io.open is orig_io_open
    assert os.open is orig_os_open
    assert os.remove is orig_os_remove
    assert os.unlink is orig_os_unlink
    assert os.rmdir is orig_os_rmdir
    assert os.mkdir is orig_os_mkdir
    assert os.makedirs is orig_os_makedirs
    assert os.rename is orig_os_rename
    assert os.replace is orig_os_replace
    assert socket.socket.bind is orig_socket_bind
    import builtins
    assert builtins.open is orig_builtins_open
