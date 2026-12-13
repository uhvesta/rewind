package dev.rewind.rt;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertNotSame;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertSame;
import static org.junit.jupiter.api.Assertions.assertTrue;

import java.io.ByteArrayOutputStream;
import java.io.InputStream;
import java.lang.reflect.Field;
import java.util.HashMap;
import java.util.Map;
import java.util.logging.Logger;
import java.util.regex.Pattern;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;

/**
 * F-RTSOUND-06 (A2:WARM-07/08, A1:WW-02/03): the warm runner reuses one loader across runs when
 * {@link RewindStaticUndoLog#rollbackEpoch()} says the statics were restored. That answer must be {@code false}
 * whenever a static can carry state the binding rollback does not undo, and restores must hit the class that
 * was actually written, not a same-named class of another loader.
 */
@Timeout(20)
class StaticUndoSoundnessRtTest {

    private static final String PREFIX = "dev/rewind/rt/StaticUndoSoundnessRtTest$";

    public static final class MapHolder {
        static Map<String, String> cache = new HashMap<>();
    }

    public static final class PrimHolder {
        static int count = 1;
        static long total = 2L;
        static boolean flag = false;
        static String label = "orig";
    }

    public static final class ArrayHolder {
        static int[] ints = new int[] {1};
    }

    public static final class ImmutableHolder {
        static Pattern pattern = Pattern.compile("a");
        static Logger log = Logger.getLogger("rewind.static.undo.test");
    }

    public static class Base {
        static int x = 1;
        static int y = 1;
    }

    public static class Sub extends Base {
        static int y = 10;
    }

    /** Defined twice, by two throwaway loaders, from its own class-file bytes. */
    public static final class Cell {
        public static int value = 1;
    }

    @BeforeEach
    @AfterEach
    void reset() {
        RewindStaticUndoLog.resetForTest();
        MapHolder.cache = new HashMap<>();
        PrimHolder.count = 1;
        PrimHolder.total = 2L;
        PrimHolder.flag = false;
        PrimHolder.label = "orig";
        ArrayHolder.ints = new int[] {1};
        Base.x = 1;
        Base.y = 1;
        Sub.y = 10;
    }

    // (a) WARM-07 / WW-03: a static Map's contents survive a binding rollback, so reuse must be refused.
    @Test
    void mutableMapStaticRefusesLoaderReuseAndNamesTheField() {
        int slot = RewindStaticUndoLog.registerStaticField(PREFIX + "MapHolder", "cache", "Ljava/util/Map;");
        Map<String, String> original = MapHolder.cache;
        RewindStaticUndoLog.beginEpoch();
        original.put("tenant", "previous-run");
        RewindStaticUndoLog.onBeforePutStatic(MapHolder.class, slot);
        MapHolder.cache = new HashMap<>();

        assertFalse(RewindStaticUndoLog.rollbackEpoch(), "a static Map must not be treated as restorable");
        assertSame(original, MapHolder.cache, "the binding itself is still restored");
        String reason = RewindStaticUndoLog.getRetireReason();
        assertNotNull(reason);
        assertTrue(reason.contains("MapHolder.cache") && reason.contains("Ljava/util/Map;"), reason);
        assertEquals(1, RewindStaticUndoLog.getRetiredGenerations());
        assertNull(RewindStaticUndoLog.cachedOwnerClassForTest(slot), "a retired generation must not stay pinned");

        // Sticky: the next generation still cannot be reused (it may load the class from the bytecode cache
        // without re-registering the field).
        RewindStaticUndoLog.beginEpoch();
        assertFalse(RewindStaticUndoLog.rollbackEpoch());
        assertEquals(2, RewindStaticUndoLog.getRetiredGenerations());
    }

    // (b) The optimisation stays for primitives and String.
    @Test
    void primitiveAndStringStaticsRollBackCleanly() {
        int sCount = RewindStaticUndoLog.registerStaticField(PREFIX + "PrimHolder", "count", "I");
        int sTotal = RewindStaticUndoLog.registerStaticField(PREFIX + "PrimHolder", "total", "J");
        int sFlag = RewindStaticUndoLog.registerStaticField(PREFIX + "PrimHolder", "flag", "Z");
        int sLabel = RewindStaticUndoLog.registerStaticField(PREFIX + "PrimHolder", "label", "Ljava/lang/String;");
        for (int run = 0; run < 3; run++) {
            RewindStaticUndoLog.beginEpoch();
            RewindStaticUndoLog.onBeforePutStatic(PrimHolder.class, sCount);
            PrimHolder.count = 40 + run;
            RewindStaticUndoLog.onBeforePutStatic(PrimHolder.class, sTotal);
            PrimHolder.total = 99L;
            RewindStaticUndoLog.onBeforePutStatic(PrimHolder.class, sFlag);
            PrimHolder.flag = true;
            RewindStaticUndoLog.onBeforePutStatic(PrimHolder.class, sLabel);
            PrimHolder.label = "dirty-" + run;
            assertTrue(RewindStaticUndoLog.rollbackEpoch(), "run " + run);
            assertEquals(1, PrimHolder.count);
            assertEquals(2L, PrimHolder.total);
            assertFalse(PrimHolder.flag);
            assertEquals("orig", PrimHolder.label);
        }
        assertNull(RewindStaticUndoLog.getRetireReason());
        assertEquals(0, RewindStaticUndoLog.getRetiredGenerations());
        assertFalse(RewindStaticUndoLog.hasUnsafeClass());
    }

