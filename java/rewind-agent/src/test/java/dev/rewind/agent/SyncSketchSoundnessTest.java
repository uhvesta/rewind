package dev.rewind.agent;

import dev.rewind.rt.RewindSyncSketchRecorder;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;
import org.objectweb.asm.ClassReader;
import org.objectweb.asm.ClassVisitor;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;

import javax.tools.JavaCompiler;
import javax.tools.StandardJavaFileManager;
import javax.tools.ToolProvider;
import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStreamWriter;
import java.lang.reflect.Method;
import java.net.URL;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Collections;
import java.util.HashMap;
import java.util.HashSet;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.TreeMap;
import java.util.concurrent.TimeUnit;
import java.util.jar.JarEntry;
import java.util.jar.JarFile;
import java.util.jar.JarOutputStream;
import java.util.stream.Collectors;
import java.util.stream.Stream;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotEquals;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertTrue;
import static org.junit.jupiter.api.Assertions.fail;

/**
 * A1:SK-01..06 (F-JVMSEM-30): the Tier 2 sync sketch (failure-only profiling, {@code mode=profile,tier=tier2}) must
 * be observation only and must record only transitions that happened: acquisitions after they succeeded (tryLock only
 * when true), releases before they run, exceptional exits of synchronized / task methods, the enqueue of tasks passed
 * in any argument position, paired sampling, and a complete profile bootstrap closure.
 *
 * <p>In-process tests transform fixture classes with {@link RewindSyncSketchTransformer}, run them against the
 * recorder of this JVM and assert the recorded event order. {@link #sketchAgentDoesNotChangeProgramOutputOnEveryJdk}
 * runs two fixtures with and without the sketch agent (attached like {@code RewindProfilePlugin} does) on every
 * discovered JDK and compares stdout.
 */
public class SyncSketchSoundnessTest {

    private static final String ORDER_FIXTURE = ""
            + "import java.util.concurrent.*;\n"
            + "import java.util.concurrent.locks.*;\n"
            + "public class SketchOrderFixture {\n"
            + "    public static final class LockA extends ReentrantLock { }\n"
            + "    public static final class LockB extends ReentrantLock { }\n"
            + "    public static final class ThrowingLock extends ReentrantLock {\n"
            + "        @Override public void lock() { throw new IllegalStateException(\"refused\"); }\n"
            + "    }\n"
            + "    public static final class MonA { }\n"
            + "    public static final class MonB { }\n"
            + "    public static final class TaskA implements Runnable { public void run() { } }\n"
            + "    public static final class Holder {\n"
            + "        static final MonB B = new MonB();\n"
            + "        synchronized void callsThrower() { thrower(); }\n"
            + "        static void thrower() { throw new IllegalStateException(\"x\"); }\n"
            + "        synchronized void catchesOwnThrow() {\n"
            + "            try { throw new IllegalArgumentException(\"y\"); } catch (IllegalArgumentException e) { }\n"
            + "            synchronized (B) { }\n"
            + "        }\n"
            + "    }\n"
            + "    static void waitBlockedOrWaiting(Thread t) {\n"
            + "        while (t.getState() != Thread.State.BLOCKED && t.getState() != Thread.State.WAITING\n"
            + "                && t.getState() != Thread.State.TERMINATED) { Thread.yield(); }\n"
            + "    }\n"
            + "    public static String tryLockContended() throws Exception {\n"
            + "        final Lock l = new LockA();\n"
            + "        final boolean[] got = new boolean[3];\n"
            + "        l.lock();\n"
            + "        Thread t = new Thread(new Runnable() { public void run() {\n"
            + "            got[0] = l.tryLock();\n"
            + "            try { got[1] = l.tryLock(0L, TimeUnit.MILLISECONDS); } catch (InterruptedException e) { }\n"
            + "        } });\n"
            + "        t.start(); t.join();\n"
            + "        l.unlock();\n"
            + "        Thread t2 = new Thread(new Runnable() { public void run() {\n"
            + "            try { if (l.tryLock(1L, TimeUnit.MILLISECONDS)) { got[2] = true; l.unlock(); } }\n"
            + "            catch (InterruptedException e) { }\n"
            + "        } });\n"
            + "        t2.start(); t2.join();\n"
            + "        return got[0] + \",\" + got[1] + \",\" + got[2];\n"
            + "    }\n"
            + "    public static String throwingLock() {\n"
            + "        Lock l = new ThrowingLock();\n"
            + "        String r = \"\";\n"
            + "        try { l.lock(); r += \"locked\"; } catch (IllegalStateException e) { r += \"refused\"; }\n"
            + "        Lock l2 = new LockB();\n"
            + "        Thread.currentThread().interrupt();\n"
            + "        try { l2.lockInterruptibly(); r += \",locked\"; l2.unlock(); } catch (InterruptedException e) { r += \",interrupted\"; }\n"
            + "        return r;\n"
            + "    }\n"
            + "    public static String blockedMonitor() throws Exception {\n"
            + "        final MonA m = new MonA();\n"
            + "        Thread t;\n"
            + "        synchronized (m) {\n"
            + "            t = new Thread(new Runnable() { public void run() { synchronized (m) { } } });\n"
            + "            t.start();\n"
            + "            waitBlockedOrWaiting(t);\n"
            + "        }\n"
            + "        t.join();\n"
            + "        return \"ok\";\n"
            + "    }\n"
            + "    public static String completeTwice() {\n"
            + "        CompletableFuture<String> f = new CompletableFuture<String>();\n"
            + "        return f.complete(\"a\") + \",\" + f.complete(\"b\") + \",\" + f.completeExceptionally(new RuntimeException());\n"
            + "    }\n"
            + "    public static String syncExits() {\n"
            + "        Holder h = new Holder();\n"
            + "        String r;\n"
            + "        try { h.callsThrower(); r = \"no\"; } catch (IllegalStateException e) { r = \"caught\"; }\n"
            + "        h.catchesOwnThrow();\n"
            + "        return r;\n"
            + "    }\n"
            + "    public static String schedule() throws Exception {\n"
            + "        ScheduledExecutorService s = Executors.newSingleThreadScheduledExecutor();\n"
            + "        try { s.schedule(new TaskA(), 0L, TimeUnit.MILLISECONDS).get(); }\n"
            + "        finally { s.shutdown(); }\n"
            + "        return \"ok\";\n"
            + "    }\n"
            + "    public static String nested() {\n"
            + "        MonA a = new MonA(); MonB b = new MonB();\n"
            + "        for (int i = 0; i < 5; i++) { synchronized (a) { synchronized (b) { } } }\n"
            + "        return \"ok\";\n"
            + "    }\n"
            + "}\n";

