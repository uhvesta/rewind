package dev.rewind.agent;

import dev.rewind.junit.RewindExtension;
import dev.rewind.junit4.RewindJUnit4Rule;
import dev.rewind.rt.EventLog;
import dev.rewind.rt.EventLog.CanonicalEvent;
import dev.rewind.rt.RewindExecutor;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindReentrantLock;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindScheduler.Mode;
import dev.rewind.rt.RewindScheduler.SessionConfig;
import dev.rewind.rt.RewindScheduler.SessionResult;
import dev.rewind.rt.RewindThread;
import org.junit.Rule;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;
import org.junit.platform.engine.TestExecutionResult;
import org.junit.platform.engine.discovery.DiscoverySelectors;
import org.junit.platform.launcher.Launcher;
import org.junit.platform.launcher.LauncherDiscoveryRequest;
import org.junit.platform.launcher.TestExecutionListener;
import org.junit.platform.launcher.TestIdentifier;
import org.junit.platform.launcher.core.LauncherDiscoveryRequestBuilder;
import org.junit.platform.launcher.core.LauncherFactory;
import org.junit.platform.launcher.listeners.SummaryGeneratingListener;
import org.junit.platform.launcher.listeners.TestExecutionSummary;
import org.junit.runner.JUnitCore;
import org.junit.runner.Request;
import org.junit.runner.Result;

import org.objectweb.asm.AnnotationVisitor;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;
import org.objectweb.asm.Type;

import java.io.InputStream;
import java.lang.reflect.InvocationTargetException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.HashSet;
import java.util.List;
import java.util.Map;
import java.util.Set;

import static org.junit.jupiter.api.Assertions.*;

public class AtomicsAgentTest {

    private static final String TARGET_PREFIX = "dev.rewind.testtarget.AtomicsTarget";

    private static Class<?> loadTransformedTarget() throws Exception {
        RewindClassTransformer transformer = new RewindClassTransformer();
        ClassLoader parent = AtomicsAgentTest.class.getClassLoader();
        ClassLoader loader = new ClassLoader(parent) {
            @Override
            protected Class<?> loadClass(String name, boolean resolve) throws ClassNotFoundException {
                if (name.startsWith(TARGET_PREFIX)) {
                    Class<?> existing = findLoadedClass(name);
                    if (existing != null) {
                        return existing;
                    }
                    String internalName = name.replace('.', '/');
                    String resource = internalName + ".class";
                    try (InputStream in = parent.getResourceAsStream(resource)) {
                        if (in == null) {
                            throw new ClassNotFoundException(name);
                        }
                        byte[] raw = in.readAllBytes();
                        byte[] transformed = transformer.transform(null, parent, internalName, null, null, raw);
                        byte[] toDefine = transformed != null ? transformed : raw;
                        Class<?> defined = defineClass(name, toDefine, 0, toDefine.length);
                        if (resolve) {
                            resolveClass(defined);
                        }
                        return defined;
                    } catch (Throwable t) {
                        throw new ClassNotFoundException(name, t);
                    }
                }
                return super.loadClass(name, resolve);
            }
        };
        return Class.forName(TARGET_PREFIX, true, loader);
    }

    @FunctionalInterface
    private interface TargetAction {
        void run() throws Exception;
    }

