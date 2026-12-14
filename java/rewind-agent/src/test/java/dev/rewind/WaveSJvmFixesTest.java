package dev.rewind;

import dev.rewind.agent.BytecodeCache;
import dev.rewind.agent.ClassSummaryIndex;
import dev.rewind.agent.RewindClassTransformer;
import dev.rewind.rt.EventLog;
import dev.rewind.rt.EventLog.CanonicalEvent;
import dev.rewind.rt.RewindArrayBlockingQueue;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindInstrumentationCoverage;
import dev.rewind.rt.RewindLinkedBlockingQueue;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindStaticUndoLog;
import dev.rewind.rt.RewindThread;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;
import org.objectweb.asm.ClassReader;
import org.objectweb.asm.tree.AbstractInsnNode;
import org.objectweb.asm.tree.ClassNode;
import org.objectweb.asm.tree.MethodInsnNode;
import org.objectweb.asm.tree.MethodNode;

import javax.tools.JavaCompiler;
import javax.tools.JavaFileObject;
import javax.tools.StandardJavaFileManager;
import javax.tools.ToolProvider;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.OutputStreamWriter;
import java.lang.reflect.Method;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.HashMap;
import java.util.Iterator;
import java.util.List;
import java.util.Map;
import java.util.Spliterator;
import java.util.concurrent.BlockingQueue;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicLong;
import java.util.function.Function;
import java.util.function.IntSupplier;
import java.util.function.Supplier;
import java.util.function.ToIntFunction;

import static org.junit.jupiter.api.Assertions.*;

@Timeout(60)
public class WaveSJvmFixesTest {

    private static final String[] PROPS = {
            "rewind.bytecodeCacheDir", "rewind.bytecodeCache", "rewind.jarCacheDir",
            "rewind.granularity", "rewind.staleReads", "rewind.lineSteps", "rewind.staticUndoLog",
            "rewind.classSummaryFile", "rewind.targetBciSet", "rewind.teardownJoinMs"
    };

    private final Map<String, String> savedProps = new HashMap<>();

    private static final class MapClassLoader extends ClassLoader {
        private final Map<String, byte[]> classes;

        MapClassLoader(ClassLoader parent, Map<String, byte[]> classes) {
            super(parent);
            this.classes = classes;
        }

