package dev.rewind;

import dev.rewind.agent.BytecodeCache;
import dev.rewind.agent.ClassSummaryIndex;
import dev.rewind.agent.FieldMetaCache;
import dev.rewind.agent.RewindAgent;
import dev.rewind.agent.RewindClassTransformer;
import dev.rewind.agent.RewindRunner;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindScheduler.SessionResult;
import dev.rewind.rt.RewindStaticUndoLog;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;
import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.tree.AbstractInsnNode;
import org.objectweb.asm.tree.ClassNode;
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
import java.io.PrintStream;
import java.lang.ref.WeakReference;
import java.lang.reflect.Field;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.net.URI;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Collections;
import java.util.HashMap;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.jar.Attributes;
import java.util.jar.JarEntry;
import java.util.jar.JarOutputStream;
import java.util.jar.Manifest;
import java.util.stream.Stream;

import static org.junit.jupiter.api.Assertions.*;
import static org.objectweb.asm.Opcodes.*;

@Timeout(60)
public class WaveGJvmAgentWarmTest {

    /** Parent-loaded ThreadLocal accessed across warm runs to test JVM-05 runner-thread isolation. */
    public static final ThreadLocal<Object> PARENT_SHARED_TL = new ThreadLocal<>();
    public static volatile WeakReference<ClassLoader> LAST_CAPTURED_LOADER_REF = null;

