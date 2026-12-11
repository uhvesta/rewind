package dev.rewind.rt;

import dev.rewind.agent.RewindRunner;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.security.MessageDigest;
import java.util.List;
import java.util.Map;
import java.util.concurrent.atomic.AtomicInteger;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotEquals;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertTrue;

class CausalProofRuntimeTest {

    @Test
    void configParsingAndSystemProperties() {
        RewindScheduler.SessionConfig emptyCfg = RewindRunner.buildConfig(Map.of());
        assertNull(emptyCfg.forcedStep);
        assertNull(emptyCfg.forcedTid);
        assertFalse(emptyCfg.recordBranchPoints);

        RewindScheduler.SessionConfig numCfg = RewindRunner.buildConfig(Map.of(
                "forcedStep", 17L,
                "forcedTid", 1,
                "recordBranchPoints", true
        ));
        assertEquals(Long.valueOf(17L), numCfg.forcedStep);
        assertEquals(Integer.valueOf(1), numCfg.forcedTid);
        assertTrue(numCfg.recordBranchPoints);

        RewindScheduler.SessionConfig strCfg = RewindRunner.buildConfig(Map.of(
                "forcedStep", "42",
                "forcedTid", "T2",
                "recordBranchPoints", "1"
        ));
        assertEquals(Long.valueOf(42L), strCfg.forcedStep);
        assertEquals(Integer.valueOf(2), strCfg.forcedTid);
        assertTrue(strCfg.recordBranchPoints);

        RewindScheduler.SessionConfig lowerTidCfg = RewindRunner.buildConfig(Map.of(
                "forcedTid", "t0",
                "recordBranchPoints", "0"
        ));
        assertEquals(Integer.valueOf(0), lowerTidCfg.forcedTid);
        assertFalse(lowerTidCfg.recordBranchPoints);

        String prevStep = System.getProperty("rewind.forcedStep");
        String prevTid = System.getProperty("rewind.forcedTid");
        String prevRbp = System.getProperty("rewind.recordBranchPoints");
        try {
            System.setProperty("rewind.forcedStep", "99");
            System.setProperty("rewind.forcedTid", "T3");
            System.setProperty("rewind.recordBranchPoints", "true");
            RewindScheduler.SessionConfig propCfg = new RewindScheduler.SessionConfig();
            RewindScheduler.applySystemProperties(propCfg);
            assertEquals(Long.valueOf(99L), propCfg.forcedStep);
            assertEquals(Integer.valueOf(3), propCfg.forcedTid);
            assertTrue(propCfg.recordBranchPoints);

            System.setProperty("rewind.forcedTid", "4");
            System.setProperty("rewind.recordBranchPoints", "false");
            RewindScheduler.SessionConfig propCfg2 = new RewindScheduler.SessionConfig();
            RewindScheduler.applySystemProperties(propCfg2);
            assertEquals(Integer.valueOf(4), propCfg2.forcedTid);
            assertFalse(propCfg2.recordBranchPoints);
        } finally {
            restoreProp("rewind.forcedStep", prevStep);
            restoreProp("rewind.forcedTid", prevTid);
            restoreProp("rewind.recordBranchPoints", prevRbp);
        }
    }

