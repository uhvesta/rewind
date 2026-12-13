package dev.rewind.rt;

import dev.rewind.agent.RewindClassTransformer;
import dev.rewind.agent.RewindRunner;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import java.io.IOException;
import java.io.InputStream;
import java.lang.reflect.InvocationTargetException;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.net.SocketTimeoutException;
import java.nio.channels.ServerSocketChannel;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.concurrent.TimeUnit;

import static org.junit.jupiter.api.Assertions.*;

class ExternalBoundaryTest {

    private static final String TARGET_CLASS = "dev.rewind.testtarget.ExternalIoTarget";

    private static Class<?> loadTransformedTarget() throws Exception {
        RewindClassTransformer transformer = new RewindClassTransformer();
        String resource = TARGET_CLASS.replace('.', '/') + ".class";
        byte[] raw;
        try (InputStream in = ExternalBoundaryTest.class.getClassLoader().getResourceAsStream(resource)) {
            assertNotNull(in, "Missing test target class bytes: " + resource);
            raw = in.readAllBytes();
        }
        byte[] transformed = transformer.transform(
                null,
                ExternalBoundaryTest.class.getClassLoader(),
                TARGET_CLASS.replace('.', '/'),
                null,
                null,
                raw
        );
        assertNotNull(transformed, "Transformer must instrument " + TARGET_CLASS);

        ClassLoader loader = new ClassLoader(ExternalBoundaryTest.class.getClassLoader()) {
            @Override
            protected Class<?> loadClass(String name, boolean resolve) throws ClassNotFoundException {
                if (TARGET_CLASS.equals(name)) {
                    Class<?> existing = findLoadedClass(name);
                    if (existing != null) {
                        return existing;
                    }
                    Class<?> defined = defineClass(name, transformed, 0, transformed.length);
                    if (resolve) {
                        resolveClass(defined);
                    }
                    return defined;
                }
                return super.loadClass(name, resolve);
            }
        };
        return Class.forName(TARGET_CLASS, true, loader);
    }

    private static Object invokeStatic(Class<?> target, String method, Class<?>[] paramTypes, Object... args)
            throws Throwable {
        try {
            return target.getMethod(method, paramTypes).invoke(null, args);
        } catch (InvocationTargetException e) {
            throw e.getCause();
        }
    }

    private static String[] echoCommand() {
        return new String[]{"/bin/echo", "rewind-ok"};
    }

    private static String[] sleepCommand() {
        return new String[]{"/bin/sleep", "30"};
    }

    @Test
    void defaultModeDoesNotAlterSocketOrProcessBehavior(@TempDir Path dir) throws Throwable {
        Class<?> target = loadTransformedTarget();
        assertFalse(RewindScheduler.isExternalBoundaryActive());

        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("default-off");
        cfg.seed = 1L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try (ServerSocket server = new ServerSocket(0, 64, InetAddress.getLoopbackAddress())) {
            assertFalse(RewindScheduler.isExternalBoundaryActive());
            invokeStatic(target, "connectSocket", new Class<?>[]{int.class}, server.getLocalPort());
            Process proc = (Process) invokeStatic(
                    target, "spawnProcessBuilder", new Class<?>[]{String[].class}, (Object) echoCommand()
            );
            assertTrue(proc.waitFor(5, TimeUnit.SECONDS));
            assertEquals(0, proc.exitValue());
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            assertEquals("pass", res.status);
        }

        List<EventLog.CanonicalEvent> events = EventLog.readAll(cfg.runDir.resolve("events.jsonl"));
        assertTrue(events.stream().noneMatch(e -> e.kind == EventLog.EventKind.EXTERNAL_IO));
    }

