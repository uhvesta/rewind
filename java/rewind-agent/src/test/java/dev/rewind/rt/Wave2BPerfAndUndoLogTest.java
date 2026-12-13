package dev.rewind.rt;

import dev.rewind.agent.BytecodeCache;
import dev.rewind.agent.ClassSummaryIndex;
import dev.rewind.agent.RewindClassTransformer;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.MethodVisitor;

import java.lang.reflect.Field;
import java.lang.reflect.Method;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.UUID;
import java.util.concurrent.atomic.AtomicReference;

import static org.junit.jupiter.api.Assertions.*;
import static org.objectweb.asm.Opcodes.*;

@Timeout(20)
class Wave2BPerfAndUndoLogTest {

    public static final class StaticUndoTarget {
        static int sInt = 11;
        static long sLong = 222_222_222_222L;
        static boolean sBool = true;
        static double sDouble = 3.5d;
        static String sStr = "initial";
    }

    private static final class ByteArrayClassLoader extends ClassLoader {
        ByteArrayClassLoader(ClassLoader parent) {
            super(parent);
        }

        Class<?> define(String binaryName, byte[] bytes) {
            return defineClass(binaryName, bytes, 0, bytes.length);
        }
    }

    @BeforeEach
    @AfterEach
    void resetAllState() {
        RewindStaticUndoLog.resetForTest();
        RewindHooks.resetInvalidatedFieldsForTest();
        ClassSummaryIndex.resetCacheForTest();
        BytecodeCache.resetForTests();
        StaticUndoTarget.sInt = 11;
        StaticUndoTarget.sLong = 222_222_222_222L;
        StaticUndoTarget.sBool = true;
        StaticUndoTarget.sDouble = 3.5d;
        StaticUndoTarget.sStr = "initial";
    }

    private static void restoreProp(String key, String prev) {
        if (prev == null) {
            System.clearProperty(key);
        } else {
            System.setProperty(key, prev);
        }
    }

