package dev.rewind.agent;

import org.junit.jupiter.api.Test;
import org.objectweb.asm.Opcodes;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertTrue;

/** F-PREEMPT-13: transform-time matcher for collection-shuffle sinks. */
public class ShuffleSinkRewritesTest {

    private static ShuffleSinkRewrites.Sink pre(int opcode, String owner, String name, String desc, String hook) {
        ShuffleSinkRewrites.Sink s = ShuffleSinkRewrites.match(opcode, owner, name, desc);
        assertNotNull(s, owner + "." + name + desc);
        assertEquals(ShuffleSinkRewrites.PRE, s.kind);
        assertEquals(hook, s.hook);
        return s;
    }

    @Test
    void copyAndBulkSinksArePreHooksOnTheTopArgument() {
        String colCtor = "(Ljava/util/Collection;)V";
        for (String owner : new String[]{"java/util/ArrayList", "java/util/LinkedList", "java/util/ArrayDeque",
                "java/util/Vector", "java/util/LinkedHashSet", "java/util/concurrent/CopyOnWriteArrayList",
                "java/util/concurrent/ConcurrentLinkedQueue", "java/util/concurrent/ConcurrentLinkedDeque",
                "java/util/concurrent/LinkedBlockingQueue", "java/util/concurrent/LinkedBlockingDeque"}) {
            ShuffleSinkRewrites.Sink s = pre(Opcodes.INVOKESPECIAL, owner, "<init>", colCtor, "copySource");
            assertEquals("(Ljava/util/Collection;)Ljava/util/Collection;", s.descriptor);
        }
        // Unordered targets and sorted targets do not need an ordered source.
        assertNull(ShuffleSinkRewrites.match(Opcodes.INVOKESPECIAL, "java/util/HashSet", "<init>", colCtor));
        assertNull(ShuffleSinkRewrites.match(Opcodes.INVOKESPECIAL, "java/util/TreeSet", "<init>", colCtor));
        pre(Opcodes.INVOKEINTERFACE, "java/util/List", "addAll", "(Ljava/util/Collection;)Z", "copySource");
        pre(Opcodes.INVOKEINTERFACE, "java/util/List", "addAll", "(ILjava/util/Collection;)Z", "copySource");
        pre(Opcodes.INVOKEVIRTUAL, "java/util/ArrayList", "addAll", "(Ljava/util/Collection;)Z", "copySource");
        assertNull(ShuffleSinkRewrites.match(Opcodes.INVOKEVIRTUAL, "com/example/MyList", "addAll",
                "(Ljava/util/Collection;)Z"));
        pre(Opcodes.INVOKESPECIAL, "java/util/LinkedHashMap", "<init>", "(Ljava/util/Map;)V", "copyMapSource");
        assertNull(ShuffleSinkRewrites.match(Opcodes.INVOKESPECIAL, "java/util/HashMap", "<init>",
                "(Ljava/util/Map;)V"));
        pre(Opcodes.INVOKEINTERFACE, "java/util/Map", "putAll", "(Ljava/util/Map;)V", "copyMapSource");
        pre(Opcodes.INVOKESTATIC, "java/lang/String", "join",
                "(Ljava/lang/CharSequence;Ljava/lang/Iterable;)Ljava/lang/String;", "joinSource");
        assertNull(ShuffleSinkRewrites.match(Opcodes.INVOKESTATIC, "java/lang/String", "join",
                "(Ljava/lang/CharSequence;[Ljava/lang/CharSequence;)Ljava/lang/String;"));
        pre(Opcodes.INVOKESTATIC, "java/util/List", "copyOf", "(Ljava/util/Collection;)Ljava/util/List;",
                "copySource");
    }

    @Test
    void stringSinksAndReflection() {
        pre(Opcodes.INVOKESTATIC, "java/lang/String", "valueOf", "(Ljava/lang/Object;)Ljava/lang/String;",
                "valueOfArg");
        pre(Opcodes.INVOKESTATIC, "java/util/Objects", "toString", "(Ljava/lang/Object;)Ljava/lang/String;",
                "valueOfArg");
        pre(Opcodes.INVOKEVIRTUAL, "java/lang/StringBuilder", "append",
                "(Ljava/lang/Object;)Ljava/lang/StringBuilder;", "valueOfArg");
        pre(Opcodes.INVOKEVIRTUAL, "java/lang/StringBuffer", "append",
                "(Ljava/lang/Object;)Ljava/lang/StringBuffer;", "valueOfArg");
        assertNull(ShuffleSinkRewrites.match(Opcodes.INVOKEVIRTUAL, "java/lang/StringBuilder", "append",
                "(Ljava/lang/String;)Ljava/lang/StringBuilder;"));
        assertNull(ShuffleSinkRewrites.match(Opcodes.INVOKESTATIC, "java/util/Objects", "toString",
                "(Ljava/lang/Object;Ljava/lang/String;)Ljava/lang/String;"));

        ShuffleSinkRewrites.Sink ctors = ShuffleSinkRewrites.match(Opcodes.INVOKEVIRTUAL, "java/lang/Class",
                "getConstructors", "()[Ljava/lang/reflect/Constructor;");
        assertNotNull(ctors);
        assertEquals(ShuffleSinkRewrites.POST, ctors.kind);
        assertEquals("afterClassGetConstructors", ctors.hook);
        // Deliberately not shuffled: frameworks rely on annotation / member-class declaration order.
        assertNull(ShuffleSinkRewrites.match(Opcodes.INVOKEVIRTUAL, "java/lang/Class", "getAnnotations",
                "()[Ljava/lang/annotation/Annotation;"));
        assertNull(ShuffleSinkRewrites.match(Opcodes.INVOKEVIRTUAL, "java/lang/Class", "getDeclaredClasses",
                "()[Ljava/lang/Class;"));

        assertTrue(ShuffleSinkRewrites.isToStringSink(Opcodes.INVOKEVIRTUAL, "java/lang/Object", "toString",
                "()Ljava/lang/String;"));
        assertTrue(ShuffleSinkRewrites.isToStringSink(Opcodes.INVOKEINTERFACE, "java/util/Map", "toString",
                "()Ljava/lang/String;"));
        assertTrue(ShuffleSinkRewrites.isToStringSink(Opcodes.INVOKEVIRTUAL, "java/util/HashMap", "toString",
                "()Ljava/lang/String;"));
        assertFalse(ShuffleSinkRewrites.isToStringSink(Opcodes.INVOKESPECIAL, "java/lang/Object", "toString",
                "()Ljava/lang/String;"));
        assertFalse(ShuffleSinkRewrites.isToStringSink(Opcodes.INVOKEVIRTUAL, "com/example/MyMap", "toString",
                "()Ljava/lang/String;"));
        assertFalse(ShuffleSinkRewrites.isToStringSink(Opcodes.INVOKEVIRTUAL, "java/lang/StringBuilder",
                "toString", "()Ljava/lang/String;"));
    }
}