    @Test
    void detectExternalIoRecordsEventsAndDestroysLeakedProcess(@TempDir Path dir) throws Throwable {
        Class<?> target = loadTransformedTarget();
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("detect");
        cfg.seed = 7L;
        cfg.detectExternalIo = true;

        Process leakedProc;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try (ServerSocket server = new ServerSocket(0, 64, InetAddress.getLoopbackAddress())) {
            assertTrue(RewindScheduler.isExternalBoundaryActive());
            invokeStatic(target, "connectSocket", new Class<?>[]{int.class}, server.getLocalPort());
            invokeStatic(target, "openUrl", new Class<?>[]{String.class},
                    "http://127.0.0.1:" + server.getLocalPort() + "/test");
            leakedProc = (Process) invokeStatic(
                    target, "spawnProcessBuilder", new Class<?>[]{String[].class}, (Object) sleepCommand()
            );
            assertTrue(leakedProc.isAlive());
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            assertEquals("pass", res.status);
        }

        assertFalse(leakedProc.isAlive(), "Leaked subprocess must be destroyed by endSession()");

        List<EventLog.CanonicalEvent> events = EventLog.readAll(cfg.runDir.resolve("events.jsonl"));
        List<String> ops = events.stream()
                .filter(e -> e.kind == EventLog.EventKind.EXTERNAL_IO)
                .map(e -> e.op)
                .toList();
        assertEquals(List.of("socket.connect", "url.open", "subprocess.spawn", "subprocess.leaked"), ops);
    }

    @Test
    void leakedSubprocessFailsRunWhenFailOnExternalIoIsEnabled(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("leak-fail");
        cfg.seed = 21L;
        cfg.detectExternalIo = true;
        cfg.failOnExternalIo = true;

        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Process p = new ProcessBuilder(sleepCommand()).start();
        sched.trackSubprocess(p, "ExternalBoundaryTest.java:162", "/bin/sleep 30");

        RewindScheduler.SessionResult res = sched.endSession(null);
        assertFalse(p.isAlive(), "Leaked subprocess must be destroyed");
        assertEquals("fail", res.status);
        assertEquals(1, res.exitCode);
        assertNotNull(res.failure);
        assertEquals("external_io", res.failure.kind);
        assertTrue(res.failure.message.contains("leaked 1 subprocess"));
    }

    @Test
    void failOnExternalIoThrowsOnNetworkAndSubprocessCalls(@TempDir Path dir) throws Throwable {
        Class<?> target = loadTransformedTarget();
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("fail-on-io");
        cfg.seed = 11L;
        cfg.failOnExternalIo = true;

        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            IOException sockEx = assertThrows(IOException.class, () ->
                    invokeStatic(target, "connectSocket", new Class<?>[]{int.class}, 65000));
            assertTrue(sockEx.getMessage().contains("unexpected external network I/O"));

            IOException urlEx = assertThrows(IOException.class, () ->
                    invokeStatic(target, "openUrl", new Class<?>[]{String.class}, "http://127.0.0.1:65000/"));
            assertTrue(urlEx.getMessage().contains("unexpected external network I/O"));

            IOException httpEx = assertThrows(IOException.class, () ->
                    invokeStatic(target, "sendHttp", new Class<?>[]{String.class}, "http://127.0.0.1:65000/"));
            assertTrue(httpEx.getMessage().contains("unexpected external network I/O"));

            IOException pbEx = assertThrows(IOException.class, () ->
                    invokeStatic(target, "spawnProcessBuilder", new Class<?>[]{String[].class}, (Object) echoCommand()));
            assertTrue(pbEx.getMessage().contains("unexpected subprocess spawn"));

            IOException rtEx = assertThrows(IOException.class, () ->
                    invokeStatic(target, "spawnRuntimeExec", new Class<?>[]{String[].class}, (Object) echoCommand()));
            assertTrue(rtEx.getMessage().contains("unexpected subprocess spawn"));
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            assertEquals("pass", res.status);
        }

