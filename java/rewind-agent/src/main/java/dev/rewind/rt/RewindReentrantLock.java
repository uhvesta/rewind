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

    /**
     * Internal (runtime bookkeeping) locks default to NO happens-before transfer (A2:JMM-11): a primitive
     * built on one must model the edges its JDK contract promises explicitly via
     * {@link RewindScheduler#snapshotAndBumpHbClock()} / {@link RewindScheduler#mergeHbClock(long[])}.
     */
    RewindReentrantLock(boolean fair, boolean internal) {
        this(fair, internal, !internal);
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

    boolean isRealLocked() {
        return super.isLocked();
    }

    boolean isRealHeldByCurrentThread() {
        return super.isHeldByCurrentThread();
    }

    boolean isRealHeldByOther() {
        return super.isLocked() && !super.isHeldByCurrentThread();
    }

    boolean handOffRealHoldToVirtual(RewindScheduler sched, String loc) {
        int realHolds = super.getHoldCount();
        if (realHolds <= 0) {
            return false;
        }
        if (!sched.adoptRealLockHold(this, fair, realHolds, loc)) {
            return false;
        }
        for (int i = 0; i < realHolds; i++) {
            super.unlock();
        }
        return true;
    }

    private static RewindScheduler activeManagedSched() {
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null && RewindScheduler.isActive() && sched.shouldControlCurrentThread()) {
            return sched;
        }
        return null;
    }

    // F-RTSOUND-03 (A2:WARM-06): the session whose virtual lock table manages this lock. A hold taken there stays
    // virtual until it is released, even after that session aborts or finishes: unlock, hold queries and
    // Condition calls are answered from that table instead of the AQS superclass the thread never acquired.
    private volatile RewindScheduler virtualSession;
    private static final java.util.concurrent.atomic.AtomicReferenceFieldUpdater<RewindReentrantLock, RewindScheduler>
            VIRTUAL_SESSION = java.util.concurrent.atomic.AtomicReferenceFieldUpdater.newUpdater(
                    RewindReentrantLock.class, RewindScheduler.class, "virtualSession");

    /** F-RTSOUND-19 (R11): forget a finished session once it holds this lock virtually no more. */
    private void forgetFinishedSession(RewindScheduler prev) {
        if (prev.isDetachedLockFreeAfterFinish(this)) {
            VIRTUAL_SESSION.compareAndSet(this, prev, null);
        }
    }

    /** Called by {@link RewindScheduler#endSession} once this lock has no remaining virtual holds. */
    void clearFinishedSessionIf(RewindScheduler expected) {
        if (expected != null && expected.isAbortedOrFinished()) {
            VIRTUAL_SESSION.compareAndSet(this, expected, null);
        }
    }

    private RewindScheduler managedSched() {
        RewindScheduler sched = activeManagedSched();
        if (sched != null) {
            RewindScheduler prev = virtualSession;
            if (prev != sched) {
                if (prev == null || (prev.isAbortedOrFinished() && prev.isDetachedLockFreeAfterFinish(this))) {
                    VIRTUAL_SESSION.compareAndSet(this, prev, sched);
                }
            }
        }
        return sched;
    }

    private int acquirePriorVirtualSession(RewindScheduler sched, long timeoutNs, boolean interruptible)
            throws InterruptedException {
        RewindScheduler prev = virtualSession;
        if (prev == null || prev == sched) {
            return 0;
        }
        if (!prev.isAbortedOrFinished()) {
            return 0;
        }
        if (prev.isDetachedLockFreeAfterFinish(this)) {
            VIRTUAL_SESSION.compareAndSet(this, prev, sched);
            return 0;
        }
        int detached = detachedAcquire(timeoutNs, interruptible);
        if (detached == 1 || detached == -1) {
            return detached;
        }
        if (virtualSession == null) {
            VIRTUAL_SESSION.compareAndSet(this, null, sched);
        }
        return detached;
    }

    private int acquirePriorVirtualSessionUninterruptibly(RewindScheduler sched, long timeoutNs) {
        try {
            return acquirePriorVirtualSession(sched, timeoutNs, false);
        } catch (InterruptedException impossible) {
            throw new AssertionError(impossible);
        }
    }

    /** Outside a live managed session: virtual holds the current thread still has on this lock. */
    private int detachedHoldCount() {
        RewindScheduler prev = virtualSession;
        return prev != null ? prev.detachedLockHoldCount(this) : 0;
    }

    /**
     * Acquire path outside a live managed session. A managed thread of an aborted session unwinds with
     * RewindAbortError, like every other hook. Once the managing session is aborted or finished, a thread that
     * still holds the lock virtually re-enters that hold (returns 1), and anyone else waits until no live thread
     * holds it virtually (timeoutNs: -1 forever, 0 no wait), then returns 0 to take the real lock, or -1 on
     * timeout. Unmanaged threads of a live session keep plain JDK semantics (returns 0).
     * F-RTSOUND-19: when the session aborted, that wait is bounded by rewind.teardownJoinMs (read per call); on
     * expiry one stderr line per lock is printed and 0 is returned (continue with the real lock).
     */
    private int detachedAcquire(long timeoutNs, boolean interruptible) throws InterruptedException {
        RewindScheduler cur = RewindScheduler.current();
        if (cur != null) {
            cur.checkAbortedForManagedThread();
        }
        RewindScheduler prev = virtualSession;
        if (prev == null) {
            return 0;
        }
        if (prev.isAbortedOrFinished() && prev.reenterDetachedLockHold(this)) {
            return 1;
        }
        long start = System.nanoTime();
        long deadline = timeoutNs > 0L ? start + timeoutNs : 0L;
        long boundNs = RewindScheduler.satMul(RewindScheduler.teardownJoinBudgetMs(), 1_000_000L);
        boolean interrupted = false;
        try {
            Thread holder;
            while ((holder = prev.detachedLockHolderOther(this)) != null) {
                if (timeoutNs == 0L) {
                    return -1;
                }
                if (Thread.interrupted()) {
                    if (interruptible) {
                        throw new InterruptedException();
                    }
                    interrupted = true;
                }
                long parkNs = 1_000_000L;
                if (prev.isDetachedWaitBounded()) {
                    long waited = System.nanoTime() - start;
                    if (waited >= boundNs) {
                        if (prev.markDetachedWaitExpired(this)) {
                            System.err.println("[rewind] lock still held by thread " + holder.getName()
                                    + " of an aborted session after " + TimeUnit.NANOSECONDS.toMillis(waited)
                                    + " ms; continuing with the real lock");
                        }
                        return 2;
                    }
                    parkNs = Math.min(parkNs, boundNs - waited);
                }
                if (timeoutNs > 0L) {
                    long remaining = deadline - System.nanoTime();
                    if (remaining <= 0L) {
                        return -1;
                    }
                    parkNs = Math.min(parkNs, remaining);
                }
                java.util.concurrent.locks.LockSupport.parkNanos(this, parkNs);
            }
            if (prev.isAbortedOrFinished()) {
                forgetFinishedSession(prev);
            }
            return 0;
        } finally {
            if (interrupted) {
                Thread.currentThread().interrupt();
            }
        }
    }

    private int detachedAcquireUninterruptibly(long timeoutNs) {
        try {
            return detachedAcquire(timeoutNs, false);
        } catch (InterruptedException impossible) {
            throw new AssertionError(impossible);
        }
    }

    /** Condition.await outside a live session: never wait on AQS state while the lock is held virtually. */
    void checkDetachedAwait() {
        RewindScheduler cur = RewindScheduler.current();
        if (cur != null) {
            cur.checkAbortedForManagedThread();
        }
        if (detachedHoldCount() > 0) {
            throw new RewindAbortError("aborted",
                    "Condition.await on a lock still held virtually from an ended Rewind session");
        }
    }

    private boolean shouldBackOffRealAcquire(int detachedStatus) {
        if (detachedStatus != 0) {
            return false;
        }
        RewindScheduler active = virtualSession;
        return active != null && !active.isAbortedOrFinished() && active.isDetachedLockHeldByOther(this);
    }

    /**
     * Signals pre-session / unmanaged real AQS condition waiters when a virtual holder invokes
     * {@code Condition.signal()} / {@code signalAll()}. Temporarily takes the superclass AQS lock
     * only for the duration of the signal call.
     */
    void signalFallbackFromVirtualHold(Condition fallback, boolean all) {
        super.lock();
        try {
            if (all) {
                fallback.signalAll();
            } else {
                fallback.signal();
            }
        } finally {
            super.unlock();
        }
    }

    /**
     * Ensures a waiter returning from a real {@code fallback.await*} does not hold the superclass AQS
     * lock concurrently with an active session's virtual owner.
     */
    void reacquireRealAfterFallbackAwait() {
        if (!super.isHeldByCurrentThread()) {
            return;
        }
        RewindScheduler active = virtualSession;
        if (active != null && !active.isAbortedOrFinished() && active.isDetachedLockHeldByOther(this)) {
            int holds = super.getHoldCount();
            for (int i = 0; i < holds; i++) {
                super.unlock();
            }
            while (true) {
                detachedAcquireUninterruptibly(-1L);
                super.lock();
                if (!shouldBackOffRealAcquire(0)) {
                    for (int i = 1; i < holds; i++) {
                        super.lock();
                    }
                    return;
                }
                super.unlock();
            }
        }
    }

    @Override
    public void lock() {
        RewindScheduler sched = managedSched();
        if (sched != null) {
            if (acquirePriorVirtualSessionUninterruptibly(sched, -1L) == 1) {
                return;
            }
            if (super.isHeldByCurrentThread()) {
                super.lock();
                return;
            }
            sched.lockAcquire(this, fair, false, -1L, callerLoc());
            return;
        }
        while (true) {
            int detached = detachedAcquireUninterruptibly(-1L);
            if (detached == 1) {
                return;
            }
            super.lock();
            if (!shouldBackOffRealAcquire(detached)) {
                return;
            }
            super.unlock();
        }
    }

    @Override
    public void lockInterruptibly() throws InterruptedException {
        RewindScheduler sched = managedSched();
        if (sched != null) {
            RewindScheduler prev = virtualSession;
            if (prev != null && prev != sched && prev.isAbortedOrFinished()) {
                if (sched.isThreadInterrupted(Thread.currentThread(), true)) {
                    throw new InterruptedException();
                }
                if (acquirePriorVirtualSession(sched, -1L, true) == 1) {
                    return;
                }
            }
            if (super.isHeldByCurrentThread()) {
                if (sched.isThreadInterrupted(Thread.currentThread(), true)) {
                    throw new InterruptedException();
                }
                super.lockInterruptibly();
                return;
            }
            sched.lockAcquireInterruptibly(this, fair, callerLoc());
            return;
        }
        while (true) {
            int detached = detachedAcquire(-1L, true);
            if (detached == 1) {
                return;
            }
            super.lockInterruptibly();
            if (!shouldBackOffRealAcquire(detached)) {
                return;
            }
            super.unlock();
        }
    }

    @Override
    public boolean tryLock() {
        RewindScheduler sched = managedSched();
        if (sched != null) {
            int prior = acquirePriorVirtualSessionUninterruptibly(sched, 0L);
            if (prior == 1 || prior == -1) {
                return prior > 0;
            }
            if (super.isHeldByCurrentThread()) {
                return super.tryLock();
            }
            return sched.tryLock(this, fair, 0L, callerLoc());
        }
        int detached = detachedAcquireUninterruptibly(0L);
        if (detached == 1 || detached == -1) {
            return detached > 0;
        }
        if (!super.tryLock()) {
            return false;
        }
        if (shouldBackOffRealAcquire(detached)) {
            super.unlock();
            return false;
        }
        return true;
    }

    @Override
    public boolean tryLock(long timeout, TimeUnit unit) throws InterruptedException {
        long ns = Math.max(0L, unit.toNanos(timeout));
        RewindScheduler sched = managedSched();
        if (sched != null) {
            long remNs = ns;
            RewindScheduler prev = virtualSession;
            if (prev != null && prev != sched && prev.isAbortedOrFinished()) {
                if (sched.isThreadInterrupted(Thread.currentThread(), true)) {
                    throw new InterruptedException();
                }
                if (prev.isDetachedLockFreeAfterFinish(this)) {
                    VIRTUAL_SESSION.compareAndSet(this, prev, sched);
                } else {
                    long start = System.nanoTime();
                    int prior = acquirePriorVirtualSession(sched, ns, true);
                    if (prior == 1 || prior == -1) {
                        return prior > 0;
                    }
                    remNs = Math.max(0L, ns - (System.nanoTime() - start));
                }
            }
            if (super.isHeldByCurrentThread()) {
                if (sched.isThreadInterrupted(Thread.currentThread(), true)) {
                    throw new InterruptedException();
                }
                return super.tryLock(remNs, TimeUnit.NANOSECONDS);
            }
            return sched.tryLockInterruptibly(this, fair, remNs, callerLoc());
        }
        long start = System.nanoTime();
        long remaining = ns;
        while (true) {
            int detached = detachedAcquire(remaining, true);
            if (detached == 1 || detached == -1) {
                return detached > 0;
            }
            remaining = Math.max(0L, ns - (System.nanoTime() - start));
            if (!super.tryLock(remaining, TimeUnit.NANOSECONDS)) {
                return false;
            }
            if (!shouldBackOffRealAcquire(detached)) {
                return true;
            }
            super.unlock();
            remaining = Math.max(0L, ns - (System.nanoTime() - start));
            if (remaining <= 0L) {
                return false;
            }
        }
    }

    @Override
    public void unlock() {
        RewindScheduler sched = managedSched();
        if (sched != null) {
            if (sched.isLockHeldByCurrentThread(this)) {
                sched.lockRelease(this, callerLoc());
                return;
            }
            RewindScheduler prev = virtualSession;
            if (prev != null && prev != sched && prev.releaseDetachedLockHold(this)) {
                boolean releasedAll = prev.isDetachedLockFreeAfterFinish(this);
                forgetFinishedSession(prev);
                if (releasedAll) {
                    sched.onRealReentrantLockReleased(this, true, callerLoc());
                }
                return;
            }
            if (super.isHeldByCurrentThread()) {
                super.unlock();
                if (!super.isLocked()) {
                    sched.onRealReentrantLockReleased(this, true, callerLoc());
                }
                return;
            }
            sched.lockRelease(this, callerLoc());
            return;
        }
        RewindScheduler prev = virtualSession;
        if (prev != null && prev.releaseDetachedLockHold(this)) {
            forgetFinishedSession(prev);
            RewindScheduler cur = RewindScheduler.current();
            if (cur != null && RewindScheduler.isActive()) {
                cur.onRealReentrantLockReleased(this, false, "");
            }
            return;
        }
        super.unlock();
        if (!super.isLocked()) {
            RewindScheduler cur = RewindScheduler.current();
            if (cur != null && RewindScheduler.isActive()) {
                cur.onRealReentrantLockReleased(this, false, "");
            }
        }
    }

    @Override
    public boolean isHeldByCurrentThread() {
        RewindScheduler sched = managedSched();
        if (sched != null) {
            if (sched.isLockHeldByCurrentThread(this) || super.isHeldByCurrentThread()) {
                return true;
            }
            RewindScheduler prev = virtualSession;
            return prev != null && prev != sched && prev.detachedLockHoldCount(this) > 0;
        }
        return detachedHoldCount() > 0 || super.isHeldByCurrentThread();
    }

    @Override
    public int getHoldCount() {
        RewindScheduler sched = managedSched();
        if (sched != null) {
            RewindScheduler prev = virtualSession;
            int detached = (prev != null && prev != sched) ? prev.detachedLockHoldCount(this) : 0;
            return sched.getLockHoldCount(this) + super.getHoldCount() + detached;
        }
        int detached = detachedHoldCount();
        return detached > 0 ? detached : super.getHoldCount();
    }

    @Override
    public boolean isLocked() {
        RewindScheduler sched = managedSched();
        if (sched != null) {
            if (sched.isLocked(this) || super.isLocked()) {
                return true;
            }
            RewindScheduler prev = virtualSession;
            return prev != null && prev != sched
                    && (prev.detachedLockHoldCount(this) > 0 || prev.isDetachedLockHeldByOther(this));
        }
        RewindScheduler prev = virtualSession;
        if (prev != null && (prev.detachedLockHoldCount(this) > 0 || prev.isDetachedLockHeldByOther(this))) {
            return true;
        }
        return super.isLocked();
    }

    public boolean rewindHasQueuedThreads() {
        RewindScheduler sched = activeManagedSched();
        if (sched != null) {
            return sched.hasQueuedLockThreads(this);
        }
        return super.hasQueuedThreads();
    }

    public boolean rewindHasQueuedThread(Thread thread) {
        RewindScheduler sched = activeManagedSched();
        if (sched != null) {
            return sched.hasQueuedLockThread(this, thread);
        }
        return super.hasQueuedThread(thread);
    }

    public int rewindGetQueueLength() {
        RewindScheduler sched = activeManagedSched();
        if (sched != null) {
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
        RewindScheduler sched = activeManagedSched();
        if (sched != null) {
            if (isRealHeldByCurrentThread() && !sched.isLockHeldByCurrentThread(this)) {
                return super.hasWaiters(rc.fallback) || sched.hasVirtualConditionWaitersIfHeld(rc);
            }
            return sched.hasConditionWaiters(this, rc) || rc.hasRealWaiters();
        }
        if (detachedHoldCount() > 0) {
            return false;
        }
        return super.hasWaiters(rc.fallback);
    }

    @Override
    public int getWaitQueueLength(Condition condition) {
        RewindCondition rc = requireOwnedCondition(condition);
        RewindScheduler sched = activeManagedSched();
        if (sched != null) {
            if (isRealHeldByCurrentThread() && !sched.isLockHeldByCurrentThread(this)) {
                return super.getWaitQueueLength(rc.fallback) + sched.getVirtualConditionWaitQueueLengthIfHeld(rc);
            }
            return sched.getConditionWaitQueueLength(this, rc) + rc.realWaiterCount();
        }
        if (detachedHoldCount() > 0) {
            return 0;
        }
        return super.getWaitQueueLength(rc.fallback);
    }

    @Override
    protected Collection<Thread> getWaitingThreads(Condition condition) {
        RewindCondition rc = requireOwnedCondition(condition);
        RewindScheduler sched = activeManagedSched();
        if (sched != null) {
            if (isRealHeldByCurrentThread() && !sched.isLockHeldByCurrentThread(this)) {
                Collection<Thread> real = super.getWaitingThreads(rc.fallback);
                Collection<Thread> virt = sched.getVirtualConditionWaitingThreadsIfHeld(rc);
                if (virt.isEmpty()) {
                    return real;
                }
                if (real.isEmpty()) {
                    return virt;
                }
                java.util.List<Thread> combined = new java.util.ArrayList<>(real.size() + virt.size());
                combined.addAll(real);
                combined.addAll(virt);
                return combined;
            }
            return sched.getConditionWaitingThreads(this, rc);
        }
        if (detachedHoldCount() > 0) {
            return java.util.Collections.emptyList();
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
        private final java.util.concurrent.atomic.AtomicInteger realWaiterCount =
                new java.util.concurrent.atomic.AtomicInteger(0);

        RewindCondition(RewindReentrantLock lock, Condition fallback) {
            this.lock = lock;
            this.fallback = fallback;
        }

        boolean hasRealWaiters() {
            return realWaiterCount.get() > 0;
        }

        int realWaiterCount() {
            return realWaiterCount.get();
        }

        private RewindScheduler activeSchedForAwait(boolean interruptible) throws InterruptedException {
            RewindScheduler sched = lock.managedSched();
            if (sched == null) {
                return null;
            }
            if (lock.isRealHeldByCurrentThread() && !sched.isLockHeldByCurrentThread(lock)) {
                if (interruptible && sched.isThreadInterrupted(Thread.currentThread(), true)) {
                    throw new InterruptedException();
                }
                if (!lock.handOffRealHoldToVirtual(sched, callerLoc())) {
                    return null;
                }
            }
            sched.createCondition(this, lock);
            return sched;
        }

        private RewindScheduler activeSchedForAwaitUninterruptibly() {
            try {
                return activeSchedForAwait(false);
            } catch (InterruptedException impossible) {
                throw new AssertionError(impossible);
            }
        }

        @Override
        public void await() throws InterruptedException {
            RewindScheduler sched = activeSchedForAwait(true);
            if (sched == null) {
                lock.checkDetachedAwait();
                realWaiterCount.incrementAndGet();
                try {
                    fallback.await();
                } finally {
                    realWaiterCount.decrementAndGet();
                    lock.reacquireRealAfterFallbackAwait();
                }
                return;
            }
            if (sched.isThreadInterrupted(Thread.currentThread(), true)) throw new InterruptedException();
            sched.conditionAwait(this, false, -1L, callerLoc());
        }

        @Override
        public void awaitUninterruptibly() {
            RewindScheduler sched = activeSchedForAwaitUninterruptibly();
            if (sched == null) {
                lock.checkDetachedAwait();
                realWaiterCount.incrementAndGet();
                try {
                    fallback.awaitUninterruptibly();
                } finally {
                    realWaiterCount.decrementAndGet();
                    lock.reacquireRealAfterFallbackAwait();
                }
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
            RewindScheduler sched = activeSchedForAwait(true);
            if (sched == null) {
                lock.checkDetachedAwait();
                realWaiterCount.incrementAndGet();
                try {
                    return fallback.awaitNanos(nanosTimeout);
                } finally {
                    realWaiterCount.decrementAndGet();
                    lock.reacquireRealAfterFallbackAwait();
                }
            }
            if (sched.isThreadInterrupted(Thread.currentThread(), true)) throw new InterruptedException();
            if (nanosTimeout <= 0L) {
                sched.conditionAwait(this, true, 0L, callerLoc());
                return 0L;
            }
            long start = sched.getVirtualTimeNs();
            boolean signaled = sched.conditionAwait(this, true, nanosTimeout, callerLoc());
            if (!signaled) {
                return 0L;
            }
            long elapsed = sched.getVirtualTimeNs() - start;
            return nanosTimeout - elapsed;
        }

        @Override
        public boolean await(long time, TimeUnit unit) throws InterruptedException {
            long ns = unit.toNanos(time);
            RewindScheduler sched = activeSchedForAwait(true);
            if (sched == null) {
                lock.checkDetachedAwait();
                realWaiterCount.incrementAndGet();
                try {
                    return fallback.await(time, unit);
                } finally {
                    realWaiterCount.decrementAndGet();
                    lock.reacquireRealAfterFallbackAwait();
                }
            }
            if (sched.isThreadInterrupted(Thread.currentThread(), true)) throw new InterruptedException();
            return sched.conditionAwait(this, true, ns, callerLoc());
        }

        @Override
        public boolean awaitUntil(Date deadline) throws InterruptedException {
            long deadlineMs = deadline.getTime();
            RewindScheduler sched = activeSchedForAwait(true);
            if (sched == null) {
                lock.checkDetachedAwait();
                realWaiterCount.incrementAndGet();
                try {
                    return fallback.awaitUntil(deadline);
                } finally {
                    realWaiterCount.decrementAndGet();
                    lock.reacquireRealAfterFallbackAwait();
                }
            }
            if (sched.isThreadInterrupted(Thread.currentThread(), true)) throw new InterruptedException();
            long nowMs = sched.currentTimeMillis();
            long ns = deadlineMs <= nowMs
                    ? 0L
                    : RewindScheduler.satMul(RewindScheduler.satAdd(deadlineMs, -nowMs), 1_000_000L);
            return sched.conditionAwait(this, true, ns, callerLoc());
        }

        private void signalImpl(boolean all) {
            RewindScheduler sched = lock.managedSched();
            if (sched == null) {
                // Held virtually after the session: there are no virtual waiters left to wake, and the AQS
                // condition requires an AQS hold this thread does not have; temporarily take AQS hold if
                // pre-session real waiters remain.
                if (lock.detachedHoldCount() == 0) {
                    if (all) {
                        fallback.signalAll();
                    } else {
                        fallback.signal();
                    }
                } else if (hasRealWaiters()) {
                    lock.signalFallbackFromVirtualHold(fallback, all);
                }
                return;
            }
            if (lock.isRealHeldByCurrentThread() && !sched.isLockHeldByCurrentThread(lock)) {
                if (all) {
                    fallback.signalAll();
                } else {
                    fallback.signal();
                }
                sched.signalVirtualConditionIfWaiters(this, all, callerLoc());
                return;
            }
            sched.createCondition(this, lock);
            sched.conditionSignal(this, all, callerLoc());
            if (hasRealWaiters()) {
                lock.signalFallbackFromVirtualHold(fallback, all);
            }
        }

        @Override
        public void signal() {
            signalImpl(false);
        }

        @Override
        public void signalAll() {
            signalImpl(true);
        }
    }
}
