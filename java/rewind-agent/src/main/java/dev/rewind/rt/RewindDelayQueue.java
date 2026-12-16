package dev.rewind.rt;

import java.lang.ref.WeakReference;
import java.util.ArrayList;
import java.util.Collection;
import java.util.Iterator;
import java.util.List;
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
    private final List<WeakReference<Runnable>> headChangeListeners = new ArrayList<>();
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

    void addHeadChangeListener(Runnable listener) {
        if (listener == null) {
            return;
        }
        synchronized (headChangeListeners) {
            Iterator<WeakReference<Runnable>> it = headChangeListeners.iterator();
            while (it.hasNext()) {
                Runnable existing = it.next().get();
                if (existing == null) {
                    it.remove();
                } else if (existing == listener) {
                    return;
                }
            }
            headChangeListeners.add(new WeakReference<>(listener));
        }
    }

    private void notifyHeadChangeListeners() {
        List<Runnable> listeners = null;
        synchronized (headChangeListeners) {
            if (headChangeListeners.isEmpty()) {
                return;
            }
            Iterator<WeakReference<Runnable>> it = headChangeListeners.iterator();
            while (it.hasNext()) {
                Runnable r = it.next().get();
                if (r == null) {
                    it.remove();
                } else {
                    if (listeners == null) {
                        listeners = new ArrayList<>(1);
                    }
                    listeners.add(r);
                }
            }
        }
        if (listeners != null) {
            for (int i = 0; i < listeners.size(); i++) {
                listeners.get(i).run();
            }
        }
    }

    /**
     * Returns the remaining delay (clamped to {@code >= 0}) of the earliest entry,
     * or {@link Long#MIN_VALUE} when the queue is empty, without leaving an HB edge
     * on the peeking thread.
     */
    long peekDelayNanos() {
        RewindScheduler.ScopedHb savedClock = RewindScheduler.snapshotHbClockReadOnly();
        lock.lock();
        try {
            E first = q.peekAndSee();
            if (first == null) {
                return Long.MIN_VALUE;
            }
            return Math.max(0L, first.getDelay(TimeUnit.NANOSECONDS));
        } finally {
            unlockIfHeld();
            RewindScheduler.restoreHbClockReadOnly(savedClock);
        }
    }

    @Override
    public boolean offer(E e) {
        Objects.requireNonNull(e);
        boolean headChanged = false;
        lock.lock();
        try {
            q.offer(e);
            if (q.peek() == e) {
                leader = null;
                available.signal();
                headChanged = true;
            }
            return true;
        } finally {
            unlockIfHeld();
            if (headChanged) {
                notifyHeadChangeListeners();
            }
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
            E oldHead = q.peek();
            boolean removed = q.remove(o);
            if (removed && q.peek() != oldHead) {
                leader = null;
                if (q.peek() != null) {
                    available.signal();
                }
            }
            return removed;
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
            E oldHead = q.peek();
            if (q.removeNode(node) && q.peek() != oldHead) {
                leader = null;
                if (q.peek() != null) {
                    available.signal();
                }
            }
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
            leader = null;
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
