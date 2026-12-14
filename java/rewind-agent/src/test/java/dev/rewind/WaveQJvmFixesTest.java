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
import org.objectweb.asm.Label;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;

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
import java.lang.invoke.MethodHandle;
import java.lang.invoke.MethodHandles;
import java.lang.invoke.VarHandle;
import java.lang.ref.WeakReference;
import java.lang.reflect.Field;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.net.URI;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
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
import java.util.jar.Attributes;
import java.util.jar.JarEntry;
import java.util.jar.JarOutputStream;
import java.util.jar.Manifest;
import java.util.stream.Stream;

import static org.junit.jupiter.api.Assertions.*;

@Timeout(60)
public class WaveQJvmFixesTest {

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
    // 1. Q-JVM-01: Indirect reflective static writes via Method.invoke & Lookup
    // -------------------------------------------------------------------------

    @Test
    void indirectReflectiveStaticWritesHonorStaticUndoBarrierAndCallerChecks(@TempDir Path dir)
            throws Throwable {
        Path classesDir = dir.resolve("classes-qjvm01");
        String clinitCountSrc = ""
                + "package waveq;\n"
                + "public class QClinitCounter {\n"
                + "    public static int count = 0;\n"
                + "}\n";
        String uninitSrc = ""
                + "package waveq;\n"
                + "public class UninitTarget {\n"
                + "    static { QClinitCounter.count++; }\n"
                + "    private static int secret = 7;\n"
                + "    static int pkgSecret = 11;\n"
                + "    public static int readSecret() { return secret; }\n"
                + "    public static int readPkgSecret() { return pkgSecret; }\n"
                + "}\n";
        String uninitSelfSrc = ""
                + "package waveq;\n"
                + "public class UninitSelfTarget {\n"
                + "    public static int selfClinit = 0;\n"
                + "    static { selfClinit = 1; }\n"
                + "    static int pkgSecret = 11;\n"
                + "    public static int readPkgSecret() { return pkgSecret; }\n"
                + "}\n";
        String otherPkgDeniedSrc = ""
                + "package waveq.other;\n"
                + "import java.lang.invoke.MethodHandle;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.MethodType;\n"
                + "import java.lang.reflect.Field;\n"
                + "import java.lang.reflect.Method;\n"
                + "import waveq.UninitTarget;\n"
                + "public class DeniedIndirectWriter {\n"
                + "    public static void viaMethodInvoke() throws Throwable {\n"
                + "        Field f = UninitTarget.class.getDeclaredField(\"secret\");\n"
                + "        Method m = Field.class.getMethod(\"setInt\", Object.class, int.class);\n"
                + "        m.invoke(f, null, 55);\n"
                + "    }\n"
                + "    public static void viaFindVirtual() throws Throwable {\n"
                + "        Field f = UninitTarget.class.getDeclaredField(\"secret\");\n"
                + "        MethodHandle mh = MethodHandles.lookup().findVirtual(\n"
                + "                Field.class, \"setInt\", MethodType.methodType(void.class, Object.class, int.class));\n"
                + "        mh.invokeExact(f, (Object) null, 55);\n"
                + "    }\n"
                + "    public static void viaBind() throws Throwable {\n"
                + "        Field f = UninitTarget.class.getDeclaredField(\"secret\");\n"
                + "        MethodHandle mh = MethodHandles.lookup().bind(\n"
                + "                f, \"setInt\", MethodType.methodType(void.class, Object.class, int.class));\n"
                + "        mh.invokeExact((Object) null, 55);\n"
                + "    }\n"
                + "    public static void viaUnreflect() throws Throwable {\n"
                + "        Field f = UninitTarget.class.getDeclaredField(\"secret\");\n"
                + "        Method m = Field.class.getMethod(\"setInt\", Object.class, int.class);\n"
                + "        MethodHandle mh = MethodHandles.lookup().unreflect(m);\n"
                + "        mh.invokeExact(f, (Object) null, 55);\n"
                + "    }\n"
                + "}\n";
        String samePkgSrc = ""
                + "package waveq;\n"
                + "import java.lang.invoke.MethodHandle;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.MethodType;\n"
                + "import java.lang.reflect.Field;\n"
                + "import java.lang.reflect.Method;\n"
                + "public class SamePkgIndirectWriter {\n"
                + "    @FunctionalInterface public interface InvokeFn {\n"
                + "        Object call(Method m, Object target, Object[] args) throws Throwable;\n"
                + "    }\n"
                + "    public static int pubInt = 10;\n"
                + "    public static long pubLong = 20L;\n"
                + "    public static boolean pubBool = false;\n"
                + "    private static int privInt = 30;\n"
                + "    public int instInt = 40;\n"
                + "    public static int plainRaceData = 0;\n"
                + "\n"
                + "    private final Method fieldSetInt;\n"
                + "    private final Method fieldSet;\n"
                + "    private final Method methodInvoke;\n"
                + "    private final MethodHandle preFindVirtual;\n"
                + "    private final MethodHandle preBindPub;\n"
                + "    private final MethodHandle preUnreflect;\n"
                + "    public SamePkgIndirectWriter() {\n"
                + "        try {\n"
                + "            fieldSetInt = Field.class.getMethod(\"setInt\", Object.class, int.class);\n"
                + "            fieldSet = Field.class.getMethod(\"set\", Object.class, Object.class);\n"
                + "            methodInvoke = Method.class.getMethod(\"invoke\", Object.class, Object[].class);\n"
                + "            MethodHandles.Lookup l = MethodHandles.lookup();\n"
                + "            preFindVirtual = l.findVirtual(\n"
                + "                    Field.class, \"setInt\", MethodType.methodType(void.class, Object.class, int.class));\n"
                + "            preBindPub = l.bind(\n"
                + "                    SamePkgIndirectWriter.class.getField(\"pubInt\"),\n"
                + "                    \"setInt\", MethodType.methodType(void.class, Object.class, int.class));\n"
                + "            preUnreflect = l.unreflect(fieldSetInt);\n"
                + "        } catch (Throwable t) { throw new AssertionError(t); }\n"
                + "    }\n"
                + "\n"
                + "    public void writePubViaMethodInvoke(int v) throws Throwable {\n"
                + "        fieldSetInt.invoke(SamePkgIndirectWriter.class.getField(\"pubInt\"), null, v);\n"
                + "    }\n"
                + "    public void writePrivViaMethodInvokeNoSetAccessible(int v) throws Throwable {\n"
                + "        Field f = SamePkgIndirectWriter.class.getDeclaredField(\"privInt\");\n"
                + "        fieldSetInt.invoke(f, null, v);\n"
                + "    }\n"
                + "    public static int readPrivInt() { return privInt; }\n"
                + "    public void writePubViaNestedMethodInvoke(int v) throws Throwable {\n"
                + "        Field f = SamePkgIndirectWriter.class.getField(\"pubInt\");\n"
                + "        methodInvoke.invoke(fieldSetInt, f, new Object[]{null, v});\n"
                + "    }\n"
                + "    public void writePubViaMethodRefInvoke(int v) throws Throwable {\n"
                + "        InvokeFn fn = Method::invoke;\n"
                + "        Field f = SamePkgIndirectWriter.class.getField(\"pubInt\");\n"
                + "        fn.call(fieldSetInt, f, new Object[]{null, v});\n"
                + "    }\n"
                + "    public void writePubViaFindVirtual(int v) throws Throwable {\n"
                + "        Field f = SamePkgIndirectWriter.class.getField(\"pubInt\");\n"
                + "        preFindVirtual.invokeExact(f, (Object) null, v);\n"
                + "    }\n"
                + "    public void writePubViaBoundFindVirtual(int v) throws Throwable {\n"
                + "        Field f = SamePkgIndirectWriter.class.getField(\"pubInt\");\n"
                + "        preFindVirtual.bindTo(f).invokeExact((Object) null, v);\n"
                + "    }\n"
                + "    public void writePubViaBind(int v) throws Throwable {\n"
                + "        preBindPub.invokeExact((Object) null, v);\n"
                + "    }\n"
                + "    public void writePubViaUnreflect(int v) throws Throwable {\n"
                + "        Field f = SamePkgIndirectWriter.class.getField(\"pubInt\");\n"
                + "        preUnreflect.invokeExact(f, (Object) null, v);\n"
                + "    }\n"
                + "    public void writePubViaMetaLookupAndMethodInvoke(int v) throws Throwable {\n"
                + "        MethodHandles.Lookup l = MethodHandles.lookup();\n"
                + "        Method fvM = MethodHandles.Lookup.class.getMethod(\n"
                + "                \"findVirtual\", Class.class, String.class, MethodType.class);\n"
                + "        MethodHandle mh = (MethodHandle) fvM.invoke(\n"
                + "                l, Field.class, \"setLong\", MethodType.methodType(void.class, Object.class, long.class));\n"
                + "        mh.invokeExact(SamePkgIndirectWriter.class.getField(\"pubLong\"), (Object) null, (long) v);\n"
                + "    }\n"
                + "    public void writeInstanceViaAllPaths(SamePkgIndirectWriter obj) throws Throwable {\n"
                + "        Field f = SamePkgIndirectWriter.class.getField(\"instInt\");\n"
                + "        fieldSetInt.invoke(f, obj, 41);\n"
                + "        preFindVirtual.invokeExact(f, (Object) obj, 42);\n"
                + "        MethodHandles.lookup().bind(f, \"setInt\", MethodType.methodType(void.class, Object.class, int.class))\n"
                + "                .invokeExact((Object) obj, 43);\n"
                + "        preUnreflect.invokeExact(f, (Object) obj, 44);\n"
                + "    }\n"
                + "    public void writeUninitPkg(String mode) throws Throwable {\n"
                + "        Field f = UninitSelfTarget.class.getDeclaredField(\"pkgSecret\");\n"
                + "        if (\"invoke\".equals(mode)) {\n"
                + "            fieldSetInt.invoke(f, null, 88);\n"
                + "        } else if (\"findVirtual\".equals(mode)) {\n"
                + "            preFindVirtual.invokeExact(f, (Object) null, 88);\n"
                + "        } else if (\"bind\".equals(mode)) {\n"
                + "            MethodHandles.lookup().bind(f, \"setInt\", MethodType.methodType(void.class, Object.class, int.class))\n"
                + "                    .invokeExact((Object) null, 88);\n"
                + "        } else if (\"unreflect\".equals(mode)) {\n"
                + "            preUnreflect.invokeExact(f, (Object) null, 88);\n"
                + "        }\n"
                + "    }\n"
                + "    public void concurrentMethodInvokeRace() throws Throwable {\n"
                + "        Field f = SamePkgIndirectWriter.class.getField(\"plainRaceData\");\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            try { fieldSetInt.invoke(f, null, 123); } catch (Throwable t) { throw new AssertionError(t); }\n"
                + "        });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            int ignored = plainRaceData;\n"
                + "        });\n"
                + "        t1.start(); t2.start(); t1.join(); t2.join();\n"
                + "    }\n"
                + "}\n";
        String warmMainSrc = ""
                + "package waveq;\n"
                + "import java.lang.invoke.MethodHandle;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.MethodType;\n"
                + "import java.lang.reflect.Field;\n"
                + "import java.lang.reflect.Method;\n"
                + "public class WarmIndirectMain {\n"
                + "    public static int x = 10;\n"
                + "    public static int y = 20;\n"
                + "    private static final Method SET_INT;\n"
                + "    private static final MethodHandle MH_FV;\n"
                + "    static {\n"
                + "        try {\n"
                + "            SET_INT = Field.class.getMethod(\"setInt\", Object.class, int.class);\n"
                + "            MH_FV = MethodHandles.lookup().findVirtual(\n"
                + "                    Field.class, \"setInt\", MethodType.methodType(void.class, Object.class, int.class));\n"
                + "        } catch (Throwable t) { throw new AssertionError(t); }\n"
                + "    }\n"
                + "    public static void main(String[] args) throws Throwable {\n"
                + "        if (x != 10 || y != 20) throw new AssertionError(\"Stale statics: x=\" + x + \" y=\" + y);\n"
                + "        SET_INT.invoke(WarmIndirectMain.class.getField(\"x\"), null, 99);\n"
                + "        MH_FV.invokeExact(WarmIndirectMain.class.getField(\"y\"), (Object) null, 88);\n"
                + "        if (x != 99 || y != 88) throw new AssertionError(\"Unwritten statics\");\n"
                + "    }\n"
                + "}\n";

        String mutableWriterSrc = ""
                + "package waveq;\n"
                + "import java.lang.invoke.MethodHandle;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.MethodType;\n"
                + "import java.lang.reflect.Field;\n"
                + "import java.lang.reflect.Method;\n"
                + "public class MutableStaticWriter {\n"
                + "    public static int[] mutableArr = new int[]{1};\n"
                + "    public static void writeViaMethodInvoke() throws Throwable {\n"
                + "        Method m = Field.class.getMethod(\"set\", Object.class, Object.class);\n"
                + "        m.invoke(MutableStaticWriter.class.getField(\"mutableArr\"), null, new int[]{9});\n"
                + "    }\n"
                + "    public static void writeViaFindVirtual() throws Throwable {\n"
                + "        MethodHandle mh = MethodHandles.lookup().findVirtual(\n"
                + "                Field.class, \"set\", MethodType.methodType(void.class, Object.class, Object.class));\n"
                + "        mh.invokeExact(MutableStaticWriter.class.getField(\"mutableArr\"), (Object) null, (Object) new int[]{8});\n"
                + "    }\n"
                + "}\n";
        String warmCleanMainSrc = ""
                + "package waveq;\n"
                + "import java.lang.invoke.MethodHandle;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.MethodType;\n"
                + "import java.lang.reflect.Field;\n"
                + "import java.lang.reflect.Method;\n"
                + "public class WarmCleanIndirectMain {\n"
                + "    public static int x = 10;\n"
                + "    public static int y = 20;\n"
                + "    public static void main(String[] args) throws Throwable {\n"
                + "        if (x != 10 || y != 20) throw new AssertionError(\"Stale statics: x=\" + x + \" y=\" + y);\n"
                + "        Method setInt = Field.class.getMethod(\"setInt\", Object.class, int.class);\n"
                + "        setInt.invoke(WarmCleanIndirectMain.class.getField(\"x\"), null, 99);\n"
                + "        MethodHandle mh = MethodHandles.lookup().findVirtual(\n"
                + "                Field.class, \"setInt\", MethodType.methodType(void.class, Object.class, int.class));\n"
                + "        mh.invokeExact(WarmCleanIndirectMain.class.getField(\"y\"), (Object) null, 88);\n"
                + "        if (x != 99 || y != 88) throw new AssertionError(\"Unwritten statics\");\n"
                + "    }\n"
                + "}\n";
        Map<String, String> sources = new HashMap<>();
        sources.put("waveq/QClinitCounter.java", clinitCountSrc);
        sources.put("waveq/UninitTarget.java", uninitSrc);
        sources.put("waveq/UninitSelfTarget.java", uninitSelfSrc);
        sources.put("waveq/MutableStaticWriter.java", mutableWriterSrc);
        sources.put("waveq/other/DeniedIndirectWriter.java", otherPkgDeniedSrc);
        sources.put("waveq/SamePkgIndirectWriter.java", samePkgSrc);
        sources.put("waveq/WarmIndirectMain.java", warmMainSrc);
        sources.put("waveq/WarmCleanIndirectMain.java", warmCleanMainSrc);
        compileSources(classesDir, sources);

        // Pre-super Method.invoke bytecode target
        String preSuperInternal = "waveq/PreSuperMethodInvokeTarget";
        byte[] preSuperRaw = generatePreSuperMethodInvokeBytes(preSuperInternal);

        String[] internals = {
                "waveq/QClinitCounter",
                "waveq/UninitTarget",
                "waveq/UninitSelfTarget",
                "waveq/other/DeniedIndirectWriter",
                "waveq/SamePkgIndirectWriter",
                "waveq/SamePkgIndirectWriter$InvokeFn"
        };

        // 1) Accessible static primitive writes via Method.invoke, nested Method.invoke, Method::invoke,
        //    Lookup.findVirtual, bindTo, Lookup.bind, Lookup.unreflect, and meta-Lookup roll back cleanly
        ClassLoader loader = loadTransformedClasses(classesDir, internals, "full", true, false);
        Class<?> sameCls = Class.forName("waveq.SamePkgIndirectWriter", true, loader);
        Object inst = sameCls.getConstructor().newInstance();

        // Instance writes stay reusable
        RewindStaticUndoLog.beginEpoch();
        sameCls.getMethod("writeInstanceViaAllPaths", sameCls).invoke(inst, inst);
        assertEquals(44, sameCls.getField("instInt").getInt(inst));
        assertTrue(RewindStaticUndoLog.rollbackEpoch(), () -> RewindStaticUndoLog.getRetireReason());

        // Static primitive writes (including private same-class without setAccessible -> @CallerSensitive!)
        // roll back cleanly without retiring loader
        String[] cleanMethods = {
                "writePubViaMethodInvoke",
                "writePrivViaMethodInvokeNoSetAccessible",
                "writePubViaNestedMethodInvoke",
                "writePubViaMethodRefInvoke",
                "writePubViaFindVirtual",
                "writePubViaBoundFindVirtual",
                "writePubViaBind",
                "writePubViaUnreflect",
                "writePubViaMetaLookupAndMethodInvoke"
        };
        for (int i = 0; i < cleanMethods.length; i++) {
            String mName = cleanMethods[i];
            int val = 500 + i;
            RewindStaticUndoLog.beginEpoch();
            sameCls.getMethod(mName, int.class).invoke(inst, val);
            if ("writePrivViaMethodInvokeNoSetAccessible".equals(mName)) {
                assertEquals(val, sameCls.getMethod("readPrivInt").invoke(null));
            } else if ("writePubViaMetaLookupAndMethodInvoke".equals(mName)) {
                assertEquals((long) val, sameCls.getField("pubLong").getLong(null));
            } else {
                assertEquals(val, sameCls.getField("pubInt").getInt(null));
            }
            assertTrue(RewindStaticUndoLog.rollbackEpoch(),
                    () -> mName + " should roll back cleanly: " + RewindStaticUndoLog.getRetireReason());
            assertEquals(10, sameCls.getField("pubInt").getInt(null), mName + " must restore pubInt");
            assertEquals(20L, sameCls.getField("pubLong").getLong(null), mName + " must restore pubLong");
            assertEquals(30, sameCls.getMethod("readPrivInt").invoke(null), mName + " must restore privInt");
        }

        // Mutable static write via Method.invoke and Lookup.findVirtual retires loader
        for (String mutMethod : new String[]{"writeViaMethodInvoke", "writeViaFindVirtual"}) {
            RewindStaticUndoLog.resetForTest();
            ClassLoader mutLoader = loadTransformedClasses(
                    classesDir, new String[]{"waveq/MutableStaticWriter"}, "full", true, false);
            Class<?> mutCls = Class.forName("waveq.MutableStaticWriter", true, mutLoader);
            RewindStaticUndoLog.beginEpoch();
            mutCls.getMethod(mutMethod).invoke(null);
            assertFalse(RewindStaticUndoLog.rollbackEpoch(), mutMethod + " on int[] static must retire loader");
        }

        // 2) Denied indirect writes to uninitialized class must throw IllegalAccessException WITHOUT
        //    running <clinit> or retiring loader
        for (String deniedMode : new String[]{"viaMethodInvoke", "viaFindVirtual", "viaBind", "viaUnreflect"}) {
            RewindStaticUndoLog.resetForTest();
            ClassLoader lDenied = loadTransformedClasses(classesDir, internals, "full", true, false);
            Class<?> counter = Class.forName("waveq.QClinitCounter", true, lDenied);
            Class<?> deniedCls = Class.forName("waveq.other.DeniedIndirectWriter", true, lDenied);
            RewindStaticUndoLog.beginEpoch();
            InvocationTargetException ite = assertThrows(InvocationTargetException.class,
                    () -> deniedCls.getMethod(deniedMode).invoke(null),
                    deniedMode + " must throw");
            Throwable root = ite.getCause();
            if (root instanceof InvocationTargetException) {
                root = root.getCause();
            }
            assertInstanceOf(IllegalAccessException.class, root, deniedMode + " cause");
            assertEquals(0, counter.getField("count").getInt(null),
                    deniedMode + " must not initialize UninitTarget prematurely");
            assertTrue(RewindStaticUndoLog.rollbackEpoch(),
                    () -> deniedMode + " denied write must not retire: " + RewindStaticUndoLog.getRetireReason());
        }

        // 3) Allowed same-package indirect write to uninitialized non-public static field succeeds,
        //    runs <clinit> once, and conservatively retires loader
        for (String mode : new String[]{"invoke", "findVirtual", "bind", "unreflect"}) {
            RewindStaticUndoLog.resetForTest();
            ClassLoader lAllow = loadTransformedClasses(classesDir, internals, "full", true, false);
            Class<?> allowCls = Class.forName("waveq.SamePkgIndirectWriter", true, lAllow);
            Object allowInst = allowCls.getConstructor().newInstance();
            RewindStaticUndoLog.beginEpoch();
            allowCls.getMethod("writeUninitPkg", String.class).invoke(allowInst, mode);
            Class<?> uninitCls = Class.forName("waveq.UninitSelfTarget", false, lAllow);
            assertEquals(1, uninitCls.getField("selfClinit").getInt(null), mode + " should run <clinit> once");
            assertEquals(88, uninitCls.getMethod("readPkgSecret").invoke(null));
            assertFalse(RewindStaticUndoLog.rollbackEpoch(),
                    mode + " on uninitialized package-private static must retire loader");
            assertTrue(RewindStaticUndoLog.getRetireReason().contains("reflective_putstatic_uninitialized"),
                    () -> mode + " retireReason=" + RewindStaticUndoLog.getRetireReason());
        }

        // 4) Pre-super Method.invoke on Field.setInt inside <init> before Object.<init>()
        {
            RewindStaticUndoLog.resetForTest();
            Map<String, byte[]> rawMap = new HashMap<>();
            rawMap.put("waveq/UninitSelfTarget.class", Files.readAllBytes(classesDir.resolve("waveq/UninitSelfTarget.class")));
            rawMap.put(preSuperInternal + ".class", preSuperRaw);
            Map<String, byte[]> transMap = new HashMap<>();
            MapResourceClassLoader preLoader = new MapResourceClassLoader(
                    WaveQJvmFixesTest.class.getClassLoader(), rawMap, transMap);
            transMap.put("waveq/UninitSelfTarget", transformWithLoader(
                    preLoader, "waveq/UninitSelfTarget", rawMap.get("waveq/UninitSelfTarget.class"), "full", true, false));
            transMap.put(preSuperInternal, transformWithLoader(
                    preLoader, preSuperInternal, preSuperRaw, "full", true, false));

            Class<?> preCls = Class.forName(preSuperInternal.replace('/', '.'), true, preLoader);
            Class<?> uninitCls = Class.forName("waveq.UninitSelfTarget", false, preLoader);
            Field pkgF = uninitCls.getDeclaredField("pkgSecret");
            RewindStaticUndoLog.beginEpoch();
            preCls.getConstructor(Field.class).newInstance(pkgF);
            assertEquals(1, uninitCls.getField("selfClinit").getInt(null));
            assertEquals(77, uninitCls.getMethod("readPkgSecret").invoke(null));
            assertFalse(RewindStaticUndoLog.rollbackEpoch(),
                    "Pre-super Method.invoke on uninitialized package-private Field.setInt must retire");
            assertTrue(RewindStaticUndoLog.getRetireReason().contains("reflective_putstatic_uninitialized"),
                    () -> "pre-super retireReason=" + RewindStaticUndoLog.getRetireReason());
        }

        // 5) Race detection tracks writes through Method.invoke on Field.setInt
        {
            RewindScheduler.SessionConfig raceCfg = baseConfig(dir.resolve("qjvm01-race"), 1L);
            raceCfg.detectRaces = true;
            RewindScheduler.SessionResult res = runSessionReturningResult(raceCfg, sched ->
                    sameCls.getMethod("concurrentMethodInvokeRace").invoke(inst));
            assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : "");
            assertTrue(hasRaceOn(raceCfg.runDir, "plainRaceData"),
                    "Method.invoke on Field.setInt must participate in race detection");
        }

