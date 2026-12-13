package dev.rewind.rt;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;

import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;

import static org.junit.jupiter.api.Assertions.*;

/**
 * F-RTSOUND-20: after an abort, threads unwind concurrently in real time. Whether a thread leaves its nested
 * {@code synchronized} blocks before or after the session ends must not change the event log: same seed, same
 * {@code eventHash} and event count.
 */
class AbortEventTailDeterminismRtTest {

    private static final int RUNS = 20;
    private static final long MAX_STEPS = 500L;
    private static final long LOOP_CAP = 200_000_000L;

    private final String savedTeardown = System.getProperty(RewindScheduler.TEARDOWN_JOIN_MS_PROPERTY);

    @AfterEach
    void restore() {
        if (savedTeardown == null) {
            System.clearProperty(RewindScheduler.TEARDOWN_JOIN_MS_PROPERTY);
        } else {
            System.setProperty(RewindScheduler.TEARDOWN_JOIN_MS_PROPERTY, savedTeardown);
        }
        Thread.interrupted(); // an abort supervisor interrupt of this (session) thread must not leak
    }

    private static void spin(String loc) {
        for (long i = 0; i < LOOP_CAP; i++) {
            RewindHooks.onLoopBackEdge(loc);
        }
        fail("spin loop was never stopped by max_steps");
    }

    private static void awaitQuietly(CountDownLatch latch) {
        long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(30L);
        while (System.nanoTime() < deadline) {
            try {
                if (latch.await(100L, TimeUnit.MILLISECONDS)) {
                    return;
                }
            } catch (InterruptedException ignored) {
                // endSession / abort supervisor interrupts
            }
        }
        fail("latch not released within 30s");
    }

    private static void joinQuietly(Thread t) {
        long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(30L);
        while (t.isAlive() && System.nanoTime() < deadline) {
            try {
                t.join(50L);
            } catch (InterruptedException ignored) {
                // abort supervisor
            }
        }
        assertFalse(t.isAlive(), t.getName() + " did not finish");
    }

    /**
     * One run of the same seed: the worker holds three nested monitors and spins into max_steps. With
     * {@code unwindBeforeEnd} the session thread waits until the worker has left all three blocks before it ends
     * the session; otherwise the worker leaves them only after the session ended.
     */
    private static RewindScheduler.SessionResult run(Path runDir, boolean unwindBeforeEnd) throws Exception {
        return run(runDir, unwindBeforeEnd, 0);
    }

    /** endWith: 0 the session thread's own error, 1 an assertion failure it raised after the abort, 2 null (what
     * the abort finalizer passes when it ends the session in the session thread's place). */
    private static RewindScheduler.SessionResult run(Path runDir, boolean unwindBeforeEnd, int endWith)
            throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = 7L;
        cfg.maxSteps = MAX_STEPS;
        Object a = new Object();
        Object b = new Object();
        Object c = new Object();
        CountDownLatch unwound = new CountDownLatch(1);
        CountDownLatch ended = new CountDownLatch(1);
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        RewindThread worker = new RewindThread(() -> {
            try {
                RewindHooks.monitorEnter(a, "Tail.java", 10);
                try {
                    RewindHooks.monitorEnter(b, "Tail.java", 11);
                    try {
                        RewindHooks.monitorEnter(c, "Tail.java", 12);
                        try {
                            spin("Tail.java:13");
                        } finally {
                            if (!unwindBeforeEnd) {
                                awaitQuietly(ended);
                            }
                            RewindHooks.monitorExit(c, "Tail.java", 14);
                        }
                    } finally {
                        RewindHooks.monitorExit(b, "Tail.java", 15);
                    }
                } finally {
                    RewindHooks.monitorExit(a, "Tail.java", 16);
                }
            } catch (Throwable ignored) {
                // unwinds with the abort
            } finally {
                unwound.countDown();
            }
        }, "unwinder");
        Throwable err = null;
        try {
            worker.start();
            RewindHooks.threadJoin(worker, "Tail.java", 20);
        } catch (Throwable t) {
            err = t;
        }
        if (unwindBeforeEnd) {
            awaitQuietly(unwound);
        }
        if (endWith == 1) {
            err = new AssertionError("asserted after the abort");
        } else if (endWith == 2) {
            err = null;
        }
        RewindScheduler.SessionResult res = sched.endSession(err);
        ended.countDown();
        joinQuietly(worker);
        return res;
    }

    @Test
    @Timeout(value = 120, unit = TimeUnit.SECONDS)
    void unwindingAfterAbortDoesNotChangeTheEventLog(@TempDir Path dir) throws Exception {
        System.setProperty(RewindScheduler.TEARDOWN_JOIN_MS_PROPERTY, "50");
        List<String> seen = new ArrayList<>();
        String firstHash = null;
        long firstCount = -1L;
        boolean differs = false;
        for (int i = 0; i < RUNS; i++) {
            boolean before = (i % 2) == 0;
            RewindScheduler.SessionResult res = run(dir.resolve("run" + i), before);
            assertEquals("timeout", res.status, "run " + i);
            assertFalse(res.eventHash.isEmpty(), "run " + i + " has an eventHash");
            seen.add((before ? "before" : "after") + ":" + res.eventCount + ":" + res.eventHash);
            if (firstHash == null) {
                firstHash = res.eventHash;
                firstCount = res.eventCount;
            } else if (!firstHash.equals(res.eventHash) || firstCount != res.eventCount) {
                differs = true;
            }
        }
        assertFalse(differs, "eventHash/eventCount depend on when the worker unwound: " + seen);
    }

    @Test
    @Timeout(value = 60, unit = TimeUnit.SECONDS)
    void sessionEndRecordsDoNotDependOnWhichThreadFinalizes(@TempDir Path dir) throws Exception {
        System.setProperty(RewindScheduler.TEARDOWN_JOIN_MS_PROPERTY, "50");
        List<String> seen = new ArrayList<>();
        for (int endWith = 0; endWith < 3; endWith++) {
            RewindScheduler.SessionResult res = run(dir.resolve("end" + endWith), true, endWith);
            assertEquals("timeout", res.status, "endWith " + endWith);
            seen.add(endWith + ":" + res.eventCount + ":" + res.eventHash);
        }
        String first = seen.get(0).substring(2);
        for (String s : seen) {
            assertEquals(first, s.substring(2), "session thread vs abort finalizer end records: " + seen);
        }
    }
}
