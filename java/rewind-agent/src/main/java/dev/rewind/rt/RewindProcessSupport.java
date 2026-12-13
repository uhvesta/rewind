package dev.rewind.rt;

import java.io.IOException;
import java.io.InputStream;
import java.lang.management.ManagementFactory;
import java.nio.charset.StandardCharsets;
import java.util.Locale;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.TimeUnit;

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
     * Tri-state liveness (A1:MR-04). Only a {@code kill -0} that fails with "No such process" is {@link #DEAD};
     * a missing {@code kill}, a timeout, an unexpected error or Windows is {@link #UNKNOWN}.
     */
    public static int processLiveness(long pid) {
        if (pid <= 0L) {
            return UNKNOWN;
        }
        String os = System.getProperty("os.name", "").toLowerCase(Locale.ROOT);
        if (os.contains("win")) {
            return UNKNOWN;
        }
        String pidStr = Long.toString(pid);
        Process proc = null;
        try {
            try {
                proc = new ProcessBuilder("kill", "-0", pidStr)
                        .redirectErrorStream(true)
                        .start();
            } catch (IOException firstErr) {
                proc = new ProcessBuilder("/bin/kill", "-0", pidStr)
                        .redirectErrorStream(true)
                        .start();
            }
            byte[] buf = new byte[256];
            int total = 0;
            try (InputStream is = proc.getInputStream()) {
                byte[] scratch = new byte[256];
                int n;
                while ((n = is.read(scratch)) != -1) {
                    if (total < buf.length) {
                        int copy = Math.min(n, buf.length - total);
                        System.arraycopy(scratch, 0, buf, total, copy);
                        total += copy;
                    }
                }
            }
            if (!proc.waitFor(2L, TimeUnit.SECONDS)) {
                proc.destroyForcibly();
                return UNKNOWN;
            }
            if (proc.exitValue() == 0) {
                return ALIVE;
            }
            String out = new String(buf, 0, total, StandardCharsets.UTF_8).toLowerCase(Locale.ROOT);
            if (out.contains("permitted") || out.contains("eperm")) {
                return ALIVE;
            }
            if (out.contains("no such process") || out.contains("esrch")) {
                return DEAD;
            }
            return UNKNOWN;
        } catch (InterruptedException ie) {
            Thread.currentThread().interrupt();
            return UNKNOWN;
        } catch (Throwable ignored) {
            return UNKNOWN;
        } finally {
            if (proc != null) {
                try {
                    if (proc.isAlive()) {
                        proc.destroyForcibly();
                    }
                } catch (Throwable ignored) {
                }
            }
        }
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
