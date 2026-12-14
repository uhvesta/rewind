package dev.rewind;

import dev.rewind.agent.BytecodeCache;
import dev.rewind.agent.ClassSummaryIndex;
import dev.rewind.agent.FieldMetaCache;
import dev.rewind.agent.RewindAgent;
import dev.rewind.agent.RewindClassTransformer;
import dev.rewind.agent.RewindRunner;
import dev.rewind.rt.EventLog;
import dev.rewind.rt.RewindCompletableFuture;
import dev.rewind.rt.RewindExecutor;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindStaticUndoLog;
import dev.rewind.rt.RewindThread;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Type;

import javax.tools.JavaCompiler;
import javax.tools.JavaFileObject;
import javax.tools.StandardJavaFileManager;
import javax.tools.ToolProvider;
import java.io.BufferedReader;
import java.io.BufferedWriter;
import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.IOException;
import java.io.InputStreamReader;
import java.io.OutputStreamWriter;
import java.lang.ref.WeakReference;
import java.lang.reflect.Field;
import java.lang.reflect.Method;
import java.net.URI;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Collections;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CountDownLatch;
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
public class WaveHJvmFixesTest {

    public static final AtomicBoolean CHILD_CLINIT_OBSERVED = new AtomicBoolean(false);
    public static final AtomicInteger BASE_CLINIT_COUNT = new AtomicInteger(0);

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
        CHILD_CLINIT_OBSERVED.set(false);
        BASE_CLINIT_COUNT.set(0);
        resetState();
    }

    @AfterEach
    void restorePropsAndReset() {
        for (String p : PROPS) {
            restoreProp(p, savedProps.get(p));
        }
        CHILD_CLINIT_OBSERVED.set(false);
        BASE_CLINIT_COUNT.set(0);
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
    // 1. JVM-01: Foreign static write inside <clinit> requires retiring loader
    // -------------------------------------------------------------------------

    @Test
    void clinitForeignWriteRequiresRetireBothDirectAndViaHelperWhileOwnClinitStaysReusable() throws Exception {
        String bName = "waveh/ForeignTargetB";
        String aName = "waveh/ClinitDirectWriterA";
        String cName = "waveh/ForeignTargetC";
        String helperWriterName = "waveh/ClinitHelperWriterA";

        byte[] rawB = intHolderWithDefaultBytes(bName, "x", 10);
        byte[] rawA = crossClassClinitWriterBytes(aName, "a", 123, bName, "x", 42);
        byte[] rawC = intHolderWithDefaultBytes(cName, "c", 77);

        // Helper class whose <clinit> writes its own field AND calls helper() that mutates C.c
        ClassWriter hw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        hw.visit(V1_8, ACC_PUBLIC, helperWriterName, null, "java/lang/Object", null);
        hw.visitField(ACC_PUBLIC | ACC_STATIC, "own", "I", null, null).visitEnd();
        MethodVisitor hClinit = hw.visitMethod(ACC_STATIC, "<clinit>", "()V", null, null);
        hClinit.visitCode();
        hClinit.visitIntInsn(SIPUSH, 321);
        hClinit.visitFieldInsn(PUTSTATIC, helperWriterName, "own", "I");
        hClinit.visitMethodInsn(INVOKESTATIC, helperWriterName, "touchForeign", "()V", false);
        hClinit.visitInsn(RETURN);
        hClinit.visitMaxs(0, 0);
        hClinit.visitEnd();

        MethodVisitor touch = hw.visitMethod(ACC_PUBLIC | ACC_STATIC, "touchForeign", "()V", null, null);
        touch.visitCode();
        touch.visitIntInsn(SIPUSH, 99);
        touch.visitFieldInsn(PUTSTATIC, cName, "c", "I");
        touch.visitInsn(RETURN);
        touch.visitMaxs(0, 0);
        touch.visitEnd();
        hw.visitEnd();

        ByteArrayClassLoader loader = new ByteArrayClassLoader(WaveHJvmFixesTest.class.getClassLoader());
        Class<?> clsB = loader.define(bName.replace('/', '.'), transform(bName, rawB, "full", true));
        Class<?> clsA = loader.define(aName.replace('/', '.'), transform(aName, rawA, "full", true));
        Class<?> clsC = loader.define(cName.replace('/', '.'), transform(cName, rawC, "full", true));
        Class<?> clsH = loader.define(helperWriterName.replace('/', '.'), transform(helperWriterName, hw.toByteArray(), "full", true));

        // Direct foreign write inside A.<clinit>
        assertEquals(10, clsB.getField("x").getInt(null));
        RewindStaticUndoLog.beginEpoch();
        Class.forName(clsA.getName(), true, loader);
        assertEquals(123, clsA.getField("a").getInt(null));
        assertEquals(42, clsB.getField("x").getInt(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch(),
                "Foreign static write inside <clinit> must refuse loader reuse");
        assertEquals(10, clsB.getField("x").getInt(null), "B.x must still roll back before retiring");
        String reason1 = RewindStaticUndoLog.getRetireReason();
        assertNotNull(reason1);
        assertTrue(reason1.startsWith("clinit_foreign_write:"),
                "Expected clinit_foreign_write retire reason, got: " + reason1);

        // Helper method called from <clinit> writing foreign C.c also retires
        RewindStaticUndoLog.beginEpoch();
        Class.forName(clsH.getName(), true, loader);
        assertEquals(321, clsH.getField("own").getInt(null));
        assertEquals(99, clsC.getField("c").getInt(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch(),
                "Indirect foreign static write via <clinit> helper must refuse loader reuse");
        assertEquals(77, clsC.getField("c").getInt(null));
        String reason2 = RewindStaticUndoLog.getRetireReason();
        assertNotNull(reason2);
        assertTrue(reason2.startsWith("clinit_foreign_write:"),
                "Expected clinit_foreign_write retire reason, got: " + reason2);

        // Own <clinit> write (no foreign write) remains reusable
        String ownName = "waveh/OwnClinitOnly";
        ClassWriter ownCw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        ownCw.visit(V1_8, ACC_PUBLIC, ownName, null, "java/lang/Object", null);
        ownCw.visitField(ACC_PUBLIC | ACC_STATIC, "v", "I", null, null).visitEnd();
        MethodVisitor ownClinit = ownCw.visitMethod(ACC_STATIC, "<clinit>", "()V", null, null);
        ownClinit.visitCode();
        ownClinit.visitMethodInsn(INVOKESTATIC, ownName, "initOwn", "()V", false);
        ownClinit.visitInsn(RETURN);
        ownClinit.visitMaxs(0, 0);
        ownClinit.visitEnd();
        MethodVisitor initOwn = ownCw.visitMethod(ACC_PUBLIC | ACC_STATIC, "initOwn", "()V", null, null);
        initOwn.visitCode();
        initOwn.visitIntInsn(SIPUSH, 55);
        initOwn.visitFieldInsn(PUTSTATIC, ownName, "v", "I");
        initOwn.visitInsn(RETURN);
        initOwn.visitMaxs(0, 0);
        initOwn.visitEnd();
        ownCw.visitEnd();

        Class<?> ownCls = loader.define(ownName.replace('/', '.'), transform(ownName, ownCw.toByteArray(), "full", true));
        RewindStaticUndoLog.beginEpoch();
        assertEquals(55, ownCls.getField("v").getInt(null));
        assertTrue(RewindStaticUndoLog.rollbackEpoch(),
                "Own <clinit> helper write must remain reusable");
    }

    // -------------------------------------------------------------------------
    // 2. JVM-02: Inherited PUTSTATIC Child.value resolves to Base without initializing Child
    // -------------------------------------------------------------------------

    @Test
    void inheritedPutStaticResolvesDeclaringBaseWithoutInitializingChild() throws Exception {
        String baseName = "waveh/InheritBase";
        String childName = "waveh/InheritChild";
        String mutatorName = "waveh/InheritMutator";
        String selfHookOwner = Type.getInternalName(WaveHJvmFixesTest.class);

        // Base: <clinit> increments BASE_CLINIT_COUNT, sets value=10, and also tests Base.<clinit> doing PUTSTATIC Child.value=10
        ClassWriter baseCw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        baseCw.visit(V1_8, ACC_PUBLIC, baseName, null, "java/lang/Object", null);
        baseCw.visitField(ACC_PUBLIC | ACC_STATIC, "value", "I", null, null).visitEnd();
        MethodVisitor bClinit = baseCw.visitMethod(ACC_STATIC, "<clinit>", "()V", null, null);
        bClinit.visitCode();
        bClinit.visitFieldInsn(GETSTATIC, selfHookOwner, "BASE_CLINIT_COUNT", "Ljava/util/concurrent/atomic/AtomicInteger;");
        bClinit.visitMethodInsn(INVOKEVIRTUAL, "java/util/concurrent/atomic/AtomicInteger", "incrementAndGet", "()I", false);
        bClinit.visitInsn(POP);
        bClinit.visitIntInsn(BIPUSH, 10);
        bClinit.visitFieldInsn(PUTSTATIC, childName, "value", "I");
        bClinit.visitInsn(RETURN);
        bClinit.visitMaxs(0, 0);
        bClinit.visitEnd();
        baseCw.visitEnd();

        // Child extends Base: <clinit> flips CHILD_CLINIT_OBSERVED = true (must NOT run on PUTSTATIC Child.value!)
        ClassWriter childCw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        childCw.visit(V1_8, ACC_PUBLIC, childName, null, baseName, null);
        MethodVisitor cClinit = childCw.visitMethod(ACC_STATIC, "<clinit>", "()V", null, null);
        cClinit.visitCode();
        cClinit.visitFieldInsn(GETSTATIC, selfHookOwner, "CHILD_CLINIT_OBSERVED", "Ljava/util/concurrent/atomic/AtomicBoolean;");
        cClinit.visitInsn(ICONST_1);
        cClinit.visitMethodInsn(INVOKEVIRTUAL, "java/util/concurrent/atomic/AtomicBoolean", "set", "(Z)V", false);
        cClinit.visitInsn(RETURN);
        cClinit.visitMaxs(0, 0);
        cClinit.visitEnd();
        childCw.visitEnd();

        // Mutator: writeViaChild(int v) does PUTSTATIC Child.value = v
        ClassWriter mutCw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        mutCw.visit(V1_8, ACC_PUBLIC, mutatorName, null, "java/lang/Object", null);
        MethodVisitor writeViaChild = mutCw.visitMethod(ACC_PUBLIC | ACC_STATIC, "writeViaChild", "(I)V", null, null);
        writeViaChild.visitCode();
        writeViaChild.visitVarInsn(ILOAD, 0);
        writeViaChild.visitFieldInsn(PUTSTATIC, childName, "value", "I");
        writeViaChild.visitInsn(RETURN);
        writeViaChild.visitMaxs(0, 0);
        writeViaChild.visitEnd();
        mutCw.visitEnd();

        // Pre-populate FieldMetaCache via transformer's shared cache? Let's test BOTH:
        // Case A: runtime resolution when Child is NOT known in FieldMetaCache at transform time (custom loader without resource lookup)
        ByteArrayClassLoader noResourceLoader = new ByteArrayClassLoader(WaveHJvmFixesTest.class.getClassLoader());
        byte[] transBase = transformWithLoader(noResourceLoader, baseName, baseCw.toByteArray(), "full", true);
        byte[] transChild = transformWithLoader(noResourceLoader, childName, childCw.toByteArray(), "full", true);
        byte[] transMut = transformWithLoader(noResourceLoader, mutatorName, mutCw.toByteArray(), "full", true);

        Class<?> baseCls = noResourceLoader.define(baseName.replace('/', '.'), transBase);
        Class<?> childCls = noResourceLoader.define(childName.replace('/', '.'), transChild);
        Class<?> mutCls = noResourceLoader.define(mutatorName.replace('/', '.'), transMut);

        assertEquals(0, BASE_CLINIT_COUNT.get());
        assertFalse(CHILD_CLINIT_OBSERVED.get());

        RewindStaticUndoLog.beginEpoch();
        mutCls.getMethod("writeViaChild", int.class).invoke(null, 99);
        assertEquals(1, BASE_CLINIT_COUNT.get(), "Declaring Base must be initialized once");
        assertFalse(CHILD_CLINIT_OBSERVED.get(),
                "PUTSTATIC Child.value must NOT initialize Child");
        assertEquals(99, baseCls.getField("value").getInt(null));
        assertTrue(RewindStaticUndoLog.rollbackEpoch(),
                "Base.<clinit> writing Child.value (own declaring field) must stay reusable");
        assertEquals(10, baseCls.getField("value").getInt(null),
                "Base.value must roll back to Base.<clinit>'s initial value 10");
        assertFalse(CHILD_CLINIT_OBSERVED.get());

        // Case B: direct onBeforePutStatic(childCls, slotRegisteredUnderChild) also resolves declaring Base without initializing Child
        CHILD_CLINIT_OBSERVED.set(false);
        BASE_CLINIT_COUNT.set(0);
        RewindStaticUndoLog.resetForTest();
        ByteArrayClassLoader loader2 = new ByteArrayClassLoader(WaveHJvmFixesTest.class.getClassLoader());
        Class<?> base2 = loader2.define(baseName.replace('/', '.'), transBase);
        Class<?> child2 = loader2.define(childName.replace('/', '.'), transChild);
        int childSlot = RewindStaticUndoLog.registerStaticField(childName, "value", "I");
        RewindStaticUndoLog.beginEpoch();
        RewindStaticUndoLog.onBeforePutStatic(child2, childSlot);
        base2.getField("value").setInt(null, 555);
        assertEquals(1, BASE_CLINIT_COUNT.get());
        assertFalse(CHILD_CLINIT_OBSERVED.get(),
                "onBeforePutStatic(Child.class, slot) must not initialize Child");
        Method cachedOwnerMethod = RewindStaticUndoLog.class.getDeclaredMethod("cachedOwnerClassForTest", int.class);
        cachedOwnerMethod.setAccessible(true);
        assertSame(base2, cachedOwnerMethod.invoke(null, childSlot),
                "cachedOwnerClass must be declaring Base, not Child");
        assertTrue(RewindStaticUndoLog.rollbackEpoch());
        assertEquals(10, base2.getField("value").getInt(null));
        assertNotNull(childCls);

        // Case C: when FieldMetaCache CAN resolve Child.class and Base.class via resources, transformer
        // also skips Child initialization and aliases Child.value directly to Base's slot.
        CHILD_CLINIT_OBSERVED.set(false);
        BASE_CLINIT_COUNT.set(0);
        RewindStaticUndoLog.resetForTest();
        byte[] rawBaseBytes = baseCw.toByteArray();
        byte[] rawChildBytes = childCw.toByteArray();
        byte[] rawMutBytes = mutCw.toByteArray();
        ClassLoader resourceLoader = new ClassLoader(WaveHJvmFixesTest.class.getClassLoader()) {
            @Override
            public java.io.InputStream getResourceAsStream(String name) {
                if ((baseName + ".class").equals(name)) {
                    return new java.io.ByteArrayInputStream(rawBaseBytes);
                }
                if ((childName + ".class").equals(name)) {
                    return new java.io.ByteArrayInputStream(rawChildBytes);
                }
                return super.getResourceAsStream(name);
            }

            @Override
            protected Class<?> findClass(String name) throws ClassNotFoundException {
                if (baseName.replace('/', '.').equals(name)) {
                    byte[] t = transformWithLoader(this, baseName, rawBaseBytes, "full", true);
                    return defineClass(name, t, 0, t.length);
                }
                if (childName.replace('/', '.').equals(name)) {
                    byte[] t = transformWithLoader(this, childName, rawChildBytes, "full", true);
                    return defineClass(name, t, 0, t.length);
                }
                if (mutatorName.replace('/', '.').equals(name)) {
                    byte[] t = transformWithLoader(this, mutatorName, rawMutBytes, "full", true);
                    return defineClass(name, t, 0, t.length);
                }
                throw new ClassNotFoundException(name);
            }
        };
        Class<?> resMut = Class.forName(mutatorName.replace('/', '.'), true, resourceLoader);
        RewindStaticUndoLog.beginEpoch();
        resMut.getMethod("writeViaChild", int.class).invoke(null, 123);
        assertEquals(1, BASE_CLINIT_COUNT.get());
        assertFalse(CHILD_CLINIT_OBSERVED.get(),
                "Resource-resolved Child must also remain uninitialized on PUTSTATIC Child.value");
        assertTrue(RewindStaticUndoLog.rollbackEpoch());
    }

    // -------------------------------------------------------------------------
    // 3. JVM-03: Surviving non-exempt unmanaged threads populate survivingThreads & retire
    // -------------------------------------------------------------------------

    @Test
    void survivingUnmanagedThreadPopulatesSurvivingThreadsAndRetiresWarmWorker(@TempDir Path dir) throws Throwable {
        System.setProperty(RewindScheduler.TEARDOWN_JOIN_MS_PROPERTY, "50");

        // Part A: Leaked unmanaged raw thread alive after bounded teardown retires session
        CountDownLatch started = new CountDownLatch(1);
        CountDownLatch release = new CountDownLatch(1);
        Thread rogue = new Thread(() -> {
            started.countDown();
            try {
                release.await(15L, TimeUnit.SECONDS);
            } catch (InterruptedException ignored) {
            }
        }, "waveh-leaked-unmanaged");
        rogue.setDaemon(true);
        try {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("unmanaged-survivor"), 301L);
            RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                rogue.start();
                assertTrue(started.await(5L, TimeUnit.SECONDS));
            });
            assertTrue(res.unmanagedThreadsObserved >= 1);
            assertTrue(res.unmanagedThreadNames.contains("waveh-leaked-unmanaged"));
            assertTrue(res.survivingThreads.contains("waveh-leaked-unmanaged"),
                    "Surviving unmanaged thread must be listed in survivingThreads: " + res.survivingThreads);
            assertEquals("surviving_threads", res.retireReason);
            Method warmRetireMethod = RewindRunner.class.getDeclaredMethod(
                    "warmRetireReason", RewindScheduler.SessionResult.class, String.class, String.class);
            warmRetireMethod.setAccessible(true);
            String retire = (String) warmRetireMethod.invoke(null, res, null, null);
            assertNotNull(retire);
            assertTrue(retire.contains("waveh-leaked-unmanaged"), "Expected survivor name in retire reason: " + retire);

            // Defensive check on RewindRunner.warmRetireReason even if retireReason was null while survivingThreads non-empty
            RewindScheduler.SessionResult manual = new RewindScheduler.SessionResult();
            manual.survivingThreads = Collections.singletonList("manual-unmanaged-survivor");
            manual.retireReason = null;
            assertEquals("surviving_threads: manual-unmanaged-survivor",
                    warmRetireMethod.invoke(null, manual, null, null));
        } finally {
            release.countDown();
            rogue.join(5_000L);
        }

        // Part A2: An unmanaged thread that exits during bounded teardown is NOT reported as a survivor
        CountDownLatch shortStarted = new CountDownLatch(1);
        Thread shortLived = new Thread(() -> {
            shortStarted.countDown();
            try {
                Thread.sleep(15L);
            } catch (InterruptedException ignored) {
            }
        }, "waveh-short-unmanaged");
        shortLived.setDaemon(true);
        CountDownLatch managedRelease = new CountDownLatch(1);
        RewindScheduler.SessionConfig shortCfg = baseConfig(dir.resolve("unmanaged-exited-in-teardown"), 302L);
        RewindScheduler.SessionResult shortRes = runSessionReturningResult(shortCfg, sched -> {
            RewindThread slowManaged = new RewindThread(() -> {
                try {
                    RewindHooks.threadSleep(10_000L, "Slow.java", 1);
                } catch (Throwable ignored) {
                }
                while (managedRelease.getCount() > 0) {
                    try {
                        Thread.sleep(5L);
                    } catch (Throwable ignored) {
                    }
                }
            }, "slow-managed-for-budget");
            slowManaged.setDaemon(true);
            slowManaged.start();
            RewindHooks.threadYield("Slow.java", 2);
            shortLived.start();
            assertTrue(shortStarted.await(5L, TimeUnit.SECONDS));
        });
        managedRelease.countDown();
        shortLived.join(5_000L);
        assertTrue(shortRes.unmanagedThreadNames.contains("waveh-short-unmanaged"));
        assertFalse(shortRes.survivingThreads.contains("waveh-short-unmanaged"),
                "Unmanaged thread that exited during bounded teardown must not be in survivingThreads: "
                        + shortRes.survivingThreads);

        // Part B: End-to-end warm --server subprocess returns reusable:false when test leaks a surviving unmanaged thread
        Path classesDir = dir.resolve("classes-jvm03");
        String targetSrc = ""
                + "package waveh;\n"
                + "import java.util.concurrent.atomic.AtomicBoolean;\n"
                + "public class UnmanagedLeakTarget {\n"
                + "    public static void main(String[] args) throws Exception {\n"
                + "        AtomicBoolean started = new AtomicBoolean(false);\n"
                + "        Runnable rogueBody = () -> {\n"
                + "            started.set(true);\n"
                + "            for (int i = 0; i < 400; i++) {\n"
                + "                try { Thread.sleep(50L); } catch (Throwable ignored) {}\n"
                + "            }\n"
                + "        };\n"
                + "        // Construct raw java.lang.Thread reflectively so bytecode rewriting leaves it unmanaged\n"
                + "        Thread bg = Thread.class.getConstructor(Runnable.class, String.class)\n"
                + "                .newInstance(rogueBody, \"waveh-rogue-daemon\");\n"
                + "        bg.setDaemon(true);\n"
                + "        bg.start();\n"
                + "        long deadline = System.nanoTime() + 5_000_000_000L;\n"
                + "        while (!started.get() && System.nanoTime() < deadline) {\n"
                + "            Thread.onSpinWait();\n"
                + "        }\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Collections.singletonMap("waveh/UnmanagedLeakTarget.java", targetSrc));

        Process proc = startWarmServer(dir, classesDir, false, dir.resolve("jvm03-stderr.log"), 50L);
        try (BufferedWriter stdin = new BufferedWriter(new OutputStreamWriter(proc.getOutputStream(), StandardCharsets.UTF_8));
             BufferedReader stdout = new BufferedReader(new InputStreamReader(proc.getInputStream(), StandardCharsets.UTF_8))) {
            stdin.write("{\"op\":\"ping\",\"requestId\":\"jvm03-ping\"}\n");
            stdin.flush();
            assertNotNull(stdout.readLine());

            Path runDir = dir.resolve("jvm03-warm-run");
            Files.createDirectories(runDir);
            stdin.write(buildRunRequest("jvm03-req-1", "jvm03-1", runDir, 1L, "waveh.UnmanagedLeakTarget", "main") + "\n");
            stdin.flush();
            String replyLine = stdout.readLine();
            assertNotNull(replyLine);
            Map<String, Object> reply = RewindRunner.parseJsonObject(replyLine);
            assertEquals(Boolean.FALSE, reply.get("reusable"),
                    "Leaked unmanaged thread must make warm worker non-reusable: " + reply);
            String retireReason = (String) reply.get("retireReason");
            assertNotNull(retireReason);
            assertTrue(retireReason.startsWith("surviving_threads:") && retireReason.contains("waveh-rogue-daemon"),
                    "Expected surviving_threads retireReason mentioning waveh-rogue-daemon, got: " + retireReason);

            stdin.write("{\"op\":\"shutdown\"}\n");
            stdin.flush();
            stdout.readLine();
        }
        assertTrue(proc.waitFor(15, TimeUnit.SECONDS));
        assertEquals(0, proc.exitValue());
    }

    // -------------------------------------------------------------------------
    // 4. JVM-04: RewindThread named "rewind-watchdog" never gets name-based bypass
    // -------------------------------------------------------------------------

    @Test
    void rewindThreadNamedWatchdogIsScheduledAndNotBypassed(@TempDir Path dir) throws Throwable {
        Method isJvmInternalObj = RewindScheduler.class.getDeclaredMethod("isJvmInternalThreadObj", Thread.class);
        isJvmInternalObj.setAccessible(true);
        Method registerInternal = RewindScheduler.class.getDeclaredMethod("registerRuntimeInternalThread", Thread.class);
        registerInternal.setAccessible(true);

        RewindThread spoofWatchdog = new RewindThread(() -> {}, "rewind-watchdog");
        RewindThread spoofParentGuard = new RewindThread(() -> {}, "rewind-parent-guard");
        RewindThread spoofSentinel = new RewindThread(() -> {}, "rewind-stdin-sentinel");
        assertFalse((Boolean) isJvmInternalObj.invoke(null, spoofWatchdog),
                "Unbypassed RewindThread named rewind-watchdog must not get internal bypass");
        assertFalse((Boolean) isJvmInternalObj.invoke(null, spoofParentGuard));
        assertFalse((Boolean) isJvmInternalObj.invoke(null, spoofSentinel));

        RewindThread explicitBypass = new RewindThread(() -> {}, "rewind-watchdog");
        explicitBypass.setInternalJvmBypass(true);
        assertTrue((Boolean) isJvmInternalObj.invoke(null, explicitBypass));

        RewindThread explicitRegistered = new RewindThread(() -> {}, "custom-rt-internal");
        registerInternal.invoke(null, explicitRegistered);
        assertTrue((Boolean) isJvmInternalObj.invoke(null, explicitRegistered));

        // Plain runtime Thread is not recognized by name alone; requires identity registration (Wave I I-JVM-03)
        Thread plainWatchdog = new Thread(() -> {}, "rewind-watchdog");
        assertFalse((Boolean) isJvmInternalObj.invoke(null, plainWatchdog));
        Thread registeredPlainWatchdog = new Thread(() -> {}, "rewind-watchdog");
        registerInternal.invoke(null, registeredPlainWatchdog);
        assertTrue((Boolean) isJvmInternalObj.invoke(null, registeredPlainWatchdog));

        // Managed RewindThread named "rewind-watchdog" must actually be scheduled via startThread / onThreadBodyEnter
        Path runDir = dir.resolve("managed-spoof-watchdog");
        RewindScheduler.SessionConfig cfg = baseConfig(runDir, 401L);
        AtomicBoolean ran = new AtomicBoolean(false);
        AtomicReference<Thread> observedActive = new AtomicReference<>();
        RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
            RewindThread fake = new RewindThread(() -> {
                RewindHooks.onStep("WaveH", "WaveH.java", 1, "line");
                observedActive.set(sched.getActiveJavaThread());
                ran.set(true);
            }, "rewind-watchdog");
            fake.start();
            RewindHooks.threadJoin(fake, "WaveH.java", 2);
        });
        assertEquals("pass", res.status);
        assertTrue(ran.get());
        assertNotNull(observedActive.get());
        assertEquals("rewind-watchdog", observedActive.get().getName());
        assertEquals(0, res.unmanagedThreadsObserved);
        List<EventLog.CanonicalEvent> events = EventLog.readAll(runDir.resolve("events.jsonl"));
        assertTrue(events.stream().anyMatch(e -> e.kind == EventLog.EventKind.THREAD_START),
                "Spoofed RewindThread named rewind-watchdog must emit THREAD_START");

        // Unmanaged RewindThread named "rewind-watchdog" (started from an unmanaged thread under IGNORE policy)
        // must NOT be granted internal bypass by requireManagedThreadLocked or scanUnmanagedThreadsAtSessionEndLocked.
        System.setProperty(RewindScheduler.TEARDOWN_JOIN_MS_PROPERTY, "50");
        RewindScheduler.SessionConfig unmanagedCfg = baseConfig(dir.resolve("unmanaged-spoof-watchdog"), 402L);
        unmanagedCfg.unmanagedPolicy = RewindScheduler.UnmanagedThreadPolicy.IGNORE;
        CountDownLatch rogueEnteredHook = new CountDownLatch(1);
        CountDownLatch rogueRelease = new CountDownLatch(1);
        RewindThread rogueWatchdog = new RewindThread(() -> {
            RewindHooks.onStep("WaveH", "WaveH.java", 10, "line");
            rogueEnteredHook.countDown();
            try {
                rogueRelease.await(10L, TimeUnit.SECONDS);
            } catch (InterruptedException ignored) {
            }
        }, "rewind-watchdog");
        rogueWatchdog.setDaemon(true);
        Thread rogueStarter = new Thread(rogueWatchdog::start, "rogue-starter");
        try {
            RewindScheduler.SessionResult unmanagedRes = runSessionReturningResult(unmanagedCfg, sched -> {
                rogueStarter.start();
                rogueStarter.join(5_000L);
                assertTrue(rogueEnteredHook.await(5L, TimeUnit.SECONDS));
            });
            assertTrue(unmanagedRes.unmanagedThreadNames.contains("rewind-watchdog"),
                    "Unmanaged RewindThread named rewind-watchdog must not be exempted: "
                            + unmanagedRes.unmanagedThreadNames);
            assertTrue(unmanagedRes.survivingThreads.contains("rewind-watchdog"),
                    "Surviving unbypassed RewindThread named rewind-watchdog must be in survivingThreads: "
                            + unmanagedRes.survivingThreads);
        } finally {
            rogueRelease.countDown();
            rogueWatchdog.join(5_000L);
        }
    }

    // -------------------------------------------------------------------------
    // 5. JVM-05: completeRun merges completionHb for sync thenRun and async thenRunAsync
    // -------------------------------------------------------------------------

    @Test
    void thenRunAndThenRunAsyncPropagateCompletionHbWithoutFalseDataRaces(@TempDir Path dir) throws Throwable {
        // Sync thenRun after completion on another thread
        Path syncDir = dir.resolve("thenrun-sync");
        RewindScheduler.SessionConfig syncCfg = baseConfig(syncDir, 501L);
        syncCfg.detectRaces = true;
        final int[] sharedSync = new int[1];
        RewindScheduler.SessionResult syncRes = runSessionReturningResult(syncCfg, sched -> {
            RewindCompletableFuture<String> cf = new RewindCompletableFuture<>();
            Object marker = new Object();
            RewindThread writer = new RewindThread(() -> {
                RewindHooks.onFieldAccess(marker, "WaveH$Box", "value", true, false, "WaveH.java", 10);
                sharedSync[0] = 42;
                cf.complete("done");
            }, "cf-writer");
            writer.start();
            while (!cf.isDone()) {
                RewindHooks.threadYield("WaveH.java", 15);
            }
            AtomicInteger observed = new AtomicInteger();
            cf.thenRun(() -> {
                RewindHooks.onFieldAccess(marker, "WaveH$Box", "value", false, false, "WaveH.java", 20);
                observed.set(sharedSync[0]);
            }).get();
            assertEquals(42, observed.get());
            RewindHooks.threadJoin(writer, "WaveH.java", 25);
        });
        assertEquals("pass", syncRes.status);
        List<EventLog.CanonicalEvent> syncEvents = EventLog.readAll(syncDir.resolve("events.jsonl"));
        assertTrue(syncEvents.stream().noneMatch(e -> "diag.data_race".equals(e.op)),
                "thenRun must propagate completion HB without false data race: " + syncEvents);

        // Async thenRunAsync after completion on another thread
        Path asyncDir = dir.resolve("thenrun-async");
        RewindScheduler.SessionConfig asyncCfg = baseConfig(asyncDir, 502L);
        asyncCfg.detectRaces = true;
        final int[] sharedAsync = new int[1];
        RewindScheduler.SessionResult asyncRes = runSessionReturningResult(asyncCfg, sched -> {
            RewindExecutor exec = new RewindExecutor(2, r -> new RewindThread(r, "cf-pool"));
            try {
                RewindCompletableFuture<String> cf = new RewindCompletableFuture<>();
                Object marker = new Object();
                RewindThread writer = new RewindThread(() -> {
                    RewindHooks.onFieldAccess(marker, "WaveH$AsyncBox", "value", true, false, "WaveH.java", 30);
                    sharedAsync[0] = 99;
                    cf.complete("done");
                }, "cf-async-writer");
                writer.start();
                while (!cf.isDone()) {
                    RewindHooks.threadYield("WaveH.java", 35);
                }
                AtomicInteger observed = new AtomicInteger();
                cf.thenRunAsync(() -> {
                    RewindHooks.onFieldAccess(marker, "WaveH$AsyncBox", "value", false, false, "WaveH.java", 40);
                    observed.set(sharedAsync[0]);
                }, exec).get();
                assertEquals(99, observed.get());
                RewindHooks.threadJoin(writer, "WaveH.java", 45);
            } finally {
                exec.shutdownNow();
            }
        });
        assertEquals("pass", asyncRes.status);
        List<EventLog.CanonicalEvent> asyncEvents = EventLog.readAll(asyncDir.resolve("events.jsonl"));
        assertTrue(asyncEvents.stream().noneMatch(e -> "diag.data_race".equals(e.op)),
                "thenRunAsync must propagate completion HB without false data race: " + asyncEvents);

        // Negative control: without completion HB, concurrent field access DOES emit diag.data_race
        Path raceDir = dir.resolve("thenrun-negative-race");
        RewindScheduler.SessionConfig raceCfg = baseConfig(raceDir, 503L);
        raceCfg.detectRaces = true;
        RewindScheduler.SessionResult raceRes = runSessionReturningResult(raceCfg, sched -> {
            Object marker = new Object();
            AtomicBoolean written = new AtomicBoolean(false);
            RewindThread writer = new RewindThread(() -> {
                RewindHooks.onFieldAccess(marker, "WaveH$RaceBox", "value", true, false, "WaveH.java", 50);
                written.set(true);
            }, "race-writer");
            writer.start();
            while (!written.get()) {
                RewindHooks.threadYield("WaveH.java", 55);
            }
            RewindHooks.onFieldAccess(marker, "WaveH$RaceBox", "value", false, false, "WaveH.java", 60);
            RewindHooks.threadJoin(writer, "WaveH.java", 65);
        });
        assertEquals("pass", raceRes.status);
        List<EventLog.CanonicalEvent> raceEvents = EventLog.readAll(raceDir.resolve("events.jsonl"));
        assertTrue(raceEvents.stream().anyMatch(e -> "diag.data_race".equals(e.op)),
                "Expected diag.data_race in negative control without HB edge");
    }

    // -------------------------------------------------------------------------
    // 6. JVM-06: registerEitherStage detaches losing inputs and releases child/payload
    // -------------------------------------------------------------------------

    private static WeakReference<?>[] runApplyToEitherWinnerCase(RewindCompletableFuture<byte[]> loser) throws Exception {
        RewindCompletableFuture<byte[]> winner = new RewindCompletableFuture<>();
        byte[] payload = new byte[512 * 1024];
        payload[0] = 7;
        CompletableFuture<byte[]> child = winner.applyToEither(loser, v -> v);
        WeakReference<CompletableFuture<byte[]>> childRef = new WeakReference<>(child);
        WeakReference<RewindCompletableFuture<byte[]>> winnerRef = new WeakReference<>(winner);
        WeakReference<byte[]> payloadRef = new WeakReference<>(payload);
        assertTrue(winner.complete(payload));
        assertSame(payload, child.get());
        return new WeakReference<?>[]{childRef, payloadRef, winnerRef};
    }

    private static WeakReference<CompletableFuture<Void>> runEitherCancelCase(
            RewindCompletableFuture<String> input1,
            RewindCompletableFuture<String> input2
    ) {
        CompletableFuture<Void> child = input1.runAfterEither(input2, () -> {});
        WeakReference<CompletableFuture<Void>> childRef = new WeakReference<>(child);
        assertTrue(child.cancel(false));
        return childRef;
    }

    @Test
    void eitherStagesDetachLosingInputsOnSettlementAndCancellation(@TempDir Path dir) throws Throwable {
        RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("either-detach"), 601L);
        Field headField = RewindCompletableFuture.class.getDeclaredField("pendingCallbacksHead");
        headField.setAccessible(true);
        Field hasPendingField = RewindCompletableFuture.class.getDeclaredField("hasPendingCallbacks");
        hasPendingField.setAccessible(true);

        RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
            // 1) Settled winner detaches losing RewindCompletableFuture and frees child/payload/winner
            RewindCompletableFuture<byte[]> loser = new RewindCompletableFuture<>();
            WeakReference<?>[] refs = runApplyToEitherWinnerCase(loser);
            assertNull(headField.get(loser), "Losing either input must have pendingCallbacksHead detached");
            assertFalse((Boolean) hasPendingField.get(loser));
            awaitGcCleared(refs[0]);
            awaitGcCleared(refs[1]);
            awaitGcCleared(refs[2]);
            assertNull(refs[0].get(), "Settled either child must not be retained by losing future");
            assertNull(refs[1].get(), "Payload must not be retained by losing future");
            assertNull(refs[2].get(), "Winning future must not be retained by losing future");

            // 2) Child cancellation detaches both pending inputs
            RewindCompletableFuture<String> c1 = new RewindCompletableFuture<>();
            RewindCompletableFuture<String> c2 = new RewindCompletableFuture<>();
            WeakReference<CompletableFuture<Void>> cancelRef = runEitherCancelCase(c1, c2);
            assertNull(headField.get(c1), "Cancelled either child must detach input 1");
            assertNull(headField.get(c2), "Cancelled either child must detach input 2");
            assertFalse((Boolean) hasPendingField.get(c1));
            assertFalse((Boolean) hasPendingField.get(c2));
            awaitGcCleared(cancelRef);
            assertNull(cancelRef.get(), "Cancelled either child must be collectable while inputs stay incomplete");

            // 3) acceptEither with plain JDK CompletableFuture loser does not retain child or payload
            RewindCompletableFuture<byte[]> rcfWin = new RewindCompletableFuture<>();
            CompletableFuture<byte[]> plainLoser = new CompletableFuture<>();
            AtomicInteger acceptedLen = new AtomicInteger();
            byte[] payload2 = new byte[512 * 1024];
            CompletableFuture<Void> acceptChild = rcfWin.acceptEither(plainLoser, b -> acceptedLen.set(b.length));
            WeakReference<CompletableFuture<Void>> acceptChildRef = new WeakReference<>(acceptChild);
            WeakReference<byte[]> payload2Ref = new WeakReference<>(payload2);
            assertTrue(rcfWin.complete(payload2));
            acceptChild.get();
            assertEquals(512 * 1024, acceptedLen.get());
            payload2 = null;
            acceptChild = null;
            rcfWin = null;
            awaitGcCleared(acceptChildRef);
            awaitGcCleared(payload2Ref);
            assertNull(acceptChildRef.get(), "Plain loser must not retain acceptEither child");
            assertNull(payload2Ref.get(), "Plain loser must not retain payload");
        });

        assertEquals("pass", res.status,
                () -> res.failure != null ? res.failure.kind + ": " + res.failure.message : res.status);
    }

    // -------------------------------------------------------------------------
    // 7. JVM-07: $SwitchMap$, $SWITCH_TABLE$, and $jacocoData require ACC_SYNTHETIC
    // -------------------------------------------------------------------------

    @Test
    void switchMapAndJacocoArraysRequireAccSyntheticToBeExempted() {
        String userSpoofName = "waveh/UserFakeSyntheticArrays";
        ClassWriter spoofCw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        spoofCw.visit(V1_8, ACC_PUBLIC, userSpoofName, null, "java/lang/Object", null);
        // User-declared static final int[] $SwitchMap$User (NO ACC_SYNTHETIC!)
        spoofCw.visitField(ACC_PUBLIC | ACC_STATIC | ACC_FINAL, "$SwitchMap$User", "[I", null, null).visitEnd();
        spoofCw.visitField(ACC_PRIVATE | ACC_STATIC | ACC_FINAL, "$SWITCH_TABLE$User", "[I", null, null).visitEnd();
        spoofCw.visitField(ACC_PRIVATE | ACC_STATIC | ACC_TRANSIENT, "$jacocoData", "[Z", null, null).visitEnd();
        MethodVisitor init = spoofCw.visitMethod(ACC_STATIC, "<clinit>", "()V", null, null);
        init.visitCode();
        init.visitInsn(ICONST_1);
        init.visitIntInsn(NEWARRAY, T_INT);
        init.visitFieldInsn(PUTSTATIC, userSpoofName, "$SwitchMap$User", "[I");
        init.visitInsn(ICONST_1);
        init.visitIntInsn(NEWARRAY, T_INT);
        init.visitFieldInsn(PUTSTATIC, userSpoofName, "$SWITCH_TABLE$User", "[I");
        init.visitInsn(ICONST_1);
        init.visitIntInsn(NEWARRAY, T_BOOLEAN);
        init.visitFieldInsn(PUTSTATIC, userSpoofName, "$jacocoData", "[Z");
        init.visitInsn(RETURN);
        init.visitMaxs(0, 0);
        init.visitEnd();
        spoofCw.visitEnd();

        byte[] spoofBytes = spoofCw.toByteArray();
        FieldMetaCache cache = new FieldMetaCache();
        FieldMetaCache.ClassFieldInfo spoofMeta = cache.registerClassFromBytes(
                WaveHJvmFixesTest.class.getClassLoader(), userSpoofName, spoofBytes);
        assertTrue(spoofMeta.hasMutableStaticFields(),
                "Non-synthetic $SwitchMap$User / $jacocoData must mark hasMutableStaticFields");
        assertFalse(cache.shouldSkipField(WaveHJvmFixesTest.class.getClassLoader(), userSpoofName, "$jacocoData"),
                "Non-synthetic $jacocoData must not be skipped in FieldMetaCache");

        // Transforming marks RewindStaticUndoLog unsafe and retires shared loader
        transform(userSpoofName, spoofBytes, "field", true);
        assertTrue(RewindStaticUndoLog.hasUnsafeClass());
        RewindStaticUndoLog.beginEpoch();
        assertFalse(RewindStaticUndoLog.rollbackEpoch(),
                "User-declared static final int[] $SwitchMap$User must retire shared loader");

        // Direct 5-arg classifyStaticField checks without ACC_SYNTHETIC
        RewindStaticUndoLog.resetForTest();
        RewindStaticUndoLog.classifyStaticField("waveh/Direct", "$SwitchMap$User", "[I", ACC_STATIC | ACC_FINAL, false);
        assertTrue(RewindStaticUndoLog.hasUnsafeClass());

        RewindStaticUndoLog.resetForTest();
        RewindStaticUndoLog.classifyStaticField("waveh/Direct", "$SWITCH_TABLE$User", "[I", ACC_STATIC | ACC_FINAL, false);
        assertTrue(RewindStaticUndoLog.hasUnsafeClass());

        RewindStaticUndoLog.resetForTest();
        RewindStaticUndoLog.classifyStaticField("waveh/Direct", "$jacocoData", "[Z",
                ACC_PRIVATE | ACC_STATIC | ACC_TRANSIENT, false);
        assertTrue(RewindStaticUndoLog.hasUnsafeClass());

        // Real compiler/agent synthetic fields WITH ACC_SYNTHETIC remain exempted and reusable
        RewindStaticUndoLog.resetForTest();
        String realSynthName = "waveh/RealSyntheticArrays";
        ClassWriter realCw = new ClassWriter(0);
        realCw.visit(V1_8, ACC_PUBLIC, realSynthName, null, "java/lang/Object", null);
        realCw.visitField(ACC_STATIC | ACC_FINAL | ACC_SYNTHETIC, "$SwitchMap$Real", "[I", null, null).visitEnd();
        realCw.visitField(ACC_PRIVATE | ACC_STATIC | ACC_SYNTHETIC, "$SWITCH_TABLE$Real", "[I", null, null).visitEnd();
        realCw.visitField(ACC_PRIVATE | ACC_STATIC | ACC_TRANSIENT | ACC_SYNTHETIC, "$jacocoData", "[Z", null, null).visitEnd();
        realCw.visitEnd();

        byte[] realBytes = realCw.toByteArray();
        FieldMetaCache.ClassFieldInfo realMeta = cache.registerClassFromBytes(
                WaveHJvmFixesTest.class.getClassLoader(), realSynthName, realBytes);
        assertFalse(realMeta.hasMutableStaticFields());
        assertTrue(cache.shouldSkipField(WaveHJvmFixesTest.class.getClassLoader(), realSynthName, "$SwitchMap$Real"));
        assertTrue(cache.shouldSkipField(WaveHJvmFixesTest.class.getClassLoader(), realSynthName, "$SWITCH_TABLE$Real"));
        assertTrue(cache.shouldSkipField(WaveHJvmFixesTest.class.getClassLoader(), realSynthName, "$jacocoData"));

        transform(realSynthName, realBytes, "field", true);
        assertFalse(RewindStaticUndoLog.hasUnsafeClass(),
                "Verified ACC_SYNTHETIC $SwitchMap$ / $SWITCH_TABLE$ / $jacocoData must remain exempt");
        RewindStaticUndoLog.beginEpoch();
        assertTrue(RewindStaticUndoLog.rollbackEpoch());
    }

    // -------------------------------------------------------------------------
    // Helpers
    // -------------------------------------------------------------------------

    private static void awaitGcCleared(WeakReference<?> ref) throws InterruptedException {
        for (int i = 0; i < 40 && ref.get() != null; i++) {
            System.gc();
            System.runFinalization();
            Thread.sleep(10L);
        }
    }

    private static byte[] transform(String internalName, byte[] raw, String granularity, boolean staticUndo) {
        return transformWithLoader(WaveHJvmFixesTest.class.getClassLoader(), internalName, raw, granularity, staticUndo);
    }

    private static byte[] transformWithLoader(
            ClassLoader loader, String internalName, byte[] raw, String granularity, boolean staticUndo) {
        String oldUndo = System.setProperty("rewind.staticUndoLog", Boolean.toString(staticUndo));
        String oldGran = System.setProperty("rewind.granularity", granularity);
        String oldCache = System.setProperty("rewind.bytecodeCache", "false");
        try {
            return new RewindClassTransformer(Collections.emptySet(), "", "")
                    .transform(loader, internalName, null, null, raw);
        } finally {
            restoreProp("rewind.staticUndoLog", oldUndo);
            restoreProp("rewind.granularity", oldGran);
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

    private static byte[] intHolderWithDefaultBytes(String name, String fieldName, int initValue) {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        cw.visit(V1_8, ACC_PUBLIC, name, null, "java/lang/Object", null);
        cw.visitField(ACC_PUBLIC | ACC_STATIC, fieldName, "I", null, null).visitEnd();
        MethodVisitor clinit = cw.visitMethod(ACC_STATIC, "<clinit>", "()V", null, null);
        clinit.visitCode();
        clinit.visitIntInsn(SIPUSH, initValue);
        clinit.visitFieldInsn(PUTSTATIC, name, fieldName, "I");
        clinit.visitInsn(RETURN);
        clinit.visitMaxs(0, 0);
        clinit.visitEnd();
        cw.visitEnd();
        return cw.toByteArray();
    }

    private static byte[] crossClassClinitWriterBytes(
            String className,
            String ownField,
            int ownValue,
            String foreignOwner,
            String foreignField,
            int foreignValue) {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        cw.visit(V1_8, ACC_PUBLIC, className, null, "java/lang/Object", null);
        cw.visitField(ACC_PUBLIC | ACC_STATIC, ownField, "I", null, null).visitEnd();
        MethodVisitor clinit = cw.visitMethod(ACC_STATIC, "<clinit>", "()V", null, null);
        clinit.visitCode();
        clinit.visitIntInsn(SIPUSH, ownValue);
        clinit.visitFieldInsn(PUTSTATIC, className, ownField, "I");
        clinit.visitIntInsn(SIPUSH, foreignValue);
        clinit.visitFieldInsn(PUTSTATIC, foreignOwner, foreignField, "I");
        clinit.visitInsn(RETURN);
        clinit.visitMaxs(0, 0);
        clinit.visitEnd();
        cw.visitEnd();
        return cw.toByteArray();
    }

    private static Process startWarmServer(
            Path tempDir, Path classesDir, boolean staticUndoLog, Path stderrLog, long teardownJoinMs) throws Exception {
        Path agentJar = packageCurrentClassesAgentJar(tempDir);
        String cp = classesDir.toAbsolutePath() + File.pathSeparator + System.getProperty("java.class.path");
        String javaExe = Path.of(System.getProperty("java.home"), "bin", "java").toString();

        List<String> cmd = new ArrayList<>();
        cmd.add(javaExe);
        cmd.add("-XX:+UseSerialGC");
        cmd.add("-XX:-UsePerfData");
        if (staticUndoLog) {
            cmd.add("-Drewind.staticUndoLog=true");
        }
        if (teardownJoinMs >= 0L) {
            cmd.add("-Drewind.teardownJoinMs=" + teardownJoinMs);
        }
        cmd.add("-javaagent:" + agentJar.toAbsolutePath());
        cmd.add("-cp");
        cmd.add(cp);
        cmd.add("dev.rewind.agent.RewindRunner");
        cmd.add("--server");

        ProcessBuilder pb = new ProcessBuilder(cmd);
        pb.redirectError(stderrLog.toFile());
        pb.environment().put("REWIND_HOME", tempDir.resolve("warm-home").toAbsolutePath().toString());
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
        Path jarPath = tempDir.resolve("rewind-agent-waveh.jar");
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
