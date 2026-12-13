package dev.rewind.rt;

import java.util.concurrent.BrokenBarrierException;
import java.util.concurrent.CyclicBarrier;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;
import java.util.concurrent.locks.Condition;

/**
 * Cooperative CyclicBarrier subclass backed by RewindReentrantLock and Condition
 * so barrier synchronization executes deterministically under RewindScheduler.
 */
public class RewindCyclicBarrier extends CyclicBarrier {
    private static final class Generation {
        boolean broken = false;
        // A2:JMM-11: arrivals accumulate into arriveHb; the tripping thread acquires it, runs the barrier
        // action, and publishes tripHb, which every party acquires on successful return. Broken/timeout: no edge.
        long[] arriveHb;
        long[] tripHb;
    }

    private final RewindReentrantLock lock = new RewindReentrantLock(false, true, false);
    private final Condition trip = lock.newCondition();
    private final int parties;
    private final Runnable barrierCommand;
    private Generation generation = new Generation();
    private int count;

    public RewindCyclicBarrier(int parties) {
        this(parties, null);
    }

    public RewindCyclicBarrier(int parties, Runnable barrierAction) {
        super(parties, barrierAction);
        this.parties = parties;
        this.barrierCommand = barrierAction;
        this.count = parties;
    }

    private void nextGeneration() {
        trip.signalAll();
        count = parties;
        generation = new Generation();
    }

    private void breakBarrier() {
        generation.broken = true;
        count = parties;
        trip.signalAll();
    }

    private int dowait(boolean timed, long nanos)
            throws InterruptedException, BrokenBarrierException, TimeoutException {
        lock.lock();
        try {
            final Generation g = generation;

            if (g.broken) {
                throw new BrokenBarrierException();
            }

            if (Thread.interrupted()) {
                breakBarrier();
                throw new InterruptedException();
            }

            int index = --count;
            g.arriveHb = RewindScheduler.mergeClockArrays(g.arriveHb, RewindScheduler.snapshotAndBumpHbClock());
            if (index == 0) {
                boolean ranAction = false;
                try {
                    RewindScheduler.mergeHbClock(g.arriveHb);
                    final Runnable command = barrierCommand;
                    if (command != null) {
                        command.run();
                    }
                    g.tripHb = RewindScheduler.snapshotAndBumpHbClock();
                    ranAction = true;
                    nextGeneration();
                    return 0;
                } finally {
                    if (!ranAction) {
                        breakBarrier();
                    }
                }
            }

            for (;;) {
                try {
                    if (!timed) {
                        trip.await();
                    } else if (nanos > 0L) {
                        nanos = trip.awaitNanos(nanos);
                    }
                } catch (InterruptedException ie) {
                    if (g == generation && !g.broken) {
                        breakBarrier();
                        throw ie;
                    } else {
                        Thread.currentThread().interrupt();
                    }
                }

                if (g.broken) {
                    throw new BrokenBarrierException();
                }

                if (g != generation) {
                    RewindScheduler.mergeHbClock(g.tripHb);
                    return index;
                }

                if (timed && nanos <= 0L) {
                    breakBarrier();
                    throw new TimeoutException();
                }
            }
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public int getParties() {
        return parties;
    }

    @Override
    public int await() throws InterruptedException, BrokenBarrierException {
        try {
            return dowait(false, 0L);
        } catch (TimeoutException toe) {
            throw new Error(toe);
        }
    }

    @Override
    public int await(long timeout, TimeUnit unit)
            throws InterruptedException, BrokenBarrierException, TimeoutException {
        return dowait(true, unit.toNanos(timeout));
    }

    @Override
    public boolean isBroken() {
        lock.lock();
        try {
            return generation.broken;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public void reset() {
        lock.lock();
        try {
            breakBarrier();
            nextGeneration();
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public int getNumberWaiting() {
        lock.lock();
        try {
            return parties - count;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }
}
