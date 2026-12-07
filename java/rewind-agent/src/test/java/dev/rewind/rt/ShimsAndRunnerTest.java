package dev.rewind.rt;

import dev.rewind.agent.RewindClassTransformer;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;
import org.objectweb.asm.ClassWriter;
import org.objectweb.asm.MethodVisitor;
import org.objectweb.asm.Opcodes;

import java.nio.file.Path;
import java.util.concurrent.ArrayBlockingQueue;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.RejectedExecutionException;
import java.util.concurrent.ScheduledExecutorService;
import java.util.concurrent.ScheduledThreadPoolExecutor;
import java.util.concurrent.SynchronousQueue;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.concurrent.atomic.AtomicReference;
import java.util.function.Supplier;

import static org.junit.jupiter.api.Assertions.*;

class ShimsAndRunnerTest {

    @Test
    void semaphoreAndCountDownLatchAreDeterministic(@TempDir Path dir) throws Exception {
        String h1 = runSemaphoreAndLatch(dir.resolve("r1"), 13L);
        String h2 = runSemaphoreAndLatch(dir.resolve("r2"), 13L);
        assertEquals(h1, h2);
    }

    private String runSemaphoreAndLatch(Path runDir, long seed) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = seed;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            RewindSemaphore sem = new RewindSemaphore(1, true);
            RewindCountDownLatch started = new RewindCountDownLatch(1);
            RewindCountDownLatch done = new RewindCountDownLatch(1);
            AtomicInteger acquired = new AtomicInteger(0);

