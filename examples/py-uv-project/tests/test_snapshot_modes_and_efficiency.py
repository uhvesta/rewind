"""Tests for Track B: turbo prefix replay/fork, CRIU/VM control-pipe handshake, passFast, fork_server sweep, and ProcessWatchdog stdin safety."""

from __future__ import annotations

import io
import json
import os
import socket
import subprocess
import sys
import threading
import time
from pathlib import Path
from typing import Any

import pytest

from rewindpy import _orig, fork_server, patch as rewind_patch
from rewindpy.patch import is_patched, uninstall_patches
from rewindpy.protocol import EventWriter, read_worker_config
from rewindpy.runtime import RewindSession
from rewindpy.scheduler import ProcessWatchdog, get_active_scheduler, should_watch_stdin_eof

_PROJECT_ROOT = Path(__file__).resolve().parents[1]


def _write_json(path: Path, payload: dict[str, Any]) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
    return path


def _base_cfg(run_dir: Path, target: str, *, project_root: Path, seed: int = 0, **extra: Any) -> dict[str, Any]:
    cfg: dict[str, Any] = {
        "runId": f"run-{seed}",
        "runDir": str(run_dir),
        "mode": "run",
        "strategy": "pct",
        "seed": seed,
        "target": target,
        "projectRoot": str(project_root),
    }
    cfg.update(extra)
    return cfg


# ----------------------------------------------------------------------
# 1. Protocol parsing, env fallback, validation & fork_server forwarding
# ----------------------------------------------------------------------


