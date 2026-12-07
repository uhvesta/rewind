"""Timeout example: virtual-clock sleep race vs proper join."""

from __future__ import annotations

import threading
import time


def test_timeout_buggy() -> None:
    done = {"ok": False}

    def worker() -> None:
        time.sleep(0.09)
        done["ok"] = True

    t = threading.Thread(target=worker)
    t.start()
    time.sleep(0.10)

    assert done["ok"], "Timed out waiting for worker before it finished"
    t.join()


def test_timeout_fixed() -> None:
    done = {"ok": False}

    def worker() -> None:
        time.sleep(0.09)
        done["ok"] = True

    t = threading.Thread(target=worker)
    t.start()
    t.join()

    assert done["ok"]
