package dev.rewind.agent;

import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindScheduler.SessionConfig;
import dev.rewind.rt.RewindScheduler.SessionResult;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import javax.tools.JavaCompiler;
import javax.tools.StandardJavaFileManager;
import javax.tools.ToolProvider;
import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.OutputStreamWriter;
import java.lang.reflect.InvocationTargetException;
import java.net.URL;
import java.net.URLClassLoader;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.HashMap;
import java.util.HashSet;
import java.util.List;
import java.util.Map;
import java.util.Set;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertTrue;

/**
 * F-PREEMPT-13: {@code --collection-shuffle} must also permute unordered JDK containers iterated inside the
 * JDK on behalf of instrumented code (toString, copy constructors, addAll, putAll, String.join, ...), using
 * the recorded, replayable shuffle, and must leave everything byte-identical when shuffle is off.
 */
public class CollectionShuffleSinkAgentTest {

    private static final String TARGET_SRC = ""
            + "package sinks;\n"
            + "import java.util.*;\n"
            + "public class SinkTarget {\n"
            + "    public static final class MyMap extends HashMap<String, Integer> {\n"
            + "        @Override public String toString() { return \"MyMap\" + size(); }\n"
            + "    }\n"
            + "    public static final class PlainSubMap extends HashMap<String, Integer> {}\n"
            + "    public static final class MyList extends ArrayList<Object> {\n"
            + "        @Override public String toString() { return \"MyList\" + size(); }\n"
            + "    }\n"
            + "    static HashMap<String, Integer> hm() {\n"
            + "        HashMap<String, Integer> m = new HashMap<>();\n"
            + "        m.put(\"zebra\", 1); m.put(\"apple\", 2); m.put(\"mango\", 3); m.put(\"kiwi\", 4); m.put(\"pear\", 5);\n"
            + "        return m;\n"
            + "    }\n"
            + "    static HashSet<String> hs() {\n"
            + "        return new HashSet<>(Arrays.asList(\"zebra\", \"apple\", \"mango\", \"kiwi\", \"pear\"));\n"
            + "    }\n"
            + "    public static Map<String, String> run() {\n"
            + "        Map<String, String> r = new LinkedHashMap<>();\n"
            + "        Map<String, Integer> m = hm();\n"
            + "        r.put(\"map.toString\", m.toString());\n"
            + "        Object o = hm();\n"
            + "        r.put(\"object.toString\", o.toString());\n"
            + "        r.put(\"new ArrayList(set)\", new ArrayList<>(hs()).toString());\n"
            + "        r.put(\"fixed.firstOfCopyIsAMember\", String.valueOf(hs().contains(new ArrayList<>(hs()).get(0))));\n"
            + "        List<String> l = new ArrayList<>(); l.addAll(hs());\n"
            + "        r.put(\"list.addAll\", l.toString());\n"
            + "        List<String> l2 = new ArrayList<>(Arrays.asList(\"first\")); l2.addAll(1, hs());\n"
            + "        r.put(\"list.addAll(int)\", l2.toString());\n"
            + "        r.put(\"new LinkedHashMap(map)\", new ArrayList<>(new LinkedHashMap<>(hm()).keySet()).toString());\n"
            + "        LinkedHashMap<String, Integer> lp = new LinkedHashMap<>(); lp.putAll(hm());\n"
            + "        r.put(\"lhm.putAll\", new ArrayList<>(lp.keySet()).toString());\n"
            + "        // Every copy/bulk sink must hand over exactly the source's elements (no loss, no duplicates).\n"
            + "        List<String> c1 = new ArrayList<>(hs());\n"
            + "        LinkedHashMap<String, Integer> c2 = new LinkedHashMap<>(hm());\n"
            + "        r.put(\"fixed.contents\", c1.size() + \",\" + new HashSet<>(c1).equals(hs())\n"
            + "                + \",\" + l.size() + \",\" + new HashSet<>(l).equals(hs())\n"
            + "                + \",\" + l2.size() + \",\" + l2.get(0) + \",\" + new HashSet<>(l2.subList(1, l2.size())).equals(hs())\n"
            + "                + \",\" + c2.size() + \",\" + c2.equals(hm()) + \",\" + lp.size() + \",\" + lp.equals(hm())\n"
            + "                + \",\" + String.join(\",\", hs()).split(\",\").length\n"
            + "                + \",\" + new HashSet<>(Arrays.asList(String.join(\",\", hs()).split(\",\"))).equals(hs())\n"
            + "                + \",\" + List.copyOf(hs()).size() + \",\" + new HashSet<>(List.copyOf(hs())).equals(hs()));\n"
            + "        r.put(\"String.join\", String.join(\",\", hs()));\n"
            + "        r.put(\"List.copyOf\", List.copyOf(hs()).toString());\n"
            + "        r.put(\"String.valueOf\", String.valueOf(hm()));\n"
            + "        r.put(\"Objects.toString\", Objects.toString(hm()));\n"
            + "        r.put(\"sb.append\", new StringBuilder().append(hm()).toString());\n"
            + "        r.put(\"sbuf.append\", new StringBuffer().append(hs()).toString());\n"
            + "        List<Map<String, Integer>> nested = new ArrayList<>(); nested.add(hm()); nested.add(new HashMap<>());\n"
            + "        r.put(\"nested.toString\", nested.toString());\n"
            + "        List<Object> selfList = new ArrayList<>(); selfList.add(selfList); selfList.add(hs());\n"
            + "        r.put(\"selfList.toString\", selfList.toString());\n"
            + "        HashMap<String, Integer> withNull = hm(); withNull.put(null, null);\n"
            + "        r.put(\"nullKey.toString\", withNull.toString());\n"
            + "        // ---- must never change ----\n"
            + "        LinkedHashMap<String, Integer> lhm = new LinkedHashMap<>();\n"
            + "        lhm.put(\"zebra\", 1); lhm.put(\"apple\", 2); lhm.put(\"mango\", 3); lhm.put(\"kiwi\", 4); lhm.put(\"pear\", 5);\n"
            + "        r.put(\"fixed.LinkedHashMap\", lhm.toString());\n"
            + "        r.put(\"fixed.TreeMap\", new TreeMap<>(hm()).toString());\n"
            + "        r.put(\"fixed.ArrayList\", new ArrayList<>(Arrays.asList(\"zebra\", \"apple\", \"mango\")).toString());\n"
            + "        MyMap mine = new MyMap(); mine.putAll(hm());\n"
            + "        r.put(\"fixed.subclassOverride\", mine.toString() + \"|\" + String.valueOf(mine));\n"
            + "        PlainSubMap sub = new PlainSubMap();\n"
            + "        sub.put(\"zebra\", 1); sub.put(\"apple\", 2); sub.put(\"mango\", 3); sub.put(\"kiwi\", 4); sub.put(\"pear\", 5);\n"
            + "        r.put(\"fixed.subclassInherited\", sub.toString());\n"
            + "        // Unmodifiable wrappers delegate toString to a backing object we cannot see through: untouched.\n"
            + "        r.put(\"fixed.unmodifiableMap\", Collections.unmodifiableMap(hm()).toString());\n"
            + "        MyList ml = new MyList(); ml.add(hm());\n"
            + "        List<Object> uml = Collections.unmodifiableList(ml);\n"
            + "        r.put(\"fixed.unmodifiableUserList\", uml.toString() + \"|\" + String.valueOf(uml));\n"
            + "        r.put(\"fixed.valueOfNull\", String.valueOf((Object) null) + \"|\" + new StringBuilder().append((Object) null)\n"
            + "                + \"|\" + Objects.toString(null));\n"
            + "        Object nul = null;\n"
            + "        String npe;\n"
            + "        try { npe = nul.toString(); } catch (NullPointerException ex) { npe = \"NPE\"; }\n"
            + "        Map<String, Integer> nulMap = null;\n"
            + "        try { npe += nulMap.toString(); } catch (NullPointerException ex) { npe += \"NPE\"; }\n"
            + "        r.put(\"fixed.nullReceiver\", npe);\n"
            + "        IdentityHashMap<String, Integer> idm = new IdentityHashMap<>();\n"
            + "        idm.put(new String(\"k\"), 1); idm.put(new String(\"k\"), 2);\n"
            + "        // Declared as Map so the putAll call site is a sink; a LinkedHashMap copy of idm would collapse to 1.\n"
            + "        Map<String, Integer> idTarget = new IdentityHashMap<>(); idTarget.putAll(idm);\n"
            + "        r.put(\"fixed.identityPutAll\", String.valueOf(idTarget.size()));\n"
            + "        return r;\n"
            + "    }\n"
            + "}\n";

