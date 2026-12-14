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
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.net.Authenticator;
import java.net.URI;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Collections;
import java.util.HashMap;
import java.util.HashSet;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.jar.Attributes;
import java.util.jar.JarEntry;
import java.util.jar.JarOutputStream;
import java.util.jar.Manifest;
import java.util.stream.Stream;

import static org.junit.jupiter.api.Assertions.*;

@Timeout(60)
public class WaveNJvmFixesTest {

    private static final String[] PROPS = {
            "rewind.bytecodeCacheDir", "rewind.bytecodeCache", "rewind.jarCacheDir",
            "rewind.granularity", "rewind.staleReads", "rewind.lineSteps", "rewind.staticUndoLog",
            "rewind.classSummaryFile", "rewind.targetBciSet", "rewind.teardownJoinMs",
            "njvm02.prop", "njvm02.bool", "njvm02.int", "njvm02.long", "user.dir"
    };

    private final Map<String, String> savedProps = new HashMap<>();
    private Authenticator savedAuthenticator;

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
            if (!"user.dir".equals(p)) {
                System.clearProperty(p);
            }
        }
        savedAuthenticator = Authenticator.getDefault();
        Thread.interrupted();
        resetState();
    }

    @AfterEach
    void restoreState() {
        Thread.interrupted();
        Authenticator.setDefault(savedAuthenticator);
        RewindHooks.resetAuthenticatorSetDefaultCalled();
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
    // 1. N-JVM-01: Lookup.findVirtual / bind / unreflect / ConstantBootstraps
    // -------------------------------------------------------------------------

    @Test
    void lookupFindVirtualAndConstantBootstrapsGuardStaticVarHandles(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-njvm01");
        String src = ""
                + "package waven;\n"
                + "import java.lang.invoke.ConstantBootstraps;\n"
                + "import java.lang.invoke.MethodHandle;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.MethodType;\n"
                + "import java.lang.invoke.VarHandle;\n"
                + "import java.lang.reflect.Method;\n"
                + "public class LookupVhTarget {\n"
                + "    public static int sx = 10;\n"
                + "    public int ix = 20;\n"
                + "    private static VarHandle staticVh() throws Throwable {\n"
                + "        return MethodHandles.lookup().findStaticVarHandle(LookupVhTarget.class, \"sx\", int.class);\n"
                + "    }\n"
                + "    private static VarHandle instVh() throws Throwable {\n"
                + "        return MethodHandles.lookup().findVarHandle(LookupVhTarget.class, \"ix\", int.class);\n"
                + "    }\n"
                + "    public static void writeStaticViaFindVirtual() throws Throwable {\n"
                + "        MethodHandle mh = MethodHandles.lookup().findVirtual(\n"
                + "                VarHandle.class, \"set\", MethodType.methodType(void.class, int.class));\n"
                + "        mh.invokeExact(staticVh(), 77);\n"
                + "    }\n"
                + "    public static void writeStaticViaFindVirtualAdapted() throws Throwable {\n"
                + "        MethodHandle mh = MethodHandles.lookup().findVirtual(\n"
                + "                VarHandle.class, \"set\", MethodType.methodType(void.class, Object.class));\n"
                + "        mh.invokeExact(staticVh(), (Object) Integer.valueOf(88));\n"
                + "    }\n"
                + "    public static int writeInstanceViaFindVirtual() throws Throwable {\n"
                + "        LookupVhTarget t = new LookupVhTarget();\n"
                + "        MethodHandle mh = MethodHandles.lookup().findVirtual(\n"
                + "                VarHandle.class, \"set\",\n"
                + "                MethodType.methodType(void.class, LookupVhTarget.class, int.class));\n"
                + "        mh.invokeExact(instVh(), t, 99);\n"
                + "        return t.ix;\n"
                + "    }\n"
                + "    public static int readStaticViaFindVirtualGet() throws Throwable {\n"
                + "        MethodHandle mh = MethodHandles.lookup().findVirtual(\n"
                + "                VarHandle.class, \"get\", MethodType.methodType(int.class));\n"
                + "        return (int) mh.invokeExact(staticVh());\n"
                + "    }\n"
                + "    public static void writeStaticViaBind() throws Throwable {\n"
                + "        MethodHandle mh = MethodHandles.lookup().findVirtual(\n"
                + "                VarHandle.class, \"set\", MethodType.methodType(void.class, int.class)).bindTo(staticVh());\n"
                + "        mh.invokeExact(55);\n"
                + "    }\n"
                + "    public static void writeStaticViaBindLookup() throws Throwable {\n"
                + "        MethodHandle bound = MethodHandles.lookup().bind(\n"
                + "                MethodHandles.lookup(), \"findVirtual\",\n"
                + "                MethodType.methodType(MethodHandle.class, Class.class, String.class, MethodType.class));\n"
                + "        MethodHandle setMh = (MethodHandle) bound.invokeExact(\n"
                + "                VarHandle.class, \"set\", MethodType.methodType(void.class, int.class));\n"
                + "        setMh.invokeExact(staticVh(), 58);\n"
                + "    }\n"
                + "    public static void writeStaticViaUnreflectToMethodHandle() throws Throwable {\n"
                + "        Method m = VarHandle.class.getMethod(\"toMethodHandle\", VarHandle.AccessMode.class);\n"
                + "        MethodHandle mh = MethodHandles.lookup().unreflect(m);\n"
                + "        MethodHandle setMh = (MethodHandle) mh.invoke(staticVh(), VarHandle.AccessMode.SET);\n"
                + "        setMh.invokeExact(66);\n"
                + "    }\n"
                + "    public static void writeStaticViaUnreflectInvoker() throws Throwable {\n"
                + "        Method m = MethodHandles.class.getMethod(\n"
                + "                \"varHandleInvoker\", VarHandle.AccessMode.class, MethodType.class);\n"
                + "        MethodHandle mk = MethodHandles.lookup().unreflect(m);\n"
                + "        MethodHandle inv = (MethodHandle) mk.invoke(\n"
                + "                VarHandle.AccessMode.SET, MethodType.methodType(void.class, int.class));\n"
                + "        inv.invokeExact(staticVh(), 67);\n"
                + "    }\n"
                + "    public static void writeStaticViaIndirectFindVirtualToMethodHandle() throws Throwable {\n"
                + "        MethodHandle tmh = MethodHandles.lookup().findVirtual(\n"
                + "                VarHandle.class, \"toMethodHandle\",\n"
                + "                MethodType.methodType(MethodHandle.class, VarHandle.AccessMode.class));\n"
                + "        MethodHandle setMh = (MethodHandle) tmh.invokeExact(staticVh(), VarHandle.AccessMode.SET);\n"
                + "        setMh.invokeExact(44);\n"
                + "    }\n"
                + "    public static void writeStaticViaConstantBootstrapsDirect() {\n"
                + "        VarHandle vh = ConstantBootstraps.staticFieldVarHandle(\n"
                + "                MethodHandles.lookup(), \"sx\", VarHandle.class, LookupVhTarget.class, int.class);\n"
                + "        vh.set(123);\n"
                + "    }\n"
                + "    public static void retireStaticViaDerivedWithInvokeBehavior() throws Throwable {\n"
                + "        MethodHandle wib = MethodHandles.lookup().findVirtual(\n"
                + "                VarHandle.class, \"withInvokeBehavior\", MethodType.methodType(VarHandle.class));\n"
                + "        VarHandle derived = (VarHandle) wib.invokeExact(staticVh());\n"
                + "        derived.set(321);\n"
                + "    }\n"
                + "    public static void metaLookupRetiresStatic() throws Throwable {\n"
                + "        MethodHandles.Lookup l = MethodHandles.lookup();\n"
                + "        MethodHandle fvLookup = l.findVirtual(MethodHandles.Lookup.class, \"findVirtual\",\n"
                + "                MethodType.methodType(MethodHandle.class, Class.class, String.class, MethodType.class));\n"
                + "        MethodHandle setMh = (MethodHandle) fvLookup.invokeExact(\n"
                + "                l, VarHandle.class, \"set\", MethodType.methodType(void.class, int.class));\n"
                + "        setMh.invokeExact(staticVh(), 222);\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Collections.singletonMap("waven/LookupVhTarget.java", src));

        byte[] condyRaw = buildCondyStaticVarHandleBytes("waven/CondyVhTarget");
        Map<String, byte[]> rawMap = new HashMap<>();
        rawMap.put("waven/LookupVhTarget.class", Files.readAllBytes(classesDir.resolve("waven/LookupVhTarget.class")));
        rawMap.put("waven/CondyVhTarget.class", condyRaw);
        Map<String, byte[]> transMap = new HashMap<>();
        MapResourceClassLoader loader = new MapResourceClassLoader(
                WaveNJvmFixesTest.class.getClassLoader(), rawMap, transMap);
        transMap.put("waven/LookupVhTarget", transformWithLoader(
                loader, "waven/LookupVhTarget", rawMap.get("waven/LookupVhTarget.class"), "full", true, false));
        transMap.put("waven/CondyVhTarget", transformWithLoader(
                loader, "waven/CondyVhTarget", condyRaw, "full", true, false));

        Class<?> cls = Class.forName("waven.LookupVhTarget", true, loader);

        // Lookup.findVirtual(VarHandle.class, "set", ...) on static VarHandle retires
        RewindStaticUndoLog.beginEpoch();
        cls.getMethod("writeStaticViaFindVirtual").invoke(null);
        assertEquals(77, cls.getField("sx").getInt(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch());
        assertTrue(RewindStaticUndoLog.getRetireReason().contains("varhandle_invoker"));
        cls.getField("sx").setInt(null, 10);

        // Adapted Object signature via Lookup.findVirtual(VarHandle.class, "set", (Object)V) also retires
        RewindStaticUndoLog.beginEpoch();
        cls.getMethod("writeStaticViaFindVirtualAdapted").invoke(null);
        assertEquals(88, cls.getField("sx").getInt(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch());
        cls.getField("sx").setInt(null, 10);

        // Lookup.findVirtual.bindTo, Lookup.bind on Lookup, & Lookup.unreflect on VarHandle.set retire static VarHandles
        RewindStaticUndoLog.beginEpoch();
        cls.getMethod("writeStaticViaBind").invoke(null);
        assertEquals(55, cls.getField("sx").getInt(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch());
        cls.getField("sx").setInt(null, 10);

        RewindStaticUndoLog.beginEpoch();
        cls.getMethod("writeStaticViaBindLookup").invoke(null);
        assertEquals(58, cls.getField("sx").getInt(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch());
        cls.getField("sx").setInt(null, 10);

        RewindStaticUndoLog.beginEpoch();
        cls.getMethod("writeStaticViaUnreflectToMethodHandle").invoke(null);
        assertEquals(66, cls.getField("sx").getInt(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch());
        assertTrue(RewindStaticUndoLog.getRetireReason().contains("varhandle_to_methodhandle"));
        cls.getField("sx").setInt(null, 10);

        RewindStaticUndoLog.beginEpoch();
        cls.getMethod("writeStaticViaUnreflectInvoker").invoke(null);
        assertEquals(67, cls.getField("sx").getInt(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch());
        assertTrue(RewindStaticUndoLog.getRetireReason().contains("varhandle_invoker"));
        cls.getField("sx").setInt(null, 10);

        // Lookup.findVirtual(VarHandle.class, "toMethodHandle", ...) & meta Lookup.findVirtual retire
        RewindStaticUndoLog.beginEpoch();
        cls.getMethod("writeStaticViaIndirectFindVirtualToMethodHandle").invoke(null);
        assertEquals(44, cls.getField("sx").getInt(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch());
        assertTrue(RewindStaticUndoLog.getRetireReason().contains("varhandle_to_methodhandle"));
        cls.getField("sx").setInt(null, 10);

        RewindStaticUndoLog.beginEpoch();
        cls.getMethod("metaLookupRetiresStatic").invoke(null);
        assertEquals(222, cls.getField("sx").getInt(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch());
        cls.getField("sx").setInt(null, 10);

        // Non-mutating get on static, or set on instance field, or registered ConstantBootstraps / derived do NOT retire
        RewindStaticUndoLog.beginEpoch();
        assertEquals(10, cls.getMethod("readStaticViaFindVirtualGet").invoke(null));
        assertEquals(99, cls.getMethod("writeInstanceViaFindVirtual").invoke(null));
        cls.getMethod("writeStaticViaConstantBootstrapsDirect").invoke(null);
        assertEquals(123, cls.getField("sx").getInt(null));
        cls.getMethod("retireStaticViaDerivedWithInvokeBehavior").invoke(null);
        assertEquals(321, cls.getField("sx").getInt(null));
        assertTrue(RewindStaticUndoLog.rollbackEpoch(),
                () -> "Unexpected retire reason: " + RewindStaticUndoLog.getRetireReason());
        assertEquals(10, cls.getField("sx").getInt(null));

        // ConstantDynamic staticFieldVarHandle registers and rolls back cleanly
        Class<?> condyCls = Class.forName("waven.CondyVhTarget", true, loader);
        RewindStaticUndoLog.beginEpoch();
        condyCls.getMethod("writeViaCondy").invoke(null);
        assertEquals(909, condyCls.getField("cx").getInt(null));
        assertTrue(RewindStaticUndoLog.rollbackEpoch(),
                () -> "Condy staticFieldVarHandle write should roll back cleanly: " + RewindStaticUndoLog.getRetireReason());
        assertEquals(5, condyCls.getField("cx").getInt(null));
    }

    private static byte[] buildCondyStaticVarHandleBytes(String internalName) {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(Opcodes.V11, Opcodes.ACC_PUBLIC, internalName, null, "java/lang/Object", null);
        cw.visitField(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "cx", "I", null, 5).visitEnd();

        MethodVisitor init = cw.visitMethod(Opcodes.ACC_PUBLIC, "<init>", "()V", null, null);
        init.visitCode();
        init.visitVarInsn(Opcodes.ALOAD, 0);
        init.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/Object", "<init>", "()V", false);
        init.visitInsn(Opcodes.RETURN);
        init.visitMaxs(1, 1);
        init.visitEnd();

        Handle lookupBsm = new Handle(
                Opcodes.H_INVOKESTATIC,
                "java/lang/invoke/ConstantBootstraps",
                "staticFieldVarHandle",
                "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/Class;Ljava/lang/Class;Ljava/lang/Class;)Ljava/lang/invoke/VarHandle;",
                false);
        Handle primBsm = new Handle(
                Opcodes.H_INVOKESTATIC,
                "java/lang/invoke/ConstantBootstraps",
                "primitiveClass",
                "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/Class;)Ljava/lang/Class;",
                false);
        ConstantDynamic intClassCondy = new ConstantDynamic("I", "Ljava/lang/Class;", primBsm);
        ConstantDynamic vhCondy = new ConstantDynamic(
                "cx", "Ljava/lang/invoke/VarHandle;", lookupBsm, Type.getObjectType(internalName), intClassCondy);

        MethodVisitor mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "writeViaCondy", "()V", null, null);
        mv.visitCode();
        mv.visitLdcInsn(vhCondy);
        mv.visitIntInsn(Opcodes.SIPUSH, 909);
        mv.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/invoke/VarHandle", "set", "(I)V", false);
        mv.visitInsn(Opcodes.RETURN);
        mv.visitMaxs(2, 0);
        mv.visitEnd();

        cw.visitEnd();
        return cw.toByteArray();
    }

    // -------------------------------------------------------------------------
    // 2. N-JVM-02: Environment-dependent / dynamic <clinit> retires shared loader
    // -------------------------------------------------------------------------

    @Test
    void envAndDynamicClinitRetiresSharedLoaderWhilePureConstantStaysReusable(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-njvm02");
        Map<String, String> srcs = new HashMap<>();
        srcs.put("waven/ClinitSysProp.java", ""
                + "package waven;\n"
                + "public class ClinitSysProp {\n"
                + "    public static final String CACHED = System.getProperty(\"njvm02.prop\", \"unset\");\n"
                + "}\n");
        srcs.put("waven/ClinitBoolProp.java", ""
                + "package waven;\n"
                + "public class ClinitBoolProp {\n"
                + "    public static final boolean FLAG = Boolean.getBoolean(\"njvm02.bool\");\n"
                + "}\n");
        srcs.put("waven/ClinitTime.java", ""
                + "package waven;\n"
                + "import java.time.Instant;\n"
                + "public class ClinitTime {\n"
                + "    public static final Instant TS = Instant.now();\n"
                + "}\n");
        srcs.put("waven/ClinitHelperProp.java", ""
                + "package waven;\n"
                + "public class ClinitHelperProp {\n"
                + "    public static final String VAL = loadVal();\n"
                + "    private static String loadVal() {\n"
                + "        return System.getProperty(\"njvm02.prop\", \"fallback\");\n"
                + "    }\n"
                + "}\n");
        srcs.put("waven/ClinitPureConst.java", ""
                + "package waven;\n"
                + "import java.util.concurrent.atomic.AtomicInteger;\n"
                + "public class ClinitPureConst {\n"
                + "    private static final AtomicInteger IGNORED = new AtomicInteger(0);\n"
                + "    public static final int X = 42;\n"
                + "    public static final String S = \"const\";\n"
                + "    static { IGNORED.incrementAndGet(); }\n"
                + "}\n");
        srcs.put("waven/WarmCounterClinitMain.java", ""
                + "package waven;\n"
                + "import java.nio.file.*;\n"
                + "public class WarmCounterClinitMain {\n"
                + "    public static final String READ_ONCE;\n"
                + "    static {\n"
                + "        try {\n"
                + "            Path p = Paths.get(System.getProperty(\"njvm02.counterFile\"));\n"
                + "            READ_ONCE = Files.readString(p).trim();\n"
                + "        } catch (Exception e) { throw new RuntimeException(e); }\n"
                + "    }\n"
                + "    public static void main(String[] args) throws Exception {\n"
                + "        if (!args[0].equals(READ_ONCE)) {\n"
                + "            throw new AssertionError(\"expected \" + args[0] + \" got \" + READ_ONCE);\n"
                + "        }\n"
                + "    }\n"
                + "}\n");
        compileSources(classesDir, srcs);

        ClassLoader loader = loadTransformedClasses(
                classesDir,
                new String[]{
                        "waven/ClinitSysProp", "waven/ClinitBoolProp", "waven/ClinitTime",
                        "waven/ClinitHelperProp", "waven/ClinitPureConst"
                },
                "full", true, false);

        System.setProperty("njvm02.prop", "first");
        RewindStaticUndoLog.beginEpoch();
        Class.forName("waven.ClinitSysProp", true, loader);
        assertFalse(RewindStaticUndoLog.rollbackEpoch());

        RewindStaticUndoLog.beginEpoch();
        Class.forName("waven.ClinitBoolProp", true, loader);
        assertFalse(RewindStaticUndoLog.rollbackEpoch());

        RewindStaticUndoLog.beginEpoch();
        Class.forName("waven.ClinitTime", true, loader);
        assertFalse(RewindStaticUndoLog.rollbackEpoch());

        RewindStaticUndoLog.beginEpoch();
        Class.forName("waven.ClinitHelperProp", true, loader);
        assertFalse(RewindStaticUndoLog.rollbackEpoch());

        // Legacy pre-V1_5 classfile calling System.getProperty inside <clinit> uses enterClinitName/exitClinitName
        byte[] legacyRaw = buildLegacyPre15ClinitSysPropBytes("waven/LegacyClinitProp");
        Map<String, byte[]> legacyRawMap = Collections.singletonMap("waven/LegacyClinitProp.class", legacyRaw);
        Map<String, byte[]> legacyTransMap = new HashMap<>();
        MapResourceClassLoader legacyLoader = new MapResourceClassLoader(
                WaveNJvmFixesTest.class.getClassLoader(), legacyRawMap, legacyTransMap);
        legacyTransMap.put("waven/LegacyClinitProp", transformWithLoader(
                legacyLoader, "waven/LegacyClinitProp", legacyRaw, "full", true, false));
        RewindStaticUndoLog.beginEpoch();
        Class.forName("waven.LegacyClinitProp", true, legacyLoader);
        assertFalse(RewindStaticUndoLog.rollbackEpoch());

        // Reset sticky unsafe flag before testing PureConstOnly negative control (ClinitTime Instant / previous unsafe classes)
        resetState();
        RewindStaticUndoLog.beginEpoch();
        Path pureDir = dir.resolve("classes-njvm02-pure");
        compileSources(pureDir, Collections.singletonMap("waven/PureConstOnly.java", ""
                + "package waven;\n"
                + "public class PureConstOnly {\n"
                + "    public static final int N = 7;\n"
                + "    public static final Integer BOXED = Integer.valueOf(7);\n"
                + "    public static final String S = \"hello\";\n"
                + "    static { assert N == 7; }\n"
                + "}\n"));
        ClassLoader pureLoader = loadTransformedClasses(
                pureDir, new String[]{"waven/PureConstOnly"}, "full", true, false);
        Class.forName("waven.PureConstOnly", true, pureLoader);
        assertTrue(RewindStaticUndoLog.rollbackEpoch(),
                () -> "Pure constant <clinit> unexpectedly retired: " + RewindStaticUndoLog.getRetireReason());

        // End-to-end warm server: WarmCounterClinitMain must re-run <clinit> across warm runs instead of leaking run 1
        Path counterFile = dir.resolve("counter.txt");
        Files.writeString(counterFile, "run1");
        Path stderrLog = dir.resolve("warm-stderr.log");
        Process proc = startWarmServer(dir, classesDir, true, stderrLog, 1000L, counterFile);
        try (BufferedWriter stdin = new BufferedWriter(new OutputStreamWriter(proc.getOutputStream(), StandardCharsets.UTF_8));
             BufferedReader stdout = new BufferedReader(new InputStreamReader(proc.getInputStream(), StandardCharsets.UTF_8))) {
            Path run1Dir = dir.resolve("njvm02-warm-1");
            Files.createDirectories(run1Dir);
            stdin.write(buildRunRequest("c1", "c1", run1Dir, 1L, "waven.WarmCounterClinitMain run1", "main", null) + "\n");
            stdin.flush();
            Map<String, Object> r1 = RewindRunner.parseJsonObject(stdout.readLine());
            assertEquals(Boolean.TRUE, r1.get("ok"), "run1: " + r1);
            @SuppressWarnings("unchecked")
            Map<String, Object> res1 = (Map<String, Object>) r1.get("result");
            assertEquals("pass", res1.get("status"), "run1: " + r1);

            Files.writeString(counterFile, "run2");
            Path run2Dir = dir.resolve("njvm02-warm-2");
            Files.createDirectories(run2Dir);
            stdin.write(buildRunRequest("c2", "c2", run2Dir, 2L, "waven.WarmCounterClinitMain run2", "main", null) + "\n");
            stdin.flush();
            Map<String, Object> r2 = RewindRunner.parseJsonObject(stdout.readLine());
            assertEquals(Boolean.TRUE, r2.get("ok"), "run2: " + r2);
            @SuppressWarnings("unchecked")
            Map<String, Object> res2 = (Map<String, Object>) r2.get("result");
            assertEquals("pass", res2.get("status"), "run2 must not leak stale <clinit> value: " + r2);

            stdin.write("{\"op\":\"shutdown\"}\n");
            stdin.flush();
            stdout.readLine();
        }
        assertTrue(proc.waitFor(15, TimeUnit.SECONDS));
        assertEquals(0, proc.exitValue());
    }

    private static byte[] buildLegacyPre15ClinitSysPropBytes(String internalName) {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_MAXS);
        cw.visit(Opcodes.V1_4, Opcodes.ACC_PUBLIC, internalName, null, "java/lang/Object", null);
        cw.visitField(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC | Opcodes.ACC_FINAL,
                "PROP", "Ljava/lang/String;", null, null).visitEnd();
        MethodVisitor clinit = cw.visitMethod(Opcodes.ACC_STATIC, "<clinit>", "()V", null, null);
        clinit.visitCode();
        clinit.visitLdcInsn("njvm02.prop");
        clinit.visitMethodInsn(Opcodes.INVOKESTATIC, "java/lang/System", "getProperty",
                "(Ljava/lang/String;)Ljava/lang/String;", false);
        clinit.visitFieldInsn(Opcodes.PUTSTATIC, internalName, "PROP", "Ljava/lang/String;");
        clinit.visitInsn(Opcodes.RETURN);
        clinit.visitMaxs(1, 0);
        clinit.visitEnd();
        cw.visitEnd();
        return cw.toByteArray();
    }

    // -------------------------------------------------------------------------
    // 3. N-JVM-03: Floating-point VarHandle getAndBitwise* avoids VerifyError
    // -------------------------------------------------------------------------

    @Test
    void floatingPointVarHandleGetAndBitwiseTransformsWithoutVerifyErrorAndPreservesException(@TempDir Path dir)
            throws Throwable {
        Path classesDir = dir.resolve("classes-njvm03");
        String src = ""
                + "package waven;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.VarHandle;\n"
                + "public class BitwiseTypesTarget {\n"
                + "    private static final VarHandle FLOAT_VH;\n"
                + "    private static final VarHandle DOUBLE_VH;\n"
                + "    private static final VarHandle INT_VH;\n"
                + "    private static final VarHandle LONG_VH;\n"
                + "    private static final VarHandle SHORT_VH;\n"
                + "    private static final VarHandle BYTE_VH;\n"
                + "    private static final VarHandle CHAR_VH;\n"
                + "    private static final VarHandle BOOL_VH;\n"
                + "    static {\n"
                + "        try {\n"
                + "            MethodHandles.Lookup l = MethodHandles.lookup();\n"
                + "            FLOAT_VH = l.findVarHandle(BitwiseTypesTarget.class, \"f\", float.class);\n"
                + "            DOUBLE_VH = l.findVarHandle(BitwiseTypesTarget.class, \"d\", double.class);\n"
                + "            INT_VH = l.findVarHandle(BitwiseTypesTarget.class, \"i\", int.class);\n"
                + "            LONG_VH = l.findVarHandle(BitwiseTypesTarget.class, \"j\", long.class);\n"
                + "            SHORT_VH = l.findVarHandle(BitwiseTypesTarget.class, \"s\", short.class);\n"
                + "            BYTE_VH = l.findVarHandle(BitwiseTypesTarget.class, \"b\", byte.class);\n"
                + "            CHAR_VH = l.findVarHandle(BitwiseTypesTarget.class, \"c\", char.class);\n"
                + "            BOOL_VH = l.findVarHandle(BitwiseTypesTarget.class, \"z\", boolean.class);\n"
                + "        } catch (Exception e) { throw new AssertionError(e); }\n"
                + "    }\n"
                + "    public float f = 1.0f;\n"
                + "    public double d = 2.0d;\n"
                + "    public int i = 1;\n"
                + "    public long j = 2L;\n"
                + "    public short s = 3;\n"
                + "    public byte b = 4;\n"
                + "    public char c = 5;\n"
                + "    public boolean z = false;\n"
                + "    public float callFloatBitwiseOr() { return (float) FLOAT_VH.getAndBitwiseOr(this, 1.0f); }\n"
                + "    public void callFloatBitwiseAndVoid() { FLOAT_VH.getAndBitwiseAnd(this, 1.0f); }\n"
                + "    public double callDoubleBitwiseXor() { return (double) DOUBLE_VH.getAndBitwiseXor(this, 1.0d); }\n"
                + "    public boolean callBoolAdd() { return (boolean) BOOL_VH.getAndAdd(this, true); }\n"
                + "    public String exerciseValidIntegralAndBooleanBitwise() {\n"
                + "        int pi = (int) INT_VH.getAndBitwiseOr(this, 2);\n"
                + "        long pj = (long) LONG_VH.getAndBitwiseAnd(this, 3L);\n"
                + "        short ps = (short) SHORT_VH.getAndBitwiseXor(this, (short) 5);\n"
                + "        byte pb = (byte) BYTE_VH.getAndBitwiseOr(this, (byte) 8);\n"
                + "        char pc = (char) CHAR_VH.getAndBitwiseOr(this, (char) 2);\n"
                + "        boolean pz = (boolean) BOOL_VH.getAndBitwiseOr(this, true);\n"
                + "        return pi + \":\" + i + \",\" + pj + \":\" + j + \",\" + ps + \":\" + s + \",\"\n"
                + "                + pb + \":\" + b + \",\" + (int) pc + \":\" + (int) c + \",\" + pz + \":\" + z;\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Collections.singletonMap("waven/BitwiseTypesTarget.java", src));

        for (boolean stale : new boolean[]{false, true}) {
            ClassLoader loader = loadTransformedClasses(
                    classesDir, new String[]{"waven/BitwiseTypesTarget"}, "full", false, stale);
            Class<?> cls = Class.forName("waven.BitwiseTypesTarget", true, loader);
            Object target = cls.getConstructor().newInstance();

            InvocationTargetException e1 = assertThrows(InvocationTargetException.class,
                    () -> cls.getMethod("callFloatBitwiseOr").invoke(target));
            assertInstanceOf(UnsupportedOperationException.class, e1.getCause());

            InvocationTargetException e2 = assertThrows(InvocationTargetException.class,
                    () -> cls.getMethod("callFloatBitwiseAndVoid").invoke(target));
            assertInstanceOf(UnsupportedOperationException.class, e2.getCause());

            InvocationTargetException e3 = assertThrows(InvocationTargetException.class,
                    () -> cls.getMethod("callDoubleBitwiseXor").invoke(target));
            assertInstanceOf(UnsupportedOperationException.class, e3.getCause());

            InvocationTargetException e4 = assertThrows(InvocationTargetException.class,
                    () -> cls.getMethod("callBoolAdd").invoke(target));
            assertInstanceOf(UnsupportedOperationException.class, e4.getCause());

            assertEquals("1:3,2:2,3:6,4:12,5:7,false:true",
                    cls.getMethod("exerciseValidIntegralAndBooleanBitwise").invoke(target));
        }
    }

    // -------------------------------------------------------------------------
    // 4. N-JVM-04: Discarded (void) VarHandle RMW & read preserve HB and write tracking
    // -------------------------------------------------------------------------

    @Test
    void discardedVoidVarHandleResultsPreserveHbAndWriteTracking(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-njvm04");
        String src = ""
                + "package waven;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.VarHandle;\n"
                + "public class VoidVhTarget {\n"
                + "    private static final VarHandle FLAG_VH;\n"
                + "    static {\n"
                + "        try {\n"
                + "            MethodHandles.Lookup l = MethodHandles.lookup();\n"
                + "            FLAG_VH = l.findVarHandle(VoidVhTarget.class, \"flag\", int.class);\n"
                + "        } catch (Exception e) { throw new AssertionError(e); }\n"
                + "    }\n"
                + "    public static int staticCnt = 10;\n"
                + "    public int flag = 0;\n"
                + "    public int data = 0;\n"
                + "    public static void staticVoidAdd() throws Throwable {\n"
                + "        MethodHandles.lookup().findStaticVarHandle(VoidVhTarget.class, \"staticCnt\", int.class)\n"
                + "                .getAndAdd(5);\n"
                + "    }\n"
                + "    public int runVoidAddAndVoidAcquire() throws InterruptedException {\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            data = 42;\n"
                + "            FLAG_VH.getAndAdd(this, 1);\n"
                + "        });\n"
                + "        t1.start();\n"
                + "        t1.join();\n" // wait: ensure reader observes HB even without join? Let's test WITHOUT join below!
                + "        FLAG_VH.getAcquire(this);\n"
                + "        return data;\n"
                + "    }\n"
                + "    public int runVoidHandshake(String mode) throws InterruptedException {\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            data = 77;\n"
                + "            if (\"add\".equals(mode)) {\n"
                + "                FLAG_VH.getAndAdd(this, 1);\n"
                + "            } else if (\"set\".equals(mode)) {\n"
                + "                FLAG_VH.getAndSet(this, 1);\n"
                + "            } else if (\"cae\".equals(mode)) {\n"
                + "                FLAG_VH.compareAndExchange(this, 0, 1);\n"
                + "            } else {\n"
                + "                FLAG_VH.compareAndSet(this, 0, 1);\n"
                + "            }\n"
                + "        });\n"
                + "        t1.start();\n"
                + "        while ((int) FLAG_VH.getOpaque(this) == 0) {\n"
                + "            Thread.yield();\n"
                + "        }\n"
                + "        FLAG_VH.getAcquire(this);\n"
                + "        int d = data;\n"
                + "        t1.join();\n"
                + "        return d;\n"
                + "    }\n"
                + "    public void runVoidGetAcquireRaceCheck() {\n"
                + "        FLAG_VH.getAcquire(this);\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Collections.singletonMap("waven/VoidVhTarget.java", src));

        // 1) Static undo log rollback for void-return getAndAdd (on class with only int static, no VarHandle static)
        Path staticDir = dir.resolve("classes-njvm04-static");
        compileSources(staticDir, Collections.singletonMap("waven/VoidStaticUndoTarget.java", ""
                + "package waven;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "public class VoidStaticUndoTarget {\n"
                + "    public static int staticCnt = 10;\n"
                + "    public static void staticVoidAdd() throws Throwable {\n"
                + "        MethodHandles.lookup().findStaticVarHandle(VoidStaticUndoTarget.class, \"staticCnt\", int.class)\n"
                + "                .getAndAdd(5);\n"
                + "    }\n"
                + "}\n"));
        ClassLoader undoLoader = loadTransformedClasses(
                staticDir, new String[]{"waven/VoidStaticUndoTarget"}, "full", true, false);
        Class<?> undoCls = Class.forName("waven.VoidStaticUndoTarget", true, undoLoader);
        RewindStaticUndoLog.beginEpoch();
        undoCls.getMethod("staticVoidAdd").invoke(null);
        assertEquals(15, undoCls.getField("staticCnt").getInt(null));
        assertTrue(RewindStaticUndoLog.rollbackEpoch(),
                () -> "void getAndAdd should roll back cleanly: " + RewindStaticUndoLog.getRetireReason());
        assertEquals(10, undoCls.getField("staticCnt").getInt(null));

        // 2) Concurrency HB preservation for discarded getAndAdd, getAndSet, compareAndExchange, compareAndSet
        ClassLoader rtLoader = loadTransformedClasses(
                classesDir, new String[]{"waven/VoidVhTarget"}, "full", false, true);
        Class<?> rtCls = Class.forName("waven.VoidVhTarget", true, rtLoader);
        for (String mode : new String[]{"add", "set", "cae", "cas"}) {
            for (boolean stale : new boolean[]{false, true}) {
                RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("njvm04-" + mode + "-" + stale), 7L);
                cfg.detectRaces = true;
                cfg.staleReads = stale;
                int[] out = new int[1];
                RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                    Object inst = rtCls.getConstructor().newInstance();
                    out[0] = (Integer) rtCls.getMethod("runVoidHandshake", String.class).invoke(inst, mode);
                });
                assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : "");
                assertEquals(77, out[0]);
                assertTrue(eventsWithOp(cfg.runDir, "diag.data_race").isEmpty(),
                        "Void VarHandle " + mode + " (stale=" + stale + ") lost HB edge!");
            }
        }
    }

    // -------------------------------------------------------------------------
    // 5. N-JVM-05: Adapted arithmetic VarHandles record computed post-op value
    // -------------------------------------------------------------------------

    @Test
    void adaptedArithmeticVarHandlesRecordPostOpValueNotOperand(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-njvm05");
        String src = ""
                + "package waven;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.VarHandle;\n"
                + "import java.nio.ByteBuffer;\n"
                + "import java.nio.ByteOrder;\n"
                + "public class AdaptedVhTarget {\n"
                + "    private static final VarHandle VH;\n"
                + "    private static final VarHandle BB_VH;\n"
                + "    static {\n"
                + "        try {\n"
                + "            VH = MethodHandles.lookup().findVarHandle(AdaptedVhTarget.class, \"val\", int.class);\n"
                + "            BB_VH = MethodHandles.byteBufferViewVarHandle(int[].class, ByteOrder.LITTLE_ENDIAN);\n"
                + "        } catch (Exception e) { throw new AssertionError(e); }\n"
                + "    }\n"
                + "    public int val = 11;\n"
                + "    public int runAdaptedStaleTest(boolean voidAdd) throws InterruptedException {\n"
                + "        Object delta = Integer.valueOf(2);\n"
                + "        final int[] observed = new int[1];\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            if (voidAdd) {\n"
                + "                VH.getAndAdd(this, delta);\n"
                + "            } else {\n"
                + "                int prev = (int) VH.getAndAdd(this, delta);\n"
                + "                if (prev != 11) throw new AssertionError(\"prev=\" + prev);\n"
                + "            }\n"
                + "        });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            while ((int) VH.getOpaque(this) != 13) Thread.yield();\n"
                + "            VH.set(this, 100);\n"
                + "        });\n"
                + "        Thread t3 = new Thread(() -> {\n"
                + "            while ((int) VH.getOpaque(this) != 100) Thread.yield();\n"
                + "            observed[0] = (int) VH.get(this);\n"
                + "        });\n"
                + "        t1.start(); t2.start(); t3.start();\n"
                + "        t1.join(); t2.join(); t3.join();\n"
                + "        return observed[0];\n"
                + "    }\n"
                + "    public float runLossyViewAdd() {\n"
                + "        ByteBuffer buf = ByteBuffer.allocate(8);\n"
                + "        buf.order(ByteOrder.LITTLE_ENDIAN);\n"
                + "        buf.putInt(0, 11);\n"
                + "        float prev = (float) BB_VH.getAndAdd(buf, 0, 2);\n"
                + "        int after = (int) BB_VH.get(buf, 0);\n"
                + "        if (after != 13) throw new AssertionError(\"after=\" + after);\n"
                + "        return prev;\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Collections.singletonMap("waven/AdaptedVhTarget.java", src));
        ClassLoader loader = loadTransformedClasses(
                classesDir, new String[]{"waven/AdaptedVhTarget"}, "full", false, true);
        Class<?> cls = Class.forName("waven.AdaptedVhTarget", true, loader);

        for (boolean voidAdd : new boolean[]{false, true}) {
            Set<Integer> observed = new HashSet<>();
            for (long seed = 1L; seed <= 40L; seed++) {
                RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("njvm05-" + voidAdd + "-" + seed), seed);
                cfg.staleReads = true;
                cfg.strategy = RewindScheduler.Strategy.RANDOM;
                int[] out = new int[1];
                RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                    Object target = cls.getConstructor().newInstance();
                    out[0] = (Integer) cls.getMethod("runAdaptedStaleTest", boolean.class).invoke(target, voidAdd);
                });
                assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : "");
                assertNotEquals(2, out[0], "Operand delta=2 must never be recorded as stale written value!");
                observed.add(out[0]);
            }
            assertTrue(observed.contains(13),
                    "Post-op computed value 13 must appear in stale-read candidates (voidAdd=" + voidAdd
                            + ", observed=" + observed + ")");
        }

        // Non-field ByteBuffer view VarHandle with lossy (float) return must not fail or inject delta=2
        RewindScheduler.SessionConfig bbCfg = baseConfig(dir.resolve("njvm05-bb"), 3L);
        bbCfg.staleReads = true;
        RewindScheduler.SessionResult bbRes = runSessionReturningResult(bbCfg, sched -> {
            Object target = cls.getConstructor().newInstance();
            assertEquals(11.0f, (Float) cls.getMethod("runLossyViewAdd").invoke(target));
        });
        assertEquals("pass", bbRes.status, () -> bbRes.failure != null ? bbRes.failure.message : "");
    }

    // -------------------------------------------------------------------------
    // 6. N-JVM-06: Weak CAS injection preserves ArrayStoreException on covariant arrays
    // -------------------------------------------------------------------------

    @Test
    void weakCasInjectionNeverSuppressesArrayStoreExceptionOnCovariantArray(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-njvm06");
        String src = ""
                + "package waven;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.VarHandle;\n"
                + "public class CovariantWeakCasTarget {\n"
                + "    private static final VarHandle ARR_VH = MethodHandles.arrayElementVarHandle(Object[].class);\n"
                + "    public static void tryBadStoreWithNullExpected() {\n"
                + "        Object[] a = new String[1];\n"
                + "        ARR_VH.weakCompareAndSet(a, 0, null, new Object());\n"
                + "    }\n"
                + "    public static void tryBadStoreReleaseWithMismatchedExpected() {\n"
                + "        Object[] a = new String[1];\n"
                + "        ARR_VH.weakCompareAndSetRelease(a, 0, new Object(), new Object());\n"
                + "    }\n"
                + "    public static boolean tryValidStringStore() {\n"
                + "        Object[] a = new String[1];\n"
                + "        return ARR_VH.weakCompareAndSet(a, 0, null, \"ok\");\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Collections.singletonMap("waven/CovariantWeakCasTarget.java", src));
        ClassLoader loader = loadTransformedClasses(
                classesDir, new String[]{"waven/CovariantWeakCasTarget"}, "full", false, true);
        Class<?> cls = Class.forName("waven.CovariantWeakCasTarget", true, loader);

        int validFalseCount = 0;
        for (long seed = 1L; seed <= 40L; seed++) {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("njvm06-" + seed), seed);
            cfg.staleReads = true;
            cfg.strategy = RewindScheduler.Strategy.RANDOM;
            boolean[] validOk = new boolean[1];
            RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                InvocationTargetException e1 = assertThrows(InvocationTargetException.class,
                        () -> cls.getMethod("tryBadStoreWithNullExpected").invoke(null));
                assertInstanceOf(ArrayStoreException.class, e1.getCause());

                InvocationTargetException e2 = assertThrows(InvocationTargetException.class,
                        () -> cls.getMethod("tryBadStoreReleaseWithMismatchedExpected").invoke(null));
                assertInstanceOf(ArrayStoreException.class, e2.getCause());

                validOk[0] = (Boolean) cls.getMethod("tryValidStringStore").invoke(null);
            });
            assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : "");
            if (!validOk[0]) {
                validFalseCount++;
            }
        }
        assertTrue(validFalseCount > 0, "Expected weak-CAS failure injection to fire on valid String array stores");
    }

    // -------------------------------------------------------------------------
    // 7. N-JVM-07: Lossy compareAndExchange* witness never creates phantom release HB
    // -------------------------------------------------------------------------

    @Test
    void lossyCompareAndExchangeWitnessDoesNotCreatePhantomReleaseHb(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-njvm07");
        String src = ""
                + "package waven;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.VarHandle;\n"
                + "public class LossyCaeTarget {\n"
                + "    private static final VarHandle INT_VH;\n"
                + "    private static final VarHandle LONG_VH;\n"
                + "    static {\n"
                + "        try {\n"
                + "            MethodHandles.Lookup l = MethodHandles.lookup();\n"
                + "            INT_VH = l.findVarHandle(LossyCaeTarget.class, \"iv\", int.class);\n"
                + "            LONG_VH = l.findVarHandle(LossyCaeTarget.class, \"lv\", long.class);\n"
                + "        } catch (Exception e) { throw new AssertionError(e); }\n"
                + "    }\n"
                + "    public int iv = 16_777_217;\n" // (1 << 24) + 1 -> rounds to 16_777_216.0f
                + "    public long lv = (1L << 53) + 1L;\n" // rounds to (double)(1L << 53)
                + "    public int payload = 0;\n"
                + "    public int runFailedFloatCaeRace() throws InterruptedException {\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            payload = 42;\n"
                + "            float w = (float) INT_VH.compareAndExchangeRelease(this, 16_777_216, 999);\n"
                + "            if (w != 16_777_216.0f) throw new AssertionError(\"unexpected witness \" + w);\n"
                + "        });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            int cur = (int) INT_VH.getAcquire(this);\n"
                + "            int r = payload;\n"
                + "            if (cur == 999) throw new AssertionError(\"lossy exchange must not succeed\");\n"
                + "        });\n"
                + "        t1.start();\n"
                + "        t2.start();\n"
                + "        t1.join();\n"
                + "        t2.join();\n"
                + "        return payload;\n"
                + "    }\n"
                + "    public int runFailedDoubleCaeOnLongRace() throws InterruptedException {\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            payload = 55;\n"
                + "            double w = (double) LONG_VH.compareAndExchangeRelease(this, 1L << 53, 888L);\n"
                + "            if (w != (double) (1L << 53)) throw new AssertionError(\"unexpected witness \" + w);\n"
                + "        });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            long cur = (long) LONG_VH.getAcquire(this);\n"
                + "            int r = payload;\n"
                + "            if (cur == 888L) throw new AssertionError(\"lossy exchange must not succeed\");\n"
                + "        });\n"
                + "        t1.start();\n"
                + "        t2.start();\n"
                + "        t1.join();\n"
                + "        t2.join();\n"
                + "        return payload;\n"
                + "    }\n"
                + "    public int runActualMatchFloatCaeSucceeds() throws InterruptedException {\n"
                + "        iv = 16_777_216;\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            payload = 77;\n"
                + "            float w = (float) INT_VH.compareAndExchangeRelease(this, 16_777_216, 999);\n"
                + "            if (w != 16_777_216.0f) throw new AssertionError(\"unexpected witness \" + w);\n"
                + "        });\n"
                + "        t1.start();\n"
                + "        while ((int) INT_VH.getAcquire(this) != 999) {\n"
                + "            Thread.yield();\n"
                + "        }\n"
                + "        int d = payload;\n"
                + "        t1.join();\n"
                + "        return d;\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Collections.singletonMap("waven/LossyCaeTarget.java", src));
        ClassLoader loader = loadTransformedClasses(
                classesDir, new String[]{"waven/LossyCaeTarget"}, "full", false, true);
        Class<?> cls = Class.forName("waven.LossyCaeTarget", true, loader);

        // Concurrent T1(payload=42; failed float compareAndExchange) || T2(getAcquire; read payload) must report race!
        boolean sawRaceInt = false;
        boolean sawRaceLong = false;
        for (long seed = 1L; seed <= 12L && (!sawRaceInt || !sawRaceLong); seed++) {
            RewindScheduler.SessionConfig cfgInt = baseConfig(dir.resolve("njvm07-int-" + seed), seed);
            cfgInt.detectRaces = true;
            cfgInt.staleReads = true;
            cfgInt.strategy = RewindScheduler.Strategy.RANDOM;
            RewindScheduler.SessionResult rInt = runSessionReturningResult(cfgInt, sched -> {
                Object target = cls.getConstructor().newInstance();
                cls.getMethod("runFailedFloatCaeRace").invoke(target);
            });
            assertEquals("pass", rInt.status, () -> rInt.failure != null ? rInt.failure.message : "");
            if (!eventsWithOp(cfgInt.runDir, "diag.data_race").isEmpty()) {
                sawRaceInt = true;
            }

            RewindScheduler.SessionConfig cfgLong = baseConfig(dir.resolve("njvm07-long-" + seed), seed);
            cfgLong.detectRaces = true;
            cfgLong.staleReads = true;
            cfgLong.strategy = RewindScheduler.Strategy.RANDOM;
            RewindScheduler.SessionResult rLong = runSessionReturningResult(cfgLong, sched -> {
                Object target = cls.getConstructor().newInstance();
                cls.getMethod("runFailedDoubleCaeOnLongRace").invoke(target);
            });
            assertEquals("pass", rLong.status, () -> rLong.failure != null ? rLong.failure.message : "");
            if (!eventsWithOp(cfgLong.runDir, "diag.data_race").isEmpty()) {
                sawRaceLong = true;
            }
        }
        assertTrue(sawRaceInt, "Failed lossy (float) compareAndExchange on int must NOT create phantom release HB");
        assertTrue(sawRaceLong, "Failed lossy (double) compareAndExchange on long must NOT create phantom release HB");

        // Positive control: actual match succeeds and establishes HB
        RewindScheduler.SessionConfig okCfg = baseConfig(dir.resolve("njvm07-ok"), 1L);
        okCfg.detectRaces = true;
        int[] out = new int[1];
        RewindScheduler.SessionResult okRes = runSessionReturningResult(okCfg, sched -> {
            Object target = cls.getConstructor().newInstance();
            out[0] = (Integer) cls.getMethod("runActualMatchFloatCaeSucceeds").invoke(target);
        });
        assertEquals("pass", okRes.status, () -> okRes.failure != null ? okRes.failure.message : "");
        assertEquals(77, out[0]);
        assertTrue(eventsWithOp(okCfg.runDir, "diag.data_race").isEmpty());
    }

    // -------------------------------------------------------------------------
    // 8. N-JVM-08: Atomic*Array index & Atomic*FieldUpdater target+field keying
    // -------------------------------------------------------------------------

    @Test
    void atomicArraysAndFieldUpdatersDoNotAliasIndependentLocations(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-njvm08");
        String src = ""
                + "package waven;\n"
                + "import java.util.concurrent.atomic.AtomicIntegerArray;\n"
                + "import java.util.concurrent.atomic.AtomicIntegerFieldUpdater;\n"
                + "public class AtomicLocationTarget {\n"
                + "    private static final AtomicIntegerFieldUpdater<AtomicLocationTarget> UPD_A =\n"
                + "            AtomicIntegerFieldUpdater.newUpdater(AtomicLocationTarget.class, \"a\");\n"
                + "    private static final AtomicIntegerFieldUpdater<AtomicLocationTarget> UPD_B =\n"
                + "            AtomicIntegerFieldUpdater.newUpdater(AtomicLocationTarget.class, \"b\");\n"
                + "    public volatile int a = 0;\n"
                + "    public volatile int b = 0;\n"
                + "    public int data = 0;\n"
                + "    public void arrayCrossIndexRace() throws InterruptedException {\n"
                + "        AtomicIntegerArray arr = new AtomicIntegerArray(2);\n"
                + "        Thread t1 = new Thread(() -> { data = 1; arr.set(0, 1); });\n"
                + "        Thread t2 = new Thread(() -> { arr.get(1); int r = data; });\n"
                + "        t1.start(); t2.start(); t1.join(); t2.join();\n"
                + "    }\n"
                + "    public int arraySameIndexSafe() throws InterruptedException {\n"
                + "        AtomicIntegerArray arr = new AtomicIntegerArray(2);\n"
                + "        Thread t1 = new Thread(() -> { data = 55; arr.set(0, 1); });\n"
                + "        t1.start();\n"
                + "        while (arr.get(0) == 0) Thread.yield();\n"
                + "        int r = data;\n"
                + "        t1.join();\n"
                + "        return r;\n"
                + "    }\n"
                + "    public void updaterCrossTargetRace() throws InterruptedException {\n"
                + "        AtomicLocationTarget o1 = new AtomicLocationTarget();\n"
                + "        AtomicLocationTarget o2 = new AtomicLocationTarget();\n"
                + "        Thread t1 = new Thread(() -> { data = 1; UPD_A.set(o1, 1); });\n"
                + "        Thread t2 = new Thread(() -> { UPD_A.get(o2); int r = data; });\n"
                + "        t1.start(); t2.start(); t1.join(); t2.join();\n"
                + "    }\n"
                + "    public void updaterCrossFieldRace() throws InterruptedException {\n"
                + "        Thread t1 = new Thread(() -> { data = 1; UPD_A.set(this, 1); });\n"
                + "        Thread t2 = new Thread(() -> { UPD_B.get(this); int r = data; });\n"
                + "        t1.start(); t2.start(); t1.join(); t2.join();\n"
                + "    }\n"
                + "    public int updaterMixedWithVolatileSafe() throws InterruptedException {\n"
                + "        Thread t1 = new Thread(() -> { data = 88; UPD_A.set(this, 1); });\n"
                + "        t1.start();\n"
                + "        while (this.a == 0) Thread.yield();\n"
                + "        int r = data;\n"
                + "        t1.join();\n"
                + "        return r;\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Collections.singletonMap("waven/AtomicLocationTarget.java", src));
        ClassLoader loader = loadTransformedClasses(
                classesDir, new String[]{"waven/AtomicLocationTarget"}, "full", false, false);
        Class<?> cls = Class.forName("waven.AtomicLocationTarget", true, loader);

        boolean sawArrayCrossRace = false;
        boolean sawUpdaterTargetRace = false;
        boolean sawUpdaterFieldRace = false;
        for (long seed = 1L; seed <= 12L; seed++) {
            if (!sawArrayCrossRace) {
                RewindScheduler.SessionConfig c = baseConfig(dir.resolve("njvm08-arr-" + seed), seed);
                c.detectRaces = true;
                c.strategy = RewindScheduler.Strategy.RANDOM;
                RewindScheduler.SessionResult r = runSessionReturningResult(c, s -> {
                    Object t = cls.getConstructor().newInstance();
                    cls.getMethod("arrayCrossIndexRace").invoke(t);
                });
                assertEquals("pass", r.status);
                sawArrayCrossRace = !eventsWithOp(c.runDir, "diag.data_race").isEmpty();
            }
            if (!sawUpdaterTargetRace) {
                RewindScheduler.SessionConfig c = baseConfig(dir.resolve("njvm08-utgt-" + seed), seed);
                c.detectRaces = true;
                c.strategy = RewindScheduler.Strategy.RANDOM;
                RewindScheduler.SessionResult r = runSessionReturningResult(c, s -> {
                    Object t = cls.getConstructor().newInstance();
                    cls.getMethod("updaterCrossTargetRace").invoke(t);
                });
                assertEquals("pass", r.status);
                sawUpdaterTargetRace = !eventsWithOp(c.runDir, "diag.data_race").isEmpty();
            }
            if (!sawUpdaterFieldRace) {
                RewindScheduler.SessionConfig c = baseConfig(dir.resolve("njvm08-ufld-" + seed), seed);
                c.detectRaces = true;
                c.strategy = RewindScheduler.Strategy.RANDOM;
                RewindScheduler.SessionResult r = runSessionReturningResult(c, s -> {
                    Object t = cls.getConstructor().newInstance();
                    cls.getMethod("updaterCrossFieldRace").invoke(t);
                });
                assertEquals("pass", r.status);
                sawUpdaterFieldRace = !eventsWithOp(c.runDir, "diag.data_race").isEmpty();
            }
        }
        assertTrue(sawArrayCrossRace, "AtomicIntegerArray index 0 write must not sync index 1 read");
        assertTrue(sawUpdaterTargetRace, "AtomicIntegerFieldUpdater target o1 must not sync target o2");
        assertTrue(sawUpdaterFieldRace, "AtomicIntegerFieldUpdater field a must not sync field b");

        // Positive controls: same index and same (target, resolvedField) synchronize cleanly
        RewindScheduler.SessionConfig safeArrCfg = baseConfig(dir.resolve("njvm08-safe-arr"), 1L);
        safeArrCfg.detectRaces = true;
        int[] safeOut = new int[2];
        RewindScheduler.SessionResult safeArrRes = runSessionReturningResult(safeArrCfg, s -> {
            Object t = cls.getConstructor().newInstance();
            safeOut[0] = (Integer) cls.getMethod("arraySameIndexSafe").invoke(t);
        });
        assertEquals("pass", safeArrRes.status);
        assertEquals(55, safeOut[0]);
        assertTrue(eventsWithOp(safeArrCfg.runDir, "diag.data_race").isEmpty());

        RewindScheduler.SessionConfig safeUpdCfg = baseConfig(dir.resolve("njvm08-safe-upd"), 1L);
        safeUpdCfg.detectRaces = true;
        RewindScheduler.SessionResult safeUpdRes = runSessionReturningResult(safeUpdCfg, s -> {
            Object t = cls.getConstructor().newInstance();
            safeOut[1] = (Integer) cls.getMethod("updaterMixedWithVolatileSafe").invoke(t);
        });
        assertEquals("pass", safeUpdRes.status);
        assertEquals(88, safeOut[1]);
        assertTrue(eventsWithOp(safeUpdCfg.runDir, "diag.data_race").isEmpty());
    }

    // -------------------------------------------------------------------------
    // 9. N-JVM-09: Atomic numeric conversion methods are read-only
    // -------------------------------------------------------------------------

    @Test
    void atomicNumericConversionsDoNotPublishHbClocks(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-njvm09");
        String src = ""
                + "package waven;\n"
                + "import java.util.concurrent.atomic.AtomicInteger;\n"
                + "import java.util.concurrent.atomic.AtomicLong;\n"
                + "public class AtomicNumericConvTarget {\n"
                + "    public final AtomicInteger ai = new AtomicInteger(0);\n"
                + "    public final AtomicLong al = new AtomicLong(0L);\n"
                + "    public int data = 0;\n"
                + "    public void intValueDoesNotPublish() throws InterruptedException {\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            data = 1;\n"
                + "            int x = ai.intValue() + (int) ai.longValue() + (int) ai.floatValue() + (int) ai.doubleValue();\n"
                + "            long y = al.longValue() + al.intValue() + (long) al.floatValue() + (long) al.doubleValue();\n"
                + "            if (x + y < 0) throw new AssertionError();\n"
                + "        });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            ai.get(); al.get();\n"
                + "            int r = data;\n"
                + "        });\n"
                + "        t1.start(); t2.start(); t1.join(); t2.join();\n"
                + "    }\n"
                + "    public int intValueStillAcquires() throws InterruptedException {\n"
                + "        Thread t1 = new Thread(() -> { data = 66; ai.set(1); });\n"
                + "        t1.start();\n"
                + "        while (ai.intValue() == 0) Thread.yield();\n"
                + "        int r = data;\n"
                + "        t1.join();\n"
                + "        return r;\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Collections.singletonMap("waven/AtomicNumericConvTarget.java", src));
        ClassLoader loader = loadTransformedClasses(
                classesDir, new String[]{"waven/AtomicNumericConvTarget"}, "full", false, false);
        Class<?> cls = Class.forName("waven.AtomicNumericConvTarget", true, loader);

        boolean sawRace = false;
        for (long seed = 1L; seed <= 12L && !sawRace; seed++) {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("njvm09-race-" + seed), seed);
            cfg.detectRaces = true;
            cfg.strategy = RewindScheduler.Strategy.RANDOM;
            RewindScheduler.SessionResult res = runSessionReturningResult(cfg, s -> {
                Object t = cls.getConstructor().newInstance();
                cls.getMethod("intValueDoesNotPublish").invoke(t);
            });
            assertEquals("pass", res.status);
            sawRace = !eventsWithOp(cfg.runDir, "diag.data_race").isEmpty();
        }
        assertTrue(sawRace, "intValue/longValue/floatValue/doubleValue must NOT publish HB clocks");

        RewindScheduler.SessionConfig acqCfg = baseConfig(dir.resolve("njvm09-acq"), 1L);
        acqCfg.detectRaces = true;
        int[] out = new int[1];
        RewindScheduler.SessionResult acqRes = runSessionReturningResult(acqCfg, s -> {
            Object t = cls.getConstructor().newInstance();
            out[0] = (Integer) cls.getMethod("intValueStillAcquires").invoke(t);
        });
        assertEquals("pass", acqRes.status);
        assertEquals(66, out[0]);
        assertTrue(eventsWithOp(acqCfg.runDir, "diag.data_race").isEmpty());
    }

    // -------------------------------------------------------------------------
    // 10. N-JVM-10: Plain VarHandle accesses register in race detector even when staleReads=false
    // -------------------------------------------------------------------------

    @Test
    void plainVarHandleAccessesDetectDataRacesWithStaleReadsDisabled(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-njvm10");
        String src = ""
                + "package waven;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.VarHandle;\n"
                + "public class PlainVhRaceTarget {\n"
                + "    private static final VarHandle VAL_VH;\n"
                + "    private static final VarHandle ARR_VH = MethodHandles.arrayElementVarHandle(int[].class);\n"
                + "    static {\n"
                + "        try {\n"
                + "            VAL_VH = MethodHandles.lookup().findVarHandle(PlainVhRaceTarget.class, \"val\", int.class);\n"
                + "        } catch (Exception e) { throw new AssertionError(e); }\n"
                + "    }\n"
                + "    public int val = 0;\n"
                + "    public final int[] arr = new int[2];\n"
                + "    public void runFieldVsVarHandlePlainRace() throws InterruptedException {\n"
                + "        Thread t1 = new Thread(() -> VAL_VH.set(this, 1));\n"
                + "        Thread t2 = new Thread(() -> { int r = this.val; });\n"
                + "        t1.start(); t2.start(); t1.join(); t2.join();\n"
                + "    }\n"
                + "    public void runArraySameIndexPlainRace() throws InterruptedException {\n"
                + "        Thread t1 = new Thread(() -> ARR_VH.set(arr, 0, 1));\n"
                + "        Thread t2 = new Thread(() -> { int r = (int) ARR_VH.get(arr, 0); });\n"
                + "        t1.start(); t2.start(); t1.join(); t2.join();\n"
                + "    }\n"
                + "    public void runArrayDistinctIndicesNoRace() throws InterruptedException {\n"
                + "        Thread t1 = new Thread(() -> ARR_VH.set(arr, 0, 1));\n"
                + "        Thread t2 = new Thread(() -> { int r = (int) ARR_VH.get(arr, 1); });\n"
                + "        t1.start(); t2.start(); t1.join(); t2.join();\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Collections.singletonMap("waven/PlainVhRaceTarget.java", src));
        ClassLoader loader = loadTransformedClasses(
                classesDir, new String[]{"waven/PlainVhRaceTarget"}, "full", false, false);
        Class<?> cls = Class.forName("waven.PlainVhRaceTarget", true, loader);

        RewindScheduler.SessionConfig fieldCfg = baseConfig(dir.resolve("njvm10-field"), 1L);
        fieldCfg.detectRaces = true;
        fieldCfg.staleReads = false;
        RewindScheduler.SessionResult fieldRes = runSessionReturningResult(fieldCfg, s -> {
            Object t = cls.getConstructor().newInstance();
            cls.getMethod("runFieldVsVarHandlePlainRace").invoke(t);
        });
        assertEquals("pass", fieldRes.status);
        assertFalse(eventsWithOp(fieldCfg.runDir, "diag.data_race").isEmpty(),
                "Plain VarHandle write vs ordinary field read must report diag.data_race with staleReads=false");

        RewindScheduler.SessionConfig arrSameCfg = baseConfig(dir.resolve("njvm10-arr-same"), 1L);
        arrSameCfg.detectRaces = true;
        arrSameCfg.staleReads = false;
        RewindScheduler.SessionResult arrSameRes = runSessionReturningResult(arrSameCfg, s -> {
            Object t = cls.getConstructor().newInstance();
            cls.getMethod("runArraySameIndexPlainRace").invoke(t);
        });
        assertEquals("pass", arrSameRes.status);
        assertFalse(eventsWithOp(arrSameCfg.runDir, "diag.data_race").isEmpty(),
                "Plain VarHandle array accesses at same index must report diag.data_race with staleReads=false");

        RewindScheduler.SessionConfig arrDiffCfg = baseConfig(dir.resolve("njvm10-arr-diff"), 1L);
        arrDiffCfg.detectRaces = true;
        arrDiffCfg.staleReads = false;
        RewindScheduler.SessionResult arrDiffRes = runSessionReturningResult(arrDiffCfg, s -> {
            Object t = cls.getConstructor().newInstance();
            cls.getMethod("runArrayDistinctIndicesNoRace").invoke(t);
        });
        assertEquals("pass", arrDiffRes.status);
        assertTrue(eventsWithOp(arrDiffCfg.runDir, "diag.data_race").isEmpty(),
                "Distinct array element VarHandle accesses must NOT alias or report false race");
    }

    // -------------------------------------------------------------------------
    // 11. N-JVM-11: Stale-read selection never invokes user Object.equals()
    // -------------------------------------------------------------------------

    @Test
    void staleReadSelectionNeverInvokesApplicationEqualsUnderSchedLock(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-njvm11");
        String src = ""
                + "package waven;\n"
                + "import java.util.concurrent.atomic.AtomicInteger;\n"
                + "public class StaleEqualsTarget {\n"
                + "    public static final AtomicInteger EQUALS_CALLS = new AtomicInteger(0);\n"
                + "    public static final class EvilObj {\n"
                + "        public final int id;\n"
                + "        public EvilObj(int id) { this.id = id; }\n"
                + "        @Override\n"
                + "        public synchronized boolean equals(Object other) {\n"
                + "            EQUALS_CALLS.incrementAndGet();\n"
                + "            throw new AssertionError(\"equals() must never be invoked by stale-read scheduler\");\n"
                + "        }\n"
                + "    }\n"
                + "    public EvilObj ref = new EvilObj(0);\n"
                + "    public Object num = new Integer(10);\n"
                + "    public void runRefStale() throws InterruptedException {\n"
                + "        Thread t1 = new Thread(() -> { ref = new EvilObj(1); num = new Integer(20); });\n"
                + "        Thread t2 = new Thread(() -> { ref = new EvilObj(2); num = new Integer(20); });\n"
                + "        t1.start(); t2.start(); t1.join(); t2.join();\n"
                + "        EvilObj got = ref;\n"
                + "        Object n = num;\n"
                + "        if (got == null || n == null) throw new AssertionError();\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Collections.singletonMap("waven/StaleEqualsTarget.java", src));
        ClassLoader loader = loadTransformedClasses(
                classesDir, new String[]{"waven/StaleEqualsTarget", "waven/StaleEqualsTarget$EvilObj"},
                "full", false, true);
        Class<?> cls = Class.forName("waven.StaleEqualsTarget", true, loader);
        AtomicInteger equalsCalls = (AtomicInteger) cls.getField("EQUALS_CALLS").get(null);

        for (long seed = 1L; seed <= 20L; seed++) {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("njvm11-" + seed), seed);
            cfg.staleReads = true;
            cfg.strategy = RewindScheduler.Strategy.RANDOM;
            RewindScheduler.SessionResult res = runSessionReturningResult(cfg, s -> {
                Object t = cls.getConstructor().newInstance();
                cls.getMethod("runRefStale").invoke(t);
            });
            assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : "");
        }
        assertEquals(0, equalsCalls.get(), "Application equals() must never be called by RewindScheduler");
    }

    // -------------------------------------------------------------------------
    // 12. N-JVM-12: Volatile HB joins cumulatively; weaker release/acquire remain distinct
    // -------------------------------------------------------------------------

    @Test
    void volatileHbAccumulatesCumulativelyWhileWeakerReleaseAcquireStayDistinct(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-njvm12");
        String src = ""
                + "package waven;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.VarHandle;\n"
                + "public class CumulativeHbTarget {\n"
                + "    private static final VarHandle VH;\n"
                + "    static {\n"
                + "        try {\n"
                + "            VH = MethodHandles.lookup().findVarHandle(CumulativeHbTarget.class, \"slot\", int.class);\n"
                + "        } catch (Exception e) { throw new AssertionError(e); }\n"
                + "    }\n"
                + "    public int slot = 0;\n"
                + "    public int plainA = 0;\n"
                + "    public int plainB = 0;\n"
                + "    public int runCumulativeVolatileWrites() throws InterruptedException {\n"
                + "        Thread t1 = new Thread(() -> { plainA = 10; VH.setVolatile(this, 1); });\n"
                + "        Thread t2 = new Thread(() -> { plainB = 20; VH.setVolatile(this, 2); });\n"
                + "        t1.start(); t2.start();\n"
                + "        t1.join(); t2.join();\n"
                + "        return (int) VH.getVolatile(this) + plainA + plainB;\n"
                + "    }\n"
                + "    public int runVolatileThenGetVolatileCumulativeAcrossNonJoiningThreads() throws InterruptedException {\n"
                + "        final int[] out = new int[1];\n"
                + "        Thread t1 = new Thread(() -> { plainA = 11; VH.setVolatile(this, 1); });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            while ((int) VH.getOpaque(this) != 1) Thread.yield();\n"
                + "            plainB = 22;\n"
                + "            VH.setVolatile(this, 2);\n"
                + "        });\n"
                + "        Thread t3 = new Thread(() -> {\n"
                + "            while ((int) VH.getVolatile(this) != 2) Thread.yield();\n"
                + "            out[0] = plainA + plainB;\n"
                + "        });\n"
                + "        t1.start(); t2.start(); t3.start();\n"
                + "        t1.join(); t2.join(); t3.join();\n"
                + "        return out[0];\n"
                + "    }\n"
                + "    public int runVolatileOverwrittenBySetReleaseDoesNotSyncGetAcquire() throws InterruptedException {\n"
                + "        final int[] out = new int[1];\n"
                + "        Thread t1 = new Thread(() -> { plainA = 1; VH.setVolatile(this, 1); });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            while ((int) VH.getOpaque(this) != 1) Thread.yield();\n"
                + "            plainB = 2;\n"
                + "            VH.setRelease(this, 2);\n"
                + "        });\n"
                + "        Thread t3 = new Thread(() -> {\n"
                + "            while ((int) VH.getAcquire(this) != 2) Thread.yield();\n"
                + "            out[0] = plainA + plainB;\n"
                + "        });\n"
                + "        t1.start(); t2.start(); t3.start();\n"
                + "        t1.join(); t2.join(); t3.join();\n"
                + "        return out[0];\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Collections.singletonMap("waven/CumulativeHbTarget.java", src));
        ClassLoader loader = loadTransformedClasses(
                classesDir, new String[]{"waven/CumulativeHbTarget"}, "full", false, false);
        Class<?> cls = Class.forName("waven.CumulativeHbTarget", true, loader);

        // 1) Cumulative volatile writes: test specifically without join on main: T1 finishes setVolatile(1),
        //    T2 independently overwrites setVolatile(2), T3 waits on getVolatile == 2 and reads plainA + plainB!
        //    We test via custom two-step run using RewindScheduler directly on instrumented VH calls:
        RewindScheduler.SessionConfig cumCfg = baseConfig(dir.resolve("njvm12-cum"), 1L);
        cumCfg.detectRaces = true;
        int[] sumOut = new int[1];
        RewindScheduler.SessionResult cumRes = runSessionReturningResult(cumCfg, sched -> {
            Object t = cls.getConstructor().newInstance();
            sumOut[0] = (Integer) cls.getMethod("runVolatileThenGetVolatileCumulativeAcrossNonJoiningThreads").invoke(t);
        });
        assertEquals("pass", cumRes.status, () -> cumRes.failure != null ? cumRes.failure.message : "");
        assertEquals(33, sumOut[0]);
        assertTrue(eventsWithOp(cumCfg.runDir, "diag.data_race").isEmpty(),
                "Cumulative volatile writes should retain T1's synchronization edge across T2's overwriting setVolatile");

        // 2) Weaker release/acquire remain distinct from volatileClock
        boolean sawDistinctReleaseRace = false;
        for (long seed = 1L; seed <= 16L && !sawDistinctReleaseRace; seed++) {
            RewindScheduler.SessionConfig relCfg = baseConfig(dir.resolve("njvm12-rel-" + seed), seed);
            relCfg.detectRaces = true;
            relCfg.strategy = RewindScheduler.Strategy.RANDOM;
            RewindScheduler.SessionResult relRes = runSessionReturningResult(relCfg, sched -> {
                Object t = cls.getConstructor().newInstance();
                cls.getMethod("runVolatileOverwrittenBySetReleaseDoesNotSyncGetAcquire").invoke(t);
            });
            assertEquals("pass", relRes.status, () -> relRes.failure != null ? relRes.failure.message : "");
            for (CanonicalEvent ev : eventsWithOp(relCfg.runDir, "diag.data_race")) {
                if ((ev.detail != null && ev.detail.contains("plainA"))
                        || (ev.res != null && ev.res.contains("plainA"))) {
                    sawDistinctReleaseRace = true;
                }
                assertFalse((ev.detail != null && ev.detail.contains("plainB"))
                        || (ev.res != null && ev.res.contains("plainB")),
                        "plainB synchronized via setRelease/getAcquire must NOT race: " + ev.detail);
            }
        }
        assertTrue(sawDistinctReleaseRace,
                "getAcquire observing setRelease must NOT gain HB to an earlier setVolatile");
    }

    // -------------------------------------------------------------------------
    // 13. N-JVM-13: Authenticator.setDefault tracked for Java 8 warm workers
    // -------------------------------------------------------------------------

    @Test
    void authenticatorSetDefaultRetiresSimulatedJava8WarmWorker(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-njvm13");
        String src = ""
                + "package waven;\n"
                + "import java.lang.invoke.MethodHandle;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.MethodType;\n"
                + "import java.lang.reflect.Method;\n"
                + "import java.net.Authenticator;\n"
                + "import java.util.function.Consumer;\n"
                + "public class AuthTarget {\n"
                + "    public static void callDirect() { Authenticator.setDefault(null); }\n"
                + "    public static void callMethodRef() {\n"
                + "        Consumer<Authenticator> c = Authenticator::setDefault;\n"
                + "        c.accept(null);\n"
                + "    }\n"
                + "    public static void callLookupFindStatic() throws Throwable {\n"
                + "        MethodHandle mh = MethodHandles.lookup().findStatic(\n"
                + "                Authenticator.class, \"setDefault\", MethodType.methodType(void.class, Authenticator.class));\n"
                + "        mh.invokeExact((Authenticator) null);\n"
                + "    }\n"
                + "    public static void callReflective() throws Exception {\n"
                + "        Method m = Authenticator.class.getMethod(\"setDefault\", Authenticator.class);\n"
                + "        m.invoke(null, new Object[]{null});\n"
                + "    }\n"
                + "    public static void doNothing() {}\n"
                + "}\n";
        compileSources(classesDir, Collections.singletonMap("waven/AuthTarget.java", src));
        ClassLoader loader = loadTransformedClasses(
                classesDir, new String[]{"waven/AuthTarget"}, "full", false, false);
        Class<?> cls = Class.forName("waven.AuthTarget", true, loader);

        // No Authenticator.setDefault call on simulated Java 8 -> worker stays reusable
        RewindRunner.WarmGlobals noOpGlobals = RewindRunner.WarmGlobals.captureForTest(false, null);
        cls.getMethod("doNothing").invoke(null);
        assertNull(noOpGlobals.restore(), "No setDefault call must stay reusable when authenticatorKnown == false");

        // Each invocation form triggers retirement on simulated Java 8 (authenticatorKnown == false)
        for (String methodName : new String[]{
                "callDirect", "callMethodRef", "callLookupFindStatic", "callReflective"}) {
            RewindRunner.WarmGlobals g = RewindRunner.WarmGlobals.captureForTest(false, null);
            cls.getMethod(methodName).invoke(null);
            assertEquals("jvm_global_state_changed: authenticator", g.restore(),
                    methodName + " must retire simulated Java 8 warm worker");

            // Next run without calling setDefault starts clean and stays reusable
            RewindRunner.WarmGlobals cleanNext = RewindRunner.WarmGlobals.captureForTest(false, null);
            cls.getMethod("doNothing").invoke(null);
            assertNull(cleanNext.restore(), "Flag must reset cleanly after previous consume/capture");
        }

        // Java 9+ (authenticatorKnown == true) restores original Authenticator and stays reusable
        Authenticator custom = new Authenticator() {};
        RewindRunner.WarmGlobals java9Globals = RewindRunner.WarmGlobals.captureForTest(true, savedAuthenticator);
        Authenticator.setDefault(custom);
        assertNull(java9Globals.restore());
        assertSame(savedAuthenticator, Authenticator.getDefault());
    }

    // -------------------------------------------------------------------------
    // Helpers
    // -------------------------------------------------------------------------

    private static ClassLoader loadTransformedClasses(
            Path classesDir,
            String[] internalNames,
            String granularity,
            boolean staticUndoLog,
            boolean staleReads
    ) throws IOException {
        Map<String, byte[]> rawMap = new HashMap<>();
        Map<String, byte[]> transMap = new HashMap<>();
        MapResourceClassLoader loader = new MapResourceClassLoader(
                WaveNJvmFixesTest.class.getClassLoader(), rawMap, transMap);
        for (String internal : internalNames) {
            rawMap.put(internal + ".class", Files.readAllBytes(classesDir.resolve(internal + ".class")));
        }
        for (String internal : internalNames) {
            transMap.put(internal, transformWithLoader(
                    loader, internal, rawMap.get(internal + ".class"), granularity, staticUndoLog, staleReads));
        }
        return loader;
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
            Path tempDir, Path classesDir, boolean staticUndoLog, Path stderrLog, long teardownJoinMs, Path counterFile)
            throws Exception {
        Path agentJar = packageCurrentClassesAgentJar(tempDir);
        String cp = classesDir.toAbsolutePath() + File.pathSeparator + System.getProperty("java.class.path");
        String javaExe = Path.of(System.getProperty("java.home"), "bin", "java").toString();

        List<String> cmd = new ArrayList<>();
        cmd.add(javaExe);
        cmd.add("-XX:+UseSerialGC");
        cmd.add("-XX:-UsePerfData");
        if (counterFile != null) {
            cmd.add("-Dnjvm02.counterFile=" + counterFile.toAbsolutePath());
        }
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
        Path jarPath = tempDir.resolve("rewind-agent-waven.jar");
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
