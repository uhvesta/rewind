package dev.rewind.agent;

import dev.rewind.rt.RewindScheduler;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.Handle;
import org.objectweb.asm.Opcodes;

import java.lang.reflect.Method;
import java.nio.file.Path;
import java.util.List;
import java.util.function.ToLongFunction;

import static dev.rewind.agent.JvmsemTestSupport.*;
import static org.junit.jupiter.api.Assertions.*;

/**
 * A1:BC-07: Thread.threadId() (final, JDK 19+) has its own hook that never dispatches to a getId() override;
 * getId() keeps honouring an override, inactive and active. Managed threads keep their deterministic 1000+n ids.
 * The Gradle test JVM is 17 (no Thread.threadId()), so the override-vs-final assertions run only on 19+; the
 * semdiff fixture ThreadIdVsGetId covers JDK 21 and 25.
 */
class ThreadIdSemanticsTest {

    public static class OverridingIdThread extends Thread {
        @Override
        public long getId() {
            return -7L;
        }
    }

    @Test
    void threadIdHookIgnoresGetIdOverrideWhileGetIdHonoursIt(@TempDir Path dir) throws Exception {
        String binName = "dev.rewind.testgen.ThreadIdOverrideSample";
        String intName = binName.replace('.', '/');
        ClassWriter cw = newSample(intName);
        for (String m : new String[] {"getId", "threadId"}) {
            emitReceiverCall(cw, m, "Ljava/lang/Thread;", Opcodes.INVOKEVIRTUAL, "java/lang/Thread", m, "()J",
                    Opcodes.LRETURN);
        }
        emitMethodRef(cw, "threadIdRef", "Ljava/util/function/ToLongFunction;", "applyAsLong", "(Ljava/lang/Object;)J",
                new Handle(Opcodes.H_INVOKEVIRTUAL, "java/lang/Thread", "threadId", "()J", false),
                "(Ljava/lang/Thread;)J");
        byte[] transformed = transform(intName, cw);
        List<String> hooks = hookReferences(transformed);
        assertTrue(hooks.contains("threadThreadId") && hooks.contains("threadGetId"), hooks.toString());

        Class<?> sample = define(binName, transformed);
        Method getId = sample.getMethod("getId", Thread.class);
        Method threadId = sample.getMethod("threadId", Thread.class);
        @SuppressWarnings("unchecked")
        ToLongFunction<Thread> threadIdRef = (ToLongFunction<Thread>) sample.getMethod("threadIdRef").invoke(null);

        OverridingIdThread odd = new OverridingIdThread();
        Thread plain = new Thread(() -> { });
        boolean hasThreadId = Runtime.version().feature() >= 19;
        assertEquals(-7L, (long) getId.invoke(null, odd));
        assertEquals(plain.getId(), (long) threadId.invoke(null, plain));
        if (hasThreadId) {
            assertTrue((long) threadId.invoke(null, odd) > 0);
            assertTrue(threadIdRef.applyAsLong(odd) > 0);
        }

        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("tid-override");
        cfg.seed = 7L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            Thread main = Thread.currentThread();
            assertEquals(1000L, (long) getId.invoke(null, main));
            assertEquals(1000L, (long) threadId.invoke(null, main));
            assertEquals(1000L, threadIdRef.applyAsLong(main));
            assertEquals(-7L, (long) getId.invoke(null, odd));
            assertEquals(plain.getId(), (long) threadId.invoke(null, plain));
            if (hasThreadId) {
                assertTrue((long) threadId.invoke(null, odd) > 0);
            }
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }
}
