package dev.rewind.rt;

import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;

import java.util.List;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertTrue;

/** A1:CL-01: the process-wide instrumentation coverage ledger itself. */
public class RewindInstrumentationCoverageTest {
    @BeforeEach
    @AfterEach
    void reset() {
        RewindInstrumentationCoverage.resetForTest();
    }

    @Test
    void recordsKindReasonCodeSourceAndExactTotalWithCappedDetail() {
        for (int i = 0; i < RewindInstrumentationCoverage.MAX_ENTRIES + 8; i++) {
            RewindInstrumentationCoverage.record("com/acme/C" + i,
                    RewindInstrumentationCoverage.KIND_UNINSTRUMENTED, "transform_error: e",
                    "file:/tmp/acme/build/classes/java/main/");
        }
        RewindInstrumentationCoverage.record("com/acme/C0",
                RewindInstrumentationCoverage.KIND_UNINSTRUMENTED, "again", null);
        List<RewindInstrumentationCoverage.Gap> gaps = RewindInstrumentationCoverage.snapshot();
        assertEquals(RewindInstrumentationCoverage.MAX_ENTRIES, gaps.size());
        assertEquals(RewindInstrumentationCoverage.MAX_ENTRIES + 9L, RewindInstrumentationCoverage.totalCount());
        RewindInstrumentationCoverage.Gap first = gaps.get(0);
        assertEquals("com/acme/C0", first.className);
        assertEquals("transform_error: e", first.reason, "first (class, kind) entry wins");
        assertEquals("dir", first.codeSource);
        assertTrue(first.isUninstrumented());
    }

    @Test
    void codeSourceKinds() {
        assertEquals("dir", RewindInstrumentationCoverage.classifyCodeSource("file:/p/target/classes/"));
        assertEquals("jar", RewindInstrumentationCoverage.classifyCodeSource("file:/p/lib/x-1.0.jar"));
        assertEquals("jar", RewindInstrumentationCoverage.classifyCodeSource("jar:file:/p/x.jar!/"));
        assertEquals("none", RewindInstrumentationCoverage.classifyCodeSource(null));
    }

    @Test
    void applicationClassesAreBuildOutputOrTargetPackageRoot() {
        RewindInstrumentationCoverage.record("com/acme/orders/impl/Ledger",
                RewindInstrumentationCoverage.KIND_UNINSTRUMENTED, "x", "file:/tmp/bazel-out/bin/orders/libimpl.jar");
        RewindInstrumentationCoverage.record("io/thirdparty/pool/Pool",
                RewindInstrumentationCoverage.KIND_UNINSTRUMENTED, "x", "file:/tmp/m2/pool-1.0.jar");
        RewindInstrumentationCoverage.record("io/thirdparty/gen/Proxy",
                RewindInstrumentationCoverage.KIND_DEGRADED, "method_too_large", "file:/tmp/app/classes/");
        List<RewindInstrumentationCoverage.Gap> gaps = RewindInstrumentationCoverage.snapshot();
        String target = "com.acme.orders.LedgerTest#concurrentPost";
        assertTrue(RewindInstrumentationCoverage.isApplicationClass(gaps.get(0), target), "same package root jar");
        assertFalse(RewindInstrumentationCoverage.isApplicationClass(gaps.get(0), "org.other.LedgerTest#m"));
        assertFalse(RewindInstrumentationCoverage.isApplicationClass(gaps.get(1), target), "third-party jar");
        assertTrue(RewindInstrumentationCoverage.isApplicationClass(gaps.get(2), target), "build output dir");
        assertFalse(gaps.get(2).isUninstrumented());
        assertEquals("com/acme/orders/", RewindInstrumentationCoverage.packageRoot("com/acme/orders/impl/Ledger"));
        assertEquals("acme/", RewindInstrumentationCoverage.packageRoot("acme/Ledger"));
    }

    @Test
    void phaseComesFromInstalledSourceOrDefaultsToPreSession() throws Exception {
        java.util.concurrent.Callable<String> saved = RewindInstrumentationCoverage.getPhaseSource();
        try {
            RewindInstrumentationCoverage.setPhaseSource(null);
            RewindInstrumentationCoverage.record("a/B", RewindInstrumentationCoverage.KIND_UNINSTRUMENTED, "x", null);
            RewindInstrumentationCoverage.setPhaseSource(() -> "target");
            RewindInstrumentationCoverage.record("a/C", RewindInstrumentationCoverage.KIND_UNINSTRUMENTED, "x", null);
            List<RewindInstrumentationCoverage.Gap> gaps = RewindInstrumentationCoverage.snapshot();
            assertEquals("pre_session", gaps.get(0).phase);
            assertEquals("target", gaps.get(1).phase);
        } finally {
            RewindInstrumentationCoverage.setPhaseSource(saved);
        }
    }
}
