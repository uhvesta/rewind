package dev.rewind.rt;

import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Collection;
import java.util.Deque;
import java.util.Iterator;
import java.util.NoSuchElementException;
import java.util.Objects;
import java.util.Spliterator;
import java.util.Spliterators;
import java.util.concurrent.Future;
import java.util.concurrent.LinkedTransferQueue;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.locks.Condition;
import java.util.function.Consumer;
import java.util.function.Predicate;

/**
 * Cooperative LinkedTransferQueue subclass backed by RewindReentrantLock and Conditions.
 */
public class RewindLinkedTransferQueue<E> extends LinkedTransferQueue<E> implements ElementHb.PerNodeClockQueue {
    private static final class Entry<E> {
        final E value;
        final boolean transfer;
        // A2:JMM-11: producer's pre-insert clock, acquired by the consumer that receives this element.
        final RewindScheduler.ScopedHb hb;
        boolean taken;
        boolean cancelled;

        Entry(E value, boolean transfer) {
            this.value = value;
            this.transfer = transfer;
            this.hb = RewindScheduler.snapshotScopedHb();
        }
    }

    private static final class ConsumerWaiter<E> {
        E value;
        RewindScheduler.ScopedHb hb;
        boolean fulfilled;
        boolean cancelled;
    }

    // A2:JMM-11: no HB through the bookkeeping lock; per-element publication lives in Entry.hb / ConsumerWaiter.hb.
    private final RewindReentrantLock lock = new RewindReentrantLock(false, true, false);
    private final Condition cond = lock.newCondition();
    private final Deque<Entry<E>> items = new ArrayDeque<Entry<E>>();
    private final Deque<ConsumerWaiter<E>> waiters = new ArrayDeque<ConsumerWaiter<E>>();

    public RewindLinkedTransferQueue() {
        super();
    }

    public RewindLinkedTransferQueue(Collection<? extends E> c) {
        super();
        Objects.requireNonNull(c);
        for (E e : c) {
            Objects.requireNonNull(e);
            items.addLast(new Entry<E>(e, false));
        }
    }

    private static <E> E mergeAndReturn(E value, RewindScheduler.ScopedHb hb) {
        RewindScheduler.mergeScopedHb(hb);
        return value;
    }

    private ConsumerWaiter<E> pollActiveWaiterLocked() {
        while (!waiters.isEmpty()) {
            ConsumerWaiter<E> w = waiters.pollFirst();
            if (!w.cancelled && !w.fulfilled) {
                return w;
            }
        }
        return null;
    }

    private Entry<E> pollActiveItemLocked() {
        while (!items.isEmpty()) {
            Entry<E> entry = items.pollFirst();
            if (!entry.cancelled && !entry.taken) {
                return entry;
            }
        }
        return null;
    }

    private Entry<E> peekActiveItemLocked() {
        while (!items.isEmpty()) {
            Entry<E> entry = items.peekFirst();
            if (entry.cancelled || entry.taken) {
                items.pollFirst();
            } else {
                return entry;
            }
        }
        return null;
    }

    private void fulfillWaiterLocked(ConsumerWaiter<E> w, E e) {
        w.value = e;
        w.hb = RewindScheduler.snapshotScopedHb();
        w.fulfilled = true;
        cond.signalAll();
    }

