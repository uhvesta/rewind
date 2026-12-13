package dev.rewind.rt;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import java.nio.file.Path;
import java.time.Duration;
import java.util.concurrent.CancellationException;
import java.util.concurrent.ScheduledFuture;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;

import static org.junit.jupiter.api.Assertions.*;

/**
 * ScheduledThreadPoolExecutor shutdown semantics against the JDK (A2:TIME-09, A2:TIME-10): a running
 * periodic task is cancelled (not left pending) when the executor shuts down, and the delayed/periodic
 * shutdown policies are honoured by the cooperative delegate.
 */
class ScheduledShutdownRtTest {

    private interface Body {
        void run() throws Throwable;
    }

    private static RewindScheduler.SessionResult runSession(Path dir, String name, long seed, Body body)
            throws java.io.IOException {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve(name);
        cfg.seed = seed;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            body.run();
        } catch (Throwable t) {
            err = t;
        }
        return sched.endSession(err);
    }

    private static void assertPass(RewindScheduler.SessionResult res) {
        assertEquals("pass", res.status, () -> res.status
                + (res.failure != null ? (": " + res.failure.kind + " " + res.failure.message) : ""));
    }

    @Test
    void periodicTaskThatShutsDownItsExecutorEndsCancelled(@TempDir Path dir) {
        for (long seed = 0; seed < 4; seed++) {
            final long s = seed;
            RewindScheduler.SessionResult res = assertTimeoutPreemptively(Duration.ofSeconds(60), () ->
                    runSession(dir, "self-" + s, s, () -> {
                        RewindScheduledThreadPoolExecutor ex = new RewindScheduledThreadPoolExecutor(1);
                        AtomicInteger runs = new AtomicInteger();
                        ScheduledFuture<?> f = ex.scheduleAtFixedRate(() -> {
                            if (runs.incrementAndGet() == 2) {
                                ex.shutdown();
                            }
                        }, 0L, 10L, TimeUnit.MILLISECONDS);
                        assertTrue(ex.awaitTermination(5L, TimeUnit.SECONDS));
                        assertTrue(f.isDone(), "periodic future left pending after shutdown");
                        assertTrue(f.isCancelled());
                        assertThrows(CancellationException.class, f::get);
                        assertEquals(2, runs.get());
                    }));
            assertPass(res);
        }
    }

    @Test
    void periodicTaskRunningWhenAnotherThreadShutsDownEndsCancelled(@TempDir Path dir) {
        for (long seed = 0; seed < 4; seed++) {
            final long s = seed;
            RewindScheduler.SessionResult res = assertTimeoutPreemptively(Duration.ofSeconds(60), () ->
                    runSession(dir, "other-" + s, s, () -> {
                        RewindScheduledThreadPoolExecutor ex = new RewindScheduledThreadPoolExecutor(1);
                        RewindCountDownLatch running = new RewindCountDownLatch(1);
                        RewindCountDownLatch proceed = new RewindCountDownLatch(1);
                        ScheduledFuture<?> f = ex.scheduleWithFixedDelay(() -> {
                            running.countDown();
                            try {
                                proceed.await();
                            } catch (InterruptedException e) {
                                Thread.currentThread().interrupt();
                            }
                        }, 0L, 10L, TimeUnit.MILLISECONDS);
                        running.await();
                        ex.shutdown();
                        proceed.countDown();
                        assertTrue(ex.awaitTermination(5L, TimeUnit.SECONDS));
                        assertTrue(f.isCancelled());
                        assertThrows(CancellationException.class, () -> f.get(5L, TimeUnit.SECONDS));
                    }));
            assertPass(res);
        }
    }

    @Test
    void delayedTasksAreDiscardedAtShutdownWhenPolicySaysSo(@TempDir Path dir) {
        RewindScheduler.SessionResult res = assertTimeoutPreemptively(Duration.ofSeconds(60), () ->
                runSession(dir, "delayed", 1L, () -> {
                    RewindScheduledThreadPoolExecutor discard = new RewindScheduledThreadPoolExecutor(1);
                    discard.setExecuteExistingDelayedTasksAfterShutdownPolicy(false);
                    assertFalse(discard.getExecuteExistingDelayedTasksAfterShutdownPolicy());
                    AtomicBoolean ran = new AtomicBoolean();
                    ScheduledFuture<?> f = discard.schedule(() -> ran.set(true), 1L, TimeUnit.HOURS);
                    discard.shutdown();
                    assertTrue(discard.awaitTermination(5L, TimeUnit.SECONDS));
                    assertTrue(f.isCancelled());
                    assertFalse(ran.get());

                    // default policy: delayed work still runs after shutdown
                    RewindScheduledThreadPoolExecutor keep = new RewindScheduledThreadPoolExecutor(1);
                    AtomicBoolean ran2 = new AtomicBoolean();
                    ScheduledFuture<?> f2 = keep.schedule(() -> ran2.set(true), 50L, TimeUnit.MILLISECONDS);
                    keep.shutdown();
                    assertTrue(keep.awaitTermination(5L, TimeUnit.SECONDS));
                    assertTrue(ran2.get());
                    assertFalse(f2.isCancelled());
                }));
        assertPass(res);
    }

    @Test
    void periodicTasksContinueAfterShutdownWhenPolicySaysSo(@TempDir Path dir) {
        RewindScheduler.SessionResult res = assertTimeoutPreemptively(Duration.ofSeconds(60), () ->
                runSession(dir, "periodic-continue", 2L, () -> {
                    RewindScheduledThreadPoolExecutor ex = new RewindScheduledThreadPoolExecutor(1);
                    ex.setContinueExistingPeriodicTasksAfterShutdownPolicy(true);
                    assertTrue(ex.getContinueExistingPeriodicTasksAfterShutdownPolicy());
                    AtomicInteger runs = new AtomicInteger();
                    RewindCountDownLatch three = new RewindCountDownLatch(3);
                    ex.scheduleAtFixedRate(() -> {
                        runs.incrementAndGet();
                        three.countDown();
                    }, 10L, 10L, TimeUnit.MILLISECONDS);
                    ex.shutdown();
                    assertTrue(three.await(5L, TimeUnit.SECONDS));
                    assertFalse(ex.isTerminated());
                    ex.shutdownNow();
                    assertTrue(ex.awaitTermination(5L, TimeUnit.SECONDS));
                    assertTrue(runs.get() >= 3);
                }));
        assertPass(res);
    }
}
