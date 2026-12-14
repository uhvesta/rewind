package dev.rewind.agent;

import dev.rewind.junit.RewindExtension;
import dev.rewind.junit4.RewindJUnit4Rule;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindScheduler.SessionConfig;
import dev.rewind.rt.RewindScheduler.Strategy;
import dev.rewind.testng.RewindTestNGListener;
import org.junit.AssumptionViolatedException;
import org.junit.Rule;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.extension.ExtensionContext;
import org.junit.jupiter.api.extension.InvocationInterceptor;
import org.junit.jupiter.api.extension.ReflectiveInvocationContext;
import org.junit.jupiter.api.io.TempDir;
import org.junit.runner.JUnitCore;
import org.junit.runner.Result;
import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassVisitor;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.Handle;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;
import org.objectweb.asm.Type;
import org.opentest4j.TestAbortedException;
import org.testng.TestListenerAdapter;
import org.testng.TestNG;

import java.lang.reflect.Method;
import java.nio.file.Files;
import java.nio.file.Path;
import java.security.SecureRandom;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.Objects;
import java.util.Optional;
import java.util.Set;
import java.util.UUID;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.function.Function;
import java.util.function.Supplier;

import static org.junit.jupiter.api.Assertions.*;

class TrackBAtomicsAgentTest {

    static class CustomThreadLocal extends ThreadLocal<String> {}

    static class CustomSecureRandom extends SecureRandom {}

    private static Class<?> defineTransformed(String binaryName, byte[] bytes) {
        ClassLoader cl = new ClassLoader(TrackBAtomicsAgentTest.class.getClassLoader()) {
            @Override
            protected Class<?> findClass(String name) throws ClassNotFoundException {
                if (binaryName.equals(name)) {
                    return defineClass(name, bytes, 0, bytes.length);
                }
                return super.findClass(name);
            }
        };
        try {
            return cl.loadClass(binaryName);
        } catch (ClassNotFoundException e) {
            throw new AssertionError(e);
        }
    }

    private static Map<String, String> saveProps(String... keys) {
        Map<String, String> prev = new HashMap<>();
        for (String k : keys) {
            prev.put(k, System.getProperty(k));
        }
        return prev;
    }

    private static void restoreProps(Map<String, String> prev) {
        for (Map.Entry<String, String> e : prev.entrySet()) {
            if (e.getValue() == null) {
                System.clearProperty(e.getKey());
            } else {
                System.setProperty(e.getKey(), e.getValue());
            }
        }
    }

    @Test
    void fieldMetaCacheDetectsThreadLocalAndSecureRandomAndJunit4IsExcluded() {
        FieldMetaCache cache = new FieldMetaCache();
        ClassLoader cl = TrackBAtomicsAgentTest.class.getClassLoader();

        assertTrue(cache.isThreadLocalClass(cl, "java/lang/ThreadLocal"));
        assertTrue(cache.isThreadLocalClass(cl, "java/lang/InheritableThreadLocal"));
        assertTrue(cache.isThreadLocalClass(cl, CustomThreadLocal.class.getName().replace('.', '/')));
        assertFalse(cache.isThreadLocalClass(cl, "java/lang/Object"));

        assertTrue(cache.isSecureRandomClass(cl, "java/security/SecureRandom"));
        assertTrue(cache.isSecureRandomClass(cl, CustomSecureRandom.class.getName().replace('.', '/')));
        assertFalse(cache.isSecureRandomClass(cl, "java/util/Random"));

        assertTrue(RewindClassTransformer.isExcluded("dev/rewind/junit4/RewindJUnit4Rule"));
        assertTrue(RewindClassTransformer.isExcluded("dev/rewind/junit4/RewindJUnit4Rule$1"));
    }

