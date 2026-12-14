"""Regression tests for Wave P Carbon Python findings (P-PY-01..04)."""

from __future__ import annotations

import asyncio
import functools
import os
import sys
import threading
import types
import unittest
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest

from rewindpy import _orig, capsule_v2, patch, worker
from rewindpy.capsule_v2 import CapsuleV2, CapsuleV2Recorder, ClockRngKind, SyncOpKind
from rewindpy.monitor import _MISSING, _eval_mem_expr, _eval_passive_attr
from rewindpy.runtime import RewindSession


@pytest.fixture(autouse=True)
def _clean_wave_p_state():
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


# ---------------------------------------------------------------------------
# P-PY-01: monitor passive __dict__ verification avoids custom descriptors
# ---------------------------------------------------------------------------


def test_p_py_01_passive_dict_inspection_rejects_custom_descriptors_across_all_paths(
    tmp_path: Path,
) -> None:
    prop_calls: list[str] = []
    desc_calls: list[str] = []
    meta_calls: list[str] = []

    class Box:
        def __init__(self) -> None:
            self.val = 123

    box = Box()

    class CustomPropDictObj:
        cls_val = box

        def __init__(self) -> None:
            object.__setattr__(self, "_backing", {"val": box, "_box": box})

        @property
        def __dict__(self) -> dict[str, Any]:
            prop_calls.append("prop_dict")
            return object.__getattribute__(self, "_backing")

        @property
        def passive_prop(self) -> Box:
            return self._box

    class CustomDesc:
        def __get__(self, obj: Any, objtype: Any = None) -> Any:
            desc_calls.append("custom_desc")
            return {"val": box}

    class CustomDescDictObj:
        __dict__ = CustomDesc()  # type: ignore[assignment]

    class PlainDictValueObj:
        __dict__ = {"val": box}  # type: ignore[assignment]

    class MismatchedGetSetObj:
        __dict__ = BaseException.__dict__  # type: ignore[assignment]

    class WrongNameGetSetObj(Exception):
        __dict__ = BaseException.args  # type: ignore[assignment]

    class MetaCustomDict(type):
        @property
        def __dict__(cls) -> Any:  # type: ignore[override]
            meta_calls.append("meta_dict")
            return {}

    class MetaChild(metaclass=MetaCustomDict):
        val = box

    class BadThreadLocal(threading.local):
        @property
        def __dict__(self) -> dict[str, Any]:
            prop_calls.append("tl_prop_dict")
            return {"val": box}

    class SubCustomNS(SimpleNamespace):
        @property
        def __dict__(self) -> dict[str, Any]:  # type: ignore[override]
            prop_calls.append("sub_ns_prop_dict")
            return {"inner": box}

    class SlottedWithDict:
        __slots__ = ("slot_box", "__dict__")

        def __init__(self) -> None:
            self.slot_box = box
            self.extra = box

    prop_obj = CustomPropDictObj()
    desc_obj = CustomDescDictObj()
    plain_dict_obj = PlainDictValueObj()
    mismatched_obj = MismatchedGetSetObj()
    wrong_name_obj = WrongNameGetSetObj()
    bad_tl = BadThreadLocal()
    bad_ns = SubCustomNS()
    ns_obj = SimpleNamespace(inner=box)
    slotted_obj = SlottedWithDict()
    good_tl = threading.local()
    good_tl.inner = box
    frame = sys._getframe()

    prop_calls.clear()
    desc_calls.clear()
    meta_calls.clear()

    # Path 1: _eval_passive_attr
    assert _eval_passive_attr(prop_obj, "val") is _MISSING
    assert _eval_passive_attr(prop_obj, "cls_val") is _MISSING
    assert _eval_passive_attr(desc_obj, "val") is _MISSING
    assert _eval_passive_attr(plain_dict_obj, "val") is _MISSING
    assert _eval_passive_attr(mismatched_obj, "val") is _MISSING
    assert _eval_passive_attr(wrong_name_obj, "val") is _MISSING
    assert _eval_passive_attr(MetaChild, "val") is _MISSING
    assert _eval_passive_attr(bad_ns, "inner") is _MISSING

    # Path 2: _eval_mem_expr("attr", ...)
    assert _eval_mem_expr(("attr", ("local", "prop_obj"), "val"), frame) is _MISSING
    assert _eval_mem_expr(("attr", ("local", "prop_obj"), "cls_val"), frame) is _MISSING
    assert _eval_mem_expr(("attr", ("local", "prop_obj"), "passive_prop"), frame) is _MISSING
    assert _eval_mem_expr(("attr", ("local", "desc_obj"), "val"), frame) is _MISSING
    assert _eval_mem_expr(("attr", ("local", "plain_dict_obj"), "val"), frame) is _MISSING
    assert _eval_mem_expr(("attr", ("local", "mismatched_obj"), "val"), frame) is _MISSING
    assert _eval_mem_expr(("attr", ("local", "wrong_name_obj"), "val"), frame) is _MISSING
    assert _eval_mem_expr(("attr", ("local", "MetaChild"), "val"), frame) is _MISSING
    assert _eval_mem_expr(("attr", ("local", "bad_tl"), "val"), frame) is _MISSING
    assert _eval_mem_expr(("attr", ("local", "bad_ns"), "inner"), frame) is _MISSING

    assert prop_calls == []
    assert desc_calls == []
    assert meta_calls == []

    # Standard objects (normal instance, SimpleNamespace, slotted+__dict__, threading.local) work.
    assert _eval_passive_attr(box, "val") == 123
    assert _eval_mem_expr(("attr", ("local", "box"), "val"), frame) == 123
    assert _eval_passive_attr(ns_obj, "inner") is box
    assert _eval_mem_expr(("attr", ("local", "ns_obj"), "inner"), frame) is box
    assert _eval_passive_attr(slotted_obj, "extra") is box
    assert _eval_mem_expr(("attr", ("local", "slotted_obj"), "extra"), frame) is box
    assert _eval_mem_expr(("attr", ("local", "good_tl"), "inner"), frame) is box

    # Path 3: monitor._handle_race_instruction during live concurrent race detection
    class RaceCustomDict:
        def __init__(self) -> None:
            object.__setattr__(self, "_x", 0)

        @property
        def __dict__(self) -> dict[str, Any]:
            prop_calls.append("race_prop_dict")
            return {"x": 0}

        def read_x(self) -> int:
            return object.__getattribute__(self, "_x")

        def write_x(self, v: int) -> None:
            object.__setattr__(self, "_x", v)

    race_obj = RaceCustomDict()
    setattr_obj = CustomPropDictObj()
    setattr_obj_box = Box()

    def _program() -> None:
        def _w1() -> None:
            _ = race_obj.read_x()
            _ = setattr_obj.cls_val
            _ = setattr_obj_box.val

        def _w2() -> None:
            race_obj.write_x(1)
            setattr_obj_box.val = 2

        t1 = threading.Thread(target=_w1)
        t2 = threading.Thread(target=_w2)
        t1.start()
        t2.start()
        t1.join()
        t2.join()

    prop_calls.clear()
    res = RewindSession(
        run_dir=tmp_path / "ppy01_sess",
        seed=1,
        detect_races=True,
        suppress_exceptions=False,
    ).run(_program)
    assert res.status == "pass", res.failure
    assert prop_calls == []
    assert desc_calls == []
    assert meta_calls == []


