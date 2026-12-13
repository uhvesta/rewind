package dev.rewind.rt;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import java.nio.file.Path;
import java.time.Duration;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.ForkJoinTask;
import java.util.concurrent.RecursiveTask;

import static org.junit.jupiter.api.Assertions.*;

/**
 * Semantics of modelled JDK concurrency primitives against real-JDK ground truth
 * (ForkJoin join helping/compensation, hierarchical Phaser, scheduled-executor shutdown,
 * thread-per-task executors). Tests call the RewindHooks entry points the bytecode
 * transformer would emit for user code.
 */
class PrimitiveSemanticsRtTest {

    // ---- A2:CON-01: ForkJoin join helping and compensation ----

    /** fork-left / compute-right / join-left over [lo,hi), leaf size 1 (depth log2(n)). */
    static final class HookSum extends RecursiveTask<Long> {
        final int lo;
        final int hi;
        final boolean forkBoth;

        HookSum(int lo, int hi, boolean forkBoth) {
            this.lo = lo;
            this.hi = hi;
            this.forkBoth = forkBoth;
        }

        @Override
        protected Long compute() {
            if (hi - lo <= 1) {
                return (long) lo;
            }
            int mid = (lo + hi) >>> 1;
            HookSum left = new HookSum(lo, mid, forkBoth);
            HookSum right = new HookSum(mid, hi, forkBoth);
            RewindHooks.forkJoinTaskFork(left);
            if (forkBoth) {
                RewindHooks.forkJoinTaskFork(right);
                long r = RewindHooks.forkJoinTaskJoin(right, "PrimitiveSemanticsRtTest.java", 1);
                return r + RewindHooks.forkJoinTaskJoin(left, "PrimitiveSemanticsRtTest.java", 2);
            }
            long r = right.compute();
            return r + RewindHooks.forkJoinTaskJoin(left, "PrimitiveSemanticsRtTest.java", 3);
        }
    }

    private static RewindScheduler.SessionConfig cfg(Path dir, String name, long seed, RewindScheduler.Strategy s) {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve(name);
        cfg.seed = seed;
        cfg.strategy = s;
        return cfg;
    }

    private interface Body {
        void run() throws Throwable;
    }

