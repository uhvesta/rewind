package dev.rewind.rt;

import java.util.Collection;
import java.util.Date;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.locks.Condition;
import java.util.concurrent.locks.ReentrantLock;

/**
 * Cooperative ReentrantLock subclass wired into RewindScheduler's virtual lock registry
 * and deadlock detector.
 */
public class RewindReentrantLock extends ReentrantLock {
    private final boolean fair;
    private final boolean internal;
    private final boolean transferHb;

    boolean transfersHb() {
        return transferHb;
    }

    public RewindReentrantLock() {
        this(false, false);
    }

    public RewindReentrantLock(boolean fair) {
        this(fair, false);
    }

    RewindReentrantLock(boolean fair, boolean internal) {
        this(fair, internal, true);
    }

    RewindReentrantLock(boolean fair, boolean internal, boolean transferHb) {
        super(fair);
        this.transferHb = transferHb;
        this.fair = fair;
        this.internal = internal;
    }

    boolean isInternal() {
        return internal;
    }

    @Override
    public void lock() {
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null && RewindScheduler.isActive()) {
            sched.lockAcquire(this, fair, false, -1L, callerLoc());
        } else {
            super.lock();
        }
    }

    @Override
    public void lockInterruptibly() throws InterruptedException {
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null && RewindScheduler.isActive()) {
            sched.lockAcquireInterruptibly(this, fair, callerLoc());
        } else {
            super.lockInterruptibly();
        }
    }

    @Override
    public boolean tryLock() {
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null && RewindScheduler.isActive()) {
            return sched.tryLock(this, fair, 0L, callerLoc());
        }
        return super.tryLock();
    }

    @Override
    public boolean tryLock(long timeout, TimeUnit unit) throws InterruptedException {
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null && RewindScheduler.isActive()) {
            long ns = Math.max(0L, unit.toNanos(timeout));
            return sched.tryLockInterruptibly(this, fair, ns, callerLoc());
        }
        return super.tryLock(timeout, unit);
    }

    @Override
    public void unlock() {
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null && RewindScheduler.isActive()) {
            sched.lockRelease(this, callerLoc());
        } else {
            super.unlock();
        }
    }

    @Override
    public boolean isHeldByCurrentThread() {
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null && RewindScheduler.isActive()) {
            return sched.isLockHeldByCurrentThread(this);
        }
        return super.isHeldByCurrentThread();
    }

    @Override
    public int getHoldCount() {
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null && RewindScheduler.isActive()) {
            return sched.getLockHoldCount(this);
        }
        return super.getHoldCount();
    }

    @Override
    public boolean isLocked() {
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null && RewindScheduler.isActive()) {
            return sched.isLocked(this);
        }
        return super.isLocked();
    }

    public boolean rewindHasQueuedThreads() {
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null && RewindScheduler.isActive()) {
            return sched.hasQueuedLockThreads(this);
        }
        return super.hasQueuedThreads();
    }

    public boolean rewindHasQueuedThread(Thread thread) {
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null && RewindScheduler.isActive()) {
            return sched.hasQueuedLockThread(this, thread);
        }
        return super.hasQueuedThread(thread);
    }

    public int rewindGetQueueLength() {
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null && RewindScheduler.isActive()) {
            return sched.getLockQueueLength(this);
        }
        return super.getQueueLength();
    }

    @Override
    public Condition newCondition() {
        return new RewindCondition(this, super.newCondition());
    }

    private RewindCondition requireOwnedCondition(Condition condition) {
        if (condition == null) {
            throw new NullPointerException();
        }
        if (!(condition instanceof RewindCondition)) {
            throw new IllegalArgumentException("not owner");
        }
        RewindCondition rc = (RewindCondition) condition;
        if (rc.lock != this) {
            throw new IllegalArgumentException("not owner");
        }
        return rc;
    }

    @Override
    public boolean hasWaiters(Condition condition) {
        RewindCondition rc = requireOwnedCondition(condition);
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null && RewindScheduler.isActive()) {
            return sched.hasConditionWaiters(this, rc);
        }
        return super.hasWaiters(rc.fallback);
    }

    @Override
    public int getWaitQueueLength(Condition condition) {
        RewindCondition rc = requireOwnedCondition(condition);
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null && RewindScheduler.isActive()) {
            return sched.getConditionWaitQueueLength(this, rc);
        }
        return super.getWaitQueueLength(rc.fallback);
    }

    @Override
    protected Collection<Thread> getWaitingThreads(Condition condition) {
        RewindCondition rc = requireOwnedCondition(condition);
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null && RewindScheduler.isActive()) {
            return sched.getConditionWaitingThreads(this, rc);
        }
        return super.getWaitingThreads(rc.fallback);
    }

    private static String callerLoc() {
        if (!RewindScheduler.isActive()) {
            return "";
        }
        String compiledLoc = RewindLoc.consume();
        if (compiledLoc != null && !compiledLoc.isEmpty()) {
            return compiledLoc;
        }
        return RewindStackWalker.findLockCallerLoc();
    }

    private static final class RewindCondition implements Condition {
        private final RewindReentrantLock lock;
        private final Condition fallback;

        RewindCondition(RewindReentrantLock lock, Condition fallback) {
            this.lock = lock;
            this.fallback = fallback;
        }

        private RewindScheduler activeSched() {
            RewindScheduler sched = RewindScheduler.current();
            if (sched != null && RewindScheduler.isActive()) {
                sched.createCondition(this, lock);
                return sched;
            }
            return null;
        }

        @Override
        public void await() throws InterruptedException {
            RewindScheduler sched = activeSched();
            if (sched == null) {
                fallback.await();
                return;
            }
            if (Thread.interrupted()) throw new InterruptedException();
            sched.conditionAwait(this, false, -1L, callerLoc());
        }

        @Override
        public void awaitUninterruptibly() {
            RewindScheduler sched = activeSched();
            if (sched == null) {
                fallback.awaitUninterruptibly();
                return;
            }
            try {
                sched.conditionAwait(this, false, -1L, false, callerLoc());
            } catch (InterruptedException impossible) {
                throw new AssertionError(impossible);
            }
        }

        @Override
        public long awaitNanos(long nanosTimeout) throws InterruptedException {
            RewindScheduler sched = activeSched();
            if (sched == null) {
                return fallback.awaitNanos(nanosTimeout);
            }
            if (Thread.interrupted()) throw new InterruptedException();
            if (nanosTimeout <= 0L) {
                sched.conditionAwait(this, true, 0L, callerLoc());
                return 0L;
            }
            long start = sched.nanoTime();
            boolean signaled = sched.conditionAwait(this, true, nanosTimeout, callerLoc());

            if (!signaled) {
                return 0L;
            }
            long elapsed = sched.nanoTime() - start;
            return nanosTimeout - elapsed;
        }

        @Override
        public boolean await(long time, TimeUnit unit) throws InterruptedException {
            RewindScheduler sched = activeSched();
            if (sched == null) {
                return fallback.await(time, unit);
            }
            if (Thread.interrupted()) throw new InterruptedException();
            long ns = unit.toNanos(time);
            return sched.conditionAwait(this, true, ns, callerLoc());
        }

        @Override
        public boolean awaitUntil(Date deadline) throws InterruptedException {
            RewindScheduler sched = activeSched();
            if (sched == null) {
                return fallback.awaitUntil(deadline);
            }
            if (Thread.interrupted()) throw new InterruptedException();
            long remainingMs = deadline.getTime() - sched.currentTimeMillis();
            long ns = remainingMs <= 0L ? 0L : RewindScheduler.satMul(remainingMs, 1_000_000L);
            return sched.conditionAwait(this, true, ns, callerLoc());
        }

        @Override
        public void signal() {
            RewindScheduler sched = activeSched();
            if (sched == null) {
                fallback.signal();
                return;
            }
            sched.conditionSignal(this, false, callerLoc());
        }

        @Override
        public void signalAll() {
            RewindScheduler sched = activeSched();
            if (sched == null) {
                fallback.signalAll();
                return;
            }
            sched.conditionSignal(this, true, callerLoc());
        }
    }
}
