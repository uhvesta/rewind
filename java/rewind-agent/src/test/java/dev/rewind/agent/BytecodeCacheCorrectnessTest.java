package dev.rewind.agent;

import dev.rewind.rt.RewindHooks;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;
import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.tree.ClassNode;
import org.objectweb.asm.tree.FieldNode;

import java.io.BufferedOutputStream;
import java.io.ByteArrayInputStream;
import java.io.InputStream;
import java.lang.reflect.Method;
import java.nio.file.Files;
import java.nio.file.Path;
import java.security.CodeSource;
import java.security.ProtectionDomain;
import java.util.Arrays;
import java.util.Collections;
import java.util.HashMap;
import java.util.LinkedHashMap;
import java.util.Map;
import java.util.jar.Attributes;
import java.util.jar.JarEntry;
import java.util.jar.JarOutputStream;
import java.util.jar.Manifest;

import static org.junit.jupiter.api.Assertions.*;
import static org.objectweb.asm.Opcodes.*;

/**
 * Regression tests for audit A1 CA-04 and CA-05: a bytecode cache hit must equal a fresh
 * transformation in the current world (referenced-class metadata, invalidated-field set).
 */
@Timeout(30)
class BytecodeCacheCorrectnessTest {

    private static final String[] PROPS = {
            "rewind.jarCacheDir", "rewind.bytecodeCacheDir", "rewind.bytecodeCache",
            "rewind.granularity", "rewind.staleReads", "rewind.lineSteps", "rewind.staticUndoLog",
            "rewind.classSummaryFile", "rewind.targetBciSet"
    };
    private static final String MARKER_FIELD = "rewindJarCacheMarker";

    private final Map<String, String> savedProps = new HashMap<>();

    @BeforeEach
    void saveAndReset() {
        for (String p : PROPS) {
            savedProps.put(p, System.getProperty(p));
            System.clearProperty(p);
        }
        resetCaches();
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
        resetCaches();
    }

    private static void resetCaches() {
        ClassSummaryIndex.resetCacheForTest();
        RewindHooks.resetInvalidatedFieldsForTest();
        PreTransformedJarCache.resetForTests();
        BytecodeCache.resetForTests();
    }

    // ---- CA-04: bytecode cache must notice metadata of referenced classes ----

    @Test
    void bytecodeCacheInvalidatedWhenReferencedFieldBecomesVolatile(@TempDir Path tmp) throws Exception {
        System.setProperty("rewind.granularity", "sync");
        System.setProperty("rewind.bytecodeCacheDir", tmp.resolve("bc").toString());
        byte[] consumer = consumerClass();
        byte[] plainProducer = producerClass(false);
        byte[] volatileProducer = producerClass(true);

        byte[] run1 = transformIn(plainProducer, consumer);

        // Producer.ready becomes volatile; Consumer.class is byte-identical. Simulate a new JVM:
        // fresh transformer and loader, only the on-disk cache survives.
        BytecodeCache.resetForTests();
        byte[] run2 = transformIn(volatileProducer, consumer);

        System.setProperty("rewind.bytecodeCache", "false");
        byte[] reference2 = transformIn(volatileProducer, consumer);
        System.clearProperty("rewind.bytecodeCache");
        assertFalse(Arrays.equals(run1, reference2), "sanity: volatility of Producer.ready must change Consumer's instrumentation");
        assertArrayEquals(reference2, run2, "bytecode cache served Consumer instrumented for a non-volatile Producer.ready");

        // Back to the original world: the original entry is still reusable.
        BytecodeCache.resetForTests();
        byte[] run3 = transformIn(plainProducer, consumer);
        assertArrayEquals(run1, run3);
        assertTrue(BytecodeCache.getHits() >= 1L, "unchanged dependencies must still hit the bytecode cache");
    }

    // ---- CA-05: invalidating different fields must not share a cache key ----

