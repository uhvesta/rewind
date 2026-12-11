package dev.rewind.agent;

import dev.rewind.junit.RewindExtension;
import dev.rewind.rt.EventLog;
import dev.rewind.rt.RewindCountDownLatch;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindThread;
import dev.rewind.rt.StateSnapshot;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.extension.ExtensionContext;
import org.junit.jupiter.api.io.TempDir;
import org.objectweb.asm.AnnotationVisitor;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;

import java.lang.reflect.Method;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.HashSet;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Set;
import java.util.TimeZone;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Future;
import java.util.concurrent.LinkedBlockingQueue;
import java.util.concurrent.ThreadPoolExecutor;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicInteger;

import static org.junit.jupiter.api.Assertions.*;

public class OrderAndLeakAgentTest {

    public static final List<String> J5_ORDER = new ArrayList<>();
    private static final Map<String, Runnable> ACTIONS = new ConcurrentHashMap<>();

    public static void invokeBridge(String key) {
        Runnable r = ACTIONS.get(key);
        if (r != null) {
            r.run();
        }
    }

    private static Class<?> defineDynamicJupiterClass(String binaryName, String... methodNames) {
        String internalName = binaryName.replace('.', '/');
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES | ClassWriter.COMPUTE_MAXS);
        cw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, internalName, null, "java/lang/Object", null);

        MethodVisitor init = cw.visitMethod(Opcodes.ACC_PUBLIC, "<init>", "()V", null, null);
        init.visitCode();
        init.visitVarInsn(Opcodes.ALOAD, 0);
        init.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/Object", "<init>", "()V", false);
        init.visitInsn(Opcodes.RETURN);
        init.visitMaxs(1, 1);
        init.visitEnd();

        for (String m : methodNames) {
            MethodVisitor mv = cw.visitMethod(Opcodes.ACC_PUBLIC, m, "()V", null, null);
            AnnotationVisitor av = mv.visitAnnotation("Lorg/junit/jupiter/api/Test;", true);
            av.visitEnd();
            mv.visitCode();
            mv.visitLdcInsn(binaryName + "#" + m);
            mv.visitMethodInsn(Opcodes.INVOKESTATIC,
                    "dev/rewind/agent/OrderAndLeakAgentTest",
                    "invokeBridge",
                    "(Ljava/lang/String;)V",
                    false);
            mv.visitInsn(Opcodes.RETURN);
            mv.visitMaxs(1, 1);
            mv.visitEnd();
        }
        cw.visitEnd();
        byte[] bytes = cw.toByteArray();
        return new ClassLoader(OrderAndLeakAgentTest.class.getClassLoader()) {
            Class<?> define() {
                return defineClass(binaryName, bytes, 0, bytes.length);
            }
        }.define();
    }

    private static final Class<?> JUNIT5_ORDER_CLASS = defineDynamicJupiterClass(
            "dev.rewind.agent.DynamicJUnit5OrderSample", "mA", "mB", "mC", "mD", "mE");

    static {
        for (String m : List.of("mA", "mB", "mC", "mD", "mE")) {
            ACTIONS.put("dev.rewind.agent.DynamicJUnit5OrderSample#" + m, () -> J5_ORDER.add(m));
        }
    }

    // ---- JUnit 4 target for ordering ----
    public static class JUnit4OrderTarget {
        static final List<String> ORDER = new ArrayList<>();

        @org.junit.Test public void tA() { ORDER.add("tA"); }
        @org.junit.Test public void tB() { ORDER.add("tB"); }
        @org.junit.Test public void tC() { ORDER.add("tC"); }
        @org.junit.Test public void tD() { ORDER.add("tD"); }
        @org.junit.Test public void tE() { ORDER.add("tE"); }
    }

    // ---- TestNG target for ordering ----
    public static class TestNGOrderTarget {
        static final List<String> ORDER = new ArrayList<>();

        @org.testng.annotations.Test public void nA() { ORDER.add("nA"); }
        @org.testng.annotations.Test public void nB() { ORDER.add("nB"); }
        @org.testng.annotations.Test public void nC() { ORDER.add("nC"); }
        @org.testng.annotations.Test public void nD() { ORDER.add("nD"); }
        @org.testng.annotations.Test public void nE() { ORDER.add("nE"); }
    }

    // ---- JUnit 4 & TestNG state leak targets ----
    public static class TimeZoneLeakJUnit4Target {
        @org.junit.Test
        public void leaksTimeZone() {
            String nextTz = "Pacific/Honolulu".equals(TimeZone.getDefault().getID())
                    ? "Europe/London"
                    : "Pacific/Honolulu";
            TimeZone.setDefault(TimeZone.getTimeZone(nextTz));
        }
    }

    public static class LocaleLeakTestNGTarget {
        @org.testng.annotations.Test
        public void leaksLocale() {
            Locale nextLoc = Locale.FRANCE.equals(Locale.getDefault())
                    ? Locale.JAPAN
                    : Locale.FRANCE;
            Locale.setDefault(nextLoc);
        }
    }

    // ---- testOrderSeed tests ----

    @Test
    void testOrderSeedShufflesDeterministicallyAcrossJUnit5LauncherAndServiceLoader(@TempDir Path dir)
            throws Throwable {
        List<String> l1 = runJUnit5Order(dir.resolve("j5-l1"), 11L, false);
        List<String> l2 = runJUnit5Order(dir.resolve("j5-l2"), 11L, false);
        assertEquals(5, l1.size());
        assertEquals(l1, l2, "Same testOrderSeed must reproduce identical JUnit 5 Launcher order");

        List<String> sl1 = runJUnit5Order(dir.resolve("j5-sl1"), 11L, true);
        assertEquals(l1, sl1, "ServiceLoader invoker must produce identical order for same seed");

        Set<List<String>> distinct = new HashSet<>();
        for (long seed = 1L; seed <= 8L; seed++) {
            distinct.add(runJUnit5Order(dir.resolve("j5-s" + seed), seed, false));
        }
        assertTrue(distinct.size() > 1, "Different seeds must produce different JUnit 5 test orders");

        List<EventLog.CanonicalEvent> events = EventLog.readAll(dir.resolve("j5-l1/events.jsonl"));
        assertTrue(events.stream().anyMatch(e ->
                e.kind == EventLog.EventKind.RANDOM && "test.order_shuffle".equals(e.op)
                        && "seed=11".equals(e.detail)));
    }

    private List<String> runJUnit5Order(Path runDir, long orderSeed, boolean serviceLoader) throws Throwable {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = 1L;
        cfg.testOrderSeed = orderSeed;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            J5_ORDER.clear();
            boolean ran = serviceLoader
                    ? JUnitPlatformInvoker.tryRunWithServiceLoader(JUNIT5_ORDER_CLASS, null, orderSeed, false)
                    : JUnitPlatformInvoker.tryRun(JUNIT5_ORDER_CLASS, null, orderSeed, false);
            assertTrue(ran);
            return new ArrayList<>(J5_ORDER);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    @Test
    void testOrderSeedShufflesDeterministicallyAcrossJUnit4TestNGAndFallback(@TempDir Path dir) throws Throwable {
        // JUnit 4
        List<String> j4a = runJUnit4Order(dir.resolve("j4-a"), 23L);
        List<String> j4b = runJUnit4Order(dir.resolve("j4-b"), 23L);
        assertEquals(5, j4a.size());
        assertEquals(j4a, j4b);
        Set<List<String>> j4Distinct = new HashSet<>();
        for (long s = 1L; s <= 8L; s++) {
            j4Distinct.add(runJUnit4Order(dir.resolve("j4-s" + s), s));
        }
        assertTrue(j4Distinct.size() > 1);

        // TestNG
        List<String> tnga = runTestNGOrder(dir.resolve("ng-a"), 29L);
        List<String> tngb = runTestNGOrder(dir.resolve("ng-b"), 29L);
        assertEquals(5, tnga.size());
        assertEquals(tnga, tngb);
        Set<List<String>> tngDistinct = new HashSet<>();
        for (long s = 1L; s <= 8L; s++) {
            tngDistinct.add(runTestNGOrder(dir.resolve("ng-s" + s), s));
        }
        assertTrue(tngDistinct.size() > 1);

        // Jupiter fallback
        List<String> fba = runFallbackOrder(dir.resolve("fb-a"), 37L);
        List<String> fbb = runFallbackOrder(dir.resolve("fb-b"), 37L);
        assertEquals(5, fba.size());
        assertEquals(fba, fbb);
        Set<List<String>> fbDistinct = new HashSet<>();
        for (long s = 1L; s <= 8L; s++) {
            fbDistinct.add(runFallbackOrder(dir.resolve("fb-s" + s), s));
        }
        assertTrue(fbDistinct.size() > 1);
    }

    private List<String> runJUnit4Order(Path runDir, long orderSeed) throws Throwable {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.testOrderSeed = orderSeed;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            JUnit4OrderTarget.ORDER.clear();
            assertTrue(JUnit4Invoker.tryRun(JUnit4OrderTarget.class, null, orderSeed, false));
            return new ArrayList<>(JUnit4OrderTarget.ORDER);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    private List<String> runTestNGOrder(Path runDir, long orderSeed) throws Throwable {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.testOrderSeed = orderSeed;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            TestNGOrderTarget.ORDER.clear();
            assertTrue(TestNGInvoker.tryRun(TestNGOrderTarget.class, null, orderSeed, false));
            return new ArrayList<>(TestNGOrderTarget.ORDER);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    private List<String> runFallbackOrder(Path runDir, long orderSeed) throws Throwable {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.testOrderSeed = orderSeed;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            J5_ORDER.clear();
            assertTrue(RewindRunner.runJupiterFallbackClass(JUNIT5_ORDER_CLASS, orderSeed, false));
            return new ArrayList<>(J5_ORDER);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    // ---- checkStateLeak tests ----

    @Test
    void checkStateLeakPassesCleanTestsAndDetectsLeaksAcrossRunners(@TempDir Path dir) throws Throwable {
        // 1) Clean JUnit 5 test passes (including joined RewindThread and CompletableFuture)
        Class<?> cleanCls = defineDynamicJupiterClass("dev.rewind.agent.DynamicCleanJ5", "cleanTest");
        ACTIONS.put("dev.rewind.agent.DynamicCleanJ5#cleanTest", () -> {
            try {
                RewindThread t = new RewindThread(() -> {});
                t.start();
                RewindHooks.threadJoin(t, "OrderAndLeakAgentTest.java", 232);
                CompletableFuture<String> cf = RewindHooks.cfSupplyAsync(() -> "ok");
                assertEquals("ok", cf.get(2, TimeUnit.SECONDS));
            } catch (Exception e) {
                throw new RuntimeException(e);
            }
        });
        RewindScheduler.SessionConfig cleanCfg = new RewindScheduler.SessionConfig();
        cleanCfg.runDir = dir.resolve("leak-clean");
        cleanCfg.checkStateLeak = true;
        RewindScheduler cleanSched = RewindScheduler.startSession(cleanCfg);
        Throwable cleanErr = null;
        try {
            assertTrue(JUnitPlatformInvoker.tryRun(cleanCls, null, null, true));
        } catch (Throwable t) {
            cleanErr = t;
            throw t;
        } finally {
            assertEquals("pass", cleanSched.endSession(cleanErr).status);
        }

        // 2) JUnit 5 system property leak detected
        String leakedKey = "rewind.test.leaked.prop";
        Class<?> propLeakCls = defineDynamicJupiterClass("dev.rewind.agent.DynamicPropLeakJ5", "leaksProperty");
        ACTIONS.put("dev.rewind.agent.DynamicPropLeakJ5#leaksProperty",
                () -> System.setProperty(leakedKey, "leaked-value"));
        try {
            RewindScheduler.SessionConfig propCfg = new RewindScheduler.SessionConfig();
            propCfg.runDir = dir.resolve("leak-prop");
            propCfg.checkStateLeak = true;
            RewindScheduler sched = RewindScheduler.startSession(propCfg);
            Throwable caught = null;
            try {
                AssertionError ae = assertThrows(AssertionError.class, () ->
                        JUnitPlatformInvoker.tryRun(propLeakCls, null, null, true));
                assertTrue(ae.getMessage().contains("State leak detected"));
                assertTrue(ae.getMessage().contains(leakedKey));
                caught = ae;
            } finally {
                sched.endSession(caught);
            }
            assertTrue(EventLog.readAll(propCfg.runDir.resolve("events.jsonl")).stream()
                    .anyMatch(e -> e.kind == EventLog.EventKind.STEP && "state.leak".equals(e.op)));
        } finally {
            System.clearProperty(leakedKey);
        }

        // 3) JUnit 4 TimeZone leak detected
        TimeZone origTz = TimeZone.getDefault();
        try {
            RewindScheduler.SessionConfig tzCfg = new RewindScheduler.SessionConfig();
            tzCfg.runDir = dir.resolve("leak-tz");
            tzCfg.checkStateLeak = true;
            RewindScheduler sched = RewindScheduler.startSession(tzCfg);
            Throwable caught = null;
            try {
                AssertionError ae = assertThrows(AssertionError.class, () ->
                        JUnit4Invoker.tryRun(TimeZoneLeakJUnit4Target.class, null, null, true));
                assertTrue(ae.getMessage().contains("timezone="));
                caught = ae;
            } finally {
                sched.endSession(caught);
            }
        } finally {
            TimeZone.setDefault(origTz);
        }

        // 4) TestNG Locale leak detected
        Locale origLoc = Locale.getDefault();
        try {
            RewindScheduler.SessionConfig locCfg = new RewindScheduler.SessionConfig();
            locCfg.runDir = dir.resolve("leak-loc");
            locCfg.checkStateLeak = true;
            RewindScheduler sched = RewindScheduler.startSession(locCfg);
            Throwable caught = null;
            try {
                AssertionError ae = assertThrows(AssertionError.class, () ->
                        TestNGInvoker.tryRun(LocaleLeakTestNGTarget.class, null, null, true));
                assertTrue(ae.getMessage().contains("locale="));
                caught = ae;
            } finally {
                sched.endSession(caught);
            }
        } finally {
            Locale.setDefault(origLoc);
        }

        // 5) Failing test with leak preserves original test failure
        String failLeakKey = "rewind.test.failing.leak";
        Class<?> failLeakCls = defineDynamicJupiterClass("dev.rewind.agent.DynamicFailLeakJ5", "failsAndLeaks");
        ACTIONS.put("dev.rewind.agent.DynamicFailLeakJ5#failsAndLeaks", () -> {
            System.setProperty(failLeakKey, "1");
            throw new IllegalStateException("original test failure");
        });
        try {
            RewindScheduler.SessionConfig failCfg = new RewindScheduler.SessionConfig();
            failCfg.runDir = dir.resolve("leak-no-mask");
            failCfg.checkStateLeak = true;
            RewindScheduler sched = RewindScheduler.startSession(failCfg);
            Throwable caught = null;
            try {
                IllegalStateException ex = assertThrows(IllegalStateException.class, () ->
                        JUnitPlatformInvoker.tryRun(failLeakCls, null, null, true));
                assertEquals("original test failure", ex.getMessage());
                caught = ex;
            } finally {
                sched.endSession(caught);
            }
            assertTrue(EventLog.readAll(failCfg.runDir.resolve("events.jsonl")).stream()
                    .anyMatch(e -> e.kind == EventLog.EventKind.STEP && "state.leak".equals(e.op)));
        } finally {
            System.clearProperty(failLeakKey);
        }
    }

    @Test
    void checkStateLeakDetectsLeakedNonDaemonThreadAtSessionEnd(@TempDir Path dir) throws Exception {
        RewindCountDownLatch started = new RewindCountDownLatch(1);
        RewindCountDownLatch stop = new RewindCountDownLatch(1);
        RewindThread leakedThread = new RewindThread(() -> {
            started.countDown();
            try {
                stop.await(10, TimeUnit.SECONDS);
            } catch (InterruptedException ignored) {
            }
        }, "leaked-worker-thread");

        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("leak-thread-session");
        cfg.checkStateLeak = true;

        RewindScheduler sched = RewindScheduler.startSession(cfg);
        RewindScheduler.SessionResult res;
        try {
            leakedThread.start();
            assertTrue(started.await(2, TimeUnit.SECONDS));
        } finally {
            res = sched.endSession(null);
            stop.countDown();
            leakedThread.join(1000L);
        }

        assertEquals("fail", res.status);
        assertEquals(1, res.exitCode);
        assertNotNull(res.failure);
        assertEquals("state_leak", res.failure.kind);
        assertTrue(res.failure.message.contains("leaked-worker-thread"));
    }

    @Test
    void checkStateLeakDrainsExitingExecutorWorkersWithoutFalsePositiveWhileCatchingLeakedPool(@TempDir Path dir)
            throws Exception {
        // 1) Instrumented fixed thread pool (RewindThreadPoolExecutor) across 15 repeated iterations
        for (int iter = 0; iter < 15; iter++) {
            RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
            cfg.runDir = dir.resolve("inst-pool-" + iter);
            cfg.seed = iter + 1L;
            cfg.checkStateLeak = true;

            RewindScheduler sched = RewindScheduler.startSession(cfg);
            ExecutorService exec = RewindHooks.newFixedThreadPool(4);
            AtomicInteger completed = new AtomicInteger(0);
            Throwable err = null;
            RewindScheduler.SessionResult res;
            try {
                List<Future<?>> futures = new ArrayList<>(8);
                for (int t = 0; t < 8; t++) {
                    futures.add(exec.submit(completed::incrementAndGet));
                }
                for (Future<?> f : futures) {
                    RewindHooks.futureGet(f, 5L, TimeUnit.SECONDS, "OrderAndLeakAgentTest.java", 458);
                }
                exec.shutdown();
                assertTrue(exec.awaitTermination(5, TimeUnit.SECONDS),
                        "Instrumented pool did not terminate on iter=" + iter);
                assertEquals(8, completed.get());
            } catch (Throwable t) {
                err = t;
                exec.shutdownNow();
                throw t;
            } finally {
                res = sched.endSession(err);
            }
            assertEquals("pass", res.status,
                    "Unexpected state_leak on instrumented pool iter=" + iter
                            + (res.failure != null ? ": " + res.failure.message : ""));
            assertNull(res.failure);
            assertTrue(EventLog.readAll(cfg.runDir.resolve("events.jsonl")).stream()
                    .noneMatch(e -> "state.leak".equals(e.op)),
                    "Unexpected state.leak event on instrumented pool iter=" + iter);
        }

        // 2) Uninstrumented JDK ThreadPoolExecutor across 15 repeated iterations
        for (int iter = 0; iter < 15; iter++) {
            RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
            cfg.runDir = dir.resolve("raw-tpe-" + iter);
            cfg.seed = iter + 100L;
            cfg.checkStateLeak = true;

            RewindScheduler sched = RewindScheduler.startSession(cfg);
            ThreadPoolExecutor exec = new ThreadPoolExecutor(
                    1, 4, 1L, TimeUnit.SECONDS, new LinkedBlockingQueue<>());
            AtomicInteger completed = new AtomicInteger(0);
            Throwable err = null;
            RewindScheduler.SessionResult res;
            try {
                List<Future<?>> futures = new ArrayList<>(8);
                for (int t = 0; t < 8; t++) {
                    futures.add(exec.submit(completed::incrementAndGet));
                }
                for (Future<?> f : futures) {
                    RewindHooks.futureGet(f, 5L, TimeUnit.SECONDS, "OrderAndLeakAgentTest.java", 458);
                }
                exec.shutdown();
                assertTrue(exec.awaitTermination(5, TimeUnit.SECONDS),
                        "Uninstrumented ThreadPoolExecutor did not terminate on iter=" + iter);
                assertEquals(8, completed.get());
            } catch (Throwable t) {
                err = t;
                exec.shutdownNow();
                throw t;
            } finally {
                res = sched.endSession(err);
            }
            assertEquals("pass", res.status,
                    "Unexpected state_leak on uninstrumented ThreadPoolExecutor iter=" + iter
                            + (res.failure != null ? ": " + res.failure.message : ""));
            assertNull(res.failure);
            assertTrue(EventLog.readAll(cfg.runDir.resolve("events.jsonl")).stream()
                    .noneMatch(e -> "state.leak".equals(e.op)),
                    "Unexpected state.leak event on uninstrumented ThreadPoolExecutor iter=" + iter);
        }

        // 3) Unit assertions on StateSnapshot.isExitingThread(...)
        Method isExitingMethod = StateSnapshot.class.getDeclaredMethod(
                "isExitingThread", Thread.class, StackTraceElement[].class, RewindScheduler.class);
        isExitingMethod.setAccessible(true);
        Thread aliveThread = Thread.currentThread();

        StackTraceElement[] threadExitStack = {
                new StackTraceElement("java.lang.Thread", "exit", "Thread.java", 1000)
        };
        assertTrue((Boolean) isExitingMethod.invoke(null, aliveThread, threadExitStack, null),
                "java.lang.Thread.exit stack should be classified as exiting");

        StackTraceElement[] processWorkerExitStack = {
                new StackTraceElement("jdk.internal.misc.Unsafe", "park", "Unsafe.java", -2),
                new StackTraceElement("java.util.concurrent.ThreadPoolExecutor", "processWorkerExit",
                        "ThreadPoolExecutor.java", 1000),
                new StackTraceElement("java.util.concurrent.ThreadPoolExecutor$Worker", "run",
                        "ThreadPoolExecutor.java", 635)
        };
        assertTrue((Boolean) isExitingMethod.invoke(null, aliveThread, processWorkerExitStack, null),
                "ThreadPoolExecutor.processWorkerExit stack should be classified as exiting");

        StackTraceElement[] shortWorkerRunStack = {
                new StackTraceElement("java.util.concurrent.ThreadPoolExecutor$Worker", "run",
                        "ThreadPoolExecutor.java", 635),
                new StackTraceElement("java.lang.Thread", "run", "Thread.java", 833)
        };
        assertTrue((Boolean) isExitingMethod.invoke(null, aliveThread, shortWorkerRunStack, null),
                "Short ThreadPoolExecutor$Worker.run stack (len <= 2) should be classified as exiting");

        StackTraceElement[] blockedUserStack = {
                new StackTraceElement("java.lang.Object", "wait", "Object.java", -2),
                new StackTraceElement("com.example.AppWorker", "awaitWork", "AppWorker.java", 42),
                new StackTraceElement("java.lang.Thread", "run", "Thread.java", 833)
        };
        assertFalse((Boolean) isExitingMethod.invoke(null, aliveThread, blockedUserStack, null),
                "Object.wait with user frame must NOT be classified as exiting");

        StackTraceElement[] activeUserStack = {
                new StackTraceElement("com.example.AppWorker", "doWork", "AppWorker.java", 17)
        };
        assertFalse((Boolean) isExitingMethod.invoke(null, aliveThread, activeUserStack, null),
                "Active user frame must NOT be classified as exiting");

        // 4) Positive control: leaked non-daemon pool (shutdown() never called) must fail with state_leak
        RewindScheduler.SessionConfig leakCfg = new RewindScheduler.SessionConfig();
        leakCfg.runDir = dir.resolve("leaked-pool-positive");
        leakCfg.seed = 1L;
        leakCfg.checkStateLeak = true;
        RewindScheduler leakSched = RewindScheduler.startSession(leakCfg);
        ThreadPoolExecutor leakedPool = new ThreadPoolExecutor(
                1, 1, 60L, TimeUnit.SECONDS, new LinkedBlockingQueue<>());
        RewindScheduler.SessionResult leakRes;
        try {
            CountDownLatch ran = new CountDownLatch(1);
            Future<?> f = leakedPool.submit(ran::countDown);
            assertTrue(ran.await(5, TimeUnit.SECONDS));
            f.get(5, TimeUnit.SECONDS);
            // Intentionally do NOT call shutdown() so worker remains alive and parked waiting for tasks
            leakRes = leakSched.endSession(null);
        } finally {
            leakedPool.shutdownNow();
            assertTrue(leakedPool.awaitTermination(5, TimeUnit.SECONDS),
                    "Leaked pool cleanup did not terminate");
        }
        assertEquals("fail", leakRes.status);
        assertEquals(1, leakRes.exitCode);
        assertNotNull(leakRes.failure);
        assertEquals("state_leak", leakRes.failure.kind);
        assertTrue(leakRes.failure.message.contains("thread="),
                "Expected leaked pool worker thread in message: " + leakRes.failure.message);
    }

    // ---- Config & RewindExtension wiring tests ----

    @Test
    void runnerBuildConfigDefaultsToFalseNullAndParsesAllNewFields(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig defaults = RewindRunner.buildConfig(
                RewindRunner.parseFlatJsonObject("{\"runId\":\"defaults\",\"seed\":7}"));
        assertFalse(defaults.clockChaos);
        assertNull(defaults.clockEpochPreset);
        assertFalse(defaults.listdirShuffle);
        assertFalse(defaults.hermeticFs);
        assertFalse(defaults.failOnUnhermeticFs);
        assertFalse(defaults.gcChaos);
        assertNull(defaults.testOrderSeed);
        assertFalse(defaults.checkStateLeak);
        assertFalse(defaults.detectSubprocess);
        assertNull(defaults.projectRoot);

        Path root = dir.resolve("proj");
        String fullJson = "{"
                + "\"runId\":\"full\","
                + "\"seed\":99,"
                + "\"clockChaos\":true,"
                + "\"clockEpochPreset\":\"y2038\","
                + "\"listdirShuffle\":true,"
                + "\"hermeticFs\":true,"
                + "\"failOnUnhermeticFs\":true,"
                + "\"gcChaos\":true,"
                + "\"testOrderSeed\":12345,"
                + "\"checkStateLeak\":true,"
                + "\"detectSubprocess\":true,"
                + "\"projectRoot\":\"" + root.toString().replace("\\", "\\\\") + "\","
                + "\"faultInject\":[\"tcp_partial_read\",\"subprocess_slow\",\"subprocess_fail\"]"
                + "}";
        RewindScheduler.SessionConfig parsed = RewindRunner.buildConfig(RewindRunner.parseFlatJsonObject(fullJson));
        assertTrue(parsed.clockChaos);
        assertEquals("y2038", parsed.clockEpochPreset);
        assertTrue(parsed.listdirShuffle);
        assertTrue(parsed.hermeticFs);
        assertTrue(parsed.failOnUnhermeticFs);
        assertTrue(parsed.gcChaos);
        assertEquals(Long.valueOf(12345L), parsed.testOrderSeed);
        assertTrue(parsed.checkStateLeak);
        assertTrue(parsed.detectSubprocess);
        assertEquals(root, parsed.projectRoot);
        assertEquals(List.of("tcp_partial_read", "subprocess_slow", "subprocess_fail"), parsed.faultInject);
    }

    @Test
    void rewindExtensionWiresAllNewSystemProperties(@TempDir Path dir) throws Exception {
        String[] keys = {
                "rewind.active", "rewind.storeDir", "rewind.seed",
                "rewind.clockChaos", "rewind.clockEpochPreset", "rewind.listdirShuffle",
                "rewind.hermeticFs", "rewind.failOnUnhermeticFs", "rewind.gcChaos",
                "rewind.checkStateLeak", "rewind.detectSubprocess"
        };
        Map<String, String> prev = new HashMap<>();
        for (String k : keys) {
            prev.put(k, System.getProperty(k));
        }
        try {
            System.setProperty("rewind.active", "true");
            System.setProperty("rewind.storeDir", dir.toString());
            System.setProperty("rewind.seed", "77");
            System.setProperty("rewind.clockChaos", "true");
            System.setProperty("rewind.clockEpochPreset", "midnight");
            System.setProperty("rewind.listdirShuffle", "true");
            System.setProperty("rewind.hermeticFs", "true");
            System.setProperty("rewind.failOnUnhermeticFs", "true");
            System.setProperty("rewind.gcChaos", "true");
            System.setProperty("rewind.checkStateLeak", "true");
            System.setProperty("rewind.detectSubprocess", "true");

            RewindExtension ext = new RewindExtension();
            ExtensionContext.Store store = new InMemoryExtensionStore();
            ExtensionContext ctx = (ExtensionContext) java.lang.reflect.Proxy.newProxyInstance(
                    OrderAndLeakAgentTest.class.getClassLoader(),
                    new Class<?>[]{ExtensionContext.class},
                    (proxy, method, args) -> {
                        switch (method.getName()) {
                            case "getRequiredTestClass":
                                return OrderAndLeakAgentTest.class;
                            case "getRequiredTestMethod":
                                return OrderAndLeakAgentTest.class.getDeclaredMethod("dummyMethodForContext");
                            case "getStore":
                                return store;
                            default:
                                return null;
                        }
                    });
            ext.beforeEach(ctx);
            try {
                RewindScheduler sched = RewindScheduler.current();
                assertNotNull(sched);
                RewindScheduler.SessionConfig cfg = sched.getConfig();
                assertTrue(cfg.clockChaos);
                assertEquals("midnight", cfg.clockEpochPreset);
                assertTrue(cfg.listdirShuffle);
                assertTrue(cfg.hermeticFs);
                assertTrue(cfg.failOnUnhermeticFs);
                assertTrue(cfg.gcChaos);
                assertTrue(cfg.checkStateLeak);
                assertTrue(cfg.detectSubprocess);
            } finally {
                ext.afterEach(ctx);
            }
        } finally {
            for (Map.Entry<String, String> e : prev.entrySet()) {
                if (e.getValue() == null) {
                    System.clearProperty(e.getKey());
                } else {
                    System.setProperty(e.getKey(), e.getValue());
                }
            }
        }
    }

    @SuppressWarnings("unused")
    private static void dummyMethodForContext() {}

    private static final class InMemoryExtensionStore implements ExtensionContext.Store {
        private final Map<Object, Object> map = new HashMap<>();

        @Override
        public Object get(Object key) {
            return map.get(key);
        }

        @Override
        public <V> V get(Object key, Class<V> requiredType) {
            return requiredType.cast(map.get(key));
        }

        @Override
        @SuppressWarnings("unchecked")
        public <K, V> Object getOrComputeIfAbsent(K key, java.util.function.Function<K, V> defaultCreator) {
            return map.computeIfAbsent(key, k -> defaultCreator.apply((K) k));
        }

        @Override
        @SuppressWarnings("unchecked")
        public <K, V> V getOrComputeIfAbsent(
                K key, java.util.function.Function<K, V> defaultCreator, Class<V> requiredType) {
            return requiredType.cast(map.computeIfAbsent(key, k -> defaultCreator.apply((K) k)));
        }

        @Override
        public void put(Object key, Object value) {
            map.put(key, value);
        }

        @Override
        public Object remove(Object key) {
            return map.remove(key);
        }

        @Override
        public <V> V remove(Object key, Class<V> requiredType) {
            return requiredType.cast(map.remove(key));
        }
    }
}
