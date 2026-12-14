"""Tests for branch_points.json, forced counterfactual intervention, and causal proofs."""

from __future__ import annotations

import json
import sys
import threading
from pathlib import Path
from typing import Any, Callable

import pytest
from tests import test_counter

from rewindpy.patch import is_patched, uninstall_patches
from rewindpy.protocol import WorkerResult, read_schedule_bin, read_worker_config
from rewindpy.runtime import RewindSession
from rewindpy.scheduler import get_active_scheduler
from rewindpy.worker import execute_worker_config

_PROJECT_ROOT = Path(__file__).resolve().parent.parent
_TESTS_DIR = Path(__file__).resolve().parent


def _write_json(path: Path, payload: dict[str, Any]) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
    return path


def _base_config_dict(
    run_dir: Path,
    target: str,
    *,
    project_root: Path | None = None,
    seed: int = 0,
) -> dict[str, Any]:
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
    project_root: Path = _PROJECT_ROOT,
    include_paths: list[Path] | None = None,
    mode: str = "run",
    strategy: str = "pct",
    seed: int = 0,
    depth: int = 3,
    max_steps: int = 100_000,
    preempt_on: str = "shared-op",
    pct_horizon: int | None = None,
    fork_from_step: int | None = None,
    parent_schedule_path: Path | None = None,
    forced_step: int | None = None,
    forced_tid: int | None = None,
    record_branch_points: bool = False,
) -> WorkerResult:
    was_patched = is_patched()
    try:
        return RewindSession(
            run_dir=run_dir,
            mode=mode,
            strategy=strategy,
            seed=seed,
            depth=depth,
            max_steps=max_steps,
            preempt_on=preempt_on,
            pct_horizon=pct_horizon,
            include_paths=include_paths if include_paths is not None else [project_root, _TESTS_DIR],
            project_root=project_root,
            fork_from_step=fork_from_step,
            parent_schedule_path=parent_schedule_path,
            forced_step=forced_step,
            forced_tid=forced_tid,
            record_branch_points=record_branch_points,
        ).run(fn)
    finally:
        if not was_patched and is_patched():
            uninstall_patches()


def _execute_worker_config_clean(config_path: Path, *, write_result: bool = True) -> WorkerResult:
    was_patched = is_patched()
    try:
        cfg = read_worker_config(config_path)
        return execute_worker_config(cfg, write_result=write_result)
    finally:
        if not was_patched and is_patched():
            uninstall_patches()


def _raw_event_prefix(events_path: Path, step_limit: int) -> list[bytes]:
    lines: list[bytes] = []
    for raw_line in events_path.read_bytes().splitlines():
        if not raw_line:
            continue
        obj = json.loads(raw_line)
        if int(obj["step"]) < step_limit:
            lines.append(raw_line)
    return lines


def _assert_byte_identical_prefix(
    base_dir: Path,
    other_dir: Path,
    k: int,
    *,
    expected_base_tid: int,
    expected_other_tid: int,
) -> None:
    assert _raw_event_prefix(other_dir / "events.jsonl", k) == _raw_event_prefix(
        base_dir / "events.jsonl", k
    )
    _, base_decisions = read_schedule_bin(base_dir / "schedule.bin")
    _, other_decisions = read_schedule_bin(other_dir / "schedule.bin")
    assert len(base_decisions) >= k
    assert len(other_decisions) >= k
    assert other_decisions[: k - 1] == base_decisions[: k - 1]
    assert base_decisions[k - 1].thread_id == expected_base_tid
    assert other_decisions[k - 1].thread_id == expected_other_tid


