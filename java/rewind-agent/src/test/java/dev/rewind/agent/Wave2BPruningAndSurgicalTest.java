package dev.rewind.agent;

import dev.rewind.rt.RewindCountDownLatch;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindSurgicalStrategy;
import dev.rewind.rt.RewindThread;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;
import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.Label;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.tree.AbstractInsnNode;
import org.objectweb.asm.tree.ClassNode;
import org.objectweb.asm.tree.FieldInsnNode;
import org.objectweb.asm.tree.MethodInsnNode;
import org.objectweb.asm.tree.MethodNode;

import java.io.BufferedInputStream;
import java.io.BufferedOutputStream;
import java.io.DataInputStream;
import java.lang.reflect.Field;
import java.lang.reflect.Method;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.security.MessageDigest;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import java.util.concurrent.atomic.AtomicReference;
import java.util.jar.JarEntry;
import java.util.jar.JarFile;
import java.util.jar.JarOutputStream;

import static org.junit.jupiter.api.Assertions.*;
import static org.objectweb.asm.Opcodes.*;

@Timeout(20)
class Wave2BPruningAndSurgicalTest {

    private final ClassLoader testLoader = new ClassLoader(Wave2BPruningAndSurgicalTest.class.getClassLoader()) {};

    @BeforeEach
    @AfterEach
    void resetAllCaches() {
        ClassSummaryIndex.resetCacheForTest();
        RewindHooks.resetInvalidatedFieldsForTest();
        PreTransformedJarCache.resetForTests();
        BytecodeCache.resetForTests();
    }

    private static void restoreProp(String key, String prev) {
        if (prev == null) {
            System.clearProperty(key);
        } else {
            System.setProperty(key, prev);
        }
    }

    private static ClassNode parseClass(byte[] bytes) {
        ClassNode cn = new ClassNode();
        new ClassReader(bytes).accept(cn, 0);
        return cn;
    }

    private static MethodNode findMethod(ClassNode cn, String name) {
        for (MethodNode m : cn.methods) {
            if (name.equals(m.name)) {
                return m;
            }
        }
        fail("Missing method " + name + " in " + cn.name);
        return null;
    }

    private static int countMethodCalls(MethodNode m, String ownerPrefix, String methodName) {
        int count = 0;
        for (AbstractInsnNode insn = m.instructions.getFirst(); insn != null; insn = insn.getNext()) {
            if (insn instanceof MethodInsnNode) {
                MethodInsnNode min = (MethodInsnNode) insn;
                boolean ownerOk = ownerPrefix == null || (min.owner != null && min.owner.startsWith(ownerPrefix));
                boolean nameOk = methodName == null || methodName.equals(min.name);
                if (ownerOk && nameOk) {
                    count++;
                }
            }
        }
        return count;
    }

    private static int countRewindHooksCalls(MethodNode m) {
        return countMethodCalls(m, "dev/rewind/rt/RewindHooks", null);
    }

    private static List<Integer> opcodesOf(MethodNode m) {
        List<Integer> ops = new ArrayList<>();
        for (AbstractInsnNode insn = m.instructions.getFirst(); insn != null; insn = insn.getNext()) {
            if (insn.getOpcode() >= 0) {
                ops.add(insn.getOpcode());
            }
        }
        return ops;
    }

    private static final class ByteArrayClassLoader extends ClassLoader {
        ByteArrayClassLoader(ClassLoader parent) {
            super(parent);
        }

        Class<?> define(String binaryName, byte[] bytes) {
            return defineClass(binaryName, bytes, 0, bytes.length);
        }
    }

    private static String readU16String(DataInputStream in) throws Exception {
        int len = in.readUnsignedShort();
        byte[] bytes = new byte[len];
        in.readFully(bytes);
        return new String(bytes, StandardCharsets.UTF_8);
    }

    private static byte[] transformClass(
            ClassLoader loader,
            String internalName,
            byte[] rawBytes,
            String granularity,
            boolean staleReads,
            String classSummaryFile,
            String targetBciSet
    ) {
        String oldGran = System.setProperty("rewind.granularity", granularity != null ? granularity : "full");
        String oldStale = System.setProperty("rewind.staleReads", Boolean.toString(staleReads));
        String oldCache = System.setProperty("rewind.bytecodeCache", "false");
        String oldSummary = classSummaryFile != null
                ? System.setProperty("rewind.classSummaryFile", classSummaryFile)
                : System.clearProperty("rewind.classSummaryFile");
        String oldTarget = targetBciSet != null
                ? System.setProperty("rewind.targetBciSet", targetBciSet)
                : System.clearProperty("rewind.targetBciSet");
        try {
            ClassSummaryIndex.resetCacheForTest();
            byte[] transformed = new RewindClassTransformer()
                    .transform(loader, internalName, null, null, rawBytes);
            assertNotNull(transformed, "Transformer returned null for " + internalName);
            return transformed;
        } finally {
            restoreProp("rewind.granularity", oldGran);
            restoreProp("rewind.staleReads", oldStale);
            restoreProp("rewind.bytecodeCache", oldCache);
            restoreProp("rewind.classSummaryFile", oldSummary);
            restoreProp("rewind.targetBciSet", oldTarget);
            ClassSummaryIndex.resetCacheForTest();
        }
    }

