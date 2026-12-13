package dev.rewind.agent;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNotEquals;

import dev.rewind.rt.RewindHooks;
import java.util.HashMap;
import java.util.Map;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;

/**
 * F-RTSOUND-06 / A1:WW-01: the warm runner reused one shared undo loader whatever the run's transform
 * configuration, so a class transformed under one granularity kept that bytecode for a run that asked for
 * another. The loader is now keyed by {@link RewindRunner#sharedUndoLoaderKey()}; it must change exactly when the
 * transformation or the classpath would.
 */
class SharedUndoLoaderKeyTest {

    private static final String[] PROPS = {
            "rewind.granularity", "rewind.lineSteps", "rewind.staleReads", "rewind.executors",
            "rewind.targetBciSet", "rewind.classSummaryFile", "rewind.staticUndoLog", "java.class.path"
    };

    private final Map<String, String> saved = new HashMap<>();

    @BeforeEach
    void save() {
        for (String p : PROPS) {
            saved.put(p, System.getProperty(p));
        }
        System.clearProperty("rewind.granularity");
        System.clearProperty("rewind.lineSteps");
        System.clearProperty("rewind.staleReads");
        System.setProperty("rewind.staticUndoLog", "true");
        ClassSummaryIndex.resetCacheForTest();
        RewindHooks.resetInvalidatedFieldsForTest();
    }

    @AfterEach
    void restore() {
        for (String p : PROPS) {
            String prev = saved.get(p);
            if (prev == null) {
                System.clearProperty(p);
            } else {
                System.setProperty(p, prev);
            }
        }
        ClassSummaryIndex.resetCacheForTest();
        RewindHooks.resetInvalidatedFieldsForTest();
    }

    @Test
    void keyIsStableForTheSameConfiguration() {
        System.setProperty("rewind.granularity", "full");
        assertEquals(RewindRunner.sharedUndoLoaderKey(), RewindRunner.sharedUndoLoaderKey());
    }

    @Test
    void granularityChangeChangesTheKey() {
        System.setProperty("rewind.granularity", "sync");
        String sync = RewindRunner.sharedUndoLoaderKey();
        System.setProperty("rewind.granularity", "full");
        assertNotEquals(sync, RewindRunner.sharedUndoLoaderKey(), "sync -> full must not reuse sync-only bytecode");
    }

    @Test
    void staleReadsAndLineStepsChangeTheKey() {
        System.setProperty("rewind.granularity", "field");
        String base = RewindRunner.sharedUndoLoaderKey();
        System.setProperty("rewind.staleReads", "true");
        String stale = RewindRunner.sharedUndoLoaderKey();
        assertNotEquals(base, stale);
        System.setProperty("rewind.lineSteps", "true");
        assertNotEquals(stale, RewindRunner.sharedUndoLoaderKey());
    }

    @Test
    void classpathChangeChangesTheKey() {
        System.setProperty("java.class.path", "a.jar");
        String a = RewindRunner.sharedUndoLoaderKey();
        System.setProperty("java.class.path", "a.jar" + java.io.File.pathSeparator + "b.jar");
        assertNotEquals(a, RewindRunner.sharedUndoLoaderKey());
    }
}