    @Override
    public boolean offer(E e) {
        Objects.requireNonNull(e);
        lock.lock();
        try {
            if (peekActiveItemLocked() == null) {
                ConsumerWaiter<E> w = pollActiveWaiterLocked();
                if (w != null) {
                    fulfillWaiterLocked(w, e);
                    return true;
                }
            }
            items.addLast(new Entry<E>(e, false));
            cond.signalAll();
            return true;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public void put(E e) {
        offer(e);
    }

    @Override
    public boolean offer(E e, long timeout, TimeUnit unit) {
        Objects.requireNonNull(e);
        Objects.requireNonNull(unit);
        return offer(e);
    }

    @Override
    public boolean add(E e) {
        return offer(e);
    }

    @Override
    public boolean tryTransfer(E e) {
        Objects.requireNonNull(e);
        lock.lock();
        try {
            if (peekActiveItemLocked() == null) {
                ConsumerWaiter<E> w = pollActiveWaiterLocked();
                if (w != null) {
                    fulfillWaiterLocked(w, e);
                    return true;
                }
            }
            return false;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public void transfer(E e) throws InterruptedException {
        Objects.requireNonNull(e);
        if (RewindHooks.threadInterrupted()) throw new InterruptedException();
        lock.lockInterruptibly();
        Entry<E> entry = null;
        try {
            if (peekActiveItemLocked() == null) {
                ConsumerWaiter<E> w = pollActiveWaiterLocked();
                if (w != null) {
                    fulfillWaiterLocked(w, e);
                    return;
                }
            }
            entry = new Entry<E>(e, true);
            items.addLast(entry);
            cond.signalAll();
            try {
                while (!entry.taken) {
                    cond.await();
                }
            } catch (InterruptedException ex) {
                if (!entry.taken) {
                    entry.cancelled = true;
                    items.remove(entry);
                    throw ex;
                }
                Thread.currentThread().interrupt();
            }
        } finally {
            if (lock.isHeldByCurrentThread()) {
                if (entry != null && !entry.taken) {
                    entry.cancelled = true;
                    items.remove(entry);
                }
                lock.unlock();
            }
        }
    }

    @Override
    public boolean tryTransfer(E e, long timeout, TimeUnit unit) throws InterruptedException {
        Objects.requireNonNull(e);
        Objects.requireNonNull(unit);
        if (RewindHooks.threadInterrupted()) throw new InterruptedException();
        long nanos = unit.toNanos(timeout);
        lock.lockInterruptibly();
        Entry<E> entry = null;
        try {
            if (peekActiveItemLocked() == null) {
                ConsumerWaiter<E> w = pollActiveWaiterLocked();
                if (w != null) {
                    fulfillWaiterLocked(w, e);
                    return true;
                }
            }
            if (nanos <= 0L) {
                return false;
            }
            entry = new Entry<E>(e, true);
            items.addLast(entry);
            cond.signalAll();
            try {
                while (!entry.taken) {
                    if (nanos <= 0L) {
                        entry.cancelled = true;
                        items.remove(entry);
                        return false;
                    }
                    nanos = cond.awaitNanos(nanos);
                }
                return true;
            } catch (InterruptedException ex) {
                if (!entry.taken) {
                    entry.cancelled = true;
                    items.remove(entry);
                    throw ex;
                }
                Thread.currentThread().interrupt();
                return true;
            }
        } finally {
            if (lock.isHeldByCurrentThread()) {
                if (entry != null && !entry.taken) {
                    entry.cancelled = true;
                    items.remove(entry);
                }
                lock.unlock();
            }
        }
    }

    @Override
    public E poll() {
        lock.lock();
        try {
            Entry<E> entry = pollActiveItemLocked();
            if (entry == null) {
                return null;
            }
            entry.taken = true;
            if (entry.transfer) {
                cond.signalAll();
            }
            return mergeAndReturn(entry.value, entry.hb);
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
            Entry<E> entry = pollActiveItemLocked();
            if (entry != null) {
                entry.taken = true;
                if (entry.transfer) {
                    cond.signalAll();
                }
                return mergeAndReturn(entry.value, entry.hb);
            }
            w = new ConsumerWaiter<E>();
            waiters.addLast(w);
            try {
                while (!w.fulfilled) {
                    Entry<E> e = pollActiveItemLocked();
                    if (e != null) {
                        e.taken = true;
                        if (e.transfer) {
                            cond.signalAll();
                        }
                        w.cancelled = true;
                        waiters.remove(w);
                        return mergeAndReturn(e.value, e.hb);
                    }
                    cond.await();
                }
                return mergeAndReturn(w.value, w.hb);
            } catch (InterruptedException ex) {
                if (!w.fulfilled) {
                    w.cancelled = true;
                    waiters.remove(w);
                    throw ex;
                }
                Thread.currentThread().interrupt();
                return mergeAndReturn(w.value, w.hb);
            }
        } finally {
            if (lock.isHeldByCurrentThread()) {
                if (w != null) {
                    if (!w.fulfilled) {
                        w.cancelled = true;
                    }
                    waiters.remove(w);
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
            Entry<E> entry = pollActiveItemLocked();
            if (entry != null) {
                entry.taken = true;
                if (entry.transfer) {
                    cond.signalAll();
                }
                return mergeAndReturn(entry.value, entry.hb);
            }
            if (nanos <= 0L) {
                return null;
            }
            if (RewindScheduler.shouldInjectTimeoutChaosIfActive("queue.poll", "")) {
                return null;
            }
            w = new ConsumerWaiter<E>();
            waiters.addLast(w);
            try {
                while (!w.fulfilled) {
                    Entry<E> e = pollActiveItemLocked();
                    if (e != null) {
                        e.taken = true;
                        if (e.transfer) {
                            cond.signalAll();
                        }
                        w.cancelled = true;
                        waiters.remove(w);
                        return mergeAndReturn(e.value, e.hb);
                    }
                    if (nanos <= 0L) {
                        w.cancelled = true;
                        waiters.remove(w);
                        return null;
                    }
                    nanos = cond.awaitNanos(nanos);
                }
                return mergeAndReturn(w.value, w.hb);
            } catch (InterruptedException ex) {
                if (!w.fulfilled) {
                    w.cancelled = true;
                    waiters.remove(w);
                    throw ex;
                }
                Thread.currentThread().interrupt();
                return mergeAndReturn(w.value, w.hb);
            }
        } finally {
            if (lock.isHeldByCurrentThread()) {
                if (w != null) {
                    if (!w.fulfilled) {
                        w.cancelled = true;
                    }
                    waiters.remove(w);
                }
                lock.unlock();
            }
        }
    }

    @Override
    public E peek() {
        lock.lock();
        try {
            Entry<E> entry = peekActiveItemLocked();
            return entry == null ? null : mergeAndReturn(entry.value, entry.hb);
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public boolean hasWaitingConsumer() {
        lock.lock();
        try {
            for (ConsumerWaiter<E> w : waiters) {
                if (!w.cancelled && !w.fulfilled) {
                    return true;
                }
            }
            return false;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public int getWaitingConsumerCount() {
        lock.lock();
        try {
            int count = 0;
            for (ConsumerWaiter<E> w : waiters) {
                if (!w.cancelled && !w.fulfilled) {
                    count++;
                }
            }
            return count;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public void purgeCancelledFutures() {
        lock.lock();
        boolean removedTransfer = false;
        try {
            Iterator<Entry<E>> it = items.iterator();
            while (it.hasNext()) {
                Entry<E> entry = it.next();
                if (entry.cancelled || entry.taken) {
                    it.remove();
                    continue;
                }
                if (entry.value instanceof Future<?> && ((Future<?>) entry.value).isCancelled()) {
                    it.remove();
                    entry.taken = true;
                    if (entry.transfer) {
                        removedTransfer = true;
                    }
                }
            }
        } finally {
            if (lock.isHeldByCurrentThread()) {
                if (removedTransfer) {
                    cond.signalAll();
                }
                lock.unlock();
            }
        }
    }

    @Override
    public Object[] snapshotItemsWithoutHb() {
        lock.lock();
        try {
            ArrayList<Object> out = new ArrayList<Object>(items.size());
            for (Entry<E> entry : items) {
                if (!entry.cancelled && !entry.taken) {
                    out.add(entry.value);
                }
            }
            return out.toArray();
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
            int count = 0;
            for (Entry<E> entry : items) {
                if (!entry.cancelled && !entry.taken) {
                    count++;
                }
            }
            return count;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public boolean isEmpty() {
        lock.lock();
        try {
            return peekActiveItemLocked() == null;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public int remainingCapacity() {
        return Integer.MAX_VALUE;
    }

    @Override
    public boolean contains(Object o) {
        if (o == null) return false;
        RewindScheduler.ScopedHb savedClock = RewindScheduler.snapshotHbClockReadOnly();
        lock.lock();
        try {
            for (Entry<E> entry : items) {
                if (!entry.cancelled && !entry.taken) {
                    RewindScheduler.restoreHbClockReadOnly(savedClock);
                    if (o.equals(mergeAndReturn(entry.value, entry.hb))) {
                        return true;
                    }
                }
            }
            return false;
        } finally {
            RewindScheduler.restoreHbClockReadOnly(savedClock);
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public boolean remove(Object o) {
        if (o == null) return false;
        RewindScheduler.ScopedHb savedClock = RewindScheduler.snapshotHbClockReadOnly();
        boolean matched = false;
        lock.lock();
        try {
            Iterator<Entry<E>> it = items.iterator();
            while (it.hasNext()) {
                Entry<E> entry = it.next();
                if (entry.cancelled || entry.taken) {
                    it.remove();
                    continue;
                }
                RewindScheduler.restoreHbClockReadOnly(savedClock);
                if (o.equals(mergeAndReturn(entry.value, entry.hb))) {
                    it.remove();
                    entry.taken = true;
                    matched = true;
                    if (entry.transfer) {
                        cond.signalAll();
                    }
                    return true;
                }
            }
            return false;
        } finally {
            if (!matched) {
                RewindScheduler.restoreHbClockReadOnly(savedClock);
            }
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public void clear() {
        lock.lock();
        try {
            for (Entry<E> entry : items) {
                if (!entry.cancelled && !entry.taken && entry.transfer) {
                    entry.taken = true;
                }
            }
            items.clear();
            cond.signalAll();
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
        int n = 0;
        while (n < maxElements) {
            E e = poll();
            if (e == null) break;
            c.add(e);
            n++;
        }
        return n;
    }

    private ArrayList<E> snapshotValues() {
        lock.lock();
        try {
            ArrayList<E> list = new ArrayList<E>(items.size());
            for (Entry<E> entry : items) {
                if (!entry.cancelled && !entry.taken) {
                    list.add(mergeAndReturn(entry.value, entry.hb));
                }
            }
            return list;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
    }

    @Override
    public Iterator<E> iterator() {
        final ArrayList<Entry<E>> snapshot;
        lock.lock();
        try {
            snapshot = new ArrayList<Entry<E>>(items.size());
            for (Entry<E> entry : items) {
                if (!entry.cancelled && !entry.taken) {
                    snapshot.add(entry);
                }
            }
        } finally {
            if (lock.isHeldByCurrentThread()) {
                lock.unlock();
            }
        }
        return new Iterator<E>() {
            private int cursor = 0;
            private Entry<E> lastReturned = null;

            @Override
            public boolean hasNext() {
                return cursor < snapshot.size();
            }

            @Override
            public E next() {
                if (cursor >= snapshot.size()) {
                    throw new NoSuchElementException();
                }
                Entry<E> entry = snapshot.get(cursor++);
                lastReturned = entry;
                return mergeAndReturn(entry.value, entry.hb);
            }

            @Override
            public void remove() {
                Entry<E> target = lastReturned;
                if (target == null) {
                    throw new IllegalStateException();
                }
                lastReturned = null;
                lock.lock();
                try {
                    if (!target.cancelled && !target.taken) {
                        target.taken = true;
                        items.remove(target);
                        if (target.transfer) {
                            cond.signalAll();
                        }
                    }
                } finally {
                    if (lock.isHeldByCurrentThread()) {
                        lock.unlock();
                    }
                }
            }
        };
    }

    @Override
    public Spliterator<E> spliterator() {
        return Spliterators.spliterator(
                snapshotValues(),
                Spliterator.ORDERED | Spliterator.NONNULL | Spliterator.CONCURRENT);
    }

    @Override
    public Object[] toArray() {
        return snapshotValues().toArray();
    }

    @Override
    public <T> T[] toArray(T[] a) {
        return snapshotValues().toArray(a);
    }

    @Override
    public String toString() {
        ArrayList<E> snapshot = snapshotValues();
        if (snapshot.isEmpty()) {
            return "[]";
        }
        StringBuilder sb = new StringBuilder();
        sb.append('[');
        for (int i = 0; i < snapshot.size(); i++) {
            if (i > 0) {
                sb.append(", ");
            }
            E e = snapshot.get(i);
            sb.append(e == this ? "(this Collection)" : e);
        }
        return sb.append(']').toString();
    }

    @Override
    public void forEach(Consumer<? super E> action) {
        Objects.requireNonNull(action);
        ArrayList<E> snapshot = snapshotValues();
        for (int i = 0; i < snapshot.size(); i++) {
            action.accept(snapshot.get(i));
        }
    }

    @Override
    public boolean removeIf(Predicate<? super E> filter) {
        Objects.requireNonNull(filter);
        lock.lock();
        boolean modified = false;
        boolean removedTransfer = false;
        try {
            Iterator<Entry<E>> it = items.iterator();
            while (it.hasNext()) {
                Entry<E> entry = it.next();
                if (entry.cancelled || entry.taken) {
                    it.remove();
                    continue;
                }
                if (filter.test(mergeAndReturn(entry.value, entry.hb))) {
                    it.remove();
                    entry.taken = true;
                    modified = true;
                    if (entry.transfer) {
                        removedTransfer = true;
                    }
                }
            }
            return modified;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                if (removedTransfer) {
                    cond.signalAll();
                }
                lock.unlock();
            }
        }
    }

    @Override
    public boolean removeAll(Collection<?> c) {
        Objects.requireNonNull(c);
        return bulkRemove(c, false);
    }

    @Override
    public boolean retainAll(Collection<?> c) {
        Objects.requireNonNull(c);
        return bulkRemove(c, true);
    }

    private boolean bulkRemove(Collection<?> c, boolean retain) {
        lock.lock();
        boolean modified = false;
        boolean removedTransfer = false;
        try {
            Iterator<Entry<E>> it = items.iterator();
            while (it.hasNext()) {
                Entry<E> entry = it.next();
                if (entry.cancelled || entry.taken) {
                    it.remove();
                    continue;
                }
                boolean contained = c.contains(mergeAndReturn(entry.value, entry.hb));
                if (contained != retain) {
                    it.remove();
                    entry.taken = true;
                    modified = true;
                    if (entry.transfer) {
                        removedTransfer = true;
                    }
                }
            }
            return modified;
        } finally {
            if (lock.isHeldByCurrentThread()) {
                if (removedTransfer) {
                    cond.signalAll();
                }
                lock.unlock();
            }
        }
    }
}
