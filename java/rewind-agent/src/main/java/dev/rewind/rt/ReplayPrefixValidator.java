package dev.rewind.rt;

import java.io.BufferedReader;
import java.io.IOException;
import java.io.InputStreamReader;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;

/**
 * A2:REP-01 (F-SYNC-48): the replay prefix must execute the recorded operations, not merely schedule the recorded
 * thread ids. Streams the parent's events.jsonl (constant memory) and compares each event the session emits with
 * step in [0, endStep] (excluding session envelope events) against the next parent event in that range, on the same
 * tuple the Rust side compares (step, tid, kind, op, loc, res; not t or detail). The first mismatch is kept; the
 * scheduler turns it into a divergence at its next decision (never inside event emission) or at session end.
 */
final class ReplayPrefixValidator {
    private final Path parentEvents;
    private final long endStep;
    private BufferedReader reader;
    private EventLog.CanonicalEvent pending;
    private boolean parentExhausted;
    private RewindScheduler.FailureInfo mismatch;

    private ReplayPrefixValidator(Path parentEvents, long endStep, BufferedReader reader) {
        this.parentEvents = parentEvents;
        this.endStep = endStep;
        this.reader = reader;
    }

    /** Returns a validator, or null when no prefix can be validated (no parent events file, empty range). */
    static ReplayPrefixValidator open(RewindScheduler.SessionConfig config) {
        if (config == null || config.parentEventsPath == null) {
            return null;
        }
        long end;
        if (config.mode == RewindScheduler.Mode.REPLAY) {
            end = Long.MAX_VALUE;
        } else if (config.mode == RewindScheduler.Mode.FORK && config.forkFromStep != null) {
            end = config.forkFromStep.longValue();
        } else {
            return null;
        }
        if (config.forcedStep != null) {
            // Same window as runner.rs: the forced decision itself is meant to differ.
            end = Math.min(end, config.forcedStep.longValue() - 1L);
        }
        if (end < 0L) {
            return null;
        }
        try {
            if (!Files.isRegularFile(config.parentEventsPath)) {
                return null;
            }
            BufferedReader r = new BufferedReader(new InputStreamReader(
                    Files.newInputStream(config.parentEventsPath), StandardCharsets.UTF_8), 1 << 16);
            return new ReplayPrefixValidator(config.parentEventsPath, end, r);
        } catch (IOException | RuntimeException e) {
            return null;
        }
    }

    /** Called for every emitted event, in emission order. Never throws. */
    void onEvent(long step, String tid, EventLog.EventKind kind, String op, String loc, String res) {
        if (mismatch != null || disabledReason != null || step < 0L || step > endStep
                || isSkippedEvent(kind, op)) {
            return;
        }
        EventLog.CanonicalEvent p = nextParent();
        if (disabledReason != null) {
            return;
        }
        String actual = summary(tid, kind, op, loc, res);
        if (p == null) {
            mismatch = failure(step, "<end of recorded prefix>", actual);
            return;
        }
        if (p.step != step || !eq(p.tid, tid) || p.kind != kind || !eq(p.op, op) || !eq(p.loc, loc)
                || !eq(p.res, res)) {
            mismatch = failure(Math.max(0L, Math.min(step, p.step)),
                    "step " + p.step + ": " + summary(p.tid, p.kind, p.op, p.loc, p.res),
                    "step " + step + ": " + actual);
        }
    }

    /**
     * Verifies that no recorded parent events with {@code step <= endStep} remain unconsumed.
     * Returns the existing mismatch, a newly created truncation mismatch, or {@code null} if complete.
     */
    RewindScheduler.FailureInfo verifyPrefixComplete() {
        if (mismatch != null || disabledReason != null) {
            return mismatch;
        }
        EventLog.CanonicalEvent leftover = nextParent();
        if (disabledReason != null) {
            return null;
        }
        if (leftover != null) {
            mismatch = failure(
                    Math.max(0L, leftover.step),
                    "unconsumed step " + leftover.step + ": "
                            + summary(leftover.tid, leftover.kind, leftover.op, leftover.loc, leftover.res),
                    "<end of child prefix>");
        }
        return mismatch;
    }

