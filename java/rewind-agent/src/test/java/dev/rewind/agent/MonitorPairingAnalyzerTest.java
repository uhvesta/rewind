package dev.rewind.agent;

import org.junit.jupiter.api.Test;
import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.Label;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;
import org.objectweb.asm.tree.AbstractInsnNode;
import org.objectweb.asm.tree.ClassNode;
import org.objectweb.asm.tree.MethodNode;

import java.io.InputStream;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.function.Consumer;

import static org.junit.jupiter.api.Assertions.*;

/**
 * F-JVMSEM-03: MonitorPairingAnalyzer pairs MONITOREXIT sites with the MONITORENTER that locked the same value
 * (GenerateOopMap-style), so the transformer can keep the physical monitor with a JIT-friendly shape.
 */
class MonitorPairingAnalyzerTest {

    /** javac shapes. */
    static final class Javac {
        final Object a = new Object();
        final Object b = new Object();
        int x;

        int block() {
            synchronized (a) {
                return ++x;
            }
        }

        void nested() {
            synchronized (a) {
                synchronized (b) {
                    x++;
                }
            }
        }

        void loop(int n) {
            for (int i = 0; i < n; i++) {
                synchronized (a) {
                    if (x > 3) {
                        continue;
                    }
                    x++;
                }
            }
        }

        void throwsInside() {
            synchronized (a) {
                if (x == 0) {
                    throw new IllegalStateException();
                }
                x++;
            }
        }

        int tryInside() {
            synchronized (a) {
                try {
                    return Integer.parseInt("1");
                } catch (NumberFormatException e) {
                    return -1;
                } finally {
                    x++;
                }
            }
        }

        boolean redundant() {
            synchronized (this) {
                synchronized (this) {
                    return true;
                }
            }
        }

        void noMonitor() {
            x++;
        }
    }

    private static Map<String, MonitorPairingAnalyzer.Result> analyzeJavac() throws Exception {
        String internal = Javac.class.getName().replace('.', '/');
        byte[] bytes;
        try (InputStream in = MonitorPairingAnalyzerTest.class.getClassLoader().getResourceAsStream(internal + ".class")) {
            assertNotNull(in);
            bytes = in.readAllBytes();
        }
        ClassNode cn = new ClassNode();
        new ClassReader(bytes).accept(cn, 0);
        return byName(MonitorPairingAnalyzer.analyzeAll(cn));
    }

    private static Map<String, MonitorPairingAnalyzer.Result> byName(List<Object[]> results) {
        Map<String, MonitorPairingAnalyzer.Result> out = new HashMap<>();
        for (Object[] r : results) {
            out.put(((MethodNode) r[0]).name, (MonitorPairingAnalyzer.Result) r[1]);
        }
        return out;
    }

