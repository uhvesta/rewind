package dev.rewind.agent;

import dev.rewind.rt.RewindAbortError;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindScheduler;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;
import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.Label;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;
import org.objectweb.asm.commons.ClassRemapper;
import org.objectweb.asm.commons.SimpleRemapper;
import org.objectweb.asm.tree.AbstractInsnNode;
import org.objectweb.asm.tree.ClassNode;
import org.objectweb.asm.tree.MethodInsnNode;
import org.objectweb.asm.tree.MethodNode;

import java.io.InputStream;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.nio.file.Path;
import java.util.List;

import static org.junit.jupiter.api.Assertions.*;

/**
 * F-JVMSEM-03: instrumented {@code synchronized} keeps the real JVM monitor (scheduler inactive), keeps the
 * structured javac-like shape HotSpot needs (paired sites), and unwinds cleanly when a session aborts inside
 * nested synchronized blocks and methods.
 */
class MonitorRealOwnershipAgentTest {
    private static final String SAMPLE = "sample/MonitorSample";
    private static final String KT = "sample/KotlinShapeMonitor";

    /** Compiled by javac; renamed out of the excluded dev.rewind package before transformation. */
    public static final class Sample {
        public final Object a = new Object();
        public final Object b = new Object();
        public int counter;

        public synchronized void outer(int n) {
            for (int i = 0; i < n; i++) {
                synchronized (a) {
                    synchronized (b) {
                        counter++;
                    }
                }
                inner();
            }
        }

        public synchronized void inner() {
            counter++;
        }

        public static synchronized boolean staticHeld() {
            return Thread.holdsLock(Sample.class);
        }

        public boolean blockHeld() {
            synchronized (a) {
                return Thread.holdsLock(a);
            }
        }

        // javac stores both acquisitions of `this` from the same value: unpaired, takes the fallback shape.
        public boolean redundant() {
            synchronized (this) {
                synchronized (this) {
                    return Thread.holdsLock(this);
                }
            }
        }

        public void throwInBlock() {
            synchronized (a) {
                throw new IllegalStateException("boom");
            }
        }

        /** Runs {@code r} (which starts or ends a session) while holding {@code a}. */
        public boolean crossing(Runnable r) {
            synchronized (a) {
                r.run();
                return Thread.holdsLock(a);
            }
        }

        public void crossingWait(Runnable r) throws InterruptedException {
            synchronized (a) {
                r.run();
                a.wait(1);
            }
        }
    }

    private static byte[] sampleBytes() throws Exception {
        String internal = Sample.class.getName().replace('.', '/');
        byte[] orig;
        try (InputStream in = MonitorRealOwnershipAgentTest.class.getClassLoader()
                .getResourceAsStream(internal + ".class")) {
            assertNotNull(in);
            orig = in.readAllBytes();
        }
        ClassWriter cw = new ClassWriter(0);
        new ClassReader(orig).accept(new ClassRemapper(cw, new SimpleRemapper(internal, SAMPLE)), 0);
        return cw.toByteArray();
    }

    private static byte[] transform(String internalName, byte[] bytes) throws Exception {
        byte[] out = new RewindClassTransformer().transform(
                null, MonitorRealOwnershipAgentTest.class.getClassLoader(), internalName, null, null, bytes);
        assertNotNull(out, "class must be transformed: " + internalName);
        return out;
    }

    /** Defining the class runs the bytecode verifier (non-bootstrap loader). */
    private static Class<?> define(String internalName, byte[] bytes) throws Exception {
        String bin = internalName.replace('/', '.');
        ClassLoader cl = new ClassLoader(MonitorRealOwnershipAgentTest.class.getClassLoader()) {
            @Override
            protected Class<?> findClass(String name) throws ClassNotFoundException {
                if (name.equals(bin)) {
                    return defineClass(name, bytes, 0, bytes.length);
                }
                throw new ClassNotFoundException(name);
            }
        };
        Class<?> c = cl.loadClass(bin);
        c.getDeclaredMethods();
        return c;
    }