    private static final String DIFF_LOCKS_FIXTURE = ""
            + "import java.util.concurrent.*;\n"
            + "import java.util.concurrent.locks.*;\n"
            + "public class SketchDiffLocks {\n"
            + "    static final Object MON = new Object();\n"
            + "    static final java.util.concurrent.atomic.AtomicInteger counter = new java.util.concurrent.atomic.AtomicInteger();\n"
            + "    static int bumped;\n"
            + "    static synchronized int bump(int n) { if (n < 0) throw new IllegalArgumentException(\"neg\"); return bumped += n; }\n"
            + "    static long wide(long a, double b, Lock l) throws InterruptedException {\n"
            + "        if (l.tryLock(5L, TimeUnit.SECONDS)) { try { return a + (long) b; } finally { l.unlock(); } }\n"
            + "        return -1L;\n"
            + "    }\n"
            + "    public static void main(String[] args) throws Exception {\n"
            + "        final ReentrantLock lock = new ReentrantLock();\n"
            + "        final ReentrantReadWriteLock rw = new ReentrantReadWriteLock();\n"
            + "        Thread[] ts = new Thread[4];\n"
            + "        for (int i = 0; i < ts.length; i++) {\n"
            + "            ts[i] = new Thread(new Runnable() { public void run() {\n"
            + "                for (int k = 0; k < 100; k++) {\n"
            + "                    synchronized (MON) { lock.lock(); try { counter.incrementAndGet(); } finally { lock.unlock(); } }\n"
            + "                    if (lock.tryLock()) { try { counter.incrementAndGet(); } finally { lock.unlock(); } }\n"
            + "                    else { synchronized (MON) { counter.incrementAndGet(); } }\n"
            + "                    rw.readLock().lock(); rw.readLock().unlock();\n"
            + "                    try { bump(-1); } catch (IllegalArgumentException e) { bump(1); }\n"
            + "                }\n"
            + "            } });\n"
            + "            ts[i].start();\n"
            + "        }\n"
            + "        for (Thread t : ts) t.join();\n"
            + "        System.out.println(\"SK counter=\" + counter.get() + \" bumped=\" + bumped);\n"
            + "        System.out.println(\"SK wide=\" + wide(40L, 2.5d, lock));\n"
            + "        Thread.currentThread().interrupt();\n"
            + "        try { lock.lockInterruptibly(); System.out.println(\"SK acquired\"); lock.unlock(); }\n"
            + "        catch (InterruptedException e) { System.out.println(\"SK interrupted\"); }\n"
            + "        CompletableFuture<Integer> f = new CompletableFuture<Integer>();\n"
            + "        System.out.println(\"SK complete=\" + f.complete(1) + \",\" + f.complete(2) + \",\" + f.join());\n"
            + "        if (args.length > 0) throw new IllegalStateException(\"sketch-flush\");\n"
            + "    }\n"
            + "}\n";

