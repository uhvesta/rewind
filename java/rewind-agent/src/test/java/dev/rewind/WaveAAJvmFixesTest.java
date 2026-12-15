package dev.rewind;

import dev.rewind.agent.BytecodeCache;
import dev.rewind.agent.ClassSummaryIndex;
import dev.rewind.rt.EventLog;
import dev.rewind.rt.EventLog.CanonicalEvent;
import dev.rewind.rt.RewindAqsHooks;
import dev.rewind.rt.RewindArrayBlockingQueue;
import dev.rewind.rt.RewindCompletableFuture;
import dev.rewind.rt.RewindCountDownLatch;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindInstrumentationCoverage;
import dev.rewind.rt.RewindScheduledThreadPoolExecutor;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindSemaphore;
import dev.rewind.rt.RewindStaticUndoLog;
import dev.rewind.rt.RewindSynchronousQueue;
import dev.rewind.rt.RewindThread;
import dev.rewind.rt.RewindThreadPoolExecutor;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;

import java.io.Closeable;
import java.io.IOException;
import java.lang.reflect.Method;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.nio.ByteBuffer;
import java.nio.channels.ServerSocketChannel;
import java.nio.channels.SocketChannel;
import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Collection;
import java.util.Collections;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.Callable;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.Future;
import java.util.concurrent.RejectedExecutionException;
import java.util.concurrent.ScheduledFuture;
import java.util.concurrent.ThreadPoolExecutor;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;
import java.util.concurrent.locks.AbstractQueuedSynchronizer;

import static org.junit.jupiter.api.Assertions.*;

@Timeout(90)
public class WaveAAJvmFixesTest {

    private static final String[] PROPS = {
            "rewind.bytecodeCacheDir", "rewind.bytecodeCache", "rewind.jarCacheDir",
            "rewind.granularity", "rewind.staleReads", "rewind.lineSteps", "rewind.staticUndoLog",
            "rewind.classSummaryFile", "rewind.targetBciSet", "rewind.teardownJoinMs"
    };

    private final Map<String, String> savedProps = new HashMap<>();

    @FunctionalInterface
    private interface SessionBody {
        void run(RewindScheduler sched) throws Throwable;
    }

    @FunctionalInterface
    private interface ThrowingRunnable {
        void run() throws Throwable;
    }

    private static RewindThread spawn(String name, ThrowingRunnable body) {
        RewindThread t = new RewindThread(() -> {
            try {
                body.run();
            } catch (RuntimeException | Error e) {
                throw e;
            } catch (Throwable t1) {
                throw new RuntimeException(t1);
            }
        }, name);
        t.start();
        return t;
    }

    /**
     * Thread subclass whose equals/hashCode equate all instances of the same class,
     * used to verify identity-based waiter handling in AQS hooks and fair semaphores.
     */
    private static final class EqualThread extends RewindThread {
        EqualThread(String name, ThrowingRunnable body) {
            super(() -> {
                try {
                    body.run();
                } catch (RuntimeException | Error e) {
                    throw e;
                } catch (Throwable t) {
                    throw new RuntimeException(t);
                }
            }, name);
        }

        @Override
        public boolean equals(Object obj) {
            return obj instanceof EqualThread;
        }

        @Override
        public int hashCode() {
            return 0x5A5A;
        }
    }

    private static EqualThread spawnEqual(String name, ThrowingRunnable body) {
        EqualThread t = new EqualThread(name, body);
        t.start();
        return t;
    }

    @BeforeEach
    void saveState() {
        for (String p : PROPS) {
            savedProps.put(p, System.getProperty(p));
            System.clearProperty(p);
        }
        Thread.interrupted();
        resetState();
    }

    @AfterEach
    void restoreState() {
        Thread.interrupted();
        for (String p : PROPS) {
            restoreProp(p, savedProps.get(p));
        }
        resetState();
    }

    private static void resetState() {
        RewindStaticUndoLog.resetForTest();
        RewindHooks.resetInvalidatedFieldsForTest();
        RewindInstrumentationCoverage.resetForTest();
        ClassSummaryIndex.resetCacheForTest();
        BytecodeCache.resetForTests();
        try {
            Method resetVh = Class.forName("dev.rewind.rt.RewindVarHandles")
                    .getDeclaredMethod("resetForTest");
            resetVh.setAccessible(true);
            resetVh.invoke(null);
        } catch (Exception e) {
            throw new AssertionError(e);
        }
    }

    private static void restoreProp(String key, String prev) {
        if (prev == null) {
            System.clearProperty(key);
        } else {
            System.setProperty(key, prev);
        }
    }

    private static RewindScheduler.SessionConfig baseConfig(Path runDir, long seed) {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = seed;
        cfg.maxSteps = 200_000L;
        return cfg;
    }