        List<EventLog.CanonicalEvent> events = EventLog.readAll(cfg.runDir.resolve("events.jsonl"));
        List<String> ops = events.stream()
                .filter(e -> e.kind == EventLog.EventKind.EXTERNAL_IO)
                .map(e -> e.op)
                .toList();
        assertEquals(
                List.of("socket.connect", "url.open", "http.send", "subprocess.spawn", "subprocess.spawn"),
                ops
        );
    }

    @Test
    void faultInjectNetAndProcErrorsAreDeterministicAcrossRunAndReplay(@TempDir Path dir) throws Throwable {
        Class<?> target = loadTransformedTarget();

        FaultRunResult run1;
        FaultRunResult run2;
        FaultRunResult replay;
        try (ServerSocket server = new ServerSocket(0, 64, InetAddress.getLoopbackAddress())) {
            int port = server.getLocalPort();
            run1 = executeFaultRun(target, dir.resolve("run1"), RewindScheduler.Mode.RUN, null, 99L, port);
            run2 = executeFaultRun(target, dir.resolve("run2"), RewindScheduler.Mode.RUN, null, 99L, port);
            replay = executeFaultRun(
                    target,
                    dir.resolve("replay"),
                    RewindScheduler.Mode.REPLAY,
                    dir.resolve("run1/schedule.bin"),
                    99L,
                    port
            );
        }

        assertTrue(run1.netFaults > 0 && run1.netFaults < 10, "Expected ~40% net faults, got " + run1.netFaults);
        assertTrue(run1.procFaults > 0 && run1.procFaults < 10, "Expected ~40% proc faults, got " + run1.procFaults);
        assertTrue(run1.virtualTimeNs >= 10_000_000L * 10, "Expected deterministic latency virtual time advance");

        assertEquals(run1.outcomes, run2.outcomes);
        assertEquals(run1.eventHash, run2.eventHash);
        assertEquals(run1.virtualTimeNs, run2.virtualTimeNs);

        assertEquals(run1.outcomes, replay.outcomes);
        assertEquals(run1.eventHash, replay.eventHash);
        assertEquals(run1.virtualTimeNs, replay.virtualTimeNs);
    }

    @Test
    void runnerParsesExternalBoundaryAndFaultInjectFromWorkerConfigJson() throws Exception {
        String json = "{"
                + "\"runId\":\"r-ext\","
                + "\"seed\":123,"
                + "\"detectExternalIo\":true,"
                + "\"failOnExternalIo\":true,"
                + "\"faultInject\":[\"net-error\",\"proc-latency\"]"
                + "}";
        Map<String, Object> parsed = RewindRunner.parseFlatJsonObject(json);
        RewindScheduler.SessionConfig cfg = RewindRunner.buildConfig(parsed);
        assertTrue(cfg.detectExternalIo);
        assertTrue(cfg.failOnExternalIo);
        assertEquals(List.of("net-error", "proc-latency"), cfg.faultInject);
    }

    private static final class FaultRunResult {
        final List<String> outcomes;
        final String eventHash;
        final long virtualTimeNs;
        final int netFaults;
        final int procFaults;

        FaultRunResult(List<String> outcomes, String eventHash, long virtualTimeNs, int netFaults, int procFaults) {
            this.outcomes = outcomes;
            this.eventHash = eventHash;
            this.virtualTimeNs = virtualTimeNs;
            this.netFaults = netFaults;
            this.procFaults = procFaults;
        }
    }

    private static FaultRunResult executeFaultRun(
            Class<?> target,
            Path runDir,
            RewindScheduler.Mode mode,
            Path parentSchedulePath,
            long seed,
            int port
    ) throws Throwable {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.mode = mode;
        cfg.parentSchedulePath = parentSchedulePath;
        cfg.seed = seed;
        cfg.faultInject = List.of("net-error", "proc-error", "net-latency", "proc-latency");

        List<String> outcomes = new ArrayList<>();
        int netFaults = 0;
        int procFaults = 0;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        RewindScheduler.SessionResult res;
        try {
            for (int i = 0; i < 10; i++) {
                try {
                    invokeStatic(target, "connectSocket", new Class<?>[]{int.class}, port);
                    outcomes.add("net-ok");
                } catch (SocketTimeoutException e) {
                    assertTrue(e.getMessage().contains("rewind injected network fault"));
                    outcomes.add("net-err");
                    netFaults++;
                }
            }
            for (int i = 0; i < 10; i++) {
                try {
                    Process p = (Process) invokeStatic(
                            target, "spawnProcessBuilder", new Class<?>[]{String[].class}, (Object) echoCommand()
                    );
                    p.waitFor(5, TimeUnit.SECONDS);
                    outcomes.add("proc-ok");
                } catch (IOException e) {
                    assertTrue(e.getMessage().contains("rewind injected subprocess fault"));
                    outcomes.add("proc-err");
                    procFaults++;
                }
            }
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            res = sched.endSession(err);
            assertEquals("pass", res.status);
        }
        return new FaultRunResult(outcomes, res.eventHash, res.virtualTimeNs, netFaults, procFaults);
    }

    @Test
    void nioSocketChannelConnectAndServerAcceptEmitExternalIoAndRespectFailOnExternalIo(@TempDir Path dir)
            throws Throwable {
        Class<?> target = loadTransformedTarget();

        // 1) detectExternalIo == true emits EXTERNAL_IO for SocketChannel.connect, ServerSocket.accept, ServerSocketChannel.accept
        RewindScheduler.SessionConfig detectCfg = new RewindScheduler.SessionConfig();
        detectCfg.runDir = dir.resolve("nio-detect");
        detectCfg.seed = 41L;
        detectCfg.detectExternalIo = true;

        RewindScheduler detectSched = RewindScheduler.startSession(detectCfg);
        Throwable detectErr = null;
        try (ServerSocket serverSocket = new ServerSocket(0, 64, InetAddress.getLoopbackAddress());
             ServerSocketChannel serverChannel = ServerSocketChannel.open()) {
            serverChannel.bind(new InetSocketAddress(InetAddress.getLoopbackAddress(), 0), 64);
            int sscPort = ((InetSocketAddress) serverChannel.getLocalAddress()).getPort();

            invokeStatic(target, "connectSocketChannel", new Class<?>[]{int.class}, serverSocket.getLocalPort());
            invokeStatic(target, "acceptServerSocket", new Class<?>[]{ServerSocket.class}, serverSocket);

            try (Socket clientToSsc = new Socket(InetAddress.getLoopbackAddress(), sscPort)) {
                assertTrue(clientToSsc.isConnected());
                invokeStatic(target, "acceptServerSocketChannel",
                        new Class<?>[]{ServerSocketChannel.class}, serverChannel);
            }
        } catch (Throwable t) {
            detectErr = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = detectSched.endSession(detectErr);
            assertEquals("pass", res.status);
        }

        List<EventLog.CanonicalEvent> detectEvents = EventLog.readAll(detectCfg.runDir.resolve("events.jsonl"));
        List<String> detectOps = detectEvents.stream()
                .filter(e -> e.kind == EventLog.EventKind.EXTERNAL_IO)
                .map(e -> e.op)
                .toList();
        assertEquals(List.of("socket.connect", "socket.accept", "socket.accept"), detectOps);

        // 2) failOnExternalIo == true throws IOException before connecting or accepting
        RewindScheduler.SessionConfig failCfg = new RewindScheduler.SessionConfig();
        failCfg.runDir = dir.resolve("nio-fail");
        failCfg.seed = 43L;
        failCfg.failOnExternalIo = true;

        RewindScheduler failSched = RewindScheduler.startSession(failCfg);
        Throwable failErr = null;
        try (ServerSocket serverSocket = new ServerSocket(0, 64, InetAddress.getLoopbackAddress());
             ServerSocketChannel serverChannel = ServerSocketChannel.open()) {
            serverChannel.bind(new InetSocketAddress(InetAddress.getLoopbackAddress(), 0), 64);

            IOException scEx = assertThrows(IOException.class, () ->
                    invokeStatic(target, "connectSocketChannel", new Class<?>[]{int.class}, 65000));
            assertTrue(scEx.getMessage().contains("unexpected external network I/O"));

            IOException ssEx = assertThrows(IOException.class, () ->
                    invokeStatic(target, "acceptServerSocket", new Class<?>[]{ServerSocket.class}, serverSocket));
            assertTrue(ssEx.getMessage().contains("unexpected external network I/O"));

            IOException sscEx = assertThrows(IOException.class, () ->
                    invokeStatic(target, "acceptServerSocketChannel",
                            new Class<?>[]{ServerSocketChannel.class}, serverChannel));
            assertTrue(sscEx.getMessage().contains("unexpected external network I/O"));
        } catch (Throwable t) {
            failErr = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = failSched.endSession(failErr);
            assertEquals("pass", res.status);
        }

        List<EventLog.CanonicalEvent> failEvents = EventLog.readAll(failCfg.runDir.resolve("events.jsonl"));
        List<String> failOps = failEvents.stream()
                .filter(e -> e.kind == EventLog.EventKind.EXTERNAL_IO)
                .map(e -> e.op)
                .toList();
        assertEquals(List.of("socket.connect", "socket.accept", "socket.accept"), failOps);
    }

    @Test
    void nioDatagramChannelAndSelectorEmitExternalIoAndRespectFailOnExternalIo(@TempDir Path dir) throws Throwable {
        Class<?> target = loadTransformedTarget();

        // 1) Default mode: no EXTERNAL_IO events, works normally
        RewindScheduler.SessionConfig defaultCfg = new RewindScheduler.SessionConfig();
        defaultCfg.runDir = dir.resolve("dgram-default");
        defaultCfg.seed = 50L;
        RewindScheduler defaultSched = RewindScheduler.startSession(defaultCfg);
        Throwable defaultErr = null;
        try {
            invokeStatic(target, "useDatagramChannelSendReceive", new Class<?>[0]);
            invokeStatic(target, "connectDatagramChannel", new Class<?>[]{int.class}, 65001);
            invokeStatic(target, "useSelectorSelectNowAndTimed", new Class<?>[0]);
        } catch (Throwable t) {
            defaultErr = t;
            throw t;
        } finally {
            assertEquals("pass", defaultSched.endSession(defaultErr).status);
        }
        assertTrue(EventLog.readAll(defaultCfg.runDir.resolve("events.jsonl")).stream()
                .noneMatch(e -> e.kind == EventLog.EventKind.EXTERNAL_IO));

        // 2) detectExternalIo == true emits datagram.* and selector.* events
        RewindScheduler.SessionConfig detectCfg = new RewindScheduler.SessionConfig();
        detectCfg.runDir = dir.resolve("dgram-detect");
        detectCfg.seed = 51L;
        detectCfg.detectExternalIo = true;
        RewindScheduler detectSched = RewindScheduler.startSession(detectCfg);
        Throwable detectErr = null;
        try {
            invokeStatic(target, "useDatagramChannelSendReceive", new Class<?>[0]);
            invokeStatic(target, "connectDatagramChannel", new Class<?>[]{int.class}, 65001);
            invokeStatic(target, "useSelectorSelectNowAndTimed", new Class<?>[0]);
        } catch (Throwable t) {
            detectErr = t;
            throw t;
        } finally {
            assertEquals("pass", detectSched.endSession(detectErr).status);
        }
        List<String> detectOps = EventLog.readAll(detectCfg.runDir.resolve("events.jsonl")).stream()
                .filter(e -> e.kind == EventLog.EventKind.EXTERNAL_IO)
                .map(e -> e.op)
                .toList();
        assertEquals(
                List.of(
                        "datagram.open", "datagram.open", "datagram.bind", "datagram.send", "datagram.receive",
                        "datagram.open", "datagram.connect",
                        "selector.open", "selector.selectNow", "selector.select"
                ),
                detectOps
        );

        // 3) failOnExternalIo == true blocks DatagramChannel.open and Selector.open
        RewindScheduler.SessionConfig failCfg = new RewindScheduler.SessionConfig();
        failCfg.runDir = dir.resolve("dgram-fail");
        failCfg.seed = 52L;
        failCfg.failOnExternalIo = true;
        RewindScheduler failSched = RewindScheduler.startSession(failCfg);
        Throwable failErr = null;
        try {
            IOException dgEx = assertThrows(IOException.class, () ->
                    invokeStatic(target, "useDatagramChannelSendReceive", new Class<?>[0]));
            assertTrue(dgEx.getMessage().contains("unexpected external network I/O"));

            IOException selEx = assertThrows(IOException.class, () ->
                    invokeStatic(target, "useSelectorSelectNowAndTimed", new Class<?>[0]));
            assertTrue(selEx.getMessage().contains("unexpected external network I/O"));
        } catch (Throwable t) {
            failErr = t;
            throw t;
        } finally {
            assertEquals("pass", failSched.endSession(failErr).status);
        }
    }

    // ---- A2:WARM-05: async work of an earlier session must not be adopted by the next session ----

    private static RewindScheduler.SessionResult runSessionB(Path runDir, Runnable midpoint) throws Throwable {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = 11L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        RewindScheduler.SessionResult res;
        try {
            RewindHooks.threadSleep(5L, "SessionB.java", 1);
            if (midpoint != null) {
                midpoint.run();
            }
            RewindHooks.threadSleep(5L, "SessionB.java", 2);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            res = sched.endSession(err);
        }
        return res;
    }

    @Test
    void lateAsyncTaskFromEarlierSessionRunsUnmanagedAndLeavesNextSessionUntouched(@TempDir Path dir)
            throws Throwable {
        RewindScheduler.SessionResult clean = runSessionB(dir.resolve("b-clean"), null);
        assertEquals("pass", clean.status);

        java.util.concurrent.ExecutorService pool = java.util.concurrent.Executors.newSingleThreadExecutor();
        java.util.concurrent.CountDownLatch gate = new java.util.concurrent.CountDownLatch(1);
        java.util.concurrent.CountDownLatch done = new java.util.concurrent.CountDownLatch(2);
        java.util.concurrent.atomic.AtomicInteger ran = new java.util.concurrent.atomic.AtomicInteger();
        try {
            // Hold the real (unmanaged, long-lived) worker before any session starts.
            pool.execute(() -> {
                try {
                    gate.await();
                } catch (InterruptedException ignored) {
                    Thread.currentThread().interrupt();
                }
            });

            RewindScheduler.SessionConfig cfgA = new RewindScheduler.SessionConfig();
            cfgA.runDir = dir.resolve("a");
            cfgA.seed = 3L;
            RewindScheduler schedA = RewindScheduler.startSession(cfgA);
            RewindScheduler.SessionResult resA;
            Throwable errA = null;
            try {
                Runnable lateTask = RewindAsyncBoundary.wrapSubmitRunnable(pool, () -> {
                    ran.incrementAndGet();
                    RewindHooks.threadYield("Late.java", 20);
                    done.countDown();
                }, "execute", "Late.java", 7);
                pool.execute(lateTask);
                schedA.recordAsyncEnqueuedPending(RewindAsyncBoundary.submittedToken(lateTask));
                Runnable lateCallback = RewindAsyncBoundary.wrapCallbackRunnable(new Object(), () -> {
                    ran.incrementAndGet();
                    RewindHooks.threadYield("Late.java", 21);
                    done.countDown();
                }, "thenRun", "Late.java", 9);
                pool.execute(lateCallback);
            } catch (Throwable t) {
                errA = t;
                throw t;
            } finally {
                resA = schedA.endSession(errA);
            }
            assertEquals("pass", resA.status);
            assertEquals(1, resA.pendingAsyncTasksAtEnd,
                    "A must report its submitted-but-unstarted external task: it will run in whatever comes next");
            assertEquals(0, ran.get());

            RewindScheduler.SessionResult resB = runSessionB(dir.resolve("b-late"), () -> {
                gate.countDown(); // the late work of session A now runs while B is active
                try {
                    assertTrue(done.await(10, TimeUnit.SECONDS),
                            "late tasks must run (unmanaged), not be parked waiting for a turn in B");
                } catch (InterruptedException e) {
                    throw new AssertionError(e);
                }
            });

            assertEquals(2, ran.get(), "the late delegates must still run");
            assertEquals("pass", resB.status, "a late task is a lifecycle fact, never B's verdict");
            assertEquals(clean.eventHash, resB.eventHash, "B's eventHash must not depend on what A left behind");
            assertEquals(clean.eventCount, resB.eventCount);
            assertEquals(clean.adoptedThreadsCount, resB.adoptedThreadsCount);
            assertEquals(clean.unmanagedThreadsObserved, resB.unmanagedThreadsObserved);
            assertEquals(clean.replayable, resB.replayable);
            assertEquals(2, resB.lateForeignAsyncTasks);
            assertNotNull(resB.lateForeignAsyncFirstLoc);
            assertTrue(resB.lateForeignAsyncFirstLoc.startsWith("Late.java:"), resB.lateForeignAsyncFirstLoc);
            assertNotNull(resB.retireReason, "a worker that ran an earlier session's task must not be reused");
            assertEquals(0, clean.lateForeignAsyncTasks);

            List<EventLog.CanonicalEvent> events = EventLog.readAll(dir.resolve("b-late").resolve("events.jsonl"));
            assertTrue(events.stream().noneMatch(e -> "ADOPT".equals(e.op)
                    || (e.loc != null && e.loc.startsWith("Late.java"))), "no event of the late task may enter B");
        } finally {
            gate.countDown();
            pool.shutdownNow();
        }
    }
}
