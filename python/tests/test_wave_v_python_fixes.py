"""Regression tests for Wave V Carbon audit fixes V-PY-01 through V-PY-07."""

from __future__ import annotations

import asyncio
import datetime as _dt_mod
import io
import json
import os
import select
import subprocess
import sys
import textwrap
import threading
import time
import types
from pathlib import Path
from typing import Any

import pytest

from rewindpy import _orig, fork_server, patch, protocol, runtime, worker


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


def _serve_fork_rpc(
    proj_root: Path, requests: list[dict[str, Any]], *, allow_fork: bool = True
) -> list[dict[str, Any]]:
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


def _session(run_dir: Path, **kwargs: Any) -> runtime.RewindSession:
    opts: dict[str, Any] = {
        "mode": "run",
        "strategy": "pct",
        "seed": 1,
        "include_paths": [Path(__file__).parent],
        "project_root": Path(__file__).parent,
        "unmanaged_block_ms": 0,
    }
    opts.update(kwargs)
    return runtime.RewindSession(run_dir=run_dir, **opts)


# ---------------------------------------------------------------------------
# V-PY-01: Virtual timeouts replay their own schedules cleanly
# ---------------------------------------------------------------------------


def test_v_py_01_virtual_timeout_replays_cleanly_without_divergence(tmp_path: Path) -> None:
    def single_sleep_timeout() -> None:
        time.sleep(5.0)

    orig_dir = tmp_path / "vt_single_orig"
    orig = _session(orig_dir, timeout_virtual_ns=1_000_000_000).run(single_sleep_timeout)
    assert orig.status == "timeout", orig
    assert orig.failure is not None
    assert orig.failure.kind == "timeout"
    assert orig.steps == 1

    _hdr, orig_decisions = protocol.read_schedule_bin(orig_dir / "schedule.bin")
    assert len(orig_decisions) == 1
    assert orig_decisions[0].decision_kind == protocol.DECISION_CLOCK_JUMP
    assert orig_decisions[0].clock_advance_ns == 5_000_000_000

    rep_dir = tmp_path / "vt_single_replay"
    rep = _session(
        rep_dir,
        mode="replay",
        timeout_virtual_ns=1_000_000_000,
        parent_schedule_path=orig_dir / "schedule.bin",
        parent_events_path=orig_dir / "events.jsonl",
    ).run(single_sleep_timeout)
    assert rep.status == "timeout", rep.failure
    assert rep.failure is not None
    assert rep.failure.kind == "timeout"
    assert rep.steps == orig.steps
    assert rep.event_hash == orig.event_hash
    assert (rep_dir / "schedule.bin").read_bytes() == (orig_dir / "schedule.bin").read_bytes()

    # Multi-thread timed wait exceeding timeout_virtual_ns after sync steps also replays cleanly.
    def multi_thread_timeout() -> None:
        ev = threading.Event()
        lk = threading.Lock()

        def worker() -> None:
            with lk:
                pass
            ev.wait(timeout=5.0)

        t = threading.Thread(target=worker)
        t.start()
        with lk:
            pass
        ev.wait(timeout=4.0)
        t.join()

    mt_orig_dir = tmp_path / "vt_mt_orig"
    mt_orig = _session(mt_orig_dir, seed=3, timeout_virtual_ns=1_000_000_000).run(multi_thread_timeout)
    assert mt_orig.status == "timeout", mt_orig

    mt_rep_dir = tmp_path / "vt_mt_replay"
    mt_rep = _session(
        mt_rep_dir,
        mode="replay",
        seed=3,
        timeout_virtual_ns=1_000_000_000,
        parent_schedule_path=mt_orig_dir / "schedule.bin",
        parent_events_path=mt_orig_dir / "events.jsonl",
    ).run(multi_thread_timeout)
    assert mt_rep.status == "timeout", mt_rep.failure
    assert mt_rep.failure is not None
    assert mt_rep.failure.kind == "timeout"
    assert mt_rep.steps == mt_orig.steps
    assert mt_rep.event_hash == mt_orig.event_hash
    assert (mt_rep_dir / "schedule.bin").read_bytes() == (mt_orig_dir / "schedule.bin").read_bytes()


# ---------------------------------------------------------------------------
# V-PY-02: Replay detects reversed asyncio callback / timer execution
# ---------------------------------------------------------------------------


