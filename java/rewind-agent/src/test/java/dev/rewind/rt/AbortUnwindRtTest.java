package dev.rewind.rt;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;

import java.lang.reflect.Field;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicInteger;

import static org.junit.jupiter.api.Assertions.*;

/**
 * F-RTSOUND-02 (A2:WARM-01): an abort whose verdict is known must unwind in bounded wall time and keep its
 * original failure, even when a session thread is blocked in a wait the scheduler does not own.
 */
class AbortUnwindRtTest {

    private static final long MAX_STEPS = 2000L;
    // Hard cap so a regression fails instead of spinning forever.
    private static final long LOOP_CAP = 200_000_000L;

    private static void spin(String loc) {
        for (long i = 0; i < LOOP_CAP; i++) {
            RewindHooks.onLoopBackEdge(loc);
        }
        fail("spin loop was never stopped by max_steps");
    }

    private static RewindScheduler.SessionConfig config(Path runDir, long seed, long abortUnwindMs) {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = seed;
        cfg.maxSteps = MAX_STEPS;
        cfg.abortUnwindMs = abortUnwindMs;
        return cfg;
    }

    private static void assertMaxSteps(RewindScheduler.SessionResult res) {
        assertEquals("timeout", res.status, () -> "status; failure=" + (res.failure != null ? res.failure.message : null));
        assertNotNull(res.failure);
        assertNotNull(res.failure.kind);
        assertEquals("max_steps exceeded (" + MAX_STEPS + ")", res.failure.message);
    }

    private static int supervisorPhase(RewindScheduler sched) throws Exception {
        Field f = RewindScheduler.class.getDeclaredField("abortSupervisorPhase");
        f.setAccessible(true);
        return f.getInt(sched);
    }

    private static CountDownLatch sessionEndedLatch(RewindScheduler sched) throws Exception {
        Field f = RewindScheduler.class.getDeclaredField("sessionEndedLatch");
        f.setAccessible(true);
        return (CountDownLatch) f.get(sched);
    }

    /** Child and parent both spin into max_steps; the parent's cleanup then blocks on a real, un-hooked latch. */
    @Test
    @Timeout(value = 60, unit = TimeUnit.SECONDS)
    void abortInterruptsThreadBlockedInRealWaitAndKeepsOriginalVerdict(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = config(dir.resolve("interruptible"), 7L, 2_000L);
        CountDownLatch never = new CountDownLatch(1);
        AtomicInteger interrupts = new AtomicInteger();
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            RewindThread spinner = new RewindThread(() -> spin("Child.java:3"), "spinner");
            spinner.setDaemon(true);
            spinner.start();
            try {
                spin("Parent.java:5");
            } finally {
                try {
                    never.await(); // real java.util.concurrent wait, never counted down
                } catch (InterruptedException e) {
                    interrupts.incrementAndGet();
                }
            }
        } catch (Throwable t) {
            err = t;
        }
        RewindScheduler.SessionResult res = sched.endSession(err);
        assertTrue(err instanceof RewindAbortError, "original abort propagates: " + err);
        assertEquals(1, interrupts.get(), "supervisor interrupted the blocked session thread");
        assertMaxSteps(res);
        assertEquals(3, supervisorPhase(sched), "released by the interrupt phase, not by the deadline");
    }

    /**
     * The blocked thread swallows interrupts, so only the unwind deadline can end the session. Embedded mode (no
     * runner-owned process): the result is written with the original failure, the JVM is not halted, and the
     * later endSession from the stuck thread returns that same result without hanging.
     */
    @Test
    @Timeout(value = 60, unit = TimeUnit.SECONDS)
    void unwindDeadlineFinalizesWithOriginalFailureAndLaterEndSessionReturnsIt(@TempDir Path dir) throws Exception {
        Path runDir = dir.resolve("deadline");
        RewindScheduler.SessionConfig cfg = config(runDir, 11L, 400L);
        cfg.workerResultPath = runDir.resolve(".worker_result.json");
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        CountDownLatch ended = sessionEndedLatch(sched);
        AtomicInteger interrupts = new AtomicInteger();
        Throwable err = null;
        try {
            RewindThread spinner = new RewindThread(() -> spin("Child.java:3"), "spinner");
            spinner.setDaemon(true);
            spinner.start();
            try {
                spin("Parent.java:5");
            } finally {
                boolean done = false;
                while (!done) {
                    try {
                        done = ended.await(30L, TimeUnit.SECONDS);
                        assertTrue(done, "session was never finalized while its thread was stuck");
                    } catch (InterruptedException e) {
                        interrupts.incrementAndGet();
                    }
                }
            }
        } catch (Throwable t) {
            err = t;
        }
        assertTrue(err instanceof RewindAbortError, "original abort propagates: " + err);
        assertTrue(interrupts.get() >= 1, "interrupt phase ran before the deadline");
        assertEquals(4, supervisorPhase(sched));
        assertFalse(RewindScheduler.isActive(), "finalized session released the global boundary");

        String written = new String(Files.readAllBytes(cfg.workerResultPath), StandardCharsets.UTF_8);
        assertTrue(written.contains("max_steps exceeded (" + MAX_STEPS + ")"), written);

        RewindScheduler.SessionResult res = sched.endSession(err);
        assertMaxSteps(res);
        assertTrue(written.contains(res.eventHash), "later endSession returns the finalized result");
        RewindScheduler.SessionResult again = sched.endSession(null);
        assertSame(res, again);

        // The process keeps working: a fresh session starts and passes.
        RewindScheduler next = RewindScheduler.startSession(config(dir.resolve("next"), 1L, 400L));
        assertEquals("pass", next.endSession(null).status);
    }

    /** Ordinary abort: every thread unwinds through hooks, so the supervisor never acts and replay is exact. */
    @Test
    @Timeout(value = 60, unit = TimeUnit.SECONDS)
    void normalAbortDoesNotTriggerSupervisorAndReplaysBitForBit(@TempDir Path dir) throws Exception {
        Path r1 = dir.resolve("r1");
        RewindScheduler.SessionConfig cfg = config(r1, 5L, 400L);
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            RewindThread spinner = new RewindThread(() -> spin("Child.java:3"), "spinner");
            spinner.start();
            spin("Parent.java:5");
        } catch (Throwable t) {
            err = t;
        }
        RewindScheduler.SessionResult first = sched.endSession(err);
        assertMaxSteps(first);
        assertEquals(0, supervisorPhase(sched), "supervisor stayed idle");

        RewindScheduler.SessionConfig rcfg = config(dir.resolve("replay"), 5L, 400L);
        rcfg.mode = RewindScheduler.Mode.REPLAY;
        rcfg.parentSchedulePath = r1.resolve("schedule.bin");
        rcfg.parentEventsPath = r1.resolve("events.jsonl");
        RewindScheduler replaySched = RewindScheduler.startSession(rcfg);
        Throwable rerr = null;
        try {
            RewindThread spinner = new RewindThread(() -> spin("Child.java:3"), "spinner");
            spinner.start();
            spin("Parent.java:5");
        } catch (Throwable t) {
            rerr = t;
        }
        RewindScheduler.SessionResult replay = replaySched.endSession(rerr);
        assertMaxSteps(replay);
        assertEquals(first.failure.step, replay.failure.step);
        assertEquals(first.eventHash, replay.eventHash);
        assertEquals(0, supervisorPhase(replaySched));
    }
}
