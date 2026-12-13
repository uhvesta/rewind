package dev.rewind.rt;

import java.util.HashMap;
import java.util.HashSet;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Set;

/**
 * Ownership decision for processes found only by the process-group scan of {@code detectSubprocess}
 * (A2:WARM-11). Membership in this JVM's process group plus "appeared after the pre-spawn snapshot" does
 * not prove the session started a process: a shared group (Gradle test worker, an embedding build, a
 * sibling worker of the same CLI) holds unrelated processes too. A candidate is destroyed only when
 * ownership is established:
 * <ul>
 *   <li>it is a descendant of this JVM (ppid chain from one {@code ps} snapshot), or</li>
 *   <li>this JVM leads its own dedicated group ({@code pgid == pid}), so every member is by construction
 *       something this JVM (or a descendant) started, including re-parented orphans (ppid 1).</li>
 * </ul>
 * Everything else is report-only. Pure function, no I/O.
 */
final class RewindPgidOwnership {

    private RewindPgidOwnership() {
    }

    /** One row of {@code ps -eo pid=,ppid=,pgid=,comm=}. */
    static final class Row {
        final long pid;
        final long ppid;
        final long pgid;
        final String comm;

        Row(long pid, long ppid, long pgid, String comm) {
            this.pid = pid;
            this.ppid = ppid;
            this.pgid = pgid;
            this.comm = comm != null ? comm : "";
        }
    }

    static final class Decision {
        /** pid -> comm: ownership proven, may be destroyed. */
        final Map<Long, String> destroy = new LinkedHashMap<>();
        /** pid -> comm: in our group and new, but not provably ours; reported, never destroyed. */
        final Map<Long, String> reportOnly = new LinkedHashMap<>();
        /** True when this JVM leads its own process group. */
        boolean dedicatedGroup;
    }

    /**
     * @param selfPid this JVM's pid
     * @param selfPgid this JVM's process group (as seen by the pre-spawn snapshot); {@code <= 0} = unknown
     * @param rows one {@code ps} snapshot of all processes
     * @param preSnapshotPids group members that existed before the first spawn (never candidates)
     * @param trackedPids pids already handled through the spawn hooks (tracked processes and their
     *        descendants): excluded here, they keep their own handling
     */
    static Decision classify(long selfPid, long selfPgid, List<Row> rows, Set<Long> preSnapshotPids,
            Set<Long> trackedPids) {
        Decision d = new Decision();
        if (selfPgid <= 0L || rows == null) {
            return d;
        }
        d.dedicatedGroup = selfPid > 0L && selfPgid == selfPid;
        Map<Long, Long> ppidOf = new HashMap<>();
        for (Row r : rows) {
            ppidOf.put(r.pid, r.ppid);
        }
        for (Row r : rows) {
            if (r.pgid != selfPgid || r.pid == selfPid || r.pid <= 0L) {
                continue;
            }
            if (preSnapshotPids != null && preSnapshotPids.contains(r.pid)) {
                continue;
            }
            if (trackedPids != null && trackedPids.contains(r.pid)) {
                continue;
            }
            if (d.dedicatedGroup || isDescendant(r.pid, selfPid, ppidOf)) {
                d.destroy.put(r.pid, r.comm);
            } else {
                d.reportOnly.put(r.pid, r.comm);
            }
        }
        return d;
    }

    static boolean isDescendant(long pid, long ancestor, Map<Long, Long> ppidOf) {
        if (ancestor <= 0L) {
            return false;
        }
        Set<Long> seen = new HashSet<>();
        Long cur = ppidOf.get(pid);
        while (cur != null && cur > 0L && seen.add(cur)) {
            if (cur == ancestor) {
                return true;
            }
            cur = ppidOf.get(cur);
        }
        return false;
    }
}
