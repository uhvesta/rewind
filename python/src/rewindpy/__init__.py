"""rewindpy: Deterministic concurrency testing, virtual time, and replay for Python.

PYTEST_DONT_REWRITE
"""

from __future__ import annotations

from typing import Any, Callable, TypeVar, overload

from .patch import install_patches
from .prng import SplitMix64
from .protocol import VALID_STRATEGIES
from .runtime import RewindSession, RewindUnsupportedPythonError, ensure_supported_python

F = TypeVar("F", bound=Callable[..., Any])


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
    preempt_on: str = "line",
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
) -> Callable[[F], F]: ...


def check(
    func: F | None = None,
    *,
    seeds: int = 50,
    seed: int = 0,
    strategy: str = "pct",
    depth: int = 3,
    max_steps: int = 100_000,
    timeout_virtual_ns: int = 30_000_000_000,
    preempt_on: str = "line",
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
) -> Any:
    """Decorator/marker configuring deterministic rewind exploration for a test function."""
    norm_strategy = str(strategy or "pct").strip().lower() or "pct"
    if norm_strategy not in VALID_STRATEGIES:
        raise ValueError(
            f"Unsupported strategy {norm_strategy!r}; expected one of {', '.join(VALID_STRATEGIES)}"
        )
    cfg = {
        "seeds": seeds,
        "seed": seed,
        "strategy": norm_strategy,
        "depth": depth,
        "max_steps": max_steps,
        "timeout_virtual_ns": timeout_virtual_ns,
        "preempt_on": preempt_on,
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
    }

    def decorator(fn: F) -> F:
        setattr(fn, "_rewind_config", dict(cfg))
        return fn

    if func is not None:
        return decorator(func)
    return decorator


__all__ = [
    "RewindSession",
    "RewindUnsupportedPythonError",
    "SplitMix64",
    "check",
    "ensure_supported_python",
    "install_patches",
]
