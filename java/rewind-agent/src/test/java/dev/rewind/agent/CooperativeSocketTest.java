package dev.rewind.agent;

import dev.rewind.rt.EventLog;
import dev.rewind.rt.EventLog.CanonicalEvent;
import dev.rewind.rt.EventLog.EventKind;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindScheduler.Mode;
import dev.rewind.rt.RewindScheduler.SessionConfig;
import dev.rewind.rt.RewindScheduler.SessionResult;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeAll;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;

import javax.tools.JavaCompiler;
import javax.tools.StandardJavaFileManager;
import javax.tools.ToolProvider;
import java.io.BufferedReader;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStreamReader;
import java.io.OutputStream;
import java.io.OutputStreamWriter;
import java.lang.instrument.IllegalClassFormatException;
import java.lang.reflect.InvocationTargetException;
import java.net.InetAddress;
import java.net.ServerSocket;
import java.net.Socket;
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
 * Cooperative loopback sockets (NET D-01 M1, F-NET-01/F-NET-02): blocking {@code Socket} streams and
 * {@code ServerSocket.accept} must give up the scheduler turn and block virtually while the peer that will
 * satisfy them is a managed thread, so that correct loopback tests pass deterministically, races are found,
 * SO_TIMEOUT expires in virtual time, true protocol deadlocks are reported, and untracked peers still work.
 */
@Timeout(value = 60, threadMode = Timeout.ThreadMode.SEPARATE_THREAD)
public class CooperativeSocketTest {

