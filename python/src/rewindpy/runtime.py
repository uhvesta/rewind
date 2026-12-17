"""Runtime checks (GIL enforcement) and RewindSession lifecycle."""

from __future__ import annotations

import gc
import inspect
import locale as _locale
import os
import sys
import sysconfig
import warnings
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Callable

from . import _orig
from .crash_slicer import PythonCrashSlice, slice_live_traceback
from .manifest import (
    StaticMutationSnapshot,
    TempPathTracker,
    capture_static_mutation_snapshot,
    diff_static_mutation_snapshots,
)
from .monitor import RewindMonitor
from .patch import (
    apply_session_timezone,
    install_patches,
    reset_tempfile_name_sequence,
    reset_uuid_state,
    restore_session_timezone,
    restore_tempfile_state,
    restore_uuid_state,
    snapshot_tempfile_state,
    snapshot_uuid_state,
)
from .protocol import (
    STARTUP_PYTHONHASHSEED,
    VALID_STRATEGIES,
    EventWriter,
    FailureInfo,
    HarnessConfigError,
    ProbeOutcome,
    ScheduleWriter,
    WorkerResult,
    load_parent_events,
    load_parent_schedule_meta,
    normalize_preempt_on,
    parse_reseed_event,
    read_schedule_bin,
    write_probe_outcome,
    write_worker_result,
)
from .scheduler import RewindAbortError, RewindScheduler, get_active_scheduler


@dataclass(slots=True)
class StateLeakSnapshot:
    environ: dict[str, str]
    cwd: str
    sys_path: list[str]
    locale_str: str | None
    warnings_filters: list[Any]
    live_os_thread_ids: set[int]
    live_managed_tids: set[int]
    mock_patches: set[int]
    modules: dict[str, int]


def capture_state_snapshot(*, threads_only: bool = False, exclude_tz: bool = False) -> StateLeakSnapshot:
    """Capture process/thread global state for leak detection."""
    if threads_only:
        env: dict[str, str] = {}
        cwd = ""
        sys_path: list[str] = []
        locale_str: str | None = None
        warnings_filters: list[Any] = []
    else:
        excluded = {"PYTEST_CURRENT_TEST"}
        if exclude_tz:
            excluded.add("TZ")
        env = {k: v for k, v in os.environ.items() if k not in excluded}
        try:
            cwd = os.getcwd()
        except OSError as exc:
            cwd = f"<error:{exc}>"
        sys_path = list(sys.path)
        try:
            locale_str = _locale.setlocale(_locale.LC_ALL, None)
        except Exception:
            locale_str = None
        warnings_filters = list(warnings.filters)

    live_os_thread_ids = {
        id(t) for t in _orig.orig_enumerate() if not t.daemon and t.is_alive()
    }
    sched = get_active_scheduler()
    if sched is not None:
        live_managed_tids = {
            mt.tid
            for mt in sched._threads.values()
            if mt.tid != 0 and mt.state != "finished" and not mt.daemon
        }
    else:
        live_managed_tids = set()

    patch_type = getattr(sys.modules.get("unittest.mock"), "_patch", None)
    active = getattr(patch_type, "_active_patches", None) or ()
    return StateLeakSnapshot(
        mock_patches=set() if threads_only else {id(p) for p in active},
        modules={} if threads_only else {k: id(v) for k, v in list(sys.modules.items())},
        environ=env,
        cwd=cwd,
        sys_path=sys_path,
        locale_str=locale_str,
        warnings_filters=warnings_filters,
        live_os_thread_ids=live_os_thread_ids,
        live_managed_tids=live_managed_tids,
    )


def diff_state_snapshots(
    before: StateLeakSnapshot,
    after: StateLeakSnapshot,
    *,
    threads_only: bool = False,
    ignore_sys_path_roots: tuple[str, ...] = (),
) -> str:
    """Return human-readable diff between two StateLeakSnapshots, or empty string if clean."""
    diffs: list[str] = []
    if not threads_only:
        leaked = after.mock_patches - before.mock_patches
        if leaked:
            diffs.append(f"leaked_mock_patches={len(leaked)}")
        replaced = sorted(k for k in before.modules.keys() & after.modules.keys()
                          if before.modules[k] != after.modules[k])
        removed_modules = sorted(before.modules.keys() - after.modules.keys())
        if replaced:
            diffs.append(f"sys_modules_replaced={replaced}")
        if removed_modules:
            diffs.append(f"sys_modules_removed={removed_modules}")
        added = sorted(after.environ.keys() - before.environ.keys())
        removed = sorted(before.environ.keys() - after.environ.keys())
        changed = sorted(
            k for k in (before.environ.keys() & after.environ.keys()) if before.environ[k] != after.environ[k]
        )
        if added:
            diffs.append(f"env_added={added}")
        if removed:
            diffs.append(f"env_removed={removed}")
        if changed:
            diffs.append(f"env_changed={changed}")
        if after.cwd != before.cwd:
            diffs.append(f"cwd={before.cwd!r}->{after.cwd!r}")
        if after.sys_path != before.sys_path:
            if ignore_sys_path_roots:
                norm_roots_list: list[str] = []
                for r in ignore_sys_path_roots:
                    if isinstance(r, (str, bytes, os.PathLike)):
                        try:
                            rp_root = os.path.realpath(r)
                        except (TypeError, ValueError, OSError):
                            continue
                        norm_roots_list.append(
                            os.fsdecode(rp_root) if isinstance(rp_root, bytes) else rp_root
                        )
                norm_roots = tuple(norm_roots_list)
                def _is_ignored(p: Any) -> bool:
                    if not isinstance(p, (str, bytes, os.PathLike)):
                        return False
                    try:
                        rp = os.path.realpath(p)
                    except (TypeError, ValueError, OSError):
                        return False
                    rp_str = os.fsdecode(rp) if isinstance(rp, bytes) else rp
                    return any(rp_str == root or rp_str.startswith(root + os.sep) for root in norm_roots)
                before_filtered = tuple(p for p in before.sys_path if not _is_ignored(p))
                after_filtered = tuple(p for p in after.sys_path if not _is_ignored(p))
            else:
                before_filtered = tuple(before.sys_path)
                after_filtered = tuple(after.sys_path)
            if after_filtered != before_filtered:
                diffs.append(f"sys.path_changed({len(before.sys_path)}->{len(after.sys_path)})")
        if after.locale_str != before.locale_str:
            diffs.append(f"locale={before.locale_str!r}->{after.locale_str!r}")
        if after.warnings_filters != before.warnings_filters:
            diffs.append(
                f"warnings.filters_changed({len(before.warnings_filters)}->{len(after.warnings_filters)})"
            )

    new_os = after.live_os_thread_ids - before.live_os_thread_ids
    new_managed = after.live_managed_tids - before.live_managed_tids
    if new_os or new_managed:
        diffs.append(f"leaked_threads(os={len(new_os)},managed={len(new_managed)})")

    return "; ".join(diffs)


