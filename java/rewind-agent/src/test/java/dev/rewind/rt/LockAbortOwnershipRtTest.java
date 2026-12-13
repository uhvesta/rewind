package dev.rewind.rt;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;

import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.List;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicReference;
import java.util.concurrent.locks.Condition;

import static org.junit.jupiter.api.Assertions.*;

/**
 * F-RTSOUND-03 (A2:WARM-06): a RewindReentrantLock acquired virtually stays virtual until it is released, even
 * after the session aborts or finishes. It never falls through to the AQS superclass while held.
 */
class LockAbortOwnershipRtTest {

    private static final long MAX_STEPS = 2000L;
    private static final long LOOP_CAP = 200_000_000L;

    private static void spin(String loc) {
        for (long i = 0; i < LOOP_CAP; i++) {
            RewindHooks.onLoopBackEdge(loc);
        }
        fail("spin loop was never stopped by max_steps");
    }

    private static RewindScheduler.SessionConfig config(Path runDir, long seed) {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = seed;
        cfg.maxSteps = MAX_STEPS;
        return cfg;
    }

    private static String name(Throwable t) {
        return t == null ? "ok" : t.getClass().getSimpleName();
    }

    private static List<String> onFreshThread(RewindReentrantLock lock) throws InterruptedException {
        List<String> out = Collections.synchronizedList(new ArrayList<>());
        Thread fresh = new Thread(() -> {
            try {
                lock.unlock();
                out.add("unlock=ok");
            } catch (Throwable t) {
                out.add("unlock=" + name(t));
            }
            boolean got = lock.tryLock();
            out.add("tryLock=" + got);
            if (got) {
                out.add("held=" + lock.isHeldByCurrentThread() + "/" + lock.getHoldCount());
                lock.unlock();
                out.add("lockedAfter=" + lock.isLocked());
            }
        }, "fresh");
        fresh.start();
        fresh.join();
        return out;
    }

    @Test
    @Timeout(value = 60, unit = TimeUnit.SECONDS)
    void virtualHoldIsReleasedVirtuallyAfterAbortAndThreadUnwindsWithAbortError(@TempDir Path dir) throws Exception {
        RewindReentrantLock lock = new RewindReentrantLock();
        RewindReentrantLock neverHeld = new RewindReentrantLock();
        Condition cond = lock.newCondition();
        List<String> obs = Collections.synchronizedList(new ArrayList<>());
        AtomicReference<Throwable> exit = new AtomicReference<>();
        RewindScheduler sched = RewindScheduler.startSession(config(dir.resolve("abort"), 3L));
        RewindThread worker = new RewindThread(() -> {
            try {
                lock.lock();
                try {
                    spin("Worker.java:3");
                } finally {
                    obs.add("held=" + lock.isHeldByCurrentThread() + "/" + lock.getHoldCount());
                    obs.add("locked=" + lock.isLocked());
                    try {
                        cond.signal();
                        obs.add("signal=ok");
                    } catch (Throwable t) {
                        obs.add("signal=" + name(t));
                    }
                    try {
                        cond.await();
                        obs.add("await=returned");
                    } catch (Throwable t) {
                        obs.add("await=" + name(t));
                    }
                    obs.add("heldAfterAwait=" + lock.isHeldByCurrentThread());
                    try {
                        neverHeld.unlock();
                        obs.add("foreignUnlock=ok");
                    } catch (Throwable t) {
                        obs.add("foreignUnlock=" + name(t));
                    }
                    try {
                        lock.unlock();
                        obs.add("unlock=ok");
                    } catch (Throwable t) {
                        obs.add("unlock=" + name(t));
                    }
                    obs.add("lockedAfter=" + lock.isLocked());
                    try {
                        lock.lock();
                        obs.add("relock=acquired");
                        lock.unlock();
                    } catch (Throwable t) {
                        obs.add("relock=" + name(t));
                    }
                }
            } catch (Throwable t) {
                exit.set(t);
            }
        }, "worker");
        Throwable err = null;
        try {
            worker.start();
            RewindHooks.threadJoin(worker, "Main.java", 9);
        } catch (Throwable t) {
            err = t;
        }
        worker.join();
        RewindScheduler.SessionResult res = sched.endSession(err);
        assertEquals("timeout", res.status);
        assertEquals(Arrays.asList(
                "held=true/1", "locked=true", "signal=ok", "await=RewindAbortError", "heldAfterAwait=true",
                "foreignUnlock=IllegalMonitorStateException", "unlock=ok", "lockedAfter=false",
                "relock=RewindAbortError"), obs);
        assertTrue(exit.get() instanceof RewindAbortError, "worker unwinds with the abort: " + exit.get());

        // After the session the same object is a plain ReentrantLock (JDK contract for a non-holder kept).
        assertEquals(Arrays.asList("unlock=IllegalMonitorStateException", "tryLock=true", "held=true/1",
                "lockedAfter=false"), onFreshThread(lock));
    }

