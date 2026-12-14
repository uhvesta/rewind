package dev.rewind;

import dev.rewind.agent.BytecodeCache;
import dev.rewind.agent.ClassSummaryIndex;
import dev.rewind.agent.RewindAgent;
import dev.rewind.agent.RewindClassTransformer;
import dev.rewind.agent.RewindRunner;
import dev.rewind.agent.TwoPassMethodAnalyzer;
import dev.rewind.rt.EventLog;
import dev.rewind.rt.EventLog.CanonicalEvent;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindStaticUndoLog;
import dev.rewind.rt.RewindVarHandles;
import dev.rewind.rt.StateSnapshot;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;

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
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.concurrent.TimeUnit;
import java.util.jar.Attributes;
import java.util.jar.JarEntry;
import java.util.jar.JarOutputStream;
import java.util.jar.Manifest;
import java.util.stream.Stream;

import static org.junit.jupiter.api.Assertions.*;

@Timeout(60)
public class WaveLJvmFixesTest {

    private static final String[] PROPS = {
            "rewind.bytecodeCacheDir", "rewind.bytecodeCache", "rewind.jarCacheDir",
            "rewind.granularity", "rewind.staleReads", "rewind.lineSteps", "rewind.staticUndoLog",
            "rewind.classSummaryFile", "rewind.targetBciSet", "rewind.teardownJoinMs", "user.dir"
    };

