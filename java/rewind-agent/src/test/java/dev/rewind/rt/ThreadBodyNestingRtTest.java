package dev.rewind.rt;

import java.nio.file.Files;
import java.nio.file.Path;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;

import static org.junit.jupiter.api.Assertions.*;

/**
 * Nested thread-body frames (F-JVMSEM-10 / A1:BC-10): a Thread subclass whose run() calls super.run() must stay
 * live, joinable and scheduled until its own override returns; RewindThread.run() reached as super.run() or as
 * a direct synchronous call behaves exactly like Thread.run().
 */
@Timeout(60)
class ThreadBodyNestingRtTest {
    @TempDir
    Path dir;

    /** What the agent's transformer (isThreadRun) emits around a Thread subclass's own run() override. */
    static class InstrumentedWorker extends RewindThread {
        final Runnable tail;

        InstrumentedWorker(Runnable target, Runnable tail) {
            super(target);
            this.tail = tail;
        }

        @Override
        public void run() {
            RewindHooks.onThreadBodyEnter();
            try {
                super.run();
                tail.run();
            } finally {
                RewindHooks.onThreadBodyExit();
            }
        }
    }

    private RewindScheduler start(long seed) throws Exception {
        RewindScheduler.SessionConfig config = new RewindScheduler.SessionConfig();
        config.runDir = Files.createTempDirectory(dir, "seed" + seed);
        config.seed = seed;
        return RewindScheduler.startSession(config);
    }

    @Test
    void joinWaitsForOverrideTailAfterSuperRun() throws Exception {
        for (long seed = 1; seed <= 25; seed++) {
            RewindScheduler sched = start(seed);
            AtomicInteger tailSteps = new AtomicInteger();
            AtomicInteger targetRuns = new AtomicInteger();
            InstrumentedWorker w = new InstrumentedWorker(() -> {
                sched.yieldThread("target");
                targetRuns.incrementAndGet();
            }, () -> {
                for (int i = 0; i < 4; i++) {
                    sched.yieldThread("tail");
                    tailSteps.incrementAndGet();
                }
            });
            w.start();
            sched.yieldThread("main");
            sched.joinThread(w, 0, 0, "join");
            assertEquals(1, targetRuns.get(), "seed " + seed);
            assertEquals(4, tailSteps.get(), "join returned before the override finished, seed " + seed);
            assertTrue(sched.isManagedThreadExited(w), "seed " + seed);
            assertTrue(w.isExiting(), "seed " + seed);
            assertEquals(1, sched.liveThreadCount, "seed " + seed);
            assertEquals("pass", sched.endSession(null).status, "seed " + seed);
        }
    }

    @Test
    void twoLevelOverridesFinishOnlyAtOutermostFrame() throws Exception {
        RewindScheduler sched = start(3);
        StringBuffer order = new StringBuffer();
        InstrumentedWorker inner = new InstrumentedWorker(() -> order.append("target,"), () -> {
            sched.yieldThread("inner-tail");
            order.append("inner-tail,");
        });
        // Outer level: a second instrumented frame around the same thread's body.
        RewindThread outer = new RewindThread() {
            @Override
            public void run() {
                RewindHooks.onThreadBodyEnter();
                try {
                    inner.run(); // direct call on another (unstarted) Thread object: plain method call
                    sched.yieldThread("outer-tail");
                    order.append("outer-tail");
                } finally {
                    RewindHooks.onThreadBodyExit();
                }
            }
        };
        outer.start();
        sched.joinThread(outer, 0, 0, "join");
        assertEquals("target,inner-tail,outer-tail", order.toString());
        assertEquals(Thread.State.NEW, inner.getState());
        assertFalse(inner.isExiting(), "a frame run on another thread must not mark this Thread object exiting");
        assertEquals(1, sched.liveThreadCount);
        assertEquals("pass", sched.endSession(null).status);
    }

    @Test
    void superRunPropagatesRunnableExceptionToOverride() throws Exception {
        RewindScheduler sched = start(5);
        AtomicReference<String> caught = new AtomicReference<>("none");
        AtomicReference<Throwable> handled = new AtomicReference<>();
        RewindThread w = new RewindThread(() -> {
            throw new IllegalStateException("boom");
        }) {
            @Override
            public void run() {
                RewindHooks.onThreadBodyEnter();
                try {
                    try {
                        super.run();
                        caught.set("not-thrown");
                    } catch (IllegalStateException e) {
                        caught.set(e.getMessage());
                    }
                    sched.yieldThread("after-catch");
                } finally {
                    RewindHooks.onThreadBodyExit();
                }
            }
        };
        w.setUncaughtExceptionHandler((t, e) -> handled.set(e));
        w.start();
        sched.joinThread(w, 0, 0, "join");
        assertEquals("boom", caught.get());
        assertNull(handled.get(), "the override caught it: no uncaught-exception dispatch");
        assertEquals("pass", sched.endSession(null).status);
    }

    @Test
    void directRunCallsFromMainDoNotFinishMain() throws Exception {
        RewindScheduler sched = start(9);
        Thread main = Thread.currentThread();
        AtomicInteger ran = new AtomicInteger();
        new RewindThread(ran::incrementAndGet).run();
        new InstrumentedWorker(ran::incrementAndGet, ran::incrementAndGet).run();
        IllegalStateException thrown = assertThrows(IllegalStateException.class, () -> new RewindThread(() -> {
            throw new IllegalStateException("direct");
        }).run());
        assertEquals("direct", thrown.getMessage());
        assertEquals(3, ran.get());
        assertFalse(sched.isManagedThreadExited(main));
        AtomicInteger later = new AtomicInteger();
        RewindThread t = new RewindThread(() -> {
            sched.yieldThread("later");
            later.set(7);
        });
        t.start();
        sched.yieldThread("main");
        sched.joinThread(t, 0, 0, "join");
        assertEquals(7, later.get());
        assertEquals(1, sched.liveThreadCount);
        assertEquals("pass", sched.endSession(null).status);
    }
}
