package dev.rewind;

import dev.rewind.agent.BytecodeCache;
import dev.rewind.agent.ClassSummaryIndex;
import dev.rewind.agent.RewindClassTransformer;
import dev.rewind.rt.EventLog;
import dev.rewind.rt.EventLog.CanonicalEvent;
import dev.rewind.rt.EventLog.EventKind;
import dev.rewind.rt.RewindCompletableFuture;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindInstrumentationCoverage;
import dev.rewind.rt.RewindLinkedTransferQueue;
import dev.rewind.rt.RewindReentrantLock;
import dev.rewind.rt.RewindReentrantReadWriteLock;
import dev.rewind.rt.RewindScheduler;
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
import java.util.Arrays;
import java.util.Collections;
import java.util.Date;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicLong;
import java.util.concurrent.atomic.AtomicReference;
import java.util.concurrent.locks.Condition;
import java.util.concurrent.locks.Lock;

import static org.junit.jupiter.api.Assertions.*;

@Timeout(90)
public class WaveWJvmFixesTest {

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
        return spawn("wave-w-worker", body);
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
                WaveWJvmFixesTest.class.getClassLoader(), rawMap, transMap);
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

    private static void assertZeroUnmanagedEvents(Path runDir) throws IOException {
        for (CanonicalEvent ev : readEvents(runDir)) {
            assertNotEquals(EventKind.UNMANAGED, ev.kind, "Unexpected UNMANAGED event: " + ev.op + " " + ev.detail);
        }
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

    private static byte[] patternBytes(int len) {
        byte[] b = new byte[len];
        for (int i = 0; i < len; i++) {
            b[i] = (byte) ((i * 31 + 7) & 0xFF);
        }
        return b;
    }

    // -------------------------------------------------------------------------
    // 1. W-JVM-01: Blocking SocketChannel writes must not freeze the scheduler
    // -------------------------------------------------------------------------

    @Test
    void blockingChannelWritesYieldTurnWhenSendBufferFills(@TempDir Path dir) throws Throwable {
        // (a) Flow-controlled tracked connection with small SO_SNDBUF / SO_RCVBUF and writes <= 64 KiB
        // plus total > kernel buffer: writer must yield so peer reader can drain without freezing.
        final int totalBytes = 512 * 1024;
        final byte[] payload = patternBytes(totalBytes);
        for (long seed = 1L; seed <= 4L; seed++) {
            final long runSeed = seed;
            List<Closeable> cleanup = Collections.synchronizedList(new ArrayList<>());
            try {
                Path runDir = dir.resolve("w01-fc-" + seed);
                RewindScheduler.SessionResult res = runSession(baseConfig(runDir, seed), sched -> {
                    ServerSocketChannel ssc = ServerSocketChannel.open();
                    cleanup.add(ssc);
                    RewindHooks.serverSocketChannelBind(
                            ssc, new InetSocketAddress(InetAddress.getLoopbackAddress(), 0), "W01.java", 1);
                    InetSocketAddress addr = (InetSocketAddress) ssc.getLocalAddress();

                    byte[] received = new byte[totalBytes];
                    RewindThread reader = spawn("w01-reader", () -> {
                        SocketChannel accepted = RewindHooks.serverSocketChannelAccept(ssc, "W01.java", 2);
                        cleanup.add(accepted);
                        accepted.setOption(StandardSocketOptions.SO_RCVBUF, 4096);
                        ByteBuffer dst = ByteBuffer.wrap(received);
                        while (dst.hasRemaining()) {
                            int r = RewindHooks.socketChannelRead(accepted, dst, "W01.java", 3);
                            if (r < 0) {
                                break;
                            }
                            if (r == 0) {
                                RewindHooks.threadYield("W01.java", 4);
                            }
                        }
                    });

                    SocketChannel client = SocketChannel.open();
                    cleanup.add(client);
                    client.setOption(StandardSocketOptions.SO_SNDBUF, 4096);
                    RewindHooks.socketChannelConnect(client, addr, "W01.java", 5);

                    // Send in 48 KiB chunks (each <= 64 KiB WINDOW, but larger than kernel send+recv buffer!)
                    for (int off = 0; off < totalBytes; off += 49_152) {
                        int len = Math.min(49_152, totalBytes - off);
                        ByteBuffer src = ByteBuffer.wrap(payload, off, len);
                        while (src.hasRemaining()) {
                            RewindHooks.socketChannelWrite(client, src, "W01.java", 6);
                        }
                    }
                    RewindHooks.channelClose(client);
                    RewindHooks.threadJoin(reader, "W01.java", 7);
                    assertArrayEquals(payload, received);
                });
                assertEquals("pass", res.status, () -> "seed " + runSeed + ": " + describe(res));
                assertZeroUnmanagedEvents(runDir);
            } finally {
                for (int i = cleanup.size() - 1; i >= 0; i--) {
                    closeQuietly(cleanup.get(i));
                }
            }
        }

        // (b) Untracked / lazy listener (bind without RewindHooks so !writerFlowControlled initially)
        // writing chunks <= 64 KiB until kernel buffer fills: must still yield & never freeze.
        {
            List<Closeable> cleanup = Collections.synchronizedList(new ArrayList<>());
            try {
                Path runDir = dir.resolve("w01-untracked");
                RewindScheduler.SessionResult res = runSession(baseConfig(runDir, 7L), sched -> {
                    ServerSocketChannel ssc = ServerSocketChannel.open();
                    cleanup.add(ssc);
                    // Bind directly without RewindHooks.serverSocketChannelBind -> lazy / !writerFlowControlled
                    ssc.bind(new InetSocketAddress(InetAddress.getLoopbackAddress(), 0));
                    InetSocketAddress addr = (InetSocketAddress) ssc.getLocalAddress();

                    byte[] received = new byte[totalBytes];
                    AtomicBoolean startReading = new AtomicBoolean(false);
                    RewindThread reader = spawn("w01-lazy-reader", () -> {
                        SocketChannel accepted = RewindHooks.serverSocketChannelAccept(ssc, "W01Lazy.java", 1);
                        cleanup.add(accepted);
                        accepted.setOption(StandardSocketOptions.SO_RCVBUF, 4096);
                        while (!startReading.get()) {
                            RewindHooks.threadYield("W01Lazy.java", 2);
                        }
                        ByteBuffer dst = ByteBuffer.wrap(received);
                        while (dst.hasRemaining()) {
                            int r = RewindHooks.socketChannelRead(accepted, dst, "W01Lazy.java", 3);
                            if (r < 0) break;
                        }
                    });

                    SocketChannel client = SocketChannel.open();
                    cleanup.add(client);
                    client.setOption(StandardSocketOptions.SO_SNDBUF, 4096);
                    RewindHooks.socketChannelConnect(client, addr, "W01Lazy.java", 4);
                    startReading.set(true);

                    for (int off = 0; off < totalBytes; off += 32_768) {
                        int len = Math.min(32_768, totalBytes - off);
                        ByteBuffer src = ByteBuffer.wrap(payload, off, len);
                        while (src.hasRemaining()) {
                            RewindHooks.socketChannelWrite(client, src, "W01Lazy.java", 5);
                        }
                    }
                    RewindHooks.channelClose(client);
                    RewindHooks.threadJoin(reader, "W01Lazy.java", 6);
                    assertArrayEquals(payload, received);
                });
                assertEquals("pass", res.status, () -> describe(res));
            } finally {
                for (int i = cleanup.size() - 1; i >= 0; i--) {
                    closeQuietly(cleanup.get(i));
                }
            }
        }

        // (c) Mutual full-buffer write deadlock (neither peer reads) must be detected promptly as deadlock.
        {
            List<Closeable> cleanup = Collections.synchronizedList(new ArrayList<>());
            AtomicReference<RewindThread> peerRef = new AtomicReference<>();
            long startNs = System.nanoTime();
            RewindScheduler.SessionResult res;
            try {
                res = runSession(baseConfig(dir.resolve("w01-deadlock"), 1L), sched -> {
                    ServerSocketChannel ssc = ServerSocketChannel.open();
                    cleanup.add(ssc);
                    RewindHooks.serverSocketChannelBind(
                            ssc, new InetSocketAddress(InetAddress.getLoopbackAddress(), 0), "W01Dl.java", 1);
                    InetSocketAddress addr = (InetSocketAddress) ssc.getLocalAddress();

                    RewindThread server = spawn("w01-dl-srv", () -> {
                        SocketChannel accepted = RewindHooks.serverSocketChannelAccept(ssc, "W01Dl.java", 2);
                        cleanup.add(accepted);
                        accepted.setOption(StandardSocketOptions.SO_SNDBUF, 4096);
                        accepted.setOption(StandardSocketOptions.SO_RCVBUF, 4096);
                        ByteBuffer big = ByteBuffer.allocate(512 * 1024);
                        RewindHooks.socketChannelWrite(accepted, big, "W01Dl.java", 3);
                    });
                    peerRef.set(server);

                    SocketChannel client = SocketChannel.open();
                    cleanup.add(client);
                    client.setOption(StandardSocketOptions.SO_SNDBUF, 4096);
                    client.setOption(StandardSocketOptions.SO_RCVBUF, 4096);
                    RewindHooks.socketChannelConnect(client, addr, "W01Dl.java", 4);
                    ByteBuffer big = ByteBuffer.allocate(512 * 1024);
                    RewindHooks.socketChannelWrite(client, big, "W01Dl.java", 5);
                });
            } finally {
                RewindThread peer = peerRef.get();
                if (peer != null) {
                    peer.join(5_000L);
                }
                for (int i = cleanup.size() - 1; i >= 0; i--) {
                    closeQuietly(cleanup.get(i));
                }
            }
            long elapsedMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - startNs);
            assertEquals("deadlock", res.status, () -> describe(res));
            assertTrue(elapsedMs < 5_000L, "Mutual full-buffer write deadlock took too long: " + elapsedMs + "ms");
        }
    }

    // -------------------------------------------------------------------------
    // 2. W-JVM-02: Condition.await() on pre-session real ReentrantLock hands off to virtual wait
    // -------------------------------------------------------------------------

    @Test
    void conditionAwaitOnPreSessionRealLockHandsOffToVirtualWait(@TempDir Path dir) throws Throwable {
        // (a) Untimed await() & signal() across pre-session real lock -> active managed session
        RewindReentrantLock lockA = new RewindReentrantLock();
        Condition condA = lockA.newCondition();
        lockA.lock(); // acquired BEFORE session starts (real AQS hold)
        AtomicInteger shared = new AtomicInteger(0);
        AtomicBoolean ready = new AtomicBoolean(false);
        AtomicBoolean timedOutFlag = new AtomicBoolean(true);
        AtomicLong nanosLeft = new AtomicLong(1L);
        AtomicBoolean untilRes = new AtomicBoolean(true);
        AtomicBoolean interruptThrew = new AtomicBoolean(false);

        RewindScheduler.SessionResult resA = runSession(baseConfig(dir.resolve("w02-a"), 1L), sched -> {
            assertTrue(lockA.isHeldByCurrentThread());
            assertEquals(1, lockA.getHoldCount());

            // Timed variants while still holding real lock from pre-session must NOT block real threads
            timedOutFlag.set(condA.await(5L, TimeUnit.MILLISECONDS));
            assertTrue(lockA.isHeldByCurrentThread());
            assertEquals(1, lockA.getHoldCount());

            nanosLeft.set(condA.awaitNanos(2_000_000L));
            assertTrue(lockA.isHeldByCurrentThread());

            untilRes.set(condA.awaitUntil(new Date(RewindHooks.currentTimeMillis() + 5L)));
            assertTrue(lockA.isHeldByCurrentThread());

            // Reentrant lock before signaler starts: holdCount becomes 2, preserved across await()
            lockA.lock();
            assertEquals(2, lockA.getHoldCount());

            RewindThread signaler = spawn("w02-signaler", () -> {
                lockA.lock();
                try {
                    shared.set(777);
                    ready.set(true);
                    condA.signalAll();
                } finally {
                    lockA.unlock();
                }
            });

            while (!ready.get()) {
                condA.await();
            }
            assertEquals(777, shared.get());
            assertTrue(lockA.isHeldByCurrentThread());
            assertEquals(2, lockA.getHoldCount());

            // Interrupt before await keeps hold and throws InterruptedException
            RewindHooks.threadInterrupt(Thread.currentThread());
            try {
                condA.await();
            } catch (InterruptedException expected) {
                interruptThrew.set(true);
            }
            assertTrue(interruptThrew.get());
            assertTrue(lockA.isHeldByCurrentThread());
            assertEquals(2, lockA.getHoldCount());

            lockA.unlock();
            lockA.unlock();
            assertFalse(lockA.isHeldByCurrentThread());
            RewindHooks.threadJoin(signaler, "W02.java", 1);
        });
        assertEquals("pass", resA.status, () -> describe(resA));
        assertFalse(timedOutFlag.get());
        assertTrue(nanosLeft.get() <= 0L);
        assertFalse(untilRes.get());
        assertFalse(lockA.isLocked());

        // (b) awaitUninterruptibly() on pre-session real lock + unlock AFTER endSession()
        RewindReentrantLock lockB = new RewindReentrantLock();
        Condition condB = lockB.newCondition();
        lockB.lock();
        AtomicBoolean bSignaled = new AtomicBoolean(false);
        RewindScheduler.SessionResult resB = runSession(baseConfig(dir.resolve("w02-b"), 2L), sched -> {
            RewindThread signaler = spawn("w02-unint-sig", () -> {
                lockB.lock();
                try {
                    bSignaled.set(true);
                    condB.signal();
                } finally {
                    lockB.unlock();
                }
            });
            while (!bSignaled.get()) {
                condB.awaitUninterruptibly();
            }
            RewindHooks.threadJoin(signaler, "W02B.java", 1);
            // Leave lockB held across endSession() to verify detached cleanup works cleanly
            assertTrue(lockB.isHeldByCurrentThread());
        });
        assertEquals("pass", resB.status, () -> describe(resB));
        assertTrue(lockB.isHeldByCurrentThread());
        lockB.unlock();
        assertFalse(lockB.isLocked());

        // (c) signal()/signalAll() called while holding pre-session real lock does not fail
        RewindReentrantLock lockC = new RewindReentrantLock();
        Condition condC = lockC.newCondition();
        lockC.lock();
        RewindScheduler.SessionResult resC = runSession(baseConfig(dir.resolve("w02-c"), 3L), sched -> {
            condC.signal();
            condC.signalAll();
            lockC.unlock();
        });
        assertEquals("pass", resC.status, () -> describe(resC));
        assertFalse(lockC.isLocked());
    }

    // -------------------------------------------------------------------------
    // 3. W-JVM-03: Cross-thread StampedLock unlock removes held resource from original acquirer
    // -------------------------------------------------------------------------

    @Test
    void crossThreadStampedUnlockClearsOriginalAcquirerHeldResource(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-w03");
        String src = ""
                + "package wavew.w03;\n"
                + "public class RaceBox {\n"
                + "    public int fieldA = 0;\n"
                + "    public int fieldB = 0;\n"
                + "    public int fieldC = 0;\n"
                + "    public int safeField = 0;\n"
                + "    public void writeA(int v) { fieldA = v; }\n"
                + "    public void writeB(int v) { fieldB = v; }\n"
                + "    public void writeC(int v) { fieldC = v; }\n"
                + "    public void writeSafe(int v) { safeField = v; }\n"
                + "    public int readSafe() { return safeField; }\n"
                + "}\n";
        compileSources(classesDir, Map.of("wavew/w03/RaceBox.java", src));
        ClassLoader loader = loadTransformedClasses(
                classesDir, new String[]{"wavew/w03/RaceBox"}, "full", false, true);
        Class<?> boxCls = Class.forName("wavew.w03.RaceBox", true, loader);

        Path runDir = dir.resolve("w03");
        RewindScheduler.SessionConfig cfg = baseConfig(runDir, 1L);
        cfg.detectRaces = true;
        cfg.staleReads = true;
        RewindHooks.STALE_READS_ACTIVE = true;
        try {
            Object box = boxCls.getConstructor().newInstance();
            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                // Case A: T1 acquires writeLock(), T2 calls unlockWrite(stamp), then T1 races with T3 (holding slA)
                RewindStampedLock slA = new RewindStampedLock();
                AtomicLong handedStampA = new AtomicLong(0L);
                AtomicBoolean t2DoneA = new AtomicBoolean(false);
                AtomicBoolean t1CanWriteA = new AtomicBoolean(false);

                RewindThread t1A = spawn("w03-t1a", () -> {
                    long stamp = slA.writeLock();
                    handedStampA.set(stamp);
                    while (!t2DoneA.get()) {
                        RewindHooks.threadYield("W03.java", 1);
                    }
                    while (!t1CanWriteA.get()) {
                        RewindHooks.threadYield("W03.java", 2);
                    }
                    // Unprotected write by T1 after T2 unlocked T1's stamp!
                    boxCls.getMethod("writeA", int.class).invoke(box, 11);
                });
                RewindThread t2A = spawn("w03-t2a", () -> {
                    while (handedStampA.get() == 0L) {
                        RewindHooks.threadYield("W03.java", 3);
                    }
                    slA.unlockWrite(handedStampA.get());
                    t2DoneA.set(true);
                });
                RewindHooks.threadJoin(t2A, "W03.java", 4);
                RewindThread t3A = spawn("w03-t3a", () -> {
                    long s3 = slA.writeLock();
                    try {
                        t1CanWriteA.set(true);
                        boxCls.getMethod("writeA", int.class).invoke(box, 22);
                    } finally {
                        slA.unlockWrite(s3);
                    }
                });
                RewindHooks.threadJoin(t1A, "W03.java", 5);
                RewindHooks.threadJoin(t3A, "W03.java", 6);

                // Case B: T1 acquires writeLock(), T2 calls tryUnlockWrite(), then T1 races with T3 (holding slB)
                RewindStampedLock slB = new RewindStampedLock();
                AtomicBoolean t1LockedB = new AtomicBoolean(false);
                AtomicBoolean t2DoneB = new AtomicBoolean(false);
                AtomicBoolean t1CanWriteB = new AtomicBoolean(false);
                RewindThread t1B = spawn("w03-t1b", () -> {
                    slB.writeLock();
                    t1LockedB.set(true);
                    while (!t2DoneB.get()) {
                        RewindHooks.threadYield("W03.java", 7);
                    }
                    while (!t1CanWriteB.get()) {
                        RewindHooks.threadYield("W03.java", 8);
                    }
                    boxCls.getMethod("writeB", int.class).invoke(box, 33);
                });
                RewindThread t2B = spawn("w03-t2b", () -> {
                    while (!t1LockedB.get()) {
                        RewindHooks.threadYield("W03.java", 9);
                    }
                    assertTrue(slB.tryUnlockWrite());
                    t2DoneB.set(true);
                });
                RewindHooks.threadJoin(t2B, "W03.java", 10);
                RewindThread t3B = spawn("w03-t3b", () -> {
                    long s3 = slB.writeLock();
                    try {
                        t1CanWriteB.set(true);
                        boxCls.getMethod("writeB", int.class).invoke(box, 44);
                    } finally {
                        slB.unlockWrite(s3);
                    }
                });
                RewindHooks.threadJoin(t1B, "W03.java", 11);
                RewindHooks.threadJoin(t3B, "W03.java", 12);

                // Case C: T1 acquires writeLock(), T2 calls tryConvertToOptimisticRead(stamp), then T1 races with T3
                RewindStampedLock slC = new RewindStampedLock();
                AtomicLong handedStampC = new AtomicLong(0L);
                AtomicBoolean t2DoneC = new AtomicBoolean(false);
                AtomicBoolean t1CanWriteC = new AtomicBoolean(false);
                RewindThread t1C = spawn("w03-t1c", () -> {
                    long stamp = slC.writeLock();
                    handedStampC.set(stamp);
                    while (!t2DoneC.get()) {
                        RewindHooks.threadYield("W03.java", 13);
                    }
                    while (!t1CanWriteC.get()) {
                        RewindHooks.threadYield("W03.java", 14);
                    }
                    boxCls.getMethod("writeC", int.class).invoke(box, 55);
                });
                RewindThread t2C = spawn("w03-t2c", () -> {
                    while (handedStampC.get() == 0L) {
                        RewindHooks.threadYield("W03.java", 15);
                    }
                    assertTrue(slC.tryConvertToOptimisticRead(handedStampC.get()) != 0L);
                    t2DoneC.set(true);
                });
                RewindHooks.threadJoin(t2C, "W03.java", 16);
                RewindThread t3C = spawn("w03-t3c", () -> {
                    long s3 = slC.writeLock();
                    try {
                        t1CanWriteC.set(true);
                        boxCls.getMethod("writeC", int.class).invoke(box, 66);
                    } finally {
                        slC.unlockWrite(s3);
                    }
                });
                RewindHooks.threadJoin(t1C, "W03.java", 17);
                RewindHooks.threadJoin(t3C, "W03.java", 18);

                // Positive check: properly synchronized cross-thread unlock still establishes HB
                RewindStampedLock slSafe = new RewindStampedLock();
                AtomicLong handedSafe = new AtomicLong(0L);
                AtomicBoolean safeUnlocked = new AtomicBoolean(false);
                RewindThread t1S = spawn("w03-t1s", () -> {
                    long stamp = slSafe.writeLock();
                    boxCls.getMethod("writeSafe", int.class).invoke(box, 99);
                    handedSafe.set(stamp);
                });
                while (handedSafe.get() == 0L) {
                    RewindHooks.threadYield("W03.java", 19);
                }
                RewindHooks.threadJoin(t1S, "W03.java", 20);
                slSafe.unlockWrite(handedSafe.get());
                safeUnlocked.set(true);
                assertTrue(safeUnlocked.get());
                long sRead = slSafe.writeLock();
                assertEquals(99, (Integer) boxCls.getMethod("readSafe").invoke(box));
                slSafe.unlockWrite(sRead);
            });
            assertEquals("pass", res.status, () -> describe(res));
            List<CanonicalEvent> events = readEvents(runDir);
            assertTrue(hasDataRaceOn(events, "RaceBox#fieldA"),
                    "Cross-thread unlockWrite must clear original acquirer's held resource");
            assertTrue(hasDataRaceOn(events, "RaceBox#fieldB"),
                    "Cross-thread tryUnlockWrite must clear original acquirer's held resource");
            assertTrue(hasDataRaceOn(events, "RaceBox#fieldC"),
                    "Cross-thread tryConvertToOptimisticRead must clear original acquirer's held resource");
            assertFalse(hasDataRaceOn(events, "RaceBox#safeField"));
        } finally {
            RewindHooks.STALE_READS_ACTIVE = false;
        }
    }

    // -------------------------------------------------------------------------
    // 4. W-JVM-04: RewindLinkedTransferQueue scopes HB clocks by session
    // -------------------------------------------------------------------------

    @Test
    void linkedTransferQueueClocksDoNotLeakAcrossSessions(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-w04");
        String src = ""
                + "package wavew.w04;\n"
                + "public class LtqBox {\n"
                + "    public int leakedVal = 0;\n"
                + "    public int validVal = 0;\n"
                + "    public void writeLeaked(int v) { leakedVal = v; }\n"
                + "    public int readLeaked() { return leakedVal; }\n"
                + "    public void writeValid(int v) { validVal = v; }\n"
                + "    public int readValid() { return validVal; }\n"
                + "}\n";
        compileSources(classesDir, Map.of("wavew/w04/LtqBox.java", src));
        ClassLoader loader = loadTransformedClasses(
                classesDir, new String[]{"wavew/w04/LtqBox"}, "full", false, true);
        Class<?> boxCls = Class.forName("wavew.w04.LtqBox", true, loader);

        RewindLinkedTransferQueue<String> reusedQ = new RewindLinkedTransferQueue<>();

        // Session A: T1 advances clock well past Session B's initial steps and leaves an Entry in reusedQ
        RewindScheduler.SessionConfig cfgA = baseConfig(dir.resolve("w04-a"), 1L);
        cfgA.detectRaces = true;
        RewindScheduler.SessionResult resA = runSession(cfgA, sched -> {
            RewindThread t1 = spawn("w04-a-t1", () -> {
                for (int i = 0; i < 6; i++) {
                    reusedQ.put("warm-" + i);
                    reusedQ.take();
                }
                reusedQ.offer("leftover-from-A");
            });
            RewindHooks.threadJoin(t1, "W04A.java", 1);
        });
        assertEquals("pass", resA.status, () -> describe(resA));

        // Session B: T1 writes leakedVal without synchronizing; T2 polls Session A's leftover item and reads.
        // Session A's Entry.hb MUST NOT suppress the data race in Session B!
        Path runDirB = dir.resolve("w04-b");
        RewindScheduler.SessionConfig cfgB = baseConfig(runDirB, 2L);
        cfgB.detectRaces = true;
        cfgB.staleReads = true;
        RewindHooks.STALE_READS_ACTIVE = true;
        try {
            Object box = boxCls.getConstructor().newInstance();
            RewindScheduler.SessionResult resB = runSession(cfgB, sched -> {
                AtomicBoolean wrote = new AtomicBoolean(false);
                RewindThread t1 = spawn("w04-b-t1", () -> {
                    boxCls.getMethod("writeLeaked", int.class).invoke(box, 123);
                    wrote.set(true);
                });
                while (!wrote.get()) {
                    RewindHooks.threadYield("W04B.java", 1);
                }
                RewindThread t2 = spawn("w04-b-t2", () -> {
                    assertEquals("leftover-from-A", reusedQ.poll());
                    boxCls.getMethod("readLeaked").invoke(box);
                });
                RewindHooks.threadJoin(t1, "W04B.java", 2);
                RewindHooks.threadJoin(t2, "W04B.java", 3);
            });
            assertEquals("pass", resB.status, () -> describe(resB));
            List<CanonicalEvent> eventsB = readEvents(runDirB);
            assertTrue(hasDataRaceOn(eventsB, "LtqBox#leakedVal"),
                    "Reused LinkedTransferQueue must not leak Session A HB clock into Session B");

            // Session C: positive check within the same session (offer/take and transfer/take preserve HB)
            Path runDirC = dir.resolve("w04-c");
            RewindScheduler.SessionConfig cfgC = baseConfig(runDirC, 3L);
            cfgC.detectRaces = true;
            cfgC.staleReads = true;
            Object boxC = boxCls.getConstructor().newInstance();
            RewindScheduler.SessionResult resC = runSession(cfgC, sched -> {
                RewindThread producer = spawn("w04-c-prod", () -> {
                    boxCls.getMethod("writeValid", int.class).invoke(boxC, 456);
                    reusedQ.transfer("handoff-in-C");
                });
                assertEquals("handoff-in-C", reusedQ.take());
                assertEquals(456, (Integer) boxCls.getMethod("readValid").invoke(boxC));
                RewindHooks.threadJoin(producer, "W04C.java", 1);
            });
            assertEquals("pass", resC.status, () -> describe(resC));
            assertFalse(hasDataRaceOn(readEvents(runDirC), "LtqBox#validVal"));
        } finally {
            RewindHooks.STALE_READS_ACTIVE = false;
        }
    }

    // -------------------------------------------------------------------------
    // 5. W-JVM-05: RewindCompletableFuture callback regHb scoped by session
    // -------------------------------------------------------------------------

    @Test
    void completableFutureCallbackClocksDoNotLeakAcrossSessions(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-w05");
        String src = ""
                + "package wavew.w05;\n"
                + "public class CfBox {\n"
                + "    public int leakedField = 0;\n"
                + "    public int bothField = 0;\n"
                + "    public int validField = 0;\n"
                + "    public void writeLeaked(int v) { leakedField = v; }\n"
                + "    public int readLeaked() { return leakedField; }\n"
                + "    public void writeBoth(int v) { bothField = v; }\n"
                + "    public int readBoth() { return bothField; }\n"
                + "    public void writeValid(int v) { validField = v; }\n"
                + "    public int readValid() { return validField; }\n"
                + "}\n";
        compileSources(classesDir, Map.of("wavew/w05/CfBox.java", src));
        ClassLoader loader = loadTransformedClasses(
                classesDir, new String[]{"wavew/w05/CfBox"}, "full", false, true);
        Class<?> boxCls = Class.forName("wavew.w05.CfBox", true, loader);

        Object box = boxCls.getConstructor().newInstance();
        RewindCompletableFuture<String> pendingCf = new RewindCompletableFuture<>();
        RewindCompletableFuture<String> cfA = new RewindCompletableFuture<>();
        RewindCompletableFuture<String> cfB = new RewindCompletableFuture<>();
        AtomicInteger callbackReads = new AtomicInteger(0);

        // Session A: T1 (tid=1) bumps its clock high via RewindCompletableFuture, syncs with T2 (tid=2),
        // then T2 registers pending callbacks whose regHb / hbA capture T1's Session A clock.
        RewindScheduler.SessionConfig cfgA = baseConfig(dir.resolve("w05-a"), 1L);
        cfgA.detectRaces = true;
        RewindScheduler.SessionResult resA = runSession(cfgA, sched -> {
            RewindCompletableFuture<String> syncCf = new RewindCompletableFuture<>();
            RewindThread t1 = spawn("w05-a-t1", () -> {
                for (int i = 0; i < 8; i++) {
                    RewindCompletableFuture<Integer> tmp = new RewindCompletableFuture<>();
                    tmp.complete(i);
                    tmp.join();
                }
                syncCf.complete("sync");
            });
            RewindThread t2 = spawn("w05-a-t2", () -> {
                syncCf.join();
                pendingCf.thenAccept(v -> {
                    try {
                        callbackReads.set((Integer) boxCls.getMethod("readLeaked").invoke(box));
                    } catch (Exception e) {
                        throw new RuntimeException(e);
                    }
                });
                cfA.complete("a");
                cfA.thenAcceptBoth(cfB, (a, b) -> {
                    try {
                        boxCls.getMethod("readBoth").invoke(box);
                    } catch (Exception e) {
                        throw new RuntimeException(e);
                    }
                });
            });
            RewindHooks.threadJoin(t1, "W05A.java", 1);
            RewindHooks.threadJoin(t2, "W05A.java", 2);
        });
        assertEquals("pass", resA.status, () -> describe(resA));

        // Session B: T1 (tid=1) writes without HB to T2 (tid=2); T2 completes pendingCf & cfB,
        // running callbacks registered in Session A. Session A's regHb / hbA MUST NOT suppress the race!
        Path runDirB = dir.resolve("w05-b");
        RewindScheduler.SessionConfig cfgB = baseConfig(runDirB, 2L);
        cfgB.detectRaces = true;
        cfgB.staleReads = true;
        RewindHooks.STALE_READS_ACTIVE = true;
        try {
            RewindScheduler.SessionResult resB = runSession(cfgB, sched -> {
                AtomicBoolean t1Done = new AtomicBoolean(false);
                RewindThread t1 = spawn("w05-b-t1", () -> {
                    boxCls.getMethod("writeLeaked", int.class).invoke(box, 11);
                    boxCls.getMethod("writeBoth", int.class).invoke(box, 22);
                    t1Done.set(true);
                });
                while (!t1Done.get()) {
                    RewindHooks.threadYield("W05B.java", 1);
                }
                RewindThread t2 = spawn("w05-b-t2", () -> {
                    pendingCf.complete("done");
                    cfB.complete("b");
                });
                RewindHooks.threadJoin(t1, "W05B.java", 2);
                RewindHooks.threadJoin(t2, "W05B.java", 3);
            });
            assertEquals("pass", resB.status, () -> describe(resB));
            List<CanonicalEvent> eventsB = readEvents(runDirB);
            assertTrue(hasDataRaceOn(eventsB, "CfBox#leakedField"),
                    "Pending CompletableFuture CallbackEntry.regHb must not leak across sessions");
            assertTrue(hasDataRaceOn(eventsB, "CfBox#bothField"),
                    "Pending CompletableFuture thenAcceptBoth input clock must not leak across sessions");

            // Session C: positive check within the same session preserves registration -> callback HB
            Path runDirC = dir.resolve("w05-c");
            RewindScheduler.SessionConfig cfgC = baseConfig(runDirC, 3L);
            cfgC.detectRaces = true;
            cfgC.staleReads = true;
            RewindScheduler.SessionResult resC = runSession(cfgC, sched -> {
                RewindCompletableFuture<String> cfC = new RewindCompletableFuture<>();
                RewindThread completer = spawn("w05-c-comp", () -> cfC.complete("ok"));
                boxCls.getMethod("writeValid", int.class).invoke(box, 88);
                CompletableFuture<Integer> dep = cfC.thenApply(s -> {
                    try {
                        return (Integer) boxCls.getMethod("readValid").invoke(box);
                    } catch (Exception e) {
                        throw new RuntimeException(e);
                    }
                });
                assertEquals(88, dep.get());
                RewindHooks.threadJoin(completer, "W05C.java", 1);
            });
            assertEquals("pass", resC.status, () -> describe(resC));
            assertFalse(hasDataRaceOn(readEvents(runDirC), "CfBox#validField"));
        } finally {
            RewindHooks.STALE_READS_ACTIVE = false;
        }
    }

    // -------------------------------------------------------------------------
    // 6. W-JVM-06: Real-to-virtual lock handoff preserves happens-before
    // -------------------------------------------------------------------------

    @Test
    void realToVirtualLockHandoffPreservesHappensBefore(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-w06");
        String src = ""
                + "package wavew.w06;\n"
                + "public class LockBox {\n"
                + "    public int contendedData = 0;\n"
                + "    public int uncontendedData = 0;\n"
                + "    public void writeContended(int v) { contendedData = v; }\n"
                + "    public int readContended() { return contendedData; }\n"
                + "    public void writeUncontended(int v) { uncontendedData = v; }\n"
                + "    public int readUncontended() { return uncontendedData; }\n"
                + "}\n";
        compileSources(classesDir, Map.of("wavew/w06/LockBox.java", src));
        ClassLoader loader = loadTransformedClasses(
                classesDir, new String[]{"wavew/w06/LockBox"}, "full", false, true);
        Class<?> boxCls = Class.forName("wavew.w06.LockBox", true, loader);

        RewindReentrantLock contendedLock = new RewindReentrantLock();
        RewindReentrantLock uncontendedLock = new RewindReentrantLock();
        // Both locks acquired BEFORE session starts (real AQS holds)
        contendedLock.lock();
        uncontendedLock.lock();

        Path runDir = dir.resolve("w06");
        RewindScheduler.SessionConfig cfg = baseConfig(runDir, 5L);
        cfg.detectRaces = true;
        cfg.staleReads = true;
        RewindHooks.STALE_READS_ACTIVE = true;
        try {
            Object box = boxCls.getConstructor().newInstance();
            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                // Case (a): worker is ALREADY blocked virtually on contendedLock before main releases real hold
                AtomicBoolean workerWaiting = new AtomicBoolean(false);
                AtomicInteger observedContended = new AtomicInteger(-1);
                RewindThread workerA = spawn("w06-worker-a", () -> {
                    workerWaiting.set(true);
                    contendedLock.lock();
                    try {
                        for (int i = 0; i < 20; i++) {
                            observedContended.set((Integer) boxCls.getMethod("readContended").invoke(box));
                            assertEquals(101, observedContended.get(),
                                    "Stale read after real-to-virtual lock handoff");
                        }
                    } finally {
                        contendedLock.unlock();
                    }
                });
                while (!workerWaiting.get()) {
                    RewindHooks.threadYield("W06.java", 1);
                }
                // Let workerA reach contendedLock.lock() and block virtually
                for (int i = 0; i < 5; i++) {
                    RewindHooks.threadYield("W06.java", 2);
                }
                boxCls.getMethod("writeContended", int.class).invoke(box, 101);
                contendedLock.unlock();
                RewindHooks.threadJoin(workerA, "W06.java", 3);
                assertEquals(101, observedContended.get());

                // Case (b): main releases real hold BEFORE any virtual contender has touched uncontendedLock
                boxCls.getMethod("writeUncontended", int.class).invoke(box, 202);
                uncontendedLock.unlock();
                AtomicInteger observedUncontended = new AtomicInteger(-1);
                RewindThread workerB = spawn("w06-worker-b", () -> {
                    uncontendedLock.lock();
                    try {
                        for (int i = 0; i < 20; i++) {
                            observedUncontended.set((Integer) boxCls.getMethod("readUncontended").invoke(box));
                            assertEquals(202, observedUncontended.get(),
                                    "Stale read after uncontended real-to-virtual unlock");
                        }
                    } finally {
                        uncontendedLock.unlock();
                    }
                });
                RewindHooks.threadJoin(workerB, "W06.java", 4);
                assertEquals(202, observedUncontended.get());
            });
            assertEquals("pass", res.status, () -> describe(res));
            List<CanonicalEvent> events = readEvents(runDir);
            assertFalse(hasDataRaceOn(events, "LockBox#contendedData"),
                    "Real-to-virtual lock handoff must preserve HB for contended waiter");
            assertFalse(hasDataRaceOn(events, "LockBox#uncontendedData"),
                    "Real-to-virtual lock handoff must preserve HB for subsequent acquirer");
        } finally {
            RewindHooks.STALE_READS_ACTIVE = false;
            if (contendedLock.isHeldByCurrentThread()) contendedLock.unlock();
            if (uncontendedLock.isHeldByCurrentThread()) uncontendedLock.unlock();
        }
    }

    // -------------------------------------------------------------------------
    // 7. W-JVM-07: AQS partial shared release (state 2->1) publishes HB; true no-op (0->0) does not
    // -------------------------------------------------------------------------

    @Test
    void aqsPartialSharedReleasePublishesHbWhileTrueNoopDoesNot(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-w07");
        String src = ""
                + "package wavew.w07;\n"
                + "import java.util.concurrent.locks.AbstractQueuedLongSynchronizer;\n"
                + "import java.util.concurrent.locks.AbstractQueuedSynchronizer;\n"
                + "public class AqsLatchDriver {\n"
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
                + "    public int intPartial = 0;\n"
                + "    public int longPartial = 0;\n"
                + "    public int intNoop = 0;\n"
                + "    public int longNoop = 0;\n"
                + "    public void writeIntPartial(int v) { intPartial = v; }\n"
                + "    public int readIntPartial() { return intPartial; }\n"
                + "    public void writeLongPartial(int v) { longPartial = v; }\n"
                + "    public int readLongPartial() { return longPartial; }\n"
                + "    public void writeIntNoop(int v) { intNoop = v; }\n"
                + "    public int readIntNoop() { return intNoop; }\n"
                + "    public void writeLongNoop(int v) { longNoop = v; }\n"
                + "    public int readLongNoop() { return longNoop; }\n"
                + "}\n";
        compileSources(classesDir, Map.of("wavew/w07/AqsLatchDriver.java", src));
        ClassLoader loader = loadTransformedClasses(
                classesDir,
                new String[]{
                        "wavew/w07/AqsLatchDriver",
                        "wavew/w07/AqsLatchDriver$IntLatch",
                        "wavew/w07/AqsLatchDriver$LongLatch"
                },
                "full",
                false,
                true);
        Class<?> drvCls = Class.forName("wavew.w07.AqsLatchDriver", true, loader);
        Class<?> intLatchCls = Class.forName("wavew.w07.AqsLatchDriver$IntLatch", true, loader);
        Class<?> longLatchCls = Class.forName("wavew.w07.AqsLatchDriver$LongLatch", true, loader);

        Path runDir = dir.resolve("w07");
        RewindScheduler.SessionConfig cfg = baseConfig(runDir, 3L);
        cfg.detectRaces = true;
        cfg.staleReads = true;
        RewindHooks.STALE_READS_ACTIVE = true;
        try {
            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                Object drv = drvCls.getConstructor().newInstance();

                // (a) Partial IntLatch release (2 -> 1 returns false): MUST publish HB to awaiter!
                Object intLatch = intLatchCls.getConstructor(int.class).newInstance(2);
                AtomicBoolean t1IntDone = new AtomicBoolean(false);
                RewindThread t1Int = spawn("w07-int-p", () -> {
                    drvCls.getMethod("writeIntPartial", int.class).invoke(drv, 111);
                    assertFalse((Boolean) intLatchCls.getMethod("countDown", int.class).invoke(intLatch, 1));
                    t1IntDone.set(true);
                });
                while (!t1IntDone.get()) {
                    RewindHooks.threadYield("W07.java", 1);
                }
                RewindThread t2Int = spawn("w07-int-w", () -> {
                    intLatchCls.getMethod("await").invoke(intLatch);
                    for (int i = 0; i < 20; i++) {
                        assertEquals(111, (Integer) drvCls.getMethod("readIntPartial").invoke(drv));
                    }
                });
                assertTrue((Boolean) intLatchCls.getMethod("countDown", int.class).invoke(intLatch, 1));
                RewindHooks.threadJoin(t1Int, "W07.java", 2);
                RewindHooks.threadJoin(t2Int, "W07.java", 3);

                // (b) Partial LongLatch release (2 -> 1 returns false): MUST publish HB to awaiter!
                Object longLatch = longLatchCls.getConstructor(long.class).newInstance(2L);
                AtomicBoolean t1LongDone = new AtomicBoolean(false);
                RewindThread t1Long = spawn("w07-long-p", () -> {
                    drvCls.getMethod("writeLongPartial", int.class).invoke(drv, 222);
                    assertFalse((Boolean) longLatchCls.getMethod("countDown", long.class).invoke(longLatch, 1L));
                    t1LongDone.set(true);
                });
                while (!t1LongDone.get()) {
                    RewindHooks.threadYield("W07.java", 4);
                }
                RewindThread t2Long = spawn("w07-long-w", () -> {
                    longLatchCls.getMethod("await").invoke(longLatch);
                    for (int i = 0; i < 20; i++) {
                        assertEquals(222, (Integer) drvCls.getMethod("readLongPartial").invoke(drv));
                    }
                });
                assertTrue((Boolean) longLatchCls.getMethod("countDown", long.class).invoke(longLatch, 1L));
                RewindHooks.threadJoin(t1Long, "W07.java", 5);
                RewindHooks.threadJoin(t2Long, "W07.java", 6);

                // (c) True no-op IntLatch release (0 -> 0 returns false): MUST NOT publish HB!
                Object noopIntLatch = intLatchCls.getConstructor(int.class).newInstance(0);
                AtomicBoolean noopIntDone = new AtomicBoolean(false);
                RewindThread tNoopInt = spawn("w07-int-noop", () -> {
                    drvCls.getMethod("writeIntNoop", int.class).invoke(drv, 333);
                    assertFalse((Boolean) intLatchCls.getMethod("countDown", int.class).invoke(noopIntLatch, 1));
                    noopIntDone.set(true);
                });
                while (!noopIntDone.get()) {
                    RewindHooks.threadYield("W07.java", 7);
                }
                intLatchCls.getMethod("await").invoke(noopIntLatch);
                drvCls.getMethod("readIntNoop").invoke(drv);
                RewindHooks.threadJoin(tNoopInt, "W07.java", 8);

                // (d) True no-op LongLatch release (0 -> 0 returns false): MUST NOT publish HB!
                Object noopLongLatch = longLatchCls.getConstructor(long.class).newInstance(0L);
                AtomicBoolean noopLongDone = new AtomicBoolean(false);
                RewindThread tNoopLong = spawn("w07-long-noop", () -> {
                    drvCls.getMethod("writeLongNoop", int.class).invoke(drv, 444);
                    assertFalse((Boolean) longLatchCls.getMethod("countDown", long.class).invoke(noopLongLatch, 1L));
                    noopLongDone.set(true);
                });
                while (!noopLongDone.get()) {
                    RewindHooks.threadYield("W07.java", 9);
                }
                longLatchCls.getMethod("await").invoke(noopLongLatch);
                drvCls.getMethod("readLongNoop").invoke(drv);
                RewindHooks.threadJoin(tNoopLong, "W07.java", 10);
            });
            assertEquals("pass", res.status, () -> describe(res));
            List<CanonicalEvent> events = readEvents(runDir);
            assertFalse(hasDataRaceOn(events, "AqsLatchDriver#intPartial"),
                    "Partial Int AQS releaseShared (2->1) must establish HB");
            assertFalse(hasDataRaceOn(events, "AqsLatchDriver#longPartial"),
                    "Partial Long AQS releaseShared (2->1) must establish HB");
            assertTrue(hasDataRaceOn(events, "AqsLatchDriver#intNoop"),
                    "True no-op Int AQS releaseShared (0->0) must not suppress race");
            assertTrue(hasDataRaceOn(events, "AqsLatchDriver#longNoop"),
                    "True no-op Long AQS releaseShared (0->0) must not suppress race");
        } finally {
            RewindHooks.STALE_READS_ACTIVE = false;
        }
    }

    // -------------------------------------------------------------------------
    // 8. W-JVM-08: Fair ReentrantReadWriteLock honors FIFO arrival order
    // -------------------------------------------------------------------------

    private static final class ProbeRwLock extends RewindReentrantReadWriteLock {
        ProbeRwLock(boolean fair) {
            super(fair);
        }

        List<Thread> queued() {
            return new ArrayList<>(getQueuedThreads());
        }
    }

    @Test
    void fairReadWriteLockHonorsFifoArrivalOrderAcrossReadersAndWriters(@TempDir Path dir) throws Throwable {
        // (a) Queue order: W0 holds write lock, then R1, R2, W1, R3 arrive in that order.
        // After W0 unlocks: R1 and R2 MUST acquire before W1, W1 before R3.
        for (long seed = 1L; seed <= 8L; seed++) {
            final long runSeed = seed;
            List<String> order = Collections.synchronizedList(new ArrayList<>());
            RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("w08-fifo-" + seed), seed), sched -> {
                ProbeRwLock rw = new ProbeRwLock(true);
                Lock r = rw.readLock();
                Lock w = rw.writeLock();

                w.lock();

                RewindThread r1 = spawn("R1", () -> {
                    r.lock();
                    try {
                        order.add("R1");
                    } finally {
                        r.unlock();
                    }
                });
                while (!rw.queued().contains(r1)) {
                    RewindHooks.threadYield("W08.java", 1);
                }

                RewindThread r2 = spawn("R2", () -> {
                    r.lock();
                    try {
                        order.add("R2");
                    } finally {
                        r.unlock();
                    }
                });
                while (!rw.queued().contains(r2)) {
                    RewindHooks.threadYield("W08.java", 2);
                }

                RewindThread w1 = spawn("W1", () -> {
                    w.lock();
                    try {
                        order.add("W1");
                    } finally {
                        w.unlock();
                    }
                });
                while (!rw.queued().contains(w1)) {
                    RewindHooks.threadYield("W08.java", 3);
                }

                RewindThread r3 = spawn("R3", () -> {
                    r.lock();
                    try {
                        order.add("R3");
                    } finally {
                        r.unlock();
                    }
                });
                while (!rw.queued().contains(r3)) {
                    RewindHooks.threadYield("W08.java", 4);
                }

                assertEquals(Arrays.asList(r1, r2, w1, r3), rw.queued(),
                        "Fair RWLock must track unified FIFO arrival order");

                w.unlock();

                RewindHooks.threadJoin(r1, "W08.java", 5);
                RewindHooks.threadJoin(r2, "W08.java", 6);
                RewindHooks.threadJoin(w1, "W08.java", 7);
                RewindHooks.threadJoin(r3, "W08.java", 8);
            });
            assertEquals("pass", res.status, () -> "seed " + runSeed + ": " + describe(res));
            assertEquals(4, order.size(), "seed " + runSeed + " order=" + order);
            int idxR1 = order.indexOf("R1");
            int idxR2 = order.indexOf("R2");
            int idxW1 = order.indexOf("W1");
            int idxR3 = order.indexOf("R3");
            assertTrue(idxR1 < idxW1 && idxR2 < idxW1,
                    "seed " + runSeed + ": readers ahead of W1 must acquire before W1, got " + order);
            assertEquals(2, idxW1, "seed " + runSeed + ": W1 must be 3rd after R1 & R2, got " + order);
            assertEquals(3, idxR3, "seed " + runSeed + ": R3 queued behind W1 must acquire last, got " + order);
        }

        // (b) Writer queued ahead of reader: W1 acquires before R2; timed reader cancellation wakes W1
        for (long seed = 1L; seed <= 4L; seed++) {
            final long runSeed = seed;
            List<String> order = Collections.synchronizedList(new ArrayList<>());
            RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("w08-cancel-" + seed), seed), sched -> {
                ProbeRwLock rw = new ProbeRwLock(true);
                Lock r = rw.readLock();
                Lock w = rw.writeLock();

                w.lock();

                AtomicBoolean r1TimedOut = new AtomicBoolean(false);
                RewindThread r1 = spawn("R1-timeout", () -> {
                    boolean got = r.tryLock(5L, TimeUnit.MILLISECONDS);
                    assertFalse(got);
                    r1TimedOut.set(true);
                });
                while (!rw.queued().contains(r1)) {
                    RewindHooks.threadYield("W08B.java", 1);
                }

                AtomicBoolean w1Got = new AtomicBoolean(false);
                RewindThread w1 = spawn("W1-after-r1", () -> {
                    w.lock();
                    try {
                        w1Got.set(true);
                        order.add("W1");
                    } finally {
                        w.unlock();
                    }
                });
                while (!rw.queued().contains(w1)) {
                    RewindHooks.threadYield("W08B.java", 2);
                }

                RewindThread r2 = spawn("R2-after-w1", () -> {
                    r.lock();
                    try {
                        order.add("R2");
                    } finally {
                        r.unlock();
                    }
                });
                while (!rw.queued().contains(r2)) {
                    RewindHooks.threadYield("W08B.java", 3);
                }

                // Let R1 time out before W0 unlocks
                RewindHooks.threadJoin(r1, "W08B.java", 4);
                assertTrue(r1TimedOut.get());

                w.unlock();
                RewindHooks.threadJoin(w1, "W08B.java", 5);
                RewindHooks.threadJoin(r2, "W08B.java", 6);
                assertTrue(w1Got.get());
            });
            assertEquals("pass", res.status, () -> "cancel seed " + runSeed + ": " + describe(res));
            assertEquals(Arrays.asList("W1", "R2"), order);
        }

        // (c) Reentrant read lock succeeds even when a writer is queued ahead in fair mode
        {
            RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("w08-reentrant-read"), 1L), sched -> {
                ProbeRwLock rw = new ProbeRwLock(true);
                Lock r = rw.readLock();
                Lock w = rw.writeLock();

                r.lock();
                AtomicBoolean wGot = new AtomicBoolean(false);
                RewindThread wWaiter = spawn("W-waiter", () -> {
                    w.lock();
                    try {
                        wGot.set(true);
                    } finally {
                        w.unlock();
                    }
                });
                while (!rw.queued().contains(wWaiter)) {
                    RewindHooks.threadYield("W08C.java", 1);
                }

                // Reentrant read must succeed without deadlocking behind wWaiter
                r.lock();
                assertEquals(2, rw.getReadHoldCount());
                r.unlock();
                assertFalse(wGot.get());
                r.unlock();

                RewindHooks.threadJoin(wWaiter, "W08C.java", 2);
                assertTrue(wGot.get());
            });
            assertEquals("pass", res.status, () -> describe(res));
        }
    }
}
