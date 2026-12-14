package dev.rewind.agent;

import dev.rewind.rt.EventLog;
import dev.rewind.rt.EventLog.CanonicalEvent;
import dev.rewind.rt.EventLog.EventKind;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindScheduler.Mode;
import dev.rewind.rt.RewindScheduler.SessionConfig;
import dev.rewind.rt.RewindScheduler.SessionResult;
import dev.rewind.rt.StateSnapshot;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import javax.tools.JavaCompiler;
import javax.tools.StandardJavaFileManager;
import javax.tools.ToolProvider;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.OutputStreamWriter;
import java.lang.instrument.IllegalClassFormatException;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.net.URL;
import java.net.URLClassLoader;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Collections;
import java.util.List;
import java.util.Map;

import static org.junit.jupiter.api.Assertions.*;

/**
 * End-to-end instrumented agent tests for Fray-style shadow locking, un-shadowed JDK monitor
 * safety net, cooperative {@code HttpServer}/{@code HttpClient}/{@code HttpURLConnection} bridging,
 * {@code unmanagedThreadsObserved}/{@code agentProtocolVersion}, {@code junit-jupiter-timeout-watcher},
 * and {@code VarHandle.*Fence()} stale-read flushing.
 */
public class ShadowLockAndHttpServerAgentTest {

