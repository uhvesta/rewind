"""rewindpy: Deterministic concurrency testing, virtual time, and replay for Python.

PYTEST_DONT_REWRITE
"""

from __future__ import annotations

from typing import Any, Callable, TypeVar, overload

from .patch import install_patches
from .prng import SplitMix64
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
) -> Any:
    """Decorator/marker configuring deterministic rewind exploration for a test function."""
    cfg = {
        "seeds": seeds,
        "seed": seed,
        "strategy": strategy,
        "depth": depth,
        "max_steps": max_steps,
        "timeout_virtual_ns": timeout_virtual_ns,
        "preempt_on": preempt_on,
        "detect_external_io": detect_external_io,
        "fail_on_external_io": fail_on_external_io,
        "fault_inject": list(fault_inject) if fault_inject else [],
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
