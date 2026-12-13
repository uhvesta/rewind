package dev.rewind.agent;

import dev.rewind.rt.RewindCountDownLatch;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindThread;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;
import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.Label;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.tree.AbstractInsnNode;
import org.objectweb.asm.tree.ClassNode;
import org.objectweb.asm.tree.FieldInsnNode;
import org.objectweb.asm.tree.JumpInsnNode;
import org.objectweb.asm.tree.LdcInsnNode;
import org.objectweb.asm.tree.MethodInsnNode;
import org.objectweb.asm.tree.MethodNode;

import java.lang.reflect.Field;
import java.lang.reflect.Method;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Collections;
import java.util.List;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.ConcurrentLinkedQueue;
import java.util.concurrent.Future;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicReference;

import static org.junit.jupiter.api.Assertions.*;
import static org.objectweb.asm.Opcodes.*;

@Timeout(value = 60, unit = TimeUnit.SECONDS)
class LoopAnalysisAndTransformPerfTest {

    private static final String HOOKS_OWNER = "dev/rewind/rt/RewindHooks";

    private final ClassLoader testLoader =
            new ClassLoader(LoopAnalysisAndTransformPerfTest.class.getClassLoader()) {};

    @BeforeEach
    @AfterEach
    void resetAllCaches() {
        ClassSummaryIndex.resetCacheForTest();
        RewindHooks.resetInvalidatedFieldsForTest();
        PreTransformedJarCache.resetForTests();
        BytecodeCache.resetForTests();
    }

    private static void restoreProp(String key, String prev) {
        if (prev == null) {
            System.clearProperty(key);
        } else {
            System.setProperty(key, prev);
        }
    }

    private static void setOrClearProp(String key, String val) {
        if (val == null) {
            System.clearProperty(key);
        } else {
            System.setProperty(key, val);
        }
    }

    private static byte[] transformClass(
            ClassLoader loader,
            String internalName,
            byte[] rawBytes,
            String granularity,
            String strategy,
            String targetBciSet
    ) {
        String oldGran = System.getProperty("rewind.granularity");
        String oldStrat = System.getProperty("rewind.strategy");
        String oldTarget = System.getProperty("rewind.targetBciSet");
        String oldCache = System.getProperty("rewind.bytecodeCache");
        try {
            setOrClearProp("rewind.granularity", granularity);
            setOrClearProp("rewind.strategy", strategy);
            setOrClearProp("rewind.targetBciSet", targetBciSet);
            System.setProperty("rewind.bytecodeCache", "false");
            ClassSummaryIndex.resetCacheForTest();
            byte[] transformed = new RewindClassTransformer()
                    .transform(loader, internalName, null, null, rawBytes);
            assertNotNull(transformed, "Transformer returned null for " + internalName);
            return transformed;
        } finally {
            restoreProp("rewind.granularity", oldGran);
            restoreProp("rewind.strategy", oldStrat);
            restoreProp("rewind.targetBciSet", oldTarget);
            restoreProp("rewind.bytecodeCache", oldCache);
            ClassSummaryIndex.resetCacheForTest();
        }
    }

    private static ClassNode parseClass(byte[] bytes) {
        ClassNode cn = new ClassNode();
        new ClassReader(bytes).accept(cn, 0);
        return cn;
    }

    private static MethodNode findMethod(ClassNode cn, String name) {
        for (MethodNode m : cn.methods) {
            if (name.equals(m.name)) {
                return m;
            }
        }
        fail("Missing method " + name + " in " + cn.name);
        return null;
    }

    private static int countMethodCalls(MethodNode m, String owner, String methodName) {
        int count = 0;
        for (AbstractInsnNode insn = m.instructions.getFirst(); insn != null; insn = insn.getNext()) {
            if (insn instanceof MethodInsnNode) {
                MethodInsnNode min = (MethodInsnNode) insn;
                if (owner.equals(min.owner) && methodName.equals(min.name)) {
                    count++;
                }
            }
        }
        return count;
    }

    private static int findFieldInsnBci(
            MethodNode method,
            TwoPassMethodAnalyzer.MethodAnalysis analysis,
            int targetOpcode
    ) {
        int ord = 0;
        for (AbstractInsnNode insn = method.instructions.getFirst(); insn != null; insn = insn.getNext()) {
            int op = insn.getOpcode();
            if (op >= 0) {
                if (op == targetOpcode && insn instanceof FieldInsnNode) {
                    return analysis.getBciForRealInsn(ord);
                }
                ord++;
            }
        }
        return -1;
    }

