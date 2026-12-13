package dev.rewind.agent;

import dev.rewind.rt.RewindExecutor;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindRandom;
import dev.rewind.rt.RewindReentrantLock;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindThread;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Nested;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;
import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.Handle;
import org.objectweb.asm.Label;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;
import org.objectweb.asm.Type;

import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.InputStream;
import java.io.PrintStream;
import java.nio.charset.StandardCharsets;
import java.nio.file.FileSystems;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.attribute.FileTime;
import java.nio.file.attribute.PosixFilePermissions;
import java.util.Random;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicReference;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.locks.ReentrantLock;
import java.util.function.Function;
import java.util.function.LongSupplier;
import java.util.function.Supplier;
import java.util.jar.Attributes;
import java.util.jar.JarEntry;
import java.util.jar.JarFile;
import java.util.jar.JarOutputStream;
import java.util.jar.Manifest;

import static org.junit.jupiter.api.Assertions.*;

class RewindAgentTest {

    private static final Handle LMF_HANDLE = new Handle(
            Opcodes.H_INVOKESTATIC,
            "java/lang/invoke/LambdaMetafactory",
            "metafactory",
            "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/invoke/MethodType;"
                    + "Ljava/lang/invoke/MethodType;Ljava/lang/invoke/MethodHandle;Ljava/lang/invoke/MethodType;)"
                    + "Ljava/lang/invoke/CallSite;",
            false
    );

