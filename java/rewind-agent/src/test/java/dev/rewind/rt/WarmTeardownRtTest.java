package dev.rewind.rt;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;

import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertTrue;
import static org.junit.jupiter.api.Assertions.fail;

/**
 * Session teardown is bounded by one absolute deadline and reports which session threads survived it
 * (A2:WARM-03, A2:WARM-04); the result says whether the JVM may run another session.
 */
class WarmTeardownRtTest {

    @FunctionalInterface
    interface Body {
        void run(RewindScheduler sched) throws Throwable;
    }

    private static final long JOIN_BUDGET_MS = 150L;
    private String prevBudget;
    private final AtomicBoolean release = new AtomicBoolean(false);
    private final List<Thread> stubborn = new ArrayList<>();

    @BeforeEach
    void setBudget() {
        prevBudget = System.getProperty(RewindScheduler.TEARDOWN_JOIN_MS_PROPERTY);
        System.setProperty(RewindScheduler.TEARDOWN_JOIN_MS_PROPERTY, Long.toString(JOIN_BUDGET_MS));
    }

    @AfterEach
    void cleanup() throws InterruptedException {
        release.set(true);
        for (Thread t : stubborn) {
            t.join(5_000L);
        }
        if (prevBudget == null) {
            System.clearProperty(RewindScheduler.TEARDOWN_JOIN_MS_PROPERTY);
        } else {
            System.setProperty(RewindScheduler.TEARDOWN_JOIN_MS_PROPERTY, prevBudget);
        }
    }

    private static RewindScheduler.SessionConfig config(Path runDir, long maxSteps) {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = 11L;
        cfg.maxSteps = maxSteps;
        return cfg;
    }

    /** Starts a managed thread that parks in a virtual sleep, then (once the session is gone) ignores interrupts. */
    private Thread startStubborn(String name) {
        RewindThread t = new RewindThread(() -> {
            try {
                RewindHooks.threadSleep(10_000_000L, "Stubborn.java", 1);
            } catch (Throwable ignored) {
                // swallows RewindAbortError and InterruptedException alike
            }
            while (!release.get()) {
                try {
                    Thread.sleep(1L);
                } catch (Throwable ignored) {
                    // bad citizen
                }
            }
        }, name);
        t.setDaemon(true);
        stubborn.add(t);
        t.start();
        return t;
    }

    private static RewindScheduler.SessionResult run(RewindScheduler.SessionConfig cfg, Body body) throws Exception {
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            body.run(sched);
        } catch (Throwable t) {
            err = t;
        }
        return sched.endSession(err);
    }

    @Test
    @Timeout(value = 60, unit = TimeUnit.SECONDS)
    void stubbornThreadEndsTeardownWithinDeadlineAndIsReportedAsSurvivor(@TempDir Path dir) throws Exception {
        long[] endNs = new long[2];
        RewindScheduler.SessionConfig cfg = config(dir.resolve("one"), 50_000L);
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        startStubborn("stubborn-leak");
        RewindHooks.threadSleep(1L, "Main.java", 2); // hand the turn over so the thread is inside its body
        endNs[0] = System.nanoTime();
        RewindScheduler.SessionResult res = sched.endSession(null);
        endNs[1] = System.nanoTime();

        assertEquals("pass", res.status, "survivors are a lifecycle fact, not a verdict");
        assertEquals(1, res.survivingThreads.size(), String.valueOf(res.survivingThreads));
        assertEquals("stubborn-leak", res.survivingThreads.get(0));
        assertEquals("surviving_threads", res.retireReason);
        long elapsedMs = (endNs[1] - endNs[0]) / 1_000_000L;
        assertTrue(elapsedMs >= JOIN_BUDGET_MS - 5, "waited the join budget: " + elapsedMs);
        assertTrue(elapsedMs < JOIN_BUDGET_MS + 1_000L, "teardown bounded: " + elapsedMs);
        String json = RewindScheduler.formatWorkerResultJson(res);
        assertTrue(json.contains("\"survivingThreads\":[\"stubborn-leak\"]"), json);
        assertTrue(json.contains("\"retireReason\":\"surviving_threads\""), json);
    }

    @Test
    @Timeout(value = 60, unit = TimeUnit.SECONDS)
    void manyStubbornThreadsShareOneDeadlineInsteadOfTwoHundredMsEach(@TempDir Path dir) throws Exception {
        final int n = 8;
        RewindScheduler.SessionConfig cfg = config(dir.resolve("many"), 50_000L);
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        for (int i = 0; i < n; i++) {
            startStubborn("stubborn-" + i);
        }
        RewindHooks.threadSleep(1L, "Main.java", 3);
        long t0 = System.nanoTime();
        RewindScheduler.SessionResult res = sched.endSession(null);
        long elapsedMs = (System.nanoTime() - t0) / 1_000_000L;

        assertEquals(n, res.survivingThreads.size(), String.valueOf(res.survivingThreads));
        // The old teardown joined each thread for 200 ms in sequence: n * 200 = 1600 ms.
        assertTrue(elapsedMs < n * 200L - 400L, "one shared deadline, not n x 200 ms: " + elapsedMs + " ms");
        assertEquals("surviving_threads", res.retireReason);
    }

    @Test
    @Timeout(value = 60, unit = TimeUnit.SECONDS)
    void cleanSessionHasNoSurvivorsAndIsFitForReuse(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionResult res = run(config(dir.resolve("clean"), 50_000L), sched -> {
            RewindThread t = new RewindThread(() -> RewindHooks.onStep("C", "C.java", 1, "line"), "worker");
            t.start();
            RewindHooks.threadJoin(t, "C.java", 2);
        });
        assertEquals("pass", res.status);
        assertTrue(res.survivingThreads.isEmpty(), String.valueOf(res.survivingThreads));
        assertNull(res.retireReason);
        String json = RewindScheduler.formatWorkerResultJson(res);
        assertTrue(!json.contains("survivingThreads") && !json.contains("retireReason"), json);
    }

    @Test
    @Timeout(value = 60, unit = TimeUnit.SECONDS)
    void plainAssertionFailureIsAsCleanAsAPass(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionResult res = run(config(dir.resolve("assert"), 50_000L), sched -> {
            RewindThread t = new RewindThread(() -> RewindHooks.onStep("A", "A.java", 1, "line"), "worker");
            t.start();
            RewindHooks.threadJoin(t, "A.java", 2);
            throw new AssertionError("expected 2 but was 1");
        });
        assertEquals("fail", res.status);
        assertTrue(res.survivingThreads.isEmpty());
        assertNull(res.retireReason, "a body assertion must not retire the worker");
    }

    @Test
    @Timeout(value = 60, unit = TimeUnit.SECONDS)
    void schedulerAbortRetiresTheWorker(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionResult res = run(config(dir.resolve("abort"), 2_000L), sched -> {
            RewindThread t = new RewindThread(() -> RewindHooks.onStep("S", "S.java", 3, "line"), "worker");
            t.start();
            RewindHooks.threadJoin(t, "S.java", 4);
            for (long i = 0; i < 200_000_000L; i++) {
                RewindHooks.onLoopBackEdge("Spin.java:7");
            }
            fail("loop was never stopped by max_steps");
        });
        assertEquals("timeout", res.status);
        assertNotNull(res.retireReason);
        assertTrue(res.retireReason.startsWith("scheduler_abort:"), res.retireReason);
    }
}
