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
    // A2:JMM-11 (root only): arrivals of the current phase accumulate into arriveHb; the advancing
    // thread acquires them before onAdvance and publishes advanceHb (cumulative across phases), which a
    // thread returning from an await after the phase changed acquires. getters/timeouts: no edge.
    private final RewindScheduler.SessionHb arriveHb = new RewindScheduler.SessionHb();
    private final RewindScheduler.SessionHb advanceHb = new RewindScheduler.SessionHb();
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
                this.countsPhase = root.phase;
                if (root.terminated) {
                    this.parties = 0;
                    this.unarrived = 0;
                } else if (parties > 0) {
                    rp.doRegisterLocked(1);
                    this.countsPhase = root.phase;
                    if (root.terminated) {
                        this.parties = 0;
                        this.unarrived = 0;
                    } else {
                        this.parties = parties;
                        this.unarrived = parties;
                    }
                }
            } finally {
                if (lock.isHeldByCurrentThread()) {
                    lock.unlock();
                }
            }
        } else {
            this.root = this;
            this.lock = new RewindReentrantLock(false, true, false);
            this.phaseCond = this.lock.newCondition();
            if (parent != null) {
                if (parent.isTerminated()) {
                    this.terminated = true;
                } else if (parties > 0) {
                    int p = parent.register();
                    this.phase = p & MAX_PHASE;
                    this.terminated = p < 0;
                    this.parties = parties;
                    this.unarrived = parties;
                } else {
                    // A child shares its parent tree's phase number (JDK Phaser semantics).
                    this.phase = parent.getPhase() & MAX_PHASE;
                }
            } else {
                this.parties = parties;
                this.unarrived = parties;
            }
        }
    }

    /**
     * Phase that this child's arrival counts belong to (children of a RewindPhaser only). A child
     * whose parties have all arrived keeps {@code unarrived == 0} until the root actually advances,
     * exactly like JDK Phaser#reconcileState; resetting earlier let a party arrive twice in one root
     * phase and advance the tree prematurely (A2:CON-18).
     */
    private int countsPhase = 0;
    private boolean registeringWithParent = false;

    /** Virtual poll interval while waiting on a non-Rewind parent, which cannot signal our condition. */
    private static final long FOREIGN_PARENT_POLL_NS = 1_000_000L;

    private boolean hasForeignParent() {
        return parent != null && !(parent instanceof RewindPhaser);
    }

    /** Brings this phaser's counts up to date with its root (or, for a non-Rewind parent, with that parent). */
    private void reconcileLocked() {
        if (root == this) {
            if (hasForeignParent() && !terminated) {
                int pp = parent.getPhase();
                if (pp < 0) {
                    terminated = true;
                    phaseCond.signalAll();
                } else if (pp != phase) {
                    phase = pp;
                    unarrived = parties;
                    phaseCond.signalAll();
                }
            }
            return;
        }
        root.reconcileLocked();
        if (!root.terminated && countsPhase != root.phase) {
            countsPhase = root.phase;
            unarrived = parties;
        }
    }

    /** Waits (lock held) until the tree leaves {@code p} or terminates; returns whether it timed out. */
    private boolean awaitPhaseChangeLocked(int p, boolean interruptible, boolean timed, long[] nanos)
            throws InterruptedException {
        boolean interrupted = false;
        try {
            while (true) {
                reconcileLocked();
                if (root.terminated || root.phase != p) {
                    root.advanceHb.mergeIntoCurrent();
                    return false;
                }
                if (timed && nanos[0] <= 0L) {
                    return true;
                }
                try {
                    if (root.hasForeignParent()) {
                        long step = timed ? Math.min(nanos[0], FOREIGN_PARENT_POLL_NS) : FOREIGN_PARENT_POLL_NS;
                        long left = phaseCond.awaitNanos(step);
                        if (timed) {
                            nanos[0] -= (step - Math.max(0L, left));
                        }
                    } else if (timed) {
                        nanos[0] = phaseCond.awaitNanos(nanos[0]);
                    } else {
                        phaseCond.await();
                    }
                } catch (InterruptedException ie) {
                    if (interruptible) {
                        throw ie;
                    }
                    interrupted = true;
                }
            }
        } finally {
            if (interrupted) {
                Thread.currentThread().interrupt();
            }
        }
    }

    private int currentPhaseLocked() {
        reconcileLocked();
        return root.terminated ? (root.phase | Integer.MIN_VALUE) : root.phase;
    }

    private int doRegisterLocked(int registrations) {
        reconcileLocked();
        while (!root.terminated && (registeringWithParent || (parties > 0 && unarrived == 0 && parent != null))) {
            if (registeringWithParent) {
                phaseCond.awaitUninterruptibly();
            } else {
                // All current parties already arrived and the parent has not advanced yet: like
                // JDK Phaser#doRegister, wait for the advance before joining the next phase.
                try {
                    awaitPhaseChangeLocked(root.phase, false, false, null);
                } catch (InterruptedException impossible) {
                    // non-interruptible wait
                }
            }
            reconcileLocked();
        }
        if (root.terminated) {
            return root.phase | Integer.MIN_VALUE;
        }
        if (this.parties + registrations > MAX_PARTIES) {
            throw new IllegalStateException("Attempt to register more than " + MAX_PARTIES + " parties");
        }
        if (this.parties == 0 && parent != null) {
            registeringWithParent = true;
            try {
                if (parent instanceof RewindPhaser) {
                    ((RewindPhaser) parent).doRegisterLocked(1);
                } else {
                    parent.register();
                }
            } finally {
                registeringWithParent = false;
                phaseCond.signalAll();
            }
            reconcileLocked();
            if (root.terminated) {
                return root.phase | Integer.MIN_VALUE;
            }
        }
        this.parties += registrations;
        this.unarrived += registrations;
        return root.phase;
    }

    private int doArriveLocked(boolean deregister) {
        reconcileLocked();
        if (root.terminated) {
            return root.phase | Integer.MIN_VALUE;
        }
        if (unarrived <= 0) {
            throw new IllegalStateException("Attempted arrival of unregistered party for " + this);
        }
        int arrivalPhase = root.phase;
        root.arriveHb.recordJoin();
        unarrived--;
        if (deregister) {
            parties--;
        }
        if (unarrived == 0) {
            if (parent == null) {
                arriveHb.consumeIntoCurrent();
                boolean shouldTerminate = onAdvance(arrivalPhase, parties);
                advanceHb.recordJoin();
                if (shouldTerminate) {
                    root.terminated = true;
                } else {
                    root.phase = (arrivalPhase + 1) & MAX_PHASE;
                    unarrived = parties;
                }
                phaseCond.signalAll();
            } else if (parent instanceof RewindPhaser) {
                // Counts stay at zero until the root advances (reconcileLocked), so a party cannot
                // arrive twice in one root phase.
                ((RewindPhaser) parent).doArriveLocked(parties == 0);
            } else {
                // Non-Rewind parent: arrive there and mirror its phase; our waiters poll it.
                if (parties == 0) {
                    parent.arriveAndDeregister();
                } else {
                    parent.arrive();
                }
                reconcileLocked();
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
            try {
                awaitPhaseChangeLocked(arrivalPhase, false, false, null);
            } catch (InterruptedException impossible) {
                // non-interruptible wait
            }
            return currentPhaseLocked();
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
            try {
                awaitPhaseChangeLocked(phase, false, false, null);
            } catch (InterruptedException impossible) {
                // non-interruptible wait
            }
            return currentPhaseLocked();
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public int awaitAdvanceInterruptibly(int phase) throws InterruptedException {
        if (RewindHooks.threadInterrupted()) {
            throw new InterruptedException();
        }
        if (phase < 0) {
            return phase;
        }
        lock.lockInterruptibly();
        try {
            awaitPhaseChangeLocked(phase, true, false, null);
            return currentPhaseLocked();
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
        if (RewindHooks.threadInterrupted()) {
            throw new InterruptedException();
        }
        if (phase < 0) {
            return phase;
        }
        lock.lockInterruptibly();
        try {
            if (awaitPhaseChangeLocked(phase, true, true, new long[] {nanos})) {
                throw new TimeoutException();
            }
            return currentPhaseLocked();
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
                if (root.hasForeignParent()) {
                    root.parent.forceTermination();
                }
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
            return currentPhaseLocked();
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
            reconcileLocked();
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
            reconcileLocked();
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
            reconcileLocked();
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
            int p = currentPhaseLocked();
            return getClass().getName() + "@" + Integer.toHexString(System.identityHashCode(this))
                    + "[phase = " + p + " parties = " + parties + " arrived = " + Math.max(0, parties - unarrived) + "]";
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }
}
