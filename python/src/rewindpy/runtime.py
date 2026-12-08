"""Runtime checks (GIL enforcement) and RewindSession lifecycle."""

from __future__ import annotations

import os
import sys
import sysconfig
from pathlib import Path
from typing import Any, Callable

from .monitor import RewindMonitor
from .patch import apply_session_timezone, install_patches, restore_session_timezone
from .protocol import EventWriter, ScheduleWriter, WorkerResult, write_worker_result
from .scheduler import RewindAbortError, RewindScheduler, get_active_scheduler


class RewindUnsupportedPythonError(RuntimeError):
    """Raised when running on unsupported Python version or free-threaded (no-GIL) build."""


def ensure_supported_python() -> None:
    """Verify CPython >= 3.12 with GIL enabled; refuse free-threaded builds cleanly."""
    if sys.version_info < (3, 12):
        raise RewindUnsupportedPythonError(
            f"rewindpy requires CPython >= 3.12, got {sys.version_info.major}.{sys.version_info.minor}"
        )
    py_gil_disabled = sysconfig.get_config_var("Py_GIL_DISABLED")
    is_gil_enabled = getattr(sys, "_is_gil_enabled", lambda: True)()
    if py_gil_disabled == 1 or not is_gil_enabled:
        raise RewindUnsupportedPythonError(
            "rewindpy requires GIL-enabled CPython; free-threaded (no-GIL) Python builds are unsupported"
        )


class RewindSession:
    """Context manager executing Python code under deterministic single-token scheduling."""

    def __init__(
        self,
        *,
        run_dir: str | Path,
        mode: str = "run",
        strategy: str = "pct",
        seed: int = 0,
        depth: int = 3,
        max_steps: int = 100_000,
        timeout_virtual_ns: int = 30_000_000_000,
        preempt_on: str = "line",
        include_paths: list[str | Path] | None = None,
        project_root: str | Path | None = None,
        fork_from_step: int | None = None,
        parent_schedule_path: str | Path | None = None,
        unmanaged_block_ms: int | None = None,
        exit_on_hang: bool = False,
        suppress_exceptions: bool = True,
        detect_external_io: bool = False,
        fail_on_external_io: bool = False,
        fault_inject: list[str] | tuple[str, ...] | set[str] | None = None,
        virtual_cpus: int = 4,
        timezone: str = "UTC",
        locale: str = "ROOT",
        granularity: str = "full",
    ) -> None:
        ensure_supported_python()
        if get_active_scheduler() is not None:
            raise RuntimeError("Nested RewindSession is not supported")

        self.run_dir = Path(run_dir)
        self.run_dir.mkdir(parents=True, exist_ok=True)
        self.mode = mode
        self.strategy = strategy
        self.seed = seed
        self.depth = depth
        self.max_steps = max_steps
        self.timeout_virtual_ns = timeout_virtual_ns
        self.preempt_on = preempt_on
        self.project_root = os.path.abspath(os.fspath(project_root)) if project_root else os.getcwd()
        if include_paths is not None:
            self.include_paths = [os.path.abspath(os.fspath(p)) for p in include_paths]
        else:
            self.include_paths = [self.project_root]
        self.fork_from_step = fork_from_step
        self.parent_schedule_path = str(parent_schedule_path) if parent_schedule_path else None
        if unmanaged_block_ms is None:
            env_ms = os.environ.get("REWIND_UNMANAGED_BLOCK_MS")
            unmanaged_block_ms = int(env_ms) if env_ms else 2000
        self.unmanaged_block_ms = unmanaged_block_ms
        self.exit_on_hang = exit_on_hang
        self.suppress_exceptions = suppress_exceptions
        self.detect_external_io = bool(detect_external_io)
        self.fail_on_external_io = bool(fail_on_external_io)
        self.fault_inject = tuple(fault_inject) if fault_inject else ()
        self.virtual_cpus = max(1, int(virtual_cpus))
        self.timezone = str(timezone or "UTC")
        self.locale = str(locale or "ROOT")
        self.granularity = str(granularity or "full").strip().lower() or "full"

        self._schedule_writer: ScheduleWriter | None = None
        self._event_writer: EventWriter | None = None
        self.scheduler: RewindScheduler | None = None
        self.monitor: RewindMonitor | None = None
        self.result: WorkerResult | None = None
        self._tz_state: tuple[bool, str | None] | None = None

    def __enter__(self) -> RewindSession:
        install_patches(
            virtual_cpus=self.virtual_cpus,
            timezone=self.timezone,
            locale=self.locale,
            granularity=self.granularity,
        )
        self._tz_state = apply_session_timezone(self.timezone)
        try:
            self._schedule_writer = ScheduleWriter(self.run_dir / "schedule.bin", seed=self.seed)
            self._event_writer = EventWriter(self.run_dir / "events.jsonl")
            self.scheduler = RewindScheduler(
                mode=self.mode,
                strategy=self.strategy,
                seed=self.seed,
                depth=self.depth,
                max_steps=self.max_steps,
                timeout_virtual_ns=self.timeout_virtual_ns,
                schedule_writer=self._schedule_writer,
                event_writer=self._event_writer,
                project_root=self.project_root,
                fork_from_step=self.fork_from_step,
                parent_schedule_path=self.parent_schedule_path,
                unmanaged_block_ms=self.unmanaged_block_ms,
                exit_on_hang=self.exit_on_hang,
                detect_external_io=self.detect_external_io,
                fail_on_external_io=self.fail_on_external_io,
                fault_inject=self.fault_inject,
                virtual_cpus=self.virtual_cpus,
                timezone=self.timezone,
                locale=self.locale,
                granularity=self.granularity,
            )
            self.monitor = RewindMonitor(
                self.scheduler,
                preempt_on=self.preempt_on,
                granularity=self.granularity,
                include_paths=self.include_paths,
                project_root=self.project_root,
            )
            self.scheduler.start()
            self.monitor.start()
        except BaseException:
            if self._tz_state is not None:
                had_tz, prev_tz = self._tz_state
                self._tz_state = None
                restore_session_timezone(had_tz, prev_tz)
            raise
        return self

    def __exit__(self, exc_type: Any, exc_val: BaseException | None, exc_tb: Any) -> bool:
        try:
            try:
                if self.monitor is not None:
                    self.monitor.stop()
            finally:
                if self.scheduler is not None:
                    status, exit_code, failure, event_hash, event_count = self.scheduler.finish(exc_val)
                    self.result = WorkerResult(
                        status=status,
                        exit_code=exit_code,
                        steps=self.scheduler.current_step,
                        virtual_time_ns=self.scheduler.virtual_time_ns,
                        event_count=event_count,
                        event_hash=event_hash,
                        failure=failure,
                    )
        finally:
            if self._tz_state is not None:
                had_tz, prev_tz = self._tz_state
                self._tz_state = None
                restore_session_timezone(had_tz, prev_tz)
        if exc_val is not None:
            if isinstance(exc_val, RewindAbortError) or self.suppress_exceptions:
                return True
        return False

    def run(self, fn: Callable[[], Any], write_result: bool = False) -> WorkerResult:
        """Execute fn() inside this RewindSession and return WorkerResult."""
        with self:
            fn()
        assert self.result is not None
        if write_result:
            write_worker_result(self.run_dir / ".worker_result.json", self.result)
        return self.result
