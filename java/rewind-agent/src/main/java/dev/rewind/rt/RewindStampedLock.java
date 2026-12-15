package dev.rewind.rt;

import java.util.IdentityHashMap;
import java.util.Map;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.locks.Condition;
import java.util.concurrent.locks.Lock;
import java.util.concurrent.locks.ReadWriteLock;
import java.util.concurrent.locks.StampedLock;

/**
 * Cooperative StampedLock subclass backed by RewindReentrantLock and Conditions so
 * write/read contention, timed tryLocks, and optimistic reads execute deterministically
 * under RewindScheduler while preserving JDK StampedLock stamp bit layout.
 */
public class RewindStampedLock extends StampedLock {
    private static final long LG_READERS = 7;
    private static final long RUNIT = 1L;
    private static final long WBIT = 1L << LG_READERS; // 128L
    private static final long RBITS = WBIT - 1L;       // 127L
    private static final long RFULL = RBITS - 1L;      // 126L
    private static final long ABITS = RBITS | WBIT;    // 255L
    private static final long SBITS = ~RBITS;          // ~127L
    private static final long ORIGIN = WBIT << 1;      // 256L

    private final String resourceBaseId = "stamped@" + Integer.toHexString(System.identityHashCode(this));
    private final RewindScheduler.SessionHb writeReleaseHb = new RewindScheduler.SessionHb();
    private final RewindScheduler.SessionHb readReleaseHb = new RewindScheduler.SessionHb();
    private int writeOwnerTid = -1;
    private long writeOwnerEpoch = 0L;

    private void acquiredWrite() {
        writeReleaseHb.mergeIntoCurrent();
        readReleaseHb.mergeIntoCurrent();
        writeOwnerTid = RewindScheduler.currentThreadId();
        writeOwnerEpoch = RewindScheduler.currentSessionEpoch();
        RewindScheduler.recordHeldResourceAcquired(resourceBaseId + ":W");
    }

    private void releasedWrite() {
        writeReleaseHb.replace();
        int ownerTid = writeOwnerTid;
        long ownerEpoch = writeOwnerEpoch;
        writeOwnerTid = -1;
        writeOwnerEpoch = 0L;
        if (ownerTid >= 0 && ownerEpoch != 0L) {
            RewindScheduler.recordHeldResourceReleased(ownerTid, ownerEpoch, resourceBaseId + ":W");
        }
    }

    private String readResource() {
        return resourceBaseId + ":R#" + RewindScheduler.currentThreadId();
    }

    private final RewindReentrantLock lock = new RewindReentrantLock(false, true, false);
    private final Condition readCond = lock.newCondition();
    private final Condition writeCond = lock.newCondition();

    private long stampState = ORIGIN;
    private int readerOverflow = 0;
    private int waitingWriters = 0;

    private ReadLockView readLockView;
    private WriteLockView writeLockView;
    private ReadWriteLockView readWriteLockView;

    public RewindStampedLock() {
        super();
    }

    private void unlockIfHeld() {
        if (lock.isHeldByCurrentThread()) {
            lock.unlock();
        }
    }

    private boolean canAcquireReadLocked() {
        return (stampState & WBIT) == 0L && waitingWriters == 0;
    }

    private final Map<Thread, Integer> readHoldCounts = new IdentityHashMap<>();

    private void releasedRead() {
        readReleaseHb.recordJoin();
        Thread me = Thread.currentThread();
        int count = readHoldCounts.getOrDefault(me, 0);
        if (count == 1) {
            readHoldCounts.remove(me);
            RewindScheduler.recordHeldResourceReleased(readResource());
        } else if (count > 1) {
            readHoldCounts.put(me, count - 1);
        }
    }

    private long grantReadLocked() {
        writeReleaseHb.mergeIntoCurrent();
        Thread me = Thread.currentThread();
        int count = readHoldCounts.getOrDefault(me, 0);
        readHoldCounts.put(me, count + 1);
        if (count == 0) RewindScheduler.recordHeldResourceAcquired(readResource());
        long r = stampState & RBITS;
        if (r < RFULL) {
            stampState += RUNIT;
            return stampState;
        }
        readerOverflow++;
        return stampState;
    }