            sem.acquire();
            RewindThread t1 = new RewindThread(() -> {
                try {
                    started.countDown();
                    assertTrue(sem.tryAcquire(500, TimeUnit.MILLISECONDS));
                    acquired.incrementAndGet();
                    sem.release();
                } catch (InterruptedException e) {
                    fail(e);
                } finally {
                    done.countDown();
                }
            });
            t1.start();
            started.await();
            RewindHooks.threadSleep(10, "ShimsAndRunnerTest.java", 49);
            sem.release();
            assertTrue(done.await(2, TimeUnit.SECONDS));
            RewindHooks.threadJoin(t1, "ShimsAndRunnerTest.java", 52);
            assertEquals(1, acquired.get());
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            assertEquals("pass", res.status);
        }
        return EventLog.readAll(cfg.runDir.resolve("events.jsonl")).stream()
                .map(EventLog.CanonicalEvent::toCanonicalLine)
                .reduce("", String::concat);
    }

    @Test
    void threadPoolExecutorRejectsWhenFullAndInterruptWakesWaiter(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("tpe");
        cfg.seed = 42L;
        cfg.maxSteps = 5000L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            RewindThreadPoolExecutor exec = new RewindThreadPoolExecutor(
                    1, 1, 10, TimeUnit.MILLISECONDS, new RewindArrayBlockingQueue<>(1)
            );
            RewindCountDownLatch running = new RewindCountDownLatch(1);
            RewindCountDownLatch release = new RewindCountDownLatch(1);

            exec.execute(() -> {
                running.countDown();
                try {
                    release.await();
                } catch (InterruptedException ignored) {
                }
            });
            running.await();
            exec.execute(() -> {}); // fills queue capacity 1
            assertThrows(RejectedExecutionException.class, () -> exec.execute(() -> {}));

            release.countDown();
            exec.shutdown();
            assertTrue(exec.awaitTermination(2, TimeUnit.SECONDS));

            // Verify Thread.yield() spin-wait exits under PCT without livelocking
            AtomicBoolean stop = new AtomicBoolean(false);
            RewindThread spinner = new RewindThread(() -> {
                while (!stop.get()) {
                    RewindHooks.threadYield("ShimsAndRunnerTest.java", 100);
                }
            });
            spinner.start();
            RewindHooks.threadYield("ShimsAndRunnerTest.java", 104);
            stop.set(true);
            RewindHooks.threadJoin(spinner, "ShimsAndRunnerTest.java", 106);

            // Verify interrupt wakes blocked RewindSemaphore waiter
            RewindSemaphore emptySem = new RewindSemaphore(0);
            AtomicBoolean interrupted = new AtomicBoolean(false);
            RewindThread waiter = new RewindThread(() -> {
                try {
                    emptySem.acquire();
                } catch (InterruptedException e) {
                    interrupted.set(true);
                }
            });
            waiter.start();
            RewindHooks.threadSleep(10, "ShimsAndRunnerTest.java", 118);
            waiter.interrupt();
            RewindHooks.threadJoin(waiter, "ShimsAndRunnerTest.java", 120);
            assertTrue(interrupted.get());
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            assertEquals("pass", res.status);
        }
    }

    @Test
    void synchronousQueueAndTimeUnitSleepWorkDeterministically(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("sq");
        cfg.seed = 5L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            SynchronousQueue<String> sq = new RewindSynchronousQueue<>();
            AtomicBoolean taken = new AtomicBoolean(false);
            RewindThread consumer = new RewindThread(() -> {
                try {
                    assertEquals("hello", sq.take());
                    taken.set(true);
                } catch (InterruptedException e) {
                    fail(e);
                }
            });
            consumer.start();
            RewindHooks.timeUnitSleep(TimeUnit.MILLISECONDS, 5, "ShimsAndRunnerTest.java", 150);
            sq.put("hello");
            RewindHooks.threadJoin(consumer, "ShimsAndRunnerTest.java", 152);
            assertTrue(taken.get());
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            assertEquals("pass", res.status);
        }
    }

    @Test
    void scheduledFutureCancelTrueInterruptsRunningTask(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("cancel-interrupt");
        cfg.seed = 7L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            RewindScheduledThreadPoolExecutor exec = new RewindScheduledThreadPoolExecutor(1);
            RewindCountDownLatch started = new RewindCountDownLatch(1);
            RewindCountDownLatch waitForever = new RewindCountDownLatch(1);
            AtomicBoolean interrupted = new AtomicBoolean(false);
            RewindCountDownLatch finished = new RewindCountDownLatch(1);

            var future = exec.schedule(() -> {
                started.countDown();
                try {
                    waitForever.await(5, TimeUnit.SECONDS);
                } catch (InterruptedException e) {
                    interrupted.set(true);
                } finally {
                    finished.countDown();
                }
            }, 0, TimeUnit.MILLISECONDS);

            started.await();
            assertTrue(future.cancel(true));
            assertTrue(finished.await(2, TimeUnit.SECONDS));
            assertTrue(interrupted.get());

            // Verify worker thread's interrupted flag was cleared before running next task
            AtomicBoolean nextSawInterrupt = new AtomicBoolean(false);
            var nextFuture = exec.submit(() -> nextSawInterrupt.set(Thread.currentThread().isInterrupted()));
            nextFuture.get(2, TimeUnit.SECONDS);
            assertFalse(nextSawInterrupt.get());
            exec.shutdownNow();
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            assertEquals("pass", res.status);
        }
    }

    @Test
    void clinitDepthPreventsPreemptionToOtherThread(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("clinit-no-preempt");
        cfg.seed = 0L;
        cfg.strategy = RewindScheduler.Strategy.PCT;
        cfg.depth = 3;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            AtomicBoolean otherRanDuringClinit = new AtomicBoolean(false);
            AtomicBoolean inClinit = new AtomicBoolean(false);
            RewindThread worker = new RewindThread(() -> {
                if (inClinit.get()) {
                    otherRanDuringClinit.set(true);
                }
            });
            worker.start();

            RewindHooks.onClinitEnter();
            inClinit.set(true);
            try {
                for (int i = 0; i < 20; i++) {
                    RewindHooks.onStep("ClinitTest", "ClinitTest.java", 10 + i, "line");
                }
            } finally {
                inClinit.set(false);
                RewindHooks.onClinitExit();
            }

            RewindHooks.threadJoin(worker, "ShimsAndRunnerTest.java", 230);
            assertFalse(otherRanDuringClinit.get());
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            assertEquals("pass", res.status);
        }
    }

    @Test
    void scheduledExecutorOrdersByDeadlineAndSharesVirtualTime(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("exec-deadline");
        cfg.seed = 3L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            RewindScheduledThreadPoolExecutor exec = new RewindScheduledThreadPoolExecutor(1);
            java.util.List<String> order = java.util.Collections.synchronizedList(new java.util.ArrayList<>());
            RewindCountDownLatch done = new RewindCountDownLatch(12);

            exec.schedule(() -> {
                order.add("late");
                done.countDown();
            }, 500, TimeUnit.MILLISECONDS);
            for (int i = 0; i < 10; i++) {
                exec.schedule(() -> {
                    order.add("batch100");
                    done.countDown();
                }, 100, TimeUnit.MILLISECONDS);
            }
            exec.schedule(() -> {
                order.add("early");
                done.countDown();
            }, 20, TimeUnit.MILLISECONDS);

            // Total virtual time should be ~500ms (not 500 + 10*100 + 20 = 1520ms)
            assertTrue(done.await(1000, TimeUnit.MILLISECONDS));
            assertTrue(sched.nanoTime() - 1_000_000_000L < 700_000_000L);
            assertEquals("early", order.get(0));
            assertEquals("late", order.get(order.size() - 1));
            exec.shutdownNow();
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            assertEquals("pass", res.status);
        }
    }

    @Test
    void atomicReadSpinLoopExitsWithoutLivelock(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("spin-exit");
        cfg.seed = 0L;
        cfg.strategy = RewindScheduler.Strategy.PCT;
        cfg.depth = 3;
        cfg.maxSteps = 5000L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            AtomicInteger sync = new AtomicInteger(2);
            RewindThread t1 = new RewindThread(() -> {
                RewindHooks.onAtomicAccess("java/util/concurrent/atomic/AtomicInteger", "decrementAndGet", "ShimsAndRunnerTest.java", 300);
                if (sync.decrementAndGet() != 0) {
                    while (true) {
                        RewindHooks.onStep("ShimsAndRunnerTest", "ShimsAndRunnerTest.java", 301, "line");
                        RewindHooks.onAtomicAccess("java/util/concurrent/atomic/AtomicInteger", "get", "ShimsAndRunnerTest.java", 301);
                        if (sync.get() == 0) break;
                    }
                }
            });
            t1.start();
            RewindHooks.onAtomicAccess("java/util/concurrent/atomic/AtomicInteger", "decrementAndGet", "ShimsAndRunnerTest.java", 306);
            if (sync.decrementAndGet() != 0) {
                while (true) {
                    RewindHooks.onStep("ShimsAndRunnerTest", "ShimsAndRunnerTest.java", 307, "line");
                    RewindHooks.onAtomicAccess("java/util/concurrent/atomic/AtomicInteger", "get", "ShimsAndRunnerTest.java", 307);
                    if (sync.get() == 0) break;
                }
            }
            RewindHooks.threadJoin(t1, "ShimsAndRunnerTest.java", 310);
            assertEquals(0, sync.get());
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            assertEquals("pass", res.status);
        }
    }

    @Test
    void completableFutureRunAndSupplyAsyncUseManagedCooperativePool(@TempDir Path dir) throws Exception {
        // Verify RewindClassTransformer rewrites CompletableFuture.runAsync/supplyAsync
        Class<?> transformedCaller = defineTransformedCompletableFutureCaller();

        RewindScheduler.SessionResult rec = runCompletableFutureSession(
                dir.resolve("cf-record"), 77L, RewindScheduler.Mode.RUN, null, transformedCaller);
        assertEquals("pass", rec.status);

        RewindScheduler.SessionResult rep = runCompletableFutureSession(
                dir.resolve("cf-replay"), 77L, RewindScheduler.Mode.REPLAY,
                dir.resolve("cf-record").resolve("schedule.bin"), transformedCaller);
        assertEquals("pass", rep.status);
        assertEquals(rec.eventHash, rep.eventHash);
    }

    @SuppressWarnings("unchecked")
    private RewindScheduler.SessionResult runCompletableFutureSession(
            Path runDir,
            long seed,
            RewindScheduler.Mode mode,
            Path parentSchedule,
            Class<?> transformedCaller
    ) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = seed;
        cfg.mode = mode;
        cfg.parentSchedulePath = parentSchedule;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        RewindScheduler.SessionResult res;
        try {
            AtomicBoolean runOnManaged = new AtomicBoolean(false);
            AtomicBoolean supplyOnManaged = new AtomicBoolean(false);
            AtomicBoolean chainedOnManaged = new AtomicBoolean(false);

            Runnable runTask = () -> {
                RewindHooks.onStep("CfTest", "ShimsAndRunnerTest.java", 360, "line");
                runOnManaged.set(Thread.currentThread() instanceof RewindThread);
            };
            Supplier<Integer> supplyTask = () -> {
                RewindHooks.onStep("CfTest", "ShimsAndRunnerTest.java", 364, "line");
                supplyOnManaged.set(Thread.currentThread() instanceof RewindThread);
                return 21;
            };

            CompletableFuture<Void> f1 = (CompletableFuture<Void>) transformedCaller
                    .getMethod("callRunAsync", Runnable.class)
                    .invoke(null, runTask);
            CompletableFuture<Integer> f2 = (CompletableFuture<Integer>) transformedCaller
                    .getMethod("callSupplyAsync", Supplier.class)
                    .invoke(null, supplyTask);
            CompletableFuture<Integer> f3 = f2.thenApplyAsync(v -> {
                RewindHooks.onStep("CfTest", "ShimsAndRunnerTest.java", 374, "line");
                chainedOnManaged.set(Thread.currentThread() instanceof RewindThread);
                return v * 2;
            });

            f1.get(2, TimeUnit.SECONDS);
            assertEquals(42, f3.join());
            assertTrue(runOnManaged.get());
            assertTrue(supplyOnManaged.get());
            assertTrue(chainedOnManaged.get());
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            res = sched.endSession(err);
            if (err == null) {
                assertEquals("pass", res.status, () -> "Failure: " + (res.failure != null ? res.failure.message : res.status));
            }
        }
        return res;
    }

    private static Class<?> defineTransformedCompletableFutureCaller() {
        String internalName = "sample/CfCaller";
        ClassWriter cw = new ClassWriter(ClassWriter.COMPUTE_FRAMES);
        cw.visit(Opcodes.V17, Opcodes.ACC_PUBLIC, internalName, null, "java/lang/Object", null);

        MethodVisitor mv1 = cw.visitMethod(
                Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "callRunAsync",
                "(Ljava/lang/Runnable;)Ljava/util/concurrent/CompletableFuture;",
                null,
                null
        );
        mv1.visitCode();
        mv1.visitVarInsn(Opcodes.ALOAD, 0);
        mv1.visitMethodInsn(
                Opcodes.INVOKESTATIC,
                "java/util/concurrent/CompletableFuture",
                "runAsync",
                "(Ljava/lang/Runnable;)Ljava/util/concurrent/CompletableFuture;",
                false
        );
        mv1.visitInsn(Opcodes.ARETURN);
        mv1.visitMaxs(1, 1);
        mv1.visitEnd();

        MethodVisitor mv2 = cw.visitMethod(
                Opcodes.ACC_PUBLIC | Opcodes.ACC_STATIC,
                "callSupplyAsync",
                "(Ljava/util/function/Supplier;)Ljava/util/concurrent/CompletableFuture;",
                null,
                null
        );
        mv2.visitCode();
        mv2.visitVarInsn(Opcodes.ALOAD, 0);
        mv2.visitMethodInsn(
                Opcodes.INVOKESTATIC,
                "java/util/concurrent/CompletableFuture",
                "supplyAsync",
                "(Ljava/util/function/Supplier;)Ljava/util/concurrent/CompletableFuture;",
                false
        );
        mv2.visitInsn(Opcodes.ARETURN);
        mv2.visitMaxs(1, 1);
        mv2.visitEnd();

        cw.visitEnd();
        byte[] raw = cw.toByteArray();
        byte[] transformed = new RewindClassTransformer().transform(
                null,
                ShimsAndRunnerTest.class.getClassLoader(),
                internalName,
                null,
                null,
                raw
        );
        assertNotNull(transformed);
        ClassLoader loader = new ClassLoader(ShimsAndRunnerTest.class.getClassLoader()) {
            @Override
            protected Class<?> findClass(String name) {
                return defineClass(name, transformed, 0, transformed.length);
            }
        };
        try {
            return loader.loadClass("sample.CfCaller");
        } catch (ClassNotFoundException e) {
            throw new AssertionError(e);
        }
    }

    @Test
    void semaphoreAcquireInterruptedDoesNotThrowIllegalMonitorState(@TempDir Path dir) throws Exception {
        // 1) Normal interrupt while blocked in RewindSemaphore.acquire()
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("sem-interrupt");
        cfg.seed = 19L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            RewindSemaphore sem = new RewindSemaphore(0);
            RewindCountDownLatch entered = new RewindCountDownLatch(1);
            AtomicBoolean sawInterrupted = new AtomicBoolean(false);
            AtomicReference<Throwable> uncaught = new AtomicReference<>();

            RewindThread waiter = new RewindThread(() -> {
                entered.countDown();
                try {
                    sem.acquire();
                } catch (InterruptedException e) {
                    sawInterrupted.set(true);
                }
            });
            waiter.setUncaughtExceptionHandler((t, ex) -> uncaught.set(ex));
            waiter.start();
            entered.await();
            RewindHooks.threadSleep(5, "ShimsAndRunnerTest.java", 480);
            waiter.interrupt();
            RewindHooks.threadJoin(waiter, "ShimsAndRunnerTest.java", 482);

            assertNull(uncaught.get());
            assertTrue(sawInterrupted.get());
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            assertEquals("pass", res.status);
        }

        // 2) Session abort/endSession while a thread is blocked inside RewindSemaphore.acquire()
        RewindScheduler.SessionConfig cfg2 = new RewindScheduler.SessionConfig();
        cfg2.runDir = dir.resolve("sem-abort");
        cfg2.seed = 23L;
        RewindScheduler sched2 = RewindScheduler.startSession(cfg2);
        AtomicReference<Throwable> abortUncaught = new AtomicReference<>();
        RewindThread blockedWaiter;
        try {
            RewindSemaphore sem = new RewindSemaphore(0);
            RewindCountDownLatch entered = new RewindCountDownLatch(1);
            blockedWaiter = new RewindThread(() -> {
                entered.countDown();
                try {
                    sem.acquire();
                } catch (InterruptedException ignored) {
                }
            });
            blockedWaiter.setUncaughtExceptionHandler((t, ex) -> {
                if (!(ex instanceof RewindAbortError)) {
                    abortUncaught.set(ex);
                }
            });
            blockedWaiter.start();
            entered.await();
            RewindHooks.threadSleep(5, "ShimsAndRunnerTest.java", 510);
        } finally {
            RewindScheduler.SessionResult res2 = sched2.endSession(null);
            assertEquals("pass", res2.status);
        }
        blockedWaiter.join(2000);
        assertNull(abortUncaught.get(), () -> "Unexpected uncaught exception: " + abortUncaught.get());
    }

    @Test
    void executorsFactoriesReturnExpectedScheduledAndNonScheduledTypes(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("executors-types");
        cfg.seed = 29L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            ScheduledExecutorService scheduledPool = RewindHooks.newScheduledThreadPool(1);
            ScheduledExecutorService scheduledPoolWithFactory = RewindHooks.newScheduledThreadPool(1, RewindThread::new);
            ScheduledExecutorService singleScheduled = RewindHooks.newSingleThreadScheduledExecutor();
            ScheduledExecutorService singleScheduledWithFactory = RewindHooks.newSingleThreadScheduledExecutor(RewindThread::new);

            assertInstanceOf(ScheduledThreadPoolExecutor.class, scheduledPool);
            assertInstanceOf(RewindScheduledThreadPoolExecutor.class, scheduledPool);
            assertInstanceOf(ScheduledThreadPoolExecutor.class, scheduledPoolWithFactory);
            assertInstanceOf(ScheduledThreadPoolExecutor.class, singleScheduled);
            assertInstanceOf(ScheduledThreadPoolExecutor.class, singleScheduledWithFactory);

            // Casting to ScheduledThreadPoolExecutor (as Reactor does) must succeed and execute tasks
            ScheduledThreadPoolExecutor castPool = (ScheduledThreadPoolExecutor) scheduledPool;
            assertEquals(42, castPool.schedule(() -> 42, 10, TimeUnit.MILLISECONDS).get(2, TimeUnit.SECONDS));

            ExecutorService singleExec = RewindHooks.newSingleThreadExecutor();
            ExecutorService singleExecWithFactory = RewindHooks.newSingleThreadExecutor(RewindThread::new);
            ExecutorService fixedExec = RewindHooks.newFixedThreadPool(2);
            ExecutorService cachedExec = RewindHooks.newCachedThreadPool();
            ExecutorService virtualExec = RewindHooks.newVirtualThreadPerTaskExecutor();

            assertFalse(singleExec instanceof ScheduledExecutorService);
            assertFalse(singleExecWithFactory instanceof ScheduledExecutorService);
            assertFalse(fixedExec instanceof ScheduledExecutorService);
            assertFalse(cachedExec instanceof ScheduledExecutorService);
            assertFalse(virtualExec instanceof ScheduledExecutorService);

            assertEquals("ok", singleExec.submit(() -> "ok").get(2, TimeUnit.SECONDS));

            scheduledPool.shutdownNow();
            scheduledPoolWithFactory.shutdownNow();
            singleScheduled.shutdownNow();
            singleScheduledWithFactory.shutdownNow();
            singleExec.shutdownNow();
            singleExecWithFactory.shutdownNow();
            fixedExec.shutdownNow();
            cachedExec.shutdownNow();
            virtualExec.shutdownNow();
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            assertEquals("pass", res.status);
        }
    }
}