    RewindScheduler.FailureInfo getMismatch() {
        return mismatch;
    }

    /** True when the parent file could not be read to the end; the prefix was then not (fully) validated. */
    boolean isDisabled() {
        return disabledReason != null;
    }

    private String disabledReason;

    // An unreadable parent file means "cannot validate", not "diverged": the Rust side still compares eventHash.
    private void disable(String why) {
        if (disabledReason == null) {
            disabledReason = why;
            System.err.println("[rewind] WARNING replay prefix not validated: " + parentEvents + ": " + why);
        }
        parentExhausted = true;
        close();
    }

    void close() {
        BufferedReader r = reader;
        reader = null;
        if (r != null) {
            try {
                r.close();
            } catch (IOException ignored) {
                // read-only stream
            }
        }
    }

    private EventLog.CanonicalEvent nextParent() {
        while (!parentExhausted) {
            String line;
            try {
                line = reader != null ? reader.readLine() : null;
            } catch (IOException e) {
                disable("read error: " + e);
                return null;
            }
            if (line == null) {
                parentExhausted = true;
                close();
                return null;
            }
            if (line.isEmpty()) {
                continue;
            }
            EventLog.CanonicalEvent ev;
            try {
                ev = EventLog.parseLine(line);
            } catch (IOException | RuntimeException e) {
                disable("parse error: " + e);
                return null;
            }
            if (ev.step < 0L || isSkippedEvent(ev.kind, ev.op)) {
                continue;
            }
            if (ev.step > endStep) {
                parentExhausted = true;
                close();
                return null;
            }
            pending = ev;
            return pending;
        }
        return null;
    }

    private boolean isSkippedEvent(EventLog.EventKind kind, String op) {
        if (isEnvelopeEvent(kind, op)) {
            return true;
        }
        if (endStep < Long.MAX_VALUE) {
            return "ASSERTION_ENTRY".equals(op)
                    || "diag.timing_margin".equals(op)
                    || "diag.fragile_assert".equals(op);
        }
        return false;
    }

    private static boolean isEnvelopeEvent(EventLog.EventKind kind, String op) {
        return kind == EventLog.EventKind.RUN_START
                || kind == EventLog.EventKind.RUN_END
                || "replay.reseed".equals(op)
                || "FIRST_BLOCKER".equals(op)
                || "TARGET_ENTRY".equals(op)
                || "TARGET_EXIT".equals(op)
                || "TARGET_START".equals(op)
                || "CAUSAL_BOUNDARY_REACHED".equals(op)
                || "VALID_COMPLETION".equals(op);
    }

    private static boolean eq(String a, String b) {
        return (a == null ? "" : a).equals(b == null ? "" : b);
    }

    private static String summary(String tid, EventLog.EventKind kind, String op, String loc, String res) {
        StringBuilder sb = new StringBuilder();
        sb.append(tid == null ? "" : tid).append(' ').append(kind).append(' ').append(op == null ? "" : op);
        if (loc != null && !loc.isEmpty()) {
            sb.append(" at ").append(loc);
        }
        if (res != null && !res.isEmpty()) {
            sb.append(" res=").append(res);
        }
        return sb.toString();
    }

    private static RewindScheduler.FailureInfo failure(long divStep, String expected, String actual) {
        RewindScheduler.FailureInfo info = new RewindScheduler.FailureInfo();
        info.kind = "divergence";
        info.message = "replay prefix diverged at step " + divStep + ": expected " + expected + ", actual " + actual;
        info.step = divStep;
        info.divStep = divStep;
        info.divExpected = expected;
        info.divActual = actual;
        return info;
    }
}
