"""Counter example: lost-update race vs Lock-synchronized fix."""

from __future__ import annotations

import threading


def counter_buggy() -> None:
    state = {"count": 0}

    def worker() -> None:
        for _ in range(15):
            current = state["count"]
            state["count"] = current + 1

    t1 = threading.Thread(target=worker)
    t2 = threading.Thread(target=worker)
    t1.start()
    t2.start()
    t1.join()
    t2.join()

    assert state["count"] == 30, f"Lost update: expected 30, got {state['count']}"


def counter_fixed() -> None:
    state = {"count": 0}
    lock = threading.Lock()

    def worker() -> None:
        for _ in range(15):
            with lock:
                current = state["count"]
                state["count"] = current + 1

    t1 = threading.Thread(target=worker)
    t2 = threading.Thread(target=worker)
    t1.start()
    t2.start()
    t1.join()
    t2.join()

    assert state["count"] == 30


if __name__ == "__main__":
    counter_fixed()
