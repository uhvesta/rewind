package dev.rewind.rt;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;

import java.io.ByteArrayOutputStream;
import java.io.PrintStream;
import java.lang.reflect.Field;
import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.List;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicLong;

import static org.junit.jupiter.api.Assertions.*;

/**
 * F-RTSOUND-19: a virtual RewindReentrantLock hold that survived an abort must not block other threads forever.
 * Holds of the thread that ended the session (and of exited threads) are dropped when the session finishes; a
 * hold of a thread that is still alive delays other acquirers for at most the teardown join budget
 * ({@code rewind.teardownJoinMs}), after which they continue with the real lock. While the aborted session is
 * still unwinding, a thread inside its critical section is not overtaken within that bound (F-RTSOUND-03).
 */
class DetachedLockBoundRtTest {

    private static final long MAX_STEPS = 2000L;
    private static final long LOOP_CAP = 200_000_000L;
    private static final String WARNING = "[rewind] lock still held by thread worker of an aborted session after ";

    private final String savedTeardown = System.getProperty(RewindScheduler.TEARDOWN_JOIN_MS_PROPERTY);

    @AfterEach
    void restore() {
        if (savedTeardown == null) {
            System.clearProperty(RewindScheduler.TEARDOWN_JOIN_MS_PROPERTY);
        } else {
            System.setProperty(RewindScheduler.TEARDOWN_JOIN_MS_PROPERTY, savedTeardown);
        }
        Thread.interrupted(); // an abort supervisor interrupt of this (session) thread must not leak
    }

    private static void bound(long ms) {
        System.setProperty(RewindScheduler.TEARDOWN_JOIN_MS_PROPERTY, Long.toString(ms));
    }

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

    private static Object virtualSession(RewindReentrantLock lock) throws Exception {
        Field f = RewindReentrantLock.class.getDeclaredField("virtualSession");
        f.setAccessible(true);
        return f.get(lock);
    }

    /** The session thread may be interrupted by the abort supervisor; keep waiting. */
    private static void awaitQuietly(CountDownLatch latch) {
        long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(30L);
        while (System.nanoTime() < deadline) {
            try {
                if (latch.await(100L, TimeUnit.MILLISECONDS)) {
                    return;
                }
            } catch (InterruptedException ignored) {
                // abort supervisor
            }
        }
        fail("latch not released within 30s");
    }

    private static void joinQuietly(Thread t, long ms) {
        long deadline = System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(ms);
        while (t.isAlive() && System.nanoTime() < deadline) {
            try {
                t.join(50L);
            } catch (InterruptedException ignored) {
                // abort supervisor
            }
        }
    }

    private static void awaitParked(Thread t) {
        long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(30L);
        while (System.nanoTime() < deadline) {
            Thread.State s = t.getState();
            if (s == Thread.State.WAITING || s == Thread.State.TIMED_WAITING) {
                return;
            }
            Thread.yield();
        }
        fail(t.getName() + " never parked: " + t.getState());
    }

    private static Thread daemon(Runnable r, String name) {
        Thread t = new Thread(r, name);
        t.setDaemon(true);
        return t;
    }

    /** Worker that takes {@code lock} virtually, spins into the max_steps abort and then stays inside its
     * critical section until {@code release} opens. */
    private static RewindThread stuckHolder(RewindReentrantLock lock, CountDownLatch inFinally,
                                            CountDownLatch release, List<String> obs) {
        return new RewindThread(() -> {
            lock.lock();
            try {
                spin("Worker.java:3");
            } finally {
                inFinally.countDown();
                awaitQuietly(release);
                try {
                    lock.unlock();
                    obs.add("worker.unlock=ok");
                } catch (Throwable t) {
                    obs.add("worker.unlock=" + name(t));
                }
            }
        }, "worker");
    }