def test_v_py_02_replay_detects_reversed_asyncio_callbacks_and_call_at(tmp_path: Path) -> None:
    def _make_call_at_prog(
        delay_a: float, delay_b: float, label_a: str = "A", label_b: str = "B"
    ) -> tuple[Any, list[str]]:
        out: list[str] = []

        def _prog() -> None:
            out.clear()

            async def _main() -> None:
                loop = asyncio.get_running_loop()
                now = loop.time()
                loop.call_at(now + delay_a, out.append, label_a)
                loop.call_at(now + delay_b, out.append, label_b)
                await asyncio.sleep(0.03)

            asyncio.run(_main())

        return _prog, out

    prog_fwd, out_fwd = _make_call_at_prog(0.01, 0.02, "A", "B")
    rec_dir = tmp_path / "call_at_rec"
    rec = _session(rec_dir, seed=1).run(prog_fwd)
    assert rec.status == "pass", rec.failure
    assert out_fwd == ["A", "B"]

    # Exact replay passes with matching event hash.
    exact = _session(
        tmp_path / "call_at_exact",
        mode="replay",
        seed=1,
        parent_schedule_path=rec_dir / "schedule.bin",
        parent_events_path=rec_dir / "events.jsonl",
    ).run(prog_fwd)
    assert exact.status == "pass", exact.failure
    assert exact.event_hash == rec.event_hash

    # Reversed call_at deadlines (0.02 then 0.01) must diverge on replay.
    prog_rev_delays, _ = _make_call_at_prog(0.02, 0.01, "A", "B")
    div_delays = _session(
        tmp_path / "call_at_rev_delays",
        mode="replay",
        seed=1,
        parent_schedule_path=rec_dir / "schedule.bin",
        parent_events_path=rec_dir / "events.jsonl",
    ).run(prog_rev_delays)
    assert div_delays.status == "divergence", div_delays
    assert div_delays.failure is not None
    assert div_delays.failure.kind == "divergence"

    # Same call_at deadlines with reversed callback labels/execution order must diverge on replay.
    prog_rev_cbs, _ = _make_call_at_prog(0.01, 0.02, "B", "A")
    div_cbs = _session(
        tmp_path / "call_at_rev_cbs",
        mode="replay",
        seed=1,
        parent_schedule_path=rec_dir / "schedule.bin",
        parent_events_path=rec_dir / "events.jsonl",
    ).run(prog_rev_cbs)
    assert div_cbs.status == "divergence", div_cbs
    assert div_cbs.failure is not None
    assert div_cbs.failure.kind == "divergence"

    # Reversed call_soon callback execution must also diverge on replay.
    def _make_call_soon_prog(labels: tuple[str, str]) -> Any:
        def _prog() -> None:
            async def _main() -> None:
                loop = asyncio.get_running_loop()
                seen: list[str] = []
                loop.call_soon(seen.append, labels[0])
                loop.call_soon(seen.append, labels[1])
                await asyncio.sleep(0)

            asyncio.run(_main())

        return _prog

    soon_rec_dir = tmp_path / "soon_rec"
    soon_rec = _session(soon_rec_dir, seed=0).run(_make_call_soon_prog(("X", "Y")))
    assert soon_rec.status == "pass", soon_rec.failure

    soon_div = _session(
        tmp_path / "soon_div",
        mode="replay",
        seed=0,
        parent_schedule_path=soon_rec_dir / "schedule.bin",
        parent_events_path=soon_rec_dir / "events.jsonl",
    ).run(_make_call_soon_prog(("Y", "X")))
    assert soon_div.status == "divergence", soon_div
    assert soon_div.failure is not None
    assert soon_div.failure.kind == "divergence"

    # Equal-deadline call_at timers shuffled under seed > 0 must replay when identical and diverge if reversed.
    def _make_tie_prog(labels: tuple[str, str, str]) -> tuple[Any, list[str]]:
        out: list[str] = []

        def _prog() -> None:
            out.clear()

            def _body(loop: asyncio.AbstractEventLoop) -> None:
                t = loop.time() + 0.01
                for lbl in labels:
                    loop.call_at(t, out.append, lbl)
                loop.call_at(t + 0.001, loop.stop)
                loop.run_forever()

            loop = asyncio.new_event_loop()
            try:
                _body(loop)
            finally:
                loop.close()

        return _prog, out

    tie_prog, tie_out = _make_tie_prog(("A", "B", "C"))
    tie_dir = tmp_path / "tie_rec"
    tie_res = _session(tie_dir, seed=5).run(tie_prog)
    assert tie_res.status == "pass", tie_res.failure
    recorded_order = list(tie_out)
    assert sorted(recorded_order) == ["A", "B", "C"]

    tie_rep = _session(
        tmp_path / "tie_rep",
        mode="replay",
        seed=5,
        parent_schedule_path=tie_dir / "schedule.bin",
        parent_events_path=tie_dir / "events.jsonl",
    ).run(tie_prog)
    assert tie_rep.status == "pass", tie_rep.failure
    assert tie_rep.event_hash == tie_res.event_hash

    rev_tie_prog, _ = _make_tie_prog(("C", "B", "A"))
    tie_div = _session(
        tmp_path / "tie_div",
        mode="replay",
        seed=5,
        parent_schedule_path=tie_dir / "schedule.bin",
        parent_events_path=tie_dir / "events.jsonl",
    ).run(rev_tie_prog)
    assert tie_div.status == "divergence", tie_div

    # Reversed lambda callbacks on call_at and reversed call_later callbacks must also diverge.
    def _make_lambda_call_at(rev: bool) -> Any:
        def _prog() -> None:
            async def _main() -> None:
                loop = asyncio.get_running_loop()
                now = loop.time()
                box: list[str] = []
                if not rev:
                    loop.call_at(now + 0.01, lambda: box.append("first"))
                    loop.call_at(now + 0.02, lambda: box.append("second"))
                else:
                    loop.call_at(now + 0.01, lambda: box.append("second"))
                    loop.call_at(now + 0.02, lambda: box.append("first"))
                await asyncio.sleep(0.03)

            asyncio.run(_main())

        return _prog

    lam_dir = tmp_path / "lam_rec"
    lam_res = _session(lam_dir, seed=0).run(_make_lambda_call_at(False))
    assert lam_res.status == "pass", lam_res.failure
    lam_div = _session(
        tmp_path / "lam_div",
        mode="replay",
        seed=0,
        parent_schedule_path=lam_dir / "schedule.bin",
        parent_events_path=lam_dir / "events.jsonl",
    ).run(_make_lambda_call_at(True))
    assert lam_div.status == "divergence", lam_div


