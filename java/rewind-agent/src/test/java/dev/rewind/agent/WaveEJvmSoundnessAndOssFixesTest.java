package dev.rewind.agent;

import dev.rewind.rt.EventLog;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindReentrantLock;
import dev.rewind.rt.RewindScheduledThreadPoolExecutor;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindSocket;
import dev.rewind.rt.RewindThread;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;
import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.ConstantDynamic;
import org.objectweb.asm.Handle;
import org.objectweb.asm.Label;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;
import org.objectweb.asm.tree.AbstractInsnNode;
import org.objectweb.asm.tree.ClassNode;
import org.objectweb.asm.tree.MethodInsnNode;
import org.objectweb.asm.tree.MethodNode;

import java.io.BufferedOutputStream;
import java.io.ByteArrayInputStream;
import java.io.ByteArrayOutputStream;
import java.io.Closeable;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.io.UncheckedIOException;
import java.lang.reflect.Constructor;
import java.lang.reflect.Field;
import java.lang.reflect.Method;
import java.net.InetAddress;
import java.net.InetSocketAddress;
import java.net.Socket;
import java.net.SocketAddress;
import java.nio.ByteBuffer;
import java.nio.channels.SelectionKey;
import java.nio.channels.Selector;
import java.nio.channels.ServerSocketChannel;
import java.nio.channels.SocketChannel;
import java.nio.file.Files;
import java.nio.file.Path;
import java.security.CodeSource;
import java.security.ProtectionDomain;
import java.security.cert.Certificate;
import java.time.Clock;
import java.time.Duration;
import java.time.Instant;
import java.util.ArrayList;
import java.util.Collections;
import java.util.HashMap;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Optional;
import java.util.Set;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.Future;
import java.util.concurrent.ScheduledFuture;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.locks.Condition;
import java.util.concurrent.locks.ReentrantLock;
import java.util.jar.Attributes;
import java.util.jar.JarEntry;
import java.util.jar.JarOutputStream;
import java.util.jar.Manifest;

import static org.junit.jupiter.api.Assertions.*;
import static org.objectweb.asm.Opcodes.*;

/**
 * Executable validation tests for Wave E JVM agent and runtime soundness/OSS fixes.
 */
@Timeout(60)
public class WaveEJvmSoundnessAndOssFixesTest {

    private static final String HOOKS = "dev/rewind/rt/RewindHooks";