    private static final String[] PROPS = {
            "rewind.bytecodeCacheDir", "rewind.bytecodeCache", "rewind.jarCacheDir",
            "rewind.granularity", "rewind.staleReads", "rewind.lineSteps", "rewind.staticUndoLog",
            "rewind.classSummaryFile", "rewind.targetBciSet", "rewind.warmSessionJoinTimeoutMs"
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

    @BeforeEach
    void savePropsAndReset() {
        for (String p : PROPS) {
            savedProps.put(p, System.getProperty(p));
            System.clearProperty(p);
        }
        resetState();
    }

    @AfterEach
    void restorePropsAndReset() {
        PARENT_SHARED_TL.remove();
        LAST_CAPTURED_LOADER_REF = null;
        for (String p : PROPS) {
            String prev = savedProps.get(p);
            if (prev == null) {
                System.clearProperty(p);
            } else {
                System.setProperty(p, prev);
            }
        }
        resetState();
    }

    private static void resetState() {
        RewindStaticUndoLog.resetForTest();
        RewindHooks.resetInvalidatedFieldsForTest();
        ClassSummaryIndex.resetCacheForTest();
        BytecodeCache.resetForTests();
    }

    // -------------------------------------------------------------------------
    // 1. JVM-02: ping/pong per-handshake requestId nonce correlation
    // -------------------------------------------------------------------------

    @Test
    void warmWorkerPongEchoesPerHandshakeRequestIdNonce(@TempDir Path dir) throws Exception {
        Path classesDir = dir.resolve("classes-jvm02");
        String targetSrc = ""
                + "package waveg;\n"
                + "public class PingOkTarget {\n"
                + "    public static void main(String[] args) {}\n"
                + "}\n";
        compileSources(classesDir, Map.of("waveg/PingOkTarget.java", targetSrc));

        Process proc = startWarmServer(dir, classesDir, false, dir.resolve("jvm02-stderr.log"));
        try (BufferedWriter stdin = new BufferedWriter(new OutputStreamWriter(proc.getOutputStream(), StandardCharsets.UTF_8));
             BufferedReader stdout = new BufferedReader(new InputStreamReader(proc.getInputStream(), StandardCharsets.UTF_8))) {

            stdin.write("{\"op\":\"ping\",\"requestId\":\"nonce-handshake-1\"}\n");
            stdin.flush();
            Map<String, Object> pong1 = RewindRunner.parseJsonObject(assertNotNullLine(stdout.readLine(), "pong1"));
            assertEquals("pong", pong1.get("op"));
            assertEquals(Boolean.TRUE, pong1.get("ok"));
            assertEquals(2L, ((Number) pong1.get("agentProtocolVersion")).longValue());
            assertEquals(Boolean.TRUE, pong1.get("supportsRequestId"));
            assertEquals("nonce-handshake-1", pong1.get("requestId"));

            stdin.write("{\"op\":\"ping\",\"requestId\":\"nonce-handshake-2\"}\n");
            stdin.flush();
            Map<String, Object> pong2 = RewindRunner.parseJsonObject(assertNotNullLine(stdout.readLine(), "pong2"));
            assertEquals("pong", pong2.get("op"));
            assertEquals(Boolean.TRUE, pong2.get("ok"));
            assertEquals("nonce-handshake-2", pong2.get("requestId"));

            stdin.write("{\"op\":\"ping\"}\n");
            stdin.flush();
            Map<String, Object> pong3 = RewindRunner.parseJsonObject(assertNotNullLine(stdout.readLine(), "pong3"));
            assertEquals("pong", pong3.get("op"));
            assertEquals(Boolean.TRUE, pong3.get("ok"));
            assertEquals(Boolean.TRUE, pong3.get("supportsRequestId"));
            assertFalse(pong3.containsKey("requestId"), "ping without requestId should not fabricate one: " + pong3);

            stdin.write("{\"op\":\"shutdown\"}\n");
            stdin.flush();
            Map<String, Object> shut = RewindRunner.parseJsonObject(assertNotNullLine(stdout.readLine(), "shutdown"));
            assertEquals("shutdown", shut.get("op"));
            assertEquals(Boolean.TRUE, shut.get("ok"));
        }
        assertTrue(proc.waitFor(15, TimeUnit.SECONDS), "Warm worker did not exit cleanly");
        assertEquals(0, proc.exitValue());
    }

    // -------------------------------------------------------------------------
    // 2. JVM-05: Disposable runner thread isolates name/UEH/ThreadLocals & bounded join retires
    // -------------------------------------------------------------------------

    @Test
    void warmSessionRunsOnDisposableThreadAndIsolatesNameUehAndThreadLocals(@TempDir Path dir) throws Exception {
        Path classesDir = dir.resolve("classes-jvm05");
        String targetSrc = ""
                + "package waveg;\n"
                + "import dev.rewind.WaveGJvmAgentWarmTest;\n"
                + "public class DisposableThreadTarget {\n"
                + "    public static final class RunScopedPayload {\n"
                + "        final String tag = \"run1\";\n"
                + "    }\n"
                + "    public static void main(String[] args) {\n"
                + "        Thread cur = Thread.currentThread();\n"
                + "        if (!\"main\".equals(cur.getName())) {\n"
                + "            throw new AssertionError(\"Expected runner thread name 'main', got: \" + cur.getName());\n"
                + "        }\n"
                + "        if (cur.getUncaughtExceptionHandler() != cur.getThreadGroup()) {\n"
                + "            throw new AssertionError(\"Expected clean per-thread UEH (ThreadGroup fallback), got: \" + cur.getUncaughtExceptionHandler());\n"
                + "        }\n"
                + "        if (WaveGJvmAgentWarmTest.PARENT_SHARED_TL.get() != null) {\n"
                + "            throw new AssertionError(\"Expected clean ThreadLocal, got: \" + WaveGJvmAgentWarmTest.PARENT_SHARED_TL.get());\n"
                + "        }\n"
                + "        cur.setName(\"leaked-runner-thread\");\n"
                + "        cur.setUncaughtExceptionHandler((t, e) -> {});\n"
                + "        // Leak a child-loader object into parent-loaded ThreadLocal without calling remove().\n"
                + "        WaveGJvmAgentWarmTest.PARENT_SHARED_TL.set(new RunScopedPayload());\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Map.of("waveg/DisposableThreadTarget.java", targetSrc));

        Process proc = startWarmServer(dir, classesDir, false, dir.resolve("jvm05-stderr.log"));
        try (BufferedWriter stdin = new BufferedWriter(new OutputStreamWriter(proc.getOutputStream(), StandardCharsets.UTF_8));
             BufferedReader stdout = new BufferedReader(new InputStreamReader(proc.getInputStream(), StandardCharsets.UTF_8))) {

            stdin.write("{\"op\":\"ping\",\"requestId\":\"jvm05-ping\"}\n");
            stdin.flush();
            assertNotNullLine(stdout.readLine(), "pong");

            for (int i = 1; i <= 2; i++) {
                Path runDir = dir.resolve("jvm05-run-" + i);
                Files.createDirectories(runDir);
                String req = buildRunRequest(
                        "jvm05-req-" + i,
                        "jvm05-" + i,
                        runDir,
                        i,
                        "waveg.DisposableThreadTarget",
                        "main");
                stdin.write(req + "\n");
                stdin.flush();

                Map<String, Object> reply = RewindRunner.parseJsonObject(
                        assertNotNullLine(stdout.readLine(), "run " + i + " reply"));
                assertEquals("jvm05-req-" + i, reply.get("requestId"));
                assertEquals(Boolean.TRUE, reply.get("reusable"), "Clean session must remain reusable: " + reply);
                @SuppressWarnings("unchecked")
                Map<String, Object> inner = (Map<String, Object>) reply.get("result");
                assertEquals("pass", inner.get("status"), "Run " + i + " failed: " + reply);
            }

            stdin.write("{\"op\":\"shutdown\"}\n");
            stdin.flush();
            stdout.readLine();
        }
        assertTrue(proc.waitFor(15, TimeUnit.SECONDS), "Warm worker did not exit cleanly");
        assertEquals(0, proc.exitValue());
    }

    @Test
    void warmSessionRetiresWorkerAndDoesNotPinClassLoaderWhenThreadSurvives(@TempDir Path dir) throws Exception {
        // Part A: in-process warm run with a child-loaded payload stored in a parent ThreadLocal verifies
        // the RPC thread keeps its name/UEH/ThreadLocal clean and does NOT pin the child ClassLoader.
        Thread rpcThread = Thread.currentThread();
        String origRpcName = rpcThread.getName();
        Thread.UncaughtExceptionHandler origRpcUeh = rpcThread.getUncaughtExceptionHandler();

        Path loaderClassesDir = dir.resolve("classes-jvm05-gc");
        String gcTargetSrc = ""
                + "package waveg;\n"
                + "import dev.rewind.WaveGJvmAgentWarmTest;\n"
                + "import java.lang.ref.WeakReference;\n"
                + "public class ChildLoaderLeakTarget {\n"
                + "    public static void main(String[] args) {\n"
                + "        Thread.currentThread().setName(\"mutated-in-session\");\n"
                + "        Thread.currentThread().setUncaughtExceptionHandler((t, e) -> {});\n"
                + "        ChildLoaderLeakTarget payload = new ChildLoaderLeakTarget();\n"
                + "        WaveGJvmAgentWarmTest.PARENT_SHARED_TL.set(payload);\n"
                + "        WaveGJvmAgentWarmTest.LAST_CAPTURED_LOADER_REF = "
                + "new WeakReference<>(ChildLoaderLeakTarget.class.getClassLoader());\n"
                + "    }\n"
                + "}\n";
        compileSources(loaderClassesDir, Map.of("waveg/ChildLoaderLeakTarget.java", gcTargetSrc));

        Method executeWarmRun = findExecuteWarmRunMethod();
        Object cliTrackC = createTrackCDefaults();

        String prevCp = System.getProperty("java.class.path");
        Path gcRunDir = dir.resolve("jvm05-gc-session");
        Files.createDirectories(gcRunDir);
        try {
            System.setProperty("java.class.path",
                    loaderClassesDir.toAbsolutePath() + File.pathSeparator + prevCp);
            ByteArrayOutputStream rpcOutBytes1 = new ByteArrayOutputStream();
            PrintStream rpcOut1 = new PrintStream(rpcOutBytes1, true, StandardCharsets.UTF_8);
            PrintStream rpcErr1 = new PrintStream(new ByteArrayOutputStream(), true, StandardCharsets.UTF_8);

            Map<String, Object> req1 = buildInProcessReq(gcRunDir, "jvm05-gc", "waveg.ChildLoaderLeakTarget");
            executeWarmRun.invoke(null, req1, new ByteArrayInputStream(new byte[0]), rpcOut1, rpcErr1, cliTrackC);

            assertEquals(origRpcName, rpcThread.getName(), "RPC thread name must remain unchanged");
            assertSame(origRpcUeh, rpcThread.getUncaughtExceptionHandler(), "RPC thread UEH must remain unchanged");
            assertNull(PARENT_SHARED_TL.get(), "RPC thread must never retain session ThreadLocal mutations");
            WeakReference<ClassLoader> clRef = LAST_CAPTURED_LOADER_REF;
            assertNotNull(clRef);
            for (int i = 0; i < 30 && clRef.get() != null; i++) {
                System.gc();
                byte[] junk = new byte[128 * 1024];
                if (junk.length == 0) break;
                Thread.sleep(20);
            }
            assertNull(clRef.get(),
                    "Child ClassLoader stored in parent ThreadLocal must become collectible after disposable session thread exits");
        } finally {
            restoreProp("java.class.path", prevCp);
        }

        // Part B: simulate a disposable session thread that refuses to exit after bodyFinished.
        Path hookRunDir = dir.resolve("jvm05-hung-session");
        Files.createDirectories(hookRunDir);
        System.setProperty("rewind.warmSessionJoinTimeoutMs", "60");

        CountDownLatch blocker = new CountDownLatch(1);
        Field hookField = RewindRunner.class.getDeclaredField("warmSessionPostBodyTestHook");
        hookField.setAccessible(true);
        Object prevHook = hookField.get(null);

        ByteArrayOutputStream rpcOutBytes = new ByteArrayOutputStream();
        PrintStream rpcOut = new PrintStream(rpcOutBytes, true, StandardCharsets.UTF_8);
        PrintStream rpcErr = new PrintStream(new ByteArrayOutputStream(), true, StandardCharsets.UTF_8);
        InputStream rpcIn = new ByteArrayInputStream(new byte[0]);

        try {
            hookField.set(null, (Runnable) () -> {
                long endNs = System.nanoTime() + TimeUnit.SECONDS.toNanos(10);
                while (blocker.getCount() > 0 && System.nanoTime() < endNs) {
                    try {
                        blocker.await(200, TimeUnit.MILLISECONDS);
                    } catch (InterruptedException ignored) {
                        // Simulate a stubborn thread that ignores interruption during bounded teardown join.
                    }
                }
            });

            Map<String, Object> req = buildInProcessReq(hookRunDir, "jvm05-hung-req", NoopMainTarget.class.getName());

            long startNs = System.nanoTime();
            executeWarmRun.invoke(null, req, rpcIn, rpcOut, rpcErr, cliTrackC);
            long elapsedMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - startNs);

            assertTrue(elapsedMs < 3_000L,
                    "Bounded session-thread join must return quickly instead of blocking 10s, took " + elapsedMs + "ms");
            assertEquals(origRpcName, rpcThread.getName(), "RPC thread name must remain unchanged");
            assertSame(origRpcUeh, rpcThread.getUncaughtExceptionHandler(), "RPC thread UEH must remain unchanged");
            assertNull(PARENT_SHARED_TL.get(), "RPC thread must never inherit session ThreadLocal mutations");

            String outLine = rpcOutBytes.toString(StandardCharsets.UTF_8).trim();
            Map<String, Object> reply = RewindRunner.parseJsonObject(outLine);
            assertEquals("result", reply.get("op"));
            assertEquals(Boolean.TRUE, reply.get("ok"));
            assertEquals("jvm05-hung-req", reply.get("requestId"));
            assertEquals(Boolean.FALSE, reply.get("reusable"), "Hung session thread must retire warm worker: " + reply);
            String retireReason = (String) reply.get("retireReason");
            assertNotNull(retireReason);
            assertTrue(retireReason.startsWith("session_thread_survived:"),
                    "Expected session_thread_survived retireReason, got: " + retireReason);
            @SuppressWarnings("unchecked")
            Map<String, Object> inner = (Map<String, Object>) reply.get("result");
            assertEquals("pass", inner.get("status"));

            // Also confirm warmRetireReason 4-arg precedence preserves sessionThreadReason when sessionResult is clean.
            SessionResult cleanPass = new SessionResult();
            Method retireMethod = RewindRunner.class.getDeclaredMethod(
                    "warmRetireReason", SessionResult.class, String.class, String.class, String.class);
            retireMethod.setAccessible(true);
            assertEquals("session_thread_survived: main",
                    retireMethod.invoke(null, cleanPass, null, null, "session_thread_survived: main"));
        } finally {
            blocker.countDown();
            hookField.set(null, prevHook);
        }
    }