# ---------------------------------------------------------------------------
# V-PY-03: Deadlock does not mask replay divergence
# ---------------------------------------------------------------------------


def test_v_py_03_deadlock_does_not_mask_replay_divergence(tmp_path: Path) -> None:
    def timed_parent() -> None:
        lk = threading.Lock()
        with lk:
            pass
        time.sleep(0.05)

    parent_dir = tmp_path / "parent_timed"
    parent_res = _session(parent_dir, seed=1).run(timed_parent)
    assert parent_res.status == "pass", parent_res.failure
    _hdr, decisions = protocol.read_schedule_bin(parent_dir / "schedule.bin")
    assert any(d.decision_kind == protocol.DECISION_CLOCK_JUMP for d in decisions)

    def deadlocking_variant() -> None:
        lk = threading.Lock()
        with lk:
            pass
        ev = threading.Event()
        ev.wait()

    # With events.jsonl present: unconsumed clock-jump decision -> divergence, NOT deadlock.
    div_full = _session(
        tmp_path / "div_full",
        mode="replay",
        seed=1,
        parent_schedule_path=parent_dir / "schedule.bin",
        parent_events_path=parent_dir / "events.jsonl",
    ).run(deadlocking_variant)
    assert div_full.status == "divergence", div_full
    assert div_full.failure is not None
    assert div_full.failure.kind == "divergence"

    # Schedule-only replay (no sibling events.jsonl) must ALSO report divergence rather than deadlock.
    sched_only_dir = tmp_path / "sched_only"
    sched_only_dir.mkdir()
    (sched_only_dir / "schedule.bin").write_bytes((parent_dir / "schedule.bin").read_bytes())
    div_sched_only = _session(
        tmp_path / "div_sched_only",
        mode="replay",
        seed=1,
        parent_schedule_path=sched_only_dir / "schedule.bin",
    ).run(deadlocking_variant)
    assert div_sched_only.status == "divergence", div_sched_only
    assert div_sched_only.failure is not None
    assert div_sched_only.failure.kind == "divergence"

    # Deadlock occurring AFTER all recorded decisions (parent finished cleanly) still diverges via validator.
    def short_parent() -> None:
        lk = threading.Lock()
        with lk:
            pass

    short_dir = tmp_path / "short_parent"
    short_res = _session(short_dir, seed=1).run(short_parent)
    assert short_res.status == "pass"

    div_after_end = _session(
        tmp_path / "div_after_end",
        mode="replay",
        seed=1,
        parent_schedule_path=short_dir / "schedule.bin",
        parent_events_path=short_dir / "events.jsonl",
    ).run(deadlocking_variant)
    assert div_after_end.status == "divergence", div_after_end

    # Genuine deadlock replay still reproduces deadlock.
    def real_deadlock() -> None:
        a = threading.Lock()
        b = threading.Lock()
        ready = threading.Barrier(2)

        def w1() -> None:
            with a:
                ready.wait()
                with b:
                    pass

        def w2() -> None:
            with b:
                ready.wait()
                with a:
                    pass

        t1 = threading.Thread(target=w1)
        t2 = threading.Thread(target=w2)
        t1.start()
        t2.start()
        t1.join()
        t2.join()

    dl_orig_dir = tmp_path / "dl_orig"
    dl_orig = _session(dl_orig_dir, seed=2).run(real_deadlock)
    assert dl_orig.status == "deadlock", dl_orig

    dl_rep = _session(
        tmp_path / "dl_rep",
        mode="replay",
        seed=2,
        parent_schedule_path=dl_orig_dir / "schedule.bin",
        parent_events_path=dl_orig_dir / "events.jsonl",
    ).run(real_deadlock)
    assert dl_rep.status == "deadlock", dl_rep

    # Fork inside prefix (before fork_from_step) hitting deadlock must report divergence, not deadlock.
    div_fork_prefix = _session(
        tmp_path / "div_fork_prefix",
        mode="fork",
        fork_from_step=len(decisions),
        seed=4,
        parent_schedule_path=parent_dir / "schedule.bin",
        parent_events_path=parent_dir / "events.jsonl",
    ).run(deadlocking_variant)
    assert div_fork_prefix.status == "divergence", div_fork_prefix


