package dev.rewind.rt;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.Timeout;
import org.junit.jupiter.api.io.TempDir;

import java.nio.file.Path;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.HashSet;
import java.util.IdentityHashMap;
import java.util.Iterator;
import java.util.List;
import java.util.Map;
import java.util.concurrent.TimeUnit;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;

/**
 * F-SYNC-76: IdentityHashMap, HashMap, and HashSet iteration over default-hashCode Object keys
 * is deterministic across independent sessions with the same seed and across replays, even with
 * collectionShuffle disabled.
 */
@Timeout(value = 60, unit = TimeUnit.SECONDS)
public class IdentityHashDeterminismRtTest {

    private static final String FILE = "IdentityHashDeterminismRtTest.java";
    private static final int OBJECT_COUNT = 8;

    private record SessionOutput(
            RewindScheduler.SessionResult result,
            List<Integer> ihValues,
            List<Integer> ihKeyValues,
            List<Integer> ihEntryValues,
            List<Integer> ihForEachValues,
            List<Integer> hmValues,
            List<Integer> hsValues,
            List<Integer> rawIhValues,
            List<Integer> rawIhEntryValues) {
    }

    private static SessionOutput runOnce(RewindScheduler.SessionConfig cfg) throws Exception {
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        List<Integer> ihValues = new ArrayList<>();
        List<Integer> ihKeyValues = new ArrayList<>();
        List<Integer> ihEntryValues = new ArrayList<>();
        List<Integer> ihForEachValues = new ArrayList<>();
        List<Integer> hmValues = new ArrayList<>();
        List<Integer> hsValues = new ArrayList<>();
        List<Integer> rawIhValues = new ArrayList<>();
        List<Integer> rawIhEntryValues = new ArrayList<>();
        Throwable err = null;
        try {
            Object[] objs = new Object[OBJECT_COUNT];
            for (int i = 0; i < OBJECT_COUNT; i++) {
                objs[i] = new Object();
            }

            IdentityHashMap<Object, Integer> ih = new IdentityHashMap<>();
            HashMap<Object, Integer> hm = new HashMap<>();
            HashSet<Object> hs = new HashSet<>();
            for (int i = 0; i < OBJECT_COUNT; i++) {
                RewindHooks.mapPut(ih, objs[i], i, FILE, 30);
                RewindHooks.mapPut(hm, objs[i], i, FILE, 31);
                hs.add(objs[i]);
            }

            IdentityHashMap<Object, Integer> rawIh = new IdentityHashMap<>();
            for (int i = 0; i < OBJECT_COUNT; i++) {
                rawIh.put(new Object(), i);
            }

            for (Integer v : RewindHooks.mapValues(ih)) {
                ihValues.add(v);
            }
            for (Object k : RewindHooks.mapKeySet(ih)) {
                ihKeyValues.add(ih.get(k));
            }
            for (Map.Entry<Object, Integer> e : RewindHooks.mapEntrySet(ih)) {
                ihEntryValues.add(e.getValue());
            }
            RewindHooks.mapForEach(ih, (k, v) -> ihForEachValues.add(v));

            for (Integer v : RewindHooks.mapValues(hm)) {
                hmValues.add(v);
            }

            Iterator<Object> hsIt = RewindHooks.iterableIterator(hs);
            while (hsIt.hasNext()) {
                hsValues.add(ih.get(hsIt.next()));
            }

            for (Integer v : RewindHooks.mapValues(rawIh)) {
                rawIhValues.add(v);
            }
            for (Map.Entry<Object, Integer> e : RewindHooks.mapEntrySet(rawIh)) {
                rawIhEntryValues.add(e.getValue());
            }
        } catch (Throwable t) {
            err = t;
        }
        RewindScheduler.SessionResult res = sched.endSession(err);
        return new SessionOutput(
                res,
                ihValues,
                ihKeyValues,
                ihEntryValues,
                ihForEachValues,
                hmValues,
                hsValues,
                rawIhValues,
                rawIhEntryValues);
    }

    private static void assertAllSizes(SessionOutput out, String label) {
        assertEquals("pass", out.result().status, label + " status");
        assertFalse(out.result().eventHash.isEmpty(), label + " eventHash");
        assertEquals(OBJECT_COUNT, out.ihValues().size(), label + " ihValues size");
        assertEquals(OBJECT_COUNT, out.ihKeyValues().size(), label + " ihKeyValues size");
        assertEquals(OBJECT_COUNT, out.ihEntryValues().size(), label + " ihEntryValues size");
        assertEquals(OBJECT_COUNT, out.ihForEachValues().size(), label + " ihForEachValues size");
        assertEquals(OBJECT_COUNT, out.hmValues().size(), label + " hmValues size");
        assertEquals(OBJECT_COUNT, out.hsValues().size(), label + " hsValues size");
        assertEquals(OBJECT_COUNT, out.rawIhValues().size(), label + " rawIhValues size");
        assertEquals(OBJECT_COUNT, out.rawIhEntryValues().size(), label + " rawIhEntryValues size");
    }

    private static void assertMatches(SessionOutput expected, SessionOutput actual, String label) {
        assertAllSizes(actual, label);
        assertEquals(expected.ihValues(), actual.ihValues(), label + " ihValues");
        assertEquals(expected.ihKeyValues(), actual.ihKeyValues(), label + " ihKeyValues");
        assertEquals(expected.ihEntryValues(), actual.ihEntryValues(), label + " ihEntryValues");
        assertEquals(expected.ihForEachValues(), actual.ihForEachValues(), label + " ihForEachValues");
        assertEquals(expected.hmValues(), actual.hmValues(), label + " hmValues");
        assertEquals(expected.hsValues(), actual.hsValues(), label + " hsValues");
        assertEquals(expected.rawIhValues(), actual.rawIhValues(), label + " rawIhValues");
        assertEquals(expected.rawIhEntryValues(), actual.rawIhEntryValues(), label + " rawIhEntryValues");
        assertEquals(expected.result().eventHash, actual.result().eventHash, label + " eventHash");
    }

    @Test
    void identityHashMapAndHashSetObjectIterationIsDeterministicAcrossSessionsAndReplays(@TempDir Path dir)
            throws Exception {
        List<SessionOutput> runs = new ArrayList<>();
        for (int r = 0; r < 5; r++) {
            RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
            cfg.runDir = dir.resolve("run-" + r);
            cfg.seed = 42L;
            cfg.collectionShuffle = false;
            runs.add(runOnce(cfg));
        }

        SessionOutput baseline = runs.get(0);
        assertAllSizes(baseline, "run-0");
        for (int r = 1; r < runs.size(); r++) {
            assertMatches(baseline, runs.get(r), "run-" + r);
        }

        RewindScheduler.SessionConfig replayCfg = new RewindScheduler.SessionConfig();
        replayCfg.runDir = dir.resolve("replay-0");
        replayCfg.seed = 42L;
        replayCfg.collectionShuffle = false;
        replayCfg.mode = RewindScheduler.Mode.REPLAY;
        replayCfg.parentSchedulePath = dir.resolve("run-0").resolve("schedule.bin");
        replayCfg.parentEventsPath = dir.resolve("run-0").resolve("events.jsonl");

        SessionOutput replay = runOnce(replayCfg);
        assertMatches(baseline, replay, "replay-0");
    }
}