    private static final String TARGET = ""
            + "package sample;\n"
            + "import java.io.*;\n"
            + "import java.net.*;\n"
            + "import java.nio.charset.StandardCharsets;\n"
            + "import java.util.Arrays;\n"
            + "import java.util.concurrent.CountDownLatch;\n"
            + "public class NetTarget {\n"
            + "  static volatile Throwable srvErr;\n"
            + "  static volatile String srvResult;\n"
            + "  static int counter;\n"
            + "  static int busy;\n"
            + "  static volatile Socket accepted;\n"
            + "  static volatile Socket keptClient;\n"
            + "  static volatile ServerSocket keptServer;\n"
            + "  static InetAddress lo() { return InetAddress.getLoopbackAddress(); }\n"
            + "  static void check() {\n"
            + "    Throwable t = srvErr; srvErr = null;\n"
            + "    if (t != null) throw new AssertionError(\"server failed: \" + t, t);\n"
            + "  }\n"
            // a. echo
            + "  public static void echo() throws Exception {\n"
            + "    srvErr = null;\n"
            + "    try (ServerSocket ss = new ServerSocket(0, 50, lo())) {\n"
            + "      Thread srv = new Thread(() -> {\n"
            + "        try (Socket s = ss.accept()) {\n"
            + "          BufferedReader r = new BufferedReader(new InputStreamReader(s.getInputStream(), StandardCharsets.UTF_8));\n"
            + "          String line = r.readLine();\n"
            + "          OutputStream o = s.getOutputStream();\n"
            + "          o.write((line + \"\\n\").getBytes(StandardCharsets.UTF_8));\n"
            + "          o.flush();\n"
            + "        } catch (Throwable t) { srvErr = t; }\n"
            + "      }, \"echo-server\");\n"
            + "      srv.start();\n"
            + "      try (Socket c = new Socket(lo(), ss.getLocalPort())) {\n"
            + "        OutputStream o = c.getOutputStream();\n"
            + "        o.write(\"hello\\n\".getBytes(StandardCharsets.UTF_8));\n"
            + "        o.flush();\n"
            + "        BufferedReader r = new BufferedReader(new InputStreamReader(c.getInputStream(), StandardCharsets.UTF_8));\n"
            + "        String line = r.readLine();\n"
            + "        srv.join();\n"
            + "        check();\n"
            + "        if (!\"hello\".equals(line)) throw new AssertionError(\"echo mismatch: \" + line);\n"
            + "      }\n"
            + "    }\n"
            + "  }\n"
            // b. race: the server bumps the counter only after it wrote the reply
            + "  public static void racy() throws Exception {\n"
            + "    srvErr = null;\n"
            + "    counter = 0;\n"
            + "    try (ServerSocket ss = new ServerSocket(0, 50, lo())) {\n"
            + "      Thread srv = new Thread(() -> {\n"
            + "        try (Socket s = ss.accept()) {\n"
            + "          int b = s.getInputStream().read();\n"
            + "          OutputStream o = s.getOutputStream();\n"
            + "          o.write(b);\n"
            + "          o.flush();\n"
            + "          counter = counter + 1;\n"
            + "        } catch (Throwable t) { srvErr = t; }\n"
            + "      }, \"racy-server\");\n"
            + "      srv.start();\n"
            + "      int seen;\n"
            + "      try (Socket c = new Socket(lo(), ss.getLocalPort())) {\n"
            + "        c.getOutputStream().write(42);\n"
            + "        int b = c.getInputStream().read();\n"
            + "        seen = counter;\n"
            + "        srv.join();\n"
            + "        check();\n"
            + "        if (b != 42) throw new IllegalStateException(\"bad reply \" + b);\n"
            + "      }\n"
            + "      if (seen != 1) throw new AssertionError(\"stale counter \" + seen);\n"
            + "    }\n"
            + "  }\n"
            // c. 1 MiB each way, 8 KiB buffers
            + "  static byte[] payload(char c) {\n"
            + "    return (\"abcdefghijklmnopqrstuvwxyz012345\".replace('a', c)).repeat(32 * 1024).getBytes(StandardCharsets.US_ASCII);\n"
            + "  }\n"
            + "  static byte[] readN(InputStream in, int total) throws IOException {\n"
            + "    byte[] buf = new byte[total];\n"
            + "    int got = 0;\n"
            + "    while (got < total) {\n"
            + "      int n = in.read(buf, got, Math.min(8192, total - got));\n"
            + "      if (n < 0) throw new EOFException(\"eof at \" + got);\n"
            + "      got += n;\n"
            + "    }\n"
            + "    return buf;\n"
            + "  }\n"
            + "  static void writeChunks(OutputStream o, byte[] data) throws IOException {\n"
            + "    for (int off = 0; off < data.length; off += 8192) {\n"
            + "      o.write(data, off, Math.min(8192, data.length - off));\n"
            + "    }\n"
            + "    o.flush();\n"
            + "  }\n"
            + "  public static void large() throws Exception {\n"
            + "    srvErr = null;\n"
            + "    byte[] req = payload('Q');\n"
            + "    byte[] rep = payload('R');\n"
            + "    try (ServerSocket ss = new ServerSocket(0, 50, lo())) {\n"
            + "      Thread srv = new Thread(() -> {\n"
            + "        try (Socket s = ss.accept()) {\n"
            + "          byte[] got = readN(s.getInputStream(), req.length);\n"
            + "          if (!Arrays.equals(got, req)) throw new AssertionError(\"request corrupted\");\n"
            + "          writeChunks(s.getOutputStream(), rep);\n"
            + "        } catch (Throwable t) { srvErr = t; }\n"
            + "      }, \"large-server\");\n"
            + "      srv.start();\n"
            + "      try (Socket c = new Socket(lo(), ss.getLocalPort())) {\n"
            + "        writeChunks(c.getOutputStream(), req);\n"
            + "        byte[] got = readN(c.getInputStream(), rep.length);\n"
            + "        srv.join();\n"
            + "        check();\n"
            + "        if (!Arrays.equals(got, rep)) throw new AssertionError(\"reply corrupted\");\n"
            + "      }\n"
            + "    }\n"
            + "  }\n"
            // d. SO_TIMEOUT on a read whose peer never answers
            + "  public static void readTimeout() throws Exception {\n"
            + "    srvErr = null;\n"
            + "    srvResult = null;\n"
            + "    try (ServerSocket ss = new ServerSocket(0, 50, lo())) {\n"
            + "      Thread srv = new Thread(() -> {\n"
            + "        try (Socket s = ss.accept()) {\n"
            + "          srvResult = \"read=\" + s.getInputStream().read();\n"
            + "        } catch (Throwable t) { srvErr = t; }\n"
            + "      }, \"silent-server\");\n"
            + "      srv.start();\n"
            + "      Socket c = new Socket(lo(), ss.getLocalPort());\n"
            + "      c.setSoTimeout(200);\n"
            + "      try {\n"
            + "        int b = c.getInputStream().read();\n"
            + "        throw new AssertionError(\"expected SocketTimeoutException, read \" + b);\n"
            + "      } catch (SocketTimeoutException expected) {\n"
            + "      }\n"
            + "      c.close();\n"
            + "      srv.join();\n"
            + "      check();\n"
            + "      if (!\"read=-1\".equals(srvResult)) throw new AssertionError(\"server saw \" + srvResult);\n"
            + "    }\n"
            + "  }\n"
            // e1. blocked read released by a local close from another thread
            + "  public static void closeReleasesReader() throws Exception {\n"
            + "    srvErr = null;\n"
            + "    srvResult = null;\n"
            + "    accepted = null;\n"
            + "    CountDownLatch acc = new CountDownLatch(1);\n"
            + "    try (ServerSocket ss = new ServerSocket(0, 50, lo())) {\n"
            + "      Thread srv = new Thread(() -> {\n"
            + "        try {\n"
            + "          Socket s = ss.accept();\n"
            + "          accepted = s;\n"
            + "          acc.countDown();\n"
            + "          int b = s.getInputStream().read();\n"
            + "          srvResult = \"read=\" + b;\n"
            + "        } catch (SocketException e) {\n"
            + "          srvResult = \"SocketException\";\n"
            + "        } catch (Throwable t) { srvErr = t; }\n"
            + "      }, \"close-server\");\n"
            + "      srv.start();\n"
            + "      try (Socket c = new Socket(lo(), ss.getLocalPort())) {\n"
            + "        acc.await();\n"
            + "        accepted.close();\n"
            + "        srv.join();\n"
            + "      }\n"
            + "      check();\n"
            + "      if (!\"SocketException\".equals(srvResult)) throw new AssertionError(\"server saw \" + srvResult);\n"
            + "    }\n"
            + "  }\n"
            // e2. blocked read released by the peer closing (EOF)
            + "  public static void peerCloseGivesEof() throws Exception {\n"
            + "    srvErr = null;\n"
            + "    srvResult = null;\n"
            + "    try (ServerSocket ss = new ServerSocket(0, 50, lo())) {\n"
            + "      Thread srv = new Thread(() -> {\n"
            + "        try (Socket s = ss.accept()) {\n"
            + "          srvResult = \"read=\" + s.getInputStream().read();\n"
            + "        } catch (Throwable t) { srvErr = t; }\n"
            + "      }, \"eof-server\");\n"
            + "      srv.start();\n"
            + "      Socket c = new Socket(lo(), ss.getLocalPort());\n"
            + "      c.close();\n"
            + "      srv.join();\n"
            + "      check();\n"
            + "      if (!\"read=-1\".equals(srvResult)) throw new AssertionError(\"server saw \" + srvResult);\n"
            + "    }\n"
            + "  }\n"
            // f. true protocol deadlock: both sides read, nobody writes
            + "  public static void bothRead() throws Exception {\n"
            + "    try (ServerSocket ss = new ServerSocket(0, 50, lo())) {\n"
            + "      Thread srv = new Thread(() -> {\n"
            + "        try (Socket s = ss.accept()) {\n"
            + "          s.getInputStream().read();\n"
            + "        } catch (IOException e) { srvErr = e; }\n"
            + "      }, \"deadlock-server\");\n"
            + "      srv.start();\n"
            + "      try (Socket c = new Socket(lo(), ss.getLocalPort())) {\n"
            + "        c.getInputStream().read();\n"
            + "      }\n"
            + "      srv.join();\n"
            + "    }\n"
            + "  }\n"
            // g1. accept with SO_TIMEOUT and no client
            + "  public static void acceptTimeout() throws Exception {\n"
            + "    try (ServerSocket ss = new ServerSocket(0, 50, lo())) {\n"
            + "      ss.setSoTimeout(100);\n"
            + "      try {\n"
            + "        ss.accept();\n"
            + "        throw new AssertionError(\"expected SocketTimeoutException\");\n"
            + "      } catch (SocketTimeoutException expected) {\n"
            + "      }\n"
            + "      if (ss.getSoTimeout() != 100) throw new AssertionError(\"SO_TIMEOUT mutated\");\n"
            + "    }\n"
            + "  }\n"
            // g2. accept released by ServerSocket.close()
            + "  public static void closeReleasesAccept() throws Exception {\n"
            + "    srvErr = null;\n"
            + "    srvResult = null;\n"
            + "    ServerSocket ss = new ServerSocket(0, 50, lo());\n"
            + "    Thread srv = new Thread(() -> {\n"
            + "      try {\n"
            + "        ss.accept();\n"
            + "        srvResult = \"accepted\";\n"
            + "      } catch (SocketException e) {\n"
            + "        srvResult = \"SocketException\";\n"
            + "      } catch (Throwable t) { srvErr = t; }\n"
            + "    }, \"accept-server\");\n"
            + "    srv.start();\n"
            + "    Thread.yield();\n"
            + "    ss.close();\n"
            + "    srv.join();\n"
            + "    check();\n"
            + "    if (!\"SocketException\".equals(srvResult)) throw new AssertionError(\"server saw \" + srvResult);\n"
            + "  }\n"
            // h. idle acceptor and idle connection handler left blocked when the test body returns
            + "  public static void idleServerAtEnd() throws Exception {\n"
            + "    ServerSocket ss = new ServerSocket(0, 50, lo());\n"
            + "    keptServer = ss;\n"
            + "    Thread srv = new Thread(() -> {\n"
            + "      try {\n"
            + "        while (true) {\n"
            + "          Socket s = ss.accept();\n"
            + "          Thread h = new Thread(() -> {\n"
            + "            try {\n"
            + "              BufferedReader r = new BufferedReader(new InputStreamReader(s.getInputStream(), StandardCharsets.UTF_8));\n"
            + "              OutputStream o = s.getOutputStream();\n"
            + "              String line;\n"
            + "              while ((line = r.readLine()) != null) {\n"
            + "                o.write((line + \"\\n\").getBytes(StandardCharsets.UTF_8));\n"
            + "                o.flush();\n"
            + "              }\n"
            + "              s.close();\n"
            + "            } catch (IOException ignored) {\n"
            + "            }\n"
            + "          }, \"idle-handler\");\n"
            + "          keptHandler = h;\n"
            + "          h.setDaemon(true);\n"
            + "          h.start();\n"
            + "        }\n"
            + "      } catch (IOException ignored) {\n"
            + "      }\n"
            + "    }, \"idle-acceptor\");\n"
            + "    keptAcceptor = srv;\n"
            + "    srv.setDaemon(true);\n"
            + "    srv.start();\n"
            + "    Socket c = new Socket(lo(), ss.getLocalPort());\n"
            + "    keptClient = c;\n"
            + "    OutputStream o = c.getOutputStream();\n"
            + "    o.write(\"ping\\n\".getBytes(StandardCharsets.UTF_8));\n"
            + "    o.flush();\n"
            + "    BufferedReader r = new BufferedReader(new InputStreamReader(c.getInputStream(), StandardCharsets.UTF_8));\n"
            + "    String line = r.readLine();\n"
            + "    if (!\"ping\".equals(line)) throw new AssertionError(\"echo mismatch: \" + line);\n"
            + "  }\n"
            + "  static volatile Thread keptAcceptor;\n"
            + "  static volatile Thread keptHandler;\n"
            + "  public static void cleanupIdle() throws Exception {\n"
            + "    Socket c = keptClient; keptClient = null;\n"
            + "    ServerSocket ss = keptServer; keptServer = null;\n"
            + "    Thread h = keptHandler; keptHandler = null;\n"
            + "    Thread srv = keptAcceptor; keptAcceptor = null;\n"
            + "    if (c != null) c.close();\n"
            + "    if (ss != null) ss.close();\n"
            + "    if (h != null) h.join(2000L);\n"
            + "    if (srv != null) srv.join(2000L);\n"
            + "  }\n"
            // i. untracked peer (plain unmanaged JDK server thread)
            + "  public static void untrackedClient(int port) throws Exception {\n"
            + "    try (Socket c = new Socket(lo(), port)) {\n"
            + "      OutputStream o = c.getOutputStream();\n"
            + "      o.write(\"hi\\n\".getBytes(StandardCharsets.UTF_8));\n"
            + "      o.flush();\n"
            + "      BufferedReader r = new BufferedReader(new InputStreamReader(c.getInputStream(), StandardCharsets.UTF_8));\n"
            + "      String line = r.readLine();\n"
            + "      if (!\"re:hi\".equals(line)) throw new AssertionError(\"untracked reply: \" + line);\n"
            + "    }\n"
            + "  }\n"
            + "  public static void untrackedClientWithBusyThread(int port) throws Exception {\n"
            + "    srvErr = null;\n"
            + "    busy = 0;\n"
            + "    Thread cli = new Thread(() -> {\n"
            + "      try { untrackedClient(port); } catch (Throwable t) { srvErr = t; }\n"
            + "    }, \"untracked-client\");\n"
            + "    cli.start();\n"
            + "    for (int i = 0; i < 20; i++) {\n"
            + "      busy = busy + 1;\n"
            + "      Thread.yield();\n"
            + "    }\n"
            + "    cli.join();\n"
            + "    check();\n"
            + "  }\n"
            // k. hooked SocketChannel connect, then cooperative ServerSocket.accept in the same thread
            + "  public static void channelConnectThenAccept(ServerSocket external) throws Exception {\n"
            + "    ServerSocket ss = external != null ? external : new ServerSocket(0, 50, lo());\n"
            + "    try (java.nio.channels.SocketChannel ch = java.nio.channels.SocketChannel.open()) {\n"
            + "      ch.connect(new InetSocketAddress(lo(), ss.getLocalPort()));\n"
            + "      try (Socket s = ss.accept()) {\n"
            + "        if (!s.isConnected()) throw new AssertionError(\"not connected\");\n"
            + "      }\n"
            + "    } finally {\n"
            + "      if (external == null) ss.close();\n"
            + "    }\n"
            + "  }\n"
            + "  public static void channelConnectThenAcceptOwn() throws Exception {\n"
            + "    channelConnectThenAccept(null);\n"
            + "  }\n"
            // j. untracked peer that never answers: the run must end promptly with an honest failure
            + "  public static void untrackedSilentPeer(int port) throws Exception {\n"
            + "    srvErr = null;\n"
            + "    Thread cli = new Thread(() -> {\n"
            + "      try (Socket c = new Socket(lo(), port)) {\n"
            + "        c.getInputStream().read();\n"
            + "      } catch (Throwable t) { srvErr = t; }\n"
            + "    }, \"silent-client\");\n"
            + "    cli.start();\n"
            + "    cli.join();\n"
            + "  }\n"
            + "}\n";

