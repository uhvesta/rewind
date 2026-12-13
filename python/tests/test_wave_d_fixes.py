"""Regression tests for Wave D fixes across runtime, monitor, patch, fork_server, capsule_v2, and pytest_plugin."""

from __future__ import annotations

import asyncio
import builtins
import concurrent.futures
import gc
import json
import os
from pathlib import Path
import queue
import random
import sys
import threading
import time
from types import SimpleNamespace
from typing import Any

import pytest

from rewindpy import _orig, fork_server, patch, pytest_plugin
from rewindpy.bootstrap import deactivate, get_active_bootstrap
from rewindpy.capsule_v2 import (
    CapsuleV2,
    CapsuleV2Recorder,
    set_active_capsule_recorder,
)
from rewindpy.detectors_sota import (
    SotaRuntimeConfig,
    get_active_wire_controller,
    set_sota_config,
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
# 1. Selector ssock wakeup: no 50ms kernel stall on virtual sleep
# ---------------------------------------------------------------------------


def test_wave_d_selector_ssock_no_50ms_stall(tmp_path: Path) -> None:
    async def _main() -> None:
        for _ in range(10):
            await asyncio.sleep(0.5)

    t0 = _orig.orig_monotonic()
    res = _session(tmp_path / "ssock", seed=0).run(_main)
    elapsed = _orig.orig_monotonic() - t0

    assert res.status == "pass"
    assert res.virtual_time_ns >= 5_000_000_000
    assert elapsed < 0.25


# ---------------------------------------------------------------------------
# 2. Pure-asyncio shared_op suppression & _on_py_start unmanaged tracking
# ---------------------------------------------------------------------------


def _user_probe_fn(x: int) -> int:
    return x + 1


def test_wave_d_pure_asyncio_no_shared_op_explosion_and_py_start_unmanaged(
    tmp_path: Path,
) -> None:
    run_dir = tmp_path / "pure_asyncio"
    box = _SharedBox()
    py_start_returns: list[Any] = []

    async def _worker() -> None:
        for _ in range(25):
            box.val += 1
            await asyncio.sleep(0)

    session = _session(run_dir, seed=0, detect_races=False)

    async def _main() -> None:
        if session.monitor is not None:
            py_start_returns.append(
                session.monitor._on_py_start(_user_probe_fn.__code__, 0)
            )
        await asyncio.gather(
            asyncio.create_task(_worker()),
            asyncio.create_task(_worker()),
        )

    res = session.run(_main)
    assert res.status == "pass"
    assert box.val == 50

    events = _read_events(run_dir)
    shared_ops = [ev for ev in events if ev.get("op") == "shared_op"]
    assert shared_ops == []
    assert py_start_returns == [None]


# ---------------------------------------------------------------------------
# 3. Actor VC cross-thread race, LifoQueue/PriorityQueue HB, Future, asyncio.Queue
# ---------------------------------------------------------------------------


def test_wave_d_actor_vc_cross_thread_race_and_lifo_priority_queue_hb(
    tmp_path: Path,
) -> None:
    # 3a. asyncio.LifoQueue pairs popped item with its actual producer's VC:
    #     no false positive on popped producer B, real race on non-popped producer A.
    for check_non_popped in (False, True):
        run_dir = tmp_path / f"lifo_{check_non_popped}"
        state_a = _SharedBox()
        state_b = _SharedBox()

        async def _main_lifo_async() -> None:
            alq: asyncio.LifoQueue[str] = asyncio.LifoQueue()

            async def _prod_a() -> None:
                state_a.val = 1
                alq.put_nowait("A")
                await asyncio.sleep(10)

            async def _prod_b() -> None:
                state_b.val = 2
                alq.put_nowait("B")
                await asyncio.sleep(10)

            ta = asyncio.create_task(_prod_a())
            await asyncio.sleep(0)
            tb = asyncio.create_task(_prod_b())
            await asyncio.sleep(0)

            popped = alq.get_nowait()
            assert popped == "B"
            if check_non_popped:
                _ = state_a.val
            else:
                _ = state_b.val
            ta.cancel()
            tb.cancel()
            await asyncio.gather(ta, tb, return_exceptions=True)

        res = _session(run_dir, seed=0, detect_races=True).run(_main_lifo_async)
        assert res.status == "pass"
        races = [ev for ev in _read_events(run_dir) if ev.get("op") == "diag.data_race"]
        if check_non_popped:
            assert len(races) >= 1
        else:
            assert races == []

    # 3b. asyncio.PriorityQueue + threading PriorityQueue/LifoQueue HB envelopes:
    for check_non_popped in (False, True):
        run_dir = tmp_path / f"prio_{check_non_popped}"
        state_low = _SharedBox()
        state_high = _SharedBox()

        async def _main_prio_async() -> None:
            apq: asyncio.PriorityQueue[tuple[int, str]] = asyncio.PriorityQueue()

            async def _prod_low() -> None:
                state_low.val = 10
                apq.put_nowait((10, "low"))
                await asyncio.sleep(10)

            async def _prod_high() -> None:
                state_high.val = 1
                apq.put_nowait((1, "high"))
                await asyncio.sleep(10)

            tl = asyncio.create_task(_prod_low())
            await asyncio.sleep(0)
            th = asyncio.create_task(_prod_high())
            await asyncio.sleep(0)

            prio, tag = apq.get_nowait()
            assert (prio, tag) == (1, "high")
            if check_non_popped:
                _ = state_low.val
            else:
                _ = state_high.val
            tl.cancel()
            th.cancel()
            await asyncio.gather(tl, th, return_exceptions=True)

        res = _session(run_dir, seed=0, detect_races=True).run(_main_prio_async)
        assert res.status == "pass"
        races = [ev for ev in _read_events(run_dir) if ev.get("op") == "diag.data_race"]
        if check_non_popped:
            assert len(races) >= 1
        else:
            assert races == []

    # Also verify threading LifoQueue / PriorityQueue unwrap _PriorityHBEnvelope cleanly
    tlq: queue.LifoQueue[str] = queue.LifoQueue()
    tpq: queue.PriorityQueue[tuple[int, str]] = queue.PriorityQueue()
    tlq.put("first")
    tlq.put("second")
    assert tlq.get_nowait() == "second"
    tpq.put((5, "low"))
    tpq.put((1, "high"))
    assert tpq.get_nowait() == (1, "high")

    # 3c. _actor_vc_happens_before does NOT suppress race from T0:task:k to T1 via stale prev_tid_clk
    hb_checks: list[bool] = []
    sess_vc = _session(tmp_path / "actor_vc", seed=0, detect_races=True)

    def _check_actor_vc() -> None:
        sched = sess_vc.scheduler
        assert sched is not None
        hb_checks.append(
            sched._actor_vc_happens_before(
                curr_actor_vc={},
                caller_vc=[5, 1],
                caller_tid=1,
                other_actor=(0, 2),
                prev_clk=1,
                prev_tid_clk=3,
            )
        )

    assert sess_vc.run(_check_actor_vc).status == "pass"
    assert hb_checks == [False]

    # 3d. concurrent.futures.Future.result() (already finished before .result())
    #     and asyncio.Queue (put_nowait/get_nowait) establish HB with zero false positives.
    run_cf = tmp_path / "cf_future"
    cf_box = _SharedBox()

    def _main_cf() -> None:
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            def _work() -> int:
                cf_box.val = 42
                return 42

            fut = pool.submit(_work)
            while not fut.done():
                time.sleep(0)
            assert fut.result() == 42
            assert cf_box.val == 42

    res_cf = _session(run_cf, seed=0, detect_races=True).run(_main_cf)
    assert res_cf.status == "pass"
    assert [ev for ev in _read_events(run_cf) if ev.get("op") == "diag.data_race"] == []

    run_aq = tmp_path / "asyncio_queue"
    aq_box = _SharedBox()

    async def _main_aq() -> None:
        aq: asyncio.Queue[str] = asyncio.Queue()

        async def _producer() -> None:
            aq_box.val = 99
            aq.put_nowait("msg")

        async def _consumer() -> None:
            while aq.empty():
                await asyncio.sleep(0)
            item = aq.get_nowait()
            assert item == "msg"
            assert aq_box.val == 99

        await asyncio.gather(
            asyncio.create_task(_producer()),
            asyncio.create_task(_consumer()),
        )

    res_aq = _session(run_aq, seed=0, detect_races=True).run(_main_aq)
    assert res_aq.status == "pass"
    assert [ev for ev in _read_events(run_aq) if ev.get("op") == "diag.data_race"] == []


# ---------------------------------------------------------------------------
# 4. _DeterministicTaskSet algebra, asyncio.wait return type, and GC disable
# ---------------------------------------------------------------------------


def test_wave_d_deterministic_task_set_algebra_and_asyncio_wait_and_gc(
    tmp_path: Path,
) -> None:
    DTS = patch._DeterministicTaskSet
    a = DTS(["c", "a", "b"])
    b = DTS(["b", "d", "a"])

    diff = a - b
    inter = a & b
    uni = a | b
    sym = a ^ b
    assert type(diff) is DTS and list(diff) == ["c"]
    assert type(inter) is DTS and list(inter) == ["a", "b"]
    assert type(uni) is DTS and list(uni) == ["c", "a", "b", "d"]
    assert type(sym) is DTS and list(sym) == ["c", "d"]

    m_diff = a.difference(b)
    m_inter = a.intersection(b)
    m_uni = a.union(b)
    assert type(m_diff) is DTS and list(m_diff) == ["c"]
    assert type(m_inter) is DTS and list(m_inter) == ["a", "b"]
    assert type(m_uni) is DTS and list(m_uni) == ["c", "a", "b", "d"]

    a_sub = a.copy()
    a_sub -= b
    assert type(a_sub) is DTS and list(a_sub) == ["c"]

    a_or = a.copy()
    a_or |= b
    assert type(a_or) is DTS and list(a_or) == ["c", "a", "b", "d"]

    wait_types: list[tuple[type[Any], type[Any]]] = []
    gc_inside: list[bool] = []

    async def _main() -> None:
        gc_inside.append(gc.isenabled())
        t1 = asyncio.create_task(asyncio.sleep(0.01, result=1))
        t2 = asyncio.create_task(asyncio.sleep(0.05, result=2))
        done, pending = await asyncio.wait(
            [t1, t2], return_when=asyncio.FIRST_COMPLETED
        )
        wait_types.append((type(done), type(pending)))
        await t2

    gc.enable()
    assert gc.isenabled() is True
    res = _session(tmp_path / "dts_wait_gc", seed=0).run(_main)
    assert res.status == "pass"
    assert gc_inside == [False]
    assert gc.isenabled() is True
    assert wait_types == [(DTS, DTS)]


# ---------------------------------------------------------------------------
# 5. fork_server OS thread guard & fd redirect state symbol
# ---------------------------------------------------------------------------


def test_wave_d_fork_server_can_fork_and_redirect_fds(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    del tmp_path
    monkeypatch.setattr(_orig, "orig_active_count", lambda: 1)
    monkeypatch.setattr(_orig, "orig_enumerate", lambda: [object()])
    monkeypatch.setattr(fork_server, "os_thread_count", lambda: 2)

    assert fork_server._has_background_threads() is True
    assert hasattr(fork_server, "_REDIRECTED_OLD_STREAMS")


# ---------------------------------------------------------------------------
# 6. CapsuleV2 atomic write, F3, F5, WorkerResult, and pytest_plugin hooks
# ---------------------------------------------------------------------------


def test_wave_d_capsule_v2_atomic_f3_f5_and_cl02_worker_result(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    proj = tmp_path / "proj"
    (proj / "tests").mkdir(parents=True)
    git_refs = proj / ".git" / "refs" / "heads"
    git_refs.mkdir(parents=True)
    expected_sha = "a" * 40
    (proj / ".git" / "HEAD").write_text("ref: refs/heads/main\n", encoding="utf-8")
    (git_refs / "main").write_text(expected_sha + "\n", encoding="utf-8")

    cap_path = tmp_path / "capsules" / "capsule-v2.bin"
    recorder = CapsuleV2Recorder()
    recorder.begin_test(
        "tests/test_sample.py::test_flaky",
        output_path=cap_path,
        rootpath=proj,
    )

    inside_frame = f"{proj / 'tests' / 'test_sample.py'}:42:test_flaky"
    outside_frame = "/outside/lib/mod.py:9:helper"
    recorder.freeze_on_failure(
        target_id="tests/test_sample.py::test_flaky",
        exception_class="AssertionError",
        message="boom",
        stack_frames=[inside_frame, outside_frame],
        frozen_before_teardown=True,
        sample_threads=False,
    )
    flushed = recorder.flush_frozen()
    assert flushed == cap_path
    assert cap_path.is_file()
    leftover_tmps = [p for p in cap_path.parent.iterdir() if ".tmp." in p.name]
    assert leftover_tmps == []

    decoded = CapsuleV2.read_binary_file(cap_path)
    props = decoded.env_file_table.sys_props
    assert props["python.executable"] == sys.executable
    assert props["python.prefix"] == sys.prefix
    assert props["project.rootpath"] == _orig.safe_realpath(proj)
    assert props["git.sha"] == expected_sha
    assert decoded.failure_anchor.stack_frames == [
        "tests/test_sample.py:42:test_flaky",
        "/outside/lib/mod.py:9:helper",
    ]

    # F3: subsequent passing rerun in the same session must NOT unlink failed capsule
    recorder.begin_test(
        "tests/test_sample.py::test_flaky",
        output_path=cap_path,
        rootpath=proj,
    )
    assert recorder.reset_on_pass(target_id="tests/test_sample.py::test_flaky") is False
    assert cap_path.is_file()

    # CL-02: WorkerResult.to_dict() emits validCompletion and hadExternalIo
    res = _session(tmp_path / "cl02_run", seed=0).run(lambda: None)
    res_dict = res.to_dict()
    assert res_dict["validCompletion"] is True
    assert res_dict["hadExternalIo"] is False

    # F2 & F5 in pytest_plugin: always-on hooks install/record/restore cleanly (when unpatched)
    patch.uninstall_patches()
    orig_time_fn = time.time
    orig_mono_fn = time.monotonic
    orig_rand_fn = random.random
    orig_getenv_fn = os.getenv
    orig_open_fn = builtins.open
    orig_lock_fn = threading.Lock

    monkeypatch.setenv("REWIND_TEST_ALWAYS_ON_ENV", "hello")
    sample_file = proj / "tests" / "data.txt"
    sample_file.write_text("payload\n", encoding="utf-8")

    pytest_plugin._install_always_on_hooks()
    pytest_plugin._install_always_on_hooks()
    try:
        hook_rec = CapsuleV2Recorder()
        hook_rec.begin_test("tests/test_sample.py::test_hooks", rootpath=proj)
        prev = set_active_capsule_recorder(hook_rec)
        try:
            _ = time.time()
            _ = time.monotonic()
            _ = random.random()
            _ = os.getenv("REWIND_TEST_ALWAYS_ON_ENV")
            with open(sample_file, "r", encoding="utf-8") as fh:
                _ = fh.read()
            lk = threading.Lock()
            with lk:
                pass
        finally:
            set_active_capsule_recorder(prev)

        cap = hook_rec.freeze_on_failure(
            target_id="tests/test_sample.py::test_hooks",
            exception_class="RuntimeError",
            message="hook-check",
            stack_frames=[],
            sample_threads=False,
        )
        assert len(cap.clock_rng_entries) >= 3
        assert len(cap.sync_ring) >= 2
        assert cap.env_file_table.env_vars.get("REWIND_TEST_ALWAYS_ON_ENV") == "hello"
        assert str(sample_file) in cap.env_file_table.workspace_files_read
    finally:
        pytest_plugin._uninstall_always_on_hooks()
        assert time.time is not orig_time_fn  # refcount=1 still active
        pytest_plugin._uninstall_always_on_hooks()

    assert time.time is orig_time_fn
    assert time.monotonic is orig_mono_fn
    assert random.random is orig_rand_fn
    assert os.getenv is orig_getenv_fn
    assert builtins.open is orig_open_fn
    assert threading.Lock is orig_lock_fn

    # Verify _extract_rewind_options forwards all 9 _SOTA_CLI_OPTIONS
    opt_values = {
        "--rewind": False,
        "--rewind-seed": None,
        "--rewind-seeds": None,
        "--rewind-strategy": "pct",
        "--rewind-depth": 3,
        "--rewind-max-steps": 100_000,
        "--rewind-preempt-on": "shared-op",
        "--rewind-step-cost-ns": None,
        "--rewind-sleep-jitter-pct": None,
        "--rewind-fail-on-unmanaged": False,
        "--rewind-detect-external-io": False,
        "--rewind-fail-on-external-io": False,
        "--rewind-fault-inject": None,
        "--rewind-clock-chaos": False,
        "--rewind-clock-epoch-preset": None,
        "--rewind-listdir-shuffle": False,
        "--rewind-hermetic-fs": False,
        "--rewind-fail-on-unhermetic-fs": False,
        "--rewind-gc-chaos": False,
        "--rewind-test-order-seed": None,
        "--rewind-check-state-leak": False,
        "--rewind-detect-subprocess": False,
        "--rewind-detect-lock-cycles": False,
        "--rewind-detect-races": False,
        "--rewind-check-resource-leaks": False,
        "--rewind-cancel-chaos": False,
        "--rewind-seed-entropy": False,
        "--rewind-pct-horizon": None,
        "--rewind-conflict-site": None,
        "--rewind-spurious-wakeups": False,
        "--rewind-timeout-chaos": False,
        "--rewind-stale-reads": False,
        "--rewind-interrupt-chaos": False,
        "--rewind-collection-shuffle": False,
        "--rewind-check-static-mutation": False,
        "--rewind-detect-port-leaks": False,
        "--rewind-detect-check-then-act": False,
        "--rewind-detect-fragile-asserts": False,
        "--rewind-check-temp-collisions": False,
        "--rewind-no-manifest": False,
        "--rewind-sql-row-shuffle": True,
        "--rewind-detect-fs-case-mismatch": False,
        "--rewind-tz-chaos": True,
        "--rewind-locale-chaos": False,
        "--rewind-fs-chaos": False,
        "--rewind-dns-chaos": True,
        "--rewind-net-record": False,
        "--rewind-net-replay": False,
        "--rewind-detect-async-leaks": True,
    }
    fake_item = SimpleNamespace(
        config=SimpleNamespace(getoption=lambda name: opt_values.get(name, False)),
        get_closest_marker=lambda _name: None,
        obj=object(),
    )
    extracted = pytest_plugin._extract_rewind_options(fake_item)  # type: ignore[arg-type]
    assert extracted is not None
    assert extracted["sql_row_shuffle"] is True
    assert extracted["tz_chaos"] is True
    assert extracted["dns_chaos"] is True
    assert extracted["detect_async_leaks"] is True
    assert extracted["fs_chaos"] is False
