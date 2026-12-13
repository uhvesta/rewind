package dev.rewind.rt;

import java.lang.reflect.Constructor;
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collection;
import java.util.Comparator;
import java.util.IdentityHashMap;
import java.util.Iterator;
import java.util.LinkedHashMap;
import java.util.LinkedHashSet;
import java.util.LinkedList;
import java.util.List;
import java.util.Map;
import java.util.TreeMap;
import java.util.TreeSet;
import java.util.Vector;
import java.util.WeakHashMap;

/**
 * Collection-shuffle (NonDex-style) hooks for "sinks": call sites where an unordered JDK container is
 * iterated inside the JDK on behalf of an instrumented caller ({@code AbstractMap.toString},
 * {@code new ArrayList<>(hashSet)}, {@code addAll}, {@code putAll}, {@code String.join}, ...).
 *
 * <p>Every hook is a no-op returning its argument (or delegating to the original call) unless
 * {@link RewindScheduler#isCollectionShuffleActive()} is true. Shuffled orders come exclusively from
 * {@link RewindHooks#canonicalShuffledList}, i.e. the recorded, replayable {@code collection.shuffle}
 * decision, so replay stays bit-for-bit deterministic. Object identity and classes are never changed:
 * only the argument handed to the JDK copy/bulk method, or the rendered string, is affected.
 *
 * <p>Java 8 compatible: this class is loaded on every supported runtime.
 */
public final class RewindShuffleSinks {

    /** Recursion bound for nested container rendering; deeper nesting falls back to the plain toString. */
    static final int MAX_RENDER_DEPTH = 16;

    private RewindShuffleSinks() {
    }

    // ---- Copy / bulk sinks (stack-neutral pre-hooks on the top-of-stack argument) ----

    /** {@code new ArrayList<>(c)}, {@code list.addAll(c)}, {@code List.copyOf(c)}, ... */
    public static Collection<?> copySource(Collection<?> c) {
        if (!RewindScheduler.isCollectionShuffleActive() || !isUnorderedCollection(c)) {
            return c;
        }
        return RewindHooks.canonicalShuffledList(c, c.getClass().getSimpleName() + ".copy");
    }

    /** {@code String.join(delim, iterable)}. */
    public static Iterable<?> joinSource(Iterable<?> it) {
        if (!RewindScheduler.isCollectionShuffleActive()
                || !(it instanceof Collection<?>)
                || !isUnorderedCollection((Collection<?>) it)) {
            return it;
        }
        Collection<?> c = (Collection<?>) it;
        return RewindHooks.canonicalShuffledList(c, c.getClass().getSimpleName() + ".join");
    }

    /**
     * {@code new LinkedHashMap<>(m)} and {@code target.putAll(m)}: hands the JDK a LinkedHashMap holding the
     * same entries in the recorded shuffled order. IdentityHashMap / WeakHashMap arguments are left alone,
     * because a LinkedHashMap copy would change their key-equality semantics.
     */
    @SuppressWarnings({"unchecked", "rawtypes"})
    public static Map<?, ?> copyMapSource(Map<?, ?> m) {
        if (!RewindScheduler.isCollectionShuffleActive()
                || m == null
                || m instanceof IdentityHashMap
                || m instanceof WeakHashMap
                || !RewindHooks.isUnorderedMap(m)) {
            return m;
        }
        List<Map.Entry<?, ?>> entries = RewindHooks.canonicalShuffledList(
                (Collection) m.entrySet(), m.getClass().getSimpleName() + ".copy");
        LinkedHashMap<Object, Object> out = new LinkedHashMap<Object, Object>(Math.max(16, entries.size() * 2));
        for (int i = 0; i < entries.size(); i++) {
            Map.Entry<?, ?> e = entries.get(i);
            out.put(e.getKey(), e.getValue());
        }
        return out;
    }

    // ---- toString sinks ----

    /**
     * Replacement for {@code invokevirtual/invokeinterface X.toString()} where X is Object or a JDK container
     * type. Throws NullPointerException on a null receiver, exactly like the original call.
     */
    public static String objectToString(Object o) {
        if (RewindScheduler.isCollectionShuffleActive()) {
            String rendered = renderIfShuffled(o);
            if (rendered != null) {
                return rendered;
            }
        }
        return o.toString();
    }

    /**
     * Pre-hook on the argument of {@code String.valueOf(Object)}, {@code Objects.toString(Object)},
     * {@code StringBuilder/StringBuffer.append(Object)}: returns the shuffled rendering (a String, which the
     * original method then prints verbatim) when the argument needs shuffling, else the argument unchanged
     * (so {@code null} still prints "null").
     */
    public static Object valueOfArg(Object o) {
        if (o == null || !RewindScheduler.isCollectionShuffleActive()) {
            return o;
        }
        String rendered = renderIfShuffled(o);
        return rendered != null ? rendered : o;
    }

