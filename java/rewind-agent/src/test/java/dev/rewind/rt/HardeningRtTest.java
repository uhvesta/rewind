package dev.rewind.rt;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import java.io.IOException;
import java.io.InterruptedIOException;
import java.io.PipedInputStream;
import java.io.PipedOutputStream;
import java.lang.ref.Cleaner;
import java.lang.ref.Reference;
import java.lang.ref.ReferenceQueue;
import java.lang.ref.WeakReference;
import java.lang.reflect.Method;
import java.nio.ByteBuffer;
import java.nio.channels.Pipe;
import java.nio.channels.SelectionKey;
import java.nio.channels.Selector;
import java.nio.file.Files;
import java.nio.file.Path;
import java.time.Clock;
import java.time.Duration;
import java.time.Instant;
import java.util.ArrayList;
import java.util.Collection;
import java.util.Iterator;
import java.util.List;
import java.util.NoSuchElementException;
import java.util.concurrent.Callable;
import java.util.concurrent.CancellationException;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.DelayQueue;
import java.util.concurrent.Delayed;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.Future;
import java.util.concurrent.FutureTask;
import java.util.concurrent.Phaser;
import java.util.concurrent.ScheduledFuture;
import java.util.concurrent.ThreadFactory;
import java.util.concurrent.ThreadPoolExecutor;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicLongArray;
import java.util.concurrent.atomic.AtomicReference;
import java.util.concurrent.locks.Condition;
import java.util.concurrent.locks.Lock;
import java.util.concurrent.locks.ReadWriteLock;
import java.util.concurrent.locks.StampedLock;

import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.Label;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;

import static org.junit.jupiter.api.Assertions.*;

class HardeningRtTest {

