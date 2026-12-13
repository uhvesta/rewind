package dev.rewind.agent;

import dev.rewind.junit.RewindProfileTestExecutionListener;
import dev.rewind.junit4.RewindJUnit4ProfileRunListener;
import dev.rewind.rt.RewindCapsuleV2Recorder;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindStaticUndoLog;
import dev.rewind.rt.RewindSyncSketchRecorder;
import dev.rewind.testng.RewindTestNGProfileListener;
import org.junit.AssumptionViolatedException;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;
import org.junit.platform.engine.TestExecutionResult;
import org.junit.platform.engine.UniqueId;
import org.junit.platform.engine.support.descriptor.AbstractTestDescriptor;
import org.junit.platform.engine.support.descriptor.MethodSource;
import org.junit.platform.launcher.TestIdentifier;
import org.junit.runner.Description;
import org.junit.runner.notification.Failure;
import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;
import org.objectweb.asm.tree.AbstractInsnNode;
import org.objectweb.asm.tree.ClassNode;
import org.objectweb.asm.tree.MethodInsnNode;
import org.objectweb.asm.tree.MethodNode;
import org.testng.IClass;
import org.testng.ITestNGMethod;
import org.testng.ITestResult;

import java.io.IOException;
import java.io.InputStream;
import java.lang.reflect.Constructor;
import java.lang.reflect.Method;
import java.lang.reflect.Proxy;
import java.net.URL;
import java.net.URLClassLoader;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.Arrays;
import java.util.Collections;
import java.util.Enumeration;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicReference;

import static org.junit.jupiter.api.Assertions.*;
import static org.objectweb.asm.Opcodes.*;

@Timeout(20)
public class WaveDSoundnessAndPerfTest {

    private static ClassNode parseClass(byte[] bytes) {
        ClassNode cn = new ClassNode(Opcodes.ASM9);
        new ClassReader(bytes).accept(cn, 0);
        return cn;
    }

    private static int findMethodInsnOrdinal(ClassNode cn, String methodName, String targetCalleeName) {
        for (MethodNode m : cn.methods) {
            if (!methodName.equals(m.name)) {
                continue;
            }
            int ord = 0;
            for (AbstractInsnNode insn = m.instructions.getFirst(); insn != null; insn = insn.getNext()) {
                if (insn.getOpcode() >= 0) {
                    if (insn instanceof MethodInsnNode
                            && targetCalleeName.equals(((MethodInsnNode) insn).name)) {
                        return ord;
                    }
                    ord++;
                }
            }
        }
        fail("Missing call to " + targetCalleeName + " in " + cn.name + "." + methodName);
        return -1;
    }

    private static String readUtf8(URL url) throws IOException {
        try (InputStream in = url.openStream()) {
            return new String(in.readAllBytes(), StandardCharsets.UTF_8).trim();
        }
    }

    private static void deleteRecursively(Path root) {
        if (root == null || !Files.exists(root)) {
            return;
        }
        try (var walk = Files.walk(root)) {
            walk.sorted((a, b) -> b.compareTo(a)).forEach(p -> {
                try {
                    Files.deleteIfExists(p);
                } catch (IOException ignored) {
                }
            });
        } catch (IOException ignored) {
        }
    }