    @Test
    void binaryClassSummaryIndexRoundtrip(@TempDir Path tempDir) throws Exception {
        byte[] fingerprint = MessageDigest.getInstance("SHA-256")
                .digest("wave2b-classpath-fingerprint".getBytes(StandardCharsets.UTF_8));
        assertEquals(32, fingerprint.length);

        List<ClassSummaryIndex.MethodSummaryEntry> methods = Arrays.asList(
                new ClassSummaryIndex.MethodSummaryEntry("pkg/MathUtil", "add", "(II)I", 0),
                new ClassSummaryIndex.MethodSummaryEntry("pkg/Shared", "read", "()I", ClassSummaryIndex.FLAG_READS_SHARED),
                new ClassSummaryIndex.MethodSummaryEntry("pkg/Shared", "write", "(I)V", ClassSummaryIndex.FLAG_WRITES_SHARED),
                new ClassSummaryIndex.MethodSummaryEntry("pkg/Sync", "lock", "()V", ClassSummaryIndex.FLAG_HAS_SYNC),
                new ClassSummaryIndex.MethodSummaryEntry("pkg/Clock", "now", "()J", ClassSummaryIndex.FLAG_HAS_ENV_OR_CLOCK),
                new ClassSummaryIndex.MethodSummaryEntry("pkg/Spin", "loop", "(I)I", ClassSummaryIndex.FLAG_HAS_YIELD_FREE_LOOP),
                new ClassSummaryIndex.MethodSummaryEntry("pkg/Alloc", "fresh", "()[I", ClassSummaryIndex.FLAG_RETURNS_FRESH),
                new ClassSummaryIndex.MethodSummaryEntry("pkg/Escape", "sink", "(Ljava/lang/Object;)V", ClassSummaryIndex.FLAG_ARG_ESCAPE_MASK),
                new ClassSummaryIndex.MethodSummaryEntry("pkg/EfClass", "helper", "()V", ClassSummaryIndex.FLAG_IS_EFFECTIVELY_FINAL_CLASS),
                new ClassSummaryIndex.MethodSummaryEntry(
                        "pkg/Combined",
                        "mix",
                        "()V",
                        ClassSummaryIndex.FLAG_READS_SHARED
                                | ClassSummaryIndex.FLAG_WRITES_SHARED
                                | ClassSummaryIndex.FLAG_HAS_SYNC
                )
        );

        List<ClassSummaryIndex.EffectivelyFinalFieldEntry> efFields = Arrays.asList(
                new ClassSummaryIndex.EffectivelyFinalFieldEntry(
                        "pkg/Config", "STATIC_CFG", "I", ClassSummaryIndex.EF_STATIC_CLINIT_ONLY),
                new ClassSummaryIndex.EffectivelyFinalFieldEntry(
                        "pkg/Config", "instCfg", "Ljava/lang/String;", ClassSummaryIndex.EF_INSTANCE_INIT_ONLY_THIS_UNESCAPED)
        );

        Path summaryPath = tempDir.resolve(".rewind").resolve("class-summary-v1.bin");
        ClassSummaryIndex.write(summaryPath, fingerprint, methods, efFields);
        assertTrue(Files.isRegularFile(summaryPath));

        // Verify raw binary header and big-endian layout directly with DataInputStream.
        try (DataInputStream in = new DataInputStream(new BufferedInputStream(Files.newInputStream(summaryPath)))) {
            byte[] magic = new byte[8];
            in.readFully(magic);
            assertArrayEquals("RWCSUM01".getBytes(StandardCharsets.US_ASCII), magic);
            assertEquals(1, in.readInt());
            byte[] rawFp = new byte[32];
            in.readFully(rawFp);
            assertArrayEquals(fingerprint, rawFp);
            int rawMethodCount = in.readInt();
            assertEquals(methods.size(), rawMethodCount);
            for (int i = 0; i < rawMethodCount; i++) {
                String cls = readU16String(in);
                String name = readU16String(in);
                String desc = readU16String(in);
                int flags = in.readUnsignedShort();
                assertEquals(methods.get(i).className, cls);
                assertEquals(methods.get(i).methodName, name);
                assertEquals(methods.get(i).desc, desc);
                assertEquals(methods.get(i).flags, flags);
            }
            int rawEfCount = in.readInt();
            assertEquals(efFields.size(), rawEfCount);
            for (int i = 0; i < rawEfCount; i++) {
                String owner = readU16String(in);
                String name = readU16String(in);
                String desc = readU16String(in);
                int efFlags = in.readUnsignedByte();
                assertEquals(efFields.get(i).owner, owner);
                assertEquals(efFields.get(i).name, name);
                assertEquals(efFields.get(i).desc, desc);
                assertEquals(efFields.get(i).efFlags, efFlags);
            }
        }

        ClassSummaryIndex loaded = ClassSummaryIndex.load(summaryPath);
        assertSummaryMatches(loaded, fingerprint, methods, efFields);

        String prevProp = System.setProperty("rewind.classSummaryFile", summaryPath.toString());
        try {
            ClassSummaryIndex.resetCacheForTest();
            ClassSummaryIndex current = ClassSummaryIndex.loadCurrent();
            assertSummaryMatches(current, fingerprint, methods, efFields);
        } finally {
            restoreProp("rewind.classSummaryFile", prevProp);
            ClassSummaryIndex.resetCacheForTest();
        }
    }

    private static void assertSummaryMatches(
            ClassSummaryIndex index,
            byte[] fingerprint,
            List<ClassSummaryIndex.MethodSummaryEntry> methods,
            List<ClassSummaryIndex.EffectivelyFinalFieldEntry> efFields
    ) {
        assertFalse(index.isEmpty());
        assertArrayEquals(fingerprint, index.getClasspathFingerprint());
        assertEquals(methods.size(), index.methodCount());
        assertEquals(efFields.size(), index.effectivelyFinalFieldCount());
        for (ClassSummaryIndex.MethodSummaryEntry m : methods) {
            assertTrue(index.containsClass(m.className));
            assertEquals(m.flags, index.getMethodFlags(m.className, m.methodName, m.desc));
            assertEquals(
                    (m.flags & ClassSummaryIndex.EFFECT_FLAGS_MASK) == 0,
                    index.isPureMethod(m.className, m.methodName, m.desc));
        }
        assertEquals(-1, index.getMethodFlags("pkg/Absent", "missing", "()V"));
        assertEquals(-1, index.getMethodFlags("pkg/MathUtil", "missing", "()V"));
        assertFalse(index.isPureMethod("pkg/Absent", "missing", "()V"));
        assertFalse(index.containsClass("pkg/Absent"));

        assertTrue(index.containsClass("pkg/Config"));
        assertTrue(index.isEffectivelyFinalField("pkg/Config", "STATIC_CFG"));
        assertEquals(ClassSummaryIndex.EF_STATIC_CLINIT_ONLY, index.getEffectivelyFinalFlags("pkg/Config", "STATIC_CFG"));
        assertTrue(index.isEffectivelyFinalField("pkg/Config", "instCfg"));
        assertEquals(
                ClassSummaryIndex.EF_INSTANCE_INIT_ONLY_THIS_UNESCAPED,
                index.getEffectivelyFinalFlags("pkg/Config", "instCfg"));
        assertFalse(index.isEffectivelyFinalField("pkg/Config", "absentField"));
        assertEquals(0, index.getEffectivelyFinalFlags("pkg/Config", "absentField"));
    }

