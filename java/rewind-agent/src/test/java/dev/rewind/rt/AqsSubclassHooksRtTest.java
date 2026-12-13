package dev.rewind.rt;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;

import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Collections;
import java.util.List;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicReference;
import java.util.concurrent.locks.AbstractQueuedLongSynchronizer;
import java.util.concurrent.locks.AbstractQueuedSynchronizer;

import static org.junit.jupiter.api.Assertions.*;

/**
 * F-JVMSEM-09 (A1:BC-09): acquire/release of hand-written AQS subclasses go through {@link RewindAqsHooks}. Under
 * the scheduler, waiters park through it (never inside JDK code): mutual exclusion holds on every seed, a lock that
 * is never released is a deadlock (not unmanaged blocking), interrupts and timeouts keep the JDK contract.
 * Without a session the hooks are the JDK methods.
 */
class AqsSubclassHooksRtTest {

    static final class Mutex extends AbstractQueuedSynchronizer {
        @Override
        protected boolean tryAcquire(int acquires) {
            if (compareAndSetState(0, 1)) {
                setExclusiveOwnerThread(Thread.currentThread());
                return true;
            }
            return false;
        }

        @Override
        protected boolean tryRelease(int releases) {
            if (getState() == 0) {
                throw new IllegalMonitorStateException();
            }
            setExclusiveOwnerThread(null);
            setState(0);
            return true;
        }
    }

    /** Fair variant: a newcomer defers to registered waiters through hasQueuedPredecessors. */
    static final class FairMutex extends AbstractQueuedSynchronizer {
        @Override
        protected boolean tryAcquire(int acquires) {
            return !RewindAqsHooks.hasQueuedPredecessors(this) && compareAndSetState(0, 1);
        }

        @Override
        protected boolean tryRelease(int releases) {
            setState(0);
            return true;
        }
    }

    static final class Latch extends AbstractQueuedSynchronizer {
        Latch(int count) {
            setState(count);
        }

        @Override
        protected int tryAcquireShared(int ignored) {
            return getState() == 0 ? 1 : -1;
        }

        @Override
        protected boolean tryReleaseShared(int ignored) {
            for (;;) {
                int c = getState();
                if (c == 0) {
                    return false;
                }
                if (compareAndSetState(c, c - 1)) {
                    return c == 1;
                }
            }
        }
    }

    static final class LongMutex extends AbstractQueuedLongSynchronizer {
        @Override
        protected boolean tryAcquire(long acquires) {
            return compareAndSetState(0L, acquires);
        }

        @Override
        protected boolean tryRelease(long releases) {
            setState(0L);
            return true;
        }
    }

    private static RewindScheduler.SessionConfig config(Path runDir, long seed) {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = seed;
        cfg.maxSteps = 20_000L;
        return cfg;
    }

    private static final class Counter {
        int value;
        long longValue;
    }

    @Test
    @Timeout(value = 120, unit = TimeUnit.SECONDS)
    void mutualExclusionAndLatchHoldOnEverySeedWithoutUnmanagedBlocking(@TempDir Path dir) throws Exception {
        int contendedSeeds = 0;
        for (long seed = 1; seed <= 12; seed++) {
            Mutex m = new Mutex();
            LongMutex lm = new LongMutex();
            Latch done = new Latch(3);
            Counter c = new Counter();
            AtomicBoolean sawWaiter = new AtomicBoolean();
            RewindScheduler sched = RewindScheduler.startSession(config(dir.resolve("mx" + seed), seed));
            Throwable err = null;
            List<RewindThread> workers = new ArrayList<>();
            try {
                for (int w = 0; w < 3; w++) {
                    RewindThread t = new RewindThread(() -> {
                        for (int k = 0; k < 5; k++) {
                            RewindAqsHooks.acquire(m, 1, "Mx.java", 10);
                            try {
                                int v = c.value;
                                RewindHooks.threadYield("Mx.java", 12);
                                if (RewindAqsHooks.hasQueuedThreads(m)) {
                                    sawWaiter.set(true);
                                }
                                c.value = v + 1;
                            } finally {
                                RewindAqsHooks.release(m, 1, "Mx.java", 15);
                            }
                            RewindAqsHooks.acquire(lm, 1L, "Mx.java", 17);
                            try {
                                long v = c.longValue;
                                RewindHooks.threadYield("Mx.java", 19);
                                c.longValue = v + 1;
                            } finally {
                                RewindAqsHooks.release(lm, 1L, "Mx.java", 21);
                            }
                        }
                        RewindAqsHooks.releaseShared(done, 1, "Mx.java", 24);
                    }, "aqs-w" + w);
                    workers.add(t);
                    t.start();
                }
                RewindAqsHooks.acquireShared(done, 1, "Mx.java", 28);
                for (RewindThread t : workers) {
                    RewindHooks.threadJoin(t, "Mx.java", 30);
                }
            } catch (Throwable t) {
                err = t;
            }
            for (RewindThread t : workers) {
                t.join(10_000L);
            }
            RewindScheduler.SessionResult res = sched.endSession(err);
            assertNull(err, "seed " + seed);
            assertEquals("pass", res.status, "seed " + seed + " failure=" + describe(res));
            assertFalse(res.hadUnmanaged, "seed " + seed);
            assertEquals(15, c.value, "seed " + seed);
            assertEquals(15L, c.longValue, "seed " + seed);
            assertEquals(0, RewindAqsHooks.waiterCountForTest(m), "seed " + seed);
            assertFalse(m.hasQueuedThreads(), "managed waiters never enter the real AQS queue");
            if (sawWaiter.get()) {
                contendedSeeds++;
            }
        }
        assertTrue(contendedSeeds > 0, "some seed must interleave a waiter inside the critical section");
    }

