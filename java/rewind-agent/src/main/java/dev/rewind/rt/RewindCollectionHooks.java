package dev.rewind.rt;

import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.io.PrintStream;
import java.io.PrintWriter;
import java.io.Reader;
import java.io.Writer;
import java.lang.ref.ReferenceQueue;
import java.lang.ref.WeakReference;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.util.Collection;
import java.util.Comparator;
import java.util.Deque;
import java.util.Dictionary;
import java.util.Enumeration;
import java.util.HashMap;
import java.util.Hashtable;
import java.util.Iterator;
import java.util.List;
import java.util.ListIterator;
import java.util.Map;
import java.util.NavigableMap;
import java.util.NavigableSet;
import java.util.Objects;
import java.util.Properties;
import java.util.Queue;
import java.util.Set;
import java.util.SortedMap;
import java.util.SortedSet;
import java.util.Spliterator;
import java.util.Stack;
import java.util.Vector;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.CopyOnWriteArraySet;
import java.util.function.BiConsumer;
import java.util.function.BiFunction;
import java.util.function.Consumer;
import java.util.function.DoubleBinaryOperator;
import java.util.function.Function;
import java.util.function.IntBinaryOperator;
import java.util.function.IntFunction;
import java.util.function.LongBinaryOperator;
import java.util.function.Predicate;
import java.util.function.ToDoubleBiFunction;
import java.util.function.ToDoubleFunction;
import java.util.function.ToIntBiFunction;
import java.util.function.ToIntFunction;
import java.util.function.ToLongBiFunction;
import java.util.function.ToLongFunction;
import java.util.function.UnaryOperator;
import java.util.stream.Stream;

/**
 * Bootstrap-loaded shadow-locking and deterministic bulk-op hooks for JDK synchronized
 * collections/maps/StringBuffer, {@code Collections.synchronized*}, {@code ConcurrentHashMap},
 * and {@code CopyOnWriteArrayList}/{@code CopyOnWriteArraySet}.
 * Zero dependencies outside {@code java.base}.
 */
public final class RewindCollectionHooks {

    private RewindCollectionHooks() {
    }

    enum ShadowKind {
        NONE,
        SYNCHRONIZED_SELF,
        SHADOW_CHM
    }

    private enum LockMode {
        SYNC_SELF_ONLY,
        ALWAYS_SHADOW,
        CONDITIONAL_CHM_MUTATE
    }

    private static final ClassValue<ShadowKind> SHADOW_KIND = new ClassValue<ShadowKind>() {
        @Override
        protected ShadowKind computeValue(Class<?> type) {
            if (Vector.class.isAssignableFrom(type)
                    || Hashtable.class.isAssignableFrom(type)
                    || type == StringBuffer.class
                    || type.getName().startsWith("java.util.Collections$Synchronized")) {
                return ShadowKind.SYNCHRONIZED_SELF;
            }
            if (ConcurrentHashMap.class.isAssignableFrom(type)
                    || CopyOnWriteArrayList.class.isAssignableFrom(type)
                    || CopyOnWriteArraySet.class.isAssignableFrom(type)) {
                return ShadowKind.SHADOW_CHM;
            }
            return ShadowKind.NONE;
        }
    };

    private static final class WeakIdentityKey extends WeakReference<Object> {
        private final int hash;

        WeakIdentityKey(Object referent, ReferenceQueue<Object> queue) {
            super(referent, queue);
            this.hash = System.identityHashCode(referent);
        }

        @Override
        public int hashCode() {
            return hash;
        }

        @Override
        public boolean equals(Object other) {
            if (this == other) return true;
            if (!(other instanceof WeakIdentityKey)) return false;
            Object a = this.get();
            Object b = ((WeakIdentityKey) other).get();
            return a != null && a == b;
        }
    }

    private static final Object ALIAS_LOCK = new Object();
    private static final ReferenceQueue<Object> ALIAS_QUEUE = new ReferenceQueue<>();
    private static final Map<WeakIdentityKey, WeakReference<Object>> SHADOW_MUTEX_ALIASES = new HashMap<>();

    private static final Method COLLECTION_TO_ARRAY_INT_FN =
            RewindHooks.resolveMethod(Collection.class, "toArray", IntFunction.class);

    private static void expungeAliasesLocked() {
        WeakIdentityKey ref;
        while ((ref = (WeakIdentityKey) ALIAS_QUEUE.poll()) != null) {
            SHADOW_MUTEX_ALIASES.remove(ref);
        }
    }

    static void clearSession() {
        synchronized (ALIAS_LOCK) {
            SHADOW_MUTEX_ALIASES.clear();
            expungeAliasesLocked();
        }
    }

    private static Object resolveMutexLocked(Object obj) {
        expungeAliasesLocked();
        WeakReference<Object> ref = SHADOW_MUTEX_ALIASES.get(new WeakIdentityKey(obj, null));
        if (ref != null) {
            Object root = ref.get();
            if (root != null) {
                return root;
            }
        }
        return obj;
    }

    private static Object resolveMutex(Object obj) {
        synchronized (ALIAS_LOCK) {
            return resolveMutexLocked(obj);
        }
    }

    private static void registerAlias(Object view, Object parentTarget) {
        if (view == null || parentTarget == null || view == parentTarget) {
            return;
        }
        if (SHADOW_KIND.get(parentTarget.getClass()) != ShadowKind.SYNCHRONIZED_SELF) {
            return;
        }
        synchronized (ALIAS_LOCK) {
            Object root = resolveMutexLocked(parentTarget);
            SHADOW_MUTEX_ALIASES.put(new WeakIdentityKey(view, ALIAS_QUEUE), new WeakReference<>(root));
        }
    }

    private static Object acquireShadow(Object target, LockMode mode, String sourceFile, int line) {
        if (target == null || !RewindScheduler.isActive() || RewindHooks.isMockitoMock(target)) {
            return null;
        }
        ShadowKind kind = SHADOW_KIND.get(target.getClass());
        if (kind == ShadowKind.NONE) {
            return null;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) {
            return null;
        }
        String loc = RewindLoc.fileLoc(sourceFile, line);
        if (kind == ShadowKind.SYNCHRONIZED_SELF) {
            Object lockObj = resolveMutex(target);
            return sched.shadowCollectionMonitorEnter(lockObj, loc) ? lockObj : null;
        }
        if (mode == LockMode.SYNC_SELF_ONLY) {
            return null;
        }
        if (mode == LockMode.CONDITIONAL_CHM_MUTATE && target instanceof ConcurrentHashMap) {
            if (!sched.isShadowMonitorHeld(target)) {
                return null;
            }
        }
        return sched.shadowMonitorEnter(target, loc) ? target : null;
    }

    private static void releaseShadow(Object target, Object lockToken, String sourceFile, int line) {
        if (lockToken == null) {
            return;
        }
        RewindScheduler sched = RewindScheduler.current();
        if (sched == null) {
            return;
        }
        String loc = RewindLoc.fileLoc(sourceFile, line);
        if (SHADOW_KIND.get(target.getClass()) == ShadowKind.SYNCHRONIZED_SELF) {
            sched.shadowCollectionMonitorExit(lockToken, loc);
        } else {
            sched.shadowMonitorExit(lockToken, loc);
        }
    }

    private static long chmThreshold(long threshold) {
        return RewindScheduler.isActive() ? Long.MAX_VALUE : threshold;
    }

    // ---- Object.toString on collections/maps/StringBuffer ----

    public static String objectToString(Object target, String sourceFile, int line) {
        Object lockToken = acquireShadow(target, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return target.toString();
        } finally {
            releaseShadow(target, lockToken, sourceFile, line);
        }
    }

    // ---- Iterable ----

    public static <T> Iterator<T> iterableIterator(Iterable<T> iterable, String sourceFile, int line) {
        if (iterable == null) {
            throw new NullPointerException();
        }
        if (iterable instanceof java.util.ServiceLoader<?>) {
            return RewindHooks.serviceLoaderIterator((java.util.ServiceLoader<T>) iterable);
        }
        Object lockToken = acquireShadow(iterable, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return RewindHooks.iterableIterator(iterable);
        } finally {
            releaseShadow(iterable, lockToken, sourceFile, line);
        }
    }

    public static <T> void iterableForEach(
            Iterable<T> iterable, Consumer<? super T> action, String sourceFile, int line) {
        if (iterable == null) {
            throw new NullPointerException();
        }
        Object lockToken = acquireShadow(iterable, LockMode.ALWAYS_SHADOW, sourceFile, line);
        try {
            iterable.forEach(action);
        } finally {
            releaseShadow(iterable, lockToken, sourceFile, line);
        }
    }

    public static <T> Spliterator<T> iterableSpliterator(
            Iterable<T> iterable, String sourceFile, int line) {
        if (iterable == null) {
            throw new NullPointerException();
        }
        Object lockToken = acquireShadow(iterable, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return iterable.spliterator();
        } finally {
            releaseShadow(iterable, lockToken, sourceFile, line);
        }
    }

    @SuppressWarnings("unchecked")
    public static Iterator<?> iterableIteratorObj(Object target, String sourceFile, int line) {
        if (target == null) {
            throw new NullPointerException();
        }
        return iterableIterator((Iterable<Object>) target, sourceFile, line);
    }

