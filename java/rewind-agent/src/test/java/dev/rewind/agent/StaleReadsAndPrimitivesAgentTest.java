package dev.rewind.agent;

import dev.rewind.rt.EventLog;
import dev.rewind.rt.EventLog.CanonicalEvent;
import dev.rewind.rt.EventLog.EventKind;
import dev.rewind.rt.RewindCountDownLatch;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindScheduler.Mode;
import dev.rewind.rt.RewindScheduler.SessionConfig;
import dev.rewind.rt.RewindScheduler.SessionResult;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.FieldVisitor;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;

import java.io.InputStream;
import java.lang.reflect.InvocationTargetException;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.HashSet;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.Flow;
import java.util.concurrent.atomic.AtomicBoolean;

import static org.junit.jupiter.api.Assertions.*;

public class StaleReadsAndPrimitivesAgentTest {

    private static final String TARGET_NAME = "dev.rewind.testtarget.StaleReadsTarget";
    private static final String VTHREAD_TARGET_NAME = "dev.rewind.testtarget.VirtualThreadPubTarget";

    private static Class<?> loadTransformedStaleTarget(String granularity, String staleProp) throws Exception {
        Map<String, String> prev = saveProps("rewind.granularity", "rewind.staleReads");
        try {
            System.setProperty("rewind.granularity", granularity);
            if (staleProp == null) {
                System.clearProperty("rewind.staleReads");
            } else {
                System.setProperty("rewind.staleReads", staleProp);
            }
            RewindClassTransformer transformer = new RewindClassTransformer();
            ClassLoader parent = StaleReadsAndPrimitivesAgentTest.class.getClassLoader();
            ClassLoader loader = new ClassLoader(parent) {
                @Override
                protected Class<?> loadClass(String name, boolean resolve) throws ClassNotFoundException {
                    if (name.startsWith(TARGET_NAME)) {
                        Class<?> existing = findLoadedClass(name);
                        if (existing != null) {
                            return existing;
                        }
                        String internal = name.replace('.', '/');
                        try (InputStream in = parent.getResourceAsStream(internal + ".class")) {
                            if (in == null) {
                                throw new ClassNotFoundException(name);
                            }
                            byte[] raw = in.readAllBytes();
                            byte[] transformed = transformer.transform(null, parent, internal, null, null, raw);
                            assertNotNull(transformed, "Transformer must instrument " + name);
                            Class<?> cls = defineClass(name, transformed, 0, transformed.length);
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
            };
            return Class.forName(TARGET_NAME, true, loader);
        } finally {
            restoreProps(prev);
        }
    }

    private static Object invokeStatic(Class<?> target, String methodName, Class<?>[] types, Object... args)
            throws Throwable {
        try {
            return target.getMethod(methodName, types).invoke(null, args);
        } catch (InvocationTargetException e) {
            throw e.getCause();
        }
    }

    @FunctionalInterface
    private interface SessionAction {
        void run() throws Throwable;
    }

    private static SessionConfig baseConfig(Path runDir, long seed, boolean staleReads) {
        SessionConfig cfg = new SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = seed;
        cfg.staleReads = staleReads;
        return cfg;
    }

    private static SessionConfig replayConfig(Path replayDir, SessionConfig orig, Path origDir) {
        SessionConfig cfg = new SessionConfig();
        cfg.runDir = replayDir;
        cfg.mode = Mode.REPLAY;
        cfg.seed = orig.seed;
        cfg.strategy = orig.strategy;
        cfg.depth = orig.depth;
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

    private static List<CanonicalEvent> staleReadEvents(Path runDir) throws Exception {
        List<CanonicalEvent> out = new ArrayList<>();
        for (CanonicalEvent ev : EventLog.readAll(runDir.resolve("events.jsonl"))) {
            if (ev.kind == EventKind.STEP && "chaos.stale_read".equals(ev.op)) {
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

    // ---- 1. Detection (full & sync+staleReads) + Replay Determinism ----

    @Test
    void detectsStaleReadsAcrossAllPrimitiveAndReferenceFieldsInFullAndSyncModes(@TempDir Path dir) throws Throwable {
        verifyStaleReadDetection(dir.resolve("full"), loadTransformedStaleTarget("full", "true"), "full");
        verifyStaleReadDetection(dir.resolve("sync"), loadTransformedStaleTarget("sync", "true"), "sync");
    }

    private void verifyStaleReadDetection(Path rootDir, Class<?> target, String label) throws Throwable {
        SessionConfig cfg1 = baseConfig(rootDir.resolve("run1"), 17L, true);
        String[] trace1 = new String[1];
        SessionResult res1 = runSession(cfg1, () ->
                trace1[0] = (String) invokeStatic(target, "runRacyWritesAndReads", new Class<?>[0]));
        assertEquals("pass", res1.status, label + " run1 status");

        SessionConfig cfg2 = baseConfig(rootDir.resolve("run2"), 17L, true);
        String[] trace2 = new String[1];
        SessionResult res2 = runSession(cfg2, () ->
                trace2[0] = (String) invokeStatic(target, "runRacyWritesAndReads", new Class<?>[0]));
        assertEquals("pass", res2.status, label + " run2 status");

        SessionConfig cfgRep = replayConfig(rootDir.resolve("replay"), cfg1, cfg1.runDir);
        String[] traceRep = new String[1];
        SessionResult resRep = runSession(cfgRep, () ->
                traceRep[0] = (String) invokeStatic(target, "runRacyWritesAndReads", new Class<?>[0]));
        assertEquals("pass", resRep.status, label + " replay status");

        // Exact replay determinism on both observed values and eventHash
        assertEquals(trace1[0], trace2[0], label + " run1 vs run2 observed values");
        assertEquals(trace1[0], traceRep[0], label + " run1 vs replay observed values");
        assertEquals(res1.eventHash, res2.eventHash, label + " run1 vs run2 eventHash");
        assertEquals(res1.eventHash, resRep.eventHash, label + " run1 vs replay eventHash");

        // Must emit chaos.stale_read STEP events and observe previous values for every racy field
        List<CanonicalEvent> staleEvs = staleReadEvents(cfg1.runDir);
        assertFalse(staleEvs.isEmpty(), label + " expected chaos.stale_read events");

        Set<String> staleFields = new HashSet<>();
        for (CanonicalEvent ev : staleEvs) {
            staleFields.add(ev.res);
        }
        String targetResPrefix = TARGET_NAME + "#";
        assertTrue(staleFields.contains(targetResPrefix + "intVal"), label + " intVal stale read: " + staleFields);
        assertTrue(staleFields.contains(targetResPrefix + "longVal"), label + " longVal stale read: " + staleFields);
        assertTrue(staleFields.contains(targetResPrefix + "boolVal"), label + " boolVal stale read: " + staleFields);
        assertTrue(staleFields.contains(targetResPrefix + "doubleVal"), label + " doubleVal stale read: " + staleFields);
        assertTrue(staleFields.contains(targetResPrefix + "strVal"), label + " strVal stale read: " + staleFields);
        assertTrue(staleFields.contains(targetResPrefix + "staticVal"), label + " staticVal stale read: " + staleFields);

        // Verify previous values actually showed up in the returned trace
        assertTrue(trace1[0].contains("0,"), label + " expected stale int=0 in trace");
        assertTrue(trace1[0].contains(",false,"), label + " expected stale bool=false in trace");
        assertTrue(trace1[0].contains(",init,"), label + " expected stale str=\"init\" in trace");
    }

    // ---- 2. Zero False Positives on Properly Synchronized HB Chains ----

    @Test
    void zeroFalsePositivesForHappensBeforeSynchronizedReadsAcrossSeeds(@TempDir Path dir) throws Throwable {
        Class<?> fullTarget = loadTransformedStaleTarget("full", "true");
        Class<?> syncTarget = loadTransformedStaleTarget("sync", "true");

        for (long seed = 0; seed < 10; seed++) {
            assertNoFalsePositives(dir.resolve("full-" + seed), fullTarget, seed, "full");
            assertNoFalsePositives(dir.resolve("sync-" + seed), syncTarget, seed, "sync");
        }
    }

    private void assertNoFalsePositives(Path runDir, Class<?> target, long seed, String label) throws Exception {
        SessionConfig cfg = baseConfig(runDir, seed, true);
        SessionResult res = runSession(cfg, () ->
                invokeStatic(target, "runProperlySynchronizedSuite", new Class<?>[0]));
        assertEquals("pass", res.status,
                label + " seed=" + seed + " failed: " + (res.failure != null ? res.failure.message : ""));
        List<CanonicalEvent> staleEvs = staleReadEvents(runDir);
        assertTrue(staleEvs.isEmpty(),
                label + " seed=" + seed + " produced unexpected stale reads: " + staleEvs);
    }

    // ---- 3. Zero Overhead When Disabled ----

    @Test
    void disabledStaleReadsKeepsFlagFalseAndEmitsZeroStaleReadEvents(@TempDir Path dir) throws Throwable {
        Class<?> target = loadTransformedStaleTarget("full", null);
        assertFalse(RewindHooks.STALE_READS_ACTIVE);

        SessionConfig cfg = baseConfig(dir.resolve("disabled"), 17L, false);
        boolean[] activeInsideSession = {true};
        SessionResult res = runSession(cfg, () -> {
            activeInsideSession[0] = RewindHooks.STALE_READS_ACTIVE;
            invokeStatic(target, "runRacyWritesAndReads", new Class<?>[0]);
        });
        assertEquals("pass", res.status);
        assertFalse(activeInsideSession[0], "STALE_READS_ACTIVE must be false when disabled");
        assertFalse(RewindHooks.STALE_READS_ACTIVE);
        assertTrue(staleReadEvents(cfg.runDir).isEmpty(), "Expected 0 chaos.stale_read events when disabled");
    }

    // ---- 4. End-to-End Bytecode Primitives Replay: LazyCleaner & StartVirtualThread + SubmissionPublisher ----

    @Test
    void lazyCleanerReferenceQueueDaemonReplaysWithoutUnmanagedBlocking(@TempDir Path dir) throws Throwable {
        Class<?> target = loadTransformedStaleTarget("full", null);

        SessionConfig run1Cfg = baseConfig(dir.resolve("lc-run1"), 55L, false);
        boolean[] ok1 = {false};
        SessionResult r1 = runSession(run1Cfg, () ->
                ok1[0] = (Boolean) invokeStatic(target, "runLazyCleaner", new Class<?>[0]));
        assertEquals("pass", r1.status);
        assertTrue(ok1[0]);

        SessionConfig run2Cfg = baseConfig(dir.resolve("lc-run2"), 55L, false);
        boolean[] ok2 = {false};
        SessionResult r2 = runSession(run2Cfg, () ->
                ok2[0] = (Boolean) invokeStatic(target, "runLazyCleaner", new Class<?>[0]));
        assertEquals("pass", r2.status);
        assertTrue(ok2[0]);

        SessionConfig repCfg = replayConfig(dir.resolve("lc-replay"), run1Cfg, run1Cfg.runDir);
        boolean[] okRep = {false};
        SessionResult rep = runSession(repCfg, () ->
                okRep[0] = (Boolean) invokeStatic(target, "runLazyCleaner", new Class<?>[0]));
        assertEquals("pass", rep.status);
        assertTrue(okRep[0]);

        assertEquals(r1.eventHash, r2.eventHash);
        assertEquals(r1.eventHash, rep.eventHash);

        for (CanonicalEvent ev : EventLog.readAll(run1Cfg.runDir.resolve("events.jsonl"))) {
            assertNotEquals("unmanaged_blocking", ev.op, "Unexpected unmanaged_blocking event");
        }
    }

    @Test
    void virtualThreadAndSubmissionPublisherTransformedFromV21BytesReplayDeterministically(@TempDir Path dir)
            throws Throwable {
        RewindClassTransformer transformer = new RewindClassTransformer();
        String internalName = VTHREAD_TARGET_NAME.replace('.', '/');

        // Verify RewindClassTransformer transforms ASM V21 class bytes cleanly
        byte[] rawV21 = generateVirtualThreadPubTargetBytes(Opcodes.V21, internalName);
        byte[] transformedV21 = transformer.transform(
                null,
                StaleReadsAndPrimitivesAgentTest.class.getClassLoader(),
                internalName,
                null,
                null,
                rawV21
        );
        assertNotNull(transformedV21, "Transformer must instrument V21 class bytes");

        // Load V21 bytes directly on JDK 21+, or equivalent V17 classfile version on JDK 17 runtime
        byte[] loadableBytes;
        if (Runtime.version().feature() >= 21) {
            loadableBytes = transformedV21;
        } else {
            byte[] rawV17 = generateVirtualThreadPubTargetBytes(Opcodes.V17, internalName);
            loadableBytes = transformer.transform(
                    null,
                    StaleReadsAndPrimitivesAgentTest.class.getClassLoader(),
                    internalName,
                    null,
                    null,
                    rawV17
            );
            assertNotNull(loadableBytes);
        }

        ClassLoader parent = StaleReadsAndPrimitivesAgentTest.class.getClassLoader();
        ClassLoader loader = new ClassLoader(parent) {
            @Override
            protected Class<?> loadClass(String name, boolean resolve) throws ClassNotFoundException {
                if (VTHREAD_TARGET_NAME.equals(name)) {
                    Class<?> existing = findLoadedClass(name);
                    if (existing != null) {
                        return existing;
                    }
                    Class<?> cls = defineClass(name, loadableBytes, 0, loadableBytes.length);
                    if (resolve) {
                        resolveClass(cls);
                    }
                    return cls;
                }
                return super.loadClass(name, resolve);
            }
        };
        Class<?> vtTarget = Class.forName(VTHREAD_TARGET_NAME, true, loader);

        SessionAction workload = () -> {
            AtomicBoolean ranOnRewindThread = new AtomicBoolean(false);
            List<String> received = new ArrayList<>();
            RewindCountDownLatch doneLatch = new RewindCountDownLatch(1);

            Flow.Subscriber<String> subscriber = new Flow.Subscriber<>() {
                private Flow.Subscription subscription;

                @Override
                public void onSubscribe(Flow.Subscription s) {
                    this.subscription = s;
                    s.request(10);
                }

                @Override
                public void onNext(String item) {
                    received.add(item);
                }

                @Override
                public void onError(Throwable throwable) {
                    doneLatch.countDown();
                    throw new RuntimeException(throwable);
                }

                @Override
                public void onComplete() {
                    doneLatch.countDown();
                }
            };

            invokeStatic(
                    vtTarget,
                    "execute",
                    new Class<?>[]{AtomicBoolean.class, Flow.Subscriber.class},
                    ranOnRewindThread,
                    subscriber
            );
            doneLatch.await();

            assertTrue(ranOnRewindThread.get(), "Thread.startVirtualThread must execute on RewindThread");
            assertEquals(List.of("alpha", "beta"), received);
        };

        SessionConfig cfg1 = baseConfig(dir.resolve("vt-run1"), 88L, false);
        SessionResult r1 = runSession(cfg1, workload);
        assertEquals("pass", r1.status);

        SessionConfig cfg2 = baseConfig(dir.resolve("vt-run2"), 88L, false);
        SessionResult r2 = runSession(cfg2, workload);
        assertEquals("pass", r2.status);

        SessionConfig repCfg = replayConfig(dir.resolve("vt-replay"), cfg1, cfg1.runDir);
        SessionResult rep = runSession(repCfg, workload);
        assertEquals("pass", rep.status);

        assertEquals(r1.eventHash, r2.eventHash);
        assertEquals(r1.eventHash, rep.eventHash);
    }

    /**
     * Generates bytecode for:
     * <pre>
     * public class VirtualThreadPubTarget implements Runnable {
     *     private final AtomicBoolean ranOnRewindThread;
     *     private final Flow.Subscriber subscriber;
     *     public VirtualThreadPubTarget(AtomicBoolean a, Flow.Subscriber s) { ... }
     *     public void run() {
     *         ranOnRewindThread.set("dev.rewind.rt.RewindThread".equals(Thread.currentThread().getClass().getName()));
     *         SubmissionPublisher pub = new SubmissionPublisher();
     *         pub.subscribe(subscriber);
     *         pub.submit("alpha");
     *         pub.submit("beta");
     *         pub.close();
     *     }
     *     public static void execute(AtomicBoolean a, Flow.Subscriber s) throws InterruptedException {
     *         Thread vt = Thread.startVirtualThread(new VirtualThreadPubTarget(a, s));
     *         vt.join();
     *     }
     * }
     * </pre>
     */
    private static byte[] generateVirtualThreadPubTargetBytes(int classVersion, String internalName) {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(
                classVersion,
                Opcodes.ACC_PUBLIC | Opcodes.ACC_SUPER,
                internalName,
                null,
                "java/lang/Object",
                new String[]{"java/lang/Runnable"}
        );

        FieldVisitor fv1 = cw.visitField(
                Opcodes.ACC_PRIVATE | Opcodes.ACC_FINAL,
                "ranOnRewindThread",
                "Ljava/util/concurrent/atomic/AtomicBoolean;",
                null,
                null
        );
        fv1.visitEnd();

        FieldVisitor fv2 = cw.visitField(
                Opcodes.ACC_PRIVATE | Opcodes.ACC_FINAL,
                "subscriber",
                "Ljava/util/concurrent/Flow$Subscriber;",
                null,
                null
        );
        fv2.visitEnd();

        // <init>(AtomicBoolean, Flow.Subscriber)
        MethodVisitor init = cw.visitMethod(
                Opcodes.ACC_PUBLIC,
                "<init>",
                "(Ljava/util/concurrent/atomic/AtomicBoolean;Ljava/util/concurrent/Flow$Subscriber;)V",
                null,
                null
        );
        init.visitCode();
        init.visitVarInsn(Opcodes.ALOAD, 0);
        init.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/Object", "<init>", "()V", false);
        init.visitVarInsn(Opcodes.ALOAD, 0);
        init.visitVarInsn(Opcodes.ALOAD, 1);
        init.visitFieldInsn(Opcodes.PUTFIELD, internalName, "ranOnRewindThread", "Ljava/util/concurrent/atomic/AtomicBoolean;");
        init.visitVarInsn(Opcodes.ALOAD, 0);
        init.visitVarInsn(Opcodes.ALOAD, 2);
        init.visitFieldInsn(Opcodes.PUTFIELD, internalName, "subscriber", "Ljava/util/concurrent/Flow$Subscriber;");
        init.visitInsn(Opcodes.RETURN);
        init.visitMaxs(0, 0);
        init.visitEnd();

        // run()
        MethodVisitor run = cw.visitMethod(Opcodes.ACC_PUBLIC, "run", "()V", null, null);
        run.visitCode();
        run.visitVarInsn(Opcodes.ALOAD, 0);
        run.visitFieldInsn(Opcodes.GETFIELD, internalName, "ranOnRewindThread", "Ljava/util/concurrent/atomic/AtomicBoolean;");
        run.visitLdcInsn("dev.rewind.rt.RewindThread");
        run.visitMethodInsn(Opcodes.INVOKESTATIC, "java/lang/Thread", "currentThread", "()Ljava/lang/Thread;", false);
        run.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/Object", "getClass", "()Ljava/lang/Class;", false);
        run.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/Class", "getName", "()Ljava/lang/String;", false);
        run.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/String", "equals", "(Ljava/lang/Object;)Z", false);
        run.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/util/concurrent/atomic/AtomicBoolean", "set", "(Z)V", false);

        run.visitTypeInsn(Opcodes.NEW, "java/util/concurrent/SubmissionPublisher");
        run.visitInsn(Opcodes.DUP);
        run.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/util/concurrent/SubmissionPublisher", "<init>", "()V", false);
        run.visitVarInsn(Opcodes.ASTORE, 1);

        run.visitVarInsn(Opcodes.ALOAD, 1);
        run.visitVarInsn(Opcodes.ALOAD, 0);
        run.visitFieldInsn(Opcodes.GETFIELD, internalName, "subscriber", "Ljava/util/concurrent/Flow$Subscriber;");
        run.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/util/concurrent/SubmissionPublisher", "subscribe",
                "(Ljava/util/concurrent/Flow$Subscriber;)V", false);

        run.visitVarInsn(Opcodes.ALOAD, 1);
        run.visitLdcInsn("alpha");
        run.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/util/concurrent/SubmissionPublisher", "submit",
                "(Ljava/lang/Object;)I", false);
        run.visitInsn(Opcodes.POP);

        run.visitVarInsn(Opcodes.ALOAD, 1);
        run.visitLdcInsn("beta");
        run.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/util/concurrent/SubmissionPublisher", "submit",
                "(Ljava/lang/Object;)I", false);
        run.visitInsn(Opcodes.POP);

        run.visitVarInsn(Opcodes.ALOAD, 1);
        run.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/util/concurrent/SubmissionPublisher", "close", "()V", false);
        run.visitInsn(Opcodes.RETURN);
        run.visitMaxs(0, 0);
        run.visitEnd();

        // execute(AtomicBoolean, Flow.Subscriber)
        MethodVisitor exec = cw.visitMethod(
                Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "execute",
                "(Ljava/util/concurrent/atomic/AtomicBoolean;Ljava/util/concurrent/Flow$Subscriber;)V",
                null,
                new String[]{"java/lang/InterruptedException"}
        );
        exec.visitCode();
        exec.visitTypeInsn(Opcodes.NEW, internalName);
        exec.visitInsn(Opcodes.DUP);
        exec.visitVarInsn(Opcodes.ALOAD, 0);
        exec.visitVarInsn(Opcodes.ALOAD, 1);
        exec.visitMethodInsn(
                Opcodes.INVOKESPECIAL,
                internalName,
                "<init>",
                "(Ljava/util/concurrent/atomic/AtomicBoolean;Ljava/util/concurrent/Flow$Subscriber;)V",
                false
        );
        exec.visitMethodInsn(
                Opcodes.INVOKESTATIC,
                "java/lang/Thread",
                "startVirtualThread",
                "(Ljava/lang/Runnable;)Ljava/lang/Thread;",
                false
        );
        exec.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/Thread", "join", "()V", false);
        exec.visitInsn(Opcodes.RETURN);
        exec.visitMaxs(0, 0);
        exec.visitEnd();

        cw.visitEnd();
        return cw.toByteArray();
    }
}
