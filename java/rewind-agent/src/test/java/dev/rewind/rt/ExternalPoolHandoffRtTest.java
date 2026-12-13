package dev.rewind.rt;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;

import java.nio.file.Path;
import java.util.concurrent.FutureTask;
import java.util.concurrent.LinkedBlockingQueue;
import java.util.concurrent.ScheduledThreadPoolExecutor;
import java.util.concurrent.ThreadPoolExecutor;
import java.util.concurrent.TimeUnit;

import static org.junit.jupiter.api.Assertions.*;

/**
 * A2:CON-10 / F-SYNC-102 (and F-NET-07): an external single-worker pool (created by uninstrumented code, as this test
 * class is) with tasks queued behind a gated first task. When the worker finished a task while the test thread waited,
 * the worker itself made the next decision, so the arrival of the next queued task (which only it can take) lost to an
 * instantaneous virtual-clock jump (fabricated timeout) or to deadlock detection (fabricated deadlock). On a real JVM
 * the gate opens and all 11 tasks run.
 */
class ExternalPoolHandoffRtTest {

    private static final int QUEUED = 10;

    private static Runnable submit(ThreadPoolExecutor pool, Runnable task, int line) {
        Runnable wrapped = RewindAsyncBoundary.wrapSubmitRunnable(pool, task, "execute", "Handoff.java", line);
        pool.execute(wrapped);
        RewindAsyncBoundary.afterSubmit(pool, wrapped, "execute", "Handoff.java", line);
        return wrapped;
    }

    private static RewindScheduler.SessionResult runQueuedBehindGate(Path dir, long seed, boolean timed) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir;
        cfg.seed = seed;
        ThreadPoolExecutor pool = new ThreadPoolExecutor(1, 1, 60L, TimeUnit.SECONDS, new LinkedBlockingQueue<Runnable>(),
                r -> new Thread(r, "external-handoff-worker"));
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        RewindScheduler.SessionResult res;
        try {
            RewindCountDownLatch gate = new RewindCountDownLatch(1);
            RewindCountDownLatch done = new RewindCountDownLatch(QUEUED + 1);
            submit(pool, () -> {
                try {
                    gate.await();
                } catch (InterruptedException e) {
                    throw new RuntimeException(e);
                }
                done.countDown();
            }, 10);
            for (int i = 0; i < QUEUED; i++) {
                submit(pool, done::countDown, 20 + i);
            }
            gate.countDown();
            if (timed) {
                assertTrue(done.await(30, TimeUnit.SECONDS),
                        "virtual 30 s deadline must not beat queued work, count=" + done.getCount());
            } else {
                done.await();
            }
            assertEquals(0L, done.getCount());
        } catch (Throwable t) {
            err = t;
        } finally {
            res = sched.endSession(err);
            pool.shutdownNow();
            assertTrue(pool.awaitTermination(10, TimeUnit.SECONDS));
        }
        if (err instanceof Error) {
            throw (Error) err;
        }
        if (err != null) {
            throw new AssertionError(err);
        }
        return res;
    }

    @Test
    @Timeout(60)
    void timedWaitIsNotBeatenByAVirtualClockJump(@TempDir Path dir) throws Exception {
        for (long seed = 0; seed < 6; seed++) {
            RewindScheduler.SessionResult r = runQueuedBehindGate(dir.resolve("timed-" + seed), seed, true);
            assertEquals("pass", r.status, "seed " + seed);
            assertEquals(0, r.pendingAsyncTasksAtEnd, "seed " + seed);
        }
    }

    @Test
    @Timeout(60)
    void untimedWaitIsNotAFalseDeadlock(@TempDir Path dir) throws Exception {
        for (long seed = 0; seed < 4; seed++) {
            RewindScheduler.SessionResult r = runQueuedBehindGate(dir.resolve("untimed-" + seed), seed, false);
            assertEquals("pass", r.status, "seed " + seed);
        }
    }

    /**
     * The decision is made by the waiting test thread itself (a wrapped executor gets no dispatch wait in afterSubmit):
     * the external worker starts ~20 ms (real) later; the virtual 5 s deadline used to fire at once (CLI probe
     * Con10Probe#futureGetOnWrappedExternalPool, seed 15: CLOCK_JUMP 5 s at step 3, ADOPT T1 at step 5).
     */
    @Test
    @Timeout(60)
    void timedWaitWaitsForAnAcceptedExternalTaskThatHasNotStartedYet(@TempDir Path dir) throws Exception {
        for (long seed = 0; seed < 3; seed++) {
            RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
            cfg.runDir = dir.resolve("slow-start-" + seed);
            cfg.seed = seed;
            ThreadPoolExecutor real = new ThreadPoolExecutor(1, 1, 60L, TimeUnit.SECONDS,
                    new LinkedBlockingQueue<Runnable>(), r -> new Thread(() -> {
                        try {
                            Thread.sleep(20L); // real: this test class is not instrumented
                        } catch (InterruptedException e) {
                            return;
                        }
                        r.run();
                    }, "external-slow-start-worker"));
            java.util.concurrent.ExecutorService wrapped = java.util.concurrent.Executors.unconfigurableExecutorService(real);
            RewindScheduler sched = RewindScheduler.startSession(cfg);
            Throwable err = null;
            RewindScheduler.SessionResult res;
            try {
                RewindCountDownLatch done = new RewindCountDownLatch(1);
                Runnable w = RewindAsyncBoundary.wrapSubmitRunnable(wrapped, done::countDown, "execute", "Slow.java", 5);
                wrapped.execute(w);
                RewindAsyncBoundary.afterSubmit(wrapped, w, "execute", "Slow.java", 5);
                assertTrue(done.await(5, TimeUnit.SECONDS), "virtual 5 s deadline beat an accepted external task");
            } catch (Throwable t) {
                err = t;
            } finally {
                res = sched.endSession(err);
                real.shutdownNow();
                assertTrue(real.awaitTermination(10, TimeUnit.SECONDS));
            }
            if (err != null) {
                throw new AssertionError("seed " + seed, err);
            }
            assertEquals("pass", res.status, "seed " + seed);
        }
    }

    @Test
    void onlyLiveTrackedHeadsCountAsArrivals() throws Exception {
        assertFalse(ExternalPoolHandoff.isLiveTrackedSubmission(null));
        FutureTask<Object> cancelled = new FutureTask<>(() -> { }, null);
        assertTrue(cancelled.cancel(false));
        assertFalse(ExternalPoolHandoff.isLiveTrackedSubmission(cancelled), "a cancelled FutureTask never arrives");
        assertTrue(ExternalPoolHandoff.isLiveTrackedSubmission(new FutureTask<>(() -> { }, null)));
        assertFalse(ExternalPoolHandoff.isLiveTrackedSubmission(() -> { }), "untracked runnables are not arrivals");
        assertFalse(ExternalPoolHandoff.workerTakesNextQueuedTask(null));
        assertFalse(ExternalPoolHandoff.workerTakesNextQueuedTask(new Object()));
        ScheduledThreadPoolExecutor stpe = new ScheduledThreadPoolExecutor(1);
        try {
            assertFalse(ExternalPoolHandoff.workerTakesNextQueuedTask(stpe), "delayed queues are never handed off");
        } finally {
            stpe.shutdownNow();
        }
        ThreadPoolExecutor idle = new ThreadPoolExecutor(1, 1, 60L, TimeUnit.SECONDS, new LinkedBlockingQueue<Runnable>());
        try {
            assertFalse(ExternalPoolHandoff.workerTakesNextQueuedTask(idle), "empty queue: nothing to take");
        } finally {
            idle.shutdownNow();
        }
    }
}
