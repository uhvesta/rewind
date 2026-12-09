package dev.rewind.rt;

import java.util.concurrent.Phaser;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;
import java.util.concurrent.locks.Condition;

/**
 * Cooperative Phaser subclass backed by RewindReentrantLock and Condition
 * so phaser synchronization executes deterministically under RewindScheduler.
 */
public class RewindPhaser extends Phaser {
    private static final int MAX_PARTIES = 65535;
    private static final int MAX_PHASE = Integer.MAX_VALUE;

    private final Phaser parent;
    private final RewindPhaser root;
    private final RewindReentrantLock lock;
    private final Condition phaseCond;

    private int phase = 0;
    private int parties = 0;
    private int unarrived = 0;
    private boolean terminated = false;

    public RewindPhaser() {
        this(null, 0);
    }

    public RewindPhaser(int parties) {
        this(null, parties);
    }

    public RewindPhaser(Phaser parent) {
        this(parent, 0);
    }

    public RewindPhaser(Phaser parent, int parties) {
        super();
        if (parties < 0 || parties > MAX_PARTIES) {
            throw new IllegalArgumentException("Illegal number of parties");
        }
        this.parent = parent;
        if (parent instanceof RewindPhaser) {
            RewindPhaser rp = (RewindPhaser) parent;
            this.root = rp.root;
            this.lock = this.root.lock;
            this.phaseCond = this.root.phaseCond;
            lock.lock();
            try {
                if (root.terminated) {
                    this.parties = 0;
                    this.unarrived = 0;
                } else if (parties > 0) {
                    rp.doRegisterLocked(1);
                    this.parties = parties;
                    this.unarrived = parties;
                }
            } finally {
                if (lock.isHeldByCurrentThread()) {
                    lock.unlock();
                }
            }
        } else {
            this.root = this;
            this.lock = new RewindReentrantLock(false, true);
            this.phaseCond = this.lock.newCondition();
            if (parent != null) {
                if (parent.isTerminated()) {
                    this.terminated = true;
                } else if (parties > 0) {
                    parent.register();
                    this.parties = parties;
                    this.unarrived = parties;
                }
            } else {
                this.parties = parties;
                this.unarrived = parties;
            }
        }
    }

    private int doRegisterLocked(int registrations) {
        if (root.terminated) {
            return root.phase | Integer.MIN_VALUE;
        }
        if (this.parties + registrations > MAX_PARTIES) {
            throw new IllegalStateException("Attempt to register more than " + MAX_PARTIES + " parties");
        }
        if (this.parties == 0 && parent != null) {
            if (parent instanceof RewindPhaser) {
                ((RewindPhaser) parent).doRegisterLocked(1);
            } else {
                parent.register();
            }
        }
        this.parties += registrations;
        this.unarrived += registrations;
        return root.phase;
    }

    private int doArriveLocked(boolean deregister) {
        if (root.terminated) {
            return root.phase | Integer.MIN_VALUE;
        }
        if (unarrived <= 0) {
            throw new IllegalStateException("Attempted arrival of unregistered party for " + this);
        }
        int arrivalPhase = root.phase;
        unarrived--;
        if (deregister) {
            parties--;
        }
        if (unarrived == 0) {
            if (parent == null) {
                boolean shouldTerminate = onAdvance(arrivalPhase, parties);
                if (shouldTerminate) {
                    root.terminated = true;
                } else {
                    root.phase = (arrivalPhase + 1) & MAX_PHASE;
                    unarrived = parties;
                }
                phaseCond.signalAll();
            } else if (parent instanceof RewindPhaser) {
                if (parties == 0) {
                    ((RewindPhaser) parent).doArriveLocked(true);
                } else {
                    unarrived = parties;
                    ((RewindPhaser) parent).doArriveLocked(false);
                }
            } else {
                if (parties == 0) {
                    parent.arriveAndDeregister();
                } else {
                    unarrived = parties;
                    parent.arrive();
                }
            }
        }
        return arrivalPhase;
    }