    @SuppressWarnings({"unchecked", "rawtypes"})
    public static void iterableForEachObj(
            Object target, Consumer action, String sourceFile, int line) {
        if (target == null) {
            throw new NullPointerException();
        }
        iterableForEach((Iterable) target, action, sourceFile, line);
    }

    @SuppressWarnings("unchecked")
    public static Spliterator<?> iterableSpliteratorObj(Object target, String sourceFile, int line) {
        if (target == null) {
            throw new NullPointerException();
        }
        return iterableSpliterator((Iterable<Object>) target, sourceFile, line);
    }

    // ---- Collection ----

    public static int collectionSize(Collection<?> col, String sourceFile, int line) {
        Object lockToken = acquireShadow(col, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return col.size();
        } finally {
            releaseShadow(col, lockToken, sourceFile, line);
        }
    }

    public static boolean collectionIsEmpty(Collection<?> col, String sourceFile, int line) {
        Object lockToken = acquireShadow(col, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return col.isEmpty();
        } finally {
            releaseShadow(col, lockToken, sourceFile, line);
        }
    }

    public static boolean collectionContains(Collection<?> col, Object o, String sourceFile, int line) {
        Object lockToken = acquireShadow(col, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return col.contains(o);
        } finally {
            releaseShadow(col, lockToken, sourceFile, line);
        }
    }

    public static Object[] collectionToArray(Collection<?> col, String sourceFile, int line) {
        Object lockToken = acquireShadow(col, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return RewindHooks.collectionToArray(col);
        } finally {
            releaseShadow(col, lockToken, sourceFile, line);
        }
    }

    public static <T> T[] collectionToArray(Collection<?> col, T[] a, String sourceFile, int line) {
        Object lockToken = acquireShadow(col, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return RewindHooks.collectionToArray(col, a);
        } finally {
            releaseShadow(col, lockToken, sourceFile, line);
        }
    }

    @SuppressWarnings("unchecked")
    public static <T> T[] collectionToArray(
            Collection<?> col, IntFunction<T[]> generator, String sourceFile, int line) {
        Object lockToken = acquireShadow(col, LockMode.ALWAYS_SHADOW, sourceFile, line);
        try {
            if (COLLECTION_TO_ARRAY_INT_FN != null) {
                try {
                    return (T[]) COLLECTION_TO_ARRAY_INT_FN.invoke(col, generator);
                } catch (IllegalAccessException e) {
                    throw new IllegalStateException(e);
                } catch (InvocationTargetException e) {
                    Throwable cause = e.getCause();
                    if (cause instanceof RuntimeException) throw (RuntimeException) cause;
                    if (cause instanceof Error) throw (Error) cause;
                    throw new RuntimeException(cause);
                }
            }
            Objects.requireNonNull(generator);
            Object[] raw = RewindHooks.collectionToArray(col);
            T[] dst = generator.apply(raw.length);
            System.arraycopy(raw, 0, dst, 0, raw.length);
            return dst;
        } finally {
            releaseShadow(col, lockToken, sourceFile, line);
        }
    }

    public static <E> boolean collectionAdd(Collection<E> col, E e, String sourceFile, int line) {
        Object lockToken = acquireShadow(col, LockMode.CONDITIONAL_CHM_MUTATE, sourceFile, line);
        try {
            return col.add(e);
        } finally {
            releaseShadow(col, lockToken, sourceFile, line);
        }
    }

    public static boolean collectionRemove(Collection<?> col, Object o, String sourceFile, int line) {
        Object lockToken = acquireShadow(col, LockMode.CONDITIONAL_CHM_MUTATE, sourceFile, line);
        try {
            return col.remove(o);
        } finally {
            releaseShadow(col, lockToken, sourceFile, line);
        }
    }

    public static boolean collectionContainsAll(
            Collection<?> col, Collection<?> c, String sourceFile, int line) {
        Object lockToken = acquireShadow(col, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return col.containsAll(c);
        } finally {
            releaseShadow(col, lockToken, sourceFile, line);
        }
    }

    public static <E> boolean collectionAddAll(
            Collection<E> col, Collection<? extends E> c, String sourceFile, int line) {
        Object lockToken = acquireShadow(col, LockMode.CONDITIONAL_CHM_MUTATE, sourceFile, line);
        try {
            return col.addAll(c);
        } finally {
            releaseShadow(col, lockToken, sourceFile, line);
        }
    }

    public static boolean collectionRemoveAll(
            Collection<?> col, Collection<?> c, String sourceFile, int line) {
        Object lockToken = acquireShadow(col, LockMode.CONDITIONAL_CHM_MUTATE, sourceFile, line);
        try {
            return col.removeAll(c);
        } finally {
            releaseShadow(col, lockToken, sourceFile, line);
        }
    }

    public static boolean collectionRetainAll(
            Collection<?> col, Collection<?> c, String sourceFile, int line) {
        Object lockToken = acquireShadow(col, LockMode.CONDITIONAL_CHM_MUTATE, sourceFile, line);
        try {
            return col.retainAll(c);
        } finally {
            releaseShadow(col, lockToken, sourceFile, line);
        }
    }

    public static <E> boolean collectionRemoveIf(
            Collection<E> col, Predicate<? super E> filter, String sourceFile, int line) {
        Object lockToken = acquireShadow(col, LockMode.ALWAYS_SHADOW, sourceFile, line);
        try {
            return col.removeIf(filter);
        } finally {
            releaseShadow(col, lockToken, sourceFile, line);
        }
    }

    public static void collectionClear(Collection<?> col, String sourceFile, int line) {
        Object lockToken = acquireShadow(col, LockMode.CONDITIONAL_CHM_MUTATE, sourceFile, line);
        try {
            col.clear();
        } finally {
            releaseShadow(col, lockToken, sourceFile, line);
        }
    }

    public static boolean collectionEquals(Collection<?> col, Object o, String sourceFile, int line) {
        Object lockToken = acquireShadow(col, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return col.equals(o);
        } finally {
            releaseShadow(col, lockToken, sourceFile, line);
        }
    }

    public static int collectionHashCode(Collection<?> col, String sourceFile, int line) {
        Object lockToken = acquireShadow(col, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return col.hashCode();
        } finally {
            releaseShadow(col, lockToken, sourceFile, line);
        }
    }

    public static <T> Stream<T> collectionStream(Collection<T> col, String sourceFile, int line) {
        Object lockToken = acquireShadow(col, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return RewindHooks.collectionStream(col);
        } finally {
            releaseShadow(col, lockToken, sourceFile, line);
        }
    }

    public static <T> Stream<T> collectionParallelStream(Collection<T> col, String sourceFile, int line) {
        Object lockToken = acquireShadow(col, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return RewindHooks.collectionParallelStream(col);
        } finally {
            releaseShadow(col, lockToken, sourceFile, line);
        }
    }

    // ---- List ----

    public static <E> boolean listAddAll(
            List<E> list, int index, Collection<? extends E> c, String sourceFile, int line) {
        Object lockToken = acquireShadow(list, LockMode.CONDITIONAL_CHM_MUTATE, sourceFile, line);
        try {
            return list.addAll(index, c);
        } finally {
            releaseShadow(list, lockToken, sourceFile, line);
        }
    }

    public static <E> void listReplaceAll(
            List<E> list, UnaryOperator<E> operator, String sourceFile, int line) {
        Object lockToken = acquireShadow(list, LockMode.ALWAYS_SHADOW, sourceFile, line);
        try {
            list.replaceAll(operator);
        } finally {
            releaseShadow(list, lockToken, sourceFile, line);
        }
    }

    public static <E> void listSort(
            List<E> list, Comparator<? super E> c, String sourceFile, int line) {
        Object lockToken = acquireShadow(list, LockMode.ALWAYS_SHADOW, sourceFile, line);
        try {
            list.sort(c);
        } finally {
            releaseShadow(list, lockToken, sourceFile, line);
        }
    }

    public static <E> E listGet(List<E> list, int index, String sourceFile, int line) {
        Object lockToken = acquireShadow(list, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return list.get(index);
        } finally {
            releaseShadow(list, lockToken, sourceFile, line);
        }
    }

    public static <E> E listSet(List<E> list, int index, E element, String sourceFile, int line) {
        Object lockToken = acquireShadow(list, LockMode.CONDITIONAL_CHM_MUTATE, sourceFile, line);
        try {
            return list.set(index, element);
        } finally {
            releaseShadow(list, lockToken, sourceFile, line);
        }
    }

    public static <E> void listAdd(List<E> list, int index, E element, String sourceFile, int line) {
        Object lockToken = acquireShadow(list, LockMode.CONDITIONAL_CHM_MUTATE, sourceFile, line);
        try {
            list.add(index, element);
        } finally {
            releaseShadow(list, lockToken, sourceFile, line);
        }
    }

    public static <E> E listRemove(List<E> list, int index, String sourceFile, int line) {
        Object lockToken = acquireShadow(list, LockMode.CONDITIONAL_CHM_MUTATE, sourceFile, line);
        try {
            return list.remove(index);
        } finally {
            releaseShadow(list, lockToken, sourceFile, line);
        }
    }

