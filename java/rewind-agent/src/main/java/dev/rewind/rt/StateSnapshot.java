package dev.rewind.rt;

import java.nio.file.Path;
import java.nio.file.Paths;
import java.util.ArrayList;
import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Objects;
import java.util.Properties;
import java.util.TimeZone;
import java.util.TreeMap;

/**
 * Captures real JVM global state (system properties, default timezone/locale,
 * working directory, and live non-daemon user threads) for leak detection.
 */
public final class StateSnapshot {
    public final Map<String, String> sysProps;
    public final TimeZone timeZone;
    public final String timeZoneId;
    public final Locale locale;
    public final Locale formatLocale;
    public final Locale displayLocale;
    public final String localeTag;
    public final String formatLocaleTag;
    public final String displayLocaleTag;
    public final String cwd;
    public final Map<Long, String> liveUserThreads;

    private StateSnapshot(
            Map<String, String> sysProps,
            TimeZone timeZone,
            String timeZoneId,
            Locale locale,
            Locale formatLocale,
            Locale displayLocale,
            String localeTag,
            String formatLocaleTag,
            String displayLocaleTag,
            String cwd,
            Map<Long, String> liveUserThreads
    ) {
        this.sysProps = sysProps;
        this.timeZone = timeZone;
        this.timeZoneId = timeZoneId;
        this.locale = locale;
        this.formatLocale = formatLocale;
        this.displayLocale = displayLocale;
        this.localeTag = localeTag;
        this.formatLocaleTag = formatLocaleTag;
        this.displayLocaleTag = displayLocaleTag;
        this.cwd = cwd;
        this.liveUserThreads = liveUserThreads;
    }

    public static StateSnapshot capture() {
        return capture(RewindScheduler.current());
    }

    public static StateSnapshot capture(RewindScheduler sched) {
        // Resolve default TimeZone/Locale before snapshotting System.getProperties(), since
        // TimeZone.getDefault() lazily populates the "user.timezone" system property on first call.
        TimeZone rawTz = TimeZone.getDefault();
        TimeZone tz = rawTz != null ? (TimeZone) rawTz.clone() : null;
        String tzId = tz != null ? tz.getID() : null;
        Locale loc = Locale.getDefault();
        Locale formatLoc = Locale.getDefault(Locale.Category.FORMAT);
        Locale displayLoc = Locale.getDefault(Locale.Category.DISPLAY);
        String locTag = loc != null ? loc.toLanguageTag() : null;
        String formatLocTag = formatLoc != null ? formatLoc.toLanguageTag() : null;
        String displayLocTag = displayLoc != null ? displayLoc.toLanguageTag() : null;
        String workDir = Paths.get("").toAbsolutePath().normalize().toString();

        Map<String, String> props = new TreeMap<>();
        Properties sys = System.getProperties();
        synchronized (sys) {
            for (Map.Entry<Object, Object> e : sys.entrySet()) {
                props.put(String.valueOf(e.getKey()), String.valueOf(e.getValue()));
            }
        }

        Map<Long, String> threads = new LinkedHashMap<>();
        for (Map.Entry<Thread, StackTraceElement[]> entry : Thread.getAllStackTraces().entrySet()) {
            Thread t = entry.getKey();
            if (isTrackedUserThread(t, entry.getValue(), sched)) {
                threads.put(t.getId(), t.getName() != null ? t.getName() : "");
            }
        }
        if (sched != null) {
            sched.collectLiveNonDaemonManagedThreads(threads);
        }

        return new StateSnapshot(
                Collections.unmodifiableMap(props),
                tz,
                tzId,
                loc,
                formatLoc,
                displayLoc,
                locTag,
                formatLocTag,
                displayLocTag,
                workDir,
                Collections.unmodifiableMap(threads)
        );
    }

    static boolean isTrackedUserThread(Thread t, RewindScheduler sched) {
        return isTrackedUserThread(t, t != null ? t.getStackTrace() : null, sched);
    }

    static boolean isTrackedUserThread(Thread t, StackTraceElement[] stack, RewindScheduler sched) {
        if (t == null || !t.isAlive() || t.isDaemon()) {
            return false;
        }
        if (isIgnoredNonUserThread(t, stack)) {
            return false;
        }
        if (isExitingThread(t, stack, sched)) {
            return false;
        }
        return true;
    }

    private static boolean isIgnoredNonUserThread(Thread t, StackTraceElement[] stack) {
        if (RewindScheduler.isRewindInternalBypassThread(t)
                || RewindScheduler.isJvmInternalThreadObj(t, stack)
                || RewindExecutor.isIdleWorker(t)
                || RewindAsyncBoundary.isIdleExternalWorker(t)) {
            return true;
        }
        return false;
    }

