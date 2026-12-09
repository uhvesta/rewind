"""pytest11 plugin for rewindpy (--rewind, --rewind-seed, --rewind-seeds, --rewind-strategy, --rewind-depth).

PYTEST_DONT_REWRITE
"""

from __future__ import annotations

import os
import tempfile
from pathlib import Path
from typing import Any

import pytest

from .patch import install_patches
from .prng import TEST_ORDER_SEED_MASK, SplitMix64
from .protocol import VALID_STRATEGIES
from .runtime import RewindSession, capture_state_snapshot, diff_state_snapshots
from .scheduler import VALID_FAULT_INJECT, get_active_scheduler, resolve_clock_epoch_preset


def _parse_fault_inject(raw: Any) -> list[str]:
    if not raw:
        return []
    items: list[str] = []
    entries = [raw] if isinstance(raw, str) else list(raw)
    for entry in entries:
        for part in str(entry).split(","):
            tok = part.strip()
            if tok and tok not in items:
                if tok not in VALID_FAULT_INJECT:
                    raise pytest.UsageError(
                        f"Invalid --rewind-fault-inject value {tok!r}; "
                        f"expected one of {', '.join(sorted(VALID_FAULT_INJECT))}"
                    )
                items.append(tok)
    return items


def _parse_conflict_sites(raw: Any) -> list[str]:
    if not raw:
        return []
    items: list[str] = []
    entries = [raw] if isinstance(raw, str) else list(raw)
    for entry in entries:
        for part in str(entry).split(","):
            tok = part.strip()
            if tok and tok not in items:
                items.append(tok)
    return items


