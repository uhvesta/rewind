package dev.rewind.rt;

import dev.rewind.agent.RewindRunner;
import dev.rewind.rt.EventLog.CanonicalEvent;
import dev.rewind.rt.EventLog.EventKind;
import dev.rewind.rt.RewindScheduler.Mode;
import dev.rewind.rt.RewindScheduler.SessionConfig;
import dev.rewind.rt.RewindScheduler.SessionResult;
import dev.rewind.rt.RewindScheduler.Strategy;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.FieldVisitor;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;

import java.io.InputStream;
import java.lang.reflect.Field;
import java.lang.reflect.Method;
import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.time.Instant;
import java.util.ArrayList;
import java.util.Collections;
import java.util.Date;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.BrokenBarrierException;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.Delayed;
import java.util.concurrent.Future;
import java.util.concurrent.RejectedExecutionException;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;
import java.util.concurrent.locks.Condition;
import java.util.concurrent.locks.Lock;

import static org.junit.jupiter.api.Assertions.*;

/**
 * JSR-166-inspired JDK concurrency conformance suite under {@link RewindScheduler}
 * plus Wave 5.3 / Bonus feature unit and subprocess integration tests.
 */
public class ConcurrencyConformanceTest {

    private static final String SRC = "ConcurrencyConformanceTest.java";

    /**
     * Subprocess target used by wall-clock timeout, parent-death, and stdin-sentinel tests.
     */
    public static class SleepingTarget {
        public static void main(String[] args) throws Exception {
            Thread.sleep(60_000L);
        }
    }

    /**
     * Subprocess probe that inspects {@link RewindRunner#buildEnvConfig()} and starts a brief
     * {@link RewindScheduler} session under real OS environment variables.
     */
    public static class EnvProbe {
        public static void main(String[] args) throws Exception {
            Method buildEnv = RewindRunner.class.getDeclaredMethod("buildEnvConfig");
            buildEnv.setAccessible(true);
            SessionConfig cfg = (SessionConfig) buildEnv.invoke(null);
            RewindScheduler sched = RewindScheduler.startSession(cfg);
            long millis = sched.currentTimeMillis();
            Instant inst = sched.currentInstant();
            sched.endSession(null);
            System.out.println("epochMs=" + millis
                    + ";instMs=" + inst.toEpochMilli()
                    + ";stepCostNs=" + cfg.stepCostNs
                    + ";sleepJitterPct=" + cfg.sleepJitterPct
                    + ";failOnUnmanaged=" + cfg.failOnUnmanaged
                    + ";sleepScaleSite=" + cfg.sleepScaleSite
                    + ";sleepScaleFactor=" + cfg.sleepScaleFactor);
        }
    }

    @FunctionalInterface
    private interface SessionBody {
        void run(RewindScheduler sched) throws Throwable;
    }

    private static SessionConfig newConfig(Path runDir, long seed) {
        SessionConfig cfg = new SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = seed;
        cfg.maxSteps = 20_000L;
        return cfg;
    }

