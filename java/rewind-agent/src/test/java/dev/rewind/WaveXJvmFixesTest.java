package dev.rewind;

import dev.rewind.agent.BytecodeCache;
import dev.rewind.agent.ClassSummaryIndex;
import dev.rewind.agent.RewindClassTransformer;
import dev.rewind.rt.EventLog;
import dev.rewind.rt.EventLog.CanonicalEvent;
import dev.rewind.rt.RewindAqsHooks;
import dev.rewind.rt.RewindArrayBlockingQueue;
import dev.rewind.rt.RewindCompletableFuture;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindInstrumentationCoverage;
import dev.rewind.rt.RewindLinkedBlockingDeque;
import dev.rewind.rt.RewindLinkedBlockingQueue;
import dev.rewind.rt.RewindReentrantLock;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindSemaphore;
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
import java.util.AbstractCollection;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.Date;
import java.util.HashMap;
import java.util.Iterator;
import java.util.List;
import java.util.Map;
import java.util.concurrent.BlockingQueue;
import java.util.concurrent.CancellationException;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;
import java.util.concurrent.locks.Condition;

import static org.junit.jupiter.api.Assertions.*;

@Timeout(90)
public class WaveXJvmFixesTest {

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
                WaveXJvmFixesTest.class.getClassLoader(), rawMap, transMap);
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

    private static byte[] patternBytes(int len) {
        byte[] b = new byte[len];
        for (int i = 0; i < len; i++) {
            b[i] = (byte) ((i * 29 + 11) & 0xFF);
        }
        return b;
    }

    // -------------------------------------------------------------------------
    // 1. X-JVM-01: Full-duplex untracked SocketChannel must not deadlock on configureBlocking
    // -------------------------------------------------------------------------

    @Test
    void fullDuplexUntrackedSocketChannelDoesNotDeadlock(@TempDir Path dir) throws Throwable {
        final int totalBytes = 64 * 1024;
        final byte[] payload = patternBytes(totalBytes);

        // (a) External unhooked echo server + two managed threads sharing one blocking SocketChannel.
        // Reader blocks in SocketDispatcher.read0 (holding JDK readLock); writer must NOT call
        // configureBlocking(false) and deadlock on readLock.
        for (long seed = 1L; seed <= 4L; seed++) {
            final long runSeed = seed;
            List<Closeable> cleanup = Collections.synchronizedList(new ArrayList<>());
            AtomicReference<Throwable> serverErr = new AtomicReference<>();
            ServerSocketChannel extServer = ServerSocketChannel.open();
            cleanup.add(extServer);
            extServer.bind(new InetSocketAddress(InetAddress.getLoopbackAddress(), 0));
            InetSocketAddress addr = (InetSocketAddress) extServer.getLocalAddress();

            Thread serverThread = new Thread(() -> {
                try (SocketChannel conn = extServer.accept()) {
                    cleanup.add(conn);
                    ByteBuffer buf = ByteBuffer.allocate(8192);
                    while (conn.read(buf) >= 0) {
                        buf.flip();
                        while (buf.hasRemaining()) {
                            conn.write(buf);
                        }
                        buf.clear();
                    }
                } catch (Throwable t) {
                    if (extServer.isOpen()) {
                        serverErr.set(t);
                    }
                }
            }, "x01-ext-echo-" + seed);
            serverThread.setDaemon(true);
            serverThread.start();

            long startNs = System.nanoTime();
            try {
                RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("x01-a-" + seed), seed), sched -> {
                    SocketChannel client = SocketChannel.open();
                    cleanup.add(client);
                    client.setOption(StandardSocketOptions.SO_SNDBUF, 4096);
                    client.setOption(StandardSocketOptions.SO_RCVBUF, 4096);
                    RewindHooks.socketChannelConnect(client, addr, "X01.java", 1);

                    byte[] echoed = new byte[totalBytes];
                    AtomicBoolean readerEntered = new AtomicBoolean(false);
                    RewindThread reader = spawn("x01-reader", () -> {
                        ByteBuffer dst = ByteBuffer.wrap(echoed);
                        readerEntered.set(true);
                        while (dst.hasRemaining()) {
                            int r = RewindHooks.socketChannelRead(client, dst, "X01.java", 2);
                            if (r < 0) {
                                break;
                            }
                        }
                    });

                    // Ensure reader enters untrackedChannelRead and blocks in SocketDispatcher.read0 before write
                    while (!readerEntered.get()) {
                        RewindHooks.threadYield("X01.java", 3);
                    }
                    for (int i = 0; i < 4; i++) {
                        RewindHooks.threadYield("X01.java", 4);
                    }

                    for (int off = 0; off < totalBytes; off += 4096) {
                        int len = Math.min(4096, totalBytes - off);
                        ByteBuffer src = ByteBuffer.wrap(payload, off, len);
                        while (src.hasRemaining()) {
                            RewindHooks.socketChannelWrite(client, src, "X01.java", 5);
                        }
                    }
                    RewindHooks.socketChannelShutdownOutput(client);
                    RewindHooks.threadJoin(reader, "X01.java", 6);
                    assertArrayEquals(payload, echoed);
                });
                long elapsedMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - startNs);
                assertEquals("pass", res.status, () -> "seed " + runSeed + ": " + describe(res));
                assertNull(serverErr.get(), "External server failed: " + serverErr.get());
                assertTrue(elapsedMs < 10_000L, "Full-duplex SocketChannel took too long: " + elapsedMs + "ms");
            } finally {
                for (int i = cleanup.size() - 1; i >= 0; i--) {
                    closeQuietly(cleanup.get(i));
                }
                serverThread.join(5_000L);
            }
        }

        // (b) Unmanaged reader thread (with IGNORE policy) calling RewindHooks.socketChannelRead while
        // a managed writer thread writes on the same blocking SocketChannel.
        {
            List<Closeable> cleanup = Collections.synchronizedList(new ArrayList<>());
            ServerSocketChannel extServer = ServerSocketChannel.open();
            cleanup.add(extServer);
            extServer.bind(new InetSocketAddress(InetAddress.getLoopbackAddress(), 0));
            InetSocketAddress addr = (InetSocketAddress) extServer.getLocalAddress();

            Thread serverThread = new Thread(() -> {
                try (SocketChannel conn = extServer.accept()) {
                    cleanup.add(conn);
                    ByteBuffer buf = ByteBuffer.allocate(1024);
                    while (conn.read(buf) >= 0) {
                        buf.flip();
                        while (buf.hasRemaining()) {
                            conn.write(buf);
                        }
                        buf.clear();
                    }
                } catch (IOException ignored) {
                }
            }, "x01-ext-b");
            serverThread.setDaemon(true);
            serverThread.start();

            try {
                RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("x01-b"), 2L);
                cfg.unmanagedPolicy = RewindScheduler.UnmanagedThreadPolicy.IGNORE;
                byte[] msg = patternBytes(2048);
                byte[] echoed = new byte[msg.length];
                AtomicReference<Thread> unmReaderRef = new AtomicReference<>();

                RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                    SocketChannel client = SocketChannel.open();
                    cleanup.add(client);
                    RewindHooks.socketChannelConnect(client, addr, "X01B.java", 1);

                    CountDownLatch readerStarted = new CountDownLatch(1);
                    Thread unmReader = new Thread(() -> {
                        readerStarted.countDown();
                        ByteBuffer dst = ByteBuffer.wrap(echoed);
                        while (dst.hasRemaining()) {
                            try {
                                int r = RewindHooks.socketChannelRead(client, dst, "X01B.java", 2);
                                if (r < 0) break;
                            } catch (IOException ignored) {
                                break;
                            }
                        }
                    }, "x01-unm-reader");
                    unmReader.setDaemon(true);
                    unmReaderRef.set(unmReader);
                    unmReader.start();
                    readerStarted.await();
                    Thread.sleep(10L);

                    ByteBuffer src = ByteBuffer.wrap(msg);
                    while (src.hasRemaining()) {
                        RewindHooks.socketChannelWrite(client, src, "X01B.java", 3);
                    }
                    RewindHooks.socketChannelShutdownOutput(client);
                    unmReader.join(5_000L);
                    assertFalse(unmReader.isAlive(), "Unmanaged reader did not finish");
                    assertArrayEquals(msg, echoed);
                });
                assertEquals("pass", res.status, () -> describe(res));
            } finally {
                for (int i = cleanup.size() - 1; i >= 0; i--) {
                    closeQuietly(cleanup.get(i));
                }
                serverThread.join(5_000L);
            }
        }

        // (c) Tracked connection where client's inbound Dir drifted (so reader enters untrackedChannelRead)
        // while client's outbound Dir is still writerFlowControlled(): writing on client must NOT call
        // configureBlocking(false) while reader is blocked in SocketDispatcher.read0!
        {
            List<Closeable> cleanup = Collections.synchronizedList(new ArrayList<>());
            RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("x01-c"), 3L), sched -> {
                ServerSocketChannel ssc = ServerSocketChannel.open();
                cleanup.add(ssc);
                RewindHooks.serverSocketChannelBind(
                        ssc, new InetSocketAddress(InetAddress.getLoopbackAddress(), 0), "X01C.java", 1);
                InetSocketAddress addr = (InetSocketAddress) ssc.getLocalAddress();

                AtomicBoolean clientSent = new AtomicBoolean(false);
                RewindThread server = spawn("x01c-srv", () -> {
                    SocketChannel accepted = RewindHooks.serverSocketChannelAccept(ssc, "X01C.java", 2);
                    cleanup.add(accepted);
                    // Bypass RewindHooks on write so client's inbound Dir detects drift (1 byte)
                    ByteBuffer driftByte = ByteBuffer.wrap(new byte[]{0x2A});
                    while (driftByte.hasRemaining()) {
                        accepted.write(driftByte);
                    }
                    // Wait for client's request before echoing back the final byte
                    ByteBuffer req = ByteBuffer.allocate(1024);
                    while (req.position() < 1024) {
                        int r = RewindHooks.socketChannelRead(accepted, req, "X01C.java", 3);
                        if (r < 0) break;
                    }
                    req.flip();
                    while (req.hasRemaining()) {
                        RewindHooks.socketChannelWrite(accepted, req, "X01C.java", 4);
                    }
                });

                SocketChannel client = SocketChannel.open();
                cleanup.add(client);
                RewindHooks.socketChannelConnect(client, addr, "X01C.java", 5);

                // Read the unhooked byte via rescue/probe or untracked path: first read triggers drift probe,
                // then second read blocks in untrackedChannelRead waiting for server's echo of client's write!
                ByteBuffer first = ByteBuffer.allocate(1);
                while (first.hasRemaining()) {
                    int r = RewindHooks.socketChannelRead(client, first, "X01C.java", 6);
                    if (r < 0) break;
                }
                assertEquals((byte) 0x2A, first.get(0));

                byte[] reqBytes = patternBytes(1024);
                byte[] respBytes = new byte[1024];
                AtomicBoolean readerStarted = new AtomicBoolean(false);
                RewindThread clientReader = spawn("x01c-reader", () -> {
                    readerStarted.set(true);
                    ByteBuffer dst = ByteBuffer.wrap(respBytes);
                    while (dst.hasRemaining()) {
                        int r = RewindHooks.socketChannelRead(client, dst, "X01C.java", 7);
                        if (r < 0) break;
                    }
                });
                while (!readerStarted.get()) {
                    RewindHooks.threadYield("X01C.java", 8);
                }
                for (int i = 0; i < 4; i++) {
                    RewindHooks.threadYield("X01C.java", 9);
                }

                ByteBuffer src = ByteBuffer.wrap(reqBytes);
                while (src.hasRemaining()) {
                    RewindHooks.socketChannelWrite(client, src, "X01C.java", 10);
                }
                clientSent.set(true);
                assertTrue(clientSent.get());
                RewindHooks.threadJoin(clientReader, "X01C.java", 11);
                RewindHooks.threadJoin(server, "X01C.java", 12);
                assertArrayEquals(reqBytes, respBytes);
            });
            try {
                assertEquals("pass", res.status, () -> describe(res));
            } finally {
                for (int i = cleanup.size() - 1; i >= 0; i--) {
                    closeQuietly(cleanup.get(i));
                }
            }
        }
    }

    // -------------------------------------------------------------------------
    // 2. X-JVM-02: Condition signals under virtual ownership wake pre-session real waiters
    // -------------------------------------------------------------------------

    @Test
    void conditionSignalsFromVirtualHoldWakePreSessionRealWaiters(@TempDir Path dir) throws Throwable {
        // (a) Single pre-session real waiter on cond.await() woken by virtual holder's cond.signal(),
        // preserving mutual exclusion until virtual holder unlocks.
        {
            RewindReentrantLock lock = new RewindReentrantLock();
            Condition cond = lock.newCondition();
            AtomicBoolean ready = new AtomicBoolean(false);
            AtomicBoolean inCritical = new AtomicBoolean(false);
            AtomicBoolean sawConcurrentHold = new AtomicBoolean(false);
            AtomicBoolean waiterDone = new AtomicBoolean(false);
            CountDownLatch enteredWait = new CountDownLatch(1);

            Thread realWaiter = new Thread(() -> {
                lock.lock();
                try {
                    enteredWait.countDown();
                    while (!ready.get()) {
                        cond.await();
                    }
                    if (inCritical.get()) {
                        sawConcurrentHold.set(true);
                    }
                    waiterDone.set(true);
                } catch (InterruptedException e) {
                    Thread.currentThread().interrupt();
                } finally {
                    if (lock.isHeldByCurrentThread()) {
                        lock.unlock();
                    }
                }
            }, "x02-pre-waiter-a");
            realWaiter.setDaemon(true);
            realWaiter.start();
            assertTrue(enteredWait.await(5, TimeUnit.SECONDS));
            while (lock.isLocked() || realWaiter.getState() != Thread.State.WAITING) {
                Thread.sleep(1L);
            }

            RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("x02-a"), 1L), sched -> {
                lock.lock();
                try {
                    assertTrue(lock.hasWaiters(cond), "hasWaiters must see pre-session real waiter");
                    assertEquals(1, lock.getWaitQueueLength(cond));
                    inCritical.set(true);
                    ready.set(true);
                    cond.signal();
                    // Hold virtual lock briefly while signaled waiter wakes to confirm mutual exclusion
                    for (int i = 0; i < 4; i++) {
                        RewindHooks.threadYield("X02.java", 1);
                    }
                    assertFalse(sawConcurrentHold.get());
                    inCritical.set(false);
                } finally {
                    lock.unlock();
                }
            });
            assertEquals("pass", res.status, () -> describe(res));
            realWaiter.join(5_000L);
            assertFalse(realWaiter.isAlive(), "Pre-session real waiter was stranded after cond.signal()");
            assertTrue(waiterDone.get());
            assertFalse(sawConcurrentHold.get(), "Real waiter entered critical section before virtual unlock");
            assertFalse(lock.isLocked());
        }

        // (b) Multiple pre-session real waiters across await / awaitUninterruptibly / timed variants
        // plus an in-session virtual waiter all woken by signalAll().
        {
            RewindReentrantLock lock = new RewindReentrantLock();
            Condition cond = lock.newCondition();
            AtomicBoolean go = new AtomicBoolean(false);
            AtomicInteger wokenCount = new AtomicInteger(0);
            CountDownLatch allWaiting = new CountDownLatch(3);

            Thread w1 = new Thread(() -> {
                lock.lock();
                try {
                    allWaiting.countDown();
                    while (!go.get()) {
                        cond.awaitUninterruptibly();
                    }
                    wokenCount.incrementAndGet();
                } finally {
                    lock.unlock();
                }
            }, "x02-pre-unint");
            Thread w2 = new Thread(() -> {
                lock.lock();
                try {
                    allWaiting.countDown();
                    while (!go.get()) {
                        cond.await(30L, TimeUnit.SECONDS);
                    }
                    wokenCount.incrementAndGet();
                } catch (InterruptedException e) {
                    Thread.currentThread().interrupt();
                } finally {
                    if (lock.isHeldByCurrentThread()) lock.unlock();
                }
            }, "x02-pre-timed");
            Thread w3 = new Thread(() -> {
                lock.lock();
                try {
                    allWaiting.countDown();
                    Date dl = new Date(System.currentTimeMillis() + 30_000L);
                    while (!go.get()) {
                        cond.awaitUntil(dl);
                    }
                    wokenCount.incrementAndGet();
                } catch (InterruptedException e) {
                    Thread.currentThread().interrupt();
                } finally {
                    if (lock.isHeldByCurrentThread()) lock.unlock();
                }
            }, "x02-pre-until");

            w1.setDaemon(true);
            w2.setDaemon(true);
            w3.setDaemon(true);
            w1.start();
            w2.start();
            w3.start();
            assertTrue(allWaiting.await(5, TimeUnit.SECONDS));
            while (lock.isLocked()
                    || w1.getState() == Thread.State.RUNNABLE
                    || w2.getState() == Thread.State.RUNNABLE
                    || w3.getState() == Thread.State.RUNNABLE) {
                Thread.sleep(1L);
            }

            RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("x02-b"), 2L), sched -> {
                AtomicBoolean virtWaiting = new AtomicBoolean(false);
                RewindThread virtWaiter = spawn("x02-virt-waiter", () -> {
                    lock.lock();
                    try {
                        virtWaiting.set(true);
                        while (!go.get()) {
                            cond.await();
                        }
                        wokenCount.incrementAndGet();
                    } finally {
                        lock.unlock();
                    }
                });
                while (!virtWaiting.get()) {
                    RewindHooks.threadYield("X02B.java", 1);
                }
                for (int i = 0; i < 4; i++) {
                    RewindHooks.threadYield("X02B.java", 2);
                }

                lock.lock();
                try {
                    assertEquals(4, lock.getWaitQueueLength(cond));
                    go.set(true);
                    cond.signalAll();
                } finally {
                    lock.unlock();
                }
                RewindHooks.threadJoin(virtWaiter, "X02B.java", 3);
            });
            assertEquals("pass", res.status, () -> describe(res));
            w1.join(5_000L);
            w2.join(5_000L);
            w3.join(5_000L);
            assertFalse(w1.isAlive() || w2.isAlive() || w3.isAlive(), "One or more real waiters stranded");
            assertEquals(4, wokenCount.get());
        }
    }

    // -------------------------------------------------------------------------
    // 3. X-JVM-03: Failed AQS acquisitions must NOT publish HB clocks in unregister()
    // -------------------------------------------------------------------------

    @Test
    void failedAqsAcquisitionsDoNotSuppressDataRaces(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-x03");
        String src = ""
                + "package wavex.x03;\n"
                + "import java.util.concurrent.locks.AbstractQueuedLongSynchronizer;\n"
                + "import java.util.concurrent.locks.AbstractQueuedSynchronizer;\n"
                + "public class AqsFailDriver {\n"
                + "    public static final class IntMutex extends AbstractQueuedSynchronizer {\n"
                + "        @Override protected boolean tryAcquire(int arg) { return compareAndSetState(0, 1); }\n"
                + "        @Override protected boolean tryRelease(int arg) { setState(0); return true; }\n"
                + "        public void lock() { acquire(1); }\n"
                + "        public void lockInterruptibly() throws InterruptedException { acquireInterruptibly(1); }\n"
                + "        public boolean tryLockNanos(long ns) throws InterruptedException { return tryAcquireNanos(1, ns); }\n"
                + "        public void unlock() { release(1); }\n"
                + "    }\n"
                + "    public static final class LongMutex extends AbstractQueuedLongSynchronizer {\n"
                + "        @Override protected boolean tryAcquire(long arg) { return compareAndSetState(0L, 1L); }\n"
                + "        @Override protected boolean tryRelease(long arg) { setState(0L); return true; }\n"
                + "        public void lock() { acquire(1L); }\n"
                + "        public boolean tryLockNanos(long ns) throws InterruptedException { return tryAcquireNanos(1L, ns); }\n"
                + "        public void unlock() { release(1L); }\n"
                + "    }\n"
                + "    public int raceTimeout = 0;\n"
                + "    public int raceInterrupt = 0;\n"
                + "    public int raceSteal = 0;\n"
                + "    public int safeField = 0;\n"
                + "    public void writeTimeout(int v) { raceTimeout = v; }\n"
                + "    public int readTimeout() { return raceTimeout; }\n"
                + "    public void writeInterrupt(int v) { raceInterrupt = v; }\n"
                + "    public int readInterrupt() { return raceInterrupt; }\n"
                + "    public void writeSteal(int v) { raceSteal = v; }\n"
                + "    public int readSteal() { return raceSteal; }\n"
                + "    public void writeSafe(int v) { safeField = v; }\n"
                + "    public int readSafe() { return safeField; }\n"
                + "}\n";
        compileSources(classesDir, Map.of("wavex/x03/AqsFailDriver.java", src));
        ClassLoader loader = loadTransformedClasses(
                classesDir,
                new String[]{
                        "wavex/x03/AqsFailDriver",
                        "wavex/x03/AqsFailDriver$IntMutex",
                        "wavex/x03/AqsFailDriver$LongMutex"
                },
                "full",
                false,
                true);
        Class<?> drvCls = Class.forName("wavex.x03.AqsFailDriver", true, loader);
        Class<?> intMutexCls = Class.forName("wavex.x03.AqsFailDriver$IntMutex", true, loader);
        Class<?> longMutexCls = Class.forName("wavex.x03.AqsFailDriver$LongMutex", true, loader);

        Path runDir = dir.resolve("x03");
        RewindScheduler.SessionConfig cfg = baseConfig(runDir, 1L);
        cfg.detectRaces = true;
        cfg.staleReads = true;
        RewindHooks.STALE_READS_ACTIVE = true;
        try {
            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                Object drv = drvCls.getConstructor().newInstance();

                // (a) Timed-out waiter T1 wakes successor T2 in unregister(): must NOT publish HB!
                Object mutexA = intMutexCls.getConstructor().newInstance();
                intMutexCls.getMethod("lock").invoke(mutexA);
                AtomicBoolean t1TimeoutDone = new AtomicBoolean(false);
                RewindThread t1A = spawn("x03-t1a", () -> {
                    drvCls.getMethod("writeTimeout", int.class).invoke(drv, 111);
                    boolean got = (Boolean) intMutexCls.getMethod("tryLockNanos", long.class)
                            .invoke(mutexA, 2_000_000L);
                    assertFalse(got);
                    t1TimeoutDone.set(true);
                });
                while (RewindAqsHooks.getQueueLength(mutexA) < 1 && !t1TimeoutDone.get()) {
                    RewindHooks.threadYield("X03.java", 1);
                }
                AtomicInteger t2ARead = new AtomicInteger(-1);
                RewindThread t2A = spawn("x03-t2a", () -> {
                    intMutexCls.getMethod("lock").invoke(mutexA);
                    try {
                        t2ARead.set((Integer) drvCls.getMethod("readTimeout").invoke(drv));
                    } finally {
                        intMutexCls.getMethod("unlock").invoke(mutexA);
                    }
                });
                while (RewindAqsHooks.getQueueLength(mutexA) < 2 && !t1TimeoutDone.get()) {
                    RewindHooks.threadYield("X03.java", 2);
                }
                while (!t1TimeoutDone.get()) {
                    RewindHooks.threadYield("X03.java", 2);
                }
                // Unlock BEFORE joining t1A so no t1A -> main -> t2A edge exists through threadJoin.
                intMutexCls.getMethod("unlock").invoke(mutexA);
                RewindHooks.threadJoin(t2A, "X03.java", 3);
                RewindHooks.threadJoin(t1A, "X03.java", 3);
                assertEquals(111, t2ARead.get());

                // (b) Interrupted waiter T1 wakes successor T2 in unregister(): must NOT publish HB!
                Object mutexB = intMutexCls.getConstructor().newInstance();
                intMutexCls.getMethod("lock").invoke(mutexB);
                AtomicBoolean t1IntCaught = new AtomicBoolean(false);
                RewindThread t1B = spawn("x03-t1b", () -> {
                    drvCls.getMethod("writeInterrupt", int.class).invoke(drv, 222);
                    try {
                        intMutexCls.getMethod("lockInterruptibly").invoke(mutexB);
                        fail("Expected InterruptedException");
                    } catch (Throwable ex) {
                        Throwable cause = ex.getCause() != null ? ex.getCause() : ex;
                        assertTrue(cause instanceof InterruptedException, "Unexpected: " + ex);
                        t1IntCaught.set(true);
                    }
                });
                while (RewindAqsHooks.getQueueLength(mutexB) < 1 && !t1IntCaught.get()) {
                    RewindHooks.threadYield("X03.java", 4);
                }
                RewindThread t2B = spawn("x03-t2b", () -> {
                    intMutexCls.getMethod("lock").invoke(mutexB);
                    try {
                        drvCls.getMethod("readInterrupt").invoke(drv);
                    } finally {
                        intMutexCls.getMethod("unlock").invoke(mutexB);
                    }
                });
                while (RewindAqsHooks.getQueueLength(mutexB) < 2) {
                    RewindHooks.threadYield("X03.java", 5);
                }
                RewindHooks.threadInterrupt(t1B);
                while (!t1IntCaught.get()) {
                    RewindHooks.threadYield("X03.java", 6);
                }
                // Unlock BEFORE joining t1B so only unregister()'s unpark runs between t1B and t2B.
                intMutexCls.getMethod("unlock").invoke(mutexB);
                RewindHooks.threadJoin(t2B, "X03.java", 7);
                RewindHooks.threadJoin(t1B, "X03.java", 7);

                // (c) Failed tryAcquireNanos on LongMutex after release wakeup must NOT inherit release HB!
                Object mutexC = longMutexCls.getConstructor().newInstance();
                longMutexCls.getMethod("lock").invoke(mutexC);
                AtomicBoolean t2CFailed = new AtomicBoolean(false);
                RewindThread t1C = spawn("x03-t1c", () -> {
                    longMutexCls.getMethod("lock").invoke(mutexC);
                    // Hold until T2 times out so T2 wakes from release wakeup but fails attempt()
                    while (!t2CFailed.get()) {
                        RewindHooks.threadYield("X03.java", 8);
                    }
                    longMutexCls.getMethod("unlock").invoke(mutexC);
                });
                while (RewindAqsHooks.getQueueLength(mutexC) < 1) {
                    RewindHooks.threadYield("X03.java", 9);
                }
                RewindThread t2C = spawn("x03-t2c", () -> {
                    boolean got = (Boolean) longMutexCls.getMethod("tryLockNanos", long.class)
                            .invoke(mutexC, 2_000_000L);
                    assertFalse(got);
                    t2CFailed.set(true);
                    drvCls.getMethod("readSteal").invoke(drv);
                });
                while (RewindAqsHooks.getQueueLength(mutexC) < 2 && !t2CFailed.get()) {
                    RewindHooks.threadYield("X03.java", 10);
                }
                drvCls.getMethod("writeSteal", int.class).invoke(drv, 333);
                longMutexCls.getMethod("unlock").invoke(mutexC);
                RewindHooks.threadJoin(t2C, "X03.java", 11);
                RewindHooks.threadJoin(t1C, "X03.java", 12);

                // (d) Positive control: successful acquire after release preserves HB
                Object mutexD = intMutexCls.getConstructor().newInstance();
                intMutexCls.getMethod("lock").invoke(mutexD);
                RewindThread t1D = spawn("x03-t1d", () -> {
                    intMutexCls.getMethod("lock").invoke(mutexD);
                    try {
                        assertEquals(444, (Integer) drvCls.getMethod("readSafe").invoke(drv));
                    } finally {
                        intMutexCls.getMethod("unlock").invoke(mutexD);
                    }
                });
                while (RewindAqsHooks.getQueueLength(mutexD) < 1) {
                    RewindHooks.threadYield("X03.java", 13);
                }
                drvCls.getMethod("writeSafe", int.class).invoke(drv, 444);
                intMutexCls.getMethod("unlock").invoke(mutexD);
                RewindHooks.threadJoin(t1D, "X03.java", 14);
            });
            assertEquals("pass", res.status, () -> describe(res));
            List<CanonicalEvent> events = readEvents(runDir);
            assertTrue(hasDataRaceOn(events, "AqsFailDriver#raceTimeout"),
                    "Timed-out AQS waiter unregister() must not suppress data race");
            assertTrue(hasDataRaceOn(events, "AqsFailDriver#raceInterrupt"),
                    "Cancelled AQS waiter unregister() must not suppress data race");
            assertTrue(hasDataRaceOn(events, "AqsFailDriver#raceSteal"),
                    "Failed AQS tryAcquireNanos must not inherit release HB clock");
            assertFalse(hasDataRaceOn(events, "AqsFailDriver#safeField"),
                    "Successful AQS release -> acquire must still publish HB");
        } finally {
            RewindHooks.STALE_READS_ACTIVE = false;
        }
    }

    // -------------------------------------------------------------------------
    // 4. X-JVM-04: Repeated cancel() must NOT call signalDone() or capture a new session HB clock
    // -------------------------------------------------------------------------

    @Test
    void repeatedCancelOnCompletableFutureDoesNotFabricateCrossSessionHb(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-x04");
        String src = ""
                + "package wavex.x04;\n"
                + "public class CancelBox {\n"
                + "    public int crossSessionRace = 0;\n"
                + "    public int preSessionRace = 0;\n"
                + "    public int sameSessionPostCancelRace = 0;\n"
                + "    public int validCancelSafe = 0;\n"
                + "    public void writeCross(int v) { crossSessionRace = v; }\n"
                + "    public int readCross() { return crossSessionRace; }\n"
                + "    public void writePre(int v) { preSessionRace = v; }\n"
                + "    public int readPre() { return preSessionRace; }\n"
                + "    public void writePost(int v) { sameSessionPostCancelRace = v; }\n"
                + "    public int readPost() { return sameSessionPostCancelRace; }\n"
                + "    public void writeSafe(int v) { validCancelSafe = v; }\n"
                + "    public int readSafe() { return validCancelSafe; }\n"
                + "}\n";
        compileSources(classesDir, Map.of("wavex/x04/CancelBox.java", src));
        ClassLoader loader = loadTransformedClasses(
                classesDir, new String[]{"wavex/x04/CancelBox"}, "full", false, true);
        Class<?> boxCls = Class.forName("wavex.x04.CancelBox", true, loader);
        Object box = boxCls.getConstructor().newInstance();

        RewindCompletableFuture<String> crossSessionCf = new RewindCompletableFuture<>();
        RewindCompletableFuture<String> preSessionCf = new RewindCompletableFuture<>();
        assertTrue(preSessionCf.cancel(true));

        // Session 1: cancel crossSessionCf in Session 1
        RewindScheduler.SessionConfig cfg1 = baseConfig(dir.resolve("x04-s1"), 1L);
        cfg1.detectRaces = true;
        RewindScheduler.SessionResult res1 = runSession(cfg1, sched -> {
            assertTrue(crossSessionCf.cancel(true));
        });
        assertEquals("pass", res1.status, () -> describe(res1));

        // Session 2: repeated cancel() on already-cancelled futures must NOT fabricate HB
        Path runDir2 = dir.resolve("x04-s2");
        RewindScheduler.SessionConfig cfg2 = baseConfig(runDir2, 2L);
        cfg2.detectRaces = true;
        cfg2.staleReads = true;
        RewindHooks.STALE_READS_ACTIVE = true;
        try {
            RewindScheduler.SessionResult res2 = runSession(cfg2, sched -> {
                // (a) Repeated cancel across sessions
                AtomicBoolean t1Done = new AtomicBoolean(false);
                RewindThread t1 = spawn("x04-t1", () -> {
                    boxCls.getMethod("writeCross", int.class).invoke(box, 101);
                    assertTrue(crossSessionCf.cancel(false));
                    boxCls.getMethod("writePre", int.class).invoke(box, 202);
                    assertTrue(preSessionCf.cancel(false));
                    t1Done.set(true);
                });
                while (!t1Done.get()) {
                    RewindHooks.threadYield("X04.java", 1);
                }
                RewindThread t2 = spawn("x04-t2", () -> {
                    assertThrows(CancellationException.class, crossSessionCf::join);
                    boxCls.getMethod("readCross").invoke(box);
                    assertThrows(CancellationException.class, preSessionCf::join);
                    boxCls.getMethod("readPre").invoke(box);
                });
                RewindHooks.threadJoin(t1, "X04.java", 2);
                RewindHooks.threadJoin(t2, "X04.java", 3);

                // (b) Same-session first cancel establishes HB; subsequent repeated cancel does NOT
                RewindCompletableFuture<String> sameCf = new RewindCompletableFuture<>();
                AtomicBoolean firstDone = new AtomicBoolean(false);
                RewindThread canceller1 = spawn("x04-c1", () -> {
                    boxCls.getMethod("writeSafe", int.class).invoke(box, 303);
                    assertTrue(sameCf.cancel(true));
                    firstDone.set(true);
                });
                while (!firstDone.get()) {
                    RewindHooks.threadYield("X04.java", 4);
                }
                AtomicBoolean secondDone = new AtomicBoolean(false);
                RewindThread canceller2 = spawn("x04-c2", () -> {
                    boxCls.getMethod("writePost", int.class).invoke(box, 404);
                    assertTrue(sameCf.cancel(false));
                    secondDone.set(true);
                });
                while (!secondDone.get()) {
                    RewindHooks.threadYield("X04.java", 5);
                }
                RewindThread reader = spawn("x04-reader", () -> {
                    assertThrows(CancellationException.class, sameCf::join);
                    assertEquals(303, (Integer) boxCls.getMethod("readSafe").invoke(box));
                    boxCls.getMethod("readPost").invoke(box);
                });
                RewindHooks.threadJoin(canceller1, "X04.java", 6);
                RewindHooks.threadJoin(canceller2, "X04.java", 7);
                RewindHooks.threadJoin(reader, "X04.java", 8);
            });
            assertEquals("pass", res2.status, () -> describe(res2));
            List<CanonicalEvent> events = readEvents(runDir2);
            assertTrue(hasDataRaceOn(events, "CancelBox#crossSessionRace"),
                    "Repeated cancel across sessions must not fabricate HB");
            assertTrue(hasDataRaceOn(events, "CancelBox#preSessionRace"),
                    "Repeated cancel on pre-session cancelled future must not fabricate HB");
            assertTrue(hasDataRaceOn(events, "CancelBox#sameSessionPostCancelRace"),
                    "Repeated cancel in same session must not publish caller HB");
            assertFalse(hasDataRaceOn(events, "CancelBox#validCancelSafe"),
                    "Initial cancel in same session must preserve HB");
        } finally {
            RewindHooks.STALE_READS_ACTIVE = false;
        }
    }

    // -------------------------------------------------------------------------
    // 5. X-JVM-05: Exceptional drainTo() must still signal notFull when elements were removed
    // -------------------------------------------------------------------------

    private static final class ThrowOnNthAddCollection<E> extends AbstractCollection<E> {
        private final List<E> delegate = new ArrayList<>();
        private final int failAtCall;
        private int addCalls = 0;

        ThrowOnNthAddCollection(int failAtCall) {
            this.failAtCall = failAtCall;
        }

        @Override
        public boolean add(E e) {
            addCalls++;
            if (addCalls == failAtCall) {
                throw new IllegalStateException("Injected destination add failure at call " + addCalls);
            }
            return delegate.add(e);
        }

        @Override
        public Iterator<E> iterator() {
            return delegate.iterator();
        }

        @Override
        public int size() {
            return delegate.size();
        }
    }

    @Test
    void exceptionalDrainToWakesBlockedProducers(@TempDir Path dir) throws Throwable {
        for (int kind = 0; kind < 3; kind++) {
            final int queueKind = kind;
            for (int failAt = 1; failAt <= 2; failAt++) {
                final int failCall = failAt;
                for (long seed = 1L; seed <= 3L; seed++) {
                    final long runSeed = seed;
                    Path runDir = dir.resolve("x05-k" + queueKind + "-f" + failCall + "-s" + seed);
                    RewindScheduler.SessionResult res = runSession(baseConfig(runDir, seed), sched -> {
                        BlockingQueue<String> q;
                        if (queueKind == 0) {
                            q = new RewindArrayBlockingQueue<>(2);
                        } else if (queueKind == 1) {
                            q = new RewindLinkedBlockingQueue<>(2);
                        } else {
                            q = new RewindLinkedBlockingDeque<>(2);
                        }
                        q.put("first");
                        q.put("second");
                        assertEquals(0, q.remainingCapacity());

                        AtomicBoolean producerDone = new AtomicBoolean(false);
                        RewindThread producer = spawn("x05-prod", () -> {
                            q.put("third");
                            producerDone.set(true);
                        });
                        for (int i = 0; i < 4; i++) {
                            RewindHooks.threadYield("X05.java", 1);
                        }
                        assertFalse(producerDone.get());

                        ThrowOnNthAddCollection<String> dest = new ThrowOnNthAddCollection<>(failCall);
                        assertThrows(IllegalStateException.class, () -> q.drainTo(dest));

                        // At least `failCall` elements were polled from q before dest threw!
                        assertEquals(2 - failCall, q.size() - (producerDone.get() ? 1 : 0));
                        RewindHooks.threadJoin(producer, "X05.java", 2);
                        assertTrue(producerDone.get(), "Blocked producer was stranded after drainTo threw");
                        assertTrue(q.contains("third"));
                    });
                    assertEquals("pass", res.status,
                            () -> "kind=" + queueKind + " failAt=" + failCall + " seed=" + runSeed + ": " + describe(res));
                }
            }
        }
    }

    // -------------------------------------------------------------------------
    // 6. X-JVM-06: Deque iterator() & descendingIterator() remove() updates backing deque
    // -------------------------------------------------------------------------

    @Test
    void dequeIteratorAndDescendingIteratorRemoveUpdatesBackingDequeAndWakesProducer(@TempDir Path dir)
            throws Throwable {
        // (a) Forward iterator.remove() & descendingIterator.remove() wake blocked producers
        for (long seed = 1L; seed <= 4L; seed++) {
            final long runSeed = seed;
            RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("x06-a-" + seed), seed), sched -> {
                RewindLinkedBlockingDeque<String> dq = new RewindLinkedBlockingDeque<>(2);
                dq.put("a");
                dq.put("b");

                AtomicBoolean p1Done = new AtomicBoolean(false);
                RewindThread p1 = spawn("x06-p1", () -> {
                    dq.put("c");
                    p1Done.set(true);
                });
                for (int i = 0; i < 4; i++) {
                    RewindHooks.threadYield("X06.java", 1);
                }

                Iterator<String> fwd = dq.iterator();
                assertThrows(IllegalStateException.class, fwd::remove);
                assertEquals("a", fwd.next());
                fwd.remove();
                assertThrows(IllegalStateException.class, fwd::remove);
                assertFalse(dq.contains("a"));

                RewindHooks.threadJoin(p1, "X06.java", 2);
                assertTrue(p1Done.get(), "Producer blocked after forward iterator.remove()");
                assertEquals(Arrays.asList("b", "c"), new ArrayList<>(dq));

                // Now descendingIterator.remove()
                AtomicBoolean p2Done = new AtomicBoolean(false);
                RewindThread p2 = spawn("x06-p2", () -> {
                    dq.put("d");
                    p2Done.set(true);
                });
                for (int i = 0; i < 4; i++) {
                    RewindHooks.threadYield("X06.java", 3);
                }

                Iterator<String> desc = dq.descendingIterator();
                assertThrows(IllegalStateException.class, desc::remove);
                assertEquals("c", desc.next());
                desc.remove();
                assertThrows(IllegalStateException.class, desc::remove);
                assertFalse(dq.contains("c"));

                RewindHooks.threadJoin(p2, "X06.java", 4);
                assertTrue(p2Done.get(), "Producer blocked after descendingIterator.remove()");
                assertEquals(Arrays.asList("b", "d"), new ArrayList<>(dq));

                // (b) Duplicate object identity removes from the matching end
                RewindLinkedBlockingDeque<String> dupDq = new RewindLinkedBlockingDeque<>(5);
                String dup = new String("dup");
                String mid = "mid";
                dupDq.addLast(dup);
                dupDq.addLast(mid);
                dupDq.addLast(dup);

                Iterator<String> dIt = dupDq.descendingIterator();
                assertSame(dup, dIt.next());
                dIt.remove();
                assertEquals(2, dupDq.size());
                assertSame(dup, dupDq.peekFirst());
                assertSame(mid, dupDq.peekLast());

                dupDq.addLast(dup);
                Iterator<String> fIt = dupDq.iterator();
                assertSame(dup, fIt.next());
                fIt.remove();
                assertEquals(2, dupDq.size());
                assertSame(mid, dupDq.peekFirst());
                assertSame(dup, dupDq.peekLast());
            });
            assertEquals("pass", res.status, () -> "seed " + runSeed + ": " + describe(res));
        }

        // (c) ElementHb publication preserved after iterator().remove()
        Path classesDir = dir.resolve("classes-x06");
        String src = ""
                + "package wavex.x06;\n"
                + "public class DqItem {\n"
                + "    public int payload = 0;\n"
                + "    public void set(int v) { payload = v; }\n"
                + "    public int get() { return payload; }\n"
                + "}\n";
        compileSources(classesDir, Map.of("wavex/x06/DqItem.java", src));
        ClassLoader loader = loadTransformedClasses(
                classesDir, new String[]{"wavex/x06/DqItem"}, "full", false, true);
        Class<?> itemCls = Class.forName("wavex.x06.DqItem", true, loader);

        Path hbDir = dir.resolve("x06-hb");
        RewindScheduler.SessionConfig hbCfg = baseConfig(hbDir, 1L);
        hbCfg.detectRaces = true;
        hbCfg.staleReads = true;
        RewindHooks.STALE_READS_ACTIVE = true;
        try {
            RewindScheduler.SessionResult res = runSession(hbCfg, sched -> {
                RewindLinkedBlockingDeque<Object> dq = new RewindLinkedBlockingDeque<>(4);
                RewindThread prod = spawn("x06-hb-prod", () -> {
                    Object a = itemCls.getConstructor().newInstance();
                    itemCls.getMethod("set", int.class).invoke(a, 11);
                    Object b = itemCls.getConstructor().newInstance();
                    itemCls.getMethod("set", int.class).invoke(b, 22);
                    dq.put(a);
                    dq.put(b);
                });
                RewindHooks.threadJoin(prod, "X06Hb.java", 1);
                Iterator<Object> it = dq.iterator();
                Object first = it.next();
                assertEquals(11, (Integer) itemCls.getMethod("get").invoke(first));
                it.remove();
                Object remaining = dq.take();
                assertEquals(22, (Integer) itemCls.getMethod("get").invoke(remaining));
                assertEquals(0, dq.size());
            });
            assertEquals("pass", res.status, () -> describe(res));
            assertFalse(hasDataRaceOn(readEvents(hbDir), "DqItem#payload"));
        } finally {
            RewindHooks.STALE_READS_ACTIVE = false;
        }
    }

    // -------------------------------------------------------------------------
    // 7. X-JVM-07: Fair RewindSemaphore wakes eligible zero-permit waiters on cleanup
    // -------------------------------------------------------------------------

    private static final class ProbeSemaphore extends RewindSemaphore {
        ProbeSemaphore(int permits, boolean fair) {
            super(permits, fair);
        }

        void shrinkPermits(int reduction) {
            reducePermits(reduction);
        }

        List<Thread> queued() {
            return new ArrayList<>(getQueuedThreads());
        }
    }

    @Test
    void fairSemaphoreWakesEligibleZeroPermitWaitersOnTimeoutAndCancel(@TempDir Path dir) throws Throwable {
        for (long seed = 1L; seed <= 8L; seed++) {
            final long runSeed = seed;
            RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("x07-s" + seed), seed), sched -> {
                // (a) 1-permit waiter times out leaving 0 permits: multiple queued 0-permit waiters must wake!
                ProbeSemaphore semA = new ProbeSemaphore(0, true);
                AtomicBoolean w1TimedOut = new AtomicBoolean(false);
                RewindThread w1 = spawn("x07-w1", () -> {
                    boolean ok = semA.tryAcquire(1, 3L, TimeUnit.MILLISECONDS);
                    assertFalse(ok);
                    w1TimedOut.set(true);
                });
                while (!semA.queued().contains(w1) && !w1TimedOut.get()) {
                    RewindHooks.threadYield("X07.java", 1);
                }

                AtomicBoolean w2Got = new AtomicBoolean(false);
                RewindThread w2 = spawn("x07-w2", () -> {
                    semA.acquire(0);
                    w2Got.set(true);
                });
                while (!semA.queued().contains(w2) && !w2Got.get()) {
                    RewindHooks.threadYield("X07.java", 2);
                }

                AtomicBoolean w3Got = new AtomicBoolean(false);
                RewindThread w3 = spawn("x07-w3", () -> {
                    assertTrue(semA.tryAcquire(0, 100L, TimeUnit.MILLISECONDS));
                    w3Got.set(true);
                });

                RewindHooks.threadJoin(w1, "X07.java", 3);
                assertTrue(w1TimedOut.get());
                RewindHooks.threadJoin(w2, "X07.java", 4);
                RewindHooks.threadJoin(w3, "X07.java", 5);
                assertTrue(w2Got.get(), "Zero-permit waiter w2 was stranded after w1 timed out");
                assertTrue(w3Got.get(), "Zero-permit waiter w3 was stranded after w2 completed");
                assertEquals(0, semA.availablePermits());

                // (b) 1-permit waiter interrupted leaving 0 permits: acquireUninterruptibly(0) waiter must wake!
                ProbeSemaphore semB = new ProbeSemaphore(0, true);
                AtomicBoolean b1Interrupted = new AtomicBoolean(false);
                RewindThread b1 = spawn("x07-b1", () -> {
                    try {
                        semB.acquire(1);
                        fail("Expected InterruptedException");
                    } catch (InterruptedException expected) {
                        b1Interrupted.set(true);
                    }
                });
                while (!semB.queued().contains(b1)) {
                    RewindHooks.threadYield("X07.java", 6);
                }

                AtomicBoolean b2Got = new AtomicBoolean(false);
                RewindThread b2 = spawn("x07-b2", () -> {
                    semB.acquireUninterruptibly(0);
                    b2Got.set(true);
                });
                while (!semB.queued().contains(b2)) {
                    RewindHooks.threadYield("X07.java", 7);
                }

                RewindHooks.threadInterrupt(b1);
                RewindHooks.threadJoin(b1, "X07.java", 8);
                assertTrue(b1Interrupted.get());
                RewindHooks.threadJoin(b2, "X07.java", 9);
                assertTrue(b2Got.get(), "Zero-permit waiter b2 was stranded after b1 was cancelled");

                // (c) Negative permits (-1): timed-out head does NOT prematurely wake 0-permit waiter until release(1)
                ProbeSemaphore semC = new ProbeSemaphore(0, true);
                semC.shrinkPermits(1);
                assertEquals(-1, semC.availablePermits());

                AtomicBoolean c1TimedOut = new AtomicBoolean(false);
                RewindThread c1 = spawn("x07-c1", () -> {
                    assertFalse(semC.tryAcquire(1, 2L, TimeUnit.MILLISECONDS));
                    c1TimedOut.set(true);
                });
                while (!semC.queued().contains(c1) && !c1TimedOut.get()) {
                    RewindHooks.threadYield("X07.java", 10);
                }

                AtomicBoolean c2Got = new AtomicBoolean(false);
                RewindThread c2 = spawn("x07-c2", () -> {
                    semC.acquire(0);
                    c2Got.set(true);
                });
                RewindHooks.threadJoin(c1, "X07.java", 11);
                assertTrue(c1TimedOut.get());
                for (int i = 0; i < 4; i++) {
                    RewindHooks.threadYield("X07.java", 12);
                }
                assertFalse(c2Got.get(), "0-permit waiter must stay blocked while availablePermits == -1");
                semC.release(1);
                RewindHooks.threadJoin(c2, "X07.java", 13);
                assertTrue(c2Got.get());
                assertEquals(0, semC.availablePermits());
            });
            assertEquals("pass", res.status, () -> "seed " + runSeed + ": " + describe(res));
        }
    }
}
