package dev.rewind;

import dev.rewind.agent.BytecodeCache;
import dev.rewind.agent.ClassSummaryIndex;
import dev.rewind.agent.RewindClassTransformer;
import dev.rewind.rt.EventLog;
import dev.rewind.rt.EventLog.CanonicalEvent;
import dev.rewind.rt.RewindAqsHooks;
import dev.rewind.rt.RewindCompletableFuture;
import dev.rewind.rt.RewindCountDownLatch;
import dev.rewind.rt.RewindExecutor;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindInstrumentationCoverage;
import dev.rewind.rt.RewindScheduledThreadPoolExecutor;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindStaticUndoLog;
import dev.rewind.rt.RewindSynchronousQueue;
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
import java.io.ByteArrayInputStream;
import java.io.ByteArrayOutputStream;
import java.io.Closeable;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStreamWriter;
import java.lang.reflect.Method;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.StandardSocketOptions;
import java.nio.ByteBuffer;
import java.nio.channels.ServerSocketChannel;
import java.nio.channels.SocketChannel;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Collections;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.Future;
import java.util.concurrent.ScheduledFuture;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;
import java.util.concurrent.locks.AbstractQueuedLongSynchronizer;
import java.util.concurrent.locks.AbstractQueuedSynchronizer;

import static org.junit.jupiter.api.Assertions.*;