    private static RewindScheduler.SessionResult runSession(RewindScheduler.SessionConfig cfg, Body body)
            throws java.io.IOException {
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            body.run();
        } catch (Throwable t) {
            err = t;
        }
        return sched.endSession(err);
    }

    /**
     * Body of the deep fork/join session. Run and replay must execute the same code: event locations
     * include the caller's source line, so a copy of the body at other lines changes the eventHash.
     */
    private static void deepForkJoin(long[] out) {
        RewindForkJoinPool pool = new RewindForkJoinPool(2);
        out[0] = pool.invoke(new HookSum(0, 64, true));
        out[1] = pool.invoke(new HookSum(0, 64, false));
        pool.shutdown();
    }

    /** First differing line of two events.jsonl files, for diagnosing a replay mismatch. */
    private static String firstDivergence(Path run, Path replay) {
        try {
            List<String> a = java.nio.file.Files.readAllLines(run);
            List<String> b = java.nio.file.Files.readAllLines(replay);
            int n = Math.min(a.size(), b.size());
            for (int i = 0; i < n; i++) {
                if (!a.get(i).equals(b.get(i))) {
                    StringBuilder sb = new StringBuilder("first divergence at line " + (i + 1) + " of " + a.size()
                            + "/" + b.size() + ":");
                    for (int j = Math.max(0, i - 3); j <= i; j++) {
                        sb.append("\n run[").append(j + 1).append("] ").append(clip(a.get(j)));
                    }
                    sb.append("\n rep[").append(i + 1).append("] ").append(clip(b.get(i)));
                    if (i + 1 < b.size()) {
                        sb.append("\n rep[").append(i + 2).append("] ").append(clip(b.get(i + 1)));
                    }
                    return sb.toString();
                }
            }
            return "no differing line; lengths " + a.size() + "/" + b.size();
        } catch (java.io.IOException | RuntimeException e) {
            return "events unreadable: " + e;
        }
    }

    private static String clip(String line) {
        return line.length() > 400 ? line.substring(0, 400) + "..." : line;
    }

    private static String describe(RewindScheduler.SessionResult res) {
        return res.status + (res.failure != null ? (": " + res.failure.kind + " " + res.failure.message) : "");
    }

    @Test
    void forkJoinPoolOfOneJoinsItsOwnForkedChild(@TempDir Path dir) {
        // Audit scenario: the only worker forks a child and joins it. Real ForkJoinPool runs the
        // child in the joiner (tryUnpush); before the fix the worker waited for a queued child
        // that no worker could run (fabricated deadlock).
        for (RewindScheduler.Strategy s : new RewindScheduler.Strategy[] {
                RewindScheduler.Strategy.PCT, RewindScheduler.Strategy.RANDOM}) {
            for (long seed = 0; seed < 5; seed++) {
                final long[] out = new long[1];
                final RewindScheduler.SessionConfig c = cfg(dir, "fj1-" + s + "-" + seed, seed, s);
                RewindScheduler.SessionResult res = assertTimeoutPreemptively(Duration.ofSeconds(60), () ->
                        runSession(c, () -> {
                            RewindForkJoinPool pool = new RewindForkJoinPool(1);
                            out[0] = pool.invoke(new RecursiveTask<Long>() {
                                @Override
                                protected Long compute() {
                                    RecursiveTask<Long> child = new RecursiveTask<Long>() {
                                        @Override
                                        protected Long compute() {
                                            return 41L;
                                        }
                                    };
                                    RewindHooks.forkJoinTaskFork(child);
                                    return RewindHooks.forkJoinTaskJoin(child, "PrimitiveSemanticsRtTest.java", 10) + 1L;
                                }
                            });
                            pool.shutdown();
                        }));
                assertEquals("pass", res.status, describe(res));
                assertEquals(42L, out[0]);
            }
        }
    }

    @Test
    void recursiveForkJoinDeeperThanPoolWidthCompletesAndReplays(@TempDir Path dir) throws Exception {
        // depth 6 (64 leaves), forking both halves: every worker of a 2-wide pool ends up joining a
        // task another worker is running, so progress needs unforking plus compensation.
        for (RewindScheduler.Strategy s : new RewindScheduler.Strategy[] {
                RewindScheduler.Strategy.PCT, RewindScheduler.Strategy.RANDOM}) {
            for (long seed = 0; seed < 4; seed++) {
                final long[] out = new long[2];
                final RewindScheduler.SessionConfig c = cfg(dir, "fjdeep-" + s + "-" + seed, seed, s);
                RewindScheduler.SessionResult res = assertTimeoutPreemptively(Duration.ofSeconds(60), () ->
                        runSession(c, () -> deepForkJoin(out)));
                assertEquals("pass", res.status, describe(res));
                assertEquals(64L * 63 / 2, out[0]);
                assertEquals(64L * 63 / 2, out[1]);
                if (seed == 0) {
                    RewindScheduler.SessionConfig rc = cfg(dir, "fjdeep-replay-" + s, seed, s);
                    rc.mode = RewindScheduler.Mode.REPLAY;
                    rc.parentSchedulePath = c.runDir.resolve("schedule.bin");
                    rc.parentEventsPath = c.runDir.resolve("events.jsonl");
                    final long[] rout = new long[2];
                    RewindScheduler.SessionResult replay = assertTimeoutPreemptively(Duration.ofSeconds(60), () ->
                            runSession(rc, () -> deepForkJoin(rout)));
                    assertEquals("pass", replay.status, describe(replay));
                    assertEquals(res.eventHash, replay.eventHash, "replay eventHash parity for " + s + "; "
                            + firstDivergence(c.runDir.resolve("events.jsonl"), rc.runDir.resolve("events.jsonl")));
                }
            }
        }
    }

    @Test
    void commonPoolForkJoinFromTestThreadAndForkJoinTaskGetHelp(@TempDir Path dir) {
        RewindScheduler.SessionResult res = assertTimeoutPreemptively(Duration.ofSeconds(60), () ->
                runSession(cfg(dir, "fjcommon", 3L, RewindScheduler.Strategy.PCT), () -> {
                    // fork().join() from a non-pool thread on the (modelled) common pool
                    HookSum t = new HookSum(0, 64, true);
                    RewindHooks.forkJoinTaskFork(t);
                    assertEquals(64L * 63 / 2, (long) RewindHooks.forkJoinTaskJoin(t, "PrimitiveSemanticsRtTest.java", 20));
                    // ForkJoinTask.get() takes the same helping path
                    HookSum g = new HookSum(0, 32, true);
                    RewindHooks.forkJoinTaskFork(g);
                    assertEquals(32L * 31 / 2, (long) RewindHooks.futureGet(g, "PrimitiveSemanticsRtTest.java", 21));
                    // commonPool().invoke
                    assertEquals(64L * 63 / 2, (long) RewindHooks.forkJoinCommonPool().invoke(new HookSum(0, 64, true)));
                }));
        assertEquals("pass", res.status, describe(res));
    }

    static final class InvokeAllSum extends RecursiveTask<Long> {
        final int lo;
        final int hi;

        InvokeAllSum(int lo, int hi) {
            this.lo = lo;
            this.hi = hi;
        }

        @Override
        protected Long compute() {
            if (hi - lo <= 1) {
                return (long) lo;
            }
            int mid = (lo + hi) >>> 1;
            InvokeAllSum left = new InvokeAllSum(lo, mid);
            InvokeAllSum right = new InvokeAllSum(mid, hi);
            RewindForkJoinHooks.forkJoinTaskInvokeAll(left, right);
            return RewindHooks.forkJoinTaskJoin(left, "PrimitiveSemanticsRtTest.java", 50)
                    + RewindHooks.forkJoinTaskJoin(right, "PrimitiveSemanticsRtTest.java", 51);
        }
    }

    @Test
    void invokeAllManagedBlockAndNestedCompletableFutureJoinStayModelled(@TempDir Path dir) {
        final String[] blockerRanOn = new String[1];
        RewindScheduler.SessionResult res = assertTimeoutPreemptively(Duration.ofSeconds(60), () ->
                runSession(cfg(dir, "fj-invokeall", 7L, RewindScheduler.Strategy.PCT), () -> {
                    // invokeAll recursion on a 2-wide pool and on the common pool
                    RewindForkJoinPool pool = new RewindForkJoinPool(2);
                    assertEquals(64L * 63 / 2, (long) pool.invoke(new InvokeAllSum(0, 64)));
                    assertEquals(64L * 63 / 2, (long) RewindHooks.forkJoinCommonPool().invoke(new InvokeAllSum(0, 64)));
                    // varargs / collection overloads
                    InvokeAllSum a = new InvokeAllSum(0, 8);
                    InvokeAllSum b = new InvokeAllSum(8, 16);
                    InvokeAllSum c = new InvokeAllSum(16, 32);
                    RewindForkJoinHooks.forkJoinTaskInvokeAll(new ForkJoinTask<?>[] {a, b, c});
                    assertEquals(32L * 31 / 2, a.join() + b.join() + c.join());
                    java.util.List<InvokeAllSum> col = new ArrayList<>();
                    col.add(new InvokeAllSum(0, 16));
                    col.add(new InvokeAllSum(16, 32));
                    assertSame(col, RewindForkJoinHooks.forkJoinTaskInvokeAll(col));
                    assertEquals(32L * 31 / 2, col.get(0).join() + col.get(1).join());
                    // managedBlock in the only worker of a 1-wide pool: compensation lets the opener run
                    RewindForkJoinPool one = new RewindForkJoinPool(1);
                    RewindCountDownLatch rgate = new RewindCountDownLatch(1);
                    ForkJoinTask<Integer> waiter = one.submit(() -> {
                        RewindForkJoinHooks.forkJoinManagedBlock(new java.util.concurrent.ForkJoinPool.ManagedBlocker() {
                            @Override
                            public boolean block() throws InterruptedException {
                                rgate.await();
                                return true;
                            }

                            @Override
                            public boolean isReleasable() {
                                return rgate.getCount() == 0;
                            }
                        });
                        blockerRanOn[0] = Thread.currentThread().getName();
                        return 1;
                    });
                    ForkJoinTask<Integer> opener = one.submit(() -> {
                        rgate.countDown();
                        return 2;
                    });
                    assertEquals(2, (int) RewindHooks.futureGet(opener, "PrimitiveSemanticsRtTest.java", 60));
                    assertEquals(1, (int) RewindHooks.futureGet(waiter, "PrimitiveSemanticsRtTest.java", 61));
                    // nested CompletableFuture joins in more common-pool tasks than the pool is wide
                    List<java.util.concurrent.CompletableFuture<Integer>> outs = new ArrayList<>();
                    for (int i = 0; i < 12; i++) {
                        final int k = i;
                        outs.add(RewindHooks.cfSupplyAsync(() ->
                                RewindHooks.cfSupplyAsync(() -> k)
                                        .thenCombine(RewindHooks.cfSupplyAsync(() -> 1), Integer::sum)
                                        .join()));
                    }
                    int s = 0;
                    for (java.util.concurrent.CompletableFuture<Integer> f : outs) {
                        s += f.join();
                    }
                    assertEquals(66 + 12, s);
                    pool.shutdown();
                    one.shutdown();
                }));
        assertEquals("pass", res.status, describe(res));
        assertNotNull(blockerRanOn[0]);
    }

    @Test
    void unmanagedSubmitterIsNotHandedToRealCommonPool(@TempDir Path dir) {
        // A2:CON-02: a submission from a thread the scheduler does not manage must stay in the
        // modelled pool (it used to run on a real ForkJoinPool.commonPool() worker).
        final String[] ranOn = new String[1];
        RewindScheduler.SessionResult res = assertTimeoutPreemptively(Duration.ofSeconds(60), () ->
                runSession(cfg(dir, "fjunmanaged", 1L, RewindScheduler.Strategy.PCT), () -> {
                    RewindForkJoinPool pool = new RewindForkJoinPool(2);
                    ForkJoinTask<?>[] submitted = new ForkJoinTask<?>[1];
                    Thread external = new Thread(() -> submitted[0] = pool.submit(
                            () -> { ranOn[0] = Thread.currentThread().getName(); }), "external-submitter");
                    external.start();
                    for (int i = 0; i < 10_000 && submitted[0] == null; i++) {
                        RewindHooks.threadSleep(1L, "PrimitiveSemanticsRtTest.java", 29);
                    }
                    assertNotNull(submitted[0], "external submitter never got a turn");
                    RewindHooks.futureGet(submitted[0], "PrimitiveSemanticsRtTest.java", 30);
                    pool.shutdown();
                }));
        assertNotNull(ranOn[0], describe(res));
        assertFalse(ranOn[0].startsWith("ForkJoinPool.commonPool"), "ran on real common pool: " + ranOn[0]);
    }
}
