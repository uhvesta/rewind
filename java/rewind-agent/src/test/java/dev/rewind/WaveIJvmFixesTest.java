package dev.rewind;

import dev.rewind.agent.BytecodeCache;
import dev.rewind.agent.ClassSummaryIndex;
import dev.rewind.agent.FieldMetaCache;
import dev.rewind.agent.RewindAgent;
import dev.rewind.agent.RewindClassTransformer;
import dev.rewind.agent.RewindRunner;
import dev.rewind.rt.EventLog;
import dev.rewind.rt.RewindCompletableFuture;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindStaticUndoLog;
import dev.rewind.rt.RewindThread;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;
import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Type;
import org.objectweb.asm.tree.AbstractInsnNode;
import org.objectweb.asm.tree.ClassNode;
import org.objectweb.asm.tree.FieldInsnNode;
import org.objectweb.asm.tree.LdcInsnNode;
import org.objectweb.asm.tree.MethodInsnNode;
import org.objectweb.asm.tree.MethodNode;

import javax.tools.JavaCompiler;
import javax.tools.JavaFileObject;
import javax.tools.StandardJavaFileManager;
import javax.tools.ToolProvider;
import java.io.BufferedReader;
import java.io.BufferedWriter;
import java.io.ByteArrayInputStream;
import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.IOException;
import java.io.InputStream;
import java.io.InputStreamReader;
import java.io.OutputStreamWriter;
import java.lang.module.Configuration;
import java.lang.module.ModuleDescriptor;
import java.lang.module.ModuleFinder;
import java.lang.module.ModuleReader;
import java.lang.module.ModuleReference;
import java.lang.reflect.Method;
import java.net.URI;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Collections;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.Optional;
import java.util.Set;
import java.util.concurrent.CancellationException;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CompletionStage;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;
import java.util.jar.Attributes;
import java.util.jar.JarEntry;
import java.util.jar.JarOutputStream;
import java.util.jar.Manifest;
import java.util.stream.Stream;

import static org.junit.jupiter.api.Assertions.*;
import static org.objectweb.asm.Opcodes.*;

@Timeout(60)
public class WaveIJvmFixesTest {

    private static final String[] PROPS = {
            "rewind.bytecodeCacheDir", "rewind.bytecodeCache", "rewind.jarCacheDir",
            "rewind.granularity", "rewind.staleReads", "rewind.lineSteps", "rewind.staticUndoLog",
            "rewind.classSummaryFile", "rewind.targetBciSet", "rewind.teardownJoinMs"
    };

    private final Map<String, String> savedProps = new HashMap<>();

    private static final class ByteArrayClassLoader extends ClassLoader {
        ByteArrayClassLoader(ClassLoader parent) {
            super(parent);
        }

        Class<?> define(String binaryName, byte[] bytes) {
            return defineClass(binaryName, bytes, 0, bytes.length);
        }
    }

    private static final class MapResourceClassLoader extends ClassLoader {
        private final Map<String, byte[]> rawBytes;
        private final Map<String, byte[]> transformedBytes;

        MapResourceClassLoader(
                ClassLoader parent,
                Map<String, byte[]> rawBytes,
                Map<String, byte[]> transformedBytes
        ) {
            super(parent);
            this.rawBytes = rawBytes;
            this.transformedBytes = transformedBytes;
        }

        @Override
        public InputStream getResourceAsStream(String name) {
            byte[] raw = rawBytes.get(name);
            if (raw != null) {
                return new ByteArrayInputStream(raw);
            }
            return super.getResourceAsStream(name);
        }

        @Override
        protected Class<?> findClass(String name) throws ClassNotFoundException {
            String internal = name.replace('.', '/');
            byte[] bytes = transformedBytes.get(internal);
            if (bytes != null) {
                return defineClass(name, bytes, 0, bytes.length);
            }
            throw new ClassNotFoundException(name);
        }
    }

    @FunctionalInterface
    private interface SessionBody {
        void run(RewindScheduler sched) throws Throwable;
    }

    @BeforeEach
    void savePropsAndReset() {
        for (String p : PROPS) {
            savedProps.put(p, System.getProperty(p));
            System.clearProperty(p);
        }
        Thread.interrupted();
        resetState();
    }

    @AfterEach
    void restorePropsAndReset() {
        Thread.interrupted();
        for (String p : PROPS) {
            restoreProp(p, savedProps.get(p));
        }
        resetState();
    }

    private static void resetState() {
        RewindStaticUndoLog.resetForTest();
        RewindHooks.resetInvalidatedFieldsForTest();
        ClassSummaryIndex.resetCacheForTest();
        BytecodeCache.resetForTests();
    }

    private static RewindScheduler.SessionConfig baseConfig(Path runDir, long seed) {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = seed;
        cfg.maxSteps = 100_000L;
        return cfg;
    }

