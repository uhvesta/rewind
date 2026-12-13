package dev.rewind.rt;

import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Collections;
import java.util.List;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;

import static org.junit.jupiter.api.Assertions.*;

/**
 * F-JVMSEM-13: an exception leaving an instrumented Thread subclass run() must reach the uncaught-exception handler
 * while the thread is still live and scheduled (as on a real JVM, where join() returns only after the handler ran).
 * {@link Body} reproduces the catch-all the agent's transformer emits around such a run() override.
 */
@Timeout(60)
class UncaughtHandlerBodyExitRtTest {
    @TempDir
    Path dir;

    /** Same shape as RewindClassTransformer's isThreadRun wrapping (enter; try { body } catch-all { ... }). */
    abstract static class Body extends RewindThread {
        Body(Runnable target) {
            super(target);
        }

        abstract void body();

        /** The override's {@code super.run()}: RewindThread.run() (an anonymous subclass's super is Body). */
        final void superRun() {
            super.run();
        }

        @Override
        public final void run() {
            RewindHooks.onThreadBodyEnter();
            try {
                body();
            } catch (Throwable t) {
                if (RewindHooks.onThreadBodyExitExceptionally(t)) {
                    return;
                }
                RewindHooks.onThreadBodyExit();
                throw t;
            }
            RewindHooks.onThreadBodyExit();
        }
    }

    @AfterEach
    void endLeftoverSession() {
        // A failed assertion must not leave the session active for the next test.
        RewindScheduler sched = RewindScheduler.isActive() ? RewindScheduler.current() : null;
        if (sched != null) sched.endSession(null);
    }

    private RewindScheduler start(long seed) throws Exception {
        RewindScheduler.SessionConfig config = new RewindScheduler.SessionConfig();
        config.runDir = Files.createTempDirectory(dir, "seed" + seed);
        config.seed = seed;
        return RewindScheduler.startSession(config);
    }

    @Test
    void handlerRunsBeforeJoinReturnsWhenOverrideThrows() throws Exception {
        for (long seed = 1; seed <= 20; seed++) {
            RewindScheduler sched = start(seed);
            List<String> seen = Collections.synchronizedList(new ArrayList<>());
            Body w = new Body(null) {
                @Override
                void body() {
                    sched.yieldThread("body");
                    throw new IllegalArgumentException("boom");
                }
            };
            w.setUncaughtExceptionHandler((t, e) -> {
                sched.yieldThread("handler");
                seen.add((t == w) + ":" + e.getMessage());
            });
            w.start();
            sched.yieldThread("main");
            sched.joinThread(w, 0, 0, "join");
            assertEquals(Collections.singletonList("true:boom"), seen, "seed " + seed);
            assertTrue(sched.isManagedThreadExited(w), "seed " + seed);
            assertEquals(1, sched.liveThreadCount, "seed " + seed);
            assertEquals("pass", sched.endSession(null).status, "seed " + seed);
            w.join(); // real thread: the JVM must not dispatch a second time
            assertEquals(1, seen.size(), "seed " + seed);
        }
    }

    @Test
    void runnableExceptionThroughSuperRunReachesHandlerAndSkipsTail() throws Exception {
        RewindScheduler sched = start(4);
        AtomicReference<String> seen = new AtomicReference<>("none");
        AtomicInteger tail = new AtomicInteger();
        Body w = new Body(() -> {
            throw new IllegalStateException("through-super");
        }) {
            @Override
            void body() {
                superRun(); // RewindThread.run(): nested frame, behaves like Thread.run()
                tail.incrementAndGet();
            }
        };
        w.setUncaughtExceptionHandler((t, e) -> seen.set(e.getMessage()));
        w.start();
        sched.joinThread(w, 0, 0, "join");
        assertEquals("through-super", seen.get());
        assertEquals(0, tail.get());
        assertEquals("pass", sched.endSession(null).status);
    }

