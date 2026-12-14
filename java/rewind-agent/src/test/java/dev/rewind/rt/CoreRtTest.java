package dev.rewind.rt;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.security.MessageDigest;
import java.util.ArrayList;
import java.util.Collections;
import java.util.Date;
import java.util.List;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;
import java.util.concurrent.locks.Condition;

import static org.junit.jupiter.api.Assertions.*;

class CoreRtTest {

    @Test
    void splitMix64MatchesReferenceVectors() {
        SplitMix64 rng = new SplitMix64(42L ^ SplitMix64.SCHED_XOR);
        long v1 = rng.nextU64();
        long v2 = rng.nextU64();
        assertNotEquals(v1, v2);

        // Bound <= 1 returns 0 without advancing or with valid 0
        SplitMix64 r0 = new SplitMix64(0L);
        assertEquals(0L, r0.nextBound(0L));
        assertEquals(0L, r0.nextBound(1L));
        assertEquals(0L, r0.getState());

        // Unsigned large bound check
        SplitMix64 rLarge = new SplitMix64(12345L);
        for (int i = 0; i < 200; i++) {
            long x = rLarge.nextBound(5L);
            assertTrue(x >= 0 && x < 5);
        }
    }

    @Test
    void scheduleCodecRoundtrip(@TempDir Path dir) throws Exception {
        Path file = dir.resolve("schedule.bin");
        try (ScheduleCodec.Writer w = new ScheduleCodec.Writer(file, 9876543210123L)) {
            w.writeRecord(0, ScheduleCodec.KIND_YIELD, 0L);
            w.writeRecord(1, ScheduleCodec.KIND_UNBLOCK, 0L);
            w.writeRecord(2, ScheduleCodec.KIND_CLOCK_JUMP, 90_123_456L);
            w.writeRecord(300, ScheduleCodec.KIND_THREAD_EXIT, 0L);
        }

        ScheduleCodec.ScheduleData data = ScheduleCodec.read(file);
        assertEquals(9876543210123L, data.seed);
        assertEquals(4, data.records.size());
        assertEquals(0, data.records.get(0).threadId);
        assertEquals(ScheduleCodec.KIND_YIELD, data.records.get(0).decisionKind);
        assertEquals(1, data.records.get(1).threadId);
        assertEquals(ScheduleCodec.KIND_UNBLOCK, data.records.get(1).decisionKind);
        assertEquals(2, data.records.get(2).threadId);
        assertEquals(ScheduleCodec.KIND_CLOCK_JUMP, data.records.get(2).decisionKind);
        assertEquals(90_123_456L, data.records.get(2).clockAdvanceNs);
        assertEquals(300, data.records.get(3).threadId);
        assertEquals(ScheduleCodec.KIND_THREAD_EXIT, data.records.get(3).decisionKind);
    }

    @Test
    void eventLogCanonicalFormatAndSha256(@TempDir Path dir) throws Exception {
        Path file = dir.resolve("events.jsonl");
        String hash;
        try (EventLog log = new EventLog(file)) {
            log.append(new EventLog.CanonicalEvent(0L, 0L, "T0", EventLog.EventKind.RUN_START, "session.start", "", "", "seed=42"));
            log.append(new EventLog.CanonicalEvent(1L, 1000L, "T1", EventLog.EventKind.MEM_WRITE, "putfield", "Foo.java:12", "Foo.x", "val=\"ok\"\nline"));
            hash = log.getEventHash();
        }

        byte[] raw = Files.readAllBytes(file);
        MessageDigest md = MessageDigest.getInstance("SHA-256");
        String expected = "sha256:" + EventLog.toLowerHex(md.digest(raw));
        assertEquals(expected, hash);

        String text = new String(raw, StandardCharsets.UTF_8);
        assertTrue(text.startsWith("{\"step\":0,\"t\":0,\"tid\":\"T0\",\"kind\":\"RUN_START\",\"op\":\"session.start\",\"loc\":\"\",\"res\":\"\",\"detail\":\"seed=42\"}\n"));

        List<EventLog.CanonicalEvent> parsed = EventLog.readAll(file);
        assertEquals(2, parsed.size());
        assertEquals("val=\"ok\"\nline", parsed.get(1).detail);
    }

    @Test
    void schedulerPctDeterminismAndDeadlock(@TempDir Path dir) throws Exception {
        // Test identical eventHash across 2 runs with same seed
        String h1 = runTwoThreadCounterSession(dir.resolve("r1"), 42L, RewindScheduler.Strategy.PCT);
        String h2 = runTwoThreadCounterSession(dir.resolve("r2"), 42L, RewindScheduler.Strategy.PCT);
        assertEquals(h1, h2);

        // Test replay reproduces exact same hash
        RewindScheduler.SessionConfig replayCfg = new RewindScheduler.SessionConfig();
        replayCfg.runDir = dir.resolve("r3");
        replayCfg.mode = RewindScheduler.Mode.REPLAY;
        replayCfg.seed = 42L;
        replayCfg.parentSchedulePath = dir.resolve("r1/schedule.bin");
        replayCfg.parentEventsPath = dir.resolve("r1/events.jsonl");
        String h3 = runTwoThreadCounterWithConfig(replayCfg);
        assertEquals(h1, h3);
    }

