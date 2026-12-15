package dev.rewind.rt;

import java.util.ArrayList;
import java.util.Collection;
import java.util.Date;
import java.util.IdentityHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.locks.Condition;
import java.util.concurrent.locks.ReentrantReadWriteLock;

/**
 * Cooperative ReentrantReadWriteLock subclass backed by RewindReentrantLock and Conditions
 * so reader/writer contention and timed tryLock execute deterministically under RewindScheduler.
 */
public class RewindReentrantReadWriteLock extends ReentrantReadWriteLock {
    private final String resourceBaseId = "rwlock@" + Integer.toHexString(System.identityHashCode(this));
    private final RewindScheduler.SessionHb writeReleaseHb = new RewindScheduler.SessionHb();
    private final RewindScheduler.SessionHb readReleaseHb = new RewindScheduler.SessionHb();

    private void acquiredWrite() {
        writeReleaseHb.mergeIntoCurrent();
        readReleaseHb.mergeIntoCurrent();
        RewindScheduler.recordHeldResourceAcquired(resourceBaseId + ":W");
    }

    private void releasedWrite() {
        writeReleaseHb.replace();
        RewindScheduler.recordHeldResourceReleased(resourceBaseId + ":W");
    }

    private String readResource() {
        return resourceBaseId + ":R#" + RewindScheduler.currentThreadId();
    }

    private final RewindReentrantLock lock;
    private final Condition readCond;
    private final Condition writeCond;
    private final RewindReadLock readerLock;
    private final RewindWriteLock writerLock;

    private final Map<Thread, Integer> readHolds = new IdentityHashMap<>();
    private int totalReadHolds = 0;
    private Thread writeOwner = null;
    private int writeHolds = 0;
    private int waitingWriters = 0;
    private final List<Thread> queuedReaders = new ArrayList<>();
    private final List<Thread> queuedWriters = new ArrayList<>();

    public RewindReentrantReadWriteLock() {
        this(false);
    }

    public RewindReentrantReadWriteLock(boolean fair) {
        super(fair);
        this.lock = new RewindReentrantLock(fair, true, false);
        this.readCond = this.lock.newCondition();
        this.writeCond = this.lock.newCondition();
        this.readerLock = new RewindReadLock(this);
        this.writerLock = new RewindWriteLock(this);
    }

    private void unlockIfHeld() {
        if (lock.isHeldByCurrentThread()) {
            lock.unlock();
        }
    }

    private boolean canAcquireReadLocked(Thread me) {
        if (writeOwner != null) {
            return writeOwner == me;
        }
        int myReads = readHolds.getOrDefault(me, 0);
        if (myReads > 0) {
            return true;
        }
        return waitingWriters == 0;
    }

    private boolean canAcquireWriteLocked(Thread me) {
        if (writeOwner == me) {
            return true;
        }
        return writeOwner == null && totalReadHolds == 0;
    }

    private void grantReadLocked(Thread me) {
        int count = readHolds.getOrDefault(me, 0);
        if (count == 0) {
            writeReleaseHb.mergeIntoCurrent();
            RewindScheduler.recordHeldResourceAcquired(readResource());
        }
        readHolds.put(me, count + 1);
        totalReadHolds++;
    }

    private void grantWriteLocked(Thread me) {
        writeOwner = me;
        if (++writeHolds == 1) acquiredWrite();
    }

    private void signalAfterWriteReleaseLocked() {
        if (totalReadHolds == 0 && waitingWriters > 0) {
            writeCond.signal();
        } else {
            readCond.signalAll();
        }
    }

    private void signalReadersIfNoWaitingWritersLocked() {
        if (waitingWriters == 0 && writeOwner == null) {
            readCond.signalAll();
        }
    }

    @Override
    public ReentrantReadWriteLock.ReadLock readLock() {
        return readerLock;
    }

    @Override
    public ReentrantReadWriteLock.WriteLock writeLock() {
        return writerLock;
    }

