package dev.rewind.agent;

import dev.rewind.rt.RewindInstrumentationCoverage;
import org.junit.jupiter.api.Test;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.Opcodes;

import java.lang.reflect.Method;
import java.util.Collections;
import java.util.List;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.Future;
import java.util.concurrent.FutureTask;
import java.util.concurrent.TimeUnit;
import java.util.function.Supplier;

import static dev.rewind.agent.JvmsemTestSupport.emitReceiverCall;
import static dev.rewind.agent.JvmsemTestSupport.hookReferences;
import static dev.rewind.agent.JvmsemTestSupport.define;
import static dev.rewind.agent.JvmsemTestSupport.newSample;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;

/**
 * A1:BC-17 (F-JVMSEM-20): {@code get()} called through a static owner that is a Future subtype (FutureTask subclass,
 * custom Future interface) is routed to the cooperative {@code futureGet} hook; non-Future {@code get()} owners are
 * not; an owner whose hierarchy cannot be read is left untouched and recorded; an overriding get() keeps its meaning.
 */
class FutureSubtypeGetRewriteTest {

    /**
     * Transform with the persistent bytecode cache off: its key does not always cover the transformer's own code, so
     * identical sample bytes could otherwise be answered from an older transformer's output (seen in the mq gate).
     */
    private static byte[] transform(String internalName, ClassWriter cw) throws Exception {
        String prev = System.getProperty("rewind.bytecodeCache");
        System.setProperty("rewind.bytecodeCache", "false");
        try {
            return JvmsemTestSupport.transform(internalName, cw);
        } finally {
            if (prev == null) {
                System.clearProperty("rewind.bytecodeCache");
            } else {
                System.setProperty("rewind.bytecodeCache", prev);
            }
        }
    }

    public static class SubTask extends FutureTask<Object> {
        public SubTask(Object value) {
            super(() -> value);
        }
    }

    /** Overrides get(): answers without consulting the task state. */
    public static class OverridingTask extends FutureTask<Object> {
        public OverridingTask() {
            super(() -> "computed");
        }

        @Override
        public Object get() {
            return "override";
        }

        @Override
        public Object get(long timeout, TimeUnit unit) {
            return "override-timed";
        }
    }

    public interface SubFuture extends Future<Object> {
    }

    public static class Constant implements SubFuture {
        public boolean cancel(boolean b) {
            return false;
        }

        public boolean isCancelled() {
            return false;
        }

        public boolean isDone() {
            return false;
        }

        public Object get() {
            return "constant";
        }

        public Object get(long t, TimeUnit u) {
            return "constant-timed";
        }
    }

    private static final String TIMED = "(JLjava/util/concurrent/TimeUnit;)Ljava/lang/Object;";