    @Test
    void staticUndoLogRollsBackDirtiedFieldsUnderOneMillisecond() throws Exception {
        String owner = "dev/rewind/rt/Wave2BPerfAndUndoLogTest$StaticUndoTarget";
        int slotInt = RewindStaticUndoLog.registerStaticField(owner, "sInt", "I");
        int slotLong = RewindStaticUndoLog.registerStaticField(owner, "sLong", "J");
        int slotBool = RewindStaticUndoLog.registerStaticField(owner, "sBool", "Z");
        int slotDouble = RewindStaticUndoLog.registerStaticField(owner, "sDouble", "D");
        int slotStr = RewindStaticUndoLog.registerStaticField(owner, "sStr", "Ljava/lang/String;");

        // Warm up 5 epochs so JIT/field resolution overhead is settled.
        for (int i = 0; i < 5; i++) {
            RewindStaticUndoLog.beginEpoch();
            RewindStaticUndoLog.onBeforePutStatic(StaticUndoTarget.class, slotInt);
            StaticUndoTarget.sInt = 100 + i;
            RewindStaticUndoLog.onBeforePutStatic(StaticUndoTarget.class, slotLong);
            StaticUndoTarget.sLong = 500L + i;
            RewindStaticUndoLog.onBeforePutStatic(StaticUndoTarget.class, slotBool);
            StaticUndoTarget.sBool = false;
            RewindStaticUndoLog.onBeforePutStatic(StaticUndoTarget.class, slotDouble);
            StaticUndoTarget.sDouble = -1.25d;
            RewindStaticUndoLog.onBeforePutStatic(StaticUndoTarget.class, slotStr);
            StaticUndoTarget.sStr = "warm-" + i;
            assertTrue(RewindStaticUndoLog.rollbackEpoch());
        }

        // Measured epoch with duplicate writes in the same epoch (must retain pre-epoch value).
        RewindStaticUndoLog.beginEpoch();

        RewindStaticUndoLog.onBeforePutStatic(StaticUndoTarget.class, slotInt);
        StaticUndoTarget.sInt = 99;
        RewindStaticUndoLog.onBeforePutStatic(StaticUndoTarget.class, slotInt);
        StaticUndoTarget.sInt = 123;

        RewindStaticUndoLog.onBeforePutStatic(StaticUndoTarget.class, slotLong);
        StaticUndoTarget.sLong = 777L;
        RewindStaticUndoLog.onBeforePutStatic(StaticUndoTarget.class, slotLong);
        StaticUndoTarget.sLong = 999L;

        RewindStaticUndoLog.onBeforePutStatic(StaticUndoTarget.class, slotBool);
        StaticUndoTarget.sBool = false;
        RewindStaticUndoLog.onBeforePutStatic(StaticUndoTarget.class, slotBool);
        StaticUndoTarget.sBool = false;

        RewindStaticUndoLog.onBeforePutStatic(StaticUndoTarget.class, slotDouble);
        StaticUndoTarget.sDouble = 42.5d;
        RewindStaticUndoLog.onBeforePutStatic(StaticUndoTarget.class, slotDouble);
        StaticUndoTarget.sDouble = -9.25d;

        RewindStaticUndoLog.onBeforePutStatic(StaticUndoTarget.class, slotStr);
        StaticUndoTarget.sStr = "mutated-1";
        RewindStaticUndoLog.onBeforePutStatic(StaticUndoTarget.class, slotStr);
        StaticUndoTarget.sStr = "mutated-2";

        assertEquals(123, StaticUndoTarget.sInt);
        assertEquals(999L, StaticUndoTarget.sLong);
        assertFalse(StaticUndoTarget.sBool);
        assertEquals(-9.25d, StaticUndoTarget.sDouble);
        assertEquals("mutated-2", StaticUndoTarget.sStr);
        assertEquals(5, RewindStaticUndoLog.getDirtyCount());

        boolean clean = RewindStaticUndoLog.rollbackEpoch();
        assertTrue(clean);
        assertEquals(0, RewindStaticUndoLog.getDirtyCount());
        assertTrue(RewindStaticUndoLog.getLastRollbackNanos() < 1_000_000L,
                "Expected rollback < 1 ms, got " + RewindStaticUndoLog.getLastRollbackNanos() + " ns");

        assertEquals(11, StaticUndoTarget.sInt);
        assertEquals(222_222_222_222L, StaticUndoTarget.sLong);
        assertTrue(StaticUndoTarget.sBool);
        assertEquals(3.5d, StaticUndoTarget.sDouble);
        assertEquals("initial", StaticUndoTarget.sStr);

        // Also test bytecode transformed with -Drewind.staticUndoLog=true.
        String bcName = "wave2b/UndoBytecodeTarget";
        byte[] rawBytes = generateUndoBytecodeTargetBytes(bcName);
        String oldUndo = System.setProperty("rewind.staticUndoLog", "true");
        String oldGran = System.setProperty("rewind.granularity", "full");
        String oldCache = System.setProperty("rewind.bytecodeCache", "false");
        byte[] transformed;
        try {
            transformed = new RewindClassTransformer().transform(
                    Wave2BPerfAndUndoLogTest.class.getClassLoader(), bcName, null, null, rawBytes);
            assertNotNull(transformed);
        } finally {
            restoreProp("rewind.staticUndoLog", oldUndo);
            restoreProp("rewind.granularity", oldGran);
            restoreProp("rewind.bytecodeCache", oldCache);
        }

        ByteArrayClassLoader loader = new ByteArrayClassLoader(Wave2BPerfAndUndoLogTest.class.getClassLoader());
        Class<?> targetCls = loader.define("wave2b.UndoBytecodeTarget", transformed);
        Method getCount = targetCls.getMethod("getCount");
        Method getLabel = targetCls.getMethod("getLabel");
        Method mutate = targetCls.getMethod("mutate", int.class, String.class);

        assertEquals(10, getCount.invoke(null));
        assertEquals("orig", getLabel.invoke(null));

        RewindStaticUndoLog.beginEpoch();
        mutate.invoke(null, 77, "dirty");
        assertEquals(77, getCount.invoke(null));
        assertEquals("dirty", getLabel.invoke(null));
        assertTrue(RewindStaticUndoLog.rollbackEpoch());
        assertEquals(10, getCount.invoke(null));
        assertEquals("orig", getLabel.invoke(null));

        // Fallback when an unsafe class is marked -> rollbackEpoch() must return false.
        RewindStaticUndoLog.markUnsafeClass("wave2b/UnsafeClinitClass");
        assertTrue(RewindStaticUndoLog.hasUnsafeClass());
        RewindStaticUndoLog.beginEpoch();
        assertFalse(RewindStaticUndoLog.rollbackEpoch());
    }