    private final Map<String, String> savedProps = new HashMap<>();
    private Locale savedDefaultLocale;
    private Locale savedFormatLocale;
    private Locale savedDisplayLocale;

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
            if (!"user.dir".equals(p)) {
                System.clearProperty(p);
            }
        }
        savedDefaultLocale = Locale.getDefault();
        savedFormatLocale = Locale.getDefault(Locale.Category.FORMAT);
        savedDisplayLocale = Locale.getDefault(Locale.Category.DISPLAY);
        Thread.interrupted();
        resetState();
    }

    @AfterEach
    void restorePropsAndReset() {
        Thread.interrupted();
        for (String p : PROPS) {
            restoreProp(p, savedProps.get(p));
        }
        Locale.setDefault(savedDefaultLocale);
        Locale.setDefault(Locale.Category.FORMAT, savedFormatLocale);
        Locale.setDefault(Locale.Category.DISPLAY, savedDisplayLocale);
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
    // 1. L-JVM-01: MethodHandle static setters & mutating toMethodHandle retire
    // -------------------------------------------------------------------------

    @Test
    void methodHandleStaticSettersAndMutatingToMethodHandleRetireWarmLoader(@TempDir Path dir)
            throws Throwable {
        Path classesDir = dir.resolve("classes-ljvm01");
        String targetSrc = ""
                + "package wavel;\n"
                + "import java.lang.invoke.MethodHandle;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.VarHandle;\n"
                + "import java.lang.reflect.Field;\n"
                + "import java.util.function.Function;\n"
                + "public class MhStaticTarget {\n"
                + "    @FunctionalInterface interface FindStaticSetterFn {\n"
                + "        MethodHandle apply(MethodHandles.Lookup l, Class<?> c, String n, Class<?> t) throws Throwable;\n"
                + "    }\n"
                + "    @FunctionalInterface interface UnreflectSetterFn {\n"
                + "        MethodHandle apply(MethodHandles.Lookup l, Field f) throws Throwable;\n"
                + "    }\n"
                + "    public static int x = 0;\n"
                + "    private static int secret = 7;\n"
                + "    public int inst = 0;\n"
                + "    public static void writeViaFindStaticSetter() throws Throwable {\n"
                + "        MethodHandle mh = MethodHandles.lookup().findStaticSetter(MhStaticTarget.class, \"x\", int.class);\n"
                + "        mh.invokeExact(42);\n"
                + "    }\n"
                + "    public static void writeViaFindStaticSetterMethodRef() throws Throwable {\n"
                + "        FindStaticSetterFn fn = MethodHandles.Lookup::findStaticSetter;\n"
                + "        MethodHandle mh = fn.apply(MethodHandles.lookup(), MhStaticTarget.class, \"x\", int.class);\n"
                + "        mh.invokeExact(43);\n"
                + "    }\n"
                + "    public static void writeViaUnreflectStaticSetter() throws Throwable {\n"
                + "        Field f = MhStaticTarget.class.getDeclaredField(\"x\");\n"
                + "        MethodHandle mh = MethodHandles.lookup().unreflectSetter(f);\n"
                + "        mh.invokeExact(55);\n"
                + "    }\n"
                + "    public static void writeViaUnreflectStaticSetterMethodRef() throws Throwable {\n"
                + "        Field f = MhStaticTarget.class.getDeclaredField(\"x\");\n"
                + "        UnreflectSetterFn fn = MethodHandles.Lookup::unreflectSetter;\n"
                + "        MethodHandle mh = fn.apply(MethodHandles.lookup(), f);\n"
                + "        mh.invokeExact(56);\n"
                + "    }\n"
                + "    public static void writeInstanceViaUnreflectSetter() throws Throwable {\n"
                + "        Field f = MhStaticTarget.class.getDeclaredField(\"inst\");\n"
                + "        MhStaticTarget t = new MhStaticTarget();\n"
                + "        MethodHandle mh = MethodHandles.lookup().unreflectSetter(f);\n"
                + "        mh.invokeExact(t, 99);\n"
                + "    }\n"
                + "    public static void writeViaVarHandleToMethodHandleSet() throws Throwable {\n"
                + "        VarHandle vh = MethodHandles.lookup().findStaticVarHandle(MhStaticTarget.class, \"x\", int.class);\n"
                + "        MethodHandle mh = vh.toMethodHandle(VarHandle.AccessMode.SET);\n"
                + "        mh.invokeExact(77);\n"
                + "    }\n"
                + "    public static void writeViaVarHandleToMethodHandleMethodRef() throws Throwable {\n"
                + "        VarHandle vh = MethodHandles.lookup().findStaticVarHandle(MhStaticTarget.class, \"x\", int.class);\n"
                + "        Function<VarHandle.AccessMode, MethodHandle> fn = vh::toMethodHandle;\n"
                + "        MethodHandle mh = fn.apply(VarHandle.AccessMode.GET_AND_ADD);\n"
                + "        int ignored = (int) mh.invokeExact(10);\n"
                + "    }\n"
                + "    public static int readViaVarHandleToMethodHandleGet() throws Throwable {\n"
                + "        VarHandle vh = MethodHandles.lookup().findStaticVarHandle(MhStaticTarget.class, \"x\", int.class);\n"
                + "        MethodHandle mh = vh.toMethodHandle(VarHandle.AccessMode.GET);\n"
                + "        return (int) mh.invokeExact();\n"
                + "    }\n"
                + "    public static void writeInstanceViaVarHandleToMethodHandleSet() throws Throwable {\n"
                + "        VarHandle vh = MethodHandles.lookup().findVarHandle(MhStaticTarget.class, \"inst\", int.class);\n"
                + "        MhStaticTarget t = new MhStaticTarget();\n"
                + "        MethodHandle mh = vh.toMethodHandle(VarHandle.AccessMode.SET);\n"
                + "        mh.invokeExact(t, 88);\n"
                + "    }\n"
                + "    public static int readSecret() { return secret; }\n"
                + "}\n";
        String extDeniedSrc = ""
                + "package wavel;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.reflect.Field;\n"
                + "public class ExtDeniedUnreflect {\n"
                + "    public static void deniedUnreflectSetter() throws Throwable {\n"
                + "        Field f = MhStaticTarget.class.getDeclaredField(\"secret\");\n"
                + "        MethodHandles.lookup().unreflectSetter(f);\n"
                + "    }\n"
                + "}\n";
        String warmMainSrc = ""
                + "package wavel;\n"
                + "import java.lang.invoke.MethodHandle;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "public class WarmMhStaticMain {\n"
                + "    public static int x = 0;\n"
                + "    public static void main(String[] args) throws Throwable {\n"
                + "        if (x != 0) {\n"
                + "            throw new AssertionError(\"Expected x == 0 at epoch start, got \" + x);\n"
                + "        }\n"
                + "        MethodHandle mh = MethodHandles.lookup().findStaticSetter(WarmMhStaticMain.class, \"x\", int.class);\n"
                + "        mh.invokeExact(42);\n"
                + "        if (x != 42) {\n"
                + "            throw new AssertionError(\"Expected x == 42, got \" + x);\n"
                + "        }\n"
                + "    }\n"
                + "}\n";

        Map<String, String> sources = new HashMap<>();
        sources.put("wavel/MhStaticTarget.java", targetSrc);
        sources.put("wavel/ExtDeniedUnreflect.java", extDeniedSrc);
        sources.put("wavel/WarmMhStaticMain.java", warmMainSrc);
        compileSources(classesDir, sources);

        String[] internals = {
                "wavel/MhStaticTarget",
                "wavel/MhStaticTarget$FindStaticSetterFn",
                "wavel/MhStaticTarget$UnreflectSetterFn",
                "wavel/ExtDeniedUnreflect"
        };
        ClassLoader loader = loadTransformedClasses(classesDir, internals, "full", true, false);
        Class<?> targetCls = Class.forName("wavel.MhStaticTarget", true, loader);
        Class<?> extCls = Class.forName("wavel.ExtDeniedUnreflect", true, loader);

        // findStaticSetter -> retires
        RewindStaticUndoLog.beginEpoch();
        targetCls.getMethod("writeViaFindStaticSetter").invoke(null);
        assertEquals(42, targetCls.getField("x").getInt(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch(), "findStaticSetter must require loader retirement");
        assertTrue(RewindStaticUndoLog.getRetireReason().contains("methodhandle_static_setter"));
        targetCls.getField("x").setInt(null, 0);

        // MethodHandles.Lookup::findStaticSetter -> retires
        RewindStaticUndoLog.beginEpoch();
        targetCls.getMethod("writeViaFindStaticSetterMethodRef").invoke(null);
        assertFalse(RewindStaticUndoLog.rollbackEpoch(), "Lookup::findStaticSetter must require loader retirement");
        targetCls.getField("x").setInt(null, 0);

        // unreflectSetter on static field -> retires
        RewindStaticUndoLog.beginEpoch();
        targetCls.getMethod("writeViaUnreflectStaticSetter").invoke(null);
        assertFalse(RewindStaticUndoLog.rollbackEpoch(), "unreflectSetter on static field must retire loader");
        targetCls.getField("x").setInt(null, 0);

        // Lookup::unreflectSetter on static field -> retires
        RewindStaticUndoLog.beginEpoch();
        targetCls.getMethod("writeViaUnreflectStaticSetterMethodRef").invoke(null);
        assertFalse(RewindStaticUndoLog.rollbackEpoch(), "Lookup::unreflectSetter on static field must retire loader");
        targetCls.getField("x").setInt(null, 0);

        // unreflectSetter on instance field -> stays reusable
        RewindStaticUndoLog.beginEpoch();
        targetCls.getMethod("writeInstanceViaUnreflectSetter").invoke(null);
        assertTrue(RewindStaticUndoLog.rollbackEpoch(), "unreflectSetter on instance field must not retire");

        // denied unreflectSetter -> throws IllegalAccessException without retiring
        RewindStaticUndoLog.beginEpoch();
        InvocationTargetException ite = assertThrows(InvocationTargetException.class,
                () -> extCls.getMethod("deniedUnreflectSetter").invoke(null));
        assertInstanceOf(IllegalAccessException.class, ite.getCause());
        assertTrue(RewindStaticUndoLog.rollbackEpoch(), "denied unreflectSetter must not retire");

        // static VarHandle.toMethodHandle(SET) -> retires
        RewindStaticUndoLog.beginEpoch();
        targetCls.getMethod("writeViaVarHandleToMethodHandleSet").invoke(null);
        assertFalse(RewindStaticUndoLog.rollbackEpoch(), "static VarHandle.toMethodHandle(SET) must retire");
        assertTrue(RewindStaticUndoLog.getRetireReason().contains("varhandle_to_methodhandle"));
        targetCls.getField("x").setInt(null, 0);

        // static VarHandle::toMethodHandle(GET_AND_ADD) -> retires
        RewindStaticUndoLog.beginEpoch();
        targetCls.getMethod("writeViaVarHandleToMethodHandleMethodRef").invoke(null);
        assertFalse(RewindStaticUndoLog.rollbackEpoch(), "static VarHandle::toMethodHandle(GET_AND_ADD) must retire");
        targetCls.getField("x").setInt(null, 0);

        // static VarHandle.toMethodHandle(GET) -> stays reusable
        RewindStaticUndoLog.beginEpoch();
        assertEquals(0, targetCls.getMethod("readViaVarHandleToMethodHandleGet").invoke(null));
        assertTrue(RewindStaticUndoLog.rollbackEpoch(), "read-only VarHandle.toMethodHandle(GET) must not retire");

        // instance VarHandle.toMethodHandle(SET) -> stays reusable
        RewindStaticUndoLog.beginEpoch();
        targetCls.getMethod("writeInstanceViaVarHandleToMethodHandleSet").invoke(null);
        assertTrue(RewindStaticUndoLog.rollbackEpoch(), "instance VarHandle.toMethodHandle(SET) must not retire");

        // End-to-end warm server: 3 epochs all see fresh x == 0 because loader retires each epoch
        Process proc = startWarmServer(dir, classesDir, true, dir.resolve("ljvm01-stderr.log"), 5_000L);
        try (BufferedWriter stdin = new BufferedWriter(new OutputStreamWriter(proc.getOutputStream(), StandardCharsets.UTF_8));
             BufferedReader stdout = new BufferedReader(new InputStreamReader(proc.getInputStream(), StandardCharsets.UTF_8))) {
            stdin.write("{\"op\":\"ping\",\"requestId\":\"ljvm01-ping\"}\n");
            stdin.flush();
            assertNotNull(stdout.readLine());

            for (int epoch = 1; epoch <= 3; epoch++) {
                Path runDir = dir.resolve("ljvm01-warm-" + epoch);
                Files.createDirectories(runDir);
                String reqId = "warm-mh-" + epoch;
                stdin.write(buildRunRequest(reqId, reqId, runDir, epoch, "wavel.WarmMhStaticMain", "main", null) + "\n");
                stdin.flush();
                String replyLine = stdout.readLine();
                assertNotNull(replyLine);
                Map<String, Object> reply = RewindRunner.parseJsonObject(replyLine);
                assertEquals(Boolean.TRUE, reply.get("ok"), "epoch " + epoch + ": " + reply);
                @SuppressWarnings("unchecked")
                Map<String, Object> result = (Map<String, Object>) reply.get("result");
                assertEquals("pass", result.get("status"), "epoch " + epoch + ": " + reply);
                assertEquals(Boolean.TRUE, reply.get("reusable"),
                        "Shared loader retirement isolates warm worker process: " + reply);
            }
            stdin.write("{\"op\":\"shutdown\"}\n");
            stdin.flush();
            stdout.readLine();
        }
        assertTrue(proc.waitFor(15, TimeUnit.SECONDS));
        assertEquals(0, proc.exitValue());
        String stderrText = new String(Files.readAllBytes(dir.resolve("ljvm01-stderr.log")), StandardCharsets.UTF_8);
        assertTrue(stderrText.contains("shared loader retired: methodhandle_static_setter:wavel/WarmMhStaticMain.x"),
                "Expected shared loader retirement notice in stderr:\n" + stderrText);
    }

    // -------------------------------------------------------------------------
    // 2. L-JVM-02: Reflective setter method references (Field::set, Field::setInt)
    // -------------------------------------------------------------------------

    @Test
    void reflectiveSetterMethodReferencesPerformStaticUndoAndPreserveCallerAccess(@TempDir Path dir)
            throws Throwable {
        Path classesDir = dir.resolve("classes-ljvm02");
        String targetSrc = ""
                + "package wavel;\n"
                + "import java.lang.reflect.Field;\n"
                + "import java.util.function.BiConsumer;\n"
                + "import java.util.function.ObjIntConsumer;\n"
                + "public class ReflLambdaTarget {\n"
                + "    @FunctionalInterface interface FieldIntSetter {\n"
                + "        void set(Field f, Object target, int val) throws IllegalAccessException;\n"
                + "    }\n"
                + "    @FunctionalInterface interface FieldLongSetter {\n"
                + "        void set(Field f, Object target, long val) throws IllegalAccessException;\n"
                + "    }\n"
                + "    @FunctionalInterface interface FieldObjSetter {\n"
                + "        void set(Field f, Object target, Object val) throws IllegalAccessException;\n"
                + "    }\n"
                + "    public static int pubInt = 0;\n"
                + "    public static long pubLong = 0L;\n"
                + "    static int pkgInt = 0;\n"
                + "    private static int privInt = 7;\n"
                + "    public static void writeUnboundFieldSetInt(int v) throws Exception {\n"
                + "        Field f = ReflLambdaTarget.class.getDeclaredField(\"pubInt\");\n"
                + "        FieldIntSetter setter = Field::setInt;\n"
                + "        setter.set(f, null, v);\n"
                + "    }\n"
                + "    public static void writeUnboundFieldSetLong(long v) throws Exception {\n"
                + "        Field f = ReflLambdaTarget.class.getDeclaredField(\"pubLong\");\n"
                + "        FieldLongSetter setter = Field::setLong;\n"
                + "        setter.set(f, null, v);\n"
                + "    }\n"
                + "    public static void writeBoundFieldSet(Object v) throws Exception {\n"
                + "        Field f = ReflLambdaTarget.class.getDeclaredField(\"pubInt\");\n"
                + "        BiConsumer<Object, Object> setter = wrapObjSetter(f);\n"
                + "        setter.accept(null, v);\n"
                + "    }\n"
                + "    private static BiConsumer<Object, Object> wrapObjSetter(Field f) {\n"
                + "        FieldObjSetter s = Field::set;\n"
                + "        return (t, v) -> {\n"
                + "            try { s.set(f, t, v); } catch (IllegalAccessException e) { throw new RuntimeException(e); }\n"
                + "        };\n"
                + "    }\n"
                + "    public static void writePrivateSameClassViaBoundMethodRef(int v) throws Exception {\n"
                + "        Field f = ReflLambdaTarget.class.getDeclaredField(\"privInt\");\n"
                + "        ObjIntConsumer<Object> setter = (t, val) -> {\n"
                + "            try {\n"
                + "                FieldIntSetter fs = Field::setInt;\n"
                + "                fs.set(f, t, val);\n"
                + "            } catch (IllegalAccessException e) {\n"
                + "                throw new RuntimeException(e);\n"
                + "            }\n"
                + "        };\n"
                + "        setter.accept(null, v);\n"
                + "    }\n"
                + "    public static int readPriv() { return privInt; }\n"
                + "    public static int readPkg() { return pkgInt; }\n"
                + "}\n";
        String samePkgSrc = ""
                + "package wavel;\n"
                + "import java.lang.reflect.Field;\n"
                + "import java.util.function.ObjIntConsumer;\n"
                + "public class SamePkgReflLambdaWriter {\n"
                + "    @FunctionalInterface interface BoundSafeIntSetter {\n"
                + "        void accept(Object target, int val) throws IllegalAccessException;\n"
                + "    }\n"
                + "    public static void writePkgPrivateViaBoundMethodRef(int v) throws Exception {\n"
                + "        Field f = ReflLambdaTarget.class.getDeclaredField(\"pkgInt\");\n"
                + "        BoundSafeIntSetter setter = f::setInt;\n"
                + "        setter.accept(null, v);\n"
                + "    }\n"
                + "}\n";
        String extPkgSrc = ""
                + "package wavel.other;\n"
                + "import java.lang.reflect.Field;\n"
                + "import wavel.ReflLambdaTarget;\n"
                + "public class ExternalReflLambdaWriter {\n"
                + "    @FunctionalInterface interface FieldIntSetter {\n"
                + "        void set(Field f, Object target, int val) throws IllegalAccessException;\n"
                + "    }\n"
                + "    public static void writePrivateViaMethodRef() throws Exception {\n"
                + "        Field f = ReflLambdaTarget.class.getDeclaredField(\"privInt\");\n"
                + "        FieldIntSetter setter = Field::setInt;\n"
                + "        setter.set(f, null, 55);\n"
                + "    }\n"
                + "}\n";

        Map<String, String> sources = new HashMap<>();
        sources.put("wavel/ReflLambdaTarget.java", targetSrc);
        sources.put("wavel/SamePkgReflLambdaWriter.java", samePkgSrc);
        sources.put("wavel/other/ExternalReflLambdaWriter.java", extPkgSrc);
        compileSources(classesDir, sources);

        String[] internals = {
                "wavel/ReflLambdaTarget",
                "wavel/ReflLambdaTarget$FieldIntSetter",
                "wavel/ReflLambdaTarget$FieldLongSetter",
                "wavel/ReflLambdaTarget$FieldObjSetter",
                "wavel/SamePkgReflLambdaWriter",
                "wavel/SamePkgReflLambdaWriter$BoundSafeIntSetter",
                "wavel/other/ExternalReflLambdaWriter",
                "wavel/other/ExternalReflLambdaWriter$FieldIntSetter"
        };
        ClassLoader loader = loadTransformedClasses(classesDir, internals, "full", true, false);
        Class<?> targetCls = Class.forName("wavel.ReflLambdaTarget", true, loader);
        Class<?> samePkgCls = Class.forName("wavel.SamePkgReflLambdaWriter", true, loader);
        Class<?> extPkgCls = Class.forName("wavel.other.ExternalReflLambdaWriter", true, loader);

        for (int epoch = 1; epoch <= 4; epoch++) {
            RewindStaticUndoLog.beginEpoch();
            assertEquals(0, targetCls.getField("pubInt").getInt(null));
            assertEquals(0L, targetCls.getField("pubLong").getLong(null));
            assertEquals(0, targetCls.getMethod("readPkg").invoke(null));
            assertEquals(7, targetCls.getMethod("readPriv").invoke(null));

            targetCls.getMethod("writeUnboundFieldSetInt", int.class).invoke(null, 40 + epoch);
            assertEquals(40 + epoch, targetCls.getField("pubInt").getInt(null));
            assertTrue(RewindHooks.isFieldInvalidated("wavel/ReflLambdaTarget", "pubInt"));

            targetCls.getMethod("writeUnboundFieldSetLong", long.class).invoke(null, 1234567890123L + epoch);
            assertEquals(1234567890123L + epoch, targetCls.getField("pubLong").getLong(null));

            targetCls.getMethod("writeBoundFieldSet", Object.class).invoke(null, Integer.valueOf(90 + epoch));
            assertEquals(90 + epoch, targetCls.getField("pubInt").getInt(null));

            targetCls.getMethod("writePrivateSameClassViaBoundMethodRef", int.class).invoke(null, 100 + epoch);
            assertEquals(100 + epoch, targetCls.getMethod("readPriv").invoke(null));

            samePkgCls.getMethod("writePkgPrivateViaBoundMethodRef", int.class).invoke(null, 200 + epoch);
            assertEquals(200 + epoch, targetCls.getMethod("readPkg").invoke(null));

            assertTrue(RewindStaticUndoLog.rollbackEpoch(), "retire=" + RewindStaticUndoLog.getRetireReason());
            assertEquals(0, targetCls.getField("pubInt").getInt(null));
            assertEquals(0L, targetCls.getField("pubLong").getLong(null));
            assertEquals(0, targetCls.getMethod("readPkg").invoke(null));
            assertEquals(7, targetCls.getMethod("readPriv").invoke(null));
        }

        // Cross-package unauthorized access via Field::setInt still throws IllegalAccessException
        RewindStaticUndoLog.beginEpoch();
        InvocationTargetException ite = assertThrows(InvocationTargetException.class,
                () -> extPkgCls.getMethod("writePrivateViaMethodRef").invoke(null));
        assertInstanceOf(IllegalAccessException.class, ite.getCause());
        assertEquals(7, targetCls.getMethod("readPriv").invoke(null));
        assertTrue(RewindStaticUndoLog.rollbackEpoch());
    }

    // -------------------------------------------------------------------------
    // 3. L-JVM-03: Failed compareAndExchangeRelease yields & avoids phantom HB
    // -------------------------------------------------------------------------

    @Test
    void failedCompareAndExchangeReleaseYieldsInSpinLoopWithoutRecordingPhantomHb(@TempDir Path dir)
            throws Throwable {
        Path classesDir = dir.resolve("classes-ljvm03");
        String src = ""
                + "package wavel;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.VarHandle;\n"
                + "public class ReleaseExchangeSpinTarget {\n"
                + "    private static final VarHandle STATE;\n"
                + "    static {\n"
                + "        try {\n"
                + "            STATE = MethodHandles.lookup().findStaticVarHandle(\n"
                + "                    ReleaseExchangeSpinTarget.class, \"state\", int.class);\n"
                + "        } catch (ReflectiveOperationException e) {\n"
                + "            throw new ExceptionInInitializerError(e);\n"
                + "        }\n"
                + "    }\n"
                + "    public static volatile int state = 1;\n"
                + "    public static int payload = 0;\n"
                + "    public static int spinReleaseExchange() throws InterruptedException {\n"
                + "        state = 1;\n"
                + "        payload = 0;\n"
                + "        Thread spinner = new Thread(() -> {\n"
                + "            while ((int) STATE.compareAndExchangeRelease(0, 2) != 0) {\n"
                + "            }\n"
                + "        }, \"cae-release-spinner\");\n"
                + "        Thread releaser = new Thread(() -> {\n"
                + "            payload = 42;\n"
                + "            STATE.setRelease(0);\n"
                + "        }, \"cae-release-releaser\");\n"
                + "        spinner.start();\n"
                + "        releaser.start();\n"
                + "        spinner.join();\n"
                + "        releaser.join();\n"
                + "        int seenState = (int) STATE.getAcquire();\n"
                + "        if (seenState != 2 || payload != 42) {\n"
                + "            throw new AssertionError(\"Unexpected state=\" + seenState + \" payload=\" + payload);\n"
                + "        }\n"
                + "        return payload;\n"
                + "    }\n"
                + "    public static void nonAccessVarHandleLoop() {\n"
                + "        for (int i = 0; i < 4; i++) {\n"
                + "            if (STATE.varType() != int.class) {\n"
                + "                throw new AssertionError(\"Unexpected varType\");\n"
                + "            }\n"
                + "        }\n"
                + "    }\n"
                + "    public static boolean failedReleaseExchangeLeavesDataRace() throws InterruptedException {\n"
                + "        state = 1;\n"
                + "        payload = 0;\n"
                + "        int[] seen = new int[2];\n"
                + "        Thread writer = new Thread(() -> {\n"
                + "            payload = 99;\n"
                + "            // Expected 0 does not match state=1, so compareAndExchangeRelease fails (no release HB).\n"
                + "            seen[0] = (int) STATE.compareAndExchangeRelease(0, 2);\n"
                + "        }, \"cae-fail-writer\");\n"
                + "        Thread reader = new Thread(() -> {\n"
                + "            int s = (int) STATE.getAcquire();\n"
                + "            int p = payload;\n"
                + "            seen[1] = (s == 1 && p == 99) ? 1 : 0;\n"
                + "        }, \"cae-fail-reader\");\n"
                + "        writer.start();\n"
                + "        reader.start();\n"
                + "        writer.join();\n"
                + "        reader.join();\n"
                + "        return seen[1] == 1;\n"
                + "    }\n"
                + "}\n";

        compileSources(classesDir, Collections.singletonMap("wavel/ReleaseExchangeSpinTarget.java", src));
        ClassLoader loader = loadTransformedClasses(
                classesDir, new String[] { "wavel/ReleaseExchangeSpinTarget" }, "full", false, true);
        Class<?> targetCls = Class.forName("wavel.ReleaseExchangeSpinTarget", true, loader);

        // Verify spin loop never deadlocks or exhausts maxSteps when tracking() is true
        for (long seed = 1L; seed <= 6L; seed++) {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("spin-" + seed), seed);
            cfg.staleReads = true;
            cfg.detectRaces = true;
            cfg.detectCheckThenAct = true;
            cfg.maxSteps = 20_000L;
            cfg.strategy = (seed % 2 == 0) ? RewindScheduler.Strategy.RANDOM : RewindScheduler.Strategy.PCT;

            RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched ->
                    assertEquals(42, targetCls.getMethod("spinReleaseExchange").invoke(null)));
            assertEquals("pass", res.status, "Spin loop failed on seed " + seed + ": " + res.failure);
        }

        // Verify failed compareAndExchangeRelease does NOT record a spurious release HB edge
        boolean sawUnsynchronizedRead = false;
        for (long seed = 1L; seed <= 12L; seed++) {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("fail-hb-" + seed), seed);
            cfg.detectRaces = true;
            cfg.staleReads = false;
            boolean[] observed = new boolean[1];
            RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched ->
                    observed[0] = Boolean.TRUE.equals(
                            targetCls.getMethod("failedReleaseExchangeLeavesDataRace").invoke(null)));
            assertEquals("pass", res.status);
            if (observed[0]) {
                sawUnsynchronizedRead = true;
                assertFalse(eventsWithOp(cfg.runDir, "diag.data_race").isEmpty(),
                        "Failed compareAndExchangeRelease must not suppress payload data race (seed " + seed + ")");
            }
        }
        assertTrue(sawUnsynchronizedRead, "Expected at least one schedule where reader saw payload=99 after failed CAE");

        // Verify TwoPassMethodAnalyzer does not suppress syncFreeLoopBackEdge for non-access VarHandle.varType()
        byte[] raw = Files.readAllBytes(classesDir.resolve("wavel/ReleaseExchangeSpinTarget.class"));
        TwoPassMethodAnalyzer.ClassAnalysis analysis = TwoPassMethodAnalyzer.analyze(
                raw, ClassSummaryIndex.empty(), true, false, false, false, false, null);
        TwoPassMethodAnalyzer.MethodAnalysis nonAccessLoop =
                analysis.getMethod("nonAccessVarHandleLoop", "()V");
        assertNotNull(nonAccessLoop);
        assertFalse(nonAccessLoop.syncFreeLoopBackEdgeIndices.isEmpty(),
                "Loop calling only VarHandle.varType() must retain a sync-free loop back-edge hook");
    }

    // -------------------------------------------------------------------------
    // 4. L-JVM-04: Denied reflective writes do not initialize classes prematurely
    // -------------------------------------------------------------------------

    @Test
    void deniedReflectiveWritesDoNotInitializeClassPrematurely(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-ljvm04");
        String trackerSrc = ""
                + "package wavel;\n"
                + "public class ClinitTracker {\n"
                + "    public static int clinitCount = 0;\n"
                + "}\n";
        String secretSrc = ""
                + "package wavel;\n"
                + "public class UninitializedSecret {\n"
                + "    static {\n"
                + "        ClinitTracker.clinitCount++;\n"
                + "    }\n"
                + "    private static int secret = 7;\n"
                + "    static int pkgSecret = 11;\n"
                + "    public static int readPkgSecret() { return pkgSecret; }\n"
                + "}\n";
        String deniedWriterSrc = ""
                + "package wavel.other;\n"
                + "import java.lang.reflect.Field;\n"
                + "import wavel.UninitializedSecret;\n"
                + "public class DeniedWriter {\n"
                + "    @FunctionalInterface interface FieldIntSetter {\n"
                + "        void set(Field f, Object target, int val) throws IllegalAccessException;\n"
                + "    }\n"
                + "    public static void writeDirect() throws Exception {\n"
                + "        Field f = UninitializedSecret.class.getDeclaredField(\"secret\");\n"
                + "        f.setInt(null, 55);\n"
                + "    }\n"
                + "    public static void writeViaMethodRef() throws Exception {\n"
                + "        Field f = UninitializedSecret.class.getDeclaredField(\"secret\");\n"
                + "        FieldIntSetter setter = Field::setInt;\n"
                + "        setter.set(f, null, 55);\n"
                + "    }\n"
                + "}\n";
        String allowedPkgWriterSrc = ""
                + "package wavel;\n"
                + "import java.lang.reflect.Field;\n"
                + "public class SamePkgAllowedWriter {\n"
                + "    public static void writePkg() throws Exception {\n"
                + "        Field f = UninitializedSecret.class.getDeclaredField(\"pkgSecret\");\n"
                + "        f.setInt(null, 88);\n"
                + "    }\n"
                + "}\n";

        Map<String, String> sources = new HashMap<>();
        sources.put("wavel/ClinitTracker.java", trackerSrc);
        sources.put("wavel/UninitializedSecret.java", secretSrc);
        sources.put("wavel/other/DeniedWriter.java", deniedWriterSrc);
        sources.put("wavel/SamePkgAllowedWriter.java", allowedPkgWriterSrc);
        compileSources(classesDir, sources);

        String[] internals = {
                "wavel/ClinitTracker",
                "wavel/UninitializedSecret",
                "wavel/other/DeniedWriter",
                "wavel/other/DeniedWriter$FieldIntSetter",
                "wavel/SamePkgAllowedWriter"
        };

        // 1) Direct denied write must throw IllegalAccessException and NOT run UninitializedSecret.<clinit>
        ClassLoader loader1 = loadTransformedClasses(classesDir, internals, "full", true, false);
        Class<?> tracker1 = Class.forName("wavel.ClinitTracker", true, loader1);
        Class<?> denied1 = Class.forName("wavel.other.DeniedWriter", true, loader1);
        RewindStaticUndoLog.beginEpoch();
        InvocationTargetException ite1 = assertThrows(InvocationTargetException.class,
                () -> denied1.getMethod("writeDirect").invoke(null));
        assertInstanceOf(IllegalAccessException.class, ite1.getCause());
        assertEquals(0, tracker1.getField("clinitCount").getInt(null),
                "Denied Field.setInt must NOT initialize UninitializedSecret prematurely");
        assertTrue(RewindStaticUndoLog.rollbackEpoch());

        // 2) Method-ref denied write (Field::setInt) must also throw IllegalAccessException and NOT run <clinit>
        ClassLoader loader2 = loadTransformedClasses(classesDir, internals, "full", true, false);
        Class<?> tracker2 = Class.forName("wavel.ClinitTracker", true, loader2);
        Class<?> denied2 = Class.forName("wavel.other.DeniedWriter", true, loader2);
        RewindStaticUndoLog.beginEpoch();
        InvocationTargetException ite2 = assertThrows(InvocationTargetException.class,
                () -> denied2.getMethod("writeViaMethodRef").invoke(null));
        assertInstanceOf(IllegalAccessException.class, ite2.getCause());
        assertEquals(0, tracker2.getField("clinitCount").getInt(null),
                "Denied Field::setInt must NOT initialize UninitializedSecret prematurely");
        assertTrue(RewindStaticUndoLog.rollbackEpoch());

        // 3) Direct RewindHooks.onReflectiveFieldWrite call does not force <clinit> and conservatively retires
        ClassLoader loader3 = loadTransformedClasses(classesDir, internals, "full", true, false);
        Class<?> tracker3 = Class.forName("wavel.ClinitTracker", true, loader3);
        Class<?> uninitSecret3 = Class.forName("wavel.UninitializedSecret", false, loader3);
        Field secretField3 = uninitSecret3.getDeclaredField("secret");
        RewindStaticUndoLog.beginEpoch();
        RewindHooks.onReflectiveFieldWrite(secretField3, null, "DirectHook.java", 1);
        assertEquals(0, tracker3.getField("clinitCount").getInt(null),
                "Direct onReflectiveFieldWrite must not force <clinit>");
        assertFalse(RewindStaticUndoLog.rollbackEpoch(),
                "Direct onReflectiveFieldWrite on uninitialized non-public field must conservatively retire");

        // 4) Allowed package-private write on uninitialized class succeeds, runs <clinit> once, and retires loader
        ClassLoader loader4 = loadTransformedClasses(classesDir, internals, "full", true, false);
        Class<?> tracker4 = Class.forName("wavel.ClinitTracker", true, loader4);
        Class<?> allowed4 = Class.forName("wavel.SamePkgAllowedWriter", true, loader4);
        RewindStaticUndoLog.beginEpoch();
        allowed4.getMethod("writePkg").invoke(null);
        assertEquals(1, tracker4.getField("clinitCount").getInt(null));
        Class<?> secret4 = Class.forName("wavel.UninitializedSecret", false, loader4);
        assertEquals(88, secret4.getMethod("readPkgSecret").invoke(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch(),
                "Allowed write to uninitialized package-private static field must retire loader");
    }

    // -------------------------------------------------------------------------
    // 5. L-JVM-05: Floating-point compareAndExchange matches JVM bitwise semantics
    // -------------------------------------------------------------------------

    @Test
    void floatingPointCompareAndExchangeMatchesJvmBitwiseSemantics(@TempDir Path dir) throws Throwable {
        assertTrue(RewindVarHandles.floatBitsEqual(Float.NaN, Float.NaN));
        assertFalse(RewindVarHandles.floatBitsEqual(+0.0f, -0.0f));
        assertFalse(RewindVarHandles.floatBitsEqual(Float.intBitsToFloat(0x7fc00001), Float.NaN));

        assertTrue(RewindVarHandles.doubleBitsEqual(Double.NaN, Double.NaN));
        assertFalse(RewindVarHandles.doubleBitsEqual(+0.0d, -0.0d));
        assertFalse(RewindVarHandles.doubleBitsEqual(Double.longBitsToDouble(0x7ff8000000000001L), Double.NaN));

        Path classesDir = dir.resolve("classes-ljvm05");
        String src = ""
                + "package wavel;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.VarHandle;\n"
                + "public class FloatDoubleCaeTarget {\n"
                + "    private static final VarHandle FH;\n"
                + "    private static final VarHandle DH;\n"
                + "    static {\n"
                + "        try {\n"
                + "            FH = MethodHandles.lookup().findStaticVarHandle(\n"
                + "                    FloatDoubleCaeTarget.class, \"fVal\", float.class);\n"
                + "            DH = MethodHandles.lookup().findStaticVarHandle(\n"
                + "                    FloatDoubleCaeTarget.class, \"dVal\", double.class);\n"
                + "        } catch (ReflectiveOperationException e) {\n"
                + "            throw new ExceptionInInitializerError(e);\n"
                + "        }\n"
                + "    }\n"
                + "    public static volatile float fVal = 0.0f;\n"
                + "    public static volatile double dVal = 0.0d;\n"
                + "    public static int payload = 0;\n"
                + "    public static boolean nanFloatSuccessPubSub() throws InterruptedException {\n"
                + "        fVal = Float.NaN;\n"
                + "        payload = 0;\n"
                + "        boolean[] saw = new boolean[1];\n"
                + "        Thread pub = new Thread(() -> {\n"
                + "            payload = 42;\n"
                + "            float prev = (float) FH.compareAndExchangeRelease(Float.NaN, 1.0f);\n"
                + "            if (!Float.isNaN(prev)) throw new AssertionError(\"Expected NaN witness\");\n"
                + "        }, \"float-nan-pub\");\n"
                + "        Thread sub = new Thread(() -> {\n"
                + "            if ((float) FH.getAcquire() == 1.0f) {\n"
                + "                saw[0] = (payload == 42);\n"
                + "            }\n"
                + "        }, \"float-nan-sub\");\n"
                + "        pub.start(); sub.start(); pub.join(); sub.join();\n"
                + "        return saw[0];\n"
                + "    }\n"
                + "    public static boolean nanDoubleSuccessPubSub() throws InterruptedException {\n"
                + "        dVal = Double.NaN;\n"
                + "        payload = 0;\n"
                + "        boolean[] saw = new boolean[1];\n"
                + "        Thread pub = new Thread(() -> {\n"
                + "            payload = 77;\n"
                + "            double prev = (double) DH.compareAndExchangeRelease(Double.NaN, 1.0d);\n"
                + "            if (!Double.isNaN(prev)) throw new AssertionError(\"Expected NaN witness\");\n"
                + "        }, \"double-nan-pub\");\n"
                + "        Thread sub = new Thread(() -> {\n"
                + "            if ((double) DH.getAcquire() == 1.0d) {\n"
                + "                saw[0] = (payload == 77);\n"
                + "            }\n"
                + "        }, \"double-nan-sub\");\n"
                + "        pub.start(); sub.start(); pub.join(); sub.join();\n"
                + "        return saw[0];\n"
                + "    }\n"
                + "    public static boolean signedZeroFloatFailDoesNotEstablishHb() throws InterruptedException {\n"
                + "        fVal = +0.0f;\n"
                + "        payload = 0;\n"
                + "        boolean[] saw = new boolean[1];\n"
                + "        Thread pub = new Thread(() -> {\n"
                + "            payload = 13;\n"
                + "            // +0.0f != -0.0f bitwise: exchange MUST fail\n"
                + "            float prev = (float) FH.compareAndExchangeRelease(-0.0f, 1.0f);\n"
                + "            if (Float.floatToRawIntBits(prev) != 0) throw new AssertionError(\"Expected +0.0f\");\n"
                + "        }, \"float-zero-pub\");\n"
                + "        Thread sub = new Thread(() -> {\n"
                + "            float v = (float) FH.getAcquire();\n"
                + "            if (Float.floatToRawIntBits(v) != 0) throw new AssertionError(\"Expected +0.0f still\");\n"
                + "            saw[0] = (payload == 13);\n"
                + "        }, \"float-zero-sub\");\n"
                + "        pub.start(); sub.start(); pub.join(); sub.join();\n"
                + "        return saw[0];\n"
                + "    }\n"
                + "    public static boolean signedZeroDoubleFailDoesNotEstablishHb() throws InterruptedException {\n"
                + "        dVal = +0.0d;\n"
                + "        payload = 0;\n"
                + "        boolean[] saw = new boolean[1];\n"
                + "        Thread pub = new Thread(() -> {\n"
                + "            payload = 29;\n"
                + "            double prev = (double) DH.compareAndExchangeRelease(-0.0d, 1.0d);\n"
                + "            if (Double.doubleToRawLongBits(prev) != 0L) throw new AssertionError(\"Expected +0.0d\");\n"
                + "        }, \"double-zero-pub\");\n"
                + "        Thread sub = new Thread(() -> {\n"
                + "            double v = (double) DH.getAcquire();\n"
                + "            if (Double.doubleToRawLongBits(v) != 0L) throw new AssertionError(\"Expected +0.0d still\");\n"
                + "            saw[0] = (payload == 29);\n"
                + "        }, \"double-zero-sub\");\n"
                + "        pub.start(); sub.start(); pub.join(); sub.join();\n"
                + "        return saw[0];\n"
                + "    }\n"
                + "}\n";

        compileSources(classesDir, Collections.singletonMap("wavel/FloatDoubleCaeTarget.java", src));
        ClassLoader loader = loadTransformedClasses(
                classesDir, new String[] { "wavel/FloatDoubleCaeTarget" }, "full", false, true);
        Class<?> targetCls = Class.forName("wavel.FloatDoubleCaeTarget", true, loader);

        int nanFloatObserved = 0;
        int nanDoubleObserved = 0;
        int zeroFloatRaceObserved = 0;
        int zeroDoubleRaceObserved = 0;

        for (long seed = 1L; seed <= 12L; seed++) {
            RewindScheduler.SessionConfig fNanCfg = baseConfig(dir.resolve("fnan-" + seed), seed);
            fNanCfg.detectRaces = true;
            fNanCfg.staleReads = true;
            boolean[] fSaw = new boolean[1];
            RewindScheduler.SessionResult fRes = runSessionReturningResult(fNanCfg, sched ->
                    fSaw[0] = Boolean.TRUE.equals(targetCls.getMethod("nanFloatSuccessPubSub").invoke(null)));
            assertEquals("pass", fRes.status);
            if (fSaw[0]) {
                nanFloatObserved++;
                assertTrue(eventsWithOp(fNanCfg.runDir, "diag.data_race").isEmpty(),
                        "Successful float NaN compareAndExchangeRelease must establish release HB (seed " + seed + ")");
            }

            RewindScheduler.SessionConfig dNanCfg = baseConfig(dir.resolve("dnan-" + seed), seed);
            dNanCfg.detectRaces = true;
            dNanCfg.staleReads = true;
            boolean[] dSaw = new boolean[1];
            RewindScheduler.SessionResult dRes = runSessionReturningResult(dNanCfg, sched ->
                    dSaw[0] = Boolean.TRUE.equals(targetCls.getMethod("nanDoubleSuccessPubSub").invoke(null)));
            assertEquals("pass", dRes.status);
            if (dSaw[0]) {
                nanDoubleObserved++;
                assertTrue(eventsWithOp(dNanCfg.runDir, "diag.data_race").isEmpty(),
                        "Successful double NaN compareAndExchangeRelease must establish release HB (seed " + seed + ")");
            }

            RewindScheduler.SessionConfig fZeroCfg = baseConfig(dir.resolve("fzero-" + seed), seed);
            fZeroCfg.detectRaces = true;
            fZeroCfg.staleReads = false;
            boolean[] fzSaw = new boolean[1];
            RewindScheduler.SessionResult fzRes = runSessionReturningResult(fZeroCfg, sched ->
                    fzSaw[0] = Boolean.TRUE.equals(
                            targetCls.getMethod("signedZeroFloatFailDoesNotEstablishHb").invoke(null)));
            assertEquals("pass", fzRes.status);
            if (fzSaw[0]) {
                zeroFloatRaceObserved++;
                assertFalse(eventsWithOp(fZeroCfg.runDir, "diag.data_race").isEmpty(),
                        "Failed +0.0f/-0.0f compareAndExchangeRelease must NOT record phantom release HB (seed " + seed + ")");
            }

            RewindScheduler.SessionConfig dZeroCfg = baseConfig(dir.resolve("dzero-" + seed), seed);
            dZeroCfg.detectRaces = true;
            dZeroCfg.staleReads = false;
            boolean[] dzSaw = new boolean[1];
            RewindScheduler.SessionResult dzRes = runSessionReturningResult(dZeroCfg, sched ->
                    dzSaw[0] = Boolean.TRUE.equals(
                            targetCls.getMethod("signedZeroDoubleFailDoesNotEstablishHb").invoke(null)));
            assertEquals("pass", dzRes.status);
            if (dzSaw[0]) {
                zeroDoubleRaceObserved++;
                assertFalse(eventsWithOp(dZeroCfg.runDir, "diag.data_race").isEmpty(),
                        "Failed +0.0d/-0.0d compareAndExchangeRelease must NOT record phantom release HB (seed " + seed + ")");
            }
        }
        assertTrue(nanFloatObserved > 0);
        assertTrue(nanDoubleObserved > 0);
        assertTrue(zeroFloatRaceObserved > 0);
        assertTrue(zeroDoubleRaceObserved > 0);
    }

    // -------------------------------------------------------------------------
    // 6. L-JVM-06: Closing a shared loader clears undo reflective cache
    // -------------------------------------------------------------------------

    @Test
    void closingSharedLoaderClearsUndoCacheReferencesWhilePreservingSlotIds(@TempDir Path dir)
            throws Throwable {
        Path classesDir = dir.resolve("classes-ljvm06");
        String cellSrc = ""
                + "package wavel;\n"
                + "public class W6Cell {\n"
                + "    public static int value = 1;\n"
                + "    public static void main(String[] args) {\n"
                + "        if (value != 1) throw new AssertionError(\"dirty value=\" + value);\n"
                + "        value = 99;\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Collections.singletonMap("wavel/W6Cell.java", cellSrc));

        Map<String, byte[]> raw1 = Collections.singletonMap(
                "wavel/W6Cell.class", Files.readAllBytes(classesDir.resolve("wavel/W6Cell.class")));
        Map<String, byte[]> trans1 = Collections.singletonMap(
                "wavel/W6Cell", raw1.get("wavel/W6Cell.class"));
        MapResourceClassLoader loader1 = new MapResourceClassLoader(
                WaveLJvmFixesTest.class.getClassLoader(), raw1, trans1);
        Class<?> cls1 = Class.forName("wavel.W6Cell", true, loader1);

        int slot = RewindStaticUndoLog.registerStaticField("wavel/W6Cell", "value", "I");
        RewindStaticUndoLog.beginEpoch();
        RewindStaticUndoLog.onBeforePutStatic(cls1, slot);
        cls1.getField("value").setInt(null, 42);
        assertTrue(RewindStaticUndoLog.rollbackEpoch());
        assertEquals(1, cls1.getField("value").getInt(null));

        Method cachedOwnerGetter = RewindStaticUndoLog.class.getDeclaredMethod("cachedOwnerClassForTest", int.class);
        cachedOwnerGetter.setAccessible(true);
        assertSame(cls1, cachedOwnerGetter.invoke(null, slot));

        WeakReference<ClassLoader> loader1Ref = new WeakReference<>(loader1);
        cls1 = null;
        loader1 = null;

        // Clear reflective cache as RewindRunner does on config change / thread-related loader discard
        RewindStaticUndoLog.clearReflectiveCache();
        assertNull(cachedOwnerGetter.invoke(null, slot), "cachedOwnerClass must be cleared");
        assertEquals(slot, RewindStaticUndoLog.registerStaticField("wavel/W6Cell", "value", "I"),
                "Numeric slot ID must be preserved across reflective cache invalidation");

        for (int i = 0; i < 12 && loader1Ref.get() != null; i++) {
            System.gc();
            Thread.sleep(10L);
        }
        assertNull(loader1Ref.get(), "Cleared undo cache must not strongly pin discarded ClassLoader");

        // A new loader reuses the same numeric slot ID cleanly
        MapResourceClassLoader loader2 = new MapResourceClassLoader(
                WaveLJvmFixesTest.class.getClassLoader(), raw1, trans1);
        Class<?> cls2 = Class.forName("wavel.W6Cell", true, loader2);
        RewindStaticUndoLog.beginEpoch();
        RewindStaticUndoLog.onBeforePutStatic(cls2, slot);
        cls2.getField("value").setInt(null, 77);
        assertTrue(RewindStaticUndoLog.rollbackEpoch());
        assertEquals(1, cls2.getField("value").getInt(null));
        assertSame(cls2, cachedOwnerGetter.invoke(null, slot));

        // End-to-end warm server: configuration key change replaces sharedUndoLoader & clears cache cleanly
        Process proc = startWarmServer(dir, classesDir, true, dir.resolve("ljvm06-stderr.log"), 5_000L);
        try (BufferedWriter stdin = new BufferedWriter(new OutputStreamWriter(proc.getOutputStream(), StandardCharsets.UTF_8));
             BufferedReader stdout = new BufferedReader(new InputStreamReader(proc.getInputStream(), StandardCharsets.UTF_8))) {
            stdin.write("{\"op\":\"ping\",\"requestId\":\"ljvm06-ping\"}\n");
            stdin.flush();
            assertNotNull(stdout.readLine());

            String[] grans = { "field", "full", "full" };
            for (int i = 0; i < grans.length; i++) {
                Path runDir = dir.resolve("ljvm06-warm-" + i);
                Files.createDirectories(runDir);
                String reqId = "warm-cfg-" + i;
                String extra = ",\"granularity\":\"" + grans[i] + "\"";
                stdin.write(buildRunRequest(reqId, reqId, runDir, i + 1L, "wavel.W6Cell", "main", extra) + "\n");
                stdin.flush();
                String replyLine = stdout.readLine();
                assertNotNull(replyLine);
                Map<String, Object> reply = RewindRunner.parseJsonObject(replyLine);
                assertEquals(Boolean.TRUE, reply.get("ok"), "run " + i + ": " + reply);
                @SuppressWarnings("unchecked")
                Map<String, Object> result = (Map<String, Object>) reply.get("result");
                assertEquals("pass", result.get("status"), "run " + i + ": " + reply);
                assertEquals(Boolean.TRUE, reply.get("reusable"), "run " + i + ": " + reply);
            }
            stdin.write("{\"op\":\"shutdown\"}\n");
            stdin.flush();
            stdout.readLine();
        }
        assertTrue(proc.waitFor(15, TimeUnit.SECONDS));
        assertEquals(0, proc.exitValue());
    }

    // -------------------------------------------------------------------------
    // 7. L-JVM-07: StateSnapshot includes user.dir in system property comparison
    // -------------------------------------------------------------------------

    @Test
    void stateSnapshotDetectsUserDirPropertyChangesIndependentlyOfCwd(@TempDir Path dir) {
        String origUserDir = System.getProperty("user.dir");
        try {
            StateSnapshot before = StateSnapshot.capture(null);
            String fakeUserDir = dir.resolve("mutated-user-dir").toAbsolutePath().toString();
            System.setProperty("user.dir", fakeUserDir);
            StateSnapshot after = StateSnapshot.capture(null);

            String diff = before.diff(after);
            assertNotNull(diff, "Mutating user.dir system property must be reported by StateSnapshot.diff");
            assertTrue(diff.contains("sysprop[user.dir] changed="), "Unexpected diff: " + diff);
            assertEquals(before.cwd, after.cwd, "Independent cwd check must still track Path cwd separately");
        } finally {
            restoreProp("user.dir", origUserDir);
        }
    }

    // -------------------------------------------------------------------------
    // 8. L-JVM-08: StateSnapshot detects category-specific Locale leaks
    // -------------------------------------------------------------------------

    @Test
    void stateSnapshotDetectsCategorySpecificLocaleLeaks() {
        Locale origDefault = Locale.getDefault();
        Locale origFormat = Locale.getDefault(Locale.Category.FORMAT);
        Locale origDisplay = Locale.getDefault(Locale.Category.DISPLAY);
        try {
            StateSnapshot cleanBefore = StateSnapshot.capture(null);
            StateSnapshot cleanAfter = StateSnapshot.capture(null);
            assertNull(cleanBefore.diff(cleanAfter));

            Locale altFormat = origFormat.equals(Locale.JAPAN) ? Locale.FRANCE : Locale.JAPAN;
            Locale.setDefault(Locale.Category.FORMAT, altFormat);
            StateSnapshot formatAfter = StateSnapshot.capture(null);
            assertEquals(cleanBefore.localeTag, formatAfter.localeTag,
                    "Category.FORMAT change leaves Locale.getDefault() unchanged");
            String formatDiff = cleanBefore.diff(formatAfter);
            assertNotNull(formatDiff, "Category.FORMAT change must be detected");
            assertTrue(formatDiff.contains("locale.format="), "Unexpected diff: " + formatDiff);
            assertFalse(formatDiff.contains("locale.display="), "Unchanged DISPLAY must not appear: " + formatDiff);

            Locale.setDefault(Locale.Category.FORMAT, origFormat);
            Locale altDisplay = origDisplay.equals(Locale.GERMANY) ? Locale.CANADA_FRENCH : Locale.GERMANY;
            Locale.setDefault(Locale.Category.DISPLAY, altDisplay);
            StateSnapshot displayAfter = StateSnapshot.capture(null);
            assertEquals(cleanBefore.localeTag, displayAfter.localeTag,
                    "Category.DISPLAY change leaves Locale.getDefault() unchanged");
            String displayDiff = cleanBefore.diff(displayAfter);
            assertNotNull(displayDiff, "Category.DISPLAY change must be detected");
            assertTrue(displayDiff.contains("locale.display="), "Unexpected diff: " + displayDiff);
            assertFalse(displayDiff.contains("locale.format="), "Unchanged FORMAT must not appear: " + displayDiff);
        } finally {
            Locale.setDefault(origDefault);
            Locale.setDefault(Locale.Category.FORMAT, origFormat);
            Locale.setDefault(Locale.Category.DISPLAY, origDisplay);
        }
    }

    // ---- helpers ----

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
                WaveLJvmFixesTest.class.getClassLoader(), rawMap, transMap);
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
        Path jarPath = tempDir.resolve("rewind-agent-wavel.jar");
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
