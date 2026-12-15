package dev.rewind.rt;

import java.util.ArrayList;
import java.util.Collection;
import java.util.Iterator;
import java.util.List;
import java.util.NoSuchElementException;
import java.util.Objects;
import java.util.Spliterator;
import java.util.concurrent.LinkedBlockingDeque;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.locks.Condition;
import java.util.function.Consumer;
import java.util.function.Predicate;

/**
 * Cooperative LinkedBlockingDeque subclass backed by RewindReentrantLock and Conditions.
 */
public class RewindLinkedBlockingDeque<E> extends LinkedBlockingDeque<E> implements ElementHb.PerNodeClockQueue {
    private final int capacity;
    // A2:JMM-11: no HB through the bookkeeping lock; per-element publication lives in HbDeque.
    private final RewindReentrantLock lock = new RewindReentrantLock(false, true, false);
    private final Condition notEmpty = lock.newCondition();
    private final Condition notFull = lock.newCondition();
    private final ElementHb.HbDeque<E> items = new ElementHb.HbDeque<>();

    public RewindLinkedBlockingDeque() {
        this(Integer.MAX_VALUE);
    }

    public RewindLinkedBlockingDeque(int capacity) {
        super(capacity);
        this.capacity = capacity;
    }

    public RewindLinkedBlockingDeque(Collection<? extends E> c) {
        this(Integer.MAX_VALUE);
        for (E e : c) {
            Objects.requireNonNull(e);
            if (items.size() >= capacity) {
                throw new IllegalStateException("Deque full");
            }
            items.addLast(e);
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
    public void addFirst(E e) {
        if (!offerFirst(e)) {
            throw new IllegalStateException("Deque full");
        }
    }

    @Override
    public void addLast(E e) {
        if (!offerLast(e)) {
            throw new IllegalStateException("Deque full");
        }
    }

    @Override
    public boolean offerFirst(E e) {
        Objects.requireNonNull(e);
        lock.lock();
        try {
            if (items.size() >= capacity) {
                return false;
            }
            items.addFirst(e);
            notEmpty.signal();
            return true;
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public boolean offerLast(E e) {
        Objects.requireNonNull(e);
        lock.lock();
        try {
            if (items.size() >= capacity) {
                return false;
            }
            items.addLast(e);
            notEmpty.signal();
            return true;
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public void putFirst(E e) throws InterruptedException {
        Objects.requireNonNull(e);
        lock.lockInterruptibly();
        try {
            while (items.size() >= capacity) {
                notFull.await();
            }
            items.addFirst(e);
            notEmpty.signal();
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public void putLast(E e) throws InterruptedException {
        Objects.requireNonNull(e);
        lock.lockInterruptibly();
        try {
            while (items.size() >= capacity) {
                notFull.await();
            }
            items.addLast(e);
            notEmpty.signal();
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public boolean offerFirst(E e, long timeout, TimeUnit unit) throws InterruptedException {
        Objects.requireNonNull(e);
        long nanos = unit.toNanos(timeout);
        lock.lockInterruptibly();
        try {
            while (items.size() >= capacity) {
                if (nanos <= 0L) {
                    return false;
                }
                nanos = notFull.awaitNanos(nanos);
            }
            items.addFirst(e);
            notEmpty.signal();
            return true;
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public boolean offerLast(E e, long timeout, TimeUnit unit) throws InterruptedException {
        Objects.requireNonNull(e);
        long nanos = unit.toNanos(timeout);
        lock.lockInterruptibly();
        try {
            while (items.size() >= capacity) {
                if (nanos <= 0L) {
                    return false;
                }
                nanos = notFull.awaitNanos(nanos);
            }
            items.addLast(e);
            notEmpty.signal();
            return true;
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public E removeFirst() {
        E x = pollFirst();
        if (x == null) {
            throw new NoSuchElementException();
        }
        return x;
    }

    @Override
    public E removeLast() {
        E x = pollLast();
        if (x == null) {
            throw new NoSuchElementException();
        }
        return x;
    }

    @Override
    public E pollFirst() {
        lock.lock();
        try {
            if (items.isEmpty()) {
                return null;
            }
            E v = items.pollFirst();
            notFull.signal();
            return v;
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public E pollLast() {
        lock.lock();
        try {
            if (items.isEmpty()) {
                return null;
            }
            E v = items.pollLast();
            notFull.signal();
            return v;
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public E takeFirst() throws InterruptedException {
        lock.lockInterruptibly();
        try {
            while (items.isEmpty()) {
                notEmpty.await();
            }
            E v = items.pollFirst();
            notFull.signal();
            return v;
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public E takeLast() throws InterruptedException {
        lock.lockInterruptibly();
        try {
            while (items.isEmpty()) {
                notEmpty.await();
            }
            E v = items.pollLast();
            notFull.signal();
            return v;
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public E pollFirst(long timeout, TimeUnit unit) throws InterruptedException {
        long nanos = unit.toNanos(timeout);
        lock.lockInterruptibly();
        try {
            while (items.isEmpty()) {
                if (nanos <= 0L) {
                    return null;
                }
                if (RewindScheduler.shouldInjectTimeoutChaosIfActive("queue.poll", "")) {
                    return null;
                }
                nanos = notEmpty.awaitNanos(nanos);
            }
            E v = items.pollFirst();
            notFull.signal();
            return v;
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public E pollLast(long timeout, TimeUnit unit) throws InterruptedException {
        long nanos = unit.toNanos(timeout);
        lock.lockInterruptibly();
        try {
            while (items.isEmpty()) {
                if (nanos <= 0L) {
                    return null;
                }
                if (RewindScheduler.shouldInjectTimeoutChaosIfActive("queue.poll", "")) {
                    return null;
                }
                nanos = notEmpty.awaitNanos(nanos);
            }
            E v = items.pollLast();
            notFull.signal();
            return v;
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public E getFirst() {
        E x = peekFirst();
        if (x == null) {
            throw new NoSuchElementException();
        }
        return x;
    }

    @Override
    public E getLast() {
        E x = peekLast();
        if (x == null) {
            throw new NoSuchElementException();
        }
        return x;
    }

    @Override
    public E peekFirst() {
        lock.lock();
        try {
            return items.peekFirst();
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public E peekLast() {
        lock.lock();
        try {
            return items.peekLast();
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public boolean removeFirstOccurrence(Object o) {
        if (o == null) {
            return false;
        }
        lock.lock();
        try {
            boolean removed = items.removeFirstOccurrence(o);
            if (removed) {
                notFull.signal();
            }
            return removed;
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public boolean removeLastOccurrence(Object o) {
        if (o == null) {
            return false;
        }
        lock.lock();
        try {
            boolean removed = items.removeLastOccurrence(o);
            if (removed) {
                notFull.signal();
            }
            return removed;
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public boolean add(E e) {
        addLast(e);
        return true;
    }

    @Override
    public boolean offer(E e) {
        return offerLast(e);
    }

    @Override
    public void put(E e) throws InterruptedException {
        putLast(e);
    }

    @Override
    public boolean offer(E e, long timeout, TimeUnit unit) throws InterruptedException {
        return offerLast(e, timeout, unit);
    }

    @Override
    public E remove() {
        return removeFirst();
    }

    @Override
    public E poll() {
        return pollFirst();
    }

    @Override
    public E take() throws InterruptedException {
        return takeFirst();
    }

    @Override
    public E poll(long timeout, TimeUnit unit) throws InterruptedException {
        return pollFirst(timeout, unit);
    }

    @Override
    public E element() {
        return getFirst();
    }

    @Override
    public E peek() {
        return peekFirst();
    }

    @Override
    public int remainingCapacity() {
        lock.lock();
        try {
            return capacity - items.size();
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
            unlockIfHeld();
        }
    }

    @Override
    public void push(E e) {
        addFirst(e);
    }

    @Override
    public E pop() {
        return removeFirst();
    }

    @Override
    public boolean remove(Object o) {
        return removeFirstOccurrence(o);
    }

    @Override
    public int size() {
        lock.lock();
        try {
            return items.size();
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public boolean isEmpty() {
        lock.lock();
        try {
            return items.isEmpty();
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public boolean contains(Object o) {
        if (o == null) {
            return false;
        }
        lock.lock();
        try {
            return items.contains(o);
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public boolean containsAll(Collection<?> c) {
        Objects.requireNonNull(c);
        lock.lock();
        try {
            return items.containsAll(c);
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public boolean addAll(Collection<? extends E> c) {
        Objects.requireNonNull(c);
        if (c == this) {
            throw new IllegalArgumentException();
        }
        boolean modified = false;
        for (E e : c) {
            if (add(e)) {
                modified = true;
            }
        }
        return modified;
    }

    @Override
    public Object[] toArray() {
        lock.lock();
        try {
            return items.toArray();
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public <T> T[] toArray(T[] a) {
        lock.lock();
        try {
            return items.toArray(a);
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public String toString() {
        return ElementHb.toStringFromSnapshot(this, toArray());
    }

    @Override
    public void clear() {
        lock.lock();
        try {
            items.clear();
            notFull.signalAll();
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public Iterator<E> iterator() {
        return ElementHb.snapshotNodeIterator(snapshotNodes(false), this::removeNode);
    }

    @Override
    public Iterator<E> descendingIterator() {
        return ElementHb.snapshotNodeIterator(snapshotNodes(true), this::removeNode);
    }

    private Object[] snapshotNodes(boolean descending) {
        lock.lock();
        try {
            return items.snapshotNodes(descending);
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

    @Override
    public Spliterator<E> spliterator() {
        lock.lock();
        try {
            return new ArrayList<>(items).spliterator();
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public void forEach(Consumer<? super E> action) {
        Objects.requireNonNull(action);
        List<E> snapshot;
        lock.lock();
        try {
            snapshot = new ArrayList<>(items);
        } finally {
            unlockIfHeld();
        }
        snapshot.forEach(action);
    }

    @Override
    public boolean removeIf(Predicate<? super E> filter) {
        Objects.requireNonNull(filter);
        lock.lock();
        try {
            boolean removed = items.removeIf(filter);
            if (removed) {
                notFull.signalAll();
            }
            return removed;
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public boolean removeAll(Collection<?> c) {
        Objects.requireNonNull(c);
        lock.lock();
        try {
            boolean modified = items.removeAll(c);
            if (modified) {
                notFull.signalAll();
            }
            return modified;
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public boolean retainAll(Collection<?> c) {
        Objects.requireNonNull(c);
        lock.lock();
        try {
            boolean modified = items.retainAll(c);
            if (modified) {
                notFull.signalAll();
            }
            return modified;
        } finally {
            unlockIfHeld();
        }
    }
}