    private static RewindScheduler.SessionResult runSession(
            RewindScheduler.SessionConfig cfg,
            SessionBody body
    ) throws Throwable {
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            body.run(sched);
        } catch (Throwable t) {
            err = t;
        }
        return sched.endSession(err);
    }

    private static List<CanonicalEvent> readEvents(Path runDir) throws IOException {
        return EventLog.readAll(runDir.resolve("events.jsonl"));
    }

    private static boolean hasDataRaceOn(List<CanonicalEvent> events, String fieldFragment) {
        for (CanonicalEvent ev : events) {
            if ("diag.data_race".equals(ev.op)
                    && ev.res != null
                    && ev.res.contains(fieldFragment)) {
                return true;
            }
        }
        return false;
    }

    private static String describe(RewindScheduler.SessionResult res) {
        if (res.failure == null) {
            return res.status;
        }
        return res.status + ": " + res.failure.kind + " - " + res.failure.message;
    }

    private static void closeQuietly(Closeable c) {
        if (c != null) {
            try {
                c.close();
            } catch (IOException ignored) {
            }
        }
    }

    private static boolean containsIdentity(Collection<?> c, Object target) {
        for (Object item : c) {
            if (item == target) {
                return true;
            }
        }
        return false;
    }

    // -------------------------------------------------------------------------
    // 1. AA-JVM-01: One-shot RewindScheduledFuture executes at most once
    // -------------------------------------------------------------------------

    @Test
    void scheduledOneShotFutureNeverExecutesTwiceOnConcurrentRun(@TempDir Path dir) throws Throwable {
        for (long seed = 1L; seed <= 4L; seed++) {
            final long runSeed = seed;
            RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("aa01-s" + seed), seed), sched -> {
                RewindScheduledThreadPoolExecutor exec = new RewindScheduledThreadPoolExecutor(2);
                try {
                    // (a) schedule(Callable, delay, unit) invoked concurrently via Runnable.run()
                    AtomicInteger callCount = new AtomicInteger(0);
                    RewindCountDownLatch entered = new RewindCountDownLatch(1);
                    RewindCountDownLatch release = new RewindCountDownLatch(1);

                    ScheduledFuture<String> sf = exec.schedule(() -> {
                        callCount.incrementAndGet();
                        entered.countDown();
                        assertTrue(release.await(5L, TimeUnit.SECONDS));
                        return "one-shot-ok";
                    }, 0L, TimeUnit.NANOSECONDS);

                    assertTrue(entered.await(5L, TimeUnit.SECONDS));

                    AtomicBoolean secondRunReturned = new AtomicBoolean(false);
                    RewindThread racer = spawn("aa01-racer-" + runSeed, () -> {
                        ((Runnable) sf).run();
                        secondRunReturned.set(true);
                    });

                    // Let the racer run while the first execution is still mid-flight (state == NEW).
                    for (int i = 0; i < 8; i++) {
                        RewindHooks.threadYield("AA01.java", 1);
                    }
                    assertEquals(1, callCount.get(), "Concurrent run() must not execute one-shot Callable twice");
                    assertTrue(secondRunReturned.get(), "Second run() must return immediately without executing");

                    release.countDown();
                    RewindHooks.threadJoin(racer, "AA01.java", 2);
                    assertEquals("one-shot-ok", RewindHooks.futureGet(sf, "AA01.java", 3));
                    assertEquals(1, callCount.get());

                    // (b) submit(Callable) where the same RunnableScheduledFuture is also submitted to exec.execute()
                    AtomicInteger submitCount = new AtomicInteger(0);
                    RewindCountDownLatch submitEntered = new RewindCountDownLatch(1);
                    RewindCountDownLatch submitRelease = new RewindCountDownLatch(1);

                    Future<Integer> subFut = exec.submit((Callable<Integer>) () -> {
                        submitCount.incrementAndGet();
                        submitEntered.countDown();
                        assertTrue(submitRelease.await(5L, TimeUnit.SECONDS));
                        return 77;
                    });
                    assertTrue(submitEntered.await(5L, TimeUnit.SECONDS));
                    exec.execute((Runnable) subFut);
                    for (int i = 0; i < 8; i++) {
                        RewindHooks.threadYield("AA01.java", 4);
                    }
                    assertEquals(1, submitCount.get(), "Re-enqueued one-shot future must not execute twice");
                    submitRelease.countDown();
                    assertEquals(77, RewindHooks.futureGet(subFut, "AA01.java", 5));
                    assertEquals(1, submitCount.get());
                } finally {
                    exec.shutdown();
                    assertTrue(exec.awaitTermination(5L, TimeUnit.SECONDS));
                }
            });
            assertEquals("pass", res.status, () -> "seed " + runSeed + ": " + describe(res));
        }

        // Native (non-scheduler) check as well
        RewindScheduledThreadPoolExecutor nativeExec = new RewindScheduledThreadPoolExecutor(2);
        try {
            AtomicInteger nativeCalls = new AtomicInteger(0);
            CountDownLatch nativeEntered = new CountDownLatch(1);
            CountDownLatch nativeRelease = new CountDownLatch(1);
            ScheduledFuture<String> sf = nativeExec.schedule(() -> {
                nativeCalls.incrementAndGet();
                nativeEntered.countDown();
                assertTrue(nativeRelease.await(5L, TimeUnit.SECONDS));
                return "native-ok";
            }, 0L, TimeUnit.NANOSECONDS);
            assertTrue(nativeEntered.await(5L, TimeUnit.SECONDS));
            Thread racer = new Thread(() -> ((Runnable) sf).run(), "aa01-native-racer");
            racer.start();
            racer.join(5_000L);
            assertEquals(1, nativeCalls.get());
            nativeRelease.countDown();
            assertEquals("native-ok", sf.get(5L, TimeUnit.SECONDS));
            assertEquals(1, nativeCalls.get());
        } finally {
            nativeExec.shutdown();
            assertTrue(nativeExec.awaitTermination(5L, TimeUnit.SECONDS));
        }
    }

    // -------------------------------------------------------------------------
    // 2. AA-JVM-02: Rejected or dropped submissions must not suppress data races
    // -------------------------------------------------------------------------

    @Test
    void rejectedAndDuplicateTaskSubmissionsDoNotInventHappensBefore(@TempDir Path dir) throws Throwable {
        // (a) Rejected duplicate submission via DiscardPolicy must NOT merge rejecter's clock into queued task
        {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("aa02-discard"), 201L);
            cfg.detectRaces = true;
            Object marker = new Object();

            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                RewindThreadPoolExecutor exec = new RewindThreadPoolExecutor(
                        1, 1, 0L, TimeUnit.MILLISECONDS,
                        new RewindArrayBlockingQueue<>(1),
                        new ThreadPoolExecutor.DiscardPolicy());
                try {
                    RewindCountDownLatch blockerEntered = new RewindCountDownLatch(1);
                    RewindCountDownLatch blockerRelease = new RewindCountDownLatch(1);
                    exec.execute(() -> {
                        blockerEntered.countDown();
                        try {
                            assertTrue(blockerRelease.await(5L, TimeUnit.SECONDS));
                        } catch (InterruptedException e) {
                            throw new RuntimeException(e);
                        }
                    });
                    assertTrue(blockerEntered.await(5L, TimeUnit.SECONDS));

                    AtomicBoolean taskRan = new AtomicBoolean(false);
                    Runnable sharedTask = () -> {
                        RewindHooks.onFieldAccess(marker, "WaveAA$Box", "rejectedField", false, false, "AA02.java", 20);
                        taskRan.setOpaque(true);
                    };

                    // Queue fills to capacity 1 with main's submission.
                    exec.execute(sharedTask);

                    // Second thread writes rejectedField and attempts to submit the SAME sharedTask -> REJECTED.
                    AtomicBoolean rejectorDone = new AtomicBoolean(false);
                    RewindThread rejector = spawn("aa02-rejector", () -> {
                        RewindHooks.onFieldAccess(marker, "WaveAA$Box", "rejectedField", true, false, "AA02.java", 10);
                        exec.execute(sharedTask);
                        rejectorDone.setOpaque(true);
                    });

                    while (!rejectorDone.getOpaque()) {
                        RewindHooks.threadYield("AA02.java", 1);
                    }
                    // No HB edge from rejector to blockerRelease or worker!
                    blockerRelease.countDown();
                    while (!taskRan.getOpaque()) {
                        RewindHooks.threadYield("AA02.java", 2);
                    }
                    RewindHooks.threadJoin(rejector, "AA02.java", 3);
                } finally {
                    exec.shutdown();
                    assertTrue(exec.awaitTermination(5L, TimeUnit.SECONDS));
                }
            });
            assertEquals("pass", res.status, describe(res));
            assertTrue(hasDataRaceOn(readEvents(cfg.runDir), "WaveAA$Box#rejectedField"),
                    "Rejected submission of same Runnable must NOT publish submitter clock onto accepted copy");
        }

        // (b) Rejected duplicate submission via AbortPolicy + SynchronousQueue
        {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("aa02-abort-sync"), 202L);
            cfg.detectRaces = true;
            Object marker = new Object();

            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                RewindThreadPoolExecutor exec = new RewindThreadPoolExecutor(
                        1, 1, 0L, TimeUnit.MILLISECONDS,
                        new RewindSynchronousQueue<>(),
                        new ThreadPoolExecutor.AbortPolicy());
                try {
                    RewindCountDownLatch workerIdle = new RewindCountDownLatch(1);
                    exec.execute(workerIdle::countDown);
                    assertTrue(workerIdle.await(5L, TimeUnit.SECONDS));
                    RewindHooks.threadSleep(5L, "AA02.java", 30);

                    RewindCountDownLatch firstEntered = new RewindCountDownLatch(1);
                    RewindCountDownLatch firstRelease = new RewindCountDownLatch(1);
                    AtomicBoolean firstFinished = new AtomicBoolean(false);
                    Runnable sharedTask = new Runnable() {
                        @Override
                        public void run() {
                            firstEntered.countDown();
                            try {
                                assertTrue(firstRelease.await(5L, TimeUnit.SECONDS));
                            } catch (InterruptedException e) {
                                throw new RuntimeException(e);
                            }
                            RewindHooks.onFieldAccess(marker, "WaveAA$Box", "abortField", false, false, "AA02.java", 40);
                            firstFinished.setOpaque(true);
                        }
                    };

                    // Claim the single idle worker.
                    exec.execute(sharedTask);
                    assertTrue(firstEntered.await(5L, TimeUnit.SECONDS));

                    AtomicBoolean rejectedCaught = new AtomicBoolean(false);
                    RewindThread rejector = spawn("aa02-sync-rejector", () -> {
                        RewindHooks.onFieldAccess(marker, "WaveAA$Box", "abortField", true, false, "AA02.java", 35);
                        try {
                            exec.execute(sharedTask);
                            fail("Expected RejectedExecutionException");
                        } catch (RejectedExecutionException expected) {
                            rejectedCaught.setOpaque(true);
                        }
                    });
                    while (!rejectedCaught.getOpaque()) {
                        RewindHooks.threadYield("AA02.java", 36);
                    }
                    firstRelease.countDown();
                    while (!firstFinished.getOpaque()) {
                        RewindHooks.threadYield("AA02.java", 37);
                    }
                    RewindHooks.threadJoin(rejector, "AA02.java", 38);
                } finally {
                    exec.shutdown();
                    assertTrue(exec.awaitTermination(5L, TimeUnit.SECONDS));
                }
            });
            assertEquals("pass", res.status, describe(res));
            assertTrue(hasDataRaceOn(readEvents(cfg.runDir), "WaveAA$Box#abortField"),
                    "Rejected SynchronousQueue submission must NOT invent HB");
        }

        // (c) Two accepted copies of the same Runnable: copy 1 must NOT acquire copy 2's later submitter clock
        {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("aa02-two-copies"), 203L);
            cfg.detectRaces = true;
            Object marker = new Object();

            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                RewindThreadPoolExecutor exec = new RewindThreadPoolExecutor(
                        1, 1, 0L, TimeUnit.MILLISECONDS,
                        new RewindArrayBlockingQueue<>(4));
                try {
                    RewindCountDownLatch blockerEntered = new RewindCountDownLatch(1);
                    RewindCountDownLatch blockerRelease = new RewindCountDownLatch(1);
                    exec.execute(() -> {
                        blockerEntered.countDown();
                        try {
                            assertTrue(blockerRelease.await(5L, TimeUnit.SECONDS));
                        } catch (InterruptedException e) {
                            throw new RuntimeException(e);
                        }
                    });
                    assertTrue(blockerEntered.await(5L, TimeUnit.SECONDS));

                    AtomicInteger runs = new AtomicInteger(0);
                    Runnable sharedTask = () -> {
                        if (runs.incrementAndGet() == 1) {
                            RewindHooks.onFieldAccess(marker, "WaveAA$Box", "dupCopyField", false, false, "AA02.java", 60);
                        }
                    };

                    // Main submits copy 1.
                    exec.execute(sharedTask);

                    // Second thread writes dupCopyField and submits copy 2.
                    AtomicBoolean secondQueued = new AtomicBoolean(false);
                    RewindThread secondSubmitter = spawn("aa02-second", () -> {
                        RewindHooks.onFieldAccess(marker, "WaveAA$Box", "dupCopyField", true, false, "AA02.java", 50);
                        exec.execute(sharedTask);
                        secondQueued.setOpaque(true);
                    });
                    while (!secondQueued.getOpaque()) {
                        RewindHooks.threadYield("AA02.java", 51);
                    }

                    blockerRelease.countDown();
                    while (runs.get() < 1) {
                        RewindHooks.threadYield("AA02.java", 52);
                    }
                    RewindHooks.threadJoin(secondSubmitter, "AA02.java", 53);
                } finally {
                    exec.shutdown();
                    assertTrue(exec.awaitTermination(5L, TimeUnit.SECONDS));
                }
            });
            assertEquals("pass", res.status, describe(res));
            assertTrue(hasDataRaceOn(readEvents(cfg.runDir), "WaveAA$Box#dupCopyField"),
                    "Copy 1 must NOT acquire copy 2's submitter clock via ElementHb");
        }

        // (d) Removing copy 1 via exec.remove(sharedTask) must drop copy 1's clock so copy 2 does not inherit it
        {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("aa02-remove-copy1"), 204L);
            cfg.detectRaces = true;
            Object marker = new Object();

            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                RewindThreadPoolExecutor exec = new RewindThreadPoolExecutor(
                        1, 1, 0L, TimeUnit.MILLISECONDS,
                        new RewindArrayBlockingQueue<>(4));
                try {
                    RewindCountDownLatch blockerEntered = new RewindCountDownLatch(1);
                    RewindCountDownLatch blockerRelease = new RewindCountDownLatch(1);
                    exec.execute(() -> {
                        blockerEntered.countDown();
                        try {
                            assertTrue(blockerRelease.await(5L, TimeUnit.SECONDS));
                        } catch (InterruptedException e) {
                            throw new RuntimeException(e);
                        }
                    });
                    assertTrue(blockerEntered.await(5L, TimeUnit.SECONDS));

                    AtomicBoolean ran = new AtomicBoolean(false);
                    Runnable sharedTask = () -> {
                        RewindHooks.onFieldAccess(marker, "WaveAA$Box", "removedCopyField", false, false, "AA02.java", 80);
                        ran.setOpaque(true);
                    };

                    AtomicBoolean firstQueued = new AtomicBoolean(false);
                    RewindThread firstSubmitter = spawn("aa02-rem-first", () -> {
                        RewindHooks.onFieldAccess(marker, "WaveAA$Box", "removedCopyField", true, false, "AA02.java", 70);
                        exec.execute(sharedTask);
                        firstQueued.setOpaque(true);
                    });

                    AtomicBoolean secondQueued = new AtomicBoolean(false);
                    RewindThread secondSubmitter = spawn("aa02-rem-second", () -> {
                        while (!firstQueued.getOpaque()) {
                            RewindHooks.threadYield("AA02.java", 71);
                        }
                        exec.execute(sharedTask);
                        secondQueued.setOpaque(true);
                    });

                    AtomicBoolean removedDone = new AtomicBoolean(false);
                    RewindThread remover = spawn("aa02-remover", () -> {
                        while (!secondQueued.getOpaque()) {
                            RewindHooks.threadYield("AA02.java", 72);
                        }
                        assertTrue(exec.remove(sharedTask));
                        removedDone.setOpaque(true);
                    });

                    while (!removedDone.getOpaque()) {
                        RewindHooks.threadYield("AA02.java", 73);
                    }

                    blockerRelease.countDown();
                    while (!ran.getOpaque()) {
                        RewindHooks.threadYield("AA02.java", 74);
                    }
                    RewindHooks.threadJoin(firstSubmitter, "AA02.java", 75);
                    RewindHooks.threadJoin(secondSubmitter, "AA02.java", 76);
                    RewindHooks.threadJoin(remover, "AA02.java", 77);
                } finally {
                    exec.shutdown();
                    assertTrue(exec.awaitTermination(5L, TimeUnit.SECONDS));
                }
            });
            assertEquals("pass", res.status, describe(res));
            assertTrue(hasDataRaceOn(readEvents(cfg.runDir), "WaveAA$Box#removedCopyField"),
                    "Removing copy 1 must drop copy 1's clock so copy 2 does not suppress the data race");
        }
    }

    // -------------------------------------------------------------------------
    // 3. AA-JVM-03: Reentrant obtrudeValue/obtrudeException preserves HB clock
    // -------------------------------------------------------------------------

    @Test
    void reentrantObtrusionDuringCompletePreservesCompletionHb(@TempDir Path dir) throws Throwable {
        // (a) Cross-thread obtrudeValue while complete() is inside synchronous callback dispatch
        for (long seed = 1L; seed <= 3L; seed++) {
            final long runSeed = seed;
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("aa03-cross-s" + seed), seed);
            cfg.detectRaces = true;
            Object marker = new Object();

            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                RewindCompletableFuture<String> cf = new RewindCompletableFuture<>();
                AtomicBoolean cbEntered = new AtomicBoolean(false);
                AtomicBoolean obtruderDone = new AtomicBoolean(false);

                cf.whenComplete((v, ex) -> {
                    cbEntered.setOpaque(true);
                    while (!obtruderDone.getOpaque()) {
                        RewindHooks.threadYield("AA03.java", 1);
                    }
                });

                RewindThread obtruder = spawn("aa03-obtruder-" + runSeed, () -> {
                    while (!cbEntered.getOpaque()) {
                        RewindHooks.threadYield("AA03.java", 2);
                    }
                    RewindHooks.onFieldAccess(marker, "WaveAA$Box", "obtrudeCross", true, false, "AA03.java", 10);
                    cf.obtrudeValue("obtruded-" + runSeed);
                    obtruderDone.setOpaque(true);
                });

                AtomicReference<String> readerGot = new AtomicReference<>();
                RewindThread reader = spawn("aa03-reader-" + runSeed, () -> {
                    while (!obtruderDone.getOpaque()) {
                        RewindHooks.threadYield("AA03.java", 3);
                    }
                    readerGot.set(cf.join());
                    RewindHooks.onFieldAccess(marker, "WaveAA$Box", "obtrudeCross", false, false, "AA03.java", 20);
                });

                assertTrue(cf.complete("initial"));
                RewindHooks.threadJoin(obtruder, "AA03.java", 4);
                RewindHooks.threadJoin(reader, "AA03.java", 5);
                assertEquals("obtruded-" + runSeed, readerGot.get());
                assertEquals("obtruded-" + runSeed, cf.get());
            });
            assertEquals("pass", res.status, () -> "seed " + runSeed + ": " + describe(res));
            assertFalse(hasDataRaceOn(readEvents(cfg.runDir), "WaveAA$Box#obtrudeCross"),
                    "seed " + runSeed + ": post-complete() must not clobber reentrant obtrudeValue() HB clock");
        }

        // (b) Same-thread reentrant obtrudeValue inside whenComplete after joining helper thread
        {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("aa03-same-thread"), 302L);
            cfg.detectRaces = true;
            Object marker = new Object();

            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                RewindCompletableFuture<String> cf = new RewindCompletableFuture<>();
                RewindThread helper = spawn("aa03-helper", () ->
                        RewindHooks.onFieldAccess(marker, "WaveAA$Box", "obtrudeSameThread", true, false, "AA03.java", 30));

                AtomicBoolean obtruded = new AtomicBoolean(false);
                cf.whenComplete((v, ex) -> {
                    try {
                        RewindHooks.threadJoin(helper, "AA03.java", 31);
                    } catch (InterruptedException e) {
                        throw new RuntimeException(e);
                    }
                    cf.obtrudeValue("from-callback");
                    obtruded.setOpaque(true);
                });

                AtomicReference<String> readerGot = new AtomicReference<>();
                RewindThread reader = spawn("aa03-same-reader", () -> {
                    while (!obtruded.getOpaque()) {
                        RewindHooks.threadYield("AA03.java", 32);
                    }
                    readerGot.set(cf.getNow("absent"));
                    RewindHooks.onFieldAccess(marker, "WaveAA$Box", "obtrudeSameThread", false, false, "AA03.java", 40);
                });

                assertTrue(cf.complete("initial"));
                RewindHooks.threadJoin(reader, "AA03.java", 33);
                assertEquals("from-callback", readerGot.get());
            });
            assertEquals("pass", res.status, describe(res));
            assertFalse(hasDataRaceOn(readEvents(cfg.runDir), "WaveAA$Box#obtrudeSameThread"),
                    "Same-thread reentrant obtrudeValue() must preserve helper's joined HB clock");
        }

        // (c) Reentrant obtrudeValue / obtrudeException during completeExceptionally()
        {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("aa03-ex"), 303L);
            cfg.detectRaces = true;
            Object marker = new Object();

            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                // 1) completeExceptionally superseded by reentrant obtrudeValue
                RewindCompletableFuture<String> cf1 = new RewindCompletableFuture<>();
                AtomicBoolean cb1Entered = new AtomicBoolean(false);
                AtomicBoolean ob1Done = new AtomicBoolean(false);
                cf1.whenComplete((v, ex) -> {
                    cb1Entered.setOpaque(true);
                    while (!ob1Done.getOpaque()) {
                        RewindHooks.threadYield("AA03.java", 50);
                    }
                });
                RewindThread ob1 = spawn("aa03-ob1", () -> {
                    while (!cb1Entered.getOpaque()) {
                        RewindHooks.threadYield("AA03.java", 51);
                    }
                    RewindHooks.onFieldAccess(marker, "WaveAA$Box", "obtrudeExToVal", true, false, "AA03.java", 52);
                    cf1.obtrudeValue("recovered");
                    ob1Done.setOpaque(true);
                });
                AtomicReference<String> got1 = new AtomicReference<>();
                RewindThread r1 = spawn("aa03-r1", () -> {
                    while (!ob1Done.getOpaque()) {
                        RewindHooks.threadYield("AA03.java", 53);
                    }
                    got1.set(cf1.join());
                    RewindHooks.onFieldAccess(marker, "WaveAA$Box", "obtrudeExToVal", false, false, "AA03.java", 54);
                });
                assertTrue(cf1.completeExceptionally(new IllegalStateException("initial-err")));
                RewindHooks.threadJoin(ob1, "AA03.java", 55);
                RewindHooks.threadJoin(r1, "AA03.java", 56);
                assertEquals("recovered", got1.get());
                assertFalse(cf1.isCompletedExceptionally());

                // 2) completeExceptionally superseded by reentrant obtrudeException
                RewindCompletableFuture<String> cf2 = new RewindCompletableFuture<>();
                AtomicBoolean cb2Entered = new AtomicBoolean(false);
                AtomicBoolean ob2Done = new AtomicBoolean(false);
                cf2.whenComplete((v, ex) -> {
                    cb2Entered.setOpaque(true);
                    while (!ob2Done.getOpaque()) {
                        RewindHooks.threadYield("AA03.java", 60);
                    }
                });
                RewindThread ob2 = spawn("aa03-ob2", () -> {
                    while (!cb2Entered.getOpaque()) {
                        RewindHooks.threadYield("AA03.java", 61);
                    }
                    RewindHooks.onFieldAccess(marker, "WaveAA$Box", "obtrudeExToEx", true, false, "AA03.java", 62);
                    cf2.obtrudeException(new IllegalArgumentException("obtruded-err"));
                    ob2Done.setOpaque(true);
                });
                AtomicReference<Throwable> got2 = new AtomicReference<>();
                RewindThread r2 = spawn("aa03-r2", () -> {
                    while (!ob2Done.getOpaque()) {
                        RewindHooks.threadYield("AA03.java", 63);
                    }
                    try {
                        cf2.get();
                        fail("Expected ExecutionException");
                    } catch (ExecutionException ee) {
                        got2.set(ee.getCause());
                    } catch (InterruptedException ie) {
                        throw new RuntimeException(ie);
                    }
                    RewindHooks.onFieldAccess(marker, "WaveAA$Box", "obtrudeExToEx", false, false, "AA03.java", 64);
                });
                assertTrue(cf2.completeExceptionally(new IllegalStateException("initial-err-2")));
                RewindHooks.threadJoin(ob2, "AA03.java", 65);
                RewindHooks.threadJoin(r2, "AA03.java", 66);
                assertInstanceOf(IllegalArgumentException.class, got2.get());
                assertEquals("obtruded-err", got2.get().getMessage());
            });
            assertEquals("pass", res.status, describe(res));
            List<CanonicalEvent> events = readEvents(cfg.runDir);
            assertFalse(hasDataRaceOn(events, "WaveAA$Box#obtrudeExToVal"),
                    "completeExceptionally() must not clobber reentrant obtrudeValue() HB clock");
            assertFalse(hasDataRaceOn(events, "WaveAA$Box#obtrudeExToEx"),
                    "completeExceptionally() must not clobber reentrant obtrudeException() HB clock");
        }
    }

    // -------------------------------------------------------------------------
    // 4. AA-JVM-04: Empty-buffer SocketChannel read while another read is active
    // -------------------------------------------------------------------------

    @Test
    void emptyBufferSocketChannelReadWhileActiveReaderBlocksDoesNotDeadlock(@TempDir Path dir) throws Throwable {
        for (long seed = 1L; seed <= 4L; seed++) {
            final long runSeed = seed;
            final boolean scattering = (seed % 2L == 0L);
            List<Closeable> cleanup = Collections.synchronizedList(new ArrayList<>());
            ServerSocketChannel rawServer = ServerSocketChannel.open();
            cleanup.add(rawServer);
            rawServer.bind(new InetSocketAddress(InetAddress.getLoopbackAddress(), 0));
            InetSocketAddress addr = (InetSocketAddress) rawServer.getLocalAddress();

            AtomicReference<SocketChannel> acceptedRef = new AtomicReference<>();
            Thread acceptThread = new Thread(() -> {
                try {
                    SocketChannel conn = rawServer.accept();
                    cleanup.add(conn);
                    acceptedRef.set(conn);
                } catch (IOException ignored) {
                }
            }, "aa04-accept-" + seed);
            acceptThread.setDaemon(true);
            acceptThread.start();

            long wallStartNs = System.nanoTime();
            try {
                RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("aa04-s" + seed), seed), sched -> {
                    SocketChannel client = SocketChannel.open();
                    cleanup.add(client);
                    RewindHooks.socketChannelConnect(client, addr, "AA04.java", 1);
                    while (acceptedRef.get() == null) {
                        Thread.onSpinWait();
                    }
                    SocketChannel peer = acceptedRef.get();

                    AtomicBoolean readerEntered = new AtomicBoolean(false);
                    AtomicReference<String> readText = new AtomicReference<>();
                    RewindThread activeReader = spawn("aa04-active-reader-" + runSeed, () -> {
                        readerEntered.set(true);
                        ByteBuffer dst = ByteBuffer.allocate(4);
                        int total = 0;
                        while (dst.hasRemaining()) {
                            int n = RewindHooks.socketChannelRead(client, dst, "AA04.java", 2);
                            if (n < 0) {
                                break;
                            }
                            total += n;
                        }
                        readText.set(new String(dst.array(), 0, total, StandardCharsets.UTF_8));
                    });

                    while (!readerEntered.get()) {
                        RewindHooks.threadYield("AA04.java", 3);
                    }
                    // Let activeReader enter untrackedChannelRead -> ch.read(dst) holding readLock.
                    for (int i = 0; i < 4; i++) {
                        RewindHooks.threadYield("AA04.java", 4);
                    }

                    AtomicBoolean emptyReadStarted = new AtomicBoolean(false);
                    AtomicBoolean emptyReadDone = new AtomicBoolean(false);
                    RewindThread emptyReader = spawn("aa04-empty-reader-" + runSeed, () -> {
                        emptyReadStarted.set(true);
                        if (runSeed == 3L) {
                            try {
                                RewindHooks.socketChannelRead(
                                        client, ByteBuffer.allocate(4).asReadOnlyBuffer(), "AA04.java", 5);
                                fail("Expected IllegalArgumentException for read-only buffer");
                            } catch (IllegalArgumentException expected) {
                                // Expected once activeReader releases readLock.
                            }
                        } else if (scattering) {
                            ByteBuffer[] bufs = new ByteBuffer[]{ByteBuffer.allocate(0), ByteBuffer.allocate(0)};
                            long n = RewindHooks.socketChannelRead(client, bufs, 0, bufs.length, "AA04.java", 5);
                            assertEquals(0L, n);
                        } else {
                            int n = RewindHooks.socketChannelRead(client, ByteBuffer.allocate(0), "AA04.java", 6);
                            assertEquals(0, n);
                        }
                        emptyReadDone.set(true);
                    });

                    while (!emptyReadStarted.get()) {
                        RewindHooks.threadYield("AA04.java", 7);
                    }
                    // Give emptyReader a turn to block on SocketChannelImpl.readLock while activeReader holds it.
                    for (int i = 0; i < 4; i++) {
                        RewindHooks.threadYield("AA04.java", 8);
                    }

                    // Third managed thread feeds bytes on the peer socket: must STILL get scheduler turns!
                    RewindThread writer = spawn("aa04-writer-" + runSeed, () -> {
                        RewindHooks.threadSleep(10L, "AA04.java", 9);
                        ByteBuffer payload = ByteBuffer.wrap("pong".getBytes(StandardCharsets.UTF_8));
                        while (payload.hasRemaining()) {
                            peer.write(payload);
                        }
                    });

                    RewindHooks.threadJoin(writer, "AA04.java", 10);
                    RewindHooks.threadJoin(activeReader, "AA04.java", 11);
                    RewindHooks.threadJoin(emptyReader, "AA04.java", 12);
                    assertEquals("pong", readText.get());
                    assertTrue(emptyReadDone.get());
                });
                long wallMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - wallStartNs);
                assertEquals("pass", res.status, () -> "seed " + runSeed + ": " + describe(res));
                assertTrue(wallMs < 5_000L, "Empty-buffer socket read stalled for " + wallMs + "ms");
            } finally {
                for (int i = cleanup.size() - 1; i >= 0; i--) {
                    closeQuietly(cleanup.get(i));
                }
                acceptThread.join(2_000L);
            }
        }
    }

    // -------------------------------------------------------------------------
    // 5. AA-JVM-05: AQS waiter unregister/predecessor check uses thread identity
    // -------------------------------------------------------------------------

    private static final class FairAqsMutex extends AbstractQueuedSynchronizer {
        @Override
        protected boolean tryAcquire(int acquires) {
            if (!hasQueuedPredecessors() && compareAndSetState(0, acquires)) {
                setExclusiveOwnerThread(Thread.currentThread());
                return true;
            }
            return false;
        }

        @Override
        protected boolean tryRelease(int releases) {
            if (Thread.currentThread() != getExclusiveOwnerThread()) {
                throw new IllegalMonitorStateException();
            }
            setExclusiveOwnerThread(null);
            setState(0);
            return true;
        }
    }

    @Test
    void aqsWaiterCancellationUsesIdentityNotEquals(@TempDir Path dir) throws Throwable {
        for (long seed = 1L; seed <= 6L; seed++) {
            final long runSeed = seed;
            RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("aa05-s" + seed), seed), sched -> {
                FairAqsMutex mutex = new FairAqsMutex();
                RewindAqsHooks.acquire(mutex, 1, "AA05.java", 1);

                AtomicBoolean w1Acquired = new AtomicBoolean(false);
                EqualThread w1 = spawnEqual("aa05-w1-" + runSeed, () -> {
                    RewindAqsHooks.acquireInterruptibly(mutex, 1, "AA05.java", 2);
                    w1Acquired.set(true);
                    RewindAqsHooks.release(mutex, 1, "AA05.java", 3);
                });
                while (RewindAqsHooks.getQueueLength(mutex) < 1) {
                    RewindHooks.threadYield("AA05.java", 4);
                }

                AtomicBoolean w2TimedOut = new AtomicBoolean(false);
                EqualThread w2 = spawnEqual("aa05-w2-" + runSeed, () -> {
                    assertTrue(RewindAqsHooks.hasQueuedPredecessors(mutex),
                            "w1 is queued ahead of w2 despite overridden equals()");
                    boolean got = RewindAqsHooks.tryAcquireNanos(
                            mutex, 1, TimeUnit.MILLISECONDS.toNanos(4L), "AA05.java", 5);
                    assertFalse(got);
                    w2TimedOut.set(true);
                });
                while (!w2TimedOut.get()) {
                    RewindHooks.threadYield("AA05.java", 6);
                }
                RewindHooks.threadJoin(w2, "AA05.java", 7);

                // w1 must STILL be registered in WAITERS!
                assertTrue(RewindAqsHooks.hasQueuedThreads(mutex));
                assertEquals(1, RewindAqsHooks.getQueueLength(mutex));
                assertFalse(w1Acquired.get());

                // Release mutex -> w1 must wake and acquire cleanly.
                RewindAqsHooks.release(mutex, 1, "AA05.java", 8);
                RewindHooks.threadJoin(w1, "AA05.java", 9);
                assertTrue(w1Acquired.get(), "w1 was stranded when equal-by-equals w2 unregistered");
                assertEquals(0, RewindAqsHooks.getQueueLength(mutex));
            });
            assertEquals("pass", res.status, () -> "seed " + runSeed + ": " + describe(res));
        }
    }

    // -------------------------------------------------------------------------
    // 6. AA-JVM-06: Fair RewindSemaphore removes waiter by identity, not equals
    // -------------------------------------------------------------------------

    private static final class ProbeSemaphore extends RewindSemaphore {
        ProbeSemaphore(int permits, boolean fair) {
            super(permits, fair);
        }

        List<Thread> queued() {
            return new ArrayList<>(getQueuedThreads());
        }
    }

    @Test
    void fairSemaphoreCancellationUsesIdentityNotEquals(@TempDir Path dir) throws Throwable {
        for (long seed = 1L; seed <= 6L; seed++) {
            final long runSeed = seed;
            RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("aa06-s" + seed), seed), sched -> {
                // (a) Second waiter times out in tryAcquire
                ProbeSemaphore semA = new ProbeSemaphore(0, true);
                AtomicBoolean w1Got = new AtomicBoolean(false);
                EqualThread w1 = spawnEqual("aa06-w1-" + runSeed, () -> {
                    semA.acquire(1);
                    w1Got.set(true);
                });
                while (!containsIdentity(semA.queued(), w1)) {
                    RewindHooks.threadYield("AA06.java", 1);
                }

                AtomicBoolean w2TimedOut = new AtomicBoolean(false);
                EqualThread w2 = spawnEqual("aa06-w2-" + runSeed, () -> {
                    assertFalse(semA.tryAcquire(1, 4L, TimeUnit.MILLISECONDS));
                    w2TimedOut.set(true);
                });
                while (!w2TimedOut.get()) {
                    RewindHooks.threadYield("AA06.java", 2);
                }
                RewindHooks.threadJoin(w2, "AA06.java", 3);

                List<Thread> afterTimeout = semA.queued();
                assertEquals(1, afterTimeout.size());
                assertSame(w1, afterTimeout.get(0), "w2 timeout must evict w2, leaving w1 at head");
                assertFalse(w1Got.get());

                semA.release(1);
                RewindHooks.threadJoin(w1, "AA06.java", 4);
                assertTrue(w1Got.get(), "Head waiter w1 was stranded after w2 timed out");
                assertEquals(0, semA.rewindGetQueueLength());

                // (b) Second waiter interrupted in acquire()
                ProbeSemaphore semB = new ProbeSemaphore(0, true);
                AtomicBoolean b1Got = new AtomicBoolean(false);
                EqualThread b1 = spawnEqual("aa06-b1-" + runSeed, () -> {
                    semB.acquire(1);
                    b1Got.set(true);
                });
                while (!containsIdentity(semB.queued(), b1)) {
                    RewindHooks.threadYield("AA06.java", 5);
                }

                AtomicBoolean b2Interrupted = new AtomicBoolean(false);
                EqualThread b2 = spawnEqual("aa06-b2-" + runSeed, () -> {
                    try {
                        semB.acquire(1);
                        fail("Expected InterruptedException");
                    } catch (InterruptedException expected) {
                        b2Interrupted.set(true);
                    }
                });
                while (!containsIdentity(semB.queued(), b2)) {
                    RewindHooks.threadYield("AA06.java", 6);
                }

                RewindHooks.threadInterrupt(b2);
                RewindHooks.threadJoin(b2, "AA06.java", 7);
                assertTrue(b2Interrupted.get());

                List<Thread> afterInterrupt = semB.queued();
                assertEquals(1, afterInterrupt.size());
                assertSame(b1, afterInterrupt.get(0), "b2 cancellation must evict b2, leaving b1 at head");

                semB.release(1);
                RewindHooks.threadJoin(b1, "AA06.java", 8);
                assertTrue(b1Got.get(), "Head waiter b1 was stranded after b2 was interrupted");
                assertEquals(0, semB.rewindGetQueueLength());
            });
            assertEquals("pass", res.status, () -> "seed " + runSeed + ": " + describe(res));
        }
    }
}
