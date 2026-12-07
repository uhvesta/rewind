package dev.rewind.agent;

import dev.rewind.rt.RewindCountDownLatch;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindThread;
import org.junit.jupiter.api.AfterAll;
import org.junit.jupiter.api.BeforeAll;
import org.junit.jupiter.api.Disabled;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.extension.BeforeEachCallback;
import org.junit.jupiter.api.extension.ExtensionContext;
import org.junit.jupiter.api.extension.RegisterExtension;
import org.junit.jupiter.api.io.TempDir;
import org.junit.jupiter.params.ParameterizedTest;
import org.junit.jupiter.params.provider.ValueSource;
import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassVisitor;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.Handle;
import org.objectweb.asm.Label;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;
import org.objectweb.asm.Type;

import java.io.InputStream;
import java.lang.reflect.Method;
import java.nio.file.Path;
import java.time.Clock;
import java.time.Instant;
import java.time.ZoneId;
import java.time.ZoneOffset;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.Executor;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.ForkJoinPool;
import java.util.concurrent.ForkJoinTask;
import java.util.concurrent.Future;
import java.util.concurrent.FutureTask;
import java.util.concurrent.RecursiveTask;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicReference;
import java.util.function.Function;
import java.util.function.Predicate;
import java.util.function.Supplier;

import org.junit.runners.model.Statement;
import org.junit.runners.model.TestTimedOutException;

import static org.junit.jupiter.api.Assertions.*;

class HardeningAgentTest {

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
    void instantNowAndClockSystemFactoriesUseVirtualClockWhenActiveAndFallBackWhenInactive(@TempDir Path dir)
            throws Exception {
        Class<?> sample = defineTransformedTimeSample();

        // Inactive session: falls back to real wall-clock Instant / Clock
        assertFalse(RewindScheduler.isActive());
        long realBeforeMs = System.currentTimeMillis();
        Instant inactiveInstant = (Instant) sample.getMethod("directInstantNow").invoke(null);
        Clock staticUtcClock = (Clock) sample.getMethod("getStaticUtcClock").invoke(null);
        long realAfterMs = System.currentTimeMillis();
        assertTrue(inactiveInstant.toEpochMilli() >= realBeforeMs - 1000L
                && inactiveInstant.toEpochMilli() <= realAfterMs + 1000L);
        assertEquals(ZoneOffset.UTC, staticUtcClock.getZone());

        // Active session: uses RewindScheduler virtual clock (including static Clock initialized before session!)
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("virtual-time");
        cfg.seed = 7L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            long baseMs = RewindHooks.currentTimeMillis();
            assertEquals(1_700_000_000_000L, baseMs);

            Instant t0 = (Instant) sample.getMethod("directInstantNow").invoke(null);
            Clock utc = (Clock) sample.getMethod("directSystemUTC").invoke(null);
            Clock def = (Clock) sample.getMethod("directSystemDefault").invoke(null);
            ZoneId nyZone = ZoneId.of("America/New_York");
            Clock ny = (Clock) sample.getMethod("directSystemZone", ZoneId.class).invoke(null, nyZone);

            assertEquals(baseMs, t0.toEpochMilli());
            assertEquals(baseMs, utc.millis());
            assertEquals(baseMs, staticUtcClock.millis());
            assertEquals(t0, utc.instant());
            assertEquals(ZoneOffset.UTC, utc.getZone());
            assertEquals(ZoneId.systemDefault(), def.getZone());
            assertEquals(nyZone, ny.getZone());
            assertEquals(t0, ny.instant());

            // Advance virtual time via cooperative sleep
            RewindHooks.threadSleep(25L, "HardeningAgentTest.java", 99);
            Instant t1 = (Instant) sample.getMethod("directInstantNow").invoke(null);
            assertTrue(t1.toEpochMilli() >= baseMs + 25L);
            assertEquals(t1, staticUtcClock.instant());

            // Method references
            @SuppressWarnings("unchecked")
            Supplier<Instant> instantRef = (Supplier<Instant>) sample.getMethod("instantNowRef").invoke(null);
            @SuppressWarnings("unchecked")
            Supplier<Clock> utcRef = (Supplier<Clock>) sample.getMethod("systemUtcRef").invoke(null);
            @SuppressWarnings("unchecked")
            Supplier<Clock> defRef = (Supplier<Clock>) sample.getMethod("systemDefaultRef").invoke(null);
            @SuppressWarnings("unchecked")
            Function<ZoneId, Clock> zoneRef = (Function<ZoneId, Clock>) sample.getMethod("systemZoneRef").invoke(null);

            assertEquals(t1, instantRef.get());
            assertEquals(t1, utcRef.get().instant());
            assertEquals(t1, defRef.get().instant());
            assertEquals(nyZone, zoneRef.apply(nyZone).getZone());
            assertEquals(t1, zoneRef.apply(nyZone).instant());
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    private static Class<?> defineTransformedTimeSample() throws Exception {
        String internalName = "sample/TimeSample";
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, internalName, null, "java/lang/Object", null);
        cw.visitField(Opcodes.ACC_PRIVATE | Opcodes.ACC_STATIC | Opcodes.ACC_FINAL,
                "STATIC_UTC", "Ljava/time/Clock;", null, null).visitEnd();

        MethodVisitor clinit = cw.visitMethod(Opcodes.ACC_STATIC, "<clinit>", "()V", null, null);
        clinit.visitCode();
        clinit.visitMethodInsn(Opcodes.INVOKESTATIC, "java/time/Clock", "systemUTC", "()Ljava/time/Clock;", false);
        clinit.visitFieldInsn(Opcodes.PUTSTATIC, internalName, "STATIC_UTC", "Ljava/time/Clock;");
        clinit.visitInsn(Opcodes.RETURN);
        clinit.visitMaxs(1, 0);
        clinit.visitEnd();

        MethodVisitor getStatic = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "getStaticUtcClock", "()Ljava/time/Clock;", null, null);
        getStatic.visitCode();
        getStatic.visitFieldInsn(Opcodes.GETSTATIC, internalName, "STATIC_UTC", "Ljava/time/Clock;");
        getStatic.visitInsn(Opcodes.ARETURN);
        getStatic.visitMaxs(1, 0);
        getStatic.visitEnd();