    private static AbstractInsnNode nextRealInsn(AbstractInsnNode insn) {
        AbstractInsnNode cur = insn != null ? insn.getNext() : null;
        while (cur != null && cur.getOpcode() < 0) {
            cur = cur.getNext();
        }
        return cur;
    }

    private static AbstractInsnNode prevRealInsn(AbstractInsnNode insn) {
        AbstractInsnNode cur = insn != null ? insn.getPrevious() : null;
        while (cur != null && cur.getOpcode() < 0) {
            cur = cur.getPrevious();
        }
        return cur;
    }

    private static void emitDefaultConstructor(ClassWriter cw) {
        MethodVisitor init = cw.visitMethod(ACC_PUBLIC, "<init>", "()V", null, null);
        init.visitCode();
        init.visitVarInsn(ALOAD, 0);
        init.visitMethodInsn(INVOKESPECIAL, "java/lang/Object", "<init>", "()V", false);
        init.visitInsn(RETURN);
        init.visitMaxs(0, 0);
        init.visitEnd();
    }

    @Test
    void pf03ConcurrentCollectionSpinLoopKeepsBackEdgeHook() throws Exception {
        String internalName = "perf/SpinLoops";
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(V11, ACC_PUBLIC | ACC_FINAL, internalName, null, "java/lang/Object", null);

        // while (q.poll() == null) {}
        {
            MethodVisitor mv = cw.visitMethod(
                    ACC_PUBLIC | ACC_STATIC,
                    "spinPollClq",
                    "(Ljava/util/concurrent/ConcurrentLinkedQueue;)V",
                    null,
                    null);
            mv.visitCode();
            Label loop = new Label();
            mv.visitLabel(loop);
            mv.visitVarInsn(ALOAD, 0);
            mv.visitMethodInsn(
                    INVOKEVIRTUAL,
                    "java/util/concurrent/ConcurrentLinkedQueue",
                    "poll",
                    "()Ljava/lang/Object;",
                    false);
            mv.visitJumpInsn(IFNULL, loop);
            mv.visitInsn(RETURN);
            mv.visitMaxs(0, 0);
            mv.visitEnd();
        }

        // while (!m.containsKey(k)) {}
        {
            MethodVisitor mv = cw.visitMethod(
                    ACC_PUBLIC | ACC_STATIC,
                    "spinContainsChm",
                    "(Ljava/util/concurrent/ConcurrentHashMap;Ljava/lang/Object;)V",
                    null,
                    null);
            mv.visitCode();
            Label loop = new Label();
            mv.visitLabel(loop);
            mv.visitVarInsn(ALOAD, 0);
            mv.visitVarInsn(ALOAD, 1);
            mv.visitMethodInsn(
                    INVOKEVIRTUAL,
                    "java/util/concurrent/ConcurrentHashMap",
                    "containsKey",
                    "(Ljava/lang/Object;)Z",
                    false);
            mv.visitJumpInsn(IFEQ, loop);
            mv.visitInsn(RETURN);
            mv.visitMaxs(0, 0);
            mv.visitEnd();
        }

        // while (!f.isDone()) {}
        {
            MethodVisitor mv = cw.visitMethod(
                    ACC_PUBLIC | ACC_STATIC,
                    "spinFutureIsDone",
                    "(Ljava/util/concurrent/Future;)V",
                    null,
                    null);
            mv.visitCode();
            Label loop = new Label();
            mv.visitLabel(loop);
            mv.visitVarInsn(ALOAD, 0);
            mv.visitMethodInsn(
                    INVOKEINTERFACE,
                    "java/util/concurrent/Future",
                    "isDone",
                    "()Z",
                    true);
            mv.visitJumpInsn(IFEQ, loop);
            mv.visitInsn(RETURN);
            mv.visitMaxs(0, 0);
            mv.visitEnd();
        }

        // Control: while (!b.get()) {} (AtomicBoolean.get is a scheduler yield point)
        {
            MethodVisitor mv = cw.visitMethod(
                    ACC_PUBLIC | ACC_STATIC,
                    "spinAtomicGet",
                    "(Ljava/util/concurrent/atomic/AtomicBoolean;)V",
                    null,
                    null);
            mv.visitCode();
            Label loop = new Label();
            mv.visitLabel(loop);
            mv.visitVarInsn(ALOAD, 0);
            mv.visitMethodInsn(
                    INVOKEVIRTUAL,
                    "java/util/concurrent/atomic/AtomicBoolean",
                    "get",
                    "()Z",
                    false);
            mv.visitJumpInsn(IFEQ, loop);
            mv.visitInsn(RETURN);
            mv.visitMaxs(0, 0);
            mv.visitEnd();
        }

        cw.visitEnd();
        byte[] raw = cw.toByteArray();

        TwoPassMethodAnalyzer.ClassAnalysis analysis = TwoPassMethodAnalyzer.analyze(
                raw, ClassSummaryIndex.empty(), false, false, false, false, false, null);

        assertFalse(
                analysis.getMethod("spinPollClq", "(Ljava/util/concurrent/ConcurrentLinkedQueue;)V")
                        .syncFreeLoopBackEdgeIndices.isEmpty(),
                "ConcurrentLinkedQueue.poll spin loop must retain sync-free back-edge");
        assertFalse(
                analysis.getMethod("spinContainsChm", "(Ljava/util/concurrent/ConcurrentHashMap;Ljava/lang/Object;)V")
                        .syncFreeLoopBackEdgeIndices.isEmpty(),
                "ConcurrentHashMap.containsKey spin loop must retain sync-free back-edge");
        assertFalse(
                analysis.getMethod("spinFutureIsDone", "(Ljava/util/concurrent/Future;)V")
                        .syncFreeLoopBackEdgeIndices.isEmpty(),
                "Future.isDone spin loop must retain sync-free back-edge");
        assertTrue(
                analysis.getMethod("spinAtomicGet", "(Ljava/util/concurrent/atomic/AtomicBoolean;)V")
                        .syncFreeLoopBackEdgeIndices.isEmpty(),
                "AtomicBoolean.get spin loop is already a yield point and must NOT have sync-free back-edges");

        byte[] transformed = transformClass(testLoader, internalName, raw, "full", null, null);
        ClassNode txNode = parseClass(transformed);

        assertEquals(1, countMethodCalls(findMethod(txNode, "spinPollClq"), HOOKS_OWNER, "onLoopBackEdge"));
        assertEquals(1, countMethodCalls(findMethod(txNode, "spinContainsChm"), HOOKS_OWNER, "onLoopBackEdge"));
        assertEquals(1, countMethodCalls(findMethod(txNode, "spinFutureIsDone"), HOOKS_OWNER, "onLoopBackEdge"));
        assertEquals(0, countMethodCalls(findMethod(txNode, "spinAtomicGet"), HOOKS_OWNER, "onLoopBackEdge"));

        Class<?> cls = JvmsemTestSupport.define("perf.SpinLoops", transformed);
        ConcurrentLinkedQueue<String> clq = new ConcurrentLinkedQueue<>();
        clq.add("item");
        cls.getMethod("spinPollClq", ConcurrentLinkedQueue.class).invoke(null, clq);

        ConcurrentHashMap<String, String> chm = new ConcurrentHashMap<>();
        chm.put("k", "v");
        cls.getMethod("spinContainsChm", ConcurrentHashMap.class, Object.class).invoke(null, chm, "k");

        Future<String> doneFuture = CompletableFuture.completedFuture("ok");
        cls.getMethod("spinFutureIsDone", Future.class).invoke(null, doneFuture);

        cls.getMethod("spinAtomicGet", AtomicBoolean.class).invoke(null, new AtomicBoolean(true));
    }

