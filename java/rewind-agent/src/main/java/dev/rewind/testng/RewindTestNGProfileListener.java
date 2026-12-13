package dev.rewind.testng;

import dev.rewind.rt.RewindCapsuleV2Recorder;
import dev.rewind.rt.RewindProfileRecorder;
import dev.rewind.rt.RewindSyncSketchRecorder;
import org.testng.IClass;
import org.testng.ITestContext;
import org.testng.ITestListener;
import org.testng.ITestNGMethod;
import org.testng.ITestResult;

/**
 * TestNG {@link ITestListener} auto-discovered via {@code ServiceLoader} for
 * {@code org.testng.ITestNGListener}.
 *
 * <p>When deterministic scheduling ({@code -Drewind.active=true}) is off, drives the per-test
 * {@link RewindCapsuleV2Recorder} lifecycle (O(1) reset with zero disk writes on pass/skip,
 * immediate freeze and flush on failure) and forwards failures to active profile recorders
 * ({@link RewindProfileRecorder}, {@link RewindSyncSketchRecorder}).
 */
public final class RewindTestNGProfileListener implements ITestListener {

    public RewindTestNGProfileListener() {
    }

    @Override
    public void onTestStart(ITestResult result) {
        try {
            if (isRewindActive() || !RewindCapsuleV2Recorder.isEnabled()) {
                return;
            }
            RewindCapsuleV2Recorder.beginTest(resolveTarget(result));
        } catch (Throwable ignored) {
            // Never interfere with TestNG reporting.
        }
    }

    @Override
    public void onTestSuccess(ITestResult result) {
        try {
            if (isRewindActive() || !RewindCapsuleV2Recorder.isEnabled()) {
                return;
            }
            RewindCapsuleV2Recorder.recordWorkerPrefixTest(resolveTarget(result));
            RewindCapsuleV2Recorder.resetOnPass();
        } catch (Throwable ignored) {
            // Never interfere with TestNG reporting.
        }
    }

    @Override
    public void onTestFailure(ITestResult result) {
        try {
            if (isRewindActive()) {
                return;
            }
            boolean capsuleOn = RewindCapsuleV2Recorder.isEnabled();
            boolean profileOn = RewindProfileRecorder.isEnabled();
            boolean sketchOn = RewindSyncSketchRecorder.isEnabled();
            if (!capsuleOn && !profileOn && !sketchOn) {
                return;
            }
            String target = resolveTarget(result);
            Throwable cause = result != null ? result.getThrowable() : null;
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
            // Never interfere with TestNG reporting.
        }
    }

    @Override
    public void onTestSkipped(ITestResult result) {
        try {
            if (isRewindActive() || !RewindCapsuleV2Recorder.isEnabled()) {
                return;
            }
            RewindCapsuleV2Recorder.resetOnPass();
        } catch (Throwable ignored) {
            // Never interfere with TestNG reporting.
        }
    }

    @Override
    public void onTestFailedButWithinSuccessPercentage(ITestResult result) {
        try {
            if (isRewindActive() || !RewindCapsuleV2Recorder.isEnabled()) {
                return;
            }
            RewindCapsuleV2Recorder.resetOnPass();
        } catch (Throwable ignored) {
            // Never interfere with TestNG reporting.
        }
    }

    @Override
    public void onTestFailedWithTimeout(ITestResult result) {
        try {
            onTestFailure(result);
        } catch (Throwable ignored) {
            // Never interfere with TestNG reporting.
        }
    }

    @Override
    public void onStart(ITestContext context) {
        try {
            // Explicit implementation for TestNG versions without default ITestListener methods.
        } catch (Throwable ignored) {
            // Never interfere with TestNG reporting.
        }
    }

    @Override
    public void onFinish(ITestContext context) {
        try {
            // Explicit implementation for TestNG versions without default ITestListener methods.
        } catch (Throwable ignored) {
            // Never interfere with TestNG reporting.
        }
    }

    private static boolean isRewindActive() {
        if (Boolean.parseBoolean(System.getProperty("rewind.active", "false"))) {
            return true;
        }
        String env = System.getenv("REWIND_ACTIVE");
        return "true".equalsIgnoreCase(env) || "1".equals(env);
    }

    private static String resolveTarget(ITestResult r) {
        if (r == null) {
            return "";
        }
        IClass testClass = r.getTestClass();
        String className = testClass != null ? testClass.getName() : null;
        ITestNGMethod method = r.getMethod();
        String methodName = method != null ? method.getMethodName() : null;
        if ((className == null || className.isEmpty()) && method != null && method.getRealClass() != null) {
            className = method.getRealClass().getName();
        }
        if (className != null && !className.isEmpty() && methodName != null && !methodName.isEmpty()) {
            return className + "#" + methodName;
        }
        if (className != null && !className.isEmpty()) {
            return className;
        }
        String name = r.getName();
        return name != null ? name : "";
    }
}
