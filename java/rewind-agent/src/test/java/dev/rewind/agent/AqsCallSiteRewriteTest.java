package dev.rewind.agent;

import dev.rewind.rt.RewindInstrumentationCoverage;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;
import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassVisitor;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;

import javax.tools.JavaCompiler;
import javax.tools.ToolProvider;
import java.io.ByteArrayOutputStream;
import java.net.URL;
import java.net.URLClassLoader;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.Semaphore;

import static org.junit.jupiter.api.Assertions.*;

/**
 * F-JVMSEM-09 (A1:BC-09): AbstractQueuedSynchronizer subclasses are instrumented, and calls of the final AQS/AQLS
 * acquire/release entry points and modelled queue queries on synchronizer receivers become RewindAqsHooks calls;
 * same-named methods of other types (Semaphore.acquire(int)) stay. Unmodelled constructs are recorded as gaps.
 */
class AqsCallSiteRewriteTest {

    private static final String MUTEX = "package sample.aqs;\n"
            + "import java.util.concurrent.locks.*;\n"
            + "public class SrcMutex extends AbstractQueuedSynchronizer {\n"
            + "    protected boolean tryAcquire(int a) { return compareAndSetState(0, 1); }\n"
            + "    protected boolean tryRelease(int a) { setState(0); return true; }\n"
            + "    public void lock() { acquire(1); }\n"
            + "    public boolean unlock() { return release(1); }\n"
            + "    public Condition newCondition() { return new ConditionObject(); }\n"
            + "}\n";
    private static final String DERIVED = "package sample.aqs;\n"
            + "public class SrcDerived extends SrcMutex {\n"
            + "    public boolean timed() throws InterruptedException { return tryAcquireNanos(1, 1000L); }\n"
            + "}\n";
    private static final String LONG_MUTEX = "package sample.aqs;\n"
            + "import java.util.concurrent.locks.*;\n"
            + "public class SrcLong extends AbstractQueuedLongSynchronizer {\n"
            + "    protected boolean tryAcquire(long a) { return compareAndSetState(0L, a); }\n"
            + "    protected boolean tryRelease(long a) { setState(0L); return true; }\n"
            + "    public void lock() { acquire(1L); }\n"
            + "    public void unlock() { release(1L); }\n"
            + "}\n";
    private static final String USER = "package sample.aqs;\n"
            + "import java.util.concurrent.Semaphore;\n"
            + "import java.util.concurrent.locks.AbstractQueuedSynchronizer;\n"
            + "public class SrcUser {\n"
            + "    public static String use(SrcMutex m, SrcLong l, Semaphore s) throws Exception {\n"
            + "        m.lock();\n"
            + "        boolean q = m.hasQueuedThreads();\n"
            + "        s.acquire(1);\n"
            + "        s.release(1);\n"
            + "        AbstractQueuedSynchronizer a = m;\n"
            + "        int len = a.getQueueLength();\n"
            + "        int listed = m.getQueuedThreads().size();\n"
            + "        boolean u = m.unlock();\n"
            + "        l.lock();\n"
            + "        l.unlock();\n"
            + "        boolean t = new SrcDerived().timed();\n"
            + "        return q + \",\" + len + \",\" + listed + \",\" + u + \",\" + t;\n"
            + "    }\n"
            + "}\n";