    private static SessionResult runSession(SessionConfig cfg, TargetAction action) throws Exception {
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            action.run();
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

    private static SessionConfig replayConfig(Path runDir, SessionConfig origCfg, Path origRunDir) {
        SessionConfig replay = new SessionConfig();
        replay.runDir = runDir;
        replay.mode = Mode.REPLAY;
        replay.seed = origCfg.seed;
        replay.strategy = origCfg.strategy;
        replay.depth = origCfg.depth;
        replay.detectLockCycles = origCfg.detectLockCycles;
        replay.detectRaces = origCfg.detectRaces;
        replay.checkResourceLeaks = origCfg.checkResourceLeaks;
        replay.seedEntropy = origCfg.seedEntropy;
        replay.parentSchedulePath = origRunDir.resolve("schedule.bin");
        replay.parentEventsPath = origRunDir.resolve("events.jsonl");
        return replay;
    }

    private static List<CanonicalEvent> eventsWithOp(Path runDir, String op) throws Exception {
        List<CanonicalEvent> out = new ArrayList<>();
        for (CanonicalEvent ev : EventLog.readAll(runDir.resolve("events.jsonl"))) {
            if (op.equals(ev.op)) {
                out.add(ev);
            }
        }
        return out;
    }

    private static Map<String, String> saveProps(String... keys) {
        Map<String, String> prev = new HashMap<>();
        for (String k : keys) {
            prev.put(k, System.getProperty(k));
        }
        return prev;
    }

    private static void restoreProps(Map<String, String> prev) {
        for (Map.Entry<String, String> e : prev.entrySet()) {
            if (e.getValue() == null) {
                System.clearProperty(e.getKey());
            } else {
                System.setProperty(e.getKey(), e.getValue());
            }
        }
    }

    private static String runTwoThreadOrderExercise() throws InterruptedException {
        RewindReentrantLock lock = new RewindReentrantLock();
        List<String> order = new ArrayList<>();
        RewindThread t1 = new RewindThread(() -> {
            RewindHooks.onStep("Order", "Order.java", 10, "line");
            lock.lock();
            try {
                order.add("A");
            } finally {
                lock.unlock();
            }
        });
        RewindThread t2 = new RewindThread(() -> {
            RewindHooks.onStep("Order", "Order.java", 20, "line");
            lock.lock();
            try {
                order.add("B");
            } finally {
                lock.unlock();
            }
        });
        t1.start();
        t2.start();
        RewindHooks.threadJoin(t1, "Order.java", 30);
        RewindHooks.threadJoin(t2, "Order.java", 31);
        return String.join("", order);
    }

    // ---- 1. Real JUnit 5 LauncherFactory multi-seed + single-seed resource leak parity ----

    private static final List<Long> J5_SEEDS_SEEN = new ArrayList<>();
    private static final Set<String> J5_INTERLEAVINGS = new HashSet<>();

    public static void invokeJ5Parity(String methodName) throws Exception {
        RewindScheduler sched = RewindScheduler.current();
        assertNotNull(sched);
        long seed = sched.getConfig().seed;
        if ("passExploresBothInterleavings".equals(methodName)) {
            J5_SEEDS_SEEN.add(seed);
            J5_INTERLEAVINGS.add(runTwoThreadOrderExercise());
        } else if ("failWhenRaceTrips".equals(methodName)) {
            J5_SEEDS_SEEN.add(seed);
            String seq = runTwoThreadOrderExercise();
            J5_INTERLEAVINGS.add(seq);
            if ("BA".equals(seq)) {
                throw new AssertionError("junit5-race-tripped-seed-" + seed);
            }
        } else if ("leakedExecutorSingleSeed".equals(methodName)) {
            RewindExecutor exec = new RewindExecutor(1, RewindHooks.defaultThreadFactory());
            assertEquals(42, exec.submit(() -> 42).get());
        } else {
            throw new IllegalArgumentException("Unknown parity method: " + methodName);
        }
    }

    private static Class<?> defineDynamicJUnit5ParityClass() {
        String binaryName = "dev.rewind.agent.DynamicJUnit5ParityTarget";
        String internalName = binaryName.replace('.', '/');
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES | ClassWriter.COMPUTE_MAXS);
        cw.visit(Opcodes.V11, Opcodes.ACC_PUBLIC, internalName, null, "java/lang/Object", null);

        AnnotationVisitor extAv = cw.visitAnnotation("Lorg/junit/jupiter/api/extension/ExtendWith;", true);
        AnnotationVisitor arrAv = extAv.visitArray("value");
        arrAv.visit(null, Type.getType(RewindExtension.class));
        arrAv.visitEnd();
        extAv.visitEnd();

        MethodVisitor init = cw.visitMethod(Opcodes.ACC_PUBLIC, "<init>", "()V", null, null);
        init.visitCode();
        init.visitVarInsn(Opcodes.ALOAD, 0);
        init.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/Object", "<init>", "()V", false);
        init.visitInsn(Opcodes.RETURN);
        init.visitMaxs(1, 1);
        init.visitEnd();

        for (String m : List.of("passExploresBothInterleavings", "failWhenRaceTrips", "leakedExecutorSingleSeed")) {
            MethodVisitor mv = cw.visitMethod(Opcodes.ACC_PUBLIC, m, "()V", null, new String[]{"java/lang/Exception"});
            AnnotationVisitor av = mv.visitAnnotation("Lorg/junit/jupiter/api/Test;", true);
            av.visitEnd();
            mv.visitCode();
            mv.visitLdcInsn(m);
            mv.visitMethodInsn(Opcodes.INVOKESTATIC,
                    "dev/rewind/agent/AtomicsAgentTest",
                    "invokeJ5Parity",
                    "(Ljava/lang/String;)V",
                    false);
            mv.visitInsn(Opcodes.RETURN);
            mv.visitMaxs(1, 1);
            mv.visitEnd();
        }
        cw.visitEnd();
        byte[] bytes = cw.toByteArray();
        return new ClassLoader(AtomicsAgentTest.class.getClassLoader()) {
            Class<?> define() {
                return defineClass(binaryName, bytes, 0, bytes.length);
            }
        }.define();
    }

