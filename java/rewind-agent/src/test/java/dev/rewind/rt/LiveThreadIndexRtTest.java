package dev.rewind.rt;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;

import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.TimeUnit;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;

/**
 * F-PERF-06: exited threads are removed from {@code RewindScheduler}'s live thread index so
 * {@code liveThreadsById} stays bounded across many short-lived threads, and replay matches
 * step-for-step and eventHash-for-eventHash.
 */
@Timeout(value = 60, unit = TimeUnit.SECONDS)
public class LiveThreadIndexRtTest {

    private static final String FILE = "LiveThreadIndexRtTest.java";
    private static final int ROUNDS = 100;

    private record RunSummary(
            RewindScheduler.SessionResult result,
            int counter,
            List<Integer> observedLiveSizes) {
    }

    private static RunSummary runHundredRounds(RewindScheduler.SessionConfig cfg) throws Exception {
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        int[] counter = new int[1];
        Object lock = new Object();
        List<Integer> observedLiveSizes = new ArrayList<>();
        Throwable err = null;
        try {
            for (int round = 0; round < ROUNDS; round++) {
                Runnable worker = () -> {
                    RewindHooks.monitorEnter(lock, FILE, 36);
                    try {
                        counter[0]++;
                    } finally {
                        RewindHooks.monitorExit(lock, FILE, 40);
                    }
                };
                RewindThread t1 = new RewindThread(worker, "r" + round + "-a");
                RewindThread t2 = new RewindThread(worker, "r" + round + "-b");
                t1.start();
                t2.start();
                RewindHooks.threadJoin(t1, FILE, 47);
                RewindHooks.threadJoin(t2, FILE, 48);

                if (round % 10 == 9) {
                    observedLiveSizes.add(sched.liveThreadIndexSizeForTest());
                }
            }
        } catch (Throwable t) {
            err = t;
        }
        RewindScheduler.SessionResult res = sched.endSession(err);
        return new RunSummary(res, counter[0], observedLiveSizes);
    }

    @Test
    void liveThreadIndexDropsExitedThreadsAndReplaysIdentically(@TempDir Path dir) throws Exception {
        Path runDir = dir.resolve("run");
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = 17L;
        cfg.strategy = RewindScheduler.Strategy.PCT;
        cfg.maxSteps = 50_000L;

        RunSummary run = runHundredRounds(cfg);
        assertEquals("pass", run.result().status, "run failure=" + run.result().failure);
        assertEquals(200, run.counter(), "counter across 100 rounds * 2 threads");
        assertEquals(10, run.observedLiveSizes().size(), "periodic live size checks");
        for (int i = 0; i < run.observedLiveSizes().size(); i++) {
            assertEquals(1, run.observedLiveSizes().get(i),
                    "only main thread T0 should remain in liveThreadsById at check " + i);
        }
        assertFalse(run.result().eventHash.isEmpty(), "run eventHash must be non-empty");

        RewindScheduler.SessionConfig replayCfg = new RewindScheduler.SessionConfig();
        replayCfg.runDir = dir.resolve("replay");
        replayCfg.seed = 17L;
        replayCfg.strategy = RewindScheduler.Strategy.PCT;
        replayCfg.maxSteps = 50_000L;
        replayCfg.mode = RewindScheduler.Mode.REPLAY;
        replayCfg.parentSchedulePath = runDir.resolve("schedule.bin");
        replayCfg.parentEventsPath = runDir.resolve("events.jsonl");

        RunSummary replay = runHundredRounds(replayCfg);
        assertEquals("pass", replay.result().status, "replay failure=" + replay.result().failure);
        assertEquals(200, replay.counter(), "replay counter");
        assertEquals(run.observedLiveSizes(), replay.observedLiveSizes(), "replay live sizes");
        assertEquals(run.result().steps, replay.result().steps, "replay steps");
        assertEquals(run.result().eventHash, replay.result().eventHash, "replay eventHash");
    }
}
