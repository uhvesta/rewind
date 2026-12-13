package dev.rewind.agent;

import dev.rewind.rt.RewindCapsuleV2Recorder;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindStaticUndoLog;
import dev.rewind.rt.RewindSyncSketchRecorder;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;
import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;
import org.objectweb.asm.tree.AbstractInsnNode;
import org.objectweb.asm.tree.ClassNode;
import org.objectweb.asm.tree.MethodInsnNode;
import org.objectweb.asm.tree.MethodNode;

import java.io.IOException;
import java.io.InputStream;
import java.lang.reflect.Constructor;
import java.lang.reflect.Method;
import java.net.URL;
import java.net.URLClassLoader;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.Arrays;
import java.util.Collections;
import java.util.Enumeration;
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
}
