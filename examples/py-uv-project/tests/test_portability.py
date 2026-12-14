"""Cross-host portability, granularity, watchdog progress, selector polling, and worker delegation tests."""

from __future__ import annotations

import asyncio
import concurrent.futures
import datetime
import gc
import json
import os
import queue
import select
import selectors
import shutil
import socket
import subprocess
import sys
import threading
import time
import unittest
import weakref
from pathlib import Path

import pytest

from rewindpy._orig import (
    orig_cpu_count,
    orig_get_ident,
    orig_monotonic,
    orig_select_select,
    orig_sleep,
    orig_socket_accept,
    orig_socket_recv,
    orig_socket_recv_into,
)
from rewindpy.monitor import RewindMonitor
from rewindpy.patch import install_patches, uninstall_patches
from rewindpy.protocol import WorkerConfig, read_worker_config
from rewindpy.runtime import RewindSession, RewindUnsupportedPythonError, ensure_supported_python
from rewindpy.scheduler import get_active_scheduler
from rewindpy.worker import _build_target_callable


def _find_rewindpy_bin() -> str:
    found = shutil.which("rewindpy")
    if found:
        return found
    repo_root = Path(__file__).resolve().parents[3]
    for profile in ("release", "debug"):
        cand = repo_root / "target" / profile / "rewindpy"
        if cand.is_file():
            return str(cand)
    pytest.skip("rewindpy CLI binary not built")


def test_worker_config_parses_portability_fields(tmp_path: Path) -> None:
    cfg_default = tmp_path / "default.worker_config.json"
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
    parsed_def = read_worker_config(cfg_default)
    assert parsed_def.virtual_cpus == 4
    assert parsed_def.timezone == "UTC"
    assert parsed_def.locale == "ROOT"
    assert parsed_def.granularity == "full"

    cfg_custom = tmp_path / "custom.worker_config.json"
    cfg_custom.write_text(
        json.dumps(
            {
                "runId": "r2",
                "runDir": str(tmp_path / "r2"),
                "target": "tests/test_counter.py",
                "virtualCpus": 8,
                "timezone": "America/New_York",
                "locale": "en_US",
                "granularity": "sync",
            }
        ),
        encoding="utf-8",
    )
    parsed_custom = read_worker_config(cfg_custom)
    assert parsed_custom.virtual_cpus == 8
    assert parsed_custom.timezone == "America/New_York"
    assert parsed_custom.locale == "en_US"
    assert parsed_custom.granularity == "sync"


def test_cross_host_portability_tz_and_vcpus_via_rewindpy_check(tmp_path: Path) -> None:
    rewindpy_bin = _find_rewindpy_bin()
    project_root = Path(__file__).resolve().parent.parent

    target_script = tmp_path / "portability_target.py"
    target_script.write_text(
        """
import concurrent.futures
import datetime
import os
import time

assert os.cpu_count() == 4, f"expected virtual_cpus=4, got {os.cpu_count()}"
if hasattr(os, "process_cpu_count"):
    assert os.process_cpu_count() == 4, f"expected process_cpu_count=4, got {os.process_cpu_count()}"

assert time.timezone == 0, f"expected UTC time.timezone=0, got {time.timezone}"
lt = time.localtime(time.time())
assert lt.tm_zone == "UTC" or lt.tm_gmtoff == 0, f"unexpected localtime: {lt}"
dt_offset = datetime.datetime.now().astimezone().utcoffset()
assert dt_offset is not None and dt_offset.total_seconds() == 0, f"unexpected datetime offset: {dt_offset}"

def work(x: int) -> int:
    return x * 2 + int(time.monotonic_ns() > 0)

with concurrent.futures.ThreadPoolExecutor(max_workers=None) as pool:
    assert pool._max_workers == 8, f"expected min(32, 4+4)=8, got {pool._max_workers}"
    results = list(pool.map(work, range(6)))

assert len(results) == 6
""".lstrip(),
        encoding="utf-8",
    )

    hashes: dict[str, str] = {}
    for tz_label, tz_val in (("utc", "UTC"), ("tokyo", "Asia/Tokyo")):
        store_dir = tmp_path / f"store-{tz_label}"
        env = os.environ.copy()
        env["TZ"] = tz_val
        proc = subprocess.run(
            [
                rewindpy_bin,
                "--python",
                sys.executable,
                "--runner",
                "script",
                "check",
                "--store",
                str(store_dir),
                "--seeds",
                "1",
                "--seed",
                "7",
                "--keep-passing",
                "1",
                "--json",
                str(target_script),
            ],
            cwd=str(project_root),
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )
        assert proc.returncode == 0, f"rewindpy check failed under TZ={tz_val}:\nSTDOUT:\n{proc.stdout}\nSTDERR:\n{proc.stderr}"
        payload = json.loads(proc.stdout)
        assert payload["failed"] == 0
        assert payload["passed"] == 1
        hashes[tz_label] = payload["retainedPassing"][0]["eventHash"]

    assert hashes["utc"] == hashes["tokyo"]