    @Test
    void collectionViewMethodsMarkFreshReceiverEscaped() {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        cw.visit(V17, ACC_PUBLIC, "sample/ViewEscape", null, "java/lang/Object", null);

        MethodVisitor mvList = cw.visitMethod(ACC_PUBLIC | ACC_STATIC, "useListSubList", "()V", null, null);
        mvList.visitCode();
        mvList.visitTypeInsn(NEW, "java/util/ArrayList");
        mvList.visitInsn(DUP);
        mvList.visitMethodInsn(INVOKESPECIAL, "java/util/ArrayList", "<init>", "()V", false);
        mvList.visitVarInsn(ASTORE, 0);
        mvList.visitVarInsn(ALOAD, 0);
        mvList.visitInsn(ICONST_0);
        mvList.visitInsn(ICONST_0);
        mvList.visitMethodInsn(INVOKEVIRTUAL, "java/util/ArrayList", "subList", "(II)Ljava/util/List;", false);
        mvList.visitInsn(POP);
        mvList.visitVarInsn(ALOAD, 0);
        mvList.visitLdcInsn("x");
        mvList.visitMethodInsn(INVOKEVIRTUAL, "java/util/ArrayList", "add", "(Ljava/lang/Object;)Z", false);
        mvList.visitInsn(POP);
        mvList.visitInsn(RETURN);
        mvList.visitMaxs(0, 0);
        mvList.visitEnd();

        MethodVisitor mvMap = cw.visitMethod(ACC_PUBLIC | ACC_STATIC, "useHashMapEntrySet", "()V", null, null);
        mvMap.visitCode();
        mvMap.visitTypeInsn(NEW, "java/util/HashMap");
        mvMap.visitInsn(DUP);
        mvMap.visitMethodInsn(INVOKESPECIAL, "java/util/HashMap", "<init>", "()V", false);
        mvMap.visitVarInsn(ASTORE, 0);
        mvMap.visitVarInsn(ALOAD, 0);
        mvMap.visitMethodInsn(INVOKEVIRTUAL, "java/util/HashMap", "entrySet", "()Ljava/util/Set;", false);
        mvMap.visitInsn(POP);
        mvMap.visitVarInsn(ALOAD, 0);
        mvMap.visitLdcInsn("k");
        mvMap.visitLdcInsn("v");
        mvMap.visitMethodInsn(
                INVOKEVIRTUAL,
                "java/util/HashMap",
                "put",
                "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;",
                false
        );
        mvMap.visitInsn(POP);
        mvMap.visitInsn(RETURN);
        mvMap.visitMaxs(0, 0);
        mvMap.visitEnd();

        cw.visitEnd();
        byte[] bytes = cw.toByteArray();
        ClassNode cn = parseClass(bytes);
        int addOrdinal = findMethodInsnOrdinal(cn, "useListSubList", "add");
        int putOrdinal = findMethodInsnOrdinal(cn, "useHashMapEntrySet", "put");

        TwoPassMethodAnalyzer.ClassAnalysis analysis = TwoPassMethodAnalyzer.analyze(
                bytes, ClassSummaryIndex.empty(), false, false, false, false, false, null);

        TwoPassMethodAnalyzer.MethodAnalysis listMa = analysis.getMethod("useListSubList", "()V");
        assertNotNull(listMa);
        assertFalse(
                listMa.nonEscapingCollectionInsnIndices.contains(Integer.valueOf(addOrdinal)),
                "subList() must mark fresh ArrayList receiver escaped before add()"
        );

        TwoPassMethodAnalyzer.MethodAnalysis mapMa = analysis.getMethod("useHashMapEntrySet", "()V");
        assertNotNull(mapMa);
        assertFalse(
                mapMa.nonEscapingCollectionInsnIndices.contains(Integer.valueOf(putOrdinal)),
                "entrySet() must mark fresh HashMap receiver escaped before put()"
        );
    }

    @Test
    void classSummaryEffectMaskPreservesPureCopyEligibleAndBlocksPolymorphicInterfacePure() throws Exception {
        Path tmpDir = Files.createTempDirectory("wave-d-summary");
        try {
            Path summaryPath = tmpDir.resolve("class-summary-v1.bin");
            List<ClassSummaryIndex.MethodSummaryEntry> entries = Arrays.asList(
                    new ClassSummaryIndex.MethodSummaryEntry(
                            "sample/PureLeaf",
                            "calc",
                            "(I)I",
                            ClassSummaryIndex.FLAG_IS_EFFECTIVELY_FINAL_CLASS
                    ),
                    new ClassSummaryIndex.MethodSummaryEntry(
                            "sample/StepRunner",
                            "step",
                            "()V",
                            0
                    )
            );
            ClassSummaryIndex.write(summaryPath, new byte[32], entries, Collections.emptyList());
            ClassSummaryIndex index = ClassSummaryIndex.load(summaryPath);

            assertTrue(index.isPureMethod("sample/PureLeaf", "calc", "(I)I"));

            ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
            cw.visit(V17, ACC_PUBLIC, "sample/Caller", null, "java/lang/Object", null);

            MethodVisitor mvLeaf = cw.visitMethod(
                    ACC_PUBLIC | ACC_STATIC, "callLeaf", "(Lsample/PureLeaf;)I", null, null);
            mvLeaf.visitCode();
            mvLeaf.visitVarInsn(ALOAD, 0);
            mvLeaf.visitIntInsn(BIPUSH, 7);
            mvLeaf.visitMethodInsn(INVOKEVIRTUAL, "sample/PureLeaf", "calc", "(I)I", false);
            mvLeaf.visitInsn(IRETURN);
            mvLeaf.visitMaxs(0, 0);
            mvLeaf.visitEnd();

            MethodVisitor mvIface = cw.visitMethod(
                    ACC_PUBLIC | ACC_STATIC, "callInterface", "(Lsample/StepRunner;)V", null, null);
            mvIface.visitCode();
            mvIface.visitVarInsn(ALOAD, 0);
            mvIface.visitMethodInsn(INVOKEINTERFACE, "sample/StepRunner", "step", "()V", true);
            mvIface.visitInsn(RETURN);
            mvIface.visitMaxs(0, 0);
            mvIface.visitEnd();

            cw.visitEnd();
            byte[] callerBytes = cw.toByteArray();

            TwoPassMethodAnalyzer.ClassAnalysis analysis = TwoPassMethodAnalyzer.analyze(
                    callerBytes, index, false, false, false, false, false, null);

            TwoPassMethodAnalyzer.MethodAnalysis leafMa = analysis.getMethod("callLeaf", "(Lsample/PureLeaf;)I");
            assertNotNull(leafMa);
            assertTrue(leafMa.pureCopyEligible, "Final leaf pure callee should preserve pureCopyEligible");

            TwoPassMethodAnalyzer.MethodAnalysis ifaceMa = analysis.getMethod("callInterface", "(Lsample/StepRunner;)V");
            assertNotNull(ifaceMa);
            assertFalse(ifaceMa.pureCopyEligible, "Polymorphic interface call must block pureCopyEligible");
        } finally {
            deleteRecursively(tmpDir);
        }
    }

