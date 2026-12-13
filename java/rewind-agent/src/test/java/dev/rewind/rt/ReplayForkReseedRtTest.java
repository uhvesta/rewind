package dev.rewind.rt;

import dev.rewind.agent.RewindRunner;
import dev.rewind.rt.RewindScheduler.Mode;
import dev.rewind.rt.RewindScheduler.SessionConfig;
import dev.rewind.rt.RewindScheduler.SessionResult;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;

import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Collections;
import java.util.HashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.TimeUnit;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertTrue;

/**
 * F-SYNC-49: replaying a forked child with {@code replayReseedAfterStep} reproduces post-fork PRNG
 * draws and event hashes bit-for-bit.
 */
class ReplayForkReseedRtTest {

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

    private static SessionBody mathRandomBody(List<Double> drawsOut) {
        return () -> {
            List<Double> syncDraws = Collections.synchronizedList(drawsOut);
            RewindThread worker = new RewindThread(() -> {
                for (int i = 0; i < 3; i++) {
                    RewindHooks.onFieldAccess("ForkReseedTest", "workerField", true, "ReplayForkReseedRtTest.java", 49);
                }
                syncDraws.add(RewindHooks.mathRandom());
            }, "fork-reseed-worker");
            worker.start();

            for (int i = 0; i < 3; i++) {
                RewindHooks.onFieldAccess("ForkReseedTest", "mainField", true, "ReplayForkReseedRtTest.java", 56);
            }
            syncDraws.add(RewindHooks.mathRandom());
            RewindHooks.threadJoin(worker, "ReplayForkReseedRtTest.java", 59);

            for (int i = 0; i < 5; i++) {
                RewindHooks.onFieldAccess("ForkReseedTest", "postForkField", true, "ReplayForkReseedRtTest.java", 62);
            }
            for (int i = 0; i < 4; i++) {
                syncDraws.add(RewindHooks.mathRandom());
            }
        };
    }

    @Test
    @Timeout(value = 60, unit = TimeUnit.SECONDS)
    void forkChildUsingMathRandomAfterForkReplaysIdenticallyWithReplayReseedAfterStep(@TempDir Path dir)
            throws Exception {
        Path parentDir = dir.resolve("parent");
        SessionConfig parentCfg = new SessionConfig();
        parentCfg.runDir = parentDir;
        parentCfg.mode = Mode.RUN;
        parentCfg.seed = 100L;
        parentCfg.maxSteps = 50_000L;

        List<Double> parentDraws = new ArrayList<>();
        SessionResult parentRes = runSession(parentCfg, mathRandomBody(parentDraws));
        assertEquals("pass", parentRes.status, () -> failureMsg(parentRes));
        assertTrue(parentRes.steps >= 6L, "expected parentRes.steps >= 6, got " + parentRes.steps);

        Path childDir = dir.resolve("child");
        SessionConfig childCfg = new SessionConfig();
        childCfg.runDir = childDir;
        childCfg.mode = Mode.FORK;
        childCfg.seed = 999L;
        childCfg.forkFromStep = 4L;
        childCfg.maxSteps = 50_000L;
        childCfg.parentSchedulePath = parentDir.resolve("schedule.bin");
        childCfg.parentEventsPath = parentDir.resolve("events.jsonl");

        List<Double> childDraws = new ArrayList<>();
        SessionResult childRes = runSession(childCfg, mathRandomBody(childDraws));
        assertEquals("pass", childRes.status, () -> failureMsg(childRes));
        assertEquals(6, childDraws.size());

        Path replayDir = dir.resolve("replay");
        SessionConfig replayCfg = new SessionConfig();
        replayCfg.runDir = replayDir;
        replayCfg.mode = Mode.REPLAY;
        replayCfg.seed = 999L;
        replayCfg.replayReseedAfterStep = 4L;
        replayCfg.maxSteps = 50_000L;
        replayCfg.parentSchedulePath = childDir.resolve("schedule.bin");
        replayCfg.parentEventsPath = childDir.resolve("events.jsonl");

        List<Double> replayDraws = new ArrayList<>();
        SessionResult replayRes = runSession(replayCfg, mathRandomBody(replayDraws));
        assertEquals("pass", replayRes.status, () -> failureMsg(replayRes));
        assertEquals(childRes.eventHash, replayRes.eventHash);
        assertEquals(childRes.steps, replayRes.steps);
        assertEquals(childDraws, replayDraws);
    }

    @Test
    void runnerBuildConfigParsesReplayReseedAfterStep() {
        Map<String, Object> map = new HashMap<>();
        map.put("mode", "replay");
        map.put("seed", 999L);
        map.put("replayReseedAfterStep", 42L);

        SessionConfig cfg = RewindRunner.buildConfig(map);
        assertEquals(Mode.REPLAY, cfg.mode);
        assertEquals(999L, cfg.seed);
        assertEquals(Long.valueOf(42L), cfg.replayReseedAfterStep);
    }
}
