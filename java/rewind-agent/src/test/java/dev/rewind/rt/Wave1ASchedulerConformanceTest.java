package dev.rewind.rt;

import java.lang.reflect.Field;
import java.nio.file.Path;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.locks.Condition;
import java.util.concurrent.locks.LockSupport;
import java.util.function.BooleanSupplier;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;

import static org.junit.jupiter.api.Assertions.*;

@Timeout(10)
class Wave1ASchedulerConformanceTest {
    private RewindScheduler sched;

    @BeforeEach
    void start(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig config = new RewindScheduler.SessionConfig();
        config.runDir = dir;
        config.staleReads = true;
        sched = RewindScheduler.startSession(config);
    }

    @AfterEach
    void finish() {
        assertEquals("pass", sched.endSession(null).status);
    }

    private void until(BooleanSupplier predicate) {
        for (int i = 0; i < 1000 && !predicate.getAsBoolean(); i++) sched.yieldThread("test");
        assertTrue(predicate.getAsBoolean());
    }

    private void join(Thread thread) throws InterruptedException {
        sched.joinThread(thread, 0, 0, "test");
    }

    @Test
    void adoptedExitWakesJoiner() throws Exception {
        Thread worker = new Thread(() -> sched.checkStep("test", "adopt"));
        worker.start();
        long start = System.nanoTime();
        while (!sched.isAdoptedThread(worker) && System.nanoTime() - start < 2_000_000_000L) {
            Thread.yield();
        }
        assertTrue(sched.isAdoptedThread(worker));
        assertEquals(2, sched.liveThreadCount);
        join(worker);
        assertFalse(worker.isAlive());
        assertEquals(1, sched.liveThreadCount);
        assertTrue(System.nanoTime() - start < 3_000_000_000L);
    }

    @Test
    void uninterruptibleWaitStillNeedsSignal() throws Exception {
        RewindReentrantLock lock = new RewindReentrantLock();
        Condition condition = lock.newCondition();
        AtomicBoolean entered = new AtomicBoolean();
        AtomicBoolean returned = new AtomicBoolean();
        AtomicBoolean interrupted = new AtomicBoolean();
        RewindThread worker = new RewindThread(() -> {
            lock.lock();
            try {
                entered.set(true);
                condition.awaitUninterruptibly();
                interrupted.set(Thread.currentThread().isInterrupted());
                returned.set(true);
            } finally {
                lock.unlock();
            }
        });
        worker.start();
        until(entered::get);
        worker.interrupt();
        for (int i = 0; i < 5; i++) sched.yieldThread("test");
        assertFalse(returned.get());
        lock.lock();
        condition.signal();
        lock.unlock();
        join(worker);
        assertTrue(interrupted.get());
    }

    @Test
    void notifySkipsInterruptedSiblingAndWinsLaterInterrupt() throws Exception {
        exerciseNotification(true);
    }

    @Test
    void signalSkipsInterruptedSiblingAndWinsLaterInterrupt() throws Exception {
        exerciseNotification(false);
    }

    private void exerciseNotification(boolean monitor) throws Exception {
        RewindReentrantLock lock = new RewindReentrantLock();
        Condition condition = lock.newCondition();
        Object obj = new Object();
        AtomicInteger ready = new AtomicInteger();
        int[] result = new int[2];
        Thread[] workers = new Thread[2];
        for (int i = 0; i < 2; i++) {
            int index = i;
            workers[i] = new RewindThread(() -> {
                if (monitor) sched.monitorEnter(obj, "test");
                else lock.lock();
                try {
                    ready.incrementAndGet();
                    if (monitor) sched.objectWait(obj, 0, 0, "test");
                    else condition.await();
                    result[index] = Thread.currentThread().isInterrupted() ? 2 : 1;
                } catch (InterruptedException expected) {
                    result[index] = -1;
                } finally {
                    if (monitor) sched.monitorExit(obj, "test");
                    else lock.unlock();
                }
            });
            workers[i].start();
            until(() -> ready.get() > index);
        }
        if (monitor) sched.monitorEnter(obj, "test");
        else lock.lock();
        workers[0].interrupt();
        if (monitor) sched.objectNotify(obj, false, "test");
        else condition.signal();
        workers[1].interrupt();
        if (monitor) sched.monitorExit(obj, "test");
        else lock.unlock();
        for (Thread worker : workers) join(worker);
        assertArrayEquals(new int[]{-1, 2}, result);
    }

