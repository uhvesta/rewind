package dev.rewind.agent;

import org.objectweb.asm.Opcodes;

import java.util.Arrays;
import java.util.Collections;
import java.util.HashSet;
import java.util.Set;

/**
 * Transform-time matcher for collection-shuffle "sinks" (F-PREEMPT-13): JDK methods that iterate an
 * unordered container internally on behalf of the caller, so the call-site iteration rewrites in
 * {@code RewindClassTransformer.tryRewriteCollectionShuffle} never see them.
 *
 * <p>Like the existing collection-shuffle rewrites, these hooks are emitted unconditionally; the
 * runtime hooks in {@code dev.rewind.rt.RewindShuffleSinks} early-out when shuffle is inactive.
 */
final class ShuffleSinkRewrites {

    static final String SINKS = "dev/rewind/rt/RewindShuffleSinks";

    /** Emit the hook, then the original instruction (the hook rewrites the top-of-stack argument). */
    static final int PRE = 1;
    /** Emit the original instruction, then the hook (the hook filters the returned array). */
    static final int POST = 2;

    static final class Sink {
        final int kind;
        final String hook;
        final String descriptor;

        Sink(int kind, String hook, String descriptor) {
            this.kind = kind;
            this.hook = hook;
            this.descriptor = descriptor;
        }
    }

    private static final String COLLECTION_DESC = "(Ljava/util/Collection;)Ljava/util/Collection;";
    private static final String MAP_DESC = "(Ljava/util/Map;)Ljava/util/Map;";
    private static final String OBJECT_DESC = "(Ljava/lang/Object;)Ljava/lang/Object;";

    private static final Sink COPY = new Sink(PRE, "copySource", COLLECTION_DESC);
    private static final Sink COPY_MAP = new Sink(PRE, "copyMapSource", MAP_DESC);
    private static final Sink JOIN = new Sink(PRE, "joinSource", "(Ljava/lang/Iterable;)Ljava/lang/Iterable;");
    private static final Sink VALUE_OF = new Sink(PRE, "valueOfArg", OBJECT_DESC);

    private static Set<String> set(String... items) {
        return Collections.unmodifiableSet(new HashSet<String>(Arrays.asList(items)));
    }

    /** Order-preserving JDK collections whose copy constructor / addAll keeps the argument's order. */
    private static final Set<String> COPY_CTOR_OWNERS = set(
            "java/util/ArrayList",
            "java/util/LinkedList",
            "java/util/ArrayDeque",
            "java/util/Vector",
            "java/util/LinkedHashSet",
            "java/util/concurrent/CopyOnWriteArrayList",
            "java/util/concurrent/ConcurrentLinkedQueue",
            "java/util/concurrent/ConcurrentLinkedDeque",
            "java/util/concurrent/LinkedBlockingQueue",
            "java/util/concurrent/LinkedBlockingDeque"
    );

    private static final Set<String> ADD_ALL_OWNERS = set(
            "java/util/Collection",
            "java/util/List",
            "java/util/Set",
            "java/util/Queue",
            "java/util/Deque",
            "java/util/AbstractCollection",
            "java/util/AbstractList",
            "java/util/AbstractSet",
            "java/util/HashSet",
            "java/util/ArrayList",
            "java/util/LinkedList",
            "java/util/ArrayDeque",
            "java/util/Vector",
            "java/util/LinkedHashSet",
            "java/util/concurrent/CopyOnWriteArrayList",
            "java/util/concurrent/ConcurrentLinkedQueue",
            "java/util/concurrent/ConcurrentLinkedDeque",
            "java/util/concurrent/LinkedBlockingQueue",
            "java/util/concurrent/LinkedBlockingDeque",
            "java/util/concurrent/BlockingQueue",
            "java/util/concurrent/BlockingDeque"
    );

    private static final Set<String> PUT_ALL_OWNERS = set(
            "java/util/Map",
            "java/util/AbstractMap",
            "java/util/HashMap",
            "java/util/LinkedHashMap",
            "java/util/TreeMap",
            "java/util/SortedMap",
            "java/util/NavigableMap",
            "java/util/Hashtable",
            "java/util/concurrent/ConcurrentMap",
            "java/util/concurrent/ConcurrentHashMap"
    );

