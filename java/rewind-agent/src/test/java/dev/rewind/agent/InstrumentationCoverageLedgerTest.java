package dev.rewind.agent;

import dev.rewind.rt.RewindInstrumentationCoverage;
import dev.rewind.rt.RewindScheduler;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import java.net.URL;
import java.nio.file.Path;
import java.security.CodeSource;
import java.security.ProtectionDomain;
import java.security.cert.Certificate;
import java.util.Collections;
import java.util.List;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertTrue;

/**
 * A1:CL-01 / CL-03: a class the agent fails to instrument must never vanish silently. The coverage
 * ledger records it whatever the session phase, and a pass whose application classes were left
 * uninstrumented is reported as {@code instrumentation_abort}, not a clean pass.
 */
public class InstrumentationCoverageLedgerTest {
    /** Class-file header with major version 99: ASM rejects it, so the transform pipeline throws. */
    private static final byte[] UNSUPPORTED_CLASS = {
            (byte) 0xCA, (byte) 0xFE, (byte) 0xBA, (byte) 0xBE, 0, 0, 0, 99, 0, 0
    };

    @BeforeEach
    @AfterEach
    void resetLedger() {
        RewindInstrumentationCoverage.resetForTest();
    }

    private static ProtectionDomain domainAt(String url) throws Exception {
        return new ProtectionDomain(new CodeSource(new URL(url), (Certificate[]) null), null);
    }

    private static RewindClassTransformer newTransformer() {
        return new RewindClassTransformer(Collections.<String>emptySet(), "", "");
    }

    private static RewindScheduler.SessionConfig config(Path runDir) {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = runDir;
        cfg.mode = RewindScheduler.Mode.RUN;
        cfg.seed = 1L;
        cfg.recordManifest = false;
        return cfg;
    }

    @Test
    void applicationClassTransformFailureAfterTargetStartIsNotACleanPass(@TempDir Path tmp) throws Exception {
        RewindScheduler sched = RewindScheduler.startSession(config(tmp.resolve("run-app")));
        RewindScheduler.SessionResult res;
        try {
            assertTrue(sched.markTargetStart("com.acme.orders.OrderServiceTest#concurrentCheckout", "method"));
            byte[] out = newTransformer().transform(
                    ClassLoader.getSystemClassLoader(), "com/acme/orders/OrderService", null,
                    domainAt("file:/tmp/acme/build/classes/java/main/"), UNSUPPORTED_CLASS);
            assertNull(out, "a failed transform leaves the original bytes in place");
        } finally {
            res = sched.endSession(null);
        }
        assertEquals("error", res.status, "uninstrumented application class must not report a clean pass");
        assertNotNull(res.failure);
        assertEquals("instrumentation_abort", res.failure.kind);
        assertTrue(res.failure.message.contains("com.acme.orders.OrderService"), res.failure.message);
        assertFalse(res.validCompletion);
        assertEquals(1, res.instrumentationGaps.size());
        assertEquals("target", res.instrumentationGaps.get(0).phase);

        String json = RewindScheduler.formatWorkerResultJson(res);
        assertTrue(json.contains("\"instrumentationGaps\":{\"count\":1"), json);
        assertTrue(json.contains("\"class\":\"com/acme/orders/OrderService\""), json);
        assertTrue(json.contains("\"application\":true"), json);
        assertTrue(json.contains("\"kind\":\"instrumentation_abort\""), json);
    }

    @Test
    void preSessionFailureIsRecordedAndStillCountsInLaterSessions(@TempDir Path tmp) throws Exception {
        // No session is active: the class is defined uninstrumented before the runner starts one.
        newTransformer().transform(
                ClassLoader.getSystemClassLoader(), "com/acme/orders/Inventory", null,
                domainAt("file:/tmp/acme/build/classes/java/main/"), UNSUPPORTED_CLASS);
        List<RewindInstrumentationCoverage.Gap> gaps = RewindInstrumentationCoverage.snapshot();
        assertEquals(1, gaps.size());
        assertEquals("pre_session", gaps.get(0).phase);
        assertTrue(gaps.get(0).reason.startsWith("transform_error: "), gaps.get(0).reason);

        RewindScheduler sched = RewindScheduler.startSession(config(tmp.resolve("run-pre")));
        RewindScheduler.SessionResult res;
        try {
            sched.markTargetStart("com.acme.orders.InventoryTest#reserve", "method");
        } finally {
            res = sched.endSession(null);
        }
        assertEquals("error", res.status);
        assertEquals("instrumentation_abort", res.failure.kind);
    }

    @Test
    void libraryClassGapKeepsPassButIsSurfaced(@TempDir Path tmp) throws Exception {
        RewindScheduler sched = RewindScheduler.startSession(config(tmp.resolve("run-lib")));
        RewindScheduler.SessionResult res;
        try {
            sched.markTargetStart("com.acme.orders.OrderServiceTest#concurrentCheckout", "method");
            newTransformer().transform(
                    ClassLoader.getSystemClassLoader(), "io/thirdparty/pool/Pool", null,
                    domainAt("file:/tmp/m2/io/thirdparty/pool/1.0/pool-1.0.jar"), UNSUPPORTED_CLASS);
        } finally {
            res = sched.endSession(null);
        }
        assertEquals("pass", res.status, "third-party gap keeps the verdict");
        assertNull(res.failure);
        String json = RewindScheduler.formatWorkerResultJson(res);
        assertTrue(json.contains("\"class\":\"io/thirdparty/pool/Pool\""), json);
        assertTrue(json.contains("\"codeSource\":\"jar\""), json);
        assertTrue(json.contains("\"application\":false"), json);
    }

    @Test
    void sessionWithoutGapsHasNoCoverageField(@TempDir Path tmp) throws Exception {
        RewindScheduler sched = RewindScheduler.startSession(config(tmp.resolve("run-clean")));
        RewindScheduler.SessionResult res;
        try {
            sched.markTargetStart("com.acme.orders.OrderServiceTest#ok", "method");
        } finally {
            res = sched.endSession(null);
        }
        assertEquals("pass", res.status);
        assertFalse(RewindScheduler.formatWorkerResultJson(res).contains("instrumentationGaps"));
    }
}
