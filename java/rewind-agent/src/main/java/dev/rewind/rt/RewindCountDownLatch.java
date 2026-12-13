package dev.rewind.rt;

import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.locks.Condition;

/**
 * Cooperative CountDownLatch subclass backed by RewindReentrantLock and Condition.
 */
public class RewindCountDownLatch extends CountDownLatch {
    // Internal bookkeeping lock: no HB transfer (A2:JMM-11). countDown() releases into releaseHb and a
    // successful await() acquires it; getCount() and a timed-out await() create no edge.
    private final RewindReentrantLock lock = new RewindReentrantLock(false, true, false);
    private final Condition cond = lock.newCondition();
    private long count;
    private long[] releaseHb;

    public RewindCountDownLatch(int count) {
        super(count);
        this.count = count;
    }

    @Override
    public void await() throws InterruptedException {
        if (Thread.interrupted()) throw new InterruptedException();
        lock.lockInterruptibly();
        try {
            while (count > 0L) {
                cond.await();
            }
            RewindScheduler.mergeHbClock(releaseHb);
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public boolean await(long timeout, TimeUnit unit) throws InterruptedException {
        if (Thread.interrupted()) throw new InterruptedException();
        long nanos = unit.toNanos(timeout);
        lock.lockInterruptibly();
        try {
            while (count > 0L) {
                if (nanos <= 0L) {
                    return false;
                }
                nanos = cond.awaitNanos(nanos);
            }
            RewindScheduler.mergeHbClock(releaseHb);
            return true;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public void countDown() {
        lock.lock();
        try {
            if (count > 0L) {
                releaseHb = RewindScheduler.mergeClockArrays(releaseHb, RewindScheduler.snapshotAndBumpHbClock());
                count--;
                if (count == 0L) {
                    cond.signalAll();
                }
            }
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public long getCount() {
        lock.lock();
        try {
            return count;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }
}