    @Test
    void jdk26MajorVersion70RawHeaderParsingAndGracefulTransformSkip() {
        ClassWriter cw = new ClassWriter(0);
        cw.visit(
                V17,
                ACC_PUBLIC,
                "org/junit/jupiter/FakeV70Engine",
                null,
                "java/lang/Object",
                new String[] {"org/junit/platform/engine/TestEngine"}
        );
        cw.visitEnd();
        byte[] v70Bytes = cw.toByteArray();
        v70Bytes[6] = 0x00;
        v70Bytes[7] = 0x46;

        RewindTypeFilter.TypeInfo info = RewindTypeFilter.parseRawClassHeader(v70Bytes);
        assertNotNull(info);
        assertEquals("java/lang/Object", info.superName);
        assertTrue(Arrays.asList(info.interfaces).contains("org/junit/platform/engine/TestEngine"));
        assertFalse(info.isInterface);

        ClassLoader isolatedLoader = new ClassLoader(WaveDSoundnessAndPerfTest.class.getClassLoader()) {};
        RewindSyncSketchRecorder.resetForTests();
        try {
            RewindSyncSketchRecorder.configure(null, 1, 64);
            RewindSyncSketchRecorder.start();
            assertTrue(RewindSyncSketchRecorder.isEnabled());

            RewindSyncSketchTransformer sketchTransformer =
                    new RewindSyncSketchTransformer(Collections.<String>emptySet(), "", "");
            assertNull(sketchTransformer.transform(
                    isolatedLoader, "sample/FakeV70User", null, null, v70Bytes));

            RewindClassTransformer classTransformer =
                    new RewindClassTransformer(Collections.<String>emptySet(), "", "");
            assertNull(classTransformer.transform(
                    isolatedLoader, "org/junit/jupiter/FakeV70Engine", null, null, v70Bytes));
        } finally {
            RewindSyncSketchRecorder.resetForTests();
        }
    }