    private static void compileSources(Path classesDir, Map<String, String> sources) throws IOException {
        Files.createDirectories(classesDir);
        Path srcRoot = classesDir.getParent().resolve("src-" + classesDir.getFileName());
        Files.createDirectories(srcRoot);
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

    private static List<CanonicalEvent> staleReadEvents(Path runDir) throws IOException {
        List<CanonicalEvent> out = new ArrayList<>();
        for (CanonicalEvent ev : EventLog.readAll(runDir.resolve("events.jsonl"))) {
            if (ev.kind == EventKind.STEP && "chaos.stale_read".equals(ev.op)) {
                out.add(ev);
            }
        }
        return out;
    }

    // -------------------------------------------------------------------------
    // 1. ConcurrentHashMap.computeIfAbsent multi-step lambda across 2+ threads
    // -------------------------------------------------------------------------

    @Test
    void concurrentHashMapComputeIfAbsentIsReplayableWithZeroUnmanaged(@TempDir Path tempDir) throws Throwable {
        String code = ""
                + "package sample;\n"
                + "import java.util.concurrent.*;\n"
                + "public class ChmTarget {\n"
                + "  static volatile int sharedCounter = 0;\n"
                + "  public static void run() throws Exception {\n"
                + "    sharedCounter = 0;\n"
                + "    ConcurrentHashMap<String, Integer> map = new ConcurrentHashMap<>();\n"
                + "    Thread t1 = new Thread(() -> {\n"
                + "      map.computeIfAbsent(\"k\", k -> {\n"
                + "        int v = sharedCounter;\n"
                + "        sharedCounter = v + 1;\n"
                + "        return sharedCounter;\n"
                + "      });\n"
                + "      map.put(\"other1\", 10);\n"
                + "    });\n"
                + "    Thread t2 = new Thread(() -> {\n"
                + "      map.computeIfAbsent(\"k\", k -> {\n"
                + "        int v = sharedCounter;\n"
                + "        sharedCounter = v + 1;\n"
                + "        return sharedCounter;\n"
                + "      });\n"
                + "      map.put(\"other2\", 20);\n"
                + "    });\n"
                + "    t1.start();\n"
                + "    t2.start();\n"
                + "    t1.join();\n"
                + "    t2.join();\n"
                + "    if (map.get(\"k\") == null || sharedCounter != 1) {\n"
                + "      throw new AssertionError(\"unexpected counter=\" + sharedCounter);\n"
                + "    }\n"
                + "  }\n"
                + "}\n";

        Path classesDir = tempDir.resolve("classes");
        compileSources(classesDir, Collections.singletonMap("sample/ChmTarget.java", code));

        Path runDir1 = tempDir.resolve("run1");
        SessionConfig cfg1 = newConfig(runDir1, 42L);
        Class<?> cls1;
        try (TransformingDirClassLoader loader1 = new TransformingDirClassLoader(
                classesDir, ShadowLockAndHttpServerAgentTest.class.getClassLoader(), false)) {
            cls1 = Class.forName("sample.ChmTarget", true, loader1);
            SessionResult res1 = runSession(cfg1, () -> invokeRun(cls1, "run"));
            assertEquals("pass", res1.status, () -> res1.failure != null ? res1.failure.message : "");
            assertTrue(res1.replayable);
            assertFalse(res1.hadUnmanaged);
            assertTrue(res1.steps > 0);
            assertEquals(0, eventsOfKind(runDir1, EventKind.UNMANAGED).size());

            Path replayDir = tempDir.resolve("replay1");
            SessionConfig rcfg = replayConfig(replayDir, cfg1, runDir1);
            try (TransformingDirClassLoader loader2 = new TransformingDirClassLoader(
                    classesDir, ShadowLockAndHttpServerAgentTest.class.getClassLoader(), false)) {
                Class<?> cls2 = Class.forName("sample.ChmTarget", true, loader2);
                SessionResult rres = runSession(rcfg, () -> invokeRun(cls2, "run"));
                assertEquals("pass", rres.status, () -> rres.failure != null ? rres.failure.message : "");
                assertEquals(res1.eventHash, rres.eventHash);
            }
        }
    }

    // -------------------------------------------------------------------------
    // 2. Collections.synchronizedList(...).forEach(...) + concurrent add
    // -------------------------------------------------------------------------

    @Test
    void synchronizedListForEachAndAddAreReplayableWithZeroUnmanaged(@TempDir Path tempDir) throws Throwable {
        String code = ""
                + "package sample;\n"
                + "import java.util.*;\n"
                + "public class SyncListTarget {\n"
                + "  static volatile int sum = 0;\n"
                + "  public static void run() throws Exception {\n"
                + "    sum = 0;\n"
                + "    List<Integer> syncList = Collections.synchronizedList(new ArrayList<>(Arrays.asList(1, 2, 3)));\n"
                + "    Thread t1 = new Thread(() -> {\n"
                + "      syncList.forEach(x -> {\n"
                + "        int cur = sum;\n"
                + "        sum = cur + x;\n"
                + "      });\n"
                + "    });\n"
                + "    Thread t2 = new Thread(() -> {\n"
                + "      syncList.add(4);\n"
                + "      int sz = syncList.size();\n"
                + "      if (sz < 3) throw new AssertionError(\"size=\" + sz);\n"
                + "    });\n"
                + "    t1.start();\n"
                + "    t2.start();\n"
                + "    t1.join();\n"
                + "    t2.join();\n"
                + "    if (sum < 6) throw new AssertionError(\"sum=\" + sum);\n"
                + "  }\n"
                + "}\n";

        Path classesDir = tempDir.resolve("classes");
        compileSources(classesDir, Collections.singletonMap("sample/SyncListTarget.java", code));

        Path runDir1 = tempDir.resolve("run1");
        SessionConfig cfg1 = newConfig(runDir1, 99L);
        try (TransformingDirClassLoader loader1 = new TransformingDirClassLoader(
                classesDir, ShadowLockAndHttpServerAgentTest.class.getClassLoader(), false)) {
            Class<?> cls1 = Class.forName("sample.SyncListTarget", true, loader1);
            SessionResult res1 = runSession(cfg1, () -> invokeRun(cls1, "run"));
            assertEquals("pass", res1.status, () -> res1.failure != null ? res1.failure.message : "");
            assertTrue(res1.replayable);
            assertFalse(res1.hadUnmanaged);
            assertTrue(res1.steps > 0);
            assertEquals(0, eventsOfKind(runDir1, EventKind.UNMANAGED).size());

            Path replayDir = tempDir.resolve("replay1");
            SessionConfig rcfg = replayConfig(replayDir, cfg1, runDir1);
            try (TransformingDirClassLoader loader2 = new TransformingDirClassLoader(
                    classesDir, ShadowLockAndHttpServerAgentTest.class.getClassLoader(), false)) {
                Class<?> cls2 = Class.forName("sample.SyncListTarget", true, loader2);
                SessionResult rres = runSession(rcfg, () -> invokeRun(cls2, "run"));
                assertEquals("pass", rres.status, () -> rres.failure != null ? rres.failure.message : "");
                assertEquals(res1.eventHash, rres.eventHash);
            }
        }
    }

    // -------------------------------------------------------------------------
    // 3. CopyOnWriteArrayList.removeIf / Vector.forEach / PrintStream.println(customToString)
    // -------------------------------------------------------------------------

    @Test
    void cowRemoveIfVectorForEachAndPrintStreamSafetyNet(@TempDir Path tempDir) throws Throwable {
        String code = ""
                + "package sample;\n"
                + "import java.io.*;\n"
                + "import java.util.*;\n"
                + "import java.util.concurrent.*;\n"
                + "public class SafetyNetTarget {\n"
                + "  static volatile int touched = 0;\n"
                + "  static class CustomObj {\n"
                + "    @Override public String toString() {\n"
                + "      touched++;\n"
                + "      return \"custom-\" + touched;\n"
                + "    }\n"
                + "  }\n"
                + "  public static void run() throws Exception {\n"
                + "    touched = 0;\n"
                + "    CopyOnWriteArrayList<Integer> cow = new CopyOnWriteArrayList<>(Arrays.asList(1, 2, 3, 4));\n"
                + "    Vector<Integer> vec = new Vector<>(Arrays.asList(10, 20, 30));\n"
                + "    PrintStream ps = new PrintStream(new ByteArrayOutputStream());\n"
                + "    Thread t1 = new Thread(() -> {\n"
                + "      cow.removeIf(v -> { touched++; return v % 2 == 0; });\n"
                + "      vec.forEach(v -> touched += v);\n"
                + "      ps.println(new CustomObj());\n"
                + "    });\n"
                + "    Thread t2 = new Thread(() -> {\n"
                + "      cow.add(5);\n"
                + "      vec.add(40);\n"
                + "      ps.println(new CustomObj());\n"
                + "    });\n"
                + "    t1.start();\n"
                + "    t2.start();\n"
                + "    t1.join();\n"
                + "    t2.join();\n"
                + "    if (touched <= 0) throw new AssertionError(\"touched=\" + touched);\n"
                + "  }\n"
                + "}\n";

        Path classesDir = tempDir.resolve("classes");
        compileSources(classesDir, Collections.singletonMap("sample/SafetyNetTarget.java", code));

        Path runDir = tempDir.resolve("run");
        SessionConfig cfg = newConfig(runDir, 77L);
        try (TransformingDirClassLoader loader = new TransformingDirClassLoader(
                classesDir, ShadowLockAndHttpServerAgentTest.class.getClassLoader(), false)) {
            Class<?> cls = Class.forName("sample.SafetyNetTarget", true, loader);
            SessionResult res = runSession(cfg, () -> invokeRun(cls, "run"));
            assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : "");
            assertTrue(res.replayable);
            assertFalse(res.hadUnmanaged);
            assertEquals(0, eventsOfKind(runDir, EventKind.UNMANAGED).size());
        }
    }

