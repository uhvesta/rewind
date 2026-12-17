"""Persistent fork-based worker server (`python -m rewindpy.fork_server`)."""

from __future__ import annotations

import argparse
from dataclasses import replace
import gc
import importlib
import json
import os
import select
import shutil
import signal
import sys
import tempfile
import threading
from contextlib import redirect_stdout
from pathlib import Path
from typing import Any, Iterator, Sequence, TextIO

from . import _orig
from .patch import install_patches, is_patched, uninstall_patches
from .prng import python_hash_seed
from .protocol import (
    STARTUP_PYTHONHASHSEED,
    VALID_STRATEGIES,
    FailureInfo,
    HarnessConfigError,
    ProbeOutcome,
    WorkerConfig,
    WorkerResult,
    invalidate_probe_outcome,
    read_probe_outcome,
    read_worker_config,
    write_probe_outcome,
    write_worker_result,
)
from . import runtime as _runtime
from .runtime import RewindSession, ensure_supported_python
from .scheduler import (
    ProcessWatchdog,
    RewindAbortError,
    RewindScheduler,
    get_active_scheduler,
    resolve_parent_pid,
    resolve_wall_timeout_ms,
    set_active_process_watchdog,
)
from .stacklet import list_open_fds, os_thread_count

try:
    from .scheduler import terminate_tracked_child_processes
except ImportError:
    def terminate_tracked_child_processes() -> int:
        return 0
from .worker import (
    _build_target_callable,
    _load_module_from_path,
    _split_nodeid,
    _temporary_chdir_root,
    build_session_from_config,
    execute_worker_config,
    resolve_base_path,
    resolve_snapshot_control_pipe,
    resolve_worker_config_paths,
)


_OWNED_WORKER_PIDS_LOCK = _orig.orig_Lock()
_OWNED_WORKER_PIDS: set[int] = set()


def _has_background_threads() -> bool:
    """Return True if any non-main Python or native OS thread is currently alive."""
    if _orig.orig_active_count() > 1 or len(_orig.orig_enumerate()) > 1:
        return True
    try:
        return os_thread_count() > 1
    except Exception:
        return False


def _can_fork(allow_fork: bool = True) -> bool:
    """Return True if os.fork() is available, permitted, and single-threaded."""
    return (
        allow_fork
        and hasattr(os, "fork")
        and os.name == "posix"
        and not _has_background_threads()
    )


def _write_all_fd(fd: int, data: bytes) -> None:
    """Write all bytes to a raw file descriptor, retrying on short writes or EINTR."""
    view = memoryview(data)
    while view:
        try:
            written = _orig.orig_os_write(fd, view)
        except InterruptedError:
            continue
        if written <= 0:
            raise OSError("Short/zero write to pipe fd")
        view = view[written:]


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
    """Pre-import pytest once before forking without pre-importing target modules.

    Target modules (regardless of filename, e.g. ``test_*.py`` or ``smoke.py::test_x``)
    must only be imported in the child after request-specific environment variables,
    deterministic stdlib patches, and pytest's assertion-rewriting hook are active.
    """
    del target_hints, project_root
    if get_active_scheduler() is not None:
        return

    orig_rng_state = _orig.orig_random_inst.getstate()
    random_mod = sys.modules.get("random")
    random_state = (
        random_mod.getstate()
        if random_mod is not None and hasattr(random_mod, "getstate")
        else None
    )
    try:
        try:
            import pytest  # noqa: F401
        except Exception:
            pass
    finally:
        if random_state is not None and random_mod is not None and hasattr(random_mod, "setstate"):
            random_mod.setstate(random_state)
        _orig.orig_random_inst.setstate(orig_rng_state)


_SERVER_CWD_LOCK = _orig.orig_Lock()
_SERVER_CWD_STACK: list[Path] = []


def _push_server_cwd(server_cwd: Path) -> None:
    with _SERVER_CWD_LOCK:
        _SERVER_CWD_STACK.append(server_cwd)


def _pop_server_cwd() -> None:
    with _SERVER_CWD_LOCK:
        if _SERVER_CWD_STACK:
            _SERVER_CWD_STACK.pop()


def _resolve_server_cwd(server_cwd: Path | None = None) -> Path:
    if server_cwd is not None:
        return Path(server_cwd).resolve()
    with _SERVER_CWD_LOCK:
        if _SERVER_CWD_STACK:
            return _SERVER_CWD_STACK[-1]
    return Path(_orig.orig_os_getcwd()).resolve()


def _resolve_env_server_paths(
    extra_env: dict[str, str], server_cwd: Path
) -> dict[str, str]:
    out = dict(extra_env)
    for key in ("REWIND_CONFIG", "REWIND_PROBE_OUTCOME_PATH", "REWIND_NET_REPLAY_PATH"):
        raw = out.get(key)
        if raw is not None and raw.strip():
            out[key] = str(resolve_base_path(raw.strip(), server_cwd))
    raw_pipe = out.get("REWIND_SNAPSHOT_CONTROL_PIPE")
    if raw_pipe is not None and raw_pipe.strip():
        resolved_pipe = resolve_snapshot_control_pipe(raw_pipe.strip(), server_cwd)
        if resolved_pipe is not None:
            out["REWIND_SNAPSHOT_CONTROL_PIPE"] = resolved_pipe
    return out


def _extract_run_dir_from_request(
    raw: dict[str, Any], *, server_cwd: Path | None = None
) -> Path | None:
    """Best-effort extraction of runDir from a RunRequest for harness_error reporting."""
    eff_cwd = _resolve_server_cwd(server_cwd)
    cfg_obj = raw.get("config")
    if isinstance(cfg_obj, dict):
        run_dir = cfg_obj.get("runDir")
        if isinstance(run_dir, str) and run_dir.strip():
            return resolve_base_path(run_dir, eff_cwd)
    run_dir = raw.get("runDir")
    if isinstance(run_dir, str) and run_dir.strip():
        return resolve_base_path(run_dir, eff_cwd)
    cfg_path_raw = raw.get("configPath")
    if isinstance(cfg_path_raw, str) and cfg_path_raw.strip():
        cfg_path = resolve_base_path(cfg_path_raw, eff_cwd)
        try:
            parsed = json.loads(cfg_path.read_text(encoding="utf-8"))
            if isinstance(parsed, dict):
                rd = parsed.get("runDir")
                if isinstance(rd, str) and rd.strip():
                    return resolve_base_path(rd, eff_cwd)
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


def _parse_run_request(
    raw: dict[str, Any],
    *,
    server_cwd: Path | None = None,
    default_project_root: Path | str | None = None,
) -> tuple[Path, WorkerConfig, dict[str, str]]:
    """Parse RunRequest into (config_path, WorkerConfig, extra_env)."""
    eff_cwd = _resolve_server_cwd(server_cwd)
    extra_env_raw = raw.get("env")
    extra_env: dict[str, str] = {}
    if isinstance(extra_env_raw, dict):
        extra_env = {str(k): str(v) for k, v in extra_env_raw.items() if v is not None}
    extra_env = _resolve_env_server_paths(extra_env, eff_cwd)

    if "configPath" in raw:
        cfg_path = resolve_base_path(str(raw["configPath"]), eff_cwd)
        cfg = resolve_worker_config_paths(
            read_worker_config(cfg_path),
            eff_cwd,
            default_project_root=default_project_root,
        )
        return cfg_path, cfg, extra_env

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
            "targetBciSet",
            "useStacklets",
            "probeOutcomePath",
            "probeOutcomeSlot",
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
    run_dir = resolve_base_path(str(run_dir_raw), eff_cwd)
    cfg_path = run_dir / ".worker_config.json"
    _write_worker_config_atomic(cfg_path, cfg_dict)
    cfg = resolve_worker_config_paths(
        read_worker_config(cfg_path),
        eff_cwd,
        default_project_root=default_project_root,
    )
    return cfg_path, cfg, extra_env


def _attempt_slot(
    cfg: WorkerConfig,
    extra_env: dict[str, str] | None = None,
    *,
    server_cwd: Path | None = None,
) -> tuple[Path, int] | None:
    """The probe-outcome slot an attempt for cfg may publish to (config or REWIND_PROBE_OUTCOME_PATH)."""
    eff_cwd = _resolve_server_cwd(server_cwd)
    raw = cfg.probe_outcome_path
    if raw is None and extra_env:
        env_path = extra_env.get("REWIND_PROBE_OUTCOME_PATH", "").strip()
        raw = resolve_base_path(env_path, eff_cwd) if env_path else None
    return (resolve_base_path(raw, eff_cwd), cfg.probe_outcome_slot) if raw is not None else None