def test_protocol_snapshot_and_pass_fast_parsing_and_env_fallbacks(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    cfg_path = tmp_path / "cfg.json"
    _write_json(
        cfg_path,
        {
            "runId": "r1",
            "runDir": str(tmp_path / "run1"),
            "mode": "run",
            "strategy": "pct",
            "seed": 1,
            "target": "dummy.py",
        },
    )
    monkeypatch.delenv("REWIND_TURBO_PREFIX_UNTIL_STEP", raising=False)
    monkeypatch.delenv("REWIND_SNAPSHOT_KEYPOINT_STEP", raising=False)
    monkeypatch.delenv("REWIND_SNAPSHOT_CONTROL_PIPE", raising=False)

    cfg = read_worker_config(cfg_path)
    assert cfg.pass_fast is False
    assert cfg.turbo_prefix_until_step == 0
    assert cfg.snapshot_keypoint_step is None
    assert cfg.snapshot_control_pipe is None

    # Env fallback for turboPrefixUntilStep only applies in replay/fork
    monkeypatch.setenv("REWIND_TURBO_PREFIX_UNTIL_STEP", "17")
    monkeypatch.setenv("REWIND_SNAPSHOT_KEYPOINT_STEP", "9")
    monkeypatch.setenv("REWIND_SNAPSHOT_CONTROL_PIPE", "  /tmp/ctrl.sock  ")
    cfg_run = read_worker_config(cfg_path)
    assert cfg_run.turbo_prefix_until_step == 0
    assert cfg_run.snapshot_keypoint_step == 9
    assert cfg_run.snapshot_control_pipe == "/tmp/ctrl.sock"

    replay_cfg_path = tmp_path / "replay_cfg.json"
    _write_json(
        replay_cfg_path,
        {
            "runId": "r2",
            "runDir": str(tmp_path / "run2"),
            "mode": "replay",
            "strategy": "pct",
            "seed": 2,
            "target": "dummy.py",
            "passFast": True,
            "snapshotControlPipe": "   ",
        },
    )
    cfg_replay = read_worker_config(replay_cfg_path)
    assert cfg_replay.pass_fast is True
    assert cfg_replay.turbo_prefix_until_step == 17
    assert cfg_replay.snapshot_keypoint_step == 9
    assert cfg_replay.snapshot_control_pipe is None

    # Explicit JSON values override env
    explicit_path = tmp_path / "explicit.json"
    _write_json(
        explicit_path,
        {
            "runId": "r3",
            "runDir": str(tmp_path / "run3"),
            "mode": "fork",
            "strategy": "pct",
            "seed": 3,
            "forkFromStep": 12,
            "turboPrefixUntilStep": 12,
            "snapshotKeypointStep": 0,
            "snapshotControlPipe": "fd:4,5",
            "passFast": True,
            "target": "dummy.py",
        },
    )
    cfg_exp = read_worker_config(explicit_path)
    assert cfg_exp.turbo_prefix_until_step == 12
    assert cfg_exp.snapshot_keypoint_step == 0
    assert cfg_exp.snapshot_control_pipe == "fd:4,5"
    assert cfg_exp.pass_fast is True

    # Negative validation
    bad_turbo = tmp_path / "bad_turbo.json"
    _write_json(
        bad_turbo,
        {
            "runId": "bad1",
            "runDir": str(tmp_path / "bad1"),
            "mode": "replay",
            "target": "dummy.py",
            "turboPrefixUntilStep": -1,
        },
    )
    with pytest.raises(ValueError, match="turboPrefixUntilStep"):
        read_worker_config(bad_turbo)

    bad_kp = tmp_path / "bad_kp.json"
    _write_json(
        bad_kp,
        {
            "runId": "bad2",
            "runDir": str(tmp_path / "bad2"),
            "mode": "fork",
            "target": "dummy.py",
            "snapshotKeypointStep": -3,
        },
    )
    with pytest.raises(ValueError, match="snapshotKeypointStep"):
        read_worker_config(bad_kp)


def test_fork_server_forwards_new_fields_across_modes(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    proj = tmp_path / "proj"
    proj.mkdir(parents=True, exist_ok=True)
    target_file = proj / "test_fwd.py"
    target_file.write_text(
        "\n".join(
            [
                "import threading",
                "def test_ok():",
                "    lock = threading.Lock()",
                "    acc = []",
                "    def w():",
                "        with lock:",
                "            acc.append(1)",
                "    ts = [threading.Thread(target=w) for _ in range(2)]",
                "    for t in ts: t.start()",
                "    for t in ts: t.join()",
                "    assert len(acc) == 2",
                "",
            ]
        ),
        encoding="utf-8",
    )
    target_spec = f"{target_file}::test_ok"

    # Parent run first (for replay/turbo)
    parent_dir = tmp_path / "parent"
    was_patched = is_patched()
    monkeypatch.setattr(sys, "path", list(sys.path))
    try:
        # Run parent via in_process fork_server
        reqs_parent = [
            json.dumps({"type": "run", "config": _base_cfg(parent_dir, target_spec, project_root=proj, seed=5)}),
            json.dumps({"type": "shutdown"}),
        ]
        out_p = io.StringIO()
        rc_p = fork_server.serve(
            stdin=io.StringIO("\n".join(reqs_parent) + "\n"),
            stdout=out_p,
            project_root=proj,
            allow_fork=False,
        )
        assert rc_p == 0
        resp_p = json.loads(out_p.getvalue().splitlines()[0])
        assert resp_p["status"] == "pass"

        # 1. In-process fallback with passFast + turboPrefixUntilStep
        inproc_dir = tmp_path / "inproc_fast"
        reqs_inproc = [
            json.dumps(
                {
                    "type": "run",
                    "config": _base_cfg(
                        inproc_dir,
                        target_spec,
                        project_root=proj,
                        seed=5,
                        mode="run",
                        passFast=True,
                    ),
                }
            ),
            json.dumps(
                {
                    "type": "run",
                    "config": _base_cfg(
                        tmp_path / "inproc_turbo",
                        target_spec,
                        project_root=proj,
                        seed=5,
                        mode="replay",
                        parentSchedulePath=str(parent_dir / "schedule.bin"),
                        parentEventsPath=str(parent_dir / "events.jsonl"),
                        turboPrefixUntilStep=5,
                    ),
                }
            ),
            json.dumps({"type": "shutdown"}),
        ]
        out_i = io.StringIO()
        rc_i = fork_server.serve(
            stdin=io.StringIO("\n".join(reqs_inproc) + "\n"),
            stdout=out_i,
            project_root=proj,
            allow_fork=False,
        )
        assert rc_i == 0
        resps_i = [json.loads(ln) for ln in out_i.getvalue().splitlines() if ln.strip()]
        assert resps_i[0]["mode"] == "subprocess_fallback"
        assert resps_i[0]["eventHash"] == resp_p["eventHash"]
        assert not (inproc_dir / "events.jsonl").exists()
        assert resps_i[1]["eventHash"] == resp_p["eventHash"]

        # 2. Subprocess fallback when background thread is alive
        started = _orig.orig_Event()
        stop = _orig.orig_Event()
        bg = _orig.orig_Thread(target=lambda: (started.set(), stop.wait(timeout=10.0)), daemon=True)
        bg.start()
        assert started.wait(timeout=5.0)
        try:
            sub_dir = tmp_path / "sub_turbo"
            reqs_sub = [
                json.dumps(
                    {
                        "type": "run",
                        "config": _base_cfg(
                            sub_dir,
                            target_spec,
                            project_root=proj,
                            seed=5,
                            mode="replay",
                            parentSchedulePath=str(parent_dir / "schedule.bin"),
                            parentEventsPath=str(parent_dir / "events.jsonl"),
                            turboPrefixUntilStep=5,
                        ),
                    }
                ),
                json.dumps({"type": "shutdown"}),
            ]
            out_s = io.StringIO()
            rc_s = fork_server.serve(
                stdin=io.StringIO("\n".join(reqs_sub) + "\n"),
                stdout=out_s,
                project_root=proj,
                allow_fork=True,
            )
            assert rc_s == 0
            resp_s = json.loads(out_s.getvalue().splitlines()[0])
            assert resp_s["mode"] == "subprocess_fallback"
            assert resp_s["eventHash"] == resp_p["eventHash"]
        finally:
            stop.set()
            bg.join(timeout=5.0)
    finally:
        if not was_patched and is_patched():
            uninstall_patches()


# ----------------------------------------------------------------------
# 2. Bit-identical eventHash & schedule.bin for turbo replay & fork
# ----------------------------------------------------------------------


def test_turbo_mode_bit_identical_replay_and_fork_with_detectors(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    target_file = tmp_path / "deep_prefix_mod.py"
    target_file.write_text(
        "\n".join(
            [
                "import threading",
                "import time",
                "",
                "def run_deep():",
                "    lock_a = threading.Lock()",
                "    lock_b = threading.Lock()",
                "    ready = threading.Event()",
                "    state = {'count': 0, 'items': []}",
                "    def worker(wid):",
                "        if wid == 0:",
                "            ready.set()",
                "        else:",
                "            ready.wait()",
                "        for i in range(6):",
                "            with lock_a:",
                "                with lock_b:",
                "                    state['count'] += 1",
                "                    state['items'].append((wid, i))",
                "            if i == 2:",
                "                time.sleep(0.001)",
                "    t1 = threading.Thread(target=worker, args=(0,))",
                "    t2 = threading.Thread(target=worker, args=(1,))",
                "    t1.start()",
                "    t2.start()",
                "    t1.join()",
                "    t2.join()",
                "    assert state['count'] == 12",
                "    assert len(state['items']) == 12",
                "",
            ]
        ),
        encoding="utf-8",
    )
    import importlib.util

    spec = importlib.util.spec_from_file_location("_deep_prefix_mod_test", str(target_file))
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    run_deep = mod.run_deep

    was_patched = is_patched()
    try:
        # Parent run (seed=11)
        parent_dir = tmp_path / "parent"
        with RewindSession(
            run_dir=parent_dir,
            mode="run",
            strategy="pct",
            seed=11,
            project_root=tmp_path,
            include_paths=[target_file],
            detect_races=True,
            detect_lock_cycles=True,
            detect_check_then_act=True,
        ) as sess:
            run_deep()
        parent_res = sess.result
        assert parent_res is not None
        assert parent_res.status == "pass"
        assert parent_res.steps > 20

        k = parent_res.steps // 2

        # Replay: turbo=0 (none) vs turbo=k (turbo)
        replay_none_dir = tmp_path / "replay_none"
        with RewindSession(
            run_dir=replay_none_dir,
            mode="replay",
            strategy="pct",
            seed=11,
            parent_schedule_path=parent_dir / "schedule.bin",
            parent_events_path=parent_dir / "events.jsonl",
            project_root=tmp_path,
            include_paths=[target_file],
            detect_races=True,
            detect_lock_cycles=True,
            detect_check_then_act=True,
            turbo_prefix_until_step=0,
        ) as sess_rn:
            run_deep()
        assert sess_rn.result is not None
        assert sess_rn.result.event_hash == parent_res.event_hash
        assert (replay_none_dir / "schedule.bin").read_bytes() == (parent_dir / "schedule.bin").read_bytes()

        # Count _caller_loc frame inspections in turbo vs none!
        orig_get_frame = rewind_patch._get_frame_at_depth
        turbo_frame_calls_in_prefix = 0
        none_frame_calls_in_prefix = 0

        def counting_get_frame_none(depth: int) -> Any:
            nonlocal none_frame_calls_in_prefix
            s = get_active_scheduler()
            if s is not None and s.current_step < k:
                none_frame_calls_in_prefix += 1
            return orig_get_frame(depth)

        def counting_get_frame_turbo(depth: int) -> Any:
            nonlocal turbo_frame_calls_in_prefix
            s = get_active_scheduler()
            if s is not None and s.is_in_turbo_prefix():
                turbo_frame_calls_in_prefix += 1
            return orig_get_frame(depth)

        monkeypatch.setattr(rewind_patch, "_get_frame_at_depth", counting_get_frame_none)
        with RewindSession(
            run_dir=tmp_path / "replay_none_cnt",
            mode="replay",
            strategy="pct",
            seed=11,
            parent_schedule_path=parent_dir / "schedule.bin",
            parent_events_path=parent_dir / "events.jsonl",
            project_root=tmp_path,
            include_paths=[target_file],
            turbo_prefix_until_step=0,
        ):
            run_deep()

        monkeypatch.setattr(rewind_patch, "_get_frame_at_depth", counting_get_frame_turbo)
        replay_turbo_dir = tmp_path / "replay_turbo"
        with RewindSession(
            run_dir=replay_turbo_dir,
            mode="replay",
            strategy="pct",
            seed=11,
            parent_schedule_path=parent_dir / "schedule.bin",
            parent_events_path=parent_dir / "events.jsonl",
            project_root=tmp_path,
            include_paths=[target_file],
            detect_races=True,
            detect_lock_cycles=True,
            detect_check_then_act=True,
            turbo_prefix_until_step=k,
        ) as sess_rt:
            run_deep()
        monkeypatch.undo()

        assert none_frame_calls_in_prefix > 0
        assert turbo_frame_calls_in_prefix == 0
        assert sess_rt.result is not None
        assert sess_rt.result.status == "pass"
        assert sess_rt.result.event_hash == parent_res.event_hash
        assert sess_rt.result.event_count == parent_res.event_count
        assert (replay_turbo_dir / "schedule.bin").read_bytes() == (parent_dir / "schedule.bin").read_bytes()
        assert (replay_turbo_dir / "events.jsonl").read_bytes() == (parent_dir / "events.jsonl").read_bytes()

        # Fork mode: turbo=0 vs turbo=k with different child seed=99
        fork_none_dir = tmp_path / "fork_none"
        with RewindSession(
            run_dir=fork_none_dir,
            mode="fork",
            strategy="pct",
            seed=99,
            fork_from_step=k,
            parent_schedule_path=parent_dir / "schedule.bin",
            parent_events_path=parent_dir / "events.jsonl",
            project_root=tmp_path,
            include_paths=[target_file],
            detect_races=True,
            detect_lock_cycles=True,
            detect_check_then_act=True,
            turbo_prefix_until_step=0,
        ) as sess_fn:
            run_deep()

        fork_turbo_dir = tmp_path / "fork_turbo"
        with RewindSession(
            run_dir=fork_turbo_dir,
            mode="fork",
            strategy="pct",
            seed=99,
            fork_from_step=k,
            parent_schedule_path=parent_dir / "schedule.bin",
            parent_events_path=parent_dir / "events.jsonl",
            project_root=tmp_path,
            include_paths=[target_file],
            detect_races=True,
            detect_lock_cycles=True,
            detect_check_then_act=True,
            turbo_prefix_until_step=k,
        ) as sess_ft:
            run_deep()

        assert sess_fn.result is not None and sess_ft.result is not None
        assert sess_ft.result.status == "pass"
        assert sess_ft.result.event_hash == sess_fn.result.event_hash
        assert sess_ft.result.event_count == sess_fn.result.event_count
        assert (fork_turbo_dir / "schedule.bin").read_bytes() == (fork_none_dir / "schedule.bin").read_bytes()
        assert (fork_turbo_dir / "events.jsonl").read_bytes() == (fork_none_dir / "events.jsonl").read_bytes()
    finally:
        if not was_patched and is_patched():
            uninstall_patches()


def test_turbo_resumes_race_and_lock_cycle_detection_post_prefix(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    was_patched = is_patched()
    try:
        def target_with_post_prefix_race() -> None:
            lock = threading.Lock()
            shared = type("Box", (), {"x": 0})()
            gate = threading.Event()

            def t1_fn() -> None:
                for _ in range(3):
                    with lock:
                        shared.x += 1
                gate.set()
                # Unsynchronized write after prefix
                shared.x = 100

            def t2_fn() -> None:
                gate.wait()
                shared.x = 200

            a = threading.Thread(target=t1_fn)
            b = threading.Thread(target=t2_fn)
            a.start()
            b.start()
            a.join()
            b.join()

        pdir = tmp_path / "race_parent"
        with RewindSession(
            run_dir=pdir,
            mode="run",
            strategy="pct",
            seed=3,
            project_root=_PROJECT_ROOT,
            include_paths=[Path(__file__).resolve()],
            detect_races=True,
        ) as ps:
            target_with_post_prefix_race()
        assert ps.result is not None

        tdir = tmp_path / "race_turbo"
        with RewindSession(
            run_dir=tdir,
            mode="replay",
            strategy="pct",
            seed=3,
            parent_schedule_path=pdir / "schedule.bin",
            parent_events_path=pdir / "events.jsonl",
            project_root=_PROJECT_ROOT,
            include_paths=[Path(__file__).resolve()],
            detect_races=True,
            turbo_prefix_until_step=4,
        ) as ts:
            target_with_post_prefix_race()
        assert ts.result is not None
        assert ts.result.event_hash == ps.result.event_hash
        ev_text = (tdir / "events.jsonl").read_text(encoding="utf-8")
        assert "diag.data_race" in ev_text
    finally:
        if not was_patched and is_patched():
            uninstall_patches()


# ----------------------------------------------------------------------
# 3. CRIU / VM Control-Pipe Keypoint Handshake
# ----------------------------------------------------------------------


def test_control_pipe_handshake_restore_flips_fail_to_pass_and_continue_determinism(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    # Target with an order-dependent race at barrier release:
    # forcing T2 at the barrier-release branch point fails (`log[0] == 'B'`),
    # while forcing T1 flips FAIL -> PASS (`log[0] == 'A'`).
    target_script = tmp_path / "flaky_order.py"
    target_script.write_text(
        "\n".join(
            [
                "import threading",
                "b = threading.Barrier(2)",
                "log = []",
                "def t1():",
                "    b.wait()",
                "    log.append('A')",
                "def t2():",
                "    b.wait()",
                "    log.append('B')",
                "a = threading.Thread(target=t1)",
                "b_th = threading.Thread(target=t2)",
                "a.start()",
                "b_th.start()",
                "a.join()",
                "b_th.join()",
                "assert log[0] == 'A', f'bad order: {log}'",
                "",
            ]
        ),
        encoding="utf-8",
    )

    def _run_subprocess_with_fd_pipe(
        run_dir: Path,
        *,
        seed: int,
        keypoint_step: int,
        reply_fn: Any,
        mode: str = "run",
        parent_dir: Path | None = None,
        fork_from_step: int | None = None,
        pass_fast: bool = False,
    ) -> tuple[dict[str, Any], list[str]]:
        r_from_w, w_from_w = os.pipe()
        r_to_w, w_to_w = os.pipe()
        os.set_inheritable(w_from_w, True)
        os.set_inheritable(r_to_w, True)

        cfg = _base_cfg(
            run_dir,
            str(target_script),
            project_root=tmp_path,
            seed=seed,
            mode=mode,
            targetKind="script",
            granularity="sync",
            passFast=pass_fast,
        )
        if parent_dir is not None:
            cfg["parentSchedulePath"] = str(parent_dir / "schedule.bin")
            cfg["parentEventsPath"] = str(parent_dir / "events.jsonl")
        if fork_from_step is not None:
            cfg["forkFromStep"] = fork_from_step

        cfg_path = _write_json(tmp_path / f"cfg_{run_dir.name}.json", cfg)
        env = os.environ.copy()
        env["REWIND_CONFIG"] = str(cfg_path)
        env["REWIND_SNAPSHOT_KEYPOINT_STEP"] = str(keypoint_step)
        env["REWIND_SNAPSHOT_CONTROL_PIPE"] = f"fd:{w_from_w},{r_to_w}"
        env["REWIND_STDIN_SENTINEL"] = "0"
        env["REWIND_PARENT_PID"] = "0"

        proc = subprocess.Popen(
            [sys.executable, "-m", "rewindpy.worker"],
            cwd=str(_PROJECT_ROOT),
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            pass_fds=(w_from_w, r_to_w),
            text=True,
        )
        os.close(w_from_w)
        os.close(r_to_w)
        received: list[str] = []
        try:
            with os.fdopen(r_from_w, "r", encoding="utf-8") as from_fp, os.fdopen(
                w_to_w, "w", encoding="utf-8"
            ) as to_fp:
                line = from_fp.readline()
                if line:
                    received.append(line.strip())
                    reply = reply_fn(line.strip())
                    to_fp.write(reply + "\n")
                    to_fp.flush()
            rc = proc.wait(timeout=15)
            assert rc in (0, 1), proc.stderr.read() if proc.stderr else ""
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait(timeout=5)
        return json.loads((run_dir / ".worker_result.json").read_text(encoding="utf-8")), received

    # Find a failing baseline seed + the barrier.release branch point where T1 and T2 race
    base_seed = 0
    kp_step: int | None = None
    base_dir = tmp_path / "base_probe"
    for cand_seed in range(20):
        cand_dir = tmp_path / f"base_probe_{cand_seed}"
        base_cfg_path = _write_json(
            tmp_path / f"base_probe_cfg_{cand_seed}.json",
            _base_cfg(
                cand_dir,
                str(target_script),
                project_root=tmp_path,
                seed=cand_seed,
                strategy="pct",
                targetKind="script",
                granularity="sync",
                recordBranchPoints=True,
            ),
        )
        proc_b = subprocess.run(
            [sys.executable, "-m", "rewindpy.worker", str(base_cfg_path)],
            cwd=str(_PROJECT_ROOT),
            env={**os.environ, "REWIND_STDIN_SENTINEL": "0", "REWIND_PARENT_PID": "0"},
            capture_output=True,
            text=True,
            check=False,
        )
        assert proc_b.returncode in (0, 1), proc_b.stderr
        wres = json.loads((cand_dir / ".worker_result.json").read_text(encoding="utf-8"))
        if wres["status"] != "fail":
            continue
        bp_data = json.loads((cand_dir / "branch_points.json").read_text(encoding="utf-8"))
        for bp in bp_data["branchPoints"]:
            if bp.get("op") == "barrier.release" and {bp["chosenTid"], *bp["alternatives"]} >= {1, 2}:
                kp_step = int(bp["step"])
                base_seed = cand_seed
                base_dir = cand_dir
                break
        if kp_step is not None:
            break
    assert kp_step is not None

    # 1. RESTORE with forced_tid=2 flips to FAIL, and RESTORE with forced_tid=1 flips to PASS!
    res_fail, msgs_fail = _run_subprocess_with_fd_pipe(
        tmp_path / "kp_fail",
        seed=base_seed,
        keypoint_step=kp_step,
        reply_fn=lambda _: "RESTORE 77 2",
        pass_fast=True,
    )
    assert msgs_fail == [f"SNAPSHOT_READY {kp_step}"]
    assert res_fail["status"] == "fail"
    # pass_fast=True still materialized events.jsonl on failure!
    assert (tmp_path / "kp_fail" / "events.jsonl").is_file()

    res_pass1, msgs_pass1 = _run_subprocess_with_fd_pipe(
        tmp_path / "kp_pass1",
        seed=base_seed,
        keypoint_step=kp_step,
        reply_fn=lambda _: "RESTORE 77 1",
    )
    res_pass2, _ = _run_subprocess_with_fd_pipe(
        tmp_path / "kp_pass2",
        seed=base_seed,
        keypoint_step=kp_step,
        reply_fn=lambda _: "RESTORE 77 1",
    )
    assert msgs_pass1 == [f"SNAPSHOT_READY {kp_step}"]
    assert res_pass1["status"] == "pass"
    assert res_pass1["eventHash"] == res_pass2["eventHash"]

    # 2. RESTORE <seed> none is deterministic too
    res_none1, _ = _run_subprocess_with_fd_pipe(
        tmp_path / "kp_none1",
        seed=base_seed,
        keypoint_step=kp_step,
        reply_fn=lambda _: "RESTORE 12345 none",
    )
    res_none2, _ = _run_subprocess_with_fd_pipe(
        tmp_path / "kp_none2",
        seed=base_seed,
        keypoint_step=kp_step,
        reply_fn=lambda _: "RESTORE 12345 -",
    )
    assert res_none1["eventHash"] == res_none2["eventHash"]
    assert res_none1["status"] == res_none2["status"]

    # 3. CONTINUE leaves execution identical to baseline seed
    base_res = json.loads((base_dir / ".worker_result.json").read_text(encoding="utf-8"))
    res_cont, _ = _run_subprocess_with_fd_pipe(
        tmp_path / "kp_cont",
        seed=base_seed,
        keypoint_step=kp_step,
        reply_fn=lambda _: "CONTINUE",
    )
    assert res_cont["status"] == base_res["status"]
    assert res_cont["eventHash"] == base_res["eventHash"]


def test_control_pipe_all_transport_formats_and_keypoint_zero(tmp_path: Path) -> None:
    target_script = tmp_path / "simple_kp.py"
    target_script.write_text(
        "\n".join(
            [
                "import threading",
                "t = threading.Thread(target=lambda: None)",
                "t.start()",
                "t.join()",
                "",
            ]
        ),
        encoding="utf-8",
    )

    def _spawn_worker(run_dir: Path, *, seed: int, kp_step: int, pipe_spec: str) -> subprocess.Popen[str]:
        cfg_path = _write_json(
            tmp_path / f"cfg_{run_dir.name}.json",
            _base_cfg(
                run_dir,
                str(target_script),
                project_root=tmp_path,
                seed=seed,
                targetKind="script",
                snapshotKeypointStep=kp_step,
                snapshotControlPipe=pipe_spec,
            ),
        )
        env = os.environ.copy()
        env["REWIND_CONFIG"] = str(cfg_path)
        env["REWIND_STDIN_SENTINEL"] = "0"
        env["REWIND_PARENT_PID"] = "0"
        return subprocess.Popen(
            [sys.executable, "-m", "rewindpy.worker"],
            cwd=str(_PROJECT_ROOT),
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )

    # Format A: key=value FIFO paths (from_worker=...,to_worker=...) at keypoint_step=0
    fifo_out = tmp_path / "out.fifo"
    fifo_in = tmp_path / "in.fifo"
    os.mkfifo(fifo_out)
    os.mkfifo(fifo_in)
    p_kv = _spawn_worker(
        tmp_path / "fmt_kv",
        seed=1,
        kp_step=0,
        pipe_spec=f"from_worker={fifo_out},to_worker={fifo_in}",
    )
    try:
        with open(fifo_out, "r", encoding="utf-8") as rf:
            assert rf.readline().strip() == "SNAPSHOT_READY 0"
        with open(fifo_in, "w", encoding="utf-8") as wf:
            wf.write("RESTORE 55 null\n")
            wf.flush()
        assert p_kv.wait(timeout=15) == 0, p_kv.stderr.read() if p_kv.stderr else ""
    finally:
        if p_kv.poll() is None:
            p_kv.kill()
            p_kv.wait(timeout=5)

    # Format B: Directory containing from_worker / to_worker FIFOs
    pipe_dir = tmp_path / "pipe_dir"
    pipe_dir.mkdir()
    d_out = pipe_dir / "from_worker"
    d_in = pipe_dir / "to_worker"
    os.mkfifo(d_out)
    os.mkfifo(d_in)
    p_dir = _spawn_worker(tmp_path / "fmt_dir", seed=2, kp_step=1, pipe_spec=str(pipe_dir))
    try:
        with open(d_out, "r", encoding="utf-8") as rf:
            assert rf.readline().strip() == "SNAPSHOT_READY 1"
        with open(d_in, "w", encoding="utf-8") as wf:
            wf.write("CONTINUE\n")
            wf.flush()
        assert p_dir.wait(timeout=15) == 0, p_dir.stderr.read() if p_dir.stderr else ""
    finally:
        if p_dir.poll() is None:
            p_dir.kill()
            p_dir.wait(timeout=5)

    # Format C: Two comma-separated paths <from_worker>,<to_worker>
    c_out = tmp_path / "c_out.fifo"
    c_in = tmp_path / "c_in.fifo"
    os.mkfifo(c_out)
    os.mkfifo(c_in)
    p_csv = _spawn_worker(tmp_path / "fmt_csv", seed=2, kp_step=1, pipe_spec=f"{c_out},{c_in}")
    try:
        with open(c_out, "r", encoding="utf-8") as rf:
            assert rf.readline().strip() == "SNAPSHOT_READY 1"
        with open(c_in, "w", encoding="utf-8") as wf:
            wf.write("RESTORE 99 none\n")
            wf.flush()
        assert p_csv.wait(timeout=15) == 0, p_csv.stderr.read() if p_csv.stderr else ""
    finally:
        if p_csv.poll() is None:
            p_csv.kill()
            p_csv.wait(timeout=5)

    # Format D: Unix domain socket (short /tmp path to stay under macOS 104-byte sun_path limit)
    import tempfile

    with tempfile.TemporaryDirectory(dir="/tmp", prefix="rw_sock_") as short_dir:
        sock_path = Path(short_dir) / "c.sock"
        srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        srv.bind(str(sock_path))
        srv.listen(1)
        p_sock = _spawn_worker(tmp_path / "fmt_sock", seed=2, kp_step=1, pipe_spec=str(sock_path))
        try:
            conn, _ = srv.accept()
            with conn:
                data = conn.recv(256).decode("utf-8").strip()
                assert data == "SNAPSHOT_READY 1"
                conn.sendall(b"RESTORE 88 0\n")
            assert p_sock.wait(timeout=15) == 0, p_sock.stderr.read() if p_sock.stderr else ""
        finally:
            srv.close()
            if p_sock.poll() is None:
                p_sock.kill()
                p_sock.wait(timeout=5)


# ----------------------------------------------------------------------
# 4. Resource Efficiency: passFast, 35-seed fork_server sweep, ProcessWatchdog
# ----------------------------------------------------------------------


def test_pass_fast_deferred_event_writer_and_materialization(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    was_patched = is_patched()
    try:
        def ok_work() -> None:
            acc: list[int] = []
            t = threading.Thread(target=lambda: acc.append(1))
            t.start()
            t.join()
            assert acc == [1]

        def fail_work() -> None:
            t = threading.Thread(target=lambda: None)
            t.start()
            t.join()
            assert False, "intentional fail"

        # Passing without pass_fast -> writes events.jsonl
        d_norm = tmp_path / "norm_pass"
        with RewindSession(run_dir=d_norm, mode="check", seed=4, pass_fast=False) as s_norm:
            ok_work()
        assert (d_norm / "events.jsonl").is_file()

        # Passing with pass_fast=True -> NO events.jsonl on disk, identical eventHash & eventCount
        d_fast = tmp_path / "fast_pass"
        with RewindSession(run_dir=d_fast, mode="check", seed=4, pass_fast=True) as s_fast:
            ok_work()
        assert s_norm.result is not None and s_fast.result is not None
        assert s_fast.result.status == "pass"
        assert s_fast.result.event_hash == s_norm.result.event_hash
        assert s_fast.result.event_count == s_norm.result.event_count
        assert not (d_fast / "events.jsonl").exists()

        # pass_fast=True with debug=True -> materializes events.jsonl even on pass
        d_dbg = tmp_path / "fast_debug"
        with RewindSession(run_dir=d_dbg, mode="check", seed=4, pass_fast=True, debug=True) as s_dbg:
            ok_work()
        assert s_dbg.result is not None
        assert s_dbg.result.event_hash == s_norm.result.event_hash
        assert (d_dbg / "events.jsonl").is_file()

        # Failing with pass_fast=True -> materializes events.jsonl on failure
        d_fail = tmp_path / "fast_fail"
        with RewindSession(run_dir=d_fail, mode="check", seed=4, pass_fast=True) as s_fail:
            fail_work()
        assert s_fail.result is not None and s_fail.result.status == "fail"
        assert (d_fail / "events.jsonl").is_file()

        # Direct EventWriter spool rollover (>256 KiB) preserves exact hash and materializes cleanly
        ev_file = tmp_path / "spooled.jsonl"
        ew = EventWriter(ev_file, defer_write=True)
        for i in range(4000):
            ew.emit(step=i, t=i * 1000, tid="T0", kind="STEP", op="bulk", detail="x" * 64)
        assert not ev_file.exists()
        assert ev_file.with_name(f".{ev_file.name}.spool").is_file()
        h_closed = ew.close(discard=False)
        assert ev_file.is_file()
        assert not ev_file.with_name(f".{ev_file.name}.spool").exists()
        from rewindpy.protocol import compute_event_hash

        assert compute_event_hash(ev_file) == h_closed

        # Live RewindSession(>300 KiB events) with pass_fast=True (both passing and failing)
        heavy_file = tmp_path / "heavy_spool_mod.py"
        heavy_file.write_text(
            "\n".join(
                [
                    "import threading",
                    "",
                    "def run_heavy(should_fail=False):",
                    "    lock = threading.Lock()",
                    "    acc = [0]",
                    "    def worker():",
                    "        for _ in range(140):",
                    "            with lock:",
                    "                acc[0] += 1",
                    "    ts = [threading.Thread(target=worker) for _ in range(3)]",
                    "    for t in ts: t.start()",
                    "    for t in ts: t.join()",
                    "    if should_fail:",
                    "        assert False, 'post-spill failure'",
                    "    assert acc[0] == 420",
                    "",
                ]
            ),
            encoding="utf-8",
        )
        import importlib.util

        spec_h = importlib.util.spec_from_file_location("_heavy_spool_mod", str(heavy_file))
        assert spec_h is not None and spec_h.loader is not None
        mod_h = importlib.util.module_from_spec(spec_h)
        spec_h.loader.exec_module(mod_h)

        d_h_norm = tmp_path / "heavy_norm_pass"
        with RewindSession(
            run_dir=d_h_norm,
            mode="check",
            seed=9,
            project_root=tmp_path,
            include_paths=[heavy_file],
            pass_fast=False,
        ) as s_hn:
            mod_h.run_heavy(False)
        assert s_hn.result is not None and s_hn.result.status == "pass"
        assert (d_h_norm / "events.jsonl").stat().st_size > 300_000

        d_h_fast = tmp_path / "heavy_fast_pass"
        with RewindSession(
            run_dir=d_h_fast,
            mode="check",
            seed=9,
            project_root=tmp_path,
            include_paths=[heavy_file],
            pass_fast=True,
        ) as s_hf:
            mod_h.run_heavy(False)
        assert s_hf.result is not None and s_hf.result.status == "pass"
        assert s_hf.result.event_hash == s_hn.result.event_hash
        assert s_hf.result.event_count == s_hn.result.event_count
        assert not (d_h_fast / "events.jsonl").exists()
        assert not (d_h_fast / ".events.jsonl.spool").exists()

        d_h_norm_fail = tmp_path / "heavy_norm_fail"
        with RewindSession(
            run_dir=d_h_norm_fail,
            mode="check",
            seed=9,
            project_root=tmp_path,
            include_paths=[heavy_file],
            pass_fast=False,
        ) as s_hnf:
            mod_h.run_heavy(True)
        assert s_hnf.result is not None and s_hnf.result.status == "fail"

        d_h_fast_fail = tmp_path / "heavy_fast_fail"
        with RewindSession(
            run_dir=d_h_fast_fail,
            mode="check",
            seed=9,
            project_root=tmp_path,
            include_paths=[heavy_file],
            pass_fast=True,
        ) as s_hff:
            mod_h.run_heavy(True)
        assert s_hff.result is not None and s_hff.result.status == "fail"
        assert s_hff.result.event_hash == s_hnf.result.event_hash
        assert s_hff.result.event_count == s_hnf.result.event_count
        assert (d_h_fast_fail / "events.jsonl").is_file()
        assert compute_event_hash(d_h_fast_fail / "events.jsonl") == s_hff.result.event_hash
        assert not (d_h_fast_fail / ".events.jsonl.spool").exists()
    finally:
        if not was_patched and is_patched():
            uninstall_patches()


def test_fork_server_multi_seed_sweep_no_zombies_or_fd_leaks(tmp_path: Path) -> None:
    if not (hasattr(os, "fork") and os.name == "posix"):
        pytest.skip("fork_server requires POSIX os.fork")

    target_file = tmp_path / "test_sweep_target.py"
    target_file.write_text(
        "\n".join(
            [
                "import threading",
                "def test_sweep():",
                "    out = []",
                "    lock = threading.Lock()",
                "    def w():",
                "        with lock:",
                "            out.append(1)",
                "    t1 = threading.Thread(target=w)",
                "    t2 = threading.Thread(target=w)",
                "    t1.start(); t2.start()",
                "    t1.join(); t2.join()",
                "    assert len(out) == 2",
                "",
            ]
        ),
        encoding="utf-8",
    )

    env = os.environ.copy()
    env["REWIND_PARENT_PID"] = "0"
    env["REWIND_STDIN_SENTINEL"] = "0"
    env["REWIND_WALL_TIMEOUT_MS"] = "1000"  # Parent must ignore this (wall_timeout_ms=0)!

    proc = subprocess.Popen(
        [
            sys.executable,
            "-m",
            "rewindpy.fork_server",
            "--project-root",
            str(tmp_path),
            "--target-hint",
            str(target_file),
        ],
        cwd=str(_PROJECT_ROOT),
        env=env,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        assert proc.stdin is not None and proc.stdout is not None

        def rpc(payload: dict[str, Any]) -> dict[str, Any]:
            assert proc.stdin is not None and proc.stdout is not None
            proc.stdin.write(json.dumps(payload) + "\n")
            proc.stdin.flush()
            ln = proc.stdout.readline()
            assert ln, f"fork_server exited prematurely: {proc.stderr.read() if proc.stderr else ''}"
            return json.loads(ln)

        pong = rpc({"type": "ping"})
        assert pong["ok"] is True and pong["canFork"] is True

        child_pids: set[int] = set()
        for seed in range(32):
            rdir = tmp_path / f"sweep-{seed}"
            resp = rpc(
                {
                    "type": "run",
                    "config": _base_cfg(
                        rdir,
                        f"{target_file}::test_sweep",
                        project_root=tmp_path,
                        seed=seed,
                        mode="check",
                        passFast=True,
                    ),
                    # The 1 s REWIND_WALL_TIMEOUT_MS above is for the server process (which must
                    # ignore it); each forked run gets a realistic wall clock so a loaded machine
                    # does not kill a child mid-run (a 137 kill is correctly reported as an error).
                    "env": {"REWIND_WALL_TIMEOUT_MS": "60000"},
                }
            )
            assert resp["ok"] is True
            assert resp["mode"] == "fork"
            assert resp["status"] == "pass", resp.get("failure")
            assert not (rdir / "events.jsonl").exists()
            child_pids.add(int(resp["pid"]))

        assert len(child_pids) == 32
        # Verify zero zombie children remain under proc.pid
        ps = subprocess.run(
            ["ps", "-o", "pid=,ppid=,stat=", "-ax"],
            capture_output=True,
            text=True,
            check=False,
        )
        if ps.returncode == 0:
            for line in ps.stdout.splitlines():
                parts = line.split()
                if len(parts) >= 3 and parts[1] == str(proc.pid):
                    assert "Z" not in parts[2], f"Found zombie child: {line}"

        sd = rpc({"type": "shutdown"})
        assert sd["ok"] is True
        assert proc.wait(timeout=5) == 0
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait(timeout=5)


def test_process_watchdog_ignores_closed_or_data_fifo_without_explicit_sentinel(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    ok_script = tmp_path / "ok_sleep.py"
    ok_script.write_text(
        "from rewindpy._orig import orig_sleep\norig_sleep(0.2)\n",
        encoding="utf-8",
    )
    cfg_path = _write_json(
        tmp_path / "ok_cfg.json",
        _base_cfg(tmp_path / "ok_run", str(ok_script), project_root=tmp_path, targetKind="script"),
    )

    # 1. Closed stdin pipe WITHOUT REWIND_PARENT_PID or REWIND_STDIN_SENTINEL=1 must NOT exit 137
    env_no_sentinel = {
        k: v
        for k, v in os.environ.items()
        if k not in ("REWIND_PARENT_PID", "REWIND_STDIN_SENTINEL")
    }
    env_no_sentinel["REWIND_CONFIG"] = str(cfg_path)
    p1 = subprocess.Popen(
        [sys.executable, "-m", "rewindpy.worker"],
        cwd=str(_PROJECT_ROOT),
        env=env_no_sentinel,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    assert p1.stdin is not None
    p1.stdin.close()
    assert p1.wait(timeout=10) == 0

    # 2. Data-carrying stdin pipe (even with REWIND_PARENT_PID set, without REWIND_STDIN_SENTINEL=1) must NOT exit 137
    env_with_ppid = dict(env_no_sentinel)
    env_with_ppid["REWIND_PARENT_PID"] = str(os.getpid())
    env_with_ppid["REWIND_CONFIG"] = str(
        _write_json(
            tmp_path / "ok_cfg2.json",
            _base_cfg(tmp_path / "ok_run2", str(ok_script), project_root=tmp_path, targetKind="script"),
        )
    )
    p2 = subprocess.Popen(
        [sys.executable, "-m", "rewindpy.worker"],
        cwd=str(_PROJECT_ROOT),
        env=env_with_ppid,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    assert p2.stdin is not None
    p2.stdin.write("shell data\n")
    p2.stdin.flush()
    p2.stdin.close()
    assert p2.wait(timeout=10) == 0

    # 3. Direct ProcessWatchdog._is_stdin_eof handles non-empty bytes safely when not explicit sentinel
    r_fd, w_fd = os.pipe()
    try:
        os.write(w_fd, b"hello")
        monkeypatch.delenv("REWIND_STDIN_SENTINEL", raising=False)
        pw = ProcessWatchdog(parent_pids=(), wall_timeout_ms=0, watch_stdin=False)
        try:
            pw._stdin_fd = r_fd
            pw._explicit_stdin_sentinel = False
            assert pw._is_stdin_eof() is False
            # Non-empty bytes disable stdin watching rather than arming future EOF kill
            assert pw._stdin_fd is None
        finally:
            pw.stop()
    finally:
        os.close(r_fd)
        os.close(w_fd)

    # 4. should_watch_stdin_eof unit checks
    monkeypatch.setenv("REWIND_STDIN_SENTINEL", "0")
    assert should_watch_stdin_eof(default_piped=True) is False


def test_turbo_deep_prefix_speedup_and_bit_identical_event_hash(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    target_file = tmp_path / "deep_bench_mod.py"
    target_file.write_text(
        "\n".join(
            [
                "import threading",
                "",
                "def run_workload():",
                "    lock_a = threading.Lock()",
                "    lock_b = threading.Lock()",
                "    state = {'count': 0, 'by_tid': {0: [], 1: [], 2: []}}",
                "    def worker(wid):",
                "        for i in range(100):",
                "            with lock_a:",
                "                with lock_b:",
                "                    state['count'] += 1",
                "                    state[f'k{i % 24}'] = i",
                "                    state['by_tid'][wid].append(i)",
                "    ts = [threading.Thread(target=worker, args=(wid,)) for wid in range(3)]",
                "    for t in ts:",
                "        t.start()",
                "    for t in ts:",
                "        t.join()",
                "    assert state['count'] == 300",
                "    assert sum(len(v) for v in state['by_tid'].values()) == 300",
                "",
            ]
        ),
        encoding="utf-8",
    )
    import importlib.util

    spec = importlib.util.spec_from_file_location("_deep_bench_mod_test", str(target_file))
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    run_workload = mod.run_workload

    was_patched = is_patched()
    try:
        parent_dir = tmp_path / "bench_parent"
        with RewindSession(
            run_dir=parent_dir,
            mode="run",
            strategy="pct",
            seed=17,
            project_root=tmp_path,
            include_paths=[target_file],
            detect_races=True,
            detect_lock_cycles=True,
            detect_check_then_act=True,
        ) as sess_p:
            run_workload()
        parent_res = sess_p.result
        assert parent_res is not None
        assert parent_res.status == "pass"
        assert parent_res.steps >= 800

        k = parent_res.steps - 40

        # Replay: none (0) vs turbo (k)
        replay_none_dir = tmp_path / "bench_replay_none"
        t0 = time.perf_counter()
        with RewindSession(
            run_dir=replay_none_dir,
            mode="replay",
            strategy="pct",
            seed=17,
            parent_schedule_path=parent_dir / "schedule.bin",
            parent_events_path=parent_dir / "events.jsonl",
            project_root=tmp_path,
            include_paths=[target_file],
            detect_races=True,
            detect_lock_cycles=True,
            detect_check_then_act=True,
            turbo_prefix_until_step=0,
        ) as sess_rn:
            run_workload()
        none_replay_s = time.perf_counter() - t0

        replay_turbo_dir = tmp_path / "bench_replay_turbo"
        t0 = time.perf_counter()
        with RewindSession(
            run_dir=replay_turbo_dir,
            mode="replay",
            strategy="pct",
            seed=17,
            parent_schedule_path=parent_dir / "schedule.bin",
            parent_events_path=parent_dir / "events.jsonl",
            project_root=tmp_path,
            include_paths=[target_file],
            detect_races=True,
            detect_lock_cycles=True,
            detect_check_then_act=True,
            turbo_prefix_until_step=k,
        ) as sess_rt:
            run_workload()
        turbo_replay_s = time.perf_counter() - t0

        # Fork: none (0) vs turbo (k)
        fork_none_dir = tmp_path / "bench_fork_none"
        t0 = time.perf_counter()
        with RewindSession(
            run_dir=fork_none_dir,
            mode="fork",
            strategy="pct",
            seed=77,
            fork_from_step=k,
            parent_schedule_path=parent_dir / "schedule.bin",
            parent_events_path=parent_dir / "events.jsonl",
            project_root=tmp_path,
            include_paths=[target_file],
            detect_races=True,
            detect_lock_cycles=True,
            detect_check_then_act=True,
            turbo_prefix_until_step=0,
        ) as sess_fn:
            run_workload()
        none_fork_s = time.perf_counter() - t0

        fork_turbo_dir = tmp_path / "bench_fork_turbo"
        t0 = time.perf_counter()
        with RewindSession(
            run_dir=fork_turbo_dir,
            mode="fork",
            strategy="pct",
            seed=77,
            fork_from_step=k,
            parent_schedule_path=parent_dir / "schedule.bin",
            parent_events_path=parent_dir / "events.jsonl",
            project_root=tmp_path,
            include_paths=[target_file],
            detect_races=True,
            detect_lock_cycles=True,
            detect_check_then_act=True,
            turbo_prefix_until_step=k,
        ) as sess_ft:
            run_workload()
        turbo_fork_s = time.perf_counter() - t0

        assert sess_rn.result is not None and sess_rt.result is not None
        assert sess_rt.result.status == "pass"
        assert sess_rt.result.event_hash == sess_rn.result.event_hash == parent_res.event_hash
        assert sess_rt.result.event_count == sess_rn.result.event_count == parent_res.event_count
        assert (replay_turbo_dir / "schedule.bin").read_bytes() == (replay_none_dir / "schedule.bin").read_bytes()
        assert (replay_turbo_dir / "events.jsonl").read_bytes() == (replay_none_dir / "events.jsonl").read_bytes()

        assert sess_fn.result is not None and sess_ft.result is not None
        assert sess_ft.result.status == "pass"
        assert sess_ft.result.event_hash == sess_fn.result.event_hash
        assert sess_ft.result.event_count == sess_fn.result.event_count
        assert (fork_turbo_dir / "schedule.bin").read_bytes() == (fork_none_dir / "schedule.bin").read_bytes()
        assert (fork_turbo_dir / "events.jsonl").read_bytes() == (fork_none_dir / "events.jsonl").read_bytes()

        print(
            f"[turbo-deep-bench] steps={parent_res.steps} prefix={k} "
            f"replay: none={none_replay_s:.4f}s turbo={turbo_replay_s:.4f}s ({none_replay_s / turbo_replay_s:.2f}x); "
            f"fork: none={none_fork_s:.4f}s turbo={turbo_fork_s:.4f}s ({none_fork_s / turbo_fork_s:.2f}x)"
        )
        assert turbo_replay_s < none_replay_s
        assert turbo_fork_s < none_fork_s
    finally:
        if not was_patched and is_patched():
            uninstall_patches()


def test_turbo_replays_prefix_diag_events_for_bit_identical_fork_and_replay(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")

    target_file = tmp_path / "diag_prefix_mod.py"
    target_file.write_text(
        "\n".join(
            [
                "import threading",
                "",
                "def run_diag_workload():",
                "    lock1 = threading.Lock()",
                "    lock2 = threading.Lock()",
                "    box = {'head': 0, 'tail': 0}",
                "    gate = threading.Event()",
                "    def w1():",
                "        with lock1:",
                "            with lock2:",
                "                box['head'] += 1",
                "        box['tail'] = 1",
                "        gate.set()",
                "        for i in range(6):",
                "            with lock1:",
                "                box['head'] += 1",
                "    def w2():",
                "        gate.wait()",
                "        with lock2:",
                "            with lock1:",
                "                box['head'] += 1",
                "        box['tail'] = 2",
                "        for i in range(6):",
                "            with lock2:",
                "                box['head'] += 1",
                "    t1 = threading.Thread(target=w1)",
                "    t2 = threading.Thread(target=w2)",
                "    t1.start()",
                "    t2.start()",
                "    t1.join()",
                "    t2.join()",
                "",
            ]
        ),
        encoding="utf-8",
    )
    import importlib.util

    spec = importlib.util.spec_from_file_location("_diag_prefix_mod", str(target_file))
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    run_diag_workload = mod.run_diag_workload

    was_patched = is_patched()
    try:
        # Find a seed that triggers diag.data_race (and/or diag.lock_cycle) and has a branch point right after it
        parent_dir = tmp_path / "diag_parent"
        parent_res = None
        parent_events: list[dict[str, Any]] = []
        bp_data: dict[str, Any] = {}
        k: int | None = None
        alt_tid: int | None = None
        chosen_seed = 0

        for cand_seed in range(10):
            cand_dir = tmp_path / f"diag_parent_{cand_seed}"
            with RewindSession(
                run_dir=cand_dir,
                mode="run",
                strategy="pct",
                seed=cand_seed,
                project_root=tmp_path,
                include_paths=[target_file],
                detect_races=True,
                detect_lock_cycles=True,
                detect_check_then_act=True,
                record_branch_points=True,
            ) as sp:
                run_diag_workload()
            assert sp.result is not None and sp.result.status == "pass"
            evs = [
                json.loads(ln)
                for ln in (cand_dir / "events.jsonl").read_text(encoding="utf-8").splitlines()
                if ln.strip()
            ]
            diag_steps = [ev["step"] for ev in evs if str(ev.get("op", "")).startswith("diag.")]
            bps = json.loads((cand_dir / "branch_points.json").read_text(encoding="utf-8"))["branchPoints"]
            # Pick the last diag event at step D where step D + 1 (K = D + 1, so diag is at K - 1) is a branch point
            bp_by_step = {int(bp["step"]): bp for bp in bps}
            for d_step in reversed(diag_steps):
                if (d_step + 1) in bp_by_step and bp_by_step[d_step + 1]["alternatives"]:
                    k = d_step + 1
                    alt_tid = int(bp_by_step[d_step + 1]["alternatives"][0])
                    parent_dir = cand_dir
                    parent_res = sp.result
                    parent_events = evs
                    chosen_seed = cand_seed
                    break
            if k is not None:
                break

        assert k is not None and alt_tid is not None and parent_res is not None
        assert any(ev["step"] == k - 1 and str(ev["op"]).startswith("diag.") for ev in parent_events)

        # 1. Replay: turbo=K vs turbo=0 must be 100% bit-identical
        rep_none = tmp_path / "diag_rep_none"
        with RewindSession(
            run_dir=rep_none,
            mode="replay",
            strategy="pct",
            seed=chosen_seed,
            parent_schedule_path=parent_dir / "schedule.bin",
            parent_events_path=parent_dir / "events.jsonl",
            project_root=tmp_path,
            include_paths=[target_file],
            detect_races=True,
            detect_lock_cycles=True,
            detect_check_then_act=True,
            turbo_prefix_until_step=0,
        ) as srn:
            run_diag_workload()

        rep_turbo = tmp_path / "diag_rep_turbo"
        with RewindSession(
            run_dir=rep_turbo,
            mode="replay",
            strategy="pct",
            seed=chosen_seed,
            parent_schedule_path=parent_dir / "schedule.bin",
            parent_events_path=parent_dir / "events.jsonl",
            project_root=tmp_path,
            include_paths=[target_file],
            detect_races=True,
            detect_lock_cycles=True,
            detect_check_then_act=True,
            turbo_prefix_until_step=k,
        ) as srt:
            run_diag_workload()

        assert srn.result is not None and srt.result is not None
        assert srt.result.status == "pass"
        assert srt.result.event_hash == srn.result.event_hash == parent_res.event_hash
        assert (rep_turbo / "events.jsonl").read_bytes() == (rep_none / "events.jsonl").read_bytes()
        assert (rep_turbo / "schedule.bin").read_bytes() == (rep_none / "schedule.bin").read_bytes()

        # 2. Fork at step K with turbo_prefix_until_step=K vs 0
        fk_none = tmp_path / "diag_fork_none"
        with RewindSession(
            run_dir=fk_none,
            mode="fork",
            strategy="pct",
            seed=42,
            fork_from_step=k,
            parent_schedule_path=parent_dir / "schedule.bin",
            parent_events_path=parent_dir / "events.jsonl",
            project_root=tmp_path,
            include_paths=[target_file],
            detect_races=True,
            detect_lock_cycles=True,
            detect_check_then_act=True,
            turbo_prefix_until_step=0,
        ) as sfn:
            run_diag_workload()

        fk_turbo = tmp_path / "diag_fork_turbo"
        with RewindSession(
            run_dir=fk_turbo,
            mode="fork",
            strategy="pct",
            seed=42,
            fork_from_step=k,
            parent_schedule_path=parent_dir / "schedule.bin",
            parent_events_path=parent_dir / "events.jsonl",
            project_root=tmp_path,
            include_paths=[target_file],
            detect_races=True,
            detect_lock_cycles=True,
            detect_check_then_act=True,
            turbo_prefix_until_step=k,
        ) as sft:
            run_diag_workload()

        assert sfn.result is not None and sft.result is not None
        assert sft.result.status == "pass"
        assert sft.result.event_hash == sfn.result.event_hash
        assert (fk_turbo / "events.jsonl").read_bytes() == (fk_none / "events.jsonl").read_bytes()
        assert (fk_turbo / "schedule.bin").read_bytes() == (fk_none / "schedule.bin").read_bytes()

        # 3. Counterfactual forced_step=K with turbo_prefix_until_step=K - 1 (exact prove pattern)
        cf_none = tmp_path / "diag_cf_none"
        with RewindSession(
            run_dir=cf_none,
            mode="fork",
            strategy="pct",
            seed=42,
            fork_from_step=k,
            forced_step=k,
            forced_tid=alt_tid,
            parent_schedule_path=parent_dir / "schedule.bin",
            parent_events_path=parent_dir / "events.jsonl",
            project_root=tmp_path,
            include_paths=[target_file],
            detect_races=True,
            detect_lock_cycles=True,
            detect_check_then_act=True,
            turbo_prefix_until_step=0,
        ) as scn:
            run_diag_workload()

        cf_turbo = tmp_path / "diag_cf_turbo"
        with RewindSession(
            run_dir=cf_turbo,
            mode="fork",
            strategy="pct",
            seed=42,
            fork_from_step=k,
            forced_step=k,
            forced_tid=alt_tid,
            parent_schedule_path=parent_dir / "schedule.bin",
            parent_events_path=parent_dir / "events.jsonl",
            project_root=tmp_path,
            include_paths=[target_file],
            detect_races=True,
            detect_lock_cycles=True,
            detect_check_then_act=True,
            turbo_prefix_until_step=k - 1,
        ) as sct:
            run_diag_workload()

        assert scn.result is not None and sct.result is not None
        assert sct.result.status == "pass"
        assert scn.result.status == "pass"
        cf_none_evs = [
            json.loads(ln)
            for ln in (cf_none / "events.jsonl").read_text(encoding="utf-8").splitlines()
            if ln.strip()
        ]
        cf_turbo_evs = [
            json.loads(ln)
            for ln in (cf_turbo / "events.jsonl").read_text(encoding="utf-8").splitlines()
            if ln.strip()
        ]
        assert [e for e in cf_turbo_evs if e["step"] <= k - 1] == [
            e for e in cf_none_evs if e["step"] <= k - 1
        ]
    finally:
        if not was_patched and is_patched():
            uninstall_patches()
