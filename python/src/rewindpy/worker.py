"""Worker entrypoint (`python -m rewindpy.worker`) invoked by rewindpy CLI."""

from __future__ import annotations

import ast
import collections
import contextlib
import contextvars
from dataclasses import replace
import functools
import importlib.util
import inspect
import json
import os
import runpy
import shlex
import sys
import traceback
import unittest
import unittest.case
import unittest.suite
import unittest.util
from pathlib import Path
from typing import Any, Callable, Iterable, Iterator

from . import _orig
from .patch import install_patches
from .protocol import (
    SUPPORTED_CLI_PROTOCOL_VERSION,
    FailureInfo,
    HarnessConfigError,
    WorkerConfig,
    WorkerResult,
    invalidate_probe_outcome,
    read_worker_config,
    write_worker_result,
)
from .runtime import (
    RewindSession,
    RewindUnsupportedPythonError,
    _UnconsumedTargetReturn,
    classify_unconsumed_target_return,
    ensure_supported_python,
    mark_active_target_not_reached,
    mark_active_target_reached,
)
from .scheduler import (
    ProcessWatchdog,
    resolve_parent_pid,
    resolve_wall_timeout_ms,
    set_active_process_watchdog,
    should_watch_stdin_eof,
)

try:
    from .scheduler import terminate_tracked_child_processes
except ImportError:
    def terminate_tracked_child_processes() -> int:
        return 0


def _invoke_lifecycle_hook_raw(container: Any, attr_name: str, test_obj: Any) -> Any:
    """Invoke a pytest-style setup/teardown hook with or without test_obj and return its raw result."""
    hook = getattr(container, attr_name, None)
    if not callable(hook):
        return None
    try:
        params = inspect.signature(hook).parameters.values()
        accepts_positional = any(
            p.kind
            in (
                inspect.Parameter.POSITIONAL_ONLY,
                inspect.Parameter.POSITIONAL_OR_KEYWORD,
                inspect.Parameter.VAR_POSITIONAL,
            )
            for p in params
        )
    except (TypeError, ValueError):
        accepts_positional = False
    return hook(test_obj) if accepts_positional else hook()


async def _await_value(awaitable: Any) -> Any:
    return await awaitable


def _drive_lifecycle_return_sync(ret: Any) -> None:
    """Drive coroutine/awaitable/generator/asyncgen returns from setup/teardown hooks synchronously."""
    import asyncio

    while ret is not None:
        if inspect.iscoroutine(ret):
            ret = asyncio.run(ret)
            continue
        if inspect.isawaitable(ret):
            ret = asyncio.run(_await_value(ret))
            continue
        if inspect.isgenerator(ret):
            gen = ret
            ret = None
            try:
                while True:
                    yielded = next(gen)
                    if (
                        inspect.isawaitable(yielded)
                        or inspect.isgenerator(yielded)
                        or inspect.isasyncgen(yielded)
                    ):
                        _drive_lifecycle_return_sync(yielded)
            except StopIteration as stop:
                ret = stop.value
            finally:
                try:
                    gen.close()
                except Exception:
                    pass
            continue
        if inspect.isasyncgen(ret):
            agen = ret
            ret = None

            async def _drain_agen() -> None:
                try:
                    async for item in agen:
                        if (
                            inspect.isawaitable(item)
                            or inspect.isgenerator(item)
                            or inspect.isasyncgen(item)
                        ):
                            await _drive_lifecycle_return_async(item)
                finally:
                    await agen.aclose()

            asyncio.run(_drain_agen())
            continue
        break


async def _drive_lifecycle_return_async(ret: Any) -> None:
    """Drive coroutine/awaitable/generator/asyncgen returns from setup/teardown hooks asynchronously."""
    while ret is not None:
        if inspect.isawaitable(ret):
            ret = await ret
            continue
        if inspect.isgenerator(ret):
            gen = ret
            ret = None
            try:
                while True:
                    yielded = next(gen)
                    if (
                        inspect.isawaitable(yielded)
                        or inspect.isgenerator(yielded)
                        or inspect.isasyncgen(yielded)
                    ):
                        await _drive_lifecycle_return_async(yielded)
            except StopIteration as stop:
                ret = stop.value
            finally:
                try:
                    gen.close()
                except Exception:
                    pass
            continue
        if inspect.isasyncgen(ret):
            agen = ret
            ret = None
            try:
                async for item in agen:
                    if (
                        inspect.isawaitable(item)
                        or inspect.isgenerator(item)
                        or inspect.isasyncgen(item)
                    ):
                        await _drive_lifecycle_return_async(item)
            finally:
                await agen.aclose()
            continue
        break


def _call_lifecycle_hook(inst: Any, attr_name: str, test_method: Any) -> None:
    """Invoke a pytest-style setup/teardown hook and drive any coroutine/generator return."""
    ret = _invoke_lifecycle_hook_raw(inst, attr_name, test_method)
    if ret is not None:
        _drive_lifecycle_return_sync(ret)


async def _call_lifecycle_hook_async(inst: Any, attr_name: str, test_method: Any) -> None:
    """Invoke a pytest-style setup/teardown hook inside an active event loop and await/drive returns."""
    ret = _invoke_lifecycle_hook_raw(inst, attr_name, test_method)
    if ret is not None:
        await _drive_lifecycle_return_async(ret)


def _resolve_importable_module_name(file_path: Path, project_root: Path | None = None) -> tuple[str, Path]:
    """Return ``(dotted_module_name, sys_path_dir)`` for ``file_path``."""
    resolved_path = file_path.resolve()
    parent = resolved_path.parent
    if not (parent / "__init__.py").is_file():
        return resolved_path.stem, parent

    resolved_root = project_root.resolve() if project_root is not None else None
    parts = [resolved_path.stem]
    curr = parent
    while (curr / "__init__.py").is_file():
        parts.append(curr.name)
        if curr.parent == curr:
            break
        if resolved_root is not None and curr == resolved_root:
            curr = curr.parent
            break
        curr = curr.parent
    return ".".join(reversed(parts)), curr


def _ensure_sys_path(path: Path) -> None:
    path_str = str(path)
    if path_str not in sys.path:
        sys.path.insert(0, path_str)


def _load_module_from_path(file_path: Path, project_root: Path | None = None) -> Any:
    """Load ``file_path`` under an importable module name so spawn workers can re-import it."""
    resolved_path = file_path.resolve()
    mod_name, sys_path_dir = _resolve_importable_module_name(resolved_path, project_root)

    existing = sys.modules.get(mod_name)
    if existing is not None:
        existing_file = getattr(existing, "__file__", None)
        if existing_file is not None and os.path.realpath(existing_file) == os.path.realpath(str(resolved_path)):
            if project_root is not None:
                _ensure_sys_path(project_root.resolve())
            _ensure_sys_path(sys_path_dir)
            return existing
        mod_name = f"_rewind_target_{resolved_path.stem}"
    else:
        if project_root is not None:
            _ensure_sys_path(project_root.resolve())
        _ensure_sys_path(sys_path_dir)

    spec = importlib.util.spec_from_file_location(mod_name, str(resolved_path))
    if spec is None or spec.loader is None:
        raise ImportError(f"Could not load module spec from {file_path}")
    module = importlib.util.module_from_spec(spec)
    had_prev = mod_name in sys.modules
    prev_mod = sys.modules.get(mod_name)
    sys.modules[mod_name] = module
    try:
        spec.loader.exec_module(module)
    except BaseException:
        if sys.modules.get(mod_name) is module:
            if had_prev:
                sys.modules[mod_name] = prev_mod
            else:
                sys.modules.pop(mod_name, None)
        raise
    return module


def _save_std_streams() -> tuple[Any, Any, dict[int, tuple[int, Any]]]:
    fds: dict[int, tuple[int, Any]] = {}
    for fd in (1, 2):
        try:
            fds[fd] = (os.dup(fd), _orig.orig_os_fstat(fd))
        except OSError:
            pass
    return sys.stdout, sys.stderr, fds


def _restore_std_streams(saved: tuple[Any, Any, dict[int, tuple[int, Any]]]) -> None:
    """Put the worker's real stdout/stderr (objects and fds 1/2) back if pytest capture leaked."""
    out, err, fds = saved
    if sys.stdout is not out:
        sys.stdout = out
    if sys.stderr is not err:
        sys.stderr = err
    for fd, (dup_fd, st) in fds.items():
        try:
            cur = _orig.orig_os_fstat(fd)
            if (cur.st_dev, cur.st_ino) != (st.st_dev, st.st_ino):
                os.dup2(dup_fd, fd)
        except OSError:
            pass
        finally:
            _orig.orig_os_close(dup_fd)


def _skip_reason(report: Any) -> str:
    longrepr = getattr(report, "longrepr", None)
    if isinstance(longrepr, tuple) and len(longrepr) == 3:
        return str(longrepr[2])
    return str(longrepr or "skipped").strip().splitlines()[-1] if longrepr else "skipped"


def _is_unsupported_coroutine_call_failure(
    *,
    pytest_mod: Any,
    item: Any = None,
    call: Any = None,
    report: Any = None,
) -> str | None:
    """Detect pytest 9's call-phase failure for async def tests lacking an async plugin."""
    excinfo = getattr(call, "excinfo", None) if call is not None else None
    msg_text = ""
    if excinfo is not None:
        msg_text = str(getattr(excinfo, "value", "") or "")
    if not msg_text and report is not None:
        msg_text = str(getattr(report, "longreprtext", "") or getattr(report, "longrepr", "") or "")
    if "async def functions are not natively supported" not in msg_text:
        return None

    fail_exc_cls = getattr(getattr(pytest_mod, "fail", None), "Exception", None)
    if excinfo is not None:
        exc_val = getattr(excinfo, "value", None)
        if fail_exc_cls is not None and not isinstance(exc_val, fail_exc_cls):
            return None
        from_pytest_runner = "suitable plugin for your async framework" in msg_text
        if not from_pytest_runner:
            tb = getattr(excinfo, "traceback", None)
            if tb:
                last_path = str(getattr(tb[-1], "path", "") or "").replace("\\", "/")
                if "/_pytest/" in last_path or last_path.startswith("_pytest/"):
                    from_pytest_runner = True
        if not from_pytest_runner and item is not None:
            obj = getattr(item, "obj", None) or getattr(item, "function", None)
            if obj is not None:
                try:
                    unwrapped = inspect.unwrap(obj)
                except Exception:
                    unwrapped = obj
                from_pytest_runner = inspect.iscoroutinefunction(unwrapped)
        if not from_pytest_runner:
            return None
    elif "suitable plugin for your async framework" not in msg_text:
        return None

    first_line = msg_text.strip().splitlines()[0] if msg_text.strip() else "async def functions are not natively supported"
    return first_line


_UNSUPPORTED_UNITTEST_PREFIX = "Synchronous unittest.TestCase method"
_UNSUPPORTED_ISOLATED_UNITTEST_PREFIX = "unittest.IsolatedAsyncioTestCase method"
_UNSUPPORTED_UNITTEST_LIFECYCLE_PREFIX = "Synchronous unittest lifecycle method"
_UNSUPPORTED_PYTEST_LIFECYCLE_PREFIX = "Synchronous pytest lifecycle hook"
_UNCONSUMED_PYTEST_RETURN_PREFIX = "Unconsumed pytest test return"
_MODULE_SETUP_HOOK_PRECEDENCE = ("setUpModule", "setup_module")
_MODULE_TEARDOWN_HOOK_PRECEDENCE = ("tearDownModule", "teardown_module")
_STDLIB_TESTCASE_CALL_SETUP = unittest.TestCase._callSetUp
_STDLIB_TESTCASE_CALL_METHOD = unittest.TestCase._callTestMethod
_STDLIB_TESTCASE_CALL_TEARDOWN = unittest.TestCase._callTearDown
_STDLIB_TESTCASE_CALL_CLEANUP = unittest.TestCase._callCleanup
_STDLIB_ISOLATED_CALL_SETUP = unittest.IsolatedAsyncioTestCase._callSetUp
_STDLIB_ISOLATED_CALL_METHOD = unittest.IsolatedAsyncioTestCase._callTestMethod
_STDLIB_ISOLATED_CALL_TEARDOWN = unittest.IsolatedAsyncioTestCase._callTearDown
_STDLIB_ISOLATED_CALL_CLEANUP = unittest.IsolatedAsyncioTestCase._callCleanup
_STDLIB_TESTSUITE_HANDLE_CLASS_SETUP = unittest.suite.TestSuite._handleClassSetUp
_STDLIB_TESTSUITE_TEARDOWN_PREVIOUS_CLASS = unittest.suite.TestSuite._tearDownPreviousClass
_STDLIB_TESTSUITE_HANDLE_MODULE_FIXTURE = unittest.suite.TestSuite._handleModuleFixture
_STDLIB_TESTSUITE_HANDLE_MODULE_TEARDOWN = unittest.suite.TestSuite._handleModuleTearDown
_STDLIB_TESTCASE_DO_CLASS_CLEANUPS = unittest.TestCase.__dict__.get("doClassCleanups")
_STDLIB_CASE_DO_MODULE_CLEANUPS = getattr(unittest.case, "doModuleCleanups", None)
_UNITTEST_GUARD_LOCK = _orig.orig_Lock()
_UNITTEST_GUARD_DEPTH = 0
_ORIG_TESTCASE_CALL_SETUP: Any = None
_ORIG_TESTCASE_CALL_METHOD: Any = None
_ORIG_TESTCASE_CALL_TEARDOWN: Any = None
_ORIG_TESTCASE_CALL_CLEANUP: Any = None
_ORIG_ISOLATED_CALL_SETUP: Any = None
_ORIG_ISOLATED_CALL_METHOD: Any = None
_ORIG_ISOLATED_CALL_TEARDOWN: Any = None
_ORIG_ISOLATED_CALL_CLEANUP: Any = None
_ORIG_TESTSUITE_HANDLE_CLASS_SETUP: Any = None
_ORIG_TESTSUITE_TEARDOWN_PREVIOUS_CLASS: Any = None
_ORIG_TESTSUITE_HANDLE_MODULE_FIXTURE: Any = None
_ORIG_TESTSUITE_HANDLE_MODULE_TEARDOWN: Any = None
_ORIG_TESTCASE_DO_CLASS_CLEANUPS: Any = None
_ORIG_CASE_DO_MODULE_CLEANUPS: Any = None
_ORIG_UNITTEST_DO_MODULE_CLEANUPS: Any = None
_UNITTEST_GUARD_SINK: contextvars.ContextVar[list[tuple[str, str]] | None] = (
    contextvars.ContextVar("_UNITTEST_GUARD_SINK", default=None)
)
_UNITTEST_HARNESS_SINK: contextvars.ContextVar[list[tuple[str, str]] | None] = (
    contextvars.ContextVar("_UNITTEST_HARNESS_SINK", default=None)
)
_UNITTEST_GUARD_TRACKER: contextvars.ContextVar[_UnittestExecutionTracker | None] = (
    contextvars.ContextVar("_UNITTEST_GUARD_TRACKER", default=None)
)
_SUPPRESSED_UNITTEST_MODULE_HOOKS: contextvars.ContextVar[frozenset[int]] = (
    contextvars.ContextVar("_SUPPRESSED_UNITTEST_MODULE_HOOKS", default=frozenset())
)


@contextlib.contextmanager
def _suppress_unittest_module_hooks(mod: Any) -> Iterator[None]:
    cur = _SUPPRESSED_UNITTEST_MODULE_HOOKS.get()
    token = _SUPPRESSED_UNITTEST_MODULE_HOOKS.set(cur | {id(mod)})
    try:
        yield
    finally:
        _SUPPRESSED_UNITTEST_MODULE_HOOKS.reset(token)


class _PytestHarnessFailureError(RuntimeError):
    """Harness failure surfaced to RewindScheduler as failure.kind == 'harness_error'."""

    _rewind_failure_kind = "harness_error"


class _PytestTargetNotFoundError(_PytestHarnessFailureError):
    """Raised when pytest exits with code 4 (target not found or usage/collection error)."""


class _UnconsumedPytestReturnError(_PytestHarnessFailureError):
    """Raised when a pytest test is a generator/asyncgen or returns an unconsumed value."""


class _UnsupportedLifecycleError(_PytestHarnessFailureError):
    """Raised when a synchronous unittest or pytest lifecycle hook is async/generator or returns unconsumed."""


class _UnsupportedUnittestLifecycleError(_UnsupportedLifecycleError):
    """Raised when a synchronous unittest lifecycle method is async/generator or returns unconsumed."""


class _UnsupportedPytestLifecycleError(_UnsupportedLifecycleError):
    """Raised when a synchronous pytest xUnit lifecycle hook is async/generator or returns unconsumed."""


class _UnsupportedUnittestMethodError(RuntimeError):
    """Raised when unittest._callTestMethod gets unsupported coroutine/generator/asyncgen/return."""


class _UnittestExecutionTracker:
    """Tracks per-TestCase phase transitions across setup, _callTestMethod, and tearDown/cleanups."""

    def __init__(self) -> None:
        self._phases: dict[int, str] = {}
        self._setup_ok: set[int] = set()
        self._entered: set[int] = set()
        self._marked_on_entry: set[int] = set()
        self._rejected_returns: set[int] = set()
        self._exc_phases: dict[int, tuple[str, BaseException]] = {}

    def reset_for_setup(self, test_self: Any) -> None:
        obj_id = id(test_self)
        self._phases[obj_id] = "setup"
        self._setup_ok.discard(obj_id)
        self._entered.discard(obj_id)
        self._marked_on_entry.discard(obj_id)
        self._rejected_returns.discard(obj_id)

    def mark_setup_finished(self, test_self: Any) -> None:
        self._setup_ok.add(id(test_self))

    def mark_entered_method(self, test_self: Any, *, marked_reached: bool = True) -> None:
        obj_id = id(test_self)
        self._phases[obj_id] = "body"
        self._entered.add(obj_id)
        if marked_reached:
            self._marked_on_entry.add(obj_id)

    def rollback_rejected_return(self, test_self: Any) -> None:
        obj_id = id(test_self)
        self._rejected_returns.add(obj_id)
        self._entered.discard(obj_id)
        self._marked_on_entry.discard(obj_id)

    def mark_teardown(self, test_self: Any) -> None:
        if self.has_body_executed(test_self):
            self._phases[id(test_self)] = "teardown"

    def record_exception_phase(self, exc: BaseException, phase: str) -> None:
        # Keep the innermost phase (e.g. body before outer teardown/cleanup wrappers unwind).
        self._exc_phases.setdefault(id(exc), (phase, exc))

    def did_mark_reached_on_entry(self, test_self: Any) -> bool:
        return id(test_self) in self._marked_on_entry

    def has_body_executed(self, test_self: Any) -> bool:
        obj_id = id(test_self)
        if obj_id in self._rejected_returns:
            return False
        if obj_id in self._entered:
            return True
        cls = type(test_self)
        call_method_fn = getattr(cls, "_callTestMethod", None)
        if (
            obj_id in self._setup_ok
            and call_method_fn is not None
            and call_method_fn is not _guarded_call_test_method
            and call_method_fn is not _guarded_isolated_call_test_method
        ):
            return True
        return False

    def phase_for(self, test_self: Any) -> str:
        return self._phases.get(id(test_self), "setup")

    def phase_of_exception(self, test_self: Any, exc: BaseException | None) -> str:
        if exc is not None:
            rec = self._exc_phases.get(id(exc))
            if rec is not None and rec[1] is exc:
                return rec[0]
        if not self.has_body_executed(test_self):
            return "setup"
        if self.phase_for(test_self) == "teardown":
            return "teardown"
        return "body"


