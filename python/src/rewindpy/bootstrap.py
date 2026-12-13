"""Auto-patch bootstrap and session receipt writer for rewindpy.

PYTEST_DONT_REWRITE
"""

from __future__ import annotations

import atexit
from dataclasses import dataclass, field
import json
import os
from pathlib import Path
import runpy
import shutil
import sys
import tempfile
import traceback
from typing import TYPE_CHECKING, Any, Mapping

from .protocol import VALID_STRATEGIES, normalize_preempt_on

if TYPE_CHECKING:
    from .runtime import RewindSession

SESSION_REPORT_SCHEMA = "rewind-session-report/v1"

_TRUTHY_VALUES = ("1", "true", "yes", "on")

_active_handle: BootstrapHandle | None = None
_active_pid: int | None = None
_atexit_registered: bool = False


def _resolve_env(env: Mapping[str, str] | None) -> Mapping[str, str]:
    return os.environ if env is None else env


def is_auto_patch_enabled(env: Mapping[str, str] | None = None) -> bool:
    """Return True if REWINDPY_AUTO_PATCH is set to a truthy value."""
    source = _resolve_env(env)
    raw = source.get("REWINDPY_AUTO_PATCH", "")
    return str(raw).strip().lower() in _TRUTHY_VALUES


def _parse_int_env(source: Mapping[str, str], name: str, default: int) -> int:
    raw = source.get(name)
    if raw is None or not str(raw).strip():
        return default
    try:
        return int(str(raw).strip(), 10)
    except ValueError as exc:
        raise ValueError(f"{name} must be an integer, got {raw!r}") from exc


def _parse_strategy(source: Mapping[str, str]) -> str:
    raw = source.get("REWIND_STRATEGY")
    strategy = str(raw).strip().lower() if raw is not None else "pct"
    if not strategy:
        strategy = "pct"
    if strategy == "pct_sync":
        strategy = "pct-sync"
    if strategy not in VALID_STRATEGIES:
        raise ValueError(
            f"Unsupported REWIND_STRATEGY {strategy!r}; expected one of {', '.join(VALID_STRATEGIES)}"
        )
    return strategy


def _parse_report_path(source: Mapping[str, str]) -> Path | None:
    raw = source.get("REWIND_SESSION_REPORT")
    if raw is None or not str(raw).strip():
        return None
    return Path(str(raw).strip())


def _build_report_dict(
    *,
    seed: int,
    strategy: str,
    sessions_started: int,
    sessions_ended: int,
    status_counts: Mapping[str, int],
    active: bool,
) -> dict[str, Any]:
    return {
        "schema": SESSION_REPORT_SCHEMA,
        "runtime": "python",
        "activationRequested": True,
        "activated": True,
        "seed": seed,
        "strategy": strategy,
        "sessionsStarted": sessions_started,
        "sessionsEnded": sessions_ended,
        "statusCounts": dict(status_counts),
        "unmanagedTestStarts": 0,
        "unmanagedTests": [],
        "integrations": {"rewindpyBootstrap": "active" if active else "completed"},
    }


def write_session_report(path: str | Path, report: dict[str, Any]) -> Path:
    """Write a session report JSON file atomically via a temp file in the same directory."""
    target = Path(path)
    target.parent.mkdir(parents=True, exist_ok=True)
    tmp_path: str | None = None
    try:
        with tempfile.NamedTemporaryFile(
            mode="w",
            encoding="utf-8",
            dir=target.parent,
            prefix=f".{target.name}.",
            suffix=".tmp",
            delete=False,
        ) as tmp:
            tmp_path = tmp.name
            json.dump(report, tmp, indent=2)
            tmp.write("\n")
            tmp.flush()
            os.fsync(tmp.fileno())
        os.replace(tmp_path, target)
        tmp_path = None
    finally:
        if tmp_path is not None:
            try:
                os.unlink(tmp_path)
            except OSError:
                pass
    return target


