"""Persistent fork-based worker server (`python -m rewindpy.fork_server`)."""

from __future__ import annotations

import argparse
import gc
import importlib
import json
import os
import select
import signal
import sys
import threading
from contextlib import redirect_stdout
from pathlib import Path
from typing import Any, Iterator, Sequence, TextIO

from . import _orig
from .patch import install_patches, is_patched, uninstall_patches
from .prng import python_hash_seed
from .protocol import (
    FailureInfo,
    HarnessConfigError,
    WorkerConfig,
    WorkerResult,
    read_worker_config,
    write_worker_result,
)
from .runtime import ensure_supported_python
from .scheduler import (
    ProcessWatchdog,
    resolve_parent_pid,
    resolve_wall_timeout_ms,
    set_active_process_watchdog,
)

try:
    from .scheduler import terminate_tracked_child_processes
except ImportError:
    def terminate_tracked_child_processes() -> int:
        return 0
from .worker import _load_module_from_path, _split_nodeid, execute_worker_config


def _has_background_threads() -> bool:
    """Return True if any non-main OS thread is currently alive."""
    return _orig.orig_active_count() > 1 or len(_orig.orig_enumerate()) > 1


def _can_fork(allow_fork: bool = True) -> bool:
    """Return True if os.fork() is available, permitted, and single-threaded."""
    return (
        allow_fork
        and hasattr(os, "fork")
        and os.name == "posix"
        and not _has_background_threads()
    )


def _write_json_line(out_stream: TextIO, payload: dict[str, Any]) -> None:
    """Write a single JSON line and flush immediately."""
    out_stream.write(json.dumps(payload, separators=(",", ":")) + "\n")
    out_stream.flush()


def _write_worker_config_atomic(path: Path, payload: dict[str, Any]) -> None:
    """Write .worker_config.json atomically using unpatched stdlib primitives."""
    _orig.orig_os_makedirs(path.parent, exist_ok=True)
    tmp = path.with_suffix(".json.tmp")
    with _orig.orig_builtins_open(tmp, "w", encoding="utf-8", newline="\n") as fp:
        fp.write(json.dumps(payload, indent=2) + "\n")
    _orig.orig_os_replace(tmp, path)


def _preimport_target_hints(target_hints: Sequence[str], project_root: Path) -> None:
    """Pre-import pytest and any target hint modules/files once before forking."""
    try:
        import pytest  # noqa: F401
    except Exception:
        pass

    for raw_hint in target_hints:
        hint = str(raw_hint).strip()
        if not hint:
            continue
        file_part = _split_nodeid(hint)[0].strip()
        if not file_part:
            continue
        try:
            cand = Path(file_part)
            resolved = cand.resolve() if cand.is_absolute() else (project_root / cand).resolve()
            if resolved.is_file() and resolved.suffix == ".py":
                _load_module_from_path(resolved, project_root)
                continue
            if "::" not in hint and os.sep not in file_part and "/" not in file_part:
                importlib.import_module(file_part)
        except Exception:
            # Target hints are best-effort warmups; ignore unimportable hints gracefully.
            continue


def _extract_run_dir_from_request(raw: dict[str, Any]) -> Path | None:
    """Best-effort extraction of runDir from a RunRequest for harness_error reporting."""
    cfg_obj = raw.get("config")
    if isinstance(cfg_obj, dict):
        run_dir = cfg_obj.get("runDir")
        if isinstance(run_dir, str) and run_dir.strip():
            return Path(run_dir)
    run_dir = raw.get("runDir")
    if isinstance(run_dir, str) and run_dir.strip():
        return Path(run_dir)
    cfg_path_raw = raw.get("configPath")
    if isinstance(cfg_path_raw, str) and cfg_path_raw.strip():
        cfg_path = Path(cfg_path_raw)
        try:
            parsed = json.loads(cfg_path.read_text(encoding="utf-8"))
            if isinstance(parsed, dict):
                rd = parsed.get("runDir")
                if isinstance(rd, str) and rd.strip():
                    return Path(rd)
        except Exception:
            pass
        if cfg_path.parent.is_dir():
            return cfg_path.parent
    return None


def _write_harness_error_result(run_dir: Path, message: str) -> None:
    """Write .worker_result.json with status='harness_error' if config validation fails."""
    err_res = WorkerResult(
        status="harness_error",
        exit_code=1,
        steps=0,
        virtual_time_ns=0,
        event_count=0,
        event_hash="sha256:" + "0" * 64,
        failure=FailureInfo(kind="harness_error", message=message),
    )
    try:
        write_worker_result(run_dir / ".worker_result.json", err_res)
    except Exception:
        pass


