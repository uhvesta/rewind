package dev.rewind;

import dev.rewind.agent.BytecodeCache;
import dev.rewind.agent.ClassSummaryIndex;
import dev.rewind.agent.RewindAgent;
import dev.rewind.agent.RewindClassTransformer;
import dev.rewind.agent.RewindRunner;
import dev.rewind.rt.EventLog;
import dev.rewind.rt.RewindAbortError;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindStaticUndoLog;
import dev.rewind.rt.RewindThread;
import dev.rewind.rt.StateSnapshot;
import org.apache.logging.log4j.core.util.Log4jThread;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;
import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.tree.AbstractInsnNode;
import org.objectweb.asm.tree.ClassNode;
import org.objectweb.asm.tree.InsnNode;
import org.objectweb.asm.tree.LdcInsnNode;
import org.objectweb.asm.tree.MethodInsnNode;
import org.objectweb.asm.tree.MethodNode;

import javax.tools.JavaCompiler;
import javax.tools.JavaFileObject;
import javax.tools.StandardJavaFileManager;
import javax.tools.ToolProvider;
import java.io.BufferedReader;
import java.io.BufferedWriter;
import java.io.ByteArrayInputStream;
import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.IOException;
import java.io.InputStream;
import java.io.InputStreamReader;
import java.io.OutputStreamWriter;
import java.lang.ref.Cleaner;
import java.lang.ref.WeakReference;
import java.lang.reflect.Method;
import java.net.URI;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;
import java.util.jar.Attributes;
import java.util.jar.JarEntry;
import java.util.jar.JarOutputStream;
import java.util.jar.Manifest;
import java.util.stream.Stream;

import static org.junit.jupiter.api.Assertions.*;
import static org.objectweb.asm.Opcodes.*;

@Timeout(60)
public class WaveJJvmFixesTest {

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

    @BeforeEach
    void savePropsAndReset() {
        for (String p : PROPS) {
            savedProps.put(p, System.getProperty(p));
            System.clearProperty(p);
        }
        Thread.interrupted();
        resetState();
    }

    @AfterEach
    void restorePropsAndReset() {
        Thread.interrupted();
        for (String p : PROPS) {
            restoreProp(p, savedProps.get(p));
        }
        resetState();
    }

    private static void resetState() {
        RewindStaticUndoLog.resetForTest();
        RewindHooks.resetInvalidatedFieldsForTest();
        ClassSummaryIndex.resetCacheForTest();
        BytecodeCache.resetForTests();
    }

    private static RewindScheduler.SessionConfig baseConfig(Path runDir, long seed) {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = seed;
        cfg.maxSteps = 100_000L;
        return cfg;
    }

