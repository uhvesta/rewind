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
 * A2:REP-01 (F-SYNC-48): a REPLAY, and the replay prefix of a FORK, must execute the recorded operations, not only
 * schedule the recorded thread ids. Validated in the JVM against the parent's events.jsonl.
 */
class ReplayPrefixValidationRtTest {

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

    static RewindScheduler.SessionConfig runConfig(Path runDir, long seed) {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = seed;
        cfg.maxSteps = 100_000L;
        return cfg;
    }

    static RewindScheduler.SessionConfig replayConfig(Path runDir, Path parentDir, long seed) {
        RewindScheduler.SessionConfig cfg = runConfig(runDir, seed);
        cfg.mode = RewindScheduler.Mode.REPLAY;
        cfg.parentSchedulePath = parentDir.resolve("schedule.bin");
        cfg.parentEventsPath = parentDir.resolve("events.jsonl");
        return cfg;
    }

    static RewindScheduler.SessionConfig forkConfig(Path runDir, Path parentDir, long seed, long fromStep) {
        RewindScheduler.SessionConfig cfg = replayConfig(runDir, parentDir, seed);
        cfg.mode = RewindScheduler.Mode.FORK;
        cfg.forkFromStep = fromStep;
        return cfg;
    }

    /** Two-thread counter; T0's read site line is a parameter; fails at the end so events.jsonl is written. */
    private static Body counterBodyAt(int line21) {
        return sched -> {
            Object lock = new Object();
            int[] count = {0};
            RewindThread t1 = new RewindThread(() -> {
                RewindHooks.monitorEnter(lock, "Rep.java", 10);
                try {
                    RewindHooks.onFieldAccess("Rep", "count", false, "Rep.java", 11);
                    int v = count[0];
                    RewindHooks.onFieldAccess("Rep", "count", true, "Rep.java", 13);
                    count[0] = v + 1;
                } finally {
                    RewindHooks.monitorExit(lock, "Rep.java", 14);
                }
            });
            t1.start();
            RewindHooks.monitorEnter(lock, "Rep.java", 20);
            try {
                RewindHooks.onFieldAccess("Rep", "count", false, "Rep.java", line21);
                int v = count[0];
                RewindHooks.onFieldAccess("Rep", "count", true, "Rep.java", 23);
                count[0] = v + 1;
            } finally {
                RewindHooks.monitorExit(lock, "Rep.java", 24);
            }
            RewindHooks.threadJoin(t1, "Rep.java", 25);
            for (int i = 0; i < 3; i++) {
                RewindHooks.monitorEnter(lock, "Rep.java", 30);
                RewindHooks.monitorExit(lock, "Rep.java", 31);
            }
            throw new AssertionError("count=" + count[0]);
        };
    }

    @Test
    @Timeout(value = 60, unit = TimeUnit.SECONDS)
    void replayAndForkPrefixThatExecuteADifferentOperationAreDivergence(@TempDir Path dir) throws Exception {
        Path rec = dir.resolve("rec");
        RewindScheduler.SessionResult recorded = runSession(runConfig(rec, 2L), counterBodyAt(21));
        assertEquals("fail", recorded.status);
        assertTrue(Files.isRegularFile(rec.resolve("events.jsonl")));
        List<EventLog.CanonicalEvent> events = EventLog.readAll(rec.resolve("events.jsonl"));
        long changedStep = events.stream().filter(e -> "Rep.java:21".equals(e.loc))
                .mapToLong(e -> e.step).findFirst().orElseThrow(AssertionError::new);
        long fromStep = recorded.steps - 1;
        assertTrue(changedStep < fromStep, "changed=" + changedStep + " from=" + fromStep);

        // Same body: validated prefix, outcome and hash unchanged.
        RewindScheduler.SessionResult replaySame = runSession(
                replayConfig(dir.resolve("replay-same"), rec, 2L), counterBodyAt(21));
        assertEquals("fail", replaySame.status);
        assertEquals(recorded.eventHash, replaySame.eventHash);
        RewindScheduler.SessionResult forkSame = runSession(
                forkConfig(dir.resolve("fork-same"), rec, 5L, fromStep), counterBodyAt(21));
        assertNotEquals("divergence", forkSame.status, forkSame.failure != null ? forkSame.failure.message : "");

        // Same thread pattern, different operation site inside the prefix: divergence at that step.
        RewindScheduler.SessionResult forkChanged = runSession(
                forkConfig(dir.resolve("fork-changed"), rec, 5L, fromStep), counterBodyAt(99));
        assertEquals("divergence", forkChanged.status);
        assertEquals(Long.valueOf(changedStep), forkChanged.failure.divStep);
        assertTrue(forkChanged.failure.divExpected.contains("Rep.java:21"), forkChanged.failure.divExpected);
        assertTrue(forkChanged.failure.divActual.contains("Rep.java:99"), forkChanged.failure.divActual);
        assertTrue(forkChanged.steps <= changedStep + 2, "aborted at the next decision, steps=" + forkChanged.steps);

        RewindScheduler.SessionResult replayChanged = runSession(
                replayConfig(dir.resolve("replay-changed"), rec, 2L), counterBodyAt(99));
        assertEquals("divergence", replayChanged.status);
        assertEquals(Long.valueOf(changedStep), replayChanged.failure.divStep);

        // A difference AFTER the fork point is the experiment, not a divergence.
        RewindScheduler.SessionResult forkBefore = runSession(
                forkConfig(dir.resolve("fork-before"), rec, 5L, changedStep - 1), counterBodyAt(99));
        assertNotEquals("divergence", forkBefore.status,
                forkBefore.failure != null ? forkBefore.failure.message : "");

        // Parent without events.jsonl: nothing to validate against; the session is not failed for it.
        Path noEvents = dir.resolve("rec-no-events");
        Files.createDirectories(noEvents);
        Files.copy(rec.resolve("schedule.bin"), noEvents.resolve("schedule.bin"));
        RewindScheduler.SessionConfig nv = forkConfig(dir.resolve("nv"), noEvents, 5L, fromStep);
        RewindScheduler.SessionResult unvalidated = runSession(nv, counterBodyAt(99));
        assertNotEquals("divergence", unvalidated.status,
                unvalidated.failure != null ? unvalidated.failure.message : "");
    }
}
