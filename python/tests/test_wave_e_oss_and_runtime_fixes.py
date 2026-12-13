"""Regression tests for Wave E2 fixes and TC-PY-05 across monitor, fork_server, scheduler, patch, and detectors."""

from __future__ import annotations

import asyncio
import atexit
import dis
import gc
import io
import json
import os
from pathlib import Path
import queue
import sqlite3
import sys
import threading
import time
import types
from typing import Any

import pytest

from rewindpy import _orig, fork_server, patch, protocol
from rewindpy.bootstrap import deactivate, get_active_bootstrap
from rewindpy.capsule_v2 import set_active_capsule_recorder
from rewindpy.detectors_sota import (
    SotaRuntimeConfig,
    SqlRowShuffler,
    get_active_wire_controller,
    set_sota_config,
)
from rewindpy.monitor import RewindMonitor, _eval_mem_expr
from rewindpy.protocol import WorkerResult
from rewindpy.runtime import RewindSession
from rewindpy.scheduler import RewindScheduler

_TESTS_DIR = Path(__file__).resolve().parent


class _SharedBox:
    """User-defined mutable object monitored by RewindMonitor race checks."""

    def __init__(self) -> None:
        self.val = 0
        self.out = 0
        self.a = 0


class _Holder:
    """Mutable counter holder used in receiver-expression race tests."""

    def __init__(self) -> None:
        self.count = 0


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


def _race_events(run_dir: Path) -> list[dict[str, Any]]:
    return [ev for ev in _read_events(run_dir) if ev.get("op") == "diag.data_race"]


# ---------------------------------------------------------------------------
# 1. Monitor: call receiver race detected
# ---------------------------------------------------------------------------


def test_monitor_call_receiver_race_detected(tmp_path: Path) -> None:
    holder = _Holder()

    def get_holder() -> _Holder:
        return holder

    def _worker() -> None:
        get_holder().count += 1

    def _main() -> None:
        t1 = threading.Thread(target=_worker)
        t2 = threading.Thread(target=_worker)
        t1.start()
        t2.start()
        t1.join()
        t2.join()

    res = _session(tmp_path, seed=0, detect_races=True).run(_main)
    assert res.status == "pass"

    races = _race_events(tmp_path)
    assert any("count" in str(ev.get("res", "")) for ev in races), races


# ---------------------------------------------------------------------------
# 2. Monitor: await & ternary receiver races detected
# ---------------------------------------------------------------------------


def test_monitor_await_and_ternary_receiver_race_detected(tmp_path: Path) -> None:
    # Part A: (await get_async_holder()).count += 1 across two concurrent asyncio tasks
    await_dir = tmp_path / "await"
    holder_async = _Holder()

    async def get_async_holder() -> _Holder:
        await asyncio.sleep(0)
        return holder_async

    async def _async_worker() -> None:
        (await get_async_holder()).count += 1

    async def _main_await() -> None:
        await asyncio.gather(_async_worker(), _async_worker())

    res_await = _session(await_dir, seed=0, detect_races=True).run(_main_await)
    assert res_await.status == "pass"
    await_races = _race_events(await_dir)
    assert any("count" in str(ev.get("res", "")) for ev in await_races), await_races

    # Part B: (h1 if flag else h2).count += 1 across two threads
    ternary_dir = tmp_path / "ternary"
    h1 = _Holder()
    h2 = _Holder()

    def _ternary_worker(flag: bool) -> None:
        (h1 if flag else h2).count += 1

    def _main_ternary() -> None:
        t1 = threading.Thread(target=_ternary_worker, args=(True,))
        t2 = threading.Thread(target=_ternary_worker, args=(True,))
        t1.start()
        t2.start()
        t1.join()
        t2.join()

    res_ternary = _session(ternary_dir, seed=0, detect_races=True).run(_main_ternary)
    assert res_ternary.status == "pass"
    ternary_races = _race_events(ternary_dir)
    assert any("count" in str(ev.get("res", "")) for ev in ternary_races), ternary_races


# ---------------------------------------------------------------------------
# 3. Monitor: closure cell identity (no FP on independent cells, race on shared)
# ---------------------------------------------------------------------------


def test_monitor_closure_cell_identity_no_false_positive_and_shared_race(
    tmp_path: Path,
) -> None:
    def make_counter():
        count = 0

        def inc() -> int:
            nonlocal count
            count += 1
            return count

        return inc

    def make_shared_pair():
        count = 0

        def inc1() -> int:
            nonlocal count
            count += 1
            return count

        def inc2() -> int:
            nonlocal count
            count += 1
            return count

        return inc1, inc2

    indep_dir = tmp_path / "independent_cells"
    c1 = make_counter()
    c2 = make_counter()

    def _main_indep() -> None:
        t1 = threading.Thread(target=c1)
        t2 = threading.Thread(target=c2)
        t1.start()
        t2.start()
        t1.join()
        t2.join()

    res_indep = _session(indep_dir, seed=0, detect_races=True).run(_main_indep)
    assert res_indep.status == "pass"
    assert _race_events(indep_dir) == []

    shared_dir = tmp_path / "shared_cell"
    inc1, inc2 = make_shared_pair()

    def _main_shared() -> None:
        t1 = threading.Thread(target=inc1)
        t2 = threading.Thread(target=inc2)
        t1.start()
        t2.start()
        t1.join()
        t2.join()

    res_shared = _session(shared_dir, seed=0, detect_races=True).run(_main_shared)
    assert res_shared.status == "pass"
    shared_races = _race_events(shared_dir)
    assert any("count" in str(ev.get("res", "")) for ev in shared_races), shared_races


