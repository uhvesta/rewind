package dev.rewind.agent;

import com.sun.net.httpserver.HttpServer;
import dev.rewind.rt.EventLog;
import dev.rewind.rt.EventLog.CanonicalEvent;
import dev.rewind.rt.EventLog.EventKind;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindHttpServerSupport;
import dev.rewind.rt.RewindNetworkBoundary;
import dev.rewind.rt.RewindNetworkBoundary.FaultActionKind;
import dev.rewind.rt.RewindNetworkBoundary.FaultBoundary;
import dev.rewind.rt.RewindNetworkBoundary.FaultRule;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindScheduler.Mode;
import dev.rewind.rt.RewindScheduler.SessionConfig;
import dev.rewind.rt.RewindScheduler.SessionResult;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import javax.tools.JavaCompiler;
import javax.tools.StandardJavaFileManager;
import javax.tools.ToolProvider;
import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStreamWriter;
import java.lang.instrument.IllegalClassFormatException;
import java.lang.reflect.InvocationTargetException;
import java.net.HttpURLConnection;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.ServerSocket;
import java.net.URI;
import java.net.URL;
import java.net.URLClassLoader;
import java.net.URLConnection;
import java.net.http.HttpRequest;
import java.net.http.HttpResponse;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.TimeUnit;
import java.util.regex.Matcher;
import java.util.regex.Pattern;

import static org.junit.jupiter.api.Assertions.*;

/**
 * End-to-end tests for Track C network boundaries (symmetric loopback port isolation,
 * deterministic connection-reuse pool &amp; virtual-clock idle cleaner, remote-failure
 * injection across HTTP/Socket/gRPC) and Track D turbo prefix replay/fork acceleration.
 */
public class NetworkBoundaryAndTurboTest {

    private static final Pattern IDLE_AGE_MS_PATTERN = Pattern.compile("idle_age_ms=(\\d+)");

    private static Path locateLibJar(String exactName) {
        List<Path> dirs = List.of(
                Path.of("build/libs"),
                Path.of("rewind-agent/build/libs"),
                Path.of("java/rewind-agent/build/libs")
        );
        for (Path d : dirs) {
            Path candidate = d.resolve(exactName);
            if (Files.isRegularFile(candidate)) {
                return candidate.toAbsolutePath();
            }
        }
        return null;
    }

    private static Path requireShadowAgentJar() {
        Path jar = locateLibJar("rewind-agent-all.jar");
        assertNotNull(jar, "Expected rewind-agent-all.jar in build/libs");
        return jar;
    }

    private static String currentJavaExe() {
        return Path.of(System.getProperty("java.home"), "bin", "java").toString();
    }

    private static void compileSources(Path classesDir, Map<String, String> sources) throws IOException {
        Files.createDirectories(classesDir);
        Path srcRoot = Files.createTempDirectory(classesDir.getParent(), "src-" + classesDir.getFileName() + "-");
        List<Path> files = new ArrayList<>();
        for (Map.Entry<String, String> entry : sources.entrySet()) {
            Path p = srcRoot.resolve(entry.getKey());
            Files.createDirectories(p.getParent());
            Files.writeString(p, entry.getValue(), StandardCharsets.UTF_8);
            files.add(p);
        }
        JavaCompiler compiler = ToolProvider.getSystemJavaCompiler();
        assertNotNull(compiler, "JDK JavaCompiler must be available");
        ByteArrayOutputStream errBuf = new ByteArrayOutputStream();
        try (StandardJavaFileManager fm = compiler.getStandardFileManager(null, null, StandardCharsets.UTF_8)) {
            Iterable<? extends javax.tools.JavaFileObject> units = fm.getJavaFileObjectsFromPaths(files);
            List<String> opts = List.of("--release", "11", "-g", "-d", classesDir.toAbsolutePath().toString());
            boolean ok = compiler.getTask(
                    new OutputStreamWriter(errBuf, StandardCharsets.UTF_8), fm, null, opts, null, units
            ).call();
            assertTrue(ok, "Compilation failed:\n" + errBuf.toString(StandardCharsets.UTF_8));
        }
    }

    private static final class TransformingDirClassLoader extends URLClassLoader {
        private final Path classesDir;
        private final RewindClassTransformer transformer;
        private final boolean staleReads;

        TransformingDirClassLoader(Path classesDir, ClassLoader parent, boolean staleReads)
                throws IOException {
            super(new URL[]{classesDir.toUri().toURL()}, parent);
            this.classesDir = classesDir;
            this.transformer = new RewindClassTransformer();
            this.staleReads = staleReads;
        }

        @Override
        protected Class<?> loadClass(String name, boolean resolve) throws ClassNotFoundException {
            synchronized (getClassLoadingLock(name)) {
                Class<?> existing = findLoadedClass(name);
                if (existing != null) {
                    return existing;
                }
                String rel = name.replace('.', '/') + ".class";
                Path classFile = classesDir.resolve(rel);
                if (Files.isRegularFile(classFile)) {
                    try {
                        byte[] raw = Files.readAllBytes(classFile);
                        byte[] transformed = transformWithProps(name.replace('.', '/'), raw);
                        byte[] finalBytes = transformed != null ? transformed : raw;
                        Class<?> cls = defineClass(name, finalBytes, 0, finalBytes.length);
                        if (resolve) {
                            resolveClass(cls);
                        }
                        return cls;
                    } catch (Throwable t) {
                        throw new ClassNotFoundException(name, t);
                    }
                }
                return super.loadClass(name, resolve);
            }
        }

        private byte[] transformWithProps(String internalName, byte[] raw)
                throws IllegalClassFormatException {
            String prevGran = System.getProperty("rewind.granularity");
            String prevStale = System.getProperty("rewind.staleReads");
            try {
                System.setProperty("rewind.granularity", "full");
                System.setProperty("rewind.staleReads", Boolean.toString(staleReads));
                return transformer.transform(null, this, internalName, null, null, raw);
            } finally {
                restoreProp("rewind.granularity", prevGran);
                restoreProp("rewind.staleReads", prevStale);
            }
        }

        private static void restoreProp(String key, String prev) {
            if (prev == null) {
                System.clearProperty(key);
            } else {
                System.setProperty(key, prev);
            }
        }
    }

    @FunctionalInterface
    private interface SessionAction {
        void run() throws Throwable;
    }

    private static SessionConfig newConfig(Path runDir, long seed) {
        SessionConfig cfg = new SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = seed;
        cfg.maxSteps = 40_000L;
        cfg.failOnUnmanaged = true;
        return cfg;
    }

    private static SessionConfig replayConfig(Path replayDir, SessionConfig orig, Path origDir) {
        SessionConfig cfg = new SessionConfig();
        cfg.runDir = replayDir;
        cfg.mode = Mode.REPLAY;
        cfg.seed = orig.seed;
        cfg.strategy = orig.strategy;
        cfg.depth = orig.depth;
        cfg.maxSteps = orig.maxSteps;
        cfg.failOnUnmanaged = orig.failOnUnmanaged;
        cfg.staleReads = orig.staleReads;
        cfg.portIsolation = orig.portIsolation;
        cfg.portRangeStart = orig.portRangeStart;
        cfg.portRangeEnd = orig.portRangeEnd;
        cfg.netIdleTimeoutNs = orig.netIdleTimeoutNs;
        cfg.faultSpecs.addAll(orig.faultSpecs);
        cfg.parentSchedulePath = origDir.resolve("schedule.bin");
        cfg.parentEventsPath = origDir.resolve("events.jsonl");
        return cfg;
    }

    private static SessionConfig forkConfig(Path forkDir, SessionConfig orig, Path origDir, long forkFromStep, long seed) {
        SessionConfig cfg = new SessionConfig();
        cfg.runDir = forkDir;
        cfg.mode = Mode.FORK;
        cfg.forkFromStep = forkFromStep;
        cfg.seed = seed;
        cfg.strategy = orig.strategy;
        cfg.depth = orig.depth;
        cfg.maxSteps = orig.maxSteps;
        cfg.failOnUnmanaged = orig.failOnUnmanaged;
        cfg.staleReads = orig.staleReads;
        cfg.parentSchedulePath = origDir.resolve("schedule.bin");
        cfg.parentEventsPath = origDir.resolve("events.jsonl");
        return cfg;
    }