def _effective_wall_ms(extra_env: dict[str, str] | None = None) -> int:
    """REWIND_WALL_TIMEOUT_MS as a forked child will see it (request env overrides the server's), default 120 s."""
    raw = (extra_env or {}).get("REWIND_WALL_TIMEOUT_MS")
    if raw is not None and raw.strip():
        try:
            return max(0, int(raw.strip()))
        except ValueError:
            pass
    return resolve_wall_timeout_ms(default_ms=120_000)


def _wall_grace_ms(wall_ms: int) -> int:
    return 2000 if wall_ms >= 5000 else 0


def _start_wall_watchdog(wall_ms: int) -> ProcessWatchdog:
    """In a forked child: exit 137 on wall-clock timeout or death of the CLI / direct parent."""
    return ProcessWatchdog(
        parent_pids=tuple(p for p in (resolve_parent_pid(), _orig.orig_os_getppid()) if p and p > 0),
        wall_timeout_ms=wall_ms,
        watch_stdin=False,
        wall_grace_ms=_wall_grace_ms(wall_ms),
    )


def _await_single_os_thread(timeout_s: float = 1.0) -> None:
    """Give a just-stopped helper thread a bounded moment to leave the kernel's thread list."""
    deadline = _orig.orig_monotonic() + timeout_s
    while os_thread_count() not in (None, 1) and _orig.orig_monotonic() < deadline:
        _orig.orig_sleep(0.002)


def _kill_and_reap_tree(pid: int) -> int:
    """SIGKILL pid's process group (pid leads it) and pid itself, then reap pid; return its wait status."""
    try:
        os.killpg(pid, signal.SIGKILL)
    except OSError:
        pass
    try:
        _orig.orig_os_kill(pid, signal.SIGKILL)
    except OSError:
        pass
    while True:
        try:
            return os.waitpid(pid, 0)[1]
        except InterruptedError:
            continue
        except ChildProcessError:
            return -1


def _invalidate_attempt_outputs(cfg: WorkerConfig, extra_env: dict[str, str] | None = None) -> None:
    """Before launching an attempt, destroy every result a previous attempt could have left behind.

    After this, a .worker_result.json or probe slot found for cfg can only come from the new attempt.
    """
    result_path = cfg.run_dir / ".worker_result.json"
    for stale in (result_path, result_path.with_suffix(".json.tmp")):
        try:
            _orig.orig_os_unlink(stale)
        except FileNotFoundError:
            pass
    slot = _attempt_slot(cfg, extra_env)
    if slot is not None:
        invalidate_probe_outcome(slot[0], slot_index=slot[1])


def _publish_attempt_error(cfg: WorkerConfig, slot: tuple[Path, int] | None, kind: str, message: str) -> dict[str, Any]:
    err_res = WorkerResult(
        status="error",
        exit_code=1,
        steps=0,
        virtual_time_ns=0,
        event_count=0,
        event_hash="sha256:" + "0" * 64,
        failure=FailureInfo(kind=kind, message=message),
    )
    write_worker_result(cfg.run_dir / ".worker_result.json", err_res)
    if slot is not None:
        try:
            write_probe_outcome(
                slot[0],
                ProbeOutcome.from_worker_result(err_res, has_json_fallback=True),
                slot_index=slot[1],
            )
        except Exception:
            pass
    return err_res.to_dict()


def _describe_exit(wait_status: int | None, returncode: int | None = None) -> tuple[int | None, str]:
    """Return (exit_code or None if not a normal exit, description) for a waitpid status or Popen returncode."""
    sig: int | None = None
    code: int | None = None
    if returncode is not None:
        if returncode < 0:
            sig = -returncode
        else:
            code = returncode
    elif wait_status is None or wait_status < 0:
        return None, "has an unknown exit status"
    elif os.WIFSIGNALED(wait_status):
        sig = os.WTERMSIG(wait_status)
    elif os.WIFEXITED(wait_status):
        code = os.WEXITSTATUS(wait_status)
    else:
        return None, f"has wait status {wait_status}"
    # Keep the raw status machine-readable ("wait_status=N" / "returncode=N"): callers parse it.
    raw = f"returncode={returncode}" if returncode is not None else f"wait_status={wait_status}"
    if sig is not None:
        try:
            name = signal.Signals(sig).name
        except ValueError:
            name = f"signal {sig}"
        return None, f"was killed by {name} ({sig}, {raw})"
    assert code is not None
    hint = ": Rewind process watchdog, wall-clock timeout or parent death" if code == 137 else ""
    return code, f"exited with code {code} ({raw}{hint})"


def _reconcile_attempt_result(
    cfg: WorkerConfig,
    describe: str,
    wait_status: int | None,
    *,
    returncode: int | None = None,
    extra_env: dict[str, str] | None = None,
) -> dict[str, Any]:
    """Return the result this attempt earned, checked against how the attempt actually ended.

    Must only be called for an attempt launched after _invalidate_attempt_outputs(cfg). A published
    result whose exitCode disagrees with the reaped exit (signal, or another exit code) is replaced
    by an explicit error stating both facts; a missing or unreadable result becomes a crash error.
    """
    slot = _attempt_slot(cfg, extra_env)
    exit_code, how = _describe_exit(wait_status, returncode)
    published: dict[str, Any] | None = None
    result_path = cfg.run_dir / ".worker_result.json"
    if result_path.is_file():
        try:
            parsed = json.loads(result_path.read_text(encoding="utf-8"))
            published = parsed if isinstance(parsed, dict) else None
        except Exception:
            published = None
    elif slot is not None:
        try:
            published = read_probe_outcome(slot[0], slot_index=slot[1]).to_worker_result().to_dict()
        except Exception:
            published = None
    if published is None:
        return _publish_attempt_error(
            cfg, slot, "exception", f"{describe} {how} without writing a readable .worker_result.json"
        )
    try:
        claimed = int(published.get("exitCode"))  # type: ignore[arg-type]
    except (TypeError, ValueError):
        claimed = None
    if exit_code is None or claimed is None or (claimed & 0xFF) != exit_code:
        return _publish_attempt_error(
            cfg,
            slot,
            "exception",
            f"{describe} published status={published.get('status')!r} exitCode={claimed} but {how}; "
            "the published result is not trusted",
        )
    return published


def _read_or_write_crash_result(cfg: WorkerConfig, message: str) -> dict[str, Any]:
    """Child-side only: keep this attempt's result if it published one, else write a crash error result.

    Parents never call this; they reap the child and use _reconcile_attempt_result.
    """
    result_path = cfg.run_dir / ".worker_result.json"
    if result_path.is_file():
        return json.loads(result_path.read_text(encoding="utf-8"))
    if cfg.probe_outcome_path is not None:
        po_path = Path(cfg.probe_outcome_path)
        if po_path.is_file():
            try:
                return read_probe_outcome(po_path, slot_index=cfg.probe_outcome_slot).to_worker_result().to_dict()
            except Exception:
                pass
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
    if cfg.probe_outcome_path is not None:
        try:
            write_probe_outcome(
                cfg.probe_outcome_path,
                ProbeOutcome.from_worker_result(err_res, has_json_fallback=True),
                slot_index=cfg.probe_outcome_slot,
            )
        except Exception:
            pass
    return err_res.to_dict()


def _flush_probe_result(cfg: WorkerConfig, res: WorkerResult | None, fallback_message: str) -> int:
    """Persist a probe child's WorkerResult (or crash fallback) and return its exit code."""
    _orig.orig_os_makedirs(cfg.run_dir, exist_ok=True)
    if res is not None:
        write_worker_result(cfg.run_dir / ".worker_result.json", res)
        if cfg.probe_outcome_path is not None:
            write_probe_outcome(
                cfg.probe_outcome_path,
                ProbeOutcome.from_worker_result(
                    res,
                    has_json_fallback=True,
                    seed=cfg.seed,
                    pass_fast=cfg.pass_fast,
                ),
                slot_index=cfg.probe_outcome_slot,
            )
        return res.exit_code
    _read_or_write_crash_result(cfg, fallback_message)
    return 1


def _build_run_response(mode: str, cfg: WorkerConfig, pid: int, result_dict: dict[str, Any]) -> dict[str, Any]:
    """Assemble standardized JSON RPC response for a completed run."""
    result_path = cfg.run_dir / ".worker_result.json"
    manifest_path = cfg.run_dir / "manifest.json"
    merged_result = dict(result_dict)
    if "pythonHashSeed" not in merged_result and STARTUP_PYTHONHASHSEED is not None:
        merged_result["pythonHashSeed"] = STARTUP_PYTHONHASHSEED
    return {
        "ok": True,
        "mode": mode,
        "runId": cfg.run_id,
        "pid": pid,
        "resultPath": str(result_path),
        "manifestPath": str(manifest_path) if manifest_path.is_file() else None,
        "pythonHashSeed": STARTUP_PYTHONHASHSEED,
        **merged_result,
    }