def pytest_addoption(parser: pytest.Parser) -> None:
    group = parser.getgroup("rewind", "Deterministic concurrency testing (rewindpy)")
    group.addoption(
        "--rewind",
        action="store_true",
        default=False,
        help="Run tests under rewindpy deterministic scheduler",
    )
    group.addoption(
        "--rewind-seed",
        type=int,
        default=None,
        help="Base seed for rewindpy exploration",
    )
    group.addoption(
        "--rewind-seeds",
        type=int,
        default=None,
        help="Number of seeds to run per test (default: 20, or 1 if --rewind-seed is set)",
    )
    group.addoption(
        "--rewind-strategy",
        choices=VALID_STRATEGIES,
        default="pct",
        help="Scheduling strategy: pct, pct-sync, wakeup, random, conflict, or starve (default: pct)",
    )
    group.addoption(
        "--rewind-depth",
        type=int,
        default=3,
        help="PCT bug-depth bound (default: 3)",
    )
    group.addoption(
        "--rewind-max-steps",
        type=int,
        default=100_000,
        help="Max scheduling steps per seed (default: 100000)",
    )
    group.addoption(
        "--rewind-preempt-on",
        choices=("line", "instruction"),
        default="line",
        help="Preemption granularity (default: line)",
    )
    group.addoption(
        "--rewind-store",
        type=str,
        default=None,
        help="Optional directory to persist run artifacts (schedule.bin, events.jsonl)",
    )
    group.addoption(
        "--rewind-detect-external-io",
        action="store_true",
        default=False,
        help="Audit and record external network/subprocess I/O as EXTERNAL_IO events",
    )
    group.addoption(
        "--rewind-fail-on-external-io",
        action="store_true",
        default=False,
        help="Fail tests if external network or subprocess I/O is attempted",
    )
    group.addoption(
        "--rewind-fault-inject",
        action="append",
        default=None,
        help="Deterministic external fault/latency injection (net-latency, net-error, proc-latency, proc-error, tcp-partial-read, subprocess-slow, subprocess-fail, all)",
    )
    group.addoption(
        "--rewind-clock-chaos",
        action="store_true",
        default=False,
        help="Deterministically inject forward/backward wall-clock jumps on time.time() reads",
    )
    group.addoption(
        "--rewind-clock-epoch-preset",
        type=str,
        default=None,
        help="Wall-clock epoch preset (midnight, leap_day, y2038, dst)",
    )
    group.addoption(
        "--rewind-listdir-shuffle",
        action="store_true",
        default=False,
        help="Deterministically shuffle os.listdir(), os.scandir(), and Path.iterdir() ordering",
    )
    group.addoption(
        "--rewind-hermetic-fs",
        action="store_true",
        default=False,
        help="Audit filesystem reads/writes outside workspace and temp directories as EXTERNAL_IO",
    )
    group.addoption(
        "--rewind-fail-on-unhermetic-fs",
        action="store_true",
        default=False,
        help="Fail tests on filesystem access outside workspace and temp directories",
    )
    group.addoption(
        "--rewind-gc-chaos",
        action="store_true",
        default=False,
        help="Deterministically trigger sparse gc.collect() at yield points and single-thread steps",
    )
    group.addoption(
        "--rewind-test-order-seed",
        type=int,
        default=None,
        help="Seed for deterministic Fisher-Yates shuffling of collected pytest items",
    )
    group.addoption(
        "--rewind-check-state-leak",
        action="store_true",
        default=False,
        help="Detect global state leaks (environ, cwd, sys.path, locale, warnings, threads) across tests",
    )
    group.addoption(
        "--rewind-detect-subprocess",
        action="store_true",
        default=False,
        help="Isolate spawned subprocesses in process groups and fail if orphan descendants survive",
    )
    group.addoption(
        "--rewind-detect-lock-cycles",
        action="store_true",
        default=False,
        help="Detect lock-order inversions and report lock-order cycles",
    )
    group.addoption(
        "--rewind-detect-races",
        action="store_true",
        default=False,
        help="Enable passive happens-before data-race detector",
    )
    group.addoption(
        "--rewind-check-resource-leaks",
        action="store_true",
        default=False,
        help="Detect leaked ThreadPoolExecutors, sockets, and file descriptors at session end",
    )
    group.addoption(
        "--rewind-cancel-chaos",
        action="store_true",
        default=False,
        help="Inject deterministic asyncio task cancellations at await points and report orphan tasks",
    )
    group.addoption(
        "--rewind-seed-entropy",
        action="store_true",
        default=False,
        help="Seed os.urandom, uuid4, and secrets deterministically from session entropy PRNG",
    )
    group.addoption(
        "--rewind-pct-horizon",
        type=int,
        default=None,
        help="PCT priority-inversion step horizon (>= 1)",
    )
    group.addoption(
        "--rewind-conflict-site",
        action="append",
        default=None,
        help="Conflict site location (file:line) for conflict scheduling strategy (repeatable or comma-separated)",
    )
    group.addoption(
        "--rewind-spurious-wakeups",
        action="store_true",
        default=False,
        help="Deterministically inject spurious wakeups on Condition.wait()",
    )
    group.addoption(
        "--rewind-timeout-chaos",
        action="store_true",
        default=False,
        help="Deterministically inject early timeouts on timed blocking waits",
    )
    group.addoption(
        "--rewind-stale-reads",
        action="store_true",
        default=False,
        help="Accepted for cross-runtime compatibility (no-op in Python)",
    )
    group.addoption(
        "--rewind-interrupt-chaos",
        action="store_true",
        default=False,
        help="Accepted for cross-runtime compatibility (no-op in Python)",
    )


_PATCH_TRIGGER_PREFIXES = (
    "--rewind-detect-external-io",
    "--rewind-fail-on-external-io",
    "--rewind-fault-inject",
    "--rewind-clock-chaos",
    "--rewind-clock-epoch-preset",
    "--rewind-listdir-shuffle",
    "--rewind-hermetic-fs",
    "--rewind-fail-on-unhermetic-fs",
    "--rewind-gc-chaos",
    "--rewind-detect-subprocess",
    "--rewind-detect-lock-cycles",
    "--rewind-detect-races",
    "--rewind-check-resource-leaks",
    "--rewind-cancel-chaos",
    "--rewind-seed-entropy",
    "--rewind-spurious-wakeups",
    "--rewind-timeout-chaos",
)


@pytest.hookimpl(tryfirst=True)
def pytest_load_initial_conftests(
    early_config: pytest.Config, parser: pytest.Parser, args: list[str]
) -> None:
    if any(a == "--rewind" or any(a.startswith(p) for p in _PATCH_TRIGGER_PREFIXES) for a in args):
        install_patches()


