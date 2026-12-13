package dev.rewind.agent;

import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindScheduler.SessionResult;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import java.io.ByteArrayInputStream;
import java.io.InputStream;
import java.net.ProxySelector;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.Arrays;
import java.util.Locale;
import java.util.Properties;
import java.util.concurrent.atomic.AtomicReference;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotEquals;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertSame;
import static org.junit.jupiter.api.Assertions.assertTrue;

/** Runner-side lifecycle of a session: finalization exit codes (A1:WW-09). */
class WarmWorkerLifecycleAgentTest {

    @Test
    void endSessionSafelyIsNonZeroWhenFinalizationThrowsAfterPassingBody(@TempDir Path dir) throws Exception {
        Path resultPath = dir.resolve(".worker_result.json");
        AtomicReference<Throwable> flushed = new AtomicReference<>();
        RuntimeException endErr = new IllegalStateException("teardown exploded");

        int code = RewindRunner.endSessionSafely(
                () -> {
                    throw endErr;
                },
                flushed::set,
                null,
                dir,
                resultPath);

        assertNotEquals(0, code, "a passing body whose finalization threw must not exit 0");
        assertEquals(RewindRunner.FINALIZATION_ERROR_EXIT_CODE, code);
        assertSame(endErr, flushed.get(), "emergency flush gets the finalization error when the body passed");
        String json = new String(Files.readAllBytes(resultPath), StandardCharsets.UTF_8);
        assertTrue(json.contains("\"status\":\"harness_error\""), json);
        assertTrue(json.contains("session_finalization_error"), json);
        assertFalse(json.contains("\"status\":\"pass\""), json);
    }

    @Test
    void endSessionSafelyKeepsAnAlreadyWrittenResultAndStillFailsTheExit(@TempDir Path dir) throws Exception {
        Path resultPath = dir.resolve(".worker_result.json");
        AssertionError bodyFailure = new AssertionError("body failed");
        AtomicReference<Throwable> flushed = new AtomicReference<>();
        int code = RewindRunner.endSessionSafely(
                () -> {
                    Files.write(resultPath, "{\"status\":\"fail\"}".getBytes(StandardCharsets.UTF_8));
                    throw new IllegalStateException("late teardown error");
                },
                flushed::set,
                bodyFailure,
                dir,
                resultPath);
        assertEquals(RewindRunner.FINALIZATION_ERROR_EXIT_CODE, code);
        assertSame(bodyFailure, flushed.get(), "the original failure is what the emergency flush records");
        assertEquals("{\"status\":\"fail\"}",
                new String(Files.readAllBytes(resultPath), StandardCharsets.UTF_8));
    }

    @Test
    void endSessionSafelyReturnsTheSessionExitCodeWhenFinalizationSucceeds(@TempDir Path dir) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve("pass");
        cfg.workerResultPath = cfg.runDir.resolve(".worker_result.json");
        cfg.seed = 3L;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        assertEquals(0, RewindRunner.endSessionSafely(sched, null));
        assertTrue(Files.exists(cfg.workerResultPath));

