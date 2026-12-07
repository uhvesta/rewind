"""Regression tests for stdlib compatibility bugs uncovered during OSS testing."""

from __future__ import annotations

import queue
import threading

import pytest

import rewindpy
from rewindpy.patch import RewindRLock, RewindThread, install_patches


@rewindpy.check(seeds=20, strategy="pct", depth=3)
def test_current_thread_and_enumerate_in_managed_thread() -> None:
    observed: dict[str, object] = {}
    entered = threading.Event()
    release = threading.Event()

    def worker() -> None:
        ct = threading.current_thread()
        observed["ct"] = ct
        observed["name"] = ct.name
        observed["ident"] = ct.ident
        observed["in_enum"] = ct in threading.enumerate()
        entered.set()
        release.wait(timeout=5.0)

    t = threading.Thread(target=worker, name="worker-alpha")
    t.start()
    assert entered.wait(timeout=5.0)
    assert t in threading.enumerate()
    release.set()
    t.join()

    assert observed["ct"] is t
    assert observed["name"] == "worker-alpha"
    assert observed["ident"] is not None
    assert observed["in_enum"] is True
    assert t not in threading.enumerate()


@rewindpy.check(seeds=10, strategy="pct", depth=2)
def test_rlock_recursion_count() -> None:
    rl = threading.RLock()
    assert rl._recursion_count() == 0  # type: ignore[attr-defined]
    other_count: list[int] = []

    with rl:
        assert rl._recursion_count() == 1  # type: ignore[attr-defined]
        with rl:
            assert rl._recursion_count() == 2  # type: ignore[attr-defined]
        assert rl._recursion_count() == 1  # type: ignore[attr-defined]

        def probe() -> None:
            other_count.append(rl._recursion_count())  # type: ignore[attr-defined]

        t = threading.Thread(target=probe)
        t.start()
        t.join()

    assert rl._recursion_count() == 0  # type: ignore[attr-defined]
    assert other_count == [0]


@rewindpy.check(seeds=30, strategy="pct", depth=3)
def test_condition_with_non_reentrant_lock_no_lost_wakeup() -> None:
    lock = threading.Lock()
    cond = threading.Condition(lock)
    waiting = threading.Event()
    done = False
    result: list[str] = []

    def waiter() -> None:
        with lock:
            while not done:
                waiting.set()
                assert cond.wait(timeout=5.0)
            result.append("woken")

    t = threading.Thread(target=waiter)
    t.start()
    assert waiting.wait(timeout=5.0)
    with lock:
        done = True
        cond.notify_all()
    t.join(timeout=5.0)
    assert not t.is_alive()
    assert result == ["woken"]


def test_queue_classes_subscriptable_after_install_patches() -> None:
    install_patches()
    for q_cls in (queue.Queue, queue.LifoQueue, queue.PriorityQueue, queue.SimpleQueue):
        alias = q_cls[int]  # type: ignore[index]
        assert alias is not None


def test_dummy_thread_compatible_with_rewind_thread() -> None:
    install_patches()
    assert isinstance(RewindThread()._started, object)
    assert hasattr(RewindThread()._started, "set")
    assert hasattr(RewindRLock(), "_recursion_count")


def test_no_pytest_assert_rewrite_warning_when_preimported() -> None:
    assert "PYTEST_DONT_REWRITE" in (rewindpy.__doc__ or "")
    rc = pytest.main(["-q", "--no-header", "--no-summary", "-W", "error", "--version"])
    assert rc == 0