def pytest_configure(config: pytest.Config) -> None:
    config.addinivalue_line(
        "markers",
        "rewind(seeds=20, seed=0, strategy='pct', depth=3, max_steps=100000): run test under rewindpy scheduler",
    )
    preset = config.getoption("--rewind-clock-epoch-preset")
    if preset is not None and str(preset).strip():
        try:
            resolve_clock_epoch_preset(preset)
        except ValueError as exc:
            raise pytest.UsageError(str(exc)) from exc
    horizon = config.getoption("--rewind-pct-horizon")
    if horizon is not None and int(horizon) < 1:
        raise pytest.UsageError(f"--rewind-pct-horizon must be >= 1, got {horizon}")
    if (
        config.getoption("--rewind")
        or config.getoption("--rewind-detect-external-io")
        or config.getoption("--rewind-fail-on-external-io")
        or config.getoption("--rewind-fault-inject")
        or config.getoption("--rewind-clock-chaos")
        or config.getoption("--rewind-clock-epoch-preset")
        or config.getoption("--rewind-listdir-shuffle")
        or config.getoption("--rewind-hermetic-fs")
        or config.getoption("--rewind-fail-on-unhermetic-fs")
        or config.getoption("--rewind-gc-chaos")
        or config.getoption("--rewind-detect-subprocess")
        or config.getoption("--rewind-detect-lock-cycles")
        or config.getoption("--rewind-detect-races")
        or config.getoption("--rewind-check-resource-leaks")
        or config.getoption("--rewind-cancel-chaos")
        or config.getoption("--rewind-seed-entropy")
        or config.getoption("--rewind-spurious-wakeups")
        or config.getoption("--rewind-timeout-chaos")
    ):
        install_patches()


def pytest_collection_modifyitems(
    session: pytest.Session, config: pytest.Config, items: list[pytest.Item]
) -> None:
    seed_val = config.getoption("--rewind-test-order-seed")
    if seed_val is None:
        env_seed = os.environ.get("REWIND_TEST_ORDER_SEED")
        if env_seed is not None and env_seed.strip():
            seed_val = int(env_seed)
    if seed_val is None:
        sched = get_active_scheduler()
        if sched is not None and sched.test_order_seed is not None:
            seed_val = sched.test_order_seed
    if seed_val is None:
        return
    items.sort(key=lambda it: it.nodeid)
    if len(items) > 1:
        rng = SplitMix64(int(seed_val) ^ TEST_ORDER_SEED_MASK)
        for i in range(len(items) - 1, 0, -1):
            j = rng.next_bound(i + 1)
            items[i], items[j] = items[j], items[i]


