package dev.rewind.rt;

import dev.rewind.agent.RewindRunner;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import java.nio.file.Path;
import java.util.List;
import java.util.Map;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.locks.Condition;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNotEquals;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertTrue;

class WakeupAndPctSyncTest {

    private static final class RunOutcome {
        final RewindScheduler.SessionResult result;
        final Throwable failure;

        RunOutcome(RewindScheduler.SessionResult result, Throwable failure) {
            this.result = result;
            this.failure = failure;
        }
    }

    @Test
    void strategyParsingSupportsWakeupAndPctSyncAliases() {
        assertEquals(RewindScheduler.Strategy.PCT, RewindScheduler.parseStrategy(null));
        assertEquals(RewindScheduler.Strategy.PCT, RewindScheduler.parseStrategy(""));
        assertEquals(RewindScheduler.Strategy.PCT, RewindScheduler.parseStrategy("pct"));
        assertEquals(RewindScheduler.Strategy.RANDOM, RewindScheduler.parseStrategy("random"));
        assertEquals(RewindScheduler.Strategy.WAKEUP, RewindScheduler.parseStrategy("wakeup"));
        assertEquals(RewindScheduler.Strategy.WAKEUP, RewindScheduler.parseStrategy("WAKEUP"));
        assertEquals(RewindScheduler.Strategy.PCT_SYNC, RewindScheduler.parseStrategy("pct-sync"));
        assertEquals(RewindScheduler.Strategy.PCT_SYNC, RewindScheduler.parseStrategy("pct_sync"));
        assertEquals(RewindScheduler.Strategy.PCT_SYNC, RewindScheduler.parseStrategy("PCT-SYNC"));

        RewindScheduler.SessionConfig wakeupCfg = RewindRunner.buildConfig(Map.of("strategy", "wakeup"));
        assertEquals(RewindScheduler.Strategy.WAKEUP, wakeupCfg.strategy);

        RewindScheduler.SessionConfig pctSyncCfg = RewindRunner.buildConfig(Map.of("strategy", "pct-sync"));
        assertEquals(RewindScheduler.Strategy.PCT_SYNC, pctSyncCfg.strategy);

        RewindScheduler.SessionConfig pctSyncUnderscoreCfg = RewindRunner.buildConfig(Map.of("strategy", "pct_sync"));
        assertEquals(RewindScheduler.Strategy.PCT_SYNC, pctSyncUnderscoreCfg.strategy);
    }

