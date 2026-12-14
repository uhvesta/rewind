package dev.rewind;

import dev.rewind.agent.BytecodeCache;
import dev.rewind.agent.ClassSummaryIndex;
import dev.rewind.agent.FieldMetaCache;
import dev.rewind.agent.RewindAgent;
import dev.rewind.agent.RewindClassTransformer;
import dev.rewind.agent.RewindRunner;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindStaticUndoLog;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;
import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.Handle;
import org.objectweb.asm.Label;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Type;
import org.objectweb.asm.tree.AbstractInsnNode;
import org.objectweb.asm.tree.ClassNode;
import org.objectweb.asm.tree.InvokeDynamicInsnNode;
import org.objectweb.asm.tree.MethodInsnNode;
import org.objectweb.asm.tree.MethodNode;

import javax.tools.JavaCompiler;
import javax.tools.JavaFileObject;
import javax.tools.StandardJavaFileManager;
import javax.tools.ToolProvider;
import java.io.BufferedReader;
import java.io.BufferedWriter;
import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.IOException;
import java.io.InputStream;
import java.io.InputStreamReader;
import java.io.OutputStreamWriter;
import java.lang.reflect.InvocationTargetException;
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
import java.util.concurrent.TimeUnit;
import java.util.jar.Attributes;
import java.util.jar.JarEntry;
import java.util.jar.JarOutputStream;
import java.util.jar.Manifest;
import java.util.stream.Stream;

import static org.junit.jupiter.api.Assertions.*;
import static org.objectweb.asm.Opcodes.*;

@Timeout(60)
class WaveFJvmAgentUndoTest {