    @Test
    void pf03SwitchBackEdgeGetsLoopHook() throws Exception {
        String internalName = "perf/SwitchLoops";
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(V11, ACC_PUBLIC | ACC_FINAL, internalName, null, "java/lang/Object", null);

        // tableSwitchLoop(int n): case 0..2 jump backward to loopTarget (n--), default exits returning n.
        {
            MethodVisitor mv = cw.visitMethod(ACC_PUBLIC | ACC_STATIC, "tableSwitchLoop", "(I)I", null, null);
            mv.visitCode();
            Label loopTarget = new Label();
            Label dispatch = new Label();
            Label exit = new Label();
            mv.visitJumpInsn(GOTO, dispatch);
            mv.visitLabel(loopTarget);
            mv.visitIincInsn(0, -1);
            mv.visitLabel(dispatch);
            mv.visitVarInsn(ILOAD, 0);
            mv.visitTableSwitchInsn(0, 2, exit, loopTarget, loopTarget, loopTarget);
            mv.visitLabel(exit);
            mv.visitVarInsn(ILOAD, 0);
            mv.visitInsn(IRETURN);
            mv.visitMaxs(0, 0);
            mv.visitEnd();
        }

        // lookupSwitchLoop(int n): case 1, 2, 10 jump backward to loopTarget (n--), default exits returning n.
        {
            MethodVisitor mv = cw.visitMethod(ACC_PUBLIC | ACC_STATIC, "lookupSwitchLoop", "(I)I", null, null);
            mv.visitCode();
            Label loopTarget = new Label();
            Label dispatch = new Label();
            Label exit = new Label();
            mv.visitJumpInsn(GOTO, dispatch);
            mv.visitLabel(loopTarget);
            mv.visitIincInsn(0, -1);
            mv.visitLabel(dispatch);
            mv.visitVarInsn(ILOAD, 0);
            mv.visitLookupSwitchInsn(
                    exit,
                    new int[]{1, 2, 10},
                    new Label[]{loopTarget, loopTarget, loopTarget});
            mv.visitLabel(exit);
            mv.visitVarInsn(ILOAD, 0);
            mv.visitInsn(IRETURN);
            mv.visitMaxs(0, 0);
            mv.visitEnd();
        }

        cw.visitEnd();
        byte[] raw = cw.toByteArray();

        TwoPassMethodAnalyzer.ClassAnalysis analysis = TwoPassMethodAnalyzer.analyze(
                raw, ClassSummaryIndex.empty(), false, false, false, false, false, null);

        assertFalse(
                analysis.getMethod("tableSwitchLoop", "(I)I").syncFreeLoopBackEdgeIndices.isEmpty(),
                "TABLESWITCH with backward target label must be detected as sync-free loop back-edge");
        assertFalse(
                analysis.getMethod("lookupSwitchLoop", "(I)I").syncFreeLoopBackEdgeIndices.isEmpty(),
                "LOOKUPSWITCH with backward target label must be detected as sync-free loop back-edge");

        byte[] transformed = transformClass(testLoader, internalName, raw, "full", null, null);
        ClassNode txNode = parseClass(transformed);

        assertEquals(1, countMethodCalls(findMethod(txNode, "tableSwitchLoop"), HOOKS_OWNER, "onLoopBackEdge"));
        assertEquals(1, countMethodCalls(findMethod(txNode, "lookupSwitchLoop"), HOOKS_OWNER, "onLoopBackEdge"));

        Class<?> cls = JvmsemTestSupport.define("perf.SwitchLoops", transformed);
        Method tableM = cls.getMethod("tableSwitchLoop", int.class);
        Method lookupM = cls.getMethod("lookupSwitchLoop", int.class);

        assertEquals(-1, tableM.invoke(null, 0));
        assertEquals(-1, tableM.invoke(null, 2));
        assertEquals(9, lookupM.invoke(null, 10));
        assertEquals(0, lookupM.invoke(null, 2));
    }

