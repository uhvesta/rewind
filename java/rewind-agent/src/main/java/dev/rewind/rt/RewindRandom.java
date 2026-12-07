package dev.rewind.rt;

import java.util.Random;

/**
 * Deterministic java.util.Random subclass injected for unseeded new Random() calls.
 */
public class RewindRandom extends Random {
    public RewindRandom() {
        super(RewindHooks.nextUserSeed());
    }

    public RewindRandom(long seed) {
        super(seed);
    }
}
