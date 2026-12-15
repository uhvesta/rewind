package dev.rewind.rt;

import java.util.ArrayList;
import java.util.Collection;
import java.util.Iterator;
import java.util.Objects;
import java.util.Spliterator;
import java.util.concurrent.DelayQueue;
import java.util.concurrent.Delayed;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.locks.Condition;

/**
 * Cooperative DelayQueue subclass backed by RewindReentrantLock and a virtual-time Condition
 * so timed waits advance cooperatively under RewindScheduler without OS-level parking.
 */
public class RewindDelayQueue<E extends Delayed> extends DelayQueue<E> implements ElementHb.PerNodeClockQueue {
    // A2:JMM-11: no HB through the bookkeeping lock; per-element publication lives in HbPriorityQueue.
    private final RewindReentrantLock lock = new RewindReentrantLock(false, true, false);
    private final ElementHb.HbPriorityQueue<E> q = new ElementHb.HbPriorityQueue<>(11);
    private final Condition available = lock.newCondition();
    private Thread leader = null;

    public RewindDelayQueue() {
        super();
    }

    public RewindDelayQueue(Collection<? extends E> c) {
        this();
        addAll(c);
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
            if (q.peek() == e) {
                leader = null;
                available.signal();
            }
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
            E first = q.peekAndSee();
            if (first == null || first.getDelay(TimeUnit.NANOSECONDS) > 0L) {
                return null;
            }
            return q.poll();
        } finally {
            unlockIfHeld();
        }
    }

    @Override
    public E take() throws InterruptedException {
        lock.lockInterruptibly();
        try {
            for (;;) {
                E first = q.peekAndSee();
                if (first == null) {
                    available.await();
                } else {
                    long delay = first.getDelay(TimeUnit.NANOSECONDS);
                    if (delay <= 0L) {
                        return q.poll();
                    }
                    first = null;
                    if (leader != null) {
                        available.await();
                    } else {
                        Thread thisThread = Thread.currentThread();
                        leader = thisThread;
                        try {
                            available.awaitNanos(delay);
                        } finally {
                            if (leader == thisThread) {
                                leader = null;
                            }
                        }
                    }
                }
            }
        } finally {
            if (leader == null && q.peek() != null) {
                available.signal();
            }
            unlockIfHeld();
        }
    }

    @Override
    public E poll(long timeout, TimeUnit unit) throws InterruptedException {
        long nanos = unit.toNanos(timeout);
        lock.lockInterruptibly();
        try {
            for (;;) {
                E first = q.peekAndSee();
                if (first == null) {
                    if (nanos <= 0L) {
                        return null;
                    }
                    if (RewindScheduler.shouldInjectTimeoutChaosIfActive("queue.poll", "")) {
                        return null;
                    }
                    nanos = available.awaitNanos(nanos);
                } else {
                    long delay = first.getDelay(TimeUnit.NANOSECONDS);
                    if (delay <= 0L) {
                        return q.poll();
                    }
                    if (nanos <= 0L) {
                        return null;
                    }
                    if (RewindScheduler.shouldInjectTimeoutChaosIfActive("queue.poll", "")) {
                        return null;
                    }
                    first = null;
                    if (nanos < delay || leader != null) {
                        nanos = available.awaitNanos(nanos);
                    } else {
                        Thread thisThread = Thread.currentThread();
                        leader = thisThread;
                        try {
                            long timeLeft = available.awaitNanos(delay);
                            nanos -= delay - timeLeft;
                        } finally {
                            if (leader == thisThread) {
                                leader = null;
                            }
                        }
                    }
                }
            }
        } finally {
            if (leader == null && q.peek() != null) {
                available.signal();
            }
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
                E first = q.peekAndSee();
                if (first == null || first.getDelay(TimeUnit.NANOSECONDS) > 0L) {
                    break;
                }
                c.add(first);
                q.poll();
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
}
