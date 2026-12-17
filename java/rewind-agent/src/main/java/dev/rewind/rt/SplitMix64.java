package dev.rewind.rt;

/**
 * Bit-exact unsigned 64-bit SplitMix64 PRNG matching crates/rewind-core/src/prng.rs.
 * Uses Long.remainderUnsigned and Long.compareUnsigned for exact u64 semantics.
 */
public final class SplitMix64 {
    private static final long GAMMA = 0x9E3779B97F4A7C15L;
    private static final long MUL1 = 0xBF58476D1CE4E5B9L;
    private static final long MUL2 = 0x94D049BB133111EBL;

    public static final long SCHED_XOR = 0x524557494E445343L; // "REWINDSC"
    public static final long USER_XOR = 0x524557494E445553L;  // "REWINDUS"

    private long state;

    public SplitMix64(long seed) {
        this.state = seed;
    }

    public long getState() {
        return state;
    }

    public void setState(long state) {
        this.state = state;
    }

    public long nextU64() {
        long s = state + GAMMA;
        state = s;
        long z = s;
        z = (z ^ (z >>> 30)) * MUL1;
        z = (z ^ (z >>> 27)) * MUL2;
        return z ^ (z >>> 31);
    }

    /**
     * Unbiased bounded unsigned 64-bit integer in [0, bound).
     */
    public long nextBound(long bound) {
        if (Long.compareUnsigned(bound, 1L) <= 0) {
            return 0L;
        }
        // In two's complement u64, (-bound) mod_u bound == (2^64 - bound) mod bound.
        long threshold = Long.remainderUnsigned(-bound, bound);
        while (true) {
            long r = nextU64();
            if (Long.compareUnsigned(r, threshold) >= 0) {
                return Long.remainderUnsigned(r, bound);
            }
        }
    }

    public int nextIntBound(int bound) {
        if (bound <= 1) {
            return 0;
        }
        return (int) nextBound(Integer.toUnsignedLong(bound));
    }

    /**
     * Unbiased bounded integer in {@code [origin, bound)} using {@code long} range arithmetic.
     */
    public int nextIntRange(int origin, int bound) {
        if (origin >= bound) {
            throw new IllegalArgumentException("bound must be greater than origin");
        }
        long range = (long) bound - (long) origin;
        return origin + (int) nextBound(range);
    }

    /**
     * Unbiased bounded 64-bit integer in {@code [origin, bound)} using unsigned width sampling.
     */
    public long nextLongRange(long origin, long bound) {
        if (origin >= bound) {
            throw new IllegalArgumentException("bound must be greater than origin");
        }
        long range = bound - origin;
        return origin + nextBound(range);
    }
}
