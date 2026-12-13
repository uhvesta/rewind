package dev.rewind.rt;

import org.junit.jupiter.api.Assumptions;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import javax.tools.JavaCompiler;
import javax.tools.StandardJavaFileManager;
import javax.tools.ToolProvider;
import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStreamWriter;
import java.lang.reflect.Method;
import java.lang.reflect.Modifier;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.time.Duration;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.TreeMap;
import java.util.concurrent.Callable;
import java.util.concurrent.CancellationException;
import java.util.concurrent.ForkJoinPool;
import java.util.concurrent.ForkJoinTask;
import java.util.concurrent.Future;
import java.util.concurrent.ScheduledFuture;
import java.util.concurrent.TimeUnit;
import java.util.stream.Stream;

import static org.junit.jupiter.api.Assertions.*;

/**
 * A1:MR-01. {@link RewindForkJoinPool} replaces every {@code ForkJoinPool} the transformer sees, so
 * any public ForkJoinPool method it inherits without overriding runs the JDK implementation on the
 * real pool: real worker threads, the JDK 25 DelayScheduler thread, wall-clock delays, and lifecycle
 * state the cooperative delegate never sees. The guard below fails when the JDK running it (and every
 * installed JDK >= 19, checked in subprocesses) has a public ForkJoinPool method that
 * RewindForkJoinPool neither overrides nor lists as inherit-safe; the session tests pin the
 * cooperative behaviour of the methods added in JDK 19-25.
 */
class ForkJoinPoolApiSurfaceTest {

    /**
     * Public ForkJoinPool methods RewindForkJoinPool may inherit, with why. Anything that submits,
     * schedules, waits or changes lifecycle must be overridden instead.
     */
    static final Map<String, String> INHERIT_SAFE = new LinkedHashMap<>();

    static {
        String stats = "read-only statistic of the real pool (idle under a session); does not run or queue work";
        for (String sig : new String[] {
                "getActiveThreadCount()", "getRunningThreadCount()", "getQueuedTaskCount()", "getStealCount()",
                "isQuiescent()", "getAsyncMode()", "getFactory()", "getUncaughtExceptionHandler()", "toString()"}) {
            INHERIT_SAFE.put(sig, stats);
        }
        // Known gap, kept visible here rather than hidden: under a session the real pool is always
        // quiescent, so this returns at once instead of waiting for the cooperative delegate.
        INHERIT_SAFE.put("awaitQuiescence(long,java.util.concurrent.TimeUnit)",
                "KNOWN GAP (pre-JDK 19 API): does not wait for the cooperative delegate; runs no work itself");
    }

    static String signature(Method m) {
        StringBuilder sb = new StringBuilder(m.getName()).append('(');
        Class<?>[] p = m.getParameterTypes();
        for (int i = 0; i < p.length; i++) {
            if (i > 0) {
                sb.append(',');
            }
            sb.append(p[i].getName());
        }
        return sb.append(')').toString();
    }

    /** Public, overridable ForkJoinPool methods that RewindForkJoinPool neither declares nor allow-lists. */
    static List<String> uncoveredMethods() {
        Set<String> out = new java.util.TreeSet<>();
        for (Method m : ForkJoinPool.class.getMethods()) {
            int mod = m.getModifiers();
            if (m.getDeclaringClass() == Object.class || Modifier.isStatic(mod) || Modifier.isFinal(mod)
                    || m.isBridge() || m.isSynthetic()) {
                continue;
            }
            String sig = signature(m);
            if (INHERIT_SAFE.containsKey(sig)) {
                continue;
            }
            Method mine;
            try {
                mine = RewindForkJoinPool.class.getDeclaredMethod(m.getName(), m.getParameterTypes());
            } catch (NoSuchMethodException e) {
                out.add(sig + " [declared by " + m.getDeclaringClass().getName() + "]");
                continue;
            }
            if (!m.getReturnType().isAssignableFrom(mine.getReturnType()) || !Modifier.isPublic(mine.getModifiers())) {
                out.add(sig + " [declared but does not override: " + mine + "]");
            }
        }
        return new ArrayList<>(out);
    }