    // -------------------------------------------------------------------------
    // 4. HttpServer round trip (HttpURLConnection AND HttpClient)
    // -------------------------------------------------------------------------

    @Test
    void httpServerRoundTripWithUrlConnectionAndHttpClient(@TempDir Path tempDir) throws Throwable {
        String code = ""
                + "package sample;\n"
                + "import com.sun.net.httpserver.*;\n"
                + "import java.io.*;\n"
                + "import java.net.*;\n"
                + "import java.net.http.*;\n"
                + "import java.nio.charset.StandardCharsets;\n"
                + "public class HttpRoundTripTarget {\n"
                + "  public static void run() throws Exception {\n"
                + "    HttpServer server = HttpServer.create(new InetSocketAddress(\"127.0.0.1\", 0), 0);\n"
                + "    server.createContext(\"/ping\", exchange -> {\n"
                + "      byte[] body = \"pong\".getBytes(StandardCharsets.UTF_8);\n"
                + "      exchange.sendResponseHeaders(200, body.length);\n"
                + "      try (OutputStream os = exchange.getResponseBody()) {\n"
                + "        os.write(body);\n"
                + "      }\n"
                + "    });\n"
                + "    server.start();\n"
                + "    try {\n"
                + "      int port = server.getAddress().getPort();\n"
                + "      HttpURLConnection conn = (HttpURLConnection) new URL(\"http://127.0.0.1:\" + port + \"/ping\").openConnection();\n"
                + "      int code = conn.getResponseCode();\n"
                + "      if (code != 200) throw new AssertionError(\"HttpURLConnection code=\" + code);\n"
                + "      try (InputStream is = conn.getInputStream()) {\n"
                + "        String s = new String(is.readAllBytes(), StandardCharsets.UTF_8);\n"
                + "        if (!\"pong\".equals(s)) throw new AssertionError(\"body=\" + s);\n"
                + "      }\n"
                + "      HttpClient client = HttpClient.newHttpClient();\n"
                + "      HttpRequest req = HttpRequest.newBuilder(URI.create(\"http://127.0.0.1:\" + port + \"/ping\")).GET().build();\n"
                + "      HttpResponse<String> resp = client.send(req, HttpResponse.BodyHandlers.ofString());\n"
                + "      if (resp.statusCode() != 200 || !\"pong\".equals(resp.body())) {\n"
                + "        throw new AssertionError(\"HttpClient resp=\" + resp.statusCode() + \":\" + resp.body());\n"
                + "      }\n"
                + "    } finally {\n"
                + "      server.stop(0);\n"
                + "    }\n"
                + "  }\n"
                + "}\n";

        Path classesDir = tempDir.resolve("classes");
        compileSources(classesDir, Collections.singletonMap("sample/HttpRoundTripTarget.java", code));

        Path runDir = tempDir.resolve("run");
        SessionConfig cfg = newConfig(runDir, 123L);
        try (TransformingDirClassLoader loader = new TransformingDirClassLoader(
                classesDir, ShadowLockAndHttpServerAgentTest.class.getClassLoader(), false)) {
            Class<?> cls = Class.forName("sample.HttpRoundTripTarget", true, loader);
            SessionResult res = runSession(cfg, () -> invokeRun(cls, "run"));
            assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : "");
            assertTrue(res.steps > 0, "expected steps > 0");
            assertTrue(res.replayable);
            assertFalse(res.hadUnmanaged);
            assertEquals(0, res.unmanagedThreadsObserved, () -> "unmanaged=" + res.unmanagedThreadNames);
            assertEquals(0, eventsOfKind(runDir, EventKind.UNMANAGED).size());
        }
    }

    // -------------------------------------------------------------------------
    // 5. HttpServer async-wait bug reproduces deterministically & replays identically
    // -------------------------------------------------------------------------

    @Test
    void httpServerAsyncWaitBugReproducesAndReplaysIdentically(@TempDir Path tempDir) throws Throwable {
        String code = ""
                + "package sample;\n"
                + "import com.sun.net.httpserver.*;\n"
                + "import java.io.*;\n"
                + "import java.net.*;\n"
                + "import java.nio.charset.StandardCharsets;\n"
                + "public class HttpAsyncBugTarget {\n"
                + "  static volatile boolean asyncCompleted = false;\n"
                + "  public static void run() throws Exception {\n"
                + "    asyncCompleted = false;\n"
                + "    HttpServer server = HttpServer.create(new InetSocketAddress(\"127.0.0.1\", 0), 0);\n"
                + "    server.createContext(\"/work\", exchange -> {\n"
                + "      Thread bg = new Thread(() -> {\n"
                + "        int x = 0;\n"
                + "        for (int i = 0; i < 4; i++) x += i;\n"
                + "        asyncCompleted = true;\n"
                + "      });\n"
                + "      bg.start();\n"
                + "      byte[] body = \"accepted\".getBytes(StandardCharsets.UTF_8);\n"
                + "      exchange.sendResponseHeaders(202, body.length);\n"
                + "      try (OutputStream os = exchange.getResponseBody()) {\n"
                + "        os.write(body);\n"
                + "      }\n"
                + "    });\n"
                + "    server.start();\n"
                + "    HttpURLConnection conn = null;\n"
                + "    try {\n"
                + "      int port = server.getAddress().getPort();\n"
                + "      conn = (HttpURLConnection) new URL(\"http://127.0.0.1:\" + port + \"/work\").openConnection();\n"
                + "      conn.setConnectTimeout(5000);\n"
                + "      conn.setReadTimeout(5000);\n"
                + "      int code = conn.getResponseCode();\n"
                + "      if (code != 202) throw new AssertionError(\"code=\" + code);\n"
                + "      if (!asyncCompleted) {\n"
                + "        throw new AssertionError(\"async work not yet completed\");\n"
                + "      }\n"
                + "    } finally {\n"
                + "      if (conn != null) conn.disconnect();\n"
                + "      server.stop(0);\n"
                + "    }\n"
                + "  }\n"
                + "}\n";

        Path classesDir = tempDir.resolve("classes");
        compileSources(classesDir, Collections.singletonMap("sample/HttpAsyncBugTarget.java", code));

        long failingSeed = -1L;
        SessionResult failingRes = null;
        Path failingDir = null;
        SessionConfig failingCfg = null;
        for (long seed = 1; seed <= 25; seed++) {
            Path runDir = tempDir.resolve("seed-" + seed);
            SessionConfig cfg = newConfig(runDir, seed);
            try (TransformingDirClassLoader loader = new TransformingDirClassLoader(
                    classesDir, ShadowLockAndHttpServerAgentTest.class.getClassLoader(), false)) {
                Class<?> cls = Class.forName("sample.HttpAsyncBugTarget", true, loader);
                SessionResult res = runSession(cfg, () -> invokeRun(cls, "run"));
                assertTrue(res.steps > 0);
                assertTrue(res.replayable);
                assertFalse(res.hadUnmanaged);
                assertEquals(0, res.unmanagedThreadsObserved, () -> "unmanaged=" + res.unmanagedThreadNames);
                if ("fail".equals(res.status)) {
                    failingSeed = seed;
                    failingRes = res;
                    failingDir = runDir;
                    failingCfg = cfg;
                    break;
                }
            }
        }
        assertTrue(failingSeed > 0, "Expected async-wait bug to reproduce within 25 seeds");

        Path replayDir = tempDir.resolve("replay-failing");
        SessionConfig rcfg = replayConfig(replayDir, failingCfg, failingDir);
        try (TransformingDirClassLoader loader = new TransformingDirClassLoader(
                classesDir, ShadowLockAndHttpServerAgentTest.class.getClassLoader(), false)) {
            Class<?> cls = Class.forName("sample.HttpAsyncBugTarget", true, loader);
            SessionResult rres = runSession(rcfg, () -> invokeRun(cls, "run"));
            assertEquals("fail", rres.status);
            assertEquals(failingRes.eventHash, rres.eventHash);
            assertTrue(rres.steps > 0);
        }
    }

    // -------------------------------------------------------------------------
    // 6. unmanagedThreadsObserved / unmanagedThreadNames / agentProtocolVersion: 1
    // -------------------------------------------------------------------------

    @Test
    void unmanagedThreadsObservedAndAgentProtocolVersionReported(@TempDir Path tempDir) throws Exception {
        Path runDir = tempDir.resolve("unmanaged-scan");
        SessionConfig cfg = new SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = 7L;
        cfg.failOnUnmanaged = false;

        final java.util.concurrent.CountDownLatch started = new java.util.concurrent.CountDownLatch(1);
        final java.util.concurrent.CountDownLatch stop = new java.util.concurrent.CountDownLatch(1);
        Thread rawThread = new Thread(() -> {
            started.countDown();
            try {
                stop.await();
            } catch (InterruptedException ignored) {
            }
        }, "rogue-unmanaged-worker");
        rawThread.setDaemon(true);

        SessionResult res;
        try {
            res = runSession(cfg, () -> {
                rawThread.start();
                started.await();
            });
        } finally {
            stop.countDown();
            rawThread.join(1000L);
        }

        assertEquals(1, res.agentProtocolVersion);
        assertEquals(1, res.unmanagedThreadsObserved);
        assertEquals(List.of("rogue-unmanaged-worker"), res.unmanagedThreadNames);

        String json = RewindScheduler.formatWorkerResultJson(res);
        Map<String, Object> parsed = RewindRunner.parseFlatJsonObject(json);
        assertEquals(1L, parsed.get("agentProtocolVersion"));
        assertEquals(1L, parsed.get("unmanagedThreadsObserved"));
        assertEquals(List.of("rogue-unmanaged-worker"), parsed.get("unmanagedThreadNames"));
    }

    // -------------------------------------------------------------------------
    // 7. junit-jupiter-timeout-watcher in INTERNAL_THREAD_NAMES (no false state_leak)
    // -------------------------------------------------------------------------

    @Test
    void junitJupiterTimeoutWatcherDoesNotTriggerStateLeak(@TempDir Path tempDir) throws Exception {
        // 1) Uncorroborated user Thread merely named "junit-jupiter-timeout-watcher" MUST trigger state_leak (Wave J J-JVM-02).
        Path spoofRunDir = tempDir.resolve("watcher-spoof");
        SessionConfig spoofCfg = new SessionConfig();
        spoofCfg.runDir = spoofRunDir;
        spoofCfg.seed = 5L;
        spoofCfg.checkStateLeak = true;

        final java.util.concurrent.CountDownLatch started = new java.util.concurrent.CountDownLatch(1);
        final java.util.concurrent.CountDownLatch stop = new java.util.concurrent.CountDownLatch(1);
        Thread spoofWatcher = new Thread(() -> {
            started.countDown();
            try {
                stop.await();
            } catch (InterruptedException ignored) {
            }
        }, "junit-jupiter-timeout-watcher");
        spoofWatcher.setDaemon(false);

        SessionResult spoofRes;
        try {
            spoofRes = runSession(spoofCfg, () -> {
                spoofWatcher.start();
                started.await();
            });
        } finally {
            stop.countDown();
            spoofWatcher.join(1000L);
        }
        assertEquals("fail", spoofRes.status);
        assertNotNull(spoofRes.failure);
        assertEquals("state_leak", spoofRes.failure.kind);
        assertTrue(spoofRes.failure.message.contains("junit-jupiter-timeout-watcher"),
                () -> "Unexpected failure message: " + spoofRes.failure.message);

        // 2) Corroborated ScheduledThreadPoolExecutor timeout watcher (MAX_PRIORITY + ThreadPoolExecutor$Worker + TimeoutExtension present) does not trigger state_leak.
        Path realRunDir = tempDir.resolve("watcher-real");
        SessionConfig realCfg = new SessionConfig();
        realCfg.runDir = realRunDir;
        realCfg.seed = 6L;
        realCfg.checkStateLeak = true;

        java.util.concurrent.ScheduledExecutorService watcherExec =
                java.util.concurrent.Executors.newSingleThreadScheduledExecutor(r -> {
                    Thread t = new Thread(r, "junit-jupiter-timeout-watcher");
                    t.setPriority(Thread.MAX_PRIORITY);
                    return t;
                });
        SessionResult realRes;
        try {
            realRes = runSession(realCfg, () -> watcherExec.submit(() -> {}).get());
        } finally {
            watcherExec.shutdownNow();
            watcherExec.awaitTermination(2L, java.util.concurrent.TimeUnit.SECONDS);
        }

        assertEquals("pass", realRes.status, () -> realRes.failure != null ? realRes.failure.message : "");
        assertEquals(0, realRes.unmanagedThreadsObserved);
        assertNull(StateSnapshot.capture(null).diff(StateSnapshot.capture(null)));
    }

    // -------------------------------------------------------------------------
    // 8. VarHandle.acquireFence / releaseFence / fullFence flush stale-read history
    // -------------------------------------------------------------------------

    @Test
    void varHandleFencesFlushStaleReadHistoryForDisruptorStyleSequence(@TempDir Path tempDir) throws Throwable {
        String code = ""
                + "package sample;\n"
                + "import java.lang.invoke.VarHandle;\n"
                + "import java.util.concurrent.CountDownLatch;\n"
                + "public class DisruptorFenceTarget {\n"
                + "  static int payload = 0;\n"
                + "  static long sequence = -1L;\n"
                + "  public static void run() throws Exception {\n"
                + "    payload = 0;\n"
                + "    sequence = -1L;\n"
                + "    CountDownLatch published = new CountDownLatch(1);\n"
                + "    Thread producer = new Thread(() -> {\n"
                + "      payload = 42;\n"
                + "      VarHandle.releaseFence();\n"
                + "      sequence = 1L;\n"
                + "      VarHandle.fullFence();\n"
                + "      published.countDown();\n"
                + "    });\n"
                + "    Thread consumer = new Thread(() -> {\n"
                + "      try { published.await(); } catch (InterruptedException e) { throw new RuntimeException(e); }\n"
                + "      VarHandle.acquireFence();\n"
                + "      long seq = sequence;\n"
                + "      int val = payload;\n"
                + "      if (seq != 1L || val != 42) {\n"
                + "        throw new AssertionError(\"stale seq=\" + seq + \" val=\" + val);\n"
                + "      }\n"
                + "    });\n"
                + "    producer.start();\n"
                + "    consumer.start();\n"
                + "    producer.join();\n"
                + "    consumer.join();\n"
                + "  }\n"
                + "}\n";

        Path classesDir = tempDir.resolve("classes");
        compileSources(classesDir, Collections.singletonMap("sample/DisruptorFenceTarget.java", code));

        for (long seed = 1; seed <= 10; seed++) {
            Path runDir = tempDir.resolve("run-" + seed);
            SessionConfig cfg = newConfig(runDir, seed);
            cfg.staleReads = true;
            try (TransformingDirClassLoader loader = new TransformingDirClassLoader(
                    classesDir, ShadowLockAndHttpServerAgentTest.class.getClassLoader(), true)) {
                Class<?> cls = Class.forName("sample.DisruptorFenceTarget", true, loader);
                SessionResult res = runSession(cfg, () -> invokeRun(cls, "run"));
                assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : "");
                assertEquals(0, staleReadEvents(runDir).size(),
                        "Expected 0 chaos.stale_read false positives after VarHandle fences");
            }
        }
    }

    // -------------------------------------------------------------------------
    // 8. HTTP bridge shutdown / delegate rejection never strands the dispatcher (A2:NET-12, A2:NET-13)
    // -------------------------------------------------------------------------

    private static com.sun.net.httpserver.HttpHandler wrappedHandler(
            com.sun.net.httpserver.HttpServer server, java.util.concurrent.atomic.AtomicInteger handled) {
        com.sun.net.httpserver.HttpContext ctx = (com.sun.net.httpserver.HttpContext)
                dev.rewind.rt.RewindHttpServerSupport.httpServerCreateContext(
                        server, "/x", (com.sun.net.httpserver.HttpHandler) exchange -> handled.incrementAndGet());
        return ctx.getHandler();
    }

    /** Stands in for the JDK {@code HTTP-Dispatcher}: an unmanaged thread calling the wrapped handler. */
    private static Thread startFakeDispatcher(
            com.sun.net.httpserver.HttpHandler handler, java.util.concurrent.atomic.AtomicReference<Throwable> failure) {
        Thread d = new Thread(() -> {
            try {
                handler.handle(null);
            } catch (Throwable t) {
                failure.set(t);
            }
        }, "fake-HTTP-Dispatcher");
        d.setDaemon(true);
        d.start();
        return d;
    }

    /**
     * Bounded wait for the fake dispatcher. An interrupt of the waiting thread (scheduler watchdog or
     * JUnit timeout) must not mask the verdict, which is whether the dispatcher is still stranded.
     */
    private static void joinIgnoringInterrupts(Thread t, long timeoutMs) {
        long deadline = System.nanoTime() + timeoutMs * 1_000_000L;
        while (t.isAlive()) {
            long leftMs = (deadline - System.nanoTime()) / 1_000_000L;
            if (leftMs <= 0L) {
                break;
            }
            try {
                t.join(leftMs);
            } catch (InterruptedException ignored) {
                // keep waiting until the deadline
            }
        }
    }

    private static void awaitEnqueued(Object bridge, Thread dispatcher) throws Exception {
        java.lang.reflect.Field f = bridge.getClass().getDeclaredField("enqueueSeq");
        f.setAccessible(true);
        java.util.concurrent.atomic.AtomicLong seq = (java.util.concurrent.atomic.AtomicLong) f.get(bridge);
        while (seq.get() == 0L && dispatcher.isAlive()) {
            Thread.onSpinWait();
        }
    }

    @Test
    @org.junit.jupiter.api.Timeout(120)
    void httpBridgeShutdownWithQueuedExchangeDoesNotStrandDispatcher(@TempDir Path tempDir) throws Throwable {
        SessionConfig cfg = newConfig(tempDir.resolve("run"), 5L);
        cfg.failOnUnmanaged = false;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            com.sun.net.httpserver.HttpServer server = com.sun.net.httpserver.HttpServer.create();
            java.util.concurrent.atomic.AtomicInteger handled = new java.util.concurrent.atomic.AtomicInteger();
            com.sun.net.httpserver.HttpHandler handler = wrappedHandler(server, handled);

            // Created off the managed thread, the async bridge's worker never starts: this models a worker
            // that has already left its loop while exchanges are still queued.
            Method ensure = dev.rewind.rt.RewindHttpServerSupport.class
                    .getDeclaredMethod("ensureAsyncBridgeExecutor", RewindScheduler.class);
            ensure.setAccessible(true);
            java.util.concurrent.atomic.AtomicReference<Object> bridgeRef =
                    new java.util.concurrent.atomic.AtomicReference<>();
            Thread creator = new Thread(() -> {
                try {
                    bridgeRef.set(ensure.invoke(null, sched));
                } catch (Exception e) {
                    throw new RuntimeException(e);
                }
            });
            creator.start();
            creator.join();
            dev.rewind.rt.RewindHttpServerSupport.RewindHttpBridgeExecutor bridge =
                    (dev.rewind.rt.RewindHttpServerSupport.RewindHttpBridgeExecutor) bridgeRef.get();
            assertNotNull(bridge);

            java.util.concurrent.atomic.AtomicReference<Throwable> failure =
                    new java.util.concurrent.atomic.AtomicReference<>();
            Thread dispatcher = startFakeDispatcher(handler, failure);
            awaitEnqueued(bridge, dispatcher);
            assertEquals(0, handled.get());

            dev.rewind.rt.RewindHttpServerSupport.shutdownAllForSession();
            joinIgnoringInterrupts(dispatcher, 30_000L);
            assertFalse(dispatcher.isAlive(), "HTTP dispatcher stranded in done.get() after bridge shutdown");
            assertNull(failure.get());
            assertEquals(1, handled.get(), "queued exchange must still be handled exactly once");
            // Submission after shutdown is an explicit rejection, never a silent drop.
            assertThrows(java.util.concurrent.RejectedExecutionException.class, () -> bridge.execute(() -> { }));
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            sched.endSession(err);
        }
    }

    @Test
    @org.junit.jupiter.api.Timeout(120)
    void httpBridgePropagatesDelegateRejectionToWaitingDispatcher(@TempDir Path tempDir) throws Throwable {
        SessionConfig cfg = newConfig(tempDir.resolve("run"), 6L);
        cfg.failOnUnmanaged = false;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            com.sun.net.httpserver.HttpServer server = com.sun.net.httpserver.HttpServer.create(
                    new java.net.InetSocketAddress("127.0.0.1", 0), 0);
            server.setExecutor(r -> {
                throw new java.util.concurrent.RejectedExecutionException("application executor saturated");
            });
            java.util.concurrent.atomic.AtomicInteger handled = new java.util.concurrent.atomic.AtomicInteger();
            com.sun.net.httpserver.HttpHandler handler = wrappedHandler(server, handled);
            dev.rewind.rt.RewindHttpServerSupport.httpServerStart(server);
            try {
                Object bridge = server.getExecutor();
                assertTrue(bridge instanceof dev.rewind.rt.RewindHttpServerSupport.RewindHttpBridgeExecutor);
                java.util.concurrent.atomic.AtomicReference<Throwable> failure =
                        new java.util.concurrent.atomic.AtomicReference<>();
                Thread dispatcher = startFakeDispatcher(handler, failure);
                awaitEnqueued(bridge, dispatcher);
                // Cooperative virtual-time sleeps hand the turn to the managed bridge worker.
                for (int i = 0; i < 200 && dispatcher.isAlive(); i++) {
                    dev.rewind.rt.RewindHooks.threadSleep(1L, "Test.java", 1);
                }
                joinIgnoringInterrupts(dispatcher, 30_000L);
                assertFalse(dispatcher.isAlive(), "HTTP dispatcher stranded after the delegate rejected the exchange");
                assertTrue(failure.get() instanceof java.util.concurrent.RejectedExecutionException,
                        () -> "expected the delegate's rejection, got " + failure.get());
                assertEquals(0, handled.get());
            } finally {
                dev.rewind.rt.RewindHttpServerSupport.httpServerStop(server, 0);
            }
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            sched.endSession(err);
        }
    }
}
