package dev.rewind;

import dev.rewind.agent.BytecodeCache;
import dev.rewind.agent.ClassSummaryIndex;
import dev.rewind.agent.RewindAgent;
import dev.rewind.agent.RewindClassTransformer;
import dev.rewind.agent.RewindRunner;
import dev.rewind.rt.EventLog;
import dev.rewind.rt.EventLog.CanonicalEvent;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindStaticUndoLog;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.ConstantDynamic;
import org.objectweb.asm.Handle;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;
import org.objectweb.asm.Type;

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
import java.lang.invoke.CallSite;
import java.lang.invoke.ConstantCallSite;
import java.lang.invoke.MethodHandle;
import java.lang.invoke.MethodHandles;
import java.lang.invoke.MethodType;
import java.lang.invoke.VarHandle;
import java.lang.ref.WeakReference;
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

@Timeout(60)
public class WaveOJvmFixesTest {

    private static final String[] PROPS = {
            "rewind.bytecodeCacheDir", "rewind.bytecodeCache", "rewind.jarCacheDir",
            "rewind.granularity", "rewind.staleReads", "rewind.lineSteps", "rewind.staticUndoLog",
            "rewind.classSummaryFile", "rewind.targetBciSet", "rewind.teardownJoinMs"
    };

    private final Map<String, String> savedProps = new HashMap<>();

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
    void saveState() {
        for (String p : PROPS) {
            savedProps.put(p, System.getProperty(p));
            System.clearProperty(p);
        }
        Thread.interrupted();
        resetState();
    }

    @AfterEach
    void restoreState() {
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
        try {
            Method resetVh = Class.forName("dev.rewind.rt.RewindVarHandles")
                    .getDeclaredMethod("resetForTest");
            resetVh.setAccessible(true);
            resetVh.invoke(null);
        } catch (Exception e) {
            throw new AssertionError(e);
        }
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
    // 1. O-JVM-01: Constant-pool H_PUTSTATIC MethodHandle constants & BSM args
    // -------------------------------------------------------------------------

    @Test
    void ldcPutStaticHandleAndBootstrapArgsRetireStaticUndoSafely(@TempDir Path dir) throws Throwable {
        String targetInternal = "waveo/LdcPutStaticTarget";
        String secretHolderInternal = "waveo/LdcSecretHolder";
        String warmMainInternal = "waveo/WarmLdcPutStaticMain";

        byte[] targetRaw = buildLdcPutStaticTargetBytes(targetInternal, secretHolderInternal);
        byte[] secretRaw = buildSecretHolderBytes(secretHolderInternal);
        byte[] warmMainRaw = buildWarmLdcPutStaticMainBytes(warmMainInternal);

        Map<String, byte[]> rawMap = new HashMap<>();
        rawMap.put(targetInternal + ".class", targetRaw);
        rawMap.put(secretHolderInternal + ".class", secretRaw);
        Map<String, byte[]> transMap = new HashMap<>();
        MapResourceClassLoader loader = new MapResourceClassLoader(
                WaveOJvmFixesTest.class.getClassLoader(), rawMap, transMap);
        transMap.put(targetInternal, transformWithLoader(loader, targetInternal, targetRaw, "full", true, false));
        transMap.put(secretHolderInternal, transformWithLoader(loader, secretHolderInternal, secretRaw, "full", true, false));

        Class<?> cls = Class.forName(targetInternal.replace('/', '.'), true, loader);

        // 1) LDC H_PUTSTATIC loaded & invoked inside epoch retires loader
        RewindStaticUndoLog.beginEpoch();
        cls.getMethod("writeViaLdcHandle", int.class).invoke(null, 42);
        assertEquals(42, cls.getField("x").getInt(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch(), "LDC H_PUTSTATIC must require loader retirement");
        assertTrue(RewindStaticUndoLog.getRetireReason().contains("methodhandle_static_setter"));
        cls.getField("x").setInt(null, 10);

        // 2) LDC H_PUTSTATIC loaded BEFORE beginEpoch() and invoked INSIDE epoch still retires via wrapper
        MethodHandle preLoaded = (MethodHandle) cls.getMethod("loadLdcHandle").invoke(null);
        assertEquals(MethodType.methodType(void.class, int.class), preLoaded.type());
        RewindStaticUndoLog.beginEpoch();
        preLoaded.invokeExact(99);
        assertEquals(99, cls.getField("x").getInt(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch(),
                "Pre-epoch LDC H_PUTSTATIC invoked inside epoch must still retire loader");
        assertTrue(RewindStaticUndoLog.getRetireReason().contains("methodhandle_static_setter"));
        cls.getField("x").setInt(null, 10);

        // 3) ConstantDynamic with H_PUTSTATIC bootstrap arg retires loader
        RewindStaticUndoLog.beginEpoch();
        int condyRes = (Integer) cls.getMethod("writeViaCondyPutStaticArg").invoke(null);
        assertEquals(777, condyRes);
        assertEquals(777, cls.getField("x").getInt(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch(),
                "ConstantDynamic with H_PUTSTATIC bootstrap arg must require loader retirement");
        assertTrue(RewindStaticUndoLog.getRetireReason().contains("methodhandle_static_setter"));
        cls.getField("x").setInt(null, 10);

        // 4) INVOKEDYNAMIC with H_PUTSTATIC bootstrap arg retires loader
        RewindStaticUndoLog.beginEpoch();
        cls.getMethod("writeViaIndyPutStaticArg", int.class).invoke(null, 555);
        assertEquals(555, cls.getField("x").getInt(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch(),
                "INVOKEDYNAMIC with H_PUTSTATIC bootstrap arg must require loader retirement");
        assertTrue(RewindStaticUndoLog.getRetireReason().contains("methodhandle_static_setter"));
        cls.getField("x").setInt(null, 10);

        // 5) Negative controls: H_GETSTATIC, H_PUTFIELD, and failing LDC linkage do NOT retire
        RewindStaticUndoLog.beginEpoch();
        assertEquals(10, cls.getMethod("readViaLdcGetStatic").invoke(null));
        assertEquals(88, cls.getMethod("writeInstanceViaLdcPutField").invoke(null));
        assertTrue((Boolean) cls.getMethod("failingLdcPutStaticAccessError").invoke(null));
        assertTrue(RewindStaticUndoLog.rollbackEpoch(),
                () -> "H_GETSTATIC / H_PUTFIELD / failed LDC must not retire: " + RewindStaticUndoLog.getRetireReason());

        // 6) End-to-end warm server: multiple runs stay isolated at x == 10 because H_PUTSTATIC retires loader
        Path classesDir = dir.resolve("classes-ojvm01-warm");
        Path mainClassFile = classesDir.resolve(warmMainInternal + ".class");
        Files.createDirectories(mainClassFile.getParent());
        Files.write(mainClassFile, warmMainRaw);

        Path stderrLog = dir.resolve("ojvm01-stderr.log");
        Process proc = startWarmServer(dir, classesDir, true, stderrLog, 5_000L);
        try (BufferedWriter stdin = new BufferedWriter(new OutputStreamWriter(proc.getOutputStream(), StandardCharsets.UTF_8));
             BufferedReader stdout = new BufferedReader(new InputStreamReader(proc.getInputStream(), StandardCharsets.UTF_8))) {
            stdin.write("{\"op\":\"ping\",\"requestId\":\"ojvm01-ping\"}\n");
            stdin.flush();
            assertNotNull(stdout.readLine());

            for (int epoch = 1; epoch <= 3; epoch++) {
                Path runDir = dir.resolve("ojvm01-warm-" + epoch);
                Files.createDirectories(runDir);
                String reqId = "warm-ldc-" + epoch;
                stdin.write(buildRunRequest(reqId, reqId, runDir, epoch,
                        warmMainInternal.replace('/', '.'), "main", null) + "\n");
                stdin.flush();
                Map<String, Object> reply = RewindRunner.parseJsonObject(stdout.readLine());
                assertEquals(Boolean.TRUE, reply.get("ok"), "epoch " + epoch + ": " + reply);
                @SuppressWarnings("unchecked")
                Map<String, Object> result = (Map<String, Object>) reply.get("result");
                assertEquals("pass", result.get("status"), "epoch " + epoch + ": " + reply);
                assertEquals(Boolean.TRUE, reply.get("reusable"), "epoch " + epoch + ": " + reply);
            }
            stdin.write("{\"op\":\"shutdown\"}\n");
            stdin.flush();
            stdout.readLine();
        }
        assertTrue(proc.waitFor(15, TimeUnit.SECONDS));
        assertEquals(0, proc.exitValue());
        String stderrText = new String(Files.readAllBytes(stderrLog), StandardCharsets.UTF_8);
        assertTrue(stderrText.contains("shared loader retired: methodhandle_static_setter:" + warmMainInternal + ".x"),
                "Expected retirement notice in stderr:\n" + stderrText);
    }

    private static byte[] buildSecretHolderBytes(String internal) {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES | ClassWriter.COMPUTE_MAXS);
        cw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, internal, null, "java/lang/Object", null);
        cw.visitField(Opcodes.ACC_PRIVATE | Opcodes.ACC_STATIC, "secret", "I", null, 7).visitEnd();
        cw.visitEnd();
        return cw.toByteArray();
    }

    private static byte[] buildLdcPutStaticTargetBytes(String internal, String secretHolderInternal) {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES | ClassWriter.COMPUTE_MAXS);
        cw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, internal, null, "java/lang/Object", null);
        cw.visitField(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "x", "I", null, 10).visitEnd();
        cw.visitField(Opcodes.ACC_PUBLIC, "inst", "I", null, null).visitEnd();

        // <init>()
        MethodVisitor init = cw.visitMethod(Opcodes.ACC_PUBLIC, "<init>", "()V", null, null);
        init.visitCode();
        init.visitVarInsn(Opcodes.ALOAD, 0);
        init.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/Object", "<init>", "()V", false);
        init.visitInsn(Opcodes.RETURN);
        init.visitMaxs(0, 0);
        init.visitEnd();

        Handle putX = new Handle(Opcodes.H_PUTSTATIC, internal, "x", "I", false);
        Handle getX = new Handle(Opcodes.H_GETSTATIC, internal, "x", "I", false);
        Handle putInst = new Handle(Opcodes.H_PUTFIELD, internal, "inst", "I", false);
        Handle putSecret = new Handle(Opcodes.H_PUTSTATIC, secretHolderInternal, "secret", "I", false);

        // writeViaLdcHandle(int v)
        MethodVisitor mv1 = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "writeViaLdcHandle", "(I)V", null, new String[]{"java/lang/Throwable"});
        mv1.visitCode();
        mv1.visitLdcInsn(putX);
        mv1.visitVarInsn(Opcodes.ILOAD, 0);
        mv1.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/invoke/MethodHandle", "invokeExact", "(I)V", false);
        mv1.visitInsn(Opcodes.RETURN);
        mv1.visitMaxs(0, 0);
        mv1.visitEnd();

        // loadLdcHandle()
        MethodVisitor mv2 = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "loadLdcHandle", "()Ljava/lang/invoke/MethodHandle;", null, null);
        mv2.visitCode();
        mv2.visitLdcInsn(putX);
        mv2.visitInsn(Opcodes.ARETURN);
        mv2.visitMaxs(0, 0);
        mv2.visitEnd();

