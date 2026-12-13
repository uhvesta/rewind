package dev.rewind.rt;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import java.lang.reflect.Constructor;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collection;
import java.util.Collections;
import java.util.HashMap;
import java.util.HashSet;
import java.util.IdentityHashMap;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.TreeMap;
import java.util.function.Supplier;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertSame;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

/**
 * F-PREEMPT-13: runtime side of the collection-shuffle sinks ({@link RewindShuffleSinks}), exercised directly
 * (the transformer wiring is covered by dev.rewind.agent.CollectionShuffleSinkAgentTest).
 */
public class RewindShuffleSinksTest {

    public static final class FourCtors {
        public FourCtors() {}
        public FourCtors(int a) {}
        public FourCtors(String s) {}
        public FourCtors(long a, long b) {}
    }

    public static final class MyMap extends HashMap<String, Integer> {
        @Override
        public String toString() {
            return "MyMap" + size();
        }
    }

    private static HashMap<String, Integer> hm() {
        HashMap<String, Integer> m = new HashMap<>();
        m.put("zebra", 1);
        m.put("apple", 2);
        m.put("mango", 3);
        m.put("kiwi", 4);
        m.put("pear", 5);
        return m;
    }

    private static HashSet<String> hs() {
        return new HashSet<>(Arrays.asList("zebra", "apple", "mango", "kiwi", "pear"));
    }

    /** Every sink output, computed by calling the hooks exactly as the rewritten bytecode would. */
    private static Map<String, String> sample() {
        Map<String, String> r = new LinkedHashMap<>();
        r.put("map.toString", RewindShuffleSinks.objectToString(hm()));
        r.put("valueOf", String.valueOf(RewindShuffleSinks.valueOfArg(hm())));
        r.put("sb.append", new StringBuilder().append(RewindShuffleSinks.valueOfArg(hs())).toString());
        r.put("copy", new ArrayList<Object>(RewindShuffleSinks.copySource(hs())).toString());
        r.put("copyMap", new ArrayList<Object>(new LinkedHashMap<Object, Object>(
                RewindShuffleSinks.copyMapSource(hm())).keySet()).toString());
        @SuppressWarnings("unchecked")
        Iterable<? extends CharSequence> joined = (Iterable<? extends CharSequence>) RewindShuffleSinks.joinSource(hs());
        r.put("join", String.join(",", joined));
        List<Object> nested = new ArrayList<>();
        nested.add(hm());
        nested.add(new HashMap<String, Integer>());
        r.put("nested", RewindShuffleSinks.objectToString(nested));
        List<Object> selfList = new ArrayList<>();
        selfList.add(selfList);
        selfList.add(hs());
        r.put("selfList", RewindShuffleSinks.objectToString(selfList));
        HashMap<String, Integer> withNull = hm();
        withNull.put(null, null);
        r.put("nullKey", RewindShuffleSinks.objectToString(withNull));
        StringBuilder ctors = new StringBuilder();
        for (Constructor<?> c : RewindShuffleSinks.afterClassGetConstructors(FourCtors.class.getConstructors())) {
            ctors.append(Arrays.toString(c.getParameterTypes()));
        }
        r.put("getConstructors", ctors.toString());
        return r;
    }

    private static Map<String, String> inSession(Path dir, long seed, boolean shuffle, String tag,
            Supplier<Map<String, String>> body) throws Exception {
        RewindScheduler.SessionConfig cfg = new RewindScheduler.SessionConfig();
        cfg.runDir = dir.resolve(tag + "-s" + seed);
        cfg.seed = seed;
        cfg.collectionShuffle = shuffle;
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Map<String, String> out = null;
        Throwable err = null;
        try {
            out = body.get();
        } catch (Throwable t) {
            err = t;
        }
        RewindScheduler.SessionResult res = sched.endSession(err);
        assertEquals("pass", res.status, tag + " seed=" + seed + ": " + err);
        return out;
    }

    private static String sortedChars(String s) {
        char[] c = s.toCharArray();
        Arrays.sort(c);
        return new String(c);
    }