    @Test
    void isJvmInternalThreadRejectsUserHandlerNamesAndSpontaneousAdoptionObserved(@TempDir Path dir)
            throws Exception {
        Method isJvmInternal = RewindScheduler.class.getDeclaredMethod("isJvmInternalThread", String.class);
        isJvmInternal.setAccessible(true);

        assertFalse((Boolean) isJvmInternal.invoke(null, "request handler"));
        assertFalse((Boolean) isJvmInternal.invoke(null, "message handler"));
        assertFalse((Boolean) isJvmInternal.invoke(null, "http handler"));
        assertFalse((Boolean) isJvmInternal.invoke(null, "event handler"));

        assertTrue((Boolean) isJvmInternal.invoke(null, "SIGTERM handler"));
        assertTrue((Boolean) isJvmInternal.invoke(null, "SIGHUP handler"));
        assertTrue((Boolean) isJvmInternal.invoke(null, "Signal Dispatcher"));
        assertTrue((Boolean) isJvmInternal.invoke(null, "Finalizer"));

        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir;
        cfg.mode = RewindScheduler.Mode.RUN;
        cfg.strategy = RewindScheduler.Strategy.PCT;
        cfg.seed = 1L;
        cfg.recordManifest = false;

        RewindScheduler sched = RewindScheduler.startSession(cfg);
        AtomicBoolean workerRan = new AtomicBoolean(false);
        AtomicReference<Throwable> workerErr = new AtomicReference<>();
        RewindScheduler.SessionResult res;
        try {
            Thread t = new Thread(() -> {
                try {
                    RewindHooks.onStep("sample/Handler", "Handler.java", 12, "line");
                    workerRan.set(true);
                } catch (Throwable err) {
                    workerErr.set(err);
                } finally {
                    RewindHooks.onThreadBodyExit();
                }
            }, "request handler");
            t.start();
            for (int i = 0; i < 200 && !workerRan.get() && workerErr.get() == null; i++) {
                RewindHooks.onStep("sample/Caller", "Caller.java", 20, "line");
                RewindHooks.threadSleep(5L, "Caller.java", 21);
            }
            t.join(5_000L);
            assertFalse(t.isAlive(), "Adopted worker thread must terminate before join timeout");
        } finally {
            res = sched.endSession(workerErr.get());
        }

        assertNull(workerErr.get());
        assertTrue(workerRan.get());
        assertTrue(res.adoptedThreadsCount >= 1);
        assertTrue(res.unmanagedThreadsObserved >= 1);
        assertTrue(res.unmanagedThreadNames.contains("request handler"));
    }

    @Test
    void enumSyntheticValuesArrayDoesNotMarkStaticUndoLogUnsafe() {
        RewindStaticUndoLog.resetForTest();
        try {
            RewindStaticUndoLog.classifyStaticField("sample/MyEnum", "$VALUES", "[Lsample/MyEnum;");
            RewindStaticUndoLog.classifyStaticField("sample/MyEnum", "ENUM$VALUES", "[Lsample/MyEnum;");
            assertFalse(RewindStaticUndoLog.hasUnsafeClass());

            RewindStaticUndoLog.classifyStaticField("sample/Mut", "ARR", "[Ljava/lang/String;");
            assertTrue(RewindStaticUndoLog.hasUnsafeClass());
        } finally {
            RewindStaticUndoLog.resetForTest();
        }
    }

    @Test
    void capsuleV2ResetOnPassUsesO1GenerationEpochIsolation() {
        RewindCapsuleV2Recorder.resetForTest();
        try {
            RewindCapsuleV2Recorder.setEnabled(true);
            long firstClock = RewindCapsuleV2Recorder.recordSync(
                    RewindCapsuleV2Recorder.SyncOpKind.LOCK, 42L, 1);
            assertTrue(firstClock > 0L);
            assertEquals(1, RewindCapsuleV2Recorder.snapshotSyncEntries().size());

            RewindCapsuleV2Recorder.resetOnPass();
            assertTrue(RewindCapsuleV2Recorder.snapshotSyncEntries().isEmpty());

            long secondClock = RewindCapsuleV2Recorder.recordSync(
                    RewindCapsuleV2Recorder.SyncOpKind.LOCK, 42L, 1);
            assertEquals(1L, secondClock);
            assertEquals(1, RewindCapsuleV2Recorder.snapshotSyncEntries().size());
        } finally {
            RewindCapsuleV2Recorder.resetForTest();
        }
    }

    @Test
    void parentLastUserClassLoaderGetResourcesIsChildFirst(@TempDir Path dir) throws Exception {
        String serviceResource = "META-INF/services/sample.DemoService";
        Path childDir = Files.createDirectories(dir.resolve("child"));
        Path parentDir = Files.createDirectories(dir.resolve("parent"));
        Path childService = childDir.resolve(serviceResource);
        Path parentService = parentDir.resolve(serviceResource);
        Files.createDirectories(childService.getParent());
        Files.createDirectories(parentService.getParent());
        Files.writeString(childService, "child\n", StandardCharsets.UTF_8);
        Files.writeString(parentService, "parent\n", StandardCharsets.UTF_8);

        String prevClasspath = System.getProperty("java.class.path");
        URLClassLoader parentLoader = new URLClassLoader(new URL[] { parentDir.toUri().toURL() }, null);
        URLClassLoader childLoader = null;
        try {
            System.setProperty("java.class.path", childDir.toAbsolutePath().toString());
            Class<?> clz = Class.forName("dev.rewind.agent.RewindRunner$ParentLastUserClassLoader");
            Constructor<?> ctor = clz.getDeclaredConstructor(ClassLoader.class, Long.class);
            ctor.setAccessible(true);
            childLoader = (URLClassLoader) ctor.newInstance(parentLoader, null);

            Enumeration<URL> resources = childLoader.getResources(serviceResource);
            List<URL> list = Collections.list(resources);
            assertEquals(2, list.size());
            assertEquals("child", readUtf8(list.get(0)));
            assertEquals("parent", readUtf8(list.get(1)));
        } finally {
            if (prevClasspath == null) {
                System.clearProperty("java.class.path");
            } else {
                System.setProperty("java.class.path", prevClasspath);
            }
            if (childLoader != null) {
                childLoader.close();
            }
            parentLoader.close();
        }
    }