    @Test
    @Timeout(value = 60, unit = TimeUnit.SECONDS)
    void neverReleasedSynchronizerIsReportedAsDeadlock(@TempDir Path dir) throws Exception {
        Mutex m = new Mutex();
        RewindScheduler sched = RewindScheduler.startSession(config(dir.resolve("dl"), 4L));
        Throwable err = null;
        RewindThread owner = new RewindThread(() -> RewindAqsHooks.acquire(m, 1, "Dl.java", 3), "owner");
        RewindThread waiter = new RewindThread(() -> RewindAqsHooks.acquire(m, 1, "Dl.java", 5), "waiter");
        try {
            owner.start();
            RewindHooks.threadJoin(owner, "Dl.java", 8);
            waiter.start();
            RewindHooks.threadJoin(waiter, "Dl.java", 10);
        } catch (Throwable t) {
            err = t;
        }
        owner.join(10_000L);
        waiter.join(10_000L);
        RewindScheduler.SessionResult res = sched.endSession(err);
        assertEquals("deadlock", res.status, describe(res));
        assertFalse(waiter.isAlive(), "the parked waiter unwinds with the abort");
        assertEquals(0, RewindAqsHooks.waiterCountForTest(m));
    }

    @Test
    @Timeout(value = 60, unit = TimeUnit.SECONDS)
    void interruptsAndTimeoutsKeepTheJdkContract(@TempDir Path dir) throws Exception {
        Mutex m = new Mutex();
        List<String> obs = Collections.synchronizedList(new ArrayList<>());
        RewindScheduler sched = RewindScheduler.startSession(config(dir.resolve("intr"), 9L));
        Throwable err = null;
        List<RewindThread> threads = new ArrayList<>();
        try {
            RewindAqsHooks.acquire(m, 1, "In.java", 1);
            RewindThread timed = new RewindThread(() -> {
                try {
                    long t0 = sched.getVirtualTimeNs();
                    boolean got = RewindAqsHooks.tryAcquireNanos(m, 1, 5_000_000L, "In.java", 4);
                    obs.add("timed=" + got + " waited=" + (sched.getVirtualTimeNs() - t0 >= 5_000_000L));
                } catch (InterruptedException e) {
                    obs.add("timed=" + e);
                }
            }, "timed");
            threads.add(timed);
            timed.start();
            RewindHooks.threadJoin(timed, "In.java", 10);

            RewindThread interruptible = new RewindThread(() -> {
                try {
                    RewindAqsHooks.acquireInterruptibly(m, 1, "In.java", 14);
                    obs.add("interruptible=acquired");
                } catch (InterruptedException e) {
                    obs.add("interruptible=InterruptedException flag=" + Thread.currentThread().isInterrupted());
                }
            }, "interruptible");
            threads.add(interruptible);
            interruptible.start();
            RewindHooks.threadInterrupt(interruptible);
            RewindHooks.threadJoin(interruptible, "In.java", 22);

            RewindThread plain = new RewindThread(() -> {
                RewindAqsHooks.acquire(m, 1, "In.java", 25);
                obs.add("plain=acquired flag=" + Thread.interrupted());
                RewindAqsHooks.release(m, 1, "In.java", 27);
            }, "plain");
            threads.add(plain);
            plain.start();
            RewindHooks.threadInterrupt(plain);
            RewindAqsHooks.release(m, 1, "In.java", 31);
            RewindHooks.threadJoin(plain, "In.java", 32);
            try {
                RewindAqsHooks.release(m, 1, "In.java", 34);
                obs.add("unheld=returned");
            } catch (IllegalMonitorStateException e) {
                obs.add("unheld=IllegalMonitorStateException");
            }
        } catch (Throwable t) {
            err = t;
        }
        for (RewindThread t : threads) {
            t.join(10_000L);
        }
        RewindScheduler.SessionResult res = sched.endSession(err);
        assertNull(err);
        assertEquals("pass", res.status, describe(res));
        assertEquals(List.of(
                "timed=false waited=true",
                "interruptible=InterruptedException flag=false",
                "plain=acquired flag=true",
                "unheld=IllegalMonitorStateException"), obs);
    }