    private static MethodNode method(byte[] bytes, String name) {
        ClassNode cn = new ClassNode();
        new ClassReader(bytes).accept(cn, 0);
        for (MethodNode m : cn.methods) {
            if (m.name.equals(name)) {
                return m;
            }
        }
        throw new AssertionError("no method " + name);
    }

    private static int count(MethodNode m, int opcode) {
        int n = 0;
        for (AbstractInsnNode insn = m.instructions.getFirst(); insn != null; insn = insn.getNext()) {
            if (insn.getOpcode() == opcode) n++;
        }
        return n;
    }

    private static int calls(MethodNode m, String name) {
        int n = 0;
        for (AbstractInsnNode insn = m.instructions.getFirst(); insn != null; insn = insn.getNext()) {
            if (insn instanceof MethodInsnNode && ((MethodInsnNode) insn).name.equals(name)) n++;
        }
        return n;
    }

    private static Object call(Object target, String name, Object... args) throws Throwable {
        for (Method m : target instanceof Class ? ((Class<?>) target).getMethods() : target.getClass().getMethods()) {
            if (m.getName().equals(name) && m.getParameterCount() == args.length) {
                try {
                    return m.invoke(target instanceof Class ? null : target, args);
                } catch (InvocationTargetException e) {
                    throw e.getCause();
                }
            }
        }
        throw new AssertionError("no method " + name);
    }

    @Test
    void pairingAnalysisMatchesJavacAndKotlinShapes() throws Exception {
        ClassNode cn = new ClassNode();
        new ClassReader(sampleBytes()).accept(cn, 0);
        for (Object[] r : MonitorPairingAnalyzer.analyzeAll(cn)) {
            MethodNode m = (MethodNode) r[0];
            MonitorPairingAnalyzer.Result res = (MonitorPairingAnalyzer.Result) r[1];
            if (m.name.equals("redundant")) {
                assertFalse(res.paired, "nested redundant lock of one value is unpaired (as for HotSpot)");
                assertEquals("nested_redundant_lock", res.reason);
            } else {
                assertTrue(res.paired, m.name + ": " + res.reason);
            }
        }
        ClassNode kt = new ClassNode();
        new ClassReader(kotlinShapeBytes()).accept(kt, 0);
        List<Object[]> ktResults = MonitorPairingAnalyzer.analyzeAll(kt);
        assertEquals(2, ktResults.size());
        for (Object[] r : ktResults) {
            assertTrue(((MonitorPairingAnalyzer.Result) r[1]).paired, ((MethodNode) r[0]).name);
        }
    }

    @Test
    void inactiveSynchronizedHoldsRealMonitorWithStructuredShape() throws Throwable {
        assertFalse(RewindScheduler.isActive());
        byte[] transformed = transform(SAMPLE, sampleBytes());

        MethodNode outer = method(transformed, "outer");
        assertEquals(0, outer.access & Opcodes.ACC_SYNCHRONIZED, "ACC_SYNCHRONIZED is replaced by explicit monitors");
        assertEquals(3, count(outer, Opcodes.MONITORENTER));
        assertEquals(3, calls(outer, "monitorEnterRef"));
        assertEquals(0, calls(outer, "monitorExitRef"), "paired sites use ALOAD Lp; MONITOREXIT");
        assertEquals(6, count(outer, Opcodes.MONITOREXIT));
        assertEquals(6, calls(outer, "monitorExit"));
        assertTrue(calls(method(transformed, "redundant"), "monitorExitRef") > 0,
                "unpaired method uses the fallback exit");

        Class<?> cls = define(SAMPLE, transformed);
        Object s = cls.getConstructor().newInstance();
        assertEquals(Boolean.TRUE, call(cls, "staticHeld"));
        assertEquals(Boolean.TRUE, call(s, "blockHeld"));
        assertEquals(Boolean.TRUE, call(s, "redundant"));
        call(s, "outer", 3);
        assertEquals(6, cls.getField("counter").getInt(s));
        Object a = cls.getField("a").get(s);
        assertFalse(Thread.holdsLock(a));
        assertFalse(Thread.holdsLock(s));
        assertFalse(Thread.holdsLock(cls));
        assertThrows(IllegalStateException.class, () -> call(s, "throwInBlock"));
        assertFalse(Thread.holdsLock(a), "exception inside synchronized releases the real monitor once");

        // Uninstrumented code holding the real monitor excludes the instrumented method.
        Thread t;
        synchronized (s) {
            t = new Thread(() -> {
                try {
                    call(s, "inner");
                } catch (Throwable e) {
                    throw new RuntimeException(e);
                }
            });
            t.start();
            long deadline = System.nanoTime() + 5_000_000_000L;
            while (t.getState() != Thread.State.BLOCKED && System.nanoTime() < deadline) {
                Thread.yield();
            }
            assertEquals(Thread.State.BLOCKED, t.getState(), "instrumented synchronized method waits for the real monitor");
            assertEquals(6, cls.getField("counter").getInt(s));
        }
        t.join();
        assertEquals(7, cls.getField("counter").getInt(s));
    }