def _unwrap_callable_target(fn: Any) -> Any:
    """Resolve bound methods and functools.partial without unwrapping synchronous @functools.wraps adapters."""
    target = getattr(fn, "__func__", fn)
    while isinstance(target, functools.partial):
        target = target.func
        target = getattr(target, "__func__", target)
    return target


def _is_unsupported_sync_unittest_callable(
    method: Any, *, allow_coroutine: bool = False
) -> str | None:
    target = _unwrap_callable_target(method)
    if (
        not inspect.isroutine(target)
        and not inspect.isfunction(target)
        and not inspect.ismethod(target)
        and not inspect.isclass(target)
        and callable(target)
    ):
        call_attr = getattr(type(target), "__call__", None)
        if call_attr is not None:
            target = _unwrap_callable_target(call_attr)
    if not allow_coroutine and inspect.iscoroutinefunction(target):
        return "coroutine function"
    if inspect.isasyncgenfunction(target):
        return "async generator function"
    if inspect.isgeneratorfunction(target):
        return "generator function"
    return None


def _is_unsupported_sync_unittest_return(val: Any) -> str | None:
    if inspect.iscoroutine(val):
        try:
            val.close()
        except Exception:
            pass
        return "coroutine"
    if inspect.isasyncgen(val):
        return "async_generator"
    if inspect.isgenerator(val):
        try:
            val.close()
        except Exception:
            pass
        return "generator"
    if inspect.isawaitable(val):
        return type(val).__name__
    return None


def _has_unsupported_unittest_msg(text: str) -> bool:
    return (
        _UNSUPPORTED_UNITTEST_PREFIX in text
        or _UNSUPPORTED_ISOLATED_UNITTEST_PREFIX in text
    )


def _has_unsupported_lifecycle_msg(text: str) -> bool:
    return (
        _UNSUPPORTED_UNITTEST_LIFECYCLE_PREFIX in text
        or _UNSUPPORTED_PYTEST_LIFECYCLE_PREFIX in text
    )


def _record_guarded_unittest_rejection(test_id: str, msg: str) -> None:
    sink = _UNITTEST_GUARD_SINK.get()
    if sink is not None:
        sink.append((test_id, msg))


def _record_guarded_unittest_harness(test_id: str, msg: str) -> None:
    sink = _UNITTEST_HARNESS_SINK.get()
    if sink is not None:
        sink.append((test_id, msg))


def _call_validated_sync_lifecycle(
    test_self: unittest.TestCase,
    fn: Any,
    invoke_fn: Callable[[], Any],
    *,
    phase: str,
    method_label: str,
    tracker: _UnittestExecutionTracker | None,
) -> Any:
    test_id = test_self.id() if hasattr(test_self, "id") else repr(test_self)
    callable_kind = _is_unsupported_sync_unittest_callable(fn)
    if callable_kind is not None:
        msg = (
            f"{_UNSUPPORTED_UNITTEST_LIFECYCLE_PREFIX} {test_id}.{method_label} is a "
            f"{callable_kind} and cannot be driven synchronously by unittest.TestCase"
        )
        err = _UnsupportedUnittestLifecycleError(msg)
        _record_guarded_unittest_harness(test_id, msg)
        if tracker is not None:
            tracker.record_exception_phase(err, phase)
        raise err
    try:
        res = invoke_fn()
    except BaseException as exc:
        if tracker is not None:
            tracker.record_exception_phase(exc, phase)
        raise
    ret_kind = _is_unsupported_sync_unittest_return(res)
    if ret_kind is not None:
        msg = (
            f"{_UNSUPPORTED_UNITTEST_LIFECYCLE_PREFIX} {test_id}.{method_label} returned an "
            f"unconsumed {ret_kind} that unittest.TestCase discards"
        )
        err = _UnsupportedUnittestLifecycleError(msg)
        _record_guarded_unittest_harness(test_id, msg)
        if tracker is not None:
            tracker.record_exception_phase(err, phase)
        raise err
    return res


def _call_validated_suite_lifecycle(
    owner_label: str,
    fn: Any,
    invoke_fn: Callable[[], Any],
    *,
    method_label: str,
    runner_label: str = "unittest",
    prefix: str = _UNSUPPORTED_UNITTEST_LIFECYCLE_PREFIX,
    exc_cls: type[_UnsupportedLifecycleError] = _UnsupportedUnittestLifecycleError,
) -> Any:
    callable_kind = _is_unsupported_sync_unittest_callable(fn)
    if callable_kind is not None:
        msg = (
            f"{prefix} {owner_label}.{method_label} is a "
            f"{callable_kind} and cannot be driven synchronously by {runner_label}"
        )
        err = exc_cls(msg)
        _record_guarded_unittest_harness(owner_label, msg)
        raise err
    res = invoke_fn()
    ret_kind = _is_unsupported_sync_unittest_return(res)
    if ret_kind is not None:
        msg = (
            f"{prefix} {owner_label}.{method_label} returned an "
            f"unconsumed {ret_kind} that {runner_label} discards"
        )
        err = exc_cls(msg)
        _record_guarded_unittest_harness(owner_label, msg)
        raise err
    return res


def _call_validated_xunit_hook(
    owner_label: str,
    fn: Any,
    invoke_fn: Callable[[], Any],
    *,
    method_label: str,
) -> Any:
    is_ut = method_label in ("setUpModule", "tearDownModule", "setUpClass", "tearDownClass")
    return _call_validated_suite_lifecycle(
        owner_label,
        fn,
        invoke_fn,
        method_label=method_label,
        runner_label="unittest" if is_ut else "pytest",
        prefix=(
            _UNSUPPORTED_UNITTEST_LIFECYCLE_PREFIX
            if is_ut
            else _UNSUPPORTED_PYTEST_LIFECYCLE_PREFIX
        ),
        exc_cls=(
            _UnsupportedUnittestLifecycleError if is_ut else _UnsupportedPytestLifecycleError
        ),
    )


def _call_xunit_hook_raw(hook: Any, arg: Any) -> Any:
    code = getattr(hook, "__code__", None)
    if code is not None:
        arg_count = code.co_argcount
        if inspect.ismethod(hook):
            arg_count -= 1
        return hook(arg) if arg_count else hook()
    try:
        params = inspect.signature(hook).parameters.values()
        accepts_pos = any(
            p.kind
            in (
                inspect.Parameter.POSITIONAL_ONLY,
                inspect.Parameter.POSITIONAL_OR_KEYWORD,
                inspect.Parameter.VAR_POSITIONAL,
            )
            for p in params
        )
    except (TypeError, ValueError):
        accepts_pos = False
    return hook(arg) if accepts_pos else hook()


def _wrap_xunit_lifecycle_fixture(
    setup_step: Callable[[Any], None] | None,
    teardown_step: Callable[[Any], None] | None,
    *,
    skip_if: Callable[[Any], bool] | None = None,
) -> Callable[[Any], Any]:
    def _guarded(request: Any) -> Any:
        if skip_if is not None and skip_if(request):
            yield
            return
        if setup_step is not None:
            setup_step(request)
        yield
        if teardown_step is not None:
            teardown_step(request)

    setattr(_guarded, "_rewind_guarded_suite_fixture", True)
    return _guarded


def _first_non_fixture_hook(
    obj: Any, names: tuple[str, ...], fixtures_mod: Any
) -> tuple[str | None, Any]:
    for name in names:
        meth = getattr(obj, name, None)
        if meth is not None and fixtures_mod.getfixturemarker(meth) is None:
            return name, meth
    return None, None


def _guarded_call_setup(test_self: unittest.TestCase) -> Any:
    tracker = _UNITTEST_GUARD_TRACKER.get()
    if tracker is not None:
        tracker.reset_for_setup(test_self)
    orig_fn = _ORIG_TESTCASE_CALL_SETUP
    if orig_fn is None or orig_fn is _STDLIB_TESTCASE_CALL_SETUP:
        setup_fn = getattr(test_self, "setUp", None)
        if setup_fn is not None:
            res = _call_validated_sync_lifecycle(
                test_self,
                setup_fn,
                setup_fn,
                phase="setup",
                method_label="setUp",
                tracker=tracker,
            )
        else:
            res = None
    else:
        try:
            res = orig_fn(test_self)
        except BaseException as exc:
            if tracker is not None:
                tracker.record_exception_phase(exc, "setup")
            raise
    if tracker is not None:
        tracker.mark_setup_finished(test_self)
    return res


def _guarded_isolated_call_setup(test_self: unittest.IsolatedAsyncioTestCase) -> Any:
    tracker = _UNITTEST_GUARD_TRACKER.get()
    if tracker is not None:
        tracker.reset_for_setup(test_self)
    orig_fn = _ORIG_ISOLATED_CALL_SETUP
    if orig_fn is None or orig_fn is _STDLIB_ISOLATED_CALL_SETUP:
        runner = getattr(test_self, "_asyncioRunner", None)
        if runner is not None:
            runner.get_loop()
        setup_fn = getattr(test_self, "setUp", None)
        ctx = getattr(test_self, "_asyncioTestContext", None)
        if setup_fn is not None:
            _call_validated_sync_lifecycle(
                test_self,
                setup_fn,
                (lambda: ctx.run(setup_fn)) if ctx is not None else setup_fn,
                phase="setup",
                method_label="setUp",
                tracker=tracker,
            )
        try:
            res = test_self._callAsync(test_self.asyncSetUp)
        except BaseException as exc:
            if tracker is not None:
                tracker.record_exception_phase(exc, "setup")
            raise
        ret_kind = _is_unsupported_sync_unittest_return(res)
        if ret_kind is not None:
            test_id = test_self.id() if hasattr(test_self, "id") else repr(test_self)
            msg = (
                f"{_UNSUPPORTED_UNITTEST_LIFECYCLE_PREFIX} {test_id}.asyncSetUp returned an "
                f"unconsumed {ret_kind} that unittest.IsolatedAsyncioTestCase discards"
            )
            err = _UnsupportedUnittestLifecycleError(msg)
            _record_guarded_unittest_harness(test_id, msg)
            if tracker is not None:
                tracker.record_exception_phase(err, "setup")
            raise err
    else:
        try:
            res = orig_fn(test_self)
        except BaseException as exc:
            if tracker is not None:
                tracker.record_exception_phase(exc, "setup")
            raise
    if tracker is not None:
        tracker.mark_setup_finished(test_self)
    return res


def _guarded_call_test_method(test_self: unittest.TestCase, method: Any) -> Any:
    test_id = test_self.id() if hasattr(test_self, "id") else repr(test_self)
    callable_kind = _is_unsupported_sync_unittest_callable(method)
    if callable_kind is not None:
        msg = (
            f"{_UNSUPPORTED_UNITTEST_PREFIX} {test_id} is a {callable_kind} and cannot be "
            f"driven by unittest.TestCase._callTestMethod; use unittest.IsolatedAsyncioTestCase "
            f"or a custom async TestCase runner"
        )
        _record_guarded_unittest_rejection(test_id, msg)
        raise _UnsupportedUnittestMethodError(msg)
    tracker = _UNITTEST_GUARD_TRACKER.get()
    if tracker is not None:
        tracker.mark_entered_method(test_self, marked_reached=True)
    mark_active_target_reached(test_id)
    orig_fn = _ORIG_TESTCASE_CALL_METHOD
    try:
        if orig_fn is None or orig_fn is _STDLIB_TESTCASE_CALL_METHOD:
            ret = method()
        else:
            ret = orig_fn(test_self, method)
    except BaseException as exc:
        if tracker is not None:
            tracker.record_exception_phase(exc, "body")
        raise
    ret_kind = _is_unsupported_sync_unittest_return(ret)
    if ret_kind is not None:
        if tracker is not None:
            tracker.rollback_rejected_return(test_self)
        msg = (
            f"{_UNSUPPORTED_UNITTEST_PREFIX} {test_id} returned an unconsumed {ret_kind} "
            f"that unittest.TestCase._callTestMethod discards; use "
            f"unittest.IsolatedAsyncioTestCase or drive it synchronously"
        )
        _record_guarded_unittest_rejection(test_id, msg)
        raise _UnsupportedUnittestMethodError(msg)
    return ret


def _guarded_isolated_call_test_method(
    test_self: unittest.IsolatedAsyncioTestCase, method: Any
) -> Any:
    test_id = test_self.id() if hasattr(test_self, "id") else repr(test_self)
    callable_kind = _is_unsupported_sync_unittest_callable(method, allow_coroutine=True)
    if callable_kind is not None:
        msg = (
            f"{_UNSUPPORTED_ISOLATED_UNITTEST_PREFIX} {test_id} is a {callable_kind} and "
            f"cannot be driven by unittest.IsolatedAsyncioTestCase._callTestMethod"
        )
        _record_guarded_unittest_rejection(test_id, msg)
        raise _UnsupportedUnittestMethodError(msg)
    tracker = _UNITTEST_GUARD_TRACKER.get()
    if tracker is not None:
        tracker.mark_entered_method(test_self, marked_reached=True)
    mark_active_target_reached(test_id)
    orig_fn = _ORIG_ISOLATED_CALL_METHOD
    try:
        if (orig_fn is None or orig_fn is _STDLIB_ISOLATED_CALL_METHOD) and hasattr(
            test_self, "_callMaybeAsync"
        ):
            ret = test_self._callMaybeAsync(method)
        elif orig_fn is None:
            ret = _STDLIB_ISOLATED_CALL_METHOD(test_self, method)
        else:
            ret = orig_fn(test_self, method)
    except BaseException as exc:
        if tracker is not None:
            tracker.record_exception_phase(exc, "body")
        raise
    ret_kind = _is_unsupported_sync_unittest_return(ret)
    if ret_kind is not None:
        if tracker is not None:
            tracker.rollback_rejected_return(test_self)
        msg = (
            f"{_UNSUPPORTED_ISOLATED_UNITTEST_PREFIX} {test_id} returned an unconsumed "
            f"{ret_kind} that unittest.IsolatedAsyncioTestCase._callTestMethod discards"
        )
        _record_guarded_unittest_rejection(test_id, msg)
        raise _UnsupportedUnittestMethodError(msg)
    return ret


def _guarded_call_teardown(test_self: unittest.TestCase) -> Any:
    tracker = _UNITTEST_GUARD_TRACKER.get()
    if tracker is not None:
        tracker.mark_teardown(test_self)
    orig_fn = _ORIG_TESTCASE_CALL_TEARDOWN
    if orig_fn is None or orig_fn is _STDLIB_TESTCASE_CALL_TEARDOWN:
        teardown_fn = getattr(test_self, "tearDown", None)
        if teardown_fn is not None:
            return _call_validated_sync_lifecycle(
                test_self,
                teardown_fn,
                teardown_fn,
                phase="teardown",
                method_label="tearDown",
                tracker=tracker,
            )
        return None
    try:
        return orig_fn(test_self)
    except BaseException as exc:
        if tracker is not None:
            tracker.record_exception_phase(exc, "teardown")
        raise


def _guarded_isolated_call_teardown(test_self: unittest.IsolatedAsyncioTestCase) -> Any:
    tracker = _UNITTEST_GUARD_TRACKER.get()
    if tracker is not None:
        tracker.mark_teardown(test_self)
    orig_fn = _ORIG_ISOLATED_CALL_TEARDOWN
    if orig_fn is None or orig_fn is _STDLIB_ISOLATED_CALL_TEARDOWN:
        try:
            async_res = test_self._callAsync(test_self.asyncTearDown)
        except BaseException as exc:
            if tracker is not None:
                tracker.record_exception_phase(exc, "teardown")
            raise
        ret_kind = _is_unsupported_sync_unittest_return(async_res)
        if ret_kind is not None:
            test_id = test_self.id() if hasattr(test_self, "id") else repr(test_self)
            msg = (
                f"{_UNSUPPORTED_UNITTEST_LIFECYCLE_PREFIX} {test_id}.asyncTearDown returned an "
                f"unconsumed {ret_kind} that unittest.IsolatedAsyncioTestCase discards"
            )
            err = _UnsupportedUnittestLifecycleError(msg)
            _record_guarded_unittest_harness(test_id, msg)
            if tracker is not None:
                tracker.record_exception_phase(err, "teardown")
            raise err
        teardown_fn = getattr(test_self, "tearDown", None)
        ctx = getattr(test_self, "_asyncioTestContext", None)
        if teardown_fn is not None:
            return _call_validated_sync_lifecycle(
                test_self,
                teardown_fn,
                (lambda: ctx.run(teardown_fn)) if ctx is not None else teardown_fn,
                phase="teardown",
                method_label="tearDown",
                tracker=tracker,
            )
        return None
    try:
        return orig_fn(test_self)
    except BaseException as exc:
        if tracker is not None:
            tracker.record_exception_phase(exc, "teardown")
        raise


def _guarded_call_cleanup(
    test_self: unittest.TestCase, function: Any, *args: Any, **kwargs: Any
) -> Any:
    tracker = _UNITTEST_GUARD_TRACKER.get()
    phase = "teardown"
    if tracker is not None:
        if tracker.has_body_executed(test_self):
            tracker.mark_teardown(test_self)
            phase = "teardown"
        else:
            phase = "setup"
    orig_fn = _ORIG_TESTCASE_CALL_CLEANUP
    if orig_fn is None or orig_fn is _STDLIB_TESTCASE_CALL_CLEANUP:
        fn_name = getattr(function, "__name__", None) or repr(function)
        return _call_validated_sync_lifecycle(
            test_self,
            function,
            lambda: function(*args, **kwargs),
            phase=phase,
            method_label=f"addCleanup({fn_name})",
            tracker=tracker,
        )
    try:
        return orig_fn(test_self, function, *args, **kwargs)
    except BaseException as exc:
        if tracker is not None:
            tracker.record_exception_phase(exc, phase)
        raise


def _guarded_isolated_call_cleanup(
    test_self: unittest.IsolatedAsyncioTestCase, function: Any, *args: Any, **kwargs: Any
) -> Any:
    tracker = _UNITTEST_GUARD_TRACKER.get()
    phase = "teardown"
    if tracker is not None:
        if tracker.has_body_executed(test_self):
            tracker.mark_teardown(test_self)
            phase = "teardown"
        else:
            phase = "setup"
    orig_fn = _ORIG_ISOLATED_CALL_CLEANUP
    if orig_fn is None or orig_fn is _STDLIB_ISOLATED_CALL_CLEANUP:
        test_id = test_self.id() if hasattr(test_self, "id") else repr(test_self)
        fn_name = getattr(function, "__name__", None) or repr(function)
        callable_kind = _is_unsupported_sync_unittest_callable(function, allow_coroutine=True)
        if callable_kind is not None:
            msg = (
                f"{_UNSUPPORTED_UNITTEST_LIFECYCLE_PREFIX} {test_id}.addCleanup({fn_name}) is a "
                f"{callable_kind} and cannot be driven by unittest.IsolatedAsyncioTestCase"
            )
            err = _UnsupportedUnittestLifecycleError(msg)
            _record_guarded_unittest_harness(test_id, msg)
            if tracker is not None:
                tracker.record_exception_phase(err, phase)
            raise err
        try:
            res = test_self._callMaybeAsync(function, *args, **kwargs)
        except BaseException as exc:
            if tracker is not None:
                tracker.record_exception_phase(exc, phase)
            raise
        ret_kind = _is_unsupported_sync_unittest_return(res)
        if ret_kind is not None:
            msg = (
                f"{_UNSUPPORTED_UNITTEST_LIFECYCLE_PREFIX} {test_id}.addCleanup({fn_name}) returned an "
                f"unconsumed {ret_kind} that unittest.IsolatedAsyncioTestCase discards"
            )
            err = _UnsupportedUnittestLifecycleError(msg)
            _record_guarded_unittest_harness(test_id, msg)
            if tracker is not None:
                tracker.record_exception_phase(err, phase)
            raise err
        return res
    try:
        return orig_fn(test_self, function, *args, **kwargs)
    except BaseException as exc:
        if tracker is not None:
            tracker.record_exception_phase(exc, phase)
        raise