    @Test
    void effectivelyFinalFieldPruningAndReflectiveInvalidation(@TempDir Path tempDir) throws Exception {
        String efName = "wave2b/EfSample";
        byte[] efBytes = generateEfSampleBytes(efName);

        TwoPassMethodAnalyzer.ClassAnalysis analysis = TwoPassMethodAnalyzer.analyze(
                efBytes, ClassSummaryIndex.empty(), false, false, false, false, false, null);
        assertTrue(analysis.isLocalEffectivelyFinal("staticEf"));
        assertTrue(analysis.isLocalEffectivelyFinal("instEf"));
        assertFalse(analysis.isLocalEffectivelyFinal("mutableField"));

        byte[] transformedEf = transformClass(testLoader, efName, efBytes, "field", false, null, null);
        ClassNode efNode = parseClass(transformedEf);
        assertEquals(0, countMethodCalls(findMethod(efNode, "readStatic"), null, "onFieldAccess"));
        assertEquals(0, countMethodCalls(findMethod(efNode, "readInst"), null, "onFieldAccess"));
        assertEquals(1, countMethodCalls(findMethod(efNode, "readMutable"), null, "onFieldAccess"));
        assertEquals(1, countMethodCalls(findMethod(efNode, "mutate"), null, "onFieldAccess"));

        // Define and execute transformed EfSample to verify JVM verification passes.
        ByteArrayClassLoader efLoader = new ByteArrayClassLoader(testLoader);
        Class<?> efCls = efLoader.define("wave2b.EfSample", transformedEf);
        Object efInst = efCls.getDeclaredConstructor().newInstance();
        assertEquals(7, efCls.getMethod("readStatic").invoke(null));
        assertEquals(42, efCls.getMethod("readInst").invoke(efInst));
        efCls.getMethod("mutate", int.class).invoke(efInst, 99);
        assertEquals(99, efCls.getMethod("readMutable").invoke(efInst));

        // Now test binary ClassSummaryIndex pruning + reflective invalidation (zero false negatives).
        String extName = "wave2b/IndexedEfSample";
        byte[] extBytes = generateIndexedEfBytes(extName);
        Path summaryPath = tempDir.resolve(".rewind").resolve("class-summary-v1.bin");
        ClassSummaryIndex.write(
                summaryPath,
                new byte[32],
                null,
                List.of(new ClassSummaryIndex.EffectivelyFinalFieldEntry(
                        extName, "extEf", "I", ClassSummaryIndex.EF_INSTANCE_INIT_ONLY_THIS_UNESCAPED))
        );

        byte[] prunedExt = transformClass(testLoader, extName, extBytes, "full", false, summaryPath.toString(), null);
        ClassNode prunedNode = parseClass(prunedExt);
        assertEquals(0, countMethodCalls(findMethod(prunedNode, "readExt"), null, "onFieldAccess"));

        // Invalidate explicitly via ClassSummaryIndex.invalidateField -> hook must be restored!
        ClassSummaryIndex.invalidateField(extName, "extEf");
        assertTrue(ClassSummaryIndex.isFieldInvalidated(extName, "extEf"));
        byte[] restoredExt1 = transformClass(testLoader, extName, extBytes, "full", false, summaryPath.toString(), null);
        ClassNode restoredNode1 = parseClass(restoredExt1);
        assertEquals(1, countMethodCalls(findMethod(restoredNode1, "readExt"), null, "onFieldAccess"));

        // Reset invalidation, verify pruned again, then invalidate via RewindHooks.onFieldSetAccessible(field, true).
        RewindHooks.resetInvalidatedFieldsForTest();
        ClassSummaryIndex loadedSummary = ClassSummaryIndex.load(summaryPath);
        assertTrue(loadedSummary.isEffectivelyFinalField(extName, "extEf"));

        ByteArrayClassLoader extLoader = new ByteArrayClassLoader(testLoader);
        Class<?> extCls = extLoader.define("wave2b.IndexedEfSample", extBytes);
        Field extField = extCls.getDeclaredField("extEf");
        RewindHooks.onFieldSetAccessible(extField, true);

        assertTrue(RewindHooks.isFieldInvalidated(extName, "extEf"));
        assertFalse(loadedSummary.isEffectivelyFinalField(extName, "extEf"));

        byte[] restoredExt2 = transformClass(testLoader, extName, extBytes, "full", false, summaryPath.toString(), null);
        ClassNode restoredNode2 = parseClass(restoredExt2);
        assertEquals(1, countMethodCalls(findMethod(restoredNode2, "readExt"), null, "onFieldAccess"));
    }

