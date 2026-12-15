package dev.rewind.rt;

import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Collection;
import java.util.Deque;
import java.util.IdentityHashMap;
import java.util.Iterator;
import java.util.Map;
import java.util.concurrent.Semaphore;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.locks.Condition;

/**
 * Cooperative Semaphore subclass backed by RewindReentrantLock and Condition
 * so permit acquisition and release execute deterministically under RewindScheduler.
 */
public class RewindSemaphore extends Semaphore {
    private final String resourceBaseId = "sem@" + Integer.toHexString(System.identityHashCode(this));
    private final RewindScheduler.SessionHb releaseHb = new RewindScheduler.SessionHb();
    private final Map<Thread, Integer> heldByThread = new IdentityHashMap<>();

    private void acquired(int n) {
        if (n <= 0) return;
        releaseHb.mergeIntoCurrent();
        Thread me = Thread.currentThread();
        int held = heldByThread.getOrDefault(me, 0);
        heldByThread.put(me, held + n);
        if (held == 0) RewindScheduler.recordHeldResourceAcquired(resourceId());
    }

    private String resourceId() {
        return resourceBaseId + "#" + RewindScheduler.currentThreadId();
    }

    private final RewindReentrantLock lock;
    private final Condition cond;
    private final boolean fair;
    private int permits;
    private final Deque<Thread> waiters = new ArrayDeque<>();
    private final Map<Thread, Integer> waiterPermits = new IdentityHashMap<>();

    public RewindSemaphore(int permits) {
        this(permits, false);
    }

    public RewindSemaphore(int permits, boolean fair) {
        super(Math.max(0, permits), fair);
        this.fair = fair;
        this.permits = permits;
        this.lock = new RewindReentrantLock(fair, true, false);
        this.cond = lock.newCondition();
    }

    @Override
    public void acquire() throws InterruptedException {
        acquire(1);
    }

    @Override
    public void acquire(int permits) throws InterruptedException {
        if (permits < 0) throw new IllegalArgumentException();
        if (RewindHooks.threadInterrupted()) throw new InterruptedException();
        lock.lockInterruptibly();
        Thread me = Thread.currentThread();
        boolean enqueued = false;
        try {
            while (this.permits < permits || (fair && !waiters.isEmpty() && waiters.peekFirst() != me)) {
                if (!enqueued) {
                    waiters.addLast(me);
                    waiterPermits.put(me, permits);
                    enqueued = true;
                }
                cond.await();
            }
            this.permits -= permits;
            acquired(permits);
        } finally {
            if (enqueued && lock.isHeldByCurrentThread()) {
                removeWaiterIdentityLocked(me);
                waiterPermits.remove(me);
                signalEligibleWaitersLocked();
            }
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public void acquireUninterruptibly() {
        acquireUninterruptibly(1);
    }

    @Override
    public void acquireUninterruptibly(int permits) {
        if (permits < 0) throw new IllegalArgumentException();
        boolean interrupted = false;
        lock.lock();
        Thread me = Thread.currentThread();
        boolean enqueued = false;
        try {
            while (this.permits < permits || (fair && !waiters.isEmpty() && waiters.peekFirst() != me)) {
                if (!enqueued) {
                    waiters.addLast(me);
                    waiterPermits.put(me, permits);
                    enqueued = true;
                }
                try {
                    cond.await();
                } catch (InterruptedException e) {
                    interrupted = true;
                }
            }
            this.permits -= permits;
            acquired(permits);
        } finally {
            if (enqueued && lock.isHeldByCurrentThread()) {
                removeWaiterIdentityLocked(me);
                waiterPermits.remove(me);
                signalEligibleWaitersLocked();
            }
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
            if (interrupted) {
                Thread.currentThread().interrupt();
            }
        }
    }

    @Override
    public boolean tryAcquire() {
        return tryAcquire(1);
    }

    @Override
    public boolean tryAcquire(int permits) {
        if (permits < 0) throw new IllegalArgumentException();
        lock.lock();
        try {
            if (this.permits >= permits) {
                this.permits -= permits;
                acquired(permits);
                return true;
            }
            return false;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public boolean tryAcquire(long timeout, TimeUnit unit) throws InterruptedException {
        return tryAcquire(1, timeout, unit);
    }

    @Override
    public boolean tryAcquire(int permits, long timeout, TimeUnit unit) throws InterruptedException {
        if (permits < 0) throw new IllegalArgumentException();
        if (RewindHooks.threadInterrupted()) throw new InterruptedException();
        long nanos = unit.toNanos(timeout);
        lock.lockInterruptibly();
        Thread me = Thread.currentThread();
        boolean enqueued = false;
        try {
            while (this.permits < permits || (fair && !waiters.isEmpty() && waiters.peekFirst() != me)) {
                if (nanos <= 0L) {
                    return false;
                }
                if (!enqueued) {
                    waiters.addLast(me);
                    waiterPermits.put(me, permits);
                    enqueued = true;
                }
                nanos = cond.awaitNanos(nanos);
            }
            this.permits -= permits;
            acquired(permits);
            return true;
        } finally {
            if (enqueued && lock.isHeldByCurrentThread()) {
                removeWaiterIdentityLocked(me);
                waiterPermits.remove(me);
                signalEligibleWaitersLocked();
            }
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    private void removeWaiterIdentityLocked(Thread target) {
        Iterator<Thread> it = waiters.iterator();
        while (it.hasNext()) {
            if (it.next() == target) {
                it.remove();
                return;
            }
        }
    }

    private void signalEligibleWaitersLocked() {
        if (waiters.isEmpty()) {
            return;
        }
        if (this.permits > 0) {
            cond.signalAll();
            return;
        }
        if (fair) {
            Thread head = waiters.peekFirst();
            Integer headPermits = head != null ? waiterPermits.get(head) : null;
            if (headPermits != null && headPermits <= this.permits) {
                cond.signalAll();
            }
            return;
        }
        for (Thread w : waiters) {
            Integer wPermits = waiterPermits.get(w);
            if (wPermits != null && wPermits <= this.permits) {
                cond.signalAll();
                return;
            }
        }
    }

    @Override
    public void release() {
        release(1);
    }

    @Override
    public void release(int permits) {
        if (permits < 0) throw new IllegalArgumentException();
        lock.lock();
        try {
            int next = this.permits + permits;
            if (next < this.permits) {
                throw new Error("Maximum permit count exceeded");
            }
            this.permits = next;
            if (permits > 0) {
                releaseHb.recordJoin();
                Thread me = Thread.currentThread();
                int held = heldByThread.getOrDefault(me, 0);
                if (held > permits) {
                    heldByThread.put(me, held - permits);
                } else if (held > 0) {
                    heldByThread.remove(me);
                    RewindScheduler.recordHeldResourceReleased(resourceId());
                }
            }
            if (!waiters.isEmpty()) {
                cond.signalAll();
            }
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public int availablePermits() {
        lock.lock();
        try {
            return permits;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public int drainPermits() {
        lock.lock();
        try {
            int p = permits;
            permits = 0;
            acquired(p);
            return p;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    protected void reducePermits(int reduction) {
        if (reduction < 0) throw new IllegalArgumentException();
        lock.lock();
        try {
            permits -= reduction;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public boolean isFair() {
        return fair;
    }

    public boolean rewindHasQueuedThreads() {
        lock.lock();
        try {
            return !waiters.isEmpty();
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    public int rewindGetQueueLength() {
        lock.lock();
        try {
            return waiters.size();
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    protected Collection<Thread> getQueuedThreads() {
        lock.lock();
        try {
            return new ArrayList<>(waiters);
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }
}