    private static final String DIFF_EXEC_FIXTURE = ""
            + "import java.util.*;\n"
            + "import java.util.concurrent.*;\n"
            + "public class SketchDiffExecutors {\n"
            + "    static final class Task implements Callable<Integer> {\n"
            + "        final int v; Task(int v) { this.v = v; }\n"
            + "        public Integer call() { if (v == 3) throw new IllegalStateException(\"three\"); return v * v; }\n"
            + "    }\n"
            + "    public static void main(String[] args) throws Exception {\n"
            + "        ScheduledExecutorService s = Executors.newScheduledThreadPool(2);\n"
            + "        List<ScheduledFuture<Integer>> fs = new ArrayList<ScheduledFuture<Integer>>();\n"
            + "        for (int i = 0; i < 6; i++) fs.add(s.schedule(new Task(i), 0L, TimeUnit.MILLISECONDS));\n"
            + "        StringBuilder sb = new StringBuilder();\n"
            + "        for (ScheduledFuture<Integer> f : fs) {\n"
            + "            try { sb.append(f.get()).append(' '); } catch (ExecutionException e) { sb.append(e.getCause().getMessage()).append(' '); }\n"
            + "        }\n"
            + "        System.out.println(\"SK scheduled=\" + sb.toString().trim());\n"
            + "        final CountDownLatch once = new CountDownLatch(1);\n"
            + "        ScheduledFuture<?> rep = s.scheduleAtFixedRate(new Runnable() { public void run() { once.countDown(); } }, 0L, 1L, TimeUnit.MILLISECONDS);\n"
            + "        once.await(); rep.cancel(false);\n"
            + "        System.out.println(\"SK fixedRate=\" + rep.isCancelled());\n"
            + "        ExecutorService ex = Executors.newFixedThreadPool(2);\n"
            + "        Future<Integer> sub = ex.submit(new Task(5));\n"
            + "        Future<String> withResult = ex.submit(new Runnable() { public void run() { } }, \"res\");\n"
            + "        System.out.println(\"SK submit=\" + sub.get() + \",\" + withResult.get());\n"
            + "        CompletableFuture<Integer> cf = CompletableFuture.supplyAsync(new java.util.function.Supplier<Integer>() {\n"
            + "            public Integer get() { return 7; } }, ex);\n"
            + "        System.out.println(\"SK cf=\" + cf.thenApply(new java.util.function.Function<Integer, Integer>() {\n"
            + "            public Integer apply(Integer x) { return x + 1; } }).get());\n"
            + "        ex.shutdown(); s.shutdown();\n"
            + "        ex.awaitTermination(30, TimeUnit.SECONDS); s.awaitTermination(30, TimeUnit.SECONDS);\n"
            + "        if (args.length > 0) throw new IllegalStateException(\"sketch-flush\");\n"
            + "    }\n"
            + "}\n";

    @AfterEach
    void resetRecorder() {
        RewindSyncSketchRecorder.resetForTests();
    }

    // ---------------------------------------------------------------------------------------------------------------
    // In-process event-order tests
    // ---------------------------------------------------------------------------------------------------------------

    @Test
    void contendedTryLockRecordsOnlySuccessfulAcquisitions(@TempDir Path tmp) throws Exception {
        List<Map<String, Object>> events = runOrderScenario(tmp, "tryLockContended", "false,false,true", 1);
        List<String> lockA = describe(events, "$LockA@");
        assertEquals(4, lockA.size(), "only main's lock/unlock and t2's successful timed tryLock/unlock: " + lockA);
        String mainTid = tidOf(lockA.get(0));
        assertEquals("LOCK_ACQUIRE " + mainTid, lockA.get(0));
        assertEquals("LOCK_RELEASE " + mainTid, lockA.get(1));
        String t2 = tidOf(lockA.get(2));
        assertNotEquals(mainTid, t2);
        assertEquals("LOCK_ACQUIRE " + t2, lockA.get(2));
        assertEquals("LOCK_RELEASE " + t2, lockA.get(3));
        assertLockEventsConsistent(events);
    }

    @Test
    void throwingAndInterruptedLockRecordNoAcquisition(@TempDir Path tmp) throws Exception {
        List<Map<String, Object>> events = runOrderScenario(tmp, "throwingLock", "refused,interrupted", 1);
        assertEquals(List.of(), describe(events, "$ThrowingLock@"));
        assertEquals(List.of(), describe(events, "$LockB@"));
    }

    @Test
    void blockedMonitorIsAcquiredAfterTheHolderReleased(@TempDir Path tmp) throws Exception {
        List<Map<String, Object>> events = runOrderScenario(tmp, "blockedMonitor", "ok", 1);
        List<String> mon = describe(events, "$MonA@");
        assertEquals(4, mon.size(), mon.toString());
        String main = tidOf(mon.get(0));
        String t = tidOf(mon.get(2));
        assertNotEquals(main, t);
        assertEquals(List.of("LOCK_ACQUIRE " + main, "LOCK_RELEASE " + main, "LOCK_ACQUIRE " + t, "LOCK_RELEASE " + t), mon);
        assertLockEventsConsistent(events);
    }

