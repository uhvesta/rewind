"""Regression tests for Wave M Carbon Python findings (M-PY-01..12)."""

from __future__ import annotations

import asyncio
import importlib.util
import json
import os
import shutil
import socket
import struct
import subprocess
import sys
import sysconfig
import threading
import time
import weakref
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest

from rewindpy import (
    _orig,
    capsule_v2,
    detectors_sota,
    monitor,
    patch,
    protocol,
    runtime,
    worker,
)
from rewindpy.capsule_v2 import (
    CAPSULE_V2_MAGIC,
    CAPSULE_V2_VERSION,
    SLAB_TAG_SITE_TABLE,
    CapsuleV2,
    CapsuleV2Recorder,
    ClockRngEntry,
    ClockRngKind,
    SyncOpKind,
    SyncRingEntry,
    WireDirection,
    WireFrame,
    WireProtocol,
)
from rewindpy.detectors_sota import (
    NetReplayDivergenceError,
    SotaRuntimeConfig,
    WireFrameNetController,
    get_active_wire_controller,
    get_sota_config,
    reset_sota_detectors,
    set_sota_config,
    sota_context,
)
from rewindpy.monitor import RewindMonitor
from rewindpy.protocol import (
    EventWriter,
    ProbeOutcome,
    ScheduleWriter,
    WorkerConfig,
    invalidate_probe_outcome,
    read_probe_outcome,
    write_probe_outcome,
)
from rewindpy.runtime import RewindSession
from rewindpy.scheduler import RewindScheduler, get_active_scheduler


@pytest.fixture(autouse=True)
def _clean_wave_m_state():
    was_patched = patch._PATCHED
    prev_sota = get_sota_config()
    prev_rec = capsule_v2.get_active_capsule_recorder()
    patch.uninstall_patches()
    reset_sota_detectors()
    set_sota_config(SotaRuntimeConfig())
    get_active_wire_controller().clear()
    capsule_v2.set_active_capsule_recorder(None)
    try:
        yield
    finally:
        capsule_v2.set_active_capsule_recorder(prev_rec)
        try:
            reset_sota_detectors()
            set_sota_config(prev_sota)
        except Exception:
            set_sota_config(SotaRuntimeConfig())
        get_active_wire_controller().clear()
        patch.uninstall_patches()
        if was_patched:
            patch.install_patches()


def _make_sched(tmp_path: Path, *, seed: int = 1, detect_races: bool = False) -> RewindScheduler:
    return RewindScheduler(
        mode="run",
        strategy="pct",
        seed=seed,
        depth=2,
        max_steps=50_000,
        timeout_virtual_ns=5_000_000_000,
        schedule_writer=ScheduleWriter(tmp_path / "schedule.bin", seed=seed),
        event_writer=EventWriter(tmp_path / "events.jsonl"),
        detect_races=detect_races,
        unmanaged_block_ms=0,
        record_manifest=False,
    )


def _compile_fresh_native_so(tmp_path: Path, name: str = "rewindpy_native_m") -> Path:
    repo_root = Path(__file__).resolve().parents[2]
    c_src = repo_root / "python" / "native" / "rewindpy_native.c"
    if not c_src.exists():
        so_src = repo_root / "bazel-bin" / "python" / "rewindpy_native.so"
        if so_src.exists():
            ext_suffix = sysconfig.get_config_var("EXT_SUFFIX") or ".so"
            copied_so = tmp_path / f"{name}{ext_suffix}"
            shutil.copy2(so_src, copied_so)
            return copied_so
        pytest.skip("rewindpy_native.c / .so unavailable inside Bazel sandbox runfiles")

    cc = os.environ.get("CC") or shutil.which("cc") or shutil.which("clang") or shutil.which("gcc")
    if not cc:
        pytest.skip("C compiler unavailable for compiling rewindpy_native.c")

    inc = sysconfig.get_path("include")
    if not inc or not Path(inc, "Python.h").exists():
        pytest.skip("Python.h headers unavailable")

    ext_suffix = sysconfig.get_config_var("EXT_SUFFIX") or ".so"
    out_so = tmp_path / f"{name}{ext_suffix}"
    cmd = [
        cc,
        "-std=c11",
        "-O2",
        "-Wall",
        "-Wextra",
        "-Werror",
        "-shared",
        f"-I{inc}",
        str(c_src),
        "-o",
        str(out_so),
    ]
    if sys.platform == "darwin":
        cmd.extend(["-undefined", "dynamic_lookup"])
    else:
        cmd.append("-fPIC")
    subprocess.run(cmd, check=True, capture_output=True, text=True)
    return out_so


# ---------------------------------------------------------------------------
# M-PY-01: _without_pytest() setup/teardown_function and coro/gen hooks
# ---------------------------------------------------------------------------