        // 6) End-to-end warm server:
        //    6a) Local Method.invoke & Lookup.findVirtual on public static primitives roll back cleanly WITHOUT retiring
        Path cleanStderrLog = dir.resolve("qjvm01-clean-stderr.log");
        Process cleanProc = startWarmServer(dir, classesDir, true, cleanStderrLog, 5_000L);
        try (BufferedWriter stdin = new BufferedWriter(new OutputStreamWriter(cleanProc.getOutputStream(), StandardCharsets.UTF_8));
             BufferedReader stdout = new BufferedReader(new InputStreamReader(cleanProc.getInputStream(), StandardCharsets.UTF_8))) {
            stdin.write("{\"op\":\"ping\",\"requestId\":\"qjvm01-clean-ping\"}\n");
            stdin.flush();
            assertNotNull(stdout.readLine());

            for (int epoch = 1; epoch <= 3; epoch++) {
                Path runDir = dir.resolve("qjvm01-warm-clean-" + epoch);
                Files.createDirectories(runDir);
                String reqId = "warm-clean-qjvm01-" + epoch;
                stdin.write(buildRunRequest(reqId, reqId, runDir, epoch,
                        "waveq.WarmCleanIndirectMain", "main", null) + "\n");
                stdin.flush();
                Map<String, Object> reply = RewindRunner.parseJsonObject(stdout.readLine());
                assertEquals(Boolean.TRUE, reply.get("ok"), "clean epoch " + epoch + ": " + reply);
                @SuppressWarnings("unchecked")
                Map<String, Object> result = (Map<String, Object>) reply.get("result");
                assertEquals("pass", result.get("status"), "clean epoch " + epoch + ": " + reply);
                assertEquals(Boolean.TRUE, reply.get("reusable"), "clean epoch " + epoch + ": " + reply);
            }
            stdin.write("{\"op\":\"shutdown\"}\n");
            stdin.flush();
            stdout.readLine();
        }
        assertTrue(cleanProc.waitFor(15, TimeUnit.SECONDS));
        assertEquals(0, cleanProc.exitValue());
        String cleanStderr = new String(Files.readAllBytes(cleanStderrLog), StandardCharsets.UTF_8);
        assertFalse(cleanStderr.contains("shared loader retired"),
                "Clean indirect static primitive writes must NOT retire warm loader:\n" + cleanStderr);