    // (c) WARM-08 / WW-02: the same owner#field from two loaders; the restore must hit the class that was written.
    @Test
    void sameClassNameInTwoLoadersRestoresTheWrittenClass() throws Exception {
        Class<?> cellA = defineCellInFreshLoader();
        Class<?> cellB = defineCellInFreshLoader();
        assertNotSame(cellA, cellB);
        assertNotSame(cellA.getClassLoader(), cellB.getClassLoader());
        Field a = cellA.getField("value");
        Field b = cellB.getField("value");
        int slot = RewindStaticUndoLog.registerStaticField(PREFIX + "Cell", "value", "I");
        assertEquals(slot, RewindStaticUndoLog.registerStaticField(PREFIX + "Cell", "value", "I"));

        RewindStaticUndoLog.beginEpoch();
        RewindStaticUndoLog.onBeforePutStatic(cellA, slot);
        a.setInt(null, 5);
        assertTrue(RewindStaticUndoLog.rollbackEpoch());
        assertEquals(1, a.getInt(null));

        a.setInt(null, 7); // outside any epoch: loader A's state is no longer ours to touch
        RewindStaticUndoLog.beginEpoch();
        RewindStaticUndoLog.onBeforePutStatic(cellB, slot);
        b.setInt(null, 9);
        assertTrue(RewindStaticUndoLog.rollbackEpoch());
        assertEquals(1, b.getInt(null), "loader B's field must be restored");
        assertEquals(7, a.getInt(null), "loader A's field must be left alone");
        assertSame(cellB, RewindStaticUndoLog.cachedOwnerClassForTest(slot),
                "the slot must no longer reference loader A's class");

        // Both loaders writing in one epoch: both are restored.
        a.setInt(null, 1);
        RewindStaticUndoLog.beginEpoch();
        RewindStaticUndoLog.onBeforePutStatic(cellA, slot);
        a.setInt(null, 3);
        RewindStaticUndoLog.onBeforePutStatic(cellB, slot);
        b.setInt(null, 4);
        RewindStaticUndoLog.onBeforePutStatic(cellA, slot);
        a.setInt(null, 6);
        assertTrue(RewindStaticUndoLog.rollbackEpoch());
        assertEquals(1, a.getInt(null));
        assertEquals(1, b.getInt(null));
    }

    // WW-02: Sub#x resolves to Base.x, so two slots alias one field; the oldest record must win.
    @Test
    void aliasedHierarchySlotsRestoreThePreEpochValue() {
        int baseX = RewindStaticUndoLog.registerStaticField(PREFIX + "Base", "x", "I");
        int subX = RewindStaticUndoLog.registerStaticField(PREFIX + "Sub", "x", "I");
        int baseY = RewindStaticUndoLog.registerStaticField(PREFIX + "Base", "y", "I");
        int subY = RewindStaticUndoLog.registerStaticField(PREFIX + "Sub", "y", "I");
        RewindStaticUndoLog.beginEpoch();
        RewindStaticUndoLog.onBeforePutStatic(Base.class, baseX);
        Base.x = 2;
        RewindStaticUndoLog.onBeforePutStatic(Sub.class, subX);
        Base.x = 3;
        RewindStaticUndoLog.onBeforePutStatic(Sub.class, subY);
        Sub.y = 20;
        RewindStaticUndoLog.onBeforePutStatic(Base.class, baseY);
        Base.y = 2;
        assertTrue(RewindStaticUndoLog.rollbackEpoch());
        assertEquals(1, Base.x, "aliased slots must restore the value from before the epoch");
        assertEquals(1, Base.y);
        assertEquals(10, Sub.y, "a hiding field is restored independently");
    }

    // (d) Arrays are always mutable.
    @Test
    void arrayStaticRefusesLoaderReuse() {
        int slot = RewindStaticUndoLog.registerStaticField(PREFIX + "ArrayHolder", "ints", "[I");
        RewindStaticUndoLog.beginEpoch();
        ArrayHolder.ints[0] = 42;
        RewindStaticUndoLog.onBeforePutStatic(ArrayHolder.class, slot);
        ArrayHolder.ints = new int[] {2};
        assertFalse(RewindStaticUndoLog.rollbackEpoch());
        String reason = RewindStaticUndoLog.getRetireReason();
        assertTrue(reason != null && reason.contains("ArrayHolder.ints") && reason.contains("[I"), reason);

        RewindStaticUndoLog.resetForTest();
        RewindStaticUndoLog.registerStaticField(PREFIX + "ArrayHolder", "names", "[Ljava/lang/String;");
        RewindStaticUndoLog.beginEpoch();
        assertFalse(RewindStaticUndoLog.rollbackEpoch());
    }

