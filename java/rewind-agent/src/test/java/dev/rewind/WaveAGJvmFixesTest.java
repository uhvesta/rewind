package dev.rewind;

import dev.rewind.agent.BytecodeCache;
import dev.rewind.agent.ClassSummaryIndex;
import dev.rewind.agent.RewindClassTransformer;
import dev.rewind.junit.RewindExtension;
import dev.rewind.rt.EventLog;
import dev.rewind.rt.EventLog.CanonicalEvent;
import dev.rewind.rt.EventLog.EventKind;
import dev.rewind.rt.RewindCleaner;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindInstrumentationCoverage;
import dev.rewind.rt.RewindNetworkBoundary;
import dev.rewind.rt.RewindNetworkBoundary.FaultRule;
import dev.rewind.rt.RewindPhaser;
import dev.rewind.rt.RewindReentrantLock;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindScheduler.Mode;
import dev.rewind.rt.RewindScheduler.SessionConfig;
import dev.rewind.rt.RewindScheduler.SessionResult;
import dev.rewind.rt.RewindScheduler.Strategy;
import dev.rewind.rt.RewindSemaphore;
import dev.rewind.rt.RewindStampedLock;
import dev.rewind.rt.RewindStaticUndoLog;
import dev.rewind.rt.RewindThread;
import dev.rewind.rt.ScheduleCodec;
import dev.rewind.rt.SplitMix64;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.RepeatedTest;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.extension.ExtendWith;
import org.junit.jupiter.api.extension.ExtensionContext;
import org.junit.jupiter.api.io.TempDir;
import org.junit.jupiter.params.ParameterizedTest;
import org.junit.jupiter.params.provider.ValueSource;
import org.junit.platform.engine.TestExecutionResult;
import org.junit.platform.engine.discovery.DiscoverySelectors;
import org.junit.platform.launcher.Launcher;
import org.junit.platform.launcher.LauncherDiscoveryRequest;
import org.junit.platform.launcher.TestExecutionListener;
import org.junit.platform.launcher.TestIdentifier;
import org.junit.platform.launcher.core.LauncherDiscoveryRequestBuilder;
import org.junit.platform.launcher.core.LauncherFactory;
import org.junit.platform.launcher.listeners.SummaryGeneratingListener;
import org.junit.platform.launcher.listeners.TestExecutionSummary;

import javax.tools.JavaCompiler;
import javax.tools.JavaFileObject;
import javax.tools.StandardJavaFileManager;
import javax.tools.ToolProvider;
import java.io.ByteArrayInputStream;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStreamWriter;
import java.lang.ref.Cleaner;
import java.lang.ref.Reference;
import java.lang.ref.WeakReference;
import java.lang.reflect.Field;
import java.lang.reflect.Method;
import java.lang.reflect.Proxy;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.time.LocalDate;
import java.time.ZoneOffset;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.HashMap;
import java.util.HashSet;
import java.util.List;
import java.util.Map;
import java.util.Optional;
import java.util.Set;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.ThreadLocalRandom;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;
import java.util.concurrent.locks.LockSupport;
import java.util.function.Consumer;

import static org.junit.jupiter.api.Assertions.*;

@Timeout(90)
public class WaveAGJvmFixesTest {