    private static RewindScheduler.SessionResult runSessionReturningResult(
            RewindScheduler.SessionConfig cfg,
            SessionBody body
    ) throws Throwable {
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            body.run(sched);
        } catch (Throwable t) {
            err = t;
        }
        return sched.endSession(err);
    }

    // -------------------------------------------------------------------------
    // 1. I-JVM-01: Static rollback matches (name, descriptor) & retires if unresolved
    // -------------------------------------------------------------------------

    @Test
    void staticRollbackMatchesFieldNameAndDescriptorAcrossHierarchyAndRetiresWhenUnresolved() throws Exception {
        String baseName = "wavei/DescBase";
        String subName = "wavei/DescSub";
        String clientName = "wavei/DescClient";

        // Base { static String x = "base-init"; }
        ClassWriter baseCw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        baseCw.visit(V1_8, ACC_PUBLIC, baseName, null, "java/lang/Object", null);
        baseCw.visitField(ACC_PUBLIC | ACC_STATIC, "x", "Ljava/lang/String;", null, null).visitEnd();
        MethodVisitor bClinit = baseCw.visitMethod(ACC_STATIC, "<clinit>", "()V", null, null);
        bClinit.visitCode();
        bClinit.visitLdcInsn("base-init");
        bClinit.visitFieldInsn(PUTSTATIC, baseName, "x", "Ljava/lang/String;");
        bClinit.visitInsn(RETURN);
        bClinit.visitMaxs(0, 0);
        bClinit.visitEnd();
        baseCw.visitEnd();
        byte[] rawBase = baseCw.toByteArray();

        // Sub extends Base { static Integer x = Integer.valueOf(7); }
        ClassWriter subCw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        subCw.visit(V1_8, ACC_PUBLIC, subName, null, baseName, null);
        subCw.visitField(ACC_PUBLIC | ACC_STATIC, "x", "Ljava/lang/Integer;", null, null).visitEnd();
        MethodVisitor sClinit = subCw.visitMethod(ACC_STATIC, "<clinit>", "()V", null, null);
        sClinit.visitCode();
        sClinit.visitIntInsn(BIPUSH, 7);
        sClinit.visitMethodInsn(INVOKESTATIC, "java/lang/Integer", "valueOf", "(I)Ljava/lang/Integer;", false);
        sClinit.visitFieldInsn(PUTSTATIC, subName, "x", "Ljava/lang/Integer;");
        sClinit.visitInsn(RETURN);
        sClinit.visitMaxs(0, 0);
        sClinit.visitEnd();
        subCw.visitEnd();
        byte[] rawSub = subCw.toByteArray();

        // Client:
        // - writeStringViaSub(String): PUTSTATIC Sub.x:Ljava/lang/String;  (JVMS resolves to Base.x)
        // - writeIntegerViaSub(Integer): PUTSTATIC Sub.x:Ljava/lang/Integer; (JVMS resolves to Sub.x)
        ClassWriter clientCw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        clientCw.visit(V1_8, ACC_PUBLIC, clientName, null, "java/lang/Object", null);
        MethodVisitor writeStr = clientCw.visitMethod(
                ACC_PUBLIC | ACC_STATIC, "writeStringViaSub", "(Ljava/lang/String;)V", null, null);
        writeStr.visitCode();
        writeStr.visitVarInsn(ALOAD, 0);
        writeStr.visitFieldInsn(PUTSTATIC, subName, "x", "Ljava/lang/String;");
        writeStr.visitInsn(RETURN);
        writeStr.visitMaxs(0, 0);
        writeStr.visitEnd();

        MethodVisitor writeInt = clientCw.visitMethod(
                ACC_PUBLIC | ACC_STATIC, "writeIntegerViaSub", "(Ljava/lang/Integer;)V", null, null);
        writeInt.visitCode();
        writeInt.visitVarInsn(ALOAD, 0);
        writeInt.visitFieldInsn(PUTSTATIC, subName, "x", "Ljava/lang/Integer;");
        writeInt.visitInsn(RETURN);
        writeInt.visitMaxs(0, 0);
        writeInt.visitEnd();
        clientCw.visitEnd();
        byte[] rawClient = clientCw.toByteArray();

        // Case A: Resource-less loader AND Client transformed BEFORE Base/Sub (forces runtime resolution!)
        ByteArrayClassLoader noResLoader = new ByteArrayClassLoader(WaveIJvmFixesTest.class.getClassLoader());
        byte[] trClientNoRes = transformWithLoader(noResLoader, clientName, rawClient, "full", true);
        byte[] trBaseNoRes = transformWithLoader(noResLoader, baseName, rawBase, "full", true);
        byte[] trSubNoRes = transformWithLoader(noResLoader, subName, rawSub, "full", true);

        Class<?> clsBaseA = noResLoader.define(baseName.replace('/', '.'), trBaseNoRes);
        Class<?> clsSubA = noResLoader.define(subName.replace('/', '.'), trSubNoRes);
        Class<?> clsClientA = noResLoader.define(clientName.replace('/', '.'), trClientNoRes);

        assertEquals("base-init", clsBaseA.getDeclaredField("x").get(null));
        assertEquals(7, clsSubA.getDeclaredField("x").get(null));

        RewindStaticUndoLog.beginEpoch();
        clsClientA.getMethod("writeStringViaSub", String.class).invoke(null, "dirty-base");
        assertEquals("dirty-base", clsBaseA.getDeclaredField("x").get(null));
        assertEquals(7, clsSubA.getDeclaredField("x").get(null), "Sub.x must be untouched");
        assertTrue(RewindStaticUndoLog.rollbackEpoch(), "retire=" + RewindStaticUndoLog.getRetireReason());
        assertEquals("base-init", clsBaseA.getDeclaredField("x").get(null),
                "PUTSTATIC Sub.x:Ljava/lang/String; must roll back Base.x");
        assertEquals(7, clsSubA.getDeclaredField("x").get(null),
                "PUTSTATIC Sub.x:Ljava/lang/String; must never overwrite Sub.x");

        // Also mutate BOTH in the same epoch under resource-bearing loader (transform-time resolution)
        RewindStaticUndoLog.resetForTest();
        Map<String, byte[]> rawMap = new HashMap<>();
        rawMap.put(baseName + ".class", rawBase);
        rawMap.put(subName + ".class", rawSub);
        rawMap.put(clientName + ".class", rawClient);
        Map<String, byte[]> transMap = new HashMap<>();
        MapResourceClassLoader resLoader = new MapResourceClassLoader(
                WaveIJvmFixesTest.class.getClassLoader(), rawMap, transMap);
        transMap.put(baseName, transformWithLoader(resLoader, baseName, rawBase, "full", true));
        transMap.put(subName, transformWithLoader(resLoader, subName, rawSub, "full", true));
        transMap.put(clientName, transformWithLoader(resLoader, clientName, rawClient, "full", true));

        Class<?> clsBaseB = Class.forName(baseName.replace('/', '.'), true, resLoader);
        Class<?> clsSubB = Class.forName(subName.replace('/', '.'), true, resLoader);
        Class<?> clsClientB = Class.forName(clientName.replace('/', '.'), true, resLoader);

        RewindStaticUndoLog.beginEpoch();
        clsClientB.getMethod("writeStringViaSub", String.class).invoke(null, "dirty-base-2");
        clsClientB.getMethod("writeIntegerViaSub", Integer.class).invoke(null, 99);
        assertEquals("dirty-base-2", clsBaseB.getDeclaredField("x").get(null));
        assertEquals(99, clsSubB.getDeclaredField("x").get(null));
        assertTrue(RewindStaticUndoLog.rollbackEpoch(), "retire=" + RewindStaticUndoLog.getRetireReason());
        assertEquals("base-init", clsBaseB.getDeclaredField("x").get(null));
        assertEquals(7, clsSubB.getDeclaredField("x").get(null));

        // FieldMetaCache descriptor-aware hierarchy lookup: final int Sub.x vs mutable String Base.x
        FieldMetaCache cache = new FieldMetaCache();
        ClassWriter baseFinalShadow = new ClassWriter(0);
        baseFinalShadow.visit(V1_8, ACC_PUBLIC, "wavei/MetaBase", null, "java/lang/Object", null);
        baseFinalShadow.visitField(ACC_PUBLIC | ACC_STATIC, "x", "Ljava/lang/String;", null, null).visitEnd();
        baseFinalShadow.visitEnd();

        ClassWriter subFinalShadow = new ClassWriter(0);
        subFinalShadow.visit(V1_8, ACC_PUBLIC, "wavei/MetaSub", null, "wavei/MetaBase", null);
        subFinalShadow.visitField(ACC_PUBLIC | ACC_STATIC | ACC_FINAL, "x", "I", null, null).visitEnd();
        subFinalShadow.visitEnd();

        ClassLoader metaLoader = new ByteArrayClassLoader(WaveIJvmFixesTest.class.getClassLoader());
        cache.registerClassFromBytes(metaLoader, "wavei/MetaBase", baseFinalShadow.toByteArray());
        cache.registerClassFromBytes(metaLoader, "wavei/MetaSub", subFinalShadow.toByteArray());
        assertEquals("wavei/MetaBase",
                cache.findDeclaringClassInfo(metaLoader, "wavei/MetaSub", "x", "Ljava/lang/String;").getInternalName());
        assertEquals("wavei/MetaSub",
                cache.findDeclaringClassInfo(metaLoader, "wavei/MetaSub", "x", "I").getInternalName());
        assertFalse(cache.shouldSkipField(metaLoader, "wavei/MetaSub", "x", "Ljava/lang/String;"));
        assertTrue(cache.shouldSkipField(metaLoader, "wavei/MetaSub", "x", "I"));

        // When exact (name, descriptor) cannot be established at runtime, refuse loader reuse and leave Sub.x alone
        RewindStaticUndoLog.resetForTest();
        int badDescSlot = RewindStaticUndoLog.registerStaticField(subName, "x", "Ljava/lang/Double;");
        RewindStaticUndoLog.beginEpoch();
        RewindStaticUndoLog.onBeforePutStatic(clsSubB, badDescSlot);
        assertFalse(RewindStaticUndoLog.rollbackEpoch(),
                "Unresolvable exact (name, descriptor) must refuse loader reuse");
        assertEquals(7, clsSubB.getDeclaredField("x").get(null));
        assertEquals("base-init", clsBaseB.getDeclaredField("x").get(null));
    }

    // -------------------------------------------------------------------------
    // 2. I-JVM-02: Inherited field aliases emit canonical declaring owner
    // -------------------------------------------------------------------------

    @Test
    void inheritedFieldAliasesEmitCanonicalDeclaringOwnerWhilePreservingSymbolicOpcodeOwner(@TempDir Path dir)
            throws Throwable {
        String baseName = "wavei/AliasBase";
        String subName = "wavei/AliasSub";
        String accessorName = "wavei/AliasAccessor";

        ClassWriter baseCw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        baseCw.visit(V1_8, ACC_PUBLIC, baseName, null, "java/lang/Object", null);
        baseCw.visitField(ACC_PUBLIC | ACC_STATIC, "x", "I", null, null).visitEnd();
        baseCw.visitField(ACC_PUBLIC | ACC_STATIC | ACC_VOLATILE, "vx", "I", null, null).visitEnd();
        baseCw.visitField(ACC_PUBLIC, "inst", "I", null, null).visitEnd();
        MethodVisitor bInit = baseCw.visitMethod(ACC_PUBLIC, "<init>", "()V", null, null);
        bInit.visitCode();
        bInit.visitVarInsn(ALOAD, 0);
        bInit.visitMethodInsn(INVOKESPECIAL, "java/lang/Object", "<init>", "()V", false);
        bInit.visitInsn(RETURN);
        bInit.visitMaxs(0, 0);
        bInit.visitEnd();
        baseCw.visitEnd();
        byte[] rawBase = baseCw.toByteArray();

        ClassWriter subCw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        subCw.visit(V1_8, ACC_PUBLIC, subName, null, baseName, null);
        MethodVisitor sInit = subCw.visitMethod(ACC_PUBLIC, "<init>", "()V", null, null);
        sInit.visitCode();
        sInit.visitVarInsn(ALOAD, 0);
        sInit.visitMethodInsn(INVOKESPECIAL, baseName, "<init>", "()V", false);
        sInit.visitInsn(RETURN);
        sInit.visitMaxs(0, 0);
        sInit.visitEnd();
        subCw.visitEnd();
        byte[] rawSub = subCw.toByteArray();

        ClassWriter accCw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        accCw.visit(V1_8, ACC_PUBLIC, accessorName, null, "java/lang/Object", null);

        MethodVisitor writeSub = accCw.visitMethod(ACC_PUBLIC | ACC_STATIC, "writeSub", "(I)V", null, null);
        writeSub.visitCode();
        writeSub.visitVarInsn(ILOAD, 0);
        writeSub.visitFieldInsn(PUTSTATIC, subName, "x", "I");
        writeSub.visitInsn(RETURN);
        writeSub.visitMaxs(0, 0);
        writeSub.visitEnd();

        MethodVisitor readBase = accCw.visitMethod(ACC_PUBLIC | ACC_STATIC, "readBase", "()I", null, null);
        readBase.visitCode();
        readBase.visitFieldInsn(GETSTATIC, baseName, "x", "I");
        readBase.visitInsn(IRETURN);
        readBase.visitMaxs(0, 0);
        readBase.visitEnd();

        MethodVisitor readSub = accCw.visitMethod(ACC_PUBLIC | ACC_STATIC, "readSub", "()I", null, null);
        readSub.visitCode();
        readSub.visitFieldInsn(GETSTATIC, subName, "x", "I");
        readSub.visitInsn(IRETURN);
        readSub.visitMaxs(0, 0);
        readSub.visitEnd();

        MethodVisitor writeSubVol = accCw.visitMethod(ACC_PUBLIC | ACC_STATIC, "writeSubVol", "(I)V", null, null);
        writeSubVol.visitCode();
        writeSubVol.visitVarInsn(ILOAD, 0);
        writeSubVol.visitFieldInsn(PUTSTATIC, subName, "vx", "I");
        writeSubVol.visitInsn(RETURN);
        writeSubVol.visitMaxs(0, 0);
        writeSubVol.visitEnd();

        MethodVisitor readBaseVol = accCw.visitMethod(ACC_PUBLIC | ACC_STATIC, "readBaseVol", "()I", null, null);
        readBaseVol.visitCode();
        readBaseVol.visitFieldInsn(GETSTATIC, baseName, "vx", "I");
        readBaseVol.visitInsn(IRETURN);
        readBaseVol.visitMaxs(0, 0);
        readBaseVol.visitEnd();

        MethodVisitor writeInstSub = accCw.visitMethod(
                ACC_PUBLIC | ACC_STATIC, "writeInstSub", "(L" + subName + ";I)V", null, null);
        writeInstSub.visitCode();
        writeInstSub.visitVarInsn(ALOAD, 0);
        writeInstSub.visitVarInsn(ILOAD, 1);
        writeInstSub.visitFieldInsn(PUTFIELD, subName, "inst", "I");
        writeInstSub.visitInsn(RETURN);
        writeInstSub.visitMaxs(0, 0);
        writeInstSub.visitEnd();

        MethodVisitor readInstSub = accCw.visitMethod(
                ACC_PUBLIC | ACC_STATIC, "readInstSub", "(L" + subName + ";)I", null, null);
        readInstSub.visitCode();
        readInstSub.visitVarInsn(ALOAD, 0);
        readInstSub.visitFieldInsn(GETFIELD, subName, "inst", "I");
        readInstSub.visitInsn(IRETURN);
        readInstSub.visitMaxs(0, 0);
        readInstSub.visitEnd();

        accCw.visitEnd();
        byte[] rawAcc = accCw.toByteArray();

        Map<String, byte[]> rawMap = new HashMap<>();
        rawMap.put(baseName + ".class", rawBase);
        rawMap.put(subName + ".class", rawSub);
        rawMap.put(accessorName + ".class", rawAcc);
        Map<String, byte[]> transMap = new HashMap<>();
        MapResourceClassLoader loader = new MapResourceClassLoader(
                WaveIJvmFixesTest.class.getClassLoader(), rawMap, transMap);

        byte[] trBase = transformWithLoader(loader, baseName, rawBase, "full", false);
        byte[] trSub = transformWithLoader(loader, subName, rawSub, "full", false);
        byte[] trAcc = transformWithLoader(loader, accessorName, rawAcc, "full", false);
        byte[] trAccStale = transformWithLoader(loader, accessorName, rawAcc, "full", false, true);

        // Bytecode check: onFieldAccess receives canonical Base owner for BOTH Sub.* and Base.*,
        // while actual GETSTATIC/PUTSTATIC/GETFIELD/PUTFIELD instructions preserve symbolic Sub owner.
        for (byte[] accBytes : new byte[][]{trAcc, trAccStale}) {
            ClassNode cn = new ClassNode();
            new ClassReader(accBytes).accept(cn, 0);

            for (String mName : new String[]{"writeSub", "readBase", "readSub", "writeSubVol", "readBaseVol", "writeInstSub", "readInstSub"}) {
                MethodNode mn = findMethod(cn, mName);
                assertNotNull(mn, mName);
                List<String> hookOwners = extractOnFieldAccessOwners(mn);
                assertFalse(hookOwners.isEmpty(), "Expected onFieldAccess in " + mName);
                for (String ownerArg : hookOwners) {
                    assertEquals(baseName, ownerArg,
                            "Expected canonical owner " + baseName + " in " + mName + ", got " + hookOwners);
                }
            }
            assertTrue(hasFieldInsn(findMethod(cn, "writeSub"), PUTSTATIC, subName, "x"),
                    "Actual PUTSTATIC must preserve symbolic owner Sub");
            assertTrue(hasFieldInsn(findMethod(cn, "readSub"), GETSTATIC, subName, "x"),
                    "Actual GETSTATIC must preserve symbolic owner Sub");
            assertTrue(hasFieldInsn(findMethod(cn, "readBase"), GETSTATIC, baseName, "x"));
            assertTrue(hasFieldInsn(findMethod(cn, "writeInstSub"), PUTFIELD, subName, "inst"),
                    "Actual PUTFIELD must preserve symbolic owner Sub");
            assertTrue(hasFieldInsn(findMethod(cn, "readInstSub"), GETFIELD, subName, "inst"),
                    "Actual GETFIELD must preserve symbolic owner Sub");
        }

        ClassNode staleCn = new ClassNode();
        new ClassReader(trAccStale).accept(staleCn, 0);
        assertEquals(Collections.singletonList(baseName),
                extractHookOwnerArgs(findMethod(staleCn, "writeSub"), "recordNonVolatileWrite"));
        assertEquals(Collections.singletonList(baseName),
                extractHookOwnerArgs(findMethod(staleCn, "readSub"), "maybeStaleReadInt"));
        assertEquals(Collections.singletonList(baseName),
                extractHookOwnerArgs(findMethod(staleCn, "writeInstSub"), "recordNonVolatileWrite"));
        assertEquals(Collections.singletonList(baseName),
                extractHookOwnerArgs(findMethod(staleCn, "readInstSub"), "maybeStaleReadInt"));

        transMap.put(baseName, trBase);
        transMap.put(subName, trSub);
        transMap.put(accessorName, trAcc);
        Class<?> accCls = Class.forName(accessorName.replace('/', '.'), true, loader);

        // Runtime 1: Data race detection unites Sub.x write and Base.x read under Base#x
        Path raceDir = dir.resolve("alias-race");
        RewindScheduler.SessionConfig raceCfg = baseConfig(raceDir, 101L);
        raceCfg.detectRaces = true;
        RewindScheduler.SessionResult raceRes = runSessionReturningResult(raceCfg, sched -> {
            RewindThread writer = new RewindThread(() -> {
                try {
                    accCls.getMethod("writeSub", int.class).invoke(null, 42);
                } catch (Throwable t) {
                    throw new RuntimeException(t);
                }
            }, "alias-writer");
            writer.start();
            RewindHooks.threadJoin(writer, "WaveIJvmFixesTest.java", 1);
            // Concurrent-ish check: do another unsynchronized pair where T1 & T2 are concurrent
        });
        assertEquals("pass", raceRes.status);

        Path realRaceDir = dir.resolve("alias-real-race");
        RewindScheduler.SessionConfig realRaceCfg = baseConfig(realRaceDir, 102L);
        realRaceCfg.detectRaces = true;
        RewindScheduler.SessionResult realRaceRes = runSessionReturningResult(realRaceCfg, sched -> {
            AtomicBoolean done = new AtomicBoolean(false);
            RewindThread writer = new RewindThread(() -> {
                try {
                    accCls.getMethod("writeSub", int.class).invoke(null, 77);
                } catch (Throwable t) {
                    throw new RuntimeException(t);
                }
                done.set(true);
            }, "alias-race-writer");
            writer.start();
            while (!done.get()) {
                RewindHooks.threadYield("WaveIJvmFixesTest.java", 2);
            }
            int v = (Integer) accCls.getMethod("readBase").invoke(null);
            assertEquals(77, v);
            RewindHooks.threadJoin(writer, "WaveIJvmFixesTest.java", 3);
        });
        assertEquals("pass", realRaceRes.status);
        List<EventLog.CanonicalEvent> realRaceEvents = EventLog.readAll(realRaceDir.resolve("events.jsonl"));
        assertTrue(realRaceEvents.stream().anyMatch(e -> "diag.data_race".equals(e.op)
                        && (baseName.replace('/', '.') + "#x").equals(e.res)),
                "Expected diag.data_race on canonical Base#x for Sub.x write vs Base.x read: " + realRaceEvents);

        // Runtime 2: Volatile Sub.vx write -> Base.vx read establishes happens-before (no false race on Base.x)
        Path volDir = dir.resolve("alias-volatile-hb");
        RewindScheduler.SessionConfig volCfg = baseConfig(volDir, 103L);
        volCfg.detectRaces = true;
        RewindScheduler.SessionResult volRes = runSessionReturningResult(volCfg, sched -> {
            RewindThread writer = new RewindThread(() -> {
                try {
                    accCls.getMethod("writeSub", int.class).invoke(null, 88);
                    accCls.getMethod("writeSubVol", int.class).invoke(null, 1);
                } catch (Throwable t) {
                    throw new RuntimeException(t);
                }
            }, "alias-vol-writer");
            writer.start();
            while ((Integer) accCls.getMethod("readBaseVol").invoke(null) == 0) {
                RewindHooks.threadYield("WaveIJvmFixesTest.java", 4);
            }
            int v = (Integer) accCls.getMethod("readBase").invoke(null);
            assertEquals(88, v);
            RewindHooks.threadJoin(writer, "WaveIJvmFixesTest.java", 5);
        });
        assertEquals("pass", volRes.status);
        List<EventLog.CanonicalEvent> volEvents = EventLog.readAll(volDir.resolve("events.jsonl"));
        assertTrue(volEvents.stream().noneMatch(e -> "diag.data_race".equals(e.op)),
                "Volatile Sub.vx -> Base.vx must establish HB without false data race: " + volEvents);

        // Runtime 3: sharedFieldsOnly classifies Sub.x and Base.x as one shared field
        Path sharedDir = dir.resolve("alias-shared-fields");
        RewindScheduler.SessionConfig sharedCfg = baseConfig(sharedDir, 104L);
        sharedCfg.sharedFieldsOnly = true;
        RewindScheduler.SessionResult sharedRes = runSessionReturningResult(sharedCfg, sched -> {
            AtomicBoolean written = new AtomicBoolean(false);
            AtomicBoolean doneReading = new AtomicBoolean(false);
            RewindThread writer = new RewindThread(() -> {
                try {
                    accCls.getMethod("writeSub", int.class).invoke(null, 123);
                } catch (Throwable t) {
                    throw new RuntimeException(t);
                }
                written.set(true);
                while (!doneReading.get()) {
                    RewindHooks.threadYield("WaveIJvmFixesTest.java", 8);
                }
            }, "alias-shared-writer");
            writer.start();
            while (!written.get()) {
                RewindHooks.threadYield("WaveIJvmFixesTest.java", 6);
            }
            accCls.getMethod("readBase").invoke(null);
            doneReading.set(true);
            RewindHooks.threadJoin(writer, "WaveIJvmFixesTest.java", 7);
        });
        assertEquals("pass", sharedRes.status);
        List<EventLog.CanonicalEvent> sharedEvents = EventLog.readAll(sharedDir.resolve("events.jsonl"));
        assertTrue(sharedEvents.stream().anyMatch(e ->
                        e.kind == EventLog.EventKind.MEM_READ && (baseName + ".x").equals(e.res)),
                "Expected MEM_READ on canonical Base.x under sharedFieldsOnly: " + sharedEvents);

        // Runtime 4: Direct RewindHooks.onFieldAccess("Sub", "x", ...) also canonicalizes in RewindScheduler
        Path directDir = dir.resolve("alias-direct-scheduler");
        RewindScheduler.SessionConfig directCfg = baseConfig(directDir, 105L);
        directCfg.detectRaces = true;
        ClassLoader prevTccl = Thread.currentThread().getContextClassLoader();
        Thread.currentThread().setContextClassLoader(loader);
        try {
            RewindScheduler.SessionResult directRes = runSessionReturningResult(directCfg, sched -> {
                AtomicBoolean written = new AtomicBoolean(false);
                RewindThread writer = new RewindThread(() -> {
                    RewindHooks.onFieldAccess(subName, "x", true, "Direct.java", 1);
                    written.set(true);
                }, "direct-alias-writer");
                writer.start();
                while (!written.get()) {
                    RewindHooks.threadYield("Direct.java", 2);
                }
                RewindHooks.onFieldAccess(baseName, "x", false, "Direct.java", 3);
                RewindHooks.threadJoin(writer, "Direct.java", 4);
            });
            assertEquals("pass", directRes.status);
            List<EventLog.CanonicalEvent> directEvents = EventLog.readAll(directDir.resolve("events.jsonl"));
            assertTrue(directEvents.stream().anyMatch(e -> "diag.data_race".equals(e.op)
                            && (baseName.replace('/', '.') + "#x").equals(e.res)),
                    "RewindScheduler must canonicalize Sub.x -> Base.x even on direct hook call: " + directEvents);
        } finally {
            Thread.currentThread().setContextClassLoader(prevTccl);
        }
    }

    // -------------------------------------------------------------------------
    // 3. I-JVM-03: Unregistered plain Thread named "rewind-watchdog" is NOT internal
    // -------------------------------------------------------------------------

    @Test
    void unregisteredPlainThreadNamedWatchdogIsNotInternalAndCannotBypassSchedulingOrRetirement(@TempDir Path dir)
            throws Throwable {
        Method isJvmInternal = RewindScheduler.class.getDeclaredMethod("isJvmInternalThread", String.class);
        isJvmInternal.setAccessible(true);
        Method isRewindRuntimeInternal =
                RewindScheduler.class.getDeclaredMethod("isRewindRuntimeInternalThread", String.class);
        isRewindRuntimeInternal.setAccessible(true);
        Method isJvmInternalObj = RewindScheduler.class.getDeclaredMethod("isJvmInternalThreadObj", Thread.class);
        isJvmInternalObj.setAccessible(true);

        // JVM housekeeping classification stays separate from Rewind runtime names
        assertTrue((Boolean) isJvmInternal.invoke(null, "Finalizer"));
        assertTrue((Boolean) isJvmInternal.invoke(null, "Reference Handler"));
        assertTrue((Boolean) isJvmInternal.invoke(null, "Signal Dispatcher"));
        assertFalse((Boolean) isJvmInternal.invoke(null, "rewind-watchdog"));
        assertFalse((Boolean) isJvmInternal.invoke(null, "rewind-parent-guard"));
        assertFalse((Boolean) isJvmInternal.invoke(null, "rewind-stdin-sentinel"));
        assertTrue((Boolean) isRewindRuntimeInternal.invoke(null, "rewind-watchdog"));
        assertTrue((Boolean) isRewindRuntimeInternal.invoke(null, "rewind-parent-guard"));
        assertTrue((Boolean) isRewindRuntimeInternal.invoke(null, "rewind-stdin-sentinel"));

        // Unregistered plain java.lang.Thread named "rewind-watchdog" (and sibling runtime names) is NOT internal
        Thread plainWatchdog = new Thread(() -> {}, "rewind-watchdog");
        Thread plainParentGuard = new Thread(() -> {}, "rewind-parent-guard");
        Thread plainStdinSentinel = new Thread(() -> {}, "rewind-stdin-sentinel");
        assertFalse((Boolean) isJvmInternalObj.invoke(null, plainWatchdog),
                "Unregistered plain Thread named rewind-watchdog must NOT be treated as internal");
        assertFalse((Boolean) isJvmInternalObj.invoke(null, plainParentGuard));
        assertFalse((Boolean) isJvmInternalObj.invoke(null, plainStdinSentinel));

        // Explicit identity registration marks a plain Thread internal
        Thread registeredPlain = new Thread(() -> {}, "rewind-watchdog");
        RewindScheduler.registerRuntimeInternalThread(registeredPlain);
        assertTrue((Boolean) isJvmInternalObj.invoke(null, registeredPlain));
        assertFalse((Boolean) isJvmInternalObj.invoke(null, plainWatchdog),
                "Registration must be per-Thread identity, never by name");

        // Under UnmanagedThreadPolicy.FAIL, unregistered plain Thread named "rewind-watchdog" cannot bypass scheduling
        RewindScheduler.SessionConfig failCfg = baseConfig(dir.resolve("plain-watchdog-fail"), 301L);
        failCfg.unmanagedPolicy = RewindScheduler.UnmanagedThreadPolicy.FAIL;
        failCfg.failOnUnmanaged = true;
        AtomicReference<Throwable> threadErr = new AtomicReference<>();
        Thread rogueFail = new Thread(() -> {
            try {
                RewindHooks.onStep("WaveI", "WaveI.java", 10, "line");
            } catch (Throwable t) {
                threadErr.set(t);
            }
        }, "rewind-watchdog");
        RewindScheduler.SessionResult failRes = runSessionReturningResult(failCfg, sched -> {
            rogueFail.start();
            rogueFail.join(5_000L);
        });
        assertEquals("unmanaged_error", failRes.status);
        assertNotNull(failRes.failure);
        assertEquals("unmanaged_thread", failRes.failure.kind);
        assertNotNull(threadErr.get());

        // Surviving unregistered plain Thread named "rewind-watchdog" retires warm worker via survivingThreads
        System.setProperty(RewindScheduler.TEARDOWN_JOIN_MS_PROPERTY, "50");
        Path classesDir = dir.resolve("classes-ijvm03");
        String targetSrc = ""
                + "package wavei;\n"
                + "import java.util.concurrent.atomic.AtomicBoolean;\n"
                + "public class PlainWatchdogSpoofTarget {\n"
                + "    public static void main(String[] args) throws Exception {\n"
                + "        AtomicBoolean started = new AtomicBoolean(false);\n"
                + "        Runnable body = () -> {\n"
                + "            started.set(true);\n"
                + "            for (int i = 0; i < 400; i++) {\n"
                + "                try { Thread.sleep(50L); } catch (Throwable ignored) {}\n"
                + "            }\n"
                + "        };\n"
                + "        Thread spoof = Thread.class.getConstructor(Runnable.class, String.class)\n"
                + "                .newInstance(body, \"rewind-watchdog\");\n"
                + "        spoof.setDaemon(true);\n"
                + "        spoof.start();\n"
                + "        long deadline = System.nanoTime() + 5_000_000_000L;\n"
                + "        while (!started.get() && System.nanoTime() < deadline) {\n"
                + "            Thread.onSpinWait();\n"
                + "        }\n"
                + "    }\n"
                + "}\n";
        String cleanSrc = ""
                + "package wavei;\n"
                + "public class CleanTarget {\n"
                + "    public static void main(String[] args) {}\n"
                + "}\n";
        Map<String, String> srcs = new HashMap<>();
        srcs.put("wavei/PlainWatchdogSpoofTarget.java", targetSrc);
        srcs.put("wavei/CleanTarget.java", cleanSrc);
        compileSources(classesDir, srcs);

        Process proc = startWarmServer(dir, classesDir, dir.resolve("ijvm03-stderr.log"), 50L, true);
        try (BufferedWriter stdin = new BufferedWriter(new OutputStreamWriter(proc.getOutputStream(), StandardCharsets.UTF_8));
             BufferedReader stdout = new BufferedReader(new InputStreamReader(proc.getInputStream(), StandardCharsets.UTF_8))) {
            stdin.write("{\"op\":\"ping\",\"requestId\":\"ijvm03-ping\"}\n");
            stdin.flush();
            assertNotNull(stdout.readLine());

            // 1) Clean target with real rewind-parent-guard / rewind-stdin-sentinel active stays reusable:true
            Path cleanRunDir = dir.resolve("ijvm03-clean-run");
            Files.createDirectories(cleanRunDir);
            stdin.write(buildRunRequest("req-clean", "ijvm03-clean", cleanRunDir, 1L, "wavei.CleanTarget", "main") + "\n");
            stdin.flush();
            Map<String, Object> cleanReply = RewindRunner.parseJsonObject(stdout.readLine());
            assertEquals(Boolean.TRUE, cleanReply.get("reusable"),
                    "Registered runner internal threads must not break warm reusability: " + cleanReply);

            // 2) Spoofed plain Thread named "rewind-watchdog" must NOT be exempted and must set reusable:false
            Path spoofRunDir = dir.resolve("ijvm03-spoof-run");
            Files.createDirectories(spoofRunDir);
            stdin.write(buildRunRequest(
                    "req-spoof", "ijvm03-spoof", spoofRunDir, 2L, "wavei.PlainWatchdogSpoofTarget", "main") + "\n");
            stdin.flush();
            Map<String, Object> spoofReply = RewindRunner.parseJsonObject(stdout.readLine());
            assertEquals(Boolean.FALSE, spoofReply.get("reusable"),
                    "Unregistered plain Thread named rewind-watchdog must retire warm worker: " + spoofReply);
            String retireReason = (String) spoofReply.get("retireReason");
            assertNotNull(retireReason);
            assertTrue(retireReason.startsWith("surviving_threads:") && retireReason.contains("rewind-watchdog"),
                    "Expected surviving_threads mentioning rewind-watchdog, got: " + retireReason);

            stdin.write("{\"op\":\"shutdown\"}\n");
            stdin.flush();
            stdout.readLine();
        }
        assertTrue(proc.waitFor(15, TimeUnit.SECONDS));
        assertEquals(0, proc.exitValue());
    }

    // -------------------------------------------------------------------------
    // 4. I-JVM-04: Static undo reflection guards LinkageError & access failures
    // -------------------------------------------------------------------------

    @Test
    void staticUndoReflectionGuardsLinkageAndAccessErrorsWhilePreservingClinitFailure() throws Exception {
        // Part A: Class with an unrelated field whose type is absent at runtime causes
        // getDeclaredField/getDeclaredFields to throw NoClassDefFoundError; PUTSTATIC on int field must succeed
        // and retire the loader.
        String linkageName = "wavei/BrokenSiblingFieldClass";
        ClassWriter lcw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        lcw.visit(V1_8, ACC_PUBLIC, linkageName, null, "java/lang/Object", null);
        lcw.visitField(ACC_PUBLIC | ACC_STATIC, "count", "I", null, null).visitEnd();
        lcw.visitField(ACC_PUBLIC | ACC_STATIC, "broken", "Lwavei/MissingAtRuntime;", null, null).visitEnd();
        MethodVisitor setCount = lcw.visitMethod(ACC_PUBLIC | ACC_STATIC, "setCount", "(I)V", null, null);
        setCount.visitCode();
        setCount.visitVarInsn(ILOAD, 0);
        setCount.visitFieldInsn(PUTSTATIC, linkageName, "count", "I");
        setCount.visitInsn(RETURN);
        setCount.visitMaxs(0, 0);
        setCount.visitEnd();

        MethodVisitor getCount = lcw.visitMethod(ACC_PUBLIC | ACC_STATIC, "getCount", "()I", null, null);
        getCount.visitCode();
        getCount.visitFieldInsn(GETSTATIC, linkageName, "count", "I");
        getCount.visitInsn(IRETURN);
        getCount.visitMaxs(0, 0);
        getCount.visitEnd();
        lcw.visitEnd();

        ByteArrayClassLoader linkageLoader = new ByteArrayClassLoader(WaveIJvmFixesTest.class.getClassLoader());
        byte[] trLinkage = transformWithLoader(linkageLoader, linkageName, lcw.toByteArray(), "full", true);
        Class<?> linkageCls = linkageLoader.define(linkageName.replace('/', '.'), trLinkage);

        RewindStaticUndoLog.beginEpoch();
        assertDoesNotThrow(() -> linkageCls.getMethod("setCount", int.class).invoke(null, 42));
        assertEquals(42, linkageCls.getMethod("getCount").invoke(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch(),
                "Reflective NoClassDefFoundError during static undo must retire the shared loader");
        String linkageRetire = RewindStaticUndoLog.getRetireReason();
        assertNotNull(linkageRetire);
        assertTrue(linkageRetire.startsWith("static_undo_reflection_error:"),
                "Expected static_undo_reflection_error retire reason, got: " + linkageRetire);

        // Part B: Named JPMS module with non-open package triggers InaccessibleObjectException on setAccessible(true);
        // PUTSTATIC must still succeed without throwing InaccessibleObjectException and retire the loader.
        RewindStaticUndoLog.resetForTest();
        String modPkgName = "waveimod";
        String modClassInternal = modPkgName + "/ClosedModuleHolder";
        ClassWriter mcw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        mcw.visit(V1_8, ACC_PUBLIC, modClassInternal, null, "java/lang/Object", null);
        mcw.visitField(ACC_PRIVATE | ACC_STATIC, "count", "I", null, null).visitEnd();
        MethodVisitor mSet = mcw.visitMethod(ACC_PUBLIC | ACC_STATIC, "bump", "(I)V", null, null);
        mSet.visitCode();
        mSet.visitVarInsn(ILOAD, 0);
        mSet.visitFieldInsn(PUTSTATIC, modClassInternal, "count", "I");
        mSet.visitInsn(RETURN);
        mSet.visitMaxs(0, 0);
        mSet.visitEnd();
        MethodVisitor mGet = mcw.visitMethod(ACC_PUBLIC | ACC_STATIC, "getCount", "()I", null, null);
        mGet.visitCode();
        mGet.visitFieldInsn(GETSTATIC, modClassInternal, "count", "I");
        mGet.visitInsn(IRETURN);
        mGet.visitMaxs(0, 0);
        mGet.visitEnd();
        mcw.visitEnd();
        byte[] trModClass = transform(modClassInternal, mcw.toByteArray(), "full", true);

        String modBridgeInternal = modPkgName + "/ModuleBridge";
        ClassWriter brcw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        brcw.visit(V1_8, ACC_PUBLIC, modBridgeInternal, null, "java/lang/Object", null);
        MethodVisitor allowReads = brcw.visitMethod(
                ACC_PUBLIC | ACC_STATIC, "allowReads", "(Ljava/lang/Module;)V", null, null);
        allowReads.visitCode();
        allowReads.visitLdcInsn(Type.getObjectType(modBridgeInternal));
        allowReads.visitMethodInsn(INVOKEVIRTUAL, "java/lang/Class", "getModule", "()Ljava/lang/Module;", false);
        allowReads.visitVarInsn(ALOAD, 0);
        allowReads.visitMethodInsn(
                INVOKEVIRTUAL, "java/lang/Module", "addReads", "(Ljava/lang/Module;)Ljava/lang/Module;", false);
        allowReads.visitInsn(POP);
        allowReads.visitInsn(RETURN);
        allowReads.visitMaxs(0, 0);
        allowReads.visitEnd();
        brcw.visitEnd();

        Map<String, byte[]> modResources = new HashMap<>();
        modResources.put(modClassInternal + ".class", trModClass);
        modResources.put(modBridgeInternal + ".class", brcw.toByteArray());
        ModuleLayer modLayer = defineNamedModuleLayer(
                "wavei.closed.mod",
                modPkgName,
                modResources,
                WaveIJvmFixesTest.class.getClassLoader());
        ClassLoader modLoader = modLayer.findLoader("wavei.closed.mod");
        Class<?> bridgeCls = modLoader.loadClass(modBridgeInternal.replace('/', '.'));
        bridgeCls.getMethod("allowReads", Module.class).invoke(null, RewindHooks.class.getModule());
        Class<?> closedModCls = modLoader.loadClass(modClassInternal.replace('/', '.'));

        RewindStaticUndoLog.beginEpoch();
        assertDoesNotThrow(() -> closedModCls.getMethod("bump", int.class).invoke(null, 77));
        assertEquals(77, closedModCls.getMethod("getCount").invoke(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch(),
                "InaccessibleObjectException during static undo must retire loader without failing PUTSTATIC");
        String inaccessibleRetire = RewindStaticUndoLog.getRetireReason();
        assertNotNull(inaccessibleRetire);
        assertTrue(inaccessibleRetire.startsWith("static_undo_inaccessible:"),
                "Expected static_undo_inaccessible retire reason, got: " + inaccessibleRetire);

        // Part C: Genuine application <clinit> failure (ExceptionInInitializerError) MUST still be preserved!
        RewindStaticUndoLog.resetForTest();
        String clinitBoomName = "wavei/ClinitBoomHolder";
        ClassWriter bcw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        bcw.visit(V1_8, ACC_PUBLIC, clinitBoomName, null, "java/lang/Object", null);
        bcw.visitField(ACC_PUBLIC | ACC_STATIC, "x", "I", null, null).visitEnd();
        MethodVisitor bClinit = bcw.visitMethod(ACC_STATIC, "<clinit>", "()V", null, null);
        bClinit.visitCode();
        bClinit.visitTypeInsn(NEW, "java/lang/RuntimeException");
        bClinit.visitInsn(DUP);
        bClinit.visitLdcInsn("app clinit boom");
        bClinit.visitMethodInsn(INVOKESPECIAL, "java/lang/RuntimeException", "<init>", "(Ljava/lang/String;)V", false);
        bClinit.visitInsn(ATHROW);
        bClinit.visitMaxs(0, 0);
        bClinit.visitEnd();
        bcw.visitEnd();

        String clinitCallerName = "wavei/ClinitBoomCaller";
        ClassWriter ccw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        ccw.visit(V1_8, ACC_PUBLIC, clinitCallerName, null, "java/lang/Object", null);
        MethodVisitor trigger = ccw.visitMethod(ACC_PUBLIC | ACC_STATIC, "trigger", "()V", null, null);
        trigger.visitCode();
        trigger.visitIntInsn(BIPUSH, 9);
        trigger.visitFieldInsn(PUTSTATIC, clinitBoomName, "x", "I");
        trigger.visitInsn(RETURN);
        trigger.visitMaxs(0, 0);
        trigger.visitEnd();
        ccw.visitEnd();

        ByteArrayClassLoader clinitLoader = new ByteArrayClassLoader(WaveIJvmFixesTest.class.getClassLoader());
        clinitLoader.define(clinitBoomName.replace('/', '.'),
                transformWithLoader(clinitLoader, clinitBoomName, bcw.toByteArray(), "full", true));
        Class<?> callerCls = clinitLoader.define(clinitCallerName.replace('/', '.'),
                transformWithLoader(clinitLoader, clinitCallerName, ccw.toByteArray(), "full", true));

        RewindStaticUndoLog.beginEpoch();
        Throwable err = assertThrows(Throwable.class, () -> {
            try {
                callerCls.getMethod("trigger").invoke(null);
            } catch (java.lang.reflect.InvocationTargetException ite) {
                throw ite.getCause();
            }
        });
        assertInstanceOf(ExceptionInInitializerError.class, err);
        assertNotNull(err.getCause());
        assertEquals("app clinit boom", err.getCause().getMessage());
        assertFalse(RewindStaticUndoLog.rollbackEpoch());
    }

    // -------------------------------------------------------------------------
    // 5. I-JVM-05: Winner cleanup handles MinimalStage & UnsupportedOperationException
    // -------------------------------------------------------------------------

    @Test
    void winnerCleanupHandlesMinimalCompletionStageAndUnsupportedOperationsGracefully(@TempDir Path dir)
            throws Throwable {
        RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("minimal-stage"), 501L);
        RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
            // 1) Incomplete JDK MinimalStage loser when RewindCompletableFuture wins
            RewindCompletableFuture<String> winner = new RewindCompletableFuture<>();
            CompletableFuture<String> backing = new CompletableFuture<>();
            CompletionStage<String> minimalLoser = backing.minimalCompletionStage();
            CompletableFuture<String> applyChild = winner.applyToEither(minimalLoser, s -> "got:" + s);
            assertTrue(winner.complete("ok"));
            assertEquals("got:ok", applyChild.get());

            // 2) Pre-completed JDK MinimalStage wins via acceptEither / runAfterEither
            RewindCompletableFuture<String> slow = new RewindCompletableFuture<>();
            CompletionStage<String> doneMinimal = CompletableFuture.completedStage("fast-minimal");
            AtomicReference<String> accepted = new AtomicReference<>();
            CompletableFuture<Void> acceptChild = slow.acceptEither(doneMinimal, accepted::set);
            acceptChild.get();
            assertEquals("fast-minimal", accepted.get());

            // 3) Cancelling either child with MinimalStage input does not throw
            RewindCompletableFuture<String> left = new RewindCompletableFuture<>();
            CompletionStage<String> rightMinimal = new CompletableFuture<String>().minimalCompletionStage();
            CompletableFuture<Void> cancelChild = left.runAfterEither(rightMinimal, () -> {});
            assertTrue(cancelChild.cancel(false));

            // 4) Custom CompletableFuture whose isDone() and complete() throw UnsupportedOperationException
            CompletableFuture<String> unsupportedCf = new CompletableFuture<String>() {
                @Override
                public boolean isDone() {
                    throw new UnsupportedOperationException("isDone unsupported");
                }

                @Override
                public boolean complete(String value) {
                    throw new UnsupportedOperationException("complete unsupported");
                }

                @Override
                public CompletableFuture<String> whenComplete(
                        java.util.function.BiConsumer<? super String, ? super Throwable> action) {
                    CompletableFuture<String> dep = new CompletableFuture<String>() {
                        @Override
                        public boolean isDone() {
                            throw new UnsupportedOperationException("dep isDone unsupported");
                        }

                        @Override
                        public boolean complete(String value) {
                            throw new UnsupportedOperationException("dep complete unsupported");
                        }
                    };
                    super.whenComplete((v, ex) -> action.accept(v, ex));
                    return dep;
                }
            };
            RewindCompletableFuture<String> rcfWin = new RewindCompletableFuture<>();
            CompletableFuture<String> customChild = rcfWin.applyToEither(unsupportedCf, s -> "u:" + s);
            assertTrue(rcfWin.complete("win"));
            assertEquals("u:win", customChild.get());

            // 5) Custom stage where isDone() returns false initially, then complete() throws UnsupportedOperationException
            CompletableFuture<String> completeUnsupportedCf = new CompletableFuture<String>() {
                @Override
                public CompletableFuture<String> whenComplete(
                        java.util.function.BiConsumer<? super String, ? super Throwable> action) {
                    CompletableFuture<String> dep = new CompletableFuture<String>() {
                        @Override
                        public boolean isDone() {
                            return false;
                        }

                        @Override
                        public boolean complete(String value) {
                            throw new UnsupportedOperationException("dep complete unsupported");
                        }
                    };
                    super.whenComplete((v, ex) -> action.accept(v, ex));
                    return dep;
                }
            };
            RewindCompletableFuture<String> rcfWin2 = new RewindCompletableFuture<>();
            CompletableFuture<String> customChild2 = rcfWin2.applyToEither(completeUnsupportedCf, s -> "u2:" + s);
            assertTrue(rcfWin2.complete("win2"));
            assertEquals("u2:win2", customChild2.get());

            RewindCompletableFuture<String> rcfAnyWin = new RewindCompletableFuture<>();
            CompletableFuture<Object> anyChild = RewindCompletableFuture.anyOfDeterministic(rcfAnyWin, unsupportedCf);
            assertTrue(rcfAnyWin.complete("any-win"));
            assertEquals("any-win", anyChild.get());
        });
        assertEquals("pass", res.status,
                () -> res.failure != null ? res.failure.kind + ": " + res.failure.message : res.status);
    }

    // -------------------------------------------------------------------------
    // 6. I-JVM-06: Completed future get/timed-get do not consume interrupt flag
    // -------------------------------------------------------------------------

    @Test
    void completedFutureGetAndTimedGetPreserveInterruptAndMergeCompletionClock(@TempDir Path dir) throws Throwable {
        // Outside session: completed future returns without throwing or clearing interrupt
        RewindCompletableFuture<String> outsideDone = new RewindCompletableFuture<>();
        outsideDone.complete("outside-val");
        Thread.currentThread().interrupt();
        try {
            assertEquals("outside-val", outsideDone.get());
            assertTrue(Thread.currentThread().isInterrupted(),
                    "Completed get() must not clear interrupt flag outside session");
            assertEquals("outside-val", outsideDone.get(25L, TimeUnit.MILLISECONDS));
            assertTrue(Thread.currentThread().isInterrupted(),
                    "Completed get(timeout, unit) must not clear interrupt flag outside session");
        } finally {
            Thread.interrupted();
        }

        // Inside active session with detectRaces = true: test normal, exceptional, cancelled, null-unit,
        // incomplete negative control, and completion-clock merge
        Path runDir = dir.resolve("completed-get-interrupt");
        RewindScheduler.SessionConfig cfg = baseConfig(runDir, 601L);
        cfg.detectRaces = true;
        final int[] shared = new int[2];

        RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
            // 1) Normal completion across threads + interrupt before get() / get(timeout, unit)
            RewindCompletableFuture<String> cf1 = new RewindCompletableFuture<>();
            RewindCompletableFuture<String> cf2 = new RewindCompletableFuture<>();
            Object box1 = new Object();
            Object box2 = new Object();
            RewindThread writer = new RewindThread(() -> {
                RewindHooks.onFieldAccess(box1, "WaveI$Box1", "v", true, false, "WaveI.java", 1);
                shared[0] = 101;
                cf1.complete("v1");
                RewindHooks.onFieldAccess(box2, "WaveI$Box2", "v", true, false, "WaveI.java", 2);
                shared[1] = 202;
                cf2.complete("v2");
            }, "cf-hb-writer");
            writer.start();
            while (!cf1.isDone() || !cf2.isDone()) {
                RewindHooks.threadYield("WaveI.java", 3);
            }

            Thread.currentThread().interrupt();
            try {
                assertEquals("v1", cf1.get());
                assertTrue(Thread.currentThread().isInterrupted(),
                        "Completed get() must preserve interrupt flag inside session");
                assertEquals("v2", cf2.get(10L, TimeUnit.MILLISECONDS));
                assertTrue(Thread.currentThread().isInterrupted(),
                        "Completed get(long, TimeUnit) must preserve interrupt flag inside session");
                assertEquals("v2", cf2.get(0L, TimeUnit.MILLISECONDS));
                assertTrue(Thread.currentThread().isInterrupted());

                // Timed-get argument validation preserved even when already completed
                assertThrows(NullPointerException.class, () -> cf2.get(5L, null));
                assertTrue(Thread.currentThread().isInterrupted());
            } finally {
                Thread.interrupted();
            }

            // Completion HB must have been merged by both get() and get(timeout, unit)
            RewindHooks.onFieldAccess(box1, "WaveI$Box1", "v", false, false, "WaveI.java", 4);
            assertEquals(101, shared[0]);
            RewindHooks.onFieldAccess(box2, "WaveI$Box2", "v", false, false, "WaveI.java", 5);
            assertEquals(202, shared[1]);

            // 2) Exceptionally completed & cancelled futures preserve interrupt flag
            RewindCompletableFuture<String> failed = new RewindCompletableFuture<>();
            failed.completeExceptionally(new IllegalStateException("fail-x"));
            RewindCompletableFuture<String> cancelled = new RewindCompletableFuture<>();
            cancelled.cancel(false);

            Thread.currentThread().interrupt();
            try {
                ExecutionException ee = assertThrows(ExecutionException.class, failed::get);
                assertInstanceOf(IllegalStateException.class, ee.getCause());
                assertTrue(Thread.currentThread().isInterrupted());

                assertThrows(ExecutionException.class, () -> failed.get(10L, TimeUnit.MILLISECONDS));
                assertTrue(Thread.currentThread().isInterrupted());

                assertThrows(CancellationException.class, cancelled::get);
                assertTrue(Thread.currentThread().isInterrupted());

                assertThrows(CancellationException.class, () -> cancelled.get(10L, TimeUnit.MILLISECONDS));
                assertTrue(Thread.currentThread().isInterrupted());
            } finally {
                Thread.interrupted();
            }

            // 3) Incomplete future MUST still throw InterruptedException and consume the interrupt flag
            RewindCompletableFuture<String> incomplete = new RewindCompletableFuture<>();
            Thread.currentThread().interrupt();
            assertThrows(InterruptedException.class, incomplete::get);
            assertFalse(Thread.currentThread().isInterrupted());

            Thread.currentThread().interrupt();
            assertThrows(InterruptedException.class, () -> incomplete.get(10L, TimeUnit.MILLISECONDS));
            assertFalse(Thread.currentThread().isInterrupted());

            RewindHooks.threadJoin(writer, "WaveI.java", 6);
        });
        assertEquals("pass", res.status,
                () -> res.failure != null ? res.failure.kind + ": " + res.failure.message : res.status);
        List<EventLog.CanonicalEvent> events = EventLog.readAll(runDir.resolve("events.jsonl"));
        assertTrue(events.stream().noneMatch(e -> "diag.data_race".equals(e.op)),
                "Completed get() and get(timeout, unit) must merge completion HB without false data race: " + events);
    }

    // -------------------------------------------------------------------------
    // Helpers
    // -------------------------------------------------------------------------

    private static byte[] transform(String internalName, byte[] raw, String granularity, boolean staticUndo) {
        return transformWithLoader(WaveIJvmFixesTest.class.getClassLoader(), internalName, raw, granularity, staticUndo);
    }

    private static byte[] transformWithLoader(
            ClassLoader loader, String internalName, byte[] raw, String granularity, boolean staticUndo) {
        return transformWithLoader(loader, internalName, raw, granularity, staticUndo, false);
    }

    private static byte[] transformWithLoader(
            ClassLoader loader,
            String internalName,
            byte[] raw,
            String granularity,
            boolean staticUndo,
            boolean staleReads) {
        String oldUndo = System.setProperty("rewind.staticUndoLog", Boolean.toString(staticUndo));
        String oldGran = System.setProperty("rewind.granularity", granularity);
        String oldStale = System.setProperty("rewind.staleReads", Boolean.toString(staleReads));
        String oldCache = System.setProperty("rewind.bytecodeCache", "false");
        try {
            return new RewindClassTransformer(Collections.emptySet(), "", "")
                    .transform(loader, internalName, null, null, raw);
        } finally {
            restoreProp("rewind.staticUndoLog", oldUndo);
            restoreProp("rewind.granularity", oldGran);
            restoreProp("rewind.staleReads", oldStale);
            restoreProp("rewind.bytecodeCache", oldCache);
        }
    }

    private static void restoreProp(String key, String prev) {
        if (prev == null) {
            System.clearProperty(key);
        } else {
            System.setProperty(key, prev);
        }
    }

    private static MethodNode findMethod(ClassNode cn, String name) {
        for (MethodNode mn : cn.methods) {
            if (name.equals(mn.name)) {
                return mn;
            }
        }
        return null;
    }

    private static List<String> extractOnFieldAccessOwners(MethodNode mn) {
        List<String> owners = new ArrayList<>();
        for (AbstractInsnNode insn = mn.instructions.getFirst(); insn != null; insn = insn.getNext()) {
            if (insn instanceof MethodInsnNode) {
                MethodInsnNode min = (MethodInsnNode) insn;
                if ("dev/rewind/rt/RewindHooks".equals(min.owner) && "onFieldAccess".equals(min.name)) {
                    // Stack args: (Object target, String owner, String name, String descriptor, boolean ownerCanonical, boolean isWrite, boolean isVolatile, String sourceFile, int line)
                    // Backward walk from call: line(I), sourceFile(Ldc), isVolatile(ICONST), isWrite(ICONST), ownerCanonical(ICONST), descriptor(Ldc), name(Ldc), owner(Ldc)
                    AbstractInsnNode p = min.getPrevious(); // line
                    p = p != null ? p.getPrevious() : null; // sourceFile
                    p = p != null ? p.getPrevious() : null; // isVolatile
                    p = p != null ? p.getPrevious() : null; // isWrite
                    p = p != null ? p.getPrevious() : null; // ownerCanonical
                    p = p != null ? p.getPrevious() : null; // descriptor
                    p = p != null ? p.getPrevious() : null; // name
                    p = p != null ? p.getPrevious() : null; // owner
                    if (p instanceof LdcInsnNode && ((LdcInsnNode) p).cst instanceof String) {
                        owners.add((String) ((LdcInsnNode) p).cst);
                    }
                }
            }
        }
        return owners;
    }

    private static List<String> extractHookOwnerArgs(MethodNode mn, String hookMethodName) {
        List<String> owners = new ArrayList<>();
        for (AbstractInsnNode insn = mn.instructions.getFirst(); insn != null; insn = insn.getNext()) {
            if (insn instanceof MethodInsnNode) {
                MethodInsnNode min = (MethodInsnNode) insn;
                if ("dev/rewind/rt/RewindHooks".equals(min.owner) && hookMethodName.equals(min.name)) {
                    List<String> ldcStrings = new ArrayList<>();
                    AbstractInsnNode cur = min.getPrevious();
                    int hops = 0;
                    while (cur != null && hops < 30 && ldcStrings.size() < 4) {
                        if (cur instanceof LdcInsnNode && ((LdcInsnNode) cur).cst instanceof String) {
                            ldcStrings.add((String) ((LdcInsnNode) cur).cst);
                        }
                        if (cur instanceof MethodInsnNode
                                && "dev/rewind/rt/RewindHooks".equals(((MethodInsnNode) cur).owner)) {
                            break;
                        }
                        cur = cur.getPrevious();
                        hops++;
                    }
                    // Reversed order from call: sourceFile (0), descriptor (1), name (2), owner (3)
                    if (ldcStrings.size() >= 4) {
                        owners.add(ldcStrings.get(3));
                    }
                }
            }
        }
        return owners;
    }

    private static boolean hasFieldInsn(MethodNode mn, int opcode, String owner, String name) {
        for (AbstractInsnNode insn = mn.instructions.getFirst(); insn != null; insn = insn.getNext()) {
            if (insn instanceof FieldInsnNode) {
                FieldInsnNode fin = (FieldInsnNode) insn;
                if (fin.getOpcode() == opcode && owner.equals(fin.owner) && name.equals(fin.name)) {
                    return true;
                }
            }
        }
        return false;
    }

    private static ModuleLayer defineNamedModuleLayer(
            String moduleName,
            String pkgName,
            Map<String, byte[]> resources,
            ClassLoader parentLoader
    ) {
        ModuleDescriptor descriptor = ModuleDescriptor.newModule(moduleName)
                .exports(pkgName)
                .requires("java.base")
                .build();
        ModuleReference ref = new ModuleReference(descriptor, URI.create("mem://" + moduleName)) {
            @Override
            public ModuleReader open() {
                return new ModuleReader() {
                    @Override
                    public Optional<URI> find(String name) {
                        return resources.containsKey(name)
                                ? Optional.of(URI.create("mem://" + moduleName + "/" + name))
                                : Optional.empty();
                    }

                    @Override
                    public Optional<ByteBuffer> read(String name) {
                        byte[] bytes = resources.get(name);
                        return bytes != null ? Optional.of(ByteBuffer.wrap(bytes)) : Optional.empty();
                    }

                    @Override
                    public Stream<String> list() {
                        return resources.keySet().stream();
                    }

                    @Override
                    public void close() {
                    }
                };
            }
        };
        ModuleFinder finder = new ModuleFinder() {
            @Override
            public Optional<ModuleReference> find(String name) {
                return moduleName.equals(name) ? Optional.of(ref) : Optional.empty();
            }

            @Override
            public Set<ModuleReference> findAll() {
                return Collections.singleton(ref);
            }
        };
        ModuleLayer boot = ModuleLayer.boot();
        Configuration cfg = boot.configuration().resolve(finder, ModuleFinder.of(), Collections.singleton(moduleName));
        return boot.defineModulesWithOneLoader(cfg, parentLoader);
    }

    private static Process startWarmServer(
            Path tempDir, Path classesDir, Path stderrLog, long teardownJoinMs, boolean stdinSentinel)
            throws Exception {
        Path agentJar = packageCurrentClassesAgentJar(tempDir);
        String cp = classesDir.toAbsolutePath() + File.pathSeparator + System.getProperty("java.class.path");
        String javaExe = Path.of(System.getProperty("java.home"), "bin", "java").toString();

        List<String> cmd = new ArrayList<>();
        cmd.add(javaExe);
        cmd.add("-XX:+UseSerialGC");
        cmd.add("-XX:-UsePerfData");
        if (teardownJoinMs >= 0L) {
            cmd.add("-Drewind.teardownJoinMs=" + teardownJoinMs);
        }
        if (stdinSentinel) {
            cmd.add("-Drewind.stdinSentinel=true");
        }
        cmd.add("-javaagent:" + agentJar.toAbsolutePath());
        cmd.add("-cp");
        cmd.add(cp);
        cmd.add("dev.rewind.agent.RewindRunner");
        cmd.add("--server");

        ProcessBuilder pb = new ProcessBuilder(cmd);
        pb.redirectError(stderrLog.toFile());
        pb.environment().put("REWIND_HOME", tempDir.resolve("warm-home").toAbsolutePath().toString());
        pb.environment().put("REWIND_PARENT_PID", Long.toString(ProcessHandle.current().pid()));
        return pb.start();
    }

    private static String buildRunRequest(
            String requestId,
            String runId,
            Path runDir,
            long seed,
            String target,
            String targetKind) {
        return "{"
                + "\"op\":\"run\","
                + "\"requestId\":\"" + escapeJson(requestId) + "\","
                + "\"config\":{"
                + "\"runId\":\"" + escapeJson(runId) + "\","
                + "\"runDir\":\"" + escapeJson(runDir.toAbsolutePath().toString()) + "\","
                + "\"mode\":\"run\",\"strategy\":\"pct\",\"seed\":" + seed + ",\"depth\":3,\"maxSteps\":5000,"
                + "\"target\":\"" + escapeJson(target) + "\",\"targetKind\":\"" + escapeJson(targetKind) + "\""
                + "},\"env\":{}}";
    }

    private static void compileSources(Path outputDir, Map<String, String> relPathToSource) throws IOException {
        Files.createDirectories(outputDir);
        List<Path> files = new ArrayList<>();
        for (Map.Entry<String, String> entry : relPathToSource.entrySet()) {
            Path p = outputDir.resolve(entry.getKey());
            Files.createDirectories(p.getParent());
            Files.writeString(p, entry.getValue(), StandardCharsets.UTF_8);
            files.add(p);
        }
        JavaCompiler compiler = ToolProvider.getSystemJavaCompiler();
        assertNotNull(compiler, "System JavaCompiler must be available");
        try (StandardJavaFileManager fm = compiler.getStandardFileManager(null, null, StandardCharsets.UTF_8)) {
            Iterable<? extends JavaFileObject> units = fm.getJavaFileObjectsFromFiles(
                    files.stream().map(Path::toFile).toList());
            ByteArrayOutputStream errBuf = new ByteArrayOutputStream();
            Boolean ok = compiler.getTask(
                    new OutputStreamWriter(errBuf, StandardCharsets.UTF_8),
                    fm,
                    null,
                    List.of("-cp", System.getProperty("java.class.path"), "-d", outputDir.toString()),
                    null,
                    units).call();
            assertTrue(Boolean.TRUE.equals(ok), "Compilation failed:\n" + errBuf.toString(StandardCharsets.UTF_8));
        }
    }

    private static Path packageCurrentClassesAgentJar(Path tempDir) throws Exception {
        URI mainLoc = RewindAgent.class.getProtectionDomain().getCodeSource().getLocation().toURI();
        Path classesDir = Path.of(mainLoc);
        if (Files.isRegularFile(classesDir)) {
            return classesDir;
        }
        Path jarPath = tempDir.resolve("rewind-agent-wavei.jar");
        Manifest manifest = new Manifest();
        Attributes attrs = manifest.getMainAttributes();
        attrs.put(Attributes.Name.MANIFEST_VERSION, "1.0");
        attrs.put(new Attributes.Name("Premain-Class"), "dev.rewind.agent.RewindAgent");
        attrs.put(new Attributes.Name("Can-Redefine-Classes"), "false");
        attrs.put(new Attributes.Name("Can-Retransform-Classes"), "false");
        attrs.put(new Attributes.Name("Multi-Release"), "true");
        try (JarOutputStream jos = new JarOutputStream(Files.newOutputStream(jarPath), manifest)) {
            try (Stream<Path> walk = Files.walk(classesDir)) {
                for (Path file : walk.filter(Files::isRegularFile).sorted().toList()) {
                    String entryName = classesDir.relativize(file).toString().replace('\\', '/');
                    jos.putNextEntry(new JarEntry(entryName));
                    jos.write(Files.readAllBytes(file));
                    jos.closeEntry();
                }
            }
            for (String ver : new String[]{"9", "11"}) {
                Path verDir = classesDir.resolveSibling("java" + ver);
                if (Files.isDirectory(verDir)) {
                    try (Stream<Path> walkVer = Files.walk(verDir)) {
                        for (Path file : walkVer.filter(Files::isRegularFile).sorted().toList()) {
                            String entryName = "META-INF/versions/" + ver + "/"
                                    + verDir.relativize(file).toString().replace('\\', '/');
                            jos.putNextEntry(new JarEntry(entryName));
                            jos.write(Files.readAllBytes(file));
                            jos.closeEntry();
                        }
                    }
                }
            }
        }
        return jarPath;
    }

    private static String escapeJson(String s) {
        return s.replace("\\", "\\\\").replace("\"", "\\\"");
    }
}
