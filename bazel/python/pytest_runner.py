"""Pytest runner entrypoint for Bazel py_test targets."""

import os
import sys
import pytest

if __name__ == "__main__":
    # Propagate Bazel's hermetic sys.path to child subprocesses (e.g. `sys.executable -m rewindpy.worker`).
    abs_paths = [os.path.abspath(p) for p in sys.path if p]
    existing = os.environ.get("PYTHONPATH", "")
    if existing:
        abs_paths.extend(existing.split(os.pathsep))
    deduped = list(dict.fromkeys(abs_paths))
    os.environ["PYTHONPATH"] = os.pathsep.join(deduped)

    # Ensure child `python -m pytest` subprocesses load the rewindpy pytest11 plugin
    # even when running directly from Bazel runfiles (without an installed dist-info).
    addopts = os.environ.get("PYTEST_ADDOPTS", "")
    if "rewindpy.pytest_plugin" not in addopts:
        os.environ["PYTEST_ADDOPTS"] = (addopts + " -p rewindpy.pytest_plugin").strip()

    args = list(sys.argv[1:])
    if len(args) >= 2 and args[0] == "--chdir":
        target_dir = os.path.abspath(args[1])
        args = [os.path.abspath(a) if os.path.exists(a) else a for a in args[2:]]
        os.chdir(target_dir)

    raise SystemExit(pytest.main(args))
