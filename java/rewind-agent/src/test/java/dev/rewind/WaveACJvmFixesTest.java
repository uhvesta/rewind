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
import org.objectweb.asm.ClassWriter;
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
import java.io.Serializable;
import java.lang.invoke.LambdaMetafactory;
import java.lang.reflect.Method;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.time.Duration;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.Comparator;
import java.util.HashMap;
import java.util.Iterator;
import java.util.List;
import java.util.Map;
import java.util.concurrent.ArrayBlockingQueue;
import java.util.concurrent.BlockingQueue;
import java.util.concurrent.Delayed;
import java.util.concurrent.FutureTask;
import java.util.concurrent.RunnableFuture;
import java.util.concurrent.ThreadFactory;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;
import java.util.function.Supplier;

import static org.junit.jupiter.api.Assertions.*;

@Timeout(90)
public class WaveACJvmFixesTest {

    private static final String[] PROPS = {
            "rewind.bytecodeCacheDir", "rewind.bytecodeCache", "rewind.jarCacheDir",
            "rewind.granularity", "rewind.staleReads", "rewind.lineSteps", "rewind.staticUndoLog",
            "rewind.classSummaryFile", "rewind.targetBciSet", "rewind.teardownJoinMs"
    };

    private static final Handle LMF_HANDLE = new Handle(
            Opcodes.H_INVOKESTATIC,
            "java/lang/invoke/LambdaMetafactory",
            "metafactory",
            "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/invoke/MethodType;"
                    + "Ljava/lang/invoke/MethodType;Ljava/lang/invoke/MethodHandle;Ljava/lang/invoke/MethodType;)"
                    + "Ljava/lang/invoke/CallSite;",
            false);

