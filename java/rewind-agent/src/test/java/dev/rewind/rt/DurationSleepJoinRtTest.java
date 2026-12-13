package dev.rewind.rt;

import dev.rewind.rt.RewindScheduler.SessionConfig;
import dev.rewind.rt.RewindScheduler.SessionResult;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;

import java.nio.file.Path;
import java.time.Duration;

import static org.junit.jupiter.api.Assertions.*;

/**
 * A1:BC-16 (F-JVMSEM-20): {@code Thread.sleep(Duration)} / {@code Thread.join(Duration)} hooks convert the duration
 * exactly as the JDK does and advance virtual time instead of blocking for real while holding the turn.
 */
@Timeout(60)
class DurationSleepJoinRtTest {

    private static final String FILE = "DurationSleepJoinRtTest.java";

    private interface SessionBody {
        void run(RewindScheduler sched) throws Exception;
    }

    private static SessionResult runSession(Path runDir, SessionBody body) throws Exception {
        SessionConfig cfg = new SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = 3L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            body.run(sched);
        } catch (Throwable t) {
            err = t;
        }
        return sched.endSession(err);
    }

    private static String describe(SessionResult r) {
        return r.status + " steps=" + r.steps + " vt=" + r.virtualTimeNs
                + (r.failure != null ? " failure=" + r.failure.kind + ": " + r.failure.message : "");
    }

    @Test
    void durationConversionSaturatesLikeTimeUnitConvert() {
        assertEquals(30_000_000L, RewindDurationHooks.toNanosSaturated(Duration.ofMillis(30)));
        assertEquals(-1L, RewindDurationHooks.toNanosSaturated(Duration.ofNanos(-1)));
        assertEquals(Long.MAX_VALUE, RewindDurationHooks.toNanosSaturated(Duration.ofSeconds(Long.MAX_VALUE)));
        assertEquals(Long.MIN_VALUE, RewindDurationHooks.toNanosSaturated(Duration.ofSeconds(Long.MIN_VALUE)));
        assertThrows(NullPointerException.class, () -> RewindDurationHooks.toNanosSaturated(null));
    }

    @Test
    void sleepDurationAdvancesVirtualTimeWithoutRealSleep(@TempDir Path dir) throws Exception {
        long[] observed = new long[3];
        long wallStart = System.nanoTime();
        SessionResult res = runSession(dir.resolve("run"), sched -> {
            long t0 = sched.getVirtualTimeNs();
            RewindDurationHooks.threadSleep(Duration.ofSeconds(5), FILE, 1);
            observed[0] = sched.getVirtualTimeNs() - t0;
            t0 = sched.getVirtualTimeNs();
            RewindDurationHooks.threadSleep(Duration.ofNanos(1_500_000L), FILE, 2);
            observed[1] = sched.getVirtualTimeNs() - t0;
            Thread.currentThread().interrupt();
            RewindDurationHooks.threadSleep(Duration.ofSeconds(-1), FILE, 3);
            observed[2] = Thread.interrupted() ? 1L : 0L;
        });
        long wallMs = (System.nanoTime() - wallStart) / 1_000_000L;
        assertEquals("pass", res.status, describe(res));
        assertTrue(observed[0] >= 5_000_000_000L, "5 s duration must advance virtual time, got " + observed[0]);
        assertTrue(observed[1] >= 1_500_000L, "sub-millisecond part must be kept, got " + observed[1]);
        assertEquals(1L, observed[2], "a negative duration returns at once and leaves the interrupt flag set");
        assertTrue(wallMs < 4_000L, "virtual sleep must not block for real: " + wallMs + " ms");
    }

    @Test
    void joinDurationFollowsJdkContract(@TempDir Path dir) throws Exception {
        String[] observed = new String[5];
        SessionResult res = runSession(dir.resolve("run"), sched -> {
            RewindThread unstarted = new RewindThread(() -> { });
            try {
                RewindDurationHooks.threadJoin(unstarted, Duration.ofMillis(1), FILE, 10);
                observed[0] = "returned";
            } catch (IllegalThreadStateException e) {
                observed[0] = "IllegalThreadStateException";
            }
            RewindThread sleeper = new RewindThread(() -> {
                try {
                    RewindHooks.threadSleep(1_000L, FILE, 11);
                } catch (InterruptedException ignored) {
                }
            });
            sleeper.start();
            long t0 = sched.getVirtualTimeNs();
            observed[1] = String.valueOf(RewindDurationHooks.threadJoin(sleeper, Duration.ofMillis(20), FILE, 12));
            observed[2] = String.valueOf(sched.getVirtualTimeNs() - t0 >= 20_000_000L);
            observed[3] = String.valueOf(RewindDurationHooks.threadJoin(sleeper, Duration.ZERO, FILE, 13));
            observed[4] = String.valueOf(
                    RewindDurationHooks.threadJoin(sleeper, Duration.ofSeconds(Long.MAX_VALUE), FILE, 14));
        });
        assertEquals("pass", res.status, describe(res));
        assertEquals("IllegalThreadStateException", observed[0]);
        assertEquals("false", observed[1], "a 20 ms join on a thread sleeping 1 s times out");
        assertEquals("true", observed[2], "the timed-out join waited 20 ms of virtual time");
        assertEquals("false", observed[3], "zero duration on a live thread returns false at once");
        assertEquals("true", observed[4], "saturated duration waits until the thread terminates");
    }
}