    @Test
    void pf03ConditionalBackEdgeOnlyHooksWhenTaken(@TempDir Path dir) throws Exception {
        String internalName = "perf/CondLoop";
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(V11, ACC_PUBLIC | ACC_FINAL, internalName, null, "java/lang/Object", null);

        // do { n--; } while (n > 0); return n;
        MethodVisitor mv = cw.visitMethod(ACC_PUBLIC | ACC_STATIC, "countDown", "(I)I", null, null);
        mv.visitCode();
        Label loopStart = new Label();
        mv.visitLabel(loopStart);
        mv.visitIincInsn(0, -1);
        mv.visitVarInsn(ILOAD, 0);
        mv.visitJumpInsn(IFGT, loopStart);
        mv.visitVarInsn(ILOAD, 0);
        mv.visitInsn(IRETURN);
        mv.visitMaxs(0, 0);
        mv.visitEnd();

        cw.visitEnd();
        byte[] raw = cw.toByteArray();

        TwoPassMethodAnalyzer.ClassAnalysis analysis = TwoPassMethodAnalyzer.analyze(
                raw, ClassSummaryIndex.empty(), false, false, false, false, false, null);
        assertEquals(1, analysis.getMethod("countDown", "(I)I").syncFreeLoopBackEdgeIndices.size());

        byte[] transformed = transformClass(testLoader, internalName, raw, "full", null, null);
        ClassNode txNode = parseClass(transformed);
        MethodNode txCountDown = findMethod(txNode, "countDown");
        assertEquals(1, countMethodCalls(txCountDown, HOOKS_OWNER, "onLoopBackEdge"));

        // Verify exact transformed CFG: IFLE skip; LDC <loc>; INVOKESTATIC onLoopBackEdge; GOTO loopStart; LABEL skip
        MethodInsnNode hookCall = null;
        for (AbstractInsnNode insn = txCountDown.instructions.getFirst(); insn != null; insn = insn.getNext()) {
            if (insn instanceof MethodInsnNode) {
                MethodInsnNode min = (MethodInsnNode) insn;
                if (HOOKS_OWNER.equals(min.owner) && "onLoopBackEdge".equals(min.name)) {
                    hookCall = min;
                    break;
                }
            }
        }
        assertNotNull(hookCall, "Expected onLoopBackEdge call in countDown");

        AbstractInsnNode ldcNode = prevRealInsn(hookCall);
        assertTrue(ldcNode instanceof LdcInsnNode, "Expected LDC loc before onLoopBackEdge");
        AbstractInsnNode branchNode = prevRealInsn(ldcNode);
        assertTrue(branchNode instanceof JumpInsnNode, "Expected negated branch before onLoopBackEdge");
        JumpInsnNode negatedBranch = (JumpInsnNode) branchNode;
        assertEquals(IFLE, negatedBranch.getOpcode(), "IFGT must be negated to IFLE around hook");

        AbstractInsnNode gotoNode = nextRealInsn(hookCall);
        assertTrue(gotoNode instanceof JumpInsnNode, "Expected GOTO after onLoopBackEdge");
        JumpInsnNode backGoto = (JumpInsnNode) gotoNode;
        assertEquals(GOTO, backGoto.getOpcode());

        // Label immediately following GOTO must be the IFLE skip target, and backGoto target must be before IINC.
        boolean foundSkipLabel = false;
        for (AbstractInsnNode after = backGoto.getNext(); after != null && after.getOpcode() < 0; after = after.getNext()) {
            if (after == negatedBranch.label) {
                foundSkipLabel = true;
                break;
            }
        }
        assertTrue(foundSkipLabel, "IFLE target must be the skip label immediately after GOTO loopStart");

        int loopStartIdx = txCountDown.instructions.indexOf(backGoto.label);
        int gotoIdx = txCountDown.instructions.indexOf(backGoto);
        assertTrue(loopStartIdx >= 0 && loopStartIdx < gotoIdx, "GOTO must jump backward to loopStart");

        Class<?> cls = JvmsemTestSupport.define("perf.CondLoop", transformed);
        Method countDownM = cls.getMethod("countDown", int.class);

        // Session 1: 35 calls to countDown(1) (0 back-edges each) + 1 call to countDown(5) (4 back-edges)
        // With a second live RewindThread, fast-skip is disabled; still 0 loop.backedge events can fire.
        Path untakenDir = dir.resolve("untaken");
        RewindScheduler.SessionConfig cfg1 = new RewindScheduler.SessionConfig();
        cfg1.runDir = untakenDir;
        cfg1.mode = RewindScheduler.Mode.RUN;
        cfg1.strategy = RewindScheduler.Strategy.PCT;
        cfg1.seed = 1L;
        cfg1.recordManifest = false;

        RewindScheduler sched1 = RewindScheduler.startSession(cfg1);
        try {
            RewindCountDownLatch workerDone = new RewindCountDownLatch(1);
            AtomicReference<Throwable> err = new AtomicReference<>();
            RewindThread worker = new RewindThread(() -> {
                try {
                    for (int i = 0; i < 35; i++) {
                        assertEquals(0, countDownM.invoke(null, 1));
                    }
                    assertEquals(0, countDownM.invoke(null, 5));
                } catch (Throwable t) {
                    err.set(t);
                } finally {
                    workerDone.countDown();
                }
            });
            RewindThread companion = new RewindThread(() -> {
                try {
                    workerDone.await();
                } catch (Throwable t) {
                    err.set(t);
                }
            });
            worker.start();
            companion.start();
            RewindHooks.threadJoin(worker, "CondLoopTest.java", 1);
            RewindHooks.threadJoin(companion, "CondLoopTest.java", 2);
            assertNull(err.get());
        } finally {
            RewindScheduler.SessionResult res1 = sched1.endSession(null);
            assertEquals("pass", res1.status);
        }

        String untakenEvents = Files.readString(untakenDir.resolve("events.jsonl"), StandardCharsets.UTF_8);
        assertFalse(
                untakenEvents.contains("loop.backedge"),
                "countDown(1) must not execute onLoopBackEdge when the conditional back-edge is not taken");

        // Session 2: countDown(33) takes the back-edge 32 times and does trigger loop.backedge.
        Path takenDir = dir.resolve("taken");
        RewindScheduler.SessionConfig cfg2 = new RewindScheduler.SessionConfig();
        cfg2.runDir = takenDir;
        cfg2.mode = RewindScheduler.Mode.RUN;
        cfg2.strategy = RewindScheduler.Strategy.PCT;
        cfg2.seed = 1L;
        cfg2.recordManifest = false;

        RewindScheduler sched2 = RewindScheduler.startSession(cfg2);
        try {
            RewindCountDownLatch workerDone = new RewindCountDownLatch(1);
            AtomicReference<Throwable> err = new AtomicReference<>();
            RewindThread worker = new RewindThread(() -> {
                try {
                    assertEquals(0, countDownM.invoke(null, 33));
                } catch (Throwable t) {
                    err.set(t);
                } finally {
                    workerDone.countDown();
                }
            });
            RewindThread companion = new RewindThread(() -> {
                try {
                    workerDone.await();
                } catch (Throwable t) {
                    err.set(t);
                }
            });
            worker.start();
            companion.start();
            RewindHooks.threadJoin(worker, "CondLoopTest.java", 3);
            RewindHooks.threadJoin(companion, "CondLoopTest.java", 4);
            assertNull(err.get());
        } finally {
            RewindScheduler.SessionResult res2 = sched2.endSession(null);
            assertEquals("pass", res2.status);
        }

        String takenEvents = Files.readString(takenDir.resolve("events.jsonl"), StandardCharsets.UTF_8);
        assertTrue(
                takenEvents.contains("loop.backedge"),
                "countDown(33) takes 32 back-edges and must emit loop.backedge");
    }