    @Test
    @Timeout(value = 60, unit = TimeUnit.SECONDS)
    void fairSynchronizerSeesRegisteredWaitersAsPredecessors(@TempDir Path dir) throws Exception {
        for (long seed = 1; seed <= 6; seed++) {
            FairMutex m = new FairMutex();
            List<String> order = Collections.synchronizedList(new ArrayList<>());
            RewindScheduler sched = RewindScheduler.startSession(config(dir.resolve("fair" + seed), seed));
            Throwable err = null;
            List<RewindThread> threads = new ArrayList<>();
            try {
                RewindAqsHooks.acquire(m, 1, "Fair.java", 1);
                for (int i = 0; i < 3; i++) {
                    final String name = "f" + i;
                    RewindThread t = new RewindThread(() -> {
                        RewindAqsHooks.acquire(m, 1, "Fair.java", 5);
                        order.add(name);
                        RewindAqsHooks.release(m, 1, "Fair.java", 7);
                    }, name);
                    threads.add(t);
                    t.start();
                }
                // Let every thread register before the holder releases.
                while (RewindAqsHooks.getQueueLength(m) < 3) {
                    RewindHooks.threadYield("Fair.java", 12);
                }
                RewindAqsHooks.release(m, 1, "Fair.java", 14);
                for (RewindThread t : threads) {
                    RewindHooks.threadJoin(t, "Fair.java", 16);
                }
            } catch (Throwable t) {
                err = t;
            }
            for (RewindThread t : threads) {
                t.join(10_000L);
            }
            RewindScheduler.SessionResult res = sched.endSession(err);
            assertNull(err, "seed " + seed);
            assertEquals("pass", res.status, "seed " + seed + " " + describe(res));
            assertEquals(3, order.size(), "seed " + seed);
        }
    }

    @Test
    @Timeout(value = 30, unit = TimeUnit.SECONDS)
    void withoutSessionTheHooksAreTheJdkMethods() throws Exception {
        Mutex m = new Mutex();
        RewindAqsHooks.acquire(m, 1, "Plain.java", 1);
        AtomicReference<String> other = new AtomicReference<>();
        Thread t = new Thread(() -> {
            try {
                other.set("try=" + RewindAqsHooks.tryAcquireNanos(m, 1, 0L, "Plain.java", 4)
                        + " queued=" + RewindAqsHooks.hasQueuedThreads(m));
            } catch (InterruptedException e) {
                other.set(e.toString());
            }
        });
        t.start();
        t.join();
        assertEquals("try=false queued=false", other.get());
        assertTrue(RewindAqsHooks.release(m, 1, "Plain.java", 9));
        assertThrows(IllegalMonitorStateException.class, () -> RewindAqsHooks.release(m, 1, "Plain.java", 10));
        Latch latch = new Latch(1);
        assertFalse(RewindAqsHooks.tryAcquireSharedNanos(latch, 1, 0L, "Plain.java", 12));
        assertTrue(RewindAqsHooks.releaseShared(latch, 1, "Plain.java", 13));
        RewindAqsHooks.acquireSharedInterruptibly(latch, 1, "Plain.java", 14);
        LongMutex lm = new LongMutex();
        RewindAqsHooks.acquireInterruptibly(lm, 1L, "Plain.java", 16);
        assertEquals(0, RewindAqsHooks.getQueueLength(m));
        assertTrue(RewindAqsHooks.release(lm, 1L, "Plain.java", 17));
        assertThrows(NullPointerException.class, () -> RewindAqsHooks.acquire((Object) null, 1, "Plain.java", 18));
    }

    private static String describe(RewindScheduler.SessionResult res) {
        return res.status + (res.failure != null ? " " + res.failure.kind + ": " + res.failure.message : "");
    }
}
