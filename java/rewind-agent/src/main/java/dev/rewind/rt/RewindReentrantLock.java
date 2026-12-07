package dev.rewind.rt;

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

    public RewindReentrantLock() {
        this(false);
    }

    public RewindReentrantLock(boolean fair) {
        super(fair);
        this.fair = fair;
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
            if (Thread.interrupted()) {
                throw new InterruptedException();
            }
            sched.lockAcquire(this, fair, false, -1L, callerLoc());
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
            if (Thread.interrupted()) {
                throw new InterruptedException();
            }
            long ns = Math.max(0L, unit.toNanos(timeout));
            return sched.tryLock(this, fair, ns, callerLoc());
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

    private static final StackWalker STACK_WALKER = StackWalker.getInstance();

    private static String callerLoc() {
        if (!RewindScheduler.isActive()) {
            return "";
        }
        return STACK_WALKER.walk(frames -> frames
                .filter(f -> {
                    String cls = f.getClassName();
                    return !cls.startsWith("dev.rewind.rt.") || cls.endsWith("Test") || cls.contains("Test$");
                })
                .findFirst()
                .map(f -> {
                    String file = f.getFileName();
                    int line = f.getLineNumber();
                    if (file != null && !file.isEmpty()) {
                        return line > 0 ? file + ":" + line : file;
                    }
                    return f.getClassName() + (line > 0 ? ":" + line : "");
                })
                .orElse(""));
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
            sched.conditionAwait(this, -1L, callerLoc());
            if (Thread.interrupted()) throw new InterruptedException();
        }

        @Override
        public void awaitUninterruptibly() {
            RewindScheduler sched = activeSched();
            if (sched == null) {
                fallback.awaitUninterruptibly();
                return;
            }
            sched.conditionAwait(this, -1L, callerLoc());
        }

        @Override
        public long awaitNanos(long nanosTimeout) throws InterruptedException {
            RewindScheduler sched = activeSched();
            if (sched == null) {
                return fallback.awaitNanos(nanosTimeout);
            }
            if (Thread.interrupted()) throw new InterruptedException();
            long start = sched.nanoTime();
            sched.conditionAwait(this, Math.max(0L, nanosTimeout), callerLoc());
            if (Thread.interrupted()) throw new InterruptedException();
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
            long ns = Math.max(0L, unit.toNanos(time));
            boolean signaled = sched.conditionAwait(this, ns, callerLoc());
            if (Thread.interrupted()) throw new InterruptedException();
            return signaled;
        }

        @Override
        public boolean awaitUntil(Date deadline) throws InterruptedException {
            RewindScheduler sched = activeSched();
            if (sched == null) {
                return fallback.awaitUntil(deadline);
            }
            if (Thread.interrupted()) throw new InterruptedException();
            long remainingMs = Math.max(0L, deadline.getTime() - sched.currentTimeMillis());
            boolean signaled = sched.conditionAwait(this, RewindScheduler.satMul(remainingMs, 1_000_000L), callerLoc());
            if (Thread.interrupted()) throw new InterruptedException();
            return signaled;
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