    @Override
    protected Thread getOwner() {
        lock.lock();
        try {
            return writeOwner;
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public int getReadLockCount() {
        lock.lock();
        try {
            return totalReadHolds;
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public boolean isWriteLocked() {
        lock.lock();
        try {
            return writeOwner != null;
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public boolean isWriteLockedByCurrentThread() {
        lock.lock();
        try {
            return writeOwner == Thread.currentThread();
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public int getWriteHoldCount() {
        lock.lock();
        try {
            return writeOwner == Thread.currentThread() ? writeHolds : 0;
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public int getReadHoldCount() {
        lock.lock();
        try {
            return readHolds.getOrDefault(Thread.currentThread(), 0);
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    protected Collection<Thread> getQueuedWriterThreads() {
        lock.lock();
        try {
            return new ArrayList<>(queuedWriters);
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    protected Collection<Thread> getQueuedReaderThreads() {
        lock.lock();
        try {
            return new ArrayList<>(queuedReaders);
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    protected Collection<Thread> getQueuedThreads() {
        lock.lock();
        try {
            List<Thread> all = new ArrayList<>(queuedWriters.size() + queuedReaders.size());
            all.addAll(queuedWriters);
            all.addAll(queuedReaders);
            return all;
        } finally {
            unlockIfHeld();
        }
    }

    private WriteLockCondition requireOwnedCondition(Condition condition) {
        if (condition == null) {
            throw new NullPointerException();
        }
        if (!(condition instanceof WriteLockCondition)) {
            throw new IllegalArgumentException("not owner");
        }
        WriteLockCondition wc = (WriteLockCondition) condition;
        if (wc.outer != this) {
            throw new IllegalArgumentException("not owner");
        }
        return wc;
    }

    @Override
    public boolean hasWaiters(Condition condition) {
        WriteLockCondition wc = requireOwnedCondition(condition);
        lock.lock();
        try {
            return !wc.waiters.isEmpty();
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public int getWaitQueueLength(Condition condition) {
        WriteLockCondition wc = requireOwnedCondition(condition);
        lock.lock();
        try {
            return wc.waiters.size();
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    protected Collection<Thread> getWaitingThreads(Condition condition) {
        WriteLockCondition wc = requireOwnedCondition(condition);
        lock.lock();
        try {
            return new ArrayList<>(wc.waiters);
        } finally {
            unlockIfHeld();
        }
    }

    public final class RewindReadLock extends ReentrantReadWriteLock.ReadLock {
        private RewindReadLock(RewindReentrantReadWriteLock parent) {
            super(parent);
        }

        @Override
        public void lock() {
            Thread me = Thread.currentThread();
            lock.lock();
            try {
                if (!canAcquireReadLocked(me)) {
                    queuedReaders.add(me);
                    try {
                        while (!canAcquireReadLocked(me)) {
                            readCond.awaitUninterruptibly();
                        }
                    } finally {
                        queuedReaders.remove(me);
                    }
                }
                grantReadLocked(me);
            } finally {
                unlockIfHeld();
            }
        }

        @Override
        public void lockInterruptibly() throws InterruptedException {
            Thread me = Thread.currentThread();
            lock.lockInterruptibly();
            try {
                if (!canAcquireReadLocked(me)) {
                    queuedReaders.add(me);
                    try {
                        while (!canAcquireReadLocked(me)) {
                            readCond.await();
                        }
                    } finally {
                        queuedReaders.remove(me);
                    }
                }
                grantReadLocked(me);
            } finally {
                unlockIfHeld();
            }
        }

        @Override
        public boolean tryLock() {
            Thread me = Thread.currentThread();
            lock.lock();
            try {
                if (writeOwner == null || writeOwner == me) {
                    grantReadLocked(me);
                    return true;
                }
                return false;
            } finally {
                unlockIfHeld();
            }
        }

        @Override
        public boolean tryLock(long timeout, TimeUnit unit) throws InterruptedException {
            long nanos = unit.toNanos(timeout);
            Thread me = Thread.currentThread();
            lock.lockInterruptibly();
            try {
                if (!canAcquireReadLocked(me)) {
                    if (nanos <= 0L) {
                        return false;
                    }
                    queuedReaders.add(me);
                    try {
                        while (!canAcquireReadLocked(me)) {
                            if (nanos <= 0L) {
                                return false;
                            }
                            nanos = readCond.awaitNanos(nanos);
                        }
                    } finally {
                        queuedReaders.remove(me);
                    }
                }
                grantReadLocked(me);
                return true;
            } finally {
                unlockIfHeld();
            }
        }

        @Override
        public void unlock() {
            Thread me = Thread.currentThread();
            lock.lock();
            try {
                int myReads = readHolds.getOrDefault(me, 0);
                if (myReads <= 0) {
                    throw new IllegalMonitorStateException("attempt to unlock read lock, not locked by current thread");
                }
                if (myReads == 1) {
                    readHolds.remove(me);
                    readReleaseHb.recordJoin();
                    RewindScheduler.recordHeldResourceReleased(readResource());
                } else {
                    readHolds.put(me, myReads - 1);
                }
                totalReadHolds--;
                if (totalReadHolds == 0 && waitingWriters > 0) {
                    writeCond.signal();
                } else {
                    signalReadersIfNoWaitingWritersLocked();
                }
            } finally {
                unlockIfHeld();
            }
        }
    }

    public final class RewindWriteLock extends ReentrantReadWriteLock.WriteLock {
        private RewindWriteLock(RewindReentrantReadWriteLock parent) {
            super(parent);
        }

        @Override
        public void lock() {
            Thread me = Thread.currentThread();
            lock.lock();
            try {
                if (!canAcquireWriteLocked(me)) {
                    waitingWriters++;
                    queuedWriters.add(me);
                    try {
                        while (!canAcquireWriteLocked(me)) {
                            writeCond.awaitUninterruptibly();
                        }
                    } finally {
                        queuedWriters.remove(me);
                        waitingWriters--;
                    }
                }
                grantWriteLocked(me);
            } finally {
                unlockIfHeld();
            }
        }

        @Override
        public void lockInterruptibly() throws InterruptedException {
            Thread me = Thread.currentThread();
            lock.lockInterruptibly();
            try {
                if (!canAcquireWriteLocked(me)) {
                    waitingWriters++;
                    queuedWriters.add(me);
                    boolean acquired = false;
                    try {
                        while (!canAcquireWriteLocked(me)) {
                            writeCond.await();
                        }
                        acquired = true;
                    } finally {
                        queuedWriters.remove(me);
                        waitingWriters--;
                        if (!acquired) {
                            signalReadersIfNoWaitingWritersLocked();
                        }
                    }
                }
                grantWriteLocked(me);
            } finally {
                unlockIfHeld();
            }
        }

        @Override
        public boolean tryLock() {
            Thread me = Thread.currentThread();
            lock.lock();
            try {
                if (canAcquireWriteLocked(me)) {
                    grantWriteLocked(me);
                    return true;
                }
                return false;
            } finally {
                unlockIfHeld();
            }
        }

        @Override
        public boolean tryLock(long timeout, TimeUnit unit) throws InterruptedException {
            long nanos = unit.toNanos(timeout);
            Thread me = Thread.currentThread();
            lock.lockInterruptibly();
            try {
                if (!canAcquireWriteLocked(me)) {
                    if (nanos <= 0L) {
                        return false;
                    }
                    waitingWriters++;
                    queuedWriters.add(me);
                    boolean acquired = false;
                    try {
                        while (!canAcquireWriteLocked(me)) {
                            if (nanos <= 0L) {
                                return false;
                            }
                            nanos = writeCond.awaitNanos(nanos);
                        }
                        acquired = true;
                    } finally {
                        queuedWriters.remove(me);
                        waitingWriters--;
                        if (!acquired) {
                            signalReadersIfNoWaitingWritersLocked();
                        }
                    }
                }
                grantWriteLocked(me);
                return true;
            } finally {
                unlockIfHeld();
            }
        }

        @Override
        public void unlock() {
            Thread me = Thread.currentThread();
            lock.lock();
            try {
                if (writeOwner != me) {
                    throw new IllegalMonitorStateException("attempt to unlock write lock, not locked by current thread");
                }
                writeHolds--;
                if (writeHolds == 0) {
                    releasedWrite();
                    writeOwner = null;
                    signalAfterWriteReleaseLocked();
                }
            } finally {
                unlockIfHeld();
            }
        }

        @Override
        public Condition newCondition() {
            return new WriteLockCondition(RewindReentrantReadWriteLock.this);
        }

        @Override
        public boolean isHeldByCurrentThread() {
            return isWriteLockedByCurrentThread();
        }

        @Override
        public int getHoldCount() {
            return getWriteHoldCount();
        }
    }

    private final class WriteLockCondition implements Condition {
        private final RewindReentrantReadWriteLock outer;
        private final Condition inner;
        private final List<Thread> waiters = new ArrayList<>();

        WriteLockCondition(RewindReentrantReadWriteLock outer) {
            this.outer = outer;
            this.inner = lock.newCondition();
        }

        private long releaseWriteLockForAwaitLocked(Thread me) {
            if (writeOwner != me) {
                throw new IllegalMonitorStateException();
            }
            int savedWriteHolds = writeHolds;
            int savedReadHolds = readHolds.getOrDefault(me, 0);
            releasedWrite();
            writeHolds = 0;
            writeOwner = null;
            if (savedReadHolds > 0) {
                readHolds.remove(me);
                totalReadHolds -= savedReadHolds;
                readReleaseHb.recordJoin();
                RewindScheduler.recordHeldResourceReleased(readResource());
            }
            signalAfterWriteReleaseLocked();
            return (((long) savedWriteHolds) << 32) | (savedReadHolds & 0xFFFFFFFFL);
        }

        private void reacquireWriteLockAfterAwaitLocked(Thread me, long savedHolds) {
            int savedWriteHolds = (int) (savedHolds >>> 32);
            int savedReadHolds = (int) savedHolds;
            waitingWriters++;
            queuedWriters.add(me);
            try {
                while (writeOwner != null || totalReadHolds != 0) {
                    writeCond.awaitUninterruptibly();
                }
            } finally {
                queuedWriters.remove(me);
                waitingWriters--;
            }
            writeOwner = me;
            writeHolds = savedWriteHolds;
            acquiredWrite();
            if (savedReadHolds > 0) {
                readHolds.put(me, savedReadHolds);
                totalReadHolds += savedReadHolds;
                RewindScheduler.recordHeldResourceAcquired(readResource());
            }
        }

        @Override
        public void await() throws InterruptedException {
            Thread me = Thread.currentThread();
            lock.lock();
            try {
                long savedHolds = releaseWriteLockForAwaitLocked(me);
                if (RewindHooks.threadInterrupted()) {
                    reacquireWriteLockAfterAwaitLocked(me, savedHolds);
                    throw new InterruptedException();
                }
                boolean interrupted = false;
                waiters.add(me);
                try {
                    inner.await();
                } catch (InterruptedException e) {
                    interrupted = true;
                } finally {
                    waiters.remove(me);
                    reacquireWriteLockAfterAwaitLocked(me, savedHolds);
                }
                if (interrupted) {
                    throw new InterruptedException();
                }
            } finally {
                unlockIfHeld();
            }
        }

        @Override
        public void awaitUninterruptibly() {
            Thread me = Thread.currentThread();
            lock.lock();
            try {
                long savedHolds = releaseWriteLockForAwaitLocked(me);
                waiters.add(me);
                try {
                    inner.awaitUninterruptibly();
                } finally {
                    waiters.remove(me);
                    reacquireWriteLockAfterAwaitLocked(me, savedHolds);
                }
            } finally {
                unlockIfHeld();
            }
        }

        @Override
        public long awaitNanos(long nanosTimeout) throws InterruptedException {
            Thread me = Thread.currentThread();
            lock.lock();
            try {
                long savedHolds = releaseWriteLockForAwaitLocked(me);
                if (RewindHooks.threadInterrupted()) {
                    reacquireWriteLockAfterAwaitLocked(me, savedHolds);
                    throw new InterruptedException();
                }
                boolean interrupted = false;
                long remaining = 0L;
                waiters.add(me);
                try {
                    remaining = inner.awaitNanos(nanosTimeout);
                } catch (InterruptedException e) {
                    interrupted = true;
                } finally {
                    waiters.remove(me);
                    reacquireWriteLockAfterAwaitLocked(me, savedHolds);
                }
                if (interrupted) {
                    throw new InterruptedException();
                }
                return remaining;
            } finally {
                unlockIfHeld();
            }
        }

        @Override
        public boolean await(long time, TimeUnit unit) throws InterruptedException {
            Thread me = Thread.currentThread();
            lock.lock();
            try {
                long savedHolds = releaseWriteLockForAwaitLocked(me);
                if (RewindHooks.threadInterrupted()) {
                    reacquireWriteLockAfterAwaitLocked(me, savedHolds);
                    throw new InterruptedException();
                }
                boolean interrupted = false;
                boolean signaled = false;
                waiters.add(me);
                try {
                    signaled = inner.await(time, unit);
                } catch (InterruptedException e) {
                    interrupted = true;
                } finally {
                    waiters.remove(me);
                    reacquireWriteLockAfterAwaitLocked(me, savedHolds);
                }
                if (interrupted) {
                    throw new InterruptedException();
                }
                return signaled;
            } finally {
                unlockIfHeld();
            }
        }

        @Override
        public boolean awaitUntil(Date deadline) throws InterruptedException {
            Thread me = Thread.currentThread();
            lock.lock();
            try {
                long savedHolds = releaseWriteLockForAwaitLocked(me);
                if (RewindHooks.threadInterrupted()) {
                    reacquireWriteLockAfterAwaitLocked(me, savedHolds);
                    throw new InterruptedException();
                }
                boolean interrupted = false;
                boolean signaled = false;
                waiters.add(me);
                try {
                    signaled = inner.awaitUntil(deadline);
                } catch (InterruptedException e) {
                    interrupted = true;
                } finally {
                    waiters.remove(me);
                    reacquireWriteLockAfterAwaitLocked(me, savedHolds);
                }
                if (interrupted) {
                    throw new InterruptedException();
                }
                return signaled;
            } finally {
                unlockIfHeld();
            }
        }

        @Override
        public void signal() {
            lock.lock();
            try {
                if (writeOwner != Thread.currentThread()) {
                    throw new IllegalMonitorStateException();
                }
                inner.signal();
            } finally {
                unlockIfHeld();
            }
        }

        @Override
        public void signalAll() {
            lock.lock();
            try {
                if (writeOwner != Thread.currentThread()) {
                    throw new IllegalMonitorStateException();
                }
                inner.signalAll();
            } finally {
                unlockIfHeld();
            }
        }
    }
}
