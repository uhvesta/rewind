"""Regression tests for Wave O Carbon Python findings (O-PY-01..07) and OSS-O1 / OSS-O3."""

from __future__ import annotations

import asyncio
import gc
import importlib.util
import json
import os
import shutil
import subprocess
import sys
import sysconfig
import threading
import time
import unittest
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest

from rewindpy import _orig, capsule_v2, monitor, native_bridge, patch, protocol, runtime, worker
from rewindpy.bytecode_engine import build_action_bitmap
from rewindpy.capsule_v2 import CapsuleV2, CapsuleV2Recorder, ClockRngKind, SyncOpKind
from rewindpy.monitor import _MISSING, RewindMonitor, _eval_mem_expr
from rewindpy.protocol import EventWriter, ScheduleWriter, WorkerConfig
from rewindpy.runtime import RewindSession
from rewindpy.scheduler import RewindAbortError, RewindScheduler


@pytest.fixture(autouse=True)
def _clean_wave_o_state():
    was_patched = patch._PATCHED
    prev_trace = sys.gettrace()
    prev_threading_trace = threading.gettrace() if hasattr(threading, "gettrace") else None
    prev_rec = capsule_v2.get_active_capsule_recorder()
    patch.uninstall_patches()
    capsule_v2.set_active_capsule_recorder(None)
    try:
        yield
    finally:
        capsule_v2.set_active_capsule_recorder(prev_rec)
        patch.uninstall_patches()
        sys.settrace(prev_trace)
        threading.settrace(prev_threading_trace)
        if was_patched:
            patch.install_patches()


def _make_sched(
    tmp_path: Path,
    *,
    seed: int = 1,
    detect_races: bool = False,
    gc_chaos: bool = False,
) -> RewindScheduler:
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
        gc_chaos=gc_chaos,
        unmanaged_block_ms=0,
        record_manifest=False,
    )


def _read_events(run_dir: Path) -> list[dict[str, Any]]:
    events_path = run_dir / "events.jsonl"
    if not events_path.is_file():
        return []
    return [
        json.loads(line)
        for line in events_path.read_text(encoding="utf-8").splitlines()
        if line.strip()
    ]


def _compile_fresh_native_module(tmp_path: Path, name: str = "rewindpy_native_wave_o") -> Any:
    repo_root = Path(__file__).resolve().parents[2]
    c_src = repo_root / "python" / "native" / "rewindpy_native.c"
    ext_suffix = sysconfig.get_config_var("EXT_SUFFIX") or ".so"
    if not c_src.exists():
        so_src = repo_root / "bazel-bin" / "python" / "rewindpy_native.so"
        if so_src.exists():
            copied_so = tmp_path / f"{name}{ext_suffix}"
            shutil.copy2(so_src, copied_so)
            spec = importlib.util.spec_from_file_location("_native", copied_so)
            assert spec is not None and spec.loader is not None
            mod = importlib.util.module_from_spec(spec)
            spec.loader.exec_module(mod)
            return mod, copied_so
        pytest.skip("rewindpy_native.c / .so unavailable inside sandbox runfiles")

    cc = os.environ.get("CC") or shutil.which("cc") or shutil.which("clang") or shutil.which("gcc")
    if not cc:
        pytest.skip("C compiler unavailable for compiling rewindpy_native.c")

    inc = sysconfig.get_path("include")
    if not inc or not Path(inc, "Python.h").exists():
        pytest.skip("Python.h headers unavailable")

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
    spec = importlib.util.spec_from_file_location("_native", out_so)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    assert mod.is_native() is True
    return mod, out_so


# ---------------------------------------------------------------------------
# O-PY-01: _collect_without_pytest_class_methods MRO & descriptor unwrapping
# ---------------------------------------------------------------------------


