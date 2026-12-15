package dev.rewind;

import dev.rewind.agent.BytecodeCache;
import dev.rewind.agent.ClassSummaryIndex;
import dev.rewind.agent.RewindClassTransformer;
import dev.rewind.rt.EventLog;
import dev.rewind.rt.EventLog.CanonicalEvent;
import dev.rewind.rt.RewindArrayBlockingQueue;
import dev.rewind.rt.RewindCountDownLatch;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindInstrumentationCoverage;
import dev.rewind.rt.RewindLinkedBlockingDeque;
import dev.rewind.rt.RewindLinkedBlockingQueue;
import dev.rewind.rt.RewindPriorityBlockingQueue;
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
import java.io.Closeable;
import java.io.IOException;
import java.io.InputStream;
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
import java.util.concurrent.ArrayBlockingQueue;
import java.util.concurrent.BlockingQueue;
import java.util.concurrent.Callable;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.Future;
import java.util.concurrent.FutureTask;
import java.util.concurrent.RejectedExecutionException;
import java.util.concurrent.RejectedExecutionHandler;
import java.util.concurrent.RunnableFuture;
import java.util.concurrent.ScheduledFuture;
import java.util.concurrent.ThreadFactory;
import java.util.concurrent.ThreadPoolExecutor;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;
import java.util.concurrent.locks.LockSupport;

import static org.junit.jupiter.api.Assertions.*;