    public static int listIndexOf(List<?> list, Object o, String sourceFile, int line) {
        Object lockToken = acquireShadow(list, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return list.indexOf(o);
        } finally {
            releaseShadow(list, lockToken, sourceFile, line);
        }
    }

    public static int listLastIndexOf(List<?> list, Object o, String sourceFile, int line) {
        Object lockToken = acquireShadow(list, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return list.lastIndexOf(o);
        } finally {
            releaseShadow(list, lockToken, sourceFile, line);
        }
    }

    public static <E> ListIterator<E> listListIterator(List<E> list, String sourceFile, int line) {
        Object lockToken = acquireShadow(list, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return list.listIterator();
        } finally {
            releaseShadow(list, lockToken, sourceFile, line);
        }
    }

    public static <E> ListIterator<E> listListIterator(
            List<E> list, int index, String sourceFile, int line) {
        Object lockToken = acquireShadow(list, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return list.listIterator(index);
        } finally {
            releaseShadow(list, lockToken, sourceFile, line);
        }
    }

    public static <E> List<E> listSubList(
            List<E> list, int fromIndex, int toIndex, String sourceFile, int line) {
        Object lockToken = acquireShadow(list, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            List<E> sub = list.subList(fromIndex, toIndex);
            registerAlias(sub, list);
            return sub;
        } finally {
            releaseShadow(list, lockToken, sourceFile, line);
        }
    }

    // ---- SortedSet & NavigableSet ----

    public static <E> Comparator<? super E> sortedSetComparator(
            SortedSet<E> set, String sourceFile, int line) {
        Object lockToken = acquireShadow(set, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return set.comparator();
        } finally {
            releaseShadow(set, lockToken, sourceFile, line);
        }
    }

    public static <E> SortedSet<E> sortedSetSubSet(
            SortedSet<E> set, E fromElement, E toElement, String sourceFile, int line) {
        Object lockToken = acquireShadow(set, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            SortedSet<E> sub = set.subSet(fromElement, toElement);
            registerAlias(sub, set);
            return sub;
        } finally {
            releaseShadow(set, lockToken, sourceFile, line);
        }
    }

    public static <E> SortedSet<E> sortedSetHeadSet(
            SortedSet<E> set, E toElement, String sourceFile, int line) {
        Object lockToken = acquireShadow(set, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            SortedSet<E> sub = set.headSet(toElement);
            registerAlias(sub, set);
            return sub;
        } finally {
            releaseShadow(set, lockToken, sourceFile, line);
        }
    }

    public static <E> SortedSet<E> sortedSetTailSet(
            SortedSet<E> set, E fromElement, String sourceFile, int line) {
        Object lockToken = acquireShadow(set, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            SortedSet<E> sub = set.tailSet(fromElement);
            registerAlias(sub, set);
            return sub;
        } finally {
            releaseShadow(set, lockToken, sourceFile, line);
        }
    }

    public static <E> E sortedSetFirst(SortedSet<E> set, String sourceFile, int line) {
        Object lockToken = acquireShadow(set, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return set.first();
        } finally {
            releaseShadow(set, lockToken, sourceFile, line);
        }
    }

    public static <E> E sortedSetLast(SortedSet<E> set, String sourceFile, int line) {
        Object lockToken = acquireShadow(set, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return set.last();
        } finally {
            releaseShadow(set, lockToken, sourceFile, line);
        }
    }

    public static <E> E navigableSetLower(NavigableSet<E> set, E e, String sourceFile, int line) {
        Object lockToken = acquireShadow(set, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return set.lower(e);
        } finally {
            releaseShadow(set, lockToken, sourceFile, line);
        }
    }

    public static <E> E navigableSetFloor(NavigableSet<E> set, E e, String sourceFile, int line) {
        Object lockToken = acquireShadow(set, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return set.floor(e);
        } finally {
            releaseShadow(set, lockToken, sourceFile, line);
        }
    }

    public static <E> E navigableSetCeiling(NavigableSet<E> set, E e, String sourceFile, int line) {
        Object lockToken = acquireShadow(set, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return set.ceiling(e);
        } finally {
            releaseShadow(set, lockToken, sourceFile, line);
        }
    }

    public static <E> E navigableSetHigher(NavigableSet<E> set, E e, String sourceFile, int line) {
        Object lockToken = acquireShadow(set, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return set.higher(e);
        } finally {
            releaseShadow(set, lockToken, sourceFile, line);
        }
    }

    public static <E> E navigableSetPollFirst(NavigableSet<E> set, String sourceFile, int line) {
        Object lockToken = acquireShadow(set, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return set.pollFirst();
        } finally {
            releaseShadow(set, lockToken, sourceFile, line);
        }
    }

    public static <E> E navigableSetPollLast(NavigableSet<E> set, String sourceFile, int line) {
        Object lockToken = acquireShadow(set, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return set.pollLast();
        } finally {
            releaseShadow(set, lockToken, sourceFile, line);
        }
    }

    public static <E> NavigableSet<E> navigableSetDescendingSet(
            NavigableSet<E> set, String sourceFile, int line) {
        Object lockToken = acquireShadow(set, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            NavigableSet<E> sub = set.descendingSet();
            registerAlias(sub, set);
            return sub;
        } finally {
            releaseShadow(set, lockToken, sourceFile, line);
        }
    }

    public static <E> Iterator<E> navigableSetDescendingIterator(
            NavigableSet<E> set, String sourceFile, int line) {
        Object lockToken = acquireShadow(set, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return set.descendingIterator();
        } finally {
            releaseShadow(set, lockToken, sourceFile, line);
        }
    }

    public static <E> NavigableSet<E> navigableSetSubSet(
            NavigableSet<E> set, E fromElement, boolean fromInclusive,
            E toElement, boolean toInclusive, String sourceFile, int line) {
        Object lockToken = acquireShadow(set, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            NavigableSet<E> sub = set.subSet(fromElement, fromInclusive, toElement, toInclusive);
            registerAlias(sub, set);
            return sub;
        } finally {
            releaseShadow(set, lockToken, sourceFile, line);
        }
    }

    public static <E> NavigableSet<E> navigableSetHeadSet(
            NavigableSet<E> set, E toElement, boolean inclusive, String sourceFile, int line) {
        Object lockToken = acquireShadow(set, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            NavigableSet<E> sub = set.headSet(toElement, inclusive);
            registerAlias(sub, set);
            return sub;
        } finally {
            releaseShadow(set, lockToken, sourceFile, line);
        }
    }

    public static <E> NavigableSet<E> navigableSetTailSet(
            NavigableSet<E> set, E fromElement, boolean inclusive, String sourceFile, int line) {
        Object lockToken = acquireShadow(set, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            NavigableSet<E> sub = set.tailSet(fromElement, inclusive);
            registerAlias(sub, set);
            return sub;
        } finally {
            releaseShadow(set, lockToken, sourceFile, line);
        }
    }

    // ---- Queue & Deque ----

    public static <E> boolean queueOffer(Queue<E> q, E e, String sourceFile, int line) {
        Object lockToken = acquireShadow(q, LockMode.CONDITIONAL_CHM_MUTATE, sourceFile, line);
        try {
            return q.offer(e);
        } finally {
            releaseShadow(q, lockToken, sourceFile, line);
        }
    }

    public static <E> E queueRemove(Queue<E> q, String sourceFile, int line) {
        Object lockToken = acquireShadow(q, LockMode.CONDITIONAL_CHM_MUTATE, sourceFile, line);
        try {
            return q.remove();
        } finally {
            releaseShadow(q, lockToken, sourceFile, line);
        }
    }

    public static <E> E queuePoll(Queue<E> q, String sourceFile, int line) {
        Object lockToken = acquireShadow(q, LockMode.CONDITIONAL_CHM_MUTATE, sourceFile, line);
        try {
            return q.poll();
        } finally {
            releaseShadow(q, lockToken, sourceFile, line);
        }
    }

    public static <E> E queueElement(Queue<E> q, String sourceFile, int line) {
        Object lockToken = acquireShadow(q, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return q.element();
        } finally {
            releaseShadow(q, lockToken, sourceFile, line);
        }
    }

    public static <E> E queuePeek(Queue<E> q, String sourceFile, int line) {
        Object lockToken = acquireShadow(q, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return q.peek();
        } finally {
            releaseShadow(q, lockToken, sourceFile, line);
        }
    }

    public static <E> void dequeAddFirst(Deque<E> d, E e, String sourceFile, int line) {
        Object lockToken = acquireShadow(d, LockMode.CONDITIONAL_CHM_MUTATE, sourceFile, line);
        try {
            d.addFirst(e);
        } finally {
            releaseShadow(d, lockToken, sourceFile, line);
        }
    }

    public static <E> void dequeAddLast(Deque<E> d, E e, String sourceFile, int line) {
        Object lockToken = acquireShadow(d, LockMode.CONDITIONAL_CHM_MUTATE, sourceFile, line);
        try {
            d.addLast(e);
        } finally {
            releaseShadow(d, lockToken, sourceFile, line);
        }
    }