@Timeout(90)
public class WaveYJvmFixesTest {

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
                WaveYJvmFixesTest.class.getClassLoader(), rawMap, transMap);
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
    // 1 & 2. Y-JVM-01 + Y-JVM-02: SynchronousQueue single-consumer claim & 0-timeout offer
    // -------------------------------------------------------------------------

    @Test
    void synchronousQueueClaimsSingleConsumerAndHandlesZeroTimeoutOffer(@TempDir Path dir) throws Throwable {
        // (a) Inside RewindScheduler across multiple seeds:
        //   - Two consecutive offer() calls against one waiting consumer: only the first succeeds.
        //   - Zero-timeout and negative-timeout offer(e, timeout, unit) succeed immediately for a waiting consumer.
        //   - Interruption of consumer after offer() claimed it still delivers the item and preserves interrupt.
        //   - JMM HB transfers from offer() to take() without false data races.
        for (long seed = 1L; seed <= 4L; seed++) {
            final long runSeed = seed;
            Path runDir = dir.resolve("y01-y02-sched-" + seed);
            RewindScheduler.SessionConfig cfg = baseConfig(runDir, seed);
            cfg.detectRaces = true;
            final int[] sharedPayload = new int[1];
            final Object hbMarker = new Object();

            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                // 1) Single waiting consumer vs two consecutive offer() + zero-timeout offer()
                RewindSynchronousQueue<String> sq = new RewindSynchronousQueue<>();
                AtomicBoolean consumerEntered = new AtomicBoolean(false);
                AtomicReference<String> taken = new AtomicReference<>();
                RewindThread consumer = spawn("y01-consumer", () -> {
                    consumerEntered.set(true);
                    String v = sq.take();
                    RewindHooks.onFieldAccess(hbMarker, "WaveY$Box", "value", false, false, "Y01.java", 20);
                    assertEquals(42, sharedPayload[0]);
                    taken.set(v);
                });
                while (!consumerEntered.get()) {
                    RewindHooks.threadYield("Y01.java", 1);
                }
                for (int i = 0; i < 4; i++) {
                    RewindHooks.threadYield("Y01.java", 2);
                }

                RewindHooks.onFieldAccess(hbMarker, "WaveY$Box", "value", true, false, "Y01.java", 10);
                sharedPayload[0] = 42;
                assertTrue(sq.offer("first"), "First offer must claim the waiting consumer");
                assertFalse(sq.offer("second"), "Second offer must fail with no remaining waiting consumer");
                assertFalse(sq.offer("third-zero", 0L, TimeUnit.MILLISECONDS),
                        "Zero-timeout offer must fail once the single consumer has been claimed");
                RewindHooks.threadJoin(consumer, "Y01.java", 3);
                assertEquals("first", taken.get());
                assertNull(sq.poll(), "No orphaned second element may remain in queue");

                // 2) Two waiting consumers: two offers succeed, third fails
                RewindSynchronousQueue<String> sq2 = new RewindSynchronousQueue<>();
                List<String> received2 = Collections.synchronizedList(new ArrayList<>());
                AtomicInteger entered2 = new AtomicInteger(0);
                RewindThread c1 = spawn("y01-c1", () -> {
                    entered2.incrementAndGet();
                    received2.add(sq2.take());
                });
                RewindThread c2 = spawn("y01-c2", () -> {
                    entered2.incrementAndGet();
                    String val = sq2.poll(500L, TimeUnit.MILLISECONDS);
                    if (val != null) {
                        received2.add(val);
                    }
                });
                while (entered2.get() < 2) {
                    RewindHooks.threadYield("Y01.java", 4);
                }
                for (int i = 0; i < 4; i++) {
                    RewindHooks.threadYield("Y01.java", 5);
                }
                assertTrue(sq2.offer("a"));
                assertTrue(sq2.offer("b"));
                assertFalse(sq2.offer("c"));
                RewindHooks.threadJoin(c1, "Y01.java", 6);
                RewindHooks.threadJoin(c2, "Y01.java", 7);
                Collections.sort(received2);
                assertEquals(List.of("a", "b"), received2);

                // 3) Y-JVM-02: Zero-timeout and negative-timeout offer(e, timeout, unit) with waiting consumer
                RewindSynchronousQueue<String> sqZero = new RewindSynchronousQueue<>();
                assertFalse(sqZero.offer("nobody", 0L, TimeUnit.MILLISECONDS));
                AtomicBoolean zeroWaiting = new AtomicBoolean(false);
                AtomicReference<String> zeroGot = new AtomicReference<>();
                RewindThread zeroConsumer = spawn("y02-zero-consumer", () -> {
                    zeroWaiting.set(true);
                    zeroGot.set(sqZero.take());
                });
                while (!zeroWaiting.get()) {
                    RewindHooks.threadYield("Y02.java", 1);
                }
                for (int i = 0; i < 4; i++) {
                    RewindHooks.threadYield("Y02.java", 2);
                }
                assertTrue(sqZero.offer("zero-ms", 0L, TimeUnit.MILLISECONDS),
                        "offer(val, 0, MILLISECONDS) must succeed when a consumer is waiting");
                assertFalse(sqZero.offer("zero-extra", 0L, TimeUnit.MILLISECONDS));
                RewindHooks.threadJoin(zeroConsumer, "Y02.java", 3);
                assertEquals("zero-ms", zeroGot.get());

                AtomicBoolean negWaiting = new AtomicBoolean(false);
                AtomicReference<String> negGot = new AtomicReference<>();
                RewindThread negConsumer = spawn("y02-neg-consumer", () -> {
                    negWaiting.set(true);
                    negGot.set(sqZero.poll(500L, TimeUnit.MILLISECONDS));
                });
                while (!negWaiting.get()) {
                    RewindHooks.threadYield("Y02.java", 4);
                }
                for (int i = 0; i < 4; i++) {
                    RewindHooks.threadYield("Y02.java", 5);
                }
                assertTrue(sqZero.offer("neg-ns", -5L, TimeUnit.NANOSECONDS),
                        "offer(val, -5, NANOSECONDS) must succeed when a consumer is waiting");
                RewindHooks.threadJoin(negConsumer, "Y02.java", 6);
                assertEquals("neg-ns", negGot.get());

                // 4) Interrupting a consumer right after offer() claims it must NOT lose the offered element
                RewindSynchronousQueue<String> sqIntr = new RewindSynchronousQueue<>();
                AtomicBoolean intrWaiting = new AtomicBoolean(false);
                AtomicReference<String> intrGot = new AtomicReference<>();
                AtomicBoolean intrObserved = new AtomicBoolean(false);
                RewindCountDownLatch afterTake = new RewindCountDownLatch(1);
                RewindThread intrConsumer = spawn("y01-intr-consumer", () -> {
                    intrWaiting.set(true);
                    intrGot.set(sqIntr.take());
                    try {
                        afterTake.await();
                        if (RewindHooks.threadInterrupted()) {
                            intrObserved.set(true);
                        }
                    } catch (InterruptedException e) {
                        intrObserved.set(true);
                    }
                });
                while (!intrWaiting.get()) {
                    RewindHooks.threadYield("Y01.java", 8);
                }
                for (int i = 0; i < 4; i++) {
                    RewindHooks.threadYield("Y01.java", 9);
                }
                assertTrue(sqIntr.offer("committed"));
                RewindHooks.threadInterrupt(intrConsumer);
                afterTake.countDown();
                RewindHooks.threadJoin(intrConsumer, "Y01.java", 10);
                assertEquals("committed", intrGot.get());
                assertTrue(intrObserved.get(), "Interrupted flag must be preserved after committed handoff");
            });
            assertEquals("pass", res.status, () -> "seed " + runSeed + ": " + describe(res));
            assertFalse(hasDataRaceOn(readEvents(runDir), "WaveY$Box.value"),
                    "offer() -> take() must establish happens-before without data race");
        }

        // (b) Outside RewindScheduler session (native threads)
        RewindSynchronousQueue<String> sq = new RewindSynchronousQueue<>();
        CountDownLatch entered = new CountDownLatch(1);
        AtomicReference<String> taken = new AtomicReference<>();
        Thread consumer = new Thread(() -> {
            entered.countDown();
            try {
                taken.set(sq.take());
            } catch (InterruptedException ignored) {
            }
        }, "y01-native-consumer");
        consumer.start();
        assertTrue(entered.await(5, TimeUnit.SECONDS));
        long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(5);
        while (consumer.getState() != Thread.State.WAITING && System.nanoTime() < deadline) {
            Thread.sleep(1L);
        }
        assertTrue(sq.offer("zero-native", 0L, TimeUnit.MILLISECONDS));
        assertFalse(sq.offer("second-native"));
        consumer.join(5_000L);
        assertEquals("zero-native", taken.get());
    }

    // -------------------------------------------------------------------------
    // 3. Y-JVM-03: Unmanaged AQS releases wake managed waiters
    // -------------------------------------------------------------------------

    static final class Mutex extends AbstractQueuedSynchronizer {
        @Override
        protected boolean tryAcquire(int acquires) {
            return compareAndSetState(0, 1);
        }

        @Override
        protected boolean tryRelease(int releases) {
            if (getState() == 0) {
                throw new IllegalMonitorStateException();
            }
            setState(0);
            return true;
        }
    }

    static final class Latch extends AbstractQueuedSynchronizer {
        Latch(int count) {
            setState(count);
        }

        @Override
        protected int tryAcquireShared(int ignored) {
            return getState() == 0 ? 1 : -1;
        }

        @Override
        protected boolean tryReleaseShared(int ignored) {
            for (;;) {
                int c = getState();
                if (c == 0) {
                    return false;
                }
                if (compareAndSetState(c, c - 1)) {
                    return c == 1;
                }
            }
        }
    }

    static final class LongMutex extends AbstractQueuedLongSynchronizer {
        @Override
        protected boolean tryAcquire(long acquires) {
            return compareAndSetState(0L, acquires);
        }

        @Override
        protected boolean tryRelease(long releases) {
            if (getState() == 0L) {
                throw new IllegalMonitorStateException();
            }
            setState(0L);
            return true;
        }
    }

    static final class LongLatch extends AbstractQueuedLongSynchronizer {
        LongLatch(long count) {
            setState(count);
        }

        @Override
        protected long tryAcquireShared(long ignored) {
            return getState() == 0L ? 1L : -1L;
        }

        @Override
        protected boolean tryReleaseShared(long ignored) {
            for (;;) {
                long c = getState();
                if (c == 0L) {
                    return false;
                }
                if (compareAndSetState(c, c - 1L)) {
                    return c == 1L;
                }
            }
        }
    }

    @Test
    void unmanagedAqsReleaseWakesManagedWaiters(@TempDir Path dir) throws Throwable {
        // (a) Direct RewindAqsHooks calls from unmanaged IGNORED threads wake managed waiters across all 4 variants
        //     (AQS exclusive, AQS shared, AQLS exclusive, AQLS shared), even when the waiter is the sole managed thread.
        for (long seed = 1L; seed <= 3L; seed++) {
            final long runSeed = seed;
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("y03-direct-" + seed), seed);
            cfg.unmanagedPolicy = RewindScheduler.UnmanagedThreadPolicy.IGNORE;
            List<Thread> toJoin = new ArrayList<>();

            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                // 1) AQS exclusive release from unmanaged thread
                Mutex mutex = new Mutex();
                CountDownLatch mutexHeld = new CountDownLatch(1);
                AtomicBoolean managedAcquiredMutex = new AtomicBoolean(false);
                Thread unmMutex = new Thread(() -> {
                    RewindAqsHooks.acquire(mutex, 1, "Y03.java", 1);
                    mutexHeld.countDown();
                    try {
                        while (RewindAqsHooks.getQueueLength(mutex) == 0) {
                            Thread.sleep(2L);
                        }
                        Thread.sleep(5L);
                    } catch (InterruptedException ignored) {
                    } finally {
                        RewindAqsHooks.release(mutex, 1, "Y03.java", 2);
                    }
                }, "y03-unm-mutex-" + runSeed);
                toJoin.add(unmMutex);
                unmMutex.start();
                assertTrue(mutexHeld.await(5, TimeUnit.SECONDS));

                RewindAqsHooks.acquire(mutex, 1, "Y03.java", 3);
                managedAcquiredMutex.set(true);
                RewindAqsHooks.release(mutex, 1, "Y03.java", 4);
                assertTrue(managedAcquiredMutex.get());
                assertEquals(0, RewindAqsHooks.getQueueLength(mutex));

                // 2) AQS shared releaseShared from unmanaged thread (non-releasing first decrement registers unmanaged
                //    thread and must NOT release waiter; final releaseShared returning true MUST wake managed waiter)
                Latch latch = new Latch(2);
                CountDownLatch latchUnmReady = new CountDownLatch(1);
                Thread unmLatch = new Thread(() -> {
                    try {
                        assertFalse(RewindAqsHooks.releaseShared(latch, 1, "Y03.java", 5));
                        latchUnmReady.countDown();
                        while (RewindAqsHooks.getQueueLength(latch) == 0) {
                            Thread.sleep(2L);
                        }
                        Thread.sleep(10L);
                        assertTrue(RewindAqsHooks.releaseShared(latch, 1, "Y03.java", 6));
                    } catch (InterruptedException ignored) {
                    }
                }, "y03-unm-latch-" + runSeed);
                toJoin.add(unmLatch);
                unmLatch.start();
                assertTrue(latchUnmReady.await(5, TimeUnit.SECONDS));
                RewindAqsHooks.acquireShared(latch, 1, "Y03.java", 7);
                assertEquals(0, RewindAqsHooks.getQueueLength(latch));

                // 3) AQLS exclusive release from unmanaged thread
                LongMutex longMutex = new LongMutex();
                CountDownLatch longMutexHeld = new CountDownLatch(1);
                Thread unmLongMutex = new Thread(() -> {
                    RewindAqsHooks.acquire(longMutex, 1L, "Y03.java", 8);
                    longMutexHeld.countDown();
                    try {
                        while (RewindAqsHooks.getQueueLength(longMutex) == 0) {
                            Thread.sleep(2L);
                        }
                        Thread.sleep(5L);
                    } catch (InterruptedException ignored) {
                    } finally {
                        RewindAqsHooks.release(longMutex, 1L, "Y03.java", 9);
                    }
                }, "y03-unm-longmutex-" + runSeed);
                toJoin.add(unmLongMutex);
                unmLongMutex.start();
                assertTrue(longMutexHeld.await(5, TimeUnit.SECONDS));

                RewindAqsHooks.acquire(longMutex, 1L, "Y03.java", 10);
                RewindAqsHooks.release(longMutex, 1L, "Y03.java", 11);
                assertEquals(0, RewindAqsHooks.getQueueLength(longMutex));

                // 4) AQLS shared releaseShared from unmanaged thread
                LongLatch longLatch = new LongLatch(2L);
                CountDownLatch longLatchReady = new CountDownLatch(1);
                Thread unmLongLatch = new Thread(() -> {
                    try {
                        assertFalse(RewindAqsHooks.releaseShared(longLatch, 1L, "Y03.java", 12));
                        longLatchReady.countDown();
                        while (RewindAqsHooks.getQueueLength(longLatch) == 0) {
                            Thread.sleep(2L);
                        }
                        Thread.sleep(5L);
                        assertTrue(RewindAqsHooks.releaseShared(longLatch, 1L, "Y03.java", 13));
                    } catch (InterruptedException ignored) {
                    }
                }, "y03-unm-longlatch-" + runSeed);
                toJoin.add(unmLongLatch);
                unmLongLatch.start();
                assertTrue(longLatchReady.await(5, TimeUnit.SECONDS));

                RewindAqsHooks.acquireShared(longLatch, 1L, "Y03.java", 14);
                assertEquals(0, RewindAqsHooks.getQueueLength(longLatch));

                // 5) Unmanaged thread whose FIRST Rewind call is releaseShared wakes a parked managed RewindThread waiter
                Latch coldLatch = new Latch(1);
                RewindThread coldWaiter = spawn("y03-cold-waiter-" + runSeed, () ->
                        RewindAqsHooks.acquireShared(coldLatch, 1, "Y03.java", 15));
                while (RewindAqsHooks.getQueueLength(coldLatch) == 0) {
                    RewindHooks.threadYield("Y03.java", 16);
                }
                Thread coldUnm = new Thread(() ->
                        assertTrue(RewindAqsHooks.releaseShared(coldLatch, 1, "Y03.java", 17)),
                        "y03-cold-unm-" + runSeed);
                toJoin.add(coldUnm);
                coldUnm.start();
                coldUnm.join(5_000L);
                RewindHooks.threadJoin(coldWaiter, "Y03.java", 18);
                assertEquals(0, RewindAqsHooks.getQueueLength(coldLatch));

                for (Thread t : toJoin) {
                    t.join(5_000L);
                    assertFalse(t.isAlive());
                }
            });
            for (Thread t : toJoin) {
                t.join(5_000L);
            }
            assertEquals("pass", res.status, () -> "seed " + runSeed + ": " + describe(res));
            assertTrue(res.ignoredThreadsCount >= 4);
        }

        // (b) End-to-end bytecode-rewritten AQS call sites (AqsCallSiteRewriter)
        Path classesDir = dir.resolve("classes-y03");
        String src = ""
                + "package wavey.y03;\n"
                + "import java.util.concurrent.locks.AbstractQueuedSynchronizer;\n"
                + "import java.util.concurrent.locks.AbstractQueuedLongSynchronizer;\n"
                + "public class RewrittenAqs {\n"
                + "    public static final class IntSync extends AbstractQueuedSynchronizer {\n"
                + "        @Override protected boolean tryAcquire(int arg) { return compareAndSetState(0, 1); }\n"
                + "        @Override protected boolean tryRelease(int arg) { setState(0); return true; }\n"
                + "        @Override protected int tryAcquireShared(int arg) { return getState() == 0 ? 1 : -1; }\n"
                + "        @Override protected boolean tryReleaseShared(int arg) {\n"
                + "            for (;;) {\n"
                + "                int c = getState();\n"
                + "                if (c == 0) return false;\n"
                + "                if (compareAndSetState(c, c - 1)) return c == 1;\n"
                + "            }\n"
                + "        }\n"
                + "        public void initShared(int count) { setState(count); }\n"
                + "    }\n"
                + "    public static final class LongSync extends AbstractQueuedLongSynchronizer {\n"
                + "        @Override protected boolean tryAcquire(long arg) { return compareAndSetState(0L, 1L); }\n"
                + "        @Override protected boolean tryRelease(long arg) { setState(0L); return true; }\n"
                + "    }\n"
                + "    public static void lockInt(IntSync s) { s.acquire(1); }\n"
                + "    public static void unlockInt(IntSync s) { s.release(1); }\n"
                + "    public static void awaitSharedInt(IntSync s) { s.acquireShared(1); }\n"
                + "    public static void signalSharedInt(IntSync s) { s.releaseShared(1); }\n"
                + "    public static void lockLong(LongSync s) { s.acquire(1L); }\n"
                + "    public static void unlockLong(LongSync s) { s.release(1L); }\n"
                + "}\n";
        compileSources(classesDir, Map.of("wavey/y03/RewrittenAqs.java", src));
        ClassLoader loader = loadTransformedClasses(
                classesDir,
                new String[]{"wavey/y03/RewrittenAqs", "wavey/y03/RewrittenAqs$IntSync", "wavey/y03/RewrittenAqs$LongSync"},
                "sync",
                false,
                false);
        Class<?> rewrittenCls = Class.forName("wavey.y03.RewrittenAqs", true, loader);
        Class<?> intSyncCls = Class.forName("wavey.y03.RewrittenAqs$IntSync", true, loader);
        Class<?> longSyncCls = Class.forName("wavey.y03.RewrittenAqs$LongSync", true, loader);

        RewindScheduler.SessionConfig rwCfg = baseConfig(dir.resolve("y03-rewritten"), 11L);
        rwCfg.unmanagedPolicy = RewindScheduler.UnmanagedThreadPolicy.IGNORE;
        List<Thread> rwThreads = new ArrayList<>();
        RewindScheduler.SessionResult rwRes = runSession(rwCfg, sched -> {
            Object intSync = intSyncCls.getDeclaredConstructor().newInstance();
            Object sharedSync = intSyncCls.getDeclaredConstructor().newInstance();
            intSyncCls.getMethod("initShared", int.class).invoke(sharedSync, 1);
            Object longSync = longSyncCls.getDeclaredConstructor().newInstance();

            rewrittenCls.getMethod("lockInt", intSyncCls).invoke(null, intSync);
            rewrittenCls.getMethod("lockLong", longSyncCls).invoke(null, longSync);

            CountDownLatch allRegistered = new CountDownLatch(3);
            RewindThread w1 = spawn("y03-rw-int", () -> {
                allRegistered.countDown();
                rewrittenCls.getMethod("lockInt", intSyncCls).invoke(null, intSync);
                rewrittenCls.getMethod("unlockInt", intSyncCls).invoke(null, intSync);
            });
            RewindThread w2 = spawn("y03-rw-shared", () -> {
                allRegistered.countDown();
                rewrittenCls.getMethod("awaitSharedInt", intSyncCls).invoke(null, sharedSync);
            });
            RewindThread w3 = spawn("y03-rw-long", () -> {
                allRegistered.countDown();
                rewrittenCls.getMethod("lockLong", longSyncCls).invoke(null, longSync);
                rewrittenCls.getMethod("unlockLong", longSyncCls).invoke(null, longSync);
            });
            while (RewindAqsHooks.getQueueLength(intSync) == 0
                    || RewindAqsHooks.getQueueLength(sharedSync) == 0
                    || RewindAqsHooks.getQueueLength(longSync) == 0) {
                RewindHooks.threadYield("Y03Rw.java", 1);
            }

            // Release from an unmanaged ignored thread after waiters are parked in WAITERS
            Thread unmReleaser = new Thread(() -> {
                try {
                    rewrittenCls.getMethod("unlockInt", intSyncCls).invoke(null, intSync);
                    rewrittenCls.getMethod("signalSharedInt", intSyncCls).invoke(null, sharedSync);
                    rewrittenCls.getMethod("unlockLong", longSyncCls).invoke(null, longSync);
                } catch (Throwable t) {
                    throw new RuntimeException(t);
                }
            }, "y03-unm-rw-releaser");
            rwThreads.add(unmReleaser);
            unmReleaser.start();
            unmReleaser.join(5_000L);

            RewindHooks.threadJoin(w1, "Y03Rw.java", 2);
            RewindHooks.threadJoin(w2, "Y03Rw.java", 3);
            RewindHooks.threadJoin(w3, "Y03Rw.java", 4);
            assertEquals(0, RewindAqsHooks.getQueueLength(intSync));
            assertEquals(0, RewindAqsHooks.getQueueLength(sharedSync));
            assertEquals(0, RewindAqsHooks.getQueueLength(longSync));
        });
        for (Thread t : rwThreads) {
            t.join(5_000L);
        }
        assertEquals("pass", rwRes.status, () -> describe(rwRes));
    }

    // -------------------------------------------------------------------------
    // 4. Y-JVM-04: Future.cancel(true) delivers interrupt before worker runs next task
    // -------------------------------------------------------------------------

    @Test
    void futureCancelInterruptsOnlyTargetAndNeverLeaksToNextTask(@TempDir Path dir) throws Throwable {
        // (a) Managed RewindScheduler sessions across seeds: cancel(true) while task 1 is blocked or finishing
        //     must wake task 1 promptly and NEVER leak an interrupt to task 2 on the same single-worker pool.
        for (long seed = 1L; seed <= 6L; seed++) {
            final long runSeed = seed;
            RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("y04-sched-" + seed), seed), sched -> {
                RewindScheduledThreadPoolExecutor pool = new RewindScheduledThreadPoolExecutor(1);
                try {
                    for (int iter = 0; iter < 10; iter++) {
                        // Case 1: Task 1 blocked in sleep; cancel(true) must wake it and not leak to task 2
                        RewindCountDownLatch started1 = new RewindCountDownLatch(1);
                        AtomicBoolean task1Interrupted = new AtomicBoolean(false);
                        ScheduledFuture<?> f1 = pool.schedule(() -> {
                            started1.countDown();
                            try {
                                RewindHooks.threadSleep(5_000L, "Y04.java", 1);
                            } catch (InterruptedException e) {
                                task1Interrupted.set(true);
                            }
                        }, 0L, TimeUnit.MILLISECONDS);
                        AtomicBoolean nextSawInterrupt = new AtomicBoolean(false);
                        Future<?> f2 = pool.submit(() -> {
                            nextSawInterrupt.set(Thread.currentThread().isInterrupted());
                            if (!nextSawInterrupt.get()) {
                                try {
                                    RewindHooks.threadSleep(1L, "Y04.java", 2);
                                } catch (InterruptedException e) {
                                    nextSawInterrupt.set(true);
                                }
                            }
                        });
                        started1.await();
                        assertTrue(f1.cancel(true));
                        f2.get(5L, TimeUnit.SECONDS);
                        assertTrue(task1Interrupted.get(), "Blocked task 1 must receive cancellation interrupt");
                        assertFalse(nextSawInterrupt.get(), "Task 2 must never observe leaked interrupt");

                        // Case 2: Task 1 finishes immediately while cancel(true) races concurrently on another thread
                        RewindCountDownLatch fastStarted = new RewindCountDownLatch(1);
                        Future<?> fastFuture = pool.submit(() -> {
                            fastStarted.countDown();
                            for (int k = 0; k < 5; k++) {
                                RewindHooks.threadYield("Y04.java", 3);
                            }
                        });
                        AtomicBoolean fastNextSawInterrupt = new AtomicBoolean(false);
                        Future<?> fastNext = pool.submit(() -> {
                            fastNextSawInterrupt.set(Thread.currentThread().isInterrupted());
                            for (int k = 0; k < 3; k++) {
                                RewindHooks.threadYield("Y04.java", 4);
                                if (Thread.currentThread().isInterrupted()) {
                                    fastNextSawInterrupt.set(true);
                                }
                            }
                        });
                        fastStarted.await();
                        fastFuture.cancel(true);
                        fastNext.get(5L, TimeUnit.SECONDS);
                        assertFalse(fastNextSawInterrupt.get(),
                                "Task 2 must never observe late cancellation interrupt from fastFuture");
                    }
                } finally {
                    pool.shutdownNow();
                    assertTrue(pool.awaitTermination(5L, TimeUnit.SECONDS));
                }
            });
            assertEquals("pass", res.status, () -> "seed " + runSeed + ": " + describe(res));
        }

        // (b) Outside RewindScheduler session: tight concurrent race between Task 1 completion and cancel(true)
        RewindExecutor exec = new RewindExecutor(1, Thread::new);
        try {
            for (int iter = 0; iter < 50; iter++) {
                CountDownLatch started = new CountDownLatch(1);
                CountDownLatch cancelDone = new CountDownLatch(1);
                Future<?> f1 = exec.submit(() -> {
                    started.countDown();
                    // Finish immediately to maximize overlap with concurrent cancel(true)
                });
                AtomicBoolean nextInterrupted = new AtomicBoolean(false);
                Future<?> f2 = exec.submit(() -> {
                    if (Thread.currentThread().isInterrupted()) {
                        nextInterrupted.set(true);
                    }
                    try {
                        cancelDone.await(5L, TimeUnit.SECONDS);
                    } catch (InterruptedException e) {
                        nextInterrupted.set(true);
                    }
                    if (Thread.currentThread().isInterrupted()) {
                        nextInterrupted.set(true);
                    }
                });
                started.await(5L, TimeUnit.SECONDS);
                f1.cancel(true);
                cancelDone.countDown();
                f2.get(5L, TimeUnit.SECONDS);
                assertFalse(nextInterrupted.get(),
                        "Iteration " + iter + ": unrelated task 2 observed cancellation interrupt");
            }
        } finally {
            exec.shutdownNow();
            assertTrue(exec.awaitTermination(5L, TimeUnit.SECONDS));
        }
    }

    // -------------------------------------------------------------------------
    // 5. Y-JVM-05: Periodic future preserves current runner across overlapping executions
    // -------------------------------------------------------------------------

    @Test
    void periodicFuturePreservesCurrentRunnerAndInterruptsOnCancel(@TempDir Path dir) throws Throwable {
        // Inside RewindScheduler across multiple seeds with a 2-worker pool (fixed-rate and fixed-delay):
        // when execution 1 requeues the periodic task and execution 2 starts on another worker,
        // execution 1's finally must NOT clobber execution 2's runner before cancel(true) runs.
        for (long seed = 1L; seed <= 8L; seed++) {
            final long runSeed = seed;
            RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("y05-sched-" + seed), seed), sched -> {
                RewindScheduledThreadPoolExecutor pool = new RewindScheduledThreadPoolExecutor(2);
                try {
                    for (int round = 0; round < 4; round++) {
                        AtomicInteger execCount = new AtomicInteger(0);
                        RewindCountDownLatch exec2Started = new RewindCountDownLatch(1);
                        RewindCountDownLatch exec2Done = new RewindCountDownLatch(1);
                        AtomicBoolean exec2Interrupted = new AtomicBoolean(false);
                        RewindCountDownLatch gate = new RewindCountDownLatch(1);

                        Runnable body = () -> {
                            int n = execCount.incrementAndGet();
                            if (n == 1) {
                                return;
                            }
                            if (n == 2) {
                                exec2Started.countDown();
                                try {
                                    gate.await(5L, TimeUnit.SECONDS);
                                } catch (InterruptedException e) {
                                    exec2Interrupted.set(true);
                                } finally {
                                    exec2Done.countDown();
                                }
                            }
                        };

                        ScheduledFuture<?> sf = (round % 2 == 0)
                                ? pool.scheduleAtFixedRate(body, 0L, 1L, TimeUnit.NANOSECONDS)
                                : pool.scheduleWithFixedDelay(body, 0L, 1L, TimeUnit.NANOSECONDS);

                        assertTrue(exec2Started.await(5L, TimeUnit.SECONDS));
                        assertTrue(sf.cancel(true),
                                "Cancelling active periodic execution 2 must succeed (round " + round + ")");
                        assertTrue(exec2Done.await(5L, TimeUnit.SECONDS));
                        assertTrue(exec2Interrupted.get(),
                                "Execution 2 must receive interrupt (previous execution must not clobber runner)");
                        assertTrue(sf.isCancelled());
                        assertTrue(sf.isDone());
                    }
                } finally {
                    pool.shutdownNow();
                    assertTrue(pool.awaitTermination(5L, TimeUnit.SECONDS));
                }
            });
            assertEquals("pass", res.status, () -> "seed " + runSeed + ": " + describe(res));
        }
    }

    // -------------------------------------------------------------------------
    // 6. Y-JVM-06: Deep CompletableFuture chains execute in O(1) stack depth
    // -------------------------------------------------------------------------

    @Test
    void deepCompletableFutureChainsExecuteWithoutStackOverflow(@TempDir Path dir) throws Throwable {
        final int depth = 50_000;

        // (a) Inside active RewindScheduler session: 50,000-stage synchronous thenApply chain
        RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("y06-apply"), 1L);
        cfg.maxSteps = 2_000_000L;
        RewindScheduler.SessionResult res = runSession(cfg, sched -> {
            RewindCompletableFuture<Integer> root = new RewindCompletableFuture<>();
            CompletableFuture<Integer> cur = root;
            for (int i = 0; i < depth; i++) {
                cur = cur.thenApply(x -> x + 1);
            }
            assertTrue(root.complete(0));
            assertEquals(depth, cur.get());

            // Also test nested completion inside a user callback: innerChild must settle before inner.complete returns
            RewindCompletableFuture<Integer> outer = new RewindCompletableFuture<>();
            CompletableFuture<Integer> outerTail = outer.thenApply(v -> {
                RewindCompletableFuture<Integer> inner = new RewindCompletableFuture<>();
                CompletableFuture<Integer> innerChain = inner;
                for (int i = 0; i < depth; i++) {
                    innerChain = innerChain.thenApply(x -> x + 1);
                }
                assertTrue(inner.complete(v));
                int immediate = innerChain.getNow(-1);
                assertEquals(v + depth, immediate,
                        "Nested complete() inside user callback must settle inner chain before returning");
                return immediate;
            });
            assertTrue(outer.complete(7));
            assertEquals(7 + depth, outerTail.get());
        });
        assertEquals("pass", res.status, () -> describe(res));

        // (b) Inside active RewindScheduler session: exceptional propagation + mixed stage types across 50,000 stages
        RewindScheduler.SessionConfig mixedCfg = baseConfig(dir.resolve("y06-mixed"), 2L);
        mixedCfg.maxSteps = 2_000_000L;
        RewindScheduler.SessionResult mixedRes = runSession(mixedCfg, sched -> {
            RewindCompletableFuture<Integer> rootEx = new RewindCompletableFuture<>();
            CompletableFuture<Integer> curEx = rootEx;
            for (int i = 0; i < depth; i++) {
                curEx = curEx.thenApply(x -> x + 1);
            }
            curEx = curEx.exceptionally(ex -> 100);
            for (int i = 0; i < 1_000; i++) {
                curEx = curEx.thenApply(x -> x + 1);
            }
            assertTrue(rootEx.completeExceptionally(new IllegalStateException("boom")));
            assertEquals(1_100, curEx.get());

            RewindCompletableFuture<Integer> rootMixed = new RewindCompletableFuture<>();
            CompletableFuture<Integer> curMixed = rootMixed;
            for (int i = 0; i < depth / 2; i++) {
                curMixed = curMixed.handle((v, ex) -> v + 1);
                curMixed = curMixed.whenComplete((v, ex) -> { });
            }
            assertTrue(rootMixed.complete(0));
            assertEquals(depth / 2, curMixed.get());
        });
        assertEquals("pass", mixedRes.status, () -> describe(mixedRes));

        // (c) Outside RewindScheduler session: 50,000-stage synchronous thenApply chain
        RewindCompletableFuture<Integer> unschedRoot = new RewindCompletableFuture<>();
        CompletableFuture<Integer> unschedCur = unschedRoot;
        for (int i = 0; i < depth; i++) {
            unschedCur = unschedCur.thenApply(x -> x + 1);
        }
        assertTrue(unschedRoot.complete(0));
        assertEquals(depth, unschedCur.get());
    }

    // -------------------------------------------------------------------------
    // 7. Regression check: writer filling small kernel send buffer before peer accept()
    // -------------------------------------------------------------------------

    @Test
    void channelWriteBeforePeerAcceptDoesNotBlockInKernelWrite(@TempDir Path dir) throws Throwable {
        final int totalBytes = 256 * 1024;
        final byte[] payload = new byte[totalBytes];
        for (int i = 0; i < totalBytes; i++) {
            payload[i] = (byte) (i * 31 + 7);
        }
        for (long seed = 1L; seed <= 4L; seed++) {
            final long runSeed = seed;
            List<Closeable> cleanup = Collections.synchronizedList(new ArrayList<>());
            try {
                RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("y07-io-" + seed), seed), sched -> {
                    ServerSocketChannel ssc = ServerSocketChannel.open();
                    cleanup.add(ssc);
                    RewindHooks.serverSocketChannelBind(
                            ssc, new InetSocketAddress(InetAddress.getLoopbackAddress(), 0), "Y07.java", 1);
                    InetSocketAddress addr = (InetSocketAddress) ssc.getLocalAddress();

                    byte[] received = new byte[totalBytes];
                    AtomicBoolean writerStarted = new AtomicBoolean(false);
                    RewindThread server = spawn("y07-server", () -> {
                        // Force writer to enter socketChannelWrite BEFORE server accepts (readerTracked == false)
                        while (!writerStarted.get()) {
                            RewindHooks.threadYield("Y07.java", 2);
                        }
                        SocketChannel accepted = RewindHooks.serverSocketChannelAccept(ssc, "Y07.java", 3);
                        cleanup.add(accepted);
                        accepted.setOption(StandardSocketOptions.SO_RCVBUF, 4096);
                        ByteBuffer dst = ByteBuffer.wrap(received);
                        while (dst.hasRemaining()) {
                            int r = RewindHooks.socketChannelRead(accepted, dst, "Y07.java", 4);
                            if (r < 0) {
                                break;
                            }
                        }
                    });

                    SocketChannel client = SocketChannel.open();
                    cleanup.add(client);
                    client.setOption(StandardSocketOptions.SO_SNDBUF, 4096);
                    RewindHooks.socketChannelConnect(client, addr, "Y07.java", 5);
                    writerStarted.set(true);

                    for (int off = 0; off < totalBytes; off += 32_768) {
                        int len = Math.min(32_768, totalBytes - off);
                        ByteBuffer src = ByteBuffer.wrap(payload, off, len);
                        while (src.hasRemaining()) {
                            RewindHooks.socketChannelWrite(client, src, "Y07.java", 6);
                        }
                    }
                    RewindHooks.channelClose(client);
                    RewindHooks.threadJoin(server, "Y07.java", 7);
                    assertArrayEquals(payload, received);
                });
                assertEquals("pass", res.status, () -> "seed " + runSeed + ": " + describe(res));
            } finally {
                for (int i = cleanup.size() - 1; i >= 0; i--) {
                    closeQuietly(cleanup.get(i));
                }
            }
        }
    }
}