@dataclass
class BootstrapHandle:
    """State and activation receipt handle for an env-activated RewindSession."""

    seed: int
    strategy: str
    session: RewindSession
    report_path: Path | None
    run_dir: Path
    owns_run_dir: bool
    active: bool = True
    sessions_started: int = 1
    sessions_ended: int = 0
    status_counts: dict[str, int] = field(default_factory=dict)

    def build_report(self) -> dict[str, Any]:
        """Build a JSON-serializable report matching BazelSessionReport."""
        return _build_report_dict(
            seed=self.seed,
            strategy=self.strategy,
            sessions_started=self.sessions_started,
            sessions_ended=self.sessions_ended,
            status_counts=self.status_counts,
            active=self.active,
        )


def get_active_bootstrap() -> BootstrapHandle | None:
    """Return the active BootstrapHandle for this process, or None."""
    if _active_handle is None or not _active_handle.active or _active_pid != os.getpid():
        return None
    return _active_handle


def activate_from_env(env: Mapping[str, str] | None = None) -> BootstrapHandle | None:
    """Activate deterministic rewindpy scheduling from environment variables."""
    global _active_handle, _active_pid, _atexit_registered

    existing = get_active_bootstrap()
    if existing is not None:
        return existing

    source = _resolve_env(env)
    if not is_auto_patch_enabled(source):
        return None

    seed = _parse_int_env(source, "REWIND_SEED", 0)
    strategy = _parse_strategy(source)
    depth = _parse_int_env(source, "REWIND_DEPTH", 3)
    max_steps = _parse_int_env(source, "REWIND_MAX_STEPS", 100_000)
    preempt_on = normalize_preempt_on(source.get("REWIND_PREEMPT_ON"))
    report_path = _parse_report_path(source)

    from .runtime import RewindSession
    from .scheduler import get_active_scheduler

    if get_active_scheduler() is not None:
        if report_path is not None:
            write_session_report(
                report_path,
                _build_report_dict(
                    seed=seed,
                    strategy=strategy,
                    sessions_started=1,
                    sessions_ended=0,
                    status_counts={},
                    active=True,
                ),
            )
        return None

    raw_run_dir = source.get("REWIND_RUN_DIR")
    if raw_run_dir is not None and str(raw_run_dir).strip():
        run_dir = Path(str(raw_run_dir).strip())
        run_dir.mkdir(parents=True, exist_ok=True)
        owns_run_dir = False
    else:
        run_dir = Path(tempfile.mkdtemp(prefix="rewindpy-bootstrap-"))
        owns_run_dir = True

    session = RewindSession(
        run_dir=run_dir,
        mode="run",
        strategy=strategy,
        seed=seed,
        depth=depth,
        max_steps=max_steps,
        preempt_on=preempt_on,
        exit_on_hang=False,
        suppress_exceptions=False,
        pass_fast=owns_run_dir,
        record_manifest=False,
    )
    try:
        session.__enter__()
    except BaseException:
        if owns_run_dir:
            shutil.rmtree(run_dir, ignore_errors=True)
        raise

    handle = BootstrapHandle(
        seed=seed,
        strategy=strategy,
        session=session,
        report_path=report_path,
        run_dir=run_dir,
        owns_run_dir=owns_run_dir,
    )
    _active_handle = handle
    _active_pid = os.getpid()

    if report_path is not None:
        write_session_report(report_path, handle.build_report())

    if not _atexit_registered:
        atexit.register(deactivate)
        _atexit_registered = True

    return handle