    private static final Class<?> JUNIT5_PARITY_CLASS = defineDynamicJUnit5ParityClass();

    private static TestExecutionSummary runJUnit5Method(String methodName, List<Throwable> observedThrowables) {
        LauncherDiscoveryRequest req = LauncherDiscoveryRequestBuilder.request()
                .selectors(DiscoverySelectors.selectMethod(JUNIT5_PARITY_CLASS, methodName))
                .build();
        Launcher launcher = LauncherFactory.create();
        SummaryGeneratingListener summaryListener = new SummaryGeneratingListener();
        launcher.registerTestExecutionListeners(summaryListener, new TestExecutionListener() {
            @Override
            public void executionFinished(TestIdentifier testIdentifier, TestExecutionResult testExecutionResult) {
                if (testExecutionResult.getStatus() == TestExecutionResult.Status.FAILED
                        && testExecutionResult.getThrowable().isPresent()) {
                    observedThrowables.add(testExecutionResult.getThrowable().get());
                }
            }
        });
        launcher.execute(req);
        return summaryListener.getSummary();
    }

    @Test
    void junit5LauncherMultiSeedExploresInterleavingsStopsOnFailureAndReproduces(@TempDir Path dir) throws Exception {
        Map<String, String> prev = saveProps(
                "rewind.active", "rewind.storeDir", "rewind.seed", "rewind.seeds", "rewind.checkResourceLeaks");
        try {
            System.setProperty("rewind.active", "true");
            System.setProperty("rewind.storeDir", dir.toString());
            System.setProperty("rewind.seed", "0");
            System.setProperty("rewind.seeds", "16");
            System.clearProperty("rewind.checkResourceLeaks");

            // 1) Multi-seed passing run explores both AB and BA and writes events.jsonl + schedule.bin per seed
            J5_SEEDS_SEEN.clear();
            J5_INTERLEAVINGS.clear();
            List<Throwable> passThrowables = new ArrayList<>();
            TestExecutionSummary passSummary = runJUnit5Method("passExploresBothInterleavings", passThrowables);
            assertTrue(passThrowables.isEmpty(), "Unexpected failures: " + passThrowables);
            assertEquals(1L, passSummary.getTestsSucceededCount());
            assertEquals(0L, passSummary.getTotalFailureCount());
            assertEquals(16, J5_SEEDS_SEEN.size());
            assertEquals(Set.of("AB", "BA"), J5_INTERLEAVINGS);
            for (long s = 0L; s < 16L; s++) {
                Path seedDir = dir.resolve(JUNIT5_PARITY_CLASS.getName()
                        + "_passExploresBothInterleavings_seed" + s);
                assertTrue(Files.isRegularFile(seedDir.resolve("events.jsonl")), "Missing events.jsonl for seed " + s);
                assertTrue(Files.isRegularFile(seedDir.resolve("schedule.bin")), "Missing schedule.bin for seed " + s);
            }

            // 2) Multi-seed stops on first failing seed with zero ValidatingInvocation errors
            J5_SEEDS_SEEN.clear();
            J5_INTERLEAVINGS.clear();
            List<Throwable> failThrowables = new ArrayList<>();
            TestExecutionSummary failSummary = runJUnit5Method("failWhenRaceTrips", failThrowables);
            assertEquals(1L, failSummary.getTotalFailureCount());
            assertEquals(1, failThrowables.size());
            Throwable failure = failThrowables.get(0);
            assertFalse(failure.getClass().getName().contains("ValidatingInvocation"),
                    "Unexpected ValidatingInvocation error: " + failure);
            assertInstanceOf(AssertionError.class, failure);
            long failingSeed = J5_SEEDS_SEEN.get(J5_SEEDS_SEEN.size() - 1);
            assertEquals("junit5-race-tripped-seed-" + failingSeed, failure.getMessage());
            assertTrue(J5_SEEDS_SEEN.size() < 16,
                    "Expected early stop before 16 seeds, ran " + J5_SEEDS_SEEN.size());

            // 3) Reproduce exact failing seed in single-seed mode
            System.setProperty("rewind.seeds", "1");
            System.setProperty("rewind.seed", Long.toUnsignedString(failingSeed));
            Path reproDir = dir.resolve("repro");
            System.setProperty("rewind.storeDir", reproDir.toString());
            J5_SEEDS_SEEN.clear();
            List<Throwable> reproThrowables = new ArrayList<>();
            TestExecutionSummary reproSummary = runJUnit5Method("failWhenRaceTrips", reproThrowables);
            assertEquals(1L, reproSummary.getTotalFailureCount());
            assertEquals(List.of(failingSeed), J5_SEEDS_SEEN);
            assertEquals("junit5-race-tripped-seed-" + failingSeed, reproThrowables.get(0).getMessage());
            Path origEvents = dir.resolve(JUNIT5_PARITY_CLASS.getName()
                    + "_failWhenRaceTrips_seed" + failingSeed).resolve("events.jsonl");
            Path reproEvents = reproDir.resolve(JUNIT5_PARITY_CLASS.getName()
                    + "_failWhenRaceTrips_seed" + failingSeed).resolve("events.jsonl");
            assertEquals(Files.readString(origEvents), Files.readString(reproEvents));

            // 4) Single-seed RewindExtension fails when checkResourceLeaks=true catches unclosed executor
            System.setProperty("rewind.seeds", "1");
            System.setProperty("rewind.seed", "0");
            System.setProperty("rewind.checkResourceLeaks", "true");
            List<Throwable> leakThrowables = new ArrayList<>();
            TestExecutionSummary leakSummary = runJUnit5Method("leakedExecutorSingleSeed", leakThrowables);
            assertEquals(1L, leakSummary.getTotalFailureCount());
            assertEquals(1, leakThrowables.size());
            assertInstanceOf(AssertionError.class, leakThrowables.get(0));
            assertTrue(leakThrowables.get(0).getMessage().contains("[rewind:resource_leak]"),
                    "Expected [rewind:resource_leak] in: " + leakThrowables.get(0).getMessage());
        } finally {
            restoreProps(prev);
        }
    }

