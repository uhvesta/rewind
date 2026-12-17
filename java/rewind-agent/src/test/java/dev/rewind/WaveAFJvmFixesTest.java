package dev.rewind;

import dev.rewind.agent.BytecodeCache;
import dev.rewind.agent.ClassSummaryIndex;
import dev.rewind.agent.RewindClassTransformer;
import dev.rewind.rt.EventLog;
import dev.rewind.rt.EventLog.CanonicalEvent;
import dev.rewind.rt.RewindCountDownLatch;
import dev.rewind.rt.RewindExecutor;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindInstrumentationCoverage;
import dev.rewind.rt.RewindReentrantLock;
import dev.rewind.rt.RewindScheduledThreadPoolExecutor;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindStaticUndoLog;
import dev.rewind.rt.RewindThread;
import dev.rewind.rt.RewindThreadPoolExecutor;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;

import javax.tools.JavaCompiler;
import javax.tools.JavaFileObject;
import javax.tools.StandardJavaFileManager;
import javax.tools.ToolProvider;
import java.io.ByteArrayInputStream;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStreamWriter;
import java.lang.reflect.Constructor;
import java.lang.reflect.Method;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.AbstractQueue;
import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collection;
import java.util.Collections;
import java.util.Deque;
import java.util.HashMap;
import java.util.Iterator;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Objects;
import java.util.concurrent.ArrayBlockingQueue;
import java.util.concurrent.BlockingQueue;
import java.util.concurrent.Callable;
import java.util.concurrent.Delayed;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.Future;
import java.util.concurrent.RejectedExecutionHandler;
import java.util.concurrent.RunnableScheduledFuture;
import java.util.concurrent.ScheduledFuture;
import java.util.concurrent.ThreadFactory;
import java.util.concurrent.ThreadPoolExecutor;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicLong;
import java.util.concurrent.atomic.AtomicReference;
import java.util.concurrent.locks.Condition;

import static org.junit.jupiter.api.Assertions.*;