    @Test
    void defaultHandlerAndThrowingHandlerFollowJvmRules() throws Exception {
        Thread.UncaughtExceptionHandler previous = Thread.getDefaultUncaughtExceptionHandler();
        AtomicInteger defaultCalls = new AtomicInteger();
        AtomicInteger throwingCalls = new AtomicInteger();
        Thread.setDefaultUncaughtExceptionHandler((t, e) -> defaultCalls.incrementAndGet());
        try {
            RewindScheduler sched = start(6);
            Body viaDefault = new Body(null) {
                @Override
                void body() {
                    throw new IllegalStateException("default");
                }
            };
            Body viaThrowing = new Body(null) {
                @Override
                void body() {
                    throw new IllegalStateException("own");
                }
            };
            viaThrowing.setUncaughtExceptionHandler((t, e) -> {
                throwingCalls.incrementAndGet();
                throw new RuntimeException("handler failed"); // ignored, like the JVM does
            });
            viaDefault.start();
            viaThrowing.start();
            sched.joinThread(viaDefault, 0, 0, "join");
            sched.joinThread(viaThrowing, 0, 0, "join");
            assertEquals(1, defaultCalls.get());
            assertEquals(1, throwingCalls.get());
            assertEquals("pass", sched.endSession(null).status);
            viaDefault.join();
            viaThrowing.join();
            assertEquals(1, defaultCalls.get(), "the default handler must not also see the handler's exception");
            assertEquals(1, throwingCalls.get());
        } finally {
            Thread.setDefaultUncaughtExceptionHandler(previous);
        }
    }

    @Test
    void controlThrowablesNestedFramesAndDirectCallsAreNotDispatched() throws Exception {
        RewindScheduler sched = start(8);
        AtomicReference<String> answers = new AtomicReference<>("");
        Body w = new Body(null) {
            @Override
            void body() {
                boolean abort = RewindHooks.onThreadBodyExitExceptionally(new RewindAbortError("test", "control"));
                // A second body frame on this thread (direct call of another override) is not outermost.
                final boolean[] nested = new boolean[1];
                Body other = new Body(null) {
                    @Override
                    void body() {
                        nested[0] = RewindHooks.onThreadBodyExitExceptionally(new IllegalStateException("nested"));
                    }
                };
                other.run();
                answers.set(abort + "," + nested[0]);
            }
        };
        w.start();
        sched.joinThread(w, 0, 0, "join");
        assertEquals("false,false", answers.get());
        // Main (not a RewindThread body) calling an override directly: the exception reaches the caller.
        Body direct = new Body(null) {
            @Override
            void body() {
                throw new UnsupportedOperationException("direct");
            }
        };
        AtomicInteger handled = new AtomicInteger();
        direct.setUncaughtExceptionHandler((t, e) -> handled.incrementAndGet());
        assertEquals("direct", assertThrows(UnsupportedOperationException.class, direct::run).getMessage());
        assertEquals(0, handled.get());
        assertFalse(sched.isManagedThreadExited(Thread.currentThread()));
        assertEquals("pass", sched.endSession(null).status);
    }

    @Test
    void endStateMatchesPlainJavaAndThreadGroupOverrideIsHonored() throws Exception {
        Thread.UncaughtExceptionHandler previous = Thread.getDefaultUncaughtExceptionHandler();
        AtomicInteger defaultCalls = new AtomicInteger();
        Thread.setDefaultUncaughtExceptionHandler((t, e) -> defaultCalls.incrementAndGet());
        try {
            RewindScheduler sched = start(11);
            AtomicInteger ownCalls = new AtomicInteger();
            Body own = new Body(null) {
                @Override
                void body() {
                    throw new IllegalStateException("own");
                }
            };
            own.setUncaughtExceptionHandler((t, e) -> ownCalls.incrementAndGet());
            AtomicReference<String> groupSaw = new AtomicReference<>("none");
            AtomicInteger groupCalls = new AtomicInteger();
            ThreadGroup group = new ThreadGroup("rewind-test-group") {
                @Override
                public void uncaughtException(Thread t, Throwable e) {
                    groupCalls.incrementAndGet();
                    groupSaw.set(t.getName() + ":" + e.getMessage());
                }
            };
            RewindThread inGroup = new RewindThread(group, () -> {
                throw new IllegalStateException("never: body() below replaces the target");
            }, "grouped") {
                @Override
                public void run() {
                    RewindHooks.onThreadBodyEnter();
                    try {
                        throw new IllegalArgumentException("to-group");
                    } catch (Throwable t) {
                        if (RewindHooks.onThreadBodyExitExceptionally(t)) {
                            return;
                        }
                        RewindHooks.onThreadBodyExit();
                        throw t;
                    }
                }
            };
            own.start();
            inGroup.start();
            sched.joinThread(own, 0, 0, "join");
            sched.joinThread(inGroup, 0, 0, "join");
            assertEquals(1, ownCalls.get());
            assertEquals(1, groupCalls.get());
            assertEquals("grouped:to-group", groupSaw.get());
            assertEquals(0, defaultCalls.get(), "default handler must not run when the thread or group handles it");
            assertEquals("pass", sched.endSession(null).status);
            for (Thread t : new Thread[] {own, inGroup}) {
                t.join(10_000L);
                assertFalse(t.isAlive());
                assertEquals(Thread.State.TERMINATED, t.getState());
            }
            assertEquals(1, ownCalls.get());
            assertEquals(1, groupCalls.get());
            assertEquals(0, defaultCalls.get());
        } finally {
            Thread.setDefaultUncaughtExceptionHandler(previous);
        }
    }

