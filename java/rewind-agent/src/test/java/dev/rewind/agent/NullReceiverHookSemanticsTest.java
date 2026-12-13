package dev.rewind.agent;

import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindScheduler;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.Handle;
import org.objectweb.asm.Opcodes;

import java.lang.reflect.Method;
import java.nio.file.Path;
import java.util.List;
import java.util.function.ToIntFunction;

import static dev.rewind.agent.JvmsemTestSupport.*;
import static org.junit.jupiter.api.Assertions.*;

/** A1:BC-05: receiver-to-static rewrites must fail exactly like the original instruction on a null receiver. */
class NullReceiverHookSemanticsTest {

    public interface HashIface {
    }

    public static final class CustomHash {
        @Override
        public int hashCode() {
            return 123456;
        }
    }

    @Test
    void nullReceiverHashCodeThrowsNpeButObjectsHashCodeReturnsZero(@TempDir Path dir) throws Exception {
        String binName = "dev.rewind.testgen.NullHashSample";
        String intName = binName.replace('.', '/');
        String ifaceInt = HashIface.class.getName().replace('.', '/');
        ClassWriter cw = newSample(intName);
        emitReceiverCall(cw, "virtualHash", "Ljava/lang/Object;", Opcodes.INVOKEVIRTUAL, "java/lang/Object",
                "hashCode", "()I", Opcodes.IRETURN);
        emitReceiverCall(cw, "ifaceHash", "L" + ifaceInt + ";", Opcodes.INVOKEINTERFACE, ifaceInt,
                "hashCode", "()I", Opcodes.IRETURN);
        emitReceiverCall(cw, "listHash", "Ljava/util/List;", Opcodes.INVOKEINTERFACE, "java/util/List",
                "hashCode", "()I", Opcodes.IRETURN);
        org.objectweb.asm.MethodVisitor mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "objectsHash",
                "(Ljava/lang/Object;)I", null, null);
        mv.visitCode();
        mv.visitVarInsn(Opcodes.ALOAD, 0);
        mv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/util/Objects", "hashCode", "(Ljava/lang/Object;)I", false);
        mv.visitInsn(Opcodes.IRETURN);
        mv.visitMaxs(0, 0);
        mv.visitEnd();
        emitMethodRef(cw, "objectHashRef", "Ljava/util/function/ToIntFunction;", "applyAsInt", "(Ljava/lang/Object;)I",
                new Handle(Opcodes.H_INVOKEVIRTUAL, "java/lang/Object", "hashCode", "()I", false),
                "(Ljava/lang/Object;)I");
        emitMethodRef(cw, "ifaceHashRef", "Ljava/util/function/ToIntFunction;", "applyAsInt", "(Ljava/lang/Object;)I",
                new Handle(Opcodes.H_INVOKEINTERFACE, ifaceInt, "hashCode", "()I", true),
                "(L" + ifaceInt + ";)I");
        byte[] transformed = transform(intName, cw);
        List<String> hooks = hookReferences(transformed);
        assertTrue(hooks.contains("receiverHashCode"), hooks.toString());

        Class<?> sample = define(binName, transformed);
        Method virtualHash = sample.getMethod("virtualHash", Object.class);
        Method ifaceHash = sample.getMethod("ifaceHash", HashIface.class);
        Method listHash = sample.getMethod("listHash", List.class);
        Method objectsHash = sample.getMethod("objectsHash", Object.class);
        @SuppressWarnings("unchecked")
        ToIntFunction<Object> objectHashRef = (ToIntFunction<Object>) sample.getMethod("objectHashRef").invoke(null);
        @SuppressWarnings("unchecked")
        ToIntFunction<Object> ifaceHashRef = (ToIntFunction<Object>) sample.getMethod("ifaceHashRef").invoke(null);
        CustomHash custom = new CustomHash();
        for (int active = 0; active < 2; active++) {
            RewindScheduler sched = null;
            if (active == 1) {
                RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
                cfg.runDir = dir.resolve("null-hash");
                cfg.seed = 5L;
                sched = RewindScheduler.startSession(cfg);
            }
            Throwable err = null;
            try {
                assertInstanceOf(NullPointerException.class, thrownBy(virtualHash, null));
                assertInstanceOf(NullPointerException.class, thrownBy(ifaceHash, null));
                assertInstanceOf(NullPointerException.class, thrownBy(listHash, null));
                assertThrows(NullPointerException.class, () -> objectHashRef.applyAsInt(null));
                assertThrows(NullPointerException.class, () -> ifaceHashRef.applyAsInt(null));
                assertEquals(0, (int) objectsHash.invoke(null, (Object) null));
                assertEquals(123456, (int) virtualHash.invoke(null, custom));
                assertEquals(123456, objectHashRef.applyAsInt(custom));
                assertEquals("abc".hashCode(), (int) virtualHash.invoke(null, "abc"));
            } catch (Throwable t) {
                err = t;
                throw t;
            } finally {
                if (sched != null) {
                    assertEquals("pass", sched.endSession(err).status);
                }
            }
        }
    }

    @Test
    void receiverHooksRejectNullReceiverBeforeArgumentChecks() {
        assertThrows(NullPointerException.class, () -> RewindHooks.receiverHashCode(null));
        assertThrows(NullPointerException.class, () -> RewindHooks.receiverIdentityHashCode(null));
        assertEquals(0, RewindHooks.objectHashCode(null));
        assertEquals(0, RewindHooks.identityHashCode(null));
        assertThrows(NullPointerException.class, () -> RewindHooks.secureRandomNextInt(null));
        assertThrows(NullPointerException.class, () -> RewindHooks.secureRandomNextInt(null, 0));
        assertThrows(NullPointerException.class, () -> RewindHooks.secureRandomNextLong(null));
        assertThrows(NullPointerException.class, () -> RewindHooks.secureRandomNextBytes(null, new byte[1]));
        assertThrows(NullPointerException.class, () -> RewindHooks.availableProcessors((Runtime) null));
    }

    // Before the fix, Thread.currentThread().join(-1) on a managed thread was an untimed self-join: status=deadlock.
    @Test
    void activeThreadJoinAppliesJoinArgumentChecks(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("join-args");
        cfg.seed = 6L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            Thread self = Thread.currentThread();
            assertThrows(NullPointerException.class, () -> RewindHooks.threadJoin(null, "T.java", 1));
            assertThrows(NullPointerException.class, () -> RewindHooks.threadJoin(null, -1L, "T.java", 1));
            assertThrows(IllegalArgumentException.class, () -> RewindHooks.threadJoin(self, -1L, "T.java", 1));
            assertThrows(IllegalArgumentException.class,
                    () -> RewindHooks.threadJoin(self, 0L, 1_000_000, "T.java", 1));
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }
}
