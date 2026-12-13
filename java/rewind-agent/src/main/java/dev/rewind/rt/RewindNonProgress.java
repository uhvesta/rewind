package dev.rewind.rt;

/**
 * Per-thread "non-progressing execution" state (A2:TIME-01, A2:TIME-06).
 *
 * <p>A managed thread is <em>non-progressing</em> while every step it has taken since its last progress point is
 * either a loop back-edge / neutral execution step / recognised spin operation, or a read of one of a small set of
 * memory locations (at most {@link #READ_SET} distinct {@code (resource, site)} pairs) that it has already read since
 * that point. Progress points are: any write by the thread, sync acquire/release, thread start, sleep, blocking,
 * external I/O, wake-ups of other threads, or a read of a location outside the small set (a scan over ever-new
 * elements is computation, not a busy-wait).
 *
 * <p>The state is per thread, so activity of an unrelated thread never resets it, and it is a pure function of the
 * thread's own recorded events, so it evolves identically in RUN, REPLAY and the FORK prefix.
 *
 * <p>All methods are called with the scheduler lock held.
 */
final class RewindNonProgress {
    /** Distinct (resource, site) read keys a busy-wait may cycle through before reads count as progress. */
    static final int READ_SET = 8;

    /** Non-progress steps every runnable thread must have accumulated before a bounded clock escape may fire. */
    static final int ESCAPE_STEPS = 256;

    /** Upper bound on one escape jump; the jump never exceeds the earliest pending deadline either. */
    static final long ESCAPE_MAX_JUMP_NS = 10_000_000L;

    private final int[] readKeys = new int[READ_SET];
    private final Object[] readTargets = new Object[READ_SET];
    private int readCount = 0;
    private int steps = 0;
    private String loc = "";

    /** Steps since this thread's last progress point. */
    int steps() {
        return steps;
    }

    /** Source location of the most recent non-progress step (for livelock diagnosis). */
    String loc() {
        return loc;
    }

    boolean isNonProgressing(int threshold) {
        return steps >= threshold;
    }

    /** A memory read. Re-reading a known location is non-progress; a new location beyond the set is progress. */
    void noteRead(String res, String site) {
        noteRead(res, site, null);
    }

    /** A memory read qualified by target object identity. */
    void noteRead(String res, String site, Object target) {
        int key = (res != null ? res.hashCode() : 0) * 31 + (site != null ? site.hashCode() : 0);
        for (int i = 0; i < readCount; i++) {
            if (readKeys[i] == key && readTargets[i] == target) {
                bump(site);
                return;
            }
        }
        if (readCount < READ_SET) {
            readKeys[readCount] = key;
            readTargets[readCount] = target;
            readCount++;
            bump(site);
            return;
        }
        steps = 0;
        java.util.Arrays.fill(readTargets, null);
        readKeys[0] = key;
        readTargets[0] = target;
        readCount = 1;
    }

    /** A loop back-edge, a neutral execution step or a recognised spin operation. */
    void noteNeutral(String site) {
        bump(site);
    }

    /** Anything observable by other threads (writes, sync, start, sleep, blocking, I/O, wake-ups). */
    void noteProgress() {
        steps = 0;
        readCount = 0;
        java.util.Arrays.fill(readTargets, null);
    }

    /** After a clock escape the thread must accumulate a fresh window before the next escape. */
    void restartWindow() {
        steps = 0;
    }

    /** True when every runnable thread has been non-progressing for at least {@link #ESCAPE_STEPS} steps. */
    static boolean allNonProgressing(java.util.List<RewindScheduler.ThreadState> runnable) {
        if (runnable.isEmpty()) {
            return false;
        }
        for (int i = 0; i < runnable.size(); i++) {
            RewindScheduler.ThreadState ts = runnable.get(i);
            if (ts.clinitDepth > 0 || !ts.nonProgress.isNonProgressing(ESCAPE_STEPS)) {
                return false;
            }
        }
        return true;
    }

    /**
     * Livelock diagnosis appended to a {@code max_steps exceeded} failure: returns "" unless timed waiters are
     * pending and every runnable thread is non-progressing.
     */
    static String livelockDiagnosis(java.util.Collection<RewindScheduler.ThreadState> threads, long vtNs, long horizonNs) {
        StringBuilder spinners = new StringBuilder();
        StringBuilder waiters = new StringBuilder();
        int nSpin = 0;
        int nWait = 0;
        for (RewindScheduler.ThreadState ts : threads) {
            if (ts.exited) {
                continue;
            }
            if (ts.status == RewindScheduler.ThreadStatus.RUNNABLE) {
                if (ts.nonProgress.steps() <= 0) {
                    return "";
                }
                if (nSpin < 4) {
                    spinners.append(nSpin > 0 ? ", " : "").append(ts.tid).append(" at ")
                            .append(ts.nonProgress.loc().isEmpty() ? "?" : ts.nonProgress.loc())
                            .append(" (").append(ts.nonProgress.steps()).append(" steps without progress)");
                }
                nSpin++;
            } else if (ts.status == RewindScheduler.ThreadStatus.BLOCKED && ts.hasTimeout) {
                if (nWait < 4) {
                    waiters.append(nWait > 0 ? ", " : "").append(ts.tid).append(" wakes at vtime ")
                            .append(ts.wakeTimeNs).append("ns");
                    if (ts.wakeTimeNs > horizonNs) {
                        waiters.append(" (beyond the ").append(horizonNs).append("ns virtual-timeout horizon)");
                    }
                }
                nWait++;
            }
        }
        if (nSpin == 0 || nWait == 0) {
            return "";
        }
        return "; livelock suspected at vtime " + vtNs + "ns: every runnable thread only re-read memory / looped "
                + "without progress (" + spinners + (nSpin > 4 ? ", ..." : "") + ") while timed waiters were pending ("
                + waiters + (nWait > 4 ? ", ..." : "") + ")";
    }

    private void bump(String site) {
        if (steps < Integer.MAX_VALUE) {
            steps++;
        }
        if (site != null) {
            loc = site;
        }
    }
}