    @Test
    void abortInsideNestedSynchronizedUnwindsAndReleasesEverything(@TempDir Path dir) throws Throwable {
        Class<?> cls = define(SAMPLE, transform(SAMPLE, sampleBytes()));
        // Different budgets land the abort on different enter/exit hooks at different nesting depths,
        // including the virtual release inside javac's self-covering handler range (the handler then runs
        // monitorExit a second time; that call must not throw or the handler would loop on itself).
        java.util.Set<String> abortedIn = new java.util.TreeSet<>();
        for (long maxSteps = 20; maxSteps <= 32; maxSteps++) {
            Object s = cls.getConstructor().newInstance();
            RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
            cfg.runDir = dir.resolve("abort-" + maxSteps);
            cfg.seed = 5L;
            cfg.maxSteps = maxSteps;
            RewindScheduler sched = RewindScheduler.startSession(cfg);
            Throwable thrown = null;
            try {
                call(s, "outer", 1_000_000);
            } catch (Throwable e) {
                thrown = e;
            }
            RewindScheduler.SessionResult res = sched.endSession(thrown instanceof RewindAbortError ? null : thrown);
            // Exactly one REAL release per acquisition: a second MONITOREXIT on the same reference would throw
            // IllegalMonitorStateException, which would replace the abort error.
            assertInstanceOf(RewindAbortError.class, thrown, "maxSteps=" + maxSteps);
            // Exactly one VIRTUAL release per acquisition, also when the release hook itself threw and the
            // self-covering handler ran monitorExit again: per monitor, exit events never exceed enter events.
            java.util.Map<String, Integer> balance = new java.util.HashMap<>();
            for (String line : java.nio.file.Files.readAllLines(cfg.runDir.resolve("events.jsonl"))) {
                int sign = line.contains("\"op\":\"monitor.enter\"") ? 1 : line.contains("\"op\":\"monitor.exit\"") ? -1 : 0;
                if (sign == 0) continue;
                int r = line.indexOf("\"res\":\"");
                String res0 = line.substring(r + 7, line.indexOf('"', r + 7));
                int v = balance.merge(res0, sign, Integer::sum);
                assertTrue(v >= 0, "maxSteps=" + maxSteps + ": monitor " + res0 + " released more often than acquired");
            }
            assertFalse(balance.isEmpty(), "maxSteps=" + maxSteps + ": monitor events expected");
            abortedIn.add(Long.toString(maxSteps));
            assertNotEquals("pass", res.status, "maxSteps=" + maxSteps);
            assertFalse(Thread.holdsLock(s), "maxSteps=" + maxSteps);
            assertFalse(Thread.holdsLock(cls.getField("a").get(s)), "maxSteps=" + maxSteps);
            assertFalse(Thread.holdsLock(cls.getField("b").get(s)), "maxSteps=" + maxSteps);
            // No session token left held either: outside a session an unowned notify throws again.
            assertThrows(IllegalMonitorStateException.class,
                    () -> RewindHooks.objectNotify(new Object(), "MonitorRealOwnershipAgentTest.java", 1));
        }
        // Every budget terminated (a self-covering handler whose virtual exit re-threw would spin here forever):
        // RewindScheduler.monitorExit only throws from the yield point after it has released, and a second
        // call finds owner != me (or an unmanaged thread) and returns false.
        assertEquals(13, abortedIn.size(), abortedIn::toString);
    }

