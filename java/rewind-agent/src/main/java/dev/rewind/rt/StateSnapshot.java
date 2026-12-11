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
import java.util.Set;
import java.util.TimeZone;
import java.util.TreeMap;

/**
 * Captures real JVM global state (system properties, default timezone/locale,
 * working directory, and live non-daemon user threads) for leak detection.
 */
public final class StateSnapshot {
    private static final Set<String> INTERNAL_THREAD_NAMES = Collections.singleton(
            "junit-jupiter-timeout-watcher"
    );
    public final Map<String, String> sysProps;
    public final String timeZoneId;
    public final String localeTag;
    public final String cwd;
    public final Map<Long, String> liveUserThreads;

    private StateSnapshot(
            Map<String, String> sysProps,
            String timeZoneId,
            String localeTag,
            String cwd,
            Map<Long, String> liveUserThreads
    ) {
        this.sysProps = sysProps;
        this.timeZoneId = timeZoneId;
        this.localeTag = localeTag;
        this.cwd = cwd;
        this.liveUserThreads = liveUserThreads;
    }

    public static StateSnapshot capture() {
        return capture(RewindScheduler.current());
    }

    public static StateSnapshot capture(RewindScheduler sched) {
        Map<String, String> props = new TreeMap<>();
        Properties sys = System.getProperties();
        synchronized (sys) {
            for (Map.Entry<Object, Object> e : sys.entrySet()) {
                props.put(String.valueOf(e.getKey()), String.valueOf(e.getValue()));
            }
        }

        String tzId = TimeZone.getDefault().getID();
        String locTag = Locale.getDefault().toLanguageTag();
        String workDir = Paths.get("").toAbsolutePath().normalize().toString();

        Map<Long, String> threads = new LinkedHashMap<>();
        for (Thread t : Thread.getAllStackTraces().keySet()) {
            if (isTrackedUserThread(t, sched)) {
                threads.put(t.getId(), t.getName() != null ? t.getName() : "");
            }
        }
        if (sched != null) {
            sched.collectLiveNonDaemonManagedThreads(threads);
        }

        return new StateSnapshot(
                Collections.unmodifiableMap(props),
                tzId,
                locTag,
                workDir,
                Collections.unmodifiableMap(threads)
        );
    }

    static boolean isTrackedUserThread(Thread t, RewindScheduler sched) {
        if (t == null || !t.isAlive() || t.isDaemon()) {
            return false;
        }
        String name = t.getName();
        if (RewindScheduler.isJvmInternalThread(name)
                || (name != null && (INTERNAL_THREAD_NAMES.contains(name)
                || name.startsWith("junit-jupiter-timeout-watcher")))) {
            return false;
        }
        if (name != null && name.startsWith("rewind-")) {
            return false;
        }
        if (RewindExecutor.isIdleWorker(t)) {
            return false;
        }
        if (RewindAsyncBoundary.isIdleExternalWorker(t)) {
            return false;
        }
        if (sched != null && sched.isManagedThreadExited(t)) {
            return false;
        }
        return true;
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
            if ("user.dir".equals(key)) {
                continue;
            }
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
            if ("user.dir".equals(key)) {
                continue;
            }
            if (!after.sysProps.containsKey(key)) {
                diffs.add("sysprop[" + key + "] removed");
            }
        }

        if (!Objects.equals(this.timeZoneId, after.timeZoneId)) {
            diffs.add("timezone=" + this.timeZoneId + "->" + after.timeZoneId);
        }
        if (!Objects.equals(this.localeTag, after.localeTag)) {
            diffs.add("locale=" + this.localeTag + "->" + after.localeTag);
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
}