    @Test
    void rejectedCompletionsAreNotRecorded(@TempDir Path tmp) throws Exception {
        List<Map<String, Object>> events = runOrderScenario(tmp, "completeTwice", "true,false,false", 1);
        long completes = events.stream().filter(e -> "FUTURE_COMPLETE".equals(e.get("kind"))).count();
        assertEquals(1L, completes, "one successful complete(), the rejected complete/completeExceptionally not recorded");
    }

    @Test
    void synchronizedMethodExitsAreRecordedForCalleeAndCaughtThrows(@TempDir Path tmp) throws Exception {
        List<Map<String, Object>> events = runOrderScenario(tmp, "syncExits", "caught", 1);
        List<String> seq = new ArrayList<>();
        for (Map<String, Object> e : events) {
            String res = String.valueOf(e.get("resource"));
            if (res.contains("$Holder@")) {
                seq.add(e.get("kind") + " Holder");
            } else if (res.contains("$MonB@")) {
                seq.add(e.get("kind") + " MonB");
            }
        }
        assertEquals(List.of(
                "LOCK_ACQUIRE Holder", "LOCK_RELEASE Holder",
                "LOCK_ACQUIRE Holder", "LOCK_ACQUIRE MonB", "LOCK_RELEASE MonB", "LOCK_RELEASE Holder"), seq);
        assertLockEventsConsistent(events);
    }

    @Test
    void scheduledTaskInFirstOfThreeArgumentsIsEnqueued(@TempDir Path tmp) throws Exception {
        List<Map<String, Object>> events = runOrderScenario(tmp, "schedule", "ok", 1);
        List<String> kinds = new ArrayList<>();
        for (Map<String, Object> e : events) {
            String res = String.valueOf(e.get("resource"));
            if (res.contains("$TaskA@") || "FUTURE_REGISTER".equals(e.get("kind"))) {
                kinds.add(String.valueOf(e.get("kind")));
            }
        }
        assertTrue(kinds.indexOf("EXECUTOR_ENQUEUE") >= 0, kinds.toString());
        assertTrue(kinds.indexOf("EXECUTOR_ENQUEUE") < kinds.indexOf("FUTURE_REGISTER"), kinds.toString());
        assertTrue(kinds.contains("EXECUTOR_DEQUEUE"), kinds.toString());
    }

    @Test
    void sampledNestedLocksKeepMatchedPairs(@TempDir Path tmp) throws Exception {
        List<Map<String, Object>> events = runOrderScenario(tmp, "nested", "ok", 2);
        List<String> a = describe(events, "$MonA@");
        List<String> b = describe(events, "$MonB@");
        assertFalse(a.isEmpty() && b.isEmpty(), "sampling at 2x must keep some pairs");
        for (List<String> r : List.of(a, b)) {
            assertEquals(0, r.size() % 2, r.toString());
            for (int i = 0; i < r.size(); i += 2) {
                assertTrue(r.get(i).startsWith("LOCK_ACQUIRE") && r.get(i + 1).startsWith("LOCK_RELEASE"), r.toString());
            }
        }
        assertLockEventsConsistent(events);
    }

    @Test
    void resourcelessRunnableClassGetsTaskEntryHook(@TempDir Path tmp) throws Exception {
        Path classes = compile(tmp, Map.of("SketchHiddenTask.java",
                "public class SketchHiddenTask implements Runnable { public void run() { } }\n"));
        byte[] bytes = Files.readAllBytes(classes.resolve("SketchHiddenTask.class"));
        ClassLoader hiding = new ClassLoader(getClass().getClassLoader()) {
            @Override
            public URL getResource(String name) {
                return name.startsWith("SketchHiddenTask") ? null : super.getResource(name);
            }

            @Override
            public InputStream getResourceAsStream(String name) {
                return name.startsWith("SketchHiddenTask") ? null : super.getResourceAsStream(name);
            }
        };
        startRecorder(tmp.resolve("unused.json"), 1);
        byte[] out = newTransformer().transform(hiding, "SketchHiddenTask", null, null, bytes);
        assertNotNull(out, "run() of a resource-less Runnable must be instrumented");
        assertTrue(recorderCalls(out).contains("run:onTaskEntry"), recorderCalls(out).toString());
    }

    // ---------------------------------------------------------------------------------------------------------------
    // SK-06: profile bootstrap closure
    // ---------------------------------------------------------------------------------------------------------------

