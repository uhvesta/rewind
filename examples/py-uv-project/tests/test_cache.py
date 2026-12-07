"""Cache example: check-then-act race vs Lock-synchronized fix."""

from __future__ import annotations

import threading


def test_cache_buggy() -> None:
    cache: dict[str, str] = {}
    computations: list[str] = []

    def worker() -> None:
        for key in ("k0", "k1", "k2", "k3", "k4"):
            if key not in cache:
                value = f"computed:{key}"
                computations.append(key)
                cache[key] = value

    t1 = threading.Thread(target=worker)
    t2 = threading.Thread(target=worker)
    t1.start()
    t2.start()
    t1.join()
    t2.join()

    assert len(computations) == 5, f"Duplicate computation: {computations}"
    assert cache["k0"] == "computed:k0"


def test_cache_fixed() -> None:
    cache: dict[str, str] = {}
    computations: list[str] = []
    lock = threading.Lock()

    def worker() -> None:
        for key in ("k0", "k1", "k2", "k3", "k4"):
            with lock:
                if key not in cache:
                    value = f"computed:{key}"
                    computations.append(key)
                    cache[key] = value

    t1 = threading.Thread(target=worker)
    t2 = threading.Thread(target=worker)
    t1.start()
    t2.start()
    t1.join()
    t2.join()

    assert len(computations) == 5
    assert cache["k0"] == "computed:k0"
