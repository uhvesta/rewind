"""Regression tests for Wave Q Carbon Python findings (Q-PY-01..03)."""

from __future__ import annotations

import asyncio
import functools
import socket
import sys
import threading
import unittest
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest

from rewindpy import _orig, patch, worker
from rewindpy.protocol import EventWriter, ScheduleWriter
from rewindpy.runtime import RewindSession
from rewindpy.scheduler import RewindScheduler


@pytest.fixture(autouse=True)
def _clean_wave_q_state():
    was_patched = patch._PATCHED
    patch.uninstall_patches()
    try:
        yield
    finally:
        patch.uninstall_patches()
        if was_patched:
            patch.install_patches()


def _run_pytest_or_without_pytest(
    tmp_path: Path,
    filename: str,
    code: str,
    *,
    target_suffix: str = "",
    runner_kind: str = "pytest",
    extra: str = "",
    run_id: str,
) -> Any:
    mod_path = tmp_path / filename
    mod_path.write_text(code, encoding="utf-8")
    sys.modules.pop(mod_path.stem, None)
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


# ---------------------------------------------------------------------------
# Q-PY-01: _cooperative_socket_recv() bypasses polling when MSG_DONTWAIT is set
# ---------------------------------------------------------------------------


@pytest.mark.skipif(not hasattr(socket, "MSG_DONTWAIT"), reason="socket.MSG_DONTWAIT required")
def test_q_py_01_cooperative_socket_recv_msg_dontwait_bypasses_polling(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    msg_dontwait = socket.MSG_DONTWAIT
    msg_peek = getattr(socket, "MSG_PEEK", 0)

    # 1) Direct spy test on _cooperative_socket_recv(), _patched_socket_recv(), and _patched_socket_recv_into().
    class SpySocket:
        type = socket.SOCK_STREAM

        def __init__(self, timeout: float | None) -> None:
            self._timeout = timeout
            self.settimeout_calls: list[float | None] = []
            self.timeouts_at_io: list[float | None] = []

        def gettimeout(self) -> float | None:
            return self._timeout

        def settimeout(self, val: float | None) -> None:
            self.settimeout_calls.append(val)
            self._timeout = val

    sched_dir = tmp_path / "spy_sched"
    sched_dir.mkdir()
    sched = RewindScheduler(
        mode="run",
        strategy="pct",
        seed=1,
        depth=2,
        max_steps=1000,
        timeout_virtual_ns=5_000_000_000,
        schedule_writer=ScheduleWriter(sched_dir / "schedule.bin", seed=1),
        event_writer=EventWriter(sched_dir / "events.jsonl"),
        detect_races=False,
        unmanaged_block_ms=0,
        record_manifest=False,
    )
    sched.start()
    try:
        with monkeypatch.context() as mp:
            sched.live_thread_count = 2
            yield_calls: list[str] = []

            def _forbid_yield(*, loc: str = "", step_ns: int = 1_000_000) -> None:
                yield_calls.append(loc)
                raise AssertionError("selector_yield must not be called for MSG_DONTWAIT")

            mp.setattr(patch, "get_active_scheduler", lambda: sched)
            mp.setattr(patch, "_caller_loc", lambda _s: "spy.py:1")
            mp.setattr(sched, "selector_yield", _forbid_yield)

            spy = SpySocket(5.0)

            def _immediate_would_block() -> bytes:
                spy.timeouts_at_io.append(spy.gettimeout())
                raise BlockingIOError(11, "Resource temporarily unavailable")

            with pytest.raises(BlockingIOError):
                patch._cooperative_socket_recv(spy, _immediate_would_block, flags=msg_dontwait)
            assert spy.settimeout_calls == []
            assert spy.timeouts_at_io == [5.0]
            assert spy.gettimeout() == 5.0
            assert yield_calls == []

            def _fake_orig_recv(self_sock: Any, bufsize: int, flags: int = 0) -> bytes:
                self_sock.timeouts_at_io.append(self_sock.gettimeout())
                assert flags == msg_dontwait
                raise BlockingIOError(11, "Resource temporarily unavailable")

            def _fake_orig_recv_into(
                self_sock: Any, buf: Any, nbytes: int = 0, flags: int = 0
            ) -> int:
                self_sock.timeouts_at_io.append(self_sock.gettimeout())
                assert flags == msg_dontwait
                raise BlockingIOError(11, "Resource temporarily unavailable")

            mp.setattr(_orig, "orig_socket_recv", _fake_orig_recv)
            mp.setattr(_orig, "orig_socket_recv_into", _fake_orig_recv_into)

            with pytest.raises(BlockingIOError):
                patch._patched_socket_recv(spy, 16, msg_dontwait)
            with pytest.raises(BlockingIOError):
                patch._patched_socket_recv_into(spy, bytearray(16), 16, msg_dontwait)
            assert spy.settimeout_calls == []
            assert spy.timeouts_at_io == [5.0, 5.0, 5.0]
            assert spy.gettimeout() == 5.0
            assert yield_calls == []
    finally:
        sched.finish()

    # 2) End-to-end RewindSession with real socketpair and 2 managed threads.
    events: dict[str, Any] = {}

    def _program() -> None:
        s1, s2 = socket.socketpair()
        ready_for_blocking_send = threading.Event()
        try:
            def _sender() -> None:
                ready_for_blocking_send.wait()
                s2.sendall(b"hello")

            t = threading.Thread(target=_sender)
            t.start()

            # Blocking (None) and nonblocking (0.0) timeouts raise BlockingIOError immediately on MSG_DONTWAIT.
            for init_to in (None, 0.0):
                s1.settimeout(init_to)
                try:
                    s1.recv(16, msg_dontwait)
                except BlockingIOError:
                    events[f"recv_err_{init_to}"] = True
                assert s1.gettimeout() == init_to

                buf = bytearray(16)
                try:
                    s1.recv_into(buf, 16, msg_dontwait)
                except BlockingIOError:
                    events[f"recv_into_16_{init_to}"] = True
                assert s1.gettimeout() == init_to

                try:
                    s1.recv_into(buf, 0, msg_dontwait)
                except BlockingIOError:
                    events[f"recv_into_0_{init_to}"] = True
                assert s1.gettimeout() == init_to

                if msg_peek:
                    try:
                        s1.recv(16, msg_dontwait | msg_peek)
                    except BlockingIOError:
                        events[f"recv_peek_{init_to}"] = True
                    assert s1.gettimeout() == init_to

            # Trigger sender and verify normal cooperative recv still delivers data, plus MSG_DONTWAIT read.
            ready_for_blocking_send.set()
            s1.settimeout(2.0)
            first = s1.recv(2)
            assert first == b"he"
            assert s1.gettimeout() == 2.0

            rest = bytearray(8)
            n = s1.recv_into(rest, 3, msg_dontwait) if True else 0
            assert n <= 3
            got = bytes(rest[:n])
            while len(got) < 3:
                got += s1.recv(3 - len(got))
            assert got == b"llo"
            t.join()
        finally:
            s1.close()
            s2.close()

    res = RewindSession(
        run_dir=tmp_path / "qpy01_e2e",
        seed=1,
        max_steps=50_000,
        suppress_exceptions=False,
    ).run(_program)
    assert res.status == "pass", res.failure
    for init_to in (None, 0.0):
        assert events[f"recv_err_{init_to}"] is True
        assert events[f"recv_into_16_{init_to}"] is True
        assert events[f"recv_into_0_{init_to}"] is True
        if msg_peek:
            assert events[f"recv_peek_{init_to}"] is True


# ---------------------------------------------------------------------------
# Q-PY-02: Pytest xUnit lifecycle hook validation under _TargetReachedPlugin
# ---------------------------------------------------------------------------


def test_q_py_02_pytest_xunit_lifecycle_validation_harness_error(
    tmp_path: Path, recwarn: pytest.WarningsRecorder
) -> None:
    setup_cases: list[tuple[str, str, bool]] = [
        # (case_name, code, expect_reached=False)
        (
            "async_setup_module",
            """
HITS = []
async def setup_module(mod):
    HITS.append("should_not_run")
def test_a():
    HITS.append("body_a")
def test_b():
    HITS.append("body_b")
""",
            False,
        ),
        (
            "gen_setup_module",
            """
HITS = []
def setup_module():
    HITS.append("should_not_run")
    yield 1
def test_a():
    HITS.append("body_a")
""",
            False,
        ),
        (
            "ret_coro_setup_module",
            """
HITS = []
async def _coro():
    HITS.append("coro_ran")
def setup_module(mod):
    return _coro()
def test_a():
    HITS.append("body_a")
""",
            False,
        ),
        (
            "ret_gen_setup_module",
            """
HITS = []
def _gen():
    yield 1
def setup_module():
    return _gen()
def test_a():
    HITS.append("body_a")
""",
            False,
        ),
        (
            "async_setup_function",
            """
HITS = []
async def setup_function(fn):
    HITS.append("should_not_run")
def test_a():
    HITS.append("body_a")
""",
            False,
        ),
        (
            "gen_setup_function",
            """
HITS = []
def setup_function():
    HITS.append("should_not_run")
    yield
def test_a():
    HITS.append("body_a")
""",
            False,
        ),
        (
            "ret_coro_setup_function",
            """
HITS = []
async def _coro():
    HITS.append("coro_ran")
def setup_function(fn):
    return _coro()
def test_a():
    HITS.append("body_a")
""",
            False,
        ),
        (
            "async_setup_class_classmethod",
            """
HITS = []
class TestCls:
    @classmethod
    async def setup_class(cls):
        HITS.append("should_not_run")
    def test_a(self):
        HITS.append("body_a")
    def test_b(self):
        HITS.append("body_b")
""",
            False,
        ),
        (
            "gen_setup_class_plain",
            """
HITS = []
class TestCls:
    def setup_class(cls):
        HITS.append("should_not_run")
        yield 1
    def test_a(self):
        HITS.append("body_a")
""",
            False,
        ),
        (
            "ret_coro_setup_class",
            """
HITS = []
async def _coro():
    HITS.append("coro_ran")
class TestCls:
    @classmethod
    def setup_class(cls):
        return _coro()
    def test_a(self):
        HITS.append("body_a")
""",
            False,
        ),
        (
            "async_setup_class_staticmethod",
            """
HITS = []
class TestCls:
    @staticmethod
    async def setup_class():
        HITS.append("should_not_run")
    def test_a(self):
        HITS.append("body_a")
""",
            False,
        ),
        (
            "async_setup_method",
            """
HITS = []
class TestCls:
    async def setup_method(self, method):
        HITS.append("should_not_run")
    def test_a(self):
        HITS.append("body_a")
    def test_b(self):
        HITS.append("body_b")
""",
            False,
        ),
        (
            "gen_setup_method",
            """
HITS = []
class TestCls:
    def setup_method(self):
        HITS.append("should_not_run")
        yield
    def test_a(self):
        HITS.append("body_a")
""",
            False,
        ),
        (
            "ret_gen_setup_method",
            """
HITS = []
def _gen():
    yield 1
class TestCls:
    def setup_method(self, method):
        return _gen()
    def test_a(self):
        HITS.append("body_a")
""",
            False,
        ),
        (
            "unittest_async_setup_method",
            """
import unittest
HITS = []
class Case(unittest.TestCase):
    async def setup_method(self, method):
        HITS.append("should_not_run")
    def test_a(self):
        HITS.append("body_a")
""",
            False,
        ),
        (
            "unittest_async_setup_class",
            """
import unittest
HITS = []
class Case(unittest.TestCase):
    @classmethod
    async def setup_class(cls):
        HITS.append("should_not_run")
    def test_a(self):
        HITS.append("body_a")
""",
            False,
        ),
    ]

    teardown_cases: list[tuple[str, str]] = [
        (
            "async_teardown_module",
            """
HITS = []
async def teardown_module(mod):
    HITS.append("should_not_run")
def test_a():
    HITS.append("body_ok")
""",
        ),
        (
            "ret_gen_teardown_module",
            """
HITS = []
def _gen():
    yield 1
def teardown_module():
    return _gen()
def test_a():
    HITS.append("body_ok")
""",
        ),
        (
            "mixed_setup_ut_teardown_pt_async",
            """
HITS = []
def setUpModule():
    HITS.append("ut_setup")
async def teardown_module(mod):
    HITS.append("should_not_run")
def test_a():
    HITS.append("body_ok")
""",
        ),
        (
            "async_teardown_function",
            """
HITS = []
async def teardown_function(fn):
    HITS.append("should_not_run")
def test_a():
    HITS.append("body_ok")
""",
        ),
        (
            "ret_coro_teardown_function",
            """
HITS = []
async def _coro():
    HITS.append("coro_ran")
def teardown_function():
    return _coro()
def test_a():
    HITS.append("body_ok")
""",
        ),
        (
            "gen_teardown_class",
            """
HITS = []
class TestCls:
    @classmethod
    def teardown_class(cls):
        HITS.append("should_not_run")
        yield 1
    def test_a(self):
        HITS.append("body_ok")
""",
        ),
        (
            "ret_coro_teardown_class",
            """
HITS = []
async def _coro():
    HITS.append("coro_ran")
class TestCls:
    @classmethod
    def teardown_class(cls):
        return _coro()
    def test_a(self):
        HITS.append("body_ok")
""",
        ),
        (
            "async_teardown_method",
            """
HITS = []
class TestCls:
    async def teardown_method(self, method):
        HITS.append("should_not_run")
    def test_a(self):
        HITS.append("body_ok")
""",
        ),
        (
            "ret_coro_teardown_method",
            """
HITS = []
async def _coro():
    HITS.append("coro_ran")
class TestCls:
    def teardown_method(self):
        return _coro()
    def test_a(self):
        HITS.append("body_ok")
""",
        ),
        (
            "unittest_ret_coro_teardown_method",
            """
import unittest
HITS = []
class Case(unittest.TestCase):
    def teardown_method(self, method):
        async def _c():
            HITS.append("coro_ran")
        return _c()
    def test_a(self):
        HITS.append("body_ok")
""",
        ),
    ]

    for extra in ("", " -p rewindpy.pytest_plugin"):
        for name, code, expect_reached in setup_cases:
            fname = f"test_q02_setup_{bool(extra)}_{name}.py"
            res = _run_pytest_or_without_pytest(
                tmp_path,
                fname,
                code,
                extra=extra,
                run_id=f"run_q02_setup_{bool(extra)}_{name}",
            )
            assert res.status == "harness_error", (extra, name, res)
            assert res.failure is not None and res.failure.kind == "harness_error"
            assert res.target_reached is expect_reached, (extra, name, res)
            hits = sys.modules[Path(fname).stem].HITS
            assert hits == [], (extra, name, hits)

        for name, code in teardown_cases:
            fname = f"test_q02_td_{bool(extra)}_{name}.py"
            res = _run_pytest_or_without_pytest(
                tmp_path,
                fname,
                code,
                extra=extra,
                run_id=f"run_q02_td_{bool(extra)}_{name}",
            )
            assert res.status == "harness_error", (extra, name, res)
            assert res.failure is not None and res.failure.kind == "harness_error"
            assert res.target_reached is True, (extra, name, res)
            hits = sys.modules[Path(fname).stem].HITS
            assert "body_ok" in hits
            assert "should_not_run" not in hits
            assert "coro_ran" not in hits

    # Also verify Package (__init__.py) setup_module validation under pytest.
    pkg_dir = tmp_path / "q02_pkg"
    pkg_dir.mkdir()
    (pkg_dir / "__init__.py").write_text(
        """
HITS = []
async def setup_module(mod):
    HITS.append("pkg_should_not_run")
""",
        encoding="utf-8",
    )
    (pkg_dir / "test_in_pkg.py").write_text(
        """
def test_ok():
    pass
""",
        encoding="utf-8",
    )
    fn_pkg, inc_pkg = worker._build_target_callable(
        SimpleNamespace(target_kind="pytest", target="q02_pkg/test_in_pkg.py"),
        tmp_path,
    )
    res_pkg = RewindSession(
        run_dir=tmp_path / "run_q02_pkg",
        seed=1,
        include_paths=inc_pkg,
        project_root=tmp_path,
        track_target_reached=True,
        target_name="q02_pkg/test_in_pkg.py",
        suppress_exceptions=True,
    ).run(fn_pkg)
    assert res_pkg.status == "harness_error", res_pkg
    assert res_pkg.failure is not None and res_pkg.failure.kind == "harness_error"
    assert res_pkg.target_reached is False

    # Valid synchronous xUnit hooks & genuine @pytest.fixture named like an xUnit hook still pass.
    valid_fname = "test_q02_valid_xunit.py"
    valid_code = """
import pytest

LOG = []

def setup_module(mod):
    LOG.append(("setup_module", mod.__name__))

def teardown_module(mod):
    LOG.append(("teardown_module", mod.__name__))

def setup_function(fn):
    LOG.append(("setup_function", fn.__name__))

def teardown_function(fn):
    LOG.append(("teardown_function", fn.__name__))

def test_top():
    LOG.append("test_top")

class TestGroup:
    @classmethod
    def setup_class(cls):
        LOG.append(("setup_class", cls.__name__))

    @classmethod
    def teardown_class(cls):
        LOG.append(("teardown_class", cls.__name__))

    def setup_method(self, method):
        LOG.append(("setup_method", method.__name__))

    def teardown_method(self, method):
        LOG.append(("teardown_method", method.__name__))

    def test_m(self):
        LOG.append("test_m")

class TestFixtureNamedLikeHook:
    @pytest.fixture
    def setup_method(self):
        LOG.append("fixture_setup")
        yield "ok"
        LOG.append("fixture_teardown")

    def test_with_fixture(self, setup_method):
        assert setup_method == "ok"
        LOG.append("test_with_fixture")
"""
    res_ok = _run_pytest_or_without_pytest(
        tmp_path,
        valid_fname,
        valid_code,
        run_id="run_q02_valid",
    )
    assert res_ok.status == "pass", res_ok.failure
    assert res_ok.target_reached is True
    assert sys.modules[Path(valid_fname).stem].LOG == [
        ("setup_module", Path(valid_fname).stem),
        ("setup_function", "test_top"),
        "test_top",
        ("teardown_function", "test_top"),
        ("setup_class", "TestGroup"),
        ("setup_method", "test_m"),
        "test_m",
        ("teardown_method", "test_m"),
        ("teardown_class", "TestGroup"),
        "fixture_setup",
        "test_with_fixture",
        "fixture_teardown",
        ("teardown_module", Path(valid_fname).stem),
    ]

    # setup_function is NOT called for class methods (matches pytest semantics).
    fn_cls_only = "test_q02_cls_ignores_setup_function.py"
    res_cls_only = _run_pytest_or_without_pytest(
        tmp_path,
        fn_cls_only,
        """
LOG = []
async def setup_function(fn):
    LOG.append("should_not_run")
class TestOnly:
    def test_m(self):
        LOG.append("body_m")
""",
        run_id="run_q02_cls_ignores_setup_function",
    )
    assert res_cls_only.status == "pass", res_cls_only.failure
    assert sys.modules[Path(fn_cls_only).stem].LOG == ["body_m"]

    assert [w for w in recwarn if "never awaited" in str(w.message)] == []


# ---------------------------------------------------------------------------
# Q-PY-03: _without_pytest() / _run_in_module_and_class_scope() camelCase hooks
# ---------------------------------------------------------------------------


def test_q_py_03_without_pytest_camelcase_module_hooks_precedence_and_mixed_modules(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.syspath_prepend(str(tmp_path))

    # 1. Pure pytest module using camelCase setUpModule / tearDownModule (no setup_module).
    (tmp_path / "qpy03_pure_camel.py").write_text(
        """
LOG = []

def setUpModule():
    LOG.append("setUpModule")

def tearDownModule():
    LOG.append("tearDownModule")

def test_fn():
    LOG.append("test_fn")

class TestCls:
    def test_m(self):
        LOG.append("test_m")
""",
        encoding="utf-8",
    )

    # 2. Mixed pytest + unittest module with camelCase setUpModule / tearDownModule + addModuleCleanup.
    (tmp_path / "qpy03_mixed_camel.py").write_text(
        """
import unittest

LOG = []

def setUpModule():
    LOG.append("setUpModule")
    unittest.addModuleCleanup(lambda: LOG.append("module_cleanup"))

def tearDownModule():
    LOG.append("tearDownModule")

def test_pt():
    LOG.append("test_pt")

class UtCase(unittest.TestCase):
    def test_ut(self):
        LOG.append("test_ut")
""",
        encoding="utf-8",
    )

    # 3. Precedence: both setUpModule + setup_module and tearDownModule + teardown_module.
    precedence_code = """
import unittest

LOG = []

def setUpModule():
    LOG.append("camel_setup")

def setup_module(mod):
    LOG.append("lower_setup_must_not_run")

def tearDownModule():
    LOG.append("camel_teardown")

def teardown_module(mod):
    LOG.append("lower_teardown_must_not_run")

def test_pt():
    LOG.append("test_pt")

class UtCase(unittest.TestCase):
    def test_ut(self):
        LOG.append("test_ut")
"""
    (tmp_path / "qpy03_precedence.py").write_text(precedence_code, encoding="utf-8")

    # 4. Cross-mixed styles: setUpModule + teardown_module, and setup_module + tearDownModule.
    (tmp_path / "qpy03_cross_1.py").write_text(
        """
import unittest

LOG = []

def setUpModule():
    LOG.append("camel_setup")

def teardown_module(mod):
    LOG.append(("lower_teardown", mod.__name__))

def test_pt():
    LOG.append("test_pt")

class UtCase(unittest.TestCase):
    def test_ut(self):
        LOG.append("test_ut")
""",
        encoding="utf-8",
    )
    (tmp_path / "qpy03_cross_2.py").write_text(
        """
import unittest

LOG = []

def setup_module(mod):
    LOG.append(("lower_setup", mod.__name__))

def tearDownModule():
    LOG.append("camel_teardown")

class UtCase(unittest.TestCase):
    def test_ut(self):
        LOG.append("test_ut")
""",
        encoding="utf-8",
    )

    # 5. Failing setUpModule skips bodies and tearDownModule, keeping target_reached=False.
    (tmp_path / "qpy03_fail_camel_setup.py").write_text(
        """
import unittest

LOG = []

def setUpModule():
    LOG.append("setup_boom")
    raise RuntimeError("boom")

def tearDownModule():
    LOG.append("teardown_must_not_run")

def test_pt():
    LOG.append("body_must_not_run")

class UtCase(unittest.TestCase):
    def test_ut(self):
        LOG.append("ut_must_not_run")
""",
        encoding="utf-8",
    )

    # 6. Invalid async setUpModule in mixed/pure module under _without_pytest -> harness_error.
    (tmp_path / "qpy03_async_camel_setup.py").write_text(
        """
LOG = []

async def setUpModule():
    LOG.append("async_must_not_run")

def test_pt():
    LOG.append("body_must_not_run")
""",
        encoding="utf-8",
    )

    # Compare pytest parity on precedence file BEFORE mocking find_spec.
    sys.modules.pop("qpy03_precedence", None)
    fn_pt, inc_pt = worker._build_target_callable(
        SimpleNamespace(target_kind="pytest", target="qpy03_precedence.py"),
        tmp_path,
    )
    res_pt = RewindSession(
        run_dir=tmp_path / "run_pytest_precedence",
        seed=1,
        include_paths=inc_pt,
        project_root=tmp_path,
        track_target_reached=True,
        suppress_exceptions=False,
    ).run(fn_pt)
    assert res_pt.status == "pass", res_pt.failure
    assert sys.modules["qpy03_precedence"].LOG == [
        "camel_setup",
        "test_pt",
        "test_ut",
        "camel_teardown",
    ]

    # Now exercise _without_pytest (with pytest absent).
    monkeypatch.setattr(worker.importlib.util, "find_spec", lambda _name: None)

    for target, mod_name, expected in [
        ("qpy03_pure_camel.py", "qpy03_pure_camel", ["setUpModule", "test_fn", "test_m", "tearDownModule"]),
        ("qpy03_pure_camel.py::test_fn", "qpy03_pure_camel", ["setUpModule", "test_fn", "tearDownModule"]),
        ("qpy03_pure_camel.py::TestCls", "qpy03_pure_camel", ["setUpModule", "test_m", "tearDownModule"]),
        ("qpy03_pure_camel.py::TestCls::test_m", "qpy03_pure_camel", ["setUpModule", "test_m", "tearDownModule"]),
        ("qpy03_mixed_camel.py", "qpy03_mixed_camel", ["setUpModule", "test_pt", "test_ut", "module_cleanup", "tearDownModule"]),
        ("qpy03_precedence.py", "qpy03_precedence", ["camel_setup", "test_pt", "test_ut", "camel_teardown"]),
        ("qpy03_precedence.py::UtCase", "qpy03_precedence", ["camel_setup", "test_ut", "camel_teardown"]),
        ("qpy03_precedence.py::UtCase::test_ut", "qpy03_precedence", ["camel_setup", "test_ut", "camel_teardown"]),
        ("qpy03_cross_1.py", "qpy03_cross_1", ["camel_setup", "test_pt", "test_ut", ("lower_teardown", "qpy03_cross_1")]),
        ("qpy03_cross_2.py", "qpy03_cross_2", [("lower_setup", "qpy03_cross_2"), "test_ut", "camel_teardown"]),
    ]:
        sys.modules.pop(mod_name, None)
        fn, inc = worker._build_target_callable(
            SimpleNamespace(target_kind="pytest", target=target),
            tmp_path,
        )
        res = RewindSession(
            run_dir=tmp_path / f"run_{mod_name}_{target.replace(':', '_').replace('.', '_')}",
            seed=1,
            include_paths=inc,
            project_root=tmp_path,
            track_target_reached=True,
            suppress_exceptions=False,
        ).run(fn)
        assert res.status == "pass", (target, res.failure)
        assert res.target_reached is True, target
        assert sys.modules[mod_name].LOG == expected, (target, sys.modules[mod_name].LOG)

    # Failing setUpModule keeps target_reached=False and skips tearDownModule.
    sys.modules.pop("qpy03_fail_camel_setup", None)
    fn_fail, inc_fail = worker._without_pytest("qpy03_fail_camel_setup.py", tmp_path)
    res_fail = RewindSession(
        run_dir=tmp_path / "run_fail_camel",
        seed=1,
        include_paths=inc_fail,
        project_root=tmp_path,
        track_target_reached=True,
        suppress_exceptions=True,
    ).run(fn_fail)
    assert res_fail.status == "fail"
    assert res_fail.target_reached is False
    assert sys.modules["qpy03_fail_camel_setup"].LOG == ["setup_boom"]

    # Invalid async setUpModule under _without_pytest is rejected as harness_error.
    sys.modules.pop("qpy03_async_camel_setup", None)
    fn_async, inc_async = worker._without_pytest("qpy03_async_camel_setup.py", tmp_path)
    res_async = RewindSession(
        run_dir=tmp_path / "run_async_camel",
        seed=1,
        include_paths=inc_async,
        project_root=tmp_path,
        track_target_reached=True,
        suppress_exceptions=True,
    ).run(fn_async)
    assert res_async.status == "harness_error", res_async
    assert res_async.failure is not None and res_async.failure.kind == "harness_error"
    assert res_async.target_reached is False
    assert sys.modules["qpy03_async_camel_setup"].LOG == []