    @Override
    public int register() {
        return bulkRegister(1);
    }

    @Override
    public int bulkRegister(int parties) {
        if (parties < 0) {
            throw new IllegalArgumentException();
        }
        if (parties == 0) {
            return rewindGetPhase();
        }
        lock.lock();
        try {
            return doRegisterLocked(parties);
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public int arrive() {
        lock.lock();
        try {
            return doArriveLocked(false);
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public int arriveAndDeregister() {
        lock.lock();
        try {
            return doArriveLocked(true);
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public int arriveAndAwaitAdvance() {
        lock.lock();
        try {
            int arrivalPhase = doArriveLocked(false);
            if (arrivalPhase < 0) {
                return arrivalPhase;
            }
            boolean interrupted = false;
            while (!root.terminated && root.phase == arrivalPhase) {
                try {
                    phaseCond.await();
                } catch (InterruptedException ie) {
                    interrupted = true;
                }
            }
            if (interrupted) {
                Thread.currentThread().interrupt();
            }
            return root.terminated ? (root.phase | Integer.MIN_VALUE) : root.phase;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public int awaitAdvance(int phase) {
        if (phase < 0) {
            return phase;
        }
        lock.lock();
        try {
            boolean interrupted = false;
            while (!root.terminated && root.phase == phase) {
                try {
                    phaseCond.await();
                } catch (InterruptedException ie) {
                    interrupted = true;
                }
            }
            if (interrupted) {
                Thread.currentThread().interrupt();
            }
            return root.terminated ? (root.phase | Integer.MIN_VALUE) : root.phase;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public int awaitAdvanceInterruptibly(int phase) throws InterruptedException {
        if (Thread.interrupted()) {
            throw new InterruptedException();
        }
        if (phase < 0) {
            return phase;
        }
        lock.lockInterruptibly();
        try {
            while (!root.terminated && root.phase == phase) {
                phaseCond.await();
            }
            return root.terminated ? (root.phase | Integer.MIN_VALUE) : root.phase;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public int awaitAdvanceInterruptibly(int phase, long timeout, TimeUnit unit)
            throws InterruptedException, TimeoutException {
        long nanos = unit.toNanos(timeout);
        if (Thread.interrupted()) {
            throw new InterruptedException();
        }
        if (phase < 0) {
            return phase;
        }
        lock.lockInterruptibly();
        try {
            while (!root.terminated && root.phase == phase) {
                if (nanos <= 0L) {
                    throw new TimeoutException();
                }
                nanos = phaseCond.awaitNanos(nanos);
            }
            return root.terminated ? (root.phase | Integer.MIN_VALUE) : root.phase;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public void forceTermination() {
        lock.lock();
        try {
            if (!root.terminated) {
                root.terminated = true;
                phaseCond.signalAll();
            }
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    /**
     * Cooperative replacement for {@link Phaser#getPhase()} (which is final on Phaser).
     */
    public int rewindGetPhase() {
        lock.lock();
        try {
            return root.terminated ? (root.phase | Integer.MIN_VALUE) : root.phase;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public int getRegisteredParties() {
        lock.lock();
        try {
            return parties;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public int getArrivedParties() {
        lock.lock();
        try {
            return Math.max(0, parties - unarrived);
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public int getUnarrivedParties() {
        lock.lock();
        try {
            return unarrived;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public Phaser getParent() {
        return parent;
    }

    @Override
    public Phaser getRoot() {
        return root;
    }

    @Override
    public boolean isTerminated() {
        lock.lock();
        try {
            return root.terminated;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    protected boolean onAdvance(int phase, int registeredParties) {
        return registeredParties == 0;
    }

    @Override
    public String toString() {
        lock.lock();
        try {
            int p = root.terminated ? (root.phase | Integer.MIN_VALUE) : root.phase;
            return getClass().getName() + "@" + Integer.toHexString(System.identityHashCode(this))
                    + "[phase = " + p + " parties = " + parties + " arrived = " + Math.max(0, parties - unarrived) + "]";
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }
}