    private static byte[] generateUndoBytecodeTargetBytes(String name) {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        cw.visit(V1_8, ACC_PUBLIC, name, null, "java/lang/Object", null);
        cw.visitField(ACC_PUBLIC | ACC_STATIC, "count", "I", null, null).visitEnd();
        cw.visitField(ACC_PUBLIC | ACC_STATIC, "label", "Ljava/lang/String;", null, null).visitEnd();

        MethodVisitor clinit = cw.visitMethod(ACC_STATIC, "<clinit>", "()V", null, null);
        clinit.visitCode();
        clinit.visitIntInsn(BIPUSH, 10);
        clinit.visitFieldInsn(PUTSTATIC, name, "count", "I");
        clinit.visitLdcInsn("orig");
        clinit.visitFieldInsn(PUTSTATIC, name, "label", "Ljava/lang/String;");
        clinit.visitInsn(RETURN);
        clinit.visitMaxs(0, 0);
        clinit.visitEnd();

        MethodVisitor mutate = cw.visitMethod(ACC_PUBLIC | ACC_STATIC, "mutate", "(ILjava/lang/String;)V", null, null);
        mutate.visitCode();
        mutate.visitVarInsn(ILOAD, 0);
        mutate.visitFieldInsn(PUTSTATIC, name, "count", "I");
        mutate.visitVarInsn(ALOAD, 1);
        mutate.visitFieldInsn(PUTSTATIC, name, "label", "Ljava/lang/String;");
        mutate.visitInsn(RETURN);
        mutate.visitMaxs(0, 0);
        mutate.visitEnd();

        MethodVisitor getCount = cw.visitMethod(ACC_PUBLIC | ACC_STATIC, "getCount", "()I", null, null);
        getCount.visitCode();
        getCount.visitFieldInsn(GETSTATIC, name, "count", "I");
        getCount.visitInsn(IRETURN);
        getCount.visitMaxs(0, 0);
        getCount.visitEnd();

        MethodVisitor getLabel = cw.visitMethod(ACC_PUBLIC | ACC_STATIC, "getLabel", "()Ljava/lang/String;", null, null);
        getLabel.visitCode();
        getLabel.visitFieldInsn(GETSTATIC, name, "label", "Ljava/lang/String;");
        getLabel.visitInsn(ARETURN);
        getLabel.visitMaxs(0, 0);
        getLabel.visitEnd();

        cw.visitEnd();
        return cw.toByteArray();
    }