    private static byte[] generateEfSampleBytes(String name) {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        cw.visit(V1_8, ACC_PUBLIC, name, null, "java/lang/Object", null);
        cw.visitField(ACC_PRIVATE | ACC_STATIC, "staticEf", "I", null, null).visitEnd();
        cw.visitField(ACC_PRIVATE, "instEf", "I", null, null).visitEnd();
        cw.visitField(ACC_PRIVATE, "mutableField", "I", null, null).visitEnd();

        MethodVisitor clinit = cw.visitMethod(ACC_STATIC, "<clinit>", "()V", null, null);
        clinit.visitCode();
        clinit.visitIntInsn(BIPUSH, 7);
        clinit.visitFieldInsn(PUTSTATIC, name, "staticEf", "I");
        clinit.visitInsn(RETURN);
        clinit.visitMaxs(0, 0);
        clinit.visitEnd();

        MethodVisitor init = cw.visitMethod(ACC_PUBLIC, "<init>", "()V", null, null);
        init.visitCode();
        init.visitVarInsn(ALOAD, 0);
        init.visitMethodInsn(INVOKESPECIAL, "java/lang/Object", "<init>", "()V", false);
        init.visitVarInsn(ALOAD, 0);
        init.visitIntInsn(BIPUSH, 42);
        init.visitFieldInsn(PUTFIELD, name, "instEf", "I");
        init.visitVarInsn(ALOAD, 0);
        init.visitInsn(ICONST_1);
        init.visitFieldInsn(PUTFIELD, name, "mutableField", "I");
        init.visitInsn(RETURN);
        init.visitMaxs(0, 0);
        init.visitEnd();

        MethodVisitor rs = cw.visitMethod(ACC_PUBLIC | ACC_STATIC, "readStatic", "()I", null, null);
        rs.visitCode();
        rs.visitFieldInsn(GETSTATIC, name, "staticEf", "I");
        rs.visitInsn(IRETURN);
        rs.visitMaxs(0, 0);
        rs.visitEnd();

        MethodVisitor ri = cw.visitMethod(ACC_PUBLIC, "readInst", "()I", null, null);
        ri.visitCode();
        ri.visitVarInsn(ALOAD, 0);
        ri.visitFieldInsn(GETFIELD, name, "instEf", "I");
        ri.visitInsn(IRETURN);
        ri.visitMaxs(0, 0);
        ri.visitEnd();

        MethodVisitor rm = cw.visitMethod(ACC_PUBLIC, "readMutable", "()I", null, null);
        rm.visitCode();
        rm.visitVarInsn(ALOAD, 0);
        rm.visitFieldInsn(GETFIELD, name, "mutableField", "I");
        rm.visitInsn(IRETURN);
        rm.visitMaxs(0, 0);
        rm.visitEnd();

        MethodVisitor mut = cw.visitMethod(ACC_PUBLIC, "mutate", "(I)V", null, null);
        mut.visitCode();
        mut.visitVarInsn(ALOAD, 0);
        mut.visitVarInsn(ILOAD, 1);
        mut.visitFieldInsn(PUTFIELD, name, "mutableField", "I");
        mut.visitInsn(RETURN);
        mut.visitMaxs(0, 0);
        mut.visitEnd();

        cw.visitEnd();
        return cw.toByteArray();
    }

    private static byte[] generateIndexedEfBytes(String name) {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        cw.visit(V1_8, ACC_PUBLIC, name, null, "java/lang/Object", null);
        cw.visitField(ACC_PUBLIC, "extEf", "I", null, null).visitEnd();

        MethodVisitor init = cw.visitMethod(ACC_PUBLIC, "<init>", "()V", null, null);
        init.visitCode();
        init.visitVarInsn(ALOAD, 0);
        init.visitMethodInsn(INVOKESPECIAL, "java/lang/Object", "<init>", "()V", false);
        init.visitVarInsn(ALOAD, 0);
        init.visitIntInsn(BIPUSH, 5);
        init.visitFieldInsn(PUTFIELD, name, "extEf", "I");
        init.visitInsn(RETURN);
        init.visitMaxs(0, 0);
        init.visitEnd();

        MethodVisitor readExt = cw.visitMethod(ACC_PUBLIC, "readExt", "()I", null, null);
        readExt.visitCode();
        readExt.visitVarInsn(ALOAD, 0);
        readExt.visitFieldInsn(GETFIELD, name, "extEf", "I");
        readExt.visitInsn(IRETURN);
        readExt.visitMaxs(0, 0);
        readExt.visitEnd();

        cw.visitEnd();
        return cw.toByteArray();
    }

    @Test
    void pureMethodRawCopyAndLcmpAndHashCodeElision() throws Exception {
        String name = "wave2b/PureAndElision";
        byte[] raw = generatePureAndElisionBytes(name);
        ClassNode origNode = parseClass(raw);
        MethodNode origAdd = findMethod(origNode, "add");
        List<Integer> origAddOpcodes = opcodesOf(origAdd);

        TwoPassMethodAnalyzer.ClassAnalysis analysis = TwoPassMethodAnalyzer.analyze(
                raw, ClassSummaryIndex.empty(), false, false, false, false, false, null);
        assertTrue(analysis.canUseComputeMaxs);
        TwoPassMethodAnalyzer.MethodAnalysis addAnalysis = analysis.getMethod("add", "(II)I");
        assertNotNull(addAnalysis);
        assertEquals(0, addAnalysis.flags);
        assertTrue(addAnalysis.pureCopyEligible);

        TwoPassMethodAnalyzer.MethodAnalysis pureLcmpAnalysis = analysis.getMethod("pureLongCmp", "(JJ)I");
        assertNotNull(pureLcmpAnalysis);
        assertTrue(pureLcmpAnalysis.timeTaintedLcmpIndices.isEmpty());

        TwoPassMethodAnalyzer.MethodAnalysis timedLcmpAnalysis = analysis.getMethod("timedLongCmp", "()Z");
        assertNotNull(timedLcmpAnalysis);
        assertEquals(1, timedLcmpAnalysis.timeTaintedLcmpIndices.size());

        byte[] transformed = transformClass(testLoader, name, raw, "field", false, null, null);
        ClassNode txNode = parseClass(transformed);

        MethodNode txAdd = findMethod(txNode, "add");
        assertEquals(0, countRewindHooksCalls(txAdd));
        assertEquals(origAddOpcodes, opcodesOf(txAdd));

        MethodNode txPureLcmp = findMethod(txNode, "pureLongCmp");
        assertEquals(0, countMethodCalls(txPureLcmp, null, "lcmp"));

        MethodNode txTimedLcmp = findMethod(txNode, "timedLongCmp");
        assertEquals(1, countMethodCalls(txTimedLcmp, null, "lcmp"));

        MethodNode txStringHash = findMethod(txNode, "stringHash");
        assertEquals(0, countMethodCalls(txStringHash, null, "objectHashCode"));

        MethodNode txObjectHash = findMethod(txNode, "objectHash");
        assertEquals(1, countMethodCalls(txObjectHash, null, "receiverHashCode"));

        // Define and invoke the transformed class to ensure JVM bytecode verification succeeds.
        ByteArrayClassLoader loader = new ByteArrayClassLoader(testLoader);
        Class<?> cls = loader.define("wave2b.PureAndElision", transformed);
        Object inst = cls.getDeclaredConstructor().newInstance();
        assertEquals(7, cls.getMethod("add", int.class, int.class).invoke(inst, 3, 4));
        assertEquals(1, cls.getMethod("pureLongCmp", long.class, long.class).invoke(inst, 10L, 5L));
        assertEquals(-1, cls.getMethod("pureLongCmp", long.class, long.class).invoke(inst, 2L, 9L));
        assertEquals("abc".hashCode(), cls.getMethod("stringHash", String.class).invoke(inst, "abc"));
        assertEquals("xyz".hashCode(), cls.getMethod("objectHash", Object.class).invoke(inst, "xyz"));
        assertNotNull(cls.getMethod("timedLongCmp").invoke(inst));
    }

