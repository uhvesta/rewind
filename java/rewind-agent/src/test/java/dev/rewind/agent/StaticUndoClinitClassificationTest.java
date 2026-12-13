package dev.rewind.agent;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertTrue;
import static org.objectweb.asm.Opcodes.ACC_FINAL;
import static org.objectweb.asm.Opcodes.ACC_PUBLIC;
import static org.objectweb.asm.Opcodes.ACC_STATIC;
import static org.objectweb.asm.Opcodes.ALOAD;
import static org.objectweb.asm.Opcodes.DUP;
import static org.objectweb.asm.Opcodes.GETSTATIC;
import static org.objectweb.asm.Opcodes.ILOAD;
import static org.objectweb.asm.Opcodes.INVOKEINTERFACE;
import static org.objectweb.asm.Opcodes.INVOKESPECIAL;
import static org.objectweb.asm.Opcodes.IRETURN;
import static org.objectweb.asm.Opcodes.ARETURN;
import static org.objectweb.asm.Opcodes.NEW;
import static org.objectweb.asm.Opcodes.POP;
import static org.objectweb.asm.Opcodes.PUTSTATIC;
import static org.objectweb.asm.Opcodes.RETURN;
import static org.objectweb.asm.Opcodes.V1_8;

import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindStaticUndoLog;
import java.lang.reflect.Method;
import java.nio.file.Path;
import java.util.Collections;
import java.util.HashMap;
import java.util.Map;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.MethodVisitor;

/**
 * F-RTSOUND-06 (A2:WARM-07, A1:WW-03): the PUTSTATIC undo barrier never sees a static that is only assigned in
 * {@code <clinit>}, such as {@code static final Map CACHE = new HashMap<>()}. Its contents survive a rollback, so
 * transforming such a class with the undo log on must make {@link RewindStaticUndoLog#rollbackEpoch()} refuse
 * loader reuse. Classes whose statics are primitives or Strings must stay reusable.
 */
@Timeout(30)
class StaticUndoClinitClassificationTest {

    private static final String[] PROPS = {
            "rewind.bytecodeCacheDir", "rewind.bytecodeCache", "rewind.jarCacheDir",
            "rewind.granularity", "rewind.staleReads", "rewind.lineSteps", "rewind.staticUndoLog",
            "rewind.classSummaryFile", "rewind.targetBciSet"
    };

    private static final String MAP_CLASS = "rtsound06/ClinitMap";
    private static final String PRIM_CLASS = "rtsound06/ClinitPrims";

    private final Map<String, String> savedProps = new HashMap<>();

    private static final class ByteArrayClassLoader extends ClassLoader {
        ByteArrayClassLoader(ClassLoader parent) {
            super(parent);
        }

        Class<?> define(String binaryName, byte[] bytes) {
            return defineClass(binaryName, bytes, 0, bytes.length);
        }
    }

    @BeforeEach
    void saveAndReset() {
        for (String p : PROPS) {
            savedProps.put(p, System.getProperty(p));
            System.clearProperty(p);
        }
        resetAll();
    }

    @AfterEach
    void restoreAndReset() {
        for (String p : PROPS) {
            String prev = savedProps.get(p);
            if (prev == null) {
                System.clearProperty(p);
            } else {
                System.setProperty(p, prev);
            }
        }
        resetAll();
    }

    private static void resetAll() {
        RewindStaticUndoLog.resetForTest();
        RewindHooks.resetInvalidatedFieldsForTest();
        ClassSummaryIndex.resetCacheForTest();
        PreTransformedJarCache.resetForTests();
        BytecodeCache.resetForTests();
    }

    @Test
    void clinitOnlyMapStaticRetiresTheSharedLoader() throws Exception {
        System.setProperty("rewind.bytecodeCache", "false");
        Class<?> cls = defineTransformed(MAP_CLASS, mapClassBytes(MAP_CLASS), true);
        Method add = cls.getMethod("add", String.class);
        Method size = cls.getMethod("size");

        RewindStaticUndoLog.beginEpoch();
        add.invoke(null, "run-1");
        assertFalse(RewindStaticUndoLog.rollbackEpoch(), "a <clinit>-only static Map must not allow loader reuse");
        assertEquals(1, size.invoke(null), "sanity: the map contents survive the rollback, which is why reuse is unsound");
        String reason = RewindStaticUndoLog.getRetireReason();
        assertNotNull(reason);
        assertTrue(reason.contains("rtsound06.ClinitMap.CACHE") && reason.contains("Ljava/util/Map;"), reason);

        RewindStaticUndoLog.beginEpoch();
        add.invoke(null, "run-2");
        assertFalse(RewindStaticUndoLog.rollbackEpoch(), "the refusal is sticky for the JVM");
        assertEquals(2, RewindStaticUndoLog.getRetiredGenerations());
    }