# ---------------------------------------------------------------------------
# P-PY-02: begin_test() git metadata & reset_on_pass() unlink outside _lock
# ---------------------------------------------------------------------------


def test_p_py_02_begin_test_and_reset_on_pass_release_lock_for_audit_reentry(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    repo = tmp_path / "repo"
    git_dir = repo / ".git"
    (git_dir / "refs" / "heads").mkdir(parents=True)
    head_sha = "a" * 40
    (git_dir / "HEAD").write_text("ref: refs/heads/main\n", encoding="utf-8")
    (git_dir / "refs" / "heads" / "main").write_text(head_sha + "\n", encoding="utf-8")

    out_path = tmp_path / "cap" / "test.rwcap"
    rec = CapsuleV2Recorder(output_path=out_path, master_entropy_seed=17)

    real_open = _orig.orig_builtins_open
    begin_observations: list[tuple[str, bool]] = []
    audit_events: list[tuple[str, bool]] = []
    audit_active = False

    def _reentrant_git_open(file: Any, *args: Any, **kwargs: Any) -> Any:
        p = Path(file)
        if p.name in ("HEAD", "main"):
            begin_observations.append((p.name, rec._lock.locked()))
            # Re-enter recorder both on the current thread and from another thread.
            rec.record_clock_rng(ClockRngKind.SYSTEM_CLOCK, value_u64=11)
            _ = rec.is_frozen
            exc_box: list[BaseException] = []

            def _peer() -> None:
                try:
                    rec.record_sync(SyncOpKind.LOCK, resource_id=9)
                except BaseException as exc:
                    exc_box.append(exc)

            t = _orig.orig_Thread(target=_peer)
            t.start()
            t.join(timeout=3.0)
            assert not t.is_alive(), "begin_test deadlocked re-entering recorder from git open"
            assert exc_box == []
        return real_open(file, *args, **kwargs)

    def _audit_hook(event: str, _args: tuple[Any, ...]) -> None:
        if not audit_active:
            return
        if event in ("open", "os.remove"):
            audit_events.append((event, rec._lock.locked()))
            rec.record_clock_rng(ClockRngKind.SYSTEM_CLOCK, value_u64=22)

    sys.addaudithook(_audit_hook)
    monkeypatch.setattr(_orig, "orig_builtins_open", _reentrant_git_open)

    audit_active = True
    try:
        rec.begin_test("test_p_py_02_git", rootpath=repo)
    finally:
        audit_active = False

    assert rec._sys_props.get("git.sha") == head_sha
    assert ("HEAD", False) in begin_observations
    assert ("main", False) in begin_observations
    assert ("open", False) in audit_events

    # Verify reset_on_pass() unlinks stale file outside self._lock and allows re-entry.
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_bytes(b"stale")
    unlink_observations: list[bool] = []
    real_unlink = _orig.orig_os_unlink

    def _reentrant_unlink(path: str) -> None:
        if Path(path) == out_path:
            unlink_observations.append(rec._lock.locked())
            rec.record_clock_rng(ClockRngKind.SYSTEM_CLOCK, value_u64=33)
            _ = rec.is_frozen
            exc_box2: list[BaseException] = []

            def _peer_unlink() -> None:
                try:
                    rec.record_sync(SyncOpKind.UNLOCK, resource_id=9)
                except BaseException as exc:
                    exc_box2.append(exc)

            t = _orig.orig_Thread(target=_peer_unlink)
            t.start()
            t.join(timeout=3.0)
            assert not t.is_alive(), "reset_on_pass deadlocked re-entering recorder from unlink"
            assert exc_box2 == []
        real_unlink(path)

    monkeypatch.setattr(_orig, "orig_os_unlink", _reentrant_unlink)
    audit_events.clear()
    audit_active = True
    try:
        deleted = rec.reset_on_pass(target_id="test_p_py_02_git", stale_capsule_path=out_path)
    finally:
        audit_active = False

    assert deleted is True
    assert not out_path.exists()
    assert unlink_observations == [False]
    assert ("os.remove", False) in audit_events

    # Generation-aware coordination: a reset_on_pass does not delete a session-failed capsule.
    fail_path = tmp_path / "cap" / "failed.rwcap"
    rec.begin_test("test_fail", output_path=fail_path)
    cap_fail = rec.freeze_on_failure(
        target_id="test_fail",
        exception_class="AssertionError",
        message="failed",
        sample_threads=False,
    )
    assert rec.flush_frozen() == fail_path
    rec.begin_test("test_pass_same_path", output_path=fail_path)
    assert rec.reset_on_pass(target_id="test_pass_same_path", stale_capsule_path=fail_path) is False
    assert CapsuleV2.read_binary_file(fail_path) == cap_fail


# ---------------------------------------------------------------------------
# P-PY-03: flush_frozen() temp-file staging + generation-checked publication
# ---------------------------------------------------------------------------


def test_p_py_03_flush_frozen_stale_flush_cannot_overwrite_newer_capsule(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    out_path = tmp_path / "cap" / "shared.rwcap"
    rec = CapsuleV2Recorder(output_path=out_path, master_entropy_seed=101)

    rec.begin_test("test_A", output_path=out_path)
    rec.record_sync(SyncOpKind.LOCK, resource_id=1)
    rec.freeze_on_failure(
        target_id="test_A",
        exception_class="AssertionError",
        message="failure-A",
        sample_threads=False,
    )

    real_open = _orig.orig_builtins_open
    real_replace = _orig.orig_os_replace
    tmp_a_staged = threading.Event()
    allow_a_publish = threading.Event()
    saw_first_tmp = False
    tmp_a_path_box: list[Path] = []
    replace_observations: list[bool] = []

    def _coordinated_open(file: Any, *args: Any, **kwargs: Any) -> Any:
        nonlocal saw_first_tmp
        p = Path(file)
        fh = real_open(file, *args, **kwargs)
        if p.name.startswith(f".{out_path.name}.tmp.") and not saw_first_tmp:
            saw_first_tmp = True
            tmp_a_path_box.append(p)

            class _StallingFileWrapper:
                def __init__(self, inner: Any) -> None:
                    self._inner = inner

                def __enter__(self) -> _StallingFileWrapper:
                    self._inner.__enter__()
                    return self

                def __exit__(self, *exc_info: Any) -> Any:
                    res = self._inner.__exit__(*exc_info)
                    tmp_a_staged.set()
                    assert allow_a_publish.wait(timeout=5.0)
                    return res

                def __getattr__(self, name: str) -> Any:
                    return getattr(self._inner, name)

            return _StallingFileWrapper(fh)
        return fh

    def _reentrant_replace(src: str, dst: str) -> None:
        if Path(dst) == out_path:
            replace_observations.append(rec._lock.locked())
            rec.record_clock_rng(ClockRngKind.SYSTEM_CLOCK, value_u64=44)
            _ = rec.is_frozen
        real_replace(src, dst)

    monkeypatch.setattr(_orig, "orig_builtins_open", _coordinated_open)
    monkeypatch.setattr(_orig, "orig_os_replace", _reentrant_replace)

    flush_a_result: list[Path | None] = []
    flush_a_exc: list[BaseException] = []

    def _run_flush_a() -> None:
        try:
            flush_a_result.append(rec.flush_frozen())
        except BaseException as exc:
            flush_a_exc.append(exc)

    thread_a = _orig.orig_Thread(target=_run_flush_a)
    thread_a.start()
    assert tmp_a_staged.wait(timeout=5.0)

    # While Thread A is paused after staging tmp_A (before publishing), start B and flush B.
    rec.begin_test("test_B", output_path=out_path)
    rec.record_sync(SyncOpKind.LOCK, resource_id=2)
    cap_b = rec.freeze_on_failure(
        target_id="test_B",
        exception_class="RuntimeError",
        message="failure-B",
        sample_threads=False,
    )
    assert rec.flush_frozen() == out_path
    assert CapsuleV2.read_binary_file(out_path) == cap_b

    # Now let Thread A resume and attempt to publish stale tmp_A.
    allow_a_publish.set()
    thread_a.join(timeout=5.0)
    assert not thread_a.is_alive()
    assert flush_a_exc == []
    assert flush_a_result == [None]

    # Destination MUST still contain failure-B, and stale tmp_A must have been unlinked.
    final_cap = CapsuleV2.read_binary_file(out_path)
    assert final_cap == cap_b
    assert final_cap.failure_anchor.message == "failure-B"
    assert len(tmp_a_path_box) == 1
    assert not tmp_a_path_box[0].exists()
    assert [p for p in out_path.parent.iterdir() if ".tmp." in p.name] == []
    assert replace_observations == [False]


# ---------------------------------------------------------------------------
# P-PY-04: Unittest suite-level setUpClass/tearDownClass/setUpModule/tearDownModule validation
# ---------------------------------------------------------------------------


def test_p_py_04_unittest_class_and_module_lifecycle_validation_harness_error(
    tmp_path: Path, recwarn: pytest.WarningsRecorder, monkeypatch: pytest.MonkeyPatch
) -> None:
    def _run_case(
        filename: str,
        code: str,
        *,
        target_suffix: str = "",
        runner_kind: str,
        extra: str = "",
        run_id: str,
    ) -> Any:
        mod_path = tmp_path / filename
        mod_path.write_text(code, encoding="utf-8")
        mod_stem = mod_path.stem
        sys.modules.pop(mod_stem, None)
        target = f"{filename}{target_suffix}{extra}"
        fn, inc = worker._build_target_callable(
            SimpleNamespace(target_kind=runner_kind, target=target),
            tmp_path,
        )
        return RewindSession(
            run_dir=tmp_path / run_id,
            seed=1,
            include_paths=inc,
            project_root=tmp_path,
            track_target_reached=True,
            target_name=target,
            suppress_exceptions=True,
        ).run(fn)

    setup_class_cases = {
        "async_setup_class": """
import unittest
HITS = []
class Case(unittest.TestCase):
    @classmethod
    async def setUpClass(cls):
        HITS.append("async_setup_class_ran")
    def test_body(self):
        HITS.append("body_ran")
""",
        "gen_setup_class": """
import unittest
HITS = []
class Case(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        HITS.append("gen_setup_class_ran")
        yield 1
    def test_body(self):
        HITS.append("body_ran")
""",
        "leaky_setup_class": """
import unittest
HITS = []
async def _coro():
    HITS.append("coro_ran")
class Case(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        return _coro()
    def test_body(self):
        HITS.append("body_ran")
""",
        "async_class_cleanup": """
import unittest
HITS = []
async def _cleanup():
    HITS.append("async_class_cleanup_ran")
class Case(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.addClassCleanup(_cleanup)
    def test_body(self):
        HITS.append("body_ok")
""",
    }

    teardown_class_cases = {
        "async_teardown_class": """
import unittest
HITS = []
class Case(unittest.TestCase):
    @classmethod
    async def tearDownClass(cls):
        HITS.append("async_teardown_class_ran")
    def test_body(self):
        HITS.append("body_ok")
""",
        "leaky_teardown_class": """
import unittest
HITS = []
async def _coro():
    HITS.append("coro_ran")
class Case(unittest.TestCase):
    @classmethod
    def tearDownClass(cls):
        return _coro()
    def test_body(self):
        HITS.append("body_ok")
""",
        "gen_teardown_class": """
import unittest
HITS = []
class Case(unittest.TestCase):
    @classmethod
    def tearDownClass(cls):
        HITS.append("gen_teardown_class_ran")
        yield 1
    def test_body(self):
        HITS.append("body_ok")
""",
    }

    setup_module_cases = {
        "async_setup_module": """
import unittest
HITS = []
async def setUpModule():
    HITS.append("async_setup_module_ran")
class Case(unittest.TestCase):
    def test_body(self):
        HITS.append("body_ran")
""",
        "leaky_setup_module": """
import unittest
HITS = []
async def _coro():
    HITS.append("coro_ran")
def setUpModule():
    return _coro()
class Case(unittest.TestCase):
    def test_body(self):
        HITS.append("body_ran")
""",
        "gen_setup_module": """
import unittest
HITS = []
def setUpModule():
    HITS.append("gen_setup_module_ran")
    yield 1
class Case(unittest.TestCase):
    def test_body(self):
        HITS.append("body_ran")
""",
    }

    teardown_module_cases = {
        "async_teardown_module": """
import unittest
HITS = []
async def tearDownModule():
    HITS.append("async_teardown_module_ran")
class Case(unittest.TestCase):
    def test_body(self):
        HITS.append("body_ok")
""",
        "leaky_teardown_module": """
import unittest
HITS = []
async def _coro():
    HITS.append("coro_ran")
def tearDownModule():
    return _coro()
class Case(unittest.TestCase):
    def test_body(self):
        HITS.append("body_ok")
""",
        "gen_teardown_module": """
import unittest
HITS = []
def tearDownModule():
    HITS.append("gen_teardown_module_ran")
    yield 1
class Case(unittest.TestCase):
    def test_body(self):
        HITS.append("body_ok")
""",
    }

    for runner_kind in ("unittest", "pytest"):
        extra_variants = ("", " -p rewindpy.pytest_plugin") if runner_kind == "pytest" else ("",)
        for extra in extra_variants:
            for name, code in setup_class_cases.items():
                fname = f"test_p04_{runner_kind}_{bool(extra)}_{name}.py"
                res = _run_case(
                    fname,
                    code,
                    target_suffix="::Case::test_body",
                    runner_kind=runner_kind,
                    extra=extra,
                    run_id=f"run_{runner_kind}_{bool(extra)}_{name}",
                )
                assert res.status == "harness_error", (runner_kind, extra, name, res)
                assert res.failure is not None and res.failure.kind == "harness_error"
                hits = sys.modules[Path(fname).stem].HITS
                if name != "async_class_cleanup":
                    assert res.target_reached is False, (runner_kind, extra, name, res)
                    assert "body_ran" not in hits
                assert "async_setup_class_ran" not in hits
                assert "gen_setup_class_ran" not in hits
                assert "coro_ran" not in hits
                assert "async_class_cleanup_ran" not in hits

            for name, code in teardown_class_cases.items():
                fname = f"test_p04_{runner_kind}_{bool(extra)}_{name}.py"
                res = _run_case(
                    fname,
                    code,
                    target_suffix="::Case::test_body",
                    runner_kind=runner_kind,
                    extra=extra,
                    run_id=f"run_{runner_kind}_{bool(extra)}_{name}",
                )
                assert res.status == "harness_error", (runner_kind, extra, name, res)
                assert res.failure is not None and res.failure.kind == "harness_error"
                assert res.target_reached is True
                hits = sys.modules[Path(fname).stem].HITS
                assert "body_ok" in hits
                assert "async_teardown_class_ran" not in hits
                assert "gen_teardown_class_ran" not in hits
                assert "coro_ran" not in hits

            for name, code in setup_module_cases.items():
                fname = f"test_p04_{runner_kind}_{bool(extra)}_{name}.py"
                res = _run_case(
                    fname,
                    code,
                    target_suffix="::Case::test_body",
                    runner_kind=runner_kind,
                    extra=extra,
                    run_id=f"run_{runner_kind}_{bool(extra)}_{name}",
                )
                assert res.status == "harness_error", (runner_kind, extra, name, res)
                assert res.failure is not None and res.failure.kind == "harness_error"
                assert res.target_reached is False, (runner_kind, extra, name, res)
                hits = sys.modules[Path(fname).stem].HITS
                assert "body_ran" not in hits
                assert "async_setup_module_ran" not in hits
                assert "gen_setup_module_ran" not in hits
                assert "coro_ran" not in hits

            for name, code in teardown_module_cases.items():
                fname = f"test_p04_{runner_kind}_{bool(extra)}_{name}.py"
                res = _run_case(
                    fname,
                    code,
                    target_suffix="::Case::test_body",
                    runner_kind=runner_kind,
                    extra=extra,
                    run_id=f"run_{runner_kind}_{bool(extra)}_{name}",
                )
                assert res.status == "harness_error", (runner_kind, extra, name, res)
                assert res.failure is not None and res.failure.kind == "harness_error"
                assert res.target_reached is True
                hits = sys.modules[Path(fname).stem].HITS
                assert "body_ok" in hits
                assert "async_teardown_module_ran" not in hits
                assert "gen_teardown_module_ran" not in hits
                assert "coro_ran" not in hits

        # Valid synchronous adapters on setUpModule / setUpClass / tearDownClass / tearDownModule pass.
        valid_fname = f"test_p04_{runner_kind}_valid_suite_adapters.py"
        valid_code = """
import asyncio
import functools
import unittest

HITS = []

def _sync_adapter(coro_fn):
    @functools.wraps(coro_fn)
    def wrapper(*args, **kwargs):
        return asyncio.run(coro_fn(*args, **kwargs))
    return wrapper

@_sync_adapter
async def setUpModule():
    await asyncio.sleep(0)
    HITS.append("mod_setup")

@_sync_adapter
async def tearDownModule():
    await asyncio.sleep(0)
    HITS.append("mod_teardown")

class ValidSuiteCase(unittest.TestCase):
    @classmethod
    @_sync_adapter
    async def setUpClass(cls):
        await asyncio.sleep(0)
        HITS.append("cls_setup")

    def test_body(self):
        HITS.append("body")

    @classmethod
    @_sync_adapter
    async def tearDownClass(cls):
        await asyncio.sleep(0)
        HITS.append("cls_teardown")
"""
        res_ok = _run_case(
            valid_fname,
            valid_code,
            target_suffix="::ValidSuiteCase::test_body",
            runner_kind=runner_kind,
            run_id=f"run_{runner_kind}_valid",
        )
        assert res_ok.status == "pass", (runner_kind, res_ok.failure)
        assert res_ok.target_reached is True
        assert sys.modules[Path(valid_fname).stem].HITS == [
            "mod_setup",
            "cls_setup",
            "body",
            "cls_teardown",
            "mod_teardown",
        ]

    # Also verify _without_pytest mixed module path (lines 2581-2592) and -m unittest CLI path.
    mixed_fname = "test_p04_mixed_without_pytest.py"
    mixed_path = tmp_path / mixed_fname
    mixed_path.write_text(
        """
import unittest

HITS = []

def test_plain_pytest():
    HITS.append("plain_pytest")

class MixedCase(unittest.TestCase):
    @classmethod
    async def setUpClass(cls):
        HITS.append("mixed_async_setup_class")

    def test_ut(self):
        HITS.append("mixed_ut_body")
""",
        encoding="utf-8",
    )
    monkeypatch.syspath_prepend(str(tmp_path))
    monkeypatch.setattr(worker.importlib.util, "find_spec", lambda _name: None)
    sys.modules.pop(mixed_path.stem, None)
    fn_mix, inc_mix = worker._build_target_callable(
        SimpleNamespace(target_kind="pytest", target=mixed_fname),
        tmp_path,
    )
    res_mix = RewindSession(
        run_dir=tmp_path / "run_mixed_without_pytest",
        seed=1,
        include_paths=inc_mix,
        project_root=tmp_path,
        track_target_reached=True,
        target_name=mixed_fname,
        suppress_exceptions=True,
    ).run(fn_mix)
    assert res_mix.status == "harness_error", res_mix
    assert res_mix.failure is not None and res_mix.failure.kind == "harness_error"
    assert "mixed_async_setup_class" not in sys.modules[mixed_path.stem].HITS
    assert "mixed_ut_body" not in sys.modules[mixed_path.stem].HITS

    # -m unittest CLI invocation with async setUpModule.
    cli_fname = "test_p04_cli_async_mod.py"
    (tmp_path / cli_fname).write_text(
        """
import unittest
HITS = []
async def setUpModule():
    HITS.append("cli_async_setup_module")
class CliCase(unittest.TestCase):
    def test_one(self):
        HITS.append("cli_body")
""",
        encoding="utf-8",
    )
    sys.modules.pop(Path(cli_fname).stem, None)
    fn_cli, inc_cli = worker._build_target_callable(
        SimpleNamespace(target_kind="unittest", target=f"-m unittest {cli_fname}"),
        tmp_path,
    )
    res_cli = RewindSession(
        run_dir=tmp_path / "run_cli",
        seed=1,
        include_paths=inc_cli,
        project_root=tmp_path,
        track_target_reached=True,
        target_name=cli_fname,
        suppress_exceptions=True,
    ).run(fn_cli)
    assert res_cli.status == "harness_error", res_cli
    assert res_cli.failure is not None and res_cli.failure.kind == "harness_error"
    assert res_cli.target_reached is False
    assert sys.modules[Path(cli_fname).stem].HITS == []

    # Direct unittest.TextTestRunner under _guard_sync_unittest_methods() with addModuleCleanup.
    mod_cleanup_fname = "test_p04_mod_cleanup.py"
    (tmp_path / mod_cleanup_fname).write_text(
        """
import unittest
HITS = []
async def _async_mod_cleanup():
    HITS.append("async_mod_cleanup_ran")
class ModCleanupCase(unittest.TestCase):
    def setUp(self):
        unittest.addModuleCleanup(_async_mod_cleanup)
    def test_one(self):
        HITS.append("mod_cleanup_body")
""",
        encoding="utf-8",
    )
    sys.modules.pop(Path(mod_cleanup_fname).stem, None)
    monkeypatch.setattr(
        worker.importlib.util, "find_spec", importlib_find_spec := __import__("importlib.util").util.find_spec
    )
    _ = importlib_find_spec
    fn_mc, inc_mc = worker._build_target_callable(
        SimpleNamespace(target_kind="unittest", target=f"{mod_cleanup_fname}::ModCleanupCase::test_one"),
        tmp_path,
    )
    res_mc = RewindSession(
        run_dir=tmp_path / "run_mod_cleanup",
        seed=1,
        include_paths=inc_mc,
        project_root=tmp_path,
        track_target_reached=True,
        target_name=mod_cleanup_fname,
        suppress_exceptions=True,
    ).run(fn_mc)
    assert res_mc.status == "harness_error", res_mc
    assert res_mc.failure is not None and res_mc.failure.kind == "harness_error"
    assert "async_mod_cleanup_ran" not in sys.modules[Path(mod_cleanup_fname).stem].HITS

    # Multi-test class with async setUpClass & async tearDownClass in both pytest and unittest,
    # plus direct unittest.TextTestRunner under _guard_sync_unittest_methods().
    multi_setup_fname = "test_p04_multi_async_setup_cls.py"
    multi_setup_code = """
import unittest
HITS = []
class MultiCase(unittest.TestCase):
    async def setUpClass(cls):
        HITS.append("undecorated_async_setup_class")
    def test_one(self):
        HITS.append("one")
    def test_two(self):
        HITS.append("two")
"""
    for rk in ("unittest", "pytest"):
        res_ms = _run_case(
            multi_setup_fname,
            multi_setup_code,
            target_suffix="",
            runner_kind=rk,
            run_id=f"run_multi_setup_{rk}",
        )
        assert res_ms.status == "harness_error", (rk, res_ms)
        assert res_ms.target_reached is False, (rk, res_ms)
        assert sys.modules[Path(multi_setup_fname).stem].HITS == []

    multi_td_fname = "test_p04_multi_async_td_cls.py"
    multi_td_code = """
import unittest
HITS = []
class MultiTdCase(unittest.TestCase):
    @classmethod
    async def tearDownClass(cls):
        HITS.append("async_td_cls")
    def test_one(self):
        HITS.append("one")
    def test_two(self):
        HITS.append("two")
"""
    for rk in ("unittest", "pytest"):
        sys.modules.pop(Path(multi_td_fname).stem, None)
        res_mt = _run_case(
            multi_td_fname,
            multi_td_code,
            target_suffix="",
            runner_kind=rk,
            run_id=f"run_multi_td_{rk}",
        )
        assert res_mt.status == "harness_error", (rk, res_mt)
        assert res_mt.target_reached is True, (rk, res_mt)
        hits_mt = sys.modules[Path(multi_td_fname).stem].HITS
        assert set(hits_mt) == {"one", "two"}

    class DirectAsyncSetUpClass(unittest.TestCase):
        @classmethod
        async def setUpClass(cls) -> None:
            raise AssertionError("must not execute")

        def test_direct(self) -> None:
            raise AssertionError("must not execute")

    suite = unittest.defaultTestLoader.loadTestsFromTestCase(DirectAsyncSetUpClass)
    with open(os.devnull, "w", encoding="utf-8") as devnull:
        with worker._guard_sync_unittest_methods():
            direct_res = unittest.TextTestRunner(stream=devnull).run(suite)
    assert not direct_res.wasSuccessful()
    assert len(direct_res.errors) == 1
    assert worker._UNSUPPORTED_UNITTEST_LIFECYCLE_PREFIX in direct_res.errors[0][1]

    assert [w for w in recwarn if "never awaited" in str(w.message)] == []