    @Test
    void pctQuantumLeasePreservesBitIdenticalRunAndReplayParity(@TempDir Path tempDir) throws Exception {
        final Object sharedBox = new Object();
        Runnable workload = () -> {
            AtomicReference<Throwable> err = new AtomicReference<>();
            Runnable body = () -> {
                try {
                    for (int i = 0; i < 500; i++) {
                        RewindHooks.onStep("wave2b/LeaseWork", "LeaseWork.java", 10, "line");
                        RewindHooks.onFieldAccess(
                                sharedBox, "wave2b/LeaseWork", "counter", (i & 1) == 1, false, "LeaseWork.java", 11);
                    }
                } catch (Throwable t) {
                    err.set(t);
                }
            };
            RewindThread t1 = new RewindThread(body);
            RewindThread t2 = new RewindThread(body);
            t1.start();
            t2.start();
            try {
                RewindHooks.threadJoin(t1, "LeaseWork.java", 20);
                RewindHooks.threadJoin(t2, "LeaseWork.java", 21);
            } catch (InterruptedException e) {
                throw new RuntimeException(e);
            }
            assertNull(err.get());
        };

        // 1. Mode.RUN with Strategy.PCT (quantum lease active).
        Path runDir = tempDir.resolve("run");
        RewindScheduler.SessionConfig runCfg = new RewindScheduler.SessionConfig();
        runCfg.runDir = runDir;
        runCfg.mode = RewindScheduler.Mode.RUN;
        runCfg.strategy = RewindScheduler.Strategy.PCT;
        runCfg.seed = 17L;
        runCfg.depth = 3;
        runCfg.maxSteps = 50_000L;
        runCfg.recordManifest = false;

        RewindScheduler runSched = RewindScheduler.startSession(runCfg);
        long leasedSteps;
        RewindScheduler.SessionResult runResult;
        try {
            workload.run();
            leasedSteps = runSched.getTotalLeasedSteps();
        } finally {
            runResult = runSched.endSession(null);
        }
        assertEquals("pass", runResult.status);
        assertTrue(leasedSteps > 0L, "Expected PCT quantum lease to fire during 2-thread workload");

        // 2. Mode.REPLAY against exact saved schedule.bin (no PCT leases).
        Path replayDir = tempDir.resolve("replay");
        RewindScheduler.SessionConfig replayCfg = new RewindScheduler.SessionConfig();
        replayCfg.runDir = replayDir;
        replayCfg.mode = RewindScheduler.Mode.REPLAY;
        replayCfg.strategy = RewindScheduler.Strategy.PCT;
        replayCfg.seed = 17L;
        replayCfg.depth = 3;
        replayCfg.maxSteps = 50_000L;
        replayCfg.parentSchedulePath = runDir.resolve("schedule.bin");
        replayCfg.recordManifest = false;

        RewindScheduler replaySched = RewindScheduler.startSession(replayCfg);
        RewindScheduler.SessionResult replayResult;
        try {
            workload.run();
        } finally {
            replayResult = replaySched.endSession(null);
        }
        assertEquals("pass", replayResult.status);
        assertEquals(runResult.steps, replayResult.steps);
        assertEquals(runResult.eventCount, replayResult.eventCount);
        assertEquals(runResult.eventHash, replayResult.eventHash);

        // 3. Mode.FORK from forkFromStep = runResult.steps / 2 with same seed.
        long forkFromStep = runResult.steps / 2L;
        Path forkDir1 = tempDir.resolve("fork-1");
        RewindScheduler.SessionResult forkResult1 = runForkSession(forkDir1, runDir, forkFromStep, workload);
        assertEquals("pass", forkResult1.status);

        // Verify prefix events (0..forkFromStep) match Mode.RUN identically.
        List<String> runPrefix = readEventsUpToStep(runDir.resolve("events.jsonl"), forkFromStep);
        List<String> forkPrefix = readEventsUpToStep(forkDir1.resolve("events.jsonl"), forkFromStep);
        assertFalse(runPrefix.isEmpty());
        assertEquals(runPrefix, forkPrefix);

        // Verify deterministic Mode.FORK parity across identical fork invocations.
        Path forkDir2 = tempDir.resolve("fork-2");
        RewindScheduler.SessionResult forkResult2 = runForkSession(forkDir2, runDir, forkFromStep, workload);
        assertEquals("pass", forkResult2.status);
        assertEquals(forkResult1.steps, forkResult2.steps);
        assertEquals(forkResult1.eventCount, forkResult2.eventCount);
        assertEquals(forkResult1.eventHash, forkResult2.eventHash);
    }

    private static RewindScheduler.SessionResult runForkSession(
            Path forkDir,
            Path parentRunDir,
            long forkFromStep,
            Runnable workload
    ) throws Exception {
        RewindScheduler.SessionConfig forkCfg = new RewindScheduler.SessionConfig();
        forkCfg.runDir = forkDir;
        forkCfg.mode = RewindScheduler.Mode.FORK;
        forkCfg.strategy = RewindScheduler.Strategy.PCT;
        forkCfg.seed = 17L;
        forkCfg.depth = 3;
        forkCfg.maxSteps = 50_000L;
        forkCfg.forkFromStep = Long.valueOf(forkFromStep);
        forkCfg.parentSchedulePath = parentRunDir.resolve("schedule.bin");
        forkCfg.recordManifest = false;

        RewindScheduler sched = RewindScheduler.startSession(forkCfg);
        Throwable failure = null;
        RewindScheduler.SessionResult result;
        try {
            workload.run();
        } catch (Throwable t) {
            failure = t;
            throw t;
        } finally {
            result = sched.endSession(failure);
        }
        return result;
    }