    private static MethodNode handMethod(Consumer<MethodVisitor> body) {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_MAXS);
        cw.visit(Opcodes.V1_8, Opcodes.ACC_PUBLIC, "hand/Shape", null, "java/lang/Object", null);
        MethodVisitor mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "m", "(Ljava/lang/Object;)V", null, null);
        mv.visitCode();
        body.accept(mv);
        mv.visitMaxs(0, 0);
        mv.visitEnd();
        cw.visitEnd();
        ClassNode cn = new ClassNode();
        new ClassReader(cw.toByteArray()).accept(cn, 0);
        return cn.methods.get(0);
    }

    private static MonitorPairingAnalyzer.Result analyzeHand(Consumer<MethodVisitor> body) {
        ClassNode cn = new ClassNode();
        cn.methods.add(handMethod(body));
        List<Object[]> r = MonitorPairingAnalyzer.analyzeAll(cn);
        assertEquals(1, r.size());
        return (MonitorPairingAnalyzer.Result) r.get(0)[1];
    }

    private static int[] ordinals(MethodNode m, int opcode) {
        int[] tmp = new int[m.instructions.size()];
        int n = 0;
        int ord = 0;
        for (AbstractInsnNode insn = m.instructions.getFirst(); insn != null; insn = insn.getNext()) {
            if (insn.getOpcode() < 0) {
                continue;
            }
            if (insn.getOpcode() == opcode) {
                tmp[n++] = ord;
            }
            ord++;
        }
        return java.util.Arrays.copyOf(tmp, n);
    }

    @Test
    void javacShapesArePairedExceptNestedRedundantLock() throws Exception {
        Map<String, MonitorPairingAnalyzer.Result> r = analyzeJavac();
        assertFalse(r.containsKey("noMonitor"), "methods without monitor instructions get no result");
        for (String name : new String[] {"block", "nested", "loop", "throwsInside", "tryInside"}) {
            assertTrue(r.get(name).paired, name + ": " + r.get(name).reason);
        }
        assertEquals(2, r.get("nested").siteCount);
        // Same value locked twice: HotSpot's GenerateOopMap also gives up ("nested redundant lock").
        assertFalse(r.get("redundant").paired);
        assertEquals("nested_redundant_lock", r.get("redundant").reason);
        assertEquals(-1, r.get("redundant").exitSite(0));
    }

    @Test
    void nestedExitsMapToTheirOwnSitesAndAreHandlerCovered() throws Exception {
        String internal = Javac.class.getName().replace('.', '/');
        byte[] bytes;
        try (InputStream in = MonitorPairingAnalyzerTest.class.getClassLoader().getResourceAsStream(internal + ".class")) {
            bytes = in.readAllBytes();
        }
        ClassNode cn = new ClassNode();
        new ClassReader(bytes).accept(cn, 0);
        MethodNode nested = null;
        for (MethodNode m : cn.methods) {
            if (m.name.equals("nested")) nested = m;
        }
        assertNotNull(nested);
        MonitorPairingAnalyzer.Result res = byName(MonitorPairingAnalyzer.analyzeAll(cn)).get("nested");
        int[] enters = ordinals(nested, Opcodes.MONITORENTER);
        int[] exits = ordinals(nested, Opcodes.MONITOREXIT);
        assertEquals(2, enters.length);
        assertEquals(4, exits.length, "javac: normal + handler exit per block");
        assertEquals(0, res.enterSite(enters[0]));
        assertEquals(1, res.enterSite(enters[1]));
        int inner = 0;
        int outer = 0;
        for (int e : exits) {
            int site = res.exitSite(e);
            if (site == 1) inner++;
            if (site == 0) outer++;
            assertTrue(res.exitCovered(e), "javac exits sit inside catch-all ranges");
        }
        assertEquals(2, inner);
        assertEquals(2, outer);
    }

    @Test
    void kotlincShapePairsWithUncoveredExits() {
        // astore tmp; aload tmp; monitorenter; body; aload tmp; monitorexit (outside the range); handler likewise.
        MethodNode m = handMethod(mv -> {
            Label start = new Label(), end = new Label(), handler = new Label(), done = new Label();
            mv.visitTryCatchBlock(start, end, handler, null);
            mv.visitVarInsn(Opcodes.ALOAD, 0);
            mv.visitVarInsn(Opcodes.ASTORE, 1);
            mv.visitVarInsn(Opcodes.ALOAD, 1);
            mv.visitInsn(Opcodes.MONITORENTER);
            mv.visitLabel(start);
            mv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/lang/Thread", "yield", "()V", false);
            mv.visitLabel(end);
            mv.visitVarInsn(Opcodes.ALOAD, 1);
            mv.visitInsn(Opcodes.MONITOREXIT);
            mv.visitJumpInsn(Opcodes.GOTO, done);
            mv.visitLabel(handler);
            mv.visitVarInsn(Opcodes.ASTORE, 2);
            mv.visitVarInsn(Opcodes.ALOAD, 1);
            mv.visitInsn(Opcodes.MONITOREXIT);
            mv.visitVarInsn(Opcodes.ALOAD, 2);
            mv.visitInsn(Opcodes.ATHROW);
            mv.visitLabel(done);
            mv.visitInsn(Opcodes.RETURN);
        });
        ClassNode cn = new ClassNode();
        cn.methods.add(m);
        MonitorPairingAnalyzer.Result res = (MonitorPairingAnalyzer.Result) MonitorPairingAnalyzer.analyzeAll(cn).get(0)[1];
        assertTrue(res.paired, res.reason);
        for (int e : ordinals(m, Opcodes.MONITOREXIT)) {
            assertEquals(0, res.exitSite(e));
            assertFalse(res.exitCovered(e));
        }
    }

    @Test
    void synchronizedMethodWrapperShapeIsPaired() {
        // The shape the transformer emits for ACC_SYNCHRONIZED: ref = hook(target); DUP; ASTORE L; MONITORENTER;
        // body; [virtual exit; ALOAD L; MONITOREXIT] inside the catch-all; self-covering handler.
        MonitorPairingAnalyzer.Result res = analyzeHand(mv -> {
            Label tryStart = new Label(), normalExit = new Label(), tryEnd = new Label();
            Label handler = new Label(), handlerEnd = new Label();
            mv.visitVarInsn(Opcodes.ALOAD, 0);
            mv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/util/Objects", "requireNonNull",
                    "(Ljava/lang/Object;)Ljava/lang/Object;", false);
            mv.visitInsn(Opcodes.DUP);
            mv.visitVarInsn(Opcodes.ASTORE, 1);
            mv.visitInsn(Opcodes.MONITORENTER);
            mv.visitLabel(tryStart);
            mv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/lang/Thread", "yield", "()V", false);
            mv.visitLabel(normalExit);
            mv.visitVarInsn(Opcodes.ALOAD, 0);
            mv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/util/Objects", "hashCode", "(Ljava/lang/Object;)I", false);
            mv.visitInsn(Opcodes.POP);
            mv.visitVarInsn(Opcodes.ALOAD, 1);
            mv.visitInsn(Opcodes.MONITOREXIT);
            mv.visitLabel(tryEnd);
            mv.visitInsn(Opcodes.RETURN);
            mv.visitLabel(handler);
            mv.visitVarInsn(Opcodes.ALOAD, 0);
            mv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/util/Objects", "hashCode", "(Ljava/lang/Object;)I", false);
            mv.visitInsn(Opcodes.POP);
            mv.visitVarInsn(Opcodes.ALOAD, 1);
            mv.visitInsn(Opcodes.MONITOREXIT);
            mv.visitLabel(handlerEnd);
            mv.visitInsn(Opcodes.ATHROW);
            mv.visitTryCatchBlock(tryStart, tryEnd, handler, null);
            mv.visitTryCatchBlock(handler, handlerEnd, handler, null);
        });
        assertTrue(res.paired, res.reason);
        assertEquals(1, res.siteCount);
    }

    @Test
    void unmatchedAndJsrShapesAreUnpaired() {
        // Exit on a value that was never locked.
        MonitorPairingAnalyzer.Result wrongValue = analyzeHand(mv -> {
            mv.visitVarInsn(Opcodes.ALOAD, 0);
            mv.visitInsn(Opcodes.MONITORENTER);
            mv.visitTypeInsn(Opcodes.NEW, "java/lang/Object");
            mv.visitInsn(Opcodes.MONITOREXIT);
            mv.visitInsn(Opcodes.RETURN);
        });
        assertFalse(wrongValue.paired);
        assertEquals("unmatched_monitorexit", wrongValue.reason);

        // Return while still holding the monitor.
        MonitorPairingAnalyzer.Result leak = analyzeHand(mv -> {
            mv.visitVarInsn(Opcodes.ALOAD, 0);
            mv.visitInsn(Opcodes.MONITORENTER);
            mv.visitInsn(Opcodes.RETURN);
        });
        assertFalse(leak.paired);
        assertEquals("return_with_monitor_held", leak.reason);

        // Lock acquired on one branch only: monitor stacks disagree at the join.
        MonitorPairingAnalyzer.Result branch = analyzeHand(mv -> {
            Label skip = new Label();
            mv.visitVarInsn(Opcodes.ALOAD, 0);
            mv.visitJumpInsn(Opcodes.IFNULL, skip);
            mv.visitVarInsn(Opcodes.ALOAD, 0);
            mv.visitInsn(Opcodes.MONITORENTER);
            mv.visitLabel(skip);
            mv.visitVarInsn(Opcodes.ALOAD, 0);
            mv.visitInsn(Opcodes.MONITOREXIT);
            mv.visitInsn(Opcodes.RETURN);
        });
        assertFalse(branch.paired);
        // Which path the worklist reaches first decides the reason: the lock-free path hits the exit first.
        assertTrue(branch.reason.equals("monitor_depth_mismatch") || branch.reason.equals("unmatched_monitorexit"),
                branch.reason);
    }
}