    // ---- 2. Real JUnit 4 JUnitCore multi-seed parity ----

    public static class JUnit4ParityTarget {
        static final List<Long> SEEDS_SEEN = new ArrayList<>();
        static final Set<String> INTERLEAVINGS = new HashSet<>();

        @Rule
        public final RewindJUnit4Rule rewind = new RewindJUnit4Rule();

        @org.junit.Test
        public void passExploresBothInterleavings() throws Exception {
            RewindScheduler sched = RewindScheduler.current();
            assertNotNull(sched);
            SEEDS_SEEN.add(sched.getConfig().seed);
            INTERLEAVINGS.add(runTwoThreadOrderExercise());
        }

        @org.junit.Test
        public void failWhenRaceTrips() throws Exception {
            RewindScheduler sched = RewindScheduler.current();
            assertNotNull(sched);
            long seed = sched.getConfig().seed;
            SEEDS_SEEN.add(seed);
            String seq = runTwoThreadOrderExercise();
            INTERLEAVINGS.add(seq);
            if ("BA".equals(seq)) {
                org.junit.Assert.fail("junit4-race-tripped-seed-" + seed);
            }
        }
    }

    @Test
    void junit4CoreMultiSeedExploresInterleavingsStopsOnFailureAndReproduces(@TempDir Path dir) throws Exception {
        Map<String, String> prev = saveProps("rewind.active", "rewind.storeDir", "rewind.seed", "rewind.seeds");
        try {
            System.setProperty("rewind.active", "true");
            System.setProperty("rewind.storeDir", dir.toString());
            System.setProperty("rewind.seed", "0");
            System.setProperty("rewind.seeds", "16");

            JUnitCore core = new JUnitCore();

            // 1) Multi-seed passing run explores both AB and BA and writes artifacts per seed
            JUnit4ParityTarget.SEEDS_SEEN.clear();
            JUnit4ParityTarget.INTERLEAVINGS.clear();
            Result passRes = core.run(Request.method(JUnit4ParityTarget.class, "passExploresBothInterleavings"));
            assertTrue(passRes.wasSuccessful());
            assertEquals(16, JUnit4ParityTarget.SEEDS_SEEN.size());
            assertEquals(Set.of("AB", "BA"), JUnit4ParityTarget.INTERLEAVINGS);
            for (long s = 0L; s < 16L; s++) {
                Path seedDir = dir.resolve(JUnit4ParityTarget.class.getName()
                        + "_passExploresBothInterleavings_seed" + s);
                assertTrue(Files.isRegularFile(seedDir.resolve("events.jsonl")));
                assertTrue(Files.isRegularFile(seedDir.resolve("schedule.bin")));
            }

            // 2) Stops on first failing seed
            JUnit4ParityTarget.SEEDS_SEEN.clear();
            JUnit4ParityTarget.INTERLEAVINGS.clear();
            Result failRes = core.run(Request.method(JUnit4ParityTarget.class, "failWhenRaceTrips"));
            assertFalse(failRes.wasSuccessful());
            assertEquals(1, failRes.getFailureCount());
            long failingSeed = JUnit4ParityTarget.SEEDS_SEEN.get(JUnit4ParityTarget.SEEDS_SEEN.size() - 1);
            assertEquals("junit4-race-tripped-seed-" + failingSeed,
                    failRes.getFailures().get(0).getMessage());
            assertTrue(JUnit4ParityTarget.SEEDS_SEEN.size() < 16);

            // 3) Reproduce exact failing seed deterministically
            System.setProperty("rewind.seeds", "1");
            System.setProperty("rewind.seed", Long.toUnsignedString(failingSeed));
            Path reproDir = dir.resolve("repro");
            System.setProperty("rewind.storeDir", reproDir.toString());
            JUnit4ParityTarget.SEEDS_SEEN.clear();
            Result reproRes = core.run(Request.method(JUnit4ParityTarget.class, "failWhenRaceTrips"));
            assertFalse(reproRes.wasSuccessful());
            assertEquals(List.of(failingSeed), JUnit4ParityTarget.SEEDS_SEEN);
            assertEquals("junit4-race-tripped-seed-" + failingSeed,
                    reproRes.getFailures().get(0).getMessage());
        } finally {
            restoreProps(prev);
        }
    }

