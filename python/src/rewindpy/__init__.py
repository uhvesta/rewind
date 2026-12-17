"""rewindpy: Deterministic concurrency testing, virtual time, and replay for Python.

PYTEST_DONT_REWRITE
"""

from __future__ import annotations

import os
from typing import Any, Callable, TypeVar, overload

from .bootstrap import activate_from_env
from .patch import install_patches, iter_shuffled
from .prng import SplitMix64
from .protocol import VALID_STRATEGIES, normalize_preempt_on
from .runtime import RewindSession, RewindUnsupportedPythonError, ensure_supported_python

F = TypeVar("F", bound=Callable[..., Any])


class _DefaultInt(int):
    """Sentinel int subclass distinguishing implicit decorator defaults from explicit seeds."""


_DEFAULT_CHECK_SEEDS = _DefaultInt(50)


@overload
def check(func: F) -> F: ...


@overload
def check(
    *,
    seeds: int = 50,
    seed: int = 0,
    strategy: str = "pct",
    depth: int = 3,
    max_steps: int = 100_000,
    timeout_virtual_ns: int = 30_000_000_000,
    preempt_on: str = "shared-op",
    detect_external_io: bool = False,
    fail_on_external_io: bool = False,
    fault_inject: list[str] | tuple[str, ...] | None = None,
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
    step_cost_ns: int | None = None,
    sleep_jitter_pct: int | None = None,
    fail_on_unmanaged: bool = False,
) -> Callable[[F], F]: ...


def check(
    func: F | None = None,
    *,
    seeds: int = _DEFAULT_CHECK_SEEDS,
    seed: int = 0,
    strategy: str = "pct",
    depth: int = 3,
    max_steps: int = 100_000,
    timeout_virtual_ns: int = 30_000_000_000,
    preempt_on: str = "shared-op",
    detect_external_io: bool = False,
    fail_on_external_io: bool = False,
    fault_inject: list[str] | tuple[str, ...] | None = None,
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
    step_cost_ns: int | None = None,
    sleep_jitter_pct: int | None = None,
    fail_on_unmanaged: bool = False,
) -> Any:
    """Decorator/marker configuring deterministic rewind exploration for a test function."""
    norm_strategy = str(strategy or "pct").strip().lower() or "pct"
    if norm_strategy not in VALID_STRATEGIES:
        raise ValueError(
            f"Unsupported strategy {norm_strategy!r}; expected one of {', '.join(VALID_STRATEGIES)}"
        )
    norm_preempt_on = normalize_preempt_on(preempt_on)
    if pct_horizon is not None and int(pct_horizon) < 1:
        raise ValueError("pct_horizon must be >= 1")
    if first_concurrent_step is not None and int(first_concurrent_step) < 0:
        raise ValueError("first_concurrent_step must be >= 0")
    if last_concurrent_step is not None and int(last_concurrent_step) < 0:
        raise ValueError("last_concurrent_step must be >= 0")
    if step_cost_ns is not None and int(step_cost_ns) < 0:
        raise ValueError("step_cost_ns must be >= 0")
    if sleep_jitter_pct is not None and int(sleep_jitter_pct) < 0:
        raise ValueError("sleep_jitter_pct must be >= 0")
    explicit_seeds = seeds is not _DEFAULT_CHECK_SEEDS and seeds is not None
    cfg = {
        "seeds": int(seeds),
        "seed": seed,
        "strategy": norm_strategy,
        "depth": depth,
        "max_steps": max_steps,
        "timeout_virtual_ns": timeout_virtual_ns,
        "preempt_on": norm_preempt_on,
        "detect_external_io": detect_external_io,
        "fail_on_external_io": fail_on_external_io,
        "fault_inject": list(fault_inject) if fault_inject else [],
        "clock_chaos": clock_chaos,
        "clock_epoch_preset": clock_epoch_preset,
        "listdir_shuffle": listdir_shuffle,
        "hermetic_fs": hermetic_fs,
        "fail_on_unhermetic_fs": fail_on_unhermetic_fs,
        "gc_chaos": gc_chaos,
        "test_order_seed": test_order_seed,
        "check_state_leak": check_state_leak,
        "detect_subprocess": detect_subprocess,
        "detect_lock_cycles": detect_lock_cycles,
        "detect_races": detect_races,
        "check_resource_leaks": check_resource_leaks,
        "cancel_chaos": cancel_chaos,
        "seed_entropy": seed_entropy,
        "pct_horizon": int(pct_horizon) if pct_horizon is not None else None,
        "conflict_sites": list(conflict_sites) if conflict_sites else [],
        "spurious_wakeups": spurious_wakeups,
        "stale_reads": stale_reads,
        "timeout_chaos": timeout_chaos,
        "interrupt_chaos": interrupt_chaos,
        "collection_shuffle": collection_shuffle,
        "check_static_mutation": check_static_mutation,
        "detect_port_leaks": detect_port_leaks,
        "detect_check_then_act": detect_check_then_act,
        "detect_fragile_asserts": detect_fragile_asserts,
        "detect_temp_collisions": detect_temp_collisions,
        "first_concurrent_step": int(first_concurrent_step) if first_concurrent_step is not None else None,
        "last_concurrent_step": int(last_concurrent_step) if last_concurrent_step is not None else None,
        "record_manifest": record_manifest,
        "step_cost_ns": int(step_cost_ns) if step_cost_ns is not None else None,
        "sleep_jitter_pct": int(sleep_jitter_pct) if sleep_jitter_pct is not None else None,
        "fail_on_unmanaged": bool(fail_on_unmanaged),
    }

    def decorator(fn: F) -> F:
        setattr(fn, "_rewind_config", dict(cfg))
        setattr(fn, "_rewind_explicit_seeds", explicit_seeds)
        return fn

    if func is not None:
        return decorator(func)
    return decorator


__all__ = [
    "RewindSession",
    "RewindUnsupportedPythonError",
    "SplitMix64",
    "activate_from_env",
    "check",
    "ensure_supported_python",
    "install_patches",
    "iter_shuffled",
]

if os.environ.get("REWINDPY_AUTO_PATCH", "").strip().lower() in ("1", "true", "yes", "on"):
    activate_from_env()