    @Test
    @SuppressWarnings("unchecked")
    void branchPointsEmissionAndEventHashNonPerturbation(@TempDir Path dir) throws Exception {
        Path passNoBpDir = dir.resolve("pass-no-bp");
        RewindScheduler.SessionResult passNoBp = runPassingWorkload(passNoBpDir, "bp-pass", 11L, false);
        assertEquals("pass", passNoBp.status);
        assertFalse(Files.exists(passNoBpDir.resolve("branch_points.json")),
                "branch_points.json must not be emitted on pass when recordBranchPoints=false");

        Path passWithBpDir = dir.resolve("pass-with-bp");
        RewindScheduler.SessionResult passWithBp = runPassingWorkload(passWithBpDir, "bp-pass", 11L, true);
        assertEquals("pass", passWithBp.status);
        Path bpFile = passWithBpDir.resolve("branch_points.json");
        assertTrue(Files.exists(bpFile), "branch_points.json must be emitted on pass when recordBranchPoints=true");

        assertEquals(passNoBp.eventHash, passWithBp.eventHash,
                "Recording branch points must not perturb eventHash");
        byte[] eventsNoBp = Files.readAllBytes(passNoBpDir.resolve("events.jsonl"));
        byte[] eventsWithBp = Files.readAllBytes(passWithBpDir.resolve("events.jsonl"));
        assertEquals(
                new String(eventsNoBp, StandardCharsets.UTF_8),
                new String(eventsWithBp, StandardCharsets.UTF_8),
                "events.jsonl must be bit-identical regardless of recordBranchPoints");
        assertEquals("sha256:" + sha256Hex(eventsWithBp), passWithBp.eventHash,
                "SessionResult.eventHash must equal SHA-256 of events.jsonl");

        Map<String, Object> parsed = RewindRunner.parseJsonObject(RewindCompat.readUtf8(bpFile));
        assertEquals("rewind-branch-points/v1", parsed.get("schemaVersion"));
        assertEquals("bp-pass", parsed.get("runId"));
        assertEquals(Boolean.FALSE, parsed.get("truncated"));
        List<Object> bps = (List<Object>) parsed.get("branchPoints");
        assertNotNull(bps);
        assertFalse(bps.isEmpty());
        assertEquals(((Number) parsed.get("totalBranchPoints")).intValue(), bps.size());

        Map<String, Object> first = (Map<String, Object>) bps.get(0);
        assertTrue(((Number) first.get("step")).longValue() > 0L);
        int chosen = ((Number) first.get("chosenTid")).intValue();
        List<Object> alts = (List<Object>) first.get("alternatives");
        assertNotNull(alts);
        assertFalse(alts.isEmpty());
        for (Object alt : alts) {
            assertNotEquals(chosen, ((Number) alt).intValue());
        }
        assertNotNull(first.get("loc"));
        assertNotNull(first.get("op"));
        assertFalse(((String) first.get("op")).isEmpty());

        // Failure run must emit branch_points.json even when recordBranchPoints == false
        Path failDir = dir.resolve("fail-no-flag");
        RewindScheduler.SessionConfig failCfg = new RewindScheduler.SessionConfig();
        failCfg.runId = "bp-fail";
        failCfg.runDir = failDir;
        failCfg.seed = 1L;
        failCfg.recordBranchPoints = false;
        RewindScheduler sched = RewindScheduler.startSession(failCfg);
        Throwable err = null;
        try {
            RewindThread t1 = new RewindThread(() -> {
                RewindHooks.onStep("FailTest", "FailTest.java", 10, "line");
                RewindHooks.onStep("FailTest", "FailTest.java", 11, "line");
            });
            t1.start();
            RewindHooks.onStep("FailTest", "FailTest.java", 20, "line");
            RewindHooks.threadJoin(t1, "FailTest.java", 21);
            throw new AssertionError("expected failure");
        } catch (Throwable t) {
            err = t;
        } finally {
            RewindScheduler.SessionResult failRes = sched.endSession(err);
            assertEquals("fail", failRes.status);
        }
        Path failBpFile = failDir.resolve("branch_points.json");
        assertTrue(Files.exists(failBpFile),
                "branch_points.json must be emitted on failure even when recordBranchPoints=false");
        Map<String, Object> failParsed = RewindRunner.parseJsonObject(RewindCompat.readUtf8(failBpFile));
        assertEquals("rewind-branch-points/v1", failParsed.get("schemaVersion"));
        assertEquals("bp-fail", failParsed.get("runId"));
        assertFalse(((List<Object>) failParsed.get("branchPoints")).isEmpty());
    }

    @Test
    @SuppressWarnings("unchecked")
    void branchPointsCappedAtFiveThousandMostRecent(@TempDir Path dir) throws Exception {
        Path runDir = dir.resolve("cap-test");
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runId = "cap-run";
        cfg.runDir = runDir;
        cfg.strategy = RewindScheduler.Strategy.RANDOM;
        cfg.seed = 7L;
        cfg.maxSteps = 50_000L;
        cfg.recordBranchPoints = true;

        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            RewindThread t1 = new RewindThread(() -> {
                for (int i = 0; i < 3000; i++) {
                    RewindHooks.onStep("CapTest", "CapTest.java", 15, "line");
                }
            });
            t1.start();
            for (int i = 0; i < 3000; i++) {
                RewindHooks.onStep("CapTest", "CapTest.java", 25, "line");
            }
            RewindHooks.threadJoin(t1, "CapTest.java", 27);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            assertEquals("pass", res.status);
        }

