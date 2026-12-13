package dev.rewind.rt;

import java.util.ArrayList;
import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.Callable;

/**
 * Process-wide instrumentation coverage ledger.
 *
 * <p>Every class the agent could not instrument (transform failure, re-entrant definition skipped by the
 * transformer guard) and every class instrumented at reduced granularity is recorded here, whether it
 * happened before a session started, during setup, or after the target was reached. A class defined
 * without instrumentation stays uninstrumented for the JVM lifetime, so the ledger is cumulative across
 * warm-worker sessions. Recording never touches the event stream: class loading order depends on JVM
 * warm-up, so it must stay outside the replay hash.
 */
public final class RewindInstrumentationCoverage {
    /** Distinct (class, reason) entries kept in detail; the total count is always exact. */
    public static final int MAX_ENTRIES = 32;

    /** The class was defined with no Rewind instrumentation at all. */
    public static final String KIND_UNINSTRUMENTED = "uninstrumented";
    /** The class was instrumented, but at a coarser granularity than requested. */
    public static final String KIND_DEGRADED = "degraded";

    public static final class Gap {
        public final String className;
        public final String kind;
        public final String reason;
        public final String phase;
        /** "dir", "jar", or "none" (no code source, e.g. generated classes). */
        public final String codeSource;

        Gap(String className, String kind, String reason, String phase, String codeSource) {
            this.className = className;
            this.kind = kind;
            this.reason = reason;
            this.phase = phase;
            this.codeSource = codeSource;
        }

        public boolean isUninstrumented() {
            return KIND_UNINSTRUMENTED.equals(kind);
        }
    }

    private static final Object LOCK = new Object();
    private static final Map<String, Gap> GAPS = new LinkedHashMap<String, Gap>();
    private static long totalCount = 0L;
    /** Set by RewindScheduler's static initializer; until then no session can exist ("pre_session"). */
    private static volatile Callable<String> phaseSource;

    private RewindInstrumentationCoverage() {
    }

    /** Installs the session-phase provider (pre_session, setup or target). */
    public static void setPhaseSource(Callable<String> source) {
        phaseSource = source;
    }

    static Callable<String> getPhaseSource() {
        return phaseSource;
    }

    private static String currentPhase() {
        Callable<String> src = phaseSource;
        if (src == null) {
            return "pre_session";
        }
        try {
            String phase = src.call();
            return phase != null ? phase : "pre_session";
        } catch (Throwable ignored) {
            return "unknown";
        }
    }

    /**
     * Records one coverage gap. {@code codeSourceLocation} is the defining code source URL text (or null).
     */
    public static void record(String internalName, String kind, String reason, String codeSourceLocation) {
        String cls = internalName != null ? internalName : "";
        String k = kind != null ? kind : KIND_UNINSTRUMENTED;
        String why = truncate(reason != null ? reason : "", 240);
        String phase = currentPhase();
        String cs = classifyCodeSource(codeSourceLocation);
        synchronized (LOCK) {
            totalCount++;
            String key = cls + "\u0000" + k;
            if (!GAPS.containsKey(key) && GAPS.size() < MAX_ENTRIES) {
                GAPS.put(key, new Gap(cls, k, why, phase, cs));
            }
        }
    }

    public static List<Gap> snapshot() {
        synchronized (LOCK) {
            if (GAPS.isEmpty()) {
                return Collections.emptyList();
            }
            return Collections.unmodifiableList(new ArrayList<Gap>(GAPS.values()));
        }
    }

    public static long totalCount() {
        synchronized (LOCK) {
            return totalCount;
        }
    }

    /** Test-only: forget all recorded gaps. */
    public static void resetForTest() {
        synchronized (LOCK) {
            GAPS.clear();
            totalCount = 0L;
        }
    }

    static String classifyCodeSource(String location) {
        if (location == null || location.isEmpty()) {
            return "none";
        }
        String loc = location;
        int bang = loc.indexOf("!/");
        if (loc.startsWith("jar:") || bang >= 0) {
            return "jar";
        }
        if (loc.endsWith("/") || loc.endsWith("\\")) {
            return "dir";
        }
        return "jar";
    }

    /**
     * Whether a gap is in the application under test rather than a third-party library: classes defined
     * from a directory (build output such as {@code build/classes}, {@code target/classes}) or sharing the
     * target's package root (first three package segments; covers Bazel and multi-module jars).
     */
    public static boolean isApplicationClass(Gap gap, String targetName) {
        if (gap == null) {
            return false;
        }
        if ("dir".equals(gap.codeSource)) {
            return true;
        }
        String targetRoot = packageRoot(targetToInternalName(targetName));
        return targetRoot != null && gap.className.startsWith(targetRoot);
    }

    private static String targetToInternalName(String targetName) {
        if (targetName == null) {
            return null;
        }
        String t = targetName.trim();
        int hash = t.indexOf('#');
        if (hash >= 0) {
            t = t.substring(0, hash);
        }
        int paren = t.indexOf('(');
        if (paren >= 0) {
            t = t.substring(0, paren);
        }
        return t.isEmpty() ? null : t.replace('.', '/');
    }

    /** First three package segments (the whole package when shorter) with a trailing slash. */
    static String packageRoot(String internalName) {
        if (internalName == null) {
            return null;
        }
        int lastSlash = internalName.lastIndexOf('/');
        if (lastSlash <= 0) {
            return null;
        }
        String pkg = internalName.substring(0, lastSlash);
        int end = -1;
        for (int i = 0; i < 3; i++) {
            end = pkg.indexOf('/', end + 1);
            if (end < 0) {
                return pkg + "/";
            }
        }
        return pkg.substring(0, end) + "/";
    }

    private static String truncate(String s, int max) {
        return s.length() <= max ? s : s.substring(0, max) + "...";
    }
}