        // readViaLdcGetStatic()
        MethodVisitor mv3 = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "readViaLdcGetStatic", "()I", null, new String[]{"java/lang/Throwable"});
        mv3.visitCode();
        mv3.visitLdcInsn(getX);
        mv3.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/invoke/MethodHandle", "invokeExact", "()I", false);
        mv3.visitInsn(Opcodes.IRETURN);
        mv3.visitMaxs(0, 0);
        mv3.visitEnd();

        // writeInstanceViaLdcPutField()
        MethodVisitor mv4 = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "writeInstanceViaLdcPutField", "()I", null, new String[]{"java/lang/Throwable"});
        mv4.visitCode();
        mv4.visitTypeInsn(Opcodes.NEW, internal);
        mv4.visitInsn(Opcodes.DUP);
        mv4.visitMethodInsn(Opcodes.INVOKESPECIAL, internal, "<init>", "()V", false);
        mv4.visitVarInsn(Opcodes.ASTORE, 0);
        mv4.visitLdcInsn(putInst);
        mv4.visitVarInsn(Opcodes.ALOAD, 0);
        mv4.visitIntInsn(Opcodes.BIPUSH, 88);
        mv4.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/invoke/MethodHandle", "invokeExact",
                "(L" + internal + ";I)V", false);
        mv4.visitVarInsn(Opcodes.ALOAD, 0);
        mv4.visitFieldInsn(Opcodes.GETFIELD, internal, "inst", "I");
        mv4.visitInsn(Opcodes.IRETURN);
        mv4.visitMaxs(0, 0);
        mv4.visitEnd();

        // failingLdcPutStaticAccessError()
        MethodVisitor mv5 = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "failingLdcPutStaticAccessError", "()Z", null, null);
        mv5.visitCode();
        org.objectweb.asm.Label tryStart = new org.objectweb.asm.Label();
        org.objectweb.asm.Label tryEnd = new org.objectweb.asm.Label();
        org.objectweb.asm.Label catchErr = new org.objectweb.asm.Label();
        mv5.visitTryCatchBlock(tryStart, tryEnd, catchErr, "java/lang/IllegalAccessError");
        mv5.visitLabel(tryStart);
        mv5.visitLdcInsn(putSecret);
        mv5.visitInsn(Opcodes.POP);
        mv5.visitLabel(tryEnd);
        mv5.visitInsn(Opcodes.ICONST_0);
        mv5.visitInsn(Opcodes.IRETURN);
        mv5.visitLabel(catchErr);
        mv5.visitInsn(Opcodes.POP);
        mv5.visitInsn(Opcodes.ICONST_1);
        mv5.visitInsn(Opcodes.IRETURN);
        mv5.visitMaxs(0, 0);
        mv5.visitEnd();

        // bsmCondyMutate(Lookup, String, Class, MethodHandle) -> int
        MethodVisitor bsmCondy = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "bsmCondyMutate",
                "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/Class;Ljava/lang/invoke/MethodHandle;)I",
                null, new String[]{"java/lang/Throwable"});
        bsmCondy.visitCode();
        bsmCondy.visitVarInsn(Opcodes.ALOAD, 3);
        bsmCondy.visitIntInsn(Opcodes.SIPUSH, 777);
        bsmCondy.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/invoke/MethodHandle", "invokeExact", "(I)V", false);
        bsmCondy.visitIntInsn(Opcodes.SIPUSH, 777);
        bsmCondy.visitInsn(Opcodes.IRETURN);
        bsmCondy.visitMaxs(0, 0);
        bsmCondy.visitEnd();

        Handle bsmCondyH = new Handle(
                Opcodes.H_INVOKESTATIC, internal, "bsmCondyMutate",
                "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/Class;Ljava/lang/invoke/MethodHandle;)I",
                false);
        ConstantDynamic condy = new ConstantDynamic("mutateX", "I", bsmCondyH, putX);

        MethodVisitor mv6 = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "writeViaCondyPutStaticArg", "()I", null, null);
        mv6.visitCode();
        mv6.visitLdcInsn(condy);
        mv6.visitInsn(Opcodes.IRETURN);
        mv6.visitMaxs(0, 0);
        mv6.visitEnd();

        // bsmIndyCallSite(Lookup, String, MethodType, MethodHandle) -> CallSite
        MethodVisitor bsmIndy = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "bsmIndyCallSite",
                "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/invoke/MethodType;Ljava/lang/invoke/MethodHandle;)Ljava/lang/invoke/CallSite;",
                null, null);
        bsmIndy.visitCode();
        bsmIndy.visitTypeInsn(Opcodes.NEW, "java/lang/invoke/ConstantCallSite");
        bsmIndy.visitInsn(Opcodes.DUP);
        bsmIndy.visitVarInsn(Opcodes.ALOAD, 3);
        bsmIndy.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/invoke/ConstantCallSite",
                "<init>", "(Ljava/lang/invoke/MethodHandle;)V", false);
        bsmIndy.visitInsn(Opcodes.ARETURN);
        bsmIndy.visitMaxs(0, 0);
        bsmIndy.visitEnd();

        Handle bsmIndyH = new Handle(
                Opcodes.H_INVOKESTATIC, internal, "bsmIndyCallSite",
                "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/invoke/MethodType;Ljava/lang/invoke/MethodHandle;)Ljava/lang/invoke/CallSite;",
                false);

        MethodVisitor mv7 = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "writeViaIndyPutStaticArg", "(I)V", null, null);
        mv7.visitCode();
        mv7.visitVarInsn(Opcodes.ILOAD, 0);
        mv7.visitInvokeDynamicInsn("setX", "(I)V", bsmIndyH, putX);
        mv7.visitInsn(Opcodes.RETURN);
        mv7.visitMaxs(0, 0);
        mv7.visitEnd();

        cw.visitEnd();
        return cw.toByteArray();
    }

    private static byte[] buildWarmLdcPutStaticMainBytes(String internal) {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES | ClassWriter.COMPUTE_MAXS);
        cw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, internal, null, "java/lang/Object", null);
        cw.visitField(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "x", "I", null, 10).visitEnd();

        Handle putX = new Handle(Opcodes.H_PUTSTATIC, internal, "x", "I", false);
        MethodVisitor main = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "main", "([Ljava/lang/String;)V", null, new String[]{"java/lang/Throwable"});
        main.visitCode();
        main.visitFieldInsn(Opcodes.GETSTATIC, internal, "x", "I");
        main.visitIntInsn(Opcodes.BIPUSH, 10);
        org.objectweb.asm.Label okStart = new org.objectweb.asm.Label();
        main.visitJumpInsn(Opcodes.IF_ICMPEQ, okStart);
        main.visitTypeInsn(Opcodes.NEW, "java/lang/AssertionError");
        main.visitInsn(Opcodes.DUP);
        main.visitLdcInsn("Stale x at epoch start");
        main.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/AssertionError", "<init>", "(Ljava/lang/Object;)V", false);
        main.visitInsn(Opcodes.ATHROW);
        main.visitLabel(okStart);

        main.visitLdcInsn(putX);
        main.visitIntInsn(Opcodes.BIPUSH, 77);
        main.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/invoke/MethodHandle", "invokeExact", "(I)V", false);
        main.visitFieldInsn(Opcodes.GETSTATIC, internal, "x", "I");
        main.visitIntInsn(Opcodes.BIPUSH, 77);
        org.objectweb.asm.Label okEnd = new org.objectweb.asm.Label();
        main.visitJumpInsn(Opcodes.IF_ICMPEQ, okEnd);
        main.visitTypeInsn(Opcodes.NEW, "java/lang/AssertionError");
        main.visitInsn(Opcodes.DUP);
        main.visitLdcInsn("Write did not update x");
        main.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/AssertionError", "<init>", "(Ljava/lang/Object;)V", false);
        main.visitInsn(Opcodes.ATHROW);
        main.visitLabel(okEnd);
        main.visitInsn(Opcodes.RETURN);
        main.visitMaxs(0, 0);
        main.visitEnd();

        cw.visitEnd();
        return cw.toByteArray();
    }

    // -------------------------------------------------------------------------
    // 2. O-JVM-02: Plain/opaque overwrites invalidate obsolete releaseClock
    // -------------------------------------------------------------------------

    @Test
    void plainAndOpaqueOverwritesInvalidateReleaseClockWhilePreservingVolatileClock(@TempDir Path dir)
            throws Throwable {
        Path classesDir = dir.resolve("classes-ojvm02");
        String src = ""
                + "package waveo;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.VarHandle;\n"
                + "import java.util.concurrent.atomic.AtomicInteger;\n"
                + "public class ReleaseOverwriteTarget {\n"
                + "    private static final VarHandle VH;\n"
                + "    static {\n"
                + "        try {\n"
                + "            VH = MethodHandles.lookup().findVarHandle(ReleaseOverwriteTarget.class, \"slot\", int.class);\n"
                + "        } catch (Exception e) { throw new AssertionError(e); }\n"
                + "    }\n"
                + "    public int slot = 0;\n"
                + "    public int plainA = 0;\n"
                + "    public int plainB = 0;\n"
                + "    public final AtomicInteger atom = new AtomicInteger(0);\n"
                + "\n"
                + "    public int varHandleVolatileThenOpaqueThenAcquire() throws InterruptedException {\n"
                + "        final int[] out = new int[1];\n"
                + "        Thread t1 = new Thread(() -> { plainA = 11; VH.setVolatile(this, 1); });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            while ((int) VH.getOpaque(this) != 1) Thread.yield();\n"
                + "            plainB = 22;\n"
                + "            VH.setOpaque(this, 2);\n"
                + "        });\n"
                + "        Thread t3 = new Thread(() -> {\n"
                + "            while ((int) VH.getOpaque(this) != 2) Thread.yield();\n"
                + "            if ((int) VH.getAcquire(this) != 2) throw new AssertionError();\n"
                + "            out[0] = plainA;\n"
                + "        });\n"
                + "        t1.start(); t2.start(); t3.start();\n"
                + "        t1.join(); t2.join(); t3.join();\n"
                + "        return out[0];\n"
                + "    }\n"
                + "    public int varHandleVolatileThenPlainThenAcquire() throws InterruptedException {\n"
                + "        final int[] out = new int[1];\n"
                + "        Thread t1 = new Thread(() -> { plainA = 11; VH.setVolatile(this, 1); });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            while ((int) VH.getOpaque(this) != 1) Thread.yield();\n"
                + "            VH.set(this, 2);\n"
                + "        });\n"
                + "        Thread t3 = new Thread(() -> {\n"
                + "            while ((int) VH.getOpaque(this) != 2) Thread.yield();\n"
                + "            if ((int) VH.getAcquire(this) != 2) throw new AssertionError();\n"
                + "            out[0] = plainA;\n"
                + "        });\n"
                + "        t1.start(); t2.start(); t3.start();\n"
                + "        t1.join(); t2.join(); t3.join();\n"
                + "        return out[0];\n"
                + "    }\n"
                + "    public int varHandleVolatileThenFieldPlainThenAcquire() throws InterruptedException {\n"
                + "        final int[] out = new int[1];\n"
                + "        Thread t1 = new Thread(() -> { plainA = 11; VH.setVolatile(this, 1); });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            while ((int) VH.getOpaque(this) != 1) Thread.yield();\n"
                + "            slot = 2;\n"
                + "        });\n"
                + "        Thread t3 = new Thread(() -> {\n"
                + "            while ((int) VH.getOpaque(this) != 2) Thread.yield();\n"
                + "            if ((int) VH.getAcquire(this) != 2) throw new AssertionError();\n"
                + "            out[0] = plainA;\n"
                + "        });\n"
                + "        t1.start(); t2.start(); t3.start();\n"
                + "        t1.join(); t2.join(); t3.join();\n"
                + "        return out[0];\n"
                + "    }\n"
                + "    public int varHandleVolatileThenOpaqueThenVolatilePreservesVolatileClock() throws InterruptedException {\n"
                + "        final int[] out = new int[1];\n"
                + "        Thread t1 = new Thread(() -> { plainA = 11; VH.setVolatile(this, 1); });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            while ((int) VH.getOpaque(this) != 1) Thread.yield();\n"
                + "            VH.setOpaque(this, 2);\n"
                + "        });\n"
                + "        Thread t3 = new Thread(() -> {\n"
                + "            while ((int) VH.getOpaque(this) != 2) Thread.yield();\n"
                + "            if ((int) VH.getVolatile(this) != 2) throw new AssertionError();\n"
                + "            out[0] = plainA;\n"
                + "        });\n"
                + "        t1.start(); t2.start(); t3.start();\n"
                + "        t1.join(); t2.join(); t3.join();\n"
                + "        return out[0];\n"
                + "    }\n"
                + "    public int atomicSetThenOpaqueOrPlainThenAcquire(String mode) throws InterruptedException {\n"
                + "        final int[] out = new int[1];\n"
                + "        Thread t1 = new Thread(() -> { plainA = 33; atom.set(1); });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            while (atom.getOpaque() != 1) Thread.yield();\n"
                + "            if (\"opaque\".equals(mode)) {\n"
                + "                atom.setOpaque(2);\n"
                + "            } else if (\"plain\".equals(mode)) {\n"
                + "                atom.setPlain(2);\n"
                + "            } else {\n"
                + "                while (!atom.weakCompareAndSetPlain(1, 2)) Thread.yield();\n"
                + "            }\n"
                + "        });\n"
                + "        Thread t3 = new Thread(() -> {\n"
                + "            while (atom.getOpaque() != 2) Thread.yield();\n"
                + "            if (atom.getAcquire() != 2) throw new AssertionError();\n"
                + "            out[0] = plainA;\n"
                + "        });\n"
                + "        t1.start(); t2.start(); t3.start();\n"
                + "        t1.join(); t2.join(); t3.join();\n"
                + "        return out[0];\n"
                + "    }\n"
                + "    public int atomicSetThenOpaqueThenVolatileGetPreservesVolatileClock() throws InterruptedException {\n"
                + "        final int[] out = new int[1];\n"
                + "        Thread t1 = new Thread(() -> { plainA = 44; atom.set(1); });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            while (atom.getOpaque() != 1) Thread.yield();\n"
                + "            atom.setOpaque(2);\n"
                + "        });\n"
                + "        Thread t3 = new Thread(() -> {\n"
                + "            while (atom.getOpaque() != 2) Thread.yield();\n"
                + "            if (atom.get() != 2) throw new AssertionError();\n"
                + "            out[0] = plainA;\n"
                + "        });\n"
                + "        t1.start(); t2.start(); t3.start();\n"
                + "        t1.join(); t2.join(); t3.join();\n"
                + "        return out[0];\n"
                + "    }\n"
                + "    public int failedWeakCasPlainDoesNotClearReleaseClock() throws InterruptedException {\n"
                + "        final int[] out = new int[1];\n"
                + "        final AtomicInteger gate = new AtomicInteger(0);\n"
                + "        Thread t1 = new Thread(() -> { plainA = 55; atom.setRelease(1); });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            while (atom.getOpaque() != 1) Thread.yield();\n"
                + "            atom.weakCompareAndSetPlain(999, 2);\n"
                + "            gate.setOpaque(1);\n"
                + "        });\n"
                + "        Thread t3 = new Thread(() -> {\n"
                + "            while (gate.getOpaque() != 1) Thread.yield();\n"
                + "            while (atom.getAcquire() != 1) Thread.yield();\n"
                + "            out[0] = plainA;\n"
                + "        });\n"
                + "        t1.start(); t2.start(); t3.start();\n"
                + "        t1.join(); t2.join(); t3.join();\n"
                + "        return out[0];\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Collections.singletonMap("waveo/ReleaseOverwriteTarget.java", src));
        ClassLoader loader = loadTransformedClasses(
                classesDir, new String[]{"waveo/ReleaseOverwriteTarget"}, "full", false, false);
        Class<?> cls = Class.forName("waveo.ReleaseOverwriteTarget", true, loader);

        // 1) VarHandle setVolatile -> setOpaque/setPlain/PUTFIELD -> getAcquire must NOT import obsolete releaseClock
        for (String method : new String[]{
                "varHandleVolatileThenOpaqueThenAcquire",
                "varHandleVolatileThenPlainThenAcquire",
                "varHandleVolatileThenFieldPlainThenAcquire"
        }) {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("ojvm02-" + method), 1L);
            cfg.detectRaces = true;
            RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                cls.getMethod(method).invoke(inst);
            });
            assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : "");
            assertTrue(hasRaceOn(cfg.runDir, "plainA"),
                    method + ": getAcquire observing plain/opaque overwrite must report race on plainA");
        }

        // 2) VarHandle setVolatile -> setOpaque -> getVolatile MUST preserve cumulative volatileClock
        {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("ojvm02-vh-vol"), 1L);
            cfg.detectRaces = true;
            int[] out = new int[1];
            RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                out[0] = (Integer) cls.getMethod("varHandleVolatileThenOpaqueThenVolatilePreservesVolatileClock")
                        .invoke(inst);
            });
            assertEquals("pass", res.status);
            assertEquals(11, out[0]);
            assertFalse(hasRaceOn(cfg.runDir, "plainA"),
                    "getVolatile must still observe cumulative volatileClock after setOpaque");
        }

        // 3) AtomicInteger set -> setOpaque/setPlain/succeeded weakCompareAndSetPlain -> getAcquire clears releaseClock
        for (String mode : new String[]{"opaque", "plain", "weakCasPlain"}) {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("ojvm02-atom-" + mode), 1L);
            cfg.detectRaces = true;
            RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                cls.getMethod("atomicSetThenOpaqueOrPlainThenAcquire", String.class).invoke(inst, mode);
            });
            assertEquals("pass", res.status);
            assertTrue(hasRaceOn(cfg.runDir, "plainA"),
                    "AtomicInteger " + mode + " overwrite must clear obsolete releaseClock for getAcquire");
        }

        // 4) AtomicInteger set -> setOpaque -> get preserves volatileClock
        {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("ojvm02-atom-vol"), 1L);
            cfg.detectRaces = true;
            int[] out = new int[1];
            RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                out[0] = (Integer) cls.getMethod("atomicSetThenOpaqueThenVolatileGetPreservesVolatileClock")
                        .invoke(inst);
            });
            assertEquals("pass", res.status);
            assertEquals(44, out[0]);
            assertFalse(hasRaceOn(cfg.runDir, "plainA"),
                    "AtomicInteger.get must preserve cumulative volatileClock after setOpaque");
        }

        // 5) Failed weakCompareAndSetPlain must NOT clear releaseClock
        {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("ojvm02-atom-failed-weak"), 1L);
            cfg.detectRaces = true;
            int[] out = new int[1];
            RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                out[0] = (Integer) cls.getMethod("failedWeakCasPlainDoesNotClearReleaseClock").invoke(inst);
            });
            assertEquals("pass", res.status);
            assertEquals(55, out[0]);
            assertFalse(hasRaceOn(cfg.runDir, "plainA"),
                    "Failed weakCompareAndSetPlain must NOT invalidate earlier releaseClock");
        }
    }

    // -------------------------------------------------------------------------
    // 3. O-JVM-03: Static fields & static VarHandles isolate across loaders
    // -------------------------------------------------------------------------

    @Test
    void staticFieldsAndStaticVarHandlesIsolateAcrossClassLoadersWithWeakCleanup(@TempDir Path dir)
            throws Throwable {
        Path classesDir = dir.resolve("classes-ojvm03");
        String sharedBoxSrc = ""
                + "package waveo;\n"
                + "public class SharedPlainBox {\n"
                + "    public static int plain = 0;\n"
                + "    public static void writePlain(int v) { plain = v; }\n"
                + "    public static int readPlain() { return plain; }\n"
                + "}\n";
        String src = ""
                + "package waveo;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.VarHandle;\n"
                + "public class IsolatedStatic {\n"
                + "    public static volatile int vol = 0;\n"
                + "    public static int plain = 0;\n"
                + "    private static final VarHandle VOL_VH;\n"
                + "    private static final VarHandle PLAIN_VH;\n"
                + "    static {\n"
                + "        try {\n"
                + "            MethodHandles.Lookup l = MethodHandles.lookup();\n"
                + "            VOL_VH = l.findStaticVarHandle(IsolatedStatic.class, \"vol\", int.class);\n"
                + "            PLAIN_VH = l.findStaticVarHandle(IsolatedStatic.class, \"plain\", int.class);\n"
                + "        } catch (Exception e) { throw new AssertionError(e); }\n"
                + "    }\n"
                + "    public static void writeVol(int v) { vol = v; }\n"
                + "    public static int readVol() { return vol; }\n"
                + "    public static void writeVolVh(int v) { VOL_VH.setVolatile(v); }\n"
                + "    public static int readVolVh() { return (int) VOL_VH.getVolatile(); }\n"
                + "    public static void writePlain(int v) { plain = v; }\n"
                + "    public static int readPlain() { return plain; }\n"
                + "    public static void writePlainVh(int v) { PLAIN_VH.set(v); }\n"
                + "    public static int readPlainVh() { return (int) PLAIN_VH.get(); }\n"
                + "    public static void publishSharedPlain(int v, boolean useVh) {\n"
                + "        SharedPlainBox.writePlain(v);\n"
                + "        if (useVh) VOL_VH.setVolatile(1); else vol = 1;\n"
                + "    }\n"
                + "    public static int consumeSharedPlain(boolean useVh) {\n"
                + "        int ignored = useVh ? (int) VOL_VH.getVolatile() : vol;\n"
                + "        return SharedPlainBox.readPlain() + (ignored * 0);\n"
                + "    }\n"
                + "}\n";
        Map<String, String> srcs = new HashMap<>();
        srcs.put("waveo/SharedPlainBox.java", sharedBoxSrc);
        srcs.put("waveo/IsolatedStatic.java", src);
        compileSources(classesDir, srcs);

        ClassLoader sharedParent = loadTransformedClasses(
                classesDir, new String[]{"waveo/SharedPlainBox"}, "full", false, true);
        Class<?> sharedBoxCls = Class.forName("waveo.SharedPlainBox", true, sharedParent);

        ClassLoader l1 = loadTransformedClassesWithParent(
                sharedParent, classesDir, new String[]{"waveo/IsolatedStatic"}, "full", false, true);
        ClassLoader l2 = loadTransformedClassesWithParent(
                sharedParent, classesDir, new String[]{"waveo/IsolatedStatic"}, "full", false, true);
        Class<?> c1 = Class.forName("waveo.IsolatedStatic", true, l1);
        Class<?> c2 = Class.forName("waveo.IsolatedStatic", true, l2);
        assertNotSame(c1, c2);

        // 1) Cross-loader volatile static field access must NOT synthesize a false HB edge
        for (boolean useVh : new boolean[]{false, true}) {
            sharedBoxCls.getMethod("writePlain", int.class).invoke(null, 0);
            c1.getMethod("writeVol", int.class).invoke(null, 0);
            c2.getMethod("writeVol", int.class).invoke(null, 0);
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("ojvm03-vol-" + useVh), 1L);
            cfg.detectRaces = true;
            RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                java.util.concurrent.atomic.AtomicInteger gate = new java.util.concurrent.atomic.AtomicInteger(0);
                dev.rewind.rt.RewindThread t1 = new dev.rewind.rt.RewindThread(() -> {
                    try {
                        c1.getMethod("publishSharedPlain", int.class, boolean.class).invoke(null, 1, useVh);
                    } catch (Exception e) {
                        throw new AssertionError(e);
                    }
                    gate.setOpaque(1);
                });
                dev.rewind.rt.RewindThread t2 = new dev.rewind.rt.RewindThread(() -> {
                    while (gate.getOpaque() == 0) RewindHooks.threadYield("WaveOJvmFixesTest.java", 1);
                    try {
                        c2.getMethod("consumeSharedPlain", boolean.class).invoke(null, useVh);
                    } catch (Exception e) {
                        throw new AssertionError(e);
                    }
                });
                t1.start(); t2.start();
                RewindHooks.threadJoin(t1, "WaveOJvmFixesTest.java", 2);
                RewindHooks.threadJoin(t2, "WaveOJvmFixesTest.java", 3);
            });
            assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : "");
            assertTrue(hasRaceOn(cfg.runDir, "SharedPlainBox#plain"),
                    "Volatile write in loader1 and read in loader2 (useVh=" + useVh
                            + ") must NOT alias and suppress race on SharedPlainBox.plain");
        }

        // 2) Cross-loader plain static writes must NOT race or leak stale values across loaders
        for (long seed = 1L; seed <= 12L; seed++) {
            c1.getMethod("writePlain", int.class).invoke(null, 0);
            c2.getMethod("writePlain", int.class).invoke(null, 0);
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("ojvm03-plain-" + seed), seed);
            cfg.detectRaces = true;
            cfg.staleReads = true;
            int[] observed = new int[2];
            RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                dev.rewind.rt.RewindThread t1 = new dev.rewind.rt.RewindThread(() -> {
                    try {
                        c1.getMethod("writePlain", int.class).invoke(null, 111);
                        c1.getMethod("writePlainVh", int.class).invoke(null, 222);
                    } catch (Exception e) {
                        throw new AssertionError(e);
                    }
                });
                dev.rewind.rt.RewindThread t2 = new dev.rewind.rt.RewindThread(() -> {
                    try {
                        observed[0] = (Integer) c2.getMethod("readPlain").invoke(null);
                        observed[1] = (Integer) c2.getMethod("readPlainVh").invoke(null);
                    } catch (Exception e) {
                        throw new AssertionError(e);
                    }
                });
                t1.start(); t2.start();
                RewindHooks.threadJoin(t1, "WaveOJvmFixesTest.java", 4);
                RewindHooks.threadJoin(t2, "WaveOJvmFixesTest.java", 5);
            });
            assertEquals("pass", res.status);
            assertEquals(0, observed[0], "Loader2 plain static read leaked value from Loader1 (seed " + seed + ")");
            assertEquals(0, observed[1], "Loader2 static VarHandle read leaked value from Loader1 (seed " + seed + ")");
            assertFalse(hasRaceOn(cfg.runDir, "IsolatedStatic#plain"),
                    "Loader1 and Loader2 distinct static fields must NOT report cross-loader race (seed " + seed + ")");
        }

        // 3) Legacy pre-V1_5 (< V1_5) classfile loader-sensitive fallback
        String legacyInternal = "waveo/LegacyStatic";
        byte[] legacyRaw = buildLegacyV14StaticBytes(legacyInternal, "waveo/SharedPlainBox");
        Map<String, byte[]> raw1 = Collections.singletonMap(legacyInternal + ".class", legacyRaw);
        Map<String, byte[]> trans1 = new HashMap<>();
        MapResourceClassLoader legL1 = new MapResourceClassLoader(sharedParent, raw1, trans1);
        trans1.put(legacyInternal, transformWithLoader(legL1, legacyInternal, legacyRaw, "full", false, false));

        Map<String, byte[]> raw2 = Collections.singletonMap(legacyInternal + ".class", legacyRaw);
        Map<String, byte[]> trans2 = new HashMap<>();
        MapResourceClassLoader legL2 = new MapResourceClassLoader(sharedParent, raw2, trans2);
        trans2.put(legacyInternal, transformWithLoader(legL2, legacyInternal, legacyRaw, "full", false, false));

        Class<?> legC1 = Class.forName(legacyInternal.replace('/', '.'), true, legL1);
        Class<?> legC2 = Class.forName(legacyInternal.replace('/', '.'), true, legL2);
        {
            sharedBoxCls.getMethod("writePlain", int.class).invoke(null, 0);
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("ojvm03-legacy"), 1L);
            cfg.detectRaces = true;
            RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                java.util.concurrent.atomic.AtomicInteger gate = new java.util.concurrent.atomic.AtomicInteger(0);
                dev.rewind.rt.RewindThread t1 = new dev.rewind.rt.RewindThread(() -> {
                    try {
                        legC1.getMethod("publishShared", int.class).invoke(null, 7);
                    } catch (Exception e) {
                        throw new AssertionError(e);
                    }
                    gate.setOpaque(1);
                });
                dev.rewind.rt.RewindThread t2 = new dev.rewind.rt.RewindThread(() -> {
                    while (gate.getOpaque() == 0) RewindHooks.threadYield("WaveOJvmFixesTest.java", 6);
                    try {
                        legC2.getMethod("consumeShared").invoke(null);
                    } catch (Exception e) {
                        throw new AssertionError(e);
                    }
                });
                t1.start(); t2.start();
                RewindHooks.threadJoin(t1, "WaveOJvmFixesTest.java", 7);
                RewindHooks.threadJoin(t2, "WaveOJvmFixesTest.java", 8);
            });
            assertEquals("pass", res.status);
            assertTrue(hasRaceOn(cfg.runDir, "SharedPlainBox#plain"),
                    "Legacy V1_4 static volatile across loaders must NOT create false HB edge");
        }

        // 4) Weak-reference cleanup: scheduler maps must not pin disposed class loaders even while session is active
        RewindScheduler.SessionConfig gcCfg = baseConfig(dir.resolve("ojvm03-gc"), 1L);
        gcCfg.detectRaces = true;
        gcCfg.staleReads = true;
        RewindScheduler gcSched = RewindScheduler.startSession(gcCfg);
        Throwable gcErr = null;
        try {
            WeakReference<ClassLoader> loaderRef = exerciseTemporaryLoaderDuringActiveSession(sharedParent, classesDir);
            for (int i = 0; i < 12 && loaderRef.get() != null; i++) {
                System.gc();
                Thread.sleep(25);
            }
            assertNull(loaderRef.get(), "Active RewindScheduler maps must not strongly pin unloaded class loaders");
        } catch (Throwable t) {
            gcErr = t;
        } finally {
            RewindScheduler.SessionResult gcRes = gcSched.endSession(gcErr);
            assertEquals("pass", gcRes.status, () -> gcRes.failure != null ? gcRes.failure.message : "");
        }
    }

    private WeakReference<ClassLoader> exerciseTemporaryLoaderDuringActiveSession(
            ClassLoader parent, Path classesDir) throws Throwable {
        ClassLoader tmpLoader = loadTransformedClassesWithParent(
                parent, classesDir, new String[]{"waveo/IsolatedStatic"}, "full", false, true);
        Class<?> tmpCls = Class.forName("waveo.IsolatedStatic", true, tmpLoader);
        tmpCls.getMethod("writeVol", int.class).invoke(null, 1);
        tmpCls.getMethod("writePlain", int.class).invoke(null, 2);
        tmpCls.getMethod("writePlainVh", int.class).invoke(null, 3);
        tmpCls.getMethod("readVol").invoke(null);
        tmpCls.getMethod("readPlain").invoke(null);
        tmpCls.getMethod("readPlainVh").invoke(null);
        return new WeakReference<>(tmpLoader);
    }

    private static byte[] buildLegacyV14StaticBytes(String internal, String sharedBoxInternal) {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_MAXS);
        cw.visit(Opcodes.V1_4, Opcodes.ACC_PUBLIC, internal, null, "java/lang/Object", null);
        cw.visitField(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC | Opcodes.ACC_VOLATILE,
                "vol", "I", null, null).visitEnd();

        MethodVisitor w = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "publishShared", "(I)V", null, null);
        w.visitCode();
        w.visitVarInsn(Opcodes.ILOAD, 0);
        w.visitMethodInsn(Opcodes.INVOKESTATIC, sharedBoxInternal, "writePlain", "(I)V", false);
        w.visitInsn(Opcodes.ICONST_1);
        w.visitFieldInsn(Opcodes.PUTSTATIC, internal, "vol", "I");
        w.visitInsn(Opcodes.RETURN);
        w.visitMaxs(1, 1);
        w.visitEnd();

        MethodVisitor r = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "consumeShared", "()I", null, null);
        r.visitCode();
        r.visitFieldInsn(Opcodes.GETSTATIC, internal, "vol", "I");
        r.visitInsn(Opcodes.POP);
        r.visitMethodInsn(Opcodes.INVOKESTATIC, sharedBoxInternal, "readPlain", "()I", false);
        r.visitInsn(Opcodes.IRETURN);
        r.visitMaxs(1, 0);
        r.visitEnd();

        cw.visitEnd();
        return cw.toByteArray();
    }

    // -------------------------------------------------------------------------
    // 4. O-JVM-04: AtomicStampedReference & AtomicMarkableReference methods
    // -------------------------------------------------------------------------

    @Test
    void atomicStampedAndMarkableReferenceTrackReadOnlyAndConditionalRmw(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-ojvm04");
        String src = ""
                + "package waveo;\n"
                + "import java.util.concurrent.atomic.AtomicInteger;\n"
                + "import java.util.concurrent.atomic.AtomicMarkableReference;\n"
                + "import java.util.concurrent.atomic.AtomicStampedReference;\n"
                + "public class StampedMarkableTarget {\n"
                + "    public int plainData = 0;\n"
                + "    public final AtomicStampedReference<String> stamped = new AtomicStampedReference<>(\"init\", 0);\n"
                + "    public final AtomicMarkableReference<String> markable = new AtomicMarkableReference<>(\"init\", false);\n"
                + "\n"
                + "    public int stampedSync(String mode) throws InterruptedException {\n"
                + "        final int[] out = new int[1];\n"
                + "        final AtomicInteger gate = new AtomicInteger(0);\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            plainData = 10;\n"
                + "            if (\"set_getRef\".equals(mode) || \"set_getStamp\".equals(mode)) {\n"
                + "                stamped.set(\"next\", 1);\n"
                + "            } else if (\"attemptStamp_ok\".equals(mode)) {\n"
                + "                stamped.attemptStamp(\"init\", 1);\n"
                + "            } else if (\"attemptStamp_fail\".equals(mode)) {\n"
                + "                stamped.attemptStamp(\"wrong\", 1);\n"
                + "            } else {\n"
                + "                stamped.getStamp();\n"
                + "            }\n"
                + "            gate.setOpaque(1);\n"
                + "        });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            while (gate.getOpaque() == 0) Thread.yield();\n"
                + "            if (\"set_getRef\".equals(mode) || \"readonly_getRef\".equals(mode)) {\n"
                + "                if (stamped.getReference() == null) throw new AssertionError();\n"
                + "            } else {\n"
                + "                if (stamped.getStamp() < 0) throw new AssertionError();\n"
                + "            }\n"
                + "            out[0] = plainData;\n"
                + "        });\n"
                + "        t1.start(); t2.start();\n"
                + "        t1.join(); t2.join();\n"
                + "        return out[0];\n"
                + "    }\n"
                + "    public int markableSync(String mode) throws InterruptedException {\n"
                + "        final int[] out = new int[1];\n"
                + "        final AtomicInteger gate = new AtomicInteger(0);\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            plainData = 20;\n"
                + "            if (\"set_getRef\".equals(mode) || \"set_isMarked\".equals(mode)) {\n"
                + "                markable.set(\"next\", true);\n"
                + "            } else if (\"attemptMark_ok\".equals(mode)) {\n"
                + "                markable.attemptMark(\"init\", true);\n"
                + "            } else if (\"attemptMark_fail\".equals(mode)) {\n"
                + "                markable.attemptMark(\"wrong\", true);\n"
                + "            } else {\n"
                + "                markable.isMarked();\n"
                + "            }\n"
                + "            gate.setOpaque(1);\n"
                + "        });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            while (gate.getOpaque() == 0) Thread.yield();\n"
                + "            if (\"set_getRef\".equals(mode) || \"readonly_getRef\".equals(mode)) {\n"
                + "                if (markable.getReference() == null) throw new AssertionError();\n"
                + "            } else {\n"
                + "                markable.isMarked();\n"
                + "            }\n"
                + "            out[0] = plainData;\n"
                + "        });\n"
                + "        t1.start(); t2.start();\n"
                + "        t1.join(); t2.join();\n"
                + "        return out[0];\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Collections.singletonMap("waveo/StampedMarkableTarget.java", src));
        ClassLoader loader = loadTransformedClasses(
                classesDir, new String[]{"waveo/StampedMarkableTarget"}, "full", false, false);
        Class<?> cls = Class.forName("waveo.StampedMarkableTarget", true, loader);

        String[][] stampedCases = {
                {"set_getRef", "false"},
                {"set_getStamp", "false"},
                {"attemptStamp_ok", "false"},
                {"attemptStamp_fail", "true"},
                {"readonly_getRef", "true"},
                {"readonly_getStamp", "true"}
        };
        for (String[] tc : stampedCases) {
            String mode = tc[0];
            boolean expectRace = Boolean.parseBoolean(tc[1]);
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("ojvm04-stamped-" + mode), 1L);
            cfg.detectRaces = true;
            RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                cls.getMethod("stampedSync", String.class).invoke(inst, mode);
            });
            assertEquals("pass", res.status);
            assertEquals(expectRace, hasRaceOn(cfg.runDir, "plainData"),
                    "AtomicStampedReference mode=" + mode + " expectRace=" + expectRace);
        }

        String[][] markableCases = {
                {"set_getRef", "false"},
                {"set_isMarked", "false"},
                {"attemptMark_ok", "false"},
                {"attemptMark_fail", "true"},
                {"readonly_getRef", "true"},
                {"readonly_isMarked", "true"}
        };
        for (String[] tc : markableCases) {
            String mode = tc[0];
            boolean expectRace = Boolean.parseBoolean(tc[1]);
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("ojvm04-markable-" + mode), 1L);
            cfg.detectRaces = true;
            RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                cls.getMethod("markableSync", String.class).invoke(inst, mode);
            });
            assertEquals("pass", res.status);
            assertEquals(expectRace, hasRaceOn(cfg.runDir, "plainData"),
                    "AtomicMarkableReference mode=" + mode + " expectRace=" + expectRace);
        }
    }

    // -------------------------------------------------------------------------
    // 5. O-JVM-05: VarHandle.toMethodHandle & varHandle[Exact]Invoker HB/race
    // -------------------------------------------------------------------------

    @Test
    void varHandleToMethodHandleAndInvokersTrackHbRacesAndPreserveTypesAndExceptions(@TempDir Path dir)
            throws Throwable {
        Path classesDir = dir.resolve("classes-ojvm05");
        String src = ""
                + "package waveo;\n"
                + "import java.lang.invoke.MethodHandle;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.MethodType;\n"
                + "import java.lang.invoke.VarHandle;\n"
                + "import java.lang.invoke.WrongMethodTypeException;\n"
                + "import java.util.concurrent.atomic.AtomicInteger;\n"
                + "import java.util.function.BiFunction;\n"
                + "import java.util.function.Function;\n"
                + "public class VhMethodHandleTarget {\n"
                + "    private static final VarHandle INST_VH;\n"
                + "    private static final VarHandle STR_VH;\n"
                + "    private static final VarHandle ARR_VH;\n"
                + "    static {\n"
                + "        try {\n"
                + "            MethodHandles.Lookup l = MethodHandles.lookup();\n"
                + "            INST_VH = l.findVarHandle(VhMethodHandleTarget.class, \"slot\", int.class);\n"
                + "            STR_VH = l.findVarHandle(VhMethodHandleTarget.class, \"strSlot\", String.class);\n"
                + "            ARR_VH = MethodHandles.arrayElementVarHandle(int[].class);\n"
                + "        } catch (Exception e) { throw new AssertionError(e); }\n"
                + "    }\n"
                + "    public int slot = 0;\n"
                + "    public String strSlot = \"init\";\n"
                + "    public int plainData = 0;\n"
                + "    public final int[] arr = new int[4];\n"
                + "\n"
                + "    public int toMethodHandleReleaseAcquire(boolean useMethodRef) throws Throwable {\n"
                + "        final int[] out = new int[1];\n"
                + "        final AtomicInteger gate = new AtomicInteger(0);\n"
                + "        MethodHandle setRel;\n"
                + "        MethodHandle getAcq;\n"
                + "        if (useMethodRef) {\n"
                + "            Function<VarHandle.AccessMode, MethodHandle> fn = INST_VH::toMethodHandle;\n"
                + "            setRel = fn.apply(VarHandle.AccessMode.SET_RELEASE);\n"
                + "            getAcq = fn.apply(VarHandle.AccessMode.GET_ACQUIRE);\n"
                + "        } else {\n"
                + "            setRel = INST_VH.toMethodHandle(VarHandle.AccessMode.SET_RELEASE);\n"
                + "            getAcq = INST_VH.toMethodHandle(VarHandle.AccessMode.GET_ACQUIRE);\n"
                + "        }\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            plainData = 101;\n"
                + "            try { setRel.invokeExact(this, 1); } catch (Throwable t) { throw new AssertionError(t); }\n"
                + "            gate.setOpaque(1);\n"
                + "        });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            while (gate.getOpaque() == 0) Thread.yield();\n"
                + "            try { int ignored = (int) getAcq.invokeExact(this); } catch (Throwable t) { throw new AssertionError(t); }\n"
                + "            out[0] = plainData;\n"
                + "        });\n"
                + "        t1.start(); t2.start(); t1.join(); t2.join();\n"
                + "        return out[0];\n"
                + "    }\n"
                + "    public int toMethodHandlePlainRace() throws Throwable {\n"
                + "        final int[] out = new int[1];\n"
                + "        final AtomicInteger gate = new AtomicInteger(0);\n"
                + "        MethodHandle setPlain = INST_VH.toMethodHandle(VarHandle.AccessMode.SET);\n"
                + "        MethodHandle getPlain = INST_VH.toMethodHandle(VarHandle.AccessMode.GET);\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            plainData = 202;\n"
                + "            try { setPlain.invokeExact(this, 2); } catch (Throwable t) { throw new AssertionError(t); }\n"
                + "            gate.setOpaque(1);\n"
                + "        });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            while (gate.getOpaque() == 0) Thread.yield();\n"
                + "            try { int ignored = (int) getPlain.invokeExact(this); } catch (Throwable t) { throw new AssertionError(t); }\n"
                + "            out[0] = plainData;\n"
                + "        });\n"
                + "        t1.start(); t2.start(); t1.join(); t2.join();\n"
                + "        return out[0];\n"
                + "    }\n"
                + "    public int toMethodHandleStaleRead(boolean useInvoker) throws Throwable {\n"
                + "        final AtomicInteger gate = new AtomicInteger(0);\n"
                + "        MethodHandle setPlain;\n"
                + "        MethodHandle getPlain;\n"
                + "        if (useInvoker) {\n"
                + "            setPlain = MethodHandles.varHandleInvoker(\n"
                + "                    VarHandle.AccessMode.SET,\n"
                + "                    MethodType.methodType(void.class, VhMethodHandleTarget.class, int.class));\n"
                + "            getPlain = MethodHandles.varHandleInvoker(\n"
                + "                    VarHandle.AccessMode.GET,\n"
                + "                    MethodType.methodType(int.class, VhMethodHandleTarget.class));\n"
                + "        } else {\n"
                + "            setPlain = INST_VH.toMethodHandle(VarHandle.AccessMode.SET);\n"
                + "            getPlain = INST_VH.toMethodHandle(VarHandle.AccessMode.GET);\n"
                + "        }\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            try {\n"
                + "                if (useInvoker) {\n"
                + "                    setPlain.invokeExact(INST_VH, this, 1);\n"
                + "                    setPlain.invokeExact(INST_VH, this, 2);\n"
                + "                } else {\n"
                + "                    setPlain.invokeExact(this, 1);\n"
                + "                    setPlain.invokeExact(this, 2);\n"
                + "                }\n"
                + "                gate.setOpaque(1);\n"
                + "            } catch (Throwable t) { throw new AssertionError(t); }\n"
                + "        });\n"
                + "        t1.start();\n"
                + "        while (gate.getOpaque() == 0) Thread.yield();\n"
                + "        int got = useInvoker ? (int) getPlain.invokeExact(INST_VH, this) : (int) getPlain.invokeExact(this);\n"
                + "        t1.join();\n"
                + "        return got;\n"
                + "    }\n"
                + "    public int toMethodHandleCasConditional(boolean succeed) throws Throwable {\n"
                + "        final int[] out = new int[1];\n"
                + "        final AtomicInteger gate = new AtomicInteger(0);\n"
                + "        MethodHandle cas = INST_VH.toMethodHandle(VarHandle.AccessMode.COMPARE_AND_SET);\n"
                + "        MethodHandle getVol = INST_VH.toMethodHandle(VarHandle.AccessMode.GET_VOLATILE);\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            plainData = 303;\n"
                + "            try {\n"
                + "                boolean ok = (boolean) cas.invokeExact(this, succeed ? 0 : 999, 5);\n"
                + "                if (ok != succeed) throw new AssertionError();\n"
                + "            } catch (Throwable t) { throw new AssertionError(t); }\n"
                + "            gate.setOpaque(1);\n"
                + "        });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            while (gate.getOpaque() == 0) Thread.yield();\n"
                + "            try { int ignored = (int) getVol.invokeExact(this); } catch (Throwable t) { throw new AssertionError(t); }\n"
                + "            out[0] = plainData;\n"
                + "        });\n"
                + "        t1.start(); t2.start(); t1.join(); t2.join();\n"
                + "        return out[0];\n"
                + "    }\n"
                + "    public int varHandleInvokerReleaseAcquire(boolean exact, boolean lookupForm) throws Throwable {\n"
                + "        final int[] out = new int[1];\n"
                + "        final AtomicInteger gate = new AtomicInteger(0);\n"
                + "        MethodType setT = MethodType.methodType(void.class, VhMethodHandleTarget.class, int.class);\n"
                + "        MethodType getT = MethodType.methodType(int.class, VhMethodHandleTarget.class);\n"
                + "        MethodHandle setInv;\n"
                + "        MethodHandle getInv;\n"
                + "        if (lookupForm) {\n"
                + "            MethodHandles.Lookup l = MethodHandles.lookup();\n"
                + "            setInv = l.findVirtual(VarHandle.class, \"setRelease\", setT);\n"
                + "            getInv = l.findVirtual(VarHandle.class, \"getAcquire\", getT);\n"
                + "        } else if (exact) {\n"
                + "            BiFunction<VarHandle.AccessMode, MethodType, MethodHandle> fn = MethodHandles::varHandleExactInvoker;\n"
                + "            setInv = fn.apply(VarHandle.AccessMode.SET_RELEASE, setT);\n"
                + "            getInv = fn.apply(VarHandle.AccessMode.GET_ACQUIRE, getT);\n"
                + "        } else {\n"
                + "            setInv = MethodHandles.varHandleInvoker(VarHandle.AccessMode.SET_RELEASE, setT);\n"
                + "            getInv = MethodHandles.varHandleInvoker(VarHandle.AccessMode.GET_ACQUIRE, getT);\n"
                + "        }\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            plainData = 404;\n"
                + "            try { setInv.invokeExact(INST_VH, this, 9); } catch (Throwable t) { throw new AssertionError(t); }\n"
                + "            gate.setOpaque(1);\n"
                + "        });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            while (gate.getOpaque() == 0) Thread.yield();\n"
                + "            try { int ignored = (int) getInv.invokeExact(INST_VH, this); } catch (Throwable t) { throw new AssertionError(t); }\n"
                + "            out[0] = plainData;\n"
                + "        });\n"
                + "        t1.start(); t2.start(); t1.join(); t2.join();\n"
                + "        return out[0];\n"
                + "    }\n"
                + "    public int arrayElementInvokerIsolation(boolean sameIndex) throws Throwable {\n"
                + "        final int[] out = new int[1];\n"
                + "        final AtomicInteger gate = new AtomicInteger(0);\n"
                + "        MethodHandle arrSetRel = ARR_VH.toMethodHandle(VarHandle.AccessMode.SET_RELEASE);\n"
                + "        MethodHandle arrGetAcq = MethodHandles.varHandleInvoker(\n"
                + "                VarHandle.AccessMode.GET_ACQUIRE,\n"
                + "                MethodType.methodType(int.class, int[].class, int.class));\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            plainData = 505;\n"
                + "            try { arrSetRel.invokeExact(arr, 0, 1); } catch (Throwable t) { throw new AssertionError(t); }\n"
                + "            gate.setOpaque(1);\n"
                + "        });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            while (gate.getOpaque() == 0) Thread.yield();\n"
                + "            try {\n"
                + "                int ignored = (int) arrGetAcq.invokeExact(ARR_VH, arr, sameIndex ? 0 : 1);\n"
                + "            } catch (Throwable t) { throw new AssertionError(t); }\n"
                + "            out[0] = plainData;\n"
                + "        });\n"
                + "        t1.start(); t2.start(); t1.join(); t2.join();\n"
                + "        return out[0];\n"
                + "    }\n"
                + "    public String checkTypesAndExceptions() throws Throwable {\n"
                + "        MethodHandle tmhSet = INST_VH.toMethodHandle(VarHandle.AccessMode.SET);\n"
                + "        if (!tmhSet.type().equals(MethodType.methodType(void.class, VhMethodHandleTarget.class, int.class))) {\n"
                + "            return \"bad_tmh_type:\" + tmhSet.type();\n"
                + "        }\n"
                + "        MethodHandle exactInv = MethodHandles.varHandleExactInvoker(\n"
                + "                VarHandle.AccessMode.SET,\n"
                + "                MethodType.methodType(void.class, VhMethodHandleTarget.class, Object.class));\n"
                + "        if (!exactInv.type().equals(MethodType.methodType(void.class, VarHandle.class, VhMethodHandleTarget.class, Object.class))) {\n"
                + "            return \"bad_inv_type:\" + exactInv.type();\n"
                + "        }\n"
                + "        try {\n"
                + "            exactInv.invoke(INST_VH, this, Integer.valueOf(7));\n"
                + "            return \"expected_wmte\";\n"
                + "        } catch (WrongMethodTypeException expected) {\n"
                + "        }\n"
                + "        try {\n"
                + "            MethodHandle badAdd = STR_VH.toMethodHandle(VarHandle.AccessMode.GET_AND_ADD);\n"
                + "            String ignored = (String) badAdd.invokeExact(this, \"x\");\n"
                + "            return \"expected_uoe\";\n"
                + "        } catch (UnsupportedOperationException expected) {\n"
                + "        }\n"
                + "        try {\n"
                + "            tmhSet.invokeExact((VhMethodHandleTarget) null, 5);\n"
                + "            return \"expected_npe\";\n"
                + "        } catch (NullPointerException expected) {\n"
                + "        }\n"
                + "        return \"ok\";\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Collections.singletonMap("waveo/VhMethodHandleTarget.java", src));
        ClassLoader loader = loadTransformedClasses(
                classesDir, new String[]{"waveo/VhMethodHandleTarget"}, "full", false, true);
        Class<?> cls = Class.forName("waveo.VhMethodHandleTarget", true, loader);

        // 1) toMethodHandle SET_RELEASE -> GET_ACQUIRE synchronizes (direct and method ref)
        for (boolean methodRef : new boolean[]{false, true}) {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("ojvm05-tmh-ra-" + methodRef), 1L);
            cfg.detectRaces = true;
            RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                assertEquals(101, cls.getMethod("toMethodHandleReleaseAcquire", boolean.class).invoke(inst, methodRef));
            });
            assertEquals("pass", res.status);
            assertFalse(hasRaceOn(cfg.runDir, "plainData"),
                    "VarHandle.toMethodHandle SET_RELEASE/GET_ACQUIRE must synchronize (methodRef=" + methodRef + ")");
        }

        // 2) toMethodHandle SET_PLAIN -> GET_PLAIN detects race AND stale reads work
        {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("ojvm05-tmh-plain"), 1L);
            cfg.detectRaces = true;
            RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                cls.getMethod("toMethodHandlePlainRace").invoke(inst);
            });
            assertEquals("pass", res.status);
            assertTrue(hasRaceOn(cfg.runDir, "plainData"),
                    "VarHandle.toMethodHandle SET_PLAIN/GET_PLAIN must report race on plainData");
            assertTrue(hasRaceOn(cfg.runDir, "VhMethodHandleTarget#slot"),
                    "VarHandle.toMethodHandle SET_PLAIN/GET_PLAIN must report race on slot");
        }
        for (boolean useInvoker : new boolean[]{false, true}) {
            int staleCount = 0;
            for (long seed = 1L; seed <= 16L; seed++) {
                RewindScheduler.SessionConfig cfg = baseConfig(
                        dir.resolve("ojvm05-tmh-stale-" + useInvoker + "-" + seed), seed);
                cfg.staleReads = true;
                int[] got = new int[1];
                RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                    Object inst = cls.getConstructor().newInstance();
                    got[0] = (Integer) cls.getMethod("toMethodHandleStaleRead", boolean.class)
                            .invoke(inst, useInvoker);
                });
                assertEquals("pass", res.status);
                assertTrue(got[0] == 0 || got[0] == 1 || got[0] == 2);
                staleCount += eventsWithOp(cfg.runDir, "chaos.stale_read").size();
            }
            assertTrue(staleCount > 0,
                    "VarHandle GET/SET must participate in stale-read tracking (useInvoker=" + useInvoker + ")");
        }

        // 3) toMethodHandle COMPARE_AND_SET: succeeded synchronizes, failed does NOT
        for (boolean succeed : new boolean[]{true, false}) {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("ojvm05-tmh-cas-" + succeed), 1L);
            cfg.detectRaces = true;
            RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                cls.getMethod("toMethodHandleCasConditional", boolean.class).invoke(inst, succeed);
            });
            assertEquals("pass", res.status);
            assertEquals(!succeed, hasRaceOn(cfg.runDir, "plainData"),
                    "toMethodHandle COMPARE_AND_SET succeed=" + succeed);
        }

        // 4) varHandleInvoker / varHandleExactInvoker / Lookup.findVirtual synchronize
        for (int mode = 0; mode < 3; mode++) {
            boolean exact = mode == 1;
            boolean lookupForm = mode == 2;
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("ojvm05-inv-" + mode), 1L);
            cfg.detectRaces = true;
            RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                assertEquals(404, cls.getMethod("varHandleInvokerReleaseAcquire", boolean.class, boolean.class)
                        .invoke(inst, exact, lookupForm));
            });
            assertEquals("pass", res.status);
            assertFalse(hasRaceOn(cfg.runDir, "plainData"),
                    "varHandleInvoker/findVirtual SET_RELEASE/GET_ACQUIRE must synchronize (mode=" + mode + ")");
        }

        // 5) Array element VarHandle via toMethodHandle + varHandleInvoker keeps element isolation
        for (boolean sameIdx : new boolean[]{true, false}) {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("ojvm05-arr-" + sameIdx), 1L);
            cfg.detectRaces = true;
            RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                cls.getMethod("arrayElementInvokerIsolation", boolean.class).invoke(inst, sameIdx);
            });
            assertEquals("pass", res.status);
            assertEquals(!sameIdx, hasRaceOn(cfg.runDir, "plainData"),
                    "Array element VarHandle MH sameIndex=" + sameIdx);
        }

        // 6) Exact MethodType and exception semantics preserved
        {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("ojvm05-ex"), 1L);
            cfg.detectRaces = true;
            cfg.staleReads = true;
            String[] status = new String[1];
            RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                status[0] = (String) cls.getMethod("checkTypesAndExceptions").invoke(inst);
            });
            assertEquals("pass", res.status);
            assertEquals("ok", status[0]);
            assertEquals(0, cls.getField("slot").getInt(cls.getConstructor().newInstance()));
        }
    }

    // -------------------------------------------------------------------------
    // Helpers
    // -------------------------------------------------------------------------

    private static boolean hasRaceOn(Path runDir, String fieldFragment) throws Exception {
        for (CanonicalEvent ev : eventsWithOp(runDir, "diag.data_race")) {
            if ((ev.res != null && ev.res.contains(fieldFragment))
                    || (ev.detail != null && ev.detail.contains(fieldFragment))) {
                return true;
            }
        }
        return false;
    }

    private static List<CanonicalEvent> eventsWithOp(Path runDir, String op) throws Exception {
        List<CanonicalEvent> out = new ArrayList<>();
        for (CanonicalEvent ev : EventLog.readAll(runDir.resolve("events.jsonl"))) {
            if (op.equals(ev.op)) {
                out.add(ev);
            }
        }
        return out;
    }

    private static ClassLoader loadTransformedClasses(
            Path classesDir,
            String[] internalNames,
            String granularity,
            boolean staticUndoLog,
            boolean staleReads
    ) throws IOException {
        return loadTransformedClassesWithParent(
                WaveOJvmFixesTest.class.getClassLoader(),
                classesDir, internalNames, granularity, staticUndoLog, staleReads);
    }

    private static ClassLoader loadTransformedClassesWithParent(
            ClassLoader parent,
            Path classesDir,
            String[] internalNames,
            String granularity,
            boolean staticUndoLog,
            boolean staleReads
    ) throws IOException {
        Map<String, byte[]> rawMap = new HashMap<>();
        Map<String, byte[]> transMap = new HashMap<>();
        MapResourceClassLoader loader = new MapResourceClassLoader(
                parent, rawMap, transMap);
        for (String internal : internalNames) {
            rawMap.put(internal + ".class", Files.readAllBytes(classesDir.resolve(internal + ".class")));
        }
        for (String internal : internalNames) {
            transMap.put(internal, transformWithLoader(
                    loader, internal, rawMap.get(internal + ".class"), granularity, staticUndoLog, staleReads));
        }
        return loader;
    }

    private static byte[] transformWithLoader(
            ClassLoader loader,
            String internalName,
            byte[] rawBytes,
            String granularity,
            boolean staticUndoLog,
            boolean staleReads
    ) {
        String oldUndo = System.setProperty("rewind.staticUndoLog", Boolean.toString(staticUndoLog));
        String oldGran = System.setProperty("rewind.granularity", granularity);
        String oldStale = System.setProperty("rewind.staleReads", Boolean.toString(staleReads));
        String oldCache = System.setProperty("rewind.bytecodeCache", "false");
        try {
            byte[] transformed = new RewindClassTransformer(Collections.emptySet(), "", "")
                    .transform(loader, internalName, null, null, rawBytes);
            return transformed != null ? transformed : rawBytes;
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

    private static Process startWarmServer(
            Path tempDir, Path classesDir, boolean staticUndoLog, Path stderrLog, long teardownJoinMs)
            throws Exception {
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
        pb.environment().put("REWIND_PARENT_PID", Long.toString(ProcessHandle.current().pid()));
        return pb.start();
    }

    private static String buildRunRequest(
            String requestId,
            String runId,
            Path runDir,
            long seed,
            String target,
            String targetKind,
            String extraConfigFields) {
        return "{"
                + "\"op\":\"run\","
                + "\"requestId\":\"" + escapeJson(requestId) + "\","
                + "\"config\":{"
                + "\"runId\":\"" + escapeJson(runId) + "\","
                + "\"runDir\":\"" + escapeJson(runDir.toAbsolutePath().toString()) + "\","
                + "\"mode\":\"run\",\"strategy\":\"pct\",\"seed\":" + seed + ",\"depth\":3,\"maxSteps\":5000,"
                + "\"target\":\"" + escapeJson(target) + "\",\"targetKind\":\"" + escapeJson(targetKind) + "\""
                + (extraConfigFields != null ? extraConfigFields : "")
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
        Path jarPath = tempDir.resolve("rewind-agent-waveo.jar");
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
