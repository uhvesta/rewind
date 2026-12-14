package dev.rewind;

import dev.rewind.agent.BytecodeCache;
import dev.rewind.agent.ClassSummaryIndex;
import dev.rewind.agent.RewindAgent;
import dev.rewind.agent.RewindClassTransformer;
import dev.rewind.agent.RewindRunner;
import dev.rewind.rt.EventLog;
import dev.rewind.rt.EventLog.CanonicalEvent;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindInstrumentationCoverage;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindStaticUndoLog;
import dev.rewind.rt.RewindThread;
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
import java.lang.invoke.WrongMethodTypeException;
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
public class WaveTJvmFixesTest {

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

    @FunctionalInterface
    private interface ThrowingRunnable {
        void run() throws Throwable;
    }

    private static RewindThread spawn(ThrowingRunnable body) {
        RewindThread t = new RewindThread(() -> {
            try {
                body.run();
            } catch (RuntimeException | Error e) {
                throw e;
            } catch (Throwable t1) {
                throw new RuntimeException(t1);
            }
        });
        t.start();
        return t;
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
        RewindInstrumentationCoverage.resetForTest();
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

    private static void restoreProp(String key, String prev) {
        if (prev == null) {
            System.clearProperty(key);
        } else {
            System.setProperty(key, prev);
        }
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
                WaveTJvmFixesTest.class.getClassLoader(), rawMap, transMap);
        for (String internal : internalNames) {
            byte[] raw = Files.readAllBytes(classesDir.resolve(internal + ".class"));
            rawMap.put(internal + ".class", raw);
        }
        for (String internal : internalNames) {
            transMap.put(internal, transformWithLoader(
                    loader, internal, rawMap.get(internal + ".class"), granularity, staticUndoLog, staleReads));
        }
        return loader;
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

    private static RewindScheduler.SessionConfig baseConfig(Path runDir, long seed) {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = seed;
        cfg.maxSteps = 100_000L;
        return cfg;
    }

    private static RewindScheduler.SessionResult runSession(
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

    private static List<CanonicalEvent> eventsWithOp(Path runDir, String op) throws IOException {
        List<CanonicalEvent> out = new ArrayList<>();
        for (CanonicalEvent ev : EventLog.readAll(runDir.resolve("events.jsonl"))) {
            if (op.equals(ev.op)) {
                out.add(ev);
            }
        }
        return out;
    }

    private static boolean hasRaceOn(Path runDir, String substr) throws IOException {
        for (CanonicalEvent ev : eventsWithOp(runDir, "diag.data_race")) {
            if (ev.res != null && ev.res.contains(substr)) {
                return true;
            }
        }
        return false;
    }

    // -------------------------------------------------------------------------
    // 1. T-JVM-01: Reflective VarHandle.toMethodHandle / varHandleInvoker /
    //    varHandleExactInvoker wrapped in onMethodInvokeAfter
    // -------------------------------------------------------------------------

    @Test
    void reflectiveVarHandleToMethodHandleAndInvokersGuardStaticUndoAndTrackHbAndStaleReads(
            @TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-tjvm01");
        String targetSrc = ""
                + "package wavet;\n"
                + "import java.lang.invoke.MethodHandle;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.MethodType;\n"
                + "import java.lang.invoke.VarHandle;\n"
                + "import java.lang.reflect.Method;\n"
                + "public class ReflectiveVhInvokerTarget {\n"
                + "    public static int sx = 10;\n"
                + "    public int ix = 20;\n"
                + "    public int flag = 0;\n"
                + "    public int plainData = 0;\n"
                + "    private static VarHandle staticVh() throws Throwable {\n"
                + "        return MethodHandles.lookup().findStaticVarHandle(\n"
                + "                ReflectiveVhInvokerTarget.class, \"sx\", int.class);\n"
                + "    }\n"
                + "    private static VarHandle instVh() throws Throwable {\n"
                + "        return MethodHandles.lookup().findVarHandle(\n"
                + "                ReflectiveVhInvokerTarget.class, \"ix\", int.class);\n"
                + "    }\n"
                + "    private static VarHandle flagVh() throws Throwable {\n"
                + "        return MethodHandles.lookup().findVarHandle(\n"
                + "                ReflectiveVhInvokerTarget.class, \"flag\", int.class);\n"
                + "    }\n"
                + "    private static Method toMhMethod() throws NoSuchMethodException {\n"
                + "        return VarHandle.class.getMethod(\"toMethodHandle\", VarHandle.AccessMode.class);\n"
                + "    }\n"
                + "    private static Method withInvokeExactMethod() throws NoSuchMethodException {\n"
                + "        return VarHandle.class.getMethod(\"withInvokeExactBehavior\");\n"
                + "    }\n"
                + "    private static Method vhInvokerMethod() throws NoSuchMethodException {\n"
                + "        return MethodHandles.class.getMethod(\n"
                + "                \"varHandleInvoker\", VarHandle.AccessMode.class, MethodType.class);\n"
                + "    }\n"
                + "    private static Method vhExactInvokerMethod() throws NoSuchMethodException {\n"
                + "        return MethodHandles.class.getMethod(\n"
                + "                \"varHandleExactInvoker\", VarHandle.AccessMode.class, MethodType.class);\n"
                + "    }\n"
                + "    public static MethodHandle createStaticSetMethodHandleReflectively() throws Throwable {\n"
                + "        return (MethodHandle) toMhMethod().invoke(staticVh(), VarHandle.AccessMode.SET);\n"
                + "    }\n"
                + "    public static void invokeStaticSetMethodHandle(MethodHandle mh, int v) throws Throwable {\n"
                + "        mh.invokeExact(v);\n"
                + "    }\n"
                + "    public static void writeStaticViaReflectiveToMethodHandle() throws Throwable {\n"
                + "        MethodHandle mh = (MethodHandle) toMhMethod().invoke(staticVh(), VarHandle.AccessMode.SET);\n"
                + "        mh.invokeExact(77);\n"
                + "    }\n"
                + "    public static void writeStaticViaReflectiveDerivedToMethodHandle() throws Throwable {\n"
                + "        VarHandle exact = (VarHandle) withInvokeExactMethod().invoke(staticVh());\n"
                + "        MethodHandle mh = (MethodHandle) toMhMethod().invoke(exact, VarHandle.AccessMode.SET);\n"
                + "        mh.invokeExact(91);\n"
                + "    }\n"
                + "    public static void writeStaticViaReflectiveVarHandleInvoker() throws Throwable {\n"
                + "        MethodHandle inv = (MethodHandle) vhInvokerMethod().invoke(\n"
                + "                null, VarHandle.AccessMode.SET, MethodType.methodType(void.class, int.class));\n"
                + "        inv.invokeExact(staticVh(), 99);\n"
                + "    }\n"
                + "    public static int rmwStaticViaReflectiveVarHandleExactInvoker() throws Throwable {\n"
                + "        MethodHandle inv = (MethodHandle) vhExactInvokerMethod().invoke(\n"
                + "                null, VarHandle.AccessMode.GET_AND_ADD, MethodType.methodType(int.class, int.class));\n"
                + "        return (int) inv.invokeExact(staticVh(), 5);\n"
                + "    }\n"
                + "    public static int readStaticViaReflectiveGetters() throws Throwable {\n"
                + "        VarHandle vh = staticVh();\n"
                + "        MethodHandle mh = (MethodHandle) toMhMethod().invoke(vh, VarHandle.AccessMode.GET);\n"
                + "        MethodHandle inv = (MethodHandle) vhInvokerMethod().invoke(\n"
                + "                null, VarHandle.AccessMode.GET, MethodType.methodType(int.class));\n"
                + "        return (int) mh.invokeExact() + (int) inv.invokeExact(vh);\n"
                + "    }\n"
                + "    public int writeInstanceViaReflectiveHandles() throws Throwable {\n"
                + "        VarHandle vh = instVh();\n"
                + "        MethodHandle mh = (MethodHandle) toMhMethod().invoke(vh, VarHandle.AccessMode.SET);\n"
                + "        mh.invokeExact(this, 33);\n"
                + "        MethodHandle inv = (MethodHandle) vhInvokerMethod().invoke(null, VarHandle.AccessMode.SET,\n"
                + "                MethodType.methodType(void.class, ReflectiveVhInvokerTarget.class, int.class));\n"
                + "        inv.invokeExact(vh, this, 44);\n"
                + "        return ix;\n"
                + "    }\n"
                + "    public static void writeStaticViaReflectiveExactMismatch() throws Throwable {\n"
                + "        MethodHandle inv = (MethodHandle) vhExactInvokerMethod().invoke(\n"
                + "                null, VarHandle.AccessMode.SET, MethodType.methodType(void.class, Object.class));\n"
                + "        inv.invoke(staticVh(), Integer.valueOf(55));\n"
                + "    }\n"
                + "    public int publishReleaseAcquireViaReflectiveHandles(String mode) throws Throwable {\n"
                + "        final VarHandle fvh = flagVh();\n"
                + "        final MethodHandle writerMh;\n"
                + "        final MethodHandle readerMh;\n"
                + "        final boolean isToMh = \"toMethodHandle\".equals(mode);\n"
                + "        if (isToMh) {\n"
                + "            writerMh = (MethodHandle) toMhMethod().invoke(fvh, VarHandle.AccessMode.SET_RELEASE);\n"
                + "            readerMh = (MethodHandle) toMhMethod().invoke(fvh, VarHandle.AccessMode.GET_ACQUIRE);\n"
                + "        } else {\n"
                + "            Method invFactory = \"exactInvoker\".equals(mode) ? vhExactInvokerMethod() : vhInvokerMethod();\n"
                + "            writerMh = (MethodHandle) invFactory.invoke(null, VarHandle.AccessMode.SET_RELEASE,\n"
                + "                    MethodType.methodType(void.class, ReflectiveVhInvokerTarget.class, int.class));\n"
                + "            readerMh = (MethodHandle) invFactory.invoke(null, VarHandle.AccessMode.GET_ACQUIRE,\n"
                + "                    MethodType.methodType(int.class, ReflectiveVhInvokerTarget.class));\n"
                + "        }\n"
                + "        final int[] out = new int[1];\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            try {\n"
                + "                plainData = 42;\n"
                + "                if (isToMh) writerMh.invokeExact(this, 1);\n"
                + "                else writerMh.invokeExact(fvh, this, 1);\n"
                + "            } catch (Throwable t) { throw new AssertionError(t); }\n"
                + "        });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            try {\n"
                + "                while ((isToMh ? (int) readerMh.invokeExact(this)\n"
                + "                               : (int) readerMh.invokeExact(fvh, this)) == 0) {\n"
                + "                    Thread.yield();\n"
                + "                }\n"
                + "                out[0] = plainData;\n"
                + "            } catch (Throwable t) { throw new AssertionError(t); }\n"
                + "        });\n"
                + "        t1.start(); t2.start(); t1.join(); t2.join();\n"
                + "        return out[0];\n"
                + "    }\n"
                + "    public int publishOpaqueViaReflectiveHandles() throws Throwable {\n"
                + "        final VarHandle fvh = flagVh();\n"
                + "        MethodHandle writerMh = (MethodHandle) toMhMethod().invoke(\n"
                + "                fvh, VarHandle.AccessMode.SET_OPAQUE);\n"
                + "        MethodHandle readerInv = (MethodHandle) vhInvokerMethod().invoke(null, VarHandle.AccessMode.GET_OPAQUE,\n"
                + "                MethodType.methodType(int.class, ReflectiveVhInvokerTarget.class));\n"
                + "        final int[] out = new int[1];\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            try {\n"
                + "                plainData = 77;\n"
                + "                writerMh.invokeExact(this, 1);\n"
                + "            } catch (Throwable t) { throw new AssertionError(t); }\n"
                + "        });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            try {\n"
                + "                while ((int) readerInv.invokeExact(fvh, this) == 0) Thread.yield();\n"
                + "                out[0] = plainData;\n"
                + "            } catch (Throwable t) { throw new AssertionError(t); }\n"
                + "        });\n"
                + "        t1.start(); t2.start(); t1.join(); t2.join();\n"
                + "        return out[0];\n"
                + "    }\n"
                + "    public int readPlainStaleViaReflectiveHandles(boolean useInvoker) throws Throwable {\n"
                + "        VarHandle ivh = instVh();\n"
                + "        MethodHandle writerMh = (MethodHandle) toMhMethod().invoke(\n"
                + "                ivh, VarHandle.AccessMode.SET);\n"
                + "        MethodHandle readerMh = useInvoker\n"
                + "                ? (MethodHandle) vhInvokerMethod().invoke(null, VarHandle.AccessMode.GET,\n"
                + "                        MethodType.methodType(int.class, ReflectiveVhInvokerTarget.class))\n"
                + "                : (MethodHandle) toMhMethod().invoke(ivh, VarHandle.AccessMode.GET);\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            try {\n"
                + "                writerMh.invokeExact(this, 1);\n"
                + "                Thread.sleep(50L);\n"
                + "            } catch (Throwable t) { throw new AssertionError(t); }\n"
                + "        });\n"
                + "        t1.start();\n"
                + "        Thread.sleep(20L);\n"
                + "        int observed = useInvoker ? (int) readerMh.invokeExact(ivh, this)\n"
                + "                                  : (int) readerMh.invokeExact(this);\n"
                + "        t1.join();\n"
                + "        return observed;\n"
                + "    }\n"
                + "}\n";
        String warmMainSrc = ""
                + "package wavet;\n"
                + "import java.lang.invoke.MethodHandle;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.MethodType;\n"
                + "import java.lang.invoke.VarHandle;\n"
                + "import java.lang.reflect.Method;\n"
                + "public class WarmReflectiveVhMain {\n"
                + "    public static int sx = 10;\n"
                + "    public static void main(String[] args) throws Throwable {\n"
                + "        if (sx != 10) throw new AssertionError(\"Leaked sx=\" + sx);\n"
                + "        VarHandle vh = MethodHandles.lookup().findStaticVarHandle(\n"
                + "                WarmReflectiveVhMain.class, \"sx\", int.class);\n"
                + "        Method toMh = VarHandle.class.getMethod(\"toMethodHandle\", VarHandle.AccessMode.class);\n"
                + "        MethodHandle setMh = (MethodHandle) toMh.invoke(vh, VarHandle.AccessMode.SET);\n"
                + "        setMh.invokeExact(55);\n"
                + "        Method invM = MethodHandles.class.getMethod(\n"
                + "                \"varHandleInvoker\", VarHandle.AccessMode.class, MethodType.class);\n"
                + "        MethodHandle inv = (MethodHandle) invM.invoke(\n"
                + "                null, VarHandle.AccessMode.SET, MethodType.methodType(void.class, int.class));\n"
                + "        inv.invokeExact(vh, 66);\n"
                + "        if (sx != 66) throw new AssertionError(\"Expected sx==66, got \" + sx);\n"
                + "    }\n"
                + "}\n";

        compileSources(classesDir, Map.of(
                "wavet/ReflectiveVhInvokerTarget.java", targetSrc,
                "wavet/WarmReflectiveVhMain.java", warmMainSrc));
        ClassLoader loader = loadTransformedClasses(
                classesDir, new String[]{"wavet/ReflectiveVhInvokerTarget"}, "full", true, false);
        Class<?> cls = Class.forName("wavet.ReflectiveVhInvokerTarget", true, loader);
        java.lang.invoke.MethodHandle precreatedStaticSetMh = (java.lang.invoke.MethodHandle) cls
                .getMethod("createStaticSetMethodHandleReflectively").invoke(null);

        // A) Static undo: reflective toMethodHandle(SET), precreated toMethodHandle, derived,
        //    varHandleInvoker(SET), and varHandleExactInvoker(GET_AND_ADD) all retire on static VarHandles.
        RewindStaticUndoLog.beginEpoch();
        cls.getMethod("writeStaticViaReflectiveToMethodHandle").invoke(null);
        assertEquals(77, cls.getField("sx").getInt(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch());
        assertTrue(RewindStaticUndoLog.getRetireReason().contains("varhandle_to_methodhandle"));
        cls.getField("sx").setInt(null, 10);

        RewindStaticUndoLog.beginEpoch();
        cls.getMethod("invokeStaticSetMethodHandle", java.lang.invoke.MethodHandle.class, int.class)
                .invoke(null, precreatedStaticSetMh, 88);
        assertEquals(88, cls.getField("sx").getInt(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch());
        assertTrue(RewindStaticUndoLog.getRetireReason().contains("varhandle_to_methodhandle"));
        cls.getField("sx").setInt(null, 10);

        RewindStaticUndoLog.beginEpoch();
        cls.getMethod("writeStaticViaReflectiveDerivedToMethodHandle").invoke(null);
        assertEquals(91, cls.getField("sx").getInt(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch());
        assertTrue(RewindStaticUndoLog.getRetireReason().contains("varhandle_to_methodhandle"));
        cls.getField("sx").setInt(null, 10);

        RewindStaticUndoLog.beginEpoch();
        cls.getMethod("writeStaticViaReflectiveVarHandleInvoker").invoke(null);
        assertEquals(99, cls.getField("sx").getInt(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch());
        assertTrue(RewindStaticUndoLog.getRetireReason().contains("varhandle_invoker"));
        cls.getField("sx").setInt(null, 10);

        RewindStaticUndoLog.beginEpoch();
        assertEquals(10, cls.getMethod("rmwStaticViaReflectiveVarHandleExactInvoker").invoke(null));
        assertEquals(15, cls.getField("sx").getInt(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch());
        assertTrue(RewindStaticUndoLog.getRetireReason().contains("varhandle_invoker"));
        cls.getField("sx").setInt(null, 10);

        // B) Read-only GET handles, instance handles, and incompatible exact invokers do NOT retire.
        RewindStaticUndoLog.beginEpoch();
        assertEquals(20, cls.getMethod("readStaticViaReflectiveGetters").invoke(null));
        Object instForUndo = cls.getConstructor().newInstance();
        assertEquals(44, cls.getMethod("writeInstanceViaReflectiveHandles").invoke(instForUndo));
        assertTrue(RewindStaticUndoLog.rollbackEpoch(),
                () -> "Unexpected retire: " + RewindStaticUndoLog.getRetireReason());

        RewindStaticUndoLog.beginEpoch();
        InvocationTargetException wmte = assertThrows(InvocationTargetException.class,
                () -> cls.getMethod("writeStaticViaReflectiveExactMismatch").invoke(null));
        assertInstanceOf(WrongMethodTypeException.class, wmte.getCause());
        assertEquals(10, cls.getField("sx").getInt(null));
        assertTrue(RewindStaticUndoLog.rollbackEpoch(),
                "Incompatible reflective varHandleExactInvoker must not retire loader");

        // C) HB tracking under detectRaces: release/acquire synchronizes plainData, opaque does not.
        for (String mode : new String[]{"toMethodHandle", "invoker", "exactInvoker"}) {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("tjvm01-ra-" + mode), 1L);
            cfg.detectRaces = true;
            int[] out = new int[1];
            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                out[0] = (Integer) cls.getMethod("publishReleaseAcquireViaReflectiveHandles", String.class)
                        .invoke(inst, mode);
            });
            assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : "");
            assertEquals(42, out[0]);
            assertFalse(hasRaceOn(cfg.runDir, "plainData"),
                    mode + " release/acquire must synchronize plainData");
        }

        {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("tjvm01-opaque"), 2L);
            cfg.detectRaces = true;
            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                cls.getMethod("publishOpaqueViaReflectiveHandles").invoke(inst);
            });
            assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : "");
            assertTrue(hasRaceOn(cfg.runDir, "plainData"),
                    "Reflective setOpaque/getOpaque must not fabricate happens-before");
        }