def _parse_run_request(raw: dict[str, Any]) -> tuple[Path, WorkerConfig, dict[str, str]]:
    """Parse RunRequest into (config_path, WorkerConfig, extra_env)."""
    extra_env_raw = raw.get("env")
    extra_env: dict[str, str] = {}
    if isinstance(extra_env_raw, dict):
        extra_env = {str(k): str(v) for k, v in extra_env_raw.items() if v is not None}

    if "configPath" in raw:
        cfg_path = Path(str(raw["configPath"]))
        return cfg_path, read_worker_config(cfg_path), extra_env

    if isinstance(raw.get("config"), dict):
        cfg_dict = dict(raw["config"])
        for opt_key in (
            "parentSchedulePath",
            "parentEventsPath",
            "forkFromStep",
            "forcedStep",
            "forcedTid",
            "turboPrefixUntilStep",
            "snapshotKeypointStep",
            "snapshotControlPipe",
            "passFast",
            "firstConcurrentStep",
            "lastConcurrentStep",
        ):
            if opt_key not in cfg_dict and opt_key in raw:
                cfg_dict[opt_key] = raw[opt_key]
    elif "runDir" in raw and ("target" in raw or "runId" in raw):
        cfg_dict = dict(raw)
    else:
        raise ValueError("RunRequest must specify 'configPath', 'config', or inline WorkerConfig fields")

    run_dir_raw = cfg_dict.get("runDir")
    if not run_dir_raw:
        raise ValueError("Inline WorkerConfig is missing 'runDir'")
    cfg_path = Path(str(run_dir_raw)) / ".worker_config.json"
    _write_worker_config_atomic(cfg_path, cfg_dict)
    return cfg_path, read_worker_config(cfg_path), extra_env


def _read_or_write_crash_result(cfg: WorkerConfig, message: str) -> dict[str, Any]:
    """Load .worker_result.json if present, or write/return a synthetic crash error result."""
    result_path = cfg.run_dir / ".worker_result.json"
    if result_path.is_file():
        return json.loads(result_path.read_text(encoding="utf-8"))
    err_res = WorkerResult(
        status="error",
        exit_code=1,
        steps=0,
        virtual_time_ns=0,
        event_count=0,
        event_hash="sha256:" + "0" * 64,
        failure=FailureInfo(kind="exception", message=message),
    )
    write_worker_result(result_path, err_res)
    return err_res.to_dict()


def _build_run_response(mode: str, cfg: WorkerConfig, pid: int, result_dict: dict[str, Any]) -> dict[str, Any]:
    """Assemble standardized JSON RPC response for a completed run."""
    result_path = cfg.run_dir / ".worker_result.json"
    manifest_path = cfg.run_dir / "manifest.json"
    return {
        "ok": True,
        "mode": mode,
        "runId": cfg.run_id,
        "pid": pid,
        "resultPath": str(result_path),
        "manifestPath": str(manifest_path) if manifest_path.is_file() else None,
        **result_dict,
    }


def _redirect_child_fds(run_dir: Path) -> None:
    """Redirect fd 0/1/2 and sys.stdin/sys.stdout/sys.stderr in forked child."""
    _orig.orig_os_makedirs(run_dir, exist_ok=True)
    in_fd = _orig.orig_os_open(os.devnull, os.O_RDONLY)
    stdout_log = run_dir / "worker.stdout.log"
    stderr_log = run_dir / "worker.stderr.log"
    out_fd = _orig.orig_os_open(str(stdout_log), os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o644)
    err_fd = _orig.orig_os_open(str(stderr_log), os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o644)
    os.dup2(in_fd, 0)
    os.dup2(out_fd, 1)
    os.dup2(err_fd, 2)
    if in_fd > 2:
        os.close(in_fd)
    if out_fd > 2:
        os.close(out_fd)
    if err_fd > 2:
        os.close(err_fd)
    sys.stdin = os.fdopen(0, "r", encoding="utf-8", closefd=False)
    sys.stdout = os.fdopen(1, "w", encoding="utf-8", closefd=False)
    sys.stderr = os.fdopen(2, "w", encoding="utf-8", closefd=False)
    sys.__stdin__ = sys.stdin
    sys.__stdout__ = sys.stdout
    sys.__stderr__ = sys.stderr


