package dev.rewind;

import dev.rewind.agent.BytecodeCache;
import dev.rewind.agent.ClassSummaryIndex;
import dev.rewind.agent.RewindClassTransformer;
import dev.rewind.rt.EventLog;
import dev.rewind.rt.EventLog.CanonicalEvent;
import dev.rewind.rt.RewindArrayBlockingQueue;
import dev.rewind.rt.RewindCountDownLatch;
import dev.rewind.rt.RewindDelayQueue;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindInstrumentationCoverage;
import dev.rewind.rt.RewindLinkedBlockingDeque;
import dev.rewind.rt.RewindLinkedBlockingQueue;
import dev.rewind.rt.RewindLinkedTransferQueue;
import dev.rewind.rt.RewindPriorityBlockingQueue;
import dev.rewind.rt.RewindScheduledThreadPoolExecutor;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindStaticUndoLog;
import dev.rewind.rt.RewindThread;
import dev.rewind.rt.RewindThreadPoolExecutor;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;
import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassVisitor;
import org.objectweb.asm.Handle;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;
import org.objectweb.asm.Type;

import javax.tools.JavaCompiler;
import javax.tools.JavaFileObject;
import javax.tools.StandardJavaFileManager;
import javax.tools.ToolProvider;
import java.io.ByteArrayInputStream;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStreamWriter;
import java.lang.reflect.Method;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.Comparator;
import java.util.HashMap;
import java.util.Iterator;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Objects;
import java.util.concurrent.BlockingQueue;
import java.util.concurrent.Delayed;
import java.util.concurrent.FutureTask;
import java.util.concurrent.ScheduledFuture;
import java.util.concurrent.ThreadFactory;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicLong;
import java.util.concurrent.atomic.AtomicReference;

import static org.junit.jupiter.api.Assertions.*;

@Timeout(90)
public class WaveADJvmFixesTest {

    private static final String[] PROPS = {
            "rewind.bytecodeCacheDir", "rewind.bytecodeCache", "rewind.jarCacheDir",
            "rewind.granularity", "rewind.staleReads", "rewind.lineSteps", "rewind.staticUndoLog",
            "rewind.classSummaryFile", "rewind.targetBciSet", "rewind.teardownJoinMs"
    };

    private final Map<String, String> savedProps = new HashMap<>();

    private static final class MapResourceClassLoader extends ClassLoader {
        private final Map<String, byte[]> rawBytes;
        private final Map<String, byte[]> transformedBytes;

        MapResourceClassLoader(
                ClassLoader parent,
                Map<String, byte[]> rawBytes,
                Map<String, byte[]> transformedBytes
        ) {
            super(parent);
            this.rawBytes = rawBytes;
            this.transformedBytes = transformedBytes;
        }

        @Override
        public InputStream getResourceAsStream(String name) {
            byte[] raw = rawBytes.get(name);
            if (raw != null) {
                return new ByteArrayInputStream(raw);
            }
            return super.getResourceAsStream(name);
        }

        @Override
        protected Class<?> findClass(String name) throws ClassNotFoundException {
            String internal = name.replace('.', '/');
            byte[] bytes = transformedBytes.get(internal);
            if (bytes != null) {
                return defineClass(name, bytes, 0, bytes.length);
            }
            throw new ClassNotFoundException(name);
        }
    }

    @FunctionalInterface
    private interface SessionBody {
        void run(RewindScheduler sched) throws Throwable;
    }

    @FunctionalInterface
    private interface ThrowingRunnable {
        void run() throws Throwable;
    }

    private static RewindThread spawn(String name, ThrowingRunnable body) {
        RewindThread t = new RewindThread(() -> {
            try {
                body.run();
            } catch (RuntimeException | Error e) {
                throw e;
            } catch (Throwable t1) {
                throw new RuntimeException(t1);
            }
        }, name);
        t.start();
        return t;
    }

    @BeforeEach
    void saveState() {
        for (String p : PROPS) {
            savedProps.put(p, System.getProperty(p));
            System.clearProperty(p);
        }
        Thread.interrupted();
        resetState();
    }

    @AfterEach
    void restoreState() {
        Thread.interrupted();
        for (String p : PROPS) {
            restoreProp(p, savedProps.get(p));
        }
        resetState();
    }

    private static void resetState() {
        RewindStaticUndoLog.resetForTest();
        RewindHooks.resetInvalidatedFieldsForTest();
        RewindInstrumentationCoverage.resetForTest();
        ClassSummaryIndex.resetCacheForTest();
        BytecodeCache.resetForTests();
        try {
            Method resetVh = Class.forName("dev.rewind.rt.RewindVarHandles")
                    .getDeclaredMethod("resetForTest");
            resetVh.setAccessible(true);
            resetVh.invoke(null);
        } catch (Exception e) {
            throw new AssertionError(e);
        }
    }

    private static void restoreProp(String key, String prev) {
        if (prev == null) {
            System.clearProperty(key);
        } else {
            System.setProperty(key, prev);
        }
    }

    private static byte[] transformWithLoader(
            ClassLoader loader,
            String internalName,
            byte[] rawBytes,
            String granularity,
            boolean staticUndoLog,
            boolean staleReads
    ) {
        String oldUndo = System.setProperty("rewind.staticUndoLog", Boolean.toString(staticUndoLog));
        String oldGran = System.setProperty("rewind.granularity", granularity);
        String oldStale = System.setProperty("rewind.staleReads", Boolean.toString(staleReads));
        String oldCache = System.setProperty("rewind.bytecodeCache", "false");
        try {
            byte[] transformed = new RewindClassTransformer(Collections.emptySet(), "", "")
                    .transform(loader, internalName, null, null, rawBytes);
            return transformed != null ? transformed : rawBytes;
        } finally {
            restoreProp("rewind.staticUndoLog", oldUndo);
            restoreProp("rewind.granularity", oldGran);
            restoreProp("rewind.staleReads", oldStale);
            restoreProp("rewind.bytecodeCache", oldCache);
        }
    }

    private static ClassLoader loadTransformedClasses(
            Path classesDir,
            String[] internalNames,
            String granularity,
            boolean staticUndoLog,
            boolean staleReads
    ) throws IOException {
        Map<String, byte[]> rawMap = new HashMap<>();
        Map<String, byte[]> transMap = new HashMap<>();
        MapResourceClassLoader loader = new MapResourceClassLoader(
                WaveADJvmFixesTest.class.getClassLoader(), rawMap, transMap);
        for (String internal : internalNames) {
            byte[] raw = Files.readAllBytes(classesDir.resolve(internal + ".class"));
            rawMap.put(internal + ".class", raw);
        }
        for (String internal : internalNames) {
            transMap.put(internal, transformWithLoader(
                    loader, internal, rawMap.get(internal + ".class"), granularity, staticUndoLog, staleReads));
        }
        return loader;
    }

    private static void compileSources(Path outputDir, Map<String, String> relPathToSource) throws IOException {
        Files.createDirectories(outputDir);
        List<Path> files = new ArrayList<>();
        for (Map.Entry<String, String> entry : relPathToSource.entrySet()) {
            Path p = outputDir.resolve(entry.getKey());
            Files.createDirectories(p.getParent());
            Files.writeString(p, entry.getValue(), StandardCharsets.UTF_8);
            files.add(p);
        }
        JavaCompiler compiler = ToolProvider.getSystemJavaCompiler();
        assertNotNull(compiler, "System JavaCompiler must be available");
        try (StandardJavaFileManager fm = compiler.getStandardFileManager(null, null, StandardCharsets.UTF_8)) {
            Iterable<? extends JavaFileObject> units = fm.getJavaFileObjectsFromFiles(
                    files.stream().map(Path::toFile).toList());
            ByteArrayOutputStream errBuf = new ByteArrayOutputStream();
            Boolean ok = compiler.getTask(
                    new OutputStreamWriter(errBuf, StandardCharsets.UTF_8),
                    fm,
                    null,
                    List.of("-cp", System.getProperty("java.class.path"), "-d", outputDir.toString()),
                    null,
                    units).call();
            assertTrue(Boolean.TRUE.equals(ok), "Compilation failed:\n" + errBuf.toString(StandardCharsets.UTF_8));
        }
    }

    private static RewindScheduler.SessionConfig baseConfig(Path runDir, long seed) {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = seed;
        cfg.maxSteps = 200_000L;
        return cfg;
    }

    private static final ThreadLocal<Throwable> LAST_SESSION_ERR = new ThreadLocal<>();