    private static SessionResult executeSession(SessionConfig cfg, SessionBody body) throws Exception {
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            body.run(sched);
        } catch (Throwable t) {
            err = t;
        }
        return sched.endSession(err);
    }

    private static SessionResult runAndExpectPass(Path runDir, long seed, SessionBody body) throws Exception {
        SessionResult res = executeSession(newConfig(runDir, seed), body);
        assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : res.status);
        return res;
    }

    private static SessionConfig copyReplayConfig(Path replayDir, SessionConfig orig, Path origDir) {
        SessionConfig cfg = new SessionConfig();
        cfg.runDir = replayDir;
        cfg.mode = Mode.REPLAY;
        cfg.strategy = orig.strategy;
        cfg.seed = orig.seed;
        cfg.depth = orig.depth;
        cfg.maxSteps = orig.maxSteps;
        cfg.stepCostNs = orig.stepCostNs;
        cfg.sleepJitterPct = orig.sleepJitterPct;
        cfg.failOnUnmanaged = orig.failOnUnmanaged;
        cfg.sleepScaleSite = orig.sleepScaleSite;
        cfg.sleepScaleFactor = orig.sleepScaleFactor;
        cfg.clockEpochMs = orig.clockEpochMs;
        cfg.parentSchedulePath = origDir.resolve("schedule.bin");
        cfg.parentEventsPath = origDir.resolve("events.jsonl");
        return cfg;
    }

    private static RewindThread spawn(SessionBody body, RewindScheduler sched) {
        RewindThread t = new RewindThread(() -> {
            try {
                body.run(sched);
            } catch (RuntimeException | Error e) {
                throw e;
            } catch (Throwable t1) {
                throw new RuntimeException(t1);
            }
        });
        t.start();
        return t;
    }

    private static void sleepV(long ms, int line) {
        try {
            RewindHooks.threadSleep(ms, SRC, line);
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
        }
    }

    private static void joinV(Thread t, int line) {
        try {
            RewindHooks.threadJoin(t, SRC, line);
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
            fail(e);
        }
    }

    private static String javaExe() {
        return Path.of(System.getProperty("java.home"), "bin", "java").toString();
    }

    private static String readAllUtf8(InputStream is) throws Exception {
        byte[] buf = new byte[1024];
        java.io.ByteArrayOutputStream out = new java.io.ByteArrayOutputStream();
        int n;
        while ((n = is.read(buf)) != -1) {
            out.write(buf, 0, n);
        }
        return out.toString(StandardCharsets.UTF_8.name());
    }

    private static void restoreProp(String key, String prev) {
        if (prev == null) {
            System.clearProperty(key);
        } else {
            System.setProperty(key, prev);
        }
    }

    // -------------------------------------------------------------------------
    // 1. JSR-166-Inspired JDK Concurrency Conformance Suite under RewindScheduler
    // -------------------------------------------------------------------------

    @Test
    void reentrantLockFairUnfairReentrancyTryLockAndInterruptibly(@TempDir Path dir) throws Exception {
        runAndExpectPass(dir.resolve("rlock"), 101L, sched -> {
            // Reentrancy, holdCount, isHeldByCurrentThread, tryLock
            for (boolean fair : new boolean[]{false, true}) {
                RewindReentrantLock lock = new RewindReentrantLock(fair);
                assertFalse(lock.isHeldByCurrentThread());
                assertEquals(0, lock.getHoldCount());

                assertTrue(lock.tryLock());
                assertTrue(lock.isHeldByCurrentThread());
                assertEquals(1, lock.getHoldCount());

                lock.lock();
                assertEquals(2, lock.getHoldCount());
                assertTrue(lock.tryLock());
                assertEquals(3, lock.getHoldCount());

                lock.unlock();
                assertEquals(2, lock.getHoldCount());
                lock.unlock();
                assertEquals(1, lock.getHoldCount());
                lock.unlock();
                assertEquals(0, lock.getHoldCount());
                assertFalse(lock.isHeldByCurrentThread());
            }

            // Fair FIFO ordering: T1 queues before T2 while T0 holds lock
            RewindReentrantLock fairLock = new RewindReentrantLock(true);
            List<String> fairOrder = Collections.synchronizedList(new ArrayList<>());
            RewindCountDownLatch t1Queued = new RewindCountDownLatch(1);
            RewindCountDownLatch t2Queued = new RewindCountDownLatch(1);
            fairLock.lock();
            RewindThread f1 = spawn(s -> {
                t1Queued.countDown();
                fairLock.lock();
                try {
                    fairOrder.add("T1");
                } finally {
                    fairLock.unlock();
                }
            }, sched);
            t1Queued.await();
            sleepV(1L, 185);
            RewindThread f2 = spawn(s -> {
                t2Queued.countDown();
                fairLock.lock();
                try {
                    fairOrder.add("T2");
                } finally {
                    fairLock.unlock();
                }
            }, sched);
            t2Queued.await();
            sleepV(1L, 196);
            fairLock.unlock();
            joinV(f1, 198);
            joinV(f2, 199);
            assertEquals(List.of("T1", "T2"), fairOrder);

            // tryLock() false while held, tryLock(timeout) acquires before deadline and times out
            RewindReentrantLock timedLock = new RewindReentrantLock(false);
            RewindCountDownLatch held = new RewindCountDownLatch(1);
            RewindThread holder = spawn(s -> {
                timedLock.lock();
                try {
                    held.countDown();
                    sleepV(30L, 209);
                } finally {
                    timedLock.unlock();
                }
            }, sched);
            held.await();
            assertFalse(timedLock.tryLock());
            assertFalse(timedLock.tryLock(5L, TimeUnit.MILLISECONDS));
            assertTrue(timedLock.tryLock(50L, TimeUnit.MILLISECONDS));
            timedLock.unlock();
            joinV(holder, 218);

            // lockInterruptibly receives InterruptedException cleanly and clears interrupt flag
            RewindReentrantLock intLock = new RewindReentrantLock(false);
            RewindCountDownLatch readyToInterrupt = new RewindCountDownLatch(1);
            AtomicBoolean gotIe = new AtomicBoolean(false);
            AtomicBoolean flagCleared = new AtomicBoolean(false);
            intLock.lock();
            RewindThread waiter = spawn(s -> {
                readyToInterrupt.countDown();
                try {
                    intLock.lockInterruptibly();
                    intLock.unlock();
                } catch (InterruptedException ie) {
                    gotIe.set(true);
                    flagCleared.set(!Thread.currentThread().isInterrupted());
                }
            }, sched);
            readyToInterrupt.await();
            sleepV(2L, 238);
            waiter.interrupt();
            joinV(waiter, 240);
            intLock.unlock();
            assertTrue(gotIe.get(), "Expected InterruptedException from lockInterruptibly()");
            assertTrue(flagCleared.get(), "Expected interrupt flag cleared on InterruptedException");
        });
    }

    @Test
    void conditionAwaitUninterruptiblySignalAllAndTimedWaits(@TempDir Path dir) throws Exception {
        runAndExpectPass(dir.resolve("cond"), 102L, sched -> {
            RewindReentrantLock lock = new RewindReentrantLock(false);
            Condition cond = lock.newCondition();

            // 1) await() + signal()
            AtomicBoolean ready = new AtomicBoolean(false);
            RewindCountDownLatch waiterStarted = new RewindCountDownLatch(1);
            RewindThread tAwait = spawn(s -> {
                lock.lock();
                try {
                    waiterStarted.countDown();
                    while (!ready.get()) {
                        cond.await();
                    }
                } catch (InterruptedException e) {
                    fail(e);
                } finally {
                    lock.unlock();
                }
            }, sched);
            waiterStarted.await();
            lock.lock();
            try {
                ready.set(true);
                cond.signal();
            } finally {
                lock.unlock();
            }
            joinV(tAwait, 278);

            // 2) awaitUninterruptibly() ignores interrupt and preserves interrupt status
            AtomicBoolean unintFlagPreserved = new AtomicBoolean(false);
            AtomicBoolean unintGate = new AtomicBoolean(false);
            RewindCountDownLatch unintEntered = new RewindCountDownLatch(1);
            RewindThread tUnint = spawn(s -> {
                lock.lock();
                try {
                    unintEntered.countDown();
                    while (!unintGate.get()) {
                        cond.awaitUninterruptibly();
                    }
                    unintFlagPreserved.set(Thread.interrupted());
                } finally {
                    lock.unlock();
                }
            }, sched);
            unintEntered.await();
            sleepV(2L, 298);
            tUnint.interrupt();
            sleepV(2L, 300);
            lock.lock();
            try {
                unintGate.set(true);
                cond.signal();
            } finally {
                lock.unlock();
            }
            joinV(tUnint, 308);
            assertTrue(unintFlagPreserved.get(), "awaitUninterruptibly must preserve interrupt flag");

            // 3) signalAll() waking 3 waiters
            AtomicBoolean allGo = new AtomicBoolean(false);
            AtomicInteger wokenCount = new AtomicInteger(0);
            RewindCountDownLatch allWaiting = new RewindCountDownLatch(3);
            List<RewindThread> waiters = new ArrayList<>();
            for (int i = 0; i < 3; i++) {
                waiters.add(spawn(s -> {
                    lock.lock();
                    try {
                        allWaiting.countDown();
                        while (!allGo.get()) {
                            cond.await();
                        }
                        wokenCount.incrementAndGet();
                    } catch (InterruptedException e) {
                        fail(e);
                    } finally {
                        lock.unlock();
                    }
                }, sched));
            }
            allWaiting.await();
            lock.lock();
            try {
                allGo.set(true);
                cond.signalAll();
            } finally {
                lock.unlock();
            }
            for (RewindThread w : waiters) {
                joinV(w, 342);
            }
            assertEquals(3, wokenCount.get());

            // 4) await(timeout, unit): false on timeout, true on signal
            lock.lock();
            try {
                assertFalse(cond.await(10L, TimeUnit.MILLISECONDS));
            } finally {
                lock.unlock();
            }
            AtomicBoolean timedSignaled = new AtomicBoolean(false);
            RewindCountDownLatch timedWaiterUp = new RewindCountDownLatch(1);
            RewindThread signaller = spawn(s -> {
                timedWaiterUp.await();
                sleepV(5L, 357);
                lock.lock();
                try {
                    cond.signal();
                } finally {
                    lock.unlock();
                }
            }, sched);
            lock.lock();
            try {
                timedWaiterUp.countDown();
                timedSignaled.set(cond.await(50L, TimeUnit.MILLISECONDS));
            } finally {
                lock.unlock();
            }
            joinV(signaller, 370);
            assertTrue(timedSignaled.get());

            // 5) awaitNanos: <= 0 on timeout, > 0 on early signal
            lock.lock();
            try {
                long remTimeout = cond.awaitNanos(TimeUnit.MILLISECONDS.toNanos(10L));
                assertTrue(remTimeout <= 0L, "Expected <= 0 on awaitNanos timeout, got " + remTimeout);
            } finally {
                lock.unlock();
            }
            RewindCountDownLatch nanosUp = new RewindCountDownLatch(1);
            RewindThread nanosSignaller = spawn(s -> {
                nanosUp.await();
                sleepV(5L, 385);
                lock.lock();
                try {
                    cond.signal();
                } finally {
                    lock.unlock();
                }
            }, sched);
            long remEarly;
            lock.lock();
            try {
                nanosUp.countDown();
                remEarly = cond.awaitNanos(TimeUnit.MILLISECONDS.toNanos(50L));
            } finally {
                lock.unlock();
            }
            joinV(nanosSignaller, 399);
            assertTrue(remEarly > 0L, "Expected > 0 on early signal in awaitNanos, got " + remEarly);

            // 6) awaitUntil(Date) returns false when virtual deadline expires
            lock.lock();
            try {
                Date deadline = new Date(RewindHooks.currentTimeMillis() + 15L);
                assertFalse(cond.awaitUntil(deadline));
            } finally {
                lock.unlock();
            }
        });
    }

    @Test
    void semaphoreFairUnfairPermitsAndTimeouts(@TempDir Path dir) throws Exception {
        runAndExpectPass(dir.resolve("sem"), 103L, sched -> {
            for (boolean fair : new boolean[]{false, true}) {
                RewindSemaphore sem = new RewindSemaphore(3, fair);
                assertEquals(3, sem.availablePermits());
                assertTrue(sem.tryAcquire());
                assertEquals(2, sem.availablePermits());
                sem.acquire(2);
                assertEquals(0, sem.availablePermits());
                assertFalse(sem.tryAcquire());
                assertFalse(sem.tryAcquire(5L, TimeUnit.MILLISECONDS));
                sem.release(3);
                assertEquals(3, sem.availablePermits());

                RewindThread releaser = spawn(s -> {
                    sleepV(10L, 431);
                    sem.release(2);
                }, sched);
                assertEquals(3, sem.drainPermits());
                assertEquals(0, sem.availablePermits());
                assertTrue(sem.tryAcquire(2, 50L, TimeUnit.MILLISECONDS));
                assertEquals(0, sem.availablePermits());
                sem.release(2);
                joinV(releaser, 439);
            }
        });
    }

    @Test
    void countDownLatchMultiWorkerAndTimedAwait(@TempDir Path dir) throws Exception {
        runAndExpectPass(dir.resolve("latch"), 104L, sched -> {
            RewindCountDownLatch latch = new RewindCountDownLatch(3);
            assertEquals(3L, latch.getCount());
            assertFalse(latch.await(5L, TimeUnit.MILLISECONDS));

            RewindThread w1 = spawn(s -> {
                sleepV(5L, 452);
                latch.countDown();
            }, sched);
            RewindThread w2 = spawn(s -> {
                sleepV(10L, 456);
                latch.countDown();
            }, sched);
            RewindThread w3 = spawn(s -> {
                sleepV(15L, 460);
                latch.countDown();
            }, sched);

            assertTrue(latch.await(100L, TimeUnit.MILLISECONDS));
            assertEquals(0L, latch.getCount());
            latch.await();
            joinV(w1, 466);
            joinV(w2, 467);
            joinV(w3, 468);
        });
    }

    @Test
    void cyclicBarrierGenerationsTimeoutBrokenAndReset(@TempDir Path dir) throws Exception {
        runAndExpectPass(dir.resolve("barrier"), 105L, sched -> {
            AtomicInteger genActions = new AtomicInteger(0);
            RewindCyclicBarrier barrier = new RewindCyclicBarrier(3, genActions::incrementAndGet);

            // Multi-generation barrier pass
            for (int gen = 1; gen <= 2; gen++) {
                List<RewindThread> parties = new ArrayList<>();
                for (int p = 0; p < 2; p++) {
                    parties.add(spawn(s -> {
                        try {
                            barrier.await();
                        } catch (Exception e) {
                            fail(e);
                        }
                    }, sched));
                }
                barrier.await();
                for (RewindThread pt : parties) {
                    joinV(pt, 493);
                }
                assertEquals(gen, genActions.get());
            }

            // Timeout breaks barrier and causes BrokenBarrierException on sibling
            AtomicBoolean siblingBroken = new AtomicBoolean(false);
            RewindCountDownLatch siblingWaiting = new RewindCountDownLatch(1);
            RewindThread sibling = spawn(s -> {
                siblingWaiting.countDown();
                try {
                    barrier.await();
                } catch (BrokenBarrierException bbe) {
                    siblingBroken.set(true);
                } catch (Exception e) {
                    fail(e);
                }
            }, sched);
            siblingWaiting.await();
            assertThrows(TimeoutException.class, () -> barrier.await(10L, TimeUnit.MILLISECONDS));
            assertTrue(barrier.isBroken());
            joinV(sibling, 515);
            assertTrue(siblingBroken.get(), "Sibling must observe BrokenBarrierException");

            // reset() clears broken state and allows reuse
            barrier.reset();
            assertFalse(barrier.isBroken());
            RewindThread p1 = spawn(s -> {
                try {
                    barrier.await();
                } catch (Exception e) {
                    fail(e);
                }
            }, sched);
            RewindThread p2 = spawn(s -> {
                try {
                    barrier.await();
                } catch (Exception e) {
                    fail(e);
                }
            }, sched);
            barrier.await();
            joinV(p1, 535);
            joinV(p2, 536);
            assertEquals(3, genActions.get());
        });
    }

    @Test
    void phaserRegistrationMultiPhaseDeregisterAndTimedAwait(@TempDir Path dir) throws Exception {
        runAndExpectPass(dir.resolve("phaser"), 106L, sched -> {
            RewindPhaser phaser = new RewindPhaser(1);
            assertEquals(0, phaser.rewindGetPhase());
            assertEquals(1, phaser.getRegisteredParties());

            phaser.register();
            phaser.bulkRegister(2);
            assertEquals(4, phaser.getRegisteredParties());

            List<Integer> observedPhases = Collections.synchronizedList(new ArrayList<>());
            RewindThread p1 = spawn(s -> {
                observedPhases.add(phaser.arriveAndAwaitAdvance());
                observedPhases.add(phaser.arriveAndDeregister());
            }, sched);
            RewindThread p2 = spawn(s -> {
                observedPhases.add(phaser.arriveAndAwaitAdvance());
                observedPhases.add(phaser.arriveAndDeregister());
            }, sched);
            RewindThread p3 = spawn(s -> {
                observedPhases.add(phaser.arriveAndAwaitAdvance());
                observedPhases.add(phaser.arriveAndDeregister());
            }, sched);

            int nextPhase = phaser.arriveAndAwaitAdvance();
            assertEquals(1, nextPhase);
            assertEquals(1, phaser.rewindGetPhase());

            int phase2 = phaser.arriveAndAwaitAdvance();
            assertEquals(2, phase2);
            joinV(p1, 573);
            joinV(p2, 574);
            joinV(p3, 575);
            assertEquals(1, phaser.getRegisteredParties());
            assertEquals(6, observedPhases.size());

            // awaitAdvanceInterruptibly times out when unarrived party remains
            phaser.register();
            assertThrows(TimeoutException.class,
                    () -> phaser.awaitAdvanceInterruptibly(phaser.rewindGetPhase(), 10L, TimeUnit.MILLISECONDS));
            phaser.arriveAndDeregister();
            phaser.arriveAndDeregister();
            assertTrue(phaser.isTerminated());
        });
    }

    @Test
    void stampedLockReadWriteOptimisticConvertAndViews(@TempDir Path dir) throws Exception {
        runAndExpectPass(dir.resolve("stamped"), 107L, sched -> {
            RewindStampedLock sl = new RewindStampedLock();

            // Write lock + unlockWrite
            long ws = sl.writeLock();
            assertTrue(sl.isWriteLocked());
            sl.unlockWrite(ws);
            assertFalse(sl.isWriteLocked());

            // Concurrent read locks
            long rs1 = sl.readLock();
            long rs2 = sl.readLock();
            assertTrue(sl.isReadLocked());
            assertEquals(2, sl.getReadLockCount());
            sl.unlockRead(rs1);
            sl.unlockRead(rs2);
            assertFalse(sl.isReadLocked());

            // tryOptimisticRead + validate before and after concurrent write
            long opt1 = sl.tryOptimisticRead();
            assertNotEquals(0L, opt1);
            assertTrue(sl.validate(opt1));

            RewindCountDownLatch optChecked = new RewindCountDownLatch(1);
            RewindThread writer = spawn(s -> {
                optChecked.await();
                long w = sl.writeLock();
                try {
                    sleepV(5L, 621);
                } finally {
                    sl.unlockWrite(w);
                }
            }, sched);
            long opt2 = sl.tryOptimisticRead();
            assertTrue(sl.validate(opt2));
            optChecked.countDown();
            joinV(writer, 628);
            assertFalse(sl.validate(opt2), "Optimistic stamp must be invalidated after write");

            // tryConvertToWriteLock: succeeds from sole read lock, fails when shared
            long soleRead = sl.readLock();
            long converted = sl.tryConvertToWriteLock(soleRead);
            assertNotEquals(0L, converted);
            assertTrue(sl.isWriteLocked());
            sl.unlockWrite(converted);

            long rA = sl.readLock();
            long rB = sl.readLock();
            assertEquals(0L, sl.tryConvertToWriteLock(rA));
            sl.unlockRead(rA);
            sl.unlockRead(rB);

            // asReadLock / asWriteLock views
            Lock readView = sl.asReadLock();
            Lock writeView = sl.asWriteLock();
            readView.lock();
            assertTrue(sl.isReadLocked());
            readView.unlock();
            writeView.lock();
            assertTrue(sl.isWriteLocked());
            writeView.unlock();
            assertFalse(sl.isWriteLocked());
        });
    }

    @Test
    void exchangerBidirectionalAndTimedTimeout(@TempDir Path dir) throws Exception {
        runAndExpectPass(dir.resolve("exchanger"), 108L, sched -> {
            RewindExchanger<String> ex = new RewindExchanger<>();
            AtomicReference<String> fromPartner = new AtomicReference<>();
            RewindThread partner = spawn(s -> {
                try {
                    fromPartner.set(ex.exchange("from-partner"));
                } catch (InterruptedException e) {
                    fail(e);
                }
            }, sched);

            String fromMain = ex.exchange("from-main");
            joinV(partner, 671);
            assertEquals("from-partner", fromMain);
            assertEquals("from-main", fromPartner.get());

            assertThrows(TimeoutException.class,
                    () -> ex.exchange("lonely", 10L, TimeUnit.MILLISECONDS));
        });
    }

    @Test
    void blockingQueuesArrayLinkedSynchronousAndDelayQueue(@TempDir Path dir) throws Exception {
        runAndExpectPass(dir.resolve("queues"), 109L, sched -> {
            // 1) ArrayBlockingQueue bounded put/take + timed offer/poll
            RewindArrayBlockingQueue<String> abq = new RewindArrayBlockingQueue<>(1);
            abq.put("a1");
            assertFalse(abq.offer("a2", 5L, TimeUnit.MILLISECONDS));
            RewindThread abqConsumer = spawn(s -> {
                sleepV(5L, 688);
                try {
                    assertEquals("a1", abq.take());
                } catch (InterruptedException e) {
                    fail(e);
                }
            }, sched);
            assertTrue(abq.offer("a2", 50L, TimeUnit.MILLISECONDS));
            joinV(abqConsumer, 696);
            assertEquals("a2", abq.poll(10L, TimeUnit.MILLISECONDS));
            assertNull(abq.poll(5L, TimeUnit.MILLISECONDS));

            // 2) LinkedBlockingQueue bounded put/take + timed offer/poll
            RewindLinkedBlockingQueue<String> lbq = new RewindLinkedBlockingQueue<>(1);
            lbq.put("l1");
            assertFalse(lbq.offer("l2", 5L, TimeUnit.MILLISECONDS));
            RewindThread lbqConsumer = spawn(s -> {
                sleepV(5L, 706);
                try {
                    assertEquals("l1", lbq.take());
                } catch (InterruptedException e) {
                    fail(e);
                }
            }, sched);
            assertTrue(lbq.offer("l2", 50L, TimeUnit.MILLISECONDS));
            joinV(lbqConsumer, 714);
            assertEquals("l2", lbq.poll(10L, TimeUnit.MILLISECONDS));
            assertNull(lbq.poll(5L, TimeUnit.MILLISECONDS));

            // 3) SynchronousQueue direct handoff + timed offer/poll timeouts
            RewindSynchronousQueue<String> sq = new RewindSynchronousQueue<>();
            assertFalse(sq.offer("nobody", 5L, TimeUnit.MILLISECONDS));
            assertNull(sq.poll(5L, TimeUnit.MILLISECONDS));
            AtomicReference<String> received = new AtomicReference<>();
            RewindThread sqConsumer = spawn(s -> {
                try {
                    received.set(sq.take());
                } catch (InterruptedException e) {
                    fail(e);
                }
            }, sched);
            sq.put("handoff-val");
            joinV(sqConsumer, 732);
            assertEquals("handoff-val", received.get());

            // 4) DelayQueue backed by RewindHooks.nanoTime() yields items in virtual delay order
            final class VirtualDelayedItem implements Delayed {
                final String name;
                final long triggerNano;

                VirtualDelayedItem(String name, long delayMs) {
                    this.name = name;
                    this.triggerNano = RewindHooks.nanoTime() + TimeUnit.MILLISECONDS.toNanos(delayMs);
                }

                @Override
                public long getDelay(TimeUnit unit) {
                    long remNs = triggerNano - RewindHooks.nanoTime();
                    return unit.convert(remNs, TimeUnit.NANOSECONDS);
                }

                @Override
                public int compareTo(Delayed o) {
                    return Long.compare(this.getDelay(TimeUnit.NANOSECONDS), o.getDelay(TimeUnit.NANOSECONDS));
                }
            }

            RewindDelayQueue<VirtualDelayedItem> dq = new RewindDelayQueue<>();
            dq.put(new VirtualDelayedItem("d50", 50L));
            dq.put(new VirtualDelayedItem("d10", 10L));
            dq.put(new VirtualDelayedItem("d30", 30L));

            assertNull(dq.poll(5L, TimeUnit.MILLISECONDS));
            List<String> taken = new ArrayList<>();
            taken.add(dq.take().name);
            taken.add(dq.take().name);
            taken.add(dq.take().name);
            assertEquals(List.of("d10", "d30", "d50"), taken);
        });
    }

    @Test
    void completableFutureAndThreadPoolExecutorConformance(@TempDir Path dir) throws Exception {
        runAndExpectPass(dir.resolve("cf-tpe"), 110L, sched -> {
            // CompletableFuture: complete(), supplyAsync, thenApply, thenCombine, allOf, get(timeout)
            RewindCompletableFuture<Integer> manual = new RewindCompletableFuture<>();
            assertThrows(TimeoutException.class, () -> manual.get(5L, TimeUnit.MILLISECONDS));
            manual.complete(10);
            assertEquals(10, manual.get());

            CompletableFuture<Integer> cf1 = RewindHooks.cfSupplyAsync(() -> {
                sleepV(5L, 782);
                return 21;
            }).thenApply(x -> x * 2);

            CompletableFuture<Integer> cf2 = RewindHooks.cfSupplyAsync(() -> {
                sleepV(8L, 787);
                return 8;
            });

            CompletableFuture<Integer> combined = cf1.thenCombine(cf2, Integer::sum);
            RewindCompletableFuture.allOfDeterministic(cf1, cf2, combined).get();
            assertEquals(50, combined.get());

            // ThreadPoolExecutor: core/max pool, bounded queue + RejectedExecutionException, submit + Future.get, shutdown
            RewindThreadPoolExecutor tpe = new RewindThreadPoolExecutor(
                    1, 2, 10L, TimeUnit.MILLISECONDS, new RewindArrayBlockingQueue<>(1));
            RewindCountDownLatch running1 = new RewindCountDownLatch(1);
            RewindCountDownLatch gate1 = new RewindCountDownLatch(1);
            RewindCountDownLatch running2 = new RewindCountDownLatch(1);
            RewindCountDownLatch gate2 = new RewindCountDownLatch(1);

            Future<String> f1 = tpe.submit(() -> {
                running1.countDown();
                gate1.await();
                return "t1";
            });
            running1.await();

            // Queued in capacity-1 queue
            Future<String> fQueued = tpe.submit(() -> "queued");
            // Exceeds core=1 + queue=1 -> spawns max=2 worker
            Future<String> f2 = tpe.submit(() -> {
                running2.countDown();
                gate2.await();
                return "t2";
            });
            running2.await();

            // Now maxPool=2 workers busy AND queue=1 full -> RejectedExecutionException
            assertThrows(RejectedExecutionException.class, () -> tpe.submit(() -> "overflow"));

            gate1.countDown();
            gate2.countDown();
            assertEquals("t1", RewindHooks.futureGet(f1));
            assertEquals("queued", RewindHooks.futureGet(fQueued));
            assertEquals("t2", RewindHooks.futureGet(f2));

            tpe.shutdown();
            assertTrue(tpe.awaitTermination(2L, TimeUnit.SECONDS));
            assertTrue(tpe.isTerminated());
        });
    }

    @Test
    void multiPrimitiveDeterministicReplayParity(@TempDir Path dir) throws Exception {
        SessionBody scenario = sched -> {
            RewindReentrantLock lock = new RewindReentrantLock(true);
            Condition cond = lock.newCondition();
            RewindSemaphore sem = new RewindSemaphore(1, true);
            RewindCountDownLatch latch = new RewindCountDownLatch(2);
            RewindArrayBlockingQueue<Integer> q = new RewindArrayBlockingQueue<>(2);
            RewindCompletableFuture<Integer> cf = new RewindCompletableFuture<>();
            AtomicInteger sum = new AtomicInteger(0);

            RewindThread w1 = spawn(s -> {
                try {
                    sem.acquire();
                    lock.lock();
                    try {
                        q.put(10);
                        cond.signalAll();
                    } finally {
                        lock.unlock();
                        sem.release();
                    }
                    latch.countDown();
                } catch (InterruptedException e) {
                    fail(e);
                }
            }, sched);

            RewindThread w2 = spawn(s -> {
                try {
                    sem.acquire();
                    lock.lock();
                    try {
                        while (q.isEmpty()) {
                            cond.await(20L, TimeUnit.MILLISECONDS);
                        }
                        sum.addAndGet(q.take());
                    } finally {
                        lock.unlock();
                        sem.release();
                    }
                    cf.complete(sum.get() + 5);
                    latch.countDown();
                } catch (InterruptedException e) {
                    fail(e);
                }
            }, sched);

            latch.await();
            assertEquals(15, cf.get());
            joinV(w1, 886);
            joinV(w2, 887);
        };

        Path runDir = dir.resolve("parity-run");
        SessionConfig runCfg = newConfig(runDir, 777L);
        SessionResult runRes = executeSession(runCfg, scenario);
        assertEquals("pass", runRes.status);

        Path replayDir = dir.resolve("parity-replay");
        SessionResult replayRes = executeSession(copyReplayConfig(replayDir, runCfg, runDir), scenario);
        assertEquals("pass", replayRes.status);
        assertEquals(runRes.eventHash, replayRes.eventHash);
    }

    // -------------------------------------------------------------------------
    // 2. Wave 5.3 + Bonus Features Unit & Subprocess Integration Tests
    // -------------------------------------------------------------------------

    @Test
    void stepCostNsWakesSleeperBeforeBusyThreadExitsAndLogsTimingMargin(@TempDir Path dir) throws Exception {
        // (a) Expiring Thread.sleep(5ms) and Condition.await(5ms) against a busy runnable thread
        // executing RewindHooks.onStep(...) with stepCostNs = 1_000_000L (1ms/step)
        Path wakeDir = dir.resolve("stepcost-wake");
        SessionConfig wakeCfg = newConfig(wakeDir, 0L);
        wakeCfg.strategy = Strategy.WAKEUP;
        wakeCfg.stepCostNs = 1_000_000L;

        AtomicBoolean busyExited = new AtomicBoolean(false);
        AtomicInteger busyIter = new AtomicInteger(0);
        AtomicInteger busyIterAtSleepWake = new AtomicInteger(-1);
        AtomicBoolean busyExitedAtSleepWake = new AtomicBoolean(true);

        SessionResult wakeRes = executeSession(wakeCfg, sched -> {
            RewindThread busy = spawn(s -> {
                for (int i = 0; i < 100; i++) {
                    busyIter.incrementAndGet();
                    RewindHooks.onStep("BusyLoop", SRC, 932, "loop");
                }
                busyExited.set(true);
            }, sched);

            RewindHooks.threadSleep(5L, SRC, 938);
            busyIterAtSleepWake.set(busyIter.get());
            busyExitedAtSleepWake.set(busyExited.get());

            joinV(busy, 950);
        });
        assertEquals("pass", wakeRes.status);
        assertFalse(busyExitedAtSleepWake.get(), "Sleeper must wake before busy thread exits");
        assertTrue(busyIterAtSleepWake.get() > 0 && busyIterAtSleepWake.get() < 100,
                "Expected 0 < busyIter < 100 at sleep wake, was " + busyIterAtSleepWake.get());

        // Same check with Condition.await(5ms)
        Path condWakeDir = dir.resolve("stepcost-cond-wake");
        SessionConfig condWakeCfg = newConfig(condWakeDir, 0L);
        condWakeCfg.strategy = Strategy.WAKEUP;
        condWakeCfg.stepCostNs = 1_000_000L;

        AtomicBoolean condBusyExited = new AtomicBoolean(false);
        AtomicInteger condBusyIter = new AtomicInteger(0);
        AtomicInteger busyIterAtCondWake = new AtomicInteger(-1);
        AtomicBoolean busyExitedAtCondWake = new AtomicBoolean(true);

        SessionResult condWakeRes = executeSession(condWakeCfg, sched -> {
            RewindReentrantLock lock = new RewindReentrantLock();
            Condition cond = lock.newCondition();
            RewindThread busy = spawn(s -> {
                for (int i = 0; i < 100; i++) {
                    condBusyIter.incrementAndGet();
                    RewindHooks.onStep("BusyCondLoop", SRC, 965, "loop");
                }
                condBusyExited.set(true);
            }, sched);

            lock.lock();
            try {
                assertFalse(cond.await(5L, TimeUnit.MILLISECONDS));
            } finally {
                lock.unlock();
            }
            busyIterAtCondWake.set(condBusyIter.get());
            busyExitedAtCondWake.set(condBusyExited.get());

            joinV(busy, 978);
        });
        assertEquals("pass", condWakeRes.status);
        assertFalse(busyExitedAtCondWake.get(), "Condition.await(5ms) must expire before busy thread exits");
        assertTrue(busyIterAtCondWake.get() > 0 && busyIterAtCondWake.get() < 100,
                "Expected 0 < busyIter < 100 at cond wake, was " + busyIterAtCondWake.get());

        // (b) Failure after timed wait/sleep expired due to stepCostNs while another thread was runnable
        Path failDir = dir.resolve("stepcost-fail");
        SessionConfig failCfg = newConfig(failDir, 302L);
        failCfg.strategy = Strategy.WAKEUP;
        failCfg.stepCostNs = 1_000_000L;

        SessionBody failBody = sched -> {
            RewindThread busy = spawn(s -> {
                for (int i = 0; i < 100; i++) {
                    RewindHooks.onStep("BusyFailLoop", SRC, 995, "loop");
                }
            }, sched);
            RewindHooks.threadSleep(5L, SRC, 998);
            joinV(busy, 999);
            fail("post-sleep assertion failed");
        };

        SessionResult failRes = executeSession(failCfg, failBody);
        assertEquals("fail", failRes.status);
        assertNotNull(failRes.failure);
        assertNotNull(failRes.failure.detail);
        assertTrue(failRes.failure.detail.contains("timing_margin"), "detail=" + failRes.failure.detail);

        String json = RewindScheduler.formatWorkerResultJson(failRes);
        assertTrue(json.contains("\"detail\""), "JSON missing detail: " + json);
        assertTrue(json.contains("timing_margin"), "JSON missing timing_margin: " + json);

        List<CanonicalEvent> events = EventLog.readAll(failDir.resolve("events.jsonl"));
        boolean sawDiag = false;
        boolean sawRunEndTimingMargin = false;
        for (CanonicalEvent ev : events) {
            if ("diag.timing_margin".equals(ev.op) && "timing_margin".equals(ev.res)) {
                sawDiag = true;
            }
            if (ev.kind == EventKind.RUN_END && ev.detail != null && ev.detail.contains("timing_margin=true")) {
                sawRunEndTimingMargin = true;
            }
        }
        assertTrue(sawDiag, "Expected diag.timing_margin event in events.jsonl");
        assertTrue(sawRunEndTimingMargin, "Expected timing_margin=true in RUN_END detail");

        // (c) Deterministic replay with stepCostNs > 0 yields identical eventHash & virtualTimeNs
        Path replayDir = dir.resolve("stepcost-replay");
        SessionResult replayRes = executeSession(copyReplayConfig(replayDir, failCfg, failDir), failBody);
        assertEquals("fail", replayRes.status);
        assertEquals(failRes.eventHash, replayRes.eventHash);
        assertEquals(failRes.virtualTimeNs, replayRes.virtualTimeNs);

        // (d) Parsing via -Drewind.stepCostNs=... and RewindRunner.buildConfig
        String prevProp = System.getProperty("rewind.stepCostNs");
        try {
            System.setProperty("rewind.stepCostNs", "1234567");
            SessionConfig parsed = new SessionConfig();
            RewindScheduler.applySystemProperties(parsed);
            assertEquals(1_234_567L, parsed.stepCostNs);
        } finally {
            restoreProp("rewind.stepCostNs", prevProp);
        }

        Map<String, Object> cfgMap = new HashMap<>();
        cfgMap.put("stepCostNs", 987654L);
        SessionConfig built = RewindRunner.buildConfig(cfgMap);
        assertEquals(987_654L, built.stepCostNs);
    }

    @Test
    void sleepJitterPctDeterministicBoundedAndZeroDefault(@TempDir Path dir) throws Exception {
        long requestedNs = TimeUnit.MILLISECONDS.toNanos(100L);

        // Default sleepJitterPct == 0 -> exact sleep across seeds
        for (long seed : new long[]{1L, 2L, 3L}) {
            Path runDir = dir.resolve("jitter-zero-" + seed);
            SessionConfig cfg = newConfig(runDir, seed);
            assertEquals(0, cfg.sleepJitterPct);
            SessionResult res = executeSession(cfg, sched -> RewindHooks.threadSleep(100L, SRC, 1039));
            assertEquals("pass", res.status);
            assertEquals(requestedNs, res.virtualTimeNs);
            List<CanonicalEvent> events = EventLog.readAll(runDir.resolve("events.jsonl"));
            CanonicalEvent sleepEv = events.stream()
                    .filter(e -> e.kind == EventKind.SLEEP)
                    .findFirst()
                    .orElseThrow();
            assertEquals("jitter_ns=0", sleepEv.detail);
        }

        // Non-zero sleepJitterPct = 20 -> deterministic, bounded in [0, 20%], varies across seeds, replays identically
        long maxJitterNs = (requestedNs * 20L) / 100L;
        List<Long> observedDeltas = new ArrayList<>();
        for (long seed = 10L; seed < 18L; seed++) {
            Path runDir = dir.resolve("jitter-20-" + seed);
            SessionConfig cfg = newConfig(runDir, seed);
            cfg.sleepJitterPct = 20;
            SessionResult res = executeSession(cfg, sched -> RewindHooks.threadSleep(100L, SRC, 1057));
            assertEquals("pass", res.status);
            assertTrue(res.virtualTimeNs >= requestedNs && res.virtualTimeNs <= requestedNs + maxJitterNs,
                    "Out of bounds vtime: " + res.virtualTimeNs);
            observedDeltas.add(res.virtualTimeNs - requestedNs);
        }
        assertTrue(observedDeltas.stream().distinct().count() > 1,
                "Expected sleep jitter to vary across seeds: " + observedDeltas);

        // Fixed seed run vs replay produces identical virtualTimeNs and eventHash
        Path origDir = dir.resolve("jitter-rep-orig");
        SessionConfig origCfg = newConfig(origDir, 4242L);
        origCfg.sleepJitterPct = 20;
        SessionBody jitterBody = sched -> RewindHooks.threadSleep(100L, SRC, 1070);
        SessionResult origRes = executeSession(origCfg, jitterBody);

        Path repDir = dir.resolve("jitter-rep-replay");
        SessionResult repRes = executeSession(copyReplayConfig(repDir, origCfg, origDir), jitterBody);
        assertEquals(origRes.eventHash, repRes.eventHash);
        assertEquals(origRes.virtualTimeNs, repRes.virtualTimeNs);

        // Parsing via -Drewind.sleepJitterPct and RewindRunner.buildConfig
        String prevProp = System.getProperty("rewind.sleepJitterPct");
        try {
            System.setProperty("rewind.sleepJitterPct", "25");
            SessionConfig parsed = new SessionConfig();
            RewindScheduler.applySystemProperties(parsed);
            assertEquals(25, parsed.sleepJitterPct);
        } finally {
            restoreProp("rewind.sleepJitterPct", prevProp);
        }

        Map<String, Object> cfgMap = new HashMap<>();
        cfgMap.put("sleepJitterPct", 30);
        assertEquals(30, RewindRunner.buildConfig(cfgMap).sleepJitterPct);
    }

    @Test
    void sleepScaleSiteAndFactorZeroTwoXNeverAndAliases(@TempDir Path dir) throws Exception {
        // 1) 0x skips sleep (delta_ns=0) and immediately times out Condition.await / Future.get at matching site,
        //    while leaving non-matching sites unscaled
        Path zeroDir = dir.resolve("scale-0x");
        SessionConfig zeroCfg = newConfig(zeroDir, 501L);
        zeroCfg.sleepScaleSite = "ScaledSite.java:42";
        zeroCfg.sleepScaleFactor = "0x";

        SessionResult zeroRes = executeSession(zeroCfg, sched -> {
            RewindCountDownLatch bgDone = new RewindCountDownLatch(1);
            RewindThread bg = spawn(s -> {
                try {
                    bgDone.await();
                } catch (InterruptedException ignored) {
                }
            }, sched);

            // Matching sleep -> 0ns
            long t0 = sched.getVirtualTimeNs();
            RewindHooks.threadSleep(500L, "ScaledSite.java", 42);
            assertEquals(t0, sched.getVirtualTimeNs());

            // Non-matching sleep -> unscaled 10ms
            RewindHooks.threadSleep(10L, "UnscaledSite.java", 99);
            assertEquals(t0 + TimeUnit.MILLISECONDS.toNanos(10L), sched.getVirtualTimeNs());

            // Matching Condition.await -> immediately returns false without advancing clock
            RewindReentrantLock lock = new RewindReentrantLock();
            Condition cond = lock.newCondition();
            long beforeCond = sched.getVirtualTimeNs();
            lock.lock();
            try {
                RewindLoc.set("ScaledSite.java:42");
                assertFalse(cond.await(200L, TimeUnit.MILLISECONDS));
            } finally {
                lock.unlock();
            }
            assertEquals(beforeCond, sched.getVirtualTimeNs());

            // Matching Future.get -> immediately throws TimeoutException without advancing clock
            java.util.concurrent.FutureTask<String> ft = new java.util.concurrent.FutureTask<>(() -> "never");
            long beforeFt = sched.getVirtualTimeNs();
            assertThrows(TimeoutException.class,
                    () -> RewindHooks.futureGet(ft, 200L, TimeUnit.MILLISECONDS, "ScaledSite.java", 42));
            assertEquals(beforeFt, sched.getVirtualTimeNs());

            bgDone.countDown();
            joinV(bg, 1185);
        });
        assertEquals("pass", zeroRes.status, () -> zeroRes.failure != null ? zeroRes.failure.message : zeroRes.status);
        List<CanonicalEvent> zeroEvents = EventLog.readAll(zeroDir.resolve("events.jsonl"));
        assertTrue(zeroEvents.stream().anyMatch(e -> e.kind == EventKind.SLEEP && "delta_ns=0".equals(e.res)));

        // 2) 2x doubles sleep duration and timed-wait timeout duration at matching site
        Path twoXDir = dir.resolve("scale-2x");
        SessionConfig twoXCfg = newConfig(twoXDir, 502L);
        twoXCfg.sleepScaleSite = "ScaledSite.java:77";
        twoXCfg.sleepScaleFactor = "2x";

        SessionResult twoXRes = executeSession(twoXCfg, sched -> {
            RewindCountDownLatch bgDone = new RewindCountDownLatch(1);
            RewindThread bg = spawn(s -> {
                try {
                    bgDone.await();
                } catch (InterruptedException ignored) {
                }
            }, sched);

            long t0 = sched.getVirtualTimeNs();
            RewindHooks.threadSleep(10L, "ScaledSite.java", 77);
            assertEquals(t0 + TimeUnit.MILLISECONDS.toNanos(20L), sched.getVirtualTimeNs());

            RewindReentrantLock lock = new RewindReentrantLock();
            Condition cond = lock.newCondition();
            long beforeCond = sched.getVirtualTimeNs();
            lock.lock();
            try {
                RewindLoc.set("ScaledSite.java:77");
                assertFalse(cond.await(15L, TimeUnit.MILLISECONDS));
            } finally {
                lock.unlock();
            }
            assertEquals(beforeCond + TimeUnit.MILLISECONDS.toNanos(30L), sched.getVirtualTimeNs());

            java.util.concurrent.FutureTask<String> ft = new java.util.concurrent.FutureTask<>(() -> "never");
            long beforeFt = sched.getVirtualTimeNs();
            assertThrows(TimeoutException.class,
                    () -> RewindHooks.futureGet(ft, 25L, TimeUnit.MILLISECONDS, "ScaledSite.java", 77));
            assertEquals(beforeFt + TimeUnit.MILLISECONDS.toNanos(50L), sched.getVirtualTimeNs());

            bgDone.countDown();
            joinV(bg, 1230);
        });
        assertEquals("pass", twoXRes.status, () -> twoXRes.failure != null ? twoXRes.failure.message : twoXRes.status);

        // 3) "never" drives virtual timeout cleanly (status == "timeout")
        Path neverDir = dir.resolve("scale-never");
        SessionConfig neverCfg = newConfig(neverDir, 503L);
        neverCfg.timeoutVirtualNs = TimeUnit.MILLISECONDS.toNanos(50L);
        neverCfg.sleepScaleSite = "ScaledSite.java:88";
        neverCfg.sleepScaleFactor = "never";
        SessionResult neverRes = executeSession(neverCfg, sched -> RewindHooks.threadSleep(5L, "ScaledSite.java", 88));
        assertEquals("timeout", neverRes.status);

        // 4) Alias parsing (REWIND_SLEEP_SITE / REWIND_SLEEP_SCALE) via applySystemProperties & buildConfig
        String prevSite = System.getProperty("rewind.sleepSite");
        String prevScale = System.getProperty("rewind.sleepScale");
        try {
            System.setProperty("rewind.sleepSite", "Foo.java:12");
            System.setProperty("rewind.sleepScale", "0.5x");
            SessionConfig parsed = new SessionConfig();
            RewindScheduler.applySystemProperties(parsed);
            assertEquals("Foo.java:12", parsed.sleepScaleSite);
            assertEquals("0.5x", parsed.sleepScaleFactor);
        } finally {
            restoreProp("rewind.sleepSite", prevSite);
            restoreProp("rewind.sleepScale", prevScale);
        }

        Map<String, Object> aliasMap = new HashMap<>();
        aliasMap.put("sleepSite", "Bar.java:34");
        aliasMap.put("sleepScale", "3x");
        SessionConfig aliasCfg = RewindRunner.buildConfig(aliasMap);
        assertEquals("Bar.java:34", aliasCfg.sleepScaleSite);
        assertEquals("3x", aliasCfg.sleepScaleFactor);
    }

    @Test
    void failOnUnmanagedAndReplayableFlagBehavior(@TempDir Path dir) throws Exception {
        // 1) Clean run has replayable == true
        SessionResult cleanRes = runAndExpectPass(dir.resolve("clean"), 601L,
                sched -> RewindHooks.threadSleep(5L, SRC, 1207));
        assertTrue(cleanRes.replayable);
        assertFalse(cleanRes.hadUnmanaged);
        assertTrue(RewindScheduler.formatWorkerResultJson(cleanRes).contains("\"replayable\":true"));

        // 2) Monitor handoff with failOnUnmanaged = false -> UNMANAGED(monitor_handoff), replayable=false, pass
        Path handoffPassDir = dir.resolve("handoff-pass");
        SessionConfig passCfg = newConfig(handoffPassDir, 602L);
        passCfg.unmanagedBlockMs = 1500L;
        passCfg.failOnUnmanaged = false;
        SessionResult handoffPassRes = executeSession(passCfg, sched -> {
            Object rawMonitor = new Object();
            AtomicBoolean holding = new AtomicBoolean(false);
            RewindThread owner = spawn(s -> {
                synchronized (rawMonitor) {
                    holding.set(true);
                    sleepV(40L, 1223);
                }
            }, sched);
            while (!holding.get()) {
                RewindHooks.threadYield(SRC, 1227);
            }
            synchronized (rawMonitor) {
                assertTrue(holding.get());
            }
            joinV(owner, 1232);
        });
        assertEquals("pass", handoffPassRes.status);
        assertTrue(handoffPassRes.hadUnmanaged);
        assertFalse(handoffPassRes.replayable);
        assertTrue(RewindScheduler.formatWorkerResultJson(handoffPassRes).contains("\"replayable\":false"));
        List<CanonicalEvent> passEvents = EventLog.readAll(handoffPassDir.resolve("events.jsonl"));
        assertTrue(passEvents.stream().anyMatch(e -> e.kind == EventKind.UNMANAGED && "monitor_handoff".equals(e.op)));

        // 3) Monitor handoff with failOnUnmanaged = true -> unmanaged_error, hadUnmanaged=true, replayable=false
        Path handoffFailDir = dir.resolve("handoff-fail");
        SessionConfig failCfg = newConfig(handoffFailDir, 603L);
        failCfg.unmanagedBlockMs = 1500L;
        failCfg.failOnUnmanaged = true;
        SessionResult handoffFailRes = executeSession(failCfg, sched -> {
            Object rawMonitor = new Object();
            AtomicBoolean holding = new AtomicBoolean(false);
            RewindThread owner = spawn(s -> {
                synchronized (rawMonitor) {
                    holding.set(true);
                    sleepV(40L, 1252);
                }
            }, sched);
            while (!holding.get()) {
                RewindHooks.threadYield(SRC, 1256);
            }
            synchronized (rawMonitor) {
                // Watchdog aborts here with unmanaged_error and wakes owner to release rawMonitor
                assertTrue(holding.get());
            }
            joinV(owner, 1262);
        });
        assertEquals("unmanaged_error", handoffFailRes.status);
        assertTrue(handoffFailRes.hadUnmanaged);
        assertFalse(handoffFailRes.replayable);
        assertTrue(RewindScheduler.formatWorkerResultJson(handoffFailRes).contains("\"replayable\":false"));
        List<CanonicalEvent> failEvents = EventLog.readAll(handoffFailDir.resolve("events.jsonl"));
        assertTrue(failEvents.stream().anyMatch(e -> e.kind == EventKind.UNMANAGED && "monitor_handoff".equals(e.op)));

        // 4) Parsing via -Drewind.failOnUnmanaged=true and RewindRunner.buildConfig
        String prevProp = System.getProperty("rewind.failOnUnmanaged");
        try {
            System.setProperty("rewind.failOnUnmanaged", "true");
            SessionConfig parsed = new SessionConfig();
            RewindScheduler.applySystemProperties(parsed);
            assertTrue(parsed.failOnUnmanaged);
        } finally {
            restoreProp("rewind.failOnUnmanaged", prevProp);
        }

        Map<String, Object> cfgMap = new HashMap<>();
        cfgMap.put("failOnUnmanaged", true);
        assertTrue(RewindRunner.buildConfig(cfgMap).failOnUnmanaged);
    }

    @Test
    void processSupportIsProcessAliveAndJvmInternalThreads() {
        long selfPid = RewindProcessSupport.currentPid();
        assertTrue(selfPid > 0L);
        assertTrue(RewindProcessSupport.isProcessAlive(selfPid));
        assertFalse(RewindProcessSupport.isProcessAlive(0L));
        assertFalse(RewindProcessSupport.isProcessAlive(-1L));
        assertFalse(RewindProcessSupport.isProcessAlive(999_999_999L));

        assertTrue(RewindScheduler.isRewindRuntimeInternalThread("rewind-parent-guard"));
        assertTrue(RewindScheduler.isRewindRuntimeInternalThread("rewind-stdin-sentinel"));
        assertFalse(RewindScheduler.isJvmInternalThread("rewind-parent-guard"));
        assertFalse(RewindScheduler.isJvmInternalThread("rewind-stdin-sentinel"));
        assertFalse(RewindScheduler.isJvmInternalThreadObj(new Thread(() -> {}, "rewind-parent-guard")));
        Thread regGuard = new Thread(() -> {}, "rewind-parent-guard");
        RewindScheduler.registerRuntimeInternalThread(regGuard);
        assertTrue(RewindScheduler.isJvmInternalThreadObj(regGuard));
    }

    @Test
    void subprocessWallTimeoutParentDeathAndStdinSentinelHaltWith137(@TempDir Path dir) throws Exception {
        String cp = System.getProperty("java.class.path");
        String java = javaExe();

        // (a) REWIND_WALL_TIMEOUT_MS=250 with REWIND_UNMANAGED_BLOCK_MS=0 -> exit 137 within 10s
        ProcessBuilder wallPb = new ProcessBuilder(
                java, "-XX:+UseSerialGC", "-XX:-UsePerfData", "-cp", cp,
                "dev.rewind.agent.RewindRunner", "--main", SleepingTarget.class.getName()
        );
        wallPb.redirectErrorStream(true);
        wallPb.environment().put("REWIND_HOME", dir.resolve("home-wall").toString());
        wallPb.environment().put("REWIND_WALL_TIMEOUT_MS", "250");
        wallPb.environment().put("REWIND_UNMANAGED_BLOCK_MS", "0");
        Process wallProc = wallPb.start();
        assertTrue(wallProc.waitFor(10L, TimeUnit.SECONDS), "Wall timeout subprocess did not halt in 10s");
        assertEquals(137, wallProc.exitValue(), "Wall timeout output: " + readAllUtf8(wallProc.getInputStream()));

        // (b) REWIND_PARENT_PID set to an exited child process -> exit 137 within 10s
        Process deadParent = new ProcessBuilder("/bin/sh", "-c", "exit 0").start();
        long deadPid = deadParent.pid();
        assertEquals(0, deadParent.waitFor());

        ProcessBuilder parentPb = new ProcessBuilder(
                java, "-XX:+UseSerialGC", "-XX:-UsePerfData", "-cp", cp,
                "dev.rewind.agent.RewindRunner", "--main", SleepingTarget.class.getName()
        );
        parentPb.redirectErrorStream(true);
        parentPb.environment().put("REWIND_HOME", dir.resolve("home-parent").toString());
        parentPb.environment().put("REWIND_PARENT_PID", Long.toString(deadPid));
        parentPb.environment().put("REWIND_UNMANAGED_BLOCK_MS", "0");
        Process parentProc = parentPb.start();
        assertTrue(parentProc.waitFor(10L, TimeUnit.SECONDS), "Parent-death subprocess did not halt in 10s");
        assertEquals(137, parentProc.exitValue(), "Parent death output: " + readAllUtf8(parentProc.getInputStream()));

        // (c) REWIND_STDIN_SENTINEL=1 with stdin pipe closed immediately -> exit 137 within 10s
        ProcessBuilder stdinPb = new ProcessBuilder(
                java, "-XX:+UseSerialGC", "-XX:-UsePerfData", "-cp", cp,
                "dev.rewind.agent.RewindRunner", "--main", SleepingTarget.class.getName()
        );
        stdinPb.redirectErrorStream(true);
        stdinPb.environment().put("REWIND_HOME", dir.resolve("home-stdin").toString());
        stdinPb.environment().put("REWIND_STDIN_SENTINEL", "1");
        stdinPb.environment().put("REWIND_UNMANAGED_BLOCK_MS", "0");
        Process stdinProc = stdinPb.start();
        stdinProc.getOutputStream().close();
        assertTrue(stdinProc.waitFor(10L, TimeUnit.SECONDS), "Stdin-sentinel subprocess did not halt in 10s");
        assertEquals(137, stdinProc.exitValue(), "Stdin sentinel output: " + readAllUtf8(stdinProc.getInputStream()));
    }

    @Test
    void staticMutationTrackerExcludesLoggingFrameworks() throws Exception {
        assertTrue(RewindStaticMutationTracker.isExcludedLoggingClass("org/slf4j/LoggerFactory"));
        assertTrue(RewindStaticMutationTracker.isExcludedLoggingClass("org/apache/log4j/LogManager"));
        assertTrue(RewindStaticMutationTracker.isExcludedLoggingClass("ch/qos/logback/classic/Logger"));
        assertTrue(RewindStaticMutationTracker.isExcludedLoggingClass("org/apache/logging/log4j/LogManager"));
        assertTrue(RewindStaticMutationTracker.isExcludedLoggingClass("java/util/logging/Logger"));
        assertFalse(RewindStaticMutationTracker.isExcludedLoggingClass("com/example/MyApp"));

        RewindStaticMutationTracker.clearRegistry();
        try {
            byte[] slf4jBytes = generateStaticIntHolderClass("org/slf4j/RewindTestSlf4jHelper");
            byte[] appBytes = generateStaticIntHolderClass("com/example/RewindTestAppState");

            ClassLoader memLoader = new ClassLoader(ConcurrencyConformanceTest.class.getClassLoader()) {
                @Override
                protected Class<?> findClass(String name) throws ClassNotFoundException {
                    if ("org.slf4j.RewindTestSlf4jHelper".equals(name)) {
                        return defineClass(name, slf4jBytes, 0, slf4jBytes.length);
                    }
                    if ("com.example.RewindTestAppState".equals(name)) {
                        return defineClass(name, appBytes, 0, appBytes.length);
                    }
                    return super.findClass(name);
                }
            };

            Class<?> slf4jCls = Class.forName("org.slf4j.RewindTestSlf4jHelper", true, memLoader);
            Class<?> appCls = Class.forName("com.example.RewindTestAppState", true, memLoader);

            RewindStaticMutationTracker.registerUserClass("org/slf4j/RewindTestSlf4jHelper", memLoader, false);
            RewindStaticMutationTracker.registerUserClass("com/example/RewindTestAppState", memLoader, false);

            RewindStaticMutationTracker.Snapshot beforeSlf4jOnly = RewindStaticMutationTracker.captureSnapshot();
            Field slf4jCounter = slf4jCls.getField("counter");
            slf4jCounter.setInt(null, 42);
            RewindStaticMutationTracker.Snapshot afterSlf4jOnly = RewindStaticMutationTracker.captureSnapshot();

            List<String> slf4jDiffs = RewindStaticMutationTracker.diff(beforeSlf4jOnly, afterSlf4jOnly, "Slf4jTest");
            assertTrue(slf4jDiffs.isEmpty(), "Excluded SLF4J class must produce zero diffs, got: " + slf4jDiffs);

            // Positive control: mutating non-excluded user class produces a diff
            Field appCounter = appCls.getField("counter");
            appCounter.setInt(null, 99);
            RewindStaticMutationTracker.Snapshot afterApp = RewindStaticMutationTracker.captureSnapshot();
            List<String> appDiffs = RewindStaticMutationTracker.diff(afterSlf4jOnly, afterApp, "AppTest");
            assertEquals(1, appDiffs.size(), "Expected diff for non-excluded class: " + appDiffs);
            assertTrue(appDiffs.get(0).contains("RewindTestAppState.counter"));
        } finally {
            RewindStaticMutationTracker.clearRegistry();
        }
    }

    private static byte[] generateStaticIntHolderClass(String internalName) {
        ClassWriter cw = new ClassWriter(0);
        cw.visit(Opcodes.V1_8, Opcodes.ACC_PUBLIC, internalName, null, "java/lang/Object", null);
        FieldVisitor fv = cw.visitField(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "counter", "I", null, 0);
        fv.visitEnd();
        MethodVisitor mv = cw.visitMethod(Opcodes.ACC_PUBLIC, "<init>", "()V", null, null);
        mv.visitCode();
        mv.visitVarInsn(Opcodes.ALOAD, 0);
        mv.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/Object", "<init>", "()V", false);
        mv.visitInsn(Opcodes.RETURN);
        mv.visitMaxs(1, 1);
        mv.visitEnd();
        cw.visitEnd();
        return cw.toByteArray();
    }

    @Test
    void clockEpochOverridesStartVirtualWallClockAtConfiguredEpoch(@TempDir Path dir) throws Exception {
        // 1) System properties via applySystemProperties: rewind.clockEpochMs, rewind.clockEpochNs, rewind.virtualEpochMs
        String prevMs = System.getProperty("rewind.clockEpochMs");
        String prevNs = System.getProperty("rewind.clockEpochNs");
        String prevVirt = System.getProperty("rewind.virtualEpochMs");
        try {
            System.clearProperty("rewind.clockEpochNs");
            System.clearProperty("rewind.virtualEpochMs");
            System.setProperty("rewind.clockEpochMs", "1750000000123");
            SessionConfig cfgMs = newConfig(dir.resolve("epoch-prop-ms"), 801L);
            RewindScheduler.applySystemProperties(cfgMs);
            SessionResult rMs = executeSession(cfgMs, sched -> {
                assertEquals(1750000000123L, sched.currentTimeMillis());
                assertEquals(1750000000123L, sched.currentInstant().toEpochMilli());
            });
            assertEquals("pass", rMs.status);

            System.clearProperty("rewind.clockEpochMs");
            System.setProperty("rewind.virtualEpochMs", "1760000000456");
            SessionConfig cfgVirt = newConfig(dir.resolve("epoch-prop-virt"), 802L);
            RewindScheduler.applySystemProperties(cfgVirt);
            SessionResult rVirt = executeSession(cfgVirt, sched -> {
                assertEquals(1760000000456L, sched.currentTimeMillis());
                assertEquals(1760000000456L, sched.currentInstant().toEpochMilli());
            });
            assertEquals("pass", rVirt.status);

            System.clearProperty("rewind.virtualEpochMs");
            System.setProperty("rewind.clockEpochNs", "1770000000789000000");
            SessionConfig cfgNs = newConfig(dir.resolve("epoch-prop-ns"), 803L);
            RewindScheduler.applySystemProperties(cfgNs);
            SessionResult rNs = executeSession(cfgNs, sched -> {
                assertEquals(1770000000789L, sched.currentTimeMillis());
                assertEquals(1770000000789L, sched.currentInstant().toEpochMilli());
            });
            assertEquals("pass", rNs.status);
        } finally {
            restoreProp("rewind.clockEpochMs", prevMs);
            restoreProp("rewind.clockEpochNs", prevNs);
            restoreProp("rewind.virtualEpochMs", prevVirt);
        }

        // 2) Real OS env vars via EnvProbe subprocess:
        //    REWIND_CLOCK_EPOCH_MS, REWIND_CLOCK_EPOCH_NS, REWIND_VIRTUAL_EPOCH_MS,
        //    plus Wave 5.3 env vars (REWIND_STEP_COST_NS, REWIND_SLEEP_JITTER_PCT, REWIND_FAIL_ON_UNMANAGED,
        //    REWIND_SLEEP_SCALE_SITE, REWIND_SLEEP_SCALE_FACTOR)
        String cp = System.getProperty("java.class.path");
        String java = javaExe();

        Map<String, String> env1 = new HashMap<>();
        env1.put("REWIND_CLOCK_EPOCH_MS", "1780000000111");
        env1.put("REWIND_STEP_COST_NS", "500000");
        env1.put("REWIND_SLEEP_JITTER_PCT", "15");
        env1.put("REWIND_FAIL_ON_UNMANAGED", "true");
        env1.put("REWIND_SLEEP_SCALE_SITE", "Probe.java:10");
        env1.put("REWIND_SLEEP_SCALE_FACTOR", "2x");
        String out1 = runEnvProbe(java, cp, env1);
        assertTrue(out1.contains("epochMs=1780000000111"), out1);
        assertTrue(out1.contains("instMs=1780000000111"), out1);
        assertTrue(out1.contains("stepCostNs=500000"), out1);
        assertTrue(out1.contains("sleepJitterPct=15"), out1);
        assertTrue(out1.contains("failOnUnmanaged=true"), out1);
        assertTrue(out1.contains("sleepScaleSite=Probe.java:10"), out1);
        assertTrue(out1.contains("sleepScaleFactor=2x"), out1);

        Map<String, String> env2 = new HashMap<>();
        env2.put("REWIND_CLOCK_EPOCH_NS", "1790000000222000000");
        String out2 = runEnvProbe(java, cp, env2);
        assertTrue(out2.contains("epochMs=1790000000222"), out2);
        assertTrue(out2.contains("instMs=1790000000222"), out2);

        Map<String, String> env3 = new HashMap<>();
        env3.put("REWIND_VIRTUAL_EPOCH_MS", "1800000000333");
        String out3 = runEnvProbe(java, cp, env3);
        assertTrue(out3.contains("epochMs=1800000000333"), out3);
        assertTrue(out3.contains("instMs=1800000000333"), out3);
    }

    private static String runEnvProbe(String java, String cp, Map<String, String> extraEnv) throws Exception {
        ProcessBuilder pb = new ProcessBuilder(
                java, "-XX:+UseSerialGC", "-XX:-UsePerfData", "-cp", cp, EnvProbe.class.getName()
        );
        pb.redirectErrorStream(true);
        pb.environment().putAll(extraEnv);
        Process p = pb.start();
        String out = readAllUtf8(p.getInputStream());
        assertTrue(p.waitFor(10L, TimeUnit.SECONDS), "EnvProbe timed out: " + out);
        assertEquals(0, p.exitValue(), "EnvProbe failed: " + out);
        return out.trim();
    }
}