def _apply_extra_env_to_cfg(cfg: WorkerConfig, cfg_path: Path | None, extra_env: dict[str, str]) -> WorkerConfig:
    if extra_env and cfg_path is not None and cfg_path.is_file():
        return read_worker_config(cfg_path)
    return cfg


def _execute_forked(
    cfg: WorkerConfig,
    extra_env: dict[str, str],
    out_stream: TextIO,
    *,
    cfg_path: Path | None = None,
) -> dict[str, Any]:
    """Fork a clean copy-on-write child to execute cfg and await its result."""
    sys.stdout.flush()
    sys.stderr.flush()
    if out_stream is not sys.stdout:
        out_stream.flush()

    was_patched = is_patched()
    if was_patched:
        # Ensure CPython's os.register_at_fork handlers (e.g. threading._after_fork)
        # recreate internal stdlib locks with unpatched OS primitives.
        uninstall_patches()
    try:
        pid = os.fork()
    except BaseException:
        if was_patched:
            install_patches()
        raise

    eff_cfg = cfg
    if pid == 0:
        exit_code = 1
        set_active_process_watchdog(None)
        child_pw: ProcessWatchdog | None = None
        try:
            for key, val in extra_env.items():
                os.environ[key] = val
            pythonpath = extra_env.get("PYTHONPATH")
            if pythonpath:
                for entry in reversed(pythonpath.split(os.pathsep)):
                    if entry and entry not in sys.path:
                        sys.path.insert(0, entry)
            eff_cfg = _apply_extra_env_to_cfg(cfg, cfg_path, extra_env)
            if hasattr(threading, "_active_limbo_lock"):
                threading._active_limbo_lock = _orig.orig_RLock()  # type: ignore[attr-defined]
            child_wall_ms = resolve_wall_timeout_ms(default_ms=120_000)
            child_pw = ProcessWatchdog(
                parent_pids=tuple(
                    p for p in (resolve_parent_pid(), _orig.orig_os_getppid()) if p and p > 0
                ),
                wall_timeout_ms=child_wall_ms,
                watch_stdin=False,
                wall_grace_ms=2000 if child_wall_ms >= 5000 else 0,
            )
            set_active_process_watchdog(child_pw)
            install_patches(
                virtual_cpus=eff_cfg.virtual_cpus,
                timezone=eff_cfg.timezone,
                locale=eff_cfg.locale,
                granularity=eff_cfg.granularity,
            )
            _redirect_child_fds(eff_cfg.run_dir)
            os.environ["PYTHONHASHSEED"] = str(python_hash_seed(eff_cfg.seed))
            _orig.orig_random_inst.seed(eff_cfg.seed)
            res = execute_worker_config(eff_cfg, write_result=True)
            exit_code = res.exit_code
        except BaseException as exc:
            try:
                sys.stderr.write(f"rewindpy.fork_server child error: {exc}\n")
                _read_or_write_crash_result(eff_cfg, f"Forked child error: {exc}")
            except BaseException:
                pass
            exit_code = 1
        finally:
            try:
                terminate_tracked_child_processes()
            except BaseException:
                pass
            if child_pw is not None:
                try:
                    child_pw.stop()
                except BaseException:
                    pass
            set_active_process_watchdog(None)
            try:
                sys.stdout.flush()
                sys.stderr.flush()
            except BaseException:
                pass
            os._exit(exit_code)

    if was_patched:
        install_patches()

    wait_status = -1
    reaped = False
    try:
        while True:
            try:
                _, wait_status = os.waitpid(pid, 0)
                reaped = True
                break
            except InterruptedError:
                continue
    finally:
        if not reaped:
            try:
                _orig.orig_os_kill(pid, signal.SIGKILL)
            except OSError:
                pass
            while True:
                try:
                    os.waitpid(pid, 0)
                    break
                except InterruptedError:
                    continue
                except ChildProcessError:
                    break
        while True:
            try:
                wpid, _ = os.waitpid(-1, os.WNOHANG)
                if wpid == 0:
                    break
            except ChildProcessError:
                break

    result_dict = _read_or_write_crash_result(
        eff_cfg,
        f"Forked worker pid={pid} exited unexpectedly (wait_status={wait_status}) without writing .worker_result.json",
    )
    return _build_run_response("fork", eff_cfg, pid, result_dict)


