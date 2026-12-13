package dev.rewind.rt;

import dev.rewind.rt.EventLog.CanonicalEvent;
import dev.rewind.rt.EventLog.EventKind;
import dev.rewind.rt.RewindScheduler.Mode;
import dev.rewind.rt.RewindScheduler.SessionConfig;
import dev.rewind.rt.RewindScheduler.SessionResult;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicLong;

import static org.junit.jupiter.api.Assertions.*;

/**
 * F-PREEMPT-14: sleep scale {@code starve}. The first sleep at a site that runs while another managed thread is
 * RUNNABLE gives that thread no progress: the virtual clock advances by the sleep and the sleeper keeps the turn.
 * Exposes "sleep as synchronization" (start a thread, sleep, assert on its result) that the quiescence-driven
 * virtual clock otherwise always satisfies.
 */
public class SleepStarveRtTest {

    private static final String SRC = "SleepStarveRtTest.java";
    private static final long SLEEP_SYNC_MS = 50L;

    @FunctionalInterface
    private interface SessionBody {
        void run(RewindScheduler sched) throws Throwable;
    }

    private static final class Box {
        int value;
    }

    private static SessionConfig newConfig(Path runDir, long seed, String scale) {
        SessionConfig cfg = new SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = seed;
        cfg.maxSteps = 20_000L;
        cfg.sleepScaleFactor = scale;
        return cfg;
    }

