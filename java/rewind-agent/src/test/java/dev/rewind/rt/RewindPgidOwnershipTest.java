package dev.rewind.rt;

import org.junit.jupiter.api.Test;

import java.util.Arrays;
import java.util.HashMap;
import java.util.HashSet;
import java.util.List;
import java.util.Map;
import java.util.Set;

import static org.junit.jupiter.api.Assertions.*;

/** A2:WARM-11: which processes found by the process-group scan may be destroyed at session end. */
class RewindPgidOwnershipTest {

    private static RewindPgidOwnership.Row row(long pid, long ppid, long pgid) {
        return new RewindPgidOwnership.Row(pid, ppid, pgid, "p" + pid);
    }

    @Test
    void sharedGroupKillsOnlyDescendantsOfThisJvm() {
        // Shared group 50 (e.g. Gradle / an embedding build), this JVM is pid 100.
        List<RewindPgidOwnership.Row> shared = Arrays.asList(
                row(1, 0, 1),
                row(50, 1, 50),      // group leader, pre-snapshot
                row(100, 50, 50),    // self
                row(101, 100, 50),   // child of self, new => descendant => destroy
                row(102, 101, 50),   // grandchild of self, new => destroy
                row(200, 50, 50),    // sibling worker started by the leader after the snapshot => report only
                row(201, 200, 50),   // sibling's child => report only
                row(300, 1, 50),     // re-parented orphan in a shared group => report only
                row(400, 100, 400),  // own child that left the group => not a candidate
                row(150, 100, 50),   // existed before the snapshot => never
                row(160, 100, 50));  // tracked through the spawn hooks => handled elsewhere
        Set<Long> pre = new HashSet<>(Arrays.asList(50L, 100L, 150L));
        Set<Long> tracked = new HashSet<>(Arrays.asList(160L));
        RewindPgidOwnership.Decision d = RewindPgidOwnership.classify(100L, 50L, shared, pre, tracked);
        assertFalse(d.dedicatedGroup);
        assertEquals(new HashSet<>(Arrays.asList(101L, 102L)), d.destroy.keySet());
        assertEquals(new HashSet<>(Arrays.asList(200L, 201L, 300L)), d.reportOnly.keySet());

        // Unknown group: nothing is a candidate.
        RewindPgidOwnership.Decision unknown = RewindPgidOwnership.classify(100L, -1L, shared, pre, tracked);
        assertTrue(unknown.destroy.isEmpty() && unknown.reportOnly.isEmpty());
    }

    @Test
    void dedicatedGroupKillsEveryNewMemberIncludingReparentedOrphans() {
        // This JVM (pid 100) leads group 100, as the CLI's fresh and warm workers do.
        List<RewindPgidOwnership.Row> dedicated = Arrays.asList(
                row(1, 0, 1),
                row(100, 7, 100),    // self => never
                row(101, 100, 100),  // child => destroy
                row(300, 1, 100),    // re-parented orphan: only our descendants can be in our group => destroy
                row(150, 1, 100),    // pre-snapshot => never
                row(500, 1, 500));   // other group => never
        RewindPgidOwnership.Decision d = RewindPgidOwnership.classify(
                100L, 100L, dedicated, new HashSet<>(Arrays.asList(100L, 150L)), new HashSet<Long>());
        assertTrue(d.dedicatedGroup);
        assertEquals(new HashSet<>(Arrays.asList(101L, 300L)), d.destroy.keySet());
        assertTrue(d.reportOnly.isEmpty());
    }

    @Test
    void ppidCycleTerminates() {
        Map<Long, Long> cyc = new HashMap<>();
        cyc.put(5L, 6L);
        cyc.put(6L, 5L);
        assertFalse(RewindPgidOwnership.isDescendant(5L, 100L, cyc));
    }
}