    private static byte[] generatePureAndElisionBytes(String name) {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        cw.visit(V1_8, ACC_PUBLIC, name, null, "java/lang/Object", null);

        MethodVisitor init = cw.visitMethod(ACC_PUBLIC, "<init>", "()V", null, null);
        init.visitCode();
        init.visitVarInsn(ALOAD, 0);
        init.visitMethodInsn(INVOKESPECIAL, "java/lang/Object", "<init>", "()V", false);
        init.visitInsn(RETURN);
        init.visitMaxs(0, 0);
        init.visitEnd();

        MethodVisitor add = cw.visitMethod(ACC_PUBLIC, "add", "(II)I", null, null);
        add.visitCode();
        add.visitVarInsn(ILOAD, 1);
        add.visitVarInsn(ILOAD, 2);
        add.visitInsn(IADD);
        add.visitInsn(IRETURN);
        add.visitMaxs(0, 0);
        add.visitEnd();

        MethodVisitor pureLcmp = cw.visitMethod(ACC_PUBLIC, "pureLongCmp", "(JJ)I", null, null);
        pureLcmp.visitCode();
        pureLcmp.visitVarInsn(LLOAD, 1);
        pureLcmp.visitVarInsn(LLOAD, 3);
        pureLcmp.visitInsn(LCMP);
        pureLcmp.visitInsn(IRETURN);
        pureLcmp.visitMaxs(0, 0);
        pureLcmp.visitEnd();

        MethodVisitor timedLcmp = cw.visitMethod(ACC_PUBLIC, "timedLongCmp", "()Z", null, null);
        timedLcmp.visitCode();
        timedLcmp.visitMethodInsn(INVOKESTATIC, "java/lang/System", "nanoTime", "()J", false);
        timedLcmp.visitVarInsn(LSTORE, 1);
        timedLcmp.visitMethodInsn(INVOKESTATIC, "java/lang/System", "nanoTime", "()J", false);
        timedLcmp.visitVarInsn(LLOAD, 1);
        timedLcmp.visitInsn(LSUB);
        timedLcmp.visitLdcInsn(1_000_000L);
        timedLcmp.visitInsn(LCMP);
        Label ok = new Label();
        timedLcmp.visitJumpInsn(IFLE, ok);
        timedLcmp.visitInsn(ICONST_1);
        timedLcmp.visitInsn(IRETURN);
        timedLcmp.visitLabel(ok);
        timedLcmp.visitInsn(ICONST_0);
        timedLcmp.visitInsn(IRETURN);
        timedLcmp.visitMaxs(0, 0);
        timedLcmp.visitEnd();

        MethodVisitor strHash = cw.visitMethod(ACC_PUBLIC, "stringHash", "(Ljava/lang/String;)I", null, null);
        strHash.visitCode();
        strHash.visitVarInsn(ALOAD, 1);
        strHash.visitMethodInsn(INVOKEVIRTUAL, "java/lang/String", "hashCode", "()I", false);
        strHash.visitInsn(IRETURN);
        strHash.visitMaxs(0, 0);
        strHash.visitEnd();

        MethodVisitor objHash = cw.visitMethod(ACC_PUBLIC, "objectHash", "(Ljava/lang/Object;)I", null, null);
        objHash.visitCode();
        objHash.visitVarInsn(ALOAD, 1);
        objHash.visitMethodInsn(INVOKEVIRTUAL, "java/lang/Object", "hashCode", "()I", false);
        objHash.visitInsn(IRETURN);
        objHash.visitMaxs(0, 0);
        objHash.visitEnd();

        cw.visitEnd();
        return cw.toByteArray();
    }