        // D) Stale-read tracking on reflectively created GET MethodHandles.
        for (boolean useInvoker : new boolean[]{false, true}) {
            boolean sawStale = false;
            for (long seed = 1L; seed <= 25L && !sawStale; seed++) {
                RewindScheduler.SessionConfig cfg = baseConfig(
                        dir.resolve("tjvm01-stale-" + useInvoker + "-" + seed), seed);
                cfg.staleReads = true;
                int[] observed = new int[1];
                RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                    Object inst = cls.getConstructor().newInstance();
                    observed[0] = (Integer) cls.getMethod("readPlainStaleViaReflectiveHandles", boolean.class)
                            .invoke(inst, useInvoker);
                });
                assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : "");
                if (observed[0] == 20 && !eventsWithOp(cfg.runDir, "chaos.stale_read").isEmpty()) {
                    sawStale = true;
                }
            }
            assertTrue(sawStale, "Expected stale read via reflective GET (useInvoker=" + useInvoker + ")");
        }

        // E) End-to-end warm server isolates static state across epochs.
        Path stderrLog = dir.resolve("tjvm01-warm-stderr.log");
        Process proc = startWarmServer(dir, classesDir, true, stderrLog, 5_000L);
        try (BufferedWriter stdin = new BufferedWriter(new OutputStreamWriter(proc.getOutputStream(), StandardCharsets.UTF_8));
             BufferedReader stdout = new BufferedReader(new InputStreamReader(proc.getInputStream(), StandardCharsets.UTF_8))) {
            stdin.write("{\"op\":\"ping\",\"requestId\":\"tjvm01-ping\"}\n");
            stdin.flush();
            assertNotNull(stdout.readLine());
            for (int epoch = 1; epoch <= 3; epoch++) {
                Path runDir = dir.resolve("tjvm01-warm-" + epoch);
                Files.createDirectories(runDir);
                String reqId = "warm-tjvm01-" + epoch;
                stdin.write(buildRunRequest(reqId, reqId, runDir, epoch,
                        "wavet.WarmReflectiveVhMain", "main", null) + "\n");
                stdin.flush();
                Map<String, Object> reply = RewindRunner.parseJsonObject(stdout.readLine());
                assertEquals(Boolean.TRUE, reply.get("ok"), "epoch " + epoch + ": " + reply);
                @SuppressWarnings("unchecked")
                Map<String, Object> result = (Map<String, Object>) reply.get("result");
                assertEquals("pass", result.get("status"), "epoch " + epoch + ": " + reply);
            }
            stdin.write("{\"op\":\"shutdown\"}\n");
            stdin.flush();
            stdout.readLine();
        }
        assertTrue(proc.waitFor(15, TimeUnit.SECONDS));
        assertEquals(0, proc.exitValue());
        String warmStderr = Files.readString(stderrLog, StandardCharsets.UTF_8);
        assertTrue(warmStderr.contains("varhandle_to_methodhandle"),
                "Warm server should log retirement for reflective toMethodHandle:\n" + warmStderr);
    }

    // -------------------------------------------------------------------------
    // 2. T-JVM-02: Ordinary plain array stores invalidate VarHandle releaseClock
    // -------------------------------------------------------------------------

    @Test
    void ordinaryPlainArrayStoresInvalidateVarHandleReleaseClockPerElement(@TempDir Path dir)
            throws Throwable {
        Path classesDir = dir.resolve("classes-tjvm02");
        String targetSrc = ""
                + "package wavet;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.VarHandle;\n"
                + "import java.util.concurrent.atomic.AtomicInteger;\n"
                + "public class ArrayReleaseOverwriteTarget {\n"
                + "    private static final VarHandle INT_ARR = MethodHandles.arrayElementVarHandle(int[].class);\n"
                + "    private static final VarHandle LONG_ARR = MethodHandles.arrayElementVarHandle(long[].class);\n"
                + "    private static final VarHandle OBJ_ARR = MethodHandles.arrayElementVarHandle(Object[].class);\n"
                + "    private static final VarHandle BYTE_ARR = MethodHandles.arrayElementVarHandle(byte[].class);\n"
                + "    public final int[] intArr = new int[2];\n"
                + "    public final long[] longArr = new long[2];\n"
                + "    public final Object[] objArr = new Object[2];\n"
                + "    public final byte[] byteArr = new byte[2];\n"
                + "    public int plainData = 0;\n"
                + "\n"
                + "    public int intSetReleaseThenPlainStoreThenGetAcquire() throws InterruptedException {\n"
                + "        final int[] out = new int[1];\n"
                + "        Thread t1 = new Thread(() -> { plainData = 11; INT_ARR.setRelease(intArr, 0, 1); });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            while ((int) INT_ARR.getOpaque(intArr, 0) != 1) Thread.yield();\n"
                + "            intArr[0] = 2;\n"
                + "        });\n"
                + "        Thread t3 = new Thread(() -> {\n"
                + "            while ((int) INT_ARR.getOpaque(intArr, 0) != 2) Thread.yield();\n"
                + "            if ((int) INT_ARR.getAcquire(intArr, 0) != 2) throw new AssertionError();\n"
                + "            out[0] = plainData;\n"
                + "        });\n"
                + "        t1.start(); t2.start(); t3.start();\n"
                + "        t1.join(); t2.join(); t3.join();\n"
                + "        return out[0];\n"
                + "    }\n"
                + "    public int longSetReleaseThenPlainStoreThenGetAcquire() throws InterruptedException {\n"
                + "        final int[] out = new int[1];\n"
                + "        Thread t1 = new Thread(() -> { plainData = 22; LONG_ARR.setRelease(longArr, 0, 1L); });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            while ((long) LONG_ARR.getOpaque(longArr, 0) != 1L) Thread.yield();\n"
                + "            longArr[0] = 2L;\n"
                + "        });\n"
                + "        Thread t3 = new Thread(() -> {\n"
                + "            while ((long) LONG_ARR.getOpaque(longArr, 0) != 2L) Thread.yield();\n"
                + "            if ((long) LONG_ARR.getAcquire(longArr, 0) != 2L) throw new AssertionError();\n"
                + "            out[0] = plainData;\n"
                + "        });\n"
                + "        t1.start(); t2.start(); t3.start();\n"
                + "        t1.join(); t2.join(); t3.join();\n"
                + "        return out[0];\n"
                + "    }\n"
                + "    public int objSetReleaseThenPlainStoreThenGetAcquire() throws InterruptedException {\n"
                + "        final int[] out = new int[1];\n"
                + "        Thread t1 = new Thread(() -> { plainData = 33; OBJ_ARR.setRelease(objArr, 0, \"one\"); });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            while (!\"one\".equals(OBJ_ARR.getOpaque(objArr, 0))) Thread.yield();\n"
                + "            objArr[0] = \"two\";\n"
                + "        });\n"
                + "        Thread t3 = new Thread(() -> {\n"
                + "            while (!\"two\".equals(OBJ_ARR.getOpaque(objArr, 0))) Thread.yield();\n"
                + "            if (!\"two\".equals(OBJ_ARR.getAcquire(objArr, 0))) throw new AssertionError();\n"
                + "            out[0] = plainData;\n"
                + "        });\n"
                + "        t1.start(); t2.start(); t3.start();\n"
                + "        t1.join(); t2.join(); t3.join();\n"
                + "        return out[0];\n"
                + "    }\n"
                + "    public int byteSetReleaseThenPlainStoreThenGetAcquire() throws InterruptedException {\n"
                + "        final int[] out = new int[1];\n"
                + "        Thread t1 = new Thread(() -> { plainData = 44; BYTE_ARR.setRelease(byteArr, 0, (byte) 1); });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            while ((byte) BYTE_ARR.getOpaque(byteArr, 0) != 1) Thread.yield();\n"
                + "            byteArr[0] = (byte) 2;\n"
                + "        });\n"
                + "        Thread t3 = new Thread(() -> {\n"
                + "            while ((byte) BYTE_ARR.getOpaque(byteArr, 0) != 2) Thread.yield();\n"
                + "            if ((byte) BYTE_ARR.getAcquire(byteArr, 0) != 2) throw new AssertionError();\n"
                + "            out[0] = plainData;\n"
                + "        });\n"
                + "        t1.start(); t2.start(); t3.start();\n"
                + "        t1.join(); t2.join(); t3.join();\n"
                + "        return out[0];\n"
                + "    }\n"
                + "    public int intSetVolatileThenPlainStoreThenGetAcquire() throws InterruptedException {\n"
                + "        final int[] out = new int[1];\n"
                + "        Thread t1 = new Thread(() -> { plainData = 55; INT_ARR.setVolatile(intArr, 0, 1); });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            while ((int) INT_ARR.getOpaque(intArr, 0) != 1) Thread.yield();\n"
                + "            intArr[0] = 2;\n"
                + "        });\n"
                + "        Thread t3 = new Thread(() -> {\n"
                + "            while ((int) INT_ARR.getOpaque(intArr, 0) != 2) Thread.yield();\n"
                + "            if ((int) INT_ARR.getAcquire(intArr, 0) != 2) throw new AssertionError();\n"
                + "            out[0] = plainData;\n"
                + "        });\n"
                + "        t1.start(); t2.start(); t3.start();\n"
                + "        t1.join(); t2.join(); t3.join();\n"
                + "        return out[0];\n"
                + "    }\n"
                + "    public int intSetVolatileThenPlainStoreThenGetVolatile() throws InterruptedException {\n"
                + "        final int[] out = new int[1];\n"
                + "        Thread t1 = new Thread(() -> { plainData = 66; INT_ARR.setVolatile(intArr, 0, 1); });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            while ((int) INT_ARR.getOpaque(intArr, 0) != 1) Thread.yield();\n"
                + "            intArr[0] = 2;\n"
                + "        });\n"
                + "        Thread t3 = new Thread(() -> {\n"
                + "            while ((int) INT_ARR.getOpaque(intArr, 0) != 2) Thread.yield();\n"
                + "            if ((int) INT_ARR.getVolatile(intArr, 0) != 2) throw new AssertionError();\n"
                + "            out[0] = plainData;\n"
                + "        });\n"
                + "        t1.start(); t2.start(); t3.start();\n"
                + "        t1.join(); t2.join(); t3.join();\n"
                + "        return out[0];\n"
                + "    }\n"
                + "    public int plainStoreToOtherIndexDoesNotInvalidateReleaseClock() throws InterruptedException {\n"
                + "        final int[] out = new int[1];\n"
                + "        final AtomicInteger gate = new AtomicInteger(0);\n"
                + "        Thread t1 = new Thread(() -> { plainData = 77; INT_ARR.setRelease(intArr, 0, 1); });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            while ((int) INT_ARR.getOpaque(intArr, 0) != 1) Thread.yield();\n"
                + "            intArr[1] = 99;\n"
                + "            gate.setOpaque(1);\n"
                + "        });\n"
                + "        Thread t3 = new Thread(() -> {\n"
                + "            while (gate.getOpaque() != 1) Thread.yield();\n"
                + "            if ((int) INT_ARR.getAcquire(intArr, 0) != 1) throw new AssertionError();\n"
                + "            out[0] = plainData;\n"
                + "        });\n"
                + "        t1.start(); t2.start(); t3.start();\n"
                + "        t1.join(); t2.join(); t3.join();\n"
                + "        return out[0];\n"
                + "    }\n"
                + "    public int outOfBoundsArrayStoreDoesNotInvalidateReleaseClock(int badIdx) throws InterruptedException {\n"
                + "        final int[] out = new int[1];\n"
                + "        final AtomicInteger gate = new AtomicInteger(0);\n"
                + "        Thread t1 = new Thread(() -> { plainData = 88; INT_ARR.setRelease(intArr, 0, 1); });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            while ((int) INT_ARR.getOpaque(intArr, 0) != 1) Thread.yield();\n"
                + "            try {\n"
                + "                intArr[badIdx] = 99;\n"
                + "                throw new AssertionError(\"Expected AIOOBE\");\n"
                + "            } catch (ArrayIndexOutOfBoundsException expected) {\n"
                + "            }\n"
                + "            gate.setOpaque(1);\n"
                + "        });\n"
                + "        Thread t3 = new Thread(() -> {\n"
                + "            while (gate.getOpaque() != 1) Thread.yield();\n"
                + "            if ((int) INT_ARR.getAcquire(intArr, 0) != 1) throw new AssertionError();\n"
                + "            out[0] = plainData;\n"
                + "        });\n"
                + "        t1.start(); t2.start(); t3.start();\n"
                + "        t1.join(); t2.join(); t3.join();\n"
                + "        return out[0];\n"
                + "    }\n"
                + "}\n";

        compileSources(classesDir, Collections.singletonMap(
                "wavet/ArrayReleaseOverwriteTarget.java", targetSrc));
        ClassLoader loader = loadTransformedClasses(
                classesDir, new String[]{"wavet/ArrayReleaseOverwriteTarget"}, "full", false, false);
        Class<?> cls = Class.forName("wavet.ArrayReleaseOverwriteTarget", true, loader);

        // Positive cases: plain array store breaks release-acquire HB under both staleReads=false and staleReads=true
        for (boolean stale : new boolean[]{false, true}) {
            for (String method : new String[]{
                    "intSetReleaseThenPlainStoreThenGetAcquire",
                    "longSetReleaseThenPlainStoreThenGetAcquire",
                    "objSetReleaseThenPlainStoreThenGetAcquire",
                    "byteSetReleaseThenPlainStoreThenGetAcquire",
                    "intSetVolatileThenPlainStoreThenGetAcquire"
            }) {
                RewindScheduler.SessionConfig cfg = baseConfig(
                        dir.resolve("tjvm02-" + method + "-sr-" + stale), 1L);
                cfg.detectRaces = true;
                cfg.staleReads = stale;
                RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                    Object inst = cls.getConstructor().newInstance();
                    cls.getMethod(method).invoke(inst);
                });
                assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : "");
                assertTrue(hasRaceOn(cfg.runDir, "plainData"),
                        method + " (staleReads=" + stale + ") must report data race on plainData");
            }
        }

        // Negative cases:
        // 1) setVolatile -> plain array store -> getVolatile preserves cumulative volatileClock
        {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("tjvm02-vol-preserved"), 2L);
            cfg.detectRaces = true;
            int[] out = new int[1];
            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                out[0] = (Integer) cls.getMethod("intSetVolatileThenPlainStoreThenGetVolatile").invoke(inst);
            });
            assertEquals("pass", res.status);
            assertEquals(66, out[0]);
            assertFalse(hasRaceOn(cfg.runDir, "plainData"),
                    "getVolatile must preserve cumulative volatileClock after plain array store");
        }

        // 2) Plain store to arr[1] must NOT invalidate releaseClock on arr[0]
        {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("tjvm02-other-idx"), 3L);
            cfg.detectRaces = true;
            int[] out = new int[1];
            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                out[0] = (Integer) cls.getMethod("plainStoreToOtherIndexDoesNotInvalidateReleaseClock")
                        .invoke(inst);
            });
            assertEquals("pass", res.status);
            assertEquals(77, out[0]);
            assertFalse(hasRaceOn(cfg.runDir, "plainData"),
                    "Store to arr[1] must not clear releaseClock for arr[0]");
        }

        // 3) Out-of-bounds plain store (arr[5], arr[-1]) must NOT invalidate releaseClock on arr[0]
        for (int badIdx : new int[]{5, -1}) {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("tjvm02-oob-" + badIdx), 4L);
            cfg.detectRaces = true;
            int[] out = new int[1];
            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                out[0] = (Integer) cls.getMethod("outOfBoundsArrayStoreDoesNotInvalidateReleaseClock", int.class)
                        .invoke(inst, badIdx);
            });
            assertEquals("pass", res.status);
            assertEquals(88, out[0]);
            assertFalse(hasRaceOn(cfg.runDir, "plainData"),
                    "Out-of-bounds array store (" + badIdx + ") must not clear releaseClock");
        }
    }

    // -------------------------------------------------------------------------
    // 3. T-JVM-03: Nested Method.invoke unwrapping depth limit retires loader
    // -------------------------------------------------------------------------

    @Test
    void nestedMethodInvokePastUnwrapLimitConservativelyRetiresLoader(@TempDir Path dir)
            throws Throwable {
        Path classesDir = dir.resolve("classes-tjvm03");
        String targetSrc = ""
                + "package wavet;\n"
                + "import java.lang.invoke.MethodHandle;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.reflect.Field;\n"
                + "import java.lang.reflect.Method;\n"
                + "public class DeepReflectiveTarget {\n"
                + "    @FunctionalInterface public interface InvokeFn {\n"
                + "        Object call(Method m, Object target, Object[] args) throws Throwable;\n"
                + "    }\n"
                + "    public static int x = 1;\n"
                + "    public static void invokeNestedSetInt(int extraMetaLayers, int value) throws Throwable {\n"
                + "        Field f = DeepReflectiveTarget.class.getField(\"x\");\n"
                + "        Method setInt = Field.class.getMethod(\"setInt\", Object.class, int.class);\n"
                + "        Method metaInvoke = Method.class.getMethod(\"invoke\", Object.class, Object[].class);\n"
                + "        Method curMethod = setInt;\n"
                + "        Object curTarget = f;\n"
                + "        Object[] curArgs = new Object[]{ null, Integer.valueOf(value) };\n"
                + "        for (int i = 0; i < extraMetaLayers; i++) {\n"
                + "            curArgs = new Object[]{ curTarget, curArgs };\n"
                + "            curTarget = curMethod;\n"
                + "            curMethod = metaInvoke;\n"
                + "        }\n"
                + "        curMethod.invoke(curTarget, curArgs);\n"
                + "    }\n"
                + "    public static void invokeNestedSetIntViaMethodRef(int extraMetaLayers, int value) throws Throwable {\n"
                + "        Field f = DeepReflectiveTarget.class.getField(\"x\");\n"
                + "        Method setInt = Field.class.getMethod(\"setInt\", Object.class, int.class);\n"
                + "        Method metaInvoke = Method.class.getMethod(\"invoke\", Object.class, Object[].class);\n"
                + "        Method curMethod = setInt;\n"
                + "        Object curTarget = f;\n"
                + "        Object[] curArgs = new Object[]{ null, Integer.valueOf(value) };\n"
                + "        for (int i = 0; i < extraMetaLayers; i++) {\n"
                + "            curArgs = new Object[]{ curTarget, curArgs };\n"
                + "            curTarget = curMethod;\n"
                + "            curMethod = metaInvoke;\n"
                + "        }\n"
                + "        InvokeFn fn = Method::invoke;\n"
                + "        fn.call(curMethod, curTarget, curArgs);\n"
                + "    }\n"
                + "    public static void invokeNestedSetIntViaMethodHandle(int extraMetaLayers, int value) throws Throwable {\n"
                + "        Field f = DeepReflectiveTarget.class.getField(\"x\");\n"
                + "        Method setInt = Field.class.getMethod(\"setInt\", Object.class, int.class);\n"
                + "        Method metaInvoke = Method.class.getMethod(\"invoke\", Object.class, Object[].class);\n"
                + "        Method curMethod = setInt;\n"
                + "        Object curTarget = f;\n"
                + "        Object[] curArgs = new Object[]{ null, Integer.valueOf(value) };\n"
                + "        for (int i = 0; i < extraMetaLayers; i++) {\n"
                + "            curArgs = new Object[]{ curTarget, curArgs };\n"
                + "            curTarget = curMethod;\n"
                + "            curMethod = metaInvoke;\n"
                + "        }\n"
                + "        MethodHandle mh = MethodHandles.lookup().unreflect(metaInvoke);\n"
                + "        Object ignored = mh.invokeExact(curMethod, curTarget, curArgs);\n"
                + "    }\n"
                + "}\n";
        String warmMainSrc = ""
                + "package wavet;\n"
                + "import java.lang.reflect.Field;\n"
                + "import java.lang.reflect.Method;\n"
                + "public class WarmDeepReflectiveMain {\n"
                + "    public static int x = 1;\n"
                + "    public static void main(String[] args) throws Throwable {\n"
                + "        if (x != 1) throw new AssertionError(\"Leaked x=\" + x);\n"
                + "        Field f = WarmDeepReflectiveMain.class.getField(\"x\");\n"
                + "        Method setInt = Field.class.getMethod(\"setInt\", Object.class, int.class);\n"
                + "        Method metaInvoke = Method.class.getMethod(\"invoke\", Object.class, Object[].class);\n"
                + "        Method curMethod = setInt;\n"
                + "        Object curTarget = f;\n"
                + "        Object[] curArgs = new Object[]{ null, Integer.valueOf(4) };\n"
                + "        for (int i = 0; i < 9; i++) {\n"
                + "            curArgs = new Object[]{ curTarget, curArgs };\n"
                + "            curTarget = curMethod;\n"
                + "            curMethod = metaInvoke;\n"
                + "        }\n"
                + "        curMethod.invoke(curTarget, curArgs);\n"
                + "        if (x != 4) throw new AssertionError(\"Expected x==4, got \" + x);\n"
                + "    }\n"
                + "}\n";

        compileSources(classesDir, Map.of(
                "wavet/DeepReflectiveTarget.java", targetSrc,
                "wavet/WarmDeepReflectiveMain.java", warmMainSrc));
        ClassLoader loader = loadTransformedClasses(
                classesDir,
                new String[]{"wavet/DeepReflectiveTarget", "wavet/DeepReflectiveTarget$InvokeFn"},
                "full", true, false);
        Class<?> cls = Class.forName("wavet.DeepReflectiveTarget", true, loader);

        // A) Pre-epoch depth-9 call (ACTIVE == false) must NOT poison the next epoch.
        cls.getMethod("invokeNestedSetInt", int.class, int.class).invoke(null, 9, 99);
        assertEquals(99, cls.getField("x").getInt(null));
        cls.getField("x").setInt(null, 1);

        // B) Depth <= 8 (0, 1, 7, 8 nested Method.invoke wrappers around Field.setInt) unwraps cleanly
        //    and rolls back without retiring the loader.
        for (int extraLayers : new int[]{0, 1, 7, 8}) {
            RewindStaticUndoLog.beginEpoch();
            cls.getMethod("invokeNestedSetInt", int.class, int.class).invoke(null, extraLayers, 4);
            assertEquals(4, cls.getField("x").getInt(null));
            assertTrue(RewindStaticUndoLog.rollbackEpoch(),
                    () -> "extraLayers=" + extraLayers + " should roll back cleanly without retiring: "
                            + RewindStaticUndoLog.getRetireReason());
            assertEquals(1, cls.getField("x").getInt(null),
                    "Static field must roll back to 1 at extraLayers=" + extraLayers);
        }

        // C) Depth >= 9 (9, 10 nested Method.invoke wrappers around Field.setInt) hits the unwrap cap
        //    with another Method.invoke remaining and conservatively retires the loader.
        for (int extraLayers : new int[]{9, 10}) {
            RewindStaticUndoLog.beginEpoch();
            cls.getMethod("invokeNestedSetInt", int.class, int.class).invoke(null, extraLayers, 4);
            assertEquals(4, cls.getField("x").getInt(null));
            assertFalse(RewindStaticUndoLog.rollbackEpoch(),
                    "extraLayers=" + extraLayers + " (depth >= 9) must retire the loader");
            assertEquals("reflective_method_invoke_depth_limit", RewindStaticUndoLog.getRetireReason());
            cls.getField("x").setInt(null, 1);
        }

        // D) Method::invoke bridge and Lookup.unreflect(Method.invoke) at depth 9 also retire.
        for (String methodName : new String[]{
                "invokeNestedSetIntViaMethodRef",
                "invokeNestedSetIntViaMethodHandle"
        }) {
            RewindStaticUndoLog.beginEpoch();
            cls.getMethod(methodName, int.class, int.class).invoke(null, 9, 4);
            assertEquals(4, cls.getField("x").getInt(null));
            assertFalse(RewindStaticUndoLog.rollbackEpoch(),
                    methodName + " at depth 9 must retire the loader");
            assertEquals("reflective_method_invoke_depth_limit", RewindStaticUndoLog.getRetireReason());
            cls.getField("x").setInt(null, 1);
        }

        // E) End-to-end warm server isolates depth-9 static mutation across epochs.
        Path stderrLog = dir.resolve("tjvm03-warm-stderr.log");
        Process proc = startWarmServer(dir, classesDir, true, stderrLog, 5_000L);
        try (BufferedWriter stdin = new BufferedWriter(new OutputStreamWriter(proc.getOutputStream(), StandardCharsets.UTF_8));
             BufferedReader stdout = new BufferedReader(new InputStreamReader(proc.getInputStream(), StandardCharsets.UTF_8))) {
            stdin.write("{\"op\":\"ping\",\"requestId\":\"tjvm03-ping\"}\n");
            stdin.flush();
            assertNotNull(stdout.readLine());
            for (int epoch = 1; epoch <= 3; epoch++) {
                Path runDir = dir.resolve("tjvm03-warm-" + epoch);
                Files.createDirectories(runDir);
                String reqId = "warm-tjvm03-" + epoch;
                stdin.write(buildRunRequest(reqId, reqId, runDir, epoch,
                        "wavet.WarmDeepReflectiveMain", "main", null) + "\n");
                stdin.flush();
                Map<String, Object> reply = RewindRunner.parseJsonObject(stdout.readLine());
                assertEquals(Boolean.TRUE, reply.get("ok"), "epoch " + epoch + ": " + reply);
                @SuppressWarnings("unchecked")
                Map<String, Object> result = (Map<String, Object>) reply.get("result");
                assertEquals("pass", result.get("status"), "epoch " + epoch + ": " + reply);
            }
            stdin.write("{\"op\":\"shutdown\"}\n");
            stdin.flush();
            stdout.readLine();
        }
        assertTrue(proc.waitFor(15, TimeUnit.SECONDS));
        assertEquals(0, proc.exitValue());
        String warmStderr = Files.readString(stderrLog, StandardCharsets.UTF_8);
        assertTrue(warmStderr.contains("reflective_method_invoke_depth_limit"),
                "Warm server should log depth-limit retirement:\n" + warmStderr);
    }

    // -------------------------------------------------------------------------
    // Warm server & agent packaging helpers
    // -------------------------------------------------------------------------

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

    private static Path packageCurrentClassesAgentJar(Path tempDir) throws Exception {
        URI mainLoc = RewindAgent.class.getProtectionDomain().getCodeSource().getLocation().toURI();
        Path classesDir = Path.of(mainLoc);
        if (Files.isRegularFile(classesDir)) {
            return classesDir;
        }
        Path jarPath = tempDir.resolve("rewind-agent-wavet.jar");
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
