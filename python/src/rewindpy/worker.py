"""Worker entrypoint (`python -m rewindpy.worker`) invoked by rewindpy CLI."""

from __future__ import annotations

import importlib.util
import inspect
import os
import runpy
import shlex
import sys
import unittest
from pathlib import Path
from typing import Any, Callable

from . import _orig
from .patch import install_patches
from .protocol import FailureInfo, WorkerConfig, WorkerResult, read_worker_config, write_worker_result
from .runtime import RewindSession, RewindUnsupportedPythonError, ensure_supported_python
from .scheduler import (
    ProcessWatchdog,
    resolve_parent_pid,
    resolve_wall_timeout_ms,
    set_active_process_watchdog,
    should_watch_stdin_eof,
)


def _load_module_from_path(file_path: Path) -> Any:
    mod_name = f"_rewind_target_{file_path.stem}"
    spec = importlib.util.spec_from_file_location(mod_name, str(file_path))
    if spec is None or spec.loader is None:
        raise ImportError(f"Could not load module spec from {file_path}")
    module = importlib.util.module_from_spec(spec)
    sys.modules[mod_name] = module
    spec.loader.exec_module(module)
    return module


def _build_target_callable(cfg: WorkerConfig, project_root: Path) -> tuple[Callable[[], Any], list[Path]]:
    target = cfg.target
    is_single_target = (
        len(target) < 255
        and not any(ch.isspace() for ch in target)
        and not target.startswith("-")
    )
    target_exists = False
    if is_single_target:
        raw_path = Path(target)
        resolved_target = raw_path.resolve() if raw_path.is_absolute() else (project_root / raw_path).resolve()
        file_part = target.split("::", 1)[0]
        raw_file_part = Path(file_part)
        resolved_file_part = raw_file_part.resolve() if raw_file_part.is_absolute() else (project_root / raw_file_part).resolve()
        try:
            target_exists = resolved_target.exists() or (
                "::" in target and resolved_file_part.exists()
            )
        except OSError:
            target_exists = False

    if cfg.target_kind != "script" and not target_exists and not is_single_target:
        raw_args = shlex.split(target)
        include_paths = [project_root]
        pytest_args: list[str] = []
        expect_opt_value = False
        value_flags = {
            "-k",
            "-m",
            "-o",
            "-W",
            "--tb",
            "--maxfail",
            "-c",
            "--basetemp",
            "--rootdir",
            "--deselect",
        }
        for arg in raw_args:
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
            arg_parts = arg.split("::")
            cand_resolved: Path | None = None
            cand_exists = False
            if arg_parts[0] and len(arg_parts[0]) < 255:
                cand = Path(arg_parts[0])
                cand_resolved = cand.resolve() if cand.is_absolute() else (project_root / cand).resolve()
                try:
                    cand_exists = cand_resolved.exists()
                except OSError:
                    cand_exists = False
            if cand_resolved is not None and cand_exists:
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
            import pytest
            rc = pytest.main(["-q", "--no-header", "--no-summary", "-p", "no:cacheprovider", *pytest_args])
            if rc not in (0, 5):
                raise AssertionError(f"pytest exited with code {rc}")

        return run_pytest_args, include_paths

    if "::" in target or cfg.target_kind == "pytest":
        parts = target.split("::")
        file_part = parts[0]
        file_path = Path(file_part)
        if not file_path.is_absolute():
            file_path = (project_root / file_path).resolve()
        else:
            file_path = file_path.resolve()

        include_paths = [project_root]
        if file_path.parent != project_root:
            include_paths.append(file_path.parent)

        if len(parts) == 1:
            def run_pytest_file() -> None:
                import pytest
                rc = pytest.main(["-q", "--no-header", "--no-summary", "-p", "no:cacheprovider", str(file_path)])
                if rc not in (0, 5):
                    raise AssertionError(f"pytest exited with code {rc}")
            return run_pytest_file, include_paths

        if "[" not in parts[-1]:
            try:
                mod = _load_module_from_path(file_path)
                obj: Any = mod
                if len(parts) == 2:
                    fn = getattr(obj, parts[1])
                    if not isinstance(fn, type) and not inspect.iscoroutinefunction(fn):
                        sig = inspect.signature(fn)
                        if len(sig.parameters) == 0:
                            return fn, include_paths
                elif len(parts) == 3:
                    cls = getattr(obj, parts[1])
                    if not (isinstance(cls, type) and issubclass(cls, unittest.TestCase)):
                        inst = cls()
                        method = getattr(inst, parts[2])
                        if not inspect.iscoroutinefunction(method):
                            sig = inspect.signature(method)
                            if len(sig.parameters) == 0:
                                def run_method() -> None:
                                    if hasattr(inst, "setup_method"):
                                        inst.setup_method(method)
                                    try:
                                        method()
                                    finally:
                                        if hasattr(inst, "teardown_method"):
                                            inst.teardown_method(method)
                                return run_method, include_paths
            except ImportError:
                pass

        # Fallback to pytest for tests requiring fixtures / parametrization
        node_spec = f"{file_path}::{'::'.join(parts[1:])}"

        def run_pytest_node() -> None:
            import pytest
            rc = pytest.main(["-q", "--no-header", "--no-summary", "-p", "no:cacheprovider", node_spec])
            if rc not in (0, 5):
                raise AssertionError(f"pytest exited with code {rc}")
        return run_pytest_node, include_paths

    # Script mode
    script_path = Path(target)
    if not script_path.is_absolute():
        script_path = (project_root / script_path).resolve()
    else:
        script_path = script_path.resolve()
    include_paths = [project_root]
    if script_path.parent != project_root:
        include_paths.append(script_path.parent)

    def run_script() -> None:
        runpy.run_path(str(script_path), run_name="__main__")

    return run_script, include_paths