# ---------------------------------------------------------------------------
# V-PY-04: Checkpoint fallback never reuses stale base_cfg.run_dir/schedule.bin
# ---------------------------------------------------------------------------


def test_v_py_04_checkpoint_fallback_ignores_stale_base_schedule(tmp_path: Path) -> None:
    target_a = _write_file(
        tmp_path,
        "test_target_a.py",
        """
        import threading

        def test_alpha():
            lk = threading.Lock()
            for _ in range(4):
                with lk:
                    pass
        """,
    )
    target_b = _write_file(
        tmp_path,
        "test_target_b.py",
        """
        import threading

        def test_beta():
            sem = threading.Semaphore(1)
            for _ in range(5):
                with sem:
                    pass
        """,
    )

    base_dir = tmp_path / "shared_base"
    cfg_a = {
        "runId": "req-a",
        "runDir": str(base_dir),
        "mode": "run",
        "strategy": "pct",
        "seed": 1,
        "target": f"{target_a}::test_alpha",
        "targetKind": "pytest",
        "projectRoot": str(tmp_path),
        "unmanagedBlockMs": 0,
    }
    cfg_b = {
        "runId": "req-b",
        "runDir": str(base_dir),
        "mode": "run",
        "strategy": "pct",
        "seed": 1,
        "target": f"{target_b}::test_beta",
        "targetKind": "pytest",
        "projectRoot": str(tmp_path),
        "unmanagedBlockMs": 0,
    }

    p1_dir = tmp_path / "probe_b_1"
    p2_dir = tmp_path / "probe_b_2"
    resp_a, resp_b = _serve_fork_rpc(
        tmp_path,
        [
            {"op": "run", "config": cfg_a},
            {
                "op": "fork_at_step",
                "config": cfg_b,
                "checkpointStep": 2,
                "probes": [
                    {"seed": 1, "runDir": str(p1_dir)},
                    {"seed": 2, "runDir": str(p2_dir)},
                ],
            },
        ],
        allow_fork=False,
    )
    assert resp_a["status"] == "pass", resp_a
    assert resp_b["ok"] is True
    assert resp_b["usedMidExecFork"] is False
    assert [p["status"] for p in resp_b["probes"]] == ["pass", "pass"], resp_b

    base_events = (base_dir / "events.jsonl").read_text(encoding="utf-8")
    assert "test_target_b.py::test_beta" in base_events
    assert "test_target_a.py::test_alpha" not in base_events
    assert "sem.acquire" in base_events

    # Even if base_dir contains corrupt/stale schedule.bin + schedule_meta.json, fallback ignores them.
    stale_base = tmp_path / "corrupt_stale_base"
    stale_base.mkdir(parents=True, exist_ok=True)
    (stale_base / "schedule.bin").write_bytes(b"STALE_INVALID_SCHEDULE")
    (stale_base / "events.jsonl").write_text("{corrupt stale events\n", encoding="utf-8")
    (stale_base / "schedule_meta.json").write_text("{corrupt meta\n", encoding="utf-8")
    cfg_b_stale = dict(cfg_b)
    cfg_b_stale["runId"] = "req-b-stale"
    cfg_b_stale["runDir"] = str(stale_base)
    (resp_stale,) = _serve_fork_rpc(
        tmp_path,
        [
            {
                "op": "fork_at_step",
                "config": cfg_b_stale,
                "checkpointStep": 2,
                "probes": [
                    {"seed": 1, "runDir": str(tmp_path / "stale_p1")},
                    {"seed": 2, "runDir": str(tmp_path / "stale_p2")},
                ],
            }
        ],
        allow_fork=False,
    )
    assert resp_stale["ok"] is True
    assert resp_stale["usedMidExecFork"] is False
    assert [p["status"] for p in resp_stale["probes"]] == ["pass", "pass"], resp_stale

    # Explicit parentSchedulePath still takes precedence when provided.
    explicit_probe_dir = tmp_path / "probe_explicit"
    cfg_explicit = dict(cfg_a)
    cfg_explicit["runDir"] = str(tmp_path / "explicit_unused_base")
    cfg_explicit["parentSchedulePath"] = str(p1_dir / "schedule.bin")
    cfg_explicit["parentEventsPath"] = str(p1_dir / "events.jsonl")
    # Different target against explicit p1_dir schedule -> must diverge (confirming explicit path was used).
    (resp_explicit,) = _serve_fork_rpc(
        tmp_path,
        [
            {
                "op": "fork_at_step",
                "config": cfg_explicit,
                "checkpointStep": 2,
                "probes": [{"seed": 1, "runDir": str(explicit_probe_dir)}],
            }
        ],
        allow_fork=False,
    )
    assert resp_explicit["probes"][0]["status"] == "divergence", resp_explicit


