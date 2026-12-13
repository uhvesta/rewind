package dev.rewind.rt;

import dev.rewind.rt.RewindScheduler.Mode;
import dev.rewind.rt.RewindScheduler.SessionConfig;
import dev.rewind.rt.RewindScheduler.SessionResult;
import dev.rewind.rt.RewindScheduler.Strategy;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;

import java.nio.file.Path;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertTrue;

/**
 * F-SYNC-57: under PCT with depth=1 (0 change points), a progressing thread is not force-preempted at
 * 64 consecutive steps, while a read-only spin loop is still demoted at 64 non-progressing steps.
 */
class PctProgressDemotionRtTest {

    @FunctionalInterface
    private interface SessionBody {
        void run() throws Throwable;
    }

    private static SessionResult runSession(SessionConfig cfg, SessionBody body) throws Exception {
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            body.run();
        } catch (Throwable t) {
            err = t;
        }
        return sched.endSession(err);
    }

    private static String failureMsg(SessionResult res) {
        return res.failure != null ? res.failure.message : null;
    }

    private static SessionConfig pctDepth1Config(Path runDir, long seed) {
        SessionConfig cfg = new SessionConfig();
        cfg.runDir = runDir;
        cfg.strategy = Strategy.PCT;
        cfg.depth = 1;
        cfg.seed = seed;
        cfg.maxSteps = 5000L;
        return cfg;
    }

    private static SessionBody progressingBody(boolean[] preemptedOut) {
        return () -> {
            AtomicBoolean workerRan = new AtomicBoolean(false);
            RewindThread t1 = new RewindThread(() -> {
                RewindHooks.onStep("ProgressWorker", "PctProgressDemotionRtTest.java", 54, "work");
                workerRan.set(true);
            }, "progress-worker");
            t1.start();

            boolean preemptedDuringWork = false;
            for (int i = 0; i < 200; i++) {
                if (workerRan.get()) {
                    preemptedDuringWork = true;
                }
                RewindHooks.onFieldAccess("ProgressTest", "counter", true, "PctProgressDemotionRtTest.java", 64);
            }
            if (workerRan.get()) {
                preemptedDuringWork = true;
            }
            preemptedOut[0] = preemptedDuringWork;
            RewindHooks.threadJoin(t1, "PctProgressDemotionRtTest.java", 70);
        };
    }

    private static SessionBody spinBody() {
        return () -> {
            AtomicBoolean ready = new AtomicBoolean(false);
            RewindThread worker = new RewindThread(() -> {
                RewindHooks.onStep("SpinWorker", "PctProgressDemotionRtTest.java", 78, "ready");
                ready.set(true);
            }, "spin-worker");
            worker.start();

            int iter = 0;
            while (!ready.get() && iter < 250) {
                RewindHooks.onFieldAccess("SpinTest", "flag", false, "PctProgressDemotionRtTest.java", 85);
                iter++;
            }
            assertTrue(ready.get(), "non-progressing spin loop should be demoted so worker sets ready=true");
            RewindHooks.threadJoin(worker, "PctProgressDemotionRtTest.java", 89);
        };
    }

    @Test
    @Timeout(value = 60, unit = TimeUnit.SECONDS)
    void progressingThreadNotForcePreemptedAt64StepsUnderPctDepth1(@TempDir Path dir) throws Exception {
        int unpreemptedCount = 0;
        long unpreemptedSeed = -1L;
        Path unpreemptedDir = null;
        SessionResult unpreemptedResult = null;

        for (long seed = 1L; seed <= 20L; seed++) {
            Path runDir = dir.resolve("progress-run-" + seed);
            boolean[] preempted = new boolean[1];
            SessionResult res = runSession(pctDepth1Config(runDir, seed), progressingBody(preempted));
            final long s = seed;
            assertEquals("pass", res.status, () -> "seed " + s + " failed: " + failureMsg(res));
            if (!preempted[0]) {
                unpreemptedCount++;
                if (unpreemptedSeed < 0L) {
                    unpreemptedSeed = seed;
                    unpreemptedDir = runDir;
                    unpreemptedResult = res;
                }
            }
        }

        assertTrue(unpreemptedCount > 0,
                "expected at least one seed in 1..20 where t0 ran first and completed 200 progressing steps without preemption");

        SessionConfig replayCfg = pctDepth1Config(dir.resolve("progress-replay-" + unpreemptedSeed), unpreemptedSeed);
        replayCfg.mode = Mode.REPLAY;
        replayCfg.parentSchedulePath = unpreemptedDir.resolve("schedule.bin");
        replayCfg.parentEventsPath = unpreemptedDir.resolve("events.jsonl");

        boolean[] replayPreempted = new boolean[1];
        SessionResult replayRes = runSession(replayCfg, progressingBody(replayPreempted));
        assertEquals("pass", replayRes.status);
        assertEquals(unpreemptedResult.eventHash, replayRes.eventHash);
        assertFalse(replayPreempted[0]);
    }

    @Test
    @Timeout(value = 60, unit = TimeUnit.SECONDS)
    void spinLoopIsDemotedUnderPctDepth1(@TempDir Path dir) throws Exception {
        Path seed1Dir = null;
        SessionResult seed1Result = null;

        for (long seed = 1L; seed <= 10L; seed++) {
            Path runDir = dir.resolve("spin-run-" + seed);
            SessionResult res = runSession(pctDepth1Config(runDir, seed), spinBody());
            final long s = seed;
            assertEquals("pass", res.status, () -> "seed " + s + " failed: " + failureMsg(res));
            if (seed == 1L) {
                seed1Dir = runDir;
                seed1Result = res;
            }
        }

        SessionConfig replayCfg = pctDepth1Config(dir.resolve("spin-replay-1"), 1L);
        replayCfg.mode = Mode.REPLAY;
        replayCfg.parentSchedulePath = seed1Dir.resolve("schedule.bin");
        replayCfg.parentEventsPath = seed1Dir.resolve("events.jsonl");

        SessionResult replayRes = runSession(replayCfg, spinBody());
        assertEquals("pass", replayRes.status);
        assertEquals(seed1Result.eventHash, replayRes.eventHash);
    }
}