    private static String failureMessage(List<String> uncovered) {
        return "java.util.concurrent.ForkJoinPool on Java " + System.getProperty("java.version")
                + " has public methods that dev.rewind.rt.RewindForkJoinPool (src/main/java9) inherits without"
                + " overriding, so they would run the real JDK pool (real threads/time) under a rewind session."
                + " Override each with the exact JDK signature (no @Override if the method is newer than"
                + " --release 9) and route it through RewindForkJoinPoolSupport/RewindForkJoinPoolJdkApi, or, if"
                + " it is a pure read-only query, add it to ForkJoinPoolApiSurfaceTest.INHERIT_SAFE: " + uncovered;
    }

    /** Subprocess entry point: runs the guard on whatever JDK launches it. */
    public static void main(String[] args) {
        // The 10-argument constructor exists only in the java9 variant: make sure that is what we check.
        boolean java9Variant = Arrays.stream(RewindForkJoinPool.class.getConstructors())
                .anyMatch(c -> c.getParameterCount() == 10);
        List<String> uncovered = uncoveredMethods();
        if (!java9Variant) {
            System.out.println("GUARD-FAIL loaded the Java 8 RewindForkJoinPool variant");
            System.exit(2);
        }
        if (!uncovered.isEmpty()) {
            System.out.println("GUARD-FAIL " + failureMessage(uncovered));
            System.exit(1);
        }
        System.out.println("GUARD-OK " + System.getProperty("java.version"));
    }

    @Test
    void rewindForkJoinPoolOverridesEveryWorkSubmittingMethodOfThisJdk() {
        List<String> uncovered = uncoveredMethods();
        assertTrue(uncovered.isEmpty(), failureMessage(uncovered));
    }

    @Test
    void rewindForkJoinPoolOverridesEveryWorkSubmittingMethodOfEveryInstalledJdk19Plus() throws Exception {
        Map<Integer, Path> jdks = discoverJdks(19);
        Assumptions.assumeFalse(jdks.isEmpty(), "no JDK >= 19 installed besides the test JVM; guard ran in-process only");
        String cp = System.getProperty("java.class.path");
        for (Map.Entry<Integer, Path> e : jdks.entrySet()) {
            ProcResult r = run(Arrays.asList(e.getValue().toString(), "-Xshare:auto", "-cp", cp,
                    ForkJoinPoolApiSurfaceTest.class.getName()), null);
            assertEquals(0, r.exit, "JDK " + e.getKey() + " (" + e.getValue() + "):\n" + r.output);
            assertTrue(r.output.contains("GUARD-OK"), "JDK " + e.getKey() + ":\n" + r.output);
        }
    }

    // ---- in-process session tests of the cooperative paths (callable directly on any JDK) ----

    private interface Body {
        void run() throws Throwable;
    }