_REDIRECTED_OLD_STREAMS: list[Any] = []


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
    _REDIRECTED_OLD_STREAMS.extend(
        (
            sys.stdin,
            sys.stdout,
            sys.stderr,
            sys.__stdin__,
            sys.__stdout__,
            sys.__stderr__,
        )
    )
    sys.stdin = os.fdopen(0, "r", encoding="utf-8", closefd=False)
    sys.stdout = os.fdopen(1, "w", encoding="utf-8", closefd=False)
    sys.stderr = os.fdopen(2, "w", encoding="utf-8", closefd=False)
    sys.__stdin__ = sys.stdin
    sys.__stdout__ = sys.stdout
    sys.__stderr__ = sys.stderr


def _with_default_project_root(
    cfg: WorkerConfig, default_root: Path | None
) -> WorkerConfig:
    if cfg.project_root is None and default_root is not None:
        return replace(cfg, project_root=default_root.resolve())
    return cfg


def _apply_extra_env_to_cfg(
    cfg: WorkerConfig,
    cfg_path: Path | None,
    extra_env: dict[str, str],
    *,
    server_cwd: Path | None = None,
    default_project_root: Path | None = None,
) -> WorkerConfig:
    eff_cwd = _resolve_server_cwd(server_cwd)
    fallback_root = cfg.project_root if cfg.project_root is not None else default_project_root
    if extra_env and cfg_path is not None and cfg_path.is_file():
        return resolve_worker_config_paths(
            read_worker_config(cfg_path),
            eff_cwd,
            default_project_root=fallback_root,
        )
    return resolve_worker_config_paths(
        cfg,
        eff_cwd,
        default_project_root=fallback_root,
    )


def _execute_forked(
    cfg: WorkerConfig,
    extra_env: dict[str, str],
    out_stream: TextIO,
    *,
    cfg_path: Path | None = None,
    server_cwd: Path | None = None,
    default_project_root: Path | None = None,
) -> dict[str, Any]:
    """Fork a clean copy-on-write child to execute cfg and await its result."""
    eff_cwd = _resolve_server_cwd(server_cwd)
    eff_cfg_path = resolve_base_path(cfg_path, eff_cwd) if cfg_path is not None else None
    cfg = resolve_worker_config_paths(
        cfg, eff_cwd, default_project_root=default_project_root
    )
    extra_env = _resolve_env_server_paths(extra_env, eff_cwd)
    sys.stdout.flush()
    sys.stderr.flush()
    if out_stream is not sys.stdout:
        out_stream.flush()
    _invalidate_attempt_outputs(cfg, extra_env)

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
        with _OWNED_WORKER_PIDS_LOCK:
            _OWNED_WORKER_PIDS.clear()
        exit_code = 1
        child_result_written = False
        child_err_msg: str | None = None
        set_active_process_watchdog(None)
        child_pw: ProcessWatchdog | None = None
        try:
            os.environ["REWIND_SERVER_CWD"] = str(eff_cwd)
            for key, val in extra_env.items():
                os.environ[key] = val
            pythonpath = extra_env.get("PYTHONPATH")
            if pythonpath:
                for entry in reversed(pythonpath.split(os.pathsep)):
                    if entry and entry not in sys.path:
                        sys.path.insert(0, entry)
            eff_cfg = _apply_extra_env_to_cfg(
                cfg,
                eff_cfg_path,
                extra_env,
                server_cwd=eff_cwd,
                default_project_root=cfg.project_root,
            )
            eff_project_root = (
                eff_cfg.project_root or default_project_root or eff_cwd
            ).resolve()
            os.environ["REWIND_PROJECT_ROOT"] = str(eff_project_root)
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
            if STARTUP_PYTHONHASHSEED is not None:
                os.environ["PYTHONHASHSEED"] = STARTUP_PYTHONHASHSEED
            _orig.orig_random_inst.seed(eff_cfg.seed)
            res = execute_worker_config(eff_cfg, write_result=True)
            child_result_written = True
            exit_code = res.exit_code
        except BaseException as exc:
            child_err_msg = f"Forked child error: {exc}"
            try:
                sys.stderr.write(f"rewindpy.fork_server child error: {exc}\n")
                _read_or_write_crash_result(eff_cfg, child_err_msg)
                child_result_written = True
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
            if not child_result_written and not (eff_cfg.run_dir / ".worker_result.json").is_file():
                try:
                    _read_or_write_crash_result(
                        eff_cfg, child_err_msg or "Forked child exited without writing result"
                    )
                except BaseException:
                    pass
            try:
                sys.stdout.flush()
                sys.stderr.flush()
            except BaseException:
                pass
            os._exit(exit_code)

    if was_patched:
        install_patches()

    with _OWNED_WORKER_PIDS_LOCK:
        _OWNED_WORKER_PIDS.add(pid)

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
        with _OWNED_WORKER_PIDS_LOCK:
            _OWNED_WORKER_PIDS.discard(pid)
            remaining_owned = list(_OWNED_WORKER_PIDS)
        for owned_pid in remaining_owned:
            try:
                wpid, _ = os.waitpid(owned_pid, os.WNOHANG)
            except ChildProcessError:
                wpid = owned_pid
            if wpid == owned_pid:
                with _OWNED_WORKER_PIDS_LOCK:
                    _OWNED_WORKER_PIDS.discard(owned_pid)

    result_dict = _reconcile_attempt_result(
        eff_cfg, f"Forked worker pid={pid}", wait_status if reaped else None, extra_env=extra_env
    )
    return _build_run_response("fork", eff_cfg, pid, result_dict)