        SessionResult failing = new SessionResult();
        failing.status = "fail";
        failing.exitCode = 1;
        assertEquals(1, RewindRunner.endSessionSafely(() -> failing, c -> { }, new AssertionError("x"), dir, null));
        assertEquals(RewindRunner.FINALIZATION_ERROR_EXIT_CODE,
                RewindRunner.endSessionSafely(() -> null, c -> { }, null, dir, null));
    }

    // ---- Retire-instead-of-reuse decision for the warm RPC reply (A2:WARM-03/04) ----

    @Test
    void retireReasonIsNullForPassAndPlainFailureButSetForAbortSurvivorsAndFinalizationErrors() {
        SessionResult pass = new SessionResult();
        assertNull(RewindRunner.warmRetireReason(pass, null, null), "clean pass is reusable");

        SessionResult assertion = new SessionResult();
        assertion.status = "fail";
        assertion.exitCode = 1;
        assertNull(RewindRunner.warmRetireReason(assertion, null, null), "a plain assertion failure is reusable");

        SessionResult aborted = new SessionResult();
        aborted.status = "timeout";
        aborted.retireReason = "scheduler_abort:timeout";
        assertEquals("scheduler_abort:timeout", RewindRunner.warmRetireReason(aborted, null, null));

        SessionResult leaky = new SessionResult();
        leaky.retireReason = "surviving_threads";
        leaky.survivingThreads = Arrays.asList("stubborn-leak", "pool-1-thread-1 (adopted, in task)");
        assertEquals("surviving_threads: stubborn-leak, pool-1-thread-1 (adopted, in task)",
                RewindRunner.warmRetireReason(leaky, null, null));

        assertTrue(RewindRunner.warmRetireReason(null, "java.lang.IllegalStateException: x", null)
                .startsWith("end_session_error: "));
        assertEquals("jvm_global_state_changed: security_manager",
                RewindRunner.warmRetireReason(pass, null, "jvm_global_state_changed: security_manager"));
    }

    @Test
    void warmGlobalsPutBackWhatATestReplacedAndClearTheRunnerInterrupt() throws Exception {
        Thread.UncaughtExceptionHandler origUeh = Thread.getDefaultUncaughtExceptionHandler();
        InputStream origIn = System.in;
        ProxySelector origProxy = ProxySelector.getDefault();
        Properties origProps = System.getProperties();
        Locale origFormat = Locale.getDefault(Locale.Category.FORMAT);
        try {
            RewindRunner.WarmGlobals saved = RewindRunner.WarmGlobals.capture();
            Thread.setDefaultUncaughtExceptionHandler((t, e) -> { });
            System.setIn(new ByteArrayInputStream(new byte[0]));
            ProxySelector.setDefault(null);
            Properties replaced = new Properties();
            replaced.putAll(origProps);
            System.setProperties(replaced);
            Locale.setDefault(Locale.Category.FORMAT, Locale.JAPAN);
            Thread.currentThread().interrupt();

            saved.restorePropertiesObject();
            assertNull(saved.restore(), "everything here can be restored, so the worker stays fit");

            assertSame(origUeh, Thread.getDefaultUncaughtExceptionHandler());
            assertSame(origIn, System.in);
            assertSame(origProxy, ProxySelector.getDefault());
            assertSame(origProps, System.getProperties());
            assertEquals(origFormat, Locale.getDefault(Locale.Category.FORMAT));
            assertFalse(Thread.currentThread().isInterrupted());
        } finally {
            Thread.setDefaultUncaughtExceptionHandler(origUeh);
            System.setIn(origIn);
            ProxySelector.setDefault(origProxy);
            System.setProperties(origProps);
            Locale.setDefault(Locale.Category.FORMAT, origFormat);
            Thread.interrupted();
        }
    }

    @Test
    void warmTeardownDeadlineIsPropertyControlledAndZeroDisablesIt() {
        String prev = System.getProperty(RewindRunner.WARM_TEARDOWN_TIMEOUT_PROPERTY);
        try {
            System.clearProperty(RewindRunner.WARM_TEARDOWN_TIMEOUT_PROPERTY);
            if (System.getenv("REWIND_WARM_TEARDOWN_TIMEOUT_MS") == null) {
                assertEquals(RewindRunner.DEFAULT_WARM_TEARDOWN_TIMEOUT_MS, RewindRunner.resolveWarmTeardownTimeoutMs());
                System.setProperty(RewindRunner.WARM_TEARDOWN_TIMEOUT_PROPERTY, "50");
                assertFalse(RewindRunner.warmTeardownExpired(1_000L, 1_000L + 49_000_000L));
                assertTrue(RewindRunner.warmTeardownExpired(1_000L, 1_000L + 51_000_000L));
                System.setProperty(RewindRunner.WARM_TEARDOWN_TIMEOUT_PROPERTY, "0");
                assertFalse(RewindRunner.warmTeardownExpired(1_000L, Long.MAX_VALUE / 2));
            }
        } finally {
            if (prev == null) {
                System.clearProperty(RewindRunner.WARM_TEARDOWN_TIMEOUT_PROPERTY);
            } else {
                System.setProperty(RewindRunner.WARM_TEARDOWN_TIMEOUT_PROPERTY, prev);
            }
        }
    }
}