    @Test
    void fieldAccessEmitsSevenArgHookForStaticGetAndPutIncludingCategoryTwoTypes() throws Exception {
        String intName = "sample/FieldHookSample";
        String binName = "sample.FieldHookSample";
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES | ClassWriter.COMPUTE_MAXS);
        cw.visit(Opcodes.V11, Opcodes.ACC_PUBLIC, intName, null, "java/lang/Object", null);
        cw.visitSource("FieldHookSample.java", null);
        cw.visitField(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "sVal", "I", null, null).visitEnd();
        cw.visitField(Opcodes.ACC_PUBLIC | Opcodes.ACC_VOLATILE, "vLong", "J", null, null).visitEnd();
        cw.visitField(Opcodes.ACC_PUBLIC, "iInt", "I", null, null).visitEnd();

        MethodVisitor init = cw.visitMethod(Opcodes.ACC_PUBLIC, "<init>", "()V", null, null);
        init.visitCode();
        init.visitVarInsn(Opcodes.ALOAD, 0);
        init.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/Object", "<init>", "()V", false);
        init.visitInsn(Opcodes.RETURN);
        init.visitMaxs(0, 0);
        init.visitEnd();

        MethodVisitor mv = cw.visitMethod(Opcodes.ACC_PUBLIC, "exercise", "(JI)J", null, null);
        mv.visitCode();
        mv.visitVarInsn(Opcodes.ALOAD, 0);
        mv.visitVarInsn(Opcodes.LLOAD, 1);
        mv.visitFieldInsn(Opcodes.PUTFIELD, intName, "vLong", "J");

        mv.visitVarInsn(Opcodes.ALOAD, 0);
        mv.visitVarInsn(Opcodes.ILOAD, 3);
        mv.visitFieldInsn(Opcodes.PUTFIELD, intName, "iInt", "I");

        mv.visitVarInsn(Opcodes.ILOAD, 3);
        mv.visitFieldInsn(Opcodes.PUTSTATIC, intName, "sVal", "I");

        mv.visitVarInsn(Opcodes.ALOAD, 0);
        mv.visitFieldInsn(Opcodes.GETFIELD, intName, "vLong", "J");
        mv.visitVarInsn(Opcodes.ALOAD, 0);
        mv.visitFieldInsn(Opcodes.GETFIELD, intName, "iInt", "I");
        mv.visitInsn(Opcodes.I2L);
        mv.visitInsn(Opcodes.LADD);
        mv.visitFieldInsn(Opcodes.GETSTATIC, intName, "sVal", "I");
        mv.visitInsn(Opcodes.I2L);
        mv.visitInsn(Opcodes.LADD);
        mv.visitInsn(Opcodes.LRETURN);
        mv.visitMaxs(0, 0);
        mv.visitEnd();
        cw.visitEnd();

        byte[] transformed = new RewindClassTransformer().transform(
                null, TrackBAtomicsAgentTest.class.getClassLoader(), intName, null, null, cw.toByteArray());
        assertNotNull(transformed);

        List<String> descs = new ArrayList<>();
        new ClassReader(transformed).accept(new ClassVisitor(Opcodes.ASM9) {
            @Override
            public MethodVisitor visitMethod(int access, String name, String desc, String sig, String[] ex) {
                if (!"exercise".equals(name)) return null;
                return new MethodVisitor(Opcodes.ASM9) {
                    @Override
                    public void visitMethodInsn(int opcode, String owner, String mName, String mDesc, boolean itf) {
                        if ("dev/rewind/rt/RewindHooks".equals(owner) && "onFieldAccess".equals(mName)) {
                            descs.add(mDesc);
                        }
                    }
                };
            }
        }, 0);

        assertEquals(6, descs.size());
        for (String d : descs) {
            assertEquals("(Ljava/lang/Object;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;ZZZLjava/lang/String;I)V", d);
        }