@Timeout(90)
public class WaveABJvmFixesTest {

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
                WaveABJvmFixesTest.class.getClassLoader(), rawMap, transMap);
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
        return res.status + ": " + res.failure.kind + " - " + res.failure.message;
    }

    private static final class RacePayload implements Comparable<RacePayload> {
        final String tag;

        RacePayload(String tag) {
            this.tag = tag;
        }

        @Override
        public int compareTo(RacePayload o) {
            return this.tag.compareTo(o.tag);
        }
    }

    // -------------------------------------------------------------------------
    // 1. AB-JVM-01: Per-slot deque HB order across front/back insert/poll/remove
    // -------------------------------------------------------------------------

    @Test
    void dequePerSlotClocksRespectFrontBackOrderAndOccurrenceRemovals(@TempDir Path dir) throws Throwable {
        // (a) putFirst(shared) by t1, putLast(shared) by t2 -> pollLast() acquires ONLY t2's clock
        {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("ab01-poll-last"), 101L);
            cfg.detectRaces = true;
            Object marker = new Object();

            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                RewindLinkedBlockingDeque<RacePayload> dq = new RewindLinkedBlockingDeque<>();
                RacePayload shared = new RacePayload("dup");
                AtomicInteger stage = new AtomicInteger(0);

                // Spawn consumer BEFORE t1/t2 run so consumer has no thread-spawn/join HB from t1 or t2.
                RewindThread consumer = spawn("ab01-consumer", () -> {
                    while (stage.getOpaque() != 2) {
                        RewindHooks.threadYield("AB01.java", 1);
                    }
                    assertSame(shared, dq.pollLast());
                    // Must acquire t2's clock (tail), NOT t1's clock (head)!
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "tailSafe", false, false, "AB01.java", 10);
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "headRace", false, false, "AB01.java", 11);
                });

                RewindThread t1 = spawn("ab01-t1", () -> {
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "headRace", true, false, "AB01.java", 2);
                    dq.putFirst(shared);
                    stage.setOpaque(1);
                });
                RewindThread t2 = spawn("ab01-t2", () -> {
                    while (stage.getOpaque() != 1) {
                        RewindHooks.threadYield("AB01.java", 3);
                    }
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "tailSafe", true, false, "AB01.java", 4);
                    dq.putLast(shared);
                    stage.setOpaque(2);
                });

                RewindHooks.threadJoin(t1, "AB01.java", 5);
                RewindHooks.threadJoin(t2, "AB01.java", 6);
                RewindHooks.threadJoin(consumer, "AB01.java", 7);
            });
            assertEquals("pass", res.status, describe(res));
            List<CanonicalEvent> events = readEvents(cfg.runDir);
            assertFalse(hasDataRaceOn(events, "WaveAB$Box#tailSafe"),
                    "pollLast() must acquire tail copy's HB clock");
            assertTrue(hasDataRaceOn(events, "WaveAB$Box#headRace"),
                    "pollLast() must NOT acquire head copy's HB clock");
        }

        // (b) addFirst(t2) before addFirst(t1) -> pollFirst() gets t1, pollLast() gets t2
        {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("ab01-addfirst-order"), 102L);
            cfg.detectRaces = true;
            Object marker = new Object();

            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                RewindLinkedBlockingDeque<RacePayload> dq = new RewindLinkedBlockingDeque<>();
                RacePayload shared = new RacePayload("dup");
                AtomicInteger stage = new AtomicInteger(0);

                RewindThread tailReader = spawn("ab01-tail-reader", () -> {
                    while (stage.getOpaque() != 2) {
                        RewindHooks.threadYield("AB01.java", 20);
                    }
                    assertSame(shared, dq.pollLast());
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "firstInsertedSafe", false, false, "AB01.java", 21);
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "secondInsertedRace", false, false, "AB01.java", 22);
                });

                RewindThread t2 = spawn("ab01-first-back", () -> {
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "firstInsertedSafe", true, false, "AB01.java", 23);
                    dq.addFirst(shared); // sits at tail once t1 calls addFirst
                    stage.setOpaque(1);
                });
                RewindThread t1 = spawn("ab01-second-front", () -> {
                    while (stage.getOpaque() != 1) {
                        RewindHooks.threadYield("AB01.java", 24);
                    }
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "secondInsertedRace", true, false, "AB01.java", 25);
                    dq.addFirst(shared); // sits at head
                    stage.setOpaque(2);
                });

                RewindHooks.threadJoin(t1, "AB01.java", 26);
                RewindHooks.threadJoin(t2, "AB01.java", 27);
                RewindHooks.threadJoin(tailReader, "AB01.java", 28);
            });
            assertEquals("pass", res.status, describe(res));
            List<CanonicalEvent> events = readEvents(cfg.runDir);
            assertFalse(hasDataRaceOn(events, "WaveAB$Box#firstInsertedSafe"));
            assertTrue(hasDataRaceOn(events, "WaveAB$Box#secondInsertedRace"));
        }

        // (c) removeLastOccurrence() removes tail copy and acquires tail clock (NOT head clock),
        //     and remaining copy via pollFirst() retains ONLY head clock (NOT tail clock).
        {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("ab01-remove-occ"), 103L);
            cfg.detectRaces = true;
            Object marker = new Object();

            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                RewindLinkedBlockingDeque<RacePayload> dq = new RewindLinkedBlockingDeque<>();
                RacePayload shared = new RacePayload("dup");
                AtomicInteger stage = new AtomicInteger(0);

                RewindThread remLast = spawn("ab01-remlast", () -> {
                    while (stage.getOpaque() != 2) {
                        RewindHooks.threadYield("AB01.java", 30);
                    }
                    assertTrue(dq.removeLastOccurrence(shared));
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "tailWrite", false, false, "AB01.java", 31);
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "headWriteLeak", false, false, "AB01.java", 32);
                    stage.setOpaque(3);
                });

                RewindThread pollHead = spawn("ab01-pollhead", () -> {
                    while (stage.getOpaque() != 3) {
                        RewindHooks.threadYield("AB01.java", 33);
                    }
                    assertSame(shared, dq.pollFirst());
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "headWrite", false, false, "AB01.java", 34);
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "tailWriteLeak", false, false, "AB01.java", 35);
                });

                RewindThread t1 = spawn("ab01-occ-t1", () -> {
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "headWrite", true, false, "AB01.java", 36);
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "headWriteLeak", true, false, "AB01.java", 37);
                    dq.addLast(shared);
                    stage.setOpaque(1);
                });
                RewindThread t2 = spawn("ab01-occ-t2", () -> {
                    while (stage.getOpaque() != 1) {
                        RewindHooks.threadYield("AB01.java", 38);
                    }
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "tailWrite", true, false, "AB01.java", 39);
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "tailWriteLeak", true, false, "AB01.java", 40);
                    dq.addLast(shared);
                    stage.setOpaque(2);
                });

                RewindHooks.threadJoin(t1, "AB01.java", 41);
                RewindHooks.threadJoin(t2, "AB01.java", 42);
                RewindHooks.threadJoin(remLast, "AB01.java", 43);
                RewindHooks.threadJoin(pollHead, "AB01.java", 44);
            });
            assertEquals("pass", res.status, describe(res));
            List<CanonicalEvent> events = readEvents(cfg.runDir);
            assertFalse(hasDataRaceOn(events, "WaveAB$Box#tailWrite"));
            assertTrue(hasDataRaceOn(events, "WaveAB$Box#headWriteLeak"));
            assertFalse(hasDataRaceOn(events, "WaveAB$Box#headWrite"));
            assertTrue(hasDataRaceOn(events, "WaveAB$Box#tailWriteLeak"));
        }
    }

    // -------------------------------------------------------------------------
    // 2. AB-JVM-02: Single-element peek/peekFirst/peekLast acquire only observed position
    // -------------------------------------------------------------------------

    @Test
    void peekAcquiresOnlyObservedSlotWhileBulkObservationsRemainSound(@TempDir Path dir) throws Throwable {
        // (a) RewindLinkedBlockingDeque peekFirst / peekLast with duplicate identical references
        {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("ab02-lbd-peek"), 201L);
            cfg.detectRaces = true;
            Object marker = new Object();

            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                RewindLinkedBlockingDeque<RacePayload> dq = new RewindLinkedBlockingDeque<>();
                RacePayload shared = new RacePayload("dup");
                AtomicInteger stage = new AtomicInteger(0);

                RewindThread frontPeeker = spawn("ab02-peek-first", () -> {
                    while (stage.getOpaque() != 2) {
                        RewindHooks.threadYield("AB02.java", 1);
                    }
                    assertSame(shared, dq.peekFirst());
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "frontField", false, false, "AB02.java", 2);
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "backFieldLeak", false, false, "AB02.java", 3);
                });

                RewindThread backPeeker = spawn("ab02-peek-last", () -> {
                    while (stage.getOpaque() != 2) {
                        RewindHooks.threadYield("AB02.java", 4);
                    }
                    assertSame(shared, dq.peekLast());
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "backField", false, false, "AB02.java", 5);
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "frontFieldLeak", false, false, "AB02.java", 6);
                });

                RewindThread bulkObserver = spawn("ab02-bulk", () -> {
                    while (stage.getOpaque() != 2) {
                        RewindHooks.threadYield("AB02.java", 7);
                    }
                    List<RacePayload> seen = new ArrayList<>();
                    dq.forEach(seen::add);
                    assertEquals(2, seen.size());
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "frontField", false, false, "AB02.java", 8);
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "backField", false, false, "AB02.java", 9);
                });

                RewindThread t1 = spawn("ab02-t1", () -> {
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "frontField", true, false, "AB02.java", 10);
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "frontFieldLeak", true, false, "AB02.java", 11);
                    dq.putLast(shared);
                    stage.setOpaque(1);
                });
                RewindThread t2 = spawn("ab02-t2", () -> {
                    while (stage.getOpaque() != 1) {
                        RewindHooks.threadYield("AB02.java", 12);
                    }
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "backField", true, false, "AB02.java", 13);
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "backFieldLeak", true, false, "AB02.java", 14);
                    dq.putLast(shared);
                    stage.setOpaque(2);
                });

                RewindHooks.threadJoin(t1, "AB02.java", 15);
                RewindHooks.threadJoin(t2, "AB02.java", 16);
                RewindHooks.threadJoin(frontPeeker, "AB02.java", 17);
                RewindHooks.threadJoin(backPeeker, "AB02.java", 18);
                RewindHooks.threadJoin(bulkObserver, "AB02.java", 19);
            });
            assertEquals("pass", res.status, describe(res));
            List<CanonicalEvent> events = readEvents(cfg.runDir);
            assertFalse(hasDataRaceOn(events, "WaveAB$Box#frontField"));
            assertFalse(hasDataRaceOn(events, "WaveAB$Box#backField"));
            assertTrue(hasDataRaceOn(events, "WaveAB$Box#backFieldLeak"),
                    "peekFirst() must NOT acquire tail duplicate's clock");
            assertTrue(hasDataRaceOn(events, "WaveAB$Box#frontFieldLeak"),
                    "peekLast() must NOT acquire head duplicate's clock");
        }

        // (b) RewindArrayBlockingQueue peek() acquires ONLY head copy, NOT second queued copy of same reference
        //     and RewindPriorityBlockingQueue peek() acquires ONLY root copy
        {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("ab02-abq-pbq-peek"), 202L);
            cfg.detectRaces = true;
            Object marker = new Object();

            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                RewindArrayBlockingQueue<RacePayload> abq = new RewindArrayBlockingQueue<>(4);
                RewindPriorityBlockingQueue<RacePayload> pbq = new RewindPriorityBlockingQueue<>();
                RacePayload shared = new RacePayload("dup");
                AtomicInteger stage = new AtomicInteger(0);

                RewindThread peeker = spawn("ab02-abq-peeker", () -> {
                    while (stage.getOpaque() != 2) {
                        RewindHooks.threadYield("AB02.java", 30);
                    }
                    assertSame(shared, abq.peek());
                    assertSame(shared, pbq.peek());
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "abqFirst", false, false, "AB02.java", 31);
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "abqSecondLeak", false, false, "AB02.java", 32);
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "pbqFirst", false, false, "AB02.java", 33);
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "pbqSecondLeak", false, false, "AB02.java", 34);
                });

                RewindThread t1 = spawn("ab02-abq-t1", () -> {
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "abqFirst", true, false, "AB02.java", 35);
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "pbqFirst", true, false, "AB02.java", 36);
                    abq.put(shared);
                    pbq.put(shared);
                    stage.setOpaque(1);
                });
                RewindThread t2 = spawn("ab02-abq-t2", () -> {
                    while (stage.getOpaque() != 1) {
                        RewindHooks.threadYield("AB02.java", 37);
                    }
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "abqSecondLeak", true, false, "AB02.java", 38);
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "pbqSecondLeak", true, false, "AB02.java", 39);
                    abq.put(shared);
                    pbq.put(shared);
                    stage.setOpaque(2);
                });

                RewindHooks.threadJoin(t1, "AB02.java", 40);
                RewindHooks.threadJoin(t2, "AB02.java", 41);
                RewindHooks.threadJoin(peeker, "AB02.java", 42);
            });
            assertEquals("pass", res.status, describe(res));
            List<CanonicalEvent> events = readEvents(cfg.runDir);
            assertFalse(hasDataRaceOn(events, "WaveAB$Box#abqFirst"));
            assertTrue(hasDataRaceOn(events, "WaveAB$Box#abqSecondLeak"));
            assertFalse(hasDataRaceOn(events, "WaveAB$Box#pbqFirst"));
            assertTrue(hasDataRaceOn(events, "WaveAB$Box#pbqSecondLeak"));
        }
    }

    // -------------------------------------------------------------------------
    // 3. AB-JVM-03: ThreadPoolExecutor getQueue() removals reconcile taskHb
    // -------------------------------------------------------------------------

    @Test
    void threadPoolGetQueueRemovalsAndDiscardOldestDropDiscardedTaskClock(@TempDir Path dir) throws Throwable {
        // (a) DiscardOldestPolicy calling exec.getQueue().poll() must drop discarded copy's clock
        for (boolean useRewindQueue : new boolean[]{false, true}) {
            String tag = useRewindQueue ? "rewindq" : "jdkq";
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("ab03-discard-oldest-" + tag), 301L);
            cfg.detectRaces = true;
            Object marker = new Object();

            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                BlockingQueue<Runnable> wq = useRewindQueue
                        ? new RewindArrayBlockingQueue<>(1)
                        : new ArrayBlockingQueue<>(1);
                RewindThreadPoolExecutor exec = new RewindThreadPoolExecutor(
                        1, 1, 0L, TimeUnit.MILLISECONDS, wq, new ThreadPoolExecutor.DiscardOldestPolicy());
                try {
                    RewindCountDownLatch blockerStarted = new RewindCountDownLatch(1);
                    RewindCountDownLatch releaseBlocker = new RewindCountDownLatch(1);
                    exec.execute(() -> {
                        blockerStarted.countDown();
                        try {
                            assertTrue(releaseBlocker.await(5L, TimeUnit.SECONDS));
                        } catch (InterruptedException e) {
                            throw new RuntimeException(e);
                        }
                    });
                    assertTrue(blockerStarted.await(5L, TimeUnit.SECONDS));

                    AtomicInteger ranCount = new AtomicInteger(0);
                    Runnable sharedTask = () -> {
                        if (ranCount.incrementAndGet() == 1) {
                            RewindHooks.onFieldAccess(marker, "WaveAB$Box", "discardedWrite", false, false, "AB03.java", 1);
                        }
                    };
                    AtomicBoolean otherRan = new AtomicBoolean(false);
                    Runnable otherTask = () -> otherRan.setOpaque(true);

                    AtomicInteger stage = new AtomicInteger(0);
                    // Spawn t2, drainer, and t3 BEFORE t1 runs so none has spawn/join HB from t1 or t2.
                    RewindThread t2 = spawn("ab03-t2-" + tag, () -> {
                        while (stage.getOpaque() != 1) {
                            RewindHooks.threadYield("AB03.java", 2);
                        }
                        // Triggers DiscardOldestPolicy -> exec.getQueue().poll() drops t1's sharedTask!
                        exec.execute(otherTask);
                        stage.setOpaque(2);
                    });

                    RewindThread drainer = spawn("ab03-drainer-" + tag, () -> {
                        while (stage.getOpaque() != 2) {
                            RewindHooks.threadYield("AB03.java", 10);
                        }
                        // Remove otherTask from a separate thread so main never acquires t1/t2's clock!
                        assertSame(otherTask, exec.getQueue().poll());
                        assertFalse(otherRan.getOpaque());
                        stage.setOpaque(3);
                    });

                    RewindThread t3 = spawn("ab03-t3-" + tag, () -> {
                        while (stage.getOpaque() != 3) {
                            RewindHooks.threadYield("AB03.java", 3);
                        }
                        // Submits sharedTask fresh: must NOT inherit t1's discarded clock!
                        exec.execute(sharedTask);
                        stage.setOpaque(4);
                    });

                    RewindThread t1 = spawn("ab03-t1-" + tag, () -> {
                        RewindHooks.onFieldAccess(marker, "WaveAB$Box", "discardedWrite", true, false, "AB03.java", 4);
                        exec.execute(sharedTask);
                        stage.setOpaque(1);
                    });

                    while (stage.getOpaque() != 4) {
                        RewindHooks.threadYield("AB03.java", 6);
                    }
                    releaseBlocker.countDown();

                    RewindHooks.threadJoin(t1, "AB03.java", 7);
                    RewindHooks.threadJoin(t2, "AB03.java", 8);
                    RewindHooks.threadJoin(drainer, "AB03.java", 11);
                    RewindHooks.threadJoin(t3, "AB03.java", 9);
                } finally {
                    exec.shutdown();
                    assertTrue(exec.awaitTermination(5L, TimeUnit.SECONDS));
                }
            });
            assertEquals("pass", res.status, () -> tag + ": " + describe(res));
            assertTrue(hasDataRaceOn(readEvents(cfg.runDir), "WaveAB$Box#discardedWrite"),
                    tag + ": DiscardOldestPolicy getQueue().poll() must drop discarded task's clock");
        }

        // (b) Reconcile getQueue() removal paths: take(), remove(o), clear(), drainTo(), iterator().remove()
        //     including removing the 2nd duplicate copy via iterator().remove().
        for (boolean useRewindQueue : new boolean[]{false, true}) {
            String tag = useRewindQueue ? "rewindq" : "jdkq";
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("ab03-all-getqueue-paths-" + tag), 302L);
            cfg.detectRaces = true;
            Object marker = new Object();

            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                BlockingQueue<Runnable> wq = useRewindQueue
                        ? new RewindArrayBlockingQueue<>(8)
                        : new ArrayBlockingQueue<>(8);
                RewindThreadPoolExecutor exec = new RewindThreadPoolExecutor(
                        1, 1, 0L, TimeUnit.MILLISECONDS, wq);
                try {
                    RewindCountDownLatch blockerStarted = new RewindCountDownLatch(1);
                    RewindCountDownLatch releaseBlocker = new RewindCountDownLatch(1);
                    exec.execute(() -> {
                        blockerStarted.countDown();
                        try {
                            assertTrue(releaseBlocker.await(5L, TimeUnit.SECONDS));
                        } catch (InterruptedException e) {
                            throw new RuntimeException(e);
                        }
                    });
                    assertTrue(blockerStarted.await(5L, TimeUnit.SECONDS));

                    AtomicInteger execCalls = new AtomicInteger(0);
                    Runnable dup = () -> {
                        if (execCalls.incrementAndGet() == 1) {
                            RewindHooks.onFieldAccess(marker, "WaveAB$Box", "takeDrop", false, false, "AB03.java", 20);
                            RewindHooks.onFieldAccess(marker, "WaveAB$Box", "removeDrop", false, false, "AB03.java", 21);
                            RewindHooks.onFieldAccess(marker, "WaveAB$Box", "clearDrop", false, false, "AB03.java", 22);
                            RewindHooks.onFieldAccess(marker, "WaveAB$Box", "drainDrop", false, false, "AB03.java", 23);
                            RewindHooks.onFieldAccess(marker, "WaveAB$Box", "iterSecondDrop", false, false, "AB03.java", 24);
                            RewindHooks.onFieldAccess(marker, "WaveAB$Box", "iterFirstKept", false, false, "AB03.java", 25);
                        }
                    };

                    AtomicInteger stage = new AtomicInteger(0);
                    // Spawn releaser BEFORE writer/cleanSubmitter/iterSecondSubmitter so main's queue observations
                    // never flow into Worker 1 through releaseBlocker!
                    RewindThread releaser = spawn("ab03-releaser-" + tag, () -> {
                        while (stage.getOpaque() != 11) {
                            RewindHooks.threadYield("AB03.java", 29);
                        }
                        releaseBlocker.countDown();
                    });

                    RewindThread writer = spawn("ab03-paths-writer-" + tag, () -> {
                        RewindHooks.onFieldAccess(marker, "WaveAB$Box", "takeDrop", true, false, "AB03.java", 30);
                        exec.execute(dup);
                        stage.setOpaque(1);
                        while (stage.getOpaque() != 2) RewindHooks.threadYield("AB03.java", 31);

                        RewindHooks.onFieldAccess(marker, "WaveAB$Box", "removeDrop", true, false, "AB03.java", 32);
                        exec.execute(dup);
                        stage.setOpaque(3);
                        while (stage.getOpaque() != 4) RewindHooks.threadYield("AB03.java", 33);

                        RewindHooks.onFieldAccess(marker, "WaveAB$Box", "clearDrop", true, false, "AB03.java", 34);
                        exec.execute(dup);
                        stage.setOpaque(5);
                        while (stage.getOpaque() != 6) RewindHooks.threadYield("AB03.java", 35);

                        RewindHooks.onFieldAccess(marker, "WaveAB$Box", "drainDrop", true, false, "AB03.java", 36);
                        exec.execute(dup);
                        stage.setOpaque(7);
                    });

                    RewindThread cleanSubmitter = spawn("ab03-clean-" + tag, () -> {
                        while (stage.getOpaque() != 8) {
                            RewindHooks.threadYield("AB03.java", 37);
                        }
                        RewindHooks.onFieldAccess(marker, "WaveAB$Box", "iterFirstKept", true, false, "AB03.java", 38);
                        exec.execute(dup);
                        stage.setOpaque(9);
                    });

                    RewindThread iterSecondSubmitter = spawn("ab03-iter2-" + tag, () -> {
                        while (stage.getOpaque() != 9) {
                            RewindHooks.threadYield("AB03.java", 39);
                        }
                        RewindHooks.onFieldAccess(marker, "WaveAB$Box", "iterSecondDrop", true, false, "AB03.java", 40);
                        exec.execute(dup);
                        stage.setOpaque(10);
                    });

                    while (stage.getOpaque() != 1) RewindHooks.threadYield("AB03.java", 41);
                    assertSame(dup, exec.getQueue().take());
                    stage.setOpaque(2);

                    while (stage.getOpaque() != 3) RewindHooks.threadYield("AB03.java", 42);
                    assertTrue(exec.getQueue().remove(dup));
                    stage.setOpaque(4);

                    while (stage.getOpaque() != 5) RewindHooks.threadYield("AB03.java", 43);
                    exec.getQueue().clear();
                    assertTrue(exec.getQueue().isEmpty());
                    stage.setOpaque(6);

                    while (stage.getOpaque() != 7) RewindHooks.threadYield("AB03.java", 44);
                    List<Runnable> drained = new ArrayList<>();
                    assertEquals(1, exec.getQueue().drainTo(drained));
                    assertEquals(1, drained.size());
                    stage.setOpaque(8);

                    while (stage.getOpaque() != 10) RewindHooks.threadYield("AB03.java", 45);
                    assertEquals(2, exec.getQueue().size());
                    Iterator<Runnable> it = exec.getQueue().iterator();
                    assertSame(dup, it.next());
                    assertSame(dup, it.next());
                    it.remove(); // removes the 2nd copy (iterSecondSubmitter)!
                    assertEquals(1, exec.getQueue().size());
                    stage.setOpaque(11);

                    RewindHooks.threadJoin(releaser, "AB03.java", 49);
                    RewindHooks.threadJoin(writer, "AB03.java", 46);
                    RewindHooks.threadJoin(cleanSubmitter, "AB03.java", 47);
                    RewindHooks.threadJoin(iterSecondSubmitter, "AB03.java", 48);
                } finally {
                    exec.shutdown();
                    assertTrue(exec.awaitTermination(5L, TimeUnit.SECONDS));
                }
            });
            assertEquals("pass", res.status, () -> tag + ": " + describe(res));
            List<CanonicalEvent> events = readEvents(cfg.runDir);
            assertTrue(hasDataRaceOn(events, "WaveAB$Box#takeDrop"), tag);
            assertTrue(hasDataRaceOn(events, "WaveAB$Box#removeDrop"), tag);
            assertTrue(hasDataRaceOn(events, "WaveAB$Box#clearDrop"), tag);
            assertTrue(hasDataRaceOn(events, "WaveAB$Box#drainDrop"), tag);
            assertTrue(hasDataRaceOn(events, "WaveAB$Box#iterSecondDrop"),
                    tag + ": getQueue().iterator().remove() on 2nd duplicate copy must drop 2nd copy's clock");
            assertFalse(hasDataRaceOn(events, "WaveAB$Box#iterFirstKept"),
                    tag + ": 1st duplicate copy must retain its own clock when 2nd copy is removed");
        }
    }

    // -------------------------------------------------------------------------
    // 4. AB-JVM-04: Thread::yield method reference rewritten to RewindHooks.threadYield
    // -------------------------------------------------------------------------

    @Test
    void threadYieldMethodReferenceRoutesThroughRewindHooks(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("ab04-classes");
        Map<String, String> sources = new HashMap<>();
        sources.put("waveab/YieldSample.java",
                "package waveab;\n"
                + "public class YieldSample {\n"
                + "    public interface YieldIface {\n"
                + "        static Runnable yielder() { return Thread::yield; }\n"
                + "    }\n"
                + "    public static void yieldViaClassRef() {\n"
                + "        Runnable r = Thread::yield;\n"
                + "        r.run();\n"
                + "    }\n"
                + "    public static void yieldViaIfaceRef() {\n"
                + "        YieldIface.yielder().run();\n"
                + "    }\n"
                + "}\n");
        compileSources(classesDir, sources);
        ClassLoader loader = loadTransformedClasses(
                classesDir,
                new String[]{"waveab/YieldSample", "waveab/YieldSample$YieldIface"},
                "sync", true, false);
        Class<?> cls = Class.forName("waveab.YieldSample", true, loader);
        Method classRef = cls.getMethod("yieldViaClassRef");
        Method ifaceRef = cls.getMethod("yieldViaIfaceRef");

        RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("ab04-run"), 401L);
        RewindScheduler.SessionResult res = runSession(cfg, sched -> {
            AtomicInteger turns = new AtomicInteger(0);
            RewindThread worker = spawn("ab04-worker", () -> {
                for (int i = 0; i < 4; i++) {
                    turns.incrementAndGet();
                    ifaceRef.invoke(null);
                }
            });
            for (int i = 0; i < 4; i++) {
                classRef.invoke(null);
            }
            RewindHooks.threadJoin(worker, "AB04.java", 1);
            assertEquals(4, turns.get());
        });
        assertEquals("pass", res.status, describe(res));
        long yieldEvents = readEvents(cfg.runDir).stream()
                .filter(e -> "thread.yield".equals(e.op))
                .count();
        assertTrue(yieldEvents >= 8L,
                "Expected Thread::yield method references to route to RewindHooks.threadYield, saw " + yieldEvents);
    }

    // -------------------------------------------------------------------------
    // 5. AB-JVM-05: RewindScheduledThreadPoolExecutor prestartCoreThread / prestartAllCoreThreads
    // -------------------------------------------------------------------------

    @Test
    void scheduledThreadPoolPrestartsCooperativeWorkersWithoutSuperclassLeak(@TempDir Path dir) throws Throwable {
        List<Thread> createdThreads = Collections.synchronizedList(new ArrayList<>());
        RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("ab05"), 501L), sched -> {
            ThreadFactory tf = r -> {
                RewindThread t = new RewindThread(r, "ab05-worker-" + createdThreads.size());
                createdThreads.add(t);
                return t;
            };

            RewindScheduledThreadPoolExecutor stpe = new RewindScheduledThreadPoolExecutor(3, tf);
            try {
                assertEquals(0, stpe.getPoolSize());
                assertTrue(stpe.prestartCoreThread());
                assertEquals(1, stpe.getPoolSize());
                assertEquals(1, createdThreads.size());

                assertEquals(2, stpe.prestartAllCoreThreads());
                assertEquals(3, stpe.getPoolSize());
                assertEquals(3, createdThreads.size());

                // At core capacity: no more threads started
                assertFalse(stpe.prestartCoreThread());
                assertEquals(0, stpe.prestartAllCoreThreads());
                assertEquals(3, stpe.getPoolSize());

                for (Thread t : createdThreads) {
                    assertInstanceOf(RewindThread.class, t);
                    assertTrue(t.isAlive());
                }

                // Scheduled tasks run on the prestarted cooperative workers
                RewindCountDownLatch ran = new RewindCountDownLatch(3);
                for (int i = 0; i < 3; i++) {
                    stpe.schedule(ran::countDown, 1L, TimeUnit.MILLISECONDS);
                }
                assertTrue(ran.await(5L, TimeUnit.SECONDS));
            } finally {
                stpe.shutdown();
                assertTrue(stpe.awaitTermination(5L, TimeUnit.SECONDS));
                assertFalse(stpe.prestartCoreThread());
                assertEquals(0, stpe.prestartAllCoreThreads());
                assertEquals(0, stpe.getPoolSize());
                for (Thread t : createdThreads) {
                    RewindHooks.threadJoin(t, "AB05.java", 1);
                    assertFalse(RewindHooks.threadIsAlive(t),
                            "Prestarted cooperative worker must exit cleanly on shutdown");
                }
            }

            // corePoolSize = 0 does not prestart any thread
            RewindScheduledThreadPoolExecutor zero = new RewindScheduledThreadPoolExecutor(0, tf);
            try {
                assertFalse(zero.prestartCoreThread());
                assertEquals(0, zero.prestartAllCoreThreads());
                assertEquals(0, zero.getPoolSize());
            } finally {
                zero.shutdown();
                assertTrue(zero.awaitTermination(5L, TimeUnit.SECONDS));
            }
        });
        assertEquals("pass", res.status, describe(res));
        for (Thread t : createdThreads) {
            t.join(5_000L);
            assertFalse(t.isAlive(), "Prestarted cooperative worker OS thread must exit cleanly on shutdown");
        }
    }

    // -------------------------------------------------------------------------
    // 6. AB-JVM-06: Zero keepAliveTime retires eligible workers immediately
    // -------------------------------------------------------------------------

    @Test
    void zeroKeepAliveTimeRetiresEligibleWorkersImmediately(@TempDir Path dir) throws Throwable {
        RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("ab06"), 601L), sched -> {
            // (a) Non-core worker with keepAliveTime = 0L retires immediately once queue drains
            RewindThreadPoolExecutor exec = new RewindThreadPoolExecutor(
                    1, 2, 0L, TimeUnit.MILLISECONDS, new RewindArrayBlockingQueue<>(1));
            try {
                RewindCountDownLatch coreEntered = new RewindCountDownLatch(1);
                RewindCountDownLatch nonCoreEntered = new RewindCountDownLatch(1);
                RewindCountDownLatch releaseWorkers = new RewindCountDownLatch(1);
                RewindCountDownLatch queuedRan = new RewindCountDownLatch(1);

                exec.execute(() -> {
                    coreEntered.countDown();
                    try {
                        assertTrue(releaseWorkers.await(5L, TimeUnit.SECONDS));
                    } catch (InterruptedException e) {
                        throw new RuntimeException(e);
                    }
                });
                assertTrue(coreEntered.await(5L, TimeUnit.SECONDS));

                // Fill queue(1)
                exec.execute(queuedRan::countDown);
                // Overflow spawns non-core worker 2
                exec.execute(() -> {
                    nonCoreEntered.countDown();
                    try {
                        assertTrue(releaseWorkers.await(5L, TimeUnit.SECONDS));
                    } catch (InterruptedException e) {
                        throw new RuntimeException(e);
                    }
                });
                assertTrue(nonCoreEntered.await(5L, TimeUnit.SECONDS));
                assertEquals(2, exec.getPoolSize());

                releaseWorkers.countDown();
                assertTrue(queuedRan.await(5L, TimeUnit.SECONDS));

                // Allow workers to drain queue and check keepAlive=0 retirement (no virtual clock advance!)
                for (int i = 0; i < 20 && exec.getPoolSize() > 1; i++) {
                    RewindHooks.threadYield("AB06.java", 1);
                }
                assertEquals(1, exec.getPoolSize(),
                        "Non-core worker with keepAliveTime=0 must retire immediately instead of awaiting forever");
            } finally {
                exec.shutdownNow();
                assertTrue(exec.awaitTermination(5L, TimeUnit.SECONDS));
            }

            // (b) corePoolSize = 0 with keepAliveTime = 0L retires worker to 0 immediately
            RewindThreadPoolExecutor zeroCore = new RewindThreadPoolExecutor(
                    0, 2, 0L, TimeUnit.MILLISECONDS, new RewindLinkedBlockingQueue<>());
            try {
                RewindCountDownLatch done1 = new RewindCountDownLatch(1);
                zeroCore.execute(done1::countDown);
                assertTrue(done1.await(5L, TimeUnit.SECONDS));
                for (int i = 0; i < 20 && zeroCore.getPoolSize() > 0; i++) {
                    RewindHooks.threadYield("AB06.java", 2);
                }
                assertEquals(0, zeroCore.getPoolSize(),
                        "corePoolSize=0 worker with keepAliveTime=0 must retire immediately to 0");

                // Subsequent submission still spawns a fresh worker cleanly
                RewindCountDownLatch done2 = new RewindCountDownLatch(1);
                zeroCore.execute(done2::countDown);
                assertTrue(done2.await(5L, TimeUnit.SECONDS));
            } finally {
                zeroCore.shutdownNow();
                assertTrue(zeroCore.awaitTermination(5L, TimeUnit.SECONDS));
            }
        });
        assertEquals("pass", res.status, describe(res));
    }

    // -------------------------------------------------------------------------
    // 7. AB-JVM-07: RewindThreadPoolExecutor.purge() removes cancelled Futures & drops clocks
    // -------------------------------------------------------------------------

    private static final class ReusableFutureTask implements RunnableFuture<Void> {
        private final Runnable body;
        private volatile boolean cancelled = false;

        ReusableFutureTask(Runnable body) {
            this.body = body;
        }

        void resetCancelledForResubmit() {
            cancelled = false;
        }

        @Override public boolean cancel(boolean mayInterruptIfRunning) {
            cancelled = true;
            return true;
        }
        @Override public boolean isCancelled() { return cancelled; }
        @Override public boolean isDone() { return cancelled; }
        @Override public Void get() { return null; }
        @Override public Void get(long timeout, TimeUnit unit) { return null; }
        @Override public void run() { body.run(); }
    }

    @Test
    void threadPoolPurgeRemovesCancelledFuturesAndDiscardsPublicationSlots(@TempDir Path dir) throws Throwable {
        RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("ab07"), 701L);
        cfg.detectRaces = true;
        Object marker = new Object();

        RewindScheduler.SessionResult res = runSession(cfg, sched -> {
            RewindThreadPoolExecutor exec = new RewindThreadPoolExecutor(
                    1, 1, 0L, TimeUnit.MILLISECONDS, new RewindLinkedBlockingQueue<>());
            try {
                RewindCountDownLatch blockerStarted = new RewindCountDownLatch(1);
                RewindCountDownLatch releaseBlocker = new RewindCountDownLatch(1);
                exec.execute(() -> {
                    blockerStarted.countDown();
                    try {
                        assertTrue(releaseBlocker.await(5L, TimeUnit.SECONDS));
                    } catch (InterruptedException e) {
                        throw new RuntimeException(e);
                    }
                });
                assertTrue(blockerStarted.await(5L, TimeUnit.SECONDS));

                // Standard submit() Future cancellation + purge
                Future<?> kept = exec.submit(() -> {});
                Future<?> cancelledStd = exec.submit(() -> {});
                assertTrue(cancelledStd.cancel(false));
                assertEquals(2, exec.getQueue().size());
                exec.purge();
                assertEquals(1, exec.getQueue().size());
                assertTrue(exec.getQueue().contains(kept));
                assertFalse(exec.getQueue().contains(cancelledStd));

                // Publication slot check: cancelled future written by t1, purged, then reset & resubmitted by t2
                AtomicBoolean bodyRan = new AtomicBoolean(false);
                ReusableFutureTask reusable = new ReusableFutureTask(() -> {
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "purgedField", false, false, "AB07.java", 1);
                    bodyRan.setOpaque(true);
                });
                AtomicInteger stage = new AtomicInteger(0);

                RewindThread t2 = spawn("ab07-resubmit", () -> {
                    while (stage.getOpaque() != 2) {
                        RewindHooks.threadYield("AB07.java", 2);
                    }
                    reusable.resetCancelledForResubmit();
                    exec.execute(reusable);
                    stage.setOpaque(3);
                });

                RewindThread t1 = spawn("ab07-cancel", () -> {
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "purgedField", true, false, "AB07.java", 3);
                    exec.execute(reusable);
                    assertTrue(reusable.cancel(false));
                    stage.setOpaque(1);
                });

                while (stage.getOpaque() != 1) {
                    RewindHooks.threadYield("AB07.java", 4);
                }
                assertEquals(2, exec.getQueue().size());
                exec.purge();
                assertEquals(1, exec.getQueue().size());
                assertFalse(exec.getQueue().contains(reusable));
                stage.setOpaque(2);

                while (stage.getOpaque() != 3) {
                    RewindHooks.threadYield("AB07.java", 5);
                }
                releaseBlocker.countDown();
                RewindHooks.threadJoin(t1, "AB07.java", 6);
                RewindHooks.threadJoin(t2, "AB07.java", 7);
                while (!bodyRan.getOpaque()) {
                    RewindHooks.threadYield("AB07.java", 8);
                }
            } finally {
                exec.shutdown();
                assertTrue(exec.awaitTermination(5L, TimeUnit.SECONDS));
            }
        });
        assertEquals("pass", res.status, describe(res));
        assertTrue(hasDataRaceOn(readEvents(cfg.runDir), "WaveAB$Box#purgedField"),
                "purge() must drop cancelled future's publication clock");
    }

    // -------------------------------------------------------------------------
    // 8. AB-JVM-08: Snapshot iterator.remove() removes EXACT occurrence returned by next()
    // -------------------------------------------------------------------------

    @Test
    void snapshotIteratorRemoveTargetsExactOccurrenceWithDuplicateReferences(@TempDir Path dir) throws Throwable {
        // (a) Forward iterator on RewindArrayBlockingQueue & RewindLinkedBlockingDeque
        for (boolean isDeque : new boolean[]{false, true}) {
            String tag = isDeque ? "lbd" : "abq";
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("ab08-fwd-" + tag), 801L);
            cfg.detectRaces = true;
            Object marker = new Object();

            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                BlockingQueue<RacePayload> q = isDeque
                        ? new RewindLinkedBlockingDeque<>(3)
                        : new RewindArrayBlockingQueue<>(3);
                RacePayload dup = new RacePayload("dup");
                RacePayload mid = new RacePayload("mid");
                AtomicInteger stage = new AtomicInteger(0);

                RewindThread consumer = spawn("ab08-consumer-" + tag, () -> {
                    while (stage.getOpaque() != 3) {
                        RewindHooks.threadYield("AB08.java", 1);
                    }
                    assertSame(dup, q.take());
                    assertSame(mid, q.take());
                    assertTrue(q.isEmpty());
                    // Remaining dup is the 1st occurrence (t1); must NOT inherit t2's clock!
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "firstDup", false, false, "AB08.java", 2);
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "secondDupLeak", false, false, "AB08.java", 3);
                });

                RewindThread t1 = spawn("ab08-t1-" + tag, () -> {
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "firstDup", true, false, "AB08.java", 4);
                    q.put(dup);
                    q.put(mid);
                    stage.setOpaque(1);
                });
                RewindThread t2 = spawn("ab08-t2-" + tag, () -> {
                    while (stage.getOpaque() != 1) {
                        RewindHooks.threadYield("AB08.java", 5);
                    }
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "secondDupLeak", true, false, "AB08.java", 6);
                    q.put(dup);
                    stage.setOpaque(2);
                });

                while (stage.getOpaque() != 2) {
                    RewindHooks.threadYield("AB08.java", 7);
                }

                // Queue is now full (cap=3): [dup(t1), mid, dup(t2)]. Remove the 2nd dup via iterator.
                Iterator<RacePayload> it = q.iterator();
                assertSame(dup, it.next());
                assertSame(mid, it.next());
                assertSame(dup, it.next());

                // Also verify a stale snapshot iterator's remove() after already removed is a no-op on other copies
                Iterator<RacePayload> staleIt = q.iterator();
                assertSame(dup, staleIt.next());
                assertSame(mid, staleIt.next());
                assertSame(dup, staleIt.next());

                it.remove();
                assertEquals(2, q.size());
                // Calling staleIt.remove() on the already-removed 2nd occurrence must NOT touch the 1st dup!
                staleIt.remove();
                assertEquals(2, q.size());
                assertEquals(Arrays.asList(dup, mid), new ArrayList<>(q));
                stage.setOpaque(3);

                RewindHooks.threadJoin(t1, "AB08.java", 8);
                RewindHooks.threadJoin(t2, "AB08.java", 9);
                RewindHooks.threadJoin(consumer, "AB08.java", 10);
            });
            assertEquals("pass", res.status, () -> tag + ": " + describe(res));
            List<CanonicalEvent> events = readEvents(cfg.runDir);
            assertFalse(hasDataRaceOn(events, "WaveAB$Box#firstDup"), tag);
            assertTrue(hasDataRaceOn(events, "WaveAB$Box#secondDupLeak"),
                    tag + ": removing 2nd dup via iterator().remove() must drop 2nd dup's clock");
        }

        // (b) RewindLinkedBlockingDeque.descendingIterator() removing the last-yielded (head) occurrence
        {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("ab08-desc"), 802L);
            cfg.detectRaces = true;
            Object marker = new Object();

            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                RewindLinkedBlockingDeque<RacePayload> dq = new RewindLinkedBlockingDeque<>(4);
                RacePayload dup = new RacePayload("dup");
                RacePayload mid = new RacePayload("mid");
                AtomicInteger stage = new AtomicInteger(0);

                RewindThread consumer = spawn("ab08-desc-consumer", () -> {
                    while (stage.getOpaque() != 4) {
                        RewindHooks.threadYield("AB08.java", 20);
                    }
                    assertSame(mid, dq.takeFirst());
                    assertSame(dup, dq.takeFirst());
                    assertTrue(dq.isEmpty());
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "descSecondKept", false, false, "AB08.java", 21);
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "descFirstRemoved", false, false, "AB08.java", 22);
                });

                RewindThread t1 = spawn("ab08-desc-t1", () -> {
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "descFirstRemoved", true, false, "AB08.java", 23);
                    dq.putLast(dup);
                    stage.setOpaque(1);
                });
                RewindThread t2 = spawn("ab08-desc-t2", () -> {
                    while (stage.getOpaque() != 2) {
                        RewindHooks.threadYield("AB08.java", 24);
                    }
                    RewindHooks.onFieldAccess(marker, "WaveAB$Box", "descSecondKept", true, false, "AB08.java", 25);
                    dq.putLast(dup);
                    stage.setOpaque(3);
                });

                while (stage.getOpaque() != 1) {
                    RewindHooks.threadYield("AB08.java", 26);
                }
                // main (not t1!) puts mid so taking mid does NOT leak t1's clock into consumer
                dq.putLast(mid);
                stage.setOpaque(2);
                while (stage.getOpaque() != 3) {
                    RewindHooks.threadYield("AB08.java", 30);
                }
                Iterator<RacePayload> desc = dq.descendingIterator();
                assertSame(dup, desc.next()); // tail (t2)
                assertSame(mid, desc.next()); // mid
                assertSame(dup, desc.next()); // head (t1)
                desc.remove(); // MUST remove head (t1), keeping tail (t2)!
                assertEquals(Arrays.asList(mid, dup), new ArrayList<>(dq));
                stage.setOpaque(4);

                RewindHooks.threadJoin(t1, "AB08.java", 27);
                RewindHooks.threadJoin(t2, "AB08.java", 28);
                RewindHooks.threadJoin(consumer, "AB08.java", 29);
            });
            assertEquals("pass", res.status, describe(res));
            List<CanonicalEvent> events = readEvents(cfg.runDir);
            assertFalse(hasDataRaceOn(events, "WaveAB$Box#descSecondKept"));
            assertTrue(hasDataRaceOn(events, "WaveAB$Box#descFirstRemoved"));
        }
    }

    // -------------------------------------------------------------------------
    // 9. AB-JVM-09: RewindScheduledThreadPoolExecutor routes rejections to current handler
    // -------------------------------------------------------------------------

    @Test
    void scheduledExecutorRoutesRejectionsToCurrentHandlerOutsideDelegateLock(@TempDir Path dir) throws Throwable {
        RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("ab09"), 901L), sched -> {
            // (a) DiscardPolicy supplied at construction
            RewindScheduledThreadPoolExecutor discardExec = new RewindScheduledThreadPoolExecutor(
                    1, new ThreadPoolExecutor.DiscardPolicy());
            discardExec.shutdown();
            assertTrue(discardExec.awaitTermination(5L, TimeUnit.SECONDS));
            AtomicBoolean ranAfterShutdown = new AtomicBoolean(false);
            ScheduledFuture<?> sf = discardExec.schedule(() -> ranAfterShutdown.set(true), 5L, TimeUnit.MILLISECONDS);
            assertNotNull(sf);
            assertFalse(sf.isDone());
            discardExec.execute(() -> ranAfterShutdown.set(true));
            discardExec.submit((Callable<Integer>) () -> {
                ranAfterShutdown.set(true);
                return 1;
            });
            discardExec.scheduleAtFixedRate(() -> ranAfterShutdown.set(true), 0L, 10L, TimeUnit.MILLISECONDS);
            discardExec.scheduleWithFixedDelay(() -> ranAfterShutdown.set(true), 0L, 10L, TimeUnit.MILLISECONDS);
            assertFalse(ranAfterShutdown.get());

            // (b) Custom handler set via setRejectedExecutionHandler invoked with owner outside delegate lock
            RewindScheduledThreadPoolExecutor customExec = new RewindScheduledThreadPoolExecutor(1);
            List<Runnable> rejectedTasks = new ArrayList<>();
            AtomicBoolean handlerObservedShutdownAndQueue = new AtomicBoolean(false);
            RejectedExecutionHandler customHandler = (r, executor) -> {
                assertSame(customExec, executor);
                // Calling owner methods inside handler verifies delegate lock is NOT held!
                assertTrue(executor.isShutdown());
                assertEquals(0, executor.getQueue().size());
                handlerObservedShutdownAndQueue.set(true);
                rejectedTasks.add(r);
            };
            customExec.setRejectedExecutionHandler(customHandler);
            assertSame(customHandler, customExec.getRejectedExecutionHandler());
            customExec.shutdown();
            assertTrue(customExec.awaitTermination(5L, TimeUnit.SECONDS));

            ScheduledFuture<?> f2 = customExec.schedule(() -> {}, 1L, TimeUnit.SECONDS);
            assertEquals(1, rejectedTasks.size());
            assertSame(f2, rejectedTasks.get(0));
            assertTrue(handlerObservedShutdownAndQueue.get());

            // (c) AbortPolicy throws RejectedExecutionException
            customExec.setRejectedExecutionHandler(new ThreadPoolExecutor.AbortPolicy());
            assertThrows(RejectedExecutionException.class,
                    () -> customExec.schedule(() -> {}, 1L, TimeUnit.SECONDS));
        });
        assertEquals("pass", res.status, describe(res));
    }

    // -------------------------------------------------------------------------
    // 10. AB-JVM-10: setCorePoolSize / setMaximumPoolSize bounds & coordination under lock
    // -------------------------------------------------------------------------

    @Test
    void threadPoolSizeSettersValidateBoundsAndCoordinateUnderLock(@TempDir Path dir) throws Throwable {
        RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("ab10"), 1001L), sched -> {
            RewindThreadPoolExecutor exec = new RewindThreadPoolExecutor(
                    2, 3, 10L, TimeUnit.SECONDS, new RewindLinkedBlockingQueue<>());
            try {
                assertThrows(IllegalArgumentException.class, () -> exec.setCorePoolSize(-1));
                assertThrows(IllegalArgumentException.class, () -> exec.setCorePoolSize(4));
                assertEquals(2, exec.getCorePoolSize());

                assertThrows(IllegalArgumentException.class, () -> exec.setMaximumPoolSize(0));
                assertThrows(IllegalArgumentException.class, () -> exec.setMaximumPoolSize(1));
                assertEquals(3, exec.getMaximumPoolSize());

                // Prestart 2 core workers, raise max=4, raise core=3 (prestart 3rd), then shrink core=1 & max=1
                assertEquals(2, exec.prestartAllCoreThreads());
                assertEquals(2, exec.getPoolSize());
                exec.setMaximumPoolSize(4);
                exec.setCorePoolSize(3);
                assertEquals(3, exec.prestartAllCoreThreads() + 2);
                assertEquals(3, exec.getPoolSize());

                exec.setCorePoolSize(1);
                exec.setMaximumPoolSize(1);
                for (int i = 0; i < 20 && exec.getPoolSize() > 1; i++) {
                    RewindHooks.threadYield("AB10.java", 1);
                }
                assertEquals(1, exec.getPoolSize(),
                        "Shrinking maximumPoolSize below active idle workers must wake and retire excess workers");

                // Concurrent setter race must never break 0 <= corePoolSize <= maximumPoolSize
                exec.setMaximumPoolSize(6);
                exec.setCorePoolSize(2);
                RewindThread coreMutator = spawn("ab10-core", () -> {
                    for (int target : new int[]{1, 5, 3, 6, 2}) {
                        try {
                            exec.setCorePoolSize(target);
                        } catch (IllegalArgumentException ignored) {
                        }
                        RewindHooks.threadYield("AB10.java", 2);
                    }
                });
                RewindThread maxMutator = spawn("ab10-max", () -> {
                    for (int target : new int[]{4, 2, 5, 1, 3}) {
                        try {
                            exec.setMaximumPoolSize(target);
                        } catch (IllegalArgumentException ignored) {
                        }
                        RewindHooks.threadYield("AB10.java", 3);
                    }
                });
                RewindHooks.threadJoin(coreMutator, "AB10.java", 4);
                RewindHooks.threadJoin(maxMutator, "AB10.java", 5);
                assertTrue(exec.getCorePoolSize() >= 0);
                assertTrue(exec.getCorePoolSize() <= exec.getMaximumPoolSize(),
                        "corePoolSize=" + exec.getCorePoolSize() + " must be <= maximumPoolSize=" + exec.getMaximumPoolSize());
            } finally {
                exec.shutdownNow();
                assertTrue(exec.awaitTermination(5L, TimeUnit.SECONDS));
            }
        });
        assertEquals("pass", res.status, describe(res));
    }

    // -------------------------------------------------------------------------
    // 11. AB-JVM-11: Concurrent two-thread suspendForExternalIo must not deadlock
    // -------------------------------------------------------------------------

    @Test
    void concurrentTwoThreadSuspendForExternalIoDoesNotDeadlockAndReplays(@TempDir Path dir) throws Throwable {
        // (a) Record + Replay (including out-of-order return in Replay exercising activeTid == -2 wait path)
        Path recordDir = dir.resolve("ab11-record");
        Path replayDir = dir.resolve("ab11-replay");
        final AtomicBoolean delayFirstReturn = new AtomicBoolean(false);

        SessionBody twoThreadIoBody = sched -> {
            CountDownLatch allowThread1Return = new CountDownLatch(1);
            CountDownLatch allowThread2Return = new CountDownLatch(1);
            AtomicBoolean t1EnteredIo = new AtomicBoolean(false);
            AtomicBoolean t2Finished = new AtomicBoolean(false);
            Closeable noopCancel = () -> {};

            RewindThread t2 = spawn("ab11-t2", () -> {
                while (!t1EnteredIo.get()) {
                    RewindHooks.threadYield("AB11.java", 1);
                }
                Object tok2 = sched.suspendForExternalIo("io.read", "AB11.java:2", noopCancel);
                try {
                    // Thread 1 is already in external.io and no other runnable/timer exists, so t2 MUST hand off.
                    assertNotNull(tok2);
                    // Signal Thread 1's external I/O to complete only AFTER Thread 2 has suspended!
                    allowThread1Return.countDown();
                    if (!delayFirstReturn.get()) {
                        assertTrue(allowThread2Return.await(5L, TimeUnit.SECONDS));
                    }
                } finally {
                    sched.resumeFromExternalIo(tok2);
                }
                t2Finished.set(true);
            });

            t1EnteredIo.set(true);
            Object tok1 = sched.suspendForExternalIo("io.write", "AB11.java:3", noopCancel);
            try {
                assertTrue(allowThread1Return.await(5L, TimeUnit.SECONDS));
                if (delayFirstReturn.get()) {
                    // In replay, let t2 reach resumeFromExternalIo first (claiming activeTid = -2)
                    // while t1 returns a few ms later and wakes externalIoCond.
                    LockSupport.parkNanos(TimeUnit.MILLISECONDS.toNanos(15L));
                }
            } finally {
                sched.resumeFromExternalIo(tok1);
            }
            allowThread2Return.countDown();
            RewindHooks.threadJoin(t2, "AB11.java", 4);
            assertTrue(t2Finished.get());
        };

        RewindScheduler.SessionConfig recCfg = baseConfig(recordDir, 1101L);
        recCfg.unmanagedBlockMs = 1_000L;
        RewindScheduler.SessionResult recRes = runSession(recCfg, twoThreadIoBody);
        assertEquals("pass", recRes.status, describe(recRes));

        delayFirstReturn.set(true);
        RewindScheduler.SessionConfig repCfg = baseConfig(replayDir, 1101L);
        repCfg.mode = RewindScheduler.Mode.REPLAY;
        repCfg.parentSchedulePath = recordDir.resolve("schedule.bin");
        repCfg.parentEventsPath = recordDir.resolve("events.jsonl");
        repCfg.unmanagedBlockMs = 2_000L;
        RewindScheduler.SessionResult repRes = runSession(repCfg, twoThreadIoBody);
        assertEquals("pass", repRes.status, describe(repRes));
        assertEquals(recRes.eventHash, repRes.eventHash,
                "Replay of concurrent two-thread external I/O must produce identical eventHash");

        // (b) Genuine eternal deadlock in concurrent external I/O must still be caught by watchdog
        //     when activeTid == -1 and both threads' ioCancel handles must be closed on abort.
        RewindScheduler.SessionConfig hangCfg = baseConfig(dir.resolve("ab11-hang"), 1102L);
        hangCfg.unmanagedBlockMs = 150L;
        hangCfg.abortUnwindMs = 1_000L;
        AtomicBoolean cancel1Closed = new AtomicBoolean(false);
        AtomicBoolean cancel2Closed = new AtomicBoolean(false);
        CountDownLatch hangLatch1 = new CountDownLatch(1);
        CountDownLatch hangLatch2 = new CountDownLatch(1);

        RewindScheduler.SessionResult hangRes = runSession(hangCfg, sched -> {
            AtomicBoolean t1In = new AtomicBoolean(false);
            RewindThread t2 = spawn("ab11-hang-t2", () -> {
                while (!t1In.get()) {
                    RewindHooks.threadYield("AB11.java", 10);
                }
                Object tok2 = sched.suspendForExternalIo("io.read", "AB11.java:11", () -> {
                    cancel2Closed.set(true);
                    hangLatch2.countDown();
                });
                try {
                    hangLatch2.await(5L, TimeUnit.SECONDS);
                } finally {
                    sched.resumeFromExternalIo(tok2);
                }
            });

            t1In.set(true);
            Object tok1 = sched.suspendForExternalIo("io.write", "AB11.java:12", () -> {
                cancel1Closed.set(true);
                hangLatch1.countDown();
            });
            try {
                hangLatch1.await(5L, TimeUnit.SECONDS);
            } finally {
                sched.resumeFromExternalIo(tok1);
            }
            RewindHooks.threadJoin(t2, "AB11.java", 13);
        });
        assertEquals("unmanaged_error", hangRes.status, describe(hangRes));
        assertNotNull(hangRes.failure);
        assertEquals("unmanaged_blocking", hangRes.failure.kind);
        assertTrue(cancel1Closed.get(), "Abort must close thread 1 ioCancel handle even when activeTid == -1");
        assertTrue(cancel2Closed.get(), "Abort must close thread 2 ioCancel handle even when activeTid == -1");
    }
}
