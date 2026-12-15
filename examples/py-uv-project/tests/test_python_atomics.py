"""Comprehensive deterministic tests for Rewind Python atomics (Batches A & B)."""

from __future__ import annotations

import asyncio
import asyncio.runners
import concurrent.futures
import concurrent.futures.thread
import inspect
import json
import os
import queue
import secrets
import socket
import subprocess
import sys
import tempfile
import threading
import uuid
from pathlib import Path
from typing import Any

import pytest

import rewindpy
from rewindpy._orig import (
    orig_asyncio_cancel_all_tasks,
    orig_BaseEventLoop_close,
    orig_BaseEventLoop_run_until_complete,
    orig_cf_ThreadPoolExecutor,
    orig_os_urandom,
    orig_secrets_choice,
    orig_secrets_randbelow,
    orig_secrets_token_bytes,
    orig_secrets_token_hex,
    orig_secrets_token_urlsafe,
    orig_socket_init,
    orig_ThreadPoolExecutor,
    orig_uuid4,
)
from rewindpy.patch import install_patches, uninstall_patches
from rewindpy.protocol import VALID_STRATEGIES, normalize_fs_path, read_worker_config
from rewindpy.runtime import RewindSession
from rewindpy.scheduler import get_active_scheduler

_PROJECT_ROOT = Path(__file__).resolve().parent.parent
_RACE_GLOBAL: int = 0


class _Box:
    def __init__(self, val: int = 0) -> None:
        self.val = val


def _read_events(run_dir: Path) -> list[dict[str, Any]]:
    lines = (run_dir / "events.jsonl").read_text(encoding="utf-8").splitlines()
    return [json.loads(line) for line in lines if line.strip()]


# ---------------------------------------------------------------------------
# 1. Config fields & strategy "conflict"
# ---------------------------------------------------------------------------


def test_worker_config_batch_ab_defaults_and_parsing(tmp_path: Path) -> None:
    assert "conflict" in VALID_STRATEGIES

    cfg_default = tmp_path / "default.json"
    cfg_default.write_text(
        json.dumps(
            {
                "runId": "r-def",
                "runDir": str(tmp_path / "r-def"),
                "target": "tests/test_counter.py",
                "pctHorizon": "",
            }
        ),
        encoding="utf-8",
    )
    parsed_def = read_worker_config(cfg_default)
    assert parsed_def.strategy == "pct"
    assert parsed_def.detect_lock_cycles is False
    assert parsed_def.detect_races is False
    assert parsed_def.check_resource_leaks is False
    assert parsed_def.cancel_chaos is False
    assert parsed_def.seed_entropy is False
    assert parsed_def.pct_horizon is None
    assert parsed_def.conflict_sites == []

    cfg_list = tmp_path / "list.json"
    cfg_list.write_text(
        json.dumps(
            {
                "runId": "r-list",
                "runDir": str(tmp_path / "r-list"),
                "strategy": "conflict",
                "target": "tests/test_counter.py",
                "detectLockCycles": True,
                "detectRaces": True,
                "checkResourceLeaks": True,
                "cancelChaos": True,
                "seedEntropy": True,
                "pctHorizon": 8,
                "conflictSites": ["tests/a.py:10", " tests/b.py:25 ", ""],
            }
        ),
        encoding="utf-8",
    )
    parsed_list = read_worker_config(cfg_list)
    assert parsed_list.strategy == "conflict"
    assert parsed_list.detect_lock_cycles is True
    assert parsed_list.detect_races is True
    assert parsed_list.check_resource_leaks is True
    assert parsed_list.cancel_chaos is True
    assert parsed_list.seed_entropy is True
    assert parsed_list.pct_horizon == 8
    assert parsed_list.conflict_sites == ["tests/a.py:10", "tests/b.py:25"]

    cfg_csv = tmp_path / "csv.json"
    cfg_csv.write_text(
        json.dumps(
            {
                "runId": "r-csv",
                "runDir": str(tmp_path / "r-csv"),
                "target": "tests/test_counter.py",
                "conflictSites": "foo.py:12, bar.py:34 , ",
            }
        ),
        encoding="utf-8",
    )
    parsed_csv = read_worker_config(cfg_csv)
    assert parsed_csv.conflict_sites == ["foo.py:12", "bar.py:34"]

    for bad_horizon in (0, -5):
        cfg_bad_h = tmp_path / f"bad-h-{bad_horizon}.json"
        cfg_bad_h.write_text(
            json.dumps(
                {
                    "runId": "r-bad-h",
                    "runDir": str(tmp_path / "r-bad-h"),
                    "target": "tests/test_counter.py",
                    "pctHorizon": bad_horizon,
                }
            ),
            encoding="utf-8",
        )
        with pytest.raises(ValueError, match="pctHorizon must be >= 1"):
            read_worker_config(cfg_bad_h)

    cfg_bad_sites = tmp_path / "bad-sites.json"
    cfg_bad_sites.write_text(
        json.dumps(
            {
                "runId": "r-bad-s",
                "runDir": str(tmp_path / "r-bad-s"),
                "target": "tests/test_counter.py",
                "conflictSites": 123,
            }
        ),
        encoding="utf-8",
    )
    with pytest.raises(ValueError, match="conflictSites"):
        read_worker_config(cfg_bad_sites)


def test_decorator_exposes_batch_ab_options_and_conflict_strategy() -> None:
    @rewindpy.check(
        seeds=4,
        strategy="conflict",
        detect_lock_cycles=True,
        detect_races=True,
        check_resource_leaks=True,
        cancel_chaos=True,
        seed_entropy=True,
        pct_horizon=12,
        conflict_sites=["mod.py:42", "mod.py:99"],
    )
    def sample() -> None:
        pass

    cfg = getattr(sample, "_rewind_config")
    assert cfg["strategy"] == "conflict"
    assert cfg["detect_lock_cycles"] is True
    assert cfg["detect_races"] is True
    assert cfg["check_resource_leaks"] is True
    assert cfg["cancel_chaos"] is True
    assert cfg["seed_entropy"] is True
    assert cfg["pct_horizon"] == 12
    assert cfg["conflict_sites"] == ["mod.py:42", "mod.py:99"]

    with pytest.raises(ValueError, match="pct_horizon must be >= 1"):
        rewindpy.check(pct_horizon=0)

    with pytest.raises(ValueError, match="Unsupported strategy"):
        rewindpy.check(strategy="nonexistent")


