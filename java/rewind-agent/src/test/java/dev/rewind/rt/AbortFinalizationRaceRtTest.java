package dev.rewind.rt;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;

import java.lang.reflect.Field;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;
import java.util.concurrent.locks.ReentrantLock;

import static org.junit.jupiter.api.Assertions.*;

/**
 * F-RTSOUND-16: {@code finished} is not "the result file is on disk". endSession sets {@code finished} first and
 * writes the worker result later, outside schedLock; every path that halts the worker (abort supervisor, wall
 * guard, haltOnUnwindTimeout) must let that write land, and every fallback must keep the original verdict.
 * The races are made deterministic with {@link RewindScheduler#testSeam}.
 */
class AbortFinalizationRaceRtTest {

    private static final long MAX_STEPS = 2000L;
    private static final long LOOP_CAP = 200_000_000L;
    private static final String MAX_STEPS_MSG = "max_steps exceeded (" + MAX_STEPS + ")";

    private String prevJoinBudget;

    /** Thrown by the seam at a halt point so the test JVM is not halted. */
    private static final class SkipHalt extends RuntimeException {
        private static final long serialVersionUID = 1L;
    }

    @BeforeEach
    void saveJoinBudget() {
        prevJoinBudget = System.getProperty(RewindScheduler.TEARDOWN_JOIN_MS_PROPERTY);
        System.clearProperty(RewindScheduler.TEARDOWN_JOIN_MS_PROPERTY);
    }