    @Test
    void primitiveAndStringStaticsStayReusable() throws Exception {
        System.setProperty("rewind.bytecodeCache", "false");
        Class<?> cls = defineTransformed(PRIM_CLASS, primClassBytes(PRIM_CLASS), true);
        Method mutate = cls.getMethod("mutate", int.class, String.class);
        Method count = cls.getMethod("getCount");
        Method label = cls.getMethod("getLabel");
        for (int run = 0; run < 2; run++) {
            RewindStaticUndoLog.beginEpoch();
            mutate.invoke(null, 50 + run, "dirty-" + run);
            assertTrue(RewindStaticUndoLog.rollbackEpoch(), "run " + run);
            assertEquals(10, count.invoke(null));
            assertEquals("orig", label.invoke(null));
        }
        assertNull(RewindStaticUndoLog.getRetireReason());
        assertFalse(RewindStaticUndoLog.hasUnsafeClass());
    }

    @Test
    void undoModeTransformNeverServedFromAnUndoOffCacheEntry(@TempDir Path tmp) throws Exception {
        System.setProperty("rewind.bytecodeCacheDir", tmp.resolve("bc").toString());
        byte[] raw = mapClassBytes(MAP_CLASS);

        // Populate the cache with the undo log off: no classification happens in that mode.
        assertNotNull(transform(MAP_CLASS, raw, false));
        assertFalse(RewindStaticUndoLog.hasUnsafeClass(), "undo off must not touch the undo log");
        long hitsBefore = BytecodeCache.getHits();

        // Undo on: the cache key carries the undo mode (and a per-process salt), so the visitor runs and classifies.
        assertNotNull(transform(MAP_CLASS, raw, true));
        assertEquals(hitsBefore, BytecodeCache.getHits(), "an undo-mode transform must not hit an undo-off entry");
        assertTrue(RewindStaticUndoLog.hasUnsafeClass());

        // Same JVM, second undo-mode transform: may be a cache hit that skips the visitor; the flag stays set.
        assertNotNull(transform(MAP_CLASS, raw, true));
        RewindStaticUndoLog.beginEpoch();
        assertFalse(RewindStaticUndoLog.rollbackEpoch());
    }

    private static byte[] transform(String name, byte[] raw, boolean undo) {
        String oldUndo = System.setProperty("rewind.staticUndoLog", Boolean.toString(undo));
        String oldGran = System.setProperty("rewind.granularity", "full");
        try {
            return new RewindClassTransformer(Collections.<String>emptySet(), "", "").transform(
                    StaticUndoClinitClassificationTest.class.getClassLoader(), name, null, null, raw);
        } finally {
            restore("rewind.staticUndoLog", oldUndo);
            restore("rewind.granularity", oldGran);
        }
    }

    private static Class<?> defineTransformed(String name, byte[] raw, boolean undo) {
        byte[] transformed = transform(name, raw, undo);
        assertNotNull(transformed);
        ByteArrayClassLoader loader =
                new ByteArrayClassLoader(StaticUndoClinitClassificationTest.class.getClassLoader());
        return loader.define(name.replace('/', '.'), transformed);
    }

    private static void restore(String key, String prev) {
        if (prev == null) {
            System.clearProperty(key);
        } else {
            System.setProperty(key, prev);
        }
    }