    static boolean isExitingThread(Thread t, StackTraceElement[] stack, RewindScheduler sched) {
        if (t == null || !t.isAlive() || t.getState() == Thread.State.TERMINATED) {
            return true;
        }
        if (t instanceof RewindThread && ((RewindThread) t).isExiting()) {
            return true;
        }
        if (sched != null && sched.isManagedThreadExited(t)) {
            return true;
        }
        if (stack != null) {
            if (stack.length == 0) {
                return true;
            }
            String topCls = stack[0].getClassName();
            boolean internalTop = topCls != null
                    && (topCls.startsWith("java.")
                    || topCls.startsWith("jdk.")
                    || topCls.startsWith("sun.")
                    || topCls.startsWith("dev.rewind.rt."));
            if (internalTop) {
                if (stack.length <= 2
                        && "java.util.concurrent.ThreadPoolExecutor$Worker".equals(topCls)
                        && "run".equals(stack[0].getMethodName())) {
                    return true;
                }
                for (int i = 0; i < stack.length; i++) {
                    StackTraceElement frame = stack[i];
                    String cls = frame.getClassName();
                    String method = frame.getMethodName();
                    if (("java.lang.Thread".equals(cls) && "exit".equals(method))
                            || ("java.util.concurrent.ThreadPoolExecutor".equals(cls) && "processWorkerExit".equals(method))
                            || ("java.util.concurrent.ForkJoinPool".equals(cls) && "deregisterWorker".equals(method))
                            || ("dev.rewind.rt.RewindScheduler".equals(cls) && "onThreadBodyExit".equals(method))) {
                        return true;
                    }
                }
            }
        }
        return false;
    }

    /**
     * Waits briefly (up to {@code maxWaitMs}) for pool/managed workers that are already
     * in their exit path to finish dying so snapshot leak checks do not flake on teardown races.
     * Threads that are not exiting (e.g. parked/leaked pools or user threads) are never joined.
     */
    public static void drainExitingPoolWorkers(RewindScheduler sched, StateSnapshot baseline, long maxWaitMs) {
        if (maxWaitMs <= 0L) {
            return;
        }
        long waitNs = maxWaitMs > Long.MAX_VALUE / 1_000_000L ? Long.MAX_VALUE / 2L : maxWaitMs * 1_000_000L;
        long deadlineNs = System.nanoTime() + waitNs;
        Thread self = Thread.currentThread();
        for (Map.Entry<Thread, StackTraceElement[]> entry : Thread.getAllStackTraces().entrySet()) {
            long remainingNs = deadlineNs - System.nanoTime();
            if (remainingNs <= 0L) {
                break;
            }
            Thread t = entry.getKey();
            if (t == null || t == self || !t.isAlive() || t.isDaemon()) {
                continue;
            }
            if (baseline != null && baseline.liveUserThreads.containsKey(Long.valueOf(t.getId()))) {
                continue;
            }
            if (isIgnoredNonUserThread(t, entry.getValue())) {
                continue;
            }
            if (!isExitingThread(t, entry.getValue(), sched)) {
                continue;
            }
            if (sched != null && sched.isThreadWaitingInScheduler(t)) {
                continue;
            }
            long remainingSliceMs = Math.max(1L, (remainingNs + 999_999L) / 1_000_000L);
            try {
                t.join(remainingSliceMs);
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
                break;
            }
        }
    }

    /**
     * Compares this baseline snapshot against {@code after} and returns a concise
     * summary of any leaked state, or {@code null} if clean.
     */
    public String diff(StateSnapshot after) {
        if (after == null) {
            return null;
        }
        List<String> diffs = new ArrayList<>();

        for (Map.Entry<String, String> e : after.sysProps.entrySet()) {
            String key = e.getKey();
            if (!this.sysProps.containsKey(key)) {
                diffs.add("sysprop[" + key + "] added=" + e.getValue());
            } else {
                String prev = this.sysProps.get(key);
                if (!Objects.equals(prev, e.getValue())) {
                    diffs.add("sysprop[" + key + "] changed=" + prev + "->" + e.getValue());
                }
            }
        }
        for (String key : this.sysProps.keySet()) {
            if (!after.sysProps.containsKey(key)) {
                diffs.add("sysprop[" + key + "] removed");
            }
        }

        if (!timeZonesEqual(this.timeZone, after.timeZone)) {
            diffs.add(formatTimeZoneDiff(this.timeZone, this.timeZoneId, after.timeZone, after.timeZoneId));
        }
        if (!Objects.equals(this.locale, after.locale)) {
            diffs.add("locale=" + this.locale + "->" + after.locale);
        }
        if (!Objects.equals(this.formatLocale, after.formatLocale)) {
            diffs.add("locale.format=" + this.formatLocale + "->" + after.formatLocale);
        }
        if (!Objects.equals(this.displayLocale, after.displayLocale)) {
            diffs.add("locale.display=" + this.displayLocale + "->" + after.displayLocale);
        }
        if (!Objects.equals(this.cwd, after.cwd)) {
            diffs.add("cwd=" + this.cwd + "->" + after.cwd);
        }

        for (Map.Entry<Long, String> e : after.liveUserThreads.entrySet()) {
            if (!this.liveUserThreads.containsKey(e.getKey())) {
                diffs.add("thread=" + e.getValue() + "(id=" + e.getKey() + ")");
            }
        }

        if (diffs.isEmpty()) {
            return null;
        }
        return String.join("; ", diffs);
    }

    private static boolean timeZonesEqual(TimeZone a, TimeZone b) {
        if (a == b) {
            return true;
        }
        if (a == null || b == null) {
            return false;
        }
        return Objects.equals(a.getID(), b.getID()) && a.hasSameRules(b);
    }

    private static String formatTimeZoneDiff(TimeZone a, String aId, TimeZone b, String bId) {
        if (!Objects.equals(aId, bId)) {
            return "timezone=" + aId + "->" + bId;
        }
        if (a != null && b != null && a.getRawOffset() != b.getRawOffset()) {
            return "timezone=" + aId + "(offset=" + a.getRawOffset() + "->" + b.getRawOffset() + ")";
        }
        return "timezone=" + aId + "(rules changed)";
    }
}