        //    6b) Cached static Method/MethodHandle fields still stay isolated across runs
        Path stderrLog = dir.resolve("qjvm01-stderr.log");
        Process proc = startWarmServer(dir, classesDir, true, stderrLog, 5_000L);
        try (BufferedWriter stdin = new BufferedWriter(new OutputStreamWriter(proc.getOutputStream(), StandardCharsets.UTF_8));
             BufferedReader stdout = new BufferedReader(new InputStreamReader(proc.getInputStream(), StandardCharsets.UTF_8))) {
            stdin.write("{\"op\":\"ping\",\"requestId\":\"qjvm01-ping\"}\n");
            stdin.flush();
            assertNotNull(stdout.readLine());

            for (int epoch = 1; epoch <= 3; epoch++) {
                Path runDir = dir.resolve("qjvm01-warm-" + epoch);
                Files.createDirectories(runDir);
                String reqId = "warm-qjvm01-" + epoch;
                stdin.write(buildRunRequest(reqId, reqId, runDir, epoch,
                        "waveq.WarmIndirectMain", "main", null) + "\n");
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
    }

    private static byte[] generatePreSuperMethodInvokeBytes(String internal) {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES | ClassWriter.COMPUTE_MAXS);
        cw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, internal, null, "java/lang/Object", null);