    @Test
    void sessionBoundaryCrossingsReleaseWhatIsActuallyHeld(@TempDir Path dir) throws Throwable {
        Class<?> cls = define(SAMPLE, transform(SAMPLE, sampleBytes()));
        Object s = cls.getConstructor().newInstance();
        Object a = cls.getField("a").get(s);
        RewindScheduler[] sched = new RewindScheduler[1];
        RewindScheduler.SessionResult[] res = new RewindScheduler.SessionResult[1];
        Runnable start = () -> {
            RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
            cfg.runDir = dir.resolve("cross-" + System.nanoTime());
            cfg.seed = 9L;
            try {
                sched[0] = RewindScheduler.startSession(cfg);
            } catch (java.io.IOException e) {
                throw new java.io.UncheckedIOException(e);
            }
        };
        Runnable end = () -> res[0] = sched[0].endSession(null);

        // (i) entered while inactive (real monitor of a), exited after a session started on this thread:
        // the virtual exit is a no-op (not virtually owned), the physical exit releases a.
        assertEquals(Boolean.TRUE, call(s, "crossing", start), "real monitor still held inside the session");
        assertFalse(Thread.holdsLock(a));
        end.run();
        assertNotNull(res[0]);

        // (ii) entered as a managed thread (token), exited after the session ended: the token is released,
        // a was never physically held (documented gap: holdsLock(a) is false inside).
        start.run();
        assertEquals(Boolean.FALSE, call(s, "crossing", end));
        assertEquals("pass", res[0].status);
        assertFalse(Thread.holdsLock(a));
        assertThrows(IllegalMonitorStateException.class,
                () -> RewindHooks.objectNotify(new Object(), "MonitorRealOwnershipAgentTest.java", 2),
                "token released: no leniency left");

        // (iii) wait() in case (ii): the real wait throws IMSE (token, not a, is held) and is treated as a
        // spurious wakeup because the thread still holds its session token.
        start.run();
        assertDoesNotThrow(() -> call(s, "crossingWait", end));
        assertEquals("pass", res[0].status);
        assertFalse(Thread.holdsLock(a));
        // Outside any session, the same wait on an unheld monitor is a real IllegalMonitorStateException.
        assertThrows(IllegalMonitorStateException.class,
                () -> RewindHooks.objectWait(a, 1L, "MonitorRealOwnershipAgentTest.java", 3));
    }

    /**
     * Synchronized methods with several return sites of every category (long, double, reference, int), built as
     * class version 52 (stack-map frames) and 48 (no frames, static target via classForMonitor). Methods with
     * ACC_SYNCHRONIZED always force COMPUTE_FRAMES, so the GOTO-to-normal-exit with a value on the stack gets a
     * computed frame; defining the class runs the verifier.
     */
    @Test
    void synchronizedMethodsWithReturnValuesVerifyAndReleaseOnEveryPath() throws Throwable {
        for (int version : new int[] {Opcodes.V1_8, Opcodes.V1_4}) {
            String name = "sample/SyncReturns" + version;
            byte[] transformed = transform(name, syncReturnsBytes(name, version));
            assertEquals("COMPUTE_FRAMES", RewindClassTransformer.LAST_WRITER_MODE, "version " + version);
            Class<?> c = define(name, transformed);
            Object o = c.getConstructor().newInstance();
            assertEquals(1L, call(c, "lng", true));
            assertEquals(2L, call(c, "lng", false));
            assertEquals(1.5d, call(o, "dbl", true));
            assertEquals(2.5d, call(o, "dbl", false));
            assertEquals(Boolean.TRUE, call(o, "ref", true), "instance monitor held inside");
            assertEquals("x", call(o, "ref", false));
            // < 49: the static target comes from RewindHooks.classForMonitor (context loader lookup, pre-existing).
            ClassLoader prev = Thread.currentThread().getContextClassLoader();
            Thread.currentThread().setContextClassLoader(c.getClassLoader());
            try {
                assertEquals(1, call(c, "held"), "static monitor held inside (version " + version + ")");
            } finally {
                Thread.currentThread().setContextClassLoader(prev);
            }
            assertFalse(Thread.holdsLock(o));
            assertFalse(Thread.holdsLock(c));
        }
    }

