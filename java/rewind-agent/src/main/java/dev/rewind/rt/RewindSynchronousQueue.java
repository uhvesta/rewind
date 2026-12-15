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

    private static final class ConsumerWaiter<E> {
        E value;
        long[] hb;
        boolean fulfilled = false;
        boolean cancelled = false;
    }

    private final RewindReentrantLock lock;
    private final Condition cond;
    private final Deque<Slot<E>> pendingProducers = new ArrayDeque<>();
    private final Deque<ConsumerWaiter<E>> waitingConsumers = new ArrayDeque<>();

    public RewindSynchronousQueue() {
        this(false);
    }

    public RewindSynchronousQueue(boolean fair) {
        super(fair);
        this.lock = new RewindReentrantLock(fair, true, false);
        this.cond = lock.newCondition();
    }

    private static <E> E received(E value, long[] hb) {
        RewindScheduler.mergeHbClock(hb);
        return value;
    }

    private static <E> E received(Slot<E> slot) {
        return received(slot.value, slot.hb);
    }

    private ConsumerWaiter<E> pollActiveConsumerLocked() {
        while (!waitingConsumers.isEmpty()) {
            ConsumerWaiter<E> w = waitingConsumers.pollFirst();
            if (!w.cancelled && !w.fulfilled) {
                return w;
            }
        }
        return null;
    }

    private void fulfillWaiterLocked(ConsumerWaiter<E> w, E value) {
        w.value = value;
        w.hb = RewindScheduler.snapshotAndBumpHbClock();
        w.fulfilled = true;
        cond.signalAll();
    }

    @Override
    public void put(E e) throws InterruptedException {
        Objects.requireNonNull(e);
        if (RewindHooks.threadInterrupted()) throw new InterruptedException();
        lock.lockInterruptibly();
        Slot<E> slot = null;
        try {
            ConsumerWaiter<E> w = pollActiveConsumerLocked();
            if (w != null) {
                fulfillWaiterLocked(w, e);
                return;
            }
            slot = new Slot<>(e, cond);
            pendingProducers.addLast(slot);
            cond.signalAll();
            try {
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
            }
        } finally {
            if (lock.isHeldByCurrentThread()) {
                if (slot != null) {
                    if (!slot.taken) {
                        slot.cancelled = true;
                    }
                    pendingProducers.remove(slot);
                }
                lock.unlock();
            }
        }
    }

    @Override
    public boolean offer(E e, long timeout, TimeUnit unit) throws InterruptedException {
        Objects.requireNonNull(e);
        Objects.requireNonNull(unit);
        if (RewindHooks.threadInterrupted()) throw new InterruptedException();
        long nanos = unit.toNanos(timeout);
        lock.lockInterruptibly();
        Slot<E> slot = null;
        try {
            ConsumerWaiter<E> w = pollActiveConsumerLocked();
            if (w != null) {
                fulfillWaiterLocked(w, e);
                return true;
            }
            if (nanos <= 0L) {
                return false;
            }
            slot = new Slot<>(e, cond);
            pendingProducers.addLast(slot);
            cond.signalAll();
            try {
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
            }
        } finally {
            if (lock.isHeldByCurrentThread()) {
                if (slot != null) {
                    if (!slot.taken) {
                        slot.cancelled = true;
                    }
                    pendingProducers.remove(slot);
                }
                lock.unlock();
            }
        }
    }

    @Override
    public boolean offer(E e) {
        Objects.requireNonNull(e);
        lock.lock();
        try {
            ConsumerWaiter<E> w = pollActiveConsumerLocked();
            if (w == null) {
                return false;
            }
            fulfillWaiterLocked(w, e);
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
        ConsumerWaiter<E> w = null;
        try {
            Slot<E> slot = pollActiveProducerLocked();
            if (slot != null) {
                slot.taken = true;
                cond.signalAll();
                return received(slot);
            }
            w = new ConsumerWaiter<>();
            waitingConsumers.addLast(w);
            try {
                while (!w.fulfilled) {
                    Slot<E> s = pollActiveProducerLocked();
                    if (s != null) {
                        s.taken = true;
                        cond.signalAll();
                        w.cancelled = true;
                        waitingConsumers.remove(w);
                        return received(s);
                    }
                    cond.await();
                }
                return received(w.value, w.hb);
            } catch (InterruptedException ex) {
                if (!w.fulfilled) {
                    w.cancelled = true;
                    waitingConsumers.remove(w);
                    throw ex;
                }
                Thread.currentThread().interrupt();
                return received(w.value, w.hb);
            }
        } finally {
            if (lock.isHeldByCurrentThread()) {
                if (w != null) {
                    if (!w.fulfilled) {
                        w.cancelled = true;
                    }
                    waitingConsumers.remove(w);
                }
                lock.unlock();
            }
        }
    }

    @Override
    public E poll(long timeout, TimeUnit unit) throws InterruptedException {
        Objects.requireNonNull(unit);
        if (RewindHooks.threadInterrupted()) throw new InterruptedException();
        long nanos = unit.toNanos(timeout);
        lock.lockInterruptibly();
        ConsumerWaiter<E> w = null;
        try {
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
            w = new ConsumerWaiter<>();
            waitingConsumers.addLast(w);
            try {
                while (!w.fulfilled) {
                    Slot<E> s = pollActiveProducerLocked();
                    if (s != null) {
                        s.taken = true;
                        cond.signalAll();
                        w.cancelled = true;
                        waitingConsumers.remove(w);
                        return received(s);
                    }
                    if (nanos <= 0L) {
                        w.cancelled = true;
                        waitingConsumers.remove(w);
                        return null;
                    }
                    nanos = cond.awaitNanos(nanos);
                }
                return received(w.value, w.hb);
            } catch (InterruptedException ex) {
                if (!w.fulfilled) {
                    w.cancelled = true;
                    waitingConsumers.remove(w);
                    throw ex;
                }
                Thread.currentThread().interrupt();
                return received(w.value, w.hb);
            }
        } finally {
            if (lock.isHeldByCurrentThread()) {
                if (w != null) {
                    if (!w.fulfilled) {
                        w.cancelled = true;
                    }
                    waitingConsumers.remove(w);
                }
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