def test_tz_restored_on_session_exit(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    monkeypatch.setenv("TZ", "Asia/Tokyo")
    if hasattr(time, "tzset"):
        time.tzset()

    observed_inside: dict[str, int] = {}

    def fn() -> None:
        observed_inside["timezone"] = time.timezone
        observed_inside["cpu"] = os.cpu_count() or -1

    res = RewindSession(
        run_dir=tmp_path / "tz-restore",
        mode="run",
        seed=1,
        virtual_cpus=6,
        timezone="UTC",
        include_paths=[Path(__file__).resolve().parent],
        project_root=Path(__file__).resolve().parent.parent,
    ).run(fn)
    assert res.status == "pass"
    assert observed_inside["timezone"] == 0
    assert observed_inside["cpu"] == 6
    assert os.environ.get("TZ") == "Asia/Tokyo"
    assert os.cpu_count() == orig_cpu_count()


def test_granularity_sync_skips_line_events(tmp_path: Path) -> None:
    rewindpy_bin = _find_rewindpy_bin()
    project_root = Path(__file__).resolve().parent.parent

    target_script = tmp_path / "sync_target.py"
    target_script.write_text(
        """
import threading

lock = threading.Lock()
items = []

def worker(val: int) -> None:
    x = val + 1
    y = x * 2
    with lock:
        items.append(y)

t1 = threading.Thread(target=worker, args=(1,))
t2 = threading.Thread(target=worker, args=(2,))
t1.start()
t2.start()
t1.join()
t2.join()
assert sorted(items) == [4, 6]
""".lstrip(),
        encoding="utf-8",
    )

    store_dir = tmp_path / "store-sync"
    proc = subprocess.run(
        [
            rewindpy_bin,
            "--python",
            sys.executable,
            "--runner",
            "script",
            "check",
            "--store",
            str(store_dir),
            "--granularity",
            "sync",
            "--seeds",
            "1",
            "--seed",
            "11",
            "--keep-passing",
            "1",
            "--json",
            str(target_script),
        ],
        cwd=str(project_root),
        capture_output=True,
        text=True,
        check=False,
    )
    assert proc.returncode == 0, f"STDOUT:\n{proc.stdout}\nSTDERR:\n{proc.stderr}"
    payload = json.loads(proc.stdout)
    assert payload["passed"] == 1
    run_rec = payload["retainedPassing"][0]
    assert run_rec["granularity"] == "sync"
    run_id = run_rec["runId"]

    events_path = store_dir / run_id / "events.jsonl"
    events = [json.loads(line) for line in events_path.read_text(encoding="utf-8").splitlines() if line.strip()]
    assert not any(ev["kind"] == "STEP" and ev["op"] == "line" for ev in events)
    assert any(ev["kind"] == "THREAD_CREATE" for ev in events)
    assert any(ev["kind"] == "SYNC_ACQUIRE" for ev in events)


def test_watchdog_allows_cpu_bound_python_and_normalizes_c_blocking(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    project_root = Path(__file__).resolve().parent.parent

    def cpu_bound_loop() -> None:
        deadline = orig_monotonic() + 0.25
        acc = 0
        while orig_monotonic() < deadline:
            acc = (acc * 1664525 + 1013904223) & 0xFFFFFFFF
        assert acc >= 0

    cpu_res = RewindSession(
        run_dir=tmp_path / "cpu-bound",
        mode="run",
        seed=0,
        include_paths=[Path(__file__).resolve().parent],
        project_root=project_root,
        unmanaged_block_ms=100,
        exit_on_hang=False,
    ).run(cpu_bound_loop)
    assert cpu_res.status == "pass", f"CPU-bound loop falsely failed: {cpu_res.failure}"

    def real_c_block() -> None:
        orig_sleep(0.35)

    block_dir = tmp_path / "c-block"
    block_res = RewindSession(
        run_dir=block_dir,
        mode="run",
        seed=0,
        include_paths=[Path(__file__).resolve().parent],
        project_root=project_root,
        unmanaged_block_ms=100,
        exit_on_hang=False,
    ).run(real_c_block)
    assert block_res.status == "unmanaged_error"
    assert block_res.failure is not None
    assert block_res.failure.kind == "unmanaged_blocking"

    events = [
        json.loads(line)
        for line in (block_dir / "events.jsonl").read_text(encoding="utf-8").splitlines()
        if line.strip()
    ]
    unmanaged_evs = [ev for ev in events if ev["kind"] == "UNMANAGED"]
    assert len(unmanaged_evs) == 1
    assert unmanaged_evs[0]["detail"] == "blocked"


def test_zero_sleep_perf_counter_and_monotonic_advance(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    project_root = Path(__file__).resolve().parent.parent
    observed: list[tuple[float, float, int, int, float, float, int, int]] = []

    def measure() -> None:
        p1 = time.perf_counter()
        p2 = time.perf_counter()
        pn1 = time.perf_counter_ns()
        pn2 = time.perf_counter_ns()
        m1 = time.monotonic()
        m2 = time.monotonic()
        mn1 = time.monotonic_ns()
        mn2 = time.monotonic_ns()
        assert p2 > p1
        assert pn2 - pn1 == 1_000
        assert m2 > m1
        assert mn2 - mn1 == 1_000
        observed.append((p1, p2, pn1, pn2, m1, m2, mn1, mn2))

    r1 = RewindSession(
        run_dir=tmp_path / "clk-1",
        mode="run",
        seed=5,
        include_paths=[Path(__file__).resolve().parent],
        project_root=project_root,
    ).run(measure)
    r2 = RewindSession(
        run_dir=tmp_path / "clk-2",
        mode="run",
        seed=5,
        include_paths=[Path(__file__).resolve().parent],
        project_root=project_root,
    ).run(measure)
    assert r1.status == "pass"
    assert r2.status == "pass"
    assert r1.event_hash == r2.event_hash
    assert len(observed) == 2
    assert observed[0] == observed[1]


def test_cooperative_selector_polling_no_deadlock(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    project_root = Path(__file__).resolve().parent.parent

    def exercise() -> None:
        s_read, s_write = socket.socketpair()
        try:
            s_read.setblocking(False)
            received: list[bytes] = []

            def server_waiter() -> None:
                with selectors.DefaultSelector() as sel:
                    sel.register(s_read, selectors.EVENT_READ)
                    ready = sel.select(timeout=2.0)
                    assert len(ready) == 1
                    received.append(s_read.recv(16))

            t = threading.Thread(target=server_waiter)
            t.start()
            time.sleep(0.05)
            s_write.sendall(b"ping")
            t.join(timeout=2.0)
            assert not t.is_alive()
            assert received == [b"ping"]
        finally:
            s_read.close()
            s_write.close()

    res = RewindSession(
        run_dir=tmp_path / "selector-coop",
        mode="run",
        seed=3,
        include_paths=[Path(__file__).resolve().parent],
        project_root=project_root,
        unmanaged_block_ms=1000,
    ).run(exercise)
    assert res.status == "pass", f"Selector polling failed: {res.failure}"


def test_worker_delegates_unittest_and_async_targets(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    unittest_file = tmp_path / "test_ut_sample.py"
    unittest_file.write_text(
        """
import unittest

class SampleCase(unittest.TestCase):
    def setUp(self) -> None:
        self.value = 42

    def tearDown(self) -> None:
        self.value = 0

    def test_setup_ran(self) -> None:
        assert self.value == 42
""".lstrip(),
        encoding="utf-8",
    )

    cfg = WorkerConfig(
        run_id="ut-1",
        run_dir=tmp_path / "ut-run",
        mode="run",
        strategy="pct",
        seed=0,
        depth=3,
        max_steps=10_000,
        timeout_virtual_ns=10_000_000_000,
        fork_from_step=None,
        parent_schedule_path=None,
        parent_events_path=None,
        target=f"{unittest_file}::SampleCase::test_setup_ran",
        target_kind="pytest",
        preempt_on="line",
        debug=False,
        unmanaged_block_ms=2000,
        project_root=tmp_path,
    )
    target_fn, _ = _build_target_callable(cfg, tmp_path)
    # Delegated to pytest.main(...) rather than calling cls().method() directly
    assert target_fn.__name__ in ("run_pytest_node", "run_pytest_args")
    target_fn()

    async_file = tmp_path / "test_async_sample.py"
    async_file.write_text(
        """
async def test_async_fn() -> None:
    assert 1 + 1 == 2
""".lstrip(),
        encoding="utf-8",
    )
    async_cfg = WorkerConfig(
        run_id="async-1",
        run_dir=tmp_path / "async-run",
        mode="run",
        strategy="pct",
        seed=0,
        depth=3,
        max_steps=10_000,
        timeout_virtual_ns=10_000_000_000,
        fork_from_step=None,
        parent_schedule_path=None,
        parent_events_path=None,
        target=f"{async_file}::test_async_fn",
        target_kind="pytest",
        preempt_on="line",
        debug=False,
        unmanaged_block_ms=2000,
        project_root=tmp_path,
    )
    async_fn, _ = _build_target_callable(async_cfg, tmp_path)
    assert async_fn.__name__ in ("run_pytest_node", "run_pytest_args")


def test_gc_callback_reentrant_sched_lock_no_deadlock(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    project_root = Path(__file__).resolve().parent.parent
    gc_reads: list[tuple[int, int]] = []
    ev = threading.Event()

    def on_gc(phase: str, info: dict[str, object]) -> None:
        if phase == "start":
            gc_reads.append((time.monotonic_ns(), time.time_ns()))
            _ = ev.is_set()

    def workload() -> None:
        def worker() -> None:
            for i in range(30):
                _ = {"k": i, "items": list(range(10))}

        t = threading.Thread(target=worker)
        t.start()
        t.join()

    old_thresholds = gc.get_threshold()
    gc.callbacks.append(on_gc)
    try:
        gc.set_threshold(1, 1, 1)
        res = RewindSession(
            run_dir=tmp_path / "gc-reentrant",
            mode="run",
            seed=0,
            include_paths=[Path(__file__).resolve().parent],
            project_root=project_root,
            unmanaged_block_ms=1000,
        ).run(workload)
    finally:
        gc.set_threshold(*old_thresholds)
        if on_gc in gc.callbacks:
            gc.callbacks.remove(on_gc)

    assert res.status == "pass", f"GC callback re-entrancy failed: {res.failure}"
    assert len(gc_reads) > 0


def test_pct_anti_starvation_and_selector_yield_demotion(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    project_root = Path(__file__).resolve().parent.parent

    # 1. Spin loop under PCT must yield to T0 after consecutive_steps >= 64
    for seed in range(6):
        def spin_case() -> None:
            stop = threading.Event()
            spins = 0

            def spinner() -> None:
                nonlocal spins
                while not stop.is_set():
                    spins += 1

            t = threading.Thread(target=spinner)
            t.start()
            for _ in range(5):
                _ = spins
            stop.set()
            t.join()
            assert stop.is_set()

        res = RewindSession(
            run_dir=tmp_path / f"pct-antistarve-{seed}",
            mode="run",
            strategy="pct",
            seed=seed,
            depth=2,
            max_steps=4000,
            include_paths=[Path(__file__).resolve().parent],
            project_root=project_root,
            unmanaged_block_ms=1000,
        ).run(spin_case)
        assert res.status == "pass", f"PCT spin starvation at seed={seed}: {res.failure}"

    # 2. selector.select(None) with other_runnable=True demotes PCT priority so T0 runs
    for seed in range(6):
        def selector_case() -> None:
            s_read, s_write = socket.socketpair()
            try:
                s_read.setblocking(False)
                received: list[bytes] = []

                def poller() -> None:
                    with selectors.DefaultSelector() as sel:
                        sel.register(s_read, selectors.EVENT_READ)
                        ready = sel.select(None)
                        assert len(ready) == 1
                        received.append(s_read.recv(16))

                t = threading.Thread(target=poller)
                t.start()
                for _ in range(5):
                    pass
                s_write.sendall(b"ok")
                t.join()
                assert received == [b"ok"]
            finally:
                s_read.close()
                s_write.close()

        res = RewindSession(
            run_dir=tmp_path / f"pct-selector-demote-{seed}",
            mode="run",
            strategy="pct",
            seed=seed,
            depth=2,
            max_steps=4000,
            granularity="sync",
            include_paths=[Path(__file__).resolve().parent],
            project_root=project_root,
            unmanaged_block_ms=1000,
        ).run(selector_case)
        assert res.status == "pass", f"selector_yield demotion failed at seed={seed}: {res.failure}"


def test_event_is_set_yields_under_sync_granularity(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    project_root = Path(__file__).resolve().parent.parent

    def sync_event_poll() -> None:
        started = threading.Event()
        stop = threading.Event()
        polls = 0

        def worker() -> None:
            nonlocal polls
            started.set()
            while not stop.is_set():
                polls += 1

        t = threading.Thread(target=worker)
        t.start()
        while not started.is_set():
            pass
        stop.set()
        t.join()
        assert polls >= 0

    run_dir = tmp_path / "sync-event-is-set"
    res = RewindSession(
        run_dir=run_dir,
        mode="run",
        strategy="pct",
        seed=1,
        depth=2,
        max_steps=4000,
        granularity="sync",
        include_paths=[Path(__file__).resolve().parent],
        project_root=project_root,
        unmanaged_block_ms=1000,
    ).run(sync_event_poll)
    assert res.status == "pass", f"event.is_set under sync granularity failed: {res.failure}"

    events = [
        json.loads(line)
        for line in (run_dir / "events.jsonl").read_text(encoding="utf-8").splitlines()
        if line.strip()
    ]
    assert any(ev["op"] == "event.is_set" for ev in events)


def test_custom_threading_excepthook_honored(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    project_root = Path(__file__).resolve().parent.parent

    # Default hook still fails the run
    monkeypatch.setattr(threading, "excepthook", threading.__excepthook__)

    def default_fail_case() -> None:
        def boom() -> None:
            raise RuntimeError("unhandled child boom")

        t = threading.Thread(target=boom)
        t.start()
        t.join()

    default_res = RewindSession(
        run_dir=tmp_path / "excepthook-default",
        mode="run",
        seed=0,
        include_paths=[Path(__file__).resolve().parent],
        project_root=project_root,
    ).run(default_fail_case)
    assert default_res.status == "fail"
    assert default_res.failure is not None
    assert "unhandled child boom" in default_res.failure.message

    # Custom hook receives ExceptHookArgs and does not fail the run
    captured: list[threading.ExceptHookArgs] = []

    def custom_hook(args: threading.ExceptHookArgs) -> None:
        captured.append(args)

    monkeypatch.setattr(threading, "excepthook", custom_hook)
    spawned: list[threading.Thread] = []

    def custom_hook_case() -> None:
        def boom() -> None:
            raise ValueError("handled by custom excepthook")

        t = threading.Thread(target=boom, name="custom-hook-worker")
        spawned.append(t)
        t.start()
        t.join()

    custom_res = RewindSession(
        run_dir=tmp_path / "excepthook-custom",
        mode="run",
        seed=0,
        include_paths=[Path(__file__).resolve().parent],
        project_root=project_root,
    ).run(custom_hook_case)
    assert custom_res.status == "pass", f"Custom excepthook unexpectedly failed: {custom_res.failure}"
    assert len(captured) == 1
    assert captured[0].exc_type is ValueError
    assert isinstance(captured[0].exc_value, ValueError)
    assert captured[0].thread is spawned[0]


def test_rewind_queue_uses_queue_time(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    project_root = Path(__file__).resolve().parent.parent
    fake_now = [100.0]
    calls = [0]

    def fake_queue_time() -> float:
        calls[0] += 1
        fake_now[0] += 0.6
        return fake_now[0]

    def exercise_queue_time() -> None:
        monkeypatch.setattr(queue, "time", fake_queue_time)
        q: queue.Queue[int] = queue.Queue(maxsize=1)
        with pytest.raises(queue.Empty):
            q.get(timeout=1.0)
        q.put(1)
        with pytest.raises(queue.Full):
            q.put(2, timeout=1.0)

    res = RewindSession(
        run_dir=tmp_path / "queue-time",
        mode="run",
        seed=0,
        include_paths=[Path(__file__).resolve().parent],
        project_root=project_root,
    ).run(exercise_queue_time)
    assert res.status == "pass", f"RewindQueue queue.time() test failed: {res.failure}"
    assert calls[0] >= 4


def test_worker_accepts_exit_code_5_and_pytest_flags(tmp_path: Path) -> None:
    skipped_file = tmp_path / "test_skipped_module.py"
    skipped_file.write_text(
        """
import pytest
pytest.skip("platform skip", allow_module_level=True)

def test_unreachable() -> None:
    assert False
""".lstrip(),
        encoding="utf-8",
    )
    skip_cfg = WorkerConfig(
        run_id="skip-5",
        run_dir=tmp_path / "skip-run",
        mode="run",
        strategy="pct",
        seed=0,
        depth=3,
        max_steps=10_000,
        timeout_virtual_ns=10_000_000_000,
        fork_from_step=None,
        parent_schedule_path=None,
        parent_events_path=None,
        target=str(skipped_file),
        target_kind="pytest",
        preempt_on="line",
        debug=False,
        unmanaged_block_ms=2000,
        project_root=tmp_path,
    )
    skip_fn, _ = _build_target_callable(skip_cfg, tmp_path)
    skip_fn()  # exit code 5 (NO_TESTS_COLLECTED) must not raise

    tests_dir = tmp_path / "tests"
    tests_dir.mkdir()
    sample_file = tests_dir / "test_recipes.py"
    sample_file.write_text(
        """
def test_recipe_ok() -> None:
    assert 2 + 2 == 4
""".lstrip(),
        encoding="utf-8",
    )
    flags_cfg = WorkerConfig(
        run_id="flags-1",
        run_dir=tmp_path / "flags-run",
        mode="run",
        strategy="pct",
        seed=0,
        depth=3,
        max_steps=10_000,
        timeout_virtual_ns=10_000_000_000,
        fork_from_step=None,
        parent_schedule_path=None,
        parent_events_path=None,
        target='-o addopts="" tests/test_recipes.py',
        target_kind="auto",
        preempt_on="line",
        debug=False,
        unmanaged_block_ms=2000,
        project_root=tmp_path,
    )
    flags_fn, includes = _build_target_callable(flags_cfg, tmp_path)
    assert flags_fn.__name__ == "run_pytest_args"
    assert tests_dir.resolve() in includes
    flags_fn()


def test_time_polling_progress_and_reset(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    project_root = Path(__file__).resolve().parent.parent
    observed: list[tuple[int, int]] = []

    def poll_and_reset() -> None:
        # 40 polls -> sleep resets counter -> 40 more polls should not trigger 64-poll bump
        for _ in range(40):
            _ = time.time()
        t_before_sleep = time.time_ns()
        time.sleep(0.001)
        t_after_sleep = time.time_ns()
        assert t_after_sleep >= t_before_sleep + 1_000_000

        for _ in range(39):
            _ = time.time()
        t_after_40 = time.time_ns()
        # 42nd..63rd reads don't advance; 64th advances by 1ms
        for _ in range(21):
            _ = time.time_ns()
        assert time.time_ns() == t_after_40  # 63rd total poll since sleep
        t_64 = time.time_ns()
        assert t_64 - t_after_40 == 1_000_000

        # Stampede-style polling loop terminates deterministically
        start = time.time()
        iters = 0
        while (time.time() - start) < 0.05:
            iters += 1
        assert 3000 <= iters <= 3250
        observed.append((t_64, iters))

    r1 = RewindSession(
        run_dir=tmp_path / "time-poll-1",
        mode="run",
        seed=9,
        include_paths=[Path(__file__).resolve().parent],
        project_root=project_root,
    ).run(poll_and_reset)
    r2 = RewindSession(
        run_dir=tmp_path / "time-poll-2",
        mode="run",
        seed=9,
        include_paths=[Path(__file__).resolve().parent],
        project_root=project_root,
    ).run(poll_and_reset)

    assert r1.status == "pass", f"time polling progress failed: {r1.failure}"
    assert r2.status == "pass"
    assert r1.virtual_time_ns == r2.virtual_time_ns
    assert r1.event_hash == r2.event_hash
    assert len(observed) == 2 and observed[0] == observed[1]


def test_settrace_fallback_monitor_backend_and_python310_floor(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    # Python 3.10 is accepted; 3.9 is refused.
    monkeypatch.setattr(sys, "version_info", (3, 10, 0, "final", 0))
    ensure_supported_python()
    monkeypatch.setattr(sys, "version_info", (3, 9, 0, "final", 0))
    with pytest.raises(RewindUnsupportedPythonError, match="3.10"):
        ensure_supported_python()
    monkeypatch.undo()

    project_root = Path(__file__).resolve().parent.parent
    run_dir = tmp_path / "settrace-monitor"

    def exercise_settrace() -> None:
        sched = get_active_scheduler()
        assert sched is not None

        # granularity="sync" skips tracing even with force_settrace=True
        sync_mon = RewindMonitor(
            sched,
            granularity="sync",
            include_paths=[Path(__file__).resolve().parent],
            project_root=project_root,
            force_settrace=True,
        )
        sync_mon.start()
        assert sys.gettrace() is None
        assert threading.gettrace() is None
        sync_mon.stop()

        mon = RewindMonitor(
            sched,
            preempt_on="line",
            granularity="full",
            include_paths=[Path(__file__).resolve().parent],
            project_root=project_root,
            force_settrace=True,
        )
        mon.start()
        assert sys.gettrace() is not None
        assert threading.gettrace() is not None
        try:
            shared: list[int] = []

            def worker(val: int) -> None:
                a = val + 1
                b = a * 2
                shared.append(b)

            t1 = threading.Thread(target=worker, args=(1,))
            t2 = threading.Thread(target=worker, args=(2,))
            t1.start()
            t2.start()
            t1.join()
            t2.join()
            assert sorted(shared) == [4, 6]
        finally:
            mon.stop()
            assert sys.gettrace() is None
            assert threading.gettrace() is None

    res = RewindSession(
        run_dir=run_dir,
        mode="run",
        strategy="pct",
        seed=3,
        granularity="sync",
        include_paths=[Path(__file__).resolve().parent],
        project_root=project_root,
        unmanaged_block_ms=1000,
    ).run(exercise_settrace)
    assert res.status == "pass", f"settrace monitor backend failed: {res.failure}"

    events = [
        json.loads(line)
        for line in (run_dir / "events.jsonl").read_text(encoding="utf-8").splitlines()
        if line.strip()
    ]
    assert any(ev["kind"] == "STEP" and ev["op"] == "line" for ev in events)


def test_weakref_finalize_reentrant_sched_lock_and_post_run_no_deadlock_or_abort(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    project_root = Path(__file__).resolve().parent.parent
    reentrant_runs = [0]
    post_run_ok = [False]
    lock = threading.Lock()
    rlock = threading.RLock()
    cond = threading.Condition(rlock)
    ev = threading.Event()

    class _TrackedObj:
        pass

    def _finalizer_cb() -> None:
        reentrant_runs[0] += 1
        with lock:
            pass
        with rlock:
            with rlock:
                cond.notify()
        ev.set()
        ev.clear()
        _ = ev.wait(timeout=0.001)

    sess_ref: list[RewindSession] = []

    def workload() -> None:
        sched = get_active_scheduler()
        assert sched is not None

        def on_gc(phase: str, _info: dict[str, object]) -> None:
            if phase == "start" and sched._sched_lock_owner_tid == orig_get_ident():
                _finalizer_cb()

        old_thresh = gc.get_threshold()
        gc.callbacks.append(on_gc)
        try:
            gc.set_threshold(1, 1, 1)
            obj = _TrackedObj()
            weakref.finalize(obj, _finalizer_cb)
            del obj

            def worker() -> None:
                for _ in range(15):
                    with lock:
                        _ = {"payload": list(range(10))}

            t = threading.Thread(target=worker)
            t.start()
            with lock:
                _ = {"main": list(range(10))}
            t.join()
            gc.collect()
        finally:
            gc.set_threshold(*old_thresh)
            if on_gc in gc.callbacks:
                gc.callbacks.remove(on_gc)

    sess = RewindSession(
        run_dir=tmp_path / "weakref-finalize",
        mode="run",
        seed=0,
        include_paths=[Path(__file__).resolve().parent],
        project_root=project_root,
        unmanaged_block_ms=1000,
    )
    sess_ref.append(sess)
    res = sess.run(workload)
    assert res.status == "pass", f"weakref.finalize re-entrancy failed: {res.failure}"
    assert reentrant_runs[0] > 0

    # Post-run calls on finished scheduler must no-op cleanly without RewindAbortError
    sched = sess.scheduler
    assert sched is not None
    assert sched.finished is True
    assert sched.active is False
    assert sched.lock_acquire(lock, is_reentrant=False) is True
    sched.lock_release(lock, is_reentrant=False)
    assert sched.lock_acquire(rlock, is_reentrant=True) is True
    sched.lock_release(rlock, is_reentrant=True)
    assert sched.cond_wait(cond, rlock, timeout=0.01) is False
    sched.cond_notify(cond)
    sched.event_set(ev)
    sched.event_clear(ev)
    assert sched.event_wait(ev, timeout=0.01) is False
    post_run_ok[0] = True
    assert post_run_ok[0]


def test_lock_and_rlock_module_is_underscore_thread() -> None:
    install_patches()
    assert threading.Lock().__class__.__module__ == "_thread"
    assert threading.RLock().__class__.__module__ == "_thread"


def test_virtual_wall_epoch_is_2025_or_later(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    project_root = Path(__file__).resolve().parent.parent
    observed_year: list[int] = []
    observed_time: list[float] = []

    def check_date() -> None:
        observed_year.append(datetime.date.today().year)
        observed_time.append(time.time())

    res = RewindSession(
        run_dir=tmp_path / "wall-epoch",
        mode="run",
        seed=1,
        include_paths=[Path(__file__).resolve().parent],
        project_root=project_root,
    ).run(check_date)
    assert res.status == "pass", f"wall epoch check failed: {res.failure}"
    assert observed_year and observed_year[0] >= 2025
    assert observed_time and observed_time[0] >= 1_770_000_000.0


def test_cooperative_socket_accept_and_uninstall_patches(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    project_root = Path(__file__).resolve().parent.parent

    def exercise_accept() -> None:
        srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        srv.bind(("127.0.0.1", 0))
        srv.listen(4)
        srv.settimeout(2.0)
        port = int(srv.getsockname()[1])
        received: list[bytes] = []
        try:
            def client() -> None:
                time.sleep(0.01)
                with socket.create_connection(("127.0.0.1", port), timeout=2.0) as cli:
                    cli.sendall(b"hello-accept")

            t = threading.Thread(target=client)
            t.start()
            conn, _ = srv.accept()
            assert srv.gettimeout() == pytest.approx(2.0)
            try:
                received.append(conn.recv(32))
            finally:
                conn.close()
            t.join(timeout=2.0)
            assert not t.is_alive()
            assert received == [b"hello-accept"]

            # Virtual timeout on accept() with another live thread raises TimeoutError
            done = threading.Event()

            def idle_waiter() -> None:
                done.wait(timeout=1.0)

            idle = threading.Thread(target=idle_waiter)
            idle.start()
            try:
                srv.settimeout(0.005)
                with pytest.raises(TimeoutError):
                    srv.accept()
                assert srv.gettimeout() == pytest.approx(0.005)
            finally:
                done.set()
                idle.join(timeout=2.0)
        finally:
            srv.close()

    res = RewindSession(
        run_dir=tmp_path / "socket-accept",
        mode="run",
        strategy="pct",
        seed=2,
        include_paths=[Path(__file__).resolve().parent],
        project_root=project_root,
        unmanaged_block_ms=1000,
    ).run(exercise_accept)
    assert res.status == "pass", f"Cooperative socket.accept failed: {res.failure}"

    install_patches()
    assert socket.socket.accept is not orig_socket_accept
    uninstall_patches()
    try:
        assert socket.socket.accept is orig_socket_accept
    finally:
        install_patches()


def test_single_thread_asyncio_sleep_advances_virtual_time_no_unmanaged_block(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    project_root = Path(__file__).resolve().parent.parent
    observed: list[float] = []

    def workload() -> None:
        async def main_coro() -> float:
            t0 = time.monotonic()
            await asyncio.sleep(0.05)
            t1 = time.monotonic()
            return t1 - t0

        elapsed = asyncio.run(main_coro())
        observed.append(elapsed)

    wall_start = orig_monotonic()
    res = RewindSession(
        run_dir=tmp_path / "single-asyncio-sleep",
        mode="run",
        seed=1,
        include_paths=[Path(__file__).resolve().parent],
        project_root=project_root,
        unmanaged_block_ms=200,
    ).run(workload)
    wall_elapsed = orig_monotonic() - wall_start

    assert res.status == "pass", f"single-threaded asyncio.sleep failed: {res.failure}"
    assert observed and observed[0] >= 0.049
    assert res.virtual_time_ns >= 49_000_000
    assert wall_elapsed < 1.0


def test_multi_thread_selector_yield_advances_virtual_time_no_livelock(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    project_root = Path(__file__).resolve().parent.parent

    def concurrent_asyncio_loops() -> None:
        results: list[str] = []

        def run_loop(label: str, delay: float) -> None:
            async def body() -> None:
                await asyncio.sleep(delay)
                results.append(label)

            asyncio.run(body())

        t1 = threading.Thread(target=run_loop, args=("a", 0.015))
        t2 = threading.Thread(target=run_loop, args=("b", 0.02))
        t1.start()
        t2.start()
        t1.join(timeout=2.0)
        t2.join(timeout=2.0)
        assert sorted(results) == ["a", "b"]

    res = RewindSession(
        run_dir=tmp_path / "multi-selector-yield",
        mode="run",
        strategy="pct",
        seed=3,
        max_steps=5000,
        include_paths=[Path(__file__).resolve().parent],
        project_root=project_root,
        unmanaged_block_ms=1000,
    ).run(concurrent_asyncio_loops)
    assert res.status == "pass", f"concurrent selector_yield livelocked: {res.failure}"
    assert res.virtual_time_ns >= 15_000_000


def test_watchdog_does_not_pin_local_frames_across_gc(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    project_root = Path(__file__).resolve().parent.parent

    class _BuilderObj:
        pass

    def check_gc() -> None:
        def make_and_drop() -> weakref.ref[_BuilderObj]:
            obj = _BuilderObj()
            return weakref.ref(obj)

        ref = make_and_drop()
        # Let the watchdog thread sample frames at least a couple of times before collecting.
        orig_sleep(0.06)
        gc.collect()
        assert ref() is None

    res = RewindSession(
        run_dir=tmp_path / "watchdog-gc",
        mode="run",
        seed=0,
        include_paths=[Path(__file__).resolve().parent],
        project_root=project_root,
        unmanaged_block_ms=500,
    ).run(check_gc)
    assert res.status == "pass", f"watchdog frame GC test failed: {res.failure}"


def test_cooperative_select_and_socket_recv_and_recv_into(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    project_root = Path(__file__).resolve().parent.parent

    def exercise_sockets() -> None:
        # 1. Single-thread select.select with positive timeout advances virtual time without wall delay
        s_idle, s_peer = socket.socketpair()
        try:
            t_before = time.monotonic_ns()
            r, w, x = select.select([s_idle], [], [], 0.02)
            t_after = time.monotonic_ns()
            assert (r, w, x) == ([], [], [])
            assert t_after - t_before >= 19_000_000
        finally:
            s_idle.close()
            s_peer.close()

        # 2. Multi-thread select.select, socket.recv, and socket.recv_into
        srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        srv.bind(("127.0.0.1", 0))
        srv.listen(4)
        srv.settimeout(2.0)
        port = int(srv.getsockname()[1])
        try:
            def server() -> None:
                conn, _ = srv.accept()
                try:
                    req = conn.recv(64)
                    assert req == b"ping-1"
                    time.sleep(0.005)
                    conn.sendall(b"pong-1")
                    buf = bytearray(16)
                    n = conn.recv_into(buf, 6)
                    assert bytes(buf[:n]) == b"ping-2"
                    time.sleep(0.005)
                    conn.sendall(b"pong-2")
                finally:
                    conn.close()

            t = threading.Thread(target=server)
            t.start()
            with socket.create_connection(("127.0.0.1", port), timeout=2.0) as cli:
                cli.sendall(b"ping-1")
                r, _, _ = select.select([cli], [], [], 2.0)
                assert r == [cli]
                assert cli.recv(64) == b"pong-1"
                cli.sendall(b"ping-2")
                reply = bytearray(16)
                n = cli.recv_into(reply, 6)
                assert bytes(reply[:n]) == b"pong-2"
            t.join(timeout=2.0)
            assert not t.is_alive()

            # 3. Virtual timeout on recv / recv_into with another live thread
            done = threading.Event()
            idle = threading.Thread(target=lambda: done.wait(timeout=1.0))
            idle.start()
            s_a, s_b = socket.socketpair()
            try:
                s_a.settimeout(0.005)
                with pytest.raises(TimeoutError):
                    s_a.recv(16)
                assert s_a.gettimeout() == pytest.approx(0.005)
                with pytest.raises(TimeoutError):
                    s_a.recv_into(bytearray(8))
                assert s_a.gettimeout() == pytest.approx(0.005)
            finally:
                done.set()
                idle.join(timeout=2.0)
                s_a.close()
                s_b.close()
        finally:
            srv.close()

    res = RewindSession(
        run_dir=tmp_path / "coop-select-recv",
        mode="run",
        strategy="pct",
        seed=4,
        include_paths=[Path(__file__).resolve().parent],
        project_root=project_root,
        unmanaged_block_ms=1000,
    ).run(exercise_sockets)
    assert res.status == "pass", f"Cooperative select/recv failed: {res.failure}"

    install_patches()
    assert select.select is not orig_select_select
    assert socket.socket.recv is not orig_socket_recv
    assert socket.socket.recv_into is not orig_socket_recv_into
    uninstall_patches()
    try:
        assert select.select is orig_select_select
        assert socket.socket.recv is orig_socket_recv
        assert socket.socket.recv_into is orig_socket_recv_into
    finally:
        install_patches()


def test_worker_multi_token_basetemp_and_long_k_expression(tmp_path: Path) -> None:
    tests_dir = tmp_path / "tests"
    tests_dir.mkdir()
    sample = tests_dir / "test_serving.py"
    sample.write_text(
        """
from pathlib import Path

def test_alpha_ok(tmp_path: Path) -> None:
    (tmp_path / "marker.txt").write_text("ok", encoding="utf-8")
    assert (tmp_path / "marker.txt").exists()

def test_beta_skip() -> None:
    assert False
""".lstrip(),
        encoding="utf-8",
    )

    basetemp_dir = tmp_path / "wz-bt"
    cfg_multi = WorkerConfig(
        run_id="multi-1",
        run_dir=tmp_path / "run-multi",
        mode="run",
        strategy="pct",
        seed=0,
        depth=3,
        max_steps=10_000,
        timeout_virtual_ns=10_000_000_000,
        fork_from_step=None,
        parent_schedule_path=None,
        parent_events_path=None,
        target=f"tests/test_serving.py --basetemp={basetemp_dir} -k test_alpha_ok",
        target_kind="pytest",
        preempt_on="line",
        debug=False,
        unmanaged_block_ms=2000,
        project_root=tmp_path,
    )
    fn_multi, includes_multi = _build_target_callable(cfg_multi, tmp_path)
    assert fn_multi.__name__ == "run_pytest_args"
    assert tests_dir.resolve() in includes_multi
    fn_multi()
    assert list(basetemp_dir.rglob("marker.txt"))

    # >255-byte -k expression must not trigger OSError: File name too long
    padding = " or ".join(f"nonexistent_filter_symbol_{i:03d}" for i in range(15))
    long_k = f"test_alpha_ok or {padding}"
    assert len(long_k) > 255
    cfg_long_k = WorkerConfig(
        run_id="long-k-1",
        run_dir=tmp_path / "run-long-k",
        mode="run",
        strategy="pct",
        seed=0,
        depth=3,
        max_steps=10_000,
        timeout_virtual_ns=10_000_000_000,
        fork_from_step=None,
        parent_schedule_path=None,
        parent_events_path=None,
        target=f'tests/test_serving.py -k "{long_k}"',
        target_kind="auto",
        preempt_on="line",
        debug=False,
        unmanaged_block_ms=2000,
        project_root=tmp_path,
    )
    fn_long_k, includes_long_k = _build_target_callable(cfg_long_k, tmp_path)
    assert fn_long_k.__name__ == "run_pytest_args"
    assert tests_dir.resolve() in includes_long_k
    fn_long_k()

    cfg_leading_k = WorkerConfig(
        run_id="long-k-2",
        run_dir=tmp_path / "run-long-k-2",
        mode="run",
        strategy="pct",
        seed=0,
        depth=3,
        max_steps=10_000,
        timeout_virtual_ns=10_000_000_000,
        fork_from_step=None,
        parent_schedule_path=None,
        parent_events_path=None,
        target=f'-k "{long_k}" tests/test_serving.py',
        target_kind="pytest",
        preempt_on="line",
        debug=False,
        unmanaged_block_ms=2000,
        project_root=tmp_path,
    )
    fn_leading_k, _ = _build_target_callable(cfg_leading_k, tmp_path)
    assert fn_leading_k.__name__ == "run_pytest_args"
    fn_leading_k()
