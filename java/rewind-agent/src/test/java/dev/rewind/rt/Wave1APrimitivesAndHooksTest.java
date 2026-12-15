package dev.rewind.rt;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import java.nio.file.Path;
import java.util.Hashtable;
import java.util.IdentityHashMap;
import java.util.LinkedHashMap;
import java.util.Map;
import java.util.TreeMap;
import java.util.WeakHashMap;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.Executor;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.FutureTask;
import java.util.concurrent.PriorityBlockingQueue;
import java.util.concurrent.RunnableFuture;
import java.util.concurrent.TimeUnit;

import static org.junit.jupiter.api.Assertions.*;
import static org.mockito.Mockito.mock;
import static org.mockito.Mockito.verify;

class Wave1APrimitivesAndHooksTest {
    @TempDir Path dir;

    private interface Action {
        void run() throws Exception;
    }

    private void session(String name, Action action) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve(name);
        cfg.detectRaces = true;
        cfg.seed = 13L;
        RewindScheduler scheduler = RewindScheduler.startSession(cfg);
        RewindScheduler.SessionResult result;
        try {
            action.run();
        } finally {
            result = scheduler.endSession(null);
        }
        assertEquals("pass", result.status);
    }

    // Let the child finish without joining it. Only the operation under test can publish its write.
    private void checkRace(String name, Runnable publish, Action observe, boolean race) throws Exception {
        session(name, () -> {
            Object target = new Object();
            RewindThread writer = new RewindThread(() -> {
                RewindHooks.onFieldAccess(target, "pkg/Wave", "value", true, false, "Wave.java", 1);
                publish.run();
            });
            writer.start();
            RewindHooks.threadSleep(50L, "Wave.java", 2);
            observe.run();
            RewindHooks.onFieldAccess(target, "pkg/Wave", "value", false, false, "Wave.java", 3);
            RewindHooks.threadJoin(writer, "Wave.java", 4);
        });
        assertEquals(race, EventLog.readAll(dir.resolve(name).resolve("events.jsonl")).stream()
                .anyMatch(e -> "diag.data_race".equals(e.op) && "pkg.Wave#value".equals(e.res)), name);
    }

    @Test void alreadyCompletedFutures() throws Exception {
        for (String method : new String[]{"get", "timed", "join", "now"}) {
            RewindCompletableFuture<String> cf = new RewindCompletableFuture<>();
            checkRace(method, () -> cf.complete("done"), () -> {
                assertTrue(cf.isDone());
                String result;
                switch (method) {
                    case "get": result = cf.get(); break;
                    case "timed": result = cf.get(0, TimeUnit.SECONDS); break;
                    case "join": result = cf.join(); break;
                    default: result = cf.getNow("absent");
                }
                assertEquals("done", result);
            }, false);
        }
        CompletableFuture<String> plain = new CompletableFuture<>();
        checkRace("plain", () -> RewindHooks.cfComplete(plain, "done"),
                () -> assertEquals("done", RewindHooks.futureGet(plain)), false);
    }

    @Test void readWriteLockEdges() throws Exception {
        for (String mode : new String[]{"read", "failed", "writeRead", "writeWrite"}) {
            RewindReentrantReadWriteLock rw = new RewindReentrantReadWriteLock();
            boolean reader = !mode.startsWith("write");
            checkRace(mode, () -> {
                java.util.concurrent.locks.Lock lock = reader ? rw.readLock() : rw.writeLock();
                lock.lock();
                lock.unlock();
            }, () -> {
                java.util.concurrent.locks.Lock lock = mode.equals("writeWrite") ? rw.writeLock() : rw.readLock();
                assertTrue(lock.tryLock());
                if (mode.equals("failed")) assertFalse(rw.writeLock().tryLock());
                lock.unlock();
            }, reader);
        }
    }

    @Test void stampedLockEdges() throws Exception {
        for (String mode : new String[]{"read", "failed", "failedOptimistic", "writeRead", "writeWrite", "optimistic", "validate"}) {
            RewindStampedLock lock = new RewindStampedLock();
            boolean reader = mode.equals("read") || mode.equals("failed");
            boolean expectRace = reader || mode.equals("failedOptimistic");
            checkRace(mode, () -> {
                if (reader) lock.unlockRead(lock.readLock());
                else if (mode.equals("failedOptimistic")) {
                    lock.unlockWrite(lock.writeLock());
                    lock.writeLock();
                } else lock.unlockWrite(lock.writeLock());
            }, () -> {
                if (mode.equals("failedOptimistic")) {
                    assertEquals(0L, lock.tryOptimisticRead());
                } else if (mode.equals("optimistic") || mode.equals("validate")) {
                    // Nonzero tryOptimisticRead() acquires writeReleaseHb immediately so reads before validate() have HB (U-JVM-04).
                    long stamp = lock.tryOptimisticRead();
                    assertNotEquals(0L, stamp);
                    if (mode.equals("validate")) assertTrue(lock.validate(stamp));
                } else {
                    long stamp = mode.equals("writeWrite") ? lock.writeLock() : lock.readLock();
                    if (mode.equals("failed")) assertEquals(0L, lock.tryWriteLock());
                    lock.unlock(stamp);
                }
            }, expectRace);
        }
    }

    @Test void semaphoreEdges() throws Exception {
        RewindSemaphore sem = new RewindSemaphore(0);
        checkRace("failed", sem::release, () -> assertFalse(sem.tryAcquire(2)), true);
        RewindSemaphore other = new RewindSemaphore(0);
        checkRace("success", other::release, () -> {
            other.acquire();
            other.release();
        }, false);
    }

    private static final class Task implements Runnable, Comparable<Task> {
        final int order;
        Task(int order) { this.order = order; }
        public void run() {}
        public int compareTo(Task other) { return Integer.compare(order, other.order); }
    }

    private static Runnable wrap(Executor executor, Runnable task) {
        return RewindAsyncBoundary.wrapSubmitRunnable(executor, task, "execute", "Wave.java", 4);
    }

    @Test void preservesExecutorArgumentsAndPriority() throws Exception {
        Executor mock = mock(Executor.class);
        Task task = new Task(2);
        session("tasks", () -> {
            Runnable original = wrap(mock, task);
            assertSame(task, original);
            mock.execute(original);
            Executor direct = Runnable::run;
            Runnable a = wrap(direct, task);
            Runnable b = wrap(direct, task);
            assertNotSame(task, a);
            assertEquals(a, task);
            assertEquals(a, b);
            assertEquals(task.hashCode(), a.hashCode());
            PriorityBlockingQueue<Runnable> tasks = new PriorityBlockingQueue<>();
            tasks.add(a);
            Runnable first = wrap(direct, new Task(1));
            tasks.add(first);
            assertSame(first, tasks.remove());
            first.run();
            a.run();
            b.run();
            RunnableFuture<?> future = (RunnableFuture<?>) wrap(direct, new FutureTask<>(() -> "done"));
            future.run();
            assertEquals("done", future.get());
        });
        verify(mock).execute(task);
    }

    private static final class State {
        final State cycle = this;
        int count;
    }

    private static final class Fixture {
        static final State INSTANCE = new State();
    }

    private static final class Ignorer {
        final java.util.function.Predicate<Throwable> predicate;
        Ignorer(java.util.function.Predicate<Throwable> predicate) { this.predicate = predicate; }
    }

    private static final class ResettableFixture {
        static Ignorer IGNORER = new Ignorer(e -> false);
        static java.time.Duration TIMEOUT = java.time.Duration.ofSeconds(10);
        static java.util.concurrent.atomic.AtomicInteger COUNT = new java.util.concurrent.atomic.AtomicInteger(0);
        static java.util.Map<String, String> CACHE = new java.util.HashMap<>();

        static void reset() {
            IGNORER = new Ignorer(e -> false);
            TIMEOUT = java.time.Duration.ofSeconds(10);
            COUNT = new java.util.concurrent.atomic.AtomicInteger(0);
            CACHE = new java.util.HashMap<>();
        }
    }

    @Test void tracksSingletonWithoutDependencyNoise() {
        assertTrue(RewindStaticMutationTracker.isExcludedLoggingClass("org/slf4j/Logger"));
        assertTrue(RewindStaticMutationTracker.isThirdPartyDependencyClass(Test.class, "org/junit/jupiter/api/Test"));
        RewindStaticMutationTracker.registerUserClass(Fixture.class.getName(), Fixture.class.getClassLoader(), false);
        RewindStaticMutationTracker.registerUserClass(ResettableFixture.class.getName(), ResettableFixture.class.getClassLoader(), false);
        try {
            RewindStaticMutationTracker.Snapshot before = RewindStaticMutationTracker.captureSnapshot();
            Fixture.INSTANCE.count++;
            assertTrue(RewindStaticMutationTracker.diff(before, RewindStaticMutationTracker.captureSnapshot(), "change")
                    .stream().anyMatch(s -> s.contains("Fixture.INSTANCE")));

            // Re-allocating equal POJOs, stateless lambdas, Duration, AtomicInteger, and Map in reset()
            // must NOT trigger false-positive static mutation diffs.
            Fixture.INSTANCE.count = 0;
            RewindStaticMutationTracker.Snapshot beforeReset = RewindStaticMutationTracker.captureSnapshot();
            ResettableFixture.reset();
            assertEquals(java.util.Collections.emptyList(),
                    RewindStaticMutationTracker.diff(beforeReset, RewindStaticMutationTracker.captureSnapshot(), "resetTest"));

            // Real value mutations (Duration change, AtomicInteger change, capturing lambda change) MUST still trigger.
            ResettableFixture.TIMEOUT = java.time.Duration.ofSeconds(5);
            ResettableFixture.COUNT.incrementAndGet();
            java.util.List<String> realDiffs = RewindStaticMutationTracker.diff(
                    beforeReset, RewindStaticMutationTracker.captureSnapshot(), "mutateTest");
            assertTrue(realDiffs.stream().anyMatch(s -> s.contains("ResettableFixture.TIMEOUT")),
                    "Expected Duration mutation diff: " + realDiffs);
            assertTrue(realDiffs.stream().anyMatch(s -> s.contains("ResettableFixture.COUNT")),
                    "Expected AtomicInteger mutation diff: " + realDiffs);
        } finally {
            Fixture.INSTANCE.count = 0;
            ResettableFixture.reset();
            RewindStaticMutationTracker.clearRegistry();
        }
    }

    @Test void honorsOverriddenHashAndMapOrder() throws Exception {
        session("hash", () -> {
            Object value = new Object() {
                @Override public int hashCode() { return System.identityHashCode(this); }
            };
            assertEquals(value.hashCode(), RewindHooks.objectHashCode(value));
        });
        assertTrue(RewindHooks.isUnorderedMap(new IdentityHashMap<>()));
        assertTrue(RewindHooks.isUnorderedMap(new WeakHashMap<>()));
        assertTrue(RewindHooks.isUnorderedMap(new Hashtable<>()));
        assertTrue(RewindHooks.isUnorderedMap(Map.of("a", 1)));
        assertFalse(RewindHooks.isUnorderedMap(new LinkedHashMap<>()));
        assertFalse(RewindHooks.isUnorderedMap(new TreeMap<>()));
    }

    @Test void sixtyFifthTaskCanStartWhileOthersBlock() throws Exception {
        session("perTask", () -> {
            ExecutorService pool = RewindHooks.newVirtualThreadPerTaskExecutor();
            RewindCountDownLatch started = new RewindCountDownLatch(65);
            RewindCountDownLatch release = new RewindCountDownLatch(1);
            try {
                for (int i = 0; i < 65; i++) {
                    pool.execute(() -> {
                        started.countDown();
                        try {
                            release.await();
                        } catch (InterruptedException e) {
                            Thread.currentThread().interrupt();
                        }
                    });
                }
                assertTrue(started.await(10, TimeUnit.SECONDS));
            } finally {
                release.countDown();
                pool.shutdown();
                assertTrue(pool.awaitTermination(10, TimeUnit.SECONDS));
            }
        });
    }
}