def _assert_valid_branch_points_payload(bp: dict[str, Any], *, expected_status: str) -> None:
    assert bp["schemaVersion"] == "rewind-branch-points/v1"
    assert bp["status"] == expected_status
    assert bp["maxBranchPoints"] == 5000
    assert isinstance(bp["totalBranchPoints"], int)
    assert isinstance(bp["truncated"], bool)
    entries = bp["branchPoints"]
    assert isinstance(entries, list)
    assert len(entries) > 0
    prev_step = 0
    for entry in entries:
        assert set(entry.keys()) == {"step", "chosenTid", "alternatives", "loc", "op"}
        assert isinstance(entry["step"], int) and entry["step"] > prev_step
        prev_step = entry["step"]
        assert isinstance(entry["chosenTid"], int) and entry["chosenTid"] >= 0
        alts = entry["alternatives"]
        assert isinstance(alts, list) and len(alts) >= 1
        assert all(isinstance(t, int) and t >= 0 and t != entry["chosenTid"] for t in alts)
        assert isinstance(entry["loc"], str)
        assert isinstance(entry["op"], str) and len(entry["op"]) > 0


def _find_failing_run(
    tmp_path: Path,
    *,
    name: str,
    fn: Callable[[], Any],
    strategy: str = "pct",
    depth: int = 3,
    preempt_on: str = "shared-op",
    pct_horizon: int | None = None,
    max_seeds: int = 30,
) -> tuple[Path, WorkerResult, int]:
    for seed in range(max_seeds):
        run_dir = tmp_path / f"{name}_seed_{seed}"
        res = _run_session(
            run_dir,
            fn,
            mode="run",
            strategy=strategy,
            seed=seed,
            depth=depth,
            preempt_on=preempt_on,
            pct_horizon=pct_horizon,
        )
        if res.status != "pass":
            return run_dir, res, seed
    pytest.fail(f"{name} did not fail within {max_seeds} seeds (strategy={strategy})")