    public static <E> boolean dequeOfferFirst(Deque<E> d, E e, String sourceFile, int line) {
        Object lockToken = acquireShadow(d, LockMode.CONDITIONAL_CHM_MUTATE, sourceFile, line);
        try {
            return d.offerFirst(e);
        } finally {
            releaseShadow(d, lockToken, sourceFile, line);
        }
    }

    public static <E> boolean dequeOfferLast(Deque<E> d, E e, String sourceFile, int line) {
        Object lockToken = acquireShadow(d, LockMode.CONDITIONAL_CHM_MUTATE, sourceFile, line);
        try {
            return d.offerLast(e);
        } finally {
            releaseShadow(d, lockToken, sourceFile, line);
        }
    }

    public static <E> E dequeRemoveFirst(Deque<E> d, String sourceFile, int line) {
        Object lockToken = acquireShadow(d, LockMode.CONDITIONAL_CHM_MUTATE, sourceFile, line);
        try {
            return d.removeFirst();
        } finally {
            releaseShadow(d, lockToken, sourceFile, line);
        }
    }

    public static <E> E dequeRemoveLast(Deque<E> d, String sourceFile, int line) {
        Object lockToken = acquireShadow(d, LockMode.CONDITIONAL_CHM_MUTATE, sourceFile, line);
        try {
            return d.removeLast();
        } finally {
            releaseShadow(d, lockToken, sourceFile, line);
        }
    }

    public static <E> E dequePollFirst(Deque<E> d, String sourceFile, int line) {
        Object lockToken = acquireShadow(d, LockMode.CONDITIONAL_CHM_MUTATE, sourceFile, line);
        try {
            return d.pollFirst();
        } finally {
            releaseShadow(d, lockToken, sourceFile, line);
        }
    }

    public static <E> E dequePollLast(Deque<E> d, String sourceFile, int line) {
        Object lockToken = acquireShadow(d, LockMode.CONDITIONAL_CHM_MUTATE, sourceFile, line);
        try {
            return d.pollLast();
        } finally {
            releaseShadow(d, lockToken, sourceFile, line);
        }
    }

    public static <E> E dequeGetFirst(Deque<E> d, String sourceFile, int line) {
        Object lockToken = acquireShadow(d, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return d.getFirst();
        } finally {
            releaseShadow(d, lockToken, sourceFile, line);
        }
    }

    public static <E> E dequeGetLast(Deque<E> d, String sourceFile, int line) {
        Object lockToken = acquireShadow(d, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return d.getLast();
        } finally {
            releaseShadow(d, lockToken, sourceFile, line);
        }
    }

    public static <E> E dequePeekFirst(Deque<E> d, String sourceFile, int line) {
        Object lockToken = acquireShadow(d, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return d.peekFirst();
        } finally {
            releaseShadow(d, lockToken, sourceFile, line);
        }
    }

    public static <E> E dequePeekLast(Deque<E> d, String sourceFile, int line) {
        Object lockToken = acquireShadow(d, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return d.peekLast();
        } finally {
            releaseShadow(d, lockToken, sourceFile, line);
        }
    }

    public static boolean dequeRemoveFirstOccurrence(
            Deque<?> d, Object o, String sourceFile, int line) {
        Object lockToken = acquireShadow(d, LockMode.CONDITIONAL_CHM_MUTATE, sourceFile, line);
        try {
            return d.removeFirstOccurrence(o);
        } finally {
            releaseShadow(d, lockToken, sourceFile, line);
        }
    }

    public static boolean dequeRemoveLastOccurrence(
            Deque<?> d, Object o, String sourceFile, int line) {
        Object lockToken = acquireShadow(d, LockMode.CONDITIONAL_CHM_MUTATE, sourceFile, line);
        try {
            return d.removeLastOccurrence(o);
        } finally {
            releaseShadow(d, lockToken, sourceFile, line);
        }
    }

    public static <E> void dequePush(Deque<E> d, E e, String sourceFile, int line) {
        Object lockToken = acquireShadow(d, LockMode.CONDITIONAL_CHM_MUTATE, sourceFile, line);
        try {
            d.push(e);
        } finally {
            releaseShadow(d, lockToken, sourceFile, line);
        }
    }

    public static <E> E dequePop(Deque<E> d, String sourceFile, int line) {
        Object lockToken = acquireShadow(d, LockMode.CONDITIONAL_CHM_MUTATE, sourceFile, line);
        try {
            return d.pop();
        } finally {
            releaseShadow(d, lockToken, sourceFile, line);
        }
    }

    public static <E> Iterator<E> dequeDescendingIterator(
            Deque<E> d, String sourceFile, int line) {
        Object lockToken = acquireShadow(d, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return d.descendingIterator();
        } finally {
            releaseShadow(d, lockToken, sourceFile, line);
        }
    }

    // ---- Vector & Stack ----

    public static void vectorCopyInto(
            Vector<?> v, Object[] anArray, String sourceFile, int line) {
        Object lockToken = acquireShadow(v, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            v.copyInto(anArray);
        } finally {
            releaseShadow(v, lockToken, sourceFile, line);
        }
    }

    public static void vectorTrimToSize(Vector<?> v, String sourceFile, int line) {
        Object lockToken = acquireShadow(v, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            v.trimToSize();
        } finally {
            releaseShadow(v, lockToken, sourceFile, line);
        }
    }

    public static void vectorEnsureCapacity(
            Vector<?> v, int minCapacity, String sourceFile, int line) {
        Object lockToken = acquireShadow(v, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            v.ensureCapacity(minCapacity);
        } finally {
            releaseShadow(v, lockToken, sourceFile, line);
        }
    }

    public static void vectorSetSize(Vector<?> v, int newSize, String sourceFile, int line) {
        Object lockToken = acquireShadow(v, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            v.setSize(newSize);
        } finally {
            releaseShadow(v, lockToken, sourceFile, line);
        }
    }

    public static int vectorCapacity(Vector<?> v, String sourceFile, int line) {
        Object lockToken = acquireShadow(v, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return v.capacity();
        } finally {
            releaseShadow(v, lockToken, sourceFile, line);
        }
    }

    public static <E> Enumeration<E> vectorElements(Vector<E> v, String sourceFile, int line) {
        Object lockToken = acquireShadow(v, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return v.elements();
        } finally {
            releaseShadow(v, lockToken, sourceFile, line);
        }
    }

    public static int vectorIndexOf(Vector<?> v, Object o, int index, String sourceFile, int line) {
        Object lockToken = acquireShadow(v, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return v.indexOf(o, index);
        } finally {
            releaseShadow(v, lockToken, sourceFile, line);
        }
    }

    public static int vectorLastIndexOf(
            Vector<?> v, Object o, int index, String sourceFile, int line) {
        Object lockToken = acquireShadow(v, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return v.lastIndexOf(o, index);
        } finally {
            releaseShadow(v, lockToken, sourceFile, line);
        }
    }

    public static <E> E vectorElementAt(Vector<E> v, int index, String sourceFile, int line) {
        Object lockToken = acquireShadow(v, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return v.elementAt(index);
        } finally {
            releaseShadow(v, lockToken, sourceFile, line);
        }
    }

    public static <E> E vectorFirstElement(Vector<E> v, String sourceFile, int line) {
        Object lockToken = acquireShadow(v, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return v.firstElement();
        } finally {
            releaseShadow(v, lockToken, sourceFile, line);
        }
    }

    public static <E> E vectorLastElement(Vector<E> v, String sourceFile, int line) {
        Object lockToken = acquireShadow(v, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return v.lastElement();
        } finally {
            releaseShadow(v, lockToken, sourceFile, line);
        }
    }

    public static <E> void vectorSetElementAt(
            Vector<E> v, E obj, int index, String sourceFile, int line) {
        Object lockToken = acquireShadow(v, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            v.setElementAt(obj, index);
        } finally {
            releaseShadow(v, lockToken, sourceFile, line);
        }
    }

    public static void vectorRemoveElementAt(Vector<?> v, int index, String sourceFile, int line) {
        Object lockToken = acquireShadow(v, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            v.removeElementAt(index);
        } finally {
            releaseShadow(v, lockToken, sourceFile, line);
        }
    }

    public static <E> void vectorInsertElementAt(
            Vector<E> v, E obj, int index, String sourceFile, int line) {
        Object lockToken = acquireShadow(v, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            v.insertElementAt(obj, index);
        } finally {
            releaseShadow(v, lockToken, sourceFile, line);
        }
    }

    public static <E> void vectorAddElement(Vector<E> v, E obj, String sourceFile, int line) {
        Object lockToken = acquireShadow(v, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            v.addElement(obj);
        } finally {
            releaseShadow(v, lockToken, sourceFile, line);
        }
    }

    public static boolean vectorRemoveElement(
            Vector<?> v, Object obj, String sourceFile, int line) {
        Object lockToken = acquireShadow(v, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return v.removeElement(obj);
        } finally {
            releaseShadow(v, lockToken, sourceFile, line);
        }
    }

    public static void vectorRemoveAllElements(Vector<?> v, String sourceFile, int line) {
        Object lockToken = acquireShadow(v, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            v.removeAllElements();
        } finally {
            releaseShadow(v, lockToken, sourceFile, line);
        }
    }

