"""Worker entrypoint (`python -m rewindpy.worker`) invoked by rewindpy CLI."""

from __future__ import annotations

import ast
import contextlib
import contextvars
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
from pathlib import Path
from typing import Any, Callable, Iterator

from . import _orig
from .patch import install_patches
from .protocol import (
    SUPPORTED_CLI_PROTOCOL_VERSION,
    FailureInfo,
    HarnessConfigError,
    WorkerConfig,
    WorkerResult,
    read_worker_config,
    write_worker_result,
)
from .runtime import (
    RewindSession,
    RewindUnsupportedPythonError,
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


def _call_lifecycle_hook(inst: Any, attr_name: str, test_method: Any) -> None:
    """Invoke a pytest-style setup_method/teardown_method hook with or without test_method."""
    hook = getattr(inst, attr_name, None)
    if not callable(hook):
        return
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
    if accepts_positional:
        hook(test_method)
    else:
        hook()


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
    sys.modules[mod_name] = module
    try:
        spec.loader.exec_module(module)
    except Exception:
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
_STDLIB_TESTCASE_CALL_METHOD = unittest.TestCase._callTestMethod
_UNITTEST_GUARD_LOCK = _orig.orig_Lock()
_UNITTEST_GUARD_DEPTH = 0
_ORIG_TESTCASE_CALL_METHOD: Any = None
_UNITTEST_GUARD_SINK: contextvars.ContextVar[list[tuple[str, str]] | None] = (
    contextvars.ContextVar("_UNITTEST_GUARD_SINK", default=None)
)


class _UnsupportedUnittestMethodError(RuntimeError):
    """Raised when synchronous unittest.TestCase._callTestMethod gets coroutine/generator/asyncgen."""


def _unwrap_callable_target(fn: Any) -> Any:
    target = getattr(fn, "__func__", fn)
    while isinstance(target, functools.partial):
        target = target.func
    try:
        target = inspect.unwrap(target)
    except Exception:
        pass
    while isinstance(target, functools.partial):
        target = target.func
    return target


def _is_unsupported_sync_unittest_callable(method: Any) -> str | None:
    target = _unwrap_callable_target(method)
    if inspect.iscoroutinefunction(target):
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


def _record_guarded_unittest_rejection(test_id: str, msg: str) -> None:
    sink = _UNITTEST_GUARD_SINK.get()
    if sink is not None:
        sink.append((test_id, msg))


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
    orig_fn = _ORIG_TESTCASE_CALL_METHOD
    if orig_fn is None or orig_fn is _STDLIB_TESTCASE_CALL_METHOD:
        ret = method()
    else:
        ret = orig_fn(test_self, method)
    ret_kind = _is_unsupported_sync_unittest_return(ret)
    if ret_kind is not None:
        msg = (
            f"{_UNSUPPORTED_UNITTEST_PREFIX} {test_id} returned an unconsumed {ret_kind} "
            f"that unittest.TestCase._callTestMethod discards; use "
            f"unittest.IsolatedAsyncioTestCase or drive it synchronously"
        )
        _record_guarded_unittest_rejection(test_id, msg)
        raise _UnsupportedUnittestMethodError(msg)
    return ret


@contextlib.contextmanager
def _guard_sync_unittest_methods(
    sink: list[tuple[str, str]] | None = None,
) -> Iterator[None]:
    """Reject async/generator/asyncgen test methods only on ordinary sync unittest.TestCase."""
    global _UNITTEST_GUARD_DEPTH, _ORIG_TESTCASE_CALL_METHOD
    sink_token = _UNITTEST_GUARD_SINK.set(sink) if sink is not None else None
    with _UNITTEST_GUARD_LOCK:
        if _UNITTEST_GUARD_DEPTH == 0:
            _ORIG_TESTCASE_CALL_METHOD = unittest.TestCase._callTestMethod
            unittest.TestCase._callTestMethod = _guarded_call_test_method  # type: ignore[method-assign]
        _UNITTEST_GUARD_DEPTH += 1
    try:
        yield
    finally:
        try:
            with _UNITTEST_GUARD_LOCK:
                _UNITTEST_GUARD_DEPTH -= 1
                if _UNITTEST_GUARD_DEPTH == 0:
                    unittest.TestCase._callTestMethod = _ORIG_TESTCASE_CALL_METHOD  # type: ignore[method-assign]
                    _ORIG_TESTCASE_CALL_METHOD = None
        finally:
            if sink_token is not None:
                _UNITTEST_GUARD_SINK.reset(sink_token)


def _run_pytest_with_target_plugin(pytest_args: list[str], fallback_name: str) -> None:
    """Invoke pytest.main; the target counts as reached only when a test body ran to an outcome.

    Each item gets its own step/virtual-time budget (scheduler budget scope). After a scheduler
    abort no further item starts and the rest of pytest runs in cleanup-only mode; the abort
    stays the run's single result.
    """
    import pytest

    from .scheduler import get_active_scheduler

    class _TargetReachedPlugin:
        def __init__(self, fallback: str) -> None:
            self.fallback_name = fallback
            self.first_failure: str | None = None
            self.executed = 0
            self.skipped = 0
            self.first_skip: str | None = None
            self.unsupported_coro = 0
            self.first_unsupported_coro: str | None = None
            self._unsupported_coro_reports: set[int] = set()
            self.unsupported_unittest_errors: list[str] = []
            self._unsupported_unittest_reports: set[int] = set()
            self._guard_rejected: list[tuple[str, str]] = []
            self._seen_guard_rejected: int = 0
            self.selected: int | None = None
            self.deselected = 0
            self.not_found: str | None = None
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
            if isinstance(exc, pytest.UsageError) and "not found" in str(exc):
                self.not_found = str(exc).strip().splitlines()[0]

        def pytest_deselected(self, items: Any) -> None:
            self.deselected += len(items)

        def pytest_collection_finish(self, session: Any) -> None:
            self.selected = len(session.items)

        @pytest.hookimpl(tryfirst=True)
        def pytest_runtest_protocol(self, item: Any, nextitem: Any) -> None:
            sched = get_active_scheduler()
            begin = getattr(sched, "begin_budget_scope", None)
            if begin is not None:
                begin(getattr(item, "nodeid", None) or self.fallback_name)

        def pytest_runtest_logreport(self, report: Any) -> None:
            if id(report) in self._unsupported_unittest_reports:
                return
            wasxfail_msg = str(getattr(report, "wasxfail", "") or "")
            longrepr_msg = str(
                getattr(report, "longreprtext", "") or getattr(report, "longrepr", "") or ""
            )
            if report.when == "call" and (
                _UNSUPPORTED_UNITTEST_PREFIX in wasxfail_msg
                or _UNSUPPORTED_UNITTEST_PREFIX in longrepr_msg
            ):
                self._unsupported_unittest_reports.add(id(report))
                nodeid = getattr(report, "nodeid", None) or self.fallback_name
                detail = wasxfail_msg or longrepr_msg.strip().splitlines()[-1]
                self.unsupported_unittest_errors.append(f"{nodeid}: {detail}")
                return
            if report.when == "call" and getattr(report, "failed", False):
                if id(report) in self._unsupported_coro_reports:
                    return
                direct_msg = _is_unsupported_coroutine_call_failure(pytest_mod=pytest, report=report)
                if direct_msg is not None:
                    self.unsupported_coro += 1
                    if self.first_unsupported_coro is None:
                        nodeid = getattr(report, "nodeid", None) or self.fallback_name
                        self.first_unsupported_coro = f"{nodeid}: {direct_msg}"
                    return
            if report.when == "call" and (report.passed or report.failed or hasattr(report, "wasxfail")):
                # The call phase ran the body to an outcome (xfail/xpass also executed it).
                self.executed += 1
                mark_active_target_reached(getattr(report, "nodeid", None) or self.fallback_name)
            elif report.skipped and report.when in ("setup", "call"):
                self.skipped += 1
                if self.first_skip is None:
                    self.first_skip = _skip_reason(report)

        @pytest.hookimpl(tryfirst=True)
        def pytest_sessionfinish(self, session: Any) -> None:
            self._stop_after_abort(session)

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
            if getattr(rep, "when", None) == "call" and (
                len(self._guard_rejected) > self._seen_guard_rejected
                or isinstance(exc_val, _UnsupportedUnittestMethodError)
                or _UNSUPPORTED_UNITTEST_PREFIX in wasxfail_msg
                or _UNSUPPORTED_UNITTEST_PREFIX in longrepr_msg
            ):
                self._unsupported_unittest_reports.add(id(rep))
                nodeid = getattr(item, "nodeid", None) or self.fallback_name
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
                nodeid = getattr(item, "nodeid", None) or self.fallback_name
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

    plugin = _TargetReachedPlugin(fallback_name)
    saved_streams = _save_std_streams()
    try:
        with _guard_sync_unittest_methods(sink=plugin._guard_rejected):
            rc = pytest.main(
                [*base_args, *pytest_args],
                plugins=[plugin],
            )
    finally:
        _restore_std_streams(saved_streams)
    if plugin.aborted:
        return  # the scheduler's latched abort is the run's one result
    if plugin.unsupported_unittest_errors:
        if plugin.executed == 0:
            mark_active_target_not_reached(
                f"{fallback_name} (not run: {plugin.unsupported_unittest_errors[0]})"
            )
        raise RuntimeError("\n".join(plugin.unsupported_unittest_errors))
    not_found = rc == 4 and plugin.not_found is not None
    unsupported_coro_only = (
        rc != 0
        and plugin.unsupported_coro > 0
        and plugin.first_failure is None
        and plugin.executed == 0
    )
    if rc not in (0, 5) and not not_found and not unsupported_coro_only:
        if plugin.first_failure:
            raise AssertionError(f"{plugin.first_failure} (pytest exited with code {rc})")
        if plugin.unsupported_coro > 0:
            raise RuntimeError(
                f"pytest could not execute async def test(s) without an async plugin: "
                f"{plugin.first_unsupported_coro} (pytest exited with code {rc})"
            )
        raise AssertionError(f"pytest exited with code {rc}")
    if plugin.executed:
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
        self.unsupported_errors: list[tuple[Any, str]] = []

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
            mark_active_target_reached(test.id())

    def addSuccess(self, test: unittest.TestCase) -> None:
        self._record_executed(test)
        super().addSuccess(test)

    def addFailure(self, test: unittest.TestCase, err: Any) -> None:
        self._record_executed(test)
        super().addFailure(test, err)

    def addError(self, test: Any, err: Any) -> None:
        if self._is_unsupported_err(err):
            msg = str(err[1]) if len(err) >= 2 and err[1] is not None else "unsupported unittest method"
            self.unsupported_errors.append((test, msg))
            super().addError(test, err)
            return
        self._record_executed(test)
        super().addError(test, err)

    def addExpectedFailure(self, test: unittest.TestCase, err: Any) -> None:
        if self._is_unsupported_err(err):
            msg = str(err[1]) if len(err) >= 2 and err[1] is not None else "unsupported unittest method"
            self.unsupported_errors.append((test, msg))
            super().addExpectedFailure(test, err)
            return
        self._record_executed(test)
        super().addExpectedFailure(test, err)

    def addUnexpectedSuccess(self, test: unittest.TestCase) -> None:
        self._record_executed(test)
        super().addUnexpectedSuccess(test)

    def addSubTest(self, test: unittest.TestCase, subtest: Any, err: Any) -> None:
        self._record_executed(test)
        super().addSubTest(test, subtest, err)


def _finalize_unittest_result(result: _TargetTrackingTestResult | None, target: str) -> None:
    if result is None:
        why = "no test body ran"
        sys.stderr.write(f"rewindpy.worker: target not reached for {target}: {why}\n")
        mark_active_target_not_reached(f"{target} (not run: {why})")
        return
    if result.unsupported_errors:
        if result.executed == 0:
            first_msg = result.unsupported_errors[0][1]
            mark_active_target_not_reached(f"{target} (not run: {first_msg})")
        details = "\n".join(f"{test}: {msg}" for test, msg in result.unsupported_errors)
        raise RuntimeError(
            f"unsupported async/generator unittest method(s) for {target}:\n{details}"
        )
    if not result.wasSuccessful():
        parts = [f"{test}: {tb}" for test, tb in result.failures + result.errors]
        parts.extend(f"{test}: unexpected success" for test in result.unexpectedSuccesses)
        details = "\n".join(parts)
        raise AssertionError(f"unittest failed for {target}\n{details}")
    if result.executed > 0:
        return
    if result.skipped:
        first_reason = str(result.skipped[0][1]).strip() or "skipped"
        why = f"all {len(result.skipped)} selected tests were skipped: {first_reason}"
    else:
        why = "no test body ran"
    sys.stderr.write(f"rewindpy.worker: target not reached for {target}: {why}\n")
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
            if code not in (None, 0):
                raise RuntimeError(f"unittest exited with code {code} for {target}") from exc
            _finalize_unittest_result(captured_results[-1] if captured_results else None, target)
            return

    result = getattr(prog, "result", None) or (captured_results[-1] if captured_results else None)
    if result is None:
        raise RuntimeError(f"No unittest tests discovered for {target}")
    _finalize_unittest_result(result, target)


def _run_unittest_target(target: str, project_root: Path) -> None:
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
    if path.is_dir():
        suite = loader.discover(str(path))
    elif path.is_file():
        module = _load_module_from_path(path, project_root)
        suite = (loader.loadTestsFromName(".".join(selectors), module)
                 if selectors else loader.loadTestsFromModule(module))
    else:
        suite = loader.loadTestsFromName(".".join([name, *selectors]))
    if loader.errors:
        raise RuntimeError("\n".join(loader.errors))
    if not suite.countTestCases():
        raise RuntimeError(f"No unittest tests discovered for {target}")

    with _guard_sync_unittest_methods():
        result = unittest.TextTestRunner(
            stream=sys.stdout,
            verbosity=2,
            resultclass=_TargetTrackingTestResult,
        ).run(suite)
    _finalize_unittest_result(result, target)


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
            if not has_path_arg:
                with _temporary_chdir_root(project_root):
                    _run_pytest_with_target_plugin(pytest_args, cfg.target)
            else:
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
                mark_active_target_reached(target)
                runpy.run_path(str(script), run_name="__main__")
        finally:
            sys.argv = old_argv

    return run_script, include_paths


def _without_pytest(target: str, project_root: Path) -> tuple[Callable[[], Any], list[Path]]:
    parts = _split_nodeid(target)
    file_path = (project_root / parts[0]).resolve()
    include_paths = [project_root, file_path.parent]
    if len(parts) > 1 and file_path.is_file() and "[" not in parts[-1]:
        try:
            mod = _load_module_from_path(file_path, project_root)
            obj: Any = mod
            if len(parts) == 2:
                fn = getattr(obj, parts[1])
                if inspect.iscoroutinefunction(fn) and not inspect.signature(fn).parameters:
                    # RewindSession.run drives the returned coroutine with asyncio.run.
                    @functools.wraps(fn)
                    async def run_async_fn() -> Any:
                        mark_active_target_reached(target)
                        try:
                            return await fn()
                        except Exception:
                            _log_target_failure(target)
                            raise

                    return run_async_fn, include_paths
                if not isinstance(fn, type) and not inspect.iscoroutinefunction(fn):
                    sig = inspect.signature(fn)
                    if len(sig.parameters) == 0:
                        is_gen_fn = inspect.isgeneratorfunction(fn) or inspect.isasyncgenfunction(fn)

                        @functools.wraps(fn)
                        def run_fn() -> Any:
                            if not is_gen_fn:
                                mark_active_target_reached(target)
                            try:
                                ret = fn()
                                unconsumed = classify_unconsumed_target_return(ret)
                                if unconsumed is not None:
                                    mark_active_target_not_reached(
                                        f"{target} (not run: un-consumed {unconsumed})"
                                    )
                                return ret
                            except Exception:
                                _log_target_failure(target)
                                raise

                        return run_fn, include_paths
            elif len(parts) == 3:
                cls = getattr(obj, parts[1])
                if not (isinstance(cls, type) and issubclass(cls, unittest.TestCase)):
                    inst = cls()
                    method = getattr(inst, parts[2])
                    if inspect.iscoroutinefunction(method) and not inspect.signature(method).parameters:
                        async def run_async_method() -> Any:
                            _call_lifecycle_hook(inst, "setup_method", method)
                            mark_active_target_reached(target)
                            try:
                                return await method()
                            except Exception:
                                _log_target_failure(target)
                                raise
                            finally:
                                _call_lifecycle_hook(inst, "teardown_method", method)

                        return run_async_method, include_paths
                    if not inspect.iscoroutinefunction(method):
                        sig = inspect.signature(method)
                        if len(sig.parameters) == 0:
                            is_gen_fn = inspect.isgeneratorfunction(method) or inspect.isasyncgenfunction(method)

                            def run_method() -> Any:
                                _call_lifecycle_hook(inst, "setup_method", method)
                                if not is_gen_fn:
                                    mark_active_target_reached(target)
                                try:
                                    ret = method()
                                    if inspect.iscoroutine(ret):
                                        import asyncio

                                        ret = asyncio.run(ret)
                                    unconsumed = classify_unconsumed_target_return(ret)
                                    if unconsumed is not None:
                                        mark_active_target_not_reached(
                                            f"{target} (not run: un-consumed {unconsumed})"
                                        )
                                    return ret
                                except Exception:
                                    _log_target_failure(target)
                                    raise
                                finally:
                                    _call_lifecycle_hook(inst, "teardown_method", method)

                            return run_method, include_paths
        except ImportError:
            pass

    return lambda: _run_unittest_target(target, project_root), include_paths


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


def _peek_run_dir(config_path: str | Path) -> Path:
    """Best-effort extraction of runDir from a worker config path, falling back to its parent."""
    path = Path(config_path)
    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
        if isinstance(raw, dict):
            run_dir = raw.get("runDir")
            if isinstance(run_dir, str) and run_dir.strip():
                return Path(run_dir)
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


def execute_worker_config(cfg: WorkerConfig, *, write_result: bool = True) -> WorkerResult:
    """Execute a WorkerConfig under RewindSession and return its WorkerResult."""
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
    if str(project_root) not in sys.path:
        sys.path.insert(0, str(project_root))

    try:
        target_fn, include_paths = _build_target_callable(cfg, project_root)
    except Exception as exc:
        sys.stderr.write(f"rewindpy.worker: failed to load target {cfg.target!r}: {exc}\n")
        return _write_harness_error(
            cfg.run_dir,
            f"Target load error: {exc}",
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
    config_path = os.environ.get("REWIND_CONFIG")
    if not config_path and argv:
        config_path = argv[0]
    if not config_path:
        sys.stderr.write("rewindpy.worker: REWIND_CONFIG environment variable is required\n")
        return 1

    try:
        _validate_protocol_version()
        cfg = read_worker_config(config_path)
    except Exception as exc:
        run_dir = _peek_run_dir(config_path)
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
        result = execute_worker_config(cfg, write_result=True)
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