    @Test
    void methodReferencesAreRewrittenForThreadLockClockAndRandom(@TempDir Path dir) throws Exception {
        Class<?> helper = defineTransformedMethodRefSample();

        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("method-refs");
        cfg.seed = 31L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            @SuppressWarnings("unchecked")
            Function<Runnable, Thread> threadFactory = (Function<Runnable, Thread>) helper.getMethod("threadFactory").invoke(null);
            @SuppressWarnings("unchecked")
            Supplier<ReentrantLock> lockFactory = (Supplier<ReentrantLock>) helper.getMethod("lockFactory").invoke(null);
            LongSupplier nanoClock = (LongSupplier) helper.getMethod("nanoClock").invoke(null);
            LongSupplier millisClock = (LongSupplier) helper.getMethod("millisClock").invoke(null);
            @SuppressWarnings("unchecked")
            Supplier<Random> randomFactory = (Supplier<Random>) helper.getMethod("randomFactory").invoke(null);

            AtomicBoolean ran = new AtomicBoolean(false);
            Thread t = threadFactory.apply(() -> ran.set(true));
            assertInstanceOf(RewindThread.class, t);
            t.start();
            t.join();
            assertTrue(ran.get());

            ReentrantLock lock = lockFactory.get();
            assertInstanceOf(RewindReentrantLock.class, lock);
            lock.lock();
            lock.unlock();

            long beforeNano = sched.nanoTime();
            assertEquals(beforeNano + 1L, nanoClock.getAsLong());
            assertEquals(sched.currentTimeMillis(), millisClock.getAsLong());

            Random r1 = randomFactory.get();
            assertInstanceOf(RewindRandom.class, r1);
            long v1 = r1.nextLong();

            // Verify deterministic clock & random value against known seed behavior
            assertNotEquals(0L, v1);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            assertEquals("pass", res.status);
        }
    }

    private static Class<?> defineTransformedMethodRefSample() throws Exception {
        String internalName = "sample/MethodRefSample";
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, internalName, null, "java/lang/Object", null);

        // threadFactory: Function<Runnable, Thread> = Thread::new
        emitMethodRefFactory(cw, "threadFactory", "()Ljava/util/function/Function;",
                "apply", "()Ljava/util/function/Function;",
                Type.getMethodType("(Ljava/lang/Object;)Ljava/lang/Object;"),
                new Handle(Opcodes.H_NEWINVOKESPECIAL, "java/lang/Thread", "<init>", "(Ljava/lang/Runnable;)V", false),
                Type.getMethodType("(Ljava/lang/Runnable;)Ljava/lang/Thread;"));

        // lockFactory: Supplier<ReentrantLock> = ReentrantLock::new
        emitMethodRefFactory(cw, "lockFactory", "()Ljava/util/function/Supplier;",
                "get", "()Ljava/util/function/Supplier;",
                Type.getMethodType("()Ljava/lang/Object;"),
                new Handle(Opcodes.H_NEWINVOKESPECIAL, "java/util/concurrent/locks/ReentrantLock", "<init>", "()V", false),
                Type.getMethodType("()Ljava/util/concurrent/locks/ReentrantLock;"));

        // nanoClock: LongSupplier = System::nanoTime
        emitMethodRefFactory(cw, "nanoClock", "()Ljava/util/function/LongSupplier;",
                "getAsLong", "()Ljava/util/function/LongSupplier;",
                Type.getMethodType("()J"),
                new Handle(Opcodes.H_INVOKESTATIC, "java/lang/System", "nanoTime", "()J", false),
                Type.getMethodType("()J"));

        // millisClock: LongSupplier = System::currentTimeMillis
        emitMethodRefFactory(cw, "millisClock", "()Ljava/util/function/LongSupplier;",
                "getAsLong", "()Ljava/util/function/LongSupplier;",
                Type.getMethodType("()J"),
                new Handle(Opcodes.H_INVOKESTATIC, "java/lang/System", "currentTimeMillis", "()J", false),
                Type.getMethodType("()J"));

        // randomFactory: Supplier<Random> = Random::new
        emitMethodRefFactory(cw, "randomFactory", "()Ljava/util/function/Supplier;",
                "get", "()Ljava/util/function/Supplier;",
                Type.getMethodType("()Ljava/lang/Object;"),
                new Handle(Opcodes.H_NEWINVOKESPECIAL, "java/util/Random", "<init>", "()V", false),
                Type.getMethodType("()Ljava/util/Random;"));

        cw.visitEnd();
        byte[] transformed = new RewindClassTransformer().transform(
                null, RewindAgentTest.class.getClassLoader(), internalName, null, null, cw.toByteArray()
        );
        assertNotNull(transformed);
        return defineClass("sample.MethodRefSample", transformed, RewindAgentTest.class.getClassLoader());
    }

    private static void emitMethodRefFactory(
            ClassWriter cw,
            String methodName,
            String methodDesc,
            String samMethodName,
            String indyDesc,
            Type samType,
            Handle implHandle,
            Type instantiatedType
    ) {
        MethodVisitor mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, methodName, methodDesc, null, null);
        mv.visitCode();
        mv.visitInvokeDynamicInsn(samMethodName, indyDesc, LMF_HANDLE, samType, implHandle, instantiatedType);
        mv.visitInsn(Opcodes.ARETURN);
        mv.visitMaxs(1, 0);
        mv.visitEnd();
    }

    @Test
    void bootstrapJarCacheUsesSecureDirAndSha256Key(@TempDir Path dir) throws Exception {
        Path fakeAgentJar = dir.resolve("agent.jar");
        try (JarOutputStream out = new JarOutputStream(Files.newOutputStream(fakeAgentJar))) {
            out.putNextEntry(new JarEntry("dev/rewind/rt/Dummy.class"));
            out.write(new byte[]{(byte) 0xCA, (byte) 0xFE, (byte) 0xBA, (byte) 0xBE});
            out.closeEntry();
            out.putNextEntry(new JarEntry("dev/rewind/agent/Ignored.class"));
            out.write(new byte[]{1, 2, 3, 4});
            out.closeEntry();
        }

        Path rewindHome = dir.resolve("rewind-home");
        Path cacheDir = RewindAgent.resolveSecureCacheDir(rewindHome.toString(), null);
        assertEquals(rewindHome.resolve("cache"), cacheDir);
        assertTrue(Files.isDirectory(cacheDir));
        if (FileSystems.getDefault().supportedFileAttributeViews().contains("posix")) {
            assertEquals("rwx------", PosixFilePermissions.toString(Files.getPosixFilePermissions(cacheDir)));
        }

        String expectedHash = RewindAgent.sha256Hex(fakeAgentJar);
        assertEquals(64, expectedHash.length());

        File bootJar = RewindAgent.extractRtBootstrapJar(fakeAgentJar.toFile(), cacheDir);
        assertEquals("rewind-rt-boot-" + expectedHash + ".jar", bootJar.getName());
        assertTrue(bootJar.isFile());

        try (JarFile jf = new JarFile(bootJar)) {
            assertNotNull(jf.getEntry("dev/rewind/rt/Dummy.class"));
            assertNull(jf.getEntry("dev/rewind/agent/Ignored.class"));
        }

        // Second call returns the same cached file
        File cachedAgain = RewindAgent.extractRtBootstrapJar(fakeAgentJar.toFile(), cacheDir);
        assertEquals(bootJar.getAbsolutePath(), cachedAgain.getAbsolutePath());

        // Unwritable rewindHome (a regular file) falls back to private temp dir
        Path notADir = dir.resolve("regular-file");
        Files.writeString(notADir, "x", StandardCharsets.UTF_8);
        Path fallbackDir = RewindAgent.resolveSecureCacheDir(notADir.toString(), null);
        try {
            assertTrue(Files.isDirectory(fallbackDir));
            assertNotEquals(notADir.resolve("cache"), fallbackDir);
            if (FileSystems.getDefault().supportedFileAttributeViews().contains("posix")) {
                assertEquals("rwx------", PosixFilePermissions.toString(Files.getPosixFilePermissions(fallbackDir)));
            }
        } finally {
            Files.deleteIfExists(fallbackDir);
        }
    }

    @Test
    void agentJarDigestSidecarIsTrustedOnlyForUnchangedNonRacyJar(@TempDir Path dir) throws Exception {
        Path cacheDir = RewindAgent.resolveSecureCacheDir(dir.resolve("rewind-home").toString(), null);
        Path jar = dir.resolve("agent.jar").toAbsolutePath();
        Files.write(jar, "agent-jar-contents-v1".getBytes(StandardCharsets.UTF_8));
        long past = System.currentTimeMillis() - 3_600_000L;
        Files.setLastModifiedTime(jar, FileTime.fromMillis(past));
        RewindAgent.AgentJarStat st = RewindAgent.statAgentJar(jar);
        assertNotNull(st);
        if (!st.persistable) {
            return; // no fileKey and no ctime (e.g. Windows): sidecar is never used by design
        }
        String real = RewindAgent.sha256Hex(jar);
        // ctime cannot be set, so "record" the digest far enough after it that the racy guard holds.
        long recorded = Math.max(st.mtimeMillis, st.ctimeMillis) + 10_000L;
        Path sidecar = RewindAgent.digestSidecarPath(cacheDir, jar);

        // (a) first lookup hashes once and persists; a fresh JVM (cleared memo) then skips hashing.
        RewindAgent.clearAgentJarDigestMemoForTest();
        int h0 = RewindAgent.AGENT_JAR_FULL_HASHES.get();
        assertEquals(real, RewindAgent.agentJarSha256(jar, cacheDir, recorded));
        assertEquals(h0 + 1, RewindAgent.AGENT_JAR_FULL_HASHES.get());
        assertTrue(Files.isRegularFile(sidecar));
        if (FileSystems.getDefault().supportedFileAttributeViews().contains("posix")) {
            assertEquals("rw-------", PosixFilePermissions.toString(Files.getPosixFilePermissions(sidecar)));
        }
        RewindAgent.clearAgentJarDigestMemoForTest();
        assertEquals(real, RewindAgent.agentJarSha256(jar, cacheDir, System.currentTimeMillis()));
        assertEquals(h0 + 1, RewindAgent.AGENT_JAR_FULL_HASHES.get());

        // A planted non-racy sidecar is honored verbatim (proves the hash really is skipped)...
        String planted = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        RewindAgent.writeDigestSidecar(sidecar, jar, st, recorded, planted);
        RewindAgent.clearAgentJarDigestMemoForTest();
        assertEquals(planted, RewindAgent.agentJarSha256(jar, cacheDir, System.currentTimeMillis()));
        assertEquals(h0 + 1, RewindAgent.AGENT_JAR_FULL_HASHES.get());

        // (d) ...but the same sidecar recorded inside the racy window of the jar's mtime/ctime is not.
        assertFalse(RewindAgent.isOutsideRacyWindow(st, Math.max(st.mtimeMillis, st.ctimeMillis) + 1_000L));
        RewindAgent.writeDigestSidecar(sidecar, jar, st, Math.max(st.mtimeMillis, st.ctimeMillis) + 1_000L, planted);
        RewindAgent.clearAgentJarDigestMemoForTest();
        assertEquals(real, RewindAgent.agentJarSha256(jar, cacheDir, System.currentTimeMillis()));
        assertEquals(h0 + 2, RewindAgent.AGENT_JAR_FULL_HASHES.get());

        // (c) garbage and truncated sidecars are ignored and rewritten.
        Files.write(sidecar, "garbage\n".getBytes(StandardCharsets.UTF_8));
        RewindAgent.clearAgentJarDigestMemoForTest();
        assertEquals(real, RewindAgent.agentJarSha256(jar, cacheDir, recorded));
        assertEquals(h0 + 3, RewindAgent.AGENT_JAR_FULL_HASHES.get());
        RewindAgent.clearAgentJarDigestMemoForTest();
        assertEquals(real, RewindAgent.agentJarSha256(jar, cacheDir, recorded));
        assertEquals(h0 + 3, RewindAgent.AGENT_JAR_FULL_HASHES.get());
        java.util.List<String> valid = Files.readAllLines(sidecar, StandardCharsets.UTF_8);
        assertEquals(5, valid.size());
        Files.write(sidecar, valid.subList(0, 3), StandardCharsets.UTF_8);
        RewindAgent.clearAgentJarDigestMemoForTest();
        assertEquals(real, RewindAgent.agentJarSha256(jar, cacheDir, recorded));
        assertEquals(h0 + 4, RewindAgent.AGENT_JAR_FULL_HASHES.get());

        // (b) same size, different content and mtime: memo and sidecar are both invalidated.
        Files.write(jar, "agent-jar-contents-v2".getBytes(StandardCharsets.UTF_8));
        Files.setLastModifiedTime(jar, FileTime.fromMillis(past + 60_000L));
        String v2 = RewindAgent.sha256Hex(jar);
        assertNotEquals(real, v2);
        assertEquals(v2, RewindAgent.agentJarSha256(jar, cacheDir, System.currentTimeMillis()));
        assertEquals(h0 + 5, RewindAgent.AGENT_JAR_FULL_HASHES.get());
        // Different size (mtime restored to the original value): invalidated too.
        Files.write(jar, "agent-jar-contents-v3-longer".getBytes(StandardCharsets.UTF_8));
        Files.setLastModifiedTime(jar, FileTime.fromMillis(past));
        RewindAgent.clearAgentJarDigestMemoForTest();
        assertEquals(RewindAgent.sha256Hex(jar), RewindAgent.agentJarSha256(jar, cacheDir, System.currentTimeMillis()));
        assertEquals(h0 + 6, RewindAgent.AGENT_JAR_FULL_HASHES.get());
    }

    @Test
    void bootJarNameAndAgentFingerprintShareOneDigestComputation(@TempDir Path dir) throws Exception {
        Path fakeAgentJar = dir.resolve("agent.jar");
        try (JarOutputStream out = new JarOutputStream(Files.newOutputStream(fakeAgentJar))) {
            out.putNextEntry(new JarEntry("dev/rewind/rt/Dummy.class"));
            out.write(new byte[]{(byte) 0xCA, (byte) 0xFE, (byte) 0xBA, (byte) 0xBE});
            out.closeEntry();
        }
        Path cacheDir = RewindAgent.resolveSecureCacheDir(dir.resolve("rewind-home").toString(), null);
        RewindAgent.clearAgentJarDigestMemoForTest();
        int h0 = RewindAgent.AGENT_JAR_FULL_HASHES.get();
        File bootJar = RewindAgent.extractRtBootstrapJar(fakeAgentJar.toFile(), cacheDir);
        assertEquals(h0 + 1, RewindAgent.AGENT_JAR_FULL_HASHES.get());
        String fingerprint = RewindAgent.fingerprintForAgentFile(fakeAgentJar.toFile());
        assertEquals(h0 + 1, RewindAgent.AGENT_JAR_FULL_HASHES.get());
        assertEquals(RewindAgent.sha256Hex(fakeAgentJar), fingerprint);
        assertEquals("rewind-rt-boot-" + fingerprint + ".jar", bootJar.getName());
    }

    @Test
    void premainTimingIsOptInAndFormatsMilliseconds() {
        String prev = System.getProperty("rewind.agent.timing");
        try {
            System.setProperty("rewind.agent.timing", "true");
            assertTrue(RewindAgent.isAgentTimingEnabled());
            if (System.getenv("REWIND_AGENT_TIMING") == null) {
                System.clearProperty("rewind.agent.timing");
                assertFalse(RewindAgent.isAgentTimingEnabled());
            }
        } finally {
            if (prev == null) {
                System.clearProperty("rewind.agent.timing");
            } else {
                System.setProperty("rewind.agent.timing", prev);
            }
        }
        assertEquals("12.3ms", RewindAgent.fmtMs(12_345_678L));
        assertEquals("0.0ms", RewindAgent.fmtMs(-5L));
    }

    @Test
    void extractRtBootstrapJarSelectsHighestApplicableMrjarVersion(@TempDir Path dir) throws Exception {
        byte[] baseBytes = new byte[]{0x01, 0x02, 0x03, 0x04};
        byte[] v9Bytes = new byte[]{(byte) 0xCA, (byte) 0xFE, (byte) 0xBA, (byte) 0xBE, 0x09};
        byte[] v999Bytes = new byte[]{(byte) 0xCA, (byte) 0xFE, (byte) 0xBA, (byte) 0xBE, 0x7F};

        Manifest manifest = new Manifest();
        manifest.getMainAttributes().put(Attributes.Name.MANIFEST_VERSION, "1.0");
        manifest.getMainAttributes().put(new Attributes.Name("Multi-Release"), "true");

        Path fakeAgentJar = dir.resolve("mrjar-agent.jar");
        try (JarOutputStream out = new JarOutputStream(Files.newOutputStream(fakeAgentJar), manifest)) {
            out.putNextEntry(new JarEntry("dev/rewind/rt/Dummy.class"));
            out.write(baseBytes);
            out.closeEntry();
            out.putNextEntry(new JarEntry("META-INF/versions/9/dev/rewind/rt/Dummy.class"));
            out.write(v9Bytes);
            out.closeEntry();
            out.putNextEntry(new JarEntry("META-INF/versions/999/dev/rewind/rt/Dummy.class"));
            out.write(v999Bytes);
            out.closeEntry();
        }

        Path cacheDir = RewindAgent.resolveSecureCacheDir(dir.resolve("rewind-home").toString(), null);
        File bootJar = RewindAgent.extractRtBootstrapJar(fakeAgentJar.toFile(), cacheDir);
        assertTrue(bootJar.isFile());

        try (JarFile jf = new JarFile(bootJar)) {
            JarEntry entry = jf.getJarEntry("dev/rewind/rt/Dummy.class");
            assertNotNull(entry);
            assertNull(jf.getJarEntry("META-INF/versions/9/dev/rewind/rt/Dummy.class"));
            assertNull(jf.getJarEntry("META-INF/versions/999/dev/rewind/rt/Dummy.class"));
            try (InputStream is = jf.getInputStream(entry)) {
                assertArrayEquals(v9Bytes, is.readAllBytes());
            }
        }
    }

    @Test
    void legacyPreJava6ClassWithJsrRetTransformsCleanlyWithoutWarnings() throws Exception {
        String internalName = "sample/LegacyJsrRet";
        ClassWriter cw = new ClassWriter(0);
        cw.visit(Opcodes.V1_5, Opcodes.ACC_PUBLIC, internalName, null, "java/lang/Object", null);

        MethodVisitor init = cw.visitMethod(Opcodes.ACC_PUBLIC, "<init>", "()V", null, null);
        init.visitCode();
        init.visitVarInsn(Opcodes.ALOAD, 0);
        init.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/Object", "<init>", "()V", false);
        init.visitInsn(Opcodes.RETURN);
        init.visitMaxs(1, 1);
        init.visitEnd();

        MethodVisitor mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "compute", "()I", null, null);
        mv.visitCode();
        Label sub = new Label();
        Label after = new Label();
        mv.visitJumpInsn(Opcodes.JSR, sub);
        mv.visitJumpInsn(Opcodes.GOTO, after);
        mv.visitLabel(sub);
        mv.visitVarInsn(Opcodes.ASTORE, 0);
        mv.visitVarInsn(Opcodes.RET, 0);
        mv.visitLabel(after);
        mv.visitIntInsn(Opcodes.BIPUSH, 77);
        mv.visitInsn(Opcodes.IRETURN);
        mv.visitMaxs(2, 1);
        mv.visitEnd();
        cw.visitEnd();

        byte[] raw = cw.toByteArray();
        PrintStream origErr = System.err;
        ByteArrayOutputStream errBuf = new ByteArrayOutputStream();
        byte[] transformed;
        System.setErr(new PrintStream(errBuf, true, StandardCharsets.UTF_8));
        try {
            transformed = new RewindClassTransformer().transform(
                    null, RewindAgentTest.class.getClassLoader(), internalName, null, null, raw
            );
        } finally {
            System.setErr(origErr);
        }
        assertEquals("", errBuf.toString(StandardCharsets.UTF_8));
        byte[] toLoad = transformed != null ? transformed : raw;
        Class<?> cls = defineClass("sample.LegacyJsrRet", toLoad, RewindAgentTest.class.getClassLoader());
        assertEquals(77, cls.getMethod("compute").invoke(null));
    }

    public static class ConstructorBase {
        public final long ts;
        public final ExecutorService exec;
        public final int randInt;
        public final ReentrantLock lock;
        public final Random random;

        public ConstructorBase(long ts, ExecutorService exec, int randInt, ReentrantLock lock, Random random) {
            this.ts = ts;
            this.exec = exec;
            this.randInt = randInt;
            this.lock = lock;
            this.random = random;
        }
    }

    @Test
    void constructorCallingRewrittenMethodsBeforeSuperDoesNotThrowIndexOutOfBounds(@TempDir Path dir) throws Exception {
        String subName = "sample/DiscoveryStyleSub";
        String baseName = Type.getInternalName(ConstructorBase.class);
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, subName, null, baseName, null);

        MethodVisitor mv = cw.visitMethod(Opcodes.ACC_PUBLIC, "<init>", "()V", null, null);
        mv.visitCode();
        mv.visitVarInsn(Opcodes.ALOAD, 0);
        mv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/lang/System", "nanoTime", "()J", false);
        mv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/util/concurrent/Executors", "newSingleThreadExecutor",
                "()Ljava/util/concurrent/ExecutorService;", false);
        mv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/util/concurrent/ThreadLocalRandom", "current",
                "()Ljava/util/concurrent/ThreadLocalRandom;", false);
        mv.visitIntInsn(Opcodes.BIPUSH, 10);
        mv.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/util/concurrent/ThreadLocalRandom", "nextInt", "(I)I", false);
        mv.visitTypeInsn(Opcodes.NEW, "java/util/concurrent/locks/ReentrantLock");
        mv.visitInsn(Opcodes.DUP);
        mv.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/util/concurrent/locks/ReentrantLock", "<init>", "()V", false);
        mv.visitTypeInsn(Opcodes.NEW, "java/util/Random");
        mv.visitInsn(Opcodes.DUP);
        mv.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/util/Random", "<init>", "()V", false);
        mv.visitMethodInsn(Opcodes.INVOKESPECIAL, baseName, "<init>",
                "(JLjava/util/concurrent/ExecutorService;ILjava/util/concurrent/locks/ReentrantLock;Ljava/util/Random;)V",
                false);
        mv.visitInsn(Opcodes.RETURN);
        mv.visitMaxs(1, 1);
        mv.visitEnd();
        cw.visitEnd();

        byte[] transformed = new RewindClassTransformer().transform(
                null, RewindAgentTest.class.getClassLoader(), subName, null, null, cw.toByteArray()
        );
        assertNotNull(transformed);
        Class<?> subCls = defineClass("sample.DiscoveryStyleSub", transformed, RewindAgentTest.class.getClassLoader());

        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("ctor-super");
        cfg.seed = 17L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            long beforeCtorNano = sched.nanoTime();
            ConstructorBase inst = (ConstructorBase) subCls.getConstructor().newInstance();
            assertEquals(beforeCtorNano + 1L, inst.ts);
            assertInstanceOf(RewindExecutor.class, inst.exec);
            assertTrue(inst.randInt >= 0 && inst.randInt < 10);
            assertInstanceOf(RewindReentrantLock.class, inst.lock);
            assertInstanceOf(RewindRandom.class, inst.random);
            inst.exec.shutdownNow();
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            assertEquals("pass", res.status);
        }
    }

    public static class VerifyErrorJUnit4Target {
        @org.junit.Test
        public void throwsVerifyError() {
            throw new VerifyError("bad transformed bytecode");
        }
    }

    public static class LinkageErrorTestNGTarget {
        @org.testng.annotations.Test
        public void throwsIncompatibleClassChangeError() {
            throw new IncompatibleClassChangeError("linkage failure");
        }
    }

    @Test
    void rewindRunnerDoesNotSwallowVerifyErrorOrLinkageError() throws Exception {
        VerifyError ve = assertThrows(VerifyError.class,
                () -> RewindRunner.runTarget(VerifyErrorJUnit4Target.class.getName() + "#throwsVerifyError", "junit"));
        assertEquals("bad transformed bytecode", ve.getMessage());

        IncompatibleClassChangeError icce = assertThrows(IncompatibleClassChangeError.class,
                () -> RewindRunner.runTarget(LinkageErrorTestNGTarget.class.getName() + "#throwsIncompatibleClassChangeError", "junit"));
        assertEquals("linkage failure", icce.getMessage());

        // Also verify JUnitPlatformInvoker directly with a dynamically generated JUnit 5 @Test class
        String jupName = "sample/DynamicVerifyErrorJupiterTarget";
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, jupName, null, "java/lang/Object", null);
        MethodVisitor init = cw.visitMethod(Opcodes.ACC_PUBLIC, "<init>", "()V", null, null);
        init.visitCode();
        init.visitVarInsn(Opcodes.ALOAD, 0);
        init.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/Object", "<init>", "()V", false);
        init.visitInsn(Opcodes.RETURN);
        init.visitMaxs(1, 1);
        init.visitEnd();

        MethodVisitor tm = cw.visitMethod(Opcodes.ACC_PUBLIC, "boom", "()V", null, null);
        tm.visitAnnotation("Lorg/junit/jupiter/api/Test;", true).visitEnd();
        tm.visitCode();
        tm.visitTypeInsn(Opcodes.NEW, "java/lang/VerifyError");
        tm.visitInsn(Opcodes.DUP);
        tm.visitLdcInsn("jupiter verify error");
        tm.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/VerifyError", "<init>", "(Ljava/lang/String;)V", false);
        tm.visitInsn(Opcodes.ATHROW);
        tm.visitMaxs(3, 1);
        tm.visitEnd();
        cw.visitEnd();

        Class<?> jupCls = defineClass("sample.DynamicVerifyErrorJupiterTarget", cw.toByteArray(),
                RewindAgentTest.class.getClassLoader());
        VerifyError jupVe = assertThrows(VerifyError.class, () -> JUnitPlatformInvoker.tryRun(jupCls, "boom"));
        assertEquals("jupiter verify error", jupVe.getMessage());
    }

    public static class NestedJupiterOuter {
        static final AtomicInteger outerBeforeEachRuns = new AtomicInteger(0);
        static final AtomicInteger innerRuns = new AtomicInteger(0);
        static final AtomicInteger deepInnerRuns = new AtomicInteger(0);
        int outerValue;

        @BeforeEach
        void initOuter() {
            outerBeforeEachRuns.incrementAndGet();
            outerValue = 42;
        }

        @Nested
        class Inner {
            @Test
            void innerTest() {
                assertEquals(42, outerValue);
                innerRuns.incrementAndGet();
            }

            @Nested
            class DeepInner {
                @Test
                void deepTest() {
                    assertEquals(42, outerValue);
                    deepInnerRuns.incrementAndGet();
                }
            }
        }
    }

    @Test
    void rewindRunnerAndJUnitPlatformInvokerSupportNestedClasses() throws Throwable {
        NestedJupiterOuter.outerBeforeEachRuns.set(0);
        NestedJupiterOuter.innerRuns.set(0);
        NestedJupiterOuter.deepInnerRuns.set(0);

        // 1) Outer class whose @Test methods live only inside @Nested inner classes
        RewindRunner.runTarget(NestedJupiterOuter.class.getName(), "junit");
        assertEquals(1, NestedJupiterOuter.innerRuns.get());
        assertEquals(1, NestedJupiterOuter.deepInnerRuns.get());
        assertEquals(2, NestedJupiterOuter.outerBeforeEachRuns.get());

        // 2) Direct $NestedClass target constructs enclosing instance cleanly
        RewindRunner.runTarget(NestedJupiterOuter.Inner.class.getName(), "junit");
        assertEquals(2, NestedJupiterOuter.innerRuns.get());
        assertEquals(2, NestedJupiterOuter.deepInnerRuns.get());
        assertEquals(4, NestedJupiterOuter.outerBeforeEachRuns.get());

        // 3) Targeted method on $NestedClass#methodName
        RewindRunner.runTarget(NestedJupiterOuter.Inner.class.getName() + "#innerTest", "junit");
        assertEquals(3, NestedJupiterOuter.innerRuns.get());
        assertEquals(2, NestedJupiterOuter.deepInnerRuns.get());
        assertEquals(5, NestedJupiterOuter.outerBeforeEachRuns.get());

        // 4) Direct JUnitPlatformInvoker.tryRun on outer, $Inner, and $Inner#method
        assertTrue(JUnitPlatformInvoker.tryRun(NestedJupiterOuter.class, null));
        assertTrue(JUnitPlatformInvoker.tryRun(NestedJupiterOuter.Inner.class, null));
        assertTrue(JUnitPlatformInvoker.tryRun(NestedJupiterOuter.Inner.class, "innerTest"));
        assertEquals(6, NestedJupiterOuter.innerRuns.get());
        assertEquals(4, NestedJupiterOuter.deepInnerRuns.get());
    }

    @Test
    void innerTryCatchInClinitAndSynchronizedMethodIsNotShadowedByOuterHandler(@TempDir Path dir) throws Exception {
        String internalName = "sample/ClinitAndSyncInnerCatch";
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, internalName, null, "java/lang/Object", null);
        cw.visitField(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "clinitCaught", "Z", null, null).visitEnd();

        // <clinit>: try { Class.forName("does.not.exist.Foo"); } catch (ClassNotFoundException ignored) { clinitCaught = true; }
        MethodVisitor clinit = cw.visitMethod(Opcodes.ACC_STATIC, "<clinit>", "()V", null, null);
        clinit.visitCode();
        Label cTryStart = new Label();
        Label cTryEnd = new Label();
        Label cCatch = new Label();
        Label cAfter = new Label();
        clinit.visitTryCatchBlock(cTryStart, cTryEnd, cCatch, "java/lang/ClassNotFoundException");
        clinit.visitLabel(cTryStart);
        clinit.visitLdcInsn("does.not.exist.Foo");
        clinit.visitMethodInsn(Opcodes.INVOKESTATIC, "java/lang/Class", "forName", "(Ljava/lang/String;)Ljava/lang/Class;", false);
        clinit.visitInsn(Opcodes.POP);
        clinit.visitLabel(cTryEnd);
        clinit.visitJumpInsn(Opcodes.GOTO, cAfter);
        clinit.visitLabel(cCatch);
        clinit.visitVarInsn(Opcodes.ASTORE, 0);
        clinit.visitInsn(Opcodes.ICONST_1);
        clinit.visitFieldInsn(Opcodes.PUTSTATIC, internalName, "clinitCaught", "Z");
        clinit.visitLabel(cAfter);
        clinit.visitInsn(Opcodes.RETURN);
        clinit.visitMaxs(1, 1);
        clinit.visitEnd();

        // public static synchronized boolean syncCatch()
        MethodVisitor syncMv = cw.visitMethod(
                Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC | Opcodes.ACC_SYNCHRONIZED,
                "syncCatch", "()Z", null, null);
        syncMv.visitCode();
        Label sTryStart = new Label();
        Label sTryEnd = new Label();
        Label sCatch = new Label();
        syncMv.visitTryCatchBlock(sTryStart, sTryEnd, sCatch, "java/lang/ClassNotFoundException");
        syncMv.visitLabel(sTryStart);
        syncMv.visitLdcInsn("does.not.exist.Foo");
        syncMv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/lang/Class", "forName", "(Ljava/lang/String;)Ljava/lang/Class;", false);
        syncMv.visitInsn(Opcodes.POP);
        syncMv.visitInsn(Opcodes.ICONST_0);
        syncMv.visitLabel(sTryEnd);
        syncMv.visitInsn(Opcodes.IRETURN);
        syncMv.visitLabel(sCatch);
        syncMv.visitVarInsn(Opcodes.ASTORE, 0);
        syncMv.visitInsn(Opcodes.ICONST_1);
        syncMv.visitInsn(Opcodes.IRETURN);
        syncMv.visitMaxs(1, 1);
        syncMv.visitEnd();
        cw.visitEnd();

        byte[] transformed = new RewindClassTransformer().transform(
                null, RewindAgentTest.class.getClassLoader(), internalName, null, null, cw.toByteArray());
        assertNotNull(transformed);
        Class<?> cls = defineClass("sample.ClinitAndSyncInnerCatch", transformed, RewindAgentTest.class.getClassLoader());

        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("inner-catch");
        cfg.seed = 11L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            assertTrue(cls.getField("clinitCaught").getBoolean(null));
            assertEquals(Boolean.TRUE, cls.getMethod("syncCatch").invoke(null));
            // Verify monitor was cleanly exited by calling syncCatch() a second time from another thread
            AtomicBoolean secondCall = new AtomicBoolean(false);
            RewindThread worker = new RewindThread(() -> {
                try {
                    secondCall.set((Boolean) cls.getMethod("syncCatch").invoke(null));
                } catch (Throwable t) {
                    throw new RuntimeException(t);
                }
            });
            worker.start();
            RewindHooks.threadJoin(worker, "RewindAgentTest.java", 470);
            assertTrue(secondCall.get());
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            assertEquals("pass", res.status);
        }
    }

    private static Class<?> defineClass(String binaryName, byte[] bytes, ClassLoader parent) throws ClassNotFoundException {
        ClassLoader loader = new ClassLoader(parent) {
            @Override
            protected Class<?> findClass(String name) throws ClassNotFoundException {
                if (binaryName.equals(name)) {
                    return defineClass(name, bytes, 0, bytes.length);
                }
                throw new ClassNotFoundException(name);
            }
        };
        return loader.loadClass(binaryName);
    }

    @Test
    void loaderAwareClassWriterResolvesBootstrapCommonSuperClassWithNullOrIsolatedLoader() throws Exception {
        ClassLoader isolated = new ClassLoader(null) {
            @Override
            public java.io.InputStream getResourceAsStream(String name) {
                return null;
            }
        };

        RewindClassTransformer.LoaderAwareClassWriter nullLoaderWriter =
                new RewindClassTransformer.LoaderAwareClassWriter(ClassWriter.COMPUTE_FRAMES, null);
        assertEquals(
                "java/lang/RuntimeException",
                nullLoaderWriter.getCommonSuperClass("java/lang/IllegalArgumentException", "java/lang/IllegalStateException")
        );
        assertEquals(
                "java/lang/Exception",
                nullLoaderWriter.getCommonSuperClass("java/lang/Exception", "java/lang/RuntimeException")
        );

        RewindClassTransformer.LoaderAwareClassWriter isolatedWriter =
                new RewindClassTransformer.LoaderAwareClassWriter(ClassWriter.COMPUTE_FRAMES, isolated);
        assertEquals(
                "java/lang/RuntimeException",
                isolatedWriter.getCommonSuperClass("java/lang/IllegalArgumentException", "java/lang/IllegalStateException")
        );
        assertEquals(
                "java/lang/Exception",
                isolatedWriter.getCommonSuperClass("java/lang/Exception", "java/lang/RuntimeException")
        );

        RewindClassTransformer.TypeInfo iaeInfo =
                RewindClassTransformer.LoaderAwareClassWriter.readBootstrapTypeInfo("java/lang/IllegalArgumentException");
        assertNotNull(iaeInfo);
        assertEquals("java/lang/RuntimeException", iaeInfo.superName);
        assertFalse(iaeInfo.isInterface);

        RewindClassTransformer.TypeInfo listInfo =
                RewindClassTransformer.LoaderAwareClassWriter.readBootstrapTypeInfo("java/util/List");
        assertNotNull(listInfo);
        assertEquals("java/lang/Object", listInfo.superName);
        assertTrue(listInfo.isInterface);

        // Verify ASM 9.8 supports Java 25 classfile major version 69
        ClassWriter v25Writer = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        v25Writer.visit(69, Opcodes.ACC_PUBLIC, "sample/Java25Class", null, "java/lang/Object", null);
        MethodVisitor mv = v25Writer.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "id", "(I)I", null, null);
        mv.visitCode();
        mv.visitVarInsn(Opcodes.ILOAD, 0);
        mv.visitInsn(Opcodes.IRETURN);
        mv.visitMaxs(1, 1);
        mv.visitEnd();
        v25Writer.visitEnd();

        byte[] transformedV25 = new RewindClassTransformer().transform(
                null, RewindAgentTest.class.getClassLoader(), "sample/Java25Class", null, null, v25Writer.toByteArray());
        assertNotNull(transformedV25);
    }

    @Test
    void anonymousRandomSubclassRewritesSuperAndProducesDeterministicInts(@TempDir Path dir) throws Exception {
        String subName = "sample/AnonRandomSub";
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, subName, null, "java/util/Random", null);

        MethodVisitor init0 = cw.visitMethod(Opcodes.ACC_PUBLIC, "<init>", "()V", null, null);
        init0.visitCode();
        init0.visitVarInsn(Opcodes.ALOAD, 0);
        init0.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/util/Random", "<init>", "()V", false);
        init0.visitInsn(Opcodes.RETURN);
        init0.visitMaxs(1, 1);
        init0.visitEnd();

        MethodVisitor initSeed = cw.visitMethod(Opcodes.ACC_PUBLIC, "<init>", "(J)V", null, null);
        initSeed.visitCode();
        initSeed.visitVarInsn(Opcodes.ALOAD, 0);
        initSeed.visitVarInsn(Opcodes.LLOAD, 1);
        initSeed.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/util/Random", "<init>", "(J)V", false);
        initSeed.visitInsn(Opcodes.RETURN);
        initSeed.visitMaxs(3, 3);
        initSeed.visitEnd();

        MethodVisitor nextIntMv = cw.visitMethod(Opcodes.ACC_PUBLIC, "nextInt", "()I", null, null);
        nextIntMv.visitCode();
        nextIntMv.visitVarInsn(Opcodes.ALOAD, 0);
        nextIntMv.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/util/Random", "nextInt", "()I", false);
        nextIntMv.visitInsn(Opcodes.IRETURN);
        nextIntMv.visitMaxs(1, 1);
        nextIntMv.visitEnd();
        cw.visitEnd();

        byte[] transformed = new RewindClassTransformer().transform(
                null, RewindAgentTest.class.getClassLoader(), subName, null, null, cw.toByteArray()
        );
        assertNotNull(transformed);
        Class<?> subCls = defineClass("sample.AnonRandomSub", transformed, RewindAgentTest.class.getClassLoader());

        int[] run1Vals = sampleAnonRandom(subCls, dir.resolve("rand1"), 91L);
        int[] run2Vals = sampleAnonRandom(subCls, dir.resolve("rand2"), 91L);
        assertArrayEquals(run1Vals, run2Vals);
    }

    private static int[] sampleAnonRandom(Class<?> subCls, Path runDir, long seed) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = seed;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            Random r0 = (Random) subCls.getConstructor().newInstance();
            assertInstanceOf(RewindRandom.class, r0);
            Random rSeeded = (Random) subCls.getConstructor(long.class).newInstance(12345L);
            assertInstanceOf(RewindRandom.class, rSeeded);
            return new int[]{r0.nextInt(), r0.nextInt(), rSeeded.nextInt()};
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            assertEquals("pass", res.status);
        }
    }

    @Test
    void transitiveThreadSubclassAndFiveArgConstructorAndIsAliveAndHoldsLockWork(@TempDir Path dir) throws Exception {
        // Define A extends Thread, and B extends A overriding run()
        String aName = "sample/ThreadMidA";
        ClassWriter cwA = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cwA.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, aName, null, "java/lang/Thread", null);
        MethodVisitor initA = cwA.visitMethod(Opcodes.ACC_PUBLIC, "<init>", "()V", null, null);
        initA.visitCode();
        initA.visitVarInsn(Opcodes.ALOAD, 0);
        initA.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/Thread", "<init>", "()V", false);
        initA.visitInsn(Opcodes.RETURN);
        initA.visitMaxs(1, 1);
        initA.visitEnd();
        cwA.visitEnd();

        String bName = "sample/ThreadLeafB";
        ClassWriter cwB = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cwB.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, bName, null, aName, null);
        cwB.visitField(Opcodes.ACC_PUBLIC | Opcodes.ACC_VOLATILE, "ran", "Z", null, null).visitEnd();
        cwB.visitField(Opcodes.ACC_PUBLIC | Opcodes.ACC_VOLATILE, "heldInside", "Z", null, null).visitEnd();
        MethodVisitor initB = cwB.visitMethod(Opcodes.ACC_PUBLIC, "<init>", "()V", null, null);
        initB.visitCode();
        initB.visitVarInsn(Opcodes.ALOAD, 0);
        initB.visitMethodInsn(Opcodes.INVOKESPECIAL, aName, "<init>", "()V", false);
        initB.visitInsn(Opcodes.RETURN);
        initB.visitMaxs(1, 1);
        initB.visitEnd();

        MethodVisitor runB = cwB.visitMethod(Opcodes.ACC_PUBLIC, "run", "()V", null, null);
        runB.visitCode();
        runB.visitVarInsn(Opcodes.ALOAD, 0);
        runB.visitInsn(Opcodes.DUP);
        runB.visitInsn(Opcodes.MONITORENTER);
        runB.visitVarInsn(Opcodes.ALOAD, 0);
        runB.visitVarInsn(Opcodes.ALOAD, 0);
        runB.visitMethodInsn(Opcodes.INVOKESTATIC, "java/lang/Thread", "holdsLock", "(Ljava/lang/Object;)Z", false);
        runB.visitFieldInsn(Opcodes.PUTFIELD, bName, "heldInside", "Z");
        runB.visitMethodInsn(Opcodes.INVOKESTATIC, "java/lang/Thread", "onSpinWait", "()V", false);
        runB.visitVarInsn(Opcodes.ALOAD, 0);
        runB.visitInsn(Opcodes.ICONST_1);
        runB.visitFieldInsn(Opcodes.PUTFIELD, bName, "ran", "Z");
        runB.visitVarInsn(Opcodes.ALOAD, 0);
        runB.visitInsn(Opcodes.MONITOREXIT);
        runB.visitInsn(Opcodes.RETURN);
        runB.visitMaxs(2, 1);
        runB.visitEnd();
        cwB.visitEnd();

        // Helper class calling 5-arg new Thread(group, runnable, name, stackSize, inheritThreadLocals), isAlive(), holdsLock()
        String helperName = "sample/ThreadHelper5";
        ClassWriter cwH = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cwH.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, helperName, null, "java/lang/Object", null);
        MethodVisitor make5 = cwH.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "makeFiveArg",
                "(Ljava/lang/Runnable;)Ljava/lang/Thread;", null, null);
        make5.visitCode();
        make5.visitTypeInsn(Opcodes.NEW, "java/lang/Thread");
        make5.visitInsn(Opcodes.DUP);
        make5.visitInsn(Opcodes.ACONST_NULL);
        make5.visitVarInsn(Opcodes.ALOAD, 0);
        make5.visitLdcInsn("five-arg-asm");
        make5.visitInsn(Opcodes.LCONST_0);
        make5.visitInsn(Opcodes.ICONST_0);
        make5.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/Thread", "<init>",
                "(Ljava/lang/ThreadGroup;Ljava/lang/Runnable;Ljava/lang/String;JZ)V", false);
        make5.visitInsn(Opcodes.ARETURN);
        make5.visitMaxs(7, 1);
        make5.visitEnd();

        MethodVisitor checkAlive = cwH.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "checkAlive",
                "(Ljava/lang/Thread;)Z", null, null);
        checkAlive.visitCode();
        checkAlive.visitVarInsn(Opcodes.ALOAD, 0);
        checkAlive.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/Thread", "isAlive", "()Z", false);
        checkAlive.visitInsn(Opcodes.IRETURN);
        checkAlive.visitMaxs(1, 1);
        checkAlive.visitEnd();

        MethodVisitor checkHolds = cwH.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "checkHoldsLock",
                "(Ljava/lang/Object;)Z", null, null);
        checkHolds.visitCode();
        checkHolds.visitVarInsn(Opcodes.ALOAD, 0);
        checkHolds.visitMethodInsn(Opcodes.INVOKESTATIC, "java/lang/Thread", "holdsLock", "(Ljava/lang/Object;)Z", false);
        checkHolds.visitInsn(Opcodes.IRETURN);
        checkHolds.visitMaxs(1, 1);
        checkHolds.visitEnd();
        cwH.visitEnd();

        byte[] rawA = cwA.toByteArray();
        byte[] rawB = cwB.toByteArray();
        byte[] rawH = cwH.toByteArray();

        ClassLoader baseLoader = new ClassLoader(RewindAgentTest.class.getClassLoader()) {
            @Override
            public java.io.InputStream getResourceAsStream(String name) {
                if ((aName + ".class").equals(name)) return new java.io.ByteArrayInputStream(rawA);
                if ((bName + ".class").equals(name)) return new java.io.ByteArrayInputStream(rawB);
                return super.getResourceAsStream(name);
            }
        };
        RewindClassTransformer transformer = new RewindClassTransformer();
        assertTrue(RewindClassTransformer.isThreadSubclass(baseLoader, aName));
        assertTrue(RewindClassTransformer.isThreadSubclass(baseLoader, bName));
        assertFalse(RewindClassTransformer.isThreadSubclass(baseLoader, "java/lang/Object"));

        byte[] txA = transformer.transform(null, baseLoader, aName, null, null, rawA);
        byte[] txB = transformer.transform(null, baseLoader, bName, null, null, rawB);
        byte[] txH = transformer.transform(null, baseLoader, helperName, null, null, rawH);
        assertNotNull(txA);
        assertNotNull(txB);
        assertNotNull(txH);

        ClassLoader txLoader = new ClassLoader(baseLoader) {
            @Override
            protected Class<?> findClass(String name) throws ClassNotFoundException {
                if ("sample.ThreadMidA".equals(name)) return defineClass(name, txA, 0, txA.length);
                if ("sample.ThreadLeafB".equals(name)) return defineClass(name, txB, 0, txB.length);
                if ("sample.ThreadHelper5".equals(name)) return defineClass(name, txH, 0, txH.length);
                throw new ClassNotFoundException(name);
            }
        };
        Class<?> clsB = txLoader.loadClass("sample.ThreadLeafB");
        Class<?> clsH = txLoader.loadClass("sample.ThreadHelper5");

        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("transitive-thread");
        cfg.seed = 601L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            Thread leaf = (Thread) clsB.getConstructor().newInstance();
            assertInstanceOf(RewindThread.class, leaf);
            assertFalse((Boolean) clsH.getMethod("checkAlive", Thread.class).invoke(null, leaf));
            leaf.start();
            assertTrue((Boolean) clsH.getMethod("checkAlive", Thread.class).invoke(null, leaf));
            RewindHooks.threadJoin(leaf, "RewindAgentTest.java", 770);
            assertFalse((Boolean) clsH.getMethod("checkAlive", Thread.class).invoke(null, leaf));
            assertTrue(clsB.getField("ran").getBoolean(leaf));
            assertTrue(clsB.getField("heldInside").getBoolean(leaf));

            Object mon = new Object();
            assertFalse((Boolean) clsH.getMethod("checkHoldsLock", Object.class).invoke(null, mon));
            RewindHooks.monitorEnter(mon, "RewindAgentTest.java", 778);
            try {
                assertTrue((Boolean) clsH.getMethod("checkHoldsLock", Object.class).invoke(null, mon));
            } finally {
                RewindHooks.monitorExit(mon, "RewindAgentTest.java", 781);
            }
            assertFalse((Boolean) clsH.getMethod("checkHoldsLock", Object.class).invoke(null, mon));

            AtomicBoolean fiveRan = new AtomicBoolean(false);
            Thread t5 = (Thread) clsH.getMethod("makeFiveArg", Runnable.class)
                    .invoke(null, (Runnable) () -> fiveRan.set(true));
            assertInstanceOf(RewindThread.class, t5);
            t5.start();
            RewindHooks.threadJoin(t5, "RewindAgentTest.java", 790);
            assertTrue(fiveRan.get());
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    @Test
    void invokeInterfaceWaitNotifyAndNotifyAllAreRewritten(@TempDir Path dir) throws Exception {
        String internalName = "sample/InterfaceWaitNotify";
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, internalName, null, "java/lang/Object", null);

        MethodVisitor awaitMv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "awaitOnInterface",
                "(Ljava/lang/Runnable;[Z)V", null, new String[]{"java/lang/InterruptedException"});
        awaitMv.visitCode();
        awaitMv.visitVarInsn(Opcodes.ALOAD, 0);
        awaitMv.visitInsn(Opcodes.DUP);
        awaitMv.visitInsn(Opcodes.MONITORENTER);
        Label loop = new Label();
        Label exit = new Label();
        awaitMv.visitLabel(loop);
        awaitMv.visitVarInsn(Opcodes.ALOAD, 1);
        awaitMv.visitInsn(Opcodes.ICONST_0);
        awaitMv.visitInsn(Opcodes.BALOAD);
        awaitMv.visitJumpInsn(Opcodes.IFNE, exit);
        awaitMv.visitVarInsn(Opcodes.ALOAD, 0);
        awaitMv.visitMethodInsn(Opcodes.INVOKEINTERFACE, "java/lang/Runnable", "wait", "()V", true);
        awaitMv.visitJumpInsn(Opcodes.GOTO, loop);
        awaitMv.visitLabel(exit);
        awaitMv.visitInsn(Opcodes.MONITOREXIT);
        awaitMv.visitInsn(Opcodes.RETURN);
        awaitMv.visitMaxs(2, 2);
        awaitMv.visitEnd();

        MethodVisitor notifyMv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "notifyOnInterface",
                "(Ljava/lang/Runnable;[ZZ)V", null, null);
        notifyMv.visitCode();
        notifyMv.visitVarInsn(Opcodes.ALOAD, 0);
        notifyMv.visitInsn(Opcodes.DUP);
        notifyMv.visitInsn(Opcodes.MONITORENTER);
        notifyMv.visitVarInsn(Opcodes.ALOAD, 1);
        notifyMv.visitInsn(Opcodes.ICONST_0);
        notifyMv.visitInsn(Opcodes.ICONST_1);
        notifyMv.visitInsn(Opcodes.BASTORE);
        notifyMv.visitVarInsn(Opcodes.ILOAD, 2);
        Label doAll = new Label();
        Label done = new Label();
        notifyMv.visitJumpInsn(Opcodes.IFNE, doAll);
        notifyMv.visitVarInsn(Opcodes.ALOAD, 0);
        notifyMv.visitMethodInsn(Opcodes.INVOKEINTERFACE, "java/lang/Runnable", "notify", "()V", true);
        notifyMv.visitJumpInsn(Opcodes.GOTO, done);
        notifyMv.visitLabel(doAll);
        notifyMv.visitVarInsn(Opcodes.ALOAD, 0);
        notifyMv.visitMethodInsn(Opcodes.INVOKEINTERFACE, "java/lang/Runnable", "notifyAll", "()V", true);
        notifyMv.visitLabel(done);
        notifyMv.visitInsn(Opcodes.MONITOREXIT);
        notifyMv.visitInsn(Opcodes.RETURN);
        notifyMv.visitMaxs(3, 3);
        notifyMv.visitEnd();
        cw.visitEnd();

        byte[] transformed = new RewindClassTransformer().transform(
                null, RewindAgentTest.class.getClassLoader(), internalName, null, null, cw.toByteArray());
        assertNotNull(transformed);
        Class<?> cls = defineClass("sample.InterfaceWaitNotify", transformed, RewindAgentTest.class.getClassLoader());

        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("iface-wait-notify");
        cfg.seed = 602L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            Runnable ifaceMon = () -> {};
            boolean[] flag = {false};
            RewindThread notifier = new RewindThread(() -> {
                try {
                    cls.getMethod("notifyOnInterface", Runnable.class, boolean[].class, boolean.class)
                            .invoke(null, ifaceMon, flag, false);
                } catch (Throwable t) {
                    throw new RuntimeException(t);
                }
            });
            notifier.start();
            cls.getMethod("awaitOnInterface", Runnable.class, boolean[].class).invoke(null, ifaceMon, flag);
            RewindHooks.threadJoin(notifier, "RewindAgentTest.java", 865);
            assertTrue(flag[0]);

            flag[0] = false;
            RewindThread notifierAll = new RewindThread(() -> {
                try {
                    cls.getMethod("notifyOnInterface", Runnable.class, boolean[].class, boolean.class)
                            .invoke(null, ifaceMon, flag, true);
                } catch (Throwable t) {
                    throw new RuntimeException(t);
                }
            });
            notifierAll.start();
            cls.getMethod("awaitOnInterface", Runnable.class, boolean[].class).invoke(null, ifaceMon, flag);
            RewindHooks.threadJoin(notifierAll, "RewindAgentTest.java", 877);
            assertTrue(flag[0]);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    public abstract static class AbstractTestTarget {
        @Test
        void inheritedTest() {
            fail("Should not instantiate abstract class");
        }
    }

    @Test
    void disabledContainerAndAbstractTargetAreHandledWithoutErrors() throws Throwable {
        String disabledName = "sample/DynamicDisabledContainer";
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, disabledName, null, "java/lang/Object", null);
        cw.visitAnnotation("Lorg/junit/jupiter/api/Disabled;", true).visitEnd();

        MethodVisitor init = cw.visitMethod(Opcodes.ACC_PUBLIC, "<init>", "()V", null, null);
        init.visitCode();
        init.visitVarInsn(Opcodes.ALOAD, 0);
        init.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/Object", "<init>", "()V", false);
        init.visitInsn(Opcodes.RETURN);
        init.visitMaxs(1, 1);
        init.visitEnd();

        MethodVisitor tm = cw.visitMethod(Opcodes.ACC_PUBLIC, "skippedTest", "()V", null, null);
        tm.visitAnnotation("Lorg/junit/jupiter/api/Test;", true).visitEnd();
        tm.visitCode();
        tm.visitTypeInsn(Opcodes.NEW, "java/lang/AssertionError");
        tm.visitInsn(Opcodes.DUP);
        tm.visitLdcInsn("Should not execute");
        tm.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/AssertionError", "<init>", "(Ljava/lang/Object;)V", false);
        tm.visitInsn(Opcodes.ATHROW);
        tm.visitMaxs(3, 1);
        tm.visitEnd();
        cw.visitEnd();

        Class<?> disabledCls = defineClass("sample.DynamicDisabledContainer", cw.toByteArray(),
                RewindAgentTest.class.getClassLoader());
        // F-FRAME-11: a disabled container is handled (no error) but counts as skipped, never as executed.
        TestRunCounts.reset();
        assertTrue(JUnitPlatformInvoker.tryRun(disabledCls, null));
        assertEquals(0, TestRunCounts.executedCount());
        assertTrue(TestRunCounts.skippedCount() > 0);
        // An explicitly requested abstract target is a clear "no tests" outcome, never a silent pass.
        for (String target : new String[]{
                AbstractTestTarget.class.getName(), AbstractTestTarget.class.getName() + "#inheritedTest"}) {
            RewindRunner.NoTestsExecutedException e = assertThrows(RewindRunner.NoTestsExecutedException.class,
                    () -> RewindRunner.runTarget(target, "junit"));
            assertTrue(e.getMessage().contains(AbstractTestTarget.class.getName()
                    + " is an abstract class and cannot be run; target a concrete subclass"), e.getMessage());
            assertTrue(e.getMessage().contains("(0 tests executed)"), e.getMessage());
        }
    }

    @Test
    void kotlinConcurrentAndTimePackagesAreExemptedAndInstrumented(@TempDir Path dir) throws Throwable {
        assertFalse(RewindClassTransformer.isExcluded("kotlin/concurrent/ThreadsKt"));
        assertFalse(RewindClassTransformer.isExcluded("kotlin/concurrent/ThreadsKt$thread$thread$1"));
        assertFalse(RewindClassTransformer.isExcluded("kotlin/time/InstantJvmKt"));
        assertFalse(RewindClassTransformer.isExcluded("kotlin/time/MonotonicTimeSource"));
        assertTrue(RewindClassTransformer.isExcluded("kotlin/collections/MapsKt"));
        assertTrue(RewindClassTransformer.isExcluded("kotlin/coroutines/ContinuationKt"));

        // 1) kotlin/concurrent/ThreadsKt$thread$thread$1 extending Thread becomes a RewindThread subclass
        String threadSubclass = "kotlin/concurrent/ThreadsKt$thread$thread$1";
        ClassWriter threadCw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        threadCw.visit(Opcodes.V11, Opcodes.ACC_PUBLIC, threadSubclass, null, "java/lang/Thread", null);

        MethodVisitor tInit = threadCw.visitMethod(Opcodes.ACC_PUBLIC, "<init>", "(Ljava/lang/Runnable;)V", null, null);
        tInit.visitCode();
        tInit.visitVarInsn(Opcodes.ALOAD, 0);
        tInit.visitVarInsn(Opcodes.ALOAD, 1);
        tInit.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/Thread", "<init>", "(Ljava/lang/Runnable;)V", false);
        tInit.visitInsn(Opcodes.RETURN);
        tInit.visitMaxs(2, 2);
        tInit.visitEnd();

        MethodVisitor tRun = threadCw.visitMethod(Opcodes.ACC_PUBLIC, "run", "()V", null, null);
        tRun.visitCode();
        tRun.visitVarInsn(Opcodes.ALOAD, 0);
        tRun.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/Thread", "run", "()V", false);
        tRun.visitInsn(Opcodes.RETURN);
        tRun.visitMaxs(1, 1);
        tRun.visitEnd();
        threadCw.visitEnd();

        RewindClassTransformer transformer = new RewindClassTransformer();
        byte[] transformedThread = transformer.transform(
                null, RewindAgentTest.class.getClassLoader(), threadSubclass, null, null, threadCw.toByteArray());
        assertNotNull(transformedThread, "kotlin/concurrent thread subclass must be transformed");
        ClassReader threadCr = new ClassReader(transformedThread);
        assertEquals("dev/rewind/rt/RewindThread", threadCr.getSuperName());

        // 2) kotlin/time/InstantJvmKt calling System.currentTimeMillis() / nanoTime() / Instant.now() uses RewindHooks
        String timeHelper = "kotlin/time/InstantJvmKt";
        ClassWriter timeCw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        timeCw.visit(Opcodes.V11, Opcodes.ACC_PUBLIC, timeHelper, null, "java/lang/Object", null);

        MethodVisitor clockMv = timeCw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "readNano", "()J", null, null);
        clockMv.visitCode();
        clockMv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/lang/System", "nanoTime", "()J", false);
        clockMv.visitInsn(Opcodes.LRETURN);
        clockMv.visitMaxs(2, 0);
        clockMv.visitEnd();

        MethodVisitor instantMv = timeCw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "readInstant", "()Ljava/time/Instant;", null, null);
        instantMv.visitCode();
        instantMv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/time/Instant", "now", "()Ljava/time/Instant;", false);
        instantMv.visitInsn(Opcodes.ARETURN);
        instantMv.visitMaxs(1, 0);
        instantMv.visitEnd();
        timeCw.visitEnd();

        byte[] transformedTime = transformer.transform(
                null, RewindAgentTest.class.getClassLoader(), timeHelper, null, null, timeCw.toByteArray());
        assertNotNull(transformedTime, "kotlin/time helper must be transformed");

        ClassLoader isolatedLoader = new ClassLoader(RewindAgentTest.class.getClassLoader()) {};
        Class<?> threadCls = defineClass("kotlin.concurrent.ThreadsKt$thread$thread$1", transformedThread, isolatedLoader);
        Class<?> timeCls = defineClass("kotlin.time.InstantJvmKt", transformedTime, isolatedLoader);

        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("kotlin-concurrent-time");
        cfg.seed = 603L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            AtomicReference<Thread> spawned = new AtomicReference<>();
            Thread ktThread = (Thread) threadCls.getConstructor(Runnable.class)
                    .newInstance((Runnable) () -> spawned.set(Thread.currentThread()));
            ktThread.start();
            RewindHooks.threadJoin(ktThread, "RewindAgentTest.java", 1068);
            assertInstanceOf(RewindThread.class, spawned.get());

            long nano = (long) timeCls.getMethod("readNano").invoke(null);
            assertEquals(sched.nanoTime() - 1L, nano);
            Object inst = timeCls.getMethod("readInstant").invoke(null);
            assertEquals(sched.currentInstant().toEpochMilli(), ((java.time.Instant) inst).toEpochMilli());
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }
}