    private long releaseWriteLocked() {
        releasedWrite();
        long next = stampState + WBIT;
        long s = (next == 0L) ? ORIGIN : next;
        stampState = s;
        if (waitingWriters > 0) {
            writeCond.signal();
        } else {
            readCond.signalAll();
        }
        return s;
    }

    private void releaseReadLocked() {
        releasedRead();
        if ((stampState & RBITS) == RFULL && readerOverflow > 0) {
            readerOverflow--;
        } else {
            stampState -= RUNIT;
        }
        if ((stampState & RBITS) == 0L && waitingWriters > 0) {
            writeCond.signal();
        } else if (waitingWriters == 0 && (stampState & WBIT) == 0L) {
            readCond.signalAll();
        }
    }

    private void signalReadersIfNoWaitingWritersLocked() {
        if (waitingWriters == 0 && (stampState & WBIT) == 0L) {
            readCond.signalAll();
        }
    }

    @Override
    public long writeLock() {
        lock.lock();
        try {
            if ((stampState & ABITS) != 0L) {
                waitingWriters++;
                try {
                    while ((stampState & ABITS) != 0L) {
                        writeCond.awaitUninterruptibly();
                    }
                } finally {
                    waitingWriters--;
                }
            }
            stampState += WBIT;
            acquiredWrite();
            return stampState;
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public long writeLockInterruptibly() throws InterruptedException {
        if (RewindHooks.threadInterrupted()) {
            throw new InterruptedException();
        }
        lock.lockInterruptibly();
        try {
            if ((stampState & ABITS) != 0L) {
                waitingWriters++;
                boolean acquired = false;
                try {
                    while ((stampState & ABITS) != 0L) {
                        writeCond.await();
                    }
                    acquired = true;
                } finally {
                    waitingWriters--;
                    if (!acquired) {
                        signalReadersIfNoWaitingWritersLocked();
                    }
                }
            }
            stampState += WBIT;
            acquiredWrite();
            return stampState;
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public long tryWriteLock() {
        lock.lock();
        try {
            if ((stampState & ABITS) == 0L) {
                stampState += WBIT;
                acquiredWrite();
                return stampState;
            }
            return 0L;
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public long tryWriteLock(long time, TimeUnit unit) throws InterruptedException {
        if (RewindHooks.threadInterrupted()) {
            throw new InterruptedException();
        }
        long nanos = unit.toNanos(time);
        lock.lockInterruptibly();
        try {
            if ((stampState & ABITS) != 0L) {
                if (nanos <= 0L) {
                    return 0L;
                }
                waitingWriters++;
                boolean acquired = false;
                try {
                    while ((stampState & ABITS) != 0L) {
                        if (nanos <= 0L) {
                            return 0L;
                        }
                        if (RewindScheduler.shouldInjectTimeoutChaosIfActive("stampedLock.tryWriteLock", "")) {
                            return 0L;
                        }
                        nanos = writeCond.awaitNanos(nanos);
                    }
                    acquired = true;
                } finally {
                    waitingWriters--;
                    if (!acquired) {
                        signalReadersIfNoWaitingWritersLocked();
                    }
                }
            }
            stampState += WBIT;
            acquiredWrite();
            return stampState;
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public long readLock() {
        lock.lock();
        try {
            while (!canAcquireReadLocked()) {
                readCond.awaitUninterruptibly();
            }
            return grantReadLocked();
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public long readLockInterruptibly() throws InterruptedException {
        if (RewindHooks.threadInterrupted()) {
            throw new InterruptedException();
        }
        lock.lockInterruptibly();
        try {
            while (!canAcquireReadLocked()) {
                readCond.await();
            }
            return grantReadLocked();
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public long tryReadLock() {
        lock.lock();
        try {
            if ((stampState & WBIT) == 0L) {
                return grantReadLocked();
            }
            return 0L;
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public long tryReadLock(long time, TimeUnit unit) throws InterruptedException {
        if (RewindHooks.threadInterrupted()) {
            throw new InterruptedException();
        }
        long nanos = unit.toNanos(time);
        lock.lockInterruptibly();
        try {
            if (!canAcquireReadLocked()) {
                if (nanos <= 0L) {
                    return 0L;
                }
                while (!canAcquireReadLocked()) {
                    if (nanos <= 0L) {
                        return 0L;
                    }
                    if (RewindScheduler.shouldInjectTimeoutChaosIfActive("stampedLock.tryReadLock", "")) {
                        return 0L;
                    }
                    nanos = readCond.awaitNanos(nanos);
                }
            }
            return grantReadLocked();
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public long tryOptimisticRead() {
        lock.lock();
        try {
            long s = stampState;
            long stamp = ((s & WBIT) == 0L) ? (s & SBITS) : 0L;
            if (stamp != 0L) {
                writeReleaseHb.mergeIntoCurrent();
            }
            return stamp;
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public boolean validate(long stamp) {
        if ((stamp & SBITS) == 0L) {
            return false;
        }
        lock.lock();
        try {
            boolean valid = (stamp & SBITS) == (stampState & SBITS);
            if (valid) writeReleaseHb.mergeIntoCurrent();
            return valid;
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public void unlockWrite(long stamp) {
        lock.lock();
        try {
            if (stampState != stamp || (stamp & WBIT) == 0L) {
                throw new IllegalMonitorStateException();
            }
            releaseWriteLocked();
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public void unlockRead(long stamp) {
        lock.lock();
        try {
            if ((stamp & WBIT) != 0L
                    || (stamp & RBITS) == 0L
                    || (stampState & SBITS) != (stamp & SBITS)
                    || (stampState & RBITS) == 0L) {
                throw new IllegalMonitorStateException();
            }
            releaseReadLocked();
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public void unlock(long stamp) {
        lock.lock();
        try {
            if ((stamp & WBIT) != 0L) {
                if (stampState != stamp) {
                    throw new IllegalMonitorStateException();
                }
                releaseWriteLocked();
            } else if ((stamp & RBITS) != 0L) {
                if ((stampState & SBITS) != (stamp & SBITS) || (stampState & RBITS) == 0L) {
                    throw new IllegalMonitorStateException();
                }
                releaseReadLocked();
            } else {
                throw new IllegalMonitorStateException();
            }
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public long tryConvertToWriteLock(long stamp) {
        lock.lock();
        try {
            long s = stampState;
            if ((s & SBITS) != (stamp & SBITS)) {
                return 0L;
            }
            long a = stamp & ABITS;
            long m = s & ABITS;
            if (m == 0L) {
                if (a != 0L) {
                    return 0L;
                }
                stampState = s + WBIT;
                acquiredWrite();
                return stampState;
            }
            if (m == WBIT) {
                return a == WBIT ? stamp : 0L;
            }
            if (m == RUNIT && a != 0L && a < WBIT) {
                releasedRead();
                stampState = s - RUNIT + WBIT;
                acquiredWrite();
                return stampState;
            }
            return 0L;
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public long tryConvertToReadLock(long stamp) {
        lock.lock();
        try {
            long s = stampState;
            if ((s & SBITS) != (stamp & SBITS)) {
                return 0L;
            }
            long a = stamp & ABITS;
            long m = s & ABITS;
            if (m == 0L) {
                if (a != 0L) {
                    return 0L;
                }
                return grantReadLocked();
            }
            if (m == WBIT) {
                if (a != WBIT) {
                    return 0L;
                }
                long next = s + WBIT;
                releasedWrite();
                stampState = (next == 0L) ? ORIGIN : next;
                grantReadLocked();
                if (waitingWriters == 0) {
                    readCond.signalAll();
                }
                return stampState;
            }
            if (a == 0L) {
                return grantReadLocked();
            }
            if (a < WBIT) {
                return stamp;
            }
            return 0L;
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public long tryConvertToOptimisticRead(long stamp) {
        lock.lock();
        try {
            long s = stampState;
            if ((s & SBITS) != (stamp & SBITS)) {
                return 0L;
            }
            long a = stamp & ABITS;
            long m = s & ABITS;
            if (m == 0L) {
                return a == 0L ? stamp : 0L;
            }
            if (m == WBIT) {
                return a == WBIT ? releaseWriteLocked() : 0L;
            }
            if (a == 0L) {
                return stamp;
            }
            if (a < WBIT) {
                releaseReadLocked();
                return stampState & SBITS;
            }
            return 0L;
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public boolean tryUnlockWrite() {
        lock.lock();
        try {
            if ((stampState & WBIT) != 0L) {
                releaseWriteLocked();
                return true;
            }
            return false;
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public boolean tryUnlockRead() {
        lock.lock();
        try {
            if ((stampState & RBITS) != 0L && (stampState & WBIT) == 0L) {
                releaseReadLocked();
                return true;
            }
            return false;
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public boolean isWriteLocked() {
        lock.lock();
        try {
            return (stampState & WBIT) != 0L;
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public boolean isReadLocked() {
        lock.lock();
        try {
            return (stampState & RBITS) != 0L;
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public int getReadLockCount() {
        lock.lock();
        try {
            return (int) (stampState & RBITS) + readerOverflow;
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public String toString() {
        long s;
        int reads;
        lock.lock();
        try {
            s = stampState;
            reads = (int) (s & RBITS) + readerOverflow;
        } finally {
            unlockIfHeld();
        }
        String suffix = ((s & ABITS) == 0L)
                ? "[Unlocked]"
                : (((s & WBIT) != 0L) ? "[Write-locked]" : "[Read-locks:" + reads + "]");
        return getClass().getName() + "@" + Integer.toHexString(RewindHooks.identityHashCode(this)) + suffix;
    }

    @Override
    public Lock asReadLock() {
        ReadLockView v = readLockView;
        if (v != null) {
            return v;
        }
        return (readLockView = new ReadLockView());
    }

    @Override
    public Lock asWriteLock() {
        WriteLockView v = writeLockView;
        if (v != null) {
            return v;
        }
        return (writeLockView = new WriteLockView());
    }

    @Override
    public ReadWriteLock asReadWriteLock() {
        ReadWriteLockView v = readWriteLockView;
        if (v != null) {
            return v;
        }
        return (readWriteLockView = new ReadWriteLockView());
    }

    private final class ReadLockView implements Lock {
        @Override
        public void lock() {
            readLock();
        }

        @Override
        public void lockInterruptibly() throws InterruptedException {
            readLockInterruptibly();
        }

        @Override
        public boolean tryLock() {
            return tryReadLock() != 0L;
        }

        @Override
        public boolean tryLock(long time, TimeUnit unit) throws InterruptedException {
            return tryReadLock(time, unit) != 0L;
        }

        @Override
        public void unlock() {
            if (!tryUnlockRead()) {
                throw new IllegalMonitorStateException();
            }
        }

        @Override
        public Condition newCondition() {
            throw new UnsupportedOperationException();
        }
    }

    private final class WriteLockView implements Lock {
        @Override
        public void lock() {
            writeLock();
        }

        @Override
        public void lockInterruptibly() throws InterruptedException {
            writeLockInterruptibly();
        }

        @Override
        public boolean tryLock() {
            return tryWriteLock() != 0L;
        }

        @Override
        public boolean tryLock(long time, TimeUnit unit) throws InterruptedException {
            return tryWriteLock(time, unit) != 0L;
        }

        @Override
        public void unlock() {
            if (!tryUnlockWrite()) {
                throw new IllegalMonitorStateException();
            }
        }

        @Override
        public Condition newCondition() {
            throw new UnsupportedOperationException();
        }
    }

    private final class ReadWriteLockView implements ReadWriteLock {
        @Override
        public Lock readLock() {
            return asReadLock();
        }

        @Override
        public Lock writeLock() {
            return asWriteLock();
        }
    }
}
