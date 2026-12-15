package dev.rewind;

import dev.rewind.agent.BytecodeCache;
import dev.rewind.agent.ClassSummaryIndex;
import dev.rewind.agent.RewindClassTransformer;
import dev.rewind.rt.EventLog;
import dev.rewind.rt.EventLog.CanonicalEvent;
import dev.rewind.rt.RewindCountDownLatch;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindInstrumentationCoverage;
import dev.rewind.rt.RewindReentrantLock;
import dev.rewind.rt.RewindReentrantReadWriteLock;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindSemaphore;
import dev.rewind.rt.RewindStampedLock;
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
import java.io.ByteArrayInputStream;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStreamWriter;
import java.lang.reflect.Method;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.nio.ByteBuffer;
import java.nio.channels.ClosedByInterruptException;
import java.nio.channels.ServerSocketChannel;
import java.nio.channels.SocketChannel;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Collections;
import java.util.Date;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;
import java.util.concurrent.locks.Condition;

import static org.junit.jupiter.api.Assertions.*;

@Timeout(90)
public class WaveVJvmFixesTest {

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
                WaveVJvmFixesTest.class.getClassLoader(), rawMap, transMap);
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

    private static List<CanonicalEvent> readEvents(Path runDir) throws IOException {
        return EventLog.readAll(runDir.resolve("events.jsonl"));
    }

    private static boolean hasEventOp(List<CanonicalEvent> events, String op) {
        for (CanonicalEvent ev : events) {
            if (op.equals(ev.op)) {
                return true;
            }
        }
        return false;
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

    private static void awaitQuietly(CountDownLatch latch) {
        long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(15L);
        while (System.nanoTime() < deadline) {
            try {
                if (latch.await(100L, TimeUnit.MILLISECONDS)) {
                    return;
                }
            } catch (InterruptedException ignored) {
                // ignore abort supervisor interrupt
            }
        }
        fail("latch timed out");
    }

    // -------------------------------------------------------------------------
    // 1. V-JVM-01: ReentrantLock mutual exclusion across session boundaries
    // -------------------------------------------------------------------------

    @Test
    void reentrantLockMutualExclusionHoldsAcrossSessionBoundaries(@TempDir Path dir) throws Throwable {
        // (a) External thread acquires super.lock() BEFORE session starts; managed session must observe contention.
        RewindReentrantLock extLock = new RewindReentrantLock();
        CountDownLatch extLocked = new CountDownLatch(1);
        CountDownLatch releaseExt = new CountDownLatch(1);
        AtomicBoolean insideCritical = new AtomicBoolean(false);
        AtomicBoolean mutualExclusionViolated = new AtomicBoolean(false);

        Thread externalHolder = new Thread(() -> {
            extLock.lock();
            try {
                assertFalse(insideCritical.getAndSet(true));
                extLocked.countDown();
                awaitQuietly(releaseExt);
                try {
                    Thread.sleep(30L);
                } catch (InterruptedException ignored) {
                }
                insideCritical.set(false);
            } finally {
                extLock.unlock();
            }
        }, "v01-ext-holder");
        externalHolder.start();
        assertTrue(extLocked.await(10L, TimeUnit.SECONDS));

        AtomicBoolean tryLockWhileExtHeld = new AtomicBoolean(true);
        AtomicBoolean timedTryLockWhileExtHeld = new AtomicBoolean(true);
        AtomicBoolean isLockedWhileExtHeld = new AtomicBoolean(false);
        AtomicBoolean heldByCurrentWhileExtHeld = new AtomicBoolean(true);
        AtomicBoolean managedAcquiredAfterExtRelease = new AtomicBoolean(false);

        // Schedule delayed release of externalHolder while managed session runs lock.lock()
        Thread releaser = new Thread(() -> {
            try {
                Thread.sleep(25L);
            } catch (InterruptedException ignored) {
            }
            releaseExt.countDown();
        }, "v01-ext-releaser");
        releaser.start();

        RewindScheduler.SessionResult resA = runSession(baseConfig(dir.resolve("v01-a"), 1L), sched -> {
            isLockedWhileExtHeld.set(extLock.isLocked());
            heldByCurrentWhileExtHeld.set(extLock.isHeldByCurrentThread());
            tryLockWhileExtHeld.set(extLock.tryLock());
            timedTryLockWhileExtHeld.set(extLock.tryLock(5L, TimeUnit.MILLISECONDS));

            // Now block in lock() until externalHolder finishes sleeping 30ms and unlocks!
            extLock.lock();
            try {
                if (insideCritical.getAndSet(true)) {
                    mutualExclusionViolated.set(true);
                }
                managedAcquiredAfterExtRelease.set(extLock.isHeldByCurrentThread() && extLock.getHoldCount() == 1);
                insideCritical.set(false);
            } finally {
                extLock.unlock();
            }
        });
        releaser.join(5_000L);
        externalHolder.join(5_000L);

        assertEquals("pass", resA.status, () -> describe(resA));
        assertTrue(isLockedWhileExtHeld.get());
        assertFalse(heldByCurrentWhileExtHeld.get());
        assertFalse(tryLockWhileExtHeld.get(), "tryLock() must return false while real lock is held externally");
        assertFalse(timedTryLockWhileExtHeld.get(), "timed tryLock() must fail while real lock is held externally");
        assertTrue(managedAcquiredAfterExtRelease.get());
        assertFalse(mutualExclusionViolated.get(), "External and managed threads must never overlap in lock");
        assertFalse(extLock.isLocked());

        // (b) Current thread acquires lock BEFORE startSession() -> reentrant inside session & blocks other managed thread
        RewindReentrantLock reentrantPreLock = new RewindReentrantLock();
        reentrantPreLock.lock();
        RewindScheduler.SessionResult resB = runSession(baseConfig(dir.resolve("v01-b"), 2L), sched -> {
            assertTrue(reentrantPreLock.isLocked());
            assertTrue(reentrantPreLock.isHeldByCurrentThread());
            assertEquals(1, reentrantPreLock.getHoldCount());

            reentrantPreLock.lock();
            assertEquals(2, reentrantPreLock.getHoldCount());
            reentrantPreLock.unlock();
            assertEquals(1, reentrantPreLock.getHoldCount());

            AtomicBoolean workerSawTryLockFalse = new AtomicBoolean(false);
            AtomicBoolean workerAcquired = new AtomicBoolean(false);
            AtomicBoolean mainUnlocked = new AtomicBoolean(false);
            RewindThread worker = spawn(() -> {
                workerSawTryLockFalse.set(!reentrantPreLock.tryLock());
                reentrantPreLock.lock();
                try {
                    assertTrue(mainUnlocked.get(), "worker must wait until main unlocks real hold");
                    workerAcquired.set(true);
                } finally {
                    reentrantPreLock.unlock();
                }
            });
            RewindHooks.threadYield("V01.java", 1);
            mainUnlocked.set(true);
            reentrantPreLock.unlock();
            assertFalse(reentrantPreLock.isHeldByCurrentThread());
            RewindHooks.threadJoin(worker, "V01.java", 2);
            assertTrue(workerSawTryLockFalse.get());
            assertTrue(workerAcquired.get());
        });
        assertEquals("pass", resB.status, () -> describe(resB));
        assertFalse(reentrantPreLock.isLocked());

        // (c) Unmanaged IGNORED thread during active session vs managed thread mutual exclusion in both directions
        RewindReentrantLock mixedLock = new RewindReentrantLock();
        RewindScheduler.SessionConfig mixedCfg = baseConfig(dir.resolve("v01-c"), 3L);
        mixedCfg.unmanagedPolicy = RewindScheduler.UnmanagedThreadPolicy.IGNORE;
        RewindScheduler.SessionResult resC = runSession(mixedCfg, sched -> {
            // Direction 1: managed thread holds virtual lock, ignored thread must see tryLock() == false
            mixedLock.lock();
            AtomicBoolean unmTryWhileManagedHeld = new AtomicBoolean(true);
            Thread unm1 = new Thread(() -> unmTryWhileManagedHeld.set(mixedLock.tryLock()), "v01-unm1");
            unm1.start();
            unm1.join(5_000L);
            mixedLock.unlock();
            assertFalse(unmTryWhileManagedHeld.get(), "Unmanaged thread must not acquire while managed thread holds lock");

            // Direction 2: unmanaged ignored thread holds real lock, managed thread tryLock() == false and lock() waits
            CountDownLatch unmLocked = new CountDownLatch(1);
            CountDownLatch unmRelease = new CountDownLatch(1);
            AtomicBoolean unmInCs = new AtomicBoolean(false);
            AtomicBoolean overlap = new AtomicBoolean(false);
            Thread unm2 = new Thread(() -> {
                mixedLock.lock();
                try {
                    unmInCs.set(true);
                    unmLocked.countDown();
                    awaitQuietly(unmRelease);
                    try {
                        Thread.sleep(25L);
                    } catch (InterruptedException ignored) {
                    }
                    unmInCs.set(false);
                } finally {
                    mixedLock.unlock();
                }
            }, "v01-unm2");
            unm2.start();
            assertTrue(unmLocked.await(10L, TimeUnit.SECONDS));
            assertFalse(mixedLock.tryLock(), "Managed tryLock() must fail while unmanaged thread holds real lock");

            Thread unm2Releaser = new Thread(() -> {
                try {
                    Thread.sleep(20L);
                } catch (InterruptedException ignored) {
                }
                unmRelease.countDown();
            }, "v01-unm2-rel");
            unm2Releaser.start();

            mixedLock.lock();
            try {
                if (unmInCs.get()) {
                    overlap.set(true);
                }
            } finally {
                mixedLock.unlock();
            }
            unm2Releaser.join(5_000L);
            unm2.join(5_000L);
            assertFalse(overlap.get());
        });
        assertEquals("pass", resC.status, () -> describe(resC));

        // (d) Prior aborted session S1 leaving live virtual holder -> new session S2 must respect virtual hold
        System.setProperty(RewindScheduler.TEARDOWN_JOIN_MS_PROPERTY, "200");
        RewindReentrantLock crossSessionLock = new RewindReentrantLock();
        CountDownLatch inFinally = new CountDownLatch(1);
        CountDownLatch releaseS1 = new CountDownLatch(1);
        AtomicReference<Throwable> s1UnlockErr = new AtomicReference<>();

        RewindScheduler.SessionConfig cfg1 = baseConfig(dir.resolve("v01-s1"), 4L);
        cfg1.maxSteps = 500L;
        RewindScheduler s1 = RewindScheduler.startSession(cfg1);
        RewindThread s1Worker = new RewindThread(() -> {
            crossSessionLock.lock();
            try {
                for (long i = 0; i < 10_000_000L; i++) {
                    RewindHooks.onLoopBackEdge("V01S1.java:1");
                }
            } finally {
                inFinally.countDown();
                awaitQuietly(releaseS1);
                try {
                    crossSessionLock.unlock();
                } catch (Throwable t) {
                    s1UnlockErr.set(t);
                }
            }
        }, "v01-s1-worker");
        Throwable s1Err = null;
        try {
            s1Worker.start();
            RewindHooks.threadJoin(s1Worker, "V01S1.java", 2);
        } catch (Throwable t) {
            s1Err = t;
        }
        awaitQuietly(inFinally);
        RewindScheduler.SessionResult resS1 = s1.endSession(s1Err);
        assertEquals("timeout", resS1.status);
        assertTrue(s1Worker.isAlive(), "s1Worker must still be alive holding lock virtually across S2 start");
        Thread.interrupted();

        System.setProperty(RewindScheduler.TEARDOWN_JOIN_MS_PROPERTY, "60000");
        Thread s1Releaser = new Thread(() -> {
            try {
                Thread.sleep(30L);
            } catch (InterruptedException ignored) {
            }
            releaseS1.countDown();
        }, "v01-s1-rel");
        s1Releaser.start();

        AtomicBoolean s2SawLocked = new AtomicBoolean(false);
        AtomicBoolean s2TryLockFailed = new AtomicBoolean(false);
        AtomicBoolean s2Acquired = new AtomicBoolean(false);
        RewindScheduler.SessionResult resS2 = runSession(baseConfig(dir.resolve("v01-s2"), 5L), sched -> {
            s2SawLocked.set(crossSessionLock.isLocked());
            s2TryLockFailed.set(!crossSessionLock.tryLock());
            crossSessionLock.lock();
            try {
                s2Acquired.set(crossSessionLock.isHeldByCurrentThread());
            } finally {
                crossSessionLock.unlock();
            }
        });
        s1Releaser.join(5_000L);
        s1Worker.join(5_000L);
        assertNull(s1UnlockErr.get(), "S1 worker unlock must not throw after S2 started");
        assertEquals("pass", resS2.status, () -> describe(resS2));
        assertTrue(s2SawLocked.get());
        assertTrue(s2TryLockFailed.get());
        assertTrue(s2Acquired.get());
    }

    // -------------------------------------------------------------------------
    // 2. V-JVM-02: Write-lock condition wait with retained read holds
    // -------------------------------------------------------------------------

    @Test
    void writeLockConditionAwaitWithRetainedReadLockMatchesJdkSemantics(@TempDir Path dir) throws Throwable {
        RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("v02"), 7L), sched -> {
            RewindReentrantReadWriteLock rwl = new RewindReentrantReadWriteLock();
            Condition cond = rwl.writeLock().newCondition();

            // (a) Timed await / awaitNanos / awaitUntil while holding write lock + 2 read holds
            rwl.writeLock().lock();
            rwl.readLock().lock();
            rwl.readLock().lock();
            assertEquals(1, rwl.getWriteHoldCount());
            assertEquals(2, rwl.getReadHoldCount());
            assertEquals(2, rwl.getReadLockCount());

            assertFalse(cond.await(15L, TimeUnit.MILLISECONDS));
            assertEquals(1, rwl.getWriteHoldCount());
            assertEquals(2, rwl.getReadHoldCount());
            assertEquals(2, rwl.getReadLockCount());

            assertTrue(cond.awaitNanos(5_000_000L) <= 0L);
            assertEquals(1, rwl.getWriteHoldCount());
            assertEquals(2, rwl.getReadHoldCount());

            assertFalse(cond.awaitUntil(new Date(RewindHooks.currentTimeMillis() + 10L)));
            assertEquals(1, rwl.getWriteHoldCount());
            assertEquals(2, rwl.getReadHoldCount());

            // (b) Another thread acquires writeLock while waiter is awaiting, signals, and waiter reacquires both
            AtomicBoolean waiterParked = new AtomicBoolean(false);
            AtomicBoolean signalerAcquiredWrite = new AtomicBoolean(false);
            AtomicInteger signalerObservedReadCount = new AtomicInteger(-1);
            RewindThread signaler = spawn(() -> {
                while (!waiterParked.get()) {
                    RewindHooks.threadYield("V02.java", 1);
                }
                rwl.writeLock().lock();
                try {
                    signalerAcquiredWrite.set(true);
                    signalerObservedReadCount.set(rwl.getReadLockCount());
                    cond.signal();
                } finally {
                    rwl.writeLock().unlock();
                }
            });

            waiterParked.set(true);
            assertTrue(cond.await(5L, TimeUnit.SECONDS), "Signaled downgraded await must return true");
            assertEquals(1, rwl.getWriteHoldCount());
            assertEquals(2, rwl.getReadHoldCount());
            assertEquals(2, rwl.getReadLockCount());
            RewindHooks.threadJoin(signaler, "V02.java", 2);
            assertTrue(signalerAcquiredWrite.get());
            assertEquals(0, signalerObservedReadCount.get());

            // (c) Untimed await & awaitUninterruptibly
            AtomicBoolean untimedDone = new AtomicBoolean(false);
            RewindThread w2 = spawn(() -> {
                rwl.writeLock().lock();
                try {
                    cond.signalAll();
                    untimedDone.set(true);
                } finally {
                    rwl.writeLock().unlock();
                }
            });
            cond.await();
            RewindHooks.threadJoin(w2, "V02.java", 3);
            assertTrue(untimedDone.get());
            assertEquals(1, rwl.getWriteHoldCount());
            assertEquals(2, rwl.getReadHoldCount());

            // (d) Interrupted before await while holding write + read still throws IE and restores both holds
            Thread.currentThread().interrupt();
            assertThrows(InterruptedException.class, () -> cond.await(10L, TimeUnit.MILLISECONDS));
            assertEquals(1, rwl.getWriteHoldCount());
            assertEquals(2, rwl.getReadHoldCount());

            rwl.readLock().unlock();
            rwl.readLock().unlock();
            rwl.writeLock().unlock();
            assertEquals(0, rwl.getWriteHoldCount());
            assertEquals(0, rwl.getReadHoldCount());
            assertEquals(0, rwl.getReadLockCount());
            assertFalse(rwl.isWriteLocked());
        });
        assertEquals("pass", res.status, () -> describe(res));
    }

    // -------------------------------------------------------------------------
    // 3. V-JVM-03 & 6. V-JVM-06: Fair AQS cancellation & no-op releaseShared
    // -------------------------------------------------------------------------

    @Test
    void fairAqsWaiterCancellationAndTimeoutWakeEligibleSuccessors(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-v03");
        String src = ""
                + "package wavev.v03;\n"
                + "import java.util.concurrent.TimeUnit;\n"
                + "import java.util.concurrent.locks.AbstractQueuedLongSynchronizer;\n"
                + "import java.util.concurrent.locks.AbstractQueuedSynchronizer;\n"
                + "public class FairAqsFixtures {\n"
                + "    public static final class FairMutex extends AbstractQueuedSynchronizer {\n"
                + "        @Override protected boolean tryAcquire(int arg) {\n"
                + "            if (hasQueuedPredecessors()) return false;\n"
                + "            return compareAndSetState(0, 1);\n"
                + "        }\n"
                + "        @Override protected boolean tryRelease(int arg) {\n"
                + "            setState(0);\n"
                + "            return true;\n"
                + "        }\n"
                + "        public void lock() { acquire(1); }\n"
                + "        public void lockInterruptibly() throws InterruptedException { acquireInterruptibly(1); }\n"
                + "        public boolean tryLockNanos(long ns) throws InterruptedException { return tryAcquireNanos(1, ns); }\n"
                + "        public void unlock() { release(1); }\n"
                + "    }\n"
                + "    public static final class FairLongMutex extends AbstractQueuedLongSynchronizer {\n"
                + "        @Override protected boolean tryAcquire(long arg) {\n"
                + "            if (hasQueuedPredecessors()) return false;\n"
                + "            return compareAndSetState(0L, 1L);\n"
                + "        }\n"
                + "        @Override protected boolean tryRelease(long arg) {\n"
                + "            setState(0L);\n"
                + "            return true;\n"
                + "        }\n"
                + "        public void lock() { acquire(1L); }\n"
                + "        public void lockInterruptibly() throws InterruptedException { acquireInterruptibly(1L); }\n"
                + "        public boolean tryLockNanos(long ns) throws InterruptedException { return tryAcquireNanos(1L, ns); }\n"
                + "        public void unlock() { release(1L); }\n"
                + "    }\n"
                + "    public static final class FairSharedSem extends AbstractQueuedSynchronizer {\n"
                + "        public FairSharedSem(int permits) { setState(permits); }\n"
                + "        @Override protected int tryAcquireShared(int req) {\n"
                + "            if (hasQueuedPredecessors()) return -1;\n"
                + "            int cur = getState();\n"
                + "            int rem = cur - req;\n"
                + "            if (rem < 0 || compareAndSetState(cur, rem)) return rem;\n"
                + "            return -1;\n"
                + "        }\n"
                + "        @Override protected boolean tryReleaseShared(int rel) {\n"
                + "            int cur = getState();\n"
                + "            return compareAndSetState(cur, cur + rel);\n"
                + "        }\n"
                + "        public boolean tryTakeNanos(int req, long ns) throws InterruptedException {\n"
                + "            return tryAcquireSharedNanos(req, ns);\n"
                + "        }\n"
                + "        public void take(int req) throws InterruptedException { acquireSharedInterruptibly(req); }\n"
                + "        public void give(int rel) { releaseShared(rel); }\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Map.of("wavev/v03/FairAqsFixtures.java", src));
        ClassLoader loader = loadTransformedClasses(
                classesDir,
                new String[]{
                        "wavev/v03/FairAqsFixtures",
                        "wavev/v03/FairAqsFixtures$FairMutex",
                        "wavev/v03/FairAqsFixtures$FairLongMutex",
                        "wavev/v03/FairAqsFixtures$FairSharedSem"
                },
                "sync",
                false,
                false);
        Class<?> mutexCls = Class.forName("wavev.v03.FairAqsFixtures$FairMutex", true, loader);
        Class<?> longMutexCls = Class.forName("wavev.v03.FairAqsFixtures$FairLongMutex", true, loader);
        Class<?> sharedSemCls = Class.forName("wavev.v03.FairAqsFixtures$FairSharedSem", true, loader);

        // Sweep seeds so both T1-before-T2 and T2-before-T1 after release are exercised
        for (long seed = 1L; seed <= 8L; seed++) {
            final long runSeed = seed;
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("v03-int-" + seed), seed);
            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                Object mutex = mutexCls.getConstructor().newInstance();
                mutexCls.getMethod("lock").invoke(mutex);

                RewindThread t1 = spawn(() -> {
                    try {
                        mutexCls.getMethod("lockInterruptibly").invoke(mutex);
                        mutexCls.getMethod("unlock").invoke(mutex);
                    } catch (java.lang.reflect.InvocationTargetException ite) {
                        if (!(ite.getCause() instanceof InterruptedException)) {
                            throw ite;
                        }
                    }
                });
                while (dev.rewind.rt.RewindAqsHooks.getQueueLength(mutex) < 1) {
                    RewindHooks.threadYield("V03.java", 1);
                }

                AtomicBoolean t2Acquired = new AtomicBoolean(false);
                RewindThread t2 = spawn(() -> {
                    mutexCls.getMethod("lock").invoke(mutex);
                    t2Acquired.set(true);
                    mutexCls.getMethod("unlock").invoke(mutex);
                });
                while (dev.rewind.rt.RewindAqsHooks.getQueueLength(mutex) < 2) {
                    RewindHooks.threadYield("V03.java", 2);
                }

                // Cancel head waiter T1 right around release so T2 can observe T1 as predecessor then T1 unregisters
                RewindHooks.threadInterrupt(t1);
                mutexCls.getMethod("unlock").invoke(mutex);

                RewindHooks.threadJoin(t1, "V03.java", 3);
                RewindHooks.threadJoin(t2, "V03.java", 4);
                assertTrue(t2Acquired.get(), "Successor T2 must acquire after head T1 cancels");
            });
            assertEquals("pass", res.status, () -> "seed " + runSeed + ": " + describe(res));
        }

        // Fair AbstractQueuedLongSynchronizer cancellation
        for (long seed = 1L; seed <= 4L; seed++) {
            final long runSeed = seed;
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("v03-long-" + seed), seed);
            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                Object mutex = longMutexCls.getConstructor().newInstance();
                longMutexCls.getMethod("lock").invoke(mutex);

                RewindThread t1 = spawn(() -> {
                    try {
                        longMutexCls.getMethod("tryLockNanos", long.class)
                                .invoke(mutex, TimeUnit.MILLISECONDS.toNanos(100L));
                    } catch (java.lang.reflect.InvocationTargetException ite) {
                        if (!(ite.getCause() instanceof InterruptedException)) {
                            throw ite;
                        }
                    }
                });
                while (dev.rewind.rt.RewindAqsHooks.getQueueLength(mutex) < 1) {
                    RewindHooks.threadYield("V03.java", 5);
                }

                AtomicBoolean t2Acquired = new AtomicBoolean(false);
                RewindThread t2 = spawn(() -> {
                    longMutexCls.getMethod("lock").invoke(mutex);
                    t2Acquired.set(true);
                    longMutexCls.getMethod("unlock").invoke(mutex);
                });
                while (dev.rewind.rt.RewindAqsHooks.getQueueLength(mutex) < 2) {
                    RewindHooks.threadYield("V03.java", 6);
                }

                RewindHooks.threadInterrupt(t1);
                longMutexCls.getMethod("unlock").invoke(mutex);

                RewindHooks.threadJoin(t1, "V03.java", 7);
                RewindHooks.threadJoin(t2, "V03.java", 8);
                assertTrue(t2Acquired.get());
            });
            assertEquals("pass", res.status, () -> "long seed " + runSeed + ": " + describe(res));
        }

        // Fair shared AQS timed-out head waiter (needed 5 permits, only 2 released; T2 needs 1 permit!)
        for (long seed = 1L; seed <= 6L; seed++) {
            final long runSeed = seed;
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("v03-shared-" + seed), seed);
            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                Object sem = sharedSemCls.getConstructor(int.class).newInstance(0);
                AtomicBoolean t1Got = new AtomicBoolean(true);
                RewindThread t1 = spawn(() -> {
                    boolean ok = (Boolean) sharedSemCls.getMethod("tryTakeNanos", int.class, long.class)
                            .invoke(sem, 5, TimeUnit.MILLISECONDS.toNanos(10L));
                    t1Got.set(ok);
                });
                while (dev.rewind.rt.RewindAqsHooks.getQueueLength(sem) < 1) {
                    RewindHooks.threadYield("V03.java", 9);
                }

                AtomicBoolean t2Got = new AtomicBoolean(false);
                RewindThread t2 = spawn(() -> {
                    sharedSemCls.getMethod("take", int.class).invoke(sem, 1);
                    t2Got.set(true);
                });
                while (dev.rewind.rt.RewindAqsHooks.getQueueLength(sem) < 2) {
                    RewindHooks.threadYield("V03.java", 10);
                }

                // Release 2 permits: T1 (needs 5) cannot acquire and will time out; T2 (needs 1) must wake on T1 timeout
                sharedSemCls.getMethod("give", int.class).invoke(sem, 2);

                RewindHooks.threadJoin(t1, "V03.java", 11);
                RewindHooks.threadJoin(t2, "V03.java", 12);
                assertFalse(t1Got.get());
                assertTrue(t2Got.get(), "Shared successor T2 must acquire after head T1 times out");
            });
            assertEquals("pass", res.status, () -> "shared seed " + runSeed + ": " + describe(res));
        }
    }

    // -------------------------------------------------------------------------
    // 4. V-JVM-04: Interrupt checks in Semaphore & StampedLock merge interruptHb
    // -------------------------------------------------------------------------

    @Test
    void interruptBeforeSemaphoreAndStampedLockMergesInterruptHb(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-v04");
        String src = ""
                + "package wavev.v04;\n"
                + "public class Box {\n"
                + "    public int payload = 0;\n"
                + "    public void write(int v) { payload = v; }\n"
                + "    public int read() { return payload; }\n"
                + "}\n";
        compileSources(classesDir, Map.of("wavev/v04/Box.java", src));
        ClassLoader loader = loadTransformedClasses(
                classesDir, new String[]{"wavev/v04/Box"}, "full", false, true);
        Class<?> boxCls = Class.forName("wavev.v04.Box", true, loader);

        String[] modes = {
                "sem-acquire",
                "sem-tryAcquireTimed",
                "sl-writeInterruptibly",
                "sl-tryWriteTimed",
                "sl-readInterruptibly",
                "sl-tryReadTimed"
        };

        RewindHooks.STALE_READS_ACTIVE = true;
        try {
            for (String mode : modes) {
                Path runDir = dir.resolve("v04-" + mode);
                RewindScheduler.SessionConfig cfg = baseConfig(runDir, 3L);
                cfg.staleReads = true;
                cfg.detectRaces = true;
                RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                    Object box = boxCls.getConstructor().newInstance();
                    RewindSemaphore sem = new RewindSemaphore(1);
                    RewindStampedLock sl = new RewindStampedLock();
                    AtomicBoolean readerReady = new AtomicBoolean(false);
                    AtomicBoolean interruptedDone = new AtomicBoolean(false);

                    RewindThread reader = spawn(() -> {
                        readerReady.set(true);
                        while (!interruptedDone.get()) {
                            RewindHooks.threadYield("V04.java", 1);
                        }
                        try {
                            switch (mode) {
                                case "sem-acquire":
                                    sem.acquire();
                                    break;
                                case "sem-tryAcquireTimed":
                                    sem.tryAcquire(1, 50L, TimeUnit.MILLISECONDS);
                                    break;
                                case "sl-writeInterruptibly":
                                    sl.writeLockInterruptibly();
                                    break;
                                case "sl-tryWriteTimed":
                                    sl.tryWriteLock(50L, TimeUnit.MILLISECONDS);
                                    break;
                                case "sl-readInterruptibly":
                                    sl.readLockInterruptibly();
                                    break;
                                case "sl-tryReadTimed":
                                    sl.tryReadLock(50L, TimeUnit.MILLISECONDS);
                                    break;
                                default:
                                    throw new AssertionError(mode);
                            }
                            fail("Expected InterruptedException for " + mode);
                        } catch (InterruptedException expected) {
                            for (int i = 0; i < 40; i++) {
                                int v = (Integer) boxCls.getMethod("read").invoke(box);
                                assertEquals(42, v, "Impossible stale read after interrupt in " + mode);
                            }
                        }
                    });

                    while (!readerReady.get()) {
                        RewindHooks.threadYield("V04.java", 2);
                    }
                    boxCls.getMethod("write", int.class).invoke(box, 42);
                    RewindHooks.threadInterrupt(reader);
                    interruptedDone.set(true);
                    RewindHooks.threadJoin(reader, "V04.java", 3);
                });
                assertEquals("pass", res.status, () -> mode + ": " + describe(res));
                List<CanonicalEvent> events = readEvents(runDir);
                assertFalse(hasEventOp(events, "chaos.stale_read"),
                        "Must not inject stale read after interrupt HB in " + mode);
                assertFalse(hasDataRaceOn(events, "Box#payload"),
                        "Must not report data race after interrupt HB in " + mode);
            }
        } finally {
            RewindHooks.STALE_READS_ACTIVE = false;
        }
    }

    // -------------------------------------------------------------------------
    // 5. V-JVM-05: Semaphore & StampedLock clocks scoped per scheduler session
    // -------------------------------------------------------------------------

    @Test
    void semaphoreAndStampedLockClocksDoNotLeakAcrossSessions(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-v05");
        String src = ""
                + "package wavev.v05;\n"
                + "public class SharedState {\n"
                + "    public int semVal = 0;\n"
                + "    public int slVal = 0;\n"
                + "    public int cdlVal = 0;\n"
                + "    public void writeSem(int v) { semVal = v; }\n"
                + "    public int readSem() { return semVal; }\n"
                + "    public void writeSl(int v) { slVal = v; }\n"
                + "    public int readSl() { return slVal; }\n"
                + "    public void writeCdl(int v) { cdlVal = v; }\n"
                + "    public int readCdl() { return cdlVal; }\n"
                + "}\n";
        compileSources(classesDir, Map.of("wavev/v05/SharedState.java", src));
        ClassLoader loader = loadTransformedClasses(
                classesDir, new String[]{"wavev/v05/SharedState"}, "full", false, true);
        Class<?> stateCls = Class.forName("wavev.v05.SharedState", true, loader);

        RewindSemaphore reusedSem = new RewindSemaphore(1);
        RewindStampedLock reusedSl = new RewindStampedLock();
        RewindCountDownLatch reusedLatch = new RewindCountDownLatch(1);

        // Session A: spawn threads (T1, T2) and advance their clocks on reused primitives
        RewindScheduler.SessionConfig cfgA = baseConfig(dir.resolve("v05-a"), 1L);
        cfgA.detectRaces = true;
        RewindScheduler.SessionResult resA = runSession(cfgA, sched -> {
            RewindThread t1 = spawn(() -> {
                for (int i = 0; i < 4; i++) {
                    reusedSem.release();
                    reusedSem.acquire();
                    long ws = reusedSl.writeLock();
                    reusedSl.unlockWrite(ws);
                    long rs = reusedSl.readLock();
                    reusedSl.unlockRead(rs);
                }
                reusedLatch.countDown();
            });
            RewindThread t2 = spawn(() -> {
                reusedLatch.await();
                reusedSem.acquire();
                reusedSem.release();
            });
            RewindHooks.threadJoin(t1, "V05A.java", 1);
            RewindHooks.threadJoin(t2, "V05A.java", 2);
        });
        assertEquals("pass", resA.status, () -> describe(resA));

        // Session B: T1 writes WITHOUT releasing reused primitives; T2 acquires old permits/locks and reads.
        // Session A's clocks must NOT leak to suppress the real unsynchronized race!
        Path runDirB = dir.resolve("v05-b");
        RewindScheduler.SessionConfig cfgB = baseConfig(runDirB, 2L);
        cfgB.detectRaces = true;
        cfgB.staleReads = true;
        RewindHooks.STALE_READS_ACTIVE = true;
        try {
            Object state = stateCls.getConstructor().newInstance();
            RewindScheduler.SessionResult resB = runSession(cfgB, sched -> {
                AtomicBoolean t1Wrote = new AtomicBoolean(false);
                RewindThread t1 = spawn(() -> {
                    stateCls.getMethod("writeSem", int.class).invoke(state, 111);
                    stateCls.getMethod("writeSl", int.class).invoke(state, 222);
                    stateCls.getMethod("writeCdl", int.class).invoke(state, 333);
                    t1Wrote.set(true);
                });
                while (!t1Wrote.get()) {
                    RewindHooks.threadYield("V05B.java", 1);
                }
                RewindThread t2 = spawn(() -> {
                    reusedSem.acquire();
                    stateCls.getMethod("readSem").invoke(state);
                    reusedSem.release();

                    long opt = reusedSl.tryOptimisticRead();
                    assertTrue(opt != 0L);
                    stateCls.getMethod("readSl").invoke(state);
                    assertTrue(reusedSl.validate(opt));

                    reusedLatch.await();
                    stateCls.getMethod("readCdl").invoke(state);
                });
                RewindHooks.threadJoin(t1, "V05B.java", 2);
                RewindHooks.threadJoin(t2, "V05B.java", 3);
            });
            assertEquals("pass", resB.status, () -> describe(resB));
            List<CanonicalEvent> eventsB = readEvents(runDirB);
            assertTrue(hasDataRaceOn(eventsB, "SharedState#semVal"),
                    "Reused Semaphore must not leak Session A HB clock into Session B");
            assertTrue(hasDataRaceOn(eventsB, "SharedState#slVal"),
                    "Reused StampedLock must not leak Session A HB clock into Session B");
            assertTrue(hasDataRaceOn(eventsB, "SharedState#cdlVal"),
                    "Reused CountDownLatch must not leak Session A HB clock into Session B");

            // Positive check in Session C: proper release->acquire within Session C STILL establishes HB cleanly
            Path runDirC = dir.resolve("v05-c");
            RewindScheduler.SessionConfig cfgC = baseConfig(runDirC, 3L);
            cfgC.detectRaces = true;
            cfgC.staleReads = true;
            Object stateC = stateCls.getConstructor().newInstance();
            RewindScheduler.SessionResult resC = runSession(cfgC, sched -> {
                RewindThread writer = spawn(() -> {
                    stateCls.getMethod("writeSem", int.class).invoke(stateC, 444);
                    reusedSem.release();
                    long ws = reusedSl.writeLock();
                    stateCls.getMethod("writeSl", int.class).invoke(stateC, 555);
                    reusedSl.unlockWrite(ws);
                });
                reusedSem.acquire();
                assertEquals(444, (Integer) stateCls.getMethod("readSem").invoke(stateC));
                long rs = reusedSl.readLock();
                try {
                    // Ensure writer ran unlockWrite before reader acquired readLock when scheduled after writer
                    RewindHooks.threadYield("V05C.java", 1);
                } finally {
                    reusedSl.unlockRead(rs);
                }
                RewindHooks.threadJoin(writer, "V05C.java", 2);
                long opt = reusedSl.tryOptimisticRead();
                assertEquals(555, (Integer) stateCls.getMethod("readSl").invoke(stateC));
                assertTrue(reusedSl.validate(opt));
            });
            assertEquals("pass", resC.status, () -> describe(resC));
            List<CanonicalEvent> eventsC = readEvents(runDirC);
            assertFalse(hasDataRaceOn(eventsC, "SharedState#semVal"));
            assertFalse(hasDataRaceOn(eventsC, "SharedState#slVal"));
        } finally {
            RewindHooks.STALE_READS_ACTIVE = false;
        }
    }

    // -------------------------------------------------------------------------
    // 6. V-JVM-06: No-op AQS releaseShared must not suppress real races
    // -------------------------------------------------------------------------

    @Test
    void noopAqsReleaseSharedDoesNotFabricateHbEdge(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-v06");
        String src = ""
                + "package wavev.v06;\n"
                + "import java.util.concurrent.locks.AbstractQueuedLongSynchronizer;\n"
                + "import java.util.concurrent.locks.AbstractQueuedSynchronizer;\n"
                + "public class SharedLatchDriver {\n"
                + "    public static final class IntLatch extends AbstractQueuedSynchronizer {\n"
                + "        public IntLatch(int count) { setState(count); }\n"
                + "        @Override protected int tryAcquireShared(int ignored) { return getState() == 0 ? 1 : -1; }\n"
                + "        @Override protected boolean tryReleaseShared(int arg) {\n"
                + "            if (arg <= 0) return false;\n"
                + "            while (true) {\n"
                + "                int c = getState();\n"
                + "                if (c == 0) return false;\n"
                + "                int next = c - 1;\n"
                + "                if (compareAndSetState(c, next)) return next == 0;\n"
                + "            }\n"
                + "        }\n"
                + "        public boolean countDown(int arg) { return releaseShared(arg); }\n"
                + "        public void await() throws InterruptedException { acquireSharedInterruptibly(1); }\n"
                + "    }\n"
                + "    public static final class LongLatch extends AbstractQueuedLongSynchronizer {\n"
                + "        public LongLatch(long count) { setState(count); }\n"
                + "        @Override protected long tryAcquireShared(long ignored) { return getState() == 0L ? 1L : -1L; }\n"
                + "        @Override protected boolean tryReleaseShared(long arg) {\n"
                + "            if (arg <= 0L) return false;\n"
                + "            while (true) {\n"
                + "                long c = getState();\n"
                + "                if (c == 0L) return false;\n"
                + "                long next = c - 1L;\n"
                + "                if (compareAndSetState(c, next)) return next == 0L;\n"
                + "            }\n"
                + "        }\n"
                + "        public boolean countDown(long arg) { return releaseShared(arg); }\n"
                + "        public void await() throws InterruptedException { acquireSharedInterruptibly(1L); }\n"
                + "    }\n"
                + "    public int intData = 0;\n"
                + "    public int longData = 0;\n"
                + "    public int realData = 0;\n"
                + "    public void writeIntData(int v) { intData = v; }\n"
                + "    public int readIntData() { return intData; }\n"
                + "    public void writeLongData(int v) { longData = v; }\n"
                + "    public int readLongData() { return longData; }\n"
                + "    public void writeRealData(int v) { realData = v; }\n"
                + "    public int readRealData() { return realData; }\n"
                + "}\n";
        compileSources(classesDir, Map.of("wavev/v06/SharedLatchDriver.java", src));
        ClassLoader loader = loadTransformedClasses(
                classesDir,
                new String[]{
                        "wavev/v06/SharedLatchDriver",
                        "wavev/v06/SharedLatchDriver$IntLatch",
                        "wavev/v06/SharedLatchDriver$LongLatch"
                },
                "full",
                false,
                true);
        Class<?> drvCls = Class.forName("wavev.v06.SharedLatchDriver", true, loader);
        Class<?> intLatchCls = Class.forName("wavev.v06.SharedLatchDriver$IntLatch", true, loader);
        Class<?> longLatchCls = Class.forName("wavev.v06.SharedLatchDriver$LongLatch", true, loader);

        Path runDir = dir.resolve("v06");
        RewindScheduler.SessionConfig cfg = baseConfig(runDir, 5L);
        cfg.detectRaces = true;
        cfg.staleReads = true;
        RewindHooks.STALE_READS_ACTIVE = true;
        try {
            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                Object drv = drvCls.getConstructor().newInstance();

                // Int AQS: count=0 initially, T1 writes intData, calls releaseShared(1) -> returns FALSE (no-op);
                // T2 calls await() (succeeds because count==0) and reads intData -> MUST be a data race!
                Object intLatch = intLatchCls.getConstructor(int.class).newInstance(0);
                AtomicBoolean t1IntDone = new AtomicBoolean(false);
                RewindThread t1Int = spawn(() -> {
                    drvCls.getMethod("writeIntData", int.class).invoke(drv, 11);
                    boolean released = (Boolean) intLatchCls.getMethod("countDown", int.class).invoke(intLatch, 1);
                    assertFalse(released);
                    t1IntDone.set(true);
                });
                while (!t1IntDone.get()) {
                    RewindHooks.threadYield("V06.java", 1);
                }
                intLatchCls.getMethod("await").invoke(intLatch);
                drvCls.getMethod("readIntData").invoke(drv);
                RewindHooks.threadJoin(t1Int, "V06.java", 2);

                // Long AQS: count=2 initially, T1 writes longData, calls releaseShared(1) -> returns FALSE (2->1);
                // another thread finishes countDown(1)->true, then T2 awaits and reads longData: NO HB from T1!
                Object longLatch = longLatchCls.getConstructor(long.class).newInstance(2L);
                AtomicBoolean t1LongDone = new AtomicBoolean(false);
                RewindThread t1Long = spawn(() -> {
                    drvCls.getMethod("writeLongData", int.class).invoke(drv, 22);
                    boolean released = (Boolean) longLatchCls.getMethod("countDown", long.class).invoke(longLatch, 1L);
                    assertFalse(released);
                    t1LongDone.set(true);
                });
                while (!t1LongDone.get()) {
                    RewindHooks.threadYield("V06.java", 3);
                }
                assertTrue((Boolean) longLatchCls.getMethod("countDown", long.class).invoke(longLatch, 1L));
                longLatchCls.getMethod("await").invoke(longLatch);
                drvCls.getMethod("readLongData").invoke(drv);
                RewindHooks.threadJoin(t1Long, "V06.java", 4);

                // Real release returning TRUE MUST still establish HB (no race on realData)
                Object realLatch = intLatchCls.getConstructor(int.class).newInstance(1);
                RewindThread tReal = spawn(() -> {
                    drvCls.getMethod("writeRealData", int.class).invoke(drv, 33);
                    assertTrue((Boolean) intLatchCls.getMethod("countDown", int.class).invoke(realLatch, 1));
                });
                intLatchCls.getMethod("await").invoke(realLatch);
                assertEquals(33, (Integer) drvCls.getMethod("readRealData").invoke(drv));
                RewindHooks.threadJoin(tReal, "V06.java", 5);
            });
            assertEquals("pass", res.status, () -> describe(res));
            List<CanonicalEvent> events = readEvents(runDir);
            assertTrue(hasDataRaceOn(events, "SharedLatchDriver#intData"),
                    "No-op AQS int releaseShared returning false must not suppress race");
            assertTrue(hasDataRaceOn(events, "SharedLatchDriver#longData"),
                    "No-op AQS long releaseShared returning false must not suppress race");
            assertFalse(hasDataRaceOn(events, "SharedLatchDriver#realData"),
                    "Real AQS releaseShared returning true must preserve happens-before");
        } finally {
            RewindHooks.STALE_READS_ACTIVE = false;
        }
    }

    // -------------------------------------------------------------------------
    // 7. V-JVM-07: Nonblocking SocketChannel writes stay open on interrupt
    // -------------------------------------------------------------------------

    @Test
    void nonblockingSocketChannelWriteDoesNotCloseChannelOnInterrupt(@TempDir Path dir) throws Throwable {
        try (ServerSocketChannel ssc = RewindHooks.serverSocketChannelBind(
                ServerSocketChannel.open(), new InetSocketAddress(InetAddress.getLoopbackAddress(), 0), "V07.java", 1);
             SocketChannel client = SocketChannel.open()) {
            InetSocketAddress addr = (InetSocketAddress) ssc.getLocalAddress();
            RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("v07"), 11L), sched -> {
                AtomicReference<SocketChannel> serverRef = new AtomicReference<>();
                RewindThread acceptor = spawn(() -> serverRef.set(
                        RewindHooks.serverSocketChannelAccept(ssc, "V07.java", 2)));
                RewindHooks.socketChannelConnect(client, addr, "V07.java", 3);
                RewindHooks.threadJoin(acceptor, "V07.java", 4);
                SocketChannel server = serverRef.get();
                assertNotNull(server);

                client.configureBlocking(false);

                // (a) Single-buffer nonblocking write while interrupted -> succeeds, channel stays open, flag preserved
                RewindHooks.threadInterrupt(Thread.currentThread());
                ByteBuffer single = ByteBuffer.wrap("hello".getBytes(StandardCharsets.UTF_8));
                int written = RewindHooks.socketChannelWrite(client, single, "V07.java", 5);
                assertEquals(5, written);
                assertTrue(client.isOpen(), "Nonblocking SocketChannel must stay open on interrupted write");
                assertTrue(Thread.interrupted(), "Interrupt status must remain set after nonblocking write");

                // (b) Gathering nonblocking write while interrupted -> succeeds, channel stays open, flag preserved
                RewindHooks.threadInterrupt(Thread.currentThread());
                ByteBuffer[] vec = new ByteBuffer[]{
                        ByteBuffer.wrap("-world".getBytes(StandardCharsets.UTF_8)),
                        ByteBuffer.wrap("!".getBytes(StandardCharsets.UTF_8))
                };
                long gWritten = RewindHooks.socketChannelWrite(client, vec, 0, 2, "V07.java", 6);
                assertEquals(7L, gWritten);
                assertTrue(client.isOpen(), "Nonblocking SocketChannel must stay open on interrupted gathering write");
                assertTrue(Thread.interrupted(), "Interrupt status must remain set after gathering nonblocking write");

                // Verify peer reads full payload cleanly over the still-live connection
                ByteBuffer readBuf = ByteBuffer.allocate(32);
                while (readBuf.position() < 12) {
                    int r = RewindHooks.socketChannelRead(server, readBuf, "V07.java", 7);
                    if (r < 0) break;
                }
                readBuf.flip();
                assertEquals("hello-world!", StandardCharsets.UTF_8.decode(readBuf).toString());

                // (c) Concurrent writer contention on nonblocking channel while second thread is interrupted
                RewindThread writer2 = spawn(() -> {
                    RewindHooks.threadInterrupt(Thread.currentThread());
                    int n2 = RewindHooks.socketChannelWrite(
                            client, ByteBuffer.wrap("ok".getBytes(StandardCharsets.UTF_8)), "V07.java", 8);
                    assertEquals(2, n2);
                    assertTrue(client.isOpen());
                    assertTrue(Thread.interrupted());
                });
                int n1 = RewindHooks.socketChannelWrite(
                        client, ByteBuffer.wrap("go".getBytes(StandardCharsets.UTF_8)), "V07.java", 9);
                assertEquals(2, n1);
                assertTrue(client.isOpen());
                RewindHooks.threadJoin(writer2, "V07.java", 10);

                // (d) Blocking SocketChannel MUST still close with ClosedByInterruptException on interrupt (JDK contract)
                client.configureBlocking(true);
                RewindHooks.threadInterrupt(Thread.currentThread());
                assertThrows(ClosedByInterruptException.class,
                        () -> RewindHooks.socketChannelWrite(
                                client, ByteBuffer.wrap("x".getBytes(StandardCharsets.UTF_8)), "V07.java", 11));
                assertFalse(client.isOpen(), "Blocking SocketChannel must close on ClosedByInterruptException");
                assertTrue(Thread.interrupted());

                RewindHooks.channelClose(server);
            });
            assertEquals("pass", res.status, () -> describe(res));
        }
    }
}
