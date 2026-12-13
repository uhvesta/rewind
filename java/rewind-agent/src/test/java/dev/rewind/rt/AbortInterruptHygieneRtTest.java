package dev.rewind.rt;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;

import java.lang.reflect.Field;
import java.nio.file.Path;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicReference;

import static org.junit.jupiter.api.Assertions.*;

/**
 * F-RTSOUND-17: the abort supervisor's interrupt of a stuck session thread must not outlive the session. In
 * embedded mode (JUnit/TestNG extensions) the session's main thread runs the next test, which would otherwise see
 * an InterruptedException at its first blocking call; an interrupt the thread had for its own reason is kept.
 */
class AbortInterruptHygieneRtTest {

    private static final long MAX_STEPS = 2000L;
    private static final long LOOP_CAP = 200_000_000L;

    @AfterEach
    void clearSeam() {
        RewindScheduler.testSeam = null;
        Thread.interrupted();
    }

    private static void spin(String loc) {
        for (long i = 0; i < LOOP_CAP; i++) {
            RewindHooks.onLoopBackEdge(loc);
        }
        fail("spin loop was never stopped by max_steps");
    }

    private static RewindScheduler.SessionConfig config(Path runDir, long seed) {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = seed;
        cfg.maxSteps = MAX_STEPS;
        cfg.abortUnwindMs = 2_000L; // interrupt phase after 500 ms, deadline at 2 s
        return cfg;
    }

    private static int supervisorPhase(RewindScheduler sched) throws Exception {
        Field f = RewindScheduler.class.getDeclaredField("abortSupervisorPhase");
        f.setAccessible(true);
        return f.getInt(sched);
    }

    /** Spins T0 and a sibling into max_steps; {@code cleanup} then runs in T0's finally, like user teardown. */
    private static Throwable abortThen(Runnable cleanup) {
        Throwable err = null;
        try {
            RewindThread spinner = new RewindThread(() -> spin("Child.java:3"), "spinner");
            spinner.setDaemon(true);
            spinner.start();
            try {
                spin("Parent.java:5");
            } finally {
                cleanup.run();
            }
        } catch (Throwable t) {
            err = t;
        }
        assertTrue(err instanceof RewindAbortError, "original abort propagates: " + err);
        return err;
    }

    /** R2: the supervisor interrupted T0 (which restored the flag, as well-behaved code does); endSession clears it. */
    @Test
    @Timeout(value = 60, unit = TimeUnit.SECONDS)
    void supervisorInterruptOfSessionThreadIsClearedByEndSession(@TempDir Path dir) throws Exception {
        RewindScheduler sched = RewindScheduler.startSession(config(dir.resolve("r2"), 7L));
        Throwable err = abortThen(() -> {
            try {
                new CountDownLatch(1).await(30L, TimeUnit.SECONDS);
                fail("the supervisor never interrupted the stuck session thread");
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt(); // restore the flag, as the idiom says
            }
        });
        RewindScheduler.SessionResult res = sched.endSession(err);
        boolean interruptedAfter = Thread.interrupted();
        assertEquals("timeout", res.status);
        assertEquals(3, supervisorPhase(sched));
        assertFalse(interruptedAfter, "the supervisor's interrupt leaked past endSession into the next test");
    }

    /** R2: an interrupt the thread already had before the supervisor acted is the caller's own and survives. */
    @Test
    @Timeout(value = 60, unit = TimeUnit.SECONDS)
    void ownPendingInterruptIsPreservedThroughEndSession(@TempDir Path dir) throws Exception {
        RewindScheduler sched = RewindScheduler.startSession(config(dir.resolve("own"), 7L));
        Throwable err = abortThen(() -> {
            Thread.currentThread().interrupt(); // the user's own interrupt, before the supervisor's phase 3
            long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(30L);
            try {
                // Stay stuck without consuming the flag until the supervisor has acted.
                while (supervisorPhase(sched) < 3 && System.nanoTime() < deadline) {
                    Thread.yield();
                }
            } catch (Exception e) {
                throw new IllegalStateException(e);
            }
        });
        assertEquals(3, supervisorPhase(sched), "supervisor reached its interrupt phase");
        RewindScheduler.SessionResult res = sched.endSession(err);
        boolean interruptedAfter = Thread.interrupted();
        assertEquals("timeout", res.status);
        assertTrue(interruptedAfter, "the caller's own pending interrupt was swallowed");
    }

    /**
     * R6: the supervisor decided to interrupt, then endSession ran to completion before it delivered. It must
     * re-check under schedLock and deliver nothing: a late interrupt would land in the next test or seed.
     */
    @Test
    @Timeout(value = 60, unit = TimeUnit.SECONDS)
    void supervisorNeverInterruptsAfterTheSessionFinished(@TempDir Path dir) throws Exception {
        CountDownLatch go = new CountDownLatch(1);
        CountDownLatch endSessionReturned = new CountDownLatch(1);
        AtomicReference<Thread> supervisor = new AtomicReference<>();
        RewindScheduler.testSeam = point -> {
            if (point.equals("before_supervisor_interrupt")
                    && "rewind-abort-supervisor".equals(Thread.currentThread().getName())) {
                supervisor.set(Thread.currentThread());
                go.countDown();
                try {
                    endSessionReturned.await(10L, TimeUnit.SECONDS);
                } catch (InterruptedException ignored) {
                }
            }
        };
        RewindScheduler sched = RewindScheduler.startSession(config(dir.resolve("r6"), 7L));
        Throwable err = abortThen(() -> {
            try {
                assertTrue(go.await(30L, TimeUnit.SECONDS), "supervisor reached its interrupt point");
            } catch (InterruptedException e) {
                fail("interrupted before the supervisor's interrupt point");
            }
        });
        RewindScheduler.SessionResult res = sched.endSession(err);
        endSessionReturned.countDown();
        Thread sup = supervisor.get();
        assertNotNull(sup);
        sup.join(10_000L);
        assertFalse(sup.isAlive(), "supervisor exits once the session ended");
        assertEquals("timeout", res.status);
        assertFalse(Thread.interrupted(), "the supervisor interrupted the session thread after endSession");
    }
}