    @Test
    void synchronizerSubclassesAndTheirCallersAreRewritten(@TempDir Path dir) throws Exception {
        Path classes = compile(dir);
        RewindInstrumentationCoverage.resetForTest();
        try (TransformingLoader loader = new TransformingLoader(classes)) {
            byte[] mutex = loader.transformed("sample/aqs/SrcMutex");
            byte[] derived = loader.transformed("sample/aqs/SrcDerived");
            byte[] longMutex = loader.transformed("sample/aqs/SrcLong");
            byte[] user = loader.transformed("sample/aqs/SrcUser");

            assertEquals(List.of("acquire(Ljava/lang/Object;ILjava/lang/String;I)V",
                    "release(Ljava/lang/Object;ILjava/lang/String;I)Z"), aqsHookCalls(mutex));
            assertEquals(List.of("tryAcquireNanos(Ljava/lang/Object;IJLjava/lang/String;I)Z"), aqsHookCalls(derived));
            assertEquals(List.of("acquire(Ljava/lang/Object;JLjava/lang/String;I)V",
                    "release(Ljava/lang/Object;JLjava/lang/String;I)Z"), aqsHookCalls(longMutex));
            assertEquals(List.of("hasQueuedThreads(Ljava/lang/Object;)Z", "getQueueLength(Ljava/lang/Object;)I"),
                    aqsHookCalls(user));
            List<String> virtualCalls = virtualCalls(user);
            assertTrue(virtualCalls.contains("java/util/concurrent/Semaphore.acquire(I)V"), virtualCalls.toString());
            assertTrue(virtualCalls.contains("java/util/concurrent/Semaphore.release(I)V"), virtualCalls.toString());
            assertTrue(virtualCalls.contains("sample/aqs/SrcMutex.getQueuedThreads()Ljava/util/Collection;"),
                    "unmodelled query stays: " + virtualCalls);
            for (byte[] b : new byte[][]{mutex, derived, longMutex, user}) {
                for (String call : virtualCalls(b)) {
                    assertFalse(call.matches("sample/aqs/Src\\w+\\.(acquire|release|tryAcquireNanos)\\(.*"), call);
                }
            }

            assertTrue(hasGap("sample/aqs/SrcMutex", "aqs_condition_not_modelled"), gaps());
            assertTrue(hasGap("sample/aqs/SrcUser", "aqs_queue_introspection_not_modelled"), gaps());

            // Without a session the rewritten classes behave exactly like the originals.
            Class<?> userClass = loader.loadClass("sample.aqs.SrcUser");
            Object m = loader.loadClass("sample.aqs.SrcMutex").getConstructor().newInstance();
            Object l = loader.loadClass("sample.aqs.SrcLong").getConstructor().newInstance();
            Object result = userClass.getMethod("use", m.getClass(), l.getClass(), Semaphore.class)
                    .invoke(null, m, l, new Semaphore(1));
            assertEquals("false,0,0,true,true", result);
        }
    }

    @Test
    void hookDescriptorIgnoresNonSynchronizerOwnersAndOtherShapes() {
        ClassLoader cl = AqsCallSiteRewriteTest.class.getClassLoader();
        String aqs = "java/util/concurrent/locks/AbstractQueuedSynchronizer";
        assertEquals("(Ljava/lang/Object;ILjava/lang/String;I)V",
                AqsCallSiteRewriter.hookDescriptor(cl, "x/Y", aqs, "acquireShared", "(I)V"));
        assertEquals("(Ljava/lang/Object;IJLjava/lang/String;I)Z",
                AqsCallSiteRewriter.hookDescriptor(cl, "x/Y", aqs, "tryAcquireSharedNanos", "(IJ)Z"));
        assertEquals("(Ljava/lang/Object;)Z",
                AqsCallSiteRewriter.hookDescriptor(cl, "x/Y", aqs, "hasQueuedPredecessors", "()Z"));
        assertNull(AqsCallSiteRewriter.hookDescriptor(cl, "x/Y", "java/util/concurrent/Semaphore", "acquire", "(I)V"));
        assertNull(AqsCallSiteRewriter.hookDescriptor(cl, "x/Y", aqs, "acquire", "(J)V"),
                "a long-argument shape on an int synchronizer is not the final entry point");
        assertNull(AqsCallSiteRewriter.hookDescriptor(cl, "x/Y", "java/lang/Object", "release", "(I)Z"));
        assertNull(AqsCallSiteRewriter.hookDescriptor(cl, "x/Y", aqs, "tryAcquire", "(I)Z"),
                "the user's protected tryAcquire is never rewritten");
    }