    @Test
    void weakIdentityMapsDoNotPinSynchronizedLockedOrHashedObjectsAcrossGc(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("weak-gc");
        cfg.seed = 5L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            WeakReference<Object> monRef = useAndDropMonitor(sched);
            WeakReference<RewindReentrantLock> lockRef = useAndDropLockAndCondition();
            WeakReference<Object> hashRef = useAndDropIdentityHash(sched);

            for (int i = 0; i < 15 && (monRef.get() != null || lockRef.get() != null || hashRef.get() != null); i++) {
                System.gc();
                Thread.sleep(20L);
                // Trigger map access so ReferenceQueue entries are expunged
                sched.identityHashCode(new Object());
            }

            assertNull(monRef.get(), "VirtualMonitor map must not strongly pin synchronized objects");
            assertNull(lockRef.get(), "VirtualLock/Condition maps must not strongly pin lock objects");
            assertNull(hashRef.get(), "identityHashes map must not strongly pin hashed objects");
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    private static WeakReference<Object> useAndDropMonitor(RewindScheduler sched) {
        Object obj = new Object();
        sched.monitorEnter(obj, "HardeningRtTest.java:56");
        sched.monitorExit(obj, "HardeningRtTest.java:57");
        return new WeakReference<>(obj);
    }

    private static WeakReference<RewindReentrantLock> useAndDropLockAndCondition() {
        RewindReentrantLock lock = new RewindReentrantLock();
        Condition cond = lock.newCondition();
        lock.lock();
        try {
            cond.signalAll();
        } finally {
            lock.unlock();
        }
        return new WeakReference<>(lock);
    }

    private static WeakReference<Object> useAndDropIdentityHash(RewindScheduler sched) {
        Object obj = new Object();
        assertTrue(sched.identityHashCode(obj) > 0);
        return new WeakReference<>(obj);
    }

    private static final class ContextAwareScheduledPool extends RewindScheduledThreadPoolExecutor {
        final ThreadLocal<String> context;
        final AtomicInteger scheduleRunnableCalls = new AtomicInteger(0);
        final AtomicInteger scheduleCallableCalls = new AtomicInteger(0);

        ContextAwareScheduledPool(int corePoolSize, ThreadLocal<String> context) {
            super(corePoolSize);
            this.context = context;
        }

        @Override
        public ScheduledFuture<?> schedule(Runnable command, long delay, TimeUnit unit) {
            scheduleRunnableCalls.incrementAndGet();
            String captured = context.get();
            return super.schedule(() -> {
                String prev = context.get();
                context.set(captured);
                try {
                    command.run();
                } finally {
                    if (prev == null) context.remove();
                    else context.set(prev);
                }
            }, delay, unit);
        }

        @Override
        public <V> ScheduledFuture<V> schedule(Callable<V> callable, long delay, TimeUnit unit) {
            scheduleCallableCalls.incrementAndGet();
            String captured = context.get();
            return super.schedule(() -> {
                String prev = context.get();
                context.set(captured);
                try {
                    return callable.call();
                } finally {
                    if (prev == null) context.remove();
                    else context.set(prev);
                }
            }, delay, unit);
        }
    }

    @Test
    void scheduledThreadPoolExecutorExecuteAndSubmitDelegateToScheduleForSubclassContextPropagation(@TempDir Path dir)
            throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("stpe-delegate");
        cfg.seed = 11L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            ThreadLocal<String> ctx = new ThreadLocal<>();
            ContextAwareScheduledPool pool = new ContextAwareScheduledPool(1, ctx);
            List<String> observed = new ArrayList<>();
            RewindCountDownLatch execDone = new RewindCountDownLatch(1);

            ctx.set("req-1");
            pool.execute(() -> {
                observed.add("exec:" + ctx.get());
                execDone.countDown();
            });
            execDone.await();

            ctx.set("req-2");
            Future<?> f1 = pool.submit(() -> {
                observed.add("submitRun:" + ctx.get());
            });
            f1.get();

            ctx.set("req-3");
            Future<String> f2 = pool.submit(() -> {
                observed.add("submitRunRes:" + ctx.get());
            }, "ok");
            assertEquals("ok", f2.get());

            ctx.set("req-4");
            Future<String> f3 = pool.submit(() -> "submitCall:" + ctx.get());
            observed.add(f3.get());
            ctx.remove();

            assertEquals(List.of("exec:req-1", "submitRun:req-2", "submitRunRes:req-3", "submitCall:req-4"), observed);
            assertEquals(2, pool.scheduleRunnableCalls.get());
            assertEquals(2, pool.scheduleCallableCalls.get());
            pool.shutdown();
            assertTrue(pool.awaitTermination(2, TimeUnit.SECONDS));
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            if (err == null) {
                assertEquals("pass", res.status);
            }
        }
    }

    @Test
    void selectorSelectReleasesSchedulerTurnCooperativelyWithoutHanging(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("selector-coop");
        cfg.seed = 23L;
        cfg.unmanagedBlockMs = 300L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        Pipe pipe = Pipe.open();
        try (Selector selector = Selector.open();
             Pipe.SourceChannel source = pipe.source();
             Pipe.SinkChannel sink = pipe.sink()) {
            source.configureBlocking(false);
            source.register(selector, SelectionKey.OP_READ);

            AtomicInteger selectedCount = new AtomicInteger(0);
            AtomicBoolean wokenResultZeroOk = new AtomicBoolean(false);
            RewindCountDownLatch readyToSelect = new RewindCountDownLatch(1);

            // T1 calls blocking selectorSelect() while T0 is alive; T1 must yield turn so T0 can wake and write!
            RewindThread loopThread = new RewindThread(() -> {
                try {
                    readyToSelect.countDown();
                    int wokenKeys = RewindHooks.selectorSelect(selector, "HardeningRtTest.java", 180);
                    wokenResultZeroOk.set(wokenKeys >= 0);

                    int dataKeys = RewindHooks.selectorSelect(selector, 5000L, "HardeningRtTest.java", 183);
                    selectedCount.set(dataKeys);
                    selector.selectedKeys().clear();
                } catch (Throwable t) {
                    fail(t);
                }
            });
            loopThread.start();
            readyToSelect.await();

            // Wake selector via RewindHooks.selectorWakeup, then send a byte down the pipe
            RewindHooks.threadSleep(5L, "HardeningRtTest.java", 193);
            RewindHooks.selectorWakeup(selector);
            RewindHooks.threadSleep(5L, "HardeningRtTest.java", 195);
            sink.write(ByteBuffer.wrap(new byte[]{42}));

            RewindHooks.threadJoin(loopThread, "HardeningRtTest.java", 198);
            assertTrue(wokenResultZeroOk.get());
            assertEquals(1, selectedCount.get());
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    @Test
    void recordEventsPropertySupportsNeverAndOnFailureModes(@TempDir Path dir) throws Exception {
        String prev = System.getProperty("rewind.recordEvents");
        try {
            // 1) never: no events.jsonl on pass or fail
            System.setProperty("rewind.recordEvents", "never");
            Path neverPassDir = dir.resolve("never-pass");
            RewindScheduler.SessionConfig cfgNever = new RewindScheduler.SessionConfig();
            cfgNever.runDir = neverPassDir;
            RewindScheduler s1 = RewindScheduler.startSession(cfgNever);
            RewindScheduler.SessionResult r1 = s1.endSession(null);
            assertEquals("pass", r1.status);
            assertEquals(0L, r1.eventCount);
            assertFalse(Files.exists(neverPassDir.resolve("events.jsonl")));

            // 2) onFailure + pass: no events.jsonl written on disk, but eventCount/hash populated
            System.setProperty("rewind.recordEvents", "onFailure");
            Path onFailPassDir = dir.resolve("onfail-pass");
            RewindScheduler.SessionConfig cfgPass = new RewindScheduler.SessionConfig();
            cfgPass.runDir = onFailPassDir;
            RewindScheduler s2 = RewindScheduler.startSession(cfgPass);
            s2.identityHashCode(new Object());
            RewindScheduler.SessionResult r2 = s2.endSession(null);
            assertEquals("pass", r2.status);
            assertTrue(r2.eventCount >= 2L);
            assertFalse(r2.eventHash.isEmpty());
            assertFalse(Files.exists(onFailPassDir.resolve("events.jsonl")));

            // 3) onFailure + failure: events.jsonl IS written on disk
            Path onFailFailDir = dir.resolve("onfail-fail");
            RewindScheduler.SessionConfig cfgFail = new RewindScheduler.SessionConfig();
            cfgFail.runDir = onFailFailDir;
            RewindScheduler s3 = RewindScheduler.startSession(cfgFail);
            RewindScheduler.SessionResult r3 = s3.endSession(new AssertionError("boom"));
            assertEquals("fail", r3.status);
            Path eventsFile = onFailFailDir.resolve("events.jsonl");
            assertTrue(Files.isRegularFile(eventsFile));
            List<EventLog.CanonicalEvent> events = EventLog.readAll(eventsFile);
            assertEquals(r3.eventCount, events.size());
        } finally {
            if (prev == null) System.clearProperty("rewind.recordEvents");
            else System.setProperty("rewind.recordEvents", prev);
        }
    }

    @Test
    void stepZeroStartupGracePreventsUnmanagedBlockingFalsePositiveRegardlessOfThreadState(@TempDir Path dir)
            throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("step0-grace");
        cfg.unmanagedBlockMs = 80L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            // While step == 0, put T0 in TIMED_WAITING (uninstrumented parkNanos) longer than unmanagedBlockMs (80ms)
            // but well under the 10s step-0 startup grace.
            java.util.concurrent.locks.LockSupport.parkNanos(250_000_000L);
            assertFalse(sched.isAborted(), "Step-0 startup grace must prevent unmanaged_blocking during setup");
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    @Test
    void spinAndPollClockJumpsAreCappedAndNormalStepsDoNotJumpToDaemonTimers(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("clock-jump-cap");
        cfg.seed = 41L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            long startNs = sched.nanoTime();
            AtomicBoolean stopDaemon = new AtomicBoolean(false);
            RewindThread daemonTimer = new RewindThread(() -> {
                try {
                    if (!stopDaemon.get()) {
                        RewindHooks.threadSleep(60_000L, "HardeningRtTest.java", 311);
                    }
                } catch (InterruptedException ignored) {
                }
            });
            daemonTimer.setDaemon(true);
            daemonTimer.start();

            // Let daemonTimer reach its 60s sleep
            for (int i = 0; i < 4; i++) {
                RewindHooks.threadYield("HardeningRtTest.java", 320);
            }

            // 1) Normal non-blocking steps interspersed with occasional nanoTime() calls must NOT advance clock
            long beforeNormalNs = sched.nanoTime();
            for (int i = 0; i < 40; i++) {
                for (int s = 0; s < 10; s++) {
                    RewindHooks.onFieldAccess("Sample", "value", false, "HardeningRtTest.java", 327);
                }
                sched.nanoTime();
            }
            assertTrue(sched.nanoTime() - beforeNormalNs < 1_000_000L,
                    "Normal non-blocking code with occasional nanoTime() must not trigger CLOCK_JUMP");

            // 2) Explicit spin/poll loop must cap each incremental jump to <= 10ms, NOT leap straight to 60s!
            for (int i = 0; i < 40; i++) {
                RewindHooks.onSpinWait("HardeningRtTest.java", 335);
            }
            long afterSpinNs = sched.nanoTime();
            long elapsedAfterSpin = afterSpinNs - startNs;
            assertTrue(elapsedAfterSpin >= 10_000_000L && elapsedAfterSpin < 100_000_000L,
                    "Spin jump while runnable threads exist must be capped at 10ms increments, got " + elapsedAfterSpin);

            for (int i = 0; i < 40; i++) {
                sched.nanoTime();
            }
            long elapsedAfterPoll = sched.nanoTime() - startNs;
            assertTrue(elapsedAfterPoll < 200_000_000L,
                    "Poll jump while runnable threads exist must be capped at 10ms increments, got " + elapsedAfterPoll);

            stopDaemon.set(true);
            daemonTimer.interrupt();
            RewindHooks.threadJoin(daemonTimer, "HardeningRtTest.java", 350);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    private static final class InspectableLock extends RewindReentrantLock {
        Collection<Thread> waitingThreads(Condition c) {
            return getWaitingThreads(c);
        }
    }

    @Test
    void reentrantLockConditionInspectionMethodsReflectVirtualWaiters(@TempDir Path dir) throws Exception {
        // Inactive session fallback
        InspectableLock inactiveLock = new InspectableLock();
        Condition inactiveCond = inactiveLock.newCondition();
        inactiveLock.lock();
        try {
            assertFalse(inactiveLock.hasWaiters(inactiveCond));
            assertEquals(0, inactiveLock.getWaitQueueLength(inactiveCond));
            assertTrue(inactiveLock.waitingThreads(inactiveCond).isEmpty());
        } finally {
            inactiveLock.unlock();
        }

        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("cond-inspect");
        cfg.seed = 43L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            InspectableLock lock = new InspectableLock();
            Condition cond = lock.newCondition();
            Condition otherCond = new RewindReentrantLock().newCondition();

            assertThrows(NullPointerException.class, () -> lock.hasWaiters(null));
            assertThrows(IllegalArgumentException.class, () -> lock.hasWaiters(otherCond));
            assertThrows(IllegalArgumentException.class, () -> lock.getWaitQueueLength(otherCond));
            assertThrows(IllegalArgumentException.class, () -> lock.waitingThreads(otherCond));
            assertThrows(IllegalMonitorStateException.class, () -> lock.hasWaiters(cond));
            assertThrows(IllegalMonitorStateException.class, () -> lock.getWaitQueueLength(cond));
            assertThrows(IllegalMonitorStateException.class, () -> lock.waitingThreads(cond));

            lock.lock();
            try {
                assertFalse(lock.hasWaiters(cond));
                assertEquals(0, lock.getWaitQueueLength(cond));
                assertTrue(lock.waitingThreads(cond).isEmpty());
            } finally {
                lock.unlock();
            }

            RewindCountDownLatch enteredAwait = new RewindCountDownLatch(1);
            RewindThread waiter = new RewindThread(() -> {
                lock.lock();
                try {
                    enteredAwait.countDown();
                    cond.await();
                } catch (InterruptedException e) {
                    fail(e);
                } finally {
                    lock.unlock();
                }
            });
            waiter.start();
            enteredAwait.await();

            lock.lock();
            try {
                assertTrue(lock.hasWaiters(cond));
                assertEquals(1, lock.getWaitQueueLength(cond));
                Collection<Thread> waiting = lock.waitingThreads(cond);
                assertEquals(1, waiting.size());
                assertTrue(waiting.contains(waiter));
                cond.signalAll();
            } finally {
                lock.unlock();
            }
            RewindHooks.threadJoin(waiter, "HardeningRtTest.java", 425);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    @Test
    void futureGetCooperativelyParksWithoutNativeBlockingAndHonorsVirtualTimeout(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("future-get");
        cfg.seed = 47L;
        cfg.unmanagedBlockMs = 120L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            FutureTask<String> task = new FutureTask<>(() -> {
                RewindHooks.threadSleep(50L, "HardeningRtTest.java", 442);
                return "done";
            });
            RewindThread worker = new RewindThread(task);
            worker.start();
            assertEquals("done", RewindHooks.futureGet(task, "HardeningRtTest.java", 447));
            RewindHooks.threadJoin(worker, "HardeningRtTest.java", 448);

            FutureTask<String> slowTask = new FutureTask<>(() -> {
                try {
                    RewindHooks.threadSleep(500L, "HardeningRtTest.java", 452);
                } catch (InterruptedException ignored) {
                }
                return "late";
            });
            RewindThread slowWorker = new RewindThread(slowTask);
            slowWorker.start();
            assertThrows(TimeoutException.class,
                    () -> RewindHooks.futureGet(slowTask, 20L, TimeUnit.MILLISECONDS, "HardeningRtTest.java", 459));
            slowWorker.interrupt();
            RewindHooks.threadJoin(slowWorker, "HardeningRtTest.java", 461);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    @Test
    void virtualSleepJitterIsBoundedUnderOnePercentAndTwoMillisAndZeroUnderOneMs(@TempDir Path dir) throws Exception {
        long replayExpectedTimeNs = -1L;
        for (int seed = 0; seed < 20; seed++) {
            RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
            cfg.runDir = dir.resolve("sleep-jitter-seed-" + seed);
            cfg.seed = seed;
            RewindScheduler sched = RewindScheduler.startSession(cfg);
            Throwable err = null;
            try {
                long t0 = sched.nanoTime();
                RewindHooks.threadSleep(500L, "HardeningRtTest.java", 500);
                long d500 = sched.nanoTime() - t0;
                assertTrue(d500 >= 500_000_000L && d500 <= 502_000_000L,
                        "500ms sleep jitter must be in [0, 2ms], got deltaNs=" + d500);

                long t1 = sched.nanoTime();
                RewindHooks.threadSleep(10L, "HardeningRtTest.java", 505);
                long d10 = sched.nanoTime() - t1;
                assertTrue(d10 >= 10_000_000L && d10 <= 10_100_000L,
                        "10ms sleep jitter must be <= 1% (100us), got deltaNs=" + d10);

                long t2 = sched.nanoTime();
                RewindHooks.threadSleep(0L, 500_000, "HardeningRtTest.java", 510);
                long dSubMs = sched.nanoTime() - t2;
                assertTrue(dSubMs >= 500_000L && dSubMs <= 500_010L,
                        "Sleeps < 1ms must have 0 jitter (only nanoReadOffset), got deltaNs=" + dSubMs);
            } catch (Throwable t) {
                err = t;
                throw t;
            } finally {
                RewindScheduler.SessionResult res = sched.endSession(err);
                if (err == null) {
                    assertEquals("pass", res.status);
                }
                if (seed == 0) {
                    replayExpectedTimeNs = res.virtualTimeNs;
                }
            }
        }

        // Verify deterministic replay of seed 0 produces identical virtualTimeNs
        RewindScheduler.SessionConfig replayCfg = new RewindScheduler.SessionConfig();
        replayCfg.runDir = dir.resolve("sleep-jitter-replay");
        replayCfg.mode = RewindScheduler.Mode.REPLAY;
        replayCfg.seed = 0L;
        replayCfg.parentSchedulePath = dir.resolve("sleep-jitter-seed-0/schedule.bin");
        replayCfg.parentEventsPath = dir.resolve("sleep-jitter-seed-0/events.jsonl");
        RewindScheduler replaySched = RewindScheduler.startSession(replayCfg);
        Throwable repErr = null;
        try {
            RewindHooks.threadSleep(500L, "HardeningRtTest.java", 500);
            RewindHooks.threadSleep(10L, "HardeningRtTest.java", 505);
            RewindHooks.threadSleep(0L, 500_000, "HardeningRtTest.java", 510);
        } catch (Throwable t) {
            repErr = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult repRes = replaySched.endSession(repErr);
            assertEquals("pass", repRes.status);
            assertEquals(replayExpectedTimeNs, repRes.virtualTimeNs);
        }
    }

    @Test
    void atomicGetSpinWaitCompletesWithoutLivelockUnderSyncGranularity(@TempDir Path dir) throws Exception {
        byte[] rawSpinClass = buildAtomicSpinSampleBytes();
        String prevGran = System.getProperty("rewind.granularity");
        Class<?> spinCls;
        try {
            System.setProperty("rewind.granularity", "sync");
            byte[] transformed = new dev.rewind.agent.RewindClassTransformer().transform(
                    null,
                    HardeningRtTest.class.getClassLoader(),
                    "sample/AtomicSpinSample",
                    null,
                    null,
                    rawSpinClass
            );
            assertNotNull(transformed);
            spinCls = defineClass("sample.AtomicSpinSample", transformed, HardeningRtTest.class.getClassLoader());
        } finally {
            if (prevGran == null) System.clearProperty("rewind.granularity");
            else System.setProperty("rewind.granularity", prevGran);
        }

        // Case 1: Runnable worker thread decrements AtomicInteger while T0 spins in while (count.get() != 0) {}
        // Case 2: Sleeping worker thread sets AtomicInteger after 10ms while T0 spins in while (count.get() != 0) {}
        for (int seed = 0; seed < 5; seed++) {
            final int seedVal = seed;
            for (boolean withSleep : new boolean[]{false, true}) {
                RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
                cfg.runDir = dir.resolve("atomic-spin-" + withSleep + "-seed-" + seedVal);
                cfg.seed = seedVal;
                cfg.strategy = RewindScheduler.Strategy.PCT;
                cfg.maxSteps = 5_000L;
                RewindScheduler sched = RewindScheduler.startSession(cfg);
                Throwable err = null;
                try {
                    AtomicInteger count = new AtomicInteger(1);
                    RewindThread worker = new RewindThread(() -> {
                        try {
                            if (withSleep) {
                                RewindHooks.threadSleep(10L, "HardeningRtTest.java", 580);
                            }
                            count.decrementAndGet();
                        } catch (InterruptedException ignored) {
                        }
                    });
                    worker.start();
                    String spinMethod = withSleep ? "spinUntilZeroWithOnSpinWait" : "spinUntilZero";
                    spinCls.getMethod(spinMethod, AtomicInteger.class).invoke(null, count);
                    assertEquals(0, count.get());
                    RewindHooks.threadJoin(worker, "HardeningRtTest.java", 590);
                } catch (Throwable t) {
                    err = t;
                    throw t;
                } finally {
                    RewindScheduler.SessionResult res = sched.endSession(err);
                    assertEquals("pass", res.status,
                            () -> "Atomic spin livelocked (withSleep=" + withSleep + ", seed=" + seedVal + "): "
                                    + (res.failure != null ? res.failure.message : res.status));
                }
            }
        }
    }

    @Test
    void threadBuilderHooksInvokePublicInterfaceWithoutSetAccessibleFailure(@TempDir Path dir) throws Exception {
        Method ofVirtual;
        try {
            ofVirtual = Thread.class.getMethod("ofVirtual");
        } catch (NoSuchMethodException e) {
            // Running on JDK < 21 where Thread.ofVirtual() does not exist
            return;
        }
        Object vBuilder = ofVirtual.invoke(null);
        // Inactive session: builderFactory and builderStart must succeed without InaccessibleObjectException
        var factoryInactive = RewindHooks.builderFactory(vBuilder);
        assertNotNull(factoryInactive);
        Thread unstarted = RewindHooks.builderUnstarted(vBuilder, () -> {});
        assertNotNull(unstarted);
        Thread startedInactive = RewindHooks.builderStart(vBuilder, () -> {});
        startedInactive.join(2000L);

        // Active session: builderStart / builderUnstarted / builderFactory produce managed RewindThreads
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("builder-hooks");
        cfg.seed = 77L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            AtomicInteger ran = new AtomicInteger(0);
            Thread t1 = RewindHooks.builderStart(vBuilder, () -> {
                assertInstanceOf(RewindThread.class, Thread.currentThread());
                ran.incrementAndGet();
            });
            assertInstanceOf(RewindThread.class, t1);
            RewindHooks.threadJoin(t1, "HardeningRtTest.java", 630);

            var factoryActive = RewindHooks.builderFactory(vBuilder);
            Thread t2 = factoryActive.newThread(() -> {
                assertInstanceOf(RewindThread.class, Thread.currentThread());
                ran.incrementAndGet();
            });
            assertInstanceOf(RewindThread.class, t2);
            t2.start();
            RewindHooks.threadJoin(t2, "HardeningRtTest.java", 639);
            assertEquals(2, ran.get());
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    private static byte[] buildAtomicSpinSampleBytes() {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, "sample/AtomicSpinSample", null, "java/lang/Object", null);

        MethodVisitor mv = cw.visitMethod(
                Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "spinUntilZero",
                "(Ljava/util/concurrent/atomic/AtomicInteger;)V",
                null,
                null
        );
        mv.visitCode();
        Label loop = new Label();
        Label exit = new Label();
        mv.visitLabel(loop);
        mv.visitVarInsn(Opcodes.ALOAD, 0);
        mv.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/util/concurrent/atomic/AtomicInteger", "get", "()I", false);
        mv.visitJumpInsn(Opcodes.IFEQ, exit);
        mv.visitJumpInsn(Opcodes.GOTO, loop);
        mv.visitLabel(exit);
        mv.visitInsn(Opcodes.RETURN);
        mv.visitMaxs(1, 1);
        mv.visitEnd();

        MethodVisitor mv2 = cw.visitMethod(
                Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "spinUntilZeroWithOnSpinWait",
                "(Ljava/util/concurrent/atomic/AtomicInteger;)V",
                null,
                null
        );
        mv2.visitCode();
        Label loop2 = new Label();
        Label exit2 = new Label();
        mv2.visitLabel(loop2);
        mv2.visitVarInsn(Opcodes.ALOAD, 0);
        mv2.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/util/concurrent/atomic/AtomicInteger", "get", "()I", false);
        mv2.visitJumpInsn(Opcodes.IFEQ, exit2);
        mv2.visitMethodInsn(Opcodes.INVOKESTATIC, "java/lang/Thread", "onSpinWait", "()V", false);
        mv2.visitJumpInsn(Opcodes.GOTO, loop2);
        mv2.visitLabel(exit2);
        mv2.visitInsn(Opcodes.RETURN);
        mv2.visitMaxs(1, 1);
        mv2.visitEnd();

        cw.visitEnd();
        return cw.toByteArray();
    }

    private static Class<?> defineClass(String binaryName, byte[] bytes, ClassLoader parent) throws Exception {
        ClassLoader cl = new ClassLoader(parent) {
            @Override
            protected Class<?> findClass(String name) throws ClassNotFoundException {
                if (name.equals(binaryName)) {
                    return defineClass(name, bytes, 0, bytes.length);
                }
                throw new ClassNotFoundException(name);
            }
        };
        return cl.loadClass(binaryName);
    }

    @Test
    void currentInstantAdvancesByOneMicrosecondPerRead(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("instant-micros");
        cfg.seed = 31L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            Clock utc = RewindHooks.clockSystemUTC();
            Instant a = utc.instant();
            Instant b = utc.instant();
            Instant c = RewindHooks.instantNow();
            assertEquals(1_000L, Duration.between(a, b).toNanos());
            assertEquals(1_000L, Duration.between(b, c).toNanos());
            assertTrue(Duration.between(a, b).toNanos() >= 1_000L);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    @Test
    void rewindLinkedBlockingDequeSupportsDequeAndCooperativeBlockingOperations(@TempDir Path dir) throws Exception {
        // Inactive session: delegates cleanly through RewindReentrantLock fallback
        assertFalse(RewindScheduler.isActive());
        RewindLinkedBlockingDeque<String> inactive = new RewindLinkedBlockingDeque<>(2);
        assertTrue(inactive.offerFirst("b"));
        assertTrue(inactive.offerLast("c"));
        assertFalse(inactive.offer("d"));
        assertEquals("b", inactive.peekFirst());
        assertEquals("c", inactive.peekLast());
        assertEquals("b", inactive.pollFirst());
        assertEquals("c", inactive.pollLast());
        assertNull(inactive.poll());
        assertThrows(NoSuchElementException.class, inactive::removeFirst);

        // Active session: cooperative blocking put/take/offer/poll with virtual timeout and drain/iterators
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("lbd-coop");
        cfg.seed = 77L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            RewindLinkedBlockingDeque<String> deque = new RewindLinkedBlockingDeque<>(2);
            List<String> consumed = new ArrayList<>();

            // Timeout on empty deque returns null without real wall-clock wait
            long realBefore = System.nanoTime();
            assertNull(deque.pollFirst(50L, TimeUnit.MILLISECONDS));
            assertNull(deque.pollLast(50L, TimeUnit.MILLISECONDS));
            long realElapsedMs = (System.nanoTime() - realBefore) / 1_000_000L;
            assertTrue(realElapsedMs < 1000L, "Virtual timeout should not block in wall clock: " + realElapsedMs);

            // Fill to capacity (2) so producer blocks on 3rd putFirst until consumer takes
            deque.putLast("first");
            deque.putFirst("zero"); // order: ["zero", "first"]
            assertEquals(2, deque.size());
            assertEquals(0, deque.remainingCapacity());
            assertFalse(deque.offerLast("overflow", 10L, TimeUnit.MILLISECONDS));

            RewindThread producer = new RewindThread(() -> {
                try {
                    deque.putLast("second"); // blocks until space opens
                } catch (InterruptedException e) {
                    throw new RuntimeException(e);
                }
            });
            RewindThread consumer = new RewindThread(() -> {
                try {
                    consumed.add(deque.takeFirst()); // "zero"
                    consumed.add(deque.takeLast());  // "second" or "first"
                    consumed.add(deque.take());      // remaining
                } catch (InterruptedException e) {
                    throw new RuntimeException(e);
                }
            });

            producer.start();
            consumer.start();
            RewindHooks.threadJoin(producer, "HardeningRtTest.java", 770);
            RewindHooks.threadJoin(consumer, "HardeningRtTest.java", 771);

            assertTrue(deque.isEmpty());
            assertEquals(3, consumed.size());
            assertEquals("zero", consumed.get(0));
            assertTrue(consumed.contains("first"));
            assertTrue(consumed.contains("second"));

            // Check iterator, descendingIterator, removeFirstOccurrence, removeLastOccurrence, drainTo, clear
            RewindLinkedBlockingDeque<String> unbounded = new RewindLinkedBlockingDeque<>();
            unbounded.addAll(List.of("a", "b", "a", "c"));
            Iterator<String> fwd = unbounded.iterator();
            List<String> fwdList = new ArrayList<>();
            fwd.forEachRemaining(fwdList::add);
            assertEquals(List.of("a", "b", "a", "c"), fwdList);

            Iterator<String> rev = unbounded.descendingIterator();
            List<String> revList = new ArrayList<>();
            rev.forEachRemaining(revList::add);
            assertEquals(List.of("c", "a", "b", "a"), revList);

            assertTrue(unbounded.removeLastOccurrence("a"));
            assertTrue(unbounded.removeFirstOccurrence("b"));
            List<String> drained = new ArrayList<>();
            assertEquals(2, unbounded.drainTo(drained));
            assertEquals(List.of("a", "c"), drained);
            unbounded.offer("x");
            unbounded.clear();
            assertTrue(unbounded.isEmpty());
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    private static final class VirtualDelayed implements Delayed {
        final String name;
        final long triggerNs;

        VirtualDelayed(String name, long delayMs) {
            this.name = name;
            this.triggerNs = RewindHooks.nanoTime() + TimeUnit.MILLISECONDS.toNanos(delayMs);
        }

        @Override
        public long getDelay(TimeUnit unit) {
            return unit.convert(triggerNs - RewindHooks.nanoTime(), TimeUnit.NANOSECONDS);
        }

        @Override
        public int compareTo(Delayed o) {
            if (o instanceof VirtualDelayed) {
                return Long.compare(this.triggerNs, ((VirtualDelayed) o).triggerNs);
            }
            return Long.compare(getDelay(TimeUnit.NANOSECONDS), o.getDelay(TimeUnit.NANOSECONDS));
        }
    }

    @Test
    void delayQueueCooperativelyAdvancesVirtualTimeAndSupportsOperations(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("delay-queue");
        cfg.seed = 31L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            RewindDelayQueue<VirtualDelayed> dq = new RewindDelayQueue<>();
            VirtualDelayed d50 = new VirtualDelayed("d50", 50L);
            VirtualDelayed d10 = new VirtualDelayed("d10", 10L);
            VirtualDelayed d20 = new VirtualDelayed("d20", 20L);
            assertTrue(dq.offer(d50));
            dq.put(d10);
            assertTrue(dq.add(d20));
            assertEquals(3, dq.size());
            assertFalse(dq.isEmpty());
            assertSame(d10, dq.peek());
            assertNull(dq.poll());

            // poll with short timeout expires without removing
            assertNull(dq.poll(5L, TimeUnit.MILLISECONDS));
            // take() advances virtual time cleanly to d10's deadline
            assertSame(d10, dq.take());
            assertSame(d20, dq.poll(25L, TimeUnit.MILLISECONDS));

            // remove, iterator.remove, toArray, drainTo, clear
            VirtualDelayed d0 = new VirtualDelayed("d0", 0L);
            VirtualDelayed dExtra = new VirtualDelayed("dExtra", 100L);
            dq.offer(d0);
            dq.offer(dExtra);
            assertTrue(dq.remove(d50));
            assertEquals(2, dq.size());
            assertEquals(2, dq.toArray().length);

            List<VirtualDelayed> drained = new ArrayList<>();
            assertEquals(1, dq.drainTo(drained));
            assertEquals(List.of(d0), drained);

            Iterator<VirtualDelayed> it = dq.iterator();
            assertTrue(it.hasNext());
            assertSame(dExtra, it.next());
            it.remove();
            assertTrue(dq.isEmpty());

            dq.offer(new VirtualDelayed("c", 5L));
            dq.clear();
            assertTrue(dq.isEmpty());
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    @Test
    void reentrantReadWriteLockSupportsReadersWriterExclusionDowngradeAndWriteCondition(@TempDir Path dir)
            throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("rw-lock");
        cfg.seed = 41L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            RewindReentrantReadWriteLock rw = new RewindReentrantReadWriteLock(true);
            Lock r = rw.readLock();
            Lock w = rw.writeLock();
            Condition wCond = w.newCondition();

            // Reentrant write lock + downgrade to read lock
            w.lock();
            w.lock();
            assertTrue(rw.isWriteLocked());
            assertTrue(rw.isWriteLockedByCurrentThread());
            assertEquals(2, rw.getWriteHoldCount());
            r.lock();
            assertEquals(1, rw.getReadLockCount());
            assertEquals(1, rw.getReadHoldCount());
            w.unlock();
            w.unlock();
            assertFalse(rw.isWriteLocked());
            assertEquals(1, rw.getReadLockCount());

            // Timed write tryLock fails while read lock is held, using virtual clock
            AtomicBoolean writerTried = new AtomicBoolean(true);
            RewindThread writerBlocked = new RewindThread(() -> {
                try {
                    writerTried.set(w.tryLock(5L, TimeUnit.MILLISECONDS));
                } catch (InterruptedException e) {
                    throw new RuntimeException(e);
                }
            });
            writerBlocked.start();
            RewindHooks.threadJoin(writerBlocked, "HardeningRtTest.java", 930);
            assertFalse(writerTried.get());
            r.unlock();
            assertEquals(0, rw.getReadLockCount());

            // WriteLock.newCondition() releases and restores reentrant write holds across await()
            AtomicBoolean ready = new AtomicBoolean(false);
            RewindThread signaler = new RewindThread(() -> {
                w.lock();
                try {
                    ready.set(true);
                    wCond.signal();
                } finally {
                    w.unlock();
                }
            });
            w.lock();
            w.lock();
            signaler.start();
            while (!ready.get()) {
                wCond.await();
            }
            assertEquals(2, rw.getWriteHoldCount());
            assertTrue(rw.isWriteLockedByCurrentThread());
            w.unlock();
            w.unlock();
            RewindHooks.threadJoin(signaler, "HardeningRtTest.java", 955);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    private static class SubCompletableFuture<T> extends RewindCompletableFuture<T> {
        @Override
        public <U> CompletableFuture<U> newIncompleteFuture() {
            return new SubCompletableFuture<>();
        }
    }

    @Test
    void completableFutureSubclassOverridingNewIncompleteFutureDoesNotStackOverflow(@TempDir Path dir)
            throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("cf-subclass");
        cfg.seed = 51L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            SubCompletableFuture<String> cf1 = new SubCompletableFuture<>();
            RewindThread completer = new RewindThread(() -> {
                try {
                    RewindHooks.threadSleep(5L, "HardeningRtTest.java", 980);
                } catch (InterruptedException ignored) {
                }
                cf1.complete("kafka-ok");
            });
            completer.start();
            assertEquals("kafka-ok", cf1.get());
            RewindHooks.threadJoin(completer, "HardeningRtTest.java", 986);

            SubCompletableFuture<String> cf2 = new SubCompletableFuture<>();
            RewindThread obtruder = new RewindThread(() -> cf2.obtrudeValue("obtruded"));
            obtruder.start();
            assertEquals("obtruded", cf2.join());
            RewindHooks.threadJoin(obtruder, "HardeningRtTest.java", 993);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    private static final class Fake$MockitoMock$Cf extends CompletableFuture<String> {
        @Override
        public boolean isDone() {
            throw new AssertionError("isDone() must not be invoked on Mockito mock");
        }

        @Override
        public String get() {
            return "mock-cf";
        }

        @Override
        public String get(long timeout, TimeUnit unit) {
            return "mock-cf-timed";
        }

        @Override
        public String join() {
            return "mock-cf-join";
        }
    }

    private static final class Fake$MockitoMock$Future implements Future<String> {
        @Override
        public boolean cancel(boolean mayInterruptIfRunning) {
            return false;
        }

        @Override
        public boolean isCancelled() {
            return false;
        }

        @Override
        public boolean isDone() {
            throw new AssertionError("isDone() must not be invoked on Mockito mock");
        }

        @Override
        public String get() {
            return "mock-future";
        }

        @Override
        public String get(long timeout, TimeUnit unit) {
            return "mock-future-timed";
        }
    }

    @Test
    void cfGetAndFutureGetSkipIsDoneForSingleThreadAndMockitoMocks(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("mockito-future");
        cfg.seed = 61L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            // 1) Single-thread (liveThreadCount == 1): even plain Future/CF skips isDone()
            CompletableFuture<String> inlineStyleCf = new CompletableFuture<>() {
                @Override
                public boolean isDone() {
                    throw new AssertionError("isDone() must not be called when liveThreadCount <= 1");
                }

                @Override
                public String get() {
                    return "single-cf";
                }
            };
            assertEquals("single-cf", RewindHooks.cfGet(inlineStyleCf));

            // 2) Multi-thread (liveThreadCount > 1): Mockito mock class name still skips isDone()
            RewindCountDownLatch started = new RewindCountDownLatch(1);
            RewindCountDownLatch done = new RewindCountDownLatch(1);
            RewindThread bg = new RewindThread(() -> {
                started.countDown();
                try {
                    done.await();
                } catch (InterruptedException ignored) {
                }
            });
            bg.start();
            started.await();
            assertTrue(sched.liveThreadCount > 1);

            Fake$MockitoMock$Cf mockCf = new Fake$MockitoMock$Cf();
            assertEquals("mock-cf", RewindHooks.cfGet(mockCf));
            assertEquals("mock-cf-timed", RewindHooks.cfGet(mockCf, 10L, TimeUnit.MILLISECONDS));
            assertEquals("mock-cf-join", RewindHooks.cfJoin(mockCf));

            Fake$MockitoMock$Future mockFut = new Fake$MockitoMock$Future();
            assertEquals("mock-future", RewindHooks.futureGet(mockFut));
            assertEquals("mock-future-timed", RewindHooks.futureGet(mockFut, 10L, TimeUnit.MILLISECONDS));

            done.countDown();
            RewindHooks.threadJoin(bg, "HardeningRtTest.java", 1086);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    @Test
    void objectHashCodeHandlesNullCustomAndDefaultIdentityHash(@TempDir Path dir) throws Exception {
        assertEquals(0, RewindHooks.objectHashCode(null));
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("obj-hash");
        cfg.seed = 71L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            Object plain = new Object();
            assertEquals(RewindHooks.identityHashCode(plain), RewindHooks.objectHashCode(plain));

            Object custom = new Object() {
                @Override
                public int hashCode() {
                    return 987654;
                }
            };
            assertEquals(987654, RewindHooks.objectHashCode(custom));
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    @Test
    void rewindExecutorCopiesContextClassLoaderAndPriorityFromCustomThreadFactory(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("tf-ccl-priority");
        cfg.seed = 81L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            ClassLoader customCl = new ClassLoader(getClass().getClassLoader()) {};
            int customPrio = Thread.MIN_PRIORITY + 2;
            ThreadFactory tf = r -> {
                Thread t = new Thread(r, "custom-tf-worker");
                t.setDaemon(true);
                t.setContextClassLoader(customCl);
                t.setPriority(customPrio);
                return t;
            };
            RewindExecutor exec = new RewindExecutor(1, tf);
            AtomicReference<ClassLoader> seenCl = new AtomicReference<>();
            AtomicInteger seenPrio = new AtomicInteger();
            exec.submit(() -> {
                seenCl.set(Thread.currentThread().getContextClassLoader());
                seenPrio.set(Thread.currentThread().getPriority());
            }).get();
            exec.shutdown();
            assertTrue(exec.awaitTermination(5L, TimeUnit.SECONDS));
            assertSame(customCl, seenCl.get());
            assertEquals(customPrio, seenPrio.get());
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    @Test
    void twoCooperativeSelectorsYieldingAdvanceVirtualClockForSleeper(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("two-selectors-yield");
        cfg.seed = 91L;
        cfg.maxSteps = 50_000L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try (Selector s1 = Selector.open(); Selector s2 = Selector.open()) {
            AtomicBoolean running = new AtomicBoolean(true);
            RewindThread loop1 = new RewindThread(() -> {
                try {
                    while (running.get()) {
                        sched.cooperativeSelect(s1, null, 0L, "HardeningRtTest.java:1");
                    }
                } catch (Exception e) {
                    throw new RuntimeException(e);
                }
            });
            RewindThread loop2 = new RewindThread(() -> {
                try {
                    while (running.get()) {
                        sched.cooperativeSelect(s2, null, 0L, "HardeningRtTest.java:2");
                    }
                } catch (Exception e) {
                    throw new RuntimeException(e);
                }
            });
            loop1.start();
            loop2.start();
            // Sleep 50ms in virtual time while loop1 & loop2 ping-pong in selector.yield
            sched.sleep(50L, 0, "HardeningRtTest.java:3");
            running.set(false);
            RewindHooks.selectorWakeup(s1);
            RewindHooks.selectorWakeup(s2);
            RewindHooks.threadJoin(loop1, "HardeningRtTest.java", 1165);
            RewindHooks.threadJoin(loop2, "HardeningRtTest.java", 1166);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            if (err == null) {
                assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : res.status);
            }
        }
    }

    @Test
    void scheduledThreadPoolExecutorGetQueueRemoveAndPurgeReflectDelegateTasks(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("stpe-queue");
        cfg.seed = 101L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            RewindScheduledThreadPoolExecutor exec = new RewindScheduledThreadPoolExecutor(1);
            Runnable r1 = () -> {};
            Runnable r2 = () -> {};
            ScheduledFuture<?> f1 = exec.schedule(r1, 10L, TimeUnit.SECONDS);
            ScheduledFuture<?> f2 = exec.schedule(r2, 20L, TimeUnit.SECONDS);

            assertEquals(2, exec.getQueue().size());
            assertFalse(exec.getQueue().isEmpty());
            assertTrue(exec.getQueue().contains(f1));
            assertFalse(exec.getQueue().contains(r1));
            assertEquals(2, exec.getQueue().toArray().length);

            // Public remove(Runnable) matches the queued ScheduledFuture (not the raw command) per JDK STPE
            assertFalse(exec.remove(r1));
            assertEquals(2, exec.getQueue().size());
            assertTrue(exec.remove((Runnable) f1));
            assertEquals(1, exec.getQueue().size());
            assertFalse(exec.getQueue().contains(f1));

            // cancel non-head task + purge removes cancelled task from queue view
            ScheduledFuture<?> fKeep = exec.schedule(() -> {}, 5L, TimeUnit.SECONDS);
            assertEquals(2, exec.getQueue().size());
            assertTrue(f2.cancel(false));
            assertEquals(2, exec.getQueue().size());
            exec.purge();
            assertEquals(1, exec.getQueue().size());
            assertTrue(exec.getQueue().contains(fKeep));
            assertTrue(exec.remove((Runnable) fKeep));
            assertTrue(exec.getQueue().isEmpty());

            // removeOnCancelPolicy removes immediately upon cancel
            exec.setRemoveOnCancelPolicy(true);
            assertTrue(exec.getRemoveOnCancelPolicy());
            ScheduledFuture<?> f3 = exec.schedule(() -> {}, 30L, TimeUnit.SECONDS);
            assertEquals(1, exec.getQueue().size());
            assertTrue(f3.cancel(false));
            assertTrue(exec.getQueue().isEmpty());

            // clear() empties pending queue
            exec.schedule(() -> {}, 40L, TimeUnit.SECONDS);
            assertEquals(1, exec.getQueue().size());
            exec.getQueue().clear();
            assertTrue(exec.getQueue().isEmpty());

            exec.shutdownNow();
            assertTrue(exec.awaitTermination(5L, TimeUnit.SECONDS));
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            if (err == null) {
                assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : res.status);
            }
        }
    }

    private static final class ReusablePerformCleanupLikeTask extends java.util.concurrent.ForkJoinTask<Void>
            implements Runnable {
        final AtomicInteger execCount = new AtomicInteger(0);

        @Override
        public Void getRawResult() {
            return null;
        }

        @Override
        protected void setRawResult(Void value) {}

        @Override
        protected boolean exec() {
            execCount.incrementAndGet();
            return false; // Intentionally false so task stays reusable (like Caffeine PerformCleanupTask)
        }

        @Override
        public void run() {
            exec();
        }
    }

    @Test
    void forkJoinPoolExecuteRunnableDoesNotDeadlockOnReusableFalseExecTask(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("fjp-reusable");
        cfg.seed = 201L;
        cfg.maxSteps = 5000L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            RewindForkJoinPool pool = new RewindForkJoinPool(1);
            ReusablePerformCleanupLikeTask task = new ReusablePerformCleanupLikeTask();

            pool.execute((Runnable) task);
            pool.execute((java.util.concurrent.ForkJoinTask<?>) task);
            pool.shutdown();
            assertTrue(pool.awaitTermination(2L, TimeUnit.SECONDS));
            assertEquals(2, task.execCount.get());
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            if (err == null) {
                assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : res.status);
            }
        }
    }

    @Test
    void startSessionEnablesActiveBeforeWatchdogStartsAcrossRepeatedSessions(@TempDir Path dir) throws Exception {
        for (int i = 0; i < 20; i++) {
            RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
            cfg.runDir = dir.resolve("wd-race-" + i);
            cfg.seed = i;
            cfg.unmanagedBlockMs = 1000L;
            RewindScheduler sched = RewindScheduler.startSession(cfg);
            Throwable err = null;
            try {
                assertTrue(RewindScheduler.isActive());
                Thread.sleep(5L);
                boolean watchdogAlive = Thread.getAllStackTraces().keySet().stream()
                        .anyMatch(t -> "rewind-watchdog".equals(t.getName()) && t.isAlive());
                assertTrue(watchdogAlive, "rewind-watchdog exited prematurely on iteration " + i);
            } catch (Throwable t) {
                err = t;
                throw t;
            } finally {
                assertEquals("pass", sched.endSession(err).status);
            }
        }
    }

    @Test
    void serverSocketAcceptPollsCooperativelyAndEnforcesVirtualTimeout(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("ss-accept");
        cfg.seed = 202L;
        cfg.maxSteps = 20_000L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try (java.net.ServerSocket ss = new java.net.ServerSocket(0)) {
            ss.setSoTimeout(500);
            int port = ss.getLocalPort();
            AtomicBoolean accepted = new AtomicBoolean(false);

            RewindThread acceptor = new RewindThread(() -> {
                try (java.net.Socket s = RewindHooks.serverSocketAccept(ss, "HardeningRtTest.java", 1)) {
                    assertNotNull(s);
                    accepted.set(true);
                } catch (Exception e) {
                    throw new RuntimeException(e);
                }
            });
            acceptor.start();

            sched.sleep(5L, 0, "HardeningRtTest.java:2");
            try (java.net.Socket client = new java.net.Socket("127.0.0.1", port)) {
                RewindHooks.threadJoin(acceptor, "HardeningRtTest.java", 3);
            }
            assertTrue(accepted.get());
            assertEquals(500, ss.getSoTimeout());

            // Virtual timeout expiration when origTimeout > 0 and no client connects
            ss.setSoTimeout(15);
            RewindThread idle = new RewindThread(() -> {
                try {
                    sched.sleep(100L, 0, "HardeningRtTest.java:4");
                } catch (InterruptedException ignored) {
                }
            });
            idle.start();
            assertThrows(java.net.SocketTimeoutException.class,
                    () -> RewindHooks.serverSocketAccept(ss, "HardeningRtTest.java", 5));
            assertEquals(15, ss.getSoTimeout());
            idle.interrupt();
            RewindHooks.threadJoin(idle, "HardeningRtTest.java", 6);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            if (err == null) {
                assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : res.status);
            }
        }
    }

    private static final class CooperativeCustomFuture<V> implements Future<V> {
        private boolean done = false;
        private V value;

        void complete(V v) {
            RewindHooks.monitorEnter(this, "HardeningRtTest.java", 1);
            try {
                this.value = v;
                this.done = true;
                RewindHooks.objectNotifyAll(this, "HardeningRtTest.java", 2);
            } finally {
                RewindHooks.monitorExit(this, "HardeningRtTest.java", 3);
            }
        }

        @Override
        public boolean cancel(boolean mayInterruptIfRunning) {
            return false;
        }

        @Override
        public boolean isCancelled() {
            return false;
        }

        @Override
        public boolean isDone() {
            throw new AssertionError("futureGet must delegate directly to custom Future.get(), not spin-poll isDone()");
        }

        @Override
        public V get() throws InterruptedException {
            RewindHooks.monitorEnter(this, "HardeningRtTest.java", 4);
            try {
                while (!done) {
                    RewindHooks.objectWait(this, "HardeningRtTest.java", 5);
                }
                return value;
            } finally {
                RewindHooks.monitorExit(this, "HardeningRtTest.java", 6);
            }
        }

        @Override
        public V get(long timeout, TimeUnit unit) throws InterruptedException, TimeoutException {
            long deadlineNs = RewindScheduler.satAdd(RewindHooks.nanoTime(), unit.toNanos(timeout));
            RewindHooks.monitorEnter(this, "HardeningRtTest.java", 7);
            try {
                while (!done) {
                    long remNs = deadlineNs - RewindHooks.nanoTime();
                    if (remNs <= 0L) {
                        throw new TimeoutException();
                    }
                    long ms = Math.max(1L, remNs / 1_000_000L);
                    RewindHooks.objectWait(this, ms, "HardeningRtTest.java", 8);
                }
                return value;
            } finally {
                RewindHooks.monitorExit(this, "HardeningRtTest.java", 9);
            }
        }
    }

    @Test
    void futureGetDelegatesDirectlyForCustomNonJdkFutures(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("custom-future");
        cfg.seed = 203L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            CooperativeCustomFuture<String> f1 = new CooperativeCustomFuture<>();
            CooperativeCustomFuture<String> f2 = new CooperativeCustomFuture<>();
            RewindThread producer = new RewindThread(() -> {
                try {
                    sched.sleep(10L, 0, "HardeningRtTest.java:10");
                    f1.complete("v1");
                    sched.sleep(10L, 0, "HardeningRtTest.java:11");
                    f2.complete("v2");
                } catch (InterruptedException e) {
                    throw new RuntimeException(e);
                }
            });
            producer.start();
            assertEquals("v1", RewindHooks.futureGet(f1, "HardeningRtTest.java", 12));
            assertEquals("v2", RewindHooks.futureGet(f2, 1L, TimeUnit.SECONDS, "HardeningRtTest.java", 13));
            RewindHooks.threadJoin(producer, "HardeningRtTest.java", 14);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            if (err == null) {
                assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : res.status);
            }
        }
    }

    @Test
    void priorityBlockingQueueAndTimerShimsExecuteCooperatively(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("pbq-timer");
        cfg.seed = 204L;
        cfg.maxSteps = 20_000L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            // PriorityBlockingQueue tests
            RewindPriorityBlockingQueue<Integer> q1 = new RewindPriorityBlockingQueue<>(4, java.util.Comparator.reverseOrder());
            assertNotNull(q1.comparator());
            q1.offer(10);
            q1.put(30);
            q1.add(20);
            assertEquals(3, q1.size());
            assertEquals(30, q1.peek());
            assertTrue(q1.contains(20));
            assertEquals(30, q1.poll());
            List<Integer> drained = new ArrayList<>();
            assertEquals(2, q1.drainTo(drained));
            assertEquals(List.of(20, 10), drained);
            assertTrue(q1.isEmpty());

            RewindPriorityBlockingQueue<String> q2 = new RewindPriorityBlockingQueue<>(List.of("b", "a"));
            assertNull(q2.comparator());
            assertEquals("a", q2.take());
            assertEquals("b", q2.take());
            assertNull(q2.poll(5L, TimeUnit.MILLISECONDS));

            RewindThread producer = new RewindThread(() -> {
                try {
                    sched.sleep(10L, 0, "HardeningRtTest.java:20");
                    q2.offer("z");
                } catch (InterruptedException e) {
                    throw new RuntimeException(e);
                }
            });
            producer.start();
            assertEquals("z", q2.take());
            RewindHooks.threadJoin(producer, "HardeningRtTest.java", 21);

            // RewindTimer tests across all 4 constructors + schedule/scheduleAtFixedRate/cancel/purge
            RewindTimer t1 = new RewindTimer();
            RewindTimer t2 = new RewindTimer(true);
            RewindTimer t3 = new RewindTimer("named-timer");
            RewindTimer t4 = new RewindTimer("daemon-timer", true);

            AtomicInteger oneShotRuns = new AtomicInteger(0);
            RewindCountDownLatch oneShotDone = new RewindCountDownLatch(1);
            t1.schedule(new java.util.TimerTask() {
                @Override
                public void run() {
                    oneShotRuns.incrementAndGet();
                    oneShotDone.countDown();
                }
            }, 10L);
            assertTrue(oneShotDone.await(1L, TimeUnit.SECONDS));
            assertEquals(1, oneShotRuns.get());

            AtomicInteger cancelledRuns = new AtomicInteger(0);
            java.util.TimerTask toCancel = new java.util.TimerTask() {
                @Override
                public void run() {
                    cancelledRuns.incrementAndGet();
                }
            };
            t2.schedule(toCancel, 50L);
            assertTrue(RewindHooks.timerTaskCancel(toCancel));
            assertFalse(RewindHooks.timerTaskCancel(toCancel));
            assertEquals(1, t2.purge());

            AtomicInteger periodicRuns = new AtomicInteger(0);
            RewindCountDownLatch periodicDone = new RewindCountDownLatch(1);
            t3.scheduleAtFixedRate(new java.util.TimerTask() {
                @Override
                public void run() {
                    if (periodicRuns.incrementAndGet() >= 3) {
                        RewindHooks.timerTaskCancel(this);
                        periodicDone.countDown();
                    }
                }
            }, 5L, 10L);
            assertTrue(periodicDone.await(2L, TimeUnit.SECONDS));
            assertEquals(3, periodicRuns.get());
            assertEquals(0, cancelledRuns.get());

            t1.cancel();
            t2.cancel();
            t3.cancel();
            t4.cancel();
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            if (err == null) {
                assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : res.status);
            }
        }
    }

    @Test
    void atomicArrayReadLoopAndEmptyTimerSpinDoNotInjectFalseClockJump(@TempDir Path dir) throws Exception {
        // 1) Single-threaded AtomicLongArray.get() loop + onSpinWait without timers must not advance virtualTimeNs
        Path singleDir = dir.resolve("atomic-read-single");
        RewindScheduler.SessionConfig cfg1 = new RewindScheduler.SessionConfig();
        cfg1.runDir = singleDir;
        cfg1.seed = 11L;
        RewindScheduler sched1 = RewindScheduler.startSession(cfg1);
        Throwable err1 = null;
        try {
            long startNs = sched1.nanoTime();
            AtomicLongArray arr = new AtomicLongArray(128);
            long sum = 0L;
            for (int i = 0; i < 128; i++) {
                RewindHooks.onAtomicAccess("java/util/concurrent/atomic/AtomicLongArray", "get", "HardeningRtTest.java", 1650);
                sum += arr.get(i);
            }
            assertEquals(0L, sum);
            for (int i = 0; i < 64; i++) {
                RewindHooks.onSpinWait("HardeningRtTest.java", 1654);
            }
            assertTrue(sched1.nanoTime() - startNs < 1_000_000L,
                    "Single-threaded AtomicLongArray/onSpinWait must not inject CLOCK_JUMP");
        } catch (Throwable t) {
            err1 = t;
            throw t;
        } finally {
            assertEquals("pass", sched1.endSession(err1).status);
        }
        String events1 = Files.readString(singleDir.resolve("events.jsonl"));
        assertFalse(events1.contains("\"kind\":\"CLOCK_JUMP\""), "Unexpected CLOCK_JUMP in single-threaded run: " + events1);

        // 2) Multi-threaded AtomicLongArray.get() loop even WITH a sleeping timer thread must NOT advance virtualTimeNs
        Path multiDir = dir.resolve("atomic-read-multi");
        RewindScheduler.SessionConfig cfg2 = new RewindScheduler.SessionConfig();
        cfg2.runDir = multiDir;
        cfg2.seed = 12L;
        RewindScheduler sched2 = RewindScheduler.startSession(cfg2);
        Throwable err2 = null;
        try {
            long startNs = sched2.nanoTime();
            RewindThread sleeper = new RewindThread(() -> {
                try {
                    RewindHooks.threadSleep(5_000L, "HardeningRtTest.java", 1676);
                } catch (InterruptedException ignored) {
                }
            });
            sleeper.start();
            for (int i = 0; i < 4; i++) {
                RewindHooks.threadYield("HardeningRtTest.java", 1682);
            }
            AtomicLongArray arr = new AtomicLongArray(200);
            for (int i = 0; i < 200; i++) {
                RewindHooks.onAtomicAccess("java/util/concurrent/atomic/AtomicLongArray", "get", "HardeningRtTest.java", 1686);
                arr.get(i);
            }
            assertTrue(sched2.nanoTime() - startNs < 1_000_000L,
                    "AtomicLongArray.get() loop must not trigger spin CLOCK_JUMP while a timer exists");
            sleeper.interrupt();
            RewindHooks.threadJoin(sleeper, "HardeningRtTest.java", 1691);
        } catch (Throwable t) {
            err2 = t;
            throw t;
        } finally {
            assertEquals("pass", sched2.endSession(err2).status);
        }
        String events2 = Files.readString(multiDir.resolve("events.jsonl"));
        assertFalse(events2.contains("\"kind\":\"CLOCK_JUMP\""), "Unexpected CLOCK_JUMP on AtomicLongArray loop: " + events2);
    }

    @Test
    void threadPoolExecutorKeepAliveAndAllowCoreThreadTimeOutDropsPoolSizeToZero(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("tpe-keepalive");
        cfg.seed = 301L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            RewindThreadPoolExecutor exec = new RewindThreadPoolExecutor(
                    2, 4, 20L, TimeUnit.MILLISECONDS, new RewindLinkedBlockingQueue<>());
            assertEquals(20L, exec.getKeepAliveTime(TimeUnit.MILLISECONDS));
            assertFalse(exec.allowsCoreThreadTimeOut());
            exec.allowCoreThreadTimeOut(true);
            assertTrue(exec.allowsCoreThreadTimeOut());

            RewindCountDownLatch done1 = new RewindCountDownLatch(2);
            exec.execute(done1::countDown);
            exec.execute(done1::countDown);
            assertTrue(done1.await(1L, TimeUnit.SECONDS));
            assertEquals(2, exec.getPoolSize());

            // Advance virtual time past 20ms keepAliveTime so idle core workers exit cleanly
            sched.sleep(50L, 0, "HardeningRtTest.java:1720");
            for (int i = 0; i < 10 && exec.getPoolSize() > 0; i++) {
                RewindHooks.threadYield("HardeningRtTest.java", 1722);
            }
            assertEquals(0, exec.getPoolSize(), "Expected core threads to time out and drop pool size to 0");

            // Submitting a new task after pool drained to 0 spawns a worker and executes cleanly
            RewindCountDownLatch done2 = new RewindCountDownLatch(1);
            exec.execute(done2::countDown);
            assertTrue(done2.await(1L, TimeUnit.SECONDS));
            assertEquals(1, exec.getPoolSize());

            exec.setKeepAliveTime(10L, TimeUnit.MILLISECONDS);
            assertEquals(10L, exec.getKeepAliveTime(TimeUnit.MILLISECONDS));
            sched.sleep(30L, 0, "HardeningRtTest.java:1734");
            for (int i = 0; i < 10 && exec.getPoolSize() > 0; i++) {
                RewindHooks.threadYield("HardeningRtTest.java", 1736);
            }
            assertEquals(0, exec.getPoolSize());

            exec.allowCoreThreadTimeOut(false);
            exec.setKeepAliveTime(0L, TimeUnit.MILLISECONDS);
            assertEquals(0L, exec.getKeepAliveTime(TimeUnit.MILLISECONDS));
            exec.shutdownNow();
            assertTrue(exec.awaitTermination(1L, TimeUnit.SECONDS));
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    @Test
    void phaserExecutesCooperativelyAcrossLifecycleAndTree(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("phaser-coop");
        cfg.seed = 404L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            AtomicInteger onAdvanceCalls = new AtomicInteger(0);
            RewindPhaser root = new RewindPhaser(1) {
                @Override
                protected boolean onAdvance(int phase, int registeredParties) {
                    onAdvanceCalls.incrementAndGet();
                    return phase >= 1 || registeredParties == 0;
                }
            };
            assertEquals(0, root.rewindGetPhase());
            assertEquals(1, root.getRegisteredParties());
            assertEquals(1, root.getUnarrivedParties());
            assertEquals(0, root.getArrivedParties());

            RewindPhaser child = new RewindPhaser(root, 2);
            assertSame(root, child.getParent());
            assertSame(root, child.getRoot());
            assertEquals(2, root.getRegisteredParties());

            AtomicInteger workerPhaseAfter0 = new AtomicInteger(-1);
            RewindThread w1 = new RewindThread(() -> workerPhaseAfter0.set(child.arriveAndAwaitAdvance()));
            RewindThread w2 = new RewindThread(() -> {
                assertEquals(0, child.arriveAndDeregister());
            });
            w1.start();
            w2.start();
            // Root advances once child arrives and root self-arrives
            assertEquals(1, root.arriveAndAwaitAdvance());
            RewindHooks.threadJoin(w1, "HardeningRtTest.java", 1785);
            RewindHooks.threadJoin(w2, "HardeningRtTest.java", 1786);
            assertEquals(1, workerPhaseAfter0.get());
            assertEquals(1, child.getRegisteredParties());
            assertEquals(1, onAdvanceCalls.get());

            // Phase 1 -> onAdvance returns true when phase >= 1, terminating tree
            assertEquals(1, child.arrive());
            assertEquals(1, root.arrive());
            assertTrue(root.isTerminated());
            assertTrue(child.isTerminated());
            assertTrue(root.rewindGetPhase() < 0);

            // Timed awaitAdvanceInterruptibly times out cleanly and then advances
            RewindPhaser timed = new RewindPhaser(2);
            assertThrows(TimeoutException.class,
                    () -> timed.awaitAdvanceInterruptibly(0, 5L, TimeUnit.MILLISECONDS));
            RewindThread releaser = new RewindThread(timed::arriveAndDeregister);
            releaser.start();
            assertEquals(1, timed.arriveAndAwaitAdvance());
            RewindHooks.threadJoin(releaser, "HardeningRtTest.java", 1805);
            timed.forceTermination();
            assertTrue(timed.isTerminated());
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    private static final class RecordingFutureTask extends FutureTask<String> {
        final AtomicInteger getCalls = new AtomicInteger(0);

        RecordingFutureTask(Callable<String> callable) {
            super(callable);
        }

        @Override
        public String get() throws InterruptedException, ExecutionException {
            getCalls.incrementAndGet();
            run();
            return super.get();
        }
    }

    @Test
    void futureTaskSubclassGetExecutesDirectlyWhilePlainFutureTaskPollsCooperatively(@TempDir Path dir)
            throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("futuretask-subclass");
        cfg.seed = 505L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            // 1) Custom FutureTask subclass: futureGet delegates directly to RecordingFutureTask.get()
            RecordingFutureTask rec = new RecordingFutureTask(() -> "recorded-value");
            assertEquals("recorded-value", RewindHooks.futureGet(rec, "HardeningRtTest.java", 1835));
            assertEquals(1, rec.getCalls.get());

            // 2) Exact FutureTask.class: cooperatively awaits another RewindThread running it
            FutureTask<String> plain = new FutureTask<>(() -> "plain-value");
            RewindThread runner = new RewindThread(() -> {
                try {
                    sched.sleep(10L, 0, "HardeningRtTest.java:1842");
                    plain.run();
                } catch (InterruptedException ignored) {
                }
            });
            runner.start();
            assertEquals("plain-value", RewindHooks.futureGet(plain, "HardeningRtTest.java", 1848));
            RewindHooks.threadJoin(runner, "HardeningRtTest.java", 1849);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    @Test
    void commonPoolWorkerUsesSystemClassLoaderInsteadOfCallerTccl(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("tccl-leak");
        cfg.seed = 606L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        ClassLoader originalTccl = Thread.currentThread().getContextClassLoader();
        ClassLoader tempCallerLoader = new ClassLoader(originalTccl) {};
        try {
            Thread.currentThread().setContextClassLoader(tempCallerLoader);
            AtomicReference<ClassLoader> commonWorkerTccl = new AtomicReference<>();
            RewindCountDownLatch commonDone = new RewindCountDownLatch(1);
            RewindHooks.commonPool().execute(() -> {
                commonWorkerTccl.set(Thread.currentThread().getContextClassLoader());
                commonDone.countDown();
            });
            assertTrue(commonDone.await(2L, TimeUnit.SECONDS));
            assertSame(ClassLoader.getSystemClassLoader(), commonWorkerTccl.get(),
                    "Shared pool workers without a ThreadFactory must not pin caller TCCL");

            // Explicit ThreadFactory TCCL is still preserved
            ClassLoader customWorkerLoader = new ClassLoader(originalTccl) {};
            RewindExecutor customExec = new RewindExecutor(1, r -> {
                Thread t = new Thread(r, "custom-tccl-worker");
                t.setContextClassLoader(customWorkerLoader);
                return t;
            });
            AtomicReference<ClassLoader> customWorkerTccl = new AtomicReference<>();
            RewindCountDownLatch customDone = new RewindCountDownLatch(1);
            customExec.execute(() -> {
                customWorkerTccl.set(Thread.currentThread().getContextClassLoader());
                customDone.countDown();
            });
            assertTrue(customDone.await(2L, TimeUnit.SECONDS));
            assertSame(customWorkerLoader, customWorkerTccl.get());
            customExec.shutdownNow();
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            Thread.currentThread().setContextClassLoader(originalTccl);
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    @Test
    void executorAndThreadPoolExecutorInvokeAnyAreCooperative(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("invoke-any");
        cfg.seed = 707L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            RewindExecutor exec = new RewindExecutor(2, null);
            RewindThreadPoolExecutor tpe = new RewindThreadPoolExecutor(
                    2, 2, 0L, TimeUnit.MILLISECONDS, new RewindLinkedBlockingQueue<>());
            for (java.util.concurrent.ExecutorService pool : List.of(exec, tpe)) {
                // 1) One task fails, another succeeds -> returns winner
                String winner = pool.invokeAny(List.of(
                        () -> {
                            throw new IllegalStateException("fail-fast");
                        },
                        () -> {
                            RewindHooks.threadSleep(10L, "HardeningRtTest.java", 1970);
                            return "winner";
                        }
                ));
                assertEquals("winner", winner);

                // 2) All tasks fail -> throws ExecutionException
                ExecutionException thrown = assertThrows(ExecutionException.class, () -> pool.invokeAny(List.of(
                        () -> {
                            throw new IllegalArgumentException("bad-1");
                        },
                        () -> {
                            throw new IllegalStateException("bad-2");
                        }
                )));
                assertNotNull(thrown.getCause());

                // 3) Timed invokeAny uses virtual clock via RewindLinkedBlockingQueue
                assertThrows(TimeoutException.class, () -> pool.invokeAny(List.of(
                        () -> {
                            RewindHooks.threadSleep(500L, "HardeningRtTest.java", 1990);
                            return "too-late";
                        }
                ), 25L, TimeUnit.MILLISECONDS));
                pool.shutdownNow();
            }
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    private static final class InheritedGetFutureTask extends FutureTask<String> {
        InheritedGetFutureTask(Callable<String> callable) {
            super(callable);
        }
    }

    private static final class OverridingZeroArgFutureTask extends FutureTask<String> {
        final AtomicBoolean customGetCalled = new AtomicBoolean(false);

        OverridingZeroArgFutureTask(Callable<String> callable) {
            super(callable);
        }

        @Override
        public String get() throws InterruptedException, ExecutionException {
            customGetCalled.set(true);
            return "custom-0arg";
        }
    }

    private static final class OverridingTimedFutureTask extends FutureTask<String> {
        final AtomicBoolean customTimedGetCalled = new AtomicBoolean(false);

        OverridingTimedFutureTask(Callable<String> callable) {
            super(callable);
        }

        @Override
        public String get(long timeout, TimeUnit unit)
                throws InterruptedException, ExecutionException, TimeoutException {
            customTimedGetCalled.set(true);
            return "custom-2arg";
        }
    }

    @Test
    void isCustomNonJdkFutureDistinguishesFutureTaskSubclasses(@TempDir Path dir) throws Exception {
        InheritedGetFutureTask inherited = new InheritedGetFutureTask(() -> "inherited-ok");
        OverridingZeroArgFutureTask override0 = new OverridingZeroArgFutureTask(() -> "raw-0");
        OverridingTimedFutureTask override2 = new OverridingTimedFutureTask(() -> "raw-2");
        Future<String> customFuture = new Future<>() {
            @Override public boolean cancel(boolean mayInterruptIfRunning) { return false; }
            @Override public boolean isCancelled() { return false; }
            @Override public boolean isDone() { return true; }
            @Override public String get() { return "non-ft"; }
            @Override public String get(long timeout, TimeUnit unit) { return "non-ft"; }
        };

        assertFalse(RewindHooks.isCustomNonJdkFuture(null));
        assertFalse(RewindHooks.isCustomNonJdkFuture(new FutureTask<>(() -> "plain")));
        assertFalse(RewindHooks.isCustomNonJdkFuture(inherited));
        assertTrue(RewindHooks.isCustomNonJdkFuture(override0));
        assertTrue(RewindHooks.isCustomNonJdkFuture(override2));
        assertTrue(RewindHooks.isCustomNonJdkFuture(customFuture));

        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("custom-ft");
        cfg.seed = 808L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            // Inherited FutureTask.get() polls cooperatively via sched.awaitFuture
            RewindThread runner = new RewindThread(() -> {
                try {
                    RewindHooks.threadSleep(10L, "HardeningRtTest.java", 2060);
                } catch (InterruptedException ignored) {
                }
                inherited.run();
            });
            runner.start();
            assertEquals("inherited-ok", RewindHooks.futureGet(inherited, "HardeningRtTest.java", 2065));
            RewindHooks.threadJoin(runner, "HardeningRtTest.java", 2066);

            // Overridden get() / get(timeout, unit) delegate directly
            assertEquals("custom-0arg", RewindHooks.futureGet(override0, "HardeningRtTest.java", 2069));
            assertTrue(override0.customGetCalled.get());
            assertEquals("custom-2arg", RewindHooks.futureGet(override2, 1L, TimeUnit.SECONDS, "HardeningRtTest.java", 2071));
            assertTrue(override2.customTimedGetCalled.get());
            assertEquals("non-ft", RewindHooks.futureGet(customFuture, "HardeningRtTest.java", 2073));
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    @Test
    void scheduledThreadPoolExecutorInvokesAfterExecuteAndReplacesWorkerOnError(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("stpe-after-execute-error");
        cfg.seed = 909L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            List<Throwable> afterExecuteSeen = new ArrayList<>();
            AtomicInteger afterExecuteCount = new AtomicInteger(0);
            AtomicBoolean terminatedCalled = new AtomicBoolean(false);
            AtomicReference<Throwable> uncaughtErr = new AtomicReference<>();
            RewindCountDownLatch uncaughtLatch = new RewindCountDownLatch(1);
            AtomicInteger workerSeq = new AtomicInteger(0);

            ThreadFactory tf = r -> {
                RewindThread t = new RewindThread(r, "stpe-worker-" + workerSeq.incrementAndGet());
                t.setUncaughtExceptionHandler((thread, ex) -> {
                    uncaughtErr.set(ex);
                    uncaughtLatch.countDown();
                });
                return t;
            };

            RewindScheduledThreadPoolExecutor exec = new RewindScheduledThreadPoolExecutor(1, tf) {
                @Override
                protected void afterExecute(Runnable r, Throwable t) {
                    super.afterExecute(r, t);
                    afterExecuteCount.incrementAndGet();
                    Throwable cause = t;
                    if (cause == null && r instanceof Future<?>) {
                        try {
                            ((Future<?>) r).get();
                        } catch (CancellationException | InterruptedException ignored) {
                        } catch (ExecutionException ee) {
                            cause = ee.getCause();
                        }
                    }
                    afterExecuteSeen.add(cause);
                    if (cause instanceof Error) {
                        throw (Error) cause;
                    }
                }

                @Override
                protected void terminated() {
                    terminatedCalled.set(true);
                }
            };

            // 1) Successful task triggers afterExecute(r, null)
            ScheduledFuture<String> ok = exec.schedule(() -> "ok", 0L, TimeUnit.MILLISECONDS);
            assertEquals("ok", RewindHooks.futureGet(ok, "HardeningRtTest.java", 2130));
            RewindHooks.threadSleep(5L, "HardeningRtTest.java", 2131);
            assertEquals(1, afterExecuteCount.get());
            assertNull(afterExecuteSeen.get(0));

            // 2) RuntimeException task passes failure cause into afterExecute without killing worker
            ScheduledFuture<?> runtimeFail = exec.schedule(() -> {
                throw new IllegalStateException("rte");
            }, 0L, TimeUnit.MILLISECONDS);
            assertThrows(ExecutionException.class, () -> RewindHooks.futureGet(runtimeFail, "HardeningRtTest.java", 2139));
            RewindHooks.threadSleep(5L, "HardeningRtTest.java", 2140);
            assertEquals(2, afterExecuteCount.get());
            assertInstanceOf(IllegalStateException.class, afterExecuteSeen.get(1));

            // 3) Error propagated by afterExecute hits UncaughtExceptionHandler and replaces worker thread
            AssertionError boom = new AssertionError("fatal-boom");
            exec.schedule(() -> {
                throw boom;
            }, 0L, TimeUnit.MILLISECONDS);
            assertTrue(uncaughtLatch.await(2L, TimeUnit.SECONDS));
            assertSame(boom, uncaughtErr.get());

            // Subsequent scheduled task runs on replacement worker thread
            AtomicReference<String> nextThreadName = new AtomicReference<>();
            ScheduledFuture<String> recovered = exec.schedule(() -> {
                nextThreadName.set(Thread.currentThread().getName());
                return "recovered";
            }, 5L, TimeUnit.MILLISECONDS);
            assertEquals("recovered", RewindHooks.futureGet(recovered, "HardeningRtTest.java", 2158));
            assertEquals("stpe-worker-2", nextThreadName.get());

            exec.shutdown();
            assertTrue(exec.awaitTermination(2L, TimeUnit.SECONDS));
            assertTrue(terminatedCalled.get());
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    @Test
    void stampedLockSupportsAllModesConversionsViewsAndVirtualTimeouts(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("stamped-lock");
        cfg.seed = 401L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            RewindStampedLock sl = new RewindStampedLock();
            assertFalse(sl.isWriteLocked());
            assertFalse(sl.isReadLocked());
            assertEquals(0, sl.getReadLockCount());
            assertTrue(sl.toString().endsWith("[Unlocked]"));

            // Optimistic read & validation
            long opt = sl.tryOptimisticRead();
            assertTrue(StampedLock.isOptimisticReadStamp(opt));
            assertFalse(StampedLock.isLockStamp(opt));
            assertTrue(sl.validate(opt));
            assertFalse(sl.validate(0L));

            // Write lock invalidates optimistic read
            long ws = sl.writeLock();
            assertTrue(StampedLock.isWriteLockStamp(ws));
            assertTrue(StampedLock.isLockStamp(ws));
            assertFalse(StampedLock.isReadLockStamp(ws));
            assertTrue(sl.isWriteLocked());
            assertTrue(sl.toString().endsWith("[Write-locked]"));
            assertFalse(sl.validate(opt));
            assertEquals(0L, sl.tryOptimisticRead());
            assertEquals(0L, sl.tryWriteLock());
            assertEquals(0L, sl.tryReadLock());

            // Virtual timeout while write-locked
            long t0 = RewindHooks.nanoTime();
            assertEquals(0L, sl.tryReadLock(15L, TimeUnit.MILLISECONDS));
            assertEquals(0L, sl.tryWriteLock(15L, TimeUnit.MILLISECONDS));
            assertTrue(RewindHooks.nanoTime() - t0 >= TimeUnit.MILLISECONDS.toNanos(30L));

            // Invalid/wrong unlock throws IllegalMonitorStateException
            assertThrows(IllegalMonitorStateException.class, () -> sl.unlockRead(ws));
            assertThrows(IllegalMonitorStateException.class, () -> sl.unlockWrite(opt));
            assertThrows(IllegalMonitorStateException.class, () -> sl.unlock(0L));

            // Convert write -> read -> optimistic
            long rs = sl.tryConvertToReadLock(ws);
            assertTrue(StampedLock.isReadLockStamp(rs));
            assertFalse(sl.isWriteLocked());
            assertTrue(sl.isReadLocked());
            assertEquals(1, sl.getReadLockCount());
            assertTrue(sl.toString().endsWith("[Read-locks:1]"));

            long opt2 = sl.tryConvertToOptimisticRead(rs);
            assertTrue(StampedLock.isOptimisticReadStamp(opt2));
            assertFalse(sl.isReadLocked());
            assertEquals(0, sl.getReadLockCount());
            assertEquals(0L, sl.tryConvertToReadLock(rs)); // stale read stamp

            // Convert optimistic -> write
            long ws2 = sl.tryConvertToWriteLock(opt2);
            assertTrue(StampedLock.isWriteLockStamp(ws2));
            sl.unlock(ws2);
            assertFalse(sl.validate(ws2));

            // Sole reader -> write upgrade
            long rs2 = sl.readLock();
            long rs3 = sl.readLock();
            assertEquals(2, sl.getReadLockCount());
            assertEquals(0L, sl.tryConvertToWriteLock(rs2)); // 2 readers
            sl.unlockRead(rs3);
            long ws3 = sl.tryConvertToWriteLock(rs2);
            assertTrue(StampedLock.isWriteLockStamp(ws3));
            assertTrue(sl.tryUnlockWrite());
            assertFalse(sl.tryUnlockWrite());

            // Views
            ReadWriteLock rwl = sl.asReadWriteLock();
            Lock rl = rwl.readLock();
            Lock wl = rwl.writeLock();
            assertThrows(UnsupportedOperationException.class, rl::newCondition);
            assertThrows(UnsupportedOperationException.class, wl::newCondition);
            assertThrows(IllegalMonitorStateException.class, rl::unlock);
            assertThrows(IllegalMonitorStateException.class, wl::unlock);
            rl.lock();
            assertTrue(sl.isReadLocked());
            assertFalse(wl.tryLock());
            rl.unlock();
            assertTrue(wl.tryLock(5L, TimeUnit.MILLISECONDS));
            assertTrue(sl.isWriteLocked());
            wl.unlock();

            // Writer timeout wakes blocked readers when waitingWriters drops to 0
            long heldRead = sl.readLock();
            AtomicBoolean writerTimedOut = new AtomicBoolean(false);
            AtomicBoolean readerAcquired = new AtomicBoolean(false);
            RewindThread waitingWriter = new RewindThread(() -> {
                try {
                    assertEquals(0L, sl.tryWriteLock(20L, TimeUnit.MILLISECONDS));
                    writerTimedOut.set(true);
                } catch (InterruptedException e) {
                    throw new RuntimeException(e);
                }
            });
            RewindThread blockedReader = new RewindThread(() -> {
                long r = sl.readLock();
                readerAcquired.set(true);
                sl.unlockRead(r);
            });
            waitingWriter.start();
            RewindHooks.threadSleep(5L, "HardeningRtTest.java", 2295);
            blockedReader.start();
            RewindHooks.threadJoin(waitingWriter, "HardeningRtTest.java", 2297);
            assertTrue(writerTimedOut.get());
            RewindHooks.threadJoin(blockedReader, "HardeningRtTest.java", 2299);
            assertTrue(readerAcquired.get());
            sl.unlockRead(heldRead);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    @Test
    void exchangerPairsConcurrentThreadsAndHandlesTimeouts(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("exchanger");
        cfg.seed = 402L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            RewindExchanger<String> ex = new RewindExchanger<>();
            assertThrows(TimeoutException.class, () -> ex.exchange("nobody", 10L, TimeUnit.MILLISECONDS));

            // 4 concurrent threads form 2 clean independent pairs without cross-talk
            List<String> results = java.util.Collections.synchronizedList(new ArrayList<>());
            RewindThread[] threads = new RewindThread[4];
            for (int i = 0; i < 4; i++) {
                final String mine = i == 3 ? null : "v" + i;
                threads[i] = new RewindThread(() -> {
                    try {
                        String got = ex.exchange(mine);
                        results.add(mine + "->" + got);
                    } catch (InterruptedException e) {
                        throw new RuntimeException(e);
                    }
                });
                threads[i].start();
            }
            for (RewindThread t : threads) {
                RewindHooks.threadJoin(t, "HardeningRtTest.java", 2340);
            }
            assertEquals(4, results.size());

            // Timed exchange succeeds when partner arrives in time
            AtomicReference<String> partnerGot = new AtomicReference<>();
            RewindThread partner = new RewindThread(() -> {
                try {
                    RewindHooks.threadSleep(5L, "HardeningRtTest.java", 2348);
                    partnerGot.set(ex.exchange("pong"));
                } catch (InterruptedException e) {
                    throw new RuntimeException(e);
                }
            });
            partner.start();
            assertEquals("pong", ex.exchange("ping", 50L, TimeUnit.MILLISECONDS));
            RewindHooks.threadJoin(partner, "HardeningRtTest.java", 2356);
            assertEquals("ping", partnerGot.get());
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    @Test
    void pipedStreamsProvideCooperativeBackpressureEofInterruptAndFallback(@TempDir Path dir) throws Exception {
        assertThrows(IllegalArgumentException.class, () -> new RewindPipedInputStream(0));
        assertThrows(IllegalArgumentException.class, () -> new RewindPipedInputStream(-1));

        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("piped-streams");
        cfg.seed = 403L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            // Unconnected errors
            RewindPipedInputStream unconnectedIn = new RewindPipedInputStream();
            RewindPipedOutputStream unconnectedOut = new RewindPipedOutputStream();
            assertThrows(IOException.class, unconnectedIn::read);
            assertThrows(IOException.class, () -> unconnectedOut.write(1));
            assertThrows(IOException.class, () -> unconnectedOut.write(new byte[4], 0, 0));

            // Small buffer (4 bytes) forces cooperative writer blocking until reader drains
            RewindPipedInputStream pin = new RewindPipedInputStream(4);
            RewindPipedOutputStream pout = new RewindPipedOutputStream(pin);
            byte[] payload = new byte[] {10, 20, 30, 40, 50, 60, 70};
            RewindThread writer = new RewindThread(() -> {
                try {
                    pout.write(payload, 0, payload.length);
                    pout.flush();
                    pout.close();
                } catch (IOException e) {
                    throw new RuntimeException(e);
                }
            });
            writer.start();

            byte[] readBuf = new byte[16];
            int total = 0;
            while (true) {
                int n = pin.read(readBuf, total, readBuf.length - total);
                if (n < 0) break;
                total += n;
            }
            RewindHooks.threadJoin(writer, "HardeningRtTest.java", 2404);
            assertEquals(payload.length, total);
            for (int i = 0; i < payload.length; i++) {
                assertEquals(payload[i], readBuf[i]);
            }
            assertThrows(IOException.class, () -> pout.write(1));
            pin.close();
            assertEquals(0, pin.available());
            assertThrows(IOException.class, pin::read);

            // Interrupting a blocked reader throws InterruptedIOException and preserves interrupt flag
            RewindPipedOutputStream out2 = new RewindPipedOutputStream();
            RewindPipedInputStream in2 = new RewindPipedInputStream(out2, 8);
            AtomicBoolean sawInterruptedIo = new AtomicBoolean(false);
            AtomicBoolean preservedInterrupt = new AtomicBoolean(false);
            RewindThread blockedReader = new RewindThread(() -> {
                try {
                    in2.read();
                } catch (InterruptedIOException e) {
                    sawInterruptedIo.set(true);
                    preservedInterrupt.set(Thread.currentThread().isInterrupted());
                } catch (IOException e) {
                    throw new RuntimeException(e);
                }
            });
            blockedReader.start();
            RewindHooks.threadSleep(5L, "HardeningRtTest.java", 2431);
            blockedReader.interrupt();
            RewindHooks.threadJoin(blockedReader, "HardeningRtTest.java", 2433);
            assertTrue(sawInterruptedIo.get());
            assertTrue(preservedInterrupt.get());
            out2.close();
            in2.close();

            // Fallback pairing with non-Rewind PipedOutputStream
            PipedOutputStream rawOut = new PipedOutputStream();
            RewindPipedInputStream rewindIn = new RewindPipedInputStream(rawOut, 8);
            rawOut.write(42);
            rawOut.close();
            assertEquals(42, rewindIn.read());
            assertEquals(-1, rewindIn.read());
            rewindIn.close();
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    @Test
    void cleanerCreateAndReferenceQueueRemoveWorkCooperatively(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("cleaner-rq");
        cfg.seed = 404L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            // Cleaner.create(ThreadFactory) marks created RewindThread with internalJvmBypass
            AtomicReference<RewindThread> cleanerThreadRef = new AtomicReference<>();
            Cleaner cleaner = RewindCleaner.create(r -> {
                RewindThread rt = new RewindThread(r, "custom-cleaner-worker");
                cleanerThreadRef.set(rt);
                return rt;
            });
            assertNotNull(cleanerThreadRef.get());
            assertTrue(cleanerThreadRef.get().isInternalJvmBypass());
            RewindCountDownLatch cleaned = new RewindCountDownLatch(1);
            Cleaner.Cleanable cleanable = cleaner.register(new Object(), cleaned::countDown);
            cleanable.clean();
            assertTrue(cleaned.await(1L, TimeUnit.SECONDS));

            // ReferenceQueue.remove(timeout) & remove()
            ReferenceQueue<Object> rq = new ReferenceQueue<>();
            assertThrows(IllegalArgumentException.class, () -> RewindHooks.referenceQueueRemove(rq, -1L, "t", 1));
            long t0 = RewindHooks.nanoTime();
            assertNull(RewindHooks.referenceQueueRemove(rq, 25L, "HardeningRtTest.java", 2480));
            assertTrue(RewindHooks.nanoTime() - t0 >= TimeUnit.MILLISECONDS.toNanos(25L));

            Object referent = new Object();
            WeakReference<Object> wr = new WeakReference<>(referent, rq);
            RewindThread enqueuer = new RewindThread(() -> {
                try {
                    RewindHooks.threadSleep(15L, "HardeningRtTest.java", 2487);
                    wr.enqueue();
                } catch (InterruptedException e) {
                    throw new RuntimeException(e);
                }
            });
            enqueuer.start();
            Reference<? extends Object> removed = RewindHooks.referenceQueueRemove(rq, "HardeningRtTest.java", 2493);
            assertSame(wr, removed);
            RewindHooks.threadJoin(enqueuer, "HardeningRtTest.java", 2495);

            // Subclass overriding remove() calling super.remove()
            ReferenceQueue<Object> subRq = new ReferenceQueue<>() {
                @Override
                public Reference<? extends Object> remove(long timeout) throws IllegalArgumentException, InterruptedException {
                    return RewindHooks.referenceQueueRemoveSuper(this, timeout, "HardeningRtTest.java", 2502);
                }
            };
            WeakReference<Object> wr2 = new WeakReference<>(referent, subRq);
            wr2.enqueue();
            assertSame(wr2, RewindHooks.referenceQueueRemove(subRq, 10L, "HardeningRtTest.java", 2507));
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }
}
