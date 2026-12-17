package dev.rewind;

import dev.rewind.agent.BytecodeCache;
import dev.rewind.agent.ClassSummaryIndex;
import dev.rewind.agent.RewindClassTransformer;
import dev.rewind.junit.RewindExtension;
import dev.rewind.rt.EventLog;
import dev.rewind.rt.EventLog.CanonicalEvent;
import dev.rewind.rt.RewindAbortError;
import dev.rewind.rt.RewindCountDownLatch;
import dev.rewind.rt.RewindExecutor;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindInstrumentationCoverage;
import dev.rewind.rt.RewindLinkedBlockingQueue;
import dev.rewind.rt.RewindReentrantLock;
import dev.rewind.rt.RewindScheduledThreadPoolExecutor;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindScheduler.Mode;
import dev.rewind.rt.RewindScheduler.SessionConfig;
import dev.rewind.rt.RewindScheduler.SessionResult;
import dev.rewind.rt.RewindStaticUndoLog;
import dev.rewind.rt.RewindThread;
import dev.rewind.rt.RewindThreadPoolExecutor;
import dev.rewind.rt.RewindTimer;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.TestInfo;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.extension.ExtendWith;
import org.junit.jupiter.api.io.TempDir;
import org.junit.platform.engine.TestExecutionResult;
import org.junit.platform.engine.discovery.DiscoverySelectors;
import org.junit.platform.launcher.Launcher;
import org.junit.platform.launcher.LauncherDiscoveryRequest;
import org.junit.platform.launcher.TestExecutionListener;
import org.junit.platform.launcher.TestIdentifier;
import org.junit.platform.launcher.core.LauncherDiscoveryRequestBuilder;
import org.junit.platform.launcher.core.LauncherFactory;

import javax.tools.JavaCompiler;
import javax.tools.JavaFileObject;
import javax.tools.StandardJavaFileManager;
import javax.tools.ToolProvider;
import java.io.ByteArrayInputStream;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStreamWriter;
import java.lang.ref.WeakReference;
import java.lang.reflect.Field;
import java.lang.reflect.Method;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.Date;
import java.util.HashMap;
import java.util.HashSet;
import java.util.List;
import java.util.Map;
import java.util.Random;
import java.util.Set;
import java.util.TimerTask;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.Delayed;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Future;
import java.util.concurrent.RejectedExecutionException;
import java.util.concurrent.ScheduledFuture;
import java.util.concurrent.ThreadFactory;
import java.util.concurrent.ThreadLocalRandom;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;

import static org.junit.jupiter.api.Assertions.*;

