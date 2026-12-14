package dev.rewind.rt;

import org.junit.jupiter.api.Test;

import java.util.List;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

/**
 * Wire-format contract between the Rust CLI (`rewind inspect slice` / `--target-bci-set`) and the
 * agent's {@link RewindSurgicalStrategy#parse(String)}.
 */
class SurgicalTargetSpecParseTest {

    /**
     * Every role string the Rust side can emit: keep in sync with
     * {@code BreakpointRole::as_upper_str} in crates/rewind-core/src/classfile/slicer.rs.
     */
    private static final String[] RUST_ROLES = {
            "WINDOW_OPEN_AFTER",
            "WINDOW_CLOSE_BEFORE",
            "CONFLICT_WRITE",
    };

    /** Verbatim `inspect slice --output-bci-set` output (PREEMPT seedflake corpus, 769bed2). */
    private static final String SLICE_CRASH_OUTPUT = "{\n"
            + "  \"breakpoints\": [\n"
            + "    {\n"
            + "      \"className\": \"seed.bad.JsonLike\",\n"
            + "      \"methodName\": \"reflect\",\n"
            + "      \"descriptor\": \"(Ljava/lang/Object;)Ljava/lang/String;\",\n"
            + "      \"bci\": 78,\n"
            + "      \"role\": \"WINDOW_CLOSE_BEFORE\",\n"
            + "      \"line\": 11,\n"
            + "      \"fieldRef\": null\n"
            + "    }\n"
            + "  ],\n"
            + "  \"causalSharedReads\": [],\n"
            + "  \"causalMutators\": []\n"
            + "}";

    /**
     * Canonical wire form the Rust CLI forwards to the JVM: must equal
     * {@code TargetBciSet::to_canonical_wire} for the breakpoint above (asserted in slicer.rs tests).
     */
    private static final String CANONICAL_WIRE = "[{\"className\":\"seed/bad/JsonLike\",\"methodName\":\"reflect\","
            + "\"descriptor\":\"(Ljava/lang/Object;)Ljava/lang/String;\",\"bci\":78,\"role\":\"WINDOW_CLOSE_BEFORE\"}]";

    private static final String DESC = "(Ljava/lang/Object;)Ljava/lang/String;";

    @Test
    void everyRustRoleIsAccepted() {
        for (String role : RUST_ROLES) {
            assertEquals(role, RewindSurgicalStrategy.Role.parse(role).name());
            RewindSurgicalStrategy.TargetSpec spec = RewindSurgicalStrategy.parse(
                    "[{\"className\":\"a/B\",\"methodName\":\"m\",\"descriptor\":\"()V\",\"bci\":1,\"role\":\"" + role + "\"}]");
            assertEquals(1, spec.size());
            assertEquals(role, spec.entries().get(0).role.name());
        }
    }

    @Test
    void sliceCrashObjectCanonicalArrayAndBothCompactSpellingsAgree() {
        RewindSurgicalStrategy.TargetSpec fromFile = RewindSurgicalStrategy.parse(SLICE_CRASH_OUTPUT);
        assertEquals(1, fromFile.size());
        RewindSurgicalStrategy.TargetBci bp = fromFile.entries().get(0);
        assertEquals("seed/bad/JsonLike", bp.className);
        assertEquals("reflect", bp.methodName);
        assertEquals(DESC, bp.methodDesc);
        assertEquals(78, bp.bci);
        assertEquals(RewindSurgicalStrategy.Role.WINDOW_CLOSE_BEFORE, bp.role);
        List<RewindSurgicalStrategy.TargetBci> roles = fromFile.getRolesForBci("seed/bad/JsonLike", "reflect", DESC, 78);
        assertEquals(1, roles.size());

        String fp = fromFile.fingerprint();
        assertEquals(fp, RewindSurgicalStrategy.parse(CANONICAL_WIRE).fingerprint());
        assertEquals(fp, RewindSurgicalStrategy.parse(
                "seed.bad.JsonLike#reflect#" + DESC + "@78:WINDOW_CLOSE_BEFORE").fingerprint());
        assertEquals(fp, RewindSurgicalStrategy.parse(
                "seed.bad.JsonLike#reflect:" + DESC + "@78:WINDOW_CLOSE_BEFORE").fingerprint());
        // The conflict-site key the transformer emits is the canonical compact token.
        assertEquals("seed/bad/JsonLike#reflect#" + DESC + "@78:WINDOW_CLOSE_BEFORE", bp.key);
    }

    @Test
    void errorsNameTheOffendingToken() {
        IllegalArgumentException badRole = assertThrows(IllegalArgumentException.class,
                () -> RewindSurgicalStrategy.parse("a.B#m#()V@3:WINDOW_SIDEWAYS"));
        assertTrue(badRole.getMessage().contains("a.B#m#()V@3:WINDOW_SIDEWAYS"), badRole.getMessage());

        IllegalArgumentException badBci = assertThrows(IllegalArgumentException.class,
                () -> RewindSurgicalStrategy.parse("a.B#m#()V@x:CONFLICT_WRITE"));
        assertTrue(badBci.getMessage().contains("a.B#m#()V@x:CONFLICT_WRITE"), badBci.getMessage());

        IllegalArgumentException path = assertThrows(IllegalArgumentException.class,
                () -> RewindSurgicalStrategy.parse("out/target-bci.json"));
        assertTrue(path.getMessage().contains("out/target-bci.json"), path.getMessage());

        IllegalArgumentException noBreakpoints = assertThrows(IllegalArgumentException.class,
                () -> RewindSurgicalStrategy.parse("{\"causalMutators\":[]}"));
        assertTrue(noBreakpoints.getMessage().contains("breakpoints"), noBreakpoints.getMessage());

        IllegalArgumentException badEntry = assertThrows(IllegalArgumentException.class,
                () -> RewindSurgicalStrategy.parse("{\"breakpoints\":[{\"className\":\"a/B\",\"methodName\":\"m\",\"bci\":1,\"role\":\"NOPE\"}]}"));
        assertTrue(badEntry.getMessage().contains("#0") && badEntry.getMessage().contains("NOPE"), badEntry.getMessage());
    }
}