    private static Path classesDir;

    @BeforeAll
    static void compileTarget(@TempDir Path dir) throws IOException {
        classesDir = dir.resolve("classes");
        compileSources(classesDir, Collections.singletonMap("sample/NetTarget.java", TARGET));
    }

    @AfterEach
    void sessionMustNotLeak() {
        assertFalse(RewindScheduler.isActive(), "a scheduler session leaked out of the test");
    }

    private static void compileSources(Path dir, Map<String, String> sources) throws IOException {
        Files.createDirectories(dir);
        Path srcRoot = Files.createTempDirectory(dir.getParent(), "src-");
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
            List<String> opts = List.of("--release", "11", "-g", "-d", dir.toAbsolutePath().toString());
            boolean ok = compiler.getTask(
                    new OutputStreamWriter(errBuf, StandardCharsets.UTF_8), fm, null, opts, null, units
            ).call();
            assertTrue(ok, "Compilation failed:\n" + errBuf.toString(StandardCharsets.UTF_8));
        }
    }

    private static final class TransformingDirClassLoader extends URLClassLoader {
        private final Path dir;
        private final RewindClassTransformer transformer = new RewindClassTransformer();

        TransformingDirClassLoader(Path dir, ClassLoader parent) throws IOException {
            super(new URL[]{dir.toUri().toURL()}, parent);
            this.dir = dir;
        }

        @Override
        protected Class<?> loadClass(String name, boolean resolve) throws ClassNotFoundException {
            synchronized (getClassLoadingLock(name)) {
                Class<?> existing = findLoadedClass(name);
                if (existing != null) {
                    return existing;
                }
                Path classFile = dir.resolve(name.replace('.', '/') + ".class");
                if (Files.isRegularFile(classFile)) {
                    try {
                        byte[] raw = Files.readAllBytes(classFile);
                        byte[] transformed = transform(name.replace('.', '/'), raw);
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

        private byte[] transform(String internalName, byte[] raw) throws IllegalClassFormatException {
            String prev = System.getProperty("rewind.granularity");
            try {
                System.setProperty("rewind.granularity", "full");
                return transformer.transform(null, this, internalName, null, null, raw);
            } finally {
                if (prev == null) {
                    System.clearProperty("rewind.granularity");
                } else {
                    System.setProperty("rewind.granularity", prev);
                }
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
        cfg.maxSteps = 200_000L;
        cfg.failOnUnmanaged = true;
        return cfg;
    }

    private static SessionConfig replayConfig(Path replayDir, SessionConfig orig, Path origDir) {
        SessionConfig cfg = newConfig(replayDir, orig.seed);
        cfg.mode = Mode.REPLAY;
        cfg.strategy = orig.strategy;
        cfg.depth = orig.depth;
        cfg.maxSteps = orig.maxSteps;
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

    private static Object invoke(Class<?> target, String method, Object... args) throws Throwable {
        Class<?>[] types = new Class<?>[args.length];
        for (int i = 0; i < args.length; i++) {
            types[i] = args[i] instanceof Integer ? int.class : args[i].getClass();
        }
        try {
            return target.getMethod(method, types).invoke(null, args);
        } catch (InvocationTargetException e) {
            throw e.getCause();
        }
    }

    private static Class<?> loadTarget(TransformingDirClassLoader loader) throws ClassNotFoundException {
        return Class.forName("sample.NetTarget", true, loader);
    }

    private static TransformingDirClassLoader newLoader() throws IOException {
        return new TransformingDirClassLoader(classesDir, CooperativeSocketTest.class.getClassLoader());
    }

    private static String describe(SessionResult res) {
        return res.status + (res.failure != null ? " " + res.failure.kind + ": " + res.failure.message : "");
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

    private static SessionResult runTarget(Path runDir, long seed, String method, Object... args) throws Exception {
        return runTarget(newConfig(runDir, seed), method, args);
    }

    private static SessionResult runTarget(SessionConfig cfg, String method, Object... args) throws Exception {
        try (TransformingDirClassLoader loader = newLoader()) {
            Class<?> cls = loadTarget(loader);
            return runSession(cfg, () -> invoke(cls, method, args));
        }
    }

    // ---------------------------------------------------------------------------------------------

    @Test
    void echoPassesDeterministicallyAndReplays(@TempDir Path dir) throws Exception {
        for (long seed = 1; seed <= 50; seed++) {
            Path runDir = dir.resolve("echo-" + seed);
            SessionResult res = runTarget(runDir, seed, "echo");
            final long s = seed;
            assertEquals("pass", res.status, () -> "seed " + s + ": " + describe(res));
            assertTrue(res.replayable, "seed " + seed + " not replayable");
            assertTrue(eventsOfKind(runDir, EventKind.UNMANAGED).isEmpty(), "seed " + seed + " has UNMANAGED events");
        }

        Path first = dir.resolve("echo-det-a");
        SessionConfig cfgA = newConfig(first, 7L);
        SessionResult a = runTarget(cfgA, "echo");
        SessionResult b = runTarget(dir.resolve("echo-det-b"), 7L, "echo");
        assertEquals("pass", a.status, () -> describe(a));
        assertEquals("pass", b.status, () -> describe(b));
        assertTrue(a.steps > 0);
        assertEquals(a.eventHash, b.eventHash, "same seed must give the same eventHash");
        assertEquals(a.steps, b.steps);

        SessionResult replay = runTarget(replayConfig(dir.resolve("echo-replay"), cfgA, first), "echo");
        assertEquals("pass", replay.status, () -> "replay: " + describe(replay));
        assertEquals(a.eventHash, replay.eventHash, "replay must reproduce the recorded eventHash");
    }

    @Test
    void raceAfterReplyIsFoundAndMissed(@TempDir Path dir) throws Exception {
        int pass = 0;
        int fail = 0;
        List<String> other = new ArrayList<>();
        for (long seed = 1; seed <= 50; seed++) {
            SessionResult res = runTarget(dir.resolve("racy-" + seed), seed, "racy");
            if ("pass".equals(res.status)) {
                pass++;
            } else if (res.failure != null && res.failure.message != null
                    && res.failure.message.contains("stale counter")) {
                fail++;
            } else {
                other.add("seed " + seed + ": " + describe(res));
            }
        }
        assertTrue(other.isEmpty(), "unexpected outcomes: " + other);
        assertTrue(pass > 0, "no seed passed (fail=" + fail + ")");
        assertTrue(fail > 0, "race never found in 50 seeds (pass=" + pass + ")");
    }

    @Test
    void largePayloadBothWaysUsesVirtualFlowControl(@TempDir Path dir) throws Exception {
        for (long seed = 1; seed <= 3; seed++) {
            Path runDir = dir.resolve("large-" + seed);
            SessionResult res = runTarget(runDir, seed, "large");
            final long s = seed;
            assertEquals("pass", res.status, () -> "seed " + s + ": " + describe(res));
            assertTrue(eventsOfKind(runDir, EventKind.UNMANAGED).isEmpty());
        }
    }

    @Test
    void readSoTimeoutExpiresInVirtualTime(@TempDir Path dir) throws Exception {
        for (long seed = 1; seed <= 5; seed++) {
            SessionResult res = runTarget(dir.resolve("rto-" + seed), seed, "readTimeout");
            final long s = seed;
            assertEquals("pass", res.status, () -> "seed " + s + ": " + describe(res));
            assertTrue(res.virtualTimeNs >= 200_000_000L, "virtual clock did not reach the timeout: " + res.virtualTimeNs);
        }
    }

    @Test
    void blockedReadIsReleasedByCloseAndByPeerClose(@TempDir Path dir) throws Exception {
        for (long seed = 1; seed <= 10; seed++) {
            SessionResult r1 = runTarget(dir.resolve("close-" + seed), seed, "closeReleasesReader");
            SessionResult r2 = runTarget(dir.resolve("eof-" + seed), seed, "peerCloseGivesEof");
            final long s = seed;
            assertEquals("pass", r1.status, () -> "close seed " + s + ": " + describe(r1));
            assertEquals("pass", r2.status, () -> "eof seed " + s + ": " + describe(r2));
        }
    }

    @Test
    void bothSidesReadingIsReportedAsDeadlockQuickly(@TempDir Path dir) throws Exception {
        for (long seed = 1; seed <= 3; seed++) {
            long t0 = System.nanoTime();
            SessionResult res = runTarget(dir.resolve("dl-" + seed), seed, "bothRead");
            long ms = (System.nanoTime() - t0) / 1_000_000L;
            final long s = seed;
            assertEquals("deadlock", res.status, () -> "seed " + s + ": " + describe(res));
            assertTrue(ms < 3_000L, "deadlock took " + ms + " ms to report");
        }
    }

    @Test
    void acceptTimesOutInVirtualTimeAndIsReleasedByClose(@TempDir Path dir) throws Exception {
        SessionResult t = runTarget(dir.resolve("accept-timeout"), 3L, "acceptTimeout");
        assertEquals("pass", t.status, () -> describe(t));
        assertTrue(t.virtualTimeNs >= 100_000_000L, "virtual clock did not reach the timeout: " + t.virtualTimeNs);
        for (long seed = 1; seed <= 10; seed++) {
            SessionResult res = runTarget(dir.resolve("accept-close-" + seed), seed, "closeReleasesAccept");
            final long s = seed;
            assertEquals("pass", res.status, () -> "seed " + s + ": " + describe(res));
        }
    }

    @Test
    void idleServerThreadsBlockedAtSessionEndDoNotHangOrFail(@TempDir Path dir) throws Throwable {
        try (TransformingDirClassLoader loader = newLoader()) {
            Class<?> cls = loadTarget(loader);
            for (long seed = 1; seed <= 5; seed++) {
                long t0 = System.nanoTime();
                SessionResult res = runSession(newConfig(dir.resolve("idle-" + seed), seed),
                        () -> invoke(cls, "idleServerAtEnd"));
                long ms = (System.nanoTime() - t0) / 1_000_000L;
                invoke(cls, "cleanupIdle");
                final long s = seed;
                assertEquals("pass", res.status, () -> "seed " + s + ": " + describe(res));
                assertTrue(ms < 5_000L, "session took " + ms + " ms");
            }
        }
    }

    /** Plain JDK echo server on an unmanaged thread, outside any session and outside instrumented code. */
    private static Thread startUntrackedServer(ServerSocket ss, boolean reply) {
        Thread t = new Thread(() -> {
            while (!ss.isClosed()) {
                try (Socket s = ss.accept()) {
                    BufferedReader r = new BufferedReader(new InputStreamReader(s.getInputStream(), StandardCharsets.UTF_8));
                    if (!reply) {
                        r.read();
                        continue;
                    }
                    String line = r.readLine();
                    OutputStream o = s.getOutputStream();
                    o.write(("re:" + line + "\n").getBytes(StandardCharsets.UTF_8));
                    o.flush();
                } catch (IOException e) {
                    if (ss.isClosed()) {
                        return;
                    }
                }
            }
        }, "untracked-test-server");
        t.setDaemon(true);
        t.start();
        return t;
    }

    @Test
    void untrackedPeerCompletesViaExternalSuspend(@TempDir Path dir) throws Exception {
        try (ServerSocket ss = new ServerSocket(0, 50, InetAddress.getLoopbackAddress())) {
            startUntrackedServer(ss, true);
            int port = ss.getLocalPort();
            for (long seed = 1; seed <= 5; seed++) {
                SessionResult single = runTarget(dir.resolve("untracked-" + seed), seed, "untrackedClient", port);
                SessionResult multi = runTarget(dir.resolve("untracked-busy-" + seed), seed,
                        "untrackedClientWithBusyThread", port);
                final long s = seed;
                assertEquals("pass", single.status, () -> "seed " + s + ": " + describe(single));
                assertEquals("pass", multi.status, () -> "busy seed " + s + ": " + describe(multi));
            }
        }
    }

    private static long probeEvents(Path runDir) throws IOException {
        return EventLog.readAll(runDir.resolve("events.jsonl")).stream()
                .filter(e -> "io.probe_ready".equals(e.op))
                .count();
    }

    @Test
    void hookedChannelConnectIsAcceptedWithoutReadinessProbe(@TempDir Path dir) throws Throwable {
        Path own = dir.resolve("chan-own");
        SessionConfig ownCfg = newConfig(own, 11L);
        SessionResult ownRes = runTarget(ownCfg, "channelConnectThenAcceptOwn");
        assertEquals("pass", ownRes.status, () -> describe(ownRes));
        assertEquals(0L, probeEvents(own), "hooked connect must feed the listener model");
        SessionResult replay = runTarget(replayConfig(dir.resolve("chan-own-replay"), ownCfg, own),
                "channelConnectThenAcceptOwn");
        assertEquals("pass", replay.status, () -> "replay: " + describe(replay));
        assertEquals(ownRes.eventHash, replay.eventHash);

        // Listener created outside the session and outside instrumented code (known to the reactor only at accept).
        try (ServerSocket ss = new ServerSocket(0, 50, InetAddress.getLoopbackAddress())) {
            Path ext = dir.resolve("chan-ext");
            try (TransformingDirClassLoader loader = newLoader()) {
                Class<?> cls = loadTarget(loader);
                SessionResult res = runSession(newConfig(ext, 12L), () -> {
                    try {
                        cls.getMethod("channelConnectThenAccept", ServerSocket.class).invoke(null, ss);
                    } catch (InvocationTargetException e) {
                        throw e.getCause();
                    }
                });
                assertEquals("pass", res.status, () -> describe(res));
            }
            assertEquals(0L, probeEvents(ext), "early hooked connect must be counted when the listener appears");
        }
    }

    @Test
    void untrackedSilentPeerEndsPromptlyWithHonestFailure(@TempDir Path dir) throws Exception {
        try (ServerSocket ss = new ServerSocket(0, 50, InetAddress.getLoopbackAddress())) {
            startUntrackedServer(ss, false);
            SessionConfig cfg = newConfig(dir.resolve("silent"), 5L);
            cfg.unmanagedBlockMs = 500L;
            long t0 = System.nanoTime();
            SessionResult res = runTarget(cfg, "untrackedSilentPeer", ss.getLocalPort());
            long ms = (System.nanoTime() - t0) / 1_000_000L;
            assertNotEquals("pass", res.status, () -> describe(res));
            assertTrue("unmanaged_error".equals(res.status) || "deadlock".equals(res.status), () -> describe(res));
            assertTrue(ms < 5_000L, "session took " + ms + " ms to end");
        }
    }
}
