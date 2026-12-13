package dev.rewind.rt;

import dev.rewind.rt.EventLog.CanonicalEvent;
import dev.rewind.rt.EventLog.EventKind;
import dev.rewind.rt.RewindScheduler.SessionConfig;
import dev.rewind.rt.RewindScheduler.SessionResult;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import java.nio.file.Path;
import java.time.Instant;
import java.time.LocalDate;
import java.time.ZoneOffset;
import java.util.ArrayList;
import java.util.List;

import static org.junit.jupiter.api.Assertions.*;

/**
 * F-PREEMPT-15: a clock-epoch preset forces one wall-clock crossing of its edge per run (seed mod 5 picks the read;
 * 0 means none), so two date reads with no virtual time between them can straddle midnight. nanoTime is untouched.
 */
public class ClockEpochEdgeRtTest {

    private static final LocalDate BEFORE = LocalDate.of(2026, 6, 15);
    private static final LocalDate AFTER = LocalDate.of(2026, 6, 16);
    private static final long EDGE_MS = Instant.parse("2026-06-16T00:00:00Z").toEpochMilli();

    private static final class Reads {
        final List<LocalDate> dates = new ArrayList<>();
        long nanoSpan;
        SessionResult result;
    }

    private static Reads run(Path runDir, long seed, String preset, int reads) throws Exception {
        return run(runDir, seed, preset, reads, null);
    }

    private static Reads run(Path runDir, long seed, String preset, int reads, Path replayOf) throws Exception {
        SessionConfig cfg = new SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = seed;
        cfg.maxSteps = 10_000L;
        cfg.clockEpochPreset = preset;
        if (replayOf != null) {
            cfg.mode = RewindScheduler.Mode.REPLAY;
            cfg.parentSchedulePath = replayOf.resolve("schedule.bin");
            cfg.parentEventsPath = replayOf.resolve("events.jsonl");
        }
        Reads out = new Reads();
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            long n0 = sched.nanoTime();
            for (int i = 0; i < reads; i++) {
                out.dates.add(sched.currentInstant().atZone(ZoneOffset.UTC).toLocalDate());
            }
            out.nanoSpan = sched.nanoTime() - n0;
        } catch (Throwable t) {
            err = t;
        }
        out.result = sched.endSession(err);
        assertEquals("pass", out.result.status);
        return out;
    }

    @Test
    void secondReadCrossesMidnightOnSeedOneButNotSeedZero(@TempDir Path dir) throws Exception {
        Reads seed1 = run(dir.resolve("s1"), 1L, "midnight", 2);
        assertEquals(BEFORE, seed1.dates.get(0));
        assertEquals(AFTER, seed1.dates.get(1), "two back-to-back reads must straddle midnight on seed 1");
        assertTrue(seed1.nanoSpan >= 0L && seed1.nanoSpan < 1_000_000L,
                "monotonic time must not jump with the wall edge: " + seed1.nanoSpan);

        Reads seed0 = run(dir.resolve("s0"), 0L, "midnight", 2);
        assertEquals(BEFORE, seed0.dates.get(0));
        assertEquals(BEFORE, seed0.dates.get(1), "seed%5==0 keeps the old behaviour (no forced crossing)");
        assertTrue(seed0.nanoSpan >= 0L && seed0.nanoSpan < 1_000_000L);
    }

    @Test
    void seedSelectsWhichReadCrossesAndTheEdgeIsExact(@TempDir Path dir) throws Exception {
        for (long seed = 0L; seed < 10L; seed++) {
            Path runDir = dir.resolve("seed-" + seed);
            Reads r = run(runDir, seed, "midnight", 6);
            long k = seed % 5L;
            for (int i = 0; i < r.dates.size(); i++) {
                LocalDate expected = (k != 0L && i >= k) ? AFTER : BEFORE;
                assertEquals(expected, r.dates.get(i), "seed " + seed + " read " + i);
            }
            List<CanonicalEvent> edges = new ArrayList<>();
            for (CanonicalEvent ev : EventLog.readAll(runDir.resolve("events.jsonl"))) {
                if (ev.kind == EventKind.CLOCK_JUMP && "wall.edge".equals(ev.op)) {
                    edges.add(ev);
                }
            }
            assertEquals(k == 0L ? 0 : 1, edges.size(), "seed " + seed);
            if (k != 0L) {
                // Nothing advanced virtual time, so the jump is exactly the 500 ms lead of the preset.
                assertEquals("delta_ns=500000000", edges.get(0).res);
                assertTrue(edges.get(0).detail.contains("edge_ms=" + EDGE_MS), edges.get(0).detail);
            }
        }
    }

    @Test
    void sameSeedGivesIdenticalEvents(@TempDir Path dir) throws Exception {
        Reads a = run(dir.resolve("a"), 3L, "leap_day", 5);
        Reads b = run(dir.resolve("b"), 3L, "leap_day", 5);
        assertEquals(a.dates, b.dates);
        assertEquals(LocalDate.of(2024, 3, 1), a.dates.get(4));
        assertEquals(a.result.eventHash, b.result.eventHash);
        assertEquals(a.result.virtualTimeNs, b.result.virtualTimeNs);

        // Replay of the run reproduces the forced crossing exactly.
        Reads r = run(dir.resolve("replay"), 3L, "leap_day", 5, dir.resolve("a"));
        assertEquals(a.dates, r.dates);
        assertEquals(a.result.eventHash, r.result.eventHash);
    }

    @Test
    void noPresetMeansNoEdge(@TempDir Path dir) throws Exception {
        Reads r = run(dir.resolve("none"), 1L, null, 3);
        assertEquals(r.dates.get(0), r.dates.get(2));
    }
}