    /**
     * Returns the JDK-formatted rendering of {@code o} with every reachable unordered JDK container in the
     * recorded shuffled order, or {@code null} when {@code o}'s own toString should run (not an exact JDK
     * container, or nothing to shuffle). Callers check {@link RewindScheduler#isCollectionShuffleActive()}.
     */
    static String renderIfShuffled(Object o) {
        if (o == null || !needsRender(o, 0)) {
            return null;
        }
        StringBuilder sb = new StringBuilder();
        render(o, sb, 0);
        return sb.toString();
    }

    /** Same class list as RewindHooks.isUnorderedCollection (private there). */
    static boolean isUnorderedCollection(Collection<?> col) {
        if (col == null) {
            return false;
        }
        Class<?> cls = col.getClass();
        if (cls == java.util.HashSet.class) {
            return true;
        }
        String name = cls.getName();
        return "java.util.HashMap$KeySet".equals(name)
                || "java.util.HashMap$EntrySet".equals(name)
                || "java.util.HashMap$Values".equals(name)
                || "java.util.IdentityHashMap$KeySet".equals(name)
                || "java.util.IdentityHashMap$EntrySet".equals(name)
                || "java.util.IdentityHashMap$Values".equals(name)
                || "java.util.WeakHashMap$KeySet".equals(name)
                || "java.util.WeakHashMap$EntrySet".equals(name)
                || "java.util.WeakHashMap$Values".equals(name)
                || "java.util.Hashtable$KeySet".equals(name)
                || "java.util.Hashtable$EntrySet".equals(name)
                || "java.util.Hashtable$ValueCollection".equals(name)
                || "java.util.concurrent.ConcurrentHashMap$KeySetView".equals(name)
                || "java.util.concurrent.ConcurrentHashMap$EntrySetView".equals(name)
                || "java.util.concurrent.ConcurrentHashMap$ValuesView".equals(name)
                || name.startsWith("java.util.ImmutableCollections$Set")
                || name.startsWith("java.util.ImmutableCollections$Map");
    }

    private static boolean isUnorderedContainer(Object o) {
        if (o instanceof Map<?, ?>) {
            return RewindHooks.isUnorderedMap((Map<?, ?>) o);
        }
        return o instanceof Collection<?> && isUnorderedCollection((Collection<?>) o);
    }

    /** Exact order-preserving JDK containers that use the AbstractMap / AbstractCollection format. */
    private static boolean isOrderedJdkContainer(Object o) {
        Class<?> cls = o.getClass();
        if (cls == ArrayList.class || cls == LinkedList.class || cls == LinkedHashMap.class
                || cls == TreeMap.class || cls == LinkedHashSet.class || cls == TreeSet.class
                || cls == ArrayDeque.class || cls == Vector.class) {
            return true;
        }
        String n = cls.getName();
        // Collections$Unmodifiable*/Synchronized* are deliberately absent: they delegate toString to a backing
        // object whose class (possibly a user type with its own toString) is not visible here.
        return "java.util.Arrays$ArrayList".equals(n)
                || n.startsWith("java.util.Collections$Singleton")
                || n.startsWith("java.util.Collections$Empty")
                || n.startsWith("java.util.ImmutableCollections$List");
    }

    private static boolean isJdkEntry(Object o) {
        return o instanceof Map.Entry<?, ?> && o.getClass().getName().startsWith("java.util.");
    }

    private static boolean needsRender(Object o, int depth) {
        if (o == null || depth > MAX_RENDER_DEPTH) {
            return false;
        }
        boolean unordered = isUnorderedContainer(o);
        if (unordered) {
            if (o instanceof Map<?, ?> ? ((Map<?, ?>) o).size() > 1 : ((Collection<?>) o).size() > 1) {
                return true;
            }
        } else if (isJdkEntry(o)) {
            Map.Entry<?, ?> e = (Map.Entry<?, ?>) o;
            return needsRender(e.getKey(), depth + 1) || needsRender(e.getValue(), depth + 1);
        } else if (!isOrderedJdkContainer(o)) {
            return false;
        }
        if (o instanceof Map<?, ?>) {
            for (Map.Entry<?, ?> e : ((Map<?, ?>) o).entrySet()) {
                Object k = e.getKey();
                Object v = e.getValue();
                if ((k != o && needsRender(k, depth + 1)) || (v != o && needsRender(v, depth + 1))) {
                    return true;
                }
            }
            return false;
        }
        if (o instanceof Collection<?>) {
            for (Object e : (Collection<?>) o) {
                if (e != o && needsRender(e, depth + 1)) {
                    return true;
                }
            }
        }
        return false;
    }