def _guarded_handle_class_setup(
    suite_self: unittest.suite.TestSuite, test: Any, result: Any
) -> Any:
    orig_fn = _ORIG_TESTSUITE_HANDLE_CLASS_SETUP
    if orig_fn is not None and orig_fn is not _STDLIB_TESTSUITE_HANDLE_CLASS_SETUP:
        return orig_fn(suite_self, test, result)
    previous_class = getattr(result, "_previousTestClass", None)
    current_class = test.__class__
    if current_class == previous_class:
        return None
    if getattr(result, "_moduleSetUpFailed", False):
        return None
    if getattr(current_class, "__unittest_skip__", False):
        return None

    failed = False
    try:
        current_class._classSetupFailed = False
    except TypeError:
        pass

    set_up_class = getattr(current_class, "setUpClass", None)
    do_class_cleanups = getattr(current_class, "doClassCleanups", None)
    if set_up_class is not None:
        class_name = unittest.util.strclass(current_class)
        unittest.suite._call_if_exists(result, "_setupStdout")
        try:
            try:
                _call_validated_suite_lifecycle(
                    class_name,
                    set_up_class,
                    set_up_class,
                    method_label="setUpClass",
                )
            except Exception as e:
                if isinstance(result, unittest.suite._DebugResult):
                    raise
                failed = True
                try:
                    current_class._classSetupFailed = True
                except TypeError:
                    pass
                suite_self._createClassOrModuleLevelException(
                    result, e, "setUpClass", class_name
                )
            if failed and do_class_cleanups is not None:
                do_class_cleanups()
                for exc_info in getattr(current_class, "tearDown_exceptions", ()):
                    suite_self._createClassOrModuleLevelException(
                        result, exc_info[1], "setUpClass", class_name, info=exc_info
                    )
        finally:
            unittest.suite._call_if_exists(result, "_restoreStdout")
    return None


def _guarded_teardown_previous_class(
    suite_self: unittest.suite.TestSuite, test: Any, result: Any
) -> Any:
    orig_fn = _ORIG_TESTSUITE_TEARDOWN_PREVIOUS_CLASS
    if orig_fn is not None and orig_fn is not _STDLIB_TESTSUITE_TEARDOWN_PREVIOUS_CLASS:
        return orig_fn(suite_self, test, result)
    previous_class = getattr(result, "_previousTestClass", None)
    current_class = test.__class__
    if current_class == previous_class or previous_class is None:
        return None
    if getattr(previous_class, "_classSetupFailed", False):
        return None
    if getattr(result, "_moduleSetUpFailed", False):
        return None
    if getattr(previous_class, "__unittest_skip__", False):
        return None

    tear_down_class = getattr(previous_class, "tearDownClass", None)
    do_class_cleanups = getattr(previous_class, "doClassCleanups", None)
    if tear_down_class is None and do_class_cleanups is None:
        return None

    class_name = unittest.util.strclass(previous_class)
    unittest.suite._call_if_exists(result, "_setupStdout")
    try:
        if tear_down_class is not None:
            try:
                _call_validated_suite_lifecycle(
                    class_name,
                    tear_down_class,
                    tear_down_class,
                    method_label="tearDownClass",
                )
            except Exception as e:
                if isinstance(result, unittest.suite._DebugResult):
                    raise
                suite_self._createClassOrModuleLevelException(
                    result, e, "tearDownClass", class_name
                )
        if do_class_cleanups is not None:
            do_class_cleanups()
            for exc_info in getattr(previous_class, "tearDown_exceptions", ()):
                if isinstance(result, unittest.suite._DebugResult):
                    raise exc_info[1]
                suite_self._createClassOrModuleLevelException(
                    result, exc_info[1], "tearDownClass", class_name, info=exc_info
                )
    finally:
        unittest.suite._call_if_exists(result, "_restoreStdout")
    return None


def _guarded_handle_module_fixture(
    suite_self: unittest.suite.TestSuite, test: Any, result: Any
) -> Any:
    orig_fn = _ORIG_TESTSUITE_HANDLE_MODULE_FIXTURE
    if orig_fn is not None and orig_fn is not _STDLIB_TESTSUITE_HANDLE_MODULE_FIXTURE:
        return orig_fn(suite_self, test, result)
    previous_module = suite_self._get_previous_module(result)
    current_module = test.__class__.__module__
    if current_module == previous_module:
        return None

    suite_self._handleModuleTearDown(result)

    result._moduleSetUpFailed = False
    try:
        module = sys.modules[current_module]
    except KeyError:
        return None
    if id(module) in _SUPPRESSED_UNITTEST_MODULE_HOOKS.get():
        return None
    set_up_module = getattr(module, "setUpModule", None)
    if set_up_module is not None:
        unittest.suite._call_if_exists(result, "_setupStdout")
        try:
            try:
                _call_validated_suite_lifecycle(
                    current_module,
                    set_up_module,
                    set_up_module,
                    method_label="setUpModule",
                )
            except Exception as e:
                if isinstance(result, unittest.suite._DebugResult):
                    raise
                result._moduleSetUpFailed = True
                suite_self._createClassOrModuleLevelException(
                    result, e, "setUpModule", current_module
                )
            if result._moduleSetUpFailed:
                try:
                    unittest.case.doModuleCleanups()
                except Exception as e:
                    suite_self._createClassOrModuleLevelException(
                        result, e, "setUpModule", current_module
                    )
        finally:
            unittest.suite._call_if_exists(result, "_restoreStdout")
    return None


def _guarded_handle_module_teardown(
    suite_self: unittest.suite.TestSuite, result: Any
) -> Any:
    orig_fn = _ORIG_TESTSUITE_HANDLE_MODULE_TEARDOWN
    if orig_fn is not None and orig_fn is not _STDLIB_TESTSUITE_HANDLE_MODULE_TEARDOWN:
        return orig_fn(suite_self, result)
    previous_module = suite_self._get_previous_module(result)
    if previous_module is None:
        return None
    if getattr(result, "_moduleSetUpFailed", False):
        return None

    try:
        module = sys.modules[previous_module]
    except KeyError:
        return None

    if id(module) in _SUPPRESSED_UNITTEST_MODULE_HOOKS.get():
        return None
    unittest.suite._call_if_exists(result, "_setupStdout")
    try:
        tear_down_module = getattr(module, "tearDownModule", None)
        if tear_down_module is not None:
            try:
                _call_validated_suite_lifecycle(
                    previous_module,
                    tear_down_module,
                    tear_down_module,
                    method_label="tearDownModule",
                )
            except Exception as e:
                if isinstance(result, unittest.suite._DebugResult):
                    raise
                suite_self._createClassOrModuleLevelException(
                    result, e, "tearDownModule", previous_module
                )
        try:
            unittest.case.doModuleCleanups()
        except Exception as e:
            if isinstance(result, unittest.suite._DebugResult):
                raise
            suite_self._createClassOrModuleLevelException(
                result, e, "tearDownModule", previous_module
            )
    finally:
        unittest.suite._call_if_exists(result, "_restoreStdout")
    return None


def _guarded_do_class_cleanups(cls: type) -> Any:
    orig_fn = _ORIG_TESTCASE_DO_CLASS_CLEANUPS
    if orig_fn is not None and orig_fn is not _STDLIB_TESTCASE_DO_CLASS_CLEANUPS:
        bound = orig_fn.__get__(None, cls) if hasattr(orig_fn, "__get__") else orig_fn
        return bound()
    cls.tearDown_exceptions = []
    class_name = unittest.util.strclass(cls)
    cleanups = getattr(cls, "_class_cleanups", None)
    while cleanups:
        function, args, kwargs = cleanups.pop()
        fn_name = getattr(function, "__name__", None) or repr(function)
        try:
            _call_validated_suite_lifecycle(
                class_name,
                function,
                lambda f=function, a=args, kw=kwargs: f(*a, **kw),
                method_label=f"addClassCleanup({fn_name})",
            )
        except Exception:
            cls.tearDown_exceptions.append(sys.exc_info())
    return None


def _guarded_do_module_cleanups() -> Any:
    orig_fn = _ORIG_CASE_DO_MODULE_CLEANUPS
    if orig_fn is not None and orig_fn is not _STDLIB_CASE_DO_MODULE_CLEANUPS:
        return orig_fn()
    exceptions: list[Exception] = []
    cleanups = getattr(unittest.case, "_module_cleanups", None)
    while cleanups:
        function, args, kwargs = cleanups.pop()
        fn_name = getattr(function, "__name__", None) or repr(function)
        owner_label = getattr(function, "__module__", None) or "module"
        try:
            _call_validated_suite_lifecycle(
                owner_label,
                function,
                lambda f=function, a=args, kw=kwargs: f(*a, **kw),
                method_label=f"addModuleCleanup({fn_name})",
            )
        except Exception as exc:
            exceptions.append(exc)
    if exceptions:
        for exc in exceptions:
            if isinstance(exc, _UnsupportedUnittestLifecycleError):
                raise exc
        raise exceptions[0]
    return None


@contextlib.contextmanager
def _guard_sync_unittest_methods(
    sink: list[tuple[str, str]] | None = None,
    tracker: _UnittestExecutionTracker | None = None,
    harness_sink: list[tuple[str, str]] | None = None,
) -> Iterator[_UnittestExecutionTracker]:
    """Guard unittest setup/method/teardown phases and reject unawaited sync TestCase methods."""
    global _UNITTEST_GUARD_DEPTH
    global _ORIG_TESTCASE_CALL_SETUP, _ORIG_TESTCASE_CALL_METHOD
    global _ORIG_TESTCASE_CALL_TEARDOWN, _ORIG_TESTCASE_CALL_CLEANUP
    global _ORIG_ISOLATED_CALL_SETUP, _ORIG_ISOLATED_CALL_METHOD
    global _ORIG_ISOLATED_CALL_TEARDOWN, _ORIG_ISOLATED_CALL_CLEANUP
    global _ORIG_TESTSUITE_HANDLE_CLASS_SETUP, _ORIG_TESTSUITE_TEARDOWN_PREVIOUS_CLASS
    global _ORIG_TESTSUITE_HANDLE_MODULE_FIXTURE, _ORIG_TESTSUITE_HANDLE_MODULE_TEARDOWN
    global _ORIG_TESTCASE_DO_CLASS_CLEANUPS, _ORIG_CASE_DO_MODULE_CLEANUPS
    global _ORIG_UNITTEST_DO_MODULE_CLEANUPS
    eff_tracker = tracker if tracker is not None else _UnittestExecutionTracker()
    sink_token = _UNITTEST_GUARD_SINK.set(sink) if sink is not None else None
    harness_token = _UNITTEST_HARNESS_SINK.set(harness_sink) if harness_sink is not None else None
    tracker_token = _UNITTEST_GUARD_TRACKER.set(eff_tracker)
    with _UNITTEST_GUARD_LOCK:
        if _UNITTEST_GUARD_DEPTH == 0:
            _ORIG_TESTCASE_CALL_SETUP = unittest.TestCase._callSetUp
            _ORIG_TESTCASE_CALL_METHOD = unittest.TestCase._callTestMethod
            _ORIG_TESTCASE_CALL_TEARDOWN = unittest.TestCase._callTearDown
            _ORIG_TESTCASE_CALL_CLEANUP = unittest.TestCase._callCleanup
            _ORIG_ISOLATED_CALL_SETUP = unittest.IsolatedAsyncioTestCase._callSetUp
            _ORIG_ISOLATED_CALL_METHOD = unittest.IsolatedAsyncioTestCase._callTestMethod
            _ORIG_ISOLATED_CALL_TEARDOWN = unittest.IsolatedAsyncioTestCase._callTearDown
            _ORIG_ISOLATED_CALL_CLEANUP = unittest.IsolatedAsyncioTestCase._callCleanup
            _ORIG_TESTSUITE_HANDLE_CLASS_SETUP = unittest.suite.TestSuite._handleClassSetUp
            _ORIG_TESTSUITE_TEARDOWN_PREVIOUS_CLASS = (
                unittest.suite.TestSuite._tearDownPreviousClass
            )
            _ORIG_TESTSUITE_HANDLE_MODULE_FIXTURE = unittest.suite.TestSuite._handleModuleFixture
            _ORIG_TESTSUITE_HANDLE_MODULE_TEARDOWN = (
                unittest.suite.TestSuite._handleModuleTearDown
            )
            _ORIG_TESTCASE_DO_CLASS_CLEANUPS = unittest.TestCase.__dict__.get("doClassCleanups")
            _ORIG_CASE_DO_MODULE_CLEANUPS = getattr(unittest.case, "doModuleCleanups", None)
            _ORIG_UNITTEST_DO_MODULE_CLEANUPS = getattr(unittest, "doModuleCleanups", None)
            unittest.TestCase._callSetUp = _guarded_call_setup  # type: ignore[method-assign]
            unittest.TestCase._callTestMethod = _guarded_call_test_method  # type: ignore[method-assign]
            unittest.TestCase._callTearDown = _guarded_call_teardown  # type: ignore[method-assign]
            unittest.TestCase._callCleanup = _guarded_call_cleanup  # type: ignore[method-assign]
            unittest.IsolatedAsyncioTestCase._callSetUp = _guarded_isolated_call_setup  # type: ignore[method-assign]
            unittest.IsolatedAsyncioTestCase._callTestMethod = _guarded_isolated_call_test_method  # type: ignore[method-assign]
            unittest.IsolatedAsyncioTestCase._callTearDown = _guarded_isolated_call_teardown  # type: ignore[method-assign]
            unittest.IsolatedAsyncioTestCase._callCleanup = _guarded_isolated_call_cleanup  # type: ignore[method-assign]
            unittest.suite.TestSuite._handleClassSetUp = _guarded_handle_class_setup  # type: ignore[method-assign]
            unittest.suite.TestSuite._tearDownPreviousClass = _guarded_teardown_previous_class  # type: ignore[method-assign]
            unittest.suite.TestSuite._handleModuleFixture = _guarded_handle_module_fixture  # type: ignore[method-assign]
            unittest.suite.TestSuite._handleModuleTearDown = _guarded_handle_module_teardown  # type: ignore[method-assign]
            if _ORIG_TESTCASE_DO_CLASS_CLEANUPS is not None:
                unittest.TestCase.doClassCleanups = classmethod(_guarded_do_class_cleanups)  # type: ignore[method-assign, assignment]
            if _ORIG_CASE_DO_MODULE_CLEANUPS is not None:
                unittest.case.doModuleCleanups = _guarded_do_module_cleanups
                if _ORIG_UNITTEST_DO_MODULE_CLEANUPS is not None:
                    unittest.doModuleCleanups = _guarded_do_module_cleanups  # type: ignore[attr-defined]
        _UNITTEST_GUARD_DEPTH += 1
    try:
        yield eff_tracker
    finally:
        try:
            with _UNITTEST_GUARD_LOCK:
                _UNITTEST_GUARD_DEPTH -= 1
                if _UNITTEST_GUARD_DEPTH == 0:
                    unittest.TestCase._callSetUp = _ORIG_TESTCASE_CALL_SETUP  # type: ignore[method-assign]
                    unittest.TestCase._callTestMethod = _ORIG_TESTCASE_CALL_METHOD  # type: ignore[method-assign]
                    unittest.TestCase._callTearDown = _ORIG_TESTCASE_CALL_TEARDOWN  # type: ignore[method-assign]
                    unittest.TestCase._callCleanup = _ORIG_TESTCASE_CALL_CLEANUP  # type: ignore[method-assign]
                    unittest.IsolatedAsyncioTestCase._callSetUp = _ORIG_ISOLATED_CALL_SETUP  # type: ignore[method-assign]
                    unittest.IsolatedAsyncioTestCase._callTestMethod = _ORIG_ISOLATED_CALL_METHOD  # type: ignore[method-assign]
                    unittest.IsolatedAsyncioTestCase._callTearDown = _ORIG_ISOLATED_CALL_TEARDOWN  # type: ignore[method-assign]
                    unittest.IsolatedAsyncioTestCase._callCleanup = _ORIG_ISOLATED_CALL_CLEANUP  # type: ignore[method-assign]
                    unittest.suite.TestSuite._handleClassSetUp = _ORIG_TESTSUITE_HANDLE_CLASS_SETUP  # type: ignore[method-assign]
                    unittest.suite.TestSuite._tearDownPreviousClass = _ORIG_TESTSUITE_TEARDOWN_PREVIOUS_CLASS  # type: ignore[method-assign]
                    unittest.suite.TestSuite._handleModuleFixture = _ORIG_TESTSUITE_HANDLE_MODULE_FIXTURE  # type: ignore[method-assign]
                    unittest.suite.TestSuite._handleModuleTearDown = _ORIG_TESTSUITE_HANDLE_MODULE_TEARDOWN  # type: ignore[method-assign]
                    if _ORIG_TESTCASE_DO_CLASS_CLEANUPS is not None:
                        unittest.TestCase.doClassCleanups = _ORIG_TESTCASE_DO_CLASS_CLEANUPS  # type: ignore[method-assign]
                    if _ORIG_CASE_DO_MODULE_CLEANUPS is not None:
                        unittest.case.doModuleCleanups = _ORIG_CASE_DO_MODULE_CLEANUPS
                        if _ORIG_UNITTEST_DO_MODULE_CLEANUPS is not None:
                            unittest.doModuleCleanups = _ORIG_UNITTEST_DO_MODULE_CLEANUPS  # type: ignore[attr-defined]
                    _ORIG_TESTCASE_CALL_SETUP = None
                    _ORIG_TESTCASE_CALL_METHOD = None
                    _ORIG_TESTCASE_CALL_TEARDOWN = None
                    _ORIG_TESTCASE_CALL_CLEANUP = None
                    _ORIG_ISOLATED_CALL_SETUP = None
                    _ORIG_ISOLATED_CALL_METHOD = None
                    _ORIG_ISOLATED_CALL_TEARDOWN = None
                    _ORIG_ISOLATED_CALL_CLEANUP = None
                    _ORIG_TESTSUITE_HANDLE_CLASS_SETUP = None
                    _ORIG_TESTSUITE_TEARDOWN_PREVIOUS_CLASS = None
                    _ORIG_TESTSUITE_HANDLE_MODULE_FIXTURE = None
                    _ORIG_TESTSUITE_HANDLE_MODULE_TEARDOWN = None
                    _ORIG_TESTCASE_DO_CLASS_CLEANUPS = None
                    _ORIG_CASE_DO_MODULE_CLEANUPS = None
                    _ORIG_UNITTEST_DO_MODULE_CLEANUPS = None
        finally:
            try:
                _UNITTEST_GUARD_TRACKER.reset(tracker_token)
            finally:
                try:
                    if harness_token is not None:
                        _UNITTEST_HARNESS_SINK.reset(harness_token)
                finally:
                    if sink_token is not None:
                        _UNITTEST_GUARD_SINK.reset(sink_token)


