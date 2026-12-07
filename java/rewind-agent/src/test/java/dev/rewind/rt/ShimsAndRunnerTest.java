package dev.rewind.rt;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import java.nio.file.Path;
import java.util.concurrent.ArrayBlockingQueue;
import java.util.concurrent.RejectedExecutionException;
import java.util.concurrent.SynchronousQueue;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;

import static org.junit.jupiter.api.Assertions.*;

class ShimsAndRunnerTest {

    @Test
    void semaphoreAndCountDownLatchAreDeterministic(@TempDir Path dir) throws Exception {
        String h1 = runSemaphoreAndLatch(dir.resolve("r1"), 13L);
        String h2 = runSemaphoreAndLatch(dir.resolve("r2"), 13L);
        assertEquals(h1, h2);
    }

    private String runSemaphoreAndLatch(Path runDir, long seed) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = seed;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            RewindSemaphore sem = new RewindSemaphore(1, true);
            RewindCountDownLatch started = new RewindCountDownLatch(1);
            RewindCountDownLatch done = new RewindCountDownLatch(1);
            AtomicInteger acquired = new AtomicInteger(0);

            sem.acquire();
            RewindThread t1 = new RewindThread(() -> {
                try {
                    started.countDown();
                    assertTrue(sem.tryAcquire(500, TimeUnit.MILLISECONDS));
                    acquired.incrementAndGet();
                    sem.release();
                } catch (InterruptedException e) {
                    fail(e);
                } finally {
                    done.countDown();
                }
            });
            t1.start();
            started.await();
            RewindHooks.threadSleep(10, "ShimsAndRunnerTest.java", 49);
            sem.release();
            assertTrue(done.await(2, TimeUnit.SECONDS));
            RewindHooks.threadJoin(t1, "ShimsAndRunnerTest.java", 52);
            assertEquals(1, acquired.get());
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            assertEquals("pass", res.status);
        }
        return EventLog.readAll(cfg.runDir.resolve("events.jsonl")).stream()
                .map(EventLog.CanonicalEvent::toCanonicalLine)
                .reduce("", String::concat);
    }

    @Test
    void threadPoolExecutorRejectsWhenFullAndInterruptWakesWaiter(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("tpe");
        cfg.seed = 42L;
        cfg.maxSteps = 5000L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            RewindThreadPoolExecutor exec = new RewindThreadPoolExecutor(
                    1, 1, 10, TimeUnit.MILLISECONDS, new RewindArrayBlockingQueue<>(1)
            );
            RewindCountDownLatch running = new RewindCountDownLatch(1);
            RewindCountDownLatch release = new RewindCountDownLatch(1);

            exec.execute(() -> {
                running.countDown();
                try {
                    release.await();
                } catch (InterruptedException ignored) {
                }
            });
            running.await();
            exec.execute(() -> {}); // fills queue capacity 1
            assertThrows(RejectedExecutionException.class, () -> exec.execute(() -> {}));

            release.countDown();
            exec.shutdown();
            assertTrue(exec.awaitTermination(2, TimeUnit.SECONDS));

            // Verify Thread.yield() spin-wait exits under PCT without livelocking
            AtomicBoolean stop = new AtomicBoolean(false);
            RewindThread spinner = new RewindThread(() -> {
                while (!stop.get()) {
                    RewindHooks.threadYield("ShimsAndRunnerTest.java", 100);
                }
            });
            spinner.start();
            RewindHooks.threadYield("ShimsAndRunnerTest.java", 104);
            stop.set(true);
            RewindHooks.threadJoin(spinner, "ShimsAndRunnerTest.java", 106);

            // Verify interrupt wakes blocked RewindSemaphore waiter
            RewindSemaphore emptySem = new RewindSemaphore(0);
            AtomicBoolean interrupted = new AtomicBoolean(false);
            RewindThread waiter = new RewindThread(() -> {
                try {
                    emptySem.acquire();
                } catch (InterruptedException e) {
                    interrupted.set(true);
                }
            });
            waiter.start();
            RewindHooks.threadSleep(10, "ShimsAndRunnerTest.java", 118);
            waiter.interrupt();
            RewindHooks.threadJoin(waiter, "ShimsAndRunnerTest.java", 120);
            assertTrue(interrupted.get());
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            assertEquals("pass", res.status);
        }
    }

    @Test
    void synchronousQueueAndTimeUnitSleepWorkDeterministically(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("sq");
        cfg.seed = 5L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            SynchronousQueue<String> sq = new RewindSynchronousQueue<>();
            AtomicBoolean taken = new AtomicBoolean(false);
            RewindThread consumer = new RewindThread(() -> {
                try {
                    assertEquals("hello", sq.take());
                    taken.set(true);
                } catch (InterruptedException e) {
                    fail(e);
                }
            });
            consumer.start();
            RewindHooks.timeUnitSleep(TimeUnit.MILLISECONDS, 5, "ShimsAndRunnerTest.java", 150);
            sq.put("hello");
            RewindHooks.threadJoin(consumer, "ShimsAndRunnerTest.java", 152);
            assertTrue(taken.get());
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            assertEquals("pass", res.status);
        }
    }

    @Test
    void scheduledFutureCancelTrueInterruptsRunningTask(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("cancel-interrupt");
        cfg.seed = 7L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            RewindScheduledThreadPoolExecutor exec = new RewindScheduledThreadPoolExecutor(1);
            RewindCountDownLatch started = new RewindCountDownLatch(1);
            RewindCountDownLatch waitForever = new RewindCountDownLatch(1);
            AtomicBoolean interrupted = new AtomicBoolean(false);
            RewindCountDownLatch finished = new RewindCountDownLatch(1);

            var future = exec.schedule(() -> {
                started.countDown();
                try {
                    waitForever.await(5, TimeUnit.SECONDS);
                } catch (InterruptedException e) {
                    interrupted.set(true);
                } finally {
                    finished.countDown();
                }
            }, 0, TimeUnit.MILLISECONDS);

            started.await();
            assertTrue(future.cancel(true));
            assertTrue(finished.await(2, TimeUnit.SECONDS));
            assertTrue(interrupted.get());

            // Verify worker thread's interrupted flag was cleared before running next task
            AtomicBoolean nextSawInterrupt = new AtomicBoolean(false);
            var nextFuture = exec.submit(() -> nextSawInterrupt.set(Thread.currentThread().isInterrupted()));
            nextFuture.get(2, TimeUnit.SECONDS);
            assertFalse(nextSawInterrupt.get());
            exec.shutdownNow();
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            assertEquals("pass", res.status);
        }
    }

    @Test
    void clinitDepthPreventsPreemptionToOtherThread(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("clinit-no-preempt");
        cfg.seed = 0L;
        cfg.strategy = RewindScheduler.Strategy.PCT;
        cfg.depth = 3;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            AtomicBoolean otherRanDuringClinit = new AtomicBoolean(false);
            AtomicBoolean inClinit = new AtomicBoolean(false);
            RewindThread worker = new RewindThread(() -> {
                if (inClinit.get()) {
                    otherRanDuringClinit.set(true);
                }
            });
            worker.start();

            RewindHooks.onClinitEnter();
            inClinit.set(true);
            try {
                for (int i = 0; i < 20; i++) {
                    RewindHooks.onStep("ClinitTest", "ClinitTest.java", 10 + i, "line");
                }
            } finally {
                inClinit.set(false);
                RewindHooks.onClinitExit();
            }

            RewindHooks.threadJoin(worker, "ShimsAndRunnerTest.java", 230);
            assertFalse(otherRanDuringClinit.get());
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            assertEquals("pass", res.status);
        }
    }

    @Test
    void scheduledExecutorOrdersByDeadlineAndSharesVirtualTime(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("exec-deadline");
        cfg.seed = 3L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            RewindScheduledThreadPoolExecutor exec = new RewindScheduledThreadPoolExecutor(1);
            java.util.List<String> order = java.util.Collections.synchronizedList(new java.util.ArrayList<>());
            RewindCountDownLatch done = new RewindCountDownLatch(12);

            exec.schedule(() -> {
                order.add("late");
                done.countDown();
            }, 500, TimeUnit.MILLISECONDS);
            for (int i = 0; i < 10; i++) {
                exec.schedule(() -> {
                    order.add("batch100");
                    done.countDown();
                }, 100, TimeUnit.MILLISECONDS);
            }
            exec.schedule(() -> {
                order.add("early");
                done.countDown();
            }, 20, TimeUnit.MILLISECONDS);

            // Total virtual time should be ~500ms (not 500 + 10*100 + 20 = 1520ms)
            assertTrue(done.await(1000, TimeUnit.MILLISECONDS));
            assertTrue(sched.nanoTime() - 1_000_000_000L < 700_000_000L);
            assertEquals("early", order.get(0));
            assertEquals("late", order.get(order.size() - 1));
            exec.shutdownNow();
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            assertEquals("pass", res.status);
        }
    }

    @Test
    void atomicReadSpinLoopExitsWithoutLivelock(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("spin-exit");
        cfg.seed = 0L;
        cfg.strategy = RewindScheduler.Strategy.PCT;
        cfg.depth = 3;
        cfg.maxSteps = 5000L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            AtomicInteger sync = new AtomicInteger(2);
            RewindThread t1 = new RewindThread(() -> {
                RewindHooks.onAtomicAccess("java/util/concurrent/atomic/AtomicInteger", "decrementAndGet", "ShimsAndRunnerTest.java", 300);
                if (sync.decrementAndGet() != 0) {
                    while (true) {
                        RewindHooks.onStep("ShimsAndRunnerTest", "ShimsAndRunnerTest.java", 301, "line");
                        RewindHooks.onAtomicAccess("java/util/concurrent/atomic/AtomicInteger", "get", "ShimsAndRunnerTest.java", 301);
                        if (sync.get() == 0) break;
                    }
                }
            });
            t1.start();
            RewindHooks.onAtomicAccess("java/util/concurrent/atomic/AtomicInteger", "decrementAndGet", "ShimsAndRunnerTest.java", 306);
            if (sync.decrementAndGet() != 0) {
                while (true) {
                    RewindHooks.onStep("ShimsAndRunnerTest", "ShimsAndRunnerTest.java", 307, "line");
                    RewindHooks.onAtomicAccess("java/util/concurrent/atomic/AtomicInteger", "get", "ShimsAndRunnerTest.java", 307);
                    if (sync.get() == 0) break;
                }
            }
            RewindHooks.threadJoin(t1, "ShimsAndRunnerTest.java", 310);
            assertEquals(0, sync.get());
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            assertEquals("pass", res.status);
        }
    }
}