    private static final String[] PROPS = {
            "rewind.active", "rewind.storeDir", "rewind.seed", "rewind.seeds", "rewind.stepCostNs",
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

    private static RewindThread spawn(String name, ThrowingRunnable body) {
        RewindThread t = new RewindThread(() -> {
            try {
                body.run();
            } catch (RuntimeException | Error e) {
                throw e;
            } catch (Throwable t1) {
                throw new RuntimeException(t1);
            }
        }, name);
        t.start();
        return t;
    }

    @BeforeEach
    void saveState() throws Exception {
        for (String p : PROPS) {
            savedProps.put(p, System.getProperty(p));
            System.clearProperty(p);
        }
        Thread.interrupted();
        resetState();
    }

    @AfterEach
    void restoreState() throws Exception {
        Thread.interrupted();
        setSchedulerTestSeam(null);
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

    private static void setSchedulerTestSeam(Consumer<String> seam) throws Exception {
        Field f = RewindScheduler.class.getDeclaredField("testSeam");
        f.setAccessible(true);
        f.set(null, seam);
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
                WaveAGJvmFixesTest.class.getClassLoader(), rawMap, transMap);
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

    private static SessionConfig baseConfig(Path runDir, long seed) {
        SessionConfig cfg = new SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = seed;
        cfg.maxSteps = 200_000L;
        return cfg;
    }

    private static SessionResult runSession(SessionConfig cfg, SessionBody body) throws Throwable {
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            body.run(sched);
        } catch (Throwable t) {
            err = t;
        }
        return sched.endSession(err);
    }

    private static List<CanonicalEvent> readEvents(Path runDir) throws IOException {
        return EventLog.readAll(runDir.resolve("events.jsonl"));
    }

    private static boolean hasDataRaceOn(List<CanonicalEvent> events, String fieldFragment) {
        for (CanonicalEvent ev : events) {
            if ("diag.data_race".equals(ev.op)
                    && ev.res != null
                    && (ev.res.equals(fieldFragment)
                    || ev.res.endsWith("." + fieldFragment)
                    || ev.res.endsWith("#" + fieldFragment))) {
                return true;
            }
        }
        return false;
    }

    private static String describe(SessionResult res) {
        if (res.failure == null) {
            return res.status;
        }
        StringBuilder sb = new StringBuilder();
        sb.append(res.status).append(": ").append(res.failure.kind).append(" - ").append(res.failure.message);
        if (res.failure.detail != null) {
            sb.append(" (detail=").append(res.failure.detail).append(")");
        }
        return sb.toString();
    }

    // -------------------------------------------------------------------------
    // 1. AG-JVM-01: Effective execution seed across fork/replay prefixes
    // -------------------------------------------------------------------------

    private static final class PrefixSeedObservations {
        LocalDate prefixRead0;
        LocalDate prefixRead1;
        int prefixEphemeralPort;
        boolean prefixMatchedSeed1;
        boolean prefixMatchedSeed5;
        int postEphemeralPort;
        boolean postMatchedSeed1;
        boolean postMatchedSeed5;
        SessionResult result;
    }

    private static PrefixSeedObservations runPrefixSeedWorkload(SessionConfig cfg) throws Throwable {
        PrefixSeedObservations obs = new PrefixSeedObservations();
        obs.result = runSession(cfg, sched -> {
            // Prefix (steps 1..3): effectiveSeed must be parentSchedule.seed (1L) in FORK/REPLAY
            obs.prefixRead0 = sched.currentInstant().atZone(ZoneOffset.UTC).toLocalDate();
            obs.prefixRead1 = sched.currentInstant().atZone(ZoneOffset.UTC).toLocalDate();
            RewindNetworkBoundary nb = RewindNetworkBoundary.current();
            assertNotNull(nb);
            obs.prefixEphemeralPort = nb.candidateBindPorts(0).get(0);
            obs.prefixMatchedSeed1 = nb.evaluateFaultMatch(
                    "http", "svc.test", "/s1", "AG01.java:10") != null;
            obs.prefixMatchedSeed5 = nb.evaluateFaultMatch(
                    "http", "svc.test", "/s5", "AG01.java:11") != null;
            for (int i = 0; i < 5; i++) {
                RewindHooks.onStep("AG01", "AG01.java", 12 + i, "line");
            }
            // Post-boundary (step == 5 > 4): effectiveSeed transitions to config.seed
            obs.postEphemeralPort = nb.candidateBindPorts(0).get(0);
            obs.postMatchedSeed1 = nb.evaluateFaultMatch(
                    "http", "svc.test", "/s1-post", "AG01.java:20") != null;
            obs.postMatchedSeed5 = nb.evaluateFaultMatch(
                    "http", "svc.test", "/s5-post", "AG01.java:21") != null;
        });
        assertEquals("pass", obs.result.status, () -> describe(obs.result));
        return obs;
    }

    @Test
    void forkAndReplayPrefixesUseEffectiveSeedForWallEdgeAndNetworkBoundary(@TempDir Path dir) throws Throwable {
        List<FaultRule> faultSpecs = new ArrayList<>();
        faultSpecs.addAll(RewindNetworkBoundary.parseFaultSpecString("http:svc.test:/s1*@seed=1=status_code:503"));
        faultSpecs.addAll(RewindNetworkBoundary.parseFaultSpecString("http:svc.test:/s5*@seed=5=status_code:503"));

        Path parentDir = dir.resolve("parent");
        SessionConfig parentCfg = baseConfig(parentDir, 1L);
        parentCfg.stepCostNs = 1_000L;
        parentCfg.clockEpochPreset = "midnight";
        parentCfg.portIsolation = true;
        parentCfg.portRangeStart = 32000;
        parentCfg.portRangeEnd = 32500;
        parentCfg.faultSpecs.addAll(faultSpecs);
        PrefixSeedObservations parentObs = runPrefixSeedWorkload(parentCfg);

        assertEquals(LocalDate.of(2026, 6, 15), parentObs.prefixRead0);
        assertEquals(LocalDate.of(2026, 6, 16), parentObs.prefixRead1);
        assertTrue(parentObs.prefixMatchedSeed1);
        assertFalse(parentObs.prefixMatchedSeed5);
        assertTrue(parentObs.postMatchedSeed1);
        assertFalse(parentObs.postMatchedSeed5);

        // FORK with child seed 5L (5 % 5 == 0, so without effectiveSeed the wall edge would be skipped!)
        Path forkDir = dir.resolve("fork");
        SessionConfig forkCfg = baseConfig(forkDir, 5L);
        forkCfg.stepCostNs = 1_000L;
        forkCfg.mode = Mode.FORK;
        forkCfg.forkFromStep = 4L;
        forkCfg.parentSchedulePath = parentDir.resolve("schedule.bin");
        forkCfg.parentEventsPath = parentDir.resolve("events.jsonl");
        forkCfg.clockEpochPreset = "midnight";
        forkCfg.portIsolation = true;
        forkCfg.portRangeStart = 32000;
        forkCfg.portRangeEnd = 32500;
        forkCfg.faultSpecs.addAll(faultSpecs);
        PrefixSeedObservations forkObs = runPrefixSeedWorkload(forkCfg);

        assertEquals(parentObs.prefixRead0, forkObs.prefixRead0, "Fork prefix must match parent before wall edge");
        assertEquals(parentObs.prefixRead1, forkObs.prefixRead1, "Fork prefix must force wall edge using parent seed");
        assertEquals(parentObs.prefixEphemeralPort, forkObs.prefixEphemeralPort,
                "Fork prefix ephemeral port must use parent seed");
        assertTrue(forkObs.prefixMatchedSeed1, "Fork prefix must match @seed=1 fault rule");
        assertFalse(forkObs.prefixMatchedSeed5, "Fork prefix must not match child @seed=5 fault rule before fork step");
        assertFalse(forkObs.postMatchedSeed1, "Post-fork must not match @seed=1 rule");
        assertTrue(forkObs.postMatchedSeed5, "Post-fork must match child @seed=5 rule");

        // REPLAY of forked child with replayReseedAfterStep = 4L must match bit-for-bit
        Path replayDir = dir.resolve("replay");
        SessionConfig replayCfg = baseConfig(replayDir, 5L);
        replayCfg.stepCostNs = 1_000L;
        replayCfg.mode = Mode.REPLAY;
        replayCfg.replayReseedAfterStep = 4L;
        replayCfg.parentSchedulePath = forkDir.resolve("schedule.bin");
        replayCfg.parentEventsPath = forkDir.resolve("events.jsonl");
        replayCfg.clockEpochPreset = "midnight";
        replayCfg.portIsolation = true;
        replayCfg.portRangeStart = 32000;
        replayCfg.portRangeEnd = 32500;
        replayCfg.faultSpecs.addAll(faultSpecs);
        PrefixSeedObservations replayObs = runPrefixSeedWorkload(replayCfg);

        assertEquals(forkObs.prefixRead0, replayObs.prefixRead0);
        assertEquals(forkObs.prefixRead1, replayObs.prefixRead1);
        assertEquals(forkObs.prefixEphemeralPort, replayObs.prefixEphemeralPort);
        assertEquals(forkObs.postEphemeralPort, replayObs.postEphemeralPort);
        assertEquals(forkObs.postMatchedSeed5, replayObs.postMatchedSeed5);
        assertEquals(forkObs.result.eventHash, replayObs.result.eventHash);
    }

    // -------------------------------------------------------------------------
    // 2. AG-JVM-02: ThreadLocalRandom Java 8 scalar overloads & method refs
    // -------------------------------------------------------------------------

    @Test
    void threadLocalRandomJava8ScalarOverloadsAndMethodRefsAreDeterministic(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-ag02");
        String src = ""
                + "package waveag.ag02;\n"
                + "import java.util.ArrayList;\n"
                + "import java.util.List;\n"
                + "import java.util.concurrent.ThreadLocalRandom;\n"
                + "import java.util.function.*;\n"
                + "public class TlrExercise {\n"
                + "    public static List<Object> sampleAll() {\n"
                + "        List<Object> out = new ArrayList<>();\n"
                + "        ThreadLocalRandom tlr = ThreadLocalRandom.current();\n"
                + "        out.add(tlr.nextInt());\n"
                + "        out.add(tlr.nextInt(100));\n"
                + "        out.add(tlr.nextInt(-50, 50));\n"
                + "        out.add(tlr.nextLong());\n"
                + "        out.add(tlr.nextLong(1000L));\n"
                + "        out.add(tlr.nextLong(-1000L, 1000L));\n"
                + "        out.add(tlr.nextDouble());\n"
                + "        out.add(tlr.nextDouble(10.0));\n"
                + "        out.add(tlr.nextDouble(-5.0, 5.0));\n"
                + "        out.add(tlr.nextFloat());\n"
                + "        out.add(tlr.nextGaussian());\n"
                + "        out.add(tlr.nextBoolean());\n"
                + "        Supplier<ThreadLocalRandom> curRef = ThreadLocalRandom::current;\n"
                + "        ThreadLocalRandom tlr2 = curRef.get();\n"
                + "        ToIntFunction<ThreadLocalRandom> uInt = ThreadLocalRandom::nextInt;\n"
                + "        ToLongFunction<ThreadLocalRandom> uLong = ThreadLocalRandom::nextLong;\n"
                + "        ToDoubleFunction<ThreadLocalRandom> uDouble = ThreadLocalRandom::nextDouble;\n"
                + "        ToDoubleFunction<ThreadLocalRandom> uGauss = ThreadLocalRandom::nextGaussian;\n"
                + "        out.add(uInt.applyAsInt(tlr2));\n"
                + "        out.add(uLong.applyAsLong(tlr2));\n"
                + "        out.add(uDouble.applyAsDouble(tlr2));\n"
                + "        out.add(uGauss.applyAsDouble(tlr2));\n"
                + "        IntSupplier bInt0 = tlr2::nextInt;\n"
                + "        IntUnaryOperator bInt1 = tlr2::nextInt;\n"
                + "        IntBinaryOperator bInt2 = tlr2::nextInt;\n"
                + "        LongSupplier bLong0 = tlr2::nextLong;\n"
                + "        LongUnaryOperator bLong1 = tlr2::nextLong;\n"
                + "        LongBinaryOperator bLong2 = tlr2::nextLong;\n"
                + "        DoubleSupplier bDbl0 = tlr2::nextDouble;\n"
                + "        DoubleUnaryOperator bDbl1 = tlr2::nextDouble;\n"
                + "        DoubleBinaryOperator bDbl2 = tlr2::nextDouble;\n"
                + "        Supplier<Float> bFlt = tlr2::nextFloat;\n"
                + "        DoubleSupplier bGauss = tlr2::nextGaussian;\n"
                + "        BooleanSupplier bBool = tlr2::nextBoolean;\n"
                + "        out.add(bInt0.getAsInt());\n"
                + "        out.add(bInt1.applyAsInt(97));\n"
                + "        out.add(bInt2.applyAsInt(-20, 20));\n"
                + "        out.add(bLong0.getAsLong());\n"
                + "        out.add(bLong1.applyAsLong(999L));\n"
                + "        out.add(bLong2.applyAsLong(-999L, 999L));\n"
                + "        out.add(bDbl0.getAsDouble());\n"
                + "        out.add(bDbl1.applyAsDouble(7.5));\n"
                + "        out.add(bDbl2.applyAsDouble(-3.5, 3.5));\n"
                + "        out.add(bFlt.get());\n"
                + "        out.add(bGauss.getAsDouble());\n"
                + "        out.add(bBool.getAsBoolean());\n"
                + "        return out;\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Map.of("waveag/ag02/TlrExercise.java", src));
        ClassLoader loader = loadTransformedClasses(
                classesDir, new String[]{"waveag/ag02/TlrExercise"}, "full", false, false);
        Class<?> cls = Class.forName("waveag.ag02.TlrExercise", true, loader);
        Method sampleAll = cls.getMethod("sampleAll");

        @SuppressWarnings("unchecked")
        List<Object>[] runs = new List[3];
        long[] seeds = {777L, 777L, 778L};
        for (int i = 0; i < 3; i++) {
            // Advance real ThreadLocalRandom state between runs to prove instrumentation isolates it.
            ThreadLocalRandom.current().nextLong();
            ThreadLocalRandom.current().nextGaussian();
            final int idx = i;
            SessionResult res = runSession(baseConfig(dir.resolve("ag02-" + i), seeds[i]), sched -> {
                @SuppressWarnings("unchecked")
                List<Object> vals = (List<Object>) sampleAll.invoke(null);
                runs[idx] = vals;
            });
            assertEquals("pass", res.status, () -> describe(res));
        }
        assertEquals(runs[0], runs[1], "All ThreadLocalRandom overloads and method refs must replay identically");
        assertNotEquals(runs[0], runs[2], "Different seeds must produce different outputs");
    }

    // -------------------------------------------------------------------------
    // 3. AG-JVM-03: Interrupt while blocked on monitor does not leak false HB
    // -------------------------------------------------------------------------

    @Test
    void interruptWhileBlockedOnMonitorDoesNotFabricateFalseHappensBefore(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-ag03");
        String src = ""
                + "package waveag.ag03;\n"
                + "public class Box {\n"
                + "    public int data1 = 0;\n"
                + "    public int data2 = 0;\n"
                + "    public void write(int a, int b) { data1 = a; data2 = b; }\n"
                + "    public int read1() { return data1; }\n"
                + "    public int read2() { return data2; }\n"
                + "}\n";
        compileSources(classesDir, Map.of("waveag/ag03/Box.java", src));
        ClassLoader loader = loadTransformedClasses(
                classesDir, new String[]{"waveag/ag03/Box"}, "full", false, true);
        Class<?> boxCls = Class.forName("waveag.ag03.Box", true, loader);

        Path runDir = dir.resolve("ag03");
        SessionConfig cfg = baseConfig(runDir, 17L);
        cfg.detectRaces = true;
        cfg.staleReads = true;
        RewindHooks.STALE_READS_ACTIVE = true;
        try {
            Object box = boxCls.getConstructor().newInstance();
            Object monitor = new Object();
            AtomicBoolean holderEntered = new AtomicBoolean(false);
            AtomicBoolean contenderEntering = new AtomicBoolean(false);
            AtomicBoolean writerInterruptedContender = new AtomicBoolean(false);
            AtomicInteger observedBeforeInterruptCheck = new AtomicInteger(-1);
            AtomicInteger observedAfterInterruptCheck = new AtomicInteger(-1);

            SessionResult res = runSession(cfg, sched -> {
                RewindThread holder = spawn("ag03-holder", () -> {
                    RewindHooks.monitorEnter(monitor, "AG03.java", 1);
                    try {
                        holderEntered.set(true);
                        while (!writerInterruptedContender.get()) {
                            RewindHooks.threadYield("AG03.java", 2);
                        }
                        RewindHooks.threadYield("AG03.java", 3);
                    } finally {
                        RewindHooks.monitorExit(monitor, "AG03.java", 4);
                    }
                });

                RewindThread contender = spawn("ag03-contender", () -> {
                    while (!holderEntered.get()) {
                        RewindHooks.threadYield("AG03.java", 10);
                    }
                    contenderEntering.set(true);
                    RewindHooks.monitorEnter(monitor, "AG03.java", 11);
                    try {
                        // Must NOT have interruptHb merged here because monitor entry does not observe interrupt.
                        observedBeforeInterruptCheck.set((Integer) boxCls.getMethod("read1").invoke(box));
                    } finally {
                        RewindHooks.monitorExit(monitor, "AG03.java", 12);
                    }
                    // Now actually observe the pending interrupt and read data2.
                    assertTrue(RewindHooks.threadInterrupted(), "Pending interrupt must still be observable");
                    observedAfterInterruptCheck.set((Integer) boxCls.getMethod("read2").invoke(box));
                });

                RewindThread writer = spawn("ag03-writer", () -> {
                    while (!contenderEntering.get()) {
                        RewindHooks.threadYield("AG03.java", 20);
                    }
                    // Give contender turns to enter mon.entryWaiters and block.
                    RewindHooks.threadSleep(5L, "AG03.java", 21);
                    boxCls.getMethod("write", int.class, int.class).invoke(box, 111, 222);
                    RewindHooks.threadInterrupt(contender);
                    writerInterruptedContender.set(true);
                });

                RewindHooks.threadJoin(holder, "AG03.java", 30);
                RewindHooks.threadJoin(writer, "AG03.java", 31);
                RewindHooks.threadJoin(contender, "AG03.java", 32);
            });
            assertEquals("pass", res.status, () -> describe(res));
            assertEquals(222, observedAfterInterruptCheck.get());
            List<CanonicalEvent> events = readEvents(runDir);
            assertTrue(hasDataRaceOn(events, "Box#data1"),
                    "Interrupt while blocked on monitor entry must not suppress data race before interrupt observation");
            assertFalse(hasDataRaceOn(events, "Box#data2"),
                    "Observing pending interrupt via Thread.interrupted() must merge interruptHb");
        } finally {
            RewindHooks.STALE_READS_ACTIVE = false;
        }
    }

    // -------------------------------------------------------------------------
    // 4. AG-JVM-04: 3-level Phaser concurrent leaf.register()
    // -------------------------------------------------------------------------

    @Test
    void threeLevelPhaserConcurrentLeafRegisterDoesNotDoubleRegister(@TempDir Path dir) throws Throwable {
        for (long seed = 1L; seed <= 12L; seed++) {
            SessionResult res = runSession(baseConfig(dir.resolve("ag04-" + seed), seed), sched -> {
                RewindPhaser root = new RewindPhaser(1);
                RewindPhaser middle = new RewindPhaser(root, 1);
                RewindPhaser leaf = new RewindPhaser(middle, 0);

                // Arrive middle's direct party -> middle.parties=1, middle.unarrived=0, waiting for root advance.
                assertEquals(0, middle.arrive());
                assertEquals(1, middle.getRegisteredParties());
                assertEquals(0, middle.getUnarrivedParties());

                AtomicInteger entered = new AtomicInteger(0);
                AtomicInteger registered = new AtomicInteger(0);
                RewindThread t1 = spawn("ag04-reg1", () -> {
                    entered.incrementAndGet();
                    leaf.register();
                    registered.incrementAndGet();
                    while (registered.get() < 2) {
                        RewindHooks.threadYield("AG04.java", 10);
                    }
                    leaf.arriveAndAwaitAdvance();
                });
                RewindThread t2 = spawn("ag04-reg2", () -> {
                    entered.incrementAndGet();
                    leaf.register();
                    registered.incrementAndGet();
                    while (registered.get() < 2) {
                        RewindHooks.threadYield("AG04.java", 11);
                    }
                    leaf.arriveAndAwaitAdvance();
                });

                while (entered.get() < 2) {
                    RewindHooks.threadYield("AG04.java", 1);
                }
                // Let t1 and t2 both hit leaf.register() while root is still in phase 0.
                for (int i = 0; i < 6; i++) {
                    RewindHooks.threadYield("AG04.java", 2);
                }

                // Release root phase 0 -> phase 1.
                assertEquals(0, root.arriveAndDeregister());
                // Wait until both concurrent callers have finished registering before advancing phase 1.
                while (registered.get() < 2) {
                    RewindHooks.threadYield("AG04.java", 12);
                }
                // Now middle also needs its phase-1 direct arrival; arriveAndAwaitAdvance returns next phase (2).
                assertEquals(2, middle.arriveAndAwaitAdvance());

                RewindHooks.threadJoin(t1, "AG04.java", 3);
                RewindHooks.threadJoin(t2, "AG04.java", 4);

                assertEquals(2, middle.getRegisteredParties(),
                        "middle must hold 1 direct party + 1 single registration for leaf");
                assertEquals(2, leaf.getRegisteredParties(),
                        "leaf must have both concurrent registrations");
                assertEquals(2, root.rewindGetPhase(),
                        "All 3 levels must advance cleanly to phase 2 without stalling");
            });
            assertEquals("pass", res.status, () -> describe(res));
        }
    }

    // -------------------------------------------------------------------------
    // 5. AG-JVM-05: Late cleaner action isolated from active session RNG/clock/events
    // -------------------------------------------------------------------------

    private static void forceRealGc() throws Exception {
        Method gc = System.class.getMethod("gc");
        for (int i = 0; i < 3; i++) {
            byte[][] garbage = new byte[64][];
            for (int j = 0; j < garbage.length; j++) {
                garbage[j] = new byte[16 * 1024];
            }
            assertEquals(64, garbage.length);
            gc.invoke(null);
        }
    }

    private static void registerEphemeralCleanable(Cleaner cleaner, Runnable action) {
        Object ephemeral = new Object();
        RewindCleaner.register(cleaner, ephemeral, action);
        Reference.reachabilityFence(ephemeral);
    }

    @Test
    void lateCleanerActionIsIsolatedFromNewerSessionRngClockAndEvents(@TempDir Path dir) throws Throwable {
        CountDownLatch s2Started = new CountDownLatch(1);
        CountDownLatch lateRan = new CountDownLatch(1);
        AtomicReference<String> lateThreadName = new AtomicReference<>();

        SessionConfig s1Cfg = baseConfig(dir.resolve("ag05-s1"), 930L);
        s1Cfg.unmanagedBlockMs = 0L;
        s1Cfg.stepCostNs = 1_000L;
        SessionResult s1Res = runSession(s1Cfg, sched -> {
            Cleaner cleaner = RewindCleaner.create();
            registerEphemeralCleanable(cleaner, () -> {
                try {
                    s2Started.await(10L, TimeUnit.SECONDS);
                } catch (InterruptedException e) {
                    Thread.currentThread().interrupt();
                }
                lateThreadName.set(Thread.currentThread().getName());
                // Exercise RNG, virtual clock, observation, and step hooks during active Session 2.
                for (int i = 0; i < 5; i++) {
                    RewindHooks.mathRandom();
                    RewindHooks.tlrNextDouble(ThreadLocalRandom.current());
                    RewindHooks.nanoTime();
                }
                RewindHooks.onObservationPoint("cleanup.late", "LateBody.java", 1);
                RewindHooks.onStep("LateBody", "LateBody.java", 2, "line");
                lateRan.countDown();
            });
            sched.checkStep("CleanerS1.java:10", "line");
        });
        assertEquals("pass", s1Res.status, () -> describe(s1Res));

        String[] hashes = new String[2];
        @SuppressWarnings("unchecked")
        List<Double>[] draws = new List[2];
        long[] vtimes = new long[2];
        for (int variant = 0; variant < 2; variant++) {
            boolean waitForLate = variant == 0;
            Path runDir = dir.resolve(waitForLate ? "ag05-s2-with-late" : "ag05-s2-control");
            SessionConfig s2Cfg = baseConfig(runDir, 940L);
            s2Cfg.unmanagedBlockMs = 0L;
            s2Cfg.stepCostNs = 1_000L;
            List<Double> runDraws = new ArrayList<>();
            SessionResult s2Res = runSession(s2Cfg, sched -> {
                runDraws.add(RewindHooks.mathRandom());
                sched.checkStep("Session2.java:1", "line");
                if (waitForLate) {
                    s2Started.countDown();
                    for (int attempt = 0; attempt < 100 && !lateRan.await(50L, TimeUnit.MILLISECONDS); attempt++) {
                        forceRealGc();
                    }
                    assertEquals(0L, lateRan.getCount(), "Late cleaner action never executed");
                }
                for (int i = 0; i < 10; i++) {
                    runDraws.add(RewindHooks.mathRandom());
                    sched.checkStep("Session2.java:" + (2 + i), "line");
                }
            });
            assertEquals("pass", s2Res.status, () -> describe(s2Res));
            assertEquals(0, s2Res.unmanagedThreadsObserved);
            for (CanonicalEvent ev : readEvents(runDir)) {
                assertNotEquals("cleanup.late", ev.detail);
            }
            hashes[variant] = s2Res.eventHash;
            draws[variant] = runDraws;
            vtimes[variant] = s2Res.virtualTimeNs;
        }
        assertEquals("rewind-cleaner-late", lateThreadName.get());
        assertEquals(draws[1], draws[0], "Late cleaner action must not perturb Session 2 userRng");
        assertEquals(vtimes[1], vtimes[0], "Late cleaner action must not perturb Session 2 virtual clock");
        assertEquals(hashes[1], hashes[0], "Late cleaner action must not perturb Session 2 eventHash");
    }

    // -------------------------------------------------------------------------
    // 6. AG-JVM-06: JUnit 5 Extension uniqueId runDir/runId for parameterized/repeated tests
    // -------------------------------------------------------------------------

    @ExtendWith(RewindExtension.class)
    public static class J5TemplateTarget {
        static final List<String> RECORDED_TAGS = Collections.synchronizedList(new ArrayList<>());

        @ParameterizedTest
        @ValueSource(strings = {"alpha", "beta"})
        public void paramCase(String tag) {
            if (!"true".equals(System.getProperty("rewind.active"))) {
                return;
            }
            RECORDED_TAGS.add(tag);
            RewindHooks.onObservationPoint("param:" + tag, "J5TemplateTarget.java", 1);
        }

        @RepeatedTest(2)
        public void repeatCase(org.junit.jupiter.api.RepetitionInfo info) {
            if (!"true".equals(System.getProperty("rewind.active"))) {
                return;
            }
            String tag = "rep-" + info.getCurrentRepetition();
            RECORDED_TAGS.add(tag);
            RewindHooks.onObservationPoint("repeat:" + tag, "J5TemplateTarget.java", 2);
        }
    }

    private static void restoreProperty(String key, String prev) {
        if (prev == null) {
            System.clearProperty(key);
        } else {
            System.setProperty(key, prev);
        }
    }

    @Test
    void junitExtensionSeparatesParameterizedAndRepeatedRunDirectories(@TempDir Path dir) throws Exception {
        String prevActive = System.getProperty("rewind.active");
        String prevStoreDir = System.getProperty("rewind.storeDir");
        String prevSeed = System.getProperty("rewind.seed");
        String prevSeeds = System.getProperty("rewind.seeds");
        String prevStepCost = System.getProperty("rewind.stepCostNs");
        try {
            for (int seedsCount : new int[]{1, 2}) {
                Path storeDir = dir.resolve("j5-seeds-" + seedsCount);
                J5TemplateTarget.RECORDED_TAGS.clear();
                System.setProperty("rewind.active", "true");
                System.setProperty("rewind.storeDir", storeDir.toString());
                System.setProperty("rewind.seed", "0");
                System.setProperty("rewind.seeds", Integer.toString(seedsCount));
                System.setProperty("rewind.stepCostNs", "1000");

                LauncherDiscoveryRequest req = LauncherDiscoveryRequestBuilder.request()
                        .selectors(DiscoverySelectors.selectClass(J5TemplateTarget.class))
                        .build();
                Launcher launcher = LauncherFactory.create();
                SummaryGeneratingListener summary = new SummaryGeneratingListener();
                List<Throwable> errors = new ArrayList<>();
                launcher.registerTestExecutionListeners(summary, new TestExecutionListener() {
                    @Override
                    public void executionFinished(TestIdentifier id, TestExecutionResult result) {
                        if (result.getStatus() == TestExecutionResult.Status.FAILED
                                && result.getThrowable().isPresent()) {
                            errors.add(result.getThrowable().get());
                        }
                    }
                });
                launcher.execute(req);
                TestExecutionSummary sum = summary.getSummary();
                assertTrue(errors.isEmpty(), "Unexpected failures: " + errors);
                assertEquals(4L, sum.getTestsSucceededCount());

                List<Path> runDirs = new ArrayList<>();
                try (var stream = Files.list(storeDir)) {
                    stream.filter(Files::isDirectory).forEach(runDirs::add);
                }
                int expectedDirs = 4 * seedsCount;
                assertEquals(expectedDirs, runDirs.size(),
                        "Each parameterized/repeated invocation and seed must have its own runDir: " + runDirs);

                Set<String> observedInvocations = new HashSet<>();
                for (Path runDir : runDirs) {
                    Path evFile = runDir.resolve("events.jsonl");
                    Path schedFile = runDir.resolve("schedule.bin");
                    assertTrue(Files.isRegularFile(evFile), "Missing events.jsonl in " + runDir);
                    assertTrue(Files.isRegularFile(schedFile), "Missing schedule.bin in " + runDir);
                    assertTrue(Files.size(schedFile) >= 16L, "schedule.bin must not be truncated in " + runDir);
                    for (CanonicalEvent ev : EventLog.readAll(evFile)) {
                        if (ev.detail != null && (ev.detail.startsWith("param:") || ev.detail.startsWith("repeat:"))) {
                            observedInvocations.add(ev.detail);
                        }
                    }
                }
                assertEquals(Set.of("param:alpha", "param:beta", "repeat:rep-1", "repeat:rep-2"),
                        observedInvocations, "All 4 invocation event logs must remain intact without truncation");
            }

            // Direct check on buildSessionConfig stability and filesystem safety
            Method buildCfg = RewindExtension.class.getDeclaredMethod("buildSessionConfig", ExtensionContext.class, long.class);
            buildCfg.setAccessible(true);
            System.setProperty("rewind.storeDir", dir.resolve("direct").toString());

            ExtensionContext ctx1 = mockExtensionContext(
                    J5TemplateTarget.class,
                    J5TemplateTarget.class.getDeclaredMethod("paramCase", String.class),
                    "[engine:junit-jupiter]/[class:dev.rewind.WaveAGJvmFixesTest$J5TemplateTarget]/[test-template:paramCase(java.lang.String)]/[test-template-invocation:#1]");
            ExtensionContext ctx2 = mockExtensionContext(
                    J5TemplateTarget.class,
                    J5TemplateTarget.class.getDeclaredMethod("paramCase", String.class),
                    "[engine:junit-jupiter]/[class:dev.rewind.WaveAGJvmFixesTest$J5TemplateTarget]/[test-template:paramCase(java.lang.String)]/[test-template-invocation:#2]");
            ExtensionContext ctxPlain = mockExtensionContext(
                    WaveAGJvmFixesTest.class,
                    WaveAGJvmFixesTest.class.getDeclaredMethod(
                            "scheduleCodecRejectsOverflowingLeb128FinalBytesAndAcceptsMaxValues", Path.class),
                    "[engine:junit-jupiter]/[class:" + WaveAGJvmFixesTest.class.getName()
                            + "]/[method:scheduleCodecRejectsOverflowingLeb128FinalBytesAndAcceptsMaxValues(java.nio.file.Path)]");

            SessionConfig c1a = (SessionConfig) buildCfg.invoke(null, ctx1, 42L);
            SessionConfig c1b = (SessionConfig) buildCfg.invoke(null, ctx1, 42L);
            SessionConfig c2 = (SessionConfig) buildCfg.invoke(null, ctx2, 42L);
            SessionConfig cPlain = (SessionConfig) buildCfg.invoke(null, ctxPlain, 42L);

            assertEquals(c1a.runDir, c1b.runDir);
            assertEquals(c1a.runId, c1b.runId);
            assertNotEquals(c1a.runDir, c2.runDir);
            assertNotEquals(c1a.runId, c2.runId);
            String name1 = c1a.runDir.getFileName().toString();
            assertFalse(name1.contains("/") || name1.contains(":") || name1.contains("[") || name1.contains("#"),
                    "Slug must be filesystem-safe: " + name1);
            assertTrue(cPlain.runDir.getFileName().toString().endsWith(
                    "_scheduleCodecRejectsOverflowingLeb128FinalBytesAndAcceptsMaxValues_seed42"));
        } finally {
            restoreProperty("rewind.active", prevActive);
            restoreProperty("rewind.storeDir", prevStoreDir);
            restoreProperty("rewind.seed", prevSeed);
            restoreProperty("rewind.seeds", prevSeeds);
            restoreProperty("rewind.stepCostNs", prevStepCost);
        }
    }

    private static ExtensionContext mockExtensionContext(Class<?> cls, Method m, String uniqueId) {
        return (ExtensionContext) Proxy.newProxyInstance(
                WaveAGJvmFixesTest.class.getClassLoader(),
                new Class<?>[]{ExtensionContext.class},
                (proxy, method, args) -> {
                    switch (method.getName()) {
                        case "getTestClass":
                            return Optional.of(cls);
                        case "getRequiredTestClass":
                            return cls;
                        case "getTestMethod":
                            return Optional.of(m);
                        case "getRequiredTestMethod":
                            return m;
                        case "getUniqueId":
                            return uniqueId;
                        case "getDisplayName":
                            return m.getName();
                        default:
                            return null;
                    }
                });
    }

    // -------------------------------------------------------------------------
    // 7. AG-JVM-07: Startup barrier preserves child.isInterrupted() before first turn
    // -------------------------------------------------------------------------

    @Test
    void childInterruptedDuringStartupBarrierPreservesIsInterruptedBeforeFirstTurn(@TempDir Path dir) throws Throwable {
        boolean verifiedStartupBarrier = false;
        for (long seed = 0L; seed < 16L && !verifiedStartupBarrier; seed++) {
            SessionConfig cfg = baseConfig(dir.resolve("ag07-" + seed), seed);
            cfg.strategy = Strategy.PCT;
            cfg.depth = 1;
            AtomicBoolean hitBeforeChildTurn = new AtomicBoolean(false);
            SessionResult res = runSession(cfg, sched -> {
                AtomicBoolean childEnteredBody = new AtomicBoolean(false);
                AtomicBoolean childSawInterrupt = new AtomicBoolean(false);
                RewindThread child = new RewindThread(() -> {
                    childEnteredBody.set(true);
                    childSawInterrupt.set(RewindHooks.threadInterrupted());
                }, "ag07-child");
                child.start();
                if (!childEnteredBody.get()) {
                    hitBeforeChildTurn.set(true);
                    // Wait until child enters onThreadBodyEnter()'s startup barrier wait (OS Thread.State.WAITING).
                    long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(2L);
                    while (child.getState() != Thread.State.WAITING && System.nanoTime() < deadline) {
                        Thread.yield();
                    }
                    assertEquals(Thread.State.WAITING, child.getState(),
                            "Expected child to be waiting on startup barrier");
                    child.interrupt();
                    // Allow child to wake from turnCond.await(), catch InterruptedException, and re-park.
                    LockSupport.parkNanos(TimeUnit.MILLISECONDS.toNanos(5L));

                    assertTrue(child.isInterrupted(),
                            "child.isInterrupted() must stay true while child is still waiting at startup barrier");
                    assertTrue(RewindHooks.threadIsInterrupted(child),
                            "RewindHooks.threadIsInterrupted(child) must stay true before child's first turn");
                }
                RewindHooks.threadJoin(child, "AG07.java", 1);
                if (hitBeforeChildTurn.get()) {
                    assertTrue(childSawInterrupt.get(), "child must observe restored interrupt on its first turn");
                }
            });
            assertEquals("pass", res.status, () -> describe(res));
            if (hitBeforeChildTurn.get()) {
                verifiedStartupBarrier = true;
            }
        }
        assertTrue(verifiedStartupBarrier, "Expected at least one seed where parent retained turn after child.start()");
    }

    // -------------------------------------------------------------------------
    // 8. AG-JVM-08: Bounded random hooks validate bounds and avoid range overflow
    // -------------------------------------------------------------------------

    @Test
    void boundedRandomHooksValidateBoundsAndHandleFullRangeWithoutOverflow(@TempDir Path dir) throws Throwable {
        SessionResult res = runSession(baseConfig(dir.resolve("ag08"), 808L), sched -> {
            ThreadLocalRandom tlr = ThreadLocalRandom.current();

            // Capture baseline entropy state from an identical SplitMix64 to prove invalid bounds do not consume entropy.
            long beforeNextLong = sched.nextUserLong();
            SplitMix64 refRng = new SplitMix64(808L ^ SplitMix64.USER_XOR);
            assertEquals(refRng.nextU64(), beforeNextLong);

            assertThrows(IllegalArgumentException.class, () -> RewindHooks.tlrNextInt(tlr, 0));
            assertThrows(IllegalArgumentException.class, () -> RewindHooks.tlrNextInt(tlr, -7));
            assertThrows(IllegalArgumentException.class, () -> RewindHooks.tlrNextInt(tlr, 5, 5));
            assertThrows(IllegalArgumentException.class, () -> RewindHooks.tlrNextInt(tlr, 6, 5));
            assertThrows(IllegalArgumentException.class, () -> RewindHooks.tlrNextLong(tlr, 0L));
            assertThrows(IllegalArgumentException.class, () -> RewindHooks.tlrNextLong(tlr, -9L));
            assertThrows(IllegalArgumentException.class, () -> RewindHooks.tlrNextLong(tlr, 5L, 5L));
            assertThrows(IllegalArgumentException.class, () -> RewindHooks.tlrNextLong(tlr, 6L, 5L));
            assertThrows(IllegalArgumentException.class, () -> RewindHooks.tlrNextDouble(tlr, 0.0));
            assertThrows(IllegalArgumentException.class, () -> RewindHooks.tlrNextDouble(tlr, -1.0));
            assertThrows(IllegalArgumentException.class, () -> RewindHooks.tlrNextDouble(tlr, Double.NaN));
            assertThrows(IllegalArgumentException.class, () -> RewindHooks.tlrNextDouble(tlr, Double.POSITIVE_INFINITY));
            assertThrows(IllegalArgumentException.class, () -> RewindHooks.tlrNextDouble(tlr, 5.0, 5.0));
            assertThrows(IllegalArgumentException.class, () -> RewindHooks.tlrNextDouble(tlr, 5.0, 4.0));
            assertThrows(IllegalArgumentException.class, () -> RewindHooks.tlrNextDouble(tlr, -0.0, 0.0));

            assertThrows(IllegalArgumentException.class, () -> sched.nextUserInt(0));
            assertThrows(IllegalArgumentException.class, () -> sched.nextUserIntRange(5, 5));
            assertThrows(IllegalArgumentException.class, () -> sched.nextUserLongBound(0L));
            assertThrows(IllegalArgumentException.class, () -> sched.nextUserLongRange(5L, 5L));

            // Next valid draw must match reference RNG (zero entropy consumed by invalid calls above).
            assertEquals(refRng.nextU64(), sched.nextUserLong());

            boolean sawNegInt = false;
            boolean sawPosInt = false;
            for (int i = 0; i < 64; i++) {
                int v = RewindHooks.tlrNextInt(tlr, Integer.MIN_VALUE, Integer.MAX_VALUE);
                assertTrue(v >= Integer.MIN_VALUE && v < Integer.MAX_VALUE, "Out-of-range int: " + v);
                if (v < 0) sawNegInt = true;
                if (v > 0) sawPosInt = true;
            }
            assertTrue(sawNegInt && sawPosInt, "Full-range nextInt must span negative and positive ints");

            boolean sawNegLong = false;
            boolean sawPosLong = false;
            for (int i = 0; i < 64; i++) {
                long v = RewindHooks.tlrNextLong(tlr, Long.MIN_VALUE, Long.MAX_VALUE);
                assertTrue(v >= Long.MIN_VALUE && v < Long.MAX_VALUE, "Out-of-range long: " + v);
                if (v < 0L) sawNegLong = true;
                if (v > 0L) sawPosLong = true;
            }
            assertTrue(sawNegLong && sawPosLong, "Full-range nextLong must span negative and positive longs");

            for (int i = 0; i < 32; i++) {
                double d = RewindHooks.tlrNextDouble(tlr, -Double.MAX_VALUE, Double.MAX_VALUE);
                assertTrue(Double.isFinite(d) && d >= -Double.MAX_VALUE && d < Double.MAX_VALUE,
                        "Out-of-range double: " + d);
            }
        });
        assertEquals("pass", res.status, () -> describe(res));
    }

    // -------------------------------------------------------------------------
    // 9. AG-JVM-09: RewindCleaner does not fire before finalization or on resurrection
    // -------------------------------------------------------------------------

    private static volatile Object resurrectedHolder = null;

    private static final class ResurrectingFinalizable {
        final AtomicBoolean finalized = new AtomicBoolean(false);
        final boolean resurrectOnce;
        boolean resurrectedAlready = false;

        ResurrectingFinalizable(boolean resurrectOnce) {
            this.resurrectOnce = resurrectOnce;
        }

        @Override
        @SuppressWarnings("deprecation")
        protected void finalize() {
            finalized.set(true);
            if (resurrectOnce && !resurrectedAlready) {
                resurrectedAlready = true;
                resurrectedHolder = this;
            }
        }
    }

    private static AtomicBoolean createAndRegisterResurrectingCleanable(
            Cleaner cleaner,
            AtomicInteger cleanedCount,
            boolean resurrectOnce
    ) {
        ResurrectingFinalizable obj = new ResurrectingFinalizable(resurrectOnce);
        AtomicBoolean finalizedFlag = obj.finalized;
        RewindCleaner.register(cleaner, obj, cleanedCount::incrementAndGet);
        Reference.reachabilityFence(obj);
        return finalizedFlag;
    }

    @Test
    void rewindCleanerDoesNotFireBeforeFinalizationOrOnResurrection(@TempDir Path dir) throws Throwable {
        resurrectedHolder = null;
        try {
            SessionConfig cfg = baseConfig(dir.resolve("ag09"), 909L);
            cfg.unmanagedBlockMs = 0L;
            SessionResult res = runSession(cfg, sched -> {
                Cleaner cleaner = RewindCleaner.create();
                AtomicInteger cleanedCount = new AtomicInteger(0);
                AtomicBoolean finalizedFlag = createAndRegisterResurrectingCleanable(cleaner, cleanedCount, true);

                // Phase 1: GC before finalization completes (weak ref cleared, finalizer pending) must NOT clean.
                forceRealGc();
                RewindCleaner.pollAfterCollection();
                assertEquals(0, cleanedCount.get(),
                        "Cleaner must not run before finalize() / resurrection");

                // Phase 2: Run finalization -> object resurrects into resurrectedHolder -> still must NOT clean.
                for (int i = 0; i < 10 && !finalizedFlag.get(); i++) {
                    System.runFinalization();
                    Thread.yield();
                }
                assertTrue(finalizedFlag.get(), "Finalizer should have run");
                assertNotNull(resurrectedHolder, "Object should have been resurrected by finalize()");
                forceRealGc();
                RewindCleaner.pollAfterCollection();
                assertEquals(0, cleanedCount.get(),
                        "Cleaner must not run for an object resurrected by finalize()");

                // Phase 3: Drop resurrected reference -> second GC makes it phantom-reachable -> cleans exactly once.
                resurrectedHolder = null;
                for (int i = 0; i < 15 && cleanedCount.get() == 0; i++) {
                    forceRealGc();
                    RewindCleaner.pollAfterCollection();
                }
                assertEquals(1, cleanedCount.get(),
                        "Cleaner must run exactly once after resurrected object becomes phantom-reachable");
            });
            assertEquals("pass", res.status, () -> describe(res));
        } finally {
            resurrectedHolder = null;
        }
    }

    // -------------------------------------------------------------------------
    // 10 & 11. AG-JVM-10 & AG-JVM-11: Cross-thread unlockRead / release & no Thread leak
    // -------------------------------------------------------------------------

    @SuppressWarnings("unchecked")
    private static Set<String> getHeldResourcesForTid(RewindScheduler sched, int tid) throws Exception {
        Field threadsByIdField = RewindScheduler.class.getDeclaredField("threadsById");
        threadsByIdField.setAccessible(true);
        Map<Integer, ?> threadsById = (Map<Integer, ?>) threadsByIdField.get(sched);
        Object ts = threadsById.get(tid);
        assertNotNull(ts);
        Field heldField = ts.getClass().getDeclaredField("heldResources");
        heldField.setAccessible(true);
        return new HashSet<>((Set<String>) heldField.get(ts));
    }

    private static int getLedgerTrackedCount(Object lockOrSem, String fieldName) throws Exception {
        Field ledgerField = lockOrSem.getClass().getDeclaredField(fieldName);
        ledgerField.setAccessible(true);
        Object ledger = ledgerField.get(lockOrSem);
        Method m = ledger.getClass().getDeclaredMethod("trackedHolderCount");
        m.setAccessible(true);
        return (Integer) m.invoke(ledger);
    }

    private static WeakReference<Thread> runStampedReadAndCrossUnlockInSubFrame(
            RewindStampedLock sl, RewindScheduler sched) throws Exception {
        long[] stampHolder = new long[1];
        int[] t1Tid = new int[1];
        AtomicBoolean t1Acquired = new AtomicBoolean(false);
        AtomicBoolean t1ReleaseAllowed = new AtomicBoolean(false);
        RewindThread t1 = spawn("ag10-reader", () -> {
            t1Tid[0] = RewindScheduler.currentThreadId();
            stampHolder[0] = sl.readLock();
            t1Acquired.set(true);
            while (!t1ReleaseAllowed.get()) {
                RewindHooks.threadYield("AG10.java", 10);
            }
        });
        WeakReference<Thread> ref = new WeakReference<>(t1);
        while (!t1Acquired.get()) {
            RewindHooks.threadYield("AG10.java", 11);
        }
        Set<String> beforeRelease = getHeldResourcesForTid(sched, t1Tid[0]);
        assertTrue(beforeRelease.stream().anyMatch(r -> r.startsWith("stamped@") && r.endsWith(":R#" + t1Tid[0])),
                "Expected t1 to hold read resource before cross-thread unlockRead: " + beforeRelease);
        assertEquals(1, getLedgerTrackedCount(sl, "readHoldLedger"));

        // Cross-thread unlockRead from main thread while t1 is still live
        sl.unlockRead(stampHolder[0]);

        Set<String> afterRelease = getHeldResourcesForTid(sched, t1Tid[0]);
        assertFalse(afterRelease.stream().anyMatch(r -> r.startsWith("stamped@")),
                "Cross-thread unlockRead must retire acquiring thread's held resource: " + afterRelease);
        assertEquals(0, getLedgerTrackedCount(sl, "readHoldLedger"));

        t1ReleaseAllowed.set(true);
        RewindHooks.threadJoin(t1, "AG10.java", 1);
        return ref;
    }

    @Test
    void stampedLockCrossThreadUnlockReadRetiresHoldAndDoesNotPinThread(@TempDir Path dir) throws Throwable {
        RewindStampedLock sl = new RewindStampedLock();
        AtomicReference<WeakReference<Thread>> weakT1 = new AtomicReference<>();

        SessionConfig cfg = baseConfig(dir.resolve("ag10"), 1010L);
        cfg.unmanagedBlockMs = 0L;
        SessionResult res = runSession(cfg, sched -> {
            WeakReference<Thread> ref = runStampedReadAndCrossUnlockInSubFrame(sl, sched);
            weakT1.set(ref);
            // Completed Thread must also become GC-eligible while the session is still active!
            for (int i = 0; i < 6 && ref.get() != null; i++) {
                forceRealGc();
            }
            assertNull(ref.get(), "Completed reader Thread must not be pinned while session is active");

            // Also verify cross-thread tryUnlockRead after acquirer already exited
            {
                RewindThread t2 = spawn("ag10-reader-2", () -> sl.readLock());
                RewindHooks.threadJoin(t2, "AG10.java", 2);
            }
            assertEquals(1, getLedgerTrackedCount(sl, "readHoldLedger"));
            assertTrue(sl.tryUnlockRead());
            assertEquals(0, getLedgerTrackedCount(sl, "readHoldLedger"));
        });
        assertEquals("pass", res.status, () -> describe(res));

        for (int i = 0; i < 10 && weakT1.get().get() != null; i++) {
            forceRealGc();
        }
        assertNull(weakT1.get().get(), "Completed reader Thread must not be pinned by RewindStampedLock");
        Reference.reachabilityFence(sl);
    }

    private static WeakReference<Thread> runSemaphoreAcquireAndCrossReleaseInSubFrame(
            RewindSemaphore sem, RewindScheduler sched) throws Exception {
        int[] t1Tid = new int[1];
        AtomicBoolean t1Acquired = new AtomicBoolean(false);
        AtomicBoolean t1ReleaseAllowed = new AtomicBoolean(false);
        RewindThread t1 = spawn("ag11-acq", () -> {
            t1Tid[0] = RewindScheduler.currentThreadId();
            sem.acquire();
            t1Acquired.set(true);
            while (!t1ReleaseAllowed.get()) {
                RewindHooks.threadYield("AG11.java", 10);
            }
        });
        WeakReference<Thread> ref = new WeakReference<>(t1);
        while (!t1Acquired.get()) {
            RewindHooks.threadYield("AG11.java", 11);
        }
        Set<String> beforeRelease = getHeldResourcesForTid(sched, t1Tid[0]);
        assertTrue(beforeRelease.stream().anyMatch(r -> r.startsWith("sem@") && r.endsWith("#" + t1Tid[0])),
                "Expected t1 to hold semaphore resource before cross-thread release: " + beforeRelease);
        assertEquals(1, getLedgerTrackedCount(sem, "permitHoldLedger"));

        // Cross-thread release on main thread while t1 is still live
        sem.release();

        Set<String> afterRelease = getHeldResourcesForTid(sched, t1Tid[0]);
        assertFalse(afterRelease.stream().anyMatch(r -> r.startsWith("sem@")),
                "Cross-thread release must retire acquiring thread's held resource: " + afterRelease);
        assertEquals(0, getLedgerTrackedCount(sem, "permitHoldLedger"));

        t1ReleaseAllowed.set(true);
        RewindHooks.threadJoin(t1, "AG11.java", 1);
        return ref;
    }

    private static WeakReference<Thread> runSignalAcquireInSubFrame(RewindSemaphore signalSem) throws Exception {
        RewindThread sigThread = spawn("ag11-sig", () -> signalSem.acquire());
        WeakReference<Thread> ref = new WeakReference<>(sigThread);
        signalSem.release();
        RewindHooks.threadJoin(sigThread, "AG11.java", 2);
        return ref;
    }

    @Test
    void semaphoreCrossThreadReleaseRetiresHoldAndDoesNotPinThread(@TempDir Path dir) throws Throwable {
        RewindSemaphore sem = new RewindSemaphore(1);
        RewindSemaphore signalSem = new RewindSemaphore(0);
        AtomicReference<WeakReference<Thread>> weakAcquirer = new AtomicReference<>();
        AtomicReference<WeakReference<Thread>> weakSignalAcquirer = new AtomicReference<>();

        SessionConfig cfg = baseConfig(dir.resolve("ag11"), 1111L);
        cfg.unmanagedBlockMs = 0L;
        SessionResult res = runSession(cfg, sched -> {
            WeakReference<Thread> ref1 = runSemaphoreAcquireAndCrossReleaseInSubFrame(sem, sched);
            weakAcquirer.set(ref1);
            for (int i = 0; i < 6 && ref1.get() != null; i++) {
                forceRealGc();
            }
            assertNull(ref1.get(), "Completed acquirer Thread must not be pinned while session is active");

            // Signal-latch usage where acquirer exits without ever releasing -> Thread must still be GC-eligible
            WeakReference<Thread> ref2 = runSignalAcquireInSubFrame(signalSem);
            weakSignalAcquirer.set(ref2);
            for (int i = 0; i < 6 && ref2.get() != null; i++) {
                forceRealGc();
            }
            assertNull(ref2.get(), "Signal-acquiring Thread must not be pinned while session is active");
        });
        assertEquals("pass", res.status, () -> describe(res));

        for (int i = 0; i < 10 && (weakAcquirer.get().get() != null || weakSignalAcquirer.get().get() != null); i++) {
            forceRealGc();
        }
        assertNull(weakAcquirer.get().get(), "Completed Thread must not be pinned by RewindSemaphore");
        assertNull(weakSignalAcquirer.get().get(), "Signal-acquiring Thread must not be pinned by RewindSemaphore");
        Reference.reachabilityFence(sem);
        Reference.reachabilityFence(signalSem);
    }

    // -------------------------------------------------------------------------
    // 12. AG-JVM-12: Transactional startSession() / init() rollback on failure
    // -------------------------------------------------------------------------

    @Test
    void failedStartSessionRollsBackFilesWatchdogAndStaticState(@TempDir Path dir) throws Throwable {
        // 1) Failure right after opening schedule.bin
        Path failInitDir = dir.resolve("ag12-fail-init");
        SessionConfig cfg1 = baseConfig(failInitDir, 1201L);
        cfg1.detectRaces = true;
        cfg1.staleReads = true;
        setSchedulerTestSeam(point -> {
            if ("init_after_schedule_open".equals(point)) {
                throw new IllegalStateException("injected-init-failure");
            }
        });
        try {
            IllegalStateException thrown = assertThrows(IllegalStateException.class,
                    () -> RewindScheduler.startSession(cfg1));
            assertEquals("injected-init-failure", thrown.getMessage());
        } finally {
            setSchedulerTestSeam(null);
        }
        assertFalse(RewindScheduler.isActive());
        assertNull(RewindScheduler.current());
        assertNull(RewindScheduler.FAST_SINGLE_THREAD);
        assertNull(RewindNetworkBoundary.current());
        assertFalse(RewindHooks.STALE_READS_ACTIVE);

        // Verify schedule.bin was closed so it can be deleted/reused cleanly
        Files.deleteIfExists(failInitDir.resolve("schedule.bin"));

        // 2) Failure during watchdog startup (after currentInstance/active/boundary flags were published)
        Path failWatchdogDir = dir.resolve("ag12-fail-watchdog");
        SessionConfig cfg2 = baseConfig(failWatchdogDir, 1202L);
        cfg2.unmanagedBlockMs = 500L;
        cfg2.detectRaces = true;
        cfg2.staleReads = true;
        cfg2.collectionShuffle = true;
        setSchedulerTestSeam(point -> {
            if ("init_before_watchdog_start".equals(point)) {
                throw new IllegalStateException("injected-watchdog-failure");
            }
        });
        try {
            IllegalStateException thrown = assertThrows(IllegalStateException.class,
                    () -> RewindScheduler.startSession(cfg2));
            assertEquals("injected-watchdog-failure", thrown.getMessage());
        } finally {
            setSchedulerTestSeam(null);
        }
        assertFalse(RewindScheduler.isActive(), "Failed watchdog start must roll back active=false");
        assertNull(RewindScheduler.current(), "Failed watchdog start must roll back currentInstance");
        assertNull(RewindScheduler.FAST_SINGLE_THREAD, "Failed watchdog start must clear FAST_SINGLE_THREAD");
        assertNull(RewindNetworkBoundary.current(), "Failed watchdog start must clear network boundary");
        assertFalse(RewindHooks.STALE_READS_ACTIVE, "Failed watchdog start must reset boundary flags");
        assertFalse(RewindScheduler.COLLECTION_SHUFFLE_ACTIVE);

        // 3) Subsequent clean startSession must succeed normally
        SessionConfig okCfg = baseConfig(dir.resolve("ag12-ok"), 1203L);
        SessionResult okRes = runSession(okCfg, sched -> RewindHooks.onStep("AG12", "AG12.java", 1, "line"));
        assertEquals("pass", okRes.status, () -> describe(okRes));
    }

    // -------------------------------------------------------------------------
    // 13. AG-JVM-13: ScheduleCodec LEB128 overflow checks
    // -------------------------------------------------------------------------

    private static byte[] buildScheduleBytes(byte... recordBytes) {
        ByteArrayOutputStream out = new ByteArrayOutputStream();
        out.write('R');
        out.write('W');
        out.write('N');
        out.write('D');
        out.write(1);
        out.write(0); // version = 1
        out.write(0);
        out.write(0); // flags = 0
        for (int i = 0; i < 8; i++) {
            out.write(0); // seed = 0
        }
        out.write(recordBytes, 0, recordBytes.length);
        return out.toByteArray();
    }

    @Test
    void scheduleCodecRejectsOverflowingLeb128FinalBytesAndAcceptsMaxValues(@TempDir Path dir) throws Exception {
        // Valid max u32 (0xFFFFFFFF -> -1) and max u64 (0xFFFFFFFFFFFFFFFFL -> -1L)
        Path validFile = dir.resolve("valid-max.bin");
        Files.write(validFile, buildScheduleBytes(
                (byte) 0xFF, (byte) 0xFF, (byte) 0xFF, (byte) 0xFF, (byte) 0x0F,
                ScheduleCodec.KIND_CLOCK_JUMP,
                (byte) 0xFF, (byte) 0xFF, (byte) 0xFF, (byte) 0xFF, (byte) 0xFF,
                (byte) 0xFF, (byte) 0xFF, (byte) 0xFF, (byte) 0xFF, (byte) 0x01
        ));
        ScheduleCodec.ScheduleData valid = ScheduleCodec.read(validFile);
        assertEquals(1, valid.records.size());
        assertEquals(-1, valid.records.get(0).threadId);
        assertEquals(ScheduleCodec.KIND_CLOCK_JUMP, valid.records.get(0).decisionKind);
        assertEquals(-1L, valid.records.get(0).clockAdvanceNs);

        // Overflowing 5th byte for u32 (> 0x0F): 0x10, 0x7F, and 0x8F
        for (int bad5th : new int[]{0x10, 0x7F, 0x8F}) {
            Path badU32 = dir.resolve("bad-u32-" + bad5th + ".bin");
            Files.write(badU32, buildScheduleBytes(
                    (byte) 0x80, (byte) 0x80, (byte) 0x80, (byte) 0x80, (byte) bad5th,
                    ScheduleCodec.KIND_YIELD
            ));
            IOException ex = assertThrows(IOException.class, () -> ScheduleCodec.read(badU32));
            assertTrue(ex.getMessage().contains("u32 overflow"),
                    "Expected u32 overflow for 5th byte 0x" + Integer.toHexString(bad5th) + ", got: " + ex.getMessage());
        }

        // Overflowing 10th byte for u64 (> 0x01): 0x02, 0x7F, and 0x81
        for (int bad10th : new int[]{0x02, 0x7F, 0x81}) {
            Path badU64 = dir.resolve("bad-u64-" + bad10th + ".bin");
            Files.write(badU64, buildScheduleBytes(
                    (byte) 0x01,
                    ScheduleCodec.KIND_CLOCK_JUMP,
                    (byte) 0x80, (byte) 0x80, (byte) 0x80, (byte) 0x80, (byte) 0x80,
                    (byte) 0x80, (byte) 0x80, (byte) 0x80, (byte) 0x80, (byte) bad10th
            ));
            IOException ex = assertThrows(IOException.class, () -> ScheduleCodec.read(badU64));
            assertTrue(ex.getMessage().contains("u64 overflow"),
                    "Expected u64 overflow for 10th byte 0x" + Integer.toHexString(bad10th) + ", got: " + ex.getMessage());
        }
    }
}
