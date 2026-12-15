package dev.rewind;

import dev.rewind.agent.BytecodeCache;
import dev.rewind.agent.ClassSummaryIndex;
import dev.rewind.agent.RewindClassTransformer;
import dev.rewind.rt.EventLog;
import dev.rewind.rt.EventLog.CanonicalEvent;
import dev.rewind.rt.RewindAqsHooks;
import dev.rewind.rt.RewindDurationHooks;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindInstrumentationCoverage;
import dev.rewind.rt.RewindReentrantLock;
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
import java.lang.invoke.CallSite;
import java.lang.invoke.LambdaMetafactory;
import java.lang.invoke.MethodHandle;
import java.lang.invoke.MethodHandleInfo;
import java.lang.invoke.MethodHandles;
import java.lang.invoke.MethodType;
import java.lang.invoke.VarHandle;
import java.lang.reflect.Method;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.nio.channels.ServerSocketChannel;
import java.nio.channels.SocketChannel;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.time.Duration;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;
import java.util.concurrent.locks.StampedLock;

import static org.junit.jupiter.api.Assertions.*;

@Timeout(90)
public class WaveUJvmFixesTest {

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
                WaveUJvmFixesTest.class.getClassLoader(), rawMap, transMap);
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

    // -------------------------------------------------------------------------
    // 1. U-JVM-01: Failed reflective volatile writes do NOT manufacture HB edges
    // -------------------------------------------------------------------------

    @Test
    void failedReflectiveVolatileWriteDoesNotManufactureHb(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-u01");
        String targetSrc = ""
                + "package waveu.u01;\n"
                + "public class Target {\n"
                + "    private static volatile int privFlag = 0;\n"
                + "    public static int payload = 0;\n"
                + "    public static int readFlag() { return privFlag; }\n"
                + "    public static int readPayload() { return payload; }\n"
                + "    public static void reset() { privFlag = 0; payload = 0; }\n"
                + "}\n";
        String driverSrc = ""
                + "package waveu.u01;\n"
                + "import java.lang.reflect.Field;\n"
                + "import java.lang.reflect.InvocationTargetException;\n"
                + "import java.lang.reflect.Method;\n"
                + "public class Driver {\n"
                + "    public static boolean writeFailDirect() throws Exception {\n"
                + "        Target.payload = 42;\n"
                + "        Field f = Target.class.getDeclaredField(\"privFlag\");\n"
                + "        try {\n"
                + "            f.setInt(null, 1);\n"
                + "            return false;\n"
                + "        } catch (IllegalAccessException expected) {\n"
                + "            return true;\n"
                + "        }\n"
                + "    }\n"
                + "    public static boolean writeFailBadType() throws Exception {\n"
                + "        Target.payload = 42;\n"
                + "        Field f = Target.class.getDeclaredField(\"privFlag\");\n"
                + "        f.setAccessible(true);\n"
                + "        try {\n"
                + "            f.set(null, \"not-an-int\");\n"
                + "            return false;\n"
                + "        } catch (IllegalArgumentException expected) {\n"
                + "            return true;\n"
                + "        }\n"
                + "    }\n"
                + "    public static boolean writeFailMethodInvoke() throws Exception {\n"
                + "        Target.payload = 42;\n"
                + "        Field f = Target.class.getDeclaredField(\"privFlag\");\n"
                + "        Method setInt = Field.class.getMethod(\"setInt\", Object.class, int.class);\n"
                + "        try {\n"
                + "            setInt.invoke(f, new Object[]{ null, Integer.valueOf(1) });\n"
                + "            return false;\n"
                + "        } catch (InvocationTargetException expected) {\n"
                + "            return expected.getCause() instanceof IllegalAccessException;\n"
                + "        }\n"
                + "    }\n"
                + "    public static void writeSuccessDirect() throws Exception {\n"
                + "        Target.payload = 42;\n"
                + "        Field f = Target.class.getDeclaredField(\"privFlag\");\n"
                + "        f.setAccessible(true);\n"
                + "        f.setInt(null, 1);\n"
                + "    }\n"
                + "    public static void writeSuccessMethodInvoke() throws Exception {\n"
                + "        Target.payload = 42;\n"
                + "        Field f = Target.class.getDeclaredField(\"privFlag\");\n"
                + "        f.setAccessible(true);\n"
                + "        Method setInt = Field.class.getMethod(\"setInt\", Object.class, int.class);\n"
                + "        setInt.invoke(f, new Object[]{ null, Integer.valueOf(1) });\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Map.of(
                "waveu/u01/Target.java", targetSrc,
                "waveu/u01/Driver.java", driverSrc));

        String[] internals = {"waveu/u01/Target", "waveu/u01/Driver"};
        ClassLoader loader = loadTransformedClasses(classesDir, internals, "full", false, true);
        Class<?> targetCls = Class.forName("waveu.u01.Target", true, loader);
        Class<?> driverCls = Class.forName("waveu.u01.Driver", true, loader);

        // 1) Failed direct Field.setInt must NOT manufacture volatile HB on privFlag
        assertRunDetectsPayloadRace(dir.resolve("fail-direct"), targetCls, driverCls, "writeFailDirect", true);

        // 2) Failed Field.set (IllegalArgumentException after setAccessible) must NOT manufacture volatile HB
        assertRunDetectsPayloadRace(dir.resolve("fail-bad-type"), targetCls, driverCls, "writeFailBadType", true);

        // 3) Failed Method.invoke(Field.setInt) must NOT manufacture volatile HB
        assertRunDetectsPayloadRace(dir.resolve("fail-invoke"), targetCls, driverCls, "writeFailMethodInvoke", true);

        // 4) Successful Field.setInt and Method.invoke(Field.setInt) DO publish volatile HB
        assertSuccessfulReflectiveWriteEstablishesHb(dir.resolve("ok-direct"), targetCls, driverCls, "writeSuccessDirect");
        assertSuccessfulReflectiveWriteEstablishesHb(dir.resolve("ok-invoke"), targetCls, driverCls, "writeSuccessMethodInvoke");
    }

    private void assertRunDetectsPayloadRace(
            Path runDir, Class<?> targetCls, Class<?> driverCls, String methodName, boolean expectRace)
            throws Throwable {
        boolean sawRace = false;
        boolean sawYieldAtSet = false;
        for (long seed = 1; seed <= 12; seed++) {
            targetCls.getMethod("reset").invoke(null);
            Path sDir = runDir.resolve("seed-" + seed);
            RewindScheduler.SessionConfig sCfg = baseConfig(sDir, seed);
            sCfg.detectRaces = true;
            sCfg.staleReads = false;
            AtomicBoolean writerDone = new AtomicBoolean();
            RewindScheduler.SessionResult r = runSession(sCfg, sched -> {
                RewindThread reader = spawn(() -> {
                    while (!writerDone.get()) {
                        RewindHooks.threadYield("U01.java", 20);
                    }
                    targetCls.getMethod("readFlag").invoke(null);
                    targetCls.getMethod("readPayload").invoke(null);
                });
                RewindThread writer = spawn(() -> {
                    boolean ok = (Boolean) driverCls.getMethod(methodName).invoke(null);
                    assertTrue(ok, methodName + " should fail reflectively");
                    writerDone.set(true);
                });
                RewindHooks.threadJoin(writer, "U01.java", 30);
                RewindHooks.threadJoin(reader, "U01.java", 31);
            });
            assertEquals("pass", r.status);
            List<CanonicalEvent> events = readEvents(sDir);
            if (hasDataRaceOn(events, "Target#payload")) {
                sawRace = true;
            }
            for (CanonicalEvent ev : events) {
                if (ev.kind == EventLog.EventKind.MEM_WRITE && ev.res != null && ev.res.contains("privFlag")) {
                    sawYieldAtSet = true;
                }
            }
        }
        assertTrue(sawYieldAtSet, methodName + " must preserve pre-write scheduling point on privFlag");
        assertEquals(expectRace, sawRace, methodName + " race presence on Target#payload");
    }

    private void assertSuccessfulReflectiveWriteEstablishesHb(
            Path runDir, Class<?> targetCls, Class<?> driverCls, String methodName) throws Throwable {
        for (long seed = 1; seed <= 12; seed++) {
            targetCls.getMethod("reset").invoke(null);
            Path sDir = runDir.resolve("seed-" + seed);
            RewindScheduler.SessionConfig cfg = baseConfig(sDir, seed);
            cfg.detectRaces = true;
            cfg.staleReads = true;
            RewindHooks.STALE_READS_ACTIVE = true;
            try {
                AtomicInteger observedPayload = new AtomicInteger(-1);
                RewindScheduler.SessionResult r = runSession(cfg, sched -> {
                    RewindThread reader = spawn(() -> {
                        while (((Integer) targetCls.getMethod("readFlag").invoke(null)).intValue() == 0) {
                            RewindHooks.threadYield("U01.java", 40);
                        }
                        observedPayload.set((Integer) targetCls.getMethod("readPayload").invoke(null));
                    });
                    RewindThread writer = spawn(() -> driverCls.getMethod(methodName).invoke(null));
                    RewindHooks.threadJoin(writer, "U01.java", 50);
                    RewindHooks.threadJoin(reader, "U01.java", 51);
                });
                assertEquals("pass", r.status);
                assertEquals(42, observedPayload.get(),
                        methodName + " must establish HB (no stale payload) on seed " + seed);
                assertFalse(hasDataRaceOn(readEvents(sDir), "Target#payload"),
                        methodName + " must establish HB (no false data race) on seed " + seed);
            } finally {
                RewindHooks.STALE_READS_ACTIVE = false;
            }
        }
    }

    // -------------------------------------------------------------------------
    // 2. U-JVM-02: Gathering socket writes must not interleave with concurrent writes
    // -------------------------------------------------------------------------

    @Test
    void gatheringSocketWritesDoNotCorruptByteStream(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-u02");
        String src = ""
                + "package waveu.u02;\n"
                + "import java.io.IOException;\n"
                + "import java.nio.ByteBuffer;\n"
                + "import java.nio.channels.SocketChannel;\n"
                + "public class SocketGatherer {\n"
                + "    public static long writeTwo(SocketChannel ch, byte[] a, byte[] b) throws IOException {\n"
                + "        ByteBuffer[] bufs = new ByteBuffer[] { ByteBuffer.wrap(a), ByteBuffer.wrap(b) };\n"
                + "        return ch.write(bufs);\n"
                + "    }\n"
                + "    public static long writeSlice(SocketChannel ch, byte[] a, byte[] b) throws IOException {\n"
                + "        ByteBuffer[] bufs = new ByteBuffer[] { ByteBuffer.allocate(1), ByteBuffer.wrap(a), ByteBuffer.wrap(b) };\n"
                + "        return ch.write(bufs, 1, 2);\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Map.of("waveu/u02/SocketGatherer.java", src));
        ClassLoader loader = loadTransformedClasses(
                classesDir, new String[]{"waveu/u02/SocketGatherer"}, "sync", false, false);
        Class<?> gathererCls = Class.forName("waveu.u02.SocketGatherer", true, loader);

        // Verify both small multi-buffer gathering writes and >WINDOW (64KB) gathering writes stay uncorrupted
        byte[] aSmall = new byte[128];
        byte[] bSmall = new byte[128];
        byte[] cSmall = new byte[128];
        byte[] dSmall = new byte[128];
        Arrays.fill(aSmall, (byte) 'A');
        Arrays.fill(bSmall, (byte) 'B');
        Arrays.fill(cSmall, (byte) 'C');
        Arrays.fill(dSmall, (byte) 'D');
        for (long seed = 1; seed <= 8; seed++) {
            verifyGatheringNoInterleaving(dir.resolve("small-" + seed), seed, gathererCls,
                    aSmall, bSmall, cSmall, dSmall);
        }

        byte[] aLarge = new byte[70 * 1024];
        byte[] bLarge = new byte[1024];
        byte[] cOther = new byte[512];
        byte[] dOther = new byte[512];
        Arrays.fill(aLarge, (byte) 'A');
        Arrays.fill(bLarge, (byte) 'B');
        Arrays.fill(cOther, (byte) 'C');
        Arrays.fill(dOther, (byte) 'D');
        verifyGatheringNoInterleaving(dir.resolve("large"), 3L, gathererCls,
                aLarge, bLarge, cOther, dOther);
    }

    private void verifyGatheringNoInterleaving(
            Path runDir, long seed, Class<?> gathererCls,
            byte[] a1, byte[] b1, byte[] c2, byte[] d2) throws Throwable {
        try (ServerSocketChannel ssc = RewindHooks.serverSocketChannelBind(
                ServerSocketChannel.open(), new InetSocketAddress(InetAddress.getLoopbackAddress(), 0), "U02.java", 1);
             SocketChannel client = SocketChannel.open()) {
            InetSocketAddress addr = (InetSocketAddress) ssc.getLocalAddress();
            int totalExpected = a1.length + b1.length + c2.length + d2.length;
            byte[] received = new byte[totalExpected];
            RewindScheduler.SessionConfig cfg = baseConfig(runDir, seed);
            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                AtomicReference<SocketChannel> serverConn = new AtomicReference<>();
                RewindThread acceptor = spawn(() -> {
                    SocketChannel accepted = RewindHooks.serverSocketChannelAccept(ssc, "U02.java", 2);
                    serverConn.set(accepted);
                    ByteBuffer dst = ByteBuffer.wrap(received);
                    while (dst.hasRemaining()) {
                        int n = RewindHooks.socketChannelRead(accepted, dst, "U02.java", 3);
                        if (n < 0) break;
                    }
                    RewindHooks.channelClose(accepted);
                });
                RewindHooks.socketChannelConnect(client, addr, "U02.java", 4);
                java.util.concurrent.atomic.AtomicLong n1 = new java.util.concurrent.atomic.AtomicLong();
                java.util.concurrent.atomic.AtomicLong n2 = new java.util.concurrent.atomic.AtomicLong();
                RewindThread w1 = spawn(() -> n1.set((Long) gathererCls.getMethod(
                        "writeTwo", SocketChannel.class, byte[].class, byte[].class)
                        .invoke(null, client, a1, b1)));
                RewindThread w2 = spawn(() -> n2.set((Long) gathererCls.getMethod(
                        "writeSlice", SocketChannel.class, byte[].class, byte[].class)
                        .invoke(null, client, c2, d2)));
                RewindHooks.threadJoin(w1, "U02.java", 5);
                RewindHooks.threadJoin(w2, "U02.java", 6);
                assertEquals(a1.length + b1.length, n1.get());
                assertEquals(c2.length + d2.length, n2.get());
                RewindHooks.channelClose(client);
                RewindHooks.threadJoin(acceptor, "U02.java", 7);
            });
            assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : "");
            byte[] opt1 = concat(a1, b1, c2, d2);
            byte[] opt2 = concat(c2, d2, a1, b1);
            assertTrue(Arrays.equals(received, opt1) || Arrays.equals(received, opt2),
                    "Gathering write stream was interleaved/corrupted on seed " + seed);
        }
    }

    private static byte[] concat(byte[]... parts) {
        int len = 0;
        for (byte[] p : parts) len += p.length;
        byte[] out = new byte[len];
        int pos = 0;
        for (byte[] p : parts) {
            System.arraycopy(p, 0, out, pos, p.length);
            pos += p.length;
        }
        return out;
    }

    // -------------------------------------------------------------------------
    // 3. U-JVM-03: AQS uncontended acquisition preserves release/acquire HB
    // -------------------------------------------------------------------------

    @Test
    void aqsUncontendedAcquirePreservesReleaseAcquireHb(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-u03");
        String src = ""
                + "package waveu.u03;\n"
                + "import java.util.concurrent.locks.AbstractQueuedLongSynchronizer;\n"
                + "import java.util.concurrent.locks.AbstractQueuedSynchronizer;\n"
                + "public class AqsBench {\n"
                + "    public static final class Mutex extends AbstractQueuedSynchronizer {\n"
                + "        public Mutex() { setState(1); }\n"
                + "        @Override protected boolean tryAcquire(int a) { return compareAndSetState(0, 1); }\n"
                + "        @Override protected boolean tryRelease(int a) { setState(0); return true; }\n"
                + "    }\n"
                + "    public static final class Latch extends AbstractQueuedSynchronizer {\n"
                + "        public Latch(int count) { setState(count); }\n"
                + "        @Override protected int tryAcquireShared(int a) { return getState() == 0 ? 1 : -1; }\n"
                + "        @Override protected boolean tryReleaseShared(int a) {\n"
                + "            for (;;) {\n"
                + "                int c = getState();\n"
                + "                if (c == 0) return false;\n"
                + "                if (compareAndSetState(c, c - 1)) return c == 1;\n"
                + "            }\n"
                + "        }\n"
                + "    }\n"
                + "    public static final class LongMutex extends AbstractQueuedLongSynchronizer {\n"
                + "        public LongMutex() { setState(1L); }\n"
                + "        @Override protected boolean tryAcquire(long a) { return compareAndSetState(0L, 1L); }\n"
                + "        @Override protected boolean tryRelease(long a) { setState(0L); return true; }\n"
                + "    }\n"
                + "    public int exclPayload;\n"
                + "    public int sharedPayload1;\n"
                + "    public int sharedPayload2;\n"
                + "    public int longPayload;\n"
                + "    public final Mutex mutex = new Mutex();\n"
                + "    public final Latch latch = new Latch(2);\n"
                + "    public final LongMutex longMutex = new LongMutex();\n"
                + "    public volatile boolean exclReady;\n"
                + "    public volatile boolean latchReady;\n"
                + "    public volatile boolean longReady;\n"
                + "    public void runExclWriter() { exclPayload = 111; mutex.release(1); exclReady = true; }\n"
                + "    public int runExclReader() {\n"
                + "        mutex.acquire(1);\n"
                + "        return exclPayload;\n"
                + "    }\n"
                + "    public void runSharedWriter1() { sharedPayload1 = 222; latch.releaseShared(1); }\n"
                + "    public void runSharedWriter2() { sharedPayload2 = 333; latch.releaseShared(1); latchReady = true; }\n"
                + "    public int runSharedReader() throws InterruptedException {\n"
                + "        latch.tryAcquireSharedNanos(1, 5_000_000_000L);\n"
                + "        return sharedPayload1 + sharedPayload2;\n"
                + "    }\n"
                + "    public void runLongWriter() { longPayload = 444; longMutex.release(1L); longReady = true; }\n"
                + "    public int runLongReader() throws InterruptedException {\n"
                + "        longMutex.tryAcquireNanos(1L, 5_000_000_000L);\n"
                + "        return longPayload;\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Map.of("waveu/u03/AqsBench.java", src));
        ClassLoader loader = loadTransformedClasses(
                classesDir,
                new String[]{
                        "waveu/u03/AqsBench",
                        "waveu/u03/AqsBench$Mutex",
                        "waveu/u03/AqsBench$Latch",
                        "waveu/u03/AqsBench$LongMutex"
                },
                "full", false, true);
        Class<?> benchCls = Class.forName("waveu.u03.AqsBench", true, loader);
        java.lang.reflect.Field exclReadyField = benchCls.getField("exclReady");
        java.lang.reflect.Field latchReadyField = benchCls.getField("latchReady");
        java.lang.reflect.Field longReadyField = benchCls.getField("longReady");

        for (long seed = 1; seed <= 6; seed++) {
            Path sDir = dir.resolve("seed-" + seed);
            RewindScheduler.SessionConfig cfg = baseConfig(sDir, seed);
            cfg.detectRaces = true;
            cfg.staleReads = true;
            RewindHooks.STALE_READS_ACTIVE = true;
            try {
                Object bench = benchCls.getConstructor().newInstance();
                AtomicInteger exclOut = new AtomicInteger();
                AtomicInteger sharedOut = new AtomicInteger();
                AtomicInteger longOut = new AtomicInteger();
                RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                    // Start readers BEFORE writers mutate payloads so only AQS release/acquire can carry HB.
                    // Wait on an unrelated ReentrantLock? No: wait on a spin until release has ALREADY completed
                    // WITHOUT reading any volatile field in the reader path before acquire? Wait: reading exclReady
                    // doesn't establish HB with exclPayload unless writer wrote exclReady AFTER exclPayload!
                    // To test ONLY AQS HB (and NOT exclReady volatile HB), let writers run first while readers
                    // yield via RewindHooks.threadYield until writer completes, using an uninstrumented AtomicBoolean!
                    AtomicBoolean exclDone = new AtomicBoolean();
                    AtomicBoolean sharedDone = new AtomicBoolean();
                    AtomicBoolean longDone = new AtomicBoolean();
                    RewindThread exclReader = spawn(() -> {
                        while (!exclDone.get()) {
                            RewindHooks.threadYield("U03.java", 1);
                        }
                        // Uncontended acquire(1): never parks!
                        exclOut.set((Integer) benchCls.getMethod("runExclReader").invoke(bench));
                    });
                    RewindThread sharedReader = spawn(() -> {
                        while (!sharedDone.get()) {
                            RewindHooks.threadYield("U03.java", 2);
                        }
                        // Uncontended tryAcquireSharedNanos: never parks!
                        sharedOut.set((Integer) benchCls.getMethod("runSharedReader").invoke(bench));
                    });
                    RewindThread longReader = spawn(() -> {
                        while (!longDone.get()) {
                            RewindHooks.threadYield("U03.java", 3);
                        }
                        longOut.set((Integer) benchCls.getMethod("runLongReader").invoke(bench));
                    });
                    RewindThread exclWriter = spawn(() -> {
                        benchCls.getMethod("runExclWriter").invoke(bench);
                        exclDone.set(true);
                    });
                    RewindThread sharedWriter1 = spawn(() -> benchCls.getMethod("runSharedWriter1").invoke(bench));
                    RewindThread sharedWriter2 = spawn(() -> {
                        RewindHooks.threadJoin(sharedWriter1, "U03.java", 4);
                        benchCls.getMethod("runSharedWriter2").invoke(bench);
                        sharedDone.set(true);
                    });
                    RewindThread longWriter = spawn(() -> {
                        benchCls.getMethod("runLongWriter").invoke(bench);
                        longDone.set(true);
                    });
                    RewindHooks.threadJoin(exclWriter, "U03.java", 5);
                    RewindHooks.threadJoin(sharedWriter2, "U03.java", 6);
                    RewindHooks.threadJoin(longWriter, "U03.java", 7);
                    RewindHooks.threadJoin(exclReader, "U03.java", 8);
                    RewindHooks.threadJoin(sharedReader, "U03.java", 9);
                    RewindHooks.threadJoin(longReader, "U03.java", 10);
                });
                assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : "");
                assertEquals(111, exclOut.get(), "seed " + seed);
                assertEquals(555, sharedOut.get(), "seed " + seed);
                assertEquals(444, longOut.get(), "seed " + seed);
                List<CanonicalEvent> events = readEvents(sDir);
                assertFalse(hasDataRaceOn(events, "AqsBench#exclPayload"), "seed " + seed);
                assertFalse(hasDataRaceOn(events, "AqsBench#sharedPayload1"), "seed " + seed);
                assertFalse(hasDataRaceOn(events, "AqsBench#sharedPayload2"), "seed " + seed);
                assertFalse(hasDataRaceOn(events, "AqsBench#longPayload"), "seed " + seed);
                assertNotNull(exclReadyField);
                assertNotNull(latchReadyField);
                assertNotNull(longReadyField);
            } finally {
                RewindHooks.STALE_READS_ACTIVE = false;
            }
        }
    }

    // -------------------------------------------------------------------------
    // 4. U-JVM-04: StampedLock.tryOptimisticRead() acquires writeReleaseHb early
    // -------------------------------------------------------------------------

    @Test
    void stampedLockOptimisticReadAcquiresHbBeforeValidate(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-u04");
        String src = ""
                + "package waveu.u04;\n"
                + "import java.util.concurrent.locks.StampedLock;\n"
                + "public class StampedSample {\n"
                + "    public final StampedLock lock = new StampedLock();\n"
                + "    public int x;\n"
                + "    public int y;\n"
                + "    public void write(int nx, int ny) {\n"
                + "        long s = lock.writeLock();\n"
                + "        try { x = nx; y = ny; } finally { lock.unlockWrite(s); }\n"
                + "    }\n"
                + "    public int optimisticReadSum() {\n"
                + "        long stamp = lock.tryOptimisticRead();\n"
                + "        if (stamp == 0L) return -1;\n"
                + "        int rx = x;\n"
                + "        int ry = y;\n"
                + "        return lock.validate(stamp) ? (rx + ry) : -2;\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Map.of("waveu/u04/StampedSample.java", src));
        ClassLoader loader = loadTransformedClasses(
                classesDir, new String[]{"waveu/u04/StampedSample"}, "full", false, true);
        Class<?> sampleCls = Class.forName("waveu.u04.StampedSample", true, loader);

        for (long seed = 1; seed <= 8; seed++) {
            Path sDir = dir.resolve("seed-" + seed);
            RewindScheduler.SessionConfig cfg = baseConfig(sDir, seed);
            cfg.detectRaces = true;
            cfg.staleReads = true;
            RewindHooks.STALE_READS_ACTIVE = true;
            try {
                Object sample = sampleCls.getConstructor().newInstance();
                AtomicInteger sum = new AtomicInteger();
                AtomicBoolean writeDone = new AtomicBoolean();
                RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                    RewindThread reader = spawn(() -> {
                        while (!writeDone.get()) {
                            RewindHooks.threadYield("U04.java", 1);
                        }
                        sum.set((Integer) sampleCls.getMethod("optimisticReadSum").invoke(sample));
                    });
                    RewindThread writer = spawn(() -> {
                        sampleCls.getMethod("write", int.class, int.class).invoke(sample, 100, 200);
                        writeDone.set(true);
                    });
                    RewindHooks.threadJoin(writer, "U04.java", 2);
                    RewindHooks.threadJoin(reader, "U04.java", 3);
                });
                assertEquals("pass", res.status);
                assertEquals(300, sum.get(), "optimistic read must not see stale values on seed " + seed);
                List<CanonicalEvent> events = readEvents(sDir);
                assertFalse(hasDataRaceOn(events, "StampedSample#x"),
                        "tryOptimisticRead must establish HB before validate on seed " + seed);
                assertFalse(hasDataRaceOn(events, "StampedSample#y"),
                        "tryOptimisticRead must establish HB before validate on seed " + seed);
            } finally {
                RewindHooks.STALE_READS_ACTIVE = false;
            }
        }

        // Also verify tryOptimisticRead() returning 0L when write-locked does NOT merge writeReleaseHb.
        RewindStampedLock directLock = new RewindStampedLock();
        long s = directLock.writeLock();
        assertEquals(0L, directLock.tryOptimisticRead());
        directLock.unlockWrite(s);
        assertTrue(directLock.tryOptimisticRead() != 0L);
    }

    // -------------------------------------------------------------------------
    // 5. U-JVM-05: Method-handle wrapping keeps revealDirect and LambdaMetafactory working
    // -------------------------------------------------------------------------

    @Test
    void wrappedDirectMethodHandlesSupportRevealDirectAndLambdaMetafactory(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-u05");
        String src = ""
                + "package waveu.u05;\n"
                + "import java.lang.invoke.*;\n"
                + "import java.lang.reflect.Field;\n"
                + "import java.lang.reflect.Method;\n"
                + "import java.nio.ByteBuffer;\n"
                + "import java.util.function.Function;\n"
                + "import java.util.function.IntSupplier;\n"
                + "public class MhCrackHelper {\n"
                + "    public static volatile int staticTarget = 0;\n"
                + "    public int instanceVal = 0;\n"
                + "    public static class Box { public int v; }\n"
                + "    public static MethodHandle findByteBufferDup(MethodHandles.Lookup lk) throws Throwable {\n"
                + "        return lk.findVirtual(ByteBuffer.class, \"duplicate\", MethodType.methodType(ByteBuffer.class));\n"
                + "    }\n"
                + "    public static MethodHandle findFieldSetInt(MethodHandles.Lookup lk) throws Throwable {\n"
                + "        return lk.findVirtual(Field.class, \"setInt\", MethodType.methodType(void.class, Object.class, int.class));\n"
                + "    }\n"
                + "    public static MethodHandle findMethodInvoke(MethodHandles.Lookup lk) throws Throwable {\n"
                + "        return lk.findVirtual(Method.class, \"invoke\", MethodType.methodType(Object.class, Object.class, Object[].class));\n"
                + "    }\n"
                + "    public static MethodHandleInfo reveal(MethodHandles.Lookup lk, MethodHandle mh) {\n"
                + "        return lk.revealDirect(mh);\n"
                + "    }\n"
                + "    @SuppressWarnings(\"unchecked\")\n"
                + "    public static Function<ByteBuffer, ByteBuffer> metafactoryDup(MethodHandles.Lookup lk, MethodHandle mh) throws Throwable {\n"
                + "        CallSite cs = LambdaMetafactory.metafactory(\n"
                + "                lk,\n"
                + "                \"apply\",\n"
                + "                MethodType.methodType(Function.class),\n"
                + "                MethodType.methodType(Object.class, Object.class),\n"
                + "                mh,\n"
                + "                MethodType.methodType(ByteBuffer.class, ByteBuffer.class));\n"
                + "        return (Function<ByteBuffer, ByteBuffer>) cs.getTarget().invokeExact();\n"
                + "    }\n"
                + "    @SuppressWarnings(\"unchecked\")\n"
                + "    public static Function<ByteBuffer, ByteBuffer> altMetafactoryDup(MethodHandles.Lookup lk, MethodHandle mh) throws Throwable {\n"
                + "        CallSite cs = LambdaMetafactory.altMetafactory(\n"
                + "                lk,\n"
                + "                \"apply\",\n"
                + "                MethodType.methodType(Function.class),\n"
                + "                MethodType.methodType(Object.class, Object.class),\n"
                + "                mh,\n"
                + "                MethodType.methodType(ByteBuffer.class, ByteBuffer.class),\n"
                + "                0);\n"
                + "        return (Function<ByteBuffer, ByteBuffer>) cs.getTarget().invokeExact();\n"
                + "    }\n"
                + "    public static MethodHandleInfo revealViaReflection(MethodHandles.Lookup lk, MethodHandle mh) throws Throwable {\n"
                + "        Method m = MethodHandles.Lookup.class.getMethod(\"revealDirect\", MethodHandle.class);\n"
                + "        return (MethodHandleInfo) m.invoke(lk, mh);\n"
                + "    }\n"
                + "    @SuppressWarnings(\"unchecked\")\n"
                + "    public static Function<ByteBuffer, ByteBuffer> metafactoryViaReflection(MethodHandles.Lookup lk, MethodHandle mh) throws Throwable {\n"
                + "        Method m = LambdaMetafactory.class.getMethod(\"metafactory\",\n"
                + "                MethodHandles.Lookup.class, String.class, MethodType.class,\n"
                + "                MethodType.class, MethodHandle.class, MethodType.class);\n"
                + "        CallSite cs = (CallSite) m.invoke(null, lk, \"apply\",\n"
                + "                MethodType.methodType(Function.class),\n"
                + "                MethodType.methodType(Object.class, Object.class),\n"
                + "                mh,\n"
                + "                MethodType.methodType(ByteBuffer.class, ByteBuffer.class));\n"
                + "        return (Function<ByteBuffer, ByteBuffer>) cs.getTarget().invokeExact();\n"
                + "    }\n"
                + "    public static ByteBuffer invokeDirectDup(MethodHandle mh, ByteBuffer src) throws Throwable {\n"
                + "        return (ByteBuffer) mh.invokeExact(src);\n"
                + "    }\n"
                + "    public static MethodHandle findBoundStringLen(MethodHandles.Lookup lk) throws Throwable {\n"
                + "        return lk.bind(\"abc\", \"length\", MethodType.methodType(int.class));\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Map.of("waveu/u05/MhCrackHelper.java", src));
        ClassLoader loader = loadTransformedClasses(
                classesDir,
                new String[]{"waveu/u05/MhCrackHelper", "waveu/u05/MhCrackHelper$Box"},
                "full", true, true);
        Class<?> helperCls = Class.forName("waveu.u05.MhCrackHelper", true, loader);
        MethodHandles.Lookup lk = MethodHandles.lookup();

        MethodHandle bbDup = (MethodHandle) helperCls.getMethod("findByteBufferDup", MethodHandles.Lookup.class).invoke(null, lk);
        MethodHandle fieldSetInt = (MethodHandle) helperCls.getMethod("findFieldSetInt", MethodHandles.Lookup.class).invoke(null, lk);
        MethodHandle methodInvoke = (MethodHandle) helperCls.getMethod("findMethodInvoke", MethodHandles.Lookup.class).invoke(null, lk);

        // 1) revealDirect succeeds on wrapped direct handles (ByteBuffer, Field.setInt, Method.invoke)
        MethodHandleInfo bbInfo = (MethodHandleInfo) helperCls.getMethod("reveal", MethodHandles.Lookup.class, MethodHandle.class)
                .invoke(null, lk, bbDup);
        assertEquals(ByteBuffer.class, bbInfo.getDeclaringClass());
        assertEquals("duplicate", bbInfo.getName());

        MethodHandleInfo fieldInfo = (MethodHandleInfo) helperCls.getMethod("reveal", MethodHandles.Lookup.class, MethodHandle.class)
                .invoke(null, lk, fieldSetInt);
        assertEquals(java.lang.reflect.Field.class, fieldInfo.getDeclaringClass());
        assertEquals("setInt", fieldInfo.getName());

        MethodHandleInfo invokeInfo = (MethodHandleInfo) helperCls.getMethod("reveal", MethodHandles.Lookup.class, MethodHandle.class)
                .invoke(null, lk, methodInvoke);
        assertEquals(Method.class, invokeInfo.getDeclaringClass());
        assertEquals("invoke", invokeInfo.getName());

        // Reflection Method.invoke(revealDirect) also succeeds
        MethodHandleInfo reflInfo = (MethodHandleInfo) helperCls.getMethod("revealViaReflection", MethodHandles.Lookup.class, MethodHandle.class)
                .invoke(null, lk, bbDup);
        assertEquals("duplicate", reflInfo.getName());

        // Non-direct bound handle still throws IllegalArgumentException from revealDirect
        MethodHandle boundHandle = (MethodHandle) helperCls.getMethod("findBoundStringLen", MethodHandles.Lookup.class).invoke(null, lk);
        java.lang.reflect.InvocationTargetException ite = assertThrows(
                java.lang.reflect.InvocationTargetException.class,
                () -> helperCls.getMethod("reveal", MethodHandles.Lookup.class, MethodHandle.class)
                        .invoke(null, lk, boundHandle));
        assertInstanceOf(IllegalArgumentException.class, ite.getCause());

        // 2) LambdaMetafactory.metafactory and altMetafactory (direct & via Method.invoke) succeed on wrapped ByteBuffer MH
        ByteBuffer orig = ByteBuffer.allocateDirect(16);
        @SuppressWarnings("unchecked")
        java.util.function.Function<ByteBuffer, ByteBuffer> fn1 =
                (java.util.function.Function<ByteBuffer, ByteBuffer>) helperCls
                        .getMethod("metafactoryDup", MethodHandles.Lookup.class, MethodHandle.class)
                        .invoke(null, lk, bbDup);
        assertNotNull(fn1.apply(orig));

        @SuppressWarnings("unchecked")
        java.util.function.Function<ByteBuffer, ByteBuffer> fn2 =
                (java.util.function.Function<ByteBuffer, ByteBuffer>) helperCls
                        .getMethod("altMetafactoryDup", MethodHandles.Lookup.class, MethodHandle.class)
                        .invoke(null, lk, bbDup);
        assertNotNull(fn2.apply(orig));

        @SuppressWarnings("unchecked")
        java.util.function.Function<ByteBuffer, ByteBuffer> fn3 =
                (java.util.function.Function<ByteBuffer, ByteBuffer>) helperCls
                        .getMethod("metafactoryViaReflection", MethodHandles.Lookup.class, MethodHandle.class)
                        .invoke(null, lk, bbDup);
        assertNotNull(fn3.apply(orig));

        // 3) Direct invocation of wrapped ByteBuffer MethodHandle STILL runs Rewind's alias registration
        RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("bb-alias-sess"), 1L);
        cfg.detectRaces = true;
        cfg.staleReads = false;
        RewindScheduler.SessionResult res = runSession(cfg, sched -> {
            ByteBuffer directOrig = ByteBuffer.allocateDirect(8);
            ByteBuffer directAlias = (ByteBuffer) helperCls
                    .getMethod("invokeDirectDup", MethodHandle.class, ByteBuffer.class)
                    .invoke(null, bbDup, directOrig);
            VarHandle intView = MethodHandles.byteBufferViewVarHandle(int[].class, ByteOrder.BIG_ENDIAN);
            Class<?> vhRt = Class.forName("dev.rewind.rt.RewindVarHandles");
            vhRt.getMethod("registerByteBufferViewHandle", Object.class, Class.class, ByteOrder.class)
                    .invoke(null, intView, int[].class, ByteOrder.BIG_ENDIAN);

            RewindThread t1 = spawn(() -> {
                try {
                    vhRt.getMethod("varHandleRecordWrite",
                            Object.class, Object.class, Object.class, Object.class, Object.class,
                            String.class, boolean.class, String.class, int.class)
                            .invoke(null, intView, directOrig, 0, 0, 77, "set", false, "U05.java", 1);
                } catch (Exception e) {
                    throw new RuntimeException(e);
                }
            });
            RewindHooks.threadJoin(t1, "U05.java", 2);
            // Unsynchronized plain read through alias after t1 wrote through directOrig (only t1->main join exists,
            // wait: spawn second thread WITHOUT join HB to verify alias resolved to same BufferRoot!).
            RewindThread t2 = spawn(() -> {
                try {
                    vhRt.getMethod("varHandleRecordWrite",
                            Object.class, Object.class, Object.class, Object.class, Object.class,
                            String.class, boolean.class, String.class, int.class)
                            .invoke(null, intView, directOrig, 0, 0, 88, "set", false, "U05.java", 3);
                } catch (Exception e) {
                    throw new RuntimeException(e);
                }
            });
            RewindThread t3 = spawn(() -> {
                try {
                    vhRt.getMethod("varHandleMaybeStaleInt",
                            Object.class, Object.class, Object.class, int.class,
                            String.class, boolean.class, String.class, int.class)
                            .invoke(null, intView, directAlias, 0, 88, "get", false, "U05.java", 4);
                } catch (Exception e) {
                    throw new RuntimeException(e);
                }
            });
            RewindHooks.threadJoin(t2, "U05.java", 5);
            RewindHooks.threadJoin(t3, "U05.java", 6);
        });
        assertEquals("pass", res.status);
        // Because directOrig and directAlias share BufferRoot via wrapped bbDup, varhandle race is detected!
        assertTrue(hasDataRaceOn(readEvents(dir.resolve("bb-alias-sess")), "view#0"),
                "Wrapped ByteBuffer MethodHandle invocation must still register alias for BufferRoot race tracking");
    }

    // -------------------------------------------------------------------------
    // 6. U-JVM-06: Stale-read simulation distinguishes primitive vs reference identity
    // -------------------------------------------------------------------------

    @Test
    void staleReadsCompareReferenceFieldsByIdentityNotBoxedValue(@TempDir Path dir) throws Throwable {
        Path refRunDir = dir.resolve("ref-stale");
        RewindScheduler.SessionConfig cfg = baseConfig(refRunDir, 1L);
        cfg.staleReads = true;
        RewindHooks.STALE_READS_ACTIVE = true;
        try {
            Integer boxedA = Integer.valueOf(10_000);
            Integer boxedB = Integer.valueOf(10_000);
            assertNotSame(boxedA, boxedB);
            assertEquals(boxedA, boxedB);

            Object holder = new Object();
            Integer[] refArray = new Integer[] { boxedA };

            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                AtomicBoolean written = new AtomicBoolean();
                RewindThread writer = spawn(() -> {
                    // Reference field: descriptor Ljava/lang/Integer;
                    sched.recordWeakWrite(
                            holder, "Box#num", "Ljava/lang/Integer;",
                            boxedA, boxedB, "set", false, "U06.java:1", true, true);
                    // Reference array element: empty descriptor with non-primitive component array
                    sched.recordWeakWrite(
                            refArray, "[0]", "",
                            boxedA, boxedB, "set", false, "U06.java:2", true, true);
                    written.set(true);
                });
                while (!written.get()) {
                    RewindHooks.threadYield("U06.java", 3);
                }
                boolean sawDistinctRefField = false;
                boolean sawDistinctRefArray = false;
                for (int i = 0; i < 64; i++) {
                    Object gotField = sched.maybeStaleWeakRead(
                            holder, "Box#num", "Ljava/lang/Integer;",
                            boxedB, "get", false, "U06.java:4", true, false, null, Object.class);
                    if (gotField == boxedA) {
                        sawDistinctRefField = true;
                    }
                    Object gotArr = sched.maybeStaleWeakRead(
                            refArray, "[0]", "",
                            boxedB, "get", false, "U06.java:5", true, false, null, Object.class);
                    if (gotArr == boxedA) {
                        sawDistinctRefArray = true;
                    }
                }
                assertTrue(sawDistinctRefField, "Reference field must inject boxedA even when boxedA.equals(boxedB)");
                assertTrue(sawDistinctRefArray, "Reference array must inject boxedA even when boxedA.equals(boxedB)");

                // Contrast: primitive int field with equal integer values must NOT emit stale_read
                Integer primA = Integer.valueOf(20_000);
                Integer primB = Integer.valueOf(20_000);
                sched.recordWeakWrite(holder, "Box#prim", "I", 0, primA, "set", false, "U06.java:6", true, true);
                sched.recordWeakWrite(holder, "Box#prim", "I", primA, primB, "set", false, "U06.java:7", true, true);
                RewindThread w2 = spawn(() -> sched.recordWeakWrite(
                        holder, "Box#prim", "I", primA, primB, "set", false, "U06.java:8", true, true));
                RewindHooks.threadJoin(w2, "U06.java", 9);
                RewindHooks.threadJoin(writer, "U06.java", 10);
            });
            assertEquals("pass", res.status);

            // Also verify primitive int field comparing equal uncached Integers does not inject stale
            Path primRunDir = dir.resolve("prim-stale");
            RewindScheduler.SessionConfig pCfg = baseConfig(primRunDir, 2L);
            pCfg.staleReads = true;
            Object primHolder = new Object();
            RewindScheduler.SessionResult pRes = runSession(pCfg, sched -> {
                AtomicBoolean wDone = new AtomicBoolean();
                Integer p1 = Integer.valueOf(30_000);
                Integer p2 = Integer.valueOf(30_000);
                RewindThread w = spawn(() -> {
                    sched.recordWeakWrite(primHolder, "Box#p", "I", p1, p2, "set", false, "U06.java:11", true, true);
                    wDone.set(true);
                });
                while (!wDone.get()) {
                    RewindHooks.threadYield("U06.java", 12);
                }
                for (int i = 0; i < 40; i++) {
                    Object v = sched.maybeStaleWeakRead(
                            primHolder, "Box#p", "I", p2, "get", false, "U06.java:13", true, false, null, int.class);
                    assertEquals(30_000, ((Integer) v).intValue());
                }
                RewindHooks.threadJoin(w, "U06.java", 14);
            });
            assertEquals("pass", pRes.status);
            for (CanonicalEvent ev : readEvents(primRunDir)) {
                assertNotEquals("chaos.stale_read", ev.op,
                        "Equal primitive values must not trigger stale-read injection");
            }
        } finally {
            RewindHooks.STALE_READS_ACTIVE = false;
        }
    }

    // -------------------------------------------------------------------------
    // 7. U-JVM-07: Ignored unmanaged threads fall back to native Thread.join(...)
    // -------------------------------------------------------------------------

    @Test
    void ignoredUnmanagedThreadFallsBackToNativeThreadJoin(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-u07");
        String src = ""
                + "package waveu.u07;\n"
                + "public class JoinCaller {\n"
                + "    public static void joinPlain(Thread t) throws InterruptedException { t.join(); }\n"
                + "    public static void joinMillis(Thread t, long ms) throws InterruptedException { t.join(ms); }\n"
                + "    public static void joinMillisNanos(Thread t, long ms, int ns) throws InterruptedException { t.join(ms, ns); }\n"
                + "}\n";
        compileSources(classesDir, Map.of("waveu/u07/JoinCaller.java", src));
        ClassLoader loader = loadTransformedClasses(
                classesDir, new String[]{"waveu/u07/JoinCaller"}, "sync", false, false);
        Class<?> joinerCls = Class.forName("waveu.u07.JoinCaller", true, loader);

        RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("sess-u07"), 1L);
        cfg.unmanagedPolicy = RewindScheduler.UnmanagedThreadPolicy.IGNORE;
        RewindScheduler.SessionResult res = runSession(cfg, sched -> {
            CountDownLatch gate = new CountDownLatch(1);
            AtomicBoolean targetFinished = new AtomicBoolean(false);
            // Raw OS Thread (not RewindThread) as target so it runs concurrently without scheduler turn wait,
            // AND another raw OS Thread (ignored by IGNORE policy) calling transformed Thread.join overloads.
            Thread slowTarget = new Thread(() -> {
                try {
                    gate.await();
                    Thread.sleep(60L);
                } catch (InterruptedException ignored) {
                }
                targetFinished.set(true);
            }, "u07-slow-target");
            slowTarget.start();

            AtomicBoolean sawTargetFinishedAfterJoin = new AtomicBoolean(false);
            AtomicBoolean timedJoinObservedAliveBeforeTimeout = new AtomicBoolean(false);
            AtomicBoolean durationJoinObservedAliveBeforeTimeout = new AtomicBoolean(false);
            AtomicReference<Throwable> joinErr = new AtomicReference<>();
            Thread ignoredJoiner = new Thread(() -> {
                try {
                    // Timed join(15ms) while gate hasn't opened yet: must actually wait ~15ms and observe target alive
                    long t0 = System.nanoTime();
                    joinerCls.getMethod("joinMillis", Thread.class, long.class).invoke(null, slowTarget, 15L);
                    long elapsedMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - t0);
                    timedJoinObservedAliveBeforeTimeout.set(!targetFinished.get() && elapsedMs >= 5L);

                    // JDK 19+ Thread.join(Duration) hook from ignored unmanaged thread must also wait natively
                    long t1 = System.nanoTime();
                    boolean joinedEarly = RewindDurationHooks.threadJoin(
                            slowTarget, Duration.ofMillis(15), "U07.java", 1);
                    long durElapsedMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - t1);
                    durationJoinObservedAliveBeforeTimeout.set(
                            !joinedEarly && !targetFinished.get() && durElapsedMs >= 5L);

                    // Release slowTarget, then test joinMillisNanos / joinDuration / joinPlain
                    gate.countDown();
                    joinerCls.getMethod("joinMillisNanos", Thread.class, long.class, int.class)
                            .invoke(null, slowTarget, 5_000L, 500);
                    boolean joined = RewindDurationHooks.threadJoin(
                            slowTarget, Duration.ofSeconds(5), "U07.java", 2);
                    joinerCls.getMethod("joinPlain", Thread.class).invoke(null, slowTarget);
                    sawTargetFinishedAfterJoin.set(joined && targetFinished.get() && !slowTarget.isAlive());
                } catch (Throwable t) {
                    joinErr.set(t);
                }
            }, "u07-ignored-joiner");
            ignoredJoiner.start();
            ignoredJoiner.join(10_000L);
            slowTarget.join(10_000L);

            assertNull(joinErr.get());
            assertTrue(timedJoinObservedAliveBeforeTimeout.get(),
                    "Timed Thread.join from ignored unmanaged thread must not return immediately");
            assertTrue(durationJoinObservedAliveBeforeTimeout.get(),
                    "Duration Thread.join hook from ignored unmanaged thread must not return immediately");
            assertTrue(sawTargetFinishedAfterJoin.get(),
                    "Thread.join from ignored unmanaged thread must wait for target completion");
        });
        assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : "");
    }

    // -------------------------------------------------------------------------
    // 8. U-JVM-08: Adopted thread exit leaves abandoned ReentrantLock locked
    // -------------------------------------------------------------------------

    @Test
    void adoptedThreadExitDoesNotReleaseAbandonedReentrantLock(@TempDir Path dir) throws Throwable {
        RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("sess-u08"), 1L);
        cfg.unmanagedPolicy = RewindScheduler.UnmanagedThreadPolicy.ADOPT;
        RewindReentrantLock lock = new RewindReentrantLock();
        AtomicBoolean tryLockAfterExit = new AtomicBoolean(true);
        AtomicBoolean isLockedAfterExit = new AtomicBoolean(false);
        AtomicBoolean heldByCallerAfterExit = new AtomicBoolean(true);
        AtomicBoolean unlockThrew = new AtomicBoolean(false);

        RewindScheduler.SessionResult res = runSession(cfg, sched -> {
            Thread adopter = new Thread(() -> {
                // Adopted at lock.lock(), exits without unlocking!
                lock.lock();
            }, "u08-adopted-abandoner");
            adopter.start();
            long adoptDeadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(5);
            while (!sched.isAdoptedThread(adopter) && System.nanoTime() < adoptDeadline) {
                Thread.yield();
            }
            assertTrue(sched.isAdoptedThread(adopter), "adopter thread must be adopted before join");
            RewindHooks.threadJoin(adopter, "U08.java", 1);

            isLockedAfterExit.set(lock.isLocked());
            heldByCallerAfterExit.set(lock.isHeldByCurrentThread());
            tryLockAfterExit.set(lock.tryLock());
            try {
                lock.unlock();
            } catch (IllegalMonitorStateException expected) {
                unlockThrew.set(true);
            }
        });
        assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : "");
        assertTrue(res.adoptedThreadsCount >= 1);
        assertTrue(isLockedAfterExit.get(), "Abandoned ReentrantLock must remain locked after owner exits");
        assertFalse(heldByCallerAfterExit.get(), "Other thread must not hold abandoned ReentrantLock");
        assertFalse(tryLockAfterExit.get(), "tryLock() on abandoned ReentrantLock must fail");
        assertTrue(unlockThrew.get(), "unlock() by non-owner on abandoned ReentrantLock must throw IMSE");

        // Also verify blocking lock() on an abandoned ReentrantLock deadlocks just like JDK!
        RewindScheduler.SessionConfig dlCfg = baseConfig(dir.resolve("sess-u08-dl"), 2L);
        dlCfg.unmanagedPolicy = RewindScheduler.UnmanagedThreadPolicy.ADOPT;
        RewindReentrantLock dlLock = new RewindReentrantLock();
        RewindScheduler.SessionResult dlRes = runSession(dlCfg, sched -> {
            Thread abandoner = new Thread(dlLock::lock, "u08-dl-abandoner");
            abandoner.start();
            long dlDeadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(5);
            while (!sched.isAdoptedThread(abandoner) && System.nanoTime() < dlDeadline) {
                Thread.yield();
            }
            assertTrue(sched.isAdoptedThread(abandoner), "dl-abandoner thread must be adopted before join");
            RewindHooks.threadJoin(abandoner, "U08.java", 2);
            dlLock.lock();
        });
        assertEquals("deadlock", dlRes.status, "Acquiring abandoned ReentrantLock must block/deadlock");
    }

    // -------------------------------------------------------------------------
    // 9. U-JVM-09: Read-only destination buffers throw IllegalArgumentException immediately
    // -------------------------------------------------------------------------

    @Test
    void socketChannelReadOnReadOnlyBufferThrowsImmediatelyWithoutParking(@TempDir Path dir) throws Throwable {
        try (ServerSocketChannel ssc = RewindHooks.serverSocketChannelBind(
                ServerSocketChannel.open(), new InetSocketAddress(InetAddress.getLoopbackAddress(), 0), "U09.java", 1);
             SocketChannel client = SocketChannel.open()) {
            InetSocketAddress addr = (InetSocketAddress) ssc.getLocalAddress();
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("sess-u09"), 1L);
            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                AtomicReference<SocketChannel> serverRef = new AtomicReference<>();
                RewindThread acceptor = spawn(() -> serverRef.set(
                        RewindHooks.serverSocketChannelAccept(ssc, "U09.java", 2)));
                RewindHooks.socketChannelConnect(client, addr, "U09.java", 3);
                RewindHooks.threadJoin(acceptor, "U09.java", 4);

                // Single read-only ByteBuffer (with 0 pending bytes, writer still open!) -> must throw IAE, not park!
                ByteBuffer ro = ByteBuffer.allocate(16).asReadOnlyBuffer();
                assertThrows(IllegalArgumentException.class,
                        () -> RewindHooks.socketChannelRead(client, ro, "U09.java", 5));

                // Scattering read with a writable first buffer and read-only second buffer -> must throw IAE!
                ByteBuffer writable = ByteBuffer.allocate(8);
                ByteBuffer[] mixed = new ByteBuffer[] { writable, ByteBuffer.allocate(8).asReadOnlyBuffer() };
                assertThrows(IllegalArgumentException.class,
                        () -> RewindHooks.socketChannelRead(client, mixed, "U09.java", 6));

                // Scattering read with empty first buffer and read-only second buffer -> must throw IAE!
                ByteBuffer[] emptyThenRo = new ByteBuffer[] {
                        ByteBuffer.allocate(0), ByteBuffer.allocate(8).asReadOnlyBuffer()
                };
                assertThrows(IllegalArgumentException.class,
                        () -> RewindHooks.socketChannelRead(client, emptyThenRo, 0, 2, "U09.java", 7));

                RewindHooks.channelClose(client);
                if (serverRef.get() != null) {
                    RewindHooks.channelClose(serverRef.get());
                }
            });
            assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : "");
        }
    }

    // -------------------------------------------------------------------------
    // 10. U-JVM-10: Semaphore::hasQueuedThreads & Semaphore::getQueueLength method references
    // -------------------------------------------------------------------------

    @Test
    void semaphoreMethodReferencesObserveVirtualWaiterQueue(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-u10");
        String src = ""
                + "package waveu.u10;\n"
                + "import java.util.concurrent.Semaphore;\n"
                + "import java.util.function.BooleanSupplier;\n"
                + "import java.util.function.IntSupplier;\n"
                + "import java.util.function.Predicate;\n"
                + "import java.util.function.ToIntFunction;\n"
                + "public class SemMethodRefs {\n"
                + "    public static Semaphore create(int p) { return new Semaphore(p); }\n"
                + "    public static boolean boundHasQueued(Semaphore s) {\n"
                + "        BooleanSupplier fn = s::hasQueuedThreads;\n"
                + "        return fn.getAsBoolean();\n"
                + "    }\n"
                + "    public static boolean unboundHasQueued(Semaphore s) {\n"
                + "        Predicate<Semaphore> fn = Semaphore::hasQueuedThreads;\n"
                + "        return fn.test(s);\n"
                + "    }\n"
                + "    public static int boundQueueLength(Semaphore s) {\n"
                + "        IntSupplier fn = s::getQueueLength;\n"
                + "        return fn.getAsInt();\n"
                + "    }\n"
                + "    public static int unboundQueueLength(Semaphore s) {\n"
                + "        ToIntFunction<Semaphore> fn = Semaphore::getQueueLength;\n"
                + "        return fn.applyAsInt(s);\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Map.of("waveu/u10/SemMethodRefs.java", src));
        ClassLoader loader = loadTransformedClasses(
                classesDir, new String[]{"waveu/u10/SemMethodRefs"}, "sync", false, false);
        Class<?> cls = Class.forName("waveu.u10.SemMethodRefs", true, loader);

        RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("sess-u10"), 1L);
        RewindScheduler.SessionResult res = runSession(cfg, sched -> {
            java.util.concurrent.Semaphore sem = (java.util.concurrent.Semaphore)
                    cls.getMethod("create", int.class).invoke(null, 0);
            assertInstanceOf(RewindSemaphore.class, sem);

            RewindThread w1 = spawn(sem::acquire);
            RewindThread w2 = spawn(sem::acquire);
            // Yield until both virtual waiters are parked in RewindSemaphore's waiter queue
            for (int i = 0; i < 20; i++) {
                if ((Integer) cls.getMethod("boundQueueLength", java.util.concurrent.Semaphore.class).invoke(null, sem) == 2) {
                    break;
                }
                RewindHooks.threadYield("U10.java", 1);
            }
            assertTrue((Boolean) cls.getMethod("boundHasQueued", java.util.concurrent.Semaphore.class).invoke(null, sem));
            assertTrue((Boolean) cls.getMethod("unboundHasQueued", java.util.concurrent.Semaphore.class).invoke(null, sem));
            assertEquals(2, (Integer) cls.getMethod("boundQueueLength", java.util.concurrent.Semaphore.class).invoke(null, sem));
            assertEquals(2, (Integer) cls.getMethod("unboundQueueLength", java.util.concurrent.Semaphore.class).invoke(null, sem));

            sem.release(2);
            RewindHooks.threadJoin(w1, "U10.java", 2);
            RewindHooks.threadJoin(w2, "U10.java", 3);

            assertFalse((Boolean) cls.getMethod("boundHasQueued", java.util.concurrent.Semaphore.class).invoke(null, sem));
            assertFalse((Boolean) cls.getMethod("unboundHasQueued", java.util.concurrent.Semaphore.class).invoke(null, sem));
            assertEquals(0, (Integer) cls.getMethod("boundQueueLength", java.util.concurrent.Semaphore.class).invoke(null, sem));
            assertEquals(0, (Integer) cls.getMethod("unboundQueueLength", java.util.concurrent.Semaphore.class).invoke(null, sem));
        });
        assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : "");
    }

    // -------------------------------------------------------------------------
    // 11. U-JVM-11: Semaphore release overflow throws Error before mutating state
    // -------------------------------------------------------------------------

    @Test
    void semaphoreReleaseOverflowThrowsErrorWithoutCorruptingState(@TempDir Path dir) throws Throwable {
        RewindSemaphore sem = new RewindSemaphore(Integer.MAX_VALUE - 2);
        Error err = assertThrows(Error.class, () -> sem.release(5));
        assertEquals("Maximum permit count exceeded", err.getMessage());
        assertEquals(Integer.MAX_VALUE - 2, sem.availablePermits());

        sem.release(2);
        assertEquals(Integer.MAX_VALUE, sem.availablePermits());
        Error err2 = assertThrows(Error.class, sem::release);
        assertEquals("Maximum permit count exceeded", err2.getMessage());
        assertEquals(Integer.MAX_VALUE, sem.availablePermits());

        // Negative initial permits adding up to <= MAX_VALUE must still succeed
        RewindSemaphore negSem = new RewindSemaphore(-2);
        negSem.release(5);
        assertEquals(3, negSem.availablePermits());
        negSem.release(Integer.MAX_VALUE - 3);
        assertEquals(Integer.MAX_VALUE, negSem.availablePermits());
        assertThrows(Error.class, () -> negSem.release(1));
        assertEquals(Integer.MAX_VALUE, negSem.availablePermits());

        // Overflowing release inside a session must NOT publish HB to subsequent acquirer
        Path classesDir = dir.resolve("classes-u11");
        String src = ""
                + "package waveu.u11;\n"
                + "public class Box {\n"
                + "    public int payload;\n"
                + "    public void writePayload(int v) { payload = v; }\n"
                + "    public int readPayload() { return payload; }\n"
                + "}\n";
        compileSources(classesDir, Map.of("waveu/u11/Box.java", src));
        ClassLoader loader = loadTransformedClasses(
                classesDir, new String[]{"waveu/u11/Box"}, "full", false, false);
        Class<?> boxCls = Class.forName("waveu.u11.Box", true, loader);

        Path sDir = dir.resolve("sess-u11");
        RewindScheduler.SessionConfig cfg = baseConfig(sDir, 1L);
        cfg.detectRaces = true;
        RewindScheduler.SessionResult res = runSession(cfg, sched -> {
            RewindSemaphore maxSem = new RewindSemaphore(Integer.MAX_VALUE);
            Object box = boxCls.getConstructor().newInstance();
            AtomicBoolean writerDone = new AtomicBoolean();
            RewindThread reader = spawn(() -> {
                while (!writerDone.get()) {
                    RewindHooks.threadYield("U11.java", 1);
                }
                maxSem.acquire();
                boxCls.getMethod("readPayload").invoke(box);
            });
            RewindThread writer = spawn(() -> {
                boxCls.getMethod("writePayload", int.class).invoke(box, 99);
                assertThrows(Error.class, () -> maxSem.release(1));
                assertEquals(Integer.MAX_VALUE, maxSem.availablePermits());
                writerDone.set(true);
            });
            RewindHooks.threadJoin(writer, "U11.java", 2);
            RewindHooks.threadJoin(reader, "U11.java", 3);
        });
        assertEquals("pass", res.status);
        assertTrue(hasDataRaceOn(readEvents(sDir), "Box#payload"),
                "Overflowing Semaphore.release must not publish HB edge");
    }
}
