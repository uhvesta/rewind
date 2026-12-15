package dev.rewind.rt;

import java.util.Collection;
import java.util.Iterator;
import java.util.Objects;
import java.util.Spliterator;
import java.util.Spliterators;
import java.util.concurrent.ArrayBlockingQueue;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.locks.Condition;
import java.util.function.BooleanSupplier;
import java.util.function.Consumer;
import java.util.function.Predicate;

/**
 * Cooperative ArrayBlockingQueue subclass backed by RewindReentrantLock and Conditions.
 */
public class RewindArrayBlockingQueue<E> extends ArrayBlockingQueue<E> implements ElementHb.PerNodeClockQueue {
    private final int capacity;
    private final RewindReentrantLock lock;
    private final Condition notEmpty;
    private final Condition notFull;
    private final ElementHb.HbDeque<E> items;

    public RewindArrayBlockingQueue(int capacity) {
        this(capacity, false);
    }

    public RewindArrayBlockingQueue(int capacity, boolean fair) {
        super(capacity, fair);
        this.capacity = capacity;
        // A2:JMM-11: no HB through the bookkeeping lock; per-element publication lives in HbDeque.
        this.lock = new RewindReentrantLock(fair, true, false);
        this.notEmpty = lock.newCondition();
        this.notFull = lock.newCondition();
        this.items = new ElementHb.HbDeque<>(Math.min(capacity, 64));
    }

    public RewindArrayBlockingQueue(int capacity, boolean fair, Collection<? extends E> c) {
        this(capacity, fair);
        for (E e : c) {
            Objects.requireNonNull(e);
            if (items.size() >= capacity) throw new IllegalStateException("Queue full");
            items.addLast(e);
        }
    }

    @Override
    public boolean offer(E e) {
        Objects.requireNonNull(e);
        lock.lock();
        try {
            if (items.size() >= capacity) return false;
            items.addLast(e);
            notEmpty.signal();
            return true;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public void put(E e) throws InterruptedException {
        Objects.requireNonNull(e);
        lock.lockInterruptibly();
        try {
            while (items.size() >= capacity) {
                notFull.await();
            }
            items.addLast(e);
            notEmpty.signal();
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public boolean offer(E e, long timeout, TimeUnit unit) throws InterruptedException {
        Objects.requireNonNull(e);
        long nanos = unit.toNanos(timeout);
        lock.lockInterruptibly();
        try {
            while (items.size() >= capacity) {
                if (nanos <= 0L) return false;
                nanos = notFull.awaitNanos(nanos);
            }
            items.addLast(e);
            notEmpty.signal();
            return true;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public E poll() {
        lock.lock();
        try {
            if (items.isEmpty()) return null;
            E v = items.pollFirst();
            notFull.signal();
            return v;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public E take() throws InterruptedException {
        lock.lockInterruptibly();
        try {
            while (items.isEmpty()) {
                notEmpty.await();
            }
            E v = items.pollFirst();
            notFull.signal();
            return v;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public E poll(long timeout, TimeUnit unit) throws InterruptedException {
        long nanos = unit.toNanos(timeout);
        lock.lockInterruptibly();
        try {
            while (items.isEmpty()) {
                if (nanos <= 0L) return null;
                if (RewindScheduler.shouldInjectTimeoutChaosIfActive("queue.poll", "")) {
                    return null;
                }
                nanos = notEmpty.awaitNanos(nanos);
            }
            E v = items.pollFirst();
            notFull.signal();
            return v;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public E peek() {
        lock.lock();
        try {
            return items.peekFirst();
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public int size() {
        lock.lock();
        try {
            return items.size();
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public int remainingCapacity() {
        lock.lock();
        try {
            return capacity - items.size();
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public boolean remove(Object o) {
        if (o == null) return false;
        lock.lock();
        try {
            boolean removed = items.remove(o);
            if (removed) notFull.signal();
            return removed;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public boolean contains(Object o) {
        if (o == null) return false;
        lock.lock();
        try {
            return items.contains(o);
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public void clear() {
        lock.lock();
        try {
            items.clear();
            notFull.signalAll();
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public int drainTo(Collection<? super E> c) {
        return drainTo(c, Integer.MAX_VALUE);
    }

    @Override
    public int drainTo(Collection<? super E> c, int maxElements) {
        Objects.requireNonNull(c);
        if (c == this) throw new IllegalArgumentException();
        if (maxElements <= 0) return 0;
        lock.lock();
        try {
            int n = 0;
            boolean removedAny = false;
            try {
                while (n < maxElements && !items.isEmpty()) {
                    E e = items.pollFirst();
                    removedAny = true;
                    c.add(e);
                    n++;
                }
            } finally {
                if (removedAny) {
                    notFull.signalAll();
                }
            }
            return n;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public Iterator<E> iterator() {
        return ElementHb.snapshotNodeIterator(snapshotNodes(), this::removeNode);
    }

    @Override
    public Spliterator<E> spliterator() {
        return Spliterators.spliterator(toArray(), Spliterator.ORDERED | Spliterator.NONNULL);
    }

    @Override
    public void forEach(Consumer<? super E> action) {
        Objects.requireNonNull(action);
        ElementHb.forEachSnapshot(toArray(), action);
    }

    @Override
    public boolean removeIf(Predicate<? super E> filter) {
        Objects.requireNonNull(filter);
        return bulkRemove(() -> items.removeIf(filter));
    }

    @Override
    public boolean removeAll(Collection<?> c) {
        Objects.requireNonNull(c);
        return bulkRemove(() -> items.removeAll(c));
    }

    @Override
    public boolean retainAll(Collection<?> c) {
        Objects.requireNonNull(c);
        return bulkRemove(() -> items.retainAll(c));
    }

    @Override
    public String toString() {
        return ElementHb.toStringFromSnapshot(this, toArray());
    }

    private Object[] snapshotNodes() {
        lock.lock();
        try {
            return items.snapshotNodes(false);
        } finally {
            unlockIfHeld();
        }
    }

    private void removeNode(ElementHb.Node<E> node) {
        if (node == null) {
            return;
        }
        lock.lock();
        try {
            if (items.removeNode(node)) {
                notFull.signal();
            }
        } finally {
            unlockIfHeld();
        }
    }

    private boolean bulkRemove(BooleanSupplier op) {
        lock.lock();
        try {
            int before = items.size();
            try {
                return op.getAsBoolean();
            } finally {
                if (items.size() < before) {
                    notFull.signalAll();
                }
            }
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public void purgeCancelledFutures() {
        lock.lock();
        try {
            if (items.purgeCancelledFutures()) {
                notFull.signalAll();
            }
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public Object[] snapshotItemsWithoutHb() {
        lock.lock();
        try {
            return items.snapshotItemsWithoutHb();
        } finally {
            unlockIfHeld();
        }
    }

    private void unlockIfHeld() {
        if (lock.isHeldByCurrentThread()) {
            lock.unlock();
        }
    }

    @Override
    public Object[] toArray() {
        lock.lock();
        try {
            return items.toArray();
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public <T> T[] toArray(T[] a) {
        lock.lock();
        try {
            return items.toArray(a);
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }
}
