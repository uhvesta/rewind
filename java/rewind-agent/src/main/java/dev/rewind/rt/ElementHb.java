package dev.rewind.rt;

import java.util.ArrayDeque;
import java.util.Collection;
import java.util.Comparator;
import java.util.IdentityHashMap;
import java.util.Iterator;
import java.util.Map;
import java.util.NoSuchElementException;
import java.util.PriorityQueue;
import java.util.function.Consumer;
import java.util.function.Predicate;

/**
 * Per-element happens-before publication for the runtime's concurrent collections (A2:JMM-11).
 *
 * <p>JDK contract: actions in a thread before placing an object into a concurrent collection happen-before
 * actions after the access or removal of THAT element from the collection in another thread. Queries that
 * return no element (size, isEmpty, contains, a poll that returns null) create no edge. The collection's own
 * bookkeeping lock is created with {@code transferHb=false}; this class carries the edges instead.
 *
 * <p>Keyed by element identity, storing one FIFO clock slot per queued copy so a dropped or removed copy
 * never contaminates an earlier or later copy of the same reference. Callers must hold the collection's lock.
 */
final class ElementHb {
    private static final long[] NO_CLOCK = new long[0];

    private static final class Entry {
        long[] first;
        boolean hasFirst;
        ArrayDeque<long[]> more;

        void pushBack(long[] clock) {
            if (!hasFirst) {
                first = clock;
                hasFirst = true;
            } else {
                if (more == null) {
                    more = new ArrayDeque<>(2);
                }
                more.addLast(clock != null ? clock : NO_CLOCK);
            }
        }

        long[] popFront() {
            if (!hasFirst) {
                return null;
            }
            long[] c = first;
            if (more != null && !more.isEmpty()) {
                long[] next = more.pollFirst();
                first = (next == NO_CLOCK) ? null : next;
            } else {
                first = null;
                hasFirst = false;
            }
            return c;
        }

        boolean isEmpty() {
            return !hasFirst;
        }

        void mergeAllIntoCurrent() {
            if (hasFirst) {
                RewindScheduler.mergeHbClock(first);
                if (more != null) {
                    for (long[] c : more) {
                        if (c != NO_CLOCK) {
                            RewindScheduler.mergeHbClock(c);
                        }
                    }
                }
            }
        }
    }

    private Map<Object, Entry> entries = new IdentityHashMap<>();
    private long sessionEpoch = 0L;

    private void syncSession() {
        long cur = RewindScheduler.currentSessionEpoch();
        if (cur != 0L && sessionEpoch != cur) {
            entries.clear();
            sessionEpoch = cur;
        }
    }

    /** Insert side: snapshot the inserting thread's clock onto a new FIFO copy slot for {@code e}. */
    void put(Object e) {
        if (e == null) return;
        syncSession();
        long[] snap = RewindScheduler.snapshotAndBumpHbClock();
        Entry en = entries.get(e);
        if (en == null) {
            en = new Entry();
            entries.put(e, en);
        }
        en.pushBack(snap);
    }

    /** Removal side: acquire the element's oldest copy publication and drop that copy. Returns {@code e}. */
    <T> T take(T e) {
        if (e == null) return null;
        syncSession();
        Entry en = entries.get(e);
        if (en != null) {
            RewindScheduler.mergeHbClock(en.popFront());
            if (en.isEmpty()) entries.remove(e);
        }
        return e;
    }

    /** Access without removal (peek, iteration): acquire publication for present copies. Returns {@code e}. */
    <T> T see(T e) {
        if (e == null) return null;
        syncSession();
        Entry en = entries.get(e);
        if (en != null) en.mergeAllIntoCurrent();
        return e;
    }

    /** Element left the collection without being handed to the caller (clear, remove): no edge. */
    void drop(Object e) {
        if (e == null) return;
        Entry en = entries.get(e);
        if (en != null) {
            en.popFront();
            if (en.isEmpty()) entries.remove(e);
        }
    }