    private static final Handle ALT_LMF_HANDLE = new Handle(
            Opcodes.H_INVOKESTATIC,
            "java/lang/invoke/LambdaMetafactory",
            "altMetafactory",
            "(Ljava/lang/invoke/MethodHandles$Lookup;Ljava/lang/String;Ljava/lang/invoke/MethodType;[Ljava/lang/Object;)"
                    + "Ljava/lang/invoke/CallSite;",
            false);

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
                WaveACJvmFixesTest.class.getClassLoader(), rawMap, transMap);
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

    private static RewindScheduler.SessionResult runSession(
            RewindScheduler.SessionConfig cfg,
            SessionBody body
    ) throws Throwable {
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            body.run(sched);
        } catch (Throwable t) {
            err = t;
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
        return res.status + ": " + res.failure.kind + " - " + res.failure.message;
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
                        for (Object a : args) {
                            if (a instanceof Handle) {
                                Handle h = (Handle) a;
                                out.add("handle:" + h.getOwner() + "." + h.getName() + h.getDesc());
                            }
                        }
                    }
                };
            }
        }, 0);
        return out;
    }

    private static final class BytecodeLoader extends ClassLoader {
        private final Map<String, byte[]> classes;

        BytecodeLoader(ClassLoader parent, Map<String, byte[]> classes) {
            super(parent);
            this.classes = classes;
        }

        @Override
        protected Class<?> findClass(String name) throws ClassNotFoundException {
            byte[] b = classes.get(name);
            if (b != null) {
                return defineClass(name, b, 0, b.length);
            }
            throw new ClassNotFoundException(name);
        }
    }

    private static Class<?> defineSingleClass(String binaryName, byte[] bytes) throws ClassNotFoundException {
        return new BytecodeLoader(WaveACJvmFixesTest.class.getClassLoader(),
                Collections.singletonMap(binaryName, bytes)).loadClass(binaryName);
    }

    // -------------------------------------------------------------------------
    // 1. AC-JVM-01: WorkQueueView.iterator() decrements seenCounts on repeated removals
    // -------------------------------------------------------------------------

    @Test
    void workQueueViewIteratorRepeatedRemovalsDropExactSubmissionClocks(@TempDir Path dir) throws Throwable {
        // Test removing (1st & 3rd -> keep 2nd) and (1st & 2nd -> keep 3rd) on JDK ArrayBlockingQueue
        // (uses seenCounts + taskHb) and RewindArrayBlockingQueue (uses stable node identities).
        for (boolean useRewindQueue : new boolean[]{false, true}) {
            String qTag = useRewindQueue ? "rewindq" : "jdkq";

            // (a) Remove 1st and 3rd occurrences via iterator().remove(), keeping ONLY 2nd occurrence
            {
                RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("ac01-keep2-" + qTag), 101L);
                cfg.detectRaces = true;
                Object marker = new Object();

                RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                    BlockingQueue<Runnable> wq = useRewindQueue
                            ? new RewindArrayBlockingQueue<>(8)
                            : new ArrayBlockingQueue<>(8);
                    RewindThreadPoolExecutor exec = new RewindThreadPoolExecutor(
                            1, 1, 0L, TimeUnit.MILLISECONDS, wq);
                    try {
                        RewindCountDownLatch blockerEntered = new RewindCountDownLatch(1);
                        RewindCountDownLatch releaseBlocker = new RewindCountDownLatch(1);
                        exec.execute(() -> {
                            blockerEntered.countDown();
                            try {
                                assertTrue(releaseBlocker.await(5L, TimeUnit.SECONDS));
                            } catch (InterruptedException e) {
                                throw new RuntimeException(e);
                            }
                        });
                        assertTrue(blockerEntered.await(5L, TimeUnit.SECONDS));

                        AtomicInteger runs = new AtomicInteger(0);
                        Runnable dup = () -> {
                            if (runs.incrementAndGet() == 1) {
                                RewindHooks.onFieldAccess(marker, "WaveAC$Box", "firstRemoved", false, false, "AC01.java", 1);
                                RewindHooks.onFieldAccess(marker, "WaveAC$Box", "secondKept", false, false, "AC01.java", 2);
                                RewindHooks.onFieldAccess(marker, "WaveAC$Box", "thirdRemoved", false, false, "AC01.java", 3);
                            }
                        };

                        AtomicInteger stage = new AtomicInteger(0);
                        RewindThread releaser = spawn("ac01-rel-" + qTag, () -> {
                            while (stage.getOpaque() != 4) {
                                RewindHooks.threadYield("AC01.java", 4);
                            }
                            releaseBlocker.countDown();
                        });

                        RewindThread t1 = spawn("ac01-t1-" + qTag, () -> {
                            RewindHooks.onFieldAccess(marker, "WaveAC$Box", "firstRemoved", true, false, "AC01.java", 5);
                            exec.execute(dup);
                            stage.setOpaque(1);
                        });
                        RewindThread t2 = spawn("ac01-t2-" + qTag, () -> {
                            while (stage.getOpaque() != 1) {
                                RewindHooks.threadYield("AC01.java", 6);
                            }
                            RewindHooks.onFieldAccess(marker, "WaveAC$Box", "secondKept", true, false, "AC01.java", 7);
                            exec.execute(dup);
                            stage.setOpaque(2);
                        });
                        RewindThread t3 = spawn("ac01-t3-" + qTag, () -> {
                            while (stage.getOpaque() != 2) {
                                RewindHooks.threadYield("AC01.java", 8);
                            }
                            RewindHooks.onFieldAccess(marker, "WaveAC$Box", "thirdRemoved", true, false, "AC01.java", 9);
                            exec.execute(dup);
                            stage.setOpaque(3);
                        });

                        while (stage.getOpaque() != 3) {
                            RewindHooks.threadYield("AC01.java", 10);
                        }
                        Iterator<Runnable> it = exec.getQueue().iterator();
                        assertSame(dup, it.next());
                        it.remove(); // drop 1st
                        assertSame(dup, it.next()); // keep 2nd
                        assertSame(dup, it.next());
                        it.remove(); // drop 3rd
                        assertFalse(it.hasNext());
                        assertEquals(1, exec.getQueue().size());
                        stage.setOpaque(4);

                        RewindHooks.threadJoin(t1, "AC01.java", 11);
                        RewindHooks.threadJoin(t2, "AC01.java", 12);
                        RewindHooks.threadJoin(t3, "AC01.java", 13);
                        RewindHooks.threadJoin(releaser, "AC01.java", 14);
                    } finally {
                        exec.shutdown();
                        assertTrue(exec.awaitTermination(5L, TimeUnit.SECONDS));
                    }
                });
                assertEquals("pass", res.status, () -> qTag + ": " + describe(res));
                List<CanonicalEvent> events = readEvents(cfg.runDir);
                assertTrue(hasDataRaceOn(events, "WaveAC$Box#firstRemoved"), qTag);
                assertFalse(hasDataRaceOn(events, "WaveAC$Box#secondKept"), qTag);
                assertTrue(hasDataRaceOn(events, "WaveAC$Box#thirdRemoved"), qTag);
            }

            // (b) Remove 1st and 2nd occurrences consecutively via iterator().remove(), keeping ONLY 3rd
            {
                RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("ac01-keep3-" + qTag), 102L);
                cfg.detectRaces = true;
                Object marker = new Object();

                RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                    BlockingQueue<Runnable> wq = useRewindQueue
                            ? new RewindArrayBlockingQueue<>(8)
                            : new ArrayBlockingQueue<>(8);
                    RewindThreadPoolExecutor exec = new RewindThreadPoolExecutor(
                            1, 1, 0L, TimeUnit.MILLISECONDS, wq);
                    try {
                        RewindCountDownLatch blockerEntered = new RewindCountDownLatch(1);
                        RewindCountDownLatch releaseBlocker = new RewindCountDownLatch(1);
                        exec.execute(() -> {
                            blockerEntered.countDown();
                            try {
                                assertTrue(releaseBlocker.await(5L, TimeUnit.SECONDS));
                            } catch (InterruptedException e) {
                                throw new RuntimeException(e);
                            }
                        });
                        assertTrue(blockerEntered.await(5L, TimeUnit.SECONDS));

                        AtomicInteger runs = new AtomicInteger(0);
                        Runnable dup = () -> {
                            if (runs.incrementAndGet() == 1) {
                                RewindHooks.onFieldAccess(marker, "WaveAC$Box", "dropA", false, false, "AC01.java", 21);
                                RewindHooks.onFieldAccess(marker, "WaveAC$Box", "dropB", false, false, "AC01.java", 22);
                                RewindHooks.onFieldAccess(marker, "WaveAC$Box", "keepC", false, false, "AC01.java", 23);
                            }
                        };

                        AtomicInteger stage = new AtomicInteger(0);
                        RewindThread releaser = spawn("ac01-b-rel-" + qTag, () -> {
                            while (stage.getOpaque() != 4) {
                                RewindHooks.threadYield("AC01.java", 24);
                            }
                            releaseBlocker.countDown();
                        });
                        RewindThread t1 = spawn("ac01-b-t1-" + qTag, () -> {
                            RewindHooks.onFieldAccess(marker, "WaveAC$Box", "dropA", true, false, "AC01.java", 25);
                            exec.execute(dup);
                            stage.setOpaque(1);
                        });
                        RewindThread t2 = spawn("ac01-b-t2-" + qTag, () -> {
                            while (stage.getOpaque() != 1) {
                                RewindHooks.threadYield("AC01.java", 26);
                            }
                            RewindHooks.onFieldAccess(marker, "WaveAC$Box", "dropB", true, false, "AC01.java", 27);
                            exec.execute(dup);
                            stage.setOpaque(2);
                        });
                        RewindThread t3 = spawn("ac01-b-t3-" + qTag, () -> {
                            while (stage.getOpaque() != 2) {
                                RewindHooks.threadYield("AC01.java", 28);
                            }
                            RewindHooks.onFieldAccess(marker, "WaveAC$Box", "keepC", true, false, "AC01.java", 29);
                            exec.execute(dup);
                            stage.setOpaque(3);
                        });

                        while (stage.getOpaque() != 3) {
                            RewindHooks.threadYield("AC01.java", 30);
                        }
                        Iterator<Runnable> it = exec.getQueue().iterator();
                        assertSame(dup, it.next());
                        it.remove(); // drop 1st
                        assertSame(dup, it.next());
                        it.remove(); // drop 2nd
                        assertSame(dup, it.next()); // keep 3rd
                        assertEquals(1, exec.getQueue().size());
                        stage.setOpaque(4);

                        RewindHooks.threadJoin(t1, "AC01.java", 31);
                        RewindHooks.threadJoin(t2, "AC01.java", 32);
                        RewindHooks.threadJoin(t3, "AC01.java", 33);
                        RewindHooks.threadJoin(releaser, "AC01.java", 34);
                    } finally {
                        exec.shutdown();
                        assertTrue(exec.awaitTermination(5L, TimeUnit.SECONDS));
                    }
                });
                assertEquals("pass", res.status, () -> qTag + ": " + describe(res));
                List<CanonicalEvent> events = readEvents(cfg.runDir);
                assertTrue(hasDataRaceOn(events, "WaveAC$Box#dropA"), qTag);
                assertTrue(hasDataRaceOn(events, "WaveAC$Box#dropB"), qTag);
                assertFalse(hasDataRaceOn(events, "WaveAC$Box#keepC"), qTag);
            }
        }
    }

    // -------------------------------------------------------------------------
    // 2. AC-JVM-02: Per-node clock queues keep single authoritative clock (no redundant FIFO taskHb)
    // -------------------------------------------------------------------------

    private static final class DelayedTask implements Runnable, Delayed {
        final int delayMs;
        final Runnable body;

        DelayedTask(int delayMs, Runnable body) {
            this.delayMs = delayMs;
            this.body = body;
        }

        @Override
        public long getDelay(TimeUnit unit) {
            return unit.convert(delayMs, TimeUnit.MILLISECONDS);
        }

        @Override
        public int compareTo(Delayed o) {
            return Integer.compare(this.delayMs, ((DelayedTask) o).delayMs);
        }

        @Override
        public void run() {
            body.run();
        }
    }

    @Test
    void perNodeClockQueuesDoNotMixClocksWithRedundantFifoTaskHb(@TempDir Path dir) throws Throwable {
        // (a) Direct queue insertion at front (RewindLinkedBlockingDeque.putFirst) after exec.execute():
        //     run 1 runs putFirst's copy and MUST acquire ONLY putFirst's clock, NOT exec.execute()'s FIFO clock.
        {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("ac02-lbd-front"), 201L);
            cfg.detectRaces = true;
            Object marker = new Object();

            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                RewindLinkedBlockingDeque<Runnable> dq = new RewindLinkedBlockingDeque<>();
                RewindThreadPoolExecutor exec = new RewindThreadPoolExecutor(
                        1, 1, 0L, TimeUnit.MILLISECONDS, dq);
                try {
                    RewindCountDownLatch blockerEntered = new RewindCountDownLatch(1);
                    RewindCountDownLatch releaseBlocker = new RewindCountDownLatch(1);
                    exec.execute(() -> {
                        blockerEntered.countDown();
                        try {
                            assertTrue(releaseBlocker.await(5L, TimeUnit.SECONDS));
                        } catch (InterruptedException e) {
                            throw new RuntimeException(e);
                        }
                    });
                    assertTrue(blockerEntered.await(5L, TimeUnit.SECONDS));

                    AtomicInteger runs = new AtomicInteger(0);
                    Runnable sharedTask = () -> {
                        if (runs.incrementAndGet() == 1) {
                            RewindHooks.onFieldAccess(marker, "WaveAC$Box", "frontClock", false, false, "AC02.java", 1);
                            RewindHooks.onFieldAccess(marker, "WaveAC$Box", "backExecClockLeak", false, false, "AC02.java", 2);
                        }
                    };

                    AtomicInteger stage = new AtomicInteger(0);
                    RewindThread releaser = spawn("ac02-lbd-rel", () -> {
                        while (stage.getOpaque() != 2) {
                            RewindHooks.threadYield("AC02.java", 3);
                        }
                        releaseBlocker.countDown();
                    });
                    RewindThread backSubmitter = spawn("ac02-lbd-back", () -> {
                        RewindHooks.onFieldAccess(marker, "WaveAC$Box", "backExecClockLeak", true, false, "AC02.java", 4);
                        exec.execute(sharedTask);
                        stage.setOpaque(1);
                    });
                    RewindThread frontSubmitter = spawn("ac02-lbd-front", () -> {
                        while (stage.getOpaque() != 1) {
                            RewindHooks.threadYield("AC02.java", 5);
                        }
                        RewindHooks.onFieldAccess(marker, "WaveAC$Box", "frontClock", true, false, "AC02.java", 6);
                        dq.putFirst(sharedTask);
                        stage.setOpaque(2);
                    });

                    RewindHooks.threadJoin(backSubmitter, "AC02.java", 7);
                    RewindHooks.threadJoin(frontSubmitter, "AC02.java", 8);
                    RewindHooks.threadJoin(releaser, "AC02.java", 9);
                } finally {
                    exec.shutdown();
                    assertTrue(exec.awaitTermination(5L, TimeUnit.SECONDS));
                }
            });
            assertEquals("pass", res.status, describe(res));
            List<CanonicalEvent> events = readEvents(cfg.runDir);
            assertFalse(hasDataRaceOn(events, "WaveAC$Box#frontClock"));
            assertTrue(hasDataRaceOn(events, "WaveAC$Box#backExecClockLeak"),
                    "Worker must NOT acquire redundant FIFO taskHb clock when deque node already carries clock");
        }

        // (b) RewindPriorityBlockingQueue, RewindDelayQueue, RewindArrayBlockingQueue, RewindLinkedBlockingQueue:
        //     direct queue insertion followed by exec.execute() of the SAME Runnable reference ->
        //     first execution runs the direct insertion's node and MUST NOT acquire second submission's taskHb clock.
        List<Map.Entry<String, Supplier<BlockingQueue<Runnable>>>> queueSuppliers = List.of(
                Map.entry("pbq", () -> new RewindPriorityBlockingQueue<>(11, (a, b) -> 0)),
                Map.entry("dq", () -> (BlockingQueue<Runnable>) (BlockingQueue<?>) new RewindDelayQueue<DelayedTask>()),
                Map.entry("abq", () -> new RewindArrayBlockingQueue<>(8)),
                Map.entry("lbq", () -> new RewindLinkedBlockingQueue<>())
        );
        for (Map.Entry<String, Supplier<BlockingQueue<Runnable>>> entry : queueSuppliers) {
            String tag = entry.getKey();
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("ac02-" + tag), 202L);
            cfg.detectRaces = true;
            Object marker = new Object();

            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                BlockingQueue<Runnable> q = entry.getValue().get();
                RewindThreadPoolExecutor exec = new RewindThreadPoolExecutor(
                        1, 1, 0L, TimeUnit.MILLISECONDS, q);
                try {
                    RewindCountDownLatch blockerEntered = new RewindCountDownLatch(1);
                    RewindCountDownLatch releaseBlocker = new RewindCountDownLatch(1);
                    Runnable blocker = new DelayedTask(0, () -> {
                        blockerEntered.countDown();
                        try {
                            assertTrue(releaseBlocker.await(5L, TimeUnit.SECONDS));
                        } catch (InterruptedException e) {
                            throw new RuntimeException(e);
                        }
                    });
                    exec.execute(blocker);
                    assertTrue(blockerEntered.await(5L, TimeUnit.SECONDS));

                    AtomicInteger runs = new AtomicInteger(0);
                    Runnable sharedTask = new DelayedTask(0, () -> {
                        if (runs.incrementAndGet() == 1) {
                            RewindHooks.onFieldAccess(marker, "WaveAC$Box", "directClock", false, false, "AC02.java", 20);
                            RewindHooks.onFieldAccess(marker, "WaveAC$Box", "execClockLeak", false, false, "AC02.java", 21);
                        }
                    });

                    AtomicInteger stage = new AtomicInteger(0);
                    RewindThread releaser = spawn("ac02-" + tag + "-rel", () -> {
                        while (stage.getOpaque() != 2) {
                            RewindHooks.threadYield("AC02.java", 22);
                        }
                        releaseBlocker.countDown();
                    });
                    RewindThread directSubmitter = spawn("ac02-" + tag + "-direct", () -> {
                        RewindHooks.onFieldAccess(marker, "WaveAC$Box", "directClock", true, false, "AC02.java", 23);
                        assertTrue(q.offer(sharedTask));
                        stage.setOpaque(1);
                    });
                    RewindThread execSubmitter = spawn("ac02-" + tag + "-exec", () -> {
                        while (stage.getOpaque() != 1) {
                            RewindHooks.threadYield("AC02.java", 24);
                        }
                        RewindHooks.onFieldAccess(marker, "WaveAC$Box", "execClockLeak", true, false, "AC02.java", 25);
                        exec.execute(sharedTask);
                        stage.setOpaque(2);
                    });

                    RewindHooks.threadJoin(directSubmitter, "AC02.java", 26);
                    RewindHooks.threadJoin(execSubmitter, "AC02.java", 27);
                    RewindHooks.threadJoin(releaser, "AC02.java", 28);
                } finally {
                    exec.shutdown();
                    assertTrue(exec.awaitTermination(5L, TimeUnit.SECONDS));
                }
            });
            assertEquals("pass", res.status, () -> tag + ": " + describe(res));
            List<CanonicalEvent> events = readEvents(cfg.runDir);
            assertFalse(hasDataRaceOn(events, "WaveAC$Box#directClock"), tag);
            assertTrue(hasDataRaceOn(events, "WaveAC$Box#execClockLeak"),
                    tag + ": redundant FIFO taskHb must not leak second occurrence clock onto first occurrence");
        }
    }

    // -------------------------------------------------------------------------
    // 3. AC-JVM-03: purge() and retainPresent() never introduce spurious HB edges
    // -------------------------------------------------------------------------

    private static final class DelayedFutureTask extends FutureTask<Void> implements Delayed {
        private final long delayMs;

        DelayedFutureTask(Runnable runnable, long delayMs) {
            super(runnable, null);
            this.delayMs = delayMs;
        }

        @Override
        public long getDelay(TimeUnit unit) {
            return unit.convert(delayMs, TimeUnit.MILLISECONDS);
        }

        @Override
        public int compareTo(Delayed o) {
            return Long.compare(this.delayMs, ((DelayedFutureTask) o).delayMs);
        }
    }

    @Test
    void purgeDoesNotIntroduceSpuriousHappensBeforeEdges(@TempDir Path dir) throws Throwable {
        List<Map.Entry<String, Supplier<BlockingQueue<Runnable>>>> queueSuppliers = List.of(
                Map.entry("lbq", () -> new RewindLinkedBlockingQueue<>()),
                Map.entry("abq", () -> new RewindArrayBlockingQueue<>(8)),
                Map.entry("lbd", () -> new RewindLinkedBlockingDeque<>()),
                Map.entry("pbq", () -> new RewindPriorityBlockingQueue<>(11,
                        Comparator.comparingInt(System::identityHashCode))),
                Map.entry("dq", () -> (BlockingQueue<Runnable>) (BlockingQueue<?>) new RewindDelayQueue<DelayedFutureTask>()),
                Map.entry("ltq", () -> new RewindLinkedTransferQueue<>()),
                Map.entry("jdk_abq", () -> new ArrayBlockingQueue<>(8))
        );

        for (Map.Entry<String, Supplier<BlockingQueue<Runnable>>> entry : queueSuppliers) {
            String tag = entry.getKey();
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("ac03-" + tag), 301L);
            cfg.detectRaces = true;
            Object marker = new Object();

            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                RewindThreadPoolExecutor exec = new RewindThreadPoolExecutor(
                        1, 1, 0L, TimeUnit.MILLISECONDS, entry.getValue().get());
                try {
                    RewindCountDownLatch blockerStarted = new RewindCountDownLatch(1);
                    RewindCountDownLatch releaseBlocker = new RewindCountDownLatch(1);
                    exec.execute(new DelayedFutureTask(() -> {
                        blockerStarted.countDown();
                        try {
                            assertTrue(releaseBlocker.await(5L, TimeUnit.SECONDS));
                        } catch (InterruptedException e) {
                            throw new RuntimeException(e);
                        }
                    }, 0L));
                    assertTrue(blockerStarted.await(5L, TimeUnit.SECONDS));

                    AtomicBoolean keptRan = new AtomicBoolean(false);
                    AtomicBoolean cancelledRan = new AtomicBoolean(false);
                    RunnableFuture<Void> keptFuture = new DelayedFutureTask(() -> keptRan.setOpaque(true), 0L);
                    RunnableFuture<Void> cancelledFuture = new DelayedFutureTask(() -> cancelledRan.setOpaque(true), 0L);

                    AtomicInteger stage = new AtomicInteger(0);
                    // Spawn purger and releaser BEFORE t1/t2 so neither has thread-spawn HB from t1 or t2.
                    RewindThread purger = spawn("ac03-purger-" + tag, () -> {
                        while (stage.getOpaque() != 2) {
                            RewindHooks.threadYield("AC03.java", 1);
                        }
                        exec.purge();
                        // purge() must NOT acquire HB from t1 (keptFuture) or t2 (cancelledFuture)!
                        RewindHooks.onFieldAccess(marker, "WaveAC$Box", "keptWrite", false, false, "AC03.java", 2);
                        RewindHooks.onFieldAccess(marker, "WaveAC$Box", "cancelledWrite", false, false, "AC03.java", 3);
                        assertEquals(1, exec.getQueue().size());
                        stage.setOpaque(3);
                    });
                    RewindThread releaser = spawn("ac03-rel-" + tag, () -> {
                        while (stage.getOpaque() != 3) {
                            RewindHooks.threadYield("AC03.java", 4);
                        }
                        releaseBlocker.countDown();
                    });

                    RewindThread t1 = spawn("ac03-t1-" + tag, () -> {
                        RewindHooks.onFieldAccess(marker, "WaveAC$Box", "keptWrite", true, false, "AC03.java", 5);
                        exec.execute(keptFuture);
                        stage.setOpaque(1);
                    });
                    RewindThread t2 = spawn("ac03-t2-" + tag, () -> {
                        while (stage.getOpaque() != 1) {
                            RewindHooks.threadYield("AC03.java", 6);
                        }
                        RewindHooks.onFieldAccess(marker, "WaveAC$Box", "cancelledWrite", true, false, "AC03.java", 7);
                        exec.execute(cancelledFuture);
                        assertTrue(cancelledFuture.cancel(false));
                        stage.setOpaque(2);
                    });

                    RewindHooks.threadJoin(t1, "AC03.java", 8);
                    RewindHooks.threadJoin(t2, "AC03.java", 9);
                    RewindHooks.threadJoin(purger, "AC03.java", 10);
                    RewindHooks.threadJoin(releaser, "AC03.java", 11);
                    while (!keptRan.getOpaque()) {
                        RewindHooks.threadYield("AC03.java", 12);
                    }
                    assertFalse(cancelledRan.getOpaque());
                } finally {
                    exec.shutdown();
                    assertTrue(exec.awaitTermination(5L, TimeUnit.SECONDS));
                }
            });
            assertEquals("pass", res.status, () -> tag + ": " + describe(res));
            List<CanonicalEvent> events = readEvents(cfg.runDir);
            assertTrue(hasDataRaceOn(events, "WaveAC$Box#keptWrite"),
                    tag + ": purge() must not acquire kept element's HB clock");
            assertTrue(hasDataRaceOn(events, "WaveAC$Box#cancelledWrite"),
                    tag + ": purge() must not acquire cancelled element's HB clock");
        }
    }

    // -------------------------------------------------------------------------
    // 4. AC-JVM-04: RewindDelayQueue acquires head clock via peekAndSee() BEFORE getDelay()
    // -------------------------------------------------------------------------

    private static final class MutableDelayed implements Delayed {
        private final Object raceMarker;
        private final String fieldName;
        private long delayNs;

        MutableDelayed(Object raceMarker, String fieldName) {
            this.raceMarker = raceMarker;
            this.fieldName = fieldName;
        }

        void publishDelay(long delayNs) {
            this.delayNs = delayNs;
            RewindHooks.onFieldAccess(raceMarker, "WaveAC$Box", fieldName, true, false, "AC04.java", 1);
        }

        @Override
        public long getDelay(TimeUnit unit) {
            RewindHooks.onFieldAccess(raceMarker, "WaveAC$Box", fieldName, false, false, "AC04.java", 2);
            return unit.convert(delayNs, TimeUnit.NANOSECONDS);
        }

        @Override
        public int compareTo(Delayed o) {
            return Long.compare(this.delayNs, ((MutableDelayed) o).delayNs);
        }
    }

    @Test
    void delayQueueAcquiresHeadPublicationClockBeforeGetDelay(@TempDir Path dir) throws Throwable {
        RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("ac04"), 401L);
        cfg.detectRaces = true;
        Object marker = new Object();

        RewindScheduler.SessionResult res = runSession(cfg, sched -> {
            // Cover poll(), take(), poll(timeout, unit), and drainTo() reading non-volatile fields inside getDelay().
            RewindDelayQueue<MutableDelayed> dqPoll = new RewindDelayQueue<>();
            RewindDelayQueue<MutableDelayed> dqTake = new RewindDelayQueue<>();
            RewindDelayQueue<MutableDelayed> dqTimedPoll = new RewindDelayQueue<>();
            RewindDelayQueue<MutableDelayed> dqDrain = new RewindDelayQueue<>();
            AtomicInteger stage = new AtomicInteger(0);

            // Spawn consumer BEFORE producer so consumer has no thread-spawn/join HB from producer.
            RewindThread consumer = spawn("ac04-consumer", () -> {
                while (stage.getOpaque() != 1) {
                    RewindHooks.threadYield("AC04.java", 10);
                }
                // poll() when NOT yet due (delay > 0): getDelay() must NOT race!
                assertNull(dqPoll.poll());
                // poll(timeout) when NOT yet due: getDelay() must NOT race!
                assertNull(dqTimedPoll.poll(1L, TimeUnit.MILLISECONDS));
                // drainTo() when due: getDelay() must NOT race!
                List<MutableDelayed> drained = new ArrayList<>();
                assertEquals(1, dqDrain.drainTo(drained, 4));
                assertEquals(1, drained.size());
                // take() when due: getDelay() must NOT race!
                assertNotNull(dqTake.take());
            });

            RewindThread producer = spawn("ac04-producer", () -> {
                MutableDelayed mPoll = new MutableDelayed(marker, "pollField");
                mPoll.publishDelay(500_000_000L);
                dqPoll.put(mPoll);

                MutableDelayed mTimedPoll = new MutableDelayed(marker, "timedPollField");
                mTimedPoll.publishDelay(500_000_000L);
                dqTimedPoll.put(mTimedPoll);

                MutableDelayed mDrain = new MutableDelayed(marker, "drainField");
                mDrain.publishDelay(0L);
                dqDrain.put(mDrain);

                MutableDelayed mTake = new MutableDelayed(marker, "takeField");
                mTake.publishDelay(0L);
                dqTake.put(mTake);

                stage.setOpaque(1);
            });

            RewindHooks.threadJoin(producer, "AC04.java", 11);
            RewindHooks.threadJoin(consumer, "AC04.java", 12);
        });
        assertEquals("pass", res.status, describe(res));
        List<CanonicalEvent> events = readEvents(cfg.runDir);
        assertFalse(hasDataRaceOn(events, "WaveAC$Box#pollField"),
                "RewindDelayQueue.poll() must call peekAndSee() before first.getDelay()");
        assertFalse(hasDataRaceOn(events, "WaveAC$Box#timedPollField"),
                "RewindDelayQueue.poll(timeout) must call peekAndSee() before first.getDelay()");
        assertFalse(hasDataRaceOn(events, "WaveAC$Box#drainField"),
                "RewindDelayQueue.drainTo() must call peekAndSee() before first.getDelay()");
        assertFalse(hasDataRaceOn(events, "WaveAC$Box#takeField"),
                "RewindDelayQueue.take() must call peekAndSee() before first.getDelay()");
    }

    // -------------------------------------------------------------------------
    // 5. AC-JVM-05: WorkQueueView insertions signal taskAvailable
    // -------------------------------------------------------------------------

    @Test
    void workQueueViewInsertionsWakeIdleWorkers(@TempDir Path dir) throws Throwable {
        RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("ac05"), 501L), sched -> {
            RewindThreadPoolExecutor exec = new RewindThreadPoolExecutor(
                    1, 1, 10L, TimeUnit.SECONDS, new RewindArrayBlockingQueue<>(2));
            try {
                assertEquals(1, exec.prestartAllCoreThreads());
                // Yield so worker 1 settles into taskAvailable.await().
                for (int i = 0; i < 5; i++) {
                    RewindHooks.threadYield("AC05.java", 1);
                }

                BlockingQueue<Runnable> q = exec.getQueue();
                RewindCountDownLatch offerDone = new RewindCountDownLatch(1);
                assertTrue(q.offer(offerDone::countDown));
                assertTrue(offerDone.await(5L, TimeUnit.SECONDS));

                RewindCountDownLatch addDone = new RewindCountDownLatch(1);
                assertTrue(q.add(addDone::countDown));
                assertTrue(addDone.await(5L, TimeUnit.SECONDS));

                RewindCountDownLatch putFastDone = new RewindCountDownLatch(1);
                q.put(putFastDone::countDown);
                assertTrue(putFastDone.await(5L, TimeUnit.SECONDS));

                RewindCountDownLatch timedOfferFastDone = new RewindCountDownLatch(1);
                assertTrue(q.offer(timedOfferFastDone::countDown, 100L, TimeUnit.MILLISECONDS));
                assertTrue(timedOfferFastDone.await(5L, TimeUnit.SECONDS));

                RewindCountDownLatch addAllDone = new RewindCountDownLatch(2);
                assertTrue(q.addAll(Arrays.asList(addAllDone::countDown, addAllDone::countDown)));
                assertTrue(addAllDone.await(5L, TimeUnit.SECONDS));

                // Slow-path put() and timed offer() after queue unblocks must also signal taskAvailable.
                RewindCountDownLatch blockerEntered = new RewindCountDownLatch(1);
                RewindCountDownLatch releaseBlocker = new RewindCountDownLatch(1);
                exec.execute(() -> {
                    blockerEntered.countDown();
                    try {
                        assertTrue(releaseBlocker.await(5L, TimeUnit.SECONDS));
                    } catch (InterruptedException e) {
                        throw new RuntimeException(e);
                    }
                });
                assertTrue(blockerEntered.await(5L, TimeUnit.SECONDS));
                // Fill queue(2)
                RewindCountDownLatch fillerDone = new RewindCountDownLatch(2);
                assertTrue(q.offer(fillerDone::countDown));
                assertTrue(q.offer(fillerDone::countDown));

                RewindCountDownLatch slowPutDone = new RewindCountDownLatch(1);
                RewindThread putter = spawn("ac05-slow-put", () -> {
                    q.put(slowPutDone::countDown);
                });
                for (int i = 0; i < 5; i++) {
                    RewindHooks.threadYield("AC05.java", 2);
                }
                releaseBlocker.countDown();
                RewindHooks.threadJoin(putter, "AC05.java", 3);
                assertTrue(fillerDone.await(5L, TimeUnit.SECONDS));
                assertTrue(slowPutDone.await(5L, TimeUnit.SECONDS));
            } finally {
                exec.shutdownNow();
                assertTrue(exec.awaitTermination(5L, TimeUnit.SECONDS));
            }
        });
        assertEquals("pass", res.status, describe(res));
    }

    // -------------------------------------------------------------------------
    // 6. AC-JVM-06: ScheduledThreadPoolExecutor.setCorePoolSize() starts workers for queued tasks
    // -------------------------------------------------------------------------

    @Test
    void scheduledExecutorSetCorePoolSizeStartsWorkersForQueuedTasks(@TempDir Path dir) throws Throwable {
        RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("ac06"), 601L), sched -> {
            // (a) Core=1: Task 1 occupies worker 1 waiting on Tasks 2 & 3; setCorePoolSize(3) unblocks it
            RewindScheduledThreadPoolExecutor stpe = new RewindScheduledThreadPoolExecutor(1);
            try {
                RewindCountDownLatch t1Started = new RewindCountDownLatch(1);
                RewindCountDownLatch queuedDone = new RewindCountDownLatch(2);
                RewindCountDownLatch t1Done = new RewindCountDownLatch(1);

                stpe.execute(() -> {
                    t1Started.countDown();
                    try {
                        assertTrue(queuedDone.await(5L, TimeUnit.SECONDS));
                    } catch (InterruptedException e) {
                        throw new RuntimeException(e);
                    }
                    t1Done.countDown();
                });
                assertTrue(t1Started.await(5L, TimeUnit.SECONDS));

                stpe.schedule(queuedDone::countDown, 0L, TimeUnit.MILLISECONDS);
                stpe.schedule(queuedDone::countDown, 0L, TimeUnit.MILLISECONDS);
                assertEquals(1, stpe.getPoolSize());
                assertEquals(2, stpe.getQueue().size());

                stpe.setCorePoolSize(3);
                assertEquals(3, stpe.getPoolSize());
                assertTrue(t1Done.await(5L, TimeUnit.SECONDS));
            } finally {
                stpe.shutdownNow();
                assertTrue(stpe.awaitTermination(5L, TimeUnit.SECONDS));
            }

            // (b) Capped at min(newCorePoolSize, liveWorkers + queued)
            RewindScheduledThreadPoolExecutor capped = new RewindScheduledThreadPoolExecutor(1);
            try {
                RewindCountDownLatch busy = new RewindCountDownLatch(1);
                RewindCountDownLatch release = new RewindCountDownLatch(1);
                capped.execute(() -> {
                    busy.countDown();
                    try {
                        assertTrue(release.await(5L, TimeUnit.SECONDS));
                    } catch (InterruptedException e) {
                        throw new RuntimeException(e);
                    }
                });
                assertTrue(busy.await(5L, TimeUnit.SECONDS));

                RewindCountDownLatch secondRan = new RewindCountDownLatch(1);
                capped.schedule(secondRan::countDown, 0L, TimeUnit.MILLISECONDS);
                assertEquals(1, capped.getPoolSize());
                assertEquals(1, capped.getQueue().size());

                capped.setCorePoolSize(6);
                assertEquals(2, capped.getPoolSize(),
                        "setCorePoolSize must spawn at most min(newCorePoolSize, liveWorkers + queued)");
                assertTrue(secondRan.await(5L, TimeUnit.SECONDS));
                release.countDown();
            } finally {
                capped.shutdownNow();
                assertTrue(capped.awaitTermination(5L, TimeUnit.SECONDS));
            }
        });
        assertEquals("pass", res.status, describe(res));
    }

    // -------------------------------------------------------------------------
    // 7. AC-JVM-07: Object::wait lambda implementation-handle bridges for ()V, (J)V, (JI)V
    // -------------------------------------------------------------------------

    @Test
    void objectWaitMethodReferencesBridgeToRewindHooks(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("ac07-classes");
        Map<String, String> sources = new HashMap<>();
        sources.put("waveac/WaitRefSample.java",
                "package waveac;\n"
                + "import java.io.Serializable;\n"
                + "import java.util.concurrent.atomic.AtomicBoolean;\n"
                + "public class WaitRefSample {\n"
                + "    @FunctionalInterface public interface Wait0 { void run() throws InterruptedException; }\n"
                + "    @FunctionalInterface public interface Wait1 { void run(long ms) throws InterruptedException; }\n"
                + "    @FunctionalInterface public interface Wait2 { void run(long ms, int ns) throws InterruptedException; }\n"
                + "    @FunctionalInterface public interface UnboundWait1 { void run(Object o, long ms) throws InterruptedException; }\n"
                + "    @FunctionalInterface public interface SerWait0 extends Serializable { void run(Object o) throws InterruptedException; }\n"
                + "    public static final class CustomLock {}\n"
                + "    public static void boundWait0(CustomLock lock, AtomicBoolean waiting, AtomicBoolean woken) throws InterruptedException {\n"
                + "        Wait0 fn = lock::wait;\n"
                + "        synchronized (lock) {\n"
                + "            waiting.set(true);\n"
                + "            fn.run();\n"
                + "            woken.set(true);\n"
                + "        }\n"
                + "    }\n"
                + "    public static void notifyLock(CustomLock lock) {\n"
                + "        synchronized (lock) {\n"
                + "            Runnable n = lock::notifyAll;\n"
                + "            n.run();\n"
                + "        }\n"
                + "    }\n"
                + "    public static void boundWait1(CustomLock lock, long ms) throws InterruptedException {\n"
                + "        Wait1 fn = lock::wait;\n"
                + "        synchronized (lock) {\n"
                + "            fn.run(ms);\n"
                + "        }\n"
                + "    }\n"
                + "    public static void boundWait2(CustomLock lock, long ms, int ns) throws InterruptedException {\n"
                + "        Wait2 fn = lock::wait;\n"
                + "        synchronized (lock) {\n"
                + "            fn.run(ms, ns);\n"
                + "        }\n"
                + "    }\n"
                + "    public static void unboundWait1(Object lock, long ms) throws InterruptedException {\n"
                + "        UnboundWait1 fn = Object::wait;\n"
                + "        synchronized (lock) {\n"
                + "            fn.run(lock, ms);\n"
                + "        }\n"
                + "    }\n"
                + "    public static SerWait0 serializableWait() {\n"
                + "        return Object::wait;\n"
                + "    }\n"
                + "}\n");
        compileSources(classesDir, sources);

        byte[] raw = Files.readAllBytes(classesDir.resolve("waveac/WaitRefSample.class"));
        byte[] transformed = transformWithLoader(
                WaveACJvmFixesTest.class.getClassLoader(), "waveac/WaitRefSample", raw, "sync", true, false);
        List<String> refs = collectMethodRefsAndCalls(transformed);
        assertTrue(refs.contains("dev/rewind/rt/RewindHooks.objectWait(Ljava/lang/Object;Ljava/lang/String;I)V"),
                refs.toString());
        assertTrue(refs.contains("dev/rewind/rt/RewindHooks.objectWait(Ljava/lang/Object;JLjava/lang/String;I)V"),
                refs.toString());
        assertTrue(refs.contains("dev/rewind/rt/RewindHooks.objectWait(Ljava/lang/Object;JILjava/lang/String;I)V"),
                refs.toString());
        assertTrue(RewindInstrumentationCoverage.snapshot().stream().anyMatch(
                e -> e.reason != null && e.reason.contains("serializable_lambda_not_rewritten")),
                "Serializable Object::wait must record degraded coverage without emitting bridge");

        ClassLoader loader = loadTransformedClasses(
                classesDir,
                new String[]{
                        "waveac/WaitRefSample",
                        "waveac/WaitRefSample$Wait0",
                        "waveac/WaitRefSample$Wait1",
                        "waveac/WaitRefSample$Wait2",
                        "waveac/WaitRefSample$UnboundWait1",
                        "waveac/WaitRefSample$SerWait0",
                        "waveac/WaitRefSample$CustomLock"
                },
                "sync", true, false);
        Class<?> sampleCls = Class.forName("waveac.WaitRefSample", true, loader);
        Class<?> lockCls = Class.forName("waveac.WaitRefSample$CustomLock", true, loader);
        Method boundWait0 = sampleCls.getMethod("boundWait0", lockCls, AtomicBoolean.class, AtomicBoolean.class);
        Method notifyLock = sampleCls.getMethod("notifyLock", lockCls);
        Method boundWait1 = sampleCls.getMethod("boundWait1", lockCls, long.class);
        Method boundWait2 = sampleCls.getMethod("boundWait2", lockCls, long.class, int.class);
        Method unboundWait1 = sampleCls.getMethod("unboundWait1", Object.class, long.class);

        long wallStart = System.nanoTime();
        RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("ac07-run"), 701L), sched -> {
            Object lock = lockCls.getDeclaredConstructor().newInstance();
            AtomicBoolean waiting = new AtomicBoolean(false);
            AtomicBoolean woken = new AtomicBoolean(false);

            RewindThread waiter = spawn("ac07-waiter", () -> boundWait0.invoke(null, lock, waiting, woken));
            while (!waiting.get()) {
                RewindHooks.threadYield("AC07.java", 1);
            }
            notifyLock.invoke(null, lock);
            RewindHooks.threadJoin(waiter, "AC07.java", 3);
            assertTrue(woken.get());

            long t0 = sched.getVirtualTimeNs();
            boundWait1.invoke(null, lock, 2_000L);
            assertTrue(sched.getVirtualTimeNs() - t0 >= 2_000_000_000L,
                    "bound wait(J)V must advance virtual time");

            t0 = sched.getVirtualTimeNs();
            boundWait2.invoke(null, lock, 1_500L, 250_000);
            assertTrue(sched.getVirtualTimeNs() - t0 >= 1_500_250_000L,
                    "bound wait(JI)V must advance virtual time");

            t0 = sched.getVirtualTimeNs();
            unboundWait1.invoke(null, lock, 1_000L);
            assertTrue(sched.getVirtualTimeNs() - t0 >= 1_000_000_000L,
                    "unbound Object::wait(J)V must advance virtual time");
        });
        long wallMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - wallStart);
        assertEquals("pass", res.status, describe(res));
        assertTrue(wallMs < 4_000L, "Virtual waits must not sleep in wall time: " + wallMs + "ms");
    }

    // -------------------------------------------------------------------------
    // 8. AC-JVM-08: WorkQueueView blocking ops preserve lockInterruptibly & interrupt check/clear
    // -------------------------------------------------------------------------

    @Test
    void workQueueViewBlockingOpsCheckAndClearInterruptBeforeFastPath(@TempDir Path dir) throws Throwable {
        RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("ac08"), 801L), sched -> {
            for (boolean useRewindQueue : new boolean[]{false, true}) {
                BlockingQueue<Runnable> wq = useRewindQueue
                        ? new RewindArrayBlockingQueue<>(4)
                        : new ArrayBlockingQueue<>(4);
                RewindThreadPoolExecutor exec = new RewindThreadPoolExecutor(
                        1, 1, 0L, TimeUnit.MILLISECONDS, wq);
                try {
                    BlockingQueue<Runnable> q = exec.getQueue();
                    Runnable sentinel = () -> {};
                    Runnable candidate = () -> {};

                    // Interrupted put() on non-full queue must throw InterruptedException, clear flag, and NOT insert
                    Thread.currentThread().interrupt();
                    assertThrows(InterruptedException.class, () -> q.put(candidate));
                    assertFalse(Thread.currentThread().isInterrupted());
                    assertEquals(0, q.size());

                    // Interrupted timed offer() (both >0 and 0 timeout) on non-full queue must throw & clear & NOT insert
                    Thread.currentThread().interrupt();
                    assertThrows(InterruptedException.class, () -> q.offer(candidate, 50L, TimeUnit.MILLISECONDS));
                    assertFalse(Thread.currentThread().isInterrupted());
                    assertEquals(0, q.size());

                    Thread.currentThread().interrupt();
                    assertThrows(InterruptedException.class, () -> q.offer(candidate, 0L, TimeUnit.MILLISECONDS));
                    assertFalse(Thread.currentThread().isInterrupted());
                    assertEquals(0, q.size());

                    // Seed 1 item via non-interruptible offer, then verify interrupted take() and poll(timeout) do NOT remove it
                    assertTrue(q.offer(sentinel));

                    Thread.currentThread().interrupt();
                    assertThrows(InterruptedException.class, q::take);
                    assertFalse(Thread.currentThread().isInterrupted());
                    assertSame(sentinel, q.peek());

                    Thread.currentThread().interrupt();
                    assertThrows(InterruptedException.class, () -> q.poll(50L, TimeUnit.MILLISECONDS));
                    assertFalse(Thread.currentThread().isInterrupted());
                    assertSame(sentinel, q.peek());

                    Thread.currentThread().interrupt();
                    assertThrows(InterruptedException.class, () -> q.poll(0L, TimeUnit.MILLISECONDS));
                    assertFalse(Thread.currentThread().isInterrupted());
                    assertSame(sentinel, q.poll());
                    assertTrue(q.isEmpty());
                } finally {
                    exec.shutdownNow();
                    assertTrue(exec.awaitTermination(5L, TimeUnit.SECONDS));
                }
            }
        });
        assertEquals("pass", res.status, describe(res));
    }

    // -------------------------------------------------------------------------
    // 9. AC-JVM-09: RewindScheduledThreadPoolExecutor bounds validation under common lock
    // -------------------------------------------------------------------------

    @Test
    void scheduledExecutorPoolSizeSettersValidateBoundsUnderCommonLock(@TempDir Path dir) throws Throwable {
        RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("ac09"), 901L), sched -> {
            RewindScheduledThreadPoolExecutor stpe = new RewindScheduledThreadPoolExecutor(2);
            try {
                assertThrows(IllegalArgumentException.class, () -> stpe.setCorePoolSize(-1));
                assertThrows(IllegalArgumentException.class, () -> stpe.setMaximumPoolSize(0));
                assertThrows(IllegalArgumentException.class, () -> stpe.setMaximumPoolSize(-5));

                assertThrows(IllegalArgumentException.class, () -> stpe.setMaximumPoolSize(1));
                assertEquals(Integer.MAX_VALUE, stpe.getMaximumPoolSize());

                stpe.setMaximumPoolSize(3);
                assertEquals(3, stpe.getMaximumPoolSize());
                assertThrows(IllegalArgumentException.class, () -> stpe.setCorePoolSize(4));
                assertEquals(2, stpe.getCorePoolSize());

                // Concurrent setter race must preserve 0 <= corePoolSize <= maximumPoolSize
                stpe.setMaximumPoolSize(6);
                stpe.setCorePoolSize(2);
                RewindThread coreMutator = spawn("ac09-core", () -> {
                    for (int target : new int[]{1, 5, 3, 6, 0, 2}) {
                        try {
                            stpe.setCorePoolSize(target);
                        } catch (IllegalArgumentException ignored) {
                        }
                        RewindHooks.threadYield("AC09.java", 1);
                    }
                });
                RewindThread maxMutator = spawn("ac09-max", () -> {
                    for (int target : new int[]{4, 2, 5, 1, 3}) {
                        try {
                            stpe.setMaximumPoolSize(target);
                        } catch (IllegalArgumentException ignored) {
                        }
                        RewindHooks.threadYield("AC09.java", 2);
                    }
                });
                RewindHooks.threadJoin(coreMutator, "AC09.java", 3);
                RewindHooks.threadJoin(maxMutator, "AC09.java", 4);
                assertTrue(stpe.getCorePoolSize() >= 0);
                assertTrue(stpe.getMaximumPoolSize() > 0);
                assertTrue(stpe.getCorePoolSize() <= stpe.getMaximumPoolSize(),
                        "corePoolSize=" + stpe.getCorePoolSize() + " must be <= maximumPoolSize=" + stpe.getMaximumPoolSize());
            } finally {
                stpe.shutdownNow();
                assertTrue(stpe.awaitTermination(5L, TimeUnit.SECONDS));
            }
        });
        assertEquals("pass", res.status, describe(res));
    }

    // -------------------------------------------------------------------------
    // 10. AC-JVM-10: RewindScheduledThreadPoolExecutor resolves current getThreadFactory()
    // -------------------------------------------------------------------------

    @Test
    void scheduledExecutorResolvesCurrentThreadFactoryForWorkers(@TempDir Path dir) throws Throwable {
        RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("ac10"), 1001L), sched -> {
            List<String> createdNames = Collections.synchronizedList(new ArrayList<>());
            ThreadFactory tf1 = r -> {
                RewindThread t = new RewindThread(r, "tf1-" + createdNames.size());
                createdNames.add(t.getName());
                return t;
            };
            ThreadFactory tf2 = r -> {
                RewindThread t = new RewindThread(r, "tf2-" + createdNames.size());
                createdNames.add(t.getName());
                return t;
            };

            RewindScheduledThreadPoolExecutor stpe = new RewindScheduledThreadPoolExecutor(1, tf1);
            try {
                assertThrows(NullPointerException.class, () -> stpe.setThreadFactory(null));
                assertTrue(stpe.prestartCoreThread());
                assertEquals(1, createdNames.size());
                assertTrue(createdNames.get(0).startsWith("tf1-"), createdNames.toString());

                // Replace factory via setThreadFactory() then grow corePoolSize with queued tasks
                stpe.setThreadFactory(tf2);
                assertSame(tf2, stpe.getThreadFactory());

                RewindCountDownLatch busy = new RewindCountDownLatch(1);
                RewindCountDownLatch queuedRan = new RewindCountDownLatch(1);
                AtomicReference<String> worker2Name = new AtomicReference<>();
                stpe.execute(() -> {
                    busy.countDown();
                    try {
                        assertTrue(queuedRan.await(5L, TimeUnit.SECONDS));
                    } catch (InterruptedException e) {
                        throw new RuntimeException(e);
                    }
                });
                assertTrue(busy.await(5L, TimeUnit.SECONDS));
                stpe.schedule(() -> {
                    worker2Name.set(Thread.currentThread().getName());
                    queuedRan.countDown();
                }, 0L, TimeUnit.MILLISECONDS);
                stpe.setCorePoolSize(2);
                assertTrue(queuedRan.await(5L, TimeUnit.SECONDS));
                assertNotNull(worker2Name.get());
                assertTrue(worker2Name.get().startsWith("tf2-"), "Expected tf2 worker, got " + worker2Name.get());
            } finally {
                stpe.shutdownNow();
                assertTrue(stpe.awaitTermination(5L, TimeUnit.SECONDS));
            }

            // Also verify subclass overriding getThreadFactory() dynamically is honored
            AtomicReference<ThreadFactory> dynamicFactory = new AtomicReference<>(tf1);
            RewindScheduledThreadPoolExecutor sub = new RewindScheduledThreadPoolExecutor(2, tf1) {
                @Override
                public ThreadFactory getThreadFactory() {
                    return dynamicFactory.get();
                }
            };
            try {
                dynamicFactory.set(tf2);
                AtomicReference<String> subWorkerName = new AtomicReference<>();
                RewindCountDownLatch done = new RewindCountDownLatch(1);
                sub.schedule(() -> {
                    subWorkerName.set(Thread.currentThread().getName());
                    done.countDown();
                }, 0L, TimeUnit.MILLISECONDS);
                assertTrue(done.await(5L, TimeUnit.SECONDS));
                assertTrue(subWorkerName.get().startsWith("tf2-"), "Expected dynamic getThreadFactory() tf2, got " + subWorkerName.get());
            } finally {
                sub.shutdownNow();
                assertTrue(sub.awaitTermination(5L, TimeUnit.SECONDS));
            }
        });
        assertEquals("pass", res.status, describe(res));
    }

    // -------------------------------------------------------------------------
    // 11. AC-JVM-11: Duration method-reference bridges for Thread::sleep & Thread::join
    // -------------------------------------------------------------------------

    @FunctionalInterface
    public interface DurationSleepFn {
        void sleep(Duration d) throws InterruptedException;
    }

    @FunctionalInterface
    public interface BoundDurationJoinFn {
        boolean join(Duration d) throws InterruptedException;
    }

    @FunctionalInterface
    public interface UnboundDurationJoinFn {
        boolean join(Thread t, Duration d) throws InterruptedException;
    }

    @FunctionalInterface
    public interface VoidBoundDurationJoinFn {
        void join(Duration d) throws InterruptedException;
    }

    @FunctionalInterface
    public interface SerializableSleepFn extends Serializable {
        void sleep(Duration d) throws InterruptedException;
    }

    @Test
    void durationMethodReferenceBridgesRouteThroughRewindDurationHooks(@TempDir Path dir) throws Throwable {
        String binName = "dev.rewind.testgen.WaveACDurationRefSample";
        String intName = binName.replace('.', '/');
        String sleepFnDesc = "L" + DurationSleepFn.class.getName().replace('.', '/') + ";";
        String boundJoinFnDesc = "L" + BoundDurationJoinFn.class.getName().replace('.', '/') + ";";
        String unboundJoinFnDesc = "L" + UnboundDurationJoinFn.class.getName().replace('.', '/') + ";";
        String voidJoinFnDesc = "L" + VoidBoundDurationJoinFn.class.getName().replace('.', '/') + ";";
        String serSleepFnDesc = "L" + SerializableSleepFn.class.getName().replace('.', '/') + ";";

        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC | Opcodes.ACC_FINAL, intName, null, "java/lang/Object", null);

        // static DurationSleepFn sleepRef() -> Thread::sleep(Duration)V
        {
            MethodVisitor mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "sleepRef",
                    "()" + sleepFnDesc, null, null);
            mv.visitCode();
            mv.visitInvokeDynamicInsn("sleep", "()" + sleepFnDesc, LMF_HANDLE,
                    Type.getMethodType("(Ljava/time/Duration;)V"),
                    new Handle(Opcodes.H_INVOKESTATIC, "java/lang/Thread", "sleep", "(Ljava/time/Duration;)V", false),
                    Type.getMethodType("(Ljava/time/Duration;)V"));
            mv.visitInsn(Opcodes.ARETURN);
            mv.visitMaxs(0, 0);
            mv.visitEnd();
        }

        // static BoundDurationJoinFn boundJoinRef(Thread t) -> t::join(Duration)Z
        {
            MethodVisitor mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "boundJoinRef",
                    "(Ljava/lang/Thread;)" + boundJoinFnDesc, null, null);
            mv.visitCode();
            mv.visitVarInsn(Opcodes.ALOAD, 0);
            mv.visitInvokeDynamicInsn("join", "(Ljava/lang/Thread;)" + boundJoinFnDesc, LMF_HANDLE,
                    Type.getMethodType("(Ljava/time/Duration;)Z"),
                    new Handle(Opcodes.H_INVOKEVIRTUAL, "java/lang/Thread", "join", "(Ljava/time/Duration;)Z", false),
                    Type.getMethodType("(Ljava/time/Duration;)Z"));
            mv.visitInsn(Opcodes.ARETURN);
            mv.visitMaxs(0, 0);
            mv.visitEnd();
        }

        // static UnboundDurationJoinFn unboundJoinRef() -> Thread::join(Duration)Z
        {
            MethodVisitor mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "unboundJoinRef",
                    "()" + unboundJoinFnDesc, null, null);
            mv.visitCode();
            mv.visitInvokeDynamicInsn("join", "()" + unboundJoinFnDesc, LMF_HANDLE,
                    Type.getMethodType("(Ljava/lang/Thread;Ljava/time/Duration;)Z"),
                    new Handle(Opcodes.H_INVOKEVIRTUAL, "java/lang/Thread", "join", "(Ljava/time/Duration;)Z", false),
                    Type.getMethodType("(Ljava/lang/Thread;Ljava/time/Duration;)Z"));
            mv.visitInsn(Opcodes.ARETURN);
            mv.visitMaxs(0, 0);
            mv.visitEnd();
        }

        // static VoidBoundDurationJoinFn voidBoundJoinRef(Thread t) -> void-adapted t::join(Duration)Z
        {
            MethodVisitor mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "voidBoundJoinRef",
                    "(Ljava/lang/Thread;)" + voidJoinFnDesc, null, null);
            mv.visitCode();
            mv.visitVarInsn(Opcodes.ALOAD, 0);
            mv.visitInvokeDynamicInsn("join", "(Ljava/lang/Thread;)" + voidJoinFnDesc, LMF_HANDLE,
                    Type.getMethodType("(Ljava/time/Duration;)V"),
                    new Handle(Opcodes.H_INVOKEVIRTUAL, "java/lang/Thread", "join", "(Ljava/time/Duration;)Z", false),
                    Type.getMethodType("(Ljava/time/Duration;)V"));
            mv.visitInsn(Opcodes.ARETURN);
            mv.visitMaxs(0, 0);
            mv.visitEnd();
        }

        // static SerializableSleepFn serializableSleepRef() -> (Serializable) Thread::sleep(Duration)V
        {
            MethodVisitor mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "serializableSleepRef",
                    "()" + serSleepFnDesc, null, null);
            mv.visitCode();
            mv.visitInvokeDynamicInsn("sleep", "()" + serSleepFnDesc, ALT_LMF_HANDLE,
                    Type.getMethodType("(Ljava/time/Duration;)V"),
                    new Handle(Opcodes.H_INVOKESTATIC, "java/lang/Thread", "sleep", "(Ljava/time/Duration;)V", false),
                    Type.getMethodType("(Ljava/time/Duration;)V"),
                    Integer.valueOf(LambdaMetafactory.FLAG_SERIALIZABLE));
            mv.visitInsn(Opcodes.ARETURN);
            mv.visitMaxs(0, 0);
            mv.visitEnd();
        }

        cw.visitEnd();
        byte[] transformed = transformWithLoader(
                WaveACJvmFixesTest.class.getClassLoader(), intName, cw.toByteArray(), "sync", true, false);
        List<String> refs = collectMethodRefsAndCalls(transformed);
        assertTrue(refs.contains(
                "dev/rewind/rt/RewindDurationHooks.threadSleep(Ljava/time/Duration;Ljava/lang/String;I)V"),
                refs.toString());
        assertTrue(refs.contains(
                "dev/rewind/rt/RewindDurationHooks.threadJoin(Ljava/lang/Thread;Ljava/time/Duration;Ljava/lang/String;I)Z"),
                refs.toString());
        assertTrue(RewindInstrumentationCoverage.snapshot().stream().anyMatch(
                e -> e.reason != null && e.reason.contains("serializable_lambda_not_rewritten")),
                "Serializable Thread::sleep(Duration) must record degraded coverage without emitting bridge");

        Class<?> sampleCls = defineSingleClass(binName, transformed);
        DurationSleepFn sleepFn = (DurationSleepFn) sampleCls.getMethod("sleepRef").invoke(null);
        Method boundJoinMethod = sampleCls.getMethod("boundJoinRef", Thread.class);
        UnboundDurationJoinFn unboundJoinFn = (UnboundDurationJoinFn) sampleCls.getMethod("unboundJoinRef").invoke(null);
        Method voidJoinMethod = sampleCls.getMethod("voidBoundJoinRef", Thread.class);

        long wallStart = System.nanoTime();
        RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("ac11"), 1101L), sched -> {
            long t0 = sched.getVirtualTimeNs();
            sleepFn.sleep(Duration.ofSeconds(3));
            assertTrue(sched.getVirtualTimeNs() - t0 >= 3_000_000_000L,
                    "Thread::sleep(Duration) ref must advance virtual time");

            RewindThread sleeper = spawn("ac11-sleeper", () -> {
                RewindHooks.threadSleep(1_000L, "AC11.java", 1);
            });
            BoundDurationJoinFn boundJoinFn = (BoundDurationJoinFn) boundJoinMethod.invoke(null, sleeper);
            long t1 = sched.getVirtualTimeNs();
            assertFalse(boundJoinFn.join(Duration.ofMillis(20)));
            assertTrue(sched.getVirtualTimeNs() - t1 >= 20_000_000L);

            assertTrue(unboundJoinFn.join(sleeper, Duration.ofSeconds(5)));

            RewindThread sleeper2 = spawn("ac11-sleeper2", () -> {
                RewindHooks.threadSleep(50L, "AC11.java", 2);
            });
            VoidBoundDurationJoinFn voidJoinFn = (VoidBoundDurationJoinFn) voidJoinMethod.invoke(null, sleeper2);
            voidJoinFn.join(Duration.ofSeconds(5));
            assertFalse(RewindHooks.threadIsAlive(sleeper2));
        });
        long wallMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - wallStart);
        assertEquals("pass", res.status, describe(res));
        assertTrue(wallMs < 4_000L, "Virtual duration sleep/join must not block in wall time: " + wallMs + "ms");
    }
}
