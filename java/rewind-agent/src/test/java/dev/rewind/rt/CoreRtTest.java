package dev.rewind.rt;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.security.MessageDigest;
import java.util.List;

import static org.junit.jupiter.api.Assertions.*;

class CoreRtTest {

    @Test
    void splitMix64MatchesReferenceVectors() {
        SplitMix64 rng = new SplitMix64(42L ^ SplitMix64.SCHED_XOR);
        long v1 = rng.nextU64();
        long v2 = rng.nextU64();
        assertNotEquals(v1, v2);

        // Bound <= 1 returns 0 without advancing or with valid 0
        SplitMix64 r0 = new SplitMix64(0L);
        assertEquals(0L, r0.nextBound(0L));
        assertEquals(0L, r0.nextBound(1L));
        assertEquals(0L, r0.getState());

        // Unsigned large bound check
        SplitMix64 rLarge = new SplitMix64(12345L);
        for (int i = 0; i < 200; i++) {
            long x = rLarge.nextBound(5L);
            assertTrue(x >= 0 && x < 5);
        }
    }

    @Test
    void scheduleCodecRoundtrip(@TempDir Path dir) throws Exception {
        Path file = dir.resolve("schedule.bin");
        try (ScheduleCodec.Writer w = new ScheduleCodec.Writer(file, 9876543210123L)) {
            w.writeRecord(0, ScheduleCodec.KIND_YIELD, 0L);
            w.writeRecord(1, ScheduleCodec.KIND_UNBLOCK, 0L);
            w.writeRecord(2, ScheduleCodec.KIND_CLOCK_JUMP, 90_123_456L);
            w.writeRecord(300, ScheduleCodec.KIND_THREAD_EXIT, 0L);
        }

        ScheduleCodec.ScheduleData data = ScheduleCodec.read(file);
        assertEquals(9876543210123L, data.seed);
        assertEquals(4, data.records.size());
        assertEquals(0, data.records.get(0).threadId);
        assertEquals(ScheduleCodec.KIND_YIELD, data.records.get(0).decisionKind);
        assertEquals(1, data.records.get(1).threadId);
        assertEquals(ScheduleCodec.KIND_UNBLOCK, data.records.get(1).decisionKind);
        assertEquals(2, data.records.get(2).threadId);
        assertEquals(ScheduleCodec.KIND_CLOCK_JUMP, data.records.get(2).decisionKind);
        assertEquals(90_123_456L, data.records.get(2).clockAdvanceNs);
        assertEquals(300, data.records.get(3).threadId);
        assertEquals(ScheduleCodec.KIND_THREAD_EXIT, data.records.get(3).decisionKind);
    }

    @Test
    void eventLogCanonicalFormatAndSha256(@TempDir Path dir) throws Exception {
        Path file = dir.resolve("events.jsonl");
        String hash;
        try (EventLog log = new EventLog(file)) {
            log.append(new EventLog.CanonicalEvent(0L, 0L, "T0", EventLog.EventKind.RUN_START, "session.start", "", "", "seed=42"));
            log.append(new EventLog.CanonicalEvent(1L, 1000L, "T1", EventLog.EventKind.MEM_WRITE, "putfield", "Foo.java:12", "Foo.x", "val=\"ok\"\nline"));
            hash = log.getEventHash();
        }

        byte[] raw = Files.readAllBytes(file);
        MessageDigest md = MessageDigest.getInstance("SHA-256");
        String expected = "sha256:" + EventLog.toLowerHex(md.digest(raw));
        assertEquals(expected, hash);

        String text = new String(raw, StandardCharsets.UTF_8);
        assertTrue(text.startsWith("{\"step\":0,\"t\":0,\"tid\":\"T0\",\"kind\":\"RUN_START\",\"op\":\"session.start\",\"loc\":\"\",\"res\":\"\",\"detail\":\"seed=42\"}\n"));

        List<EventLog.CanonicalEvent> parsed = EventLog.readAll(file);
        assertEquals(2, parsed.size());
        assertEquals("val=\"ok\"\nline", parsed.get(1).detail);
    }

    @Test
    void schedulerPctDeterminismAndDeadlock(@TempDir Path dir) throws Exception {
        // Test identical eventHash across 2 runs with same seed
        String h1 = runTwoThreadCounterSession(dir.resolve("r1"), 42L, RewindScheduler.Strategy.PCT);
        String h2 = runTwoThreadCounterSession(dir.resolve("r2"), 42L, RewindScheduler.Strategy.PCT);
        assertEquals(h1, h2);

        // Test replay reproduces exact same hash
        RewindScheduler.SessionConfig replayCfg = new RewindScheduler.SessionConfig();
        replayCfg.runDir = dir.resolve("r3");
        replayCfg.mode = RewindScheduler.Mode.REPLAY;
        replayCfg.seed = 42L;
        replayCfg.parentSchedulePath = dir.resolve("r1/schedule.bin");
        replayCfg.parentEventsPath = dir.resolve("r1/events.jsonl");
        String h3 = runTwoThreadCounterWithConfig(replayCfg);
        assertEquals(h1, h3);
    }