    @Test
    void arrayProvenanceCatchesRingBufferRaceAndSkipsFreshLocalArrays(@TempDir Path tempDir) throws Exception {
        String name = "wave2b/RingBuffer";
        byte[] raw = generateRingBufferBytes(name);

        TwoPassMethodAnalyzer.ClassAnalysis analysis = TwoPassMethodAnalyzer.analyze(
                raw, ClassSummaryIndex.empty(), false, false, false, false, false, null);
        TwoPassMethodAnalyzer.MethodAnalysis scratchAnalysis = analysis.getMethod("scratchSum", "()I");
        TwoPassMethodAnalyzer.MethodAnalysis putAnalysis = analysis.getMethod("put", "(II)V");
        TwoPassMethodAnalyzer.MethodAnalysis getAnalysis = analysis.getMethod("get", "(I)I");
        assertNotNull(scratchAnalysis);
        assertNotNull(putAnalysis);
        assertNotNull(getAnalysis);
        assertTrue(scratchAnalysis.sharedArrayInsnIndices.isEmpty());
        assertEquals(3, scratchAnalysis.freshArrayInsnIndices.size());
        assertEquals(1, putAnalysis.sharedArrayInsnIndices.size());
        assertTrue(putAnalysis.freshArrayInsnIndices.isEmpty());
        assertEquals(1, getAnalysis.sharedArrayInsnIndices.size());
        assertTrue(getAnalysis.freshArrayInsnIndices.isEmpty());

        byte[] transformed = transformClass(testLoader, name, raw, "field", false, null, null);
        ClassNode txNode = parseClass(transformed);

        MethodNode txScratch = findMethod(txNode, "scratchSum");
        assertEquals(0, countMethodCalls(txScratch, null, "beforeArrayRead"));
        assertEquals(0, countMethodCalls(txScratch, null, "beforeArrayWrite"));

        MethodNode txPut = findMethod(txNode, "put");
        assertEquals(1, countMethodCalls(txPut, null, "beforeArrayWrite"));

        MethodNode txGet = findMethod(txNode, "get");
        assertEquals(1, countMethodCalls(txGet, null, "beforeArrayRead"));

        ByteArrayClassLoader loader = new ByteArrayClassLoader(testLoader);
        Class<?> rbCls = loader.define("wave2b.RingBuffer", transformed);

        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = tempDir;
        cfg.mode = RewindScheduler.Mode.RUN;
        cfg.strategy = RewindScheduler.Strategy.PCT;
        cfg.seed = 1L;
        cfg.detectRaces = true;
        cfg.recordManifest = false;

        RewindScheduler sched = RewindScheduler.startSession(cfg);
        RewindScheduler.SessionResult result;
        try {
            Object rb = rbCls.getDeclaredConstructor(int.class).newInstance(4);
            Method scratchM = rbCls.getMethod("scratchSum");
            Method putM = rbCls.getMethod("put", int.class, int.class);
            Method getM = rbCls.getMethod("get", int.class);

            assertEquals(42, scratchM.invoke(rb));

            AtomicReference<Throwable> err = new AtomicReference<>();
            RewindThread t1 = new RewindThread(() -> {
                try {
                    putM.invoke(rb, 0, 99);
                } catch (Throwable t) {
                    err.set(t);
                }
            });
            RewindThread t2 = new RewindThread(() -> {
                try {
                    getM.invoke(rb, 0);
                } catch (Throwable t) {
                    err.set(t);
                }
            });
            t1.start();
            t2.start();
            RewindHooks.threadJoin(t1, "RingBufferTest.java", 1);
            RewindHooks.threadJoin(t2, "RingBufferTest.java", 2);
            assertNull(err.get());
        } finally {
            result = sched.endSession(null);
        }

        assertEquals("pass", result.status);
        Path eventsFile = tempDir.resolve("events.jsonl");
        assertTrue(Files.isRegularFile(eventsFile));
        String events = Files.readString(eventsFile, StandardCharsets.UTF_8);
        assertTrue(events.contains("MEM_WRITE"), "Expected MEM_WRITE array event in events.jsonl");
        assertTrue(events.contains("MEM_READ"), "Expected MEM_READ array event in events.jsonl");
        assertTrue(events.contains("array[0]"), "Expected array[0] resource in events.jsonl");
        assertTrue(events.contains("diag.data_race"), "Expected diag.data_race on unsynchronized RingBuffer array");
    }

    private static byte[] generateRingBufferBytes(String name) {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        cw.visit(V1_8, ACC_PUBLIC, name, null, "java/lang/Object", null);
        cw.visitField(ACC_PRIVATE | ACC_FINAL, "buffer", "[I", null, null).visitEnd();

        MethodVisitor init = cw.visitMethod(ACC_PUBLIC, "<init>", "(I)V", null, null);
        init.visitCode();
        init.visitVarInsn(ALOAD, 0);
        init.visitMethodInsn(INVOKESPECIAL, "java/lang/Object", "<init>", "()V", false);
        init.visitVarInsn(ALOAD, 0);
        init.visitVarInsn(ILOAD, 1);
        init.visitIntInsn(NEWARRAY, T_INT);
        init.visitFieldInsn(PUTFIELD, name, "buffer", "[I");
        init.visitInsn(RETURN);
        init.visitMaxs(0, 0);
        init.visitEnd();

        MethodVisitor put = cw.visitMethod(ACC_PUBLIC, "put", "(II)V", null, null);
        put.visitCode();
        put.visitVarInsn(ALOAD, 0);
        put.visitFieldInsn(GETFIELD, name, "buffer", "[I");
        put.visitVarInsn(ILOAD, 1);
        put.visitVarInsn(ILOAD, 2);
        put.visitInsn(IASTORE);
        put.visitInsn(RETURN);
        put.visitMaxs(0, 0);
        put.visitEnd();

        MethodVisitor get = cw.visitMethod(ACC_PUBLIC, "get", "(I)I", null, null);
        get.visitCode();
        get.visitVarInsn(ALOAD, 0);
        get.visitFieldInsn(GETFIELD, name, "buffer", "[I");
        get.visitVarInsn(ILOAD, 1);
        get.visitInsn(IALOAD);
        get.visitInsn(IRETURN);
        get.visitMaxs(0, 0);
        get.visitEnd();

        MethodVisitor scratch = cw.visitMethod(ACC_PUBLIC, "scratchSum", "()I", null, null);
        scratch.visitCode();
        scratch.visitInsn(ICONST_4);
        scratch.visitIntInsn(NEWARRAY, T_INT);
        scratch.visitVarInsn(ASTORE, 1);
        scratch.visitVarInsn(ALOAD, 1);
        scratch.visitInsn(ICONST_0);
        scratch.visitIntInsn(BIPUSH, 42);
        scratch.visitInsn(IASTORE);
        scratch.visitVarInsn(ALOAD, 1);
        scratch.visitInsn(ICONST_0);
        scratch.visitInsn(IALOAD);
        scratch.visitVarInsn(ALOAD, 1);
        scratch.visitInsn(ICONST_1);
        scratch.visitInsn(IALOAD);
        scratch.visitInsn(IADD);
        scratch.visitInsn(IRETURN);
        scratch.visitMaxs(0, 0);
        scratch.visitEnd();

        cw.visitEnd();
        return cw.toByteArray();
    }