def test_m_py_01_without_pytest_lifecycle_hooks_module_and_coro_gen(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, recwarn: pytest.WarningsRecorder
) -> None:
    (tmp_path / "m_py_01_mod_hooks.py").write_text(
        """
EVENTS = []

async def setup_function(fn):
    EVENTS.append(("setup_fn_async", fn.__name__))

async def teardown_function(fn):
    EVENTS.append(("teardown_fn_async", fn.__name__))

def test_sync():
    EVENTS.append(("body", "test_sync"))

async def test_async():
    EVENTS.append(("body", "test_async"))

def test_wrapped_coro():
    async def _inner():
        EVENTS.append(("body", "test_wrapped_coro"))
    return _inner()

def test_failing():
    EVENTS.append(("body", "test_failing"))
    assert False, "boom"
""",
        encoding="utf-8",
    )
    (tmp_path / "m_py_01_gen_hooks.py").write_text(
        """
EVENTS = []

def setup_function():
    EVENTS.append("mod_gen_setup_1")
    yield
    EVENTS.append("mod_gen_setup_2")

def teardown_function():
    EVENTS.append("mod_gen_td_1")
    yield
    EVENTS.append("mod_gen_td_2")

def test_fn():
    EVENTS.append("mod_body")

class Suite:
    async def setup_method(self, method):
        EVENTS.append(("suite_async_setup", method.__name__))

    async def teardown_method(self, method):
        EVENTS.append(("suite_async_td", method.__name__))

    def test_sync_m(self):
        EVENTS.append(("suite_body", "sync"))

    async def test_async_m(self):
        EVENTS.append(("suite_body", "async"))

class GenSuite:
    def setup_method(self, method):
        EVENTS.append(("gen_setup_1", method.__name__))
        yield
        EVENTS.append(("gen_setup_2", method.__name__))

    def teardown_method(self, method):
        EVENTS.append(("gen_td_1", method.__name__))
        yield
        EVENTS.append(("gen_td_2", method.__name__))

    def test_m(self):
        EVENTS.append("gen_body")

class AsyncGenSuite:
    async def setup_method(self):
        EVENTS.append("agen_setup_1")
        yield
        EVENTS.append("agen_setup_2")

    def teardown_method(self):
        async def _td():
            EVENTS.append("ret_coro_td")
        return _td()

    def test_m(self):
        EVENTS.append("agen_body")

class FailingSetupSuite:
    async def setup_method(self, method):
        EVENTS.append("failing_setup")
        raise RuntimeError("setup boom")

    def teardown_method(self, method):
        EVENTS.append("should_not_teardown")

    def test_m(self):
        EVENTS.append("should_not_run")
""",
        encoding="utf-8",
    )
    monkeypatch.syspath_prepend(str(tmp_path))

    # 1. Module-level setup_function / teardown_function for sync, async, wrapped coro, and failing tests.
    for name, exp_status in (
        ("test_sync", "pass"),
        ("test_async", "pass"),
        ("test_wrapped_coro", "pass"),
        ("test_failing", "fail"),
    ):
        sys.modules.pop("m_py_01_mod_hooks", None)
        fn, inc = worker._without_pytest(f"m_py_01_mod_hooks.py::{name}", tmp_path)
        res = RewindSession(
            run_dir=tmp_path / f"mod_{name}",
            seed=1,
            include_paths=inc,
            project_root=tmp_path,
            track_target_reached=True,
        ).run(fn)
        assert res.status == exp_status, (name, res.failure)
        assert res.target_reached is True
        assert sys.modules["m_py_01_mod_hooks"].EVENTS == [
            ("setup_fn_async", name),
            ("body", name),
            ("teardown_fn_async", name),
        ]

    # 2. Bare module invocation via _build_target_callable when pytest is absent runs tests + hooks.
    sys.modules.pop("m_py_01_gen_hooks", None)
    monkeypatch.setattr(worker.importlib.util, "find_spec", lambda _name: None)
    fn_mod, inc_mod = worker._build_target_callable(
        SimpleNamespace(target_kind="pytest", target="m_py_01_gen_hooks.py::test_fn"),
        tmp_path,
    )
    res_mod = RewindSession(
        run_dir=tmp_path / "gen_mod_fn",
        seed=1,
        include_paths=inc_mod,
        project_root=tmp_path,
        track_target_reached=True,
    ).run(fn_mod)
    assert res_mod.status == "pass", res_mod.failure
    assert sys.modules["m_py_01_gen_hooks"].EVENTS == [
        "mod_gen_setup_1",
        "mod_gen_setup_2",
        "mod_body",
        "mod_gen_td_1",
        "mod_gen_td_2",
    ]

    # 3. Class async setup_method/teardown_method on both sync and async test methods.
    for mname, tag in (("test_sync_m", "sync"), ("test_async_m", "async")):
        sys.modules["m_py_01_gen_hooks"].EVENTS.clear()
        fn_s, inc_s = worker._without_pytest(f"m_py_01_gen_hooks.py::Suite::{mname}", tmp_path)
        res_s = RewindSession(
            run_dir=tmp_path / f"suite_{mname}",
            seed=1,
            include_paths=inc_s,
            project_root=tmp_path,
            track_target_reached=True,
        ).run(fn_s)
        assert res_s.status == "pass", res_s.failure
        assert sys.modules["m_py_01_gen_hooks"].EVENTS == [
            ("suite_async_setup", mname),
            ("suite_body", tag),
            ("suite_async_td", mname),
        ]

    # 4. Generator setup_method/teardown_method.
    sys.modules["m_py_01_gen_hooks"].EVENTS.clear()
    fn_g, inc_g = worker._without_pytest("m_py_01_gen_hooks.py::GenSuite::test_m", tmp_path)
    res_g = RewindSession(
        run_dir=tmp_path / "gen_suite",
        seed=1,
        include_paths=inc_g,
        project_root=tmp_path,
        track_target_reached=True,
    ).run(fn_g)
    assert res_g.status == "pass", res_g.failure
    assert sys.modules["m_py_01_gen_hooks"].EVENTS == [
        ("gen_setup_1", "test_m"),
        ("gen_setup_2", "test_m"),
        "gen_body",
        ("gen_td_1", "test_m"),
        ("gen_td_2", "test_m"),
    ]

    # 5. Async generator setup_method + returned coroutine teardown_method.
    sys.modules["m_py_01_gen_hooks"].EVENTS.clear()
    fn_ag, inc_ag = worker._without_pytest("m_py_01_gen_hooks.py::AsyncGenSuite::test_m", tmp_path)
    res_ag = RewindSession(
        run_dir=tmp_path / "agen_suite",
        seed=1,
        include_paths=inc_ag,
        project_root=tmp_path,
        track_target_reached=True,
    ).run(fn_ag)
    assert res_ag.status == "pass", res_ag.failure
    assert sys.modules["m_py_01_gen_hooks"].EVENTS == [
        "agen_setup_1",
        "agen_setup_2",
        "agen_body",
        "ret_coro_td",
    ]

    # 6. Failing async setup_method prevents body & teardown and keeps target_reached=False.
    sys.modules["m_py_01_gen_hooks"].EVENTS.clear()
    fn_fs, inc_fs = worker._without_pytest("m_py_01_gen_hooks.py::FailingSetupSuite::test_m", tmp_path)
    res_fs = RewindSession(
        run_dir=tmp_path / "fail_setup",
        seed=1,
        include_paths=inc_fs,
        project_root=tmp_path,
        track_target_reached=True,
    ).run(fn_fs)
    assert res_fs.status == "fail"
    assert res_fs.target_reached is False
    assert sys.modules["m_py_01_gen_hooks"].EVENTS == ["failing_setup"]
    assert [w for w in recwarn if "never awaited" in str(w.message)] == []