def _extract_collection_error_detail(longrepr_msg: str) -> str:
    lines = [ln.strip() for ln in longrepr_msg.strip().splitlines() if ln.strip()]
    if not lines:
        return "collection error"
    e_lines: list[str] = []
    for ln in lines:
        if ln.startswith(("E ", "E\t")):
            stripped = ln[1:].strip()
            if stripped:
                e_lines.append(stripped)
    for cand in reversed(e_lines):
        if any(
            tok in cand
            for tok in (
                "ModuleNotFoundError",
                "ImportError",
                "SyntaxError",
                "Error:",
                "Exception:",
                "ERROR",
            )
        ):
            return cand
    if e_lines:
        return e_lines[-1]
    for ln in lines:
        if any(tok in ln for tok in ("ModuleNotFoundError", "ImportError", "SyntaxError", "ERROR")):
            return ln
    return lines[-1]


def _extract_stream_error_detail(stream_lines: Iterable[str]) -> str | None:
    best_err: str | None = None
    best_generic: str | None = None
    for raw in stream_lines:
        ln = raw.strip()
        if not ln:
            continue
        cand = ln[1:].strip() if ln.startswith(("E ", "E\t")) else ln
        if any(
            tok in cand
            for tok in ("ModuleNotFoundError:", "ImportError:", "SyntaxError:")
        ):
            best_err = cand
        elif (
            cand.startswith(("ImportError while", "ERROR:", "ERROR "))
            or "ERROR:" in cand
            or "caught unexpected SystemExit" in cand
        ):
            if best_generic is None:
                best_generic = cand
    return best_err or best_generic


class _TeeTextStream:
    """Lightweight stdout/stderr tee that captures lines without breaking fd/stream identity."""

    def __init__(self, wrapped: Any, sink: collections.deque[str]) -> None:
        self._wrapped = wrapped
        self._sink = sink
        self._buf = ""

    def write(self, s: Any) -> int:
        text = s if isinstance(s, str) else str(s)
        if text:
            self._buf += text
            while "\n" in self._buf:
                line, self._buf = self._buf.split("\n", 1)
                stripped = line.strip()
                if stripped:
                    self._sink.append(stripped)
        return self._wrapped.write(s)

    def flush(self) -> None:
        if self._buf.strip():
            self._sink.append(self._buf.strip())
            self._buf = ""
        self._wrapped.flush()

    def __getattr__(self, name: str) -> Any:
        return getattr(self._wrapped, name)


