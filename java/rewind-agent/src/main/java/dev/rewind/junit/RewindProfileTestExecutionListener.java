package dev.rewind.junit;

import dev.rewind.rt.RewindProfileRecorder;
import dev.rewind.rt.RewindSyncSketchRecorder;
import org.junit.platform.engine.TestExecutionResult;
import org.junit.platform.engine.TestSource;
import org.junit.platform.engine.support.descriptor.ClassSource;
import org.junit.platform.engine.support.descriptor.MethodSource;
import org.junit.platform.launcher.TestExecutionListener;
import org.junit.platform.launcher.TestIdentifier;

/**
 * JUnit Platform {@link TestExecutionListener} auto-discovered via {@code ServiceLoader}.
 *
 * <p>When Rewind profile mode ({@link RewindProfileRecorder} / {@link RewindSyncSketchRecorder})
 * is enabled and deterministic scheduling ({@code -Drewind.active=true}) is off, forwards any
 * failed test or container execution to the active profile recorders without starting
 * {@code RewindScheduler}.
 */
public final class RewindProfileTestExecutionListener implements TestExecutionListener {

    public RewindProfileTestExecutionListener() {
    }

    @Override
    public void executionFinished(TestIdentifier testIdentifier, TestExecutionResult testExecutionResult) {
        if (testIdentifier == null || testExecutionResult == null) {
            return;
        }
        if (testExecutionResult.getStatus() != TestExecutionResult.Status.FAILED) {
            return;
        }
        if (isRewindActive()) {
            return;
        }
        boolean profileOn = RewindProfileRecorder.isEnabled();
        boolean sketchOn = RewindSyncSketchRecorder.isEnabled();
        if (!profileOn && !sketchOn) {
            return;
        }
        try {
            String target = resolveTarget(testIdentifier);
            Throwable cause = testExecutionResult.getThrowable().orElse(null);
            if (profileOn) {
                RewindProfileRecorder.markFailure(target, cause);
            }
            if (sketchOn) {
                RewindSyncSketchRecorder.markFailure(target, cause);
            }
        } catch (Throwable ignored) {
            // Never interfere with JUnit reporting.
        }
    }

    private static boolean isRewindActive() {
        if (Boolean.parseBoolean(System.getProperty("rewind.active", "false"))) {
            return true;
        }
        String env = System.getenv("REWIND_ACTIVE");
        return "true".equalsIgnoreCase(env) || "1".equals(env);
    }

    private static String resolveTarget(TestIdentifier id) {
        if (id.getSource().isPresent()) {
            TestSource src = id.getSource().get();
            if (src instanceof MethodSource) {
                MethodSource ms = (MethodSource) src;
                return ms.getClassName() + "#" + ms.getMethodName();
            }
            if (src instanceof ClassSource) {
                return ((ClassSource) src).getClassName();
            }
        }
        String display = id.getDisplayName();
        return (display != null && !display.isEmpty()) ? display : id.getUniqueId();
    }
}