# ---------------------------------------------------------------------------
# M-PY-02: execute_worker_config() invalidates stale probeOutcomePath early
# ---------------------------------------------------------------------------


def _make_worker_cfg(
    *,
    run_id: str,
    run_dir: Path,
    target: str,
    project_root: Path,
    target_kind: str = "auto",
    protocol_version: int | None = None,
    probe_outcome_path: Path | None = None,
    probe_outcome_slot: int = 0,
) -> WorkerConfig:
    return WorkerConfig(
        run_id=run_id,
        run_dir=run_dir,
        mode="run",
        strategy="pct",
        seed=1,
        depth=2,
        max_steps=50_000,
        timeout_virtual_ns=5_000_000_000,
        fork_from_step=None,
        parent_schedule_path=None,
        parent_events_path=None,
        target=target,
        target_kind=target_kind,
        preempt_on="shared-op",
        debug=False,
        unmanaged_block_ms=0,
        project_root=project_root,
        protocol_version=protocol_version,
        probe_outcome_path=probe_outcome_path,
        probe_outcome_slot=probe_outcome_slot,
    )


def test_m_py_02_execute_worker_config_invalidates_stale_probe_outcome_on_early_errors(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    po_path = tmp_path / ".probe_outcome.bin"
    stale_pass = ProbeOutcome(
        status="pass",
        exit_code=0,
        steps=42,
        virtual_time_ns=100,
        event_count=5,
        flags=0,
        event_hash_bytes=b"\x11" * 32,
        seed=9,
    )

    def _seed_slots() -> None:
        write_probe_outcome(po_path, stale_pass, slot_index=0)
        write_probe_outcome(po_path, stale_pass, slot_index=1)

    # 1. Invalid protocol version -> harness_error, slot 1 invalidated, slot 0 untouched.
    _seed_slots()
    run1 = tmp_path / "run_proto"
    run1.mkdir()
    cfg1 = _make_worker_cfg(
        run_id="r1",
        run_dir=run1,
        target="nonexistent.py::test_x",
        project_root=tmp_path,
        protocol_version=999,
        probe_outcome_path=po_path,
        probe_outcome_slot=1,
    )
    res1 = worker.execute_worker_config(cfg1, write_result=True)
    assert res1.status == "harness_error"
    assert json.loads((run1 / ".worker_result.json").read_text())["status"] == "harness_error"
    with pytest.raises(ValueError, match="Invalid ProbeOutcome magic"):
        read_probe_outcome(po_path, slot_index=1)
    assert read_probe_outcome(po_path, slot_index=0).status == "pass"

    # 2. _build_target_callable failure (e.g. malformed target / missing script) -> harness_error, slot 1 invalidated.
    _seed_slots()
    run2 = tmp_path / "run_target"
    run2.mkdir()
    cfg2 = _make_worker_cfg(
        run_id="r2",
        run_dir=run2,
        target='unclosed "quote',
        target_kind="pytest",
        project_root=tmp_path,
        probe_outcome_path=po_path,
        probe_outcome_slot=1,
    )
    res2 = worker.execute_worker_config(cfg2, write_result=True)
    assert res2.status == "harness_error"
    with pytest.raises(ValueError, match="Invalid ProbeOutcome magic"):
        read_probe_outcome(po_path, slot_index=1)

    # 3. worker.main() early config parse failure also invalidates stale probeOutcomePath.
    _seed_slots()
    run4 = tmp_path / "run_main_cfg_err"
    run4.mkdir()
    bad_cfg_path = run4 / "bad_cfg.json"
    bad_cfg_path.write_text(
        json.dumps(
            {
                "runId": "r4",
                "runDir": str(run4),
                "target": "any.py",
                "strategy": "bogus_invalid_strategy",
                "probeOutcomePath": str(po_path),
                "probeOutcomeSlot": 1,
            }
        ),
        encoding="utf-8",
    )
    rc = worker.main([str(bad_cfg_path)])
    assert rc == 1
    assert json.loads((run4 / ".worker_result.json").read_text())["status"] == "harness_error"
    with pytest.raises(ValueError, match="Invalid ProbeOutcome magic"):
        read_probe_outcome(po_path, slot_index=1)
    assert read_probe_outcome(po_path, slot_index=0).status == "pass"

    # 4. install_patches failure -> harness_error, slot 1 invalidated.
    _seed_slots()
    run3 = tmp_path / "run_patch"
    run3.mkdir()
    monkeypatch.setattr(worker, "install_patches", lambda **_kw: (_ for _ in ()).throw(RuntimeError("patch boom")))
    cfg3 = _make_worker_cfg(
        run_id="r3",
        run_dir=run3,
        target="any.py",
        project_root=tmp_path,
        probe_outcome_path=po_path,
        probe_outcome_slot=1,
    )
    res3 = worker.execute_worker_config(cfg3, write_result=True)
    assert res3.status == "harness_error"
    with pytest.raises(ValueError, match="Invalid ProbeOutcome magic"):
        read_probe_outcome(po_path, slot_index=1)


# ---------------------------------------------------------------------------
# M-PY-03: PEP 669 keeps instruction monitoring armed while unjoined threads exist
# ---------------------------------------------------------------------------


def test_m_py_03_pep669_stays_armed_while_unjoined_finished_threads_exist(tmp_path: Path) -> None:
    if hasattr(sys, "monitoring"):
        api = sys.monitoring
        sched_mock = SimpleNamespace(
            watchdog_ident=None,
            live_thread_count=2,
            gc_chaos=False,
            detect_races=True,
            detect_check_then_act=False,
            _in_turbo_prefix=False,
            conflict_sites=(),
            _next_tid=2,
            _active_asyncio_tasks=0,
            _saw_multiple_asyncio_tasks=False,
            _has_unjoined_finished_threads=True,
            _progress_counter=0,
            _sched_lock_owner_tid=None,
            _sched_lock=None,
            _os_to_managed={_orig.orig_get_ident(): 0},
            is_managed_os_thread=lambda ident: ident == _orig.orig_get_ident(),
            yield_point=lambda **_kw: None,
            alloc_race_obj_id=lambda o, _p="obj": f"obj:{id(o)}",
            record_mem_access=lambda *_a, **_kw: None,
        )

        def _probe(box: Any) -> Any:
            return box.val

        mon = RewindMonitor(sched_mock, include_paths=[__file__])  # type: ignore[arg-type]
        mon.start()
        try:
            tid = mon._tool_id
            assert tid is not None
            _probe(SimpleNamespace(val=1))
            assert _probe.__code__ in mon._tracked_user_codes
            assert api.get_local_events(tid, _probe.__code__) & api.events.INSTRUCTION

            # Thread finished without join: live_thread_count -> 1, _has_unjoined_finished_threads=True.
            sched_mock.live_thread_count = 1
            mon.on_concurrency_epoch_changed(False)
            assert mon._concurrent_epoch is True
            assert api.get_local_events(tid, _probe.__code__) & api.events.INSTRUCTION
            assert mon._can_skip_race_check() is False

            # After join clears _has_unjoined_finished_threads, monitoring can disarm.
            sched_mock._has_unjoined_finished_threads = False
            mon.on_concurrency_epoch_changed(False)
            assert mon._concurrent_epoch is False
            assert api.get_local_events(tid, _probe.__code__) == 0
        finally:
            mon.stop()

    # End-to-end race detection in a newly invoked function after child exited unjoined.
    observed_states: list[tuple[bool, bool, bool]] = []

    def _program() -> None:
        box = SimpleNamespace(val=0)

        def _writer() -> None:
            box.val = 42

        def _post_exit_reader(target_box: Any) -> int:
            return target_box.val

        t = threading.Thread(target=_writer)
        t.start()
        # Wait for child to finish via polling without calling join() (no happens-before edge).
        while t.is_alive():
            time.sleep(0.001)

        sched = get_active_scheduler()
        assert sched is not None
        mon = sched._monitor
        assert mon is not None
        observed_states.append(
            (
                sched._has_unjoined_finished_threads,
                sched._last_concurrent_epoch,
                mon._concurrent_epoch,
            )
        )
        assert _post_exit_reader(box) == 42

        t.join()
        observed_states.append(
            (
                sched._has_unjoined_finished_threads,
                sched._last_concurrent_epoch,
                mon._concurrent_epoch,
            )
        )

    run_dir = tmp_path / "m03_sess"
    res = RewindSession(
        run_dir=run_dir,
        seed=1,
        detect_races=True,
        suppress_exceptions=False,
    ).run(_program)
    assert res.status == "pass", res.failure
    assert observed_states == [
        (True, True, True),
        (False, False, False),
    ]
    events = [json.loads(line) for line in (run_dir / "events.jsonl").read_text().splitlines()]
    assert any(ev.get("op") == "diag.data_race" for ev in events), events


# ---------------------------------------------------------------------------
# M-PY-04: Native module declares Py_MOD_MULTIPLE_INTERPRETERS_NOT_SUPPORTED
# ---------------------------------------------------------------------------


def test_m_py_04_native_module_subinterpreter_guard(tmp_path: Path) -> None:
    so_path = _compile_fresh_native_so(tmp_path, name="rewindpy_native_subinterp")
    subinterp_script = f"""
import importlib.util
import sys

so_path = {str(so_path)!r}
spec = importlib.util.spec_from_file_location("_native", so_path)
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)
assert mod.is_native() is True

interp_mod = None
for name in ("concurrent.interpreters", "interpreters", "_interpreters"):
    try:
        interp_mod = __import__(name, fromlist=["create"])
        break
    except Exception:
        pass

if sys.version_info >= (3, 12):
    assert interp_mod is not None, "expected subinterpreter module on Python >= 3.12"
if interp_mod is not None:
    code_str = (
        "import importlib.util\\n"
        f"spec = importlib.util.spec_from_file_location('_native', {{so_path!r}})\\n"
        "mod = importlib.util.module_from_spec(spec)\\n"
        "spec.loader.exec_module(mod)\\n"
    )
    if hasattr(interp_mod, "create"):
        if interp_mod.__name__ == "_interpreters":
            interp_id = interp_mod.create()
            try:
                err = interp_mod.run_string(interp_id, code_str)
                assert err is not None, "subinterpreter unexpectedly loaded _native"
                assert "ImportError" in str(err) or "subinterpreter" in str(err).lower(), err
            finally:
                interp_mod.destroy(interp_id)
        else:
            interp = interp_mod.create()
            try:
                try:
                    interp.exec(code_str)
                except Exception as exc:
                    assert "ImportError" in repr(exc) or "subinterpreter" in str(exc).lower(), repr(exc)
                else:
                    raise AssertionError("subinterpreter unexpectedly loaded _native")
            finally:
                interp.close()

# Main interpreter watcher continues functioning properly.
tbl = mod.RewindBitmapTable()
ns = {{}}
exec("def _probe(x):\\n    return x.v\\n", ns)
co = ns.pop("_probe").__code__
ns.clear()
tbl.set_code_bitmap(co, b"\\x01" * 16)
assert tbl.lookup_action(co, 0) == 1
wr = __import__("weakref").ref(co)
del co
__import__("gc").collect()
assert wr() is None
"""
    proc = subprocess.run(
        [sys.executable, "-c", subinterp_script],
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert proc.returncode == 0, proc.stdout + proc.stderr


# ---------------------------------------------------------------------------
# M-PY-05: Barrier next-gen timeout/abort does not break released prev-gen waiters
# ---------------------------------------------------------------------------


def test_m_py_05_barrier_next_gen_timeout_and_abort_preserve_released_waiters(tmp_path: Path) -> None:
    patch.install_patches()

    # 1. Timeout in gen 1 immediately after releasing gen 0 must NOT break gen 0 waiter.
    def timeout_program() -> None:
        barrier = threading.Barrier(2)
        results: dict[str, Any] = {}

        def waiter_t0() -> None:
            results["t0"] = barrier.wait(timeout=2.0)

        def releaser_t1() -> None:
            results["t1_gen0"] = barrier.wait(timeout=2.0)
            try:
                results["t1_gen1"] = barrier.wait(timeout=0.0)
            except threading.BrokenBarrierError:
                results["t1_gen1"] = "broken_gen1"

        t0 = threading.Thread(target=waiter_t0)
        t1 = threading.Thread(target=releaser_t1)
        t0.start()
        t1.start()
        t0.join()
        t1.join()

        assert sorted((results["t0"], results["t1_gen0"])) == [0, 1]
        assert results["t1_gen1"] == "broken_gen1"
        assert barrier.broken is True

    for seed in range(6):
        res_to = RewindSession(
            run_dir=tmp_path / f"m05_to_{seed}",
            seed=seed,
            detect_races=True,
            suppress_exceptions=False,
        ).run(timeout_program)
        assert res_to.status == "pass", (seed, res_to.failure)

    # 2. barrier.abort() in gen 1 before gen 0 waiter resumes must NOT break gen 0 waiter.
    def abort_program() -> None:
        barrier = threading.Barrier(2)
        results: dict[str, Any] = {}

        def waiter_t0() -> None:
            results["t0"] = barrier.wait(timeout=2.0)

        def releaser_t1() -> None:
            results["t1_gen0"] = barrier.wait(timeout=2.0)
            barrier.abort()
            try:
                barrier.wait(timeout=0.1)
            except threading.BrokenBarrierError:
                results["t1_gen1"] = "broken_gen1"

        t0 = threading.Thread(target=waiter_t0)
        t1 = threading.Thread(target=releaser_t1)
        t0.start()
        t1.start()
        t0.join()
        t1.join()

        assert sorted((results["t0"], results["t1_gen0"])) == [0, 1]
        assert results["t1_gen1"] == "broken_gen1"
        assert barrier.broken is True

    for seed in range(6):
        res_ab = RewindSession(
            run_dir=tmp_path / f"m05_ab_{seed}",
            seed=seed,
            detect_races=True,
            suppress_exceptions=False,
        ).run(abort_program)
        assert res_ab.status == "pass", (seed, res_ab.failure)


# ---------------------------------------------------------------------------
# M-PY-06: Preconstructed nested & reentered RewindSession rejected in __enter__
# ---------------------------------------------------------------------------


def test_m_py_06_preconstructed_nested_rewind_session_rejected_in_enter(tmp_path: Path) -> None:
    s1 = RewindSession(run_dir=tmp_path / "s1", seed=1, suppress_exceptions=False)
    s2 = RewindSession(run_dir=tmp_path / "s2", seed=2, suppress_exceptions=False)

    with s1:
        with pytest.raises(RuntimeError, match="Nested RewindSession"):
            with s2:
                pytest.fail("s2 body must not run")
        with pytest.raises(RuntimeError, match="Nested RewindSession"):
            with s1:
                pytest.fail("reentered s1 body must not run")
        assert runtime.get_active_session() is s1
        assert s2.scheduler is None
        assert s2.monitor is None
    assert s1.result is not None and s1.result.status == "pass"

    # Once s1 exited, preconstructed s2 can now be entered normally.
    with s2:
        assert runtime.get_active_session() is s2
    assert s2.result is not None and s2.result.status == "pass"

    # Failed __enter__() cleans up entering lock/state so future sessions succeed.
    bad = RewindSession(
        run_dir=tmp_path / "bad_enter",
        mode="replay",
        parent_schedule_path=None,
        suppress_exceptions=False,
    )
    with pytest.raises(ValueError, match="requires parent_schedule_path"):
        with bad:
            pass
    s3 = RewindSession(run_dir=tmp_path / "s3", seed=3, suppress_exceptions=False)
    assert s3.run(lambda: None).status == "pass"


# ---------------------------------------------------------------------------
# M-PY-07: _patched_orig_Thread_start sets _rewind_managed before child runs
# ---------------------------------------------------------------------------


def test_m_py_07_orig_thread_start_sets_rewind_managed_before_child_runs(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    patch.install_patches()

    observed: list[tuple[bool, bool]] = []

    def program() -> None:
        raw_t = _orig.orig_Thread(target=lambda: None)

        def _body() -> None:
            observed.append((getattr(raw_t, "_rewind_managed", None) is not None, raw_t.is_alive()))

        raw_t._target = _body  # type: ignore[attr-defined]
        raw_t.start()
        raw_t.join()

    res = RewindSession(
        run_dir=tmp_path / "m07_ok",
        seed=1,
        suppress_exceptions=False,
    ).run(program)
    assert res.status == "pass", res.failure
    assert observed == [(True, True)]

    # Verify child running even before start_thread() returns (during _schedule_decision_locked)
    # and peer join/is_alive work, plus rollback on start failure.
    observed_early: list[tuple[bool, bool]] = []
    real_start_new = _orig.orig_start_new_thread

    def rollback_and_early_program() -> None:
        sched = get_active_scheduler()
        assert sched is not None

        t_early = _orig.orig_Thread(target=lambda: None)
        entered = _orig.orig_Event()

        orig_sched_decision = sched._schedule_decision_locked

        def _hook_decision(*args: Any, **kwargs: Any) -> Any:
            if kwargs.get("op") == "thread.start":
                observed_early.append(
                    (getattr(t_early, "_rewind_managed", None) is not None, t_early.is_alive())
                )
            return orig_sched_decision(*args, **kwargs)

        monkeypatch.setattr(sched, "_schedule_decision_locked", _hook_decision)
        t_early._target = lambda: entered.set()  # type: ignore[attr-defined]
        t_early.start()
        t_early.join()
        assert entered.is_set()
        monkeypatch.setattr(sched, "_schedule_decision_locked", orig_sched_decision)

        # Rollback on failure clears _rewind_managed.
        t_fail = _orig.orig_Thread(target=lambda: None)
        monkeypatch.setattr(
            _orig,
            "orig_start_new_thread",
            lambda *_a, **_kw: (_ for _ in ()).throw(RuntimeError("boom thread")),
        )
        with pytest.raises(RuntimeError, match="boom thread"):
            t_fail.start()
        assert getattr(t_fail, "_rewind_managed", None) is None
        assert getattr(t_fail, "_managed", None) is None
        monkeypatch.setattr(_orig, "orig_start_new_thread", real_start_new)

    res2 = RewindSession(
        run_dir=tmp_path / "m07_early",
        seed=2,
        suppress_exceptions=False,
    ).run(rollback_and_early_program)
    assert res2.status == "pass", res2.failure
    assert observed_early == [(True, True)]


# ---------------------------------------------------------------------------
# M-PY-08: Never call user hash(raw_key) on non-primitive dict keys
# ---------------------------------------------------------------------------


def test_m_py_08_nonprimitive_dict_keys_never_invoke_user_hash(tmp_path: Path) -> None:
    hash_calls: list[str] = []

    class RaisingHashKey:
        def __hash__(self) -> int:
            hash_calls.append("RaisingHashKey.__hash__")
            raise AssertionError("RewindPy must never call user __hash__")

        def __eq__(self, other: object) -> bool:
            return self is other

        def __repr__(self) -> str:
            hash_calls.append("RaisingHashKey.__repr__")
            return "<RaisingHashKey>"

    class UnhashableUserKey:
        __hash__ = None  # type: ignore[assignment]

    sched = _make_sched(tmp_path, detect_races=True)
    sched.start()
    try:
        sched._next_tid = 2
        sched.live_thread_count = 2
        mon = RewindMonitor(sched, include_paths=[__file__])

        rk = RaisingHashKey()
        uk = UnhashableUserKey()

        # Monitor normalization canonicalizes safe immutable built-ins by value and maps
        # custom / unhashable non-primitive keys conservatively to '*' without calling user __hash__.
        k1 = mon._normalize_race_sub_key(rk, base_obj={})
        k2 = mon._normalize_race_sub_key(rk, base_obj={})
        assert k1 == k2 == "*"
        assert mon._normalize_race_sub_key((1, rk), base_obj={}) == "*"
        assert mon._normalize_race_sub_key(frozenset(), base_obj={}) == frozenset()
        assert mon._normalize_race_sub_key(uk, base_obj={}) == "*"
        assert mon._normalize_race_sub_key((1, uk), base_obj={}) == "*"
        assert mon._normalize_race_sub_key(slice(1, 2), base_obj={}) == "*"
        assert mon._normalize_race_sub_key([1, 2], base_obj={}) == "*"
        assert hash_calls == []

        # Direct scheduler.record_mem_access path also never calls user __hash__.
        sched.record_mem_access(
            ("subscr", "dict:1", rk),
            "dict:1[rk]",
            True,
            "loc:1",
            container_id="dict:1",
            sub_key=rk,
            base_obj={},
        )
        sched.record_mem_access(
            ("subscr", "dict:1", uk),
            "dict:1[uk]",
            False,
            "loc:2",
            container_id="dict:1",
            sub_key=uk,
            base_obj={},
        )
        assert hash_calls == []
    finally:
        sched.finish()

    # End-to-end RewindSession: Rewind adds zero extra __hash__ calls beyond dict lookup itself.
    spy_hashes = [0]

    class SpyKey:
        def __hash__(self) -> int:
            spy_hashes[0] += 1
            return object.__hash__(self)

        def __eq__(self, other: object) -> bool:
            return self is other

    def dict_program() -> None:
        key = SpyKey()
        mapping: dict[Any, int] = {key: 0}

        def w() -> None:
            mapping[key] = 1

        def r() -> None:
            _ = mapping[key]

        a = threading.Thread(target=w)
        b = threading.Thread(target=r)
        a.start()
        b.start()
        a.join()
        b.join()

    run_dir = tmp_path / "m08_sess"
    res = RewindSession(
        run_dir=run_dir,
        seed=1,
        detect_races=True,
        suppress_exceptions=False,
    ).run(dict_program)
    assert res.status == "pass", res.failure
    # 1 hash in dict literal {key: 0}, 1 in mapping[key] = 1, 1 in mapping[key] = 3 total.
    assert spy_hashes[0] == 3
    events = [json.loads(line) for line in (run_dir / "events.jsonl").read_text().splitlines()]
    assert any(ev.get("op") == "diag.data_race" for ev in events)


# ---------------------------------------------------------------------------
# M-PY-09: socket.close() respects _io_refs > 0 (makefile())
# ---------------------------------------------------------------------------


def test_m_py_09_socket_close_respects_io_refs_with_makefile(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    patch.install_patches()

    # 1. Live socketpair with makefile() + sock.close() before reading stream.
    srv, cli = socket.socketpair()
    try:
        patch._ORIG_SOCKET_SENDALL(srv, b"LIVE_LINE\n", 0)
        srv.close()
        f = cli.makefile("rb")
        cli.close()
        assert cli.fileno() != -1
        assert f.read() == b"LIVE_LINE\n"
        f.close()
        assert cli.fileno() == -1
    finally:
        for s in (srv, cli):
            try:
                s.close()
            except Exception:
                pass

    # 1b. net_record with makefile() + sock.close() preserves conn_id until f.close().
    srv_rec, cli_rec = socket.socketpair()
    try:
        patch._ORIG_SOCKET_SENDALL(srv_rec, b"REC_PART1_PART2", 0)
        srv_rec.close()
        with sota_context(net_record=True):
            wire_rec = get_active_wire_controller()
            f_rec = cli_rec.makefile("rb", buffering=0)
            first = f_rec.read(9)
            assert first == b"REC_PART1"
            cli_rec.close()
            assert cli_rec.fileno() != -1
            rest = f_rec.read()
            assert rest == b"_PART2"
            f_rec.close()
            assert cli_rec.fileno() == -1
            recorded = wire_rec.recorded_frames
            data_frames = [f for f in recorded if f.outcome == "data"]
            assert len(data_frames) == 2
            assert [f.payload_bytes for f in data_frames] == [b"REC_PART1", b"_PART2"]
            assert [f.outcome for f in recorded] == ["data", "data", "eof"]
            assert {f.conn_id for f in recorded} == {recorded[0].conn_id}
    finally:
        for s in (srv_rec, cli_rec):
            try:
                s.close()
            except Exception:
                pass

    # 2. net_replay with makefile("rwb"): sock.close() defers destruction until f.close().
    replay_frames = [
        WireFrame(
            conn_id=1,
            protocol=WireProtocol.TCP,
            direction=WireDirection.OUTBOUND,
            seq=0,
            payload_bytes=b"REQ\n",
        ),
        WireFrame(
            conn_id=1,
            protocol=WireProtocol.TCP,
            direction=WireDirection.INBOUND,
            seq=1,
            payload_bytes=b"RESP\n",
        ),
    ]

    def _forbid(*_a: Any, **_kw: Any) -> Any:
        raise AssertionError("live OS I/O must not run during net_replay")

    monkeypatch.setattr(_orig, "orig_socket_connect", _forbid)
    monkeypatch.setattr(_orig, "orig_socket_recv", _forbid)
    monkeypatch.setattr(_orig, "orig_socket_recv_into", _forbid)

    with sota_context(net_replay=True, net_replay_frames=replay_frames):
        wire = get_active_wire_controller()
        sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        sock.connect(("198.51.100.2", 80))
        f = sock.makefile("rwb", buffering=0)
        assert sock._io_refs == 1  # type: ignore[attr-defined]
        sock.close()
        # Direct close_virtual_socket call while _io_refs > 0 must also defer.
        wire.close_virtual_socket(sock)
        assert wire.is_virtual_socket(sock) is True
        assert sock.fileno() != -1

        assert f.write(b"REQ\n") == 4
        assert f.read() == b"RESP\n"
        assert f.read() == b""
        f.close()
        assert wire.is_virtual_socket(sock) is False
        assert sock.fileno() == -1

    # 3. Incomplete outbound payload with makefile() still fails when final makefile handle closes.
    with sota_context(net_replay=True, net_replay_frames=replay_frames):
        sock2 = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        sock2.connect(("198.51.100.2", 80))
        f2 = sock2.makefile("rwb", buffering=0)
        sock2.close()
        assert f2.write(b"RE") == 2
        with pytest.raises(NetReplayDivergenceError, match="Q\\\\n"):
            f2.close()


# ---------------------------------------------------------------------------
# M-PY-10: CapsuleV2Recorder freeze_on_failure captures _freeze_epoch before wait
# ---------------------------------------------------------------------------


def test_m_py_10_capsule_recorder_waiting_freeze_does_not_freeze_next_test(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    rec = CapsuleV2Recorder()
    rec.begin_test("test_1")
    rec.record_sync(SyncOpKind.LOCK, resource_id=10, site_id=1)

    in_sample = threading.Event()
    allow_sample_finish = threading.Event()

    def _slow_sample() -> list[Any]:
        in_sample.set()
        allow_sample_finish.wait(timeout=5.0)
        return []

    monkeypatch.setattr(capsule_v2, "_sample_live_threads", _slow_sample)

    results: dict[str, CapsuleV2] = {}
    t1 = threading.Thread(
        target=lambda: results.__setitem__(
            "t1",
            rec.freeze_on_failure(
                target_id="test_1",
                exception_class="AssertionError",
                message="first fail",
                sample_threads=True,
            ),
        )
    )
    t1.start()
    assert in_sample.wait(timeout=2.0)

    # Start second thread that enters freeze_cond.wait() during test_1.
    waiter_started = threading.Event()
    orig_wait = rec._freeze_cond.wait

    def _tracking_wait(*args: Any, **kwargs: Any) -> bool:
        waiter_started.set()
        return orig_wait(*args, **kwargs)

    monkeypatch.setattr(rec._freeze_cond, "wait", _tracking_wait)
    t2 = threading.Thread(
        target=lambda: results.__setitem__(
            "t2",
            rec.freeze_on_failure(
                target_id="test_1",
                exception_class="AssertionError",
                message="concurrent fail",
                sample_threads=True,
            ),
        )
    )
    t2.start()
    assert waiter_started.wait(timeout=2.0)

    # Advance recorder to test_2 while t2 is waiting on freeze_cond!
    rec.begin_test("test_2")
    allow_sample_finish.set()
    t1.join(timeout=5.0)
    t2.join(timeout=5.0)

    assert results["t1"].failure_anchor.target_id == "test_1"
    assert results["t2"].failure_anchor.target_id == "test_1"
    # Critical: test_2 MUST remain unfrozen and able to record its own events.
    assert rec.is_frozen is False
    assert rec.frozen_capsule is None
    rec.record_sync(SyncOpKind.UNLOCK, resource_id=20, site_id=2)
    cap2 = rec.freeze_on_failure(
        target_id="test_2",
        exception_class="AssertionError",
        message="test2 fail",
        sample_threads=False,
    )
    assert cap2.failure_anchor.target_id == "test_2"
    assert [(e.resource_id, e.site_id) for e in cap2.sync_ring] == [(20, 2)]


# ---------------------------------------------------------------------------
# M-PY-11: RewindMonitor settrace fallback saves & restores previous trace hooks
# ---------------------------------------------------------------------------


def test_m_py_11_monitor_settrace_saves_and_restores_previous_hooks(tmp_path: Path) -> None:
    def _prev_sys_trace(_frame: Any, _event: str, _arg: Any) -> Any:
        return None

    def _prev_threading_trace(_frame: Any, _event: str, _arg: Any) -> Any:
        return None

    orig_sys = sys.gettrace()
    orig_thr = threading.gettrace()
    sched = _make_sched(tmp_path)
    sched.start()
    try:
        sys.settrace(_prev_sys_trace)
        threading.settrace(_prev_threading_trace)
        mon = RewindMonitor(sched, force_settrace=True, include_paths=[__file__])
        mon.start()
        assert sys.gettrace() == mon._trace_dispatch
        assert threading.gettrace() == mon._trace_dispatch
        mon.stop()
        assert sys.gettrace() is _prev_sys_trace
        assert threading.gettrace() is _prev_threading_trace

        # Calling stop() a second time is idempotent and must not clobber active trace hooks.
        def _later_hook(_frame: Any, _event: str, _arg: Any) -> Any:
            return None

        sys.settrace(_later_hook)
        threading.settrace(_later_hook)
        mon.stop()
        assert sys.gettrace() is _later_hook
        assert threading.gettrace() is _later_hook
    finally:
        sys.settrace(orig_sys)
        threading.settrace(orig_thr)
        sched.finish()


# ---------------------------------------------------------------------------
# M-PY-12: CapsuleV2 site_id 32-bit range validation & duplicate rejection
# ---------------------------------------------------------------------------


def test_m_py_12_capsule_v2_site_id_range_and_duplicate_validation() -> None:
    # Valid boundary values 0 and 2**32 - 1 roundtrip through binary & JSON.
    max_u32 = 0xFFFF_FFFF
    cap = CapsuleV2(
        sync_ring=[SyncRingEntry(thread_id=1, lamport_clock=1, op_kind=SyncOpKind.LOCK, resource_id=1, site_id=max_u32)],
        clock_rng_entries=[ClockRngEntry(seq=1, thread_id=1, kind=ClockRngKind.NANO_TIME, site_id=0)],
        site_table={0: "zero", max_u32: "max"},
    )
    rt_bin = CapsuleV2.decode_binary(cap.encode_binary())
    assert rt_bin.site_table == {0: "zero", max_u32: "max"}
    assert rt_bin.sync_ring[0].site_id == max_u32
    rt_json = CapsuleV2.decode_json(cap.encode_json())
    assert rt_json.site_table == {0: "zero", max_u32: "max"}

    # Out-of-range / invalid-type site IDs rejected everywhere.
    for bad_id in (-1, 1 << 32, True, "5"):
        with pytest.raises(ValueError):
            SyncRingEntry(site_id=bad_id)  # type: ignore[arg-type]
        with pytest.raises(ValueError):
            ClockRngEntry(site_id=bad_id)  # type: ignore[arg-type]
        with pytest.raises(ValueError):
            CapsuleV2(site_table={bad_id: "bad"})  # type: ignore[dict-item]
        rec = CapsuleV2Recorder()
        with pytest.raises(ValueError):
            rec.record_sync(SyncOpKind.LOCK, resource_id=1, site_id=bad_id)  # type: ignore[arg-type]
        with pytest.raises(ValueError):
            rec.record_clock_rng(ClockRngKind.NANO_TIME, site_id=bad_id)  # type: ignore[arg-type]

    # Post-init mutation is also rejected on encode_binary / to_dict.
    mut_cap = CapsuleV2(site_table={1: "ok"})
    mut_cap.site_table[1 << 32] = "overflow"
    with pytest.raises(ValueError):
        mut_cap.encode_binary()
    with pytest.raises(ValueError):
        mut_cap.to_dict()

    # Duplicate site IDs in JSON siteTable (e.g., "1" and "01") rejected.
    raw_dict = cap.to_dict()
    raw_dict["siteTable"] = {"1": "first", "01": "second"}
    with pytest.raises(ValueError, match="duplicate site_id"):
        CapsuleV2.from_dict(raw_dict)
    dup_json = b'{"siteTable":{"1":"first","01":"second"}}'
    with pytest.raises(ValueError, match="duplicate site_id"):
        CapsuleV2.decode_json(dup_json)

    # Duplicate site IDs in binary Slab 6 rejected.
    base_bytes = bytearray(CapsuleV2().encode_binary()[:-32])  # strip sha256 footer
    # Increment slab_count from 5 to 6.
    base_bytes[12:16] = struct.pack("<I", 6)
    s6 = bytearray()
    s6.extend(struct.pack("<I", 2))
    for sym in (b"first", b"second"):
        s6.extend(struct.pack("<I", 7))
        s6.extend(struct.pack("<I", len(sym)))
        s6.extend(sym)
    base_bytes.extend(struct.pack("<BI", SLAB_TAG_SITE_TABLE, len(s6)))
    base_bytes.extend(s6)
    import hashlib

    assert base_bytes[:8] == CAPSULE_V2_MAGIC
    assert struct.unpack("<I", base_bytes[8:12])[0] == CAPSULE_V2_VERSION
    base_bytes.extend(hashlib.sha256(base_bytes).digest())
    with pytest.raises(ValueError, match="duplicate site_id"):
        CapsuleV2.decode_binary(bytes(base_bytes))
