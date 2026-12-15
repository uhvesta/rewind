"""Bit-exact unsigned 64-bit SplitMix64 PRNG matching crates/rewind-core/src/prng.rs."""

from __future__ import annotations

MASK64: int = 0xFFFFFFFFFFFFFFFF
GAMMA: int = 0x9E3779B97F4A7C15
MUL1: int = 0xBF58476D1CE4E5B9
MUL2: int = 0x94D049BB133111EB

SCHED_SEED_MASK: int = 0x524557494E445343  # "REWINDSC"
USER_SEED_MASK: int = 0x524557494E445553   # "REWINDUS"
HASHSEED_MASK: int = 0x524557494E444853    # "REWINDHS"
CLOCK_SEED_MASK: int = 0x524557494E44434C   # "REWINDCL"
WALL_CHAOS_SEED_MASK: int = 0x524557494E445743  # "REWINDWC"
FS_SEED_MASK: int = 0x524557494E444653          # "REWINDFS"
GC_SEED_MASK: int = 0x524557494E444743          # "REWINDGC"
TEST_ORDER_SEED_MASK: int = 0x524557494E44544F  # "REWINDTO"
CANCEL_CHAOS_SEED_MASK: int = 0x524557494E444343  # "REWINDCC"
ENTROPY_SEED_MASK: int = 0x524557494E44454E       # "REWINDEN"
SPURIOUS_SEED_MASK: int = 0x524557494E445357      # "REWINDSW"
TIMEOUT_CHAOS_SEED_MASK: int = 0x524557494E445443  # "REWINDTC"
ASYNC_SYNC_SEED_MASK: int = 0x524557494E444153    # "REWINDAS"
FUTURES_SEED_MASK: int = 0x524557494E444654       # "REWINDFT"
COLLECTION_SEED_MASK: int = 0x524557494E444353    # "REWINDCS"


def next_u64(state: int) -> tuple[int, int]:
    """Advance SplitMix64 state and return (new_state, u64_output)."""
    s = (state + GAMMA) & MASK64
    z = s
    z = ((z ^ (z >> 30)) * MUL1) & MASK64
    z = ((z ^ (z >> 27)) * MUL2) & MASK64
    out = (z ^ (z >> 31)) & MASK64
    return s, out


def next_bits(state: int, k: int) -> tuple[int, int]:
    """Generate an unsigned k-bit integer from SplitMix64 in 64-bit chunks."""
    cur = state & MASK64
    if k <= 0:
        return cur, 0
    full_words, rem_bits = divmod(k, 64)
    acc = 0
    for i in range(full_words):
        cur, word = next_u64(cur)
        acc |= word << (64 * i)
    if rem_bits:
        cur, word = next_u64(cur)
        acc |= (word & ((1 << rem_bits) - 1)) << (64 * full_words)
    return cur, acc


def next_bound(state: int, bound: int) -> tuple[int, int]:
    """Unbiased bounded rejection sampling in [0, bound).

    Matches Rust/Java SplitMix64 for 64-bit bounds (<= 2**64) and uses
    k = bound.bit_length() multi-chunk bit generation with r < bound rejection
    sampling for larger Python integer bounds (> 2**64).
    """
    if bound <= 1:
        return state & MASK64, 0
    cur = state & MASK64
    if bound <= (1 << 64):
        threshold = ((1 << 64) - bound) % bound
        while True:
            cur, r = next_u64(cur)
            if r >= threshold:
                return cur, r % bound
    k = bound.bit_length()
    while True:
        cur, r = next_bits(cur, k)
        if r < bound:
            return cur, r


def python_hash_seed(seed: int) -> int:
    """Compute PYTHONHASHSEED in [1, 4294967295] from run seed."""
    _, r = next_u64((seed ^ HASHSEED_MASK) & MASK64)
    return (r % 4294967295) + 1


class SplitMix64:
    """Stateful SplitMix64 PRNG wrapper."""

    __slots__ = ("state",)

    def __init__(self, seed: int) -> None:
        self.state: int = seed & MASK64

    def next_u64(self) -> int:
        self.state, out = next_u64(self.state)
        return out

    def next_bits(self, k: int) -> int:
        self.state, val = next_bits(self.state, k)
        return val

    def next_bound(self, bound: int) -> int:
        self.state, val = next_bound(self.state, bound)
        return val

    def next_float(self) -> float:
        """Return deterministic float in [0.0, 1.0) with 53-bit mantissa precision."""
        return (self.next_u64() >> 11) * (1.0 / (1 << 53))