    private static LinkedHashMap<Integer, String> parseSlab6Sites(byte[] bytes) {
        assertTrue(bytes.length >= 48, "Capsule v2 binary too short");
        assertArrayEquals("RWCAP002".getBytes(StandardCharsets.US_ASCII), Arrays.copyOfRange(bytes, 0, 8));
        ByteBuffer buf = ByteBuffer.wrap(bytes).order(ByteOrder.LITTLE_ENDIAN);
        buf.position(8);
        assertEquals(RewindCapsuleV2Recorder.VERSION, buf.getInt());
        int slabCount = buf.getInt();
        int bodyEnd = bytes.length - 32;
        LinkedHashMap<Integer, String> slab6 = null;
        for (int i = 0; i < slabCount; i++) {
            int tag = buf.get() & 0xFF;
            int len = buf.getInt();
            assertTrue(len >= 0 && buf.position() + len <= bodyEnd, "Invalid slab bounds");
            int nextPos = buf.position() + len;
            if (tag == RewindCapsuleV2Recorder.SLAB_TAG_SITE_TABLE) {
                slab6 = new LinkedHashMap<>();
                int count = buf.getInt();
                for (int e = 0; e < count; e++) {
                    int siteId = buf.getInt();
                    int strLen = buf.getInt();
                    byte[] utf8 = new byte[strLen];
                    buf.get(utf8);
                    slab6.put(Integer.valueOf(siteId), new String(utf8, StandardCharsets.UTF_8));
                }
                assertEquals(nextPos, buf.position(), "Slab 6 trailing bytes");
            } else {
                buf.position(nextPos);
            }
        }
        assertEquals(bodyEnd, buf.position(), "Unexpected trailing bytes before SHA-256 footer");
        return slab6;
    }

    private static Object defaultReturnValue(Class<?> returnType) {
        if (!returnType.isPrimitive() || returnType == void.class) {
            return null;
        }
        if (returnType == boolean.class) {
            return Boolean.FALSE;
        }
        if (returnType == byte.class) {
            return Byte.valueOf((byte) 0);
        }
        if (returnType == short.class) {
            return Short.valueOf((short) 0);
        }
        if (returnType == char.class) {
            return Character.valueOf('\0');
        }
        if (returnType == int.class) {
            return Integer.valueOf(0);
        }
        if (returnType == long.class) {
            return Long.valueOf(0L);
        }
        if (returnType == float.class) {
            return Float.valueOf(0.0f);
        }
        if (returnType == double.class) {
            return Double.valueOf(0.0d);
        }
        return null;
    }

    private static ITestResult mockTestNGResult(String className, String methodName, Throwable throwable) {
        ClassLoader cl = WaveDSoundnessAndPerfTest.class.getClassLoader();
        IClass testClass = (IClass) Proxy.newProxyInstance(
                cl,
                new Class<?>[] { IClass.class },
                (proxy, method, args) -> "getName".equals(method.getName())
                        ? className
                        : defaultReturnValue(method.getReturnType()));
        ITestNGMethod testMethod = (ITestNGMethod) Proxy.newProxyInstance(
                cl,
                new Class<?>[] { ITestNGMethod.class },
                (proxy, method, args) -> "getMethodName".equals(method.getName())
                        ? methodName
                        : defaultReturnValue(method.getReturnType()));
        return (ITestResult) Proxy.newProxyInstance(
                cl,
                new Class<?>[] { ITestResult.class },
                (proxy, method, args) -> {
                    switch (method.getName()) {
                        case "getTestClass":
                            return testClass;
                        case "getMethod":
                            return testMethod;
                        case "getName":
                            return methodName;
                        case "getThrowable":
                            return throwable;
                        default:
                            return defaultReturnValue(method.getReturnType());
                    }
                });
    }

