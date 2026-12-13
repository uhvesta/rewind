package dev.rewind.rt;

import java.util.Map;
import java.util.Optional;
import java.util.Set;
import java.util.concurrent.TimeUnit;
import java.util.stream.Stream;

/**
 * Java 9+ MRJAR process-tree inspection backed by {@link ProcessHandle}.
 */
public final class RewindProcessSupport {

    private RewindProcessSupport() {
    }

    public static long currentPid() {
        return ProcessHandle.current().pid();
    }

    /** {@link #processLiveness}: the process positively exists. */
    public static final int ALIVE = 1;
    /** {@link #processLiveness}: the OS positively reported that no such process exists. */
    public static final int DEAD = 0;
    /** {@link #processLiveness}: inspection failed or is unsupported; says nothing about the process. */
    public static final int UNKNOWN = -1;

    public static boolean isProcessAlive(long pid) {
        return processLiveness(pid) == ALIVE;
    }

    /**
     * Tri-state liveness (A1:MR-04). {@link ProcessHandle#of} answering "no such pid" or a handle that is no
     * longer alive is {@link #DEAD}; any inspection error is {@link #UNKNOWN}, never death.
     */
    public static int processLiveness(long pid) {
        if (pid <= 0L) {
            return UNKNOWN;
        }
        try {
            Optional<ProcessHandle> h = ProcessHandle.of(pid);
            if (!h.isPresent()) {
                return DEAD;
            }
            return h.get().isAlive() ? ALIVE : DEAD;
        } catch (Throwable ignored) {
            return UNKNOWN;
        }
    }

    public static void collectAliveDescendantPids(Process process, Set<Long> outPids) {
        if (process == null || outPids == null) {
            return;
        }
        try {
            ProcessHandle h = process.toHandle();
            if (h.isAlive()) {
                outPids.add(h.pid());
                try (Stream<ProcessHandle> desc = h.descendants()) {
                    desc.forEach(dh -> {
                        if (dh.isAlive()) {
                            outPids.add(dh.pid());
                        }
                    });
                }
            }
        } catch (Throwable ignored) {
        }
    }

    public static void collectCurrentAliveDescendantPids(Set<Long> outPids) {
        if (outPids == null) {
            return;
        }
        try (Stream<ProcessHandle> desc = ProcessHandle.current().descendants()) {
            desc.forEach(dh -> {
                if (dh.isAlive()) {
                    outPids.add(dh.pid());
                }
            });
        } catch (Throwable ignored) {
        }
    }

    public static void collectTrackedProcessOrphans(
            Process process,
            long selfPid,
            String fallbackCmd,
            Set<Long> directPids,
            Map<Long, String> orphanDetails,
            Map<Long, Runnable> orphanDestroyers) {
        if (process == null) {
            return;
        }
        try {
            ProcessHandle handle = process.toHandle();
            long childPid = handle.pid();
            directPids.add(childPid);
            try (Stream<ProcessHandle> desc = handle.descendants()) {
                desc.forEach(dh -> {
                    long dpid = dh.pid();
                    if (dpid != selfPid && dh.isAlive()) {
                        orphanDestroyers.putIfAbsent(dpid, () -> destroyHandle(dh));
                        orphanDetails.putIfAbsent(dpid,
                                dh.info().commandLine().orElse(fallbackCmd != null ? fallbackCmd : ""));
                    }
                });
            }
        } catch (Throwable ignored) {
        }
    }

    public static void collectPgidOrphans(
            Map<Long, String> pgidNewPids,
            long selfPid,
            Set<Long> directPids,
            Map<Long, String> orphanDetails,
            Map<Long, Runnable> orphanDestroyers) {
        if (pgidNewPids == null || pgidNewPids.isEmpty()) {
            return;
        }
        for (Map.Entry<Long, String> entry : pgidNewPids.entrySet()) {
            long pid = entry.getKey();
            if (pid == selfPid || directPids.contains(pid) || orphanDestroyers.containsKey(pid)) {
                continue;
            }
            Optional<ProcessHandle> ph = ProcessHandle.of(pid);
            if (ph.isPresent() && ph.get().isAlive()) {
                ProcessHandle handle = ph.get();
                orphanDestroyers.put(pid, () -> destroyHandle(handle));
                orphanDetails.put(pid, entry.getValue());
            }
        }
    }

    private static void destroyHandle(ProcessHandle ph) {
        try {
            if (ph.isAlive()) {
                ph.destroy();
                try {
                    ph.onExit().get(200L, TimeUnit.MILLISECONDS);
                } catch (Throwable ignored) {
                    if (ph.isAlive()) {
                        ph.destroyForcibly();
                    }
                }
            }
        } catch (Throwable ignored) {
        }
    }
}
