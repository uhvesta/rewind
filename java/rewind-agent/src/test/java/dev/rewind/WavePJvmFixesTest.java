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
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;
import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.ConstantDynamic;
import org.objectweb.asm.Handle;
import org.objectweb.asm.Label;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;
import org.objectweb.asm.Type;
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
import java.lang.invoke.MethodHandle;
import java.lang.invoke.MethodHandles;
import java.lang.invoke.MethodType;
import java.lang.invoke.VarHandle;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.net.URI;
import java.nio.ByteOrder;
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
public class WavePJvmFixesTest {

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
    // 1. P-JVM-01: Pure VarHandle stores excluded from acquire clock merges
    // -------------------------------------------------------------------------

    @Test
    void pureVarHandleStoresNeverPerformAcquireClockMerge(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-pjvm01");
        String src = ""
                + "package wavep;\n"
                + "import java.lang.invoke.MethodHandle;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.MethodType;\n"
                + "import java.lang.invoke.VarHandle;\n"
                + "import java.util.concurrent.atomic.AtomicInteger;\n"
                + "public class PureStoreAcquireTarget {\n"
                + "    private static final VarHandle VH;\n"
                + "    private static final MethodHandle MH_SET_VOL;\n"
                + "    private static final MethodHandle MH_GET_VOL;\n"
                + "    private static final MethodHandle INV_SET_VOL;\n"
                + "    private static final MethodHandle INV_GET_VOL;\n"
                + "    static {\n"
                + "        try {\n"
                + "            VH = MethodHandles.lookup().findVarHandle(PureStoreAcquireTarget.class, \"slot\", int.class);\n"
                + "            MH_SET_VOL = VH.toMethodHandle(VarHandle.AccessMode.SET_VOLATILE);\n"
                + "            MH_GET_VOL = VH.toMethodHandle(VarHandle.AccessMode.GET_VOLATILE);\n"
                + "            INV_SET_VOL = MethodHandles.varHandleInvoker(\n"
                + "                    VarHandle.AccessMode.SET_VOLATILE,\n"
                + "                    MethodType.methodType(void.class, PureStoreAcquireTarget.class, int.class));\n"
                + "            INV_GET_VOL = MethodHandles.varHandleInvoker(\n"
                + "                    VarHandle.AccessMode.GET_VOLATILE,\n"
                + "                    MethodType.methodType(int.class, PureStoreAcquireTarget.class));\n"
                + "        } catch (Exception e) { throw new AssertionError(e); }\n"
                + "    }\n"
                + "    public int slot = 0;\n"
                + "    public int plainData = 0;\n"
                + "\n"
                + "    public void directStoreModes(int v) {\n"
                + "        VH.set(this, v);\n"
                + "        VH.setOpaque(this, v);\n"
                + "        VH.setRelease(this, v);\n"
                + "        VH.setVolatile(this, v);\n"
                + "    }\n"
                + "\n"
                + "    public int directSetVolatileThenSetVolatileRace() throws InterruptedException {\n"
                + "        final AtomicInteger gate = new AtomicInteger(0);\n"
                + "        final int[] out = new int[1];\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            plainData = 11;\n"
                + "            VH.setVolatile(this, 1);\n"
                + "            gate.setOpaque(1);\n"
                + "        });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            while (gate.getOpaque() == 0) Thread.yield();\n"
                + "            VH.setVolatile(this, 2);\n"
                + "            out[0] = plainData;\n"
                + "        });\n"
                + "        t1.start(); t2.start(); t1.join(); t2.join();\n"
                + "        return out[0];\n"
                + "    }\n"
                + "\n"
                + "    public int directSetVolatileThenGetVolatileSync() throws InterruptedException {\n"
                + "        final AtomicInteger gate = new AtomicInteger(0);\n"
                + "        final int[] out = new int[1];\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            plainData = 22;\n"
                + "            VH.setVolatile(this, 1);\n"
                + "            gate.setOpaque(1);\n"
                + "        });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            while (gate.getOpaque() == 0) Thread.yield();\n"
                + "            if ((int) VH.getVolatile(this) != 1) throw new AssertionError();\n"
                + "            out[0] = plainData;\n"
                + "        });\n"
                + "        t1.start(); t2.start(); t1.join(); t2.join();\n"
                + "        return out[0];\n"
                + "    }\n"
                + "\n"
                + "    public int wrappedSetVolatileThenSetVolatileRace(boolean useInvoker) throws Throwable {\n"
                + "        final AtomicInteger gate = new AtomicInteger(0);\n"
                + "        final int[] out = new int[1];\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            plainData = 33;\n"
                + "            try {\n"
                + "                if (useInvoker) INV_SET_VOL.invokeExact(VH, this, 1);\n"
                + "                else MH_SET_VOL.invokeExact(this, 1);\n"
                + "            } catch (Throwable t) { throw new AssertionError(t); }\n"
                + "            gate.setOpaque(1);\n"
                + "        });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            while (gate.getOpaque() == 0) Thread.yield();\n"
                + "            try {\n"
                + "                if (useInvoker) INV_SET_VOL.invokeExact(VH, this, 2);\n"
                + "                else MH_SET_VOL.invokeExact(this, 2);\n"
                + "            } catch (Throwable t) { throw new AssertionError(t); }\n"
                + "            out[0] = plainData;\n"
                + "        });\n"
                + "        t1.start(); t2.start(); t1.join(); t2.join();\n"
                + "        return out[0];\n"
                + "    }\n"
                + "\n"
                + "    public int wrappedSetVolatileThenGetVolatileSync(boolean useInvoker) throws Throwable {\n"
                + "        final AtomicInteger gate = new AtomicInteger(0);\n"
                + "        final int[] out = new int[1];\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            plainData = 44;\n"
                + "            try {\n"
                + "                if (useInvoker) INV_SET_VOL.invokeExact(VH, this, 1);\n"
                + "                else MH_SET_VOL.invokeExact(this, 1);\n"
                + "            } catch (Throwable t) { throw new AssertionError(t); }\n"
                + "            gate.setOpaque(1);\n"
                + "        });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            while (gate.getOpaque() == 0) Thread.yield();\n"
                + "            try {\n"
                + "                int v = useInvoker ? (int) INV_GET_VOL.invokeExact(VH, this)\n"
                + "                                   : (int) MH_GET_VOL.invokeExact(this);\n"
                + "                if (v != 1) throw new AssertionError();\n"
                + "            } catch (Throwable t) { throw new AssertionError(t); }\n"
                + "            out[0] = plainData;\n"
                + "        });\n"
                + "        t1.start(); t2.start(); t1.join(); t2.join();\n"
                + "        return out[0];\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Collections.singletonMap("wavep/PureStoreAcquireTarget.java", src));
        byte[] raw = Files.readAllBytes(classesDir.resolve("wavep/PureStoreAcquireTarget.class"));
        byte[] transformed = transformWithLoader(
                WavePJvmFixesTest.class.getClassLoader(),
                "wavep/PureStoreAcquireTarget", raw, "full", false, true);

        // Bytecode check: directStoreModes (set, setOpaque, setRelease, setVolatile) must NOT call varHandleMaybeStale*
        ClassNode cn = new ClassNode();
        new ClassReader(transformed).accept(cn, 0);
        MethodNode directStoreModes = cn.methods.stream()
                .filter(m -> "directStoreModes".equals(m.name))
                .findFirst().orElseThrow();
        int maybeStaleCalls = 0;
        int recordWriteCalls = 0;
        for (AbstractInsnNode insn : directStoreModes.instructions) {
            if (insn instanceof MethodInsnNode) {
                MethodInsnNode min = (MethodInsnNode) insn;
                if ("dev/rewind/rt/RewindVarHandles".equals(min.owner)) {
                    if (min.name.startsWith("varHandleMaybeStale")) {
                        maybeStaleCalls++;
                    } else if ("varHandleRecordWrite".equals(min.name)) {
                        recordWriteCalls++;
                    }
                }
            }
        }
        assertEquals(0, maybeStaleCalls, "Pure VarHandle stores must not emit varHandleMaybeStale*");
        assertEquals(4, recordWriteCalls, "Expected 4 varHandleRecordWrite calls for 4 pure stores");

        Map<String, byte[]> rawMap = Collections.singletonMap("wavep/PureStoreAcquireTarget.class", raw);
        Map<String, byte[]> transMap = Collections.singletonMap("wavep/PureStoreAcquireTarget", transformed);
        MapResourceClassLoader loader = new MapResourceClassLoader(
                WavePJvmFixesTest.class.getClassLoader(), rawMap, transMap);
        Class<?> cls = Class.forName("wavep.PureStoreAcquireTarget", true, loader);

        // 1) Direct setVolatile -> setVolatile does NOT merge clocks -> race on plainData MUST be reported
        {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("pjvm01-direct-race"), 1L);
            cfg.detectRaces = true;
            RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                cls.getMethod("directSetVolatileThenSetVolatileRace").invoke(inst);
            });
            assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : "");
            assertTrue(hasRaceOn(cfg.runDir, "plainData"),
                    "setVolatile -> setVolatile must NOT merge clocks or hide plainData race");
        }

        // 2) Direct setVolatile -> getVolatile DOES synchronize
        {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("pjvm01-direct-sync"), 1L);
            cfg.detectRaces = true;
            RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                assertEquals(22, cls.getMethod("directSetVolatileThenGetVolatileSync").invoke(inst));
            });
            assertEquals("pass", res.status);
            assertFalse(hasRaceOn(cfg.runDir, "plainData"),
                    "setVolatile -> getVolatile must synchronize");
        }

        // 3) Wrapped MethodHandle (toMethodHandle + varHandleInvoker): setVolatile -> setVolatile must report race
        for (boolean useInvoker : new boolean[]{false, true}) {
            RewindScheduler.SessionConfig raceCfg = baseConfig(dir.resolve("pjvm01-mh-race-" + useInvoker), 1L);
            raceCfg.detectRaces = true;
            RewindScheduler.SessionResult raceRes = runSessionReturningResult(raceCfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                cls.getMethod("wrappedSetVolatileThenSetVolatileRace", boolean.class).invoke(inst, useInvoker);
            });
            assertEquals("pass", raceRes.status);
            assertTrue(hasRaceOn(raceCfg.runDir, "plainData"),
                    "Wrapped MethodHandle setVolatile -> setVolatile must NOT merge clocks (useInvoker=" + useInvoker + ")");

            RewindScheduler.SessionConfig syncCfg = baseConfig(dir.resolve("pjvm01-mh-sync-" + useInvoker), 1L);
            syncCfg.detectRaces = true;
            RewindScheduler.SessionResult syncRes = runSessionReturningResult(syncCfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                assertEquals(44, cls.getMethod("wrappedSetVolatileThenGetVolatileSync", boolean.class)
                        .invoke(inst, useInvoker));
            });
            assertEquals("pass", syncRes.status);
            assertFalse(hasRaceOn(syncCfg.runDir, "plainData"),
                    "Wrapped MethodHandle setVolatile -> getVolatile must synchronize (useInvoker=" + useInvoker + ")");
        }

        // 4) Direct RewindScheduler.maybeStaleWeakRead defense-in-depth against pure stores
        for (String pureStore : new String[]{"set", "setOpaque", "setRelease", "setVolatile", "setPlain", "lazySet"}) {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("pjvm01-sched-" + pureStore), 1L);
            cfg.detectRaces = true;
            Object shared = new Object();
            Object box = new Object();
            RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                java.util.concurrent.atomic.AtomicInteger gate = new java.util.concurrent.atomic.AtomicInteger(0);
                dev.rewind.rt.RewindThread t1 = new dev.rewind.rt.RewindThread(() -> {
                    sched.onFieldAccess(box, "pkg/Box", "data", true, false, "T:1");
                    sched.recordWeakWrite(shared, "slot#x", "I", 0, 1, "setVolatile", true, "T:2", false, false);
                    gate.setOpaque(1);
                });
                dev.rewind.rt.RewindThread t2 = new dev.rewind.rt.RewindThread(() -> {
                    while (gate.getOpaque() == 0) RewindHooks.threadYield("WavePJvmFixesTest.java", 1);
                    sched.maybeStaleWeakRead(shared, "slot#x", "I", 1, pureStore, true, "T:3", false, false);
                    sched.onFieldAccess(box, "pkg/Box", "data", false, false, "T:4");
                });
                t1.start(); t2.start();
                RewindHooks.threadJoin(t1, "WavePJvmFixesTest.java", 2);
                RewindHooks.threadJoin(t2, "WavePJvmFixesTest.java", 3);
            });
            assertEquals("pass", res.status);
            assertTrue(hasRaceOn(cfg.runDir, "pkg.Box#data"),
                    "Direct maybeStaleWeakRead with " + pureStore + " must NOT merge volatileHb clocks");
        }
    }

    // -------------------------------------------------------------------------
    // 2. P-JVM-02: Lookup.findStaticSetter / unreflectSetter invocation-time barrier
    // -------------------------------------------------------------------------

    @Test
    void preEpochLookupStaticSettersWrapAndRetireOnInvocation(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-pjvm02");
        String targetSrc = ""
                + "package wavep;\n"
                + "import java.lang.invoke.MethodHandle;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.MethodType;\n"
                + "import java.lang.reflect.Field;\n"
                + "public class PreEpochSetterTarget {\n"
                + "    @FunctionalInterface interface FindFn {\n"
                + "        MethodHandle apply(MethodHandles.Lookup l, Class<?> c, String n, Class<?> t) throws Throwable;\n"
                + "    }\n"
                + "    @FunctionalInterface interface UnreflectFn {\n"
                + "        MethodHandle apply(MethodHandles.Lookup l, Field f) throws Throwable;\n"
                + "    }\n"
                + "    public static int x = 10;\n"
                + "    public static int y = 20;\n"
                + "    public int inst = 30;\n"
                + "    public static MethodHandle makeFindStaticSetter() throws Throwable {\n"
                + "        return MethodHandles.lookup().findStaticSetter(PreEpochSetterTarget.class, \"x\", int.class);\n"
                + "    }\n"
                + "    public static MethodHandle makeFindStaticSetterMethodRef() throws Throwable {\n"
                + "        FindFn fn = MethodHandles.Lookup::findStaticSetter;\n"
                + "        return fn.apply(MethodHandles.lookup(), PreEpochSetterTarget.class, \"x\", int.class);\n"
                + "    }\n"
                + "    public static MethodHandle makeFindStaticSetterReflective() throws Throwable {\n"
                + "        MethodHandles.Lookup l = MethodHandles.lookup();\n"
                + "        MethodHandle mh = l.findVirtual(MethodHandles.Lookup.class, \"findStaticSetter\",\n"
                + "                MethodType.methodType(MethodHandle.class, Class.class, String.class, Class.class));\n"
                + "        return (MethodHandle) mh.invokeExact(l, PreEpochSetterTarget.class, \"x\", int.class);\n"
                + "    }\n"
                + "    public static MethodHandle makeUnreflectStaticSetter() throws Throwable {\n"
                + "        return MethodHandles.lookup().unreflectSetter(PreEpochSetterTarget.class.getDeclaredField(\"y\"));\n"
                + "    }\n"
                + "    public static MethodHandle makeUnreflectStaticSetterMethodRef() throws Throwable {\n"
                + "        UnreflectFn fn = MethodHandles.Lookup::unreflectSetter;\n"
                + "        return fn.apply(MethodHandles.lookup(), PreEpochSetterTarget.class.getDeclaredField(\"y\"));\n"
                + "    }\n"
                + "    public static MethodHandle makeUnreflectStaticSetterReflective() throws Throwable {\n"
                + "        MethodHandles.Lookup l = MethodHandles.lookup();\n"
                + "        MethodHandle mh = l.findVirtual(MethodHandles.Lookup.class, \"unreflectSetter\",\n"
                + "                MethodType.methodType(MethodHandle.class, Field.class));\n"
                + "        return (MethodHandle) mh.invokeExact(l, PreEpochSetterTarget.class.getDeclaredField(\"y\"));\n"
                + "    }\n"
                + "    public static MethodHandle makeUnreflectInstanceSetter() throws Throwable {\n"
                + "        return MethodHandles.lookup().unreflectSetter(PreEpochSetterTarget.class.getDeclaredField(\"inst\"));\n"
                + "    }\n"
                + "}\n";
        String warmMainSrc = ""
                + "package wavep;\n"
                + "import java.lang.invoke.MethodHandle;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "public class WarmPreEpochSetterMain {\n"
                + "    public static int x = 10;\n"
                + "    public static int y = 20;\n"
                + "    private static final MethodHandle SET_X;\n"
                + "    private static final MethodHandle SET_Y;\n"
                + "    static {\n"
                + "        try {\n"
                + "            MethodHandles.Lookup l = MethodHandles.lookup();\n"
                + "            SET_X = l.findStaticSetter(WarmPreEpochSetterMain.class, \"x\", int.class);\n"
                + "            SET_Y = l.unreflectSetter(WarmPreEpochSetterMain.class.getDeclaredField(\"y\"));\n"
                + "        } catch (Exception e) { throw new AssertionError(e); }\n"
                + "    }\n"
                + "    public static void main(String[] args) throws Throwable {\n"
                + "        if (x != 10 || y != 20) throw new AssertionError(\"Stale statics: x=\" + x + \" y=\" + y);\n"
                + "        SET_X.invokeExact(99);\n"
                + "        SET_Y.invokeExact(88);\n"
                + "        if (x != 99 || y != 88) throw new AssertionError(\"Unwritten statics\");\n"
                + "    }\n"
                + "}\n";
        String clinitSrc = ""
                + "package wavep;\n"
                + "import java.lang.invoke.MethodHandle;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "public class ClinitSetterTarget {\n"
                + "    public static int x = 10;\n"
                + "    public static int y = 20;\n"
                + "    public static final MethodHandle CLINIT_FIND;\n"
                + "    public static final MethodHandle CLINIT_UNREFLECT;\n"
                + "    static {\n"
                + "        try {\n"
                + "            MethodHandles.Lookup l = MethodHandles.lookup();\n"
                + "            CLINIT_FIND = l.findStaticSetter(ClinitSetterTarget.class, \"x\", int.class);\n"
                + "            CLINIT_UNREFLECT = l.unreflectSetter(ClinitSetterTarget.class.getDeclaredField(\"y\"));\n"
                + "        } catch (Exception e) { throw new AssertionError(e); }\n"
                + "    }\n"
                + "}\n";
        Map<String, String> srcs = new HashMap<>();
        srcs.put("wavep/PreEpochSetterTarget.java", targetSrc);
        srcs.put("wavep/ClinitSetterTarget.java", clinitSrc);
        srcs.put("wavep/WarmPreEpochSetterMain.java", warmMainSrc);
        compileSources(classesDir, srcs);

        String[] internals = {
                "wavep/PreEpochSetterTarget",
                "wavep/PreEpochSetterTarget$FindFn",
                "wavep/PreEpochSetterTarget$UnreflectFn"
        };
        ClassLoader loader = loadTransformedClasses(classesDir, internals, "full", true, false);
        Class<?> cls = Class.forName("wavep.PreEpochSetterTarget", true, loader);

        // 0) Instance unreflectSetter stays reusable (checked before sticky static-MethodHandle class init)
        MethodHandle instMh = (MethodHandle) cls.getMethod("makeUnreflectInstanceSetter").invoke(null);
        Object inst = cls.getConstructor().newInstance();
        RewindStaticUndoLog.beginEpoch();
        instMh.invoke(inst, 777);
        assertEquals(777, cls.getField("inst").getInt(inst));
        assertTrue(RewindStaticUndoLog.rollbackEpoch(),
                "Instance unreflectSetter must not retire loader");

        // 1) Pre-epoch findStaticSetter handles (direct, method-ref, reflective findVirtual)
        MethodHandle directFind = (MethodHandle) cls.getMethod("makeFindStaticSetter").invoke(null);
        MethodHandle refFind = (MethodHandle) cls.getMethod("makeFindStaticSetterMethodRef").invoke(null);
        MethodHandle virtFind = (MethodHandle) cls.getMethod("makeFindStaticSetterReflective").invoke(null);
        int idx = 100;
        for (MethodHandle mh : new MethodHandle[]{directFind, refFind, virtFind}) {
            assertEquals(MethodType.methodType(void.class, int.class), mh.type());
            RewindStaticUndoLog.beginEpoch();
            mh.invokeExact(idx);
            assertEquals(idx, cls.getField("x").getInt(null));
            assertFalse(RewindStaticUndoLog.rollbackEpoch(),
                    "Pre-epoch findStaticSetter handle invoked in epoch must retire loader");
            assertTrue(RewindStaticUndoLog.getRetireReason().contains("methodhandle_static_setter"));
            cls.getField("x").setInt(null, 10);
            idx++;
        }

        // 2) Pre-epoch unreflectSetter handles (direct, method-ref, reflective findVirtual)
        MethodHandle directUnreflect = (MethodHandle) cls.getMethod("makeUnreflectStaticSetter").invoke(null);
        MethodHandle refUnreflect = (MethodHandle) cls.getMethod("makeUnreflectStaticSetterMethodRef").invoke(null);
        MethodHandle virtUnreflect = (MethodHandle) cls.getMethod("makeUnreflectStaticSetterReflective").invoke(null);
        for (MethodHandle mh : new MethodHandle[]{directUnreflect, refUnreflect, virtUnreflect}) {
            assertEquals(MethodType.methodType(void.class, int.class), mh.type());
            RewindStaticUndoLog.beginEpoch();
            mh.invokeExact(idx);
            assertEquals(idx, cls.getField("y").getInt(null));
            assertFalse(RewindStaticUndoLog.rollbackEpoch(),
                    "Pre-epoch unreflectSetter static handle invoked in epoch must retire loader");
            assertTrue(RewindStaticUndoLog.getRetireReason().contains("methodhandle_unreflect_static_setter"));
            cls.getField("y").setInt(null, 20);
            idx++;
        }

        // 3) <clinit>-cached handles created while ACTIVE==false retire when invoked inside epoch
        ClassLoader clinitLoader = loadTransformedClasses(
                classesDir, new String[]{"wavep/ClinitSetterTarget"}, "full", true, false);
        Class<?> clinitCls = Class.forName("wavep.ClinitSetterTarget", true, clinitLoader);
        MethodHandle clinitFind = (MethodHandle) clinitCls.getField("CLINIT_FIND").get(null);
        MethodHandle clinitUnreflect = (MethodHandle) clinitCls.getField("CLINIT_UNREFLECT").get(null);
        RewindStaticUndoLog.resetForTest();
        RewindStaticUndoLog.beginEpoch();
        clinitFind.invokeExact(150);
        assertEquals(150, clinitCls.getField("x").getInt(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch(),
                "Clinit findStaticSetter handle invoked in epoch must retire loader");
        assertTrue(RewindStaticUndoLog.getRetireReason().contains("methodhandle_static_setter"));

        RewindStaticUndoLog.resetForTest();
        RewindStaticUndoLog.beginEpoch();
        clinitUnreflect.invokeExact(160);
        assertEquals(160, clinitCls.getField("y").getInt(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch(),
                "Clinit unreflectSetter handle invoked in epoch must retire loader");
        assertTrue(RewindStaticUndoLog.getRetireReason().contains("methodhandle_unreflect_static_setter"));

        // 4) End-to-end warm server: pre-epoch <clinit> static setters retire each epoch so subsequent runs stay clean
        Path stderrLog = dir.resolve("pjvm02-stderr.log");
        Process proc = startWarmServer(dir, classesDir, true, stderrLog, 5_000L);
        try (BufferedWriter stdin = new BufferedWriter(new OutputStreamWriter(proc.getOutputStream(), StandardCharsets.UTF_8));
             BufferedReader stdout = new BufferedReader(new InputStreamReader(proc.getInputStream(), StandardCharsets.UTF_8))) {
            stdin.write("{\"op\":\"ping\",\"requestId\":\"pjvm02-ping\"}\n");
            stdin.flush();
            assertNotNull(stdout.readLine());

            for (int epoch = 1; epoch <= 3; epoch++) {
                Path runDir = dir.resolve("pjvm02-warm-" + epoch);
                Files.createDirectories(runDir);
                String reqId = "warm-pjvm02-" + epoch;
                stdin.write(buildRunRequest(reqId, reqId, runDir, epoch,
                        "wavep.WarmPreEpochSetterMain", "main", null) + "\n");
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
        assertTrue(stderrText.contains("shared loader retired: methodhandle_static_setter:wavep/WarmPreEpochSetterMain.x"),
                "Expected retirement notice in stderr:\n" + stderrText);
    }

    // -------------------------------------------------------------------------
    // 3. P-JVM-03: Bootstrap H_PUTSTATIC checks run BEFORE instruction execution
    // -------------------------------------------------------------------------

    @Test
    void throwingIndyAndCondyBootstrapsWithPutStaticRetireBeforeExecution(@TempDir Path dir) throws Throwable {
        String targetInternal = "wavep/ThrowingBootstrapTarget";
        byte[] raw = buildThrowingBootstrapTargetBytes(targetInternal);

        Map<String, byte[]> rawMap = Collections.singletonMap(targetInternal + ".class", raw);
        Map<String, byte[]> transMap = new HashMap<>();
        MapResourceClassLoader loader = new MapResourceClassLoader(
                WavePJvmFixesTest.class.getClassLoader(), rawMap, transMap);
        transMap.put(targetInternal, transformWithLoader(loader, targetInternal, raw, "full", true, false));

        Class<?> cls = Class.forName(targetInternal.replace('/', '.'), true, loader);

        // 1) ConstantDynamic BSM mutates static x via H_PUTSTATIC then throws -> must retire before throwing
        RewindStaticUndoLog.beginEpoch();
        assertTrue((Boolean) cls.getMethod("callThrowingCondy").invoke(null));
        assertEquals(777, cls.getField("x").getInt(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch(),
                "Throwing ConstantDynamic BSM with H_PUTSTATIC arg must retire loader BEFORE executing");
        assertTrue(RewindStaticUndoLog.getRetireReason().contains("methodhandle_static_setter"));
        cls.getField("x").setInt(null, 10);

        // 2) INVOKEDYNAMIC BSM mutates static x via H_PUTSTATIC then throws -> must retire before throwing
        RewindStaticUndoLog.beginEpoch();
        assertTrue((Boolean) cls.getMethod("callThrowingIndy").invoke(null));
        assertEquals(888, cls.getField("x").getInt(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch(),
                "Throwing INVOKEDYNAMIC BSM with H_PUTSTATIC arg must retire loader BEFORE executing");
        assertTrue(RewindStaticUndoLog.getRetireReason().contains("methodhandle_static_setter"));
        cls.getField("x").setInt(null, 10);

        // 3) INVOKEDYNAMIC with nested ConstantDynamic containing H_PUTSTATIC -> must retire before throwing
        RewindStaticUndoLog.beginEpoch();
        assertTrue((Boolean) cls.getMethod("callThrowingIndyNestedCondy").invoke(null));
        assertEquals(999, cls.getField("x").getInt(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch(),
                "Throwing INVOKEDYNAMIC with nested ConstantDynamic H_PUTSTATIC arg must retire BEFORE executing");
        assertTrue(RewindStaticUndoLog.getRetireReason().contains("methodhandle_static_setter"));
        cls.getField("x").setInt(null, 10);

        // 4) Warm server end-to-end: throwing bootstrap mutating static x isolates across runs
        Path classesDir = dir.resolve("classes-pjvm03-warm");
        Path mainClassFile = classesDir.resolve(targetInternal + ".class");
        Files.createDirectories(mainClassFile.getParent());
        Files.write(mainClassFile, raw);

        Path stderrLog = dir.resolve("pjvm03-stderr.log");
        Process proc = startWarmServer(dir, classesDir, true, stderrLog, 5_000L);
        try (BufferedWriter stdin = new BufferedWriter(new OutputStreamWriter(proc.getOutputStream(), StandardCharsets.UTF_8));
             BufferedReader stdout = new BufferedReader(new InputStreamReader(proc.getInputStream(), StandardCharsets.UTF_8))) {
            stdin.write("{\"op\":\"ping\",\"requestId\":\"pjvm03-ping\"}\n");
            stdin.flush();
            assertNotNull(stdout.readLine());

            for (int epoch = 1; epoch <= 3; epoch++) {
                Path runDir = dir.resolve("pjvm03-warm-" + epoch);
                Files.createDirectories(runDir);
                String reqId = "warm-pjvm03-" + epoch;
                stdin.write(buildRunRequest(reqId, reqId, runDir, epoch,
                        targetInternal.replace('/', '.'), "main", null) + "\n");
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
        assertTrue(stderrText.contains("shared loader retired: methodhandle_static_setter:" + targetInternal + ".x"),
                "Expected retirement notice in stderr:\n" + stderrText);
    }

    private static byte[] buildThrowingBootstrapTargetBytes(String internal) {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES | ClassWriter.COMPUTE_MAXS);
        cw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, internal, null, "java/lang/Object", null);
        cw.visitField(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "x", "I", null, 10).visitEnd();

        Handle putX = new Handle(Opcodes.H_PUTSTATIC, internal, "x", "I", false);

        // bsmCondyThrow(Lookup, String, Class, MethodHandle) -> int
        MethodVisitor bsmCondy = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "bsmCondyThrow",
                "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/Class;Ljava/lang/invoke/MethodHandle;)I",
                null, new String[]{"java/lang/Throwable"});
        bsmCondy.visitCode();
        bsmCondy.visitVarInsn(Opcodes.ALOAD, 3);
        bsmCondy.visitIntInsn(Opcodes.SIPUSH, 777);
        bsmCondy.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/invoke/MethodHandle", "invokeExact", "(I)V", false);
        bsmCondy.visitTypeInsn(Opcodes.NEW, "java/lang/RuntimeException");
        bsmCondy.visitInsn(Opcodes.DUP);
        bsmCondy.visitLdcInsn("boom-condy");
        bsmCondy.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/RuntimeException", "<init>", "(Ljava/lang/String;)V", false);
        bsmCondy.visitInsn(Opcodes.ATHROW);
        bsmCondy.visitMaxs(0, 0);
        bsmCondy.visitEnd();

        // bsmIndyThrow(Lookup, String, MethodType, MethodHandle) -> CallSite
        MethodVisitor bsmIndy = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "bsmIndyThrow",
                "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/invoke/MethodType;Ljava/lang/invoke/MethodHandle;)Ljava/lang/invoke/CallSite;",
                null, new String[]{"java/lang/Throwable"});
        bsmIndy.visitCode();
        bsmIndy.visitVarInsn(Opcodes.ALOAD, 3);
        bsmIndy.visitIntInsn(Opcodes.SIPUSH, 888);
        bsmIndy.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/invoke/MethodHandle", "invokeExact", "(I)V", false);
        bsmIndy.visitTypeInsn(Opcodes.NEW, "java/lang/RuntimeException");
        bsmIndy.visitInsn(Opcodes.DUP);
        bsmIndy.visitLdcInsn("boom-indy");
        bsmIndy.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/RuntimeException", "<init>", "(Ljava/lang/String;)V", false);
        bsmIndy.visitInsn(Opcodes.ATHROW);
        bsmIndy.visitMaxs(0, 0);
        bsmIndy.visitEnd();

        // bsmCondyReturnHandle(Lookup, String, Class, MethodHandle) -> MethodHandle
        MethodVisitor bsmCondyRet = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "bsmCondyReturnHandle",
                "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/Class;Ljava/lang/invoke/MethodHandle;)Ljava/lang/invoke/MethodHandle;",
                null, null);
        bsmCondyRet.visitCode();
        bsmCondyRet.visitVarInsn(Opcodes.ALOAD, 3);
        bsmCondyRet.visitInsn(Opcodes.ARETURN);
        bsmCondyRet.visitMaxs(0, 0);
        bsmCondyRet.visitEnd();

        // bsmIndyNestedThrow(Lookup, String, MethodType, MethodHandle) -> CallSite
        MethodVisitor bsmNested = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "bsmIndyNestedThrow",
                "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/invoke/MethodType;Ljava/lang/invoke/MethodHandle;)Ljava/lang/invoke/CallSite;",
                null, new String[]{"java/lang/Throwable"});
        bsmNested.visitCode();
        bsmNested.visitVarInsn(Opcodes.ALOAD, 3);
        bsmNested.visitIntInsn(Opcodes.SIPUSH, 999);
        bsmNested.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/invoke/MethodHandle", "invokeExact", "(I)V", false);
        bsmNested.visitTypeInsn(Opcodes.NEW, "java/lang/RuntimeException");
        bsmNested.visitInsn(Opcodes.DUP);
        bsmNested.visitLdcInsn("boom-nested");
        bsmNested.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/RuntimeException", "<init>", "(Ljava/lang/String;)V", false);
        bsmNested.visitInsn(Opcodes.ATHROW);
        bsmNested.visitMaxs(0, 0);
        bsmNested.visitEnd();

        Handle bsmCondyH = new Handle(
                Opcodes.H_INVOKESTATIC, internal, "bsmCondyThrow",
                "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/Class;Ljava/lang/invoke/MethodHandle;)I",
                false);
        ConstantDynamic throwingCondy = new ConstantDynamic("mutateThrow", "I", bsmCondyH, putX);

        MethodVisitor mv1 = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "callThrowingCondy", "()Z", null, null);
        emitCatchBootstrapError(mv1, () -> {
            mv1.visitLdcInsn(throwingCondy);
            mv1.visitInsn(Opcodes.POP);
        });

        Handle bsmIndyH = new Handle(
                Opcodes.H_INVOKESTATIC, internal, "bsmIndyThrow",
                "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/invoke/MethodType;Ljava/lang/invoke/MethodHandle;)Ljava/lang/invoke/CallSite;",
                false);
        MethodVisitor mv2 = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "callThrowingIndy", "()Z", null, null);
        emitCatchBootstrapError(mv2, () -> mv2.visitInvokeDynamicInsn("run", "()V", bsmIndyH, putX));

        Handle bsmCondyRetH = new Handle(
                Opcodes.H_INVOKESTATIC, internal, "bsmCondyReturnHandle",
                "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/Class;Ljava/lang/invoke/MethodHandle;)Ljava/lang/invoke/MethodHandle;",
                false);
        ConstantDynamic nestedCondy = new ConstantDynamic(
                "nestedHandle", "Ljava/lang/invoke/MethodHandle;", bsmCondyRetH, putX);
        Handle bsmNestedH = new Handle(
                Opcodes.H_INVOKESTATIC, internal, "bsmIndyNestedThrow",
                "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/invoke/MethodType;Ljava/lang/invoke/MethodHandle;)Ljava/lang/invoke/CallSite;",
                false);
        MethodVisitor mv3 = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "callThrowingIndyNestedCondy", "()Z", null, null);
        emitCatchBootstrapError(mv3, () -> mv3.visitInvokeDynamicInsn("runNested", "()V", bsmNestedH, nestedCondy));

        // main(String[]) for warm server test
        MethodVisitor main = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "main", "([Ljava/lang/String;)V", null, null);
        main.visitCode();
        main.visitFieldInsn(Opcodes.GETSTATIC, internal, "x", "I");
        main.visitIntInsn(Opcodes.BIPUSH, 10);
        Label okStart = new Label();
        main.visitJumpInsn(Opcodes.IF_ICMPEQ, okStart);
        main.visitTypeInsn(Opcodes.NEW, "java/lang/AssertionError");
        main.visitInsn(Opcodes.DUP);
        main.visitLdcInsn("Stale x at epoch start");
        main.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/AssertionError", "<init>", "(Ljava/lang/Object;)V", false);
        main.visitInsn(Opcodes.ATHROW);
        main.visitLabel(okStart);
        main.visitMethodInsn(Opcodes.INVOKESTATIC, internal, "callThrowingIndy", "()Z", false);
        main.visitInsn(Opcodes.POP);
        main.visitFieldInsn(Opcodes.GETSTATIC, internal, "x", "I");
        main.visitIntInsn(Opcodes.SIPUSH, 888);
        Label okEnd = new Label();
        main.visitJumpInsn(Opcodes.IF_ICMPEQ, okEnd);
        main.visitTypeInsn(Opcodes.NEW, "java/lang/AssertionError");
        main.visitInsn(Opcodes.DUP);
        main.visitLdcInsn("Bootstrap did not mutate x");
        main.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/AssertionError", "<init>", "(Ljava/lang/Object;)V", false);
        main.visitInsn(Opcodes.ATHROW);
        main.visitLabel(okEnd);
        main.visitInsn(Opcodes.RETURN);
        main.visitMaxs(0, 0);
        main.visitEnd();

        cw.visitEnd();
        return cw.toByteArray();
    }

    private static void emitCatchBootstrapError(MethodVisitor mv, Runnable body) {
        mv.visitCode();
        Label tryStart = new Label();
        Label tryEnd = new Label();
        Label catchErr = new Label();
        mv.visitTryCatchBlock(tryStart, tryEnd, catchErr, "java/lang/BootstrapMethodError");
        mv.visitLabel(tryStart);
        body.run();
        mv.visitLabel(tryEnd);
        mv.visitInsn(Opcodes.ICONST_0);
        mv.visitInsn(Opcodes.IRETURN);
        mv.visitLabel(catchErr);
        mv.visitInsn(Opcodes.POP);
        mv.visitInsn(Opcodes.ICONST_1);
        mv.visitInsn(Opcodes.IRETURN);
        mv.visitMaxs(0, 0);
        mv.visitEnd();
    }

    // -------------------------------------------------------------------------
    // 4. P-JVM-04: View VarHandles & unsupported-coordinate race isolation
    // -------------------------------------------------------------------------

    @Test
    void viewVarHandlesKeyByStorageAndByteOffsetAndRejectUnsupportedCoordinates(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-pjvm04");
        String uninstrumentedSrc = ""
                + "package wavep;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.VarHandle;\n"
                + "import java.nio.ByteOrder;\n"
                + "public class UninstrumentedViewFactory {\n"
                + "    public static VarHandle makeByteArrayView() {\n"
                + "        return MethodHandles.byteArrayViewVarHandle(int[].class, ByteOrder.BIG_ENDIAN);\n"
                + "    }\n"
                + "    public static VarHandle makeArrayHandle() {\n"
                + "        return MethodHandles.arrayElementVarHandle(int[].class);\n"
                + "    }\n"
                + "}\n";
        String src = ""
                + "package wavep;\n"
                + "import java.lang.invoke.MethodHandle;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.MethodType;\n"
                + "import java.lang.invoke.VarHandle;\n"
                + "import java.nio.ByteBuffer;\n"
                + "import java.nio.ByteOrder;\n"
                + "import java.util.concurrent.atomic.AtomicInteger;\n"
                + "import java.util.function.BiFunction;\n"
                + "public class ViewVarHandleTarget {\n"
                + "    private static final VarHandle BA_BE = MethodHandles.byteArrayViewVarHandle(int[].class, ByteOrder.BIG_ENDIAN);\n"
                + "    private static final VarHandle BA_LE = MethodHandles.byteArrayViewVarHandle(int[].class, ByteOrder.LITTLE_ENDIAN);\n"
                + "    private static final VarHandle BB_BE = MethodHandles.byteBufferViewVarHandle(int[].class, ByteOrder.BIG_ENDIAN);\n"
                + "    private static final VarHandle BB_REF;\n"
                + "    private static final VarHandle BB_LOOKUP;\n"
                + "    private static final VarHandle UNREG_BA = UninstrumentedViewFactory.makeByteArrayView();\n"
                + "    private static final VarHandle UNREG_ARR = UninstrumentedViewFactory.makeArrayHandle();\n"
                + "    static {\n"
                + "        try {\n"
                + "            BiFunction<Class<?>, ByteOrder, VarHandle> ref = MethodHandles::byteBufferViewVarHandle;\n"
                + "            BB_REF = ref.apply(int[].class, ByteOrder.BIG_ENDIAN);\n"
                + "            MethodHandle findMh = MethodHandles.lookup().findStatic(MethodHandles.class, \"byteBufferViewVarHandle\",\n"
                + "                    MethodType.methodType(VarHandle.class, Class.class, ByteOrder.class));\n"
                + "            BB_LOOKUP = (VarHandle) findMh.invokeExact(int[].class, ByteOrder.BIG_ENDIAN);\n"
                + "        } catch (Throwable t) { throw new AssertionError(t); }\n"
                + "    }\n"
                + "    public int plainData = 0;\n"
                + "\n"
                + "    public int byteArrayOffsetIsolation(int writeOff, int readOff, boolean diffOrder) throws InterruptedException {\n"
                + "        final byte[] arr = new byte[16];\n"
                + "        final AtomicInteger gate = new AtomicInteger(0);\n"
                + "        final int[] out = new int[1];\n"
                + "        VarHandle readerVh = diffOrder ? BA_LE : BA_BE;\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            plainData = 101;\n"
                + "            BA_BE.setVolatile(arr, writeOff, 1);\n"
                + "            gate.setOpaque(1);\n"
                + "        });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            while (gate.getOpaque() == 0) Thread.yield();\n"
                + "            int ignored = (int) readerVh.getVolatile(arr, readOff);\n"
                + "            out[0] = plainData;\n"
                + "        });\n"
                + "        t1.start(); t2.start(); t1.join(); t2.join();\n"
                + "        return out[0];\n"
                + "    }\n"
                + "\n"
                + "    public int byteBufferOffsetIsolation(int writeOff, int readOff, int mode) throws InterruptedException {\n"
                + "        final ByteBuffer buf = (mode == 3) ? ByteBuffer.allocateDirect(16) : ByteBuffer.allocate(16);\n"
                + "        final ByteBuffer readerBuf = (mode == 1) ? buf.duplicate()\n"
                + "                : (mode == 2 ? buf.position(4).slice() : buf);\n"
                + "        final AtomicInteger gate = new AtomicInteger(0);\n"
                + "        final int[] out = new int[1];\n"
                + "        VarHandle readerVh = (mode == 1) ? BB_REF : (mode == 2 ? BB_LOOKUP : BB_BE);\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            plainData = 202;\n"
                + "            BB_BE.setVolatile(buf, writeOff, 1);\n"
                + "            gate.setOpaque(1);\n"
                + "        });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            while (gate.getOpaque() == 0) Thread.yield();\n"
                + "            int ignored = (int) readerVh.getVolatile(readerBuf, readOff);\n"
                + "            out[0] = plainData;\n"
                + "        });\n"
                + "        t1.start(); t2.start(); t1.join(); t2.join();\n"
                + "        return out[0];\n"
                + "    }\n"
                + "\n"
                + "    public int crossByteArrayAndWrappedBufferSync() throws InterruptedException {\n"
                + "        final byte[] backing = new byte[16];\n"
                + "        final ByteBuffer sliced = ByteBuffer.wrap(backing).position(8).slice();\n"
                + "        final AtomicInteger gate = new AtomicInteger(0);\n"
                + "        final int[] out = new int[1];\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            plainData = 303;\n"
                + "            BA_BE.setRelease(backing, 8, 1);\n"
                + "            gate.setOpaque(1);\n"
                + "        });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            while (gate.getOpaque() == 0) Thread.yield();\n"
                + "            if ((int) BB_BE.getAcquire(sliced, 0) != 1) throw new AssertionError();\n"
                + "            out[0] = plainData;\n"
                + "        });\n"
                + "        t1.start(); t2.start(); t1.join(); t2.join();\n"
                + "        return out[0];\n"
                + "    }\n"
                + "\n"
                + "    public int[] byteBufferStaleReadOffsetIsolation() throws InterruptedException {\n"
                + "        final ByteBuffer buf = ByteBuffer.allocate(16);\n"
                + "        final AtomicInteger gate = new AtomicInteger(0);\n"
                + "        final int[] res = new int[2];\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            BB_BE.set(buf, 0, 11);\n"
                + "            BB_BE.set(buf, 0, 22);\n"
                + "            gate.setOpaque(1);\n"
                + "        });\n"
                + "        t1.start();\n"
                + "        while (gate.getOpaque() == 0) Thread.yield();\n"
                + "        res[0] = (int) BB_BE.get(buf, 0);\n"
                + "        res[1] = (int) BB_BE.get(buf, 4);\n"
                + "        t1.join();\n"
                + "        return res;\n"
                + "    }\n"
                + "\n"
                + "    public int unsupportedCoordsNoFalseHb(int kind) throws InterruptedException {\n"
                + "        final byte[] arr = new byte[16];\n"
                + "        final int[] intArr = new int[4];\n"
                + "        final AtomicInteger gate = new AtomicInteger(0);\n"
                + "        final int[] out = new int[1];\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            plainData = 404;\n"
                + "            if (kind == 0) UNREG_BA.setVolatile(arr, 0, 1);\n"
                + "            else UNREG_ARR.setVolatile(intArr, 0, 1);\n"
                + "            gate.setOpaque(1);\n"
                + "        });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            while (gate.getOpaque() == 0) Thread.yield();\n"
                + "            if (kind == 0) { int x = (int) UNREG_BA.getVolatile(arr, 4); }\n"
                + "            else { int x = (int) UNREG_ARR.getVolatile(intArr, 1); }\n"
                + "            out[0] = plainData;\n"
                + "        });\n"
                + "        t1.start(); t2.start(); t1.join(); t2.join();\n"
                + "        return out[0];\n"
                + "    }\n"
                + "}\n";
        Map<String, String> srcs = new HashMap<>();
        srcs.put("wavep/UninstrumentedViewFactory.java", uninstrumentedSrc);
        srcs.put("wavep/ViewVarHandleTarget.java", src);
        compileSources(classesDir, srcs);

        byte[] rawFactory = Files.readAllBytes(classesDir.resolve("wavep/UninstrumentedViewFactory.class"));
        byte[] rawTarget = Files.readAllBytes(classesDir.resolve("wavep/ViewVarHandleTarget.class"));
        Map<String, byte[]> parentMap = Collections.singletonMap("wavep/UninstrumentedViewFactory", rawFactory);
        MapResourceClassLoader rawLoader = new MapResourceClassLoader(
                WavePJvmFixesTest.class.getClassLoader(),
                Collections.singletonMap("wavep/UninstrumentedViewFactory.class", rawFactory),
                parentMap);
        Map<String, byte[]> transMap = new HashMap<>();
        MapResourceClassLoader loader = new MapResourceClassLoader(
                rawLoader,
                Collections.singletonMap("wavep/ViewVarHandleTarget.class", rawTarget),
                transMap);
        transMap.put("wavep/ViewVarHandleTarget",
                transformWithLoader(loader, "wavep/ViewVarHandleTarget", rawTarget, "full", false, false));
        Class<?> cls = Class.forName("wavep.ViewVarHandleTarget", true, loader);

        // 1) byteArrayViewVarHandle: offset 0 vs offset 4 does NOT synchronize (race reported); offset 0 vs 0 DOES
        {
            RewindInstrumentationCoverage.resetForTest();
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("pjvm04-ba-diff"), 1L);
            cfg.detectRaces = true;
            RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                cls.getMethod("byteArrayOffsetIsolation", int.class, int.class, boolean.class)
                        .invoke(inst, 0, 4, false);
            });
            assertEquals("pass", res.status);
            assertTrue(hasRaceOn(cfg.runDir, "plainData"),
                    "byteArrayViewVarHandle offset 0 and offset 4 must NOT synchronize");
            assertTrue(RewindInstrumentationCoverage.snapshot().isEmpty(),
                    "Registered byteArrayViewVarHandle must not report degraded coverage");
        }
        for (boolean diffOrder : new boolean[]{false, true}) {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("pjvm04-ba-same-" + diffOrder), 1L);
            cfg.detectRaces = true;
            RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                assertEquals(101, cls.getMethod("byteArrayOffsetIsolation", int.class, int.class, boolean.class)
                        .invoke(inst, 0, 0, diffOrder));
            });
            assertEquals("pass", res.status);
            assertFalse(hasRaceOn(cfg.runDir, "plainData"),
                    "byteArrayViewVarHandle at same offset 0 must synchronize (diffOrder=" + diffOrder + ")");
        }

        // 2) byteBufferViewVarHandle:
        //    mode 0 = heap alloc, mode 1 = duplicate + methodref, mode 2 = slice(4) + lookup, mode 3 = direct alloc
        for (int mode : new int[]{0, 1, 2, 3}) {
            int syncWriteOff = (mode == 2) ? 4 : 0;
            int syncReadOff = 0;
            RewindScheduler.SessionConfig syncCfg = baseConfig(dir.resolve("pjvm04-bb-sync-" + mode), 1L);
            syncCfg.detectRaces = true;
            RewindScheduler.SessionResult syncRes = runSessionReturningResult(syncCfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                assertEquals(202, cls.getMethod("byteBufferOffsetIsolation", int.class, int.class, int.class)
                        .invoke(inst, syncWriteOff, syncReadOff, mode));
            });
            assertEquals("pass", syncRes.status);
            assertFalse(hasRaceOn(syncCfg.runDir, "plainData"),
                    "byteBufferViewVarHandle same effective offset must synchronize (mode=" + mode + ")");

            int diffWriteOff = 0;
            int diffReadOff = (mode == 2) ? 0 : 4; // mode 2 reads slice(4) at 0 == backing offset 4 != 0
            RewindScheduler.SessionConfig diffCfg = baseConfig(dir.resolve("pjvm04-bb-diff-" + mode), 1L);
            diffCfg.detectRaces = true;
            RewindScheduler.SessionResult diffRes = runSessionReturningResult(diffCfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                cls.getMethod("byteBufferOffsetIsolation", int.class, int.class, int.class)
                        .invoke(inst, diffWriteOff, diffReadOff, mode);
            });
            assertEquals("pass", diffRes.status);
            assertTrue(hasRaceOn(diffCfg.runDir, "plainData"),
                    "byteBufferViewVarHandle distinct effective offsets must NOT synchronize (mode=" + mode + ")");
        }

        // 3) Cross-handle sync: byteArrayViewVarHandle on backing[8] <-> byteBufferViewVarHandle on slice(8)[0]
        {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("pjvm04-cross-view"), 1L);
            cfg.detectRaces = true;
            RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                assertEquals(303, cls.getMethod("crossByteArrayAndWrappedBufferSync").invoke(inst));
            });
            assertEquals("pass", res.status);
            assertFalse(hasRaceOn(cfg.runDir, "plainData"),
                    "byteArrayViewVarHandle and wrapped ByteBuffer slice at same backing offset must synchronize");
        }

        // 4) Stale reads on ByteBuffer view: offset 4 never leaks stale writes from offset 0
        {
            int staleZero = 0;
            for (long seed = 1L; seed <= 20L; seed++) {
                RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("pjvm04-stale-" + seed), seed);
                cfg.staleReads = true;
                int[][] out = new int[1][];
                RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                    Object inst = cls.getConstructor().newInstance();
                    out[0] = (int[]) cls.getMethod("byteBufferStaleReadOffsetIsolation").invoke(inst);
                });
                assertEquals("pass", res.status);
                assertEquals(0, out[0][1], "Offset 4 never written must remain 0 (seed " + seed + ")");
                if (out[0][0] == 0 || out[0][0] == 11) {
                    staleZero++;
                }
                for (CanonicalEvent ev : eventsWithOp(cfg.runDir, "chaos.stale_read")) {
                    assertEquals("view#0", ev.res, "Only offset 0 may produce stale reads");
                }
            }
            assertTrue(staleZero > 0, "Expected stale read on offset 0 across seeds");
        }

        // 5) Uninstrumented / multi-coordinate VarHandles must NOT manufacture cross-offset HB edges
        //    AND must report KIND_DEGRADED during race detection (even with staleReads=false)
        for (int kind : new int[]{0, 1}) {
            RewindInstrumentationCoverage.resetForTest();
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("pjvm04-unsupported-" + kind), 1L);
            cfg.detectRaces = true;
            assertFalse(cfg.staleReads);
            RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                cls.getMethod("unsupportedCoordsNoFalseHb", int.class).invoke(inst, kind);
            });
            assertEquals("pass", res.status);
            assertTrue(hasRaceOn(cfg.runDir, "plainData"),
                    "Unsupported/unregistered coordinates (kind=" + kind + ") must NOT manufacture cross-offset HB edge");
            assertTrue(RewindInstrumentationCoverage.snapshot().stream()
                            .anyMatch(g -> RewindInstrumentationCoverage.KIND_DEGRADED.equals(g.kind)
                                    && g.reason != null && g.reason.contains("varhandle_")),
                    "Unsupported/unregistered coordinates (kind=" + kind + ") must record KIND_DEGRADED during race detection");
        }

        // 6) Verify 3-coordinate bytecode call site drops >2 coords so registered handles/resolve never alias coord 2+
        ClassWriter cw3 = new ClassWriter(ClassWriter.COMPUTE_FRAMES | ClassWriter.COMPUTE_MAXS);
        cw3.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, "wavep/ThreeCoordSite", null, "java/lang/Object", null);
        MethodVisitor mv3 = cw3.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "write3", "(Ljava/lang/invoke/VarHandle;Ljava/lang/Object;III)V", null, null);
        mv3.visitCode();
        mv3.visitVarInsn(Opcodes.ALOAD, 0);
        mv3.visitVarInsn(Opcodes.ALOAD, 1);
        mv3.visitVarInsn(Opcodes.ILOAD, 2);
        mv3.visitVarInsn(Opcodes.ILOAD, 3);
        mv3.visitVarInsn(Opcodes.ILOAD, 4);
        mv3.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/invoke/VarHandle", "setVolatile",
                "(Ljava/lang/Object;III)V", false);
        mv3.visitInsn(Opcodes.RETURN);
        mv3.visitMaxs(0, 0);
        mv3.visitEnd();
        cw3.visitEnd();
        byte[] trans3 = transformWithLoader(loader, "wavep/ThreeCoordSite", cw3.toByteArray(), "full", false, true);
        ClassNode cn3 = new ClassNode();
        new ClassReader(trans3).accept(cn3, 0);
        MethodNode mn3 = cn3.methods.stream().filter(m -> "write3".equals(m.name)).findFirst().orElseThrow();
        boolean sawRecordWrite = false;
        boolean sawNullCaptureCoords = false;
        for (AbstractInsnNode insn : mn3.instructions) {
            if (insn instanceof MethodInsnNode) {
                MethodInsnNode min = (MethodInsnNode) insn;
                if ("dev/rewind/rt/RewindVarHandles".equals(min.owner) && "captureOld".equals(min.name)) {
                    AbstractInsnNode prev1 = min.getPrevious();
                    AbstractInsnNode prev2 = prev1 != null ? prev1.getPrevious() : null;
                    if (prev1 != null && prev1.getOpcode() == Opcodes.ACONST_NULL
                            && prev2 != null && prev2.getOpcode() == Opcodes.ACONST_NULL) {
                        sawNullCaptureCoords = true;
                    }
                }
                if ("dev/rewind/rt/RewindVarHandles".equals(min.owner) && "varHandleRecordWrite".equals(min.name)) {
                    sawRecordWrite = true;
                }
            }
        }
        assertTrue(sawNullCaptureCoords, "3-coordinate VarHandle call site must pass null c0/c1 instead of partial coords");
        assertTrue(sawRecordWrite);

        // Also test RewindVarHandles.resolve directly for unsupported null/missing byte-offset coordinates
        RewindInstrumentationCoverage.resetForTest();
        RewindScheduler.SessionConfig directCfg = baseConfig(dir.resolve("pjvm04-direct-resolve"), 1L);
        directCfg.detectRaces = true;
        RewindScheduler.SessionResult directRes = runSessionReturningResult(directCfg, sched -> {
            VarHandle registeredView = MethodHandles.byteArrayViewVarHandle(int[].class, ByteOrder.BIG_ENDIAN);
            Method regBa = Class.forName("dev.rewind.rt.RewindVarHandles")
                    .getDeclaredMethod("registerByteArrayViewHandle", Object.class);
            regBa.invoke(null, registeredView);
            Method resolveM = Class.forName("dev.rewind.rt.RewindVarHandles")
                    .getDeclaredMethod("resolve", Object.class, Object.class, Object.class, String.class, int.class);
            resolveM.setAccessible(true);
            Object resolvedBadCoord = resolveM.invoke(null, registeredView, new byte[8], null, "DirectTest.java", 1);
            java.lang.reflect.Field targetF = resolvedBadCoord.getClass().getDeclaredField("target");
            targetF.setAccessible(true);
            assertNull(targetF.get(resolvedBadCoord),
                    "Registered view handle with null byte-offset coordinate must not resolve to a target");
        });
        assertEquals("pass", directRes.status);
        assertTrue(RewindInstrumentationCoverage.snapshot().stream()
                        .anyMatch(g -> RewindInstrumentationCoverage.KIND_DEGRADED.equals(g.kind)),
                "Unsupported coordinates on registered view handle must record KIND_DEGRADED during race detection");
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
                WavePJvmFixesTest.class.getClassLoader(), rawMap, transMap);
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
        Path jarPath = tempDir.resolve("rewind-agent-wavep.jar");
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
