"""Transfer example: lock-ordering deadlock vs consistent lock ordering."""

from __future__ import annotations

import threading


def test_transfer_buggy() -> None:
    balances = {"a": 100, "b": 100}
    lock_a = threading.Lock()
    lock_b = threading.Lock()

    def transfer_a_to_b(amount: int) -> None:
        for _ in range(10):
            with lock_a:
                src_bal = balances["a"]
                new_src = src_bal - amount
                with lock_b:
                    balances["a"] = new_src
                    balances["b"] += amount

    def transfer_b_to_a(amount: int) -> None:
        for _ in range(10):
            with lock_b:
                src_bal = balances["b"]
                new_src = src_bal - amount
                with lock_a:
                    balances["b"] = new_src
                    balances["a"] += amount

    t1 = threading.Thread(target=transfer_a_to_b, args=(1,))
    t2 = threading.Thread(target=transfer_b_to_a, args=(2,))
    t1.start()
    t2.start()
    t1.join()
    t2.join()

    assert balances["a"] + balances["b"] == 200


def test_transfer_fixed() -> None:
    balances = {"a": 100, "b": 100}
    lock_a = threading.Lock()
    lock_b = threading.Lock()

    def transfer(src: str, dst: str, amount: int) -> None:
        # Always acquire lock_a before lock_b
        for _ in range(10):
            with lock_a:
                src_bal = balances[src]
                new_src = src_bal - amount
                with lock_b:
                    balances[src] = new_src
                    balances[dst] += amount

    t1 = threading.Thread(target=transfer, args=("a", "b", 1))
    t2 = threading.Thread(target=transfer, args=("b", "a", 2))
    t1.start()
    t2.start()
    t1.join()
    t2.join()

    assert balances["a"] == 110
    assert balances["b"] == 90
    assert balances["a"] + balances["b"] == 200