    @AfterEach
    void restore() {
        RewindScheduler.testSeam = null;
        if (prevJoinBudget == null) {
            System.clearProperty(RewindScheduler.TEARDOWN_JOIN_MS_PROPERTY);
        } else {
            System.setProperty(RewindScheduler.TEARDOWN_JOIN_MS_PROPERTY, prevJoinBudget);
        }
    }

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
        cfg.workerResultPath = runDir.resolve(".worker_result.json");
        return cfg;
    }

    private static Object field(RewindScheduler sched, String name) throws Exception {
        Field f = RewindScheduler.class.getDeclaredField(name);
        f.setAccessible(true);
        return f.get(sched);
    }

    private static String readOrNull(Path p) {
        try {
            return Files.exists(p) ? new String(Files.readAllBytes(p), StandardCharsets.UTF_8) : null;
        } catch (Exception e) {
            return "unreadable: " + e;
        }
    }

    private static void awaitQuietly(CountDownLatch latch, long ms) {
        long deadline = System.nanoTime() + ms * 1_000_000L;
        while (true) {
            long left = deadline - System.nanoTime();
            if (left <= 0L) {
                return;
            }
            try {
                if (latch.await(left, TimeUnit.NANOSECONDS)) {
                    return;
                }
            } catch (InterruptedException ignored) {
                // swallow: these stand-ins model threads that ignore interrupts
            }
        }
    }

    private static boolean onThread(String name) {
        return name.equals(Thread.currentThread().getName());
    }

    /** T0 and a sibling spin into max_steps; T0's cleanup then blocks (ignoring interrupts) until {@code go}. */
    private static Throwable abortAndBlock(CountDownLatch go, long blockMs) {
        Throwable err = null;
        try {
            RewindThread spinner = new RewindThread(() -> spin("Child.java:3"), "spinner");
            spinner.setDaemon(true);
            spinner.start();
            try {
                spin("Parent.java:5");
            } finally {
                awaitQuietly(go, blockMs);
            }
        } catch (Throwable t) {
            err = t;
        }
        assertTrue(err instanceof RewindAbortError, "original abort propagates: " + err);
        return err;
    }

    private static void assertMaxSteps(RewindScheduler.SessionResult res) {
        assertEquals("timeout", res.status, () -> "status; failure=" + (res.failure != null ? res.failure.message : null));
        assertNotNull(res.failure);
        // A sibling in a long virtual sleep adds a livelock note after the original message.
        assertTrue(res.failure.message != null && res.failure.message.startsWith(MAX_STEPS_MSG), res.failure.message);
    }

    /**
     * R1: the supervisor's deadline passes while its own finalizer is between {@code finished = true} and the
     * result write. Before the fix the emergency flush returned on {@code finished} and the worker halted with
     * no .worker_result.json.
     */
    @Test
    @Timeout(value = 60, unit = TimeUnit.SECONDS)
    void supervisorHaltWaitsForTheResultTheFinalizerIsStillWriting(@TempDir Path dir) throws Exception {
        System.setProperty(RewindScheduler.TEARDOWN_JOIN_MS_PROPERTY, "0");
        RewindScheduler.SessionConfig cfg = config(dir.resolve("r1"), 11L, 400L);
        Path out = cfg.workerResultPath;
        CountDownLatch finalizerMayWrite = new CountDownLatch(1);
        CountDownLatch halted = new CountDownLatch(1);
        AtomicReference<String> atHalt = new AtomicReference<>();
        RewindScheduler.testSeam = point -> {
            if (point.equals("before_result_write") && onThread("rewind-abort-finalizer")) {
                awaitQuietly(finalizerMayWrite, 20_000L);
            } else if (point.equals("finishing_wait") && onThread("rewind-abort-supervisor")) {
                finalizerMayWrite.countDown();
            } else if (point.startsWith("abort_halt:") && onThread("rewind-abort-supervisor")) {
                atHalt.set(readOrNull(out));
                finalizerMayWrite.countDown();
                halted.countDown();
            }
        };
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        CountDownLatch ended = (CountDownLatch) field(sched, "sessionEndedLatch");
        Throwable err = abortAndBlock(ended, 30_000L);
        assertTrue(halted.await(30L, TimeUnit.SECONDS), "supervisor reached its halt point");

        String written = atHalt.get();
        assertNotNull(written, "the worker result is on disk when the supervisor halts");
        assertTrue(written.contains("\"status\":\"timeout\""), written);
        assertTrue(written.contains(MAX_STEPS_MSG), written);
        assertMaxSteps(sched.endSession(err));
    }

    /**
     * R1, wall guard: the in-JVM wall watchdog fires while endSession is between {@code finished = true} and the
     * result write of a PASS. Neither the scheduler's recordWallTimeout nor the runner's verdict path (which sees no
     * current session once endSession released the boundary) may return before the PASS is on disk, and the runner
     * must not publish a wall_timeout over it.
     */
    @Test
    @Timeout(value = 60, unit = TimeUnit.SECONDS)
    void wallGuardDuringFinishWaitsForThePassResultAndKeepsIt(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = config(dir.resolve("wall"), 3L, 0L);
        Path out = cfg.workerResultPath;
        Class<?> runner = Class.forName("dev.rewind.agent.RewindRunner");
        Method verdict = runner.getDeclaredMethod("recordWallTimeoutVerdict", long.class, Thread.class, long.class);
        verdict.setAccessible(true);
        Field guardPath = runner.getDeclaredField("guardResultPath");
        guardPath.setAccessible(true);
        Object prevGuardPath = guardPath.get(null);
        guardPath.set(null, out);

        final Thread t0 = Thread.currentThread();
        CountDownLatch progressed = new CountDownLatch(2);
        AtomicBoolean schedProgressed = new AtomicBoolean();
        AtomicBoolean runnerProgressed = new AtomicBoolean();
        AtomicReference<String> schedLine = new AtomicReference<>("unset");
        AtomicReference<String> schedFile = new AtomicReference<>();
        AtomicReference<Object> runnerLine = new AtomicReference<>("unset");
        AtomicReference<String> runnerFile = new AtomicReference<>();
        Thread[] guards = new Thread[2];
        RewindScheduler.SessionResult res;
        try {
            RewindScheduler sched = RewindScheduler.startSession(cfg);
            RewindScheduler.testSeam = point -> {
                if (point.equals("before_result_write") && Thread.currentThread() == t0) {
                    guards[0] = new Thread(() -> {
                        schedLine.set(sched.recordWallTimeout(60_000L, t0, 5_000L));
                        schedFile.set(readOrNull(out));
                        if (schedProgressed.compareAndSet(false, true)) progressed.countDown();
                    }, "wall-guard-sched");
                    guards[1] = new Thread(() -> {
                        try {
                            runnerLine.set(verdict.invoke(null, 60_000L, t0, 5_000L));
                        } catch (Throwable t) {
                            runnerLine.set(t);
                        }
                        runnerFile.set(readOrNull(out));
                        if (runnerProgressed.compareAndSet(false, true)) progressed.countDown();
                    }, "wall-guard-runner");
                    guards[0].start();
                    guards[1].start();
                    awaitQuietly(progressed, 20_000L);
                } else if (point.equals("finishing_wait")) {
                    if (onThread("wall-guard-sched") && schedProgressed.compareAndSet(false, true)) {
                        progressed.countDown();
                    } else if (onThread("wall-guard-runner") && runnerProgressed.compareAndSet(false, true)) {
                        progressed.countDown();
                    }
                }
            };
            res = sched.endSession(null);
            guards[0].join(30_000L);
            guards[1].join(30_000L);
        } finally {
            RewindScheduler.testSeam = null;
            guardPath.set(null, prevGuardPath);
        }
        assertEquals("pass", res.status);
        assertNull(schedLine.get(), "a finished session records no wall verdict");
        assertNotNull(schedFile.get(), "recordWallTimeout returned before the result was on disk");
        assertTrue(schedFile.get().contains("\"status\":\"pass\""), schedFile.get());
        assertNull(runnerLine.get(), "runner verdict path: " + runnerLine.get());
        assertNotNull(runnerFile.get(), "runner verdict path returned before the result was on disk");
        assertTrue(runnerFile.get().contains("\"status\":\"pass\""), runnerFile.get());
        String finalFile = readOrNull(out);
        assertTrue(finalFile != null && finalFile.contains("\"status\":\"pass\""), String.valueOf(finalFile));
    }

    /**
     * R7: with the default teardown join budget and a session thread that never unwinds, the finalizer spends the
     * whole join budget. Its result must still reach the supervisor (halt code from it) and a late endSession
     * from T0 arriving during that join, which must return the same object with survivingThreads.
     */
    @Test
    @Timeout(value = 60, unit = TimeUnit.SECONDS)
    void finalizerResultIsPublishedToSupervisorAndLateEndSessionDespiteFullTeardownJoin(@TempDir Path dir)
            throws Exception {
        RewindScheduler.SessionConfig cfg = config(dir.resolve("r7"), 13L, 400L);
        CountDownLatch release = new CountDownLatch(1);
        CountDownLatch go = new CountDownLatch(1);
        CountDownLatch t0Waiting = new CountDownLatch(1);
        CountDownLatch halted = new CountDownLatch(1);
        AtomicInteger haltCode = new AtomicInteger(-1);
        AtomicReference<Object> finalizedAtHalt = new AtomicReference<>();
        AtomicReference<RewindScheduler> schedRef = new AtomicReference<>();
        final Thread t0 = Thread.currentThread();
        RewindScheduler.testSeam = point -> {
            if (point.equals("before_result_write") && onThread("rewind-abort-finalizer")) {
                go.countDown();
                awaitQuietly(t0Waiting, 10_000L);
                // Hold the finalizer so its join surely ends after a 2 s wait that began at T0's arrival.
                awaitQuietly(new CountDownLatch(1), 500L);
            } else if (point.equals("await_finalized_result") && Thread.currentThread() == t0) {
                t0Waiting.countDown();
            } else if (point.startsWith("abort_halt:") && onThread("rewind-abort-supervisor")) {
                haltCode.set(Integer.parseInt(point.substring("abort_halt:".length())));
                try {
                    finalizedAtHalt.set(field(schedRef.get(), "abortFinalizedResult"));
                } catch (Exception e) {
                    finalizedAtHalt.set(e);
                }
                halted.countDown();
            }
        };
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        schedRef.set(sched);
        RewindThread stuck = new RewindThread(() -> {
            try {
                RewindHooks.threadSleep(10_000_000L, "Stuck.java", 1);
            } catch (Throwable ignored) {
                // the abort wakes it; from here on it ignores interrupts until released
            }
            awaitQuietly(release, 60_000L);
        }, "stuck");
        stuck.setDaemon(true);
        RewindScheduler.SessionResult res;
        try {
            stuck.start();
            Throwable err = abortAndBlock(go, 30_000L);
            res = sched.endSession(err);
            assertTrue(halted.await(30L, TimeUnit.SECONDS), "supervisor reached its halt point");
        } finally {
            release.countDown();
            stuck.join(10_000L);
        }
        assertMaxSteps(res);
        assertTrue(finalizedAtHalt.get() instanceof RewindScheduler.SessionResult,
                "finalizer result published before the supervisor's halt: " + finalizedAtHalt.get());
        assertSame(finalizedAtHalt.get(), res, "late endSession returns the finalizer's result");
        assertNotNull(res.survivingThreads);
        assertTrue(res.survivingThreads.contains("stuck"), "survivingThreads=" + res.survivingThreads);
        assertTrue(res.retireReason != null && res.retireReason.startsWith("scheduler_abort:"),
                "retireReason=" + res.retireReason);
        assertEquals(res.exitCode, haltCode.get(), "halt exit code taken from the finalized result");
    }

    /** R8: the emergency fallback without schedLock keeps the abort's status and failure. */
    @Test
    @Timeout(value = 60, unit = TimeUnit.SECONDS)
    void emergencyFallbackWithoutLockKeepsTheAbortVerdict(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = config(dir.resolve("r8"), 5L, 0L);
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = abortAndBlock(new CountDownLatch(0), 0L);
        ReentrantLock schedLock = (ReentrantLock) field(sched, "schedLock");
        CountDownLatch held = new CountDownLatch(1);
        CountDownLatch release = new CountDownLatch(1);
        Thread holder = new Thread(() -> {
            schedLock.lock();
            try {
                held.countDown();
                awaitQuietly(release, 30_000L);
            } finally {
                schedLock.unlock();
            }
        }, "sched-lock-holder");
        holder.start();
        try {
            assertTrue(held.await(10L, TimeUnit.SECONDS));
            sched.emergencyShutdownFlush(null);
        } finally {
            release.countDown();
            holder.join(10_000L);
        }
        String written = readOrNull(cfg.workerResultPath);
        assertMaxSteps(sched.endSession(err));
        assertNotNull(written);
        assertTrue(written.contains("\"status\":\"timeout\""), written);
        assertTrue(written.contains("\"failure\":{") && written.contains(MAX_STEPS_MSG), written);
    }

    /**
     * R9: haltOnUnwindTimeout (cold workers) waits 250 ms and then halts. When endSession is already finishing it
     * must neither write its own partial result over (or concurrently with) endSession's nor halt before that
     * result is on disk.
     */
    @Test
    @Timeout(value = 60, unit = TimeUnit.SECONDS)
    void unwindTimeoutHaltDoesNotWriteOverTheResultEndSessionIsFinishing(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = config(dir.resolve("r9"), 9L, 0L);
        cfg.haltOnUnwindTimeout = true;
        Path out = cfg.workerResultPath;
        final Thread t0 = Thread.currentThread();
        CountDownLatch watchdogProgressed = new CountDownLatch(1);
        AtomicReference<Boolean> otherWriterDuringFinish = new AtomicReference<>();
        AtomicReference<String> atHalt = new AtomicReference<>();
        AtomicReference<Throwable> watchdogOutcome = new AtomicReference<>();
        RewindScheduler.testSeam = point -> {
            if (point.equals("before_result_write") && Thread.currentThread() == t0) {
                try {
                    Files.deleteIfExists(out); // the abort-time partial; endSession now owns the result
                } catch (Exception e) {
                    throw new IllegalStateException(e);
                }
                awaitQuietly(watchdogProgressed, 10_000L);
                otherWriterDuringFinish.set(Files.exists(out));
            } else if (point.equals("finishing_wait") && onThread("watchdog-sim")) {
                watchdogProgressed.countDown();
            } else if (point.equals("unwind_halt") && onThread("watchdog-sim")) {
                atHalt.set(readOrNull(out));
                watchdogProgressed.countDown();
                throw new SkipHalt();
            }
        };
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Method handle = RewindScheduler.class.getDeclaredMethod(
                "handleUnmanagedBlocking", Thread.class, StackTraceElement[].class);
        handle.setAccessible(true);
        Thread watchdog = new Thread(() -> {
            try {
                handle.invoke(sched, t0, null);
                watchdogOutcome.set(new AssertionError("returned without reaching the halt"));
            } catch (InvocationTargetException e) {
                watchdogOutcome.set(e.getCause());
            } catch (Throwable t) {
                watchdogOutcome.set(t);
            }
        }, "watchdog-sim");
        watchdog.start();
        try {
            new CountDownLatch(1).await(30L, TimeUnit.SECONDS);
            fail("handleUnmanagedBlocking never interrupted the blocked thread");
        } catch (InterruptedException expected) {
            // the watchdog aborted the run (unmanaged_error) and interrupted us
        }
        RewindScheduler.SessionResult res = sched.endSession(null);
        watchdog.join(30_000L);

        assertEquals("unmanaged_error", res.status);
        assertTrue(watchdogOutcome.get() instanceof SkipHalt, "watchdog outcome: " + watchdogOutcome.get());
        assertEquals(Boolean.FALSE, otherWriterDuringFinish.get(),
                "another writer published a result while endSession owned it");
        assertNotNull(atHalt.get(), "halted before endSession's result was on disk");
        assertTrue(atHalt.get().contains("\"status\":\"unmanaged_error\""), atHalt.get());
        assertFalse(res.eventHash.isEmpty());
        assertTrue(atHalt.get().contains(res.eventHash), "the file is endSession's result");
    }

    /** R9: writers never share one temp file; a leftover or foreign {@code <result>.tmp} does not block a publish. */
    @Test
    void resultWriterUsesItsOwnTempFile(@TempDir Path dir) throws Exception {
        Path out = dir.resolve(".worker_result.json");
        Files.createDirectories(dir.resolve(".worker_result.json.tmp")); // another writer's temp name, occupied
        RewindScheduler.SessionResult r = new RewindScheduler.SessionResult();
        r.status = "pass";
        RewindScheduler.writeWorkerResultQuietly(out, r);
        String written = readOrNull(out);
        assertNotNull(written, "result published despite an occupied shared temp name");
        assertTrue(written.contains("\"status\":\"pass\""), written);
        try (java.util.stream.Stream<Path> files = Files.list(dir)) {
            assertEquals(2L, files.count(), "no temp file left behind");
        }
    }
}