        MethodVisitor nowMv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "directInstantNow", "()Ljava/time/Instant;", null, null);
        nowMv.visitCode();
        nowMv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/time/Instant", "now", "()Ljava/time/Instant;", false);
        nowMv.visitInsn(Opcodes.ARETURN);
        nowMv.visitMaxs(1, 0);
        nowMv.visitEnd();

        MethodVisitor utcMv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "directSystemUTC", "()Ljava/time/Clock;", null, null);
        utcMv.visitCode();
        utcMv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/time/Clock", "systemUTC", "()Ljava/time/Clock;", false);
        utcMv.visitInsn(Opcodes.ARETURN);
        utcMv.visitMaxs(1, 0);
        utcMv.visitEnd();

        MethodVisitor defMv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "directSystemDefault", "()Ljava/time/Clock;", null, null);
        defMv.visitCode();
        defMv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/time/Clock", "systemDefaultZone", "()Ljava/time/Clock;", false);
        defMv.visitInsn(Opcodes.ARETURN);
        defMv.visitMaxs(1, 0);
        defMv.visitEnd();

        MethodVisitor zoneMv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "directSystemZone", "(Ljava/time/ZoneId;)Ljava/time/Clock;", null, null);
        zoneMv.visitCode();
        zoneMv.visitVarInsn(Opcodes.ALOAD, 0);
        zoneMv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/time/Clock", "system",
                "(Ljava/time/ZoneId;)Ljava/time/Clock;", false);
        zoneMv.visitInsn(Opcodes.ARETURN);
        zoneMv.visitMaxs(1, 1);
        zoneMv.visitEnd();

        emitMethodRef(cw, "instantNowRef", "()Ljava/util/function/Supplier;", "get", "()Ljava/util/function/Supplier;",
                Type.getMethodType("()Ljava/lang/Object;"),
                new Handle(Opcodes.H_INVOKESTATIC, "java/time/Instant", "now", "()Ljava/time/Instant;", false),
                Type.getMethodType("()Ljava/time/Instant;"));
        emitMethodRef(cw, "systemUtcRef", "()Ljava/util/function/Supplier;", "get", "()Ljava/util/function/Supplier;",
                Type.getMethodType("()Ljava/lang/Object;"),
                new Handle(Opcodes.H_INVOKESTATIC, "java/time/Clock", "systemUTC", "()Ljava/time/Clock;", false),
                Type.getMethodType("()Ljava/time/Clock;"));
        emitMethodRef(cw, "systemDefaultRef", "()Ljava/util/function/Supplier;", "get", "()Ljava/util/function/Supplier;",
                Type.getMethodType("()Ljava/lang/Object;"),
                new Handle(Opcodes.H_INVOKESTATIC, "java/time/Clock", "systemDefaultZone", "()Ljava/time/Clock;", false),
                Type.getMethodType("()Ljava/time/Clock;"));
        emitMethodRef(cw, "systemZoneRef", "()Ljava/util/function/Function;", "apply", "()Ljava/util/function/Function;",
                Type.getMethodType("(Ljava/lang/Object;)Ljava/lang/Object;"),
                new Handle(Opcodes.H_INVOKESTATIC, "java/time/Clock", "system", "(Ljava/time/ZoneId;)Ljava/time/Clock;", false),
                Type.getMethodType("(Ljava/time/ZoneId;)Ljava/time/Clock;"));

        cw.visitEnd();
        byte[] transformed = new RewindClassTransformer().transform(
                null, HardeningAgentTest.class.getClassLoader(), internalName, null, null, cw.toByteArray()
        );
        assertNotNull(transformed);
        return defineClass("sample.TimeSample", transformed, HardeningAgentTest.class.getClassLoader());
    }

    @Test
    @SuppressWarnings("unchecked")
    void threadIsVirtualAndGetStateAreRewrittenAndReflectLogicalSchedulerStates(@TempDir Path dir) throws Exception {
        Class<?> sample = defineTransformedThreadInspectSample();

        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("thread-state");
        cfg.seed = 19L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            Predicate<Thread> isVirtualFn = (Predicate<Thread>) sample.getMethod("isVirtualRef").invoke(null);
            Function<Thread, Thread.State> getStateFn = (Function<Thread, Thread.State>) sample.getMethod("getStateRef").invoke(null);

            // Virtual executor spawns virtual RewindThreads
            ExecutorService vexec = (ExecutorService) sample.getMethod("newVirtualExec").invoke(null);
            Future<Boolean> vres = vexec.submit(() -> {
                Thread cur = Thread.currentThread();
                boolean directVirtual = (boolean) sample.getMethod("callIsVirtual", Thread.class).invoke(null, cur);
                boolean refVirtual = isVirtualFn.test(cur);
                Thread.State directState = (Thread.State) sample.getMethod("callGetState", Thread.class).invoke(null, cur);
                return directVirtual && refVirtual && directState == Thread.State.RUNNABLE;
            });
            assertTrue(vres.get());
            vexec.shutdown();

            // Non-virtual RewindThread reports isVirtual == false
            RewindThread platformRt = new RewindThread(() -> {});
            assertFalse((boolean) sample.getMethod("callIsVirtual", Thread.class).invoke(null, platformRt));
            assertEquals(Thread.State.NEW, sample.getMethod("callGetState", Thread.class).invoke(null, platformRt));
            assertEquals(Thread.State.NEW, getStateFn.apply(platformRt));

            // Parked thread reports WAITING; timed-parked thread reports TIMED_WAITING;
            // yielding/waiting-for-turn thread reports RUNNABLE; monitor-contended reports BLOCKED; exited reports TERMINATED.
            RewindCountDownLatch parked = new RewindCountDownLatch(1);
            RewindThread parker = new RewindThread(() -> {
                parked.countDown();
                RewindHooks.park("HardeningAgentTest.java", 200);
            });
            parker.start();
            parked.await();
            RewindHooks.threadYield("HardeningAgentTest.java", 204);
            assertEquals(Thread.State.WAITING, sample.getMethod("callGetState", Thread.class).invoke(null, parker));
            RewindHooks.unpark(parker, "HardeningAgentTest.java", 206);
            RewindHooks.threadJoin(parker, "HardeningAgentTest.java", 207);
            assertEquals(Thread.State.TERMINATED, sample.getMethod("callGetState", Thread.class).invoke(null, parker));

            RewindCountDownLatch timedParked = new RewindCountDownLatch(1);
            RewindThread timedParker = new RewindThread(() -> {
                timedParked.countDown();
                RewindHooks.parkNanos(50_000_000L, "HardeningAgentTest.java", 213);
            });
            timedParker.start();
            timedParked.await();
            RewindHooks.threadYield("HardeningAgentTest.java", 217);
            assertEquals(Thread.State.TIMED_WAITING, sample.getMethod("callGetState", Thread.class).invoke(null, timedParker));
            RewindHooks.threadJoin(timedParker, "HardeningAgentTest.java", 219);

            // Monitor-contended thread reports BLOCKED
            Object mon = new Object();
            RewindHooks.monitorEnter(mon, "HardeningAgentTest.java", 236);
            RewindCountDownLatch aboutToBlock = new RewindCountDownLatch(1);
            RewindThread blocker = new RewindThread(() -> {
                aboutToBlock.countDown();
                RewindHooks.monitorEnter(mon, "HardeningAgentTest.java", 240);
                RewindHooks.monitorExit(mon, "HardeningAgentTest.java", 241);
            });
            blocker.start();
            aboutToBlock.await();
            RewindHooks.threadYield("HardeningAgentTest.java", 245);
            assertEquals(Thread.State.BLOCKED, sample.getMethod("callGetState", Thread.class).invoke(null, blocker));
            RewindHooks.monitorExit(mon, "HardeningAgentTest.java", 247);
            RewindHooks.threadJoin(blocker, "HardeningAgentTest.java", 248);

            // Yielding runnable thread (waiting on turnCond in OS WAITING!) still reports logical RUNNABLE
            RewindCountDownLatch started = new RewindCountDownLatch(1);
            AtomicBoolean stop = new AtomicBoolean(false);
            RewindThread runner = new RewindThread(() -> {
                started.countDown();
                while (!stop.get()) {
                    RewindHooks.threadYield("HardeningAgentTest.java", 227);
                }
            });
            runner.start();
            started.await();
            assertEquals(Thread.State.RUNNABLE, sample.getMethod("callGetState", Thread.class).invoke(null, runner));
            stop.set(true);
            RewindHooks.threadJoin(runner, "HardeningAgentTest.java", 233);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    private static Class<?> defineTransformedThreadInspectSample() throws Exception {
        String internalName = "sample/ThreadInspectSample";
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, internalName, null, "java/lang/Object", null);

        MethodVisitor isVirt = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "callIsVirtual", "(Ljava/lang/Thread;)Z", null, null);
        isVirt.visitCode();
        isVirt.visitVarInsn(Opcodes.ALOAD, 0);
        isVirt.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/Thread", "isVirtual", "()Z", false);
        isVirt.visitInsn(Opcodes.IRETURN);
        isVirt.visitMaxs(1, 1);
        isVirt.visitEnd();

        MethodVisitor getState = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "callGetState", "(Ljava/lang/Thread;)Ljava/lang/Thread$State;", null, null);
        getState.visitCode();
        getState.visitVarInsn(Opcodes.ALOAD, 0);
        getState.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/Thread", "getState", "()Ljava/lang/Thread$State;", false);
        getState.visitInsn(Opcodes.ARETURN);
        getState.visitMaxs(1, 1);
        getState.visitEnd();

        MethodVisitor vExec = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "newVirtualExec", "()Ljava/util/concurrent/ExecutorService;", null, null);
        vExec.visitCode();
        vExec.visitMethodInsn(Opcodes.INVOKESTATIC, "java/util/concurrent/Executors",
                "newVirtualThreadPerTaskExecutor", "()Ljava/util/concurrent/ExecutorService;", false);
        vExec.visitInsn(Opcodes.ARETURN);
        vExec.visitMaxs(1, 0);
        vExec.visitEnd();

        emitMethodRef(cw, "isVirtualRef", "()Ljava/util/function/Predicate;", "test", "()Ljava/util/function/Predicate;",
                Type.getMethodType("(Ljava/lang/Object;)Z"),
                new Handle(Opcodes.H_INVOKEVIRTUAL, "java/lang/Thread", "isVirtual", "()Z", false),
                Type.getMethodType("(Ljava/lang/Thread;)Z"));

        emitMethodRef(cw, "getStateRef", "()Ljava/util/function/Function;", "apply", "()Ljava/util/function/Function;",
                Type.getMethodType("(Ljava/lang/Object;)Ljava/lang/Object;"),
                new Handle(Opcodes.H_INVOKEVIRTUAL, "java/lang/Thread", "getState", "()Ljava/lang/Thread$State;", false),
                Type.getMethodType("(Ljava/lang/Thread;)Ljava/lang/Thread$State;"));

        cw.visitEnd();
        byte[] transformed = new RewindClassTransformer().transform(
                null, HardeningAgentTest.class.getClassLoader(), internalName, null, null, cw.toByteArray()
        );
        assertNotNull(transformed);
        return defineClass("sample.ThreadInspectSample", transformed, HardeningAgentTest.class.getClassLoader());
    }

    @java.lang.annotation.Retention(java.lang.annotation.RetentionPolicy.RUNTIME)
    @interface FallbackTest {}

    @java.lang.annotation.Retention(java.lang.annotation.RetentionPolicy.RUNTIME)
    @interface FallbackBeforeEach {}

    static class UnsortedFallbackBase {
        @FallbackBeforeEach
        void baseZ() {}

        @FallbackBeforeEach
        void baseA() {}
    }

    static class UnsortedFallbackSub extends UnsortedFallbackBase {
        @FallbackTest
        void zebra() {}

        @FallbackTest
        void alpha(int a) {}

        @FallbackTest
        void alpha() {}

        @FallbackTest
        void middle() {}

        @FallbackBeforeEach
        void subB() {}

        @FallbackBeforeEach
        void subA() {}
    }

    @Test
    void rewindRunnerSortsFallbackTestAndLifecycleMethodsDeterministically() {
        List<Method> tests = RewindRunner.findMethodsWithAnnotation(
                UnsortedFallbackSub.class, FallbackTest.class.getName());
        List<String> testSigs = new ArrayList<>();
        for (Method m : tests) {
            testSigs.add(m.getName() + "(" + m.getParameterCount() + ")");
        }
        assertEquals(List.of("alpha(0)", "alpha(1)", "middle(0)", "zebra(0)"), testSigs);

        List<Method> befores = RewindRunner.findLifecycleMethods(
                UnsortedFallbackSub.class, FallbackBeforeEach.class.getName());
        List<String> beforeNames = new ArrayList<>();
        for (Method m : befores) {
            beforeNames.add(m.getDeclaringClass().getSimpleName() + "." + m.getName());
        }
        assertEquals(
                List.of("UnsortedFallbackBase.baseA", "UnsortedFallbackBase.baseZ",
                        "UnsortedFallbackSub.subA", "UnsortedFallbackSub.subB"),
                beforeNames
        );
    }

    static class ServiceLoaderJupiterSample {
        static final List<String> EVENTS = new ArrayList<>();

        @RegisterExtension
        static final BeforeEachCallback EXT = (ExtensionContext ctx) ->
                EVENTS.add("ext:" + ctx.getRequiredTestMethod().getName());

        @BeforeAll
        static void beforeAll() {
            EVENTS.add("beforeAll");
        }

        @AfterAll
        static void afterAll() {
            EVENTS.add("afterAll");
        }

        @Test
        void simple() {
            EVENTS.add("simple");
        }

        @ParameterizedTest
        @ValueSource(strings = {"x", "y"})
        void param(String v) {
            EVENTS.add("param:" + v);
        }

        @Disabled("should skip")
        @Test
        void disabledTest() {
            fail("Disabled test must not run");
        }
    }

    @Disabled("class disabled")
    static class ServiceLoaderDisabledClass {
        @Test
        void shouldNotRun() {
            fail("Disabled class must not run");
        }
    }

    @Test
    void junitPlatformServiceLoaderFallbackRunsBeforeAllExtensionsParameterizedAndDisabled() throws Throwable {
        ServiceLoaderJupiterSample.EVENTS.clear();
        assertTrue(JUnitPlatformInvoker.tryRunWithServiceLoader(ServiceLoaderJupiterSample.class, null));
        assertTrue(ServiceLoaderJupiterSample.EVENTS.contains("beforeAll"));
        assertTrue(ServiceLoaderJupiterSample.EVENTS.contains("afterAll"));
        assertTrue(ServiceLoaderJupiterSample.EVENTS.contains("ext:simple"));
        assertTrue(ServiceLoaderJupiterSample.EVENTS.contains("simple"));
        assertTrue(ServiceLoaderJupiterSample.EVENTS.contains("param:x"));
        assertTrue(ServiceLoaderJupiterSample.EVENTS.contains("param:y"));

        assertTrue(JUnitPlatformInvoker.tryRunWithServiceLoader(ServiceLoaderDisabledClass.class, null));
    }

    @Test
    void granularitySyncSkipsOnStepAndPlainFieldsWhileKeepingVolatileMonitorAndAtomicHooks() throws Exception {
        byte[] raw = buildGranularitySampleBytes();
        String prev = System.getProperty("rewind.granularity");
        try {
            System.setProperty("rewind.granularity", "full");
            byte[] fullBytes = new RewindClassTransformer().transform(
                    null, HardeningAgentTest.class.getClassLoader(), "sample/GranularitySample", null, null, raw);
            assertNotNull(fullBytes);
            List<String> fullHooks = collectHookCalls(fullBytes);
            assertTrue(fullHooks.contains("onStep"));
            assertTrue(fullHooks.stream().filter(s -> s.startsWith("onFieldAccess:")).count() >= 4);

            System.setProperty("rewind.granularity", "sync");
            byte[] syncBytes = new RewindClassTransformer().transform(
                    null, HardeningAgentTest.class.getClassLoader(), "sample/GranularitySample", null, null, raw);
            assertNotNull(syncBytes);
            List<String> syncHooks = collectHookCalls(syncBytes);

            assertFalse(syncHooks.contains("onStep"), "sync granularity must skip per-line onStep");
            assertFalse(syncHooks.contains("onFieldAccess:plainField"),
                    "sync granularity must skip non-volatile instance field hook");
            assertFalse(syncHooks.contains("onFieldAccess:plainStatic"),
                    "sync granularity must skip non-volatile static field hook");
            assertTrue(syncHooks.contains("onFieldAccess:volatileField"),
                    "sync granularity must keep volatile field hook");
            assertTrue(syncHooks.contains("monitorEnter"));
            assertTrue(syncHooks.contains("monitorExit"));
            assertTrue(syncHooks.contains("onAtomicAccess"));

            Class<?> cls = defineClass("sample.GranularitySample", syncBytes, HardeningAgentTest.class.getClassLoader());
            Object instance = cls.getDeclaredConstructor().newInstance();
            assertEquals(3, cls.getMethod("exercise").invoke(instance));
        } finally {
            if (prev == null) System.clearProperty("rewind.granularity");
            else System.setProperty("rewind.granularity", prev);
        }
    }

    private static byte[] buildGranularitySampleBytes() {
        String internalName = "sample/GranularitySample";
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, internalName, null, "java/lang/Object", null);

        cw.visitField(Opcodes.ACC_PRIVATE, "plainField", "I", null, null).visitEnd();
        cw.visitField(Opcodes.ACC_PRIVATE | Opcodes.ACC_VOLATILE, "volatileField", "I", null, null).visitEnd();
        cw.visitField(Opcodes.ACC_PRIVATE | Opcodes.ACC_STATIC, "plainStatic", "I", null, null).visitEnd();
        cw.visitField(Opcodes.ACC_PRIVATE | Opcodes.ACC_FINAL, "atom",
                "Ljava/util/concurrent/atomic/AtomicInteger;", null, null).visitEnd();

        MethodVisitor init = cw.visitMethod(Opcodes.ACC_PUBLIC, "<init>", "()V", null, null);
        init.visitCode();
        init.visitVarInsn(Opcodes.ALOAD, 0);
        init.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/Object", "<init>", "()V", false);
        init.visitVarInsn(Opcodes.ALOAD, 0);
        init.visitTypeInsn(Opcodes.NEW, "java/util/concurrent/atomic/AtomicInteger");
        init.visitInsn(Opcodes.DUP);
        init.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/util/concurrent/atomic/AtomicInteger", "<init>", "()V", false);
        init.visitFieldInsn(Opcodes.PUTFIELD, internalName, "atom", "Ljava/util/concurrent/atomic/AtomicInteger;");
        init.visitInsn(Opcodes.RETURN);
        init.visitMaxs(3, 1);
        init.visitEnd();

        MethodVisitor mv = cw.visitMethod(Opcodes.ACC_PUBLIC, "exercise", "()I", null, null);
        mv.visitCode();
        Label l1 = new Label();
        mv.visitLabel(l1);
        mv.visitLineNumber(10, l1);
        mv.visitVarInsn(Opcodes.ALOAD, 0);
        mv.visitInsn(Opcodes.ICONST_1);
        mv.visitFieldInsn(Opcodes.PUTFIELD, internalName, "plainField", "I");

        Label l2 = new Label();
        mv.visitLabel(l2);
        mv.visitLineNumber(11, l2);
        mv.visitInsn(Opcodes.ICONST_1);
        mv.visitFieldInsn(Opcodes.PUTSTATIC, internalName, "plainStatic", "I");

        Label l3 = new Label();
        mv.visitLabel(l3);
        mv.visitLineNumber(12, l3);
        mv.visitVarInsn(Opcodes.ALOAD, 0);
        mv.visitInsn(Opcodes.ICONST_1);
        mv.visitFieldInsn(Opcodes.PUTFIELD, internalName, "volatileField", "I");

        Label l4 = new Label();
        mv.visitLabel(l4);
        mv.visitLineNumber(13, l4);
        mv.visitVarInsn(Opcodes.ALOAD, 0);
        mv.visitInsn(Opcodes.DUP);
        mv.visitInsn(Opcodes.MONITORENTER);
        mv.visitInsn(Opcodes.MONITOREXIT);

        Label l5 = new Label();
        mv.visitLabel(l5);
        mv.visitLineNumber(14, l5);
        mv.visitVarInsn(Opcodes.ALOAD, 0);
        mv.visitFieldInsn(Opcodes.GETFIELD, internalName, "atom", "Ljava/util/concurrent/atomic/AtomicInteger;");
        mv.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/util/concurrent/atomic/AtomicInteger",
                "incrementAndGet", "()I", false);
        mv.visitVarInsn(Opcodes.ALOAD, 0);
        mv.visitFieldInsn(Opcodes.GETFIELD, internalName, "plainField", "I");
        mv.visitInsn(Opcodes.IADD);
        mv.visitVarInsn(Opcodes.ALOAD, 0);
        mv.visitFieldInsn(Opcodes.GETFIELD, internalName, "volatileField", "I");
        mv.visitInsn(Opcodes.IADD);
        mv.visitInsn(Opcodes.IRETURN);
        mv.visitMaxs(3, 1);
        mv.visitEnd();

        cw.visitEnd();
        return cw.toByteArray();
    }

    public static class EmptyTarget {
    }

    @Test
    @SuppressWarnings("unchecked")
    void futureGetAndFutureTaskGetAreRewrittenToCooperativeHooks(@TempDir Path dir) throws Exception {
        String internalName = "sample/FutureGetSample";
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, internalName, null, "java/lang/Object", null);

        MethodVisitor ifaceGet = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "ifaceGet", "(Ljava/util/concurrent/Future;)Ljava/lang/Object;", null, null);
        ifaceGet.visitCode();
        ifaceGet.visitVarInsn(Opcodes.ALOAD, 0);
        ifaceGet.visitMethodInsn(Opcodes.INVOKEINTERFACE, "java/util/concurrent/Future", "get", "()Ljava/lang/Object;", true);
        ifaceGet.visitInsn(Opcodes.ARETURN);
        ifaceGet.visitMaxs(1, 1);
        ifaceGet.visitEnd();

        MethodVisitor ifaceTimed = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "ifaceTimedGet", "(Ljava/util/concurrent/Future;JLjava/util/concurrent/TimeUnit;)Ljava/lang/Object;", null, null);
        ifaceTimed.visitCode();
        ifaceTimed.visitVarInsn(Opcodes.ALOAD, 0);
        ifaceTimed.visitVarInsn(Opcodes.LLOAD, 1);
        ifaceTimed.visitVarInsn(Opcodes.ALOAD, 3);
        ifaceTimed.visitMethodInsn(Opcodes.INVOKEINTERFACE, "java/util/concurrent/Future", "get",
                "(JLjava/util/concurrent/TimeUnit;)Ljava/lang/Object;", true);
        ifaceTimed.visitInsn(Opcodes.ARETURN);
        ifaceTimed.visitMaxs(4, 4);
        ifaceTimed.visitEnd();

        MethodVisitor taskGet = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "taskGet", "(Ljava/util/concurrent/FutureTask;)Ljava/lang/Object;", null, null);
        taskGet.visitCode();
        taskGet.visitVarInsn(Opcodes.ALOAD, 0);
        taskGet.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/util/concurrent/FutureTask", "get", "()Ljava/lang/Object;", false);
        taskGet.visitInsn(Opcodes.ARETURN);
        taskGet.visitMaxs(1, 1);
        taskGet.visitEnd();

        emitMethodRef(cw, "futureGetRef", "()Ljava/util/function/Function;", "apply", "()Ljava/util/function/Function;",
                Type.getMethodType("(Ljava/lang/Object;)Ljava/lang/Object;"),
                new Handle(Opcodes.H_INVOKEINTERFACE, "java/util/concurrent/Future", "get", "()Ljava/lang/Object;", true),
                Type.getMethodType("(Ljava/util/concurrent/Future;)Ljava/lang/Object;"));

        cw.visitEnd();

        byte[] transformed = new RewindClassTransformer().transform(
                null, HardeningAgentTest.class.getClassLoader(), internalName, null, null, cw.toByteArray()
        );
        assertNotNull(transformed);
        Class<?> sample = defineClass("sample.FutureGetSample", transformed, HardeningAgentTest.class.getClassLoader());

        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("future-rewrite");
        cfg.seed = 61L;
        cfg.unmanagedBlockMs = 120L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            FutureTask<String> t1 = new FutureTask<>(() -> {
                RewindHooks.threadSleep(30L, "HardeningAgentTest.java", 640);
                return "v1";
            });
            RewindThread w1 = new RewindThread(t1);
            w1.start();
            assertEquals("v1", sample.getMethod("ifaceGet", Future.class).invoke(null, t1));
            RewindHooks.threadJoin(w1, "HardeningAgentTest.java", 646);

            FutureTask<String> t2 = new FutureTask<>(() -> {
                RewindHooks.threadSleep(15L, "HardeningAgentTest.java", 649);
                return "v2";
            });
            RewindThread w2 = new RewindThread(t2);
            w2.start();
            assertEquals("v2", sample.getMethod("ifaceTimedGet", Future.class, long.class, TimeUnit.class)
                    .invoke(null, t2, 100L, TimeUnit.MILLISECONDS));
            RewindHooks.threadJoin(w2, "HardeningAgentTest.java", 656);

            FutureTask<String> t3 = new FutureTask<>(() -> "v3");
            RewindThread w3 = new RewindThread(t3);
            w3.start();
            assertEquals("v3", sample.getMethod("taskGet", FutureTask.class).invoke(null, t3));
            RewindHooks.threadJoin(w3, "HardeningAgentTest.java", 662);

            Function<Future<String>, String> ref = (Function<Future<String>, String>) sample.getMethod("futureGetRef").invoke(null);
            FutureTask<String> t4 = new FutureTask<>(() -> "v4");
            RewindThread w4 = new RewindThread(t4);
            w4.start();
            assertEquals("v4", ref.apply(t4));
            RewindHooks.threadJoin(w4, "HardeningAgentTest.java", 668);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    @Test
    void failOnTimeoutIsInstrumentedAndRunsTimeLimitedTestOnRewindThread(@TempDir Path dir) throws Throwable {
        RewindClassTransformer transformer = new RewindClassTransformer();
        ClassLoader parent = HardeningAgentTest.class.getClassLoader();
        String[] failOnTimeoutInternalNames = {
                "org/junit/internal/runners/statements/FailOnTimeout",
                "org/junit/internal/runners/statements/FailOnTimeout$1",
                "org/junit/internal/runners/statements/FailOnTimeout$Builder",
                "org/junit/internal/runners/statements/FailOnTimeout$CallableStatement"
        };
        java.util.Map<String, byte[]> transformedClasses = new java.util.HashMap<>();
        for (String internal : failOnTimeoutInternalNames) {
            try (InputStream in = parent.getResourceAsStream(internal + ".class")) {
                assertNotNull(in, "Missing class resource: " + internal);
                byte[] orig = in.readAllBytes();
                byte[] transformed = transformer.transform(null, parent, internal, null, null, orig);
                assertNotNull(transformed, "FailOnTimeout must not be excluded from instrumentation: " + internal);
                transformedClasses.put(internal.replace('/', '.'), transformed);
            }
        }

        ClassLoader childFirstLoader = new ClassLoader(parent) {
            @Override
            protected Class<?> loadClass(String name, boolean resolve) throws ClassNotFoundException {
                synchronized (getClassLoadingLock(name)) {
                    Class<?> loaded = findLoadedClass(name);
                    if (loaded == null) {
                        byte[] bytes = transformedClasses.get(name);
                        if (bytes != null) {
                            loaded = defineClass(name, bytes, 0, bytes.length);
                        } else {
                            return super.loadClass(name, resolve);
                        }
                    }
                    if (resolve) {
                        resolveClass(loaded);
                    }
                    return loaded;
                }
            }
        };

        Class<?> failOnTimeoutCls = Class.forName("org.junit.internal.runners.statements.FailOnTimeout", true, childFirstLoader);
        Object builder = failOnTimeoutCls.getMethod("builder").invoke(null);
        builder.getClass().getMethod("withTimeout", long.class, TimeUnit.class).invoke(builder, 50L, TimeUnit.MILLISECONDS);
        Method buildMethod = builder.getClass().getMethod("build", Statement.class);

        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("fail-on-timeout");
        cfg.seed = 67L;
        cfg.unmanagedBlockMs = 150L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            AtomicReference<Thread> capturedThread = new AtomicReference<>();
            Statement fastStmt = new Statement() {
                @Override
                public void evaluate() throws Throwable {
                    capturedThread.set(Thread.currentThread());
                    RewindHooks.threadSleep(10L, "HardeningAgentTest.java", 725);
                }
            };
            Statement fotPass = (Statement) buildMethod.invoke(builder, fastStmt);
            fotPass.evaluate();
            assertInstanceOf(RewindThread.class, capturedThread.get());

            Statement slowStmt = new Statement() {
                @Override
                public void evaluate() throws Throwable {
                    try {
                        RewindHooks.threadSleep(500L, "HardeningAgentTest.java", 735);
                    } catch (InterruptedException ignored) {
                    }
                }
            };
            Statement fotTimeout = (Statement) buildMethod.invoke(builder, slowStmt);
            Throwable thrown = assertThrows(Throwable.class, fotTimeout::evaluate);
            Throwable root = thrown instanceof java.lang.reflect.InvocationTargetException ? thrown.getCause() : thrown;
            assertInstanceOf(TestTimedOutException.class, root);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    @Test
    void runTargetSkipsEmptyJunitClassInJunitModeAndThrowsInAutoMode() {
        assertDoesNotThrow(() -> RewindRunner.runTarget(EmptyTarget.class.getName(), "junit"));
        assertThrows(NoSuchMethodException.class, () -> RewindRunner.runTarget(EmptyTarget.class.getName(), "auto"));
    }

    @Test
    void forkJoinPoolCommonPoolAndConstructorsRewriteToCooperativeRewindForkJoinPool(@TempDir Path dir)
            throws Exception {
        byte[] raw = buildForkJoinSampleBytes();
        byte[] transformed = new RewindClassTransformer().transform(
                null,
                HardeningAgentTest.class.getClassLoader(),
                "sample/ForkJoinSample",
                null,
                null,
                raw
        );
        assertNotNull(transformed);
        Class<?> cls = defineClass("sample.ForkJoinSample", transformed, HardeningAgentTest.class.getClassLoader());

        // Outside session: delegates cleanly to standard ForkJoinPool
        ForkJoinPool inactiveCommon = (ForkJoinPool) cls.getMethod("commonPool").invoke(null);
        assertInstanceOf(dev.rewind.rt.RewindForkJoinPool.class, inactiveCommon);
        assertEquals("inactive-ok", inactiveCommon.submit(() -> "inactive-ok").get(5, TimeUnit.SECONDS));

        ForkJoinPool inactiveCustom = (ForkJoinPool) cls.getMethod("newParallel", int.class).invoke(null, 1);
        assertInstanceOf(dev.rewind.rt.RewindForkJoinPool.class, inactiveCustom);
        assertEquals(7, inactiveCustom.submit(() -> 7).get(5, TimeUnit.SECONDS));
        inactiveCustom.shutdown();
        assertTrue(inactiveCustom.awaitTermination(5, TimeUnit.SECONDS));

        // Session 1: commonPool() + 0-arg + 1-arg + 4-arg ForkJoinPool run on managed RewindThreads
        for (int sessionIdx = 1; sessionIdx <= 2; sessionIdx++) {
            final int sIdx = sessionIdx;
            RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
            cfg.runDir = dir.resolve("fjp-session-" + sIdx);
            cfg.seed = 90L + sIdx;
            RewindScheduler sched = RewindScheduler.startSession(cfg);
            Throwable err = null;
            try {
                ForkJoinPool common = (ForkJoinPool) cls.getMethod("commonPool").invoke(null);
                assertInstanceOf(dev.rewind.rt.RewindForkJoinPool.class, common);
                common.shutdown();
                assertTrue(common.shutdownNow().isEmpty());
                assertFalse(common.isShutdown());

                List<Thread> seenThreads = java.util.Collections.synchronizedList(new ArrayList<>());
                RewindCountDownLatch execLatch = new RewindCountDownLatch(2);
                common.execute(() -> {
                    seenThreads.add(Thread.currentThread());
                    execLatch.countDown();
                });
                common.execute(ForkJoinTask.adapt(() -> {
                    seenThreads.add(Thread.currentThread());
                    execLatch.countDown();
                }));
                execLatch.await();

                Future<?> fRun = common.submit(() -> {
                    seenThreads.add(Thread.currentThread());
                });
                assertNull(RewindHooks.futureGet(fRun));
                Future<String> fRunVal = common.submit(() -> {
                    seenThreads.add(Thread.currentThread());
                }, "val");
                assertEquals("val", RewindHooks.futureGet(fRunVal));
                Future<String> fCall = common.submit(() -> {
                    seenThreads.add(Thread.currentThread());
                    return "callable-ok";
                });
                assertEquals("callable-ok", RewindHooks.futureGet(fCall));

                Integer invoked = common.invoke(new RecursiveTask<Integer>() {
                    @Override
                    protected Integer compute() {
                        seenThreads.add(Thread.currentThread());
                        return 42;
                    }
                });
                assertEquals(42, invoked);

                for (Thread t : seenThreads) {
                    assertInstanceOf(RewindThread.class, t, "ForkJoinPool task must execute on managed RewindThread");
                }

                if (sessionIdx == 1) {
                    ForkJoinPool pool0 = (ForkJoinPool) cls.getMethod("newDefault").invoke(null);
                    ForkJoinPool pool1 = (ForkJoinPool) cls.getMethod("newParallel", int.class).invoke(null, 1);
                    ForkJoinPool pool4 = (ForkJoinPool) cls.getMethod(
                            "newCustom",
                            int.class,
                            ForkJoinPool.ForkJoinWorkerThreadFactory.class,
                            Thread.UncaughtExceptionHandler.class,
                            boolean.class
                    ).invoke(null, 2, ForkJoinPool.defaultForkJoinWorkerThreadFactory, null, true);

                    assertInstanceOf(dev.rewind.rt.RewindForkJoinPool.class, pool0);
                    assertInstanceOf(dev.rewind.rt.RewindForkJoinPool.class, pool1);
                    assertInstanceOf(dev.rewind.rt.RewindForkJoinPool.class, pool4);

                    AtomicReference<Thread> workerRef = new AtomicReference<>();
                    ForkJoinTask<String> f = pool1.submit(() -> {
                        workerRef.set(Thread.currentThread());
                        return "pool1-ok";
                    });
                    assertEquals("pool1-ok", RewindHooks.futureGet(f));
                    assertInstanceOf(RewindThread.class, workerRef.get());

                    assertEquals("pool0-ok", RewindHooks.futureGet(pool0.submit(() -> "pool0-ok")));
                    assertEquals("pool4-ok", RewindHooks.futureGet(pool4.submit(() -> "pool4-ok")));

                    pool0.shutdown();
                    pool1.shutdown();
                    pool4.shutdown();
                    assertTrue(pool0.awaitTermination(2, TimeUnit.SECONDS));
                    assertTrue(pool1.awaitTermination(2, TimeUnit.SECONDS));
                    assertTrue(pool4.awaitTermination(2, TimeUnit.SECONDS));
                }
            } catch (Throwable t) {
                err = t;
                throw t;
            } finally {
                RewindScheduler.SessionResult res = sched.endSession(err);
                if (err == null) {
                    assertEquals("pass", res.status,
                            () -> "Session " + sIdx + " failed: "
                                    + (res.failure != null ? res.failure.kind + " " + res.failure.message + " at " + res.failure.locFunction : res.status));
                }
            }
        }
    }

    @Test
    void completableFutureDelayedExecutorRewritesToCooperativeSessionExecutor(@TempDir Path dir) throws Exception {
        byte[] raw = buildDelayedExecutorSampleBytes();
        byte[] transformed = new RewindClassTransformer().transform(
                null,
                HardeningAgentTest.class.getClassLoader(),
                "sample/DelayedExecSample",
                null,
                null,
                raw
        );
        assertNotNull(transformed);
        Class<?> cls = defineClass("sample.DelayedExecSample", transformed, HardeningAgentTest.class.getClassLoader());

        // Outside session: delegates to CompletableFuture.delayedExecutor
        Executor inactive = (Executor) cls.getMethod("delayed2", long.class, TimeUnit.class)
                .invoke(null, 1L, TimeUnit.MILLISECONDS);
        CompletableFuture<String> inactiveCf = new CompletableFuture<>();
        inactive.execute(() -> inactiveCf.complete("inactive-done"));
        assertEquals("inactive-done", inactiveCf.get(5, TimeUnit.SECONDS));

        // Active session: schedules cooperatively on RewindExecutor without CompletableFutureDelayScheduler
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("delayed-executor");
        cfg.seed = 101L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            long startNs = sched.nanoTime();
            Executor ex2 = (Executor) cls.getMethod("delayed2", long.class, TimeUnit.class)
                    .invoke(null, 10L, TimeUnit.MILLISECONDS);
            RewindCountDownLatch done2 = new RewindCountDownLatch(1);
            AtomicReference<Thread> thread2 = new AtomicReference<>();
            ex2.execute(() -> {
                thread2.set(Thread.currentThread());
                done2.countDown();
            });
            done2.await();
            long elapsed2 = sched.nanoTime() - startNs;
            assertInstanceOf(RewindThread.class, thread2.get());
            assertFalse(thread2.get().getName().contains("CompletableFutureDelayScheduler"));
            assertTrue(elapsed2 >= 10_000_000L, "Expected >= 10ms virtual delay, got " + elapsed2);

            List<String> targetLog = new ArrayList<>();
            Executor targetExec = r -> {
                targetLog.add("dispatched:" + (Thread.currentThread() instanceof RewindThread));
                r.run();
            };
            Executor ex3 = (Executor) cls.getMethod("delayed3", long.class, TimeUnit.class, Executor.class)
                    .invoke(null, 15L, TimeUnit.MILLISECONDS, targetExec);
            RewindCountDownLatch done3 = new RewindCountDownLatch(1);
            long before3 = sched.nanoTime();
            ex3.execute(() -> {
                targetLog.add("ran:" + (Thread.currentThread() instanceof RewindThread));
                done3.countDown();
            });
            done3.await();
            long elapsed3 = sched.nanoTime() - before3;
            assertTrue(elapsed3 >= 15_000_000L, "Expected >= 15ms virtual delay, got " + elapsed3);
            assertEquals(List.of("dispatched:true", "ran:true"), targetLog);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    private static byte[] buildForkJoinSampleBytes() {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, "sample/ForkJoinSample", null, "java/lang/Object", null);

        MethodVisitor mv0 = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "commonPool", "()Ljava/util/concurrent/ForkJoinPool;", null, null);
        mv0.visitCode();
        mv0.visitMethodInsn(Opcodes.INVOKESTATIC, "java/util/concurrent/ForkJoinPool",
                "commonPool", "()Ljava/util/concurrent/ForkJoinPool;", false);
        mv0.visitInsn(Opcodes.ARETURN);
        mv0.visitMaxs(1, 0);
        mv0.visitEnd();

        MethodVisitor mv1 = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "newDefault", "()Ljava/util/concurrent/ForkJoinPool;", null, null);
        mv1.visitCode();
        mv1.visitTypeInsn(Opcodes.NEW, "java/util/concurrent/ForkJoinPool");
        mv1.visitInsn(Opcodes.DUP);
        mv1.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/util/concurrent/ForkJoinPool", "<init>", "()V", false);
        mv1.visitInsn(Opcodes.ARETURN);
        mv1.visitMaxs(2, 0);
        mv1.visitEnd();

        MethodVisitor mv2 = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "newParallel", "(I)Ljava/util/concurrent/ForkJoinPool;", null, null);
        mv2.visitCode();
        mv2.visitTypeInsn(Opcodes.NEW, "java/util/concurrent/ForkJoinPool");
        mv2.visitInsn(Opcodes.DUP);
        mv2.visitVarInsn(Opcodes.ILOAD, 0);
        mv2.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/util/concurrent/ForkJoinPool", "<init>", "(I)V", false);
        mv2.visitInsn(Opcodes.ARETURN);
        mv2.visitMaxs(3, 1);
        mv2.visitEnd();

        MethodVisitor mv3 = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "newCustom",
                "(ILjava/util/concurrent/ForkJoinPool$ForkJoinWorkerThreadFactory;Ljava/lang/Thread$UncaughtExceptionHandler;Z)Ljava/util/concurrent/ForkJoinPool;",
                null, null);
        mv3.visitCode();
        mv3.visitTypeInsn(Opcodes.NEW, "java/util/concurrent/ForkJoinPool");
        mv3.visitInsn(Opcodes.DUP);
        mv3.visitVarInsn(Opcodes.ILOAD, 0);
        mv3.visitVarInsn(Opcodes.ALOAD, 1);
        mv3.visitVarInsn(Opcodes.ALOAD, 2);
        mv3.visitVarInsn(Opcodes.ILOAD, 3);
        mv3.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/util/concurrent/ForkJoinPool", "<init>",
                "(ILjava/util/concurrent/ForkJoinPool$ForkJoinWorkerThreadFactory;Ljava/lang/Thread$UncaughtExceptionHandler;Z)V", false);
        mv3.visitInsn(Opcodes.ARETURN);
        mv3.visitMaxs(6, 4);
        mv3.visitEnd();

        cw.visitEnd();
        return cw.toByteArray();
    }

    private static byte[] buildDelayedExecutorSampleBytes() {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, "sample/DelayedExecSample", null, "java/lang/Object", null);

        MethodVisitor mv1 = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "delayed2", "(JLjava/util/concurrent/TimeUnit;)Ljava/util/concurrent/Executor;", null, null);
        mv1.visitCode();
        mv1.visitVarInsn(Opcodes.LLOAD, 0);
        mv1.visitVarInsn(Opcodes.ALOAD, 2);
        mv1.visitMethodInsn(Opcodes.INVOKESTATIC, "java/util/concurrent/CompletableFuture",
                "delayedExecutor", "(JLjava/util/concurrent/TimeUnit;)Ljava/util/concurrent/Executor;", false);
        mv1.visitInsn(Opcodes.ARETURN);
        mv1.visitMaxs(3, 3);
        mv1.visitEnd();

        MethodVisitor mv2 = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "delayed3",
                "(JLjava/util/concurrent/TimeUnit;Ljava/util/concurrent/Executor;)Ljava/util/concurrent/Executor;",
                null, null);
        mv2.visitCode();
        mv2.visitVarInsn(Opcodes.LLOAD, 0);
        mv2.visitVarInsn(Opcodes.ALOAD, 2);
        mv2.visitVarInsn(Opcodes.ALOAD, 3);
        mv2.visitMethodInsn(Opcodes.INVOKESTATIC, "java/util/concurrent/CompletableFuture",
                "delayedExecutor",
                "(JLjava/util/concurrent/TimeUnit;Ljava/util/concurrent/Executor;)Ljava/util/concurrent/Executor;",
                false);
        mv2.visitInsn(Opcodes.ARETURN);
        mv2.visitMaxs(4, 4);
        mv2.visitEnd();

        cw.visitEnd();
        return cw.toByteArray();
    }

    private static List<String> collectHookCalls(byte[] classBytes) {
        List<String> calls = new ArrayList<>();
        new ClassReader(classBytes).accept(new ClassVisitor(Opcodes.ASM9) {
            @Override
            public MethodVisitor visitMethod(int access, String name, String descriptor, String signature, String[] exceptions) {
                if (!"exercise".equals(name)) return null;
                return new MethodVisitor(Opcodes.ASM9) {
                    final List<String> ldcStrings = new ArrayList<>();

                    @Override
                    public void visitLdcInsn(Object value) {
                        if (value instanceof String) {
                            ldcStrings.add((String) value);
                        }
                    }

                    @Override
                    public void visitMethodInsn(int opcode, String owner, String mName, String desc, boolean isInterface) {
                        if ("dev/rewind/rt/RewindHooks".equals(owner)) {
                            if ("onFieldAccess".equals(mName) && ldcStrings.size() >= 2) {
                                // Arguments pushed before onFieldAccess: owner, name, isWrite, sourceFile, line
                                String fieldName = ldcStrings.get(ldcStrings.size() - 2);
                                calls.add("onFieldAccess:" + fieldName);
                            } else {
                                calls.add(mName);
                            }
                        }
                    }
                };
            }
        }, 0);
        return calls;
    }

    private static void emitMethodRef(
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

    private static Class<?> defineClass(String binaryName, byte[] bytes, ClassLoader parent) throws Exception {
        ClassLoader cl = new ClassLoader(parent) {
            @Override
            protected Class<?> findClass(String name) throws ClassNotFoundException {
                if (name.equals(binaryName)) {
                    return defineClass(name, bytes, 0, bytes.length);
                }
                throw new ClassNotFoundException(name);
            }
        };
        return cl.loadClass(binaryName);
    }
}
