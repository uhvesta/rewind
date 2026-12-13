package dev.rewind.rt;

import java.time.Instant;

/**
 * Builds the virtual {@code Instant} returned by {@code Instant.now()}, {@code Clock.systemUTC().instant()} and the
 * {@code java.time} {@code now()} family, so that it models the running JDK's wall clock.
 *
 * <ul>
 *   <li>Java 8: {@code Clock.systemUTC().instant()} is {@code Instant.ofEpochMilli(System.currentTimeMillis())}, so the
 *       virtual instant is exactly the virtual {@code currentTimeMillis()} with no sub-millisecond digits.</li>
 *   <li>Java 9+: sub-millisecond precision is kept (virtual time plus the per-read offset), but the instant never leaves
 *       the millisecond that {@code currentTimeMillis()} reports at the same virtual time, so the two APIs stay
 *       mutually consistent and monotone.</li>
 * </ul>
 *
 * The resolution is decided from {@code java.specification.version} (deterministic), never by sampling the host clock.
 * Pure functions only; no scheduler state.
 */
final class VirtualWallClock {
    private static final long NANOS_PER_MILLI = 1_000_000L;

    /** True when the running JVM's system clock has millisecond resolution (Java 8 and older). */
    static final boolean MILLIS_RESOLUTION = isMillisResolution(System.getProperty("java.specification.version"));

    private VirtualWallClock() {
    }

    /** Java 8 and older report {@code java.specification.version} as {@code 1.x}; 9+ report the bare feature number. */
    static boolean isMillisResolution(String specVersion) {
        return specVersion != null && specVersion.trim().startsWith("1.");
    }

    /** The virtual {@code System.currentTimeMillis()} for a wall timeline of {@code effectiveNs} past the base epoch. */
    static long millis(long baseWallEpochMs, long effectiveNs) {
        return baseWallEpochMs + Math.floorDiv(effectiveNs, NANOS_PER_MILLI);
    }

    /**
     * @param baseWallEpochMs session wall-clock origin in epoch milliseconds
     * @param effectiveNs     virtual wall timeline past the origin (virtual time plus wall-clock skew), the same value
     *                        {@code currentTimeMillis()} is derived from
     * @param readOffsetNs    the scheduler's non-negative per-read offset (keeps successive 9+ reads distinct)
     * @param millisResolution true to model a millisecond-resolution system clock (Java 8)
     */
    static Instant instant(long baseWallEpochMs, long effectiveNs, long readOffsetNs, boolean millisResolution) {
        long ms = millis(baseWallEpochMs, effectiveNs);
        long sec = Math.floorDiv(ms, 1000L);
        long milliNanos = Math.floorMod(ms, 1000L) * NANOS_PER_MILLI;
        if (millisResolution) {
            return Instant.ofEpochSecond(sec, milliNanos);
        }
        long sub = Math.floorMod(effectiveNs, NANOS_PER_MILLI);
        long room = (NANOS_PER_MILLI - 1L) - sub;
        long offset = Math.max(0L, readOffsetNs);
        sub = offset >= room ? NANOS_PER_MILLI - 1L : sub + offset;
        return Instant.ofEpochSecond(sec, milliNanos + sub);
    }
}