def _run_pytest_with_target_plugin(pytest_args: list[str], fallback_name: str) -> None:
    """Invoke pytest.main; the target counts as reached only when a test body ran to an outcome.

    Each item gets its own step/virtual-time budget (scheduler budget scope). After a scheduler
    abort no further item starts and the rest of pytest runs in cleanup-only mode; the abort
    stays the run's single result.
    """
    import pytest

    from .scheduler import get_active_scheduler

    class _TargetReachedPlugin:
        def __init__(self, fallback: str, tracker: _UnittestExecutionTracker) -> None:
            self.fallback_name = fallback
            self._tracker = tracker
            self.first_failure: str | None = None
            self.has_assertion_failure: bool = False
            self.executed = 0
            self._executed_nodeids: list[str] = []
            self.skipped = 0
            self.first_skip: str | None = None
            self.unsupported_coro = 0
            self.first_unsupported_coro: str | None = None
            self._unsupported_coro_reports: set[int] = set()
            self.unsupported_unittest_errors: list[str] = []
            self._unsupported_unittest_reports: set[int] = set()
            self.harness_unittest_errors: list[str] = []
            self._harness_unittest_reports: set[int] = set()
            self._harness_unittest_nodeids: set[str] = set()
            self.unconsumed_return_errors: list[str] = []
            self._unconsumed_return_reports: set[int] = set()
            self._unconsumed_return_nodeids: set[str] = set()
            self.collect_errors: list[str] = []
            self._collect_error_reports: set[int] = set()
            self._setup_error_reports: set[int] = set()
            self._setup_error_nodeids: set[str] = set()
            self._guard_rejected: list[tuple[str, str]] = []
            self._seen_guard_rejected: int = 0
            self._harness_rejected: list[tuple[str, str]] = []
            self._seen_harness_rejected: int = 0
            self.selected: int | None = None
            self.deselected = 0
            self.not_found: str | None = None
            self.usage_error: str | None = None
            self.aborted = False

        def _stop_after_abort(self, session: Any) -> None:
            sched = get_active_scheduler()
            if sched is None or not getattr(sched, "_abort_requested", False):
                return
            self.aborted = True
            if session is not None and not getattr(session, "shouldstop", False):
                session.shouldstop = "rewind: scheduler aborted the run; no further test items"
            enter = getattr(sched, "enter_cleanup_only", None)
            if enter is not None:
                enter()

        @pytest.hookimpl(hookwrapper=True)
        def pytest_collection(self, session: Any) -> Any:
            outcome = yield
            excinfo = getattr(outcome, "excinfo", None)
            exc = excinfo[1] if excinfo else None
            if isinstance(exc, pytest.UsageError):
                text = str(exc).strip()
                first_line = text.splitlines()[0] if text else "pytest usage error"
                self.usage_error = first_line
                if "not found" in text:
                    self.not_found = first_line

        def pytest_deselected(self, items: Any) -> None:
            self.deselected += len(items)

        def pytest_collection_finish(self, session: Any) -> None:
            self.selected = len(session.items)
            self._guard_package_setup_hooks(session)

        def _guard_package_setup_hooks(self, session: Any) -> None:
            from _pytest import fixtures as _pytest_fixtures
            from _pytest import python as _pytest_python

            package_cls = getattr(_pytest_python, "Package", None)
            importtestmodule = getattr(_pytest_python, "importtestmodule", None)
            if package_cls is None or importtestmodule is None:
                return
            seen: set[int] = set()
            for item in getattr(session, "items", ()):
                listchain = getattr(item, "listchain", None)
                if listchain is None:
                    continue
                for col in listchain():
                    if (
                        isinstance(col, package_cls)
                        and id(col) not in seen
                        and type(col).setup is package_cls.setup
                    ):
                        seen.add(id(col))
                        orig_setup = getattr(col, "setup", None)
                        if orig_setup is None or getattr(
                            orig_setup, "_rewind_guarded_package_setup", False
                        ):
                            continue

                        def _guarded_package_setup(pkg: Any = col) -> None:
                            init_mod = importtestmodule(pkg.path / "__init__.py", pkg.config)
                            mod_label = getattr(init_mod, "__name__", None) or str(init_mod)
                            setup_name, setup_hook = _first_non_fixture_hook(
                                init_mod, _MODULE_SETUP_HOOK_PRECEDENCE, _pytest_fixtures
                            )
                            if setup_hook is not None and setup_name is not None:
                                _call_validated_xunit_hook(
                                    mod_label,
                                    setup_hook,
                                    lambda: _call_xunit_hook_raw(setup_hook, init_mod),
                                    method_label=setup_name,
                                )
                            td_name, td_hook = _first_non_fixture_hook(
                                init_mod, _MODULE_TEARDOWN_HOOK_PRECEDENCE, _pytest_fixtures
                            )
                            if td_hook is not None and td_name is not None:
                                pkg.addfinalizer(
                                    lambda m=init_mod, h=td_hook, n=td_name, lbl=mod_label: _call_validated_xunit_hook(
                                        lbl,
                                        h,
                                        lambda: _call_xunit_hook_raw(h, m),
                                        method_label=n,
                                    )
                                )

                        setattr(_guarded_package_setup, "_rewind_guarded_package_setup", True)
                        col.setup = _guarded_package_setup

        def pytest_collectreport(self, report: Any) -> None:
            if not getattr(report, "failed", False):
                return
            if id(report) in self._unconsumed_return_reports:
                return
            longrepr_msg = str(
                getattr(report, "longreprtext", "") or getattr(report, "longrepr", "") or ""
            )
            nodeid = getattr(report, "nodeid", None) or self.fallback_name
            if (
                "'yield' keyword is allowed in fixtures, but not in tests" in longrepr_msg
                or "yield tests were removed" in longrepr_msg
            ):
                self._unconsumed_return_reports.add(id(report))
                self._unconsumed_return_nodeids.add(nodeid)
                lines = [ln.strip() for ln in longrepr_msg.strip().splitlines() if ln.strip()]
                detail = next(
                    (
                        ln
                        for ln in lines
                        if "'yield' keyword is allowed in fixtures, but not in tests" in ln
                        or "yield tests were removed" in ln
                    ),
                    lines[-1]
                    if lines
                    else "'yield' keyword is allowed in fixtures, but not in tests",
                )
                self.unconsumed_return_errors.append(f"{nodeid}: {detail}")
                return
            if id(report) not in self._collect_error_reports:
                self._collect_error_reports.add(id(report))
                detail = _extract_collection_error_detail(longrepr_msg)
                entry = detail if (not nodeid or nodeid in detail) else f"{nodeid}: {detail}"
                self.collect_errors.append(entry)

        def pytest_internalerror(self, excrepr: Any, excinfo: Any = None) -> None:
            detail = _extract_collection_error_detail(str(excrepr or ""))
            if detail:
                self.collect_errors.append(detail)

        @pytest.hookimpl(tryfirst=True)
        def pytest_runtest_protocol(self, item: Any, nextitem: Any) -> None:
            sched = get_active_scheduler()
            begin = getattr(sched, "begin_budget_scope", None)
            if begin is not None:
                begin(getattr(item, "nodeid", None) or self.fallback_name)

        @pytest.hookimpl(hookwrapper=True)
        def pytest_pyfunc_call(self, pyfuncitem: Any) -> Any:
            orig_obj = getattr(pyfuncitem, "obj", None)
            if orig_obj is None:
                yield
                return
            nodeid = getattr(pyfuncitem, "nodeid", None) or self.fallback_name
            target = _unwrap_callable_target(orig_obj)
            if inspect.isasyncgenfunction(target) or inspect.isgeneratorfunction(target):
                kind = "async_generator" if inspect.isasyncgenfunction(target) else "generator"

                def _reject_gen(*_args: Any, **_kwargs: Any) -> Any:
                    raise _UnconsumedPytestReturnError(
                        f"{_UNCONSUMED_PYTEST_RETURN_PREFIX} {nodeid} is an unconsumed {kind} function"
                    )

                pyfuncitem.obj = _reject_gen
                try:
                    yield
                finally:
                    pyfuncitem.obj = orig_obj
                return

            if inspect.iscoroutinefunction(target) or getattr(target, "_is_coroutine", False):
                yield
                return

            def _checked_sync_call(*args: Any, **kwargs: Any) -> Any:
                ret = orig_obj(*args, **kwargs)
                if ret is not None:
                    unconsumed = classify_unconsumed_target_return(ret, allow_coroutine=False)
                    if inspect.iscoroutine(ret) or inspect.isgenerator(ret):
                        try:
                            ret.close()
                        except Exception:
                            pass
                    kind_desc = (
                        f"an unconsumed {unconsumed}"
                        if unconsumed is not None
                        else f"non-None value ({type(ret).__name__})"
                    )
                    raise _UnconsumedPytestReturnError(
                        f"{_UNCONSUMED_PYTEST_RETURN_PREFIX} {nodeid} returned {kind_desc}; "
                        "expected None"
                    )
                return None

            try:
                functools.update_wrapper(_checked_sync_call, orig_obj)
            except Exception:
                pass
            pyfuncitem.obj = _checked_sync_call
            try:
                yield
            finally:
                pyfuncitem.obj = orig_obj

        def pytest_warning_recorded(
            self,
            warning_message: Any,
            when: str,
            nodeid: str,
            location: Any,
        ) -> None:
            cat = getattr(warning_message, "category", None)
            msg_obj = getattr(warning_message, "message", None)
            warn_cls = getattr(pytest, "PytestReturnNotNoneWarning", None)
            coro_warn_cls = getattr(pytest, "PytestUnhandledCoroutineWarning", None)
            if coro_warn_cls is not None and (
                isinstance(msg_obj, coro_warn_cls)
                or (isinstance(cat, type) and issubclass(cat, coro_warn_cls))
            ):
                return
            if warn_cls is not None and (
                isinstance(msg_obj, warn_cls)
                or (isinstance(cat, type) and issubclass(cat, warn_cls))
            ):
                eff_nodeid = nodeid or self.fallback_name
                if eff_nodeid not in self._unconsumed_return_nodeids:
                    self._unconsumed_return_nodeids.add(eff_nodeid)
                    self.unconsumed_return_errors.append(f"{eff_nodeid}: {msg_obj}")

        def pytest_runtest_logreport(self, report: Any) -> None:
            if (
                id(report) in self._unsupported_unittest_reports
                or id(report) in self._harness_unittest_reports
                or id(report) in self._unconsumed_return_reports
                or id(report) in self._setup_error_reports
            ):
                return
            nodeid = getattr(report, "nodeid", None) or self.fallback_name
            wasxfail_msg = str(getattr(report, "wasxfail", "") or "")
            longrepr_msg = str(
                getattr(report, "longreprtext", "") or getattr(report, "longrepr", "") or ""
            )
            if report.when in ("setup", "call", "teardown") and (
                _has_unsupported_lifecycle_msg(wasxfail_msg)
                or _has_unsupported_lifecycle_msg(longrepr_msg)
            ):
                self._harness_unittest_reports.add(id(report))
                detail = wasxfail_msg or longrepr_msg.strip().splitlines()[-1]
                self.harness_unittest_errors.append(f"{nodeid}: {detail}")
                return
            if report.when == "call" and (
                _has_unsupported_unittest_msg(wasxfail_msg)
                or _has_unsupported_unittest_msg(longrepr_msg)
            ):
                self._unsupported_unittest_reports.add(id(report))
                detail = wasxfail_msg or longrepr_msg.strip().splitlines()[-1]
                self.unsupported_unittest_errors.append(f"{nodeid}: {detail}")
                return
            if report.when in ("setup", "call") and (
                nodeid in self._unconsumed_return_nodeids
                or "yield tests were removed" in wasxfail_msg
                or "yield tests were removed" in longrepr_msg
                or (
                    report.when == "call"
                    and (
                        _UNCONSUMED_PYTEST_RETURN_PREFIX in wasxfail_msg
                        or _UNCONSUMED_PYTEST_RETURN_PREFIX in longrepr_msg
                        or "PytestReturnNotNoneWarning" in wasxfail_msg
                        or "PytestReturnNotNoneWarning" in longrepr_msg
                    )
                )
            ):
                self._unconsumed_return_reports.add(id(report))
                if nodeid not in self._unconsumed_return_nodeids:
                    self._unconsumed_return_nodeids.add(nodeid)
                    detail = wasxfail_msg or longrepr_msg.strip().splitlines()[-1]
                    self.unconsumed_return_errors.append(f"{nodeid}: {detail}")
                return
            if report.when == "call" and nodeid in self._setup_error_nodeids:
                return
            if report.when == "call" and getattr(report, "failed", False):
                if id(report) in self._unsupported_coro_reports:
                    return
                direct_msg = _is_unsupported_coroutine_call_failure(pytest_mod=pytest, report=report)
                if direct_msg is not None:
                    self.unsupported_coro += 1
                    if self.first_unsupported_coro is None:
                        self.first_unsupported_coro = f"{nodeid}: {direct_msg}"
                    return
            if report.when == "call" and (report.passed or report.failed or hasattr(report, "wasxfail")):
                # The call phase ran the body to an outcome (xfail/xpass also executed it).
                self.executed += 1
                self._executed_nodeids.append(nodeid)
                mark_active_target_reached(nodeid)
            elif report.skipped and report.when in ("setup", "call"):
                self.skipped += 1
                if self.first_skip is None:
                    self.first_skip = _skip_reason(report)

        @pytest.hookimpl(tryfirst=True)
        def pytest_sessionfinish(self, session: Any) -> None:
            self._stop_after_abort(session)

        @pytest.hookimpl(tryfirst=True)
        def pytest_fixture_setup(self, fixturedef: Any, request: Any) -> None:
            argname = getattr(fixturedef, "argname", "")
            orig_func = getattr(fixturedef, "func", None)
            if orig_func is None or getattr(orig_func, "_rewind_guarded_suite_fixture", False):
                return
            if argname.startswith("_unittest_setUpClass_fixture_"):
                cls = getattr(request, "cls", None)
                if cls is not None and isinstance(cls, type) and issubclass(cls, unittest.TestCase):
                    def _guarded_class_fixture(request: Any) -> Any:
                        eff_cls = request.cls
                        if getattr(eff_cls, "__unittest_skip__", False):
                            reason = getattr(eff_cls, "__unittest_skip_why__", "")
                            raise pytest.skip.Exception(reason, _use_item_location=True)
                        setup = getattr(eff_cls, "setUpClass", None)
                        teardown = getattr(eff_cls, "tearDownClass", None)
                        cleanup = getattr(eff_cls, "doClassCleanups", lambda: None)
                        owner_label = unittest.util.strclass(eff_cls)

                        def _process_td_excs() -> None:
                            exc_infos = getattr(eff_cls, "tearDown_exceptions", None)
                            if not exc_infos:
                                return
                            exceptions = [exc for (_, exc, _) in exc_infos]
                            if len(exceptions) == 1:
                                raise exceptions[0]
                            exc_group_cls = getattr(__builtins__, "ExceptionGroup", None) if isinstance(__builtins__, dict) else getattr(__builtins__, "ExceptionGroup", None)
                            if exc_group_cls is None:
                                try:
                                    from exceptiongroup import ExceptionGroup as exc_group_cls  # type: ignore[no-redef]
                                except ImportError:
                                    raise exceptions[0]
                            raise exc_group_cls("Unittest class cleanup errors", exceptions)

                        if setup is not None:
                            try:
                                _call_validated_suite_lifecycle(
                                    owner_label,
                                    setup,
                                    setup,
                                    method_label="setUpClass",
                                )
                            except Exception:
                                cleanup()
                                _process_td_excs()
                                raise
                        yield
                        try:
                            if teardown is not None:
                                _call_validated_suite_lifecycle(
                                    owner_label,
                                    teardown,
                                    teardown,
                                    method_label="tearDownClass",
                                )
                        finally:
                            cleanup()
                            _process_td_excs()

                    setattr(_guarded_class_fixture, "_rewind_guarded_suite_fixture", True)
                    fixturedef.func = _guarded_class_fixture
            elif argname.startswith("_unittest_setup_method_fixture_"):
                cls = getattr(request, "cls", None)
                if cls is not None and isinstance(cls, type) and issubclass(cls, unittest.TestCase):
                    setup_fn = getattr(cls, "setup_method", None)
                    teardown_fn = getattr(cls, "teardown_method", None)
                    if setup_fn is None and teardown_fn is None:
                        return

                    def _guarded_unittest_method_fixture(request: Any) -> Any:
                        inst = request.instance
                        if getattr(inst, "__unittest_skip__", False):
                            reason = getattr(inst, "__unittest_skip_why__", "")
                            raise pytest.skip.Exception(reason, _use_item_location=True)
                        owner_label = unittest.util.strclass(type(inst))
                        if setup_fn is not None:
                            _call_validated_xunit_hook(
                                owner_label,
                                setup_fn,
                                lambda: setup_fn(inst, request.function),
                                method_label="setup_method",
                            )
                        yield
                        if teardown_fn is not None:
                            _call_validated_xunit_hook(
                                owner_label,
                                teardown_fn,
                                lambda: teardown_fn(inst, request.function),
                                method_label="teardown_method",
                            )

                    setattr(_guarded_unittest_method_fixture, "_rewind_guarded_suite_fixture", True)
                    fixturedef.func = _guarded_unittest_method_fixture
            elif argname.startswith("_xunit_setup_module_fixture_"):
                mod = getattr(request, "module", None)
                if mod is None:
                    return
                from _pytest import fixtures as _pytest_fixtures

                setup_name, setup_hook = _first_non_fixture_hook(
                    mod, _MODULE_SETUP_HOOK_PRECEDENCE, _pytest_fixtures
                )
                teardown_name, teardown_hook = _first_non_fixture_hook(
                    mod, _MODULE_TEARDOWN_HOOK_PRECEDENCE, _pytest_fixtures
                )
                if setup_hook is None and teardown_hook is None:
                    return

                def _invoke_mod_hook(
                    req: Any, hook_name: str, hook_fn: Any
                ) -> None:
                    module_obj = req.module
                    mod_label = getattr(module_obj, "__name__", None) or str(module_obj)
                    _call_validated_xunit_hook(
                        mod_label,
                        hook_fn,
                        lambda: _call_xunit_hook_raw(hook_fn, module_obj),
                        method_label=hook_name,
                    )

                fixturedef.func = _wrap_xunit_lifecycle_fixture(
                    (
                        lambda req, n=setup_name, h=setup_hook: _invoke_mod_hook(req, n, h)
                    )
                    if setup_hook is not None and setup_name is not None
                    else None,
                    (
                        lambda req, n=teardown_name, h=teardown_hook: _invoke_mod_hook(req, n, h)
                    )
                    if teardown_hook is not None and teardown_name is not None
                    else None,
                )
            elif argname.startswith("_xunit_setup_function_fixture_"):
                mod = getattr(request, "module", None)
                if mod is None:
                    return
                from _pytest import fixtures as _pytest_fixtures

                _, setup_fn = _first_non_fixture_hook(
                    mod, ("setup_function",), _pytest_fixtures
                )
                _, teardown_fn = _first_non_fixture_hook(
                    mod, ("teardown_function",), _pytest_fixtures
                )
                if setup_fn is None and teardown_fn is None:
                    return

                def _invoke_fn_hook(
                    req: Any, hook_name: str, hook_fn: Any
                ) -> None:
                    module_obj = req.module
                    mod_label = getattr(module_obj, "__name__", None) or str(module_obj)
                    function_obj = req.function
                    _call_validated_xunit_hook(
                        mod_label,
                        hook_fn,
                        lambda: _call_xunit_hook_raw(hook_fn, function_obj),
                        method_label=hook_name,
                    )

                fixturedef.func = _wrap_xunit_lifecycle_fixture(
                    (lambda req, h=setup_fn: _invoke_fn_hook(req, "setup_function", h))
                    if setup_fn is not None
                    else None,
                    (lambda req, h=teardown_fn: _invoke_fn_hook(req, "teardown_function", h))
                    if teardown_fn is not None
                    else None,
                    skip_if=lambda req: req.instance is not None,
                )
            elif argname.startswith("_xunit_setup_class_fixture_"):
                cls = getattr(request, "cls", None)
                if cls is None:
                    return
                from _pytest import fixtures as _pytest_fixtures
                from _pytest import python as _pytest_python

                _, setup_attr = _first_non_fixture_hook(
                    cls, ("setup_class",), _pytest_fixtures
                )
                _, teardown_attr = _first_non_fixture_hook(
                    cls, ("teardown_class",), _pytest_fixtures
                )
                if setup_attr is None and teardown_attr is None:
                    return

                def _invoke_cls_hook(
                    req: Any, hook_name: str, attr_val: Any
                ) -> None:
                    eff_cls = req.cls
                    cls_label = getattr(eff_cls, "__qualname__", None) or str(eff_cls)
                    hook_func = _pytest_python.getimfunc(attr_val)
                    _call_validated_xunit_hook(
                        cls_label,
                        hook_func,
                        lambda: _call_xunit_hook_raw(hook_func, eff_cls),
                        method_label=hook_name,
                    )

                fixturedef.func = _wrap_xunit_lifecycle_fixture(
                    (lambda req, a=setup_attr: _invoke_cls_hook(req, "setup_class", a))
                    if setup_attr is not None
                    else None,
                    (lambda req, a=teardown_attr: _invoke_cls_hook(req, "teardown_class", a))
                    if teardown_attr is not None
                    else None,
                )
            elif argname.startswith("_xunit_setup_method_fixture_"):
                cls = getattr(request, "cls", None)
                if cls is None:
                    inst = getattr(request, "instance", None)
                    cls = type(inst) if inst is not None else None
                if cls is None:
                    return
                from _pytest import fixtures as _pytest_fixtures

                _, setup_attr = _first_non_fixture_hook(
                    cls, ("setup_method",), _pytest_fixtures
                )
                _, teardown_attr = _first_non_fixture_hook(
                    cls, ("teardown_method",), _pytest_fixtures
                )
                if setup_attr is None and teardown_attr is None:
                    return

                def _invoke_method_hook(req: Any, hook_name: str) -> None:
                    instance = req.instance
                    target_owner = instance if instance is not None else req.cls
                    method_obj = req.function
                    owner_cls = type(instance) if instance is not None else req.cls
                    owner_label = getattr(owner_cls, "__qualname__", None) or str(target_owner)
                    hook_func = getattr(target_owner, hook_name)
                    _call_validated_xunit_hook(
                        owner_label,
                        hook_func,
                        lambda: _call_xunit_hook_raw(hook_func, method_obj),
                        method_label=hook_name,
                    )

                fixturedef.func = _wrap_xunit_lifecycle_fixture(
                    (lambda req: _invoke_method_hook(req, "setup_method"))
                    if setup_attr is not None
                    else None,
                    (lambda req: _invoke_method_hook(req, "teardown_method"))
                    if teardown_attr is not None
                    else None,
                )

        @pytest.hookimpl(hookwrapper=True)
        def pytest_runtest_makereport(self, item: Any, call: Any) -> Any:
            outcome = yield
            rep = outcome.get_result()
            self._stop_after_abort(getattr(item, "session", None))
            excinfo = getattr(call, "excinfo", None)
            exc_val = getattr(excinfo, "value", None) if excinfo is not None else None
            wasxfail_msg = str(getattr(rep, "wasxfail", "") or "")
            longrepr_msg = str(
                getattr(rep, "longreprtext", "") or getattr(rep, "longrepr", "") or ""
            )
            nodeid = getattr(item, "nodeid", None) or self.fallback_name
            warn_cls = getattr(pytest, "PytestReturnNotNoneWarning", None)
            coro_warn_cls = getattr(pytest, "PytestUnhandledCoroutineWarning", None)
            is_warn_exc = bool(
                warn_cls is not None
                and isinstance(exc_val, warn_cls)
                and not (coro_warn_cls is not None and isinstance(exc_val, coro_warn_cls))
            )
            if getattr(rep, "when", None) in ("setup", "call") and (
                "yield tests were removed" in wasxfail_msg
                or "yield tests were removed" in longrepr_msg
                or (
                    getattr(rep, "when", None) == "call"
                    and (
                        isinstance(exc_val, _UnconsumedPytestReturnError)
                        or is_warn_exc
                        or _UNCONSUMED_PYTEST_RETURN_PREFIX in wasxfail_msg
                        or _UNCONSUMED_PYTEST_RETURN_PREFIX in longrepr_msg
                        or "PytestReturnNotNoneWarning" in wasxfail_msg
                        or "PytestReturnNotNoneWarning" in longrepr_msg
                    )
                )
            ):
                self._unconsumed_return_reports.add(id(rep))
                self._unconsumed_return_nodeids.add(nodeid)
                if isinstance(exc_val, _UnconsumedPytestReturnError) or is_warn_exc:
                    detail = str(exc_val)
                else:
                    detail = wasxfail_msg or longrepr_msg.strip().splitlines()[-1]
                self.unconsumed_return_errors.append(f"{nodeid}: {detail}")
                return
            if getattr(rep, "when", None) in ("setup", "call", "teardown") and (
                len(self._harness_rejected) > self._seen_harness_rejected
                or isinstance(exc_val, _UnsupportedLifecycleError)
                or _has_unsupported_lifecycle_msg(wasxfail_msg)
                or _has_unsupported_lifecycle_msg(longrepr_msg)
            ):
                self._harness_unittest_reports.add(id(rep))
                if len(self._harness_rejected) > self._seen_harness_rejected:
                    new_msgs = self._harness_rejected[self._seen_harness_rejected :]
                    self._seen_harness_rejected = len(self._harness_rejected)
                    detail = new_msgs[-1][1]
                else:
                    detail = (
                        str(exc_val)
                        if isinstance(exc_val, _UnsupportedLifecycleError)
                        else (wasxfail_msg or longrepr_msg.strip().splitlines()[-1])
                    )
                testcase = getattr(item, "instance", None)
                body_ran = nodeid in self._executed_nodeids or (
                    isinstance(testcase, unittest.TestCase)
                    and self._tracker.has_body_executed(testcase)
                )
                if body_ran:
                    if nodeid not in self._executed_nodeids:
                        self.executed += 1
                        self._executed_nodeids.append(nodeid)
                    mark_active_target_reached(nodeid)
                else:
                    self._harness_unittest_nodeids.add(nodeid)
                self.harness_unittest_errors.append(f"{nodeid}: {detail}")
                return
            if getattr(rep, "when", None) == "call" and (
                len(self._guard_rejected) > self._seen_guard_rejected
                or isinstance(exc_val, _UnsupportedUnittestMethodError)
                or _has_unsupported_unittest_msg(wasxfail_msg)
                or _has_unsupported_unittest_msg(longrepr_msg)
            ):
                self._unsupported_unittest_reports.add(id(rep))
                if len(self._guard_rejected) > self._seen_guard_rejected:
                    new_msgs = self._guard_rejected[self._seen_guard_rejected :]
                    self._seen_guard_rejected = len(self._guard_rejected)
                    detail = new_msgs[-1][1]
                else:
                    detail = (
                        str(exc_val)
                        if isinstance(exc_val, _UnsupportedUnittestMethodError)
                        else (wasxfail_msg or longrepr_msg.strip().splitlines()[-1])
                    )
                self.unsupported_unittest_errors.append(f"{nodeid}: {detail}")
                return
            if getattr(rep, "failed", False):
                if getattr(rep, "when", None) == "call":
                    coro_diag = _is_unsupported_coroutine_call_failure(
                        pytest_mod=pytest,
                        item=item,
                        call=call,
                        report=rep,
                    )
                    if coro_diag is not None:
                        self._unsupported_coro_reports.add(id(rep))
                        self.unsupported_coro += 1
                        if self.first_unsupported_coro is None:
                            self.first_unsupported_coro = f"{nodeid}: {coro_diag}"
                        return
                testcase = getattr(item, "instance", None)
                is_unittest_item = isinstance(testcase, unittest.TestCase)
                is_setup_or_teardown = getattr(rep, "when", None) in ("setup", "teardown")
                is_body_assertion = False
                if is_unittest_item:
                    body_ran = self._tracker.has_body_executed(testcase)
                    exc_phase = self._tracker.phase_of_exception(testcase, exc_val)
                    if not body_ran or exc_phase == "setup":
                        self._setup_error_reports.add(id(rep))
                        self._setup_error_nodeids.add(nodeid)
                    elif exc_phase == "body" and (
                        isinstance(exc_val, (AssertionError, pytest.fail.Exception))
                        or (exc_val is None and getattr(rep, "when", None) == "call")
                    ):
                        is_body_assertion = True
                elif not is_setup_or_teardown:
                    if isinstance(exc_val, (AssertionError, pytest.fail.Exception)) or (
                        exc_val is None and getattr(rep, "when", None) == "call"
                    ):
                        is_body_assertion = True
                if is_body_assertion:
                    self.has_assertion_failure = True
                if self.first_failure is None:
                    if excinfo is not None:
                        typename = getattr(excinfo, "typename", None) or type(excinfo.value).__name__
                        msg = str(excinfo.value).strip().splitlines()
                        first_line = msg[0] if msg else ""
                        summary = f"{typename}: {first_line}" if first_line else str(typename)
                        self.first_failure = f"{nodeid}: {summary}"
                    else:
                        longrepr = longrepr_msg.strip()
                        tail = longrepr.splitlines()[-1] if longrepr else "failed"
                        self.first_failure = f"{nodeid}: {tail}"

    base_args = ["-q", "--no-header", "-p", "no:cacheprovider"]
    if not any(arg in ("-s", "--capture") or arg.startswith("--capture=") for arg in pytest_args):
        base_args.append("-s")
    if not any(
        (arg in ("-o", "--override-ini") and value.startswith("addopts="))
        or arg.startswith(("-oaddopts=", "--override-ini=addopts="))
        for arg, value in zip(pytest_args, [*pytest_args[1:], ""])
    ):
        base_args.extend(["-o", "addopts="])
    if not any(arg == "--tb" or arg.startswith("--tb=") for arg in pytest_args):
        base_args.append("--tb=short")

    tracker = _UnittestExecutionTracker()
    plugin = _TargetReachedPlugin(fallback_name, tracker)
    stream_lines: collections.deque[str] = collections.deque(maxlen=256)
    saved_streams = _save_std_streams()
    tee_out = _TeeTextStream(saved_streams[0], stream_lines)
    tee_err = _TeeTextStream(saved_streams[1], stream_lines)
    sys.stdout = tee_out
    sys.stderr = tee_err
    try:
        with _guard_sync_unittest_methods(
            sink=plugin._guard_rejected,
            tracker=tracker,
            harness_sink=plugin._harness_rejected,
        ):
            rc = pytest.main(
                [*base_args, *pytest_args],
                plugins=[plugin],
            )
    finally:
        try:
            tee_out.flush()
        except Exception:
            pass
        try:
            tee_err.flush()
        except Exception:
            pass
        _restore_std_streams(saved_streams)
    if plugin.aborted:
        return  # the scheduler's latched abort is the run's one result
    excluded_nodeids = plugin._unconsumed_return_nodeids | plugin._harness_unittest_nodeids
    effective_executed = sum(
        1 for nid in plugin._executed_nodeids if nid not in excluded_nodeids
    )
    if plugin.unconsumed_return_errors or plugin.harness_unittest_errors:
        all_harness = [*plugin.unconsumed_return_errors, *plugin.harness_unittest_errors]
        if effective_executed == 0:
            mark_active_target_not_reached(
                f"{fallback_name} (not run: {all_harness[0]})"
            )
        raise _PytestHarnessFailureError("\n".join(all_harness))
    if plugin.unsupported_unittest_errors:
        if effective_executed == 0:
            mark_active_target_not_reached(
                f"{fallback_name} (not run: {plugin.unsupported_unittest_errors[0]})"
            )
        raise RuntimeError("\n".join(plugin.unsupported_unittest_errors))
    stream_err = _extract_stream_error_detail(stream_lines)
    not_found = rc == 4 and plugin.not_found is not None
    usage_error = rc == 4 and not not_found
    unsupported_coro_only = (
        rc != 0
        and plugin.unsupported_coro > 0
        and plugin.first_failure is None
        and not plugin.collect_errors
        and effective_executed == 0
    )
    if not_found or usage_error:
        detail = (
            plugin.not_found
            or plugin.usage_error
            or (plugin.collect_errors[0] if plugin.collect_errors else None)
            or stream_err
            or plugin.first_failure
            or f"pytest exited with code {rc}"
        )
        why = f"no tests collected ({detail})" if not_found else detail
        if effective_executed == 0:
            mark_active_target_not_reached(f"{fallback_name} (not run: {why})")
        raise _PytestTargetNotFoundError(
            f"Target not found / collection error for {fallback_name}: {detail} (pytest exited with code {rc})"
        )
    if rc not in (0, 5) and not unsupported_coro_only:
        collect_detail = (
            plugin.collect_errors[0]
            if plugin.collect_errors
            else (stream_err if rc in (2, 3, 4) else None)
        )
        if collect_detail is not None and plugin.first_failure is None:
            if effective_executed == 0:
                mark_active_target_not_reached(f"{fallback_name} (not run: {collect_detail})")
            raise _PytestHarnessFailureError(
                f"Pytest collection error for {fallback_name}: {collect_detail} (pytest exited with code {rc})"
            )
        if effective_executed == 0:
            reason = plugin.first_failure or f"pytest exited with code {rc} before reaching target"
            mark_active_target_not_reached(f"{fallback_name} (not run: {reason})")
        if plugin.first_failure:
            exc_cls = AssertionError if plugin.has_assertion_failure else RuntimeError
            raise exc_cls(f"{plugin.first_failure} (pytest exited with code {rc})")
        if plugin.unsupported_coro > 0:
            raise RuntimeError(
                f"pytest could not execute async def test(s) without an async plugin: "
                f"{plugin.first_unsupported_coro} (pytest exited with code {rc})"
            )
        if rc in (2, 3):
            raise _PytestHarnessFailureError(
                f"Pytest collection/interruption error for {fallback_name} (pytest exited with code {rc})"
            )
        exc_cls = AssertionError if plugin.has_assertion_failure else RuntimeError
        raise exc_cls(f"pytest exited with code {rc}")
    if effective_executed:
        return
    if not_found:
        why = f"no tests collected ({plugin.not_found})"
    elif unsupported_coro_only:
        why = (
            f"all {plugin.unsupported_coro} selected async def tests were skipped/not run "
            f"(pytest requires an async plugin such as pytest-asyncio or anyio): "
            f"{plugin.first_unsupported_coro}"
        )
    elif rc == 5 or not plugin.selected:
        why = "no tests collected" + (f", {plugin.deselected} deselected" if plugin.deselected else "")
    elif plugin.skipped:
        why = f"all {plugin.skipped} selected tests were skipped: {plugin.first_skip}"
    else:
        why = "no test body ran"
    sys.stderr.write(f"rewindpy.worker: target not reached for {fallback_name}: {why}\n")
    mark_active_target_not_reached(f"{fallback_name} (not run: {why})")


def _log_target_failure(target: str) -> None:
    """Print failing direct target name and short traceback to stdout."""
    print(f"FAILED {target}\n{traceback.format_exc(limit=6)}", file=sys.stdout, flush=True)


def _split_nodeid(spec: str) -> list[str]:
    parts = []
    depth = start = 0
    for i, ch in enumerate(spec):
        if ch == "[":
            depth += 1
        elif ch == "]":
            depth = max(0, depth - 1)
        elif depth == 0 and i >= start and spec.startswith("::", i):
            parts.append(spec[start:i])
            start = i + 2
    return [*parts, spec[start:]]


