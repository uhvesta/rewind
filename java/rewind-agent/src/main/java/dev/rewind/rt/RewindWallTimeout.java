package dev.rewind.rt;

import dev.rewind.rt.RewindScheduler.FailureInfo;
import dev.rewind.rt.RewindScheduler.SessionResult;

/**
 * Wall-clock watchdog verdict (F-FRAME-01): the text and the {@code wall_timeout} result the in-JVM watchdog
 * records before it halts a worker, so the user sees the limit, the phase and where the worker was stuck instead
 * of a bare exit 137.
 */
public final class RewindWallTimeout {

    /** Frames of the stuck thread included in the diagnostic. */
    public static final int STACK_FRAMES = 8;

    private RewindWallTimeout() {
    }

    /** Human phase: setup (target not started) or the running target. */
    public static String phase(boolean targetReached, String targetName) {
        if (!targetReached) {
            return "setup (test framework discovery / class loading; target not started)";
        }
        return "target " + (targetName != null && !targetName.isEmpty() ? targetName : "<unnamed>");
    }

    /** First frame outside the rewind runtime, falling back to the top frame; null when there is none. */
    public static StackTraceElement firstUserFrame(StackTraceElement[] frames) {
        if (frames == null || frames.length == 0) {
            return null;
        }
        for (StackTraceElement el : frames) {
            String cls = el.getClassName();
            if (!cls.startsWith("dev.rewind.rt.") && !cls.startsWith("dev.rewind.agent.")) {
                return el;
            }
        }
        return frames[0];
    }

    /** {@code T1 "main" at a.B.c(B.java:1) <- ...}, at most {@code maxFrames} frames. */
    public static String where(String tid, String threadName, StackTraceElement[] frames, int maxFrames) {
        StringBuilder sb = new StringBuilder();
        if (tid != null && !tid.isEmpty()) {
            sb.append(tid).append(' ');
        }
        sb.append('"').append(threadName != null ? threadName : "?").append('"');
        if (frames == null || frames.length == 0) {
            return sb.append(" (no stack available)").toString();
        }
        int limit = Math.min(frames.length, Math.max(1, maxFrames));
        sb.append(" at ").append(frames[0]);
        for (int i = 1; i < limit; i++) {
            sb.append(" <- ").append(frames[i]);
        }
        if (frames.length > limit) {
            sb.append(" <- ... ").append(frames.length - limit).append(" more");
        }
        return sb.toString();
    }

    /** {@code wall-clock timeout of <N>ms exceeded during <phase> after <S> scheduler steps; <where>}. */
    public static String message(long wallTimeoutMs, String phase, long steps, String where) {
        return "wall-clock timeout of " + wallTimeoutMs + "ms exceeded during " + phase
                + " after " + steps + " scheduler steps; " + where;
    }

    /**
     * Turns {@code r} into the watchdog verdict. A verdict the scheduler had already reached ({@code priorAbort},
     * e.g. deadlock or max_steps, which the JVM then failed to unwind from) stays the primary failure and only
     * gains the wall-clock note; otherwise the run becomes {@code status=timeout}, {@code kind=wall_timeout}.
     */
    public static void apply(SessionResult r, FailureInfo priorAbort, String wallMessage, long steps, String tid,
            StackTraceElement userFrame, String stackText) {
        r.validCompletion = false;
        if (priorAbort != null) {
            FailureInfo f = copy(priorAbort);
            f.message = (priorAbort.message != null ? priorAbort.message : priorAbort.kind)
                    + " (then the worker did not unwind: " + wallMessage + ")";
            r.failure = f;
            r.failureMessage = f.message;
            return;
        }
        FailureInfo f = new FailureInfo();
        f.kind = "wall_timeout";
        f.message = wallMessage;
        f.step = steps;
        f.thread = tid;
        if (userFrame != null) {
            f.locFile = userFrame.getFileName() != null ? userFrame.getFileName() : userFrame.getClassName();
            f.locLine = userFrame.getLineNumber() > 0 ? userFrame.getLineNumber() : 0;
            f.locFunction = userFrame.getClassName() + "." + userFrame.getMethodName();
        }
        r.status = "timeout";
        r.exitCode = 124;
        r.failure = f;
        r.failureClass = "wall_timeout";
        r.failureMessage = wallMessage;
        if (stackText != null) {
            r.stackTrace = stackText;
        }
    }

    private static FailureInfo copy(FailureInfo src) {
        FailureInfo f = new FailureInfo();
        f.kind = src.kind;
        f.message = src.message;
        f.step = src.step;
        f.thread = src.thread;
        f.locFile = src.locFile;
        f.locLine = src.locLine;
        f.locFunction = src.locFunction;
        f.deadlockCycle = src.deadlockCycle;
        f.divStep = src.divStep;
        f.divExpected = src.divExpected;
        f.divActual = src.divActual;
        f.detail = src.detail;
        return f;
    }

    /** Result for a watchdog that fired while no scheduler session was active (before start / after end). */
    public static SessionResult noSessionResult(java.nio.file.Path runDir, String targetName, String wallMessage) {
        SessionResult r = RewindScheduler.harnessErrorResult(runDir, targetName, "wall_timeout", wallMessage, 124);
        r.conflictCause = null;
        apply(r, null, wallMessage, 0L, "T0", null, null);
        return r;
    }
}
