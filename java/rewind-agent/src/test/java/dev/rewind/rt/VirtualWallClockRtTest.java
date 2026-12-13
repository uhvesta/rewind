package dev.rewind.rt;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import java.nio.file.Path;
import java.time.Clock;
import java.time.Instant;

import static org.junit.jupiter.api.Assertions.*;

/**
 * F-SYNC-70: the virtual {@code Instant} family must model the running JDK's wall clock. On Java 8
 * {@code Clock.systemUTC().instant()} is {@code Instant.ofEpochMilli(System.currentTimeMillis())} (no sub-millisecond
 * digits); on 9+ sub-millisecond precision is kept. On every version {@code Instant.now().toEpochMilli()} must agree
 * with {@code System.currentTimeMillis()} (same millisecond, monotone), and {@code nanoTime()} must be unaffected.
 */
class VirtualWallClockRtTest {

    private static final long BASE_MS = 1_700_000_000_123L;

    @Test
    void resolutionIsDecidedFromTheSpecVersion() {
        assertTrue(VirtualWallClock.isMillisResolution("1.8"));
        assertTrue(VirtualWallClock.isMillisResolution("1.7"));
        assertFalse(VirtualWallClock.isMillisResolution("9"));
        assertFalse(VirtualWallClock.isMillisResolution("11"));
        assertFalse(VirtualWallClock.isMillisResolution("17"));
        assertFalse(VirtualWallClock.isMillisResolution("25"));
        assertFalse(VirtualWallClock.isMillisResolution(null));
        assertEquals(VirtualWallClock.isMillisResolution(System.getProperty("java.specification.version")),
                VirtualWallClock.MILLIS_RESOLUTION);
    }

    @Test
    void java8InstantIsExactlyTheVirtualCurrentTimeMillis() {
        long[] effs = {0L, 1L, 999_999L, 1_000_000L, 1_000_001L, 123_456_789L, -1L, -1_500_000L, 86_400_000_000_000L};
        long[] offsets = {0L, 1L, 1_000L, 999_999L, 1_000_000L, 5_000_000_123L, Long.MAX_VALUE};
        for (long eff : effs) {
            for (long off : offsets) {
                Instant i = VirtualWallClock.instant(BASE_MS, eff, off, true);
                assertEquals(0, i.getNano() % 1_000_000, "eff=" + eff + " off=" + off + " -> " + i);
                assertEquals(VirtualWallClock.millis(BASE_MS, eff), i.toEpochMilli());
                assertEquals(Instant.ofEpochMilli(i.toEpochMilli()), i);
            }
        }
        // The first read of a session (eff=0, offset=1000) is what fabricated fastjson Issue2784's failure.
        assertEquals(Instant.ofEpochMilli(BASE_MS), VirtualWallClock.instant(BASE_MS, 0L, 1_000L, true));
    }

    @Test
    void java9InstantKeepsSubMillisecondPrecisionAndMatchesTheLegacyValue() {
        // Below the millisecond boundary the value is identical to the pre-fix formula
        // base + virtualTime + skew + readOffset, so JDK 9+ runs observe the same instants as before.
        long[][] cases = {{0L, 1_000L}, {0L, 3_000L}, {1_234_567L, 1_000L}, {5_000_000L, 999_999L}, {-1L, 0L}};
        for (long[] c : cases) {
            Instant legacy = Instant.ofEpochSecond(Math.floorDiv(BASE_MS, 1000L),
                    Math.floorMod(BASE_MS, 1000L) * 1_000_000L + c[0] + c[1]);
            assertEquals(legacy, VirtualWallClock.instant(BASE_MS, c[0], c[1], false), "eff=" + c[0] + " off=" + c[1]);
        }
        assertEquals(1_000, VirtualWallClock.instant(BASE_MS, 0L, 1_000L, false).getNano() % 1_000_000);
    }

    @Test
    void java9InstantNeverLeavesTheMillisecondOfCurrentTimeMillis() {
        Instant prev = null;
        long offset = 0L;
        for (long eff = 0L; eff < 12_000_000L; eff += 333_333L) {
            for (int r = 0; r < 700; r++) {
                offset += 1_000L; // one Instant read
                Instant i = VirtualWallClock.instant(BASE_MS, eff, offset, false);
                assertEquals(VirtualWallClock.millis(BASE_MS, eff), i.toEpochMilli(), "eff=" + eff + " off=" + offset);
                if (prev != null) {
                    assertFalse(i.isBefore(prev), "monotone: " + prev + " then " + i);
                }
                prev = i;
            }
        }
        assertEquals(999_999, VirtualWallClock.instant(BASE_MS, 0L, Long.MAX_VALUE, false).getNano() % 1_000_000);
    }

    @Test
    void sessionInstantAndCurrentTimeMillisStayConsistentAndNanoTimeIsUnchanged(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("virtual-wall-clock");
        cfg.seed = 7L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            // nanoTime semantics: +1 ns per nanoTime read, +1000 ns per Instant read, as before the fix.
            long n1 = sched.nanoTime();
            RewindHooks.instantNow();
            long n2 = sched.nanoTime();
            assertEquals(1_001L, n2 - n1);

            Clock utc = RewindHooks.clockSystemUTC();
            long prevMs = Long.MIN_VALUE;
            Instant prevInstant = null;
            // > 1000 Instant reads: the pre-fix per-read offset pushed Instant.now() a whole millisecond (and more)
            // ahead of System.currentTimeMillis().
            for (int i = 0; i < 3_000; i++) {
                long t1 = RewindHooks.currentTimeMillis();
                Instant inst = RewindHooks.instantNow();
                long t2 = utc.millis();
                long im = inst.toEpochMilli();
                assertTrue(prevMs <= t1, "i=" + i + " currentTimeMillis went backwards: " + prevMs + " -> " + t1);
                assertTrue(t1 <= im, "i=" + i + " t1=" + t1 + " instantMs=" + im);
                assertTrue(im <= t2, "i=" + i + " instantMs=" + im + " t2=" + t2);
                if (prevInstant != null) {
                    assertFalse(inst.isBefore(prevInstant), "i=" + i + " Instant went backwards");
                }
                if (VirtualWallClock.MILLIS_RESOLUTION) {
                    assertEquals(0, inst.getNano() % 1_000_000, "i=" + i + " " + inst);
                }
                prevMs = t2;
                prevInstant = inst;
            }
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }
}
