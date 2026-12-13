package dev.rewind.rt;

import dev.rewind.rt.EventLog.CanonicalEvent;
import dev.rewind.rt.EventLog.EventKind;
import dev.rewind.rt.RewindScheduler.Mode;
import dev.rewind.rt.RewindScheduler.SessionConfig;
import dev.rewind.rt.RewindScheduler.SessionResult;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;

import java.io.Closeable;
import java.io.IOException;
import java.io.UncheckedIOException;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.net.SocketAddress;
import java.nio.ByteBuffer;
import java.nio.channels.SelectionKey;
import java.nio.channels.Selector;
import java.nio.channels.ServerSocketChannel;
import java.nio.channels.SocketChannel;
import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Collections;
import java.util.Iterator;
import java.util.List;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertTrue;

/**
 * Runtime tests for cooperative NIO SocketChannel / ServerSocketChannel / Selector scheduling,
 * virtual timeouts, single-generation wakeup consumption, Consumer callback lock safety,
 * deadlock detection, and unmanaged-blocking abort cancellation.
 */
@Timeout(value = 60, threadMode = Timeout.ThreadMode.SEPARATE_THREAD)
public class NioCooperativeReactorRtTest {

    private static final String SRC = "NioCooperativeReactorRtTest.java";

    @FunctionalInterface
    private interface SessionBody {
        void run(RewindScheduler sched) throws Exception;
    }

