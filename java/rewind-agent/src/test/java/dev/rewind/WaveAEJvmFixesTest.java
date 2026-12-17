package dev.rewind;

import dev.rewind.agent.BytecodeCache;
import dev.rewind.agent.ClassSummaryIndex;
import dev.rewind.agent.FieldMetaCache;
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
import dev.rewind.rt.RewindReentrantLock;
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
import java.lang.ref.WeakReference;
import java.lang.reflect.Field;
import java.lang.reflect.Method;
import java.lang.reflect.Modifier;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.HashMap;
import java.util.Iterator;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.BlockingQueue;
import java.util.concurrent.Callable;
import java.util.concurrent.DelayQueue;
import java.util.concurrent.Delayed;
import java.util.concurrent.FutureTask;
import java.util.concurrent.ScheduledFuture;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;
import java.util.function.BooleanSupplier;
import java.util.function.Function;
import java.util.function.Predicate;
import java.util.function.Supplier;
import java.util.function.ToLongFunction;

import static org.junit.jupiter.api.Assertions.*;

@Timeout(90)
public class WaveAEJvmFixesTest {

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
                WaveAEJvmFixesTest.class.getClassLoader(), rawMap, transMap);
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
        StringBuilder sb = new StringBuilder();
        sb.append(res.status).append(": ").append(res.failure.kind).append(" - ").append(res.failure.message);
        if (res.failure.detail != null) {
            sb.append(" (detail=").append(res.failure.detail).append(")");
        }
        return sb.toString();
    }

    private static List<String> hookReferences(byte[] classBytes) {
        List<String> refs = new ArrayList<>();
        new ClassReader(classBytes).accept(new ClassVisitor(Opcodes.ASM9) {
            @Override
            public MethodVisitor visitMethod(int access, String name, String desc, String sig, String[] ex) {
                return new MethodVisitor(Opcodes.ASM9) {
                    @Override
                    public void visitMethodInsn(int op, String owner, String mName, String mDesc, boolean itf) {
                        if ("dev/rewind/rt/RewindHooks".equals(owner)) {
                            refs.add(mName);
                        }
                    }

                    @Override
                    public void visitInvokeDynamicInsn(String n, String d, Handle bsm, Object... args) {
                        for (Object a : args) {
                            if (a instanceof Handle && "dev/rewind/rt/RewindHooks".equals(((Handle) a).getOwner())) {
                                refs.add(((Handle) a).getName());
                            }
                        }
                    }
                };
            }
        }, 0);
        return refs;
    }

    private static long invokePeekDelayNanos(RewindDelayQueue<?> dq) throws Exception {
        Method m = RewindDelayQueue.class.getDeclaredMethod("peekDelayNanos");
        m.setAccessible(true);
        return (Long) m.invoke(dq);
    }

    private static final class DelayedRunnable implements Runnable, Delayed {
        final long deadlineNs;
        final Runnable body;

        DelayedRunnable(long deadlineNs, Runnable body) {
            this.deadlineNs = deadlineNs;
            this.body = body;
        }

        @Override
        public void run() {
            body.run();
        }

        @Override
        public long getDelay(TimeUnit unit) {
            return unit.convert(deadlineNs - RewindHooks.nanoTime(), TimeUnit.NANOSECONDS);
        }

        @Override
        public int compareTo(Delayed o) {
            if (o instanceof DelayedRunnable) {
                return Long.compare(this.deadlineNs, ((DelayedRunnable) o).deadlineNs);
            }
            return Long.compare(getDelay(TimeUnit.NANOSECONDS), o.getDelay(TimeUnit.NANOSECONDS));
        }
    }

    // -------------------------------------------------------------------------
    // 1. AE-JVM-01: Temporary HB visibility overlay never erases sync acquired
    //    inside equals(), compareTo(), or getDelay()
    // -------------------------------------------------------------------------

    @Test
    void hbOverlayPreservesSyncInsideEqualsCompareToAndGetDelay(@TempDir Path dir) throws Throwable {
        class OverlayItem implements Runnable, Delayed {
            final Object marker;
            final String eqField;
            final String leakAfterContains;
            final String leakAfterRemove;
            final String cmpField;
            final String leakAfterCmp;
            final String delayField;
            final String leakAfterDelay;
            final int id;
            final long deadlineNs;
            final AtomicReference<Runnable> onCompareHook;
            final AtomicReference<Runnable> onGetDelayHook;

            OverlayItem(
                    Object marker,
                    String prefix,
                    int id,
                    long deadlineNs,
                    AtomicReference<Runnable> onCompareHook,
                    AtomicReference<Runnable> onGetDelayHook
            ) {
                this.marker = marker;
                this.eqField = prefix + "_eq";
                this.leakAfterContains = prefix + "_leakContains";
                this.leakAfterRemove = prefix + "_leakRemove";
                this.cmpField = prefix + "_cmp";
                this.leakAfterCmp = prefix + "_leakCmp";
                this.delayField = prefix + "_delay";
                this.leakAfterDelay = prefix + "_leakDelay";
                this.id = id;
                this.deadlineNs = deadlineNs;
                this.onCompareHook = onCompareHook;
                this.onGetDelayHook = onGetDelayHook;
            }

            void publishAll(String loc, int line) {
                for (String f : Arrays.asList(
                        eqField, leakAfterContains, leakAfterRemove, cmpField, leakAfterCmp, delayField, leakAfterDelay)) {
                    RewindHooks.onFieldAccess(marker, "WaveAE$Ov", f, true, false, loc, line);
                }
            }

            void readEq(String loc, int line) {
                RewindHooks.onFieldAccess(marker, "WaveAE$Ov", eqField, false, false, loc, line);
            }

            void readCmp(String loc, int line) {
                RewindHooks.onFieldAccess(marker, "WaveAE$Ov", cmpField, false, false, loc, line);
            }

            void readDelay(String loc, int line) {
                RewindHooks.onFieldAccess(marker, "WaveAE$Ov", delayField, false, false, loc, line);
            }

            @Override
            public void run() {
            }

            @Override
            public long getDelay(TimeUnit unit) {
                readDelay("AE01.java", 40);
                if (onGetDelayHook != null && onGetDelayHook.get() != null) {
                    onGetDelayHook.get().run();
                }
                return unit.convert(deadlineNs - RewindHooks.nanoTime(), TimeUnit.NANOSECONDS);
            }

            @Override
            public int compareTo(Delayed o) {
                readCmp("AE01.java", 41);
                if (o instanceof OverlayItem) {
                    ((OverlayItem) o).readCmp("AE01.java", 42);
                }
                if (onCompareHook != null && onCompareHook.get() != null) {
                    onCompareHook.get().run();
                }
                return Integer.compare(this.id, ((OverlayItem) o).id);
            }
        }

        final class SyncProbe {
            final int wantId;
            final Runnable syncInsideEquals;

            SyncProbe(int wantId, Runnable syncInsideEquals) {
                this.wantId = wantId;
                this.syncInsideEquals = syncInsideEquals;
            }

            @Override
            public boolean equals(Object obj) {
                if (obj instanceof OverlayItem) {
                    OverlayItem it = (OverlayItem) obj;
                    it.readEq("AE01.java", 50);
                    if (syncInsideEquals != null) {
                        syncInsideEquals.run();
                    }
                    return it.id == wantId;
                }
                return false;
            }
        }

        final class StpeOverlayItem extends OverlayItem {
            StpeOverlayItem(Object marker, String prefix, int id, long deadlineNs) {
                super(marker, prefix, id, deadlineNs, null, null);
            }

            @Override
            public boolean equals(Object obj) {
                if (obj instanceof SyncProbe) {
                    SyncProbe probe = (SyncProbe) obj;
                    readEq("AE01.java", 50);
                    if (probe.syncInsideEquals != null) {
                        probe.syncInsideEquals.run();
                    }
                    return this.id == probe.wantId;
                }
                return super.equals(obj);
            }
        }

        // Part A: equals() across lbq, abq, lbd, pbq, dq, ltq, and stpe.getQueue()
        List<String> kinds = Arrays.asList("lbq", "abq", "lbd", "pbq", "dq", "ltq", "stpe");
        for (String kind : kinds) {
            RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("ae01-eq-" + kind), 101L);
            cfg.detectRaces = true;
            Object marker = new Object();

            RewindScheduler.SessionResult res = runSession(cfg, sched -> {
                BlockingQueue<OverlayItem> q;
                RewindScheduledThreadPoolExecutor stpe = null;
                RewindCountDownLatch stpeGate = new RewindCountDownLatch(1);
                RewindCountDownLatch stpeIn = new RewindCountDownLatch(1);
                switch (kind) {
                    case "lbq": q = new RewindLinkedBlockingQueue<>(); break;
                    case "abq": q = new RewindArrayBlockingQueue<>(8); break;
                    case "lbd": q = new RewindLinkedBlockingDeque<>(); break;
                    case "pbq": q = new RewindPriorityBlockingQueue<>(); break;
                    case "dq": q = new RewindDelayQueue<>(); break;
                    case "ltq": q = new RewindLinkedTransferQueue<>(); break;
                    case "stpe":
                        stpe = new RewindScheduledThreadPoolExecutor(1) {
                            @Override
                            protected <V> java.util.concurrent.RunnableScheduledFuture<V> decorateTask(
                                    Runnable runnable, java.util.concurrent.RunnableScheduledFuture<V> task) {
                                if (!(runnable instanceof StpeOverlayItem)) {
                                    return task;
                                }
                                return new java.util.concurrent.RunnableScheduledFuture<V>() {
                                    @Override public boolean isPeriodic() { return task.isPeriodic(); }
                                    @Override public long getDelay(TimeUnit unit) { return task.getDelay(unit); }
                                    @Override public int compareTo(Delayed o) { return task.compareTo(o); }
                                    @Override public void run() { task.run(); }
                                    @Override public boolean cancel(boolean mayInterrupt) { return task.cancel(mayInterrupt); }
                                    @Override public boolean isCancelled() { return task.isCancelled(); }
                                    @Override public boolean isDone() { return task.isDone(); }
                                    @Override public V get() throws InterruptedException, java.util.concurrent.ExecutionException { return task.get(); }
                                    @Override public V get(long timeout, TimeUnit unit)
                                            throws InterruptedException, java.util.concurrent.ExecutionException, java.util.concurrent.TimeoutException {
                                        return task.get(timeout, unit);
                                    }
                                    @Override public boolean equals(Object obj) { return runnable.equals(obj); }
                                };
                            }
                        };
                        stpe.execute(() -> {
                            stpeIn.countDown();
                            try {
                                assertTrue(stpeGate.await(5L, TimeUnit.SECONDS));
                            } catch (InterruptedException ignored) {
                            }
                        });
                        assertTrue(stpeIn.await(5L, TimeUnit.SECONDS));
                        @SuppressWarnings({"unchecked", "rawtypes"})
                        BlockingQueue<OverlayItem> rawQ = (BlockingQueue) stpe.getQueue();
                        q = rawQ;
                        break;
                    default: throw new AssertionError(kind);
                }

                try {
                    OverlayItem item = "stpe".equals(kind)
                            ? new StpeOverlayItem(marker, "A", 1, Long.MAX_VALUE / 4)
                            : new OverlayItem(marker, "A", 1, Long.MAX_VALUE / 4, null, null);
                    AtomicInteger stage = new AtomicInteger(0);
                    RewindScheduledThreadPoolExecutor finalStpe = stpe;

                    RewindThread pub = spawn("ae01-pub-" + kind, () -> {
                        item.publishAll("AE01.java", 1);
                        if (finalStpe != null) {
                            finalStpe.schedule((Runnable) item, 60L, TimeUnit.SECONDS);
                        } else {
                            q.offer(item);
                        }
                        stage.setOpaque(1);
                    });

                    RewindThread syncWriter = spawn("ae01-sync-" + kind, () -> {
                        RewindHooks.onFieldAccess(marker, "WaveAE$Ov", "syncAfterContains", true, false, "AE01.java", 2);
                        RewindHooks.onFieldAccess(marker, "WaveAE$Ov", "syncAfterRemove", true, false, "AE01.java", 3);
                        RewindHooks.onFieldAccess(marker, "WaveAE$Ov", "volSync", true, true, "AE01.java", 4);
                        while (stage.getOpaque() != 1) {
                            RewindHooks.threadYield("AE01.java", 5);
                        }
                        stage.setOpaque(2);
                    });

                    while (stage.getOpaque() != 2) {
                        RewindHooks.threadYield("AE01.java", 6);
                    }

                    Runnable acquireVolatileSync = () ->
                            RewindHooks.onFieldAccess(marker, "WaveAE$Ov", "volSync", false, true, "AE01.java", 7);

                    // contains() must see item.eqField (overlay) AND preserve volatile sync acquired inside equals(),
                    // while still NOT leaking item's publication clock after contains() returns!
                    assertFalse(q.contains(new SyncProbe(999, acquireVolatileSync)));
                    RewindHooks.onFieldAccess(marker, "WaveAE$Ov", "syncAfterContains", false, false, "AE01.java", 8);
                    RewindHooks.onFieldAccess(marker, "WaveAE$Ov", item.leakAfterContains, false, false, "AE01.java", 9);

                    // Same for failed remove(): volatile sync inside equals() stays, item's clock does not leak!
                    assertFalse(q.remove(new SyncProbe(888, acquireVolatileSync)));
                    RewindHooks.onFieldAccess(marker, "WaveAE$Ov", "syncAfterRemove", false, false, "AE01.java", 10);
                    RewindHooks.onFieldAccess(marker, "WaveAE$Ov", item.leakAfterRemove, false, false, "AE01.java", 11);

                    RewindHooks.threadJoin(pub, "AE01.java", 12);
                    RewindHooks.threadJoin(syncWriter, "AE01.java", 13);
                } finally {
                    if (stpe != null) {
                        stpeGate.countDown();
                        stpe.shutdownNow();
                        assertTrue(stpe.awaitTermination(5L, TimeUnit.SECONDS));
                    }
                }
            });
            assertEquals("pass", res.status, kind + ": " + describe(res));
            List<CanonicalEvent> events = readEvents(cfg.runDir);
            assertFalse(hasDataRaceOn(events, "WaveAE$Ov#A_eq"), kind + " had false race on A_eq");
            assertFalse(hasDataRaceOn(events, "WaveAE$Ov#syncAfterContains"),
                    kind + " erased sync acquired inside contains() equals()");
            assertFalse(hasDataRaceOn(events, "WaveAE$Ov#syncAfterRemove"),
                    kind + " erased sync acquired inside failed remove() equals()");
            assertTrue(hasDataRaceOn(events, "WaveAE$Ov#A_leakContains"),
                    kind + " leaked publication HB after contains()");
            assertTrue(hasDataRaceOn(events, "WaveAE$Ov#A_leakRemove"),
                    kind + " leaked publication HB after failed remove()");
        }

        // Part B: nested compareTo() + contains() + getDelay() preserving RewindReentrantLock sync
        RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("ae01-cmp-delay"), 102L);
        cfg.detectRaces = true;
        Object marker = new Object();

        RewindScheduler.SessionResult res = runSession(cfg, sched -> {
            RewindPriorityBlockingQueue<OverlayItem> pbq = new RewindPriorityBlockingQueue<>();
            RewindLinkedBlockingQueue<OverlayItem> auxQ = new RewindLinkedBlockingQueue<>();
            RewindDelayQueue<OverlayItem> dq = new RewindDelayQueue<>();
            RewindReentrantLock cmpLock = new RewindReentrantLock();
            AtomicInteger stage = new AtomicInteger(0);

            long futureDeadline = RewindHooks.nanoTime() + TimeUnit.SECONDS.toNanos(10L);
            OverlayItem p1 = new OverlayItem(marker, "CMP1", 1, futureDeadline, null, null);
            OverlayItem auxItem = new OverlayItem(marker, "AUX", 10, futureDeadline, null, null);
            AtomicReference<Runnable> delayHook = new AtomicReference<>();
            OverlayItem d1 = new OverlayItem(marker, "DEL1", 1, futureDeadline, null, delayHook);

            RewindThread pub = spawn("ae01-pub-cmp", () -> {
                p1.publishAll("AE01.java", 20);
                pbq.offer(p1);
                auxItem.publishAll("AE01.java", 21);
                auxQ.offer(auxItem);
                d1.publishAll("AE01.java", 22);
                dq.offer(d1);
                stage.setOpaque(1);
            });

            RewindThread syncWriter = spawn("ae01-sync-cmp", () -> {
                while (stage.getOpaque() != 1) {
                    RewindHooks.threadYield("AE01.java", 23);
                }
                cmpLock.lock();
                try {
                    RewindHooks.onFieldAccess(marker, "WaveAE$Ov", "syncCmpData", true, false, "AE01.java", 24);
                    RewindHooks.onFieldAccess(marker, "WaveAE$Ov", "syncDelayData", true, false, "AE01.java", 25);
                } finally {
                    cmpLock.unlock();
                }
                stage.setOpaque(2);
            });

            while (stage.getOpaque() != 2) {
                RewindHooks.threadYield("AE01.java", 26);
            }

            AtomicReference<Runnable> cmpHook = new AtomicReference<>(() -> {
                // Nested overlay inside compareTo(): auxQ.contains(...) must push/pop cleanly without erasing lock sync
                assertFalse(auxQ.contains(new SyncProbe(999, null)));
                cmpLock.lock();
                cmpLock.unlock();
            });
            OverlayItem p2 = new OverlayItem(marker, "CMP2", 2, futureDeadline, cmpHook, null);
            pbq.offer(p2);

            RewindHooks.onFieldAccess(marker, "WaveAE$Ov", "syncCmpData", false, false, "AE01.java", 27);
            RewindHooks.onFieldAccess(marker, "WaveAE$Ov", p1.leakAfterCmp, false, false, "AE01.java", 28);
            RewindHooks.onFieldAccess(marker, "WaveAE$Ov", auxItem.leakAfterContains, false, false, "AE01.java", 29);

            // Now test getDelay() inside RewindDelayQueue.poll() (returns null because unexpired)
            delayHook.set(() -> {
                cmpLock.lock();
                cmpLock.unlock();
            });
            assertNull(dq.poll());
            RewindHooks.onFieldAccess(marker, "WaveAE$Ov", "syncDelayData", false, false, "AE01.java", 30);
            RewindHooks.onFieldAccess(marker, "WaveAE$Ov", d1.leakAfterDelay, false, false, "AE01.java", 31);

            RewindHooks.threadJoin(pub, "AE01.java", 32);
            RewindHooks.threadJoin(syncWriter, "AE01.java", 33);
        });
        assertEquals("pass", res.status, describe(res));
        List<CanonicalEvent> events = readEvents(cfg.runDir);
        assertFalse(hasDataRaceOn(events, "WaveAE$Ov#CMP1_cmp"));
        assertFalse(hasDataRaceOn(events, "WaveAE$Ov#AUX_eq"));
        assertFalse(hasDataRaceOn(events, "WaveAE$Ov#DEL1_delay"));
        assertFalse(hasDataRaceOn(events, "WaveAE$Ov#syncCmpData"), "compareTo() erased lock sync");
        assertFalse(hasDataRaceOn(events, "WaveAE$Ov#syncDelayData"), "getDelay() erased lock sync");
        assertTrue(hasDataRaceOn(events, "WaveAE$Ov#CMP1_leakCmp"), "compareTo() leaked publication HB");
        assertTrue(hasDataRaceOn(events, "WaveAE$Ov#AUX_leakContains"), "nested contains() leaked publication HB");
        assertTrue(hasDataRaceOn(events, "WaveAE$Ov#DEL1_leakDelay"), "poll()==null leaked getDelay() publication HB");
    }

    // -------------------------------------------------------------------------
    // 2. AE-JVM-02: DelayQueue poll/timed poll/take/drainTo/peekDelayNanos use
    //    overlay for getDelay() and permanently merge ONLY on expose/remove
    // -------------------------------------------------------------------------

    @Test
    void delayQueueGetDelayOverlayMergesPermanentlyOnlyWhenExposedOrRemoved(@TempDir Path dir) throws Throwable {
        final class DelayPayload implements Delayed {
            final Object marker;
            final String delayField;
            final String leakField;
            final String deliveredField;
            final long deadlineNs;

            DelayPayload(Object marker, String tag, long deadlineNs) {
                this.marker = marker;
                this.delayField = tag + "_delay";
                this.leakField = tag + "_leak";
                this.deliveredField = tag + "_delivered";
                this.deadlineNs = deadlineNs;
            }

            void writeAll(String loc, int line) {
                RewindHooks.onFieldAccess(marker, "WaveAE$DQ", delayField, true, false, loc, line);
                RewindHooks.onFieldAccess(marker, "WaveAE$DQ", leakField, true, false, loc, line + 1);
                RewindHooks.onFieldAccess(marker, "WaveAE$DQ", deliveredField, true, false, loc, line + 2);
            }

            @Override
            public long getDelay(TimeUnit unit) {
                RewindHooks.onFieldAccess(marker, "WaveAE$DQ", delayField, false, false, "AE02.java", 50);
                return unit.convert(deadlineNs - RewindHooks.nanoTime(), TimeUnit.NANOSECONDS);
            }

            @Override
            public int compareTo(Delayed o) {
                return Long.compare(this.deadlineNs, ((DelayPayload) o).deadlineNs);
            }
        }

        RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("ae02"), 201L);
        cfg.detectRaces = true;
        Object marker = new Object();

        RewindScheduler.SessionResult res = runSession(cfg, sched -> {
            RewindDelayQueue<DelayPayload> dq = new RewindDelayQueue<>();
            AtomicInteger stage = new AtomicInteger(0);
            long baseNs = RewindHooks.nanoTime();

            DelayPayload peekOnly = new DelayPayload(marker, "peekDelay", baseNs + TimeUnit.MILLISECONDS.toNanos(500L));
            DelayPayload pollNull = new DelayPayload(marker, "pollNull", baseNs + TimeUnit.MILLISECONDS.toNanos(500L));
            DelayPayload timedNull = new DelayPayload(marker, "timedNull", baseNs + TimeUnit.MILLISECONDS.toNanos(500L));
            DelayPayload drainZero = new DelayPayload(marker, "drainZero", baseNs + TimeUnit.MILLISECONDS.toNanos(500L));
            DelayPayload interruptedTake = new DelayPayload(marker, "intTake", baseNs + TimeUnit.MILLISECONDS.toNanos(500L));
            DelayPayload swappedHead = new DelayPayload(marker, "swapHead", baseNs + TimeUnit.MILLISECONDS.toNanos(500L));
            DelayPayload actualDue = new DelayPayload(marker, "actualDue", baseNs);

            RewindThread pub1 = spawn("ae02-pub1", () -> {
                for (DelayPayload p : Arrays.asList(peekOnly, pollNull, timedNull, drainZero, interruptedTake, swappedHead)) {
                    p.writeAll("AE02.java", 1);
                }
                dq.offer(peekOnly);
                stage.setOpaque(1);
            });

            while (stage.getOpaque() != 1) {
                RewindHooks.threadYield("AE02.java", 10);
            }

            // (1) peekDelayNanos() -> sees delayField via overlay, does NOT permanently merge
            assertTrue(invokePeekDelayNanos(dq) > 0L);
            RewindHooks.onFieldAccess(marker, "WaveAE$DQ", peekOnly.leakField, false, false, "AE02.java", 11);
            assertSame(peekOnly, dq.poll(1L, TimeUnit.SECONDS)); // clean out after deadline

            // (2) poll() when unexpired -> null, no leak
            dq.offer(pollNull);
            // Put a separate non-joined thread test via consumer thread so consumer doesn't already have pub1 HB
            RewindThread consumer = spawn("ae02-consumer", () -> {
                while (stage.getOpaque() != 2) {
                    RewindHooks.threadYield("AE02.java", 12);
                }
                assertNull(dq.poll());
                RewindHooks.onFieldAccess(marker, "WaveAE$DQ", pollNull.leakField, false, false, "AE02.java", 13);

                assertNull(dq.poll(20L, TimeUnit.MILLISECONDS));
                RewindHooks.onFieldAccess(marker, "WaveAE$DQ", timedNull.leakField, false, false, "AE02.java", 14);

                List<DelayPayload> out = new ArrayList<>();
                assertEquals(0, dq.drainTo(out, 4));
                RewindHooks.onFieldAccess(marker, "WaveAE$DQ", drainZero.leakField, false, false, "AE02.java", 15);
            });

            dq.clear();
            RewindThread pubFresh = spawn("ae02-pubFresh", () -> {
                long freshBase = RewindHooks.nanoTime();
                DelayPayload freshUnexpired = new DelayPayload(
                        marker, "freshUnexp", freshBase + TimeUnit.MILLISECONDS.toNanos(600L));
                freshUnexpired.writeAll("AE02.java", 16);
                // Re-publish under fresh consumer check
                dq.offer(freshUnexpired);
                stage.setOpaque(2);
            });
            RewindHooks.threadJoin(consumer, "AE02.java", 17);
            RewindHooks.threadJoin(pubFresh, "AE02.java", 18);

            // Clean queue and run dedicated unjoined consumer tests per operation
            dq.clear();
            AtomicInteger subStage = new AtomicInteger(0);
            long tNow = RewindHooks.nanoTime();
            DelayPayload uPoll = new DelayPayload(marker, "uPoll", tNow + TimeUnit.MILLISECONDS.toNanos(400L));
            DelayPayload uTimed = new DelayPayload(marker, "uTimed", tNow + TimeUnit.MILLISECONDS.toNanos(400L));
            DelayPayload uDrain = new DelayPayload(marker, "uDrain", tNow + TimeUnit.MILLISECONDS.toNanos(400L));
            DelayPayload uInt = new DelayPayload(marker, "uInt", tNow + TimeUnit.MILLISECONDS.toNanos(400L));
            DelayPayload uPeekDelay = new DelayPayload(marker, "uPeekDelay", tNow + TimeUnit.MILLISECONDS.toNanos(400L));

            RewindThread pubU = spawn("ae02-pubU", () -> {
                for (DelayPayload p : Arrays.asList(uPoll, uTimed, uDrain, uInt, uPeekDelay)) {
                    p.writeAll("AE02.java", 20);
                }
                dq.offer(uPoll);
                subStage.setOpaque(1);
            });
            while (subStage.getOpaque() != 1) {
                RewindHooks.threadYield("AE02.java", 21);
            }

            RewindThread c1 = spawn("ae02-c1", () -> {
                assertTrue(invokePeekDelayNanos(dq) > 0L);
                RewindHooks.onFieldAccess(marker, "WaveAE$DQ", uPeekDelay.leakField, false, false, "AE02.java", 22);
                assertNull(dq.poll());
                RewindHooks.onFieldAccess(marker, "WaveAE$DQ", uPoll.leakField, false, false, "AE02.java", 23);
                assertNull(dq.poll(15L, TimeUnit.MILLISECONDS));
                RewindHooks.onFieldAccess(marker, "WaveAE$DQ", uTimed.leakField, false, false, "AE02.java", 24);
                assertEquals(0, dq.drainTo(new ArrayList<>(), 2));
                RewindHooks.onFieldAccess(marker, "WaveAE$DQ", uDrain.leakField, false, false, "AE02.java", 25);
            });
            RewindHooks.threadJoin(c1, "AE02.java", 26);

            // (3) Interrupted take() checks getDelay() on unexpired head, then aborts via InterruptedException -> NO HB!
            RewindCountDownLatch inTake = new RewindCountDownLatch(1);
            RewindThread cInt = spawn("ae02-cInt", () -> {
                inTake.countDown();
                try {
                    dq.take();
                    fail("Expected InterruptedException");
                } catch (InterruptedException expected) {
                    RewindHooks.onFieldAccess(marker, "WaveAE$DQ", uInt.leakField, false, false, "AE02.java", 27);
                }
            });
            assertTrue(inTake.await(5L, TimeUnit.SECONDS));
            RewindHooks.threadSleep(20L, "AE02.java", 28);
            RewindHooks.threadInterrupt(cInt);
            RewindHooks.threadJoin(cInt, "AE02.java", 29);

            // (4) take() inspects swappedHead from pubSwap, swappedHead is removed,
            //     dueItem from pub2 arrives -> take() returns dueItem: NO HB from swappedHead, YES HB from dueItem!
            dq.clear();
            DelayPayload freshSwappedHead = new DelayPayload(
                    marker, "swapHead", RewindHooks.nanoTime() + TimeUnit.MILLISECONDS.toNanos(500L));
            AtomicInteger swapStage = new AtomicInteger(0);
            RewindThread pubSwap = spawn("ae02-pubSwap", () -> {
                freshSwappedHead.writeAll("AE02.java", 29);
                dq.offer(freshSwappedHead);
                swapStage.setOpaque(1);
            });
            while (swapStage.getOpaque() != 1) {
                RewindHooks.threadYield("AE02.java", 30);
            }
            RewindCountDownLatch takeBlocked = new RewindCountDownLatch(1);
            RewindThread cSwap = spawn("ae02-cSwap", () -> {
                takeBlocked.countDown();
                DelayPayload got = dq.take();
                assertSame(actualDue, got);
                RewindHooks.onFieldAccess(marker, "WaveAE$DQ", actualDue.deliveredField, false, false, "AE02.java", 31);
                RewindHooks.onFieldAccess(marker, "WaveAE$DQ", freshSwappedHead.leakField, false, false, "AE02.java", 32);
            });
            assertTrue(takeBlocked.await(5L, TimeUnit.SECONDS));
            RewindHooks.threadSleep(20L, "AE02.java", 33);
            RewindThread pub2 = spawn("ae02-pub2", () -> {
                while (swapStage.getOpaque() != 2) {
                    RewindHooks.threadYield("AE02.java", 34);
                }
                actualDue.writeAll("AE02.java", 35);
                dq.offer(actualDue);
            });
            assertTrue(dq.remove(freshSwappedHead));
            swapStage.setOpaque(2);
            RewindHooks.threadJoin(cSwap, "AE02.java", 35);
            RewindHooks.threadJoin(pub2, "AE02.java", 36);
            RewindHooks.threadJoin(pubSwap, "AE02.java", 37);

            // (5) Positive cases: poll(), poll(timeout), take(), drainTo(), peek() exposing due items merge HB!
            dq.clear();
            DelayPayload duePoll = new DelayPayload(marker, "duePoll", RewindHooks.nanoTime());
            DelayPayload dueTimed = new DelayPayload(marker, "dueTimed", RewindHooks.nanoTime());
            DelayPayload dueDrain = new DelayPayload(marker, "dueDrain", RewindHooks.nanoTime());
            DelayPayload duePeek = new DelayPayload(marker, "duePeek", RewindHooks.nanoTime() + TimeUnit.SECONDS.toNanos(10L));
            AtomicInteger posStage = new AtomicInteger(0);
            RewindThread pubPos = spawn("ae02-pubPos", () -> {
                for (DelayPayload p : Arrays.asList(duePoll, dueTimed, dueDrain, duePeek)) {
                    p.writeAll("AE02.java", 36);
                }
                dq.offer(duePoll);
                dq.offer(dueTimed);
                dq.offer(dueDrain);
                dq.offer(duePeek);
                posStage.setOpaque(1);
            });
            while (posStage.getOpaque() != 1) {
                RewindHooks.threadYield("AE02.java", 37);
            }
            RewindThread cPos = spawn("ae02-cPos", () -> {
                assertSame(duePoll, dq.poll());
                RewindHooks.onFieldAccess(marker, "WaveAE$DQ", duePoll.deliveredField, false, false, "AE02.java", 38);
                assertSame(dueTimed, dq.poll(100L, TimeUnit.MILLISECONDS));
                RewindHooks.onFieldAccess(marker, "WaveAE$DQ", dueTimed.deliveredField, false, false, "AE02.java", 39);
                List<DelayPayload> drained = new ArrayList<>();
                assertEquals(1, dq.drainTo(drained, 1));
                assertSame(dueDrain, drained.get(0));
                RewindHooks.onFieldAccess(marker, "WaveAE$DQ", dueDrain.deliveredField, false, false, "AE02.java", 40);
                assertSame(duePeek, dq.peek());
                RewindHooks.onFieldAccess(marker, "WaveAE$DQ", duePeek.deliveredField, false, false, "AE02.java", 41);
            });
            RewindHooks.threadJoin(cPos, "AE02.java", 42);
            RewindHooks.threadJoin(pubPos, "AE02.java", 43);
            RewindHooks.threadJoin(pubU, "AE02.java", 44);
            RewindHooks.threadJoin(pub1, "AE02.java", 45);
        });
        assertEquals("pass", res.status, describe(res));
        List<CanonicalEvent> events = readEvents(cfg.runDir);
        assertFalse(hasDataRaceOn(events, "WaveAE$DQ#uPoll_delay"));
        assertFalse(hasDataRaceOn(events, "WaveAE$DQ#uTimed_delay"));
        assertFalse(hasDataRaceOn(events, "WaveAE$DQ#uDrain_delay"));
        assertFalse(hasDataRaceOn(events, "WaveAE$DQ#uInt_delay"));
        assertFalse(hasDataRaceOn(events, "WaveAE$DQ#uPeekDelay_delay"));
        assertFalse(hasDataRaceOn(events, "WaveAE$DQ#actualDue_delivered"));
        assertFalse(hasDataRaceOn(events, "WaveAE$DQ#duePoll_delivered"));
        assertFalse(hasDataRaceOn(events, "WaveAE$DQ#dueTimed_delivered"));
        assertFalse(hasDataRaceOn(events, "WaveAE$DQ#dueDrain_delivered"));
        assertFalse(hasDataRaceOn(events, "WaveAE$DQ#duePeek_delivered"));
        assertTrue(hasDataRaceOn(events, "WaveAE$DQ#uPeekDelay_leak"), "peekDelayNanos() leaked HB");
        assertTrue(hasDataRaceOn(events, "WaveAE$DQ#uPoll_leak"), "poll()==null leaked HB");
        assertTrue(hasDataRaceOn(events, "WaveAE$DQ#uTimed_leak"), "timed poll()==null leaked HB");
        assertTrue(hasDataRaceOn(events, "WaveAE$DQ#uDrain_leak"), "drainTo()==0 leaked HB");
        assertTrue(hasDataRaceOn(events, "WaveAE$DQ#uInt_leak"), "interrupted take() leaked HB");
        assertTrue(hasDataRaceOn(events, "WaveAE$DQ#swapHead_leak"), "removed head leaked HB into take()");
    }

    // -------------------------------------------------------------------------
    // 3. AE-JVM-03: Retained ScheduledThreadPoolExecutor queue iterator never
    //    imports QueueEntry.submitHb across sessions
    // -------------------------------------------------------------------------

    @Test
    void scheduledQueueRetainedIteratorNeverImportsSubmitHbAcrossSessions(@TempDir Path dir) throws Throwable {
        Object marker = new Object();
        AtomicReference<Iterator<Runnable>> retainedIterRef = new AtomicReference<>();
        AtomicReference<Runnable> scheduledTaskRef = new AtomicReference<>();

        // Session 1: submit on T1 and capture queue.iterator() BEFORE next()
        RewindScheduler.SessionConfig cfg1 = baseConfig(dir.resolve("ae03-s1"), 301L);
        cfg1.detectRaces = true;
        RewindScheduler.SessionResult res1 = runSession(cfg1, sched -> {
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

                Runnable task = () -> {};
                scheduledTaskRef.set(task);
                AtomicInteger s1Stage = new AtomicInteger(0);
                RewindThread sub1 = spawn("ae03-sub1", () -> {
                    RewindHooks.onFieldAccess(marker, "WaveAE$S1", "s1Field", true, false, "AE03.java", 1);
                    stpe.schedule(task, 10L, TimeUnit.SECONDS);
                    s1Stage.setOpaque(1);
                });
                while (s1Stage.getOpaque() != 1) {
                    RewindHooks.threadYield("AE03.java", 2);
                }
                retainedIterRef.set(stpe.getQueue().iterator());
                assertTrue(retainedIterRef.get().hasNext());
                RewindHooks.threadJoin(sub1, "AE03.java", 3);
            } finally {
                workerRelease.countDown();
                stpe.shutdownNow();
                assertTrue(stpe.awaitTermination(5L, TimeUnit.SECONDS));
            }
        });
        assertEquals("pass", res1.status, describe(res1));

        // Session 2: write on T1 (tid=1, matching Session 1's sub1 tid=1), then call retainedIt.next() on main (tid=0).
        // With ScopedHb, Session 1's submitHb must be ignored so the un-synchronized read of s2Field STILL races!
        RewindScheduler.SessionConfig cfg2 = baseConfig(dir.resolve("ae03-s2"), 302L);
        cfg2.detectRaces = true;
        RewindScheduler.SessionResult res2 = runSession(cfg2, sched -> {
            AtomicInteger s2Stage = new AtomicInteger(0);
            RewindThread writer2 = spawn("ae03-writer2", () -> {
                RewindHooks.onFieldAccess(marker, "WaveAE$S2", "s2Field", true, false, "AE03.java", 10);
                s2Stage.setOpaque(1);
            });
            while (s2Stage.getOpaque() != 1) {
                RewindHooks.threadYield("AE03.java", 11);
            }
            Iterator<Runnable> it = retainedIterRef.get();
            assertNotNull(it);
            assertNotNull(it.next());
            RewindHooks.onFieldAccess(marker, "WaveAE$S2", "s2Field", false, false, "AE03.java", 12);
            RewindHooks.threadJoin(writer2, "AE03.java", 13);
        });
        assertEquals("pass", res2.status, describe(res2));
        List<CanonicalEvent> events2 = readEvents(cfg2.runDir);
        assertTrue(hasDataRaceOn(events2, "WaveAE$S2#s2Field"),
                "Retained queue iterator from Session 1 must not import HB clock into Session 2");
    }

    // -------------------------------------------------------------------------
    // 4. AE-JVM-04: RewindThreadPoolExecutor retains strong delayHeadChangeListener
    // -------------------------------------------------------------------------

    @Test
    void threadPoolRetainsStrongDelayHeadChangeListenerAcrossGc(@TempDir Path dir) throws Throwable {
        Field listenerField = RewindThreadPoolExecutor.class.getDeclaredField("delayHeadChangeListener");
        assertTrue(Modifier.isFinal(listenerField.getModifiers()), "delayHeadChangeListener must be final");
        listenerField.setAccessible(true);

        RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("ae04"), 401L), sched -> {
            RewindDelayQueue<DelayedRunnable> dq = new RewindDelayQueue<>();
            @SuppressWarnings({"unchecked", "rawtypes"})
            BlockingQueue<Runnable> rawDq = (BlockingQueue) dq;
            RewindThreadPoolExecutor tpe = new RewindThreadPoolExecutor(1, 1, 0L, TimeUnit.MILLISECONDS, rawDq);
            try {
                assertNotNull(listenerField.get(tpe));
                long baseNs = RewindHooks.nanoTime();
                RewindCountDownLatch shortRan = new RewindCountDownLatch(1);

                // First task has 30s delay so the single worker parks on taskAvailable.awaitNanos(30s)
                tpe.execute(new DelayedRunnable(baseNs + TimeUnit.SECONDS.toNanos(30L), () -> {}));
                RewindHooks.threadSleep(5L, "AE04.java", 1);

                // Force GC until a standalone WeakReference sentinel is collected
                WeakReference<Object> sentinel = new WeakReference<>(new Object());
                for (int i = 0; i < 20 && sentinel.get() != null; i++) {
                    byte[] pressure = new byte[1024 * 1024];
                    assertNotNull(pressure);
                    System.gc();
                    System.runFinalization();
                }
                assertNull(sentinel.get(), "GC should have cleared unretained WeakReferences");

                // Offer a 15ms task directly on dq (bypassing tpe.execute): must still notify tpe's listener!
                long beforeOfferVTime = sched.getVirtualTimeNs();
                dq.offer(new DelayedRunnable(RewindHooks.nanoTime() + TimeUnit.MILLISECONDS.toNanos(15L),
                        shortRan::countDown));
                assertTrue(shortRan.await(5L, TimeUnit.SECONDS));
                long elapsedVTime = sched.getVirtualTimeNs() - beforeOfferVTime;
                assertTrue(elapsedVTime < TimeUnit.SECONDS.toNanos(1L),
                        "Listener lost across GC! Elapsed virtual ns=" + elapsedVTime);
            } finally {
                tpe.shutdownNow();
                assertTrue(tpe.awaitTermination(5L, TimeUnit.SECONDS));
            }
        });
        assertEquals("pass", res.status, describe(res));
    }

    // -------------------------------------------------------------------------
    // 5. AE-JVM-05: H_INVOKEVIRTUAL method-reference resolution on Thread subclasses
    // -------------------------------------------------------------------------

    @Test
    void virtualMethodRefsOnThreadSubclassesResolveHierarchyAndPreserveOverrides(@TempDir Path dir)
            throws Throwable {
        Path classesDir = dir.resolve("ae05-classes");
        Map<String, String> sources = new LinkedHashMap<>();
        sources.put("sample/PlainSubThread.java",
                "package sample;\n"
                        + "import dev.rewind.rt.RewindCountDownLatch;\n"
                        + "import java.util.concurrent.TimeUnit;\n"
                        + "public class PlainSubThread extends Thread {\n"
                        + "    private final RewindCountDownLatch latch;\n"
                        + "    public PlainSubThread(RewindCountDownLatch latch) { this.latch = latch; }\n"
                        + "    @Override public void run() {\n"
                        + "        try { latch.await(5L, TimeUnit.SECONDS); } catch (InterruptedException ignored) {}\n"
                        + "    }\n"
                        + "}\n");
        sources.put("sample/OverridingSubThread.java",
                "package sample;\n"
                        + "public class OverridingSubThread extends Thread {\n"
                        + "    @Override public Thread.State getState() { return Thread.State.BLOCKED; }\n"
                        + "    @Override public long getId() { return -99L; }\n"
                        + "}\n");
        sources.put("sample/MethodRefCaller.java",
                "package sample;\n"
                        + "import java.util.function.*;\n"
                        + "public class MethodRefCaller {\n"
                        + "    public static boolean testAliveUnbound(PlainSubThread t) {\n"
                        + "        Predicate<PlainSubThread> p = PlainSubThread::isAlive;\n"
                        + "        return p.test(t);\n"
                        + "    }\n"
                        + "    public static boolean testAliveBound(PlainSubThread t) {\n"
                        + "        BooleanSupplier s = t::isAlive;\n"
                        + "        return s.getAsBoolean();\n"
                        + "    }\n"
                        + "    public static Thread.State testStateUnbound(PlainSubThread t) {\n"
                        + "        Function<PlainSubThread, Thread.State> f = PlainSubThread::getState;\n"
                        + "        return f.apply(t);\n"
                        + "    }\n"
                        + "    public static long testIdUnbound(PlainSubThread t) {\n"
                        + "        ToLongFunction<PlainSubThread> f = PlainSubThread::getId;\n"
                        + "        return f.applyAsLong(t);\n"
                        + "    }\n"
                        + "    public static Thread.State testOverrideState(OverridingSubThread t) {\n"
                        + "        Function<OverridingSubThread, Thread.State> f = OverridingSubThread::getState;\n"
                        + "        return f.apply(t);\n"
                        + "    }\n"
                        + "    public static long testOverrideId(OverridingSubThread t) {\n"
                        + "        ToLongFunction<OverridingSubThread> f = OverridingSubThread::getId;\n"
                        + "        return f.applyAsLong(t);\n"
                        + "    }\n"
                        + "}\n");
        compileSources(classesDir, sources);

        String[] names = {"sample/PlainSubThread", "sample/OverridingSubThread", "sample/MethodRefCaller"};
        ClassLoader loader = loadTransformedClasses(classesDir, names, "coarse", false, false);

        // Verify H_INVOKEVIRTUAL handles on PlainSubThread were rewritten to RewindHooks
        byte[] callerRaw = Files.readAllBytes(classesDir.resolve("sample/MethodRefCaller.class"));
        byte[] callerTrans = transformWithLoader(loader, "sample/MethodRefCaller", callerRaw, "coarse", false, false);
        List<String> hooks = hookReferences(callerTrans);
        assertTrue(hooks.contains("threadIsAlive"), hooks.toString());
        assertTrue(hooks.contains("threadGetState"), hooks.toString());
        assertTrue(hooks.contains("threadGetId"), hooks.toString());

        // Also check ASM-synthesized H_INVOKEVIRTUAL handles for PlainSubThread::threadId and PlainSubThread::isVirtual
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        String synInternal = "sample/SynMethodRefs";
        cw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, synInternal, null, "java/lang/Object", null);
        for (String[] spec : new String[][] {
                {"refThreadId", "Ljava/util/function/ToLongFunction;", "applyAsLong", "(Ljava/lang/Object;)J",
                        "threadId", "()J", "(Lsample/PlainSubThread;)J"},
                {"refIsVirtual", "Ljava/util/function/Predicate;", "test", "(Ljava/lang/Object;)Z",
                        "isVirtual", "()Z", "(Lsample/PlainSubThread;)Z"}
        }) {
            MethodVisitor mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, spec[0], "()" + spec[1], null, null);
            mv.visitCode();
            mv.visitInvokeDynamicInsn(spec[2], "()" + spec[1], LMF_HANDLE,
                    Type.getMethodType(spec[3]),
                    new Handle(Opcodes.H_INVOKEVIRTUAL, "sample/PlainSubThread", spec[4], spec[5], false),
                    Type.getMethodType(spec[6]));
            mv.visitInsn(Opcodes.ARETURN);
            mv.visitMaxs(0, 0);
            mv.visitEnd();
        }
        cw.visitEnd();
        byte[] synTrans = transformWithLoader(loader, synInternal, cw.toByteArray(), "coarse", false, false);
        List<String> synHooks = hookReferences(synTrans);
        assertEquals(RewindHooks.hasThreadThreadId(), synHooks.contains("threadThreadId"), synHooks.toString());
        assertEquals(RewindHooks.hasThreadIsVirtual(), synHooks.contains("threadIsVirtual"), synHooks.toString());

        Class<?> plainCls = Class.forName("sample.PlainSubThread", true, loader);
        Class<?> overCls = Class.forName("sample.OverridingSubThread", true, loader);
        Class<?> callerCls = Class.forName("sample.MethodRefCaller", true, loader);

        Method testAliveUnbound = callerCls.getMethod("testAliveUnbound", plainCls);
        Method testAliveBound = callerCls.getMethod("testAliveBound", plainCls);
        Method testStateUnbound = callerCls.getMethod("testStateUnbound", plainCls);
        Method testIdUnbound = callerCls.getMethod("testIdUnbound", plainCls);
        Method testOverrideState = callerCls.getMethod("testOverrideState", overCls);
        Method testOverrideId = callerCls.getMethod("testOverrideId", overCls);

        RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("ae05-run"), 501L), sched -> {
            RewindCountDownLatch latch = new RewindCountDownLatch(1);
            Thread plain = (Thread) plainCls.getConstructor(RewindCountDownLatch.class).newInstance(latch);
            Thread over = (Thread) overCls.getConstructor().newInstance();

            assertFalse((Boolean) testAliveUnbound.invoke(null, plain));
            assertEquals(Thread.State.NEW, testStateUnbound.invoke(null, plain));

            plain.start();
            RewindHooks.threadSleep(20L, "AE05.java", 1);
            assertTrue((Boolean) testAliveUnbound.invoke(null, plain));
            assertTrue((Boolean) testAliveBound.invoke(null, plain));
            assertEquals(Thread.State.TIMED_WAITING, testStateUnbound.invoke(null, plain));
            long id = (Long) testIdUnbound.invoke(null, plain);
            assertTrue(id >= 1001L, "Expected deterministic Rewind id >= 1001, got " + id);

            // Overriding subclass method references must preserve their overrides!
            assertEquals(Thread.State.BLOCKED, testOverrideState.invoke(null, over));
            assertEquals(-99L, (Long) testOverrideId.invoke(null, over));

            latch.countDown();
            RewindHooks.threadJoin(plain, "AE05.java", 2);
            assertFalse((Boolean) testAliveUnbound.invoke(null, plain));
            assertEquals(Thread.State.TERMINATED, testStateUnbound.invoke(null, plain));
        });
        assertEquals("pass", res.status, describe(res));
    }

    // -------------------------------------------------------------------------
    // 6. AE-JVM-06: Java 8 Thread subclasses declaring threadId() / isVirtual()
    //    resolve declaring class and check JVM support before rewriting
    // -------------------------------------------------------------------------

    @Test
    void java8ThreadSubclassesDeclaringThreadIdOrIsVirtualExecuteOwnMethods(@TempDir Path dir) throws Throwable {
        boolean hasThreadId = Runtime.version().feature() >= 19;
        boolean hasIsVirtual = Runtime.version().feature() >= 21;
        assertEquals(hasThreadId, RewindHooks.hasThreadThreadId());
        assertEquals(hasIsVirtual, RewindHooks.hasThreadIsVirtual());

        Path classesDir = dir.resolve("ae06-classes");
        Map<String, String> sources = new LinkedHashMap<>();
        sources.put("sample/PlainInheritThread.java",
                "package sample;\n"
                        + "public class PlainInheritThread extends Thread {}\n");
        if (!hasThreadId && !hasIsVirtual) {
            sources.put("sample/Java8CustomThread.java",
                    "package sample;\n"
                            + "public class Java8CustomThread extends Thread {\n"
                            + "    public long threadId() { return 7777L; }\n"
                            + "    public boolean isVirtual() { return true; }\n"
                            + "}\n");
            sources.put("sample/GrandChildCustomThread.java",
                    "package sample;\n"
                            + "public class GrandChildCustomThread extends Java8CustomThread {}\n");
            sources.put("sample/Java8Caller.java",
                    "package sample;\n"
                            + "import java.util.function.*;\n"
                            + "public class Java8Caller {\n"
                            + "    public static long callDirectId(Java8CustomThread t) { return t.threadId(); }\n"
                            + "    public static boolean callDirectVirtual(Java8CustomThread t) { return t.isVirtual(); }\n"
                            + "    public static long callGrandId(GrandChildCustomThread t) { return t.threadId(); }\n"
                            + "    public static boolean callGrandVirtual(GrandChildCustomThread t) { return t.isVirtual(); }\n"
                            + "    public static long callRefId(Java8CustomThread t) {\n"
                            + "        ToLongFunction<Java8CustomThread> f = Java8CustomThread::threadId;\n"
                            + "        return f.applyAsLong(t);\n"
                            + "    }\n"
                            + "    public static boolean callRefVirtual(Java8CustomThread t) {\n"
                            + "        Predicate<Java8CustomThread> p = Java8CustomThread::isVirtual;\n"
                            + "        return p.test(t);\n"
                            + "    }\n"
                            + "    public static long callGrandRefId(GrandChildCustomThread t) {\n"
                            + "        ToLongFunction<GrandChildCustomThread> f = GrandChildCustomThread::threadId;\n"
                            + "        return f.applyAsLong(t);\n"
                            + "    }\n"
                            + "    public static boolean callGrandRefVirtual(GrandChildCustomThread t) {\n"
                            + "        Predicate<GrandChildCustomThread> p = GrandChildCustomThread::isVirtual;\n"
                            + "        return p.test(t);\n"
                            + "    }\n"
                            + "}\n");
            compileSources(classesDir, sources);
            String[] names = {
                    "sample/PlainInheritThread",
                    "sample/Java8CustomThread",
                    "sample/GrandChildCustomThread",
                    "sample/Java8Caller"
            };
            ClassLoader loader = loadTransformedClasses(classesDir, names, "coarse", false, false);

            // FieldMetaCache resolution checks
            FieldMetaCache fmc = new FieldMetaCache();
            assertFalse(fmc.resolvesToThreadVirtualMethod(loader, "sample/Java8CustomThread", "threadId", "()J"));
            assertFalse(fmc.resolvesToThreadVirtualMethod(loader, "sample/Java8CustomThread", "isVirtual", "()Z"));
            assertFalse(fmc.resolvesToThreadVirtualMethod(loader, "sample/GrandChildCustomThread", "threadId", "()J"));
            assertFalse(fmc.resolvesToThreadVirtualMethod(loader, "sample/GrandChildCustomThread", "isVirtual", "()Z"));
            assertTrue(fmc.resolvesToThreadVirtualMethod(loader, "sample/PlainInheritThread", "threadId", "()J"));
            assertTrue(fmc.resolvesToThreadVirtualMethod(loader, "sample/PlainInheritThread", "isVirtual", "()Z"));

            byte[] callerRaw = Files.readAllBytes(classesDir.resolve("sample/Java8Caller.class"));
            byte[] callerTrans = transformWithLoader(loader, "sample/Java8Caller", callerRaw, "coarse", false, false);
            List<String> hooks = hookReferences(callerTrans);
            assertFalse(hooks.contains("threadThreadId"), "Must NOT rewrite subclass threadId(): " + hooks);
            assertFalse(hooks.contains("threadIsVirtual"), "Must NOT rewrite subclass isVirtual(): " + hooks);

            Class<?> customCls = Class.forName("sample.Java8CustomThread", true, loader);
            Class<?> grandCls = Class.forName("sample.GrandChildCustomThread", true, loader);
            Class<?> callerCls = Class.forName("sample.Java8Caller", true, loader);
            Object custom = customCls.getConstructor().newInstance();
            Object grand = grandCls.getConstructor().newInstance();

            // Inactive session
            assertEquals(7777L, (Long) callerCls.getMethod("callDirectId", customCls).invoke(null, custom));
            assertTrue((Boolean) callerCls.getMethod("callDirectVirtual", customCls).invoke(null, custom));
            assertEquals(7777L, (Long) callerCls.getMethod("callGrandId", grandCls).invoke(null, grand));
            assertTrue((Boolean) callerCls.getMethod("callGrandVirtual", grandCls).invoke(null, grand));
            assertEquals(7777L, (Long) callerCls.getMethod("callRefId", customCls).invoke(null, custom));
            assertTrue((Boolean) callerCls.getMethod("callRefVirtual", customCls).invoke(null, custom));
            assertEquals(7777L, (Long) callerCls.getMethod("callGrandRefId", grandCls).invoke(null, grand));
            assertTrue((Boolean) callerCls.getMethod("callGrandRefVirtual", grandCls).invoke(null, grand));

            // Active session: Java 8 custom methods must still run cleanly!
            RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("ae06-run"), 601L), sched -> {
                assertEquals(7777L, (Long) callerCls.getMethod("callDirectId", customCls).invoke(null, custom));
                assertTrue((Boolean) callerCls.getMethod("callDirectVirtual", customCls).invoke(null, custom));
                assertEquals(7777L, (Long) callerCls.getMethod("callGrandId", grandCls).invoke(null, grand));
                assertTrue((Boolean) callerCls.getMethod("callGrandVirtual", grandCls).invoke(null, grand));
                assertEquals(7777L, (Long) callerCls.getMethod("callRefId", customCls).invoke(null, custom));
                assertTrue((Boolean) callerCls.getMethod("callRefVirtual", customCls).invoke(null, custom));
                assertEquals(7777L, (Long) callerCls.getMethod("callGrandRefId", grandCls).invoke(null, grand));
                assertTrue((Boolean) callerCls.getMethod("callGrandRefVirtual", grandCls).invoke(null, grand));
            });
            assertEquals("pass", res.status, describe(res));
        } else {
            // Even on JDK 19+/21+ (e.g. JDK 25), verify:
            // (a) Nestmate private threadId() / isVirtual() (valid Java on JDK 11-25, emits INVOKEVIRTUAL/H_INVOKEVIRTUAL)
            //     resolves to NestCustomThread instead of Thread and executes cleanly without rewriting!
            sources.put("sample/NestCustomThread.java",
                    "package sample;\n"
                            + "import java.util.function.*;\n"
                            + "public class NestCustomThread extends Thread {\n"
                            + "    private long threadId() { return 7777L; }\n"
                            + "    private boolean isVirtual() { return true; }\n"
                            + "    public static class NestCaller {\n"
                            + "        public static long callId(NestCustomThread t) { return t.threadId(); }\n"
                            + "        public static boolean callVirtual(NestCustomThread t) { return t.isVirtual(); }\n"
                            + "        public static long refId(NestCustomThread t) {\n"
                            + "            ToLongFunction<NestCustomThread> f = NestCustomThread::threadId;\n"
                            + "            return f.applyAsLong(t);\n"
                            + "        }\n"
                            + "        public static boolean refVirtual(NestCustomThread t) {\n"
                            + "            Predicate<NestCustomThread> p = NestCustomThread::isVirtual;\n"
                            + "            return p.test(t);\n"
                            + "        }\n"
                            + "    }\n"
                            + "}\n");
            compileSources(classesDir, sources);
            String[] names = {
                    "sample/PlainInheritThread",
                    "sample/NestCustomThread",
                    "sample/NestCustomThread$NestCaller"
            };
            ClassLoader loader = loadTransformedClasses(classesDir, names, "coarse", false, false);
            FieldMetaCache fmc = new FieldMetaCache();
            assertTrue(fmc.resolvesToThreadVirtualMethod(loader, "sample/PlainInheritThread", "threadId", "()J"));
            assertTrue(fmc.resolvesToThreadVirtualMethod(loader, "sample/PlainInheritThread", "isVirtual", "()Z"));
            assertFalse(fmc.resolvesToThreadVirtualMethod(loader, "sample/NestCustomThread", "threadId", "()J"));
            assertFalse(fmc.resolvesToThreadVirtualMethod(loader, "sample/NestCustomThread", "isVirtual", "()Z"));

            byte[] callerRaw = Files.readAllBytes(classesDir.resolve("sample/NestCustomThread$NestCaller.class"));
            byte[] callerTrans = transformWithLoader(
                    loader, "sample/NestCustomThread$NestCaller", callerRaw, "coarse", false, false);
            List<String> callerHooks = hookReferences(callerTrans);
            assertFalse(callerHooks.contains("threadThreadId"), "Must NOT rewrite NestCustomThread.threadId(): " + callerHooks);
            assertFalse(callerHooks.contains("threadIsVirtual"), "Must NOT rewrite NestCustomThread.isVirtual(): " + callerHooks);

            Class<?> customCls = Class.forName("sample.NestCustomThread", true, loader);
            Class<?> callerCls = Class.forName("sample.NestCustomThread$NestCaller", true, loader);
            Object custom = customCls.getConstructor().newInstance();
            assertEquals(7777L, (Long) callerCls.getMethod("callId", customCls).invoke(null, custom));
            assertTrue((Boolean) callerCls.getMethod("callVirtual", customCls).invoke(null, custom));
            assertEquals(7777L, (Long) callerCls.getMethod("refId", customCls).invoke(null, custom));
            assertTrue((Boolean) callerCls.getMethod("refVirtual", customCls).invoke(null, custom));

            RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("ae06-nest-run"), 602L), sched -> {
                assertEquals(7777L, (Long) callerCls.getMethod("callId", customCls).invoke(null, custom));
                assertTrue((Boolean) callerCls.getMethod("callVirtual", customCls).invoke(null, custom));
                assertEquals(7777L, (Long) callerCls.getMethod("refId", customCls).invoke(null, custom));
                assertTrue((Boolean) callerCls.getMethod("refVirtual", customCls).invoke(null, custom));
            });
            assertEquals("pass", res.status, describe(res));

            // (b) Synthetic Java 8 (V1_8) subclass declaring public threadId() / isVirtual() + GrandChild
            ClassWriter j8SubCw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
            j8SubCw.visit(Opcodes.V1_8, Opcodes.ACC_PUBLIC, "sample/Java8V8Thread", null, "java/lang/Thread", null);
            MethodVisitor j8Tid = j8SubCw.visitMethod(Opcodes.ACC_PUBLIC, "threadId", "()J", null, null);
            j8Tid.visitCode();
            j8Tid.visitLdcInsn(7777L);
            j8Tid.visitInsn(Opcodes.LRETURN);
            j8Tid.visitMaxs(0, 0);
            j8Tid.visitEnd();
            MethodVisitor j8Virt = j8SubCw.visitMethod(Opcodes.ACC_PUBLIC, "isVirtual", "()Z", null, null);
            j8Virt.visitCode();
            j8Virt.visitInsn(Opcodes.ICONST_1);
            j8Virt.visitInsn(Opcodes.IRETURN);
            j8Virt.visitMaxs(0, 0);
            j8Virt.visitEnd();
            j8SubCw.visitEnd();

            ClassWriter j8GrandCw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
            j8GrandCw.visit(Opcodes.V1_8, Opcodes.ACC_PUBLIC, "sample/Java8V8GrandThread", null, "sample/Java8V8Thread", null);
            j8GrandCw.visitEnd();

            ClassWriter j8CallerCw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
            j8CallerCw.visit(Opcodes.V1_8, Opcodes.ACC_PUBLIC, "sample/Java8V8Caller", null, "java/lang/Object", null);
            MethodVisitor j8CallId = j8CallerCw.visitMethod(
                    Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "callId", "(Lsample/Java8V8GrandThread;)J", null, null);
            j8CallId.visitCode();
            j8CallId.visitVarInsn(Opcodes.ALOAD, 0);
            j8CallId.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "sample/Java8V8GrandThread", "threadId", "()J", false);
            j8CallId.visitInsn(Opcodes.LRETURN);
            j8CallId.visitMaxs(0, 0);
            j8CallId.visitEnd();
            MethodVisitor j8RefVirt = j8CallerCw.visitMethod(
                    Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "refVirt", "()Ljava/util/function/Predicate;", null, null);
            j8RefVirt.visitCode();
            j8RefVirt.visitInvokeDynamicInsn("test", "()Ljava/util/function/Predicate;", LMF_HANDLE,
                    Type.getMethodType("(Ljava/lang/Object;)Z"),
                    new Handle(Opcodes.H_INVOKEVIRTUAL, "sample/Java8V8GrandThread", "isVirtual", "()Z", false),
                    Type.getMethodType("(Lsample/Java8V8GrandThread;)Z"));
            j8RefVirt.visitInsn(Opcodes.ARETURN);
            j8RefVirt.visitMaxs(0, 0);
            j8RefVirt.visitEnd();
            j8CallerCw.visitEnd();

            Map<String, byte[]> v8Raw = new HashMap<>();
            v8Raw.put("sample/Java8V8Thread.class", j8SubCw.toByteArray());
            v8Raw.put("sample/Java8V8GrandThread.class", j8GrandCw.toByteArray());
            v8Raw.put("sample/Java8V8Caller.class", j8CallerCw.toByteArray());
            MapResourceClassLoader v8Loader = new MapResourceClassLoader(
                    WaveAEJvmFixesTest.class.getClassLoader(), v8Raw, new HashMap<>());
            FieldMetaCache v8Fmc = new FieldMetaCache();
            assertFalse(v8Fmc.resolvesToThreadVirtualMethod(v8Loader, "sample/Java8V8GrandThread", "threadId", "()J"));
            assertFalse(v8Fmc.resolvesToThreadVirtualMethod(v8Loader, "sample/Java8V8GrandThread", "isVirtual", "()Z"));
            byte[] v8CallerTrans = transformWithLoader(
                    v8Loader, "sample/Java8V8Caller", v8Raw.get("sample/Java8V8Caller.class"), "coarse", false, false);
            List<String> v8Hooks = hookReferences(v8CallerTrans);
            assertFalse(v8Hooks.contains("threadThreadId"), v8Hooks.toString());
            assertFalse(v8Hooks.contains("threadIsVirtual"), v8Hooks.toString());
        }

        // Direct java/lang/Thread calls must STILL rewrite to threadThreadId / threadIsVirtual regardless of JVM version
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, "sample/DirectThreadCalls", null, "java/lang/Object", null);
        MethodVisitor mv = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "callThreadId",
                "(Ljava/lang/Thread;)J", null, null);
        mv.visitCode();
        mv.visitVarInsn(Opcodes.ALOAD, 0);
        mv.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/Thread", "threadId", "()J", false);
        mv.visitInsn(Opcodes.LRETURN);
        mv.visitMaxs(0, 0);
        mv.visitEnd();
        MethodVisitor mv2 = cw.visitMethod(Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC, "callIsVirtual",
                "(Ljava/lang/Thread;)Z", null, null);
        mv2.visitCode();
        mv2.visitVarInsn(Opcodes.ALOAD, 0);
        mv2.visitMethodInsn(Opcodes.INVOKEVIRTUAL, "java/lang/Thread", "isVirtual", "()Z", false);
        mv2.visitInsn(Opcodes.IRETURN);
        mv2.visitMaxs(0, 0);
        mv2.visitEnd();
        cw.visitEnd();
        byte[] directTrans = transformWithLoader(
                WaveAEJvmFixesTest.class.getClassLoader(), "sample/DirectThreadCalls", cw.toByteArray(),
                "coarse", false, false);
        List<String> directHooks = hookReferences(directTrans);
        assertTrue(directHooks.contains("threadThreadId"), directHooks.toString());
        assertTrue(directHooks.contains("threadIsVirtual"), directHooks.toString());
    }

    // -------------------------------------------------------------------------
    // 7. AE-JVM-07: Removals signal taskAvailable & RewindDelayQueue notifies
    //    head-change listeners on remove, iterator().remove(), and clear()
    // -------------------------------------------------------------------------

    @Test
    void removalsSignalTaskAvailableAndDelayQueueNotifiesListeners(@TempDir Path dir) throws Throwable {
        // Part A: RewindDelayQueue direct remove, iterator().remove(), and clear() notify listeners & wake TPE
        RewindScheduler.SessionResult resA = runSession(baseConfig(dir.resolve("ae07-a"), 701L), sched -> {
            RewindDelayQueue<DelayedRunnable> dq = new RewindDelayQueue<>();
            AtomicInteger listenerCalls = new AtomicInteger(0);
            Method addListener = RewindDelayQueue.class.getDeclaredMethod("addHeadChangeListener", Runnable.class);
            addListener.setAccessible(true);
            Runnable testListener = listenerCalls::incrementAndGet;
            addListener.invoke(dq, testListener);

            @SuppressWarnings({"unchecked", "rawtypes"})
            BlockingQueue<Runnable> rawDq = (BlockingQueue) dq;
            RewindThreadPoolExecutor tpe = new RewindThreadPoolExecutor(1, 1, 20L, TimeUnit.MILLISECONDS, rawDq);
            tpe.allowCoreThreadTimeOut(true);
            try {
                // (1) Direct dq.remove(head) changes head from far1 (30s) to far2 (40s) -> notifies listener
                //     and direct dq.remove(far2) empties queue -> wakes core-timeout worker promptly in 20ms!
                assertTrue(tpe.prestartCoreThread());
                long t0 = RewindHooks.nanoTime();
                DelayedRunnable far1 = new DelayedRunnable(t0 + TimeUnit.SECONDS.toNanos(30L), () -> {});
                DelayedRunnable far2 = new DelayedRunnable(t0 + TimeUnit.SECONDS.toNanos(40L), () -> {});
                tpe.execute(far1);
                RewindHooks.threadSleep(5L, "AE07.java", 1);
                dq.offer(far2);
                int beforeRemove1 = listenerCalls.get();
                assertTrue(dq.remove(far1));
                assertTrue(listenerCalls.get() > beforeRemove1, "dq.remove(head) must notify head-change listener");
                long vStart1 = sched.getVirtualTimeNs();
                assertTrue(dq.remove(far2));
                RewindHooks.threadSleep(60L, "AE07.java", 2);
                assertEquals(0, tpe.getPoolSize(),
                        "Worker should wake on dq.remove() and time out in 20ms instead of sleeping 40s");
                assertTrue(sched.getVirtualTimeNs() - vStart1 < TimeUnit.SECONDS.toNanos(1L));

                // (2) dq.iterator().remove() removing head notifies listener and wakes core-timeout worker promptly
                assertTrue(tpe.prestartCoreThread());
                long t1 = RewindHooks.nanoTime();
                DelayedRunnable far3 = new DelayedRunnable(t1 + TimeUnit.SECONDS.toNanos(30L), () -> {});
                DelayedRunnable far4 = new DelayedRunnable(t1 + TimeUnit.SECONDS.toNanos(40L), () -> {});
                tpe.execute(far3);
                RewindHooks.threadSleep(5L, "AE07.java", 3);
                dq.offer(far4);
                int beforeIterRemove = listenerCalls.get();
                Iterator<DelayedRunnable> it = dq.iterator();
                boolean removedFar3 = false;
                while (it.hasNext()) {
                    if (it.next() == far3) {
                        it.remove();
                        removedFar3 = true;
                        break;
                    }
                }
                assertTrue(removedFar3);
                assertTrue(listenerCalls.get() > beforeIterRemove,
                        "dq.iterator().remove() on head must notify head-change listener");
                long vStart2 = sched.getVirtualTimeNs();
                Iterator<DelayedRunnable> it2 = dq.iterator();
                assertTrue(it2.hasNext());
                assertSame(far4, it2.next());
                it2.remove();
                RewindHooks.threadSleep(60L, "AE07.java", 4);
                assertEquals(0, tpe.getPoolSize(),
                        "Worker should wake on dq.iterator().remove() and time out in 20ms");
                assertTrue(sched.getVirtualTimeNs() - vStart2 < TimeUnit.SECONDS.toNanos(1L));

                // (3) dq.clear() during shutdown wakes worker waiting on 30s head so pool terminates promptly
                assertTrue(tpe.prestartCoreThread());
                DelayedRunnable far5 = new DelayedRunnable(
                        RewindHooks.nanoTime() + TimeUnit.SECONDS.toNanos(30L), () -> {});
                tpe.execute(far5);
                RewindHooks.threadSleep(5L, "AE07.java", 5);
                tpe.shutdown();
                int beforeClear = listenerCalls.get();
                long vStart3 = sched.getVirtualTimeNs();
                dq.clear();
                assertTrue(listenerCalls.get() > beforeClear, "dq.clear() must notify head-change listener");
                assertTrue(tpe.awaitTermination(5L, TimeUnit.SECONDS));
                assertTrue(sched.getVirtualTimeNs() - vStart3 < TimeUnit.SECONDS.toNanos(1L));
            } finally {
                tpe.shutdownNow();
            }
        });
        assertEquals("pass", resA.status, describe(resA));

        // Part B: Plain DelayQueue on RewindThreadPoolExecutor:
        //         executor.remove(), purge(), getQueue().remove(), getQueue().clear(), getQueue().iterator().remove()
        RewindScheduler.SessionResult resB = runSession(baseConfig(dir.resolve("ae07-b"), 702L), sched -> {
            // (B1) Plain DelayQueue with core timeout: tpe.remove(head) and tpe.purge() signal taskAvailable
            @SuppressWarnings({"unchecked", "rawtypes"})
            BlockingQueue<Runnable> plainDq = (BlockingQueue) new DelayQueue<DelayedRunnable>();
            RewindThreadPoolExecutor tpeDq = new RewindThreadPoolExecutor(1, 1, 20L, TimeUnit.MILLISECONDS, plainDq);
            tpeDq.allowCoreThreadTimeOut(true);
            try {
                assertTrue(tpeDq.prestartCoreThread());
                long t0 = RewindHooks.nanoTime();
                DelayedRunnable far = new DelayedRunnable(t0 + TimeUnit.SECONDS.toNanos(30L), () -> {});
                tpeDq.execute(far);
                RewindHooks.threadSleep(5L, "AE07.java", 10);
                long vStart = sched.getVirtualTimeNs();
                assertTrue(tpeDq.remove(far));
                RewindHooks.threadSleep(60L, "AE07.java", 11);
                assertEquals(0, tpeDq.getPoolSize(), "tpe.remove() on DelayQueue must wake worker");
                assertTrue(sched.getVirtualTimeNs() - vStart < TimeUnit.SECONDS.toNanos(1L));

                // purge() cancelled FutureTask head on plain DelayQueue
                final class DelayedFutureTask extends FutureTask<Void> implements Delayed {
                    final long deadlineNs;
                    DelayedFutureTask(Runnable r, long deadlineNs) {
                        super(r, null);
                        this.deadlineNs = deadlineNs;
                    }
                    @Override public long getDelay(TimeUnit unit) {
                        return unit.convert(deadlineNs - RewindHooks.nanoTime(), TimeUnit.NANOSECONDS);
                    }
                    @Override public int compareTo(Delayed o) {
                        return Long.compare(getDelay(TimeUnit.NANOSECONDS), o.getDelay(TimeUnit.NANOSECONDS));
                    }
                }
                assertTrue(tpeDq.prestartCoreThread());
                long t1 = RewindHooks.nanoTime();
                DelayedFutureTask cancelledFar = new DelayedFutureTask(() -> {}, t1 + TimeUnit.SECONDS.toNanos(30L));
                tpeDq.execute(cancelledFar);
                RewindHooks.threadSleep(5L, "AE07.java", 12);
                cancelledFar.cancel(false);
                long vStartPurge = sched.getVirtualTimeNs();
                tpeDq.purge();
                RewindHooks.threadSleep(60L, "AE07.java", 13);
                assertEquals(0, tpeDq.getPoolSize(), "tpe.purge() on DelayQueue must wake worker");
                assertTrue(sched.getVirtualTimeNs() - vStartPurge < TimeUnit.SECONDS.toNanos(1L));
            } finally {
                tpeDq.shutdownNow();
                assertTrue(tpeDq.awaitTermination(5L, TimeUnit.SECONDS));
            }

            // (B2) Shutdown queues emptied by remove/purge/getQueue().clear() must wake parked worker immediately
            for (String mode : Arrays.asList("remove", "purge", "queueRemove", "queueClear", "queueIterRemove")) {
                @SuppressWarnings({"unchecked", "rawtypes"})
                BlockingQueue<Runnable> q = (BlockingQueue) new DelayQueue<DelayedRunnable>();
                RewindThreadPoolExecutor tpe = new RewindThreadPoolExecutor(1, 1, 0L, TimeUnit.MILLISECONDS, q);
                try {
                    assertTrue(tpe.prestartCoreThread());
                    long farDeadline = RewindHooks.nanoTime() + TimeUnit.SECONDS.toNanos(30L);
                    final class CancelableDelayed extends FutureTask<Void> implements Delayed {
                        CancelableDelayed() { super(() -> {}, null); }
                        @Override public long getDelay(TimeUnit unit) {
                            return unit.convert(farDeadline - RewindHooks.nanoTime(), TimeUnit.NANOSECONDS);
                        }
                        @Override public int compareTo(Delayed o) {
                            return Long.compare(getDelay(TimeUnit.NANOSECONDS), o.getDelay(TimeUnit.NANOSECONDS));
                        }
                    }
                    CancelableDelayed task = new CancelableDelayed();
                    tpe.execute(task);
                    RewindHooks.threadSleep(5L, "AE07.java", 20);
                    tpe.shutdown();
                    long vStart = sched.getVirtualTimeNs();
                    switch (mode) {
                        case "remove":
                            assertTrue(tpe.remove(task));
                            break;
                        case "purge":
                            task.cancel(false);
                            tpe.purge();
                            break;
                        case "queueRemove":
                            assertTrue(tpe.getQueue().remove(task));
                            break;
                        case "queueClear":
                            tpe.getQueue().clear();
                            break;
                        case "queueIterRemove":
                            Iterator<Runnable> it = tpe.getQueue().iterator();
                            assertTrue(it.hasNext());
                            it.next();
                            it.remove();
                            break;
                        default:
                            throw new AssertionError(mode);
                    }
                    assertTrue(tpe.awaitTermination(5L, TimeUnit.SECONDS), mode + " did not wake shutdown worker");
                    assertTrue(sched.getVirtualTimeNs() - vStart < TimeUnit.SECONDS.toNanos(1L),
                            mode + " waited for delay instead of waking shutdown worker");
                } finally {
                    tpe.shutdownNow();
                }
            }
        });
        assertEquals("pass", resB.status, describe(resB));
    }

    // -------------------------------------------------------------------------
    // 8. AE-JVM-08: TIDYING state keeps isTerminated()==false and
    //    awaitTermination() waiting until terminated() finishes (with finally)
    // -------------------------------------------------------------------------

    @Test
    void tidyingStateKeepsIsTerminatedFalseAndAwaitTerminationWaiting(@TempDir Path dir) throws Throwable {
        Object marker = new Object();

        // Part A: RewindThreadPoolExecutor normal terminated() + throwing terminated()
        RewindScheduler.SessionConfig cfgA = baseConfig(dir.resolve("ae08-tpe"), 801L);
        cfgA.detectRaces = true;
        RewindScheduler.SessionResult resA = runSession(cfgA, sched -> {
            RewindCountDownLatch entered = new RewindCountDownLatch(1);
            RewindCountDownLatch allowExit = new RewindCountDownLatch(1);
            AtomicBoolean termSawNotTerminated = new AtomicBoolean(false);
            AtomicBoolean termSawTerminating = new AtomicBoolean(false);

            RewindThreadPoolExecutor tpe = new RewindThreadPoolExecutor(
                    1, 1, 0L, TimeUnit.MILLISECONDS, new RewindLinkedBlockingQueue<>()) {
                @Override
                protected void terminated() {
                    termSawNotTerminated.set(!isTerminated());
                    termSawTerminating.set(isTerminating());
                    entered.countDown();
                    try {
                        assertTrue(allowExit.await(5L, TimeUnit.SECONDS));
                    } catch (InterruptedException ignored) {
                    }
                    RewindHooks.onFieldAccess(marker, "WaveAE$Term", "tpeTermField", true, false, "AE08.java", 1);
                }
            };

            RewindCountDownLatch taskRan = new RewindCountDownLatch(1);
            tpe.execute(taskRan::countDown);
            assertTrue(taskRan.await(5L, TimeUnit.SECONDS));
            tpe.shutdown();

            assertTrue(entered.await(5L, TimeUnit.SECONDS));
            assertTrue(termSawNotTerminated.get(), "isTerminated() must be false inside terminated()");
            assertTrue(termSawTerminating.get(), "isTerminating() must be true inside terminated()");
            assertFalse(tpe.isTerminated(), "isTerminated() must remain false while terminated() runs");
            assertTrue(tpe.isTerminating(), "isTerminating() must remain true while terminated() runs");
            assertFalse(tpe.awaitTermination(15L, TimeUnit.MILLISECONDS),
                    "timed awaitTermination must not succeed before terminated() completes");

            AtomicBoolean waiterFinished = new AtomicBoolean(false);
            RewindThread waiter = spawn("ae08-tpe-waiter", () -> {
                assertTrue(tpe.awaitTermination(5L, TimeUnit.SECONDS));
                waiterFinished.set(true);
                assertTrue(tpe.isTerminated());
                assertFalse(tpe.isTerminating());
                RewindHooks.onFieldAccess(marker, "WaveAE$Term", "tpeTermField", false, false, "AE08.java", 2);
            });

            RewindHooks.threadSleep(30L, "AE08.java", 3);
            assertFalse(waiterFinished.get(), "awaitTermination() must stay blocked until terminated() finishes");

            allowExit.countDown();
            RewindHooks.threadJoin(waiter, "AE08.java", 4);
            assertTrue(waiterFinished.get());
            assertTrue(tpe.isTerminated());
            assertFalse(tpe.isTerminating());

            // Throwing terminated() must STILL publish TERMINATED and wake waiters in finally
            RewindThreadPoolExecutor throwingTpe = new RewindThreadPoolExecutor(
                    1, 1, 0L, TimeUnit.MILLISECONDS, new RewindLinkedBlockingQueue<>()) {
                @Override
                protected void terminated() {
                    throw new IllegalStateException("tpe-boom");
                }
            };
            IllegalStateException thrown = assertThrows(IllegalStateException.class, throwingTpe::shutdown);
            assertEquals("tpe-boom", thrown.getMessage());
            assertTrue(throwingTpe.isTerminated(), "finally must publish TERMINATED even if terminated() throws");
            assertTrue(throwingTpe.awaitTermination(100L, TimeUnit.MILLISECONDS));
        });
        assertEquals("pass", resA.status, describe(resA));
        assertFalse(hasDataRaceOn(readEvents(cfgA.runDir), "WaveAE$Term#tpeTermField"));

        // Part B: RewindScheduledThreadPoolExecutor (RewindExecutor delegate)
        RewindScheduler.SessionConfig cfgB = baseConfig(dir.resolve("ae08-stpe"), 802L);
        cfgB.detectRaces = true;
        RewindScheduler.SessionResult resB = runSession(cfgB, sched -> {
            RewindCountDownLatch entered = new RewindCountDownLatch(1);
            RewindCountDownLatch allowExit = new RewindCountDownLatch(1);
            AtomicBoolean termSawNotTerminated = new AtomicBoolean(false);
            AtomicBoolean termSawTerminating = new AtomicBoolean(false);

            RewindScheduledThreadPoolExecutor stpe = new RewindScheduledThreadPoolExecutor(1) {
                @Override
                protected void terminated() {
                    termSawNotTerminated.set(!isTerminated());
                    termSawTerminating.set(isTerminating());
                    entered.countDown();
                    try {
                        assertTrue(allowExit.await(5L, TimeUnit.SECONDS));
                    } catch (InterruptedException ignored) {
                    }
                    RewindHooks.onFieldAccess(marker, "WaveAE$Term", "stpeTermField", true, false, "AE08.java", 10);
                }
            };

            RewindCountDownLatch taskRan = new RewindCountDownLatch(1);
            stpe.execute(taskRan::countDown);
            assertTrue(taskRan.await(5L, TimeUnit.SECONDS));
            stpe.shutdown();

            assertTrue(entered.await(5L, TimeUnit.SECONDS));
            assertTrue(termSawNotTerminated.get(), "isTerminated() must be false inside terminated()");
            assertTrue(termSawTerminating.get(), "isTerminating() must be true inside terminated()");
            assertFalse(stpe.isTerminated());
            assertTrue(stpe.isTerminating());
            assertFalse(stpe.awaitTermination(15L, TimeUnit.MILLISECONDS));

            AtomicBoolean waiterFinished = new AtomicBoolean(false);
            RewindThread waiter = spawn("ae08-stpe-waiter", () -> {
                assertTrue(stpe.awaitTermination(5L, TimeUnit.SECONDS));
                waiterFinished.set(true);
                assertTrue(stpe.isTerminated());
                assertFalse(stpe.isTerminating());
                RewindHooks.onFieldAccess(marker, "WaveAE$Term", "stpeTermField", false, false, "AE08.java", 11);
            });

            RewindHooks.threadSleep(30L, "AE08.java", 12);
            assertFalse(waiterFinished.get(), "STPE awaitTermination() must wait for terminated()");

            allowExit.countDown();
            RewindHooks.threadJoin(waiter, "AE08.java", 13);
            assertTrue(waiterFinished.get());
            assertTrue(stpe.isTerminated());

            RewindScheduledThreadPoolExecutor throwingStpe = new RewindScheduledThreadPoolExecutor(1) {
                @Override
                protected void terminated() {
                    throw new IllegalStateException("stpe-boom");
                }
            };
            IllegalStateException thrown = assertThrows(IllegalStateException.class, throwingStpe::shutdown);
            assertEquals("stpe-boom", thrown.getMessage());
            assertTrue(throwingStpe.isTerminated(), "finally must publish TERMINATED even if terminated() throws");
            assertTrue(throwingStpe.awaitTermination(100L, TimeUnit.MILLISECONDS));
        });
        assertEquals("pass", resB.status, describe(resB));
        assertFalse(hasDataRaceOn(readEvents(cfgB.runDir), "WaveAE$Term#stpeTermField"));
    }

    // -------------------------------------------------------------------------
    // 9. AE-JVM-09: OVERRIDES_THREAD_GET_STATE in RewindHooks.threadGetState()
    //    preserves Thread subclass getState() overrides
    // -------------------------------------------------------------------------

    @Test
    void threadGetStatePreservesSubclassOverridesWhileNonOverridingUsesScheduler(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("ae09-classes");
        Map<String, String> sources = new LinkedHashMap<>();
        sources.put("sample/CustomStateThread.java",
                "package sample;\n"
                        + "import dev.rewind.rt.RewindCountDownLatch;\n"
                        + "import java.util.concurrent.TimeUnit;\n"
                        + "public class CustomStateThread extends Thread {\n"
                        + "    private final RewindCountDownLatch latch;\n"
                        + "    public CustomStateThread(RewindCountDownLatch latch) { this.latch = latch; }\n"
                        + "    @Override public void run() {\n"
                        + "        try { latch.await(5L, TimeUnit.SECONDS); } catch (InterruptedException ignored) {}\n"
                        + "    }\n"
                        + "    @Override public Thread.State getState() {\n"
                        + "        return Thread.State.BLOCKED;\n"
                        + "    }\n"
                        + "}\n");
        sources.put("sample/SuperFallbackStateThread.java",
                "package sample;\n"
                        + "public class SuperFallbackStateThread extends Thread {\n"
                        + "    public volatile boolean forceWaiting;\n"
                        + "    @Override public Thread.State getState() {\n"
                        + "        return forceWaiting ? Thread.State.WAITING : super.getState();\n"
                        + "    }\n"
                        + "}\n");
        sources.put("sample/NormalSubThread.java",
                "package sample;\n"
                        + "import dev.rewind.rt.RewindCountDownLatch;\n"
                        + "import java.util.concurrent.TimeUnit;\n"
                        + "public class NormalSubThread extends Thread {\n"
                        + "    private final RewindCountDownLatch latch;\n"
                        + "    public NormalSubThread(RewindCountDownLatch latch) { this.latch = latch; }\n"
                        + "    @Override public void run() {\n"
                        + "        try { latch.await(5L, TimeUnit.SECONDS); } catch (InterruptedException ignored) {}\n"
                        + "    }\n"
                        + "}\n");
        sources.put("sample/StateCaller.java",
                "package sample;\n"
                        + "public class StateCaller {\n"
                        + "    public static Thread.State getAsThread(Thread t) { return t.getState(); }\n"
                        + "    public static Thread.State getDirectCustom(CustomStateThread t) { return t.getState(); }\n"
                        + "    public static Thread.State getDirectNormal(NormalSubThread t) { return t.getState(); }\n"
                        + "}\n");
        compileSources(classesDir, sources);

        String[] names = {
                "sample/CustomStateThread",
                "sample/SuperFallbackStateThread",
                "sample/NormalSubThread",
                "sample/StateCaller"
        };
        ClassLoader loader = loadTransformedClasses(classesDir, names, "coarse", false, false);

        Class<?> customCls = Class.forName("sample.CustomStateThread", true, loader);
        Class<?> fallbackCls = Class.forName("sample.SuperFallbackStateThread", true, loader);
        Class<?> normalCls = Class.forName("sample.NormalSubThread", true, loader);
        Class<?> callerCls = Class.forName("sample.StateCaller", true, loader);

        Method getAsThread = callerCls.getMethod("getAsThread", Thread.class);
        Method getDirectCustom = callerCls.getMethod("getDirectCustom", customCls);
        Method getDirectNormal = callerCls.getMethod("getDirectNormal", normalCls);

        RewindScheduler.SessionResult res = runSession(baseConfig(dir.resolve("ae09-run"), 901L), sched -> {
            RewindCountDownLatch latch = new RewindCountDownLatch(1);
            Thread custom = (Thread) customCls.getConstructor(RewindCountDownLatch.class).newInstance(latch);
            Thread fallback = (Thread) fallbackCls.getConstructor().newInstance();
            Thread normal = (Thread) normalCls.getConstructor(RewindCountDownLatch.class).newInstance(latch);

            // Custom getState() returning BLOCKED must work even before start(), AND start() must still succeed!
            assertEquals(Thread.State.BLOCKED, getAsThread.invoke(null, custom));
            assertEquals(Thread.State.BLOCKED, getDirectCustom.invoke(null, custom));
            custom.start();

            assertEquals(Thread.State.NEW, getAsThread.invoke(null, fallback));
            fallbackCls.getField("forceWaiting").setBoolean(fallback, true);
            assertEquals(Thread.State.WAITING, getAsThread.invoke(null, fallback));

            normal.start();
            RewindHooks.threadSleep(20L, "AE09.java", 1);
            assertEquals(Thread.State.BLOCKED, getAsThread.invoke(null, custom));
            assertEquals(Thread.State.BLOCKED, getDirectCustom.invoke(null, custom));
            assertEquals(Thread.State.TIMED_WAITING, getAsThread.invoke(null, normal));
            assertEquals(Thread.State.TIMED_WAITING, getDirectNormal.invoke(null, normal));

            latch.countDown();
            RewindHooks.threadJoin(custom, "AE09.java", 2);
            RewindHooks.threadJoin(normal, "AE09.java", 3);
            assertEquals(Thread.State.BLOCKED, getAsThread.invoke(null, custom));
            assertEquals(Thread.State.TERMINATED, getDirectNormal.invoke(null, normal));
        });
        assertEquals("pass", res.status, describe(res));
    }
}