    @Test
    void pf04ManyBackwardJumpsAnalyzeInLinearTime() {
        String internalName = "perf/ManyLoops";
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(V11, ACC_PUBLIC | ACC_FINAL, internalName, null, "java/lang/Object", null);

        MethodVisitor mv = cw.visitMethod(
                ACC_PUBLIC | ACC_STATIC,
                "manyLoops",
                "(Ljava/lang/Object;)I",
                null,
                null);
        mv.visitCode();
        mv.visitInsn(ICONST_0);
        mv.visitVarInsn(ISTORE, 2);

        // 500 pure local-only loops with varying lengths of integer arithmetic before backward IFNE.
        for (int k = 0; k < 500; k++) {
            Label head = new Label();
            mv.visitInsn(ICONST_1);
            mv.visitVarInsn(ISTORE, 1);
            mv.visitLabel(head);
            int steps = (k % 5) + 1;
            for (int s = 0; s < steps; s++) {
                mv.visitIincInsn(2, 1);
            }
            mv.visitIincInsn(1, -1);
            mv.visitVarInsn(ILOAD, 1);
            mv.visitJumpInsn(IFNE, head);
        }

        // 100 monitor-spanning backward jumps.
        for (int k = 0; k < 100; k++) {
            Label head = new Label();
            mv.visitInsn(ICONST_1);
            mv.visitVarInsn(ISTORE, 1);
            mv.visitLabel(head);
            mv.visitVarInsn(ALOAD, 0);
            mv.visitInsn(MONITORENTER);
            mv.visitIincInsn(2, 1);
            mv.visitVarInsn(ALOAD, 0);
            mv.visitInsn(MONITOREXIT);
            mv.visitIincInsn(1, -1);
            mv.visitVarInsn(ILOAD, 1);
            mv.visitJumpInsn(IFNE, head);
        }

        mv.visitVarInsn(ILOAD, 2);
        mv.visitInsn(IRETURN);
        mv.visitMaxs(0, 0);
        mv.visitEnd();
        cw.visitEnd();

        byte[] raw = cw.toByteArray();

        // Collect real instruction ordinals of the 500 pure vs 100 monitor-spanning backward jumps.
        ClassNode cn = parseClass(raw);
        MethodNode mn = findMethod(cn, "manyLoops");
        List<Integer> allBackwardJumpOrdinals = new ArrayList<>();
        int ord = 0;
        for (AbstractInsnNode insn = mn.instructions.getFirst(); insn != null; insn = insn.getNext()) {
            if (insn.getOpcode() >= 0) {
                if (insn instanceof JumpInsnNode) {
                    JumpInsnNode jin = (JumpInsnNode) insn;
                    if (mn.instructions.indexOf(jin.label) < mn.instructions.indexOf(jin)) {
                        allBackwardJumpOrdinals.add(Integer.valueOf(ord));
                    }
                }
                ord++;
            }
        }
        assertEquals(600, allBackwardJumpOrdinals.size());
        List<Integer> pureBackEdgeOrdinals = allBackwardJumpOrdinals.subList(0, 500);
        List<Integer> monitorBackEdgeOrdinals = allBackwardJumpOrdinals.subList(500, 600);

        long startNs = System.nanoTime();
        TwoPassMethodAnalyzer.ClassAnalysis analysis = TwoPassMethodAnalyzer.analyze(
                raw, ClassSummaryIndex.empty(), false, false, false, false, false, null);
        long elapsedNs = System.nanoTime() - startNs;

        TwoPassMethodAnalyzer.MethodAnalysis ma = analysis.getMethod("manyLoops", "(Ljava/lang/Object;)I");
        assertNotNull(ma);
        assertEquals(500, ma.syncFreeLoopBackEdgeIndices.size(), "Expected exact 500 sync-free back-edges");
        assertTrue(ma.syncFreeLoopBackEdgeIndices.containsAll(pureBackEdgeOrdinals));
        assertTrue(Collections.disjoint(ma.syncFreeLoopBackEdgeIndices, monitorBackEdgeOrdinals));
        assertTrue(
                elapsedNs < TimeUnit.SECONDS.toNanos(5),
                "TwoPassMethodAnalyzer took too long on 600 backward jumps: "
                        + TimeUnit.NANOSECONDS.toMillis(elapsedNs) + " ms");
    }

