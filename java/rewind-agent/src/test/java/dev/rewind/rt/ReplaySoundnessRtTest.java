package dev.rewind.rt;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;

import java.nio.file.Files;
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


    // ---- A2:REP-02 (F-SYNC-45): replay must consume the whole recorded schedule ----

    private static Body counterBody(boolean tailSyncOps, boolean failAtEnd) {
        return sched -> {
            Object lock = new Object();
            int[] count = {0};
            RewindThread t1 = new RewindThread(() -> {
                RewindHooks.monitorEnter(lock, "Rep.java", 10);
                try {
                    RewindHooks.onFieldAccess("Rep", "count", false, "Rep.java", 11);
                    int v = count[0];
                    RewindHooks.onStep("Rep", "Rep.java", 12, "line");
                    RewindHooks.onFieldAccess("Rep", "count", true, "Rep.java", 13);
                    count[0] = v + 1;
                } finally {
                    RewindHooks.monitorExit(lock, "Rep.java", 14);
                }
            });
            t1.start();
            RewindHooks.monitorEnter(lock, "Rep.java", 20);
            try {
                RewindHooks.onFieldAccess("Rep", "count", false, "Rep.java", 21);
                int v = count[0];
                RewindHooks.onStep("Rep", "Rep.java", 22, "line");
                RewindHooks.onFieldAccess("Rep", "count", true, "Rep.java", 23);
                count[0] = v + 1;
            } finally {
                RewindHooks.monitorExit(lock, "Rep.java", 24);
            }
            RewindHooks.threadJoin(t1, "Rep.java", 25);
            if (tailSyncOps) {
                for (int i = 0; i < 3; i++) {
                    RewindHooks.monitorEnter(lock, "Rep.java", 30);
                    RewindHooks.monitorExit(lock, "Rep.java", 31);
                }
            }
            if (failAtEnd) {
                throw new AssertionError("count=" + count[0]);
            }
        };
    }

    private static final Body DEADLOCK_BODY = sched -> {
        Object a = new Object();
        RewindHooks.monitorEnter(a, "Dl.java", 5);
        RewindThread t1 = new RewindThread(() -> {
            RewindHooks.monitorEnter(a, "Dl.java", 7);
            RewindHooks.monitorExit(a, "Dl.java", 8);
        });
        t1.start();
        RewindHooks.threadJoin(t1, "Dl.java", 10);
        RewindHooks.monitorExit(a, "Dl.java", 11);
    };

    private static final Body TWO_THREAD_SPIN_BODY = sched -> {
        RewindThread t1 = new RewindThread(() -> {
            for (long i = 0; i < LOOP_CAP; i++) {
                RewindHooks.onStep("Sp", "Sp.java", 3, "line");
            }
        });
        t1.start();
        for (long i = 0; i < LOOP_CAP; i++) {
            RewindHooks.onStep("Sp", "Sp.java", 6, "line");
        }
        RewindHooks.threadJoin(t1, "Sp.java", 8);
    };

    private static final Body VIRTUAL_TIMEOUT_BODY = sched -> {
        RewindThread t1 = new RewindThread(() -> {
            try {
                RewindHooks.threadSleep(120_000L, "Vt.java", 3);
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
            }
        });
        t1.start();
        RewindHooks.threadJoin(t1, "Vt.java", 6);
    };

    @Test
    @Timeout(value = 60, unit = TimeUnit.SECONDS)
    void replayThatEndsBeforeConsumingTheRecordedScheduleIsDivergence(@TempDir Path dir) throws Exception {
        Path rec = dir.resolve("rec");
        RewindScheduler.SessionResult recorded = runSession(runConfig(rec, 11L, 100_000L), counterBody(true, false));
        assertEquals("pass", recorded.status);
        RewindScheduler.SessionResult early = runSession(
                replayConfig(dir.resolve("early"), rec, 11L, 100_000L), counterBody(false, false));
        assertEquals("divergence", early.status, "replay that skipped recorded steps must not pass");
        assertNotNull(early.failure);
        assertEquals("divergence", early.failure.kind);
        assertNotNull(early.failure.divStep);
        assertTrue(early.failure.divExpected.contains("unconsumed"), early.failure.divExpected);
        assertTrue(early.steps < recorded.steps);
    }

    @Test
    @Timeout(value = 60, unit = TimeUnit.SECONDS)
    void replayOfEveryTerminalKindConsumesTheScheduleAndMatches(@TempDir Path dir) throws Exception {
        Object[][] cases = {
                {"pass", counterBody(true, false), 100_000L},
                {"assert", counterBody(true, true), 100_000L},
                {"deadlock", DEADLOCK_BODY, 100_000L},
                {"maxsteps", TWO_THREAD_SPIN_BODY, 500L},
                {"vtimeout", VIRTUAL_TIMEOUT_BODY, 100_000L},
        };
        for (Object[] c : cases) {
            String name = (String) c[0];
            Body body = (Body) c[1];
            long maxSteps = (Long) c[2];
            for (long seed = 1L; seed <= 3L; seed++) {
                Path rec = dir.resolve(name + "-" + seed);
                RewindScheduler.SessionConfig rc = runConfig(rec, seed, maxSteps);
                rc.timeoutVirtualNs = 30_000_000_000L;
                RewindScheduler.SessionResult recorded = runSession(rc, body);
                RewindScheduler.SessionConfig pc = replayConfig(dir.resolve(name + "-" + seed + "-replay"), rec, seed, maxSteps);
                pc.timeoutVirtualNs = 30_000_000_000L;
                RewindScheduler.SessionResult replay = runSession(pc, body);
                String ctx = name + " seed " + seed + " recorded=" + recorded.status
                        + (recorded.failure != null ? " (" + recorded.failure.message + ")" : "")
                        + " replay=" + replay.status
                        + (replay.failure != null ? " (" + replay.failure.message + ")" : "");
                assertNotEquals("divergence", replay.status, ctx);
                assertEquals(recorded.status, replay.status, ctx);
                assertEquals(recorded.steps, replay.steps, ctx);
                assertEquals(recorded.eventHash, replay.eventHash, ctx);
            }
        }
    }

    static RewindScheduler.SessionConfig forkConfig(Path runDir, Path parentDir, long seed, long fromStep) {
        RewindScheduler.SessionConfig cfg = replayConfig(runDir, parentDir, seed, 100_000L);
        cfg.mode = RewindScheduler.Mode.FORK;
        cfg.forkFromStep = fromStep;
        return cfg;
    }

    @Test
    @Timeout(value = 60, unit = TimeUnit.SECONDS)
    void forkPrefixThatEndsEarlyIsDivergenceWhenAPrefixCheckIsRequested(@TempDir Path dir) throws Exception {
        Path rec = dir.resolve("rec");
        RewindScheduler.SessionResult recorded = runSession(runConfig(rec, 11L, 100_000L), counterBody(true, true));
        assertEquals("fail", recorded.status);
        assertTrue(Files.isRegularFile(rec.resolve("events.jsonl")), "failing parent writes events.jsonl");
        long from = ScheduleCodec.read(rec.resolve("schedule.bin")).records.size();
        assertTrue(from > 6L, "records=" + from);

        RewindScheduler.SessionResult same = runSession(
                forkConfig(dir.resolve("same"), rec, 11L, from), counterBody(true, true));
        assertEquals("fail", same.status, "fork that follows the whole prefix keeps its own outcome");

        // The parent's events.jsonl requests the prefix check: a child that ends before step `from` diverged.
        RewindScheduler.SessionResult early = runSession(
                forkConfig(dir.resolve("early"), rec, 11L, from), counterBody(false, true));
        assertEquals("divergence", early.status);
        assertTrue(early.failure.divExpected.contains("unconsumed"), early.failure.divExpected);
        assertTrue(early.failure.divActual.contains("fail"), early.failure.divActual);

        // A forced step requests it too (prove/exhaustive): the forced choice was never made.
        RewindScheduler.SessionConfig forced = forkConfig(dir.resolve("forced"), rec, 11L, from);
        forced.parentEventsPath = dir.resolve("absent").resolve("events.jsonl");
        forced.forcedStep = from;
        forced.forcedTid = 0;
        RewindScheduler.SessionResult forcedEarly = runSession(forced, counterBody(false, true));
        assertEquals("divergence", forcedEarly.status);

        // A reduced-schedule candidate (minimize mode b: no parent events, no forced step) may fail earlier than
        // its prefix end: that is a shorter reproduction, not a divergence.
        RewindScheduler.SessionConfig reduced = forkConfig(dir.resolve("reduced"), rec, 11L, from);
        reduced.parentEventsPath = dir.resolve("absent").resolve("events.jsonl");
        RewindScheduler.SessionResult reducedEarly = runSession(reduced, counterBody(false, true));
        assertEquals("fail", reducedEarly.status);
    }
}