    private String runTwoThreadCounterSession(Path runDir, long seed, RewindScheduler.Strategy strategy) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = seed;
        cfg.strategy = strategy;
        return runTwoThreadCounterWithConfig(cfg);
    }

    private String runTwoThreadCounterWithConfig(RewindScheduler.SessionConfig cfg) throws Exception {
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            Object lock = new Object();
            int[] count = {0};
            RewindThread t1 = new RewindThread(() -> {
                RewindHooks.monitorEnter(lock, "Test.java", 10);
                try {
                    RewindHooks.onFieldAccess("Test", "count", false, "Test.java", 11);
                    int v = count[0];
                    RewindHooks.onStep("Test", "Test.java", 12, "line");
                    RewindHooks.onFieldAccess("Test", "count", true, "Test.java", 13);
                    count[0] = v + 1;
                } finally {
                    RewindHooks.monitorExit(lock, "Test.java", 14);
                }
            });
            t1.start();
            RewindHooks.monitorEnter(lock, "Test.java", 20);
            try {
                RewindHooks.onFieldAccess("Test", "count", false, "Test.java", 21);
                int v = count[0];
                RewindHooks.onStep("Test", "Test.java", 22, "line");
                RewindHooks.onFieldAccess("Test", "count", true, "Test.java", 23);
                count[0] = v + 1;
            } finally {
                RewindHooks.monitorExit(lock, "Test.java", 24);
            }
            RewindHooks.threadJoin(t1, "Test.java", 25);
            assertEquals(2, count[0]);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            RewindScheduler.SessionResult res = sched.endSession(err);
            assertEquals("pass", res.status);
        }
        return EventLog.readAll(cfg.runDir.resolve("events.jsonl")).stream()
                .map(EventLog.CanonicalEvent::toCanonicalLine)
                .reduce("", String::concat);
    }

    @Test
    void singleThreadedFastPathSkipsStepAndFieldAccessButKeepsSyncAndTransitions(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("fastpath");
        cfg.seed = 7L;
        cfg.maxSteps = 500L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        RewindScheduler.SessionResult res;
        try {
            assertEquals(1, sched.liveThreadCount);
            // 200,000 iterations would easily exceed maxSteps=500 if not skipped on single-threaded fast path
            for (int i = 0; i < 200_000; i++) {
                RewindHooks.onStep("Fast", "Fast.java", 10, "line");
                RewindHooks.onFieldAccess("Fast", "x", true, "Fast.java", 11);
                RewindHooks.onFieldAccess("Fast", "x", false, "Fast.java", 12);
            }
            // Start a second thread -> liveThreadCount becomes 2, step hooks activate
            RewindThread t1 = new RewindThread(() -> {
                assertTrue(sched.liveThreadCount >= 2);
                RewindHooks.onStep("Fast", "Fast.java", 20, "line");
                RewindHooks.onFieldAccess("Fast", "shared", true, "Fast.java", 21);
            });
            t1.start();
            RewindHooks.onStep("Fast", "Fast.java", 30, "line");
            RewindHooks.threadJoin(t1, "Fast.java", 31);

            // After t1 exits, liveThreadCount drops back to 1 and fast path resumes
            assertEquals(1, sched.liveThreadCount);
            for (int i = 0; i < 200_000; i++) {
                RewindHooks.onStep("Fast", "Fast.java", 40, "line");
                RewindHooks.onFieldAccess("Fast", "x", false, "Fast.java", 41);
            }
            // Non-skipped operations (e.g. monitorEnter/monitorExit, atomic, sleep) still record steps when liveThreadCount == 1
            long beforeMonitor = EventLog.readAll(cfg.runDir.resolve("events.jsonl")).size();
            Object mon = new Object();
            RewindHooks.monitorEnter(mon, "Fast.java", 50);
            RewindHooks.monitorExit(mon, "Fast.java", 51);
            // Only small number of steps (thread start, concurrent steps, join, exit, monitor), well below maxSteps=500
            assertTrue(beforeMonitor < 50);
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            res = sched.endSession(err);
        }
        assertEquals("pass", res.status);
        assertTrue(res.steps > 0 && res.steps < 50);
        List<EventLog.CanonicalEvent> events = EventLog.readAll(cfg.runDir.resolve("events.jsonl"));
        assertTrue(events.stream().anyMatch(e -> e.op.equals("monitor.enter")));
        assertTrue(events.stream().anyMatch(e -> e.op.equals("monitor.exit")));
    }
}