    private static List<String> readEventsUpToStep(Path eventsPath, long maxStep) throws Exception {
        List<String> lines = Files.readAllLines(eventsPath, StandardCharsets.UTF_8);
        List<String> prefix = new ArrayList<>();
        for (String line : lines) {
            int idx = line.indexOf("\"step\":");
            if (idx < 0) {
                continue;
            }
            int start = idx + "\"step\":".length();
            int end = start;
            while (end < line.length() && Character.isDigit(line.charAt(end))) {
                end++;
            }
            long s = Long.parseLong(line.substring(start, end));
            if (s <= maxStep) {
                prefix.add(line);
            } else {
                break;
            }
        }
        return prefix;
    }

    @Test
    void snapshotControlPipeEmitsTargetStartAndKeypointStep(@TempDir Path tempDir) throws Exception {
        Path ctrlPipe = tempDir.resolve("ctrl.pipe");
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = tempDir.resolve("snap-run");
        cfg.mode = RewindScheduler.Mode.RUN;
        cfg.seed = 1L;
        cfg.snapshotControlPipe = ctrlPipe.toString();
        cfg.snapshotKeypointStep = 5L;
        cfg.recordManifest = false;

        RewindScheduler sched = RewindScheduler.startSession(cfg);
        RewindScheduler.SessionResult res;
        try {
            assertTrue(sched.markTargetStart("pkg.Test#foo", "method"));
            RewindThread worker = new RewindThread(() -> {
                for (int i = 0; i < 12; i++) {
                    RewindHooks.onStep("pkg/Test", "Test.java", 10 + i, "line");
                }
            });
            worker.start();
            RewindHooks.threadJoin(worker, "Test.java", 30);
        } finally {
            res = sched.endSession(null);
        }
        assertEquals("pass", res.status);
        assertTrue(res.steps > 10L);

        List<String> lines = Files.readAllLines(ctrlPipe, StandardCharsets.UTF_8);
        assertTrue(lines.contains("SNAPSHOT_READY 0"), "Expected SNAPSHOT_READY 0 in " + lines);
        assertTrue(lines.contains("SNAPSHOT_READY 5"), "Expected SNAPSHOT_READY 5 in " + lines);

        // Also test snapshotRestorePipe handshake ("RESTORE 99 1\n") does not throw and updates seed.
        Path ctrlPipe2 = tempDir.resolve("ctrl-restore.pipe");
        Path restorePipe = tempDir.resolve("restore.pipe");
        Files.writeString(restorePipe, "RESTORE 99 1\n", StandardCharsets.UTF_8);

        RewindScheduler.SessionConfig cfg2 = new RewindScheduler.SessionConfig();
        cfg2.runDir = tempDir.resolve("snap-restore-run");
        cfg2.mode = RewindScheduler.Mode.RUN;
        cfg2.seed = 1L;
        cfg2.snapshotControlPipe = ctrlPipe2.toString();
        cfg2.snapshotRestorePipe = restorePipe.toString();
        cfg2.snapshotKeypointStep = 5L;
        cfg2.recordManifest = false;

        RewindScheduler sched2 = RewindScheduler.startSession(cfg2);
        RewindScheduler.SessionResult res2;
        try {
            assertTrue(sched2.markTargetStart("pkg.Test#bar", "method"));
            RewindThread worker2 = new RewindThread(() -> {
                for (int i = 0; i < 12; i++) {
                    RewindHooks.onStep("pkg/Test", "Test.java", 10 + i, "line");
                }
            });
            worker2.start();
            RewindHooks.threadJoin(worker2, "Test.java", 30);
        } finally {
            res2 = sched2.endSession(null);
        }
        assertEquals("pass", res2.status);
        assertEquals(99L, cfg2.seed);
        List<String> lines2 = Files.readAllLines(ctrlPipe2, StandardCharsets.UTF_8);
        assertTrue(lines2.contains("SNAPSHOT_READY 0"));
        assertTrue(lines2.contains("SNAPSHOT_READY 5"));
    }