    @Test
    void bytecodeCacheDistinguishesInvalidatedFieldSets(@TempDir Path tmp) throws Exception {
        System.setProperty("rewind.granularity", "field");
        System.setProperty("rewind.bytecodeCacheDir", tmp.resolve("bc").toString());
        String name = "cachetest/Ef";
        byte[] ef = effectivelyFinalClass(name);

        RewindHooks.invalidateField("cachetest/Unrelated", "other");
        byte[] runA = newTransformer().transform(loaderOf(Collections.<String, byte[]>emptyMap()), name, null, null, ef);

        RewindHooks.resetInvalidatedFieldsForTest();
        BytecodeCache.resetForTests();
        RewindHooks.invalidateField(name, "staticEf");
        byte[] runB = newTransformer().transform(loaderOf(Collections.<String, byte[]>emptyMap()), name, null, null, ef);

        System.setProperty("rewind.bytecodeCache", "false");
        byte[] referenceB = newTransformer().transform(loaderOf(Collections.<String, byte[]>emptyMap()), name, null, null, ef);
        System.clearProperty("rewind.bytecodeCache");
        assertFalse(Arrays.equals(runA, referenceB), "sanity: invalidating staticEf must change the instrumentation");
        assertArrayEquals(referenceB, runB, "bytecode cache reused a class transformed under a different invalidated-field set");
    }

    @Test
    void transformFlagsFingerprintInvalidatedFieldSetIndependentOfOrder() {
        RewindHooks.invalidateField("a/A", "x");
        String onlyA = RewindClassTransformer.currentJarTransformFlags();
        RewindHooks.resetInvalidatedFieldsForTest();
        RewindHooks.invalidateField("c/C", "y");
        String onlyC = RewindClassTransformer.currentJarTransformFlags();
        assertNotEquals(onlyA, onlyC);

        RewindHooks.resetInvalidatedFieldsForTest();
        RewindHooks.invalidateField("a/A", "x");
        RewindHooks.invalidateField("c/C", "y");
        String ac = RewindClassTransformer.currentJarTransformFlags();
        RewindHooks.resetInvalidatedFieldsForTest();
        RewindHooks.invalidateField("c/C", "y");
        RewindHooks.invalidateField("a/A", "x");
        RewindHooks.invalidateField("a/A", "x");
        assertEquals(ac, RewindClassTransformer.currentJarTransformFlags());
        assertNotEquals(onlyA, ac);
        RewindHooks.invalidateAllFields();
        assertNotEquals(ac, RewindClassTransformer.currentJarTransformFlags());
    }

    // ---- helpers ----

    private static RewindClassTransformer newTransformer() {
        return new RewindClassTransformer(Collections.<String>emptySet(), "", "");
    }

    private byte[] transformIn(byte[] producer, byte[] consumer) {
        Map<String, byte[]> world = new HashMap<>();
        world.put("cachetest/Producer.class", producer);
        world.put("cachetest/Consumer.class", consumer);
        byte[] out = newTransformer().transform(loaderOf(world), "cachetest/Consumer", null, null, consumer);
        assertNotNull(out);
        return out;
    }

    private static void configureCaches(Path tmp) {
        System.setProperty("rewind.granularity", "field");
        System.setProperty("rewind.jarCacheDir", tmp.resolve("jar-cache").toString());
        System.setProperty("rewind.bytecodeCacheDir", tmp.resolve("bc").toString());
    }

    private static void populateJarCache(Path jar, Path cacheDir) throws Exception {
        Method fp = RewindClassTransformer.class.getDeclaredMethod("effectiveAgentFingerprint");
        fp.setAccessible(true);
        String agentVersion = (String) fp.invoke(null);
        String flags = RewindClassTransformer.currentJarTransformFlags();
        PreTransformedJarCache.preTransformJar(jar, cacheDir, agentVersion, flags,
                (internalName, raw) -> withExtraField(raw, MARKER_FIELD));
    }

    private static ProtectionDomain domainFor(Path jar) throws Exception {
        return new ProtectionDomain(
                new CodeSource(jar.toUri().toURL(), (java.security.cert.Certificate[]) null), null);
    }

    private static ClassLoader loaderOf(Map<String, byte[]> resources) {
        return new ClassLoader(BytecodeCacheCorrectnessTest.class.getClassLoader()) {
            @Override
            public InputStream getResourceAsStream(String name) {
                byte[] b = resources.get(name);
                return b != null ? new ByteArrayInputStream(b) : super.getResourceAsStream(name);
            }
        };
    }

    private static void writeJar(Path jar, Map<String, byte[]> entries, boolean multiRelease) throws Exception {
        Manifest mf = new Manifest();
        mf.getMainAttributes().put(Attributes.Name.MANIFEST_VERSION, "1.0");
        if (multiRelease) {
            mf.getMainAttributes().put(new Attributes.Name("Multi-Release"), "true");
        }
        try (JarOutputStream jos = new JarOutputStream(new BufferedOutputStream(Files.newOutputStream(jar)), mf)) {
            for (Map.Entry<String, byte[]> e : entries.entrySet()) {
                JarEntry je = new JarEntry(e.getKey());
                je.setTime(0L);
                jos.putNextEntry(je);
                jos.write(e.getValue());
                jos.closeEntry();
            }
        }
    }