    private static TestIdentifier junit5MethodIdentifier(String className, String methodName) {
        AbstractTestDescriptor desc = new AbstractTestDescriptor(
                UniqueId.forEngine("junit-jupiter").append("test", className + "#" + methodName),
                methodName,
                MethodSource.from(className, methodName)) {
            @Override
            public Type getType() {
                return Type.TEST;
            }
        };
        return TestIdentifier.from(desc);
    }

    @Test
    void capsuleV2SiteInternTableEmitsSlab6AndSurvivesO1ResetOnPass() {
        RewindCapsuleV2Recorder.resetForTest();
        try {
            RewindCapsuleV2Recorder.setEnabled(true);

            byte[] emptyEncoded = RewindCapsuleV2Recorder.encodeBinary();
            assertEquals(5, ByteBuffer.wrap(emptyEncoded).order(ByteOrder.LITTLE_ENDIAN).getInt(12));
            assertTrue(RewindCapsuleV2Recorder.verifyBinarySha256(emptyEncoded));
            assertNull(parseSlab6Sites(emptyEncoded));

            int siteId = RewindCapsuleV2Recorder.internSite("com/acme/Cache", "put", 42, 17);
            assertNotEquals(0, siteId);
            assertEquals("com.acme.Cache#put:42@17", RewindCapsuleV2Recorder.resolveSite(siteId));
            assertEquals(siteId, RewindCapsuleV2Recorder.internSite("com/acme/Cache", "put", 42, 17));

            RewindCapsuleV2Recorder.registerSite(77, "com.acme.Worker#run:10@4");
            assertEquals("com.acme.Worker#run:10@4", RewindCapsuleV2Recorder.resolveSite(77));

            int highUnsignedId = 0x80000005;
            RewindCapsuleV2Recorder.registerSite(highUnsignedId, "com.acme.High#op:99@1");
            assertEquals("com.acme.High#op:99@1", RewindCapsuleV2Recorder.resolveSite(highUnsignedId));

            RewindCapsuleV2Recorder.recordSync(RewindCapsuleV2Recorder.SyncOpKind.LOCK, 42L, siteId);
            assertEquals(1, RewindCapsuleV2Recorder.snapshotSyncEntries().size());

            RewindCapsuleV2Recorder.resetOnPass();
            assertTrue(RewindCapsuleV2Recorder.snapshotSyncEntries().isEmpty());
            assertEquals("com.acme.Cache#put:42@17", RewindCapsuleV2Recorder.resolveSite(siteId));
            assertEquals("com.acme.Worker#run:10@4", RewindCapsuleV2Recorder.resolveSite(77));
            assertEquals("com.acme.High#op:99@1", RewindCapsuleV2Recorder.resolveSite(highUnsignedId));
            assertEquals(3, RewindCapsuleV2Recorder.snapshotSiteTable().size());

            byte[] encodedWithSites = RewindCapsuleV2Recorder.encodeBinary();
            assertEquals(6, ByteBuffer.wrap(encodedWithSites).order(ByteOrder.LITTLE_ENDIAN).getInt(12));
            assertTrue(RewindCapsuleV2Recorder.verifyBinarySha256(encodedWithSites));

            LinkedHashMap<Integer, String> slab6 = parseSlab6Sites(encodedWithSites);
            assertNotNull(slab6);
            assertEquals(3, slab6.size());
            assertEquals("com.acme.Cache#put:42@17", slab6.get(Integer.valueOf(siteId)));
            assertEquals("com.acme.Worker#run:10@4", slab6.get(Integer.valueOf(77)));
            assertEquals("com.acme.High#op:99@1", slab6.get(Integer.valueOf(highUnsignedId)));

            Integer prevKey = null;
            for (Integer key : slab6.keySet()) {
                if (prevKey != null) {
                    assertTrue(
                            Integer.compareUnsigned(prevKey.intValue(), key.intValue()) < 0,
                            "Slab 6 site IDs must be sorted in unsigned u32 order");
                }
                prevKey = key;
            }
        } finally {
            RewindCapsuleV2Recorder.resetForTest();
        }
    }