def _execute_in_process(
    cfg: WorkerConfig,
    extra_env: dict[str, str],
    *,
    cfg_path: Path | None = None,
) -> dict[str, Any]:
    """Execute cfg in-process when os.fork is unavailable and no background threads exist."""
    _orig.orig_os_makedirs(cfg.run_dir, exist_ok=True)
    updates = dict(extra_env)
    updates["PYTHONHASHSEED"] = str(python_hash_seed(cfg.seed))
    saved_env: dict[str, str | None] = {k: os.environ.get(k) for k in updates}
    for key, val in updates.items():
        os.environ[key] = val

    eff_cfg = _apply_extra_env_to_cfg(cfg, cfg_path, extra_env)
    _orig.orig_random_inst.seed(eff_cfg.seed)
    orig_stdout = sys.stdout
    orig_stderr = sys.stderr
    try:
        with (
            _orig.orig_builtins_open(eff_cfg.run_dir / "worker.stdout.log", "w", encoding="utf-8") as log_out,
            _orig.orig_builtins_open(eff_cfg.run_dir / "worker.stderr.log", "w", encoding="utf-8") as log_err,
        ):
            sys.stdout = log_out
            sys.stderr = log_err
            try:
                res = execute_worker_config(eff_cfg, write_result=True)
            finally:
                sys.stdout = orig_stdout
                sys.stderr = orig_stderr
    finally:
        for key, prev in saved_env.items():
            if prev is None:
                os.environ.pop(key, None)
            else:
                os.environ[key] = prev

    return _build_run_response("in_process_fallback", eff_cfg, os.getpid(), res.to_dict())


def _execute_subprocess(
    cfg_path: Path,
    cfg: WorkerConfig,
    extra_env: dict[str, str],
    default_root: Path,
) -> dict[str, Any]:
    """Spawn a fresh python -m rewindpy.worker subprocess when background threads are active."""
    _orig.orig_os_makedirs(cfg.run_dir, exist_ok=True)
    sub_env = dict(os.environ)
    sub_env.update(extra_env)
    sub_env["REWIND_CONFIG"] = str(cfg_path)
    sub_env["PYTHONHASHSEED"] = str(python_hash_seed(cfg.seed))
    sub_env.setdefault("REWIND_PARENT_PID", str(os.getpid()))
    sub_env["REWIND_STDIN_SENTINEL"] = "0"
    cwd = str((cfg.project_root or default_root).resolve())

    with (
        _orig.orig_builtins_open(cfg.run_dir / "worker.stdout.log", "w", encoding="utf-8") as log_out,
        _orig.orig_builtins_open(cfg.run_dir / "worker.stderr.log", "w", encoding="utf-8") as log_err,
    ):
        proc = _orig.orig_Popen(
            [sys.executable, "-m", "rewindpy.worker"],
            env=sub_env,
            cwd=cwd,
            stdin=_orig.orig_DEVNULL,
            stdout=log_out,
            stderr=log_err,
        )
        rc = proc.wait()

    result_dict = _read_or_write_crash_result(
        cfg,
        f"Subprocess worker pid={proc.pid} exited with code {rc} without writing .worker_result.json",
    )
    return _build_run_response("subprocess_fallback", cfg, proc.pid, result_dict)


def _rpc_lines(stream: TextIO, parent_pids: Sequence[int], initial_ppid: int | None) -> Iterator[str]:
    try:
        fd = stream.fileno()
    except (AttributeError, OSError, ValueError):
        yield from iter(stream.readline, "")
        return

    # TextIOWrapper.readline can buffer a second request, hiding it from select.
    pending = bytearray()
    while True:
        try:
            ready, _, _ = select.select([fd], [], [], 0.25)
        except InterruptedError:
            continue
        except (OSError, ValueError):
            return
        if not ready:
            if initial_ppid is not None and _orig.orig_os_getppid() != initial_ppid:
                return
            for pid in parent_pids:
                try:
                    _orig.orig_os_kill(pid, 0)
                except ProcessLookupError:
                    return
                except PermissionError:
                    pass
            continue
        chunk = _orig.orig_os_read(fd, 65536)
        lines = chunk.split(b"\n")
        pending.extend(lines[0])
        if len(lines) > 1 or not chunk:
            yield pending.decode("utf-8")
            pending.clear()
            for line in lines[1:-1]:
                yield line.decode("utf-8")
            pending.extend(lines[-1])
        if not chunk:
            return


