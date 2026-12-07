"""Shuffle example: unseeded random.shuffle nondeterminism vs deterministic sort."""

from __future__ import annotations

import random


def test_shuffle_buggy() -> None:
    items = ["alpha", "beta", "gamma", "delta"]
    random.shuffle(items)
    assert items[0] != "alpha", f"Expected alpha not first, got {items}"


def test_shuffle_fixed() -> None:
    items = ["delta", "alpha", "gamma", "beta"]
    items = sorted(items)
    assert items == ["alpha", "beta", "delta", "gamma"]