    @Test
    void throwingOverrideInNestedFramePropagatesToEnclosingBody() throws Exception {
        RewindScheduler sched = start(12);
        AtomicReference<String> caught = new AtomicReference<>("none");
        AtomicInteger innerHandler = new AtomicInteger();
        AtomicInteger outerHandler = new AtomicInteger();
        Body inner = new Body(null) {
            @Override
            void body() {
                throw new IllegalStateException("inner");
            }
        };
        inner.setUncaughtExceptionHandler((t, e) -> innerHandler.incrementAndGet());
        Body outer = new Body(null) {
            @Override
            void body() {
                try {
                    inner.run(); // synchronous call: a nested body frame on this thread
                } catch (IllegalStateException e) {
                    caught.set(e.getMessage());
                }
            }
        };
        outer.setUncaughtExceptionHandler((t, e) -> outerHandler.incrementAndGet());
        outer.start();
        sched.joinThread(outer, 0, 0, "join");
        assertEquals("inner", caught.get());
        assertEquals(0, innerHandler.get());
        assertEquals(0, outerHandler.get());
        assertEquals("pass", sched.endSession(null).status);
    }

    @Test
    void abortInsideHandlerStillAbortsTheSession() throws Exception {
        RewindScheduler.SessionConfig config = new RewindScheduler.SessionConfig();
        config.runDir = Files.createTempDirectory(dir, "abort");
        config.seed = 13;
        config.maxSteps = 200;
        RewindScheduler sched = RewindScheduler.startSession(config);
        AtomicInteger handlerEntries = new AtomicInteger();
        AtomicInteger handlerReturns = new AtomicInteger();
        Body w = new Body(null) {
            @Override
            void body() {
                throw new IllegalStateException("before-abort");
            }
        };
        w.setDaemon(true);
        w.setUncaughtExceptionHandler((t, e) -> {
            handlerEntries.incrementAndGet();
            for (long i = 0; i < 200_000_000L; i++) {
                RewindHooks.onLoopBackEdge("Handler.java:1"); // runs into max_steps -> RewindAbortError
            }
            handlerReturns.incrementAndGet();
        });
        Throwable err = null;
        try {
            w.start();
            sched.joinThread(w, 0, 0, "join");
            for (long i = 0; i < 200_000_000L; i++) {
                RewindHooks.onLoopBackEdge("Main.java:1");
            }
        } catch (Throwable t) {
            err = t;
        }
        RewindScheduler.SessionResult res = sched.endSession(err);
        assertTrue(err instanceof RewindAbortError, "main sees the abort: " + err);
        assertEquals("timeout", res.status, "the swallowed handler abort must not turn into a pass");
        w.join(10_000L);
        assertFalse(w.isAlive(), "aborted thread terminates");
        assertEquals(1, handlerEntries.get());
        assertEquals(0, handlerReturns.get());
    }

    @Test
    void inactiveSchedulerLeavesDispatchToTheJvm() throws Exception {
        assertFalse(RewindScheduler.isActive());
        AtomicReference<String> seen = new AtomicReference<>("none");
        Body w = new Body(null) {
            @Override
            void body() {
                throw new IllegalStateException("jvm");
            }
        };
        w.setUncaughtExceptionHandler((t, e) -> seen.set(e.getMessage()));
        w.start();
        w.join();
        assertEquals("jvm", seen.get());
        assertFalse(RewindHooks.onThreadBodyExitExceptionally(new IllegalStateException("x")));
    }
}
