package dev.rewind.rt;

import java.lang.reflect.Array;
import java.util.AbstractCollection;
import java.util.AbstractQueue;
import java.util.ArrayDeque;
import java.util.Collection;
import java.util.Comparator;
import java.util.Deque;
import java.util.IdentityHashMap;
import java.util.Iterator;
import java.util.Map;
import java.util.NoSuchElementException;
import java.util.Objects;
import java.util.PriorityQueue;
import java.util.concurrent.Future;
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
 * <p>Callers must hold the collection's lock.
 */
final class ElementHb {
    /** Queue whose elements can be traversed for bookkeeping without acquiring HB clocks. */
    interface BookkeepingQueue {
        Object[] snapshotItemsWithoutHb();
    }

    /** Queue supporting future purging without HB acquisition. */
    interface PurgeableQueue extends BookkeepingQueue {
        void purgeCancelledFutures();
    }

    /** Marker for cooperative queues whose nodes carry authoritative per-occurrence HB clocks. */
    interface PerNodeClockQueue extends PurgeableQueue {
    }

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

        boolean dropAt(int index) {
            if (!hasFirst || index < 0) {
                return false;
            }
            if (index == 0) {
                popFront();
                return true;
            }
            int moreIdx = index - 1;
            if (more == null || moreIdx >= more.size()) {
                return false;
            }
            Iterator<long[]> it = more.iterator();
            for (int i = 0; it.hasNext(); i++) {
                it.next();
                if (i == moreIdx) {
                    it.remove();
                    return true;
                }
            }
            return false;
        }

        int size() {
            return hasFirst ? 1 + (more != null ? more.size() : 0) : 0;
        }