def _target_args(target: str, project_root: Path) -> list[str]:
    if not target.startswith("-"):
        file_part = _split_nodeid(target)[0]
        try:
            if (project_root / file_part).exists():
                depth = 0
                for ch in target[len(file_part):]:
                    if ch == "[":
                        depth += 1
                    elif ch == "]":
                        depth = max(0, depth - 1)
                    elif ch.isspace() and not depth:
                        break
                else:
                    return [target]
        except OSError:
            pass
    return shlex.split(target)


def _is_python_launcher(arg: str) -> bool:
    name = Path(arg).name.lower()
    if name.endswith(".exe"):
        name = name[:-4]
    if name in ("python", "python3"):
        return True
    if name.startswith("python"):
        suffix = name[6:]
        return bool(suffix) and all(ch.isdigit() or ch == "." for ch in suffix)
    return False


def _split_module_prefix(raw_args: list[str]) -> tuple[str | None, list[str]]:
    """Split leading ``[python] -m <module>`` (or ``-m<module>``) from target args."""
    args = list(raw_args)
    if len(args) >= 2 and _is_python_launcher(args[0]) and args[1].startswith("-m"):
        args = args[1:]
    if args:
        if args[0] == "-m" and len(args) >= 2:
            return args[1], args[2:]
        if args[0].startswith("-m") and len(args[0]) > 2:
            return args[0][2:], args[1:]
    return None, list(raw_args)


def _strip_module_invocation(raw_args: list[str]) -> tuple[str | None, list[str]]:
    """Normalize leading ``-m pytest`` / ``-m unittest`` (with optional python binary)."""
    module, rest = _split_module_prefix(raw_args)
    if module is None:
        return None, list(raw_args)
    if module == "pytest" or module.startswith("pytest."):
        return "pytest", rest
    if module == "unittest" or module.startswith("unittest."):
        return "unittest", rest
    return None, list(raw_args)


@contextlib.contextmanager
def _temporary_chdir_root(project_root: Path) -> Iterator[None]:
    """Temporarily run with cwd == project_root when currently elsewhere."""
    orig_cwd: str | None = None
    try:
        try:
            cur_cwd = Path(_orig.orig_os_getcwd()).resolve()
        except OSError:
            cur_cwd = None
        resolved_root = project_root.resolve()
        if cur_cwd != resolved_root:
            orig_cwd = _orig.orig_os_getcwd()
            os.chdir(resolved_root)
        yield
    finally:
        if orig_cwd is not None:
            os.chdir(orig_cwd)


class _TargetTrackingTestResult(unittest.TextTestResult):
    """TextTestResult that marks target_reached only when a test body actually executes."""

    def __init__(self, *args: Any, **kwargs: Any) -> None:
        super().__init__(*args, **kwargs)
        self.executed: int = 0
        self._executed_test_ids: set[int] = set()
        self.harness_errors: list[tuple[Any, str]] = []
        self.unsupported_errors: list[tuple[Any, str]] = []
        self.setup_errors: list[tuple[Any, str]] = []
        self.teardown_errors: list[tuple[Any, str]] = []
        self.body_errors: list[tuple[Any, str]] = []
        self.body_failures: list[tuple[Any, str]] = []

    @staticmethod
    def _is_harness_err(err: Any) -> bool:
        return bool(
            isinstance(err, tuple)
            and len(err) >= 1
            and isinstance(err[0], type)
            and issubclass(err[0], _PytestHarnessFailureError)
        )

    @staticmethod
    def _is_unsupported_err(err: Any) -> bool:
        return bool(
            isinstance(err, tuple)
            and len(err) >= 1
            and isinstance(err[0], type)
            and issubclass(err[0], _UnsupportedUnittestMethodError)
        )

    def _record_executed(self, test: Any) -> None:
        if isinstance(test, unittest.TestCase) and id(test) not in self._executed_test_ids:
            self._executed_test_ids.add(id(test))
            self.executed += 1
            tracker = _UNITTEST_GUARD_TRACKER.get()
            if tracker is None or not tracker.did_mark_reached_on_entry(test):
                mark_active_target_reached(test.id())

    def _classify_err_phase(self, test: Any, err: Any, *, default_phase: str = "body") -> tuple[bool, str]:
        if not isinstance(test, unittest.TestCase):
            return False, "setup"
        tracker = _UNITTEST_GUARD_TRACKER.get()
        if tracker is None:
            return True, default_phase
        exc_val = err[1] if isinstance(err, tuple) and len(err) >= 2 and isinstance(err[1], BaseException) else None
        body_ran = tracker.has_body_executed(test)
        phase = tracker.phase_of_exception(test, exc_val)
        return body_ran, phase

    def addSuccess(self, test: unittest.TestCase) -> None:
        self._record_executed(test)
        super().addSuccess(test)

    def addFailure(self, test: unittest.TestCase, err: Any) -> None:
        body_ran, phase = self._classify_err_phase(test, err, default_phase="body")
        super().addFailure(test, err)
        tb_text = self.failures[-1][1] if self.failures else ""
        if not body_ran or phase == "setup":
            self.setup_errors.append((test, tb_text))
            return
        self._record_executed(test)
        if phase == "teardown":
            self.teardown_errors.append((test, tb_text))
        else:
            self.body_failures.append((test, tb_text))

    def addError(self, test: Any, err: Any) -> None:
        if self._is_harness_err(err):
            body_ran, phase = self._classify_err_phase(test, err, default_phase="setup")
            if body_ran and phase != "setup":
                self._record_executed(test)
            msg = str(err[1]) if len(err) >= 2 and err[1] is not None else "unsupported unittest lifecycle method"
            self.harness_errors.append((test, msg))
            super().addError(test, err)
            return
        if self._is_unsupported_err(err):
            msg = str(err[1]) if len(err) >= 2 and err[1] is not None else "unsupported unittest method"
            self.unsupported_errors.append((test, msg))
            super().addError(test, err)
            return
        body_ran, phase = self._classify_err_phase(test, err, default_phase="setup")
        super().addError(test, err)
        tb_text = self.errors[-1][1] if self.errors else ""
        if not body_ran or phase == "setup":
            self.setup_errors.append((test, tb_text))
            return
        self._record_executed(test)
        if phase == "teardown":
            self.teardown_errors.append((test, tb_text))
        else:
            self.body_errors.append((test, tb_text))

    def addExpectedFailure(self, test: unittest.TestCase, err: Any) -> None:
        if self._is_harness_err(err):
            body_ran, phase = self._classify_err_phase(test, err, default_phase="setup")
            if body_ran and phase != "setup":
                self._record_executed(test)
            msg = str(err[1]) if len(err) >= 2 and err[1] is not None else "unsupported unittest lifecycle method"
            self.harness_errors.append((test, msg))
            super().addExpectedFailure(test, err)
            return
        if self._is_unsupported_err(err):
            msg = str(err[1]) if len(err) >= 2 and err[1] is not None else "unsupported unittest method"
            self.unsupported_errors.append((test, msg))
            super().addExpectedFailure(test, err)
            return
        body_ran, phase = self._classify_err_phase(test, err, default_phase="body")
        if body_ran and phase != "setup":
            self._record_executed(test)
        super().addExpectedFailure(test, err)

    def addUnexpectedSuccess(self, test: unittest.TestCase) -> None:
        self._record_executed(test)
        super().addUnexpectedSuccess(test)

    def addSubTest(self, test: unittest.TestCase, subtest: Any, err: Any) -> None:
        tracker = _UNITTEST_GUARD_TRACKER.get()
        body_ran = True if tracker is None else tracker.has_body_executed(test)
        if body_ran:
            self._record_executed(test)
        super().addSubTest(test, subtest, err)
        if err is not None:
            tb_text = self._exc_info_to_string(err, test)
            if not body_ran:
                self.setup_errors.append((subtest, tb_text))
            elif (
                isinstance(err, tuple)
                and len(err) >= 1
                and isinstance(err[0], type)
                and issubclass(err[0], test.failureException)
            ):
                self.body_failures.append((subtest, tb_text))
            else:
                self.body_errors.append((subtest, tb_text))


def _finalize_unittest_result(
    result: _TargetTrackingTestResult | None,
    target: str,
    *,
    allow_not_reached: bool = True,
) -> None:
    if result is None:
        why = "no test body ran"
        sys.stderr.write(f"rewindpy.worker: target not reached for {target}: {why}\n")
        if allow_not_reached:
            mark_active_target_not_reached(f"{target} (not run: {why})")
        return
    if result.harness_errors:
        if result.executed == 0 and allow_not_reached:
            first_msg = result.harness_errors[0][1]
            mark_active_target_not_reached(f"{target} (not run: {first_msg})")
        details = "\n".join(f"{test}: {msg}" for test, msg in result.harness_errors)
        raise _PytestHarnessFailureError(
            f"unsupported async/generator unittest lifecycle method(s) for {target}:\n{details}"
        )
    if result.unsupported_errors:
        if result.executed == 0 and allow_not_reached:
            first_msg = result.unsupported_errors[0][1]
            mark_active_target_not_reached(f"{target} (not run: {first_msg})")
        details = "\n".join(f"{test}: {msg}" for test, msg in result.unsupported_errors)
        raise RuntimeError(
            f"unsupported async/generator unittest method(s) for {target}:\n{details}"
        )
    if not result.wasSuccessful():
        if result.executed == 0 and allow_not_reached:
            reason = "setUp failed before reaching target"
            if result.setup_errors:
                first_tb = str(result.setup_errors[0][1]).strip().splitlines()
                tail = first_tb[-1] if first_tb else "setUp error"
                reason = f"setUp error: {tail}"
            mark_active_target_not_reached(f"{target} (not run: {reason})")
        parts = [f"{test}: {tb}" for test, tb in result.failures + result.errors]
        parts.extend(f"{test}: unexpected success" for test in result.unexpectedSuccesses)
        details = "\n".join(parts)
        has_body_assertion = bool(result.body_failures or result.unexpectedSuccesses)
        exc_cls = AssertionError if has_body_assertion else RuntimeError
        raise exc_cls(f"unittest failed for {target}\n{details}")
    if result.executed > 0:
        return
    if result.skipped:
        first_reason = str(result.skipped[0][1]).strip() or "skipped"
        why = f"all {len(result.skipped)} selected tests were skipped: {first_reason}"
    else:
        why = "no test body ran"
    sys.stderr.write(f"rewindpy.worker: target not reached for {target}: {why}\n")
    if allow_not_reached:
        mark_active_target_not_reached(f"{target} (not run: {why})")


def _run_unittest_cli(unittest_args: list[str], project_root: Path, target: str) -> None:
    """Run ``-m unittest ...`` CLI invocations through unittest's own argument parser."""
    _ensure_sys_path(project_root)
    loader = unittest.TestLoader()
    captured_results: list[_TargetTrackingTestResult] = []

    class _Runner(unittest.TextTestRunner):
        def __init__(self, **kwargs: Any) -> None:
            kwargs["stream"] = sys.stdout
            kwargs.setdefault("verbosity", 2)
            kwargs["resultclass"] = _TargetTrackingTestResult
            super().__init__(**kwargs)

        def run(self, test: Any) -> Any:
            if loader.errors:
                raise RuntimeError("\n".join(loader.errors))
            if not test.countTestCases():
                raise RuntimeError(f"No unittest tests discovered for {target}")
            res = super().run(test)
            captured_results.append(res)
            return res

    with _temporary_chdir_root(project_root):
        try:
            with _guard_sync_unittest_methods():
                prog = unittest.main(
                    module=None,
                    argv=["unittest", *unittest_args],
                    testRunner=_Runner,
                    testLoader=loader,
                    verbosity=2,
                    exit=False,
                )
        except SystemExit as exc:
            code = exc.code
            if not captured_results:
                mark_active_target_not_reached(
                    f"{target} (not run: unittest raised SystemExit({code!r}) during discovery)"
                )
                raise _PytestHarnessFailureError(
                    f"Target {target!r} raised SystemExit({code!r}) during discovery"
                ) from exc
            if code not in (None, 0):
                raise RuntimeError(f"unittest exited with code {code} for {target}") from exc
            _finalize_unittest_result(captured_results[-1] if captured_results else None, target)
            return

    result = getattr(prog, "result", None) or (captured_results[-1] if captured_results else None)
    if result is None:
        raise RuntimeError(f"No unittest tests discovered for {target}")
    _finalize_unittest_result(result, target)


def _run_unittest_target(
    target: str,
    project_root: Path,
    *,
    apply_module_hooks: bool = False,
    preloaded_module: Any = None,
) -> None:
    raw_args = _target_args(target, project_root)
    module_kind, normalized_args = _strip_module_invocation(raw_args)
    if module_kind == "unittest":
        if len(normalized_args) == 1 and "::" in normalized_args[0]:
            target = normalized_args[0]
        else:
            _run_unittest_cli(normalized_args, project_root, target)
            return
    elif raw_args and (
        raw_args[0] == "discover" or raw_args[0].startswith("-") or len(raw_args) > 1
    ):
        _run_unittest_cli(raw_args, project_root, target)
        return

    _ensure_sys_path(project_root)
    loader = unittest.TestLoader()
    name, *selectors = _split_nodeid(target)
    path = project_root / name
    loaded_module: Any = None
    try:
        if path.is_dir():
            suite = loader.discover(str(path))
        elif path.is_file():
            loaded_module = (
                preloaded_module
                if preloaded_module is not None
                else _load_module_from_path(path, project_root)
            )
            suite = (
                loader.loadTestsFromName(".".join(selectors), loaded_module)
                if selectors
                else loader.loadTestsFromModule(loaded_module)
            )
        else:
            suite = loader.loadTestsFromName(".".join([name, *selectors]))
            if apply_module_hooks:
                loaded_module = sys.modules.get(name)
    except SystemExit as exc:
        msg = f"Target {target!r} raised SystemExit({exc.code!r}) during import"
        mark_active_target_not_reached(f"{target} (not run: {msg})")
        raise _PytestHarnessFailureError(msg) from exc
    if loader.errors:
        raise RuntimeError("\n".join(loader.errors))
    if not suite.countTestCases():
        raise RuntimeError(f"No unittest tests discovered for {target}")

    def _exec_suite() -> None:
        with _guard_sync_unittest_methods():
            result = unittest.TextTestRunner(
                stream=sys.stdout,
                verbosity=2,
                resultclass=_TargetTrackingTestResult,
            ).run(suite)
        _finalize_unittest_result(result, target)

    if apply_module_hooks and loaded_module is not None:
        setup_attr, teardown_attr = _resolve_module_lifecycle_attrs(loaded_module)
        if setup_attr == "setup_module" or teardown_attr == "teardown_module":
            _run_in_module_and_class_scope(loaded_module, _exec_suite)
            return
    _exec_suite()


def _validate_script(body: Path) -> None:
    source = body.read_bytes()
    compile(source, str(body), "exec")
    # A script that only defines tests runs none of them; refuse instead of reporting success.
    has_case = has_pytest_tests = False
    for node in ast.parse(source, filename=str(body)).body:
        if isinstance(node, ast.ClassDef):
            for base in node.bases:
                if isinstance(base, (ast.Name, ast.Attribute)):
                    name = base.id if isinstance(base, ast.Name) else base.attr
                    if name in ("TestCase", "IsolatedAsyncioTestCase"):
                        has_case = True
            if node.name.startswith("Test"):
                has_pytest_tests = True
        elif isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
            if node.name.startswith("test"):
                has_pytest_tests = True
        elif isinstance(node, ast.Expr) and isinstance(node.value, ast.Constant):
            continue
        elif isinstance(node, (ast.Assign, ast.AnnAssign)) and not any(
            isinstance(sub, ast.Call) for sub in ast.walk(node)
        ):
            continue
        elif not isinstance(node, (ast.Import, ast.ImportFrom)):
            return
    if has_case:
        raise RuntimeError(f"{body} only defines tests. Use --runner unittest")
    if has_pytest_tests:
        raise RuntimeError(f"{body} only defines tests and has no __main__ code. Use --runner pytest")


def _is_pytest_module_name(arg: str) -> bool:
    name = Path(arg).name
    return name.endswith(".py") and (name.startswith("test_") or name.endswith("_test.py"))


def _build_target_callable(cfg: WorkerConfig, project_root: Path) -> tuple[Callable[[], Any], list[Path]]:
    target = cfg.target
    raw_args = _target_args(target, project_root)
    module_kind, normalized_args = _strip_module_invocation(raw_args)

    if cfg.target_kind == "unittest" or (
        cfg.target_kind not in ("pytest", "script") and module_kind == "unittest"
    ):
        return lambda: _run_unittest_target(target, project_root), [project_root]

    effective_args = normalized_args if module_kind == "pytest" else raw_args
    parts = (
        _split_nodeid(effective_args[0])
        if len(effective_args) == 1
        else _split_nodeid(target)
    )
    is_pytest_target = cfg.target_kind == "pytest" or (
        cfg.target_kind != "script"
        and (
            module_kind == "pytest"
            or len(parts) > 1
            or (len(effective_args) > 1 and effective_args[:1] != ["-m"])
            or (len(effective_args) == 1 and effective_args[0].startswith("-"))
            # A bare pytest-style module (pytest's default test_*.py / *_test.py) is a test target,
            # never a script: running it with runpy would execute no test (X03).
            or (len(effective_args) == 1 and _is_pytest_module_name(effective_args[0]))
        )
    )
    if is_pytest_target:
        if importlib.util.find_spec("pytest") is None:
            if len(effective_args) != 1:
                raise ImportError("pytest is required for pytest arguments")
            return _without_pytest(effective_args[0], project_root)
        include_paths = [project_root]
        pytest_args: list[str] = []
        has_path_arg = False
        expect_opt_value = False
        value_flags = {
            "-k",
            "-m",
            "-o",
            "-W",
            "--capture",
            "--override-ini",
            "--tb",
            "--maxfail",
            "-c",
            "--basetemp",
            "--rootdir",
            "--deselect",
        }
        for arg in effective_args:
            if expect_opt_value:
                pytest_args.append(arg)
                expect_opt_value = False
                continue
            if arg in value_flags:
                pytest_args.append(arg)
                expect_opt_value = True
                continue
            if arg.startswith("-"):
                pytest_args.append(arg)
                continue
            arg_parts = _split_nodeid(arg)
            cand_resolved: Path | None = None
            cand_exists = False
            if arg_parts[0]:
                cand = Path(arg_parts[0])
                cand_resolved = cand.resolve() if cand.is_absolute() else (project_root / cand).resolve()
                try:
                    cand_exists = cand_resolved.exists()
                except OSError:
                    cand_exists = False
            if cand_resolved is not None and cand_exists:
                has_path_arg = True
                parent = cand_resolved if cand_resolved.is_dir() else cand_resolved.parent
                if parent not in include_paths:
                    include_paths.append(parent)
                if len(arg_parts) == 1:
                    pytest_args.append(str(cand_resolved))
                else:
                    pytest_args.append(f"{cand_resolved}::{'::'.join(arg_parts[1:])}")
            else:
                pytest_args.append(arg)

        def run_pytest_args() -> None:
            with _temporary_chdir_root(project_root):
                _run_pytest_with_target_plugin(pytest_args, cfg.target)

        return run_pytest_args, include_paths

    script_mod, script_mod_rest = _split_module_prefix(raw_args)
    is_module = script_mod is not None
    argv = [script_mod, *script_mod_rest] if script_mod is not None else raw_args
    if not argv:
        raise ValueError("Missing script or module name")
    script = (project_root / argv[0]).resolve()
    include_paths = [project_root]
    if not is_module and script.parent != project_root:
        include_paths.append(script.parent)

    def run_script() -> None:
        old_argv = sys.argv
        sys.argv = argv.copy()
        try:
            if is_module:
                _ensure_sys_path(project_root)
                name = argv[0]
                spec = importlib.util.find_spec(name)
                if spec and spec.submodule_search_locations is not None:
                    spec = importlib.util.find_spec(name + ".__main__")
                if not spec or not spec.loader or spec.loader.get_code(spec.name) is None:
                    raise ImportError(f"Cannot execute module {name}")
                mark_active_target_reached(target)
                runpy.run_module(name, run_name="__main__", alter_sys=True)
            else:
                body = script / "__main__.py" if script.is_dir() else script
                _validate_script(body)
                script_dir = str(script.parent)
                prev_sys_path = sys.path[:]
                try:
                    if not script.is_dir() and (not sys.path or sys.path[0] != script_dir):
                        sys.path.insert(0, script_dir)
                    mark_active_target_reached(target)
                    runpy.run_path(str(script), run_name="__main__")
                finally:
                    sys.path[:] = prev_sys_path
        finally:
            sys.argv = old_argv

    return run_script, include_paths


