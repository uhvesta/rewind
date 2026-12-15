package dev.rewind.rt;

import java.util.ArrayList;
import java.util.Collection;
import java.util.Comparator;
import java.util.Iterator;
import java.util.Objects;
import java.util.PriorityQueue;
import java.util.SortedSet;
import java.util.Spliterator;
import java.util.concurrent.PriorityBlockingQueue;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.locks.Condition;
import java.util.function.Consumer;
import java.util.function.Predicate;

/**
 * Cooperative PriorityBlockingQueue subclass backed by RewindReentrantLock,
 * Condition, and PriorityQueue so waits yield deterministically under RewindScheduler.
 */
public class RewindPriorityBlockingQueue<E> extends PriorityBlockingQueue<E> implements ElementHb.PerNodeClockQueue {
    // A2:JMM-11: no HB through the bookkeeping lock; per-element publication lives in HbPriorityQueue.
    private final RewindReentrantLock lock = new RewindReentrantLock(false, true, false);
    private final Condition notEmpty = lock.newCondition();
    private final Comparator<? super E> comparator;
    private final ElementHb.HbPriorityQueue<E> q;

    public RewindPriorityBlockingQueue() {
        this(11, null);
    }

    public RewindPriorityBlockingQueue(int initialCapacity) {
        this(initialCapacity, null);
    }

    public RewindPriorityBlockingQueue(int initialCapacity, Comparator<? super E> comparator) {
        super();
        if (initialCapacity < 1) {
            throw new IllegalArgumentException();
        }
        this.comparator = comparator;
        this.q = comparator != null
                ? new ElementHb.HbPriorityQueue<>(initialCapacity, comparator)
                : new ElementHb.HbPriorityQueue<>(initialCapacity);
    }

    @SuppressWarnings("unchecked")
    public RewindPriorityBlockingQueue(Collection<? extends E> c) {
        super();
        Objects.requireNonNull(c);
        Comparator<? super E> cmp = null;
        if (c instanceof SortedSet<?>) {
            cmp = (Comparator<? super E>) ((SortedSet<?>) c).comparator();
        } else if (c instanceof PriorityBlockingQueue<?>) {
            cmp = (Comparator<? super E>) ((PriorityBlockingQueue<?>) c).comparator();
        } else if (c instanceof PriorityQueue<?>) {
            cmp = (Comparator<? super E>) ((PriorityQueue<?>) c).comparator();
        }
        this.comparator = cmp;
        int cap = Math.max(11, c.size());
        this.q = cmp != null
                ? new ElementHb.HbPriorityQueue<>(cap, cmp)
                : new ElementHb.HbPriorityQueue<>(cap);
        for (E e : c) {
            Objects.requireNonNull(e);
            this.q.offer(e);
        }
    }

    @Override
    public void purgeCancelledFutures() {
        lock.lock();
        try {
            q.purgeCancelledFutures();
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public Object[] snapshotItemsWithoutHb() {
        lock.lock();
        try {
            return q.snapshotItemsWithoutHb();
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
    public boolean add(E e) {
        return offer(e);
    }

    @Override
    public boolean offer(E e) {
        Objects.requireNonNull(e);
        lock.lock();
        try {
            q.offer(e);
            notEmpty.signal();
            return true;
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public void put(E e) {
        offer(e);
    }

    @Override
    public boolean offer(E e, long timeout, TimeUnit unit) {
        return offer(e);
    }

    @Override
    public E poll() {
        lock.lock();
        try {
            return q.poll();
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public E take() throws InterruptedException {
        lock.lockInterruptibly();
        try {
            while (q.isEmpty()) {
                notEmpty.await();
            }
            return q.poll();
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public E poll(long timeout, TimeUnit unit) throws InterruptedException {
        long nanos = unit.toNanos(timeout);
        lock.lockInterruptibly();
        try {
            while (q.isEmpty()) {
                if (nanos <= 0L) {
                    return null;
                }
                if (RewindScheduler.shouldInjectTimeoutChaosIfActive("queue.poll", "")) {
                    return null;
                }
                nanos = notEmpty.awaitNanos(nanos);
            }
            return q.poll();
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public E peek() {
        lock.lock();
        try {
            return q.peekAndSee();
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public Comparator<? super E> comparator() {
        return comparator;
    }

    @Override
    public int size() {
        lock.lock();
        try {
            return q.size();
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public boolean isEmpty() {
        lock.lock();
        try {
            return q.isEmpty();
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public int remainingCapacity() {
        return Integer.MAX_VALUE;
    }

    @Override
    public boolean contains(Object o) {
        if (o == null) {
            return false;
        }
        lock.lock();
        try {
            return q.contains(o);
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public boolean remove(Object o) {
        if (o == null) {
            return false;
        }
        lock.lock();
        try {
            return q.remove(o);
        } finally {
            unlockIfHeld();
        }
    }

    private Object[] snapshotNodes() {
        lock.lock();
        try {
            return q.snapshotNodes();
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
            q.removeNode(node);
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public int drainTo(Collection<? super E> c) {
        return drainTo(c, Integer.MAX_VALUE);
    }

    @Override
    public int drainTo(Collection<? super E> c, int maxElements) {
        Objects.requireNonNull(c);
        if (c == this) {
            throw new IllegalArgumentException();
        }
        if (maxElements <= 0) {
            return 0;
        }
        lock.lock();
        try {
            int n = 0;
            while (n < maxElements) {
                E e = q.poll();
                if (e == null) {
                    break;
                }
                c.add(e);
                n++;
            }
            return n;
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public void clear() {
        lock.lock();
        try {
            q.clear();
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public Object[] toArray() {
        lock.lock();
        try {
            return q.toArray();
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public <T> T[] toArray(T[] a) {
        lock.lock();
        try {
            return q.toArray(a);
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public String toString() {
        return ElementHb.toStringFromSnapshot(this, toArray());
    }

    @Override
    public Iterator<E> iterator() {
        return ElementHb.snapshotNodeIterator(snapshotNodes(), this::removeNode);
    }

    @Override
    public Spliterator<E> spliterator() {
        lock.lock();
        try {
            return new ArrayList<>(q).spliterator();
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public void forEach(Consumer<? super E> action) {
        Objects.requireNonNull(action);
        Object[] snapshot = toArray();
        for (Object item : snapshot) {
            @SuppressWarnings("unchecked")
            E e = (E) item;
            action.accept(e);
        }
    }

    @Override
    public boolean removeIf(Predicate<? super E> filter) {
        Objects.requireNonNull(filter);
        lock.lock();
        try {
            return q.removeIf(filter);
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public boolean removeAll(Collection<?> c) {
        Objects.requireNonNull(c);
        lock.lock();
        try {
            return q.removeAll(c);
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public boolean retainAll(Collection<?> c) {
        Objects.requireNonNull(c);
        lock.lock();
        try {
            return q.retainAll(c);
        } finally {
            unlockIfHeld();
        }
    }
}