    private static SessionResult runSession(SessionConfig cfg, SessionBody body) throws Exception {
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            body.run(sched);
        } catch (Throwable t) {
            err = t;
        }
        return sched.endSession(err);
    }

    private static SessionConfig baseConfig(Path runDir, long seed) {
        SessionConfig cfg = new SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = seed;
        return cfg;
    }

    private static SessionConfig replayConfig(Path runDir, SessionConfig orig) {
        SessionConfig replay = new SessionConfig();
        replay.runDir = runDir;
        replay.mode = Mode.REPLAY;
        replay.seed = orig.seed;
        replay.strategy = orig.strategy;
        replay.depth = orig.depth;
        replay.timeoutVirtualNs = orig.timeoutVirtualNs;
        replay.stepCostNs = orig.stepCostNs;
        replay.maxSteps = orig.maxSteps;
        replay.parentSchedulePath = orig.runDir.resolve("schedule.bin");
        replay.parentEventsPath = orig.runDir.resolve("events.jsonl");
        return replay;
    }

    private static String describe(SessionResult r) {
        return r.status + " steps=" + r.steps + " vt=" + r.virtualTimeNs
                + (r.failure != null ? " failure=" + r.failure.kind + ": " + r.failure.message : "");
    }

    private static void assertZeroUnmanagedEvents(Path runDir) throws Exception {
        int unmanaged = 0;
        for (CanonicalEvent ev : EventLog.readAll(runDir.resolve("events.jsonl"))) {
            if (ev.kind == EventKind.UNMANAGED) {
                unmanaged++;
            }
        }
        assertEquals(0, unmanaged, "expected zero UNMANAGED events in " + runDir.resolve("events.jsonl"));
    }

    private static void closeQuietly(Closeable c) {
        if (c != null) {
            try {
                c.close();
            } catch (IOException ignored) {
            }
        }
    }

    private static void closeAllQuietly(List<Closeable> resources) {
        synchronized (resources) {
            for (int i = resources.size() - 1; i >= 0; i--) {
                closeQuietly(resources.get(i));
            }
        }
    }

    private static void writeFully(SocketChannel ch, byte[] bytes, int line) throws IOException {
        ByteBuffer buf = ByteBuffer.wrap(bytes);
        while (buf.hasRemaining()) {
            int n = RewindHooks.socketChannelWrite(ch, buf, SRC, line);
            if (n == 0) {
                RewindHooks.threadYield(SRC, line);
            }
        }
    }

    private static byte[] readExact(SocketChannel ch, int expectedLen, int line) throws IOException {
        ByteBuffer buf = ByteBuffer.allocate(expectedLen);
        while (buf.hasRemaining()) {
            int n = RewindHooks.socketChannelRead(ch, buf, SRC, line);
            if (n < 0) {
                break;
            }
            if (n == 0) {
                RewindHooks.threadYield(SRC, line);
            }
        }
        buf.flip();
        byte[] out = new byte[buf.remaining()];
        buf.get(out);
        return out;
    }

    // ---- 1. Blocking SocketChannel echo determinism and replay across seeds ----

    private static SessionResult runBlockingEchoOnce(Path runDir, SessionConfig cfg) throws Exception {
        List<Closeable> cleanup = Collections.synchronizedList(new ArrayList<>());
        try {
            return runSession(cfg, sched -> {
                byte[] payload = "hello\n".getBytes(StandardCharsets.UTF_8);
                ServerSocketChannel ssc = ServerSocketChannel.open();
                cleanup.add(ssc);
                RewindHooks.serverSocketChannelBind(
                        ssc, new InetSocketAddress(InetAddress.getLoopbackAddress(), 0), SRC, 151);
                SocketAddress addr = ssc.getLocalAddress();

                RewindThread server = new RewindThread(() -> {
                    SocketChannel accepted = null;
                    try {
                        accepted = RewindHooks.serverSocketChannelAccept(ssc, SRC, 158);
                        cleanup.add(accepted);
                        byte[] received = readExact(accepted, payload.length, 160);
                        assertEquals("hello\n", new String(received, StandardCharsets.UTF_8));
                        writeFully(accepted, received, 162);
                    } catch (IOException e) {
                        throw new UncheckedIOException(e);
                    } finally {
                        if (accepted != null) {
                            try {
                                RewindHooks.channelClose(accepted);
                            } catch (IOException ignored) {
                            }
                        }
                    }
                }, "blocking-echo-server");
                server.start();

                SocketChannel client = SocketChannel.open();
                cleanup.add(client);
                try {
                    RewindHooks.socketChannelConnect(client, addr, SRC, 178);
                    writeFully(client, payload, 179);
                    byte[] echoed = readExact(client, payload.length, 180);
                    assertEquals("hello\n", new String(echoed, StandardCharsets.UTF_8));
                } finally {
                    RewindHooks.channelClose(client);
                    RewindHooks.threadJoin(server, SRC, 184);
                    RewindHooks.channelClose(ssc);
                }
            });
        } finally {
            closeAllQuietly(cleanup);
        }
    }

    @Test
    void blockingSocketChannelEchoDeterministicAndReplayableAcrossSeeds(@TempDir Path dir) throws Exception {
        SessionConfig seed1Cfg = null;
        SessionResult seed1Res = null;

        for (long seed = 1L; seed <= 15L; seed++) {
            Path runDir1 = dir.resolve("seed-" + seed + "-run1");
            SessionConfig cfg1 = baseConfig(runDir1, seed);
            SessionResult res1 = runBlockingEchoOnce(runDir1, cfg1);
            final long s = seed;
            assertEquals("pass", res1.status, () -> "seed " + s + " run1: " + describe(res1));
            assertZeroUnmanagedEvents(runDir1);

            Path runDir2 = dir.resolve("seed-" + seed + "-run2");
            SessionConfig cfg2 = baseConfig(runDir2, seed);
            SessionResult res2 = runBlockingEchoOnce(runDir2, cfg2);
            assertEquals("pass", res2.status, () -> "seed " + s + " run2: " + describe(res2));
            assertZeroUnmanagedEvents(runDir2);

            assertEquals(res1.steps, res2.steps, "seed " + seed + " steps must be deterministic");
            assertEquals(res1.eventHash, res2.eventHash, "seed " + seed + " eventHash must be deterministic");

            if (seed == 1L) {
                seed1Cfg = cfg1;
                seed1Res = res1;
            }
        }

        assertNotNull(seed1Cfg);
        assertNotNull(seed1Res);
        Path replayDir = dir.resolve("seed-1-replay");
        SessionResult replayRes = runBlockingEchoOnce(replayDir, replayConfig(replayDir, seed1Cfg));
        assertEquals("pass", replayRes.status, () -> "seed 1 replay: " + describe(replayRes));
        assertEquals(seed1Res.steps, replayRes.steps, "replay steps must match seed 1");
        assertEquals(seed1Res.eventHash, replayRes.eventHash, "replay eventHash must match seed 1");
    }

    // ---- 2. Mutual blocking read deadlock ----

    @Test
    void blockingSocketChannelMutualReadDeadlockDetectedPromptly(@TempDir Path dir) throws Exception {
        SessionConfig cfg = baseConfig(dir.resolve("mutual-read-deadlock"), 1L);
        List<Closeable> cleanup = Collections.synchronizedList(new ArrayList<>());
        AtomicReference<RewindThread> serverRef = new AtomicReference<>();

        long startNs = System.nanoTime();
        SessionResult res;
        try {
            res = runSession(cfg, sched -> {
                ServerSocketChannel ssc = ServerSocketChannel.open();
                cleanup.add(ssc);
                RewindHooks.serverSocketChannelBind(
                        ssc, new InetSocketAddress(InetAddress.getLoopbackAddress(), 0), SRC, 240);
                SocketAddress addr = ssc.getLocalAddress();

                RewindThread server = new RewindThread(() -> {
                    SocketChannel accepted = null;
                    try {
                        accepted = RewindHooks.serverSocketChannelAccept(ssc, SRC, 247);
                        cleanup.add(accepted);
                        ByteBuffer buf = ByteBuffer.allocate(16);
                        RewindHooks.socketChannelRead(accepted, buf, SRC, 250);
                    } catch (IOException ignored) {
                    } finally {
                        closeQuietly(accepted);
                    }
                }, "mutual-read-server");
                serverRef.set(server);
                server.start();

                SocketChannel client = SocketChannel.open();
                cleanup.add(client);
                RewindHooks.socketChannelConnect(client, addr, SRC, 261);
                ByteBuffer buf = ByteBuffer.allocate(16);
                RewindHooks.socketChannelRead(client, buf, SRC, 263);
            });
        } finally {
            RewindThread server = serverRef.get();
            if (server != null) {
                server.join(5_000L);
            }
            closeAllQuietly(cleanup);
        }
        long elapsedMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - startNs);

        assertEquals("deadlock", res.status, describe(res));
        assertTrue(elapsedMs < 5_000L, "deadlock must be detected promptly (< 5s), took " + elapsedMs + "ms");
    }

    // ---- 3. Selector echo server + wakeup generation + single-thread virtual timeout + Consumer lock ----

    private static SessionResult runSelectorEchoOnce(SessionConfig cfg) throws Exception {
        List<Closeable> cleanup = Collections.synchronizedList(new ArrayList<>());
        AtomicReference<RewindThread> loopRef = new AtomicReference<>();
        try {
            return runSession(cfg, sched -> {
                byte[] payload = "hello\n".getBytes(StandardCharsets.UTF_8);
                ServerSocketChannel ssc = ServerSocketChannel.open();
                cleanup.add(ssc);
                RewindHooks.serverSocketChannelBind(
                        ssc, new InetSocketAddress(InetAddress.getLoopbackAddress(), 0), SRC, 289);
                ssc.configureBlocking(false);
                Selector sel = Selector.open();
                cleanup.add(sel);
                ssc.register(sel, SelectionKey.OP_ACCEPT);
                SocketAddress addr = ssc.getLocalAddress();

                AtomicBoolean running = new AtomicBoolean(true);
                RewindThread loopThread = new RewindThread(() -> {
                    try {
                        while (running.get()) {
                            int ready = RewindHooks.selectorSelect(sel, SRC, 301);
                            if (!running.get()) {
                                break;
                            }
                            if (ready <= 0) {
                                continue;
                            }
                            Iterator<SelectionKey> it = sel.selectedKeys().iterator();
                            while (it.hasNext()) {
                                SelectionKey key = it.next();
                                it.remove();
                                if (!key.isValid()) {
                                    continue;
                                }
                                if (key.isAcceptable()) {
                                    SocketChannel accepted = RewindHooks.serverSocketChannelAccept(ssc, SRC, 315);
                                    if (accepted != null) {
                                        cleanup.add(accepted);
                                        accepted.configureBlocking(false);
                                        accepted.register(sel, SelectionKey.OP_READ, ByteBuffer.allocate(64));
                                    }
                                } else if (key.isReadable()) {
                                    SocketChannel ch = (SocketChannel) key.channel();
                                    ByteBuffer buf = (ByteBuffer) key.attachment();
                                    int n = RewindHooks.socketChannelRead(ch, buf, SRC, 324);
                                    if (n < 0) {
                                        key.cancel();
                                        RewindHooks.channelClose(ch);
                                    } else if (n > 0) {
                                        buf.flip();
                                        while (buf.hasRemaining()) {
                                            int w = RewindHooks.socketChannelWrite(ch, buf, SRC, 332);
                                            if (w == 0) {
                                                RewindHooks.threadYield(SRC, 334);
                                            }
                                        }
                                        buf.clear();
                                    }
                                }
                            }
                        }
                    } catch (IOException e) {
                        throw new UncheckedIOException(e);
                    }
                }, "selector-echo-loop");
                loopRef.set(loopThread);
                loopThread.start();

                SocketChannel client = SocketChannel.open();
                cleanup.add(client);
                try {
                    RewindHooks.socketChannelConnect(client, addr, SRC, 350);
                    writeFully(client, payload, 351);
                    byte[] echoed = readExact(client, payload.length, 352);
                    assertEquals("hello\n", new String(echoed, StandardCharsets.UTF_8));
                } finally {
                    running.set(false);
                    RewindHooks.selectorWakeup(sel);
                    RewindHooks.threadJoin(loopThread, SRC, 357);
                    RewindHooks.channelClose(client);
                    sel.close();
                    RewindHooks.channelClose(ssc);
                }
            });
        } finally {
            RewindThread loopThread = loopRef.get();
            if (loopThread != null && loopThread.isAlive()) {
                loopThread.join(5_000L);
            }
            closeAllQuietly(cleanup);
        }
    }

    @Test
    void selectorEchoServerWithBlockingChannelClientAndWakeupSemantics(@TempDir Path dir) throws Exception {
        // (a) Non-blocking Selector echo server + blocking SocketChannel client across 10 seeds + replay on seed 1
        SessionConfig seed1Cfg = null;
        SessionResult seed1Res = null;
        for (long seed = 1L; seed <= 10L; seed++) {
            Path runDir = dir.resolve("selector-echo-seed-" + seed);
            SessionConfig cfg = baseConfig(runDir, seed);
            SessionResult res = runSelectorEchoOnce(cfg);
            final long s = seed;
            assertEquals("pass", res.status, () -> "selector echo seed " + s + ": " + describe(res));
            assertZeroUnmanagedEvents(runDir);
            if (seed == 1L) {
                seed1Cfg = cfg;
                seed1Res = res;
            }
        }
        assertNotNull(seed1Cfg);
        assertNotNull(seed1Res);
        Path replayDir = dir.resolve("selector-echo-seed-1-replay");
        SessionResult replayRes = runSelectorEchoOnce(replayConfig(replayDir, seed1Cfg));
        assertEquals("pass", replayRes.status, () -> "selector echo replay: " + describe(replayRes));
        assertEquals(seed1Res.steps, replayRes.steps, "selector echo replay steps must match");
        assertEquals(seed1Res.eventHash, replayRes.eventHash, "selector echo replay eventHash must match");

        // (b) NET-09: single wakeup generation consumed by selectNow; subsequent select(50) blocks virtually
        List<Closeable> net09Cleanup = new ArrayList<>();
        try {
            SessionConfig net09Cfg = baseConfig(dir.resolve("net09-wakeup"), 1L);
            SessionResult net09Res = runSession(net09Cfg, sched -> {
                ServerSocketChannel ssc = ServerSocketChannel.open();
                net09Cleanup.add(ssc);
                RewindHooks.serverSocketChannelBind(
                        ssc, new InetSocketAddress(InetAddress.getLoopbackAddress(), 0), SRC, 403);
                ssc.configureBlocking(false);
                Selector sel = Selector.open();
                net09Cleanup.add(sel);
                ssc.register(sel, SelectionKey.OP_ACCEPT);
                try {
                    RewindHooks.selectorWakeup(sel);
                    int n1 = RewindHooks.selectorSelectNow(sel, SRC, 410);
                    assertEquals(0, n1);

                    long vtBefore = sched.getVirtualTimeNs();
                    int n2 = RewindHooks.selectorSelect(sel, 50L, SRC, 414);
                    long vtAfter = sched.getVirtualTimeNs();
                    assertEquals(0, n2);
                    assertTrue(vtAfter >= 50_000_000L,
                            "second select(50) must block virtually for >= 50ms, got vt=" + vtAfter);
                    assertTrue(vtAfter - vtBefore >= 50_000_000L,
                            "virtual time delta must be >= 50ms, got " + (vtAfter - vtBefore));
                } finally {
                    sel.close();
                    RewindHooks.channelClose(ssc);
                }
            });
            assertEquals("pass", net09Res.status, describe(net09Res));
        } finally {
            closeAllQuietly(net09Cleanup);
        }

        // (c) NET-08: single-thread select(250) virtual timeout with liveThreadCount == 1
        List<Closeable> net08Cleanup = new ArrayList<>();
        try {
            SessionConfig net08Cfg = baseConfig(dir.resolve("net08-single-thread"), 1L);
            SessionResult net08Res = runSession(net08Cfg, sched -> {
                ServerSocketChannel ssc = ServerSocketChannel.open();
                net08Cleanup.add(ssc);
                RewindHooks.serverSocketChannelBind(
                        ssc, new InetSocketAddress(InetAddress.getLoopbackAddress(), 0), SRC, 439);
                ssc.configureBlocking(false);
                Selector sel = Selector.open();
                net08Cleanup.add(sel);
                ssc.register(sel, SelectionKey.OP_ACCEPT);
                try {
                    long startNs = System.nanoTime();
                    int n = RewindHooks.selectorSelect(sel, 250L, SRC, 447);
                    long wallMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - startNs);
                    long vt = sched.getVirtualTimeNs();

                    assertEquals(0, n);
                    assertTrue(vt >= 250_000_000L,
                            "single-thread select(250) must advance virtual time >= 250ms, got " + vt);
                    assertTrue(wallMs < 200L,
                            "single-thread select(250) must complete virtually without 250ms wall sleep, took "
                                    + wallMs + "ms");
                } finally {
                    sel.close();
                    RewindHooks.channelClose(ssc);
                }
            });
            assertEquals("pass", net08Res.status, describe(net08Res));
        } finally {
            closeAllQuietly(net08Cleanup);
        }

        // (d) NET-10: select(Consumer) callback acquires RewindReentrantLock held by another managed thread
        List<Closeable> net10Cleanup = new ArrayList<>();
        try {
            SessionConfig net10Cfg = baseConfig(dir.resolve("net10-consumer-lock"), 1L);
            SessionResult net10Res = runSession(net10Cfg, sched -> {
                RewindReentrantLock lock = new RewindReentrantLock();
                RewindCountDownLatch t1Holding = new RewindCountDownLatch(1);

                ServerSocketChannel ssc = ServerSocketChannel.open();
                net10Cleanup.add(ssc);
                RewindHooks.serverSocketChannelBind(
                        ssc, new InetSocketAddress(InetAddress.getLoopbackAddress(), 0), SRC, 478);
                SocketAddress addr = ssc.getLocalAddress();

                SocketChannel client = SocketChannel.open();
                net10Cleanup.add(client);
                RewindHooks.socketChannelConnect(client, addr, SRC, 484);

                SocketChannel accepted = RewindHooks.serverSocketChannelAccept(ssc, SRC, 486);
                net10Cleanup.add(accepted);
                accepted.configureBlocking(false);

                Selector sel = Selector.open();
                net10Cleanup.add(sel);
                accepted.register(sel, SelectionKey.OP_READ);

                writeFully(client, "ping\n".getBytes(StandardCharsets.UTF_8), 493);

                RewindThread t1 = new RewindThread(() -> {
                    lock.lock();
                    try {
                        t1Holding.countDown();
                        RewindHooks.threadYield(SRC, 499);
                    } finally {
                        lock.unlock();
                    }
                }, "lock-holder");

                try {
                    t1.start();
                    t1Holding.await();

                    AtomicInteger handled = new AtomicInteger(0);
                    int selected = RewindHooks.selectorSelect(sel, key -> {
                        lock.lock();
                        try {
                            if (key.isReadable()) {
                                ByteBuffer buf = ByteBuffer.allocate(16);
                                try {
                                    int r = RewindHooks.socketChannelRead((SocketChannel) key.channel(), buf, SRC, 515);
                                    if (r > 0) {
                                        handled.incrementAndGet();
                                    }
                                } catch (IOException e) {
                                    throw new UncheckedIOException(e);
                                }
                            }
                        } finally {
                            lock.unlock();
                        }
                    }, SRC, 526);

                    RewindHooks.threadJoin(t1, SRC, 528);
                    assertTrue(selected >= 1, "selector must report ready key");
                    assertEquals(1, handled.get(), "Consumer callback must acquire lock and read payload");
                } finally {
                    sel.close();
                    RewindHooks.channelClose(accepted);
                    RewindHooks.channelClose(client);
                    RewindHooks.channelClose(ssc);
                }
            });
            assertEquals("pass", net10Res.status, describe(net10Res));
        } finally {
            closeAllQuietly(net10Cleanup);
        }
    }

    // ---- 4. Idle selector + blocked main detects deadlock promptly ----

    @Test
    void idleSelectorWithBlockedMainReportsDeadlockPromptly(@TempDir Path dir) throws Exception {
        SessionConfig cfg = baseConfig(dir.resolve("idle-selector-deadlock"), 1L);
        List<Closeable> cleanup = Collections.synchronizedList(new ArrayList<>());
        AtomicReference<RewindThread> selectRef = new AtomicReference<>();

        long startNs = System.nanoTime();
        SessionResult res;
        try {
            res = runSession(cfg, sched -> {
                ServerSocketChannel ssc = ServerSocketChannel.open();
                cleanup.add(ssc);
                RewindHooks.serverSocketChannelBind(
                        ssc, new InetSocketAddress(InetAddress.getLoopbackAddress(), 0), SRC, 560);
                ssc.configureBlocking(false);

                Selector sel = Selector.open();
                cleanup.add(sel);
                ssc.register(sel, SelectionKey.OP_ACCEPT);

                RewindThread selectThread = new RewindThread(() -> {
                    try {
                        RewindHooks.selectorSelect(sel, SRC, 569);
                    } catch (IOException ignored) {
                    }
                }, "idle-selector-thread");
                selectRef.set(selectThread);
                selectThread.start();

                new RewindCountDownLatch(1).await();
            });
        } finally {
            RewindThread selectThread = selectRef.get();
            if (selectThread != null) {
                selectThread.join(5_000L);
            }
            closeAllQuietly(cleanup);
        }
        long elapsedMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - startNs);

        assertEquals("deadlock", res.status, describe(res));
        assertTrue(elapsedMs < 5_000L, "idle selector deadlock must finish promptly (< 5s), took " + elapsedMs + "ms");
    }

    // ---- 5. F-NET-02: unmanaged blocking abort closes registered ioCancel / reactor handle promptly ----

    @Test
    void unmanagedBlockingAbortClosesRegisteredIoCancelAndReturnsPromptly(@TempDir Path dir) throws Exception {
        ServerSocket externalServer = new ServerSocket(0, 1, InetAddress.getLoopbackAddress());
        AtomicReference<Socket> acceptedByExternal = new AtomicReference<>();
        Thread externalThread = new Thread(() -> {
            try {
                Socket accepted = externalServer.accept();
                acceptedByExternal.set(accepted);
            } catch (IOException ignored) {
            }
        }, "silent-external-server");
        externalThread.setDaemon(true);
        externalThread.start();

        AtomicReference<Socket> clientSockRef = new AtomicReference<>();
        SessionConfig cfg = baseConfig(dir.resolve("unmanaged-blocking-abort"), 1L);
        cfg.unmanagedBlockMs = 150L;
        cfg.haltOnUnwindTimeout = false;
        cfg.abortUnwindMs = 1_500L;

        long startNs = System.nanoTime();
        SessionResult res;
        try {
            res = runSession(cfg, sched -> {
                Socket sock = new Socket();
                clientSockRef.set(sock);
                RewindHooks.threadSleep(1L, SRC, 629);
                sock.connect(externalServer.getLocalSocketAddress());
                RewindIoReactor.onConnected(sock);
                Object cancelToken = sched.registerIoCancel(sock);
                try {
                    // Raw InputStream.read() bypasses cooperative streams so native SocketDispatcher.read0 blocks.
                    sock.getInputStream().read();
                } finally {
                    sched.unregisterIoCancel(cancelToken);
                }
            });
        } finally {
            Thread.interrupted();
            closeQuietly(clientSockRef.get());
            closeQuietly(acceptedByExternal.get());
            closeQuietly(externalServer);
            externalThread.join(2_000L);
        }
        long elapsedMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - startNs);

        assertEquals("unmanaged_error", res.status, describe(res));
        assertNotNull(res.failure, "expected failure info on unmanaged_error");
        assertEquals("unmanaged_blocking", res.failure.kind, describe(res));
        assertTrue(elapsedMs < 5_000L,
                "unmanaged_blocking abort must close registered ioCancel and return promptly (< 5s), took "
                        + elapsedMs + "ms");
    }
}