def _close_unconsumed_sync(ret: Any) -> None:
    if inspect.iscoroutine(ret) or inspect.isgenerator(ret):
        try:
            ret.close()
        except Exception:
            pass


def _check_without_pytest_return(ret: Any, target: str) -> Any:
    if isinstance(ret, _UnconsumedTargetReturn):
        return ret
    unconsumed = classify_unconsumed_target_return(ret, allow_coroutine=False)
    if unconsumed is None:
        return ret
    _close_unconsumed_sync(ret)
    mark_active_target_not_reached(f"{target} (not run: un-consumed {unconsumed})")
    return _UnconsumedTargetReturn(unconsumed)


def _wrap_without_pytest_callable(
    fn: Any,
    *,
    lifecycle_container: Any,
    setup_attr: str,
    teardown_attr: str,
    target: str,
) -> Callable[[], Any] | None:
    """Wrap a zero-arg pytest-style function or bound method with setup/teardown lifecycle hooks."""
    if isinstance(fn, type):
        return None
    try:
        sig = inspect.signature(fn)
    except (TypeError, ValueError):
        return None
    if sig.parameters:
        return None

    if inspect.iscoroutinefunction(fn):
        # RewindSession.run drives the returned coroutine with asyncio.run.
        @functools.wraps(fn)
        async def run_async_target() -> Any:
            await _call_lifecycle_hook_async(lifecycle_container, setup_attr, fn)
            mark_active_target_reached(target)
            try:
                ret = await fn()
                if inspect.isasyncgen(ret):
                    try:
                        await ret.aclose()
                    except Exception:
                        pass
                return _check_without_pytest_return(ret, target)
            except Exception:
                _log_target_failure(target)
                raise
            finally:
                await _call_lifecycle_hook_async(lifecycle_container, teardown_attr, fn)

        return run_async_target

    is_gen_fn = inspect.isgeneratorfunction(fn) or inspect.isasyncgenfunction(fn)

    @functools.wraps(fn)
    def run_sync_target() -> Any:
        _call_lifecycle_hook(lifecycle_container, setup_attr, fn)
        if not is_gen_fn:
            mark_active_target_reached(target)
        try:
            ret = fn()
            if inspect.iscoroutine(ret):
                import asyncio

                ret = asyncio.run(ret)
            return _check_without_pytest_return(ret, target)
        except Exception:
            _log_target_failure(target)
            raise
        finally:
            _call_lifecycle_hook(lifecycle_container, teardown_attr, fn)

    return run_sync_target


def _can_zero_arg_call(fn: Any) -> bool:
    try:
        sig = inspect.signature(fn)
    except (TypeError, ValueError):
        return False
    for p in sig.parameters.values():
        if p.kind in (inspect.Parameter.VAR_POSITIONAL, inspect.Parameter.VAR_KEYWORD):
            continue
        if p.default is inspect.Parameter.empty:
            return False
    return True


def _is_zero_arg_class_method(cls: type, m_name: str, m_val: Any) -> bool:
    if isinstance(m_val, (staticmethod, classmethod)):
        return _can_zero_arg_call(getattr(cls, m_name))
    try:
        sig = inspect.signature(m_val)
    except (TypeError, ValueError):
        return False
    params = list(sig.parameters.values())
    if not params:
        return False
    if params[0].kind in (
        inspect.Parameter.KEYWORD_ONLY,
        inspect.Parameter.VAR_KEYWORD,
    ):
        return False
    for p in params[1:]:
        if p.kind in (inspect.Parameter.VAR_POSITIONAL, inspect.Parameter.VAR_KEYWORD):
            continue
        if p.default is inspect.Parameter.empty:
            return False
    return True


def _make_harness_error_callable(target: str, message: str) -> Callable[[], Any]:
    def _raise_harness_error() -> None:
        mark_active_target_not_reached(f"{target} (not run: {message})")
        raise _PytestHarnessFailureError(message)

    return _raise_harness_error


def _run_without_pytest_item(item_fn: Callable[[], Any], target: str) -> Any:
    import asyncio

    ret = asyncio.run(item_fn()) if inspect.iscoroutinefunction(item_fn) else item_fn()
    return _check_without_pytest_return(ret, target)


def _resolve_module_lifecycle_attr(mod: Any, names: tuple[str, ...]) -> str | None:
    for name in names:
        if callable(getattr(mod, name, None)):
            return name
    return None


def _resolve_module_lifecycle_attrs(mod: Any) -> tuple[str | None, str | None]:
    return (
        _resolve_module_lifecycle_attr(mod, _MODULE_SETUP_HOOK_PRECEDENCE),
        _resolve_module_lifecycle_attr(mod, _MODULE_TEARDOWN_HOOK_PRECEDENCE),
    )


def _call_module_lifecycle_hook(mod: Any, attr_name: str | None) -> None:
    if attr_name is None:
        return
    if attr_name in ("setUpModule", "tearDownModule"):
        hook = getattr(mod, attr_name)
        mod_label = getattr(mod, "__name__", None) or str(mod)
        _call_validated_suite_lifecycle(
            mod_label,
            hook,
            lambda: _invoke_lifecycle_hook_raw(mod, attr_name, mod),
            method_label=attr_name,
        )
        return
    _call_lifecycle_hook(mod, attr_name, mod)


def _call_module_cleanups() -> None:
    """Execute registered unittest module cleanups with lifecycle validation."""
    case_do = getattr(unittest.case, "doModuleCleanups", None)
    mod_do = getattr(unittest, "doModuleCleanups", None)
    if case_do is None and mod_do is None:
        return
    if case_do is not None and case_do is not _STDLIB_CASE_DO_MODULE_CLEANUPS:
        case_do()
        return
    if mod_do is not None and mod_do is not _STDLIB_CASE_DO_MODULE_CLEANUPS:
        mod_do()
        return
    _guarded_do_module_cleanups()


def _run_in_module_and_class_scope(
    mod: Any,
    fn: Callable[[], Any],
    *,
    cls: Any = None,
) -> Any:
    setup_attr, teardown_attr = _resolve_module_lifecycle_attrs(mod)
    try:
        _call_module_lifecycle_hook(mod, setup_attr)
    except BaseException as setup_exc:
        try:
            _call_module_cleanups()
        except BaseException as cleanup_exc:
            if isinstance(setup_exc, _PytestHarnessFailureError) and not isinstance(
                cleanup_exc, _PytestHarnessFailureError
            ):
                raise setup_exc
            raise
        raise
    body_exc: BaseException | None = None
    try:
        with _suppress_unittest_module_hooks(mod):
            if cls is not None:
                _call_lifecycle_hook(cls, "setup_class", cls)
                try:
                    return fn()
                finally:
                    _call_lifecycle_hook(cls, "teardown_class", cls)
            return fn()
    except BaseException as exc:
        body_exc = exc
        raise
    finally:
        active_exc = body_exc
        try:
            try:
                _call_module_lifecycle_hook(mod, teardown_attr)
            except BaseException as exc:
                if isinstance(active_exc, _PytestHarnessFailureError) and not isinstance(
                    exc, _PytestHarnessFailureError
                ):
                    raise active_exc
                active_exc = exc
                raise
        finally:
            try:
                _call_module_cleanups()
            except BaseException as cleanup_exc:
                if isinstance(active_exc, _PytestHarnessFailureError) and not isinstance(
                    cleanup_exc, _PytestHarnessFailureError
                ):
                    raise active_exc
                raise


def _collect_without_pytest_class_methods(
    cls: type, file_label: str, cls_name: str
) -> tuple[list[tuple[str, str]], list[str]]:
    method_specs: list[tuple[str, str]] = []
    unrunnable: list[str] = []
    if getattr(cls, "__test__", True) is False:
        return method_specs, unrunnable
    seen: set[str] = set()
    raw_methods: list[tuple[str, Any]] = []
    for base in cls.__mro__:
        if base is object:
            continue
        for m_name, m_val in vars(base).items():
            if not m_name.startswith("test") or m_name in seen:
                continue
            seen.add(m_name)
            unwrapped = (
                m_val.__func__
                if isinstance(m_val, (classmethod, staticmethod))
                else m_val
            )
            if not callable(unwrapped):
                continue
            if (
                getattr(m_val, "__test__", True) is False
                or getattr(unwrapped, "__test__", True) is False
            ):
                continue
            raw_methods.append((m_name, m_val))
    if not raw_methods:
        return method_specs, unrunnable
    if not _can_zero_arg_call(cls):
        unrunnable.append(f"{file_label}::{cls_name} requires constructor arguments (needs pytest)")
        return method_specs, unrunnable
    for m_name, m_val in raw_methods:
        m_target = f"{file_label}::{cls_name}::{m_name}"
        if not _is_zero_arg_class_method(cls, m_name, m_val):
            unrunnable.append(f"{m_target} requires pytest (unsupported parameters)")
        else:
            method_specs.append((m_name, m_target))
    return method_specs, unrunnable


def _run_without_pytest_class_methods(
    cls: type, method_specs: list[tuple[str, str]]
) -> tuple[Any, bool]:
    last_ret: Any = None
    ran_body = False
    for m_name, m_target in method_specs:
        inst = cls()
        bound = getattr(inst, m_name)
        wrapped = _wrap_without_pytest_callable(
            bound,
            lifecycle_container=inst,
            setup_attr="setup_method",
            teardown_attr="teardown_method",
            target=m_target,
        )
        if wrapped is None:
            if not ran_body:
                mark_active_target_not_reached(f"{m_target} (not run: requires pytest)")
            raise _PytestHarnessFailureError(f"{m_target} requires pytest (unsupported parameters)")
        ran_body = True
        last_ret = _run_without_pytest_item(wrapped, m_target)
        if isinstance(last_ret, _UnconsumedTargetReturn):
            return last_ret, ran_body
    return last_ret, ran_body


def _without_pytest(target: str, project_root: Path) -> tuple[Callable[[], Any], list[Path]]:
    parts = _split_nodeid(target)
    file_path = (project_root / parts[0]).resolve()
    include_paths = [project_root, file_path.parent]
    if len(parts) > 1 and file_path.is_file():
        if "[" in parts[-1]:
            return (
                _make_harness_error_callable(
                    target, f"pytest is required for parametrized target {target}"
                ),
                include_paths,
            )
        try:
            mod = _load_module_from_path(file_path, project_root)
            obj: Any = mod
            if len(parts) == 2:
                fn = getattr(obj, parts[1])
                if isinstance(fn, type):
                    if issubclass(fn, unittest.TestCase):
                        return (
                            lambda: _run_unittest_target(
                                target,
                                project_root,
                                apply_module_hooks=True,
                                preloaded_module=mod,
                            ),
                            include_paths,
                        )
                    method_specs, unrunnable = _collect_without_pytest_class_methods(
                        fn, parts[0], parts[1]
                    )
                    if unrunnable:
                        return (
                            _make_harness_error_callable(
                                target, f"pytest is required: {'; '.join(unrunnable)}"
                            ),
                            include_paths,
                        )
                    if method_specs:
                        return (
                            lambda: _run_in_module_and_class_scope(
                                mod,
                                lambda: _run_without_pytest_class_methods(fn, method_specs)[0],
                                cls=fn,
                            ),
                            include_paths,
                        )
                else:
                    wrapped = _wrap_without_pytest_callable(
                        fn,
                        lifecycle_container=mod,
                        setup_attr="setup_function",
                        teardown_attr="teardown_function",
                        target=target,
                    )
                    if wrapped is None:
                        return (
                            _make_harness_error_callable(
                                target, f"{target} requires pytest (unsupported test signature)"
                            ),
                            include_paths,
                        )
                    return (
                        lambda: _run_in_module_and_class_scope(
                            mod, lambda: _run_without_pytest_item(wrapped, target)
                        ),
                        include_paths,
                    )
            elif len(parts) == 3:
                cls = getattr(obj, parts[1])
                if isinstance(cls, type) and issubclass(cls, unittest.TestCase):
                    return (
                        lambda: _run_unittest_target(
                            target,
                            project_root,
                            apply_module_hooks=True,
                            preloaded_module=mod,
                        ),
                        include_paths,
                    )
                if not (isinstance(cls, type) and issubclass(cls, unittest.TestCase)):
                    m_val = getattr(cls, parts[2])
                    cls_dict_val = inspect.getattr_static(cls, parts[2], m_val)
                    if not _can_zero_arg_call(cls) or not _is_zero_arg_class_method(
                        cls, parts[2], cls_dict_val
                    ):
                        return (
                            _make_harness_error_callable(
                                target, f"{target} requires pytest (unsupported test signature)"
                            ),
                            include_paths,
                        )

                    def _run_single_method() -> Any:
                        inst = cls()
                        method = getattr(inst, parts[2])
                        wrapped = _wrap_without_pytest_callable(
                            method,
                            lifecycle_container=inst,
                            setup_attr="setup_method",
                            teardown_attr="teardown_method",
                            target=target,
                        )
                        if wrapped is None:
                            mark_active_target_not_reached(
                                f"{target} (not run: requires pytest)"
                            )
                            raise _PytestHarnessFailureError(
                                f"{target} requires pytest (unsupported test signature)"
                            )
                        return _run_without_pytest_item(wrapped, target)

                    return (
                        lambda: _run_in_module_and_class_scope(
                            mod, _run_single_method, cls=cls
                        ),
                        include_paths,
                    )
        except ImportError:
            pass
        except SystemExit as exc:
            return (
                _make_harness_error_callable(
                    target,
                    f"Target {target!r} raised SystemExit({exc.code!r}) during import",
                ),
                include_paths,
            )
    elif len(parts) == 1 and file_path.is_file():
        try:
            mod = _load_module_from_path(file_path, project_root)
            loader = unittest.TestLoader()
            unittest_suite = loader.loadTestsFromModule(mod)
            if loader.errors:
                raise RuntimeError("\n".join(loader.errors))
            unittest_count = unittest_suite.countTestCases()

            pytest_entries: list[tuple[Any, ...]] = []
            unrunnable: list[str] = []
            for attr_name, attr_val in vars(mod).items():
                if getattr(attr_val, "__module__", None) != mod.__name__:
                    continue
                if getattr(attr_val, "__test__", True) is False:
                    continue
                if attr_name.startswith("test") and callable(attr_val) and not isinstance(attr_val, type):
                    item_target = f"{parts[0]}::{attr_name}"
                    wrapped = _wrap_without_pytest_callable(
                        attr_val,
                        lifecycle_container=mod,
                        setup_attr="setup_function",
                        teardown_attr="teardown_function",
                        target=item_target,
                    )
                    if wrapped is None:
                        unrunnable.append(f"{item_target} requires pytest (unsupported parameters)")
                    else:
                        pytest_entries.append(("fn", item_target, wrapped))
                elif (
                    attr_name.startswith("Test")
                    and isinstance(attr_val, type)
                    and not issubclass(attr_val, unittest.TestCase)
                ):
                    method_specs, cls_unrunnable = _collect_without_pytest_class_methods(
                        attr_val, parts[0], attr_name
                    )
                    unrunnable.extend(cls_unrunnable)
                    if method_specs:
                        pytest_entries.append(("cls", attr_val, method_specs))

            if unrunnable:
                return (
                    _make_harness_error_callable(
                        target,
                        f"pytest is required for unsupported test(s): {'; '.join(unrunnable)}",
                    ),
                    include_paths,
                )

            setup_attr, teardown_attr = _resolve_module_lifecycle_attrs(mod)
            has_mod_hooks = (
                setup_attr == "setup_module" or teardown_attr == "teardown_module"
            )
            if pytest_entries or (unittest_count > 0 and has_mod_hooks):
                def run_module_items() -> Any:
                    def _run_body() -> Any:
                        last_ret: Any = None
                        ran_pytest_body = False
                        for entry in pytest_entries:
                            if entry[0] == "fn":
                                _, item_target, item_fn = entry
                                ran_pytest_body = True
                                last_ret = _run_without_pytest_item(item_fn, item_target)
                                if isinstance(last_ret, _UnconsumedTargetReturn):
                                    return last_ret
                            else:
                                _, cls_obj, method_specs = entry

                                def _run_cls_group() -> Any:
                                    nonlocal ran_pytest_body
                                    cls_ret, cls_ran = _run_without_pytest_class_methods(
                                        cls_obj, method_specs
                                    )
                                    if cls_ran:
                                        ran_pytest_body = True
                                    return cls_ret

                                _call_lifecycle_hook(cls_obj, "setup_class", cls_obj)
                                try:
                                    last_ret = _run_cls_group()
                                finally:
                                    _call_lifecycle_hook(cls_obj, "teardown_class", cls_obj)
                                if isinstance(last_ret, _UnconsumedTargetReturn):
                                    return last_ret

                        if unittest_count > 0:
                            with _guard_sync_unittest_methods():
                                ut_res = unittest.TextTestRunner(
                                    stream=sys.stdout,
                                    verbosity=2,
                                    resultclass=_TargetTrackingTestResult,
                                ).run(unittest_suite)
                            _finalize_unittest_result(
                                ut_res,
                                target,
                                allow_not_reached=not ran_pytest_body,
                            )
                        return last_ret

                    return _run_in_module_and_class_scope(mod, _run_body)

                return run_module_items, include_paths
        except (ImportError, TypeError):
            pass
        except SystemExit as exc:
            return (
                _make_harness_error_callable(
                    target,
                    f"Target {target!r} raised SystemExit({exc.code!r}) during import",
                ),
                include_paths,
            )

    return lambda: _run_unittest_target(
        target, project_root, apply_module_hooks=True
    ), include_paths