    private static RewindScheduler.SessionResult runSession(
            RewindScheduler.SessionConfig cfg,
            SessionBody body
    ) throws Throwable {
        LAST_SESSION_ERR.remove();
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            body.run(sched);
        } catch (Throwable t) {
            err = t;
            LAST_SESSION_ERR.set(t);
        }
        return sched.endSession(err);
    }

    private static List<CanonicalEvent> readEvents(Path runDir) throws IOException {
        return EventLog.readAll(runDir.resolve("events.jsonl"));
    }

    private static boolean hasDataRaceOn(List<CanonicalEvent> events, String fieldFragment) {
        for (CanonicalEvent ev : events) {
            if ("diag.data_race".equals(ev.op)
                    && ev.res != null
                    && (ev.res.equals(fieldFragment) || ev.res.endsWith("#" + fieldFragment))) {
                return true;
            }
        }
        return false;
    }

    private static String describe(RewindScheduler.SessionResult res) {
        if (res.failure == null) {
            return res.status;
        }
        StringBuilder sb = new StringBuilder();
        sb.append(res.status).append(": ").append(res.failure.kind).append(" - ").append(res.failure.message);
        if (res.failure.detail != null) {
            sb.append(" (detail=").append(res.failure.detail).append(")");
        }
        Throwable t = LAST_SESSION_ERR.get();
        if (t != null) {
            java.io.StringWriter sw = new java.io.StringWriter();
            t.printStackTrace(new java.io.PrintWriter(sw));
            sb.append("\n").append(sw);
        }
        return sb.toString();
    }

    private static List<String> collectMethodRefsAndCalls(byte[] classBytes) {
        List<String> out = new ArrayList<>();
        new ClassReader(classBytes).accept(new ClassVisitor(Opcodes.ASM9) {
            @Override
            public MethodVisitor visitMethod(int access, String name, String desc, String sig, String[] ex) {
                return new MethodVisitor(Opcodes.ASM9) {
                    @Override
                    public void visitMethodInsn(int op, String owner, String mName, String mDesc, boolean itf) {
                        out.add(owner + "." + mName + mDesc);
                    }

                    @Override
                    public void visitInvokeDynamicInsn(String n, String d, Handle bsm, Object... args) {
                        out.add("indy:" + d);
                        for (Object a : args) {
                            if (a instanceof Handle) {
                                Handle h = (Handle) a;
                                out.add("handle:" + h.getOwner() + "." + h.getName() + h.getDesc());
                            } else if (a instanceof Type) {
                                out.add("type:" + ((Type) a).getDescriptor());
                            }
                        }
                    }
                };
            }
        }, 0);
        return out;
    }

    private static final class DelayedTask implements Runnable, Delayed {
        final long triggerAtNs;
        final Runnable body;

        DelayedTask(long triggerAtNs, Runnable body) {
            this.triggerAtNs = triggerAtNs;
            this.body = body;
        }

        @Override
        public long getDelay(TimeUnit unit) {
            return unit.convert(triggerAtNs - RewindHooks.nanoTime(), TimeUnit.NANOSECONDS);
        }

        @Override
        public int compareTo(Delayed o) {
            if (o instanceof DelayedTask) {
                return Long.compare(this.triggerAtNs, ((DelayedTask) o).triggerAtNs);
            }
            return Long.compare(getDelay(TimeUnit.NANOSECONDS), o.getDelay(TimeUnit.NANOSECONDS));
        }

        @Override
        public void run() {
            if (body != null) {
                body.run();
            }
        }
    }

    // -------------------------------------------------------------------------
    // 1. AD-JVM-01: Array captured receivers in invokedynamic method refs (int[]::wait, etc.)
    // -------------------------------------------------------------------------

    @Test
    void arrayCapturedReceiversInMethodReferencesAdaptCleanly(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-ad01");
        Map<String, String> sources = new HashMap<>();
        sources.put("wavead/ArrayRefSample.java", ""
                + "package wavead;\n"
                + "import java.util.concurrent.atomic.AtomicBoolean;\n"
                + "import java.util.function.Consumer;\n"
                + "import java.util.function.IntSupplier;\n"
                + "import java.util.function.ToIntFunction;\n"
                + "public class ArrayRefSample {\n"
                + "    @FunctionalInterface public interface Wait0 { void run() throws InterruptedException; }\n"
                + "    @FunctionalInterface public interface Wait1 { void run(long ms) throws InterruptedException; }\n"
                + "    @FunctionalInterface public interface Wait2 { void run(long ms, int ns) throws InterruptedException; }\n"
                + "    public static void boundWait0(int[] arr, AtomicBoolean waiting, AtomicBoolean woken) throws InterruptedException {\n"
                + "        Wait0 fn = arr::wait;\n"
                + "        synchronized (arr) {\n"
                + "            waiting.set(true);\n"
                + "            fn.run();\n"
                + "            woken.set(true);\n"
                + "        }\n"
                + "    }\n"
                + "    public static void notifyPrimitiveArray(int[] arr) {\n"
                + "        Runnable n = arr::notifyAll;\n"
                + "        synchronized (arr) {\n"
                + "            n.run();\n"
                + "        }\n"
                + "    }\n"
                + "    public static void boundWait1(int[] arr, long ms) throws InterruptedException {\n"
                + "        Wait1 fn = arr::wait;\n"
                + "        synchronized (arr) {\n"
                + "            fn.run(ms);\n"
                + "        }\n"
                + "    }\n"
                + "    public static void boundWait2(String[] arr, long ms, int ns) throws InterruptedException {\n"
                + "        Wait2 fn = arr::wait;\n"
                + "        synchronized (arr) {\n"
                + "            fn.run(ms, ns);\n"
                + "        }\n"
                + "    }\n"
                + "    public static void notifyRefArraySingle(String[] arr) {\n"
                + "        Consumer<String[]> c = String[]::notifyAll;\n"
                + "        synchronized (arr) {\n"
                + "            c.accept(arr);\n"
                + "        }\n"
                + "    }\n"
                + "    public static int boundArrayHashCode(int[] arr) {\n"
                + "        IntSupplier sup = arr::hashCode;\n"
                + "        return sup.getAsInt();\n"
                + "    }\n"
                + "    public static int unboundArrayHashCode(int[] arr) {\n"
                + "        ToIntFunction<int[]> fn = int[]::hashCode;\n"
                + "        return fn.applyAsInt(arr);\n"
                + "    }\n"
                + "}\n");
        compileSources(classesDir, sources);

        byte[] raw = Files.readAllBytes(classesDir.resolve("wavead/ArrayRefSample.class"));
        byte[] transformed = transformWithLoader(
                WaveADJvmFixesTest.class.getClassLoader(), "wavead/ArrayRefSample", raw, "sync", true, false);
        List<String> refs = collectMethodRefsAndCalls(transformed);
        assertTrue(refs.stream().anyMatch(s -> s.contains("objectWait")), refs.toString());
        assertTrue(refs.stream().anyMatch(s -> s.contains("objectNotifyAll")), refs.toString());
        assertTrue(refs.stream().anyMatch(s -> s.contains("indy:(Ljava/lang/Object;)")), refs.toString());

        ClassLoader loader = loadTransformedClasses(
                classesDir,
                new String[]{
                        "wavead/ArrayRefSample",
                        "wavead/ArrayRefSample$Wait0",
                        "wavead/ArrayRefSample$Wait1",
                        "wavead/ArrayRefSample$Wait2"
                },
                "sync", true, false);
        Class<?> cls = Class.forName("wavead.ArrayRefSample", true, loader);
        Method boundWait0 = cls.getMethod("boundWait0", int[].class, AtomicBoolean.class, AtomicBoolean.class);
        Method notifyPrim = cls.getMethod("notifyPrimitiveArray", int[].class);
        Method boundWait1 = cls.getMethod("boundWait1", int[].class, long.class);
        Method boundWait2 = cls.getMethod("boundWait2", String[].class, long.class, int.class);
        Method notifyRef = cls.getMethod("notifyRefArraySingle", String[].class);
        Method boundHash = cls.getMethod("boundArrayHashCode", int[].class);
        Method unboundHash = cls.getMethod("unboundArrayHashCode", int[].class);

        long wallStart = System.nanoTime();
        RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("ad01-run"), 101L), sched -> {
            int[] arr = new int[]{1, 2, 3};
            String[] sarr = new String[]{"a"};
            AtomicBoolean waiting = new AtomicBoolean(false);
            AtomicBoolean woken = new AtomicBoolean(false);

            RewindThread waiter = spawn("ad01-waiter", () -> boundWait0.invoke(null, arr, waiting, woken));
            while (!waiting.get()) {
                RewindHooks.threadYield("AD01.java", 1);
            }
            notifyPrim.invoke(null, (Object) arr);
            RewindHooks.threadJoin(waiter, "AD01.java", 2);
            assertTrue(woken.get());

            long t0 = sched.getVirtualTimeNs();
            boundWait1.invoke(null, arr, 2_000L);
            assertTrue(sched.getVirtualTimeNs() - t0 >= 2_000_000_000L);

            t0 = sched.getVirtualTimeNs();
            boundWait2.invoke(null, sarr, 1_500L, 250_000);
            assertTrue(sched.getVirtualTimeNs() - t0 >= 1_500_250_000L);

            notifyRef.invoke(null, (Object) sarr);
            int h1 = (Integer) boundHash.invoke(null, (Object) arr);
            int h2 = (Integer) unboundHash.invoke(null, (Object) arr);
            assertEquals(h1, h2);
            assertEquals(RewindHooks.identityHashCode(arr), h1);
        });
        long wallMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - wallStart);
        assertEquals("pass", res.status, describe(res));
        assertTrue(wallMs < 4_000L, "Array method-ref waits must run in virtual time: " + wallMs + "ms");
    }

    // -------------------------------------------------------------------------
    // 2. AD-JVM-02: Deadline-aware worker waiting on DelayQueue-backed ThreadPoolExecutor
    // -------------------------------------------------------------------------

    @Test
    void delayQueueBackedThreadPoolExecutesDelayedTasksAndUpdatesDeadlines(@TempDir Path dir) throws Throwable {
        long wallStart = System.nanoTime();
        RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("ad02"), 201L), sched -> {
            // (a) Permanent core worker (core=1, keepAlive=0) must wake at earliest deadline and react to earlier head
            RewindDelayQueue<DelayedTask> dq1 = new RewindDelayQueue<>();
            @SuppressWarnings({"unchecked", "rawtypes"})
            BlockingQueue<Runnable> wq1 = (BlockingQueue) dq1;
            RewindThreadPoolExecutor exec1 = new RewindThreadPoolExecutor(1, 1, 0L, TimeUnit.MILLISECONDS, wq1);
            try {
                assertTrue(exec1.prestartCoreThread());
                // Give the prestarted worker an opportunity to enter its idle wait
                RewindHooks.threadSleep(5L, "AD02.java", 1);

                long baseNs = RewindHooks.nanoTime();
                List<String> order = Collections.synchronizedList(new ArrayList<>());
                AtomicLong secondRanNs = new AtomicLong();
                AtomicLong firstRanNs = new AtomicLong();
                RewindCountDownLatch bothDone = new RewindCountDownLatch(2);

                exec1.execute(new DelayedTask(baseNs + TimeUnit.MILLISECONDS.toNanos(500L), () -> {
                    order.add("late");
                    secondRanNs.set(RewindHooks.nanoTime());
                    bothDone.countDown();
                }));
                RewindHooks.threadSleep(10L, "AD02.java", 2);

                // Offer an earlier task directly onto RewindDelayQueue while core worker sleeps for 500ms
                dq1.offer(new DelayedTask(baseNs + TimeUnit.MILLISECONDS.toNanos(100L), () -> {
                    order.add("early");
                    firstRanNs.set(RewindHooks.nanoTime());
                    bothDone.countDown();
                }));

                assertTrue(bothDone.await(5L, TimeUnit.SECONDS), "Core worker must not deadlock on DelayQueue");
                assertEquals(Arrays.asList("early", "late"), order);
                assertTrue(firstRanNs.get() - baseNs >= TimeUnit.MILLISECONDS.toNanos(100L));
                assertTrue(firstRanNs.get() < secondRanNs.get());
                assertTrue(secondRanNs.get() - baseNs >= TimeUnit.MILLISECONDS.toNanos(500L));
            } finally {
                exec1.shutdownNow();
                assertTrue(exec1.awaitTermination(5L, TimeUnit.SECONDS));
            }

            // (b) Sole worker with keepAlive shorter than delayed task must stay alive to run it, then retire
            RewindDelayQueue<DelayedTask> dq2 = new RewindDelayQueue<>();
            @SuppressWarnings({"unchecked", "rawtypes"})
            BlockingQueue<Runnable> wq2 = (BlockingQueue) dq2;
            RewindThreadPoolExecutor exec2 = new RewindThreadPoolExecutor(0, 2, 40L, TimeUnit.MILLISECONDS, wq2);
            try {
                long t0 = RewindHooks.nanoTime();
                AtomicLong ranNs = new AtomicLong();
                RewindCountDownLatch done = new RewindCountDownLatch(1);
                exec2.execute(new DelayedTask(t0 + TimeUnit.MILLISECONDS.toNanos(250L), () -> {
                    ranNs.set(RewindHooks.nanoTime());
                    done.countDown();
                }));
                assertTrue(done.await(5L, TimeUnit.SECONDS));
                assertTrue(ranNs.get() - t0 >= TimeUnit.MILLISECONDS.toNanos(250L));
                // After queue drains, the non-core worker retires once keepAlive expires
                RewindHooks.threadSleep(80L, "AD02.java", 3);
                assertEquals(0, exec2.getPoolSize());
            } finally {
                exec2.shutdownNow();
                assertTrue(exec2.awaitTermination(5L, TimeUnit.SECONDS));
            }

            // (c) Graceful shutdown() while unexpired task remains must wake worker at deadline and terminate
            RewindDelayQueue<DelayedTask> dq3 = new RewindDelayQueue<>();
            @SuppressWarnings({"unchecked", "rawtypes"})
            BlockingQueue<Runnable> wq3 = (BlockingQueue) dq3;
            RewindThreadPoolExecutor exec3 = new RewindThreadPoolExecutor(1, 1, 0L, TimeUnit.MILLISECONDS, wq3);
            assertTrue(exec3.prestartCoreThread());
            RewindHooks.threadSleep(5L, "AD02.java", 4);
            AtomicBoolean thirdRan = new AtomicBoolean(false);
            long t3 = RewindHooks.nanoTime();
            exec3.execute(new DelayedTask(t3 + TimeUnit.MILLISECONDS.toNanos(150L), () -> thirdRan.set(true)));
            exec3.shutdown();
            assertTrue(exec3.awaitTermination(5L, TimeUnit.SECONDS));
            assertTrue(thirdRan.get());
            assertTrue(exec3.isTerminated());
            assertTrue(RewindHooks.nanoTime() - t3 >= TimeUnit.MILLISECONDS.toNanos(150L));
        });
        long wallMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - wallStart);
        assertEquals("pass", res.status, describe(res));
        assertTrue(wallMs < 4_000L, "Virtual time delay waits must be fast: " + wallMs + "ms");
    }

    // -------------------------------------------------------------------------
    // 3. AD-JVM-03: shutdownNow() returns residual unexpired DelayQueue tasks and terminates
    // -------------------------------------------------------------------------

    @Test
    void shutdownNowOnDelayQueueBackedExecutorReturnsUnexpiredTasksAndTerminates(@TempDir Path dir) throws Throwable {
        RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("ad03"), 301L), sched -> {
            RewindDelayQueue<DelayedTask> dq = new RewindDelayQueue<>();
            @SuppressWarnings({"unchecked", "rawtypes"})
            BlockingQueue<Runnable> wq = (BlockingQueue) dq;
            AtomicInteger terminatedCalls = new AtomicInteger();
            RewindThreadPoolExecutor exec = new RewindThreadPoolExecutor(1, 1, 0L, TimeUnit.MILLISECONDS, wq) {
                @Override
                protected void terminated() {
                    terminatedCalls.incrementAndGet();
                }
            };

            RewindCountDownLatch busyStarted = new RewindCountDownLatch(1);
            RewindCountDownLatch busyExit = new RewindCountDownLatch(1);
            exec.execute(() -> {
                busyStarted.countDown();
                try {
                    RewindHooks.threadSleep(5_000L, "AD03.java", 1);
                } catch (InterruptedException expected) {
                } finally {
                    busyExit.countDown();
                }
            });
            assertTrue(busyStarted.await(5L, TimeUnit.SECONDS));

            long now = RewindHooks.nanoTime();
            DelayedTask dueTask = new DelayedTask(now, () -> {});
            DelayedTask unexpired1 = new DelayedTask(now + TimeUnit.SECONDS.toNanos(5L), () -> {});
            DelayedTask unexpired2 = new DelayedTask(now + TimeUnit.SECONDS.toNanos(10L), () -> {});
            exec.execute(dueTask);
            exec.execute(unexpired1);
            exec.execute(unexpired2);

            List<Runnable> drained = exec.shutdownNow();
            assertEquals(3, drained.size(), "shutdownNow must return both due and unexpired tasks: " + drained);
            assertTrue(drained.contains(dueTask));
            assertTrue(drained.contains(unexpired1));
            assertTrue(drained.contains(unexpired2));
            assertTrue(dq.isEmpty());

            assertTrue(exec.awaitTermination(5L, TimeUnit.SECONDS));
            assertTrue(exec.isTerminated());
            assertTrue(busyExit.await(5L, TimeUnit.SECONDS));
            assertEquals(1, terminatedCalls.get());
        });
        assertEquals("pass", res.status, describe(res));
    }

    // -------------------------------------------------------------------------
    // 4. AD-JVM-04: HbPriorityQueue acquires both node clocks before Comparator / Comparable
    //               while keeping internal bookkeeping traversals HB-free to callers
    // -------------------------------------------------------------------------

    @Test
    void priorityBlockingQueueAcquiresBothNodesBeforeCompareWithoutLeakingInternalTraversals(@TempDir Path dir)
            throws Throwable {
        // (a) Custom Comparator reading non-volatile fields on BOTH compared nodes
        {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("ad04-cmp"), 401L);
            cfg.detectRaces = true;
            final class CmpItem {
                final Object marker = new Object();
                final String fieldName;
                int prio;

                CmpItem(String fieldName, int prio) {
                    this.fieldName = fieldName;
                    this.prio = prio;
                }

                int readPrio() {
                    RewindHooks.onFieldAccess(marker, "WaveAD$CmpItem", fieldName, false, false, "AD04.java", 10);
                    return prio;
                }
            }
            Comparator<CmpItem> cmp = (a, b) -> Integer.compare(a.readPrio(), b.readPrio());
            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                RewindPriorityBlockingQueue<CmpItem> q = new RewindPriorityBlockingQueue<>(11, cmp);
                CmpItem itemA = new CmpItem("prioA", 20);
                CmpItem itemB = new CmpItem("prioB", 10);
                AtomicBoolean aOffered = new AtomicBoolean(false);
                RewindThread t1 = spawn("ad04-t1", () -> {
                    RewindHooks.onFieldAccess(itemA.marker, "WaveAD$CmpItem", "prioA", true, false, "AD04.java", 11);
                    itemA.prio = 20;
                    q.offer(itemA);
                    aOffered.set(true);
                });
                RewindHooks.threadJoin(t1, "AD04.java", 12);
                assertTrue(aOffered.get());

                RewindThread t2 = spawn("ad04-t2", () -> {
                    RewindHooks.onFieldAccess(itemB.marker, "WaveAD$CmpItem", "prioB", true, false, "AD04.java", 13);
                    itemB.prio = 10;
                    q.offer(itemB); // siftUp invokes cmp.compare(itemB, itemA) reading BOTH prioB and prioA
                });
                RewindHooks.threadJoin(t2, "AD04.java", 14);
                assertSame(itemB, q.poll());
                assertSame(itemA, q.poll());
            });
            assertEquals("pass", res.status, describe(res));
            List<CanonicalEvent> events = readEvents(cfg.runDir);
            assertFalse(hasDataRaceOn(events, "WaveAD$CmpItem#prioA"), events.toString());
            assertFalse(hasDataRaceOn(events, "WaveAD$CmpItem#prioB"), events.toString());
        }

        // (b) Natural Comparable reading non-volatile fields on BOTH this and other
        {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("ad04-nat"), 402L);
            cfg.detectRaces = true;
            final class NatItem implements Comparable<NatItem> {
                final Object marker = new Object();
                final String fieldName;
                int key;

                NatItem(String fieldName, int key) {
                    this.fieldName = fieldName;
                    this.key = key;
                }

                int readKey() {
                    RewindHooks.onFieldAccess(marker, "WaveAD$NatItem", fieldName, false, false, "AD04.java", 20);
                    return key;
                }

                @Override
                public int compareTo(NatItem o) {
                    return Integer.compare(this.readKey(), o.readKey());
                }
            }
            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                RewindPriorityBlockingQueue<NatItem> q = new RewindPriorityBlockingQueue<>();
                NatItem n1 = new NatItem("keyA", 30);
                NatItem n2 = new NatItem("keyB", 5);
                RewindThread t1 = spawn("ad04-n1", () -> {
                    RewindHooks.onFieldAccess(n1.marker, "WaveAD$NatItem", "keyA", true, false, "AD04.java", 21);
                    n1.key = 30;
                    q.offer(n1);
                });
                RewindHooks.threadJoin(t1, "AD04.java", 22);
                RewindThread t2 = spawn("ad04-n2", () -> {
                    RewindHooks.onFieldAccess(n2.marker, "WaveAD$NatItem", "keyB", true, false, "AD04.java", 23);
                    n2.key = 5;
                    q.offer(n2);
                });
                RewindHooks.threadJoin(t2, "AD04.java", 24);
                assertSame(n2, q.poll());
                assertSame(n1, q.poll());
            });
            assertEquals("pass", res.status, describe(res));
            List<CanonicalEvent> events = readEvents(cfg.runDir);
            assertFalse(hasDataRaceOn(events, "WaveAD$NatItem#keyA"));
            assertFalse(hasDataRaceOn(events, "WaveAD$NatItem#keyB"));
        }

        // (c) Internal bookkeeping traversals (purgeCancelledFutures siftDown) must NOT leak HB to caller
        {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("ad04-purge"), 403L);
            cfg.detectRaces = true;
            Object marker = new Object();
            final class CompFuture extends FutureTask<Void> implements Comparable<CompFuture> {
                final int rank;

                CompFuture(int rank) {
                    super(() -> {}, null);
                    this.rank = rank;
                }

                @Override
                public int compareTo(CompFuture o) {
                    return Integer.compare(this.rank, o.rank);
                }
            }
            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                RewindPriorityBlockingQueue<CompFuture> q = new RewindPriorityBlockingQueue<>();
                CompFuture f1 = new CompFuture(1);
                CompFuture f2 = new CompFuture(2);
                CompFuture f3 = new CompFuture(3);
                f1.cancel(false);

                AtomicInteger stage = new AtomicInteger(0);
                RewindThread writer = spawn("ad04-writer", () -> {
                    RewindHooks.onFieldAccess(marker, "WaveAD$Purge", "keptA", true, false, "AD04.java", 30);
                    RewindHooks.onFieldAccess(marker, "WaveAD$Purge", "keptB", true, false, "AD04.java", 31);
                    RewindHooks.onFieldAccess(marker, "WaveAD$Purge", "cancelledF", true, false, "AD04.java", 32);
                    q.offer(f1); // cancelled root -> triggers siftDown(f3, f2) during purgeCancelledFutures
                    q.offer(f2);
                    q.offer(f3);
                    stage.setOpaque(1);
                });
                while (stage.getOpaque() != 1) {
                    RewindHooks.threadYield("AD04.java", 33);
                }
                @SuppressWarnings({"unchecked", "rawtypes"})
                BlockingQueue<Runnable> purgerQ = (BlockingQueue) q;
                RewindThreadPoolExecutor purger = new RewindThreadPoolExecutor(
                        1, 1, 0L, TimeUnit.MILLISECONDS, purgerQ);
                purger.purge();
                assertEquals(2, q.size());
                // Reading fields untouched by any consumer must STILL detect data races after purge!
                RewindHooks.onFieldAccess(marker, "WaveAD$Purge", "keptA", false, false, "AD04.java", 34);
                RewindHooks.onFieldAccess(marker, "WaveAD$Purge", "keptB", false, false, "AD04.java", 35);
                RewindHooks.onFieldAccess(marker, "WaveAD$Purge", "cancelledF", false, false, "AD04.java", 36);
                RewindHooks.threadJoin(writer, "AD04.java", 37);
                purger.shutdownNow();
                assertTrue(purger.awaitTermination(5L, TimeUnit.SECONDS));
            });
            assertEquals("pass", res.status, describe(res));
            List<CanonicalEvent> events = readEvents(cfg.runDir);
            assertTrue(hasDataRaceOn(events, "WaveAD$Purge#keptA"));
            assertTrue(hasDataRaceOn(events, "WaveAD$Purge#keptB"));
            assertTrue(hasDataRaceOn(events, "WaveAD$Purge#cancelledF"));
        }
    }

    // -------------------------------------------------------------------------
    // 5. AD-JVM-05: Queue equals() acquires node clock without leaking HB from contains / non-matches
    // -------------------------------------------------------------------------

    @Test
    void queuesAcquireNodeClockBeforeEqualsWithoutLeakingContainsOrFailedRemove(@TempDir Path dir) throws Throwable {
        final class Payload implements Delayed {
            final Object marker = new Object();
            final String raceField;
            final String leakField;
            int id;

            Payload(String raceField, String leakField, int id) {
                this.raceField = raceField;
                this.leakField = leakField;
                this.id = id;
            }

            void writePublish(int idVal, String loc, int line) {
                RewindHooks.onFieldAccess(marker, "WaveAD$Eq", raceField, true, false, loc, line);
                RewindHooks.onFieldAccess(marker, "WaveAD$Eq", leakField, true, false, loc, line + 1);
                this.id = idVal;
            }

            int readIdInEquals(String loc, int line) {
                RewindHooks.onFieldAccess(marker, "WaveAD$Eq", raceField, false, false, loc, line);
                return id;
            }

            void readLeakAfterCall(String loc, int line) {
                RewindHooks.onFieldAccess(marker, "WaveAD$Eq", leakField, false, false, loc, line);
            }

            @Override
            public long getDelay(TimeUnit unit) {
                return unit.convert(100_000_000L, TimeUnit.NANOSECONDS);
            }

            @Override
            public int compareTo(Delayed o) {
                return Integer.compare(this.id, ((Payload) o).id);
            }
        }

        final class Probe {
            final int wantId;

            Probe(int wantId) {
                this.wantId = wantId;
            }

            @Override
            public boolean equals(Object obj) {
                if (obj instanceof Payload) {
                    return ((Payload) obj).readIdInEquals("AD05.java", 50) == wantId;
                }
                return false;
            }
        }

        List<String> kinds = Arrays.asList("lbq", "abq", "lbd", "pbq", "dq", "ltq");
        for (String kind : kinds) {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("ad05-" + kind), 501L);
            cfg.detectRaces = true;
            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                BlockingQueue<Payload> q;
                switch (kind) {
                    case "lbq": q = new RewindLinkedBlockingQueue<>(); break;
                    case "abq": q = new RewindArrayBlockingQueue<>(8); break;
                    case "lbd": q = new RewindLinkedBlockingDeque<>(); break;
                    case "pbq": q = new RewindPriorityBlockingQueue<>(); break;
                    case "dq": q = new RewindDelayQueue<>(); break;
                    case "ltq": q = new RewindLinkedTransferQueue<>(); break;
                    default: throw new AssertionError(kind);
                }
                Payload p1 = new Payload("eqA", "postContainsA", 1);
                Payload p2 = new Payload("eqB", "postFailRemoveB", 2);
                AtomicInteger stage = new AtomicInteger(0);

                RewindThread pub = spawn("ad05-pub-" + kind, () -> {
                    p1.writePublish(1, "AD05.java", 1);
                    q.offer(p1);
                    p2.writePublish(2, "AD05.java", 5);
                    q.offer(p2);
                    stage.setOpaque(1);
                });

                while (stage.getOpaque() != 1) {
                    RewindHooks.threadYield("AD05.java", 10);
                }

                // contains() acquires per-node clock BEFORE Probe.equals(Payload.item) -> no eqA race,
                // then restores caller clock -> reading postContainsA afterwards MUST STILL race!
                assertTrue(q.contains(new Probe(2)));
                p1.readLeakAfterCall("AD05.java", 11);

                // Failed remove() traverses all nodes calling Probe.equals -> no eqB race,
                // then restores caller clock -> reading postFailRemoveB afterwards MUST STILL race!
                assertFalse(q.remove(new Probe(999)));
                p2.readLeakAfterCall("AD05.java", 12);

                // Matching remove() succeeds without eq race!
                assertTrue(q.remove(new Probe(1)));

                if (q instanceof RewindLinkedBlockingDeque<?>) {
                    RewindLinkedBlockingDeque<Payload> dq = (RewindLinkedBlockingDeque<Payload>) q;
                    assertFalse(dq.removeLastOccurrence(new Probe(888)));
                    assertTrue(dq.removeLastOccurrence(new Probe(2)));
                }

                RewindHooks.threadJoin(pub, "AD05.java", 13);
            });
            assertEquals("pass", res.status, kind + ": " + describe(res));
            List<CanonicalEvent> events = readEvents(cfg.runDir);
            assertFalse(hasDataRaceOn(events, "WaveAD$Eq#eqA"), kind + " had eqA race");
            assertFalse(hasDataRaceOn(events, "WaveAD$Eq#eqB"), kind + " had eqB race");
            assertTrue(hasDataRaceOn(events, "WaveAD$Eq#postContainsA"), kind + " leaked HB from contains()");
            assertTrue(hasDataRaceOn(events, "WaveAD$Eq#postFailRemoveB"), kind + " leaked HB from failed remove()");
        }
    }

    // -------------------------------------------------------------------------
    // 6. AD-JVM-06: ScheduledThreadPoolExecutor.getQueue() ops merge submitHb properly
    // -------------------------------------------------------------------------

    @Test
    void scheduledExecutorGetQueueOpsMergeSubmitHbWithoutLeakingIteratorTail(@TempDir Path dir) throws Throwable {
        Object marker = new Object();
        final class SubmittedTask implements Runnable {
            final String field;
            SubmittedTask(String field) {
                this.field = field;
            }
            @Override public void run() {}
        }

        RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("ad06"), 601L);
        cfg.detectRaces = true;
        RewindScheduler.SessionResult res = runSession(cfg, sched -> {
            // Keep worker blocked on gate so submitted tasks stay in DelegateQueueView
            RewindCountDownLatch workerIn = new RewindCountDownLatch(1);
            RewindCountDownLatch workerRelease = new RewindCountDownLatch(1);
            RewindScheduledThreadPoolExecutor stpe = new RewindScheduledThreadPoolExecutor(1);
            try {
                stpe.execute(() -> {
                    workerIn.countDown();
                    try {
                        assertTrue(workerRelease.await(5L, TimeUnit.SECONDS));
                    } catch (InterruptedException ignored) {
                    }
                });
                assertTrue(workerIn.await(5L, TimeUnit.SECONDS));

                // Separate submitters write disjoint non-volatile fields then queue tasks
                AtomicInteger step = new AtomicInteger(0);
                SubmittedTask tPeek = new SubmittedTask("peekF");
                SubmittedTask tPoll = new SubmittedTask("pollF");
                SubmittedTask tTake = new SubmittedTask("takeF");
                SubmittedTask tDrain = new SubmittedTask("drainF");
                SubmittedTask tToArray = new SubmittedTask("arrF");
                SubmittedTask tIter1 = new SubmittedTask("iter1F");
                SubmittedTask tIter2 = new SubmittedTask("iter2F");

                RewindThread submitter = spawn("ad06-sub", () -> {
                    for (SubmittedTask t : Arrays.asList(tPeek, tPoll, tTake, tDrain, tToArray)) {
                        RewindHooks.onFieldAccess(marker, "WaveAD$Q", t.field, true, false, "AD06.java", 1);
                    }
                    stpe.schedule(tPeek, 0L, TimeUnit.MILLISECONDS);
                    stpe.schedule(tPoll, 0L, TimeUnit.MILLISECONDS);
                    stpe.schedule(tTake, 0L, TimeUnit.MILLISECONDS);
                    stpe.schedule(tDrain, 0L, TimeUnit.MILLISECONDS);
                    stpe.schedule(tToArray, 0L, TimeUnit.MILLISECONDS);
                    step.setOpaque(1);
                });
                while (step.getOpaque() != 1) {
                    RewindHooks.threadYield("AD06.java", 2);
                }

                BlockingQueue<Runnable> q = stpe.getQueue();
                // (1) peek() acquires head submitHb
                RewindThread cPeek = spawn("ad06-peek", () -> {
                    assertNotNull(q.peek());
                    RewindHooks.onFieldAccess(marker, "WaveAD$Q", "peekF", false, false, "AD06.java", 10);
                });
                RewindHooks.threadJoin(cPeek, "AD06.java", 11);

                // (2) poll() removes tPeek (due) and merges submitHb
                RewindThread cPoll = spawn("ad06-poll", () -> {
                    assertNotNull(q.poll()); // tPeek
                    RewindHooks.onFieldAccess(marker, "WaveAD$Q", "peekF", false, false, "AD06.java", 12);
                    assertNotNull(q.poll()); // tPoll
                    RewindHooks.onFieldAccess(marker, "WaveAD$Q", "pollF", false, false, "AD06.java", 13);
                });
                RewindHooks.threadJoin(cPoll, "AD06.java", 14);

                // (3) take() removes tTake and merges submitHb
                RewindThread cTake = spawn("ad06-take", () -> {
                    assertNotNull(q.take());
                    RewindHooks.onFieldAccess(marker, "WaveAD$Q", "takeF", false, false, "AD06.java", 15);
                });
                RewindHooks.threadJoin(cTake, "AD06.java", 16);

                // (4) drainTo(list, 1) acquires submitHb for drained tDrain
                RewindThread cDrain = spawn("ad06-drain", () -> {
                    List<Runnable> out = new ArrayList<>();
                    assertEquals(1, q.drainTo(out, 1));
                    RewindHooks.onFieldAccess(marker, "WaveAD$Q", "drainF", false, false, "AD06.java", 17);
                });
                RewindHooks.threadJoin(cDrain, "AD06.java", 18);

                // (5) toArray() acquires submitHb for snapshotted entries
                RewindThread cArr = spawn("ad06-arr", () -> {
                    Object[] arr = q.toArray();
                    assertEquals(1, arr.length);
                    RewindHooks.onFieldAccess(marker, "WaveAD$Q", "arrF", false, false, "AD06.java", 19);
                });
                RewindHooks.threadJoin(cArr, "AD06.java", 20);
                RewindHooks.threadJoin(submitter, "AD06.java", 20);

                // Drain tToArray, then submit [tIter1, tIter2] on separate unjoined threads before iterator() checks
                assertNotNull(q.poll());
                RewindThread subIter1 = spawn("ad06-sub-i1", () -> {
                    RewindHooks.onFieldAccess(marker, "WaveAD$Q", "iter1F", true, false, "AD06.java", 21);
                    stpe.schedule(tIter1, 10L, TimeUnit.MILLISECONDS);
                    step.setOpaque(2);
                });
                while (step.getOpaque() != 2) {
                    RewindHooks.threadYield("AD06.java", 22);
                }
                RewindThread subIter2 = spawn("ad06-sub-i2", () -> {
                    RewindHooks.onFieldAccess(marker, "WaveAD$Q", "iter2F", true, false, "AD06.java", 23);
                    stpe.schedule(tIter2, 20L, TimeUnit.MILLISECONDS);
                    step.setOpaque(3);
                });
                while (step.getOpaque() != 3) {
                    RewindHooks.threadYield("AD06.java", 24);
                }

                // (6) iterator().next() merges ONLY the yielded item's clock (NOT iter2F before next())
                RewindThread cIter = spawn("ad06-iter", () -> {
                    Iterator<Runnable> it = q.iterator();
                    assertTrue(it.hasNext());
                    assertNotNull(it.next());
                    RewindHooks.onFieldAccess(marker, "WaveAD$Q", "iter1F", false, false, "AD06.java", 25);
                    // tIter2 has NOT been returned by next() yet -> reading iter2F MUST race!
                    RewindHooks.onFieldAccess(marker, "WaveAD$Q", "iter2F", false, false, "AD06.java", 26);
                    assertNotNull(it.next());
                    RewindHooks.onFieldAccess(marker, "WaveAD$Q", "iter2F", false, false, "AD06.java", 27);
                });
                RewindHooks.threadJoin(cIter, "AD06.java", 28);
                RewindHooks.threadJoin(subIter1, "AD06.java", 29);
                RewindHooks.threadJoin(subIter2, "AD06.java", 30);
            } finally {
                workerRelease.countDown();
                stpe.shutdownNow();
                assertTrue(stpe.awaitTermination(5L, TimeUnit.SECONDS));
            }
        });
        assertEquals("pass", res.status, describe(res));
        List<CanonicalEvent> events = readEvents(cfg.runDir);
        for (String safe : Arrays.asList("peekF", "pollF", "takeF", "drainF", "arrF", "iter1F")) {
            assertFalse(hasDataRaceOn(events, "WaveAD$Q#" + safe), "Unexpected race on " + safe);
        }
        assertTrue(hasDataRaceOn(events, "WaveAD$Q#iter2F"),
                "iterator() must not merge submitHb of unvisited entry before next()");
    }

    // -------------------------------------------------------------------------
    // 7. AD-JVM-07: ScheduledExecutor poll()/drainTo() respect delay, reinsert preserves deadline,
    //               and shutdownNow() stays unconditional
    // -------------------------------------------------------------------------

    @Test
    void scheduledQueuePollDrainRespectDelaysReinsertPreservesDeadlineAndShutdownNowUnconditional(@TempDir Path dir)
            throws Throwable {
        RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("ad07"), 701L), sched -> {
            RewindCountDownLatch busyIn = new RewindCountDownLatch(1);
            RewindCountDownLatch busyRelease = new RewindCountDownLatch(1);
            RewindScheduledThreadPoolExecutor stpe = new RewindScheduledThreadPoolExecutor(1);
            try {
                stpe.execute(() -> {
                    busyIn.countDown();
                    try {
                        assertTrue(busyRelease.await(5L, TimeUnit.SECONDS));
                    } catch (InterruptedException ignored) {
                    }
                });
                assertTrue(busyIn.await(5L, TimeUnit.SECONDS));

                BlockingQueue<Runnable> q = stpe.getQueue();
                long baseNs = RewindHooks.nanoTime();
                AtomicLong reinsertedRanNs = new AtomicLong();
                AtomicLong customDelayedRanNs = new AtomicLong();

                ScheduledFuture<?> due1 = stpe.schedule(() -> {}, 0L, TimeUnit.MILLISECONDS);
                ScheduledFuture<?> due2 = stpe.schedule(() -> {}, 0L, TimeUnit.MILLISECONDS);
                ScheduledFuture<?> delayedFuture = stpe.schedule(
                        () -> reinsertedRanNs.set(RewindHooks.nanoTime()), 300L, TimeUnit.MILLISECONDS);

                // Due tasks are polled/drained; unexpired delayed task is peekable but NOT polled/drained
                assertSame(due1, q.poll());
                List<Runnable> drained = new ArrayList<>();
                assertEquals(1, q.drainTo(drained));
                assertEquals(Collections.singletonList((Runnable) due2), drained);

                assertSame(delayedFuture, q.peek());
                assertNull(q.poll());
                List<Runnable> drainedDelayed = new ArrayList<>();
                assertEquals(0, q.drainTo(drainedDelayed));
                assertTrue(drainedDelayed.isEmpty());

                // Remove & reinsert ScheduledFuture via getQueue().offer -> deadline (baseNs + 300ms) preserved!
                assertTrue(q.remove(delayedFuture));
                assertNull(q.peek());
                assertTrue(q.offer((Runnable) delayedFuture));
                assertNull(q.poll(), "Reinserted unexpired ScheduledFuture must remain unpollable");

                // Also offer a custom Delayed Runnable via getQueue().offer -> deadline preserved!
                DelayedTask customDelayed = new DelayedTask(baseNs + TimeUnit.MILLISECONDS.toNanos(400L),
                        () -> customDelayedRanNs.set(RewindHooks.nanoTime()));
                assertTrue(q.offer(customDelayed));

                // Schedule another far-future task to verify shutdownNow removes unconditionally
                ScheduledFuture<?> farFuture = stpe.schedule(() -> {}, 30L, TimeUnit.SECONDS);

                // Release busy worker so reinserted + custom Delayed run at their true deadlines
                busyRelease.countDown();
                RewindHooks.threadSleep(450L, "AD07.java", 1);
                assertTrue(reinsertedRanNs.get() - baseNs >= TimeUnit.MILLISECONDS.toNanos(300L),
                        "Reinserted ScheduledFuture must not run early");
                assertTrue(customDelayedRanNs.get() - baseNs >= TimeUnit.MILLISECONDS.toNanos(400L),
                        "Offered Delayed Runnable must respect its getDelay deadline");
                assertFalse(farFuture.isDone());
                assertTrue(q.contains(farFuture));

                List<Runnable> leftover = stpe.shutdownNow();
                assertEquals(Collections.singletonList((Runnable) farFuture), leftover);
                assertTrue(q.isEmpty());
                assertTrue(stpe.awaitTermination(5L, TimeUnit.SECONDS));
                assertTrue(stpe.isTerminated());
            } finally {
                busyRelease.countDown();
                stpe.shutdownNow();
            }
        });
        assertEquals("pass", res.status, describe(res));
    }

    // -------------------------------------------------------------------------
    // 8. AD-JVM-08: ScheduledExecutor.getQueue().take() & poll(timeout, unit) wait cooperatively
    //               and preserve interrupt hygiene
    // -------------------------------------------------------------------------

    @Test
    void scheduledQueueTakeAndTimedPollWaitCooperativelyAndCheckInterrupts(@TempDir Path dir) throws Throwable {
        long wallStart = System.nanoTime();
        RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("ad08"), 801L), sched -> {
            RewindCountDownLatch workerIn = new RewindCountDownLatch(1);
            RewindCountDownLatch workerRelease = new RewindCountDownLatch(1);
            RewindScheduledThreadPoolExecutor stpe = new RewindScheduledThreadPoolExecutor(1);
            try {
                stpe.execute(() -> {
                    workerIn.countDown();
                    try {
                        assertTrue(workerRelease.await(10L, TimeUnit.SECONDS));
                    } catch (InterruptedException ignored) {
                    }
                });
                assertTrue(workerIn.await(5L, TimeUnit.SECONDS));
                BlockingQueue<Runnable> q = stpe.getQueue();

                // (a) Shorter timeout expires before delayed task's deadline -> poll returns null, task stays queued
                long schedNano = RewindHooks.nanoTime();
                ScheduledFuture<?> f500 = stpe.schedule(() -> {}, 500L, TimeUnit.MILLISECONDS);
                long t0 = sched.getVirtualTimeNs();
                assertNull(q.poll(80L, TimeUnit.MILLISECONDS));
                assertTrue(sched.getVirtualTimeNs() - t0 >= 80_000_000L);
                assertSame(f500, q.peek());

                // (b) Longer timeout waits cooperatively until f500's 500ms deadline -> returns f500 early
                long t1 = sched.getVirtualTimeNs();
                assertSame(f500, q.poll(2L, TimeUnit.SECONDS));
                long endT1 = sched.getVirtualTimeNs();
                long endNano = RewindHooks.nanoTime();
                assertTrue(endNano - schedNano >= 500_000_000L,
                        "poll(2s) returned before f500 deadline: " + (endNano - schedNano));
                assertTrue(f500.getDelay(TimeUnit.NANOSECONDS) <= 0L);
                assertTrue(endT1 - t1 >= 350_000_000L && endT1 - t1 < 2_000_000_000L,
                        "poll(2s) elapsed=" + (endT1 - t1));

                // (c) Empty queue poll(timeout) times out cleanly
                long t2 = sched.getVirtualTimeNs();
                assertNull(q.poll(40L, TimeUnit.MILLISECONDS));
                assertTrue(sched.getVirtualTimeNs() - t2 >= 40_000_000L);

                // (d) take() blocks on empty queue, then wakes early if an earlier task arrives before a later task
                AtomicReference<Runnable> taken = new AtomicReference<>();
                RewindCountDownLatch takerDone = new RewindCountDownLatch(1);
                long startTakeNano = RewindHooks.nanoTime();
                RewindThread taker = spawn("ad08-taker", () -> {
                    taken.set(q.take());
                    takerDone.countDown();
                });
                RewindHooks.threadSleep(10L, "AD08.java", 1);
                ScheduledFuture<?> fLate = stpe.schedule(() -> {}, 1_000L, TimeUnit.MILLISECONDS);
                RewindHooks.threadSleep(10L, "AD08.java", 2);
                ScheduledFuture<?> fSoon = stpe.schedule(() -> {}, 60L, TimeUnit.MILLISECONDS);
                assertTrue(takerDone.await(5L, TimeUnit.SECONDS));
                assertSame(fSoon, taken.get());
                long takeElapsed = RewindHooks.nanoTime() - startTakeNano;
                assertTrue(takeElapsed >= 80_000_000L && takeElapsed < 500_000_000L,
                        "take() should return early head, elapsed=" + takeElapsed);
                RewindHooks.threadJoin(taker, "AD08.java", 3);
                assertTrue(q.remove(fLate));

                // (e) Interrupt hygiene: pre-interrupted thread calling take()/poll(timeout) with DUE item must throw
                ScheduledFuture<?> fDue = stpe.schedule(() -> {}, 0L, TimeUnit.MILLISECONDS);
                Thread.currentThread().interrupt();
                assertThrows(InterruptedException.class, q::take);
                assertFalse(Thread.currentThread().isInterrupted());
                assertSame(fDue, q.peek());

                Thread.currentThread().interrupt();
                assertThrows(InterruptedException.class, () -> q.poll(50L, TimeUnit.MILLISECONDS));
                assertFalse(Thread.currentThread().isInterrupted());
                assertSame(fDue, q.poll());

                // (f) Interrupt mid-wait during take()
                AtomicBoolean interruptedInWait = new AtomicBoolean(false);
                RewindThread blockedTaker = spawn("ad08-int-taker", () -> {
                    try {
                        q.take();
                    } catch (InterruptedException expected) {
                        interruptedInWait.set(true);
                    }
                });
                RewindHooks.threadSleep(15L, "AD08.java", 4);
                RewindHooks.threadInterrupt(blockedTaker);
                RewindHooks.threadJoin(blockedTaker, "AD08.java", 5);
                assertTrue(interruptedInWait.get());
            } finally {
                workerRelease.countDown();
                stpe.shutdownNow();
                assertTrue(stpe.awaitTermination(5L, TimeUnit.SECONDS));
            }
        });
        long wallMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - wallStart);
        assertEquals("pass", res.status, describe(res));
        assertTrue(wallMs < 4_000L, "Cooperative queue waits must run in virtual time: " + wallMs + "ms");
    }

    // -------------------------------------------------------------------------
    // 9. AD-JVM-09: Roll back workers & activeWorkers and recheck termination when Thread.start() throws
    // -------------------------------------------------------------------------

    @Test
    void workerStartFailureRollsBackAccountingAndRechecksTermination(@TempDir Path dir) throws Throwable {
        RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("ad09"), 901L), sched -> {
            final class StartFailureException extends RuntimeException {
                StartFailureException() {
                    super("boom-start");
                }
            }

            // (a) RewindThreadPoolExecutor: already-started thread & custom start exception
            {
                RewindThread alreadyStarted = new RewindThread(() -> {}, "already-started");
                alreadyStarted.start();
                RewindHooks.threadJoin(alreadyStarted, "AD09.java", 1);

                AtomicBoolean throwCustomStart = new AtomicBoolean(false);
                ThreadFactory failingFactory = r -> {
                    if (throwCustomStart.get()) {
                        return new RewindThread(r, "custom-boom") {
                            @Override
                            public void start() {
                                throw new StartFailureException();
                            }
                        };
                    }
                    return alreadyStarted;
                };

                AtomicInteger terminatedCount = new AtomicInteger();
                RewindThreadPoolExecutor tpe = new RewindThreadPoolExecutor(
                        1, 1, 0L, TimeUnit.MILLISECONDS, new RewindLinkedBlockingQueue<>(), failingFactory) {
                    @Override
                    protected void terminated() {
                        terminatedCount.incrementAndGet();
                    }
                };

                assertThrows(IllegalThreadStateException.class, () -> tpe.execute(() -> {}));
                assertEquals(0, tpe.getPoolSize());
                assertEquals(0, tpe.getLargestPoolSize());
                assertEquals(0, tpe.getActiveCount());

                throwCustomStart.set(true);
                assertThrows(StartFailureException.class, tpe::prestartCoreThread);
                assertEquals(0, tpe.getPoolSize());
                assertEquals(0, tpe.getLargestPoolSize());

                tpe.shutdown();
                assertTrue(tpe.isTerminated());
                assertTrue(tpe.awaitTermination(1L, TimeUnit.SECONDS));
                assertEquals(1, terminatedCount.get());
            }

            // (b) RewindThreadPoolExecutor: workerLoop replacement spawn failure still rechecks termination
            {
                AtomicBoolean failNext = new AtomicBoolean(false);
                List<Throwable> workerUncaught = Collections.synchronizedList(new ArrayList<>());
                ThreadFactory swapFactory = r -> {
                    if (failNext.get()) {
                        return new RewindThread(r, "fail-replace") {
                            @Override
                            public void start() {
                                throw new StartFailureException();
                            }
                        };
                    }
                    RewindThread ok = new RewindThread(r, "ok-worker");
                    ok.setUncaughtExceptionHandler((t, ex) -> workerUncaught.add(ex));
                    return ok;
                };
                AtomicInteger terminatedCount = new AtomicInteger();
                RewindThreadPoolExecutor tpe = new RewindThreadPoolExecutor(
                        1, 1, 0L, TimeUnit.MILLISECONDS, new RewindLinkedBlockingQueue<>(), swapFactory) {
                    @Override
                    protected void terminated() {
                        terminatedCount.incrementAndGet();
                    }
                };
                RewindCountDownLatch taskStarted = new RewindCountDownLatch(1);
                tpe.execute(() -> {
                    taskStarted.countDown();
                    failNext.set(true);
                    throw new IllegalStateException("task-abrupt");
                });
                assertTrue(taskStarted.await(5L, TimeUnit.SECONDS));
                RewindHooks.threadSleep(10L, "AD09.java", 2);
                tpe.shutdown();
                assertTrue(tpe.awaitTermination(5L, TimeUnit.SECONDS));
                assertEquals(0, tpe.getPoolSize());
                assertTrue(tpe.isTerminated());
                assertEquals(1, terminatedCount.get());
                assertTrue(workerUncaught.stream().anyMatch(e -> e instanceof StartFailureException),
                        "Replacement spawn failure must propagate: " + workerUncaught);
            }

            // (c) RewindScheduledThreadPoolExecutor / RewindExecutor rollback on Thread.start() failure
            {
                RewindThread alreadyStarted = new RewindThread(() -> {}, "sched-already-started");
                alreadyStarted.start();
                RewindHooks.threadJoin(alreadyStarted, "AD09.java", 3);

                AtomicInteger terminatedCount = new AtomicInteger();
                RewindScheduledThreadPoolExecutor stpe = new RewindScheduledThreadPoolExecutor(1, r -> alreadyStarted) {
                    @Override
                    protected void terminated() {
                        terminatedCount.incrementAndGet();
                    }
                };
                assertThrows(IllegalThreadStateException.class, stpe::prestartCoreThread);
                assertEquals(0, stpe.getPoolSize());
                assertEquals(0, stpe.getActiveCount());
                stpe.shutdown();
                assertTrue(stpe.isTerminated());
                assertTrue(stpe.awaitTermination(1L, TimeUnit.SECONDS));
                assertEquals(1, terminatedCount.get());

                AtomicInteger termCount2 = new AtomicInteger();
                RewindScheduledThreadPoolExecutor stpe2 = new RewindScheduledThreadPoolExecutor(1,
                        r -> new RewindThread(r, "sched-boom") {
                            @Override
                            public void start() {
                                throw new StartFailureException();
                            }
                        }) {
                    @Override
                    protected void terminated() {
                        termCount2.incrementAndGet();
                    }
                };
                assertThrows(StartFailureException.class, () -> stpe2.execute(() -> {}));
                assertEquals(0, stpe2.getPoolSize());
                assertEquals(0, stpe2.getActiveCount());
                List<Runnable> drained = stpe2.shutdownNow();
                assertEquals(1, drained.size());
                assertTrue(stpe2.isTerminated());
                assertTrue(stpe2.awaitTermination(1L, TimeUnit.SECONDS));
                assertEquals(1, termCount2.get());
            }
        });
        assertEquals("pass", res.status, describe(res));
    }

    // -------------------------------------------------------------------------
    // 10. AD-JVM-10: TimeUnit.sleep / timedJoin / timedWait method reference bridges
    // -------------------------------------------------------------------------

    @Test
    void timeUnitMethodReferenceBridgesRunCooperativelyAndValidateNullReceiver(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-ad10");
        Map<String, String> sources = new HashMap<>();
        sources.put("wavead/TimeUnitRefSample.java", ""
                + "package wavead;\n"
                + "import java.util.concurrent.TimeUnit;\n"
                + "import java.util.concurrent.atomic.AtomicBoolean;\n"
                + "public class TimeUnitRefSample {\n"
                + "    @FunctionalInterface public interface UnboundSleep { void run(TimeUnit u, long d) throws InterruptedException; }\n"
                + "    @FunctionalInterface public interface BoundSleep { void run(long d) throws InterruptedException; }\n"
                + "    @FunctionalInterface public interface UnboundJoin { void run(TimeUnit u, Thread t, long d) throws InterruptedException; }\n"
                + "    @FunctionalInterface public interface BoundJoin { void run(Thread t, long d) throws InterruptedException; }\n"
                + "    @FunctionalInterface public interface UnboundWait { void run(TimeUnit u, Object o, long d) throws InterruptedException; }\n"
                + "    @FunctionalInterface public interface BoundWait { void run(Object o, long d) throws InterruptedException; }\n"
                + "    public static void unboundSleep(TimeUnit u, long d) throws InterruptedException {\n"
                + "        UnboundSleep fn = TimeUnit::sleep;\n"
                + "        fn.run(u, d);\n"
                + "    }\n"
                + "    public static void boundSecondsSleep(long sec) throws InterruptedException {\n"
                + "        BoundSleep fn = TimeUnit.SECONDS::sleep;\n"
                + "        fn.run(sec);\n"
                + "    }\n"
                + "    public static void unboundTimedJoin(TimeUnit u, Thread t, long d) throws InterruptedException {\n"
                + "        UnboundJoin fn = TimeUnit::timedJoin;\n"
                + "        fn.run(u, t, d);\n"
                + "    }\n"
                + "    public static void boundMillisTimedJoin(Thread t, long ms) throws InterruptedException {\n"
                + "        BoundJoin fn = TimeUnit.MILLISECONDS::timedJoin;\n"
                + "        fn.run(t, ms);\n"
                + "    }\n"
                + "    public static void unboundTimedWait(TimeUnit u, Object lock, long d) throws InterruptedException {\n"
                + "        UnboundWait fn = TimeUnit::timedWait;\n"
                + "        if (lock == null) {\n"
                + "            fn.run(u, null, d);\n"
                + "            return;\n"
                + "        }\n"
                + "        synchronized (lock) {\n"
                + "            fn.run(u, lock, d);\n"
                + "        }\n"
                + "    }\n"
                + "    public static void boundSecondsTimedWait(Object lock, long sec, AtomicBoolean waiting, AtomicBoolean woken)\n"
                + "            throws InterruptedException {\n"
                + "        BoundWait fn = TimeUnit.SECONDS::timedWait;\n"
                + "        synchronized (lock) {\n"
                + "            waiting.set(true);\n"
                + "            fn.run(lock, sec);\n"
                + "            woken.set(true);\n"
                + "        }\n"
                + "    }\n"
                + "}\n");
        compileSources(classesDir, sources);

        byte[] raw = Files.readAllBytes(classesDir.resolve("wavead/TimeUnitRefSample.class"));
        byte[] transformed = transformWithLoader(
                WaveADJvmFixesTest.class.getClassLoader(), "wavead/TimeUnitRefSample", raw, "sync", true, false);
        List<String> refs = collectMethodRefsAndCalls(transformed);
        assertTrue(refs.contains(
                "dev/rewind/rt/RewindHooks.timeUnitSleep(Ljava/util/concurrent/TimeUnit;JLjava/lang/String;I)V"),
                refs.toString());
        assertTrue(refs.contains(
                "dev/rewind/rt/RewindHooks.timeUnitTimedJoin(Ljava/util/concurrent/TimeUnit;Ljava/lang/Thread;JLjava/lang/String;I)V"),
                refs.toString());
        assertTrue(refs.contains(
                "dev/rewind/rt/RewindHooks.timeUnitTimedWait(Ljava/util/concurrent/TimeUnit;Ljava/lang/Object;JLjava/lang/String;I)V"),
                refs.toString());

        ClassLoader loader = loadTransformedClasses(
                classesDir,
                new String[]{
                        "wavead/TimeUnitRefSample",
                        "wavead/TimeUnitRefSample$UnboundSleep",
                        "wavead/TimeUnitRefSample$BoundSleep",
                        "wavead/TimeUnitRefSample$UnboundJoin",
                        "wavead/TimeUnitRefSample$BoundJoin",
                        "wavead/TimeUnitRefSample$UnboundWait",
                        "wavead/TimeUnitRefSample$BoundWait"
                },
                "sync", true, false);
        Class<?> cls = Class.forName("wavead.TimeUnitRefSample", true, loader);
        Method unboundSleep = cls.getMethod("unboundSleep", TimeUnit.class, long.class);
        Method boundSleep = cls.getMethod("boundSecondsSleep", long.class);
        Method unboundJoin = cls.getMethod("unboundTimedJoin", TimeUnit.class, Thread.class, long.class);
        Method boundJoin = cls.getMethod("boundMillisTimedJoin", Thread.class, long.class);
        Method unboundWait = cls.getMethod("unboundTimedWait", TimeUnit.class, Object.class, long.class);
        Method boundWait = cls.getMethod("boundSecondsTimedWait", Object.class, long.class, AtomicBoolean.class, AtomicBoolean.class);

        long wallStart = System.nanoTime();
        RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("ad10-run"), 1001L), sched -> {
            long t0 = sched.getVirtualTimeNs();
            unboundSleep.invoke(null, TimeUnit.SECONDS, 2L);
            assertTrue(sched.getVirtualTimeNs() - t0 >= 2_000_000_000L);

            t0 = sched.getVirtualTimeNs();
            boundSleep.invoke(null, 2L);
            assertTrue(sched.getVirtualTimeNs() - t0 >= 2_000_000_000L);

            RewindThread sleeper = spawn("ad10-join-target", () -> RewindHooks.threadSleep(500L, "AD10.java", 1));
            long t1 = sched.getVirtualTimeNs();
            boundJoin.invoke(null, sleeper, 40L);
            assertTrue(sched.getVirtualTimeNs() - t1 >= 40_000_000L);
            assertTrue(RewindHooks.threadIsAlive(sleeper));
            unboundJoin.invoke(null, TimeUnit.SECONDS, sleeper, 5L);
            assertFalse(RewindHooks.threadIsAlive(sleeper));

            Object lock = new Object();
            t1 = sched.getVirtualTimeNs();
            unboundWait.invoke(null, TimeUnit.MILLISECONDS, lock, 2_000L);
            assertTrue(sched.getVirtualTimeNs() - t1 >= 2_000_000_000L);

            AtomicBoolean waiting = new AtomicBoolean(false);
            AtomicBoolean woken = new AtomicBoolean(false);
            RewindThread waiter = spawn("ad10-waiter", () -> boundWait.invoke(null, lock, 10L, waiting, woken));
            while (!waiting.get()) {
                RewindHooks.threadYield("AD10.java", 2);
            }
            RewindHooks.monitorEnter(lock, "AD10.java", 3);
            try {
                RewindHooks.objectNotifyAll(lock, "AD10.java", 3);
            } finally {
                RewindHooks.monitorExit(lock, "AD10.java", 3);
            }
            RewindHooks.threadJoin(waiter, "AD10.java", 4);
            assertTrue(woken.get());

            // Null receiver on unbound TimeUnit::* refs throws NullPointerException even with <= 0 timeout
            Throwable ex1 = assertThrows(java.lang.reflect.InvocationTargetException.class,
                    () -> unboundSleep.invoke(null, null, 0L)).getCause();
            assertInstanceOf(NullPointerException.class, ex1);
            Throwable ex2 = assertThrows(java.lang.reflect.InvocationTargetException.class,
                    () -> unboundJoin.invoke(null, null, Thread.currentThread(), 0L)).getCause();
            assertInstanceOf(NullPointerException.class, ex2);
            Throwable ex3 = assertThrows(java.lang.reflect.InvocationTargetException.class,
                    () -> unboundWait.invoke(null, null, null, 0L)).getCause();
            assertInstanceOf(NullPointerException.class, ex3);
        });
        long wallMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - wallStart);
        assertEquals("pass", res.status, describe(res));
        assertTrue(wallMs < 4_000L, "TimeUnit refs must execute in virtual time: " + wallMs + "ms");
    }

    // -------------------------------------------------------------------------
    // 11. AD-JVM-11: Thread subclass inherited static calls rewrite while hiding static methods stay intact
    // -------------------------------------------------------------------------

    @Test
    void threadSubclassInheritedStaticCallsRewriteWhileHidingMethodsStayIntact(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("classes-ad11");
        Map<String, String> sources = new LinkedHashMap<>();
        sources.put("wavead/BaseThreadSub.java", ""
                + "package wavead;\n"
                + "public class BaseThreadSub extends Thread {\n"
                + "    public static int hiddenSleepCalls = 0;\n"
                + "}\n");
        sources.put("wavead/GrandChildThread.java", ""
                + "package wavead;\n"
                + "public class GrandChildThread extends BaseThreadSub {\n"
                + "    public void unqualifiedSleep() throws InterruptedException {\n"
                + "        sleep(1_200L);\n"
                + "    }\n"
                + "}\n");
        sources.put("wavead/HidingParentThread.java", ""
                + "package wavead;\n"
                + "public class HidingParentThread extends Thread {\n"
                + "    public static long lastHiddenSleepArg = -1L;\n"
                + "    public static void sleep(long ms) {\n"
                + "        lastHiddenSleepArg = ms;\n"
                + "    }\n"
                + "}\n");
        sources.put("wavead/HidingChildThread.java", ""
                + "package wavead;\n"
                + "public class HidingChildThread extends HidingParentThread {\n"
                + "}\n");
        sources.put("wavead/ThreadStaticCaller.java", ""
                + "package wavead;\n"
                + "public class ThreadStaticCaller {\n"
                + "    @FunctionalInterface public interface SleepFn { void run(long ms) throws InterruptedException; }\n"
                + "    public static void callInherited() throws InterruptedException {\n"
                + "        BaseThreadSub.sleep(1_500L);\n"
                + "        GrandChildThread.sleep(1_000L, 500);\n"
                + "        GrandChildThread.yield();\n"
                + "        SleepFn fn = GrandChildThread::sleep;\n"
                + "        fn.run(1_000L);\n"
                + "    }\n"
                + "    public static boolean checkInheritedHoldsLockAndInterrupted(Object lock) {\n"
                + "        boolean inside;\n"
                + "        synchronized (lock) {\n"
                + "            inside = GrandChildThread.holdsLock(lock);\n"
                + "        }\n"
                + "        boolean intr = GrandChildThread.interrupted();\n"
                + "        return inside && intr;\n"
                + "    }\n"
                + "    public static void callHiddenAndNonHidden() throws InterruptedException {\n"
                + "        HidingParentThread.sleep(42L);\n"
                + "        HidingChildThread.sleep(99L);\n"
                + "        HidingChildThread.yield();\n"
                + "        SleepFn hiddenFn = HidingChildThread::sleep;\n"
                + "        hiddenFn.run(77L);\n"
                + "    }\n"
                + "}\n");
        compileSources(classesDir, sources);

        Map<String, byte[]> rawMap = new HashMap<>();
        Map<String, byte[]> transMap = new HashMap<>();
        MapResourceClassLoader loader = new MapResourceClassLoader(
                WaveADJvmFixesTest.class.getClassLoader(), rawMap, transMap);
        String[] internals = {
                "wavead/BaseThreadSub",
                "wavead/GrandChildThread",
                "wavead/HidingParentThread",
                "wavead/HidingChildThread",
                "wavead/ThreadStaticCaller",
                "wavead/ThreadStaticCaller$SleepFn"
        };
        for (String internal : internals) {
            rawMap.put(internal + ".class", Files.readAllBytes(classesDir.resolve(internal + ".class")));
        }
        for (String internal : internals) {
            transMap.put(internal, transformWithLoader(
                    loader, internal, rawMap.get(internal + ".class"), "sync", true, false));
        }

        List<String> grandChildRefs = collectMethodRefsAndCalls(transMap.get("wavead/GrandChildThread"));
        assertTrue(grandChildRefs.contains("dev/rewind/rt/RewindHooks.threadSleep(JLjava/lang/String;I)V"),
                grandChildRefs.toString());

        List<String> callerRefs = collectMethodRefsAndCalls(transMap.get("wavead/ThreadStaticCaller"));
        assertTrue(callerRefs.contains("dev/rewind/rt/RewindHooks.threadSleep(JLjava/lang/String;I)V"),
                callerRefs.toString());
        assertTrue(callerRefs.contains("dev/rewind/rt/RewindHooks.threadSleep(JILjava/lang/String;I)V"),
                callerRefs.toString());
        assertTrue(callerRefs.contains("dev/rewind/rt/RewindHooks.threadYield(Ljava/lang/String;I)V"),
                callerRefs.toString());
        assertTrue(callerRefs.contains("dev/rewind/rt/RewindHooks.threadHoldsLock(Ljava/lang/Object;)Z"),
                callerRefs.toString());
        assertTrue(callerRefs.contains("dev/rewind/rt/RewindHooks.threadInterrupted()Z"),
                callerRefs.toString());
        // Hiding methods MUST keep their static calls/handles pointing to the Thread subclass hierarchy
        assertTrue(callerRefs.contains("wavead/HidingParentThread.sleep(J)V"), callerRefs.toString());
        assertTrue(callerRefs.contains("wavead/HidingChildThread.sleep(J)V"), callerRefs.toString());
        assertTrue(callerRefs.contains("handle:wavead/HidingParentThread.sleep(J)V"), callerRefs.toString());
        assertFalse(callerRefs.contains("wavead/HidingChildThread.yield()V"),
                "Unoverridden HidingChildThread.yield() must still rewrite to RewindHooks.threadYield");

        // Unresolvable hierarchy must NOT blindly rewrite static sleep calls
        Path missingClassesDir = dir.resolve("classes-ad11-missing");
        Map<String, String> missingSources = new LinkedHashMap<>();
        missingSources.put("waveadmissing/MissingParentThread.java", ""
                + "package waveadmissing;\n"
                + "public class MissingParentThread extends Thread {}\n");
        missingSources.put("waveadmissing/UnknownSubCaller.java", ""
                + "package waveadmissing;\n"
                + "public class UnknownSubCaller {\n"
                + "    public static void go() throws InterruptedException { MissingParentThread.sleep(10L); }\n"
                + "}\n");
        compileSources(missingClassesDir, missingSources);
        byte[] unknownRaw = Files.readAllBytes(missingClassesDir.resolve("waveadmissing/UnknownSubCaller.class"));
        byte[] unknownTrans = transformWithLoader(
                WaveADJvmFixesTest.class.getClassLoader(),
                "waveadmissing/UnknownSubCaller", unknownRaw, "sync", true, false);
        assertTrue(collectMethodRefsAndCalls(unknownTrans).contains("waveadmissing/MissingParentThread.sleep(J)V"));

        Class<?> grandCls = Class.forName("wavead.GrandChildThread", true, loader);
        Class<?> hidingParentCls = Class.forName("wavead.HidingParentThread", true, loader);
        Class<?> callerCls = Class.forName("wavead.ThreadStaticCaller", true, loader);
        Method callInherited = callerCls.getMethod("callInherited");
        Method checkHoldsAndIntr = callerCls.getMethod("checkInheritedHoldsLockAndInterrupted", Object.class);
        Method callHidden = callerCls.getMethod("callHiddenAndNonHidden");
        Method unqualSleep = grandCls.getMethod("unqualifiedSleep");

        long wallStart = System.nanoTime();
        RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("ad11-run"), 1101L), sched -> {
            long t0 = sched.getVirtualTimeNs();
            callInherited.invoke(null);
            assertTrue(sched.getVirtualTimeNs() - t0 >= 3_500_000_000L,
                    "Inherited BaseThreadSub/GrandChildThread sleep calls + method ref must advance virtual time");

            Object grandInst = grandCls.getDeclaredConstructor().newInstance();
            long t1 = sched.getVirtualTimeNs();
            unqualSleep.invoke(grandInst);
            assertTrue(sched.getVirtualTimeNs() - t1 >= 1_200_000_000L);

            Thread.currentThread().interrupt();
            assertTrue((Boolean) checkHoldsAndIntr.invoke(null, new Object()));
            assertFalse(Thread.currentThread().isInterrupted());

            callHidden.invoke(null);
            assertEquals(77L, hidingParentCls.getField("lastHiddenSleepArg").getLong(null));
        });
        long wallMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - wallStart);
        assertEquals("pass", res.status, describe(res));
        assertTrue(wallMs < 4_000L, "Inherited subclass sleeps must use virtual time: " + wallMs + "ms");
    }
}