    public static Object vectorClone(Vector<?> v, String sourceFile, int line) {
        Object lockToken = acquireShadow(v, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return v.clone();
        } finally {
            releaseShadow(v, lockToken, sourceFile, line);
        }
    }

    public static <E> E stackPush(Stack<E> s, E item, String sourceFile, int line) {
        Object lockToken = acquireShadow(s, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return s.push(item);
        } finally {
            releaseShadow(s, lockToken, sourceFile, line);
        }
    }

    public static <E> E stackPop(Stack<E> s, String sourceFile, int line) {
        Object lockToken = acquireShadow(s, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return s.pop();
        } finally {
            releaseShadow(s, lockToken, sourceFile, line);
        }
    }

    public static <E> E stackPeek(Stack<E> s, String sourceFile, int line) {
        Object lockToken = acquireShadow(s, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return s.peek();
        } finally {
            releaseShadow(s, lockToken, sourceFile, line);
        }
    }

    public static boolean stackEmpty(Stack<?> s, String sourceFile, int line) {
        Object lockToken = acquireShadow(s, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return s.empty();
        } finally {
            releaseShadow(s, lockToken, sourceFile, line);
        }
    }

    public static int stackSearch(Stack<?> s, Object o, String sourceFile, int line) {
        Object lockToken = acquireShadow(s, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return s.search(o);
        } finally {
            releaseShadow(s, lockToken, sourceFile, line);
        }
    }

    // ---- CopyOnWriteArrayList ----

    public static <E> boolean cowAddIfAbsent(
            CopyOnWriteArrayList<E> list, E e, String sourceFile, int line) {
        Object lockToken = acquireShadow(list, LockMode.CONDITIONAL_CHM_MUTATE, sourceFile, line);
        try {
            return list.addIfAbsent(e);
        } finally {
            releaseShadow(list, lockToken, sourceFile, line);
        }
    }

    public static <E> int cowAddAllAbsent(
            CopyOnWriteArrayList<E> list, Collection<? extends E> c, String sourceFile, int line) {
        Object lockToken = acquireShadow(list, LockMode.CONDITIONAL_CHM_MUTATE, sourceFile, line);
        try {
            return list.addAllAbsent(c);
        } finally {
            releaseShadow(list, lockToken, sourceFile, line);
        }
    }

    public static <E> int cowIndexOf(
            CopyOnWriteArrayList<E> list, E e, int index, String sourceFile, int line) {
        return list.indexOf(e, index);
    }

    public static <E> int cowLastIndexOf(
            CopyOnWriteArrayList<E> list, E e, int index, String sourceFile, int line) {
        return list.lastIndexOf(e, index);
    }

    public static Object cowClone(CopyOnWriteArrayList<?> list, String sourceFile, int line) {
        return list.clone();
    }

    // ---- Map ----