    private static RewindScheduler.SessionResult runSessionReturningResult(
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

    // -------------------------------------------------------------------------
    // 1. J-JVM-01: Descriptor-aware field identity (bytecode + cache + HB + stale reads)
    // -------------------------------------------------------------------------

    @Test
    void descriptorAwareFieldIdentitySeparatesSameNamedFieldsWithDifferentDescriptors(@TempDir Path dir)
            throws Throwable {
        String baseName = "wavej/DupFieldsBase";
        String subName = "wavej/DupFieldsSub";
        String nonVolName = "wavej/DupNonVolFields";

        // Base has BOTH: non-volatile int vx ("I") AND volatile long vx ("J")
        ClassWriter baseCw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        baseCw.visit(V1_8, ACC_PUBLIC, baseName, null, "java/lang/Object", null);
        baseCw.visitSource("DupFieldsBase.java", null);
        baseCw.visitField(ACC_PUBLIC, "vx", "I", null, null).visitEnd();
        baseCw.visitField(ACC_PUBLIC | ACC_VOLATILE, "vx", "J", null, null).visitEnd();
        emitDefaultCtor(baseCw, "java/lang/Object");
        baseCw.visitEnd();
        byte[] rawBase = baseCw.toByteArray();

        // Sub extends Base, redeclares ONLY volatile long vx ("J") (vx:I still inherited from Base)
        ClassWriter subCw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        subCw.visit(V1_8, ACC_PUBLIC, subName, null, baseName, null);
        subCw.visitSource("DupFieldsSub.java", null);
        subCw.visitField(ACC_PUBLIC | ACC_VOLATILE, "vx", "J", null, null).visitEnd();
        emitDefaultCtor(subCw, baseName);

        emitWriteIntField(subCw, "writeSubInt", subName, "vx");
        emitReadIntField(subCw, "readSubInt", subName, "vx");
        emitWriteLongField(subCw, "writeSubLong", subName, "vx");
        emitReadLongField(subCw, "readSubLong", subName, "vx");
        subCw.visitEnd();
        byte[] rawSub = subCw.toByteArray();

        // NonVol has BOTH non-volatile int vx ("I") AND non-volatile long vx ("J")
        ClassWriter nvCw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        nvCw.visit(V1_8, ACC_PUBLIC, nonVolName, null, "java/lang/Object", null);
        nvCw.visitSource("DupNonVolFields.java", null);
        nvCw.visitField(ACC_PUBLIC, "vx", "I", null, null).visitEnd();
        nvCw.visitField(ACC_PUBLIC, "vx", "J", null, null).visitEnd();
        emitDefaultCtor(nvCw, "java/lang/Object");
        emitWriteIntField(nvCw, "writeInt", nonVolName, "vx");
        emitReadIntField(nvCw, "readInt", nonVolName, "vx");
        emitWriteLongField(nvCw, "writeLong", nonVolName, "vx");
        emitReadLongField(nvCw, "readLong", nonVolName, "vx");
        nvCw.visitEnd();
        byte[] rawNv = nvCw.toByteArray();

        Map<String, byte[]> rawMap = new HashMap<>();
        rawMap.put(baseName + ".class", rawBase);
        rawMap.put(subName + ".class", rawSub);
        rawMap.put(nonVolName + ".class", rawNv);
        Map<String, byte[]> transMap = new HashMap<>();
        MapResourceClassLoader loader = new MapResourceClassLoader(
                WaveJJvmFixesTest.class.getClassLoader(), rawMap, transMap);

        byte[] trBase = transformWithLoader(loader, baseName, rawBase, "full", false, false);
        byte[] trSub = transformWithLoader(loader, subName, rawSub, "full", false, false);
        byte[] trSubStale = transformWithLoader(loader, subName, rawSub, "full", false, true);
        byte[] trNv = transformWithLoader(loader, nonVolName, rawNv, "full", false, true);

        // Bytecode check: descriptors and canonical owner are passed accurately per (name, descriptor)
        for (byte[] bytes : new byte[][]{trSub, trSubStale}) {
            ClassNode cn = new ClassNode();
            new ClassReader(bytes).accept(cn, 0);
            List<FieldHookCall> intWriteCalls = extractOnFieldAccessCalls(findMethod(cn, "writeSubInt"));
            assertEquals(1, intWriteCalls.size());
            assertEquals(baseName, intWriteCalls.get(0).owner);
            assertEquals("vx", intWriteCalls.get(0).name);
            assertEquals("I", intWriteCalls.get(0).descriptor);
            assertTrue(intWriteCalls.get(0).ownerCanonical);
            assertTrue(intWriteCalls.get(0).isWrite);
            assertFalse(intWriteCalls.get(0).isVolatile);

            List<FieldHookCall> longReadCalls = extractOnFieldAccessCalls(findMethod(cn, "readSubLong"));
            assertEquals(1, longReadCalls.size());
            assertEquals(subName, longReadCalls.get(0).owner);
            assertEquals("vx", longReadCalls.get(0).name);
            assertEquals("J", longReadCalls.get(0).descriptor);
            assertTrue(longReadCalls.get(0).ownerCanonical);
            assertFalse(longReadCalls.get(0).isWrite);
            assertTrue(longReadCalls.get(0).isVolatile);
        }

        // Stale-read hooks on writeSubInt / readSubInt emit descriptor "I" and ownerCanonical=true
        ClassNode staleCn = new ClassNode();
        new ClassReader(trSubStale).accept(staleCn, 0);
        assertTrue(hasStaleHookWithDesc(findMethod(staleCn, "writeSubInt"), "recordNonVolatileWrite", baseName, "vx", "I"));
        assertTrue(hasStaleHookWithDesc(findMethod(staleCn, "readSubInt"), "maybeStaleReadInt", baseName, "vx", "I"));

        transMap.put(baseName, trBase);
        transMap.put(subName, trSub);
        transMap.put(nonVolName, trNv);

        Class<?> subCls = Class.forName(subName.replace('/', '.'), true, loader);
        Class<?> nvCls = Class.forName(nonVolName.replace('/', '.'), true, loader);
        Object subObj = subCls.getDeclaredConstructor().newInstance();
        Object nvObj = nvCls.getDeclaredConstructor().newInstance();

        // Runtime 1: canonicalFieldOwnerCache (ownerCanonical=false) must include descriptor so querying Sub.vx:J
        // does not poison subsequent resolution of Sub.vx:I -> Base.vx:I, and vice versa.
        Path cacheDir = dir.resolve("desc-cache-race");
        RewindScheduler.SessionConfig cacheCfg = baseConfig(cacheDir, 101L);
        cacheCfg.detectRaces = true;
        ClassLoader prevTccl = Thread.currentThread().getContextClassLoader();
        Thread.currentThread().setContextClassLoader(loader);
        try {
            RewindScheduler.SessionResult cacheRes = runSessionReturningResult(cacheCfg, sched -> {
                AtomicBoolean t1Step1 = new AtomicBoolean(false);
                RewindThread t1 = new RewindThread(() -> {
                    // Populate cache with ("DupFieldsSub", "vx", "J") -> DupFieldsSub first, then write DupFieldsSub.vx:I
                    RewindHooks.onFieldAccess(subObj, subName, "vx", "J", false, false, true, "Test.java", 1);
                    RewindHooks.onFieldAccess(subObj, subName, "vx", "I", false, true, false, "Test.java", 2);
                    t1Step1.set(true);
                }, "cache-writer");
                t1.start();
                while (!t1Step1.get()) {
                    RewindHooks.threadYield("Test.java", 3);
                }
                // T0 reads canonical Base.vx:I directly: must race with T1's Sub.vx:I under Base#vx!
                RewindHooks.onFieldAccess(subObj, baseName, "vx", "I", false, false, false, "Test.java", 4);
                RewindHooks.threadJoin(t1, "Test.java", 5);
            });
            assertEquals("pass", cacheRes.status);
            List<EventLog.CanonicalEvent> cacheEvents = EventLog.readAll(cacheDir.resolve("events.jsonl"));
            assertTrue(cacheEvents.stream().anyMatch(e -> "diag.data_race".equals(e.op)
                            && (baseName.replace('/', '.') + "#vx").equals(e.res)),
                    "Canonical cache must separate vx:J and vx:I so Sub.vx:I unites with Base.vx:I: " + cacheEvents);
        } finally {
            Thread.currentThread().setContextClassLoader(prevTccl);
        }

        // Runtime 2: Volatile HB isolation + reportedRaceSites isolation across vx:I vs vx:J on the same instance
        Path hbDir = dir.resolve("desc-hb-and-races");
        RewindScheduler.SessionConfig hbCfg = baseConfig(hbDir, 102L);
        hbCfg.detectRaces = true;
        RewindScheduler.SessionResult hbRes = runSessionReturningResult(hbCfg, sched -> {
            AtomicBoolean t1Wrote = new AtomicBoolean(false);
            Object unrelated = new Object();
            RewindThread t1 = new RewindThread(() -> {
                // Unsynchronized write on plain field, plus volatile write on vx:J, plus non-volatile writes to nvObj.vx:I and nvObj.vx:J
                RewindHooks.onFieldAccess(unrelated, "wavej/Unrelated", "plain", "I", true, true, false, "HB.java", 10);
                RewindHooks.onFieldAccess(subObj, baseName, "vx", "J", true, true, true, "HB.java", 11);
                try {
                    nvCls.getMethod("writeInt", int.class).invoke(nvObj, 11);
                    nvCls.getMethod("writeLong", long.class).invoke(nvObj, 22L);
                } catch (Throwable t) {
                    throw new RuntimeException(t);
                }
                t1Wrote.set(true);
            }, "hb-writer");
            t1.start();
            while (!t1Wrote.get()) {
                RewindHooks.threadYield("HB.java", 12);
            }
            // Volatile read on vx:I (distinct descriptor from vx:J!) must NOT acquire HB from T1's vx:J write.
            RewindHooks.onFieldAccess(subObj, baseName, "vx", "I", true, false, true, "HB.java", 13);
            RewindHooks.onFieldAccess(unrelated, "wavej/Unrelated", "plain", "I", true, false, false, "HB.java", 14);
            // Unsynchronized concurrent writes to BOTH vx:I and vx:J on nvObj must both report diag.data_race.
            nvCls.getMethod("writeInt", int.class).invoke(nvObj, 33);
            nvCls.getMethod("writeLong", long.class).invoke(nvObj, 44L);
            RewindHooks.threadJoin(t1, "HB.java", 15);
        });
        assertEquals("pass", hbRes.status);
        List<EventLog.CanonicalEvent> hbEvents = EventLog.readAll(hbDir.resolve("events.jsonl"));
        assertTrue(hbEvents.stream().anyMatch(e -> "diag.data_race".equals(e.op)
                        && "wavej.Unrelated#plain".equals(e.res)),
                "Volatile HB on vx:J must never bleed into vx:I: " + hbEvents);
        long nvRaceCount = hbEvents.stream()
                .filter(e -> "diag.data_race".equals(e.op)
                        && (nonVolName.replace('/', '.') + "#vx").equals(e.res))
                .count();
        assertEquals(2L, nvRaceCount,
                "reportedRaceSites must report BOTH vx:I and vx:J races independently: " + hbEvents);

        // Runtime 3: Stale-read history isolation (vx:J Long write must never corrupt vx:I int stale read)
        Path staleDir = dir.resolve("desc-stale-isolation");
        RewindScheduler.SessionConfig staleCfg = baseConfig(staleDir, 103L);
        staleCfg.staleReads = true;
        RewindHooks.STALE_READS_ACTIVE = true;
        try {
            RewindScheduler.SessionResult staleRes = runSessionReturningResult(staleCfg, sched -> {
                nvCls.getMethod("writeInt", int.class).invoke(nvObj, 7);
                nvCls.getMethod("writeLong", long.class).invoke(nvObj, 10_000_000_009L);
                RewindThread t1 = new RewindThread(() -> {
                    for (int i = 0; i < 8; i++) {
                        try {
                            int iv = (Integer) nvCls.getMethod("readInt").invoke(nvObj);
                            long lv = (Long) nvCls.getMethod("readLong").invoke(nvObj);
                            assertTrue(iv == 0 || iv == 7, "Unexpected int value: " + iv);
                            assertTrue(lv == 0L || lv == 10_000_000_009L, "Unexpected long value: " + lv);
                        } catch (Throwable t) {
                            throw new RuntimeException(t);
                        }
                    }
                }, "stale-reader");
                t1.start();
                RewindHooks.threadJoin(t1, "Stale.java", 1);
            });
            assertEquals("pass", staleRes.status, () -> staleRes.failure != null ? staleRes.failure.message : "");
        } finally {
            RewindHooks.STALE_READS_ACTIVE = false;
        }
    }

    // -------------------------------------------------------------------------
    // 2. J-JVM-02: Thread exemptions require corroboration across scheduling, snapshots & warm workers
    // -------------------------------------------------------------------------

    @Test
    void spoofedJvmThreadNamesAreRejectedAcrossClassificationSchedulingSnapshotsAndWarmServer(
            @TempDir Path dir
    ) throws Throwable {
        Method isJvmInternalObj = RewindScheduler.class.getDeclaredMethod("isJvmInternalThreadObj", Thread.class);
        isJvmInternalObj.setAccessible(true);

        String[] spoofNames = {
                "Cleaner-0", "Common-Cleaner", "Finalizer", "Reference Handler",
                "Signal Dispatcher", "Notification Thread", "Attach Listener",
                "DestroyJavaVM", "process reaper", "SIGTERM handler",
                "logback-1", "Log4j2-TF-1-AsyncLogger", "junit-jupiter-timeout-watcher",
                "ByteBuddy-installer", "com.google.common.base.internal.Finalizer",
                "com.amazon.corretto.crypto.provider.Janitor",
                "Coroutines Debugger Cleaner", "Native reference cleanup thread"
        };

        // 1a) Uncorroborated plain Threads, fake "system" ThreadGroup, and RewindThreads are ALL rejected
        ThreadGroup fakeSystemGroup = new ThreadGroup("system");
        for (String name : spoofNames) {
            Thread plain = new Thread(() -> {}, name);
            Thread daemon = new Thread(() -> {}, name);
            daemon.setDaemon(true);
            Thread fakeGroupDaemon = new Thread(fakeSystemGroup, () -> {}, name);
            fakeGroupDaemon.setDaemon(true);
            RewindThread rewindThread = new RewindThread(() -> {}, name);
            rewindThread.setDaemon(true);

            assertFalse((Boolean) isJvmInternalObj.invoke(null, plain),
                    "Unstarted non-daemon plain Thread named " + name + " must not be exempted");
            assertFalse((Boolean) isJvmInternalObj.invoke(null, daemon),
                    "Unstarted daemon plain Thread named " + name + " must not be exempted");
            assertFalse((Boolean) isJvmInternalObj.invoke(null, fakeGroupDaemon),
                    "User ThreadGroup(\"system\") daemon named " + name + " must not be exempted");
            assertFalse((Boolean) isJvmInternalObj.invoke(null, rewindThread),
                    "Ordinary RewindThread named " + name + " must not be exempted");
        }

        // 1b) Live plain threads running user code AND Log4jThread running user code are ALSO rejected
        CountDownLatch liveStarted = new CountDownLatch(2);
        CountDownLatch liveRelease = new CountDownLatch(1);
        Thread liveCleanerSpoof = new Thread(() -> {
            liveStarted.countDown();
            awaitQuietly(liveRelease);
        }, "Cleaner-0");
        liveCleanerSpoof.setDaemon(true);

        Log4jThread liveUserLog4j = new Log4jThread(() -> {
            liveStarted.countDown();
            awaitQuietly(liveRelease);
        }, "TF-1-AsyncLogger");
        liveUserLog4j.setDaemon(true);

        liveCleanerSpoof.start();
        liveUserLog4j.start();
        try {
            assertTrue(liveStarted.await(5L, TimeUnit.SECONDS));
            assertFalse((Boolean) isJvmInternalObj.invoke(null, liveCleanerSpoof),
                    "Live plain daemon Thread running user code named Cleaner-0 must not be exempted");
            assertFalse((Boolean) isJvmInternalObj.invoke(null, liveUserLog4j),
                    "Live Log4jThread running user code must not be exempted");
        } finally {
            liveRelease.countDown();
            liveCleanerSpoof.join(5_000L);
            liveUserLog4j.join(5_000L);
        }

        // 1c) Genuine JDK Reference Handler, real java.lang.ref.Cleaner InnocuousThread, and registered threads ARE exempted
        Thread realRefHandler = null;
        for (Thread t : Thread.getAllStackTraces().keySet()) {
            if ("Reference Handler".equals(t.getName()) && t.isAlive()) {
                realRefHandler = t;
                break;
            }
        }
        assertNotNull(realRefHandler, "Expected live Reference Handler thread in JVM");
        assertTrue((Boolean) isJvmInternalObj.invoke(null, realRefHandler),
                "Genuine JVM Reference Handler must be recognized");

        Cleaner realCleaner = Cleaner.create();
        Object pinned = new Object();
        AtomicBoolean cleanableRan = new AtomicBoolean(false);
        Cleaner.Cleanable cleanable = realCleaner.register(pinned, () -> cleanableRan.set(true));
        Thread realCleanerThread = null;
        for (Thread t : Thread.getAllStackTraces().keySet()) {
            if (t.getName() != null && t.getName().startsWith("Cleaner-") && t.isDaemon()
                    && "jdk.internal.misc.InnocuousThread".equals(t.getClass().getName())) {
                realCleanerThread = t;
                break;
            }
        }
        assertNotNull(realCleanerThread, "Expected Cleaner.create() InnocuousThread");
        assertTrue((Boolean) isJvmInternalObj.invoke(null, realCleanerThread),
                "Genuine Cleaner InnocuousThread must be recognized");
        cleanable.clean();
        assertTrue(cleanableRan.get());

        // 2) StateSnapshot catches non-daemon spoofed plain Thread and RewindThread named "Finalizer" / "Cleaner-0"
        CountDownLatch snapStarted = new CountDownLatch(2);
        CountDownLatch snapRelease = new CountDownLatch(1);
        Thread nonDaemonSpoofFinalizer = new Thread(() -> {
            snapStarted.countDown();
            awaitQuietly(snapRelease);
        }, "Finalizer");
        nonDaemonSpoofFinalizer.setDaemon(false);
        RewindThread nonDaemonRewindCleaner = new RewindThread(() -> {
            snapStarted.countDown();
            awaitQuietly(snapRelease);
        }, "Cleaner-0");
        nonDaemonRewindCleaner.setDaemon(false);
        nonDaemonSpoofFinalizer.start();
        nonDaemonRewindCleaner.start();
        try {
            assertTrue(snapStarted.await(5L, TimeUnit.SECONDS));
            StateSnapshot snap = StateSnapshot.capture(null);
            assertTrue(snap.liveUserThreads.containsKey(nonDaemonSpoofFinalizer.getId()),
                    "StateSnapshot must track live non-daemon user Thread named Finalizer: " + snap.liveUserThreads);
            assertTrue(snap.liveUserThreads.containsKey(nonDaemonRewindCleaner.getId()),
                    "StateSnapshot must track live non-daemon RewindThread named Cleaner-0: " + snap.liveUserThreads);
        } finally {
            snapRelease.countDown();
            nonDaemonSpoofFinalizer.join(5_000L);
            nonDaemonRewindCleaner.join(5_000L);
        }

        // 3) Scheduling: UnmanagedThreadPolicy.FAIL aborts on plain daemon Thread named "Cleaner-0"
        RewindScheduler.SessionConfig failCfg = baseConfig(dir.resolve("cleaner-spoof-fail"), 201L);
        failCfg.unmanagedPolicy = RewindScheduler.UnmanagedThreadPolicy.FAIL;
        failCfg.failOnUnmanaged = true;
        AtomicReference<Throwable> spoofErr = new AtomicReference<>();
        Thread rogueCleaner = new Thread(() -> {
            try {
                RewindHooks.onStep("WaveJ", "WaveJ.java", 1, "line");
            } catch (Throwable t) {
                spoofErr.set(t);
            }
        }, "Cleaner-0");
        rogueCleaner.setDaemon(true);
        RewindScheduler.SessionResult failRes = runSessionReturningResult(failCfg, sched -> {
            rogueCleaner.start();
            rogueCleaner.join(5_000L);
        });
        assertEquals("unmanaged_error", failRes.status);
        assertNotNull(spoofErr.get());

        // 4) Warm --server isolation: genuine Cleaner keeps reusable=true, spoofed plain Thread "Cleaner-0" retires worker
        System.setProperty(RewindScheduler.TEARDOWN_JOIN_MS_PROPERTY, "50");
        Path classesDir = dir.resolve("classes-jjvm02");
        String realCleanerTargetSrc = ""
                + "package wavej;\n"
                + "import java.lang.ref.Cleaner;\n"
                + "public class RealCleanerTarget {\n"
                + "    public static void main(String[] args) {\n"
                + "        Cleaner c = Cleaner.create();\n"
                + "        c.register(new Object(), () -> {}).clean();\n"
                + "    }\n"
                + "}\n";
        String spoofCleanerTargetSrc = ""
                + "package wavej;\n"
                + "import java.util.concurrent.atomic.AtomicBoolean;\n"
                + "public class SpoofCleanerTarget {\n"
                + "    public static void main(String[] args) {\n"
                + "        AtomicBoolean started = new AtomicBoolean(false);\n"
                + "        Thread t = new Thread(() -> {\n"
                + "            started.set(true);\n"
                + "            for (int i = 0; i < 400; i++) {\n"
                + "                try { Thread.sleep(50L); } catch (Throwable ignored) {}\n"
                + "            }\n"
                + "        }, \"Cleaner-0\");\n"
                + "        t.setDaemon(true);\n"
                + "        t.start();\n"
                + "        long deadline = System.nanoTime() + 5_000_000_000L;\n"
                + "        while (!started.get() && System.nanoTime() < deadline) {\n"
                + "            Thread.onSpinWait();\n"
                + "        }\n"
                + "    }\n"
                + "}\n";
        Map<String, String> srcs = new HashMap<>();
        srcs.put("wavej/RealCleanerTarget.java", realCleanerTargetSrc);
        srcs.put("wavej/SpoofCleanerTarget.java", spoofCleanerTargetSrc);
        compileSources(classesDir, srcs);

        Process proc = startWarmServer(dir, classesDir, dir.resolve("jjvm02-stderr.log"), 50L, false);
        try (BufferedWriter stdin = new BufferedWriter(new OutputStreamWriter(proc.getOutputStream(), StandardCharsets.UTF_8));
             BufferedReader stdout = new BufferedReader(new InputStreamReader(proc.getInputStream(), StandardCharsets.UTF_8))) {
            stdin.write("{\"op\":\"ping\",\"requestId\":\"jjvm02-ping\"}\n");
            stdin.flush();
            assertNotNull(stdout.readLine());

            Path cleanRunDir = dir.resolve("jjvm02-real-cleaner");
            Files.createDirectories(cleanRunDir);
            stdin.write(buildRunRequest("req-real", "jjvm02-real", cleanRunDir, 1L, "wavej.RealCleanerTarget", "main") + "\n");
            stdin.flush();
            Map<String, Object> realReply = RewindRunner.parseJsonObject(stdout.readLine());
            assertEquals(Boolean.TRUE, realReply.get("reusable"),
                    "Genuine java.lang.ref.Cleaner thread must keep warm worker reusable: " + realReply);

            Path spoofRunDir = dir.resolve("jjvm02-spoof-cleaner");
            Files.createDirectories(spoofRunDir);
            stdin.write(buildRunRequest("req-spoof", "jjvm02-spoof", spoofRunDir, 2L, "wavej.SpoofCleanerTarget", "main") + "\n");
            stdin.flush();
            Map<String, Object> spoofReply = RewindRunner.parseJsonObject(stdout.readLine());
            assertEquals(Boolean.FALSE, spoofReply.get("reusable"),
                    "Uncorroborated plain Thread named Cleaner-0 must retire warm worker: " + spoofReply);
            String retireReason = (String) spoofReply.get("retireReason");
            assertNotNull(retireReason);
            assertTrue(retireReason.startsWith("surviving_threads:") && retireReason.contains("Cleaner-0"),
                    "Expected surviving_threads mentioning Cleaner-0, got: " + retireReason);

            stdin.write("{\"op\":\"shutdown\"}\n");
            stdin.flush();
            stdout.readLine();
        }
        assertTrue(proc.waitFor(15, TimeUnit.SECONDS));
        assertEquals(0, proc.exitValue());
    }

    // -------------------------------------------------------------------------
    // 3. J-JVM-03: Single-threaded plain CompletableFuture waits stay scheduled
    // -------------------------------------------------------------------------

    private static final class NonOverridingCustomCf<T> extends CompletableFuture<T> {
    }

    @Test
    void singleThreadedIncompleteCompletableFutureWaitsAdvanceVirtualClockAndDetectDeadlock(@TempDir Path dir)
            throws Throwable {
        // 3a) Timed wait on incomplete plain CompletableFuture advances virtual clock instantaneously & times out
        RewindScheduler.SessionConfig timedCfg = baseConfig(dir.resolve("single-cf-timed"), 301L);
        long t0Ns = System.nanoTime();
        AtomicBoolean sawTimeout = new AtomicBoolean(false);
        AtomicBoolean sawVirtualAdvance = new AtomicBoolean(false);
        RewindScheduler.SessionResult timedRes = runSessionReturningResult(timedCfg, sched -> {
            CompletableFuture<String> incomplete = new CompletableFuture<>();
            long beforeVtime = sched.getVirtualTimeNs();
            try {
                RewindHooks.cfGet(incomplete, 5L, TimeUnit.SECONDS, "SingleCf.java", 10);
                fail("Expected TimeoutException for incomplete CompletableFuture");
            } catch (TimeoutException expected) {
                sawTimeout.set(true);
            }
            long afterVtime = sched.getVirtualTimeNs();
            sawVirtualAdvance.set((afterVtime - beforeVtime) >= TimeUnit.SECONDS.toNanos(5L));

            // Non-overriding CompletableFuture subclass also takes scheduler path on single thread
            NonOverridingCustomCf<String> subCf = new NonOverridingCustomCf<>();
            long subBefore = sched.getVirtualTimeNs();
            assertThrows(TimeoutException.class,
                    () -> RewindHooks.cfGet(subCf, 3L, TimeUnit.SECONDS, "SingleCf.java", 15));
            assertTrue((sched.getVirtualTimeNs() - subBefore) >= TimeUnit.SECONDS.toNanos(3L));
        });
        long wallMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - t0Ns);
        assertEquals("pass", timedRes.status);
        assertTrue(sawTimeout.get());
        assertTrue(sawVirtualAdvance.get());
        assertTrue(wallMs < 2_500L, "Virtual timeout should complete instantaneously, wallMs=" + wallMs);

        // 3b) Untimed incomplete cf.get() and cf.join() on single thread detect deadlock immediately
        RewindScheduler.SessionConfig getDeadlockCfg = baseConfig(dir.resolve("single-cf-get-deadlock"), 302L);
        RewindScheduler.SessionResult getDeadlockRes = runSessionReturningResult(getDeadlockCfg, sched -> {
            CompletableFuture<String> incomplete = new CompletableFuture<>();
            RewindHooks.cfGet(incomplete, "SingleCf.java", 20);
        });
        assertEquals("deadlock", getDeadlockRes.status);
        assertNotNull(getDeadlockRes.failure);
        assertEquals("deadlock", getDeadlockRes.failure.kind);

        RewindScheduler.SessionConfig joinDeadlockCfg = baseConfig(dir.resolve("single-cf-join-deadlock"), 303L);
        RewindScheduler.SessionResult joinDeadlockRes = runSessionReturningResult(joinDeadlockCfg, sched -> {
            CompletableFuture<String> incomplete = new CompletableFuture<>();
            RewindHooks.cfJoin(incomplete, "SingleCf.java", 25);
        });
        assertEquals("deadlock", joinDeadlockRes.status);
        assertNotNull(joinDeadlockRes.failure);
        assertEquals("deadlock", joinDeadlockRes.failure.kind);

        // 3c) Already-completed CompletableFuture still takes fast path cleanly without clock advance or deadlock
        RewindScheduler.SessionConfig doneCfg = baseConfig(dir.resolve("single-cf-done"), 304L);
        RewindScheduler.SessionResult doneRes = runSessionReturningResult(doneCfg, sched -> {
            CompletableFuture<String> done = CompletableFuture.completedFuture("ok");
            long before = sched.getVirtualTimeNs();
            assertEquals("ok", RewindHooks.cfGet(done, "SingleCf.java", 30));
            assertEquals("ok", RewindHooks.cfGet(done, 10L, TimeUnit.SECONDS, "SingleCf.java", 31));
            assertEquals("ok", RewindHooks.cfJoin(done, "SingleCf.java", 32));
            assertEquals(before, sched.getVirtualTimeNs());
        });
        assertEquals("pass", doneRes.status);
    }

