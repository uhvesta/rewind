package dev.rewind.junit4;

import dev.rewind.rt.RewindCapsuleV2Recorder;
import dev.rewind.rt.RewindProfileRecorder;
import dev.rewind.rt.RewindSyncSketchRecorder;
import org.junit.runner.Description;
import org.junit.runner.notification.Failure;
import org.junit.runner.notification.RunListener;

/**
 * JUnit 4 {@link RunListener} for failure-only always-on profiling.
 *
 * <p>When deterministic scheduling ({@code -Drewind.active=true}) is off, drives the per-test
 * {@link RewindCapsuleV2Recorder} lifecycle (O(1) reset with zero disk writes on pass/skip,
 * immediate freeze and flush on failure) and forwards failures to active profile recorders
 * ({@link RewindProfileRecorder}, {@link RewindSyncSketchRecorder}).
 */
public final class RewindJUnit4ProfileRunListener extends RunListener {

    private static final int IDX_FAILED = 0;
    private static final int IDX_SKIPPED = 1;

    private final ThreadLocal<boolean[]> testFlags = new ThreadLocal<boolean[]>() {
        @Override
        protected boolean[] initialValue() {
            return new boolean[2];
        }
    };

    public RewindJUnit4ProfileRunListener() {
    }

    @Override
    public void testStarted(Description description) {
        try {
            if (isRewindActive()) {
                return;
            }
            boolean[] flags = testFlags.get();
            flags[IDX_FAILED] = false;
            flags[IDX_SKIPPED] = false;
            if (RewindCapsuleV2Recorder.isEnabled()) {
                RewindCapsuleV2Recorder.beginTest(resolveTarget(description));
            }
        } catch (Throwable ignored) {
            // Never interfere with JUnit 4 reporting.
        }
    }

    @Override
    public void testFailure(Failure failure) {
        try {
            if (isRewindActive()) {
                return;
            }
            boolean[] flags = testFlags.get();
            flags[IDX_FAILED] = true;
            boolean capsuleOn = RewindCapsuleV2Recorder.isEnabled();
            boolean profileOn = RewindProfileRecorder.isEnabled();
            boolean sketchOn = RewindSyncSketchRecorder.isEnabled();
            if (!capsuleOn && !profileOn && !sketchOn) {
                return;
            }
            Description desc = failure != null ? failure.getDescription() : null;
            Throwable cause = failure != null ? failure.getException() : null;
            String target = resolveTarget(desc);
            if (capsuleOn) {
                RewindCapsuleV2Recorder.flushOnFailure(target, cause);
            }
            if (profileOn) {
                RewindProfileRecorder.markFailure(target, cause);
            }
            if (sketchOn) {
                RewindSyncSketchRecorder.markFailure(target, cause);
            }
        } catch (Throwable ignored) {
            // Never interfere with JUnit 4 reporting.
        }
    }

    @Override
    public void testAssumptionFailure(Failure failure) {
        try {
            if (isRewindActive()) {
                return;
            }
            boolean[] flags = testFlags.get();
            flags[IDX_SKIPPED] = true;
        } catch (Throwable ignored) {
            // Never interfere with JUnit 4 reporting.
        }
    }

    @Override
    public void testFinished(Description description) {
        try {
            if (isRewindActive()) {
                return;
            }
            boolean[] flags = testFlags.get();
            boolean failed = flags[IDX_FAILED];
            boolean skipped = flags[IDX_SKIPPED];
            flags[IDX_FAILED] = false;
            flags[IDX_SKIPPED] = false;
            if (!RewindCapsuleV2Recorder.isEnabled()) {
                return;
            }
            if (!failed) {
                if (!skipped) {
                    RewindCapsuleV2Recorder.recordWorkerPrefixTest(resolveTarget(description));
                }
                RewindCapsuleV2Recorder.resetOnPass();
            }
        } catch (Throwable ignored) {
            // Never interfere with JUnit 4 reporting.
        }
    }

    private static boolean isRewindActive() {
        if (Boolean.parseBoolean(System.getProperty("rewind.active", "false"))) {
            return true;
        }
        String env = System.getenv("REWIND_ACTIVE");
        return "true".equalsIgnoreCase(env) || "1".equals(env);
    }

    private static String resolveTarget(Description d) {
        if (d == null) {
            return "";
        }
        String className = d.getClassName();
        String methodName = d.getMethodName();
        if (className != null && !className.isEmpty() && methodName != null && !methodName.isEmpty()) {
            return className + "#" + methodName;
        }
        if (className != null && !className.isEmpty()) {
            return className;
        }
        String display = d.getDisplayName();
        return display != null ? display : "";
    }
}
