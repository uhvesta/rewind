package dev.rewind.rt;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.Future;
import java.util.concurrent.TimeUnit;

import static org.junit.jupiter.api.Assertions.*;

/**
 * A2:JMM-11 for RewindExecutor (and RewindTimer, which runs on it): the executor's internal lock must not
 * create happens-before. Only submit -> run, completion -> Future.get(), and worker exits -> a successful
 * awaitTermination() are edges. Same paired shape as {@link JmmPrimitiveHbTest}.
 */
class JmmExecutorHbTest {
    @TempDir Path dir;

    private interface Body {
        void run(Object target) throws Exception;
    }

    private final List<String> wrong = new ArrayList<>();

    private static void write(Object target, int line) {
        JmmPrimitiveHbTest.write(target, line);
    }

    private static void read(Object target, int line) {
        JmmPrimitiveHbTest.read(target, line);
    }

    private static void sleep(long ms) throws InterruptedException {
        JmmPrimitiveHbTest.sleep(ms);
    }

    private void check(String name, boolean race, Body body) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve(name);
        cfg.detectRaces = true;
        cfg.seed = 13L;
        RewindScheduler scheduler = RewindScheduler.startSession(cfg);
        RewindScheduler.SessionResult result;
        try {
            body.run(new Object());
        } finally {
            result = scheduler.endSession(null);
        }
        assertEquals("pass", result.status, name);
        boolean actual = EventLog.readAll(dir.resolve(name).resolve("events.jsonl")).stream()
                .anyMatch(e -> "diag.data_race".equals(e.op) && "pkg.Jmm#value".equals(e.res));
        if (actual != race) {
            wrong.add(name + (race ? ": race NOT reported (invented happens-before)" : ": race reported (missing happens-before)"));
        }
    }

    private void assertNoMismatch() {
        assertTrue(wrong.isEmpty(), String.join("\n", wrong));
    }

    @Test void rewindExecutor() throws Exception {
        check("execSubmitRuns", false, target -> {
            RewindExecutor exec = new RewindExecutor(2, null);
            write(target, 1);
            Future<?> f = exec.submit(() -> read(target, 2));
            f.get();
            exec.shutdown();
        });
        check("execGet", false, target -> {
            RewindExecutor exec = new RewindExecutor(2, null);
            Future<?> f = exec.submit(() -> write(target, 1));
            f.get();
            read(target, 2);
            exec.shutdown();
        });
        check("execExecuteRuns", false, target -> {
            RewindExecutor exec = new RewindExecutor(1, null);
            exec.execute(() -> { });
            sleep(50L);
            write(target, 1);
            RewindCountDownLatch done = new RewindCountDownLatch(1);
            exec.execute(() -> {
                read(target, 2);
                done.countDown();
            });
            done.await();
            exec.shutdown();
        });
        check("execAwaitTerminationFalse", true, target -> {
            RewindExecutor exec = new RewindExecutor(1, null);
            exec.execute(() -> write(target, 1));
            sleep(50L);
            assertFalse(exec.awaitTermination(0L, TimeUnit.MILLISECONDS));
            read(target, 2);
            exec.shutdown();
        });
        check("execAwaitTerminationTrue", false, target -> {
            RewindExecutor exec = new RewindExecutor(1, null);
            exec.execute(() -> write(target, 1));
            exec.shutdown();
            assertTrue(exec.awaitTermination(1L, TimeUnit.SECONDS));
            read(target, 2);
        });
        assertNoMismatch();
    }

    @Test void timer() throws Exception {
        check("timerScheduleRuns", false, target -> {
            RewindTimer timer = new RewindTimer();
            RewindCountDownLatch done = new RewindCountDownLatch(1);
            write(target, 1);
            timer.schedule(new java.util.TimerTask() {
                @Override public void run() {
                    read(target, 2);
                    done.countDown();
                }
            }, 10L);
            done.await();
            timer.cancel();
        });
        check("timerPurge", true, target -> {
            RewindTimer timer = new RewindTimer();
            timer.schedule(new java.util.TimerTask() {
                @Override public void run() {
                    write(target, 1);
                }
            }, 10L);
            sleep(50L);
            assertEquals(0, timer.purge());
            read(target, 2);
            timer.cancel();
        });
        assertNoMismatch();
    }
}