def _deactivate(
    exc_type: Any = None,
    exc_val: BaseException | None = None,
    exc_tb: Any = None,
) -> dict[str, Any] | None:
    global _active_handle, _active_pid

    handle = get_active_bootstrap()
    if handle is None:
        return None

    exit_exc: BaseException | None = None
    try:
        handle.session.__exit__(exc_type, exc_val, exc_tb)
    except BaseException as exc:
        exit_exc = exc
    finally:
        result = getattr(handle.session, "result", None)
        status = getattr(result, "status", None) or (
            "fail" if (exc_val is not None or exit_exc is not None) else "pass"
        )
        handle.sessions_ended = 1
        handle.status_counts[status] = handle.status_counts.get(status, 0) + 1
        handle.active = False
        report = handle.build_report()
        if handle.report_path is not None:
            write_session_report(handle.report_path, report)
        if handle.owns_run_dir:
            shutil.rmtree(handle.run_dir, ignore_errors=True)
        if _active_handle is handle:
            _active_handle = None
            _active_pid = None

    if exit_exc is not None:
        raise exit_exc
    return report


def deactivate() -> dict[str, Any] | None:
    """Close the active bootstrap session, update its receipt, and clean up ephemeral artifacts."""
    return _deactivate()


def main(argv: list[str] | None = None) -> int:
    """CLI entrypoint: ``python -m rewindpy.bootstrap (<script.py> | -m <mod> | -c <code>) [args...]``."""
    args = list(sys.argv[1:] if argv is None else argv)
    if not args or args[0] in ("-h", "--help"):
        is_help = bool(args and args[0] in ("-h", "--help"))
        stream = sys.stdout if is_help else sys.stderr
        print(
            "usage: python -m rewindpy.bootstrap (<script.py> | -m <module> | -c <code>) [args...]",
            file=stream,
        )
        return 0 if is_help else 2

    mode = "script"
    target = args[0]
    target_args = args[1:]
    if args[0] == "-m":
        if len(args) < 2:
            print("rewindpy.bootstrap: -m requires a module name", file=sys.stderr)
            return 2
        mode = "module"
        target = args[1]
        target_args = args[2:]
    elif args[0] == "-c":
        if len(args) < 2:
            print("rewindpy.bootstrap: -c requires a code string", file=sys.stderr)
            return 2
        mode = "code"
        target = args[1]
        target_args = args[2:]
    elif args[0].startswith("-"):
        print(f"rewindpy.bootstrap: unrecognized option {args[0]!r}", file=sys.stderr)
        return 2

    env = dict(os.environ)
    if "REWINDPY_AUTO_PATCH" not in env or not env["REWINDPY_AUTO_PATCH"].strip():
        env["REWINDPY_AUTO_PATCH"] = "1"

    prev_argv = sys.argv[:]
    prev_sys_path: list[str] | None = None
    exit_code = 0
    exc_info: tuple[Any, BaseException | None, Any] = (None, None, None)

    activate_from_env(env)
    try:
        if mode == "code":
            sys.argv = ["-c", *target_args]
            prev_sys_path = sys.path[:]
            if "" not in sys.path:
                sys.path.insert(0, "")
            exec(
                compile(target, "<string>", "exec"),
                {"__name__": "__main__", "__package__": None},
            )
        elif mode == "module":
            sys.argv = [target, *target_args]
            prev_sys_path = sys.path[:]
            if "" not in sys.path:
                sys.path.insert(0, "")
            runpy.run_module(target, run_name="__main__", alter_sys=True)
        else:
            sys.argv = [target, *target_args]
            prev_sys_path = sys.path[:]
            script_dir = str(Path(target).resolve().parent)
            if script_dir not in sys.path:
                sys.path.insert(0, script_dir)
            runpy.run_path(target, run_name="__main__")
    except SystemExit as exc:
        code = exc.code
        if code is None:
            exit_code = 0
        elif isinstance(code, int):
            exit_code = code
        else:
            print(code, file=sys.stderr)
            exit_code = 1
        if exit_code != 0:
            exc_info = (type(exc), exc, exc.__traceback__)
    except BaseException as exc:
        traceback.print_exc()
        exit_code = 1
        exc_info = (type(exc), exc, exc.__traceback__)
    finally:
        sys.argv = prev_argv
        if prev_sys_path is not None:
            sys.path[:] = prev_sys_path
        _deactivate(*exc_info)

    return exit_code


if __name__ == "__main__":
    raise SystemExit(main())