    /** Bulk access (iterator, toArray, forEach, bulk removal predicates): acquire every element present. */
    void seeAll(Iterable<?> items) {
        for (Object e : items) see(e);
    }

    /** After a bulk removal whose victims are unknown: keep entries only for elements still present. */
    void retainPresent(Iterable<?> items) {
        Map<Object, Entry> kept = new IdentityHashMap<>();
        for (Object e : items) {
            Entry old = entries.get(e);
            if (old == null || old.isEmpty()) continue;
            Entry en = kept.get(e);
            if (en == null) {
                en = new Entry();
                kept.put(e, en);
            }
            en.pushBack(old.popFront());
        }
        entries = kept;
    }

    void clear() {
        entries.clear();
    }

    private static Object firstEqual(Object o, Iterator<?> it) {
        while (it.hasNext()) {
            Object e = it.next();
            if (o.equals(e)) return e;
        }
        return null;
    }

    static <E> Iterator<E> wrapBackingIterator(final Iterator<E> it, final ElementHb hb) {
        return new Iterator<E>() {
            private E last;

            @Override public boolean hasNext() {
                return it.hasNext();
            }

            @Override public E next() {
                last = it.next();
                return last;
            }

            @Override public void remove() {
                it.remove();
                hb.drop(last);
            }
        };
    }

    static <E> Iterator<E> snapshotIterator(final Object[] snapshot, final Consumer<Object> removeAction) {
        return new Iterator<E>() {
            private int cursor;
            private int lastRet = -1;

            @Override public boolean hasNext() {
                return cursor < snapshot.length;
            }

            @Override
            @SuppressWarnings("unchecked")
            public E next() {
                if (cursor >= snapshot.length) {
                    throw new NoSuchElementException();
                }
                lastRet = cursor;
                return (E) snapshot[cursor++];
            }

            @Override public void remove() {
                if (lastRet < 0) {
                    throw new IllegalStateException();
                }
                removeAction.accept(snapshot[lastRet]);
                lastRet = -1;
            }
        };
    }

    static <E> boolean removeFirstIdentity(Iterable<E> items, Object target) {
        if (target == null) {
            return false;
        }
        return removeFirstIdentity(items.iterator(), target);
    }

    static <E> boolean removeFirstIdentity(Iterator<E> it, Object target) {
        if (target == null) {
            return false;
        }
        while (it.hasNext()) {
            if (target == it.next()) {
                it.remove();
                return true;
            }
        }
        return false;
    }

    @SuppressWarnings("unchecked")
    static <E> void forEachSnapshot(Object[] snapshot, Consumer<? super E> action) {
        for (Object item : snapshot) {
            action.accept((E) item);
        }
    }

    static String toStringFromSnapshot(Object self, Object[] snapshot) {
        if (snapshot.length == 0) {
            return "[]";
        }
        StringBuilder sb = new StringBuilder();
        sb.append('[');
        for (int i = 0; i < snapshot.length; i++) {
            if (i > 0) {
                sb.append(',').append(' ');
            }
            Object e = snapshot[i];
            sb.append(e == self ? "(this Collection)" : e);
        }
        return sb.append(']').toString();
    }

    /**
     * ArrayDeque whose insert/remove primitives carry per-element publication. Covers every path of the
     * deque-backed queues (add/offer/put go through addFirst/addLast, poll/take/remove through pollX or
     * removeXOccurrence; ArrayList copies for iterators go through toArray). JDK-internal bulk removals
     * are reconciled by {@link #retainPresent}.
     */
    static final class HbDeque<E> extends ArrayDeque<E> {
        final ElementHb hb = new ElementHb();

        HbDeque() {
            super();
        }

        HbDeque(int numElements) {
            super(numElements);
        }

        @Override public void addFirst(E e) {
            super.addFirst(e);
            hb.put(e);
        }

        @Override public void addLast(E e) {
            super.addLast(e);
            hb.put(e);
        }