    @Test
    void profileBootstrapJarCopiesEveryNestedRecorderClass(@TempDir Path tmp) throws Exception {
        Path agent = tmp.resolve("agent.jar");
        List<String> nested = List.of(
                "dev/rewind/rt/RewindSyncSketchRecorder$1.class",
                "dev/rewind/rt/RewindSyncSketchRecorder$3.class",
                "dev/rewind/rt/RewindSyncSketchRecorder$17.class",
                "dev/rewind/rt/RewindSyncSketchRecorder$NewHelper.class",
                "dev/rewind/rt/RewindProfileRecorder$2.class",
                "dev/rewind/rt/RewindProfileRecorder$EventEntry.class");
        try (JarOutputStream jos = new JarOutputStream(Files.newOutputStream(agent))) {
            List<String> all = new ArrayList<>(nested);
            all.add("dev/rewind/rt/RewindSyncSketchRecorder.class");
            all.add("dev/rewind/rt/RewindHooks.class");
            all.add("dev/rewind/agent/RewindAgent.class");
            for (String n : all) {
                jos.putNextEntry(new JarEntry(n));
                jos.write(new byte[]{1, 2, 3});
                jos.closeEntry();
            }
        }
        Path cache = Files.createDirectories(tmp.resolve("cache"));
        File boot = RewindAgent.extractProfileRtBootstrapJar(agent.toFile(), cache);
        Set<String> entries = jarEntries(boot.toPath());
        for (String n : nested) {
            assertTrue(entries.contains(n), "missing " + n + " in " + entries);
        }
        assertTrue(entries.contains("dev/rewind/rt/RewindSyncSketchRecorder.class"));
        assertFalse(entries.contains("dev/rewind/rt/RewindHooks.class"), entries.toString());
        assertFalse(entries.contains("dev/rewind/agent/RewindAgent.class"), entries.toString());
    }

    @Test
    void profileBootstrapJarOfTheShadowAgentIsClosed(@TempDir Path tmp) throws Exception {
        Path shadow = requireShadowAgentJar();
        File boot = RewindAgent.extractProfileRtBootstrapJar(shadow.toFile(), Files.createDirectories(tmp.resolve("c")));
        Set<String> entries = jarEntries(boot.toPath());
        Set<String> missing = new java.util.TreeSet<>();
        try (JarFile jf = new JarFile(boot)) {
            for (String n : entries) {
                if (!n.endsWith(".class")) {
                    continue;
                }
                byte[] b;
                try (InputStream in = jf.getInputStream(jf.getJarEntry(n))) {
                    b = in.readAllBytes();
                }
                ClassReader cr = new ClassReader(b);
                char[] buf = new char[cr.getMaxStringLength()];
                for (int i = 1; i < cr.getItemCount(); i++) {
                    int off = cr.getItem(i);
                    if (off > 0 && cr.readByte(off - 1) == 7) { // CONSTANT_Class
                        String ref = cr.readUTF8(off, buf);
                        if (ref.startsWith("dev/rewind/") && !entries.contains(ref + ".class")) {
                            missing.add(n + " -> " + ref);
                        }
                    }
                }
            }
        }
        assertTrue(entries.contains("dev/rewind/rt/RewindSyncSketchRecorder.class"), entries.toString());
        assertEquals(Set.of(), missing, "profile bootstrap jar must hold the dependency closure of its classes");
    }

    // ---------------------------------------------------------------------------------------------------------------
    // Differential: with vs without the sketch agent, every discovered JDK
    // ---------------------------------------------------------------------------------------------------------------

