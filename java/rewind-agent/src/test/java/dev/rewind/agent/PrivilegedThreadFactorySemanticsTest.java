package dev.rewind.agent;

import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindScheduler;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;

import java.lang.reflect.Method;
import java.net.URL;
import java.net.URLClassLoader;
import java.nio.file.Path;
import java.util.concurrent.ThreadFactory;
import java.util.concurrent.atomic.AtomicReference;

import static dev.rewind.agent.JvmsemTestSupport.*;
import static org.junit.jupiter.api.Assertions.*;

/**
 * A1:BC-21: Executors.privilegedThreadFactory() was rewritten to the default factory, losing the context class loader
 * captured when the factory is made. Thread.Builder settings (A1:BC-08) are JDK 21+ only and are covered by the
 * semdiff fixture ThreadBuilderSettings, because the Gradle test JVM is 17.
 */
class PrivilegedThreadFactorySemanticsTest {

    @Test
    void privilegedThreadFactoryKeepsCapturedContextClassLoader(@TempDir Path dir) throws Exception {
        String binName = "dev.rewind.testgen.PrivilegedFactorySample";
        String intName = binName.replace('.', '/');
        ClassWriter cw = newSample(intName);
        MethodVisitor mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "make",
                "()Ljava/util/concurrent/ThreadFactory;", null, null);
        mv.visitCode();
        mv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/util/concurrent/Executors", "privilegedThreadFactory",
                "()Ljava/util/concurrent/ThreadFactory;", false);
        mv.visitInsn(Opcodes.ARETURN);
        mv.visitMaxs(0, 0);
        mv.visitEnd();
        byte[] transformed = transform(intName, cw);
        assertTrue(hookReferences(transformed).contains("privilegedThreadFactory"),
                hookReferences(transformed).toString());
        Method make = define(binName, transformed).getMethod("make");

        ClassLoader orig = Thread.currentThread().getContextClassLoader();
        ClassLoader custom = new URLClassLoader(new URL[0], orig);
        for (int active = 0; active < 2; active++) {
            RewindScheduler sched = null;
            if (active == 1) {
                RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
                cfg.runDir = dir.resolve("privileged-tf");
                cfg.seed = 8L;
                sched = RewindScheduler.startSession(cfg);
            }
            Throwable err = null;
            try {
                ThreadFactory pf;
                Thread.currentThread().setContextClassLoader(custom);
                try {
                    pf = (ThreadFactory) make.invoke(null);
                } finally {
                    Thread.currentThread().setContextClassLoader(orig);
                }
                AtomicReference<ClassLoader> seen = new AtomicReference<>();
                Thread t = pf.newThread(() -> seen.set(Thread.currentThread().getContextClassLoader()));
                assertTrue(t.getName().matches("pool-\\d+-thread-1"), t.getName());
                assertFalse(t.isDaemon());
                assertEquals(Thread.NORM_PRIORITY, t.getPriority());
                t.start();
                RewindHooks.threadJoin(t, "T.java", 1);
                assertSame(custom, seen.get());
            } catch (Throwable e) {
                err = e;
                throw e;
            } finally {
                if (sched != null) {
                    assertEquals("pass", sched.endSession(err).status);
                }
            }
        }
    }
}