def _assert_counterfactual_causal_proof(
    tmp_path: Path,
    *,
    fail_dir: Path,
    fail_res: WorkerResult,
    fn: Callable[[], Any],
    strategy: str,
    seed: int,
    depth: int,
    preempt_on: str,
    pct_horizon: int | None,
) -> tuple[int, int, int, Path, WorkerResult]:
    """Verify counterfactual single-step intervention flips fail -> pass with exact prefix and replay parity."""
    bp_path = fail_dir / "branch_points.json"
    assert bp_path.is_file()
    fail_bp = json.loads(bp_path.read_text(encoding="utf-8"))
    _assert_valid_branch_points_payload(fail_bp, expected_status=fail_res.status)

    parent_sched = fail_dir / "schedule.bin"
    cf_match: tuple[int, int, int, Path, WorkerResult] | None = None

    for entry in reversed(fail_bp["branchPoints"]):
        k = int(entry["step"])
        orig_tid = int(entry["chosenTid"])
        for alt in entry["alternatives"]:
            alt_tid = int(alt)
            cf_dir = tmp_path / f"cf_{k}_{alt_tid}"
            cf_res = _run_session(
                cf_dir,
                fn,
                mode="replay",
                strategy=strategy,
                seed=seed,
                depth=depth,
                preempt_on=preempt_on,
                pct_horizon=pct_horizon,
                parent_schedule_path=parent_sched,
                forced_step=k,
                forced_tid=alt_tid,
            )
            if cf_res.status == "pass":
                cf_match = (k, orig_tid, alt_tid, cf_dir, cf_res)
                break
        if cf_match is not None:
            break

    assert cf_match is not None, "No branch point flipped failing run to pass"
    k, orig_tid, alt, cf_dir, cf_res = cf_match

    # Exact byte-identical prefix [0..k-1] in events.jsonl and schedule.bin[:k-1]
    _assert_byte_identical_prefix(
        fail_dir,
        cf_dir,
        k,
        expected_base_tid=orig_tid,
        expected_other_tid=alt,
    )

    cf_bp = json.loads((cf_dir / "branch_points.json").read_text(encoding="utf-8"))
    assert cf_bp["schemaVersion"] == "rewind-branch-points/v1"
    assert cf_bp["status"] == "pass"
    assert cf_bp["forcedStep"] == k
    assert cf_bp["forcedTid"] == alt
    assert cf_bp["forcedApplied"] is True

    # Replay verification (a): re-running exact counterfactual forced_step=k, forced_tid=alt
    cf_repeat_dir = tmp_path / f"cf_repeat_{k}_{alt}"
    cf_repeat_res = _run_session(
        cf_repeat_dir,
        fn,
        mode="replay",
        strategy=strategy,
        seed=seed,
        depth=depth,
        preempt_on=preempt_on,
        pct_horizon=pct_horizon,
        parent_schedule_path=parent_sched,
        forced_step=k,
        forced_tid=alt,
    )
    assert cf_repeat_res.status == "pass"
    assert cf_repeat_res.event_hash == cf_res.event_hash
    assert (cf_repeat_dir / "schedule.bin").read_bytes() == (cf_dir / "schedule.bin").read_bytes()

    # Replay verification (b): replaying cf_dir/schedule.bin without forced intervention
    cf_sched_replay_dir = tmp_path / f"cf_sched_replay_{k}_{alt}"
    cf_sched_replay_res = _run_session(
        cf_sched_replay_dir,
        fn,
        mode="replay",
        strategy=strategy,
        seed=seed,
        depth=depth,
        preempt_on=preempt_on,
        pct_horizon=pct_horizon,
        parent_schedule_path=cf_dir / "schedule.bin",
    )
    assert cf_sched_replay_res.status == "pass"
    assert cf_sched_replay_res.event_hash == cf_res.event_hash
    assert (cf_sched_replay_dir / "schedule.bin").read_bytes() == (cf_dir / "schedule.bin").read_bytes()

    # Forcing original thread at step k reproduces exact failing status and event_hash
    orig_force_dir = tmp_path / f"orig_force_{k}_{orig_tid}"
    orig_force_res = _run_session(
        orig_force_dir,
        fn,
        mode="replay",
        strategy=strategy,
        seed=seed,
        depth=depth,
        preempt_on=preempt_on,
        pct_horizon=pct_horizon,
        parent_schedule_path=parent_sched,
        forced_step=k,
        forced_tid=orig_tid,
    )
    assert orig_force_res.status == fail_res.status
    assert orig_force_res.event_hash == fail_res.event_hash
    orig_bp = json.loads((orig_force_dir / "branch_points.json").read_text(encoding="utf-8"))
    assert orig_bp["schemaVersion"] == "rewind-branch-points/v1"
    assert orig_bp["status"] == fail_res.status
    assert orig_bp["forcedStep"] == k
    assert orig_bp["forcedTid"] == orig_tid
    assert orig_bp["forcedApplied"] is True

    return k, orig_tid, alt, cf_dir, cf_res


# ----------------------------------------------------------------------
# 1. Protocol & RewindSession Validation
# ----------------------------------------------------------------------