    @Test
    void sketchAgentDoesNotChangeProgramOutputOnEveryJdk(@TempDir Path tmp) throws Exception {
        Path shadow = requireShadowAgentJar();
        Path classes = compile(tmp, Map.of(
                "SketchDiffLocks.java", DIFF_LOCKS_FIXTURE,
                "SketchDiffExecutors.java", DIFF_EXEC_FIXTURE));
        Map<Integer, Path> jdks = discoverJdks();
        assertFalse(jdks.isEmpty());
        List<String> rows = new ArrayList<>();
        List<String> failures = new ArrayList<>();
        for (Map.Entry<Integer, Path> jdk : jdks.entrySet()) {
            Path java = jdk.getValue().resolve("bin").resolve("java");
            for (String main : List.of("SketchDiffLocks", "SketchDiffExecutors")) {
                Path run = Files.createDirectories(tmp.resolve("run-" + jdk.getKey() + "-" + main));
                Path sketch = run.resolve("sketch.json");
                Child none = exec(run, List.of(java.toString(), "-cp", classes.toString(), main, "fail"));
                Child prof = exec(run, List.of(java.toString(),
                        "-javaagent:" + shadow + "=mode=profile,tier=tier2",
                        "-Drewind.sketchOut=" + sketch, "-Drewind.profile=tier2",
                        "-cp", classes.toString(), main, "fail"));
                String row = "jdk" + jdk.getKey() + " " + main;
                List<String> a = skLines(none.stdout);
                List<String> b = skLines(prof.stdout);
                if (a.isEmpty() || !a.equals(b) || none.exit == 0 || prof.exit == 0) {
                    failures.add(row + ": none=" + a + " exit=" + none.exit + " profile=" + b + " exit=" + prof.exit
                            + "\n" + prof.stderr);
                    continue;
                }
                for (String bad : List.of("VerifyError", "NoClassDefFoundError", "ClassFormatError",
                        "[rewind-agent] Warning")) {
                    if (prof.stderr.contains(bad) || prof.stdout.contains(bad)) {
                        failures.add(row + ": " + bad + "\n" + prof.stderr);
                    }
                }
                if (!Files.isRegularFile(sketch)) {
                    failures.add(row + ": no sketch written\n" + prof.stderr);
                    continue;
                }
                List<Map<String, Object>> events = sketchEvents(sketch);
                try {
                    assertLockEventsConsistent(events);
                } catch (AssertionError e) {
                    failures.add(row + ": " + e.getMessage());
                }
                if (main.equals("SketchDiffExecutors")) {
                    long enq = events.stream().filter(e -> "EXECUTOR_ENQUEUE".equals(e.get("kind"))
                            && String.valueOf(e.get("resource")).startsWith("SketchDiffExecutors$Task@")).count();
                    if (enq < 7) {
                        failures.add(row + ": expected an enqueue per schedule()/submit() of Task, got " + enq);
                    }
                }
                rows.add(row + " SAME events=" + events.size());
            }
        }
        System.out.println("[sync-sketch-diff] " + String.join(" | ", rows));
        assertEquals(List.of(), failures);
    }

    // ---------------------------------------------------------------------------------------------------------------
    // Helpers
    // ---------------------------------------------------------------------------------------------------------------

    /** Lock events in clock order must describe a real ownership history (per resource: owner + hold count). */
    private static void assertLockEventsConsistent(List<Map<String, Object>> events) {
        Map<String, String> owner = new HashMap<>();
        Map<String, Integer> depth = new HashMap<>();
        for (Map<String, Object> e : events) {
            String kind = String.valueOf(e.get("kind"));
            String res = String.valueOf(e.get("resource"));
            String tid = String.valueOf(e.get("tid"));
            if (res.contains("$ReadLock@")) {
                continue; // shared acquisitions
            }
            if ("LOCK_ACQUIRE".equals(kind)) {
                String o = owner.get(res);
                if (o != null && !o.equals(tid)) {
                    fail("seq " + e.get("seq") + ": " + tid + " acquired " + res + " while " + o + " held it");
                }
                owner.put(res, tid);
                depth.merge(res, 1, Integer::sum);
            } else if ("LOCK_RELEASE".equals(kind)) {
                String o = owner.get(res);
                if (o == null) {
                    // Sampling or an unrecorded acquisition (e.g. read locks shared between threads) is not checked.
                    continue;
                }
                if (!o.equals(tid)) {
                    fail("seq " + e.get("seq") + ": " + tid + " released " + res + " held by " + o);
                }
                int d = depth.merge(res, -1, Integer::sum);
                if (d == 0) {
                    owner.remove(res);
                    depth.remove(res);
                }
            }
        }
    }

    private List<Map<String, Object>> runOrderScenario(Path tmp, String method, String expected, int sampleRate)
            throws Exception {
        Path classes = compile(tmp, Map.of("SketchOrderFixture.java", ORDER_FIXTURE));
        Path out = tmp.resolve("sketch.json");
        startRecorder(out, sampleRate);
        ClassLoader loader = new TransformingLoader(classes, newTransformer(), getClass().getClassLoader());
        Class<?> fixture = Class.forName("SketchOrderFixture", true, loader);
        Method m = fixture.getMethod(method);
        assertEquals(expected, String.valueOf(m.invoke(null)));
        Thread.interrupted();
        RewindSyncSketchRecorder.markFailure("SyncSketchSoundnessTest", null);
        RewindSyncSketchRecorder.flushNow();
        assertTrue(Files.isRegularFile(out), "sketch not written");
        return sketchEvents(out);
    }

    private static void startRecorder(Path out, int sampleRate) {
        RewindSyncSketchRecorder.resetForTests();
        RewindSyncSketchRecorder.configure(out, sampleRate, 64);
        RewindSyncSketchRecorder.start();
    }

    private static RewindSyncSketchTransformer newTransformer() {
        return new RewindSyncSketchTransformer(Collections.<String>emptySet(), "", "");
    }

    @SuppressWarnings("unchecked")
    private static List<Map<String, Object>> sketchEvents(Path sketch) throws IOException {
        Map<String, Object> json = RewindRunner.parseJsonObject(Files.readString(sketch, StandardCharsets.UTF_8));
        List<Map<String, Object>> out = new ArrayList<>();
        for (Object o : (List<Object>) json.get("events")) {
            out.add((Map<String, Object>) o);
        }
        return out;
    }