    private static Map<String, Object> buildInProcessReq(Path runDir, String requestId, String target) {
        Map<String, Object> configMap = new LinkedHashMap<>();
        configMap.put("runId", requestId);
        configMap.put("runDir", runDir.toAbsolutePath().toString());
        configMap.put("mode", "run");
        configMap.put("strategy", "pct");
        configMap.put("seed", 1L);
        configMap.put("depth", 3L);
        configMap.put("maxSteps", 5000L);
        configMap.put("target", target);
        configMap.put("targetKind", "main");

        Map<String, Object> req = new LinkedHashMap<>();
        req.put("op", "run");
        req.put("requestId", requestId);
        req.put("config", configMap);
        req.put("env", Collections.emptyMap());
        return req;
    }

    public static final class NoopMainTarget {
        public static void main(String[] args) {
            Thread.currentThread().setName("mutated-in-session");
            Thread.currentThread().setUncaughtExceptionHandler((t, e) -> {});
            PARENT_SHARED_TL.set("session-scoped-value");
        }
    }

    // -------------------------------------------------------------------------
    // 3. JVM-06: <clinit> exceptional exit calls exitClinitExceptionally & avoids NoClassDefFoundError
    // -------------------------------------------------------------------------

    @Test
    void clinitFailureCallsExitClinitExceptionallyAndNextWarmRunUsesFreshLoaderWithoutNoClassDefFoundError(
            @TempDir Path dir) throws Exception {
        // Part A: Bytecode verification of catch handler + ACTIVE_CLINITS cleanup + one-shot retirement
        String badName = "waveg/BadClinitAsm";
        ClassWriter badCw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        badCw.visit(V1_8, ACC_PUBLIC, badName, null, "java/lang/Object", null);
        MethodVisitor cl = badCw.visitMethod(ACC_STATIC, "<clinit>", "()V", null, null);
        cl.visitCode();
        cl.visitTypeInsn(NEW, "java/lang/IllegalStateException");
        cl.visitInsn(DUP);
        cl.visitLdcInsn("clinit-kaboom");
        cl.visitMethodInsn(INVOKESPECIAL, "java/lang/IllegalStateException", "<init>", "(Ljava/lang/String;)V", false);
        cl.visitInsn(ATHROW);
        cl.visitMaxs(0, 0);
        cl.visitEnd();
        badCw.visitEnd();

        byte[] transformed = transform(badName, badCw.toByteArray(), "full", true);
        assertNotNull(transformed);
        ClassNode node = new ClassNode();
        new ClassReader(transformed).accept(node, 0);
        MethodNode clinitMethod = findMethod(node, "<clinit>");
        assertNotNull(clinitMethod);
        assertEquals(1, countMethodCalls(clinitMethod, "dev/rewind/rt/RewindStaticUndoLog", "enterClinit"));
        assertEquals(1, countMethodCalls(clinitMethod, "dev/rewind/rt/RewindStaticUndoLog", "exitClinitExceptionally"));

        ByteArrayClassLoader loader = new ByteArrayClassLoader(WaveGJvmAgentWarmTest.class.getClassLoader());
        Class<?> badCls = loader.define(badName.replace('/', '.'), transformed);
        RewindStaticUndoLog.beginEpoch();
        assertThrows(ExceptionInInitializerError.class, () -> Class.forName(badCls.getName(), true, loader));
        assertFalse(RewindStaticUndoLog.rollbackEpoch(), "Exceptional <clinit> must refuse loader reuse");
        assertEquals("clinit_failed:" + badCls.getName(), RewindStaticUndoLog.getRetireReason());

        // Part B: Warm --server subprocess with staticUndoLog=true retires poisoned loader so subsequent warm run
        // never sees NoClassDefFoundError (even on the exact same class name) and recovers cleanly.
        Path flagFile = dir.resolve("clinit-should-fail.flag");
        Files.writeString(flagFile, "fail", StandardCharsets.UTF_8);
        Path classesDir = dir.resolve("classes-jvm06");
        String targetSrc = ""
                + "package waveg;\n"
                + "import java.nio.file.Files;\n"
                + "import java.nio.file.Paths;\n"
                + "public class FlakyClinitTarget {\n"
                + "    public static final int VALUE;\n"
                + "    static {\n"
                + "        if (Files.exists(Paths.get(\"" + escapeJava(flagFile.toAbsolutePath().toString()) + "\"))) {\n"
                + "            throw new IllegalStateException(\"intentional clinit failure\");\n"
                + "        }\n"
                + "        VALUE = 42;\n"
                + "    }\n"
                + "    public static void main(String[] args) {\n"
                + "        if (VALUE != 42) {\n"
                + "            throw new AssertionError(\"Unexpected VALUE=\" + VALUE);\n"
                + "        }\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Map.of("waveg/FlakyClinitTarget.java", targetSrc));

        Path stderrLog = dir.resolve("jvm06-stderr.log");
        Process proc = startWarmServer(dir, classesDir, true, stderrLog);
        try (BufferedWriter stdin = new BufferedWriter(new OutputStreamWriter(proc.getOutputStream(), StandardCharsets.UTF_8));
             BufferedReader stdout = new BufferedReader(new InputStreamReader(proc.getInputStream(), StandardCharsets.UTF_8))) {

            stdin.write("{\"op\":\"ping\",\"requestId\":\"jvm06-ping\"}\n");
            stdin.flush();
            assertNotNullLine(stdout.readLine(), "pong");

            // Run 1: <clinit> throws -> must emit clinit_failed retirement notice and close poisoned sharedUndoLoader
            // (while keeping the warm worker process reusable with a fresh loader generation on the next run).
            Path run1Dir = dir.resolve("jvm06-run-1");
            Files.createDirectories(run1Dir);
            stdin.write(buildRunRequest("jvm06-req-1", "jvm06-1", run1Dir, 1, "waveg.FlakyClinitTarget", "main") + "\n");
            stdin.flush();
            Map<String, Object> reply1 = RewindRunner.parseJsonObject(assertNotNullLine(stdout.readLine(), "run1"));
            assertEquals("jvm06-req-1", reply1.get("requestId"));
            assertEquals(Boolean.TRUE, reply1.get("reusable"),
                    "Shared loader retirement stays isolated inside warm worker process: " + reply1);
            assertTrue(reply1.toString().contains("ExceptionInInitializerError"),
                    "First failure should report ExceptionInInitializerError: " + reply1);

            // Run 2 (still failing): if the poisoned loader had been reused, this would throw NoClassDefFoundError;
            // instead, RewindRunner cleared sharedUndoLoader so it loads afresh and gets ExceptionInInitializerError again.
            Path run2Dir = dir.resolve("jvm06-run-2");
            Files.createDirectories(run2Dir);
            stdin.write(buildRunRequest("jvm06-req-2", "jvm06-2", run2Dir, 2, "waveg.FlakyClinitTarget", "main") + "\n");
            stdin.flush();
            Map<String, Object> reply2 = RewindRunner.parseJsonObject(assertNotNullLine(stdout.readLine(), "run2"));
            assertFalse(reply2.toString().contains("NoClassDefFoundError"),
                    "Must never see NoClassDefFoundError after <clinit> loader retirement: " + reply2);
            assertTrue(reply2.toString().contains("ExceptionInInitializerError"),
                    "Fresh loader should re-execute <clinit> and observe ExceptionInInitializerError: " + reply2);

            // Run 3 (recovery condition met): class initializes cleanly in fresh loader and passes!
            Files.deleteIfExists(flagFile);
            Path run3Dir = dir.resolve("jvm06-run-3");
            Files.createDirectories(run3Dir);
            stdin.write(buildRunRequest("jvm06-req-3", "jvm06-3", run3Dir, 3, "waveg.FlakyClinitTarget", "main") + "\n");
            stdin.flush();
            Map<String, Object> reply3 = RewindRunner.parseJsonObject(assertNotNullLine(stdout.readLine(), "run3"));
            assertEquals(Boolean.TRUE, reply3.get("reusable"), "Clean recovery run should be reusable: " + reply3);
            @SuppressWarnings("unchecked")
            Map<String, Object> inner3 = (Map<String, Object>) reply3.get("result");
            assertEquals("pass", inner3.get("status"), "Run 3 should pass without NoClassDefFoundError: " + reply3);

            stdin.write("{\"op\":\"shutdown\"}\n");
            stdin.flush();
            stdout.readLine();
        }
        assertTrue(proc.waitFor(15, TimeUnit.SECONDS), "Warm worker did not exit cleanly");
        assertEquals(0, proc.exitValue());
        String stderrText = Files.readString(stderrLog, StandardCharsets.UTF_8);
        assertTrue(stderrText.contains("shared loader retired: clinit_failed:waveg.FlakyClinitTarget"),
                "Expected clinit_failed shared loader retirement log in stderr:\n" + stderrText);
    }