class RewindUnsupportedPythonError(RuntimeError):
    """Raised when running on unsupported Python version or free-threaded (no-GIL) build."""


def ensure_supported_python() -> None:
    """Verify CPython >= 3.10 with GIL enabled; refuse free-threaded builds cleanly."""
    if sys.version_info < (3, 10):
        raise RewindUnsupportedPythonError(
            f"rewindpy requires CPython >= 3.10, got {sys.version_info[0]}.{sys.version_info[1]}"
        )
    py_gil_disabled = sysconfig.get_config_var("Py_GIL_DISABLED")
    is_gil_enabled = getattr(sys, "_is_gil_enabled", lambda: True)()
    if py_gil_disabled == 1 or not is_gil_enabled:
        raise RewindUnsupportedPythonError(
            "rewindpy requires GIL-enabled CPython; free-threaded (no-GIL) Python builds are unsupported"
        )


_ACTIVE_SESSION_LOCK = _orig.orig_Lock()
_ACTIVE_SESSION_STACK: list[RewindSession] = []
_ENTERING_SESSION: RewindSession | None = None


def _reset_sessions_after_fork() -> None:
    global _ACTIVE_SESSION_LOCK, _ENTERING_SESSION
    _ACTIVE_SESSION_STACK.clear()
    _ENTERING_SESSION = None
    _ACTIVE_SESSION_LOCK = _orig.orig_Lock()


if hasattr(os, "register_at_fork"):
    os.register_at_fork(after_in_child=_reset_sessions_after_fork)



def get_active_session() -> RewindSession | None:
    """Return the currently active RewindSession, if any."""
    with _ACTIVE_SESSION_LOCK:
        return _ACTIVE_SESSION_STACK[-1] if _ACTIVE_SESSION_STACK else None


def mark_active_target_reached(name: str | None = None) -> None:
    """Mark the active RewindSession's target as reached, if one is active."""
    session = get_active_session()
    if session is not None:
        session.mark_target_reached(name)


def mark_active_target_not_reached(reason: str) -> None:
    """Mark the active RewindSession's target as not reached with reason, if one is active."""
    session = get_active_session()
    if session is not None:
        session.mark_target_not_reached(reason)


@dataclass(slots=True)
class _UnconsumedTargetReturn:
    """Marker returned when a target wrapper already drove one outer coroutine and rejected the inner return."""

    kind: str