        @Override public E pollFirst() {
            return hb.take(super.pollFirst());
        }

        @Override public E pollLast() {
            return hb.take(super.pollLast());
        }

        @Override public E peekFirst() {
            return hb.see(super.peekFirst());
        }

        @Override public E peekLast() {
            return hb.see(super.peekLast());
        }

        @Override public boolean removeFirstOccurrence(Object o) {
            Object victim = o == null ? null : firstEqual(o, iterator());
            boolean removed = super.removeFirstOccurrence(o);
            if (removed) hb.take(victim);
            return removed;
        }

        @Override public boolean removeLastOccurrence(Object o) {
            Object victim = o == null ? null : firstEqual(o, descendingIterator());
            boolean removed = super.removeLastOccurrence(o);
            if (removed) hb.take(victim);
            return removed;
        }

        @Override public void clear() {
            super.clear();
            hb.clear();
        }

        @Override public Object[] toArray() {
            hb.seeAll(this);
            return super.toArray();
        }

        @Override public <T> T[] toArray(T[] a) {
            hb.seeAll(this);
            return super.toArray(a);
        }

        @Override public Iterator<E> iterator() {
            return wrapBackingIterator(super.iterator(), hb);
        }

        @Override public Iterator<E> descendingIterator() {
            return wrapBackingIterator(super.descendingIterator(), hb);
        }

        @Override public boolean removeIf(Predicate<? super E> filter) {
            hb.seeAll(this);
            try {
                return super.removeIf(filter);
            } finally {
                hb.retainPresent(this);
            }
        }

        @Override public boolean removeAll(Collection<?> c) {
            hb.seeAll(this);
            try {
                return super.removeAll(c);
            } finally {
                hb.retainPresent(this);
            }
        }

        @Override public boolean retainAll(Collection<?> c) {
            hb.seeAll(this);
            try {
                return super.retainAll(c);
            } finally {
                hb.retainPresent(this);
            }
        }
    }

    /**
     * PriorityQueue whose insert/remove primitives carry per-element publication. peek() is NOT hooked
     * (DelayQueue peeks internally to decide whether anything is due); wrappers call {@code hb.see} on the
     * element they actually return.
     */
    static final class HbPriorityQueue<E> extends PriorityQueue<E> {
        final ElementHb hb = new ElementHb();

        HbPriorityQueue(int initialCapacity) {
            super(initialCapacity);
        }

        HbPriorityQueue(int initialCapacity, Comparator<? super E> comparator) {
            super(initialCapacity, comparator);
        }

        @Override public boolean offer(E e) {
            boolean added = super.offer(e);
            if (added) hb.put(e);
            return added;
        }

        @Override public E poll() {
            return hb.take(super.poll());
        }

        @Override public boolean remove(Object o) {
            Object victim = o == null ? null : firstEqual(o, iterator());
            boolean removed = super.remove(o);
            if (removed) hb.take(victim);
            return removed;
        }

        @Override public void clear() {
            super.clear();
            hb.clear();
        }

        @Override public Object[] toArray() {
            hb.seeAll(this);
            return super.toArray();
        }

        @Override public <T> T[] toArray(T[] a) {
            hb.seeAll(this);
            return super.toArray(a);
        }

        @Override public Iterator<E> iterator() {
            return wrapBackingIterator(super.iterator(), hb);
        }

        @Override public boolean removeIf(Predicate<? super E> filter) {
            hb.seeAll(this);
            try {
                return super.removeIf(filter);
            } finally {
                hb.retainPresent(this);
            }
        }

        @Override public boolean removeAll(Collection<?> c) {
            hb.seeAll(this);
            try {
                return super.removeAll(c);
            } finally {
                hb.retainPresent(this);
            }
        }

        @Override public boolean retainAll(Collection<?> c) {
            hb.seeAll(this);
            try {
                return super.retainAll(c);
            } finally {
                hb.retainPresent(this);
            }
        }
    }
}