    public static int mapSize(Map<?, ?> map, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return map.size();
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static boolean mapIsEmpty(Map<?, ?> map, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return map.isEmpty();
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static boolean mapContainsKey(Map<?, ?> map, Object key, String sourceFile, int line) {
        RewindHooks.recordMapCta(map, key, false, sourceFile, line);
        Object lockToken = acquireShadow(map, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return map.containsKey(key);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static boolean mapContainsValue(Map<?, ?> map, Object value, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return map.containsValue(value);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <V> V mapGet(Map<?, V> map, Object key, String sourceFile, int line) {
        RewindHooks.recordMapCta(map, key, false, sourceFile, line);
        Object lockToken = acquireShadow(map, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return map.get(key);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> V mapPut(
            Map<K, V> map, K key, V value, String sourceFile, int line) {
        RewindHooks.recordMapCta(map, key, true, sourceFile, line);
        Object lockToken = acquireShadow(map, LockMode.CONDITIONAL_CHM_MUTATE, sourceFile, line);
        try {
            return map.put(key, value);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <V> V mapRemove(Map<?, V> map, Object key, String sourceFile, int line) {
        RewindHooks.recordMapCta(map, key, true, sourceFile, line);
        Object lockToken = acquireShadow(map, LockMode.CONDITIONAL_CHM_MUTATE, sourceFile, line);
        try {
            return map.remove(key);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> void mapPutAll(
            Map<K, V> map, Map<? extends K, ? extends V> m, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.CONDITIONAL_CHM_MUTATE, sourceFile, line);
        try {
            map.putAll(m);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static void mapClear(Map<?, ?> map, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.CONDITIONAL_CHM_MUTATE, sourceFile, line);
        try {
            map.clear();
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> Set<K> mapKeySet(Map<K, V> map, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        Set<K> set;
        try {
            set = map.keySet();
            registerAlias(set, map);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
        return RewindHooks.wrapMapKeySetIfShuffle(map, set);
    }

    public static <K, V> Collection<V> mapValues(Map<K, V> map, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        Collection<V> values;
        try {
            values = map.values();
            registerAlias(values, map);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
        return RewindHooks.wrapMapValuesIfShuffle(map, values);
    }

    public static <K, V> Set<Map.Entry<K, V>> mapEntrySet(
            Map<K, V> map, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        Set<Map.Entry<K, V>> set;
        try {
            set = map.entrySet();
            registerAlias(set, map);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
        return RewindHooks.wrapMapEntrySetIfShuffle(map, set);
    }

    public static boolean mapEquals(Map<?, ?> map, Object o, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return map.equals(o);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static int mapHashCode(Map<?, ?> map, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return map.hashCode();
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> V mapGetOrDefault(
            Map<K, V> map, Object key, V defaultValue, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return map.getOrDefault(key, defaultValue);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> void mapForEach(
            Map<K, V> map, BiConsumer<? super K, ? super V> action, String sourceFile, int line) {
        if (map == null) {
            map.forEach(action);
            return;
        }
        Object lockToken = acquireShadow(map, LockMode.ALWAYS_SHADOW, sourceFile, line);
        try {
            RewindHooks.runMapForEachBody(map, action);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> void mapReplaceAll(
            Map<K, V> map, BiFunction<? super K, ? super V, ? extends V> function,
            String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.ALWAYS_SHADOW, sourceFile, line);
        try {
            map.replaceAll(function);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> V mapPutIfAbsent(
            Map<K, V> map, K key, V value, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.CONDITIONAL_CHM_MUTATE, sourceFile, line);
        try {
            return map.putIfAbsent(key, value);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static boolean mapRemove(
            Map<?, ?> map, Object key, Object value, String sourceFile, int line) {
        RewindHooks.recordMapCta(map, key, true, sourceFile, line);
        Object lockToken = acquireShadow(map, LockMode.CONDITIONAL_CHM_MUTATE, sourceFile, line);
        try {
            return map.remove(key, value);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> boolean mapReplace(
            Map<K, V> map, K key, V oldValue, V newValue, String sourceFile, int line) {
        RewindHooks.recordMapCta(map, key, true, sourceFile, line);
        Object lockToken = acquireShadow(map, LockMode.CONDITIONAL_CHM_MUTATE, sourceFile, line);
        try {
            return map.replace(key, oldValue, newValue);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> V mapReplace(
            Map<K, V> map, K key, V value, String sourceFile, int line) {
        RewindHooks.recordMapCta(map, key, true, sourceFile, line);
        Object lockToken = acquireShadow(map, LockMode.CONDITIONAL_CHM_MUTATE, sourceFile, line);
        try {
            return map.replace(key, value);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> V mapComputeIfAbsent(
            Map<K, V> map, K key, Function<? super K, ? extends V> mappingFunction,
            String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.ALWAYS_SHADOW, sourceFile, line);
        try {
            return map.computeIfAbsent(key, mappingFunction);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> V mapComputeIfPresent(
            Map<K, V> map, K key, BiFunction<? super K, ? super V, ? extends V> remappingFunction,
            String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.ALWAYS_SHADOW, sourceFile, line);
        try {
            return map.computeIfPresent(key, remappingFunction);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> V mapCompute(
            Map<K, V> map, K key, BiFunction<? super K, ? super V, ? extends V> remappingFunction,
            String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.ALWAYS_SHADOW, sourceFile, line);
        try {
            return map.compute(key, remappingFunction);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> V mapMerge(
            Map<K, V> map, K key, V value,
            BiFunction<? super V, ? super V, ? extends V> remappingFunction,
            String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.ALWAYS_SHADOW, sourceFile, line);
        try {
            return map.merge(key, value, remappingFunction);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    // ---- SortedMap & NavigableMap ----

    public static <K, V> Comparator<? super K> sortedMapComparator(
            SortedMap<K, V> map, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return map.comparator();
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> SortedMap<K, V> sortedMapSubMap(
            SortedMap<K, V> map, K fromKey, K toKey, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            SortedMap<K, V> sub = map.subMap(fromKey, toKey);
            registerAlias(sub, map);
            return sub;
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> SortedMap<K, V> sortedMapHeadMap(
            SortedMap<K, V> map, K toKey, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            SortedMap<K, V> sub = map.headMap(toKey);
            registerAlias(sub, map);
            return sub;
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> SortedMap<K, V> sortedMapTailMap(
            SortedMap<K, V> map, K fromKey, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            SortedMap<K, V> sub = map.tailMap(fromKey);
            registerAlias(sub, map);
            return sub;
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> K sortedMapFirstKey(SortedMap<K, V> map, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return map.firstKey();
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> K sortedMapLastKey(SortedMap<K, V> map, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return map.lastKey();
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> Map.Entry<K, V> navigableMapLowerEntry(
            NavigableMap<K, V> map, K key, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return map.lowerEntry(key);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> K navigableMapLowerKey(
            NavigableMap<K, V> map, K key, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return map.lowerKey(key);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> Map.Entry<K, V> navigableMapFloorEntry(
            NavigableMap<K, V> map, K key, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return map.floorEntry(key);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> K navigableMapFloorKey(
            NavigableMap<K, V> map, K key, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return map.floorKey(key);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> Map.Entry<K, V> navigableMapCeilingEntry(
            NavigableMap<K, V> map, K key, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return map.ceilingEntry(key);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> K navigableMapCeilingKey(
            NavigableMap<K, V> map, K key, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return map.ceilingKey(key);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> Map.Entry<K, V> navigableMapHigherEntry(
            NavigableMap<K, V> map, K key, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return map.higherEntry(key);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> K navigableMapHigherKey(
            NavigableMap<K, V> map, K key, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return map.higherKey(key);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> Map.Entry<K, V> navigableMapFirstEntry(
            NavigableMap<K, V> map, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return map.firstEntry();
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> Map.Entry<K, V> navigableMapLastEntry(
            NavigableMap<K, V> map, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return map.lastEntry();
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> Map.Entry<K, V> navigableMapPollFirstEntry(
            NavigableMap<K, V> map, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return map.pollFirstEntry();
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> Map.Entry<K, V> navigableMapPollLastEntry(
            NavigableMap<K, V> map, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return map.pollLastEntry();
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> NavigableMap<K, V> navigableMapDescendingMap(
            NavigableMap<K, V> map, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            NavigableMap<K, V> sub = map.descendingMap();
            registerAlias(sub, map);
            return sub;
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> NavigableSet<K> navigableMapNavigableKeySet(
            NavigableMap<K, V> map, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            NavigableSet<K> sub = map.navigableKeySet();
            registerAlias(sub, map);
            return sub;
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> NavigableSet<K> navigableMapDescendingKeySet(
            NavigableMap<K, V> map, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            NavigableSet<K> sub = map.descendingKeySet();
            registerAlias(sub, map);
            return sub;
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> NavigableMap<K, V> navigableMapSubMap(
            NavigableMap<K, V> map, K fromKey, boolean fromInclusive,
            K toKey, boolean toInclusive, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            NavigableMap<K, V> sub = map.subMap(fromKey, fromInclusive, toKey, toInclusive);
            registerAlias(sub, map);
            return sub;
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> NavigableMap<K, V> navigableMapHeadMap(
            NavigableMap<K, V> map, K toKey, boolean inclusive, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            NavigableMap<K, V> sub = map.headMap(toKey, inclusive);
            registerAlias(sub, map);
            return sub;
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> NavigableMap<K, V> navigableMapTailMap(
            NavigableMap<K, V> map, K fromKey, boolean inclusive, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            NavigableMap<K, V> sub = map.tailMap(fromKey, inclusive);
            registerAlias(sub, map);
            return sub;
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    // ---- Dictionary / Hashtable / Properties ----

    public static int dictionarySize(Dictionary<?, ?> dict, String sourceFile, int line) {
        Object lockToken = acquireShadow(dict, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return dict.size();
        } finally {
            releaseShadow(dict, lockToken, sourceFile, line);
        }
    }

    public static boolean dictionaryIsEmpty(Dictionary<?, ?> dict, String sourceFile, int line) {
        Object lockToken = acquireShadow(dict, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return dict.isEmpty();
        } finally {
            releaseShadow(dict, lockToken, sourceFile, line);
        }
    }

    public static <K, V> Enumeration<K> dictionaryKeys(
            Dictionary<K, V> dict, String sourceFile, int line) {
        Object lockToken = acquireShadow(dict, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return dict.keys();
        } finally {
            releaseShadow(dict, lockToken, sourceFile, line);
        }
    }

    public static <K, V> Enumeration<V> dictionaryElements(
            Dictionary<K, V> dict, String sourceFile, int line) {
        Object lockToken = acquireShadow(dict, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return dict.elements();
        } finally {
            releaseShadow(dict, lockToken, sourceFile, line);
        }
    }

    public static <K, V> V dictionaryGet(
            Dictionary<K, V> dict, Object key, String sourceFile, int line) {
        Object lockToken = acquireShadow(dict, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return dict.get(key);
        } finally {
            releaseShadow(dict, lockToken, sourceFile, line);
        }
    }

    public static <K, V> V dictionaryPut(
            Dictionary<K, V> dict, K key, V value, String sourceFile, int line) {
        Object lockToken = acquireShadow(dict, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return dict.put(key, value);
        } finally {
            releaseShadow(dict, lockToken, sourceFile, line);
        }
    }

    public static <K, V> V dictionaryRemove(
            Dictionary<K, V> dict, Object key, String sourceFile, int line) {
        Object lockToken = acquireShadow(dict, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return dict.remove(key);
        } finally {
            releaseShadow(dict, lockToken, sourceFile, line);
        }
    }

    public static boolean hashtableContains(
            Hashtable<?, ?> table, Object value, String sourceFile, int line) {
        Object lockToken = acquireShadow(table, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return table.contains(value);
        } finally {
            releaseShadow(table, lockToken, sourceFile, line);
        }
    }

    public static <K, V> Enumeration<K> hashtableKeys(
            Hashtable<K, V> table, String sourceFile, int line) {
        Object lockToken = acquireShadow(table, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return table.keys();
        } finally {
            releaseShadow(table, lockToken, sourceFile, line);
        }
    }

    public static <K, V> Enumeration<V> hashtableElements(
            Hashtable<K, V> table, String sourceFile, int line) {
        Object lockToken = acquireShadow(table, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return table.elements();
        } finally {
            releaseShadow(table, lockToken, sourceFile, line);
        }
    }

    public static Object hashtableClone(Hashtable<?, ?> table, String sourceFile, int line) {
        Object lockToken = acquireShadow(table, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return table.clone();
        } finally {
            releaseShadow(table, lockToken, sourceFile, line);
        }
    }

    public static Object propertiesSetProperty(
            Properties props, String key, String value, String sourceFile, int line) {
        Object lockToken = acquireShadow(props, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return props.setProperty(key, value);
        } finally {
            releaseShadow(props, lockToken, sourceFile, line);
        }
    }

    public static String propertiesGetProperty(
            Properties props, String key, String sourceFile, int line) {
        Object lockToken = acquireShadow(props, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return props.getProperty(key);
        } finally {
            releaseShadow(props, lockToken, sourceFile, line);
        }
    }

    public static String propertiesGetProperty(
            Properties props, String key, String defaultValue, String sourceFile, int line) {
        Object lockToken = acquireShadow(props, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return props.getProperty(key, defaultValue);
        } finally {
            releaseShadow(props, lockToken, sourceFile, line);
        }
    }

    public static Enumeration<?> propertiesPropertyNames(
            Properties props, String sourceFile, int line) {
        Object lockToken = acquireShadow(props, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return props.propertyNames();
        } finally {
            releaseShadow(props, lockToken, sourceFile, line);
        }
    }

    public static Set<String> propertiesStringPropertyNames(
            Properties props, String sourceFile, int line) {
        Object lockToken = acquireShadow(props, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return props.stringPropertyNames();
        } finally {
            releaseShadow(props, lockToken, sourceFile, line);
        }
    }

    public static void propertiesList(
            Properties props, PrintStream out, String sourceFile, int line) {
        Object lockToken = acquireShadow(props, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            props.list(out);
        } finally {
            releaseShadow(props, lockToken, sourceFile, line);
        }
    }

    public static void propertiesList(
            Properties props, PrintWriter out, String sourceFile, int line) {
        Object lockToken = acquireShadow(props, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            props.list(out);
        } finally {
            releaseShadow(props, lockToken, sourceFile, line);
        }
    }

    public static void propertiesLoad(
            Properties props, Reader reader, String sourceFile, int line) throws IOException {
        Object lockToken = acquireShadow(props, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            props.load(reader);
        } finally {
            releaseShadow(props, lockToken, sourceFile, line);
        }
    }

    public static void propertiesLoad(
            Properties props, InputStream inStream, String sourceFile, int line) throws IOException {
        Object lockToken = acquireShadow(props, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            props.load(inStream);
        } finally {
            releaseShadow(props, lockToken, sourceFile, line);
        }
    }

    public static void propertiesStore(
            Properties props, Writer writer, String comments, String sourceFile, int line) throws IOException {
        Object lockToken = acquireShadow(props, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            props.store(writer, comments);
        } finally {
            releaseShadow(props, lockToken, sourceFile, line);
        }
    }

    public static void propertiesStore(
            Properties props, OutputStream out, String comments, String sourceFile, int line) throws IOException {
        Object lockToken = acquireShadow(props, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            props.store(out, comments);
        } finally {
            releaseShadow(props, lockToken, sourceFile, line);
        }
    }

    // ---- ConcurrentHashMap extra & parallel bulk operations ----

    public static boolean chmContains(
            ConcurrentHashMap<?, ?> map, Object value, String sourceFile, int line) {
        return map.contains(value);
    }

    public static long chmMappingCount(
            ConcurrentHashMap<?, ?> map, String sourceFile, int line) {
        return map.mappingCount();
    }

    public static <K, V> Enumeration<K> chmKeys(
            ConcurrentHashMap<K, V> map, String sourceFile, int line) {
        return map.keys();
    }

    public static <K, V> Enumeration<V> chmElements(
            ConcurrentHashMap<K, V> map, String sourceFile, int line) {
        return map.elements();
    }

    public static <K, V> ConcurrentHashMap.KeySetView<K, V> chmKeySetView(
            ConcurrentHashMap<K, V> map, String sourceFile, int line) {
        return map.keySet();
    }

    public static <K, V> ConcurrentHashMap.KeySetView<K, V> chmKeySetView(
            ConcurrentHashMap<K, V> map, V mappedValue, String sourceFile, int line) {
        return map.keySet(mappedValue);
    }

    public static <K, V> void chmForEach(
            ConcurrentHashMap<K, V> map, long parallelismThreshold,
            BiConsumer<? super K, ? super V> action, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.ALWAYS_SHADOW, sourceFile, line);
        try {
            map.forEach(chmThreshold(parallelismThreshold), action);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V, U> void chmForEach(
            ConcurrentHashMap<K, V> map, long parallelismThreshold,
            BiFunction<? super K, ? super V, ? extends U> transformer,
            Consumer<? super U> action, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.ALWAYS_SHADOW, sourceFile, line);
        try {
            map.forEach(chmThreshold(parallelismThreshold), transformer, action);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V, U> U chmSearch(
            ConcurrentHashMap<K, V> map, long parallelismThreshold,
            BiFunction<? super K, ? super V, ? extends U> searchFunction,
            String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.ALWAYS_SHADOW, sourceFile, line);
        try {
            return map.search(chmThreshold(parallelismThreshold), searchFunction);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V, U> U chmReduce(
            ConcurrentHashMap<K, V> map, long parallelismThreshold,
            BiFunction<? super K, ? super V, ? extends U> transformer,
            BiFunction<? super U, ? super U, ? extends U> reducer,
            String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.ALWAYS_SHADOW, sourceFile, line);
        try {
            return map.reduce(chmThreshold(parallelismThreshold), transformer, reducer);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> double chmReduceToDouble(
            ConcurrentHashMap<K, V> map, long parallelismThreshold,
            ToDoubleBiFunction<? super K, ? super V> transformer,
            double basis, DoubleBinaryOperator reducer, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.ALWAYS_SHADOW, sourceFile, line);
        try {
            return map.reduceToDouble(chmThreshold(parallelismThreshold), transformer, basis, reducer);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> long chmReduceToLong(
            ConcurrentHashMap<K, V> map, long parallelismThreshold,
            ToLongBiFunction<? super K, ? super V> transformer,
            long basis, LongBinaryOperator reducer, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.ALWAYS_SHADOW, sourceFile, line);
        try {
            return map.reduceToLong(chmThreshold(parallelismThreshold), transformer, basis, reducer);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> int chmReduceToInt(
            ConcurrentHashMap<K, V> map, long parallelismThreshold,
            ToIntBiFunction<? super K, ? super V> transformer,
            int basis, IntBinaryOperator reducer, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.ALWAYS_SHADOW, sourceFile, line);
        try {
            return map.reduceToInt(chmThreshold(parallelismThreshold), transformer, basis, reducer);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> void chmForEachKey(
            ConcurrentHashMap<K, V> map, long parallelismThreshold,
            Consumer<? super K> action, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.ALWAYS_SHADOW, sourceFile, line);
        try {
            map.forEachKey(chmThreshold(parallelismThreshold), action);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V, U> void chmForEachKey(
            ConcurrentHashMap<K, V> map, long parallelismThreshold,
            Function<? super K, ? extends U> transformer,
            Consumer<? super U> action, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.ALWAYS_SHADOW, sourceFile, line);
        try {
            map.forEachKey(chmThreshold(parallelismThreshold), transformer, action);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V, U> U chmSearchKeys(
            ConcurrentHashMap<K, V> map, long parallelismThreshold,
            Function<? super K, ? extends U> searchFunction, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.ALWAYS_SHADOW, sourceFile, line);
        try {
            return map.searchKeys(chmThreshold(parallelismThreshold), searchFunction);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> K chmReduceKeys(
            ConcurrentHashMap<K, V> map, long parallelismThreshold,
            BiFunction<? super K, ? super K, ? extends K> reducer, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.ALWAYS_SHADOW, sourceFile, line);
        try {
            return map.reduceKeys(chmThreshold(parallelismThreshold), reducer);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V, U> U chmReduceKeys(
            ConcurrentHashMap<K, V> map, long parallelismThreshold,
            Function<? super K, ? extends U> transformer,
            BiFunction<? super U, ? super U, ? extends U> reducer,
            String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.ALWAYS_SHADOW, sourceFile, line);
        try {
            return map.reduceKeys(chmThreshold(parallelismThreshold), transformer, reducer);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> double chmReduceKeysToDouble(
            ConcurrentHashMap<K, V> map, long parallelismThreshold,
            ToDoubleFunction<? super K> transformer,
            double basis, DoubleBinaryOperator reducer, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.ALWAYS_SHADOW, sourceFile, line);
        try {
            return map.reduceKeysToDouble(chmThreshold(parallelismThreshold), transformer, basis, reducer);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> long chmReduceKeysToLong(
            ConcurrentHashMap<K, V> map, long parallelismThreshold,
            ToLongFunction<? super K> transformer,
            long basis, LongBinaryOperator reducer, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.ALWAYS_SHADOW, sourceFile, line);
        try {
            return map.reduceKeysToLong(chmThreshold(parallelismThreshold), transformer, basis, reducer);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> int chmReduceKeysToInt(
            ConcurrentHashMap<K, V> map, long parallelismThreshold,
            ToIntFunction<? super K> transformer,
            int basis, IntBinaryOperator reducer, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.ALWAYS_SHADOW, sourceFile, line);
        try {
            return map.reduceKeysToInt(chmThreshold(parallelismThreshold), transformer, basis, reducer);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> void chmForEachValue(
            ConcurrentHashMap<K, V> map, long parallelismThreshold,
            Consumer<? super V> action, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.ALWAYS_SHADOW, sourceFile, line);
        try {
            map.forEachValue(chmThreshold(parallelismThreshold), action);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V, U> void chmForEachValue(
            ConcurrentHashMap<K, V> map, long parallelismThreshold,
            Function<? super V, ? extends U> transformer,
            Consumer<? super U> action, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.ALWAYS_SHADOW, sourceFile, line);
        try {
            map.forEachValue(chmThreshold(parallelismThreshold), transformer, action);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V, U> U chmSearchValues(
            ConcurrentHashMap<K, V> map, long parallelismThreshold,
            Function<? super V, ? extends U> searchFunction, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.ALWAYS_SHADOW, sourceFile, line);
        try {
            return map.searchValues(chmThreshold(parallelismThreshold), searchFunction);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> V chmReduceValues(
            ConcurrentHashMap<K, V> map, long parallelismThreshold,
            BiFunction<? super V, ? super V, ? extends V> reducer, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.ALWAYS_SHADOW, sourceFile, line);
        try {
            return map.reduceValues(chmThreshold(parallelismThreshold), reducer);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V, U> U chmReduceValues(
            ConcurrentHashMap<K, V> map, long parallelismThreshold,
            Function<? super V, ? extends U> transformer,
            BiFunction<? super U, ? super U, ? extends U> reducer,
            String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.ALWAYS_SHADOW, sourceFile, line);
        try {
            return map.reduceValues(chmThreshold(parallelismThreshold), transformer, reducer);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> double chmReduceValuesToDouble(
            ConcurrentHashMap<K, V> map, long parallelismThreshold,
            ToDoubleFunction<? super V> transformer,
            double basis, DoubleBinaryOperator reducer, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.ALWAYS_SHADOW, sourceFile, line);
        try {
            return map.reduceValuesToDouble(chmThreshold(parallelismThreshold), transformer, basis, reducer);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> long chmReduceValuesToLong(
            ConcurrentHashMap<K, V> map, long parallelismThreshold,
            ToLongFunction<? super V> transformer,
            long basis, LongBinaryOperator reducer, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.ALWAYS_SHADOW, sourceFile, line);
        try {
            return map.reduceValuesToLong(chmThreshold(parallelismThreshold), transformer, basis, reducer);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> int chmReduceValuesToInt(
            ConcurrentHashMap<K, V> map, long parallelismThreshold,
            ToIntFunction<? super V> transformer,
            int basis, IntBinaryOperator reducer, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.ALWAYS_SHADOW, sourceFile, line);
        try {
            return map.reduceValuesToInt(chmThreshold(parallelismThreshold), transformer, basis, reducer);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> void chmForEachEntry(
            ConcurrentHashMap<K, V> map, long parallelismThreshold,
            Consumer<? super Map.Entry<K, V>> action, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.ALWAYS_SHADOW, sourceFile, line);
        try {
            map.forEachEntry(chmThreshold(parallelismThreshold), action);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V, U> void chmForEachEntry(
            ConcurrentHashMap<K, V> map, long parallelismThreshold,
            Function<Map.Entry<K, V>, ? extends U> transformer,
            Consumer<? super U> action, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.ALWAYS_SHADOW, sourceFile, line);
        try {
            map.forEachEntry(chmThreshold(parallelismThreshold), transformer, action);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V, U> U chmSearchEntries(
            ConcurrentHashMap<K, V> map, long parallelismThreshold,
            Function<Map.Entry<K, V>, ? extends U> searchFunction, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.ALWAYS_SHADOW, sourceFile, line);
        try {
            return map.searchEntries(chmThreshold(parallelismThreshold), searchFunction);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> Map.Entry<K, V> chmReduceEntries(
            ConcurrentHashMap<K, V> map, long parallelismThreshold,
            BiFunction<Map.Entry<K, V>, Map.Entry<K, V>, ? extends Map.Entry<K, V>> reducer,
            String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.ALWAYS_SHADOW, sourceFile, line);
        try {
            return map.reduceEntries(chmThreshold(parallelismThreshold), reducer);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V, U> U chmReduceEntries(
            ConcurrentHashMap<K, V> map, long parallelismThreshold,
            Function<Map.Entry<K, V>, ? extends U> transformer,
            BiFunction<? super U, ? super U, ? extends U> reducer,
            String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.ALWAYS_SHADOW, sourceFile, line);
        try {
            return map.reduceEntries(chmThreshold(parallelismThreshold), transformer, reducer);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> double chmReduceEntriesToDouble(
            ConcurrentHashMap<K, V> map, long parallelismThreshold,
            ToDoubleFunction<Map.Entry<K, V>> transformer,
            double basis, DoubleBinaryOperator reducer, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.ALWAYS_SHADOW, sourceFile, line);
        try {
            return map.reduceEntriesToDouble(chmThreshold(parallelismThreshold), transformer, basis, reducer);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> long chmReduceEntriesToLong(
            ConcurrentHashMap<K, V> map, long parallelismThreshold,
            ToLongFunction<Map.Entry<K, V>> transformer,
            long basis, LongBinaryOperator reducer, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.ALWAYS_SHADOW, sourceFile, line);
        try {
            return map.reduceEntriesToLong(chmThreshold(parallelismThreshold), transformer, basis, reducer);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    public static <K, V> int chmReduceEntriesToInt(
            ConcurrentHashMap<K, V> map, long parallelismThreshold,
            ToIntFunction<Map.Entry<K, V>> transformer,
            int basis, IntBinaryOperator reducer, String sourceFile, int line) {
        Object lockToken = acquireShadow(map, LockMode.ALWAYS_SHADOW, sourceFile, line);
        try {
            return map.reduceEntriesToInt(chmThreshold(parallelismThreshold), transformer, basis, reducer);
        } finally {
            releaseShadow(map, lockToken, sourceFile, line);
        }
    }

    // ---- StringBuffer ----

    public static int sbLength(StringBuffer sb, String sourceFile, int line) {
        Object lockToken = acquireShadow(sb, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return sb.length();
        } finally {
            releaseShadow(sb, lockToken, sourceFile, line);
        }
    }

    public static char sbCharAt(StringBuffer sb, int index, String sourceFile, int line) {
        Object lockToken = acquireShadow(sb, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return sb.charAt(index);
        } finally {
            releaseShadow(sb, lockToken, sourceFile, line);
        }
    }

    public static void sbSetLength(StringBuffer sb, int newLength, String sourceFile, int line) {
        Object lockToken = acquireShadow(sb, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            sb.setLength(newLength);
        } finally {
            releaseShadow(sb, lockToken, sourceFile, line);
        }
    }

    public static void sbSetCharAt(StringBuffer sb, int index, char ch, String sourceFile, int line) {
        Object lockToken = acquireShadow(sb, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            sb.setCharAt(index, ch);
        } finally {
            releaseShadow(sb, lockToken, sourceFile, line);
        }
    }

    public static StringBuffer sbAppend(StringBuffer sb, Object obj, String sourceFile, int line) {
        Object lockToken = acquireShadow(sb, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return sb.append(obj);
        } finally {
            releaseShadow(sb, lockToken, sourceFile, line);
        }
    }

    public static StringBuffer sbAppend(StringBuffer sb, String str, String sourceFile, int line) {
        Object lockToken = acquireShadow(sb, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return sb.append(str);
        } finally {
            releaseShadow(sb, lockToken, sourceFile, line);
        }
    }

    public static StringBuffer sbAppend(
            StringBuffer sb, StringBuffer other, String sourceFile, int line) {
        Object lockToken = acquireShadow(sb, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return sb.append(other);
        } finally {
            releaseShadow(sb, lockToken, sourceFile, line);
        }
    }

    public static StringBuffer sbAppend(
            StringBuffer sb, CharSequence s, String sourceFile, int line) {
        Object lockToken = acquireShadow(sb, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return sb.append(s);
        } finally {
            releaseShadow(sb, lockToken, sourceFile, line);
        }
    }

    public static StringBuffer sbAppend(
            StringBuffer sb, CharSequence s, int start, int end, String sourceFile, int line) {
        Object lockToken = acquireShadow(sb, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return sb.append(s, start, end);
        } finally {
            releaseShadow(sb, lockToken, sourceFile, line);
        }
    }

    public static StringBuffer sbAppend(StringBuffer sb, char[] str, String sourceFile, int line) {
        Object lockToken = acquireShadow(sb, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return sb.append(str);
        } finally {
            releaseShadow(sb, lockToken, sourceFile, line);
        }
    }

    public static StringBuffer sbAppend(
            StringBuffer sb, char[] str, int offset, int len, String sourceFile, int line) {
        Object lockToken = acquireShadow(sb, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return sb.append(str, offset, len);
        } finally {
            releaseShadow(sb, lockToken, sourceFile, line);
        }
    }

    public static StringBuffer sbAppend(StringBuffer sb, boolean b, String sourceFile, int line) {
        Object lockToken = acquireShadow(sb, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return sb.append(b);
        } finally {
            releaseShadow(sb, lockToken, sourceFile, line);
        }
    }

    public static StringBuffer sbAppend(StringBuffer sb, char c, String sourceFile, int line) {
        Object lockToken = acquireShadow(sb, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return sb.append(c);
        } finally {
            releaseShadow(sb, lockToken, sourceFile, line);
        }
    }

    public static StringBuffer sbAppend(StringBuffer sb, int i, String sourceFile, int line) {
        Object lockToken = acquireShadow(sb, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return sb.append(i);
        } finally {
            releaseShadow(sb, lockToken, sourceFile, line);
        }
    }

    public static StringBuffer sbAppend(StringBuffer sb, long lng, String sourceFile, int line) {
        Object lockToken = acquireShadow(sb, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return sb.append(lng);
        } finally {
            releaseShadow(sb, lockToken, sourceFile, line);
        }
    }

    public static StringBuffer sbAppend(StringBuffer sb, float f, String sourceFile, int line) {
        Object lockToken = acquireShadow(sb, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return sb.append(f);
        } finally {
            releaseShadow(sb, lockToken, sourceFile, line);
        }
    }

    public static StringBuffer sbAppend(StringBuffer sb, double d, String sourceFile, int line) {
        Object lockToken = acquireShadow(sb, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return sb.append(d);
        } finally {
            releaseShadow(sb, lockToken, sourceFile, line);
        }
    }

    public static StringBuffer sbDelete(
            StringBuffer sb, int start, int end, String sourceFile, int line) {
        Object lockToken = acquireShadow(sb, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return sb.delete(start, end);
        } finally {
            releaseShadow(sb, lockToken, sourceFile, line);
        }
    }

    public static StringBuffer sbDeleteCharAt(
            StringBuffer sb, int index, String sourceFile, int line) {
        Object lockToken = acquireShadow(sb, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return sb.deleteCharAt(index);
        } finally {
            releaseShadow(sb, lockToken, sourceFile, line);
        }
    }

    public static StringBuffer sbReplace(
            StringBuffer sb, int start, int end, String str, String sourceFile, int line) {
        Object lockToken = acquireShadow(sb, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return sb.replace(start, end, str);
        } finally {
            releaseShadow(sb, lockToken, sourceFile, line);
        }
    }

    public static StringBuffer sbReverse(StringBuffer sb, String sourceFile, int line) {
        Object lockToken = acquireShadow(sb, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return sb.reverse();
        } finally {
            releaseShadow(sb, lockToken, sourceFile, line);
        }
    }

    public static String sbSubstring(StringBuffer sb, int start, String sourceFile, int line) {
        Object lockToken = acquireShadow(sb, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return sb.substring(start);
        } finally {
            releaseShadow(sb, lockToken, sourceFile, line);
        }
    }

    public static String sbSubstring(
            StringBuffer sb, int start, int end, String sourceFile, int line) {
        Object lockToken = acquireShadow(sb, LockMode.SYNC_SELF_ONLY, sourceFile, line);
        try {
            return sb.substring(start, end);
        } finally {
            releaseShadow(sb, lockToken, sourceFile, line);
        }
    }
}