    private static SessionResult runSession(SessionConfig cfg, SessionAction action) throws Exception {
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            action.run();
        } catch (Throwable t) {
            err = t;
        }
        return sched.endSession(err);
    }

    private static void invokeRun(Class<?> target, String methodName) throws Throwable {
        try {
            target.getMethod(methodName).invoke(null);
        } catch (InvocationTargetException e) {
            throw e.getCause();
        }
    }

    private static List<CanonicalEvent> eventsOfKind(Path runDir, EventKind kind) throws IOException {
        List<CanonicalEvent> out = new ArrayList<>();
        for (CanonicalEvent ev : EventLog.readAll(runDir.resolve("events.jsonl"))) {
            if (ev.kind == kind) {
                out.add(ev);
            }
        }
        return out;
    }

    private static List<CanonicalEvent> stepsWithOp(Path runDir, String op) throws IOException {
        List<CanonicalEvent> out = new ArrayList<>();
        for (CanonicalEvent ev : EventLog.readAll(runDir.resolve("events.jsonl"))) {
            if (ev.kind == EventKind.STEP && op.equals(ev.op)) {
                out.add(ev);
            }
        }
        return out;
    }

    private static int findFreePortExcluding(int... exclude) throws IOException {
        for (int attempt = 0; attempt < 32; attempt++) {
            try (ServerSocket ss = new ServerSocket(0)) {
                int port = ss.getLocalPort();
                boolean clash = false;
                for (int ex : exclude) {
                    if (port == ex) {
                        clash = true;
                        break;
                    }
                }
                if (!clash) {
                    return port;
                }
            }
        }
        throw new IOException("Unable to allocate free ephemeral port");
    }

    private static ServerSocket bindHostBlocker(int port, boolean loopbackOnly) throws IOException {
        if (loopbackOnly) {
            return new ServerSocket(port, 50, InetAddress.getByName("127.0.0.1"));
        }
        return new ServerSocket(port);
    }

    private static ProcessBuilder buildPortIsolationWorkerProcess(
            Path shadowJar,
            Path classesDir,
            Path workerDir,
            Path logFile,
            int rangeBase,
            int rangeSize
    ) {
        List<String> cmd = List.of(
                currentJavaExe(),
                "-XX:+UseSerialGC",
                "-XX:-UsePerfData",
                "-javaagent:" + shadowJar.toAbsolutePath(),
                "-Drewind.runDir=" + workerDir.toAbsolutePath(),
                "-cp",
                classesDir.toAbsolutePath() + File.pathSeparator + shadowJar.toAbsolutePath(),
                "dev.rewind.agent.RewindRunner",
                "--port-isolation",
                "--port-range-base",
                Integer.toString(rangeBase),
                "--port-range-size",
                Integer.toString(rangeSize),
                "--main",
                "sample.PortIsolationTarget"
        );
        ProcessBuilder pb = new ProcessBuilder(cmd);
        pb.redirectErrorStream(true);
        pb.redirectOutput(logFile.toFile());
        pb.environment().put("REWIND_SEED", "1");
        pb.environment().put("REWIND_RUN_DIR", workerDir.toAbsolutePath().toString());
        return pb;
    }

    // -------------------------------------------------------------------------
    // 1. Concurrent workers with port isolation + host conflict -> identical eventHash
    // -------------------------------------------------------------------------

    @Test
    void portIsolationConcurrentWorkersAndHostConflictProduceIdenticalEventHash(@TempDir Path tempDir)
            throws Throwable {
        Path shadowJar = requireShadowAgentJar();

        int fixedSockPort = 18080;
        int fixedHttpPort = 18081;
        ServerSocket blocker1 = null;
        ServerSocket blocker2 = null;
        try {
            try {
                blocker1 = bindHostBlocker(fixedSockPort, false);
                blocker2 = bindHostBlocker(fixedHttpPort, true);
            } catch (IOException occupied) {
                if (blocker1 != null) {
                    blocker1.close();
                    blocker1 = null;
                }
                if (blocker2 != null) {
                    blocker2.close();
                    blocker2 = null;
                }
                fixedSockPort = findFreePortExcluding();
                fixedHttpPort = findFreePortExcluding(fixedSockPort);
                blocker1 = bindHostBlocker(fixedSockPort, false);
                blocker2 = bindHostBlocker(fixedHttpPort, true);
            }

            assertTrue(blocker1.isBound());
            assertTrue(blocker2.isBound());

            String portTargetSrc = ""
                    + "package sample;\n"
                    + "import com.sun.net.httpserver.*;\n"
                    + "import java.io.*;\n"
                    + "import java.net.*;\n"
                    + "import java.net.http.*;\n"
                    + "import java.nio.charset.StandardCharsets;\n"
                    + "import java.util.concurrent.CountDownLatch;\n"
                    + "import java.util.concurrent.atomic.AtomicReference;\n"
                    + "public class PortIsolationTarget {\n"
                    + "  static final int FIXED_SOCK_PORT = " + fixedSockPort + ";\n"
                    + "  static final int FIXED_HTTP_PORT = " + fixedHttpPort + ";\n"
                    + "  public static void main(String[] args) throws Exception {\n"
                    + "    CountDownLatch bound = new CountDownLatch(1);\n"
                    + "    CountDownLatch pongSent = new CountDownLatch(1);\n"
                    + "    AtomicReference<Throwable> serverErr = new AtomicReference<>();\n"
                    + "    AtomicReference<Throwable> clientErr = new AtomicReference<>();\n"
                    + "    Thread serverThread = new Thread(() -> {\n"
                    + "      try (ServerSocket ss = new ServerSocket(FIXED_SOCK_PORT)) {\n"
                    + "        if (ss.getLocalPort() != FIXED_SOCK_PORT) {\n"
                    + "          throw new AssertionError(\"expected logical local port=\" + FIXED_SOCK_PORT + \" got=\" + ss.getLocalPort());\n"
                    + "        }\n"
                    + "        bound.countDown();\n"
                    + "        try (Socket accepted = ss.accept()) {\n"
                    + "          byte[] buf = accepted.getInputStream().readNBytes(4);\n"
                    + "          String req = new String(buf, StandardCharsets.UTF_8);\n"
                    + "          if (!\"ping\".equals(req)) {\n"
                    + "            throw new AssertionError(\"expected ping got=\" + req);\n"
                    + "          }\n"
                    + "          OutputStream out = accepted.getOutputStream();\n"
                    + "          out.write(\"pong\".getBytes(StandardCharsets.UTF_8));\n"
                    + "          out.flush();\n"
                    + "          pongSent.countDown();\n"
                    + "        }\n"
                    + "      } catch (Throwable t) {\n"
                    + "        bound.countDown();\n"
                    + "        pongSent.countDown();\n"
                    + "        serverErr.set(t);\n"
                    + "      }\n"
                    + "    }, \"sock-server\");\n"
                    + "    Thread clientThread = new Thread(() -> {\n"
                    + "      try {\n"
                    + "        bound.await();\n"
                    + "        try (Socket sock = new Socket(\"127.0.0.1\", FIXED_SOCK_PORT)) {\n"
                    + "          if (sock.getPort() != FIXED_SOCK_PORT) {\n"
                    + "            throw new AssertionError(\"expected Socket.getPort()=\" + FIXED_SOCK_PORT + \" got=\" + sock.getPort());\n"
                    + "          }\n"
                    + "          OutputStream out = sock.getOutputStream();\n"
                    + "          out.write(\"ping\".getBytes(StandardCharsets.UTF_8));\n"
                    + "          out.flush();\n"
                    + "          pongSent.await();\n"
                    + "          byte[] respBytes = sock.getInputStream().readNBytes(4);\n"
                    + "          String resp = new String(respBytes, StandardCharsets.UTF_8);\n"
                    + "          if (!\"pong\".equals(resp)) {\n"
                    + "            throw new AssertionError(\"expected pong got=\" + resp);\n"
                    + "          }\n"
                    + "        }\n"
                    + "      } catch (Throwable t) {\n"
                    + "        clientErr.set(t);\n"
                    + "      }\n"
                    + "    }, \"sock-client\");\n"
                    + "    serverThread.start();\n"
                    + "    clientThread.start();\n"
                    + "    serverThread.join();\n"
                    + "    clientThread.join();\n"
                    + "    if (serverErr.get() != null) throw new RuntimeException(serverErr.get());\n"
                    + "    if (clientErr.get() != null) throw new RuntimeException(clientErr.get());\n"
                    + "\n"
                    + "    HttpServer http = HttpServer.create(new InetSocketAddress(\"127.0.0.1\", FIXED_HTTP_PORT), 0);\n"
                    + "    http.createContext(\"/hello\", exchange -> {\n"
                    + "      byte[] body = \"hi-port\".getBytes(StandardCharsets.UTF_8);\n"
                    + "      exchange.sendResponseHeaders(200, body.length);\n"
                    + "      try (OutputStream os = exchange.getResponseBody()) {\n"
                    + "        os.write(body);\n"
                    + "      }\n"
                    + "    });\n"
                    + "    http.start();\n"
                    + "    try {\n"
                    + "      if (http.getAddress().getPort() != FIXED_HTTP_PORT) {\n"
                    + "        throw new AssertionError(\"expected HttpServer logical port=\" + FIXED_HTTP_PORT + \" got=\" + http.getAddress().getPort());\n"
                    + "      }\n"
                    + "      try (InputStream is = new URL(\"http://127.0.0.1:\" + FIXED_HTTP_PORT + \"/hello\").openStream()) {\n"
                    + "        String body = new String(is.readAllBytes(), StandardCharsets.UTF_8);\n"
                    + "        if (!\"hi-port\".equals(body)) {\n"
                    + "          throw new AssertionError(\"URL.openStream expected hi-port got=\" + body);\n"
                    + "        }\n"
                    + "      }\n"
                    + "      HttpClient client = HttpClient.newHttpClient();\n"
                    + "      HttpRequest req = HttpRequest.newBuilder(URI.create(\"http://127.0.0.1:\" + FIXED_HTTP_PORT + \"/hello\")).GET().build();\n"
                    + "      HttpResponse<String> resp = client.send(req, HttpResponse.BodyHandlers.ofString());\n"
                    + "      if (resp.statusCode() != 200 || !\"hi-port\".equals(resp.body())) {\n"
                    + "        throw new AssertionError(\"HttpClient expected 200/hi-port got=\" + resp.statusCode() + \":\" + resp.body());\n"
                    + "      }\n"
                    + "    } finally {\n"
                    + "      http.stop(0);\n"
                    + "    }\n"
                    + "  }\n"
                    + "}\n";

            Path classesDir = tempDir.resolve("classes");
            compileSources(classesDir, Collections.singletonMap("sample/PortIsolationTarget.java", portTargetSrc));

            Path worker1Dir = tempDir.resolve("worker1");
            Path worker2Dir = tempDir.resolve("worker2");
            Files.createDirectories(worker1Dir);
            Files.createDirectories(worker2Dir);
            Path log1 = tempDir.resolve("worker1.log");
            Path log2 = tempDir.resolve("worker2.log");

            ProcessBuilder pb1 = buildPortIsolationWorkerProcess(shadowJar, classesDir, worker1Dir, log1, 24200, 32);
            ProcessBuilder pb2 = buildPortIsolationWorkerProcess(shadowJar, classesDir, worker2Dir, log2, 24232, 32);

            // Launch BOTH workers simultaneously while blocker1 & blocker2 remain bound.
            Process p1 = pb1.start();
            Process p2 = pb2.start();
            try {
                assertTrue(p1.waitFor(60, TimeUnit.SECONDS), "Worker 1 timed out");
                assertTrue(p2.waitFor(60, TimeUnit.SECONDS), "Worker 2 timed out");
            } finally {
                if (p1.isAlive()) p1.destroyForcibly();
                if (p2.isAlive()) p2.destroyForcibly();
            }

            String out1 = Files.readString(log1, StandardCharsets.UTF_8);
            String out2 = Files.readString(log2, StandardCharsets.UTF_8);

            assertEquals(0, p1.exitValue(), "Worker 1 failed:\n" + out1);
            assertEquals(0, p2.exitValue(), "Worker 2 failed:\n" + out2);
            assertFalse(out1.contains("BindException"), "Worker 1 hit BindException:\n" + out1);
            assertFalse(out2.contains("BindException"), "Worker 2 hit BindException:\n" + out2);

            Path wr1Path = worker1Dir.resolve(".worker_result.json");
            Path wr2Path = worker2Dir.resolve(".worker_result.json");
            assertTrue(Files.isRegularFile(wr1Path), "Missing worker1 .worker_result.json:\n" + out1);
            assertTrue(Files.isRegularFile(wr2Path), "Missing worker2 .worker_result.json:\n" + out2);

            Map<String, Object> wr1 = RewindRunner.parseFlatJsonObject(Files.readString(wr1Path, StandardCharsets.UTF_8));
            Map<String, Object> wr2 = RewindRunner.parseFlatJsonObject(Files.readString(wr2Path, StandardCharsets.UTF_8));
            assertEquals("pass", wr1.get("status"), "Worker 1 result: " + wr1 + "\n" + out1);
            assertEquals("pass", wr2.get("status"), "Worker 2 result: " + wr2 + "\n" + out2);

            String hash1 = (String) wr1.get("eventHash");
            String hash2 = (String) wr2.get("eventHash");
            assertNotNull(hash1);
            assertNotNull(hash2);

            String rawEvents1 = Files.readString(worker1Dir.resolve("events.jsonl"), StandardCharsets.UTF_8);
            String rawEvents2 = Files.readString(worker2Dir.resolve("events.jsonl"), StandardCharsets.UTF_8);
            List<CanonicalEvent> events1 = EventLog.readAll(worker1Dir.resolve("events.jsonl"));
            List<CanonicalEvent> events2 = EventLog.readAll(worker2Dir.resolve("events.jsonl"));
            assertFalse(events1.isEmpty());
            assertFalse(events2.isEmpty());
            // Neither isolated worker may leak its physical port range [24100..24163] / [24200..24263] into events.
            for (int p = 24100; p <= 24163; p++) {
                assertFalse(rawEvents1.contains(":" + p), "Worker 1 leaked physical port " + p);
            }
            for (int p = 24200; p <= 24263; p++) {
                assertFalse(rawEvents2.contains(":" + p), "Worker 2 leaked physical port " + p);
            }
            // All client/logical-port network events (excluding real-TCP HttpServer accept-loop poll counts)
            // must match identically across both isolated workers.
            List<String> netEvents1 = events1.stream()
                    .filter(e -> e.op != null && (e.op.startsWith("NET_") || e.op.startsWith("PORT_") || e.op.startsWith("sock.") || e.op.startsWith("url.") || e.op.equals("http.send")))
                    .map(e -> e.op + "|" + e.res)
                    .collect(java.util.stream.Collectors.toList());
            List<String> netEvents2 = events2.stream()
                    .filter(e -> e.op != null && (e.op.startsWith("NET_") || e.op.startsWith("PORT_") || e.op.startsWith("sock.") || e.op.startsWith("url.") || e.op.equals("http.send")))
                    .map(e -> e.op + "|" + e.res)
                    .collect(java.util.stream.Collectors.toList());
            assertFalse(netEvents1.isEmpty());
            assertEquals(netEvents1, netEvents2, "Concurrent isolated workers must record identical logical-port network events");

            // In-process check binding ServerSocketChannel.bind + SocketChannel.connect on a fixed port
            // under portIsolation = true with range [24300, 24331] while blocker1 is still bound.
            String nioSrc = ""
                    + "package sample;\n"
                    + "import java.net.*;\n"
                    + "import java.nio.*;\n"
                    + "import java.nio.channels.*;\n"
                    + "import java.nio.charset.StandardCharsets;\n"
                    + "import java.util.concurrent.CountDownLatch;\n"
                    + "import java.util.concurrent.atomic.AtomicReference;\n"
                    + "public class NioPortIsolationTarget {\n"
                    + "  static final int FIXED_PORT = " + fixedSockPort + ";\n"
                    + "  public static void run() throws Exception {\n"
                    + "    CountDownLatch bound = new CountDownLatch(1);\n"
                    + "    CountDownLatch connected = new CountDownLatch(1);\n"
                    + "    CountDownLatch pongSent = new CountDownLatch(1);\n"
                    + "    AtomicReference<Throwable> serverErr = new AtomicReference<>();\n"
                    + "    AtomicReference<Throwable> clientErr = new AtomicReference<>();\n"
                    + "    Thread server = new Thread(() -> {\n"
                    + "      try (ServerSocketChannel ssc = ServerSocketChannel.open()) {\n"
                    + "        ssc.bind(new InetSocketAddress(\"127.0.0.1\", FIXED_PORT));\n"
                    + "        bound.countDown();\n"
                    + "        connected.await();\n"
                    + "        try (SocketChannel sc = ssc.accept()) {\n"
                    + "          ByteBuffer buf = ByteBuffer.allocate(8);\n"
                    + "          while (buf.position() < 8) {\n"
                    + "            if (sc.read(buf) < 0) break;\n"
                    + "          }\n"
                    + "          String req = new String(buf.array(), 0, buf.position(), StandardCharsets.UTF_8);\n"
                    + "          if (!\"nio-ping\".equals(req)) throw new AssertionError(\"got=\" + req);\n"
                    + "          sc.write(ByteBuffer.wrap(\"nio-pong\".getBytes(StandardCharsets.UTF_8)));\n"
                    + "          pongSent.countDown();\n"
                    + "        }\n"
                    + "      } catch (Throwable t) {\n"
                    + "        bound.countDown();\n"
                    + "        pongSent.countDown();\n"
                    + "        serverErr.set(t);\n"
                    + "      }\n"
                    + "    }, \"nio-server\");\n"
                    + "    Thread client = new Thread(() -> {\n"
                    + "      try {\n"
                    + "        bound.await();\n"
                    + "        try (SocketChannel sc = SocketChannel.open()) {\n"
                    + "          sc.connect(new InetSocketAddress(\"127.0.0.1\", FIXED_PORT));\n"
                    + "          connected.countDown();\n"
                    + "          sc.write(ByteBuffer.wrap(\"nio-ping\".getBytes(StandardCharsets.UTF_8)));\n"
                    + "          pongSent.await();\n"
                    + "          ByteBuffer buf = ByteBuffer.allocate(8);\n"
                    + "          while (buf.position() < 8) {\n"
                    + "            if (sc.read(buf) < 0) break;\n"
                    + "          }\n"
                    + "          String resp = new String(buf.array(), 0, buf.position(), StandardCharsets.UTF_8);\n"
                    + "          if (!\"nio-pong\".equals(resp)) throw new AssertionError(\"got=\" + resp);\n"
                    + "        }\n"
                    + "      } catch (Throwable t) {\n"
                    + "        connected.countDown();\n"
                    + "        clientErr.set(t);\n"
                    + "      }\n"
                    + "    }, \"nio-client\");\n"
                    + "    server.start();\n"
                    + "    client.start();\n"
                    + "    server.join();\n"
                    + "    client.join();\n"
                    + "    if (serverErr.get() != null) throw new RuntimeException(serverErr.get());\n"
                    + "    if (clientErr.get() != null) throw new RuntimeException(clientErr.get());\n"
                    + "  }\n"
                    + "}\n";

            Path nioClasses = tempDir.resolve("nio-classes");
            compileSources(nioClasses, Collections.singletonMap("sample/NioPortIsolationTarget.java", nioSrc));
            Path nioRunDir = tempDir.resolve("nio-run");
            SessionConfig nioCfg = newConfig(nioRunDir, 11L);
            nioCfg.portIsolation = true;
            nioCfg.portRangeStart = 24300;
            nioCfg.portRangeEnd = 24331;
            try (TransformingDirClassLoader loader = new TransformingDirClassLoader(
                    nioClasses, NetworkBoundaryAndTurboTest.class.getClassLoader(), false)) {
                Class<?> cls = Class.forName("sample.NioPortIsolationTarget", true, loader);
                SessionResult res = runSession(nioCfg, () -> invokeRun(cls, "run"));
                assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : "");
                assertFalse(res.hadUnmanaged);
            }
        } finally {
            if (blocker1 != null) {
                try {
                    blocker1.close();
                } catch (IOException ignored) {
                }
            }
            if (blocker2 != null) {
                try {
                    blocker2.close();
                } catch (IOException ignored) {
                }
            }
        }
    }

    // -------------------------------------------------------------------------
    // 2. Deterministic connection-reuse pool & virtual-clock idle cleaner
    // -------------------------------------------------------------------------

    @Test
    void connectionReuseModelAndVirtualClockIdleCleaner(@TempDir Path tempDir) throws Throwable {
        String code = ""
                + "package sample;\n"
                + "import com.sun.net.httpserver.*;\n"
                + "import java.io.*;\n"
                + "import java.net.*;\n"
                + "import java.nio.charset.StandardCharsets;\n"
                + "public class ConnectionReuseTarget {\n"
                + "  private static void doGet(URL url) throws Exception {\n"
                + "    HttpURLConnection conn = (HttpURLConnection) url.openConnection();\n"
                + "    int code = conn.getResponseCode();\n"
                + "    if (code != 200) throw new AssertionError(\"unexpected code=\" + code);\n"
                + "    try (InputStream is = conn.getInputStream()) {\n"
                + "      String body = new String(is.readAllBytes(), StandardCharsets.UTF_8);\n"
                + "      if (!\"ok\".equals(body)) throw new AssertionError(\"unexpected body=\" + body);\n"
                + "    }\n"
                + "  }\n"
                + "  public static void run() throws Exception {\n"
                + "    HttpServer server = HttpServer.create(new InetSocketAddress(\"127.0.0.1\", 0), 0);\n"
                + "    server.createContext(\"/echo\", exchange -> {\n"
                + "      byte[] body = \"ok\".getBytes(StandardCharsets.UTF_8);\n"
                + "      exchange.sendResponseHeaders(200, body.length);\n"
                + "      try (OutputStream os = exchange.getResponseBody()) {\n"
                + "        os.write(body);\n"
                + "      }\n"
                + "    });\n"
                + "    server.start();\n"
                + "    try {\n"
                + "      int port = server.getAddress().getPort();\n"
                + "      URL url = new URL(\"http://127.0.0.1:\" + port + \"/echo\");\n"
                + "      doGet(url);\n"
                + "      doGet(url);\n"
                + "      Thread.sleep(6000L);\n"
                + "      doGet(url);\n"
                + "    } finally {\n"
                + "      server.stop(0);\n"
                + "    }\n"
                + "  }\n"
                + "}\n";

        Path classesDir = tempDir.resolve("classes");
        compileSources(classesDir, Collections.singletonMap("sample/ConnectionReuseTarget.java", code));

        Path runDir = tempDir.resolve("run");
        SessionConfig cfg = newConfig(runDir, 17L);
        long wallStartNs = System.nanoTime();
        SessionResult res;
        try (TransformingDirClassLoader loader = new TransformingDirClassLoader(
                classesDir, NetworkBoundaryAndTurboTest.class.getClassLoader(), false)) {
            Class<?> cls = Class.forName("sample.ConnectionReuseTarget", true, loader);
            res = runSession(cfg, () -> invokeRun(cls, "run"));
        }
        long wallElapsedMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - wallStartNs);

        assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : "");
        assertTrue(res.replayable);
        assertFalse(res.hadUnmanaged);
        assertTrue(wallElapsedMs < 2000L, "Expected < 2s real wall time, took " + wallElapsedMs + "ms");

        List<CanonicalEvent> checkouts = stepsWithOp(runDir, "NET_CHECKOUT");
        List<CanonicalEvent> returns = stepsWithOp(runDir, "NET_RETURN");
        List<CanonicalEvent> timeouts = stepsWithOp(runDir, "NET_IDLE_TIMEOUT");
        List<CanonicalEvent> cleaners = stepsWithOp(runDir, "NET_CLEANER");

        assertEquals(3, checkouts.size(), "Expected 3 NET_CHECKOUT events");
        assertTrue(returns.size() >= 2, "Expected >= 2 NET_RETURN events");
        assertEquals(1, timeouts.size(), "Expected 1 NET_IDLE_TIMEOUT event");
        assertEquals(1, cleaners.size(), "Expected 1 NET_CLEANER event");

        // Request 1 -> NET_CHECKOUT (reused=false, reuse_count=0, conn=C1) -> NET_RETURN (conn=C1)
        assertTrue(checkouts.get(0).res.contains("conn=C1 "));
        assertTrue(checkouts.get(0).res.contains("reused=false"));
        assertTrue(checkouts.get(0).res.contains("reuse_count=0"));
        assertTrue(returns.get(0).res.contains("conn=C1 "));

        // Request 2 -> NET_CHECKOUT (reused=true, reuse_count=1, conn=C1) -> NET_RETURN (conn=C1)
        assertTrue(checkouts.get(1).res.contains("conn=C1 "));
        assertTrue(checkouts.get(1).res.contains("reused=true"));
        assertTrue(checkouts.get(1).res.contains("reuse_count=1"));
        assertTrue(returns.get(1).res.contains("conn=C1 "));

        // Virtual Thread.sleep(6000) -> NET_IDLE_TIMEOUT + NET_CLEANER for conn=C1 with idle_age_ms >= 5000
        assertTrue(timeouts.get(0).res.contains("conn=C1 "));
        assertTrue(cleaners.get(0).res.contains("conn=C1 "));
        Matcher ageMatcher = IDLE_AGE_MS_PATTERN.matcher(timeouts.get(0).res);
        assertTrue(ageMatcher.find(), "Missing idle_age_ms in " + timeouts.get(0).res);
        long idleAgeMs = Long.parseLong(ageMatcher.group(1));
        assertTrue(idleAgeMs >= 5000L, "Expected idle_age_ms >= 5000, got " + idleAgeMs);

        // Request 3 -> NET_CHECKOUT (reused=false, conn=C2)
        assertTrue(checkouts.get(2).res.contains("conn=C2 "));
        assertTrue(checkouts.get(2).res.contains("reused=false"));

        // Mode.REPLAY produces bit-identical eventHash
        Path replayDir = tempDir.resolve("replay");
        SessionConfig rcfg = replayConfig(replayDir, cfg, runDir);
        try (TransformingDirClassLoader loader2 = new TransformingDirClassLoader(
                classesDir, NetworkBoundaryAndTurboTest.class.getClassLoader(), false)) {
            Class<?> cls2 = Class.forName("sample.ConnectionReuseTarget", true, loader2);
            SessionResult rres = runSession(rcfg, () -> invokeRun(cls2, "run"));
            assertEquals("pass", rres.status, () -> rres.failure != null ? rres.failure.message : "");
            assertEquals(res.eventHash, rres.eventHash);
        }
    }

    // -------------------------------------------------------------------------
    // 3. Remote-failure injection (all 5 FaultActionKinds, stacked nthCall, gRPC, replay)
    // -------------------------------------------------------------------------

    @Test
    void remoteFailureInjectionAllActionsNoLivePeerAndReplayDeterminism(@TempDir Path tempDir)
            throws Throwable {
        Map<String, String> sources = new LinkedHashMap<>();
        sources.put("io/grpc/Status.java", ""
                + "package io.grpc;\n"
                + "public final class Status {\n"
                + "  public enum Code {\n"
                + "    OK(0), UNKNOWN(2), UNAVAILABLE(14), INTERNAL(13);\n"
                + "    private final int value;\n"
                + "    Code(int v) { this.value = v; }\n"
                + "    public int value() { return value; }\n"
                + "  }\n"
                + "  private final Code code;\n"
                + "  private final String description;\n"
                + "  private Status(Code code, String description) {\n"
                + "    this.code = code;\n"
                + "    this.description = description;\n"
                + "  }\n"
                + "  public static Status fromCode(Code code) { return new Status(code, null); }\n"
                + "  public static Status fromCodeValue(int v) {\n"
                + "    for (Code c : Code.values()) if (c.value == v) return new Status(c, null);\n"
                + "    return new Status(Code.UNKNOWN, null);\n"
                + "  }\n"
                + "  public Status withDescription(String desc) { return new Status(code, desc); }\n"
                + "  public Code getCode() { return code; }\n"
                + "  public String getDescription() { return description; }\n"
                + "  public StatusRuntimeException asRuntimeException() { return new StatusRuntimeException(this); }\n"
                + "}\n");
        sources.put("io/grpc/StatusRuntimeException.java", ""
                + "package io.grpc;\n"
                + "public class StatusRuntimeException extends RuntimeException {\n"
                + "  private final Status status;\n"
                + "  public StatusRuntimeException(Status status) {\n"
                + "    super(status != null ? String.valueOf(status.getCode()) : null);\n"
                + "    this.status = status;\n"
                + "  }\n"
                + "  public Status getStatus() { return status; }\n"
                + "}\n");
        sources.put("io/grpc/Metadata.java", ""
                + "package io.grpc;\n"
                + "public final class Metadata {\n"
                + "  public Metadata() {}\n"
                + "}\n");
        sources.put("io/grpc/CallOptions.java", ""
                + "package io.grpc;\n"
                + "public final class CallOptions {\n"
                + "  public static final CallOptions DEFAULT = new CallOptions();\n"
                + "}\n");
        sources.put("io/grpc/MethodDescriptor.java", ""
                + "package io.grpc;\n"
                + "public class MethodDescriptor<ReqT, RespT> {\n"
                + "  private final String fullMethodName;\n"
                + "  public MethodDescriptor(String fullMethodName) { this.fullMethodName = fullMethodName; }\n"
                + "  public String getFullMethodName() { return fullMethodName; }\n"
                + "}\n");
        sources.put("io/grpc/ClientCall.java", ""
                + "package io.grpc;\n"
                + "public abstract class ClientCall<ReqT, RespT> {\n"
                + "  public static abstract class Listener<T> {\n"
                + "    public void onClose(Status status, Metadata trailers) {}\n"
                + "  }\n"
                + "  public abstract void start(Listener<RespT> responseListener, Metadata headers);\n"
                + "}\n");
        sources.put("io/grpc/Channel.java", ""
                + "package io.grpc;\n"
                + "public abstract class Channel {\n"
                + "  public abstract <ReqT, RespT> ClientCall<ReqT, RespT> newCall(\n"
                + "      MethodDescriptor<ReqT, RespT> methodDescriptor, CallOptions callOptions);\n"
                + "  public abstract String authority();\n"
                + "}\n");
        sources.put("sample/FaultInjectionTarget.java", ""
                + "package sample;\n"
                + "import io.grpc.*;\n"
                + "import java.io.*;\n"
                + "import java.net.*;\n"
                + "import java.net.http.*;\n"
                + "import java.util.concurrent.ExecutionException;\n"
                + "public class FaultInjectionTarget {\n"
                + "  public static void runAll() throws Exception {\n"
                + "    // 1. STREAM_RESET\n"
                + "    try {\n"
                + "      new URL(\"http://api.example.com/v1/reset\").openStream();\n"
                + "      throw new AssertionError(\"expected stream_reset IOException\");\n"
                + "    } catch (IOException expected) {\n"
                + "      if (expected.getMessage() == null || !expected.getMessage().contains(\"RST_STREAM\")) {\n"
                + "        throw new AssertionError(\"expected RST_STREAM got: \" + expected.getMessage());\n"
                + "      }\n"
                + "    }\n"
                + "\n"
                + "    // 2. PROTOCOL_ERROR\n"
                + "    try {\n"
                + "      new URL(\"http://api.example.com/v1/proto\").openStream();\n"
                + "      throw new AssertionError(\"expected protocol_error IOException\");\n"
                + "    } catch (IOException expected) {\n"
                + "      if (expected.getMessage() == null || !expected.getMessage().contains(\"PROTOCOL_ERROR\")) {\n"
                + "        throw new AssertionError(\"expected PROTOCOL_ERROR got: \" + expected.getMessage());\n"
                + "      }\n"
                + "    }\n"
                + "\n"
                + "    // 3. CONNECTION_REFUSED\n"
                + "    try {\n"
                + "      new Socket(\"127.0.0.1\", 19991).close();\n"
                + "      throw new AssertionError(\"expected ConnectException\");\n"
                + "    } catch (ConnectException expected) {\n"
                + "      // expected\n"
                + "    }\n"
                + "\n"
                + "    // 4. STATUS_CODE 503 via HttpClient.send AND HttpClient.sendAsync\n"
                + "    HttpClient hc = HttpClient.newHttpClient();\n"
                + "    HttpRequest failReq = HttpRequest.newBuilder(URI.create(\"http://api.example.com/v1/fail\")).GET().build();\n"
                + "    try {\n"
                + "      hc.send(failReq, HttpResponse.BodyHandlers.ofString());\n"
                + "      throw new AssertionError(\"expected HttpClient.send 503 IOException\");\n"
                + "    } catch (IOException expected) {\n"
                + "      if (expected.getMessage() == null || !expected.getMessage().contains(\"503\")) {\n"
                + "        throw new AssertionError(\"expected 503 got: \" + expected.getMessage());\n"
                + "      }\n"
                + "    }\n"
                + "    try {\n"
                + "      hc.sendAsync(failReq, HttpResponse.BodyHandlers.ofString()).get();\n"
                + "      throw new AssertionError(\"expected HttpClient.sendAsync 503 ExecutionException\");\n"
                + "    } catch (ExecutionException expected) {\n"
                + "      Throwable cause = expected.getCause();\n"
                + "      if (!(cause instanceof IOException) || cause.getMessage() == null || !cause.getMessage().contains(\"503\")) {\n"
                + "        throw new AssertionError(\"expected 503 cause got: \" + cause);\n"
                + "      }\n"
                + "    }\n"
                + "\n"
                + "    // 5. DELAY_MS: 350ms virtual clock advance\n"
                + "    long t0 = System.nanoTime();\n"
                + "    try {\n"
                + "      new URL(\"http://127.0.0.1:19991/v1/slow\").openStream();\n"
                + "    } catch (IOException ignored) {\n"
                + "      // dead port 19991 after virtual delay\n"
                + "    }\n"
                + "    long deltaNs = System.nanoTime() - t0;\n"
                + "    if (deltaNs < 350_000_000L) {\n"
                + "      throw new AssertionError(\"expected virtual deltaNs >= 350_000_000 got=\" + deltaNs);\n"
                + "    }\n"
                + "\n"
                + "    // 6. Stacked nthCall rules on same URL\n"
                + "    try {\n"
                + "      new URL(\"http://api.example.com/v1/stacked\").openStream();\n"
                + "      throw new AssertionError(\"expected call 1 503\");\n"
                + "    } catch (IOException expected) {\n"
                + "      if (expected.getMessage() == null || !expected.getMessage().contains(\"503\")) {\n"
                + "        throw new AssertionError(\"call 1 expected 503 got: \" + expected.getMessage());\n"
                + "      }\n"
                + "    }\n"
                + "    try {\n"
                + "      new URL(\"http://api.example.com/v1/stacked\").openStream();\n"
                + "      throw new AssertionError(\"expected call 2 RST_STREAM\");\n"
                + "    } catch (IOException expected) {\n"
                + "      if (expected.getMessage() == null || !expected.getMessage().contains(\"RST_STREAM\")) {\n"
                + "        throw new AssertionError(\"call 2 expected RST_STREAM got: \" + expected.getMessage());\n"
                + "      }\n"
                + "    }\n"
                + "\n"
                + "    // 7. Reflective gRPC fault injection\n"
                + "    final boolean[] underlyingStarted = new boolean[1];\n"
                + "    Channel ch = new Channel() {\n"
                + "      @Override public String authority() { return \"pkg.Greeter\"; }\n"
                + "      @Override public <ReqT, RespT> ClientCall<ReqT, RespT> newCall(\n"
                + "          MethodDescriptor<ReqT, RespT> md, CallOptions opts) {\n"
                + "        return new ClientCall<ReqT, RespT>() {\n"
                + "          @Override public void start(Listener<RespT> l, Metadata h) {\n"
                + "            underlyingStarted[0] = true;\n"
                + "          }\n"
                + "        };\n"
                + "      }\n"
                + "    };\n"
                + "    MethodDescriptor<String, String> md = new MethodDescriptor<>(\"pkg.Greeter/SayHello\");\n"
                + "    final Status[] closedStatus = new Status[1];\n"
                + "    ClientCall.Listener<String> listener = new ClientCall.Listener<String>() {\n"
                + "      @Override public void onClose(Status status, Metadata trailers) {\n"
                + "        closedStatus[0] = status;\n"
                + "      }\n"
                + "    };\n"
                + "    ClientCall<String, String> call = ch.newCall(md, CallOptions.DEFAULT);\n"
                + "    call.start(listener, new Metadata());\n"
                + "    if (underlyingStarted[0]) {\n"
                + "      throw new AssertionError(\"underlying ClientCall.start must not be invoked when fault is injected\");\n"
                + "    }\n"
                + "    if (closedStatus[0] == null || closedStatus[0].getCode() != Status.Code.UNAVAILABLE) {\n"
                + "      throw new AssertionError(\"expected Status.Code.UNAVAILABLE got=\" + closedStatus[0]);\n"
                + "    }\n"
                + "  }\n"
                + "\n"
                + "  public static void runSendAsyncFirstCall() throws Exception {\n"
                + "    HttpClient hc = HttpClient.newHttpClient();\n"
                + "    HttpRequest failReq = HttpRequest.newBuilder(URI.create(\"http://api.example.com/v1/fail\")).GET().build();\n"
                + "    try {\n"
                + "      hc.sendAsync(failReq, HttpResponse.BodyHandlers.ofString()).get();\n"
                + "      throw new AssertionError(\"expected HttpClient.sendAsync 503 ExecutionException\");\n"
                + "    } catch (ExecutionException expected) {\n"
                + "      Throwable cause = expected.getCause();\n"
                + "      if (!(cause instanceof IOException) || cause.getMessage() == null || !cause.getMessage().contains(\"503\")) {\n"
                + "        throw new AssertionError(\"expected 503 cause got: \" + cause);\n"
                + "      }\n"
                + "    }\n"
                + "  }\n"
                + "}\n");

        Path classesDir = tempDir.resolve("classes");
        compileSources(classesDir, sources);

        // Verify sendAsync on nthCall=1 explicitly
        Path asyncDir = tempDir.resolve("async-first");
        SessionConfig asyncCfg = newConfig(asyncDir, 31L);
        asyncCfg.faultSpecs.add(RewindNetworkBoundary.parseInlineRule("http:api.example.com:/v1/fail:1=status_code:503"));
        try (TransformingDirClassLoader loader = new TransformingDirClassLoader(
                classesDir, NetworkBoundaryAndTurboTest.class.getClassLoader(), false)) {
            Class<?> cls = Class.forName("sample.FaultInjectionTarget", true, loader);
            SessionResult asyncRes = runSession(asyncCfg, () -> invokeRun(cls, "runSendAsyncFirstCall"));
            assertEquals("pass", asyncRes.status, () -> asyncRes.failure != null ? asyncRes.failure.message : "");
            assertEquals(1, stepsWithOp(asyncDir, "FAULT_INJECT").size());
        }

        // Full multi-rule scenario + replay determinism
        Path runDir = tempDir.resolve("run");
        SessionConfig cfg = newConfig(runDir, 55L);
        List<String> ruleSpecs = List.of(
                "http:api.example.com:/v1/reset:1=stream_reset",
                "http:api.example.com:/v1/proto:1=protocol_error",
                "socket:127.0.0.1:19991::1=connection_refused",
                "http:api.example.com:/v1/fail:1=status_code:503",
                "http:api.example.com:/v1/fail:2=status_code:503",
                "http:127.0.0.1:19991:/v1/slow:1=delay_ms:350",
                "http:api.example.com:/v1/stacked:1=status_code:503",
                "http:api.example.com:/v1/stacked:2=stream_reset",
                "grpc:pkg.Greeter:/pkg.Greeter/SayHello:1=status_code:UNAVAILABLE"
        );
        for (String spec : ruleSpecs) {
            cfg.faultSpecs.add(RewindNetworkBoundary.parseInlineRule(spec));
        }

        long wallStartNs = System.nanoTime();
        SessionResult res;
        try (TransformingDirClassLoader loader = new TransformingDirClassLoader(
                classesDir, NetworkBoundaryAndTurboTest.class.getClassLoader(), false)) {
            Class<?> cls = Class.forName("sample.FaultInjectionTarget", true, loader);
            res = runSession(cfg, () -> invokeRun(cls, "runAll"));
        }
        long wallElapsedMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - wallStartNs);

        assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : "");
        assertTrue(res.replayable);
        assertFalse(res.hadUnmanaged);
        assertTrue(wallElapsedMs < 2000L, "Expected < 2s wall time, took " + wallElapsedMs + "ms");

        List<CanonicalEvent> faultEvents = stepsWithOp(runDir, "FAULT_INJECT");
        assertEquals(9, faultEvents.size(), "Expected 9 FAULT_INJECT events");

        Path replayDir = tempDir.resolve("replay");
        SessionConfig rcfg = replayConfig(replayDir, cfg, runDir);
        try (TransformingDirClassLoader loader2 = new TransformingDirClassLoader(
                classesDir, NetworkBoundaryAndTurboTest.class.getClassLoader(), false)) {
            Class<?> cls2 = Class.forName("sample.FaultInjectionTarget", true, loader2);
            SessionResult rres = runSession(rcfg, () -> invokeRun(cls2, "runAll"));
            assertEquals("pass", rres.status, () -> rres.failure != null ? rres.failure.message : "");
            assertEquals(res.eventHash, rres.eventHash);
        }
    }

    // -------------------------------------------------------------------------
    // 4. Turbo prefix replay/fork bit-identical eventHash + RewindRunner JSON parsing
    // -------------------------------------------------------------------------

    @Test
    void turboPrefixUntilStepProducesBitIdenticalEventHash(@TempDir Path tempDir) throws Throwable {
        String code = ""
                + "package sample;\n"
                + "import java.util.concurrent.locks.ReentrantLock;\n"
                + "public class TurboTarget {\n"
                + "  static final ReentrantLock lock = new ReentrantLock();\n"
                + "  static final Object mon = new Object();\n"
                + "  static int lockSum = 0;\n"
                + "  static int monSum = 0;\n"
                + "  public static void run() throws Exception {\n"
                + "    lockSum = 0;\n"
                + "    monSum = 0;\n"
                + "    Thread t1 = new Thread(() -> {\n"
                + "      for (int i = 0; i < 12; i++) {\n"
                + "        lock.lock();\n"
                + "        try {\n"
                + "          lockSum = lockSum + 1;\n"
                + "        } finally {\n"
                + "          lock.unlock();\n"
                + "        }\n"
                + "        synchronized (mon) {\n"
                + "          monSum = monSum + 2;\n"
                + "        }\n"
                + "      }\n"
                + "    }, \"turbo-t1\");\n"
                + "    Thread t2 = new Thread(() -> {\n"
                + "      for (int i = 0; i < 12; i++) {\n"
                + "        lock.lock();\n"
                + "        try {\n"
                + "          lockSum = lockSum + 3;\n"
                + "        } finally {\n"
                + "          lock.unlock();\n"
                + "        }\n"
                + "        synchronized (mon) {\n"
                + "          monSum = monSum + 4;\n"
                + "        }\n"
                + "      }\n"
                + "    }, \"turbo-t2\");\n"
                + "    t1.start();\n"
                + "    t2.start();\n"
                + "    t1.join();\n"
                + "    t2.join();\n"
                + "    if (lockSum != 48 || monSum != 72) {\n"
                + "      throw new AssertionError(\"unexpected sums: \" + lockSum + \"/\" + monSum);\n"
                + "    }\n"
                + "  }\n"
                + "}\n";

        Path classesDir = tempDir.resolve("classes");
        compileSources(classesDir, Collections.singletonMap("sample/TurboTarget.java", code));

        // Verify clean race-free & cycle-free trace with detectRaces=true, detectLockCycles=true
        Path checkedDir = tempDir.resolve("checked-run");
        SessionConfig checkedCfg = newConfig(checkedDir, 42L);
        checkedCfg.detectRaces = true;
        checkedCfg.detectLockCycles = true;
        try (TransformingDirClassLoader loader = new TransformingDirClassLoader(
                classesDir, NetworkBoundaryAndTurboTest.class.getClassLoader(), false)) {
            Class<?> cls = Class.forName("sample.TurboTarget", true, loader);
            SessionResult checkedRes = runSession(checkedCfg, () -> invokeRun(cls, "run"));
            assertEquals("pass", checkedRes.status, () -> checkedRes.failure != null ? checkedRes.failure.message : "");
            assertTrue(checkedRes.steps >= 100, "Expected >= 100 steps, got " + checkedRes.steps);
        }

        // Parent run (detectRaces=false, detectLockCycles=false)
        Path parentDir = tempDir.resolve("parent-run");
        SessionConfig parentCfg = newConfig(parentDir, 42L);
        parentCfg.detectRaces = false;
        parentCfg.detectLockCycles = false;
        SessionResult parentRes;
        try (TransformingDirClassLoader loader = new TransformingDirClassLoader(
                classesDir, NetworkBoundaryAndTurboTest.class.getClassLoader(), false)) {
            Class<?> cls = Class.forName("sample.TurboTarget", true, loader);
            parentRes = runSession(parentCfg, () -> invokeRun(cls, "run"));
        }
        assertEquals("pass", parentRes.status, () -> parentRes.failure != null ? parentRes.failure.message : "");
        assertTrue(parentRes.steps >= 100, "Expected >= 100 steps, got " + parentRes.steps);

        long halfSteps = parentRes.steps / 2L;

        // Mode.REPLAY: turboPrefixUntilStep = 0 vs turboPrefixUntilStep = parentRes.steps / 2
        Path replayFullDir = tempDir.resolve("replay-full");
        SessionConfig replayFullCfg = replayConfig(replayFullDir, parentCfg, parentDir);
        replayFullCfg.turboPrefixUntilStep = 0L;
        SessionResult replayFullRes;
        try (TransformingDirClassLoader loader = new TransformingDirClassLoader(
                classesDir, NetworkBoundaryAndTurboTest.class.getClassLoader(), false)) {
            Class<?> cls = Class.forName("sample.TurboTarget", true, loader);
            replayFullRes = runSession(replayFullCfg, () -> invokeRun(cls, "run"));
        }

        Path replayTurboDir = tempDir.resolve("replay-turbo");
        SessionConfig replayTurboCfg = replayConfig(replayTurboDir, parentCfg, parentDir);
        replayTurboCfg.turboPrefixUntilStep = halfSteps;
        SessionResult replayTurboRes;
        try (TransformingDirClassLoader loader = new TransformingDirClassLoader(
                classesDir, NetworkBoundaryAndTurboTest.class.getClassLoader(), false)) {
            Class<?> cls = Class.forName("sample.TurboTarget", true, loader);
            replayTurboRes = runSession(replayTurboCfg, () -> invokeRun(cls, "run"));
        }

        assertEquals("pass", replayFullRes.status);
        assertEquals("pass", replayTurboRes.status);
        assertEquals(replayFullRes.steps, replayTurboRes.steps);
        assertEquals(replayFullRes.eventHash, replayTurboRes.eventHash);
        assertEquals(parentRes.eventHash, replayTurboRes.eventHash);

        // Mode.FORK (forkFromStep = parentRes.steps / 2, seed = 99L):
        // turboPrefixUntilStep = 0 vs turboPrefixUntilStep = forkFromStep
        Path forkFullDir = tempDir.resolve("fork-full");
        SessionConfig forkFullCfg = forkConfig(forkFullDir, parentCfg, parentDir, halfSteps, 99L);
        forkFullCfg.turboPrefixUntilStep = 0L;
        SessionResult forkFullRes;
        try (TransformingDirClassLoader loader = new TransformingDirClassLoader(
                classesDir, NetworkBoundaryAndTurboTest.class.getClassLoader(), false)) {
            Class<?> cls = Class.forName("sample.TurboTarget", true, loader);
            forkFullRes = runSession(forkFullCfg, () -> invokeRun(cls, "run"));
        }

        Path forkTurboDir = tempDir.resolve("fork-turbo");
        SessionConfig forkTurboCfg = forkConfig(forkTurboDir, parentCfg, parentDir, halfSteps, 99L);
        forkTurboCfg.turboPrefixUntilStep = halfSteps;
        SessionResult forkTurboRes;
        try (TransformingDirClassLoader loader = new TransformingDirClassLoader(
                classesDir, NetworkBoundaryAndTurboTest.class.getClassLoader(), false)) {
            Class<?> cls = Class.forName("sample.TurboTarget", true, loader);
            forkTurboRes = runSession(forkTurboCfg, () -> invokeRun(cls, "run"));
        }

        assertEquals("pass", forkFullRes.status);
        assertEquals("pass", forkTurboRes.status);
        assertEquals(forkFullRes.steps, forkTurboRes.steps);
        assertEquals(forkFullRes.eventHash, forkTurboRes.eventHash);
    }

    @Test
    void runnerConfigJsonParsing() throws IOException {
        String json = "{"
                + "\"runId\":\"track-c-d-cfg\","
                + "\"seed\":123,"
                + "\"portIsolation\":true,"
                + "\"portRangeStart\":24500,"
                + "\"portRangeEnd\":24531,"
                + "\"netIdleTimeoutMs\":7500,"
                + "\"faultSpecs\":["
                + "\"http:api.example.com:/v1/fail:1=status_code:503\","
                + "\"grpc:pkg.Greeter:/pkg.Greeter/SayHello:1=status_code:UNAVAILABLE\","
                + "\"http:127.0.0.1:19991:/v1/slow:1=delay_ms:350\""
                + "],"
                + "\"turboPrefixUntilStep\":250"
                + "}";

        Map<String, Object> parsed = RewindRunner.parseJsonObject(json);
        SessionConfig cfg = RewindRunner.buildConfig(parsed);

        assertEquals("track-c-d-cfg", cfg.runId);
        assertEquals(123L, cfg.seed);
        assertTrue(cfg.portIsolation);
        assertEquals(Integer.valueOf(24500), cfg.portRangeStart);
        assertEquals(Integer.valueOf(24531), cfg.portRangeEnd);
        assertEquals(7_500_000_000L, cfg.netIdleTimeoutNs);
        assertEquals(250L, cfg.turboPrefixUntilStep);

        assertEquals(3, cfg.faultSpecs.size());

        FaultRule r0 = cfg.faultSpecs.get(0);
        assertEquals(FaultBoundary.HTTP, r0.boundary);
        assertEquals("api.example.com", r0.authority);
        assertEquals("/v1/fail", r0.pathOrMethod);
        assertEquals(Integer.valueOf(1), r0.nthCall);
        assertEquals(FaultActionKind.STATUS_CODE, r0.actionKind);
        assertEquals("503", r0.statusCode);

        FaultRule r1 = cfg.faultSpecs.get(1);
        assertEquals(FaultBoundary.GRPC, r1.boundary);
        assertEquals("pkg.Greeter", r1.authority);
        assertEquals("/pkg.Greeter/SayHello", r1.pathOrMethod);
        assertEquals(Integer.valueOf(1), r1.nthCall);
        assertEquals(FaultActionKind.STATUS_CODE, r1.actionKind);
        assertEquals("UNAVAILABLE", r1.statusCode);

        FaultRule r2 = cfg.faultSpecs.get(2);
        assertEquals(FaultBoundary.HTTP, r2.boundary);
        assertEquals("127.0.0.1:19991", r2.authority);
        assertEquals("/v1/slow", r2.pathOrMethod);
        assertEquals(Integer.valueOf(1), r2.nthCall);
        assertEquals(FaultActionKind.DELAY_MS, r2.actionKind);
        assertEquals(350L, r2.delayMs);
    }

    // -------------------------------------------------------------------------
    // 5. Fault telemetry & deterministic in-memory HTTP/gRPC response replay
    // -------------------------------------------------------------------------

    @Test
    void faultTelemetryTargetNotReachedWhenNoClientCallInvoked(@TempDir Path tempDir) throws IOException {
        List<FaultRule> rules = RewindNetworkBoundary.parseFaultSpecString(
                "http:api.example.com:/v1/orders:1=status_code:503");
        RewindNetworkBoundary boundary = new RewindNetworkBoundary(
                false, null, null, RewindNetworkBoundary.DEFAULT_IDLE_TIMEOUT_NS, rules, null);

        assertTrue(boundary.hasConfiguredFaultRules());
        assertFalse(boundary.isTargetCallReached());
        assertEquals(0L, boundary.getTargetCallCount());
        assertFalse(boundary.isFaultMatched());
        assertEquals(0L, boundary.getFaultMatchCount());
        assertFalse(boundary.isFaultInjected());
        assertEquals(0L, boundary.getFaultInjectCount());
        assertTrue(boundary.getMatchedRules().isEmpty());
        assertTrue(boundary.getObservedCalls().isEmpty());

        boundary.writeFaultTelemetry(tempDir.toFile());
        Path telemetryFile = tempDir.resolve("fault-telemetry.json");
        assertTrue(Files.isRegularFile(telemetryFile));

        String json = Files.readString(telemetryFile, StandardCharsets.UTF_8);
        Map<String, Object> parsed = RewindRunner.parseJsonObject(json);
        assertEquals(Boolean.TRUE, parsed.get("configured"));
        assertEquals(1L, ((Number) parsed.get("ruleCount")).longValue());
        assertEquals(Boolean.FALSE, parsed.get("targetCallReached"));
        assertEquals(0L, ((Number) parsed.get("targetCallCount")).longValue());
        assertEquals(Boolean.FALSE, parsed.get("faultMatched"));
        assertEquals(0L, ((Number) parsed.get("faultMatchCount")).longValue());
        assertEquals(Boolean.FALSE, parsed.get("faultInjected"));
        assertEquals(0L, ((Number) parsed.get("faultInjectCount")).longValue());
        assertTrue(((List<?>) parsed.get("matchedRules")).isEmpty());
        assertTrue(((List<?>) parsed.get("observedCalls")).isEmpty());
    }

    @Test
    void faultTelemetryTargetReachedNotMatchedAndThenMatchedAndInjected() throws IOException {
        List<FaultRule> rules = RewindNetworkBoundary.parseFaultSpecString(
                "http:api.example.com:/v1/orders:2=status_code:503");
        RewindNetworkBoundary boundary = new RewindNetworkBoundary(
                false, null, null, RewindNetworkBoundary.DEFAULT_IDLE_TIMEOUT_NS, rules, null);

        // Call 1: different host/path -> target boundary reached, not matched
        boundary.checkAndInjectFault("http", "other.example.com", "/health", "Test.java:10");
        assertTrue(boundary.isTargetCallReached());
        assertEquals(1L, boundary.getTargetCallCount());
        assertFalse(boundary.isFaultMatched());
        assertFalse(boundary.isFaultInjected());

        // Call 2: target authority/path, nthCall=1 (rule wants nthCall=2) -> reached, not matched
        boundary.checkAndInjectFault("http", "api.example.com", "/v1/orders", "Test.java:20");
        assertTrue(boundary.isTargetCallReached());
        assertEquals(2L, boundary.getTargetCallCount());
        assertFalse(boundary.isFaultMatched());
        assertFalse(boundary.isFaultInjected());

        // Call 3: target authority/path, nthCall=2 -> matched & injected
        IOException injected = assertThrows(IOException.class,
                () -> boundary.checkAndInjectFault("http", "api.example.com", "/v1/orders", "Test.java:30"));
        assertTrue(injected.getMessage().contains("503"));

        assertTrue(boundary.isTargetCallReached());
        assertEquals(3L, boundary.getTargetCallCount());
        assertTrue(boundary.isFaultMatched());
        assertEquals(1L, boundary.getFaultMatchCount());
        assertTrue(boundary.isFaultInjected());
        assertEquals(1L, boundary.getFaultInjectCount());

        assertEquals(
                List.of("#0 http:api.example.com:/v1/orders:2=status_code:503"),
                boundary.getMatchedRules());
        assertEquals(
                List.of(
                        "http|other.example.com|/health",
                        "http|api.example.com|/v1/orders",
                        "http|api.example.com|/v1/orders"),
                boundary.getObservedCalls());
    }

    @Test
    @SuppressWarnings("unchecked")
    void replayResponseHttpUrlConnectionAndHttpClientWithoutLiveServer() throws Exception {
        String specJson = "{"
                + "\"schemaVersion\":\"rewind-fault-spec/v1\","
                + "\"rules\":[{"
                + "  \"boundary\":\"http\","
                + "  \"authority\":\"nonexistent.invalid:9999\","
                + "  \"pathOrMethod\":\"/v1/orders\","
                + "  \"action\":{"
                + "    \"kind\":\"replay_response\","
                + "    \"httpStatus\":200,"
                + "    \"headers\":{\"Content-Type\":\"application/json\",\"X-Rewind\":\"replayed\"},"
                + "    \"body\":\"{\\\"ok\\\":true}\""
                + "  }"
                + "}]}";
        List<FaultRule> rules = RewindNetworkBoundary.parseFaultSpecString(specJson);
        RewindNetworkBoundary boundary = new RewindNetworkBoundary(
                false, null, null, RewindNetworkBoundary.DEFAULT_IDLE_TIMEOUT_NS, rules, null);

        // 1. HttpURLConnection replay without touching live network
        HttpURLConnection conn = boundary.tryReplayUrlConnection(
                new URL("http://nonexistent.invalid:9999/v1/orders"), "Test.java:10");
        assertNotNull(conn);
        assertEquals(200, conn.getResponseCode());
        assertEquals("application/json", conn.getHeaderField("content-type"));
        assertEquals("replayed", conn.getHeaderField("X-Rewind"));
        try (InputStream is = conn.getInputStream()) {
            String body = new String(is.readAllBytes(), StandardCharsets.UTF_8);
            assertEquals("{\"ok\":true}", body);
        }
        assertTrue(boundary.isTargetCallReached());
        assertTrue(boundary.isFaultMatched());
        assertTrue(boundary.isFaultInjected());
        assertEquals(1L, boundary.getFaultInjectCount());

        // 2. java.net.http.HttpClient (HttpRequest -> HttpResponse) replay without touching live network
        HttpRequest req = HttpRequest.newBuilder(
                URI.create("http://nonexistent.invalid:9999/v1/orders")).GET().build();
        Object respObj = boundary.tryReplayHttpRequest(req, HttpResponse.BodyHandlers.ofString(), "Test.java:20");
        assertNotNull(respObj);
        assertTrue(respObj instanceof HttpResponse);
        HttpResponse<String> resp = (HttpResponse<String>) respObj;
        assertEquals(200, resp.statusCode());
        assertEquals("{\"ok\":true}", resp.body());
        assertEquals("replayed", resp.headers().firstValue("X-Rewind").orElse(null));
        assertEquals(2L, boundary.getFaultMatchCount());
        assertEquals(2L, boundary.getFaultInjectCount());
    }

    private static RewindNetworkBoundary replayOrdersBoundary() {
        String specJson = "{"
                + "\"schemaVersion\":\"rewind-fault-spec/v1\","
                + "\"rules\":[{"
                + "  \"boundary\":\"http\","
                + "  \"authority\":\"nonexistent.invalid:9999\","
                + "  \"pathOrMethod\":\"/v1/orders\","
                + "  \"action\":{\"kind\":\"replay_response\",\"httpStatus\":200,\"body\":\"{\\\"ok\\\":true}\"}"
                + "}]}";
        return new RewindNetworkBoundary(false, null, null, RewindNetworkBoundary.DEFAULT_IDLE_TIMEOUT_NS,
                RewindNetworkBoundary.parseFaultSpecString(specJson), null);
    }

    /** Records every Flow signal; {@code onSub} decides what to do with the subscription. */
    private static class ProbeBodySubscriber implements HttpResponse.BodySubscriber<String> {
        final List<String> signals = Collections.synchronizedList(new ArrayList<>());
        final java.util.concurrent.CompletableFuture<String> body = new java.util.concurrent.CompletableFuture<>();
        final java.util.function.BiConsumer<ProbeBodySubscriber, java.util.concurrent.Flow.Subscription> onSub;
        volatile java.util.concurrent.Flow.Subscription subscription;

        ProbeBodySubscriber(
                java.util.function.BiConsumer<ProbeBodySubscriber, java.util.concurrent.Flow.Subscription> onSub) {
            this.onSub = onSub;
        }

        @Override
        public java.util.concurrent.CompletionStage<String> getBody() {
            return body;
        }

        @Override
        public void onSubscribe(java.util.concurrent.Flow.Subscription s) {
            subscription = s;
            signals.add("subscribe");
            onSub.accept(this, s);
        }

        @Override
        public void onNext(List<java.nio.ByteBuffer> item) {
            StringBuilder sb = new StringBuilder();
            for (java.nio.ByteBuffer b : item) {
                sb.append(StandardCharsets.UTF_8.decode(b.duplicate()));
            }
            signals.add("next:" + sb);
        }

        @Override
        public void onError(Throwable t) {
            signals.add("error:" + t.getClass().getSimpleName());
            body.completeExceptionally(t);
        }

        @Override
        public void onComplete() {
            signals.add("complete");
            body.complete("completed");
        }
    }

    /** A2:NET-15: replayed body delivery must honour Flow demand and cancellation. */
    @Test
    @org.junit.jupiter.api.Timeout(60)
    @SuppressWarnings("unchecked")
    void replayResponseHttpClientBodySubscriberHonoursDemandAndCancel() throws Exception {
        RewindNetworkBoundary boundary = replayOrdersBoundary();
        HttpRequest req = HttpRequest.newBuilder(
                URI.create("http://nonexistent.invalid:9999/v1/orders")).GET().build();

        // No demand signalled: nothing may be pushed; the body completes on its own terms.
        ProbeBodySubscriber lazy = new ProbeBodySubscriber((p, s) -> p.body.complete("no-demand"));
        HttpResponse<String> lazyResp = (HttpResponse<String>) boundary.tryReplayHttpRequest(
                req, (HttpResponse.BodyHandler<String>) info -> lazy, "Test.java:30");
        assertEquals("no-demand", lazyResp.body());
        assertEquals(List.of("subscribe"), lazy.signals, "onNext/onComplete delivered without demand");
        // Demand arriving later drives delivery.
        lazy.subscription.request(1);
        assertEquals(List.of("subscribe", "next:{\"ok\":true}", "complete"), lazy.signals);

        // Cancelled in onSubscribe: nothing may be delivered, now or after a later request.
        ProbeBodySubscriber cancelling = new ProbeBodySubscriber((p, s) -> {
            s.cancel();
            p.body.complete("cancelled");
        });
        HttpResponse<String> cancelResp = (HttpResponse<String>) boundary.tryReplayHttpRequest(
                req, (HttpResponse.BodyHandler<String>) info -> cancelling, "Test.java:31");
        assertEquals("cancelled", cancelResp.body());
        cancelling.subscription.request(1);
        assertEquals(List.of("subscribe"), cancelling.signals, "signals delivered after cancel");

        // Reactive Streams 3.9: non-positive demand is signalled as onError(IllegalArgumentException).
        ProbeBodySubscriber zeroDemand = new ProbeBodySubscriber((p, s) -> s.request(0));
        IOException zeroErr = assertThrows(IOException.class,
                () -> boundary.tryReplayHttpRequest(req, (HttpResponse.BodyHandler<String>) info -> zeroDemand,"Test.java:32"));
        assertTrue(zeroErr.getCause() instanceof IllegalArgumentException, () -> "cause=" + zeroErr.getCause());
        assertEquals(List.of("subscribe", "error:IllegalArgumentException"), zeroDemand.signals);

        // The standard handlers still materialize the replayed body.
        HttpResponse<byte[]> bytes = (HttpResponse<byte[]>) boundary.tryReplayHttpRequest(
                req, HttpResponse.BodyHandlers.ofByteArray(), "Test.java:33");
        assertEquals("{\"ok\":true}", new String(bytes.body(), StandardCharsets.UTF_8));
        HttpResponse<InputStream> stream = (HttpResponse<InputStream>) boundary.tryReplayHttpRequest(
                req, HttpResponse.BodyHandlers.ofInputStream(), "Test.java:34");
        try (InputStream is = stream.body()) {
            assertEquals("{\"ok\":true}", new String(is.readAllBytes(), StandardCharsets.UTF_8));
        }
    }

    /** A2:NET-15: a failing body handler or an abort must not be swallowed into a guessed String body. */
    @Test
    @org.junit.jupiter.api.Timeout(60)
    void replayResponseHttpClientPropagatesBodyHandlerFailureAndAbort() {
        RewindNetworkBoundary boundary = replayOrdersBoundary();
        HttpRequest req = HttpRequest.newBuilder(
                URI.create("http://nonexistent.invalid:9999/v1/orders")).GET().build();

        HttpResponse.BodyHandler<String> failing = info -> {
            throw new IllegalStateException("boom");
        };
        IOException err = assertThrows(IOException.class,
                () -> boundary.tryReplayHttpRequest(req, failing, "Test.java:40"));
        Throwable root = err;
        while (root.getCause() != null && root.getCause() != root) {
            root = root.getCause();
        }
        assertTrue(root instanceof IllegalStateException && "boom".equals(root.getMessage()),
                () -> "unexpected root cause: " + err);

        HttpResponse.BodySubscriber<String> failingOnNext = new ProbeBodySubscriber((p, s) -> s.request(1)) {
            @Override
            public void onNext(List<java.nio.ByteBuffer> item) {
                throw new IllegalStateException("onNext boom");
            }
        };
        assertThrows(IOException.class,
                () -> boundary.tryReplayHttpRequest(req, (HttpResponse.BodyHandler<String>) info -> failingOnNext,"Test.java:41"));

        HttpResponse.BodyHandler<String> aborting = info -> {
            throw new dev.rewind.rt.RewindAbortError("deadlock", "session aborted");
        };
        assertThrows(dev.rewind.rt.RewindAbortError.class,
                () -> boundary.tryReplayHttpRequest(req, aborting, "Test.java:42"));
    }

    private static int connectTarget(RewindNetworkBoundary b, int logicalPort) {
        return ((InetSocketAddress) b.translateConnectEndpoint(
                new InetSocketAddress("127.0.0.1", logicalPort))).getPort();
    }

    /** A2:NET-11: a still-bound logical port must collide, and closed translations must not reach new listeners. */
    @Test
    void portIsolationRejectsDoubleLogicalBindAndNeverRoutesClosedPortToNewListener() {
        // Double bind: only the occupied physical port is offered, so the real bind fails with BindException.
        RewindNetworkBoundary b = new RewindNetworkBoundary(
                true, 20000, 20003, RewindNetworkBoundary.DEFAULT_IDLE_TIMEOUT_NS, null, null);
        int p1 = b.candidateBindPorts(8080).get(0);
        b.recordBindSuccess(8080, p1);
        assertEquals(List.of(p1), b.candidateBindPorts(8080));
        assertEquals(p1, connectTarget(b, 8080));
        // After close, the same logical port deterministically reuses its physical port first.
        b.releaseBoundPort(p1);
        assertEquals(p1, b.candidateBindPorts(8080).get(0).intValue());

        // Closed translation is not handed to another logical port while free ports remain.
        RewindNetworkBoundary c = new RewindNetworkBoundary(
                true, 20000, 20001, RewindNetworkBoundary.DEFAULT_IDLE_TIMEOUT_NS, null, null);
        int q1 = c.candidateBindPorts(8080).get(0);
        c.recordBindSuccess(8080, q1);
        c.releaseBoundPort(q1);
        List<Integer> for9090 = c.candidateBindPorts(9090);
        assertNotEquals(q1, for9090.get(0).intValue(), () -> "tombstone offered first: " + for9090);
        assertEquals(q1, for9090.get(for9090.size() - 1).intValue());

        // When the tombstone is the only free port, reusing it drops the closed port's translation.
        RewindNetworkBoundary d = new RewindNetworkBoundary(
                true, 20000, 20001, RewindNetworkBoundary.DEFAULT_IDLE_TIMEOUT_NS, null, null);
        int r1 = d.candidateBindPorts(8080).get(0);
        d.recordBindSuccess(8080, r1);
        int other = d.candidateBindPorts(7001).get(0);
        assertNotEquals(r1, other);
        d.recordBindSuccess(7001, other);
        d.releaseBoundPort(r1);
        int r2 = d.candidateBindPorts(9090).get(0);
        assertEquals(r1, r2);
        d.recordBindSuccess(9090, r2);
        assertEquals(r2, connectTarget(d, 9090));
        assertEquals(8080, connectTarget(d, 8080), "closed logical 8080 still routes to 9090's listener");
        assertEquals(9090, d.toLogicalPort(r2));
    }

    @Test
    void replayResponseGrpcWithoutLiveServer(@TempDir Path tempDir) throws Throwable {
        Map<String, String> sources = new LinkedHashMap<>();
        sources.put("io/grpc/Status.java", ""
                + "package io.grpc;\n"
                + "public final class Status {\n"
                + "  public enum Code {\n"
                + "    OK(0), UNKNOWN(2), UNAVAILABLE(14), INTERNAL(13);\n"
                + "    private final int value;\n"
                + "    Code(int v) { this.value = v; }\n"
                + "    public int value() { return value; }\n"
                + "  }\n"
                + "  private final Code code;\n"
                + "  private final String description;\n"
                + "  private Status(Code code, String description) {\n"
                + "    this.code = code;\n"
                + "    this.description = description;\n"
                + "  }\n"
                + "  public static Status fromCode(Code code) { return new Status(code, null); }\n"
                + "  public static Status fromCodeValue(int v) {\n"
                + "    for (Code c : Code.values()) if (c.value == v) return new Status(c, null);\n"
                + "    return new Status(Code.UNKNOWN, null);\n"
                + "  }\n"
                + "  public Status withDescription(String desc) { return new Status(code, desc); }\n"
                + "  public Code getCode() { return code; }\n"
                + "  public String getDescription() { return description; }\n"
                + "}\n");
        sources.put("io/grpc/Metadata.java", ""
                + "package io.grpc;\n"
                + "public final class Metadata {\n"
                + "  public Metadata() {}\n"
                + "}\n");
        sources.put("io/grpc/CallOptions.java", ""
                + "package io.grpc;\n"
                + "public final class CallOptions {\n"
                + "  public static final CallOptions DEFAULT = new CallOptions();\n"
                + "}\n");
        sources.put("io/grpc/MethodDescriptor.java", ""
                + "package io.grpc;\n"
                + "public class MethodDescriptor<ReqT, RespT> {\n"
                + "  private final String fullMethodName;\n"
                + "  public MethodDescriptor(String fullMethodName) { this.fullMethodName = fullMethodName; }\n"
                + "  public String getFullMethodName() { return fullMethodName; }\n"
                + "}\n");
        sources.put("io/grpc/ClientCall.java", ""
                + "package io.grpc;\n"
                + "public abstract class ClientCall<ReqT, RespT> {\n"
                + "  public static abstract class Listener<T> {\n"
                + "    public void onHeaders(Metadata headers) {}\n"
                + "    public void onMessage(T message) {}\n"
                + "    public void onClose(Status status, Metadata trailers) {}\n"
                + "  }\n"
                + "  public abstract void start(Listener<RespT> responseListener, Metadata headers);\n"
                + "}\n");
        sources.put("io/grpc/Channel.java", ""
                + "package io.grpc;\n"
                + "public abstract class Channel {\n"
                + "  public abstract <ReqT, RespT> ClientCall<ReqT, RespT> newCall(\n"
                + "      MethodDescriptor<ReqT, RespT> methodDescriptor, CallOptions callOptions);\n"
                + "  public abstract String authority();\n"
                + "}\n");
        sources.put("sample/GrpcReplayTarget.java", ""
                + "package sample;\n"
                + "import dev.rewind.rt.RewindNetworkBoundary;\n"
                + "import io.grpc.*;\n"
                + "public class GrpcReplayTarget {\n"
                + "  public static void run() {\n"
                + "    final boolean[] underlyingStarted = new boolean[1];\n"
                + "    Channel ch = new Channel() {\n"
                + "      @Override public String authority() { return \"orders.Service\"; }\n"
                + "      @Override public <ReqT, RespT> ClientCall<ReqT, RespT> newCall(\n"
                + "          MethodDescriptor<ReqT, RespT> md, CallOptions opts) {\n"
                + "        return new ClientCall<ReqT, RespT>() {\n"
                + "          @Override public void start(Listener<RespT> l, Metadata h) {\n"
                + "            underlyingStarted[0] = true;\n"
                + "          }\n"
                + "        };\n"
                + "      }\n"
                + "    };\n"
                + "    MethodDescriptor<String, String> md = new MethodDescriptor<>(\"orders.Service/CreateOrder\");\n"
                + "    final boolean[] headersCalled = new boolean[1];\n"
                + "    final String[] receivedMsg = new String[1];\n"
                + "    final Status[] closedStatus = new Status[1];\n"
                + "    ClientCall.Listener<String> listener = new ClientCall.Listener<String>() {\n"
                + "      @Override public void onHeaders(Metadata headers) { headersCalled[0] = true; }\n"
                + "      @Override public void onMessage(String message) { receivedMsg[0] = message; }\n"
                + "      @Override public void onClose(Status status, Metadata trailers) { closedStatus[0] = status; }\n"
                + "    };\n"
                + "    Object call = RewindNetworkBoundary.grpcChannelNewCall(\n"
                + "        ch, md, CallOptions.DEFAULT, \"GrpcReplayTarget.java\", 30);\n"
                + "    RewindNetworkBoundary.grpcClientCallStart(\n"
                + "        call, listener, new Metadata(), \"GrpcReplayTarget.java\", 31);\n"
                + "    if (underlyingStarted[0]) {\n"
                + "      throw new AssertionError(\"underlying ClientCall.start must not be invoked when replayed\");\n"
                + "    }\n"
                + "    if (!headersCalled[0]) {\n"
                + "      throw new AssertionError(\"expected listener.onHeaders to be invoked\");\n"
                + "    }\n"
                + "    if (!\"{\\\"orderId\\\":42}\".equals(receivedMsg[0])) {\n"
                + "      throw new AssertionError(\"expected payload {\\\"orderId\\\":42}, got=\" + receivedMsg[0]);\n"
                + "    }\n"
                + "    if (closedStatus[0] == null || closedStatus[0].getCode() != Status.Code.OK) {\n"
                + "      throw new AssertionError(\"expected Status.Code.OK, got=\" + closedStatus[0]);\n"
                + "    }\n"
                + "  }\n"
                + "}\n");

        Path classesDir = tempDir.resolve("grpc-classes");
        compileSources(classesDir, sources);

        String specJson = "{"
                + "\"schemaVersion\":\"rewind-fault-spec/v1\","
                + "\"rules\":[{"
                + "  \"boundary\":\"grpc\","
                + "  \"authority\":\"orders.Service\","
                + "  \"pathOrMethod\":\"/orders.Service/CreateOrder\","
                + "  \"action\":{"
                + "    \"kind\":\"replay_response\","
                + "    \"grpcStatus\":\"OK\","
                + "    \"grpcPayload\":\"{\\\"orderId\\\":42}\""
                + "  }"
                + "}]}";
        List<FaultRule> rules = RewindNetworkBoundary.parseFaultSpecString(specJson);
        RewindNetworkBoundary boundary = new RewindNetworkBoundary(
                false, null, null, RewindNetworkBoundary.DEFAULT_IDLE_TIMEOUT_NS, rules, null);

        RewindNetworkBoundary.setCurrentForSession(boundary);
        try (URLClassLoader loader = new URLClassLoader(
                new URL[]{classesDir.toUri().toURL()}, NetworkBoundaryAndTurboTest.class.getClassLoader())) {
            Class<?> cls = Class.forName("sample.GrpcReplayTarget", true, loader);
            invokeRun(cls, "run");
        } finally {
            RewindNetworkBoundary.setCurrentForSession(null);
        }

        assertTrue(boundary.isTargetCallReached());
        assertTrue(boundary.isFaultMatched());
        assertTrue(boundary.isFaultInjected());
        assertEquals(1L, boundary.getTargetCallCount());
        assertEquals(1L, boundary.getFaultMatchCount());
        assertEquals(1L, boundary.getFaultInjectCount());
    }

    @Test
    void urlOpenConnectionReplayAndSingleFaultEvaluationWithoutDoubleCounting() throws Exception {
        // 1. url.openConnection() + getResponseCode() + getInputStream() with REPLAY_RESPONSE
        String replaySpec = "{"
                + "\"schemaVersion\":\"rewind-fault-spec/v1\","
                + "\"rules\":[{"
                + "  \"boundary\":\"http\","
                + "  \"authority\":\"nonexistent.invalid:9999\","
                + "  \"pathOrMethod\":\"/v1/orders\","
                + "  \"action\":{"
                + "    \"kind\":\"replay_response\","
                + "    \"httpStatus\":200,"
                + "    \"headers\":{\"X-Rewind\":\"open-conn\"},"
                + "    \"body\":\"{\\\"replayed\\\":true}\""
                + "  }"
                + "}]}";
        RewindNetworkBoundary replayBoundary = new RewindNetworkBoundary(
                false, null, null, RewindNetworkBoundary.DEFAULT_IDLE_TIMEOUT_NS,
                RewindNetworkBoundary.parseFaultSpecString(replaySpec), null);
        RewindNetworkBoundary.setCurrentForSession(replayBoundary);
        try {
            URLConnection rawConn = RewindHooks.urlOpenConnection(
                    new URL("http://nonexistent.invalid:9999/v1/orders"), "Test.java", 10);
            assertTrue(rawConn instanceof HttpURLConnection);
            HttpURLConnection conn = (HttpURLConnection) rawConn;
            assertEquals(200, RewindHttpServerSupport.httpUrlConnectionGetResponseCode(conn, "Test.java", 11));
            assertEquals("open-conn", conn.getHeaderField("X-Rewind"));
            try (InputStream is = RewindHttpServerSupport.urlConnectionGetInputStream(conn, "Test.java", 12)) {
                assertEquals("{\"replayed\":true}", new String(is.readAllBytes(), StandardCharsets.UTF_8));
            }
        } finally {
            RewindNetworkBoundary.setCurrentForSession(null);
        }
        assertEquals(1L, replayBoundary.getTargetCallCount());
        assertEquals(1L, replayBoundary.getFaultMatchCount());
        assertEquals(1L, replayBoundary.getFaultInjectCount());

        // 2. Thrown fault (STATUS_CODE 503): openConnection does not throw/count; send throws & counts 1
        String statusSpec = "{"
                + "\"schemaVersion\":\"rewind-fault-spec/v1\","
                + "\"rules\":[{"
                + "  \"boundary\":\"http\","
                + "  \"authority\":\"127.0.0.1:18080\","
                + "  \"pathOrMethod\":\"/fail\","
                + "  \"action\":{\"kind\":\"status_code\",\"code\":\"503\"}"
                + "}]}";
        RewindNetworkBoundary statusBoundary = new RewindNetworkBoundary(
                false, null, null, RewindNetworkBoundary.DEFAULT_IDLE_TIMEOUT_NS,
                RewindNetworkBoundary.parseFaultSpecString(statusSpec), null);
        RewindNetworkBoundary.setCurrentForSession(statusBoundary);
        try {
            HttpURLConnection conn = (HttpURLConnection) RewindHooks.urlOpenConnection(
                    new URL("http://127.0.0.1:18080/fail"), "Test.java", 20);
            assertEquals(0L, statusBoundary.getTargetCallCount());
            assertEquals(0L, statusBoundary.getFaultMatchCount());
            assertEquals(0L, statusBoundary.getFaultInjectCount());
            IOException ex = assertThrows(IOException.class,
                    () -> RewindHttpServerSupport.httpUrlConnectionGetResponseCode(conn, "Test.java", 21));
            assertTrue(ex.getMessage().contains("503"));
        } finally {
            RewindNetworkBoundary.setCurrentForSession(null);
        }
        assertEquals(1L, statusBoundary.getTargetCallCount());
        assertEquals(1L, statusBoundary.getFaultMatchCount());
        assertEquals(1L, statusBoundary.getFaultInjectCount());

        // 3. url.openStream() with thrown fault counts 1
        RewindNetworkBoundary openStreamFailBoundary = new RewindNetworkBoundary(
                false, null, null, RewindNetworkBoundary.DEFAULT_IDLE_TIMEOUT_NS,
                RewindNetworkBoundary.parseFaultSpecString(statusSpec), null);
        RewindNetworkBoundary.setCurrentForSession(openStreamFailBoundary);
        try {
            IOException ex = assertThrows(IOException.class,
                    () -> RewindHttpServerSupport.urlOpenStream(
                            new URL("http://127.0.0.1:18080/fail"), "Test.java", 25));
            assertTrue(ex.getMessage().contains("503"));
        } finally {
            RewindNetworkBoundary.setCurrentForSession(null);
        }
        assertEquals(1L, openStreamFailBoundary.getTargetCallCount());
        assertEquals(1L, openStreamFailBoundary.getFaultMatchCount());
        assertEquals(1L, openStreamFailBoundary.getFaultInjectCount());

        // 4. Direct buildFaultThrowable (used by httpClient.sendAsync) records faultInjectCount == 1
        RewindNetworkBoundary directThrowBoundary = new RewindNetworkBoundary(
                false, null, null, RewindNetworkBoundary.DEFAULT_IDLE_TIMEOUT_NS,
                RewindNetworkBoundary.parseFaultSpecString(statusSpec), null);
        RewindNetworkBoundary.FaultMatchResult directMatch =
                directThrowBoundary.evaluateFaultMatch("http", "127.0.0.1:18080", "/fail", "Test.java:28");
        assertNotNull(directMatch);
        Throwable built = directThrowBoundary.buildFaultThrowable(directMatch);
        assertTrue(built instanceof IOException);
        assertEquals(1L, directThrowBoundary.getFaultMatchCount());
        assertEquals(1L, directThrowBoundary.getFaultInjectCount());

        // 5. DELAY_MS with url.openStream() and url.openConnection() evaluates/sleeps/counts exactly once
        HttpServer server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 0);
        server.createContext("/ok", exchange -> {
            byte[] body = "ok".getBytes(StandardCharsets.UTF_8);
            exchange.sendResponseHeaders(200, body.length);
            exchange.getResponseBody().write(body);
            exchange.close();
        });
        server.start();
        try {
            int port = server.getAddress().getPort();
            String delaySpec = "{"
                    + "\"schemaVersion\":\"rewind-fault-spec/v1\","
                    + "\"rules\":[{"
                    + "  \"boundary\":\"http\","
                    + "  \"authority\":\"127.0.0.1:" + port + "\","
                    + "  \"pathOrMethod\":\"/ok\","
                    + "  \"action\":{\"kind\":\"delay_ms\",\"delayMs\":25}"
                    + "}]}";

            final int[] streamSleeps = new int[1];
            final long[] streamSleptMs = new long[1];
            RewindNetworkBoundary streamDelayBoundary = new RewindNetworkBoundary(
                    false, null, null, RewindNetworkBoundary.DEFAULT_IDLE_TIMEOUT_NS,
                    RewindNetworkBoundary.parseFaultSpecString(delaySpec),
                    newSleepCountingBridge(streamSleeps, streamSleptMs));
            RewindNetworkBoundary.setCurrentForSession(streamDelayBoundary);
            try (InputStream is = RewindHttpServerSupport.urlOpenStream(
                    new URL("http://127.0.0.1:" + port + "/ok"), "Test.java", 30)) {
                assertEquals("ok", new String(is.readAllBytes(), StandardCharsets.UTF_8));
            } finally {
                RewindNetworkBoundary.setCurrentForSession(null);
            }
            assertEquals(1, streamSleeps[0]);
            assertEquals(25L, streamSleptMs[0]);
            assertEquals(1L, streamDelayBoundary.getTargetCallCount());
            assertEquals(1L, streamDelayBoundary.getFaultMatchCount());
            assertEquals(1L, streamDelayBoundary.getFaultInjectCount());

            final int[] connSleeps = new int[1];
            final long[] connSleptMs = new long[1];
            RewindNetworkBoundary connDelayBoundary = new RewindNetworkBoundary(
                    false, null, null, RewindNetworkBoundary.DEFAULT_IDLE_TIMEOUT_NS,
                    RewindNetworkBoundary.parseFaultSpecString(delaySpec),
                    newSleepCountingBridge(connSleeps, connSleptMs));
            RewindNetworkBoundary.setCurrentForSession(connDelayBoundary);
            try {
                HttpURLConnection conn = (HttpURLConnection) RewindHooks.urlOpenConnection(
                        new URL("http://127.0.0.1:" + port + "/ok"), "Test.java", 40);
                assertEquals(0, connSleeps[0]);
                assertEquals(200, RewindHttpServerSupport.httpUrlConnectionGetResponseCode(conn, "Test.java", 41));
                try (InputStream is = RewindHttpServerSupport.urlConnectionGetInputStream(conn, "Test.java", 42)) {
                    assertEquals("ok", new String(is.readAllBytes(), StandardCharsets.UTF_8));
                }
            } finally {
                RewindNetworkBoundary.setCurrentForSession(null);
            }
            assertEquals(1, connSleeps[0]);
            assertEquals(25L, connSleptMs[0]);
            assertEquals(1L, connDelayBoundary.getTargetCallCount());
            assertEquals(1L, connDelayBoundary.getFaultMatchCount());
            assertEquals(1L, connDelayBoundary.getFaultInjectCount());
        } finally {
            server.stop(0);
        }
    }

    private static RewindNetworkBoundary.RuntimeBridge newSleepCountingBridge(
            final int[] sleeps, final long[] sleptMs) {
        return new RewindNetworkBoundary.RuntimeBridge() {
            @Override public long virtualTimeNs() { return sleptMs[0] * 1_000_000L; }
            @Override public long seed() { return 1L; }
            @Override public String currentTid() { return "T0"; }
            @Override public void emitStep(String tid, String op, String loc, String res, String detail) {}
            @Override public void emitStepLocked(String tid, String op, String loc, String res, String detail) {}
            @Override public void sleepVirtualMs(long delayMs, String loc) {
                sleeps[0]++;
                sleptMs[0] += delayMs;
            }
        };
    }
}
