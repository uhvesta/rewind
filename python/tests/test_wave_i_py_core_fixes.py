"""Regression tests for Wave I Python Core fixes (I-PY-01..27)."""

from __future__ import annotations

import functools
import gc
import json
import os
import sys
import threading
import time
import types
import unittest
from pathlib import Path
from typing import Any

import pytest

from rewindpy import _orig, detectors_sota, patch, protocol, runtime, scheduler, worker
from rewindpy.monitor import RewindMonitor
from rewindpy.protocol import EventWriter, HarnessConfigError, ScheduleWriter
from rewindpy.runtime import RewindSession, get_active_session
from rewindpy.scheduler import RewindScheduler, get_active_process_watchdog, get_active_scheduler


@pytest.fixture(autouse=True)
def _restore_runtime_state():
    was_patched = patch._PATCHED
    patch.uninstall_patches()
    try:
        yield
    finally:
        patch.uninstall_patches()
        if was_patched:
            patch.install_patches()


def _session(run_dir: Path, **kwargs: Any) -> RewindSession:
    kwargs.setdefault("unmanaged_block_ms", 0)
    kwargs.setdefault("record_manifest", False)
    return RewindSession(run_dir=run_dir, **kwargs)


def _record_concurrent_parent(run_dir: Path, *, seed: int = 1) -> Path:
    res = _session(run_dir, mode="run", seed=seed).run(_record_concurrent_parent_body)
    assert res.status == "pass"
    assert res.steps >= 4
    return run_dir


# ---------------------------------------------------------------------------
# 1. I-PY-01: Unwrap functools.partial & __wrapped__ on threading.excepthook
# ---------------------------------------------------------------------------