    private static RewindScheduler.SessionResult runSession(Path dir, String name, long seed, Body body)
            throws IOException {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve(name);
        cfg.seed = seed;
        cfg.strategy = RewindScheduler.Strategy.PCT;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            body.run();
        } catch (Throwable t) {
            err = t;
        }
        return sched.endSession(err);
    }

    private static String describe(RewindScheduler.SessionResult res) {
        return res.status + (res.failure != null ? (": " + res.failure.kind + " " + res.failure.message) : "");
    }

    private static boolean managed(Thread t) {
        return t instanceof RewindThread;
    }

    @Test
    void jdk25DelayedTaskApisRunOnManagedWorkersAndVirtualTime(@TempDir Path dir) {
        List<String> hashes = new ArrayList<>();
        for (int attempt = 0; attempt < 2; attempt++) {
            final List<String> seen = Collections.synchronizedList(new ArrayList<>());
            final List<Long> ticksMs = Collections.synchronizedList(new ArrayList<>());
            final String name = "fjp-sched-" + attempt;
            RewindScheduler.SessionResult res = assertTimeoutPreemptively(Duration.ofSeconds(60), () ->
                    runSession(dir, name, 3L, () -> {
                        RewindForkJoinPool pool = new RewindForkJoinPool(2);
                        long t0 = RewindHooks.nanoTime();
                        ScheduledFuture<Thread> one = pool.schedule((Callable<Thread>) Thread::currentThread,
                                3, TimeUnit.SECONDS);
                        assertTrue(managed(one.get()), "schedule(Callable) ran on " + one.get());
                        assertTrue(RewindHooks.nanoTime() - t0 >= TimeUnit.SECONDS.toNanos(3),
                                "virtual delay not applied");
                        assertEquals(0L, pool.getDelayedTaskCount());

                        Thread[] ranOn = new Thread[1];
                        pool.schedule(() -> ranOn[0] = Thread.currentThread(), 1, TimeUnit.SECONDS).get();
                        assertTrue(managed(ranOn[0]), "schedule(Runnable) ran on " + ranOn[0]);

                        RewindCountDownLatch ticks = new RewindCountDownLatch(3);
                        ScheduledFuture<?> rate = pool.scheduleAtFixedRate(() -> {
                            ticksMs.add(RewindHooks.nanoTime() / 1_000_000L);
                            ticks.countDown();
                        }, 100, 100, TimeUnit.MILLISECONDS);
                        ticks.await();
                        rate.cancel(false);
                        RewindCountDownLatch ticks2 = new RewindCountDownLatch(2);
                        ScheduledFuture<?> fixed = pool.scheduleWithFixedDelay(ticks2::countDown, 100, 100,
                                TimeUnit.MILLISECONDS);
                        ticks2.await();
                        fixed.cancel(false);
                        assertThrows(IllegalArgumentException.class,
                                () -> pool.scheduleAtFixedRate(() -> { }, 0, 0, TimeUnit.SECONDS));

                        ScheduledFuture<?> late = pool.schedule(() -> seen.add("late-ran"), 1, TimeUnit.HOURS);
                        ScheduledFuture<?> soon = pool.schedule(() -> seen.add("soon-ran"), 1, TimeUnit.SECONDS);
                        assertEquals(2L, pool.getDelayedTaskCount());
                        pool.cancelDelayedTasksOnShutdown();
                        pool.shutdown();
                        assertTrue(late.isCancelled(), "delayed task survived cancelDelayedTasksOnShutdown");
                        assertTrue(soon.isCancelled(), "delayed task survived cancelDelayedTasksOnShutdown");
                        assertTrue(pool.awaitTermination(1, TimeUnit.MINUTES));
                        assertTrue(pool.isTerminated());
                        assertThrows(java.util.concurrent.RejectedExecutionException.class,
                                () -> pool.schedule(() -> { }, 1, TimeUnit.SECONDS));

                        // Default policy (as in the JDK): one-shot delayed tasks still run after shutdown.
                        RewindForkJoinPool keep = new RewindForkJoinPool(1);
                        ScheduledFuture<String> kept = keep.schedule(() -> "kept", 2, TimeUnit.SECONDS);
                        keep.close();
                        assertEquals("kept", kept.get());
                        assertTrue(keep.isTerminated());
                    }));
            assertEquals("pass", res.status, describe(res));
            assertEquals(0, res.unmanagedThreadsObserved, "unmanaged threads: " + res.unmanagedThreadNames);
            assertEquals(3, ticksMs.size(), "fixed-rate ticks: " + ticksMs);
            for (int i = 1; i < ticksMs.size(); i++) {
                long gap = ticksMs.get(i) - ticksMs.get(i - 1);
                assertTrue(gap >= 100L && gap < 200L, "fixed-rate ticks not 100 virtual ms apart: " + ticksMs);
            }
            assertFalse(seen.contains("late-ran") || seen.contains("soon-ran"), seen.toString());
            hashes.add(res.eventHash);
        }
        assertEquals(hashes.get(0), hashes.get(1), "same seed must give the same eventHash");
    }

    @Test
    void submitWithTimeoutFiresOnVirtualTimeEvenWhenEveryWorkerIsBusy(@TempDir Path dir) {
        RewindScheduler.SessionResult res = assertTimeoutPreemptively(Duration.ofSeconds(60), () ->
                runSession(dir, "fjp-timeout", 5L, () -> {
                    RewindForkJoinPool pool = new RewindForkJoinPool(1);
                    RewindCountDownLatch never = new RewindCountDownLatch(1);
                    Thread[] bodyOn = new Thread[1];
                    Callable<String> blocked = () -> {
                        bodyOn[0] = Thread.currentThread();
                        never.await();
                        return "body";
                    };
                    long t0 = RewindHooks.nanoTime();
                    ForkJoinTask<String> timed = pool.submitWithTimeout(blocked, 2, TimeUnit.SECONDS,
                            t -> t.complete("timed-out"));
                    assertEquals("timed-out", RewindHooks.forkJoinTaskJoin(timed));
                    assertTrue(RewindHooks.nanoTime() - t0 >= TimeUnit.SECONDS.toNanos(2));
                    assertTrue(managed(bodyOn[0]), "body ran on " + bodyOn[0]);

                    ForkJoinTask<String> cancelled = pool.submitWithTimeout(blocked, 2, TimeUnit.SECONDS, null);
                    assertThrows(CancellationException.class, () -> RewindHooks.forkJoinTaskJoin(cancelled));
                    assertTrue(cancelled.isCancelled());

                    // Completes before its timeout: the timeout is withdrawn, no virtual hour passes.
                    long t1 = RewindHooks.nanoTime();
                    ForkJoinTask<String> quick = pool.submitWithTimeout(() -> "quick", 1, TimeUnit.HOURS, null);
                    assertEquals("quick", RewindHooks.forkJoinTaskJoin(quick));
                    never.countDown();
                    pool.close();
                    assertTrue(pool.isTerminated());
                    assertTrue(RewindHooks.nanoTime() - t1 < TimeUnit.MINUTES.toNanos(1),
                            "completed task's timeout still advanced virtual time");
                }));
        assertEquals("pass", res.status, describe(res));
        assertEquals(0, res.unmanagedThreadsObserved, "unmanaged threads: " + res.unmanagedThreadNames);
    }

    @Test
    void jdk19To22SubmissionAndLifecycleApisUseTheDelegate(@TempDir Path dir) {
        RewindScheduler.SessionResult res = assertTimeoutPreemptively(Duration.ofSeconds(60), () ->
                runSession(dir, "fjp-19-22", 9L, () -> {
                    RewindForkJoinPool pool = new RewindForkJoinPool(2);
                    Thread[] on = new Thread[2];
                    ForkJoinTask<Integer> a = pool.externalSubmit(ForkJoinTask.adapt(() -> {
                        on[0] = Thread.currentThread();
                        return 1;
                    }));
                    ForkJoinTask<Integer> b = pool.lazySubmit(ForkJoinTask.adapt(() -> {
                        on[1] = Thread.currentThread();
                        return 2;
                    }));
                    assertEquals(3, RewindHooks.forkJoinTaskJoin(a) + RewindHooks.forkJoinTaskJoin(b));
                    assertTrue(managed(on[0]) && managed(on[1]), Arrays.toString(on));
                    List<Callable<Integer>> work = Arrays.asList(() -> 10, () -> { throw new IllegalStateException("x"); });
                    List<Future<Integer>> fs = pool.invokeAllUninterruptibly(work);
                    assertTrue(fs.get(0).isDone() && fs.get(1).isDone());
                    assertEquals(10, (int) RewindHooks.forkJoinTaskJoin((ForkJoinTask<Integer>) fs.get(0)));
                    assertTrue(((ForkJoinTask<?>) fs.get(1)).isCompletedAbnormally());
                    UnsupportedOperationException uoe = assertThrows(UnsupportedOperationException.class,
                            () -> pool.setParallelism(4));
                    assertTrue(uoe.getMessage().contains("setParallelism"), uoe.getMessage());
                    pool.close();
                    assertTrue(pool.isShutdown() && pool.isTerminated());
                }));
        assertEquals("pass", res.status, describe(res));
        assertEquals(0, res.unmanagedThreadsObserved, "unmanaged threads: " + res.unmanagedThreadNames);
    }

    // ---- JDK 25 end to end: transformed user code calling the JDK 25 API under the agent ----

    static final String JDK25_TARGET = String.join("\n",
            "package fjp25;",
            "import java.lang.reflect.Method;",
            "import java.util.ArrayList;",
            "import java.util.List;",
            "import java.util.concurrent.*;",
            "import java.util.function.Consumer;",
            "public class Jdk25FjpTarget {",
            "    static final List<String> problems = new ArrayList<>();",
            "    static void check(boolean ok, String what) {",
            "        System.out.println((ok ? \"FJP25-OK \" : \"FJP25-BAD \") + what);",
            "        if (!ok) problems.add(what);",
            "    }",
            "    static String who() { Thread t = Thread.currentThread(); return t.getClass().getName() + \"/\" + t.getName(); }",
            "    static boolean managed(String who) { return who != null && who.startsWith(\"dev.rewind.rt.RewindThread/\"); }",
            "    public static void main(String[] args) throws Exception {",
            "        ForkJoinPool pool = new ForkJoinPool(2);",
            "        check(pool.getClass().getName().equals(\"dev.rewind.rt.RewindForkJoinPool\"), \"pool class \" + pool.getClass().getName());",
            "        ScheduledExecutorService ses = (ScheduledExecutorService) (Object) pool;",
            "        long t0 = System.nanoTime();",
            "        ScheduledFuture<String> one = ses.schedule((Callable<String>) Jdk25FjpTarget::who, 3, TimeUnit.SECONDS);",
            "        String w1 = one.get();",
            "        long dt = System.nanoTime() - t0;",
            "        check(managed(w1), \"schedule(Callable) ran on \" + w1);",
            "        check(dt >= TimeUnit.SECONDS.toNanos(3), \"schedule(Callable) virtual delay dtNs=\" + dt);",
            "        String[] ranOn = new String[1];",
            "        ses.schedule(() -> { ranOn[0] = who(); }, 1, TimeUnit.SECONDS).get();",
            "        check(managed(ranOn[0]), \"schedule(Runnable) ran on \" + ranOn[0]);",
            "        CountDownLatch ticks = new CountDownLatch(3);",
            "        String[] tickOn = new String[1];",
            "        ScheduledFuture<?> rate = ses.scheduleAtFixedRate(() -> { tickOn[0] = who(); ticks.countDown(); }, 100, 100, TimeUnit.MILLISECONDS);",
            "        ticks.await();",
            "        rate.cancel(false);",
            "        check(managed(tickOn[0]), \"scheduleAtFixedRate ran on \" + tickOn[0]);",
            "        CountDownLatch ticks2 = new CountDownLatch(2);",
            "        ScheduledFuture<?> fixed = ses.scheduleWithFixedDelay(ticks2::countDown, 100, 100, TimeUnit.MILLISECONDS);",
            "        ticks2.await();",
            "        fixed.cancel(false);",
            "        check(fixed.isCancelled(), \"scheduleWithFixedDelay cancelled\");",
            "        Method swt = ForkJoinPool.class.getMethod(\"submitWithTimeout\", Callable.class, long.class, TimeUnit.class, Consumer.class);",
            "        CountDownLatch never = new CountDownLatch(1);",
            "        String[] bodyOn = new String[1];",
            "        Callable<String> blocked = () -> { bodyOn[0] = who(); never.await(); return \"body\"; };",
            "        Consumer<ForkJoinTask<String>> onTimeout = t -> t.complete(\"timed-out\");",
            "        @SuppressWarnings(\"unchecked\")",
            "        ForkJoinTask<String> timed = (ForkJoinTask<String>) swt.invoke(pool, blocked, 2L, TimeUnit.SECONDS, onTimeout);",
            "        String timedResult = timed.get();",
            "        check(\"timed-out\".equals(timedResult), \"submitWithTimeout(action) result=\" + timedResult);",
            "        check(managed(bodyOn[0]), \"submitWithTimeout body ran on \" + bodyOn[0]);",
            "        @SuppressWarnings(\"unchecked\")",
            "        ForkJoinTask<String> cancelled = (ForkJoinTask<String>) swt.invoke(pool, blocked, 2L, TimeUnit.SECONDS, null);",
            "        try { cancelled.get(); } catch (CancellationException expected) { }",
            "        check(cancelled.isCancelled(), \"submitWithTimeout(null action) cancelled on timeout\");",
            "        never.countDown();",
            "        ScheduledFuture<?> late = ses.schedule(() -> { }, 1, TimeUnit.HOURS);",
            "        long delayed = (Long) ForkJoinPool.class.getMethod(\"getDelayedTaskCount\").invoke(pool);",
            "        check(delayed == 1L, \"getDelayedTaskCount=\" + delayed);",
            "        ForkJoinPool.class.getMethod(\"cancelDelayedTasksOnShutdown\").invoke(pool);",
            "        pool.shutdown();",
            "        boolean term = pool.awaitTermination(1, TimeUnit.MINUTES);",
            "        check(late.isCancelled(), \"cancelDelayedTasksOnShutdown cancelled delayed task\");",
            "        check(term && pool.isTerminated(), \"terminated after shutdown term=\" + term);",
            "        if (!problems.isEmpty()) throw new AssertionError(\"JDK 25 ForkJoinPool API escaped rewind: \" + problems);",
            "        System.out.println(\"FJP25-ALL-OK\");",
            "    }",
            "}",
            "");

    @Test
    void jdk25ForkJoinPoolScheduleAndSubmitWithTimeoutStayManagedUnderTheAgent(@TempDir Path dir) throws Exception {
        Map<Integer, Path> jdks = discoverJdks(25);
        Assumptions.assumeFalse(jdks.isEmpty(),
                "SKIPPED: no JDK >= 25 found (java.home, /Library/Java/JavaVirtualMachines, ~/.gradle/jdks,"
                        + " ~/.rewind/toolchains); the JDK 25 ForkJoinPool regression needs one");
        Path agentJar = locateShadowAgentJar();
        Assumptions.assumeTrue(agentJar != null, "SKIPPED: rewind-agent-all.jar not built");
        Path classes = dir.resolve("classes");
        compile(classes, "fjp25/Jdk25FjpTarget.java", JDK25_TARGET);
        for (Map.Entry<Integer, Path> e : jdks.entrySet()) {
            Path runDir = dir.resolve("run-" + e.getKey());
            Files.createDirectories(runDir);
            Path cfg = dir.resolve("cfg-" + e.getKey() + ".json");
            Files.write(cfg, ("{\"runId\":\"fjp25-" + e.getKey() + "\",\"runDir\":\""
                    + runDir.toAbsolutePath().toString().replace("\\", "\\\\").replace("\"", "\\\"")
                    + "\",\"mode\":\"run\",\"strategy\":\"pct\",\"seed\":1,"
                    + "\"target\":\"fjp25.Jdk25FjpTarget\",\"targetKind\":\"main\"}")
                    .getBytes(StandardCharsets.UTF_8));
            ProcResult r = run(Arrays.asList(e.getValue().toString(), "-XX:+UseSerialGC", "-XX:-UsePerfData",
                    "-javaagent:" + agentJar, "-cp", classes.toString(), "dev.rewind.agent.RewindRunner",
                    "--config", cfg.toString()), dir.resolve("home-" + e.getKey()));
            String ctx = "JDK " + e.getKey() + " (" + e.getValue() + "):\n" + r.output;
            assertFalse(r.output.contains("FJP25-BAD"), ctx);
            assertTrue(r.output.contains("FJP25-ALL-OK"), ctx);
            assertEquals(0, r.exit, ctx);
            String result = new String(Files.readAllBytes(runDir.resolve(".worker_result.json")), StandardCharsets.UTF_8);
            assertTrue(result.contains("\"status\":\"pass\""), ctx + "\n" + result);
        }
    }

    // ---- helpers ----

    static final class ProcResult {
        final int exit;
        final String output;

        ProcResult(int exit, String output) {
            this.exit = exit;
            this.output = output;
        }
    }

    private static ProcResult run(List<String> cmd, Path rewindHome) throws Exception {
        ProcessBuilder pb = new ProcessBuilder(cmd);
        pb.redirectErrorStream(true);
        if (rewindHome != null) {
            pb.environment().put("REWIND_HOME", rewindHome.toAbsolutePath().toString());
        }
        Process p = pb.start();
        byte[] out;
        try (InputStream is = p.getInputStream()) {
            out = is.readAllBytes();
        }
        if (!p.waitFor(120, TimeUnit.SECONDS)) {
            p.destroyForcibly();
            fail("subprocess timed out: " + cmd + "\n" + new String(out, StandardCharsets.UTF_8));
        }
        return new ProcResult(p.exitValue(), new String(out, StandardCharsets.UTF_8));
    }

    private static void compile(Path classesDir, String rel, String source) throws IOException {
        Path src = classesDir.resolveSibling("src").resolve(rel);
        Files.createDirectories(src.getParent());
        Files.createDirectories(classesDir);
        Files.write(src, source.getBytes(StandardCharsets.UTF_8));
        JavaCompiler compiler = ToolProvider.getSystemJavaCompiler();
        assertNotNull(compiler, "JDK JavaCompiler must be available");
        ByteArrayOutputStream err = new ByteArrayOutputStream();
        try (StandardJavaFileManager fm = compiler.getStandardFileManager(null, null, StandardCharsets.UTF_8)) {
            boolean ok = compiler.getTask(new OutputStreamWriter(err, StandardCharsets.UTF_8), fm, null,
                    Arrays.asList("--release", "11", "-d", classesDir.toString()), null,
                    fm.getJavaFileObjectsFromPaths(Collections.singletonList(src))).call();
            assertTrue(ok, "fixture compilation failed:\n" + err.toString(StandardCharsets.UTF_8));
        }
    }

    private static Path locateShadowAgentJar() {
        for (String d : new String[] {"build/libs", "rewind-agent/build/libs", "java/rewind-agent/build/libs"}) {
            Path p = Path.of(d, "rewind-agent-all.jar");
            if (Files.isRegularFile(p)) {
                return p.toAbsolutePath();
            }
        }
        return null;
    }

    /** Installed JDKs with feature version >= {@code minMajor}, one per major, read from JAVA_HOME/release. */
    static Map<Integer, Path> discoverJdks(int minMajor) {
        Set<Path> homes = new LinkedHashSet<>();
        homes.add(Path.of(System.getProperty("java.home")));
        String userHome = System.getProperty("user.home", "");
        for (Path root : new Path[] {
                Path.of("/Library/Java/JavaVirtualMachines"), Path.of("/usr/lib/jvm"),
                Path.of(userHome, ".gradle", "jdks"), Path.of(userHome, ".rewind", "toolchains")}) {
            if (!Files.isDirectory(root)) {
                continue;
            }
            try (Stream<Path> s = Files.list(root)) {
                for (Path p : (Iterable<Path>) s.sorted()::iterator) {
                    homes.add(p);
                    homes.add(p.resolve("Contents/Home"));
                    if (Files.isDirectory(p)) {
                        try (Stream<Path> sub = Files.list(p)) {
                            for (Path c : (Iterable<Path>) sub.sorted()::iterator) {
                                homes.add(c);
                                homes.add(c.resolve("Contents/Home"));
                            }
                        } catch (IOException ignored) {
                        }
                    }
                }
            } catch (IOException ignored) {
            }
        }
        Map<Integer, Path> byMajor = new TreeMap<>();
        for (Path home : homes) {
            Path java = home.resolve("bin").resolve(File.separatorChar == '\\' ? "java.exe" : "java");
            Path release = home.resolve("release");
            if (!Files.isExecutable(java) || !Files.isRegularFile(release)) {
                continue;
            }
            int major = -1;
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
                        major = end == 0 ? -1 : Integer.parseInt(v.substring(0, end));
                    }
                }
            } catch (IOException | NumberFormatException ignored) {
            }
            if (major >= minMajor && !byMajor.containsKey(major)) {
                byMajor.put(major, java);
            }
        }
        return byMajor;
    }
}