def test_worker_end_to_end_with_batch_ab_config(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    target_script = tmp_path / "worker_target.py"
    target_script.write_text(
        "\n".join(
            [
                "import os",
                "import secrets",
                "import threading",
                "import uuid",
                "",
                "l1 = threading.Lock()",
                "l2 = threading.Lock()",
                "shared = {'v': 0}",
                "",
                "def t1_fn():",
                "    with l1:",
                "        with l2:",
                "            shared['v'] += 1",
                "",
                "def t2_fn():",
                "    with l2:",
                "        with l1:",
                "            shared['v'] += 1",
                "",
                "t1 = threading.Thread(target=t1_fn)",
                "t1.start()",
                "t1.join()",
                "t2 = threading.Thread(target=t2_fn)",
                "t2.start()",
                "t2.join()",
                "_ = uuid.uuid4()",
                "_ = os.urandom(8)",
                "_ = secrets.token_hex(4)",
                "assert shared['v'] == 2",
            ]
        )
        + "\n",
        encoding="utf-8",
    )

    def run_worker(run_name: str) -> tuple[dict[str, Any], list[dict[str, Any]]]:
        run_dir = tmp_path / run_name
        run_dir.mkdir(parents=True, exist_ok=True)
        cfg_path = run_dir / ".worker_config.json"
        cfg_path.write_text(
            json.dumps(
                {
                    "runId": run_name,
                    "runDir": str(run_dir),
                    "mode": "run",
                    "strategy": "conflict",
                    "seed": 7,
                    "depth": 3,
                    "maxSteps": 50000,
                    "timeoutVirtualNs": 30000000000,
                    "target": str(target_script),
                    "targetKind": "script",
                    "preemptOn": "line",
                    "debug": False,
                    "projectRoot": str(tmp_path),
                    "detectLockCycles": True,
                    "detectRaces": True,
                    "checkResourceLeaks": True,
                    "cancelChaos": False,
                    "seedEntropy": True,
                    "pctHorizon": 4,
                    "conflictSites": [f"{target_script.name}:11"],
                }
            ),
            encoding="utf-8",
        )
        env = dict(os.environ)
        env["REWIND_CONFIG"] = str(cfg_path)
        cp = subprocess.run(
            [sys.executable, "-m", "rewindpy.worker"],
            env=env,
            capture_output=True,
            text=True,
        )
        assert cp.returncode == 0, cp.stdout + cp.stderr
        res_data = json.loads((run_dir / ".worker_result.json").read_text(encoding="utf-8"))
        return res_data, _read_events(run_dir)

    res1, evs1 = run_worker("worker-run-1")
    res2, _ = run_worker("worker-run-2")

    assert res1["status"] == "pass"
    assert res1["exitCode"] == 0
    assert res1["eventHash"] == res2["eventHash"]
    assert any(ev["kind"] == "STEP" and ev["op"] == "diag.lock_cycle" for ev in evs1)
    assert any(ev["kind"] == "RANDOM" and ev["op"] == "uuid.uuid4" for ev in evs1)
    assert any(ev["kind"] == "RANDOM" and ev["op"] == "os.urandom" for ev in evs1)
    assert any(ev["kind"] == "RANDOM" and ev["op"] == "secrets.token_bytes" for ev in evs1)


# ---------------------------------------------------------------------------
# 2. #3 Passive Lock-Order Cycle Detector (detect_lock_cycles)
# ---------------------------------------------------------------------------


def test_detect_lock_cycles_sequential_inversion_dedup_and_replay(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    def workload() -> None:
        l1 = threading.Lock()
        l2 = threading.Lock()
        done = {"count": 0}

        def t1_fn() -> None:
            for _ in range(3):
                with l1:
                    with l2:
                        done["count"] += 1

        def t2_fn() -> None:
            for _ in range(3):
                with l2:
                    with l1:
                        done["count"] += 1

        # Sequential execution: zero actual deadlock, yet passive cycle detected once.
        t1 = threading.Thread(target=t1_fn)
        t1.start()
        t1.join()

        t2 = threading.Thread(target=t2_fn)
        t2.start()
        t2.join()
        assert done["count"] == 6

    run_dir = tmp_path / "lock-cycle-run"
    res = RewindSession(
        run_dir=run_dir,
        mode="run",
        seed=1,
        include_paths=[_PROJECT_ROOT],
        project_root=_PROJECT_ROOT,
        detect_lock_cycles=True,
    ).run(workload)

    assert res.status == "pass"
    cycle_evs = [
        ev for ev in _read_events(run_dir) if ev["kind"] == "STEP" and ev["op"] == "diag.lock_cycle"
    ]
    assert len(cycle_evs) == 1
    assert cycle_evs[0]["res"] == "lock:1->lock:2->lock:1"

    rep_dir = tmp_path / "lock-cycle-replay"
    rep = RewindSession(
        run_dir=rep_dir,
        mode="replay",
        seed=1,
        include_paths=[_PROJECT_ROOT],
        project_root=_PROJECT_ROOT,
        parent_schedule_path=run_dir / "schedule.bin",
        detect_lock_cycles=True,
    ).run(workload)
    assert rep.status == "pass"
    assert rep.event_hash == res.event_hash


def test_detect_lock_cycles_rlock_and_consistent_order_no_false_positives(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    def workload() -> None:
        r1 = threading.RLock()
        l1 = threading.Lock()
        l2 = threading.Lock()

        def worker() -> None:
            with r1:
                with r1:
                    pass
            with l1:
                with l2:
                    pass

        t1 = threading.Thread(target=worker)
        t2 = threading.Thread(target=worker)
        t1.start()
        t2.start()
        t1.join()
        t2.join()

    run_dir = tmp_path / "lock-cycle-clean"
    res = RewindSession(
        run_dir=run_dir,
        mode="run",
        seed=3,
        include_paths=[_PROJECT_ROOT],
        project_root=_PROJECT_ROOT,
        detect_lock_cycles=True,
    ).run(workload)
    assert res.status == "pass"
    assert not any(ev["op"] == "diag.lock_cycle" for ev in _read_events(run_dir))


# ---------------------------------------------------------------------------
# 3. #4 Passive Data-Race Detector (detect_races)
# ---------------------------------------------------------------------------


@pytest.mark.parametrize("use_settrace", [False, True])
def test_detect_races_shared_locations_monitoring_and_settrace(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, use_settrace: bool
) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    observed_settrace: list[bool] = []
    if use_settrace:
        orig_monitor_cls = rewindpy.runtime.RewindMonitor

        def make_settrace_monitor(*args: Any, **kwargs: Any) -> Any:
            mon = orig_monitor_cls(*args, force_settrace=True, **kwargs)
            orig_start = mon.start

            def tracked_start() -> None:
                orig_start()
                observed_settrace.append(mon._use_settrace)

            mon.start = tracked_start  # type: ignore[method-assign]
            return mon

        monkeypatch.setattr(rewindpy.runtime, "RewindMonitor", make_settrace_monitor)

    def workload() -> None:
        global _RACE_GLOBAL
        _RACE_GLOBAL = 0
        state = {"count": 0}
        box = _Box(0)
        items: list[int] = []

        def worker(val: int, st: dict[str, int], bx: _Box, lst: list[int]) -> None:
            global _RACE_GLOBAL
            st["count"] = val
            bx.val = val
            _RACE_GLOBAL = val
            lst.append(val)

        t1 = threading.Thread(target=worker, args=(1, state, box, items))
        t2 = threading.Thread(target=worker, args=(2, state, box, items))
        t1.start()
        t2.start()
        t1.join()
        t2.join()
        assert len(items) == 2

    run_dir = tmp_path / f"race-run-{int(use_settrace)}"
    res = RewindSession(
        run_dir=run_dir,
        mode="run",
        seed=2,
        include_paths=[_PROJECT_ROOT],
        project_root=_PROJECT_ROOT,
        detect_races=True,
    ).run(workload)

    assert res.status == "pass"
    if use_settrace:
        assert observed_settrace == [True]

    race_evs = [
        ev for ev in _read_events(run_dir) if ev["kind"] == "STEP" and ev["op"] == "diag.data_race"
    ]
    race_res = [ev["res"] for ev in race_evs]
    assert any(r.startswith("dict:") and "['count']" in r for r in race_res), race_res
    assert any(r.startswith("_Box:") and r.endswith(".val") for r in race_res), race_res
    assert any(r.startswith("global:") and r.endswith("._RACE_GLOBAL") for r in race_res), race_res
    assert any(r.startswith("list:") and r.endswith("[*]") for r in race_res), race_res

    rep_dir = tmp_path / f"race-replay-{int(use_settrace)}"
    rep = RewindSession(
        run_dir=rep_dir,
        mode="replay",
        seed=2,
        include_paths=[_PROJECT_ROOT],
        project_root=_PROJECT_ROOT,
        parent_schedule_path=run_dir / "schedule.bin",
        detect_races=True,
    ).run(workload)
    assert rep.status == "pass"
    assert rep.event_hash == res.event_hash
    if use_settrace:
        assert observed_settrace == [True, True]


def test_detect_races_no_false_positives_when_synchronized(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    def workload() -> None:
        global _RACE_GLOBAL
        _RACE_GLOBAL = 0

        # (a) Guarded by Lock and RLock
        lock = threading.Lock()
        rlock = threading.RLock()
        guarded_dict = {"count": 0}
        guarded_box = _Box(0)
        guarded_items: list[int] = []

        def lock_worker(val: int, gd: dict[str, int], gb: _Box, gl: list[int]) -> None:
            global _RACE_GLOBAL
            with lock:
                gd["count"] += val
                _RACE_GLOBAL += val
            with rlock:
                gb.val += val
                gl.append(val)

        la = threading.Thread(target=lock_worker, args=(1, guarded_dict, guarded_box, guarded_items))
        lb = threading.Thread(target=lock_worker, args=(2, guarded_dict, guarded_box, guarded_items))
        la.start()
        lb.start()
        la.join()
        lb.join()
        assert guarded_dict["count"] == 3
        assert guarded_box.val == 3
        assert _RACE_GLOBAL == 3
        assert sorted(guarded_items) == [1, 2]

        # (b) Pre-spawn write -> Thread.start() -> Thread.join() -> post-join read
        handoff_dict = {"x": 0}
        handoff_box = _Box(0)
        handoff_dict["x"] = 10
        handoff_box.val = 20

        def spawn_worker(hd: dict[str, int], hb: _Box) -> None:
            hd["x"] += 5
            hb.val += 7

        t_spawn = threading.Thread(target=spawn_worker, args=(handoff_dict, handoff_box))
        t_spawn.start()
        t_spawn.join()
        assert handoff_dict["x"] == 15
        assert handoff_box.val == 27

        # (c) threading.Event set() -> wait()
        ev = threading.Event()
        ev_state = {"msg": ""}

        def ev_producer(es: dict[str, str]) -> None:
            es["msg"] = "ready"
            ev.set()

        def ev_consumer(es: dict[str, str]) -> None:
            assert ev.wait(timeout=5.0)
            assert es["msg"] == "ready"

        ep = threading.Thread(target=ev_producer, args=(ev_state,))
        ec = threading.Thread(target=ev_consumer, args=(ev_state,))
        ep.start()
        ec.start()
        ep.join()
        ec.join()

        # (d) queue.Queue put() -> get()
        q: queue.Queue[_Box] = queue.Queue()

        def q_producer() -> None:
            b = _Box(100)
            b.val = 101
            q.put(b)

        def q_consumer() -> None:
            got = q.get(timeout=5.0)
            assert got.val == 101

        qp = threading.Thread(target=q_producer)
        qc = threading.Thread(target=q_consumer)
        qp.start()
        qc.start()
        qp.join()
        qc.join()

    run_dir = tmp_path / "race-clean"
    res = RewindSession(
        run_dir=run_dir,
        mode="run",
        seed=5,
        include_paths=[_PROJECT_ROOT],
        project_root=_PROJECT_ROOT,
        detect_races=True,
    ).run(workload)
    assert res.status == "pass"
    assert not any(ev["op"] == "diag.data_race" for ev in _read_events(run_dir))


# ---------------------------------------------------------------------------
# 4. #5 Path-Normalized Replay Events
# ---------------------------------------------------------------------------


def test_normalize_fs_path_cases() -> None:
    assert (
        normalize_fs_path("/tmp/pytest-of-alice/pytest-42/test_foo0/data.txt")
        == "/tmp/pytest-of-alice/pytest-<N>/test_foo0/data.txt"
    )
    assert (
        normalize_fs_path("/private/var/folders/12/abcd/T/pytest-of-bob/pytest-7/work")
        == "/private/var/folders/12/abcd/T/pytest-of-bob/pytest-<N>/work"
    )
    assert normalize_fs_path("/tmp/tmpa1b2c3d4/work/out.txt") == "/tmp/tmp<TMP>/work/out.txt"
    assert (
        normalize_fs_path("/var/folders/xx/yy/T/tmp_abcd1234/sub/file.bin")
        == "/var/folders/xx/yy/T/tmp<TMP>/sub/file.bin"
    )
    assert (
        normalize_fs_path(r"C:\Users\alice\pytest-of-alice\pytest-9\work")
        == "C:/Users/alice/pytest-of-alice/pytest-<N>/work"
    )
    assert normalize_fs_path("tmp_output") == "tmp_output"
    assert normalize_fs_path("tmp_path") == "tmp_path"
    assert normalize_fs_path("/repo/tmp_output/tmp_path/data.json") == "/repo/tmp_output/tmp_path/data.json"


def test_hermetic_fs_listdir_shuffle_normalized_replay_parity(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    def run_in_work_dir(work_dir: Path, run_dir: Path, *, mode: str = "run", parent_sched: Path | None = None) -> Any:
        work_dir.mkdir(parents=True, exist_ok=True)
        for name in ("alpha.txt", "beta.txt", "gamma.txt"):
            (work_dir / name).write_text(name, encoding="utf-8")

        def workload() -> None:
            names = os.listdir(work_dir)
            assert set(names) == {"alpha.txt", "beta.txt", "gamma.txt"}
            sc_names = [e.name for e in os.scandir(work_dir)]
            assert set(sc_names) == {"alpha.txt", "beta.txt", "gamma.txt"}
            with open(work_dir / "alpha.txt", "r", encoding="utf-8") as fp:
                assert fp.read() == "alpha.txt"

        return RewindSession(
            run_dir=run_dir,
            mode=mode,
            seed=11,
            include_paths=[_PROJECT_ROOT],
            project_root=_PROJECT_ROOT,
            parent_schedule_path=parent_sched,
            listdir_shuffle=True,
            hermetic_fs=True,
        ).run(workload)

    work_a = tmp_path / "pytest-of-alice" / "pytest-10" / "work"
    work_b = tmp_path / "pytest-of-alice" / "pytest-99" / "work"
    res_a = run_in_work_dir(work_a, tmp_path / "run-pytest-10")
    res_b = run_in_work_dir(work_b, tmp_path / "run-pytest-99")
    assert res_a.status == "pass"
    assert res_b.status == "pass"
    assert res_a.event_hash == res_b.event_hash
    assert any(ev["op"] == "fs.listdir_shuffle" for ev in _read_events(tmp_path / "run-pytest-10"))

    with tempfile.TemporaryDirectory() as td1, tempfile.TemporaryDirectory() as td2:
        res_td1 = run_in_work_dir(Path(td1) / "work", tmp_path / "run-td1")
        res_td2 = run_in_work_dir(Path(td2) / "work", tmp_path / "run-td2")
        res_td_rep = run_in_work_dir(
            Path(td2) / "work",
            tmp_path / "replay-td2",
            mode="replay",
            parent_sched=tmp_path / "run-td1" / "schedule.bin",
        )
        assert res_td1.status == "pass"
        assert res_td2.status == "pass"
        assert res_td_rep.status == "pass"
        assert res_td1.event_hash == res_td2.event_hash == res_td_rep.event_hash


# ---------------------------------------------------------------------------
# 5. #6 & #7 pct_horizon & strategy == "conflict"
# ---------------------------------------------------------------------------


def test_pct_horizon_bounds_change_points(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    def workload() -> None:
        def noop() -> None:
            x = 1
            _ = x + 1

        t1 = threading.Thread(target=noop)
        t2 = threading.Thread(target=noop)
        t1.start()
        t2.start()
        t1.join()
        t2.join()

    for seed in range(10):
        sess = RewindSession(
            run_dir=tmp_path / f"horizon-{seed}",
            mode="run",
            strategy="pct",
            seed=seed,
            depth=5,
            pct_horizon=6,
            include_paths=[_PROJECT_ROOT],
            project_root=_PROJECT_ROOT,
        )
        res = sess.run(workload)
        assert res.status == "pass"
        assert sess.scheduler is not None
        cps = sess.scheduler._pct_change_points
        assert len(cps) == 4
        assert all(1 <= cp <= 6 for cp in cps), f"seed={seed} cps={cps}"


def test_conflict_strategy_late_race_and_dynamic_lock_contention(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    # Part A: Late race buried after 300+ setup lines, targeted via conflict_sites
    def late_race_workload() -> None:
        state = {"n": 0}

        def worker() -> None:
            acc = 0
            for i in range(180):
                acc += i
            assert acc >= 0
            val = state["n"]
            next_val = val + 1  # conflict site line
            state["n"] = next_val

        # Probe line number deterministically on single-thread warmup? We compute exact line via inspect above,
        # or better: compute relative line directly from worker source before running.
        t1 = threading.Thread(target=worker)
        t2 = threading.Thread(target=worker)
        t1.start()
        t2.start()
        t1.join()
        t2.join()
        assert state["n"] == 2, f"Lost update: {state['n']}"

    # Discover exact line of `val = state["n"]` inside late_race_workload source
    src_lines, start_lineno = inspect.getsourcelines(late_race_workload)
    race_offset = next(idx for idx, text in enumerate(src_lines) if "# conflict site line" in text)
    race_site = f"{Path(__file__).name}:{start_lineno + race_offset}"

    fail_seed_a: int | None = None
    fail_dir_a: Path | None = None
    fail_hash_a: str | None = None
    for seed in range(16):
        rdir = tmp_path / f"conflict-site-{seed}"
        sess = RewindSession(
            run_dir=rdir,
            mode="run",
            strategy="conflict",
            seed=seed,
            depth=2,
            pct_horizon=4,
            conflict_sites=[race_site],
            include_paths=[_PROJECT_ROOT],
            project_root=_PROJECT_ROOT,
        )
        res = sess.run(late_race_workload)
        assert sess.scheduler is not None
        assert sess.scheduler._conflict_step > 0
        if res.status == "fail":
            fail_seed_a = seed
            fail_dir_a = rdir
            fail_hash_a = res.event_hash
            break

    assert fail_seed_a is not None and fail_dir_a is not None and fail_hash_a is not None
    rep_a = RewindSession(
        run_dir=tmp_path / "conflict-site-replay",
        mode="replay",
        strategy="conflict",
        seed=fail_seed_a,
        depth=2,
        pct_horizon=4,
        conflict_sites=[race_site],
        parent_schedule_path=fail_dir_a / "schedule.bin",
        include_paths=[_PROJECT_ROOT],
        project_root=_PROJECT_ROOT,
    ).run(late_race_workload)
    assert rep_a.status == "fail"
    assert rep_a.event_hash == fail_hash_a

    # Part B: Dynamically contended Lock resource without explicit conflict_sites
    def contended_lock_workload() -> None:
        lock = threading.Lock()
        state = {"n": 0}

        def worker() -> None:
            with lock:
                pass
            acc = 0
            for i in range(180):
                acc += i
            assert acc >= 0
            with lock:
                val = state["n"]
            with lock:
                state["n"] = val + 1

        t1 = threading.Thread(target=worker)
        t2 = threading.Thread(target=worker)
        t1.start()
        t2.start()
        t1.join()
        t2.join()
        assert state["n"] == 2, f"Split-lock race: {state['n']}"

    fail_seed_b: int | None = None
    fail_dir_b: Path | None = None
    fail_hash_b: str | None = None
    for seed in range(16):
        rdir = tmp_path / f"conflict-dyn-{seed}"
        sess = RewindSession(
            run_dir=rdir,
            mode="run",
            strategy="conflict",
            seed=seed,
            depth=2,
            pct_horizon=4,
            preempt_on="line",
            conflict_sites=[],
            include_paths=[_PROJECT_ROOT],
            project_root=_PROJECT_ROOT,
        )
        res = sess.run(contended_lock_workload)
        assert sess.scheduler is not None
        assert "lock:1" in sess.scheduler._dynamic_conflict_resources
        if res.status == "fail":
            fail_seed_b = seed
            fail_dir_b = rdir
            fail_hash_b = res.event_hash
            break

    assert fail_seed_b is not None and fail_dir_b is not None and fail_hash_b is not None
    rep_b = RewindSession(
        run_dir=tmp_path / "conflict-dyn-replay",
        mode="replay",
        strategy="conflict",
        seed=fail_seed_b,
        depth=2,
        pct_horizon=4,
        preempt_on="line",
        parent_schedule_path=fail_dir_b / "schedule.bin",
        include_paths=[_PROJECT_ROOT],
        project_root=_PROJECT_ROOT,
    ).run(contended_lock_workload)
    assert rep_b.status == "fail"
    assert rep_b.event_hash == fail_hash_b


# ---------------------------------------------------------------------------
# 6. #12 --check-resource-leaks
# ---------------------------------------------------------------------------


def test_resource_leaks_threadpool_socket_fd_and_replay(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    # ThreadPoolExecutor: leaked vs context-managed
    def leak_pool() -> None:
        pool = concurrent.futures.ThreadPoolExecutor(max_workers=1)
        assert pool.submit(lambda: 42).result() == 42

    pool_leak_dir = tmp_path / "leak-pool"
    res_pool_leak = RewindSession(
        run_dir=pool_leak_dir,
        mode="run",
        seed=0,
        include_paths=[_PROJECT_ROOT],
        project_root=_PROJECT_ROOT,
        check_resource_leaks=True,
    ).run(leak_pool)
    assert res_pool_leak.status == "fail"
    assert res_pool_leak.failure is not None
    assert res_pool_leak.failure.kind == "resource_leak"
    assert any(
        ev["op"] == "diag.resource_leak" and ev["res"] == "threadpool"
        for ev in _read_events(pool_leak_dir)
    )

    def clean_pool() -> None:
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as pool:
            assert pool.submit(lambda: 42).result() == 42

    res_pool_clean = RewindSession(
        run_dir=tmp_path / "clean-pool",
        mode="run",
        seed=0,
        include_paths=[_PROJECT_ROOT],
        project_root=_PROJECT_ROOT,
        check_resource_leaks=True,
    ).run(clean_pool)
    assert res_pool_clean.status == "pass"

    # Socket: leaked vs closed
    leaked_sock_holder: list[socket.socket] = []

    def leak_socket() -> None:
        s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        leaked_sock_holder.append(s)

    sock_leak_dir = tmp_path / "leak-sock"
    res_sock_leak = RewindSession(
        run_dir=sock_leak_dir,
        mode="run",
        seed=0,
        include_paths=[_PROJECT_ROOT],
        project_root=_PROJECT_ROOT,
        check_resource_leaks=True,
    ).run(leak_socket)
    assert res_sock_leak.status == "fail"
    assert any(
        ev["op"] == "diag.resource_leak" and ev["res"] == "socket"
        for ev in _read_events(sock_leak_dir)
    )

    def clean_socket() -> None:
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM):
            pass

    res_sock_clean = RewindSession(
        run_dir=tmp_path / "clean-sock",
        mode="run",
        seed=0,
        include_paths=[_PROJECT_ROOT],
        project_root=_PROJECT_ROOT,
        check_resource_leaks=True,
    ).run(clean_socket)
    assert res_sock_clean.status == "pass"

    # File descriptor via os.open(): leaked vs closed
    fd_target = tmp_path / "fd_target.txt"
    leaked_fds: list[int] = []

    def leak_fd() -> None:
        fd = os.open(str(fd_target), os.O_CREAT | os.O_RDWR)
        leaked_fds.append(fd)

    fd_leak_dir = tmp_path / "leak-fd"
    try:
        res_fd_leak = RewindSession(
            run_dir=fd_leak_dir,
            mode="run",
            seed=0,
            include_paths=[_PROJECT_ROOT],
            project_root=_PROJECT_ROOT,
            check_resource_leaks=True,
        ).run(leak_fd)
    finally:
        for fd in leaked_fds:
            try:
                os.close(fd)
            except OSError:
                pass

    assert res_fd_leak.status == "fail"
    assert any(
        ev["op"] == "diag.resource_leak" and ev["res"] == "fd"
        for ev in _read_events(fd_leak_dir)
    )

    def clean_fd() -> None:
        fd = os.open(str(fd_target), os.O_CREAT | os.O_RDWR)
        os.close(fd)

    res_fd_clean = RewindSession(
        run_dir=tmp_path / "clean-fd",
        mode="run",
        seed=0,
        include_paths=[_PROJECT_ROOT],
        project_root=_PROJECT_ROOT,
        check_resource_leaks=True,
    ).run(clean_fd)
    assert res_fd_clean.status == "pass"

    # Replay parity for resource leak detection
    rep_sock = RewindSession(
        run_dir=tmp_path / "leak-sock-replay",
        mode="replay",
        seed=0,
        include_paths=[_PROJECT_ROOT],
        project_root=_PROJECT_ROOT,
        parent_schedule_path=sock_leak_dir / "schedule.bin",
        check_resource_leaks=True,
    ).run(leak_socket)
    assert rep_sock.status == "fail"
    assert rep_sock.event_hash == res_sock_leak.event_hash


# ---------------------------------------------------------------------------
# 7. #13 --cancel-chaos (asyncio)
# ---------------------------------------------------------------------------


def test_cancel_chaos_injects_cancellation_catches_cleanup_bug_and_replays(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    def workload() -> None:
        async def main() -> None:
            active = {"count": 0}

            async def worker() -> None:
                active["count"] += 1
                await asyncio.sleep(0)
                await asyncio.sleep(0)
                # Bug: cleanup omitted from try/finally, skipped when cancelled!
                active["count"] -= 1

            t = asyncio.create_task(worker())
            await asyncio.sleep(0)
            await asyncio.sleep(0)
            try:
                await t
            except asyncio.CancelledError:
                pass
            assert active["count"] == 0, f"Cleanup skipped on cancellation: active={active['count']}"

        asyncio.run(main())

    failing_seed: int | None = None
    failing_dir: Path | None = None
    failing_hash: str | None = None
    for seed in range(12):
        rdir = tmp_path / f"cancel-chaos-{seed}"
        res = RewindSession(
            run_dir=rdir,
            mode="run",
            seed=seed,
            include_paths=[_PROJECT_ROOT],
            project_root=_PROJECT_ROOT,
            cancel_chaos=True,
        ).run(workload)
        if res.status == "fail":
            evs = _read_events(rdir)
            if any(ev["kind"] == "STEP" and ev["op"] == "asyncio.cancel_chaos" for ev in evs):
                failing_seed = seed
                failing_dir = rdir
                failing_hash = res.event_hash
                break

    assert failing_seed is not None and failing_dir is not None and failing_hash is not None
    rep = RewindSession(
        run_dir=tmp_path / "cancel-chaos-replay",
        mode="replay",
        seed=failing_seed,
        include_paths=[_PROJECT_ROOT],
        project_root=_PROJECT_ROOT,
        parent_schedule_path=failing_dir / "schedule.bin",
        cancel_chaos=True,
    ).run(workload)
    assert rep.status == "fail"
    assert rep.event_hash == failing_hash


def test_cancel_chaos_orphan_task_detection_asyncio_run_and_manual_loop_close(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    def orphan_via_asyncio_run() -> None:
        async def bg() -> None:
            try:
                await asyncio.sleep(10.0)
            except asyncio.CancelledError:
                await asyncio.sleep(10.0)

        async def main() -> None:
            _ = asyncio.create_task(bg())
            await asyncio.sleep(0)

        asyncio.run(main())

    dir_run = tmp_path / "orphan-run"
    res_run = RewindSession(
        run_dir=dir_run,
        mode="run",
        seed=0,
        include_paths=[_PROJECT_ROOT],
        project_root=_PROJECT_ROOT,
        cancel_chaos=True,
    ).run(orphan_via_asyncio_run)
    assert res_run.status == "pass"
    assert any(
        ev["kind"] == "STEP" and ev["op"] == "diag.orphan_task"
        for ev in _read_events(dir_run)
    )

    def orphan_via_manual_loop() -> None:
        async def bg() -> None:
            try:
                await asyncio.sleep(10.0)
            except asyncio.CancelledError:
                await asyncio.sleep(10.0)

        async def main() -> None:
            _ = asyncio.create_task(bg())
            await asyncio.sleep(0)

        loop = asyncio.new_event_loop()
        try:
            loop.run_until_complete(main())
        finally:
            loop.close()

    dir_loop = tmp_path / "orphan-loop"
    res_loop = RewindSession(
        run_dir=dir_loop,
        mode="run",
        seed=0,
        include_paths=[_PROJECT_ROOT],
        project_root=_PROJECT_ROOT,
        cancel_chaos=True,
    ).run(orphan_via_manual_loop)
    assert res_loop.status == "pass"
    assert any(
        ev["kind"] == "STEP" and ev["op"] == "diag.orphan_task"
        for ev in _read_events(dir_loop)
    )

    def clean_tasks() -> None:
        async def bg() -> None:
            await asyncio.sleep(0)

        async def main() -> None:
            t1 = asyncio.create_task(bg())
            try:
                await t1
            except asyncio.CancelledError:
                pass

        asyncio.run(main())

    dir_clean = tmp_path / "orphan-clean"
    res_clean = RewindSession(
        run_dir=dir_clean,
        mode="run",
        seed=0,
        include_paths=[_PROJECT_ROOT],
        project_root=_PROJECT_ROOT,
        cancel_chaos=True,
    ).run(clean_tasks)
    assert res_clean.status == "pass"
    assert not any(ev["op"] == "diag.orphan_task" for ev in _read_events(dir_clean))


# ---------------------------------------------------------------------------
# 8. #14 --seed-entropy & Pytest CLI integration
# ---------------------------------------------------------------------------


def test_seed_entropy_determinism_replay_and_distinct_seeds(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    def sample_entropy(out: dict[str, Any]) -> None:
        out["uuid"] = str(uuid.uuid4())
        out["urandom"] = os.urandom(16)
        out["token_bytes"] = secrets.token_bytes(16)
        out["token_hex"] = secrets.token_hex(8)
        out["token_urlsafe"] = secrets.token_urlsafe(8)
        out["randbelow"] = secrets.randbelow(1000)

    out_a: dict[str, Any] = {}
    dir_a = tmp_path / "entropy-s7"
    res_a = RewindSession(
        run_dir=dir_a,
        mode="run",
        seed=7,
        include_paths=[_PROJECT_ROOT],
        project_root=_PROJECT_ROOT,
        seed_entropy=True,
    ).run(lambda: sample_entropy(out_a))
    assert res_a.status == "pass"

    out_rep: dict[str, Any] = {}
    res_rep = RewindSession(
        run_dir=tmp_path / "entropy-s7-replay",
        mode="replay",
        seed=7,
        include_paths=[_PROJECT_ROOT],
        project_root=_PROJECT_ROOT,
        parent_schedule_path=dir_a / "schedule.bin",
        seed_entropy=True,
    ).run(lambda: sample_entropy(out_rep))
    assert res_rep.status == "pass"
    assert res_rep.event_hash == res_a.event_hash
    assert out_a == out_rep

    out_b: dict[str, Any] = {}
    res_b = RewindSession(
        run_dir=tmp_path / "entropy-s8",
        mode="run",
        seed=8,
        include_paths=[_PROJECT_ROOT],
        project_root=_PROJECT_ROOT,
        seed_entropy=True,
    ).run(lambda: sample_entropy(out_b))
    assert res_b.status == "pass"
    for key in ("uuid", "urandom", "token_bytes", "token_hex", "token_urlsafe", "randbelow"):
        assert out_a[key] != out_b[key], f"Expected distinct {key} for different seeds"


def test_uninstall_patches_restores_entropy_resource_and_asyncio_hooks() -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    install_patches()
    try:
        assert os.urandom is not orig_os_urandom
        assert uuid.uuid4 is not orig_uuid4
        assert secrets.token_bytes is not orig_secrets_token_bytes
        assert concurrent.futures.ThreadPoolExecutor is not orig_ThreadPoolExecutor
        assert socket.socket.__init__ is not orig_socket_init
        assert asyncio.BaseEventLoop.run_until_complete is not orig_BaseEventLoop_run_until_complete
        assert asyncio.BaseEventLoop.close is not orig_BaseEventLoop_close
        uninstall_patches()

        assert os.urandom is orig_os_urandom
        assert uuid.uuid4 is orig_uuid4
        assert secrets.token_bytes is orig_secrets_token_bytes
        assert secrets.token_hex is orig_secrets_token_hex
        assert secrets.token_urlsafe is orig_secrets_token_urlsafe
        assert secrets.randbelow is orig_secrets_randbelow
        assert secrets.choice is orig_secrets_choice
        assert concurrent.futures.ThreadPoolExecutor is orig_ThreadPoolExecutor
        assert concurrent.futures.thread.ThreadPoolExecutor is orig_cf_ThreadPoolExecutor
        assert socket.socket.__init__ is orig_socket_init
        assert asyncio.BaseEventLoop.run_until_complete is orig_BaseEventLoop_run_until_complete
        assert asyncio.BaseEventLoop.close is orig_BaseEventLoop_close
        if orig_asyncio_cancel_all_tasks is not None:
            assert asyncio.runners._cancel_all_tasks is orig_asyncio_cancel_all_tasks  # type: ignore[attr-defined]
    finally:
        install_patches()


def test_pytest_cli_flags_integration(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    # 1) Lock cycles, races, entropy, pct-horizon, conflict-site, strategy=conflict
    cli_test = tmp_path / "test_cli_atomics.py"
    entropy_log = tmp_path / "entropy.txt"
    cli_test.write_text(
        "\n".join(
            [
                "import os",
                "import secrets",
                "import threading",
                "import uuid",
                "from pathlib import Path",
                "",
                "def test_cycle_race_and_entropy():",
                "    l1 = threading.Lock()",
                "    l2 = threading.Lock()",
                "    box = {'v': 0}",
                "    def w1():",
                "        with l1:",
                "            with l2:",
                "                box['v'] += 1",
                "    def w2():",
                "        with l2:",
                "            with l1:",
                "                box['v'] += 1",
                "    t1 = threading.Thread(target=w1)",
                "    t1.start()",
                "    t1.join()",
                "    t2 = threading.Thread(target=w2)",
                "    t2.start()",
                "    t2.join()",
                "    def r1(): box['v'] = 10",
                "    def r2(): box['v'] = 20",
                "    a = threading.Thread(target=r1)",
                "    b = threading.Thread(target=r2)",
                "    a.start()",
                "    b.start()",
                "    a.join()",
                "    b.join()",
                f"    Path({str(entropy_log)!r}).write_text(f'{{uuid.uuid4()}}|{{secrets.token_hex(6)}}|{{os.urandom(4).hex()}}')",
            ]
        )
        + "\n",
        encoding="utf-8",
    )

    store_1 = tmp_path / "store-1"
    cp1 = subprocess.run(
        [
            sys.executable,
            "-m",
            "pytest",
            "-q",
            "-p",
            "no:cacheprovider",
            "--rewind",
            "--rewind-seed=11",
            "--rewind-seeds=1",
            "--rewind-strategy=conflict",
            "--rewind-pct-horizon=5",
            f"--rewind-conflict-site={cli_test.name}:12",
            "--rewind-detect-lock-cycles",
            "--rewind-detect-races",
            "--rewind-seed-entropy",
            f"--rewind-store={store_1}",
            str(cli_test),
        ],
        capture_output=True,
        text=True,
    )
    assert cp1.returncode == 0, cp1.stdout + cp1.stderr
    ent_1 = entropy_log.read_text(encoding="utf-8")

    store_2 = tmp_path / "store-2"
    cp2 = subprocess.run(
        [
            sys.executable,
            "-m",
            "pytest",
            "-q",
            "-p",
            "no:cacheprovider",
            "--rewind",
            "--rewind-seed=11",
            "--rewind-seeds=1",
            "--rewind-strategy=conflict",
            "--rewind-pct-horizon=5",
            f"--rewind-conflict-site={cli_test.name}:12",
            "--rewind-detect-lock-cycles",
            "--rewind-detect-races",
            "--rewind-seed-entropy",
            f"--rewind-store={store_2}",
            str(cli_test),
        ],
        capture_output=True,
        text=True,
    )
    assert cp2.returncode == 0, cp2.stdout + cp2.stderr
    assert entropy_log.read_text(encoding="utf-8") == ent_1

    evs_cli = _read_events(next(store_1.glob("*test_cycle_race_and_entropy*-seed-11")))
    assert any(ev["op"] == "diag.lock_cycle" for ev in evs_cli)
    assert any(ev["op"] == "diag.data_race" for ev in evs_cli)

    # 2) --rewind-check-resource-leaks
    leak_test = tmp_path / "test_cli_leaks.py"
    leak_test.write_text(
        "\n".join(
            [
                "import socket",
                "_LEAKED = []",
                "def test_leaked_socket():",
                "    _LEAKED.append(socket.socket(socket.AF_INET, socket.SOCK_STREAM))",
            ]
        )
        + "\n",
        encoding="utf-8",
    )
    cp_leak = subprocess.run(
        [
            sys.executable,
            "-m",
            "pytest",
            "-q",
            "-p",
            "no:cacheprovider",
            "--rewind-check-resource-leaks",
            "--rewind-seed=0",
            "--rewind-seeds=1",
            str(leak_test),
        ],
        capture_output=True,
        text=True,
    )
    assert cp_leak.returncode != 0
    assert "Resource leak detected" in (cp_leak.stdout + cp_leak.stderr)

    # 3) --rewind-cancel-chaos
    cancel_test = tmp_path / "test_cli_cancel.py"
    cancel_test.write_text(
        "\n".join(
            [
                "import asyncio",
                "def test_orphan():",
                "    async def bg():",
                "        try:",
                "            await asyncio.sleep(10.0)",
                "        except asyncio.CancelledError:",
                "            await asyncio.sleep(10.0)",
                "    async def main():",
                "        _ = asyncio.create_task(bg())",
                "        await asyncio.sleep(0)",
                "    asyncio.run(main())",
            ]
        )
        + "\n",
        encoding="utf-8",
    )
    store_cancel = tmp_path / "store-cancel"
    cp_cancel = subprocess.run(
        [
            sys.executable,
            "-m",
            "pytest",
            "-q",
            "-p",
            "no:cacheprovider",
            "--rewind-cancel-chaos",
            "--rewind-seed=0",
            "--rewind-seeds=1",
            f"--rewind-store={store_cancel}",
            str(cancel_test),
        ],
        capture_output=True,
        text=True,
    )
    assert cp_cancel.returncode == 0, cp_cancel.stdout + cp_cancel.stderr
    evs_cancel = _read_events(next(store_cancel.glob("*test_orphan*-seed-0")))
    assert any(ev["op"] == "diag.orphan_task" for ev in evs_cancel)