def _execute_subprocess(
    cfg_path: Path,
    cfg: WorkerConfig,
    extra_env: dict[str, str],
    default_root: Path,
    *,
    server_cwd: Path | None = None,
) -> dict[str, Any]:
    """Run cfg in a fresh `python -m rewindpy.worker` (stdin /dev/null, stdout/stderr to run-dir logs,
    own environment and cwd) whenever fork is unavailable, disallowed or unsafe."""
    eff_cwd = _resolve_server_cwd(server_cwd)
    resolved_cfg_path = resolve_base_path(cfg_path, eff_cwd)
    eff_cfg = resolve_worker_config_paths(
        cfg,
        eff_cwd,
        default_project_root=default_root,
    )
    eff_extra_env = _resolve_env_server_paths(extra_env, eff_cwd)

    _orig.orig_os_makedirs(eff_cfg.run_dir, exist_ok=True)
    sub_env = _resolve_env_server_paths(dict(os.environ), eff_cwd)
    sub_env.update(eff_extra_env)
    sub_env["REWIND_CONFIG"] = str(resolved_cfg_path)
    sub_env["REWIND_SERVER_CWD"] = str(eff_cwd)
    sub_env["PYTHONHASHSEED"] = str(python_hash_seed(eff_cfg.seed))
    sub_env.setdefault("REWIND_PARENT_PID", str(os.getpid()))
    sub_env["REWIND_STDIN_SENTINEL"] = "0"
    cwd = str((eff_cfg.project_root or default_root).resolve())
    sub_env["REWIND_PROJECT_ROOT"] = cwd
    _invalidate_attempt_outputs(eff_cfg, eff_extra_env)

    with (
        _orig.orig_builtins_open(eff_cfg.run_dir / "worker.stdout.log", "w", encoding="utf-8") as log_out,
        _orig.orig_builtins_open(eff_cfg.run_dir / "worker.stderr.log", "w", encoding="utf-8") as log_err,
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

    result_dict = _reconcile_attempt_result(
        eff_cfg, f"Subprocess worker pid={proc.pid}", None, returncode=rc, extra_env=eff_extra_env
    )
    return _build_run_response("subprocess_fallback", eff_cfg, proc.pid, result_dict)


class _ParentDeathWatcher:
    """Zero-thread parent-death + stdin readiness watcher using kqueue (macOS/BSD) or pidfd (Linux)."""

    __slots__ = (
        "backend",
        "_parent_pids",
        "_kq",
        "_registered_stdin_fd",
        "_pidfds",
        "_already_dead",
    )

    def __init__(self, parent_pids: Sequence[int]) -> None:
        self._parent_pids: tuple[int, ...] = tuple(
            dict.fromkeys(int(p) for p in parent_pids if p and int(p) > 0)
        )
        self._kq: Any = None
        self._registered_stdin_fd: int | None = None
        self._pidfds: list[int] = []
        self._already_dead: bool = False
        self.backend: str = "poll"

        if not self._parent_pids:
            return

        if hasattr(select, "kqueue"):
            try:
                kq = select.kqueue()
                ok = True
                for pid in self._parent_pids:
                    ev = select.kevent(
                        pid,
                        filter=select.KQ_FILTER_PROC,
                        flags=select.KQ_EV_ADD | select.KQ_EV_ONESHOT,
                        fflags=select.KQ_NOTE_EXIT,
                    )
                    try:
                        kq.control([ev], 0, 0)
                    except ProcessLookupError:
                        self._already_dead = True
                        break
                    except OSError:
                        ok = False
                        break
                if ok:
                    self._kq = kq
                    self.backend = "kqueue"
                    return
                kq.close()
            except Exception:
                pass

        if hasattr(os, "pidfd_open"):
            pidfds: list[int] = []
            ok = True
            for pid in self._parent_pids:
                try:
                    pidfds.append(os.pidfd_open(pid, 0))  # type: ignore[attr-defined]
                except ProcessLookupError:
                    self._already_dead = True
                    break
                except OSError:
                    ok = False
                    break
            if ok:
                self._pidfds = pidfds
                self.backend = "pidfd"
                return
            for pfd in pidfds:
                try:
                    os.close(pfd)
                except OSError:
                    pass

    def wait_readable(self, stdin_fd: int, timeout_s: float) -> tuple[bool, bool]:
        """Return (stdin_ready, parent_dead)."""
        if self._already_dead:
            return False, True

        if self.backend == "kqueue" and self._kq is not None:
            if self._registered_stdin_fd != stdin_fd:
                try:
                    ev = select.kevent(
                        stdin_fd,
                        filter=select.KQ_FILTER_READ,
                        flags=select.KQ_EV_ADD,
                    )
                    self._kq.control([ev], 0, 0)
                    self._registered_stdin_fd = stdin_fd
                except OSError:
                    try:
                        self._kq.close()
                    except OSError:
                        pass
                    self._kq = None
                    self.backend = "poll"
            if self.backend == "kqueue" and self._kq is not None:
                events = self._kq.control(None, 8, timeout_s)
                stdin_ready = False
                parent_dead = False
                for ev in events:
                    if ev.filter == select.KQ_FILTER_PROC:
                        parent_dead = True
                    elif ev.filter == select.KQ_FILTER_READ and ev.ident == stdin_fd:
                        stdin_ready = True
                return stdin_ready, parent_dead

        if self.backend == "pidfd" and self._pidfds:
            ready, _, _ = select.select([stdin_fd, *self._pidfds], [], [], timeout_s)
            stdin_ready = stdin_fd in ready
            parent_dead = any(pfd in ready for pfd in self._pidfds)
            return stdin_ready, parent_dead

        ready, _, _ = select.select([stdin_fd], [], [], timeout_s)
        if ready:
            return True, False
        for pid in self._parent_pids:
            try:
                _orig.orig_os_kill(pid, 0)
            except ProcessLookupError:
                return False, True
            except PermissionError:
                pass
        return False, False

    def close(self) -> None:
        if self._kq is not None:
            try:
                self._kq.close()
            except OSError:
                pass
            self._kq = None
        for pfd in self._pidfds:
            try:
                os.close(pfd)
            except OSError:
                pass
        self._pidfds.clear()


class _InvalidUtf8RpcLine(str):
    """Sentinel str subclass carrying a per-line UTF-8 decode error from _rpc_lines()."""

    decode_error: UnicodeDecodeError

    def __new__(cls, preview: str, decode_error: UnicodeDecodeError) -> _InvalidUtf8RpcLine:
        obj = super().__new__(cls, preview)
        obj.decode_error = decode_error
        return obj


def _decode_rpc_line(raw: bytes | bytearray) -> str:
    try:
        return bytes(raw).decode("utf-8")
    except UnicodeDecodeError as exc:
        return _InvalidUtf8RpcLine(bytes(raw).decode("utf-8", errors="replace"), exc)


def _rpc_lines(stream: TextIO, parent_pids: Sequence[int], initial_ppid: int | None) -> Iterator[str]:
    try:
        fd = stream.fileno()
    except (AttributeError, OSError, ValueError):
        while True:
            try:
                line = stream.readline()
            except UnicodeDecodeError as exc:
                yield _InvalidUtf8RpcLine("", exc)
                continue
            if not line:
                return
            yield line
        return

    # TextIOWrapper.readline can buffer a second request, hiding it from select.
    pending = bytearray()
    watcher = _ParentDeathWatcher(parent_pids) if parent_pids else None
    try:
        while True:
            if watcher is not None:
                if initial_ppid is not None and _orig.orig_os_getppid() != initial_ppid:
                    return
                try:
                    stdin_ready, parent_dead = watcher.wait_readable(fd, 0.25)
                except InterruptedError:
                    continue
                except (OSError, ValueError):
                    return
                if parent_dead:
                    return
                if not stdin_ready:
                    if initial_ppid is not None and _orig.orig_os_getppid() != initial_ppid:
                        return
                    continue
            else:
                try:
                    ready, _, _ = select.select([fd], [], [], 0.25)
                except InterruptedError:
                    continue
                except (OSError, ValueError):
                    return
                if not ready:
                    if initial_ppid is not None and _orig.orig_os_getppid() != initial_ppid:
                        return
                    continue
            chunk = _orig.orig_os_read(fd, 65536)
            lines = chunk.split(b"\n")
            pending.extend(lines[0])
            if len(lines) > 1 or not chunk:
                first_raw = bytes(pending)
                pending.clear()
                yield _decode_rpc_line(first_raw)
                for line in lines[1:-1]:
                    yield _decode_rpc_line(line)
                pending.extend(lines[-1])
            if not chunk:
                return
    finally:
        if watcher is not None:
            watcher.close()


def _build_probe_config(
    base_cfg: WorkerConfig,
    probe: dict[str, Any],
    idx: int,
    default_outcome_path: Path | None,
    *,
    server_cwd: Path | None = None,
) -> WorkerConfig:
    if not isinstance(probe, dict):
        raise ValueError(f"Probe spec at index {idx} must be a JSON object")
    eff_cwd = _resolve_server_cwd(server_cwd)
    raw_seed = probe.get("seed")
    seed = int(raw_seed) if raw_seed is not None else base_cfg.seed
    run_id = str(probe.get("runId") or probe.get("run_id") or f"{base_cfg.run_id}-probe-{idx}")
    run_dir_raw = probe.get("runDir") or probe.get("run_dir")
    run_dir = (
        resolve_base_path(str(run_dir_raw), eff_cwd)
        if run_dir_raw
        else (base_cfg.run_dir / f"probe_{idx}")
    )

    raw_fs = probe.get("forcedStep", probe.get("forced_step", base_cfg.forced_step))
    forced_step = int(raw_fs) if raw_fs is not None else None
    if forced_step is not None and forced_step < 0:
        raise ValueError("forcedStep must be >= 0")

    raw_ft = probe.get("forcedTid", probe.get("forced_tid", base_cfg.forced_tid))
    forced_tid = int(raw_ft) if raw_ft is not None else None
    if forced_tid is not None and forced_tid < 0:
        raise ValueError("forcedTid must be >= 0")

    raw_strategy = probe.get("strategy")
    if raw_strategy is not None and str(raw_strategy).strip():
        strategy = str(raw_strategy).strip().lower()
        if strategy == "pct_sync":
            strategy = "pct-sync"
        if strategy not in VALID_STRATEGIES and strategy != "replay":
            raise ValueError(
                f"Unsupported strategy {strategy!r}; expected one of {', '.join(VALID_STRATEGIES)}"
            )
    else:
        strategy = base_cfg.strategy

    raw_po_path = probe.get("probeOutcomePath", probe.get("probe_outcome_path"))
    if raw_po_path is not None and str(raw_po_path).strip():
        po_path: Path | None = resolve_base_path(str(raw_po_path).strip(), eff_cwd)
    else:
        po_path = default_outcome_path

    raw_po_slot = probe.get(
        "probeOutcomeSlot",
        probe.get("probe_outcome_slot", probe.get("slotIndex", probe.get("slot_index"))),
    )
    po_slot = int(raw_po_slot) if raw_po_slot is not None else idx
    if po_slot < 0:
        raise ValueError("probeOutcomeSlot must be >= 0")

    return replace(
        base_cfg,
        run_id=run_id,
        run_dir=run_dir,
        seed=seed,
        strategy=strategy,
        forced_step=forced_step,
        forced_tid=forced_tid,
        probe_outcome_path=po_path,
        probe_outcome_slot=po_slot,
    )


def _run_probe_fallback(
    p_cfg: WorkerConfig,
    extra_env: dict[str, str],
    resolved_root: Path,
    out_stream: TextIO,
    *,
    allow_fork: bool,
    base_cfg_path: Path | None = None,
    server_cwd: Path | None = None,
) -> dict[str, Any]:
    eff_cwd = _resolve_server_cwd(server_cwd)
    p_cfg = _with_default_project_root(p_cfg, resolved_root)
    _push_server_cwd(eff_cwd)
    try:
        if _can_fork(allow_fork=allow_fork):
            return _execute_forked(p_cfg, extra_env, out_stream)
        # Without fork the probe always runs in a fresh exec, never inside the server process.
        cfg_file = p_cfg.run_dir / ".worker_config.json"
        _orig.orig_os_makedirs(p_cfg.run_dir, exist_ok=True)
        payload: dict[str, Any] = {}
        if base_cfg_path is not None and base_cfg_path.is_file():
            try:
                loaded = json.loads(base_cfg_path.read_text(encoding="utf-8"))
                if isinstance(loaded, dict):
                    payload = loaded
            except Exception:
                payload = {}
        payload.update(
            {
                "runId": p_cfg.run_id,
                "runDir": str(p_cfg.run_dir),
                "mode": p_cfg.mode,
                "strategy": p_cfg.strategy,
                "seed": p_cfg.seed,
                "depth": p_cfg.depth,
                "maxSteps": p_cfg.max_steps,
                "timeoutVirtualNs": p_cfg.timeout_virtual_ns,
                "forkFromStep": p_cfg.fork_from_step,
                "parentSchedulePath": str(p_cfg.parent_schedule_path) if p_cfg.parent_schedule_path else None,
                "parentEventsPath": str(p_cfg.parent_events_path) if p_cfg.parent_events_path else None,
                "target": p_cfg.target,
                "targetKind": p_cfg.target_kind,
                "preemptOn": p_cfg.preempt_on,
                "debug": p_cfg.debug,
                "unmanagedBlockMs": p_cfg.unmanaged_block_ms,
                "projectRoot": str(p_cfg.project_root) if p_cfg.project_root else None,
                "forcedStep": p_cfg.forced_step,
                "forcedTid": p_cfg.forced_tid,
                "turboPrefixUntilStep": p_cfg.turbo_prefix_until_step,
                "targetBciSet": list(p_cfg.target_bci_set),
                "useStacklets": p_cfg.use_stacklets,
                "probeOutcomePath": str(p_cfg.probe_outcome_path) if p_cfg.probe_outcome_path else None,
                "probeOutcomeSlot": p_cfg.probe_outcome_slot,
                "sqlRowShuffle": p_cfg.sql_row_shuffle,
                "detectFsCaseMismatch": p_cfg.detect_fs_case_mismatch,
                "checkObstructionFreedom": p_cfg.check_obstruction_freedom,
                "tzChaos": p_cfg.tz_chaos,
                "localeChaos": p_cfg.locale_chaos,
                "fsChaos": p_cfg.fs_chaos,
                "dnsChaos": p_cfg.dns_chaos,
                "netRecord": p_cfg.net_record,
                "netReplay": p_cfg.net_replay,
                "netReplayPath": str(p_cfg.net_replay_path) if p_cfg.net_replay_path else None,
                "netReplayFrames": p_cfg.net_replay_frames,
                "replayReseedAfterStep": p_cfg.replay_reseed_after_step,
                "replayReseedSeed": p_cfg.replay_reseed_seed,
                "propagateChildren": p_cfg.propagate_children,
            }
        )
        _write_worker_config_atomic(cfg_file, payload)
        return _execute_subprocess(cfg_file, p_cfg, extra_env, resolved_root)
    finally:
        _pop_server_cwd()


def _execute_checkpoint_mid_exec(
    base_cfg: WorkerConfig,
    probe_configs: list[WorkerConfig],
    checkpoint_step: int,
    extra_env: dict[str, str],
    resolved_root: Path,
    out_stream: TextIO,
    *,
    cfg_path: Path | None = None,
    server_cwd: Path | None = None,
) -> tuple[bool, bool, list[dict[str, Any]], bool]:
    """Fork a checkpoint-parent child that runs to checkpoint_step and forks probe children mid-execution.

    Returns (used_mid_exec_fork, frozen_gc, probe_records, final). The whole tree (base + probes) runs
    in its own process group under wall-clock watchdogs, and this parent waits with a deadline of
    (wall timeout + grace) x (probes + 1) + 5 s; on the deadline it kills the group. ``final`` means the
    records are authoritative (deadline or abnormal base death) and must not be re-run cold.
    """
    sys.stdout.flush()
    sys.stderr.flush()
    if out_stream is not sys.stdout:
        out_stream.flush()
    eff_cwd = _resolve_server_cwd(server_cwd)
    base_cfg = resolve_worker_config_paths(
        base_cfg,
        eff_cwd,
        default_project_root=resolved_root,
    )
    probe_configs = [_with_default_project_root(p_cfg, resolved_root) for p_cfg in probe_configs]
    extra_env = _resolve_env_server_paths(extra_env, eff_cwd)
    for p_cfg in probe_configs:
        _invalidate_attempt_outputs(p_cfg, extra_env)
    wall_ms = _effective_wall_ms(extra_env)

    r_fd, w_fd = os.pipe()
    was_patched = is_patched()
    if was_patched:
        uninstall_patches()
    try:
        pid = os.fork()
    except BaseException:
        os.close(r_fd)
        os.close(w_fd)
        if was_patched:
            install_patches()
        raise

    if pid == 0:
        os.close(r_fd)
        is_probe_child = False
        active_probe_cfg: WorkerConfig | None = None
        mid_exec_results: list[dict[str, Any]] = []
        mid_exec_frozen = False
        mid_exec_succeeded = False
        exit_code = 1
        eff_cfg = base_cfg
        session: RewindSession | None = None
        probe_result_written = False
        last_exc_msg: str | None = None
        base_pw: ProcessWatchdog | None = None
        probe_pw: ProcessWatchdog | None = None
        base_t0 = _orig.orig_monotonic()
        ckpt_base_dir: Path | None = None
        try:
            try:
                os.setpgid(0, 0)  # one killpg from the server reaches the base and every probe
            except OSError:
                pass
            os.environ["REWIND_SERVER_CWD"] = str(eff_cwd)
            for key, val in extra_env.items():
                os.environ[key] = val
            pythonpath = extra_env.get("PYTHONPATH")
            if pythonpath:
                for entry in reversed(pythonpath.split(os.pathsep)):
                    if entry and entry not in sys.path:
                        sys.path.insert(0, entry)
            eff_cfg = _apply_extra_env_to_cfg(
                base_cfg,
                cfg_path,
                extra_env,
                server_cwd=eff_cwd,
                default_project_root=(
                    base_cfg.project_root
                    if base_cfg.project_root is not None
                    else resolved_root
                ),
            )
            project_root = (eff_cfg.project_root or resolved_root).resolve()
            os.environ["REWIND_PROJECT_ROOT"] = str(project_root)
            ckpt_base_dir = Path(tempfile.mkdtemp(prefix="rewind-ckpt-"))
            base_session_cfg = replace(eff_cfg, run_dir=ckpt_base_dir, probe_outcome_path=None)
            if hasattr(threading, "_active_limbo_lock"):
                threading._active_limbo_lock = _orig.orig_RLock()  # type: ignore[attr-defined]
            set_active_process_watchdog(None)
            # Supervises the base until the checkpoint; stopped there so the fork happens single-threaded.
            base_pw = _start_wall_watchdog(wall_ms)
            set_active_process_watchdog(base_pw)
            install_patches(
                virtual_cpus=eff_cfg.virtual_cpus,
                timezone=eff_cfg.timezone,
                locale=eff_cfg.locale,
                granularity=eff_cfg.granularity,
            )
            _redirect_child_fds(base_session_cfg.run_dir)
            if STARTUP_PYTHONHASHSEED is not None:
                os.environ["PYTHONHASHSEED"] = STARTUP_PYTHONHASHSEED
            _orig.orig_random_inst.seed(eff_cfg.seed)

            checkpoint_baseline_fds = list_open_fds()
            with _temporary_chdir_root(project_root):
                if str(project_root) not in sys.path:
                    sys.path.insert(0, str(project_root))
                target_fn, include_paths = _build_target_callable(eff_cfg, project_root)

                run_mode = eff_cfg.mode
                if run_mode in ("fork", "replay") and eff_cfg.parent_schedule_path is None:
                    run_mode = "run"

                def _on_checkpoint(step: int, sched: RewindScheduler) -> None:
                    nonlocal is_probe_child, active_probe_cfg, mid_exec_frozen, mid_exec_succeeded, base_pw, probe_pw
                    if base_pw is not None:
                        base_pw.stop()
                        set_active_process_watchdog(None)
                        base_pw = None
                        _await_single_os_thread()
                    if checkpoint_baseline_fds is None:
                        can_mid = False
                    else:
                        eff_allowed_fds = set(checkpoint_baseline_fds)
                        harness_inodes: set[tuple[int, int]] = set()
                        for h_path in (
                            base_session_cfg.run_dir / "worker.stdout.log",
                            base_session_cfg.run_dir / "worker.stderr.log",
                            Path(os.devnull),
                        ):
                            try:
                                st = _orig.orig_os_stat(str(h_path))
                                harness_inodes.add((st.st_dev, st.st_ino))
                            except OSError:
                                pass
                        if harness_inodes:
                            cur_fds = list_open_fds()
                            if cur_fds is not None:
                                for fd in cur_fds:
                                    if fd not in eff_allowed_fds and fd > 2:
                                        try:
                                            fst = _orig.orig_os_fstat(fd)
                                            if (fst.st_dev, fst.st_ino) in harness_inodes:
                                                eff_allowed_fds.add(fd)
                                        except OSError:
                                            pass
                        can_mid = sched.can_fork_mid_execution(allowed_fds=eff_allowed_fds)
                    if not can_mid:
                        left_ms = wall_ms
                        if wall_ms > 0:
                            left_ms = max(1, wall_ms - int((_orig.orig_monotonic() - base_t0) * 1000))
                        base_pw = _start_wall_watchdog(left_ms)
                        set_active_process_watchdog(base_pw)
                        return
                    sched.schedule_writer.flush()
                    sched.event_writer.flush()
                    sys.stdout.flush()
                    sys.stderr.flush()
                    if hasattr(gc, "freeze"):
                        # No gc.collect() here: this callback runs with the scheduler lock held, and a
                        # collection runs arbitrary finalizers (which may re-enter the scheduler).
                        # gc.freeze() runs no Python code.
                        gc.freeze()
                        mid_exec_frozen = True

                    base_sched_path = sched.schedule_writer.path
                    base_events_path = sched.event_writer.path
                    with _orig.suspend_blockbuster():
                        if base_sched_path.is_file():
                            with _orig.orig_builtins_open(base_sched_path, "rb") as fp:
                                base_sched_bytes = fp.read()
                        else:
                            base_sched_bytes = b""
                        if base_events_path.is_file():
                            with _orig.orig_builtins_open(base_events_path, "rb") as fp:
                                base_events_bytes = fp.read()
                        else:
                            base_events_bytes = b""

                    # Close parent writers before forking probes so neither parent cleanup nor
                    # inherited FDs can interfere with probe artifacts.
                    try:
                        if getattr(sched.schedule_writer, "_fp", None) is not None and not sched.schedule_writer._fp.closed:
                            sched.schedule_writer._fp.close()
                    except Exception:
                        pass
                    try:
                        if getattr(sched.event_writer, "_fp", None) is not None and not sched.event_writer._fp.closed:
                            sched.event_writer._fp.close()
                    except Exception:
                        pass

                    was_patched_at_ckpt = is_patched()
                    if was_patched_at_ckpt:
                        # Ensure CPython's os.register_at_fork handlers (e.g. threading._after_fork)
                        # recreate internal stdlib locks with unpatched OS primitives in probe children.
                        uninstall_patches()

                    for p_cfg in probe_configs:
                        _orig.orig_os_makedirs(p_cfg.run_dir, exist_ok=True)
                        try:
                            p_pid = os.fork()
                        except BaseException:
                            if was_patched_at_ckpt and not is_patched():
                                install_patches(
                                    virtual_cpus=eff_cfg.virtual_cpus,
                                    timezone=eff_cfg.timezone,
                                    locale=eff_cfg.locale,
                                    granularity=eff_cfg.granularity,
                                )
                            raise
                        if p_pid == 0:
                            is_probe_child = True
                            active_probe_cfg = p_cfg
                            if hasattr(threading, "_active_limbo_lock"):
                                threading._active_limbo_lock = _orig.orig_RLock()  # type: ignore[attr-defined]
                            if was_patched_at_ckpt and not is_patched():
                                install_patches(
                                    virtual_cpus=eff_cfg.virtual_cpus,
                                    timezone=eff_cfg.timezone,
                                    locale=eff_cfg.locale,
                                    granularity=eff_cfg.granularity,
                                )
                            try:
                                os.close(w_fd)
                            except OSError:
                                pass
                            _redirect_child_fds(p_cfg.run_dir)
                            if STARTUP_PYTHONHASHSEED is not None:
                                os.environ["PYTHONHASHSEED"] = STARTUP_PYTHONHASHSEED
                            probe_root = (p_cfg.project_root or project_root).resolve()
                            os.environ["REWIND_PROJECT_ROOT"] = str(probe_root)

                            from .protocol import open_raw_fd_file

                            # Rebind schedule & event writers to probe child's own run_dir
                            new_sched_path = p_cfg.run_dir / "schedule.bin"
                            sched_fp = open_raw_fd_file(new_sched_path, append=False)
                            if base_sched_bytes:
                                sched_fp.write(base_sched_bytes)
                                sched_fp.flush()
                            sched.schedule_writer.path = new_sched_path
                            sched.schedule_writer._fp = sched_fp

                            new_events_path = p_cfg.run_dir / "events.jsonl"
                            events_fp = open_raw_fd_file(new_events_path, append=False)
                            if base_events_bytes:
                                events_fp.write(base_events_bytes)
                                events_fp.flush()
                            sched.event_writer.path = new_events_path
                            sched.event_writer.defer_write = False
                            sched.event_writer._closed = False
                            sched.event_writer._fp = events_fp

                            session.run_dir = p_cfg.run_dir
                            session.seed = p_cfg.seed
                            session.forced_step = p_cfg.forced_step
                            session.forced_tid = p_cfg.forced_tid
                            session.probe_outcome_path = p_cfg.probe_outcome_path
                            session.probe_outcome_slot = p_cfg.probe_outcome_slot
                            if p_cfg.strategy:
                                session.strategy = p_cfg.strategy
                                sched.strategy = p_cfg.strategy
                            if sched.manifest is not None:
                                sched.manifest._run_dir = _orig.safe_realpath(p_cfg.run_dir)
                            probe_dir_real = _orig.safe_realpath(p_cfg.run_dir)
                            if hasattr(sched, "_hermetic_rw_roots") and probe_dir_real not in sched._hermetic_rw_roots:
                                sched._hermetic_rw_roots = (*sched._hermetic_rw_roots, probe_dir_real)
                            with _runtime._ACTIVE_SESSION_LOCK:
                                if session not in _runtime._ACTIVE_SESSION_STACK:
                                    _runtime._ACTIVE_SESSION_STACK.append(session)

                            sched.reseed_after_fork(
                                p_cfg.seed,
                                forced_step=p_cfg.forced_step,
                                forced_tid=p_cfg.forced_tid,
                            )
                            if p_cfg.unmanaged_block_ms > 0:
                                sched.unmanaged_block_ms = p_cfg.unmanaged_block_ms
                                sched._watchdog_stop = _orig.orig_Event()
                                sched._watchdog_done = _orig.orig_Event()
                                sched._watchdog_started = True
                                _orig.orig_start_new_thread(sched._watchdog_loop, ())
                            # Each probe gets its own wall clock, like an ordinary forked run.
                            probe_pw = _start_wall_watchdog(wall_ms)
                            set_active_process_watchdog(probe_pw)
                            return

                        p_wait_status = -1
                        probe_deadline: float | None = None
                        if wall_ms > 0:
                            probe_deadline = _orig.orig_monotonic() + (wall_ms + _wall_grace_ms(wall_ms)) / 1000.0 + 2.0
                        while True:
                            try:
                                wpid, st = os.waitpid(p_pid, os.WNOHANG if probe_deadline is not None else 0)
                            except InterruptedError:
                                continue
                            except ChildProcessError:
                                break
                            if wpid == p_pid:
                                p_wait_status = st
                                break
                            if probe_deadline is not None and _orig.orig_monotonic() >= probe_deadline:
                                try:
                                    _orig.orig_os_kill(p_pid, signal.SIGKILL)
                                except OSError:
                                    pass
                                while True:
                                    try:
                                        _, p_wait_status = os.waitpid(p_pid, 0)
                                        break
                                    except InterruptedError:
                                        continue
                                    except ChildProcessError:
                                        p_wait_status = -1
                                        break
                                break
                            _orig.orig_sleep(0.005)
                        p_res = _reconcile_attempt_result(
                            p_cfg, f"Mid-exec forked probe pid={p_pid}", p_wait_status, extra_env=extra_env
                        )
                        mid_exec_results.append(_build_run_response("fork", p_cfg, p_pid, p_res))

                    if was_patched_at_ckpt and not is_patched():
                        install_patches(
                            virtual_cpus=eff_cfg.virtual_cpus,
                            timezone=eff_cfg.timezone,
                            locale=eff_cfg.locale,
                            granularity=eff_cfg.granularity,
                        )
                    sched.event_writer._closed = True
                    sched.manifest = None
                    mid_exec_succeeded = True
                    raise RewindAbortError()

                session = build_session_from_config(
                    base_session_cfg,
                    include_paths=include_paths,
                    project_root=project_root,
                    mode=run_mode,
                    fork_from_step=eff_cfg.fork_from_step if run_mode == "fork" else None,
                    parent_schedule_path=(
                        eff_cfg.parent_schedule_path if run_mode in ("fork", "replay") else None
                    ),
                    unmanaged_block_ms=0,
                    checkpoint_step=checkpoint_step,
                    checkpoint_callback=_on_checkpoint,
                )
                had_order_env = "REWIND_TEST_ORDER_SEED" in os.environ
                prev_order_env = os.environ.get("REWIND_TEST_ORDER_SEED")
                if eff_cfg.test_order_seed is not None:
                    os.environ["REWIND_TEST_ORDER_SEED"] = str(eff_cfg.test_order_seed)
                try:
                    res = session.run(target_fn, write_result=False)
                finally:
                    if eff_cfg.test_order_seed is not None:
                        if had_order_env and prev_order_env is not None:
                            os.environ["REWIND_TEST_ORDER_SEED"] = prev_order_env
                        else:
                            os.environ.pop("REWIND_TEST_ORDER_SEED", None)
            if is_probe_child and active_probe_cfg is not None:
                exit_code = _flush_probe_result(
                    active_probe_cfg, res, "Probe finished without result"
                )
                probe_result_written = True
            else:
                msg = json.dumps(
                    {
                        "usedMidExecFork": mid_exec_succeeded,
                        "frozenGc": mid_exec_frozen,
                        "probes": mid_exec_results,
                    },
                    separators=(",", ":"),
                ).encode("utf-8")
                _orig.orig_os_makedirs(eff_cfg.run_dir, exist_ok=True)
                _write_all_fd(w_fd, msg)
                exit_code = 0
        except BaseException as exc:
            last_exc_msg = f"Probe child error: {exc}"
            if is_probe_child and active_probe_cfg is not None:
                try:
                    exit_code = _flush_probe_result(
                        active_probe_cfg,
                        session.result if session is not None else None,
                        last_exc_msg,
                    )
                    probe_result_written = True
                except BaseException:
                    exit_code = 1
            else:
                try:
                    _write_all_fd(
                        w_fd,
                        json.dumps({"usedMidExecFork": False, "frozenGc": False, "probes": []}).encode("utf-8"),
                    )
                except BaseException:
                    pass
                exit_code = 1
        finally:
            try:
                terminate_tracked_child_processes()
            except BaseException:
                pass
            for pw in (probe_pw, base_pw):
                if pw is not None:
                    try:
                        pw.stop()
                    except BaseException:
                        pass
            set_active_process_watchdog(None)
            if is_probe_child and active_probe_cfg is not None and not probe_result_written:
                try:
                    _flush_probe_result(
                        active_probe_cfg,
                        session.result if session is not None else None,
                        last_exc_msg or "Probe child exited before writing result",
                    )
                except BaseException:
                    pass
            if not is_probe_child:
                try:
                    os.close(w_fd)
                except OSError:
                    pass
                if ckpt_base_dir is not None:
                    try:
                        if is_patched():
                            uninstall_patches()
                        shutil.rmtree(ckpt_base_dir, ignore_errors=True)
                    except BaseException:
                        pass
            try:
                sys.stdout.flush()
                sys.stderr.flush()
            except BaseException:
                pass
            os._exit(exit_code)

    try:
        os.setpgid(pid, pid)  # also from the parent side, so killpg works even if the child has not run yet
    except OSError:
        pass
    os.close(w_fd)
    if was_patched:
        install_patches()

    budget_s: float | None = None
    deadline: float | None = None
    if wall_ms > 0:
        budget_s = (wall_ms + _wall_grace_ms(wall_ms)) / 1000.0 * (len(probe_configs) + 1) + 5.0
        deadline = _orig.orig_monotonic() + budget_s
    chunks: list[bytes] = []
    eof = False
    wait_status: int | None = None
    timed_out = False
    try:
        while True:
            if deadline is not None and _orig.orig_monotonic() >= deadline:
                timed_out = True
                break
            if wait_status is None:
                try:
                    wpid, st = os.waitpid(pid, os.WNOHANG)
                except InterruptedError:
                    wpid, st = 0, 0
                except ChildProcessError:
                    wpid, st = pid, -1
                if wpid == pid:
                    wait_status = st
            if eof:
                if wait_status is not None:
                    break
                _orig.orig_sleep(0.01)
                continue
            poll_s = 0.0 if wait_status is not None else 0.05
            if deadline is not None:
                poll_s = max(0.0, min(poll_s, deadline - _orig.orig_monotonic()))
            try:
                ready = _orig.orig_select_select([r_fd], [], [], poll_s)[0]
            except InterruptedError:
                continue
            if ready:
                data = _orig.orig_os_read(r_fd, 65536)
                if data:
                    chunks.append(data)
                else:
                    eof = True
            elif wait_status is not None:
                break  # the base is gone and nothing is buffered (a grandchild may still hold the pipe)
    finally:
        try:
            os.close(r_fd)
        except OSError:
            pass
        if wait_status is None:
            wait_status = _kill_and_reap_tree(pid)

    parsed: dict[str, Any] | None = None
    try:
        raw_payload = b"".join(chunks)
        if raw_payload:
            loaded = json.loads(raw_payload.decode("utf-8"))
            parsed = loaded if isinstance(loaded, dict) else None
    except Exception:
        parsed = None
    used_mid = bool(parsed.get("usedMidExecFork", False)) if parsed else False
    frozen = bool(parsed.get("frozenGc", False)) if parsed else False
    reported = list(parsed.get("probes", [])) if parsed else []

    base_exit, how = _describe_exit(wait_status)
    if timed_out:
        kind = "wall_timeout"
        why = (
            f"checkpoint tree (base pid={pid}) exceeded its {budget_s:.1f}s wall-clock deadline "
            f"(REWIND_WALL_TIMEOUT_MS={wall_ms} per process) before this probe reported; the tree was killed"
        )
    elif parsed is None and (base_exit is None or base_exit == 137):
        kind = "exception"
        why = f"checkpoint base pid={pid} {how} before reporting this probe"
    elif used_mid and len(reported) < len(probe_configs):
        kind = "exception"
        why = f"checkpoint base pid={pid} {how} without reporting this probe"
    else:
        # A clean "could not fork here" answer (or an ordinary early exit): the caller runs the probes cold.
        return used_mid, frozen, reported, False

    records = reported[: len(probe_configs)]
    for p_cfg in probe_configs[len(records):]:
        res = _publish_attempt_error(p_cfg, _attempt_slot(p_cfg, extra_env), kind, why)
        records.append(_build_run_response("fork", p_cfg, pid, res))
    return used_mid, frozen, records, True


_SERVER_ROOT_UNSET: Any = object()


def _execute_fork_at_step(
    raw: dict[str, Any],
    resolved_root: Path,
    out_stream: TextIO,
    *,
    allow_fork: bool = True,
    server_cwd: Path | None = None,
    default_project_root: Path | None = _SERVER_ROOT_UNSET,
) -> dict[str, Any]:
    """Handle `fork_at_step` checkpoint ladder RPC."""
    eff_cwd = _resolve_server_cwd(server_cwd)
    _push_server_cwd(eff_cwd)
    try:
        return _execute_fork_at_step_impl(
            raw,
            resolved_root,
            out_stream,
            allow_fork=allow_fork,
            eff_cwd=eff_cwd,
            default_project_root=default_project_root,
        )
    finally:
        _pop_server_cwd()


def _execute_fork_at_step_impl(
    raw: dict[str, Any],
    resolved_root: Path,
    out_stream: TextIO,
    *,
    allow_fork: bool = True,
    eff_cwd: Path,
    default_project_root: Path | None = _SERVER_ROOT_UNSET,
) -> dict[str, Any]:
    eff_default_root = (
        resolved_root
        if default_project_root is _SERVER_ROOT_UNSET
        else default_project_root
    )
    cfg_path, base_cfg, extra_env = _parse_run_request(
        raw, default_project_root=eff_default_root
    )
    base_cfg = _with_default_project_root(base_cfg, resolved_root)
    raw_ckpt = raw.get("checkpointStep", 0)
    if isinstance(raw_ckpt, str) and raw_ckpt.strip().upper() == "TARGET_START":
        checkpoint_step = 0
    elif raw_ckpt is None or (isinstance(raw_ckpt, str) and not raw_ckpt.strip()):
        checkpoint_step = 0
    elif isinstance(raw_ckpt, bool):
        raise ValueError("checkpointStep must be >= 0")
    else:
        checkpoint_step = int(raw_ckpt)
        if checkpoint_step < 0:
            raise ValueError("checkpointStep must be >= 0")

    raw_probes = raw.get("probes")
    if raw_probes is None:
        raw_probes = []
    if not isinstance(raw_probes, list):
        raise ValueError("probes must be a list of probe objects")
    if not raw_probes:
        single_slot = raw.get(
            "probeOutcomeSlot",
            raw.get("probe_outcome_slot", raw.get("slotIndex", raw.get("slot_index", base_cfg.probe_outcome_slot))),
        )
        raw_probes = [
            {
                "seed": base_cfg.seed,
                "runId": base_cfg.run_id,
                "runDir": str(base_cfg.run_dir),
                "forcedStep": base_cfg.forced_step,
                "forcedTid": base_cfg.forced_tid,
                "strategy": base_cfg.strategy,
                "probeOutcomeSlot": single_slot,
            }
        ]

    raw_po_path = raw.get("probeOutcomePath")
    top_probe_outcome_path = (
        resolve_base_path(str(raw_po_path).strip(), eff_cwd)
        if raw_po_path is not None and str(raw_po_path).strip()
        else base_cfg.probe_outcome_path
    )
    probe_configs = [
        _build_probe_config(base_cfg, p, idx, top_probe_outcome_path)
        for idx, p in enumerate(raw_probes)
    ]

    if checkpoint_step == 0 and _can_fork(allow_fork=allow_fork):
        already_frozen = bool(hasattr(gc, "get_freeze_count") and gc.get_freeze_count() > 0)
        froze_here = False
        frozen_gc = already_frozen
        if not already_frozen and hasattr(gc, "freeze"):
            gc.collect()
            gc.freeze()
            froze_here = True
            frozen_gc = True
        try:
            results = [
                _execute_forked(p_cfg, extra_env, out_stream)
                for p_cfg in probe_configs
            ]
        finally:
            if froze_here and hasattr(gc, "unfreeze"):
                gc.unfreeze()
        return {
            "ok": True,
            "type": "fork_at_step",
            "checkpointStep": 0,
            "usedMidExecFork": False,
            "frozenGc": frozen_gc,
            "probes": results,
        }

    if checkpoint_step > 0 and _can_fork(allow_fork=allow_fork):
        used_mid, frozen_gc, results, final = _execute_checkpoint_mid_exec(
            base_cfg,
            probe_configs,
            checkpoint_step,
            extra_env,
            resolved_root,
            out_stream,
            cfg_path=cfg_path,
        )
        if used_mid or final:
            return {
                "ok": True,
                "type": "fork_at_step",
                "checkpointStep": checkpoint_step,
                "usedMidExecFork": used_mid,
                "frozenGc": frozen_gc,
                "probes": results,
            }

    # Fallback: per-probe execution with fork_from_step = checkpoint_step & turbo_prefix_until_step = checkpoint_step
    fallback_sched: Path | None = None
    fallback_events: Path | None = None
    if base_cfg.parent_schedule_path and Path(base_cfg.parent_schedule_path).is_file():
        fallback_sched = Path(base_cfg.parent_schedule_path)
        if base_cfg.parent_events_path and Path(base_cfg.parent_events_path).is_file():
            fallback_events = Path(base_cfg.parent_events_path)
    elif checkpoint_step > 0:
        for stale_name in ("schedule.bin", "events.jsonl", "schedule_meta.json"):
            stale_path = base_cfg.run_dir / stale_name
            if stale_path.is_file() or stale_path.is_symlink():
                try:
                    stale_path.unlink()
                except OSError:
                    pass
        _run_probe_fallback(
            base_cfg,
            extra_env,
            resolved_root,
            out_stream,
            allow_fork=allow_fork,
            base_cfg_path=cfg_path,
        )
        if (base_cfg.run_dir / "schedule.bin").is_file():
            fallback_sched = base_cfg.run_dir / "schedule.bin"
            if (base_cfg.run_dir / "events.jsonl").is_file():
                fallback_events = base_cfg.run_dir / "events.jsonl"

    fallback_results: list[dict[str, Any]] = []
    for p_cfg in probe_configs:
        # The parent schedule may be this probe's own output schedule.bin: RewindSession reads the
        # parent into memory before opening its writers, so the requested fork mode is honoured.
        if checkpoint_step > 0 and fallback_sched is not None:
            eff_p_cfg = replace(
                p_cfg,
                mode="fork",
                fork_from_step=checkpoint_step,
                turbo_prefix_until_step=checkpoint_step,
                parent_schedule_path=fallback_sched,
                parent_events_path=fallback_events or p_cfg.parent_events_path,
            )
        else:
            eff_p_cfg = p_cfg
        fallback_results.append(
            _run_probe_fallback(
                eff_p_cfg,
                extra_env,
                resolved_root,
                out_stream,
                allow_fork=allow_fork,
                base_cfg_path=cfg_path,
            )
        )

    return {
        "ok": True,
        "type": "fork_at_step",
        "checkpointStep": checkpoint_step,
        "usedMidExecFork": False,
        "frozenGc": False,
        "probes": fallback_results,
    }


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
    frozen = False

    try:
        if initial_patched:
            uninstall_patches()
        server_cwd = _resolve_server_cwd()
        _push_server_cwd(server_cwd)
        pushed_server_cwd = True
        has_server_project_root = project_root is not None and (
            isinstance(project_root, Path) or bool(str(project_root).strip())
        )
        explicit_server_root = (
            resolve_base_path(project_root, server_cwd)
            if has_server_project_root
            else None
        )
        env_project_root = os.environ.get("REWIND_PROJECT_ROOT", "").strip()
        resolved_root = (
            explicit_server_root
            if explicit_server_root is not None
            else (
                resolve_base_path(env_project_root, server_cwd)
                if env_project_root
                else server_cwd
            )
        )
        if str(resolved_root) not in sys.path:
            sys.path.insert(0, str(resolved_root))
        with redirect_stdout(sys.stderr):
            _preimport_target_hints(target_hints, resolved_root)
        if allow_fork and hasattr(gc, "freeze"):
            gc.collect()
            gc.freeze()
            frozen = True

        for raw_line in _rpc_lines(in_stream, parent_pids, initial_ppid):
            if isinstance(raw_line, _InvalidUtf8RpcLine):
                _write_json_line(
                    out_stream,
                    {"ok": False, "error": f"Invalid request UTF-8: {raw_line.decode_error}"},
                )
                continue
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
                        "pythonHashSeed": STARTUP_PYTHONHASHSEED,
                    },
                )
                continue

            if req_type == "shutdown":
                _write_json_line(out_stream, {"ok": True, "type": "shutdown"})
                return 0

            if req_type == "fork_at_step":
                try:
                    resp = _execute_fork_at_step(
                        raw,
                        resolved_root,
                        out_stream,
                        allow_fork=allow_fork,
                        default_project_root=explicit_server_root,
                    )
                except HarnessConfigError as exc:
                    run_dir = _extract_run_dir_from_request(raw)
                    if run_dir is not None:
                        _write_harness_error_result(run_dir, str(exc))
                    _write_json_line(out_stream, {"ok": False, "error": str(exc)})
                    continue
                except Exception as exc:
                    _write_json_line(out_stream, {"ok": False, "error": str(exc)})
                    continue
                _write_json_line(out_stream, resp)
                continue

            if req_type not in (None, "run"):
                _write_json_line(out_stream, {"ok": False, "error": f"Unknown request type: {req_type!r}"})
                continue

            try:
                cfg_path, cfg, extra_env = _parse_run_request(
                    raw, default_project_root=explicit_server_root
                )
                cfg = _with_default_project_root(cfg, resolved_root)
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
                    resp = _execute_forked(
                        cfg,
                        extra_env,
                        out_stream,
                        cfg_path=cfg_path,
                        default_project_root=explicit_server_root,
                    )
                else:
                    # Never run a target inside the server: fresh exec with isolated stdio, env and cwd.
                    resp = _execute_subprocess(
                        cfg_path,
                        cfg,
                        extra_env,
                        resolved_root,
                    )
            except Exception as exc:
                _write_json_line(
                    out_stream,
                    {"ok": False, "runId": cfg.run_id, "error": f"Execution error: {exc}"},
                )
                continue

            _write_json_line(out_stream, resp)
        return 0
    finally:
        if "pushed_server_cwd" in locals() and pushed_server_cwd:
            _pop_server_cwd()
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