        Map<String, Object> parsed = RewindRunner.parseJsonObject(
                RewindCompat.readUtf8(runDir.resolve("branch_points.json")));
        assertEquals("rewind-branch-points/v1", parsed.get("schemaVersion"));
        assertEquals(Boolean.TRUE, parsed.get("truncated"));
        long total = ((Number) parsed.get("totalBranchPoints")).longValue();
        assertTrue(total > 5000L, "Expected > 5000 branch points, got " + total);
        List<Object> bps = (List<Object>) parsed.get("branchPoints");
        assertEquals(5000, bps.size());

        long prevStep = -1L;
        long firstStep = ((Number) ((Map<String, Object>) bps.get(0)).get("step")).longValue();
        long lastStep = ((Number) ((Map<String, Object>) bps.get(bps.size() - 1)).get("step")).longValue();
        assertTrue(firstStep > 500L, "Expected oldest entries evicted; first retained step=" + firstStep);
        assertTrue(lastStep >= firstStep + 4999L);
        for (Object item : bps) {
            long s = ((Number) ((Map<String, Object>) item).get("step")).longValue();
            assertTrue(s > prevStep, "Branch point steps must be strictly increasing");
            prevStep = s;
        }
    }

    @Test
    @SuppressWarnings("unchecked")
    void counterfactualCausalProofEndToEndAndReplay(@TempDir Path dir) throws Exception {
        long failingSeed = -1L;
        for (long seed = 0L; seed < 64L; seed++) {
            Path probeDir = dir.resolve("probe-" + seed);
            RewindScheduler.SessionResult probeRes = runTornStateRace(
                    probeDir, "probe-" + seed, RewindScheduler.Mode.RUN, seed,
                    null, null, null, null, false);
            if ("fail".equals(probeRes.status)) {
                failingSeed = seed;
                break;
            }
        }
        assertTrue(failingSeed >= 0L, "Expected at least one seed in [0..63] to trigger the torn-state race");

        // Run 1: failing baseline
        Path run1Dir = dir.resolve("run1");
        RewindScheduler.SessionResult res1 = runTornStateRace(
                run1Dir, "run1", RewindScheduler.Mode.RUN, failingSeed,
                null, null, null, null, false);
        assertEquals("fail", res1.status);
        Path run1SchedPath = run1Dir.resolve("schedule.bin");
        Path run1EventsPath = run1Dir.resolve("events.jsonl");
        Path run1BpPath = run1Dir.resolve("branch_points.json");
        assertTrue(Files.exists(run1SchedPath));
        assertTrue(Files.exists(run1EventsPath));
        assertTrue(Files.exists(run1BpPath));

        Map<String, Object> bpJson = RewindRunner.parseJsonObject(RewindCompat.readUtf8(run1BpPath));
        List<Object> branchPoints = (List<Object>) bpJson.get("branchPoints");
        assertFalse(branchPoints.isEmpty());

        // Locate causal branch point (k, altTid) via FORK counterfactual intervention
        long causalStep = -1L;
        int causalAltTid = -1;
        Path run2Dir = dir.resolve("run2");
        RewindScheduler.SessionResult res2 = null;

        for (int i = branchPoints.size() - 1; i >= 0; i--) {
            Map<String, Object> bp = (Map<String, Object>) branchPoints.get(i);
            long k = ((Number) bp.get("step")).longValue();
            List<Object> alts = (List<Object>) bp.get("alternatives");
            for (Object altObj : alts) {
                int altTid = ((Number) altObj).intValue();
                Path candidateDir = dir.resolve("fork-try-" + k + "-" + altTid);
                RewindScheduler.SessionResult candRes = runTornStateRace(
                        candidateDir, "fork-try", RewindScheduler.Mode.FORK, failingSeed,
                        k, run1SchedPath, k, altTid, false);
                if ("pass".equals(candRes.status)) {
                    causalStep = k;
                    causalAltTid = altTid;
                    res2 = runTornStateRace(
                            run2Dir, "run2", RewindScheduler.Mode.FORK, failingSeed,
                            k, run1SchedPath, k, altTid, false);
                    break;
                }
            }
            if (causalStep >= 0L) {
                break;
            }
        }
        assertTrue(causalStep >= 1L, "Expected to find a single causal branch point whose flip makes the run pass");
        assertNotNull(res2);
        assertEquals("pass", res2.status);

        // Verify Run 1 and Run 2 events.jsonl share bit-identical prefix through step k and diverge at step k+1
        List<EventLog.CanonicalEvent> events1 = EventLog.readAll(run1EventsPath);
        List<EventLog.CanonicalEvent> events2 = EventLog.readAll(run2Dir.resolve("events.jsonl"));
        List<String> events1Lines = Files.readAllLines(run1EventsPath, StandardCharsets.UTF_8);
        List<String> events2Lines = Files.readAllLines(run2Dir.resolve("events.jsonl"), StandardCharsets.UTF_8);
        int prefixLineCount = 0;
        while (prefixLineCount < events1.size() && events1.get(prefixLineCount).step <= causalStep) {
            prefixLineCount++;
        }
        assertTrue(prefixLineCount >= (int) causalStep + 1);
        assertTrue(events1Lines.size() > prefixLineCount, "Run 1 events too short");
        assertTrue(events2Lines.size() > prefixLineCount, "Run 2 events too short");
        for (int i = 0; i < prefixLineCount; i++) {
            assertEquals(events1Lines.get(i), events2Lines.get(i),
                    "events.jsonl must match bit-identically at line index " + i);
        }
        assertTrue(events1.get(prefixLineCount).step >= causalStep);
        assertTrue(events2.get(prefixLineCount).step >= causalStep);
        assertNotEquals(events1Lines.get(prefixLineCount), events2Lines.get(prefixLineCount),
                "events.jsonl must diverge immediately after step " + causalStep + " prefix");

        // Verify Run 1 and Run 2 schedule.bin share [0..k-2] and flip at k-1
        ScheduleCodec.ScheduleData sched1 = ScheduleCodec.read(run1SchedPath);
        ScheduleCodec.ScheduleData sched2 = ScheduleCodec.read(run2Dir.resolve("schedule.bin"));
        int flipIdx = (int) (causalStep - 1L);
        assertTrue(sched1.records.size() > flipIdx);
        assertTrue(sched2.records.size() > flipIdx);
        for (int i = 0; i < flipIdx; i++) {
            ScheduleCodec.StepRecord r1 = sched1.records.get(i);
            ScheduleCodec.StepRecord r2 = sched2.records.get(i);
            assertEquals(r1.threadId, r2.threadId, "schedule.bin threadId must match at index " + i);
            assertEquals(r1.decisionKind, r2.decisionKind, "schedule.bin decisionKind must match at index " + i);
            assertEquals(r1.clockAdvanceNs, r2.clockAdvanceNs, "schedule.bin clockAdvanceNs must match at index " + i);
        }
        assertNotEquals(sched1.records.get(flipIdx).threadId, sched2.records.get(flipIdx).threadId);
        assertEquals(causalAltTid, sched2.records.get(flipIdx).threadId);

        // Run 2b: Mode.RUN with same seed S, forcedStep=k, forcedTid=altTid also passes with identical [0..k] prefix
        Path run2bDir = dir.resolve("run2b");
        RewindScheduler.SessionResult res2b = runTornStateRace(
                run2bDir, "run2b", RewindScheduler.Mode.RUN, failingSeed,
                null, null, causalStep, causalAltTid, false);
        assertEquals("pass", res2b.status);
        List<String> events2bLines = Files.readAllLines(run2bDir.resolve("events.jsonl"), StandardCharsets.UTF_8);
        assertTrue(events2bLines.size() > prefixLineCount);
        for (int i = 0; i < prefixLineCount; i++) {
            assertEquals(events1Lines.get(i), events2bLines.get(i),
                    "Mode.RUN forced events.jsonl prefix must match Run 1 at line index " + i);
        }

        // Replay Run 1: bit-exact fail
        Path replay1Dir = dir.resolve("replay1");
        RewindScheduler.SessionResult replay1 = runTornStateRace(
                replay1Dir, "replay1", RewindScheduler.Mode.REPLAY, failingSeed,
                null, run1SchedPath, null, null, false);
        assertEquals("fail", replay1.status);
        assertEquals(res1.eventHash, replay1.eventHash);

        // Replay Run 2: bit-exact pass
        Path replay2Dir = dir.resolve("replay2");
        RewindScheduler.SessionResult replay2 = runTornStateRace(
                replay2Dir, "replay2", RewindScheduler.Mode.REPLAY, failingSeed,
                null, run2Dir.resolve("schedule.bin"), null, null, false);
        assertEquals("pass", replay2.status);
        assertEquals(res2.eventHash, replay2.eventHash);

        // Graceful fallback when forcedTid is NOT runnable at forcedStep (both Mode.RUN and Mode.FORK)
        Path fallbackRunDir = dir.resolve("fallback-run");
        RewindScheduler.SessionResult fallbackRun = runTornStateRace(
                fallbackRunDir, "fallback-run", RewindScheduler.Mode.RUN, failingSeed,
                null, null, causalStep, 999, false);
        assertEquals("fail", fallbackRun.status);
        assertEquals(res1.eventHash, fallbackRun.eventHash);

        Path fallbackForkDir = dir.resolve("fallback-fork");
        RewindScheduler.SessionResult fallbackFork = runTornStateRace(
                fallbackForkDir, "fallback-fork", RewindScheduler.Mode.FORK, failingSeed,
                causalStep, run1SchedPath, causalStep, 999, false);
        assertEquals("fail", fallbackFork.status);
        assertEquals(res1.eventHash, fallbackFork.eventHash);
    }

    @Test
    void forcedHoldStepsConfigAndSystemPropertyParsing() {
        RewindScheduler.SessionConfig defaultCfg = new RewindScheduler.SessionConfig();
        assertEquals(1, defaultCfg.forcedHoldSteps);

        RewindScheduler.SessionConfig emptyCfg = RewindRunner.buildConfig(Map.of());
        assertEquals(1, emptyCfg.forcedHoldSteps);

        assertEquals(3, RewindRunner.buildConfig(Map.of("forcedHoldSteps", 3)).forcedHoldSteps);
        assertEquals(4, RewindRunner.buildConfig(Map.of("forcedHoldSteps", "4")).forcedHoldSteps);
        assertEquals(1, RewindRunner.buildConfig(Map.of("forcedHoldSteps", 0)).forcedHoldSteps);
        assertEquals(1, RewindRunner.buildConfig(Map.of("forcedHoldSteps", "-2")).forcedHoldSteps);

        String prevHold = System.getProperty("rewind.forcedHoldSteps");
        try {
            System.setProperty("rewind.forcedHoldSteps", "5");
            RewindScheduler.SessionConfig propCfg = new RewindScheduler.SessionConfig();
            RewindScheduler.applySystemProperties(propCfg);
            assertEquals(5, propCfg.forcedHoldSteps);

            System.setProperty("rewind.forcedHoldSteps", "0");
            RewindScheduler.SessionConfig clampZeroCfg = new RewindScheduler.SessionConfig();
            RewindScheduler.applySystemProperties(clampZeroCfg);
            assertEquals(1, clampZeroCfg.forcedHoldSteps);

            System.setProperty("rewind.forcedHoldSteps", "-2");
            RewindScheduler.SessionConfig clampNegCfg = new RewindScheduler.SessionConfig();
            RewindScheduler.applySystemProperties(clampNegCfg);
            assertEquals(1, clampNegCfg.forcedHoldSteps);
        } finally {
            restoreProp("rewind.forcedHoldSteps", prevHold);
        }
    }

    @Test
    void forcedHoldStepsHoldsTurnAndStopsEarlyOnExitOrBlock(@TempDir Path dir) throws Exception {
        // Part A: Multi-step hold across 3-step critical section under Strategy.RANDOM in Mode.RUN and Mode.FORK
        final long k = 1L;
        long switchSeed = -1L;
        Path hold1Dir = null;
        for (long seed = 0L; seed < 64L; seed++) {
            Path probeDir = dir.resolve("hold1-probe-" + seed);
            RewindScheduler.SessionResult res = runFourStepHoldWorkload(
                    probeDir, "hold1-" + seed, RewindScheduler.Mode.RUN, seed,
                    null, null, k, 1, 1);
            assertEquals("pass", res.status);
            ScheduleCodec.ScheduleData sched1 = ScheduleCodec.read(probeDir.resolve("schedule.bin"));
            assertEquals(1, sched1.records.get((int) k - 1).threadId);
            if (sched1.records.get((int) k).threadId != 1) {
                switchSeed = seed;
                hold1Dir = probeDir;
                break;
            }
        }
        assertTrue(switchSeed >= 0L, "Expected a seed in [0..63] where RANDOM switches away from T1 at k+1");
        assertNotNull(hold1Dir);

        // Mode.RUN with forcedHoldSteps = 3 holds T1 across k, k+1, k+2 (indices k-1, k, k+1)
        Path runHold3Dir = dir.resolve("hold3-run");
        RewindScheduler.SessionResult runHold3 = runFourStepHoldWorkload(
                runHold3Dir, "hold3-run", RewindScheduler.Mode.RUN, switchSeed,
                null, null, k, 1, 3);
        assertEquals("pass", runHold3.status);
        ScheduleCodec.ScheduleData runHold3Sched = ScheduleCodec.read(runHold3Dir.resolve("schedule.bin"));
        assertEquals(1, runHold3Sched.records.get((int) k - 1).threadId);
        assertEquals(1, runHold3Sched.records.get((int) k).threadId);
        assertEquals(1, runHold3Sched.records.get((int) k + 1).threadId);

        // Mode.FORK with forkFromStep = k and forcedHoldSteps = 3 also holds T1 across k, k+1, k+2
        Path forkHold3Dir = dir.resolve("hold3-fork");
        RewindScheduler.SessionResult forkHold3 = runFourStepHoldWorkload(
                forkHold3Dir, "hold3-fork", RewindScheduler.Mode.FORK, switchSeed,
                k, hold1Dir.resolve("schedule.bin"), k, 1, 3);
        assertEquals("pass", forkHold3.status);
        ScheduleCodec.ScheduleData forkHold3Sched = ScheduleCodec.read(forkHold3Dir.resolve("schedule.bin"));
        assertEquals(1, forkHold3Sched.records.get((int) k - 1).threadId);
        assertEquals(1, forkHold3Sched.records.get((int) k).threadId);
        assertEquals(1, forkHold3Sched.records.get((int) k + 1).threadId);

        // Replay the forcedHoldSteps = 3 run via Mode.REPLAY (forcedStep = null, forcedHoldSteps = 1)
        Path replayHold3Dir = dir.resolve("hold3-replay");
        RewindScheduler.SessionResult replayHold3 = runFourStepHoldWorkload(
                replayHold3Dir, "hold3-replay", RewindScheduler.Mode.REPLAY, switchSeed,
                null, runHold3Dir.resolve("schedule.bin"), null, null, 1);
        assertEquals("pass", replayHold3.status);
        assertEquals(runHold3.eventHash, replayHold3.eventHash);

        // Part B1: Early stop when forcedTid exits right after step k
        Path exitDir = dir.resolve("early-exit");
        RewindScheduler.SessionConfig exitCfg = new RewindScheduler.SessionConfig();
        exitCfg.runId = "early-exit";
        exitCfg.runDir = exitDir;
        exitCfg.strategy = RewindScheduler.Strategy.RANDOM;
        exitCfg.seed = switchSeed;
        exitCfg.forcedStep = 1L;
        exitCfg.forcedTid = 1;
        exitCfg.forcedHoldSteps = 5;
        RewindScheduler exitSched = RewindScheduler.startSession(exitCfg);
        Throwable exitErr = null;
        try {
            RewindThread t1 = new RewindThread(() -> {
                // Exits immediately after t1.start() (step k=1)
            });
            t1.start();
            RewindHooks.onStep("EarlyExit", "EarlyExit.java", 20, "line");
            RewindHooks.threadJoin(t1, "EarlyExit.java", 21);
        } catch (Throwable t) {
            exitErr = t;
        }
        RewindScheduler.SessionResult exitRes = exitSched.endSession(exitErr);
        assertEquals("pass", exitRes.status);
        ScheduleCodec.ScheduleData exitSchedData = ScheduleCodec.read(exitDir.resolve("schedule.bin"));
        assertEquals(1, exitSchedData.records.get(0).threadId);
        assertEquals(0, exitSchedData.records.get(1).threadId);

        // Part B2: Early stop when forcedTid blocks on RewindCountDownLatch right after step k
        long blockSeed = -1L;
        for (long seed = 0L; seed < 32L; seed++) {
            Path probeDir = dir.resolve("early-block-probe-" + seed);
            RewindScheduler.SessionResult probeRes = runLatchBlockWorkload(
                    probeDir, "block-probe-" + seed, seed, null, null, 1);
            assertEquals("pass", probeRes.status);
            ScheduleCodec.ScheduleData probeSched = ScheduleCodec.read(probeDir.resolve("schedule.bin"));
            if (probeSched.records.get(0).threadId == 1) {
                blockSeed = seed;
                break;
            }
        }
        assertTrue(blockSeed >= 0L, "Expected a seed in [0..31] where step 1 picks T1");

        // At step k=2, T1 is at lock.try inside latch.await() and blocks on cond.await() at k+1=3
        final long blockK = 2L;
        Path blockDir = dir.resolve("early-block-hold5");
        RewindScheduler.SessionResult blockRes = runLatchBlockWorkload(
                blockDir, "early-block-hold5", blockSeed, blockK, 1, 5);
        assertEquals("pass", blockRes.status);
        ScheduleCodec.ScheduleData blockSchedData = ScheduleCodec.read(blockDir.resolve("schedule.bin"));
        assertEquals(1, blockSchedData.records.get((int) blockK - 1).threadId);
        assertEquals(0, blockSchedData.records.get((int) blockK).threadId);
    }

    private static RewindScheduler.SessionResult runFourStepHoldWorkload(
            Path runDir,
            String runId,
            RewindScheduler.Mode mode,
            long seed,
            Long forkFromStep,
            Path parentSchedulePath,
            Long forcedStep,
            Integer forcedTid,
            int forcedHoldSteps
    ) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runId = runId;
        cfg.runDir = runDir;
        cfg.mode = mode;
        cfg.strategy = RewindScheduler.Strategy.RANDOM;
        cfg.seed = seed;
        cfg.forkFromStep = forkFromStep;
        cfg.parentSchedulePath = parentSchedulePath;
        cfg.forcedStep = forcedStep;
        cfg.forcedTid = forcedTid;
        cfg.forcedHoldSteps = forcedHoldSteps;

        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            RewindThread t1 = new RewindThread(() -> {
                RewindHooks.onStep("HoldTest", "HoldTest.java", 10, "line");
                RewindHooks.onStep("HoldTest", "HoldTest.java", 11, "line");
                RewindHooks.onStep("HoldTest", "HoldTest.java", 12, "line");
                RewindHooks.onStep("HoldTest", "HoldTest.java", 13, "line");
            });
            t1.start();
            for (int i = 0; i < 4; i++) {
                RewindHooks.onStep("HoldTest", "HoldTest.java", 20 + i, "line");
            }
            RewindHooks.threadJoin(t1, "HoldTest.java", 30);
        } catch (Throwable t) {
            err = t;
        }
        return sched.endSession(err);
    }

    private static RewindScheduler.SessionResult runLatchBlockWorkload(
            Path runDir,
            String runId,
            long seed,
            Long forcedStep,
            Integer forcedTid,
            int forcedHoldSteps
    ) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runId = runId;
        cfg.runDir = runDir;
        cfg.strategy = RewindScheduler.Strategy.RANDOM;
        cfg.seed = seed;
        cfg.forcedStep = forcedStep;
        cfg.forcedTid = forcedTid;
        cfg.forcedHoldSteps = forcedHoldSteps;

        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            RewindCountDownLatch latch = new RewindCountDownLatch(1);
            RewindThread t1 = new RewindThread(() -> {
                try {
                    latch.await();
                } catch (InterruptedException e) {
                    Thread.currentThread().interrupt();
                    throw new AssertionError(e);
                }
            });
            t1.start();
            for (int i = 0; i < 4; i++) {
                RewindHooks.onStep("EarlyBlock", "EarlyBlock.java", 20 + i, "line");
            }
            latch.countDown();
            RewindHooks.threadJoin(t1, "EarlyBlock.java", 30);
        } catch (Throwable t) {
            err = t;
        }
        return sched.endSession(err);
    }

    private static RewindScheduler.SessionResult runPassingWorkload(
            Path runDir,
            String runId,
            long seed,
            boolean recordBranchPoints
    ) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runId = runId;
        cfg.runDir = runDir;
        cfg.strategy = RewindScheduler.Strategy.RANDOM;
        cfg.seed = seed;
        cfg.recordBranchPoints = recordBranchPoints;

        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            AtomicInteger sum = new AtomicInteger(0);
            RewindThread t1 = new RewindThread(() -> {
                for (int i = 0; i < 10; i++) {
                    RewindHooks.onStep("PassTest", "PassTest.java", 10 + i, "line");
                    sum.incrementAndGet();
                }
            });
            t1.start();
            for (int i = 0; i < 10; i++) {
                RewindHooks.onStep("PassTest", "PassTest.java", 30 + i, "line");
                sum.incrementAndGet();
            }
            RewindHooks.threadJoin(t1, "PassTest.java", 45);
            assertEquals(20, sum.get());
        } catch (Throwable t) {
            err = t;
        }
        return sched.endSession(err);
    }

    private static RewindScheduler.SessionResult runTornStateRace(
            Path runDir,
            String runId,
            RewindScheduler.Mode mode,
            long seed,
            Long forkFromStep,
            Path parentSchedulePath,
            Long forcedStep,
            Integer forcedTid,
            boolean recordBranchPoints
    ) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runId = runId;
        cfg.runDir = runDir;
        cfg.mode = mode;
        cfg.strategy = RewindScheduler.Strategy.RANDOM;
        cfg.seed = seed;
        cfg.forkFromStep = forkFromStep;
        cfg.parentSchedulePath = parentSchedulePath;
        cfg.forcedStep = forcedStep;
        cfg.forcedTid = forcedTid;
        cfg.recordBranchPoints = recordBranchPoints;

        final int[] val = {0};
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            RewindThread t1 = new RewindThread(() -> {
                RewindHooks.onFieldAccess("TornRace", "val", true, "TornRace.java", 10);
                val[0] = 1;
                RewindHooks.onStep("TornRace", "TornRace.java", 11, "line");
                RewindHooks.onFieldAccess("TornRace", "val", true, "TornRace.java", 12);
                val[0] = 2;
            });
            t1.start();
            RewindHooks.onStep("TornRace", "TornRace.java", 20, "line");
            RewindHooks.onFieldAccess("TornRace", "val", false, "TornRace.java", 21);
            int observed = val[0];
            RewindHooks.onStep("TornRace", "TornRace.java", 22, "line");
            if (observed == 1) {
                throw new AssertionError("Observed torn intermediate state val=1");
            }
            RewindHooks.threadJoin(t1, "TornRace.java", 25);
        } catch (Throwable t) {
            err = t;
        }
        return sched.endSession(err);
    }

    private static String sha256Hex(byte[] data) throws Exception {
        MessageDigest md = MessageDigest.getInstance("SHA-256");
        byte[] digest = md.digest(data);
        StringBuilder sb = new StringBuilder(digest.length * 2);
        for (byte b : digest) {
            sb.append(Character.forDigit((b >>> 4) & 0xF, 16));
            sb.append(Character.forDigit(b & 0xF, 16));
        }
        return sb.toString();
    }

    private static void restoreProp(String key, String prev) {
        if (prev == null) {
            System.clearProperty(key);
        } else {
            System.setProperty(key, prev);
        }
    }
}