        // <init>(Field f) { Method m = Field.class.getMethod("setInt", Object.class, int.class); m.invoke(f, null, 77); super(); }
        MethodVisitor mv = cw.visitMethod(Opcodes.ACC_PUBLIC, "<init>", "(Ljava/lang/reflect/Field;)V",
                null, new String[]{"java/lang/Throwable"});
        mv.visitCode();
        mv.visitLdcInsn(org.objectweb.asm.Type.getObjectType("java/lang/reflect/Field"));
        mv.visitLdcInsn("setInt");
        mv.visitInsn(Opcodes.ICONST_2);
        mv.visitTypeInsn(Opcodes.ANEWARRAY, "java/lang/Class");
        mv.visitInsn(Opcodes.DUP);
        mv.visitInsn(Opcodes.ICONST_0);
        mv.visitLdcInsn(org.objectweb.asm.Type.getObjectType("java/lang/Object"));
        mv.visitInsn(Opcodes.AASTORE);
        mv.visitInsn(Opcodes.DUP);
        mv.visitInsn(Opcodes.ICONST_1);
        mv.visitFieldInsn(Opcodes.GETSTATIC, "java/lang/Integer", "TYPE", "Ljava/lang/Class;");
        mv.visitInsn(Opcodes.AASTORE);
        mv.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/Class", "getMethod",
                "(Ljava/lang/String;[Ljava/lang/Class;)Ljava/lang/reflect/Method;", false);
        mv.visitVarInsn(Opcodes.ALOAD, 1);
        mv.visitInsn(Opcodes.ICONST_2);
        mv.visitTypeInsn(Opcodes.ANEWARRAY, "java/lang/Object");
        mv.visitInsn(Opcodes.DUP);
        mv.visitInsn(Opcodes.ICONST_1);
        mv.visitIntInsn(Opcodes.BIPUSH, 77);
        mv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/lang/Integer", "valueOf", "(I)Ljava/lang/Integer;", false);
        mv.visitInsn(Opcodes.AASTORE);
        mv.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/reflect/Method", "invoke",
                "(Ljava/lang/Object;[Ljava/lang/Object;)Ljava/lang/Object;", false);
        mv.visitInsn(Opcodes.POP);
        mv.visitVarInsn(Opcodes.ALOAD, 0);
        mv.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/Object", "<init>", "()V", false);
        mv.visitInsn(Opcodes.RETURN);
        mv.visitMaxs(0, 0);
        mv.visitEnd();
        cw.visitEnd();
        return cw.toByteArray();
    }

    // -------------------------------------------------------------------------
    // 2. Q-JVM-02: ByteOrder retention & conversion for view VarHandles
    // -------------------------------------------------------------------------

    @Test
    void viewVarHandlesConvertCrossEndianStaleReadsAndPreserveHb(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-qjvm02");
        String src = ""
                + "package waveq;\n"
                + "import java.lang.invoke.MethodHandle;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.MethodType;\n"
                + "import java.lang.invoke.VarHandle;\n"
                + "import java.lang.ref.WeakReference;\n"
                + "import java.nio.ByteBuffer;\n"
                + "import java.nio.ByteOrder;\n"
                + "import java.util.concurrent.atomic.AtomicInteger;\n"
                + "import java.util.function.BiFunction;\n"
                + "public class CrossEndianViewTarget {\n"
                + "    private static final VarHandle BA_INT_BE = MethodHandles.byteArrayViewVarHandle(int[].class, ByteOrder.BIG_ENDIAN);\n"
                + "    private static final VarHandle BA_INT_LE = MethodHandles.byteArrayViewVarHandle(int[].class, ByteOrder.LITTLE_ENDIAN);\n"
                + "    private static final VarHandle BA_LONG_BE = MethodHandles.byteArrayViewVarHandle(long[].class, ByteOrder.BIG_ENDIAN);\n"
                + "    private static final VarHandle BA_LONG_LE = MethodHandles.byteArrayViewVarHandle(long[].class, ByteOrder.LITTLE_ENDIAN);\n"
                + "    private static final VarHandle BA_SHORT_BE = MethodHandles.byteArrayViewVarHandle(short[].class, ByteOrder.BIG_ENDIAN);\n"
                + "    private static final VarHandle BA_SHORT_LE = MethodHandles.byteArrayViewVarHandle(short[].class, ByteOrder.LITTLE_ENDIAN);\n"
                + "    private static final VarHandle BA_CHAR_BE = MethodHandles.byteArrayViewVarHandle(char[].class, ByteOrder.BIG_ENDIAN);\n"
                + "    private static final VarHandle BA_CHAR_LE = MethodHandles.byteArrayViewVarHandle(char[].class, ByteOrder.LITTLE_ENDIAN);\n"
                + "    private static final VarHandle BA_FLOAT_BE = MethodHandles.byteArrayViewVarHandle(float[].class, ByteOrder.BIG_ENDIAN);\n"
                + "    private static final VarHandle BA_FLOAT_LE = MethodHandles.byteArrayViewVarHandle(float[].class, ByteOrder.LITTLE_ENDIAN);\n"
                + "    private static final VarHandle BA_DOUBLE_BE = MethodHandles.byteArrayViewVarHandle(double[].class, ByteOrder.BIG_ENDIAN);\n"
                + "    private static final VarHandle BA_DOUBLE_LE = MethodHandles.byteArrayViewVarHandle(double[].class, ByteOrder.LITTLE_ENDIAN);\n"
                + "    private static final VarHandle BB_INT_BE;\n"
                + "    private static final VarHandle BB_INT_LE;\n"
                + "    static {\n"
                + "        try {\n"
                + "            BiFunction<Class<?>, ByteOrder, VarHandle> fn = MethodHandles::byteBufferViewVarHandle;\n"
                + "            BB_INT_BE = fn.apply(int[].class, ByteOrder.BIG_ENDIAN).withInvokeExactBehavior();\n"
                + "            MethodHandle mh = MethodHandles.lookup().findStatic(MethodHandles.class, \"byteBufferViewVarHandle\",\n"
                + "                    MethodType.methodType(VarHandle.class, Class.class, ByteOrder.class));\n"
                + "            BB_INT_LE = (VarHandle) mh.invokeExact(int[].class, ByteOrder.LITTLE_ENDIAN);\n"
                + "        } catch (Throwable t) { throw new AssertionError(t); }\n"
                + "    }\n"
                + "    public int plainData = 0;\n"
                + "\n"
                + "    public int crossEndianByteArrayIntReadAfterTwoWrites(boolean beWriter) {\n"
                + "        byte[] arr = new byte[8];\n"
                + "        VarHandle w = beWriter ? BA_INT_BE : BA_INT_LE;\n"
                + "        VarHandle r = beWriter ? BA_INT_LE : BA_INT_BE;\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            w.set(arr, 0, 1);\n"
                + "            w.set(arr, 0, 2);\n"
                + "        });\n"
                + "        t1.start();\n"
                + "        int got = (int) r.get(arr, 0);\n"
                + "        try { t1.join(); } catch (InterruptedException e) { throw new AssertionError(e); }\n"
                + "        return got;\n"
                + "    }\n"
                + "    public int crossEndianByteBufferIntRead(boolean direct) {\n"
                + "        ByteBuffer buf = direct ? ByteBuffer.allocateDirect(8) : ByteBuffer.allocate(8);\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            BB_INT_BE.set(buf, 0, 1);\n"
                + "            BB_INT_BE.set(buf, 0, 2);\n"
                + "        });\n"
                + "        t1.start();\n"
                + "        int got = (int) BB_INT_LE.get(buf, 0);\n"
                + "        try { t1.join(); } catch (InterruptedException e) { throw new AssertionError(e); }\n"
                + "        return got;\n"
                + "    }\n"
                + "    public int crossByteArrayToByteBufferOrderRead() {\n"
                + "        byte[] backing = new byte[8];\n"
                + "        ByteBuffer buf = ByteBuffer.wrap(backing);\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            BA_INT_BE.set(backing, 0, 1);\n"
                + "            BA_INT_BE.set(backing, 0, 2);\n"
                + "        });\n"
                + "        t1.start();\n"
                + "        int got = (int) BB_INT_LE.get(buf, 0);\n"
                + "        try { t1.join(); } catch (InterruptedException e) { throw new AssertionError(e); }\n"
                + "        return got;\n"
                + "    }\n"
                + "    public long crossEndianLongRead() {\n"
                + "        byte[] arr = new byte[8];\n"
                + "        Thread t1 = new Thread(() -> BA_LONG_BE.set(arr, 0, 1L));\n"
                + "        t1.start();\n"
                + "        long got = (long) BA_LONG_LE.get(arr, 0);\n"
                + "        try { t1.join(); } catch (InterruptedException e) { throw new AssertionError(e); }\n"
                + "        return got;\n"
                + "    }\n"
                + "    public short crossEndianShortRead() {\n"
                + "        byte[] arr = new byte[4];\n"
                + "        Thread t1 = new Thread(() -> BA_SHORT_BE.set(arr, 0, (short) 1));\n"
                + "        t1.start();\n"
                + "        short got = (short) BA_SHORT_LE.get(arr, 0);\n"
                + "        try { t1.join(); } catch (InterruptedException e) { throw new AssertionError(e); }\n"
                + "        return got;\n"
                + "    }\n"
                + "    public char crossEndianCharRead() {\n"
                + "        byte[] arr = new byte[4];\n"
                + "        Thread t1 = new Thread(() -> BA_CHAR_BE.set(arr, 0, (char) 1));\n"
                + "        t1.start();\n"
                + "        char got = (char) BA_CHAR_LE.get(arr, 0);\n"
                + "        try { t1.join(); } catch (InterruptedException e) { throw new AssertionError(e); }\n"
                + "        return got;\n"
                + "    }\n"
                + "    public int crossEndianFloatRawBitsRead() {\n"
                + "        byte[] arr = new byte[8];\n"
                + "        Thread t1 = new Thread(() -> BA_FLOAT_BE.set(arr, 0, 1.0f));\n"
                + "        t1.start();\n"
                + "        float got = (float) BA_FLOAT_LE.get(arr, 0);\n"
                + "        try { t1.join(); } catch (InterruptedException e) { throw new AssertionError(e); }\n"
                + "        return Float.floatToRawIntBits(got);\n"
                + "    }\n"
                + "    public long crossEndianDoubleRawBitsRead() {\n"
                + "        byte[] arr = new byte[8];\n"
                + "        Thread t1 = new Thread(() -> BA_DOUBLE_BE.set(arr, 0, 1.0d));\n"
                + "        t1.start();\n"
                + "        double got = (double) BA_DOUBLE_LE.get(arr, 0);\n"
                + "        try { t1.join(); } catch (InterruptedException e) { throw new AssertionError(e); }\n"
                + "        return Double.doubleToRawLongBits(got);\n"
                + "    }\n"
                + "    public int crossEndianDirectBufferSync() throws InterruptedException {\n"
                + "        ByteBuffer buf = ByteBuffer.allocateDirect(8);\n"
                + "        AtomicInteger gate = new AtomicInteger(0);\n"
                + "        int[] out = new int[1];\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            plainData = 777;\n"
                + "            BB_INT_BE.setRelease(buf, 0, 1);\n"
                + "            gate.setOpaque(1);\n"
                + "        });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            while (gate.getOpaque() == 0) Thread.yield();\n"
                + "            if ((int) BB_INT_LE.getAcquire(buf, 0) != Integer.reverseBytes(1)) throw new AssertionError();\n"
                + "            out[0] = plainData;\n"
                + "        });\n"
                + "        t1.start(); t2.start(); t1.join(); t2.join();\n"
                + "        return out[0];\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Collections.singletonMap("waveq/CrossEndianViewTarget.java", src));
        ClassLoader loader = loadTransformedClasses(
                classesDir, new String[]{"waveq/CrossEndianViewTarget"}, "full", false, true);
        Class<?> cls = Class.forName("waveq.CrossEndianViewTarget", true, loader);

        Set<Integer> allowedInts = Set.of(0, Integer.reverseBytes(1), Integer.reverseBytes(2));
        for (boolean beWriter : new boolean[]{true, false}) {
            Set<Integer> observed = new HashSet<>();
            for (long seed = 1L; seed <= 30L; seed++) {
                RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("qjvm02-ba-" + beWriter + "-" + seed), seed);
                cfg.staleReads = true;
                int[] got = new int[1];
                RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                    Object inst = cls.getConstructor().newInstance();
                    got[0] = (Integer) cls.getMethod("crossEndianByteArrayIntReadAfterTwoWrites", boolean.class)
                            .invoke(inst, beWriter);
                });
                assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : "");
                assertTrue(allowedInts.contains(got[0]),
                        "Cross-endian byteArray view returned impossible value " + got[0] + " on seed " + seed);
                observed.add(got[0]);
            }
            assertTrue(observed.contains(Integer.reverseBytes(1)) || observed.contains(0),
                    "Expected converted stale read across seeds (beWriter=" + beWriter + "): " + observed);
        }

        for (boolean direct : new boolean[]{false, true}) {
            Set<Integer> observed = new HashSet<>();
            for (long seed = 1L; seed <= 25L; seed++) {
                RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("qjvm02-bb-" + direct + "-" + seed), seed);
                cfg.staleReads = true;
                int[] got = new int[1];
                RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                    Object inst = cls.getConstructor().newInstance();
                    got[0] = (Integer) cls.getMethod("crossEndianByteBufferIntRead", boolean.class)
                            .invoke(inst, direct);
                });
                assertEquals("pass", res.status);
                assertTrue(allowedInts.contains(got[0]),
                        "Cross-endian ByteBuffer view (direct=" + direct + ") returned impossible value " + got[0]);
                observed.add(got[0]);
            }
            assertTrue(observed.contains(Integer.reverseBytes(1)) || observed.contains(0),
                    "Expected converted stale read for ByteBuffer (direct=" + direct + "): " + observed);
        }

        for (long seed = 1L; seed <= 20L; seed++) {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("qjvm02-cross-" + seed), seed);
            cfg.staleReads = true;
            int[] got = new int[1];
            RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                got[0] = (Integer) cls.getMethod("crossByteArrayToByteBufferOrderRead").invoke(inst);
            });
            assertEquals("pass", res.status);
            assertTrue(allowedInts.contains(got[0]), "Cross-view returned impossible value " + got[0]);
        }

        // Check long, short, char, float, double cross-endian stale safety
        Set<Long> allowedLongs = Set.of(0L, Long.reverseBytes(1L));
        Set<Short> allowedShorts = Set.of((short) 0, Short.reverseBytes((short) 1));
        Set<Character> allowedChars = Set.of((char) 0, Character.reverseBytes((char) 1));
        Set<Integer> allowedFloatBits = Set.of(0, Integer.reverseBytes(Float.floatToRawIntBits(1.0f)));
        Set<Long> allowedDoubleBits = Set.of(0L, Long.reverseBytes(Double.doubleToRawLongBits(1.0d)));
        for (long seed = 1L; seed <= 12L; seed++) {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("qjvm02-types-" + seed), seed);
            cfg.staleReads = true;
            RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                assertTrue(allowedLongs.contains((Long) cls.getMethod("crossEndianLongRead").invoke(inst)));
                assertTrue(allowedShorts.contains((Short) cls.getMethod("crossEndianShortRead").invoke(inst)));
                assertTrue(allowedChars.contains((Character) cls.getMethod("crossEndianCharRead").invoke(inst)));
                assertTrue(allowedFloatBits.contains((Integer) cls.getMethod("crossEndianFloatRawBitsRead").invoke(inst)));
                assertTrue(allowedDoubleBits.contains((Long) cls.getMethod("crossEndianDoubleRawBitsRead").invoke(inst)));
            });
            assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : "");
        }

        // Cross-endian happens-before synchronization is preserved (no false race)
        {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("qjvm02-hb"), 1L);
            cfg.detectRaces = true;
            int[] out = new int[1];
            RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                out[0] = (Integer) cls.getMethod("crossEndianDirectBufferSync").invoke(inst);
            });
            assertEquals("pass", res.status);
            assertEquals(777, out[0]);
            assertFalse(hasRaceOn(cfg.runDir, "plainData"),
                    "Cross-endian views on same ByteBuffer offset must share HB key");
        }

        // Unknown-ByteOrder registration fallback safely disables stale substitution while preserving HB
        {
            VarHandle rawBe = MethodHandles.byteArrayViewVarHandle(int[].class, ByteOrder.BIG_ENDIAN);
            VarHandle rawLe = MethodHandles.byteArrayViewVarHandle(int[].class, ByteOrder.LITTLE_ENDIAN);
            Method regBa1 = Class.forName("dev.rewind.rt.RewindVarHandles")
                    .getDeclaredMethod("registerByteArrayViewHandle", Object.class);
            regBa1.invoke(null, rawBe);
            regBa1.invoke(null, rawLe);
            Method varHandleRecordWrite = Class.forName("dev.rewind.rt.RewindVarHandles")
                    .getDeclaredMethod("varHandleRecordWrite",
                            Object.class, Object.class, Object.class, Object.class, Object.class,
                            String.class, boolean.class, String.class, int.class);
            Method varHandleMaybeStaleInt = Class.forName("dev.rewind.rt.RewindVarHandles")
                    .getDeclaredMethod("varHandleMaybeStaleInt",
                            Object.class, Object.class, Object.class, int.class,
                            String.class, boolean.class, String.class, int.class);
            byte[] arr = new byte[8];
            for (long seed = 1L; seed <= 10L; seed++) {
                RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("qjvm02-unknown-order-" + seed), seed);
                cfg.staleReads = true;
                RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                    rawBe.set(arr, 0, 1);
                    varHandleRecordWrite.invoke(null, rawBe, arr, 0, 0, 1, "set", false, "Test.java", 1);
                    int actual = (int) rawLe.get(arr, 0);
                    int got = (int) varHandleMaybeStaleInt.invoke(
                            null, rawLe, arr, 0, actual, "get", false, "Test.java", 2);
                    assertEquals(Integer.reverseBytes(1), got,
                            "Un-ordered view handle must never inject cross-endian value");
                });
                assertEquals("pass", res.status);
            }
        }
    }

    // -------------------------------------------------------------------------
    // 3. Q-JVM-03: Direct & read-only ByteBuffer alias lineage tracking
    // -------------------------------------------------------------------------

    @Test
    void directAndReadOnlyByteBufferAliasesShareHbKeysAndEffectiveOffsets(@TempDir Path dir)
            throws Throwable {
        Path classesDir = dir.resolve("classes-qjvm03");
        Path mappedFile = dir.resolve("mapped.bin");
        Files.write(mappedFile, new byte[32]);

        String src = ""
                + "package waveq;\n"
                + "import java.io.IOException;\n"
                + "import java.lang.invoke.MethodHandle;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.MethodType;\n"
                + "import java.lang.invoke.VarHandle;\n"
                + "import java.lang.ref.WeakReference;\n"
                + "import java.nio.ByteBuffer;\n"
                + "import java.nio.ByteOrder;\n"
                + "import java.nio.MappedByteBuffer;\n"
                + "import java.nio.channels.FileChannel;\n"
                + "import java.nio.file.Path;\n"
                + "import java.nio.file.StandardOpenOption;\n"
                + "import java.util.concurrent.atomic.AtomicInteger;\n"
                + "import java.util.function.Function;\n"
                + "import java.util.function.Supplier;\n"
                + "public class DirectAliasTarget {\n"
                + "    private static final VarHandle BB_BE = MethodHandles.byteBufferViewVarHandle(int[].class, ByteOrder.BIG_ENDIAN);\n"
                + "    private static final VarHandle BB_LE = MethodHandles.byteBufferViewVarHandle(int[].class, ByteOrder.LITTLE_ENDIAN);\n"
                + "    private static final VarHandle BA_BE = MethodHandles.byteArrayViewVarHandle(int[].class, ByteOrder.BIG_ENDIAN);\n"
                + "    public int plainData = 0;\n"
                + "\n"
                + "    private static ByteBuffer deriveAlias(ByteBuffer base, String mode) {\n"
                + "        try {\n"
                + "            switch (mode) {\n"
                + "                case \"duplicate\": return base.duplicate();\n"
                + "                case \"slice4\": return base.slice(4, 16);\n"
                + "                case \"slice8\": return base.position(8).slice();\n"
                + "                case \"slice2_8\": return base.slice(8, 16);\n"
                + "                case \"asReadOnly\": return base.asReadOnlyBuffer();\n"
                + "                case \"chained\": return base.asReadOnlyBuffer().position(4).slice().duplicate().position(4).slice();\n"
                + "                case \"alignedSlice8\": return base.position(1).alignedSlice(8);\n"
                + "                case \"methodRefDup\": {\n"
                + "                    Function<ByteBuffer, ByteBuffer> fn = ByteBuffer::duplicate;\n"
                + "                    return fn.apply(base);\n"
                + "                }\n"
                + "                case \"boundMethodRefSlice\": {\n"
                + "                    ByteBuffer pos = base.duplicate().position(8);\n"
                + "                    Supplier<ByteBuffer> fn = pos::slice;\n"
                + "                    return fn.get();\n"
                + "                }\n"
                + "                case \"lookupFindVirtualDup\": {\n"
                + "                    MethodHandle mh = MethodHandles.lookup().findVirtual(\n"
                + "                            ByteBuffer.class, \"duplicate\", MethodType.methodType(ByteBuffer.class));\n"
                + "                    return (ByteBuffer) mh.invokeExact(base);\n"
                + "                }\n"
                + "                case \"lookupBindDup\": {\n"
                + "                    MethodHandle mh = MethodHandles.lookup().findVirtual(\n"
                + "                            ByteBuffer.class, \"duplicate\", MethodType.methodType(ByteBuffer.class))\n"
                + "                            .bindTo(base);\n"
                + "                    return (ByteBuffer) mh.invokeExact();\n"
                + "                }\n"
                + "                case \"lookupUnreflectSlice\": {\n"
                + "                    MethodHandle mh = MethodHandles.lookup().unreflect(ByteBuffer.class.getMethod(\"slice\"));\n"
                + "                    return (ByteBuffer) mh.invokeExact(base.duplicate().position(8));\n"
                + "                }\n"
                + "                default: throw new IllegalArgumentException(mode);\n"
                + "            }\n"
                + "        } catch (Throwable t) { throw new AssertionError(t); }\n"
                + "    }\n"
                + "    private static int expectedWriteOffset(ByteBuffer base, String mode) {\n"
                + "        if (\"slice8\".equals(mode) || \"slice2_8\".equals(mode) || \"chained\".equals(mode)\n"
                + "                || \"boundMethodRefSlice\".equals(mode) || \"lookupUnreflectSlice\".equals(mode)) {\n"
                + "            return 8;\n"
                + "        }\n"
                + "        if (\"alignedSlice8\".equals(mode)) {\n"
                + "            int mod = base.alignmentOffset(1, 8);\n"
                + "            return mod > 0 ? 1 + (8 - mod) : 1;\n"
                + "        }\n"
                + "        return 0;\n"
                + "    }\n"
                + "    public int directSync(String mode, boolean reverseDirection) throws InterruptedException {\n"
                + "        ByteBuffer buf = ByteBuffer.allocateDirect(32);\n"
                + "        ByteBuffer alias = deriveAlias(buf, mode);\n"
                + "        int bufOff = expectedWriteOffset(buf, mode);\n"
                + "        AtomicInteger gate = new AtomicInteger(0);\n"
                + "        int[] out = new int[1];\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            plainData = 505;\n"
                + "            if (reverseDirection) BB_BE.setRelease(alias, 0, 1);\n"
                + "            else BB_BE.setVolatile(buf, bufOff, 1);\n"
                + "            gate.setOpaque(1);\n"
                + "        });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            while (gate.getOpaque() == 0) Thread.yield();\n"
                + "            int v = reverseDirection ? (int) BB_BE.getAcquire(buf, bufOff) : (int) BB_BE.getVolatile(alias, 0);\n"
                + "            if (v != 1) throw new AssertionError(\"expected 1, got \" + v);\n"
                + "            out[0] = plainData;\n"
                + "        });\n"
                + "        t1.start(); t2.start(); t1.join(); t2.join();\n"
                + "        return out[0];\n"
                + "    }\n"
                + "    public int directOffsetMismatchRace(boolean distinctBuffers) throws InterruptedException {\n"
                + "        ByteBuffer buf = ByteBuffer.allocateDirect(32);\n"
                + "        ByteBuffer reader = distinctBuffers ? ByteBuffer.allocateDirect(32) : buf.position(4).slice();\n"
                + "        AtomicInteger gate = new AtomicInteger(0);\n"
                + "        int[] out = new int[1];\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            plainData = 606;\n"
                + "            BB_BE.setVolatile(buf, 0, 1);\n"
                + "            gate.setOpaque(1);\n"
                + "        });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            while (gate.getOpaque() == 0) Thread.yield();\n"
                + "            int ignored = (int) BB_BE.getVolatile(reader, 0);\n"
                + "            out[0] = plainData;\n"
                + "        });\n"
                + "        t1.start(); t2.start(); t1.join(); t2.join();\n"
                + "        return out[0];\n"
                + "    }\n"
                + "    public int mappedBufferAliasSync(Path file) throws IOException, InterruptedException {\n"
                + "        try (FileChannel ch = FileChannel.open(file, StandardOpenOption.READ, StandardOpenOption.WRITE)) {\n"
                + "            MappedByteBuffer mbb = ch.map(FileChannel.MapMode.READ_WRITE, 0, 32);\n"
                + "            ByteBuffer alias = mbb.asReadOnlyBuffer().position(8).slice();\n"
                + "            AtomicInteger gate = new AtomicInteger(0);\n"
                + "            int[] out = new int[1];\n"
                + "            Thread t1 = new Thread(() -> {\n"
                + "                plainData = 707;\n"
                + "                BB_BE.setVolatile(mbb, 8, 1);\n"
                + "                gate.setOpaque(1);\n"
                + "            });\n"
                + "            Thread t2 = new Thread(() -> {\n"
                + "                while (gate.getOpaque() == 0) Thread.yield();\n"
                + "                if ((int) BB_BE.getVolatile(alias, 0) != 1) throw new AssertionError();\n"
                + "                out[0] = plainData;\n"
                + "            });\n"
                + "            t1.start(); t2.start(); t1.join(); t2.join();\n"
                + "            return out[0];\n"
                + "        }\n"
                + "    }\n"
                + "    public int heapReadOnlyCrossArraySync() throws InterruptedException {\n"
                + "        byte[] backing = new byte[16];\n"
                + "        ByteBuffer roSlice = ByteBuffer.wrap(backing).asReadOnlyBuffer().position(8).slice();\n"
                + "        AtomicInteger gate = new AtomicInteger(0);\n"
                + "        int[] out = new int[1];\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            plainData = 808;\n"
                + "            BA_BE.setRelease(backing, 8, 1);\n"
                + "            gate.setOpaque(1);\n"
                + "        });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            while (gate.getOpaque() == 0) Thread.yield();\n"
                + "            if ((int) BB_BE.getAcquire(roSlice, 0) != 1) throw new AssertionError();\n"
                + "            out[0] = plainData;\n"
                + "        });\n"
                + "        t1.start(); t2.start(); t1.join(); t2.join();\n"
                + "        return out[0];\n"
                + "    }\n"
                + "    public int[] directAliasStaleReads(boolean crossEndian) {\n"
                + "        ByteBuffer buf = ByteBuffer.allocateDirect(32);\n"
                + "        ByteBuffer roSlice = buf.asReadOnlyBuffer().position(8).slice();\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            BB_BE.set(buf, 8, 1);\n"
                + "            BB_BE.set(buf, 8, 2);\n"
                + "        });\n"
                + "        t1.start();\n"
                + "        int[] out = new int[2];\n"
                + "        out[0] = crossEndian ? (int) BB_LE.get(roSlice, 0) : (int) BB_BE.get(roSlice, 0);\n"
                + "        out[1] = (int) BB_BE.get(buf, 0);\n"
                + "        try { t1.join(); } catch (InterruptedException e) { throw new AssertionError(e); }\n"
                + "        return out;\n"
                + "    }\n"
                + "    public WeakReference<ByteBuffer> createAndUseDisposedAlias() {\n"
                + "        ByteBuffer buf = ByteBuffer.allocateDirect(32);\n"
                + "        ByteBuffer dup = buf.duplicate();\n"
                + "        BB_BE.setVolatile(buf, 0, 42);\n"
                + "        if ((int) BB_BE.getVolatile(dup, 0) != 42) throw new AssertionError();\n"
                + "        return new WeakReference<>(buf);\n"
                + "    }\n"
                + "    public int survivingAliasesSyncAfterRootGc(ByteBuffer dup1, ByteBuffer dup2) throws InterruptedException {\n"
                + "        AtomicInteger gate = new AtomicInteger(0);\n"
                + "        int[] out = new int[1];\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            plainData = 909;\n"
                + "            BB_BE.setVolatile(dup1, 4, 1);\n"
                + "            gate.setOpaque(1);\n"
                + "        });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            while (gate.getOpaque() == 0) Thread.yield();\n"
                + "            if ((int) BB_BE.getVolatile(dup2, 0) != 1) throw new AssertionError();\n"
                + "            out[0] = plainData;\n"
                + "        });\n"
                + "        t1.start(); t2.start(); t1.join(); t2.join();\n"
                + "        return out[0];\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Collections.singletonMap("waveq/DirectAliasTarget.java", src));
        ClassLoader loader = loadTransformedClasses(
                classesDir, new String[]{"waveq/DirectAliasTarget"}, "full", false, true);
        Class<?> cls = Class.forName("waveq.DirectAliasTarget", true, loader);

        // 1) All direct ByteBuffer alias derivations share HB key with base buffer at matching effective offset
        String[] syncModes = {
                "duplicate", "slice8", "slice2_8", "asReadOnly", "chained", "alignedSlice8",
                "methodRefDup", "boundMethodRefSlice", "lookupFindVirtualDup", "lookupBindDup", "lookupUnreflectSlice"
        };
        for (String mode : syncModes) {
            boolean canWriteToAlias = !"asReadOnly".equals(mode) && !"chained".equals(mode);
            for (boolean reverse : (canWriteToAlias ? new boolean[]{false, true} : new boolean[]{false})) {
                RewindScheduler.SessionConfig cfg = baseConfig(
                        dir.resolve("qjvm03-sync-" + mode + "-" + reverse), 1L);
                cfg.detectRaces = true;
                int[] out = new int[1];
                RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                    Object inst = cls.getConstructor().newInstance();
                    out[0] = (Integer) cls.getMethod("directSync", String.class, boolean.class)
                            .invoke(inst, mode, reverse);
                });
                assertEquals("pass", res.status, () -> mode + ": " + (res.failure != null ? res.failure.message : ""));
                assertEquals(505, out[0], mode);
                assertFalse(hasRaceOn(cfg.runDir, "plainData"),
                        "Direct ByteBuffer alias mode=" + mode + " (reverse=" + reverse + ") must synchronize");
            }
        }

        // 2) Negative controls: distinct offsets & distinct direct buffers must NOT synchronize
        for (boolean distinct : new boolean[]{false, true}) {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("qjvm03-neg-" + distinct), 1L);
            cfg.detectRaces = true;
            RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                cls.getMethod("directOffsetMismatchRace", boolean.class).invoke(inst, distinct);
            });
            assertEquals("pass", res.status);
            assertTrue(hasRaceOn(cfg.runDir, "plainData"),
                    "Direct ByteBuffer mismatch (distinctBuffers=" + distinct + ") must report plainData race");
        }

        // 3) MappedByteBuffer alias synchronization
        {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("qjvm03-mapped"), 1L);
            cfg.detectRaces = true;
            int[] out = new int[1];
            RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                out[0] = (Integer) cls.getMethod("mappedBufferAliasSync", Path.class).invoke(inst, mappedFile);
            });
            assertEquals("pass", res.status);
            assertEquals(707, out[0]);
            assertFalse(hasRaceOn(cfg.runDir, "plainData"),
                    "MappedByteBuffer alias must synchronize with base MappedByteBuffer");
        }

        // 4) Heap ByteBuffer.asReadOnlyBuffer().position(8).slice() shares backing byte[] with byteArrayViewVarHandle
        {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("qjvm03-heap-ro"), 1L);
            cfg.detectRaces = true;
            int[] out = new int[1];
            RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                out[0] = (Integer) cls.getMethod("heapReadOnlyCrossArraySync").invoke(inst);
            });
            assertEquals("pass", res.status);
            assertEquals(808, out[0]);
            assertFalse(hasRaceOn(cfg.runDir, "plainData"),
                    "Heap read-only slice must share backing byte[] HB key with byteArrayViewVarHandle");
        }

        // 5) Stale reads across direct aliases (both same-endian and cross-endian)
        Set<Integer> sameObserved = new HashSet<>();
        Set<Integer> crossObserved = new HashSet<>();
        Set<Integer> allowedSame = Set.of(0, 1, 2);
        Set<Integer> allowedCross = Set.of(0, Integer.reverseBytes(1), Integer.reverseBytes(2));
        for (long seed = 1L; seed <= 25L; seed++) {
            RewindScheduler.SessionConfig sameCfg = baseConfig(dir.resolve("qjvm03-stale-same-" + seed), seed);
            sameCfg.staleReads = true;
            int[][] sameOut = new int[1][];
            RewindScheduler.SessionResult sameRes = runSessionReturningResult(sameCfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                sameOut[0] = (int[]) cls.getMethod("directAliasStaleReads", boolean.class).invoke(inst, false);
            });
            assertEquals("pass", sameRes.status);
            assertTrue(allowedSame.contains(sameOut[0][0]));
            assertEquals(0, sameOut[0][1], "Offset 0 must never receive stale write from offset 8");
            sameObserved.add(sameOut[0][0]);

            RewindScheduler.SessionConfig crossCfg = baseConfig(dir.resolve("qjvm03-stale-cross-" + seed), seed);
            crossCfg.staleReads = true;
            int[][] crossOut = new int[1][];
            RewindScheduler.SessionResult crossRes = runSessionReturningResult(crossCfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                crossOut[0] = (int[]) cls.getMethod("directAliasStaleReads", boolean.class).invoke(inst, true);
            });
            assertEquals("pass", crossRes.status);
            assertTrue(allowedCross.contains(crossOut[0][0]),
                    "Cross-endian direct alias observed impossible value " + crossOut[0][0]);
            assertEquals(0, crossOut[0][1], "Offset 0 must never receive stale write from offset 8");
            crossObserved.add(crossOut[0][0]);
        }
        assertTrue(sameObserved.contains(0) || sameObserved.contains(1),
                "Expected stale read through direct ByteBuffer alias: " + sameObserved);
        assertTrue(crossObserved.contains(0) || crossObserved.contains(Integer.reverseBytes(1)),
                "Expected converted cross-endian stale read through direct alias: " + crossObserved);

        // 6) Weak GC cleanup: active session lineage map must not pin disposed ByteBuffers,
        //    and surviving aliases still share HB keys after the root ByteBuffer is GC'd
        {
            RewindScheduler.SessionConfig gcCfg = baseConfig(dir.resolve("qjvm03-gc"), 1L);
            gcCfg.detectRaces = true;
            gcCfg.staleReads = true;
            RewindScheduler sched = RewindScheduler.startSession(gcCfg);
            Throwable err = null;
            try {
                Object inst = cls.getConstructor().newInstance();
                @SuppressWarnings("unchecked")
                WeakReference<ByteBuffer> ref = (WeakReference<ByteBuffer>) cls
                        .getMethod("createAndUseDisposedAlias").invoke(inst);
                for (int i = 0; i < 15 && ref.get() != null; i++) {
                    System.gc();
                    Thread.sleep(25);
                }
                assertNull(ref.get(), "ByteBuffer lineage map must not strongly pin disposed direct ByteBuffers");

                @SuppressWarnings("unchecked")
                WeakReference<ByteBuffer>[] aliasRefs = runSurvivingAliasesAndReturnRefs(cls, inst);
                for (int i = 0; i < 15
                        && (aliasRefs[0].get() != null || aliasRefs[1].get() != null || aliasRefs[2].get() != null);
                        i++) {
                    System.gc();
                    Thread.sleep(25);
                }
                assertFalse(hasRaceOn(gcCfg.runDir, "plainData"),
                        "Surviving aliases must share HB key across duplicate and slice");
                assertNull(aliasRefs[0].get(), "ByteBuffer lineage map must not pin root after aliases are disposed");
                assertNull(aliasRefs[1].get(), "ByteBuffer lineage map must not pin disposed duplicate");
                assertNull(aliasRefs[2].get(), "ByteBuffer lineage map must not pin disposed slice");
            } catch (Throwable t) {
                err = t;
            } finally {
                RewindScheduler.SessionResult res = sched.endSession(err);
                assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : "");
            }
        }
    }

    @SuppressWarnings("rawtypes")
    private static WeakReference[] runSurvivingAliasesAndReturnRefs(Class<?> cls, Object inst) throws Throwable {
        ByteBuffer[] surviving = new ByteBuffer[2];
        WeakReference<ByteBuffer> rootRef = createDirectRootAndSurvivingAliases(cls, surviving);
        WeakReference<ByteBuffer> dup1Ref = new WeakReference<>(surviving[0]);
        WeakReference<ByteBuffer> dup2Ref = new WeakReference<>(surviving[1]);
        int out = (Integer) cls.getMethod("survivingAliasesSyncAfterRootGc", ByteBuffer.class, ByteBuffer.class)
                .invoke(inst, surviving[0], surviving[1]);
        assertEquals(909, out);
        return new WeakReference[]{rootRef, dup1Ref, dup2Ref};
    }

    private static WeakReference<ByteBuffer> createDirectRootAndSurvivingAliases(
            Class<?> cls, ByteBuffer[] surviving) throws Throwable {
        ByteBuffer root = ByteBuffer.allocateDirect(32);
        Method m = cls.getDeclaredMethod("deriveAlias", ByteBuffer.class, String.class);
        m.setAccessible(true);
        surviving[0] = (ByteBuffer) m.invoke(null, root, "duplicate");
        surviving[1] = (ByteBuffer) m.invoke(null, root, "slice4");
        return new WeakReference<>(root);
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
        Map<String, byte[]> rawMap = new HashMap<>();
        Map<String, byte[]> transMap = new HashMap<>();
        MapResourceClassLoader loader = new MapResourceClassLoader(
                WaveQJvmFixesTest.class.getClassLoader(), rawMap, transMap);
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
        Path jarPath = tempDir.resolve("rewind-agent-waveq.jar");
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