    // -------------------------------------------------------------------------
    // 4. J-JVM-04: Timed-out/interrupted CompletableFuture waits clean callbacks & isolate wakeups
    // -------------------------------------------------------------------------

    @Test
    void timedOutAndInterruptedCompletableFutureWaitsCleanCallbacksAndPreventCrossWakeup(@TempDir Path dir)
            throws Throwable {
        // 4a) Repeated timeouts share one hub dependent (<= 1) and release scheduler references after finally/session end
        CompletableFuture<String> retainedIncompleteCf = new CompletableFuture<>();
        WeakReference<RewindScheduler> schedRef;
        {
            RewindScheduler.SessionConfig leakCfg = baseConfig(dir.resolve("cf-leak-check"), 401L);
            RewindScheduler sched = RewindScheduler.startSession(leakCfg);
            schedRef = new WeakReference<>(sched);
            Throwable err = null;
            try {
                for (int i = 0; i < 200; i++) {
                    try {
                        RewindHooks.cfGet(retainedIncompleteCf, 1L, TimeUnit.MILLISECONDS, "Leak.java", 10);
                        fail("Expected TimeoutException");
                    } catch (TimeoutException ignored) {
                    }
                }
                assertTrue(retainedIncompleteCf.getNumberOfDependents() <= 1,
                        "200 timed-out waits must not accumulate 200 dependent callbacks, got: "
                                + retainedIncompleteCf.getNumberOfDependents());
            } catch (Throwable t) {
                err = t;
            }
            RewindScheduler.SessionResult res = sched.endSession(err);
            assertEquals("pass", res.status);
            sched = null;
        }
        // Even while retainedIncompleteCf remains incomplete & strongly referenced, RewindScheduler must be GC-eligible
        for (int i = 0; i < 40 && schedRef.get() != null; i++) {
            System.gc();
            Thread.sleep(10L);
        }
        assertNull(schedRef.get(),
                "Incomplete CompletableFuture callback must not retain RewindScheduler after wait timeout & session end");
        assertFalse(retainedIncompleteCf.isDone());

        // 4b) Stale cf1 completion and direct wakeCfWaiter(waiter, cf1) cannot wake a later cf2.get() wait
        RewindScheduler.SessionConfig crossCfg = baseConfig(dir.resolve("cf-cross-wakeup"), 402L);
        AtomicReference<String> cf2Result = new AtomicReference<>();
        AtomicBoolean wokePrematurelyOnStaleCf1 = new AtomicBoolean(false);
        RewindScheduler.SessionResult crossRes = runSessionReturningResult(crossCfg, sched -> {
            CompletableFuture<String> cf1 = new CompletableFuture<>();
            CompletableFuture<String> cf2 = new CompletableFuture<>();
            AtomicBoolean timedOutOnCf1 = new AtomicBoolean(false);
            AtomicBoolean enteredCf2Wait = new AtomicBoolean(false);
            AtomicBoolean cf2Done = new AtomicBoolean(false);

            RewindThread waiter = new RewindThread(() -> {
                try {
                    RewindHooks.cfGet(cf1, 5L, TimeUnit.MILLISECONDS, "CrossWake.java", 1);
                } catch (TimeoutException expected) {
                    timedOutOnCf1.set(true);
                } catch (Throwable t) {
                    throw new RuntimeException(t);
                }
                enteredCf2Wait.set(true);
                try {
                    cf2Result.set(RewindHooks.cfGet(cf2, "CrossWake.java", 2));
                    cf2Done.set(true);
                } catch (Throwable t) {
                    throw new RuntimeException(t);
                }
            }, "cf-waiter");
            waiter.start();

            while (!enteredCf2Wait.get()) {
                RewindHooks.threadYield("CrossWake.java", 10);
            }
            assertTrue(timedOutOnCf1.get());
            // Ensure waiter has blocked inside awaitCompletableFuture(cf2)
            for (int i = 0; i < 4; i++) {
                RewindHooks.threadYield("CrossWake.java", 11);
            }
            // Complete obsolete cf1 AND directly fire wakeCfWaiter(waiter, cf1)
            cf1.complete("stale");
            sched.wakeCfWaiter(waiter, cf1);
            for (int i = 0; i < 6; i++) {
                RewindHooks.threadYield("CrossWake.java", 12);
                if (cf2Done.get()) {
                    wokePrematurelyOnStaleCf1.set(true);
                }
            }
            assertFalse(cf2Done.get(), "Waiter on incomplete cf2 must not complete before cf2 completes");
            cf2.complete("fresh");
            RewindHooks.threadJoin(waiter, "CrossWake.java", 13);
            assertTrue(cf2Done.get());
        });
        assertEquals("pass", crossRes.status);
        assertFalse(wokePrematurelyOnStaleCf1.get());
        assertEquals("fresh", cf2Result.get());

        // 4c) Interrupted wait clears registration cleanly and leaves next wait unaffected
        RewindScheduler.SessionConfig intCfg = baseConfig(dir.resolve("cf-interrupt-clean"), 403L);
        RewindScheduler.SessionResult intRes = runSessionReturningResult(intCfg, sched -> {
            CompletableFuture<String> cf1 = new CompletableFuture<>();
            CompletableFuture<String> cf2 = new CompletableFuture<>();
            AtomicBoolean sawInterrupted = new AtomicBoolean(false);
            AtomicReference<String> nextResult = new AtomicReference<>();

            RewindThread waiter = new RewindThread(() -> {
                try {
                    RewindHooks.cfGet(cf1, "IntClean.java", 1);
                } catch (InterruptedException expected) {
                    sawInterrupted.set(true);
                } catch (Throwable t) {
                    throw new RuntimeException(t);
                }
                try {
                    nextResult.set(RewindHooks.cfGet(cf2, "IntClean.java", 2));
                } catch (Throwable t) {
                    throw new RuntimeException(t);
                }
            }, "cf-int-waiter");
            waiter.start();
            for (int i = 0; i < 4; i++) {
                RewindHooks.threadYield("IntClean.java", 3);
            }
            RewindHooks.threadInterrupt(waiter);
            while (!sawInterrupted.get()) {
                RewindHooks.threadYield("IntClean.java", 4);
            }
            cf1.complete("obsolete");
            sched.wakeCfWaiter(waiter, cf1);
            RewindHooks.threadYield("IntClean.java", 5);
            cf2.complete("clean-second");
            RewindHooks.threadJoin(waiter, "IntClean.java", 6);
            assertEquals("clean-second", nextResult.get());
        });
        assertEquals("pass", intRes.status);
    }