        Class<?> cls = defineTransformed(binName, transformed);
        Object inst = cls.getDeclaredConstructor().newInstance();
        long sum = (Long) cls.getMethod("exercise", long.class, int.class).invoke(inst, 100_000_000_007L, 5);
        assertEquals(100_000_000_017L, sum);
    }

    @Test
    void methodInvokeUuidSecureRandomHashAndThreadLocalAreRewrittenAndExecute(@TempDir Path dir) throws Exception {
        String intName = "sample/TrackBMethodRewritesSample";
        String binName = "sample.TrackBMethodRewritesSample";
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES | ClassWriter.COMPUTE_MAXS);
        cw.visit(Opcodes.V11, Opcodes.ACC_PUBLIC, intName, null, "java/lang/Object", null);
        cw.visitSource("TrackBMethodRewritesSample.java", null);

        MethodVisitor init = cw.visitMethod(Opcodes.ACC_PUBLIC, "<init>", "()V", null, null);
        init.visitCode();
        init.visitVarInsn(Opcodes.ALOAD, 0);
        init.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/Object", "<init>", "()V", false);
        init.visitInsn(Opcodes.RETURN);
        init.visitMaxs(0, 0);
        init.visitEnd();

        // reflectiveExecutors(): Method.invoke on Executors.newSingleThreadExecutor()
        MethodVisitor mRefl = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "reflectiveExec",
                "()Ljava/util/concurrent/ExecutorService;", null, new String[]{"java/lang/Exception"});
        mRefl.visitCode();
        mRefl.visitLdcInsn(Type.getObjectType("java/util/concurrent/Executors"));
        mRefl.visitLdcInsn("newSingleThreadExecutor");
        mRefl.visitInsn(Opcodes.ICONST_0);
        mRefl.visitTypeInsn(Opcodes.ANEWARRAY, "java/lang/Class");
        mRefl.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/Class", "getMethod",
                "(Ljava/lang/String;[Ljava/lang/Class;)Ljava/lang/reflect/Method;", false);
        mRefl.visitInsn(Opcodes.ACONST_NULL);
        mRefl.visitInsn(Opcodes.ICONST_0);
        mRefl.visitTypeInsn(Opcodes.ANEWARRAY, "java/lang/Object");
        mRefl.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/reflect/Method", "invoke",
                "(Ljava/lang/Object;[Ljava/lang/Object;)Ljava/lang/Object;", false);
        mRefl.visitTypeInsn(Opcodes.CHECKCAST, "java/util/concurrent/ExecutorService");
        mRefl.visitInsn(Opcodes.ARETURN);
        mRefl.visitMaxs(0, 0);
        mRefl.visitEnd();

        // uuidAndSecureRandom(SecureRandom): exercises UUID.randomUUID and all 4 SecureRandom hooks
        MethodVisitor mEnt = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "entropySample",
                "(Ljava/security/SecureRandom;)Ljava/lang/String;", null, null);
        mEnt.visitCode();
        mEnt.visitMethodInsn(Opcodes.INVOKESTATIC, "java/util/UUID", "randomUUID", "()Ljava/util/UUID;", false);
        mEnt.visitVarInsn(Opcodes.ASTORE, 1);
        mEnt.visitIntInsn(Opcodes.BIPUSH, 4);
        mEnt.visitIntInsn(Opcodes.NEWARRAY, Opcodes.T_BYTE);
        mEnt.visitVarInsn(Opcodes.ASTORE, 2);
        mEnt.visitVarInsn(Opcodes.ALOAD, 0);
        mEnt.visitVarInsn(Opcodes.ALOAD, 2);
        mEnt.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/security/SecureRandom", "nextBytes", "([B)V", false);
        mEnt.visitVarInsn(Opcodes.ALOAD, 0);
        mEnt.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/security/SecureRandom", "nextInt", "()I", false);
        mEnt.visitVarInsn(Opcodes.ISTORE, 3);
        mEnt.visitVarInsn(Opcodes.ALOAD, 0);
        mEnt.visitIntInsn(Opcodes.BIPUSH, 100);
        mEnt.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/security/SecureRandom", "nextInt", "(I)I", false);
        mEnt.visitVarInsn(Opcodes.ISTORE, 4);
        mEnt.visitVarInsn(Opcodes.ALOAD, 0);
        mEnt.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/security/SecureRandom", "nextLong", "()J", false);
        mEnt.visitVarInsn(Opcodes.LSTORE, 5);
        mEnt.visitVarInsn(Opcodes.ALOAD, 1);
        mEnt.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/util/UUID", "toString", "()Ljava/lang/String;", false);
        mEnt.visitInsn(Opcodes.ARETURN);
        mEnt.visitMaxs(0, 0);
        mEnt.visitEnd();

        // hashSample(Object): Objects.hashCode, Objects.hash, Arrays.hashCode
        MethodVisitor mHash = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "hashSample",
                "(Ljava/lang/Object;)I", null, null);
        mHash.visitCode();
        mHash.visitVarInsn(Opcodes.ALOAD, 0);
        mHash.visitMethodInsn(Opcodes.INVOKESTATIC, "java/util/Objects", "hashCode", "(Ljava/lang/Object;)I", false);
        mHash.visitInsn(Opcodes.ICONST_1);
        mHash.visitTypeInsn(Opcodes.ANEWARRAY, "java/lang/Object");
        mHash.visitInsn(Opcodes.DUP);
        mHash.visitInsn(Opcodes.ICONST_0);
        mHash.visitVarInsn(Opcodes.ALOAD, 0);
        mHash.visitInsn(Opcodes.AASTORE);
        mHash.visitMethodInsn(Opcodes.INVOKESTATIC, "java/util/Objects", "hash", "([Ljava/lang/Object;)I", false);
        mHash.visitInsn(Opcodes.IADD);
        mHash.visitInsn(Opcodes.ICONST_1);
        mHash.visitTypeInsn(Opcodes.ANEWARRAY, "java/lang/Object");
        mHash.visitInsn(Opcodes.DUP);
        mHash.visitInsn(Opcodes.ICONST_0);
        mHash.visitVarInsn(Opcodes.ALOAD, 0);
        mHash.visitInsn(Opcodes.AASTORE);
        mHash.visitMethodInsn(Opcodes.INVOKESTATIC, "java/util/Arrays", "hashCode", "([Ljava/lang/Object;)I", false);
        mHash.visitInsn(Opcodes.IADD);
        mHash.visitInsn(Opcodes.IRETURN);
        mHash.visitMaxs(0, 0);
        mHash.visitEnd();

        // threadLocalSample(ThreadLocal): set and remove
        MethodVisitor mTl = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "threadLocalSample",
                "(Ljava/lang/ThreadLocal;)V", null, null);
        mTl.visitCode();
        mTl.visitVarInsn(Opcodes.ALOAD, 0);
        mTl.visitLdcInsn("val");
        mTl.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/ThreadLocal", "set", "(Ljava/lang/Object;)V", false);
        mTl.visitVarInsn(Opcodes.ALOAD, 0);
        mTl.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/ThreadLocal", "remove", "()V", false);
        mTl.visitInsn(Opcodes.RETURN);
        mTl.visitMaxs(0, 0);
        mTl.visitEnd();

        // lambdaHandleSample(): INDY references to UUID::randomUUID, Objects::hashCode, Arrays::hashCode, SecureRandom::nextInt
        MethodVisitor mLam = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "lambdaUuidSupplier",
                "()Ljava/util/function/Supplier;", null, null);
        mLam.visitCode();
        Handle bsm = new Handle(Opcodes.H_INVOKESTATIC, "java/lang/invoke/LambdaMetafactory", "metafactory",
                "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/invoke/MethodType;"
                        + "Ljava/lang/invoke/MethodType;Ljava/lang/invoke/MethodHandle;Ljava/lang/invoke/MethodType;)"
                        + "Ljava/lang/invoke/CallSite;",
                false);
        mLam.visitInvokeDynamicInsn("get", "()Ljava/util/function/Supplier;", bsm,
                Type.getMethodType("()Ljava/lang/Object;"),
                new Handle(Opcodes.H_INVOKESTATIC, "java/util/UUID", "randomUUID", "()Ljava/util/UUID;", false),
                Type.getMethodType("()Ljava/util/UUID;"));
        mLam.visitInsn(Opcodes.ARETURN);
        mLam.visitMaxs(0, 0);
        mLam.visitEnd();

        MethodVisitor mLamSr = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "lambdaSrInt",
                "()Ljava/util/function/Function;", null, null);
        mLamSr.visitCode();
        mLamSr.visitInvokeDynamicInsn("apply", "()Ljava/util/function/Function;", bsm,
                Type.getMethodType("(Ljava/lang/Object;)Ljava/lang/Object;"),
                new Handle(Opcodes.H_INVOKEVIRTUAL, "java/security/SecureRandom", "nextInt", "()I", false),
                Type.getMethodType("(Ljava/security/SecureRandom;)Ljava/lang/Integer;"));
        mLamSr.visitInsn(Opcodes.ARETURN);
        mLamSr.visitMaxs(0, 0);
        mLamSr.visitEnd();

        cw.visitEnd();

        byte[] transformed = new RewindClassTransformer().transform(
                null, TrackBAtomicsAgentTest.class.getClassLoader(), intName, null, null, cw.toByteArray());
        assertNotNull(transformed);

        List<String> hookCalls = new ArrayList<>();
        List<String> indyHooks = new ArrayList<>();
        new ClassReader(transformed).accept(new ClassVisitor(Opcodes.ASM9) {
            @Override
            public MethodVisitor visitMethod(int access, String name, String desc, String sig, String[] ex) {
                return new MethodVisitor(Opcodes.ASM9) {
                    @Override
                    public void visitMethodInsn(int opcode, String owner, String mName, String mDesc, boolean itf) {
                        if ("dev/rewind/rt/RewindHooks".equals(owner)
                                || "dev/rewind/rt/RewindRandomHooks".equals(owner)) {
                            hookCalls.add(mName);
                        }
                    }

                    @Override
                    public void visitInvokeDynamicInsn(String iName, String iDesc, Handle b, Object... args) {
                        for (Object a : args) {
                            if (a instanceof Handle) {
                                Handle h = (Handle) a;
                                if ("dev/rewind/rt/RewindHooks".equals(h.getOwner())
                                        || "dev/rewind/rt/RewindRandomHooks".equals(h.getOwner())) {
                                    indyHooks.add(h.getName());
                                }
                            }
                        }
                    }
                };
            }
        }, 0);

        assertTrue(hookCalls.containsAll(List.of(
                "methodInvoke", "randomUUID",
                "secureRandomNextBytes", "secureRandomNextInt", "secureRandomNextLong",
                "objectHashCode", "objectsHash", "arraysHashCode",
                "threadLocalSet", "threadLocalRemove"
        )));
        assertTrue(indyHooks.containsAll(List.of("randomUUID", "secureRandomNextInt")));

        Class<?> cls = defineTransformed(binName, transformed);
        SessionConfig cfg = new SessionConfig();
        cfg.runDir = dir.resolve("method-rewrites");
        cfg.seed = 99L;
        cfg.seedEntropy = true;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        try {
            ExecutorService exec = (ExecutorService) cls.getMethod("reflectiveExec").invoke(null);
            assertTrue(exec.getClass().getName().startsWith("dev.rewind.rt."));
            exec.shutdown();

            String u1 = (String) cls.getMethod("entropySample", SecureRandom.class)
                    .invoke(null, new SecureRandom());
            assertNotNull(UUID.fromString(u1));

            @SuppressWarnings("unchecked")
            Supplier<UUID> uuidSup = (Supplier<UUID>) cls.getMethod("lambdaUuidSupplier").invoke(null);
            assertNotNull(uuidSup.get());

            @SuppressWarnings("unchecked")
            Function<SecureRandom, Integer> srFn = (Function<SecureRandom, Integer>) cls.getMethod("lambdaSrInt").invoke(null);
            assertNotNull(srFn.apply(new SecureRandom()));

            int h = (Integer) cls.getMethod("hashSample", Object.class).invoke(null, new Object());
            assertNotEquals(0, h);

            cls.getMethod("threadLocalSample", ThreadLocal.class).invoke(null, new CustomThreadLocal());
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(null);
            assertEquals("pass", res.status);
        }
    }

    @Test
    void runnerBuildConfigParsesTrackBOptions() {
        Map<String, Object> m = new HashMap<>();
        m.put("strategy", "conflict");
        m.put("detectLockCycles", Boolean.TRUE);
        m.put("detectRaces", Boolean.TRUE);
        m.put("checkResourceLeaks", Boolean.TRUE);
        m.put("seedEntropy", Boolean.TRUE);
        m.put("pctHorizon", 250L);
        m.put("conflictSites", List.of("Foo.java:10", "Bar.java:22"));

        SessionConfig cfg = RewindRunner.buildConfig(m);
        assertEquals(Strategy.CONFLICT, cfg.strategy);
        assertTrue(cfg.detectLockCycles);
        assertTrue(cfg.detectRaces);
        assertTrue(cfg.checkResourceLeaks);
        assertTrue(cfg.seedEntropy);
        assertEquals(250L, cfg.pctHorizon);
        assertEquals(Set.of("Foo.java:10", "Bar.java:22"), cfg.conflictSites);
    }

    static final class DummyJUnit5Target {
        static final List<Long> SEEDS_SEEN = new ArrayList<>();
        static boolean failOnSecondSeed;
        static boolean throwAborted;

        void runTest() {
            RewindScheduler sched = RewindScheduler.current();
            assertNotNull(sched);
            long seed = sched.getConfig().seed;
            SEEDS_SEEN.add(seed);
            if (throwAborted) {
                throw new TestAbortedException("skip");
            }
            if (failOnSecondSeed && SEEDS_SEEN.size() == 2) {
                throw new AssertionError("boom-on-seed-" + seed);
            }
        }
    }

    @Test
    void rewindExtensionSupportsMultiSeedFailureStoppingAndAbortedException(@TempDir Path dir) throws Throwable {
        Map<String, String> prev = saveProps(
                "rewind.active", "rewind.storeDir", "rewind.seed", "rewind.seeds",
                "rewind.detectRaces", "rewind.seedEntropy", "rewind.pctHorizon", "rewind.conflictSites");
        try {
            System.setProperty("rewind.active", "true");
            System.setProperty("rewind.storeDir", dir.toString());
            System.setProperty("rewind.seed", "10");
            System.setProperty("rewind.seeds", "3");
            System.setProperty("rewind.detectRaces", "true");
            System.setProperty("rewind.seedEntropy", "true");
            System.setProperty("rewind.pctHorizon", "50");
            System.setProperty("rewind.conflictSites", "A.java:1, B.java:2");

            DummyJUnit5Target target = new DummyJUnit5Target();
            Method testMethod = DummyJUnit5Target.class.getDeclaredMethod("runTest");

            // 1) All 3 seeds pass
            DummyJUnit5Target.SEEDS_SEEN.clear();
            DummyJUnit5Target.failOnSecondSeed = false;
            DummyJUnit5Target.throwAborted = false;
            runJUnit5InterceptorCycle(target, testMethod);
            assertEquals(List.of(10L, 11L, 12L), DummyJUnit5Target.SEEDS_SEEN);
            assertTrue(Files.isDirectory(dir.resolve(DummyJUnit5Target.class.getName() + "_runTest_seed12")));

            // 2) Stops on first failure (seed 11)
            DummyJUnit5Target.SEEDS_SEEN.clear();
            DummyJUnit5Target.failOnSecondSeed = true;
            AssertionError err = assertThrows(AssertionError.class, () -> runJUnit5InterceptorCycle(target, testMethod));
            assertEquals("boom-on-seed-11", err.getMessage());
            assertEquals(List.of(10L, 11L), DummyJUnit5Target.SEEDS_SEEN);

            // 3) TestAbortedException propagates cleanly without failing session
            DummyJUnit5Target.SEEDS_SEEN.clear();
            DummyJUnit5Target.failOnSecondSeed = false;
            DummyJUnit5Target.throwAborted = true;
            assertThrows(TestAbortedException.class, () -> runJUnit5InterceptorCycle(target, testMethod));
            assertEquals(List.of(10L), DummyJUnit5Target.SEEDS_SEEN);
            assertNull(RewindScheduler.current());
        } finally {
            restoreProps(prev);
        }
    }

    private static void runJUnit5InterceptorCycle(DummyJUnit5Target target, Method testMethod) throws Throwable {
        RewindExtension ext = new RewindExtension();
        Map<Object, Object> map = new HashMap<>();
        ExtensionContext.Store store = (ExtensionContext.Store) java.lang.reflect.Proxy.newProxyInstance(
                TrackBAtomicsAgentTest.class.getClassLoader(),
                new Class<?>[]{ExtensionContext.Store.class},
                (proxy, m, args) -> {
                    switch (m.getName()) {
                        case "get":
                            return map.get(args[0]);
                        case "put":
                            return map.put(args[0], args[1]);
                        case "remove":
                            return map.remove(args[0]);
                        default:
                            return null;
                    }
                });
        ExtensionContext ctx = (ExtensionContext) java.lang.reflect.Proxy.newProxyInstance(
                TrackBAtomicsAgentTest.class.getClassLoader(),
                new Class<?>[]{ExtensionContext.class},
                (proxy, m, args) -> {
                    switch (m.getName()) {
                        case "getRequiredTestClass":
                            return DummyJUnit5Target.class;
                        case "getRequiredTestMethod":
                            return testMethod;
                        case "getStore":
                            return store;
                        default:
                            return null;
                    }
                });
        @SuppressWarnings("unchecked")
        ReflectiveInvocationContext<Method> invCtx = (ReflectiveInvocationContext<Method>) java.lang.reflect.Proxy.newProxyInstance(
                TrackBAtomicsAgentTest.class.getClassLoader(),
                new Class<?>[]{ReflectiveInvocationContext.class},
                (proxy, m, args) -> {
                    switch (m.getName()) {
                        case "getExecutable":
                            return testMethod;
                        case "getTarget":
                            return Optional.of(target);
                        case "getArguments":
                            return List.of();
                        default:
                            return null;
                    }
                });

        InvocationInterceptor.Invocation<Void> invocation = () -> {
            target.runTest();
            return null;
        };

        ext.beforeEach(ctx);
        try {
            ext.interceptTestMethod(invocation, invCtx, ctx);
        } finally {
            ext.afterEach(ctx);
        }
    }

    public static class SampleJUnit4RuleTarget {
        static final List<Long> SEEDS_SEEN = new ArrayList<>();
        static boolean failSecondSeed;
        static boolean violateAssumption;

        @Rule
        public final RewindJUnit4Rule rewind = new RewindJUnit4Rule();

        @org.junit.Test
        public void exercise() {
            RewindScheduler sched = RewindScheduler.current();
            if (violateAssumption) {
                throw new AssumptionViolatedException("assume");
            }
            if (sched != null) {
                SEEDS_SEEN.add(sched.getConfig().seed);
                if (failSecondSeed && SEEDS_SEEN.size() == 2) {
                    fail("junit4-fail-seed-" + sched.getConfig().seed);
                }
            } else {
                SEEDS_SEEN.add(-1L);
            }
        }
    }

    @Test
    void junit4RuleSupportsInactiveSingleSeedMultiSeedAndAssumptionViolated(@TempDir Path dir) throws Exception {
        Map<String, String> prev = saveProps(
                "rewind.active", "rewind.storeDir", "rewind.seed", "rewind.seeds", "rewind.detectLockCycles");
        try {
            // 1) Inactive -> no session
            System.clearProperty("rewind.active");
            SampleJUnit4RuleTarget.SEEDS_SEEN.clear();
            SampleJUnit4RuleTarget.failSecondSeed = false;
            SampleJUnit4RuleTarget.violateAssumption = false;
            Result inactiveRes = JUnitCore.runClasses(SampleJUnit4RuleTarget.class);
            assertTrue(inactiveRes.wasSuccessful());
            assertEquals(List.of(-1L), SampleJUnit4RuleTarget.SEEDS_SEEN);

            // 2) Active multi-seed pass
            System.setProperty("rewind.active", "true");
            System.setProperty("rewind.storeDir", dir.toString());
            System.setProperty("rewind.seed", "50");
            System.setProperty("rewind.seeds", "4");
            System.setProperty("rewind.detectLockCycles", "true");
            SampleJUnit4RuleTarget.SEEDS_SEEN.clear();
            Result passRes = JUnitCore.runClasses(SampleJUnit4RuleTarget.class);
            assertTrue(passRes.wasSuccessful());
            assertEquals(List.of(50L, 51L, 52L, 53L), SampleJUnit4RuleTarget.SEEDS_SEEN);

            // 3) Stops on failure
            SampleJUnit4RuleTarget.SEEDS_SEEN.clear();
            SampleJUnit4RuleTarget.failSecondSeed = true;
            Result failRes = JUnitCore.runClasses(SampleJUnit4RuleTarget.class);
            assertFalse(failRes.wasSuccessful());
            assertEquals(List.of(50L, 51L), SampleJUnit4RuleTarget.SEEDS_SEEN);

            // 4) AssumptionViolatedException handled cleanly
            System.setProperty("rewind.seeds", "1");
            SampleJUnit4RuleTarget.SEEDS_SEEN.clear();
            SampleJUnit4RuleTarget.failSecondSeed = false;
            SampleJUnit4RuleTarget.violateAssumption = true;
            Result assumeRes = JUnitCore.runClasses(SampleJUnit4RuleTarget.class);
            assertEquals(0, assumeRes.getFailureCount());
            assertEquals(1, assumeRes.getAssumptionFailureCount());
            assertNull(RewindScheduler.current());
        } finally {
            restoreProps(prev);
        }
    }

    public static class SampleTestNGConfigTarget {
        static SessionConfig lastConfig;

        @org.testng.annotations.Test
        public void checkConfig() {
            RewindScheduler sched = RewindScheduler.current();
            lastConfig = sched != null ? sched.getConfig() : null;
        }
    }

    @Test
    void testngListenerAppliesNewSessionConfigProperties(@TempDir Path dir) {
        Map<String, String> prev = saveProps(
                "rewind.active", "rewind.storeDir", "rewind.seed", "rewind.strategy",
                "rewind.detectLockCycles", "rewind.detectRaces", "rewind.checkResourceLeaks",
                "rewind.seedEntropy", "rewind.pctHorizon", "rewind.conflictSites");
        try {
            System.setProperty("rewind.active", "true");
            System.setProperty("rewind.storeDir", dir.toString());
            System.setProperty("rewind.seed", "88");
            System.setProperty("rewind.strategy", "conflict");
            System.setProperty("rewind.detectLockCycles", "true");
            System.setProperty("rewind.detectRaces", "true");
            System.setProperty("rewind.checkResourceLeaks", "true");
            System.setProperty("rewind.seedEntropy", "true");
            System.setProperty("rewind.pctHorizon", "123");
            System.setProperty("rewind.conflictSites", "X.java:10,Y.java:20");

            SampleTestNGConfigTarget.lastConfig = null;
            TestNG ng = new TestNG();
            ng.setUseDefaultListeners(false);
            ng.setVerbose(0);
            ng.setTestClasses(new Class<?>[]{SampleTestNGConfigTarget.class});
            ng.addListener(new RewindTestNGListener());
            TestListenerAdapter tla = new TestListenerAdapter();
            ng.addListener(tla);
            ng.run();

            assertEquals(1, tla.getPassedTests().size());
            SessionConfig cfg = SampleTestNGConfigTarget.lastConfig;
            assertNotNull(cfg);
            assertEquals(Strategy.CONFLICT, cfg.strategy);
            assertTrue(cfg.detectLockCycles);
            assertTrue(cfg.detectRaces);
            assertTrue(cfg.checkResourceLeaks);
            assertTrue(cfg.seedEntropy);
            assertEquals(123L, cfg.pctHorizon);
            assertEquals(Set.of("X.java:10", "Y.java:20"), cfg.conflictSites);
        } finally {
            restoreProps(prev);
        }
    }
}