    // -------------------------------------------------------------------------
    // 4. JVM-07: Foreign-owner PUTSTATIC inside <clinit> is barried and rolled back cleanly
    // -------------------------------------------------------------------------

    @Test
    void foreignPutStaticInsideClinitIsBarriedAndRolledBackCleanly() throws Exception {
        String bName = "waveg/ForeignStateB";
        String aName = "waveg/ClinitMutatorA";
        String cName = "waveg/LazyForeignC";
        String a2Name = "waveg/ClinitMutatorA2";

        byte[] rawB = intHolderWithDefaultBytes(bName, "x", 10);
        byte[] rawA = crossClassClinitWriterBytes(aName, "a", 123, bName, "x", 42);
        byte[] rawC = intHolderWithDefaultBytes(cName, "c", 77);
        byte[] rawA2 = crossClassClinitWriterBytes(a2Name, "a2", 321, cName, "c", 99);

        byte[] transB = transform(bName, rawB, "full", true);
        byte[] transA = transform(aName, rawA, "full", true);
        byte[] transC = transform(cName, rawC, "full", true);
        byte[] transA2 = transform(a2Name, rawA2, "full", true);
        assertNotNull(transB);
        assertNotNull(transA);
        assertNotNull(transC);
        assertNotNull(transA2);

        // Bytecode check: A.<clinit> suppresses barrier on own A.a, emits barrier on foreign B.x
        ClassNode nodeA = new ClassNode();
        new ClassReader(transA).accept(nodeA, 0);
        MethodNode clinitA = findMethod(nodeA, "<clinit>");
        assertNotNull(clinitA);
        assertEquals(1, countMethodCalls(clinitA, "dev/rewind/rt/RewindStaticUndoLog", "onBeforePutStatic"),
                "A.<clinit> must emit 1 onBeforePutStatic barrier for foreign B.x and 0 for own A.a");

        ByteArrayClassLoader loader = new ByteArrayClassLoader(WaveGJvmAgentWarmTest.class.getClassLoader());
        Class<?> clsB = loader.define(bName.replace('/', '.'), transB);
        Class<?> clsA = loader.define(aName.replace('/', '.'), transA);
        Class<?> clsC = loader.define(cName.replace('/', '.'), transC);
        Class<?> clsA2 = loader.define(a2Name.replace('/', '.'), transA2);

        // Scenario 1: B already initialized with x=10 before Epoch 1; A.<clinit> writes A.a=123 and B.x=42.
        assertEquals(10, clsB.getField("x").getInt(null));
        RewindStaticUndoLog.beginEpoch();
        Class.forName(clsA.getName(), true, loader);
        assertEquals(123, clsA.getField("a").getInt(null));
        assertEquals(42, clsB.getField("x").getInt(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch(), "Cross-class <clinit> write must retire shared loader");
        assertNotNull(RewindStaticUndoLog.getRetireReason());
        assertTrue(RewindStaticUndoLog.getRetireReason().contains("clinit_foreign_write:"),
                "Expected clinit_foreign_write retire reason, got: " + RewindStaticUndoLog.getRetireReason());
        assertEquals(10, clsB.getField("x").getInt(null), "Foreign B.x written in A.<clinit> must roll back to 10");
        assertEquals(123, clsA.getField("a").getInt(null), "A's own <clinit> field A.a=123 must survive rollback");

        // Scenario 2: C is NOT initialized yet; A2.<clinit> triggers C.<clinit> (c=77) then writes C.c=99.
        RewindStaticUndoLog.beginEpoch();
        Class.forName(clsA2.getName(), true, loader);
        assertEquals(321, clsA2.getField("a2").getInt(null));
        assertEquals(99, clsC.getField("c").getInt(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch(), "Cross-class <clinit> write must retire shared loader");
        assertEquals(77, clsC.getField("c").getInt(null),
                "Foreign LazyForeignC.c must restore to C's <clinit> initial value 77 (not 0 or 99)");
        assertEquals(321, clsA2.getField("a2").getInt(null));

        // Scenario 3: Foreign target's <clinit> fails when initialized via barrier inside A3.<clinit>
        String badCName = "waveg/BadForeignD";
        String a3Name = "waveg/ClinitMutatorA3";
        ClassWriter badDCw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        badDCw.visit(V1_8, ACC_PUBLIC, badCName, null, "java/lang/Object", null);
        badDCw.visitField(ACC_PUBLIC | ACC_STATIC, "d", "I", null, null).visitEnd();
        MethodVisitor dClinit = badDCw.visitMethod(ACC_STATIC, "<clinit>", "()V", null, null);
        dClinit.visitCode();
        dClinit.visitTypeInsn(NEW, "java/lang/IllegalStateException");
        dClinit.visitInsn(DUP);
        dClinit.visitLdcInsn("foreign-clinit-fail");
        dClinit.visitMethodInsn(INVOKESPECIAL, "java/lang/IllegalStateException", "<init>", "(Ljava/lang/String;)V", false);
        dClinit.visitInsn(ATHROW);
        dClinit.visitMaxs(0, 0);
        dClinit.visitEnd();
        badDCw.visitEnd();

        byte[] transBadD = transform(badCName, badDCw.toByteArray(), "full", true);
        byte[] transA3 = transform(a3Name, crossClassClinitWriterBytes(a3Name, "a3", 1, badCName, "d", 5), "full", true);
        Class<?> clsBadD = loader.define(badCName.replace('/', '.'), transBadD);
        Class<?> clsA3 = loader.define(a3Name.replace('/', '.'), transA3);
        assertNotNull(clsBadD);

        RewindStaticUndoLog.beginEpoch();
        assertThrows(ExceptionInInitializerError.class, () -> Class.forName(clsA3.getName(), true, loader));
        assertFalse(RewindStaticUndoLog.rollbackEpoch());
        assertNotNull(RewindStaticUndoLog.getRetireReason());
        assertTrue(RewindStaticUndoLog.getRetireReason().startsWith("clinit_failed:"));
    }

    // -------------------------------------------------------------------------
    // 5. JVM-08: ACC_SYNTHETIC / verified enum $VALUES provenance vs user-declared fields
    // -------------------------------------------------------------------------

    @Test
    void userDeclaredSyntheticNamedFieldsAreInstrumentedAndNonEnumValuesArraysRetire(
            @TempDir Path dir) throws Exception {
        // Part A: User-declared static int val$count and static volatile int $VALUES (NO ACC_SYNTHETIC, NO ACC_FINAL)
        String spoofName = "waveg/UserSyntheticNames";
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        cw.visit(V1_8, ACC_PUBLIC, spoofName, null, "java/lang/Object", null);
        cw.visitField(ACC_PUBLIC | ACC_STATIC, "val$count", "I", null, null).visitEnd();
        cw.visitField(ACC_PUBLIC | ACC_STATIC | ACC_VOLATILE, "$VALUES", "I", null, null).visitEnd();
        cw.visitField(ACC_PUBLIC | ACC_STATIC, "$jacocoData", "Z", null, null).visitEnd();
        cw.visitField(ACC_PUBLIC | ACC_STATIC, "$SwitchMap$user", "I", null, null).visitEnd();

        MethodVisitor mutate = cw.visitMethod(ACC_PUBLIC | ACC_STATIC, "mutateAll", "()V", null, null);
        mutate.visitCode();
        mutate.visitIntInsn(BIPUSH, 7);
        mutate.visitFieldInsn(PUTSTATIC, spoofName, "val$count", "I");
        mutate.visitIntInsn(BIPUSH, 9);
        mutate.visitFieldInsn(PUTSTATIC, spoofName, "$VALUES", "I");
        mutate.visitInsn(ICONST_1);
        mutate.visitFieldInsn(PUTSTATIC, spoofName, "$jacocoData", "Z");
        mutate.visitIntInsn(BIPUSH, 11);
        mutate.visitFieldInsn(PUTSTATIC, spoofName, "$SwitchMap$user", "I");
        mutate.visitInsn(RETURN);
        mutate.visitMaxs(0, 0);
        mutate.visitEnd();

        // Method touching ONLY $VALUES to exercise pureCopyEligible guard
        MethodVisitor readValues = cw.visitMethod(ACC_PUBLIC | ACC_STATIC, "readValues", "()I", null, null);
        readValues.visitCode();
        readValues.visitFieldInsn(GETSTATIC, spoofName, "$VALUES", "I");
        readValues.visitInsn(IRETURN);
        readValues.visitMaxs(0, 0);
        readValues.visitEnd();
        cw.visitEnd();

        byte[] raw = cw.toByteArray();
        FieldMetaCache cache = new FieldMetaCache();
        FieldMetaCache.ClassFieldInfo meta = cache.registerClassFromBytes(getClass().getClassLoader(), spoofName, raw);
        assertTrue(meta.hasMutableStaticFields());
        assertFalse(cache.shouldSkipField(getClass().getClassLoader(), spoofName, "val$count"));
        assertFalse(cache.shouldSkipField(getClass().getClassLoader(), spoofName, "$VALUES"));
        assertFalse(cache.shouldSkipField(getClass().getClassLoader(), spoofName, "$jacocoData"));
        assertFalse(cache.shouldSkipField(getClass().getClassLoader(), spoofName, "$SwitchMap$user"));
        assertTrue(cache.isVolatileField(getClass().getClassLoader(), spoofName, "$VALUES"));

        byte[] fieldTrans = transform(spoofName, raw, "field", true);
        assertNotNull(fieldTrans);
        ClassNode fieldNode = new ClassNode();
        new ClassReader(fieldTrans).accept(fieldNode, 0);
        assertEquals(4, countMethodCalls(findMethod(fieldNode, "mutateAll"), "dev/rewind/rt/RewindHooks", "onFieldAccess"));
        assertEquals(4, countMethodCalls(findMethod(fieldNode, "mutateAll"), "dev/rewind/rt/RewindStaticUndoLog", "onBeforePutStatic"));
        assertEquals(1, countMethodCalls(findMethod(fieldNode, "readValues"), "dev/rewind/rt/RewindHooks", "onFieldAccess"));

        byte[] syncTrans = transform(spoofName, raw, "sync", false);
        assertNotNull(syncTrans);
        ClassNode syncNode = new ClassNode();
        new ClassReader(syncTrans).accept(syncNode, 0);
        assertEquals(1, countMethodCalls(findMethod(syncNode, "mutateAll"), "dev/rewind/rt/RewindHooks", "onFieldAccess"),
                "Only volatile $VALUES must be instrumented under sync granularity");
        assertEquals(1, countMethodCalls(findMethod(syncNode, "readValues"), "dev/rewind/rt/RewindHooks", "onFieldAccess"));

        ByteArrayClassLoader loader = new ByteArrayClassLoader(WaveGJvmAgentWarmTest.class.getClassLoader());
        Class<?> cls = loader.define(spoofName.replace('/', '.'), fieldTrans);
        RewindStaticUndoLog.beginEpoch();
        cls.getMethod("mutateAll").invoke(null);
        assertEquals(7, cls.getField("val$count").getInt(null));
        assertEquals(9, cls.getField("$VALUES").getInt(null));
        assertTrue(cls.getField("$jacocoData").getBoolean(null));
        assertEquals(11, cls.getField("$SwitchMap$user").getInt(null));
        assertTrue(RewindStaticUndoLog.rollbackEpoch());
        assertEquals(0, cls.getField("val$count").getInt(null));
        assertEquals(0, cls.getField("$VALUES").getInt(null));
        assertFalse(cls.getField("$jacocoData").getBoolean(null));
        assertEquals(0, cls.getField("$SwitchMap$user").getInt(null));

        // Part B: Non-enum class with static non-synthetic $VALUES array must NOT be exempted from retirement.
        RewindStaticUndoLog.resetForTest();
        String nonEnumArrName = "waveg/NonEnumValuesArray";
        ClassWriter arrCw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        arrCw.visit(V1_8, ACC_PUBLIC, nonEnumArrName, null, "java/lang/Object", null);
        arrCw.visitField(ACC_PUBLIC | ACC_STATIC | ACC_FINAL, "$VALUES", "[Lwaveg/NonEnumValuesArray;", null, null).visitEnd();
        arrCw.visitField(ACC_PUBLIC | ACC_STATIC, "OTHER", "[Ljava/lang/String;", null, null).visitEnd();
        arrCw.visitEnd();

        assertFalse(cache.registerClassFromBytes(getClass().getClassLoader(), nonEnumArrName, arrCw.toByteArray())
                .isEnum());
        transform(nonEnumArrName, arrCw.toByteArray(), "field", true);
        assertTrue(RewindStaticUndoLog.hasUnsafeClass(),
                "Non-enum non-synthetic $VALUES array must mark RewindStaticUndoLog unsafe");
        RewindStaticUndoLog.beginEpoch();
        assertFalse(RewindStaticUndoLog.rollbackEpoch(),
                "Non-enum non-synthetic $VALUES array must retire warm loader");

        // Also check 3-arg classifyStaticField against a real loaded non-enum class with static String[] $VALUES
        RewindStaticUndoLog.resetForTest();
        RewindStaticUndoLog.classifyStaticField(
                NonEnumLoadedValuesHolder.class.getName().replace('.', '/'),
                "$VALUES",
                "[Ljava/lang/String;");
        assertTrue(RewindStaticUndoLog.hasUnsafeClass(),
                "Loaded non-enum $VALUES String[] must not be exempted by name heuristic");

        // Part C: Verified enum provenance: javac-compiled enum skips $VALUES in FieldMetaCache,
        // and ACC_ENUM enum with $VALUES ([LEnum;) is exempted in RewindStaticUndoLog.
        Path enumDir = dir.resolve("enum-meta");
        compileSources(enumDir, Map.of("waveg/RealCompiledEnum.java",
                "package waveg;\npublic enum RealCompiledEnum { ONE, TWO; }\n"));
        byte[] realEnumBytes = Files.readAllBytes(enumDir.resolve("waveg/RealCompiledEnum.class"));
        FieldMetaCache.ClassFieldInfo enumMeta =
                cache.registerClassFromBytes(getClass().getClassLoader(), "waveg/RealCompiledEnum", realEnumBytes);
        assertTrue(enumMeta.isEnum());
        assertTrue(cache.shouldSkipField(getClass().getClassLoader(), "waveg/RealCompiledEnum", "$VALUES"));

        RewindStaticUndoLog.resetForTest();
        String asmEnumName = "waveg/VerifiedAsmEnum";
        ClassWriter enumCw = new ClassWriter(0);
        enumCw.visit(V1_8, ACC_PUBLIC | ACC_FINAL | ACC_SUPER | ACC_ENUM, asmEnumName, null, "java/lang/Enum", null);
        enumCw.visitField(ACC_PRIVATE | ACC_STATIC | ACC_FINAL, "$VALUES", "[Lwaveg/VerifiedAsmEnum;", null, null).visitEnd();
        enumCw.visitEnd();
        transform(asmEnumName, enumCw.toByteArray(), "field", true);
        assertFalse(RewindStaticUndoLog.hasUnsafeClass(),
                "Verified ACC_ENUM final [L<owner>; $VALUES must be exempted without marking unsafe");
    }

    public static final class NonEnumLoadedValuesHolder {
        public static String[] $VALUES = new String[]{"a", "b"};
    }

    // -------------------------------------------------------------------------
    // Helpers
    // -------------------------------------------------------------------------

    private static byte[] transform(String internalName, byte[] raw, String granularity, boolean staticUndo) {
        String oldUndo = System.setProperty("rewind.staticUndoLog", Boolean.toString(staticUndo));
        String oldGran = System.setProperty("rewind.granularity", granularity);
        String oldCache = System.setProperty("rewind.bytecodeCache", "false");
        try {
            return new RewindClassTransformer(Collections.emptySet(), "", "")
                    .transform(WaveGJvmAgentWarmTest.class.getClassLoader(), internalName, null, null, raw);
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

    private static MethodNode findMethod(ClassNode node, String name) {
        for (MethodNode m : node.methods) {
            if (name.equals(m.name)) {
                return m;
            }
        }
        return null;
    }

    private static int countMethodCalls(MethodNode m, String owner, String name) {
        int count = 0;
        for (AbstractInsnNode insn : m.instructions) {
            if (insn instanceof MethodInsnNode) {
                MethodInsnNode mi = (MethodInsnNode) insn;
                if (owner.equals(mi.owner) && name.equals(mi.name)) {
                    count++;
                }
            }
        }
        return count;
    }

    private static String assertNotNullLine(String line, String label) {
        assertNotNull(line, "Expected non-null RPC output line for " + label);
        return line;
    }

    private static Process startWarmServer(
            Path tempDir, Path classesDir, boolean staticUndoLog, Path stderrLog) throws Exception {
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

    private static Method findExecuteWarmRunMethod() {
        for (Method m : RewindRunner.class.getDeclaredMethods()) {
            if ("executeWarmRun".equals(m.getName())) {
                m.setAccessible(true);
                return m;
            }
        }
        throw new AssertionError("RewindRunner.executeWarmRun not found");
    }

    private static Object createTrackCDefaults() throws Exception {
        Class<?> cls = Class.forName("dev.rewind.agent.RewindRunner$TrackCCliDefaults");
        java.lang.reflect.Constructor<?> ctor = cls.getDeclaredConstructor();
        ctor.setAccessible(true);
        return ctor.newInstance();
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
        Path jarPath = tempDir.resolve("rewind-agent-waveg.jar");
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
        return escapeJava(s);
    }

    private static String escapeJava(String s) {
        return s.replace("\\", "\\\\").replace("\"", "\\\"");
    }
}