    @SuppressWarnings({"unchecked", "rawtypes"})
    private static void render(Object o, StringBuilder sb, int depth) {
        if (depth > MAX_RENDER_DEPTH) {
            sb.append(String.valueOf(o));
            return;
        }
        if (o instanceof Map<?, ?>) {
            Map<?, ?> m = (Map<?, ?>) o;
            Collection<Map.Entry<?, ?>> entries = (Collection) m.entrySet();
            if (isUnorderedContainer(o)) {
                entries = RewindHooks.canonicalShuffledList(entries, m.getClass().getSimpleName() + ".toString");
            }
            Iterator<Map.Entry<?, ?>> it = entries.iterator();
            if (!it.hasNext()) {
                sb.append("{}");
                return;
            }
            sb.append('{');
            for (;;) {
                Map.Entry<?, ?> e = it.next();
                Object k = e.getKey();
                Object v = e.getValue();
                renderChild(k, o, "(this Map)", sb, depth);
                sb.append('=');
                renderChild(v, o, "(this Map)", sb, depth);
                if (!it.hasNext()) {
                    sb.append('}');
                    return;
                }
                sb.append(',').append(' ');
            }
        }
        if (o instanceof Collection<?>) {
            Collection<Object> c = (Collection<Object>) o;
            Collection<Object> elems = c;
            if (isUnorderedContainer(o)) {
                elems = RewindHooks.canonicalShuffledList(c, c.getClass().getSimpleName() + ".toString");
            }
            Iterator<Object> it = elems.iterator();
            if (!it.hasNext()) {
                sb.append("[]");
                return;
            }
            sb.append('[');
            for (;;) {
                renderChild(it.next(), o, "(this Collection)", sb, depth);
                if (!it.hasNext()) {
                    sb.append(']');
                    return;
                }
                sb.append(',').append(' ');
            }
        }
        if (isJdkEntry(o)) {
            Map.Entry<?, ?> e = (Map.Entry<?, ?>) o;
            renderChild(e.getKey(), null, null, sb, depth);
            sb.append('=');
            renderChild(e.getValue(), null, null, sb, depth);
            return;
        }
        sb.append(String.valueOf(o));
    }

    private static void renderChild(Object child, Object self, String selfText, StringBuilder sb, int depth) {
        if (self != null && child == self) {
            sb.append(selfText);
        } else if (child != null && needsRender(child, depth + 1)) {
            render(child, sb, depth + 1);
        } else {
            sb.append(String.valueOf(child));
        }
    }

    // ---- Reflection sinks missing from the RewindHooks.afterClassGet* set ----

    private static <T> T[] shuffleArray(T[] arr, Comparator<? super T> canonical, String kind) {
        if (!RewindScheduler.isCollectionShuffleActive() || arr == null || arr.length <= 1) {
            return arr;
        }
        Arrays.sort(arr, canonical);
        RewindScheduler sched = RewindScheduler.current();
        if (sched != null) {
            sched.shuffleCollection(Arrays.asList(arr), kind, RewindLoc.consume());
        }
        return arr;
    }

    private static String constructorKey(Constructor<?> c) {
        StringBuilder sb = new StringBuilder(c.getDeclaringClass().getName()).append('(');
        Class<?>[] params = c.getParameterTypes();
        for (int i = 0; i < params.length; i++) {
            if (i > 0) {
                sb.append(',');
            }
            sb.append(params[i].getName());
        }
        return sb.append(')').toString();
    }

    private static final Comparator<Constructor<?>> CONSTRUCTOR_ORDER = new Comparator<Constructor<?>>() {
        @Override
        public int compare(Constructor<?> a, Constructor<?> b) {
            return constructorKey(a).compareTo(constructorKey(b));
        }
    };

    /**
     * {@code Class.getConstructors()}: documented as "in no particular order", like getDeclaredConstructors.
     * getAnnotations/getDeclaredAnnotations/getClasses/getDeclaredClasses are deliberately NOT shuffled:
     * frameworks rely on annotation declaration order in practice (JUnit 5 @ExtendWith registration order,
     * first-wins annotation merging), so shuffling them would produce failures that are not flaky-test findings.
     */
    public static Constructor<?>[] afterClassGetConstructors(Constructor<?>[] ctors) {
        return shuffleArray(ctors, CONSTRUCTOR_ORDER, "Class.getConstructors");
    }
}