    // The review's scenario: `lock.lock(); work(); lock.unlock();` without finally on the session thread, and an
    // abort inside work(). Once that thread ended the session, nothing can release the hold any more.
    @Test
    @Timeout(value = 60, unit = TimeUnit.SECONDS)
    void holdLeakedBySessionThreadIsDroppedWhenItEndsTheSession(@TempDir Path dir) throws Exception {
        bound(60_000L); // far beyond the test timeout: only dropping the hold lets the others in
        RewindReentrantLock lock = new RewindReentrantLock();
        RewindScheduler sched = RewindScheduler.startSession(config(dir.resolve("leak"), 3L));
        RewindThread spinner = new RewindThread(() -> {
            try {
                spin("Worker.java:3");
            } catch (Throwable ignored) {
                // unwinds with the abort
            }
        }, "spinner");
        Throwable err = null;
        try {
            lock.lock();
            spinner.start();
            RewindHooks.threadJoin(spinner, "Main.java", 9);
            lock.unlock(); // skipped by the abort: no finally
        } catch (Throwable t) {
            err = t;
        }
        assertTrue(err instanceof RewindAbortError, "the session thread unwinds with the abort: " + err);
        joinQuietly(spinner, 30_000L);
        RewindScheduler.SessionResult res = sched.endSession(err);
        assertEquals("timeout", res.status);

        List<String> out = Collections.synchronizedList(new ArrayList<>());
        Thread fresh = daemon(() -> {
            boolean got = lock.tryLock();
            out.add("tryLock=" + got);
            if (got) {
                lock.unlock();
            }
            lock.lock();
            out.add("lock=acquired/" + lock.getHoldCount());
            lock.unlock();
            out.add("lockedAfter=" + lock.isLocked());
        }, "fresh");
        fresh.start();
        joinQuietly(fresh, 30_000L);
        assertFalse(fresh.isAlive(), "lock() after the session must not wait for the session thread's leaked hold");
        assertEquals(Arrays.asList("tryLock=true", "lock=acquired/1", "lockedAfter=false"), out);
        assertFalse(lock.isHeldByCurrentThread());
        assertNull(virtualSession(lock), "a lock without virtual holds must not pin the finished session");
    }

