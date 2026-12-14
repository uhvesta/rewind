package dev.rewind.agent;

import dev.rewind.rt.RewindCountDownLatch;
import dev.rewind.rt.RewindDate;
import dev.rewind.rt.RewindDelayQueue;
import dev.rewind.rt.RewindExchanger;
import dev.rewind.rt.RewindExecutor;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindLinkedBlockingDeque;
import dev.rewind.rt.RewindPhaser;
import dev.rewind.rt.RewindPipedInputStream;
import dev.rewind.rt.RewindPipedOutputStream;
import dev.rewind.rt.RewindPriorityBlockingQueue;
import dev.rewind.rt.RewindReentrantReadWriteLock;
import dev.rewind.rt.RewindScheduledThreadPoolExecutor;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindStampedLock;
import dev.rewind.rt.RewindThread;
import dev.rewind.rt.RewindThreadPoolExecutor;
import dev.rewind.rt.RewindTimer;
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

import java.io.ByteArrayInputStream;
import java.io.InputStream;
import java.io.PipedInputStream;
import java.io.PipedOutputStream;
import java.lang.ref.Cleaner;
import java.lang.ref.Reference;
import java.lang.ref.ReferenceQueue;
import java.lang.ref.WeakReference;
import java.lang.reflect.Method;
import java.nio.file.Path;
import java.time.Clock;
import java.time.Instant;
import java.time.LocalDate;
import java.time.LocalDateTime;
import java.time.OffsetDateTime;
import java.time.ZoneId;
import java.time.ZoneOffset;
import java.time.ZonedDateTime;
import java.util.ArrayList;
import java.util.Calendar;
import java.util.Date;
import java.util.List;
import java.util.Locale;
import java.util.TimeZone;
import java.util.concurrent.Callable;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.DelayQueue;
import java.util.concurrent.Executor;
import java.util.concurrent.ExecutorCompletionService;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.ForkJoinPool;
import java.util.concurrent.ForkJoinTask;
import java.util.concurrent.Future;
import java.util.concurrent.FutureTask;
import java.util.concurrent.LinkedBlockingDeque;
import java.util.concurrent.Phaser;
import java.util.concurrent.RecursiveTask;
import java.util.concurrent.ScheduledExecutorService;
import java.util.concurrent.SubmissionPublisher;
import java.util.concurrent.ThreadFactory;
import java.util.concurrent.ThreadPoolExecutor;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.Exchanger;
import java.util.concurrent.Flow;
import java.util.concurrent.locks.ReentrantReadWriteLock;
import java.util.concurrent.locks.StampedLock;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicReference;
import java.util.function.IntFunction;
import java.util.function.IntSupplier;
import java.util.function.LongFunction;
import java.util.function.ToIntFunction;
import java.util.function.ToLongFunction;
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
            assertEquals(1_770_000_000_000L, baseMs);

            Instant t0 = (Instant) sample.getMethod("directInstantNow").invoke(null);
            Clock utc = (Clock) sample.getMethod("directSystemUTC").invoke(null);
            Clock def = (Clock) sample.getMethod("directSystemDefault").invoke(null);
            ZoneId nyZone = ZoneId.of("America/New_York");
            Clock ny = (Clock) sample.getMethod("directSystemZone", ZoneId.class).invoke(null, nyZone);

            assertEquals(baseMs, t0.toEpochMilli());
            assertEquals(baseMs, utc.millis());
            assertEquals(baseMs, staticUtcClock.millis());
            Instant utcInst = utc.instant();
            assertEquals(t0.plusNanos(1_000L), utcInst);
            assertEquals(ZoneOffset.UTC, utc.getZone());
            assertEquals(ZoneId.of("UTC"), def.getZone());
            assertEquals(nyZone, ny.getZone());
            Instant nyInst = ny.instant();
            assertEquals(utcInst.plusNanos(1_000L), nyInst);

            // Advance virtual time via cooperative sleep
            RewindHooks.threadSleep(25L, "HardeningAgentTest.java", 99);
            Instant t1 = (Instant) sample.getMethod("directInstantNow").invoke(null);
            assertTrue(t1.toEpochMilli() >= baseMs + 25L);
            Instant staticUtcInst = staticUtcClock.instant();
            assertEquals(t1.plusNanos(1_000L), staticUtcInst);

            // Method references
            @SuppressWarnings("unchecked")
            Supplier<Instant> instantRef = (Supplier<Instant>) sample.getMethod("instantNowRef").invoke(null);
            @SuppressWarnings("unchecked")
            Supplier<Clock> utcRef = (Supplier<Clock>) sample.getMethod("systemUtcRef").invoke(null);
            @SuppressWarnings("unchecked")
            Supplier<Clock> defRef = (Supplier<Clock>) sample.getMethod("systemDefaultRef").invoke(null);
            @SuppressWarnings("unchecked")
            Function<ZoneId, Clock> zoneRef = (Function<ZoneId, Clock>) sample.getMethod("systemZoneRef").invoke(null);

            Instant refInst = instantRef.get();
            assertEquals(staticUtcInst.plusNanos(1_000L), refInst);
            Instant utcRefInst = utcRef.get().instant();
            assertEquals(refInst.plusNanos(1_000L), utcRefInst);
            Instant defRefInst = defRef.get().instant();
            assertEquals(utcRefInst.plusNanos(1_000L), defRefInst);
            assertEquals(nyZone, zoneRef.apply(nyZone).getZone());
            assertEquals(defRefInst.plusNanos(1_000L), zoneRef.apply(nyZone).instant());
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
            // F-JVMSEM-03: enter is monitorEnterRef (returns the reference the real MONITORENTER locks).
            assertTrue(syncHooks.contains("monitorEnterRef"));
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
        // F-FRAME-11: a junit-mode target that executes zero tests is reported, never a silent pass.
        assertThrows(RewindRunner.NoTestsExecutedException.class,
                () -> RewindRunner.runTarget(EmptyTarget.class.getName(), "junit"));
        RewindRunner.NoTestsExecutedException auto = assertThrows(RewindRunner.NoTestsExecutedException.class,
                () -> RewindRunner.runTarget(EmptyTarget.class.getName(), "auto"));
        assertTrue(auto.getMessage().contains("No main(String[]) or @Test methods in"), auto.getMessage());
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
                                // Arguments pushed before onFieldAccess: owner, name[, descriptor, ownerCanonical], isWrite, isVolatile, sourceFile, line
                                int backOffset = desc.contains("Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;ZZZ")
                                        ? 3
                                        : 2;
                                if (ldcStrings.size() >= backOffset) {
                                    String fieldName = ldcStrings.get(ldcStrings.size() - backOffset);
                                    calls.add("onFieldAccess:" + fieldName);
                                }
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

    @Test
    void threadGetIdAndThreadIdReturnDeterministicSessionIds(@TempDir Path dir) throws Exception {
        String binName = "dev.rewind.testgen.ThreadIdSample";
        String intName = binName.replace('.', '/');
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC | Opcodes.ACC_FINAL, intName, null, "java/lang/Object", null);

        // directGetId(Thread t) -> long
        MethodVisitor mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "directGetId", "(Ljava/lang/Thread;)J", null, null);
        mv.visitCode();
        mv.visitVarInsn(Opcodes.ALOAD, 0);
        mv.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/Thread", "getId", "()J", false);
        mv.visitInsn(Opcodes.LRETURN);
        mv.visitMaxs(2, 1);
        mv.visitEnd();

        // directThreadId(Thread t) -> long (Java 19+ Thread.threadId() bytecode call)
        mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "directThreadId", "(Ljava/lang/Thread;)J", null, null);
        mv.visitCode();
        mv.visitVarInsn(Opcodes.ALOAD, 0);
        mv.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/Thread", "threadId", "()J", false);
        mv.visitInsn(Opcodes.LRETURN);
        mv.visitMaxs(2, 1);
        mv.visitEnd();

        // getIdRef() -> ToLongFunction<Thread>
        emitMethodRef(cw, "getIdRef", "()Ljava/util/function/ToLongFunction;", "applyAsLong",
                "()Ljava/util/function/ToLongFunction;",
                Type.getMethodType("(Ljava/lang/Object;)J"),
                new Handle(Opcodes.H_INVOKEVIRTUAL, "java/lang/Thread", "getId", "()J", false),
                Type.getMethodType("(Ljava/lang/Thread;)J"));

        // threadIdRef() -> ToLongFunction<Thread>
        emitMethodRef(cw, "threadIdRef", "()Ljava/util/function/ToLongFunction;", "applyAsLong",
                "()Ljava/util/function/ToLongFunction;",
                Type.getMethodType("(Ljava/lang/Object;)J"),
                new Handle(Opcodes.H_INVOKEVIRTUAL, "java/lang/Thread", "threadId", "()J", false),
                Type.getMethodType("(Ljava/lang/Thread;)J"));

        // rewindThreadGetIdRef() -> ToLongFunction<RewindThread>
        emitMethodRef(cw, "rewindThreadGetIdRef", "()Ljava/util/function/ToLongFunction;", "applyAsLong",
                "()Ljava/util/function/ToLongFunction;",
                Type.getMethodType("(Ljava/lang/Object;)J"),
                new Handle(Opcodes.H_INVOKEVIRTUAL, "dev/rewind/rt/RewindThread", "getId", "()J", false),
                Type.getMethodType("(Ldev/rewind/rt/RewindThread;)J"));

        cw.visitEnd();
        byte[] transformed = new RewindClassTransformer().transform(
                null, HardeningAgentTest.class.getClassLoader(), intName, null, null, cw.toByteArray());
        Class<?> sample = defineClass(binName, transformed, HardeningAgentTest.class.getClassLoader());

        Method directGetId = sample.getMethod("directGetId", Thread.class);
        Method directThreadId = sample.getMethod("directThreadId", Thread.class);
        @SuppressWarnings("unchecked")
        ToLongFunction<Thread> getIdRef = (ToLongFunction<Thread>) sample.getMethod("getIdRef").invoke(null);
        @SuppressWarnings("unchecked")
        ToLongFunction<Thread> threadIdRef = (ToLongFunction<Thread>) sample.getMethod("threadIdRef").invoke(null);
        @SuppressWarnings("unchecked")
        ToLongFunction<RewindThread> rtRef = (ToLongFunction<RewindThread>) sample.getMethod("rewindThreadGetIdRef").invoke(null);

        // Inactive: returns real JVM Thread.getId()
        Thread main = Thread.currentThread();
        assertEquals(main.getId(), (long) directGetId.invoke(null, main));
        assertEquals(main.getId(), (long) directThreadId.invoke(null, main));
        assertEquals(main.getId(), getIdRef.applyAsLong(main));
        assertEquals(main.getId(), threadIdRef.applyAsLong(main));

        // Active: deterministic session-scoped IDs (1000 + st.id) across independent sessions
        long[] run1ChildIds = new long[2];
        long[] run2ChildIds = new long[2];
        for (int run = 0; run < 2; run++) {
            // Allocate extra OS threads before session 2 so raw JVM thread IDs differ!
            if (run == 1) {
                new Thread(() -> {}).getId();
                new Thread(() -> {}).getId();
            }
            RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
            cfg.runDir = dir.resolve("tid-run-" + run);
            cfg.seed = 42L;
            RewindScheduler sched = RewindScheduler.startSession(cfg);
            Throwable err = null;
            try {
                assertEquals(1000L, (long) directGetId.invoke(null, main));
                assertEquals(1000L, (long) directThreadId.invoke(null, main));
                assertEquals(1000L, getIdRef.applyAsLong(main));
                assertEquals(1000L, threadIdRef.applyAsLong(main));

                long[] targetArr = (run == 0) ? run1ChildIds : run2ChildIds;
                RewindThread t1 = new RewindThread(() -> {
                    try {
                        targetArr[0] = (long) directThreadId.invoke(null, Thread.currentThread());
                    } catch (Exception e) {
                        throw new RuntimeException(e);
                    }
                });
                RewindThread t2 = new RewindThread(() -> {
                    targetArr[1] = rtRef.applyAsLong((RewindThread) Thread.currentThread());
                });
                t1.start();
                t2.start();
                assertEquals(1001L, (long) directGetId.invoke(null, t1));
                assertEquals(1002L, (long) directGetId.invoke(null, t2));
                assertEquals(1002L, rtRef.applyAsLong(t2));
                RewindHooks.threadJoin(t1, "HardeningAgentTest.java", 1);
                RewindHooks.threadJoin(t2, "HardeningAgentTest.java", 2);
                assertEquals(1001L, targetArr[0]);
                assertEquals(1002L, targetArr[1]);
            } catch (Throwable t) {
                err = t;
                throw t;
            } finally {
                assertEquals("pass", sched.endSession(err).status);
            }
        }
        assertEquals(run1ChildIds[0], run2ChildIds[0]);
        assertEquals(run1ChildIds[1], run2ChildIds[1]);
    }

    public interface HashableIface {
        int hashCode();
    }

    public static class PlainHashTarget implements HashableIface {
    }

    public static class CustomHashTarget {
        @Override
        public int hashCode() {
            return 123456;
        }
    }

    @Test
    void objectHashCodeMatchesIdentityHashCodeForDefaultHashCodeClassesAndAvoidsSuperRecursion(@TempDir Path dir)
            throws Exception {
        String binName = "dev.rewind.testgen.HashCodeSample";
        String intName = binName.replace('.', '/');
        String ifaceInt = HashableIface.class.getName().replace('.', '/');
        String plainInt = PlainHashTarget.class.getName().replace('.', '/');
        String customInt = CustomHashTarget.class.getName().replace('.', '/');

        // Generate a subclass in the same classloader calling INVOKESPECIAL java/lang/Object.hashCode()I
        String superCallerBin = "dev.rewind.testgen.SuperHashCaller";
        String superCallerInt = superCallerBin.replace('.', '/');
        ClassWriter scw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        scw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, superCallerInt, null, "java/lang/Object", null);
        MethodVisitor scInit = scw.visitMethod(Opcodes.ACC_PUBLIC, "<init>", "()V", null, null);
        scInit.visitCode();
        scInit.visitVarInsn(Opcodes.ALOAD, 0);
        scInit.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/Object", "<init>", "()V", false);
        scInit.visitInsn(Opcodes.RETURN);
        scInit.visitMaxs(1, 1);
        scInit.visitEnd();

        MethodVisitor scHash = scw.visitMethod(Opcodes.ACC_PUBLIC, "hashCode", "()I", null, null);
        scHash.visitCode();
        scHash.visitVarInsn(Opcodes.ALOAD, 0);
        scHash.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/Object", "hashCode", "()I", false);
        scHash.visitInsn(Opcodes.IRETURN);
        scHash.visitMaxs(1, 1);
        scHash.visitEnd();
        scw.visitEnd();

        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC | Opcodes.ACC_FINAL, intName, null, "java/lang/Object", null);

        MethodVisitor mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "callObjectHash", "(Ljava/lang/Object;)I", null, null);
        mv.visitCode();
        mv.visitVarInsn(Opcodes.ALOAD, 0);
        mv.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/Object", "hashCode", "()I", false);
        mv.visitInsn(Opcodes.IRETURN);
        mv.visitMaxs(1, 1);
        mv.visitEnd();

        mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "callPlainHash", "(L" + plainInt + ";)I", null, null);
        mv.visitCode();
        mv.visitVarInsn(Opcodes.ALOAD, 0);
        mv.visitMethodInsn(Opcodes.INVOKEVIRTUAL, plainInt, "hashCode", "()I", false);
        mv.visitInsn(Opcodes.IRETURN);
        mv.visitMaxs(1, 1);
        mv.visitEnd();

        mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "callIfaceHash", "(L" + ifaceInt + ";)I", null, null);
        mv.visitCode();
        mv.visitVarInsn(Opcodes.ALOAD, 0);
        mv.visitMethodInsn(Opcodes.INVOKEINTERFACE, ifaceInt, "hashCode", "()I", true);
        mv.visitInsn(Opcodes.IRETURN);
        mv.visitMaxs(1, 1);
        mv.visitEnd();

        mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "callCustomHash", "(L" + customInt + ";)I", null, null);
        mv.visitCode();
        mv.visitVarInsn(Opcodes.ALOAD, 0);
        mv.visitMethodInsn(Opcodes.INVOKEVIRTUAL, customInt, "hashCode", "()I", false);
        mv.visitInsn(Opcodes.IRETURN);
        mv.visitMaxs(1, 1);
        mv.visitEnd();

        mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "callIdentityHash", "(Ljava/lang/Object;)I", null, null);
        mv.visitCode();
        mv.visitVarInsn(Opcodes.ALOAD, 0);
        mv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/lang/System", "identityHashCode", "(Ljava/lang/Object;)I", false);
        mv.visitInsn(Opcodes.IRETURN);
        mv.visitMaxs(1, 1);
        mv.visitEnd();

        emitMethodRef(cw, "objectHashRef", "()Ljava/util/function/ToIntFunction;", "applyAsInt",
                "()Ljava/util/function/ToIntFunction;",
                Type.getMethodType("(Ljava/lang/Object;)I"),
                new Handle(Opcodes.H_INVOKEVIRTUAL, "java/lang/Object", "hashCode", "()I", false),
                Type.getMethodType("(Ljava/lang/Object;)I"));

        mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "boundHashRef", "(Ljava/lang/Object;)Ljava/util/function/IntSupplier;", null, null);
        mv.visitCode();
        mv.visitVarInsn(Opcodes.ALOAD, 0);
        mv.visitInvokeDynamicInsn("getAsInt", "(Ljava/lang/Object;)Ljava/util/function/IntSupplier;", LMF_HANDLE,
                Type.getMethodType("()I"),
                new Handle(Opcodes.H_INVOKEVIRTUAL, "java/lang/Object", "hashCode", "()I", false),
                Type.getMethodType("()I"));
        mv.visitInsn(Opcodes.ARETURN);
        mv.visitMaxs(1, 1);
        mv.visitEnd();

        cw.visitEnd();
        RewindClassTransformer transformer = new RewindClassTransformer();
        byte[] tSample = transformer.transform(null, HardeningAgentTest.class.getClassLoader(), intName, null, null, cw.toByteArray());
        byte[] tSuperCaller = transformer.transform(null, HardeningAgentTest.class.getClassLoader(), superCallerInt, null, null, scw.toByteArray());
        ClassLoader cl = new ClassLoader(HardeningAgentTest.class.getClassLoader()) {
            @Override
            protected Class<?> findClass(String name) throws ClassNotFoundException {
                if (name.equals(binName)) return defineClass(name, tSample, 0, tSample.length);
                if (name.equals(superCallerBin)) return defineClass(name, tSuperCaller, 0, tSuperCaller.length);
                throw new ClassNotFoundException(name);
            }
        };
        Class<?> sample = cl.loadClass(binName);
        Class<?> superCallerCls = cl.loadClass(superCallerBin);

        Method callObjectHash = sample.getMethod("callObjectHash", Object.class);
        Method callPlainHash = sample.getMethod("callPlainHash", PlainHashTarget.class);
        Method callIfaceHash = sample.getMethod("callIfaceHash", HashableIface.class);
        Method callCustomHash = sample.getMethod("callCustomHash", CustomHashTarget.class);
        Method callIdentityHash = sample.getMethod("callIdentityHash", Object.class);
        @SuppressWarnings("unchecked")
        ToIntFunction<Object> hashRef = (ToIntFunction<Object>) sample.getMethod("objectHashRef").invoke(null);

        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("hash-session");
        cfg.seed = 99L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            Object obj = new Object();
            PlainHashTarget plain = new PlainHashTarget();
            CustomHashTarget custom = new CustomHashTarget();
            Object superCaller = superCallerCls.getConstructor().newInstance();

            int objId = (int) callIdentityHash.invoke(null, obj);
            assertEquals(objId, (int) callObjectHash.invoke(null, obj));
            assertEquals(objId, hashRef.applyAsInt(obj));
            assertEquals(objId, ((IntSupplier) sample.getMethod("boundHashRef", Object.class).invoke(null, obj)).getAsInt());

            int plainId = (int) callIdentityHash.invoke(null, plain);
            assertEquals(plainId, (int) callObjectHash.invoke(null, plain));
            assertEquals(plainId, (int) callPlainHash.invoke(null, plain));
            assertEquals(plainId, (int) callIfaceHash.invoke(null, plain));

            // Custom hashCode() override is preserved
            assertEquals(123456, (int) callCustomHash.invoke(null, custom));
            assertEquals(123456, (int) callObjectHash.invoke(null, custom));

            // super.hashCode() (INVOKESPECIAL java/lang/Object.hashCode()I) does not recurse and matches identityHashCode
            int scId = (int) callIdentityHash.invoke(null, superCaller);
            assertEquals(scId, (int) callObjectHash.invoke(null, superCaller));
            assertEquals(scId, superCaller.hashCode());
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    @Test
    void linkedBlockingDequeIsRewrittenToRewindLinkedBlockingDequeAndSupportsLambdas(@TempDir Path dir)
            throws Exception {
        String binName = "dev.rewind.testgen.DequeSample";
        String intName = binName.replace('.', '/');
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC | Opcodes.ACC_FINAL, intName, null, "java/lang/Object", null);

        MethodVisitor mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "createBounded",
                "(I)Ljava/util/concurrent/LinkedBlockingDeque;", null, null);
        mv.visitCode();
        mv.visitTypeInsn(Opcodes.NEW, "java/util/concurrent/LinkedBlockingDeque");
        mv.visitInsn(Opcodes.DUP);
        mv.visitVarInsn(Opcodes.ILOAD, 0);
        mv.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/util/concurrent/LinkedBlockingDeque", "<init>", "(I)V", false);
        mv.visitInsn(Opcodes.ARETURN);
        mv.visitMaxs(3, 1);
        mv.visitEnd();

        emitMethodRef(cw, "dequeSupplier", "()Ljava/util/function/Supplier;", "get",
                "()Ljava/util/function/Supplier;",
                Type.getMethodType("()Ljava/lang/Object;"),
                new Handle(Opcodes.H_NEWINVOKESPECIAL, "java/util/concurrent/LinkedBlockingDeque", "<init>", "()V", false),
                Type.getMethodType("()Ljava/util/concurrent/LinkedBlockingDeque;"));

        cw.visitEnd();
        byte[] transformed = new RewindClassTransformer().transform(
                null, HardeningAgentTest.class.getClassLoader(), intName, null, null, cw.toByteArray());
        Class<?> sample = defineClass(binName, transformed, HardeningAgentTest.class.getClassLoader());

        LinkedBlockingDeque<?> bounded = (LinkedBlockingDeque<?>) sample.getMethod("createBounded", int.class).invoke(null, 1);
        assertTrue(bounded instanceof RewindLinkedBlockingDeque);
        @SuppressWarnings("unchecked")
        Supplier<LinkedBlockingDeque<String>> supplier = (Supplier<LinkedBlockingDeque<String>>) sample.getMethod("dequeSupplier").invoke(null);
        assertTrue(supplier.get() instanceof RewindLinkedBlockingDeque);
    }

    @Test
    void classFileV14StaticSynchronizedUsesClassForMonitorWithoutVerifyError(@TempDir Path dir) throws Exception {
        String binName = "dev.rewind.testgen.LegacyV14Sync";
        String intName = binName.replace('.', '/');
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_MAXS);
        cw.visit(Opcodes.V1_4, Opcodes.ACC_PUBLIC, intName, null, "java/lang/Object", null);

        MethodVisitor mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC | Opcodes.ACC_SYNCHRONIZED,
                "syncAdd", "(I)I", null, null);
        mv.visitCode();
        mv.visitVarInsn(Opcodes.ILOAD, 0);
        mv.visitInsn(Opcodes.ICONST_1);
        mv.visitInsn(Opcodes.IADD);
        mv.visitInsn(Opcodes.IRETURN);
        mv.visitMaxs(2, 1);
        mv.visitEnd();

        mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC | Opcodes.ACC_SYNCHRONIZED,
                "syncThrow", "()V", null, null);
        mv.visitCode();
        mv.visitTypeInsn(Opcodes.NEW, "java/lang/IllegalStateException");
        mv.visitInsn(Opcodes.DUP);
        mv.visitLdcInsn("boom");
        mv.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/IllegalStateException", "<init>", "(Ljava/lang/String;)V", false);
        mv.visitInsn(Opcodes.ATHROW);
        mv.visitMaxs(3, 0);
        mv.visitEnd();

        cw.visitEnd();
        byte[] transformed = new RewindClassTransformer().transform(
                null, HardeningAgentTest.class.getClassLoader(), intName, null, null, cw.toByteArray());
        // Force verification by loading + linking via Class.forName(name, true, cl)
        ClassLoader cl = new ClassLoader(HardeningAgentTest.class.getClassLoader()) {
            @Override
            protected Class<?> findClass(String name) throws ClassNotFoundException {
                if (name.equals(binName)) {
                    return defineClass(name, transformed, 0, transformed.length);
                }
                throw new ClassNotFoundException(name);
            }
        };
        Class<?> legacyCls = Class.forName(binName, true, cl);
        assertEquals(String.class, RewindHooks.classForMonitor("java/lang/String"));
        ClassLoader prevTccl = Thread.currentThread().getContextClassLoader();
        try {
            Thread.currentThread().setContextClassLoader(cl);
            assertEquals(legacyCls, RewindHooks.classForMonitor(intName));
        } finally {
            Thread.currentThread().setContextClassLoader(prevTccl);
        }
        assertEquals(intName, RewindHooks.classForMonitor(intName));
        assertEquals("nonexistent/MissingClass", RewindHooks.classForMonitor("nonexistent/MissingClass"));

        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("v14-sync");
        cfg.seed = 11L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            assertEquals(42, (int) legacyCls.getMethod("syncAdd", int.class).invoke(null, 41));
            try {
                legacyCls.getMethod("syncThrow").invoke(null);
            } catch (java.lang.reflect.InvocationTargetException ite) {
                assertTrue(ite.getCause() instanceof IllegalStateException);
            }
            // Monitor must be cleanly exited even after exception so subsequent call succeeds without deadlock
            assertEquals(10, (int) legacyCls.getMethod("syncAdd", int.class).invoke(null, 9));
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    @Test
    void delayQueueAndReentrantReadWriteLockAreRewrittenIncludingLambdas() throws Exception {
        String binName = "dev.rewind.testgen.DelayAndRwSample";
        String intName = binName.replace('.', '/');

        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, intName, null, "java/lang/Object", null);

        MethodVisitor mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "newDelayQueue", "()Ljava/util/concurrent/DelayQueue;", null, null);
        mv.visitCode();
        mv.visitTypeInsn(Opcodes.NEW, "java/util/concurrent/DelayQueue");
        mv.visitInsn(Opcodes.DUP);
        mv.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/util/concurrent/DelayQueue", "<init>", "()V", false);
        mv.visitInsn(Opcodes.ARETURN);
        mv.visitMaxs(2, 0);
        mv.visitEnd();

        emitMethodRef(cw, "delayQueueSupplier", "()Ljava/util/function/Supplier;", "get", "()Ljava/util/function/Supplier;",
                Type.getMethodType("()Ljava/lang/Object;"),
                new Handle(Opcodes.H_NEWINVOKESPECIAL, "java/util/concurrent/DelayQueue", "<init>", "()V", false),
                Type.getMethodType("()Ljava/util/concurrent/DelayQueue;"));

        mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "newRwLock", "(Z)Ljava/util/concurrent/locks/ReentrantReadWriteLock;", null, null);
        mv.visitCode();
        mv.visitTypeInsn(Opcodes.NEW, "java/util/concurrent/locks/ReentrantReadWriteLock");
        mv.visitInsn(Opcodes.DUP);
        mv.visitVarInsn(Opcodes.ILOAD, 0);
        mv.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/util/concurrent/locks/ReentrantReadWriteLock", "<init>", "(Z)V", false);
        mv.visitInsn(Opcodes.ARETURN);
        mv.visitMaxs(3, 1);
        mv.visitEnd();

        emitMethodRef(cw, "rwLockSupplier", "()Ljava/util/function/Supplier;", "get", "()Ljava/util/function/Supplier;",
                Type.getMethodType("()Ljava/lang/Object;"),
                new Handle(Opcodes.H_NEWINVOKESPECIAL, "java/util/concurrent/locks/ReentrantReadWriteLock", "<init>", "()V", false),
                Type.getMethodType("()Ljava/util/concurrent/locks/ReentrantReadWriteLock;"));

        cw.visitEnd();
        byte[] transformed = new RewindClassTransformer().transform(
                null, HardeningAgentTest.class.getClassLoader(), intName, null, null, cw.toByteArray());
        assertNotNull(transformed);
        Class<?> sample = defineClass(binName, transformed, HardeningAgentTest.class.getClassLoader());

        assertInstanceOf(RewindDelayQueue.class, (DelayQueue<?>) sample.getMethod("newDelayQueue").invoke(null));
        @SuppressWarnings("unchecked")
        Supplier<DelayQueue<?>> dqSup = (Supplier<DelayQueue<?>>) sample.getMethod("delayQueueSupplier").invoke(null);
        assertInstanceOf(RewindDelayQueue.class, dqSup.get());

        ReentrantReadWriteLock rw = (ReentrantReadWriteLock) sample.getMethod("newRwLock", boolean.class).invoke(null, true);
        assertInstanceOf(RewindReentrantReadWriteLock.class, rw);
        assertTrue(rw.isFair());

        @SuppressWarnings("unchecked")
        Supplier<ReentrantReadWriteLock> rwSup = (Supplier<ReentrantReadWriteLock>) sample.getMethod("rwLockSupplier").invoke(null);
        assertInstanceOf(RewindReentrantReadWriteLock.class, rwSup.get());
    }

    @Test
    void mockitoTimerAndVerificationOverTimeImplAreNotExcludedFromTransformation() throws Exception {
        RewindClassTransformer transformer = new RewindClassTransformer();
        for (String intName : List.of(
                "org/mockito/internal/util/Timer",
                "org/mockito/internal/verification/VerificationOverTimeImpl",
                "org/mockito/internal/verification/VerificationOverTimeImpl$1")) {
            ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
            cw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, intName, null, "java/lang/Object", null);
            MethodVisitor mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "tick", "()J", null, null);
            mv.visitCode();
            mv.visitLdcInsn(1L);
            mv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/lang/Thread", "sleep", "(J)V", false);
            mv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/lang/System", "nanoTime", "()J", false);
            mv.visitInsn(Opcodes.LRETURN);
            mv.visitMaxs(2, 0);
            mv.visitEnd();
            cw.visitEnd();

            byte[] out = transformer.transform(
                    null, HardeningAgentTest.class.getClassLoader(), intName, null, null, cw.toByteArray());
            assertNotNull(out, "Expected Mockito timing class to be transformed: " + intName);

            List<String> hookCalls = new ArrayList<>();
            new ClassReader(out).accept(new ClassVisitor(Opcodes.ASM9) {
                @Override
                public MethodVisitor visitMethod(int access, String name, String descriptor, String signature, String[] exceptions) {
                    return new MethodVisitor(Opcodes.ASM9) {
                        @Override
                        public void visitMethodInsn(int opcode, String owner, String mName, String desc, boolean isIface) {
                            if ("dev/rewind/rt/RewindHooks".equals(owner)) {
                                hookCalls.add(mName);
                            }
                        }
                    };
                }
            }, 0);
            assertTrue(hookCalls.contains("threadSleep"));
            assertTrue(hookCalls.contains("nanoTime"));
        }

        // Other org/mockito/ classes remain excluded
        ClassWriter otherCw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        otherCw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, "org/mockito/Mockito", null, "java/lang/Object", null);
        otherCw.visitEnd();
        assertNull(transformer.transform(
                null, HardeningAgentTest.class.getClassLoader(), "org/mockito/Mockito", null, null, otherCw.toByteArray()));
    }

    @Test
    void clinitRewritesSystemNanoTimeAndCurrentTimeMillisToVirtualClock(@TempDir Path dir) throws Exception {
        String binName = "dev.rewind.testgen.ClinitClockSample";
        String intName = binName.replace('.', '/');

        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, intName, null, "java/lang/Object", null);
        cw.visitField(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC | Opcodes.ACC_FINAL, "START_NANO", "J", null, null).visitEnd();
        cw.visitField(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC | Opcodes.ACC_FINAL, "START_MS", "J", null, null).visitEnd();

        MethodVisitor clinit = cw.visitMethod(Opcodes.ACC_STATIC, "<clinit>", "()V", null, null);
        clinit.visitCode();
        clinit.visitMethodInsn(Opcodes.INVOKESTATIC, "java/lang/System", "nanoTime", "()J", false);
        clinit.visitFieldInsn(Opcodes.PUTSTATIC, intName, "START_NANO", "J");
        clinit.visitMethodInsn(Opcodes.INVOKESTATIC, "java/lang/System", "currentTimeMillis", "()J", false);
        clinit.visitFieldInsn(Opcodes.PUTSTATIC, intName, "START_MS", "J");
        clinit.visitInsn(Opcodes.RETURN);
        clinit.visitMaxs(2, 0);
        clinit.visitEnd();

        MethodVisitor mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "elapsedNanos", "()J", null, null);
        mv.visitCode();
        mv.visitMethodInsn(Opcodes.INVOKESTATIC, "java/lang/System", "nanoTime", "()J", false);
        mv.visitFieldInsn(Opcodes.GETSTATIC, intName, "START_NANO", "J");
        mv.visitInsn(Opcodes.LSUB);
        mv.visitInsn(Opcodes.LRETURN);
        mv.visitMaxs(4, 0);
        mv.visitEnd();
        cw.visitEnd();

        byte[] transformed = new RewindClassTransformer().transform(
                null, HardeningAgentTest.class.getClassLoader(), intName, null, null, cw.toByteArray());
        assertNotNull(transformed);
        Class<?> sample = defineClass(binName, transformed, HardeningAgentTest.class.getClassLoader());

        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("clinit-clock");
        cfg.seed = 123L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            long startNano = sample.getField("START_NANO").getLong(null);
            long startMs = sample.getField("START_MS").getLong(null);
            // Virtual clock starts near 1_000_000_000L ns and BASE_EPOCH_MS (1_770_000_000_000L)
            assertTrue(startNano >= 1_000_000_000L && startNano < 2_000_000_000L, "Expected virtual START_NANO, got " + startNano);
            assertEquals(1_770_000_000_000L, startMs);

            sched.sleep(25L, 0, "HardeningAgentTest.java:1");
            long elapsed = (long) sample.getMethod("elapsedNanos").invoke(null);
            assertTrue(elapsed >= 20_000_000L && elapsed < 100_000_000L, "Expected ~25ms virtual elapsed, got " + elapsed);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    @Test
    @SuppressWarnings("unchecked")
    void rewritesPriorityBlockingQueueAndTimerConstructorsAndMethodRefs() throws Exception {
        String binName = "dev.rewind.testgen.PbqTimerSample";
        String intName = binName.replace('.', '/');

        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, intName, null, "java/lang/Object", null);

        MethodVisitor newPbq = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "newPbq", "()Ljava/util/concurrent/PriorityBlockingQueue;", null, null);
        newPbq.visitCode();
        newPbq.visitTypeInsn(Opcodes.NEW, "java/util/concurrent/PriorityBlockingQueue");
        newPbq.visitInsn(Opcodes.DUP);
        newPbq.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/util/concurrent/PriorityBlockingQueue", "<init>", "()V", false);
        newPbq.visitInsn(Opcodes.ARETURN);
        newPbq.visitMaxs(2, 0);
        newPbq.visitEnd();

        MethodVisitor newTimer = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "newTimer", "()Ljava/util/Timer;", null, null);
        newTimer.visitCode();
        newTimer.visitTypeInsn(Opcodes.NEW, "java/util/Timer");
        newTimer.visitInsn(Opcodes.DUP);
        newTimer.visitLdcInsn("sample-timer");
        newTimer.visitInsn(Opcodes.ICONST_1);
        newTimer.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/util/Timer", "<init>", "(Ljava/lang/String;Z)V", false);
        newTimer.visitInsn(Opcodes.ARETURN);
        newTimer.visitMaxs(4, 0);
        newTimer.visitEnd();

        MethodVisitor cancelTask = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "cancelTask", "(Ljava/util/TimerTask;)Z", null, null);
        cancelTask.visitCode();
        cancelTask.visitVarInsn(Opcodes.ALOAD, 0);
        cancelTask.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/util/TimerTask", "cancel", "()Z", false);
        cancelTask.visitInsn(Opcodes.IRETURN);
        cancelTask.visitMaxs(1, 1);
        cancelTask.visitEnd();

        emitMethodRef(cw, "pbqSupplier", "()Ljava/util/function/Supplier;", "get", "()Ljava/util/function/Supplier;",
                Type.getMethodType("()Ljava/lang/Object;"),
                new Handle(Opcodes.H_NEWINVOKESPECIAL, "java/util/concurrent/PriorityBlockingQueue", "<init>", "()V", false),
                Type.getMethodType("()Ljava/util/concurrent/PriorityBlockingQueue;"));

        emitMethodRef(cw, "timerSupplier", "()Ljava/util/function/Supplier;", "get", "()Ljava/util/function/Supplier;",
                Type.getMethodType("()Ljava/lang/Object;"),
                new Handle(Opcodes.H_NEWINVOKESPECIAL, "java/util/Timer", "<init>", "()V", false),
                Type.getMethodType("()Ljava/util/Timer;"));

        cw.visitEnd();
        byte[] transformed = new RewindClassTransformer().transform(
                null, HardeningAgentTest.class.getClassLoader(), intName, null, null, cw.toByteArray());
        assertNotNull(transformed);
        Class<?> sample = defineClass(binName, transformed, HardeningAgentTest.class.getClassLoader());

        Object pbq = sample.getMethod("newPbq").invoke(null);
        assertInstanceOf(RewindPriorityBlockingQueue.class, pbq);

        java.util.Timer timer = (java.util.Timer) sample.getMethod("newTimer").invoke(null);
        assertInstanceOf(RewindTimer.class, timer);
        timer.cancel();

        Supplier<Object> pbqSup = (Supplier<Object>) sample.getMethod("pbqSupplier").invoke(null);
        assertInstanceOf(RewindPriorityBlockingQueue.class, pbqSup.get());

        Supplier<Object> timerSup = (Supplier<Object>) sample.getMethod("timerSupplier").invoke(null);
        java.util.Timer t2 = (java.util.Timer) timerSup.get();
        assertInstanceOf(RewindTimer.class, t2);

        java.util.TimerTask task = new java.util.TimerTask() {
            @Override
            public void run() {}
        };
        t2.schedule(task, 5000L);
        assertTrue((Boolean) sample.getMethod("cancelTask", java.util.TimerTask.class).invoke(null, task));
        assertFalse((Boolean) sample.getMethod("cancelTask", java.util.TimerTask.class).invoke(null, task));
        t2.cancel();
    }

    @Test
    @SuppressWarnings("unchecked")
    void rewritesExecutorsThreadFactoryFixedCachedPoolsPhaserAndJavaTimeNow(@TempDir Path dir) throws Exception {
        String binName = "dev.rewind.testgen.Wave8AgentSample";
        String intName = binName.replace('.', '/');

        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, intName, null, "java/lang/Object", null);

        // Executors.defaultThreadFactory() / privilegedThreadFactory()
        MethodVisitor defTf = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "defaultTf", "()Ljava/util/concurrent/ThreadFactory;", null, null);
        defTf.visitCode();
        defTf.visitMethodInsn(Opcodes.INVOKESTATIC, "java/util/concurrent/Executors",
                "defaultThreadFactory", "()Ljava/util/concurrent/ThreadFactory;", false);
        defTf.visitInsn(Opcodes.ARETURN);
        defTf.visitMaxs(1, 0);
        defTf.visitEnd();

        MethodVisitor privTf = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "privilegedTf", "()Ljava/util/concurrent/ThreadFactory;", null, null);
        privTf.visitCode();
        privTf.visitMethodInsn(Opcodes.INVOKESTATIC, "java/util/concurrent/Executors",
                "privilegedThreadFactory", "()Ljava/util/concurrent/ThreadFactory;", false);
        privTf.visitInsn(Opcodes.ARETURN);
        privTf.visitMaxs(1, 0);
        privTf.visitEnd();

        // (ThreadPoolExecutor) Executors.newFixedThreadPool(2) & newCachedThreadPool()
        MethodVisitor fixedPool = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "fixedAsTpe", "()Ljava/util/concurrent/ThreadPoolExecutor;", null, null);
        fixedPool.visitCode();
        fixedPool.visitInsn(Opcodes.ICONST_2);
        fixedPool.visitMethodInsn(Opcodes.INVOKESTATIC, "java/util/concurrent/Executors",
                "newFixedThreadPool", "(I)Ljava/util/concurrent/ExecutorService;", false);
        fixedPool.visitTypeInsn(Opcodes.CHECKCAST, "java/util/concurrent/ThreadPoolExecutor");
        fixedPool.visitInsn(Opcodes.ARETURN);
        fixedPool.visitMaxs(1, 0);
        fixedPool.visitEnd();

        MethodVisitor cachedPool = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "cachedAsTpe", "(Ljava/util/concurrent/ThreadFactory;)Ljava/util/concurrent/ThreadPoolExecutor;", null, null);
        cachedPool.visitCode();
        cachedPool.visitVarInsn(Opcodes.ALOAD, 0);
        cachedPool.visitMethodInsn(Opcodes.INVOKESTATIC, "java/util/concurrent/Executors",
                "newCachedThreadPool", "(Ljava/util/concurrent/ThreadFactory;)Ljava/util/concurrent/ExecutorService;", false);
        cachedPool.visitTypeInsn(Opcodes.CHECKCAST, "java/util/concurrent/ThreadPoolExecutor");
        cachedPool.visitInsn(Opcodes.ARETURN);
        cachedPool.visitMaxs(1, 1);
        cachedPool.visitEnd();

        // new Phaser(2) & phaser.getPhase() & method refs
        MethodVisitor newPhaser = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "newPhaser", "(I)Ljava/util/concurrent/Phaser;", null, null);
        newPhaser.visitCode();
        newPhaser.visitTypeInsn(Opcodes.NEW, "java/util/concurrent/Phaser");
        newPhaser.visitInsn(Opcodes.DUP);
        newPhaser.visitVarInsn(Opcodes.ILOAD, 0);
        newPhaser.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/util/concurrent/Phaser", "<init>", "(I)V", false);
        newPhaser.visitInsn(Opcodes.ARETURN);
        newPhaser.visitMaxs(3, 1);
        newPhaser.visitEnd();

        MethodVisitor getPhase = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "phaserPhase", "(Ljava/util/concurrent/Phaser;)I", null, null);
        getPhase.visitCode();
        getPhase.visitVarInsn(Opcodes.ALOAD, 0);
        getPhase.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/util/concurrent/Phaser", "getPhase", "()I", false);
        getPhase.visitInsn(Opcodes.IRETURN);
        getPhase.visitMaxs(1, 1);
        getPhase.visitEnd();

        emitMethodRef(cw, "phaserPhaseFn", "()Ljava/util/function/ToIntFunction;", "applyAsInt",
                "()Ljava/util/function/ToIntFunction;",
                Type.getMethodType("(Ljava/lang/Object;)I"),
                new Handle(Opcodes.H_INVOKEVIRTUAL, "java/util/concurrent/Phaser", "getPhase", "()I", false),
                Type.getMethodType("(Ljava/util/concurrent/Phaser;)I"));

        emitMethodRef(cw, "defaultTfSupplier", "()Ljava/util/function/Supplier;", "get",
                "()Ljava/util/function/Supplier;",
                Type.getMethodType("()Ljava/lang/Object;"),
                new Handle(Opcodes.H_INVOKESTATIC, "java/util/concurrent/Executors", "defaultThreadFactory",
                        "()Ljava/util/concurrent/ThreadFactory;", false),
                Type.getMethodType("()Ljava/util/concurrent/ThreadFactory;"));

        // java.time.*.now() and .now(ZoneId)
        MethodVisitor ldNow = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "localDateNow", "()Ljava/time/LocalDate;", null, null);
        ldNow.visitCode();
        ldNow.visitMethodInsn(Opcodes.INVOKESTATIC, "java/time/LocalDate", "now", "()Ljava/time/LocalDate;", false);
        ldNow.visitInsn(Opcodes.ARETURN);
        ldNow.visitMaxs(1, 0);
        ldNow.visitEnd();

        MethodVisitor ldZoneNow = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "localDateNowZone", "(Ljava/time/ZoneId;)Ljava/time/LocalDate;", null, null);
        ldZoneNow.visitCode();
        ldZoneNow.visitVarInsn(Opcodes.ALOAD, 0);
        ldZoneNow.visitMethodInsn(Opcodes.INVOKESTATIC, "java/time/LocalDate", "now",
                "(Ljava/time/ZoneId;)Ljava/time/LocalDate;", false);
        ldZoneNow.visitInsn(Opcodes.ARETURN);
        ldZoneNow.visitMaxs(1, 1);
        ldZoneNow.visitEnd();

        MethodVisitor ldtZoneNow = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "localDateTimeNowZone", "(Ljava/time/ZoneId;)Ljava/time/LocalDateTime;", null, null);
        ldtZoneNow.visitCode();
        ldtZoneNow.visitVarInsn(Opcodes.ALOAD, 0);
        ldtZoneNow.visitMethodInsn(Opcodes.INVOKESTATIC, "java/time/LocalDateTime", "now",
                "(Ljava/time/ZoneId;)Ljava/time/LocalDateTime;", false);
        ldtZoneNow.visitInsn(Opcodes.ARETURN);
        ldtZoneNow.visitMaxs(1, 1);
        ldtZoneNow.visitEnd();

        MethodVisitor odtZoneNow = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "offsetDateTimeNowZone", "(Ljava/time/ZoneId;)Ljava/time/OffsetDateTime;", null, null);
        odtZoneNow.visitCode();
        odtZoneNow.visitVarInsn(Opcodes.ALOAD, 0);
        odtZoneNow.visitMethodInsn(Opcodes.INVOKESTATIC, "java/time/OffsetDateTime", "now",
                "(Ljava/time/ZoneId;)Ljava/time/OffsetDateTime;", false);
        odtZoneNow.visitInsn(Opcodes.ARETURN);
        odtZoneNow.visitMaxs(1, 1);
        odtZoneNow.visitEnd();

        MethodVisitor zdtZoneNow = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "zonedDateTimeNowZone", "(Ljava/time/ZoneId;)Ljava/time/ZonedDateTime;", null, null);
        zdtZoneNow.visitCode();
        zdtZoneNow.visitVarInsn(Opcodes.ALOAD, 0);
        zdtZoneNow.visitMethodInsn(Opcodes.INVOKESTATIC, "java/time/ZonedDateTime", "now",
                "(Ljava/time/ZoneId;)Ljava/time/ZonedDateTime;", false);
        zdtZoneNow.visitInsn(Opcodes.ARETURN);
        zdtZoneNow.visitMaxs(1, 1);
        zdtZoneNow.visitEnd();

        cw.visitEnd();
        byte[] transformed = new RewindClassTransformer().transform(
                null, HardeningAgentTest.class.getClassLoader(), intName, null, null, cw.toByteArray());
        assertNotNull(transformed);
        Class<?> sample = defineClass(binName, transformed, HardeningAgentTest.class.getClassLoader());

        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("wave8-agent");
        cfg.seed = 808L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            ThreadFactory tf1 = (ThreadFactory) sample.getMethod("defaultTf").invoke(null);
            ThreadFactory tf2 = (ThreadFactory) sample.getMethod("privilegedTf").invoke(null);
            Supplier<Object> tfSup = (Supplier<Object>) sample.getMethod("defaultTfSupplier").invoke(null);
            assertInstanceOf(RewindThread.class, tf1.newThread(() -> {}));
            assertInstanceOf(RewindThread.class, tf2.newThread(() -> {}));
            assertInstanceOf(RewindThread.class, ((ThreadFactory) tfSup.get()).newThread(() -> {}));

            ThreadPoolExecutor fixed = (ThreadPoolExecutor) sample.getMethod("fixedAsTpe").invoke(null);
            ThreadPoolExecutor cached = (ThreadPoolExecutor) sample.getMethod("cachedAsTpe", ThreadFactory.class).invoke(null, tf1);
            assertInstanceOf(RewindThreadPoolExecutor.class, fixed);
            assertInstanceOf(RewindThreadPoolExecutor.class, cached);

            RewindCountDownLatch ran = new RewindCountDownLatch(2);
            AtomicReference<Thread> fixedWorker = new AtomicReference<>();
            AtomicReference<Thread> cachedWorker = new AtomicReference<>();
            fixed.execute(() -> {
                fixedWorker.set(Thread.currentThread());
                ran.countDown();
            });
            cached.execute(() -> {
                cachedWorker.set(Thread.currentThread());
                ran.countDown();
            });
            assertTrue(ran.await(1L, TimeUnit.SECONDS));
            assertInstanceOf(RewindThread.class, fixedWorker.get());
            assertInstanceOf(RewindThread.class, cachedWorker.get());
            fixed.shutdownNow();
            cached.shutdownNow();

            Phaser phaser = (Phaser) sample.getMethod("newPhaser", int.class).invoke(null, 2);
            assertInstanceOf(RewindPhaser.class, phaser);
            ToIntFunction<Object> phaseFn = (ToIntFunction<Object>) sample.getMethod("phaserPhaseFn").invoke(null);
            assertEquals(0, (int) sample.getMethod("phaserPhase", Phaser.class).invoke(null, phaser));
            assertEquals(0, phaseFn.applyAsInt(phaser));
            phaser.arrive();
            phaser.arrive();
            assertEquals(1, (int) sample.getMethod("phaserPhase", Phaser.class).invoke(null, phaser));
            assertEquals(1, phaseFn.applyAsInt(phaser));

            // BASE_EPOCH_MS = 1_770_000_000_000L => 2026-02-02T02:40:00Z
            LocalDate utcDate = (LocalDate) sample.getMethod("localDateNowZone", ZoneId.class).invoke(null, ZoneOffset.UTC);
            LocalDate minus3Date = (LocalDate) sample.getMethod("localDateNowZone", ZoneId.class).invoke(null, ZoneOffset.ofHours(-3));
            LocalDateTime utcDateTime = (LocalDateTime) sample.getMethod("localDateTimeNowZone", ZoneId.class).invoke(null, ZoneOffset.UTC);
            OffsetDateTime utcOffset = (OffsetDateTime) sample.getMethod("offsetDateTimeNowZone", ZoneId.class).invoke(null, ZoneOffset.UTC);
            ZonedDateTime utcZoned = (ZonedDateTime) sample.getMethod("zonedDateTimeNowZone", ZoneId.class).invoke(null, ZoneOffset.UTC);
            assertEquals(LocalDate.of(2026, 2, 2), utcDate);
            assertEquals(LocalDate.of(2026, 2, 1), minus3Date);
            assertEquals(LocalDateTime.of(2026, 2, 2, 2, 40, 0), utcDateTime.withNano(0));
            assertEquals(LocalDate.of(2026, 2, 2), utcOffset.toLocalDate());
            assertEquals(LocalDate.of(2026, 2, 2), utcZoned.toLocalDate());
            assertNotNull(sample.getMethod("localDateNow").invoke(null));

            // Advancing virtual time by 2s advances LocalDateTime/OffsetDateTime/ZonedDateTime deterministically
            sched.sleep(2_000L, 0, "HardeningAgentTest.java:1960");
            LocalDateTime afterSleep = (LocalDateTime) sample.getMethod("localDateTimeNowZone", ZoneId.class).invoke(null, ZoneOffset.UTC);
            assertTrue(!afterSleep.isBefore(LocalDateTime.of(2026, 2, 2, 2, 40, 2)));
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    @Test
    void dateConstructorAndLambdaRewritesUseVirtualClock(@TempDir Path dir) throws Exception {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, "sample/DateSample", null, "java/lang/Object", null);

        MethodVisitor mv0 = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "newDate", "()Ljava/util/Date;", null, null);
        mv0.visitCode();
        mv0.visitTypeInsn(Opcodes.NEW, "java/util/Date");
        mv0.visitInsn(Opcodes.DUP);
        mv0.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/util/Date", "<init>", "()V", false);
        mv0.visitInsn(Opcodes.ARETURN);
        mv0.visitMaxs(2, 0);
        mv0.visitEnd();

        MethodVisitor mv1 = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "newDateMillis", "(J)Ljava/util/Date;", null, null);
        mv1.visitCode();
        mv1.visitTypeInsn(Opcodes.NEW, "java/util/Date");
        mv1.visitInsn(Opcodes.DUP);
        mv1.visitVarInsn(Opcodes.LLOAD, 0);
        mv1.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/util/Date", "<init>", "(J)V", false);
        mv1.visitInsn(Opcodes.ARETURN);
        mv1.visitMaxs(4, 2);
        mv1.visitEnd();

        emitMethodRef(cw, "newDateRef", "()Ljava/util/function/Supplier;", "get",
                "()Ljava/util/function/Supplier;",
                Type.getMethodType("()Ljava/lang/Object;"),
                new Handle(Opcodes.H_NEWINVOKESPECIAL, "java/util/Date", "<init>", "()V", false),
                Type.getMethodType("()Ljava/util/Date;"));

        emitMethodRef(cw, "newDateMillisRef", "()Ljava/util/function/LongFunction;", "apply",
                "()Ljava/util/function/LongFunction;",
                Type.getMethodType("(J)Ljava/lang/Object;"),
                new Handle(Opcodes.H_NEWINVOKESPECIAL, "java/util/Date", "<init>", "(J)V", false),
                Type.getMethodType("(J)Ljava/util/Date;"));

        MethodVisitor mvClock = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "clockDefaultMillis", "()J", null, null);
        mvClock.visitCode();
        mvClock.visitMethodInsn(Opcodes.INVOKESTATIC, "java/time/Clock", "systemDefaultZone", "()Ljava/time/Clock;", false);
        mvClock.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/time/Clock", "millis", "()J", false);
        mvClock.visitInsn(Opcodes.LRETURN);
        mvClock.visitMaxs(2, 0);
        mvClock.visitEnd();

        cw.visitEnd();

        byte[] transformed = new RewindClassTransformer().transform(
                null,
                HardeningAgentTest.class.getClassLoader(),
                "sample/DateSample",
                null,
                null,
                cw.toByteArray()
        );
        assertNotNull(transformed);
        Class<?> cls = defineClass("sample.DateSample", transformed, HardeningAgentTest.class.getClassLoader());

        // Inactive session: new Date() falls back to wall-clock System.currentTimeMillis()
        assertFalse(RewindScheduler.isActive());
        long realBefore = System.currentTimeMillis();
        Date inactiveDate = (Date) cls.getMethod("newDate").invoke(null);
        long realAfter = System.currentTimeMillis();
        assertEquals(Date.class, inactiveDate.getClass());
        assertFalse(inactiveDate instanceof RewindDate);
        assertTrue(inactiveDate.getTime() >= realBefore - 1000L && inactiveDate.getTime() <= realAfter + 1000L);

        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("rewind-date");
        cfg.seed = 42L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            Date d0 = (Date) cls.getMethod("newDate").invoke(null);
            assertEquals(Date.class, d0.getClass());
            assertFalse(d0 instanceof RewindDate);
            assertEquals(sched.currentTimeMillis(), d0.getTime());
            assertEquals((long) cls.getMethod("clockDefaultMillis").invoke(null), d0.getTime());

            Date dFixed = (Date) cls.getMethod("newDateMillis", long.class).invoke(null, 123_456L);
            assertEquals(Date.class, dFixed.getClass());
            assertEquals(123_456L, dFixed.getTime());

            @SuppressWarnings("unchecked")
            Supplier<Date> sup = (Supplier<Date>) cls.getMethod("newDateRef").invoke(null);
            Date dRef = sup.get();
            assertEquals(Date.class, dRef.getClass());
            assertEquals(sched.currentTimeMillis(), dRef.getTime());

            @SuppressWarnings("unchecked")
            LongFunction<Date> fn = (LongFunction<Date>) cls.getMethod("newDateMillisRef").invoke(null);
            Date dFn = fn.apply(789L);
            assertEquals(Date.class, dFn.getClass());
            assertEquals(789L, dFn.getTime());

            sched.sleep(2_500L, 0, "HardeningAgentTest.java:date");
            Date dAfter = (Date) cls.getMethod("newDate").invoke(null);
            assertEquals(Date.class, dAfter.getClass());
            long clockAfter = (long) cls.getMethod("clockDefaultMillis").invoke(null);
            assertTrue(dAfter.getTime() >= d0.getTime() + 2_500L,
                    "Expected new Date() to advance by >= 2500ms: d0=" + d0.getTime() + " dAfter=" + dAfter.getTime());
            assertTrue(clockAfter >= dAfter.getTime() && clockAfter <= dAfter.getTime() + 5L,
                    "Expected Clock.systemDefaultZone().millis() to match Date virtual clock: dAfter="
                            + dAfter.getTime() + " clockAfter=" + clockAfter);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            if (err == null) {
                assertEquals("pass", res.status);
            }
        }
    }

    @Test
    void dateSubclassPreservesSuperclassAndUsesVirtualClock(@TempDir Path dir) throws Exception {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, "sample/SubDate", null, "java/util/Date", null);

        MethodVisitor init = cw.visitMethod(Opcodes.ACC_PUBLIC, "<init>", "()V", null, null);
        init.visitCode();
        init.visitVarInsn(Opcodes.ALOAD, 0);
        init.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/util/Date", "<init>", "()V", false);
        init.visitInsn(Opcodes.RETURN);
        init.visitMaxs(1, 1);
        init.visitEnd();
        cw.visitEnd();

        byte[] transformed = new RewindClassTransformer().transform(
                null,
                HardeningAgentTest.class.getClassLoader(),
                "sample/SubDate",
                null,
                null,
                cw.toByteArray()
        );
        assertNotNull(transformed);
        Class<?> cls = defineClass("sample.SubDate", transformed, HardeningAgentTest.class.getClassLoader());
        assertEquals(Date.class, cls.getSuperclass());

        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("rewind-subdate");
        cfg.seed = 43L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            Date sub0 = (Date) cls.getDeclaredConstructor().newInstance();
            assertEquals(sched.currentTimeMillis(), sub0.getTime());
            sched.sleep(1_250L, 0, "HardeningAgentTest.java:subdate");
            Date sub1 = (Date) cls.getDeclaredConstructor().newInstance();
            assertTrue(sub1.getTime() >= sub0.getTime() + 1_250L);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            if (err == null) {
                assertEquals("pass", res.status);
            }
        }
    }

    @Test
    void calendarGetInstanceOverloadsUseVirtualClock(@TempDir Path dir) throws Exception {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, "sample/CalendarSample", null, "java/lang/Object", null);

        MethodVisitor mv0 = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "calDefault", "()Ljava/util/Calendar;", null, null);
        mv0.visitCode();
        mv0.visitMethodInsn(Opcodes.INVOKESTATIC, "java/util/Calendar", "getInstance", "()Ljava/util/Calendar;", false);
        mv0.visitInsn(Opcodes.ARETURN);
        mv0.visitMaxs(1, 0);
        mv0.visitEnd();

        MethodVisitor mvTz = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "calTz", "(Ljava/util/TimeZone;)Ljava/util/Calendar;", null, null);
        mvTz.visitCode();
        mvTz.visitVarInsn(Opcodes.ALOAD, 0);
        mvTz.visitMethodInsn(Opcodes.INVOKESTATIC, "java/util/Calendar", "getInstance",
                "(Ljava/util/TimeZone;)Ljava/util/Calendar;", false);
        mvTz.visitInsn(Opcodes.ARETURN);
        mvTz.visitMaxs(1, 1);
        mvTz.visitEnd();

        MethodVisitor mvLoc = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "calLocale", "(Ljava/util/Locale;)Ljava/util/Calendar;", null, null);
        mvLoc.visitCode();
        mvLoc.visitVarInsn(Opcodes.ALOAD, 0);
        mvLoc.visitMethodInsn(Opcodes.INVOKESTATIC, "java/util/Calendar", "getInstance",
                "(Ljava/util/Locale;)Ljava/util/Calendar;", false);
        mvLoc.visitInsn(Opcodes.ARETURN);
        mvLoc.visitMaxs(1, 1);
        mvLoc.visitEnd();

        MethodVisitor mvTzLoc = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "calTzLocale", "(Ljava/util/TimeZone;Ljava/util/Locale;)Ljava/util/Calendar;", null, null);
        mvTzLoc.visitCode();
        mvTzLoc.visitVarInsn(Opcodes.ALOAD, 0);
        mvTzLoc.visitVarInsn(Opcodes.ALOAD, 1);
        mvTzLoc.visitMethodInsn(Opcodes.INVOKESTATIC, "java/util/Calendar", "getInstance",
                "(Ljava/util/TimeZone;Ljava/util/Locale;)Ljava/util/Calendar;", false);
        mvTzLoc.visitInsn(Opcodes.ARETURN);
        mvTzLoc.visitMaxs(2, 2);
        mvTzLoc.visitEnd();

        emitMethodRef(cw, "calDefaultRef", "()Ljava/util/function/Supplier;", "get",
                "()Ljava/util/function/Supplier;",
                Type.getMethodType("()Ljava/lang/Object;"),
                new Handle(Opcodes.H_INVOKESTATIC, "java/util/Calendar", "getInstance", "()Ljava/util/Calendar;", false),
                Type.getMethodType("()Ljava/util/Calendar;"));

        cw.visitEnd();

        byte[] transformed = new RewindClassTransformer().transform(
                null,
                HardeningAgentTest.class.getClassLoader(),
                "sample/CalendarSample",
                null,
                null,
                cw.toByteArray()
        );
        assertNotNull(transformed);
        Class<?> cls = defineClass("sample.CalendarSample", transformed, HardeningAgentTest.class.getClassLoader());

        // Inactive session: falls back to wall-clock time
        assertFalse(RewindScheduler.isActive());
        long realBefore = System.currentTimeMillis();
        Calendar inactiveCal = (Calendar) cls.getMethod("calDefault").invoke(null);
        long realAfter = System.currentTimeMillis();
        assertTrue(inactiveCal.getTimeInMillis() >= realBefore - 1000L
                && inactiveCal.getTimeInMillis() <= realAfter + 1000L);

        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("rewind-calendar");
        cfg.seed = 44L;
        cfg.timezone = "UTC";
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            long expectedMillis = sched.currentTimeMillis();
            Calendar c0 = (Calendar) cls.getMethod("calDefault").invoke(null);
            Calendar cTz = (Calendar) cls.getMethod("calTz", TimeZone.class).invoke(null, TimeZone.getTimeZone("America/New_York"));
            Calendar cLoc = (Calendar) cls.getMethod("calLocale", Locale.class).invoke(null, Locale.US);
            Calendar cTzLoc = (Calendar) cls.getMethod("calTzLocale", TimeZone.class, Locale.class)
                    .invoke(null, TimeZone.getTimeZone("Europe/Berlin"), Locale.GERMANY);
            @SuppressWarnings("unchecked")
            Supplier<Calendar> calSup = (Supplier<Calendar>) cls.getMethod("calDefaultRef").invoke(null);
            Calendar cRef = calSup.get();

            assertEquals(expectedMillis, c0.getTimeInMillis());
            assertEquals("UTC", c0.getTimeZone().getID());
            assertEquals(expectedMillis, cTz.getTimeInMillis());
            assertEquals("America/New_York", cTz.getTimeZone().getID());
            assertEquals(expectedMillis, cLoc.getTimeInMillis());
            assertEquals("UTC", cLoc.getTimeZone().getID());
            assertEquals(expectedMillis, cTzLoc.getTimeInMillis());
            assertEquals("Europe/Berlin", cTzLoc.getTimeZone().getID());
            assertEquals(expectedMillis, cRef.getTimeInMillis());

            sched.sleep(3_000L, 0, "HardeningAgentTest.java:calendar");
            Calendar cAfter = (Calendar) cls.getMethod("calDefault").invoke(null);
            assertTrue(cAfter.getTimeInMillis() >= c0.getTimeInMillis() + 3_000L);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            if (err == null) {
                assertEquals("pass", res.status);
            }
        }
    }

    @Test
    void executorCompletionServiceOneArgRewritesToCooperativeQueue(@TempDir Path dir) throws Exception {
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, "sample/EcsSample", null, "java/lang/Object", null);

        MethodVisitor mvNew = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "newEcs", "(Ljava/util/concurrent/Executor;)Ljava/util/concurrent/ExecutorCompletionService;", null, null);
        mvNew.visitCode();
        mvNew.visitTypeInsn(Opcodes.NEW, "java/util/concurrent/ExecutorCompletionService");
        mvNew.visitInsn(Opcodes.DUP);
        mvNew.visitVarInsn(Opcodes.ALOAD, 0);
        mvNew.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/util/concurrent/ExecutorCompletionService",
                "<init>", "(Ljava/util/concurrent/Executor;)V", false);
        mvNew.visitInsn(Opcodes.ARETURN);
        mvNew.visitMaxs(3, 1);
        mvNew.visitEnd();

        emitMethodRef(cw, "newEcsRef", "()Ljava/util/function/Function;", "apply",
                "()Ljava/util/function/Function;",
                Type.getMethodType("(Ljava/lang/Object;)Ljava/lang/Object;"),
                new Handle(Opcodes.H_NEWINVOKESPECIAL, "java/util/concurrent/ExecutorCompletionService",
                        "<init>", "(Ljava/util/concurrent/Executor;)V", false),
                Type.getMethodType("(Ljava/util/concurrent/Executor;)Ljava/util/concurrent/ExecutorCompletionService;"));

        cw.visitEnd();

        byte[] transformed = new RewindClassTransformer().transform(
                null,
                HardeningAgentTest.class.getClassLoader(),
                "sample/EcsSample",
                null,
                null,
                cw.toByteArray()
        );
        assertNotNull(transformed);
        Class<?> cls = defineClass("sample.EcsSample", transformed, HardeningAgentTest.class.getClassLoader());

        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("rewind-ecs");
        cfg.seed = 45L;
        cfg.unmanagedBlockMs = 200L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        ExecutorService exec = RewindHooks.newFixedThreadPool(2);
        try {
            @SuppressWarnings("unchecked")
            ExecutorCompletionService<String> ecs =
                    (ExecutorCompletionService<String>) cls.getMethod("newEcs", Executor.class).invoke(null, exec);
            ecs.submit(() -> {
                RewindHooks.threadSleep(20, "HardeningAgentTest.java", 2200);
                return "done-1";
            });
            ecs.submit(() -> {
                RewindHooks.threadSleep(10, "HardeningAgentTest.java", 2204);
                return "done-2";
            });

            // Cooperative timed poll before any task completes returns null cleanly on virtual clock
            assertNull(ecs.poll(5, TimeUnit.MILLISECONDS));

            // Cooperative take() blocks on RewindLinkedBlockingQueue without unmanaged_error
            String first = ecs.take().get();
            String second = ecs.take().get();
            assertEquals(List.of("done-2", "done-1"), List.of(first, second));

            @SuppressWarnings("unchecked")
            Function<Executor, ExecutorCompletionService<String>> fn =
                    (Function<Executor, ExecutorCompletionService<String>>) cls.getMethod("newEcsRef").invoke(null);
            ExecutorCompletionService<String> ecs2 = fn.apply(exec);
            ecs2.submit((Callable<String>) () -> {
                RewindHooks.threadSleep(5, "HardeningAgentTest.java", 2220);
                return "from-ref";
            });
            assertEquals("from-ref", ecs2.take().get());
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            exec.shutdownNow();
            RewindScheduler.SessionResult res = sched.endSession(err);
            if (err == null) {
                assertEquals("pass", res.status, () -> "Failure: " + (res.failure != null ? res.failure.message : res.status));
            }
        }
    }

    @Test
    void forkJoinTaskSubclassForkAndJoinRewriteCooperatively(@TempDir Path dir) throws Exception {
        // 1) Build sample/CustomRecursiveTask extends RecursiveTask<String>
        String taskInternal = "sample/CustomRecursiveTask";
        ClassWriter taskCw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        taskCw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, taskInternal, null, "java/util/concurrent/RecursiveTask", null);

        MethodVisitor tInit = taskCw.visitMethod(Opcodes.ACC_PUBLIC, "<init>", "()V", null, null);
        tInit.visitCode();
        tInit.visitVarInsn(Opcodes.ALOAD, 0);
        tInit.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/util/concurrent/RecursiveTask", "<init>", "()V", false);
        tInit.visitInsn(Opcodes.RETURN);
        tInit.visitMaxs(1, 1);
        tInit.visitEnd();

        MethodVisitor tCompute = taskCw.visitMethod(Opcodes.ACC_PROTECTED, "compute", "()Ljava/lang/Object;", null, null);
        tCompute.visitCode();
        tCompute.visitMethodInsn(Opcodes.INVOKESTATIC, "java/lang/Thread", "currentThread", "()Ljava/lang/Thread;", false);
        tCompute.visitTypeInsn(Opcodes.INSTANCEOF, "dev/rewind/rt/RewindThread");
        Label notRewind = new Label();
        tCompute.visitJumpInsn(Opcodes.IFEQ, notRewind);
        tCompute.visitLdcInsn("custom-fj-ok");
        tCompute.visitInsn(Opcodes.ARETURN);
        tCompute.visitLabel(notRewind);
        tCompute.visitLdcInsn("unmanaged-thread");
        tCompute.visitInsn(Opcodes.ARETURN);
        tCompute.visitMaxs(1, 1);
        tCompute.visitEnd();
        taskCw.visitEnd();
        byte[] rawTaskBytes = taskCw.toByteArray();

        // 2) Build sample/CustomFjCaller calling CustomRecursiveTask.fork() and CustomRecursiveTask.join()
        String callerInternal = "sample/CustomFjCaller";
        ClassWriter callerCw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        callerCw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, callerInternal, null, "java/lang/Object", null);

        MethodVisitor runMv = callerCw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "forkAndJoin", "()Ljava/lang/Object;", null, null);
        runMv.visitCode();
        runMv.visitTypeInsn(Opcodes.NEW, taskInternal);
        runMv.visitInsn(Opcodes.DUP);
        runMv.visitMethodInsn(Opcodes.INVOKESPECIAL, taskInternal, "<init>", "()V", false);
        runMv.visitVarInsn(Opcodes.ASTORE, 0);
        runMv.visitVarInsn(Opcodes.ALOAD, 0);
        runMv.visitMethodInsn(Opcodes.INVOKEVIRTUAL, taskInternal, "fork",
                "()Ljava/util/concurrent/ForkJoinTask;", false);
        runMv.visitInsn(Opcodes.POP);
        runMv.visitVarInsn(Opcodes.ALOAD, 0);
        runMv.visitMethodInsn(Opcodes.INVOKEVIRTUAL, taskInternal, "join",
                "()Ljava/lang/Object;", false);
        runMv.visitInsn(Opcodes.ARETURN);
        runMv.visitMaxs(2, 1);
        runMv.visitEnd();

        emitMethodRef(callerCw, "forkRef", "()Ljava/util/function/Function;", "apply",
                "()Ljava/util/function/Function;",
                Type.getMethodType("(Ljava/lang/Object;)Ljava/lang/Object;"),
                new Handle(Opcodes.H_INVOKEVIRTUAL, taskInternal, "fork", "()Ljava/util/concurrent/ForkJoinTask;", false),
                Type.getMethodType("(L" + taskInternal + ";)Ljava/util/concurrent/ForkJoinTask;"));

        emitMethodRef(callerCw, "joinRef", "()Ljava/util/function/Function;", "apply",
                "()Ljava/util/function/Function;",
                Type.getMethodType("(Ljava/lang/Object;)Ljava/lang/Object;"),
                new Handle(Opcodes.H_INVOKEVIRTUAL, taskInternal, "join", "()Ljava/lang/Object;", false),
                Type.getMethodType("(L" + taskInternal + ";)Ljava/lang/Object;"));
        callerCw.visitEnd();
        byte[] rawCallerBytes = callerCw.toByteArray();

        // ClassLoader exposing rawTaskBytes as a resource so FieldMetaCache walks CustomRecursiveTask -> RecursiveTask -> ForkJoinTask
        ClassLoader metaLoader = new ClassLoader(HardeningAgentTest.class.getClassLoader()) {
            @Override
            public InputStream getResourceAsStream(String name) {
                if ((taskInternal + ".class").equals(name)) {
                    return new ByteArrayInputStream(rawTaskBytes);
                }
                return super.getResourceAsStream(name);
            }
        };

        FieldMetaCache fmc = new FieldMetaCache();
        assertTrue(fmc.isForkJoinTaskClass(metaLoader, "java/util/concurrent/ForkJoinTask"));
        assertTrue(fmc.isForkJoinTaskClass(metaLoader, "java/util/concurrent/RecursiveTask"));
        assertTrue(fmc.isForkJoinTaskClass(metaLoader, "java/util/concurrent/RecursiveAction"));
        assertTrue(fmc.isForkJoinTaskClass(metaLoader, "java/util/concurrent/CountedCompleter"));
        assertTrue(fmc.isForkJoinTaskClass(metaLoader, taskInternal));
        assertFalse(fmc.isForkJoinTaskClass(metaLoader, "java/util/ArrayList"));

        RewindClassTransformer transformer = new RewindClassTransformer();
        byte[] transformedTask = transformer.transform(null, metaLoader, taskInternal, null, null, rawTaskBytes);
        byte[] transformedCaller = transformer.transform(null, metaLoader, callerInternal, null, null, rawCallerBytes);
        assertNotNull(transformedTask);
        assertNotNull(transformedCaller);

        // Verify forkJoinTaskFork & forkJoinTaskJoin hooks were emitted in forkAndJoin
        List<String> hookCalls = new ArrayList<>();
        new ClassReader(transformedCaller).accept(new ClassVisitor(Opcodes.ASM9) {
            @Override
            public MethodVisitor visitMethod(int access, String name, String descriptor, String signature, String[] exceptions) {
                if (!"forkAndJoin".equals(name)) return null;
                return new MethodVisitor(Opcodes.ASM9) {
                    @Override
                    public void visitMethodInsn(int opcode, String owner, String mName, String desc, boolean isInterface) {
                        if ("dev/rewind/rt/RewindHooks".equals(owner)) {
                            hookCalls.add(mName);
                        }
                    }
                };
            }
        }, 0);
        assertEquals(List.of("forkJoinTaskFork", "forkJoinTaskJoin"), hookCalls);

        ClassLoader runtimeCl = new ClassLoader(HardeningAgentTest.class.getClassLoader()) {
            @Override
            protected Class<?> findClass(String name) throws ClassNotFoundException {
                if ("sample.CustomRecursiveTask".equals(name)) {
                    return defineClass(name, transformedTask, 0, transformedTask.length);
                }
                if ("sample.CustomFjCaller".equals(name)) {
                    return defineClass(name, transformedCaller, 0, transformedCaller.length);
                }
                throw new ClassNotFoundException(name);
            }
        };
        Class<?> taskCls = runtimeCl.loadClass("sample.CustomRecursiveTask");
        Class<?> callerCls = runtimeCl.loadClass("sample.CustomFjCaller");

        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("fj-subclass");
        cfg.seed = 77L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            assertEquals("custom-fj-ok", callerCls.getMethod("forkAndJoin").invoke(null));

            @SuppressWarnings("unchecked")
            Function<Object, Object> forkRef = (Function<Object, Object>) callerCls.getMethod("forkRef").invoke(null);
            @SuppressWarnings("unchecked")
            Function<Object, Object> joinRef = (Function<Object, Object>) callerCls.getMethod("joinRef").invoke(null);
            Object task2 = taskCls.getConstructor().newInstance();
            assertSame(task2, forkRef.apply(task2));
            assertEquals("custom-fj-ok", joinRef.apply(task2));
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    @Test
    void groovyReferenceManagerExcludedAndAssertTimeoutPreemptivelyExempted() throws Exception {
        assertTrue(RewindClassTransformer.isExcluded("org/codehaus/groovy/util/ReferenceManager"));
        assertTrue(RewindClassTransformer.isExcluded("org/codehaus/groovy/util/ReferenceManager$ThreadedReferenceManager"));
        assertFalse(RewindClassTransformer.isExcluded("org/codehaus/groovy/runtime/DefaultGroovyMethods"));

        assertFalse(RewindClassTransformer.isExcluded("org/junit/jupiter/api/AssertTimeoutPreemptively"));
        assertFalse(RewindClassTransformer.isExcluded("org/junit/jupiter/api/AssertTimeoutPreemptively$TimeoutThreadFactory"));
        assertTrue(RewindClassTransformer.isExcluded("org/junit/jupiter/api/Assertions"));
        assertTrue(RewindClassTransformer.isExcluded("com/intellij/rt/coverage/instrumentation/CoverageRuntime"));
        assertTrue(RewindClassTransformer.isExcluded("com/intellij/rt/coverage/data/ProjectData"));

        RewindClassTransformer transformer = new RewindClassTransformer();

        ClassWriter refCw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        refCw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, "org/codehaus/groovy/util/ReferenceManager", null, "java/lang/Object", null);
        MethodVisitor refMv = refCw.visitMethod(Opcodes.ACC_PUBLIC, "<init>", "()V", null, null);
        refMv.visitCode();
        refMv.visitVarInsn(Opcodes.ALOAD, 0);
        refMv.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/Object", "<init>", "()V", false);
        refMv.visitInsn(Opcodes.RETURN);
        refMv.visitMaxs(1, 1);
        refMv.visitEnd();
        refCw.visitEnd();
        assertNull(transformer.transform(null, HardeningAgentTest.class.getClassLoader(),
                "org/codehaus/groovy/util/ReferenceManager", null, null, refCw.toByteArray()));

        ClassWriter timeoutCw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        timeoutCw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, "org/junit/jupiter/api/AssertTimeoutPreemptively", null, "java/lang/Object", null);
        MethodVisitor toMv = timeoutCw.visitMethod(Opcodes.ACC_PUBLIC, "<init>", "()V", null, null);
        toMv.visitCode();
        toMv.visitVarInsn(Opcodes.ALOAD, 0);
        toMv.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/Object", "<init>", "()V", false);
        toMv.visitInsn(Opcodes.RETURN);
        toMv.visitMaxs(1, 1);
        toMv.visitEnd();
        timeoutCw.visitEnd();
        assertNotNull(transformer.transform(null, HardeningAgentTest.class.getClassLoader(),
                "org/junit/jupiter/api/AssertTimeoutPreemptively", null, null, timeoutCw.toByteArray()));
    }

    private static void emitFactoryRefMethod(
            ClassWriter cw,
            String methodName,
            String returnDesc,
            String samMethodName,
            String samErasureDesc,
            String samInstantiatedDesc,
            String targetMethodName,
            String targetMethodDesc) {
        Handle metafactory = new Handle(
                Opcodes.H_INVOKESTATIC,
                "java/lang/invoke/LambdaMetafactory",
                "metafactory",
                "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/invoke/MethodType;"
                        + "Ljava/lang/invoke/MethodType;Ljava/lang/invoke/MethodHandle;"
                        + "Ljava/lang/invoke/MethodType;)Ljava/lang/invoke/CallSite;",
                false);
        MethodVisitor mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                methodName, "()" + returnDesc, null, null);
        mv.visitCode();
        mv.visitInvokeDynamicInsn(
                samMethodName,
                "()" + returnDesc,
                metafactory,
                Type.getMethodType(samErasureDesc),
                new Handle(Opcodes.H_INVOKESTATIC, "java/util/concurrent/Executors", targetMethodName, targetMethodDesc, false),
                Type.getMethodType(samInstantiatedDesc));
        mv.visitInsn(Opcodes.ARETURN);
        mv.visitMaxs(1, 0);
        mv.visitEnd();
    }

    @Test
    @SuppressWarnings("unchecked")
    void executorsFactoryMethodReferencesRewriteToRewindHooks(@TempDir Path dir) throws Exception {
        String binName = "sample.ExecutorsMethodRefs";
        String intName = binName.replace('.', '/');

        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, intName, null, "java/lang/Object", null);

        emitFactoryRefMethod(cw, "cachedRef", "Ljava/util/function/Supplier;", "get",
                "()Ljava/lang/Object;", "()Ljava/util/concurrent/ExecutorService;",
                "newCachedThreadPool", "()Ljava/util/concurrent/ExecutorService;");
        emitFactoryRefMethod(cw, "fixedRef", "Ljava/util/function/IntFunction;", "apply",
                "(I)Ljava/lang/Object;", "(I)Ljava/util/concurrent/ExecutorService;",
                "newFixedThreadPool", "(I)Ljava/util/concurrent/ExecutorService;");
        emitFactoryRefMethod(cw, "singleRef", "Ljava/util/function/Supplier;", "get",
                "()Ljava/lang/Object;", "()Ljava/util/concurrent/ExecutorService;",
                "newSingleThreadExecutor", "()Ljava/util/concurrent/ExecutorService;");
        emitFactoryRefMethod(cw, "scheduledRef", "Ljava/util/function/IntFunction;", "apply",
                "(I)Ljava/lang/Object;", "(I)Ljava/util/concurrent/ScheduledExecutorService;",
                "newScheduledThreadPool", "(I)Ljava/util/concurrent/ScheduledExecutorService;");
        emitFactoryRefMethod(cw, "singleScheduledRef", "Ljava/util/function/Supplier;", "get",
                "()Ljava/lang/Object;", "()Ljava/util/concurrent/ScheduledExecutorService;",
                "newSingleThreadScheduledExecutor", "()Ljava/util/concurrent/ScheduledExecutorService;");
        emitFactoryRefMethod(cw, "virtualRef", "Ljava/util/function/Supplier;", "get",
                "()Ljava/lang/Object;", "()Ljava/util/concurrent/ExecutorService;",
                "newVirtualThreadPerTaskExecutor", "()Ljava/util/concurrent/ExecutorService;");
        cw.visitEnd();

        RewindClassTransformer transformer = new RewindClassTransformer();
        byte[] transformed = transformer.transform(
                null, HardeningAgentTest.class.getClassLoader(), intName, null, null, cw.toByteArray());
        assertNotNull(transformed);
        Class<?> sample = defineClass(binName, transformed, HardeningAgentTest.class.getClassLoader());

        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("executors-method-refs");
        cfg.seed = 313L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        List<ExecutorService> toShutdown = new ArrayList<>();
        try {
            Supplier<ExecutorService> cachedRef = (Supplier<ExecutorService>) sample.getMethod("cachedRef").invoke(null);
            IntFunction<ExecutorService> fixedRef = (IntFunction<ExecutorService>) sample.getMethod("fixedRef").invoke(null);
            Supplier<ExecutorService> singleRef = (Supplier<ExecutorService>) sample.getMethod("singleRef").invoke(null);
            IntFunction<ScheduledExecutorService> scheduledRef =
                    (IntFunction<ScheduledExecutorService>) sample.getMethod("scheduledRef").invoke(null);
            Supplier<ScheduledExecutorService> singleScheduledRef =
                    (Supplier<ScheduledExecutorService>) sample.getMethod("singleScheduledRef").invoke(null);
            Supplier<ExecutorService> virtualRef = (Supplier<ExecutorService>) sample.getMethod("virtualRef").invoke(null);

            ExecutorService cached = cachedRef.get();
            ExecutorService fixed = fixedRef.apply(2);
            ExecutorService single = singleRef.get();
            ScheduledExecutorService scheduled = scheduledRef.apply(2);
            ScheduledExecutorService singleScheduled = singleScheduledRef.get();
            ExecutorService virtual = virtualRef.get();

            toShutdown.addAll(List.of(cached, fixed, single, scheduled, singleScheduled, virtual));

            assertInstanceOf(RewindThreadPoolExecutor.class, cached);
            assertInstanceOf(RewindThreadPoolExecutor.class, fixed);
            assertInstanceOf(RewindExecutor.class, single);
            assertInstanceOf(RewindScheduledThreadPoolExecutor.class, scheduled);
            assertInstanceOf(RewindScheduledThreadPoolExecutor.class, singleScheduled);
            assertInstanceOf(RewindExecutor.class, virtual);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            for (ExecutorService es : toShutdown) {
                es.shutdownNow();
            }
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    @Test
    void runnerEndSessionSafelySwallowsErrorsAndReturnsFallbackExitCode(@TempDir Path dir) throws Exception {
        assertEquals(0, RewindRunner.endSessionSafely(null, null));
        assertEquals(1, RewindRunner.endSessionSafely(null, new RuntimeException("boom")));

        // An unstarted/already-ended scheduler whose endSession throws must not prevent halt exit code resolution
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("runner-safe-end");
        cfg.seed = 414L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        assertEquals(0, RewindRunner.endSessionSafely(sched, null));
        // Second endSession call returns cleanly or swallows any state error without throwing
        assertDoesNotThrow(() -> RewindRunner.endSessionSafely(sched, new AssertionError("fail")));
        assertEquals(1, RewindRunner.endSessionSafely(null, new AssertionError("fail")));
    }

    @Test
    @SuppressWarnings("unchecked")
    void rewritesStampedLockExchangerPipedStreamsAndSubmissionPublisherInBytecodeAndMethodRefs(@TempDir Path dir)
            throws Exception {
        String intName = "sample/Task2RewritesSample";
        String binName = "sample.Task2RewritesSample";
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, intName, null, "java/lang/Object", null);

        // Direct constructors
        emitNoArgNew(cw, "newStampedLock", "Ljava/util/concurrent/locks/StampedLock;",
                "java/util/concurrent/locks/StampedLock");
        emitNoArgNew(cw, "newExchanger", "Ljava/util/concurrent/Exchanger;",
                "java/util/concurrent/Exchanger");
        emitNoArgNew(cw, "newPipedIn", "Ljava/io/PipedInputStream;",
                "java/io/PipedInputStream");
        emitNoArgNew(cw, "newPipedOut", "Ljava/io/PipedOutputStream;",
                "java/io/PipedOutputStream");
        emitNoArgNew(cw, "newSubmissionPublisher", "Ljava/util/concurrent/SubmissionPublisher;",
                "java/util/concurrent/SubmissionPublisher");

        // Method refs (H_NEWINVOKESPECIAL)
        emitMethodRef(cw, "stampedLockCtorRef", "()Ljava/util/function/Supplier;", "get",
                "()Ljava/util/function/Supplier;",
                Type.getMethodType("()Ljava/lang/Object;"),
                new Handle(Opcodes.H_NEWINVOKESPECIAL, "java/util/concurrent/locks/StampedLock", "<init>", "()V", false),
                Type.getMethodType("()Ljava/util/concurrent/locks/StampedLock;"));
        emitMethodRef(cw, "exchangerCtorRef", "()Ljava/util/function/Supplier;", "get",
                "()Ljava/util/function/Supplier;",
                Type.getMethodType("()Ljava/lang/Object;"),
                new Handle(Opcodes.H_NEWINVOKESPECIAL, "java/util/concurrent/Exchanger", "<init>", "()V", false),
                Type.getMethodType("()Ljava/util/concurrent/Exchanger;"));
        emitMethodRef(cw, "pipedInCtorRef", "()Ljava/util/function/Supplier;", "get",
                "()Ljava/util/function/Supplier;",
                Type.getMethodType("()Ljava/lang/Object;"),
                new Handle(Opcodes.H_NEWINVOKESPECIAL, "java/io/PipedInputStream", "<init>", "()V", false),
                Type.getMethodType("()Ljava/io/PipedInputStream;"));
        emitMethodRef(cw, "pipedOutCtorRef", "()Ljava/util/function/Supplier;", "get",
                "()Ljava/util/function/Supplier;",
                Type.getMethodType("()Ljava/lang/Object;"),
                new Handle(Opcodes.H_NEWINVOKESPECIAL, "java/io/PipedOutputStream", "<init>", "()V", false),
                Type.getMethodType("()Ljava/io/PipedOutputStream;"));
        emitMethodRef(cw, "pubCtorRef", "()Ljava/util/function/Supplier;", "get",
                "()Ljava/util/function/Supplier;",
                Type.getMethodType("()Ljava/lang/Object;"),
                new Handle(Opcodes.H_NEWINVOKESPECIAL, "java/util/concurrent/SubmissionPublisher", "<init>", "()V", false),
                Type.getMethodType("()Ljava/util/concurrent/SubmissionPublisher;"));

        cw.visitEnd();
        byte[] transformed = new RewindClassTransformer().transform(
                null, HardeningAgentTest.class.getClassLoader(), intName, null, null, cw.toByteArray());
        assertNotNull(transformed);
        Class<?> sample = defineClass(binName, transformed, HardeningAgentTest.class.getClassLoader());

        assertInstanceOf(RewindStampedLock.class, sample.getMethod("newStampedLock").invoke(null));
        assertInstanceOf(RewindExchanger.class, sample.getMethod("newExchanger").invoke(null));
        assertInstanceOf(RewindPipedInputStream.class, sample.getMethod("newPipedIn").invoke(null));
        assertInstanceOf(RewindPipedOutputStream.class, sample.getMethod("newPipedOut").invoke(null));

        assertInstanceOf(RewindStampedLock.class, ((Supplier<StampedLock>) sample.getMethod("stampedLockCtorRef").invoke(null)).get());
        assertInstanceOf(RewindExchanger.class, ((Supplier<Exchanger<?>>) sample.getMethod("exchangerCtorRef").invoke(null)).get());
        assertInstanceOf(RewindPipedInputStream.class, ((Supplier<PipedInputStream>) sample.getMethod("pipedInCtorRef").invoke(null)).get());
        assertInstanceOf(RewindPipedOutputStream.class, ((Supplier<PipedOutputStream>) sample.getMethod("pipedOutCtorRef").invoke(null)).get());

        // SubmissionPublisher created via direct ctor and method ref delivers cooperatively on RewindThread
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("submission-publisher");
        cfg.seed = 501L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            SubmissionPublisher<String> pub = (SubmissionPublisher<String>) sample.getMethod("newSubmissionPublisher").invoke(null);
            SubmissionPublisher<String> pub2 = ((Supplier<SubmissionPublisher<String>>) sample.getMethod("pubCtorRef").invoke(null)).get();
            List<String> received = java.util.Collections.synchronizedList(new ArrayList<>());
            RewindCountDownLatch done = new RewindCountDownLatch(2);
            Flow.Subscriber<String> sub = new Flow.Subscriber<>() {
                @Override
                public void onSubscribe(Flow.Subscription s) {
                    s.request(Long.MAX_VALUE);
                }

                @Override
                public void onNext(String item) {
                    assertInstanceOf(RewindThread.class, Thread.currentThread());
                    received.add(item);
                }

                @Override
                public void onError(Throwable t) {
                    done.countDown();
                }

                @Override
                public void onComplete() {
                    done.countDown();
                }
            };
            pub.subscribe(sub);
            pub2.subscribe(sub);
            pub.submit("a");
            pub2.submit("b");
            pub.close();
            pub2.close();
            assertTrue(done.await(2L, TimeUnit.SECONDS));
            assertEquals(2, received.size());
            assertTrue(received.containsAll(List.of("a", "b")));
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }

    private static void emitNoArgNew(ClassWriter cw, String methodName, String retDesc, String owner) {
        MethodVisitor mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                methodName, "()" + retDesc, null, null);
        mv.visitCode();
        mv.visitTypeInsn(Opcodes.NEW, owner);
        mv.visitInsn(Opcodes.DUP);
        mv.visitMethodInsn(Opcodes.INVOKESPECIAL, owner, "<init>", "()V", false);
        mv.visitInsn(Opcodes.ARETURN);
        mv.visitMaxs(2, 0);
        mv.visitEnd();
    }

    @Test
    @SuppressWarnings("unchecked")
    void rewritesCleanerCreateReferenceQueueRemoveAndThreadBuilderMethodRefs(@TempDir Path dir) throws Exception {
        String intName = "sample/CleanerRqBuilderSample";
        String binName = "sample.CleanerRqBuilderSample";
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, intName, null, "java/lang/Object", null);

        // callCleanerCreate(ThreadFactory) -> Cleaner
        MethodVisitor cc = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "callCleanerCreate", "(Ljava/util/concurrent/ThreadFactory;)Ljava/lang/ref/Cleaner;", null, null);
        cc.visitCode();
        cc.visitVarInsn(Opcodes.ALOAD, 0);
        cc.visitMethodInsn(Opcodes.INVOKESTATIC, "java/lang/ref/Cleaner", "create",
                "(Ljava/util/concurrent/ThreadFactory;)Ljava/lang/ref/Cleaner;", false);
        cc.visitInsn(Opcodes.ARETURN);
        cc.visitMaxs(1, 1);
        cc.visitEnd();

        // callRqRemove(ReferenceQueue) -> Reference
        MethodVisitor rq0 = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "callRqRemove", "(Ljava/lang/ref/ReferenceQueue;)Ljava/lang/ref/Reference;",
                null, new String[]{"java/lang/InterruptedException"});
        rq0.visitCode();
        rq0.visitVarInsn(Opcodes.ALOAD, 0);
        rq0.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/ref/ReferenceQueue", "remove",
                "()Ljava/lang/ref/Reference;", false);
        rq0.visitInsn(Opcodes.ARETURN);
        rq0.visitMaxs(1, 1);
        rq0.visitEnd();

        // callRqRemoveTimed(ReferenceQueue, long) -> Reference
        MethodVisitor rq1 = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "callRqRemoveTimed", "(Ljava/lang/ref/ReferenceQueue;J)Ljava/lang/ref/Reference;",
                null, new String[]{"java/lang/InterruptedException"});
        rq1.visitCode();
        rq1.visitVarInsn(Opcodes.ALOAD, 0);
        rq1.visitVarInsn(Opcodes.LLOAD, 1);
        rq1.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/ref/ReferenceQueue", "remove",
                "(J)Ljava/lang/ref/Reference;", false);
        rq1.visitInsn(Opcodes.ARETURN);
        rq1.visitMaxs(3, 3);
        rq1.visitEnd();

        // ReferenceQueue::remove method ref
        emitMethodRef(cw, "rqRemoveRef", "()Ljava/util/function/Function;", "apply",
                "()Ljava/util/function/Function;",
                Type.getMethodType("(Ljava/lang/Object;)Ljava/lang/Object;"),
                new Handle(Opcodes.H_INVOKEVIRTUAL, "java/lang/ref/ReferenceQueue", "remove",
                        "()Ljava/lang/ref/Reference;", false),
                Type.getMethodType("(Ljava/lang/ref/ReferenceQueue;)Ljava/lang/ref/Reference;"));

        // Thread.Builder method refs (H_INVOKEINTERFACE)
        emitMethodRef(cw, "builderStartRef", "()Ljava/util/function/BiFunction;", "apply",
                "()Ljava/util/function/BiFunction;",
                Type.getMethodType("(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;"),
                new Handle(Opcodes.H_INVOKEINTERFACE, "java/lang/Thread$Builder$OfVirtual", "start",
                        "(Ljava/lang/Runnable;)Ljava/lang/Thread;", true),
                Type.getMethodType("(Ljava/lang/Thread$Builder$OfVirtual;Ljava/lang/Runnable;)Ljava/lang/Thread;"));
        emitMethodRef(cw, "builderUnstartedRef", "()Ljava/util/function/BiFunction;", "apply",
                "()Ljava/util/function/BiFunction;",
                Type.getMethodType("(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;"),
                new Handle(Opcodes.H_INVOKEINTERFACE, "java/lang/Thread$Builder$OfPlatform", "unstarted",
                        "(Ljava/lang/Runnable;)Ljava/lang/Thread;", true),
                Type.getMethodType("(Ljava/lang/Thread$Builder$OfPlatform;Ljava/lang/Runnable;)Ljava/lang/Thread;"));
        emitMethodRef(cw, "builderFactoryRef", "()Ljava/util/function/Function;", "apply",
                "()Ljava/util/function/Function;",
                Type.getMethodType("(Ljava/lang/Object;)Ljava/lang/Object;"),
                new Handle(Opcodes.H_INVOKEINTERFACE, "java/lang/Thread$Builder", "factory",
                        "()Ljava/util/concurrent/ThreadFactory;", true),
                Type.getMethodType("(Ljava/lang/Thread$Builder;)Ljava/util/concurrent/ThreadFactory;"));

        cw.visitEnd();
        byte[] transformed = new RewindClassTransformer().transform(
                null, HardeningAgentTest.class.getClassLoader(), intName, null, null, cw.toByteArray());
        assertNotNull(transformed);

        // Verify Thread$Builder* and ReferenceQueue::remove lambda handles were rewritten in bytecode
        List<Handle> indyImplHandles = new ArrayList<>();
        new ClassReader(transformed).accept(new ClassVisitor(Opcodes.ASM9) {
            @Override
            public MethodVisitor visitMethod(int access, String name, String desc, String sig, String[] ex) {
                return new MethodVisitor(Opcodes.ASM9) {
                    @Override
                    public void visitInvokeDynamicInsn(String n, String d, Handle bsm, Object... bsmArgs) {
                        for (Object arg : bsmArgs) {
                            if (arg instanceof Handle) {
                                indyImplHandles.add((Handle) arg);
                            }
                        }
                    }
                };
            }
        }, 0);
        assertTrue(indyImplHandles.stream().anyMatch(h ->
                "dev/rewind/rt/RewindHooks".equals(h.getOwner()) && "builderStart".equals(h.getName())));
        assertTrue(indyImplHandles.stream().anyMatch(h ->
                "dev/rewind/rt/RewindHooks".equals(h.getOwner()) && "builderUnstarted".equals(h.getName())));
        assertTrue(indyImplHandles.stream().anyMatch(h ->
                "dev/rewind/rt/RewindHooks".equals(h.getOwner()) && "builderFactory".equals(h.getName())));
        assertTrue(indyImplHandles.stream().anyMatch(h ->
                "dev/rewind/rt/RewindHooks".equals(h.getOwner()) && "referenceQueueRemove".equals(h.getName())));

        // Verify ReferenceQueue subclass calling super.remove() is rewritten to referenceQueueRemoveSuper
        String subIntName = "sample/SubReferenceQueueSample";
        ClassWriter subCw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        subCw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, subIntName, null, "java/lang/ref/ReferenceQueue", null);
        MethodVisitor subInit = subCw.visitMethod(Opcodes.ACC_PUBLIC, "<init>", "()V", null, null);
        subInit.visitCode();
        subInit.visitVarInsn(Opcodes.ALOAD, 0);
        subInit.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/ref/ReferenceQueue", "<init>", "()V", false);
        subInit.visitInsn(Opcodes.RETURN);
        subInit.visitMaxs(1, 1);
        subInit.visitEnd();
        MethodVisitor subRem = subCw.visitMethod(Opcodes.ACC_PUBLIC, "remove", "()Ljava/lang/ref/Reference;",
                null, new String[]{"java/lang/InterruptedException"});
        subRem.visitCode();
        subRem.visitVarInsn(Opcodes.ALOAD, 0);
        subRem.visitMethodInsn(Opcodes.INVOKESPECIAL, "java/lang/ref/ReferenceQueue", "remove",
                "()Ljava/lang/ref/Reference;", false);
        subRem.visitInsn(Opcodes.ARETURN);
        subRem.visitMaxs(1, 1);
        subRem.visitEnd();
        subCw.visitEnd();
        byte[] transformedSub = new RewindClassTransformer().transform(
                null, HardeningAgentTest.class.getClassLoader(), subIntName, null, null, subCw.toByteArray());
        assertNotNull(transformedSub);
        AtomicBoolean sawSuperHook = new AtomicBoolean(false);
        new ClassReader(transformedSub).accept(new ClassVisitor(Opcodes.ASM9) {
            @Override
            public MethodVisitor visitMethod(int access, String name, String desc, String sig, String[] ex) {
                return new MethodVisitor(Opcodes.ASM9) {
                    @Override
                    public void visitMethodInsn(int op, String owner, String mName, String mDesc, boolean itf) {
                        if ("dev/rewind/rt/RewindHooks".equals(owner)
                                && "referenceQueueRemoveSuper".equals(mName)) {
                            sawSuperHook.set(true);
                        }
                    }
                };
            }
        }, 0);
        assertTrue(sawSuperHook.get());

        // Execute Cleaner.create and ReferenceQueue.remove in an active session
        Class<?> sample = defineClass(binName, transformed, HardeningAgentTest.class.getClassLoader());
        Class<?> subRqClass = defineClass("sample.SubReferenceQueueSample", transformedSub, HardeningAgentTest.class.getClassLoader());

        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("cleaner-rq-agent");
        cfg.seed = 502L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            AtomicReference<RewindThread> createdCleaner = new AtomicReference<>();
            ThreadFactory tf = r -> {
                RewindThread t = new RewindThread(r, "agent-cleaner");
                createdCleaner.set(t);
                return t;
            };
            Cleaner cleaner = (Cleaner) sample.getMethod("callCleanerCreate", ThreadFactory.class).invoke(null, tf);
            assertNotNull(createdCleaner.get());
            assertTrue(createdCleaner.get().isInternalJvmBypass());
            RewindCountDownLatch cleanLatch = new RewindCountDownLatch(1);
            cleaner.register(new Object(), cleanLatch::countDown).clean();
            assertTrue(cleanLatch.await(1L, TimeUnit.SECONDS));

            ReferenceQueue<Object> rq = new ReferenceQueue<>();
            assertNull(sample.getMethod("callRqRemoveTimed", ReferenceQueue.class, long.class).invoke(null, rq, 20L));
            Object obj = new Object();
            WeakReference<Object> wr = new WeakReference<>(obj, rq);
            wr.enqueue();
            assertSame(wr, sample.getMethod("callRqRemove", ReferenceQueue.class).invoke(null, rq));

            ReferenceQueue<Object> subRq = (ReferenceQueue<Object>) subRqClass.getDeclaredConstructor().newInstance();
            WeakReference<Object> wrSub = new WeakReference<>(obj, subRq);
            wrSub.enqueue();
            assertSame(wrSub, sample.getMethod("callRqRemove", ReferenceQueue.class).invoke(null, subRq));
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            assertEquals("pass", sched.endSession(err).status);
        }
    }
}