def test_protocol_forced_intervention_and_record_branch_points_parsing(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    minimal_cfg = read_worker_config(
        _write_json(
            tmp_path / "minimal.json",
            _base_config_dict(tmp_path / "run_min", "tests/test_counter.py::test_counter_fixed"),
        )
    )
    assert minimal_cfg.forced_step is None
    assert minimal_cfg.forced_tid is None
    assert minimal_cfg.record_branch_points is False

    camel_cfg = read_worker_config(
        _write_json(
            tmp_path / "camel.json",
            {
                **_base_config_dict(tmp_path / "run_camel", "tests/test_counter.py::test_counter_fixed"),
                "forcedStep": 12,
                "forcedTid": 2,
                "recordBranchPoints": True,
            },
        )
    )
    assert camel_cfg.forced_step == 12
    assert camel_cfg.forced_tid == 2
    assert camel_cfg.record_branch_points is True

    zero_cfg = read_worker_config(
        _write_json(
            tmp_path / "zero.json",
            {
                **_base_config_dict(tmp_path / "run_zero", "tests/test_counter.py::test_counter_fixed"),
                "forcedStep": 0,
                "forcedTid": 0,
                "recordBranchPoints": False,
            },
        )
    )
    assert zero_cfg.forced_step == 0
    assert zero_cfg.forced_tid == 0
    assert zero_cfg.record_branch_points is False

    for bad_key in ("forcedStep", "forcedTid"):
        bad_path = _write_json(
            tmp_path / f"bad_{bad_key}.json",
            {
                **_base_config_dict(tmp_path / f"run_{bad_key}", "tests/test_counter.py::test_counter_fixed"),
                bad_key: -1,
            },
        )
        with pytest.raises(ValueError, match=bad_key):
            read_worker_config(bad_path)

    with pytest.raises(ValueError, match="forced_step"):
        RewindSession(run_dir=tmp_path / "sess_bad_step", forced_step=-1)
    with pytest.raises(ValueError, match="forced_tid"):
        RewindSession(run_dir=tmp_path / "sess_bad_tid", forced_tid=-2)


# ----------------------------------------------------------------------
# 2. Schema & Zero Event-Hash Perturbation
# ----------------------------------------------------------------------


def test_branch_points_schema_and_zero_event_hash_perturbation(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    pass_no_bp_dir = tmp_path / "pass_no_bp"
    res_pass_no_bp = _run_session(
        pass_no_bp_dir,
        test_counter.test_counter_fixed,
        seed=0,
        record_branch_points=False,
    )
    assert res_pass_no_bp.status == "pass", res_pass_no_bp.failure
    assert not (pass_no_bp_dir / "branch_points.json").exists()

    pass_bp_dir = tmp_path / "pass_bp"
    res_pass_bp = _run_session(
        pass_bp_dir,
        test_counter.test_counter_fixed,
        seed=0,
        record_branch_points=True,
    )
    assert res_pass_bp.status == "pass", res_pass_bp.failure
    assert res_pass_bp.event_hash == res_pass_no_bp.event_hash
    assert res_pass_bp.event_count == res_pass_no_bp.event_count
    assert (pass_bp_dir / "schedule.bin").read_bytes() == (pass_no_bp_dir / "schedule.bin").read_bytes()
    assert (pass_bp_dir / "branch_points.json").is_file()
    pass_bp = json.loads((pass_bp_dir / "branch_points.json").read_text(encoding="utf-8"))
    _assert_valid_branch_points_payload(pass_bp, expected_status="pass")
    assert pass_bp["forcedStep"] is None
    assert pass_bp["forcedTid"] is None
    assert pass_bp["forcedApplied"] is False

    fail_auto_dir, res_fail_auto, fail_seed = _find_failing_run(
        tmp_path,
        name="counter_auto_bp",
        fn=test_counter.test_counter_buggy,
        strategy="pct",
    )
    assert res_fail_auto.status == "fail"
    assert (fail_auto_dir / "branch_points.json").is_file()
    fail_auto_bp = json.loads((fail_auto_dir / "branch_points.json").read_text(encoding="utf-8"))
    _assert_valid_branch_points_payload(fail_auto_bp, expected_status="fail")

    fail_explicit_dir = tmp_path / "fail_explicit_bp"
    res_fail_explicit = _run_session(
        fail_explicit_dir,
        test_counter.test_counter_buggy,
        seed=fail_seed,
        strategy="pct",
        record_branch_points=True,
    )
    assert res_fail_explicit.status == "fail"
    assert res_fail_explicit.event_hash == res_fail_auto.event_hash
    assert res_fail_explicit.event_count == res_fail_auto.event_count
    assert (fail_explicit_dir / "schedule.bin").read_bytes() == (fail_auto_dir / "schedule.bin").read_bytes()
    fail_explicit_bp = json.loads((fail_explicit_dir / "branch_points.json").read_text(encoding="utf-8"))
    assert fail_explicit_bp == fail_auto_bp


# ----------------------------------------------------------------------
# 3 & 4. Counterfactual Causal Proofs Across All 4 Bug Classes
# ----------------------------------------------------------------------


class _AttrCounter:
    def __init__(self) -> None:
        self.n = 0


def _one_line_attr_increment_buggy() -> None:
    c = _AttrCounter()

    def worker() -> None:
        for _ in range(5):
            c.n += 1

    t1 = threading.Thread(target=worker)
    t2 = threading.Thread(target=worker)
    t1.start()
    t2.start()
    t1.join()
    t2.join()
    assert c.n == 10, f"lost attr update: {c.n}"


def _lost_wakeup_buggy() -> None:
    cond = threading.Condition()

    def waiter() -> None:
        with cond:
            cond.wait()

    def notifier() -> None:
        with cond:
            cond.notify()

    t1 = threading.Thread(target=waiter)
    t2 = threading.Thread(target=notifier)
    t1.start()
    t2.start()
    t1.join()
    t2.join()


def _deadlock_abba_buggy() -> None:
    l1 = threading.Lock()
    l2 = threading.Lock()

    def w1() -> None:
        with l1:
            with l2:
                pass

    def w2() -> None:
        with l2:
            with l1:
                pass

    t1 = threading.Thread(target=w1)
    t2 = threading.Thread(target=w2)
    t1.start()
    t2.start()
    t1.join()
    t2.join()


def test_counter_buggy_causal_proof(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    fail_dir, fail_res, fail_seed = _find_failing_run(
        tmp_path,
        name="counter_buggy",
        fn=test_counter.test_counter_buggy,
        strategy="pct",
        depth=3,
        preempt_on="shared-op",
    )
    assert fail_res.status == "fail"
    _assert_counterfactual_causal_proof(
        tmp_path / "proof",
        fail_dir=fail_dir,
        fail_res=fail_res,
        fn=test_counter.test_counter_buggy,
        strategy="pct",
        seed=fail_seed,
        depth=3,
        preempt_on="shared-op",
        pct_horizon=None,
    )


def test_one_line_attr_increment_causal_proof(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    strategy = "pct"
    depth = 3
    preempt_on = "shared-op"
    pct_horizon = None

    fail_dir, fail_res, fail_seed = _find_failing_run(
        tmp_path,
        name="attr_inc",
        fn=_one_line_attr_increment_buggy,
        strategy=strategy,
        depth=depth,
        preempt_on=preempt_on,
        pct_horizon=pct_horizon,
    )
    assert fail_res.status == "fail"

    _assert_counterfactual_causal_proof(
        tmp_path / "replay_proof",
        fail_dir=fail_dir,
        fail_res=fail_res,
        fn=_one_line_attr_increment_buggy,
        strategy=strategy,
        seed=fail_seed,
        depth=depth,
        preempt_on=preempt_on,
        pct_horizon=pct_horizon,
    )

    # Also verify forcing in mode="run", mode="fork" (fork_from_step=k),
    # and forcing orig_tid in mode="run" reproducing exact FAIL event_hash.
    fail_bp = json.loads((fail_dir / "branch_points.json").read_text(encoding="utf-8"))
    parent_sched = fail_dir / "schedule.bin"
    multi_mode_match: tuple[int, int, int, Path, WorkerResult, Path, WorkerResult] | None = None

    for entry in reversed(fail_bp["branchPoints"]):
        k = int(entry["step"])
        orig_tid = int(entry["chosenTid"])
        for alt in entry["alternatives"]:
            alt_tid = int(alt)
            run_cf_dir = tmp_path / f"run_cf_{k}_{alt_tid}"
            run_cf_res = _run_session(
                run_cf_dir,
                _one_line_attr_increment_buggy,
                mode="run",
                strategy=strategy,
                seed=fail_seed,
                depth=depth,
                preempt_on=preempt_on,
                pct_horizon=pct_horizon,
                forced_step=k,
                forced_tid=alt_tid,
            )
            if run_cf_res.status != "pass":
                continue

            fork_cf_dir = tmp_path / f"fork_cf_{k}_{alt_tid}"
            fork_cf_res = _run_session(
                fork_cf_dir,
                _one_line_attr_increment_buggy,
                mode="fork",
                strategy=strategy,
                seed=fail_seed,
                depth=depth,
                preempt_on=preempt_on,
                pct_horizon=pct_horizon,
                fork_from_step=k,
                parent_schedule_path=parent_sched,
                forced_step=k,
                forced_tid=alt_tid,
            )
            if fork_cf_res.status == "pass":
                multi_mode_match = (k, orig_tid, alt_tid, run_cf_dir, run_cf_res, fork_cf_dir, fork_cf_res)
                break
        if multi_mode_match is not None:
            break

    assert multi_mode_match is not None, "No branch point flipped attr increment in both mode=run and mode=fork"
    k, orig_tid, alt, run_cf_dir, run_cf_res, fork_cf_dir, fork_cf_res = multi_mode_match

    for label_dir, label_res in ((run_cf_dir, run_cf_res), (fork_cf_dir, fork_cf_res)):
        assert label_res.status == "pass"
        _assert_byte_identical_prefix(
            fail_dir,
            label_dir,
            k,
            expected_base_tid=orig_tid,
            expected_other_tid=alt,
        )
        bp = json.loads((label_dir / "branch_points.json").read_text(encoding="utf-8"))
        assert bp["schemaVersion"] == "rewind-branch-points/v1"
        assert bp["status"] == "pass"
        assert bp["forcedStep"] == k
        assert bp["forcedTid"] == alt
        assert bp["forcedApplied"] is True

    orig_run_dir = tmp_path / f"run_orig_{k}_{orig_tid}"
    orig_run_res = _run_session(
        orig_run_dir,
        _one_line_attr_increment_buggy,
        mode="run",
        strategy=strategy,
        seed=fail_seed,
        depth=depth,
        preempt_on=preempt_on,
        pct_horizon=pct_horizon,
        forced_step=k,
        forced_tid=orig_tid,
    )
    assert orig_run_res.status == fail_res.status == "fail"
    assert orig_run_res.event_hash == fail_res.event_hash


@pytest.mark.filterwarnings("ignore::pytest.PytestUnraisableExceptionWarning")
def test_lost_wakeup_causal_proof(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    fail_dir, fail_res, fail_seed = _find_failing_run(
        tmp_path,
        name="lost_wakeup",
        fn=_lost_wakeup_buggy,
        strategy="random",
        depth=3,
        preempt_on="shared-op",
    )
    assert fail_res.status == "deadlock"
    _assert_counterfactual_causal_proof(
        tmp_path / "proof",
        fail_dir=fail_dir,
        fail_res=fail_res,
        fn=_lost_wakeup_buggy,
        strategy="random",
        seed=fail_seed,
        depth=3,
        preempt_on="shared-op",
        pct_horizon=None,
    )


@pytest.mark.filterwarnings("ignore::pytest.PytestUnraisableExceptionWarning")
def test_deadlock_abba_causal_proof(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    fail_dir, fail_res, fail_seed = _find_failing_run(
        tmp_path,
        name="deadlock_abba",
        fn=_deadlock_abba_buggy,
        strategy="random",
        depth=3,
        preempt_on="shared-op",
    )
    assert fail_res.status == "deadlock"
    _assert_counterfactual_causal_proof(
        tmp_path / "proof",
        fail_dir=fail_dir,
        fail_res=fail_res,
        fn=_deadlock_abba_buggy,
        strategy="random",
        seed=fail_seed,
        depth=3,
        preempt_on="shared-op",
        pct_horizon=None,
    )


# ----------------------------------------------------------------------
# 5. Worker Config End-to-End & Edge Cases
# ----------------------------------------------------------------------


def _many_branch_points_workload() -> None:
    lock = threading.Lock()
    state = {"n": 0}

    def worker() -> None:
        for _ in range(2700):
            with lock:
                state["n"] += 1

    t1 = threading.Thread(target=worker)
    t2 = threading.Thread(target=worker)
    t1.start()
    t2.start()
    t1.join()
    t2.join()
    assert state["n"] == 5400


def test_worker_config_end_to_end_and_edge_cases(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    monkeypatch.setattr(sys, "path", list(sys.path))

    # 1. End-to-end camelCase .worker_config.json -> execute_worker_config
    e2e_dir = tmp_path / "e2e_worker"
    cfg_path = _write_json(
        e2e_dir / ".worker_config.json",
        {
            **_base_config_dict(
                e2e_dir,
                "tests/test_counter.py::test_counter_fixed",
                project_root=_PROJECT_ROOT,
                seed=0,
            ),
            "forcedStep": 1,
            "forcedTid": 0,
            "recordBranchPoints": True,
        },
    )
    res_e2e = _execute_worker_config_clean(cfg_path, write_result=True)
    assert res_e2e.status == "pass", res_e2e.failure
    assert (e2e_dir / ".worker_result.json").is_file()
    worker_result = json.loads((e2e_dir / ".worker_result.json").read_text(encoding="utf-8"))
    assert worker_result["status"] == "pass"
    assert worker_result["exitCode"] == 0
    assert worker_result["eventHash"] == res_e2e.event_hash

    assert (e2e_dir / "branch_points.json").is_file()
    e2e_bp = json.loads((e2e_dir / "branch_points.json").read_text(encoding="utf-8"))
    _assert_valid_branch_points_payload(e2e_bp, expected_status="pass")
    assert e2e_bp["truncated"] is False
    assert e2e_bp["forcedStep"] == 1
    assert e2e_bp["forcedTid"] == 0
    assert e2e_bp["forcedApplied"] is True

    # 2. Non-runnable forced_tid=999 at forced_step=1 -> does not crash, reports divergence & forcedApplied is False (I-PY-04)
    bad_tid_dir = tmp_path / "non_runnable_tid"
    res_bad_tid = _run_session(
        bad_tid_dir,
        test_counter.test_counter_fixed,
        seed=0,
        forced_step=1,
        forced_tid=999,
        record_branch_points=True,
    )
    assert res_bad_tid.status == "divergence", res_bad_tid.failure
    bad_tid_bp = json.loads((bad_tid_dir / "branch_points.json").read_text(encoding="utf-8"))
    assert bad_tid_bp["schemaVersion"] == "rewind-branch-points/v1"
    assert bad_tid_bp["forcedStep"] == 1
    assert bad_tid_bp["forcedTid"] == 999
    assert bad_tid_bp["forcedApplied"] is False

    # 3. forced_step=999999 beyond end -> does not crash, reports divergence & forcedApplied is False (I-PY-04)
    beyond_dir = tmp_path / "beyond_end"
    res_beyond = _run_session(
        beyond_dir,
        test_counter.test_counter_fixed,
        seed=0,
        forced_step=999999,
        forced_tid=0,
        record_branch_points=True,
    )
    assert res_beyond.status == "divergence", res_beyond.failure
    beyond_bp = json.loads((beyond_dir / "branch_points.json").read_text(encoding="utf-8"))
    assert beyond_bp["schemaVersion"] == "rewind-branch-points/v1"
    assert beyond_bp["forcedStep"] == 999999
    assert beyond_bp["forcedTid"] == 0
    assert beyond_bp["forcedApplied"] is False

    # 4. Bounded ledger cap (<= 5000 entries, retaining strictly increasing latest steps)
    cap_dir = tmp_path / "bounded_cap"
    res_cap = _run_session(
        cap_dir,
        _many_branch_points_workload,
        seed=0,
        max_steps=100_000,
        record_branch_points=True,
    )
    assert res_cap.status == "pass", res_cap.failure
    cap_bp = json.loads((cap_dir / "branch_points.json").read_text(encoding="utf-8"))
    _assert_valid_branch_points_payload(cap_bp, expected_status="pass")
    assert cap_bp["maxBranchPoints"] == 5000
    assert cap_bp["totalBranchPoints"] > 5000
    assert cap_bp["truncated"] is True
    assert len(cap_bp["branchPoints"]) == 5000
    steps = [entry["step"] for entry in cap_bp["branchPoints"]]
    assert all(a < b for a, b in zip(steps, steps[1:]))
    assert steps[0] > cap_bp["totalBranchPoints"] - 5000