    // ---- 3. ASM-transformed end-to-end tests ----

    @Test
    void transformedDetectRacesPositiveAndZeroFalsePositives(@TempDir Path dir) throws Exception {
        Class<?> target = loadTransformedTarget();

        SessionConfig posCfg = baseConfig(dir.resolve("asm-race-pos"), 1L);
        posCfg.detectRaces = true;
        SessionResult posRes = runSession(posCfg, () -> target.getMethod("raceOnField").invoke(null));
        assertEquals("pass", posRes.status);
        List<CanonicalEvent> races = eventsWithOp(posCfg.runDir, "diag.data_race");
        assertEquals(1, races.size());
        assertEquals("dev.rewind.testtarget.AtomicsTarget$DataBox#value", races.get(0).res);

        SessionConfig negCfg = baseConfig(dir.resolve("asm-race-neg"), 1L);
        negCfg.detectRaces = true;
        SessionResult negRes = runSession(negCfg, () -> target.getMethod("noRaceCases").invoke(null));
        assertEquals("pass", negRes.status);
        assertTrue(eventsWithOp(negCfg.runDir, "diag.data_race").isEmpty(),
                "Distinct objects, volatile fields, and synchronized accesses must have zero false positives");
    }

    @Test
    void transformedDetectLockCyclesPositiveAndGateProtectedZeroFalsePositives(@TempDir Path dir) throws Exception {
        Class<?> target = loadTransformedTarget();

        SessionConfig posCfg = baseConfig(dir.resolve("asm-cycle-pos"), 2L);
        posCfg.detectLockCycles = true;
        SessionResult posRes = runSession(posCfg, () -> target.getMethod("lockCycleMonitors").invoke(null));
        assertEquals("pass", posRes.status);
        List<CanonicalEvent> cycles = eventsWithOp(posCfg.runDir, "diag.lock_cycle");
        assertEquals(1, cycles.size());

        SessionConfig negCfg = baseConfig(dir.resolve("asm-cycle-neg"), 2L);
        negCfg.detectLockCycles = true;
        SessionResult negRes = runSession(negCfg, () -> target.getMethod("gateProtectedMonitors").invoke(null));
        assertEquals("pass", negRes.status);
        assertTrue(eventsWithOp(negCfg.runDir, "diag.lock_cycle").isEmpty());
    }