def serve(
    stdin: TextIO | None = None,
    stdout: TextIO | None = None,
    *,
    target_hints: Sequence[str] = (),
    project_root: str | Path | None = None,
    allow_fork: bool = True,
    parent_pids: Sequence[int] = (),
    initial_ppid: int | None = None,
) -> int:
    """Run newline-delimited JSON RPC fork server loop on stdin/stdout."""
    in_stream = stdin if stdin is not None else sys.stdin
    out_stream = stdout if stdout is not None else sys.stdout

    ensure_supported_python()
    initial_patched = is_patched()
    install_patches()
    frozen = False

    try:
        resolved_root = (Path(project_root) if project_root else Path.cwd()).resolve()
        if str(resolved_root) not in sys.path:
            sys.path.insert(0, str(resolved_root))
        with redirect_stdout(sys.stderr):
            _preimport_target_hints(target_hints, resolved_root)
        if allow_fork:
            uninstall_patches()
            if hasattr(gc, "freeze"):
                gc.collect()
                gc.freeze()
                frozen = True

        for raw_line in _rpc_lines(in_stream, parent_pids, initial_ppid):
            line = raw_line.strip()
            if not line:
                continue

            try:
                raw = json.loads(line)
                if not isinstance(raw, dict):
                    raise ValueError("RPC request must be a JSON object")
            except Exception as exc:
                _write_json_line(out_stream, {"ok": False, "error": f"Invalid request JSON: {exc}"})
                continue

            req_type = raw.get("type") or raw.get("op")
            if req_type == "ping":
                _write_json_line(
                    out_stream,
                    {
                        "ok": True,
                        "type": "pong",
                        "pid": os.getpid(),
                        "canFork": _can_fork(allow_fork=allow_fork),
                    },
                )
                continue

            if req_type == "shutdown":
                _write_json_line(out_stream, {"ok": True, "type": "shutdown"})
                return 0

            if req_type not in (None, "run"):
                _write_json_line(out_stream, {"ok": False, "error": f"Unknown request type: {req_type!r}"})
                continue

            try:
                cfg_path, cfg, extra_env = _parse_run_request(raw)
            except HarnessConfigError as exc:
                run_dir = _extract_run_dir_from_request(raw)
                if run_dir is not None:
                    _write_harness_error_result(run_dir, str(exc))
                _write_json_line(out_stream, {"ok": False, "error": str(exc)})
                continue
            except Exception as exc:
                _write_json_line(out_stream, {"ok": False, "error": str(exc)})
                continue

            try:
                if _can_fork(allow_fork=allow_fork):
                    resp = _execute_forked(cfg, extra_env, out_stream, cfg_path=cfg_path)
                elif _has_background_threads():
                    resp = _execute_subprocess(cfg_path, cfg, extra_env, resolved_root)
                else:
                    resp = _execute_in_process(cfg, extra_env, cfg_path=cfg_path)
            except Exception as exc:
                _write_json_line(
                    out_stream,
                    {"ok": False, "runId": cfg.run_id, "error": f"Execution error: {exc}"},
                )
                continue

            _write_json_line(out_stream, resp)
        return 0
    finally:
        if frozen and hasattr(gc, "unfreeze"):
            gc.unfreeze()
        if initial_patched:
            if not is_patched():
                install_patches()
        elif is_patched():
            uninstall_patches()


def main(argv: list[str] | None = None) -> int:
    """CLI entrypoint for `python -m rewindpy.fork_server`."""
    parser = argparse.ArgumentParser(description="Persistent Rewind Python fork server.")
    parser.add_argument(
        "--target-hint",
        action="append",
        default=[],
        dest="target_hints",
        help="Target file or module hint to pre-import before forking (repeatable).",
    )
    parser.add_argument(
        "--project-root",
        default=None,
        help="Project root directory to add to sys.path.",
    )
    parser.add_argument(
        "--no-fork",
        action="store_true",
        default=False,
        help="Disable os.fork() and use in-process or subprocess fallback.",
    )
    parser.add_argument("--skip-target-import", action="store_true",
                        help="Leave script execution to the child worker.")
    args = parser.parse_args(argv)
    initial_ppid = _orig.orig_os_getppid()
    ppid = resolve_parent_pid(fallback_ppid=initial_ppid)
    return serve(
        target_hints=() if args.skip_target_import else args.target_hints,
        project_root=args.project_root,
        allow_fork=not args.no_fork,
        parent_pids=(ppid,) if ppid is not None else (),
        initial_ppid=initial_ppid,
    )


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