@Timeout(90)
public class WaveAFJvmFixesTest {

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
                WaveAFJvmFixesTest.class.getClassLoader(), rawMap, transMap);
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
        cfg.maxSteps = 200_000L;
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

    private static List<CanonicalEvent> readEvents(Path runDir) throws IOException {
        return EventLog.readAll(runDir.resolve("events.jsonl"));
    }

    private static boolean hasDataRaceOn(List<CanonicalEvent> events, String fieldFragment) {
        for (CanonicalEvent ev : events) {
            if ("diag.data_race".equals(ev.op)
                    && ev.res != null
                    && (ev.res.equals(fieldFragment) || ev.res.endsWith("#" + fieldFragment))) {
                return true;
            }
        }
        return false;
    }

    private static String describe(RewindScheduler.SessionResult res) {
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
    // 1. AF-JVM-01: RewindThread.interrupt() owns managed notification;
    //    no-op subclass overrides never trigger sched.onThreadInterrupted, while
    //    genuinely interrupted adopted/non-RewindThread targets preserve it
    // -------------------------------------------------------------------------

    @Test
    void noOpThreadInterruptOverrideDoesNotNotifySchedulerWhileDelegatingAndAdoptedTargetsDo(
            @TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("af01-classes");
        Map<String, String> sources = new LinkedHashMap<>();
        sources.put("sample/NoOpInterruptThread.java",
                "package sample;\n"
                        + "import dev.rewind.rt.RewindHooks;\n"
                        + "import java.util.concurrent.atomic.AtomicInteger;\n"
                        + "public class NoOpInterruptThread extends Thread {\n"
                        + "    public final Object marker;\n"
                        + "    public final String fieldName;\n"
                        + "    public final AtomicInteger stage = new AtomicInteger(0);\n"
                        + "    public volatile boolean overrideEntered;\n"
                        + "    public volatile boolean wokeWithInterrupt;\n"
                        + "    public volatile long elapsedNs;\n"
                        + "    public NoOpInterruptThread(Object marker, String fieldName) {\n"
                        + "        this.marker = marker;\n"
                        + "        this.fieldName = fieldName;\n"
                        + "    }\n"
                        + "    @Override public void interrupt() {\n"
                        + "        overrideEntered = true;\n"
                        + "    }\n"
                        + "    @Override public void run() {\n"
                        + "        long t0 = System.nanoTime();\n"
                        + "        stage.setOpaque(1);\n"
                        + "        try {\n"
                        + "            Thread.sleep(200L);\n"
                        + "        } catch (InterruptedException e) {\n"
                        + "            wokeWithInterrupt = true;\n"
                        + "        }\n"
                        + "        elapsedNs = System.nanoTime() - t0;\n"
                        + "        RewindHooks.onFieldAccess(marker, \"WaveAF$Int\", fieldName, false, false, \"AF01.java\", 10);\n"
                        + "    }\n"
                        + "}\n");
        sources.put("sample/DelegatingInterruptThread.java",
                "package sample;\n"
                        + "import dev.rewind.rt.RewindHooks;\n"
                        + "import java.util.concurrent.atomic.AtomicInteger;\n"
                        + "public class DelegatingInterruptThread extends Thread {\n"
                        + "    public final Object marker;\n"
                        + "    public final String fieldName;\n"
                        + "    public final AtomicInteger stage = new AtomicInteger(0);\n"
                        + "    public volatile boolean overrideEntered;\n"
                        + "    public volatile boolean wokeWithInterrupt;\n"
                        + "    public volatile long elapsedNs;\n"
                        + "    public DelegatingInterruptThread(Object marker, String fieldName) {\n"
                        + "        this.marker = marker;\n"
                        + "        this.fieldName = fieldName;\n"
                        + "    }\n"
                        + "    @Override public void interrupt() {\n"
                        + "        overrideEntered = true;\n"
                        + "        super.interrupt();\n"
                        + "    }\n"
                        + "    @Override public void run() {\n"
                        + "        long t0 = System.nanoTime();\n"
                        + "        stage.setOpaque(1);\n"
                        + "        try {\n"
                        + "            Thread.sleep(5_000L);\n"
                        + "        } catch (InterruptedException e) {\n"
                        + "            wokeWithInterrupt = true;\n"
                        + "        }\n"
                        + "        elapsedNs = System.nanoTime() - t0;\n"
                        + "        RewindHooks.onFieldAccess(marker, \"WaveAF$Int\", fieldName, false, false, \"AF01.java\", 20);\n"
                        + "    }\n"
                        + "}\n");
        sources.put("sample/LeafDelegatingAfterNoOpThread.java",
                "package sample;\n"
                        + "public class LeafDelegatingAfterNoOpThread extends NoOpInterruptThread {\n"
                        + "    public LeafDelegatingAfterNoOpThread(Object marker, String fieldName) {\n"
                        + "        super(marker, fieldName);\n"
                        + "    }\n"
                        + "    @Override public void interrupt() {\n"
                        + "        super.interrupt();\n"
                        + "    }\n"
                        + "}\n");
        sources.put("sample/InterruptCaller.java",
                "package sample;\n"
                        + "import java.util.function.Consumer;\n"
                        + "public class InterruptCaller {\n"
                        + "    public static void viaThread(Thread t) { t.interrupt(); }\n"
                        + "    public static void viaMethodRef(NoOpInterruptThread t) {\n"
                        + "        Consumer<NoOpInterruptThread> c = NoOpInterruptThread::interrupt;\n"
                        + "        c.accept(t);\n"
                        + "    }\n"
                        + "}\n");
        compileSources(classesDir, sources);

        String[] names = {
                "sample/NoOpInterruptThread",
                "sample/DelegatingInterruptThread",
                "sample/LeafDelegatingAfterNoOpThread",
                "sample/InterruptCaller"
        };
        ClassLoader loader = loadTransformedClasses(classesDir, names, "coarse", false, false);
        Class<?> noOpCls = Class.forName("sample.NoOpInterruptThread", true, loader);
        Class<?> delCls = Class.forName("sample.DelegatingInterruptThread", true, loader);
        Class<?> leafCls = Class.forName("sample.LeafDelegatingAfterNoOpThread", true, loader);
        Class<?> callerCls = Class.forName("sample.InterruptCaller", true, loader);
        Method viaThread = callerCls.getMethod("viaThread", Thread.class);
        Method viaMethodRef = callerCls.getMethod("viaMethodRef", noOpCls);

        Object marker = new Object();
        RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("af01-run"), 101L);
        cfg.detectRaces = true;
        cfg.unmanagedPolicy = RewindScheduler.UnmanagedThreadPolicy.ADOPT;

        // Uninstrumented non-RewindThread subclasses (adopted when they enter RewindHooks.threadSleep)
        final AtomicBoolean adoptedPlainWoke = new AtomicBoolean(false);
        final AtomicBoolean uninstNoOpEntered = new AtomicBoolean(false);
        final AtomicBoolean uninstNoOpWoke = new AtomicBoolean(false);
        final AtomicInteger adoptedStage = new AtomicInteger(0);
        final AtomicInteger uninstNoOpStage = new AtomicInteger(0);

        Thread adoptedPlain = new Thread(() -> {
            adoptedStage.setOpaque(1);
            try {
                RewindHooks.threadSleep(5_000L, "AF01.java", 30);
            } catch (InterruptedException e) {
                adoptedPlainWoke.set(true);
            }
            RewindHooks.onFieldAccess(marker, "WaveAF$Int", "adoptedPlainData", false, false, "AF01.java", 31);
        }, "af01-adopted-plain");

        Thread uninstNoOp = new Thread() {
            @Override
            public void interrupt() {
                uninstNoOpEntered.set(true);
            }

            @Override
            public void run() {
                uninstNoOpStage.setOpaque(1);
                try {
                    RewindHooks.threadSleep(150L, "AF01.java", 40);
                } catch (InterruptedException e) {
                    uninstNoOpWoke.set(true);
                }
                RewindHooks.onFieldAccess(marker, "WaveAF$Int", "uninstNoOpData", false, false, "AF01.java", 41);
            }
        };

        RewindScheduler.SessionResult res = runSession(cfg, sched -> {
            Thread noOp = (Thread) noOpCls.getConstructor(Object.class, String.class)
                    .newInstance(marker, "noOpData");
            Thread noOpRef = (Thread) noOpCls.getConstructor(Object.class, String.class)
                    .newInstance(marker, "noOpRefData");
            Thread leaf = (Thread) leafCls.getConstructor(Object.class, String.class)
                    .newInstance(marker, "leafData");
            Thread delegating = (Thread) delCls.getConstructor(Object.class, String.class)
                    .newInstance(marker, "delData");

            assertTrue(noOp instanceof RewindThread);
            assertTrue(delegating instanceof RewindThread);

            noOp.start();
            noOpRef.start();
            leaf.start();
            delegating.start();
            adoptedPlain.start();
            uninstNoOp.start();

            AtomicInteger noOpStage = (AtomicInteger) noOpCls.getField("stage").get(noOp);
            AtomicInteger noOpRefStage = (AtomicInteger) noOpCls.getField("stage").get(noOpRef);
            AtomicInteger leafStage = (AtomicInteger) noOpCls.getField("stage").get(leaf);
            AtomicInteger delStage = (AtomicInteger) delCls.getField("stage").get(delegating);

            while (noOpStage.getOpaque() != 1 || noOpRefStage.getOpaque() != 1
                    || leafStage.getOpaque() != 1 || delStage.getOpaque() != 1
                    || adoptedStage.getOpaque() != 1 || uninstNoOpStage.getOpaque() != 1) {
                RewindHooks.threadYield("AF01.java", 50);
            }
            // Give threads a turn to enter sleep()
            RewindHooks.threadSleep(20L, "AF01.java", 51);

            RewindHooks.onFieldAccess(marker, "WaveAF$Int", "noOpData", true, false, "AF01.java", 52);
            RewindHooks.onFieldAccess(marker, "WaveAF$Int", "noOpRefData", true, false, "AF01.java", 53);
            RewindHooks.onFieldAccess(marker, "WaveAF$Int", "leafData", true, false, "AF01.java", 54);
            RewindHooks.onFieldAccess(marker, "WaveAF$Int", "delData", true, false, "AF01.java", 55);
            RewindHooks.onFieldAccess(marker, "WaveAF$Int", "adoptedPlainData", true, false, "AF01.java", 56);
            RewindHooks.onFieldAccess(marker, "WaveAF$Int", "uninstNoOpData", true, false, "AF01.java", 57);

            viaThread.invoke(null, noOp);
            viaMethodRef.invoke(null, noOpRef);
            viaThread.invoke(null, leaf);
            viaThread.invoke(null, delegating);
            RewindHooks.threadInterrupt(adoptedPlain);
            RewindHooks.threadInterrupt(uninstNoOp);

            assertFalse(noOp.isInterrupted());
            assertFalse(noOpRef.isInterrupted());
            assertFalse(leaf.isInterrupted());
            assertFalse(uninstNoOp.isInterrupted());

            RewindHooks.threadJoin(noOp, "AF01.java", 60);
            RewindHooks.threadJoin(noOpRef, "AF01.java", 61);
            RewindHooks.threadJoin(leaf, "AF01.java", 62);
            RewindHooks.threadJoin(delegating, "AF01.java", 63);
            RewindHooks.threadJoin(adoptedPlain, "AF01.java", 64);
            RewindHooks.threadJoin(uninstNoOp, "AF01.java", 65);

            assertTrue(noOpCls.getField("overrideEntered").getBoolean(noOp));
            assertFalse(noOpCls.getField("wokeWithInterrupt").getBoolean(noOp),
                    "No-op override must not wake managed RewindThread sleep");
            assertTrue(noOpCls.getField("elapsedNs").getLong(noOp) >= TimeUnit.MILLISECONDS.toNanos(150L));

            assertTrue(noOpCls.getField("overrideEntered").getBoolean(noOpRef));
            assertFalse(noOpCls.getField("wokeWithInterrupt").getBoolean(noOpRef),
                    "No-op override via method reference must not wake managed RewindThread sleep");

            assertTrue(noOpCls.getField("overrideEntered").getBoolean(leaf));
            assertFalse(noOpCls.getField("wokeWithInterrupt").getBoolean(leaf),
                    "Delegating to no-op superclass override must stay a no-op");

            assertTrue(delCls.getField("overrideEntered").getBoolean(delegating));
            assertTrue(delCls.getField("wokeWithInterrupt").getBoolean(delegating),
                    "Delegating super.interrupt() must interrupt managed RewindThread");
            assertTrue(delCls.getField("elapsedNs").getLong(delegating) < TimeUnit.SECONDS.toNanos(2L));

            assertTrue(adoptedPlainWoke.get(),
                    "Adopted non-RewindThread target must still be notified by RewindHooks.threadInterrupt");
            assertTrue(uninstNoOpEntered.get());
            assertFalse(uninstNoOpWoke.get(),
                    "Uninstrumented non-RewindThread no-op override must not notify scheduler");
        });
        assertEquals("pass", res.status, describe(res));
        List<CanonicalEvent> events = readEvents(cfg.runDir);
        assertFalse(hasDataRaceOn(events, "WaveAF$Int#delData"),
                "Delegating RewindThread.interrupt() must transfer interruptHb");
        assertFalse(hasDataRaceOn(events, "WaveAF$Int#adoptedPlainData"),
                "Adopted non-RewindThread interrupt must transfer interruptHb");
        assertTrue(hasDataRaceOn(events, "WaveAF$Int#noOpData"),
                "No-op interrupt override must not fabricate interruptHb");
        assertTrue(hasDataRaceOn(events, "WaveAF$Int#noOpRefData"),
                "No-op interrupt override via method ref must not fabricate interruptHb");
        assertTrue(hasDataRaceOn(events, "WaveAF$Int#leafData"),
                "Leaf delegating to no-op override must not fabricate interruptHb");
        assertTrue(hasDataRaceOn(events, "WaveAF$Int#uninstNoOpData"),
                "Uninstrumented no-op interrupt override must not fabricate interruptHb");
    }

    // -------------------------------------------------------------------------
    // 2. AF-JVM-02: Non-PerNodeClockQueue WorkQueueView element-returning ops
    //    (poll, take, timed poll, drainTo) merge publication HB via take(),
    //    while removals/clears reserve drop()
    // -------------------------------------------------------------------------

    @Test
    void nonPerNodeClockWorkQueueViewTakeOpsMergePublicationHbWhileRemovalsDrop(@TempDir Path dir)
            throws Throwable {
        Object marker = new Object();
        final class TaggedTask implements Runnable {
            final String field;
            TaggedTask(String field) { this.field = field; }
            @Override public void run() {}
        }

        RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("af02"), 201L);
        cfg.detectRaces = true;
        RewindScheduler.SessionResult res = runSession(cfg, sched -> {
            // Standard java.util.concurrent.ArrayBlockingQueue does NOT implement ElementHb.PerNodeClockQueue
            BlockingQueue<Runnable> rawBacking = new ArrayBlockingQueue<>(16);
            RewindCountDownLatch workerIn = new RewindCountDownLatch(1);
            RewindCountDownLatch workerGate = new RewindCountDownLatch(1);
            RewindThreadPoolExecutor pool = new RewindThreadPoolExecutor(
                    1, 1, 60L, TimeUnit.SECONDS, rawBacking);
            try {
                pool.execute(() -> {
                    workerIn.countDown();
                    try {
                        assertTrue(workerGate.await(5L, TimeUnit.SECONDS));
                    } catch (InterruptedException ignored) {
                    }
                });
                assertTrue(workerIn.await(5L, TimeUnit.SECONDS));
                BlockingQueue<Runnable> q = pool.getQueue();

                TaggedTask tPoll = new TaggedTask("pollF");
                TaggedTask tTakeFast = new TaggedTask("takeFastF");
                TaggedTask tTimedPollFast = new TaggedTask("timedPollFastF");
                TaggedTask tDrain = new TaggedTask("drainF");
                TaggedTask tTakeSlow = new TaggedTask("takeSlowF");
                TaggedTask tTimedPollSlow = new TaggedTask("timedPollSlowF");
                TaggedTask tRemoved = new TaggedTask("removedF");
                TaggedTask tCleared = new TaggedTask("clearedF");

                // Producer 1 publishes and enqueues the fast-path items
                AtomicInteger stage = new AtomicInteger(0);
                RewindThread pub1 = spawn("af02-pub1", () -> {
                    for (TaggedTask t : Arrays.asList(tPoll, tTakeFast, tTimedPollFast, tDrain)) {
                        RewindHooks.onFieldAccess(marker, "WaveAF$Q", t.field, true, false, "AF02.java", 1);
                    }
                    pool.execute(tPoll);
                    pool.execute(tTakeFast);
                    pool.execute(tTimedPollFast);
                    pool.execute(tDrain);
                    stage.setOpaque(1);
                });
                while (stage.getOpaque() != 1) {
                    RewindHooks.threadYield("AF02.java", 2);
                }

                // Element-returning ops must acquire publication HB
                Runnable rPoll = q.poll();
                assertSame(tPoll, rPoll);
                RewindHooks.onFieldAccess(marker, "WaveAF$Q", tPoll.field, false, false, "AF02.java", 3);

                Runnable rTakeFast = q.take();
                assertSame(tTakeFast, rTakeFast);
                RewindHooks.onFieldAccess(marker, "WaveAF$Q", tTakeFast.field, false, false, "AF02.java", 4);

                Runnable rTimedFast = q.poll(1L, TimeUnit.SECONDS);
                assertSame(tTimedPollFast, rTimedFast);
                RewindHooks.onFieldAccess(marker, "WaveAF$Q", tTimedPollFast.field, false, false, "AF02.java", 5);

                List<Runnable> drained = new ArrayList<>();
                assertEquals(1, q.drainTo(drained, 1));
                assertSame(tDrain, drained.get(0));
                RewindHooks.onFieldAccess(marker, "WaveAF$Q", tDrain.field, false, false, "AF02.java", 6);

                // Separate publishers for removed/cleared items so earlier take() calls don't transitively
                // transfer their publication clocks before remove() / clear() run.
                AtomicInteger removedReady = new AtomicInteger(0);
                RewindThread pubRemoved = spawn("af02-pub-removed", () -> {
                    RewindHooks.onFieldAccess(marker, "WaveAF$Q", tRemoved.field, true, false, "AF02.java", 20);
                    pool.execute(tRemoved);
                    removedReady.setOpaque(1);
                });
                while (removedReady.getOpaque() != 1) {
                    RewindHooks.threadYield("AF02.java", 21);
                }

                // Discarded removals must use drop() and NOT merge HB
                assertTrue(q.remove(tRemoved));
                RewindHooks.onFieldAccess(marker, "WaveAF$Q", tRemoved.field, false, false, "AF02.java", 7);

                AtomicInteger clearedReady = new AtomicInteger(0);
                RewindThread pubCleared = spawn("af02-pub-cleared", () -> {
                    RewindHooks.onFieldAccess(marker, "WaveAF$Q", tCleared.field, true, false, "AF02.java", 22);
                    pool.execute(tCleared);
                    clearedReady.setOpaque(1);
                });
                while (clearedReady.getOpaque() != 1) {
                    RewindHooks.threadYield("AF02.java", 23);
                }

                q.clear();
                RewindHooks.onFieldAccess(marker, "WaveAF$Q", tCleared.field, false, false, "AF02.java", 8);

                // Slow-path blocking take() and timed poll() on a cooperative non-PerNodeClockQueue
                // whose internal lock does NOT transfer HB (transferHb=false), proving taskHb.take() supplies the edge.
                Constructor<RewindReentrantLock> lockCtor = RewindReentrantLock.class.getDeclaredConstructor(
                        boolean.class, boolean.class, boolean.class);
                lockCtor.setAccessible(true);
                RewindReentrantLock noHbLock = lockCtor.newInstance(false, true, false);
                Condition noHbNotEmpty = noHbLock.newCondition();
                final class CoopNoHbQueue extends AbstractQueue<Runnable> implements BlockingQueue<Runnable> {
                    private final Deque<Runnable> items = new ArrayDeque<>();

                    @Override public boolean offer(Runnable r) {
                        Objects.requireNonNull(r);
                        noHbLock.lock();
                        try {
                            items.addLast(r);
                            noHbNotEmpty.signalAll();
                            return true;
                        } finally {
                            noHbLock.unlock();
                        }
                    }

                    @Override public void put(Runnable r) { offer(r); }

                    @Override public boolean offer(Runnable r, long timeout, TimeUnit unit) { return offer(r); }

                    @Override public Runnable poll() {
                        noHbLock.lock();
                        try { return items.pollFirst(); } finally { noHbLock.unlock(); }
                    }

                    @Override public Runnable take() throws InterruptedException {
                        noHbLock.lockInterruptibly();
                        try {
                            while (items.isEmpty()) {
                                noHbNotEmpty.await();
                            }
                            return items.removeFirst();
                        } finally {
                            noHbLock.unlock();
                        }
                    }

                    @Override public Runnable poll(long timeout, TimeUnit unit) throws InterruptedException {
                        long nanos = unit.toNanos(timeout);
                        noHbLock.lockInterruptibly();
                        try {
                            while (items.isEmpty()) {
                                if (nanos <= 0L) return null;
                                nanos = noHbNotEmpty.awaitNanos(nanos);
                            }
                            return items.removeFirst();
                        } finally {
                            noHbLock.unlock();
                        }
                    }

                    @Override public Runnable peek() {
                        noHbLock.lock();
                        try { return items.peekFirst(); } finally { noHbLock.unlock(); }
                    }

                    @Override public int size() {
                        noHbLock.lock();
                        try { return items.size(); } finally { noHbLock.unlock(); }
                    }

                    @Override public int remainingCapacity() { return Integer.MAX_VALUE; }

                    @Override public int drainTo(Collection<? super Runnable> c) {
                        return drainTo(c, Integer.MAX_VALUE);
                    }

                    @Override public int drainTo(Collection<? super Runnable> c, int max) {
                        noHbLock.lock();
                        try {
                            int n = 0;
                            while (n < max && !items.isEmpty()) {
                                c.add(items.removeFirst());
                                n++;
                            }
                            return n;
                        } finally {
                            noHbLock.unlock();
                        }
                    }

                    @Override public Iterator<Runnable> iterator() {
                        noHbLock.lock();
                        try { return new ArrayList<>(items).iterator(); } finally { noHbLock.unlock(); }
                    }
                }
                BlockingQueue<Runnable> coopNoHbQueue = new CoopNoHbQueue();
                RewindCountDownLatch slowWorkerIn = new RewindCountDownLatch(1);
                RewindCountDownLatch slowWorkerGate = new RewindCountDownLatch(1);
                RewindThreadPoolExecutor slowPool = new RewindThreadPoolExecutor(
                        1, 1, 60L, TimeUnit.SECONDS, coopNoHbQueue);
                try {
                    slowPool.execute(() -> {
                        slowWorkerIn.countDown();
                        try { assertTrue(slowWorkerGate.await(5L, TimeUnit.SECONDS)); } catch (InterruptedException ignored) {}
                    });
                    assertTrue(slowWorkerIn.await(5L, TimeUnit.SECONDS));
                    BlockingQueue<Runnable> slowQ = slowPool.getQueue();

                    AtomicReference<Runnable> slowTaken = new AtomicReference<>();
                    RewindCountDownLatch slowTakeDone = new RewindCountDownLatch(1);
                    RewindThread slowTakeConsumer = spawn("af02-slow-take", () -> {
                        slowTaken.set(slowQ.take());
                        RewindHooks.onFieldAccess(marker, "WaveAF$Q", tTakeSlow.field, false, false, "AF02.java", 9);
                        slowTakeDone.countDown();
                    });
                    RewindHooks.threadSleep(20L, "AF02.java", 10);
                    RewindThread slowTakeProd = spawn("af02-slow-take-prod", () -> {
                        RewindHooks.onFieldAccess(marker, "WaveAF$Q", tTakeSlow.field, true, false, "AF02.java", 11);
                        slowQ.put(tTakeSlow);
                    });
                    assertTrue(slowTakeDone.await(5L, TimeUnit.SECONDS));
                    assertSame(tTakeSlow, slowTaken.get());
                    RewindHooks.threadJoin(slowTakeConsumer, "AF02.java", 12);
                    RewindHooks.threadJoin(slowTakeProd, "AF02.java", 13);

                    AtomicReference<Runnable> slowPolled = new AtomicReference<>();
                    RewindCountDownLatch slowPollDone = new RewindCountDownLatch(1);
                    RewindThread slowPollConsumer = spawn("af02-slow-poll", () -> {
                        slowPolled.set(slowQ.poll(5L, TimeUnit.SECONDS));
                        RewindHooks.onFieldAccess(marker, "WaveAF$Q", tTimedPollSlow.field, false, false, "AF02.java", 14);
                        slowPollDone.countDown();
                    });
                    RewindHooks.threadSleep(20L, "AF02.java", 15);
                    RewindThread slowPollProd = spawn("af02-slow-poll-prod", () -> {
                        RewindHooks.onFieldAccess(marker, "WaveAF$Q", tTimedPollSlow.field, true, false, "AF02.java", 16);
                        slowQ.offer(tTimedPollSlow, 1L, TimeUnit.SECONDS);
                    });
                    assertTrue(slowPollDone.await(5L, TimeUnit.SECONDS));
                    assertSame(tTimedPollSlow, slowPolled.get());
                    RewindHooks.threadJoin(slowPollConsumer, "AF02.java", 17);
                    RewindHooks.threadJoin(slowPollProd, "AF02.java", 18);
                } finally {
                    slowWorkerGate.countDown();
                    slowPool.shutdownNow();
                    assertTrue(slowPool.awaitTermination(5L, TimeUnit.SECONDS));
                }

                RewindHooks.threadJoin(pub1, "AF02.java", 19);
                RewindHooks.threadJoin(pubRemoved, "AF02.java", 24);
                RewindHooks.threadJoin(pubCleared, "AF02.java", 25);
            } finally {
                workerGate.countDown();
                pool.shutdownNow();
                assertTrue(pool.awaitTermination(5L, TimeUnit.SECONDS));
            }
        });
        assertEquals("pass", res.status, describe(res));
        List<CanonicalEvent> events = readEvents(cfg.runDir);
        for (String safe : Arrays.asList(
                "pollF", "takeFastF", "timedPollFastF", "drainF", "takeSlowF", "timedPollSlowF")) {
            assertFalse(hasDataRaceOn(events, "WaveAF$Q#" + safe), "Unexpected race on " + safe);
        }
        assertTrue(hasDataRaceOn(events, "WaveAF$Q#removedF"),
                "remove() must drop HB rather than merging into caller");
        assertTrue(hasDataRaceOn(events, "WaveAF$Q#clearedF"),
                "clear() must drop HB rather than merging into caller");
    }

    // -------------------------------------------------------------------------
    // 3. AF-JVM-03: Non-redispatching scheduler accessors for superclass
    //    INVOKESPECIAL calls (super.getState(), super.getId(), super.isInterrupted())
    // -------------------------------------------------------------------------

    @Test
    void threadSuperInvokespecialCallsUseNonRedispatchingSchedulerAccessors(@TempDir Path dir)
            throws Throwable {
        Path classesDir = dir.resolve("af03-classes");
        Map<String, String> sources = new LinkedHashMap<>();
        sources.put("sample/DelegatingThread.java",
                "package sample;\n"
                        + "import dev.rewind.rt.RewindHooks;\n"
                        + "import dev.rewind.rt.RewindReentrantLock;\n"
                        + "import java.util.concurrent.atomic.AtomicInteger;\n"
                        + "public class DelegatingThread extends Thread {\n"
                        + "    public final RewindReentrantLock lock;\n"
                        + "    public final Object marker;\n"
                        + "    public volatile boolean forceCustomState;\n"
                        + "    public volatile boolean forceCustomId;\n"
                        + "    public volatile boolean forceCustomInt;\n"
                        + "    public volatile boolean enterSleep;\n"
                        + "    public final AtomicInteger stage = new AtomicInteger(0);\n"
                        + "    public DelegatingThread(RewindReentrantLock lock, Object marker) {\n"
                        + "        this.lock = lock;\n"
                        + "        this.marker = marker;\n"
                        + "    }\n"
                        + "    @Override public Thread.State getState() {\n"
                        + "        return forceCustomState ? Thread.State.BLOCKED : super.getState();\n"
                        + "    }\n"
                        + "    @Override public long getId() {\n"
                        + "        return forceCustomId ? -42L : super.getId();\n"
                        + "    }\n"
                        + "    @Override public boolean isInterrupted() {\n"
                        + "        return forceCustomInt ? false : super.isInterrupted();\n"
                        + "    }\n"
                        + "    @Override public void run() {\n"
                        + "        stage.setOpaque(1);\n"
                        + "        if (enterSleep) {\n"
                        + "            try { Thread.sleep(200L); } catch (InterruptedException ignored) {}\n"
                        + "        }\n"
                        + "        stage.setOpaque(2);\n"
                        + "        lock.lock();\n"
                        + "        lock.unlock();\n"
                        + "        if (marker != null && super.isInterrupted()) {\n"
                        + "            RewindHooks.onFieldAccess(marker, \"WaveAF$Super\", \"intRead\", false, false, \"AF03.java\", 1);\n"
                        + "        }\n"
                        + "    }\n"
                        + "}\n");
        sources.put("sample/PlainMidThread.java",
                "package sample;\n"
                        + "import dev.rewind.rt.RewindReentrantLock;\n"
                        + "public class PlainMidThread extends DelegatingThread {\n"
                        + "    public PlainMidThread(RewindReentrantLock lock, Object marker) { super(lock, marker); }\n"
                        + "}\n");
        sources.put("sample/PlainBaseMidThread.java",
                "package sample;\n"
                        + "public class PlainBaseMidThread extends Thread {\n"
                        + "    public volatile boolean sleepNow;\n"
                        + "    @Override public void run() {\n"
                        + "        sleepNow = true;\n"
                        + "        try { Thread.sleep(150L); } catch (InterruptedException ignored) {}\n"
                        + "    }\n"
                        + "}\n");
        sources.put("sample/LeafInheritingThread.java",
                "package sample;\n"
                        + "public class LeafInheritingThread extends PlainBaseMidThread {\n"
                        + "    @Override public Thread.State getState() { return super.getState(); }\n"
                        + "    @Override public long getId() { return super.getId(); }\n"
                        + "}\n");
        sources.put("sample/OverrideMidThread.java",
                "package sample;\n"
                        + "public class OverrideMidThread extends Thread {\n"
                        + "    @Override public Thread.State getState() { return Thread.State.BLOCKED; }\n"
                        + "    @Override public long getId() { return -77L; }\n"
                        + "}\n");
        sources.put("sample/LeafDelegatingToOverrideMid.java",
                "package sample;\n"
                        + "public class LeafDelegatingToOverrideMid extends OverrideMidThread {\n"
                        + "    @Override public Thread.State getState() { return super.getState(); }\n"
                        + "    @Override public long getId() { return super.getId(); }\n"
                        + "}\n");
        compileSources(classesDir, sources);

        String[] names = {
                "sample/DelegatingThread",
                "sample/PlainMidThread",
                "sample/PlainBaseMidThread",
                "sample/LeafInheritingThread",
                "sample/OverrideMidThread",
                "sample/LeafDelegatingToOverrideMid"
        };
        ClassLoader loader = loadTransformedClasses(classesDir, names, "coarse", false, false);
        Class<?> delCls = Class.forName("sample.DelegatingThread", true, loader);
        Class<?> leafInhCls = Class.forName("sample.LeafInheritingThread", true, loader);
        Class<?> leafOverCls = Class.forName("sample.LeafDelegatingToOverrideMid", true, loader);

        // Inactive checks must not StackOverflowError
        Constructor<RewindReentrantLock> lockCtor = RewindReentrantLock.class.getDeclaredConstructor(
                boolean.class, boolean.class, boolean.class);
        lockCtor.setAccessible(true);
        Thread inactiveDel = (Thread) delCls.getConstructor(RewindReentrantLock.class, Object.class)
                .newInstance(lockCtor.newInstance(false, true, false), null);
        assertEquals(Thread.State.NEW, inactiveDel.getState());
        assertTrue(inactiveDel.getId() > 0L);
        assertFalse(inactiveDel.isInterrupted());

        Object marker = new Object();
        RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("af03-run"), 301L);
        cfg.detectRaces = true;
        RewindScheduler.SessionResult res = runSession(cfg, sched -> {
            RewindReentrantLock noHbLock = lockCtor.newInstance(false, true, false);
            noHbLock.lock();
            Thread del = (Thread) delCls.getConstructor(RewindReentrantLock.class, Object.class)
                    .newInstance(noHbLock, marker);
            delCls.getField("enterSleep").setBoolean(del, true);

            // Unstarted super.getState() -> NEW; super.getId() -> real > 0 without recursion
            assertEquals(Thread.State.NEW, del.getState());
            assertTrue(del.getId() > 0L);
            assertFalse(del.isInterrupted());

            del.start();
            AtomicInteger stage = (AtomicInteger) delCls.getField("stage").get(del);
            while (stage.getOpaque() < 1) {
                assertTrue(del.isAlive(), "DelegatingThread exited before stage 1");
                RewindHooks.threadYield("AF03.java", 1);
            }
            RewindHooks.threadSleep(10L, "AF03.java", 2);

            // super.getState() returns virtual TIMED_WAITING and hits thread.getState scheduling point
            assertEquals(Thread.State.TIMED_WAITING, del.getState());
            // super.getId() returns deterministic virtual id >= 1001L
            long vId = del.getId();
            assertTrue(vId >= 1001L, "Expected virtual id >= 1001, got " + vId);

            // Override branch still honored when active
            delCls.getField("forceCustomState").setBoolean(del, true);
            delCls.getField("forceCustomId").setBoolean(del, true);
            assertEquals(Thread.State.BLOCKED, del.getState());
            assertEquals(-42L, del.getId());
            delCls.getField("forceCustomState").setBoolean(del, false);
            delCls.getField("forceCustomId").setBoolean(del, false);

            while (stage.getOpaque() < 2) {
                assertTrue(del.isAlive(), "DelegatingThread exited before stage 2");
                RewindHooks.threadSleep(50L, "AF03.java", 3);
            }
            RewindHooks.threadSleep(10L, "AF03.java", 4);
            // Wait until del is waiting on noHbLock.lock()
            assertEquals(Thread.State.WAITING, del.getState());

            // Verify rewindRawThreadState remains distinct and returns raw JVM state
            Method rawStateMethod = RewindThread.class.getDeclaredMethod("rewindRawThreadState");
            rawStateMethod.setAccessible(true);
            assertNotNull(rawStateMethod.invoke(del));

            // super.isInterrupted() reflects interrupt and transfers interruptHb
            RewindHooks.onFieldAccess(marker, "WaveAF$Super", "intRead", true, false, "AF03.java", 9);
            assertFalse(del.isInterrupted());
            RewindHooks.threadInterrupt(del);
            assertTrue(del.isInterrupted());
            delCls.getField("forceCustomInt").setBoolean(del, true);
            assertFalse(del.isInterrupted());
            delCls.getField("forceCustomInt").setBoolean(del, false);
            assertTrue(del.isInterrupted());

            noHbLock.unlock();
            RewindHooks.threadJoin(del, "AF03.java", 5);
            assertEquals(Thread.State.TERMINATED, del.getState());

            // 2-level hierarchy: Leaf inheriting Thread via non-overriding Mid hits scheduler
            Thread leafInh = (Thread) leafInhCls.getConstructor().newInstance();
            leafInh.start();
            while (!leafInhCls.getField("sleepNow").getBoolean(leafInh)) {
                assertTrue(leafInh.isAlive(), "LeafInheritingThread exited before sleepNow");
                RewindHooks.threadYield("AF03.java", 6);
            }
            RewindHooks.threadSleep(10L, "AF03.java", 7);
            assertEquals(Thread.State.TIMED_WAITING, leafInh.getState());
            assertTrue(leafInh.getId() >= 1001L);
            RewindHooks.threadJoin(leafInh, "AF03.java", 8);

            // 2-level hierarchy: Leaf calling super.getState()/getId() when Mid overrides still calls Mid
            Thread leafOver = (Thread) leafOverCls.getConstructor().newInstance();
            assertEquals(Thread.State.BLOCKED, leafOver.getState());
            assertEquals(-77L, leafOver.getId());
        });
        assertEquals("pass", res.status, describe(res));
        List<CanonicalEvent> events = readEvents(cfg.runDir);
        boolean sawGetStatePoint = false;
        for (CanonicalEvent ev : events) {
            if ("thread.getState".equals(ev.op)) {
                sawGetStatePoint = true;
                break;
            }
        }
        assertTrue(sawGetStatePoint, "super.getState() must record thread.getState scheduling point");
        assertFalse(hasDataRaceOn(events, "WaveAF$Super#intRead"),
                "super.isInterrupted() must transfer interruptHb");
    }

    // -------------------------------------------------------------------------
    // 4. AF-JVM-04: Public STPE queue remove/contains must NOT match rawRunnable
    // -------------------------------------------------------------------------

    @Test
    void scheduledPoolRemoveAndContainsDoNotMatchRawCommandAndDoNotStrandFuture(@TempDir Path dir)
            throws Throwable {
        RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("af04"), 401L), sched -> {
            RewindScheduledThreadPoolExecutor stpe = new RewindScheduledThreadPoolExecutor(1);
            stpe.setRemoveOnCancelPolicy(true);
            try {
                AtomicInteger runs = new AtomicInteger(0);
                Runnable cmd1 = runs::incrementAndGet;
                Runnable cmd2 = () -> {};
                Runnable cmd3 = () -> {};

                ScheduledFuture<?> sf1 = stpe.schedule(cmd1, 80L, TimeUnit.MILLISECONDS);
                ScheduledFuture<?> sf2 = stpe.schedule(cmd2, 5L, TimeUnit.SECONDS);
                ScheduledFuture<?> sf3 = stpe.schedule(cmd3, 5L, TimeUnit.SECONDS);

                // Public queue contains/remove must not match original raw Runnable
                assertFalse(stpe.getQueue().contains(cmd1));
                assertFalse(stpe.remove(cmd1));
                assertFalse(stpe.getQueue().remove(cmd1));
                assertTrue(stpe.getQueue().contains(sf1));
                assertEquals(3, stpe.getQueue().size());

                // Public queue remove/contains MUST still match the ScheduledFuture itself
                assertTrue(stpe.remove((Runnable) sf2));
                assertFalse(stpe.getQueue().contains(sf2));
                assertEquals(2, stpe.getQueue().size());

                // Internal cancellation lookup (separate from matchesTask) still removes cancelled sf3
                assertTrue(sf3.cancel(false));
                assertFalse(stpe.getQueue().contains(sf3));
                assertEquals(1, stpe.getQueue().size());

                // sf1 was NOT stranded by remove(cmd1); it runs normally after 80ms virtual time
                assertNull(sf1.get());
                assertEquals(1, runs.get());
                assertTrue(stpe.getQueue().isEmpty());
            } finally {
                stpe.shutdownNow();
                assertTrue(stpe.awaitTermination(5L, TimeUnit.SECONDS));
            }
        });
        assertEquals("pass", res.status, describe(res));
    }

    // -------------------------------------------------------------------------
    // 5. AF-JVM-05: ScheduledThreadPoolExecutor decorateTask hooks queue & return
    //    decorated RunnableScheduledFuture preserving metadata & periodic identity
    // -------------------------------------------------------------------------

    @Test
    void scheduledPoolInvokesDecorateTaskHooksAndPreservesMetadataAndPeriodicIdentity(@TempDir Path dir)
            throws Throwable {
        final class CustomFuture<V> implements RunnableScheduledFuture<V> {
            final RunnableScheduledFuture<V> delegate;
            final AtomicInteger runCalls = new AtomicInteger(0);
            final AtomicInteger cancelCalls = new AtomicInteger(0);

            CustomFuture(RunnableScheduledFuture<V> delegate) {
                this.delegate = delegate;
            }

            @Override public boolean isPeriodic() { return delegate.isPeriodic(); }
            @Override public long getDelay(TimeUnit unit) { return delegate.getDelay(unit); }
            @Override public int compareTo(Delayed o) { return delegate.compareTo(o); }
            @Override public void run() {
                runCalls.incrementAndGet();
                delegate.run();
            }
            @Override public boolean cancel(boolean mayInterruptIfRunning) {
                cancelCalls.incrementAndGet();
                return delegate.cancel(mayInterruptIfRunning);
            }
            @Override public boolean isCancelled() { return delegate.isCancelled(); }
            @Override public boolean isDone() { return delegate.isDone(); }
            @Override public V get() throws InterruptedException, ExecutionException { return delegate.get(); }
            @Override public V get(long timeout, TimeUnit unit)
                    throws InterruptedException, ExecutionException, TimeoutException {
                return delegate.get(timeout, unit);
            }
        }

        RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("af05"), 501L), sched -> {
            AtomicInteger decorateRunnableCalls = new AtomicInteger(0);
            AtomicInteger decorateCallableCalls = new AtomicInteger(0);
            List<Runnable> beforeSeen = Collections.synchronizedList(new ArrayList<>());
            List<Runnable> afterSeen = Collections.synchronizedList(new ArrayList<>());

            RewindScheduledThreadPoolExecutor stpe = new RewindScheduledThreadPoolExecutor(1) {
                @Override
                protected <V> RunnableScheduledFuture<V> decorateTask(
                        Runnable runnable, RunnableScheduledFuture<V> task) {
                    decorateRunnableCalls.incrementAndGet();
                    return new CustomFuture<>(task);
                }

                @Override
                protected <V> RunnableScheduledFuture<V> decorateTask(
                        Callable<V> callable, RunnableScheduledFuture<V> task) {
                    decorateCallableCalls.incrementAndGet();
                    return new CustomFuture<>(task);
                }

                @Override
                protected void beforeExecute(Thread t, Runnable r) {
                    beforeSeen.add(r);
                    super.beforeExecute(t, r);
                }

                @Override
                protected void afterExecute(Runnable r, Throwable t) {
                    afterSeen.add(r);
                    super.afterExecute(r, t);
                }
            };

            try {
                // 1) Runnable and Callable one-shot decoration + return identity
                AtomicInteger runnableRan = new AtomicInteger(0);
                ScheduledFuture<?> sfRun = stpe.schedule(
                        (Runnable) runnableRan::incrementAndGet, 20L, TimeUnit.MILLISECONDS);
                assertInstanceOf(CustomFuture.class, sfRun);
                assertEquals(1, decorateRunnableCalls.get());

                ScheduledFuture<String> sfCall = stpe.schedule(
                        (Callable<String>) () -> "ok", 25L, TimeUnit.MILLISECONDS);
                assertInstanceOf(CustomFuture.class, sfCall);
                assertEquals(1, decorateCallableCalls.get());

                Future<?> sfSubRun = stpe.submit((Runnable) () -> {});
                assertInstanceOf(CustomFuture.class, sfSubRun);
                Future<Integer> sfSubRes = stpe.submit(() -> {}, 9);
                assertInstanceOf(CustomFuture.class, sfSubRes);
                Future<String> sfSubCall = stpe.submit((Callable<String>) () -> "sub");
                assertInstanceOf(CustomFuture.class, sfSubCall);

                assertNull(sfRun.get());
                assertEquals("ok", sfCall.get());
                assertNull(sfSubRun.get());
                assertEquals(Integer.valueOf(9), sfSubRes.get());
                assertEquals("sub", sfSubCall.get());
                assertEquals(1, runnableRan.get());
                assertEquals(1, ((CustomFuture<?>) sfRun).runCalls.get());
                assertEquals(1, ((CustomFuture<?>) sfCall).runCalls.get());
                assertTrue(beforeSeen.contains(sfRun) && afterSeen.contains(sfRun));
                assertTrue(beforeSeen.contains(sfCall) && afterSeen.contains(sfCall));

                // 2) Metadata: removeOnCancel works on decorated future
                stpe.setRemoveOnCancelPolicy(true);
                ScheduledFuture<?> sfCancel = stpe.schedule(() -> {}, 10L, TimeUnit.SECONDS);
                assertTrue(stpe.getQueue().contains(sfCancel));
                assertTrue(sfCancel.cancel(false));
                assertFalse(stpe.getQueue().contains(sfCancel));

                // 3) Periodic requeue preserves decorated identity across multiple ticks
                beforeSeen.clear();
                afterSeen.clear();
                RewindCountDownLatch threeTicks = new RewindCountDownLatch(3);
                AtomicInteger tickCount = new AtomicInteger(0);
                ScheduledFuture<?> periodic = stpe.scheduleAtFixedRate(() -> {
                    tickCount.incrementAndGet();
                    threeTicks.countDown();
                }, 0L, 15L, TimeUnit.MILLISECONDS);
                assertInstanceOf(CustomFuture.class, periodic);
                CustomFuture<?> customPeriodic = (CustomFuture<?>) periodic;
                assertTrue(threeTicks.await(5L, TimeUnit.SECONDS));
                assertTrue(periodic.cancel(false));
                assertTrue(customPeriodic.runCalls.get() >= 3,
                        "Expected >= 3 decorated periodic runs, got " + customPeriodic.runCalls.get());
                int sameBefore = 0;
                for (Runnable r : beforeSeen) {
                    if (r == periodic) sameBefore++;
                }
                int sameAfter = 0;
                for (Runnable r : afterSeen) {
                    if (r == periodic) sameAfter++;
                }
                assertTrue(sameBefore >= 3, "beforeExecute must see decorated future on requeues");
                assertTrue(sameAfter >= 3, "afterExecute must see decorated future on requeues");

                // 4) Shutdown policies purge & cancel decorated delayed/periodic tasks
                stpe.setExecuteExistingDelayedTasksAfterShutdownPolicy(false);
                stpe.setContinueExistingPeriodicTasksAfterShutdownPolicy(false);
                ScheduledFuture<?> sfShutdownDelayed = stpe.schedule(() -> {}, 5L, TimeUnit.SECONDS);
                ScheduledFuture<?> sfShutdownPeriodic = stpe.scheduleWithFixedDelay(
                        () -> {}, 5L, 5L, TimeUnit.SECONDS);
                stpe.shutdown();
                assertTrue(sfShutdownDelayed.isCancelled());
                assertTrue(sfShutdownPeriodic.isCancelled());
                assertTrue(((CustomFuture<?>) sfShutdownDelayed).cancelCalls.get() >= 1);
                assertTrue(((CustomFuture<?>) sfShutdownPeriodic).cancelCalls.get() >= 1);
                assertTrue(stpe.awaitTermination(5L, TimeUnit.SECONDS));
            } finally {
                stpe.shutdownNow();
            }
        });
        assertEquals("pass", res.status, describe(res));
    }

    // -------------------------------------------------------------------------
    // 6. AF-JVM-06: Explicit ThreadFactory returning null propagates false
    //    worker-creation result without falling back to new RewindThread(...)
    // -------------------------------------------------------------------------

    @Test
    void threadFactoryReturningNullPropagatesFalseWithoutSilentFallback(@TempDir Path dir)
            throws Throwable {
        RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("af06"), 601L), sched -> {
            ThreadFactory refuseAll = r -> null;
            ThreadFactory allowOnce = new ThreadFactory() {
                final AtomicInteger n = new AtomicInteger(0);
                @Override
                public Thread newThread(Runnable r) {
                    return n.getAndIncrement() == 0 ? new RewindThread(r, "af06-once") : null;
                }
            };

            // 1) RewindThreadPoolExecutor: refuseAll
            AtomicInteger rejectedCount = new AtomicInteger(0);
            RejectedExecutionHandler counterReject = (r, e) -> rejectedCount.incrementAndGet();
            RewindThreadPoolExecutor tpe = new RewindThreadPoolExecutor(
                    2, 3, 60L, TimeUnit.SECONDS, new ArrayBlockingQueue<>(1), refuseAll, counterReject);
            try {
                assertFalse(tpe.prestartCoreThread());
                assertEquals(0, tpe.prestartAllCoreThreads());
                assertEquals(0, tpe.getPoolSize());
                assertEquals(0, tpe.getLargestPoolSize());

                // First task enters queue after core spawn returns false; second task fails queue + max spawn -> rejected
                tpe.execute(() -> {});
                assertEquals(0, tpe.getPoolSize());
                assertEquals(1, tpe.getQueue().size());
                tpe.execute(() -> {});
                assertEquals(1, rejectedCount.get());
                assertEquals(0, tpe.getPoolSize());

                // setCorePoolSize with queued tasks must break cleanly when factory refuses
                tpe.setCorePoolSize(3);
                assertEquals(0, tpe.getPoolSize());
            } finally {
                tpe.shutdownNow();
                assertTrue(tpe.awaitTermination(5L, TimeUnit.SECONDS));
            }

            // RewindThreadPoolExecutor: allowOnce stops at 1 worker
            RewindThreadPoolExecutor tpeOnce = new RewindThreadPoolExecutor(
                    3, 3, 60L, TimeUnit.SECONDS, new ArrayBlockingQueue<>(4), allowOnce);
            try {
                assertEquals(1, tpeOnce.prestartAllCoreThreads());
                assertEquals(1, tpeOnce.getPoolSize());
            } finally {
                tpeOnce.shutdownNow();
                assertTrue(tpeOnce.awaitTermination(5L, TimeUnit.SECONDS));
            }

            // RewindThreadPoolExecutor with no factory (getThreadFactory() == null) still creates default worker
            RewindThreadPoolExecutor tpeNoFactory = new RewindThreadPoolExecutor(
                    1, 1, 60L, TimeUnit.SECONDS, new ArrayBlockingQueue<>(2)) {
                @Override
                public ThreadFactory getThreadFactory() {
                    return null;
                }
            };
            try {
                assertTrue(tpeNoFactory.prestartCoreThread());
                assertEquals(1, tpeNoFactory.getPoolSize());
            } finally {
                tpeNoFactory.shutdownNow();
                assertTrue(tpeNoFactory.awaitTermination(5L, TimeUnit.SECONDS));
            }

            // 2) RewindScheduledThreadPoolExecutor: refuseAll & allowOnce
            RewindScheduledThreadPoolExecutor stpeRefuse = new RewindScheduledThreadPoolExecutor(3, refuseAll);
            try {
                assertFalse(stpeRefuse.prestartCoreThread());
                assertEquals(0, stpeRefuse.prestartAllCoreThreads());
                assertEquals(0, stpeRefuse.getPoolSize());
                stpeRefuse.schedule(() -> {}, 0L, TimeUnit.MILLISECONDS);
                assertEquals(0, stpeRefuse.getPoolSize());
                stpeRefuse.setCorePoolSize(5);
                assertEquals(0, stpeRefuse.getPoolSize());
            } finally {
                stpeRefuse.shutdownNow();
                assertTrue(stpeRefuse.awaitTermination(5L, TimeUnit.SECONDS));
            }

            ThreadFactory allowTwo = new ThreadFactory() {
                final AtomicInteger n = new AtomicInteger(0);
                @Override
                public Thread newThread(Runnable r) {
                    int idx = n.getAndIncrement();
                    return idx < 2 ? new RewindThread(r, "af06-stpe-" + idx) : null;
                }
            };
            RewindScheduledThreadPoolExecutor stpeTwo = new RewindScheduledThreadPoolExecutor(4, allowTwo);
            try {
                assertEquals(2, stpeTwo.prestartAllCoreThreads());
                assertEquals(2, stpeTwo.getPoolSize());
                assertEquals(2, stpeTwo.getLargestPoolSize());
            } finally {
                stpeTwo.shutdownNow();
                assertTrue(stpeTwo.awaitTermination(5L, TimeUnit.SECONDS));
            }

            // 3) RewindExecutor directly with null-returning factory
            RewindExecutor rawExec = new RewindExecutor(2, refuseAll);
            try {
                Method prestartCore = RewindExecutor.class.getDeclaredMethod("prestartCoreWorker");
                prestartCore.setAccessible(true);
                assertFalse((Boolean) prestartCore.invoke(rawExec));
                assertEquals(0, rawExec.getPoolSize());
                rawExec.execute(() -> {});
                assertEquals(0, rawExec.getPoolSize());
                assertEquals(0, rawExec.getLargestPoolSize());
            } finally {
                rawExec.shutdownNow();
                assertTrue(rawExec.awaitTermination(5L, TimeUnit.SECONDS));
            }
        });
        assertEquals("pass", res.status, describe(res));
    }

    // -------------------------------------------------------------------------
    // 7. AF-JVM-07: RewindExecutor & RewindScheduledThreadPoolExecutor maintain
    //    and expose getCompletedTaskCount(), getLargestPoolSize(), getTaskCount()
    // -------------------------------------------------------------------------

    @Test
    void scheduledExecutorAndRewindExecutorMaintainCompletedLargestAndTaskCounts(@TempDir Path dir)
            throws Throwable {
        RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("af07"), 701L), sched -> {
            // 1) RewindScheduledThreadPoolExecutor counters
            RewindScheduledThreadPoolExecutor stpe = new RewindScheduledThreadPoolExecutor(3);
            try {
                assertEquals(0, stpe.getLargestPoolSize());
                assertEquals(0L, stpe.getCompletedTaskCount());
                assertEquals(0L, stpe.getTaskCount());

                assertEquals(3, stpe.prestartAllCoreThreads());
                assertEquals(3, stpe.getPoolSize());
                assertEquals(3, stpe.getLargestPoolSize());

                // Shrink pool down to 1: largestPoolSize must remain 3
                stpe.setCorePoolSize(1);
                RewindCountDownLatch t1In = new RewindCountDownLatch(1);
                RewindCountDownLatch t1Gate = new RewindCountDownLatch(1);
                Future<?> f1 = stpe.submit(() -> {
                    t1In.countDown();
                    try {
                        assertTrue(t1Gate.await(5L, TimeUnit.SECONDS));
                    } catch (InterruptedException ignored) {
                    }
                });
                assertTrue(t1In.await(5L, TimeUnit.SECONDS));

                // Wait until excess idle workers retire down to 1
                while (stpe.getPoolSize() > 1) {
                    RewindHooks.threadYield("AF07.java", 1);
                }
                assertEquals(1, stpe.getPoolSize());
                assertEquals(3, stpe.getLargestPoolSize());

                Future<Integer> f2 = stpe.submit(() -> 42);
                ScheduledFuture<?> f3 = stpe.schedule(() -> {}, 40L, TimeUnit.MILLISECONDS);
                assertEquals(0L, stpe.getCompletedTaskCount());
                assertEquals(3L, stpe.getTaskCount());

                t1Gate.countDown();
                assertNull(f1.get());
                assertEquals(Integer.valueOf(42), f2.get());
                assertNull(f3.get());
                while (stpe.getCompletedTaskCount() < 3L || stpe.getActiveCount() > 0) {
                    RewindHooks.threadYield("AF07.java", 2);
                }
                assertEquals(3L, stpe.getCompletedTaskCount());
                assertEquals(3L, stpe.getTaskCount());

                // Periodic task increments completedTaskCount on each execution
                RewindCountDownLatch twoRuns = new RewindCountDownLatch(2);
                ScheduledFuture<?> periodic = stpe.scheduleAtFixedRate(
                        twoRuns::countDown, 0L, 20L, TimeUnit.MILLISECONDS);
                assertTrue(twoRuns.await(5L, TimeUnit.SECONDS));
                periodic.cancel(false);
                stpe.purge();
                while (stpe.getActiveCount() > 0) {
                    RewindHooks.threadYield("AF07.java", 3);
                }
                long completedAfterPeriodic = stpe.getCompletedTaskCount();
                assertTrue(completedAfterPeriodic >= 5L,
                        "Expected >= 5 completed tasks, got " + completedAfterPeriodic);
                assertEquals(completedAfterPeriodic, stpe.getTaskCount());
            } finally {
                stpe.shutdownNow();
                assertTrue(stpe.awaitTermination(5L, TimeUnit.SECONDS));
            }

            // 2) RewindExecutor counters directly
            RewindExecutor exec = new RewindExecutor(2, RewindHooks.defaultThreadFactory());
            try {
                assertEquals(0, exec.getLargestPoolSize());
                assertEquals(0L, exec.getCompletedTaskCount());
                assertEquals(0L, exec.getTaskCount());

                RewindCountDownLatch l1 = new RewindCountDownLatch(1);
                RewindCountDownLatch l2 = new RewindCountDownLatch(1);
                RewindCountDownLatch release = new RewindCountDownLatch(1);
                Future<?> a = exec.submit(() -> {
                    l1.countDown();
                    try { assertTrue(release.await(5L, TimeUnit.SECONDS)); } catch (InterruptedException ignored) {}
                });
                Future<?> b = exec.submit(() -> {
                    l2.countDown();
                    try { assertTrue(release.await(5L, TimeUnit.SECONDS)); } catch (InterruptedException ignored) {}
                });
                Future<String> c = exec.submit(() -> "done");
                assertTrue(l1.await(5L, TimeUnit.SECONDS));
                assertTrue(l2.await(5L, TimeUnit.SECONDS));

                assertEquals(2, exec.getLargestPoolSize());
                assertEquals(0L, exec.getCompletedTaskCount());
                assertEquals(3L, exec.getTaskCount());

                release.countDown();
                assertNull(a.get());
                assertNull(b.get());
                assertEquals("done", c.get());
                while (exec.getCompletedTaskCount() < 3L) {
                    RewindHooks.threadYield("AF07.java", 4);
                }
                assertEquals(3L, exec.getCompletedTaskCount());
                assertEquals(3L, exec.getTaskCount());
            } finally {
                exec.shutdownNow();
                assertTrue(exec.awaitTermination(5L, TimeUnit.SECONDS));
            }
        });
        assertEquals("pass", res.status, describe(res));
    }
}
