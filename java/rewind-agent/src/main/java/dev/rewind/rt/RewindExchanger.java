package dev.rewind.rt;

import java.util.concurrent.Exchanger;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;
import java.util.concurrent.locks.Condition;

/**
 * Cooperative Exchanger subclass backed by RewindReentrantLock and a Condition so
 * pairwise exchanges and timed timeouts execute deterministically under RewindScheduler.
 */
public class RewindExchanger<V> extends Exchanger<V> {

    private static final class Slot<V> {
        final V item;
        V partnerItem;
        boolean matched;
        // A2:JMM-11: each side's pre-exchange clock, acquired by its partner after a successful exchange.
        long[] itemHb;
        long[] partnerHb;

        Slot(V item) {
            this.item = item;
        }
    }

    private final RewindReentrantLock lock = new RewindReentrantLock(false, true, false);
    private final Condition cond = lock.newCondition();
    private Slot<V> activeSlot = null;

    public RewindExchanger() {
        super();
    }

    @Override
    public V exchange(V x) throws InterruptedException {
        try {
            return doExchange(x, false, 0L);
        } catch (TimeoutException impossible) {
            throw new IllegalStateException(impossible);
        }
    }

    @Override
    public V exchange(V x, long timeout, TimeUnit unit)
            throws InterruptedException, TimeoutException {
        if (RewindHooks.threadInterrupted()) {
            throw new InterruptedException();
        }
        long nanos = unit.toNanos(timeout);
        return doExchange(x, true, nanos);
    }

    private V doExchange(V x, boolean timed, long nanos)
            throws InterruptedException, TimeoutException {
        if (RewindHooks.threadInterrupted()) {
            throw new InterruptedException();
        }
        lock.lockInterruptibly();
        try {
            if (activeSlot != null) {
                Slot<V> partner = activeSlot;
                activeSlot = null;
                partner.partnerItem = x;
                partner.matched = true;
                partner.partnerHb = RewindScheduler.snapshotAndBumpHbClock();
                RewindScheduler.mergeHbClock(partner.itemHb);
                cond.signalAll();
                return partner.item;
            }
            if (timed && nanos <= 0L) {
                throw new TimeoutException();
            }
            Slot<V> mySlot = new Slot<>(x);
            mySlot.itemHb = RewindScheduler.snapshotAndBumpHbClock();
            activeSlot = mySlot;
            try {
                while (!mySlot.matched) {
                    if (timed) {
                        if (nanos <= 0L) {
                            throw new TimeoutException();
                        }
                        if (RewindScheduler.shouldInjectTimeoutChaosIfActive("exchanger.exchange", "")) {
                            if (activeSlot == mySlot) {
                                activeSlot = null;
                            }
                            throw new TimeoutException();
                        }
                        nanos = cond.awaitNanos(nanos);
                    } else {
                        cond.await();
                    }
                }
                RewindScheduler.mergeHbClock(mySlot.partnerHb);
                return mySlot.partnerItem;
            } catch (InterruptedException ie) {
                if (mySlot.matched) {
                    Thread.currentThread().interrupt();
                    RewindScheduler.mergeHbClock(mySlot.partnerHb);
                    return mySlot.partnerItem;
                }
                throw ie;
            } finally {
                if (activeSlot == mySlot && !mySlot.matched) {
                    activeSlot = null;
                }
            }
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }
}