    @Test
    void inertWithoutActiveShuffle(@TempDir Path dir) throws Exception {
        HashSet<String> set = hs();
        HashMap<String, Integer> map = hm();
        assertSame(set, RewindShuffleSinks.copySource(set));
        assertSame(set, RewindShuffleSinks.joinSource(set));
        assertSame(map, RewindShuffleSinks.copyMapSource(map));
        assertSame(map, RewindShuffleSinks.valueOfArg(map));
        assertEquals(map.toString(), RewindShuffleSinks.objectToString(map));
        assertEquals(null, RewindShuffleSinks.valueOfArg(null));
        assertThrows(NullPointerException.class, () -> RewindShuffleSinks.objectToString(null));
        Constructor<?>[] ctors = FourCtors.class.getConstructors();
        assertSame(ctors, RewindShuffleSinks.afterClassGetConstructors(ctors));

        // A session with collection shuffle off is byte-identical to plain JDK behaviour.
        Map<String, String> plain = new LinkedHashMap<>();
        plain.put("map.toString", hm().toString());
        Map<String, String> off = inSession(dir, 1, false, "off", () -> {
            Map<String, String> r = new LinkedHashMap<>();
            r.put("map.toString", RewindShuffleSinks.objectToString(hm()));
            assertSame(set, RewindShuffleSinks.copySource(set));
            assertSame(map, RewindShuffleSinks.copyMapSource(map));
            return r;
        });
        assertEquals(plain, off);
    }

    @Test
    void sinksShuffleReplayablyAndLeaveOrderedAndUserTypesAlone(@TempDir Path dir) throws Exception {
        Map<String, String> plain = sample();
        Map<String, Set<String>> distinct = new HashMap<>();
        for (long seed = 1; seed <= 12; seed++) {
            Map<String, String> got = inSession(dir, seed, true, "on", RewindShuffleSinksTest::sample);
            assertEquals(got, inSession(dir, seed, true, "again", RewindShuffleSinksTest::sample),
                    "same seed must replay identically, seed=" + seed);
            for (Map.Entry<String, String> e : got.entrySet()) {
                assertEquals(sortedChars(plain.get(e.getKey())), sortedChars(e.getValue()),
                        e.getKey() + " not a permutation: " + plain.get(e.getKey()) + " vs " + e.getValue());
                distinct.computeIfAbsent(e.getKey(), k -> new HashSet<>()).add(e.getValue());
            }
            assertTrue(got.get("selfList").startsWith("[(this Collection), ["), got.get("selfList"));
            assertTrue(got.get("nested").endsWith(", {}]"), got.get("nested"));
            assertTrue(got.get("nullKey").contains("null=null"), got.get("nullKey"));

            Map<String, String> fixed = inSession(dir, seed, true, "fixed", () -> {
                Map<String, String> r = new LinkedHashMap<>();
                LinkedHashMap<String, Integer> lhm = new LinkedHashMap<>();
                lhm.put("zebra", 1);
                lhm.put("apple", 2);
                lhm.put("mango", 3);
                r.put("lhm", RewindShuffleSinks.objectToString(lhm));
                r.put("tree", RewindShuffleSinks.objectToString(new TreeMap<>(hm())));
                List<String> al = new ArrayList<>(Arrays.asList("zebra", "apple", "mango"));
                r.put("list", RewindShuffleSinks.objectToString(al));
                assertSame(al, RewindShuffleSinks.valueOfArg(al));
                MyMap mine = new MyMap();
                mine.putAll(hm());
                r.put("subclass", RewindShuffleSinks.objectToString(mine) + "|" + RewindShuffleSinks.valueOfArg(mine));
                HashMap<String, Integer> backing = hm();
                Map<String, Integer> unmod = Collections.unmodifiableMap(backing);
                r.put("unmodifiable", RewindShuffleSinks.objectToString(unmod).equals(backing.toString()) + "");
                IdentityHashMap<String, Integer> idm = new IdentityHashMap<>();
                idm.put(new String("k"), 1);
                idm.put(new String("k"), 2);
                assertSame(idm, RewindShuffleSinks.copyMapSource(idm));
                Map<Object, Object> idTarget = new IdentityHashMap<>();
                idTarget.putAll(RewindShuffleSinks.copyMapSource(idm));
                r.put("identity", String.valueOf(idTarget.size()));
                Collection<?> sorted = new java.util.TreeSet<>(hs());
                assertSame(sorted, RewindShuffleSinks.copySource(sorted));
                return r;
            });
            assertEquals("{zebra=1, apple=2, mango=3}", fixed.get("lhm"));
            assertEquals("{apple=2, kiwi=4, mango=3, pear=5, zebra=1}", fixed.get("tree"));
            assertEquals("[zebra, apple, mango]", fixed.get("list"));
            assertEquals("MyMap5|MyMap5", fixed.get("subclass"));
            assertEquals("true", fixed.get("unmodifiable"));
            assertEquals("2", fixed.get("identity"));
        }
        List<String> missed = new ArrayList<>();
        for (Map.Entry<String, Set<String>> e : distinct.entrySet()) {
            if (e.getValue().size() < 2) {
                missed.add(e.getKey() + "=" + e.getValue());
            }
        }
        assertTrue(missed.isEmpty(), "not shuffled: " + missed);
    }
}
