package dev.rewind;

import dev.rewind.agent.BytecodeCache;
import dev.rewind.agent.ClassSummaryIndex;
import dev.rewind.agent.RewindClassTransformer;
import dev.rewind.rt.EventLog;
import dev.rewind.rt.EventLog.CanonicalEvent;
import dev.rewind.rt.RewindArrayBlockingQueue;
import dev.rewind.rt.RewindCooperativeFuture;
import dev.rewind.rt.RewindCountDownLatch;
import dev.rewind.rt.RewindExecutor;
import dev.rewind.rt.RewindFutureTask;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindInstrumentationCoverage;
import dev.rewind.rt.RewindLinkedBlockingQueue;
import dev.rewind.rt.RewindScheduledThreadPoolExecutor;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindStaticUndoLog;
import dev.rewind.rt.RewindSynchronousQueue;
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
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.nio.ByteBuffer;
import java.nio.channels.ServerSocketChannel;
import java.nio.channels.SocketChannel;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.Callable;
import java.util.concurrent.CancellationException;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Future;
import java.util.concurrent.FutureTask;
import java.util.concurrent.RejectedExecutionException;
import java.util.concurrent.ScheduledExecutorService;
import java.util.concurrent.ThreadFactory;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;

import static org.junit.jupiter.api.Assertions.*;