def _extract_rewind_options(item: pytest.Item) -> dict[str, Any] | None:
    config = item.config
    cli_detect = bool(config.getoption("--rewind-detect-external-io"))
    cli_fail = bool(config.getoption("--rewind-fail-on-external-io"))
    cli_faults = _parse_fault_inject(config.getoption("--rewind-fault-inject"))
    cli_clock_chaos = bool(config.getoption("--rewind-clock-chaos"))
    cli_epoch_preset = config.getoption("--rewind-clock-epoch-preset")
    cli_listdir_shuffle = bool(config.getoption("--rewind-listdir-shuffle"))
    cli_hermetic_fs = bool(config.getoption("--rewind-hermetic-fs"))
    cli_fail_unhermetic_fs = bool(config.getoption("--rewind-fail-on-unhermetic-fs"))
    cli_gc_chaos = bool(config.getoption("--rewind-gc-chaos"))
    cli_test_order_seed = config.getoption("--rewind-test-order-seed")
    cli_check_state_leak = bool(config.getoption("--rewind-check-state-leak"))
    cli_detect_subprocess = bool(config.getoption("--rewind-detect-subprocess"))
    cli_detect_lock_cycles = bool(config.getoption("--rewind-detect-lock-cycles"))
    cli_detect_races = bool(config.getoption("--rewind-detect-races"))
    cli_check_resource_leaks = bool(config.getoption("--rewind-check-resource-leaks"))
    cli_cancel_chaos = bool(config.getoption("--rewind-cancel-chaos"))
    cli_seed_entropy = bool(config.getoption("--rewind-seed-entropy"))
    cli_pct_horizon = config.getoption("--rewind-pct-horizon")
    cli_conflict_sites = _parse_conflict_sites(config.getoption("--rewind-conflict-site"))
    cli_spurious_wakeups = bool(config.getoption("--rewind-spurious-wakeups"))
    cli_timeout_chaos = bool(config.getoption("--rewind-timeout-chaos"))
    cli_stale_reads = bool(config.getoption("--rewind-stale-reads"))
    cli_interrupt_chaos = bool(config.getoption("--rewind-interrupt-chaos"))
    cli_enabled = bool(
        config.getoption("--rewind")
        or cli_detect
        or cli_fail
        or cli_faults
        or cli_clock_chaos
        or (cli_epoch_preset is not None and str(cli_epoch_preset).strip())
        or cli_listdir_shuffle
        or cli_hermetic_fs
        or cli_fail_unhermetic_fs
        or cli_gc_chaos
        or cli_detect_subprocess
        or cli_detect_lock_cycles
        or cli_detect_races
        or cli_check_resource_leaks
        or cli_cancel_chaos
        or cli_seed_entropy
        or cli_spurious_wakeups
        or cli_timeout_chaos
    )
    marker = item.get_closest_marker("rewind")
    dec_cfg = getattr(item.obj, "_rewind_config", None) if hasattr(item, "obj") else None

    if not cli_enabled and marker is None and dec_cfg is None:
        return None

    opts: dict[str, Any] = {
        "seed": 0,
        "seeds": 20,
        "strategy": config.getoption("--rewind-strategy") or "pct",
        "depth": int(config.getoption("--rewind-depth") or 3),
        "max_steps": int(config.getoption("--rewind-max-steps") or 100_000),
        "preempt_on": config.getoption("--rewind-preempt-on") or "line",
        "timeout_virtual_ns": 30_000_000_000,
        "detect_external_io": False,
        "fail_on_external_io": False,
        "fault_inject": [],
        "clock_chaos": False,
        "clock_epoch_preset": None,
        "listdir_shuffle": False,
        "hermetic_fs": False,
        "fail_on_unhermetic_fs": False,
        "gc_chaos": False,
        "test_order_seed": None,
        "check_state_leak": False,
        "detect_subprocess": False,
        "detect_lock_cycles": False,
        "detect_races": False,
        "check_resource_leaks": False,
        "cancel_chaos": False,
        "seed_entropy": False,
        "pct_horizon": None,
        "conflict_sites": [],
        "spurious_wakeups": False,
        "stale_reads": False,
        "timeout_chaos": False,
        "interrupt_chaos": False,
    }

    opt_keys = (
        "seed",
        "seeds",
        "strategy",
        "depth",
        "max_steps",
        "preempt_on",
        "timeout_virtual_ns",
        "detect_external_io",
        "fail_on_external_io",
        "fault_inject",
        "clock_chaos",
        "clock_epoch_preset",
        "listdir_shuffle",
        "hermetic_fs",
        "fail_on_unhermetic_fs",
        "gc_chaos",
        "test_order_seed",
        "check_state_leak",
        "detect_subprocess",
        "detect_lock_cycles",
        "detect_races",
        "check_resource_leaks",
        "cancel_chaos",
        "seed_entropy",
        "pct_horizon",
        "conflict_sites",
        "spurious_wakeups",
        "stale_reads",
        "timeout_chaos",
        "interrupt_chaos",
    )

    if isinstance(dec_cfg, dict):
        for k in opt_keys:
            if k in dec_cfg and dec_cfg[k] is not None:
                opts[k] = dec_cfg[k]

    if marker is not None:
        for k in opt_keys:
            if k in marker.kwargs and marker.kwargs[k] is not None:
                opts[k] = marker.kwargs[k]

    if cli_detect:
        opts["detect_external_io"] = True
    if cli_fail:
        opts["fail_on_external_io"] = True
    if cli_faults:
        opts["fault_inject"] = cli_faults
    else:
        opts["fault_inject"] = _parse_fault_inject(opts["fault_inject"])

    if cli_clock_chaos:
        opts["clock_chaos"] = True
    if cli_epoch_preset is not None and str(cli_epoch_preset).strip():
        opts["clock_epoch_preset"] = str(cli_epoch_preset).strip()
    if cli_listdir_shuffle:
        opts["listdir_shuffle"] = True
    if cli_hermetic_fs:
        opts["hermetic_fs"] = True
    if cli_fail_unhermetic_fs:
        opts["fail_on_unhermetic_fs"] = True
    if cli_gc_chaos:
        opts["gc_chaos"] = True
    if cli_test_order_seed is not None:
        opts["test_order_seed"] = int(cli_test_order_seed)
    if cli_check_state_leak:
        opts["check_state_leak"] = True
    if cli_detect_subprocess:
        opts["detect_subprocess"] = True
    if cli_detect_lock_cycles:
        opts["detect_lock_cycles"] = True
    if cli_detect_races:
        opts["detect_races"] = True
    if cli_check_resource_leaks:
        opts["check_resource_leaks"] = True
    if cli_cancel_chaos:
        opts["cancel_chaos"] = True
    if cli_seed_entropy:
        opts["seed_entropy"] = True
    if cli_pct_horizon is not None:
        opts["pct_horizon"] = int(cli_pct_horizon)
    if opts["pct_horizon"] is not None:
        opts["pct_horizon"] = int(opts["pct_horizon"])
        if opts["pct_horizon"] < 1:
            raise pytest.UsageError(f"--rewind-pct-horizon must be >= 1, got {opts['pct_horizon']}")
    if cli_conflict_sites:
        opts["conflict_sites"] = cli_conflict_sites
    else:
        opts["conflict_sites"] = _parse_conflict_sites(opts["conflict_sites"])
    if cli_spurious_wakeups:
        opts["spurious_wakeups"] = True
    if cli_timeout_chaos:
        opts["timeout_chaos"] = True
    if cli_stale_reads:
        opts["stale_reads"] = True
    if cli_interrupt_chaos:
        opts["interrupt_chaos"] = True

    cli_seed = config.getoption("--rewind-seed")
    cli_seeds = config.getoption("--rewind-seeds")
    if cli_seed is not None:
        opts["seed"] = int(cli_seed)
        if cli_seeds is None and marker is None and dec_cfg is None:
            opts["seeds"] = 1
    if cli_seeds is not None:
        opts["seeds"] = int(cli_seeds)

    norm_strategy = str(opts["strategy"] or "pct").strip().lower() or "pct"
    if norm_strategy not in VALID_STRATEGIES:
        raise pytest.UsageError(
            f"Invalid strategy {norm_strategy!r}; expected one of {', '.join(VALID_STRATEGIES)}"
        )
    opts["strategy"] = norm_strategy

    return opts