# ---------------------------------------------------------------------------
# 4. Monitor: 3.12-3.14 opcodes (super(), LOAD_FROM_DICT_OR_DEREF) & _eval_mem_expr
# ---------------------------------------------------------------------------


def test_monitor_312_314_opcodes_super_and_dict_globals() -> None:
    class _Base:
        x = 1

    class _Sub(_Base):
        def read_x(self) -> int:
            return super().x

    super_ops = RewindMonitor._analyze_code_mem_ops(_Sub.read_x.__code__)
    assert any(op[0] == "attr_read" and op[2] == "x" for op in super_ops.values()), super_ops

    def _outer() -> type:
        secret = 42

        class Inner:
            val = secret

        return Inner

    inner_codes = [
        c
        for c in _outer.__code__.co_consts
        if isinstance(c, types.CodeType) and c.co_name == "Inner"
    ]
    assert len(inner_codes) == 1
    inner_code = inner_codes[0]
    if sys.version_info >= (3, 12):
        assert any(
            instr.opname == "LOAD_FROM_DICT_OR_DEREF"
            for instr in dis.get_instructions(inner_code)
        )
    inner_ops = RewindMonitor._analyze_code_mem_ops(inner_code)
    assert any(op == ("deref_read", "secret", None) for op in inner_ops.values()), inner_ops

    def _capture_frame(x: int) -> Any:
        return sys._getframe(0)

    frame = _capture_frame(123)
    assert _eval_mem_expr(("local", "x"), frame) == 123


# ---------------------------------------------------------------------------
# 5. Fork server: preimport preserves RNG state and leaves stdlib unpatched
# ---------------------------------------------------------------------------