    @Test
    void transformedReflectiveExecutorsInterleavingReplayAndErrorHandling(@TempDir Path dir) throws Exception {
        Class<?> target = loadTransformedTarget();

        Set<String> orders = new HashSet<>();
        SessionConfig replaySourceCfg = null;
        SessionResult replaySourceRes = null;
        for (long seed = 0L; seed < 16L; seed++) {
            SessionConfig cfg = baseConfig(dir.resolve("asm-refl-" + seed), seed);
            List<String>[] resultHolder = new List[1];
            SessionResult res = runSession(cfg, () -> {
                @SuppressWarnings("unchecked")
                List<String> out = (List<String>) target.getMethod("reflectiveExecutorsAndInterleaving").invoke(null);
                resultHolder[0] = out;
            });
            assertEquals("pass", res.status);
            List<String> out = resultHolder[0];
            assertEquals(6, out.size());
            for (int i = 0; i < 5; i++) {
                assertTrue(out.get(i).startsWith("dev.rewind.rt."),
                        "Expected Rewind pool class, got " + out.get(i));
            }
            orders.add(out.get(5));
            if (replaySourceCfg == null) {
                replaySourceCfg = cfg;
                replaySourceRes = res;
            }
        }
        assertEquals(Set.of("AB", "BA"), orders);

        // Mode.REPLAY reproduces exact steps and eventHash
        SessionConfig replayCfg = replayConfig(dir.resolve("asm-refl-replay"), replaySourceCfg, replaySourceCfg.runDir);
        List<String>[] replayHolder = new List[1];
        SessionResult replayRes = runSession(replayCfg, () -> {
            @SuppressWarnings("unchecked")
            List<String> out = (List<String>) target.getMethod("reflectiveExecutorsAndInterleaving").invoke(null);
            replayHolder[0] = out;
        });
        assertEquals("pass", replayRes.status);
        assertEquals(replaySourceRes.steps, replayRes.steps);
        assertEquals(replaySourceRes.eventHash, replayRes.eventHash);

        // Reflective error handling inside active session
        SessionConfig errCfg = baseConfig(dir.resolve("asm-refl-err"), 7L);
        SessionResult errRes = runSession(errCfg, () -> {
            InvocationTargetException wrongArg = assertThrows(InvocationTargetException.class,
                    () -> target.getMethod("reflectiveInvokeWrongArgType").invoke(null));
            assertInstanceOf(IllegalArgumentException.class, wrongArg.getCause());

            InvocationTargetException badCount = assertThrows(InvocationTargetException.class,
                    () -> target.getMethod("reflectiveInvokeInvalidThreadCount").invoke(null));
            assertInstanceOf(InvocationTargetException.class, badCount.getCause());
            assertInstanceOf(IllegalArgumentException.class, badCount.getCause().getCause());
        });
        assertEquals("pass", errRes.status);
    }