    private static SessionResult executeSession(SessionConfig cfg, SessionBody body) throws Exception {
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            body.run(sched);
        } catch (Throwable t) {
            err = t;
        }
        return sched.endSession(err);
    }

    private static RewindThread spawn(SessionBody body, RewindScheduler sched) {
        RewindThread t = new RewindThread(() -> {
            try {
                body.run(sched);
            } catch (RuntimeException | Error e) {
                throw e;
            } catch (Throwable t1) {
                throw new RuntimeException(t1);
            }
        });
        t.start();
        return t;
    }

    private static void joinV(Thread t, int line) throws InterruptedException {
        RewindHooks.threadJoin(t, SRC, line);
    }

    private static List<CanonicalEvent> events(Path runDir) throws Exception {
        return EventLog.readAll(runDir.resolve("events.jsonl"));
    }

    private static boolean hasStarvedSleep(List<CanonicalEvent> evs) {
        for (CanonicalEvent ev : evs) {
            if (ev.kind == EventKind.SLEEP && ev.detail != null && ev.detail.contains("starved=true")) {
                return true;
            }
        }
        return false;
    }

    /** start a thread, sleep "long enough", assert on the thread's result. */
    private static final SessionBody SLEEP_AS_SYNC = sched -> {
        Box box = new Box();
        RewindThread worker = spawn(s -> {
            RewindHooks.onStep("Worker", SRC, 90, "compute");
            box.value = 42;
        }, sched);
        RewindHooks.threadSleep(SLEEP_SYNC_MS, "StarveSite.java", 10);
        int seen = box.value;
        joinV(worker, 96);
        assertEquals(42, seen, "worker result not visible after sleep");
    };

    @Test
    void starveExposesSleepAsSynchronizationAndMarksTimingMargin(@TempDir Path dir) throws Exception {
        List<Long> failingSeeds = new ArrayList<>();
        for (long seed = 0L; seed < 16L; seed++) {
            SessionResult plain = executeSession(newConfig(dir.resolve("plain-" + seed), seed, null), SLEEP_AS_SYNC);
            assertEquals("pass", plain.status, "virtual sleep alone must keep the race hidden (seed " + seed + ")");

            Path starveDir = dir.resolve("starve-" + seed);
            SessionResult starved = executeSession(newConfig(starveDir, seed, "starve"), SLEEP_AS_SYNC);
            if ("pass".equals(starved.status)) {
                // The worker had already run when the sleep started: nothing to starve.
                continue;
            }
            failingSeeds.add(seed);
            assertEquals("fail", starved.status);
            assertNotNull(starved.failure);
            String detail = starved.failure.detail;
            assertNotNull(detail);
            assertTrue(detail.contains("timing_margin sleep_starved=true margin_ns=50000000"), detail);
            assertTrue(detail.contains("sleep_site=StarveSite.java:10"), detail);
            List<CanonicalEvent> evs = events(starveDir);
            assertTrue(hasStarvedSleep(evs), "starved SLEEP event expected (seed " + seed + ")");
            assertTrue(evs.stream().anyMatch(e -> "diag.timing_margin".equals(e.op)
                    && e.detail != null && e.detail.contains("sleep_starved=true")));
            assertTrue(evs.stream().anyMatch(e -> e.kind == EventKind.RUN_END
                    && e.detail != null && e.detail.contains("timing_margin=true")));
            // The clock still saw the sleep pass.
            assertTrue(starved.virtualTimeNs >= SLEEP_SYNC_MS * 1_000_000L, "vtime=" + starved.virtualTimeNs);
        }
        assertFalse(failingSeeds.isEmpty(), "starve must expose sleep-as-sync on some seed in 0..15");

        // A site filter that does not match leaves the run alone.
        long seed = failingSeeds.get(0);
        SessionConfig other = newConfig(dir.resolve("other-site"), seed, "starve");
        other.sleepScaleSite = "OtherSite.java:1";
        assertEquals("pass", executeSession(other, SLEEP_AS_SYNC).status);
        SessionConfig same = newConfig(dir.resolve("same-site"), seed, "starve");
        same.sleepScaleSite = "StarveSite.java:10";
        assertEquals("fail", executeSession(same, SLEEP_AS_SYNC).status);
    }

    @Test
    void starveDoesNotLivelockPollingLoop(@TempDir Path dir) throws Exception {
        boolean anyStarved = false;
        for (long seed = 0L; seed < 10L; seed++) {
            Path runDir = dir.resolve("poll-" + seed);
            AtomicLong polls = new AtomicLong();
            SessionResult res = executeSession(newConfig(runDir, seed, "starve"), sched -> {
                AtomicBoolean done = new AtomicBoolean(false);
                RewindThread worker = spawn(s -> {
                    for (int i = 0; i < 3; i++) {
                        RewindHooks.onStep("PollWorker", SRC, 150, "work");
                    }
                    done.set(true);
                }, sched);
                while (!done.get()) {
                    assertTrue(polls.incrementAndGet() < 1_000L, "polling loop livelocked");
                    RewindHooks.threadSleep(10L, "PollSite.java", 20);
                }
                joinV(worker, 159);
            });
            assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : res.status);
            anyStarved |= hasStarvedSleep(events(runDir));
        }
        assertTrue(anyStarved, "the first poll sleep should be starved on some seed");
    }

    @Test
    void starveStillAdvancesClockForTtlChecks(@TempDir Path dir) throws Exception {
        boolean anyStarved = false;
        for (long seed = 0L; seed < 10L; seed++) {
            Path runDir = dir.resolve("ttl-" + seed);
            SessionResult res = executeSession(newConfig(runDir, seed, "starve"), sched -> {
                RewindThread worker = spawn(s -> {
                    for (int i = 0; i < 20; i++) {
                        RewindHooks.onStep("TtlWorker", SRC, 177, "work");
                    }
                }, sched);
                long t0 = RewindHooks.currentTimeMillis();
                RewindHooks.threadSleep(100L, "TtlSite.java", 30);
                long elapsed = RewindHooks.currentTimeMillis() - t0;
                joinV(worker, 183);
                assertTrue(elapsed >= 100L, "elapsed=" + elapsed);
            });
            assertEquals("pass", res.status, () -> res.failure != null ? res.failure.message : res.status);
            anyStarved |= hasStarvedSleep(events(runDir));
        }
        assertTrue(anyStarved, "the TTL sleep should be starved on some seed");
    }

    @Test
    void starveIsDeterministicAndReplays(@TempDir Path dir) throws Exception {
        long failingSeed = -1L;
        for (long seed = 0L; seed < 16L && failingSeed < 0L; seed++) {
            SessionResult r = executeSession(newConfig(dir.resolve("find-" + seed), seed, "starve"), SLEEP_AS_SYNC);
            if ("fail".equals(r.status)) {
                failingSeed = seed;
            }
        }
        assertTrue(failingSeed >= 0L, "no failing seed in 0..15");

        Path aDir = dir.resolve("a");
        SessionConfig aCfg = newConfig(aDir, failingSeed, "starve");
        SessionResult a = executeSession(aCfg, SLEEP_AS_SYNC);
        SessionResult b = executeSession(newConfig(dir.resolve("b"), failingSeed, "starve"), SLEEP_AS_SYNC);
        assertEquals("fail", a.status);
        assertEquals(a.status, b.status);
        assertEquals(a.eventHash, b.eventHash);
        assertEquals(a.virtualTimeNs, b.virtualTimeNs);

        SessionConfig replay = newConfig(dir.resolve("replay"), failingSeed, "starve");
        replay.mode = Mode.REPLAY;
        replay.strategy = aCfg.strategy;
        replay.depth = aCfg.depth;
        replay.parentSchedulePath = aDir.resolve("schedule.bin");
        replay.parentEventsPath = aDir.resolve("events.jsonl");
        SessionResult r = executeSession(replay, SLEEP_AS_SYNC);
        assertEquals("fail", r.status, () -> r.failure != null ? r.failure.message : r.status);
        assertEquals(a.eventHash, r.eventHash);
        assertEquals(a.virtualTimeNs, r.virtualTimeNs);
    }
}