    private static java.util.Set<String> fieldNames(byte[] bytes) {
        ClassNode cn = new ClassNode();
        new ClassReader(bytes).accept(cn, ClassReader.SKIP_CODE);
        java.util.Set<String> names = new java.util.HashSet<>();
        for (FieldNode f : cn.fields) {
            names.add(f.name);
        }
        return names;
    }

    private static byte[] withExtraField(byte[] raw, String fieldName) {
        ClassNode cn = new ClassNode();
        new ClassReader(raw).accept(cn, 0);
        cn.fields.add(new FieldNode(ACC_PUBLIC | ACC_STATIC, fieldName, "I", null, null));
        ClassWriter cw = new ClassWriter(0);
        cn.accept(cw);
        return cw.toByteArray();
    }

    /** Class with an instance int field and a getter that reads it (instrumented at field granularity). */
    private static byte[] simpleClass(String name, int version, String fieldName) {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        cw.visit(version, ACC_PUBLIC | ACC_SUPER, name, null, "java/lang/Object", null);
        cw.visitField(ACC_PUBLIC, fieldName, "I", null, null).visitEnd();
        MethodVisitor init = cw.visitMethod(ACC_PUBLIC, "<init>", "()V", null, null);
        init.visitCode();
        init.visitVarInsn(ALOAD, 0);
        init.visitMethodInsn(INVOKESPECIAL, "java/lang/Object", "<init>", "()V", false);
        init.visitInsn(RETURN);
        init.visitMaxs(0, 0);
        init.visitEnd();
        MethodVisitor get = cw.visitMethod(ACC_PUBLIC, "get", "()I", null, null);
        get.visitCode();
        get.visitVarInsn(ALOAD, 0);
        get.visitFieldInsn(GETFIELD, name, fieldName, "I");
        get.visitInsn(IRETURN);
        get.visitMaxs(0, 0);
        get.visitEnd();
        cw.visitEnd();
        return cw.toByteArray();
    }

    private static byte[] producerClass(boolean volatileReady) {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_MAXS);
        cw.visit(V1_8, ACC_PUBLIC | ACC_SUPER, "cachetest/Producer", null, "java/lang/Object", null);
        cw.visitField(ACC_PUBLIC | ACC_STATIC | (volatileReady ? ACC_VOLATILE : 0), "ready", "I", null, null).visitEnd();
        cw.visitEnd();
        return cw.toByteArray();
    }

    private static byte[] consumerClass() {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        cw.visit(V1_8, ACC_PUBLIC | ACC_SUPER, "cachetest/Consumer", null, "java/lang/Object", null);
        MethodVisitor read = cw.visitMethod(ACC_PUBLIC | ACC_STATIC, "read", "()I", null, null);
        read.visitCode();
        read.visitFieldInsn(GETSTATIC, "cachetest/Producer", "ready", "I");
        read.visitInsn(IRETURN);
        read.visitMaxs(0, 0);
        read.visitEnd();
        cw.visitEnd();
        return cw.toByteArray();
    }

    /** Private static field written only in clinit: locally effectively final unless invalidated. */
    private static byte[] effectivelyFinalClass(String name) {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        cw.visit(V1_8, ACC_PUBLIC | ACC_SUPER, name, null, "java/lang/Object", null);
        cw.visitField(ACC_PRIVATE | ACC_STATIC, "staticEf", "I", null, null).visitEnd();
        MethodVisitor clinit = cw.visitMethod(ACC_STATIC, "<clinit>", "()V", null, null);
        clinit.visitCode();
        clinit.visitIntInsn(BIPUSH, 7);
        clinit.visitFieldInsn(PUTSTATIC, name, "staticEf", "I");
        clinit.visitInsn(RETURN);
        clinit.visitMaxs(0, 0);
        clinit.visitEnd();
        MethodVisitor rs = cw.visitMethod(ACC_PUBLIC | ACC_STATIC, "readStatic", "()I", null, null);
        rs.visitCode();
        rs.visitFieldInsn(GETSTATIC, name, "staticEf", "I");
        rs.visitInsn(IRETURN);
        rs.visitMaxs(0, 0);
        rs.visitEnd();
        cw.visitEnd();
        return cw.toByteArray();
    }
}