    @Test
    void surgicalStrategyUnitStateMachineAndDeadlockSafety() {
        String compact = "pkg/A#m#(Ljava/lang/String;)V@12:WINDOW_OPEN_AFTER,"
                + "pkg/A#w#()V@4:CONFLICT_WRITE";
        String json = "["
                + "{\"class\":\"pkg/A\",\"method\":\"m\",\"desc\":\"(Ljava/lang/String;)V\",\"bci\":12,\"role\":\"WINDOW_OPEN_AFTER\"},"
                + "{\"class\":\"pkg/A\",\"method\":\"w\",\"desc\":\"()V\",\"bci\":4,\"role\":\"CONFLICT_WRITE\"}"
                + "]";

        RewindSurgicalStrategy.TargetSpec compactSpec = RewindSurgicalStrategy.parse(compact);
        RewindSurgicalStrategy.TargetSpec jsonSpec = RewindSurgicalStrategy.parse(json);
        assertEquals(2, compactSpec.size());
        assertEquals(compactSpec.fingerprint(), jsonSpec.fingerprint());
        assertTrue(compactSpec.targetsClass("pkg/A"));
        assertTrue(compactSpec.targetsMethod("pkg/A", "m", "(Ljava/lang/String;)V"));
        assertFalse(compactSpec.targetsMethod("pkg/A", "m", "(I)V"));
        List<RewindSurgicalStrategy.TargetBci> roles =
                compactSpec.getRolesForBci("pkg/A", "m", "(Ljava/lang/String;)V", 12);
        assertEquals(1, roles.size());
        assertEquals(RewindSurgicalStrategy.Role.WINDOW_OPEN_AFTER, roles.get(0).role);

        // Seed 0 (seedMode == 0): park victim T0, steer to peer T1, let T1 run 1 write step on CONFLICT_WRITE, then release T0.
        RewindSurgicalStrategy strat0 = new RewindSurgicalStrategy(compactSpec, 0L);
        strat0.onWindowOpenAfter(0, "s0", 2);
        assertTrue(strat0.isWindowActive());
        assertEquals(0, strat0.getParkedTid());
        assertEquals(1, strat0.selectPreferredTid(new int[]{0, 1}, 0));

        strat0.onConflictWrite(1, "s1");
        assertFalse(strat0.isWindowActive());
        assertEquals(-1, strat0.getParkedTid());
        assertEquals(1, strat0.getConflictHits());
        assertEquals(1, strat0.selectPreferredTid(new int[]{0, 1}, 1));
        assertEquals(0, strat0.selectPreferredTid(new int[]{0, 1}, 1));
        strat0.onWindowCloseBefore(0, "s2");

        // Seed 1 (seedMode == 1): park victim T0, release T0 immediately before peer's write on CONFLICT_WRITE.
        RewindSurgicalStrategy strat1 = new RewindSurgicalStrategy(compactSpec, 1L);
        strat1.onWindowOpenAfter(0, "s0", 2);
        assertEquals(0, strat1.getParkedTid());
        strat1.onConflictWrite(1, "s1");
        assertFalse(strat1.isWindowActive());
        assertEquals(0, strat1.selectPreferredTid(new int[]{0, 1}, 1));

        // Deadlock safety 1: single runnable thread must NOT park.
        RewindSurgicalStrategy singleStrat = new RewindSurgicalStrategy(compactSpec, 0L);
        singleStrat.onWindowOpenAfter(0, "s0", 1);
        assertFalse(singleStrat.isWindowActive());
        assertEquals(-1, singleStrat.getParkedTid());

        // Deadlock safety 2: parked victim must unpark safely if no peer is runnable.
        RewindSurgicalStrategy noPeerStrat = new RewindSurgicalStrategy(compactSpec, 0L);
        noPeerStrat.onWindowOpenAfter(0, "s0", 2);
        assertTrue(noPeerStrat.isWindowActive());
        assertEquals(-1, noPeerStrat.selectPreferredTid(new int[]{0}, 0));
        assertFalse(noPeerStrat.isWindowActive());

        // Deadlock safety 3: parked victim must unpark safely when park budget expires (512 steps).
        RewindSurgicalStrategy budgetStrat = new RewindSurgicalStrategy(compactSpec, 0L);
        budgetStrat.onWindowOpenAfter(0, "s0", 2);
        assertTrue(budgetStrat.isWindowActive());
        for (int i = 0; i < 512; i++) {
            assertEquals(1, budgetStrat.selectPreferredTid(new int[]{0, 1}, 0));
        }
        assertEquals(-1, budgetStrat.selectPreferredTid(new int[]{0, 1}, 0));
        assertFalse(budgetStrat.isWindowActive());
    }

