package dev.rewind.rt;

import java.nio.file.Files;
import java.nio.file.Path;
import java.util.List;

/**
 * A2:REP-02 (F-SYNC-45): a REPLAY session, and the replay prefix of a FORK session, must consume every recorded
 * decision it was asked to follow. A session that ends before that (a different code path, a skipped tail, an early
 * timeout or error) did not reproduce the recording, whatever its own end status says, so it ends as a divergence
 * naming the first recorded decision that was never reached.
 *
 * <p>Legitimate terminal kinds consume the whole schedule: a deadlock and the end of a run write no record for the
 * decision they stop at, max_steps stops at the same step, and a virtual timeout's terminal clock jump is written
 * before the abort (A2:TIME-04), so its replay consumes it too.
 *
 * <p>FORK: the prefix is required only when a prefix check was asked for, i.e. a forced step (prove, exhaustive: a
 * child that ends before the forced step never made the forced choice) or the parent's events.jsonl exists (the same
 * condition under which the Rust side verifies the fork prefix). A reduced-schedule candidate (minimize mode b) has
 * no parent events on purpose: a candidate that fails earlier than its prefix end is a valid shorter reproduction.
 */
final class ReplayScheduleCoverage {
    private ReplayScheduleCoverage() {
    }

    /** Number of leading schedule records this session must consume; 0 when nothing is required. */
    static long requiredRecords(RewindScheduler.SessionConfig config, ScheduleCodec.ScheduleData parent) {
        if (parent == null || parent.records == null || config == null) {
            return 0L;
        }
        long required;
        if (config.mode == RewindScheduler.Mode.REPLAY) {
            required = parent.records.size();
        } else if (config.mode == RewindScheduler.Mode.FORK && config.forkFromStep != null) {
            if (config.forcedStep == null && !isRegularFile(config.parentEventsPath)) {
                return 0L;
            }
            required = Math.min((long) parent.records.size(), Math.max(0L, config.forkFromStep.longValue()));
        } else {
            return 0L;
        }
        if (config.forcedStep != null) {
            // The forced decision consumes record forcedStep-1; what follows it is no longer the recorded schedule.
            required = Math.min(required, Math.max(0L, config.forcedStep.longValue()));
        }
        return required;
    }

    /**
     * Returns the divergence to report when fewer than {@code required} records were consumed, else null.
     *
     * @param endStatus  the status the session would otherwise end with
     * @param endFailure the failure it would otherwise report (kept in the diagnosis), may be null
     */
    static RewindScheduler.FailureInfo unconsumedDivergence(
            List<ScheduleCodec.StepRecord> records,
            long consumed,
            long required,
            long endStep,
            String endStatus,
            RewindScheduler.FailureInfo endFailure
    ) {
        if (records == null || consumed >= required || consumed < 0L || consumed >= records.size()) {
            return null;
        }
        ScheduleCodec.StepRecord rec = records.get((int) consumed);
        long divStep = consumed + 1L;
        String recDesc = "T" + rec.threadId + " " + kindName(rec.decisionKind);
        StringBuilder ended = new StringBuilder();
        ended.append("run ended at step ").append(endStep).append(" with status ").append(endStatus);
        if (endFailure != null && endFailure.message != null && !endFailure.message.isEmpty()) {
            ended.append(" (").append(endFailure.kind == null ? "" : endFailure.kind + ": ")
                    .append(endFailure.message).append(')');
        }
        RewindScheduler.FailureInfo info = new RewindScheduler.FailureInfo();
        info.kind = "divergence";
        info.message = "replay ended before consuming the recorded schedule: recorded decision at step " + divStep
                + " (" + recDesc + ") was never reached; " + consumed + " of " + required
                + " required records consumed; " + ended;
        info.step = endStep;
        info.thread = "T" + rec.threadId;
        info.divStep = divStep;
        info.divExpected = "step " + divStep + ": " + recDesc + " (unconsumed recorded decision)";
        info.divActual = ended.toString();
        return info;
    }

    static String kindName(byte decisionKind) {
        switch (decisionKind) {
            case ScheduleCodec.KIND_YIELD:
                return "yield";
            case ScheduleCodec.KIND_CLOCK_JUMP:
                return "clock_jump";
            case ScheduleCodec.KIND_UNBLOCK:
                return "unblock";
            case ScheduleCodec.KIND_THREAD_EXIT:
                return "thread_exit";
            default:
                return "kind" + decisionKind;
        }
    }

    private static boolean isRegularFile(Path p) {
        try {
            return p != null && Files.isRegularFile(p);
        } catch (RuntimeException e) {
            return false;
        }
    }
}