    // (e) Allow-listed immutable / stateless-by-contract types keep the loader reusable.
    @Test
    void allowListedStaticsStayReusable() {
        int sPattern = RewindStaticUndoLog.registerStaticField(
                PREFIX + "ImmutableHolder", "pattern", "Ljava/util/regex/Pattern;");
        int sLog = RewindStaticUndoLog.registerStaticField(
                PREFIX + "ImmutableHolder", "log", "Ljava/util/logging/Logger;");
        RewindStaticUndoLog.registerStaticField(PREFIX + "ImmutableHolder", "slf4j", "Lorg/slf4j/Logger;");
        Pattern p = ImmutableHolder.pattern;
        Logger l = ImmutableHolder.log;
        RewindStaticUndoLog.beginEpoch();
        RewindStaticUndoLog.onBeforePutStatic(ImmutableHolder.class, sPattern);
        ImmutableHolder.pattern = Pattern.compile("b");
        RewindStaticUndoLog.onBeforePutStatic(ImmutableHolder.class, sLog);
        ImmutableHolder.log = Logger.getLogger("rewind.static.undo.other");
        assertTrue(RewindStaticUndoLog.rollbackEpoch());
        assertSame(p, ImmutableHolder.pattern);
        assertSame(l, ImmutableHolder.log);
        assertNull(RewindStaticUndoLog.getRetireReason());
    }

    // Descriptor classification, including the unknown-type default.
    @Test
    void descriptorClassification() {
        assertTrue(RewindStaticUndoLog.isKnownImmutableDescriptor("I"));
        assertTrue(RewindStaticUndoLog.isKnownImmutableDescriptor("Ljava/lang/Integer;"));
        assertTrue(RewindStaticUndoLog.isKnownImmutableDescriptor("Ljava/time/Instant;"));
        assertFalse(RewindStaticUndoLog.isKnownImmutableDescriptor("[Ljava/lang/String;"));
        assertFalse(RewindStaticUndoLog.isKnownImmutableDescriptor("Ljava/lang/Object;"));
        assertFalse(RewindStaticUndoLog.isKnownImmutableDescriptor("Ljava/util/List;"));
        assertFalse(RewindStaticUndoLog.isKnownImmutableDescriptor("Ljava/util/concurrent/atomic/AtomicInteger;"));
        assertFalse(RewindStaticUndoLog.isKnownImmutableDescriptor("Lcom/example/Singleton;"));
        assertFalse(RewindStaticUndoLog.isKnownImmutableDescriptor("V"));

        // A clinit-only field (no slot) can be classified too.
        RewindStaticUndoLog.classifyStaticField(PREFIX + "MapHolder", "registry", "Ljava/util/Map;");
        assertTrue(RewindStaticUndoLog.hasUnsafeClass());
    }

    // requireRetire is one-shot, unlike the unsafe flag.
    @Test
    void requireRetireRefusesReuseOnce() {
        RewindStaticUndoLog.requireRetire("transform configuration changed");
        RewindStaticUndoLog.beginEpoch();
        assertFalse(RewindStaticUndoLog.rollbackEpoch());
        assertEquals("transform configuration changed", RewindStaticUndoLog.getRetireReason());
        RewindStaticUndoLog.beginEpoch();
        assertTrue(RewindStaticUndoLog.rollbackEpoch());
        assertEquals(1, RewindStaticUndoLog.getRetiredGenerations());
    }

    private static Class<?> defineCellInFreshLoader() throws Exception {
        final String binaryName = Cell.class.getName();
        final byte[] bytes;
        try (InputStream in = StaticUndoSoundnessRtTest.class.getResourceAsStream(
                "StaticUndoSoundnessRtTest$Cell.class")) {
            assertNotNull(in, "Cell class file");
            ByteArrayOutputStream out = new ByteArrayOutputStream();
            byte[] buf = new byte[4096];
            int n;
            while ((n = in.read(buf)) > 0) {
                out.write(buf, 0, n);
            }
            bytes = out.toByteArray();
        }
        ClassLoader loader = new ClassLoader(null) {
            @Override
            protected Class<?> findClass(String name) throws ClassNotFoundException {
                if (binaryName.equals(name)) {
                    return defineClass(name, bytes, 0, bytes.length);
                }
                throw new ClassNotFoundException(name);
            }
        };
        return Class.forName(binaryName, true, loader);
    }
}