    /** Receiver static types whose {@code toString()} is (or may dispatch to) a JDK container toString. */
    private static final Set<String> TO_STRING_OWNERS = set(
            "java/lang/Object",
            "java/lang/Iterable",
            "java/util/Collection",
            "java/util/List",
            "java/util/Set",
            "java/util/SortedSet",
            "java/util/NavigableSet",
            "java/util/Queue",
            "java/util/Deque",
            "java/util/AbstractCollection",
            "java/util/AbstractList",
            "java/util/AbstractSet",
            "java/util/ArrayList",
            "java/util/LinkedList",
            "java/util/ArrayDeque",
            "java/util/Vector",
            "java/util/HashSet",
            "java/util/LinkedHashSet",
            "java/util/TreeSet",
            "java/util/Map",
            "java/util/SortedMap",
            "java/util/NavigableMap",
            "java/util/AbstractMap",
            "java/util/HashMap",
            "java/util/LinkedHashMap",
            "java/util/TreeMap",
            "java/util/IdentityHashMap",
            "java/util/WeakHashMap",
            "java/util/Hashtable",
            "java/util/concurrent/ConcurrentMap",
            "java/util/concurrent/ConcurrentHashMap"
    );

    private ShuffleSinkRewrites() {
    }

    /**
     * Pre/post hooks around an otherwise unchanged call. Returns {@code null} when the call is not a sink.
     * The caller emits {@code PRE} hooks before letting the rest of the visitor handle the original
     * instruction, and {@code POST} hooks after emitting the original instruction itself.
     */
    static Sink match(int opcode, String owner, String name, String descriptor) {
        if (owner == null || name == null || descriptor == null) {
            return null;
        }
        if (opcode == Opcodes.INVOKESPECIAL) {
            if ("<init>".equals(name)) {
                if ("(Ljava/util/Collection;)V".equals(descriptor) && COPY_CTOR_OWNERS.contains(owner)) {
                    return COPY;
                }
                if ("(Ljava/util/Map;)V".equals(descriptor) && "java/util/LinkedHashMap".equals(owner)) {
                    return COPY_MAP;
                }
            }
            return null;
        }
        if (opcode == Opcodes.INVOKESTATIC) {
            if ("java/lang/String".equals(owner)) {
                if ("join".equals(name)
                        && "(Ljava/lang/CharSequence;Ljava/lang/Iterable;)Ljava/lang/String;".equals(descriptor)) {
                    return JOIN;
                }
                if ("valueOf".equals(name) && "(Ljava/lang/Object;)Ljava/lang/String;".equals(descriptor)) {
                    return VALUE_OF;
                }
                return null;
            }
            if ("java/util/Objects".equals(owner)
                    && "toString".equals(name) && "(Ljava/lang/Object;)Ljava/lang/String;".equals(descriptor)) {
                return VALUE_OF;
            }
            if ("java/util/List".equals(owner)
                    && "copyOf".equals(name) && "(Ljava/util/Collection;)Ljava/util/List;".equals(descriptor)) {
                return COPY;
            }
            return null;
        }
        if (opcode != Opcodes.INVOKEVIRTUAL && opcode != Opcodes.INVOKEINTERFACE) {
            return null;
        }
        if ("addAll".equals(name)
                && ("(Ljava/util/Collection;)Z".equals(descriptor) || "(ILjava/util/Collection;)Z".equals(descriptor))
                && ADD_ALL_OWNERS.contains(owner)) {
            return COPY;
        }
        if ("putAll".equals(name) && "(Ljava/util/Map;)V".equals(descriptor) && PUT_ALL_OWNERS.contains(owner)) {
            return COPY_MAP;
        }
        if ("append".equals(name)
                && (("java/lang/StringBuilder".equals(owner)
                        && "(Ljava/lang/Object;)Ljava/lang/StringBuilder;".equals(descriptor))
                || ("java/lang/StringBuffer".equals(owner)
                        && "(Ljava/lang/Object;)Ljava/lang/StringBuffer;".equals(descriptor)))) {
            return VALUE_OF;
        }
        if (opcode == Opcodes.INVOKEVIRTUAL && "java/lang/Class".equals(owner)) {
            if ("getConstructors".equals(name) && "()[Ljava/lang/reflect/Constructor;".equals(descriptor)) {
                return new Sink(POST, "afterClassGetConstructors",
                        "([Ljava/lang/reflect/Constructor;)[Ljava/lang/reflect/Constructor;");
            }
            // getAnnotations/getDeclaredAnnotations/getClasses/getDeclaredClasses deliberately not shuffled
            // (framework-relied declaration order; see RewindShuffleSinks.afterClassGetConstructors).
        }
        return null;
    }

    /**
     * {@code X.toString()} on Object or a JDK container static type: replaced by
     * {@code RewindShuffleSinks.objectToString(Object)String}. Must be checked after the shadow-lock
     * rewrite, which routes container toString through {@code RewindCollectionHooks.objectToString}
     * (itself shuffle-aware) when it applies.
     */
    static boolean isToStringSink(int opcode, String owner, String name, String descriptor) {
        return (opcode == Opcodes.INVOKEVIRTUAL || opcode == Opcodes.INVOKEINTERFACE)
                && "toString".equals(name)
                && "()Ljava/lang/String;".equals(descriptor)
                && TO_STRING_OWNERS.contains(owner);
    }
}
