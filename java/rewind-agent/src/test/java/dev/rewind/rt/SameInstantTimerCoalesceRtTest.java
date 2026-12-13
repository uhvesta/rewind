package dev.rewind.rt;

import dev.rewind.rt.RewindScheduler.Mode;
import dev.rewind.rt.RewindScheduler.SessionConfig;
import dev.rewind.rt.RewindScheduler.SessionResult;
import dev.rewind.rt.RewindScheduler.Strategy;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;

import java.nio.file.Path;
import java.util.concurrent.ScheduledExecutorService;
import java.util.concurrent.TimeUnit;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;

/**
 * F-SYNC-74: same-instant scheduled tasks wake together and can interleave across threads, exposing
 * lost-update races and replaying deterministically.
 */
class SameInstantTimerCoalesceRtTest {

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

    private static SessionConfig baseConfig(Path runDir, Strategy strategy, long seed) {
        SessionConfig cfg = new SessionConfig();
        cfg.runDir = runDir;
        cfg.strategy = strategy;
        cfg.depth = 3;
        cfg.seed = seed;
        cfg.maxSteps = 50_000L;
        return cfg;
    }

    private static SessionBody scheduledRaceBody(int[] observedHits) {
        return () -> {
            ScheduledExecutorService exec = RewindHooks.newScheduledThreadPool(2);
            int[] hits = new int[1];
            Runnable r = () -> {
                for (int i = 0; i < 3; i++) {
                    RewindHooks.onFieldAccess("ScheduledRace", "hits", false, "SameInstantTimerCoalesceRtTest.java", 54);
                    int v = hits[0];
                    RewindHooks.onFieldAccess("ScheduledRace", "hits", true, "SameInstantTimerCoalesceRtTest.java", 56);
                    hits[0] = v + 1;
                }
            };
            exec.schedule(r, 10L, TimeUnit.MILLISECONDS);
            exec.schedule(r, 10L, TimeUnit.MILLISECONDS);
            exec.shutdown();
            assertTrue(exec.awaitTermination(5L, TimeUnit.SECONDS), "scheduled executor did not terminate");
            observedHits[0] = hits[0];
        };
    }

    @Test
    @Timeout(value = 60, unit = TimeUnit.SECONDS)
    void sameInstantScheduledTasksInterleaveAndExposeLostUpdateRace(@TempDir Path dir) throws Exception {
        Strategy[] strategies = {Strategy.RANDOM, Strategy.PCT};
        for (Strategy strategy : strategies) {
            int lostUpdates = 0;
            int fullUpdates = 0;
            long lostSeed = -1L;
            Path lostDir = null;
            SessionResult lostResult = null;
            int lostHits = -1;

            for (long seed = 0L; seed < 30L; seed++) {
                Path runDir = dir.resolve(strategy.name().toLowerCase() + "-run-" + seed);
                int[] observedHits = new int[1];
                SessionResult res = runSession(baseConfig(runDir, strategy, seed), scheduledRaceBody(observedHits));
                final long s = seed;
                assertEquals("pass", res.status, () -> strategy + " seed " + s + " failed: " + failureMsg(res));
                if (observedHits[0] < 6) {
                    lostUpdates++;
                    if (lostSeed < 0L) {
                        lostSeed = seed;
                        lostDir = runDir;
                        lostResult = res;
                        lostHits = observedHits[0];
                    }
                } else if (observedHits[0] == 6) {
                    fullUpdates++;
                }
            }

            assertTrue(lostUpdates > 0,
                    strategy + ": expected at least one lost-update race across 30 seeds (lost="
                            + lostUpdates + ", full=" + fullUpdates + ")");

            SessionConfig replayCfg = baseConfig(
                    dir.resolve(strategy.name().toLowerCase() + "-replay-" + lostSeed),
                    strategy,
                    lostSeed);
            replayCfg.mode = Mode.REPLAY;
            replayCfg.parentSchedulePath = lostDir.resolve("schedule.bin");
            replayCfg.parentEventsPath = lostDir.resolve("events.jsonl");

            int[] replayHits = new int[1];
            SessionResult replayRes = runSession(replayCfg, scheduledRaceBody(replayHits));
            assertEquals("pass", replayRes.status);
            assertEquals(lostResult.eventHash, replayRes.eventHash);
            assertEquals(lostResult.steps, replayRes.steps);
            assertEquals(lostHits, replayHits[0]);
        }
    }
}
