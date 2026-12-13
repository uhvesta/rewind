package dev.rewind.rt;

/**
 * Java 8 base stub for {@link RewindCleaner}; overridden by the Java 9+ MRJAR implementation.
 */
public final class RewindCleaner {

    private RewindCleaner() {
    }

    public static boolean hasRegisteredCleanables() {
        return false;
    }

    /** @deprecated A2:MR-01: step-boundary polling was GC-timing dependent; always a no-op. */
    @Deprecated
    public static int pollAtStepBoundary(SplitMix64 rng) {
        return 0;
    }

    public static int pollAfterCollection() {
        return 0;
    }

    public static void clearSession() {
    }

    static boolean lateActionsIdle() {
        return true;
    }
}