    private static final List<String> SHUFFLED_KEYS = Arrays.asList(
            "map.toString", "object.toString", "new ArrayList(set)", "list.addAll", "list.addAll(int)",
            "new LinkedHashMap(map)", "lhm.putAll", "String.join", "List.copyOf", "String.valueOf",
            "Objects.toString", "sb.append", "sbuf.append", "nested.toString", "selfList.toString",
            "nullKey.toString");

    // -------------------------------------------------------------------------
    // helpers (same style as DeterministicToolsAndWarmWorkerAgentTest)
    // -------------------------------------------------------------------------

    private static void compile(Path classesDir) throws IOException {
        Files.createDirectories(classesDir);
        Path src = classesDir.getParent().resolve("src-sinks/sinks/SinkTarget.java");
        Files.createDirectories(src.getParent());
        Files.writeString(src, TARGET_SRC, StandardCharsets.UTF_8);
        JavaCompiler compiler = ToolProvider.getSystemJavaCompiler();
        assertNotNull(compiler, "JDK JavaCompiler must be available");
        ByteArrayOutputStream errBuf = new ByteArrayOutputStream();
        try (StandardJavaFileManager fm = compiler.getStandardFileManager(null, null, StandardCharsets.UTF_8)) {
            List<String> opts = List.of("--release", "11", "-g", "-d", classesDir.toAbsolutePath().toString());
            boolean ok = compiler.getTask(new OutputStreamWriter(errBuf, StandardCharsets.UTF_8), fm, null, opts,
                    null, fm.getJavaFileObjectsFromPaths(List.of(src))).call();
            assertTrue(ok, "Compilation failed:\n" + errBuf.toString(StandardCharsets.UTF_8));
        }
    }