    private static byte[] syncReturnsBytes(String name, int version) {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES | ClassWriter.COMPUTE_MAXS);
        cw.visit(version, Opcodes.ACC_PUBLIC | Opcodes.ACC_SUPER, name, null, "java/lang/Object", null);
        MethodVisitor init = cw.visitMethod(Opcodes.ACC_PUBLIC, "<init>", "()V", null, null);
        init.visitCode();
        init.visitVarInsn(Opcodes.ALOAD, 0);
        init.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/Object", "<init>", "()V", false);
        init.visitInsn(Opcodes.RETURN);
        init.visitMaxs(0, 0);
        init.visitEnd();
        // static synchronized long lng(boolean f) { if (f) return 1L; return 2L; }
        MethodVisitor mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC | Opcodes.ACC_SYNCHRONIZED,
                "lng", "(Z)J", null, null);
        mv.visitCode();
        Label l = new Label();
        mv.visitVarInsn(Opcodes.ILOAD, 0);
        mv.visitJumpInsn(Opcodes.IFEQ, l);
        mv.visitLdcInsn(1L);
        mv.visitInsn(Opcodes.LRETURN);
        mv.visitLabel(l);
        mv.visitLdcInsn(2L);
        mv.visitInsn(Opcodes.LRETURN);
        mv.visitMaxs(0, 0);
        mv.visitEnd();
        // synchronized double dbl(boolean f) { if (f) return 1.5; return 2.5; }
        mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_SYNCHRONIZED, "dbl", "(Z)D", null, null);
        mv.visitCode();
        l = new Label();
        mv.visitVarInsn(Opcodes.ILOAD, 1);
        mv.visitJumpInsn(Opcodes.IFEQ, l);
        mv.visitLdcInsn(1.5d);
        mv.visitInsn(Opcodes.DRETURN);
        mv.visitLabel(l);
        mv.visitLdcInsn(2.5d);
        mv.visitInsn(Opcodes.DRETURN);
        mv.visitMaxs(0, 0);
        mv.visitEnd();
        // synchronized Object ref(boolean f) { if (f) return Boolean.valueOf(Thread.holdsLock(this)); return "x"; }
        mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_SYNCHRONIZED, "ref", "(Z)Ljava/lang/Object;", null, null);
        mv.visitCode();
        l = new Label();
        mv.visitVarInsn(Opcodes.ILOAD, 1);
        mv.visitJumpInsn(Opcodes.IFEQ, l);
        mv.visitVarInsn(Opcodes.ALOAD, 0);
        mv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/lang/Thread", "holdsLock", "(Ljava/lang/Object;)Z", false);
        mv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/lang/Boolean", "valueOf", "(Z)Ljava/lang/Boolean;", false);
        mv.visitInsn(Opcodes.ARETURN);
        mv.visitLabel(l);
        mv.visitLdcInsn("x");
        mv.visitInsn(Opcodes.ARETURN);
        mv.visitMaxs(0, 0);
        mv.visitEnd();
        // static synchronized int held() { return Thread.holdsLock(<this class>) ? 1 : 0; }
        mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC | Opcodes.ACC_SYNCHRONIZED, "held", "()I", null, null);
        mv.visitCode();
        if (version >= Opcodes.V1_5) {
            mv.visitLdcInsn(org.objectweb.asm.Type.getObjectType(name));
        } else {
            mv.visitLdcInsn(name.replace('/', '.'));
            mv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/lang/Class", "forName", "(Ljava/lang/String;)Ljava/lang/Class;", false);
        }
        mv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/lang/Thread", "holdsLock", "(Ljava/lang/Object;)Z", false);
        mv.visitInsn(Opcodes.IRETURN);
        mv.visitMaxs(0, 0);
        mv.visitEnd();
        cw.visitEnd();
        return cw.toByteArray();
    }

    @Test
    void kotlincShapeKeepsRealMonitorAndReleasesOnThrow() throws Throwable {
        byte[] transformed = transform(KT, kotlinShapeBytes());
        Class<?> cls = define(KT, transformed);
        Object lock = new Object();
        assertEquals(Boolean.TRUE, call(cls, "held", lock));
        assertFalse(Thread.holdsLock(lock));
        assertThrows(IllegalStateException.class, () -> call(cls, "fail", lock));
        assertFalse(Thread.holdsLock(lock));
        // Uncovered exits release physically before the virtual hook (no hook call while locked outside a handler).
        MethodNode held = method(transformed, "held");
        AbstractInsnNode exit = null;
        for (AbstractInsnNode insn = held.instructions.getFirst(); insn != null; insn = insn.getNext()) {
            if (insn.getOpcode() == Opcodes.MONITOREXIT) {
                exit = insn;
                break;
            }
        }
        assertNotNull(exit);
        AbstractInsnNode next = exit.getNext();
        while (next != null && !(next instanceof MethodInsnNode)) {
            next = next.getNext();
        }
        assertNotNull(next);
        assertEquals("monitorExit", ((MethodInsnNode) next).name);
    }

    /**
     * kotlinc's shape for {@code synchronized(lock) { ... }}: {@code astore tmp; aload tmp; monitorenter}, a
     * handler range that covers neither the normal-path monitorexit nor the handler itself.
     */
    private static byte[] kotlinShapeBytes() {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES | ClassWriter.COMPUTE_MAXS);
        cw.visit(Opcodes.V1_8, Opcodes.ACC_PUBLIC | Opcodes.ACC_SUPER, KT, null, "java/lang/Object", null);
        for (String name : new String[] {"held", "fail"}) {
            MethodVisitor mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, name,
                    "(Ljava/lang/Object;)Z", null, null);
            mv.visitCode();
            Label start = new Label();
            Label end = new Label();
            Label handler = new Label();
            mv.visitTryCatchBlock(start, end, handler, null);
            mv.visitVarInsn(Opcodes.ALOAD, 0);
            mv.visitVarInsn(Opcodes.ASTORE, 1);
            mv.visitVarInsn(Opcodes.ALOAD, 1);
            mv.visitInsn(Opcodes.MONITORENTER);
            mv.visitLabel(start);
            if (name.equals("fail")) {
                mv.visitTypeInsn(Opcodes.NEW, "java/lang/IllegalStateException");
                mv.visitInsn(Opcodes.DUP);
                mv.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/IllegalStateException", "<init>", "()V", false);
                mv.visitInsn(Opcodes.ATHROW);
            } else {
                mv.visitVarInsn(Opcodes.ALOAD, 0);
                mv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/lang/Thread", "holdsLock", "(Ljava/lang/Object;)Z", false);
                mv.visitVarInsn(Opcodes.ISTORE, 2);
            }
            mv.visitLabel(end);
            if (name.equals("held")) {
                mv.visitVarInsn(Opcodes.ALOAD, 1);
                mv.visitInsn(Opcodes.MONITOREXIT);
                mv.visitVarInsn(Opcodes.ILOAD, 2);
                mv.visitInsn(Opcodes.IRETURN);
            }
            mv.visitLabel(handler);
            mv.visitVarInsn(Opcodes.ASTORE, 3);
            mv.visitVarInsn(Opcodes.ALOAD, 1);
            mv.visitInsn(Opcodes.MONITOREXIT);
            mv.visitVarInsn(Opcodes.ALOAD, 3);
            mv.visitInsn(Opcodes.ATHROW);
            mv.visitMaxs(0, 0);
            mv.visitEnd();
        }
        MethodVisitor init = cw.visitMethod(Opcodes.ACC_PUBLIC, "<init>", "()V", null, null);
        init.visitCode();
        init.visitVarInsn(Opcodes.ALOAD, 0);
        init.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/Object", "<init>", "()V", false);
        init.visitInsn(Opcodes.RETURN);
        init.visitMaxs(0, 0);
        init.visitEnd();
        cw.visitEnd();
        return cw.toByteArray();
    }
}