@Timeout(90)
public class WaveAHJvmFixesTest {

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
                WaveAHJvmFixesTest.class.getClassLoader(), rawMap, transMap);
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
    // 1. AH-JVM-01: ThreadLocalRandom nextBytes, streams (lazy), Random-typed dispatch
    // -------------------------------------------------------------------------

    @Test
    void threadLocalRandomStreamsNextBytesAndRandomReceiversAreDeterministic(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-ah01");
        String src = ""
                + "package waveah.ah01;\n"
                + "import java.util.ArrayList;\n"
                + "import java.util.Arrays;\n"
                + "import java.util.List;\n"
                + "import java.util.Random;\n"
                + "import java.util.concurrent.ThreadLocalRandom;\n"
                + "import java.util.function.*;\n"
                + "import java.util.stream.*;\n"
                + "public class TlrFullExercise {\n"
                + "    public static List<Object> sampleAll() {\n"
                + "        List<Object> out = new ArrayList<>();\n"
                + "        ThreadLocalRandom tlr = ThreadLocalRandom.current();\n"
                + "        byte[] b1 = new byte[13];\n"
                + "        tlr.nextBytes(b1);\n"
                + "        out.add(Arrays.toString(b1));\n"
                + "        Consumer<byte[]> boundBytes = tlr::nextBytes;\n"
                + "        byte[] b2 = new byte[9];\n"
                + "        boundBytes.accept(b2);\n"
                + "        out.add(Arrays.toString(b2));\n"
                + "        BiConsumer<ThreadLocalRandom, byte[]> unboundBytes = ThreadLocalRandom::nextBytes;\n"
                + "        byte[] b3 = new byte[7];\n"
                + "        unboundBytes.accept(tlr, b3);\n"
                + "        out.add(Arrays.toString(b3));\n"
                + "        out.add(Arrays.toString(tlr.ints().limit(4).toArray()));\n"
                + "        out.add(Arrays.toString(tlr.ints(3).toArray()));\n"
                + "        out.add(Arrays.toString(tlr.ints(10, 20).limit(4).toArray()));\n"
                + "        out.add(Arrays.toString(tlr.ints(4, -5, 5).toArray()));\n"
                + "        out.add(Arrays.toString(tlr.longs().limit(3).toArray()));\n"
                + "        out.add(Arrays.toString(tlr.longs(3).toArray()));\n"
                + "        out.add(Arrays.toString(tlr.longs(-100L, 100L).limit(3).toArray()));\n"
                + "        out.add(Arrays.toString(tlr.longs(3, 1000L, 2000L).toArray()));\n"
                + "        out.add(Arrays.toString(tlr.doubles().limit(3).toArray()));\n"
                + "        out.add(Arrays.toString(tlr.doubles(3).toArray()));\n"
                + "        out.add(Arrays.toString(tlr.doubles(-1.5, 2.5).limit(3).toArray()));\n"
                + "        out.add(Arrays.toString(tlr.doubles(3, 10.0, 20.0).toArray()));\n"
                + "        Supplier<IntStream> sInts = tlr::ints;\n"
                + "        Function<Random, LongStream> fLongs = Random::longs;\n"
                + "        out.add(Arrays.toString(sInts.get().limit(2).toArray()));\n"
                + "        Random rTlr = tlr;\n"
                + "        out.add(Arrays.toString(fLongs.apply(rTlr).limit(2).toArray()));\n"
                + "        out.add(rTlr.nextInt());\n"
                + "        out.add(rTlr.nextInt(50));\n"
                + "        out.add(rTlr.nextInt(10, 20));\n"
                + "        out.add(rTlr.nextLong());\n"
                + "        out.add(rTlr.nextLong(500L));\n"
                + "        out.add(rTlr.nextLong(10L, 20L));\n"
                + "        out.add(rTlr.nextDouble());\n"
                + "        out.add(rTlr.nextDouble(5.0));\n"
                + "        out.add(rTlr.nextDouble(1.0, 2.0));\n"
                + "        out.add(rTlr.nextFloat());\n"
                + "        out.add(rTlr.nextGaussian());\n"
                + "        out.add(rTlr.nextBoolean());\n"
                + "        byte[] b4 = new byte[11];\n"
                + "        rTlr.nextBytes(b4);\n"
                + "        out.add(Arrays.toString(b4));\n"
                + "        Consumer<byte[]> rBytesRef = rTlr::nextBytes;\n"
                + "        byte[] b5 = new byte[5];\n"
                + "        rBytesRef.accept(b5);\n"
                + "        out.add(Arrays.toString(b5));\n"
                + "        IntSupplier rIntRef = rTlr::nextInt;\n"
                + "        out.add(rIntRef.getAsInt());\n"
                + "        out.add(Arrays.toString(rTlr.ints(3, 0, 100).toArray()));\n"
                + "        out.add(Arrays.toString(rTlr.longs(2, 0L, 100L).toArray()));\n"
                + "        out.add(Arrays.toString(rTlr.doubles(2, 0.0, 1.0).toArray()));\n"
                + "        return out;\n"
                + "    }\n"
                + "    public static int checkLazyConsumption() {\n"
                + "        ThreadLocalRandom tlr = ThreadLocalRandom.current();\n"
                + "        // Creating streams without consuming must not advance RNG\n"
                + "        tlr.ints();\n"
                + "        tlr.longs(1000);\n"
                + "        tlr.doubles(0.0, 1.0);\n"
                + "        return tlr.nextInt();\n"
                + "    }\n"
                + "    public static int checkBaselineNextInt() {\n"
                + "        return ThreadLocalRandom.current().nextInt();\n"
                + "    }\n"
                + "    public static List<Object> sampleSeededRandom() {\n"
                + "        Random seeded = new Random(424242L);\n"
                + "        List<Object> out = new ArrayList<>();\n"
                + "        out.add(seeded.nextInt());\n"
                + "        out.add(seeded.nextInt(99));\n"
                + "        out.add(seeded.nextLong());\n"
                + "        out.add(seeded.nextDouble());\n"
                + "        out.add(seeded.nextFloat());\n"
                + "        out.add(seeded.nextGaussian());\n"
                + "        out.add(seeded.nextBoolean());\n"
                + "        byte[] bytes = new byte[10];\n"
                + "        seeded.nextBytes(bytes);\n"
                + "        out.add(Arrays.toString(bytes));\n"
                + "        out.add(Arrays.toString(seeded.ints(4, 1, 50).toArray()));\n"
                + "        out.add(Arrays.toString(seeded.longs(3).toArray()));\n"
                + "        out.add(Arrays.toString(seeded.doubles(3, 0.0, 10.0).toArray()));\n"
                + "        return out;\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Map.of("waveah/ah01/TlrFullExercise.java", src));
        ClassLoader loader = loadTransformedClasses(
                classesDir, new String[]{"waveah/ah01/TlrFullExercise"}, "full", false, false);
        Class<?> cls = Class.forName("waveah.ah01.TlrFullExercise", true, loader);
        Method sampleAll = cls.getMethod("sampleAll");
        Method checkLazy = cls.getMethod("checkLazyConsumption");
        Method checkBase = cls.getMethod("checkBaselineNextInt");
        Method sampleSeeded = cls.getMethod("sampleSeededRandom");

        @SuppressWarnings("unchecked")
        List<Object>[] runs = new List[3];
        long[] seeds = {901L, 901L, 902L};
        for (int i = 0; i < 3; i++) {
            ThreadLocalRandom.current().nextLong();
            ThreadLocalRandom.current().nextBytes(new byte[16]);
            final int idx = i;
            SessionResult res = runSession(baseConfig(dir.resolve("ah01-" + i), seeds[i]), sched -> {
                @SuppressWarnings("unchecked")
                List<Object> vals = (List<Object>) sampleAll.invoke(null);
                runs[idx] = vals;
            });
            assertEquals("pass", res.status, () -> describe(res));
        }
        assertEquals(runs[0], runs[1], "ThreadLocalRandom streams, nextBytes, and Random-typed calls must replay identically");
        assertNotEquals(runs[0], runs[2], "Different seeds must produce different random outputs");

        // Lazy stream creation must not consume RNG state
        int[] lazyVsBase = new int[2];
        assertEquals("pass", runSession(baseConfig(dir.resolve("ah01-lazy"), 55L), sched ->
                lazyVsBase[0] = (Integer) checkLazy.invoke(null)).status);
        assertEquals("pass", runSession(baseConfig(dir.resolve("ah01-base"), 55L), sched ->
                lazyVsBase[1] = (Integer) checkBase.invoke(null)).status);
        assertEquals(lazyVsBase[1], lazyVsBase[0], "Unconsumed random streams must not consume RNG draws");

        // Ordinary seeded Random behavior preserved
        Random uninstSeeded = new Random(424242L);
        List<Object> expectedSeeded = new ArrayList<>();
        expectedSeeded.add(uninstSeeded.nextInt());
        expectedSeeded.add(uninstSeeded.nextInt(99));
        expectedSeeded.add(uninstSeeded.nextLong());
        expectedSeeded.add(uninstSeeded.nextDouble());
        expectedSeeded.add(uninstSeeded.nextFloat());
        expectedSeeded.add(uninstSeeded.nextGaussian());
        expectedSeeded.add(uninstSeeded.nextBoolean());
        byte[] expBytes = new byte[10];
        uninstSeeded.nextBytes(expBytes);
        expectedSeeded.add(Arrays.toString(expBytes));
        expectedSeeded.add(Arrays.toString(uninstSeeded.ints(4, 1, 50).toArray()));
        expectedSeeded.add(Arrays.toString(uninstSeeded.longs(3).toArray()));
        expectedSeeded.add(Arrays.toString(uninstSeeded.doubles(3, 0.0, 10.0).toArray()));

        List<?>[] actualSeeded = new List[1];
        SessionResult seededRes = runSession(baseConfig(dir.resolve("ah01-seeded"), 123L), sched ->
                actualSeeded[0] = (List<?>) sampleSeeded.invoke(null));
        assertEquals("pass", seededRes.status, () -> describe(seededRes));
        assertEquals(expectedSeeded, actualSeeded[0], "Seeded Random must preserve JDK sequence");

        // Eager argument validation on stream creation
        SessionResult errRes = runSession(baseConfig(dir.resolve("ah01-err"), 124L), sched -> {
            ThreadLocalRandom tlr = ThreadLocalRandom.current();
            assertThrows(IllegalArgumentException.class, () -> RewindHooks.tlrInts(tlr, -1L));
            assertThrows(IllegalArgumentException.class, () -> RewindHooks.tlrInts(tlr, 5, 5));
            assertThrows(IllegalArgumentException.class, () -> RewindHooks.tlrLongs(tlr, -1L));
            assertThrows(IllegalArgumentException.class, () -> RewindHooks.tlrLongs(tlr, 10L, 5L));
            assertThrows(IllegalArgumentException.class, () -> RewindHooks.tlrDoubles(tlr, -1L));
            assertThrows(IllegalArgumentException.class, () -> RewindHooks.tlrDoubles(tlr, 1.0, 1.0));
            assertThrows(NullPointerException.class, () -> RewindHooks.tlrNextBytes(tlr, null));
        });
        assertEquals("pass", errRes.status, () -> describe(errRes));
    }

    // -------------------------------------------------------------------------
    // 2. AH-JVM-02: Scheduler identity thread sets avoid Thread.hashCode()/equals()
    // -------------------------------------------------------------------------

    @Test
    void schedulerThreadSetsUseIdentityWithoutInvokingThreadHashCodeOrEquals(@TempDir Path dir) throws Throwable {
        AtomicInteger hashOrEqualsCalls = new AtomicInteger(0);
        final class PoisonHashThread extends RewindThread {
            PoisonHashThread(Runnable r, String name) {
                super(r, name);
            }

            private boolean insideJdkGetAllStackTraces() {
                return StackWalker.getInstance().walk(s -> s.anyMatch(
                        f -> "java.lang.Thread".equals(f.getClassName())
                                && "getAllStackTraces".equals(f.getMethodName())));
            }

            @Override
            public int hashCode() {
                if (insideJdkGetAllStackTraces()) {
                    return System.identityHashCode(this);
                }
                hashOrEqualsCalls.incrementAndGet();
                throw new AssertionError("Thread.hashCode() must not be invoked by scheduler");
            }

            @Override
            public boolean equals(Object obj) {
                if (insideJdkGetAllStackTraces()) {
                    return this == obj;
                }
                hashOrEqualsCalls.incrementAndGet();
                throw new AssertionError("Thread.equals() must not be invoked by scheduler");
            }
        }

        // Case A: normal interrupt + thread exit path (pendingSchedulerInterruptThreads)
        SessionResult resA = runSession(baseConfig(dir.resolve("ah02-a"), 201L), sched -> {
            RewindCountDownLatch entered = new RewindCountDownLatch(1);
            RewindThread worker = new PoisonHashThread(() -> {
                entered.countDown();
                try {
                    RewindHooks.threadSleep(5_000L, "AH02.java", 1);
                } catch (InterruptedException ignored) {
                }
            }, "poison-a");
            worker.start();
            assertTrue(entered.await(2L, TimeUnit.SECONDS));
            RewindHooks.threadSleep(10L, "AH02.java", 2);
            RewindHooks.threadInterrupt(worker);
            RewindHooks.threadJoin(worker, "AH02.java", 3);
        });
        assertEquals("pass", resA.status, () -> describe(resA));
        assertEquals(0, hashOrEqualsCalls.get());

        // Case B: abort supervisor interrupt & detached lock holders (abortInterruptedThreads / detachedHoldEnders)
        SessionConfig cfgB = baseConfig(dir.resolve("ah02-b"), 202L);
        cfgB.maxSteps = 12L;
        cfgB.abortUnwindMs = 2_000L;
        RewindScheduler schedB = RewindScheduler.startSession(cfgB);
        RewindReentrantLock heldLock = new RewindReentrantLock();
        CountDownLatch releaseNative = new CountDownLatch(1);
        RewindThread stuckWorker = new PoisonHashThread(() -> {
            heldLock.lock();
            try {
                try {
                    for (int i = 0; i < 100; i++) {
                        RewindHooks.onStep("AH02Worker", "AH02.java", 100 + i, "line");
                    }
                } catch (RewindAbortError expected) {
                    try {
                        releaseNative.await(5L, TimeUnit.SECONDS);
                    } catch (InterruptedException e) {
                        Thread.currentThread().interrupt();
                    }
                }
            } finally {
                if (heldLock.isHeldByCurrentThread()) {
                    heldLock.unlock();
                }
            }
        }, "poison-b");
        Throwable endErr = null;
        try {
            stuckWorker.start();
            try {
                for (int i = 0; i < 100; i++) {
                    RewindHooks.onStep("AH02", "AH02.java", 10 + i, "line");
                }
            } catch (RewindAbortError abortErr) {
                endErr = abortErr;
            }
            assertNotNull(endErr, "Expected maxSteps RewindAbortError");
            // Wait until abort supervisor reaches phase 3 and interrupts stuckWorker (PoisonHashThread)
            Field phaseField = RewindScheduler.class.getDeclaredField("abortSupervisorPhase");
            phaseField.setAccessible(true);
            long deadlineNs = System.nanoTime() + TimeUnit.SECONDS.toNanos(5L);
            while (phaseField.getInt(schedB) < 3 && System.nanoTime() < deadlineNs) {
                try {
                    Thread.sleep(10L);
                } catch (InterruptedException ignored) {
                    Thread.currentThread().interrupt();
                }
            }
            assertEquals(3, phaseField.getInt(schedB), "Expected abort supervisor phase 3");
        } finally {
            SessionResult resB = schedB.endSession(endErr);
            assertNotNull(resB);
            releaseNative.countDown();
            stuckWorker.join(5_000L);
        }
        // Also exercise detachedWaitWarned with an Object whose hashCode throws
        Object poisonLockObj = new Object() {
            @Override
            public int hashCode() {
                hashOrEqualsCalls.incrementAndGet();
                throw new AssertionError("Object.hashCode() must not be invoked");
            }
        };
        assertTrue(schedB.markDetachedWaitExpired(poisonLockObj));
        assertFalse(schedB.markDetachedWaitExpired(poisonLockObj));
        assertTrue(schedB.isDetachedLockFreeAfterFinish(heldLock) || !stuckWorker.isAlive());
        assertEquals(0, hashOrEqualsCalls.get());
    }

    // -------------------------------------------------------------------------
    // 3. AH-JVM-03: newThreadPerTaskExecutor binds task to its newly created thread
    // -------------------------------------------------------------------------

    @Test
    void threadPerTaskExecutorBindsInheritableThreadLocalAndHbClockToSubmittedThread(@TempDir Path dir)
            throws Throwable {
        InheritableThreadLocal<String> itl = new InheritableThreadLocal<>();
        for (long seed = 1; seed <= 12; seed++) {
            Path runDir = dir.resolve("ah03-race-" + seed);
            SessionConfig cfg = baseConfig(runDir, seed);
            cfg.detectRaces = true;
            Object targetS2 = new Object();
            Object targetRace = new Object();
            SessionResult res = runSession(cfg, sched -> {
                ExecutorService ex = RewindHooks.newThreadPerTaskExecutor(RewindHooks.defaultThreadFactory());
                final int[] sharedFromS2 = new int[] {0};
                AtomicReference<String> seenByA = new AtomicReference<>();
                AtomicReference<String> seenByB = new AtomicReference<>();
                RewindCountDownLatch s1Submitted = new RewindCountDownLatch(1);
                AtomicBoolean s2WroteAndSubmitted = new AtomicBoolean(false);

                RewindThread s1 = new RewindThread(() -> {
                    itl.set("from-S1");
                    Future<?> fa = ex.submit(() -> {
                        seenByA.set(itl.get());
                        while (!s2WroteAndSubmitted.get()) {
                            RewindHooks.threadYield("AH03.java", 50);
                        }
                        // Unsynchronized read of targetRace written by S2: S1 has NO HB from S2!
                        // If worker B ever ran task A, this would falsely inherit S2's thread-start HB clock.
                        RewindHooks.onFieldAccess(targetRace, "pkg/AH03", "raceVal", false, false, "AH03.java", 2);
                        int v = sharedFromS2[0];
                        if (v < 0) {
                            throw new AssertionError();
                        }
                    });
                    s1Submitted.countDown();
                    try {
                        fa.get();
                    } catch (Exception e) {
                        throw new RuntimeException(e);
                    }
                }, "submitter-1");

                RewindThread s2 = new RewindThread(() -> {
                    try {
                        s1Submitted.await();
                    } catch (InterruptedException e) {
                        Thread.currentThread().interrupt();
                    }
                    itl.set("from-S2");
                    sharedFromS2[0] = 42;
                    RewindHooks.onFieldAccess(targetS2, "pkg/AH03", "s2Val", true, false, "AH03.java", 1);
                    RewindHooks.onFieldAccess(targetRace, "pkg/AH03", "raceVal", true, false, "AH03.java", 1);
                    Future<?> fb = ex.submit(() -> {
                        seenByB.set(itl.get());
                        assertEquals(42, sharedFromS2[0]);
                        RewindHooks.onFieldAccess(targetS2, "pkg/AH03", "s2Val", false, false, "AH03.java", 2);
                    });
                    s2WroteAndSubmitted.set(true);
                    try {
                        fb.get();
                    } catch (Exception e) {
                        throw new RuntimeException(e);
                    }
                }, "submitter-2");

                s1.start();
                s2.start();
                RewindHooks.threadJoin(s1, "AH03.java", 1);
                RewindHooks.threadJoin(s2, "AH03.java", 2);
                assertEquals("from-S1", seenByA.get(), "Task A must see S1's InheritableThreadLocal");
                assertEquals("from-S2", seenByB.get(), "Task B must see S2's InheritableThreadLocal");

                ex.shutdown();
                assertTrue(ex.awaitTermination(5L, TimeUnit.SECONDS));
            });
            assertEquals("pass", res.status, () -> describe(res));
            List<CanonicalEvent> events = readEvents(runDir);
            assertFalse(hasDataRaceOn(events, "pkg.AH03#s2Val"),
                    "Task B must inherit S2's submit/start HB clock");
            assertTrue(hasDataRaceOn(events, "pkg.AH03#raceVal"),
                    "Task A must NOT steal S2's thread-start HB clock (seed=" + seed + ")");
        }

        // Also check newVirtualThreadPerTaskExecutor preserves per-submission ITL binding and null ThreadFactory rejection
        SessionResult vtRes = runSession(baseConfig(dir.resolve("ah03-vt"), 77L), sched -> {
            ExecutorService vtEx = RewindHooks.newVirtualThreadPerTaskExecutor();
            itl.set("vt-alpha");
            Future<String> f1 = vtEx.submit(itl::get);
            itl.set("vt-beta");
            Future<String> f2 = vtEx.submit(itl::get);
            assertEquals("vt-alpha", f1.get());
            assertEquals("vt-beta", f2.get());
            vtEx.shutdown();
            assertTrue(vtEx.awaitTermination(5L, TimeUnit.SECONDS));

            ExecutorService nullFactoryEx = RewindHooks.newThreadPerTaskExecutor(r -> null);
            assertThrows(RejectedExecutionException.class, () -> nullFactoryEx.execute(() -> {}));
            assertEquals(0, ((RewindExecutor) nullFactoryEx).getPoolSize());
            assertEquals(0L, ((RewindExecutor) nullFactoryEx).getTaskCount());
            nullFactoryEx.shutdown();
            assertTrue(nullFactoryEx.awaitTermination(5L, TimeUnit.SECONDS));
        });
        assertEquals("pass", vtRes.status, () -> describe(vtRes));
    }

    // -------------------------------------------------------------------------
    // 4. AH-JVM-04: JUnit Extension separates overloaded methods from ()
    // -------------------------------------------------------------------------

    @ExtendWith(RewindExtension.class)
    public static class OverloadedJ5Target {
        static final List<String> TAGS = Collections.synchronizedList(new ArrayList<>());

        @Test
        public void sameName() {
            if (!"true".equals(System.getProperty("rewind.active"))) {
                return;
            }
            TAGS.add("no-arg");
            RewindHooks.onObservationPoint("overload:none", "OverloadedJ5Target.java", 1);
        }

        @Test
        public void sameName(TestInfo info) {
            if (!"true".equals(System.getProperty("rewind.active"))) {
                return;
            }
            TAGS.add("with-testinfo");
            RewindHooks.onObservationPoint("overload:testinfo", "OverloadedJ5Target.java", 2);
        }
    }

    @Test
    void junitExtensionDistinguishesOverloadedTestMethodsWithParametersFromNoArg(@TempDir Path dir) throws Exception {
        String prevActive = System.getProperty("rewind.active");
        String prevStoreDir = System.getProperty("rewind.storeDir");
        String prevSeed = System.getProperty("rewind.seed");
        String prevSeeds = System.getProperty("rewind.seeds");
        String prevStepCost = System.getProperty("rewind.stepCostNs");
        try {
            Path storeDir = dir.resolve("j5-overloaded");
            OverloadedJ5Target.TAGS.clear();
            System.setProperty("rewind.active", "true");
            System.setProperty("rewind.storeDir", storeDir.toString());
            System.setProperty("rewind.seed", "0");
            System.setProperty("rewind.seeds", "1");
            System.setProperty("rewind.stepCostNs", "1000");

            LauncherDiscoveryRequest req = LauncherDiscoveryRequestBuilder.request()
                    .selectors(DiscoverySelectors.selectClass(OverloadedJ5Target.class))
                    .build();
            Launcher launcher = LauncherFactory.create();
            List<Throwable> errors = new ArrayList<>();
            launcher.registerTestExecutionListeners(new TestExecutionListener() {
                @Override
                public void executionFinished(TestIdentifier id, TestExecutionResult result) {
                    if (result.getStatus() == TestExecutionResult.Status.FAILED
                            && result.getThrowable().isPresent()) {
                        errors.add(result.getThrowable().get());
                    }
                }
            });
            launcher.execute(req);
            assertTrue(errors.isEmpty(), "Unexpected JUnit failures: " + errors);
            assertEquals(Set.of("no-arg", "with-testinfo"), new HashSet<>(OverloadedJ5Target.TAGS));

            List<Path> runDirs = new ArrayList<>();
            try (var stream = Files.list(storeDir)) {
                stream.filter(Files::isDirectory).forEach(runDirs::add);
            }
            assertEquals(2, runDirs.size(), "Overloaded methods must have distinct run directories: " + runDirs);

            boolean sawLegacy = false;
            boolean sawHashed = false;
            for (Path runDir : runDirs) {
                String name = runDir.getFileName().toString();
                assertTrue(Files.isRegularFile(runDir.resolve("schedule.bin")));
                assertTrue(Files.size(runDir.resolve("schedule.bin")) >= 16L);
                if (name.endsWith("_sameName_seed0")) {
                    sawLegacy = true;
                } else if (name.contains("_sameName_u") && name.endsWith("_seed0")) {
                    sawHashed = true;
                }
            }
            assertTrue(sawLegacy, "No-arg sameName() must keep legacy unparameterized slug: " + runDirs);
            assertTrue(sawHashed, "Overloaded sameName(TestInfo) must get uniqueId hash slug: " + runDirs);
        } finally {
            restoreProp("rewind.active", prevActive);
            restoreProp("rewind.storeDir", prevStoreDir);
            restoreProp("rewind.seed", prevSeed);
            restoreProp("rewind.seeds", prevSeeds);
            restoreProp("rewind.stepCostNs", prevStepCost);
        }
    }

    // -------------------------------------------------------------------------
    // 5. AH-JVM-05: Session-scoped default RewindThread and RewindTimer names
    // -------------------------------------------------------------------------

    @Test
    void sessionScopedDefaultThreadAndTimerNamesRemainDeterministicAcrossSessions(@TempDir Path dir)
            throws Throwable {
        List<List<String>> recordedNames = new ArrayList<>();
        for (int sessionIdx = 0; sessionIdx < 2; sessionIdx++) {
            if (sessionIdx == 1) {
                // Create unmanaged threads and timers between sessions to prove JVM-global drift is isolated
                for (int k = 0; k < 5; k++) {
                    new RewindThread();
                    new RewindThread(() -> {});
                    RewindTimer outside = new RewindTimer();
                    outside.cancel();
                }
            }
            List<String> names = new ArrayList<>();
            SessionResult res = runSession(baseConfig(dir.resolve("ah05-" + sessionIdx), 501L), sched -> {
                Thread t0 = new RewindThread();
                Thread t1 = new RewindThread(() -> {});
                Thread t2 = new RewindThread(Thread.currentThread().getThreadGroup(), () -> {});
                Thread tExplicit = new RewindThread("explicit-thread-name");
                names.add(t0.getName());
                names.add(t1.getName());
                names.add(t2.getName());
                names.add(tExplicit.getName());

                RewindTimer timer0 = new RewindTimer();
                RewindTimer timer1 = new RewindTimer(true);
                RewindTimer timerExplicit = new RewindTimer("explicit-timer-name");
                List<String> workerNames = new ArrayList<>();
                RewindCountDownLatch latches = new RewindCountDownLatch(3);
                timer0.schedule(new TimerTask() {
                    @Override public void run() {
                        workerNames.add("0:" + Thread.currentThread().getName());
                        latches.countDown();
                    }
                }, 0L);
                timer1.schedule(new TimerTask() {
                    @Override public void run() {
                        workerNames.add("1:" + Thread.currentThread().getName());
                        latches.countDown();
                    }
                }, 0L);
                timerExplicit.schedule(new TimerTask() {
                    @Override public void run() {
                        workerNames.add("2:" + Thread.currentThread().getName());
                        latches.countDown();
                    }
                }, 0L);
                assertTrue(latches.await(5L, TimeUnit.SECONDS));
                timer0.cancel();
                timer1.cancel();
                timerExplicit.cancel();
                Collections.sort(workerNames);
                names.addAll(workerNames);
            });
            assertEquals("pass", res.status, () -> describe(res));
            recordedNames.add(names);
        }
        assertEquals(recordedNames.get(0), recordedNames.get(1),
                "Default Thread-N and Timer-N names must match identically across replay sessions");
        assertEquals(List.of(
                "Thread-0", "Thread-1", "Thread-2", "explicit-thread-name",
                "0:Timer-0", "1:Timer-1", "2:explicit-timer-name"
        ), recordedNames.get(0));
    }

    // -------------------------------------------------------------------------
    // 6. AH-JVM-06: Roll back queue entry & timer accounting when ThreadFactory.newThread() fails
    // -------------------------------------------------------------------------

    @Test
    void workerCreationFailureRollsBackExactQueueEntryAndTimerAccounting(@TempDir Path dir) throws Throwable {
        SessionResult res = runSession(baseConfig(dir.resolve("ah06"), 601L), sched -> {
            // (a) Single-thread executor via RewindHooks.newSingleThreadExecutor(tf)
            AtomicBoolean shouldThrow = new AtomicBoolean(true);
            ThreadFactory flakyFactory = r -> {
                if (shouldThrow.get()) {
                    throw new IllegalStateException("newThread failed");
                }
                return new RewindThread(r, "ah06-single");
            };
            ExecutorService single = RewindHooks.newSingleThreadExecutor(flakyFactory);
            AtomicInteger task1Ran = new AtomicInteger(0);
            AtomicInteger task2Ran = new AtomicInteger(0);
            try {
                assertThrows(IllegalStateException.class, () -> single.execute(task1Ran::incrementAndGet));
                shouldThrow.set(false);
                RewindCountDownLatch done = new RewindCountDownLatch(1);
                single.execute(() -> {
                    task2Ran.incrementAndGet();
                    done.countDown();
                });
                assertTrue(done.await(5L, TimeUnit.SECONDS));
                assertEquals(0, task1Ran.get(), "Failed submission task1 must not run on subsequent retry");
                assertEquals(1, task2Ran.get());
            } finally {
                single.shutdown();
                assertTrue(single.awaitTermination(5L, TimeUnit.SECONDS));
            }

            // (b) Delayed scheduled task rolls back both queue entry and pendingVirtualTimers
            shouldThrow.set(true);
            RewindScheduledThreadPoolExecutor stpe = new RewindScheduledThreadPoolExecutor(1, flakyFactory);
            AtomicInteger delayedTask1Ran = new AtomicInteger(0);
            AtomicInteger delayedTask2Ran = new AtomicInteger(0);
            try {
                assertThrows(IllegalStateException.class,
                        () -> stpe.schedule(delayedTask1Ran::incrementAndGet, 50L, TimeUnit.MILLISECONDS));
                assertFalse(sched.hasPendingVirtualTimers(),
                        "Pending virtual timer count must roll back on newThread() failure");
                assertEquals(0, ((RewindExecutor) getDelegate(stpe)).getQueuedTaskCount());

                shouldThrow.set(false);
                ScheduledFuture<?> f2 = stpe.schedule(delayedTask2Ran::incrementAndGet, 10L, TimeUnit.MILLISECONDS);
                f2.get(5L, TimeUnit.SECONDS);
                assertEquals(0, delayedTask1Ran.get(), "Failed delayed task1 must not run on retry");
                assertEquals(1, delayedTask2Ran.get());
            } finally {
                stpe.shutdown();
                assertTrue(stpe.awaitTermination(5L, TimeUnit.SECONDS));
            }
        });
        assertEquals("pass", res.status, () -> describe(res));
    }

    private static Object getDelegate(RewindScheduledThreadPoolExecutor stpe) throws Exception {
        Field f = RewindScheduledThreadPoolExecutor.class.getDeclaredField("delegate");
        f.setAccessible(true);
        return f.get(stpe);
    }

    // -------------------------------------------------------------------------
    // 7. AH-JVM-07: Executor worker list removal/membership uses Thread identity (==)
    // -------------------------------------------------------------------------

    @Test
    void executorWorkerListsUseThreadIdentityRatherThanEquals(@TempDir Path dir) throws Throwable {
        final class EqualAllThread extends RewindThread {
            EqualAllThread(Runnable r, String name) {
                super(r, name);
            }

            @Override
            public boolean equals(Object obj) {
                return obj instanceof Thread;
            }

            @Override
            public int hashCode() {
                return 7;
            }
        }

        SessionResult res = runSession(baseConfig(dir.resolve("ah07"), 701L), sched -> {
            ThreadFactory eqFactory = r -> new EqualAllThread(r, "eq-worker");
            Method setMaxPoolSize = RewindExecutor.class.getDeclaredMethod("setMaxPoolSize", int.class);
            setMaxPoolSize.setAccessible(true);
            Method beginJoin = RewindExecutor.class.getDeclaredMethod("beginJoinBlock");
            beginJoin.setAccessible(true);
            Method endJoin = RewindExecutor.class.getDeclaredMethod("endJoinBlock");
            endJoin.setAccessible(true);

            // (a) RewindExecutor: w1 exits while w2 stays active and owns beginJoinBlock()
            RewindExecutor exec = new RewindExecutor(2, eqFactory);
            try {
                RewindCountDownLatch w1Started = new RewindCountDownLatch(1);
                RewindCountDownLatch w2Started = new RewindCountDownLatch(1);
                RewindCountDownLatch releaseW2 = new RewindCountDownLatch(1);
                AtomicBoolean w2IsWorker = new AtomicBoolean(false);
                exec.execute(() -> {
                    w1Started.countDown();
                    throw new RuntimeException("w1-abrupt-exit");
                });
                assertTrue(w1Started.await(5L, TimeUnit.SECONDS));
                exec.execute(() -> {
                    w2Started.countDown();
                    try {
                        releaseW2.await();
                    } catch (InterruptedException ignored) {
                    }
                });
                assertTrue(w2Started.await(5L, TimeUnit.SECONDS));
                setMaxPoolSize.invoke(exec, 1);
                // Force w1 exit vs w2 membership check via shutdownNow() / beginJoinBlock
                RewindCountDownLatch checkDone = new RewindCountDownLatch(1);
                RewindExecutor exec2 = new RewindExecutor(2, eqFactory);
                RewindCountDownLatch bothStarted = new RewindCountDownLatch(2);
                RewindCountDownLatch letFirstExit = new RewindCountDownLatch(1);
                RewindCountDownLatch keepSecond = new RewindCountDownLatch(1);
                exec2.execute(() -> {
                    bothStarted.countDown();
                    try {
                        letFirstExit.await();
                    } catch (InterruptedException ignored) {
                    }
                });
                exec2.execute(() -> {
                    bothStarted.countDown();
                    try {
                        keepSecond.await();
                    } catch (InterruptedException ignored) {
                    }
                    try {
                        boolean joined = (Boolean) beginJoin.invoke(exec2);
                        w2IsWorker.set(joined);
                        if (joined) {
                            endJoin.invoke(exec2);
                        }
                    } catch (Exception e) {
                        throw new RuntimeException(e);
                    }
                    checkDone.countDown();
                });
                assertTrue(bothStarted.await(5L, TimeUnit.SECONDS));
                setMaxPoolSize.invoke(exec2, 1);
                letFirstExit.countDown();
                RewindHooks.threadSleep(10L, "AH07.java", 1);
                keepSecond.countDown();
                assertTrue(checkDone.await(5L, TimeUnit.SECONDS));
                assertTrue(w2IsWorker.get(), "Surviving worker must still be recognized by identity in workers list");
                exec2.shutdown();
                assertTrue(exec2.awaitTermination(5L, TimeUnit.SECONDS));
                assertEquals(0, exec2.getPoolSize());
                releaseW2.countDown();
            } finally {
                exec.shutdownNow();
                assertTrue(exec.awaitTermination(5L, TimeUnit.SECONDS));
            }

            // (b) RewindThreadPoolExecutor with equal-to-all threads
            RewindThreadPoolExecutor tpe = new RewindThreadPoolExecutor(
                    2, 2, 1L, TimeUnit.MILLISECONDS, new RewindLinkedBlockingQueue<>(), eqFactory);
            try {
                RewindCountDownLatch t1Entered = new RewindCountDownLatch(1);
                RewindCountDownLatch t2Entered = new RewindCountDownLatch(1);
                RewindCountDownLatch allowExit = new RewindCountDownLatch(1);
                tpe.execute(() -> {
                    t1Entered.countDown();
                    throw new RuntimeException("tpe-exit");
                });
                assertTrue(t1Entered.await(5L, TimeUnit.SECONDS));
                tpe.execute(() -> {
                    t2Entered.countDown();
                    try {
                        allowExit.await();
                    } catch (InterruptedException e) {
                        Thread.currentThread().interrupt();
                    }
                });
                assertTrue(t2Entered.await(5L, TimeUnit.SECONDS));
                tpe.setCorePoolSize(1);
                allowExit.countDown();
                tpe.shutdown();
                assertTrue(tpe.awaitTermination(5L, TimeUnit.SECONDS));
                assertEquals(0, tpe.getPoolSize());
                assertTrue(tpe.isTerminated());
            } finally {
                tpe.shutdownNow();
            }
        });
        assertEquals("pass", res.status, () -> describe(res));
    }

    // -------------------------------------------------------------------------
    // 8. AH-JVM-08: TimerEntry does not hold monitor during future.cancel(false)
    // -------------------------------------------------------------------------

    @Test
    void timerEntryReleasesMonitorBeforeCallingFutureCancel(@TempDir Path dir) throws Throwable {
        Class<?> entryCls = Class.forName("dev.rewind.rt.RewindTimer$TimerEntry");
        var ctor = entryCls.getDeclaredConstructor(long.class, long.class);
        ctor.setAccessible(true);
        Method setFuture = entryCls.getDeclaredMethod("setFuture", ScheduledFuture.class);
        setFuture.setAccessible(true);
        Method cancelFromTask = entryCls.getDeclaredMethod("cancelFromTask");
        cancelFromTask.setAccessible(true);
        Method cancelFromTimer = entryCls.getDeclaredMethod("cancelFromTimer");
        cancelFromTimer.setAccessible(true);

        AtomicInteger holdsLockViolations = new AtomicInteger(0);
        AtomicInteger cancelsObserved = new AtomicInteger(0);

        java.util.function.Function<Object, ScheduledFuture<?>> probeFuture = entry -> new ScheduledFuture<Object>() {
            @Override public long getDelay(TimeUnit unit) { return 0; }
            @Override public int compareTo(Delayed o) { return 0; }
            @Override public boolean cancel(boolean mayInterruptIfRunning) {
                cancelsObserved.incrementAndGet();
                if (Thread.holdsLock(entry)) {
                    holdsLockViolations.incrementAndGet();
                }
                return true;
            }
            @Override public boolean isCancelled() { return false; }
            @Override public boolean isDone() { return false; }
            @Override public Object get() { return null; }
            @Override public Object get(long timeout, TimeUnit unit) { return null; }
        };

        // 1) cancelFromTask releases monitor before cancel()
        Object e1 = ctor.newInstance(100L, 0L);
        setFuture.invoke(e1, probeFuture.apply(e1));
        assertTrue((Boolean) cancelFromTask.invoke(e1));

        // 2) cancelFromTimer releases monitor before cancel()
        Object e2 = ctor.newInstance(100L, 0L);
        setFuture.invoke(e2, probeFuture.apply(e2));
        cancelFromTimer.invoke(e2);

        // 3) setFuture after already cancelled releases monitor before cancel()
        Object e3 = ctor.newInstance(100L, 0L);
        assertTrue((Boolean) cancelFromTask.invoke(e3));
        setFuture.invoke(e3, probeFuture.apply(e3));

        assertEquals(3, cancelsObserved.get());
        assertEquals(0, holdsLockViolations.get(),
                "TimerEntry monitor must never be held across future.cancel(false)");

        // 4) Concurrent cancel race under RewindScheduler produces zero unmanaged monitor stalls
        SessionResult res = runSession(baseConfig(dir.resolve("ah08"), 801L), sched -> {
            RewindTimer timer = new RewindTimer();
            for (int i = 0; i < 20; i++) {
                TimerTask task = new TimerTask() {
                    @Override public void run() {}
                };
                timer.schedule(task, 50L);
                RewindThread canceller = new RewindThread(() -> RewindHooks.timerTaskCancel(task), "c-" + i);
                canceller.start();
                RewindHooks.threadYield("AH08.java", i);
                RewindHooks.timerTaskCancel(task);
                RewindHooks.threadJoin(canceller, "AH08.java", i + 100);
            }
            timer.cancel();
        });
        assertEquals("pass", res.status, () -> describe(res));
    }

    // -------------------------------------------------------------------------
    // 9. AH-JVM-09: TimerTask.cancel() before scheduling is recorded
    // -------------------------------------------------------------------------

    @Test
    void timerTaskCancelledBeforeSchedulingIsRejectedByRewindTimer(@TempDir Path dir) throws Throwable {
        SessionResult res = runSession(baseConfig(dir.resolve("ah09"), 901L), sched -> {
            RewindTimer timer = new RewindTimer();
            try {
                AtomicInteger runs = new AtomicInteger(0);
                TimerTask task = new TimerTask() {
                    @Override
                    public void run() {
                        runs.incrementAndGet();
                    }
                };
                assertFalse(RewindHooks.timerTaskCancel(task));
                assertFalse(RewindHooks.timerTaskCancel(task));
                assertEquals(0L, RewindHooks.timerTaskScheduledExecutionTime(task));
                assertThrows(IllegalStateException.class, () -> timer.schedule(task, 0L));
                assertThrows(IllegalStateException.class, () -> timer.schedule(task, 0L, 10L));
                assertThrows(IllegalStateException.class, () -> timer.scheduleAtFixedRate(task, 0L, 10L));
                RewindHooks.threadSleep(20L, "AH09.java", 1);
                assertEquals(0, runs.get(), "Pre-cancelled TimerTask must never run");
            } finally {
                timer.cancel();
            }
        });
        assertEquals("pass", res.status, () -> describe(res));
    }

    // -------------------------------------------------------------------------
    // 10. AH-JVM-10: Fixed-delay Timer.schedule measures from firing time
    // -------------------------------------------------------------------------

    @Test
    void timerFixedDelayScheduleMeasuresFromFiringTimeAndEnqueuesOverdueImmediately(@TempDir Path dir)
            throws Throwable {
        SessionResult res = runSession(baseConfig(dir.resolve("ah10"), 1001L), sched -> {
            RewindTimer timer = new RewindTimer();
            List<Long> fireTimesMs = Collections.synchronizedList(new ArrayList<>());
            RewindCountDownLatch done = new RewindCountDownLatch(1);
            try {
                long t0 = sched.getVirtualTimeNs() / 1_000_000L;
                timer.schedule(new TimerTask() {
                    int count = 0;

                    @Override
                    public void run() {
                        count++;
                        fireTimesMs.add((sched.getVirtualTimeNs() / 1_000_000L) - t0);
                        try {
                            if (count == 1) {
                                // 40ms work within 100ms period -> next firing at ~100ms, NOT ~140ms
                                RewindHooks.threadSleep(40L, "AH10.java", 1);
                            } else if (count == 2) {
                                // 150ms work > 100ms period -> next firing immediately at ~250ms, NOT ~350ms
                                RewindHooks.threadSleep(150L, "AH10.java", 2);
                            } else if (count == 4) {
                                RewindHooks.timerTaskCancel(this);
                                done.countDown();
                            }
                        } catch (InterruptedException e) {
                            Thread.currentThread().interrupt();
                        }
                    }
                }, 0L, 100L);
                assertTrue(done.await(10L, TimeUnit.SECONDS));
            } finally {
                timer.cancel();
            }
            assertEquals(4, fireTimesMs.size(), "Expected 4 firings: " + fireTimesMs);
            assertEquals(0L, fireTimesMs.get(0));
            assertTrue(fireTimesMs.get(1) >= 95L && fireTimesMs.get(1) <= 110L,
                    "2nd firing must be at firingTime+period (~100ms), not completion+period (140ms): " + fireTimesMs);
            long run3Delta = fireTimesMs.get(2) - fireTimesMs.get(1);
            assertTrue(run3Delta >= 145L && run3Delta <= 165L,
                    "Overdue 3rd firing must enqueue immediately upon 150ms run completion: " + fireTimesMs);
            long run4Delta = fireTimesMs.get(3) - fireTimesMs.get(2);
            assertTrue(run4Delta >= 95L && run4Delta <= 110L,
                    "4th firing must be 100ms after 3rd firing time (fixed-delay, no catch-up): " + fireTimesMs);
        });
        assertEquals("pass", res.status, () -> describe(res));
    }

    // -------------------------------------------------------------------------
    // 11. AH-JVM-11: scheduleAtFixedRate(pastDate) performs overdue catch-up runs
    // -------------------------------------------------------------------------

    @Test
    void timerScheduleAtFixedRateWithPastDateExecutesOverdueCatchUpRuns(@TempDir Path dir) throws Throwable {
        SessionResult res = runSession(baseConfig(dir.resolve("ah11"), 1101L), sched -> {
            RewindTimer timer = new RewindTimer();
            List<Long> scheduledExecs = Collections.synchronizedList(new ArrayList<>());
            List<Long> virtualFireMs = Collections.synchronizedList(new ArrayList<>());
            RewindCountDownLatch done = new RewindCountDownLatch(1);
            long baseMs = RewindHooks.currentTimeMillis();
            long pastMs = baseMs - 250L;
            long startVirtualMs = sched.getVirtualTimeNs() / 1_000_000L;
            try {
                timer.scheduleAtFixedRate(new TimerTask() {
                    @Override
                    public void run() {
                        scheduledExecs.add(RewindHooks.timerTaskScheduledExecutionTime(this));
                        virtualFireMs.add((sched.getVirtualTimeNs() / 1_000_000L) - startVirtualMs);
                        if (scheduledExecs.size() >= 5) {
                            RewindHooks.timerTaskCancel(this);
                            done.countDown();
                        }
                    }
                }, new Date(pastMs), 100L);
                assertTrue(done.await(10L, TimeUnit.SECONDS));
            } finally {
                timer.cancel();
            }
            assertEquals(List.of(pastMs, pastMs + 100L, pastMs + 200L, pastMs + 300L, pastMs + 400L),
                    scheduledExecs, "Fixed-rate pastDate must advance scheduledExecutionTime by period");
            // First 3 executions (pastMs, pastMs+100, pastMs+200) are <= baseMs so they fire immediately (~0ms)
            assertTrue(virtualFireMs.get(0) <= 5L && virtualFireMs.get(1) <= 5L && virtualFireMs.get(2) <= 5L,
                    "Overdue catch-up runs must fire immediately without sleeping: " + virtualFireMs);
            assertTrue(virtualFireMs.get(3) >= 45L && virtualFireMs.get(3) <= 60L,
                    "4th run must fire at +50ms: " + virtualFireMs);
            assertTrue(virtualFireMs.get(4) >= 145L && virtualFireMs.get(4) <= 160L,
                    "5th run must fire at +150ms: " + virtualFireMs);
        });
        assertEquals("pass", res.status, () -> describe(res));
    }

    // -------------------------------------------------------------------------
    // 12. AH-JVM-12: Uncaught TimerTask exceptions terminate timer & notify UEH
    // -------------------------------------------------------------------------

    @Test
    void uncaughtTimerTaskExceptionTerminatesTimerCancelsPendingAndDispatchesToUeh(@TempDir Path dir)
            throws Throwable {
        Thread.UncaughtExceptionHandler prevDefault = Thread.getDefaultUncaughtExceptionHandler();
        RewindCountDownLatch uehCalled = new RewindCountDownLatch(1);
        AtomicReference<Thread> uehThread = new AtomicReference<>();
        AtomicReference<Throwable> uehErr = new AtomicReference<>();
        Thread.setDefaultUncaughtExceptionHandler((t, e) -> {
            uehThread.set(t);
            uehErr.set(e);
            uehCalled.countDown();
        });
        try {
            SessionResult res = runSession(baseConfig(dir.resolve("ah12-ueh"), 1201L), sched -> {
                RewindTimer timer = new RewindTimer("ah12-timer");
                AtomicInteger pendingRan = new AtomicInteger(0);
                // Schedule pending task first at 50ms, then throwing task at 10ms
                timer.schedule(new TimerTask() {
                    @Override
                    public void run() {
                        pendingRan.incrementAndGet();
                    }
                }, 50L);
                timer.schedule(new TimerTask() {
                    @Override
                    public void run() {
                        throw new IllegalStateException("ah12-boom");
                    }
                }, 10L);

                assertTrue(uehCalled.await(5L, TimeUnit.SECONDS), "UncaughtExceptionHandler must be notified");
                assertNotNull(uehThread.get());
                assertEquals("ah12-timer", uehThread.get().getName());
                assertInstanceOf(IllegalStateException.class, uehErr.get());
                assertEquals("ah12-boom", uehErr.get().getMessage());

                RewindHooks.threadSleep(100L, "AH12.java", 1);
                assertEquals(0, pendingRan.get(), "Pending timer task must be cancelled after uncaught exception");
                assertThrows(IllegalStateException.class, () -> timer.schedule(new TimerTask() {
                    @Override public void run() {}
                }, 0L), "Terminated timer must reject new schedules");
            });
            assertEquals("pass", res.status, () -> describe(res));
        } finally {
            Thread.setDefaultUncaughtExceptionHandler(prevDefault);
        }

        // RewindAbortError thrown inside TimerTask must NOT be treated as user uncaught exception
        AtomicInteger abortUehCalls = new AtomicInteger(0);
        Thread.setDefaultUncaughtExceptionHandler((t, e) -> abortUehCalls.incrementAndGet());
        try {
            SessionConfig cfg = baseConfig(dir.resolve("ah12-abort"), 1202L);
            RewindScheduler sched = RewindScheduler.startSession(cfg);
            RewindTimer timer = new RewindTimer("ah12-abort-timer");
            RewindCountDownLatch abortThrown = new RewindCountDownLatch(1);
            timer.schedule(new TimerTask() {
                @Override
                public void run() {
                    abortThrown.countDown();
                    throw new RewindAbortError("test", "unwind");
                }
            }, 0L);
            assertTrue(abortThrown.await(5L, TimeUnit.SECONDS));
            RewindHooks.threadSleep(10L, "AH12.java", 2);
            timer.cancel();
            sched.endSession(null);
            assertEquals(0, abortUehCalls.get(), "RewindAbortError must not trigger UncaughtExceptionHandler");
        } finally {
            Thread.setDefaultUncaughtExceptionHandler(prevDefault);
        }
    }

    // -------------------------------------------------------------------------
    // 13. AH-JVM-13: TIMER_TASKS / TimerEntry / future release TimerTask for GC
    // -------------------------------------------------------------------------

    @Test
    void timerTaskReferencesAreReleasedAfterCompletionAndCancellation(@TempDir Path dir) throws Throwable {
        SessionResult res = runSession(baseConfig(dir.resolve("ah13"), 1301L), sched -> {
            RewindTimer timer1 = new RewindTimer("ah13-t1");
            RewindTimer timer2 = new RewindTimer("ah13-t2");
            try {
                RewindCountDownLatch done = new RewindCountDownLatch(1);
                WeakReference<TimerTask> completedRef = scheduleOneShotAndDropRef(timer1, done);
                assertTrue(done.await(5L, TimeUnit.SECONDS));
                RewindHooks.threadSleep(5L, "AH13.java", 1);

                WeakReference<TimerTask> cancelledTaskRef = scheduleDelayedCancelTaskAndDropRef(timer1);
                WeakReference<TimerTask> cancelledTimerTaskRef = scheduleDelayedCancelTimerAndDropRef(timer2);

                // Force GC while session, RewindHooks.TIMER_TASKS, and timer1/timer2 are still alive
                for (int attempt = 0; attempt < 25; attempt++) {
                    if (completedRef.get() == null
                            && cancelledTaskRef.get() == null
                            && cancelledTimerTaskRef.get() == null) {
                        break;
                    }
                    System.gc();
                    System.runFinalization();
                    Thread.sleep(20L);
                }

                assertNull(completedRef.get(), "Completed one-shot TimerTask must be GC-eligible within session");
                assertNull(cancelledTaskRef.get(), "Cancelled TimerTask must be GC-eligible without purge()");
                assertNull(cancelledTimerTaskRef.get(), "TimerTask on cancelled Timer must be GC-eligible");
            } finally {
                timer1.cancel();
                timer2.cancel();
            }
        });
        assertEquals("pass", res.status, () -> describe(res));
    }

    private static WeakReference<TimerTask> scheduleOneShotAndDropRef(RewindTimer timer, RewindCountDownLatch done) {
        byte[] payload = new byte[1024];
        TimerTask task = new TimerTask() {
            @Override
            public void run() {
                if (payload.length > 0) {
                    done.countDown();
                }
            }
        };
        timer.schedule(task, 0L);
        return new WeakReference<>(task);
    }

    private static WeakReference<TimerTask> scheduleDelayedCancelTaskAndDropRef(RewindTimer timer) {
        byte[] payload = new byte[1024];
        TimerTask task = new TimerTask() {
            @Override
            public void run() {
                if (payload.length == -1) {
                    throw new AssertionError();
                }
            }
        };
        timer.schedule(task, 60_000L);
        RewindHooks.timerTaskCancel(task);
        return new WeakReference<>(task);
    }

    private static WeakReference<TimerTask> scheduleDelayedCancelTimerAndDropRef(RewindTimer timer) {
        byte[] payload = new byte[1024];
        TimerTask task = new TimerTask() {
            @Override
            public void run() {
                if (payload.length == -1) {
                    throw new AssertionError();
                }
            }
        };
        timer.schedule(task, 60_000L);
        timer.cancel();
        return new WeakReference<>(task);
    }
}