    private static final String[] PROPS = {
            "rewind.bytecodeCacheDir", "rewind.bytecodeCache", "rewind.jarCacheDir",
            "rewind.granularity", "rewind.staleReads", "rewind.lineSteps", "rewind.staticUndoLog",
            "rewind.classSummaryFile", "rewind.targetBciSet"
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

    private static byte[] transform(String internalName, byte[] raw, String granularity, boolean staticUndo) {
        String oldUndo = System.setProperty("rewind.staticUndoLog", Boolean.toString(staticUndo));
        String oldGran = System.setProperty("rewind.granularity", granularity);
        String oldCache = System.setProperty("rewind.bytecodeCache", "false");
        try {
            return new RewindClassTransformer(Collections.emptySet(), "", "")
                    .transform(WaveFJvmAgentUndoTest.class.getClassLoader(), internalName, null, null, raw);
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

    // -------------------------------------------------------------------------
    // 1. JVM-01 & JVM-08: Warm worker requestId framing & System.in isolation
    // -------------------------------------------------------------------------

    @Test
    void warmWorkerNegotiatesRequestIdAndIsolatesSystemIn(@TempDir Path dir) throws Exception {
        Path classesDir = dir.resolve("warm-classes");
        String targetSrc = ""
                + "package wavef;\n"
                + "import java.io.IOException;\n"
                + "public class StdinAndSpoofTarget {\n"
                + "    public static int RUNS = 0;\n"
                + "    public static void main(String[] args) throws IOException {\n"
                + "        RUNS++;\n"
                + "        // JVM-08: System.in must be isolated EOF and closing it must not close RPC stdin\n"
                + "        int b = System.in.read();\n"
                + "        if (b != -1) {\n"
                + "            throw new AssertionError(\"Expected EOF (-1) from isolated System.in, got \" + b);\n"
                + "        }\n"
                + "        byte[] buf = new byte[16];\n"
                + "        if (System.in.read(buf, 0, buf.length) != -1) {\n"
                + "            throw new AssertionError(\"Expected -1 from byte[] read on isolated System.in\");\n"
                + "        }\n"
                + "        System.in.close();\n"
                + "        System.out.println(\"{\\\"op\\\":\\\"result\\\",\\\"ok\\\":true,\\\"requestId\\\":\\\"spoofed\\\"}\");\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Map.of("wavef/StdinAndSpoofTarget.java", targetSrc));

        Path agentJar = packageCurrentClassesAgentJar(dir);
        String cp = classesDir.toAbsolutePath() + File.pathSeparator + System.getProperty("java.class.path");
        String javaExe = Path.of(System.getProperty("java.home"), "bin", "java").toString();

        Path warmHome = dir.resolve("warm-home");
        Path run1Dir = dir.resolve("run-1");
        Path run2Dir = dir.resolve("run-2");
        Files.createDirectories(run1Dir);
        Files.createDirectories(run2Dir);

        ProcessBuilder pb = new ProcessBuilder(
                javaExe,
                "-XX:+UseSerialGC",
                "-XX:-UsePerfData",
                "-javaagent:" + agentJar.toAbsolutePath(),
                "-cp", cp,
                "dev.rewind.agent.RewindRunner",
                "--server"
        );
        pb.redirectError(dir.resolve("warm-stderr.log").toFile());
        pb.environment().put("REWIND_HOME", warmHome.toAbsolutePath().toString());
        Process proc = pb.start();

        try (BufferedWriter stdin = new BufferedWriter(new OutputStreamWriter(proc.getOutputStream(), StandardCharsets.UTF_8));
             BufferedReader stdout = new BufferedReader(new InputStreamReader(proc.getInputStream(), StandardCharsets.UTF_8))) {

            // 1) ping -> protocol v2 + supportsRequestId=true
            stdin.write("{\"op\":\"ping\"}\n");
            stdin.flush();
            String pongLine = stdout.readLine();
            assertNotNull(pongLine, "Expected pong line");
            Map<String, Object> pong = RewindRunner.parseJsonObject(pongLine);
            assertEquals("pong", pong.get("op"));
            assertEquals(Boolean.TRUE, pong.get("ok"));
            assertEquals(2L, ((Number) pong.get("agentProtocolVersion")).longValue());
            assertEquals(Boolean.TRUE, pong.get("supportsRequestId"));

            // 2) Pipeline two runs + ping immediately so System.in.read() would steal bytes if not isolated
            String run1Req = "{"
                    + "\"op\":\"run\","
                    + "\"requestId\":\"req-wavef-001\","
                    + "\"config\":{"
                    + "\"runId\":\"wf-1\","
                    + "\"runDir\":\"" + escapeJson(run1Dir.toAbsolutePath().toString()) + "\","
                    + "\"mode\":\"run\",\"strategy\":\"pct\",\"seed\":1,\"depth\":3,\"maxSteps\":5000,"
                    + "\"target\":\"wavef.StdinAndSpoofTarget\",\"targetKind\":\"main\""
                    + "},\"env\":{}}";
            String run2Req = "{"
                    + "\"op\":\"run\","
                    + "\"requestId\":\"req-wavef-002\","
                    + "\"config\":{"
                    + "\"runId\":\"wf-2\","
                    + "\"runDir\":\"" + escapeJson(run2Dir.toAbsolutePath().toString()) + "\","
                    + "\"mode\":\"run\",\"strategy\":\"pct\",\"seed\":2,\"depth\":3,\"maxSteps\":5000,"
                    + "\"target\":\"wavef.StdinAndSpoofTarget\",\"targetKind\":\"main\""
                    + "},\"env\":{}}";
            stdin.write(run1Req + "\n" + run2Req + "\n");
            stdin.flush();

            String res1Line = stdout.readLine();
            assertNotNull(res1Line, "Expected result 1");
            Map<String, Object> res1 = RewindRunner.parseJsonObject(res1Line);
            assertEquals("result", res1.get("op"));
            assertEquals(Boolean.TRUE, res1.get("ok"));
            assertEquals("req-wavef-001", res1.get("requestId"));
            @SuppressWarnings("unchecked")
            Map<String, Object> inner1 = (Map<String, Object>) res1.get("result");
            assertEquals("pass", inner1.get("status"), "Run 1 failed: " + res1Line);

            String res2Line = stdout.readLine();
            assertNotNull(res2Line, "Expected result 2 (RPC stdin must survive close() and read() in run 1)");
            Map<String, Object> res2 = RewindRunner.parseJsonObject(res2Line);
            assertEquals("result", res2.get("op"));
            assertEquals(Boolean.TRUE, res2.get("ok"));
            assertEquals("req-wavef-002", res2.get("requestId"));
            @SuppressWarnings("unchecked")
            Map<String, Object> inner2 = (Map<String, Object>) res2.get("result");
            assertEquals("pass", inner2.get("status"), "Run 2 failed: " + res2Line);

            // 3) Setup error during executeWarmRun must echo requestId on error frame and still restore System.in
            stdin.write("{\"op\":\"run\",\"requestId\":\"req-setup-err\",\"config\":{\"portRangeStart\":\"not_an_int\"}}\n");
            stdin.flush();
            String errLine = stdout.readLine();
            assertNotNull(errLine, "Expected error frame on setup failure");
            Map<String, Object> errFrame = RewindRunner.parseJsonObject(errLine);
            assertEquals(Boolean.FALSE, errFrame.get("ok"));
            assertEquals("req-setup-err", errFrame.get("requestId"));

            // 4) Unsupported op echoes requestId on error frame
            stdin.write("{\"op\":\"unknown_op\",\"requestId\":\"req-bad-op\"}\n");
            stdin.flush();
            String badOpLine = stdout.readLine();
            assertNotNull(badOpLine);
            Map<String, Object> badOpFrame = RewindRunner.parseJsonObject(badOpLine);
            assertEquals(Boolean.FALSE, badOpFrame.get("ok"));
            assertEquals("req-bad-op", badOpFrame.get("requestId"));

            // 5) Worker stays alive and responsive after setup error
            stdin.write("{\"op\":\"ping\"}\n");
            stdin.flush();
            Map<String, Object> pongAfterErr = RewindRunner.parseJsonObject(stdout.readLine());
            assertEquals("pong", pongAfterErr.get("op"));

            stdin.write("{\"op\":\"shutdown\"}\n");
            stdin.flush();
            Map<String, Object> shut = RewindRunner.parseJsonObject(stdout.readLine());
            assertEquals("shutdown", shut.get("op"));
            assertEquals(Boolean.TRUE, shut.get("ok"));
        }
        assertTrue(proc.waitFor(15, TimeUnit.SECONDS), "Warm worker did not exit cleanly");
        assertEquals(0, proc.exitValue());
    }

    // -------------------------------------------------------------------------
    // 2. JVM-04: <clinit> helper-method PUTSTATIC exclusion via enterClinit/exitClinit
    // -------------------------------------------------------------------------

    @Test
    void clinitActiveDepthMapSkipsHelperPutStaticAndRestoresOnException() throws Exception {
        // Direct depth-map semantics
        String ownerA = "wavef/DepthTargetA";
        int slotA = RewindStaticUndoLog.registerStaticField(ownerA, "val", "I");
        RewindStaticUndoLog.beginEpoch();
        RewindStaticUndoLog.enterClinit(DepthTargetA.class);
        RewindStaticUndoLog.enterClinit(DepthTargetA.class); // nested
        DepthTargetA.val = 11;
        RewindStaticUndoLog.onBeforePutStatic(DepthTargetA.class, slotA);
        DepthTargetA.val = 22;
        RewindStaticUndoLog.exitClinit(DepthTargetA.class);
        // Depth is still 1, must still skip
        RewindStaticUndoLog.onBeforePutStatic(DepthTargetA.class, slotA);
        DepthTargetA.val = 42;
        RewindStaticUndoLog.exitClinit(DepthTargetA.class);

        // Now outside <clinit>: pre-mutation value is 42, post-mutation is 99
        RewindStaticUndoLog.onBeforePutStatic(DepthTargetA.class, slotA);
        DepthTargetA.val = 99;
        assertEquals(1, RewindStaticUndoLog.getDirtyCount());
        assertTrue(RewindStaticUndoLog.rollbackEpoch(), "retireReason=" + RewindStaticUndoLog.getRetireReason());
        assertEquals(42, DepthTargetA.val, "Rollback must restore post-clinit value (42), not pre-clinit 0");

        // Reset static for test hygiene
        DepthTargetA.val = 0;
    }

    public static final class DepthTargetA {
        public static int val = 0;
    }

    @Test
    void transformedClinitHelperWritesSurviveFirstEpochRollbackAndExceptionCleansUp() throws Exception {
        String okName = "wavef/ClinitHelperTarget";
        byte[] okTransformed = transform(okName, clinitHelperClassBytes(okName, false), "full", true);
        assertNotNull(okTransformed);

        // Verify bytecode contains enterClinit + exitClinit + try/catch handler on <clinit>
        ClassNode okNode = new ClassNode();
        new ClassReader(okTransformed).accept(okNode, 0);
        MethodNode okClinit = findMethod(okNode, "<clinit>");
        assertNotNull(okClinit);
        assertTrue(countMethodCalls(okClinit, "dev/rewind/rt/RewindStaticUndoLog", "enterClinit") == 1);
        assertTrue(countMethodCalls(okClinit, "dev/rewind/rt/RewindStaticUndoLog", "exitClinit") >= 1,
                "Expected exitClinit on normal exit path");
        assertTrue(countMethodCalls(okClinit, "dev/rewind/rt/RewindStaticUndoLog", "exitClinitExceptionally") >= 1,
                "Expected exitClinitExceptionally on exceptional exit path");
        assertFalse(okClinit.tryCatchBlocks.isEmpty(), "Expected try/finally catch-all on <clinit>");

        // Also test exceptional <clinit> cleans up ACTIVE_CLINITS via finally
        String badName = "wavef/ClinitThrowingTarget";
        byte[] badTransformed = transform(badName, clinitHelperClassBytes(badName, true), "full", true);
        assertNotNull(badTransformed);

        ByteArrayClassLoader loader = new ByteArrayClassLoader(WaveFJvmAgentUndoTest.class.getClassLoader());
        Class<?> okCls = loader.define(okName.replace('/', '.'), okTransformed);
        Class<?> badCls = loader.define(badName.replace('/', '.'), badTransformed);

        // Trigger throwing <clinit> inside epoch 1; exitClinitExceptionally must retire the epoch and balance ACTIVE_CLINITS
        RewindStaticUndoLog.beginEpoch();
        Throwable initErr = assertThrows(ExceptionInInitializerError.class, () -> Class.forName(badCls.getName(), true, loader));
        assertNotNull(initErr.getCause());
        assertFalse(RewindStaticUndoLog.rollbackEpoch(), "Throwing <clinit> must retire the shared loader");
        assertNotNull(RewindStaticUndoLog.getRetireReason());
        assertTrue(RewindStaticUndoLog.getRetireReason().startsWith("clinit_failed:"),
                "Expected clinit_failed retire reason, got: " + RewindStaticUndoLog.getRetireReason());

        // Trigger okCls <clinit> inside the next epoch: <clinit> calls initDefaults() (regular static helper!).
        // Without JVM-04, initDefaults() would record orig=0 and rollbackEpoch() would wipe count back to 0.
        RewindStaticUndoLog.beginEpoch();
        Method getCount = okCls.getMethod("getCount");
        Method getLabel = okCls.getMethod("getLabel");
        Method mutate = okCls.getMethod("mutate", int.class, String.class);

        assertEquals(42, getCount.invoke(null));
        assertEquals("booted", getLabel.invoke(null));
        assertTrue(RewindStaticUndoLog.rollbackEpoch(), "Helper writes during <clinit> must keep loader reusable");
        assertEquals(42, getCount.invoke(null), "First epoch rollback must preserve helper-initialized count");
        assertEquals("booted", getLabel.invoke(null), "First epoch rollback must preserve helper-initialized label");

        // Epoch 2: mutate outside <clinit> -> rollback MUST restore 42 / "booted"
        RewindStaticUndoLog.beginEpoch();
        mutate.invoke(null, 777, "dirty");
        assertEquals(777, getCount.invoke(null));
        assertTrue(RewindStaticUndoLog.rollbackEpoch(), "retireReason=" + RewindStaticUndoLog.getRetireReason());
        assertEquals(42, getCount.invoke(null));
        assertEquals("booted", getLabel.invoke(null));
    }

    // -------------------------------------------------------------------------
    // 3. JVM-05: Narrow immutable reference allow-list
    // -------------------------------------------------------------------------

    @Test
    void mutableAndExtensibleTypesAreExcludedFromImmutableAllowList() {
        String[] disallowed = {
                "Ljava/util/logging/Logger;",
                "Lorg/slf4j/Logger;",
                "Ljava/lang/System$Logger;",
                "Lorg/apache/logging/log4j/Logger;",
                "Lorg/apache/commons/logging/Log;",
                "Ljava/math/BigInteger;",
                "Ljava/math/BigDecimal;",
                "Ljava/nio/charset/Charset;",
                "Ljava/time/ZoneId;",
                "Ljava/time/format/DateTimeFormatter;",
                "Ljava/lang/invoke/MethodHandle;",
                "Ljava/lang/invoke/VarHandle;",
                "Ljava/lang/invoke/MethodHandles$Lookup;",
                "Ljava/util/concurrent/atomic/AtomicIntegerFieldUpdater;",
                "Ljava/util/concurrent/atomic/AtomicLongFieldUpdater;",
                "Ljava/util/concurrent/atomic/AtomicReferenceFieldUpdater;",
                "Lcom/example/CustomMutableLogger;"
        };
        for (String desc : disallowed) {
            assertFalse(RewindStaticUndoLog.isKnownImmutableDescriptor(desc),
                    "Disallowed/mutable type must not be treated as immutable: " + desc);
        }

        String[] allowed = {
                "Z", "B", "C", "S", "I", "J", "F", "D",
                "Ljava/lang/String;",
                "Ljava/lang/Boolean;", "Ljava/lang/Byte;", "Ljava/lang/Character;", "Ljava/lang/Short;",
                "Ljava/lang/Integer;", "Ljava/lang/Long;", "Ljava/lang/Float;", "Ljava/lang/Double;",
                "Ljava/lang/Class;",
                "Ljava/util/UUID;",
                "Ljava/time/Duration;", "Ljava/time/Instant;", "Ljava/time/Period;",
                "Ljava/time/LocalDate;", "Ljava/time/LocalTime;", "Ljava/time/LocalDateTime;",
                "Ljava/time/OffsetDateTime;", "Ljava/time/OffsetTime;", "Ljava/time/ZonedDateTime;",
                "Ljava/time/ZoneOffset;", "Ljava/time/Year;", "Ljava/time/YearMonth;",
                "Ljava/time/MonthDay;", "Ljava/time/DayOfWeek;", "Ljava/time/Month;"
        };
        for (String desc : allowed) {
            assertTrue(RewindStaticUndoLog.isKnownImmutableDescriptor(desc),
                    "Genuinely final immutable JDK value type should be allowed: " + desc);
        }

        // FieldMetaCache must flag static final BigInteger / BigDecimal / Charset / Logger / *Logger as mutable
        FieldMetaCache cache = new FieldMetaCache();
        for (String desc : new String[]{
                "Ljava/math/BigInteger;",
                "Ljava/math/BigDecimal;",
                "Ljava/nio/charset/Charset;",
                "Ljava/util/logging/Logger;",
                "Lorg/slf4j/Logger;",
                "Lorg/apache/logging/log4j/Logger;",
                "Lcom/example/CustomLogger;"
        }) {
            ClassWriter cw = new ClassWriter(0);
            cw.visit(V1_8, ACC_PUBLIC, "wavef/MetaCheck", null, "java/lang/Object", null);
            cw.visitField(ACC_PUBLIC | ACC_STATIC | ACC_FINAL, "F", desc, null, null).visitEnd();
            cw.visitEnd();
            assertTrue(cache.registerClassFromBytes(getClass().getClassLoader(), "wavef/MetaCheck", cw.toByteArray())
                            .hasMutableStaticFields(),
                    "FieldMetaCache must treat static final " + desc + " as mutable");
        }

        // Genuinely immutable static final JDK value types stay non-mutable in FieldMetaCache
        ClassWriter immCw = new ClassWriter(0);
        immCw.visit(V1_8, ACC_PUBLIC, "wavef/ImmMetaCheck", null, "java/lang/Object", null);
        immCw.visitField(ACC_PUBLIC | ACC_STATIC | ACC_FINAL, "S", "Ljava/lang/String;", null, null).visitEnd();
        immCw.visitField(ACC_PUBLIC | ACC_STATIC | ACC_FINAL, "U", "Ljava/util/UUID;", null, null).visitEnd();
        immCw.visitField(ACC_PUBLIC | ACC_STATIC | ACC_FINAL, "D", "Ljava/time/Duration;", null, null).visitEnd();
        immCw.visitField(ACC_PUBLIC | ACC_STATIC | ACC_FINAL, "I", "Ljava/time/Instant;", null, null).visitEnd();
        immCw.visitField(ACC_PUBLIC | ACC_STATIC | ACC_FINAL, "Z", "Ljava/time/ZoneOffset;", null, null).visitEnd();
        immCw.visitEnd();
        assertFalse(cache.registerClassFromBytes(getClass().getClassLoader(), "wavef/ImmMetaCheck", immCw.toByteArray())
                .hasMutableStaticFields());

        // RewindStaticUndoLog.classifyStaticField retires loader for BigInteger/BigDecimal/Charset/Logger
        for (String desc : new String[]{
                "Ljava/math/BigInteger;", "Ljava/math/BigDecimal;",
                "Ljava/nio/charset/Charset;", "Ljava/util/logging/Logger;", "Lorg/slf4j/Logger;"
        }) {
            RewindStaticUndoLog.resetForTest();
            RewindStaticUndoLog.classifyStaticField("wavef/Holder", "ref", desc);
            assertTrue(RewindStaticUndoLog.hasUnsafeClass(), "Expected unsafe for " + desc);
            RewindStaticUndoLog.beginEpoch();
            assertFalse(RewindStaticUndoLog.rollbackEpoch(), "Expected retire for " + desc);
        }
    }

    // -------------------------------------------------------------------------
    // 4. JVM-06: User-declared $-prefixed fields instrumented; true synthetics skipped
    // -------------------------------------------------------------------------

    @Test
    void userDeclaredDollarFieldsAreInstrumentedWhileCompilerSyntheticsAreSkipped() throws Exception {
        String name = "wavef/DollarFieldTarget";
        ClassWriter rawCw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        rawCw.visit(V1_8, ACC_PUBLIC, name, null, "java/lang/Object", null);

        // User-declared $-prefixed fields (NOT ACC_SYNTHETIC)
        rawCw.visitField(ACC_PUBLIC | ACC_STATIC, "$counter", "I", null, null).visitEnd();
        rawCw.visitField(ACC_PUBLIC | ACC_STATIC | ACC_VOLATILE, "$ready", "Z", null, null).visitEnd();
        rawCw.visitField(ACC_PUBLIC | ACC_VOLATILE, "$instReady", "Z", null, null).visitEnd();

        // Compiler-synthetic fields (both with and without ACC_SYNTHETIC)
        rawCw.visitField(ACC_STATIC | ACC_FINAL | ACC_SYNTHETIC, "$assertionsDisabled", "Z", null, null).visitEnd();
        rawCw.visitField(ACC_PRIVATE | ACC_STATIC | ACC_FINAL | ACC_SYNTHETIC, "$VALUES", "[Lwavef/DollarFieldTarget;", null, null).visitEnd();
        rawCw.visitField(ACC_STATIC | ACC_FINAL, "$SwitchMap$wavef$MyEnum", "[I", null, null).visitEnd();
        rawCw.visitField(ACC_FINAL | ACC_SYNTHETIC, "this$0", "Ljava/lang/Object;", null, null).visitEnd();
        rawCw.visitField(ACC_FINAL, "val$captured", "I", null, null).visitEnd();
        rawCw.visitField(ACC_PRIVATE | ACC_STATIC | ACC_TRANSIENT, "$jacocoData", "[Z", null, null).visitEnd();
        rawCw.visitField(ACC_PRIVATE | ACC_VOLATILE | ACC_SYNTHETIC, "$synthVol", "Z", null, null).visitEnd();

        MethodVisitor init = rawCw.visitMethod(ACC_PUBLIC, "<init>", "()V", null, null);
        init.visitCode();
        init.visitVarInsn(ALOAD, 0);
        init.visitMethodInsn(INVOKESPECIAL, "java/lang/Object", "<init>", "()V", false);
        init.visitInsn(RETURN);
        init.visitMaxs(0, 0);
        init.visitEnd();

        // Methods touching ONLY $counter or $ready (exercises pureCopyEligible guard in default field granularity!)
        MethodVisitor bump = rawCw.visitMethod(ACC_PUBLIC | ACC_STATIC, "bump", "()V", null, null);
        bump.visitCode();
        bump.visitFieldInsn(GETSTATIC, name, "$counter", "I");
        bump.visitInsn(ICONST_1);
        bump.visitInsn(IADD);
        bump.visitFieldInsn(PUTSTATIC, name, "$counter", "I");
        bump.visitInsn(ICONST_1);
        bump.visitFieldInsn(PUTSTATIC, name, "$ready", "Z");
        bump.visitInsn(RETURN);
        bump.visitMaxs(0, 0);
        bump.visitEnd();

        MethodVisitor readReady = rawCw.visitMethod(ACC_PUBLIC | ACC_STATIC, "isReady", "()Z", null, null);
        readReady.visitCode();
        readReady.visitFieldInsn(GETSTATIC, name, "$ready", "Z");
        readReady.visitInsn(IRETURN);
        readReady.visitMaxs(0, 0);
        readReady.visitEnd();

        MethodVisitor readInstReady = rawCw.visitMethod(ACC_PUBLIC, "isInstReady", "()Z", null, null);
        readInstReady.visitCode();
        readInstReady.visitVarInsn(ALOAD, 0);
        readInstReady.visitFieldInsn(GETFIELD, name, "$instReady", "Z");
        readInstReady.visitInsn(IRETURN);
        readInstReady.visitMaxs(0, 0);
        readInstReady.visitEnd();

        MethodVisitor readSynthetics = rawCw.visitMethod(ACC_PUBLIC | ACC_STATIC, "readSynthetics", "()Z", null, null);
        readSynthetics.visitCode();
        readSynthetics.visitFieldInsn(GETSTATIC, name, "$assertionsDisabled", "Z");
        readSynthetics.visitFieldInsn(GETSTATIC, name, "$VALUES", "[Lwavef/DollarFieldTarget;");
        readSynthetics.visitInsn(POP);
        readSynthetics.visitFieldInsn(GETSTATIC, name, "$SwitchMap$wavef$MyEnum", "[I");
        readSynthetics.visitInsn(POP);
        readSynthetics.visitFieldInsn(GETSTATIC, name, "$jacocoData", "[Z");
        readSynthetics.visitInsn(POP);
        readSynthetics.visitInsn(IRETURN);
        readSynthetics.visitMaxs(0, 0);
        readSynthetics.visitEnd();

        rawCw.visitEnd();
        byte[] raw = rawCw.toByteArray();

        // Check FieldMetaCache metadata
        FieldMetaCache cache = new FieldMetaCache();
        FieldMetaCache.ClassFieldInfo info = cache.registerClassFromBytes(getClass().getClassLoader(), name, raw);
        assertTrue(info.hasMutableStaticFields(), "User static int $counter must mark hasMutableStaticFields");
        assertFalse(cache.shouldSkipField(getClass().getClassLoader(), name, "$counter"));
        assertFalse(cache.shouldSkipField(getClass().getClassLoader(), name, "$ready"));
        assertFalse(cache.shouldSkipField(getClass().getClassLoader(), name, "$instReady"));
        assertTrue(cache.isVolatileField(getClass().getClassLoader(), name, "$ready"));
        assertTrue(cache.isVolatileField(getClass().getClassLoader(), name, "$instReady"));
        assertFalse(cache.isVolatileField(getClass().getClassLoader(), name, "$counter"));

        assertTrue(cache.shouldSkipField(getClass().getClassLoader(), name, "$assertionsDisabled"));
        assertTrue(cache.shouldSkipField(getClass().getClassLoader(), name, "$VALUES"));
        assertTrue(cache.shouldSkipField(getClass().getClassLoader(), name, "$SwitchMap$wavef$MyEnum"));
        assertTrue(cache.shouldSkipField(getClass().getClassLoader(), name, "this$0"));
        assertTrue(cache.shouldSkipField(getClass().getClassLoader(), name, "val$captured"));
        assertFalse(cache.shouldSkipField(getClass().getClassLoader(), name, "$jacocoData"),
                "Non-synthetic $jacocoData field must not be skipped without ACC_SYNTHETIC (Wave H JVM-07)");
        assertTrue(cache.shouldSkipField(getClass().getClassLoader(), name, "$synthVol"));
        assertFalse(cache.isVolatileField(getClass().getClassLoader(), name, "$synthVol"));

        // Transform under field granularity (pureCopyEligible path active!) AND staticUndoLog=true
        RewindStaticUndoLog.resetForTest();
        byte[] fieldTransformed = transform(name, raw, "field", true);
        assertNotNull(fieldTransformed);
        ClassNode fieldNode = new ClassNode();
        new ClassReader(fieldTransformed).accept(fieldNode, 0);

        MethodNode bumpMethod = findMethod(fieldNode, "bump");
        assertNotNull(bumpMethod);
        assertEquals(3, countMethodCalls(bumpMethod, "dev/rewind/rt/RewindHooks", "onFieldAccess"),
                "GETSTATIC $counter, PUTSTATIC $counter, PUTSTATIC $ready must all emit onFieldAccess");
        assertEquals(2, countMethodCalls(bumpMethod, "dev/rewind/rt/RewindStaticUndoLog", "onBeforePutStatic"),
                "PUTSTATIC $counter and PUTSTATIC $ready must both emit static undo barriers");

        MethodNode readyMethod = findMethod(fieldNode, "isReady");
        assertNotNull(readyMethod);
        assertEquals(1, countMethodCalls(readyMethod, "dev/rewind/rt/RewindHooks", "onFieldAccess"));

        MethodNode instReadyMethod = findMethod(fieldNode, "isInstReady");
        assertNotNull(instReadyMethod);
        assertEquals(1, countMethodCalls(instReadyMethod, "dev/rewind/rt/RewindHooks", "onFieldAccess"));

        MethodNode synthMethod = findMethod(fieldNode, "readSynthetics");
        assertNotNull(synthMethod);
        assertEquals(1, countMethodCalls(synthMethod, "dev/rewind/rt/RewindHooks", "onFieldAccess"),
                "Only non-synthetic $jacocoData (without ACC_SYNTHETIC) is instrumented; true synthetics remain uninstrumented");

        // Transform under sync granularity -> volatile $ready and $instReady STILL get instrumented!
        byte[] syncTransformed = transform(name, raw, "sync", false);
        assertNotNull(syncTransformed);
        ClassNode syncNode = new ClassNode();
        new ClassReader(syncTransformed).accept(syncNode, 0);
        assertEquals(1, countMethodCalls(findMethod(syncNode, "isReady"), "dev/rewind/rt/RewindHooks", "onFieldAccess"));
        assertEquals(1, countMethodCalls(findMethod(syncNode, "isInstReady"), "dev/rewind/rt/RewindHooks", "onFieldAccess"));
        // bump() touches non-volatile $counter (skipped in sync) + volatile $ready (instrumented!) -> 1 onFieldAccess
        assertEquals(1, countMethodCalls(findMethod(syncNode, "bump"), "dev/rewind/rt/RewindHooks", "onFieldAccess"));

        // Execute static undo rollback on $counter and $ready
        ByteArrayClassLoader loader = new ByteArrayClassLoader(WaveFJvmAgentUndoTest.class.getClassLoader());
        Class<?> cls = loader.define(name.replace('/', '.'), fieldTransformed);
        RewindStaticUndoLog.beginEpoch();
        cls.getMethod("bump").invoke(null);
        assertEquals(1, cls.getField("$counter").getInt(null));
        assertTrue(cls.getField("$ready").getBoolean(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch(), "Mutable static final int[] $SwitchMap$ retires shared loader");
        assertEquals(0, cls.getField("$counter").getInt(null), "$counter must roll back");
        assertFalse(cls.getField("$ready").getBoolean(null), "$ready must roll back");
    }

    // -------------------------------------------------------------------------
    // 5. JVM-11: LockSupport.getBlocker ASM rewrite
    // -------------------------------------------------------------------------

    @Test
    void lockSupportGetBlockerIsRewrittenToRewindHooks() {
        String name = "wavef/GetBlockerTarget";
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        cw.visit(V1_8, ACC_PUBLIC, name, null, "java/lang/Object", null);

        MethodVisitor direct = cw.visitMethod(ACC_PUBLIC | ACC_STATIC, "blockerOf",
                "(Ljava/lang/Thread;)Ljava/lang/Object;", null, null);
        direct.visitCode();
        direct.visitVarInsn(ALOAD, 0);
        direct.visitMethodInsn(INVOKESTATIC, "java/util/concurrent/locks/LockSupport",
                "getBlocker", "(Ljava/lang/Thread;)Ljava/lang/Object;", false);
        direct.visitInsn(ARETURN);
        direct.visitMaxs(0, 0);
        direct.visitEnd();

        MethodVisitor mref = cw.visitMethod(ACC_PUBLIC | ACC_STATIC, "blockerFn",
                "()Ljava/util/function/Function;", null, null);
        mref.visitCode();
        Handle metafactory = new Handle(H_INVOKESTATIC, "java/lang/invoke/LambdaMetafactory", "metafactory",
                "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/invoke/MethodType;"
                        + "Ljava/lang/invoke/MethodType;Ljava/lang/invoke/MethodHandle;"
                        + "Ljava/lang/invoke/MethodType;)Ljava/lang/invoke/CallSite;", false);
        Type erasedSig = Type.getMethodType("(Ljava/lang/Object;)Ljava/lang/Object;");
        Type targetSig = Type.getMethodType("(Ljava/lang/Thread;)Ljava/lang/Object;");
        mref.visitInvokeDynamicInsn("apply", "()Ljava/util/function/Function;", metafactory,
                erasedSig,
                new Handle(H_INVOKESTATIC, "java/util/concurrent/locks/LockSupport",
                        "getBlocker", "(Ljava/lang/Thread;)Ljava/lang/Object;", false),
                targetSig);
        mref.visitInsn(ARETURN);
        mref.visitMaxs(0, 0);
        mref.visitEnd();

        cw.visitEnd();

        byte[] transformed = transform(name, cw.toByteArray(), "full", false);
        assertNotNull(transformed);
        ClassNode node = new ClassNode();
        new ClassReader(transformed).accept(node, 0);

        MethodNode directNode = findMethod(node, "blockerOf");
        assertNotNull(directNode);
        assertEquals(0, countMethodCalls(directNode, "java/util/concurrent/locks/LockSupport", "getBlocker"));
        assertEquals(1, countMethodCalls(directNode, "dev/rewind/rt/RewindHooks", "lockSupportGetBlocker"));

        MethodNode mrefNode = findMethod(node, "blockerFn");
        assertNotNull(mrefNode);
        boolean foundRewrittenHandle = false;
        for (AbstractInsnNode insn : mrefNode.instructions) {
            if (insn instanceof InvokeDynamicInsnNode) {
                InvokeDynamicInsnNode indy = (InvokeDynamicInsnNode) insn;
                for (Object arg : indy.bsmArgs) {
                    if (arg instanceof Handle) {
                        Handle h = (Handle) arg;
                        assertFalse("java/util/concurrent/locks/LockSupport".equals(h.getOwner())
                                && "getBlocker".equals(h.getName()),
                                "Original LockSupport.getBlocker handle must be rewritten");
                        if ("dev/rewind/rt/RewindHooks".equals(h.getOwner())
                                && "lockSupportGetBlocker".equals(h.getName())
                                && "(Ljava/lang/Thread;)Ljava/lang/Object;".equals(h.getDesc())) {
                            foundRewrittenHandle = true;
                        }
                    }
                }
            }
        }
        assertTrue(foundRewrittenHandle, "Expected LockSupport::getBlocker lambda handle rewrite");
    }

    // -------------------------------------------------------------------------
    // Helpers
    // -------------------------------------------------------------------------

    private static byte[] clinitHelperClassBytes(String name, boolean throwInClinit) {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        cw.visit(V1_8, ACC_PUBLIC, name, null, "java/lang/Object", null);
        cw.visitField(ACC_PUBLIC | ACC_STATIC, "count", "I", null, null).visitEnd();
        cw.visitField(ACC_PUBLIC | ACC_STATIC, "label", "Ljava/lang/String;", null, null).visitEnd();

        MethodVisitor clinit = cw.visitMethod(ACC_STATIC, "<clinit>", "()V", null, null);
        clinit.visitCode();
        clinit.visitMethodInsn(INVOKESTATIC, name, "initDefaults", "()V", false);
        if (throwInClinit) {
            clinit.visitTypeInsn(NEW, "java/lang/IllegalStateException");
            clinit.visitInsn(DUP);
            clinit.visitLdcInsn("clinit-boom");
            clinit.visitMethodInsn(INVOKESPECIAL, "java/lang/IllegalStateException", "<init>", "(Ljava/lang/String;)V", false);
            clinit.visitInsn(ATHROW);
        } else {
            clinit.visitInsn(RETURN);
        }
        clinit.visitMaxs(0, 0);
        clinit.visitEnd();

        MethodVisitor initDefaults = cw.visitMethod(ACC_PRIVATE | ACC_STATIC, "initDefaults", "()V", null, null);
        initDefaults.visitCode();
        initDefaults.visitIntInsn(BIPUSH, 42);
        initDefaults.visitFieldInsn(PUTSTATIC, name, "count", "I");
        initDefaults.visitLdcInsn("booted");
        initDefaults.visitFieldInsn(PUTSTATIC, name, "label", "Ljava/lang/String;");
        initDefaults.visitInsn(RETURN);
        initDefaults.visitMaxs(0, 0);
        initDefaults.visitEnd();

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
                    fm, null, List.of("-d", outputDir.toString()), null, units).call();
            assertTrue(Boolean.TRUE.equals(ok), "Compilation failed:\n" + errBuf.toString(StandardCharsets.UTF_8));
        }
    }

    private static Path packageCurrentClassesAgentJar(Path tempDir) throws Exception {
        URI mainLoc = RewindAgent.class.getProtectionDomain().getCodeSource().getLocation().toURI();
        Path classesDir = Path.of(mainLoc);
        if (Files.isRegularFile(classesDir)) {
            return classesDir;
        }
        Path jarPath = tempDir.resolve("rewind-agent-test.jar");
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