def _make_error_result(cfg: WorkerConfig, message: str, *, write_result: bool) -> WorkerResult:
    """Build an error WorkerResult and optionally write .worker_result.json."""
    res = WorkerResult(
        status="error",
        exit_code=1,
        steps=0,
        virtual_time_ns=0,
        event_count=0,
        event_hash="sha256:" + "0" * 64,
        failure=FailureInfo(kind="exception", message=message),
    )
    if write_result:
        write_worker_result(cfg.run_dir / ".worker_result.json", res)
    return res


def execute_worker_config(cfg: WorkerConfig, *, write_result: bool = True) -> WorkerResult:
    """Execute a WorkerConfig under RewindSession and return its WorkerResult."""
    try:
        ensure_supported_python()
    except RewindUnsupportedPythonError as exc:
        sys.stderr.write(f"rewindpy.worker: {exc}\n")
        return _make_error_result(cfg, str(exc), write_result=write_result)

    # Install patches BEFORE importing any test/target code
    install_patches(
        virtual_cpus=cfg.virtual_cpus,
        timezone=cfg.timezone,
        locale=cfg.locale,
        granularity=cfg.granularity,
    )

    project_root = (cfg.project_root or Path.cwd()).resolve()
    if str(project_root) not in sys.path:
        sys.path.insert(0, str(project_root))

    try:
        target_fn, include_paths = _build_target_callable(cfg, project_root)
    except Exception as exc:
        sys.stderr.write(f"rewindpy.worker: failed to load target {cfg.target!r}: {exc}\n")
        return _make_error_result(cfg, f"Target load error: {exc}", write_result=write_result)

    session = RewindSession(
        run_dir=cfg.run_dir,
        mode=cfg.mode,
        strategy=cfg.strategy,
        seed=cfg.seed,
        depth=cfg.depth,
        max_steps=cfg.max_steps,
        timeout_virtual_ns=cfg.timeout_virtual_ns,
        preempt_on=cfg.preempt_on,
        include_paths=include_paths,
        project_root=project_root,
        fork_from_step=cfg.fork_from_step,
        parent_schedule_path=cfg.parent_schedule_path,
        unmanaged_block_ms=cfg.unmanaged_block_ms,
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
        forced_step=cfg.forced_step,
        forced_tid=cfg.forced_tid,
        record_branch_points=cfg.record_branch_points,
        test_id=cfg.target,
    )
    had_order_env = "REWIND_TEST_ORDER_SEED" in os.environ
    prev_order_env = os.environ.get("REWIND_TEST_ORDER_SEED")
    if cfg.test_order_seed is not None:
        os.environ["REWIND_TEST_ORDER_SEED"] = str(cfg.test_order_seed)
    try:
        return session.run(target_fn, write_result=write_result)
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

    cfg = read_worker_config(config_path)
    ppid = resolve_parent_pid(fallback_ppid=_orig.orig_os_getppid())
    wall_ms = resolve_wall_timeout_ms(default_ms=120_000)
    watch_stdin = should_watch_stdin_eof(default_piped=True)
    pw = ProcessWatchdog(
        parent_pids=(ppid,) if ppid is not None else (),
        wall_timeout_ms=wall_ms,
        watch_stdin=watch_stdin,
    )
    set_active_process_watchdog(pw)
    try:
        result = execute_worker_config(cfg, write_result=True)
    finally:
        pw.stop()
        set_active_process_watchdog(None)
    return result.exit_code


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