    @Test
    void fastPureHashCodeAndReflectiveInvalidationHooks(@TempDir Path tempDir) throws Exception {
        assertEquals(0, RewindHooks.objectHashCode(null));
        assertEquals("hello".hashCode(), RewindHooks.objectHashCode("hello"));
        assertEquals(Integer.valueOf(42).hashCode(), RewindHooks.objectHashCode(Integer.valueOf(42)));
        assertEquals(Long.valueOf(123456789L).hashCode(), RewindHooks.objectHashCode(Long.valueOf(123456789L)));
        UUID uuid = new UUID(0x1234L, 0x5678L);
        assertEquals(uuid.hashCode(), RewindHooks.objectHashCode(uuid));

        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = tempDir.resolve("hash-run");
        cfg.mode = RewindScheduler.Mode.RUN;
        cfg.seed = 42L;
        cfg.recordManifest = false;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        try {
            Object plain = new Object();
            int h1 = RewindHooks.objectHashCode(plain);
            int h2 = RewindHooks.objectHashCode(plain);
            assertEquals(h1, h2);
            assertEquals(RewindHooks.identityHashCode(plain), h1);
            assertEquals("world".hashCode(), RewindHooks.objectHashCode("world"));
            assertEquals(Integer.valueOf(7).hashCode(), RewindHooks.objectHashCode(Integer.valueOf(7)));
        } finally {
            assertEquals("pass", sched.endSession(null).status);
        }

        // Reflective invalidation hooks.
        String targetOwner = "dev/rewind/rt/Wave2BPerfAndUndoLogTest$StaticUndoTarget";
        RewindHooks.resetInvalidatedFieldsForTest();
        assertFalse(RewindHooks.ANY_FIELD_INVALIDATED);
        assertFalse(RewindHooks.isFieldInvalidated(targetOwner, "sInt"));

        Field f = StaticUndoTarget.class.getDeclaredField("sInt");
        RewindHooks.onFieldSetAccessible(f, false);
        assertFalse(RewindHooks.ANY_FIELD_INVALIDATED);

        RewindHooks.onFieldSetAccessible(f, true);
        assertTrue(RewindHooks.ANY_FIELD_INVALIDATED);
        assertTrue(RewindHooks.isFieldInvalidated(targetOwner, "sInt"));

        RewindHooks.resetInvalidatedFieldsForTest();
        assertFalse(RewindHooks.ANY_FIELD_INVALIDATED);
        assertFalse(RewindHooks.isFieldInvalidated(targetOwner, "sInt"));

        RewindHooks.onLookupFindSetter(StaticUndoTarget.class, "sLong");
        assertTrue(RewindHooks.ANY_FIELD_INVALIDATED);
        assertTrue(RewindHooks.isFieldInvalidated(targetOwner, "sLong"));

        RewindHooks.resetInvalidatedFieldsForTest();
        RewindHooks.onUnsafePutField(new Object(), 16L);
        assertTrue(RewindHooks.ANY_FIELD_INVALIDATED);
        assertTrue(RewindHooks.isFieldInvalidated("any/Owner", "anyField"));

        RewindHooks.resetInvalidatedFieldsForTest();
        assertFalse(RewindHooks.ANY_FIELD_INVALIDATED);
        assertFalse(RewindHooks.isFieldInvalidated("any/Owner", "anyField"));
    }
}