def test_i_py_01_excepthook_unwraps_partial_and_wrapped(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    pytest_calls: list[Any] = []

    def _fake_pytest_hook(args: Any, *, append: Any) -> None:
        append(args)

    _fake_pytest_hook.__module__ = "_pytest.threadexception"

    @functools.wraps(_fake_pytest_hook)
    def _wrapped_hook(args: Any, *, append: Any) -> None:
        _fake_pytest_hook(args, append=append)

    _wrapped_hook.__module__ = "some_other_wrapper"

    for hook in (
        functools.partial(_fake_pytest_hook, append=pytest_calls.append),
        _wrapped_hook,
        functools.partial(_wrapped_hook, append=pytest_calls.append),
        functools.partial(functools.partial(_fake_pytest_hook), append=pytest_calls.append),
    ):
        pytest_calls.clear()
        monkeypatch.setattr(threading, "excepthook", hook)

        def _prog() -> None:
            def _boom() -> None:
                raise RuntimeError("child thread exploded")

            t = threading.Thread(target=_boom)
            t.start()
            t.join()

        res = _session(tmp_path / f"run_{len(pytest_calls)}_{id(hook)}", seed=1).run(_prog)
        assert res.status == "fail"
        assert res.failure is not None
        assert "child thread exploded" in res.failure.message
        assert pytest_calls == []

    # A user partial hook outside _pytest.* must still run normally.
    user_calls: list[str] = []

    def _user_hook(args: Any, *, sink: list[str]) -> None:
        sink.append(str(args.exc_value))

    _user_hook.__module__ = "user_app.hooks"
    monkeypatch.setattr(threading, "excepthook", functools.partial(_user_hook, sink=user_calls))

    def _prog_user() -> None:
        t = threading.Thread(target=lambda: (_ for _ in ()).throw(ValueError("handled-by-user")))
        t.start()
        t.join()

    res_user = _session(tmp_path / "run_user", seed=1).run(_prog_user)
    assert res_user.status == "pass"
    assert user_calls == ["handled-by-user"]


# ---------------------------------------------------------------------------
# 2. I-PY-02: All-skipped unittest targets set target_reached=False
# ---------------------------------------------------------------------------


def test_i_py_02_all_skipped_unittest_targets_mark_not_reached(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    (tmp_path / "test_ut_skips.py").write_text(
        """
import unittest

class DecoSkip(unittest.TestCase):
    @unittest.skip("deco-skip-reason")
    def test_one(self):
        self.fail("must not run")

class SetupSkip(unittest.TestCase):
    def setUp(self):
        self.skipTest("setup-skip-reason")
    def test_two(self):
        self.fail("must not run")

class ClassSkip(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        raise unittest.SkipTest("class-skip-reason")
    def test_three(self):
        self.fail("must not run")

class SubSkip(unittest.TestCase):
    def test_four(self):
        with self.subTest(i=1):
            self.skipTest("sub-skip-reason")
"""
    )

    monkeypatch.syspath_prepend(str(tmp_path))
    for i, target in enumerate(
        [
            "test_ut_skips.py::DecoSkip",
            "test_ut_skips.py::SetupSkip",
            "test_ut_skips.py::ClassSkip",
            "test_ut_skips.py::SubSkip",
            "-m unittest discover -s . -p test_ut_skips.py",
        ]
    ):
        cfg = worker.WorkerConfig(
            run_id=f"ut-skip-{i}",
            run_dir=tmp_path / f"run_{i}",
            mode="run",
            strategy="pct",
            seed=1,
            depth=2,
            max_steps=10_000,
            timeout_virtual_ns=10_000_000_000,
            fork_from_step=None,
            parent_schedule_path=None,
            parent_events_path=None,
            target=target,
            target_kind="unittest",
            preempt_on="shared-op",
            debug=False,
            unmanaged_block_ms=0,
            project_root=tmp_path,
            record_manifest=False,
        )
        res = worker.execute_worker_config(cfg, write_result=False)
        assert res.status == "pass", (target, res)
        assert res.target_reached is False, (target, res)
        assert res.valid_completion is False, (target, res)
        assert res.target_name is not None and "not run:" in res.target_name

    # A mixed suite with at least one executed body must still mark target_reached=True.
    (tmp_path / "test_ut_mixed.py").write_text(
        """
import unittest

class Mixed(unittest.TestCase):
    @unittest.skip("skip-one")
    def test_skip(self):
        pass
    def test_run(self):
        self.assertEqual(1 + 1, 2)
"""
    )
    cfg_mixed = worker.WorkerConfig(
        run_id="ut-mixed",
        run_dir=tmp_path / "run_mixed",
        mode="run",
        strategy="pct",
        seed=1,
        depth=2,
        max_steps=10_000,
        timeout_virtual_ns=10_000_000_000,
        fork_from_step=None,
        parent_schedule_path=None,
        parent_events_path=None,
        target="test_ut_mixed.py::Mixed",
        target_kind="unittest",
        preempt_on="shared-op",
        debug=False,
        unmanaged_block_ms=0,
        project_root=tmp_path,
        record_manifest=False,
    )
    res_mixed = worker.execute_worker_config(cfg_mixed, write_result=False)
    assert res_mixed.status == "pass"
    assert res_mixed.target_reached is True
    assert res_mixed.valid_completion is True


# ---------------------------------------------------------------------------
# 3. I-PY-03 & I-PY-26: _without_pytest method fallback return handling &
#    valid_completion/assertion_entry after unconsumed classification
# ---------------------------------------------------------------------------


def test_i_py_03_and_26_class_method_fallback_drives_coro_before_teardown_and_rejects_generators(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    (tmp_path / "direct_cls_targets.py").write_text(
        """
EVENTS = []

class CustomAwaitable:
    def __await__(self):
        yield
        return None

class Suite:
    def setup_method(self, method):
        EVENTS.append(("setup", method.__name__))

    def teardown_method(self, method):
        EVENTS.append(("teardown", method.__name__))

    def test_wrapped_coro_pass(self):
        async def _inner():
            EVENTS.append(("coro_body", "pass"))
        return _inner()

    def test_wrapped_coro_fail(self):
        async def _inner():
            EVENTS.append(("coro_body", "fail"))
            assert False, "wrapped coro assertion"
        return _inner()

    def test_sync_gen(self):
        EVENTS.append(("gen_body", "should_not_run"))
        yield

    def test_returns_gen(self):
        def _g():
            EVENTS.append(("gen_body", "should_not_run"))
            yield
        return _g()

    async def test_async_gen(self):
        EVENTS.append(("agen_body", "should_not_run"))
        yield

    def test_custom_awaitable(self):
        return CustomAwaitable()
"""
    )
    monkeypatch.syspath_prepend(str(tmp_path))

    # 1) Wrapped coroutine runs completely BEFORE teardown_method.
    fn_ok, _ = worker._without_pytest("direct_cls_targets.py::Suite::test_wrapped_coro_pass", tmp_path)
    res_ok = _session(tmp_path / "ok", seed=1, track_target_reached=True).run(fn_ok)
    assert res_ok.status == "pass"
    assert res_ok.target_reached is True
    assert res_ok.valid_completion is True
    assert sys.modules["direct_cls_targets"].EVENTS == [
        ("setup", "test_wrapped_coro_pass"),
        ("coro_body", "pass"),
        ("teardown", "test_wrapped_coro_pass"),
    ]

    # 2) Failing wrapped coroutine still runs teardown_method after coroutine raises.
    sys.modules["direct_cls_targets"].EVENTS.clear()
    fn_fail, _ = worker._without_pytest("direct_cls_targets.py::Suite::test_wrapped_coro_fail", tmp_path)
    res_fail = _session(tmp_path / "fail", seed=1, track_target_reached=True).run(fn_fail)
    assert res_fail.status == "fail"
    assert res_fail.target_reached is True
    assert sys.modules["direct_cls_targets"].EVENTS == [
        ("setup", "test_wrapped_coro_fail"),
        ("coro_body", "fail"),
        ("teardown", "test_wrapped_coro_fail"),
    ]

    # 3) Generators, async generators, and unsupported awaitables are rejected with
    #    harness_error, target_reached=False, valid_completion=False, assertion_entry=False.
    for method_name in ("test_sync_gen", "test_returns_gen", "test_async_gen", "test_custom_awaitable"):
        sys.modules["direct_cls_targets"].EVENTS.clear()
        fn_bad, _ = worker._without_pytest(f"direct_cls_targets.py::Suite::{method_name}", tmp_path)
        res_bad = _session(tmp_path / f"bad_{method_name}", seed=1, track_target_reached=True).run(fn_bad)
        assert res_bad.status == "harness_error", (method_name, res_bad)
        assert res_bad.failure is not None and res_bad.failure.kind == "harness_error"
        assert res_bad.target_reached is False, (method_name, res_bad)
        assert res_bad.target_entry is False, (method_name, res_bad)
        assert res_bad.valid_completion is False, (method_name, res_bad)
        assert res_bad.assertion_entry is False, (method_name, res_bad)
        assert all(ev[0] not in ("gen_body", "agen_body") for ev in sys.modules["direct_cls_targets"].EVENTS)

    # 4) Untracked direct RewindSession.run(gen) also clears valid_completion & assertion_entry (I-PY-26).
    def _plain_gen():
        yield 1

    res_untracked = _session(tmp_path / "untracked_gen", seed=1, track_target_reached=False).run(_plain_gen)
    assert res_untracked.status == "harness_error"
    assert res_untracked.valid_completion is False
    assert res_untracked.assertion_entry is False


# ---------------------------------------------------------------------------
# 4. I-PY-04: Forced replay completeness checks & unreached forced decision
# ---------------------------------------------------------------------------


def test_i_py_04_forced_replay_validates_prefix_and_reports_unreached_forced_decision(
    tmp_path: Path,
) -> None:
    parent_dir = _record_concurrent_parent(tmp_path / "parent", seed=3)
    _, parent_decisions = protocol.read_schedule_bin(parent_dir / "schedule.bin")
    n_steps = len(parent_decisions)
    assert n_steps >= 4

    # 1) Early termination before forced_step must report divergence (not pass!).
    res_early = _session(
        tmp_path / "early",
        mode="replay",
        parent_schedule_path=parent_dir / "schedule.bin",
        forced_step=n_steps,
        forced_tid=1,
    ).run(lambda: None)
    assert res_early.status == "divergence"

    # 2) Forced step beyond end of execution must report unreached forced decision.
    res_beyond = _session(
        tmp_path / "beyond",
        mode="replay",
        parent_schedule_path=parent_dir / "schedule.bin",
        forced_step=n_steps + 50,
        forced_tid=1,
    ).run(_record_concurrent_parent_body)
    assert res_beyond.status == "divergence"
    assert res_beyond.failure is not None
    assert "forced" in res_beyond.failure.message.lower()

    # 3) Forced tid that is not runnable at forced_step must report forced decision not applied.
    res_bad_tid = _session(
        tmp_path / "bad_tid",
        mode="replay",
        parent_schedule_path=parent_dir / "schedule.bin",
        forced_step=2,
        forced_tid=99,
    ).run(_record_concurrent_parent_body)
    assert res_bad_tid.status == "divergence"
    assert res_bad_tid.failure is not None
    assert "99" in res_bad_tid.failure.message

    # 4) Forced tid matching parent choice (no counterfactual handoff): truncated run still diverges.
    step2_tid = parent_decisions[1].thread_id

    def _truncated_after_step2() -> None:
        t = threading.Thread(target=lambda: None)
        t.start()
        t.join()

    res_no_handoff = _session(
        tmp_path / "no_handoff",
        mode="replay",
        parent_schedule_path=parent_dir / "schedule.bin",
        forced_step=2,
        forced_tid=step2_tid,
    ).run(_truncated_after_step2)
    assert res_no_handoff.status == "divergence"

    # 5) Actual counterfactual handoff at alt_step >= 2 with fewer steps passes,
    #    provided prefix through forced_step - 1 matched.
    def _branching_prog() -> None:
        lk = threading.Lock()
        seen: list[str] = []

        def _w() -> None:
            with lk:
                seen.append("w")

        t = threading.Thread(target=_w)
        t.start()
        time.sleep(0.001)
        with lk:
            seen.append("main")
        t.join()

    p_branch = tmp_path / "p_branch"
    r_parent = _session(p_branch, mode="run", seed=1, record_branch_points=True).run(_branching_prog)
    assert r_parent.status == "pass"
    bp_data = json.loads((p_branch / "branch_points.json").read_text(encoding="utf-8"))
    bp = next((b for b in bp_data["branchPoints"] if b["step"] >= 2), None)
    assert bp is not None, bp_data
    alt_step = bp["step"]
    alt_tid = bp["alternatives"][0]

    # Counterfactual handoff at alt_step passes once execution reaches & flips alt_step.
    res_handoff = _session(
        tmp_path / "handoff_ok",
        mode="replay",
        parent_schedule_path=p_branch / "schedule.bin",
        forced_step=alt_step,
        forced_tid=alt_tid,
    ).run(_branching_prog)
    assert res_handoff.status == "pass", res_handoff.failure

    # Corrupt parent events at step <= forced_step - 1 (alt_step >= 2).
    bad_ev_file = tmp_path / "extra_prefix.jsonl"
    orig_lines = (p_branch / "events.jsonl").read_text(encoding="utf-8").splitlines()
    extra_ev = json.dumps(
        {"step": 1, "t": 0, "tid": "T0", "kind": "STEP", "op": "synthetic.extra", "loc": "", "res": "", "detail": ""},
        separators=(",", ":"),
    )
    bad_ev_file.write_text("\n".join([orig_lines[0], extra_ev, *orig_lines[1:]]) + "\n", encoding="utf-8")
    res_bad_prefix = _session(
        tmp_path / "bad_prefix",
        mode="replay",
        parent_schedule_path=p_branch / "schedule.bin",
        parent_events_path=bad_ev_file,
        forced_step=alt_step,
        forced_tid=alt_tid,
    ).run(_branching_prog)
    assert res_bad_prefix.status == "divergence"


# ---------------------------------------------------------------------------
# 5. I-PY-08 & I-PY-09: Effective initial seed before SOTA & sched.seed sync
# ---------------------------------------------------------------------------


def test_i_py_08_and_09_effective_seed_for_sota_and_asyncio_timers_across_replay_and_reseed(
    tmp_path: Path,
) -> None:
    import asyncio

    observed_sota_seeds: list[int] = []
    observed_timer_orders: list[list[str]] = []

    def _run_timers_and_sota() -> None:
        observed_sota_seeds.append(detectors_sota.get_sota_config().seed)
        assert detectors_sota._ACTIVE_FS_CHAOS._seed == detectors_sota.get_sota_config().seed
        assert detectors_sota._ACTIVE_DNS_CHAOS._seed == detectors_sota.get_sota_config().seed
        sched = get_active_scheduler()
        assert sched is not None

        async def _main() -> None:
            loop = asyncio.get_running_loop()
            order: list[str] = []
            for i in range(6):
                loop.call_later(0.01, order.append, f"t{i}")
            await asyncio.sleep(0.02)
            observed_timer_orders.append(order)

        asyncio.run(_main())

    parent_dir = tmp_path / "parent"
    res1 = _session(parent_dir, mode="run", seed=17, fs_chaos=True, dns_chaos=True).run(
        _run_timers_and_sota
    )
    assert res1.status == "pass"

    # Replay with caller seed=0 must resolve parent seed (17) BEFORE SOTA config & keep sched.seed=17.
    res2 = _session(
        tmp_path / "replay",
        mode="replay",
        seed=0,
        parent_schedule_path=parent_dir / "schedule.bin",
        fs_chaos=True,
        dns_chaos=True,
    ).run(_run_timers_and_sota)
    assert res2.status == "pass"
    assert observed_sota_seeds == [17, 17]
    assert observed_timer_orders[0] == observed_timer_orders[1]
    assert len(set(observed_timer_orders[0])) == 6

    # Fork from seed=0 parent to seed=33 at step 2, then replay with seed=0:
    # sched.seed & SOTA seed must stay 0 before step 2 and become 33 at/after step 2!
    def _reseed_prog() -> None:
        observed: list[tuple[int, int]] = []

        def _child() -> None:
            s = get_active_scheduler()
            assert s is not None
            observed.append((s.current_step, s.seed))
            time.sleep(0.001)

        t = threading.Thread(target=_child)
        t.start()
        time.sleep(0.001)
        time.sleep(0.001)
        t.join()

        s = get_active_scheduler()
        assert s is not None
        assert s.seed == detectors_sota.get_sota_config().seed
        assert detectors_sota._ACTIVE_FS_CHAOS._seed == s.seed
        async def _timers() -> list[str]:
            loop = asyncio.get_running_loop()
            order: list[str] = []
            for i in range(5):
                loop.call_later(0.01, order.append, f"x{i}")
            await asyncio.sleep(0.02)
            return order
        timer_orders_reseed.append((s.seed, asyncio.run(_timers())))

    timer_orders_reseed: list[tuple[int, list[str]]] = []
    p0 = tmp_path / "p0"
    assert _session(p0, mode="run", seed=0, fs_chaos=True).run(_reseed_prog).status == "pass"
    f1 = tmp_path / "f1"
    assert (
        _session(
            f1,
            mode="fork",
            fork_from_step=2,
            seed=33,
            parent_schedule_path=p0 / "schedule.bin",
            fs_chaos=True,
        )
        .run(_reseed_prog)
        .status
        == "pass"
    )
    r1 = tmp_path / "r1"
    res_r1 = _session(
        r1,
        mode="replay",
        seed=0,
        parent_schedule_path=f1 / "schedule.bin",
        fs_chaos=True,
    ).run(_reseed_prog)
    assert res_r1.status == "pass", res_r1.failure
    assert timer_orders_reseed[1][0] == 33
    assert timer_orders_reseed[2][0] == 33
    assert timer_orders_reseed[1][1] == timer_orders_reseed[2][1]


# ---------------------------------------------------------------------------
# 6 & 12 & 14. I-PY-11, I-PY-24, I-PY-27: Parent JSON validation before
#             writers, missing explicit parent_events_path, float step/t
# ---------------------------------------------------------------------------


def test_i_py_11_24_27_parent_validation_before_opening_writers(tmp_path: Path) -> None:
    parent_dir = _record_concurrent_parent(tmp_path / "parent", seed=5)
    run_dir = tmp_path / "dest"
    run_dir.mkdir()
    sentinel_sched = run_dir / "schedule.bin"
    sentinel_ev = run_dir / "events.jsonl"
    sentinel_sched.write_bytes(b"KEEP_SCHED")
    sentinel_ev.write_bytes(b"KEEP_EVENTS")

    # I-PY-24: Missing explicit parent_events_path raises HarnessConfigError without touching writers.
    missing_ev = tmp_path / "does_not_exist.jsonl"
    with pytest.raises(HarnessConfigError):
        with _session(
            run_dir,
            mode="replay",
            parent_schedule_path=parent_dir / "schedule.bin",
            parent_events_path=missing_ev,
        ):
            pass
    assert sentinel_sched.read_bytes() == b"KEEP_SCHED"
    assert sentinel_ev.read_bytes() == b"KEEP_EVENTS"

    # Direct RewindScheduler with missing explicit parent_events_path also raises HarnessConfigError
    # and closes caller writers on failure.
    sw_direct = ScheduleWriter(tmp_path / "direct_sw.bin", seed=1)
    ew_direct = EventWriter(tmp_path / "direct_ew.jsonl", defer_write=False)
    with pytest.raises(HarnessConfigError):
        RewindScheduler(
            mode="replay",
            strategy="pct",
            seed=0,
            depth=2,
            max_steps=100,
            timeout_virtual_ns=1_000_000_000,
            schedule_writer=sw_direct,
            event_writer=ew_direct,
            parent_schedule_path=str(parent_dir / "schedule.bin"),
            parent_events_path=missing_ev,
            unmanaged_block_ms=0,
            record_manifest=False,
        )
    assert sw_direct._fp.closed is True
    assert ew_direct._closed is True

    # I-PY-24: Omitted parent_events_path with absent sibling events.jsonl still allows schedule-only replay.
    sched_only_dir = tmp_path / "sched_only_parent"
    sched_only_dir.mkdir()
    (sched_only_dir / "schedule.bin").write_bytes((parent_dir / "schedule.bin").read_bytes())
    res_so = _session(
        tmp_path / "sched_only_replay",
        mode="replay",
        parent_schedule_path=sched_only_dir / "schedule.bin",
    ).run(lambda: _record_concurrent_parent_body())
    assert res_so.status == "pass"

    # I-PY-27: Fractional and whole floats for step or t must be rejected.
    for bad_line in (
        '{"step":1.5,"t":0,"tid":"T0","kind":"STEP","op":"x","loc":"","res":"","detail":""}\n',
        '{"step":1.0,"t":0,"tid":"T0","kind":"STEP","op":"x","loc":"","res":"","detail":""}\n',
        '{"step":0,"t":2.5,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}\n',
        '{"step":0,"t":2.0,"tid":"T0","kind":"RUN_START","op":"start","loc":"","res":"","detail":""}\n',
        "{not valid json\n",
    ):
        bad_ev = tmp_path / "bad_events.jsonl"
        bad_ev.write_text(bad_line, encoding="utf-8")
        with pytest.raises(HarnessConfigError):
            with _session(
                run_dir,
                mode="replay",
                parent_schedule_path=parent_dir / "schedule.bin",
                parent_events_path=bad_ev,
            ):
                pass
        assert sentinel_sched.read_bytes() == b"KEEP_SCHED"
        assert sentinel_ev.read_bytes() == b"KEEP_EVENTS"

    # Malformed sibling schedule_meta.json must also fail BEFORE opening destination writers.
    (sched_only_dir / "schedule_meta.json").write_text("{bad json", encoding="utf-8")
    with pytest.raises(HarnessConfigError):
        with _session(
            run_dir,
            mode="replay",
            parent_schedule_path=sched_only_dir / "schedule.bin",
        ):
            pass
    assert sentinel_sched.read_bytes() == b"KEEP_SCHED"
    assert sentinel_ev.read_bytes() == b"KEEP_EVENTS"


def _record_concurrent_parent_body() -> None:
    lk = threading.Lock()

    def _child() -> None:
        with lk:
            time.sleep(0.001)
        time.sleep(0.001)

    t = threading.Thread(target=_child)
    t.start()
    with lk:
        time.sleep(0.001)
    t.join()


# ---------------------------------------------------------------------------
# 7 & 8. I-PY-12 & I-PY-13: Net-replay validation before set_sota_config,
#        timezone/SOTA rollback, and reverse-order init failure rollback
# ---------------------------------------------------------------------------


def test_i_py_12_net_replay_validation_and_timezone_sota_rollback(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    prev_tz = os.environ.get("TZ")
    os.environ["TZ"] = "America/Los_Angeles"
    base_cfg = detectors_sota.SotaRuntimeConfig(seed=321, fs_chaos=True)
    with detectors_sota.sota_context(seed=321, fs_chaos=True):
        set_calls: list[Any] = []
        orig_set = detectors_sota.set_sota_config

        def _spy_set(cfg: Any) -> Any:
            set_calls.append(cfg)
            return orig_set(cfg)

        monkeypatch.setattr(detectors_sota, "set_sota_config", _spy_set)

        bad_wire = tmp_path / "bad_wire.json"
        bad_wire.write_text("{corrupt", encoding="utf-8")
        with pytest.raises(Exception):
            with _session(
                tmp_path / "bad_net",
                seed=99,
                timezone="UTC",
                tz_chaos=True,
                fs_chaos=True,
                net_replay=True,
                net_replay_path=bad_wire,
            ):
                pass

        # set_sota_config must never have been called with the invalid replay session config.
        assert set_calls == []
        assert detectors_sota.get_sota_config().seed == 321
        assert detectors_sota._ACTIVE_FS_CHAOS._seed == 321
        assert os.environ.get("TZ") == "America/Los_Angeles"

        # If a later step (e.g. monitor.start) fails after SOTA + timezone changed, both roll back.
        monkeypatch.setattr(
            RewindMonitor,
            "start",
            lambda self: (_ for _ in ()).throw(RuntimeError("monitor start boom")),
        )
        with pytest.raises(RuntimeError, match="monitor start boom"):
            with _session(
                tmp_path / "later_fail",
                seed=99,
                timezone="UTC",
                tz_chaos=True,
                locale_chaos=True,
                fs_chaos=True,
            ):
                pass
        assert detectors_sota.get_sota_config().seed == 321
        assert detectors_sota._ACTIVE_FS_CHAOS._seed == 321
        assert os.environ.get("TZ") == "America/Los_Angeles"
    if prev_tz is None:
        os.environ.pop("TZ", None)
    else:
        os.environ["TZ"] = prev_tz
    _ = base_cfg


def test_i_py_13_reverse_order_rollback_on_monitor_start_failure(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    events: list[str] = []
    gc_was = gc.isenabled()
    if not gc_was:
        gc.enable()

    orig_mon_stop = RewindMonitor.stop
    orig_sched_rollback = RewindScheduler.rollback
    orig_ew_close = EventWriter.close
    orig_sw_close = ScheduleWriter.close

    def _spy_mon_stop(self: RewindMonitor) -> None:
        events.append("monitor.stop")
        orig_mon_stop(self)

    def _spy_sched_rollback(self: RewindScheduler) -> None:
        events.append("scheduler.rollback")
        orig_sched_rollback(self)

    def _spy_ew_close(self: EventWriter, *, discard: bool = False) -> str:
        events.append("event_writer.close")
        return orig_ew_close(self, discard=discard)

    def _spy_sw_close(self: ScheduleWriter) -> None:
        events.append("schedule_writer.close")
        orig_sw_close(self)

    def _failing_start(self: RewindMonitor) -> None:
        # Simulate partial sys.monitoring failure (tool_id claimed, callback setup fails).
        if hasattr(sys, "monitoring"):
            m = sys.monitoring
            for cand in (4, 5, 3, 2, 1, 0):
                try:
                    m.use_tool_id(cand, "rewindpy")
                    self._tool_id = cand
                    break
                except ValueError:
                    continue
        try:
            raise RuntimeError("injected monitor failure")
        except BaseException:
            self.stop()
            raise

    monkeypatch.setattr(RewindMonitor, "start", _failing_start)
    monkeypatch.setattr(RewindMonitor, "stop", _spy_mon_stop)
    monkeypatch.setattr(RewindScheduler, "rollback", _spy_sched_rollback)
    monkeypatch.setattr(EventWriter, "close", _spy_ew_close)
    monkeypatch.setattr(ScheduleWriter, "close", _spy_sw_close)

    sess = RewindSession(
        run_dir=tmp_path / "fail_init",
        seed=1,
        unmanaged_block_ms=500,
        record_manifest=False,
    )
    with pytest.raises(RuntimeError, match="injected monitor failure"):
        with sess:
            pass

    assert get_active_scheduler() is None
    assert get_active_process_watchdog() is None
    assert get_active_session() is None
    assert gc.isenabled() is True
    assert sess.monitor is None
    assert sess.scheduler is None
    assert sess._event_writer is None
    assert sess._schedule_writer is None
    # Partial monitor.start cleaned up, then rollback ran in reverse startup order:
    # monitor.stop -> scheduler.rollback -> writers close.
    assert events.index("monitor.stop") < events.index("scheduler.rollback")
    assert events.index("scheduler.rollback") < events.index("event_writer.close")
    assert events.index("scheduler.rollback") < events.index("schedule_writer.close")
    # Real RewindMonitor.start failing mid-setup must clean up its own partial state & reverse-rollback.
    if hasattr(sys, "monitoring"):
        events.clear()
        orig_reg = sys.monitoring.register_callback

        def _boom_reg(tool_id: int, ev_mask: int, func: Any) -> Any:
            raise RuntimeError("register_callback boom")

        monkeypatch.undo()
        monkeypatch.setattr(RewindMonitor, "stop", _spy_mon_stop)
        monkeypatch.setattr(RewindScheduler, "rollback", _spy_sched_rollback)
        monkeypatch.setattr(EventWriter, "close", _spy_ew_close)
        monkeypatch.setattr(ScheduleWriter, "close", _spy_sw_close)
        monkeypatch.setattr(sys.monitoring, "register_callback", _boom_reg)
        sess_real = RewindSession(
            run_dir=tmp_path / "real_mon_fail",
            seed=1,
            unmanaged_block_ms=500,
            record_manifest=False,
        )
        with pytest.raises(RuntimeError, match="register_callback boom"):
            with sess_real:
                pass
        assert get_active_scheduler() is None
        assert get_active_process_watchdog() is None
        assert get_active_session() is None
        assert events.index("monitor.stop") < events.index("scheduler.rollback")
        assert events.index("scheduler.rollback") < events.index("event_writer.close")
        assert events.index("scheduler.rollback") < events.index("schedule_writer.close")
        assert all(sys.monitoring.get_tool(c) != "rewindpy" for c in range(6))
        _ = orig_reg


# ---------------------------------------------------------------------------
# 9. I-PY-14: Barrier deadline suspension during action & n_waiting == 0
# ---------------------------------------------------------------------------


def test_i_py_14_barrier_suspends_waiter_deadlines_during_action_and_n_waiting_zero(
    tmp_path: Path,
) -> None:
    def _prog() -> None:
        observed_n_waiting_in_action: list[int] = []
        results: list[int] = []

        def _slow_action() -> None:
            observed_n_waiting_in_action.append(bar.n_waiting)
            time.sleep(0.15)  # Exceeds waiter arrival timeout of 0.02s!

        bar = threading.Barrier(2, action=_slow_action)

        def _waiter() -> None:
            idx = bar.wait(timeout=0.02)
            results.append(idx)

        t = threading.Thread(target=_waiter)
        t.start()
        time.sleep(0.005)
        idx_main = bar.wait(timeout=0.02)
        results.append(idx_main)
        t.join()

        assert observed_n_waiting_in_action == [0]
        assert sorted(results) == [0, 1]
        assert not bar.broken
        assert bar.n_waiting == 0

        # Broken barrier via abort() reports n_waiting == 0.
        bar2 = threading.Barrier(2)
        entered = threading.Event()

        def _abort_waiter() -> None:
            entered.set()
            try:
                bar2.wait()
            except threading.BrokenBarrierError:
                pass

        t2 = threading.Thread(target=_abort_waiter)
        t2.start()
        entered.wait()
        time.sleep(0.005)
        assert bar2.n_waiting == 1
        bar2.abort()
        assert bar2.broken is True
        assert bar2.n_waiting == 0
        t2.join()

        # Broken barrier via timeout reports n_waiting == 0.
        bar3 = threading.Barrier(2)
        try:
            bar3.wait(timeout=0.01)
            raise AssertionError("expected BrokenBarrierError")
        except threading.BrokenBarrierError:
            pass
        assert bar3.broken is True
        assert bar3.n_waiting == 0

    res = _session(tmp_path / "barrier", seed=1).run(_prog)
    assert res.status == "pass", res.failure


# ---------------------------------------------------------------------------
# 10. I-PY-15: join_thread rejects mt is caller before deadline/state changes
# ---------------------------------------------------------------------------


def test_i_py_15_join_thread_rejects_self_join_before_state_or_clock_changes(
    tmp_path: Path,
) -> None:
    def _prog() -> None:
        sched = get_active_scheduler()
        assert sched is not None
        caller = sched.get_managed_thread()
        assert caller is not None
        vt_before = sched.virtual_time_ns
        step_before = sched.current_step
        with pytest.raises(RuntimeError, match="cannot join current thread"):
            sched.join_thread(caller, timeout=5.0)
        assert caller.state == "runnable"
        assert caller.deadline_ns is None
        assert caller.join_waiters == []
        assert sched.virtual_time_ns == vt_before
        assert sched.current_step == step_before

        # Also verify via child RewindThread self-join.
        errs: list[str] = []

        def _self_joiner() -> None:
            try:
                threading.current_thread().join(timeout=1.0)
            except RuntimeError as exc:
                errs.append(str(exc))

        t = threading.Thread(target=_self_joiner)
        t.start()
        t.join()
        assert errs == ["cannot join current thread"]

    res = _session(tmp_path / "self_join", seed=1).run(_prog)
    assert res.status == "pass", res.failure


# ---------------------------------------------------------------------------
# 11. I-PY-20: Pytest 9 unsupported-coroutine call-phase failure
# ---------------------------------------------------------------------------


def test_i_py_20_pytest9_unsupported_coroutine_call_failure_preserves_target_not_reached(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    def _fake_pytest_main_unsupported(args: list[str], plugins: list[Any]) -> int:
        plugin = plugins[0]
        item = types.SimpleNamespace(
            nodeid="tests/test_coro.py::test_async",
            obj=lambda: None,
            session=None,
        )
        msg = (
            "async def functions are not natively supported.\n"
            "You need to install a suitable plugin for your async framework, for example:\n"
            "  - pytest-asyncio"
        )
        exc = pytest.fail.Exception(msg)
        excinfo = types.SimpleNamespace(
            value=exc,
            typename="Failed",
            traceback=[types.SimpleNamespace(path="/site-packages/_pytest/python.py")],
        )
        call = types.SimpleNamespace(excinfo=excinfo)
        rep = types.SimpleNamespace(
            when="call",
            passed=False,
            failed=True,
            skipped=False,
            nodeid="tests/test_coro.py::test_async",
            longrepr=msg,
            longreprtext=msg,
        )

        # Emulate pytest_plugin.py's early optimistic mark before call phase fails.
        runtime.mark_active_target_reached("tests/test_coro.py::test_async")

        gen = plugin.pytest_runtest_makereport(item, call)
        next(gen)
        try:
            gen.send(types.SimpleNamespace(get_result=lambda: rep))
        except StopIteration:
            pass
        plugin.pytest_runtest_logreport(rep)
        return 1

    monkeypatch.setattr(pytest, "main", _fake_pytest_main_unsupported)

    sess = _session(tmp_path / "py9_coro", seed=1, track_target_reached=True, target_name="tests/test_coro.py::test_async")
    res = sess.run(lambda: worker._run_pytest_with_target_plugin(["tests/test_coro.py::test_async"], "tests/test_coro.py::test_async"))
    captured = capsys.readouterr()
    assert res.status == "pass"
    assert res.target_reached is False
    assert res.valid_completion is False
    assert res.target_name is not None
    assert "async def" in res.target_name and "not run:" in res.target_name
    assert "target not reached" in captured.err

    # Contrast: real failure raised inside a test body must still set target_reached=True and raise AssertionError.
    def _fake_pytest_main_body_fail(args: list[str], plugins: list[Any]) -> int:
        plugin = plugins[0]
        item = types.SimpleNamespace(
            nodeid="tests/test_real.py::test_fail",
            obj=lambda: None,
            session=None,
        )
        exc = AssertionError("real body failure")
        excinfo = types.SimpleNamespace(
            value=exc,
            typename="AssertionError",
            traceback=[types.SimpleNamespace(path=str(tmp_path / "tests/test_real.py"))],
        )
        call = types.SimpleNamespace(excinfo=excinfo)
        rep = types.SimpleNamespace(
            when="call",
            passed=False,
            failed=True,
            skipped=False,
            nodeid="tests/test_real.py::test_fail",
            longrepr="AssertionError: real body failure",
            longreprtext="AssertionError: real body failure",
        )
        gen = plugin.pytest_runtest_makereport(item, call)
        next(gen)
        try:
            gen.send(types.SimpleNamespace(get_result=lambda: rep))
        except StopIteration:
            pass
        plugin.pytest_runtest_logreport(rep)
        return 1

    monkeypatch.setattr(pytest, "main", _fake_pytest_main_body_fail)
    sess2 = _session(tmp_path / "py9_real_fail", seed=1, track_target_reached=True, target_name="tests/test_real.py::test_fail")
    res2 = sess2.run(lambda: worker._run_pytest_with_target_plugin(["tests/test_real.py::test_fail"], "tests/test_real.py::test_fail"))
    assert res2.status == "fail"
    assert res2.target_reached is True
    assert res2.valid_completion is True
    assert res2.failure is not None and "real body failure" in res2.failure.message

    # Mixed passing sync test + pytest 9 unsupported async def must raise RuntimeError (not AssertionError).
    def _fake_pytest_main_mixed(args: list[str], plugins: list[Any]) -> int:
        plugin = plugins[0]
        sync_rep = types.SimpleNamespace(
            when="call",
            passed=True,
            failed=False,
            skipped=False,
            nodeid="tests/test_mixed.py::test_sync",
        )
        plugin.pytest_runtest_logreport(sync_rep)

        item = types.SimpleNamespace(
            nodeid="tests/test_mixed.py::test_async",
            obj=lambda: None,
            session=None,
        )
        msg = "async def functions are not natively supported.\nYou need to install a suitable plugin"
        excinfo = types.SimpleNamespace(
            value=pytest.fail.Exception(msg),
            typename="Failed",
            traceback=[types.SimpleNamespace(path="/site-packages/_pytest/python.py")],
        )
        coro_rep = types.SimpleNamespace(
            when="call",
            passed=False,
            failed=True,
            skipped=False,
            nodeid="tests/test_mixed.py::test_async",
            longrepr=msg,
            longreprtext=msg,
        )
        gen = plugin.pytest_runtest_makereport(item, types.SimpleNamespace(excinfo=excinfo))
        next(gen)
        try:
            gen.send(types.SimpleNamespace(get_result=lambda: coro_rep))
        except StopIteration:
            pass
        plugin.pytest_runtest_logreport(coro_rep)
        return 1

    monkeypatch.setattr(pytest, "main", _fake_pytest_main_mixed)
    sess3 = _session(tmp_path / "py9_mixed", seed=1, track_target_reached=True, target_name="tests/test_mixed.py")
    res3 = sess3.run(lambda: worker._run_pytest_with_target_plugin(["tests/test_mixed.py"], "tests/test_mixed.py"))
    assert res3.status == "fail"
    assert res3.failure is not None
    assert "RuntimeError" in res3.failure.message
    assert "async def" in res3.failure.message