    @Test
    @Timeout(value = 60, unit = TimeUnit.SECONDS)
    void holdOfLiveThreadOfAbortedSessionDelaysOthersOnlyForTheBound(@TempDir Path dir) throws Exception {
        bound(300L); // endSession's join of the stuck worker
        RewindReentrantLock lock = new RewindReentrantLock();
        CountDownLatch inFinally = new CountDownLatch(1);
        CountDownLatch release = new CountDownLatch(1);
        List<String> obs = Collections.synchronizedList(new ArrayList<>());
        RewindScheduler sched = RewindScheduler.startSession(config(dir.resolve("live"), 9L));
        RewindThread worker = stuckHolder(lock, inFinally, release, obs);
        Throwable err = null;
        try {
            worker.start();
            RewindHooks.threadJoin(worker, "Main.java", 9);
        } catch (Throwable t) {
            err = t;
        }
        awaitQuietly(inFinally);
        RewindScheduler.SessionResult res = sched.endSession(err);
        assertEquals("timeout", res.status);
        assertTrue(worker.isAlive());

        final long boundMs = 400L;
        bound(boundMs);
        List<String> out = Collections.synchronizedList(new ArrayList<>());
        AtomicLong waitedNs = new AtomicLong();
        ByteArrayOutputStream errBytes = new ByteArrayOutputStream();
        PrintStream savedErr = System.err;
        System.setErr(new PrintStream(errBytes, true));
        try {
            Thread fresh = daemon(() -> {
                out.add("tryLock=" + lock.tryLock());
                try {
                    out.add("tryLock50ms=" + lock.tryLock(50L, TimeUnit.MILLISECONDS));
                } catch (InterruptedException e) {
                    out.add("tryLock50ms=" + name(e));
                }
                long t0 = System.nanoTime();
                lock.lock();
                waitedNs.set(System.nanoTime() - t0);
                out.add("lock=acquired/" + lock.getHoldCount());
                lock.unlock();
                lock.lock(); // same lock, same session: bounded again, warned once
                lock.unlock();
                out.add("again=ok");
            }, "fresh");
            fresh.start();
            joinQuietly(fresh, 30_000L);
            assertFalse(fresh.isAlive(), "lock() must fall back to the real lock after the bound");
        } finally {
            System.setErr(savedErr);
        }
        assertEquals(Arrays.asList("tryLock=false", "tryLock50ms=false", "lock=acquired/1", "again=ok"), out);
        assertTrue(waitedNs.get() >= TimeUnit.MILLISECONDS.toNanos(boundMs),
                "not overtaken within the bound: waited " + waitedNs.get() + "ns");
        String text = new String(errBytes.toByteArray(), StandardCharsets.UTF_8);
        int first = text.indexOf(WARNING);
        assertTrue(first >= 0, "stderr: " + text);
        assertEquals(-1, text.indexOf(WARNING, first + 1), "one warning per lock: " + text);
        assertTrue(text.contains("; continuing with the real lock"), text);

        // lockInterruptibly stays interruptible while it waits.
        bound(60_000L);
        List<String> intr = Collections.synchronizedList(new ArrayList<>());
        Thread waiter = daemon(() -> {
            try {
                lock.lockInterruptibly();
                intr.add("acquired");
                lock.unlock();
            } catch (InterruptedException e) {
                intr.add("interrupted");
            }
        }, "interruptible");
        waiter.start();
        awaitParked(waiter);
        waiter.interrupt();
        joinQuietly(waiter, 30_000L);
        assertEquals(Collections.singletonList("interrupted"), intr);

        release.countDown();
        joinQuietly(worker, 30_000L);
        assertEquals(Collections.singletonList("worker.unlock=ok"), obs);
        assertFalse(lock.isLocked());
        assertTrue(lock.tryLock());
        lock.unlock();
        assertNull(virtualSession(lock), "a lock without virtual holds must not pin the finished session");
    }

    // F-RTSOUND-03 guard: while the aborted session is still unwinding, a thread inside its critical section keeps
    // excluding outside acquirers (within the bound, here far longer than the test).
    @Test
    @Timeout(value = 60, unit = TimeUnit.SECONDS)
    void holderUnwindingInAbortedSessionIsNotOvertakenWithinTheBound(@TempDir Path dir) throws Exception {
        bound(60_000L);
        RewindReentrantLock lock = new RewindReentrantLock();
        CountDownLatch inFinally = new CountDownLatch(1);
        CountDownLatch release = new CountDownLatch(1);
        List<String> obs = Collections.synchronizedList(new ArrayList<>());
        RewindScheduler sched = RewindScheduler.startSession(config(dir.resolve("unwinding"), 11L));
        RewindThread worker = stuckHolder(lock, inFinally, release, obs);
        Throwable err = null;
        try {
            worker.start();
            RewindHooks.threadJoin(worker, "Main.java", 9);
        } catch (Throwable t) {
            err = t;
        }
        assertTrue(err instanceof RewindAbortError, "aborted: " + err);
        awaitQuietly(inFinally);

        Thread outsider = daemon(() -> {
            lock.lock();
            obs.add("outsider.acquired");
            lock.unlock();
        }, "outsider");
        outsider.start();
        awaitParked(outsider);
        assertTrue(obs.isEmpty(), "outsider overtook the unwinding holder: " + obs);
        release.countDown();
        joinQuietly(worker, 30_000L);
        joinQuietly(outsider, 30_000L);
        assertEquals(Arrays.asList("worker.unlock=ok", "outsider.acquired"), obs);

        RewindScheduler.SessionResult res = sched.endSession(err);
        assertEquals("timeout", res.status);
        assertFalse(lock.isLocked());
    }
}
