package dev.rewind.rt;

import dev.rewind.rt.RewindScheduler.Mode;
import dev.rewind.rt.RewindScheduler.SessionConfig;
import dev.rewind.rt.RewindScheduler.SessionResult;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;

import java.nio.file.Path;

import static org.junit.jupiter.api.Assertions.*;

/**
 * Virtual-clock horizon and progress rules (A2:TIME-01/03/04/06/07).
 */
@Timeout(60)
class VirtualClockHorizonRtTest {

    private interface SessionBody {
        void run(RewindScheduler sched) throws Exception;
    }

    private static SessionResult runSession(SessionConfig cfg, SessionBody body) throws Exception {
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            body.run(sched);
        } catch (Throwable t) {
            err = t;
        }
        return sched.endSession(err);
    }

    private static SessionConfig baseConfig(Path runDir, long seed) {
        SessionConfig cfg = new SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = seed;
        return cfg;
    }

    private static SessionConfig replayConfig(Path runDir, SessionConfig orig) {
        SessionConfig replay = new SessionConfig();
        replay.runDir = runDir;
        replay.mode = Mode.REPLAY;
        replay.seed = orig.seed;
        replay.strategy = orig.strategy;
        replay.depth = orig.depth;
        replay.timeoutVirtualNs = orig.timeoutVirtualNs;
        replay.stepCostNs = orig.stepCostNs;
        replay.maxSteps = orig.maxSteps;
        replay.parentSchedulePath = orig.runDir.resolve("schedule.bin");
        replay.parentEventsPath = orig.runDir.resolve("events.jsonl");
        return replay;
    }

    private static String describe(SessionResult r) {
        return r.status + " steps=" + r.steps + " vt=" + r.virtualTimeNs
                + (r.failure != null ? " failure=" + r.failure.kind + ": " + r.failure.message : "");
    }

    /** Run, then replay twice: both replays must reach the identical outcome, step, virtual time and eventHash. */
    private static SessionResult runAndReplayTwice(Path dir, SessionConfig cfg, SessionBody body) throws Exception {
        SessionResult res = runSession(cfg, body);
        for (int i = 0; i < 2; i++) {
            SessionResult rep = runSession(replayConfig(dir.resolve("replay-" + i), cfg), body);
            assertEquals(res.status, rep.status, "replay " + i + " outcome: " + describe(rep));
            assertEquals(res.steps, rep.steps, "replay " + i + " steps");
            assertEquals(res.virtualTimeNs, rep.virtualTimeNs, "replay " + i + " virtual time");
            assertEquals(res.eventHash, rep.eventHash, "replay " + i + " eventHash");
            if (res.failure != null) {
                assertNotNull(rep.failure);
                assertEquals(res.failure.message, rep.failure.message);
                assertEquals(res.failure.step, rep.failure.step);
            }
        }
        return res;
    }

    private static void sleepQuietly(long ms, int line) {
        try {
            RewindHooks.threadSleep(ms, "VirtualClockHorizonRtTest.java", line);
        } catch (InterruptedException ignored) {
        }
    }

    // ---- A2:TIME-03 / A2:TIME-04: virtual timeout is clamped to the horizon and replays ----

    @Test
    void longChildSleepTimesOutAtHorizonAndReplaysIdentically(@TempDir Path dir) throws Exception {
        SessionConfig cfg = baseConfig(dir.resolve("run"), 7L);
        SessionBody body = sched -> {
            RewindThread sleeper = new RewindThread(() -> sleepQuietly(60_000L, 1));
            sleeper.start();
            RewindHooks.threadJoin(sleeper, "VirtualClockHorizonRtTest.java", 2);
        };
        SessionResult res = runAndReplayTwice(dir, cfg, body);
        assertEquals("timeout", res.status, describe(res));
        assertTrue(res.failure.message.startsWith("virtual timeout exceeded"), describe(res));
        assertEquals(cfg.timeoutVirtualNs, res.virtualTimeNs, "virtual time must stop at the horizon, not overshoot");
    }

    @Test
    void singleThreadLongSleepTimesOutAtHorizonAndReplaysIdentically(@TempDir Path dir) throws Exception {
        SessionConfig cfg = baseConfig(dir.resolve("run"), 8L);
        SessionBody body = sched -> RewindHooks.threadSleep(86_400_000L, "VirtualClockHorizonRtTest.java", 3);
        SessionResult res = runAndReplayTwice(dir, cfg, body);
        assertEquals("timeout", res.status, describe(res));
        assertEquals(cfg.timeoutVirtualNs, res.virtualTimeNs, "a one-day sleep must not move the clock past the horizon");
    }

    @Test
    void reachingHorizonExactlyIsNotATimeout(@TempDir Path dir) throws Exception {
        SessionConfig exact = baseConfig(dir.resolve("exact"), 9L);
        exact.timeoutVirtualNs = 1_000_000_000L;
        SessionResult ok = runSession(exact, sched -> {
            RewindThread sleeper = new RewindThread(() -> sleepQuietly(1_000L, 4));
            sleeper.start();
            RewindHooks.threadJoin(sleeper, "VirtualClockHorizonRtTest.java", 5);
        });
        assertEquals("pass", ok.status, describe(ok));
        assertEquals(1_000_000_000L, ok.virtualTimeNs);

        SessionConfig over = baseConfig(dir.resolve("over"), 9L);
        over.timeoutVirtualNs = 1_000_000_000L;
        SessionResult to = runSession(over, sched -> {
            RewindThread sleeper = new RewindThread(() -> sleepQuietly(1_001L, 6));
            sleeper.start();
            RewindHooks.threadJoin(sleeper, "VirtualClockHorizonRtTest.java", 7);
        });
        assertEquals("timeout", to.status, describe(to));
        assertEquals(1_000_000_000L, to.virtualTimeNs);
    }

    @Test
    void stepCostTimeoutIsClampedAndReplaysIdentically(@TempDir Path dir) throws Exception {
        SessionConfig cfg = baseConfig(dir.resolve("run"), 10L);
        cfg.stepCostNs = 7_000_000L;
        cfg.timeoutVirtualNs = 50_000_000L;
        SessionBody body = sched -> {
            RewindThread other = new RewindThread(() -> RewindHooks.onFieldAccess("S", "x", true, "VirtualClockHorizonRtTest.java", 8));
            other.start();
            RewindHooks.threadJoin(other, "VirtualClockHorizonRtTest.java", 9);
            for (int i = 0; i < 100; i++) {
                RewindHooks.onFieldAccess("S", "y", true, "VirtualClockHorizonRtTest.java", 10);
            }
        };
        SessionResult res = runAndReplayTwice(dir, cfg, body);
        assertEquals("timeout", res.status, describe(res));
        assertEquals(cfg.timeoutVirtualNs, res.virtualTimeNs, "step cost must not overshoot the horizon");
    }

    // ---- A2:TIME-01 / A2:TIME-06: per-thread non-progress escape for ordinary busy-wait loops ----

    private static final class Flag {
        volatile boolean ready;
    }

    private static void spinOnField(Flag flag, int line) {
        while (true) {
            RewindHooks.onFieldAccess(flag, "vt/Flag", "ready", false, true, "VirtualClockHorizonRtTest.java", line);
            if (flag.ready) {
                return;
            }
        }
    }

    private static RewindThread sleeperSetting(Flag flag, long ms, int line) {
        return new RewindThread(() -> {
            sleepQuietly(ms, line);
            RewindHooks.onFieldAccess(flag, "vt/Flag", "ready", true, true, "VirtualClockHorizonRtTest.java", line + 1);
            flag.ready = true;
        });
    }

    @Test
    void volatileReadBusyWaitAdvancesTimeToSleepingSetterAndReplays(@TempDir Path dir) throws Exception {
        SessionConfig cfg = baseConfig(dir.resolve("run"), 21L);
        SessionBody body = sched -> {
            Flag flag = new Flag();
            RewindThread setter = sleeperSetting(flag, 1L, 20);
            setter.start();
            spinOnField(flag, 22);
            RewindHooks.threadJoin(setter, "VirtualClockHorizonRtTest.java", 23);
        };
        SessionResult res = runAndReplayTwice(dir, cfg, body);
        assertEquals("pass", res.status, describe(res));
        assertTrue(res.virtualTimeNs >= 1_000_000L, describe(res));
        assertTrue(res.steps < 2_000L, "escape must fire within a bounded number of steps: " + describe(res));
    }

    @Test
    void loopBackEdgeOnlyBusyWaitAndTwoSpinnersAdvanceTime(@TempDir Path dir) throws Exception {
        SessionConfig cfg = baseConfig(dir.resolve("run"), 22L);
        SessionBody body = sched -> {
            Flag flag = new Flag();
            RewindThread spinner2 = new RewindThread(() -> {
                while (!flag.ready) {
                    RewindHooks.onLoopBackEdge("VirtualClockHorizonRtTest.java:30");
                }
            });
            spinner2.start();
            RewindThread setter = new RewindThread(() -> {
                sleepQuietly(100L, 31);
                RewindHooks.onFieldAccess(flag, "vt/Flag", "ready", true, true, "VirtualClockHorizonRtTest.java", 32);
                flag.ready = true;
            });
            setter.start();
            while (!flag.ready) {
                RewindHooks.onLoopBackEdge("VirtualClockHorizonRtTest.java:33");
            }
            RewindHooks.threadJoin(setter, "VirtualClockHorizonRtTest.java", 34);
            RewindHooks.threadJoin(spinner2, "VirtualClockHorizonRtTest.java", 35);
        };
        SessionResult res = runAndReplayTwice(dir, cfg, body);
        assertEquals("pass", res.status, describe(res));
        assertTrue(res.virtualTimeNs >= 100_000_000L, describe(res));
    }

    @Test
    void timedObjectWaitWakerUnblocksSpinner(@TempDir Path dir) throws Exception {
        SessionConfig cfg = baseConfig(dir.resolve("run"), 23L);
        SessionBody body = sched -> {
            Flag flag = new Flag();
            Object mon = new Object();
            RewindThread waker = new RewindThread(() -> {
                RewindHooks.monitorEnter(mon, "VirtualClockHorizonRtTest.java", 40);
                try {
                    RewindHooks.objectWait(mon, 50L, "VirtualClockHorizonRtTest.java", 41);
                } catch (InterruptedException ignored) {
                } finally {
                    RewindHooks.monitorExit(mon, "VirtualClockHorizonRtTest.java", 42);
                }
                RewindHooks.onFieldAccess(flag, "vt/Flag", "ready", true, true, "VirtualClockHorizonRtTest.java", 43);
                flag.ready = true;
            });
            waker.start();
            spinOnField(flag, 44);
            RewindHooks.threadJoin(waker, "VirtualClockHorizonRtTest.java", 45);
        };
        SessionResult res = runAndReplayTwice(dir, cfg, body);
        assertEquals("pass", res.status, describe(res));
        assertTrue(res.virtualTimeNs >= 50_000_000L, describe(res));
    }

    @Test
    void readOnlyWorkNeverJumpsToFarTimersOrScans(@TempDir Path dir) throws Exception {
        // A 60s keep-alive timer lies beyond the 30s horizon: repeated reads of one field must not move time
        // (and so can never be driven into the virtual timeout).
        SessionConfig cfg = baseConfig(dir.resolve("far"), 24L);
        SessionResult far = runSession(cfg, sched -> {
            RewindThread keepAlive = new RewindThread(() -> sleepQuietly(60_000L, 50));
            keepAlive.setDaemon(true);
            keepAlive.start();
            RewindHooks.threadYield("VirtualClockHorizonRtTest.java", 51);
            for (int i = 0; i < 5_000; i++) {
                RewindHooks.onFieldAccess("S", "cfg", false, "VirtualClockHorizonRtTest.java", 52);
            }
            assertEquals(0L, sched.getVirtualTimeNs());
            keepAlive.interrupt();
            RewindHooks.threadJoin(keepAlive, "VirtualClockHorizonRtTest.java", 53);
        });
        assertEquals("pass", far.status, describe(far));

        // An array scan reads ever-new elements: that is progress, not a busy-wait, even with a near timer pending.
        SessionConfig scanCfg = baseConfig(dir.resolve("scan"), 25L);
        SessionResult scan = runSession(scanCfg, sched -> {
            RewindThread timer = new RewindThread(() -> sleepQuietly(5L, 54));
            timer.start();
            RewindHooks.threadYield("VirtualClockHorizonRtTest.java", 55);
            int[] arr = new int[3_000];
            for (int i = 0; i < arr.length; i++) {
                RewindHooks.beforeArrayRead(arr, i, "VirtualClockHorizonRtTest.java:56");
            }
            assertEquals(0L, sched.getVirtualTimeNs());
            RewindHooks.threadJoin(timer, "VirtualClockHorizonRtTest.java", 57);
        });
        assertEquals("pass", scan.status, describe(scan));
    }

    @Test
    void maxStepsWithSpinningThreadsAndPendingDeadlineReportsLivelock(@TempDir Path dir) throws Exception {
        SessionConfig cfg = baseConfig(dir.resolve("run"), 26L);
        cfg.maxSteps = 3_000L;
        SessionResult res = runSession(cfg, sched -> {
            Flag flag = new Flag();
            RewindThread setter = sleeperSetting(flag, 60_000L, 60);
            setter.setDaemon(true);
            setter.start();
            spinOnField(flag, 62);
        });
        assertNotEquals("pass", res.status, describe(res));
        assertTrue(res.failure.message.startsWith("max_steps exceeded (3000)"), describe(res));
        assertTrue(res.failure.message.contains("livelock"), describe(res));
        assertTrue(res.failure.message.contains("VirtualClockHorizonRtTest.java"), describe(res));
    }

    // ---- A2:TIME-07: tiny-wait acceleration keeps the poller's own deadline and never crosses the horizon ----

    /** Polls parkNanos(10us) until its own nanoTime deadline of 1s (or until flag is set); returns elapsed ns. */
    private static long pollWithOwnDeadline(Flag flag) {
        long start = RewindHooks.nanoTime();
        long deadline = start + 1_000_000_000L;
        while (RewindHooks.nanoTime() < deadline) {
            RewindHooks.onFieldAccess(flag, "vt/Flag", "ready", false, true, "VirtualClockHorizonRtTest.java", 70);
            if (flag.ready) {
                break;
            }
            RewindHooks.parkNanos(10_000L, "VirtualClockHorizonRtTest.java", 71);
        }
        return RewindHooks.nanoTime() - start;
    }

    @Test
    void tinyPollWithOwnDeadlineIsNotStretchedToFarTimersOrTheHorizon(@TempDir Path dir) throws Exception {
        for (long farMs : new long[] {20_000L, 40_000L}) {
            SessionConfig cfg = baseConfig(dir.resolve("far-" + farMs), 31L);
            long[] elapsed = new long[1];
            SessionBody body = sched -> {
                RewindThread far = new RewindThread(() -> sleepQuietly(farMs, 72));
                far.setDaemon(true);
                far.start();
                RewindHooks.threadYield("VirtualClockHorizonRtTest.java", 73);
                elapsed[0] = pollWithOwnDeadline(new Flag());
                far.interrupt();
                RewindHooks.threadJoin(far, "VirtualClockHorizonRtTest.java", 76);
            };
            SessionResult res = runAndReplayTwice(dir.resolve("far-" + farMs + "-rep"), cfg, body);
            assertEquals("pass", res.status, "far=" + farMs + ": " + describe(res));
            assertTrue(elapsed[0] >= 1_000_000_000L && elapsed[0] <= 1_011_000_000L,
                    "own 1s deadline must be honoured within one 10ms stretch, far=" + farMs + " elapsed=" + elapsed[0]);
            assertTrue(res.steps < 5_000L, describe(res));
        }
    }

    @Test
    void tinyPollObservesConditionSetAfterShortSleepDespiteFarTimer(@TempDir Path dir) throws Exception {
        SessionConfig cfg = baseConfig(dir.resolve("run"), 32L);
        long[] elapsed = new long[1];
        SessionResult res = runSession(cfg, sched -> {
            Flag flag = new Flag();
            RewindThread far = new RewindThread(() -> sleepQuietly(30_000L, 74));
            far.setDaemon(true);
            far.start();
            RewindThread setter = sleeperSetting(flag, 5L, 75);
            setter.start();
            elapsed[0] = pollWithOwnDeadline(flag);
            assertTrue(flag.ready, "condition must be observed before the poller's own deadline");
            RewindHooks.threadJoin(setter, "VirtualClockHorizonRtTest.java", 77);
            far.interrupt();
            RewindHooks.threadJoin(far, "VirtualClockHorizonRtTest.java", 78);
        });
        assertEquals("pass", res.status, describe(res));
        assertTrue(elapsed[0] >= 5_000_000L && elapsed[0] < 10_000_000L, "observed at " + elapsed[0]);
    }
}
