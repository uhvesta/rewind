package dev.rewind.rt;

import java.util.ArrayDeque;
import java.util.Collection;
import java.util.Deque;
import java.util.Objects;
import java.util.concurrent.SynchronousQueue;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.locks.Condition;

/**
 * Cooperative SynchronousQueue subclass backed by RewindReentrantLock and Conditions.
 */
public class RewindSynchronousQueue<E> extends SynchronousQueue<E> {
    private static final class Slot<E> {
        final E value;
        boolean taken = false;
        boolean cancelled = false;
        final Condition done;
        // A2:JMM-11: producer's pre-insert clock, acquired by the consumer that receives this element.
        final long[] hb;

        Slot(E value, Condition done) {
            this.value = value;
            this.done = done;
            this.hb = RewindScheduler.snapshotAndBumpHbClock();
        }
    }

    private final RewindReentrantLock lock;
    private final Condition cond;
    private final Deque<Slot<E>> pendingProducers = new ArrayDeque<>();
    private int waitingConsumers = 0;

    public RewindSynchronousQueue() {
        this(false);
    }

    public RewindSynchronousQueue(boolean fair) {
        super(fair);
        this.lock = new RewindReentrantLock(fair, true, false);
        this.cond = lock.newCondition();
    }

    private static <E> E received(Slot<E> slot) {
        RewindScheduler.mergeHbClock(slot.hb);
        return slot.value;
    }

    @Override
    public void put(E e) throws InterruptedException {
        Objects.requireNonNull(e);
        if (RewindHooks.threadInterrupted()) throw new InterruptedException();
        lock.lockInterruptibly();
        Slot<E> slot = new Slot<>(e, cond);
        pendingProducers.addLast(slot);
        try {
            cond.signalAll();
            while (!slot.taken) {
                cond.await();
            }
        } catch (InterruptedException ex) {
            if (!slot.taken) {
                slot.cancelled = true;
                pendingProducers.remove(slot);
                throw ex;
            }
            Thread.currentThread().interrupt();
        } finally {
            if (lock.isHeldByCurrentThread()) {
                pendingProducers.remove(slot);
                lock.unlock();
            }
        }
    }

    @Override
    public boolean offer(E e, long timeout, TimeUnit unit) throws InterruptedException {
        Objects.requireNonNull(e);
        if (RewindHooks.threadInterrupted()) throw new InterruptedException();
        long nanos = unit.toNanos(timeout);
        lock.lockInterruptibly();
        Slot<E> slot = new Slot<>(e, cond);
        pendingProducers.addLast(slot);
        try {
            cond.signalAll();
            while (!slot.taken) {
                if (nanos <= 0L) {
                    slot.cancelled = true;
                    pendingProducers.remove(slot);
                    return false;
                }
                nanos = cond.awaitNanos(nanos);
            }
            return true;
        } catch (InterruptedException ex) {
            if (!slot.taken) {
                slot.cancelled = true;
                pendingProducers.remove(slot);
                throw ex;
            }
            Thread.currentThread().interrupt();
            return true;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                pendingProducers.remove(slot);
                lock.unlock();
            }
        }
    }

    @Override
    public boolean offer(E e) {
        Objects.requireNonNull(e);
        lock.lock();
        try {
            if (waitingConsumers <= 0) {
                return false;
            }
            Slot<E> slot = new Slot<>(e, cond);
            pendingProducers.addLast(slot);
            cond.signalAll();
            return true;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public E take() throws InterruptedException {
        if (RewindHooks.threadInterrupted()) throw new InterruptedException();
        lock.lockInterruptibly();
        waitingConsumers++;
        try {
            while (true) {
                Slot<E> slot = pollActiveProducerLocked();
                if (slot != null) {
                    slot.taken = true;
                    cond.signalAll();
                    return received(slot);
                }
                cond.await();
            }
        } finally {
            if (lock.isHeldByCurrentThread()) {
                waitingConsumers--;
                lock.unlock();
            }
        }
    }

    @Override
    public E poll(long timeout, TimeUnit unit) throws InterruptedException {
        if (RewindHooks.threadInterrupted()) throw new InterruptedException();
        long nanos = unit.toNanos(timeout);
        lock.lockInterruptibly();
        waitingConsumers++;
        try {
            while (true) {
                Slot<E> slot = pollActiveProducerLocked();
                if (slot != null) {
                    slot.taken = true;
                    cond.signalAll();
                    return received(slot);
                }
                if (nanos <= 0L) {
                    return null;
                }
                if (RewindScheduler.shouldInjectTimeoutChaosIfActive("queue.poll", "")) {
                    return null;
                }
                nanos = cond.awaitNanos(nanos);
            }
        } finally {
            if (lock.isHeldByCurrentThread()) {
                waitingConsumers--;
                lock.unlock();
            }
        }
    }

    @Override
    public E poll() {
        lock.lock();
        try {
            Slot<E> slot = pollActiveProducerLocked();
            if (slot == null) return null;
            slot.taken = true;
            cond.signalAll();
            return received(slot);
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    private Slot<E> pollActiveProducerLocked() {
        while (!pendingProducers.isEmpty()) {
            Slot<E> s = pendingProducers.pollFirst();
            if (!s.cancelled && !s.taken) {
                return s;
            }
        }
        return null;
    }

    @Override
    public int drainTo(Collection<? super E> c) {
        Objects.requireNonNull(c);
        if (c == this) throw new IllegalArgumentException();
        int n = 0;
        E e;
        while ((e = poll()) != null) {
            c.add(e);
            n++;
        }
        return n;
    }

    @Override
    public int drainTo(Collection<? super E> c, int maxElements) {
        Objects.requireNonNull(c);
        if (c == this) throw new IllegalArgumentException();
        int n = 0;
        while (n < maxElements) {
            E e = poll();
            if (e == null) break;
            c.add(e);
            n++;
        }
        return n;
    }
}
