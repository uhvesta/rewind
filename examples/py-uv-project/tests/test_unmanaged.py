"""Unmanaged thread, unmanaged blocking, and free-threaded Python refusal tests."""

from __future__ import annotations

import _thread
import sys
import sysconfig
from pathlib import Path

import pytest

from rewindpy._orig import orig_Event, orig_sleep
from rewindpy.runtime import RewindSession, RewindUnsupportedPythonError, ensure_supported_python
from rewindpy.scheduler import get_active_scheduler


def unmanaged_thread_raw() -> None:
    """Raw target for CLI/worker smoke check of unmanaged OS thread detection."""
    done = orig_Event()

    def rogue() -> None:
        x = 1 + 2
        done.set()
        _ = x

    _thread.start_new_thread(rogue, ())
    done.wait(timeout=1.0)


def unmanaged_blocking_raw() -> None:
    """Raw target for CLI/worker smoke check of unmanaged C/OS blocking detection."""
    orig_sleep(0.5)


@pytest.mark.filterwarnings("ignore::pytest.PytestUnraisableExceptionWarning")
def test_unmanaged_thread_detected(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")
    sess = RewindSession(
        run_dir=tmp_path / "run-unmanaged-thread",
        mode="run",
        strategy="pct",
        seed=0,
        include_paths=[Path(__file__).resolve().parent],
        project_root=Path(__file__).resolve().parent.parent,
        unmanaged_block_ms=1000,
        exit_on_hang=False,
    )
    res = sess.run(unmanaged_thread_raw)
    assert res.status == "unmanaged_error"
    assert res.exit_code == 1
    assert res.failure is not None
    assert res.failure.kind == "unmanaged_thread"


def test_unmanaged_blocking_detected(tmp_path: Path) -> None:
    if get_active_scheduler() is not None:
        pytest.skip("Already inside active RewindSession")
    sess = RewindSession(
        run_dir=tmp_path / "run-unmanaged-block",
        mode="run",
        strategy="pct",
        seed=0,
        include_paths=[Path(__file__).resolve().parent],
        project_root=Path(__file__).resolve().parent.parent,
        unmanaged_block_ms=150,
        exit_on_hang=False,
    )
    res = sess.run(unmanaged_blocking_raw)
    assert res.status == "unmanaged_error"
    assert res.exit_code == 1
    assert res.failure is not None
    assert res.failure.kind == "unmanaged_blocking"


def test_freethreaded_python_refused_is_gil_enabled(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(sys, "_is_gil_enabled", lambda: False, raising=False)
    with pytest.raises(RewindUnsupportedPythonError, match="free-threaded"):
        ensure_supported_python()


def test_freethreaded_python_refused_config_var(monkeypatch: pytest.MonkeyPatch) -> None:
    orig_get = sysconfig.get_config_var

    def fake_get(name: str):
        if name == "Py_GIL_DISABLED":
            return 1
        return orig_get(name)

    monkeypatch.setattr(sysconfig, "get_config_var", fake_get)
    with pytest.raises(RewindUnsupportedPythonError, match="free-threaded"):
        ensure_supported_python()
