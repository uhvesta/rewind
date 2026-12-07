"""pytest11 plugin for rewindpy (--rewind, --rewind-seed, --rewind-seeds, --rewind-strategy, --rewind-depth).

PYTEST_DONT_REWRITE
"""

from __future__ import annotations

import tempfile
from pathlib import Path
from typing import Any

import pytest

from .patch import install_patches
from .runtime import RewindSession
from .scheduler import get_active_scheduler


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
        choices=("pct", "random"),
        default="pct",
        help="Scheduling strategy (default: pct)",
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


@pytest.hookimpl(tryfirst=True)
def pytest_load_initial_conftests(
    early_config: pytest.Config, parser: pytest.Parser, args: list[str]
) -> None:
    if "--rewind" in args:
        install_patches()


def pytest_configure(config: pytest.Config) -> None:
    config.addinivalue_line(
        "markers",
        "rewind(seeds=20, seed=0, strategy='pct', depth=3, max_steps=100000): run test under rewindpy scheduler",
    )
    if config.getoption("--rewind"):
        install_patches()


def _extract_rewind_options(item: pytest.Item) -> dict[str, Any] | None:
    config = item.config
    cli_enabled = bool(config.getoption("--rewind"))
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
    }

    if isinstance(dec_cfg, dict):
        for k in ("seed", "seeds", "strategy", "depth", "max_steps", "preempt_on", "timeout_virtual_ns"):
            if k in dec_cfg and dec_cfg[k] is not None:
                opts[k] = dec_cfg[k]

    if marker is not None:
        for k in ("seed", "seeds", "strategy", "depth", "max_steps", "preempt_on", "timeout_virtual_ns"):
            if k in marker.kwargs and marker.kwargs[k] is not None:
                opts[k] = marker.kwargs[k]

    cli_seed = config.getoption("--rewind-seed")
    cli_seeds = config.getoption("--rewind-seeds")
    if cli_seed is not None:
        opts["seed"] = int(cli_seed)
        if cli_seeds is None and marker is None and dec_cfg is None:
            opts["seeds"] = 1
    if cli_seeds is not None:
        opts["seeds"] = int(cli_seeds)

    return opts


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