    /** "KIND tid" for lock events whose resource contains {@code marker}, in clock order. */
    private static List<String> describe(List<Map<String, Object>> events, String marker) {
        return events.stream()
                .filter(e -> String.valueOf(e.get("resource")).contains(marker))
                .filter(e -> String.valueOf(e.get("kind")).startsWith("LOCK_"))
                .map(e -> e.get("kind") + " " + e.get("tid"))
                .collect(Collectors.toList());
    }

    private static String tidOf(String described) {
        return described.substring(described.indexOf(' ') + 1);
    }

    /** "method:hook" for every recorder call in the class. */
    private static List<String> recorderCalls(byte[] classBytes) {
        List<String> calls = new ArrayList<>();
        new ClassReader(classBytes).accept(new ClassVisitor(Opcodes.ASM9) {
            @Override
            public MethodVisitor visitMethod(int access, String name, String desc, String sig, String[] ex) {
                return new MethodVisitor(Opcodes.ASM9) {
                    @Override
                    public void visitMethodInsn(int op, String owner, String n, String d, boolean itf) {
                        if ("dev/rewind/rt/RewindSyncSketchRecorder".equals(owner)) {
                            calls.add(name + ":" + n);
                        }
                    }
                };
            }
        }, 0);
        return calls;
    }

    /** Child-first loader that defines the compiled fixture classes through the sketch transformer. */
    private static final class TransformingLoader extends ClassLoader {
        private final Path dir;
        private final RewindSyncSketchTransformer transformer;

        TransformingLoader(Path dir, RewindSyncSketchTransformer transformer, ClassLoader parent) {
            super(parent);
            this.dir = dir;
            this.transformer = transformer;
        }

        @Override
        protected Class<?> loadClass(String name, boolean resolve) throws ClassNotFoundException {
            synchronized (getClassLoadingLock(name)) {
                Class<?> c = findLoadedClass(name);
                if (c == null) {
                    Path f = dir.resolve(name.replace('.', '/') + ".class");
                    if (!Files.isRegularFile(f)) {
                        return super.loadClass(name, resolve);
                    }
                    try {
                        byte[] b = Files.readAllBytes(f);
                        byte[] t = transformer.transform(this, name.replace('.', '/'), null, null, b);
                        byte[] use = t != null ? t : b;
                        c = defineClass(name, use, 0, use.length);
                    } catch (IOException e) {
                        throw new ClassNotFoundException(name, e);
                    }
                }
                return c;
            }
        }

        @Override
        public URL getResource(String name) {
            Path f = dir.resolve(name);
            if (Files.isRegularFile(f)) {
                try {
                    return f.toUri().toURL();
                } catch (IOException e) {
                    return null;
                }
            }
            return super.getResource(name);
        }

        @Override
        public InputStream getResourceAsStream(String name) {
            Path f = dir.resolve(name);
            if (Files.isRegularFile(f)) {
                try {
                    return Files.newInputStream(f);
                } catch (IOException e) {
                    return null;
                }
            }
            return super.getResourceAsStream(name);
        }
    }

    private static Path compile(Path tmp, Map<String, String> sources) throws IOException {
        Path src = Files.createTempDirectory(tmp, "src-");
        Path out = Files.createTempDirectory(tmp, "classes-");
        List<Path> files = new ArrayList<>();
        for (Map.Entry<String, String> e : new TreeMap<>(sources).entrySet()) {
            Path p = src.resolve(e.getKey());
            Files.writeString(p, e.getValue(), StandardCharsets.UTF_8);
            files.add(p);
        }
        JavaCompiler compiler = ToolProvider.getSystemJavaCompiler();
        assertNotNull(compiler, "JDK JavaCompiler must be available");
        ByteArrayOutputStream err = new ByteArrayOutputStream();
        try (StandardJavaFileManager fm = compiler.getStandardFileManager(null, null, StandardCharsets.UTF_8)) {
            List<String> opts = List.of("--release", "8", "-g", "-nowarn", "-Xlint:-options", "-d", out.toString());
            boolean ok = compiler.getTask(new OutputStreamWriter(err, StandardCharsets.UTF_8), fm, null, opts, null,
                    fm.getJavaFileObjectsFromPaths(files)).call();
            assertTrue(ok, "Compilation failed:\n" + err.toString(StandardCharsets.UTF_8));
        }
        return out;
    }

    private static Set<String> jarEntries(Path jar) throws IOException {
        Set<String> names = new HashSet<>();
        try (JarFile jf = new JarFile(jar.toFile())) {
            jf.stream().forEach(e -> names.add(e.getName()));
        }
        return names;
    }

    private static Path requireShadowAgentJar() {
        for (String d : new String[]{"build/libs", "rewind-agent/build/libs", "java/rewind-agent/build/libs"}) {
            Path p = Path.of(d, "rewind-agent-all.jar");
            if (Files.isRegularFile(p)) {
                return p.toAbsolutePath();
            }
        }
        fail("Expected rewind-agent-all.jar in build/libs");
        return null;
    }