def _is_state_leak_check_enabled(item: pytest.Item) -> bool:
    if item.config.getoption("--rewind-check-state-leak"):
        return True
    env_flag = os.environ.get("REWIND_CHECK_STATE_LEAK", "").strip().lower()
    if env_flag in ("1", "true", "yes"):
        return True
    sched = get_active_scheduler()
    if sched is not None and sched.check_state_leak:
        return True
    opts = _extract_rewind_options(item)
    return bool(opts is not None and opts.get("check_state_leak"))


@pytest.hookimpl(tryfirst=True)
def pytest_runtest_setup(item: pytest.Item) -> None:
    if _is_state_leak_check_enabled(item):
        snap = capture_state_snapshot(exclude_tz=(get_active_scheduler() is not None))
        setattr(item, "_rewind_state_snapshot", snap)


@pytest.hookimpl(wrapper=True, trylast=True)
def pytest_runtest_teardown(item: pytest.Item) -> Any:
    snap = getattr(item, "_rewind_state_snapshot", None)
    res = yield
    if snap is None:
        return res
    try:
        delattr(item, "_rewind_state_snapshot")
    except AttributeError:
        pass
    sched = get_active_scheduler()
    after = capture_state_snapshot(exclude_tz=(sched is not None))
    ignore_roots: list[str] = []
    rootpath = getattr(item.config, "rootpath", None)
    if rootpath is not None:
        ignore_roots.append(str(rootpath))
    item_path = getattr(item, "path", None)
    if item_path is not None:
        ignore_roots.append(str(item_path.parent))
    diff_str = diff_state_snapshots(snap, after, ignore_sys_path_roots=tuple(ignore_roots))
    if diff_str:
        if sched is not None:
            sched.emit_state_leak(res=item.nodeid, detail=diff_str)
        raise AssertionError(f"[rewindpy] State leak detected after {item.nodeid}: {diff_str}")
    return res