    @Test
    void syncStepCountsSyncAndSharedMemoryOnly(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("sync-step");
        cfg.strategy = RewindScheduler.Strategy.PCT_SYNC;
        cfg.seed = 0L;

        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            RewindReentrantLock lock = new RewindReentrantLock();
            Condition cond = lock.newCondition();
            boolean[] ready = {false};
            boolean[] go = {false};

            RewindThread waiter = new RewindThread(() -> {
                lock.lock();
                try {
                    ready[0] = true;
                    cond.signal();
                    while (!go[0]) {
                        try {
                            cond.await();
                        } catch (InterruptedException e) {
                            Thread.currentThread().interrupt();
                            return;
                        }
                    }
                } finally {
                    lock.unlock();
                }
            });
            waiter.start();

            lock.lock();
            try {
                while (!ready[0]) {
                    cond.await();
                }
            } finally {
                lock.unlock();
            }

            // While waiter is blocked, liveThreadCount == 2 so checkStep is active.
            // 500 thread-local STEP ("line") events must NOT increment syncStep!
            long stepBeforeLocal = sched.getStep();
            long syncStepBeforeLocal = sched.getSyncStep();
            for (int i = 0; i < 500; i++) {
                RewindHooks.onStep("SyncStepTest", "SyncStepTest.java", 10, "line");
            }
            assertEquals(stepBeforeLocal + 500L, sched.getStep());
            assertEquals(syncStepBeforeLocal, sched.getSyncStep());

            // Shared-memory MEM_WRITE / MEM_READ must increment syncStep
            RewindHooks.onFieldAccess("SyncStepTest", "shared", true, "SyncStepTest.java", 20);
            assertEquals(syncStepBeforeLocal + 1L, sched.getSyncStep());
            RewindHooks.onFieldAccess("SyncStepTest", "shared", false, "SyncStepTest.java", 21);
            assertEquals(syncStepBeforeLocal + 2L, sched.getSyncStep());

            // Monitor TRY + ACQUIRE + RELEASE must increment syncStep
            Object mon = new Object();
            RewindHooks.monitorEnter(mon, "SyncStepTest.java", 30);
            assertEquals(syncStepBeforeLocal + 4L, sched.getSyncStep()); // SYNC_TRY + SYNC_ACQUIRE
            RewindHooks.monitorExit(mon, "SyncStepTest.java", 31);
            assertEquals(syncStepBeforeLocal + 5L, sched.getSyncStep()); // SYNC_RELEASE

            // Lock + Condition.signal + Unlock + Join must increment syncStep
            long beforeSignalLock = sched.getSyncStep();
            lock.lock();
            go[0] = true;
            cond.signal();
            lock.unlock();
            RewindHooks.threadJoin(waiter, "SyncStepTest.java", 40);
            assertTrue(sched.getSyncStep() > beforeSignalLock + 3L);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            assertEquals("pass", res.status);
        }
    }

    @Test
    void wakeupCatchesConditionSignalNeedleInHaystackAndReplaysDeterministically(@TempDir Path dir) throws Exception {
        // Seed 0 must catch the immediate post-signal/unlock race immediately.
        Path seed0Dir = dir.resolve("wakeup-cond-seed0");
        RunOutcome seed0 = runConditionNeedleRace(seed0Dir, RewindScheduler.Mode.RUN,
                RewindScheduler.Strategy.WAKEUP, 0L, 3, null);
        assertNotNull(seed0.failure, "wakeup seed=0 must catch the Condition.signal race immediately");
        assertTrue(seed0.failure.getMessage().contains("shared=1"),
                "Unexpected failure: " + seed0.failure.getMessage());
        assertEquals("fail", seed0.result.status);
        assertNotEquals("", seed0.result.eventHash);

        // Replay must reproduce the exact failure and identical SHA-256 eventHash.
        RunOutcome replay = runConditionNeedleRace(dir.resolve("wakeup-cond-replay"), RewindScheduler.Mode.REPLAY,
                RewindScheduler.Strategy.WAKEUP, 0L, 3, seed0Dir.resolve("schedule.bin"));
        assertNotNull(replay.failure);
        assertEquals("fail", replay.result.status);
        assertEquals(seed0.result.eventHash, replay.result.eventHash);

        // Multi-seed exploration (seeds 1..20) must explore BOTH failing (immediate) and passing (deferred) runs.
        int failures = 0;
        int passes = 0;
        for (long seed = 1L; seed <= 20L; seed++) {
            RunOutcome out = runConditionNeedleRace(dir.resolve("wakeup-cond-seed" + seed),
                    RewindScheduler.Mode.RUN, RewindScheduler.Strategy.WAKEUP, seed, 3, null);
            if (out.failure != null) {
                failures++;
            } else {
                passes++;
            }
        }
        assertTrue(failures >= 1, "wakeup multi-seed must catch race in seeds 1..20");
        assertTrue(passes >= 1, "wakeup multi-seed must also explore deferred producer steps (passing runs)");
    }

    @Test
    void pctSyncCatchesNeedleInHaystackRaceAndReplaysDeterministically(@TempDir Path dir) throws Exception {
        int failures = 0;
        Path firstFailDir = null;
        RunOutcome firstFail = null;

        for (long seed = 0L; seed < 30L; seed++) {
            Path runDir = dir.resolve("pct-sync-seed" + seed);
            RunOutcome out = runConditionNeedleRace(runDir, RewindScheduler.Mode.RUN,
                    RewindScheduler.Strategy.PCT_SYNC, seed, 3, null);
            if (out.failure != null) {
                failures++;
                if (firstFail == null) {
                    firstFail = out;
                    firstFailDir = runDir;
                }
            }
        }

        assertTrue(failures >= 2, "pct-sync must catch the sync/shared-mem needle race reliably across 30 seeds (got " + failures + ")");
        assertNotNull(firstFail);
        assertTrue(firstFail.failure.getMessage().contains("shared=1"));
        assertNotEquals("", firstFail.result.eventHash);

        // Replay must reproduce the exact failure and identical SHA-256 eventHash.
        RunOutcome replay = runConditionNeedleRace(dir.resolve("pct-sync-replay"), RewindScheduler.Mode.REPLAY,
                RewindScheduler.Strategy.PCT_SYNC, firstFail.result.exitCode, 3, firstFailDir.resolve("schedule.bin"));
        assertNotNull(replay.failure);
        assertEquals("fail", replay.result.status);
        assertEquals(firstFail.result.eventHash, replay.result.eventHash);
    }

    @Test
    void wakeupCatchesUnparkHandoffRaceAndReplaysDeterministically(@TempDir Path dir) throws Exception {
        Path seed0Dir = dir.resolve("wakeup-unpark-seed0");
        RunOutcome seed0 = runUnparkNeedleRace(seed0Dir, RewindScheduler.Mode.RUN,
                RewindScheduler.Strategy.WAKEUP, 0L, null);
        assertNotNull(seed0.failure, "wakeup seed=0 must catch the LockSupport.unpark race immediately");
        assertTrue(seed0.failure.getMessage().contains("shared=1"));
        assertEquals("fail", seed0.result.status);

        RunOutcome replay = runUnparkNeedleRace(dir.resolve("wakeup-unpark-replay"), RewindScheduler.Mode.REPLAY,
                RewindScheduler.Strategy.WAKEUP, 0L, seed0Dir.resolve("schedule.bin"));
        assertNotNull(replay.failure);
        assertEquals("fail", replay.result.status);
        assertEquals(seed0.result.eventHash, replay.result.eventHash);

        int failures = 0;
        int passes = 0;
        for (long seed = 1L; seed <= 20L; seed++) {
            RunOutcome out = runUnparkNeedleRace(dir.resolve("wakeup-unpark-seed" + seed),
                    RewindScheduler.Mode.RUN, RewindScheduler.Strategy.WAKEUP, seed, null);
            if (out.failure != null) {
                failures++;
            } else {
                passes++;
            }
        }
        assertTrue(failures >= 1, "wakeup multi-seed must catch unpark race in seeds 1..20");
        assertTrue(passes >= 1, "wakeup multi-seed must also explore deferred producer steps after unpark");
    }

    @Test
    void wakeupCatchesThreadCreateHandoffRaceAndReplaysDeterministically(@TempDir Path dir) throws Exception {
        Path seed0Dir = dir.resolve("wakeup-tcreate-seed0");
        RunOutcome seed0 = runThreadCreateRace(seed0Dir, RewindScheduler.Mode.RUN,
                RewindScheduler.Strategy.WAKEUP, 0L, null);
        assertNotNull(seed0.failure, "wakeup seed=0 must catch the THREAD_CREATE publication race immediately");
        assertTrue(seed0.failure.getMessage().contains("shared=1"));
        assertEquals("fail", seed0.result.status);

        RunOutcome replay = runThreadCreateRace(dir.resolve("wakeup-tcreate-replay"), RewindScheduler.Mode.REPLAY,
                RewindScheduler.Strategy.WAKEUP, 0L, seed0Dir.resolve("schedule.bin"));
        assertNotNull(replay.failure);
        assertEquals("fail", replay.result.status);
        assertEquals(seed0.result.eventHash, replay.result.eventHash);

        int failures = 0;
        int passes = 0;
        for (long seed = 1L; seed <= 20L; seed++) {
            RunOutcome out = runThreadCreateRace(dir.resolve("wakeup-tcreate-seed" + seed),
                    RewindScheduler.Mode.RUN, RewindScheduler.Strategy.WAKEUP, seed, null);
            if (out.failure != null) {
                failures++;
            } else {
                passes++;
            }
        }
        assertTrue(failures >= 1, "wakeup multi-seed must catch THREAD_CREATE race in seeds 1..20");
        assertTrue(passes >= 1, "wakeup multi-seed must also explore deferred parent steps after THREAD_CREATE");
    }

    @Test
    void wakeupCatchesObjectNotifyAndExecutorHandoffRaces(@TempDir Path dir) throws Exception {
        // 1. Object.notifyAll handoff race
        Path notifyDir = dir.resolve("wakeup-notify-seed0");
        RunOutcome notifySeed0 = runMonitorNotifyRace(notifyDir, RewindScheduler.Mode.RUN, 0L, null);
        assertNotNull(notifySeed0.failure, "wakeup seed=0 must catch Object.notifyAll/monitorExit race");
        assertTrue(notifySeed0.failure.getMessage().contains("shared=1"));

        RunOutcome notifyReplay = runMonitorNotifyRace(dir.resolve("wakeup-notify-replay"), RewindScheduler.Mode.REPLAY,
                0L, notifyDir.resolve("schedule.bin"));
        assertNotNull(notifyReplay.failure);
        assertEquals(notifySeed0.result.eventHash, notifyReplay.result.eventHash);

        // 2. RewindExecutor task submission handoff race (both spawning worker & waking idle worker)
        Path execDir = dir.resolve("wakeup-exec-seed0");
        RunOutcome execSeed0 = runExecutorHandoffRace(execDir, RewindScheduler.Mode.RUN, 0L, null);
        assertNotNull(execSeed0.failure, "wakeup seed=0 must catch RewindExecutor task handoff race");
        assertTrue(execSeed0.failure.getMessage().contains("shared=1"));

        RunOutcome execReplay = runExecutorHandoffRace(dir.resolve("wakeup-exec-replay"), RewindScheduler.Mode.REPLAY,
                0L, execDir.resolve("schedule.bin"));
        assertNotNull(execReplay.failure);
        assertEquals(execSeed0.result.eventHash, execReplay.result.eventHash);
    }

    @Test
    void forkModePreservesPrefixAndDeterministicReplayForBothStrategies(@TempDir Path dir) throws Exception {
        for (RewindScheduler.Strategy strat : List.of(RewindScheduler.Strategy.WAKEUP, RewindScheduler.Strategy.PCT_SYNC)) {
            String tag = strat.name().toLowerCase();
            Path parentDir = dir.resolve("fork-parent-" + tag);
            RunOutcome parent = runConditionNeedleRace(parentDir, RewindScheduler.Mode.RUN, strat, 5L, 3, null);
            assertTrue(parent.result.steps > 10);

            long forkStep = Math.min(10L, parent.result.steps - 1L);
            Path forkDirA = dir.resolve("fork-a-" + tag);
            Path forkDirB = dir.resolve("fork-b-" + tag);
            RunOutcome forkA = forkFrom(forkDirA, strat, 99L, forkStep, parentDir.resolve("schedule.bin"));
            RunOutcome forkB = forkFrom(forkDirB, strat, 99L, forkStep, parentDir.resolve("schedule.bin"));
            assertEquals(forkA.result.status, forkB.result.status);
            assertEquals(forkA.result.eventHash, forkB.result.eventHash);
        }
    }

    private RunOutcome forkFrom(
            Path runDir,
            RewindScheduler.Strategy strategy,
            long seed,
            long forkFromStep,
            Path parentSchedule
    ) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.mode = RewindScheduler.Mode.FORK;
        cfg.strategy = strategy;
        cfg.seed = seed;
        cfg.depth = 3;
        cfg.forkFromStep = forkFromStep;
        cfg.parentSchedulePath = parentSchedule;

        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            runConditionNeedleBody();
        } catch (Throwable t) {
            err = t;
        }
        RewindScheduler.SessionResult res = sched.endSession(err);
        return new RunOutcome(res, err);
    }

    private RunOutcome runMonitorNotifyRace(
            Path runDir,
            RewindScheduler.Mode mode,
            long seed,
            Path parentSchedule
    ) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.mode = mode;
        cfg.strategy = RewindScheduler.Strategy.WAKEUP;
        cfg.seed = seed;
        cfg.parentSchedulePath = parentSchedule;

        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            Object mon = new Object();
            boolean[] waiting = {false};
            boolean[] signaled = {false};
            int[] shared = {0};
            Throwable[] workerErr = {null};

            RewindThread consumer = new RewindThread(() -> {
                try {
                    RewindHooks.monitorEnter(mon, "NotifyNeedle.java", 10);
                    try {
                        waiting[0] = true;
                        RewindHooks.objectNotifyAll(mon, "NotifyNeedle.java", 12);
                        while (!signaled[0]) {
                            RewindHooks.objectWait(mon, 0L, 0, "NotifyNeedle.java", 14);
                        }
                    } finally {
                        RewindHooks.monitorExit(mon, "NotifyNeedle.java", 17);
                    }
                    RewindHooks.onFieldAccess("NotifyNeedle", "shared", false, "NotifyNeedle.java", 19);
                    if (shared[0] != 2) {
                        throw new AssertionError("Race detected: expected shared=2, got shared=" + shared[0]);
                    }
                } catch (Throwable t) {
                    workerErr[0] = t;
                }
            });
            consumer.start();

            RewindHooks.monitorEnter(mon, "NotifyNeedle.java", 30);
            try {
                while (!waiting[0]) {
                    RewindHooks.objectWait(mon, 0L, 0, "NotifyNeedle.java", 32);
                }
            } finally {
                RewindHooks.monitorExit(mon, "NotifyNeedle.java", 35);
            }

            for (int i = 0; i < 500; i++) {
                RewindHooks.onStep("NotifyNeedle", "NotifyNeedle.java", 40, "line");
            }

            RewindHooks.onFieldAccess("NotifyNeedle", "shared", true, "NotifyNeedle.java", 45);
            shared[0] = 1;
            RewindHooks.monitorEnter(mon, "NotifyNeedle.java", 47);
            try {
                signaled[0] = true;
                RewindHooks.objectNotifyAll(mon, "NotifyNeedle.java", 49);
            } finally {
                RewindHooks.monitorExit(mon, "NotifyNeedle.java", 51);
            }
            RewindHooks.onFieldAccess("NotifyNeedle", "shared", true, "NotifyNeedle.java", 53);
            shared[0] = 2;

            RewindHooks.threadJoin(consumer, "NotifyNeedle.java", 55);
            if (workerErr[0] != null) {
                throw workerErr[0];
            }
        } catch (Throwable t) {
            err = t;
        }
        RewindScheduler.SessionResult res = sched.endSession(err);
        return new RunOutcome(res, err);
    }

    private RunOutcome runExecutorHandoffRace(
            Path runDir,
            RewindScheduler.Mode mode,
            long seed,
            Path parentSchedule
    ) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.mode = mode;
        cfg.strategy = RewindScheduler.Strategy.WAKEUP;
        cfg.seed = seed;
        cfg.parentSchedulePath = parentSchedule;

        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            RewindExecutor exec = new RewindExecutor(1, null);
            try {
                // Warm up the single worker so it becomes idle waiting on notEmpty
                RewindCountDownLatch warmup = new RewindCountDownLatch(1);
                exec.execute(warmup::countDown);
                warmup.await();

                for (int i = 0; i < 500; i++) {
                    RewindHooks.onStep("ExecNeedle", "ExecNeedle.java", 20, "line");
                }

                int[] shared = {1};
                Throwable[] workerErr = {null};
                RewindCountDownLatch done = new RewindCountDownLatch(1);
                exec.execute(() -> {
                    try {
                        RewindHooks.onFieldAccess("ExecNeedle", "shared", false, "ExecNeedle.java", 30);
                        if (shared[0] != 2) {
                            throw new AssertionError("Race detected: expected shared=2, got shared=" + shared[0]);
                        }
                    } catch (Throwable t) {
                        workerErr[0] = t;
                    } finally {
                        done.countDown();
                    }
                });
                RewindHooks.onStep("ExecNeedle", "ExecNeedle.java", 40, "line");
                RewindHooks.onFieldAccess("ExecNeedle", "shared", true, "ExecNeedle.java", 41);
                shared[0] = 2;
                done.await();
                if (workerErr[0] != null) {
                    throw workerErr[0];
                }
            } finally {
                exec.shutdownNow();
            }
        } catch (Throwable t) {
            err = t;
        }
        RewindScheduler.SessionResult res = sched.endSession(err);
        return new RunOutcome(res, err);
    }

    private RunOutcome runConditionNeedleRace(
            Path runDir,
            RewindScheduler.Mode mode,
            RewindScheduler.Strategy strategy,
            long seed,
            int depth,
            Path parentSchedule
    ) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.mode = mode;
        cfg.strategy = strategy;
        cfg.seed = seed;
        cfg.depth = depth;
        cfg.parentSchedulePath = parentSchedule;

        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            runConditionNeedleBody();
        } catch (Throwable t) {
            err = t;
        }
        RewindScheduler.SessionResult res = sched.endSession(err);
        return new RunOutcome(res, err);
    }

    private static void runConditionNeedleBody() throws Throwable {
        RewindReentrantLock lock = new RewindReentrantLock();
        Condition readyCond = lock.newCondition();
        Condition workCond = lock.newCondition();
        boolean[] consumerWaiting = {false};
        boolean[] signaled = {false};
        int[] shared = {0};
        Throwable[] workerErr = {null};

        RewindThread consumer = new RewindThread(() -> {
            try {
                // Thread-local setup work in consumer before blocking
                int localAcc = 0;
                for (int i = 0; i < 300; i++) {
                    RewindHooks.onStep("Needle", "Needle.java", 10, "line");
                    localAcc += i;
                }
                lock.lock();
                try {
                    consumerWaiting[0] = true;
                    readyCond.signal();
                    while (!signaled[0]) {
                        workCond.await();
                    }
                } finally {
                    lock.unlock();
                }
                RewindHooks.onFieldAccess("Needle", "shared", false, "Needle.java", 30);
                int observed = shared[0];
                if (observed != 2 || localAcc < 0) {
                    throw new AssertionError("Race detected: expected shared=2, got shared=" + observed);
                }
            } catch (Throwable t) {
                workerErr[0] = t;
            }
        });
        consumer.start();

        lock.lock();
        try {
            while (!consumerWaiting[0]) {
                readyCond.await();
            }
        } finally {
            lock.unlock();
        }

        // 600 thread-local setup/busy steps in producer before critical handoff
        int producerAcc = 0;
        for (int i = 0; i < 600; i++) {
            RewindHooks.onStep("Needle", "Needle.java", 50, "line");
            producerAcc += i;
        }
        if (producerAcc < 0) {
            throw new AssertionError("unreachable");
        }

        RewindHooks.onFieldAccess("Needle", "shared", true, "Needle.java", 60);
        shared[0] = 1;
        lock.lock();
        try {
            signaled[0] = true;
            workCond.signal();
        } finally {
            lock.unlock();
        }
        RewindHooks.onStep("Needle", "Needle.java", 66, "line");
        RewindHooks.onFieldAccess("Needle", "shared", true, "Needle.java", 67);
        shared[0] = 2;

        RewindHooks.threadJoin(consumer, "Needle.java", 70);
        if (workerErr[0] != null) {
            throw workerErr[0];
        }
    }

    private RunOutcome runUnparkNeedleRace(
            Path runDir,
            RewindScheduler.Mode mode,
            RewindScheduler.Strategy strategy,
            long seed,
            Path parentSchedule
    ) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.mode = mode;
        cfg.strategy = strategy;
        cfg.seed = seed;
        cfg.parentSchedulePath = parentSchedule;

        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            RewindCountDownLatch ready = new RewindCountDownLatch(1);
            AtomicBoolean done = new AtomicBoolean(false);
            int[] shared = {0};
            Throwable[] workerErr = {null};

            RewindThread consumer = new RewindThread(() -> {
                try {
                    ready.countDown();
                    while (!done.get()) {
                        RewindHooks.onAtomicAccess("AtomicBoolean", "get", "UnparkNeedle.java", 20);
                        RewindHooks.park("UnparkNeedle.java", 21);
                    }
                    RewindHooks.onFieldAccess("UnparkNeedle", "shared", false, "UnparkNeedle.java", 25);
                    int observed = shared[0];
                    if (observed != 2) {
                        throw new AssertionError("Race detected: expected shared=2, got shared=" + observed);
                    }
                } catch (Throwable t) {
                    workerErr[0] = t;
                }
            });
            consumer.start();
            ready.await();

            for (int i = 0; i < 550; i++) {
                RewindHooks.onStep("UnparkNeedle", "UnparkNeedle.java", 40, "line");
            }

            RewindHooks.onFieldAccess("UnparkNeedle", "shared", true, "UnparkNeedle.java", 50);
            shared[0] = 1;
            RewindHooks.onAtomicAccess("AtomicBoolean", "set", "UnparkNeedle.java", 51);
            done.set(true);
            RewindHooks.unpark(consumer, "UnparkNeedle.java", 52);
            RewindHooks.onStep("UnparkNeedle", "UnparkNeedle.java", 53, "line");
            RewindHooks.onFieldAccess("UnparkNeedle", "shared", true, "UnparkNeedle.java", 54);
            shared[0] = 2;

            RewindHooks.threadJoin(consumer, "UnparkNeedle.java", 60);
            if (workerErr[0] != null) {
                throw workerErr[0];
            }
        } catch (Throwable t) {
            err = t;
        }
        RewindScheduler.SessionResult res = sched.endSession(err);
        return new RunOutcome(res, err);
    }

    private RunOutcome runThreadCreateRace(
            Path runDir,
            RewindScheduler.Mode mode,
            RewindScheduler.Strategy strategy,
            long seed,
            Path parentSchedule
    ) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.mode = mode;
        cfg.strategy = strategy;
        cfg.seed = seed;
        cfg.parentSchedulePath = parentSchedule;

        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            int[] shared = {1};
            Throwable[] workerErr = {null};

            for (int i = 0; i < 550; i++) {
                RewindHooks.onStep("ThreadCreateNeedle", "ThreadCreateNeedle.java", 10, "line");
            }

            RewindThread child = new RewindThread(() -> {
                try {
                    RewindHooks.onFieldAccess("ThreadCreateNeedle", "shared", false, "ThreadCreateNeedle.java", 20);
                    int observed = shared[0];
                    if (observed != 2) {
                        throw new AssertionError("Race detected: expected shared=2, got shared=" + observed);
                    }
                } catch (Throwable t) {
                    workerErr[0] = t;
                }
            });
            child.start();

            RewindHooks.onStep("ThreadCreateNeedle", "ThreadCreateNeedle.java", 30, "line");
            RewindHooks.onFieldAccess("ThreadCreateNeedle", "shared", true, "ThreadCreateNeedle.java", 31);
            shared[0] = 2;

            RewindHooks.threadJoin(child, "ThreadCreateNeedle.java", 35);
            if (workerErr[0] != null) {
                throw workerErr[0];
            }
        } catch (Throwable t) {
            err = t;
        }
        RewindScheduler.SessionResult res = sched.endSession(err);
        return new RunOutcome(res, err);
    }
}