    @FunctionalInterface
    private interface SessionBody {
        void run(RewindScheduler sched) throws Throwable;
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
    ) throws Exception {
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            body.run(sched);
        } catch (Throwable t) {
            err = t;
        }
        return sched.endSession(err);
    }

    private static String describe(RewindScheduler.SessionResult r) {
        return r.status + " steps=" + r.steps
                + (r.failure != null ? " failure=" + r.failure.kind + ": " + r.failure.message : "");
    }

    private static long countEventsWithOp(Path eventsPath, String op) throws IOException {
        assertTrue(Files.isRegularFile(eventsPath), "expected events.jsonl at " + eventsPath);
        long count = 0L;
        for (EventLog.CanonicalEvent ev : EventLog.readAll(eventsPath)) {
            if (op.equals(ev.op)) {
                count++;
            }
        }
        return count;
    }

    private static ClassNode parseClass(byte[] bytes) {
        ClassNode cn = new ClassNode(Opcodes.ASM9);
        new ClassReader(bytes).accept(cn, 0);
        return cn;
    }

    private static int findMethodInsnOrdinal(ClassNode cn, String methodName, String targetCalleeName) {
        for (MethodNode m : cn.methods) {
            if (!methodName.equals(m.name)) {
                continue;
            }
            int ord = 0;
            for (AbstractInsnNode insn = m.instructions.getFirst(); insn != null; insn = insn.getNext()) {
                if (insn.getOpcode() >= 0) {
                    if (insn instanceof MethodInsnNode
                            && targetCalleeName.equals(((MethodInsnNode) insn).name)) {
                        return ord;
                    }
                    ord++;
                }
            }
        }
        fail("Missing call to " + targetCalleeName + " in " + cn.name + "." + methodName);
        return -1;
    }

    private static int findOpcodeOrdinal(ClassNode cn, String methodName, int opcode) {
        for (MethodNode m : cn.methods) {
            if (!methodName.equals(m.name)) {
                continue;
            }
            int ord = 0;
            for (AbstractInsnNode insn = m.instructions.getFirst(); insn != null; insn = insn.getNext()) {
                if (insn.getOpcode() >= 0) {
                    if (insn.getOpcode() == opcode) {
                        return ord;
                    }
                    ord++;
                }
            }
        }
        fail("Missing opcode " + opcode + " in " + cn.name + "." + methodName);
        return -1;
    }

    private static Map<String, Integer> countHookCalls(ClassNode cn) {
        Map<String, Integer> counts = new HashMap<>();
        for (MethodNode m : cn.methods) {
            for (AbstractInsnNode insn = m.instructions.getFirst(); insn != null; insn = insn.getNext()) {
                if (insn instanceof MethodInsnNode) {
                    MethodInsnNode min = (MethodInsnNode) insn;
                    if (HOOKS.equals(min.owner)) {
                        counts.merge(min.name, 1, Integer::sum);
                    }
                }
            }
        }
        return counts;
    }

    private static RewindClassTransformer newTransformer() {
        return new RewindClassTransformer(Collections.<String>emptySet(), "", "");
    }

    private static void closeQuietly(Closeable c) {
        if (c != null) {
            try {
                c.close();
            } catch (IOException ignored) {
            }
        }
    }

    private static byte[] simpleClass(String internalName, String fieldName) {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        cw.visit(V1_8, ACC_PUBLIC, internalName, null, "java/lang/Object", null);
        cw.visitField(ACC_PUBLIC, fieldName, "I", null, null).visitEnd();
        MethodVisitor mv = cw.visitMethod(ACC_PUBLIC, "<init>", "()V", null, null);
        mv.visitCode();
        mv.visitVarInsn(ALOAD, 0);
        mv.visitMethodInsn(INVOKESPECIAL, "java/lang/Object", "<init>", "()V", false);
        mv.visitInsn(RETURN);
        mv.visitMaxs(0, 0);
        mv.visitEnd();
        cw.visitEnd();
        return cw.toByteArray();
    }

    private static void writeJar(Path jar, Map<String, byte[]> entries) throws IOException {
        Manifest mf = new Manifest();
        mf.getMainAttributes().put(Attributes.Name.MANIFEST_VERSION, "1.0");
        try (JarOutputStream jos = new JarOutputStream(
                new BufferedOutputStream(Files.newOutputStream(jar)), mf)) {
            for (Map.Entry<String, byte[]> e : entries.entrySet()) {
                JarEntry je = new JarEntry(e.getKey());
                je.setTime(0L);
                jos.putNextEntry(je);
                jos.write(e.getValue());
                jos.closeEntry();
            }
        }
    }

    private static ProtectionDomain domainFor(Path jar) throws Exception {
        return new ProtectionDomain(new CodeSource(jar.toUri().toURL(), (Certificate[]) null), null);
    }

    // ---- 1. SCHED-01: asymmetric single-line RMW race with sharedFieldsOnly ----

    @Test
    void sched01AsymmetricSingleLineRmwRaceIsReachableWithSharedFieldsOnly(@TempDir Path dir) throws Exception {
        boolean sawLostUpdate = false;
        for (long seed = 0L; seed < 50L; seed++) {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("sched01-" + seed), seed);
            cfg.sharedFieldsOnly = true;
            cfg.strategy = RewindScheduler.Strategy.RANDOM;

            int[] box = new int[1];
            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                RewindHooks.onFieldAccess(box, "SampleBox", "x", true, false, "SampleBox.java", 10);
                box[0] = 0;

                RewindThread t1 = new RewindThread(() -> {
                    RewindHooks.onFieldAccess(box, "SampleBox", "x", false, false, "SampleBox.java", 20);
                    int r = box[0];
                    RewindHooks.onFieldAccess(box, "SampleBox", "x", true, false, "SampleBox.java", 21);
                    box[0] = r + 1;
                }, "sched01-t1");

                RewindThread t2 = new RewindThread(() -> {
                    RewindHooks.onFieldAccess(box, "SampleBox", "x", true, false, "SampleBox.java", 30);
                    box[0] = 42;
                }, "sched01-t2");

                t1.start();
                t2.start();
                RewindHooks.threadJoin(t1, "SampleBox.java", 40);
                RewindHooks.threadJoin(t2, "SampleBox.java", 41);
            });
            final long currentSeed = seed;
            assertEquals("pass", res.status, () -> "seed " + currentSeed + ": " + describe(res));
            if (box[0] == 1) {
                sawLostUpdate = true;
                break;
            }
        }
        assertTrue(sawLostUpdate,
                "Expected at least one seed in 0..49 with sharedFieldsOnly=true to hit lost-update outcome box[0]==1");
    }

    // ---- 2. SCHED-02: object-qualified non-progress detection ----

    @Test
    void sched02ObjectQualifiedNonProgressDistinguishesTraversalFromSpinAndResetsDemoteMark() throws Exception {
        Class<?> cls = Class.forName("dev.rewind.rt.RewindNonProgress");
        Constructor<?> ctor = cls.getDeclaredConstructor();
        ctor.setAccessible(true);
        Method noteRead = cls.getDeclaredMethod("noteRead", String.class, String.class, Object.class);
        noteRead.setAccessible(true);
        Method isNonProgressing = cls.getDeclaredMethod("isNonProgressing", int.class);
        isNonProgressing.setAccessible(true);
        Method steps = cls.getDeclaredMethod("steps");
        steps.setAccessible(true);
        Method restartWindow = cls.getDeclaredMethod("restartWindow");
        restartWindow.setAccessible(true);

        Object traversal = ctor.newInstance();
        for (int i = 0; i < 128; i++) {
            noteRead.invoke(traversal, "Node.next", "Walk.java:10", new Object());
        }
        int walkSteps = (Integer) steps.invoke(traversal);
        assertTrue(walkSteps < 64, "Distinct-node traversal should reset progress, got steps=" + walkSteps);
        assertFalse((Boolean) isNonProgressing.invoke(traversal, 64),
                "Distinct-node traversal must not be misclassified as non-progressing");

        Object spinner = ctor.newInstance();
        Object flag = new Object();
        for (int i = 0; i < 70; i++) {
            noteRead.invoke(spinner, "Flag.done", "Spin.java:20", flag);
        }
        assertEquals(70, (Integer) steps.invoke(spinner));
        assertTrue((Boolean) isNonProgressing.invoke(spinner, 64));

        restartWindow.invoke(spinner);
        assertEquals(0, (Integer) steps.invoke(spinner));
    }

    // ---- 3. SCHED-03: foreign async work guards ----

    @Test
    void sched03ForeignAsyncWorkGuardsShortCircuitAllPredicatesAndWithManagedThread(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("sched03"), 1L);
        cfg.detectRaces = true;
        cfg.staleReads = true;
        cfg.detectCheckThenAct = true;
        cfg.collectionShuffle = true;
        cfg.timeoutChaos = true;
        cfg.recordManifest = true;

        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            assertTrue(RewindScheduler.isActive());
            assertTrue(RewindScheduler.isDetectRacesActive());
            assertTrue(RewindScheduler.isStaleReadsActive());
            assertTrue(RewindScheduler.isCollectionShuffleActive());
            assertTrue(RewindScheduler.isDetectCheckThenActActive());
            assertTrue(RewindScheduler.isManifestActive());
            assertSame(sched, RewindScheduler.current());

            RewindScheduler.enterForeignAsyncWork();
            try {
                assertFalse(RewindScheduler.isActive());
                assertFalse(RewindScheduler.isDetectRacesActive());
                assertFalse(RewindScheduler.isStaleReadsActive());
                assertFalse(RewindScheduler.isCollectionShuffleActive());
                assertFalse(RewindScheduler.isDetectCheckThenActActive());
                assertFalse(RewindScheduler.isManifestActive());
                assertFalse(RewindScheduler.isExternalBoundaryActive());
                assertFalse(RewindScheduler.isSubprocessBoundaryActive());
                assertFalse(RewindScheduler.isHermeticFsActive());
                assertFalse(RewindScheduler.isListdirShuffleActive());
                assertFalse(RewindScheduler.isCheckResourceLeaksActive());
                assertFalse(RewindScheduler.isSeedEntropyActive());
                assertFalse(RewindScheduler.isCheckStaticMutationActive());
                assertFalse(RewindScheduler.isDetectPortLeaksActive());
                assertFalse(RewindScheduler.isDetectFragileAssertsActive());

                assertNull(RewindScheduler.current());
                assertEquals(-1, RewindScheduler.currentThreadId());
                assertNull(RewindScheduler.snapshotAndBumpHbClock());
                assertFalse(RewindScheduler.shouldInjectTimeoutChaosIfActive("res", "loc"));
            } finally {
                RewindScheduler.exitForeignAsyncWork();
            }

            assertTrue(RewindScheduler.isActive());
            assertSame(sched, RewindScheduler.current());
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            if (err == null) {
                assertEquals("pass", res.status, describe(res));
            }
        }
    }

    // ---- 4. SCHED-04: interruptHb, exitHb, resilience4j self-interrupt, park interruptChaos ----

    @Test
    void sched04InterruptHbExitHbResilience4jSelfInterruptAndParkInterruptChaos(@TempDir Path dir) throws Exception {
        // Subtest A: JLS §17.4.4 interruptHb on pre-interrupted thread + exitHb on isThreadAlive
        Path subADir = dir.resolve("sched04-subA");
        RewindScheduler.SessionConfig cfgA = baseConfig(subADir, 7L);
        cfgA.detectRaces = true;
        int[] observedData = new int[1];
        int[] observedDone = new int[1];
        AtomicBoolean t2CaughtInterrupt = new AtomicBoolean(false);

        RewindScheduler.SessionResult resA = runSession(cfgA, sched -> {
            Object box = new Object();
            int[] data = new int[1];
            int[] done = new int[1];
            AtomicBoolean t2Ready = new AtomicBoolean(false);

            RewindThread t2 = new RewindThread(() -> {
                t2Ready.set(true);
                while (!RewindHooks.threadIsInterrupted(Thread.currentThread())) {
                    RewindHooks.threadYield("Test.java", 45);
                }
                try {
                    RewindHooks.threadSleep(10L, "Test.java", 50);
                    fail("Expected InterruptedException on pre-interrupted threadSleep");
                } catch (InterruptedException expected) {
                    t2CaughtInterrupt.set(true);
                    RewindHooks.onFieldAccess(box, "Box", "data", false, false, "Test.java", 55);
                    observedData[0] = data[0];
                }
            }, "sched04-t2");

            RewindThread t1 = new RewindThread(() -> {
                while (!t2Ready.get()) {
                    RewindHooks.threadYield("Test.java", 15);
                }
                RewindHooks.onFieldAccess(box, "Box", "data", true, false, "Test.java", 20);
                data[0] = 77;
                RewindHooks.threadInterrupt(t2);
                RewindHooks.onFieldAccess(box, "Box", "done", true, false, "Test.java", 25);
                done[0] = 99;
            }, "sched04-t1");

            t2.start();
            t1.start();

            while (RewindHooks.threadIsAlive(t1)) {
                RewindHooks.threadYield("Test.java", 70);
            }
            RewindHooks.onFieldAccess(box, "Box", "done", false, false, "Test.java", 75);
            observedDone[0] = done[0];
            RewindHooks.threadJoin(t2, "Test.java", 80);
        });
        assertEquals("pass", resA.status, describe(resA));
        assertTrue(t2CaughtInterrupt.get());
        assertEquals(77, observedData[0]);
        assertEquals(99, observedDone[0]);
        assertEquals(0L, countEventsWithOp(subADir.resolve("events.jsonl"), "diag.data_race"),
                "interruptHb and exitHb must prevent false diag.data_race events");

        // Subtest B: OSS resilience4j self-interrupt preserved across waitForTurnLocked
        RewindScheduler.SessionConfig cfgB = baseConfig(dir.resolve("sched04-subB"), 11L);
        RewindScheduler.SessionResult resB = runSession(cfgB, sched -> {
            AtomicBoolean t1InSleep = new AtomicBoolean(false);
            AtomicBoolean t1SelfInterrupted = new AtomicBoolean(false);
            AtomicBoolean stop = new AtomicBoolean(false);

            RewindThread t1 = new RewindThread(() -> {
                t1InSleep.set(true);
                try {
                    RewindHooks.threadSleep(60_000L, "SelfInt.java", 5);
                } catch (InterruptedException e) {
                    RewindHooks.threadInterrupt(Thread.currentThread());
                    t1SelfInterrupted.set(true);
                }
                while (!stop.get()) {
                    RewindHooks.onStep("SelfInt", "SelfInt.java", 10, "line");
                }
            }, "sched04-selfint");

            t1.start();
            while (!t1InSleep.get()) {
                RewindHooks.threadYield("SelfInt.java", 20);
            }
            RewindHooks.threadInterrupt(t1);
            while (!t1SelfInterrupted.get()) {
                RewindHooks.threadYield("SelfInt.java", 22);
            }
            RewindHooks.threadYield("SelfInt.java", 24);
            RewindHooks.threadYield("SelfInt.java", 25);

            assertTrue(RewindHooks.threadIsInterrupted(t1),
                    "RewindHooks.threadIsInterrupted must observe T1's self-interrupt");
            assertTrue(t1.isInterrupted(),
                    "RewindThread.isInterrupted() override must observe T1's self-interrupt while parked");

            stop.set(true);
            RewindHooks.threadJoin(t1, "SelfInt.java", 30);
        });
        assertEquals("pass", resB.status, describe(resB));

        // Subtest C: park interruptChaos sets interrupt flag per LockSupport.park spec and does not leak past endSession
        try {
            AtomicInteger parkInterrupted = new AtomicInteger(0);
            for (long seed = 0L; seed < 16L; seed++) {
                final long currentSeed = seed;
                RewindScheduler.SessionConfig cfgC = baseConfig(dir.resolve("sched04-subC-" + seed), seed);
                cfgC.interruptChaos = true;
                RewindScheduler.SessionResult resC = runSession(cfgC, sched -> {
                    for (int i = 0; i < 4; i++) {
                        sched.park(10_000_000L, false, "ParkTest.java:1");
                        if (Thread.currentThread().isInterrupted()) {
                            parkInterrupted.incrementAndGet();
                            if (i < 3) {
                                assertTrue(Thread.interrupted());
                            }
                        }
                    }
                });
                assertEquals("pass", resC.status, () -> "seed " + currentSeed + ": " + describe(resC));
                assertFalse(Thread.currentThread().isInterrupted(),
                        "unconsumed park interruptChaos must not leak past endSession on seed " + currentSeed);
            }
            assertTrue(parkInterrupted.get() > 0,
                    "Expected park interruptChaos to set interrupt status per LockSupport.park spec");
        } finally {
            Thread.interrupted();
        }
    }

    // ---- 5. SCHED-05 & SCHED-06: multi-producer atomic RMW merge & volatile VarHandle never stale ----

    @Test
    void sched05And06MultiProducerAtomicRmwMergeAndVolatileVarHandleNeverStale(@TempDir Path dir) throws Exception {
        // SCHED-05: Multi-producer onAtomicAfter RMW release merge
        Path subADir = dir.resolve("sched05");
        RewindScheduler.SessionConfig cfgA = baseConfig(subADir, 3L);
        cfgA.detectRaces = true;

        RewindScheduler.SessionResult resA = runSession(cfgA, sched -> {
            Object counter = new Object();
            Object slots = new Object();
            AtomicInteger published = new AtomicInteger(0);

            RewindThread t1 = new RewindThread(() -> {
                RewindHooks.onFieldAccess(slots, "Slots", "s1", true, false, "Slots.java", 10);
                sched.onAtomicAfter(counter, "getAndAddRelease", true);
                published.incrementAndGet();
            }, "sched05-t1");

            RewindThread t2 = new RewindThread(() -> {
                while (published.get() < 1) {
                    RewindHooks.threadYield("Slots.java", 18);
                }
                RewindHooks.onFieldAccess(slots, "Slots", "s2", true, false, "Slots.java", 20);
                sched.onAtomicAfter(counter, "getAndAddRelease", true);
                published.incrementAndGet();
            }, "sched05-t2");

            t1.start();
            t2.start();
            while (published.get() < 2) {
                RewindHooks.threadYield("Slots.java", 30);
            }
            sched.onAtomicAfter(counter, "getAcquire", true);
            RewindHooks.onFieldAccess(slots, "Slots", "s1", false, false, "Slots.java", 31);
            RewindHooks.onFieldAccess(slots, "Slots", "s2", false, false, "Slots.java", 32);

            RewindHooks.threadJoin(t1, "Slots.java", 35);
            RewindHooks.threadJoin(t2, "Slots.java", 36);
        });
        assertEquals("pass", resA.status, describe(resA));
        assertEquals(0L, countEventsWithOp(subADir.resolve("events.jsonl"), "diag.data_race"),
                "Multi-producer RMW release merge must preserve T1's HB clock across T2's release");

        // SCHED-06: maybeStaleWeakRead with establishHb == true never returns stale value
        RewindScheduler.SessionConfig cfgB = baseConfig(dir.resolve("sched06"), 5L);
        cfgB.staleReads = true;

        RewindScheduler.SessionResult resB = runSession(cfgB, sched -> {
            Object target = new Object();
            AtomicBoolean written = new AtomicBoolean(false);

            RewindThread writer = new RewindThread(() -> {
                sched.recordWeakWrite(target, "Box#v", 0, 1, false, "T:1");
                sched.recordWeakWrite(target, "Box#v", 1, 2, true, "T:2");
                written.set(true);
            }, "sched06-writer");

            writer.start();
            while (!written.get()) {
                RewindHooks.threadYield("T.java", 10);
            }
            for (int i = 0; i < 40; i++) {
                Object val = sched.maybeStaleWeakRead(target, "Box#v", 2, true, "T:3");
                assertEquals(Integer.valueOf(2), val,
                        "establishHb==true must never inject a stale value (iter=" + i + ")");
            }
            RewindHooks.threadJoin(writer, "T.java", 20);
        });
        assertEquals("pass", resB.status, describe(resB));
    }

    // ---- 6. OSS resilience4j: ScheduledThreadPoolExecutor getActiveCount == 0 when idle ----

    @Test
    void ossResilience4jScheduledThreadPoolExecutorGetActiveCountIsZeroWhenIdle(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("resilience4j-stpe"), 1L);
        RewindScheduler.SessionResult res = runSession(cfg, sched -> {
            RewindScheduledThreadPoolExecutor pool = new RewindScheduledThreadPoolExecutor(2);
            try {
                Future<?> f = pool.submit(() -> {});
                f.get();
                ScheduledFuture<?> sf = pool.schedule(() -> {}, 10, TimeUnit.SECONDS);
                sf.cancel(false);

                for (int i = 0; i < 8; i++) {
                    RewindHooks.threadYield("PoolIdle.java", 10);
                }
                RewindHooks.threadSleep(1L, "PoolIdle.java", 11);

                assertTrue(pool.getPoolSize() >= 1, "expected poolSize >= 1, got " + pool.getPoolSize());
                assertEquals(0, pool.getActiveCount(), "idle ScheduledThreadPoolExecutor must report activeCount == 0");
            } finally {
                pool.shutdown();
                assertTrue(pool.awaitTermination(5, TimeUnit.SECONDS));
            }
        });
        assertEquals("pass", res.status, describe(res));
    }

    // ---- 7. OSS Disruptor: spurious wakeups wait advances full 500ms without 1ns shortfall ----

    @Test
    void ossDisruptorSpuriousWakeupsWaitAdvancesFull500msWithout1nsShortfall(@TempDir Path dir) throws Exception {
        for (long seed = 0L; seed < 20L; seed++) {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("disruptor-" + seed), seed);
            cfg.spuriousWakeups = true;
            final long s = seed;
            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                // Pattern A: Object.wait + nanoTime remaining calculation
                Object lock = new Object();
                long t0A = RewindHooks.currentTimeMillis();
                long startNs = RewindHooks.nanoTime();
                long timeoutNs = 500_000_000L;
                long rem = timeoutNs;
                RewindHooks.monitorEnter(lock, "Disruptor.java", 1);
                try {
                    while (rem > 0L) {
                        RewindHooks.objectWait(lock, rem / 1_000_000L, (int) (rem % 1_000_000L), "Disruptor.java", 2);
                        rem = timeoutNs - (RewindHooks.nanoTime() - startNs);
                    }
                } finally {
                    RewindHooks.monitorExit(lock, "Disruptor.java", 3);
                }
                long elapsedA = RewindHooks.currentTimeMillis() - t0A;
                assertTrue(elapsedA >= 500L,
                        "Pattern A seed=" + s + " elapsed=" + elapsedA + "ms < 500ms");

                // Pattern B: RewindReentrantLock + Condition.awaitNanos(500_000_000L)
                RewindReentrantLock rl = new RewindReentrantLock();
                Condition c = rl.newCondition();
                long t0B = RewindHooks.currentTimeMillis();
                long remB = 500_000_000L;
                rl.lock();
                try {
                    while (remB > 0L) {
                        remB = c.awaitNanos(remB);
                    }
                } finally {
                    rl.unlock();
                }
                long elapsedB = RewindHooks.currentTimeMillis() - t0B;
                assertTrue(elapsedB >= 500L,
                        "Pattern B seed=" + s + " elapsed=" + elapsedB + "ms < 500ms");
            });
            assertEquals("pass", res.status, () -> "seed " + s + ": " + describe(res));
        }
    }

    // ---- 8. OSS Okio: subclassed unconnected Socket & virtual Instant/Clock & Kotlin filter ----

    @Test
    void ossOkioSubclassedUnconnectedSocketAndVirtualInstantClock(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("okio"), 1L);
        RewindScheduler.SessionResult res = runSession(cfg, sched -> {
            Socket rsSub = new RewindSocket() {
                @Override
                public InputStream getInputStream() {
                    return new ByteArrayInputStream(new byte[]{42});
                }

                @Override
                public OutputStream getOutputStream() {
                    return new ByteArrayOutputStream();
                }
            };
            Socket jdkSub = new Socket() {
                @Override
                public InputStream getInputStream() {
                    return new ByteArrayInputStream(new byte[]{42});
                }

                @Override
                public OutputStream getOutputStream() {
                    return new ByteArrayOutputStream();
                }
            };
            try {
                assertEquals(42, RewindHooks.socketGetInputStream(rsSub).read());
                RewindHooks.socketGetOutputStream(rsSub).write(9);

                assertEquals(42, RewindHooks.socketGetInputStream(jdkSub).read());
                RewindHooks.socketGetOutputStream(jdkSub).write(9);
            } finally {
                closeQuietly(rsSub);
                closeQuietly(jdkSub);
            }

            Clock hostClock = Clock.systemUTC();
            long vtMs = RewindHooks.currentTimeMillis();
            Instant instNow = RewindHooks.instantNow(hostClock);
            Instant clkInst = RewindHooks.clockInstant(hostClock);
            long clkMs = RewindHooks.clockMillis(hostClock);

            assertEquals(vtMs, instNow.toEpochMilli(), "instantNow(hostClock) must return virtual epoch");
            assertEquals(vtMs, clkInst.toEpochMilli(), "clockInstant(hostClock) must return virtual epoch");
            assertEquals(vtMs, clkMs, "clockMillis(hostClock) must return virtual epoch");
        });
        assertEquals("pass", res.status, describe(res));

        assertFalse(RewindTypeFilter.isExcluded("kotlin/internal/jdk8/JDK8PlatformImplementations"));
        assertFalse(RewindTypeFilter.isExcluded("kotlin/time/Clock$System"));
    }

    // ---- 9. Object.hashCode intra-run consistency & Unsafe / LongAdder / Thread rewrites ----

    @Test
    void objectHashCodeIntraRunConsistencyAndUnsafeLongAdderRewrites(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("hashcode"), 1L);
        RewindScheduler.SessionResult res = runSession(cfg, sched -> {
            Object k = new Object();
            assertEquals(RewindHooks.identityHashCode(k), RewindHooks.receiverHashCode(k));
            assertEquals(RewindHooks.arraysHashCode(new Object[]{k}), RewindHooks.receiverHashCode(List.of(k)));
            assertEquals(RewindHooks.receiverHashCode(k), RewindHooks.receiverHashCode(Collections.singleton(k)));
            assertEquals(
                    RewindHooks.receiverHashCode(k) ^ "v".hashCode(),
                    RewindHooks.receiverHashCode(Map.entry(k, "v")));
            assertEquals(RewindHooks.receiverHashCode(k), RewindHooks.receiverHashCode(Optional.of(k)));
        });
        assertEquals("pass", res.status, describe(res));

        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        cw.visit(V17, ACC_PUBLIC, "sample/UnsafeLongAdderThreadSample", null, "java/lang/Object", null);
        MethodVisitor mv = cw.visitMethod(
                ACC_PUBLIC | ACC_STATIC,
                "exercise",
                "(Lsun/misc/Unsafe;Ljava/lang/Object;JLjava/util/concurrent/atomic/LongAdder;Ljava/lang/Thread;)V",
                null,
                null);
        mv.visitCode();
        // Unsafe.compareAndSwapInt(obj, off, 0, 1)
        mv.visitVarInsn(ALOAD, 0);
        mv.visitVarInsn(ALOAD, 1);
        mv.visitVarInsn(LLOAD, 2);
        mv.visitInsn(ICONST_0);
        mv.visitInsn(ICONST_1);
        mv.visitMethodInsn(INVOKEVIRTUAL, "sun/misc/Unsafe", "compareAndSwapInt", "(Ljava/lang/Object;JII)Z", false);
        mv.visitInsn(POP);
        // Unsafe.getAndAddInt(obj, off, 1)
        mv.visitVarInsn(ALOAD, 0);
        mv.visitVarInsn(ALOAD, 1);
        mv.visitVarInsn(LLOAD, 2);
        mv.visitInsn(ICONST_1);
        mv.visitMethodInsn(INVOKEVIRTUAL, "sun/misc/Unsafe", "getAndAddInt", "(Ljava/lang/Object;JI)I", false);
        mv.visitInsn(POP);
        // Unsafe.getIntVolatile(obj, off)
        mv.visitVarInsn(ALOAD, 0);
        mv.visitVarInsn(ALOAD, 1);
        mv.visitVarInsn(LLOAD, 2);
        mv.visitMethodInsn(INVOKEVIRTUAL, "sun/misc/Unsafe", "getIntVolatile", "(Ljava/lang/Object;J)I", false);
        mv.visitInsn(POP);
        // Unsafe.putIntVolatile(obj, off, 7)
        mv.visitVarInsn(ALOAD, 0);
        mv.visitVarInsn(ALOAD, 1);
        mv.visitVarInsn(LLOAD, 2);
        mv.visitIntInsn(BIPUSH, 7);
        mv.visitMethodInsn(INVOKEVIRTUAL, "sun/misc/Unsafe", "putIntVolatile", "(Ljava/lang/Object;JI)V", false);
        // LongAdder.add(1L) & LongAdder.sum()
        mv.visitVarInsn(ALOAD, 4);
        mv.visitInsn(LCONST_1);
        mv.visitMethodInsn(INVOKEVIRTUAL, "java/util/concurrent/atomic/LongAdder", "add", "(J)V", false);
        mv.visitVarInsn(ALOAD, 4);
        mv.visitMethodInsn(INVOKEVIRTUAL, "java/util/concurrent/atomic/LongAdder", "sum", "()J", false);
        mv.visitInsn(POP2);
        // Thread.interrupted() & Thread.isInterrupted()
        mv.visitMethodInsn(INVOKESTATIC, "java/lang/Thread", "interrupted", "()Z", false);
        mv.visitInsn(POP);
        mv.visitVarInsn(ALOAD, 5);
        mv.visitMethodInsn(INVOKEVIRTUAL, "java/lang/Thread", "isInterrupted", "()Z", false);
        mv.visitInsn(POP);
        mv.visitInsn(RETURN);
        mv.visitMaxs(0, 0);
        mv.visitEnd();
        cw.visitEnd();

        byte[] transformed = newTransformer().transform(
                WaveEJvmSoundnessAndOssFixesTest.class.getClassLoader(),
                "sample/UnsafeLongAdderThreadSample",
                null,
                null,
                cw.toByteArray());
        assertNotNull(transformed);

        Map<String, Integer> hooks = countHookCalls(parseClass(transformed));
        assertTrue(hooks.getOrDefault("onUnsafeAccessBefore", 0) >= 4, "hooks=" + hooks);
        assertTrue(hooks.getOrDefault("onUnsafeAccessAfter", 0) >= 4, "hooks=" + hooks);
        assertTrue(hooks.getOrDefault("onAtomicAccess", 0) >= 2, "hooks=" + hooks);
        assertTrue(hooks.getOrDefault("onAtomicAfter", 0) >= 2, "hooks=" + hooks);
        assertTrue(hooks.getOrDefault("threadInterrupted", 0) >= 1, "hooks=" + hooks);
        assertTrue(hooks.getOrDefault("threadIsInterrupted", 0) >= 1, "hooks=" + hooks);
    }

    // ---- 10. Bytecode analyzers & transformer soundness ----

    @Test
    void bytecodeAnalyzersReactorPoolInitAtomicMonitorPairingCondyJoinValSuperInitAndMapCta() throws Exception {
        // 10a: reactor-pool <init> AtomicInteger.incrementAndGet() before this(...)
        {
            ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
            cw.visit(V1_8, ACC_PUBLIC, "sample/PoolableCtorTest", null, "java/lang/Object", null);
            cw.visitField(ACC_PRIVATE | ACC_STATIC | ACC_FINAL, "ID",
                    "Ljava/util/concurrent/atomic/AtomicInteger;", null, null).visitEnd();
            cw.visitField(ACC_PUBLIC | ACC_FINAL, "id", "I", null, null).visitEnd();

            MethodVisitor clinit = cw.visitMethod(ACC_STATIC, "<clinit>", "()V", null, null);
            clinit.visitCode();
            clinit.visitTypeInsn(NEW, "java/util/concurrent/atomic/AtomicInteger");
            clinit.visitInsn(DUP);
            clinit.visitMethodInsn(INVOKESPECIAL, "java/util/concurrent/atomic/AtomicInteger", "<init>", "()V", false);
            clinit.visitFieldInsn(PUTSTATIC, "sample/PoolableCtorTest", "ID",
                    "Ljava/util/concurrent/atomic/AtomicInteger;");
            clinit.visitInsn(RETURN);
            clinit.visitMaxs(0, 0);
            clinit.visitEnd();

            MethodVisitor ctor0 = cw.visitMethod(ACC_PUBLIC, "<init>", "()V", null, null);
            ctor0.visitCode();
            ctor0.visitVarInsn(ALOAD, 0);
            ctor0.visitFieldInsn(GETSTATIC, "sample/PoolableCtorTest", "ID",
                    "Ljava/util/concurrent/atomic/AtomicInteger;");
            ctor0.visitMethodInsn(INVOKEVIRTUAL, "java/util/concurrent/atomic/AtomicInteger",
                    "incrementAndGet", "()I", false);
            ctor0.visitMethodInsn(INVOKESPECIAL, "sample/PoolableCtorTest", "<init>", "(I)V", false);
            ctor0.visitInsn(RETURN);
            ctor0.visitMaxs(0, 0);
            ctor0.visitEnd();

            MethodVisitor ctor1 = cw.visitMethod(ACC_PUBLIC, "<init>", "(I)V", null, null);
            ctor1.visitCode();
            ctor1.visitVarInsn(ALOAD, 0);
            ctor1.visitMethodInsn(INVOKESPECIAL, "java/lang/Object", "<init>", "()V", false);
            ctor1.visitVarInsn(ALOAD, 0);
            ctor1.visitVarInsn(ILOAD, 1);
            ctor1.visitFieldInsn(PUTFIELD, "sample/PoolableCtorTest", "id", "I");
            ctor1.visitInsn(RETURN);
            ctor1.visitMaxs(0, 0);
            ctor1.visitEnd();
            cw.visitEnd();

            byte[] transformed = newTransformer().transform(
                    WaveEJvmSoundnessAndOssFixesTest.class.getClassLoader(),
                    "sample/PoolableCtorTest",
                    null,
                    null,
                    cw.toByteArray());
            assertNotNull(transformed);

            Class<?> loaded = new ClassLoader(WaveEJvmSoundnessAndOssFixesTest.class.getClassLoader()) {
                Class<?> define(String name, byte[] bytes) {
                    return defineClass(name, bytes, 0, bytes.length);
                }
            }.define("sample.PoolableCtorTest", transformed);
            Object instance = loaded.getDeclaredConstructor().newInstance();
            assertEquals(1, loaded.getField("id").getInt(instance));
        }

        // 10b: MonitorPairingAnalyzer typed-catch covered[i] == false
        {
            ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
            cw.visit(V17, ACC_PUBLIC, "sample/KotlinStyleMon", null, "java/lang/Object", null);
            MethodVisitor mv = cw.visitMethod(ACC_PUBLIC | ACC_STATIC, "syncWithTypedOuterCatch",
                    "(Ljava/lang/Object;)V", null, null);
            mv.visitCode();
            Label outerStart = new Label();
            Label innerStart = new Label();
            Label innerEnd = new Label();
            Label outerEnd = new Label();
            Label innerHandler = new Label();
            Label outerHandler = new Label();

            // Catch-all covers only [innerStart, innerEnd); typed IOException covers [outerStart, outerEnd)
            mv.visitTryCatchBlock(innerStart, innerEnd, innerHandler, null);
            mv.visitTryCatchBlock(outerStart, outerEnd, outerHandler, "java/io/IOException");

            mv.visitVarInsn(ALOAD, 0);
            mv.visitInsn(DUP);
            mv.visitVarInsn(ASTORE, 1);
            mv.visitInsn(MONITORENTER);

            mv.visitLabel(outerStart);
            mv.visitLabel(innerStart);
            mv.visitInsn(NOP);
            mv.visitLabel(innerEnd);
            // Normal MONITOREXIT: outside catch-all, enclosed in typed catch (IOException)
            mv.visitVarInsn(ALOAD, 1);
            mv.visitInsn(MONITOREXIT);
            mv.visitLabel(outerEnd);
            mv.visitInsn(RETURN);

            mv.visitLabel(innerHandler);
            mv.visitVarInsn(ASTORE, 2);
            mv.visitVarInsn(ALOAD, 1);
            mv.visitInsn(MONITOREXIT);
            mv.visitVarInsn(ALOAD, 2);
            mv.visitInsn(ATHROW);

            mv.visitLabel(outerHandler);
            mv.visitInsn(POP);
            mv.visitVarInsn(ALOAD, 1);
            mv.visitInsn(MONITOREXIT);
            mv.visitInsn(RETURN);

            mv.visitMaxs(0, 0);
            mv.visitEnd();
            cw.visitEnd();

            ClassNode cn = parseClass(cw.toByteArray());
            int normalExitOrd = findOpcodeOrdinal(cn, "syncWithTypedOuterCatch", MONITOREXIT);
            List<Object[]> results = MonitorPairingAnalyzer.analyzeAll(cn);
            assertEquals(1, results.size());
            MonitorPairingAnalyzer.Result res = (MonitorPairingAnalyzer.Result) results.get(0)[1];
            assertTrue(res.paired, "Expected paired monitors, reason=" + res.reason);
            assertFalse(res.exitCovered(normalExitOrd),
                    "MONITOREXIT enclosed only by typed catch(IOException) must have exitCovered==false");
        }

        // 10c: TwoPassMethodAnalyzer Cat-2 ConstantDynamic does not degrade dataflow
        {
            ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
            cw.visit(V17, ACC_PUBLIC, "sample/CondyCat2", null, "java/lang/Object", null);
            MethodVisitor mv = cw.visitMethod(ACC_PUBLIC | ACC_STATIC, "useCondyAndLocalList", "()V", null, null);
            mv.visitCode();
            ConstantDynamic cd = new ConstantDynamic(
                    "c",
                    "J",
                    new Handle(
                            H_INVOKESTATIC,
                            "sample/Bsm",
                            "bsm",
                            "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/Class;)J",
                            false));
            mv.visitLdcInsn(cd);
            mv.visitInsn(POP2);
            mv.visitTypeInsn(NEW, "java/util/ArrayList");
            mv.visitInsn(DUP);
            mv.visitMethodInsn(INVOKESPECIAL, "java/util/ArrayList", "<init>", "()V", false);
            mv.visitVarInsn(ASTORE, 0);
            mv.visitVarInsn(ALOAD, 0);
            mv.visitLdcInsn("item");
            mv.visitMethodInsn(INVOKEVIRTUAL, "java/util/ArrayList", "add", "(Ljava/lang/Object;)Z", false);
            mv.visitInsn(POP);
            mv.visitInsn(RETURN);
            mv.visitMaxs(0, 0);
            mv.visitEnd();
            cw.visitEnd();

            byte[] bytes = cw.toByteArray();
            ClassNode cn = parseClass(bytes);
            int addOrd = findMethodInsnOrdinal(cn, "useCondyAndLocalList", "add");
            TwoPassMethodAnalyzer.ClassAnalysis analysis = TwoPassMethodAnalyzer.analyze(
                    bytes, ClassSummaryIndex.empty(), false, false, false, false, false, null);
            TwoPassMethodAnalyzer.MethodAnalysis ma = analysis.getMethod("useCondyAndLocalList", "()V");
            assertNotNull(ma);
            assertTrue(ma.nonEscapingCollectionInsnIndices.contains(Integer.valueOf(addOrd)),
                    "Cat-2 ConstantDynamic must not degrade dataflow; local ArrayList.add must stay non-escaping");
        }

        // 10d: TwoPassMethodAnalyzer joinVal preserves escapedAllocIds when fresh joins shared
        {
            ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
            cw.visit(V17, ACC_PUBLIC, "sample/JoinValEscape", null, "java/lang/Object", null);
            cw.visitField(ACC_PUBLIC | ACC_STATIC, "staticRef", "[I", null, null).visitEnd();
            MethodVisitor mv = cw.visitMethod(ACC_PUBLIC | ACC_STATIC, "joinEscape", "(Z[I)V", null, null);
            mv.visitCode();
            Label elseLabel = new Label();
            Label mergeLabel = new Label();
            // int[] a = new int[4];
            mv.visitInsn(ICONST_4);
            mv.visitIntInsn(NEWARRAY, T_INT);
            mv.visitVarInsn(ASTORE, 2);
            // int[] p = cond ? a : shared;
            mv.visitVarInsn(ILOAD, 0);
            mv.visitJumpInsn(IFEQ, elseLabel);
            mv.visitVarInsn(ALOAD, 2);
            mv.visitJumpInsn(GOTO, mergeLabel);
            mv.visitLabel(elseLabel);
            mv.visitVarInsn(ALOAD, 1);
            mv.visitLabel(mergeLabel);
            mv.visitVarInsn(ASTORE, 3);
            // staticRef = p;
            mv.visitVarInsn(ALOAD, 3);
            mv.visitFieldInsn(PUTSTATIC, "sample/JoinValEscape", "staticRef", "[I");
            // a[0] = 42;
            mv.visitVarInsn(ALOAD, 2);
            mv.visitInsn(ICONST_0);
            mv.visitIntInsn(BIPUSH, 42);
            mv.visitInsn(IASTORE);
            mv.visitInsn(RETURN);
            mv.visitMaxs(0, 0);
            mv.visitEnd();
            cw.visitEnd();

            byte[] bytes = cw.toByteArray();
            ClassNode cn = parseClass(bytes);
            int iastoreOrd = findOpcodeOrdinal(cn, "joinEscape", IASTORE);
            TwoPassMethodAnalyzer.ClassAnalysis analysis = TwoPassMethodAnalyzer.analyze(
                    bytes, ClassSummaryIndex.empty(), false, false, false, false, false, null);
            TwoPassMethodAnalyzer.MethodAnalysis ma = analysis.getMethod("joinEscape", "(Z[I)V");
            assertNotNull(ma);
            assertTrue(ma.sharedArrayInsnIndices.contains(Integer.valueOf(iastoreOrd)),
                    "IASTORE on fresh array joined with shared array must be marked shared");
        }

        // 10e: TwoPassMethodAnalyzer super.<init>() this escape
        {
            ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
            cw.visit(V17, ACC_PUBLIC, "sample/SubOfCustom", null, "sample/CustomBase", null);
            cw.visitField(ACC_PRIVATE, "x", "I", null, null).visitEnd();
            MethodVisitor mv = cw.visitMethod(ACC_PUBLIC, "<init>", "()V", null, null);
            mv.visitCode();
            mv.visitVarInsn(ALOAD, 0);
            mv.visitMethodInsn(INVOKESPECIAL, "sample/CustomBase", "<init>", "()V", false);
            mv.visitVarInsn(ALOAD, 0);
            mv.visitInsn(ICONST_1);
            mv.visitFieldInsn(PUTFIELD, "sample/SubOfCustom", "x", "I");
            mv.visitInsn(RETURN);
            mv.visitMaxs(0, 0);
            mv.visitEnd();
            cw.visitEnd();

            TwoPassMethodAnalyzer.ClassAnalysis analysis = TwoPassMethodAnalyzer.analyze(
                    cw.toByteArray(), ClassSummaryIndex.empty(), false, false, false, false, false, null);
            assertFalse(analysis.localEffectivelyFinalFields.contains("x"),
                    "Unknown super.<init>() must conservatively mark 'this' escaped so private field 'x' is not local EF");
            assertFalse(analysis.isLocalEffectivelyFinal("x"));
        }

        // 10f: tryRewriteMapCheckThenAct non-escaping HashMap guard
        {
            ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
            cw.visit(V17, ACC_PUBLIC, "sample/LocalHashMapSample", null, "java/lang/Object", null);
            MethodVisitor mv = cw.visitMethod(ACC_PUBLIC | ACC_STATIC, "useLocalHashMap", "()V", null, null);
            mv.visitCode();
            mv.visitTypeInsn(NEW, "java/util/HashMap");
            mv.visitInsn(DUP);
            mv.visitMethodInsn(INVOKESPECIAL, "java/util/HashMap", "<init>", "()V", false);
            mv.visitVarInsn(ASTORE, 0);
            mv.visitVarInsn(ALOAD, 0);
            mv.visitLdcInsn("k");
            mv.visitLdcInsn("v");
            mv.visitMethodInsn(INVOKEVIRTUAL, "java/util/HashMap", "put",
                    "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;", false);
            mv.visitInsn(POP);
            mv.visitVarInsn(ALOAD, 0);
            mv.visitLdcInsn("k");
            mv.visitMethodInsn(INVOKEVIRTUAL, "java/util/HashMap", "containsKey", "(Ljava/lang/Object;)Z", false);
            mv.visitInsn(POP);
            mv.visitVarInsn(ALOAD, 0);
            mv.visitLdcInsn("k");
            mv.visitMethodInsn(INVOKEVIRTUAL, "java/util/HashMap", "get",
                    "(Ljava/lang/Object;)Ljava/lang/Object;", false);
            mv.visitInsn(POP);
            mv.visitInsn(RETURN);
            mv.visitMaxs(0, 0);
            mv.visitEnd();
            cw.visitEnd();

            byte[] transformed = newTransformer().transform(
                    WaveEJvmSoundnessAndOssFixesTest.class.getClassLoader(),
                    "sample/LocalHashMapSample",
                    null,
                    null,
                    cw.toByteArray());
            if (transformed != null) {
                Map<String, Integer> hooks = countHookCalls(parseClass(transformed));
                assertEquals(0, hooks.getOrDefault("mapPut", 0), "Non-escaping HashMap must not emit mapPut");
                assertEquals(0, hooks.getOrDefault("mapGet", 0), "Non-escaping HashMap must not emit mapGet");
                assertEquals(0, hooks.getOrDefault("mapContainsKey", 0),
                        "Non-escaping HashMap must not emit mapContainsKey");
            }
        }
    }

    // ---- 11. NIO-02/03, REPLAY-01, and PreTransformedJarCache ----

    @Test
    void nioHalfCloseSelectorRetainedKeyReplayPrefixValidatorAndPreTransformedJarCache(@TempDir Path dir)
            throws Exception {
        // 11a: NIO-03 Selector retained key returns 0 quickly without false deadlock
        {
            List<Closeable> cleanup = Collections.synchronizedList(new ArrayList<>());
            try {
                RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("nio03"), 1L);
                RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                    ServerSocketChannel ssc = ServerSocketChannel.open();
                    cleanup.add(ssc);
                    RewindHooks.serverSocketChannelBind(
                            ssc, new InetSocketAddress(InetAddress.getLoopbackAddress(), 0), "SelTest.java", 1);
                    SocketAddress addr = ssc.getLocalAddress();

                    AtomicBoolean serverSent = new AtomicBoolean(false);
                    AtomicBoolean clientDone = new AtomicBoolean(false);
                    RewindThread server = new RewindThread(() -> {
                        SocketChannel accepted = null;
                        try {
                            accepted = RewindHooks.serverSocketChannelAccept(ssc, "SelTest.java", 2);
                            cleanup.add(accepted);
                            ByteBuffer one = ByteBuffer.wrap(new byte[]{1});
                            while (one.hasRemaining()) {
                                int w = RewindHooks.socketChannelWrite(accepted, one, "SelTest.java", 3);
                                if (w == 0) {
                                    RewindHooks.threadYield("SelTest.java", 4);
                                }
                            }
                            serverSent.set(true);
                            while (!clientDone.get()) {
                                RewindHooks.threadYield("SelTest.java", 5);
                            }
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
                    }, "nio03-server");
                    server.start();

                    SocketChannel client = SocketChannel.open();
                    cleanup.add(client);
                    Selector sel = Selector.open();
                    cleanup.add(sel);
                    try {
                        RewindHooks.socketChannelConnect(client, addr, "SelTest.java", 6);
                        client.configureBlocking(false);
                        client.register(sel, SelectionKey.OP_READ);

                        while (!serverSent.get()) {
                            RewindHooks.threadYield("SelTest.java", 7);
                        }
                        int first = sel.select(1000L);
                        assertEquals(1, first);
                        assertEquals(1, sel.selectedKeys().size());

                        // Do NOT clear selectedKeys(); second select must return 0 fast without deadlocking.
                        long wallStartNs = System.nanoTime();
                        int second = RewindHooks.selectorSelect(sel, 5000L, "SelTest.java", 10);
                        long elapsedMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - wallStartNs);
                        assertEquals(0, second);
                        assertTrue(elapsedMs < 200L,
                                "Retained-key selectorSelect took " + elapsedMs + "ms (expected < 200ms)");
                    } finally {
                        clientDone.set(true);
                        RewindHooks.channelClose(client);
                        closeQuietly(sel);
                        RewindHooks.threadJoin(server, "SelTest.java", 12);
                        RewindHooks.channelClose(ssc);
                    }
                });
                assertEquals("pass", res.status, describe(res));
            } finally {
                for (int i = cleanup.size() - 1; i >= 0; i--) {
                    closeQuietly(cleanup.get(i));
                }
            }
        }

        // 11b: NIO-02 Half-close via socketChannelShutdownOutput
        {
            List<Closeable> cleanup = Collections.synchronizedList(new ArrayList<>());
            byte[] reply = new byte[1];
            try {
                RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("nio02"), 2L);
                RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                    ServerSocketChannel ssc = ServerSocketChannel.open();
                    cleanup.add(ssc);
                    RewindHooks.serverSocketChannelBind(
                            ssc, new InetSocketAddress(InetAddress.getLoopbackAddress(), 0), "HalfClose.java", 1);
                    SocketAddress addr = ssc.getLocalAddress();

                    RewindThread server = new RewindThread(() -> {
                        SocketChannel accepted = null;
                        try {
                            accepted = RewindHooks.serverSocketChannelAccept(ssc, "HalfClose.java", 2);
                            cleanup.add(accepted);
                            ByteBuffer rbuf = ByteBuffer.allocate(16);
                            while (true) {
                                rbuf.clear();
                                int n = RewindHooks.socketChannelRead(accepted, rbuf, "HalfClose.java", 3);
                                if (n < 0) {
                                    break;
                                }
                                if (n == 0) {
                                    RewindHooks.threadYield("HalfClose.java", 4);
                                }
                            }
                            ByteBuffer wbuf = ByteBuffer.wrap(new byte[]{77});
                            while (wbuf.hasRemaining()) {
                                int n = RewindHooks.socketChannelWrite(accepted, wbuf, "HalfClose.java", 5);
                                if (n == 0) {
                                    RewindHooks.threadYield("HalfClose.java", 6);
                                }
                            }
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
                    }, "nio02-server");
                    server.start();

                    SocketChannel client = SocketChannel.open();
                    cleanup.add(client);
                    try {
                        RewindHooks.socketChannelConnect(client, addr, "HalfClose.java", 10);
                        RewindHooks.socketChannelShutdownOutput(client);
                        assertTrue(client.socket().isOutputShutdown(), "client output must be shut down");

                        ByteBuffer rbuf = ByteBuffer.allocate(1);
                        while (rbuf.hasRemaining()) {
                            int n = RewindHooks.socketChannelRead(client, rbuf, "HalfClose.java", 11);
                            if (n < 0) {
                                break;
                            }
                            if (n == 0) {
                                RewindHooks.threadYield("HalfClose.java", 12);
                            }
                        }
                        rbuf.flip();
                        assertEquals(1, rbuf.remaining());
                        reply[0] = rbuf.get();
                    } finally {
                        RewindHooks.channelClose(client);
                        RewindHooks.threadJoin(server, "HalfClose.java", 15);
                        RewindHooks.channelClose(ssc);
                    }
                });
                assertEquals("pass", res.status, describe(res));
                assertEquals((byte) 77, reply[0]);
            } finally {
                for (int i = cleanup.size() - 1; i >= 0; i--) {
                    closeQuietly(cleanup.get(i));
                }
            }
        }

        // 11c: REPLAY-01 ReplayPrefixValidator unconsumed trailing parent events & step == 0 validation
        {
            Path parentDir = dir.resolve("replay01-parent");
            RewindScheduler.SessionConfig recCfg = baseConfig(parentDir, 4L);
            recCfg.detectExternalIo = true;

            RewindScheduler.SessionResult recorded = runSession(
                    recCfg, replay01Body("S0.java:1", true));
            assertEquals("fail", recorded.status, describe(recorded));
            assertTrue(Files.isRegularFile(parentDir.resolve("events.jsonl")));
            List<EventLog.CanonicalEvent> parentEvents = EventLog.readAll(parentDir.resolve("events.jsonl"));
            assertTrue(
                    parentEvents.stream().anyMatch(e -> e.step == 0L && "S0.java:1".equals(e.loc)),
                    "Parent events.jsonl must contain step==0 event at S0.java:1");
            assertTrue(
                    parentEvents.stream().anyMatch(e -> "ASSERTION_ENTRY".equals(e.op)),
                    "Parent events.jsonl must contain trailing ASSERTION_ENTRY event");

            // Child omitting trailing ASSERTION_ENTRY -> unconsumed parent event -> divergence
            RewindScheduler.SessionConfig omitCfg = baseConfig(dir.resolve("replay01-omit"), 4L);
            omitCfg.mode = RewindScheduler.Mode.REPLAY;
            omitCfg.detectExternalIo = true;
            omitCfg.parentSchedulePath = parentDir.resolve("schedule.bin");
            omitCfg.parentEventsPath = parentDir.resolve("events.jsonl");
            RewindScheduler.SessionResult omitRes = runSession(
                    omitCfg, replay01Body("S0.java:1", false));
            assertEquals("divergence", omitRes.status, describe(omitRes));

            // Child changing step == 0 event location "S0.java:1" -> "S0.java:99" -> divergence at step 0
            RewindScheduler.SessionConfig step0Cfg = baseConfig(dir.resolve("replay01-step0"), 4L);
            step0Cfg.mode = RewindScheduler.Mode.REPLAY;
            step0Cfg.detectExternalIo = true;
            step0Cfg.parentSchedulePath = parentDir.resolve("schedule.bin");
            step0Cfg.parentEventsPath = parentDir.resolve("events.jsonl");
            RewindScheduler.SessionResult step0Res = runSession(
                    step0Cfg, replay01Body("S0.java:99", true));
            assertEquals("divergence", step0Res.status, describe(step0Res));
            assertNotNull(step0Res.failure);
            assertEquals(Long.valueOf(0L), step0Res.failure.divStep);
        }

        // 11d: PreTransformedJarCache JDK key, bounded OPEN_JARS, & high-volume lib base-flags hit
        {
            String k8 = PreTransformedJarCache.computeJarKeyForJdk(new byte[]{1, 2, 3}, "v1", "f", "8");
            String k17 = PreTransformedJarCache.computeJarKeyForJdk(new byte[]{1, 2, 3}, "v1", "f", "17");
            String k21 = PreTransformedJarCache.computeJarKeyForJdk(new byte[]{1, 2, 3}, "v1", "f", "21");
            assertNotEquals(k8, k17);
            assertNotEquals(k17, k21);
            assertNotEquals(k8, k21);

            String[] propNames = {
                    "rewind.jarCacheDir", "rewind.bytecodeCacheDir", "rewind.bytecodeCache",
                    "rewind.granularity", "rewind.staleReads", "rewind.lineSteps", "rewind.staticUndoLog",
                    "rewind.classSummaryFile", "rewind.targetBciSet", "rewind.include", "rewind.exclude"
            };
            Map<String, String> savedProps = new HashMap<>();
            for (String p : propNames) {
                savedProps.put(p, System.getProperty(p));
                System.clearProperty(p);
            }
            ClassSummaryIndex.resetCacheForTest();
            RewindHooks.resetInvalidatedFieldsForTest();
            PreTransformedJarCache.resetForTests();
            BytecodeCache.resetForTests();
            try {
                Path cacheDir = dir.resolve("jar-cache");
                System.setProperty("rewind.granularity", "field");
                System.setProperty("rewind.jarCacheDir", cacheDir.toString());
                System.setProperty("rewind.bytecodeCacheDir", dir.resolve("bc-cache").toString());

                String agentVersion = RewindClassTransformer.currentAgentFingerprint();
                String flags = RewindClassTransformer.currentJarTransformFlags();

                PreTransformedJarCache.setMaxOpenJarsForTest(2);
                Path[] cachedJars = new Path[4];
                for (int i = 0; i < 4; i++) {
                    String clsName = "jctest/C" + i;
                    byte[] clsBytes = simpleClass(clsName, "f" + i);
                    Path jar = dir.resolve("small-" + i + ".jar");
                    Map<String, byte[]> entries = new LinkedHashMap<>();
                    entries.put(clsName + ".class", clsBytes);
                    writeJar(jar, entries);

                    cachedJars[i] = PreTransformedJarCache.preTransformJar(
                            jar, cacheDir, agentVersion, flags, (internalName, raw) -> raw);
                    byte[] lookedUp = PreTransformedJarCache.lookupClass(
                            jar, clsName, agentVersion, flags, clsBytes);
                    assertNotNull(lookedUp);
                    assertTrue(PreTransformedJarCache.openJarCountForTest() <= 2,
                            "openJarCount exceeded bound 2 after jar " + i);
                }
                assertTrue(PreTransformedJarCache.openJarCountForTest() <= 2);
                assertFalse(PreTransformedJarCache.isJarOpenForTest(cachedJars[0]),
                        "Earliest cached jar must have been evicted from OPEN_JARS");

                // High-volume utility library base-flags jar cache hit
                PreTransformedJarCache.resetForTests();
                String hvClass = "com/google/common/base/HvSample";
                byte[] hvBytes = simpleClass(hvClass, "hvField");
                Path hvJar = dir.resolve("hv.jar");
                Map<String, byte[]> hvEntries = new LinkedHashMap<>();
                hvEntries.put(hvClass + ".class", hvBytes);
                writeJar(hvJar, hvEntries);

                String hvFlags = RewindClassTransformer.currentJarTransformFlags();
                PreTransformedJarCache.preTransformJar(
                        hvJar, cacheDir, agentVersion, hvFlags, (internalName, raw) -> raw);
                long hitsBefore = PreTransformedJarCache.getHits();

                byte[] transformed = newTransformer().transform(
                        WaveEJvmSoundnessAndOssFixesTest.class.getClassLoader(),
                        hvClass,
                        null,
                        domainFor(hvJar),
                        hvBytes);
                assertNotNull(transformed);
                assertTrue(PreTransformedJarCache.getHits() >= hitsBefore + 1,
                        "Expected PreTransformedJarCache hit for high-volume utility library class using base flags");
            } finally {
                for (String p : propNames) {
                    String prev = savedProps.get(p);
                    if (prev == null) {
                        System.clearProperty(p);
                    } else {
                        System.setProperty(p, prev);
                    }
                }
                ClassSummaryIndex.resetCacheForTest();
                RewindHooks.resetInvalidatedFieldsForTest();
                PreTransformedJarCache.resetForTests();
                BytecodeCache.resetForTests();
            }
        }
    }

    private static SessionBody replay01Body(String step0Loc, boolean throwAssertion) {
        return sched -> {
            // Emits non-envelope event at step == 0
            sched.onNetworkIo("s0.marker", step0Loc, "");

            Object lock = new Object();
            RewindThread t1 = new RewindThread(() -> {
                RewindHooks.monitorEnter(lock, "Rep01.java", 10);
                RewindHooks.monitorExit(lock, "Rep01.java", 11);
            }, "rep01-t1");
            t1.start();
            RewindHooks.monitorEnter(lock, "Rep01.java", 20);
            RewindHooks.monitorExit(lock, "Rep01.java", 21);
            RewindHooks.threadJoin(t1, "Rep01.java", 22);
            if (throwAssertion) {
                throw new AssertionError("replay01-end");
            }
        };
    }

    // ---- 12. Lock-free pendingSchedulerInterrupt lookup & Logback daemon thread recognition ----

    @Test
    @SuppressWarnings("unchecked")
    void lockFreePendingSchedulerInterruptAndLogbackDaemonThreadRecognition(@TempDir Path dir) throws Exception {
        // Part 1: Lock-free hasPendingSchedulerInterrupt(target) & RewindThread.isInterrupted() while schedLock is held
        RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("lockfree-int"), 1L), sched -> {
            RewindThread target = new RewindThread(() -> {}, "lockfree-target");
            Field schedLockField = RewindScheduler.class.getDeclaredField("schedLock");
            schedLockField.setAccessible(true);
            ReentrantLock schedLock = (ReentrantLock) schedLockField.get(sched);

            Field pendingThreadsField = RewindScheduler.class.getDeclaredField("pendingSchedulerInterruptThreads");
            pendingThreadsField.setAccessible(true);
            Object pendingThreads = pendingThreadsField.get(sched);
            Method pendingAdd = pendingThreads.getClass().getDeclaredMethod("add", Object.class);
            pendingAdd.setAccessible(true);
            Method pendingRemove = pendingThreads.getClass().getDeclaredMethod("remove", Object.class);
            pendingRemove.setAccessible(true);

            Field pendingCountField = RewindScheduler.class.getDeclaredField("pendingSchedulerInterruptCount");
            pendingCountField.setAccessible(true);

            CountDownLatch locked = new CountDownLatch(1);
            CountDownLatch release = new CountDownLatch(1);
            Thread helper = new Thread(() -> {
                schedLock.lock();
                try {
                    locked.countDown();
                    try {
                        release.await();
                    } catch (InterruptedException ignored) {
                        Thread.currentThread().interrupt();
                    }
                } finally {
                    schedLock.unlock();
                }
            }, "schedLock-holder");
            helper.setDaemon(true);

            pendingAdd.invoke(pendingThreads, target);
            pendingCountField.setInt(sched, 1);
            helper.start();
            try {
                assertTrue(locked.await(5, TimeUnit.SECONDS), "Helper thread failed to acquire schedLock");
                assertTimeoutPreemptively(Duration.ofSeconds(5), () -> {
                    assertTrue(sched.hasPendingSchedulerInterrupt(target),
                            "hasPendingSchedulerInterrupt must succeed lock-free while schedLock is held");
                    assertTrue(target.isInterrupted(),
                            "RewindThread.isInterrupted() must succeed lock-free while schedLock is held");
                    assertFalse(sched.hasPendingSchedulerInterrupt(new RewindThread(() -> {}, "other")),
                            "Non-pending thread must return false lock-free while schedLock is held");
                });
            } finally {
                pendingRemove.invoke(pendingThreads, target);
                pendingCountField.setInt(sched, 0);
                release.countDown();
                helper.join(5000L);
            }
        });
        assertEquals("pass", res.status, describe(res));

        // Part 2: isJvmInternalThreadObj rejects uncorroborated plain Threads by name alone (Wave J J-JVM-02)
        // while recognizing genuinely corroborated Log4j/JDK internal threads.
        Method isJvmInternal = RewindScheduler.class.getDeclaredMethod("isJvmInternalThreadObj", Thread.class);
        isJvmInternal.setAccessible(true);

        Thread logbackDaemon1 = new Thread(() -> {}, "logback-1");
        logbackDaemon1.setDaemon(true);
        assertFalse((Boolean) isJvmInternal.invoke(null, logbackDaemon1));

        Thread logbackDaemon42 = new Thread(() -> {}, "logback-42");
        logbackDaemon42.setDaemon(true);
        assertFalse((Boolean) isJvmInternal.invoke(null, logbackDaemon42));

        org.apache.logging.log4j.core.util.Log4jThread log4jReal =
                new org.apache.logging.log4j.core.util.Log4jThread(() -> {}, "TF-1-AsyncLogger");
        log4jReal.setDaemon(true);
        assertTrue((Boolean) isJvmInternal.invoke(null, log4jReal));

        Thread logbackNonDaemon = new Thread(() -> {}, "logback-1");
        logbackNonDaemon.setDaemon(false);
        assertFalse((Boolean) isJvmInternal.invoke(null, logbackNonDaemon));

        RewindThread logbackRewindDaemon = new RewindThread(() -> {}, "logback-1");
        logbackRewindDaemon.setDaemon(true);
        assertFalse((Boolean) isJvmInternal.invoke(null, logbackRewindDaemon));

        Thread logbackWorkerDaemon = new Thread(() -> {}, "logback-worker");
        logbackWorkerDaemon.setDaemon(true);
        assertFalse((Boolean) isJvmInternal.invoke(null, logbackWorkerDaemon));

        Thread logbackDashOnly = new Thread(() -> {}, "logback-");
        logbackDashOnly.setDaemon(true);
        assertFalse((Boolean) isJvmInternal.invoke(null, logbackDashOnly));

        Thread requestHandlerDaemon = new Thread(() -> {}, "request handler");
        requestHandlerDaemon.setDaemon(true);
        assertFalse((Boolean) isJvmInternal.invoke(null, requestHandlerDaemon));
    }
}