    @Test
    void surgicalStrategyReproducesTargetedRaceInAtMostThreeSeeds(@TempDir Path tempDir) throws Exception {
        String name = "wave2b/SurgicalTarget";
        byte[] raw = generateSurgicalTargetBytes(name);
        ClassNode rawNode = parseClass(raw);

        TwoPassMethodAnalyzer.ClassAnalysis analysis = TwoPassMethodAnalyzer.analyze(
                raw, ClassSummaryIndex.empty(), false, false, false, false, false, null);

        int bciVictimRead = findFieldInsnBci(findMethod(rawNode, "victim"), analysis.getMethod("victim", "()V"), GETFIELD);
        int bciVictimWrite = findFieldInsnBci(findMethod(rawNode, "victim"), analysis.getMethod("victim", "()V"), PUTFIELD);
        int bciWriterWrite = findFieldInsnBci(findMethod(rawNode, "writer"), analysis.getMethod("writer", "()V"), PUTFIELD);
        assertTrue(bciVictimRead >= 0);
        assertTrue(bciVictimWrite > bciVictimRead);
        assertTrue(bciWriterWrite >= 0);

        String compactSpec = name + "#victim#()V@" + bciVictimRead + ":WINDOW_OPEN_AFTER,"
                + name + "#victim#()V@" + bciVictimWrite + ":WINDOW_CLOSE_BEFORE,"
                + name + "#writer#()V@" + bciWriterWrite + ":CONFLICT_WRITE";

        String jsonSpec = "["
                + "{\"class\":\"" + name + "\",\"method\":\"victim\",\"desc\":\"()V\",\"bci\":" + bciVictimRead + ",\"role\":\"WINDOW_OPEN_AFTER\"},"
                + "{\"class\":\"" + name + "\",\"method\":\"victim\",\"desc\":\"()V\",\"bci\":" + bciVictimWrite + ",\"role\":\"WINDOW_CLOSE_BEFORE\"},"
                + "{\"class\":\"" + name + "\",\"method\":\"writer\",\"desc\":\"()V\",\"bci\":" + bciWriterWrite + ",\"role\":\"CONFLICT_WRITE\"}"
                + "]";

        RewindSurgicalStrategy.TargetSpec parsedCompact = RewindSurgicalStrategy.parse(compactSpec);
        RewindSurgicalStrategy.TargetSpec parsedJson = RewindSurgicalStrategy.parse(jsonSpec);
        assertEquals(3, parsedCompact.size());
        assertEquals(parsedCompact.fingerprint(), parsedJson.fingerprint());

        byte[] transformed = transformClass(testLoader, name, raw, "full", false, null, compactSpec);
        ClassNode txNode = parseClass(transformed);

        MethodNode txVictim = findMethod(txNode, "victim");
        MethodNode txWriter = findMethod(txNode, "writer");
        MethodNode txPeek = findMethod(txNode, "peek");

        assertEquals(2, countMethodCalls(txVictim, null, "onSurgicalPoint"));
        assertEquals(1, countMethodCalls(txWriter, null, "onSurgicalPoint"));
        assertEquals(0, countMethodCalls(txPeek, null, "onSurgicalPoint"));
        assertEquals(0, countMethodCalls(txPeek, null, "onFieldAccess"));

        ByteArrayClassLoader loader = new ByteArrayClassLoader(testLoader);
        Class<?> targetCls = loader.define("wave2b.SurgicalTarget", transformed);
        Field valueField = targetCls.getField("value");
        Method victimM = targetCls.getMethod("victim");
        Method writerM = targetCls.getMethod("writer");

        boolean reproducedLostUpdate = false;
        for (long seed = 0L; seed < 3L; seed++) {
            RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
            cfg.runDir = tempDir.resolve("seed-" + seed);
            cfg.mode = RewindScheduler.Mode.RUN;
            cfg.strategy = RewindScheduler.Strategy.SURGICAL;
            cfg.seed = seed;
            cfg.targetBciSet = compactSpec;
            cfg.recordManifest = false;

            RewindScheduler sched = RewindScheduler.startSession(cfg);
            Object target = targetCls.getDeclaredConstructor().newInstance();
            try {
                RewindCountDownLatch ready = new RewindCountDownLatch(1);
                AtomicReference<Throwable> err = new AtomicReference<>();
                RewindThread tVictim = new RewindThread(() -> {
                    try {
                        ready.await();
                        victimM.invoke(target);
                    } catch (Throwable t) {
                        err.set(t);
                    }
                });
                RewindThread tWriter = new RewindThread(() -> {
                    try {
                        ready.await();
                        writerM.invoke(target);
                    } catch (Throwable t) {
                        err.set(t);
                    }
                });
                tVictim.start();
                tWriter.start();
                ready.countDown();
                RewindHooks.threadJoin(tVictim, "SurgicalTest.java", 1);
                RewindHooks.threadJoin(tWriter, "SurgicalTest.java", 2);
                assertNull(err.get());
            } finally {
                RewindScheduler.SessionResult res = sched.endSession(null);
                assertEquals("pass", res.status);
            }

            int observed = valueField.getInt(target);
            if (observed == 1) {
                reproducedLostUpdate = true;
                break;
            }
        }
        assertTrue(reproducedLostUpdate, "Expected check-then-act lost-update race (value == 1) within 3 seeds");
    }

    private static int findFieldInsnBci(
            MethodNode method,
            TwoPassMethodAnalyzer.MethodAnalysis analysis,
            int targetOpcode
    ) {
        int ord = 0;
        for (AbstractInsnNode insn = method.instructions.getFirst(); insn != null; insn = insn.getNext()) {
            int op = insn.getOpcode();
            if (op >= 0) {
                if (op == targetOpcode && insn instanceof FieldInsnNode) {
                    return analysis.getBciForRealInsn(ord);
                }
                ord++;
            }
        }
        return -1;
    }