def test_o_py_01_without_pytest_collects_mro_overrides_and_classmethod_staticmethod(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    (tmp_path / "opy01_base_helper.py").write_text(
        """
class BaseCleanMixin:
    def test_pure_inherited(self):
        pass

    @classmethod
    def test_pure_inherited_cm(cls):
        pass

    @staticmethod
    def test_pure_inherited_sm():
        pass


class BaseMixin:
    def test_from_base(self):
        pass

    def test_overridden(self):
        raise AssertionError("base should be overridden")

    def test_masked_none(self):
        raise AssertionError("masked by None")

    def test_masked_flag(self):
        raise AssertionError("masked by __test__ = False")

    @classmethod
    def test_base_classmethod(cls):
        pass

    @staticmethod
    def test_base_staticmethod():
        pass
""",
        encoding="utf-8",
    )

    (tmp_path / "opy01_cases.py").write_text(
        """
from opy01_base_helper import BaseCleanMixin, BaseMixin

RAN = []

class TestPureSub(BaseCleanMixin):
    pass

class TestDerived(BaseMixin):
    test_masked_none = None

    def test_from_base(self):
        RAN.append("derived_override_check")
        super().test_from_base()

    def test_overridden(self):
        RAN.append("overridden")

    def test_masked_flag(self):
        RAN.append("should_not_run")
    test_masked_flag.__test__ = False

    @classmethod
    def test_own_classmethod(cls):
        RAN.append(("own_cm", cls.__name__))

    @classmethod
    def test_base_classmethod(cls):
        RAN.append(("override_cm", cls.__name__))
        super().test_base_classmethod()

    @classmethod
    def test_disabled_cm(cls):
        RAN.append("disabled_cm")
    test_disabled_cm.__func__.__test__ = False

    @staticmethod
    def test_own_staticmethod():
        RAN.append("own_sm")

class TestInheritOnly(BaseMixin):
    test_masked_none = None

    @classmethod
    def test_base_classmethod(cls):
        RAN.append(("inherit_only_cm", cls.__name__))

    def test_overridden(self):
        RAN.append("inherit_only_overridden")

    def test_masked_flag(self):
        RAN.append("should_not_run")
    test_masked_flag.__test__ = False

class TestDisabledClass(BaseMixin):
    __test__ = False
    def test_never(self):
        RAN.append("disabled_class")
""",
        encoding="utf-8",
    )

    (tmp_path / "opy01_bad_inherited.py").write_text(
        """
class BaseWithFixture:
    @classmethod
    def test_needs_fixture(cls, tmp_path):
        pass

class TestSubBad(BaseWithFixture):
    pass
""",
        encoding="utf-8",
    )

    monkeypatch.syspath_prepend(str(tmp_path))
    monkeypatch.setattr(worker.importlib.util, "find_spec", lambda _name: None)

    # 1. Whole-module collection collects inherited, overridden, @classmethod, @staticmethod
    #    and excludes overridden-to-None and __test__=False methods/classes.
    sys.modules.pop("opy01_base_helper", None)
    sys.modules.pop("opy01_cases", None)
    fn_all, inc_all = worker._build_target_callable(
        SimpleNamespace(target_kind="pytest", target="opy01_cases.py"), tmp_path
    )
    res_all = RewindSession(
        run_dir=tmp_path / "opy01_all",
        seed=1,
        include_paths=inc_all,
        project_root=tmp_path,
        track_target_reached=True,
        suppress_exceptions=False,
    ).run(fn_all)
    assert res_all.status == "pass", res_all.failure
    assert res_all.target_reached is True
    ran = set(sys.modules["opy01_cases"].RAN)
    assert "overridden" in ran
    assert "derived_override_check" in ran
    assert ("own_cm", "TestDerived") in ran
    assert ("override_cm", "TestDerived") in ran
    assert "own_sm" in ran
    assert ("inherit_only_cm", "TestInheritOnly") in ran
    assert "should_not_run" not in ran
    assert "disabled_cm" not in ran
    assert "disabled_class" not in ran

    # 2. Explicit class selector and explicit inherited @classmethod / @staticmethod selectors.
    sys.modules["opy01_cases"].RAN.clear()
    fn_cls, inc_cls = worker._without_pytest("opy01_cases.py::TestInheritOnly", tmp_path)
    res_cls = RewindSession(
        run_dir=tmp_path / "opy01_cls",
        seed=1,
        include_paths=inc_cls,
        project_root=tmp_path,
        track_target_reached=True,
        suppress_exceptions=False,
    ).run(fn_cls)
    assert res_cls.status == "pass", res_cls.failure
    assert ("inherit_only_cm", "TestInheritOnly") in sys.modules["opy01_cases"].RAN
    assert "inherit_only_overridden" in sys.modules["opy01_cases"].RAN

    # Explicit pure inherited class selector & inherited @classmethod selector
    fn_pure, inc_pure = worker._without_pytest("opy01_cases.py::TestPureSub", tmp_path)
    res_pure = RewindSession(
        run_dir=tmp_path / "opy01_pure",
        seed=1,
        include_paths=inc_pure,
        project_root=tmp_path,
        track_target_reached=True,
        suppress_exceptions=False,
    ).run(fn_pure)
    assert res_pure.status == "pass", res_pure.failure
    assert res_pure.target_reached is True

    fn_cm, inc_cm = worker._without_pytest(
        "opy01_cases.py::TestPureSub::test_pure_inherited_cm", tmp_path
    )
    res_cm = RewindSession(
        run_dir=tmp_path / "opy01_cm",
        seed=1,
        include_paths=inc_cm,
        project_root=tmp_path,
        track_target_reached=True,
        suppress_exceptions=False,
    ).run(fn_cm)
    assert res_cm.status == "pass", res_cm.failure
    assert res_cm.target_reached is True

    # Explicit inherited @staticmethod selector (BaseMixin.test_base_staticmethod on TestInheritOnly)
    fn_sm, inc_sm = worker._without_pytest(
        "opy01_cases.py::TestInheritOnly::test_base_staticmethod", tmp_path
    )
    res_sm = RewindSession(
        run_dir=tmp_path / "opy01_sm",
        seed=1,
        include_paths=inc_sm,
        project_root=tmp_path,
        track_target_reached=True,
        suppress_exceptions=False,
    ).run(fn_sm)
    assert res_sm.status == "pass", res_sm.failure
    assert res_sm.target_reached is True

    # 3. Inherited @classmethod needing pytest fixtures fails loudly as harness_error.
    sys.modules.pop("opy01_bad_inherited", None)
    fn_bad, inc_bad = worker._without_pytest("opy01_bad_inherited.py::TestSubBad", tmp_path)
    res_bad = RewindSession(
        run_dir=tmp_path / "opy01_bad",
        seed=1,
        include_paths=inc_bad,
        project_root=tmp_path,
        track_target_reached=True,
        suppress_exceptions=True,
    ).run(fn_bad)
    assert res_bad.status == "harness_error"
    assert res_bad.target_reached is False


# ---------------------------------------------------------------------------
# O-PY-02: Explicit TestCase selectors apply setup_module / teardown_module
# ---------------------------------------------------------------------------


def test_o_py_02_without_pytest_explicit_unittest_selectors_run_module_hooks(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    (tmp_path / "opy02_ut_hooks.py").write_text(
        """
import unittest

LOG = []

def setup_module(mod):
    LOG.append(("setup_module", mod.__name__))

def teardown_module(mod):
    LOG.append(("teardown_module", mod.__name__))

class TestU(unittest.TestCase):
    def test_ok(self):
        LOG.append("test_ok")

    def test_fail(self):
        LOG.append("test_fail")
        self.fail("boom")
""",
        encoding="utf-8",
    )

    (tmp_path / "opy02_ut_fail_setup.py").write_text(
        """
import unittest

LOG = []

def setup_module(mod):
    LOG.append("setup_module_boom")
    raise RuntimeError("mod setup failed")

def teardown_module(mod):
    LOG.append("teardown_module_must_not_run")

class TestU(unittest.TestCase):
    def test_ok(self):
        LOG.append("body_must_not_run")
""",
        encoding="utf-8",
    )

    monkeypatch.syspath_prepend(str(tmp_path))
    monkeypatch.setattr(worker.importlib.util, "find_spec", lambda _name: None)

    # 1. Explicit class selector `mod.py::TestU`
    sys.modules.pop("opy02_ut_hooks", None)
    fn_cls, inc_cls = worker._build_target_callable(
        SimpleNamespace(target_kind="pytest", target="opy02_ut_hooks.py::TestU"), tmp_path
    )
    res_cls = RewindSession(
        run_dir=tmp_path / "opy02_cls",
        seed=1,
        include_paths=inc_cls,
        project_root=tmp_path,
        track_target_reached=True,
        suppress_exceptions=True,
    ).run(fn_cls)
    assert res_cls.status == "fail"
    assert res_cls.target_reached is True
    log_cls = sys.modules["opy02_ut_hooks"].LOG
    assert log_cls[0] == ("setup_module", "opy02_ut_hooks")
    assert set(log_cls[1:-1]) == {"test_ok", "test_fail"}
    assert log_cls[-1] == ("teardown_module", "opy02_ut_hooks")

    # 2. Explicit method selector `mod.py::TestU::test_ok`
    sys.modules["opy02_ut_hooks"].LOG.clear()
    fn_meth, inc_meth = worker._without_pytest("opy02_ut_hooks.py::TestU::test_ok", tmp_path)
    res_meth = RewindSession(
        run_dir=tmp_path / "opy02_meth",
        seed=1,
        include_paths=inc_meth,
        project_root=tmp_path,
        track_target_reached=True,
        suppress_exceptions=False,
    ).run(fn_meth)
    assert res_meth.status == "pass", res_meth.failure
    assert res_meth.target_reached is True
    assert sys.modules["opy02_ut_hooks"].LOG == [
        ("setup_module", "opy02_ut_hooks"),
        "test_ok",
        ("teardown_module", "opy02_ut_hooks"),
    ]

    # 3. Failing method still runs teardown_module
    sys.modules["opy02_ut_hooks"].LOG.clear()
    fn_fail, inc_fail = worker._without_pytest("opy02_ut_hooks.py::TestU::test_fail", tmp_path)
    res_fail = RewindSession(
        run_dir=tmp_path / "opy02_fail",
        seed=1,
        include_paths=inc_fail,
        project_root=tmp_path,
        track_target_reached=True,
        suppress_exceptions=True,
    ).run(fn_fail)
    assert res_fail.status == "fail"
    assert res_fail.target_reached is True
    assert sys.modules["opy02_ut_hooks"].LOG == [
        ("setup_module", "opy02_ut_hooks"),
        "test_fail",
        ("teardown_module", "opy02_ut_hooks"),
    ]

    # 4. Failing setup_module skips TestU body & teardown_module and keeps target_reached=False.
    sys.modules.pop("opy02_ut_fail_setup", None)
    fn_fs, inc_fs = worker._without_pytest("opy02_ut_fail_setup.py::TestU::test_ok", tmp_path)
    res_fs = RewindSession(
        run_dir=tmp_path / "opy02_fail_setup",
        seed=1,
        include_paths=inc_fs,
        project_root=tmp_path,
        track_target_reached=True,
        suppress_exceptions=True,
    ).run(fn_fs)
    assert res_fs.status == "fail"
    assert res_fs.target_reached is False
    assert sys.modules["opy02_ut_fail_setup"].LOG == ["setup_module_boom"]


# ---------------------------------------------------------------------------
# O-PY-03: PEP 669 PY_THROW subscription, arming, unmanaged check, & cleanup
# ---------------------------------------------------------------------------


@pytest.mark.skipif(not hasattr(sys, "monitoring"), reason="PEP 669 sys.monitoring required")
def test_o_py_03_pep669_py_throw_arms_generator_detects_unmanaged_and_clears(
    tmp_path: Path,
) -> None:
    api = sys.monitoring
    sched = _make_sched(tmp_path)
    mon = RewindMonitor(sched, include_paths=[__file__], project_root=tmp_path)

    class _Box:
        val = 0

    box = _Box()

    def _gen_throw_target() -> Any:
        try:
            yield "ready"
        except ValueError:
            box.val += 1
            yield "caught"

    g = _gen_throw_target()
    assert next(g) == "ready"

    mon.start()
    try:
        tid = mon._tool_id
        assert tid is not None
        assert api.get_events(tid) & api.events.PY_THROW

        # Enter concurrent epoch AFTER g started and yielded, BEFORE g.throw().
        sched.live_thread_count = 2
        mon.on_concurrency_epoch_changed(True)
        assert _gen_throw_target.__code__ not in mon._armed_codes

        # Resuming via .throw() must fire PY_THROW, track & arm _gen_throw_target.__code__.
        res = g.throw(ValueError("boom"))
        assert res == "caught"
        assert box.val == 1
        assert _gen_throw_target.__code__ in mon._tracked_user_codes
        assert _gen_throw_target.__code__ in mon._armed_codes
        assert api.get_local_events(tid, _gen_throw_target.__code__) & mon._local_event_flag
    finally:
        g.close()
        sched.live_thread_count = 1
        mon.stop()
        sched.schedule_writer.close()
        sched.event_writer.close()

    # Shutdown must have cleared PY_THROW callback without leaving dangling tool callback.
    tid_check = 4
    api.use_tool_id(tid_check, "check_free")
    api.free_tool_id(tid_check)

    # Throwing into a generator from an unmanaged OS thread via C builtin g2.throw
    # (no PY_START on a Python wrapper) must trigger PY_THROW and abort cleanly.
    def _unmanaged_throw_prog() -> None:
        g2 = _gen_throw_target()
        assert next(g2) == "ready"
        raw_t = _orig.orig_Thread(target=g2.throw, args=(ValueError("rogue"),), daemon=True)
        raw_t._started = _orig.orig_Event()
        _orig.orig_Thread_start(raw_t)
        _orig.orig_Thread_join(raw_t, timeout=5.0)
        g2.close()

    res_unm = RewindSession(
        run_dir=tmp_path / "opy03_unmanaged",
        seed=1,
        unmanaged_block_ms=0,
        suppress_exceptions=True,
    ).run(_unmanaged_throw_prog)
    assert res_unm.status == "unmanaged_error", res_unm
    assert res_unm.failure is not None and res_unm.failure.kind == "unmanaged_thread"


# ---------------------------------------------------------------------------
# O-PY-04: _eval_mem_expr avoids dict.__getitem__ when resident keys have __eq__
# ---------------------------------------------------------------------------


def test_o_py_04_eval_mem_expr_avoids_dict_getitem_with_custom_resident_keys(
    tmp_path: Path,
) -> None:
    eq_calls: list[Any] = []
    hash_calls: list[str] = []

    class CollidingKey:
        def __init__(self, h: int) -> None:
            self.h = h

        def __hash__(self) -> int:
            hash_calls.append("hash")
            return self.h

        def __eq__(self, other: object) -> bool:
            eq_calls.append(other)
            return isinstance(other, CollidingKey) and self.h == other.h

    ck_int = CollidingKey(42)
    ck_str = CollidingKey(hash("safe"))
    d_direct = {ck_int: {"count": 0}, ck_str: {"count": 1}}
    d_nested_tup = {(ck_int,): {"count": 2}}
    d_safe = {"safe": {"count": 3}, (1, 2): {"count": 4}, frozenset({5}): {"count": 5}}

    eq_calls.clear()
    hash_calls.clear()
    frame = sys._getframe()

    assert _eval_mem_expr(("subscr", ("local", "d_direct"), ("const", 42)), frame) is _MISSING
    assert _eval_mem_expr(("subscr", ("local", "d_direct"), ("const", "safe")), frame) is _MISSING
    assert (
        _eval_mem_expr(("subscr", ("local", "d_nested_tup"), ("const", (42,))), frame) is _MISSING
    )
    assert eq_calls == []
    assert hash_calls == []

    # Pure built-in dicts still evaluate cleanly.
    assert _eval_mem_expr(("subscr", ("local", "d_safe"), ("const", "safe")), frame) == {"count": 3}
    assert _eval_mem_expr(("subscr", ("local", "d_safe"), ("const", (1, 2))), frame) == {"count": 4}
    assert _eval_mem_expr(("subscr", ("local", "d_safe"), ("const", frozenset({5}))), frame) == {
        "count": 5
    }
    assert eq_calls == []

    # End-to-end race session accessing d[42] when d has CollidingKey(42) invokes 0 extra __eq__ calls.
    def _program() -> None:
        shared: dict[Any, dict[str, int]] = {CollidingKey(42): {"count": 0}}

        def _worker() -> None:
            _ = shared.get(42)

        t1 = threading.Thread(target=_worker)
        t2 = threading.Thread(target=_worker)
        t1.start()
        t2.start()
        t1.join()
        t2.join()

    eq_calls.clear()
    res = RewindSession(
        run_dir=tmp_path / "opy04_sess",
        seed=1,
        detect_races=True,
        suppress_exceptions=False,
    ).run(_program)
    assert res.status == "pass", res.failure
    # Program itself invokes CollidingKey.__eq__ once per worker .get(42) (2 total);
    # monitor must add 0 extra __eq__ invocations.
    assert len(eq_calls) == 2


# ---------------------------------------------------------------------------
# O-PY-05: _eval_mem_expr does not speculatively invoke LOAD_ATTR property fget
# ---------------------------------------------------------------------------


def test_o_py_05_eval_mem_expr_avoids_double_execution_on_load_attr_properties(
    tmp_path: Path,
) -> None:
    desc_calls: list[str] = []
    prop_calls: list[str] = []
    getattr_calls: list[str] = []

    class SpyDesc:
        def __init__(self, target: Any) -> None:
            self.target = target

        def __get__(self, obj: Any, objtype: Any = None) -> Any:
            desc_calls.append("desc")
            return self.target

    class Box:
        def __init__(self) -> None:
            self.val = 0

    box = Box()

    class Outer:
        _desc = SpyDesc(box)

        def __init__(self) -> None:
            self._box = box

        @property
        def via_desc(self) -> Box:
            return self._desc

        @property
        def via_prop_chain(self) -> Box:
            return self.inner_prop

        @property
        def inner_prop(self) -> Box:
            prop_calls.append("inner_prop")
            return self._box

        @property
        def direct_passive(self) -> Box:
            return self._box

    class CustomGetAttrObj:
        def __init__(self) -> None:
            self._box = box

        def __getattribute__(self, name: str) -> Any:
            getattr_calls.append(name)
            return object.__getattribute__(self, name)

        @property
        def prop(self) -> Box:
            return self._box

    outer = Outer()
    custom_obj = CustomGetAttrObj()
    frame = sys._getframe()

    desc_calls.clear()
    prop_calls.clear()
    getattr_calls.clear()

    assert _eval_mem_expr(("attr", ("local", "outer"), "via_desc"), frame) is _MISSING
    assert _eval_mem_expr(("attr", ("local", "outer"), "via_prop_chain"), frame) is _MISSING
    assert _eval_mem_expr(("attr", ("local", "custom_obj"), "prop"), frame) is _MISSING
    # Passive direct self._box property still resolves without invoking user code.
    assert _eval_mem_expr(("attr", ("local", "outer"), "direct_passive"), frame) is box

    assert desc_calls == []
    assert prop_calls == []
    assert getattr_calls == []

    # End-to-end RewindSession with detect_races=True executes descriptor/custom __getattribute__
    # exactly once per program read (never twice).
    def _program() -> None:
        def _w1() -> None:
            outer.via_prop_chain.val = 1
            _ = custom_obj.prop.val

        def _w2() -> None:
            _ = outer.via_desc.val

        t1 = threading.Thread(target=_w1)
        t2 = threading.Thread(target=_w2)
        t1.start()
        t2.start()
        t1.join()
        t2.join()

    desc_calls.clear()
    prop_calls.clear()
    getattr_calls.clear()
    res = RewindSession(
        run_dir=tmp_path / "opy05_sess",
        seed=1,
        detect_races=True,
        suppress_exceptions=False,
    ).run(_program)
    assert res.status == "pass", res.failure
    assert len(prop_calls) == 1
    assert len(desc_calls) == 1
    assert getattr_calls == ["prop", "_box"]


# ---------------------------------------------------------------------------
# O-PY-06: flush_frozen releases recorder lock before write_binary_file I/O
# ---------------------------------------------------------------------------


def test_o_py_06_flush_frozen_releases_lock_across_write_and_audit_reentry(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    out_path = tmp_path / "cap" / "failure.rwcap"
    rec = CapsuleV2Recorder(output_path=out_path, master_entropy_seed=99)
    rec.begin_test("test_o_py_06")
    rec.record_sync(SyncOpKind.LOCK, resource_id=1)
    rec.record_clock_rng(ClockRngKind.SYSTEM_CLOCK, value_u64=111)
    cap = rec.freeze_on_failure(
        target_id="test_o_py_06",
        exception_class="AssertionError",
        message="boom",
        sample_threads=False,
    )

    hook_results: list[tuple[str, bool]] = []
    real_open = _orig.orig_builtins_open

    def _reentering_open(file: Any, *args: Any, **kwargs: Any) -> Any:
        if Path(file).name.startswith(f".{out_path.name}.tmp."):
            # Lock MUST NOT be held here; re-entering record_clock_rng / record_sync / is_frozen
            # (simulating a Python sys.addaudithook("open") calling time.time()) must not deadlock.
            hook_results.append(("lock_held", rec._lock.locked()))
            rec.record_clock_rng(ClockRngKind.SYSTEM_CLOCK, value_u64=222)
            rec.record_sync(SyncOpKind.UNLOCK, resource_id=1)
            hook_results.append(("is_frozen", rec.is_frozen))
        return real_open(file, *args, **kwargs)

    monkeypatch.setattr(_orig, "orig_builtins_open", _reentering_open)

    flushed_box: list[Path | None] = []
    exc_box: list[BaseException] = []

    def _run_flush() -> None:
        try:
            flushed_box.append(rec.flush_frozen())
        except BaseException as exc:
            exc_box.append(exc)

    t = _orig.orig_Thread(target=_run_flush)
    t.start()
    t.join(timeout=3.0)
    assert not t.is_alive(), "flush_frozen deadlocked re-entering CapsuleV2Recorder!"
    assert exc_box == []
    assert flushed_box == [out_path]
    assert ("lock_held", False) in hook_results
    assert ("is_frozen", True) in hook_results
    assert CapsuleV2.read_binary_file(out_path) == cap

    # Also verify a concurrent reset_on_pass during write_binary_file invalidates stale flush cleanly.
    out_path2 = tmp_path / "cap" / "stale.rwcap"
    rec.begin_test("test_o_py_06_stale", output_path=out_path2)
    rec.freeze_on_failure(
        target_id="test_o_py_06_stale",
        exception_class="RuntimeError",
        message="stale",
        sample_threads=False,
    )

    def _reset_during_open(file: Any, *args: Any, **kwargs: Any) -> Any:
        if Path(file).name.startswith(f".{out_path2.name}.tmp."):
            rec.reset_on_pass(target_id="test_o_py_06_stale")
        return real_open(file, *args, **kwargs)

    monkeypatch.setattr(_orig, "orig_builtins_open", _reset_during_open)
    assert rec.flush_frozen() is None
    assert not out_path2.exists()


# ---------------------------------------------------------------------------
# O-PY-07: Native extension rejects legacy & isolated subinterpreters safely
# ---------------------------------------------------------------------------


def test_o_py_07_native_module_rejects_legacy_subinterpreters_without_corrupting_main(
    tmp_path: Path,
) -> None:
    _interpreters = pytest.importorskip("_interpreters")
    mod, so_path = _compile_fresh_native_module(tmp_path)

    sid_before = mod.reset_ring()
    tbl = mod.RewindBitmapTable()
    fn_code = (lambda: None).__code__
    tbl.set_code_bitmap(fn_code, b"\x02")
    assert tbl.lookup_action(fn_code, 0) == 2

    interp = _interpreters.create("legacy")
    try:
        err = _interpreters.run_string(
            interp,
            f"""
import importlib.util
spec = importlib.util.spec_from_file_location("_native", {str(so_path)!r})
m = importlib.util.module_from_spec(spec)
try:
    spec.loader.exec_module(m)
except ImportError as exc:
    raise RuntimeError("SUBINTERP_REJECTED:" + str(exc))
raise RuntimeError("SUBINTERP_UNEXPECTEDLY_LOADED")
""",
        )
    finally:
        _interpreters.destroy(interp)

    assert err is not None
    assert "SUBINTERP_REJECTED:" in getattr(err, "msg", ""), err
    assert "subinterpreters" in getattr(err, "msg", "").lower(), err

    # Main interpreter's ring session, bitmap table, and watcher remain intact after subinterp teardown.
    assert mod.is_native() is True
    assert mod.ring_session_id() == sid_before
    assert tbl.lookup_action(fn_code, 0) == 2
    tbl.clear_all_bitmaps()


# ---------------------------------------------------------------------------
# OSS-O1: Single-threaded clock polling stays bounded (no 1-second jumps)
# ---------------------------------------------------------------------------


def test_oss_o1_single_threaded_perf_counter_loop_bounded_no_hypothesis_deadline_jump(
    tmp_path: Path,
) -> None:
    observed_example_dts: list[float] = []
    observed_step_jumps: list[float] = []

    def _program() -> None:
        prev = time.perf_counter()
        # Run 120 simulated Hypothesis examples (~100 reads each = >12,000 total reads).
        for _ in range(120):
            t0 = time.perf_counter()
            for _ in range(100):
                cur = time.perf_counter()
                observed_step_jumps.append(cur - prev)
                prev = cur
            dt = time.perf_counter() - t0
            observed_example_dts.append(dt)

    sess = RewindSession(
        run_dir=tmp_path / "oss_o1",
        seed=1,
        max_steps=50_000,
        suppress_exceptions=False,
    )
    res = sess.run(_program)
    assert res.status == "pass", res.failure
    assert sess.scheduler is not None
    assert sess.scheduler._time_poll_quantum_ns <= 20_000_000
    assert max(observed_step_jumps) < 0.02
    assert max(observed_example_dts) < 0.05  # strictly below Hypothesis 400ms / 200ms deadline


# ---------------------------------------------------------------------------
# OSS-O3: Pytest exit code 2 surfaces ModuleNotFoundError / ImportError / ERROR
# ---------------------------------------------------------------------------


def test_oss_o3_pytest_exit_code_2_surfaces_collection_import_error_in_harness_message(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    # 1. Missing import in test file (`pytest` exits with code 2)
    proj = tmp_path / "proj"
    (proj / "tests").mkdir(parents=True)
    (proj / "tests" / "test_missing_dep.py").write_text(
        "import pretend\n\ndef test_placeholder():\n    assert True\n",
        encoding="utf-8",
    )
    cfg = WorkerConfig(
        run_id="oss-o3-1",
        run_dir=tmp_path / "run_1",
        mode="run",
        strategy="pct",
        seed=1,
        depth=2,
        max_steps=50_000,
        timeout_virtual_ns=5_000_000_000,
        fork_from_step=None,
        parent_schedule_path=None,
        parent_events_path=None,
        target="tests/test_missing_dep.py",
        target_kind="pytest",
        preempt_on="shared-op",
        debug=False,
        unmanaged_block_ms=0,
        project_root=proj,
    )
    res = worker.execute_worker_config(cfg, write_result=True)
    assert res.status == "harness_error", res
    assert res.target_reached is False
    assert res.valid_completion is False
    assert res.failure is not None
    assert res.failure.kind == "harness_error"
    assert "ModuleNotFoundError: No module named 'pretend'" in res.failure.message
    assert "pytest exited with code 2" in res.failure.message

    # 2. Missing import in conftest.py (`pytest` exits with code 4) also surfaces ModuleNotFoundError
    proj_cf = tmp_path / "proj_cf"
    (proj_cf / "tests").mkdir(parents=True)
    (proj_cf / "tests" / "conftest.py").write_text("import pretend\n", encoding="utf-8")
    (proj_cf / "tests" / "test_ok.py").write_text("def test_ok():\n    pass\n", encoding="utf-8")
    cfg_cf = WorkerConfig(
        run_id="oss-o3-2",
        run_dir=tmp_path / "run_2",
        mode="run",
        strategy="pct",
        seed=1,
        depth=2,
        max_steps=50_000,
        timeout_virtual_ns=5_000_000_000,
        fork_from_step=None,
        parent_schedule_path=None,
        parent_events_path=None,
        target="tests/test_ok.py",
        target_kind="pytest",
        preempt_on="shared-op",
        debug=False,
        unmanaged_block_ms=0,
        project_root=proj_cf,
    )
    res_cf = worker.execute_worker_config(cfg_cf, write_result=True)
    assert res_cf.status == "harness_error", res_cf
    assert res_cf.target_reached is False
    assert res_cf.failure is not None
    assert res_cf.failure.kind == "harness_error"
    assert "ModuleNotFoundError: No module named 'pretend'" in res_cf.failure.message

    # 3. Synthetic stderr ERROR line when pytest exits with code 2 without collectreport
    def _fake_pytest_err2(args: list[str], plugins: list[Any]) -> int:
        sys.stderr.write("ERROR: collection failed due to ImportError: bad dependency\n")
        return 2

    monkeypatch.setattr(pytest, "main", _fake_pytest_err2)
    sess3 = RewindSession(
        run_dir=tmp_path / "run_3",
        seed=1,
        track_target_reached=True,
        target_name="tests/test_fake.py",
        suppress_exceptions=True,
    )
    res3 = sess3.run(
        lambda: worker._run_pytest_with_target_plugin(["tests/test_fake.py"], "tests/test_fake.py")
    )
    assert res3.status == "harness_error", res3
    assert res3.target_reached is False
    assert res3.failure is not None and res3.failure.kind == "harness_error"
    assert "ImportError: bad dependency" in res3.failure.message