    @Test
    void transformedSegmentLockHashCodeReplayMatchesAcrossSessions(@TempDir Path dir) throws Exception {
        Class<?> target = loadTransformedTarget();

        SessionConfig cfg1 = baseConfig(dir.resolve("asm-hash-1"), 42L);
        @SuppressWarnings("unchecked")
        List<Integer>[] h1 = new List[1];
        SessionResult r1 = runSession(cfg1, () -> h1[0] = (List<Integer>) target.getMethod("segmentLockHashReplay").invoke(null));
        assertEquals("pass", r1.status);

        SessionConfig cfg2 = baseConfig(dir.resolve("asm-hash-2"), 42L);
        @SuppressWarnings("unchecked")
        List<Integer>[] h2 = new List[1];
        SessionResult r2 = runSession(cfg2, () -> h2[0] = (List<Integer>) target.getMethod("segmentLockHashReplay").invoke(null));
        assertEquals("pass", r2.status);

        SessionConfig replayCfg = replayConfig(dir.resolve("asm-hash-replay"), cfg1, cfg1.runDir);
        @SuppressWarnings("unchecked")
        List<Integer>[] h3 = new List[1];
        SessionResult r3 = runSession(replayCfg, () -> h3[0] = (List<Integer>) target.getMethod("segmentLockHashReplay").invoke(null));
        assertEquals("pass", r3.status);

        assertEquals(h1[0], h2[0]);
        assertEquals(h1[0], h3[0]);
        assertEquals(r1.eventHash, r2.eventHash);
        assertEquals(r1.eventHash, r3.eventHash);
    }

    @Test
    void transformedCheckResourceLeaksCatchesWorkerThreadLocalLeakAndAllowsCleanRemove(@TempDir Path dir) throws Exception {
        Class<?> target = loadTransformedTarget();

        SessionConfig leakCfg = baseConfig(dir.resolve("asm-tl-leak"), 5L);
        leakCfg.checkResourceLeaks = true;
        SessionResult leakRes = runSession(leakCfg,
                () -> target.getMethod("workerThreadLocalAccess", boolean.class).invoke(null, false));
        assertEquals("fail", leakRes.status);
        assertNotNull(leakRes.failure);
        assertEquals("resource_leak", leakRes.failure.kind);
        assertTrue(eventsWithOp(leakCfg.runDir, "diag.resource_leak")
                .stream().anyMatch(e -> "thread_local".equals(e.res)));

        SessionConfig cleanCfg = baseConfig(dir.resolve("asm-tl-clean"), 5L);
        cleanCfg.checkResourceLeaks = true;
        SessionResult cleanRes = runSession(cleanCfg,
                () -> target.getMethod("workerThreadLocalAccess", boolean.class).invoke(null, true));
        assertEquals("pass", cleanRes.status);
        assertTrue(eventsWithOp(cleanCfg.runDir, "diag.resource_leak").isEmpty());
    }

    @Test
    void transformedSeedEntropyProducesIdenticalValuesAcrossSameSeedRuns(@TempDir Path dir) throws Exception {
        Class<?> target = loadTransformedTarget();

        SessionConfig cfg1 = baseConfig(dir.resolve("asm-ent-1"), 77L);
        cfg1.seedEntropy = true;
        @SuppressWarnings("unchecked")
        List<String>[] e1 = new List[1];
        SessionResult r1 = runSession(cfg1, () -> e1[0] = (List<String>) target.getMethod("seededEntropyCalls").invoke(null));
        assertEquals("pass", r1.status);

        SessionConfig cfg2 = baseConfig(dir.resolve("asm-ent-2"), 77L);
        cfg2.seedEntropy = true;
        @SuppressWarnings("unchecked")
        List<String>[] e2 = new List[1];
        SessionResult r2 = runSession(cfg2, () -> e2[0] = (List<String>) target.getMethod("seededEntropyCalls").invoke(null));
        assertEquals("pass", r2.status);

        assertEquals(e1[0], e2[0]);
        assertEquals(r1.eventHash, r2.eventHash);

        SessionConfig diffCfg = baseConfig(dir.resolve("asm-ent-diff"), 78L);
        diffCfg.seedEntropy = true;
        @SuppressWarnings("unchecked")
        List<String>[] eDiff = new List[1];
        SessionResult rDiff = runSession(diffCfg, () -> eDiff[0] = (List<String>) target.getMethod("seededEntropyCalls").invoke(null));
        assertEquals("pass", rDiff.status);
        assertNotEquals(e1[0], eDiff[0]);
    }
}