    @Test
    @Timeout(value = 60, unit = TimeUnit.SECONDS)
    void conditionAwaitInterruptedByAbortReturnsHoldingTheLock(@TempDir Path dir) throws Exception {
        RewindReentrantLock lock = new RewindReentrantLock();
        Condition cond = lock.newCondition();
        AtomicBoolean waiting = new AtomicBoolean();
        List<String> obs = Collections.synchronizedList(new ArrayList<>());
        AtomicReference<Throwable> exit = new AtomicReference<>();
        RewindScheduler sched = RewindScheduler.startSession(config(dir.resolve("await"), 5L));
        RewindThread waiter = new RewindThread(() -> {
            try {
                lock.lock();
                try {
                    waiting.set(true);
                    cond.await();
                    obs.add("await=returned");
                } finally {
                    obs.add("held=" + lock.isHeldByCurrentThread() + "/" + lock.getHoldCount());
                    try {
                        lock.unlock();
                        obs.add("unlock=ok");
                    } catch (Throwable t) {
                        obs.add("unlock=" + name(t));
                    }
                }
            } catch (Throwable t) {
                exit.set(t);
            }
        }, "waiter");
        Throwable err = null;
        try {
            waiter.start();
            while (true) {
                lock.lock();
                try {
                    if (waiting.get()) {
                        break; // the waiter released the lock inside await
                    }
                } finally {
                    lock.unlock();
                }
                RewindHooks.threadSleep(1L, "Main.java", 4);
            }
            spin("Main.java:7");
        } catch (Throwable t) {
            err = t;
        }
        waiter.join();
        RewindScheduler.SessionResult res = sched.endSession(err);
        assertEquals("timeout", res.status);
        assertEquals(Arrays.asList("held=true/1", "unlock=ok"), obs);
        assertTrue(exit.get() instanceof RewindAbortError, "waiter unwinds with the abort: " + exit.get());
        assertFalse(lock.isLocked());
    }

    @Test
    @Timeout(value = 60, unit = TimeUnit.SECONDS)
    void virtualHoldOutlivingTheSessionExcludesRealAcquirersUntilReleased(@TempDir Path dir) throws Exception {
        RewindReentrantLock lock = new RewindReentrantLock();
        CountDownLatch inFinally = new CountDownLatch(1);
        CountDownLatch release = new CountDownLatch(1);
        List<String> obs = Collections.synchronizedList(new ArrayList<>());
        RewindScheduler sched = RewindScheduler.startSession(config(dir.resolve("finished"), 9L));
        RewindThread worker = new RewindThread(() -> {
            lock.lock();
            try {
                spin("Worker.java:3");
            } finally {
                inFinally.countDown();
                boolean go = false;
                while (!go) {
                    try {
                        go = release.await(30L, TimeUnit.SECONDS);
                    } catch (InterruptedException ignored) {
                        // endSession interrupts leftover session threads
                    }
                }
                obs.add("held=" + lock.isHeldByCurrentThread() + "/" + lock.getHoldCount());
                try {
                    lock.unlock();
                    obs.add("unlock=ok");
                } catch (Throwable t) {
                    obs.add("unlock=" + name(t));
                }
            }
        }, "worker");
        Throwable err = null;
        try {
            worker.start();
            RewindHooks.threadJoin(worker, "Main.java", 9);
        } catch (Throwable t) {
            err = t;
        }
        assertTrue(inFinally.await(30L, TimeUnit.SECONDS));
        RewindScheduler.SessionResult res = sched.endSession(err);
        assertEquals("timeout", res.status);
        assertFalse(RewindScheduler.isActive());

        // Session finished, the worker still holds the lock virtually: a real acquirer must not get in.
        assertEquals(Arrays.asList("unlock=IllegalMonitorStateException", "tryLock=false"), onFreshThread(lock));
        assertTrue(lock.isLocked());

        release.countDown();
        worker.join();
        assertEquals(Arrays.asList("held=true/1", "unlock=ok"), obs);
        assertEquals(Arrays.asList("unlock=IllegalMonitorStateException", "tryLock=true", "held=true/1",
                "lockedAfter=false"), onFreshThread(lock));
    }
}