    private static final class TransformingDirClassLoader extends URLClassLoader {
        private final Path classesDir;
        private final RewindClassTransformer transformer = new RewindClassTransformer();

        TransformingDirClassLoader(Path classesDir, ClassLoader parent) throws IOException {
            super(new URL[]{classesDir.toUri().toURL()}, parent);
            this.classesDir = classesDir;
        }

        @Override
        protected Class<?> loadClass(String name, boolean resolve) throws ClassNotFoundException {
            synchronized (getClassLoadingLock(name)) {
                Class<?> existing = findLoadedClass(name);
                if (existing != null) {
                    return existing;
                }
                Path classFile = classesDir.resolve(name.replace('.', '/') + ".class");
                if (Files.isRegularFile(classFile)) {
                    try {
                        byte[] raw = Files.readAllBytes(classFile);
                        String prevGran = System.getProperty("rewind.granularity");
                        byte[] transformed;
                        try {
                            System.setProperty("rewind.granularity", "full");
                            transformed = transformer.transform(null, this, name.replace('.', '/'), null, null, raw);
                        } finally {
                            if (prevGran == null) {
                                System.clearProperty("rewind.granularity");
                            } else {
                                System.setProperty("rewind.granularity", prevGran);
                            }
                        }
                        byte[] finalBytes = transformed != null ? transformed : raw;
                        Class<?> cls = defineClass(name, finalBytes, 0, finalBytes.length);
                        if (resolve) {
                            resolveClass(cls);
                        }
                        return cls;
                    } catch (Throwable t) {
                        throw new ClassNotFoundException(name, t);
                    }
                }
                return super.loadClass(name, resolve);
            }
        }
    }

    @SuppressWarnings("unchecked")
    private static Map<String, String> invokeRun(Class<?> target) throws Throwable {
        try {
            return (Map<String, String>) target.getMethod("run").invoke(null);
        } catch (InvocationTargetException ite) {
            throw ite.getCause();
        }
    }