        boolean isEmpty() {
            return !hasFirst;
        }
    }

    private Map<Object, Entry> entries = new IdentityHashMap<>();
    private long sessionEpoch = 0L;
    private int totalCount = 0;

    private void syncSession() {
        long cur = RewindScheduler.currentSessionEpoch();
        if (cur != 0L && sessionEpoch != cur) {
            entries.clear();
            totalCount = 0;
            sessionEpoch = cur;
        }
    }

    int size() {
        syncSession();
        return totalCount;
    }

    int count(Object e) {
        if (e == null) {
            return 0;
        }
        syncSession();
        Entry en = entries.get(e);
        return en != null ? en.size() : 0;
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
        totalCount++;
    }

    /** Insert side with a pre-captured session-scoped clock (for blocking queue puts outside lock). */
    void putWithClock(Object e, long clockEpoch, long[] snap) {
        if (e == null) return;
        syncSession();
        long[] effective = (clockEpoch != 0L && clockEpoch == RewindScheduler.currentSessionEpoch()) ? snap : null;
        Entry en = entries.get(e);
        if (en == null) {
            en = new Entry();
            entries.put(e, en);
        }
        en.pushBack(effective);
        totalCount++;
    }

    /** Removal side: acquire the element's oldest copy publication and drop that copy. Returns {@code e}. */
    <T> T take(T e) {
        if (e == null) return null;
        syncSession();
        Entry en = entries.get(e);
        if (en != null) {
            RewindScheduler.mergeHbClock(en.popFront());
            totalCount--;
            if (en.isEmpty()) entries.remove(e);
        }
        return e;
    }

    /** Element left the collection without being handed to the caller (clear, remove): no edge. */
    void drop(Object e) {
        if (e == null) return;
        syncSession();
        Entry en = entries.get(e);
        if (en != null) {
            en.popFront();
            totalCount--;
            if (en.isEmpty()) entries.remove(e);
        }
    }

    /** Drops a specific occurrence index (0-based FIFO slot) for {@code e} without merging HB. */
    void dropAt(Object e, int index) {
        if (e == null) return;
        syncSession();
        Entry en = entries.get(e);
        if (en != null && en.dropAt(index)) {
            totalCount--;
            if (en.isEmpty()) entries.remove(e);
        }
    }

    /** Reconciles stored entries to retain only occurrences still present across {@code sources}. */
    void retainPresent(Iterable<?>... sources) {
        syncSession();
        Map<Object, Entry> kept = new IdentityHashMap<>();
        int keptTotal = 0;
        for (Iterable<?> items : sources) {
            if (items == null) continue;
            if (items instanceof BookkeepingQueue) {
                for (Object e : ((BookkeepingQueue) items).snapshotItemsWithoutHb()) {
                    keptTotal = retainItem(e, kept, keptTotal);
                }
            } else {
                for (Object e : items) {
                    keptTotal = retainItem(e, kept, keptTotal);
                }
            }
        }
        entries = kept;
        totalCount = keptTotal;
    }

    private int retainItem(Object e, Map<Object, Entry> kept, int keptTotal) {
        if (e == null) return keptTotal;
        Entry old = entries.get(e);
        if (old == null || old.isEmpty()) return keptTotal;
        Entry en = kept.get(e);
        if (en == null) {
            en = new Entry();
            kept.put(e, en);
        }
        en.pushBack(old.popFront());
        return keptTotal + 1;
    }

    void clear() {
        entries.clear();
        totalCount = 0;
    }

    static Object firstEqual(Object o, Iterable<?> items) {
        if (o == null || items == null) {
            return null;
        }
        if (items instanceof BookkeepingQueue) {
            for (Object e : ((BookkeepingQueue) items).snapshotItemsWithoutHb()) {
                if (o.equals(e)) {
                    return e;
                }
            }
            return null;
        }
        for (Object e : items) {
            if (o.equals(e)) {
                return e;
            }
        }
        return null;
    }

    /**
     * Per-slot node holding an element reference and its exact submission/insertion HB clock.
     * Each queued copy gets a distinct {@code Node}, giving exact position-scoped HB on peek/poll/remove
     * and stable occurrence identity for snapshot iterators.
     */
    static final class Node<E> {
        final E item;
        private final long clockEpoch;
        private final long[] clock;
        Node<E> prev;
        Node<E> next;
        boolean linked = true;

        Node(E item, long clockEpoch, long[] clock) {
            this.item = item;
            this.clockEpoch = clockEpoch;
            this.clock = clock;
        }

        static <E> Node<E> capture(E item) {
            long epoch = RewindScheduler.currentSessionEpoch();
            long[] clock = epoch != 0L ? RewindScheduler.snapshotAndBumpHbClock() : null;
            return new Node<>(item, epoch, clock);
        }

        void acquire() {
            if (clock != null && clockEpoch != 0L && clockEpoch == RewindScheduler.currentSessionEpoch()) {
                RewindScheduler.mergeHbClock(clock);
            }
        }
    }

    static <E> Iterator<E> snapshotNodeIterator(
            final Object[] nodeSnapshot,
            final Consumer<Node<E>> removeAction) {
        return new Iterator<E>() {
            private int cursor;
            private int lastRet = -1;

            @Override public boolean hasNext() {
                return cursor < nodeSnapshot.length;
            }

            @Override
            @SuppressWarnings("unchecked")
            public E next() {
                if (cursor >= nodeSnapshot.length) {
                    throw new NoSuchElementException();
                }
                lastRet = cursor;
                Node<E> node = (Node<E>) nodeSnapshot[cursor++];
                node.acquire();
                return node.item;
            }

            @Override public void remove() {
                if (lastRet < 0) {
                    throw new IllegalStateException();
                }
                @SuppressWarnings("unchecked")
                Node<E> node = (Node<E>) nodeSnapshot[lastRet];
                removeAction.accept(node);
                lastRet = -1;
            }
        };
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
     * Doubly-linked deque whose slots carry per-occurrence publication clocks in exact deque order.
     */
    static final class HbDeque<E> extends AbstractCollection<E> implements Deque<E>, BookkeepingQueue {
        private Node<E> head;
        private Node<E> tail;
        private int size;

        HbDeque() {
        }

        HbDeque(int ignoredInitialCapacity) {
        }

        private void linkFirst(E e) {
            if (e == null) {
                throw new NullPointerException();
            }
            Node<E> node = Node.capture(e);
            Node<E> f = head;
            node.next = f;
            head = node;
            if (f == null) {
                tail = node;
            } else {
                f.prev = node;
            }
            size++;
        }

        private void linkLast(E e) {
            if (e == null) {
                throw new NullPointerException();
            }
            Node<E> node = Node.capture(e);
            Node<E> l = tail;
            node.prev = l;
            tail = node;
            if (l == null) {
                head = node;
            } else {
                l.next = node;
            }
            size++;
        }

        private void unlink(Node<E> node) {
            Node<E> p = node.prev;
            Node<E> n = node.next;
            if (p == null) {
                head = n;
            } else {
                p.next = n;
                node.prev = null;
            }
            if (n == null) {
                tail = p;
            } else {
                n.prev = p;
                node.next = null;
            }
            node.linked = false;
            size--;
        }

        Object[] snapshotNodes(boolean descending) {
            Object[] snap = new Object[size];
            int i = 0;
            if (!descending) {
                for (Node<E> n = head; n != null; n = n.next) {
                    snap[i++] = n;
                }
            } else {
                for (Node<E> n = tail; n != null; n = n.prev) {
                    snap[i++] = n;
                }
            }
            return snap;
        }

        @Override
        public Object[] snapshotItemsWithoutHb() {
            Object[] snap = new Object[size];
            int i = 0;
            for (Node<E> n = head; n != null; n = n.next) {
                snap[i++] = n.item;
            }
            return snap;
        }

        boolean removeNode(Node<E> node) {
            if (node == null || !node.linked) {
                return false;
            }
            unlink(node);
            return true;
        }

        boolean purgeCancelledFutures() {
            boolean removed = false;
            for (Node<E> n = head; n != null; ) {
                Node<E> next = n.next;
                if (n.item instanceof Future<?> && ((Future<?>) n.item).isCancelled()) {
                    unlink(n);
                    removed = true;
                }
                n = next;
            }
            return removed;
        }

        @Override public void addFirst(E e) {
            linkFirst(e);
        }

        @Override public void addLast(E e) {
            linkLast(e);
        }

        @Override public boolean offerFirst(E e) {
            linkFirst(e);
            return true;
        }

        @Override public boolean offerLast(E e) {
            linkLast(e);
            return true;
        }

        @Override public E removeFirst() {
            E x = pollFirst();
            if (x == null) {
                throw new NoSuchElementException();
            }
            return x;
        }

        @Override public E removeLast() {
            E x = pollLast();
            if (x == null) {
                throw new NoSuchElementException();
            }
            return x;
        }

        @Override public E pollFirst() {
            Node<E> f = head;
            if (f == null) {
                return null;
            }
            unlink(f);
            f.acquire();
            return f.item;
        }

        @Override public E pollLast() {
            Node<E> l = tail;
            if (l == null) {
                return null;
            }
            unlink(l);
            l.acquire();
            return l.item;
        }

        @Override public E getFirst() {
            E x = peekFirst();
            if (x == null) {
                throw new NoSuchElementException();
            }
            return x;
        }

        @Override public E getLast() {
            E x = peekLast();
            if (x == null) {
                throw new NoSuchElementException();
            }
            return x;
        }

        @Override public E peekFirst() {
            Node<E> f = head;
            if (f == null) {
                return null;
            }
            f.acquire();
            return f.item;
        }

        @Override public E peekLast() {
            Node<E> l = tail;
            if (l == null) {
                return null;
            }
            l.acquire();
            return l.item;
        }

        @Override public boolean removeFirstOccurrence(Object o) {
            if (o == null || head == null) {
                return false;
            }
            RewindScheduler.ScopedHb savedClock = RewindScheduler.snapshotHbClockReadOnly();
            boolean matched = false;
            try {
                for (Node<E> n = head; n != null; n = n.next) {
                    RewindScheduler.restoreHbClockReadOnly(savedClock);
                    n.acquire();
                    if (o.equals(n.item)) {
                        unlink(n);
                        matched = true;
                        return true;
                    }
                }
                return false;
            } finally {
                if (!matched) {
                    RewindScheduler.restoreHbClockReadOnly(savedClock);
                }
            }
        }

        @Override public boolean removeLastOccurrence(Object o) {
            if (o == null || tail == null) {
                return false;
            }
            RewindScheduler.ScopedHb savedClock = RewindScheduler.snapshotHbClockReadOnly();
            boolean matched = false;
            try {
                for (Node<E> n = tail; n != null; n = n.prev) {
                    RewindScheduler.restoreHbClockReadOnly(savedClock);
                    n.acquire();
                    if (o.equals(n.item)) {
                        unlink(n);
                        matched = true;
                        return true;
                    }
                }
                return false;
            } finally {
                if (!matched) {
                    RewindScheduler.restoreHbClockReadOnly(savedClock);
                }
            }
        }

        @Override public boolean add(E e) {
            linkLast(e);
            return true;
        }

        @Override public boolean offer(E e) {
            linkLast(e);
            return true;
        }

        @Override public E remove() {
            return removeFirst();
        }

        @Override public E poll() {
            return pollFirst();
        }

        @Override public E element() {
            return getFirst();
        }

        @Override public E peek() {
            return peekFirst();
        }

        @Override public void push(E e) {
            linkFirst(e);
        }

        @Override public E pop() {
            return removeFirst();
        }

        @Override public boolean remove(Object o) {
            return removeFirstOccurrence(o);
        }

        @Override public boolean contains(Object o) {
            if (o == null || head == null) {
                return false;
            }
            RewindScheduler.ScopedHb savedClock = RewindScheduler.snapshotHbClockReadOnly();
            try {
                for (Node<E> n = head; n != null; n = n.next) {
                    RewindScheduler.restoreHbClockReadOnly(savedClock);
                    n.acquire();
                    if (o.equals(n.item)) {
                        return true;
                    }
                }
                return false;
            } finally {
                RewindScheduler.restoreHbClockReadOnly(savedClock);
            }
        }

        @Override public int size() {
            return size;
        }

        @Override public boolean isEmpty() {
            return size == 0;
        }

        @Override public void clear() {
            for (Node<E> n = head; n != null; ) {
                Node<E> next = n.next;
                n.linked = false;
                n.prev = null;
                n.next = null;
                n = next;
            }
            head = null;
            tail = null;
            size = 0;
        }

        @Override public Object[] toArray() {
            Object[] a = new Object[size];
            int i = 0;
            for (Node<E> n = head; n != null; n = n.next) {
                n.acquire();
                a[i++] = n.item;
            }
            return a;
        }

        @Override
        @SuppressWarnings("unchecked")
        public <T> T[] toArray(T[] a) {
            if (a.length < size) {
                a = (T[]) Array.newInstance(a.getClass().getComponentType(), size);
            }
            int i = 0;
            Object[] result = a;
            for (Node<E> n = head; n != null; n = n.next) {
                n.acquire();
                result[i++] = n.item;
            }
            if (a.length > size) {
                a[size] = null;
            }
            return a;
        }

        @Override public String toString() {
            return toStringFromSnapshot(this, toArray());
        }

        @Override public Iterator<E> iterator() {
            return new NodeIterator(false);
        }

        @Override public Iterator<E> descendingIterator() {
            return new NodeIterator(true);
        }

        private final class NodeIterator implements Iterator<E> {
            private final boolean descending;
            private Node<E> next;
            private Node<E> lastRet;

            NodeIterator(boolean descending) {
                this.descending = descending;
                this.next = descending ? tail : head;
            }

            @Override public boolean hasNext() {
                return next != null;
            }

            @Override public E next() {
                if (next == null) {
                    throw new NoSuchElementException();
                }
                lastRet = next;
                next = descending ? next.prev : next.next;
                lastRet.acquire();
                return lastRet.item;
            }

            @Override public void remove() {
                if (lastRet == null) {
                    throw new IllegalStateException();
                }
                if (lastRet.linked) {
                    unlink(lastRet);
                }
                lastRet = null;
            }
        }

        @Override public boolean removeIf(Predicate<? super E> filter) {
            Objects.requireNonNull(filter);
            boolean removed = false;
            for (Node<E> n = head; n != null; ) {
                Node<E> next = n.next;
                n.acquire();
                if (filter.test(n.item)) {
                    unlink(n);
                    removed = true;
                }
                n = next;
            }
            return removed;
        }

        @Override public boolean removeAll(Collection<?> c) {
            Objects.requireNonNull(c);
            boolean modified = false;
            for (Node<E> n = head; n != null; ) {
                Node<E> next = n.next;
                n.acquire();
                if (c.contains(n.item)) {
                    unlink(n);
                    modified = true;
                }
                n = next;
            }
            return modified;
        }

        @Override public boolean retainAll(Collection<?> c) {
            Objects.requireNonNull(c);
            boolean modified = false;
            for (Node<E> n = head; n != null; ) {
                Node<E> next = n.next;
                n.acquire();
                if (!c.contains(n.item)) {
                    unlink(n);
                    modified = true;
                }
                n = next;
            }
            return modified;
        }
    }

    /**
     * PriorityQueue whose slots carry per-occurrence publication clocks. {@link #peek()} is NOT hooked
     * (used only for internal identity/emptiness checks); callers use {@link #peekAndSee()} before
     * returning an element to user code or invoking {@code Delayed.getDelay(...)}, acquiring ONLY that
     * exact heap-root slot's clock.
     */
    static final class HbPriorityQueue<E> extends AbstractQueue<E> implements BookkeepingQueue {
        private final PriorityQueue<Node<E>> pq;

        HbPriorityQueue(int initialCapacity) {
            this(initialCapacity, null);
        }

        HbPriorityQueue(int initialCapacity, final Comparator<? super E> comparator) {
            this.pq = new PriorityQueue<>(initialCapacity, new Comparator<Node<E>>() {
                @Override
                @SuppressWarnings("unchecked")
                public int compare(Node<E> a, Node<E> b) {
                    RewindScheduler.ScopedHb savedClock = RewindScheduler.snapshotHbClockReadOnly();
                    try {
                        a.acquire();
                        b.acquire();
                        if (comparator != null) {
                            return comparator.compare(a.item, b.item);
                        }
                        return ((Comparable<? super E>) a.item).compareTo(b.item);
                    } finally {
                        RewindScheduler.restoreHbClockReadOnly(savedClock);
                    }
                }
            });
        }

        @Override public boolean offer(E e) {
            if (e == null) {
                throw new NullPointerException();
            }
            return pq.offer(Node.capture(e));
        }

        @Override public E poll() {
            Node<E> n = pq.poll();
            if (n == null) {
                return null;
            }
            n.linked = false;
            n.acquire();
            return n.item;
        }

        @Override public E peek() {
            Node<E> n = pq.peek();
            return n != null ? n.item : null;
        }

        E peekAndSee() {
            Node<E> n = pq.peek();
            if (n == null) {
                return null;
            }
            n.acquire();
            return n.item;
        }

        Object[] snapshotNodes() {
            return pq.toArray();
        }

        @Override
        public Object[] snapshotItemsWithoutHb() {
            Object[] raw = pq.toArray();
            Object[] out = new Object[raw.length];
            for (int i = 0; i < raw.length; i++) {
                @SuppressWarnings("unchecked")
                Node<E> n = (Node<E>) raw[i];
                out[i] = n.item;
            }
            return out;
        }

        boolean removeNode(Node<E> node) {
            if (node == null || !node.linked) {
                return false;
            }
            for (Iterator<Node<E>> it = pq.iterator(); it.hasNext(); ) {
                if (it.next() == node) {
                    it.remove();
                    node.linked = false;
                    return true;
                }
            }
            node.linked = false;
            return false;
        }

        void purgeCancelledFutures() {
            for (Iterator<Node<E>> it = pq.iterator(); it.hasNext(); ) {
                Node<E> n = it.next();
                if (n.item instanceof Future<?> && ((Future<?>) n.item).isCancelled()) {
                    it.remove();
                    n.linked = false;
                }
            }
        }

        @Override public int size() {
            return pq.size();
        }

        @Override public boolean isEmpty() {
            return pq.isEmpty();
        }

        @Override public boolean contains(Object o) {
            if (o == null || pq.isEmpty()) {
                return false;
            }
            RewindScheduler.ScopedHb savedClock = RewindScheduler.snapshotHbClockReadOnly();
            try {
                for (Node<E> n : pq) {
                    RewindScheduler.restoreHbClockReadOnly(savedClock);
                    n.acquire();
                    if (o.equals(n.item)) {
                        return true;
                    }
                }
                return false;
            } finally {
                RewindScheduler.restoreHbClockReadOnly(savedClock);
            }
        }

        @Override public boolean remove(Object o) {
            if (o == null || pq.isEmpty()) {
                return false;
            }
            RewindScheduler.ScopedHb savedClock = RewindScheduler.snapshotHbClockReadOnly();
            Node<E> matchedNode = null;
            try {
                for (Iterator<Node<E>> it = pq.iterator(); it.hasNext(); ) {
                    Node<E> n = it.next();
                    RewindScheduler.restoreHbClockReadOnly(savedClock);
                    n.acquire();
                    if (o.equals(n.item)) {
                        matchedNode = n;
                        it.remove();
                        n.linked = false;
                        return true;
                    }
                }
                return false;
            } finally {
                RewindScheduler.restoreHbClockReadOnly(savedClock);
                if (matchedNode != null) {
                    matchedNode.acquire();
                }
            }
        }

        @Override public void clear() {
            for (Node<E> n : pq) {
                n.linked = false;
            }
            pq.clear();
        }

        @Override public Object[] toArray() {
            Object[] raw = pq.toArray();
            Object[] out = new Object[raw.length];
            for (int i = 0; i < raw.length; i++) {
                @SuppressWarnings("unchecked")
                Node<E> n = (Node<E>) raw[i];
                n.acquire();
                out[i] = n.item;
            }
            return out;
        }

        @Override
        @SuppressWarnings("unchecked")
        public <T> T[] toArray(T[] a) {
            Object[] raw = pq.toArray();
            if (a.length < raw.length) {
                a = (T[]) Array.newInstance(a.getClass().getComponentType(), raw.length);
            }
            Object[] result = a;
            for (int i = 0; i < raw.length; i++) {
                Node<E> n = (Node<E>) raw[i];
                n.acquire();
                result[i] = n.item;
            }
            if (a.length > raw.length) {
                a[raw.length] = null;
            }
            return a;
        }

        @Override public String toString() {
            return toStringFromSnapshot(this, toArray());
        }

        @Override public Iterator<E> iterator() {
            final Iterator<Node<E>> it = pq.iterator();
            return new Iterator<E>() {
                private Node<E> lastRet;

                @Override public boolean hasNext() {
                    return it.hasNext();
                }

                @Override public E next() {
                    lastRet = it.next();
                    lastRet.acquire();
                    return lastRet.item;
                }

                @Override public void remove() {
                    if (lastRet == null) {
                        throw new IllegalStateException();
                    }
                    it.remove();
                    lastRet.linked = false;
                    lastRet = null;
                }
            };
        }

        @Override public boolean removeIf(Predicate<? super E> filter) {
            Objects.requireNonNull(filter);
            boolean removed = false;
            for (Iterator<Node<E>> it = pq.iterator(); it.hasNext(); ) {
                Node<E> n = it.next();
                n.acquire();
                if (filter.test(n.item)) {
                    it.remove();
                    n.linked = false;
                    removed = true;
                }
            }
            return removed;
        }

        @Override public boolean removeAll(Collection<?> c) {
            Objects.requireNonNull(c);
            boolean modified = false;
            for (Iterator<Node<E>> it = pq.iterator(); it.hasNext(); ) {
                Node<E> n = it.next();
                n.acquire();
                if (c.contains(n.item)) {
                    it.remove();
                    n.linked = false;
                    modified = true;
                }
            }
            return modified;
        }

        @Override public boolean retainAll(Collection<?> c) {
            Objects.requireNonNull(c);
            boolean modified = false;
            for (Iterator<Node<E>> it = pq.iterator(); it.hasNext(); ) {
                Node<E> n = it.next();
                n.acquire();
                if (!c.contains(n.item)) {
                    it.remove();
                    n.linked = false;
                    modified = true;
                }
            }
            return modified;
        }
    }
}
