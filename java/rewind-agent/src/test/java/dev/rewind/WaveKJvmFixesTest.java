package dev.rewind;

import dev.rewind.agent.BytecodeCache;
import dev.rewind.agent.ClassSummaryIndex;
import dev.rewind.agent.RewindAgent;
import dev.rewind.agent.RewindClassTransformer;
import dev.rewind.agent.RewindRunner;
import dev.rewind.rt.EventLog;
import dev.rewind.rt.EventLog.CanonicalEvent;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindScheduler;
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
import java.io.BufferedReader;
import java.io.BufferedWriter;
import java.io.ByteArrayInputStream;
import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.IOException;
import java.io.InputStream;
import java.io.InputStreamReader;
import java.io.OutputStreamWriter;
import java.lang.invoke.MethodHandles;
import java.lang.invoke.VarHandle;
import java.lang.reflect.Field;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.net.URI;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Collections;
import java.util.HashMap;
import java.util.HashSet;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;
import java.util.jar.Attributes;
import java.util.jar.JarEntry;
import java.util.jar.JarOutputStream;
import java.util.jar.Manifest;
import java.util.stream.Stream;

import static org.junit.jupiter.api.Assertions.*;

@Timeout(60)
public class WaveKJvmFixesTest {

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

    @BeforeEach
    void savePropsAndReset() {
        for (String p : PROPS) {
            savedProps.put(p, System.getProperty(p));
            System.clearProperty(p);
        }
        Thread.interrupted();
        resetState();
    }

    @AfterEach
    void restorePropsAndReset() {
        Thread.interrupted();
        for (String p : PROPS) {
            restoreProp(p, savedProps.get(p));
        }
        resetState();
    }

    private static void resetState() {
        RewindStaticUndoLog.resetForTest();
        RewindHooks.resetInvalidatedFieldsForTest();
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

    private static RewindScheduler.SessionConfig baseConfig(Path runDir, long seed) {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = seed;
        cfg.maxSteps = 100_000L;
        return cfg;
    }

    private static RewindScheduler.SessionResult runSessionReturningResult(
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

    // -------------------------------------------------------------------------
    // 1. K-JVM-01: CompletableFuture multi-waiter ordering is deterministic
    // -------------------------------------------------------------------------

    @Test
    void completableFutureMultiWaiterWakeupSeed0IsDeterministicAcross10Runs(@TempDir Path dir)
            throws Throwable {
        String expectedWinner = null;
        String expectedEventHash = null;
        List<String> expectedOrder = null;

        for (int run = 0; run < 10; run++) {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("cf-multi-run-" + run), 0L);
            cfg.strategy = RewindScheduler.Strategy.WAKEUP;

            CompletableFuture<String> cf = new CompletableFuture<>();
            AtomicInteger enteredWait = new AtomicInteger(0);
            AtomicReference<String> winner = new AtomicReference<>();
            List<String> order = Collections.synchronizedList(new ArrayList<>());

            RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                RewindThread[] waiters = new RewindThread[3];
                for (int i = 0; i < waiters.length; i++) {
                    final String label = "W" + (i + 1);
                    waiters[i] = new RewindThread(() -> {
                        enteredWait.incrementAndGet();
                        try {
                            String v = RewindHooks.cfGet(cf, "MultiWaiter.java", 10);
                            assertEquals("go", v);
                        } catch (Throwable t) {
                            throw new RuntimeException(t);
                        }
                        winner.compareAndSet(null, label);
                        order.add(label);
                        RewindHooks.onStep("MultiWaiter", "MultiWaiter.java", 20, "line");
                    }, "cf-waiter-" + (i + 1));
                }
                for (RewindThread w : waiters) {
                    w.start();
                }
                while (enteredWait.get() < waiters.length) {
                    RewindHooks.threadYield("MultiWaiter.java", 30);
                }
                for (int i = 0; i < 6; i++) {
                    RewindHooks.threadYield("MultiWaiter.java", 31);
                }
                cf.complete("go");
                RewindHooks.onStep("MultiWaiter", "MultiWaiter.java", 32, "line");
                for (RewindThread w : waiters) {
                    RewindHooks.threadJoin(w, "MultiWaiter.java", 33);
                }
            });

            assertEquals("pass", res.status, "run " + run + " failed: " + res.failure);
            assertNotNull(winner.get());
            assertNotEquals("", res.eventHash);
            assertEquals(3, order.size());

            if (run == 0) {
                expectedWinner = winner.get();
                expectedEventHash = res.eventHash;
                expectedOrder = new ArrayList<>(order);
            } else {
                assertEquals(expectedWinner, winner.get(),
                        "Winner diverged on run " + run + ": expected " + expectedWinner + " vs " + winner.get());
                assertEquals(expectedOrder, order,
                        "Wakeup completion order diverged on run " + run);
                assertEquals(expectedEventHash, res.eventHash,
                        "Event hash diverged on run " + run);
            }
        }

        // Also verify multi-seed exploration under WAKEUP explores different wakeup winners.
        Set<String> observedWinners = new HashSet<>();
        for (long seed = 0L; seed < 20L; seed++) {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("cf-multi-seed-" + seed), seed);
            cfg.strategy = RewindScheduler.Strategy.WAKEUP;
            CompletableFuture<String> cf = new CompletableFuture<>();
            AtomicInteger enteredWait = new AtomicInteger(0);
            AtomicReference<String> winner = new AtomicReference<>();

            RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                RewindThread[] waiters = new RewindThread[3];
                for (int i = 0; i < waiters.length; i++) {
                    final String label = "W" + (i + 1);
                    waiters[i] = new RewindThread(() -> {
                        enteredWait.incrementAndGet();
                        try {
                            RewindHooks.cfGet(cf, "MultiWaiterSeed.java", 10);
                        } catch (Throwable t) {
                            throw new RuntimeException(t);
                        }
                        winner.compareAndSet(null, label);
                    }, "cf-seed-waiter-" + (i + 1));
                }
                for (RewindThread w : waiters) {
                    w.start();
                }
                while (enteredWait.get() < waiters.length) {
                    RewindHooks.threadYield("MultiWaiterSeed.java", 30);
                }
                for (int i = 0; i < 6; i++) {
                    RewindHooks.threadYield("MultiWaiterSeed.java", 31);
                }
                cf.complete("go");
                for (RewindThread w : waiters) {
                    RewindHooks.threadJoin(w, "MultiWaiterSeed.java", 33);
                }
            });
            assertEquals("pass", res.status);
            observedWinners.add(winner.get());
        }
        assertTrue(observedWinners.size() >= 2,
                "Expected WAKEUP strategy across seeds 0..19 to explore multiple CF waiter winners, got "
                        + observedWinners);
    }

    // -------------------------------------------------------------------------
    // 2. K-JVM-02: Indirect static writes (Reflection & VarHandle) warm rollback
    // -------------------------------------------------------------------------

    @Test
    void indirectStaticWritesReflectionAndVarHandleRollBackAcross4WarmEpochs(@TempDir Path dir)
            throws Throwable {
        Path classesDir = dir.resolve("classes-kjvm02");
        String reflSrc = ""
                + "package wavek;\n"
                + "import java.lang.reflect.Field;\n"
                + "public class ReflectiveStaticTarget {\n"
                + "    public static int x = 0;\n"
                + "    public static void main(String[] args) throws Exception {\n"
                + "        if (x != 0) {\n"
                + "            throw new AssertionError(\"Expected x == 0 at epoch start, got \" + x);\n"
                + "        }\n"
                + "        Field f = ReflectiveStaticTarget.class.getDeclaredField(\"x\");\n"
                + "        f.setInt(null, 42);\n"
                + "        if (x != 42) {\n"
                + "            throw new AssertionError(\"Expected x == 42 after Field.setInt, got \" + x);\n"
                + "        }\n"
                + "    }\n"
                + "}\n";

        String vhSrc = ""
                + "package wavek;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.VarHandle;\n"
                + "public class VarHandleStaticTarget {\n"
                + "    public static int x = 0;\n"
                + "    public static void main(String[] args) throws Exception {\n"
                + "        if (x != 0) {\n"
                + "            throw new AssertionError(\"Expected x == 0 at epoch start, got \" + x);\n"
                + "        }\n"
                + "        VarHandle vh = MethodHandles.lookup().findStaticVarHandle(\n"
                + "                VarHandleStaticTarget.class, \"x\", int.class);\n"
                + "        vh.set(42);\n"
                + "        if (x != 42) {\n"
                + "            throw new AssertionError(\"Expected x == 42 after VarHandle.set, got \" + x);\n"
                + "        }\n"
                + "    }\n"
                + "}\n";

        String vhRmwSrc = ""
                + "package wavek;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.VarHandle;\n"
                + "public class VarHandleVoidRmwTarget {\n"
                + "    public static int x = 0;\n"
                + "    public static void main(String[] args) throws Exception {\n"
                + "        if (x != 0) {\n"
                + "            throw new AssertionError(\"Expected x == 0 at epoch start, got \" + x);\n"
                + "        }\n"
                + "        VarHandle vh = MethodHandles.lookup().findStaticVarHandle(\n"
                + "                VarHandleVoidRmwTarget.class, \"x\", int.class);\n"
                + "        // Ignored return value exercises the (!instrument && !weak && !read) bytecode path\n"
                + "        vh.getAndAdd(42);\n"
                + "        if (x != 42) {\n"
                + "            throw new AssertionError(\"Expected x == 42 after VarHandle.getAndAdd, got \" + x);\n"
                + "        }\n"
                + "    }\n"
                + "}\n";

        Map<String, String> sources = new HashMap<>();
        sources.put("wavek/ReflectiveStaticTarget.java", reflSrc);
        sources.put("wavek/VarHandleStaticTarget.java", vhSrc);
        sources.put("wavek/VarHandleVoidRmwTarget.java", vhRmwSrc);
        compileSources(classesDir, sources);

        Process proc = startWarmServer(dir, classesDir, true, dir.resolve("kjvm02-stderr.log"), 5_000L);
        try (BufferedWriter stdin = new BufferedWriter(new OutputStreamWriter(proc.getOutputStream(), StandardCharsets.UTF_8));
             BufferedReader stdout = new BufferedReader(new InputStreamReader(proc.getInputStream(), StandardCharsets.UTF_8))) {
            stdin.write("{\"op\":\"ping\",\"requestId\":\"kjvm02-ping\"}\n");
            stdin.flush();
            assertNotNull(stdout.readLine());

            String[] targets = {
                    "wavek.ReflectiveStaticTarget",
                    "wavek.VarHandleStaticTarget",
                    "wavek.VarHandleVoidRmwTarget"
            };
            for (String target : targets) {
                for (int epoch = 1; epoch <= 4; epoch++) {
                    Path runDir = dir.resolve(target.replace('.', '_') + "-epoch-" + epoch);
                    Files.createDirectories(runDir);
                    String reqId = target + "-e" + epoch;
                    stdin.write(buildRunRequest(reqId, reqId, runDir, epoch, target, "main") + "\n");
                    stdin.flush();
                    String replyLine = stdout.readLine();
                    assertNotNull(replyLine, "Missing reply for " + reqId);
                    Map<String, Object> reply = RewindRunner.parseJsonObject(replyLine);
                    assertEquals(Boolean.TRUE, reply.get("ok"),
                            target + " epoch " + epoch + " not ok: " + reply);
                    @SuppressWarnings("unchecked")
                    Map<String, Object> result = (Map<String, Object>) reply.get("result");
                    assertNotNull(result, target + " epoch " + epoch + " missing result: " + reply);
                    assertEquals("pass", result.get("status"),
                            target + " epoch " + epoch + " failed: " + reply);
                    assertEquals(Boolean.TRUE, reply.get("reusable"),
                            target + " epoch " + epoch + " should stay warm/reusable: " + reply);
                }
            }

            stdin.write("{\"op\":\"shutdown\"}\n");
            stdin.flush();
            stdout.readLine();
        }
        assertTrue(proc.waitFor(15, TimeUnit.SECONDS));
        assertEquals(0, proc.exitValue());
    }

    @Test
    void indirectStaticWritesHandlePrivateFieldExceptionsForeignClinitAndMutableTypes(@TempDir Path dir)
            throws Throwable {
        Path classesDir = dir.resolve("classes-kjvm02-edge");
        String src = ""
                + "package wavek;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.VarHandle;\n"
                + "import java.lang.reflect.Field;\n"
                + "public class IndirectEdgeTarget {\n"
                + "    public static class Base {\n"
                + "        public static int inherited = 0;\n"
                + "    }\n"
                + "    public static class Child extends Base {\n"
                + "    }\n"
                + "    public static class PrivateHolder {\n"
                + "        private static int secret = 7;\n"
                + "        public static int getSecret() { return secret; }\n"
                + "    }\n"
                + "    public static class MutableHolder {\n"
                + "        public static int[] arr = new int[] { 1 };\n"
                + "    }\n"
                + "    public static class ClinitForeignWriter {\n"
                + "        static {\n"
                + "            try {\n"
                + "                MethodHandles.lookup().findStaticVarHandle(Base.class, \"inherited\", int.class)\n"
                + "                        .set(99);\n"
                + "            } catch (Exception e) {\n"
                + "                throw new RuntimeException(e);\n"
                + "            }\n"
                + "        }\n"
                + "        public static void touch() {}\n"
                + "    }\n"
                + "    public static void writeInheritedViaReflection() throws Exception {\n"
                + "        Field f = Child.class.getField(\"inherited\");\n"
                + "        // Non-null receiver passed to static Field.setInt must still roll back Base.inherited.\n"
                + "        f.setInt(new Object(), 42);\n"
                + "    }\n"
                + "    public static void writeInheritedViaVarHandle() throws Exception {\n"
                + "        VarHandle vh = MethodHandles.lookup()\n"
                + "                .findStaticVarHandle(Child.class, \"inherited\", int.class)\n"
                + "                .withInvokeExactBehavior();\n"
                + "        vh.set(42);\n"
                + "    }\n"
                + "    public static void writeInheritedViaCas() throws Exception {\n"
                + "        VarHandle vh = MethodHandles.lookup().findStaticVarHandle(Child.class, \"inherited\", int.class);\n"
                + "        if (!vh.compareAndSet(0, 42)) {\n"
                + "            throw new AssertionError(\"CAS failed\");\n"
                + "        }\n"
                + "    }\n"
                + "    public static void writeMutableArrayViaReflection() throws Exception {\n"
                + "        Field f = MutableHolder.class.getDeclaredField(\"arr\");\n"
                + "        f.set(null, new int[] { 2 });\n"
                + "    }\n"
                + "    public static int readInherited() { return Base.inherited; }\n"
                + "    public static int readPrivateSecret() { return PrivateHolder.getSecret(); }\n"
                + "}\n";
        String extWriterSrc = ""
                + "package wavek;\n"
                + "import java.lang.reflect.Field;\n"
                + "public class ExternalPrivateWriter {\n"
                + "    public static void writePrivateWithoutSetAccessible() throws Exception {\n"
                + "        Field f = IndirectEdgeTarget.PrivateHolder.class.getDeclaredField(\"secret\");\n"
                + "        f.setInt(null, 55);\n"
                + "    }\n"
                + "}\n";
        Map<String, String> edgeSources = new HashMap<>();
        edgeSources.put("wavek/IndirectEdgeTarget.java", src);
        edgeSources.put("wavek/ExternalPrivateWriter.java", extWriterSrc);
        compileSources(classesDir, edgeSources);

        // Transform with staticUndoLog=true AND staleReads=false to prove independence from stale-read/race settings
        String[] internalNames = {
                "wavek/IndirectEdgeTarget",
                "wavek/IndirectEdgeTarget$Base",
                "wavek/IndirectEdgeTarget$Child",
                "wavek/IndirectEdgeTarget$PrivateHolder",
                "wavek/IndirectEdgeTarget$ClinitForeignWriter",
                "wavek/ExternalPrivateWriter"
        };
        Map<String, byte[]> rawMap = new HashMap<>();
        Map<String, byte[]> transMap = new HashMap<>();
        MapResourceClassLoader loader = new MapResourceClassLoader(
                WaveKJvmFixesTest.class.getClassLoader(), rawMap, transMap);
        for (String internal : internalNames) {
            byte[] raw = Files.readAllBytes(classesDir.resolve(internal + ".class"));
            rawMap.put(internal + ".class", raw);
        }
        for (String internal : internalNames) {
            transMap.put(internal, transformWithLoader(
                    loader, internal, rawMap.get(internal + ".class"), "full", true, false));
        }

        Class<?> targetCls = Class.forName("wavek.IndirectEdgeTarget", true, loader);

        // 1) 4 consecutive epochs: inherited Field.setInt(new Object(), 42) + VarHandle.set(42) + compareAndSet(0, 42)
        for (int epoch = 1; epoch <= 4; epoch++) {
            RewindStaticUndoLog.beginEpoch();
            assertEquals(0, targetCls.getMethod("readInherited").invoke(null));
            targetCls.getMethod("writeInheritedViaReflection").invoke(null);
            assertEquals(42, targetCls.getMethod("readInherited").invoke(null));
            assertTrue(RewindStaticUndoLog.rollbackEpoch(), "retire=" + RewindStaticUndoLog.getRetireReason());
            assertEquals(0, targetCls.getMethod("readInherited").invoke(null));

            RewindStaticUndoLog.beginEpoch();
            assertEquals(0, targetCls.getMethod("readInherited").invoke(null));
            targetCls.getMethod("writeInheritedViaVarHandle").invoke(null);
            assertEquals(42, targetCls.getMethod("readInherited").invoke(null));
            assertTrue(RewindStaticUndoLog.rollbackEpoch(), "retire=" + RewindStaticUndoLog.getRetireReason());
            assertEquals(0, targetCls.getMethod("readInherited").invoke(null));

            RewindStaticUndoLog.beginEpoch();
            targetCls.getMethod("writeInheritedViaCas").invoke(null);
            assertEquals(42, targetCls.getMethod("readInherited").invoke(null));
            assertTrue(RewindStaticUndoLog.rollbackEpoch(), "retire=" + RewindStaticUndoLog.getRetireReason());
            assertEquals(0, targetCls.getMethod("readInherited").invoke(null));
        }

        // 2) Hook on PrivateHolder.secret must NOT mutate the caller's Field accessible flag
        Class<?> extWriterCls = Class.forName("wavek.ExternalPrivateWriter", true, loader);
        RewindStaticUndoLog.beginEpoch();
        InvocationTargetException ite = assertThrows(InvocationTargetException.class,
                () -> extWriterCls.getMethod("writePrivateWithoutSetAccessible").invoke(null));
        assertInstanceOf(IllegalAccessException.class, ite.getCause());
        assertEquals(7, targetCls.getMethod("readPrivateSecret").invoke(null));
        assertTrue(RewindStaticUndoLog.rollbackEpoch(), "retire=" + RewindStaticUndoLog.getRetireReason());

        // 3) Foreign <clinit> VarHandle static write retires shared loader
        RewindStaticUndoLog.beginEpoch();
        Class<?> foreignWriter = Class.forName(
                "wavek.IndirectEdgeTarget$ClinitForeignWriter", true, loader);
        foreignWriter.getMethod("touch").invoke(null);
        assertEquals(99, targetCls.getMethod("readInherited").invoke(null));
        assertFalse(RewindStaticUndoLog.rollbackEpoch(),
                "Foreign <clinit> VarHandle write must require loader retirement");
        assertEquals(0, targetCls.getMethod("readInherited").invoke(null));

        // 4) Uninstrumented static VarHandle write triggers requireRetire before mutating
        RewindStaticUndoLog.resetForTest();
        Class<?> baseCls = Class.forName("wavek.IndirectEdgeTarget$Base", true, loader);
        VarHandle uninstrumentedVh = MethodHandles.lookup().findStaticVarHandle(baseCls, "inherited", int.class);
        RewindStaticUndoLog.beginEpoch();
        RewindHooks.onFieldAccess("wavek/Dummy", "noop", false, "T.java", 1); // no-op when scheduler inactive
        dev.rewind.rt.RewindVarHandles.onBeforeWrite(uninstrumentedVh);
        uninstrumentedVh.set(123);
        assertFalse(RewindStaticUndoLog.rollbackEpoch(),
                "Unknown 0-coord VarHandle write must mark shared loader for retirement");
        baseCls.getField("inherited").setInt(null, 0);

        // 5) Mutable reference static field written reflectively marks unsafe & retires loader
        RewindStaticUndoLog.resetForTest();
        String mutableInternal = "wavek/IndirectEdgeTarget$MutableHolder";
        rawMap.put(mutableInternal + ".class", Files.readAllBytes(classesDir.resolve(mutableInternal + ".class")));
        transMap.put(mutableInternal, transformWithLoader(
                loader, mutableInternal, rawMap.get(mutableInternal + ".class"), "full", true, false));
        RewindStaticUndoLog.beginEpoch();
        targetCls.getMethod("writeMutableArrayViaReflection").invoke(null);
        assertFalse(RewindStaticUndoLog.rollbackEpoch(),
                "Reflective write to mutable array static field must retire shared loader");
    }

    // -------------------------------------------------------------------------
    // 3. K-JVM-03: Timed CompletableFuture.get preserves overload dispatch
    // -------------------------------------------------------------------------

    private static final class UntimedOverrideCompletableFuture<T> extends CompletableFuture<T> {
        final AtomicInteger untimedGetCalls = new AtomicInteger(0);

        @Override
        public T get() throws InterruptedException, java.util.concurrent.ExecutionException {
            untimedGetCalls.incrementAndGet();
            throw new AssertionError("Untimed get() override must not be invoked by timed get(timeout, unit)");
        }
    }

    @Test
    void timedCompletableFutureGetAfterCooperativeWaitPreservesOverloadDispatch(@TempDir Path dir)
            throws Throwable {
        RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("cf-timed-override"), 301L);
        AtomicReference<String> observed = new AtomicReference<>();
        UntimedOverrideCompletableFuture<String> cf = new UntimedOverrideCompletableFuture<>();

        RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
            RewindThread completer = new RewindThread(() -> {
                for (int i = 0; i < 3; i++) {
                    RewindHooks.threadYield("TimedOverride.java", 10);
                }
                cf.complete("timed-value");
            }, "cf-completer");
            completer.start();

            String result = RewindHooks.cfGet(cf, 5L, TimeUnit.SECONDS, "TimedOverride.java", 20);
            observed.set(result);
            RewindHooks.threadJoin(completer, "TimedOverride.java", 21);
        });

        assertEquals("pass", res.status, "Session failed: " + res.failure);
        assertEquals("timed-value", observed.get());
        assertEquals(0, cf.untimedGetCalls.get(),
                "Timed cfGet must call completedGet(cf, timeout, unit), never untimed get()");

        // Also verify through transformed bytecode calling CompletableFuture.get(long, TimeUnit)
        Path classesDir = dir.resolve("classes-kjvm03");
        String src = ""
                + "package wavek;\n"
                + "import java.util.concurrent.CompletableFuture;\n"
                + "import java.util.concurrent.TimeUnit;\n"
                + "import java.util.concurrent.atomic.AtomicInteger;\n"
                + "public class TimedOverrideCaller {\n"
                + "    public static final class OnlyUntimedOverride<T> extends CompletableFuture<T> {\n"
                + "        public final AtomicInteger untimedCalls = new AtomicInteger(0);\n"
                + "        @Override public T get() {\n"
                + "            untimedCalls.incrementAndGet();\n"
                + "            throw new AssertionError(\"untimed get() called\");\n"
                + "        }\n"
                + "    }\n"
                + "    public static String runTimed() throws Exception {\n"
                + "        OnlyUntimedOverride<String> f = new OnlyUntimedOverride<>();\n"
                + "        Thread t = new Thread(() -> {\n"
                + "            Thread.yield();\n"
                + "            f.complete(\"bytecode-timed\");\n"
                + "        });\n"
                + "        t.start();\n"
                + "        String out = f.get(5L, TimeUnit.SECONDS);\n"
                + "        t.join();\n"
                + "        if (f.untimedCalls.get() != 0) {\n"
                + "            throw new AssertionError(\"untimed get() invoked \" + f.untimedCalls.get());\n"
                + "        }\n"
                + "        return out;\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Collections.singletonMap("wavek/TimedOverrideCaller.java", src));
        Map<String, byte[]> rawMap = new HashMap<>();
        Map<String, byte[]> transMap = new HashMap<>();
        MapResourceClassLoader loader = new MapResourceClassLoader(
                WaveKJvmFixesTest.class.getClassLoader(), rawMap, transMap);
        String callerInt = "wavek/TimedOverrideCaller";
        String subInt = "wavek/TimedOverrideCaller$OnlyUntimedOverride";
        rawMap.put(callerInt + ".class", Files.readAllBytes(classesDir.resolve(callerInt + ".class")));
        rawMap.put(subInt + ".class", Files.readAllBytes(classesDir.resolve(subInt + ".class")));
        transMap.put(callerInt, transformWithLoader(loader, callerInt, rawMap.get(callerInt + ".class"), "full", false, false));
        transMap.put(subInt, transformWithLoader(loader, subInt, rawMap.get(subInt + ".class"), "full", false, false));
        Class<?> callerCls = Class.forName("wavek.TimedOverrideCaller", true, loader);

        RewindScheduler.SessionConfig bcCfg = baseConfig(dir.resolve("cf-timed-override-bc"), 302L);
        AtomicReference<String> bcObserved = new AtomicReference<>();
        RewindScheduler.SessionResult bcRes = runSessionReturningResult(bcCfg, sched ->
                bcObserved.set((String) callerCls.getMethod("runTimed").invoke(null)));
        assertEquals("pass", bcRes.status, "Bytecode session failed: " + bcRes.failure);
        assertEquals("bytecode-timed", bcObserved.get());
    }

    // -------------------------------------------------------------------------
    // 4. K-JVM-04: Inherited VarHandle fields resolve canonical declaring owner
    // -------------------------------------------------------------------------

    @Test
    void inheritedVarHandleFieldsMatchDirectVolatileAccessOwnerAndRespectDescriptors(@TempDir Path dir)
            throws Throwable {
        Path classesDir = dir.resolve("classes-kjvm04");
        String src = ""
                + "package wavek;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.VarHandle;\n"
                + "public class InheritedVarHandleTarget {\n"
                + "    public static class Base {\n"
                + "        public static volatile int sx = 0;\n"
                + "        public volatile int ix = 0;\n"
                + "        public static volatile int dup = 0;\n"
                + "    }\n"
                + "    public static class Child extends Base {\n"
                + "        // Same name, DIFFERENT descriptor: must not shadow Base.dup:I!\n"
                + "        public static volatile String dup = \"init\";\n"
                + "    }\n"
                + "    public static int staticPayload = 0;\n"
                + "    public static int instPayload = 0;\n"
                + "    public static int dupPayload = 0;\n"
                + "    public static boolean publishAndConsumeStatic() throws Throwable {\n"
                + "        staticPayload = 0;\n"
                + "        Base.sx = 0;\n"
                + "        VarHandle childStaticVh = MethodHandles.lookup()\n"
                + "                .findStaticVarHandle(Child.class, \"sx\", int.class);\n"
                + "        boolean[] sawFlag = new boolean[1];\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            staticPayload = 42;\n"
                + "            childStaticVh.setVolatile(1);\n"
                + "        }, \"vh-static-pub\");\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            if (Base.sx == 1) {\n"
                + "                sawFlag[0] = (staticPayload == 42);\n"
                + "            }\n"
                + "        }, \"vh-static-sub\");\n"
                + "        t1.start();\n"
                + "        t2.start();\n"
                + "        t1.join();\n"
                + "        t2.join();\n"
                + "        return sawFlag[0];\n"
                + "    }\n"
                + "    public static boolean publishAndConsumeInstance() throws Throwable {\n"
                + "        instPayload = 0;\n"
                + "        Child obj = new Child();\n"
                + "        VarHandle childInstVh = MethodHandles.lookup()\n"
                + "                .findVarHandle(Child.class, \"ix\", int.class);\n"
                + "        boolean[] sawFlag = new boolean[1];\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            instPayload = 77;\n"
                + "            childInstVh.setVolatile(obj, 1);\n"
                + "        }, \"vh-inst-pub\");\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            if (obj.ix == 1) {\n"
                + "                sawFlag[0] = (instPayload == 77);\n"
                + "            }\n"
                + "        }, \"vh-inst-sub\");\n"
                + "        t1.start();\n"
                + "        t2.start();\n"
                + "        t1.join();\n"
                + "        t2.join();\n"
                + "        return sawFlag[0];\n"
                + "    }\n"
                + "    public static boolean publishAndConsumeDescriptorInheritedStatic() throws Throwable {\n"
                + "        dupPayload = 0;\n"
                + "        Base.dup = 0;\n"
                + "        Child.dup = \"init\";\n"
                + "        VarHandle childDupIntVh = MethodHandles.lookup()\n"
                + "                .findStaticVarHandle(Child.class, \"dup\", int.class);\n"
                + "        boolean[] sawFlag = new boolean[1];\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            dupPayload = 99;\n"
                + "            childDupIntVh.setVolatile(1);\n"
                + "        }, \"vh-dup-pub\");\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            if (Base.dup == 1) {\n"
                + "                sawFlag[0] = (dupPayload == 99);\n"
                + "            }\n"
                + "        }, \"vh-dup-sub\");\n"
                + "        t1.start();\n"
                + "        t2.start();\n"
                + "        t1.join();\n"
                + "        t2.join();\n"
                + "        return sawFlag[0];\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Collections.singletonMap("wavek/InheritedVarHandleTarget.java", src));

        String[] internalNames = {
                "wavek/InheritedVarHandleTarget",
                "wavek/InheritedVarHandleTarget$Base",
                "wavek/InheritedVarHandleTarget$Child"
        };
        Map<String, byte[]> rawMap = new HashMap<>();
        Map<String, byte[]> transMap = new HashMap<>();
        MapResourceClassLoader loader = new MapResourceClassLoader(
                WaveKJvmFixesTest.class.getClassLoader(), rawMap, transMap);
        for (String internal : internalNames) {
            rawMap.put(internal + ".class", Files.readAllBytes(classesDir.resolve(internal + ".class")));
        }
        // Transform with staleReads=false to test HB edge alignment under detectRaces alone
        for (String internal : internalNames) {
            transMap.put(internal, transformWithLoader(
                    loader, internal, rawMap.get(internal + ".class"), "full", false, false));
        }

        Class<?> targetCls = Class.forName("wavek.InheritedVarHandleTarget", true, loader);

        int staticObserved = 0;
        int instObserved = 0;
        int dupObserved = 0;
        for (long seed = 1L; seed <= 12L; seed++) {
            RewindScheduler.SessionConfig staticCfg = baseConfig(dir.resolve("kjvm04-static-" + seed), seed);
            staticCfg.detectRaces = true;
            boolean[] saw = new boolean[1];
            RewindScheduler.SessionResult staticRes = runSessionReturningResult(staticCfg, sched ->
                    saw[0] = Boolean.TRUE.equals(targetCls.getMethod("publishAndConsumeStatic").invoke(null)));
            assertEquals("pass", staticRes.status);
            if (saw[0]) {
                staticObserved++;
                assertTrue(eventsWithOp(staticCfg.runDir, "diag.data_race").isEmpty(),
                        "Inherited static VarHandle on Child must match Base.sx HB edge (seed " + seed + ")");
            }

            RewindScheduler.SessionConfig instCfg = baseConfig(dir.resolve("kjvm04-inst-" + seed), seed);
            instCfg.detectRaces = true;
            saw[0] = false;
            RewindScheduler.SessionResult instRes = runSessionReturningResult(instCfg, sched ->
                    saw[0] = Boolean.TRUE.equals(targetCls.getMethod("publishAndConsumeInstance").invoke(null)));
            assertEquals("pass", instRes.status);
            if (saw[0]) {
                instObserved++;
                assertTrue(eventsWithOp(instCfg.runDir, "diag.data_race").isEmpty(),
                        "Inherited instance VarHandle on Child must match Base.ix HB edge (seed " + seed + ")");
            }

            RewindScheduler.SessionConfig dupCfg = baseConfig(dir.resolve("kjvm04-dup-" + seed), seed);
            dupCfg.detectRaces = true;
            saw[0] = false;
            RewindScheduler.SessionResult dupRes = runSessionReturningResult(dupCfg, sched ->
                    saw[0] = Boolean.TRUE.equals(
                            targetCls.getMethod("publishAndConsumeDescriptorInheritedStatic").invoke(null)));
            assertEquals("pass", dupRes.status);
            if (saw[0]) {
                dupObserved++;
                assertTrue(eventsWithOp(dupCfg.runDir, "diag.data_race").isEmpty(),
                        "Descriptor-matched inherited static VarHandle on Child must match Base.dup:I (seed "
                                + seed + ")");
            }
        }
        assertTrue(staticObserved > 0, "Consumer never observed Base.sx == 1");
        assertTrue(instObserved > 0, "Consumer never observed obj.ix == 1");
        assertTrue(dupObserved > 0, "Consumer never observed Base.dup == 1");

        // Verify Location stores Base as canonical owner, fieldId, and staticTarget for handles looked up on Child
        Class<?> baseCls = Class.forName("wavek.InheritedVarHandleTarget$Base", true, loader);
        Class<?> childCls = Class.forName("wavek.InheritedVarHandleTarget$Child", true, loader);
        VarHandle childSx = MethodHandles.lookup().findStaticVarHandle(childCls, "sx", int.class);
        VarHandle childIx = MethodHandles.lookup().findVarHandle(childCls, "ix", int.class);
        VarHandle childDupInt = MethodHandles.lookup().findStaticVarHandle(childCls, "dup", int.class);
        VarHandle childDupStr = MethodHandles.lookup().findStaticVarHandle(childCls, "dup", String.class);
        dev.rewind.rt.RewindVarHandles.registerFieldHandle(childSx, childCls, "sx", int.class, true);
        dev.rewind.rt.RewindVarHandles.registerFieldHandle(childIx, childCls, "ix", int.class, false);
        dev.rewind.rt.RewindVarHandles.registerFieldHandle(childDupInt, childCls, "dup", int.class, true);
        dev.rewind.rt.RewindVarHandles.registerFieldHandle(childDupStr, childCls, "dup", String.class, true);

        Class<?> vhCls = Class.forName("dev.rewind.rt.RewindVarHandles");
        Method lookupMethod = vhCls.getDeclaredMethod("lookup", Object.class);
        lookupMethod.setAccessible(true);
        Class<?> locCls = Class.forName("dev.rewind.rt.RewindVarHandles$Location");
        Field locOwner = locCls.getDeclaredField("owner");
        Field locFieldId = locCls.getDeclaredField("fieldId");
        Field locStaticTarget = locCls.getDeclaredField("staticTarget");
        locOwner.setAccessible(true);
        locFieldId.setAccessible(true);
        locStaticTarget.setAccessible(true);

        String baseInternal = baseCls.getName().replace('.', '/');
        String childInternal = childCls.getName().replace('.', '/');

        Object sxLoc = lookupMethod.invoke(null, childSx);
        assertEquals(baseInternal, locOwner.get(sxLoc));
        assertEquals(baseInternal + "#sx", locFieldId.get(sxLoc));
        assertEquals(baseInternal, locStaticTarget.get(sxLoc));

        Object ixLoc = lookupMethod.invoke(null, childIx);
        assertEquals(baseInternal, locOwner.get(ixLoc));
        assertEquals(baseInternal + "#ix", locFieldId.get(ixLoc));
        assertNull(locStaticTarget.get(ixLoc));

        Object dupIntLoc = lookupMethod.invoke(null, childDupInt);
        assertEquals(baseInternal, locOwner.get(dupIntLoc));
        assertEquals(baseInternal + "#dup", locFieldId.get(dupIntLoc));
        assertEquals(baseInternal, locStaticTarget.get(dupIntLoc));

        Object dupStrLoc = lookupMethod.invoke(null, childDupStr);
        assertEquals(childInternal, locOwner.get(dupStrLoc));
        assertEquals(childInternal + "#dup", locFieldId.get(dupStrLoc));
        assertEquals(childInternal, locStaticTarget.get(dupStrLoc));
    }

    // ---- helpers ----

    private static List<CanonicalEvent> eventsWithOp(Path runDir, String op) throws Exception {
        List<CanonicalEvent> out = new ArrayList<>();
        for (CanonicalEvent ev : EventLog.readAll(runDir.resolve("events.jsonl"))) {
            if (op.equals(ev.op)) {
                out.add(ev);
            }
        }
        return out;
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

    private static void restoreProp(String key, String prev) {
        if (prev == null) {
            System.clearProperty(key);
        } else {
            System.setProperty(key, prev);
        }
    }

    private static Process startWarmServer(
            Path tempDir, Path classesDir, boolean staticUndoLog, Path stderrLog, long teardownJoinMs)
            throws Exception {
        Path agentJar = packageCurrentClassesAgentJar(tempDir);
        String cp = classesDir.toAbsolutePath() + File.pathSeparator + System.getProperty("java.class.path");
        String javaExe = Path.of(System.getProperty("java.home"), "bin", "java").toString();

        List<String> cmd = new ArrayList<>();
        cmd.add(javaExe);
        cmd.add("-XX:+UseSerialGC");
        cmd.add("-XX:-UsePerfData");
        if (staticUndoLog) {
            cmd.add("-Drewind.staticUndoLog=true");
        }
        if (teardownJoinMs >= 0L) {
            cmd.add("-Drewind.teardownJoinMs=" + teardownJoinMs);
        }
        cmd.add("-javaagent:" + agentJar.toAbsolutePath());
        cmd.add("-cp");
        cmd.add(cp);
        cmd.add("dev.rewind.agent.RewindRunner");
        cmd.add("--server");

        ProcessBuilder pb = new ProcessBuilder(cmd);
        pb.redirectError(stderrLog.toFile());
        pb.environment().put("REWIND_HOME", tempDir.resolve("warm-home").toAbsolutePath().toString());
        pb.environment().put("REWIND_PARENT_PID", Long.toString(ProcessHandle.current().pid()));
        return pb.start();
    }

    private static String buildRunRequest(
            String requestId,
            String runId,
            Path runDir,
            long seed,
            String target,
            String targetKind) {
        return "{"
                + "\"op\":\"run\","
                + "\"requestId\":\"" + escapeJson(requestId) + "\","
                + "\"config\":{"
                + "\"runId\":\"" + escapeJson(runId) + "\","
                + "\"runDir\":\"" + escapeJson(runDir.toAbsolutePath().toString()) + "\","
                + "\"mode\":\"run\",\"strategy\":\"pct\",\"seed\":" + seed + ",\"depth\":3,\"maxSteps\":5000,"
                + "\"target\":\"" + escapeJson(target) + "\",\"targetKind\":\"" + escapeJson(targetKind) + "\""
                + "},\"env\":{}}";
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

    private static Path packageCurrentClassesAgentJar(Path tempDir) throws Exception {
        URI mainLoc = RewindAgent.class.getProtectionDomain().getCodeSource().getLocation().toURI();
        Path classesDir = Path.of(mainLoc);
        if (Files.isRegularFile(classesDir)) {
            return classesDir;
        }
        Path jarPath = tempDir.resolve("rewind-agent-wavek.jar");
        Manifest manifest = new Manifest();
        Attributes attrs = manifest.getMainAttributes();
        attrs.put(Attributes.Name.MANIFEST_VERSION, "1.0");
        attrs.put(new Attributes.Name("Premain-Class"), "dev.rewind.agent.RewindAgent");
        attrs.put(new Attributes.Name("Can-Redefine-Classes"), "false");
        attrs.put(new Attributes.Name("Can-Retransform-Classes"), "false");
        attrs.put(new Attributes.Name("Multi-Release"), "true");
        try (JarOutputStream jos = new JarOutputStream(Files.newOutputStream(jarPath), manifest)) {
            try (Stream<Path> walk = Files.walk(classesDir)) {
                for (Path file : walk.filter(Files::isRegularFile).sorted().toList()) {
                    String entryName = classesDir.relativize(file).toString().replace('\\', '/');
                    jos.putNextEntry(new JarEntry(entryName));
                    jos.write(Files.readAllBytes(file));
                    jos.closeEntry();
                }
            }
            for (String ver : new String[]{"9", "11"}) {
                Path verDir = classesDir.resolveSibling("java" + ver);
                if (Files.isDirectory(verDir)) {
                    try (Stream<Path> walkVer = Files.walk(verDir)) {
                        for (Path file : walkVer.filter(Files::isRegularFile).sorted().toList()) {
                            String entryName = "META-INF/versions/" + ver + "/"
                                    + verDir.relativize(file).toString().replace('\\', '/');
                            jos.putNextEntry(new JarEntry(entryName));
                            jos.write(Files.readAllBytes(file));
                            jos.closeEntry();
                        }
                    }
                }
            }
        }
        return jarPath;
    }

    private static String escapeJson(String s) {
        return s.replace("\\", "\\\\").replace("\"", "\\\"");
    }
}
