package dev.rewind.rt;

import java.lang.management.ManagementFactory;
import java.util.Map;
import java.util.Set;

/**
 * Java 8 fallback process-tree inspection; overridden by {@code ProcessHandle} in Java 9+.
 */
public final class RewindProcessSupport {

    private RewindProcessSupport() {
    }

    public static long currentPid() {
        try {
            String name = ManagementFactory.getRuntimeMXBean().getName();
            if (name != null) {
                int at = name.indexOf('@');
                if (at > 0) {
                    return Long.parseLong(name.substring(0, at));
                }
            }
        } catch (Throwable ignored) {
        }
        return -1L;
    }

    public static void collectAliveDescendantPids(Process process, Set<Long> outPids) {
        // ProcessHandle is unavailable on Java 8.
    }

    public static void collectCurrentAliveDescendantPids(Set<Long> outPids) {
        // ProcessHandle is unavailable on Java 8.
    }

    public static void collectTrackedProcessOrphans(
            Process process,
            long selfPid,
            String fallbackCmd,
            Set<Long> directPids,
            Map<Long, String> orphanDetails,
            Map<Long, Runnable> orphanDestroyers) {
        // ProcessHandle is unavailable on Java 8.
    }

    public static void collectPgidOrphans(
            Map<Long, String> pgidNewPids,
            long selfPid,
            Set<Long> directPids,
            Map<Long, String> orphanDetails,
            Map<Long, Runnable> orphanDestroyers) {
        // ProcessHandle is unavailable on Java 8.
    }
}