    // -------------------------------------------------------------------------
    // 5. J-JVM-05: Canonical field resolution skips resolved owners & guards reflection safely
    // -------------------------------------------------------------------------

    @Test
    void canonicalFieldLookupSkipsTransformerResolvedOwnersAndGuardsUnresolvedFailures(@TempDir Path dir)
            throws Throwable {
        AtomicInteger loaderQueries = new AtomicInteger(0);
        ClassLoader poisonTccl = new ClassLoader(WaveJJvmFixesTest.class.getClassLoader()) {
            @Override
            public Class<?> loadClass(String name, boolean resolve) throws ClassNotFoundException {
                if (name != null && name.startsWith("wavej.")) {
                    loaderQueries.incrementAndGet();
                    if (name.endsWith("ThrowingEii")) {
                        throw new ExceptionInInitializerError(new RuntimeException("boom clinit"));
                    }
                    if (name.endsWith("ThrowingNoClassDef")) {
                        throw new NoClassDefFoundError("missing dependency: " + name);
                    }
                    if (name.endsWith("ThrowingVmError")) {
                        throw new InternalError("simulated vm failure");
                    }
                    if (name.endsWith("ThrowingAbortError")) {
                        throw new RewindAbortError("timeout", "simulated abort");
                    }
                    throw new LinkageError("unexpected linkage error on " + name);
                }
                return super.loadClass(name, resolve);
            }
        };

        // Also craft an ASM class whose getDeclaredFields() throws NoClassDefFoundError because of a sibling field
        // of type MissingSiblingType, while accessing healthy sibling int field "ok" with ownerCanonical=false.
        String brokenSiblingName = "wavej/BrokenSiblingFieldHolder";
        ClassWriter bsCw = new ClassWriter(ClassWriter.COMPUTE_MAXS | ClassWriter.COMPUTE_FRAMES);
        bsCw.visit(V1_8, ACC_PUBLIC, brokenSiblingName, null, "java/lang/Object", null);
        bsCw.visitField(ACC_PUBLIC | ACC_STATIC, "broken", "Lwavej/NonExistentTypeAtRuntime;", null, null).visitEnd();
        bsCw.visitField(ACC_PUBLIC | ACC_STATIC, "ok", "I", null, null).visitEnd();
        emitDefaultCtor(bsCw, "java/lang/Object");
        bsCw.visitEnd();
        byte[] bsBytes = bsCw.toByteArray();

        Map<String, byte[]> holderMap = Collections.singletonMap(brokenSiblingName, bsBytes);
        MapResourceClassLoader brokenSiblingLoader = new MapResourceClassLoader(
                WaveJJvmFixesTest.class.getClassLoader(), Collections.emptyMap(), holderMap);

        RewindScheduler.SessionConfig cfg = baseConfig(dir.resolve("canon-guard"), 501L);
        cfg.detectRaces = true;
        cfg.staleReads = true;
        RewindHooks.STALE_READS_ACTIVE = true;

        ClassLoader prevTccl = Thread.currentThread().getContextClassLoader();
        try {
            RewindScheduler.SessionResult res = runSessionReturningResult(cfg, sched -> {
                // Ensure nextThreadId > 1 so canFastSkipSingleThreadFieldAccess() is false and resolveCanonicalFieldOwner runs
                RewindThread dummy = new RewindThread(() -> {}, "canon-dummy");
                dummy.start();
                RewindHooks.threadJoin(dummy, "Canon.java", 1);

                // 5a) ownerCanonical=true NEVER triggers TCCL lookup or reflection even on ThrowingEii/ThrowingVmError names
                Thread.currentThread().setContextClassLoader(poisonTccl);
                int beforeQueries = loaderQueries.get();
                RewindHooks.onFieldAccess(
                        "wavej/ThrowingVmError", "wavej/ThrowingVmError", "f", "I",
                        true, true, false, "Canon.java", 10);
                RewindHooks.onFieldAccess(
                        "wavej/ThrowingEii", "wavej/ThrowingEii", "f", "I",
                        true, false, false, "Canon.java", 11);
                RewindHooks.recordNonVolatileWrite(
                        "wavej/ThrowingVmError", "wavej/ThrowingVmError", "f", "I",
                        true, Integer.valueOf(0), Integer.valueOf(1), "Canon.java", 12);
                assertEquals(5, RewindHooks.maybeStaleReadInt(
                        "wavej/ThrowingEii", "wavej/ThrowingEii", "f", "I",
                        true, 5, "Canon.java", 13));
                assertEquals(beforeQueries, loaderQueries.get(),
                        "ownerCanonical=true must skip runtime reflective canonicalization completely");

                // 5b) ownerCanonical=false catches ExceptionInInitializerError, NoClassDefFoundError, LinkageError
                // and falls back gracefully to original owner without propagating loader exceptions
                assertDoesNotThrow(() -> RewindHooks.onFieldAccess(
                        "wavej/ThrowingEii", "wavej/ThrowingEii", "f", "I",
                        false, true, false, "Canon.java", 20));
                assertDoesNotThrow(() -> RewindHooks.onFieldAccess(
                        "wavej/ThrowingNoClassDef", "wavej/ThrowingNoClassDef", "f", "I",
                        false, true, false, "Canon.java", 21));
                assertDoesNotThrow(() -> RewindHooks.recordNonVolatileWrite(
                        "wavej/ThrowingNoClassDef", "wavej/ThrowingNoClassDef", "f", "I",
                        false, Integer.valueOf(0), Integer.valueOf(1), "Canon.java", 22));
                assertEquals(9, RewindHooks.maybeStaleReadInt(
                        "wavej/ThrowingEii", "wavej/ThrowingEii", "f", "I",
                        false, 9, "Canon.java", 23));

                // Sibling broken field in BrokenSiblingFieldHolder triggers NoClassDefFoundError inside getDeclaredFields();
                // unresolved ownerCanonical=false lookup falls back cleanly to brokenSiblingName.
                Thread.currentThread().setContextClassLoader(brokenSiblingLoader);
                assertDoesNotThrow(() -> RewindHooks.onFieldAccess(
                        brokenSiblingName, brokenSiblingName, "ok", "I",
                        false, true, false, "Canon.java", 24));
                assertEquals(7, RewindHooks.maybeStaleReadInt(
                        brokenSiblingName, brokenSiblingName, "ok", "I",
                        false, 7, "Canon.java", 25));

                // 5c) VirtualMachineError and RewindAbortError are STILL rethrown, never swallowed
                Thread.currentThread().setContextClassLoader(poisonTccl);
                assertThrows(InternalError.class, () -> RewindHooks.onFieldAccess(
                        "wavej/ThrowingVmError", "wavej/ThrowingVmError", "f", "I",
                        false, true, false, "Canon.java", 30));
                assertThrows(RewindAbortError.class, () -> RewindHooks.onFieldAccess(
                        "wavej/ThrowingAbortError", "wavej/ThrowingAbortError", "f", "I",
                        false, true, false, "Canon.java", 31));
            });
            assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : "");
        } finally {
            RewindHooks.STALE_READS_ACTIVE = false;
            Thread.currentThread().setContextClassLoader(prevTccl);
        }
    }

    // -------------------------------------------------------------------------
    // Helpers
    // -------------------------------------------------------------------------

    private static final class FieldHookCall {
        final String owner;
        final String name;
        final String descriptor;
        final boolean ownerCanonical;
        final boolean isWrite;
        final boolean isVolatile;

        FieldHookCall(String owner, String name, String descriptor,
                      boolean ownerCanonical, boolean isWrite, boolean isVolatile) {
            this.owner = owner;
            this.name = name;
            this.descriptor = descriptor;
            this.ownerCanonical = ownerCanonical;
            this.isWrite = isWrite;
            this.isVolatile = isVolatile;
        }
    }

    private static List<FieldHookCall> extractOnFieldAccessCalls(MethodNode mn) {
        List<FieldHookCall> out = new ArrayList<>();
        for (AbstractInsnNode insn = mn.instructions.getFirst(); insn != null; insn = insn.getNext()) {
            if (insn instanceof MethodInsnNode) {
                MethodInsnNode min = (MethodInsnNode) insn;
                if ("dev/rewind/rt/RewindHooks".equals(min.owner) && "onFieldAccess".equals(min.name)) {
                    AbstractInsnNode p = min.getPrevious(); // line
                    p = p != null ? p.getPrevious() : null; // sourceFile
                    AbstractInsnNode isVolNode = p != null ? p.getPrevious() : null;
                    AbstractInsnNode isWriteNode = isVolNode != null ? isVolNode.getPrevious() : null;
                    AbstractInsnNode canonNode = isWriteNode != null ? isWriteNode.getPrevious() : null;
                    AbstractInsnNode descNode = canonNode != null ? canonNode.getPrevious() : null;
                    AbstractInsnNode nameNode = descNode != null ? descNode.getPrevious() : null;
                    AbstractInsnNode ownerNode = nameNode != null ? nameNode.getPrevious() : null;
                    if (ownerNode instanceof LdcInsnNode && nameNode instanceof LdcInsnNode
                            && descNode instanceof LdcInsnNode) {
                        out.add(new FieldHookCall(
                                (String) ((LdcInsnNode) ownerNode).cst,
                                (String) ((LdcInsnNode) nameNode).cst,
                                (String) ((LdcInsnNode) descNode).cst,
                                iconstBool(canonNode),
                                iconstBool(isWriteNode),
                                iconstBool(isVolNode)));
                    }
                }
            }
        }
        return out;
    }

    private static boolean hasStaleHookWithDesc(
            MethodNode mn, String hookName, String expectedOwner, String expectedName, String expectedDesc) {
        for (AbstractInsnNode insn = mn.instructions.getFirst(); insn != null; insn = insn.getNext()) {
            if (insn instanceof MethodInsnNode) {
                MethodInsnNode min = (MethodInsnNode) insn;
                if ("dev/rewind/rt/RewindHooks".equals(min.owner) && hookName.equals(min.name)) {
                    List<String> ldcStrings = new ArrayList<>();
                    AbstractInsnNode cur = min.getPrevious();
                    int hops = 0;
                    while (cur != null && hops < 30 && ldcStrings.size() < 4) {
                        if (cur instanceof LdcInsnNode && ((LdcInsnNode) cur).cst instanceof String) {
                            ldcStrings.add((String) ((LdcInsnNode) cur).cst);
                        }
                        if (cur instanceof MethodInsnNode
                                && "dev/rewind/rt/RewindHooks".equals(((MethodInsnNode) cur).owner)) {
                            break;
                        }
                        cur = cur.getPrevious();
                        hops++;
                    }
                    // Reversed order from call: sourceFile (0), descriptor (1), name (2), owner (3)
                    if (ldcStrings.size() >= 4
                            && expectedDesc.equals(ldcStrings.get(1))
                            && expectedName.equals(ldcStrings.get(2))
                            && expectedOwner.equals(ldcStrings.get(3))) {
                        return true;
                    }
                }
            }
        }
        return false;
    }

    private static boolean iconstBool(AbstractInsnNode insn) {
        return insn instanceof InsnNode && insn.getOpcode() == ICONST_1;
    }

    private static MethodNode findMethod(ClassNode cn, String name) {
        for (MethodNode mn : cn.methods) {
            if (name.equals(mn.name)) {
                return mn;
            }
        }
        return null;
    }

    private static void emitDefaultCtor(ClassWriter cw, String superName) {
        MethodVisitor mv = cw.visitMethod(ACC_PUBLIC, "<init>", "()V", null, null);
        mv.visitCode();
        mv.visitVarInsn(ALOAD, 0);
        mv.visitMethodInsn(INVOKESPECIAL, superName, "<init>", "()V", false);
        mv.visitInsn(RETURN);
        mv.visitMaxs(0, 0);
        mv.visitEnd();
    }

    private static void emitWriteIntField(ClassWriter cw, String methodName, String owner, String field) {
        MethodVisitor mv = cw.visitMethod(ACC_PUBLIC, methodName, "(I)V", null, null);
        mv.visitCode();
        mv.visitVarInsn(ALOAD, 0);
        mv.visitVarInsn(ILOAD, 1);
        mv.visitFieldInsn(PUTFIELD, owner, field, "I");
        mv.visitInsn(RETURN);
        mv.visitMaxs(0, 0);
        mv.visitEnd();
    }

    private static void emitReadIntField(ClassWriter cw, String methodName, String owner, String field) {
        MethodVisitor mv = cw.visitMethod(ACC_PUBLIC, methodName, "()I", null, null);
        mv.visitCode();
        mv.visitVarInsn(ALOAD, 0);
        mv.visitFieldInsn(GETFIELD, owner, field, "I");
        mv.visitInsn(IRETURN);
        mv.visitMaxs(0, 0);
        mv.visitEnd();
    }

    private static void emitWriteLongField(ClassWriter cw, String methodName, String owner, String field) {
        MethodVisitor mv = cw.visitMethod(ACC_PUBLIC, methodName, "(J)V", null, null);
        mv.visitCode();
        mv.visitVarInsn(ALOAD, 0);
        mv.visitVarInsn(LLOAD, 1);
        mv.visitFieldInsn(PUTFIELD, owner, field, "J");
        mv.visitInsn(RETURN);
        mv.visitMaxs(0, 0);
        mv.visitEnd();
    }

    private static void emitReadLongField(ClassWriter cw, String methodName, String owner, String field) {
        MethodVisitor mv = cw.visitMethod(ACC_PUBLIC, methodName, "()J", null, null);
        mv.visitCode();
        mv.visitVarInsn(ALOAD, 0);
        mv.visitFieldInsn(GETFIELD, owner, field, "J");
        mv.visitInsn(LRETURN);
        mv.visitMaxs(0, 0);
        mv.visitEnd();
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

    private static void awaitQuietly(CountDownLatch latch) {
        try {
            latch.await();
        } catch (InterruptedException ignored) {
            Thread.currentThread().interrupt();
        }
    }

    private static void restoreProp(String key, String prev) {
        if (prev == null) {
            System.clearProperty(key);
        } else {
            System.setProperty(key, prev);
        }
    }

    private static Process startWarmServer(
            Path tempDir, Path classesDir, Path stderrLog, long teardownJoinMs, boolean stdinSentinel)
            throws Exception {
        Path agentJar = packageCurrentClassesAgentJar(tempDir);
        String cp = classesDir.toAbsolutePath() + File.pathSeparator + System.getProperty("java.class.path");
        String javaExe = Path.of(System.getProperty("java.home"), "bin", "java").toString();

        List<String> cmd = new ArrayList<>();
        cmd.add(javaExe);
        cmd.add("-XX:+UseSerialGC");
        cmd.add("-XX:-UsePerfData");
        if (teardownJoinMs >= 0L) {
            cmd.add("-Drewind.teardownJoinMs=" + teardownJoinMs);
        }
        if (stdinSentinel) {
            cmd.add("-Drewind.stdinSentinel=true");
        }
        cmd.add("-javaagent:" + agentJar.toAbsolutePath());
        cmd.add("-cp");
        cmd.add(cp);
        cmd.add("dev.rewind.agent.RewindRunner");
        cmd.add("--server");

        ProcessBuilder pb = new ProcessBuilder(cmd);
        pb.redirectError(stderrLog.toFile());
        pb.environment().put("REWIND_HOME", tempDir.resolve("warm-home").toAbsolutePath().toString());
        pb.environment().put("REWIND_PARENT_PID", Long.toString(ProcessHandle.current().pid()));
        return pb.start();
    }

    private static String buildRunRequest(
            String requestId,
            String runId,
            Path runDir,
            long seed,
            String target,
            String targetKind) {
        return "{"
                + "\"op\":\"run\","
                + "\"requestId\":\"" + escapeJson(requestId) + "\","
                + "\"config\":{"
                + "\"runId\":\"" + escapeJson(runId) + "\","
                + "\"runDir\":\"" + escapeJson(runDir.toAbsolutePath().toString()) + "\","
                + "\"mode\":\"run\",\"strategy\":\"pct\",\"seed\":" + seed + ",\"depth\":3,\"maxSteps\":5000,"
                + "\"target\":\"" + escapeJson(target) + "\",\"targetKind\":\"" + escapeJson(targetKind) + "\""
                + "},\"env\":{}}";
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

    private static Path packageCurrentClassesAgentJar(Path tempDir) throws Exception {
        URI mainLoc = RewindAgent.class.getProtectionDomain().getCodeSource().getLocation().toURI();
        Path classesDir = Path.of(mainLoc);
        if (Files.isRegularFile(classesDir)) {
            return classesDir;
        }
        Path jarPath = tempDir.resolve("rewind-agent-wavej.jar");
        Manifest manifest = new Manifest();
        Attributes attrs = manifest.getMainAttributes();
        attrs.put(Attributes.Name.MANIFEST_VERSION, "1.0");
        attrs.put(new Attributes.Name("Premain-Class"), "dev.rewind.agent.RewindAgent");
        attrs.put(new Attributes.Name("Can-Redefine-Classes"), "false");
        attrs.put(new Attributes.Name("Can-Retransform-Classes"), "false");
        attrs.put(new Attributes.Name("Multi-Release"), "true");
        try (JarOutputStream jos = new JarOutputStream(Files.newOutputStream(jarPath), manifest)) {
            try (Stream<Path> walk = Files.walk(classesDir)) {
                for (Path file : walk.filter(Files::isRegularFile).sorted().toList()) {
                    String entryName = classesDir.relativize(file).toString().replace('\\', '/');
                    jos.putNextEntry(new JarEntry(entryName));
                    jos.write(Files.readAllBytes(file));
                    jos.closeEntry();
                }
            }
            for (String ver : new String[]{"9", "11"}) {
                Path verDir = classesDir.resolveSibling("java" + ver);
                if (Files.isDirectory(verDir)) {
                    try (Stream<Path> walkVer = Files.walk(verDir)) {
                        for (Path file : walkVer.filter(Files::isRegularFile).sorted().toList()) {
                            String entryName = "META-INF/versions/" + ver + "/"
                                    + verDir.relativize(file).toString().replace('\\', '/');
                            jos.putNextEntry(new JarEntry(entryName));
                            jos.write(Files.readAllBytes(file));
                            jos.closeEntry();
                        }
                    }
                }
            }
        }
        return jarPath;
    }

    private static String escapeJson(String s) {
        return s.replace("\\", "\\\\").replace("\"", "\\\"");
    }
}
