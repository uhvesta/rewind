"""Lightweight startup hook for automatic rewindpy bootstrap via PYTHONPATH.

PYTEST_DONT_REWRITE
"""

from __future__ import annotations

import os
import sys
from typing import Any

_TRUTHY_VALUES = ("1", "true", "yes", "on")


def _ensure_rewindpy_importable() -> None:
    if "rewindpy" in sys.modules:
        return
    try:
        import importlib.util

        if importlib.util.find_spec("rewindpy") is not None:
            return
    except Exception:
        pass
    src_dir = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    if src_dir not in sys.path:
        sys.path.insert(0, src_dir)


def bootstrap() -> Any:
    """Activate rewindpy auto-patch bootstrap when REWINDPY_AUTO_PATCH is enabled."""
    if os.environ.get("REWINDPY_AUTO_PATCH", "").strip().lower() not in _TRUTHY_VALUES:
        return None
    _ensure_rewindpy_importable()
    from rewindpy.bootstrap import activate_from_env

    return activate_from_env()


if os.environ.get("REWINDPY_AUTO_PATCH", "").strip().lower() in _TRUTHY_VALUES:
    bootstrap()
