package dev.rewind.rt;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;

import java.nio.file.Path;
import java.util.List;
import java.util.concurrent.TimeUnit;

import static org.junit.jupiter.api.Assertions.*;

/**
 * Step budget and replay soundness (campaign SYNC: A2:TIME-02, A2:REP-01/02/04/08).
 */
class ReplaySoundnessRtTest {

    interface Body {
        void run(RewindScheduler sched) throws Throwable;
    }

    static RewindScheduler.SessionResult runSession(RewindScheduler.SessionConfig cfg, Body body) throws Exception {
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            body.run(sched);
        } catch (Throwable t) {
            err = t;
        }
        return sched.endSession(err);
    }

    static RewindScheduler.SessionConfig runConfig(Path runDir, long seed, long maxSteps) {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = seed;
        cfg.maxSteps = maxSteps;
        return cfg;
    }

    static RewindScheduler.SessionConfig replayConfig(Path runDir, Path parentDir, long seed, long maxSteps) {
        RewindScheduler.SessionConfig cfg = runConfig(runDir, seed, maxSteps);
        cfg.mode = RewindScheduler.Mode.REPLAY;
        cfg.parentSchedulePath = parentDir.resolve("schedule.bin");
        cfg.parentEventsPath = parentDir.resolve("events.jsonl");
        return cfg;
    }

    // Hard cap so a regression fails instead of hanging: 4096 fast hooks per step * 2000 steps ~ 8.2M.
    private static final long LOOP_CAP = 200_000_000L;

    private static final Body LOOP_BACKEDGE_FOREVER = sched -> {
        for (long i = 0; i < LOOP_CAP; i++) {
            RewindHooks.onLoopBackEdge("Spin.java:7");
        }
        fail("single-thread loop was never stopped by max_steps");
    };

    private static final Body FIELD_LOOP_FOREVER = sched -> {
        for (long i = 0; i < LOOP_CAP; i++) {
            RewindHooks.onFieldAccess("Spin", "flag", false, "Spin.java", 9);
        }
        fail("single-thread field-read loop was never stopped by max_steps");
    };

    private static final Body LOOP_AFTER_OTHER_THREAD_EXITS = sched -> {
        RewindThread t = new RewindThread(() -> RewindHooks.onStep("Spin", "Spin.java", 3, "line"));
        t.start();
        RewindHooks.threadJoin(t, "Spin.java", 4);
        for (long i = 0; i < LOOP_CAP; i++) {
            RewindHooks.onLoopBackEdge("Spin.java:7");
        }
        fail("loop after other threads exited was never stopped by max_steps");
    };

    private static void assertMaxStepsTimeout(RewindScheduler.SessionResult res, long maxSteps) {
        assertEquals("timeout", res.status, "status");
        assertNotNull(res.failure);
        assertEquals("max_steps exceeded (" + maxSteps + ")", res.failure.message);
        assertNotNull(res.failure.step);
    }

    @Test
    @Timeout(value = 60, unit = TimeUnit.SECONDS)
    void singleThreadLoopsCannotEvadeMaxStepsAndTimeoutIsDeterministicAndReplays(@TempDir Path dir) throws Exception {
        Body[] bodies = {LOOP_BACKEDGE_FOREVER, FIELD_LOOP_FOREVER, LOOP_AFTER_OTHER_THREAD_EXITS};
        for (int b = 0; b < bodies.length; b++) {
            long maxSteps = 2000L;
            Path r1 = dir.resolve("b" + b + "-r1");
            Path r2 = dir.resolve("b" + b + "-r2");
            RewindScheduler.SessionResult first = runSession(runConfig(r1, 5L, maxSteps), bodies[b]);
            RewindScheduler.SessionResult second = runSession(runConfig(r2, 5L, maxSteps), bodies[b]);
            assertMaxStepsTimeout(first, maxSteps);
            assertMaxStepsTimeout(second, maxSteps);
            assertEquals(first.failure.step, second.failure.step, "body " + b + ": same terminal step");
            assertEquals(first.eventHash, second.eventHash, "body " + b + ": same eventHash");
            List<EventLog.CanonicalEvent> events = EventLog.readAll(r1.resolve("events.jsonl"));
            assertTrue(events.stream().anyMatch(e -> e.kind == EventLog.EventKind.TIMEOUT && "max_steps".equals(e.op)),
                    "body " + b + ": TIMEOUT max_steps event recorded");

            RewindScheduler.SessionResult replay = runSession(
                    replayConfig(dir.resolve("b" + b + "-replay"), r1, 5L, maxSteps), bodies[b]);
            assertMaxStepsTimeout(replay, maxSteps);
            assertEquals(first.failure.step, replay.failure.step, "body " + b + ": replay terminal step");
            assertEquals(first.eventHash, replay.eventHash, "body " + b + ": replay eventHash");
        }
    }

    @Test
    @Timeout(value = 60, unit = TimeUnit.SECONDS)
    void singleThreadFastPathWorkWithinBudgetKeepsStepsAndHash(@TempDir Path dir) throws Exception {
        // 1M fast-skipped hooks cost ~244 budget steps: well within 100_000, and nothing is emitted for them.
        Body body = sched -> {
            for (int i = 0; i < 1_000_000; i++) {
                RewindHooks.onLoopBackEdge("Spin.java:7");
            }
            Object mon = new Object();
            RewindHooks.monitorEnter(mon, "Spin.java", 10);
            RewindHooks.monitorExit(mon, "Spin.java", 11);
        };
        RewindScheduler.SessionResult withWork = runSession(runConfig(dir.resolve("a"), 3L, 100_000L), body);
        RewindScheduler.SessionResult noWork = runSession(runConfig(dir.resolve("b"), 3L, 100_000L), sched -> {
            Object mon = new Object();
            RewindHooks.monitorEnter(mon, "Spin.java", 10);
            RewindHooks.monitorExit(mon, "Spin.java", 11);
        });
        assertEquals("pass", withWork.status);
        assertEquals("pass", noWork.status);
        assertEquals(noWork.steps, withWork.steps, "fast-path work does not change step numbering");
        assertEquals(noWork.eventHash, withWork.eventHash, "fast-path work does not change eventHash");
    }
}