# ---------------------------------------------------------------------------
# V-PY-05: Marker-only pytest fixtures use cooperative patches on ALL seeds
# ---------------------------------------------------------------------------


def test_v_py_05_marker_only_pytest_fixtures_cooperative_across_seeds(tmp_path: Path) -> None:
    log_path = tmp_path / "fixture_log.json"
    _write_file(
        tmp_path,
        "test_marker_fixtures.py",
        f"""
        import json
        import queue
        import threading
        from threading import Event as FromEvent
        import pytest

        LOG_PATH = {str(log_path)!r}
        OBSERVED = []

        @pytest.fixture
        def sync_bundle():
            return {{
                "event": threading.Event(),
                "from_event": FromEvent(),
                "lock": threading.Lock(),
                "cond": threading.Condition(),
                "sem": threading.Semaphore(1),
                "queue": queue.Queue(),
            }}

        def test_01_unmarked_before():
            assert type(threading.Event()).__name__ != "RewindEvent"
            assert type(FromEvent()).__name__ != "RewindEvent"

        @pytest.mark.rewind(seeds=3, check_state_leak=True)
        def test_02_marked_with_fixtures(sync_bundle):
            types_seen = {{k: type(v).__name__ for k, v in sync_bundle.items()}}
            OBSERVED.append(types_seen)
            assert types_seen == {{
                "event": "RewindEvent",
                "from_event": "RewindEvent",
                "lock": "RewindLock",
                "cond": "RewindCondition",
                "sem": "RewindSemaphore",
                "queue": "RewindQueue",
            }}, f"Non-cooperative fixture on seed: {{types_seen}}"
            # Cooperative virtual timeout inside fixture event (would take 5s/seed if native!).
            assert sync_bundle["event"].wait(timeout=5.0) is False
            with sync_bundle["lock"]:
                sync_bundle["queue"].put("ok")
            assert sync_bundle["queue"].get(timeout=1.0) == "ok"

        def test_03_unmarked_after():
            assert type(threading.Event()).__name__ != "RewindEvent"
            assert type(FromEvent()).__name__ != "RewindEvent"
            with open(LOG_PATH, "w", encoding="utf-8") as fp:
                json.dump(OBSERVED, fp)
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
    assert wall_elapsed < 4.0, f"fixture wait leaked to wall time: {wall_elapsed:.2f}s"
    recorded = json.loads(log_path.read_text(encoding="utf-8"))
    assert len(recorded) == 3
    assert all(entry == recorded[0] for entry in recorded)


# ---------------------------------------------------------------------------
# V-PY-06: Pre-imported datetime / date aliases are rebound to virtual time
# ---------------------------------------------------------------------------


def test_v_py_06_preimported_datetime_aliases_virtualized(tmp_path: Path) -> None:
    rebind_map = patch._build_stdlib_rebind_map()
    assert id(_orig.orig_datetime) in rebind_map
    assert id(_orig.orig_date) in rebind_map
    assert rebind_map[id(_orig.orig_datetime)][0] is _orig.orig_datetime
    assert rebind_map[id(_orig.orig_date)][0] is _orig.orig_date

    alias_mod = types.ModuleType("_rewind_v_py_06_datetime_aliases")
    alias_mod.DT = _orig.orig_datetime  # type: ignore[attr-defined]
    alias_mod.D = _orig.orig_date  # type: ignore[attr-defined]
    alias_mod.orig_datetime = _orig.orig_datetime  # type: ignore[attr-defined]
    alias_mod.real_date = _orig.orig_date  # type: ignore[attr-defined]
    sys.modules[alias_mod.__name__] = alias_mod

    was_patched = patch.is_patched()
    try:
        if was_patched:
            patch.uninstall_patches()
        observed: dict[str, Any] = {}

        def _prog() -> None:
            dt_now_0 = alias_mod.DT.now(_dt_mod.timezone.utc)
            dt_utc_0 = alias_mod.DT.utcnow()
            dt_today_0 = alias_mod.DT.today()
            d_today_0 = alias_mod.D.today()
            time.sleep(10.0)
            dt_now_1 = alias_mod.DT.now(_dt_mod.timezone.utc)

            observed["dt_now_0"] = dt_now_0
            observed["dt_utc_0"] = dt_utc_0
            observed["dt_today_0"] = dt_today_0
            observed["d_today_0"] = d_today_0
            observed["dt_now_1"] = dt_now_1
            observed["is_inst_dt"] = isinstance(dt_now_0, alias_mod.DT)
            observed["is_inst_orig_dt"] = isinstance(dt_now_0, _orig.orig_datetime)
            observed["is_inst_d"] = isinstance(d_today_0, alias_mod.D)
            observed["orig_preserved"] = alias_mod.orig_datetime is _orig.orig_datetime
            observed["real_preserved"] = alias_mod.real_date is _orig.orig_date

        res = _session(tmp_path / "dt_alias", seed=1, clock_epoch_preset="y2038").run(_prog)
        assert res.status == "pass", res.failure
        assert observed["dt_now_0"].year == 2038
        assert observed["dt_utc_0"].year == 2038
        assert observed["dt_today_0"].year == 2038
        assert observed["d_today_0"].year == 2038
        assert (observed["dt_now_1"] - observed["dt_now_0"]).total_seconds() >= 10.0
        assert observed["is_inst_dt"] is True
        assert observed["is_inst_orig_dt"] is True
        assert observed["is_inst_d"] is True
        assert observed["orig_preserved"] is True
        assert observed["real_preserved"] is True

        # After uninstall_patches(): aliases must be restored cleanly.
        patch.uninstall_patches()
        assert alias_mod.DT is _orig.orig_datetime
        assert alias_mod.D is _orig.orig_date
    finally:
        patch.uninstall_patches()
        if was_patched:
            patch.install_patches()
        sys.modules.pop(alias_mod.__name__, None)

    # Also verify pre-imported datetime/date aliases inside a marker-only pytest subprocess.
    _write_file(
        tmp_path,
        "test_dt_alias_pytest.py",
        """
        from datetime import date as D, datetime as DT, timezone
        import time
        import pytest

        orig_datetime = DT
        real_date = D

        @pytest.mark.rewind(seeds=2, clock_epoch_preset="y2038")
        def test_preimported_dt_marker():
            assert orig_datetime.__name__ == "datetime"
            assert real_date.__name__ == "date"
            t0 = DT.now(timezone.utc)
            assert t0.year == 2038
            assert D.today().year == 2038
            time.sleep(5.0)
            t1 = DT.now(timezone.utc)
            assert (t1 - t0).total_seconds() >= 5.0

        def test_unmarked_restored():
            assert DT is orig_datetime
            assert D is real_date
        """,
    )
    proc = subprocess.run(
        [sys.executable, "-m", "pytest", "-p", "rewindpy.pytest_plugin", "-p", "no:cacheprovider", "-q"],
        cwd=str(tmp_path),
        env=_subprocess_env(),
        capture_output=True,
        text=True,
        timeout=20,
    )
    assert proc.returncode == 0, proc.stdout + proc.stderr


# ---------------------------------------------------------------------------
# V-PY-07: Monotonic clock offsets never erase elapsed virtual sleep / wait time
# ---------------------------------------------------------------------------


def test_v_py_07_monotonic_offset_does_not_erase_sleep_duration(tmp_path: Path) -> None:
    # 1. Pre-sleep monotonic polls (< threshold) must not absorb a short time.sleep(d).
    def short_sleep_after_polls() -> None:
        for _ in range(50):
            _ = time.monotonic()
        t0 = time.monotonic()
        time.sleep(0.00001)  # 10 us < 50 us accumulated offset
        t1 = time.monotonic()
        assert t1 - t0 >= 0.00001, f"elapsed {t1 - t0} < 10us"

    res1 = _session(tmp_path / "short_sleep", seed=1).run(short_sleep_after_polls)
    assert res1.status == "pass", res1.failure

    # 2. Large accumulated _clock_read_offset_ns (e.g. 500ms) must not erase a 50ms sleep or timed wait.
    def large_offset_sleep_and_waits() -> None:
        from rewindpy.scheduler import get_active_scheduler

        sched = get_active_scheduler()
        assert sched is not None

        # Simulate large accumulated monotonic offset before sleep
        sched._clock_read_offset_ns = 500_000_000
        t0 = time.monotonic()
        time.sleep(0.05)
        t1 = time.monotonic()
        assert t1 - t0 >= 0.05, f"sleep absorbed by offset: dt={t1 - t0}"

        # Also check timed Event.wait(timeout=0.05)
        sched._clock_read_offset_ns = 500_000_000
        ev = threading.Event()
        t2 = time.monotonic()
        assert ev.wait(timeout=0.05) is False
        t3 = time.monotonic()
        assert t3 - t2 >= 0.05, f"event.wait absorbed by offset: dt={t3 - t2}"

        # Also check single-thread select.select(..., timeout=0.05)
        sched._clock_read_offset_ns = 500_000_000
        t4 = time.monotonic()
        assert select.select([], [], [], 0.05) == ([], [], [])
        t5 = time.monotonic()
        assert t5 - t4 >= 0.05, f"select absorbed by offset: dt={t5 - t4}"

    res2 = _session(tmp_path / "large_offset", seed=1).run(large_offset_sleep_and_waits)
    assert res2.status == "pass", res2.failure

    # 3. Repeated monotonic reads interleaved with _reset_time_polls_locked() events still cap offset & preserve sleep.
    def interleaved_poll_and_sleep() -> None:
        from rewindpy.scheduler import get_active_scheduler

        sched = get_active_scheduler()
        assert sched is not None
        for _ in range(100):
            for _ in range(40):
                _ = time.monotonic()
            with sched._sched_lock:
                sched._reset_time_polls_locked()
        assert sched._clock_read_offset_ns < 2_000_000
        t0 = time.monotonic()
        time.sleep(0.005)
        t1 = time.monotonic()
        assert t1 - t0 >= 0.005, f"dt={t1 - t0}"

    orig_il_dir = tmp_path / "interleaved_orig"
    res3 = _session(orig_il_dir, seed=2).run(interleaved_poll_and_sleep)
    assert res3.status == "pass", res3.failure

    rep3 = _session(
        tmp_path / "interleaved_rep",
        mode="replay",
        seed=2,
        parent_schedule_path=orig_il_dir / "schedule.bin",
        parent_events_path=orig_il_dir / "events.jsonl",
    ).run(interleaved_poll_and_sleep)
    assert rep3.status == "pass", rep3.failure
    assert rep3.event_hash == res3.event_hash