    private static final class Child {
        final int exit;
        final String stdout;
        final String stderr;

        Child(int exit, String stdout, String stderr) {
            this.exit = exit;
            this.stdout = stdout;
            this.stderr = stderr;
        }
    }

    private static Child exec(Path dir, List<String> cmd) throws Exception {
        Path out = Files.createTempFile(dir, "out-", ".txt");
        Path err = Files.createTempFile(dir, "err-", ".txt");
        ProcessBuilder pb = new ProcessBuilder(cmd).directory(dir.toFile());
        pb.redirectOutput(out.toFile());
        pb.redirectError(err.toFile());
        Process p = pb.start();
        if (!p.waitFor(120, TimeUnit.SECONDS)) {
            p.destroyForcibly();
            p.waitFor(10, TimeUnit.SECONDS);
            fail("timed out: " + String.join(" ", cmd) + "\n" + Files.readString(err));
        }
        return new Child(p.exitValue(), Files.readString(out), Files.readString(err));
    }

    private static List<String> skLines(String stdout) {
        return stdout.lines().filter(l -> l.startsWith("SK ")).collect(Collectors.toList());
    }

    /**
     * One JDK per major: the running JVM, {@code REWIND_TEST_JDK_HOMES}, then the usual install locations (majors
     * 8..25 only, the range the agent supports); {@code SEMDIFF_JDKS=8,17} narrows the set like the semdiff harness.
     */
    private static Map<Integer, Path> discoverJdks() {
        List<Path> homes = new ArrayList<>();
        homes.add(Path.of(System.getProperty("java.home")));
        String extra = System.getenv("REWIND_TEST_JDK_HOMES");
        if (extra != null) {
            for (String s : extra.split(File.pathSeparator)) {
                if (!s.isBlank()) {
                    homes.add(Path.of(s.trim()));
                    homes.add(Path.of(s.trim(), "Contents", "Home"));
                }
            }
        }
        List<Path> parents = new ArrayList<>(List.of(Path.of("/Library/Java/JavaVirtualMachines"), Path.of("/usr/lib/jvm")));
        String userHome = System.getProperty("user.home");
        if (userHome != null) {
            parents.add(Path.of(userHome, "Library", "Java", "JavaVirtualMachines"));
            parents.add(Path.of(userHome, ".rewind", "toolchains"));
        }
        for (Path parent : parents) {
            if (!Files.isDirectory(parent)) {
                continue;
            }
            try (Stream<Path> s = Files.list(parent)) {
                for (Path child : s.sorted().collect(Collectors.toList())) {
                    homes.add(child);
                    homes.add(child.resolve("Contents").resolve("Home"));
                }
            } catch (IOException ignored) {
            }
        }
        Set<Integer> only = new HashSet<>();
        String filter = System.getenv("SEMDIFF_JDKS");
        if (filter != null) {
            for (String s : filter.split(",")) {
                if (!s.isBlank()) {
                    only.add(Integer.parseInt(s.trim()));
                }
            }
        }
        Map<Integer, Path> byMajor = new LinkedHashMap<>();
        for (Path home : homes) {
            Path java = home.resolve("bin").resolve("java");
            if (!Files.isExecutable(java)) {
                continue;
            }
            int major = releaseMajor(home);
            if (major < 8 || major > 25 || byMajor.containsKey(major) || (!only.isEmpty() && !only.contains(major))) {
                continue;
            }
            try {
                Process p = new ProcessBuilder(java.toString(), "-version").redirectErrorStream(true).start();
                p.getInputStream().readAllBytes();
                if (!p.waitFor(30, TimeUnit.SECONDS) || p.exitValue() != 0) {
                    p.destroyForcibly();
                    continue;
                }
            } catch (Exception e) {
                continue;
            }
            byMajor.put(major, home.toAbsolutePath());
        }
        return new TreeMap<>(byMajor);
    }

    private static int releaseMajor(Path home) {
        Path release = home.resolve("release");
        if (!Files.isRegularFile(release)) {
            return -1;
        }
        try {
            for (String line : Files.readAllLines(release, StandardCharsets.UTF_8)) {
                if (line.startsWith("JAVA_VERSION=")) {
                    String v = line.substring("JAVA_VERSION=".length()).replace("\"", "").trim();
                    if (v.startsWith("1.")) {
                        v = v.substring(2);
                    }
                    int end = 0;
                    while (end < v.length() && Character.isDigit(v.charAt(end))) {
                        end++;
                    }
                    return end == 0 ? -1 : Integer.parseInt(v.substring(0, end));
                }
            }
        } catch (IOException | RuntimeException ignored) {
        }
        return -1;
    }
}