        @Override
        protected Class<?> findClass(String name) throws ClassNotFoundException {
            byte[] bytes = classes.get(name.replace('.', '/'));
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

    private static byte[] transform(
            ClassLoader loader,
            String internalName,
            byte[] raw,
            String granularity,
            boolean staleReads,
            boolean staticUndo
    ) {
        String oldGran = System.setProperty("rewind.granularity", granularity);
        String oldStale = System.setProperty("rewind.staleReads", Boolean.toString(staleReads));
        String oldUndo = System.setProperty("rewind.staticUndoLog", Boolean.toString(staticUndo));
        String oldCache = System.setProperty("rewind.bytecodeCache", "false");
        try {
            byte[] out = new RewindClassTransformer(Collections.emptySet(), "", "")
                    .transform(loader, internalName, null, null, raw);
            return out != null ? out : raw;
        } finally {
            restoreProp("rewind.granularity", oldGran);
            restoreProp("rewind.staleReads", oldStale);
            restoreProp("rewind.staticUndoLog", oldUndo);
            restoreProp("rewind.bytecodeCache", oldCache);
        }
    }

    private static Map<String, byte[]> compileSources(Path outDir, Map<String, String> sources) throws IOException {
        Files.createDirectories(outDir);
        List<Path> files = new ArrayList<>();
        for (Map.Entry<String, String> e : sources.entrySet()) {
            Path p = outDir.resolve(e.getKey());
            Files.createDirectories(p.getParent());
            Files.writeString(p, e.getValue(), StandardCharsets.UTF_8);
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
                    fm, null, List.of("-d", outDir.toString()), null, units).call();
            assertTrue(Boolean.TRUE.equals(ok), "Compilation failed:\n" + errBuf.toString(StandardCharsets.UTF_8));
        }
        Map<String, byte[]> compiled = new HashMap<>();
        try (var stream = Files.walk(outDir)) {
            for (Path p : stream.filter(Files::isRegularFile).toList()) {
                String rel = outDir.relativize(p).toString().replace('\\', '/');
                if (rel.endsWith(".class")) {
                    compiled.put(rel.substring(0, rel.length() - ".class".length()), Files.readAllBytes(p));
                }
            }
        }
        return compiled;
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

    // -------------------------------------------------------------------------
    // 1. S-JVM-01: getOpaque excluded from stale-value substitution (coherence)
    // -------------------------------------------------------------------------

    @Test
    void varHandleGetOpaqueIsCoherentWithoutStaleSubstitutionAndRemainsNonAcquiring(@TempDir Path dir)
            throws Throwable {
        Path classesDir = dir.resolve("classes-sjvm01");
        String src = ""
                + "package waves;\n"
                + "import java.lang.invoke.MethodHandle;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.MethodType;\n"
                + "import java.lang.invoke.VarHandle;\n"
                + "public class OpaqueCoherenceTarget {\n"
                + "    private static final VarHandle INST_VH;\n"
                + "    private static final VarHandle STATIC_VH;\n"
                + "    private static final VarHandle ARR_VH = MethodHandles.arrayElementVarHandle(int[].class);\n"
                + "    private static final MethodHandle MH_GET_OPAQUE;\n"
                + "    private static final MethodHandle INV_GET_OPAQUE;\n"
                + "    static {\n"
                + "        try {\n"
                + "            INST_VH = MethodHandles.lookup().findVarHandle(OpaqueCoherenceTarget.class, \"slot\", int.class);\n"
                + "            STATIC_VH = MethodHandles.lookup().findStaticVarHandle(OpaqueCoherenceTarget.class, \"staticSlot\", int.class);\n"
                + "            MH_GET_OPAQUE = INST_VH.toMethodHandle(VarHandle.AccessMode.GET_OPAQUE);\n"
                + "            INV_GET_OPAQUE = MethodHandles.varHandleInvoker(\n"
                + "                    VarHandle.AccessMode.GET_OPAQUE,\n"
                + "                    MethodType.methodType(int.class, OpaqueCoherenceTarget.class));\n"
                + "        } catch (Exception e) { throw new AssertionError(e); }\n"
                + "    }\n"
                + "    public int slot = 0;\n"
                + "    public static int staticSlot = 0;\n"
                + "    public final int[] arr = new int[1];\n"
                + "    public int plainData = 0;\n"
                + "\n"
                + "    public void writeAll(int v) {\n"
                + "        INST_VH.setOpaque(this, v);\n"
                + "        STATIC_VH.set(v);\n"
                + "        ARR_VH.setRelease(arr, 0, v);\n"
                + "    }\n"
                + "    public int readInstOpaque() { return (int) INST_VH.getOpaque(this); }\n"
                + "    public int readStaticOpaque() { return (int) STATIC_VH.getOpaque(); }\n"
                + "    public int readArrOpaque() { return (int) ARR_VH.getOpaque(arr, 0); }\n"
                + "    public int readMhOpaque() throws Throwable { return (int) MH_GET_OPAQUE.invokeExact(this); }\n"
                + "    public int readInvOpaque() throws Throwable { return (int) INV_GET_OPAQUE.invokeExact(INST_VH, this); }\n"
                + "    public int readInstPlain() { return (int) INST_VH.get(this); }\n"
                + "\n"
                + "    public int opaquePublishPlainReadRace(boolean staleReads) throws InterruptedException {\n"
                + "        Thread t = new Thread(() -> {\n"
                + "            plainData = 77;\n"
                + "            INST_VH.setVolatile(this, 1);\n"
                + "        });\n"
                + "        t.start();\n"
                + "        while ((int) INST_VH.getOpaque(this) == 0) {\n"
                + "            Thread.yield();\n"
                + "        }\n"
                + "        int d = plainData;\n"
                + "        t.join();\n"
                + "        return d;\n"
                + "    }\n"
                + "\n"
                + "    public void opaqueOnlyNoPlainRace() throws InterruptedException {\n"
                + "        Thread t = new Thread(() -> INST_VH.setOpaque(this, 1));\n"
                + "        t.start();\n"
                + "        while ((int) INST_VH.getOpaque(this) == 0) {\n"
                + "            Thread.yield();\n"
                + "        }\n"
                + "        t.join();\n"
                + "    }\n"
                + "}\n";
        Map<String, byte[]> compiled = compileSources(classesDir, Map.of("waves/OpaqueCoherenceTarget.java", src));
        String internalName = "waves/OpaqueCoherenceTarget";
        byte[] transformed = transform(
                getClass().getClassLoader(), internalName, compiled.get(internalName), "full", true, false);
        MapClassLoader cl = new MapClassLoader(
                getClass().getClassLoader(), Collections.singletonMap(internalName, transformed));
        Class<?> cls = cl.loadClass(internalName.replace('/', '.'));

        // A) Consecutive getOpaque reads after 0 -> 1 write never observe 1 then 0, and never log chaos.stale_read
        for (long seed = 1L; seed <= 30L; seed++) {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("sjvm01-coherent-" + seed), seed);
            cfg.staleReads = true;
            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                RewindThread writer = spawn(() -> {
                    cls.getMethod("writeAll", int.class).invoke(inst, 1);
                    RewindHooks.threadSleep(50L, "OpaqueCoherence.java", 1);
                });
                RewindHooks.threadSleep(10L, "OpaqueCoherence.java", 2);
                Method rInst = cls.getMethod("readInstOpaque");
                Method rStatic = cls.getMethod("readStaticOpaque");
                Method rArr = cls.getMethod("readArrOpaque");
                Method rMh = cls.getMethod("readMhOpaque");
                Method rInv = cls.getMethod("readInvOpaque");
                int prevInst = 0;
                int prevStatic = 0;
                int prevArr = 0;
                int prevMh = 0;
                int prevInv = 0;
                for (int i = 0; i < 6; i++) {
                    int vInst = (Integer) rInst.invoke(inst);
                    int vStatic = (Integer) rStatic.invoke(inst);
                    int vArr = (Integer) rArr.invoke(inst);
                    int vMh = (Integer) rMh.invoke(inst);
                    int vInv = (Integer) rInv.invoke(inst);
                    assertFalse(prevInst == 1 && vInst == 0, "Instance getOpaque regressed 1 -> 0");
                    assertFalse(prevStatic == 1 && vStatic == 0, "Static getOpaque regressed 1 -> 0");
                    assertFalse(prevArr == 1 && vArr == 0, "Array getOpaque regressed 1 -> 0");
                    assertFalse(prevMh == 1 && vMh == 0, "toMethodHandle(GET_OPAQUE) regressed 1 -> 0");
                    assertFalse(prevInv == 1 && vInv == 0, "varHandleInvoker(GET_OPAQUE) regressed 1 -> 0");
                    prevInst = vInst;
                    prevStatic = vStatic;
                    prevArr = vArr;
                    prevMh = vMh;
                    prevInv = vInv;
                }
                RewindHooks.threadJoin(writer, "OpaqueCoherence.java", 3);
                // Re-read post-join: guaranteed 1 on every single path
                assertEquals(1, rInst.invoke(inst));
                assertEquals(1, rStatic.invoke(inst));
                assertEquals(1, rArr.invoke(inst));
                assertEquals(1, rMh.invoke(inst));
                assertEquals(1, rInv.invoke(inst));
            });
            assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : "");
            assertTrue(eventsWithOp(cfg.runDir, "chaos.stale_read").isEmpty(),
                    "getOpaque must never log chaos.stale_read (seed " + seed + ")");
        }

        // B) Plain get() on the exact same written field still injects stale reads
        boolean sawPlainStale = false;
        for (long seed = 1L; seed <= 25L && !sawPlainStale; seed++) {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("sjvm01-plain-" + seed), seed);
            cfg.staleReads = true;
            int[] got = new int[1];
            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                RewindThread writer = spawn(() -> {
                    cls.getMethod("writeAll", int.class).invoke(inst, 1);
                    RewindHooks.threadSleep(50L, "OpaqueCoherence.java", 10);
                });
                RewindHooks.threadSleep(20L, "OpaqueCoherence.java", 11);
                got[0] = (Integer) cls.getMethod("readInstPlain").invoke(inst);
                RewindHooks.threadJoin(writer, "OpaqueCoherence.java", 12);
            });
            assertEquals("pass", res.status);
            if (!eventsWithOp(cfg.runDir, "chaos.stale_read").isEmpty() && got[0] == 0) {
                sawPlainStale = true;
            }
        }
        assertTrue(sawPlainStale, "Plain VarHandle.get must still be eligible for stale-read substitution");

        // C) Preserves non-acquiring semantics: getOpaque still does not synchronize plainData, and does not
        //    falsely flag opaque-only accesses as a plain data race.
        for (boolean stale : new boolean[]{false, true}) {
            RewindScheduler.SessionConfig cfgRace = baseConfig(dir.resolve("sjvm01-nonacq-" + stale), 5L);
            cfgRace.detectRaces = true;
            cfgRace.staleReads = stale;
            RewindScheduler.SessionResult resRace = runSession(cfgRace, sched -> {
                Object inst = cls.getConstructor().newInstance();
                cls.getMethod("opaquePublishPlainReadRace", boolean.class).invoke(inst, stale);
            });
            assertEquals("pass", resRace.status, () -> resRace.failure != null ? resRace.failure.message : "");
            assertTrue(hasRaceOn(cfgRace.runDir, "plainData"),
                    "getOpaque must preserve non-acquiring semantics and still detect race on plainData (stale=" + stale + ")");
        }

        RewindScheduler.SessionConfig cfgOpaqueOnly = baseConfig(dir.resolve("sjvm01-opaque-only"), 6L);
        cfgOpaqueOnly.detectRaces = true;
        cfgOpaqueOnly.staleReads = true;
        RewindScheduler.SessionResult resOpaqueOnly = runSession(cfgOpaqueOnly, sched -> {
            Object inst = cls.getConstructor().newInstance();
            cls.getMethod("opaqueOnlyNoPlainRace").invoke(inst);
        });
        assertEquals("pass", resOpaqueOnly.status);
        assertTrue(eventsWithOp(cfgOpaqueOnly.runDir, "diag.data_race").isEmpty(),
                "setOpaque/getOpaque alone must not emit plain diag.data_race");

        // D) Defense-in-depth directly on RewindScheduler.maybeStaleWeakRead("getOpaque", ...)
        Object shared = new Object();
        Object box = new Object();
        for (long seed = 1L; seed <= 12L; seed++) {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("sjvm01-sched-" + seed), seed);
            cfg.staleReads = true;
            cfg.detectRaces = true;
            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                AtomicInteger gate = new AtomicInteger(0);
                RewindThread t1 = spawn(() -> {
                    sched.onFieldAccess(box, "pkg/Box", "plain", true, false, "T:1");
                    sched.recordWeakWrite(shared, "slot#x", "I", 0, 1, "setVolatile", true, "T:2", true, false);
                    gate.setOpaque(1);
                });
                RewindThread t2 = spawn(() -> {
                    while (gate.getOpaque() == 0) {
                        RewindHooks.threadYield("WaveSJvmFixesTest.java", 1);
                    }
                    Object val = sched.maybeStaleWeakRead(
                            shared, "slot#x", "I", 1, "getOpaque", true, "T:3", true, false);
                    assertEquals(1, val);
                    sched.onFieldAccess(box, "pkg/Box", "plain", false, false, "T:4");
                });
                RewindHooks.threadJoin(t1, "WaveSJvmFixesTest.java", 2);
                RewindHooks.threadJoin(t2, "WaveSJvmFixesTest.java", 3);
            });
            assertEquals("pass", res.status);
            assertTrue(eventsWithOp(cfg.runDir, "chaos.stale_read").isEmpty());
            assertTrue(hasRaceOn(cfg.runDir, "pkg.Box#plain"),
                    "Direct maybeStaleWeakRead with getOpaque must neither return stale nor merge volatileHb");
        }
    }

    // -------------------------------------------------------------------------
    // 2. S-JVM-02: AtomicInteger/AtomicLong byteValue()B & shortValue()S HB
    // -------------------------------------------------------------------------

    @Test
    void atomicByteValueAndShortValueEstablishReadOnlyVolatileGetHappensBefore(@TempDir Path dir)
            throws Throwable {
        Path classesDir = dir.resolve("classes-sjvm02");
        String src = ""
                + "package waves;\n"
                + "import java.util.concurrent.atomic.AtomicInteger;\n"
                + "import java.util.concurrent.atomic.AtomicLong;\n"
                + "import java.util.function.Function;\n"
                + "import java.util.function.IntSupplier;\n"
                + "import java.util.function.Supplier;\n"
                + "import java.util.function.ToIntFunction;\n"
                + "public class AtomicByteShortTarget {\n"
                + "    @FunctionalInterface public interface ByteSupplier { byte get(); }\n"
                + "    @FunctionalInterface public interface ShortSupplier { short get(); }\n"
                + "    public static class SubAi extends AtomicInteger {\n"
                + "        public byte byteValue(int ignored) { return (byte) ignored; }\n"
                + "    }\n"
                + "    public static class SubAl extends AtomicLong {}\n"
                + "    public int plainData = 0;\n"
                + "    public void writePlain(int v) { this.plainData = v; }\n"
                + "    public int readPlain() { return this.plainData; }\n"
                + "    public void publishAll() {\n"
                + "        ai.set(300);\n"
                + "        al.set(70_000L);\n"
                + "        subAi.set(123);\n"
                + "        subAl.set(456L);\n"
                + "    }\n"
                + "    public int readVolatileAll() { return ai.get() + (int) al.get(); }\n"
                + "    public final AtomicInteger ai = new AtomicInteger(0);\n"
                + "    public final AtomicLong al = new AtomicLong(0L);\n"
                + "    public final SubAi subAi = new SubAi();\n"
                + "    public final SubAl subAl = new SubAl();\n"
                + "\n"
                + "    public byte directAiByte() { return ai.byteValue(); }\n"
                + "    public short directAiShort() { return ai.shortValue(); }\n"
                + "    public byte directAlByte() { return al.byteValue(); }\n"
                + "    public short directAlShort() { return al.shortValue(); }\n"
                + "    public byte directSubAiByte() { return subAi.byteValue(); }\n"
                + "    public short directSubAlShort() { return subAl.shortValue(); }\n"
                + "    public byte bogusSubAiOverload(int v) { return subAi.byteValue(v); }\n"
                + "\n"
                + "    public final ByteSupplier boundAiByteCustom = ai::byteValue;\n"
                + "    public final ShortSupplier boundAiShortCustom = ai::shortValue;\n"
                + "    public final IntSupplier boundAiByteInt = ai::byteValue;\n"
                + "    public final Supplier<Short> boundAlShortBoxed = al::shortValue;\n"
                + "    public final IntSupplier boundAlByteInt = al::byteValue;\n"
                + "    public final ToIntFunction<AtomicInteger> unboundAiByte = AtomicInteger::byteValue;\n"
                + "    public final Function<AtomicInteger, Short> unboundAiShortBoxed = AtomicInteger::shortValue;\n"
                + "    public final ToIntFunction<AtomicLong> unboundAlByte = AtomicLong::byteValue;\n"
                + "    public final ToIntFunction<AtomicLong> unboundAlShort = AtomicLong::shortValue;\n"
                + "    public final ByteSupplier boundSubAiByte = subAi::byteValue;\n"
                + "    public final ToIntFunction<SubAl> unboundSubAlShort = SubAl::shortValue;\n"
                + "}\n";
        Map<String, byte[]> compiled = compileSources(classesDir, Map.of(
                "waves/AtomicByteShortTarget.java", src));
        ClassLoader rawParent = new MapClassLoader(getClass().getClassLoader(), compiled);
        Map<String, byte[]> transformedMap = new HashMap<>();
        for (String internalName : compiled.keySet()) {
            transformedMap.put(internalName, transform(
                    rawParent, internalName, compiled.get(internalName), "field", false, false));
        }

        byte[] targetBytes = transformedMap.get("waves/AtomicByteShortTarget");
        ClassNode cn = new ClassNode();
        new ClassReader(targetBytes).accept(cn, 0);
        for (String mName : List.of(
                "directAiByte", "directAiShort", "directAlByte", "directAlShort",
                "directSubAiByte", "directSubAlShort")) {
            MethodNode mn = findMethod(cn, mName);
            assertNotNull(mn, "Missing method " + mName);
            assertEquals(1, countMethodCalls(mn, "dev/rewind/rt/RewindHooks", "onAtomicAccess"), mName);
            assertEquals(1, countMethodCalls(mn, "dev/rewind/rt/RewindHooks", "onAtomicAfter"), mName);
        }
        MethodNode bogusOverload = findMethod(cn, "bogusSubAiOverload");
        assertNotNull(bogusOverload);
        assertEquals(0, countMethodCalls(bogusOverload, "dev/rewind/rt/RewindHooks", "onAtomicAfter"),
                "Unrelated overload byteValue(int) must not emit onAtomicAfter");

        int byteShortBridges = 0;
        for (MethodNode mn : cn.methods) {
            if (mn.name.startsWith("$rewind$atomic_byteValue")
                    || mn.name.startsWith("$rewind$atomic_shortValue")) {
                byteShortBridges++;
                assertEquals(1, countMethodCalls(mn, "dev/rewind/rt/RewindHooks", "onAtomicAfter"),
                        "Method ref bridge " + mn.name + " must emit onAtomicAfter");
            }
        }
        assertEquals(11, byteShortBridges, "All 11 byteValue/shortValue method references must generate bridges");

        MapClassLoader cl = new MapClassLoader(getClass().getClassLoader(), transformedMap);
        Class<?> cls = cl.loadClass("waves.AtomicByteShortTarget");
        Method writePlain = cls.getMethod("writePlain", int.class);
        Method readPlain = cls.getMethod("readPlain");
        Method publishAll = cls.getMethod("publishAll");
        Method readVolatileAll = cls.getMethod("readVolatileAll");

        // A) Direct calls synchronize plainData (no data race) and return exact truncated byte/short values
        for (String mode : List.of(
                "directAiByte", "directAiShort", "directAlByte", "directAlShort",
                "directSubAiByte", "directSubAlShort")) {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("sjvm02-" + mode), 11L);
            cfg.detectRaces = true;
            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                Object inst = cls.getConstructor().newInstance();
                Method getter = cls.getMethod(mode);
                RewindThread writer = spawn(() -> {
                    writePlain.invoke(inst, 42);
                    publishAll.invoke(inst);
                });
                RewindHooks.threadSleep(50L, "AtomicByteShort.java", 10);
                Object got = getter.invoke(inst);
                if (mode.endsWith("SubAiByte")) assertEquals((byte) 123, got);
                else if (mode.endsWith("SubAlShort")) assertEquals((short) 456L, got);
                else if (mode.endsWith("AiByte")) assertEquals((byte) 300, got);
                else if (mode.endsWith("AiShort")) assertEquals((short) 300, got);
                else if (mode.endsWith("AlByte")) assertEquals((byte) 70_000L, got);
                else if (mode.endsWith("AlShort")) assertEquals((short) 70_000L, got);
                assertEquals(42, readPlain.invoke(inst));
                RewindHooks.threadJoin(writer, "AtomicByteShort.java", 11);
            });
            assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : "");
            assertTrue(eventsWithOp(cfg.runDir, "diag.data_race").isEmpty(),
                    mode + " must establish volatile-read happens-before");
        }

        // B) Bound and unbound method references synchronize plainData (no data race)
        RewindScheduler.SessionConfig cfgRefs = baseConfig(dir.resolve("sjvm02-refs"), 12L);
        cfgRefs.detectRaces = true;
        RewindScheduler.SessionResult resRefs = runSession(cfgRefs, sched -> {
            Object inst = cls.getConstructor().newInstance();
            AtomicInteger ai = (AtomicInteger) cls.getField("ai").get(inst);
            AtomicLong al = (AtomicLong) cls.getField("al").get(inst);
            AtomicLong subAl = (AtomicLong) cls.getField("subAl").get(inst);
            RewindThread writer = spawn(() -> {
                writePlain.invoke(inst, 99);
                publishAll.invoke(inst);
            });
            RewindHooks.threadSleep(50L, "AtomicByteShort.java", 20);
            assertEquals((byte) 300, ((IntSupplier) cls.getField("boundAiByteInt").get(inst)).getAsInt());
            assertEquals((short) 70_000L, ((Supplier<?>) cls.getField("boundAlShortBoxed").get(inst)).get());
            assertEquals((byte) 70_000L, ((IntSupplier) cls.getField("boundAlByteInt").get(inst)).getAsInt());
            @SuppressWarnings("unchecked")
            ToIntFunction<AtomicInteger> uAiB = (ToIntFunction<AtomicInteger>) cls.getField("unboundAiByte").get(inst);
            assertEquals((byte) 300, uAiB.applyAsInt(ai));
            @SuppressWarnings("unchecked")
            Function<AtomicInteger, Short> uAiS =
                    (Function<AtomicInteger, Short>) cls.getField("unboundAiShortBoxed").get(inst);
            assertEquals((short) 300, uAiS.apply(ai));
            @SuppressWarnings("unchecked")
            ToIntFunction<AtomicLong> uAlB = (ToIntFunction<AtomicLong>) cls.getField("unboundAlByte").get(inst);
            assertEquals((byte) 70_000L, uAlB.applyAsInt(al));
            @SuppressWarnings("unchecked")
            ToIntFunction<AtomicLong> uAlS = (ToIntFunction<AtomicLong>) cls.getField("unboundAlShort").get(inst);
            assertEquals((short) 70_000L, uAlS.applyAsInt(al));
            Class<?> byteSupCls = cl.loadClass("waves.AtomicByteShortTarget$ByteSupplier");
            Class<?> shortSupCls = cl.loadClass("waves.AtomicByteShortTarget$ShortSupplier");
            Method byteSupGet = byteSupCls.getMethod("get");
            Method shortSupGet = shortSupCls.getMethod("get");
            Object customAiB = cls.getField("boundAiByteCustom").get(inst);
            assertEquals((byte) 300, byteSupGet.invoke(customAiB));
            Object customAiS = cls.getField("boundAiShortCustom").get(inst);
            assertEquals((short) 300, shortSupGet.invoke(customAiS));
            Object customSubAiB = cls.getField("boundSubAiByte").get(inst);
            assertEquals((byte) 123, byteSupGet.invoke(customSubAiB));
            @SuppressWarnings("unchecked")
            ToIntFunction<Object> uSubAlS = (ToIntFunction<Object>) cls.getField("unboundSubAlShort").get(inst);
            assertEquals((short) 456L, uSubAlS.applyAsInt(subAl));
            assertEquals(99, readPlain.invoke(inst));
            RewindHooks.threadJoin(writer, "AtomicByteShort.java", 21);
        });
        assertEquals("pass", resRefs.status, () -> resRefs.failure != null ? resRefs.failure.message : "");
        assertTrue(eventsWithOp(cfgRefs.runDir, "diag.data_race").isEmpty(),
                "Bound and unbound byteValue/shortValue method refs must establish volatile-read HB");

        // C) Read-only verification: byteValue()/shortValue() do NOT act as volatile writes/releases
        for (String roOp : List.of("directAiByte", "directAlShort")) {
            RewindScheduler.SessionConfig cfgRo = baseConfig(dir.resolve("sjvm02-readonly-" + roOp), 13L);
            cfgRo.detectRaces = true;
            RewindScheduler.SessionResult resRo = runSession(cfgRo, sched -> {
                Object inst = cls.getConstructor().newInstance();
                Method roGetter = cls.getMethod(roOp);
                RewindThread t1 = spawn(() -> {
                    writePlain.invoke(inst, 7);
                    roGetter.invoke(inst);
                });
                RewindHooks.threadSleep(50L, "AtomicByteShort.java", 30);
                readVolatileAll.invoke(inst);
                readPlain.invoke(inst);
                RewindHooks.threadJoin(t1, "AtomicByteShort.java", 31);
            });
            assertEquals("pass", resRo.status);
            assertTrue(hasRaceOn(cfgRo.runDir, "plainData"),
                    roOp + " is a read-only volatile get and must NOT publish a release edge");
        }
    }

    // -------------------------------------------------------------------------
    // 3. S-JVM-03: RewindArrayBlockingQueue & RewindLinkedBlockingQueue bulk ops
    //    and iterator().remove()
    // -------------------------------------------------------------------------

    private static final class Box {
        int payload;

        Box(int payload) {
            this.payload = payload;
        }

        @Override
        public boolean equals(Object o) {
            return (o instanceof Box) && ((Box) o).payload == payload;
        }

        @Override
        public int hashCode() {
            return payload;
        }

        @Override
        public String toString() {
            return "Box(" + payload + ")";
        }
    }

    @Test
    void blockingQueuesBulkOpsAndIteratorRemoveOperateOnBackingDequeWithHbAndProducerWakeup(@TempDir Path dir)
            throws Throwable {
        runBlockingQueueSuite(dir, "abq", cap -> new RewindArrayBlockingQueue<>(cap));
        runBlockingQueueSuite(dir, "lbq", cap -> new RewindLinkedBlockingQueue<>(cap));
    }

    private void runBlockingQueueSuite(
            Path dir,
            String tag,
            java.util.function.IntFunction<BlockingQueue<Box>> factory
    ) throws Throwable {
        // 1) Null-check parity, forEach, toString, spliterator on actual backing deque
        {
            BlockingQueue<Box> q = factory.apply(4);
            assertThrows(NullPointerException.class, () -> q.forEach(null));
            assertThrows(NullPointerException.class, () -> q.removeIf(null));
            assertThrows(NullPointerException.class, () -> q.removeAll(null));
            assertThrows(NullPointerException.class, () -> q.retainAll(null));

            Box b1 = new Box(1);
            Box b2 = new Box(2);
            Box b3 = new Box(3);
            q.addAll(Arrays.asList(b1, b2, b3));
            assertEquals("[Box(1), Box(2), Box(3)]", q.toString());

            List<Box> seen = new ArrayList<>();
            q.forEach(seen::add);
            assertEquals(Arrays.asList(b1, b2, b3), seen);

            List<Box> splitSeen = new ArrayList<>();
            Spliterator<Box> sp = q.spliterator();
            sp.forEachRemaining(splitSeen::add);
            assertEquals(Arrays.asList(b1, b2, b3), splitSeen);
        }

        // 2) iterator().remove() removes by identity, updates backing deque, drops HB cleanly, and wakes waiting producer
        {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("sjvm03-" + tag + "-itr-remove"), 21L);
            cfg.detectRaces = true;
            AtomicBoolean producerDone = new AtomicBoolean(false);
            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                BlockingQueue<Box> q = factory.apply(2);
                Box firstEq = new Box(10);
                Box secondEq = new Box(10);
                Box replacement = new Box(20);
                RewindThread producer = spawn(() -> {
                    q.put(firstEq);
                    q.put(secondEq);
                    // Queue is full (cap=2): blocks on notFull until iterator().remove() frees a slot.
                    q.put(replacement);
                    producerDone.set(true);
                });
                RewindHooks.threadSleep(50L, "QueueBulk.java", 1);
                assertFalse(producerDone.get(), "Producer must be blocked on full queue");

                Iterator<Box> it = q.iterator();
                assertThrows(IllegalStateException.class, it::remove);
                assertSame(firstEq, it.next());
                assertSame(secondEq, it.next());
                // Must remove secondEq by identity (not firstEq), free 1 slot, and wake producer
                it.remove();
                assertThrows(IllegalStateException.class, it::remove);

                RewindHooks.threadJoin(producer, "QueueBulk.java", 2);
                assertTrue(producerDone.get(), "Producer must wake up after iterator().remove()");
                assertEquals(2, q.size());
                assertSame(firstEq, q.take());
                assertSame(replacement, q.take());
                assertEquals(10, firstEq.payload);
                assertEquals(20, replacement.payload);
            });
            assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : "");
            assertTrue(eventsWithOp(cfg.runDir, "diag.data_race").isEmpty(),
                    tag + ": iterator().remove() and subsequent take() must preserve element HB");
        }

        // 3) removeIf frees multiple slots, wakes ALL waiting producers, and preserves HB for predicate & retained elements
        {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("sjvm03-" + tag + "-removeIf"), 22L);
            cfg.detectRaces = true;
            AtomicInteger producersCompleted = new AtomicInteger(0);
            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                BlockingQueue<Box> q = factory.apply(3);
                Box keep = new Box(99);
                RewindThread initProducer = spawn(() -> {
                    q.put(new Box(1));
                    q.put(keep);
                    q.put(new Box(2));
                });
                RewindHooks.threadJoin(initProducer, "QueueBulk.java", 10);

                // Two producers block because queue is full (cap=3)
                RewindThread p1 = spawn(() -> {
                    q.put(new Box(101));
                    producersCompleted.incrementAndGet();
                });
                RewindThread p2 = spawn(() -> {
                    q.put(new Box(102));
                    producersCompleted.incrementAndGet();
                });
                RewindHooks.threadSleep(50L, "QueueBulk.java", 11);
                assertEquals(0, producersCompleted.get());

                assertFalse(q.removeIf(b -> b.payload == 999));
                assertEquals(3, q.size());
                assertTrue(q.removeIf(b -> b.payload < 10)); // removes Box(1) and Box(2) -> frees 2 slots

                RewindHooks.threadJoin(p1, "QueueBulk.java", 12);
                RewindHooks.threadJoin(p2, "QueueBulk.java", 13);
                assertEquals(2, producersCompleted.get(),
                        "removeIf removing multiple elements must wake all waiting producers");
                assertEquals(3, q.size());
                assertSame(keep, q.take());
                assertEquals(99, keep.payload);
            });
            assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : "");
            assertTrue(eventsWithOp(cfg.runDir, "diag.data_race").isEmpty(),
                    tag + ": removeIf must preserve HB for predicate and retained elements");
        }

        // 4) removeAll & retainAll remove from backing deque, preserve HB, and signal waiting producers
        {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("sjvm03-" + tag + "-removeAll-retainAll"), 23L);
            cfg.detectRaces = true;
            AtomicInteger woken = new AtomicInteger(0);
            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                BlockingQueue<Box> q = factory.apply(3);
                Box b1 = new Box(1);
                Box b2 = new Box(2);
                Box b3 = new Box(3);
                RewindThread init = spawn(() -> {
                    q.put(b1);
                    q.put(b2);
                    q.put(b3);
                });
                RewindHooks.threadJoin(init, "QueueBulk.java", 20);

                // forEach observes elements with HB
                List<Integer> payloads = new ArrayList<>();
                q.forEach(b -> payloads.add(b.payload));
                assertEquals(Arrays.asList(1, 2, 3), payloads);

                RewindThread p1 = spawn(() -> {
                    q.put(new Box(4));
                    woken.incrementAndGet();
                });
                RewindThread p2 = spawn(() -> {
                    q.put(new Box(5));
                    woken.incrementAndGet();
                });
                RewindHooks.threadSleep(50L, "QueueBulk.java", 21);

                assertTrue(q.removeAll(Arrays.asList(new Box(1), new Box(3))));
                RewindHooks.threadJoin(p1, "QueueBulk.java", 22);
                RewindHooks.threadJoin(p2, "QueueBulk.java", 23);
                assertEquals(2, woken.get());
                assertEquals(3, q.size());
                assertFalse(q.contains(b1));
                assertTrue(q.contains(b2));
                assertFalse(q.contains(b3));

                // retainAll keeps only Box(2) and Box(4)
                RewindThread p3 = spawn(() -> {
                    q.put(new Box(6));
                    woken.incrementAndGet();
                });
                RewindHooks.threadSleep(50L, "QueueBulk.java", 24);
                assertTrue(q.retainAll(Arrays.asList(new Box(2), new Box(4))));
                RewindHooks.threadJoin(p3, "QueueBulk.java", 25);
                assertEquals(3, woken.get());

                assertSame(b2, q.take());
                assertEquals(2, b2.payload);
                assertEquals(4, q.take().payload);
                assertEquals(6, q.take().payload);
                assertTrue(q.isEmpty());

                // removeAll(q) clears everything cleanly
                q.put(new Box(7));
                q.put(new Box(8));
                assertTrue(q.removeAll(q));
                assertTrue(q.isEmpty());
                assertEquals(0, q.size());
            });
            assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : "");
            assertTrue(eventsWithOp(cfg.runDir, "diag.data_race").isEmpty(),
                    tag + ": forEach/removeAll/retainAll must preserve per-element HB");
        }

        // 5) Re-inserting an object removed via iterator().remove() drops old HB entry cleanly
        {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("sjvm03-" + tag + "-drop-copy"), 24L);
            cfg.detectRaces = true;
            Object raceObj = new Object();
            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                BlockingQueue<Box> q = factory.apply(2);
                Box shared = new Box(1);
                AtomicInteger stage = new AtomicInteger(0);
                // Spawn t2 & t3 BEFORE main observes t1 via iterator()/join() so neither inherits t1's clock.
                RewindThread t2 = spawn(() -> {
                    while (stage.getOpaque() != 2) {
                        RewindHooks.threadYield("DropCopy.java", 2);
                    }
                    q.put(shared);
                    stage.setOpaque(3);
                });
                RewindThread t3 = spawn(() -> {
                    while (stage.getOpaque() != 3) {
                        RewindHooks.threadYield("DropCopy.java", 3);
                    }
                    assertSame(shared, q.take());
                    sched.onFieldAccess(raceObj, "pkg/RaceBox", "v", false, false, "DropCopy.java:4");
                });
                RewindThread t1 = spawn(() -> {
                    sched.onFieldAccess(raceObj, "pkg/RaceBox", "v", true, false, "DropCopy.java:1");
                    q.put(shared);
                    stage.setOpaque(1);
                });

                while (stage.getOpaque() != 1) {
                    RewindHooks.threadYield("DropCopy.java", 5);
                }
                // Drop t1's copy via iterator().remove()
                Iterator<Box> it = q.iterator();
                assertSame(shared, it.next());
                it.remove();
                assertTrue(q.isEmpty());
                stage.setOpaque(2);

                RewindHooks.threadJoin(t1, "QueueBulk.java", 30);
                RewindHooks.threadJoin(t2, "QueueBulk.java", 31);
                RewindHooks.threadJoin(t3, "QueueBulk.java", 32);
            });
            assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : "");
            assertTrue(hasRaceOn(cfg.runDir, "pkg.RaceBox#v"),
                    tag + ": iterator().remove() must drop old ElementHb entry so re-insertion does not retain t1 clock");
        }
    }

    @Test
    void transformedCallerUsingJdkBlockingQueuesRoutesBulkOpsAndIteratorRemoveToRewindQueues(@TempDir Path dir)
            throws Throwable {
        Path classesDir = dir.resolve("classes-sjvm03-tx");
        String src = ""
                + "package waves;\n"
                + "import java.util.ArrayList;\n"
                + "import java.util.Arrays;\n"
                + "import java.util.Iterator;\n"
                + "import java.util.List;\n"
                + "import java.util.concurrent.ArrayBlockingQueue;\n"
                + "import java.util.concurrent.BlockingQueue;\n"
                + "import java.util.concurrent.LinkedBlockingQueue;\n"
                + "public class JdkBlockingQueueBulkCaller {\n"
                + "    public static String exercise(boolean arrayQueue) throws InterruptedException {\n"
                + "        BlockingQueue<String> q = arrayQueue\n"
                + "                ? new ArrayBlockingQueue<>(2)\n"
                + "                : new LinkedBlockingQueue<>(2);\n"
                + "        q.put(\"a\");\n"
                + "        q.put(\"b\");\n"
                + "        List<String> visited = new ArrayList<>();\n"
                + "        q.forEach(visited::add);\n"
                + "        Thread producer = new Thread(() -> {\n"
                + "            try { q.put(\"c\"); } catch (InterruptedException e) { throw new AssertionError(e); }\n"
                + "        });\n"
                + "        producer.start();\n"
                + "        Thread.sleep(20L);\n"
                + "        Iterator<String> it = q.iterator();\n"
                + "        if (!\"a\".equals(it.next())) throw new AssertionError();\n"
                + "        it.remove();\n"
                + "        producer.join();\n"
                + "        q.removeIf(s -> \"b\".equals(s));\n"
                + "        q.put(\"d\");\n"
                + "        q.removeAll(Arrays.asList(\"c\"));\n"
                + "        q.put(\"e\");\n"
                + "        q.retainAll(Arrays.asList(\"e\"));\n"
                + "        return visited + \"|\" + q.toString() + \"|\" + q.take();\n"
                + "    }\n"
                + "}\n";
        Map<String, byte[]> compiled = compileSources(classesDir, Map.of("waves/JdkBlockingQueueBulkCaller.java", src));
        String internalName = "waves/JdkBlockingQueueBulkCaller";
        byte[] transformed = transform(
                getClass().getClassLoader(), internalName, compiled.get(internalName), "field", false, false);
        MapClassLoader cl = new MapClassLoader(
                getClass().getClassLoader(), Collections.singletonMap(internalName, transformed));
        Class<?> cls = cl.loadClass(internalName.replace('/', '.'));

        for (boolean arrayQueue : new boolean[]{true, false}) {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("sjvm03-tx-" + arrayQueue), 31L);
            cfg.detectRaces = true;
            String[] out = new String[1];
            RewindScheduler.SessionResult res = runSession(cfg, sched ->
                    out[0] = (String) cls.getMethod("exercise", boolean.class).invoke(null, arrayQueue));
            assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : "");
            assertEquals("[a, b]|[e]|e", out[0]);
            assertTrue(eventsWithOp(cfg.runDir, "diag.data_race").isEmpty(),
                    "Transformed BlockingQueue caller must not report spurious races (arrayQueue=" + arrayQueue + ")");
        }
    }
}