    private static Map<String, String> runInSession(Path dir, ClassLoader loader, Class<?> target, long seed,
            boolean shuffle, String tag) throws Exception {
        SessionConfig cfg = new SessionConfig();
        cfg.runDir = dir.resolve("run-" + tag + "-s" + seed);
        cfg.seed = seed;
        cfg.collectionShuffle = shuffle;
        Map<String, String>[] captured = new Map[1];
        ClassLoader prevTccl = Thread.currentThread().getContextClassLoader();
        Thread.currentThread().setContextClassLoader(loader);
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            captured[0] = invokeRun(target);
        } catch (Throwable t) {
            err = t;
        } finally {
            Thread.currentThread().setContextClassLoader(prevTccl);
        }
        SessionResult res = sched.endSession(err);
        assertEquals("pass", res.status, tag + " seed=" + seed + " failed: "
                + (res.failure != null ? res.failure.message : "") + (err != null ? " / " + err : ""));
        assertNotNull(captured[0]);
        return captured[0];
    }

    /** Sorted multiset of rendered element tokens ("k=v" or "e"), ignoring brackets and separators. */
    private static List<String> sortedTokens(String s) {
        List<String> out = new ArrayList<>();
        for (String t : s.split("[\\[\\]{},\\s]+")) {
            if (!t.isEmpty()) {
                out.add(t);
            }
        }
        out.sort(null);
        return out;
    }

    // -------------------------------------------------------------------------

    @Test
    void jdkInternalIterationSinksAreShuffledReplayableAndInertWhenOff(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("sink-classes");
        compile(classesDir);

        Map<String, String> plain;
        try (URLClassLoader plainLoader = new URLClassLoader(new URL[]{classesDir.toUri().toURL()},
                CollectionShuffleSinkAgentTest.class.getClassLoader())) {
            plain = invokeRun(Class.forName("sinks.SinkTarget", true, plainLoader));
        }
        // Sanity on the plain-JVM baseline itself.
        assertEquals("{zebra=1, apple=2, mango=3, kiwi=4, pear=5}", plain.get("fixed.LinkedHashMap"));
        assertEquals("{apple=2, kiwi=4, mango=3, pear=5, zebra=1}", plain.get("fixed.TreeMap"));
        assertEquals("[zebra, apple, mango]", plain.get("fixed.ArrayList"));
        assertEquals("MyMap5|MyMap5", plain.get("fixed.subclassOverride"));
        assertEquals("MyList1|MyList1", plain.get("fixed.unmodifiableUserList"));
        assertEquals("null|null|null", plain.get("fixed.valueOfNull"));
        assertEquals("NPENPE", plain.get("fixed.nullReceiver"));
        assertEquals("2", plain.get("fixed.identityPutAll"));
        assertEquals("true", plain.get("fixed.firstOfCopyIsAMember"));
        assertEquals("5,true,5,true,6,first,true,5,true,5,true,5,true,5,true", plain.get("fixed.contents"));
        assertTrue(plain.get("selfList.toString").startsWith("[(this Collection), ["), plain.get("selfList.toString"));

        try (TransformingDirClassLoader loader = new TransformingDirClassLoader(
                classesDir, CollectionShuffleSinkAgentTest.class.getClassLoader())) {
            Class<?> target = Class.forName("sinks.SinkTarget", true, loader);

            // (d) shuffle off: byte-identical to the plain JVM.
            for (long seed = 1; seed <= 3; seed++) {
                assertEquals(plain, runInSession(dir, loader, target, seed, false, "off"), "shuffle off, seed=" + seed);
            }

            Map<String, Set<String>> distinct = new HashMap<>();
            for (long seed = 1; seed <= 12; seed++) {
                Map<String, String> got = runInSession(dir, loader, target, seed, true, "on");
                // (c) replay determinism: the same seed gives the identical output.
                assertEquals(got, runInSession(dir, loader, target, seed, true, "again"), "replay seed=" + seed);
                assertEquals(plain.keySet(), got.keySet());
                for (Map.Entry<String, String> e : got.entrySet()) {
                    String key = e.getKey();
                    if (key.startsWith("fixed.")) {
                        // (e) ordered containers, (g) user subclasses, (h) null handling, (i) identity semantics.
                        assertEquals(plain.get(key), e.getValue(), key + " must not change, seed=" + seed);
                    } else {
                        // Same elements as the plain rendering (multiset of element tokens), possibly reordered.
                        assertEquals(sortedTokens(plain.get(key)), sortedTokens(e.getValue()),
                                key + " is not a reordering of " + plain.get(key) + ": " + e.getValue());
                    }
                    distinct.computeIfAbsent(key, k -> new HashSet<>()).add(e.getValue());
                }
                assertTrue(got.get("nullKey.toString").contains("null=null"), got.get("nullKey.toString"));
                assertTrue(got.get("selfList.toString").startsWith("[(this Collection), ["),
                        got.get("selfList.toString"));
                assertTrue(got.get("nested.toString").endsWith(", {}]"), got.get("nested.toString"));
            }
            // (a), (b), (f): every sink yields at least two distinct orders across the fixed seed list.
            List<String> missed = new ArrayList<>();
            for (String key : SHUFFLED_KEYS) {
                if (distinct.get(key).size() < 2) {
                    missed.add(key + "=" + distinct.get(key));
                }
            }
            assertTrue(missed.isEmpty(), "sinks not shuffled: " + missed);
        }
    }
}