def classify_unconsumed_target_return(value: Any, *, allow_coroutine: bool = False) -> str | None:
    """Return the type name if value is an unsupported awaitable, generator, or async generator."""
    if isinstance(value, _UnconsumedTargetReturn):
        return value.kind
    if inspect.iscoroutine(value):
        return None if allow_coroutine else "coroutine"
    if inspect.isawaitable(value) or inspect.isgenerator(value) or inspect.isasyncgen(value):
        return type(value).__name__
    return None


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
        preempt_on: str = "shared-op",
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
        clock_chaos: bool = False,
        clock_epoch_preset: str | None = None,
        listdir_shuffle: bool = False,
        hermetic_fs: bool = False,
        fail_on_unhermetic_fs: bool = False,
        gc_chaos: bool = False,
        test_order_seed: int | None = None,
        check_state_leak: bool = False,
        detect_subprocess: bool = False,
        detect_lock_cycles: bool = False,
        detect_races: bool = False,
        check_resource_leaks: bool = False,
        cancel_chaos: bool = False,
        seed_entropy: bool = False,
        pct_horizon: int | None = None,
        conflict_sites: list[str] | tuple[str, ...] | None = None,
        spurious_wakeups: bool = False,
        stale_reads: bool = False,
        timeout_chaos: bool = False,
        interrupt_chaos: bool = False,
        collection_shuffle: bool = False,
        check_static_mutation: bool = False,
        detect_port_leaks: bool = False,
        detect_check_then_act: bool = False,
        detect_fragile_asserts: bool = False,
        detect_temp_collisions: bool = False,
        first_concurrent_step: int | None = None,
        last_concurrent_step: int | None = None,
        record_manifest: bool = True,
        temp_tracker: TempPathTracker | None = None,
        test_id: str | None = None,
        target_name: str | None = None,
        track_target_reached: bool = False,
        step_cost_ns: int | None = None,
        sleep_jitter_pct: int | None = None,
        fail_on_unmanaged: bool = False,
        unmanaged_policy: str | None = None,
        forced_step: int | None = None,
        forced_tid: int | None = None,
        record_branch_points: bool = False,
        parent_events_path: str | Path | None = None,
        pass_fast: bool = False,
        debug: bool = False,
        turbo_prefix_until_step: int = 0,
        snapshot_keypoint_step: int | None = None,
        snapshot_control_pipe: str | None = None,
        _skip_static_mutation_hook: bool = False,
        _state_leak_threads_only: bool = False,
        target_bci_set: list[str] | tuple[str, ...] | None = None,
        use_stacklets: bool = False,
        probe_outcome_path: str | Path | None = None,
        probe_outcome_slot: int = 0,
        checkpoint_step: int | None = None,
        checkpoint_callback: Callable[[int, Any], None] | None = None,
        sql_row_shuffle: bool = False,
        detect_fs_case_mismatch: bool = False,
        check_obstruction_freedom: bool = False,
        tz_chaos: bool = False,
        locale_chaos: bool = False,
        fs_chaos: bool = False,
        dns_chaos: bool = False,
        net_record: bool = False,
        net_replay: bool = False,
        net_replay_path: str | Path | None = None,
        net_replay_frames: list[Any] | None = None,
        net_replay_allow_unrecorded_outbound: bool = False,
        detect_async_leaks: bool = False,
        replay_reseed_after_step: int | None = None,
        replay_reseed_seed: int | None = None,
        propagate_children: bool = False,
    ) -> None:
        ensure_supported_python()
        with _ACTIVE_SESSION_LOCK:
            if (
                _ACTIVE_SESSION_STACK
                or _ENTERING_SESSION is not None
                or get_active_scheduler() is not None
            ):
                raise RuntimeError("Nested RewindSession is not supported")

        self.run_dir = Path(run_dir)
        with _orig.suspend_blockbuster():
            _orig.orig_os_makedirs(self.run_dir, exist_ok=True)
        self.mode = mode
        norm_strategy = str(strategy or "pct").strip().lower() or "pct"
        if norm_strategy == "pct_sync":
            norm_strategy = "pct-sync"
        if norm_strategy not in VALID_STRATEGIES and norm_strategy != "replay":
            raise ValueError(
                f"Unsupported strategy {norm_strategy!r}; expected one of {', '.join(VALID_STRATEGIES)}"
            )
        self.strategy = norm_strategy
        self.seed = seed
        self.depth = depth
        self.max_steps = max_steps
        self.timeout_virtual_ns = timeout_virtual_ns
        self.preempt_on = normalize_preempt_on(preempt_on)
        with _orig.suspend_blockbuster():
            self.project_root = (
                _orig.safe_abspath(os.fspath(project_root))
                if project_root
                else _orig.orig_os_getcwd()
            )
            if include_paths is not None:
                self.include_paths = [_orig.safe_abspath(os.fspath(p)) for p in include_paths]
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
        self.clock_chaos = bool(clock_chaos)
        self.clock_epoch_preset = (
            str(clock_epoch_preset).strip() if clock_epoch_preset and str(clock_epoch_preset).strip() else None
        )
        self.listdir_shuffle = bool(listdir_shuffle)
        self.hermetic_fs = bool(hermetic_fs)
        self.fail_on_unhermetic_fs = bool(fail_on_unhermetic_fs)
        self.gc_chaos = bool(gc_chaos)
        self.test_order_seed: int | None = int(test_order_seed) if test_order_seed is not None else None
        self.check_state_leak = bool(check_state_leak)
        self.detect_subprocess = bool(detect_subprocess)
        self.detect_lock_cycles = bool(detect_lock_cycles)
        self.detect_races = bool(detect_races)
        self.check_resource_leaks = bool(check_resource_leaks)
        self.cancel_chaos = bool(cancel_chaos)
        self.seed_entropy = bool(seed_entropy)
        if pct_horizon is not None:
            pct_horizon_val = int(pct_horizon)
            if pct_horizon_val < 1:
                raise ValueError("pct_horizon must be >= 1")
            self.pct_horizon: int | None = pct_horizon_val
        else:
            self.pct_horizon = None
        self.conflict_sites = tuple(
            dict.fromkeys(str(s).strip() for s in (conflict_sites or ()) if str(s).strip())
        )
        self.spurious_wakeups = bool(spurious_wakeups)
        self.stale_reads = bool(stale_reads)
        self.timeout_chaos = bool(timeout_chaos)
        self.interrupt_chaos = bool(interrupt_chaos)
        self.collection_shuffle = bool(collection_shuffle)
        self.check_static_mutation = bool(check_static_mutation)
        self.detect_port_leaks = bool(detect_port_leaks)
        self.detect_check_then_act = bool(detect_check_then_act)
        self.detect_fragile_asserts = bool(detect_fragile_asserts)
        self.detect_temp_collisions = bool(detect_temp_collisions)
        self.first_concurrent_step = int(first_concurrent_step) if first_concurrent_step is not None else None
        self.last_concurrent_step = int(last_concurrent_step) if last_concurrent_step is not None else None
        self.record_manifest = bool(record_manifest)
        self.temp_tracker = temp_tracker
        self.test_id = str(test_id) if test_id is not None else None
        self.target_name: str | None = target_name if target_name is not None else self.test_id
        self.target_reached: bool | None = False if track_target_reached else None
        if step_cost_ns is not None:
            step_cost_val = int(step_cost_ns)
            if step_cost_val < 0:
                raise ValueError("step_cost_ns must be >= 0")
            self.step_cost_ns: int | None = step_cost_val
        else:
            self.step_cost_ns = None
        if sleep_jitter_pct is not None:
            sleep_jitter_val = int(sleep_jitter_pct)
            if sleep_jitter_val < 0:
                raise ValueError("sleep_jitter_pct must be >= 0")
            self.sleep_jitter_pct: int | None = sleep_jitter_val
        else:
            self.sleep_jitter_pct = None
        self.fail_on_unmanaged = bool(fail_on_unmanaged)
        self.unmanaged_policy: str | None = (
            str(unmanaged_policy).strip().lower()
            if unmanaged_policy is not None and str(unmanaged_policy).strip()
            else None
        )
        if forced_step is not None:
            forced_step_val = int(forced_step)
            if forced_step_val < 0:
                raise ValueError("forced_step must be >= 0")
            self.forced_step: int | None = forced_step_val
        else:
            self.forced_step = None
        if forced_tid is not None:
            forced_tid_val = int(forced_tid)
            if forced_tid_val < 0:
                raise ValueError("forced_tid must be >= 0")
            self.forced_tid: int | None = forced_tid_val
        else:
            self.forced_tid = None
        self.record_branch_points = bool(record_branch_points)
        self.parent_events_path = str(parent_events_path) if parent_events_path else None
        self.pass_fast = bool(pass_fast)
        self.debug = bool(debug)
        turbo_val = int(turbo_prefix_until_step or 0)
        if turbo_val < 0:
            raise ValueError("turbo_prefix_until_step must be >= 0")
        self.turbo_prefix_until_step = turbo_val
        if snapshot_keypoint_step is not None:
            kp_val = int(snapshot_keypoint_step)
            if kp_val < 0:
                raise ValueError("snapshot_keypoint_step must be >= 0")
            self.snapshot_keypoint_step: int | None = kp_val
        else:
            self.snapshot_keypoint_step = None
        if snapshot_control_pipe is not None:
            pipe_s = str(snapshot_control_pipe).strip()
            self.snapshot_control_pipe: str | None = pipe_s if pipe_s else None
        else:
            self.snapshot_control_pipe = None
        self._skip_static_mutation_hook = bool(_skip_static_mutation_hook)
        self._state_leak_threads_only = bool(_state_leak_threads_only)
        self.target_bci_set = tuple(
            dict.fromkeys(str(s).strip() for s in (target_bci_set or ()) if str(s).strip())
        )
        self.use_stacklets = bool(use_stacklets)
        self.probe_outcome_path: Path | None = (
            Path(probe_outcome_path) if probe_outcome_path is not None and str(probe_outcome_path).strip() else None
        )
        probe_slot_val = int(probe_outcome_slot)
        if probe_slot_val < 0:
            raise ValueError("probe_outcome_slot must be >= 0")
        self.probe_outcome_slot = probe_slot_val
        if checkpoint_step is not None:
            ckpt_val = int(checkpoint_step)
            if ckpt_val < 0:
                raise ValueError("checkpoint_step must be >= 0")
            self.checkpoint_step: int | None = ckpt_val
        else:
            self.checkpoint_step = None
        self.checkpoint_callback = checkpoint_callback
        self.sql_row_shuffle = bool(sql_row_shuffle)
        self.detect_fs_case_mismatch = bool(detect_fs_case_mismatch)
        self.check_obstruction_freedom = bool(check_obstruction_freedom)
        self.tz_chaos = bool(tz_chaos)
        self.locale_chaos = bool(locale_chaos)
        self.fs_chaos = bool(fs_chaos)
        self.dns_chaos = bool(dns_chaos)
        self.net_record = bool(net_record)
        self.net_replay_path: Path | None = Path(net_replay_path) if net_replay_path else None
        self.net_replay_frames: list[Any] | None = (
            list(net_replay_frames) if net_replay_frames is not None else None
        )
        self.net_replay = bool(
            net_replay or self.net_replay_path is not None or self.net_replay_frames is not None
        )
        self.net_replay_allow_unrecorded_outbound = bool(net_replay_allow_unrecorded_outbound)
        self.detect_async_leaks = bool(detect_async_leaks)
        if replay_reseed_after_step is not None:
            reseed_step_val = int(replay_reseed_after_step)
            if reseed_step_val < 0:
                raise ValueError("replay_reseed_after_step must be >= 0")
            self.replay_reseed_after_step: int | None = reseed_step_val
        else:
            self.replay_reseed_after_step = None
        self.replay_reseed_seed: int | None = (
            int(replay_reseed_seed) if replay_reseed_seed is not None else None
        )
        self.propagate_children = bool(propagate_children)
        self._prev_sota_config: Any = None
        self._prev_fs_chaos: Any = None
        self._prev_dns_chaos: Any = None
        self._prev_wire_controller: Any = None
        self._session_wire_controller: Any = None
        self.crash_slice: PythonCrashSlice | None = None

        self._schedule_writer: ScheduleWriter | None = None
        self._event_writer: EventWriter | None = None
        self.scheduler: RewindScheduler | None = None
        self.monitor: RewindMonitor | None = None
        self.result: WorkerResult | None = None
        self.python_hash_seed: str | None = STARTUP_PYTHONHASHSEED
        self._tz_state: tuple[bool, str | None] | None = None
        self._tempfile_state: tuple[Any, Any] | None = None
        self._uuid_state: tuple[bool, Any] | None = None
        self._tz_chaos_ctrl: Any = None
        self._locale_chaos_ctrl: Any = None
        self.effective_timezone: str = self.timezone
        self.effective_locale: str = self.locale
        self._state_snapshot: StateLeakSnapshot | None = None
        self._static_snapshot: StaticMutationSnapshot | None = None
        self._fn_name: str | None = None
        self._gc_was_enabled: bool = False

    def _resolve_initial_inputs(
        self,
    ) -> tuple[
        Any,
        Any,
        dict[int, int] | None,
        int,
        int,
        str | Path | None,
        bool,
        bool,
        list[Any] | None,
    ]:
        """Load and validate parent inputs and network replay frames before opening writers or mutating state."""
        parent_schedule = None
        parent_events_data = None
        parent_meta_points: dict[int, int] | None = None
        schedule_seed = self.seed
        resolved_parent_events_path: str | Path | None = self.parent_events_path

        if self.mode in ("replay", "fork"):
            if self.parent_schedule_path is None:
                raise ValueError(f"mode={self.mode} requires parent_schedule_path")
            parent_schedule = read_schedule_bin(self.parent_schedule_path)
            if self.mode == "replay" or (self.fork_from_step is not None and self.fork_from_step > 0):
                schedule_seed = parent_schedule[0].seed
            parent_events_data = load_parent_events(
                parent_events_path=self.parent_events_path,
                parent_schedule_path=self.parent_schedule_path,
                collect_turbo_raw=bool(self.turbo_prefix_until_step > 0),
                turbo_until=self.turbo_prefix_until_step,
            )
            if parent_events_data is not None and parent_events_data.resolved_path is not None:
                resolved_parent_events_path = parent_events_data.resolved_path
            parent_meta_points = load_parent_schedule_meta(self.parent_schedule_path)

        effective_sota_seed = schedule_seed
        if self.mode in ("replay", "fork"):
            reseed_points: dict[int, int] = {}
            if parent_events_data is not None:
                for ev_step, _t, _tid, _kind, op, _loc, res, detail in parent_events_data.events:
                    if op == "replay.reseed":
                        parsed_reseed = parse_reseed_event(ev_step, res, detail)
                        if parsed_reseed is not None:
                            reseed_points[parsed_reseed[0]] = parsed_reseed[1]
            if parent_meta_points:
                reseed_points.update(parent_meta_points)
            if self.replay_reseed_after_step is not None:
                reseed_seed = self.seed if self.replay_reseed_seed is None else self.replay_reseed_seed
                reseed_points[self.replay_reseed_after_step] = reseed_seed
            if 0 in reseed_points:
                effective_sota_seed = reseed_points[0]

        eff_net_replay = bool(
            self.net_replay
            or self.net_replay_path is not None
            or self.net_replay_frames is not None
        )
        sota_needed = bool(
            self.sql_row_shuffle
            or self.detect_fs_case_mismatch
            or self.detect_async_leaks
            or self.tz_chaos
            or self.locale_chaos
            or self.fs_chaos
            or self.dns_chaos
            or self.net_record
            or eff_net_replay
        )
        validated_net_frames: list[Any] | None = None
        if eff_net_replay:
            from . import detectors_sota as _sota

            with _orig.suspend_blockbuster():
                if self.net_replay_frames is not None:
                    validated_net_frames = _sota.load_net_replay_frames(self.net_replay_frames)
                elif self.net_replay_path is not None:
                    validated_net_frames = _sota.load_net_replay_frames(self.net_replay_path)

        return (
            parent_schedule,
            parent_events_data,
            parent_meta_points,
            schedule_seed,
            effective_sota_seed,
            resolved_parent_events_path,
            sota_needed,
            eff_net_replay,
            validated_net_frames,
        )

    def _rollback_enter(self) -> None:
        """Roll back initialized session components in reverse startup order."""
        mon = self.monitor
        self.monitor = None
        if mon is not None:
            try:
                mon.stop()
            except Exception:
                pass
        sched = self.scheduler
        self.scheduler = None
        if sched is not None:
            try:
                sched.set_monitor(None)
            except Exception:
                pass
            try:
                sched.rollback()
            except Exception:
                pass
        ew = self._event_writer
        self._event_writer = None
        if ew is not None:
            try:
                ew.close(discard=True)
            except Exception:
                pass
        sw = self._schedule_writer
        self._schedule_writer = None
        if sw is not None:
            try:
                sw.close()
            except Exception:
                pass
        self._state_snapshot = None
        self._static_snapshot = None
        if self._gc_was_enabled:
            self._gc_was_enabled = False
            gc.enable()
        try:
            self._restore_sota_config(skip_wire_validation=True)
        finally:
            try:
                self._restore_chaos_controllers()
            finally:
                self._restore_session_runtime_state()

    def _restore_session_runtime_state(self) -> None:
        """Restore session-level timezone, tempfile, and uuid state."""
        try:
            if self._tz_state is not None:
                had_tz, prev_tz = self._tz_state
                self._tz_state = None
                restore_session_timezone(had_tz, prev_tz)
        finally:
            try:
                if self._tempfile_state is not None:
                    tf_state = self._tempfile_state
                    self._tempfile_state = None
                    restore_tempfile_state(tf_state)
            finally:
                if self._uuid_state is not None:
                    u_state = self._uuid_state
                    self._uuid_state = None
                    restore_uuid_state(u_state)

    def __enter__(self) -> RewindSession:
        global _ENTERING_SESSION
        with _ACTIVE_SESSION_LOCK:
            if (
                _ACTIVE_SESSION_STACK
                or _ENTERING_SESSION is not None
                or get_active_scheduler() is not None
            ):
                raise RuntimeError("Nested RewindSession is not supported")
            if self.scheduler is not None or self.monitor is not None:
                raise RuntimeError("RewindSession is already active")
            _ENTERING_SESSION = self
        try:
            (
                parent_schedule,
                parent_events_data,
                parent_meta_points,
                schedule_seed,
                effective_sota_seed,
                resolved_parent_events_path,
                sota_needed,
                eff_net_replay,
                validated_net_frames,
            ) = self._resolve_initial_inputs()
            prev_tempfile_state = snapshot_tempfile_state()
            prev_uuid_state = snapshot_uuid_state()
            install_patches(
                virtual_cpus=self.virtual_cpus,
                timezone=self.timezone,
                locale=self.locale,
                granularity=self.granularity,
            )
            self._tempfile_state = prev_tempfile_state
            self._uuid_state = prev_uuid_state
            reset_tempfile_name_sequence()
            reset_uuid_state()
            self._tz_state = apply_session_timezone(self.timezone)
            if sota_needed:
                from . import detectors_sota as _sota

                self._prev_sota_config = _sota.get_sota_config()
                prev_wire = _sota.get_active_wire_controller()
                _sota_cfg = _sota.SotaRuntimeConfig(
                    seed=effective_sota_seed,
                    sql_row_shuffle=self.sql_row_shuffle,
                    detect_fs_case_mismatch=self.detect_fs_case_mismatch,
                    detect_async_leaks=self.detect_async_leaks,
                    tz_chaos=self.tz_chaos,
                    locale_chaos=self.locale_chaos,
                    fs_chaos=self.fs_chaos,
                    dns_chaos=self.dns_chaos,
                    net_record=self.net_record,
                    net_replay=eff_net_replay,
                    net_replay_path=self.net_replay_path,
                    net_replay_frames=validated_net_frames,
                    net_replay_allow_unrecorded_outbound=self.net_replay_allow_unrecorded_outbound,
                )
                use_isolated_wire = bool(
                    eff_net_replay
                    or self.net_record
                    or getattr(self._prev_sota_config, "net_replay", False)
                )
                if use_isolated_wire:
                    sess_wire = _sota.WireFrameNetController()
                    if eff_net_replay:
                        if validated_net_frames is not None:
                            sess_wire.load_replay_frames(
                                validated_net_frames,
                                allow_unrecorded_outbound=bool(
                                    self.net_replay_allow_unrecorded_outbound
                                ),
                            )
                        elif self.net_replay_allow_unrecorded_outbound:
                            with sess_wire._lock:
                                sess_wire._allow_unrecorded_outbound = True
                    self._prev_wire_controller = prev_wire
                    self._session_wire_controller = sess_wire
                    with _sota._SOTA_LOCK:
                        self._prev_fs_chaos = _sota._ACTIVE_FS_CHAOS
                        self._prev_dns_chaos = _sota._ACTIVE_DNS_CHAOS
                        _sota._ACTIVE_FS_CHAOS = _sota.FsChaosController(seed=effective_sota_seed)
                        _sota._ACTIVE_DNS_CHAOS = _sota.DnsChaosController(seed=effective_sota_seed)
                        _sota._ACTIVE_WIRE = sess_wire
                        _sota._SOTA_CONFIG = _sota_cfg
                        _sota._SOTA_ENABLED = bool(_sota_cfg.any_enabled)
                else:
                    with _sota._SOTA_LOCK:
                        self._prev_fs_chaos = _sota._ACTIVE_FS_CHAOS
                        self._prev_dns_chaos = _sota._ACTIVE_DNS_CHAOS
                        _sota._ACTIVE_FS_CHAOS = _sota.FsChaosController(seed=effective_sota_seed)
                        _sota._ACTIVE_DNS_CHAOS = _sota.DnsChaosController(seed=effective_sota_seed)
                    _sota.set_sota_config(_sota_cfg)
            self.effective_timezone = self.timezone
            self.effective_locale = self.locale
            if self.tz_chaos or self.locale_chaos:
                from . import detectors_sota as _sota

                if self.tz_chaos:
                    tz_ctrl = _sota.TimezoneChaosController()
                    self.effective_timezone = tz_ctrl.apply(effective_sota_seed)
                    self._tz_chaos_ctrl = tz_ctrl
                if self.locale_chaos:
                    loc_ctrl = _sota.LocaleChaosController()
                    self.effective_locale = loc_ctrl.apply(effective_sota_seed)
                    self._locale_chaos_ctrl = loc_ctrl
            self._schedule_writer = ScheduleWriter(self.run_dir / "schedule.bin", seed=schedule_seed)
            defer_events = bool(self.pass_fast and self.mode in ("run", "check") and not self.debug)
            self._event_writer = EventWriter(self.run_dir / "events.jsonl", defer_write=defer_events)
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
                parent_schedule=parent_schedule,
                parent_events_data=parent_events_data,
                parent_meta_points=parent_meta_points,
                unmanaged_block_ms=self.unmanaged_block_ms,
                exit_on_hang=self.exit_on_hang,
                detect_external_io=self.detect_external_io,
                fail_on_external_io=self.fail_on_external_io,
                fault_inject=self.fault_inject,
                virtual_cpus=self.virtual_cpus,
                timezone=self.effective_timezone,
                locale=self.effective_locale,
                granularity=self.granularity,
                clock_chaos=self.clock_chaos,
                clock_epoch_preset=self.clock_epoch_preset,
                listdir_shuffle=self.listdir_shuffle,
                hermetic_fs=self.hermetic_fs,
                fail_on_unhermetic_fs=self.fail_on_unhermetic_fs,
                gc_chaos=self.gc_chaos,
                test_order_seed=self.test_order_seed,
                check_state_leak=self.check_state_leak,
                detect_subprocess=self.detect_subprocess,
                detect_lock_cycles=self.detect_lock_cycles,
                detect_races=self.detect_races,
                check_resource_leaks=self.check_resource_leaks,
                cancel_chaos=self.cancel_chaos,
                seed_entropy=self.seed_entropy,
                pct_horizon=self.pct_horizon,
                conflict_sites=self.conflict_sites,
                spurious_wakeups=self.spurious_wakeups,
                stale_reads=self.stale_reads,
                timeout_chaos=self.timeout_chaos,
                interrupt_chaos=self.interrupt_chaos,
                collection_shuffle=self.collection_shuffle,
                check_static_mutation=self.check_static_mutation,
                detect_port_leaks=self.detect_port_leaks,
                detect_check_then_act=self.detect_check_then_act,
                detect_fragile_asserts=self.detect_fragile_asserts,
                detect_temp_collisions=self.detect_temp_collisions,
                first_concurrent_step=self.first_concurrent_step,
                last_concurrent_step=self.last_concurrent_step,
                record_manifest=self.record_manifest,
                temp_tracker=self.temp_tracker,
                test_id=self.test_id,
                step_cost_ns=self.step_cost_ns,
                sleep_jitter_pct=self.sleep_jitter_pct,
                fail_on_unmanaged=self.fail_on_unmanaged,
                unmanaged_policy=self.unmanaged_policy,
                forced_step=self.forced_step,
                forced_tid=self.forced_tid,
                record_branch_points=self.record_branch_points,
                parent_events_path=resolved_parent_events_path,
                replay_reseed_after_step=self.replay_reseed_after_step,
                replay_reseed_seed=self.replay_reseed_seed,
                pass_fast=self.pass_fast,
                debug=self.debug,
                turbo_prefix_until_step=self.turbo_prefix_until_step,
                snapshot_keypoint_step=self.snapshot_keypoint_step,
                snapshot_control_pipe=self.snapshot_control_pipe,
                target_bci_set=self.target_bci_set,
                use_stacklets=self.use_stacklets,
                checkpoint_step=self.checkpoint_step,
                checkpoint_callback=self.checkpoint_callback,
            )
            self.monitor = RewindMonitor(
                self.scheduler,
                preempt_on=self.preempt_on,
                granularity=self.granularity,
                include_paths=self.include_paths,
                project_root=self.project_root,
                target_bci_set=self.target_bci_set,
            )
            self.scheduler.set_monitor(self.monitor)
            self._gc_was_enabled = gc.isenabled()
            if self._gc_was_enabled:
                gc.disable()
            self.scheduler.start()
            self.monitor.start()
            if self.check_state_leak:
                self._state_snapshot = capture_state_snapshot(
                    threads_only=self._state_leak_threads_only,
                    exclude_tz=False,
                )
            if self.check_static_mutation and not self._skip_static_mutation_hook:
                self._static_snapshot = capture_static_mutation_snapshot(
                    self.project_root,
                    extra_roots=tuple(self.include_paths),
                )
        except BaseException:
            with _ACTIVE_SESSION_LOCK:
                if _ENTERING_SESSION is self:
                    _ENTERING_SESSION = None
            self._rollback_enter()
            raise
        with _ACTIVE_SESSION_LOCK:
            if _ENTERING_SESSION is self:
                _ENTERING_SESSION = None
            _ACTIVE_SESSION_STACK.append(self)
        return self

    def _restore_chaos_controllers(self) -> None:
        """Restore timezone and locale chaos perturbations cleanly."""
        loc_ctrl = self._locale_chaos_ctrl
        self._locale_chaos_ctrl = None
        tz_ctrl = self._tz_chaos_ctrl
        self._tz_chaos_ctrl = None
        try:
            if loc_ctrl is not None:
                loc_ctrl.restore()
        finally:
            if tz_ctrl is not None:
                tz_ctrl.restore()

    def _restore_sota_config(self, *, skip_wire_validation: bool = False) -> None:
        """Restore the previous SOTA config and clear wire replay state when leaving replay/record."""
        if (
            self._prev_sota_config is not None
            or self._prev_fs_chaos is not None
            or self._prev_dns_chaos is not None
            or self._prev_wire_controller is not None
            or self._session_wire_controller is not None
        ):
            from . import detectors_sota as _sota

            prev_fs = self._prev_fs_chaos
            prev_dns = self._prev_dns_chaos
            self._prev_fs_chaos = None
            self._prev_dns_chaos = None
            prev_cfg = self._prev_sota_config
            self._prev_sota_config = None
            prev_wire = self._prev_wire_controller
            sess_wire = self._session_wire_controller
            self._prev_wire_controller = None
            self._session_wire_controller = None

            if sess_wire is not None or prev_wire is not None:
                departing_wire = (
                    sess_wire
                    if sess_wire is not None
                    else _sota.get_active_wire_controller()
                )
                try:
                    if (
                        not skip_wire_validation
                        and self.net_replay
                        and departing_wire.has_replay_session
                        and not _sota._is_unwinding_exception()
                    ):
                        departing_wire.validate_session_complete()
                finally:
                    departing_wire.clear()
                    with _sota._SOTA_LOCK:
                        if prev_wire is not None:
                            _sota._ACTIVE_WIRE = prev_wire
                        if prev_cfg is not None:
                            _sota._SOTA_CONFIG = prev_cfg
                            _sota._SOTA_ENABLED = bool(prev_cfg.any_enabled)
                        if prev_fs is not None:
                            _sota._ACTIVE_FS_CHAOS = prev_fs
                        if prev_dns is not None:
                            _sota._ACTIVE_DNS_CHAOS = prev_dns
                return

            should_clear_wire = bool(
                (
                    self.net_replay
                    or self.net_record
                    or self.net_replay_path is not None
                    or self.net_replay_frames is not None
                )
                and not getattr(prev_cfg, "net_replay", False)
            )
            try:
                if prev_cfg is not None:
                    if skip_wire_validation and should_clear_wire:
                        _sota.get_active_wire_controller().clear()
                    try:
                        _sota.set_sota_config(prev_cfg)
                    finally:
                        if should_clear_wire:
                            _sota.get_active_wire_controller().clear()
            finally:
                with _sota._SOTA_LOCK:
                    if prev_fs is not None:
                        _sota._ACTIVE_FS_CHAOS = prev_fs
                    if prev_dns is not None:
                        _sota._ACTIVE_DNS_CHAOS = prev_dns

    def mark_target_reached(self, name: str | None = None) -> None:
        """Record that execution reached the requested target."""
        with _ACTIVE_SESSION_LOCK:
            self.target_reached = True
            if not self.target_name and name:
                self.target_name = name

    def mark_target_not_reached(self, reason: str) -> None:
        """Record that no target body ran (overrides earlier optimistic marks); reason names why."""
        with _ACTIVE_SESSION_LOCK:
            self.target_reached = False
            self.target_name = reason

    def _apply_completion_metadata(
        self,
        result: WorkerResult,
        *,
        exc_val: BaseException | None = None,
    ) -> None:
        """Compute valid_completion, target_entry, assertion_entry, and first_blocker."""
        status = result.status
        failure = result.failure
        target_reached = result.target_reached
        valid_comp = (status in ("pass", "fail")) and (target_reached is not False)
        assertion_ent = (status == "pass" and valid_comp) or (
            failure is not None
            and failure.kind == "assertion"
            and target_reached is not False
        )
        first_blk: dict[str, Any] | None = None
        if target_reached is False and failure is not None:
            exc_type_name = type(exc_val).__name__ if exc_val is not None else failure.kind
            first_blk = {
                "phase": "setup",
                "exceptionType": exc_type_name,
                "message": failure.message,
            }
            if failure.location is not None:
                loc_norm = (
                    f"{failure.location.file}:{failure.location.line}"
                    if hasattr(failure.location, "file") and hasattr(failure.location, "line")
                    else str(failure.location)
                )
                if loc_norm:
                    first_blk["stackTop"] = loc_norm
        result.valid_completion = valid_comp
        result.target_entry = target_reached
        result.assertion_entry = assertion_ent
        result.first_blocker = first_blk

    def __exit__(self, exc_type: Any, exc_val: BaseException | None, exc_tb: Any) -> bool:
        leak_exc: AssertionError | None = None
        static_exc: AssertionError | None = None
        replay_exc: BaseException | None = None
        diag_exc: BaseException | None = None
        mon_exc: BaseException | None = None
        replay_validated = False
        orig_exc = exc_val
        try:
            try:
                if self.check_state_leak and self._state_snapshot is not None and self.scheduler is not None:
                    after_snap = capture_state_snapshot(
                        threads_only=self._state_leak_threads_only,
                        exclude_tz=False,
                    )
                    ignore_roots = (str(self.project_root),) if self.project_root is not None else ()
                    leak_diff = diff_state_snapshots(
                        self._state_snapshot,
                        after_snap,
                        threads_only=self._state_leak_threads_only,
                        ignore_sys_path_roots=ignore_roots,
                    )
                    self._state_snapshot = None
                    if leak_diff:
                        self.scheduler.emit_state_leak(res="session", detail=leak_diff)
                        if exc_val is None:
                            leak_exc = AssertionError(f"[rewindpy] State leak detected: {leak_diff}")
                            exc_val = leak_exc
                if (
                    self.check_static_mutation
                    and not self._skip_static_mutation_hook
                    and self._static_snapshot is not None
                    and self.scheduler is not None
                ):
                    after_static = capture_static_mutation_snapshot(
                        self.project_root,
                        extra_roots=tuple(self.include_paths),
                    )
                    polluter_name = (
                        self.test_id
                        or os.environ.get("PYTEST_CURRENT_TEST", "").split(" ")[0]
                        or self._fn_name
                        or "TestRun"
                    )
                    mutations = diff_static_mutation_snapshots(
                        self._static_snapshot,
                        after_static,
                        polluter_name,
                    )
                    self._static_snapshot = None
                    if mutations:
                        detail = "; ".join(mutations)
                        with self.scheduler._sched_lock:
                            caller = self.scheduler.get_managed_thread()
                            tid_name = caller.name if caller is not None else "T0"
                            eff_loc = caller.loc if caller is not None else ""
                            self.scheduler.event_writer.emit(
                                step=self.scheduler.current_step,
                                t=self.scheduler.virtual_time_ns,
                                tid=tid_name,
                                kind="STEP",
                                op="diag.static_mutation",
                                loc=eff_loc,
                                res=mutations[0],
                                detail=detail,
                            )
                        if exc_val is None:
                            static_exc = AssertionError(f"[rewindpy] Static mutation detected: {detail}")
                            exc_val = static_exc
            except BaseException as check_exc:
                diag_exc = check_exc
                if exc_val is None:
                    exc_val = check_exc
            finally:
                try:
                    if self.monitor is not None:
                        self.monitor.stop()
                except BaseException as m_exc:
                    mon_exc = m_exc
                    if exc_val is None:
                        exc_val = m_exc
                finally:
                    try:
                        if (
                            (exc_val is None or isinstance(exc_val, Exception))
                            and self.net_replay
                            and (
                                self.scheduler is None
                                or (
                                    not getattr(self.scheduler, "_abort_requested", False)
                                    and getattr(self.scheduler, "_uncaught_thread_error", None) is None
                                    and getattr(self.scheduler, "result_status", None) is None
                                )
                            )
                        ):
                            from . import detectors_sota as _sota

                            departing_wire = (
                                self._session_wire_controller
                                if self._session_wire_controller is not None
                                else _sota.get_active_wire_controller()
                            )
                            if (
                                not isinstance(exc_val, _sota.NetReplayDivergenceError)
                                and departing_wire.has_replay_session
                            ):
                                prev_exc = exc_val
                                replay_validated = True
                                try:
                                    departing_wire.validate_session_complete()
                                except RewindAbortError as r_exc:
                                    exc_val = r_exc
                                    sched_msg = getattr(
                                        getattr(self.scheduler, "failure_info", None),
                                        "message",
                                        None,
                                    )
                                    replay_exc = _sota.NetReplayDivergenceError(
                                        sched_msg or "net_replay divergence"
                                    )
                                    if prev_exc is not None and replay_exc is not prev_exc:
                                        replay_exc.__context__ = prev_exc
                                except BaseException as r_exc:
                                    exc_val = r_exc
                                    replay_exc = r_exc
                                    if prev_exc is not None and replay_exc is not prev_exc:
                                        replay_exc.__context__ = prev_exc
                    finally:
                        if self.scheduler is not None:
                            self.scheduler.set_monitor(None)
                        if exc_val is not None and not isinstance(exc_val, RewindAbortError) and exc_tb is not None:
                            try:
                                self.crash_slice = slice_live_traceback(
                                    exc_val,
                                    exc_tb,
                                    ring_buffer=getattr(self.monitor, "_mem_ring", None),
                                    project_root=self.project_root,
                                    include_paths=self.include_paths,
                                )
                                if self.crash_slice is not None and self.scheduler is not None:
                                    self.scheduler.attach_crash_slice(self.crash_slice.to_dict())
                            except Exception:
                                pass
                        if self.scheduler is not None:
                            try:
                                status, exit_code, failure, event_hash, event_count = self.scheduler.finish(exc_val)
                                had_ext_io = bool(getattr(self.scheduler, "had_external_io", False))
                                causal_reached = bool(
                                    self.scheduler.first_concurrent_step is not None
                                    or self.scheduler.current_step > 0
                                )
                                self.result = WorkerResult(
                                    status=status,
                                    exit_code=exit_code,
                                    steps=self.scheduler.current_step,
                                    virtual_time_ns=self.scheduler.virtual_time_ns,
                                    event_count=event_count,
                                    event_hash=event_hash,
                                    failure=failure,
                                    first_concurrent_step=self.scheduler.first_concurrent_step,
                                    last_concurrent_step=self.scheduler.last_concurrent_step,
                                    had_unmanaged=self.scheduler.had_unmanaged,
                                    replayable=self.scheduler.replayable,
                                    unmanaged_threads_observed=getattr(
                                        self.scheduler, "unmanaged_threads_observed", None
                                    ),
                                    unmanaged_thread_names=getattr(
                                        self.scheduler, "unmanaged_thread_names", None
                                    ),
                                    target_reached=self.target_reached,
                                    target_name=self.target_name,
                                    had_external_io=had_ext_io,
                                    causal_boundary_reached=causal_reached,
                                    python_hash_seed=self.python_hash_seed,
                                )
                                self._apply_completion_metadata(self.result, exc_val=exc_val)
                            except BaseException:
                                from .scheduler import _set_active_scheduler

                                if get_active_scheduler() is self.scheduler:
                                    _set_active_scheduler(None)
                                raise
        finally:
            try:
                try:
                    try:
                        if self._gc_was_enabled:
                            self._gc_was_enabled = False
                            gc.enable()
                    finally:
                        with _ACTIVE_SESSION_LOCK:
                            if _ACTIVE_SESSION_STACK and _ACTIVE_SESSION_STACK[-1] is self:
                                _ACTIVE_SESSION_STACK.pop()
                            elif self in _ACTIVE_SESSION_STACK:
                                _ACTIVE_SESSION_STACK.remove(self)
                finally:
                    self._restore_sota_config(
                        skip_wire_validation=(exc_val is not None or replay_validated)
                    )
            finally:
                try:
                    self._restore_chaos_controllers()
                finally:
                    self._restore_session_runtime_state()
        if replay_exc is not None and not self.suppress_exceptions:
            raise replay_exc
        if diag_exc is not None and orig_exc is None and not self.suppress_exceptions:
            raise diag_exc
        if mon_exc is not None and orig_exc is None and not self.suppress_exceptions:
            raise mon_exc
        if leak_exc is not None and orig_exc is None and not self.suppress_exceptions:
            raise leak_exc
        if static_exc is not None and orig_exc is None and not self.suppress_exceptions:
            raise static_exc
        if exc_val is not None:
            if isinstance(exc_val, RewindAbortError) or self.suppress_exceptions:
                return True
        return False

    def _record_target_module(self, fn: Callable[[], Any]) -> None:
        if self.scheduler is None or self.scheduler.manifest is None:
            return
        target_fn = getattr(fn, "__wrapped__", fn)
        code = getattr(target_fn, "__code__", None) or getattr(
            getattr(target_fn, "__func__", None), "__code__", None
        )
        co_filename = getattr(code, "co_filename", None) if code is not None else None
        mod_name = getattr(target_fn, "__module__", None)
        if mod_name:
            mod_obj = sys.modules.get(mod_name)
            mod_file = getattr(mod_obj, "__file__", None) if mod_obj is not None else None
            self.scheduler.record_module_loaded(mod_name, mod_file or co_filename)
        if co_filename:
            try:
                abs_co = _orig.safe_realpath(co_filename)
            except OSError:
                abs_co = co_filename
            for m_name, m_obj in list(sys.modules.items()):
                if m_obj is None:
                    continue
                m_file = getattr(m_obj, "__file__", None)
                if not m_file:
                    continue
                try:
                    if _orig.safe_realpath(m_file) == abs_co:
                        self.scheduler.record_module_loaded(m_name, m_file)
                except OSError:
                    continue

    def run(self, fn: Callable[[], Any], write_result: bool = False) -> WorkerResult:
        """Execute fn() inside this RewindSession and return WorkerResult."""
        self._fn_name = getattr(fn, "__qualname__", None) or getattr(fn, "__name__", None)
        unconsumed: str | None = None
        with self:
            self._record_target_module(fn)
            ret = fn()
            if isinstance(ret, _UnconsumedTargetReturn):
                unconsumed = ret.kind
            else:
                if inspect.iscoroutine(ret):
                    # An async target must really run under the scheduler, not be dropped un-awaited.
                    import asyncio

                    ret = asyncio.run(ret)
                unconsumed = classify_unconsumed_target_return(ret, allow_coroutine=False)
                if unconsumed is not None and (inspect.iscoroutine(ret) or inspect.isgenerator(ret)):
                    try:
                        ret.close()
                    except Exception:
                        pass
        assert self.result is not None
        if unconsumed is not None:
            if self.result.status == "pass":
                # Nothing of the target body is known to have run: never report that as a pass.
                self.result.status = "harness_error"
                self.result.exit_code = 1
                self.result.failure = FailureInfo(
                    kind="harness_error",
                    message=f"target {self._fn_name or fn!r} returned an un-consumed {unconsumed}; "
                    "RewindSession.run only drives coroutines (async def) to completion",
                )
            self.result.target_reached = False
            self._apply_completion_metadata(self.result)
        if write_result:
            write_worker_result(self.run_dir / ".worker_result.json", self.result)
        if self.probe_outcome_path is not None and self.result is not None:
            outcome = ProbeOutcome.from_worker_result(
                self.result,
                has_json_fallback=bool(write_result),
                seed=self.seed,
                pass_fast=self.pass_fast,
            )
            write_probe_outcome(
                self.probe_outcome_path,
                outcome,
                slot_index=self.probe_outcome_slot,
            )
        return self.result