@Timeout(90)
public class WaveZJvmFixesTest {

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
                WaveZJvmFixesTest.class.getClassLoader(), rawMap, transMap);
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
                    && ev.res.contains(fieldFragment)) {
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

    private static void closeQuietly(Closeable c) {
        if (c != null) {
            try {
                c.close();
            } catch (IOException ignored) {
            }
        }
    }

    // -------------------------------------------------------------------------
    // 1. Z-JVM-01: invokeAll() on fixed thread pools uses cooperative futures
    // -------------------------------------------------------------------------

    @Test
    void invokeAllOnFixedThreadPoolDoesNotDeadlockAndHonorsVirtualTimeout(@TempDir Path dir) throws Throwable {
        // (a) Direct runtime fixed pool: untimed + timed invokeAll + cooperative submit futures + JMM HB
        RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("z01-rt"), 101L);
        cfg.detectRaces = true;
        RewindScheduler.SessionResult res = runSession(cfg, sched -> {
            ExecutorService pool = RewindHooks.newFixedThreadPool(1);
            try {
                Future<String> submitted = pool.submit(() -> "submitted");
                assertInstanceOf(RewindFutureTask.class, submitted);
                assertInstanceOf(RewindCooperativeFuture.class, submitted);
                // Direct Future.get() (uninstrumented path, as in AbstractExecutorService) must not park OS thread
                assertEquals("submitted", submitted.get());

                Object hbMarker = new Object();
                List<Future<Integer>> results = pool.invokeAll(Arrays.asList(
                        () -> {
                            RewindHooks.threadSleep(5L, "Z01.java", 1);
                            RewindHooks.onFieldAccess(hbMarker, "WaveZ$Box", "invokeAllVal", true, false, "Z01.java", 2);
                            return 10;
                        },
                        () -> {
                            RewindHooks.threadSleep(5L, "Z01.java", 3);
                            return 20;
                        },
                        () -> {
                            throw new IllegalStateException("task-boom");
                        }
                ));
                assertEquals(3, results.size());
                for (Future<Integer> f : results) {
                    assertInstanceOf(RewindCooperativeFuture.class, f);
                    assertTrue(f.isDone());
                }
                assertEquals(10, results.get(0).get());
                assertEquals(20, results.get(1).get());
                ExecutionException ee = assertThrows(ExecutionException.class, () -> results.get(2).get());
                assertInstanceOf(IllegalStateException.class, ee.getCause());
                // HB edge from invokeAll task body to caller after invokeAll() returns
                RewindHooks.onFieldAccess(hbMarker, "WaveZ$Box", "invokeAllVal", false, false, "Z01.java", 4);

                // Timed invokeAll uses virtual clock: second task sleeping 200ms exceeds 25ms virtual timeout
                long startVTime = sched.getVirtualTimeNs();
                List<Future<String>> timed = pool.invokeAll(Arrays.asList(
                        () -> {
                            RewindHooks.threadSleep(5L, "Z01.java", 5);
                            return "fast";
                        },
                        () -> {
                            RewindHooks.threadSleep(200L, "Z01.java", 6);
                            return "slow";
                        }
                ), 25L, TimeUnit.MILLISECONDS);
                long elapsedVNs = sched.getVirtualTimeNs() - startVTime;
                assertEquals(2, timed.size());
                assertEquals("fast", timed.get(0).get());
                assertTrue(timed.get(1).isCancelled());
                assertThrows(CancellationException.class, () -> timed.get(1).get());
                assertTrue(elapsedVNs >= TimeUnit.MILLISECONDS.toNanos(24L)
                        && elapsedVNs < TimeUnit.MILLISECONDS.toNanos(200L),
                        "Timed invokeAll must honor virtual deadline, elapsedVNs=" + elapsedVNs);
            } finally {
                pool.shutdownNow();
                assertTrue(pool.awaitTermination(2L, TimeUnit.SECONDS));
            }
        });
        assertEquals("pass", res.status, describe(res));
        assertFalse(hasDataRaceOn(readEvents(cfg.runDir), "invokeAllVal"),
                "invokeAll() must establish HB from completed tasks to caller");

        // (b) Instrumented bytecode calling Executors.newFixedThreadPool(1) + invokeAll() + invokeAny()
        Path classesDir = dir.resolve("z01-classes");
        Map<String, String> sources = new HashMap<>();
        sources.put("pkg/FixedPoolInvokeAllSample.java",
                "package pkg;\n"
                + "import java.util.*;\n"
                + "import java.util.concurrent.*;\n"
                + "public class FixedPoolInvokeAllSample {\n"
                + "    public static List<Integer> run() throws Exception {\n"
                + "        ExecutorService pool = Executors.newFixedThreadPool(1);\n"
                + "        try {\n"
                + "            List<Future<Integer>> fs = pool.invokeAll(Arrays.asList(\n"
                + "                () -> { Thread.sleep(5); return 1; },\n"
                + "                () -> { Thread.sleep(5); return 2; },\n"
                + "                () -> 3\n"
                + "            ));\n"
                + "            List<Integer> out = new ArrayList<>();\n"
                + "            for (Future<Integer> f : fs) out.add(f.get());\n"
                + "            Integer any = pool.invokeAny(Arrays.asList(() -> 42));\n"
                + "            out.add(any);\n"
                + "            return out;\n"
                + "        } finally {\n"
                + "            pool.shutdownNow();\n"
                + "            pool.awaitTermination(2, TimeUnit.SECONDS);\n"
                + "        }\n"
                + "    }\n"
                + "}\n");
        compileSources(classesDir, sources);
        ClassLoader loader = loadTransformedClasses(
                classesDir, new String[]{"pkg/FixedPoolInvokeAllSample"}, "sync", true, false);
        Class<?> cls = Class.forName("pkg.FixedPoolInvokeAllSample", true, loader);
        Method runM = cls.getMethod("run");

        RewindScheduler.SessionResult instRes = runSession(baseConfig(dir.resolve("z01-inst"), 102L), sched -> {
            @SuppressWarnings("unchecked")
            List<Integer> got = (List<Integer>) runM.invoke(null);
            assertEquals(Arrays.asList(1, 2, 3, 42), got);
        });
        assertEquals("pass", instRes.status, describe(instRes));
    }

    // -------------------------------------------------------------------------
    // 2. Z-JVM-02: Synchronous executor must not claim 1 idle worker twice
    // -------------------------------------------------------------------------

    @Test
    void synchronousExecutorAcceptsAtMostOneHandoffPerIdleWorker(@TempDir Path dir) throws Throwable {
        // (a) maxPoolSize = 1 with SynchronousQueue: 1 idle worker can absorb 1 submission, 2nd must reject
        RewindScheduler.SessionResult boundedRes = runSession(baseConfig(dir.resolve("z02-bounded"), 201L), sched -> {
            RewindThreadPoolExecutor exec = new RewindThreadPoolExecutor(
                    0, 1, 60L, TimeUnit.SECONDS, new RewindSynchronousQueue<>());
            try {
                RewindCountDownLatch firstDone = new RewindCountDownLatch(1);
                exec.execute(firstDone::countDown);
                assertTrue(firstDone.await(2L, TimeUnit.SECONDS));
                // Give the single worker time to re-enter awaitNanos() as idleWorkers == 1
                RewindHooks.threadSleep(10L, "Z02.java", 1);
                assertEquals(1, exec.getPoolSize());

                RewindCountDownLatch holdWorker = new RewindCountDownLatch(1);
                RewindCountDownLatch secondStarted = new RewindCountDownLatch(1);
                // First submission claims the single idle worker via handoffQueue
                exec.execute(() -> {
                    secondStarted.countDown();
                    try {
                        holdWorker.await();
                    } catch (InterruptedException ignored) {
                    }
                });
                // Second back-to-back submission BEFORE worker wakes must NOT claim the same idle worker
                assertThrows(RejectedExecutionException.class, () -> exec.execute(() -> { }));

                holdWorker.countDown();
                assertTrue(secondStarted.await(2L, TimeUnit.SECONDS));
            } finally {
                exec.shutdownNow();
                assertTrue(exec.awaitTermination(2L, TimeUnit.SECONDS));
            }
        });
        assertEquals("pass", boundedRes.status, describe(boundedRes));

        // (b) Cached pool (maxPoolSize > 1): 2nd consecutive submission spawns a 2nd worker instead of deadlocking
        RewindScheduler.SessionResult cachedRes = runSession(baseConfig(dir.resolve("z02-cached"), 202L), sched -> {
            RewindThreadPoolExecutor exec = new RewindThreadPoolExecutor(
                    0, 4, 60L, TimeUnit.SECONDS, new RewindSynchronousQueue<>());
            try {
                RewindCountDownLatch warmupDone = new RewindCountDownLatch(1);
                exec.execute(warmupDone::countDown);
                assertTrue(warmupDone.await(2L, TimeUnit.SECONDS));
                RewindHooks.threadSleep(10L, "Z02.java", 2);
                assertEquals(1, exec.getPoolSize());

                RewindCountDownLatch task2Ran = new RewindCountDownLatch(1);
                RewindCountDownLatch bothDone = new RewindCountDownLatch(2);
                // Task 1 depends on Task 2 running concurrently on another worker
                exec.execute(() -> {
                    try {
                        assertTrue(task2Ran.await(5L, TimeUnit.SECONDS));
                    } catch (InterruptedException e) {
                        throw new RuntimeException(e);
                    } finally {
                        bothDone.countDown();
                    }
                });
                exec.execute(() -> {
                    task2Ran.countDown();
                    bothDone.countDown();
                });

                assertTrue(bothDone.await(5L, TimeUnit.SECONDS));
                assertEquals(2, exec.getPoolSize());
            } finally {
                exec.shutdownNow();
                assertTrue(exec.awaitTermination(2L, TimeUnit.SECONDS));
            }
        });
        assertEquals("pass", cachedRes.status, describe(cachedRes));
    }

    // -------------------------------------------------------------------------
    // 3. Z-JVM-03: Increasing corePoolSize starts workers for queued tasks
    // -------------------------------------------------------------------------

    @Test
    void increasingCorePoolSizeStartsWorkersForQueuedTasks(@TempDir Path dir) throws Throwable {
        RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("z03"), 301L), sched -> {
            // (a) Core=1, Max=4: Task 1 occupies worker 1 waiting on Tasks 2 & 3 in queue; setCorePoolSize(3) unblocks it
            RewindThreadPoolExecutor exec = new RewindThreadPoolExecutor(
                    1, 4, 0L, TimeUnit.MILLISECONDS, new RewindLinkedBlockingQueue<>());
            try {
                RewindCountDownLatch t1Started = new RewindCountDownLatch(1);
                RewindCountDownLatch queuedTasksDone = new RewindCountDownLatch(2);
                RewindCountDownLatch t1Done = new RewindCountDownLatch(1);

                exec.execute(() -> {
                    t1Started.countDown();
                    try {
                        assertTrue(queuedTasksDone.await(5L, TimeUnit.SECONDS));
                    } catch (InterruptedException e) {
                        throw new RuntimeException(e);
                    }
                    t1Done.countDown();
                });
                assertTrue(t1Started.await(2L, TimeUnit.SECONDS));

                exec.execute(queuedTasksDone::countDown);
                exec.execute(queuedTasksDone::countDown);
                assertEquals(1, exec.getPoolSize());
                assertEquals(2, exec.getQueue().size());

                exec.setCorePoolSize(3);
                assertEquals(3, exec.getPoolSize());
                assertTrue(t1Done.await(5L, TimeUnit.SECONDS));
            } finally {
                exec.shutdownNow();
                assertTrue(exec.awaitTermination(2L, TimeUnit.SECONDS));
            }

            // (b) Cap spawned workers at min(newCorePoolSize, currentWorkers + queue.size())
            RewindThreadPoolExecutor capped = new RewindThreadPoolExecutor(
                    1, 8, 0L, TimeUnit.MILLISECONDS, new RewindLinkedBlockingQueue<>());
            try {
                RewindCountDownLatch busy = new RewindCountDownLatch(1);
                RewindCountDownLatch release = new RewindCountDownLatch(1);
                capped.execute(() -> {
                    busy.countDown();
                    try {
                        release.await();
                    } catch (InterruptedException ignored) {
                    }
                });
                assertTrue(busy.await(2L, TimeUnit.SECONDS));

                // Hold lock indirectly? Just block worker 1, submit 1 task that would run on worker 2 once spawned,
                // verify pool size grows to min(6, 1 + 1) = 2 rather than 6.
                RewindCountDownLatch secondRan = new RewindCountDownLatch(1);
                capped.execute(secondRan::countDown);
                assertEquals(1, capped.getPoolSize());
                assertEquals(1, capped.getQueue().size());

                capped.setCorePoolSize(6);
                assertEquals(2, capped.getPoolSize(),
                        "setCorePoolSize must spawn at most min(newCorePoolSize, currentWorkers + queue.size())");
                assertTrue(secondRan.await(2L, TimeUnit.SECONDS));
                release.countDown();
            } finally {
                capped.shutdownNow();
                assertTrue(capped.awaitTermination(2L, TimeUnit.SECONDS));
            }
        });
        assertEquals("pass", res.status, describe(res));
    }

    // -------------------------------------------------------------------------
    // 4. Z-JVM-04: Abrupt non-core worker exit must not strand queued work
    // -------------------------------------------------------------------------

    @Test
    void abruptNonCoreWorkerExitReplacesWorkerWhenQueueNonEmpty(@TempDir Path dir) throws Throwable {
        RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("z04"), 401L), sched -> {
            AtomicReference<Throwable> uncaught = new AtomicReference<>();
            RewindCountDownLatch uncaughtSeen = new RewindCountDownLatch(1);
            ThreadFactory tf = r -> {
                RewindThread t = new RewindThread(r, "z04-worker");
                t.setUncaughtExceptionHandler((thr, ex) -> {
                    uncaught.set(ex);
                    uncaughtSeen.countDown();
                });
                return t;
            };

            // (a) Core=1, Max=2, bounded queue(1): core worker blocks waiting for queued task 2;
            // non-core worker 2 runs task 3 which dies abruptly -> replacement must drain task 2.
            RewindThreadPoolExecutor exec = new RewindThreadPoolExecutor(
                    1, 2, 0L, TimeUnit.MILLISECONDS, new RewindArrayBlockingQueue<>(1), tf);
            try {
                RewindCountDownLatch t1Started = new RewindCountDownLatch(1);
                RewindCountDownLatch t2Done = new RewindCountDownLatch(1);
                RewindCountDownLatch t1Done = new RewindCountDownLatch(1);

                exec.execute(() -> {
                    t1Started.countDown();
                    try {
                        assertTrue(t2Done.await(5L, TimeUnit.SECONDS));
                    } catch (InterruptedException e) {
                        throw new RuntimeException(e);
                    }
                    t1Done.countDown();
                });
                assertTrue(t1Started.await(2L, TimeUnit.SECONDS));

                // Task 2 fills the bounded queue(1)
                exec.execute(t2Done::countDown);
                // Task 3 overflows the queue, spawning non-core worker 2, and throws Error to exit abruptly
                AssertionError fatal = new AssertionError("non-core-abrupt-exit");
                exec.execute(() -> {
                    throw fatal;
                });

                assertTrue(uncaughtSeen.await(2L, TimeUnit.SECONDS));
                assertSame(fatal, uncaught.get());
                assertTrue(t1Done.await(5L, TimeUnit.SECONDS),
                        "Replacement worker must run queued Task 2 after non-core worker 2 died abruptly");
            } finally {
                exec.shutdown();
                assertTrue(exec.awaitTermination(5L, TimeUnit.SECONDS));
            }

            // (b) Abrupt worker exit after graceful shutdown() while queue still has tasks
            AtomicInteger deaths = new AtomicInteger(0);
            RewindCountDownLatch deathSeen = new RewindCountDownLatch(1);
            ThreadFactory tf2 = r -> {
                RewindThread t = new RewindThread(r, "z04-sd-worker");
                t.setUncaughtExceptionHandler((thr, ex) -> {
                    deaths.incrementAndGet();
                    deathSeen.countDown();
                });
                return t;
            };
            RewindThreadPoolExecutor sdExec = new RewindThreadPoolExecutor(
                    1, 2, 0L, TimeUnit.MILLISECONDS, new RewindArrayBlockingQueue<>(1), tf2);
            RewindCountDownLatch holdCore = new RewindCountDownLatch(1);
            RewindCountDownLatch coreBusy = new RewindCountDownLatch(1);
            RewindCountDownLatch queuedAfterShutdownRan = new RewindCountDownLatch(1);

            sdExec.execute(() -> {
                coreBusy.countDown();
                try {
                    assertTrue(holdCore.await(5L, TimeUnit.SECONDS));
                } catch (InterruptedException e) {
                    throw new RuntimeException(e);
                }
            });
            assertTrue(coreBusy.await(2L, TimeUnit.SECONDS));
            sdExec.execute(queuedAfterShutdownRan::countDown);
            sdExec.execute(() -> {
                throw new AssertionError("shutdown-non-core-boom");
            });
            sdExec.shutdown();

            assertTrue(deathSeen.await(2L, TimeUnit.SECONDS));
            assertEquals(1, deaths.get());
            assertTrue(queuedAfterShutdownRan.await(5L, TimeUnit.SECONDS),
                    "Replacement worker must still run queued task after graceful shutdown()");
            holdCore.countDown();
            assertTrue(sdExec.awaitTermination(5L, TimeUnit.SECONDS));
        });
        assertEquals("pass", res.status, describe(res));
    }

    // -------------------------------------------------------------------------
    // 5. Z-JVM-05: Interrupted status must not leak between executor tasks
    // -------------------------------------------------------------------------

    @Test
    void interruptedStatusDoesNotLeakBetweenExecutorTasks(@TempDir Path dir) throws Throwable {
        RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("z05"), 501L), sched -> {
            ExecutorService tpe = RewindHooks.newFixedThreadPool(1);
            ExecutorService single = new RewindExecutor(1, null);
            ScheduledExecutorService scheduled = new RewindScheduledThreadPoolExecutor(1);

            for (ExecutorService exec : Arrays.asList(tpe, single, scheduled)) {
                try {
                    // (a) Task 2 already queued when Task 1 sets self-interrupt and exits
                    RewindCountDownLatch t1Started = new RewindCountDownLatch(1);
                    RewindCountDownLatch t2Queued = new RewindCountDownLatch(1);
                    Future<?> f1 = exec.submit(() -> {
                        t1Started.countDown();
                        try {
                            assertTrue(t2Queued.await(2L, TimeUnit.SECONDS));
                        } catch (InterruptedException e) {
                            throw new RuntimeException(e);
                        }
                        Thread.currentThread().interrupt();
                    });
                    assertTrue(t1Started.await(2L, TimeUnit.SECONDS));
                    Future<Boolean> f2 = exec.submit(() -> {
                        boolean interruptedOnEntry = Thread.currentThread().isInterrupted();
                        RewindHooks.threadSleep(5L, "Z05.java", 1);
                        return interruptedOnEntry;
                    });
                    t2Queued.countDown();
                    assertNull(f1.get());
                    assertFalse(f2.get(), "Queued task must not inherit interrupt from previous task in " + exec.getClass().getSimpleName());

                    // (b) Worker goes idle after self-interrupting task, then Task 3 runs later
                    Future<?> f3 = exec.submit(() -> Thread.currentThread().interrupt());
                    assertNull(f3.get());
                    RewindHooks.threadSleep(10L, "Z05.java", 2);
                    Future<Boolean> f4 = exec.submit(() -> {
                        boolean interruptedOnEntry = Thread.currentThread().isInterrupted();
                        RewindHooks.threadSleep(5L, "Z05.java", 3);
                        return interruptedOnEntry;
                    });
                    assertFalse(f4.get(), "Post-idle task must not inherit interrupt in " + exec.getClass().getSimpleName());
                } finally {
                    // (c) shutdownNow() must still interrupt sleeping worker and terminate promptly
                    RewindCountDownLatch sleeping = new RewindCountDownLatch(1);
                    RewindCountDownLatch sawShutdownInterrupt = new RewindCountDownLatch(1);
                    exec.execute(() -> {
                        sleeping.countDown();
                        try {
                            RewindHooks.threadSleep(10_000L, "Z05.java", 4);
                        } catch (InterruptedException e) {
                            sawShutdownInterrupt.countDown();
                        }
                    });
                    assertTrue(sleeping.await(2L, TimeUnit.SECONDS));
                    exec.shutdownNow();
                    assertTrue(sawShutdownInterrupt.await(2L, TimeUnit.SECONDS),
                            "shutdownNow() must preserve interrupt delivery in " + exec.getClass().getSimpleName());
                    assertTrue(exec.awaitTermination(2L, TimeUnit.SECONDS));
                }
            }
        });
        assertEquals("pass", res.status, describe(res));
    }

    // -------------------------------------------------------------------------
    // 6. Z-JVM-06: Completion clock published immediately when task body finishes
    // -------------------------------------------------------------------------

    @Test
    void futureCompletionClockPublishedBeforeAfterExecute(@TempDir Path dir) throws Throwable {
        // Test both submit() (RewindFutureTask) and execute(new FutureTask<>(...)) (plain JDK FutureTask)
        for (boolean useSubmit : new boolean[]{true, false}) {
            String suffix = useSubmit ? "submit" : "raw-futuretask";
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("z06-" + suffix), 601L);
            cfg.detectRaces = true;
            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                Object marker = new Object();
                RewindCountDownLatch callerObservedGet = new RewindCountDownLatch(1);

                RewindThreadPoolExecutor exec = new RewindThreadPoolExecutor(
                        1, 1, 0L, TimeUnit.MILLISECONDS, new RewindLinkedBlockingQueue<>()) {
                    @Override
                    protected void afterExecute(Runnable r, Throwable t) {
                        super.afterExecute(r, t);
                        // Block until Future.get() caller proceeds, then write unrelated field afterWrite.
                        try {
                            assertTrue(callerObservedGet.await(5L, TimeUnit.SECONDS));
                        } catch (InterruptedException e) {
                            throw new RuntimeException(e);
                        }
                        RewindHooks.onFieldAccess(marker, "WaveZ$Box", "afterWrite", true, false, "Z06.java", 30);
                    }
                };
                try {
                    Callable<String> body = () -> {
                        RewindHooks.onFieldAccess(marker, "WaveZ$Box", "bodyWrite", true, false, "Z06.java", 10);
                        return "done-" + suffix;
                    };
                    Future<String> fut;
                    if (useSubmit) {
                        fut = exec.submit(body);
                    } else {
                        FutureTask<String> raw = new FutureTask<>(body);
                        exec.execute(raw);
                        fut = raw;
                    }

                    // Caller gets result WHILE afterExecute() is blocked on callerObservedGet.
                    assertEquals("done-" + suffix, RewindHooks.futureGet(fut, "Z06.java", 20));
                    // Reading bodyWrite MUST NOT race (HB clock was already published before afterExecute()).
                    RewindHooks.onFieldAccess(marker, "WaveZ$Box", "bodyWrite", false, false, "Z06.java", 21);

                    callerObservedGet.countDown();
                    // Allow afterExecute() to finish writing afterWrite without joining/shutting down yet.
                    RewindHooks.threadSleep(20L, "Z06.java", 22);
                    // Reading afterWrite MUST race (Future.get() must NOT inherit afterExecute()'s writes).
                    RewindHooks.onFieldAccess(marker, "WaveZ$Box", "afterWrite", false, false, "Z06.java", 23);
                } finally {
                    exec.shutdown();
                    assertTrue(exec.awaitTermination(5L, TimeUnit.SECONDS));
                }
            });
            assertEquals("pass", res.status, () -> suffix + ": " + describe(res));
            List<CanonicalEvent> events = readEvents(cfg.runDir);
            assertFalse(hasDataRaceOn(events, "bodyWrite"),
                    suffix + ": Future.get() omitted valid task-body completion HB while afterExecute() blocked");
            assertTrue(hasDataRaceOn(events, "afterWrite"),
                    suffix + ": Future.get() introduced false HB from afterExecute()");
        }
    }

    // -------------------------------------------------------------------------
    // 7. Z-JVM-07: Blocking socket reads must not prevent virtual timers from firing
    // -------------------------------------------------------------------------

    @Test
    void blockingUntrackedSocketReadRelinquishesTurnToPendingVirtualTimers(@TempDir Path dir) throws Throwable {
        // (a) Untracked SocketChannel read + ScheduledExecutorService virtual timer
        {
            List<Closeable> cleanup = Collections.synchronizedList(new ArrayList<>());
            ServerSocketChannel rawServer = ServerSocketChannel.open();
            cleanup.add(rawServer);
            rawServer.bind(new InetSocketAddress(InetAddress.getLoopbackAddress(), 0));
            InetSocketAddress addr = (InetSocketAddress) rawServer.getLocalAddress();

            AtomicReference<SocketChannel> acceptedRef = new AtomicReference<>();
            Thread acceptThread = new Thread(() -> {
                try {
                    SocketChannel conn = rawServer.accept();
                    cleanup.add(conn);
                    acceptedRef.set(conn);
                } catch (IOException ignored) {
                }
            }, "z07-raw-accept");
            acceptThread.setDaemon(true);
            acceptThread.start();

            long wallStartNs = System.nanoTime();
            try {
                RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("z07-channel"), 701L), sched -> {
                    SocketChannel client = SocketChannel.open();
                    cleanup.add(client);
                    RewindHooks.socketChannelConnect(client, addr, "Z07.java", 1);
                    while (acceptedRef.get() == null) {
                        Thread.onSpinWait();
                    }

                    RewindScheduledThreadPoolExecutor timerExec = new RewindScheduledThreadPoolExecutor(1);
                    try {
                        long vStartNs = sched.getVirtualTimeNs();
                        AtomicBoolean timerFired = new AtomicBoolean(false);
                        timerExec.schedule(() -> {
                            try {
                                timerFired.set(true);
                                SocketChannel peer = acceptedRef.get();
                                ByteBuffer payload = ByteBuffer.wrap("ping".getBytes(StandardCharsets.UTF_8));
                                while (payload.hasRemaining()) {
                                    peer.write(payload);
                                }
                            } catch (IOException e) {
                                throw new RuntimeException(e);
                            }
                        }, 50L, TimeUnit.MILLISECONDS);
                        // Ensure timer worker reaches its timed wait before reader enters untrackedChannelRead
                        RewindHooks.threadYield("Z07.java", 2);

                        ByteBuffer dst = ByteBuffer.allocate(4);
                        while (dst.hasRemaining()) {
                            int r = RewindHooks.socketChannelRead(client, dst, "Z07.java", 3);
                            assertTrue(r > 0, "expected bytes from timer");
                        }
                        assertTrue(timerFired.get(), "scheduled timer must fire while read is blocked");
                        assertEquals("ping", new String(dst.array(), StandardCharsets.UTF_8));
                        long vElapsedNs = sched.getVirtualTimeNs() - vStartNs;
                        assertTrue(vElapsedNs >= TimeUnit.MILLISECONDS.toNanos(49L),
                                "Virtual time must advance to fire scheduled timer while read is blocked, elapsedNs="
                                        + vElapsedNs);
                    } finally {
                        timerExec.shutdownNow();
                        assertTrue(timerExec.awaitTermination(2L, TimeUnit.SECONDS));
                    }
                });
                long wallMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - wallStartNs);
                assertEquals("pass", res.status, describe(res));
                assertTrue(wallMs < 5_000L, "Blocked socket read + virtual timer took too long: " + wallMs + "ms");
            } finally {
                for (int i = cleanup.size() - 1; i >= 0; i--) {
                    closeQuietly(cleanup.get(i));
                }
                acceptThread.join(2_000L);
            }
        }

        // (b) Untracked Socket.getInputStream().read() + Thread.sleep virtual timer
        {
            List<Closeable> cleanup = Collections.synchronizedList(new ArrayList<>());
            ServerSocket rawServer = new ServerSocket(0, 1, InetAddress.getLoopbackAddress());
            cleanup.add(rawServer);

            AtomicReference<Socket> acceptedRef = new AtomicReference<>();
            Thread acceptThread = new Thread(() -> {
                try {
                    Socket conn = rawServer.accept();
                    cleanup.add(conn);
                    acceptedRef.set(conn);
                } catch (IOException ignored) {
                }
            }, "z07-sock-accept");
            acceptThread.setDaemon(true);
            acceptThread.start();

            long wallStartNs = System.nanoTime();
            try {
                RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("z07-socket"), 702L), sched -> {
                    Socket client = new Socket();
                    cleanup.add(client);
                    RewindHooks.socketConnect(client, rawServer.getLocalSocketAddress(), "Z07.java", 10);
                    while (acceptedRef.get() == null) {
                        Thread.onSpinWait();
                    }

                    RewindThread sleeper = spawn("z07-sleeper", () -> {
                        RewindHooks.threadSleep(50L, "Z07.java", 11);
                        acceptedRef.get().getOutputStream().write(99);
                        acceptedRef.get().getOutputStream().flush();
                    });
                    RewindHooks.threadYield("Z07.java", 12);

                    InputStream in = RewindHooks.socketGetInputStream(client, "Z07.java", 13);
                    int b = in.read();
                    assertEquals(99, b);
                    RewindHooks.threadJoin(sleeper, "Z07.java", 15);
                    assertTrue(sched.getVirtualTimeNs() >= TimeUnit.MILLISECONDS.toNanos(49L));
                });
                long wallMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - wallStartNs);
                assertEquals("pass", res.status, describe(res));
                assertTrue(wallMs < 5_000L, "Blocked Socket read + virtual sleep took too long: " + wallMs + "ms");
            } finally {
                for (int i = cleanup.size() - 1; i >= 0; i--) {
                    closeQuietly(cleanup.get(i));
                }
                acceptThread.join(2_000L);
            }
        }

        // (c) Idle cached thread pool worker (60s keep-alive > 30s default timeoutVirtualNs)
        // must NOT trigger a false virtual timeout when an external server responds on a socket read.
        {
            List<Closeable> cleanup = Collections.synchronizedList(new ArrayList<>());
            ServerSocketChannel rawServer = ServerSocketChannel.open();
            cleanup.add(rawServer);
            rawServer.bind(new InetSocketAddress(InetAddress.getLoopbackAddress(), 0));
            InetSocketAddress addr = (InetSocketAddress) rawServer.getLocalAddress();

            Thread responder = new Thread(() -> {
                try (SocketChannel conn = rawServer.accept()) {
                    cleanup.add(conn);
                    Thread.sleep(20L);
                    ByteBuffer buf = ByteBuffer.wrap("ok".getBytes(StandardCharsets.UTF_8));
                    while (buf.hasRemaining()) {
                        conn.write(buf);
                    }
                } catch (Throwable ignored) {
                }
            }, "z07-ext-responder");
            responder.setDaemon(true);
            responder.start();

            try {
                RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("z07-keepalive"), 703L), sched -> {
                    ExecutorService cached = RewindHooks.newCachedThreadPool();
                    try {
                        Future<String> warmup = cached.submit(() -> "warm");
                        assertEquals("warm", warmup.get());
                        // Let worker go idle on its 60s keep-alive (> 30s horizon)
                        RewindHooks.threadSleep(5L, "Z07.java", 20);

                        SocketChannel client = SocketChannel.open();
                        cleanup.add(client);
                        RewindHooks.socketChannelConnect(client, addr, "Z07.java", 21);

                        ByteBuffer dst = ByteBuffer.allocate(2);
                        while (dst.hasRemaining()) {
                            int r = RewindHooks.socketChannelRead(client, dst, "Z07.java", 22);
                            assertTrue(r > 0);
                        }
                        assertEquals("ok", new String(dst.array(), StandardCharsets.UTF_8));
                    } finally {
                        cached.shutdownNow();
                        assertTrue(cached.awaitTermination(2L, TimeUnit.SECONDS));
                    }
                });
                assertEquals("pass", res.status, describe(res));
            } finally {
                for (int i = cleanup.size() - 1; i >= 0; i--) {
                    closeQuietly(cleanup.get(i));
                }
                responder.join(2_000L);
            }
        }
    }
}
