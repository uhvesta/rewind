package dev.rewind.rt;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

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
import java.util.concurrent.Future;
import java.util.concurrent.FutureTask;
import java.util.concurrent.ScheduledFuture;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.locks.Condition;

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
                    spinCls.getMethod("spinUntilZero", AtomicInteger.class).invoke(null, count);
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
}