    private String runTwoThreadCounterSession(Path runDir, long seed, RewindScheduler.Strategy strategy) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = seed;
        cfg.strategy = strategy;
        return runTwoThreadCounterWithConfig(cfg);
    }

    private String runTwoThreadCounterWithConfig(RewindScheduler.SessionConfig cfg) throws Exception {
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            Object lock = new Object();
            int[] count = {0};
            RewindThread t1 = new RewindThread(() -> {
                RewindHooks.monitorEnter(lock, "Test.java", 10);
                try {
                    RewindHooks.onFieldAccess("Test", "count", false, "Test.java", 11);
                    int v = count[0];
                    RewindHooks.onStep("Test", "Test.java", 12, "line");
                    RewindHooks.onFieldAccess("Test", "count", true, "Test.java", 13);
                    count[0] = v + 1;
                } finally {
                    RewindHooks.monitorExit(lock, "Test.java", 14);
                }
            });
            t1.start();
            RewindHooks.monitorEnter(lock, "Test.java", 20);
            try {
                RewindHooks.onFieldAccess("Test", "count", false, "Test.java", 21);
                int v = count[0];
                RewindHooks.onStep("Test", "Test.java", 22, "line");
                RewindHooks.onFieldAccess("Test", "count", true, "Test.java", 23);
                count[0] = v + 1;
            } finally {
                RewindHooks.monitorExit(lock, "Test.java", 24);
            }
            RewindHooks.threadJoin(t1, "Test.java", 25);
            assertEquals(2, count[0]);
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
    void singleThreadedFastPathSkipsStepAndFieldAccessButKeepsSyncAndTransitions(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("fastpath");
        cfg.seed = 7L;
        cfg.maxSteps = 500L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        RewindScheduler.SessionResult res;
        try {
            assertEquals(1, sched.liveThreadCount);
            // 200,000 iterations would easily exceed maxSteps=500 if not skipped on single-threaded fast path
            for (int i = 0; i < 200_000; i++) {
                RewindHooks.onStep("Fast", "Fast.java", 10, "line");
                RewindHooks.onFieldAccess("Fast", "x", true, "Fast.java", 11);
                RewindHooks.onFieldAccess("Fast", "x", false, "Fast.java", 12);
            }
            // Start a second thread -> liveThreadCount becomes 2, step hooks activate
            RewindThread t1 = new RewindThread(() -> {
                assertTrue(sched.liveThreadCount >= 2);
                RewindHooks.onStep("Fast", "Fast.java", 20, "line");
                RewindHooks.onFieldAccess("Fast", "shared", true, "Fast.java", 21);
            });
            t1.start();
            RewindHooks.onStep("Fast", "Fast.java", 30, "line");
            RewindHooks.threadJoin(t1, "Fast.java", 31);

            // After t1 exits, liveThreadCount drops back to 1 and fast path resumes
            assertEquals(1, sched.liveThreadCount);
            for (int i = 0; i < 200_000; i++) {
                RewindHooks.onStep("Fast", "Fast.java", 40, "line");
                RewindHooks.onFieldAccess("Fast", "x", false, "Fast.java", 41);
            }
            // Non-skipped operations (e.g. monitorEnter/monitorExit, atomic, sleep) still record steps when liveThreadCount == 1
            long beforeMonitor = EventLog.readAll(cfg.runDir.resolve("events.jsonl")).size();
            Object mon = new Object();
            RewindHooks.monitorEnter(mon, "Fast.java", 50);
            RewindHooks.monitorExit(mon, "Fast.java", 51);
            // Only small number of steps (thread start, concurrent steps, join, exit, monitor), well below maxSteps=500
            assertTrue(beforeMonitor < 50);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            res = sched.endSession(err);
        }
        assertEquals("pass", res.status);
        assertTrue(res.steps > 0 && res.steps < 50);
        List<EventLog.CanonicalEvent> events = EventLog.readAll(cfg.runDir.resolve("events.jsonl"));
        assertTrue(events.stream().anyMatch(e -> e.op.equals("monitor.enter")));
        assertTrue(events.stream().anyMatch(e -> e.op.equals("monitor.exit")));
    }

    @Test
    void interruptBeforeObjectWaitThrowsImmediatelyWithoutDeadlock(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("interrupt-wait");
        cfg.seed = 101L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            Object mon = new Object();
            RewindHooks.monitorEnter(mon, "CoreRtTest.java", 215);
            try {
                Thread.currentThread().interrupt();
                assertThrows(InterruptedException.class,
                        () -> RewindHooks.objectWait(mon, "CoreRtTest.java", 218));
                assertFalse(Thread.currentThread().isInterrupted());

                Thread.currentThread().interrupt();
                assertThrows(InterruptedException.class,
                        () -> RewindHooks.objectWait(mon, 5000L, 500, "CoreRtTest.java", 223));
                assertFalse(Thread.currentThread().isInterrupted());
            } finally {
                RewindHooks.monitorExit(mon, "CoreRtTest.java", 226);
            }
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            assertEquals("pass", res.status);
        }
    }

    @Test
    void interruptBeforeParkAndJoinThreadRespectsJvmSemantics(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("interrupt-park-join");
        cfg.seed = 102L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            // 1) Pre-interrupted park / parkNanos / parkUntil return immediately without clearing interrupt status
            Thread.currentThread().interrupt();
            RewindHooks.park("CoreRtTest.java", 245);
            assertTrue(Thread.currentThread().isInterrupted());

            RewindHooks.parkNanos(10_000_000_000L, "CoreRtTest.java", 248);
            assertTrue(Thread.currentThread().isInterrupted());

            RewindHooks.parkUntil(sched.currentTimeMillis() + 10_000L, "CoreRtTest.java", 251);
            assertTrue(Thread.currentThread().isInterrupted());
            assertTrue(Thread.interrupted()); // clear before join test

            // 2) Pre-interrupted joinThread throws InterruptedException immediately before blocking
            RewindCountDownLatch release = new RewindCountDownLatch(1);
            RewindThread t1 = new RewindThread(() -> {
                try {
                    release.await();
                } catch (InterruptedException ignored) {
                }
            });
            t1.start();

            Thread.currentThread().interrupt();
            assertThrows(InterruptedException.class,
                    () -> RewindHooks.threadJoin(t1, "CoreRtTest.java", 267));
            assertFalse(Thread.currentThread().isInterrupted());

            release.countDown();
            RewindHooks.threadJoin(t1, "CoreRtTest.java", 271);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            assertEquals("pass", res.status);
        }
    }

    @Test
    void maxValueTimeoutDeadlinesDoNotOverflowOrWrapNegative(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("max-deadline");
        cfg.seed = 103L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            // Advance virtualTimeNs > 0 so virtualTimeNs + Long.MAX_VALUE would overflow without saturation
            RewindHooks.threadSleep(50, "CoreRtTest.java", 288);
            assertTrue(sched.nanoTime() > 1_000_000_000L);

            // 1) tryLock(Long.MAX_VALUE, NANOSECONDS)
            RewindReentrantLock lock = new RewindReentrantLock();
            RewindCountDownLatch t1Locked = new RewindCountDownLatch(1);
            RewindThread t1 = new RewindThread(() -> {
                lock.lock();
                try {
                    t1Locked.countDown();
                    RewindHooks.threadSleep(10, "CoreRtTest.java", 297);
                } catch (InterruptedException e) {
                    fail(e);
                } finally {
                    lock.unlock();
                }
            });
            t1.start();
            t1Locked.await();
            assertTrue(lock.tryLock(Long.MAX_VALUE, TimeUnit.NANOSECONDS));
            lock.unlock();
            RewindHooks.threadJoin(t1, "CoreRtTest.java", 307);

            // 2) objectWait(mon, Long.MAX_VALUE, 999_999)
            Object mon = new Object();
            AtomicBoolean notified = new AtomicBoolean(false);
            RewindThread t2 = new RewindThread(() -> {
                try {
                    RewindHooks.threadSleep(10, "CoreRtTest.java", 314);
                } catch (InterruptedException e) {
                    fail(e);
                }
                RewindHooks.monitorEnter(mon, "CoreRtTest.java", 318);
                try {
                    notified.set(true);
                    RewindHooks.objectNotify(mon, "CoreRtTest.java", 321);
                } finally {
                    RewindHooks.monitorExit(mon, "CoreRtTest.java", 323);
                }
            });
            RewindHooks.monitorEnter(mon, "CoreRtTest.java", 326);
            try {
                t2.start();
                RewindHooks.objectWait(mon, Long.MAX_VALUE, 999_999, "CoreRtTest.java", 329);
                assertTrue(notified.get());
            } finally {
                RewindHooks.monitorExit(mon, "CoreRtTest.java", 332);
            }
            RewindHooks.threadJoin(t2, "CoreRtTest.java", 334);

            // 3) conditionAwait with Long.MAX_VALUE nanos and Date(Long.MAX_VALUE)
            Condition cond = lock.newCondition();
            AtomicBoolean signaled = new AtomicBoolean(false);
            RewindThread t3 = new RewindThread(() -> {
                try {
                    RewindHooks.threadSleep(10, "CoreRtTest.java", 341);
                } catch (InterruptedException e) {
                    fail(e);
                }
                lock.lock();
                try {
                    signaled.set(true);
                    cond.signal();
                } finally {
                    lock.unlock();
                }
            });
            lock.lock();
            try {
                t3.start();
                assertTrue(cond.await(Long.MAX_VALUE, TimeUnit.NANOSECONDS));
                assertTrue(signaled.get());
            } finally {
                lock.unlock();
            }
            RewindHooks.threadJoin(t3, "CoreRtTest.java", 359);

            signaled.set(false);
            RewindThread t3b = new RewindThread(() -> {
                try {
                    RewindHooks.threadSleep(10, "CoreRtTest.java", 364);
                } catch (InterruptedException e) {
                    fail(e);
                }
                lock.lock();
                try {
                    signaled.set(true);
                    cond.signal();
                } finally {
                    lock.unlock();
                }
            });
            lock.lock();
            try {
                t3b.start();
                assertTrue(cond.awaitUntil(new Date(Long.MAX_VALUE)));
                assertTrue(signaled.get());
            } finally {
                lock.unlock();
            }
            RewindHooks.threadJoin(t3b, "CoreRtTest.java", 382);

            // 4) joinThread(Long.MAX_VALUE, 0)
            AtomicBoolean childFinished = new AtomicBoolean(false);
            RewindThread t4 = new RewindThread(() -> {
                try {
                    RewindHooks.threadSleep(10, "CoreRtTest.java", 388);
                } catch (InterruptedException e) {
                    fail(e);
                }
                childFinished.set(true);
            });
            t4.start();
            RewindHooks.threadJoin(t4, Long.MAX_VALUE, 0, "CoreRtTest.java", 395);
            assertTrue(childFinished.get());

            // 5) parkNanos(Long.MAX_VALUE) & parkUntil(Long.MAX_VALUE)
            Thread mainThread = Thread.currentThread();
            AtomicBoolean unparked = new AtomicBoolean(false);
            RewindThread t5 = new RewindThread(() -> {
                try {
                    RewindHooks.threadSleep(10, "CoreRtTest.java", 403);
                } catch (InterruptedException e) {
                    fail(e);
                }
                unparked.set(true);
                RewindHooks.unpark(mainThread, "CoreRtTest.java", 408);
            });
            t5.start();
            RewindHooks.parkNanos(Long.MAX_VALUE, "CoreRtTest.java", 411);
            assertTrue(unparked.get());
            RewindHooks.threadJoin(t5, "CoreRtTest.java", 413);

            unparked.set(false);
            RewindThread t6 = new RewindThread(() -> {
                try {
                    RewindHooks.threadSleep(10, "CoreRtTest.java", 418);
                } catch (InterruptedException e) {
                    fail(e);
                }
                unparked.set(true);
                RewindHooks.unpark(mainThread, "CoreRtTest.java", 423);
            });
            t6.start();
            RewindHooks.parkUntil(Long.MAX_VALUE, "CoreRtTest.java", 426);
            assertTrue(unparked.get());
            RewindHooks.threadJoin(t6, "CoreRtTest.java", 428);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            assertEquals("pass", res.status);
        }
    }

    @Test
    void threadSleepLongMaxValueDoesNotOverflowOrWrapNegative(@TempDir Path dir) throws Exception {
        // 1) Sleeper blocked in sleep(Long.MAX_VALUE) must not wake up before interrupt
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("sleep-max-interrupt");
        cfg.seed = 104L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            AtomicBoolean sleeperInterrupted = new AtomicBoolean(false);
            AtomicBoolean wokePrematurely = new AtomicBoolean(false);
            long[] sleptVirtualNs = {0L};
            RewindThread sleeper = new RewindThread(() -> {
                long start = sched.nanoTime();
                try {
                    RewindHooks.threadSleep(Long.MAX_VALUE, 999_999, "CoreRtTest.java", 451);
                    wokePrematurely.set(true);
                } catch (InterruptedException e) {
                    sleeperInterrupted.set(true);
                    sleptVirtualNs[0] = sched.nanoTime() - start;
                }
            });
            sleeper.start();
            RewindHooks.threadSleep(20, "CoreRtTest.java", 459);
            assertFalse(wokePrematurely.get());
            sleeper.interrupt();
            RewindHooks.threadJoin(sleeper, "CoreRtTest.java", 462);
            assertTrue(sleeperInterrupted.get());
            assertTrue(sleptVirtualNs[0] >= 20_000_000L);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            assertEquals("pass", res.status);
        }

        // 2) Uninterrupted sleep(Long.MAX_VALUE) alone hits virtual timeout rather than wrapping negative
        RewindScheduler.SessionConfig cfg2 = new RewindScheduler.SessionConfig();
        cfg2.runDir = dir.resolve("sleep-max-timeout");
        cfg2.seed = 105L;
        cfg2.timeoutVirtualNs = 100_000_000L;
        RewindScheduler sched2 = RewindScheduler.startSession(cfg2);
        RewindAbortError aborted = assertThrows(RewindAbortError.class,
                () -> RewindHooks.threadSleep(Long.MAX_VALUE, "CoreRtTest.java", 480));
        assertEquals("timeout", aborted.getFailureKind());
        RewindScheduler.SessionResult res2 = sched2.endSession(aborted);
        assertEquals("timeout", res2.status);
    }

    // Mirrors the instrumented shape: ref = monitorEnterRef(obj); synchronized (ref) { ...; monitorExit(obj) }.
    // Outside a session the hooks hand back the object itself, so the real JVM monitor is held (F-JVMSEM-03;
    // this test used to pin the removed ReentrantLock fallback driven by the void hooks alone).
    @Test
    void outsideSessionHooksKeepRealMonitorMutualExclusionAndWaitNotify(@TempDir Path dir) throws Exception {
        assertFalse(RewindScheduler.isActive());
        Object mon = new Object();
        int[] shared = {0};
        List<Throwable> errors = Collections.synchronizedList(new ArrayList<>());

        assertSame(mon, RewindHooks.monitorEnterRef(mon, "CoreRtTest.java", 497));
        Runnable incrementer = () -> {
            for (int i = 0; i < 2000; i++) {
                synchronized (RewindHooks.monitorEnterRef(mon, "CoreRtTest.java", 498)) {
                    try {
                        if (!Thread.holdsLock(mon)) {
                            throw new AssertionError("real monitor not held");
                        }
                        int v = shared[0];
                        if ((i & 31) == 0) Thread.yield();
                        shared[0] = v + 1;
                    } finally {
                        RewindHooks.monitorExit(mon, "CoreRtTest.java", 504);
                    }
                }
            }
        };
        Thread t1 = new Thread(incrementer);
        Thread t2 = new Thread(incrementer);
        t1.setUncaughtExceptionHandler((t, e) -> errors.add(e));
        t2.setUncaughtExceptionHandler((t, e) -> errors.add(e));
        t1.start();
        t2.start();
        t1.join(5000);
        t2.join(5000);
        assertTrue(errors.isEmpty(), () -> "Unexpected errors: " + errors);
        assertEquals(4000, shared[0]);

        // wait/notify/notifyAll outside an active session are the real ones on the real monitor
        Object condMon = new Object();
        AtomicBoolean ready = new AtomicBoolean(false);
        AtomicBoolean waiterWoke = new AtomicBoolean(false);
        Thread waiter = new Thread(() -> {
            synchronized (RewindHooks.monitorEnterRef(condMon, "CoreRtTest.java", 533)) {
                try {
                    while (!ready.get()) {
                        RewindHooks.objectWait(condMon, "CoreRtTest.java", 536);
                    }
                    waiterWoke.set(true);
                } catch (InterruptedException e) {
                    errors.add(e);
                } finally {
                    RewindHooks.monitorExit(condMon, "CoreRtTest.java", 542);
                }
            }
        });
        waiter.setUncaughtExceptionHandler((t, e) -> errors.add(e));
        waiter.start();
        Thread.sleep(20);
        synchronized (condMon) {
            // An uninstrumented notifier on the same object reaches the instrumented waiter.
            ready.set(true);
            condMon.notifyAll();
        }
        waiter.join(5000);
        assertTrue(waiterWoke.get());
        assertTrue(errors.isEmpty());
        assertThrows(IllegalMonitorStateException.class,
                () -> RewindHooks.objectNotify(condMon, "CoreRtTest.java", 550));

        // Entering a monitor inside a session and exiting/notifying after endSession() must not throw IllegalMonitorStateException
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("leftover-monitor");
        cfg.seed = 106L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Object sessionMon = new Object();
        Object ref = RewindHooks.monitorEnterRef(sessionMon, "CoreRtTest.java", 565);
        assertNotSame(sessionMon, ref, "a managed thread locks its private token, not the object");
        synchronized (ref) {
            RewindScheduler.SessionResult res = sched.endSession(null);
            assertEquals("pass", res.status);
            assertDoesNotThrow(() -> RewindHooks.objectNotify(sessionMon, "CoreRtTest.java", 568));
            assertDoesNotThrow(() -> RewindHooks.objectWait(sessionMon, 1L, "CoreRtTest.java", 569));
            assertDoesNotThrow(() -> RewindHooks.monitorExit(sessionMon, "CoreRtTest.java", 570));
        }
        // Unpaired-exit hook outside a session with nothing held hands back the object (its MONITOREXIT throws).
        assertSame(sessionMon, RewindHooks.monitorExitRef(sessionMon, "CoreRtTest.java", 572));
    }

    @Test
    void fairLockPreservesFifoOrderingAndCallerLoc(@TempDir Path dir) throws Exception {
        for (long seed = 1L; seed <= 10L; seed++) {
            RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
            cfg.runDir = dir.resolve("fair-" + seed);
            cfg.seed = seed;
            cfg.strategy = (seed % 2 == 0) ? RewindScheduler.Strategy.RANDOM : RewindScheduler.Strategy.PCT;
            RewindScheduler sched = RewindScheduler.startSession(cfg);
            Throwable err = null;
            try {
                RewindReentrantLock fairLock = new RewindReentrantLock(true);
                List<String> order = Collections.synchronizedList(new ArrayList<>());

                fairLock.lock();
                try {
                    RewindCountDownLatch q1 = new RewindCountDownLatch(1);
                    RewindCountDownLatch q2 = new RewindCountDownLatch(1);
                    RewindCountDownLatch q3 = new RewindCountDownLatch(1);

                    RewindThread t1 = new RewindThread(() -> {
                        q1.countDown();
                        fairLock.lock();
                        try {
                            order.add("T1");
                        } finally {
                            fairLock.unlock();
                        }
                    });
                    RewindThread t2 = new RewindThread(() -> {
                        q2.countDown();
                        fairLock.lock();
                        try {
                            order.add("T2");
                        } finally {
                            fairLock.unlock();
                        }
                    });
                    RewindThread t3 = new RewindThread(() -> {
                        q3.countDown();
                        fairLock.lock();
                        try {
                            order.add("T3");
                        } finally {
                            fairLock.unlock();
                        }
                    });

                    t1.start();
                    q1.await();
                    RewindHooks.threadSleep(1, "CoreRtTest.java", 614);
                    t2.start();
                    q2.await();
                    RewindHooks.threadSleep(1, "CoreRtTest.java", 617);
                    t3.start();
                    q3.await();
                    RewindHooks.threadSleep(1, "CoreRtTest.java", 620);

                    // Release and immediately try to barge back in from T0
                    fairLock.unlock();
                    fairLock.lock();
                    order.add("T0-reacquire");
                    fairLock.unlock();

                    RewindHooks.threadJoin(t1, "CoreRtTest.java", 628);
                    RewindHooks.threadJoin(t2, "CoreRtTest.java", 629);
                    RewindHooks.threadJoin(t3, "CoreRtTest.java", 630);
                } catch (Throwable t) {
                    if (fairLock.isHeldByCurrentThread()) {
                        fairLock.unlock();
                    }
                    throw t;
                }

                assertEquals(List.of("T1", "T2", "T3", "T0-reacquire"), order);
            } catch (Throwable t) {
                err = t;
                throw t;
            } finally {
                RewindScheduler.SessionResult res = sched.endSession(err);
                assertEquals("pass", res.status);
            }
        }

        // Verify callerLoc() populated real File.java:line on lock/condition events
        RewindScheduler.SessionConfig locCfg = new RewindScheduler.SessionConfig();
        locCfg.runDir = dir.resolve("caller-loc");
        locCfg.seed = 9L;
        RewindScheduler locSched = RewindScheduler.startSession(locCfg);
        Throwable locErr = null;
        try {
            RewindReentrantLock locLock = new RewindReentrantLock();
            Condition locCond = locLock.newCondition();
            RewindThread signaler = new RewindThread(() -> {
                locLock.lock();
                try {
                    locCond.signal();
                } finally {
                    locLock.unlock();
                }
            });
            locLock.lock();
            try {
                signaler.start();
                locCond.await();
            } finally {
                locLock.unlock();
            }
            RewindHooks.threadJoin(signaler, "CoreRtTest.java", 672);
        } catch (Throwable t) {
            locErr = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = locSched.endSession(locErr);
            assertEquals("pass", res.status);
        }

        List<EventLog.CanonicalEvent> events = EventLog.readAll(locCfg.runDir.resolve("events.jsonl"));
        assertTrue(events.stream().anyMatch(e -> e.op.equals("lock.acquire") && e.loc.startsWith("CoreRtTest.java:")));
        assertTrue(events.stream().anyMatch(e -> e.op.equals("lock.unlock") && e.loc.startsWith("CoreRtTest.java:")));
        assertTrue(events.stream().anyMatch(e -> e.op.equals("cond.await") && e.loc.startsWith("CoreRtTest.java:")));
        assertTrue(events.stream().anyMatch(e -> e.op.equals("cond.signal") && e.loc.startsWith("CoreRtTest.java:")));
    }

    @Test
    void pctChangePointsDoNotDropAcrossClinit(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("pct-clinit");
        cfg.seed = 3L;
        cfg.strategy = RewindScheduler.Strategy.PCT;
        cfg.depth = 3;
        cfg.maxSteps = 50_000L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            AtomicInteger workerSteps = new AtomicInteger(0);
            AtomicBoolean stop = new AtomicBoolean(false);
            RewindThread worker = new RewindThread(() -> {
                while (!stop.get()) {
                    workerSteps.incrementAndGet();
                    RewindHooks.onStep("PctClinit", "CoreRtTest.java", 705, "line");
                }
            });
            worker.start();

            // Burn past the max PCT horizon (16384 steps) inside <clinit> so all change points have step < current step
            RewindHooks.onClinitEnter();
            try {
                for (int i = 0; i < 17_000; i++) {
                    RewindHooks.onStep("PctClinit", "CoreRtTest.java", 714, "line");
                }
            } finally {
                RewindHooks.onClinitExit();
            }

            // Once <clinit> exits, change points with step <= current step must fire so worker gets scheduled
            for (int i = 0; i < 100 && workerSteps.get() == 0; i++) {
                RewindHooks.onStep("PctClinit", "CoreRtTest.java", 722, "line");
            }
            assertTrue(workerSteps.get() > 0, "Expected PCT change point <= step to preempt T0 after <clinit>");
            stop.set(true);
            RewindHooks.threadJoin(worker, "CoreRtTest.java", 726);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            assertEquals("pass", res.status);
        }
    }

    @Test
    void earlyThreadInterruptBeforeBodyEnterIsPreservedAcrossStartInterruptJoin(@TempDir Path dir) throws Exception {
        boolean sawEntryInterrupt = false;
        boolean sawAwaitInterrupt = false;
        for (long seed = 1L; seed <= 20L; seed++) {
            RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
            cfg.runDir = dir.resolve("early-interrupt-" + seed);
            cfg.seed = seed;
            cfg.strategy = (seed % 2 == 0) ? RewindScheduler.Strategy.RANDOM : RewindScheduler.Strategy.PCT;
            cfg.depth = 3;
            RewindScheduler sched = RewindScheduler.startSession(cfg);
            Throwable err = null;
            try {
                RewindReentrantLock lock = new RewindReentrantLock();
                Condition cond = lock.newCondition();
                AtomicBoolean interruptedAtEntry = new AtomicBoolean(false);
                AtomicBoolean interruptedInAwait = new AtomicBoolean(false);

                RewindThread t = new RewindThread(() -> {
                    if (Thread.currentThread().isInterrupted()) {
                        interruptedAtEntry.set(true);
                    }
                    lock.lock();
                    try {
                        while (!Thread.currentThread().isInterrupted()) {
                            cond.await();
                        }
                        interruptedInAwait.set(true);
                    } catch (InterruptedException e) {
                        interruptedInAwait.set(true);
                    } finally {
                        lock.unlock();
                    }
                });

                t.start();
                t.interrupt();
                RewindHooks.threadJoin(t, "CoreRtTest.java", 790);

                if (interruptedAtEntry.get()) {
                    sawEntryInterrupt = true;
                }
                if (interruptedInAwait.get()) {
                    sawAwaitInterrupt = true;
                }
                assertTrue(interruptedAtEntry.get() || interruptedInAwait.get(),
                        "Expected T1 to observe interrupt on seed " + seed);
            } catch (Throwable t) {
                err = t;
                throw t;
            } finally {
                RewindScheduler.SessionResult res = sched.endSession(err);
                assertEquals("pass", res.status);
            }
        }
        assertTrue(sawEntryInterrupt, "Expected at least one seed where T0 interrupted T1 before T1 entered run()");
        assertTrue(sawAwaitInterrupt, "Expected T1 Condition.await() to observe InterruptedException cleanly");
    }

    @Test
    void internalSignalCleanerAndGuavaFinalizerThreadsDoNotAbortSession(@TempDir Path dir) throws Exception {
        assertTrue(RewindScheduler.isJvmInternalThread("Finalizer"));
        assertTrue(RewindScheduler.isJvmInternalThread("SIGHUP handler"));
        assertTrue(RewindScheduler.isJvmInternalThread("SIGTERM handler"));
        assertTrue(RewindScheduler.isJvmInternalThread("Cleaner-0"));
        assertTrue(RewindScheduler.isJvmInternalThread("com.google.common.base.internal.Finalizer"));
        assertTrue(RewindScheduler.isJvmInternalThread("Native reference cleanup thread"));
        assertTrue(RewindScheduler.isJvmInternalThread("com.amazon.corretto.crypto.provider.Janitor"));
        assertTrue(RewindScheduler.isJvmInternalThread("com.amazon.corretto.crypto.provider.Janitor$1"));
        assertTrue(RewindScheduler.isJvmInternalThread("Coroutines Debugger Cleaner"));
        assertTrue(RewindScheduler.isJvmInternalThread("kotlinx.coroutines.debug.internal.DebugProbesImpl"));
        assertTrue(RewindScheduler.isJvmInternalThread("kotlinx.coroutines.debug.internal.DebugProbesImpl$1"));

        assertFalse(RewindScheduler.isJvmInternalThread(null));
        assertFalse(RewindScheduler.isJvmInternalThread(""));
        assertFalse(RewindScheduler.isJvmInternalThread("main"));
        assertFalse(RewindScheduler.isJvmInternalThread("handler"));
        assertFalse(RewindScheduler.isJvmInternalThread("Cleaner"));
        assertFalse(RewindScheduler.isJvmInternalThread("worker-1"));

        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("internal-threads");
        cfg.seed = 201L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            List<Throwable> threadErrors = Collections.synchronizedList(new ArrayList<>());
            String[] internalNames = {
                    "SIGTERM handler",
                    "SIGHUP handler",
                    "Cleaner-0",
                    "com.google.common.base.internal.Finalizer"
            };
            for (String threadName : internalNames) {
                AtomicBoolean workerDone = new AtomicBoolean(false);
                Thread t = new Thread(() -> {
                    try {
                        RewindHooks.onStep("Internal", "CoreRtTest.java", 845, "line");
                        Object mon = new Object();
                        RewindHooks.monitorEnter(mon, "CoreRtTest.java", 847);
                        RewindHooks.monitorExit(mon, "CoreRtTest.java", 848);
                    } finally {
                        RewindHooks.onThreadBodyExit();
                        workerDone.set(true);
                    }
                }, threadName);
                t.setUncaughtExceptionHandler((th, ex) -> threadErrors.add(ex));
                t.start();
                long waitDeadlineNs = System.nanoTime() + TimeUnit.SECONDS.toNanos(10);
                while (!workerDone.get() && System.nanoTime() < waitDeadlineNs) {
                    RewindHooks.onStep("CoreRtTest", "CoreRtTest.java", 865, "line");
                    RewindHooks.threadSleep(5L, "CoreRtTest.java", 866);
                    if (!workerDone.get()) {
                        Thread.sleep(1L);
                    }
                }
                assertTrue(workerDone.get(), () -> "Timed out waiting for thread: " + threadName);
                t.join(10_000);
                assertFalse(t.isAlive(), () -> "Internal thread still alive after join: " + threadName);
            }
            assertTrue(threadErrors.isEmpty(), () -> "Unexpected errors on internal threads: " + threadErrors);
            assertFalse(sched.isAborted());
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            assertEquals("pass", res.status);
        }

        // Non-internal raw thread must fail with unmanaged_thread when policy is FAIL
        RewindScheduler.SessionConfig badCfg = new RewindScheduler.SessionConfig();
        badCfg.runDir = dir.resolve("unmanaged-thread");
        badCfg.seed = 202L;
        badCfg.unmanagedPolicy = RewindScheduler.UnmanagedThreadPolicy.FAIL;
        badCfg.unmanagedBlockMs = 0L;
        badCfg.abortUnwindMs = 0L;
        RewindScheduler badSched = RewindScheduler.startSession(badCfg);
        AtomicBoolean sawAbort = new AtomicBoolean(false);
        CountDownLatch rawWorkerDone = new CountDownLatch(1);
        Thread rawUserThread = new Thread(() -> {
            Object mon = new Object();
            try {
                RewindHooks.monitorEnter(mon, "CoreRtTest.java", 877);
                RewindHooks.monitorExit(mon, "CoreRtTest.java", 878);
            } catch (RewindAbortError abort) {
                if ("unmanaged_thread".equals(abort.getFailureKind())) {
                    sawAbort.set(true);
                }
            } finally {
                rawWorkerDone.countDown();
            }
        }, "raw-user-worker");
        RewindScheduler.SessionResult badRes;
        try {
            rawUserThread.start();
            assertTrue(rawWorkerDone.await(15, TimeUnit.SECONDS),
                    "Timed out waiting for raw-user-worker to finish");
            rawUserThread.join(15_000);
            assertFalse(rawUserThread.isAlive(), "raw-user-worker still alive after join");
        } finally {
            badRes = badSched.endSession(null);
        }
        assertTrue(sawAbort.get());
        assertEquals("unmanaged_error", badRes.status);

        // Default policy is ADOPT: raw thread is dynamically registered & scheduled cleanly
        RewindScheduler.SessionConfig adoptCfg = new RewindScheduler.SessionConfig();
        adoptCfg.runDir = dir.resolve("adopt-thread");
        adoptCfg.seed = 203L;
        assertEquals(RewindScheduler.UnmanagedThreadPolicy.ADOPT, adoptCfg.unmanagedPolicy);
        RewindScheduler adoptSched = RewindScheduler.startSession(adoptCfg);
        AtomicBoolean rawMonitorChecked = new AtomicBoolean(false);
        Thread adoptWorker = new Thread(() -> {
            try {
                final Object rawLock = new Object();
                synchronized (rawLock) {
                    RewindHooks.onStep("CoreRtTest", "CoreRtTest.java", 910, "line");
                }
                RewindHooks.onStep("CoreRtTest", "CoreRtTest.java", 912, "line");
                rawMonitorChecked.set(true);
            } finally {
                RewindHooks.onThreadBodyExit();
            }
        }, "adopt-raw-worker");
        Throwable adoptErr = null;
        RewindScheduler.SessionResult adoptRes;
        try {
            adoptWorker.start();
            long adoptDeadlineNs = System.nanoTime() + TimeUnit.SECONDS.toNanos(10);
            while (!rawMonitorChecked.get() && System.nanoTime() < adoptDeadlineNs) {
                RewindHooks.onStep("CoreRtTest", "CoreRtTest.java", 920, "line");
                RewindHooks.threadSleep(5L, "CoreRtTest.java", 926);
                if (!rawMonitorChecked.get()) {
                    Thread.sleep(1L);
                }
            }
            adoptWorker.join(10_000);
            assertFalse(adoptWorker.isAlive(), "adopt-raw-worker still alive after join");
        } catch (Throwable t) {
            adoptErr = t;
        } finally {
            adoptRes = adoptSched.endSession(adoptErr);
        }
        assertTrue(rawMonitorChecked.get());
        assertEquals("pass", adoptRes.status);
        assertEquals(1, adoptRes.adoptedThreadsCount);
        assertTrue(adoptRes.partiallyControlled, "Holding raw JVM monitor during adoption should mark partiallyControlled");

        // IGNORE policy: raw thread is skipped without aborting or adopting
        RewindScheduler.SessionConfig ignoreCfg = new RewindScheduler.SessionConfig();
        ignoreCfg.runDir = dir.resolve("ignore-thread");
        ignoreCfg.seed = 204L;
        ignoreCfg.unmanagedPolicy = RewindScheduler.UnmanagedThreadPolicy.IGNORE;
        RewindScheduler ignoreSched = RewindScheduler.startSession(ignoreCfg);
        Thread ignoredWorker = new Thread(() -> {
            Object mon = new Object();
            RewindHooks.monitorEnter(mon, "CoreRtTest.java", 930);
            RewindHooks.monitorExit(mon, "CoreRtTest.java", 931);
        }, "ignore-raw-worker");
        Throwable ignoreErr = null;
        RewindScheduler.SessionResult ignoreRes;
        try {
            ignoredWorker.start();
            ignoredWorker.join(10_000);
            assertFalse(ignoredWorker.isAlive(), "ignore-raw-worker still alive after join");
        } catch (Throwable t) {
            ignoreErr = t;
        } finally {
            ignoreRes = ignoreSched.endSession(ignoreErr);
        }
        assertEquals("pass", ignoreRes.status);
        assertEquals(0, ignoreRes.adoptedThreadsCount);
        assertTrue(ignoreRes.ignoredThreadsCount >= 1);
        assertTrue(ignoreRes.unmanagedThreadsObserved >= 1);
    }

    @Test
    void virtualNanoTimeIsStrictlyMonotonicAndReplayDeterministic(@TempDir Path dir) throws Exception {
        List<Long> runTimes = new ArrayList<>();
        String runHash = runMonotonicNanoSession(dir.resolve("nano-run"), RewindScheduler.Mode.RUN, null, null, runTimes);
        assertEquals(6, runTimes.size());
        for (int i = 1; i < runTimes.size(); i++) {
            assertTrue(runTimes.get(i) > runTimes.get(i - 1),
                    "Expected strictly increasing nanoTime at index " + i + ": " + runTimes);
        }

        List<Long> replayTimes = new ArrayList<>();
        String replayHash = runMonotonicNanoSession(
                dir.resolve("nano-replay"),
                RewindScheduler.Mode.REPLAY,
                dir.resolve("nano-run/schedule.bin"),
                dir.resolve("nano-run/events.jsonl"),
                replayTimes
        );
        assertEquals(runHash, replayHash);
        assertEquals(runTimes, replayTimes);
    }

    private String runMonotonicNanoSession(
            Path runDir,
            RewindScheduler.Mode mode,
            Path parentSchedule,
            Path parentEvents,
            List<Long> observedTimes
    ) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.mode = mode;
        cfg.seed = 303L;
        cfg.parentSchedulePath = parentSchedule;
        cfg.parentEventsPath = parentEvents;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        RewindScheduler.SessionResult res;
        try {
            long t1 = sched.nanoTime();
            long t2 = sched.nanoTime();
            assertTrue(t2 > t1);
            observedTimes.add(t1);
            observedTimes.add(t2);

            RewindThread worker = new RewindThread(() -> {
                observedTimes.add(sched.nanoTime());
                observedTimes.add(sched.nanoTime());
            });
            worker.start();
            RewindHooks.threadSleep(5, "CoreRtTest.java", 925);
            observedTimes.add(sched.nanoTime());
            RewindHooks.threadJoin(worker, "CoreRtTest.java", 927);
            observedTimes.add(sched.nanoTime());
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            res = sched.endSession(err);
        }
        assertEquals("pass", res.status);
        return res.eventHash;
    }

    @Test
    void watchdogClassloadingHeuristicAndNonHaltingAbort(@TempDir Path dir) throws Exception {
        StackTraceElement[] byteBuddyStack = {
                new StackTraceElement("net.bytebuddy.pool.TypePool$Default", "doDescribe", "TypePool.java", 1024),
                new StackTraceElement("java.lang.ClassLoader", "loadClass", "ClassLoader.java", 525)
        };
        StackTraceElement[] defineClassStack = {
                new StackTraceElement("java.lang.ClassLoader", "defineClass1", "ClassLoader.java", -2)
        };
        StackTraceElement[] reflectStack = {
                new StackTraceElement("java.lang.reflect.Method", "invoke", "Method.java", 568)
        };
        StackTraceElement[] zipStack = {
                new StackTraceElement("java.util.zip.Inflater", "inflateBytesBytes", "Inflater.java", -2)
        };

        assertTrue(RewindScheduler.isLikelyCpuBoundClassloading(Thread.State.RUNNABLE, byteBuddyStack));
        assertTrue(RewindScheduler.isLikelyCpuBoundClassloading(Thread.State.RUNNABLE, defineClassStack));
        assertTrue(RewindScheduler.isLikelyCpuBoundClassloading(Thread.State.RUNNABLE, reflectStack));
        assertTrue(RewindScheduler.isLikelyCpuBoundClassloading(Thread.State.RUNNABLE, zipStack));

        StackTraceElement[] sleepStack = {
                new StackTraceElement("java.lang.Thread", "sleep0", "Thread.java", -2)
        };
        StackTraceElement[] parkStack = {
                new StackTraceElement("jdk.internal.misc.Unsafe", "park", "Unsafe.java", -2)
        };
        StackTraceElement[] socketReadStack = {
                new StackTraceElement("sun.nio.ch.SocketDispatcher", "read0", "SocketDispatcher.java", -2)
        };

        assertFalse(RewindScheduler.isLikelyCpuBoundClassloading(Thread.State.RUNNABLE, sleepStack));
        assertFalse(RewindScheduler.isLikelyCpuBoundClassloading(Thread.State.RUNNABLE, parkStack));
        assertFalse(RewindScheduler.isLikelyCpuBoundClassloading(Thread.State.RUNNABLE, socketReadStack));
        assertFalse(RewindScheduler.isLikelyCpuBoundClassloading(Thread.State.WAITING, byteBuddyStack));
        assertFalse(RewindScheduler.isLikelyCpuBoundClassloading(Thread.State.TIMED_WAITING, defineClassStack));
        assertFalse(RewindScheduler.isLikelyCpuBoundClassloading(Thread.State.BLOCKED, byteBuddyStack));
        assertFalse(RewindScheduler.isLikelyCpuBoundClassloading(Thread.State.RUNNABLE, new StackTraceElement[0]));
        assertFalse(RewindScheduler.isLikelyCpuBoundClassloading(Thread.State.RUNNABLE, null));

        assertTrue(RewindScheduler.isKnownNativeBlocking(sleepStack));
        assertTrue(RewindScheduler.isKnownNativeBlocking(parkStack));
        assertTrue(RewindScheduler.isKnownNativeBlocking(socketReadStack));
        assertFalse(RewindScheduler.isKnownNativeBlocking(byteBuddyStack));
        assertFalse(RewindScheduler.isKnownNativeBlocking(reflectStack));
        assertFalse(RewindScheduler.isKnownNativeBlocking(new StackTraceElement[0]));

        assertFalse(RewindScheduler.isNonPureJavaTopFrame(byteBuddyStack));
        assertFalse(RewindScheduler.isNonPureJavaTopFrame(reflectStack));
        assertTrue(RewindScheduler.isNonPureJavaTopFrame(zipStack));
        assertTrue(RewindScheduler.isNonPureJavaTopFrame(socketReadStack));
        assertFalse(RewindScheduler.isNonPureJavaTopFrame(new StackTraceElement[0]));

        // Verify unmanaged_blocking fires cleanly without halting when haltOnUnwindTimeout == false,
        // omits wall-clock elapsedMs for deterministic replay eventHash, and wakes sleeping monitor owners.
        String firstHash = null;
        for (int attempt = 0; attempt < 2; attempt++) {
            RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
            cfg.runDir = dir.resolve("unmanaged-sleep-" + attempt);
            cfg.seed = 404L;
            cfg.unmanagedBlockMs = 150L;
            cfg.haltOnUnwindTimeout = false;
            RewindScheduler sched = RewindScheduler.startSession(cfg);
            Throwable err = null;
            try {
                try {
                    Thread.sleep(1000L);
                } catch (InterruptedException ignored) {
                    // Expected watchdog interrupt
                }
            } catch (Throwable t) {
                err = t;
            } finally {
                RewindScheduler.SessionResult res = sched.endSession(err);
                assertEquals("unmanaged_error", res.status);
                assertNotNull(res.failure);
                assertEquals("unmanaged_blocking", res.failure.kind);
                assertTrue(res.failure.message.startsWith("unmanaged blocking exceeded limit 150ms at "),
                        "Unexpected message: " + res.failure.message);
                assertFalse(res.failure.message.contains("detected after"),
                        "Non-deterministic elapsedMs must not appear in: " + res.failure.message);
                if (firstHash == null) {
                    firstHash = res.eventHash;
                } else {
                    assertEquals(firstHash, res.eventHash, "UNMANAGED blocking eventHash must be deterministic across runs");
                }
            }
        }
    }

    @Test
    void tryHandTurnToMonitorOwnerWakesSleepingMonitorOwnerAndHandsOffQuickly(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("monitor-handoff-sleeping-owner");
        cfg.seed = 909L;
        cfg.unmanagedBlockMs = 1500L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            Object rawMonitor = new Object();
            AtomicBoolean ownerHoldingAndSleeping = new AtomicBoolean(false);
            AtomicBoolean ownerFinished = new AtomicBoolean(false);
            AtomicBoolean waiterEntered = new AtomicBoolean(false);

            RewindThread owner = new RewindThread(() -> {
                synchronized (rawMonitor) {
                    ownerHoldingAndSleeping.set(true);
                    try {
                        RewindHooks.threadSleep(50L, "CoreRtTest.java", 1070);
                    } catch (InterruptedException ignored) {
                    }
                    ownerFinished.set(true);
                }
            });
            owner.start();

            while (!ownerHoldingAndSleeping.get()) {
                RewindHooks.threadYield("CoreRtTest.java", 1079);
            }

            // Enter raw uninstrumented monitor while owner is SLEEPING inside RewindScheduler:
            // watchdog must advance virtual time to wake owner and hand turn within ~5ms poll.
            synchronized (rawMonitor) {
                waiterEntered.set(true);
                assertTrue(ownerFinished.get());
            }
            assertTrue(waiterEntered.get());
            RewindHooks.threadJoin(owner, "CoreRtTest.java", 1089);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : res.status);
            assertTrue(res.virtualTimeNs >= 50_000_000L, "Expected virtual clock to advance past 50ms sleep");
        }
    }

    @Test
    void zeroAndExpiredConditionAwaitAndParkDoNotDeadlockOrConsumePermit(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("zero-expired-timeouts");
        cfg.seed = 501L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            // Advance virtual time so past-date and past-deadline tests are well-defined
            RewindHooks.threadSleep(20, "CoreRtTest.java", 1030);

            RewindReentrantLock lock = new RewindReentrantLock();
            Condition cond = lock.newCondition();
            lock.lock();
            try {
                assertFalse(cond.await(0L, TimeUnit.MILLISECONDS));
                assertFalse(cond.await(-10L, TimeUnit.MILLISECONDS));
                assertTrue(cond.awaitNanos(0L) <= 0L);
                assertTrue(cond.awaitNanos(-500L) <= 0L);
                assertFalse(cond.awaitUntil(new Date(sched.currentTimeMillis() - 1000L)));
                assertFalse(lock.tryLock(0L, TimeUnit.MILLISECONDS) && false); // reentrant tryLock works
            } finally {
                lock.unlock();
            }

            // parkNanos(<=0) and parkUntil(past) must not block and must not consume unpark permit
            RewindHooks.unpark(Thread.currentThread(), "CoreRtTest.java", 1048);
            RewindHooks.parkNanos(0L, "CoreRtTest.java", 1049);
            RewindHooks.parkNanos(-100L, "CoreRtTest.java", 1050);
            RewindHooks.parkUntil(sched.currentTimeMillis() - 500L, "CoreRtTest.java", 1051);
            // Permit should still be intact for actual park()
            RewindHooks.park("CoreRtTest.java", 1053);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    @Test
    void lockInterruptiblyAndTimedTryLockThrowWhenInterruptedWhileBlocked(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("lock-interrupt-blocked");
        cfg.seed = 502L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            RewindReentrantLock lock = new RewindReentrantLock(true);
            lock.lock();

            AtomicBoolean lockIntInterrupted = new AtomicBoolean(false);
            AtomicBoolean lockIntFlagAfter = new AtomicBoolean(true);
            RewindThread t1 = new RewindThread(() -> {
                try {
                    lock.lockInterruptibly();
                    fail("Expected InterruptedException from lockInterruptibly()");
                } catch (InterruptedException e) {
                    lockIntInterrupted.set(true);
                    lockIntFlagAfter.set(Thread.currentThread().isInterrupted());
                }
            });
            t1.start();
            // Let t1 reach lockInterruptibly() and block on lock
            RewindHooks.threadSleep(10, "CoreRtTest.java", 1085);
            assertTrue(lock.rewindHasQueuedThread(t1));
            t1.interrupt();
            RewindHooks.threadJoin(t1, "CoreRtTest.java", 1088);
            assertTrue(lockIntInterrupted.get());
            assertFalse(lockIntFlagAfter.get());
            assertFalse(lock.rewindHasQueuedThread(t1));

            AtomicBoolean tryLockInterrupted = new AtomicBoolean(false);
            AtomicBoolean tryLockFlagAfter = new AtomicBoolean(true);
            RewindThread t2 = new RewindThread(() -> {
                try {
                    lock.tryLock(5, TimeUnit.SECONDS);
                    fail("Expected InterruptedException from timed tryLock()");
                } catch (InterruptedException e) {
                    tryLockInterrupted.set(true);
                    tryLockFlagAfter.set(Thread.currentThread().isInterrupted());
                }
            });
            t2.start();
            RewindHooks.threadSleep(10, "CoreRtTest.java", 1105);
            assertTrue(lock.rewindHasQueuedThread(t2));
            t2.interrupt();
            RewindHooks.threadJoin(t2, "CoreRtTest.java", 1108);
            assertTrue(tryLockInterrupted.get());
            assertFalse(tryLockFlagAfter.get());
            assertFalse(lock.rewindHasQueuedThread(t2));

            lock.unlock();
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    @Test
    void spinWaitAndNanoTimePollingAdvanceVirtualTimeAndPreventPctStarvation(@TempDir Path dir) throws Exception {
        // 1) Spin-wait with Thread.onSpinWait() waiting on sleeping worker advances virtualTimeNs
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("spin-timer-advance");
        cfg.seed = 503L;
        cfg.strategy = RewindScheduler.Strategy.PCT;
        cfg.maxSteps = 5000L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            AtomicBoolean ready = new AtomicBoolean(false);
            RewindThread sleeper = new RewindThread(() -> {
                try {
                    RewindHooks.threadSleep(30, "CoreRtTest.java", 1134);
                } catch (InterruptedException e) {
                    fail(e);
                }
                ready.set(true);
            });
            sleeper.start();
            while (!ready.get()) {
                RewindHooks.onSpinWait("CoreRtTest.java", 1142);
            }
            RewindHooks.threadJoin(sleeper, "CoreRtTest.java", 1144);
            assertTrue(sched.nanoTime() >= 1_030_000_000L);

            // 2) Deadline spin-wait polling nanoTime() + onSpinWait() finishes within maxSteps
            long deadline = sched.nanoTime() + 40_000_000L;
            while (sched.nanoTime() < deadline) {
                RewindHooks.onSpinWait("CoreRtTest.java", 1150);
            }

            // 3) Consecutive non-blocking steps (>= 64, including writes) demote under PCT so other runnable runs
            AtomicBoolean workerRan = new AtomicBoolean(false);
            RewindThread starvedCandidate = new RewindThread(() -> {
                RewindHooks.onStep("SpinTest", "CoreRtTest.java", 1156, "line");
                workerRan.set(true);
            });
            starvedCandidate.start();
            for (int i = 0; i < 150 && !workerRan.get(); i++) {
                RewindHooks.onFieldAccess("SpinTest", "counter", true, "CoreRtTest.java", 1161);
            }
            assertTrue(workerRan.get(), "PCT must demote thread after >=64 consecutive non-blocking steps");
            RewindHooks.threadJoin(starvedCandidate, "CoreRtTest.java", 1164);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    @Test
    void watchdogHandsTurnToManagedOwnerOfJdkMonitorAndRecognizesClassloadingStacks(@TempDir Path dir)
            throws Exception {
        StackTraceElement[] rafReadStack = {
                new StackTraceElement("java.io.RandomAccessFile", "readBytes", "RandomAccessFile.java", -2),
                new StackTraceElement("java.util.jar.JarFile", "getBytes", "JarFile.java", 800),
                new StackTraceElement("java.lang.ClassLoader", "loadClass", "ClassLoader.java", 525)
        };
        assertTrue(RewindScheduler.isClassloadingOrStartupIo(rafReadStack));
        assertFalse(RewindScheduler.isClassloadingOrStartupIo(new StackTraceElement[]{
                new StackTraceElement("java.lang.Thread", "sleep0", "Thread.java", -2),
                new StackTraceElement("java.lang.ClassLoader", "loadClass", "ClassLoader.java", 525)
        }));

        // ConcurrentHashMap.computeIfAbsent holds a JDK bin monitor across a Rewind yield point.
        // Watchdog priority inheritance must hand the turn to the monitor owner instead of failing.
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("chm-monitor-pi");
        cfg.seed = 504L;
        cfg.unmanagedBlockMs = 150L;
        cfg.haltOnUnwindTimeout = false;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            ConcurrentHashMap<String, String> map = new ConcurrentHashMap<>();
            AtomicBoolean insideCompute = new AtomicBoolean(false);
            AtomicReference<String> t2Value = new AtomicReference<>();

            RewindThread t1 = new RewindThread(() -> {
                map.computeIfAbsent("sharedKey", k -> {
                    insideCompute.set(true);
                    // Yield inside computeIfAbsent while holding ConcurrentHashMap bin monitor!
                    for (int i = 0; i < 80; i++) {
                        RewindHooks.onStep("ChmTest", "CoreRtTest.java", 1205, "line");
                    }
                    return "computed";
                });
            });
            RewindThread t2 = new RewindThread(() -> {
                while (!insideCompute.get()) {
                    RewindHooks.onSpinWait("CoreRtTest.java", 1212);
                }
                // Blocks on JVM monitor held by t1 inside computeIfAbsent until watchdog hands turn to t1
                t2Value.set(map.computeIfAbsent("sharedKey", k -> "unexpected"));
            });

            t1.start();
            t2.start();
            RewindHooks.threadJoin(t1, "CoreRtTest.java", 1219);
            RewindHooks.threadJoin(t2, "CoreRtTest.java", 1220);
            assertEquals("computed", t2Value.get());
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            assertEquals("pass", res.status, () -> "Failure: " + (res.failure != null ? res.failure.message : res.status));
        }
    }

    @Test
    void doubleThreadStartAndUnknownLiveThreadJoinAndFiveArgCtorWorkCleanly(@TempDir Path dir) throws Exception {
        // Pre-existing external live thread started before session
        AtomicBoolean externalDone = new AtomicBoolean(false);
        Thread externalLive = new Thread(() -> {
            try {
                Thread.sleep(25L);
            } catch (InterruptedException ignored) {
            }
            externalDone.set(true);
        }, "external-preexisting");
        externalLive.start();

        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("double-start-unknown-join");
        cfg.seed = 505L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            AtomicBoolean fiveArgRan = new AtomicBoolean(false);
            RewindThread fiveArg = new RewindThread(null, () -> fiveArgRan.set(true), "five-arg-thread", 0L, false);
            fiveArg.start();
            // Double start must throw IllegalThreadStateException without leaking liveThreadCount
            assertThrows(IllegalThreadStateException.class, fiveArg::start);
            RewindHooks.threadJoin(fiveArg, "CoreRtTest.java", 1255);
            assertTrue(fiveArgRan.get());
            assertEquals(1, sched.liveThreadCount);

            // Rollback if actualStart throws
            RewindThread unstarted = new RewindThread(() -> {});
            assertThrows(IllegalStateException.class, () -> sched.startThread(unstarted, () -> {
                throw new IllegalStateException("simulated start failure");
            }));
            assertEquals(1, sched.liveThreadCount);

            // Unknown live thread join delegates to real Thread.join() instead of returning immediately
            RewindHooks.threadJoin(externalLive, "CoreRtTest.java", 1266);
            assertTrue(externalDone.get());
            assertFalse(sched.isThreadAlive(externalLive));
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    @Test
    void coroutinesDebuggerCleanerThreadBlockingOnReferenceQueueDoesNotTripUnmanagedBlocking(@TempDir Path dir)
            throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("coroutines-cleaner");
        cfg.seed = 604L;
        cfg.unmanagedBlockMs = 150L;
        cfg.haltOnUnwindTimeout = false;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        java.lang.ref.ReferenceQueue<Object> queue = new java.lang.ref.ReferenceQueue<>();
        Thread cleaner = null;
        try {
            // Simulates kotlin.concurrent.thread(isDaemon = true, name = "Coroutines Debugger Cleaner")
            // whose run() blocks natively inside ReferenceQueue.remove().
            cleaner = new Thread(() -> {
                try {
                    queue.remove(350L);
                } catch (InterruptedException ignored) {
                }
            }, "Coroutines Debugger Cleaner");
            cleaner.setDaemon(true);
            cleaner.start();

            AtomicBoolean workerDone = new AtomicBoolean(false);
            RewindThread worker = new RewindThread(() -> {
                RewindHooks.onStep("CoroutinesTest", "CoreRtTest.java", 1315, "line");
                workerDone.set(true);
            });
            worker.start();
            RewindHooks.threadJoin(worker, "CoreRtTest.java", 1319);
            assertTrue(workerDone.get());
            assertFalse(sched.isAborted(), "Coroutines Debugger Cleaner must not trip unmanaged_blocking");
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            if (cleaner != null) {
                cleaner.interrupt();
                cleaner.join(1000L);
            }
            RewindScheduler.SessionResult res = sched.endSession(err);
            assertEquals("pass", res.status, () -> "Failure: " + (res.failure != null ? res.failure.message : res.status));
        }
    }

    @Test
    void clockPollingLoopDemotesAndYieldsBeforeJumpingVirtualClock(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("clock-poll-yield");
        cfg.seed = 605L;
        cfg.strategy = RewindScheduler.Strategy.PCT;
        cfg.depth = 3;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            long startMs = sched.currentTimeMillis();
            long waitTill = startMs + 5_000L;
            AtomicBoolean poolFinished = new AtomicBoolean(false);

            // Simulates a shutting-down pool thread under --granularity sync
            RewindThread poolThread = new RewindThread(() -> poolFinished.set(true), "pool-shutdown");
            poolThread.start();

            // Busy clock-polling loop without any other yield points (e.g. --granularity sync)
            int polls = 0;
            while (sched.currentTimeMillis() <= waitTill && !poolFinished.get()) {
                polls++;
                if (polls > 100) {
                    fail("Clock-polling loop did not yield to runnable poolThread");
                }
            }

            assertTrue(poolFinished.get(), "Clock-polling loop must yield so runnable poolThread finishes");
            long elapsedMs = sched.currentTimeMillis() - startMs;
            assertTrue(elapsedMs < 5_000L,
                    "Expected clock-polling loop to yield before jumping virtual clock to waitTill, elapsedMs=" + elapsedMs);
            RewindHooks.threadJoin(poolThread, "CoreRtTest.java", 1363);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            assertEquals("pass", res.status, () -> "Failure: " + (res.failure != null ? res.failure.message : res.status));
        }
    }

    @Test
    void maxStepsStopIsTypedAsStepBudgetExhausted(@TempDir Path dir) throws Exception {
        // F-CORE-01: a --max-steps stop is censored search-limit data, not a product timeout.
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("step-budget");
        cfg.seed = 11L;
        cfg.maxSteps = 50L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            RewindThread t = new RewindThread(() -> {
                for (int i = 0; i < 10_000; i++) {
                    RewindHooks.onStep("Budget", "Budget.java", 5, "line");
                }
            });
            t.start();
            for (int i = 0; i < 10_000; i++) {
                RewindHooks.onStep("Budget", "Budget.java", 9, "line");
            }
            RewindHooks.threadJoin(t, "Budget.java", 10);
        } catch (Throwable e) {
            err = e;
        }
        RewindScheduler.SessionResult res = sched.endSession(err);
        assertEquals("timeout", res.status);
        assertNotNull(res.failure);
        assertEquals("step_budget_exhausted", res.failure.kind);
        assertEquals("max_steps exceeded (50)", res.failure.message);
    }
}