    @Test
    void junit4AndTestNGProfileListenersDriveCapsuleV2Lifecycle(@TempDir Path dir) throws Exception {
        String prevActive = System.getProperty("rewind.active");
        System.clearProperty("rewind.active");
        RewindCapsuleV2Recorder.resetForTest();
        try {
            // Part A: JUnit 4 RunListener
            Path j4Capsule = dir.resolve("junit4/capsule-v2.bin");
            RewindCapsuleV2Recorder.configure(j4Capsule);
            int j4Site = RewindCapsuleV2Recorder.internSite("com/acme/J4Target", "work", 25, 8);
            RewindJUnit4ProfileRunListener j4Listener = new RewindJUnit4ProfileRunListener();

            Description j4Pass = Description.createTestDescription("com.acme.J4Suite", "passesCleanly");
            j4Listener.testStarted(j4Pass);
            RewindCapsuleV2Recorder.recordSync(RewindCapsuleV2Recorder.SyncOpKind.LOCK, 10L, j4Site);
            assertEquals(1, RewindCapsuleV2Recorder.snapshotSyncEntries().size());
            j4Listener.testFinished(j4Pass);
            assertFalse(Files.exists(j4Capsule), "Passing JUnit 4 test must not write capsule-v2.bin");
            assertTrue(RewindCapsuleV2Recorder.snapshotSyncEntries().isEmpty());

            Description j4Skip = Description.createTestDescription("com.acme.J4Suite", "skippedCase");
            j4Listener.testStarted(j4Skip);
            RewindCapsuleV2Recorder.recordSync(RewindCapsuleV2Recorder.SyncOpKind.LOCK, 11L, j4Site);
            j4Listener.testAssumptionFailure(new Failure(j4Skip, new AssumptionViolatedException("skip")));
            j4Listener.testFinished(j4Skip);
            assertFalse(Files.exists(j4Capsule), "Skipped JUnit 4 test must not write capsule-v2.bin");
            assertTrue(RewindCapsuleV2Recorder.snapshotSyncEntries().isEmpty());

            Description j4Fail = Description.createTestDescription("com.acme.J4Suite", "failsWithRace");
            j4Listener.testStarted(j4Fail);
            RewindCapsuleV2Recorder.recordSync(RewindCapsuleV2Recorder.SyncOpKind.LOCK, 20L, j4Site);
            j4Listener.testFailure(new Failure(j4Fail, new AssertionError("j4-boom")));
            j4Listener.testFinished(j4Fail);
            assertTrue(Files.isRegularFile(j4Capsule));

            byte[] j4Bytes = Files.readAllBytes(j4Capsule);
            assertTrue(RewindCapsuleV2Recorder.verifyBinarySha256(j4Bytes));
            assertEquals(6, ByteBuffer.wrap(j4Bytes).order(ByteOrder.LITTLE_ENDIAN).getInt(12));
            LinkedHashMap<Integer, String> j4Sites = parseSlab6Sites(j4Bytes);
            assertNotNull(j4Sites);
            assertEquals("com.acme.J4Target#work:25@8", j4Sites.get(Integer.valueOf(j4Site)));
            assertEquals("com.acme.J4Suite#failsWithRace", RewindCapsuleV2Recorder.getFailureAnchor().targetId);
            assertEquals("j4-boom", RewindCapsuleV2Recorder.getFailureAnchor().message);

            // Part B: TestNG ITestListener
            RewindCapsuleV2Recorder.resetForTest();
            Path ngCapsule = dir.resolve("testng/capsule-v2.bin");
            RewindCapsuleV2Recorder.configure(ngCapsule);
            int ngSite = RewindCapsuleV2Recorder.internSite("com/acme/NgTarget", "step", 55, 12);
            RewindTestNGProfileListener ngListener = new RewindTestNGProfileListener();

            ITestResult ngPass = mockTestNGResult("com.acme.NgSuite", "passesCleanly", null);
            ngListener.onTestStart(ngPass);
            RewindCapsuleV2Recorder.recordSync(RewindCapsuleV2Recorder.SyncOpKind.LOCK, 30L, ngSite);
            assertEquals(1, RewindCapsuleV2Recorder.snapshotSyncEntries().size());
            ngListener.onTestSuccess(ngPass);
            assertFalse(Files.exists(ngCapsule), "Passing TestNG test must not write capsule-v2.bin");
            assertTrue(RewindCapsuleV2Recorder.snapshotSyncEntries().isEmpty());

            ITestResult ngSkip = mockTestNGResult("com.acme.NgSuite", "skippedCase", null);
            ngListener.onTestStart(ngSkip);
            RewindCapsuleV2Recorder.recordSync(RewindCapsuleV2Recorder.SyncOpKind.LOCK, 31L, ngSite);
            ngListener.onTestSkipped(ngSkip);
            assertFalse(Files.exists(ngCapsule), "Skipped TestNG test must not write capsule-v2.bin");
            assertTrue(RewindCapsuleV2Recorder.snapshotSyncEntries().isEmpty());

            ITestResult ngFail = mockTestNGResult(
                    "com.acme.NgSuite", "failsWithRace", new AssertionError("ng-boom"));
            ngListener.onTestStart(ngFail);
            RewindCapsuleV2Recorder.recordSync(RewindCapsuleV2Recorder.SyncOpKind.LOCK, 40L, ngSite);
            ngListener.onTestFailure(ngFail);
            assertTrue(Files.isRegularFile(ngCapsule));

            byte[] ngBytes = Files.readAllBytes(ngCapsule);
            assertTrue(RewindCapsuleV2Recorder.verifyBinarySha256(ngBytes));
            assertEquals(6, ByteBuffer.wrap(ngBytes).order(ByteOrder.LITTLE_ENDIAN).getInt(12));
            LinkedHashMap<Integer, String> ngSites = parseSlab6Sites(ngBytes);
            assertNotNull(ngSites);
            assertEquals("com.acme.NgTarget#step:55@12", ngSites.get(Integer.valueOf(ngSite)));
            assertEquals("com.acme.NgSuite#failsWithRace", RewindCapsuleV2Recorder.getFailureAnchor().targetId);
            assertEquals("ng-boom", RewindCapsuleV2Recorder.getFailureAnchor().message);

            // Part C: JUnit 5 TestExecutionListener
            RewindCapsuleV2Recorder.resetForTest();
            Path j5Capsule = dir.resolve("junit5/capsule-v2.bin");
            RewindCapsuleV2Recorder.configure(j5Capsule);
            int j5Site = RewindCapsuleV2Recorder.internSite("com/acme/J5Target", "exec", 88, 3);
            RewindProfileTestExecutionListener j5Listener = new RewindProfileTestExecutionListener();

            TestIdentifier j5Pass = junit5MethodIdentifier("com.acme.J5Suite", "passesCleanly");
            j5Listener.executionStarted(j5Pass);
            RewindCapsuleV2Recorder.recordSync(RewindCapsuleV2Recorder.SyncOpKind.LOCK, 50L, j5Site);
            assertEquals(1, RewindCapsuleV2Recorder.snapshotSyncEntries().size());
            j5Listener.executionFinished(j5Pass, TestExecutionResult.successful());
            assertFalse(Files.exists(j5Capsule), "Passing JUnit 5 test must not write capsule-v2.bin");
            assertTrue(RewindCapsuleV2Recorder.snapshotSyncEntries().isEmpty());

            TestIdentifier j5Abort = junit5MethodIdentifier("com.acme.J5Suite", "abortedCase");
            j5Listener.executionStarted(j5Abort);
            RewindCapsuleV2Recorder.recordSync(RewindCapsuleV2Recorder.SyncOpKind.LOCK, 51L, j5Site);
            j5Listener.executionFinished(j5Abort, TestExecutionResult.aborted(new RuntimeException("abort")));
            assertFalse(Files.exists(j5Capsule), "Aborted JUnit 5 test must not write capsule-v2.bin");
            assertTrue(RewindCapsuleV2Recorder.snapshotSyncEntries().isEmpty());

            TestIdentifier j5Fail = junit5MethodIdentifier("com.acme.J5Suite", "failsWithRace");
            j5Listener.executionStarted(j5Fail);
            RewindCapsuleV2Recorder.recordSync(RewindCapsuleV2Recorder.SyncOpKind.LOCK, 60L, j5Site);
            j5Listener.executionFinished(j5Fail, TestExecutionResult.failed(new AssertionError("j5-boom")));
            assertTrue(Files.isRegularFile(j5Capsule));

            byte[] j5Bytes = Files.readAllBytes(j5Capsule);
            assertTrue(RewindCapsuleV2Recorder.verifyBinarySha256(j5Bytes));
            assertEquals(6, ByteBuffer.wrap(j5Bytes).order(ByteOrder.LITTLE_ENDIAN).getInt(12));
            LinkedHashMap<Integer, String> j5Sites = parseSlab6Sites(j5Bytes);
            assertNotNull(j5Sites);
            assertEquals("com.acme.J5Target#exec:88@3", j5Sites.get(Integer.valueOf(j5Site)));
            assertEquals("com.acme.J5Suite#failsWithRace", RewindCapsuleV2Recorder.getFailureAnchor().targetId);
            assertEquals("j5-boom", RewindCapsuleV2Recorder.getFailureAnchor().message);
        } finally {
            RewindCapsuleV2Recorder.resetForTest();
            if (prevActive == null) {
                System.clearProperty("rewind.active");
            } else {
                System.setProperty("rewind.active", prevActive);
            }
        }
    }
}