    private static byte[] generateSurgicalTargetBytes(String name) {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        cw.visit(V1_8, ACC_PUBLIC, name, null, "java/lang/Object", null);
        cw.visitField(ACC_PUBLIC, "value", "I", null, null).visitEnd();

        MethodVisitor init = cw.visitMethod(ACC_PUBLIC, "<init>", "()V", null, null);
        init.visitCode();
        init.visitVarInsn(ALOAD, 0);
        init.visitMethodInsn(INVOKESPECIAL, "java/lang/Object", "<init>", "()V", false);
        init.visitInsn(RETURN);
        init.visitMaxs(0, 0);
        init.visitEnd();

        // void victim() { if (this.value == 0) { this.value = 1; } }
        MethodVisitor victim = cw.visitMethod(ACC_PUBLIC, "victim", "()V", null, null);
        victim.visitCode();
        victim.visitVarInsn(ALOAD, 0);
        victim.visitFieldInsn(GETFIELD, name, "value", "I");
        Label done = new Label();
        victim.visitJumpInsn(IFNE, done);
        victim.visitVarInsn(ALOAD, 0);
        victim.visitInsn(ICONST_1);
        victim.visitFieldInsn(PUTFIELD, name, "value", "I");
        victim.visitLabel(done);
        victim.visitInsn(RETURN);
        victim.visitMaxs(0, 0);
        victim.visitEnd();

        // void writer() { this.value = 2; }
        MethodVisitor writer = cw.visitMethod(ACC_PUBLIC, "writer", "()V", null, null);
        writer.visitCode();
        writer.visitVarInsn(ALOAD, 0);
        writer.visitInsn(ICONST_2);
        writer.visitFieldInsn(PUTFIELD, name, "value", "I");
        writer.visitInsn(RETURN);
        writer.visitMaxs(0, 0);
        writer.visitEnd();

        // int peek() { return this.value; } (non-targeted method)
        MethodVisitor peek = cw.visitMethod(ACC_PUBLIC, "peek", "()I", null, null);
        peek.visitCode();
        peek.visitVarInsn(ALOAD, 0);
        peek.visitFieldInsn(GETFIELD, name, "value", "I");
        peek.visitInsn(IRETURN);
        peek.visitMaxs(0, 0);
        peek.visitEnd();

        cw.visitEnd();
        return cw.toByteArray();
    }

    @Test
    void preTransformedJarCacheHitMissDeterminism(@TempDir Path tempDir) throws Exception {
        Path sourceJar = tempDir.resolve("input.jar");
        Path cacheDir = tempDir.resolve("jar-cache");
        byte[] classA = generateIndexedEfBytes("wave2b/JarClassA");
        byte[] classB = generatePureAndElisionBytes("wave2b/JarClassB");
        byte[] resourceBytes = "hello-resource\n".getBytes(StandardCharsets.UTF_8);

        try (JarOutputStream jos = new JarOutputStream(new BufferedOutputStream(Files.newOutputStream(sourceJar)))) {
            writeJarEntry(jos, "wave2b/JarClassA.class", classA);
            writeJarEntry(jos, "wave2b/JarClassB.class", classB);
            writeJarEntry(jos, "META-INF/sample.txt", resourceBytes);
        }

        String oldCacheDir = System.setProperty("rewind.jarCacheDir", cacheDir.toString());
        try {
            PreTransformedJarCache.resetForTests();
            String agentVersion = "2b-test";
            String flags1 = "gran=full|sr=false";
            PreTransformedJarCache.ClassTransformFn fn = (internalName, rawBytes) -> {
                byte[] copy = rawBytes.clone();
                if (copy.length > 0) {
                    // Deterministic marker transform without breaking header lookup tests.
                    return transformClass(testLoader, internalName, copy, "full", false, null, null);
                }
                return copy;
            };

            String expectedKey1 = PreTransformedJarCache.computeJarKey(sourceJar, agentVersion, flags1);
            Path expectedPath1 = PreTransformedJarCache.getCachedJarPath(cacheDir, expectedKey1);

            Path cached1 = PreTransformedJarCache.preTransformJar(sourceJar, cacheDir, agentVersion, flags1, fn);
            assertEquals(expectedPath1, cached1);
            assertTrue(Files.isRegularFile(cached1));
            assertEquals(1L, PreTransformedJarCache.getMisses());
            assertEquals(0L, PreTransformedJarCache.getHits());

            byte[] jarBytes1 = Files.readAllBytes(cached1);

            Path cached2 = PreTransformedJarCache.preTransformJar(sourceJar, cacheDir, agentVersion, flags1, fn);
            assertEquals(cached1, cached2);
            assertEquals(1L, PreTransformedJarCache.getMisses());
            assertEquals(1L, PreTransformedJarCache.getHits());
            assertArrayEquals(jarBytes1, Files.readAllBytes(cached2));

            byte[] expectedTransformedA;
            try (JarFile jf = new JarFile(cached1.toFile())) {
                JarEntry entryA = jf.getJarEntry("wave2b/JarClassA.class");
                assertNotNull(entryA);
                try (java.io.InputStream is = jf.getInputStream(entryA)) {
                    expectedTransformedA = is.readAllBytes();
                }

                JarEntry resEntry = jf.getJarEntry("META-INF/sample.txt");
                assertNotNull(resEntry);
                try (java.io.InputStream is = jf.getInputStream(resEntry)) {
                    assertArrayEquals(resourceBytes, is.readAllBytes());
                }
            }

            byte[] lookedUpA = PreTransformedJarCache.lookupClass(
                    sourceJar, "wave2b/JarClassA", agentVersion, flags1, classA);
            assertNotNull(lookedUpA);
            assertArrayEquals(expectedTransformedA, lookedUpA);
            assertEquals(2L, PreTransformedJarCache.getHits());

            String flags2 = "gran=sync|sr=true";
            String expectedKey2 = PreTransformedJarCache.computeJarKey(sourceJar, agentVersion, flags2);
            assertNotEquals(expectedKey1, expectedKey2);

            Path cached3 = PreTransformedJarCache.preTransformJar(sourceJar, cacheDir, agentVersion, flags2, fn);
            assertNotEquals(cached1, cached3);
            assertEquals(2L, PreTransformedJarCache.getMisses());
            assertTrue(Files.isRegularFile(cached3));

            byte[] jarBytes3 = Files.readAllBytes(cached3);
            PreTransformedJarCache.resetForTests();
            Files.delete(cached3);
            Path cached4 = PreTransformedJarCache.preTransformJar(sourceJar, cacheDir, agentVersion, flags2, fn);
            assertArrayEquals(jarBytes3, Files.readAllBytes(cached4));
        } finally {
            restoreProp("rewind.jarCacheDir", oldCacheDir);
            PreTransformedJarCache.resetForTests();
        }
    }

    private static void writeJarEntry(JarOutputStream jos, String name, byte[] bytes) throws Exception {
        JarEntry je = new JarEntry(name);
        je.setTime(0L);
        jos.putNextEntry(je);
        jos.write(bytes);
        jos.closeEntry();
    }
}