    private static Path compile(Path dir) throws Exception {
        Path src = dir.resolve("src/sample/aqs");
        Files.createDirectories(src);
        Files.write(src.resolve("SrcMutex.java"), MUTEX.getBytes(StandardCharsets.UTF_8));
        Files.write(src.resolve("SrcDerived.java"), DERIVED.getBytes(StandardCharsets.UTF_8));
        Files.write(src.resolve("SrcLong.java"), LONG_MUTEX.getBytes(StandardCharsets.UTF_8));
        Files.write(src.resolve("SrcUser.java"), USER.getBytes(StandardCharsets.UTF_8));
        Path out = dir.resolve("classes");
        Files.createDirectories(out);
        JavaCompiler javac = ToolProvider.getSystemJavaCompiler();
        ByteArrayOutputStream err = new ByteArrayOutputStream();
        int rc = javac.run(null, null, err, "-d", out.toString(),
                src.resolve("SrcMutex.java").toString(), src.resolve("SrcDerived.java").toString(),
                src.resolve("SrcLong.java").toString(), src.resolve("SrcUser.java").toString());
        assertEquals(0, rc, err.toString());
        return out;
    }

    private static List<String> aqsHookCalls(byte[] bytes) {
        List<String> out = new ArrayList<>();
        scan(bytes, (op, owner, name, desc) -> {
            if (op == Opcodes.INVOKESTATIC && AqsCallSiteRewriter.HOOKS.equals(owner)) {
                out.add(name + desc);
            }
        });
        return out;
    }

    private static List<String> virtualCalls(byte[] bytes) {
        List<String> out = new ArrayList<>();
        scan(bytes, (op, owner, name, desc) -> {
            if (op == Opcodes.INVOKEVIRTUAL) {
                out.add(owner + "." + name + desc);
            }
        });
        return out;
    }

    private interface CallSink {
        void call(int op, String owner, String name, String desc);
    }

    private static void scan(byte[] bytes, CallSink sink) {
        new ClassReader(bytes).accept(new ClassVisitor(Opcodes.ASM9) {
            @Override
            public MethodVisitor visitMethod(int access, String name, String desc, String sig, String[] ex) {
                return new MethodVisitor(Opcodes.ASM9) {
                    @Override
                    public void visitMethodInsn(int op, String owner, String mName, String mDesc, boolean itf) {
                        sink.call(op, owner, mName, mDesc);
                    }
                };
            }
        }, 0);
    }

    private static boolean hasGap(String className, String reasonPrefix) {
        for (RewindInstrumentationCoverage.Gap g : RewindInstrumentationCoverage.snapshot()) {
            if (g.className.equals(className) && g.reason.startsWith(reasonPrefix)) {
                return true;
            }
        }
        return false;
    }

    private static String gaps() {
        StringBuilder sb = new StringBuilder();
        for (RewindInstrumentationCoverage.Gap g : RewindInstrumentationCoverage.snapshot()) {
            sb.append(g.className).append(' ').append(g.kind).append(' ').append(g.reason).append('\n');
        }
        return sb.toString();
    }

    /** Defines classes from {@code dir} through the transformer (resources stay readable for type lookups). */
    private static final class TransformingLoader extends URLClassLoader {
        private final Path dir;
        private final RewindClassTransformer transformer = new RewindClassTransformer();
        private final java.util.Map<String, byte[]> transformed = new java.util.HashMap<>();

        TransformingLoader(Path dir) throws Exception {
            super(new URL[]{dir.toUri().toURL()}, AqsCallSiteRewriteTest.class.getClassLoader());
            this.dir = dir;
        }

        synchronized byte[] transformed(String internalName) throws Exception {
            byte[] cached = transformed.get(internalName);
            if (cached != null) {
                return cached;
            }
            byte[] raw = Files.readAllBytes(dir.resolve(internalName + ".class"));
            byte[] out = transformer.transform(this, internalName, null, null, raw);
            assertNotNull(out, "must be instrumented: " + internalName);
            transformed.put(internalName, out);
            return out;
        }

        @Override
        protected Class<?> loadClass(String name, boolean resolve) throws ClassNotFoundException {
            synchronized (getClassLoadingLock(name)) {
                Class<?> existing = findLoadedClass(name);
                if (existing != null) {
                    return existing;
                }
                if (name.startsWith("sample.aqs.")) {
                    try {
                        byte[] b = transformed(name.replace('.', '/'));
                        return defineClass(name, b, 0, b.length);
                    } catch (Exception e) {
                        throw new ClassNotFoundException(name, e);
                    }
                }
                return super.loadClass(name, resolve);
            }
        }
    }
}