    private static void emitTimedCall(ClassWriter cw, String name, String argDesc, int opcode, String owner) {
        org.objectweb.asm.MethodVisitor mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, name,
                "(" + argDesc + ")Ljava/lang/Object;", null, null);
        mv.visitCode();
        mv.visitVarInsn(Opcodes.ALOAD, 0);
        mv.visitLdcInsn(5_000L);
        mv.visitFieldInsn(Opcodes.GETSTATIC, "java/util/concurrent/TimeUnit", "MILLISECONDS",
                "Ljava/util/concurrent/TimeUnit;");
        mv.visitMethodInsn(opcode, owner, "get", TIMED, opcode == Opcodes.INVOKEINTERFACE);
        mv.visitInsn(Opcodes.ARETURN);
        mv.visitMaxs(0, 0);
        mv.visitEnd();
    }

    @Test
    void futureSubtypeOwnersAreRewrittenAndKeepTheirSemantics() throws Exception {
        String binName = "dev.rewind.testgen.FutureSubtypeGetSample";
        String intName = binName.replace('.', '/');
        String subTask = SubTask.class.getName().replace('.', '/');
        String overriding = OverridingTask.class.getName().replace('.', '/');
        String subFuture = SubFuture.class.getName().replace('.', '/');
        ClassWriter cw = newSample(intName);
        emitReceiverCall(cw, "subTaskGet", "L" + subTask + ";", Opcodes.INVOKEVIRTUAL, subTask,
                "get", "()Ljava/lang/Object;", Opcodes.ARETURN);
        emitTimedCall(cw, "subTaskTimedGet", "L" + subTask + ";", Opcodes.INVOKEVIRTUAL, subTask);
        emitReceiverCall(cw, "overridingGet", "L" + overriding + ";", Opcodes.INVOKEVIRTUAL, overriding,
                "get", "()Ljava/lang/Object;", Opcodes.ARETURN);
        emitTimedCall(cw, "overridingTimedGet", "L" + overriding + ";", Opcodes.INVOKEVIRTUAL, overriding);
        emitReceiverCall(cw, "subFutureGet", "L" + subFuture + ";", Opcodes.INVOKEINTERFACE, subFuture,
                "get", "()Ljava/lang/Object;", Opcodes.ARETURN);
        emitTimedCall(cw, "subFutureTimedGet", "L" + subFuture + ";", Opcodes.INVOKEINTERFACE, subFuture);
        emitReceiverCall(cw, "supplierGet", "Ljava/util/function/Supplier;", Opcodes.INVOKEINTERFACE,
                "java/util/function/Supplier", "get", "()Ljava/lang/Object;", Opcodes.ARETURN);
        byte[] transformed = transform(intName, cw);

        List<String> hooks = hookReferences(transformed);
        assertEquals(6, Collections.frequency(hooks, "futureGet"),
                "six Future-subtype get() calls are hooked, Supplier.get is not: " + hooks);

        Class<?> sample = define(binName, transformed);
        SubTask done = new SubTask("value");
        done.run();
        assertEquals("value", sample.getMethod("subTaskGet", SubTask.class).invoke(null, done));
        assertEquals("value", sample.getMethod("subTaskTimedGet", SubTask.class).invoke(null, done));
        OverridingTask ov = new OverridingTask();
        assertEquals("override", sample.getMethod("overridingGet", OverridingTask.class).invoke(null, ov));
        assertEquals("override-timed", sample.getMethod("overridingTimedGet", OverridingTask.class).invoke(null, ov));
        Constant c = new Constant();
        assertEquals("constant", sample.getMethod("subFutureGet", SubFuture.class).invoke(null, c));
        assertEquals("constant-timed", sample.getMethod("subFutureTimedGet", SubFuture.class).invoke(null, c));
        Supplier<Object> s = () -> "supplied";
        assertEquals("supplied", sample.getMethod("supplierGet", Supplier.class).invoke(null, s));

        SubTask failing = new SubTask(null) {
            @Override
            public void run() {
                setException(new IllegalStateException("boom"));
            }
        };
        failing.run();
        Method m = sample.getMethod("subTaskGet", SubTask.class);
        Throwable thrown = JvmsemTestSupport.thrownBy(m, failing);
        assertTrue(thrown instanceof ExecutionException && thrown.getCause() instanceof IllegalStateException,
                String.valueOf(thrown));
    }

    @Test
    void unresolvableGetOwnerIsLeftUntouchedAndRecorded() throws Exception {
        RewindInstrumentationCoverage.resetForTest();
        String intName = "dev/rewind/testgen/FutureUnresolvedOwnerSample";
        ClassWriter cw = newSample(intName);
        emitReceiverCall(cw, "unknownGet", "Lnot/on/the/ClassPath;", Opcodes.INVOKEVIRTUAL, "not/on/the/ClassPath",
                "get", "()Ljava/lang/Object;", Opcodes.ARETURN);
        byte[] transformed = transform(intName, cw);
        assertEquals(0, Collections.frequency(hookReferences(transformed), "futureGet"));
        boolean recorded = false;
        for (RewindInstrumentationCoverage.Gap gap : RewindInstrumentationCoverage.snapshot()) {
            if (intName.equals(gap.className) && gap.reason.startsWith("future_get_owner_unresolved: ")) {
                recorded = true;
            }
        }
        assertTrue(recorded, "unresolvable Future.get owner must be recorded as a coverage gap");
    }
}
