package dev.rewind.rt;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import java.nio.file.Path;
import java.time.Duration;
import java.util.ArrayList;
import java.util.Collections;
import java.util.IdentityHashMap;
import java.util.List;
import java.util.Set;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Future;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicInteger;

import static org.junit.jupiter.api.Assertions.*;

/**
 * newVirtualThreadPerTaskExecutor / newThreadPerTaskExecutor model (A2:CON-03): one logical thread per
 * task (fresh identity and thread-locals, thread ends with its task), like the JDK, instead of a pool
 * of reused workers. Runs on any JDK: the hook returns the modelled executor whenever a session is active.
 */
class ThreadPerTaskExecutorRtTest {

    private static final ThreadLocal<Integer> TL = new ThreadLocal<>();

    private interface Body {
        void run() throws Throwable;
    }

    private static RewindScheduler.SessionResult runSession(Path dir, String name, long seed, Body body)
            throws java.io.IOException {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve(name);
        cfg.seed = seed;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            body.run();
        } catch (Throwable t) {
            err = t;
        }
        return sched.endSession(err);
    }

    private static void assertPass(RewindScheduler.SessionResult res) {
        assertEquals("pass", res.status, () -> res.status
                + (res.failure != null ? (": " + res.failure.kind + " " + res.failure.message) : ""));
    }

    @Test
    void eachTaskGetsItsOwnThreadAndThreadLocals(@TempDir Path dir) {
        final int n = 200;
        final Set<Thread> identities = Collections.synchronizedSet(Collections.newSetFromMap(new IdentityHashMap<>()));
        final AtomicInteger leaked = new AtomicInteger();
        final AtomicInteger notVirtual = new AtomicInteger();
        final int[] poolSizeAfter = new int[] {-1};
        RewindScheduler.SessionResult res = assertTimeoutPreemptively(Duration.ofSeconds(90), () ->
                runSession(dir, "vt-tl", 3L, () -> {
                    ExecutorService ex = RewindHooks.newVirtualThreadPerTaskExecutor();
                    List<Future<?>> fs = new ArrayList<>();
                    for (int i = 0; i < n; i++) {
                        final int k = i;
                        fs.add(ex.submit(() -> {
                            if (TL.get() != null) {
                                leaked.incrementAndGet();
                            }
                            TL.set(k);
                            identities.add(Thread.currentThread());
                            if (!RewindHooks.threadIsVirtual(Thread.currentThread())) {
                                notVirtual.incrementAndGet();
                            }
                        }));
                    }
                    for (Future<?> f : fs) {
                        f.get();
                    }
                    ex.shutdown();
                    assertTrue(ex.awaitTermination(5L, TimeUnit.SECONDS));
                    poolSizeAfter[0] = ((RewindExecutor) ex).getPoolSize();
                }));
        assertPass(res);
        assertEquals(0, leaked.get(), "thread-locals leaked between tasks");
        assertEquals(n, identities.size(), "one thread per task");
        assertEquals(0, notVirtual.get());
        assertEquals(0, poolSizeAfter[0]);
    }

    @Test
    void threadsEndWithTheirTaskAndManyTasksComplete(@TempDir Path dir) {
        final AtomicInteger done = new AtomicInteger();
        final int[] liveAfterDrain = new int[] {-1};
        RewindScheduler.SessionResult res = assertTimeoutPreemptively(Duration.ofSeconds(120), () ->
                runSession(dir, "vt-many", 5L, () -> {
                    ExecutorService ex = RewindHooks.newVirtualThreadPerTaskExecutor();
                    List<Future<?>> fs = new ArrayList<>();
                    for (int i = 0; i < 2000; i++) {
                        fs.add(ex.submit(done::incrementAndGet));
                    }
                    for (Future<?> f : fs) {
                        f.get();
                    }
                    // no idle workers are kept alive once every task has finished
                    for (int i = 0; i < 1000 && ((RewindExecutor) ex).getPoolSize() > 0; i++) {
                        RewindHooks.threadSleep(1L, "ThreadPerTaskExecutorRtTest.java", 1);
                    }
                    liveAfterDrain[0] = ((RewindExecutor) ex).getPoolSize();
                    ex.shutdown();
                    assertTrue(ex.awaitTermination(5L, TimeUnit.SECONDS));
                }));
        assertPass(res);
        assertEquals(2000, done.get());
        assertEquals(0, liveAfterDrain[0]);
    }
}
