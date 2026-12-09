package dev.rewind.rt;

import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.locks.Condition;

/**
 * Cooperative CountDownLatch subclass backed by RewindReentrantLock and Condition.
 */
public class RewindCountDownLatch extends CountDownLatch {
    private final RewindReentrantLock lock = new RewindReentrantLock(false, true);
    private final Condition cond = lock.newCondition();
    private long count;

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