    @Test
    void pf08SurgicalModeUsesComputeMaxsOnNonTargetedClasses() throws Exception {
        String targetName = "perf/TargetedClass";
        ClassWriter targetCw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        targetCw.visit(V11, ACC_PUBLIC, targetName, null, "java/lang/Object", null);
        targetCw.visitField(ACC_PUBLIC, "x", "I", null, null).visitEnd();
        emitDefaultConstructor(targetCw);
        {
            MethodVisitor mv = targetCw.visitMethod(ACC_PUBLIC, "bump", "()V", null, null);
            mv.visitCode();
            mv.visitVarInsn(ALOAD, 0);
            mv.visitVarInsn(ALOAD, 0);
            mv.visitFieldInsn(GETFIELD, targetName, "x", "I");
            mv.visitInsn(ICONST_1);
            mv.visitInsn(IADD);
            mv.visitFieldInsn(PUTFIELD, targetName, "x", "I");
            mv.visitInsn(RETURN);
            mv.visitMaxs(0, 0);
            mv.visitEnd();
        }
        targetCw.visitEnd();
        byte[] targetRaw = targetCw.toByteArray();

        String helperName = "perf/UntargetedHelper";
        ClassWriter helperCw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        helperCw.visit(V11, ACC_PUBLIC, helperName, null, "java/lang/Object", null);
        helperCw.visitField(ACC_PUBLIC, "count", "I", null, null).visitEnd();
        emitDefaultConstructor(helperCw);
        {
            // public int compute(int a, int b) { if (a > b) { this.count = a; return a; } return b; }
            MethodVisitor mv = helperCw.visitMethod(ACC_PUBLIC, "compute", "(II)I", null, null);
            mv.visitCode();
            Label elseLbl = new Label();
            mv.visitVarInsn(ILOAD, 1);
            mv.visitVarInsn(ILOAD, 2);
            mv.visitJumpInsn(IF_ICMPLE, elseLbl);
            mv.visitVarInsn(ALOAD, 0);
            mv.visitVarInsn(ILOAD, 1);
            mv.visitFieldInsn(PUTFIELD, helperName, "count", "I");
            mv.visitVarInsn(ILOAD, 1);
            mv.visitInsn(IRETURN);
            mv.visitLabel(elseLbl);
            mv.visitVarInsn(ILOAD, 2);
            mv.visitInsn(IRETURN);
            mv.visitMaxs(0, 0);
            mv.visitEnd();
        }
        helperCw.visitEnd();
        byte[] helperRaw = helperCw.toByteArray();

        ClassNode rawTargetNode = parseClass(targetRaw);
        TwoPassMethodAnalyzer.ClassAnalysis targetAnalysis = TwoPassMethodAnalyzer.analyze(
                targetRaw, ClassSummaryIndex.empty(), false, false, false, false, false, null);
        int writeBci = findFieldInsnBci(
                findMethod(rawTargetNode, "bump"),
                targetAnalysis.getMethod("bump", "()V"),
                PUTFIELD);
        assertTrue(writeBci >= 0);

        String targetSpec = targetName + "#bump#()V@" + writeBci + ":WINDOW_OPEN_AFTER";

        String oldGran = System.getProperty("rewind.granularity");
        String oldStrat = System.getProperty("rewind.strategy");
        String oldTarget = System.getProperty("rewind.targetBciSet");
        String oldCache = System.getProperty("rewind.bytecodeCache");
        try {
            System.setProperty("rewind.bytecodeCache", "false");
            System.setProperty("rewind.granularity", "full");
            System.setProperty("rewind.strategy", "surgical");
            System.setProperty("rewind.targetBciSet", targetSpec);
            ClassSummaryIndex.resetCacheForTest();

            RewindClassTransformer.LAST_WRITER_MODE = "";
            byte[] helperTx = new RewindClassTransformer()
                    .transform(testLoader, helperName, null, null, helperRaw);
            assertNotNull(helperTx);
            assertEquals(
                    "COMPUTE_MAXS",
                    RewindClassTransformer.LAST_WRITER_MODE,
                    "Non-targeted class in surgical mode should use COMPUTE_MAXS");

            Class<?> helperCls = JvmsemTestSupport.define("perf.UntargetedHelper", helperTx);
            Object helperObj = helperCls.getDeclaredConstructor().newInstance();
            Method computeM = helperCls.getMethod("compute", int.class, int.class);
            Field countF = helperCls.getField("count");

            assertEquals(5, computeM.invoke(helperObj, 5, 3));
            assertEquals(5, countF.getInt(helperObj));
            assertEquals(7, computeM.invoke(helperObj, 2, 7));
            assertEquals(5, countF.getInt(helperObj));

            byte[] targetTx = new RewindClassTransformer()
                    .transform(testLoader, targetName, null, null, targetRaw);
            assertNotNull(targetTx);
            ClassNode txTargetNode = parseClass(targetTx);
            assertEquals(
                    1,
                    countMethodCalls(findMethod(txTargetNode, "bump"), HOOKS_OWNER, "onSurgicalPoint"),
                    "Targeted class must emit onSurgicalPoint at the targeted BCI");

            Class<?> targetCls = JvmsemTestSupport.define("perf.TargetedClass", targetTx);
            Object targetObj = targetCls.getDeclaredConstructor().newInstance();
            targetCls.getMethod("bump").invoke(targetObj);
            assertEquals(1, targetCls.getField("x").getInt(targetObj));
        } finally {
            restoreProp("rewind.granularity", oldGran);
            restoreProp("rewind.strategy", oldStrat);
            restoreProp("rewind.targetBciSet", oldTarget);
            restoreProp("rewind.bytecodeCache", oldCache);
            ClassSummaryIndex.resetCacheForTest();
        }
    }
}