def test_fork_server_preimport_preserves_rng_and_unpatched(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    mod_name = "wave_e_preimport_helper_mod"
    mod_file = tmp_path / f"{mod_name}.py"
    mod_file.write_text(
        "import random\n"
        "import threading\n"
        "rand_val = random.random()\n"
        "lock = threading.Lock()\n",
        encoding="utf-8",
    )

    monkeypatch.delitem(sys.modules, mod_name, raising=False)
    orig_sys_path = list(sys.path)
    before = _orig.orig_random_inst.getstate()
    try:
        fork_server._preimport_target_hints([str(mod_file)], tmp_path)
        assert _orig.orig_random_inst.getstate() == before
        loaded = sys.modules[mod_name]
        assert not isinstance(loaded.lock, patch.RewindLock)
    finally:
        sys.modules.pop(mod_name, None)
        sys.path[:] = orig_sys_path


# ---------------------------------------------------------------------------
# 6. Fork server: checkpointStep=0 gc.freeze() unfreezes cleanly & never leaks
# ---------------------------------------------------------------------------


def test_fork_server_checkpoint_step_zero_gc_freeze_no_leak(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(fork_server, "_can_fork", lambda allow_fork=True: bool(allow_fork))
    monkeypatch.setattr(
        fork_server,
        "_execute_forked",
        lambda cfg, extra_env, out_stream: {"ok": True, "type": "run", "result": {"status": "pass"}},
    )

    def _req(run_name: str) -> dict[str, Any]:
        return {
            "op": "fork_at_step",
            "checkpointStep": 0,
            "config": {
                "runId": run_name,
                "runDir": str(tmp_path / run_name),
                "mode": "run",
                "strategy": "pct",
                "seed": 1,
                "target": "dummy.py",
            },
            "probes": [{"seed": 1}],
        }

    try:
        if hasattr(gc, "unfreeze"):
            gc.unfreeze()
        if hasattr(gc, "get_freeze_count"):
            assert gc.get_freeze_count() == 0

        resp = fork_server._execute_fork_at_step(
            _req("step0_a"), tmp_path, io.StringIO(), allow_fork=True
        )
        if hasattr(gc, "freeze"):
            assert resp["frozenGc"] is True
        if hasattr(gc, "get_freeze_count"):
            assert gc.get_freeze_count() == 0

        if hasattr(gc, "freeze") and hasattr(gc, "get_freeze_count"):
            gc.freeze()
            fc0 = gc.get_freeze_count()
            fresh_containers = [[i] for i in range(64)]
            resp1 = fork_server._execute_fork_at_step(
                _req("step0_b"), tmp_path, io.StringIO(), allow_fork=True
            )
            resp2 = fork_server._execute_fork_at_step(
                _req("step0_c"), tmp_path, io.StringIO(), allow_fork=True
            )
            assert resp1["frozenGc"] is True
            assert resp2["frozenGc"] is True
            assert gc.get_freeze_count() == fc0
            assert len(fresh_containers) == 64
    finally:
        if hasattr(gc, "unfreeze"):
            gc.unfreeze()


# ---------------------------------------------------------------------------
# 7. Fork server: _write_all_fd, _flush_probe_result, & mid-exec probe failure
# ---------------------------------------------------------------------------


def test_fork_server_forced_fork_probe_flushes_worker_result_on_failure(
    tmp_path: Path,
) -> None:
    # Part A: _write_all_fd over os.pipe() with 100 KB payload
    payload = b"ABCD" * (25 * 1024)
    r_fd, w_fd = os.pipe()
    received = bytearray()

    def _reader() -> None:
        try:
            while True:
                chunk = os.read(r_fd, 4096)
                if not chunk:
                    break
                received.extend(chunk)
        finally:
            os.close(r_fd)

    reader = _orig.orig_Thread(target=_reader)
    reader.start()
    try:
        fork_server._write_all_fd(w_fd, payload)
    finally:
        os.close(w_fd)
        reader.join(timeout=10.0)
    assert bytes(received) == payload

    # Part B: _flush_probe_result with failing WorkerResult and res=None fallback
    fail_dir = tmp_path / "flush_fail"
    _, fail_cfg, _ = fork_server._parse_run_request(
        {
            "config": {
                "runId": "flush-fail",
                "runDir": str(fail_dir),
                "mode": "run",
                "strategy": "pct",
                "seed": 1,
                "target": "dummy.py",
            }
        }
    )
    failing_res = WorkerResult(
        status="fail",
        exit_code=1,
        steps=3,
        virtual_time_ns=100,
        event_count=2,
        event_hash="sha256:" + "0" * 64,
    )
    code_fail = fork_server._flush_probe_result(fail_cfg, failing_res, "unused")
    assert code_fail == 1
    parsed_fail = json.loads((fail_dir / ".worker_result.json").read_text(encoding="utf-8"))
    assert parsed_fail["status"] == "fail"
    assert parsed_fail["steps"] == 3

    crash_dir = tmp_path / "flush_crash"
    _, crash_cfg, _ = fork_server._parse_run_request(
        {
            "config": {
                "runId": "flush-crash",
                "runDir": str(crash_dir),
                "mode": "run",
                "strategy": "pct",
                "seed": 2,
                "target": "dummy.py",
            }
        }
    )
    code_crash = fork_server._flush_probe_result(crash_cfg, None, "simulated crash")
    assert code_crash == 1
    parsed_crash = json.loads((crash_dir / ".worker_result.json").read_text(encoding="utf-8"))
    assert parsed_crash["status"] == "error"
    assert parsed_crash["failure"]["message"] == "simulated crash"

    # Part C: Real _execute_checkpoint_mid_exec when POSIX fork is available
    if hasattr(os, "fork") and fork_server._can_fork(allow_fork=True):
        script = tmp_path / "failing_probe_script.py"
        script.write_text(
            "import threading\n"
            "lk = threading.Lock()\n"
            "for _ in range(5):\n"
            "    with lk:\n"
            "        pass\n"
            "assert False, 'forced probe failure'\n",
            encoding="utf-8",
        )
        base_dir = tmp_path / "mid_base"
        cfg_path, base_cfg, extra_env = fork_server._parse_run_request(
            {
                "config": {
                    "runId": "mid-base",
                    "runDir": str(base_dir),
                    "mode": "run",
                    "strategy": "pct",
                    "seed": 1,
                    "target": str(script),
                    "targetKind": "script",
                    "projectRoot": str(tmp_path),
                    "unmanagedBlockMs": 0,
                },
                "env": {"REWIND_WALL_TIMEOUT_MS": "15000"},
            }
        )
        probe_cfg = fork_server._build_probe_config(
            base_cfg,
            {"seed": 2, "forcedStep": 1, "forcedTid": 0},
            0,
            None,
        )
        t0 = _orig.orig_monotonic()
        used_mid, _frozen, results, _final = fork_server._execute_checkpoint_mid_exec(
            base_cfg,
            [probe_cfg],
            1,
            extra_env,
            tmp_path,
            io.StringIO(),
            cfg_path=cfg_path,
        )
        elapsed = _orig.orig_monotonic() - t0
        assert elapsed < 15.0
        if used_mid:
            assert len(results) == 1
            probe_result_file = probe_cfg.run_dir / ".worker_result.json"
            assert probe_result_file.is_file()
            probe_data = json.loads(probe_result_file.read_text(encoding="utf-8"))
            assert probe_data["status"] in ("fail", "error")


# ---------------------------------------------------------------------------
# 8. PYTHONHASHSEED recorded in WorkerResult, RewindSession, and fork_server ping
# ---------------------------------------------------------------------------


def test_pythonhashseed_recorded_in_session_and_fork_server(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    wr = WorkerResult(
        status="pass",
        exit_code=0,
        steps=1,
        virtual_time_ns=0,
        event_count=0,
        event_hash="sha256:" + "0" * 64,
        python_hash_seed="42",
    )
    assert wr.to_dict()["pythonHashSeed"] == "42"

    sess = _session(tmp_path / "sess", seed=0)
    res = sess.run(lambda: None)
    assert res.status == "pass"
    assert res.python_hash_seed == protocol.STARTUP_PYTHONHASHSEED

    out_stream = io.StringIO()
    in_stream = io.StringIO('{"op":"ping"}\n{"op":"shutdown"}\n')
    rc = fork_server.serve(in_stream, out_stream, project_root=tmp_path, allow_fork=False)
    assert rc == 0
    lines = [json.loads(line) for line in out_stream.getvalue().splitlines() if line.strip()]
    assert len(lines) == 2
    pong, shutdown = lines
    assert pong["type"] == "pong"
    assert "pythonHashSeed" in pong
    assert pong["pythonHashSeed"] == protocol.STARTUP_PYTHONHASHSEED
    assert shutdown["type"] == "shutdown"


# ---------------------------------------------------------------------------
# 9. Asyncio: register_asyncio_loop ungated & spin backoff
# ---------------------------------------------------------------------------


def test_asyncio_register_loop_ungated_and_spin_backoff(tmp_path: Path) -> None:
    # Part A: register_asyncio_loop ungated even with cancel_chaos=False
    sess = _session(
        tmp_path / "reg",
        seed=0,
        cancel_chaos=False,
        include_paths=[tmp_path, _TESTS_DIR],
    )
    tracked_counts: list[int] = []

    async def _check_reg() -> None:
        assert sess.scheduler is not None
        tracked_counts.append(len(sess.scheduler._tracked_asyncio_loops))

    res_reg = sess.run(_check_reg)
    assert res_reg.status == "pass"
    assert tracked_counts == [1] or (tracked_counts and tracked_counts[0] >= 1)

    # Part B: 30s clock-polling spin completes rapidly with geometric backoff
    async def _spin30() -> None:
        loop = asyncio.get_running_loop()
        done = asyncio.Event()
        loop.call_later(30.0, done.set)
        t0 = loop.time()
        while loop.time() < t0 + 30.0 and not done.is_set():
            await asyncio.sleep(0)

    res30 = _session(
        tmp_path / "spin30",
        seed=0,
        include_paths=[tmp_path, _TESTS_DIR],
        max_steps=20_000,
        timeout_virtual_ns=60_000_000_000,
    ).run(_spin30)
    assert res30.status == "pass"
    assert res30.steps < 10_000

    # Part C: short 50ms clock-polling spin does not overshoot into 5.0s timer
    fired: list[bool] = []
    elapsed_box: list[float] = []

    async def _spin50ms() -> None:
        loop = asyncio.get_running_loop()
        loop.call_later(5.0, fired.append, True)
        t0 = loop.time()
        while loop.time() < t0 + 0.05:
            await asyncio.sleep(0)
        elapsed_box.append(loop.time() - t0)

    res50 = _session(
        tmp_path / "spin50",
        seed=0,
        include_paths=[tmp_path, _TESTS_DIR],
    ).run(_spin50ms)
    assert res50.status == "pass"
    assert len(elapsed_box) == 1
    assert 0.05 <= elapsed_box[0] < 0.06
    assert fired == []


# ---------------------------------------------------------------------------
# 10. Asyncio eager_task_factory: pre-init actor VCs & no _active_asyncio_tasks leak
# ---------------------------------------------------------------------------


@pytest.mark.skipif(
    not hasattr(asyncio, "eager_task_factory"),
    reason="asyncio.eager_task_factory requires Python 3.12+",
)
def test_asyncio_eager_task_factory_preinit_actor_vcs_and_no_count_leak(
    tmp_path: Path,
) -> None:
    sess = _session(tmp_path, seed=0, detect_races=True)
    box = _SharedBox()

    async def _main() -> None:
        loop = asyncio.get_running_loop()
        loop.set_task_factory(asyncio.eager_task_factory)

        async def _sibling() -> None:
            await asyncio.sleep(0.01)

        sib = loop.create_task(_sibling())
        await asyncio.sleep(0)

        box.val = 10

        async def _eager_child() -> None:
            box.out = box.val + 5

        t = loop.create_task(_eager_child())
        assert t.done()
        await t
        assert box.out == 15
        await sib

    res = sess.run(_main)
    assert res.status == "pass"
    assert box.out == 15
    assert _race_events(tmp_path) == []
    assert sess.scheduler is not None
    assert sess.scheduler._saw_multiple_asyncio_tasks is True
    assert sess.scheduler._active_asyncio_tasks == 0


# ---------------------------------------------------------------------------
# 11. Condition: per-wakeup VC tickets (no cross-waiter leak)
# ---------------------------------------------------------------------------


def test_condition_per_wakeup_vc_tickets_no_cross_waiter_leak(tmp_path: Path) -> None:
    # Part A: threading.Condition
    thr_dir = tmp_path / "thr"
    box = _SharedBox()
    cond = threading.Condition()
    state = {"b_waiting": False, "go_b": False, "b_done": False, "c_waiting": False, "go_c": False}

    def _t_b() -> None:
        with cond:
            state["b_waiting"] = True
            while not state["go_b"]:
                cond.wait()
        _ = box.a
        with cond:
            state["b_done"] = True

    def _t_a() -> None:
        while not state["b_waiting"]:
            time.sleep(0)
        box.a = 1
        with cond:
            state["go_b"] = True
            cond.notify(1)

    def _t_c() -> None:
        while not state["b_done"]:
            time.sleep(0)
        with cond:
            state["c_waiting"] = True
            while not state["go_c"]:
                cond.wait()
        _ = box.a

    def _t_d() -> None:
        while not state["c_waiting"]:
            time.sleep(0)
        with cond:
            state["go_c"] = True
            cond.notify(1)

    def _main_thr() -> None:
        threads = [
            threading.Thread(target=_t_b),
            threading.Thread(target=_t_a),
            threading.Thread(target=_t_c),
            threading.Thread(target=_t_d),
        ]
        for t in threads:
            t.start()
        for t in threads:
            t.join()

    res_thr = _session(thr_dir, seed=0, detect_races=True).run(_main_thr)
    assert res_thr.status == "pass"
    thr_races = _race_events(thr_dir)
    assert any(".a" in str(ev.get("res", "")) for ev in thr_races), thr_races

    # Part B: asyncio.Condition per-waiter VC tickets (no monotonic _asyncio_sync_vcs leak)
    async_dir = tmp_path / "async"
    sess = _session(async_dir, seed=0, detect_races=True)

    async def _main_async() -> None:
        sched = sess.scheduler
        assert sched is not None
        loop = asyncio.get_running_loop()
        acond = asyncio.Condition()
        gate_b = loop.create_future()
        gate_c = loop.create_future()
        tickets_seen: dict[str, Any] = {}

        async def _waiter_b() -> None:
            await gate_b
            sched.on_asyncio_cond_wait_done(acond)
            with sched._sched_lock:
                caller = sched.get_managed_thread()
                assert caller is not None
                b_key = (caller.tid, sched._current_asyncio_task_num_locked())
                tickets_seen["b_vc_after"] = dict(sched._actor_vcs.get(b_key, {}))

        async def _waiter_c() -> None:
            await gate_c
            sched.on_asyncio_cond_wait_done(acond)
            with sched._sched_lock:
                caller = sched.get_managed_thread()
                assert caller is not None
                c_key = (caller.tid, sched._current_asyncio_task_num_locked())
                tickets_seen["c_vc_after"] = dict(sched._actor_vcs.get(c_key, {}))

        task_b = loop.create_task(_waiter_b())
        task_c = loop.create_task(_waiter_c())
        await asyncio.sleep(0)

        class _BoundCb:
            def __init__(self, owner: Any) -> None:
                self.__self__ = owner

            def __call__(self, _fut: Any) -> None:
                return None

        fut_b_bound = loop.create_future()
        fut_b_bound.add_done_callback(_BoundCb(task_b))
        fut_c_bound = loop.create_future()
        fut_c_bound.add_done_callback(_BoundCb(task_c))

        async def _notifier_a() -> None:
            # Advance notifier_a's actor VC before issuing ticket for task_b
            sched.on_asyncio_lock_release(object(), prefix="tmp_a", track_lockset=False)
            sched.on_asyncio_cond_notify(acond, [fut_b_bound])
            with sched._sched_lock:
                caller = sched.get_managed_thread()
                assert caller is not None
                tickets_seen["a_key"] = (caller.tid, sched._current_asyncio_task_num_locked())
                tickets_seen["b_ticket"] = sched._asyncio_cond_waiter_tickets.get(
                    (id(acond), id(task_b))
                )

        async def _notifier_d() -> None:
            sched.on_asyncio_cond_notify(acond, [fut_c_bound])
            with sched._sched_lock:
                tickets_seen["c_ticket"] = sched._asyncio_cond_waiter_tickets.get(
                    (id(acond), id(task_c))
                )

        ta = loop.create_task(_notifier_a())
        while not ta.done():
            await asyncio.sleep(0)
        assert tickets_seen["b_ticket"] is not None
        assert id(acond) not in sched._asyncio_hb_res_ids

        td = loop.create_task(_notifier_d())
        while not td.done():
            await asyncio.sleep(0)
        assert tickets_seen["c_ticket"] is not None
        # task_c's ticket must NOT carry notifier_a's actor clock
        a_actor_key = tickets_seen["a_key"]
        _, b_actor_map = tickets_seen["b_ticket"]
        _, c_actor_map = tickets_seen["c_ticket"]
        assert b_actor_map.get(a_actor_key, 0) >= 1
        assert a_actor_key not in c_actor_map

        fut_b_bound.set_result(False)
        fut_c_bound.set_result(False)
        gate_b.set_result(None)
        gate_c.set_result(None)
        await asyncio.gather(task_b, task_c, ta, td)

        assert (id(acond), id(task_b)) not in sched._asyncio_cond_waiter_tickets
        assert (id(acond), id(task_c)) not in sched._asyncio_cond_waiter_tickets
        assert tickets_seen["b_vc_after"].get(a_actor_key, 0) >= 1
        assert a_actor_key not in tickets_seen["c_vc_after"]

    res_async = sess.run(_main_async)
    assert res_async.status == "pass"


# ---------------------------------------------------------------------------
# 12. listdir_shuffle: Path.iterdir / glob / rglob are lazy (no eager blocking I/O)
# ---------------------------------------------------------------------------


def test_listdir_shuffle_path_iterdir_glob_rglob_lazy(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    data_dir = tmp_path / "files"
    data_dir.mkdir()
    for fname in ("a.txt", "b.txt", "c.txt"):
        (data_dir / fname).write_text(fname, encoding="utf-8")

    counts = {"iterdir": 0, "glob": 0, "rglob": 0}
    orig_iterdir = _orig.orig_Path_iterdir
    orig_glob = _orig.orig_Path_glob
    orig_rglob = _orig.orig_Path_rglob

    def _wrapped_iterdir(self: Path) -> Any:
        counts["iterdir"] += 1
        return orig_iterdir(self)

    def _wrapped_glob(self: Path, *args: Any, **kwargs: Any) -> Any:
        counts["glob"] += 1
        return orig_glob(self, *args, **kwargs)

    def _wrapped_rglob(self: Path, *args: Any, **kwargs: Any) -> Any:
        counts["rglob"] += 1
        return orig_rglob(self, *args, **kwargs)

    monkeypatch.setattr(_orig, "orig_Path_iterdir", _wrapped_iterdir)
    monkeypatch.setattr(_orig, "orig_Path_glob", _wrapped_glob)
    monkeypatch.setattr(_orig, "orig_Path_rglob", _wrapped_rglob)

    def _main() -> None:
        it1 = data_dir.iterdir()
        it2 = data_dir.glob("*.txt")
        it3 = data_dir.rglob("*.txt")
        assert counts == {"iterdir": 0, "glob": 0, "rglob": 0}

        out1 = list(it1)
        assert counts == {"iterdir": 1, "glob": 0, "rglob": 0}
        out2 = list(it2)
        assert counts == {"iterdir": 1, "glob": 1, "rglob": 0}
        out3 = list(it3)
        assert counts["iterdir"] == 1
        assert counts["rglob"] == 1
        assert counts["glob"] >= 1
        expected = {"a.txt", "b.txt", "c.txt"}
        assert {p.name for p in out1} == expected
        assert {p.name for p in out2} == expected
        assert {p.name for p in out3} == expected

    res = _session(tmp_path / "run", seed=0, listdir_shuffle=True).run(_main)
    assert res.status == "pass"


# ---------------------------------------------------------------------------
# 13. weakref.finalize: registered with atexit once & forwards class attrs
# ---------------------------------------------------------------------------


def test_weakref_finalize_registered_with_atexit_once(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    import weakref

    patch.install_patches()
    orig_flag = _orig.orig_weakref_finalize._registered_with_atexit
    orig_register = atexit.register
    calls: list[Any] = []

    def _spy_register(func: Any, *args: Any, **kwargs: Any) -> Any:
        calls.append(func)
        if not orig_flag:
            return orig_register(func, *args, **kwargs)
        return func

    class _WeakTarget:
        pass

    monkeypatch.setattr(atexit, "register", _spy_register)
    objs = [_WeakTarget() for _ in range(50)]
    fins: list[Any] = []
    try:
        _orig.orig_weakref_finalize._registered_with_atexit = False
        for obj in objs:
            fins.append(weakref.finalize(obj, lambda: None))

        assert len(calls) == 1
        assert _orig.orig_weakref_finalize._registered_with_atexit is True
        assert weakref.finalize._registered_with_atexit is True
        assert isinstance(fins[0], weakref.finalize) is True
    finally:
        for fin in fins:
            fin.detach()
        _orig.orig_weakref_finalize._registered_with_atexit = orig_flag


# ---------------------------------------------------------------------------
# 14. os.environ.get & time_machine reentrancy guard
# ---------------------------------------------------------------------------


def test_environ_get_time_machine_reentrancy_guard(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    # Part A: direct os.environ.get and `in` work under record_manifest=True without recursion
    run_a = tmp_path / "safe"
    monkeypatch.setenv("REWIND_WAVE_E_ENV", "ok")

    def _main_safe() -> None:
        assert os.environ.get("REWIND_WAVE_E_ENV", "fallback") == "ok"
        assert "REWIND_WAVE_E_ENV" in os.environ
        assert isinstance(os.environ.get("TZ", "UTC"), str)
        assert isinstance("TZ" in os.environ, bool)

    res_a = _session(run_a, seed=0, record_manifest=True).run(_main_safe)
    assert res_a.status == "pass"

    # Part B: simulated time_machine caller triggers reentrancy guard and skips manifest recording
    run_b = tmp_path / "tm"
    tm_ns: dict[str, Any] = {
        "__name__": "time_machine.core",
        "os": os,
        "patch": patch,
    }
    exec(
        "def _probe_unsafe():\n"
        "    return patch._is_env_hook_unsafe_reentrant('TZ')\n"
        "def _call_from_time_machine():\n"
        "    return _probe_unsafe(), os.environ.get('TZ')\n",
        tm_ns,
    )
    results_b: list[tuple[bool, Any]] = []

    def _main_tm() -> None:
        results_b.append(tm_ns["_call_from_time_machine"]())

    res_b = _session(run_b, seed=0, record_manifest=True).run(_main_tm)
    assert res_b.status == "pass"
    assert len(results_b) == 1
    assert results_b[0][0] is True
    manifest = json.loads((run_b / "manifest.json").read_text(encoding="utf-8"))
    assert "TZ" not in manifest.get("envReads", {})


# ---------------------------------------------------------------------------
# 15. queue.Queue.shutdown matches stdlib availability
# ---------------------------------------------------------------------------


def test_queue_shutdown_matches_stdlib_availability() -> None:
    assert hasattr(patch.RewindQueue, "shutdown") == hasattr(_orig.orig_Queue, "shutdown")
    patch.install_patches()
    assert hasattr(queue.Queue, "shutdown") == hasattr(_orig.orig_Queue, "shutdown")


# ---------------------------------------------------------------------------
# 16. SqlRowShuffler connection proxy row_factory, text_factory, and backup()
# ---------------------------------------------------------------------------


def test_sql_shuffling_connection_proxy_factories_and_backup() -> None:
    raw_src = sqlite3.connect(":memory:")
    raw_dst = sqlite3.connect(":memory:")
    try:
        shuffler = SqlRowShuffler(seed=7)
        src = shuffler.wrap_connection(raw_src)
        dst = shuffler.wrap_connection(raw_dst)

        src.execute("CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT)")
        src.execute("INSERT INTO items (id, name) VALUES (1, 'alpha'), (2, 'beta')")
        src.commit()

        src.row_factory = sqlite3.Row
        src.text_factory = bytes
        assert src.row_factory is sqlite3.Row
        assert src._conn.row_factory is sqlite3.Row
        assert src.text_factory is bytes
        assert src._conn.text_factory is bytes

        rows = src.execute("SELECT id, name FROM items ORDER BY id").fetchall()
        assert len(rows) == 2
        assert isinstance(rows[0], sqlite3.Row)
        assert isinstance(rows[0]["name"], bytes)
        assert [r["name"] for r in rows] == [b"alpha", b"beta"]

        src.text_factory = str
        src.execute("INSERT INTO items (id, name) VALUES (3, 'gamma')")
        src.commit()
        src.backup(dst)

        dst_rows = dst.execute("SELECT id, name FROM items ORDER BY id").fetchall()
        assert [(r[0], r[1]) for r in dst_rows] == [(1, "alpha"), (2, "beta"), (3, "gamma")]
    finally:
        raw_src.close()
        raw_dst.close()


# ---------------------------------------------------------------------------
# 17. os.stat preserves isinstance(stat_result) & macOS resolver FD filter
# ---------------------------------------------------------------------------


def test_os_stat_preserves_isinstance_stat_result_and_macos_resolver_fd_filter(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    stat_dir = tmp_path / "stat"
    observed: list[tuple[bool, bool, int]] = []

    def _main_stat() -> None:
        st = os.stat(tmp_path)
        observed.append(
            (
                isinstance(st, os.stat_result),
                isinstance(st.st_mtime, patch._TrackedNativeMtimeFloat),
                st.st_mode,
            )
        )

    res = _session(stat_dir, seed=0, detect_fragile_asserts=True).run(_main_stat)
    assert res.status == "pass"
    assert observed == [(True, True, _orig.orig_os_stat(tmp_path).st_mode)]

    assert RewindScheduler._is_macos_resolver_fd_name("/var/run/mDNSResponder") is True
    assert RewindScheduler._is_macos_resolver_fd_name("[ctl com.apple.netsrc]") is True
    assert RewindScheduler._is_macos_resolver_fd_name("/tmp/user_leaked.txt") is False

    sched_sess = _session(tmp_path / "sched", seed=0)

    def _check_fd_filter() -> None:
        sched = sched_sess.scheduler
        assert sched is not None
        monkeypatch.setattr(sys, "platform", "darwin")
        monkeypatch.setattr(
            sched,
            "_run_unpatched_command",
            lambda *args, **kwargs: (
                0,
                "f10\nn/var/run/mDNSResponder\nf11\nn[ctl com.apple.netsrc]\nf12\nn/tmp/real_leak.txt\n",
            ),
        )
        assert sched._filter_macos_resolver_fds({10, 11, 12}) == {12}

    fd_res = sched_sess.run(_check_fd_filter)
    assert fd_res.status == "pass"


# ---------------------------------------------------------------------------
# 18. cancel_chaos excludes pytest, pluggy, and anyio._backends harness frames
# ---------------------------------------------------------------------------


def test_cancel_chaos_excludes_pytest_pluggy_and_anyio_backends_harness_frames(
    tmp_path: Path,
) -> None:
    def _compile_coro_fn(mod_name: str, filename: str, fn_name: str) -> Any:
        ns: dict[str, Any] = {"__name__": mod_name}
        code = compile(
            f"async def {fn_name}(fut):\n    return await fut\n",
            filename,
            "exec",
        )
        exec(code, ns)
        return ns[fn_name]

    pytest_fn = _compile_coro_fn("_pytest.runner", "/site-packages/_pytest/runner.py", "pytest_run")
    pluggy_fn = _compile_coro_fn("pluggy._callers", "/site-packages/pluggy/_callers.py", "pluggy_call")
    anyio_fn = _compile_coro_fn(
        "anyio._backends._asyncio", "/site-packages/anyio/_backends/_asyncio.py", "anyio_root"
    )
    user_fn = _compile_coro_fn("my_app.worker", "/tmp/my_app/worker.py", "user_work")

    sess = _session(tmp_path / "cancel_chaos", seed=0, cancel_chaos=False)

    async def _main() -> None:
        sched = sess.scheduler
        assert sched is not None
        loop = asyncio.get_running_loop()
        gate = loop.create_future()

        pytest_task = loop.create_task(pytest_fn(gate))
        pluggy_task = loop.create_task(pluggy_fn(gate))
        anyio_task = loop.create_task(anyio_fn(gate))
        user_task = loop.create_task(user_fn(gate))
        await asyncio.sleep(0)

        try:
            assert patch._is_cancel_chaos_harness_task(pytest_task) is True
            assert patch._is_cancel_chaos_harness_task(pluggy_task) is True
            assert patch._is_cancel_chaos_harness_task(anyio_task) is True
            assert patch._is_cancel_chaos_harness_task(user_task) is False

            assert RewindScheduler._is_cancel_chaos_excluded_task(pytest_task) is True
            assert RewindScheduler._is_cancel_chaos_excluded_task(pluggy_task) is True
            assert RewindScheduler._is_cancel_chaos_excluded_task(anyio_task) is True
            assert RewindScheduler._is_cancel_chaos_excluded_task(user_task) is False

            sched.cancel_chaos = True
            for _ in range(20):
                sched.maybe_asyncio_cancel_chaos(loop, [pytest_task, pluggy_task, anyio_task])
            sched.cancel_chaos = False

            assert not pytest_task.cancelled()
            assert not pluggy_task.cancelled()
            assert not anyio_task.cancelled()
            assert sched._chaos_cancel_count == 0
        finally:
            gate.set_result(None)
            await asyncio.gather(
                pytest_task, pluggy_task, anyio_task, user_task, return_exceptions=True
            )

    res = sess.run(_main)
    assert res.status == "pass"


# ---------------------------------------------------------------------------
# 19. WorkerResult: validCompletion & structured firstBlocker schema
# ---------------------------------------------------------------------------


def test_worker_result_valid_completion_and_first_blocker_schema(tmp_path: Path) -> None:
    # 1. Normal target assertion failure (status == "fail", target_reached=True)
    sess = RewindSession(
        run_dir=tmp_path / "fail",
        seed=0,
        suppress_exceptions=True,
        track_target_reached=True,
        include_paths=[_TESTS_DIR],
    )

    def _target_fail() -> None:
        sess.mark_target_reached("test_fail")
        assert False, "boom"

    res = sess.run(_target_fail)
    assert res.status == "fail"
    assert res.valid_completion is True
    assert res.first_blocker is None
    d = res.to_dict()
    assert d["validCompletion"] is True
    assert "firstBlocker" not in d

    # 2. Setup blocker before target entry (target_reached=False with failure)
    sess2 = RewindSession(
        run_dir=tmp_path / "setup_blocker",
        seed=0,
        suppress_exceptions=True,
        track_target_reached=True,
        include_paths=[_TESTS_DIR],
    )

    def _target_setup_error() -> None:
        raise RuntimeError("import/setup failed")

    res2 = sess2.run(_target_setup_error)
    assert res2.status == "fail"
    assert res2.valid_completion is False
    assert isinstance(res2.first_blocker, dict)
    assert res2.first_blocker["phase"] == "setup"
    assert "import/setup failed" in res2.first_blocker["message"]
    assert res2.first_blocker.get("exceptionType") == "RuntimeError"
    d2 = res2.to_dict()
    assert d2["validCompletion"] is False
    assert isinstance(d2["firstBlocker"], dict)
    assert d2["firstBlocker"]["phase"] == "setup"
    assert "import/setup failed" in d2["firstBlocker"]["message"]


# ---------------------------------------------------------------------------
# 20. _RewindDatetime / _RewindDate plain & delegating isinstance & JSON
# ---------------------------------------------------------------------------


def test_rewind_datetime_plain_and_delegating_isinstance_and_json_roundtrip(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    import datetime

    # 1. Static class hierarchy & freezegun plain-metaclass compatibility
    assert issubclass(patch._RewindDatetime, patch._RewindDate)
    assert issubclass(patch._RewindDatetimePlain, patch._RewindDatePlain)
    assert type(patch._RewindDatetimePlain) is type
    assert type(patch._RewindDatePlain) is type

    def _verify_datetime_contract() -> None:
        dt_ctor = datetime.datetime(2024, 5, 1, 12, 0, tzinfo=datetime.timezone.utc)
        dt_now = datetime.datetime.now(datetime.timezone.utc)
        dt_today = datetime.datetime.today()
        d_today = datetime.date.today()

        assert issubclass(datetime.datetime, datetime.date) is True
        assert isinstance(dt_ctor, datetime.date) is True
        assert isinstance(dt_now, datetime.date) is True
        assert isinstance(dt_today, datetime.date) is True
        assert isinstance(d_today, datetime.date) is True
        assert isinstance(dt_now.date(), datetime.date) is True

        bound_date = datetime.date

        def _apscheduler_json_default(obj: Any) -> Any:
            if isinstance(obj, bound_date):
                return obj.isoformat()
            if hasattr(obj, "__getstate__"):
                # Mirrors apscheduler._marshalling.unmarshal_object: cls.__new__(cls)
                # which fails with TypeError("function missing required argument 'year'") if reached!
                raise AssertionError(
                    f"datetime/date fell through to generic __getstate__ marshalling: {type(obj)!r}"
                )
            raise TypeError(f"Not JSON serializable: {type(obj)!r}")

        payload = {"dt_now": dt_now, "dt_ctor": dt_ctor, "d_today": d_today}
        encoded = json.dumps(payload, default=_apscheduler_json_default)
        decoded = json.loads(encoded)
        assert decoded == {
            "dt_now": dt_now.isoformat(),
            "dt_ctor": dt_ctor.isoformat(),
            "d_today": d_today.isoformat(),
        }

    # 2. Check under BOTH plain and delegating modes, outside and inside RewindSession
    for mode_name, use_plain in (("plain", True), ("delegating", False)):
        patch.uninstall_patches()
        monkeypatch.setattr(patch, "_should_use_plain_datetime", lambda _p=use_plain: _p)
        patch.install_patches()
        try:
            _verify_datetime_contract()
            res = _session(tmp_path / f"dt_{mode_name}", seed=0).run(
                _verify_datetime_contract
            )
            assert res.status == "pass"
        finally:
            patch.uninstall_patches()