@pytest.hookimpl(hookwrapper=True)
def pytest_runtest_call(item: pytest.Item) -> Any:
    # Do not nest if already running inside a RewindSession (e.g. worker.py delegation)
    if get_active_scheduler() is not None:
        yield
        return

    opts = _extract_rewind_options(item)
    if opts is None:
        yield
        return

    # Replace item.runtest with multi-seed RewindSession execution
    orig_runtest = item.runtest
    root_path = Path(str(item.config.rootpath))
    store_opt = item.config.getoption("--rewind-store")

    def _rewind_runtest() -> None:
        install_patches()
        base_seed = int(opts["seed"])
        num_seeds = max(1, int(opts["seeds"]))
        for offset in range(num_seeds):
            seed = base_seed + offset
            if store_opt:
                run_dir = Path(store_opt) / f"{item.name}-seed-{seed}"
                _run_single_seed(item, orig_runtest, run_dir, root_path, opts, seed)
            else:
                with tempfile.TemporaryDirectory(prefix="rewindpy-pytest-") as tmp:
                    _run_single_seed(item, orig_runtest, Path(tmp), root_path, opts, seed)

    item.runtest = _rewind_runtest  # type: ignore[method-assign]
    try:
        yield
    finally:
        item.runtest = orig_runtest  # type: ignore[method-assign]


def _run_single_seed(
    item: pytest.Item,
    orig_runtest: Any,
    run_dir: Path,
    root_path: Path,
    opts: dict[str, Any],
    seed: int,
) -> None:
    outcome_exc: list[BaseException] = []

    def _wrapped_runtest() -> None:
        try:
            orig_runtest()
        except (pytest.skip.Exception, pytest.xfail.Exception, pytest.exit.Exception) as exc:
            outcome_exc.append(exc)
            raise

    session = RewindSession(
        run_dir=run_dir,
        mode="run",
        strategy=str(opts["strategy"]),
        seed=seed,
        depth=int(opts["depth"]),
        max_steps=int(opts["max_steps"]),
        timeout_virtual_ns=int(opts["timeout_virtual_ns"]),
        preempt_on=str(opts["preempt_on"]),
        include_paths=[root_path],
        project_root=root_path,
        exit_on_hang=False,
        suppress_exceptions=True,
        detect_external_io=bool(opts["detect_external_io"]),
        fail_on_external_io=bool(opts["fail_on_external_io"]),
        fault_inject=list(opts["fault_inject"]),
        clock_chaos=bool(opts["clock_chaos"]),
        clock_epoch_preset=opts["clock_epoch_preset"],
        listdir_shuffle=bool(opts["listdir_shuffle"]),
        hermetic_fs=bool(opts["hermetic_fs"]),
        fail_on_unhermetic_fs=bool(opts["fail_on_unhermetic_fs"]),
        gc_chaos=bool(opts["gc_chaos"]),
        test_order_seed=opts["test_order_seed"],
        check_state_leak=bool(opts["check_state_leak"]),
        detect_subprocess=bool(opts["detect_subprocess"]),
        detect_lock_cycles=bool(opts["detect_lock_cycles"]),
        detect_races=bool(opts["detect_races"]),
        check_resource_leaks=bool(opts["check_resource_leaks"]),
        cancel_chaos=bool(opts["cancel_chaos"]),
        seed_entropy=bool(opts["seed_entropy"]),
        pct_horizon=opts["pct_horizon"],
        conflict_sites=list(opts["conflict_sites"]),
        spurious_wakeups=bool(opts["spurious_wakeups"]),
        stale_reads=bool(opts["stale_reads"]),
        timeout_chaos=bool(opts["timeout_chaos"]),
        interrupt_chaos=bool(opts["interrupt_chaos"]),
        _state_leak_threads_only=True,
    )
    res = session.run(_wrapped_runtest)
    if outcome_exc:
        raise outcome_exc[0]
    if res.status != "pass":
        detail = res.failure.message if res.failure is not None else f"status={res.status}"
        extra = ""
        if res.failure is not None and res.failure.deadlock is not None:
            cycle_str = " -> ".join(
                f"{e.thread}(holds={e.holds}, waitsFor={e.waits_for})"
                for e in res.failure.deadlock.cycle
            )
            extra = f"\nDeadlock cycle: {cycle_str}"
        pytest.fail(
            f"[rewindpy] {item.nodeid} failed on seed={seed} (strategy={opts['strategy']}, "
            f"status={res.status}, steps={res.steps}): {detail}{extra}",
            pytrace=False,
        )