def _build_error_result(
    run_dir: Path,
    message: str,
    *,
    write_result: bool,
    status: str = "error",
    failure_kind: str = "exception",
    target_reached: bool | None = None,
    target_name: str | None = None,
) -> WorkerResult:
    """Build an error WorkerResult and optionally write .worker_result.json."""
    valid_completion = False if (status != "pass" or target_reached is False) else None
    assertion_entry = False if (status == "harness_error" or target_reached is False) else None
    res = WorkerResult(
        status=status,
        exit_code=1,
        steps=0,
        virtual_time_ns=0,
        event_count=0,
        event_hash="sha256:" + "0" * 64,
        failure=FailureInfo(kind=failure_kind, message=message),
        target_reached=target_reached,
        target_name=target_name,
        valid_completion=valid_completion,
        target_entry=target_reached,
        assertion_entry=assertion_entry,
    )
    if write_result:
        write_worker_result(run_dir / ".worker_result.json", res)
    return res


def _make_error_result(
    cfg: WorkerConfig,
    message: str,
    *,
    write_result: bool,
    status: str = "error",
    failure_kind: str = "exception",
    target_reached: bool | None = None,
    target_name: str | None = None,
) -> WorkerResult:
    """Build an error WorkerResult for cfg and optionally write .worker_result.json."""
    return _build_error_result(
        cfg.run_dir,
        message,
        write_result=write_result,
        status=status,
        failure_kind=failure_kind,
        target_reached=target_reached,
        target_name=target_name,
    )


def _write_harness_error(
    run_dir: Path,
    message: str,
    *,
    write_result: bool = True,
    target_reached: bool | None = None,
    target_name: str | None = None,
) -> WorkerResult:
    """Write .worker_result.json with status='harness_error' for pre-test harness failures."""
    return _build_error_result(
        run_dir,
        message,
        write_result=write_result,
        status="harness_error",
        failure_kind="harness_error",
        target_reached=target_reached,
        target_name=target_name,
    )


def _parse_protocol_version_value(raw_val: Any, source: str) -> int:
    if isinstance(raw_val, (bool, float)):
        raise HarnessConfigError(f"Invalid {source} protocol version: {raw_val!r}")
    try:
        pv = int(raw_val)
    except (TypeError, ValueError) as exc:
        raise HarnessConfigError(f"Invalid {source} protocol version {raw_val!r}: {exc}") from exc
    if pv != SUPPORTED_CLI_PROTOCOL_VERSION:
        raise HarnessConfigError(
            f"Unsupported CLI protocol version {pv}; expected {SUPPORTED_CLI_PROTOCOL_VERSION}"
        )
    return pv


def _validate_protocol_version(cfg: WorkerConfig | None = None) -> None:
    """Validate REWIND_CLI_PROTOCOL_VERSION and cfg.protocol_version against supported version."""
    env_pv = os.environ.get("REWIND_CLI_PROTOCOL_VERSION")
    if env_pv is not None and env_pv.strip():
        _parse_protocol_version_value(env_pv, "REWIND_CLI_PROTOCOL_VERSION")
    if cfg is not None and cfg.protocol_version is not None:
        _parse_protocol_version_value(cfg.protocol_version, "protocolVersion")


def _resolve_worker_base_dir(base_dir: Path | None = None) -> Path:
    if base_dir is not None:
        return Path(base_dir).resolve()
    raw = os.environ.get("REWIND_SERVER_CWD")
    if raw is not None and raw.strip():
        return Path(raw.strip()).resolve()
    return Path(_orig.orig_os_getcwd()).resolve()


def resolve_base_path(path: str | Path, base_dir: Path | None = None) -> Path:
    p = Path(path)
    if p.is_absolute():
        return p.resolve()
    return (_resolve_worker_base_dir(base_dir) / p).resolve()


def resolve_snapshot_control_pipe(
    spec: str | None, base_dir: Path | None = None
) -> str | None:
    if spec is None:
        return None
    s = str(spec).strip()
    if not s:
        return None
    eff_base = _resolve_worker_base_dir(base_dir)
    if "=" in s:
        parts: list[str] = []
        for part in s.split(","):
            k, sep, v = part.partition("=")
            if not sep:
                parts.append(part)
                continue
            val = v.strip()
            if val and not val.isdigit() and not val.lower().startswith("fd:"):
                val = str(resolve_base_path(val, eff_base))
            parts.append(f"{k}={val}")
        return ",".join(parts)
    if s.lower().startswith("fd:") or s.isdigit():
        return s
    if "," in s:
        left, right = [p.strip() for p in s.split(",", 1)]
        if left.isdigit() and right.isdigit():
            return s
        resolved_left = str(resolve_base_path(left, eff_base)) if left and not left.isdigit() else left
        resolved_right = str(resolve_base_path(right, eff_base)) if right and not right.isdigit() else right
        return f"{resolved_left},{resolved_right}"
    return str(resolve_base_path(s, eff_base))


def resolve_worker_config_paths(
    cfg: WorkerConfig,
    base_dir: Path | None = None,
    *,
    default_project_root: Path | str | None = None,
) -> WorkerConfig:
    """Resolve relative run/config paths on a WorkerConfig against base_dir."""
    eff_base = _resolve_worker_base_dir(base_dir)
    has_default_root = default_project_root is not None and (
        isinstance(default_project_root, Path) or bool(str(default_project_root).strip())
    )
    if cfg.project_root is not None:
        eff_project_root: Path | None = resolve_base_path(cfg.project_root, eff_base)
    elif has_default_root:
        eff_project_root = resolve_base_path(default_project_root, eff_base)  # type: ignore[arg-type]
    else:
        env_root = os.environ.get("REWIND_PROJECT_ROOT", "").strip()
        eff_project_root = resolve_base_path(env_root, eff_base) if env_root else None
    return replace(
        cfg,
        run_dir=resolve_base_path(cfg.run_dir, eff_base),
        parent_schedule_path=(
            resolve_base_path(cfg.parent_schedule_path, eff_base)
            if cfg.parent_schedule_path is not None
            else None
        ),
        parent_events_path=(
            resolve_base_path(cfg.parent_events_path, eff_base)
            if cfg.parent_events_path is not None
            else None
        ),
        project_root=eff_project_root,
        probe_outcome_path=(
            resolve_base_path(cfg.probe_outcome_path, eff_base)
            if cfg.probe_outcome_path is not None
            else None
        ),
        net_replay_path=(
            resolve_base_path(cfg.net_replay_path, eff_base)
            if cfg.net_replay_path is not None
            else None
        ),
        snapshot_control_pipe=resolve_snapshot_control_pipe(
            cfg.snapshot_control_pipe, eff_base
        ),
    )


def _peek_run_dir(config_path: str | Path, *, base_dir: Path | None = None) -> Path:
    """Best-effort extraction of runDir from a worker config path, falling back to its parent."""
    eff_base = _resolve_worker_base_dir(base_dir)
    path = resolve_base_path(config_path, eff_base)
    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
        if isinstance(raw, dict):
            run_dir = raw.get("runDir")
            if isinstance(run_dir, str) and run_dir.strip():
                return resolve_base_path(run_dir, eff_base)
    except Exception:
        pass
    return path.parent


_UNSET: Any = object()


def build_session_from_config(
    cfg: WorkerConfig,
    *,
    include_paths: list[Path] | list[str | Path],
    project_root: Path,
    mode: Any = _UNSET,
    fork_from_step: Any = _UNSET,
    parent_schedule_path: Any = _UNSET,
    unmanaged_block_ms: Any = _UNSET,
    checkpoint_step: int | None = None,
    checkpoint_callback: Callable[[int, Any], None] | None = None,
) -> RewindSession:
    """Construct a RewindSession from a WorkerConfig with optional execution-mode overrides."""
    eff_mode = cfg.mode if mode is _UNSET else mode
    eff_fork_from_step = cfg.fork_from_step if fork_from_step is _UNSET else fork_from_step
    eff_parent_schedule_path = (
        cfg.parent_schedule_path if parent_schedule_path is _UNSET else parent_schedule_path
    )
    eff_unmanaged_block_ms = (
        cfg.unmanaged_block_ms if unmanaged_block_ms is _UNSET else unmanaged_block_ms
    )
    return RewindSession(
        run_dir=cfg.run_dir,
        mode=eff_mode,
        strategy=cfg.strategy,
        seed=cfg.seed,
        depth=cfg.depth,
        max_steps=cfg.max_steps,
        timeout_virtual_ns=cfg.timeout_virtual_ns,
        preempt_on=cfg.preempt_on,
        include_paths=include_paths,
        project_root=project_root,
        fork_from_step=eff_fork_from_step,
        parent_schedule_path=eff_parent_schedule_path,
        unmanaged_block_ms=eff_unmanaged_block_ms,
        exit_on_hang=True,
        suppress_exceptions=True,
        detect_external_io=cfg.detect_external_io,
        fail_on_external_io=cfg.fail_on_external_io,
        fault_inject=cfg.fault_inject,
        virtual_cpus=cfg.virtual_cpus,
        timezone=cfg.timezone,
        locale=cfg.locale,
        granularity=cfg.granularity,
        clock_chaos=cfg.clock_chaos,
        clock_epoch_preset=cfg.clock_epoch_preset,
        listdir_shuffle=cfg.listdir_shuffle,
        hermetic_fs=cfg.hermetic_fs,
        fail_on_unhermetic_fs=cfg.fail_on_unhermetic_fs,
        gc_chaos=cfg.gc_chaos,
        test_order_seed=cfg.test_order_seed,
        check_state_leak=cfg.check_state_leak,
        detect_subprocess=cfg.detect_subprocess,
        detect_lock_cycles=cfg.detect_lock_cycles,
        detect_races=cfg.detect_races,
        check_resource_leaks=cfg.check_resource_leaks,
        cancel_chaos=cfg.cancel_chaos,
        seed_entropy=cfg.seed_entropy,
        pct_horizon=cfg.pct_horizon,
        conflict_sites=cfg.conflict_sites,
        spurious_wakeups=cfg.spurious_wakeups,
        stale_reads=cfg.stale_reads,
        timeout_chaos=cfg.timeout_chaos,
        interrupt_chaos=cfg.interrupt_chaos,
        collection_shuffle=cfg.collection_shuffle,
        check_static_mutation=cfg.check_static_mutation,
        detect_port_leaks=cfg.detect_port_leaks,
        detect_check_then_act=cfg.detect_check_then_act,
        detect_fragile_asserts=cfg.detect_fragile_asserts,
        detect_temp_collisions=cfg.detect_temp_collisions,
        first_concurrent_step=cfg.first_concurrent_step,
        last_concurrent_step=cfg.last_concurrent_step,
        record_manifest=cfg.record_manifest,
        step_cost_ns=cfg.step_cost_ns,
        sleep_jitter_pct=cfg.sleep_jitter_pct,
        fail_on_unmanaged=cfg.fail_on_unmanaged,
        unmanaged_policy=cfg.unmanaged_policy,
        forced_step=cfg.forced_step,
        forced_tid=cfg.forced_tid,
        record_branch_points=cfg.record_branch_points,
        parent_events_path=cfg.parent_events_path,
        pass_fast=cfg.pass_fast,
        debug=cfg.debug,
        turbo_prefix_until_step=cfg.turbo_prefix_until_step,
        snapshot_keypoint_step=cfg.snapshot_keypoint_step,
        snapshot_control_pipe=cfg.snapshot_control_pipe,
        test_id=cfg.target,
        target_name=cfg.target,
        track_target_reached=True,
        target_bci_set=cfg.target_bci_set,
        use_stacklets=cfg.use_stacklets,
        probe_outcome_path=cfg.probe_outcome_path,
        probe_outcome_slot=cfg.probe_outcome_slot,
        checkpoint_step=checkpoint_step,
        checkpoint_callback=checkpoint_callback,
        sql_row_shuffle=cfg.sql_row_shuffle,
        detect_fs_case_mismatch=cfg.detect_fs_case_mismatch,
        check_obstruction_freedom=cfg.check_obstruction_freedom,
        tz_chaos=cfg.tz_chaos,
        locale_chaos=cfg.locale_chaos,
        fs_chaos=cfg.fs_chaos,
        dns_chaos=cfg.dns_chaos,
        net_record=cfg.net_record,
        net_replay=cfg.net_replay,
        net_replay_path=cfg.net_replay_path,
        net_replay_frames=cfg.net_replay_frames,
        replay_reseed_after_step=cfg.replay_reseed_after_step,
        replay_reseed_seed=cfg.replay_reseed_seed,
        propagate_children=cfg.propagate_children,
    )


def _peek_probe_outcome(
    config_path: str | Path, *, base_dir: Path | None = None
) -> tuple[Path, int] | None:
    """Best-effort extraction of (probeOutcomePath, probeOutcomeSlot) from config JSON or env."""
    eff_base = _resolve_worker_base_dir(base_dir)
    raw_path: Any = None
    raw_slot: Any = None
    try:
        raw = json.loads(resolve_base_path(config_path, eff_base).read_text(encoding="utf-8"))
        if isinstance(raw, dict):
            raw_path = raw.get("probeOutcomePath")
            raw_slot = raw.get("probeOutcomeSlot")
    except Exception:
        pass
    if raw_path is None:
        raw_path = os.environ.get("REWIND_PROBE_OUTCOME_PATH")
    po_str = str(raw_path).strip() if raw_path is not None else ""
    if not po_str:
        return None
    try:
        po_slot = 0 if raw_slot is None or (isinstance(raw_slot, str) and not raw_slot.strip()) else int(raw_slot)
    except (TypeError, ValueError):
        return None
    if po_slot < 0:
        return None
    return resolve_base_path(po_str, eff_base), po_slot


def _invalidate_cfg_probe_outcome(cfg: WorkerConfig) -> None:
    po_path = getattr(cfg, "probe_outcome_path", None)
    if po_path is not None and str(po_path).strip():
        try:
            po_slot = int(getattr(cfg, "probe_outcome_slot", 0))
        except (TypeError, ValueError):
            po_slot = -1
        if po_slot >= 0:
            invalidate_probe_outcome(po_path, slot_index=po_slot)


def execute_worker_config(cfg: WorkerConfig, *, write_result: bool = True) -> WorkerResult:
    """Execute a WorkerConfig under RewindSession and return its WorkerResult."""
    cfg = resolve_worker_config_paths(cfg)
    _invalidate_cfg_probe_outcome(cfg)
    try:
        _validate_protocol_version(cfg)
        ensure_supported_python()
    except (HarnessConfigError, RewindUnsupportedPythonError) as exc:
        sys.stderr.write(f"rewindpy.worker: {exc}\n")
        return _write_harness_error(
            cfg.run_dir,
            str(exc),
            write_result=write_result,
            target_reached=False,
            target_name=cfg.target,
        )

    # Install patches BEFORE importing any test/target code
    try:
        install_patches(
            virtual_cpus=cfg.virtual_cpus,
            timezone=cfg.timezone,
            locale=cfg.locale,
            granularity=cfg.granularity,
        )
    except Exception as exc:
        sys.stderr.write(f"rewindpy.worker: failed to install runtime patches: {exc}\n")
        return _write_harness_error(
            cfg.run_dir,
            f"Runtime patch error: {exc}",
            write_result=write_result,
            target_reached=False,
            target_name=cfg.target,
        )

    project_root = (cfg.project_root or Path.cwd()).resolve()
    with _temporary_chdir_root(project_root):
        if str(project_root) not in sys.path:
            sys.path.insert(0, str(project_root))

        try:
            target_fn, include_paths = _build_target_callable(cfg, project_root)
        except (Exception, SystemExit) as exc:
            detail = (
                f"target raised SystemExit({exc.code!r}) during loading"
                if isinstance(exc, SystemExit)
                else str(exc)
            )
            sys.stderr.write(f"rewindpy.worker: failed to load target {cfg.target!r}: {detail}\n")
            return _write_harness_error(
                cfg.run_dir,
                f"Target load error: {detail}",
                write_result=write_result,
                target_reached=False,
                target_name=cfg.target,
            )

        session = build_session_from_config(
            cfg,
            include_paths=include_paths,
            project_root=project_root,
        )
        had_order_env = "REWIND_TEST_ORDER_SEED" in os.environ
        prev_order_env = os.environ.get("REWIND_TEST_ORDER_SEED")
        if cfg.test_order_seed is not None:
            os.environ["REWIND_TEST_ORDER_SEED"] = str(cfg.test_order_seed)
        try:
            return session.run(target_fn, write_result=write_result)
        except HarnessConfigError as exc:
            sys.stderr.write(f"rewindpy.worker: {exc}\n")
            return _write_harness_error(
                cfg.run_dir,
                str(exc),
                write_result=write_result,
                target_reached=False,
                target_name=cfg.target,
            )
        finally:
            if cfg.test_order_seed is not None:
                if had_order_env and prev_order_env is not None:
                    os.environ["REWIND_TEST_ORDER_SEED"] = prev_order_env
                else:
                    os.environ.pop("REWIND_TEST_ORDER_SEED", None)


def main(argv: list[str] | None = None) -> int:
    base_dir = _resolve_worker_base_dir()
    config_path = os.environ.get("REWIND_CONFIG")
    if not config_path and argv:
        config_path = argv[0]
    if not config_path:
        sys.stderr.write("rewindpy.worker: REWIND_CONFIG environment variable is required\n")
        return 1

    resolved_config_path = resolve_base_path(config_path, base_dir)
    try:
        _validate_protocol_version()
        cfg = resolve_worker_config_paths(
            read_worker_config(resolved_config_path), base_dir
        )
    except Exception as exc:
        po_info = _peek_probe_outcome(resolved_config_path, base_dir=base_dir)
        if po_info is not None:
            try:
                invalidate_probe_outcome(po_info[0], slot_index=po_info[1])
            except Exception:
                pass
        run_dir = _peek_run_dir(resolved_config_path, base_dir=base_dir)
        _write_harness_error(run_dir, str(exc), write_result=True)
        sys.stderr.write(f"rewindpy.worker: {exc}\n")
        return 1

    ppid = resolve_parent_pid(fallback_ppid=_orig.orig_os_getppid())
    wall_ms = resolve_wall_timeout_ms(default_ms=120_000)
    watch_stdin = should_watch_stdin_eof(default_piped=True)
    control_fd = None
    if watch_stdin:
        # fd 0 is the parent's silent liveness pipe: move it to a private fd the target never sees and
        # give the target EOF on stdin (a test reading stdin must not block or steal sentinel bytes).
        from .scheduler import detach_stdin_sentinel

        control_fd = detach_stdin_sentinel()
    pw = ProcessWatchdog(
        parent_pids=(ppid,) if ppid is not None else (),
        wall_timeout_ms=wall_ms,
        watch_stdin=watch_stdin and control_fd is None,
        wall_grace_ms=2000 if wall_ms >= 5000 else 0,
        control_fd=control_fd,
    )
    set_active_process_watchdog(pw)
    try:
        try:
            result = execute_worker_config(cfg, write_result=True)
        except SystemExit as exc:
            msg = f"Target load error: target raised SystemExit({exc.code!r})"
            sys.stderr.write(f"rewindpy.worker: {msg}\n")
            result = _write_harness_error(
                cfg.run_dir,
                msg,
                write_result=True,
                target_reached=False,
                target_name=cfg.target,
            )
    finally:
        try:
            terminate_tracked_child_processes()
        except Exception:
            pass
        pw.stop()
        set_active_process_watchdog(None)
    return result.exit_code


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