    /** {@code public static final Map CACHE = new HashMap();} with {@code add(String)} and {@code size()}. */
    private static byte[] mapClassBytes(String name) {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        cw.visit(V1_8, ACC_PUBLIC, name, null, "java/lang/Object", null);
        cw.visitField(ACC_PUBLIC | ACC_STATIC | ACC_FINAL, "CACHE", "Ljava/util/Map;", null, null).visitEnd();

        MethodVisitor clinit = cw.visitMethod(ACC_STATIC, "<clinit>", "()V", null, null);
        clinit.visitCode();
        clinit.visitTypeInsn(NEW, "java/util/HashMap");
        clinit.visitInsn(DUP);
        clinit.visitMethodInsn(INVOKESPECIAL, "java/util/HashMap", "<init>", "()V", false);
        clinit.visitFieldInsn(PUTSTATIC, name, "CACHE", "Ljava/util/Map;");
        clinit.visitInsn(RETURN);
        clinit.visitMaxs(0, 0);
        clinit.visitEnd();

        MethodVisitor add = cw.visitMethod(ACC_PUBLIC | ACC_STATIC, "add", "(Ljava/lang/String;)V", null, null);
        add.visitCode();
        add.visitFieldInsn(GETSTATIC, name, "CACHE", "Ljava/util/Map;");
        add.visitVarInsn(ALOAD, 0);
        add.visitVarInsn(ALOAD, 0);
        add.visitMethodInsn(INVOKEINTERFACE, "java/util/Map", "put",
                "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;", true);
        add.visitInsn(POP);
        add.visitInsn(RETURN);
        add.visitMaxs(0, 0);
        add.visitEnd();

        MethodVisitor size = cw.visitMethod(ACC_PUBLIC | ACC_STATIC, "size", "()I", null, null);
        size.visitCode();
        size.visitFieldInsn(GETSTATIC, name, "CACHE", "Ljava/util/Map;");
        size.visitMethodInsn(INVOKEINTERFACE, "java/util/Map", "size", "()I", true);
        size.visitInsn(IRETURN);
        size.visitMaxs(0, 0);
        size.visitEnd();

        cw.visitEnd();
        return cw.toByteArray();
    }

    /** {@code static int count = 10; static String label = "orig"; static final long SEED = 7L;} plus accessors. */
    private static byte[] primClassBytes(String name) {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        cw.visit(V1_8, ACC_PUBLIC, name, null, "java/lang/Object", null);
        cw.visitField(ACC_PUBLIC | ACC_STATIC, "count", "I", null, null).visitEnd();
        cw.visitField(ACC_PUBLIC | ACC_STATIC, "label", "Ljava/lang/String;", null, null).visitEnd();
        cw.visitField(ACC_PUBLIC | ACC_STATIC | ACC_FINAL, "SEED", "J", null, Long.valueOf(7L)).visitEnd();

        MethodVisitor clinit = cw.visitMethod(ACC_STATIC, "<clinit>", "()V", null, null);
        clinit.visitCode();
        clinit.visitIntInsn(org.objectweb.asm.Opcodes.BIPUSH, 10);
        clinit.visitFieldInsn(PUTSTATIC, name, "count", "I");
        clinit.visitLdcInsn("orig");
        clinit.visitFieldInsn(PUTSTATIC, name, "label", "Ljava/lang/String;");
        clinit.visitInsn(RETURN);
        clinit.visitMaxs(0, 0);
        clinit.visitEnd();

        MethodVisitor mutate = cw.visitMethod(ACC_PUBLIC | ACC_STATIC, "mutate", "(ILjava/lang/String;)V", null, null);
        mutate.visitCode();
        mutate.visitVarInsn(ILOAD, 0);
        mutate.visitFieldInsn(PUTSTATIC, name, "count", "I");
        mutate.visitVarInsn(ALOAD, 1);
        mutate.visitFieldInsn(PUTSTATIC, name, "label", "Ljava/lang/String;");
        mutate.visitInsn(RETURN);
        mutate.visitMaxs(0, 0);
        mutate.visitEnd();

        MethodVisitor getCount = cw.visitMethod(ACC_PUBLIC | ACC_STATIC, "getCount", "()I", null, null);
        getCount.visitCode();
        getCount.visitFieldInsn(GETSTATIC, name, "count", "I");
        getCount.visitInsn(IRETURN);
        getCount.visitMaxs(0, 0);
        getCount.visitEnd();

        MethodVisitor getLabel = cw.visitMethod(ACC_PUBLIC | ACC_STATIC, "getLabel", "()Ljava/lang/String;", null, null);
        getLabel.visitCode();
        getLabel.visitFieldInsn(GETSTATIC, name, "label", "Ljava/lang/String;");
        getLabel.visitInsn(ARETURN);
        getLabel.visitMaxs(0, 0);
        getLabel.visitEnd();

        cw.visitEnd();
        return cw.toByteArray();
    }
}