    @Test
    void zeroTimedTryLockRespectsFairQueue() throws Exception {
        RewindReentrantLock lock = new RewindReentrantLock(true);
        AtomicBoolean acquired = new AtomicBoolean();
        lock.lock();
        Thread waiter = new RewindThread(() -> {
            lock.lock();
            acquired.set(true);
            lock.unlock();
        });
        waiter.start();
        until(() -> lock.rewindHasQueuedThread(waiter));
        lock.unlock();
        if (lock.tryLock(0, TimeUnit.NANOSECONDS)) {
            assertTrue(acquired.get());
            lock.unlock();
        }
        join(waiter);
        assertTrue(acquired.get());
    }

    @Test
    void staleReadsRespectOwnOverwriteAndUnknownInitialValue() throws Exception {
        Object target = new Object();
        AtomicBoolean written = new AtomicBoolean();
        Thread worker = new RewindThread(() -> {
            sched.recordWeakWrite(target, "unknown", RewindScheduler.UNKNOWN_OLD_VALUE, 7, false, "");
            sched.recordWeakWrite(target, "field", 0, 1, false, "");
            written.set(true);
        });
        worker.start();
        until(written::get);
        boolean observedStale = false;
        for (int i = 0; i < 100; i++) {
            observedStale |= Integer.valueOf(0).equals(sched.maybeStaleWeakRead(target, "field", 1, false, ""));
        }
        assertTrue(observedStale, "Unsynchronized history must permit a stale read");
        sched.recordWeakWrite(target, "field", 1, 2, false, "");
        for (int i = 0; i < 100; i++) {
            assertEquals(7, sched.maybeStaleWeakRead(target, "unknown", 7, false, ""));
            assertNotEquals(0, sched.maybeStaleWeakRead(target, "field", 2, false, ""));
        }
        join(worker);
    }

    @Test
    void interveningPublishedWriteExcludesOlderValues() throws Exception {
        Object target = new Object();
        long[][] published = new long[1][];
        Thread worker = new RewindThread(() -> {
            sched.recordWeakWrite(target, "field", 0, 1, false, "");
            sched.recordWeakWrite(target, "field", 1, 2, false, "");
            published[0] = RewindScheduler.snapshotAndBumpHbClock();
            sched.recordWeakWrite(target, "field", 2, 3, false, "");
        });
        worker.start();
        until(() -> published[0] != null);
        RewindScheduler.mergeHbClock(published[0]);
        boolean observedTwo = false;
        for (int i = 0; i < 100; i++) {
            Object value = sched.maybeStaleWeakRead(target, "field", 3, false, "");
            assertTrue(value.equals(2) || value.equals(3));
            observedTwo |= value.equals(2);
        }
        assertTrue(observedTwo);
        join(worker);
    }

    @Test
    void absoluteParkUsesSkewedClock() throws Exception {
        Field skew = RewindScheduler.class.getDeclaredField("wallClockSkewNs");
        skew.setAccessible(true);
        skew.setLong(sched, 500_000_000L);
        long deadline = sched.currentTimeMillis() + 20;
        long before = sched.getVirtualTimeNs();
        sched.park(deadline, true, "test");
        assertEquals(20_000_000L, sched.getVirtualTimeNs() - before);
    }

    @Test
    void unregisteredWorkerReceivesRealPermit() throws Exception {
        CountDownLatch ready = new CountDownLatch(1);
        Thread worker = new Thread(() -> {
            ready.countDown();
            LockSupport.park();
        });
        worker.setDaemon(true);
        worker.start();
        try {
            assertTrue(ready.await(1, TimeUnit.SECONDS));
            sched.unpark(worker, "test");
            worker.join(1000);
            assertFalse(worker.isAlive());
        } finally {
            LockSupport.unpark(worker);
        }
    }
}
