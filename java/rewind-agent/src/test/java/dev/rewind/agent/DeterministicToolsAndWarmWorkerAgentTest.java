package dev.rewind.agent;

import dev.rewind.rt.EventLog;
import dev.rewind.rt.EventLog.CanonicalEvent;
import dev.rewind.rt.EventLog.EventKind;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindScheduler.SessionConfig;
import dev.rewind.rt.RewindScheduler.SessionResult;
import dev.rewind.rt.RewindStaticMutationTracker;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import javax.tools.JavaCompiler;
import javax.tools.StandardJavaFileManager;
import javax.tools.ToolProvider;
import java.io.BufferedReader;
import java.io.BufferedWriter;
import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.IOException;
import java.io.InputStream;
import java.io.InputStreamReader;
import java.io.OutputStreamWriter;
import java.lang.instrument.IllegalClassFormatException;
import java.lang.reflect.InvocationTargetException;
import java.net.ServerSocket;
import java.net.URI;
import java.net.URL;
import java.net.URLClassLoader;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Enumeration;
import java.util.HashMap;
import java.util.HashSet;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.TreeMap;
import java.util.concurrent.TimeUnit;
import java.util.jar.Attributes;
import java.util.jar.JarEntry;
import java.util.jar.JarOutputStream;
import java.util.jar.Manifest;
import java.util.regex.Pattern;
import java.util.stream.Stream;

import static org.junit.jupiter.api.Assertions.*;

/**
 * End-to-end integration tests for Warm Worker JSON-RPC, deterministic collection/async/stream/VarHandle
 * interception, and static-mutation/port-leak/check-then-act/fragile-assert/mtime-drift diagnostics.
 */
public class DeterministicToolsAndWarmWorkerAgentTest {

    // -------------------------------------------------------------------------
    // Shared compilation, classloader, agent-jar, and event-log helpers
    // -------------------------------------------------------------------------

    private static void compileSources(Path classesDir, Map<String, String> sources) throws IOException {
        Files.createDirectories(classesDir);
        Path srcRoot = classesDir.getParent().resolve("src-" + classesDir.getFileName());
        Files.createDirectories(srcRoot);
        List<Path> files = new ArrayList<>();
        for (Map.Entry<String, String> entry : sources.entrySet()) {
            Path p = srcRoot.resolve(entry.getKey());
            Files.createDirectories(p.getParent());
            Files.writeString(p, entry.getValue(), StandardCharsets.UTF_8);
            files.add(p);
        }
        JavaCompiler compiler = ToolProvider.getSystemJavaCompiler();
        assertNotNull(compiler, "JDK JavaCompiler must be available");
        ByteArrayOutputStream errBuf = new ByteArrayOutputStream();
        try (StandardJavaFileManager fm = compiler.getStandardFileManager(null, null, StandardCharsets.UTF_8)) {
            Iterable<? extends javax.tools.JavaFileObject> units = fm.getJavaFileObjectsFromPaths(files);
            List<String> opts = List.of("--release", "11", "-g", "-d", classesDir.toAbsolutePath().toString());
            boolean ok = compiler.getTask(
                    new OutputStreamWriter(errBuf, StandardCharsets.UTF_8), fm, null, opts, null, units
            ).call();
            assertTrue(ok, "Compilation failed:\n" + errBuf.toString(StandardCharsets.UTF_8));
        }
    }

    private static final class TransformingDirClassLoader extends URLClassLoader {
        private final Path classesDir;
        private final RewindClassTransformer transformer;
        private final boolean staleReads;
        private final String granularity;

        TransformingDirClassLoader(Path classesDir, ClassLoader parent, boolean staleReads, String granularity)
                throws IOException {
            super(new URL[]{classesDir.toUri().toURL()}, parent);
            this.classesDir = classesDir;
            this.transformer = new RewindClassTransformer();
            this.staleReads = staleReads;
            this.granularity = granularity;
        }

        @Override
        protected Class<?> loadClass(String name, boolean resolve) throws ClassNotFoundException {
            synchronized (getClassLoadingLock(name)) {
                Class<?> existing = findLoadedClass(name);
                if (existing != null) {
                    return existing;
                }
                String rel = name.replace('.', '/') + ".class";
                Path classFile = classesDir.resolve(rel);
                if (Files.isRegularFile(classFile)) {
                    try {
                        byte[] raw = Files.readAllBytes(classFile);
                        byte[] transformed = transformWithProps(name.replace('.', '/'), raw);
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

        private byte[] transformWithProps(String internalName, byte[] raw)
                throws IllegalClassFormatException {
            String prevGran = System.getProperty("rewind.granularity");
            String prevStale = System.getProperty("rewind.staleReads");
            try {
                System.setProperty("rewind.granularity", granularity);
                System.setProperty("rewind.staleReads", Boolean.toString(staleReads));
                return transformer.transform(null, this, internalName, null, null, raw);
            } finally {
                restoreProp("rewind.granularity", prevGran);
                restoreProp("rewind.staleReads", prevStale);
            }
        }

        @Override
        public URL getResource(String name) {
            URL local = findResource(name);
            return local != null ? local : super.getResource(name);
        }

        @Override
        public Enumeration<URL> getResources(String name) throws IOException {
            Enumeration<URL> local = findResources(name);
            return local.hasMoreElements() ? local : super.getResources(name);
        }
    }

    private static void restoreProp(String key, String prev) {
        if (prev == null) {
            System.clearProperty(key);
        } else {
            System.setProperty(key, prev);
        }
    }

    private static Object invokeStatic(Class<?> cls, String method, Class<?>[] paramTypes, Object... args)
            throws Throwable {
        try {
            return cls.getMethod(method, paramTypes).invoke(null, args);
        } catch (InvocationTargetException ite) {
            throw ite.getCause();
        }
    }

    @FunctionalInterface
    private interface SessionBody {
        void run() throws Throwable;
    }

    private static SessionResult runWithTccL(SessionConfig cfg, ClassLoader tccl, SessionBody body) throws Exception {
        ClassLoader prevTccl = Thread.currentThread().getContextClassLoader();
        Thread.currentThread().setContextClassLoader(tccl);
        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        try {
            body.run();
        } catch (Throwable t) {
            err = t;
        } finally {
            Thread.currentThread().setContextClassLoader(prevTccl);
        }
        return sched.endSession(err);
    }

    private static List<CanonicalEvent> readEventsByOp(Path runDir, String op) throws IOException {
        List<CanonicalEvent> out = new ArrayList<>();
        for (CanonicalEvent ev : EventLog.readAll(runDir.resolve("events.jsonl"))) {
            if (op.equals(ev.op)) {
                out.add(ev);
            }
        }
        return out;
    }

    private static Path locateShadowAgentJar() throws IOException {
        List<Path> dirs = List.of(
                Path.of("build/libs"),
                Path.of("rewind-agent/build/libs"),
                Path.of("java/rewind-agent/build/libs")
        );
        for (Path d : dirs) {
            if (Files.isDirectory(d)) {
                try (Stream<Path> s = Files.list(d)) {
                    List<Path> matches = s.filter(Files::isRegularFile)
                            .filter(p -> {
                                String n = p.getFileName().toString();
                                return n.startsWith("rewind-agent") && n.endsWith("-all.jar");
                            })
                            .sorted()
                            .toList();
                    if (!matches.isEmpty()) {
                        return matches.get(0).toAbsolutePath();
                    }
                }
            }
        }
        return null;
    }

    private static Path resolveAgentJar(Path tempDir, boolean[] isSelfContainedShadow) throws Exception {
        Path shadow = locateShadowAgentJar();
        if (shadow != null) {
            isSelfContainedShadow[0] = true;
            return shadow;
        }
        isSelfContainedShadow[0] = false;
        URI mainLoc = RewindAgent.class.getProtectionDomain().getCodeSource().getLocation().toURI();
        Path classesDir = Path.of(mainLoc);
        if (Files.isRegularFile(classesDir)) {
            return classesDir;
        }
        Path jarPath = tempDir.resolve("rewind-agent-fallback.jar");
        Manifest manifest = new Manifest();
        Attributes attrs = manifest.getMainAttributes();
        attrs.put(Attributes.Name.MANIFEST_VERSION, "1.0");
        attrs.put(new Attributes.Name("Premain-Class"), "dev.rewind.agent.RewindAgent");
        attrs.put(new Attributes.Name("Can-Redefine-Classes"), "false");
        attrs.put(new Attributes.Name("Can-Retransform-Classes"), "false");
        attrs.put(new Attributes.Name("Multi-Release"), "true");
        try (JarOutputStream jos = new JarOutputStream(Files.newOutputStream(jarPath), manifest)) {
            try (Stream<Path> walk = Files.walk(classesDir)) {
                for (Path file : walk.filter(Files::isRegularFile).sorted().toList()) {
                    String entryName = classesDir.relativize(file).toString().replace('\\', '/');
                    jos.putNextEntry(new JarEntry(entryName));
                    jos.write(Files.readAllBytes(file));
                    jos.closeEntry();
                }
            }
            for (String ver : new String[]{"9", "11"}) {
                Path verDir = classesDir.resolveSibling("java" + ver);
                if (Files.isDirectory(verDir)) {
                    try (Stream<Path> walkVer = Files.walk(verDir)) {
                        for (Path file : walkVer.filter(Files::isRegularFile).sorted().toList()) {
                            String entryName = "META-INF/versions/" + ver + "/"
                                    + verDir.relativize(file).toString().replace('\\', '/');
                            jos.putNextEntry(new JarEntry(entryName));
                            jos.write(Files.readAllBytes(file));
                            jos.closeEntry();
                        }
                    }
                }
            }
        }
        return jarPath;
    }

    private static String buildSubprocessClasspath(Path targetClassesDir, boolean shadowJarUsed, boolean includeJUnit) {
        List<String> entries = new ArrayList<>();
        entries.add(targetClassesDir.toAbsolutePath().toString());
        if (!shadowJarUsed) {
            entries.add(System.getProperty("java.class.path"));
        } else if (includeJUnit) {
            for (String cpEntry : System.getProperty("java.class.path", "").split(File.pathSeparator)) {
                if (cpEntry.endsWith(".jar")) {
                    entries.add(cpEntry);
                }
            }
        }
        return String.join(File.pathSeparator, entries);
    }

    private static String escapeJson(String s) {
        return s.replace("\\", "\\\\").replace("\"", "\\\"");
    }

    // -------------------------------------------------------------------------
    // 1. Persistent Warm Worker JSON-RPC Loop (--server & REWIND_WARM_WORKER=1)
    // -------------------------------------------------------------------------

    @Test
    void warmWorkerJsonRpcLoopAndColdVsWarmEventHashParity(@TempDir Path dir) throws Exception {
        Path classesDir = dir.resolve("warm-classes");
        String src = ""
                + "package warmtarget;\n"
                + "public class WarmCounterTarget {\n"
                + "    public static int LEAK_COUNTER = 0;\n"
                + "    private static final Object LOCK = new Object();\n"
                + "    public static void main(String[] args) {\n"
                + "        LEAK_COUNTER++;\n"
                + "        // Emit JSON-like output to stdout to prove RPC stream isolation\n"
                + "        System.out.println(\"{\\\"op\\\":\\\"fake_corrupt\\\",\\\"leak\\\":\" + LEAK_COUNTER + \"}\");\n"
                + "        System.out.flush();\n"
                + "        if (LEAK_COUNTER != 1) {\n"
                + "            throw new AssertionError(\"Static leaked across runs: LEAK_COUNTER=\" + LEAK_COUNTER);\n"
                + "        }\n"
                + "        synchronized (LOCK) {\n"
                + "            LEAK_COUNTER += 0;\n"
                + "        }\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Map.of("warmtarget/WarmCounterTarget.java", src));

        boolean[] isShadow = new boolean[1];
        Path agentJar = resolveAgentJar(dir, isShadow);
        String cp = buildSubprocessClasspath(classesDir, isShadow[0], false);
        String javaExe = Path.of(System.getProperty("java.home"), "bin", "java").toString();

        Path warmHome = dir.resolve("warm-home");
        Path run1Dir = dir.resolve("warm-seed1");
        Path run2Dir = dir.resolve("warm-seed2");
        Path runPathDir = dir.resolve("warm-cfgpath");
        Path coldDir = dir.resolve("cold-seed1");
        Files.createDirectories(run1Dir);
        Files.createDirectories(run2Dir);
        Files.createDirectories(runPathDir);
        Files.createDirectories(coldDir);

        String cfgSeed1Json = "{"
                + "\"runId\":\"warm-1\","
                + "\"runDir\":\"" + escapeJson(run1Dir.toAbsolutePath().toString()) + "\","
                + "\"mode\":\"run\","
                + "\"strategy\":\"pct\","
                + "\"seed\":1,"
                + "\"depth\":3,"
                + "\"maxSteps\":5000,"
                + "\"target\":\"warmtarget.WarmCounterTarget\","
                + "\"targetKind\":\"main\""
                + "}";
        String cfgSeed2Json = "{"
                + "\"runId\":\"warm-2\","
                + "\"runDir\":\"" + escapeJson(run2Dir.toAbsolutePath().toString()) + "\","
                + "\"mode\":\"run\","
                + "\"strategy\":\"pct\","
                + "\"seed\":2,"
                + "\"depth\":3,"
                + "\"maxSteps\":5000,"
                + "\"target\":\"warmtarget.WarmCounterTarget\","
                + "\"targetKind\":\"main\""
                + "}";
        Path cfgPathFile = dir.resolve("configPath-seed1.json");
        String cfgPathJson = "{"
                + "\"runId\":\"warm-path\","
                + "\"runDir\":\"" + escapeJson(runPathDir.toAbsolutePath().toString()) + "\","
                + "\"mode\":\"run\","
                + "\"strategy\":\"pct\","
                + "\"seed\":1,"
                + "\"depth\":3,"
                + "\"maxSteps\":5000,"
                + "\"target\":\"warmtarget.WarmCounterTarget\","
                + "\"targetKind\":\"main\""
                + "}";
        Files.writeString(cfgPathFile, cfgPathJson, StandardCharsets.UTF_8);

        List<String> serverCmd = List.of(
                javaExe,
                "-XX:+UseSerialGC",
                "-XX:-UsePerfData",
                "-javaagent:" + agentJar.toAbsolutePath(),
                "-cp", cp,
                "dev.rewind.agent.RewindRunner",
                "--server"
        );
        ProcessBuilder pb = new ProcessBuilder(serverCmd);
        pb.redirectError(dir.resolve("warm-server-1.stderr.log").toFile());
        pb.environment().put("REWIND_HOME", warmHome.toAbsolutePath().toString());
        Process proc = pb.start();

        String warmSeed1Hash;
        try (BufferedWriter stdin = new BufferedWriter(new OutputStreamWriter(proc.getOutputStream(), StandardCharsets.UTF_8));
             BufferedReader stdout = new BufferedReader(new InputStreamReader(proc.getInputStream(), StandardCharsets.UTF_8))) {

            // 1) ping -> pong
            stdin.write("{\"op\":\"ping\"}\n");
            stdin.flush();
            Map<String, Object> pong = RewindRunner.parseFlatJsonObject(assertNonNullLine(stdout.readLine(), "pong"));
            assertEquals("pong", pong.get("op"));
            assertEquals(Boolean.TRUE, pong.get("ok"));

            // 2) inline config run seed=1
            stdin.write("{\"op\":\"run\",\"config\":" + cfgSeed1Json + ",\"env\":{}}\n");
            stdin.flush();
            String res1Line = readRpcMessage(stdout, "warm seed=1 result");
            assertFalse(res1Line.contains("fake_corrupt"), "Target stdout leaked into RPC stdout: " + res1Line);
            Map<String, Object> res1 = RewindRunner.parseJsonObject(res1Line);
            assertEquals("result", res1.get("op"));
            assertEquals(Boolean.TRUE, res1.get("ok"));
            @SuppressWarnings("unchecked")
            Map<String, Object> inner1 = (Map<String, Object>) res1.get("result");
            assertEquals("pass", inner1.get("status"));
            assertEquals(0L, ((Number) inner1.get("exitCode")).longValue());
            assertTrue(((Number) inner1.get("eventCount")).longValue() > 0L);
            warmSeed1Hash = String.valueOf(inner1.get("eventHash"));
            assertFalse(warmSeed1Hash.isBlank());

            // 3) inline config run seed=2 -> LEAK_COUNTER must reset to 0 via ParentLastUserClassLoader
            stdin.write("{\"op\":\"run\",\"config\":" + cfgSeed2Json + ",\"env\":{}}\n");
            stdin.flush();
            String res2Line = readRpcMessage(stdout, "warm seed=2 result");
            Map<String, Object> res2 = RewindRunner.parseJsonObject(res2Line);
            assertEquals("result", res2.get("op"));
            assertEquals(Boolean.TRUE, res2.get("ok"));
            @SuppressWarnings("unchecked")
            Map<String, Object> inner2 = (Map<String, Object>) res2.get("result");
            assertEquals("pass", inner2.get("status"), "LEAK_COUNTER leaked across warm runs: " + res2Line);

            // 4) configPath overload for seed=1
            stdin.write("{\"op\":\"run\",\"configPath\":\"" + escapeJson(cfgPathFile.toAbsolutePath().toString()) + "\"}\n");
            stdin.flush();
            String resPathLine = readRpcMessage(stdout, "warm configPath result");
            Map<String, Object> resPath = RewindRunner.parseJsonObject(resPathLine);
            assertEquals("result", resPath.get("op"));
            assertEquals(Boolean.TRUE, resPath.get("ok"));
            @SuppressWarnings("unchecked")
            Map<String, Object> innerPath = (Map<String, Object>) resPath.get("result");
            assertEquals("pass", innerPath.get("status"));
            assertEquals(warmSeed1Hash, String.valueOf(innerPath.get("eventHash")));

            // 5) shutdown
            stdin.write("{\"op\":\"shutdown\"}\n");
            stdin.flush();
            Map<String, Object> shut = RewindRunner.parseFlatJsonObject(assertNonNullLine(stdout.readLine(), "shutdown"));
            assertEquals("shutdown", shut.get("op"));
            assertEquals(Boolean.TRUE, shut.get("ok"));
        }
        assertTrue(proc.waitFor(15, TimeUnit.SECONDS), "Warm worker did not exit cleanly");
        assertEquals(0, proc.exitValue());

        // Cold RewindRunner run with identical (seed=1, config) -> bit-identical eventHash
        Path coldCfgFile = dir.resolve("cold-config.json");
        String coldCfgJson = "{"
                + "\"runId\":\"cold-1\","
                + "\"runDir\":\"" + escapeJson(coldDir.toAbsolutePath().toString()) + "\","
                + "\"mode\":\"run\","
                + "\"strategy\":\"pct\","
                + "\"seed\":1,"
                + "\"depth\":3,"
                + "\"maxSteps\":5000,"
                + "\"target\":\"warmtarget.WarmCounterTarget\","
                + "\"targetKind\":\"main\""
                + "}";
        Files.writeString(coldCfgFile, coldCfgJson, StandardCharsets.UTF_8);

        ProcessBuilder coldPb = new ProcessBuilder(
                javaExe,
                "-XX:+UseSerialGC",
                "-XX:-UsePerfData",
                "-javaagent:" + agentJar.toAbsolutePath(),
                "-cp", cp,
                "dev.rewind.agent.RewindRunner"
        );
        coldPb.redirectErrorStream(true);
        coldPb.environment().put("REWIND_HOME", warmHome.toAbsolutePath().toString());
        coldPb.environment().put("REWIND_CONFIG", coldCfgFile.toAbsolutePath().toString());
        Process coldProc = coldPb.start();
        String coldOut;
        try (InputStream is = coldProc.getInputStream()) {
            coldOut = new String(is.readAllBytes(), StandardCharsets.UTF_8);
        }
        assertEquals(0, coldProc.waitFor(), "Cold run failed: " + coldOut);
        Map<String, Object> coldParsed = RewindRunner.parseFlatJsonObject(
                Files.readString(coldDir.resolve(".worker_result.json"), StandardCharsets.UTF_8));
        assertEquals("pass", coldParsed.get("status"));
        assertEquals(warmSeed1Hash, String.valueOf(coldParsed.get("eventHash")),
                "Warm worker and cold RewindRunner must produce bit-identical eventHash");

        // Also verify REWIND_WARM_WORKER=1 auto-enters server mode without --server flag
        ProcessBuilder envServerPb = new ProcessBuilder(
                javaExe,
                "-XX:+UseSerialGC",
                "-XX:-UsePerfData",
                "-javaagent:" + agentJar.toAbsolutePath(),
                "-cp", cp,
                "dev.rewind.agent.RewindRunner"
        );
        envServerPb.redirectError(dir.resolve("warm-server-env.stderr.log").toFile());
        envServerPb.environment().put("REWIND_HOME", warmHome.toAbsolutePath().toString());
        envServerPb.environment().put("REWIND_WARM_WORKER", "1");
        Process envServer = envServerPb.start();
        try (BufferedWriter stdin = new BufferedWriter(new OutputStreamWriter(envServer.getOutputStream(), StandardCharsets.UTF_8));
             BufferedReader stdout = new BufferedReader(new InputStreamReader(envServer.getInputStream(), StandardCharsets.UTF_8))) {
            stdin.write("{\"op\":\"ping\"}\n");
            stdin.flush();
            Map<String, Object> pong = RewindRunner.parseFlatJsonObject(assertNonNullLine(stdout.readLine(), "env pong"));
            assertEquals("pong", pong.get("op"));
            assertEquals(Boolean.TRUE, pong.get("ok"));
            stdin.write("{\"op\":\"shutdown\"}\n");
            stdin.flush();
            Map<String, Object> shut = RewindRunner.parseFlatJsonObject(assertNonNullLine(stdout.readLine(), "env shut"));
            assertEquals("shutdown", shut.get("op"));
        }
        assertTrue(envServer.waitFor(15, TimeUnit.SECONDS));
        assertEquals(0, envServer.exitValue());
    }

    private static String assertNonNullLine(String line, String label) {
        assertNotNull(line, "Expected JSON-RPC line for " + label + " but got EOF");
        return line;
    }

    private static String readRpcMessage(BufferedReader stdout, String label) throws IOException {
        String line = stdout.readLine();
        assertNotNull(line, "Expected single-line JSON-RPC message for " + label + " but got EOF");
        return line;
    }

    // -------------------------------------------------------------------------
    // 2. --collection-shuffle E2E (unordered variation, Iterator.remove, zero FP)
    // -------------------------------------------------------------------------

    @Test
    @SuppressWarnings("unchecked")
    void collectionShuffleCoversUnorderedTypesIteratorRemoveAndPreservesOrderedTypes(@TempDir Path dir)
            throws Throwable {
        Path classesDir = dir.resolve("shuffle-classes");
        String serviceSrc = ""
                + "package shuffle;\n"
                + "public interface MyService { String id(); }\n";
        String implsSrc = ""
                + "package shuffle;\n"
                + "public final class ServiceImpls {\n"
                + "    public static final class ImplA implements MyService { public String id() { return \"A\"; } }\n"
                + "    public static final class ImplB implements MyService { public String id() { return \"B\"; } }\n"
                + "    public static final class ImplC implements MyService { public String id() { return \"C\"; } }\n"
                + "    public static final class ImplD implements MyService { public String id() { return \"D\"; } }\n"
                + "}\n";
        String targetSrc = ""
                + "package shuffle;\n"
                + "import java.lang.reflect.Field;\n"
                + "import java.lang.reflect.Method;\n"
                + "import java.util.*;\n"
                + "import java.util.concurrent.ConcurrentHashMap;\n"
                + "public class CollectionShuffleTarget {\n"
                + "    public int f1, f2, f3, f4;\n"
                + "    public void m1() {}\n"
                + "    public void m2() {}\n"
                + "    public void m3() {}\n"
                + "    public void m4() {}\n"
                + "    public static Map<String, List<String>> sampleOrders() {\n"
                + "        Map<String, List<String>> res = new LinkedHashMap<>();\n"
                + "        Map<String, Integer> hm = new HashMap<>();\n"
                + "        hm.put(\"a\", 1); hm.put(\"b\", 2); hm.put(\"c\", 3); hm.put(\"d\", 4);\n"
                + "        List<String> hmOrder = new ArrayList<>();\n"
                + "        for (Map.Entry<String, Integer> e : hm.entrySet()) hmOrder.add(e.getKey());\n"
                + "        res.put(\"HashMap\", hmOrder);\n"
                + "\n"
                + "        Set<String> hs = new HashSet<>(List.of(\"a\", \"b\", \"c\", \"d\"));\n"
                + "        List<String> hsOrder = new ArrayList<>();\n"
                + "        for (String s : hs) hsOrder.add(s);\n"
                + "        res.put(\"HashSet\", hsOrder);\n"
                + "\n"
                + "        Map<String, Integer> mOf = Map.of(\"k1\", 1, \"k2\", 2, \"k3\", 3, \"k4\", 4);\n"
                + "        List<String> mOfOrder = new ArrayList<>();\n"
                + "        for (String k : mOf.keySet()) mOfOrder.add(k);\n"
                + "        res.put(\"Map.of\", mOfOrder);\n"
                + "\n"
                + "        Set<String> sOf = Set.of(\"s1\", \"s2\", \"s3\", \"s4\");\n"
                + "        List<String> sOfOrder = new ArrayList<>();\n"
                + "        for (String s : sOf) sOfOrder.add(s);\n"
                + "        res.put(\"Set.of\", sOfOrder);\n"
                + "\n"
                + "        ConcurrentHashMap<String, Integer> chm = new ConcurrentHashMap<>();\n"
                + "        chm.put(\"x1\", 1); chm.put(\"x2\", 2); chm.put(\"x3\", 3); chm.put(\"x4\", 4);\n"
                + "        List<String> chmOrder = new ArrayList<>();\n"
                + "        chm.forEach((k, v) -> chmOrder.add(k));\n"
                + "        res.put(\"ConcurrentHashMap\", chmOrder);\n"
                + "\n"
                + "        List<String> methOrder = new ArrayList<>();\n"
                + "        for (Method m : CollectionShuffleTarget.class.getDeclaredMethods()) methOrder.add(m.getName());\n"
                + "        res.put(\"getDeclaredMethods\", methOrder);\n"
                + "\n"
                + "        List<String> fldOrder = new ArrayList<>();\n"
                + "        for (Field f : CollectionShuffleTarget.class.getDeclaredFields()) fldOrder.add(f.getName());\n"
                + "        res.put(\"getDeclaredFields\", fldOrder);\n"
                + "\n"
                + "        List<String> slOrder = new ArrayList<>();\n"
                + "        ServiceLoader<MyService> sl = ServiceLoader.load(MyService.class);\n"
                + "        for (MyService svc : sl) slOrder.add(svc.id());\n"
                + "        res.put(\"ServiceLoader\", slOrder);\n"
                + "\n"
                + "        // Ordered collections (must NEVER change order)\n"
                + "        LinkedHashMap<String, Integer> lhm = new LinkedHashMap<>();\n"
                + "        lhm.put(\"z\", 1); lhm.put(\"a\", 2); lhm.put(\"m\", 3); lhm.put(\"b\", 4);\n"
                + "        res.put(\"LinkedHashMap\", new ArrayList<>(lhm.keySet()));\n"
                + "\n"
                + "        LinkedHashSet<String> lhs = new LinkedHashSet<>(List.of(\"z\", \"a\", \"m\", \"b\"));\n"
                + "        res.put(\"LinkedHashSet\", new ArrayList<>(lhs));\n"
                + "\n"
                + "        TreeMap<String, Integer> tm = new TreeMap<>();\n"
                + "        tm.put(\"z\", 1); tm.put(\"a\", 2); tm.put(\"m\", 3); tm.put(\"b\", 4);\n"
                + "        res.put(\"TreeMap\", new ArrayList<>(tm.keySet()));\n"
                + "\n"
                + "        TreeSet<String> ts = new TreeSet<>(List.of(\"z\", \"a\", \"m\", \"b\"));\n"
                + "        res.put(\"TreeSet\", new ArrayList<>(ts));\n"
                + "        return res;\n"
                + "    }\n"
                + "    public static void verifyIteratorRemove() {\n"
                + "        Map<String, Integer> hm = new HashMap<>();\n"
                + "        hm.put(\"keep1\", 1); hm.put(\"drop\", 2); hm.put(\"keep2\", 3);\n"
                + "        Iterator<Map.Entry<String, Integer>> mapIt = hm.entrySet().iterator();\n"
                + "        while (mapIt.hasNext()) {\n"
                + "            if (\"drop\".equals(mapIt.next().getKey())) mapIt.remove();\n"
                + "        }\n"
                + "        if (hm.containsKey(\"drop\") || hm.size() != 2) {\n"
                + "            throw new AssertionError(\"HashMap Iterator.remove failed: \" + hm);\n"
                + "        }\n"
                + "        Set<String> hs = new HashSet<>(List.of(\"keep1\", \"drop\", \"keep2\"));\n"
                + "        Iterator<String> setIt = hs.iterator();\n"
                + "        while (setIt.hasNext()) {\n"
                + "            if (\"drop\".equals(setIt.next())) setIt.remove();\n"
                + "        }\n"
                + "        if (hs.contains(\"drop\") || hs.size() != 2) {\n"
                + "            throw new AssertionError(\"HashSet Iterator.remove failed: \" + hs);\n"
                + "        }\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Map.of(
                "shuffle/MyService.java", serviceSrc,
                "shuffle/ServiceImpls.java", implsSrc,
                "shuffle/CollectionShuffleTarget.java", targetSrc
        ));
        Path servicesDir = classesDir.resolve("META-INF/services");
        Files.createDirectories(servicesDir);
        Files.writeString(
                servicesDir.resolve("shuffle.MyService"),
                "shuffle.ServiceImpls$ImplA\nshuffle.ServiceImpls$ImplB\nshuffle.ServiceImpls$ImplC\nshuffle.ServiceImpls$ImplD\n",
                StandardCharsets.UTF_8
        );

        try (TransformingDirClassLoader loader = new TransformingDirClassLoader(
                classesDir, DeterministicToolsAndWarmWorkerAgentTest.class.getClassLoader(), false, "full")) {
            Class<?> target = Class.forName("shuffle.CollectionShuffleTarget", true, loader);

            Map<String, Set<List<String>>> distinctByKind = new HashMap<>();
            for (long seed = 1; seed <= 12; seed++) {
                SessionConfig cfg = new SessionConfig();
                cfg.runDir = dir.resolve("shuffle-s" + seed);
                cfg.seed = seed;
                cfg.collectionShuffle = true;
                Map<String, List<String>>[] captured = new Map[1];
                SessionResult res = runWithTccL(cfg, loader, () -> {
                    captured[0] = (Map<String, List<String>>) invokeStatic(target, "sampleOrders", new Class<?>[0]);
                    invokeStatic(target, "verifyIteratorRemove", new Class<?>[0]);
                });
                assertEquals("pass", res.status, "seed=" + seed + " failed: "
                        + (res.failure != null ? res.failure.message : ""));
                for (Map.Entry<String, List<String>> e : captured[0].entrySet()) {
                    distinctByKind.computeIfAbsent(e.getKey(), k -> new HashSet<>()).add(e.getValue());
                }
            }

            List<String> unorderedKinds = List.of(
                    "HashMap", "HashSet", "Map.of", "Set.of", "ConcurrentHashMap",
                    "getDeclaredMethods", "getDeclaredFields", "ServiceLoader"
            );
            for (String kind : unorderedKinds) {
                Set<List<String>> orders = distinctByKind.get(kind);
                assertNotNull(orders, "Missing orders for " + kind);
                assertTrue(orders.size() > 1,
                        "Expected >1 distinct iteration orders for " + kind + ", got " + orders);
            }

            assertEquals(Set.of(List.of("z", "a", "m", "b")), distinctByKind.get("LinkedHashMap"));
            assertEquals(Set.of(List.of("z", "a", "m", "b")), distinctByKind.get("LinkedHashSet"));
            assertEquals(Set.of(List.of("a", "b", "m", "z")), distinctByKind.get("TreeMap"));
            assertEquals(Set.of(List.of("a", "b", "m", "z")), distinctByKind.get("TreeSet"));
        }
    }

    // -------------------------------------------------------------------------
    // 3. VarHandle & Atomic*FieldUpdater Interception E2E
    // -------------------------------------------------------------------------

    @Test
    void varHandleAndFieldUpdaterSpuriousWeakCasAndStaleReads(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("vh-classes");
        String src = ""
                + "package varhandle;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.VarHandle;\n"
                + "import java.util.concurrent.atomic.AtomicInteger;\n"
                + "import java.util.concurrent.atomic.AtomicIntegerFieldUpdater;\n"
                + "public class VarHandleTarget {\n"
                + "    private volatile int vhField;\n"
                + "    private volatile int updaterField;\n"
                + "    private static final VarHandle VH;\n"
                + "    private static final AtomicIntegerFieldUpdater<VarHandleTarget> UPDATER =\n"
                + "            AtomicIntegerFieldUpdater.newUpdater(VarHandleTarget.class, \"updaterField\");\n"
                + "    static {\n"
                + "        try {\n"
                + "            VH = MethodHandles.lookup().findVarHandle(VarHandleTarget.class, \"vhField\", int.class);\n"
                + "        } catch (ReflectiveOperationException e) {\n"
                + "            throw new ExceptionInInitializerError(e);\n"
                + "        }\n"
                + "    }\n"
                + "    public static String runScenario() throws Exception {\n"
                + "        VarHandleTarget t = new VarHandleTarget();\n"
                + "        VH.setRelease(t, 10);\n"
                + "        int acq = (int) VH.getAcquire(t);\n"
                + "        boolean vhWeakOk = VH.weakCompareAndSetPlain(t, 10, 20);\n"
                + "        int afterVhWeak = (int) VH.getAcquire(t);\n"
                + "        if (!vhWeakOk && afterVhWeak != 10) {\n"
                + "            throw new AssertionError(\"Spurious VarHandle weakCAS corrupted value: \" + afterVhWeak);\n"
                + "        }\n"
                + "        boolean vhCas = VH.compareAndSet(t, afterVhWeak, 30);\n"
                + "        if (!vhCas) throw new AssertionError(\"Strong VH.compareAndSet must succeed\");\n"
                + "\n"
                + "        UPDATER.set(t, 1);\n"
                + "        boolean updWeakOk = UPDATER.weakCompareAndSet(t, 1, 2);\n"
                + "        int afterUpdWeak = UPDATER.get(t);\n"
                + "        if (!updWeakOk && afterUpdWeak != 1) {\n"
                + "            throw new AssertionError(\"Spurious FieldUpdater weakCAS corrupted value: \" + afterUpdWeak);\n"
                + "        }\n"
                + "\n"
                + "        AtomicInteger ai = new AtomicInteger(5);\n"
                + "        boolean aiWeakOk = ai.weakCompareAndSetPlain(5, 6);\n"
                + "        if (!aiWeakOk && ai.get() != 5) {\n"
                + "            throw new AssertionError(\"Spurious AtomicInteger weakCAS corrupted value: \" + ai.get());\n"
                + "        }\n"
                + "\n"
                + "        // Unsynchronized plain/opaque write vs plain/opaque read across threads\n"
                + "        VarHandleTarget buf = new VarHandleTarget();\n"
                + "        Thread w = new Thread(() -> {\n"
                + "            VH.set(buf, 42);\n"
                + "            Thread.yield();\n"
                + "            VH.set(buf, 99);\n"
                + "        });\n"
                + "        w.start();\n"
                + "        int rPlain = (int) VH.get(buf);\n"
                + "        int rOpaque = (int) VH.getOpaque(buf);\n"
                + "        w.join();\n"
                + "        return acq + \",\" + vhWeakOk + \",\" + updWeakOk + \",\" + aiWeakOk + \",\" + rPlain + \",\" + rOpaque;\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Map.of("varhandle/VarHandleTarget.java", src));

        try (TransformingDirClassLoader loader = new TransformingDirClassLoader(
                classesDir, DeterministicToolsAndWarmWorkerAgentTest.class.getClassLoader(), true, "full")) {
            Class<?> target = Class.forName("varhandle.VarHandleTarget", true, loader);

            boolean sawVhWeakFail = false;
            boolean sawUpdaterWeakFail = false;
            boolean sawAiWeakFail = false;
            boolean sawStalePlainOrOpaque = false;
            boolean sawSpuriousEvent = false;
            boolean sawStaleEvent = false;

            for (long seed = 1; seed <= 20; seed++) {
                Path runDir = dir.resolve("vh-s" + seed);
                SessionConfig cfg = new SessionConfig();
                cfg.runDir = runDir;
                cfg.seed = seed;
                cfg.staleReads = true;

                String[] out = new String[1];
                SessionResult res = runWithTccL(cfg, loader, () ->
                        out[0] = (String) invokeStatic(target, "runScenario", new Class<?>[0]));
                assertEquals("pass", res.status, "seed=" + seed + " failed: "
                        + (res.failure != null ? res.failure.message : ""));

                String[] parts = out[0].split(",");
                if ("false".equals(parts[1])) sawVhWeakFail = true;
                if ("false".equals(parts[2])) sawUpdaterWeakFail = true;
                if ("false".equals(parts[3])) sawAiWeakFail = true;

                List<CanonicalEvent> spuriousEvs = readEventsByOp(runDir, "chaos.spurious_weak_cas");
                List<CanonicalEvent> staleEvs = readEventsByOp(runDir, "chaos.stale_read");
                if (!spuriousEvs.isEmpty()) sawSpuriousEvent = true;
                if (!staleEvs.isEmpty()) {
                    sawStaleEvent = true;
                    if ("0".equals(parts[4]) || "42".equals(parts[4])
                            || "0".equals(parts[5]) || "42".equals(parts[5])) {
                        sawStalePlainOrOpaque = true;
                    }
                }

                // Determinism check on first seed
                if (seed == 1L) {
                    SessionConfig cfgRep = new SessionConfig();
                    cfgRep.runDir = dir.resolve("vh-s1-rep");
                    cfgRep.seed = 1L;
                    cfgRep.staleReads = true;
                    String[] outRep = new String[1];
                    SessionResult resRep = runWithTccL(cfgRep, loader, () ->
                            outRep[0] = (String) invokeStatic(target, "runScenario", new Class<?>[0]));
                    assertEquals(out[0], outRep[0]);
                    assertEquals(res.eventHash, resRep.eventHash);
                }
            }

            assertTrue(sawVhWeakFail, "Expected VarHandle.weakCompareAndSetPlain spurious failure");
            assertTrue(sawUpdaterWeakFail, "Expected AtomicIntegerFieldUpdater.weakCompareAndSet spurious failure");
            assertTrue(sawAiWeakFail, "Expected AtomicInteger.weakCompareAndSetPlain spurious failure");
            assertTrue(sawSpuriousEvent, "Expected chaos.spurious_weak_cas events");
            assertTrue(sawStaleEvent && sawStalePlainOrOpaque,
                    "Expected VarHandle.getPlain/getOpaque to surface stale store-buffer value");
        }
    }

    // -------------------------------------------------------------------------
    // 4. CompletableFuture Sibling Ordering & Stream.parallel()/parallelStream()
    // -------------------------------------------------------------------------

    @Test
    void completableFutureSiblingOrderingAndParallelStreams(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("async-classes");
        String src = ""
                + "package async;\n"
                + "import java.util.*;\n"
                + "import java.util.concurrent.*;\n"
                + "import java.util.stream.IntStream;\n"
                + "public class AsyncAndStreamTarget {\n"
                + "    public static String runAll() throws Exception {\n"
                + "        ExecutorService exec = Executors.newFixedThreadPool(2);\n"
                + "        try {\n"
                + "            CompletableFuture<String> root = CompletableFuture.supplyAsync(() -> {\n"
                + "                Thread.yield();\n"
                + "                return \"root\";\n"
                + "            }, exec);\n"
                + "            List<String> siblingOrder = Collections.synchronizedList(new ArrayList<>());\n"
                + "            CompletableFuture<Void> s1 = root.thenRun(() -> siblingOrder.add(\"S1\"));\n"
                + "            CompletableFuture<Void> s2 = root.thenRun(() -> siblingOrder.add(\"S2\"));\n"
                + "            CompletableFuture<Void> s3 = root.thenRun(() -> siblingOrder.add(\"S3\"));\n"
                + "            CompletableFuture<Void> s4 = root.thenRun(() -> siblingOrder.add(\"S4\"));\n"
                + "            CompletableFuture.allOf(s1, s2, s3, s4).get();\n"
                + "\n"
                + "            CompletableFuture<Object> any = CompletableFuture.anyOf(\n"
                + "                    CompletableFuture.completedFuture(\"W1\"),\n"
                + "                    CompletableFuture.completedFuture(\"W2\"),\n"
                + "                    CompletableFuture.completedFuture(\"W3\"));\n"
                + "            Object winner = any.get();\n"
                + "\n"
                + "            List<Integer> nums = List.of(0, 1, 2, 3, 4, 5, 6, 7);\n"
                + "            List<Integer> parListOrder = Collections.synchronizedList(new ArrayList<>());\n"
                + "            nums.parallelStream().forEach(n -> { Thread.yield(); parListOrder.add(n); });\n"
                + "\n"
                + "            List<Integer> parIntOrder = Collections.synchronizedList(new ArrayList<>());\n"
                + "            IntStream.range(0, 8).parallel().forEach(n -> { Thread.yield(); parIntOrder.add(n); });\n"
                + "\n"
                + "            List<Integer> ordered = new ArrayList<>();\n"
                + "            nums.parallelStream().forEachOrdered(ordered::add);\n"
                + "            if (!ordered.equals(nums)) {\n"
                + "                throw new AssertionError(\"forEachOrdered broke order: \" + ordered);\n"
                + "            }\n"
                + "            return siblingOrder + \"|\" + winner + \"|\" + parListOrder + \"|\" + parIntOrder;\n"
                + "        } finally {\n"
                + "            exec.shutdownNow();\n"
                + "        }\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Map.of("async/AsyncAndStreamTarget.java", src));

        try (TransformingDirClassLoader loader = new TransformingDirClassLoader(
                classesDir, DeterministicToolsAndWarmWorkerAgentTest.class.getClassLoader(), false, "full")) {
            Class<?> target = Class.forName("async.AsyncAndStreamTarget", true, loader);

            Set<String> cfSiblingOrders = new HashSet<>();
            Set<String> anyOfWinners = new HashSet<>();
            Set<String> parListOrders = new HashSet<>();
            Set<String> parIntOrders = new HashSet<>();
            String seed1Trace = null;
            String seed1Hash = null;

            for (long seed = 1; seed <= 16; seed++) {
                Path runDir = dir.resolve("async-s" + seed);
                SessionConfig cfg = new SessionConfig();
                cfg.runDir = runDir;
                cfg.seed = seed;
                cfg.strategy = RewindScheduler.Strategy.RANDOM;
                String[] trace = new String[1];
                SessionResult res = runWithTccL(cfg, loader, () ->
                        trace[0] = (String) invokeStatic(target, "runAll", new Class<?>[0]));
                assertEquals("pass", res.status, "seed=" + seed + " failed: "
                        + (res.failure != null ? res.failure.message : ""));

                for (CanonicalEvent ev : EventLog.readAll(runDir.resolve("events.jsonl"))) {
                    assertNotEquals(EventKind.UNMANAGED, ev.kind, "Unexpected unmanaged event: " + ev.detail);
                }

                String[] parts = trace[0].split("\\|");
                cfSiblingOrders.add(parts[0]);
                anyOfWinners.add(parts[1]);
                parListOrders.add(parts[2]);
                parIntOrders.add(parts[3]);

                if (seed == 1L) {
                    seed1Trace = trace[0];
                    seed1Hash = res.eventHash;
                }
            }

            assertTrue(cfSiblingOrders.size() > 1, "Expected >1 CF sibling order: " + cfSiblingOrders);
            assertTrue(anyOfWinners.size() > 1, "Expected >1 CompletableFuture.anyOf winner: " + anyOfWinners);
            assertTrue(parListOrders.size() > 1, "Expected >1 parallelStream forEach order: " + parListOrders);
            assertTrue(parIntOrders.size() > 1, "Expected >1 IntStream.parallel forEach order: " + parIntOrders);

            // Determinism replay check for seed 1
            SessionConfig repCfg = new SessionConfig();
            repCfg.runDir = dir.resolve("async-s1-rep");
            repCfg.seed = 1L;
            repCfg.strategy = RewindScheduler.Strategy.RANDOM;
            String[] repTrace = new String[1];
            SessionResult repRes = runWithTccL(repCfg, loader, () ->
                    repTrace[0] = (String) invokeStatic(target, "runAll", new Class<?>[0]));
            assertEquals(seed1Trace, repTrace[0]);
            assertEquals(seed1Hash, repRes.eventHash);
        }
    }

    // -------------------------------------------------------------------------
    // 5. --check-static-mutation E2E (attribution + <clinit> zero false-positive)
    // -------------------------------------------------------------------------

    @Test
    void checkStaticMutationAttributesPolluterWithoutClinitFalsePositives(@TempDir Path dir) throws Exception {
        Path classesDir = dir.resolve("statmut-classes");
        String regSrc = ""
                + "package statmut;\n"
                + "public class Registry {\n"
                + "    public static final String INIT_CONSTANT = \"const\";\n"
                + "    public static String initValue = \"initialized-in-clinit\";\n"
                + "    public static String staticFlag = \"clean\";\n"
                + "}\n";
        String cleanSrc = ""
                + "package statmut;\n"
                + "import org.junit.jupiter.api.Test;\n"
                + "import static org.junit.jupiter.api.Assertions.assertEquals;\n"
                + "public class CleanTest {\n"
                + "    @Test\n"
                + "    public void readsClinitWithoutMutating() {\n"
                + "        assertEquals(\"const\", Registry.INIT_CONSTANT);\n"
                + "        assertEquals(\"initialized-in-clinit\", Registry.initValue);\n"
                + "        assertEquals(\"clean\", Registry.staticFlag);\n"
                + "    }\n"
                + "}\n";
        String polluterSrc = ""
                + "package statmut;\n"
                + "import org.junit.jupiter.api.Test;\n"
                + "public class PolluterTest {\n"
                + "    @Test\n"
                + "    public void mutatesStaticFlag() {\n"
                + "        Registry.staticFlag = \"dirty\";\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Map.of(
                "statmut/Registry.java", regSrc,
                "statmut/CleanTest.java", cleanSrc,
                "statmut/PolluterTest.java", polluterSrc
        ));

        boolean[] isShadow = new boolean[1];
        Path agentJar = resolveAgentJar(dir, isShadow);
        String cp = buildSubprocessClasspath(classesDir, isShadow[0], true);
        String javaExe = Path.of(System.getProperty("java.home"), "bin", "java").toString();

        Path runDir = dir.resolve("statmut-run");
        Files.createDirectories(runDir);
        Path cfgFile = dir.resolve("statmut-cfg.json");
        String cfgJson = "{"
                + "\"runId\":\"statmut\","
                + "\"runDir\":\"" + escapeJson(runDir.toAbsolutePath().toString()) + "\","
                + "\"mode\":\"run\","
                + "\"strategy\":\"pct\","
                + "\"seed\":1,"
                + "\"target\":\"statmut.CleanTest statmut.PolluterTest\","
                + "\"targetKind\":\"junit\""
                + "}";
        Files.writeString(cfgFile, cfgJson, StandardCharsets.UTF_8);

        ProcessBuilder pb = new ProcessBuilder(
                javaExe,
                "-XX:+UseSerialGC",
                "-XX:-UsePerfData",
                "-javaagent:" + agentJar.toAbsolutePath(),
                "-cp", cp,
                "dev.rewind.agent.RewindRunner",
                "--check-static-mutation",
                "--config", cfgFile.toAbsolutePath().toString()
        );
        pb.redirectErrorStream(true);
        pb.environment().put("REWIND_HOME", dir.resolve("statmut-home").toAbsolutePath().toString());
        Process proc = pb.start();
        String out;
        try (InputStream is = proc.getInputStream()) {
            out = new String(is.readAllBytes(), StandardCharsets.UTF_8);
        }
        int exit = proc.waitFor();
        assertNotEquals(0, exit, "Static mutation should fail the run: " + out);

        Map<String, Object> result = RewindRunner.parseJsonObject(
                Files.readString(runDir.resolve(".worker_result.json"), StandardCharsets.UTF_8));
        assertEquals("fail", result.get("status"));
        @SuppressWarnings("unchecked")
        Map<String, Object> failure = (Map<String, Object>) result.get("failure");
        assertNotNull(failure, "Expected failure attribution: " + result);
        assertEquals("static_mutation", failure.get("kind"));
        String failureMsg = String.valueOf(failure.get("message"));
        assertTrue(failureMsg.contains("PolluterTest") && failureMsg.contains("Registry.staticFlag"),
                "Expected PolluterTest -> Registry.staticFlag attribution, got: " + failureMsg);

        List<CanonicalEvent> mutEvents = readEventsByOp(runDir, "diag.static_mutation");
        assertFalse(mutEvents.isEmpty(), "Expected diag.static_mutation event");
        assertTrue(mutEvents.stream().noneMatch(e -> e.res.contains("CleanTest")),
                "CleanTest must NOT false-positive on <clinit>: " + mutEvents);
        assertTrue(mutEvents.stream().anyMatch(e ->
                        e.res.contains("PolluterTest") && e.detail.contains("Registry.staticFlag")),
                "Expected diag.static_mutation for PolluterTest -> Registry.staticFlag: " + mutEvents);
    }

    // -------------------------------------------------------------------------
    // 6. --detect-port-leaks E2E
    // -------------------------------------------------------------------------

    @Test
    void detectPortLeaksCatchesExplicitPortUnclosedListenerAndExternalLoopbackConnect(@TempDir Path dir)
            throws Throwable {
        Path classesDir = dir.resolve("netleak-classes");
        String src = ""
                + "package netleak;\n"
                + "import java.io.IOException;\n"
                + "import java.net.InetSocketAddress;\n"
                + "import java.net.ServerSocket;\n"
                + "import java.net.Socket;\n"
                + "import java.nio.channels.ServerSocketChannel;\n"
                + "public class PortLeakTarget {\n"
                + "    public static void explicitPortBind(int port) throws IOException {\n"
                + "        try (ServerSocket s = new ServerSocket(port)) {\n"
                + "            if (s.getLocalPort() != port) throw new AssertionError(\"Unexpected port\");\n"
                + "        }\n"
                + "    }\n"
                + "    public static void unclosedChannel() throws IOException {\n"
                + "        ServerSocketChannel ch = ServerSocketChannel.open();\n"
                + "        ch.bind(new InetSocketAddress(0));\n"
                + "    }\n"
                + "    public static void connectExternalLoopback(int port) throws IOException {\n"
                + "        try (Socket s = new Socket()) {\n"
                + "            s.connect(new InetSocketAddress(\"127.0.0.1\", port));\n"
                + "            if (!s.isConnected()) throw new AssertionError(\"Not connected\");\n"
                + "        }\n"
                + "    }\n"
                + "    public static void cleanEphemeralAndSelfOwnedConnect() throws IOException {\n"
                + "        try (ServerSocket s = new ServerSocket(0);\n"
                + "             Socket c = new Socket()) {\n"
                + "            c.connect(new InetSocketAddress(\"127.0.0.1\", s.getLocalPort()));\n"
                + "            if (!c.isConnected()) throw new AssertionError(\"Not connected\");\n"
                + "        }\n"
                + "    }\n"
                + "    public static void main(String[] args) throws Exception {\n"
                + "        connectExternalLoopback(Integer.getInteger(\"ext.port\"));\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Map.of("netleak/PortLeakTarget.java", src));

        try (TransformingDirClassLoader loader = new TransformingDirClassLoader(
                classesDir, DeterministicToolsAndWarmWorkerAgentTest.class.getClassLoader(), false, "full")) {
            Class<?> target = Class.forName("netleak.PortLeakTarget", true, loader);

            // Finding 1: explicit non-ephemeral ServerSocket(port != 0)
            int freePort;
            try (ServerSocket probe = new ServerSocket(0)) {
                freePort = probe.getLocalPort();
            }
            Path explicitDir = dir.resolve("port-explicit");
            SessionConfig explicitCfg = new SessionConfig();
            explicitCfg.runDir = explicitDir;
            explicitCfg.detectPortLeaks = true;
            SessionResult explicitRes = runWithTccL(explicitCfg, loader, () ->
                    invokeStatic(target, "explicitPortBind", new Class<?>[]{int.class}, freePort));
            assertEquals("fail", explicitRes.status);
            List<CanonicalEvent> explicitEvs = readEventsByOp(explicitDir, "diag.port_leak");
            assertTrue(explicitEvs.stream().anyMatch(e -> "hardcoded_bind".equals(e.res)),
                    "Expected hardcoded_bind event: " + explicitEvs);

            // Finding 2: unclosed ServerSocketChannel
            Path unclosedDir = dir.resolve("port-unclosed");
            SessionConfig unclosedCfg = new SessionConfig();
            unclosedCfg.runDir = unclosedDir;
            unclosedCfg.detectPortLeaks = true;
            SessionResult unclosedRes = runWithTccL(unclosedCfg, loader, () ->
                    invokeStatic(target, "unclosedChannel", new Class<?>[0]));
            assertEquals("fail", unclosedRes.status);
            List<CanonicalEvent> unclosedEvs = readEventsByOp(unclosedDir, "diag.port_leak");
            assertTrue(unclosedEvs.stream().anyMatch(e -> "unclosed_listener".equals(e.res)),
                    "Expected unclosed_listener event: " + unclosedEvs);

            // Finding 3: connect to unowned external loopback listener bound outside the worker JVM
            boolean[] isShadow = new boolean[1];
            Path agentJar = resolveAgentJar(dir, isShadow);
            String cp = buildSubprocessClasspath(classesDir, isShadow[0], false);
            String javaExe = Path.of(System.getProperty("java.home"), "bin", "java").toString();
            try (ServerSocket externalListener = new ServerSocket(0)) {
                int extPort = externalListener.getLocalPort();
                Path extDir = dir.resolve("port-external");
                Files.createDirectories(extDir);
                Path extCfgFile = dir.resolve("port-external-cfg.json");
                String extCfgJson = "{"
                        + "\"runId\":\"port-ext\","
                        + "\"runDir\":\"" + escapeJson(extDir.toAbsolutePath().toString()) + "\","
                        + "\"mode\":\"run\","
                        + "\"strategy\":\"pct\","
                        + "\"seed\":1,"
                        + "\"detectPortLeaks\":true,"
                        + "\"target\":\"netleak.PortLeakTarget\","
                        + "\"targetKind\":\"main\""
                        + "}";
                Files.writeString(extCfgFile, extCfgJson, StandardCharsets.UTF_8);
                ProcessBuilder pb = new ProcessBuilder(
                        javaExe,
                        "-XX:+UseSerialGC",
                        "-XX:-UsePerfData",
                        "-Dext.port=" + extPort,
                        "-javaagent:" + agentJar.toAbsolutePath(),
                        "-cp", cp,
                        "dev.rewind.agent.RewindRunner",
                        "--detect-port-leaks",
                        "--config", extCfgFile.toAbsolutePath().toString()
                );
                pb.redirectErrorStream(true);
                pb.environment().put("REWIND_HOME", dir.resolve("port-ext-home").toAbsolutePath().toString());
                Process p = pb.start();
                String extOut;
                try (InputStream is = p.getInputStream()) {
                    extOut = new String(is.readAllBytes(), StandardCharsets.UTF_8);
                }
                int extExit = p.waitFor();
                assertNotEquals(0, extExit, "External loopback connect should fail port leak check: " + extOut);
                List<CanonicalEvent> extEvs = readEventsByOp(extDir, "diag.port_leak");
                assertTrue(extEvs.stream().anyMatch(e -> "external_loopback_listener".equals(e.res)),
                        "Expected external_loopback_listener event: " + extEvs + "\nOutput:\n" + extOut);
            }

            // Clean case: ServerSocket(0) closed + self-owned loopback Socket -> ZERO diag.port_leak
            Path cleanDir = dir.resolve("port-clean");
            SessionConfig cleanCfg = new SessionConfig();
            cleanCfg.runDir = cleanDir;
            cleanCfg.detectPortLeaks = true;
            SessionResult cleanRes = runWithTccL(cleanCfg, loader, () ->
                    invokeStatic(target, "cleanEphemeralAndSelfOwnedConnect", new Class<?>[0]));
            assertEquals("pass", cleanRes.status, "Clean ephemeral ServerSocket(0) failed: "
                    + (cleanRes.failure != null ? cleanRes.failure.message : ""));
            assertTrue(readEventsByOp(cleanDir, "diag.port_leak").isEmpty(),
                    "Clean ServerSocket(0) must emit ZERO diag.port_leak warnings");
        }
    }

    // -------------------------------------------------------------------------
    // 7. --detect-check-then-act E2E (racy field + ConcurrentHashMap + zero FP)
    // -------------------------------------------------------------------------

    @Test
    void detectCheckThenActCatchesRacyFieldAndMapWithZeroFalsePositives(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("cta-classes");
        String src = ""
                + "package cta;\n"
                + "import java.util.concurrent.ConcurrentHashMap;\n"
                + "import java.util.concurrent.atomic.AtomicInteger;\n"
                + "public class CheckThenActTarget {\n"
                + "    private static int sharedField;\n"
                + "    private static final Object LOCK = new Object();\n"
                + "    public static void racyFieldCheckThenAct() throws InterruptedException {\n"
                + "        sharedField = 0;\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            if (sharedField == 0) {\n"
                + "                Thread.yield();\n"
                + "                sharedField = 1;\n"
                + "            }\n"
                + "        });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            Thread.yield();\n"
                + "            sharedField = 2;\n"
                + "        });\n"
                + "        t1.start(); t2.start();\n"
                + "        t1.join(); t2.join();\n"
                + "    }\n"
                + "    public static void racyMapCheckThenAct() throws InterruptedException {\n"
                + "        ConcurrentHashMap<String, String> map = new ConcurrentHashMap<>();\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            if (!map.containsKey(\"k\")) {\n"
                + "                Thread.yield();\n"
                + "                map.put(\"k\", \"v1\");\n"
                + "            }\n"
                + "        });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            Thread.yield();\n"
                + "            map.put(\"k\", \"v2\");\n"
                + "        });\n"
                + "        t1.start(); t2.start();\n"
                + "        t1.join(); t2.join();\n"
                + "    }\n"
                + "    public static void properlySynchronized() throws InterruptedException {\n"
                + "        sharedField = 0;\n"
                + "        ConcurrentHashMap<String, String> map = new ConcurrentHashMap<>();\n"
                + "        AtomicInteger atomic = new AtomicInteger(0);\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            synchronized (LOCK) {\n"
                + "                if (sharedField == 0) sharedField = 1;\n"
                + "            }\n"
                + "            map.computeIfAbsent(\"k\", key -> \"v1\");\n"
                + "            map.putIfAbsent(\"k2\", \"v1\");\n"
                + "            int cur;\n"
                + "            do { cur = atomic.get(); } while (!atomic.compareAndSet(cur, cur + 1));\n"
                + "        });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            synchronized (LOCK) {\n"
                + "                if (sharedField == 0) sharedField = 2;\n"
                + "            }\n"
                + "            map.computeIfAbsent(\"k\", key -> \"v2\");\n"
                + "            map.putIfAbsent(\"k2\", \"v2\");\n"
                + "            int cur;\n"
                + "            do { cur = atomic.get(); } while (!atomic.compareAndSet(cur, cur + 1));\n"
                + "        });\n"
                + "        t1.start(); t2.start();\n"
                + "        t1.join(); t2.join();\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Map.of("cta/CheckThenActTarget.java", src));

        try (TransformingDirClassLoader loader = new TransformingDirClassLoader(
                classesDir, DeterministicToolsAndWarmWorkerAgentTest.class.getClassLoader(), false, "full")) {
            Class<?> target = Class.forName("cta.CheckThenActTarget", true, loader);

            // Racy shared field check-then-act
            boolean sawFieldCta = false;
            for (long seed = 1; seed <= 8 && !sawFieldCta; seed++) {
                Path runDir = dir.resolve("cta-field-" + seed);
                SessionConfig cfg = new SessionConfig();
                cfg.runDir = runDir;
                cfg.seed = seed;
                cfg.detectCheckThenAct = true;
                SessionResult res = runWithTccL(cfg, loader, () ->
                        invokeStatic(target, "racyFieldCheckThenAct", new Class<?>[0]));
                assertEquals("pass", res.status);
                if (!readEventsByOp(runDir, "diag.check_then_act").isEmpty()) {
                    sawFieldCta = true;
                }
            }
            assertTrue(sawFieldCta, "Expected diag.check_then_act for unsynchronized field check-then-act");

            // Racy ConcurrentHashMap check-then-act
            boolean sawMapCta = false;
            for (long seed = 1; seed <= 8 && !sawMapCta; seed++) {
                Path runDir = dir.resolve("cta-map-" + seed);
                SessionConfig cfg = new SessionConfig();
                cfg.runDir = runDir;
                cfg.seed = seed;
                cfg.detectCheckThenAct = true;
                SessionResult res = runWithTccL(cfg, loader, () ->
                        invokeStatic(target, "racyMapCheckThenAct", new Class<?>[0]));
                assertEquals("pass", res.status);
                if (!readEventsByOp(runDir, "diag.check_then_act").isEmpty()) {
                    sawMapCta = true;
                }
            }
            assertTrue(sawMapCta, "Expected diag.check_then_act for ConcurrentHashMap containsKey+put");

            // Zero false positives on synchronized, computeIfAbsent/putIfAbsent, and AtomicInteger CAS loop
            for (long seed = 1; seed <= 6; seed++) {
                Path safeDir = dir.resolve("cta-safe-" + seed);
                SessionConfig cfg = new SessionConfig();
                cfg.runDir = safeDir;
                cfg.seed = seed;
                cfg.detectCheckThenAct = true;
                SessionResult res = runWithTccL(cfg, loader, () ->
                        invokeStatic(target, "properlySynchronized", new Class<?>[0]));
                assertEquals("pass", res.status);
                List<CanonicalEvent> ctaEvs = readEventsByOp(safeDir, "diag.check_then_act");
                assertTrue(ctaEvs.isEmpty(), "Properly synchronized code emitted false-positive CTA: " + ctaEvs);
            }
        }
    }

    // -------------------------------------------------------------------------
    // 8. --detect-fragile-asserts & mtime_drift E2E
    // -------------------------------------------------------------------------

    @Test
    void detectFragileAssertsAndMtimeDriftWarnings(@TempDir Path dir) throws Throwable {
        Path classesDir = dir.resolve("timing-classes");
        Path probeFile = dir.resolve("probe.txt");
        Files.writeString(probeFile, "hello", StandardCharsets.UTF_8);

        String src = ""
                + "package timing;\n"
                + "import java.io.File;\n"
                + "import java.io.IOException;\n"
                + "import java.nio.file.Files;\n"
                + "import java.nio.file.Path;\n"
                + "import java.time.Duration;\n"
                + "public class FragileAndMtimeTarget {\n"
                + "    public static void checkTightNanoAndDuration(Path p) throws InterruptedException, IOException {\n"
                + "        long start = System.nanoTime();\n"
                + "        Thread.sleep(100);\n"
                + "        long elapsed = System.nanoTime() - start;\n"
                + "        if (elapsed < 105_000_000L) {\n"
                + "            // tight <10% nanoTime deadline comparison\n"
                + "        }\n"
                + "        Duration d = Duration.ofNanos(elapsed);\n"
                + "        if (d.compareTo(Duration.ofNanos(104_000_000L)) < 0) {\n"
                + "            // tight <10% Duration.compareTo comparison\n"
                + "        }\n"
                + "        long m1 = new File(p.toString()).lastModified();\n"
                + "        long m2 = Files.getLastModifiedTime(p).toMillis();\n"
                + "        if (m1 <= 0L || m2 <= 0L) throw new AssertionError(\"Expected positive mtime\");\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Map.of("timing/FragileAndMtimeTarget.java", src));

        try (TransformingDirClassLoader loader = new TransformingDirClassLoader(
                classesDir, DeterministicToolsAndWarmWorkerAgentTest.class.getClassLoader(), false, "full")) {
            Class<?> target = Class.forName("timing.FragileAndMtimeTarget", true, loader);

            Path runDir = dir.resolve("timing-run");
            SessionConfig cfg = new SessionConfig();
            cfg.runDir = runDir;
            cfg.seed = 1L;
            cfg.detectFragileAsserts = true;

            SessionResult res = runWithTccL(cfg, loader, () ->
                    invokeStatic(target, "checkTightNanoAndDuration", new Class<?>[]{Path.class}, probeFile));
            assertEquals("pass", res.status, "Timing warnings should not fail session: "
                    + (res.failure != null ? res.failure.message : ""));

            List<CanonicalEvent> fragileEvs = readEventsByOp(runDir, "diag.fragile_assert");
            assertEquals(2, fragileEvs.size(),
                    "Expected 2 diag.fragile_assert warnings (LCMP + Duration.compareTo): " + fragileEvs);

            List<CanonicalEvent> mtimeEvs = readEventsByOp(runDir, "diag.mtime_drift");
            assertEquals(2, mtimeEvs.size(),
                    "Expected 2 diag.mtime_drift warnings (File.lastModified + Files.getLastModifiedTime): " + mtimeEvs);
        }
    }

    // -------------------------------------------------------------------------
    // 9. Multi-JDK Agent Smoke Test (jdk-17, openjdk-21, openjdk latest)
    // -------------------------------------------------------------------------

    @Test
    void multiJdkAgentSmokeTest(@TempDir Path dir) throws Exception {
        Path classesDir = dir.resolve("smoke-classes");
        String src = ""
                + "package smoke;\n"
                + "import java.io.IOException;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.invoke.VarHandle;\n"
                + "import java.lang.ref.Cleaner;\n"
                + "import java.net.ServerSocket;\n"
                + "import java.util.*;\n"
                + "import java.util.concurrent.CountDownLatch;\n"
                + "public class MultiJdkSmokeTarget {\n"
                + "    private volatile int counter;\n"
                + "    private static final VarHandle VH;\n"
                + "    static {\n"
                + "        try {\n"
                + "            VH = MethodHandles.lookup().findVarHandle(MultiJdkSmokeTarget.class, \"counter\", int.class);\n"
                + "        } catch (ReflectiveOperationException e) {\n"
                + "            throw new ExceptionInInitializerError(e);\n"
                + "        }\n"
                + "    }\n"
                + "    public static void main(String[] args) throws Exception {\n"
                + "        MethodHandles.Lookup refl = (MethodHandles.Lookup) MethodHandles.class.getMethod(\"lookup\").invoke(null);\n"
                + "        if (refl.lookupClass() != MultiJdkSmokeTarget.class) {\n"
                + "            throw new AssertionError(\"Reflective lookup mismatch: \" + refl.lookupClass());\n"
                + "        }\n"
                + "        MultiJdkSmokeTarget t = new MultiJdkSmokeTarget();\n"
                + "        VH.setRelease(t, 7);\n"
                + "        int val = (int) VH.getAcquire(t);\n"
                + "        if (val != 7) throw new AssertionError(\"VarHandle mismatch: \" + val);\n"
                + "        Map<String, Integer> immMap = Map.of(\"a\", 1, \"b\", 2, \"c\", 3);\n"
                + "        Set<String> immSet = Set.of(\"x\", \"y\", \"z\");\n"
                + "        Map<String, Integer> hashMap = new HashMap<>(immMap);\n"
                + "        int sum = 0;\n"
                + "        for (Map.Entry<String, Integer> e : hashMap.entrySet()) sum += e.getValue();\n"
                + "        if (sum != 6 || immSet.size() != 3) throw new AssertionError(\"Collection mismatch\");\n"
                + "        Cleaner cleaner = Cleaner.create();\n"
                + "        CountDownLatch cleaned = new CountDownLatch(1);\n"
                + "        cleaner.register(new Object(), cleaned::countDown).clean();\n"
                + "        cleaned.await();\n"
                + "        try (ServerSocket sock = new ServerSocket(0)) {\n"
                + "            if (sock.getLocalPort() <= 0) throw new AssertionError(\"Invalid port\");\n"
                + "        }\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Map.of("smoke/MultiJdkSmokeTarget.java", src));

        boolean[] isShadow = new boolean[1];
        Path agentJar = resolveAgentJar(dir, isShadow);
        String cp = buildSubprocessClasspath(classesDir, isShadow[0], false);

        Map<Integer, Path> jdksByMajor = discoverAvailableJdksAtLeast11();
        List<Path> installedJdks = new ArrayList<>(jdksByMajor.values());
        assertFalse(installedJdks.isEmpty(), "Expected at least one installed JDK >= 11");

        for (int i = 0; i < installedJdks.size(); i++) {
            Path javaBin = installedJdks.get(i);
            Path runDir = dir.resolve("jdk-run-" + i);
            Files.createDirectories(runDir);
            Path cfgFile = dir.resolve("jdk-cfg-" + i + ".json");
            String cfgJson = "{"
                    + "\"runId\":\"jdk-" + i + "\","
                    + "\"runDir\":\"" + escapeJson(runDir.toAbsolutePath().toString()) + "\","
                    + "\"mode\":\"run\","
                    + "\"strategy\":\"pct\","
                    + "\"seed\":1,"
                    + "\"target\":\"smoke.MultiJdkSmokeTarget\","
                    + "\"targetKind\":\"main\""
                    + "}";
            Files.writeString(cfgFile, cfgJson, StandardCharsets.UTF_8);

            ProcessBuilder pb = new ProcessBuilder(
                    javaBin.toString(),
                    "-XX:+UseSerialGC",
                    "-XX:-UsePerfData",
                    "-javaagent:" + agentJar.toAbsolutePath(),
                    "-cp", cp,
                    "dev.rewind.agent.RewindRunner",
                    "--collection-shuffle",
                    "--detect-port-leaks",
                    "--config", cfgFile.toAbsolutePath().toString()
            );
            pb.redirectErrorStream(true);
            pb.environment().put("REWIND_HOME", dir.resolve("jdk-home-" + i).toAbsolutePath().toString());
            Process proc = pb.start();
            String output;
            try (InputStream is = proc.getInputStream()) {
                output = new String(is.readAllBytes(), StandardCharsets.UTF_8);
            }
            int code = proc.waitFor();
            assertEquals(0, code, "JDK " + javaBin + " failed (exit=" + code + "):\n" + output);
            assertFalse(output.contains("InaccessibleObjectException"),
                    "InaccessibleObjectException on " + javaBin + ":\n" + output);
            assertFalse(output.contains("UnsupportedClassVersionError"),
                    "UnsupportedClassVersionError on " + javaBin + ":\n" + output);

            Path resultPath = runDir.resolve(".worker_result.json");
            assertTrue(Files.isRegularFile(resultPath), "Missing .worker_result.json for " + javaBin);
            Map<String, Object> parsed = RewindRunner.parseFlatJsonObject(
                    Files.readString(resultPath, StandardCharsets.UTF_8));
            assertEquals("pass", parsed.get("status"), "Non-pass status on " + javaBin + ": " + parsed);
            assertEquals(Boolean.TRUE, parsed.get("targetReached"));
            assertEquals("smoke.MultiJdkSmokeTarget", parsed.get("targetName"));
            assertEquals(0L, ((Number) parsed.get("exitCode")).longValue());
            assertTrue(((Number) parsed.get("eventCount")).longValue() > 0L);
        }
    }

    private static Map<Integer, Path> discoverAvailableJdksAtLeast11() {
        Set<Path> candidates = new LinkedHashSet<>();
        String currentJavaHome = System.getProperty("java.home");
        if (currentJavaHome != null && !currentJavaHome.isBlank()) {
            candidates.add(Path.of(currentJavaHome, "bin", "java"));
        }
        candidates.add(Path.of("/Library/Java/JavaVirtualMachines/jdk-17.0.5.jdk/Contents/Home/bin/java"));
        candidates.add(Path.of("/Library/Java/JavaVirtualMachines/openjdk-21.jdk/Contents/Home/bin/java"));
        candidates.add(Path.of("/Library/Java/JavaVirtualMachines/openjdk.jdk/Contents/Home/bin/java"));

        Path jvmDir = Path.of("/Library/Java/JavaVirtualMachines");
        if (Files.isDirectory(jvmDir)) {
            try (Stream<Path> s = Files.list(jvmDir)) {
                for (Path p : s.sorted().toList()) {
                    candidates.add(p.resolve("Contents/Home/bin/java"));
                }
            } catch (IOException ignored) {
            }
        }
        String userHome = System.getProperty("user.home");
        if (userHome != null && !userHome.isBlank()) {
            Path gradleJdks = Path.of(userHome, ".gradle", "jdks");
            if (Files.isDirectory(gradleJdks)) {
                try (Stream<Path> s = Files.list(gradleJdks)) {
                    for (Path p : s.filter(Files::isDirectory).sorted().toList()) {
                        candidates.add(p.resolve("Contents/Home/bin/java"));
                        candidates.add(p.resolve("bin/java"));
                        try (Stream<Path> sub = Files.list(p)) {
                            for (Path child : sub.filter(Files::isDirectory).sorted().toList()) {
                                candidates.add(child.resolve("Contents/Home/bin/java"));
                                candidates.add(child.resolve("bin/java"));
                            }
                        } catch (IOException ignored) {
                        }
                    }
                } catch (IOException ignored) {
                }
            }
        }

        Map<Integer, Path> byMajor = new TreeMap<>();
        for (Path javaBin : candidates) {
            if (!Files.isExecutable(javaBin)) {
                continue;
            }
            int major = probeJavaMajor(javaBin);
            if (major >= 11 && !byMajor.containsKey(major)) {
                byMajor.put(major, javaBin);
            }
        }
        return byMajor;
    }

    private static int probeJavaMajor(Path javaBin) {
        try {
            ProcessBuilder pb = new ProcessBuilder(javaBin.toAbsolutePath().toString(), "-version");
            pb.redirectErrorStream(true);
            Process proc = pb.start();
            String output;
            try (InputStream is = proc.getInputStream()) {
                output = new String(is.readAllBytes(), StandardCharsets.UTF_8);
            }
            if (!proc.waitFor(15, TimeUnit.SECONDS) || proc.exitValue() != 0) {
                proc.destroyForcibly();
                return -1;
            }
            for (String line : output.split("\\R")) {
                int q1 = line.indexOf('"');
                int q2 = q1 >= 0 ? line.indexOf('"', q1 + 1) : -1;
                if (q1 >= 0 && q2 > q1) {
                    String ver = line.substring(q1 + 1, q2);
                    if (ver.startsWith("1.")) {
                        ver = ver.substring(2);
                    }
                    int dot = ver.indexOf('.');
                    int dash = ver.indexOf('-');
                    int plus = ver.indexOf('+');
                    int end = ver.length();
                    if (dot >= 0) end = Math.min(end, dot);
                    if (dash >= 0) end = Math.min(end, dash);
                    if (plus >= 0) end = Math.min(end, plus);
                    return Integer.parseInt(ver.substring(0, end));
                }
            }
        } catch (Throwable ignored) {
        }
        return -1;
    }

    // -------------------------------------------------------------------------
    // 10. Static Mutation Lambda / Identity-Hash Normalization Across Processes
    // -------------------------------------------------------------------------

    @Test
    void staticMutationNormalizesLambdaIdentityHashesDeterministicallyAcrossProcesses(@TempDir Path dir)
            throws Exception {
        assertEquals(
                "Polluter -> Foo.cb (null -> Foo$$Lambda@<id>)",
                RewindStaticMutationTracker.normalizeMutationDetail(
                        "Polluter -> Foo.cb (null -> Foo$$Lambda$42/0x0000000800c01000@62628e78)"));
        assertEquals(
                "Polluter -> Foo.cb (Foo$$Lambda@<id> -> Foo$$Lambda@<id>)",
                RewindStaticMutationTracker.normalizeMutationDetail(
                        "Polluter -> Foo.cb (Foo$$Lambda/0x00007f8a12345678@1a2b3c4d -> "
                                + "Foo$$Lambda/0x00007f8a12349999@deadbeef)"));

        Path classesDir = dir.resolve("statmut-lambda-classes");
        String holderSrc = ""
                + "package statmutlambda;\n"
                + "public class CallbackHolder {\n"
                + "    public static Runnable CALLBACK = null;\n"
                + "    static {\n"
                + "        CALLBACK = null;\n"
                + "    }\n"
                + "}\n";
        String testSrc = ""
                + "package statmutlambda;\n"
                + "import org.junit.jupiter.api.Test;\n"
                + "public class LambdaPolluterTest {\n"
                + "    @Test\n"
                + "    public void assignsLambda() {\n"
                + "        CallbackHolder.CALLBACK = () -> {};\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Map.of(
                "statmutlambda/CallbackHolder.java", holderSrc,
                "statmutlambda/LambdaPolluterTest.java", testSrc
        ));

        boolean[] isShadow = new boolean[1];
        Path agentJar = resolveAgentJar(dir, isShadow);
        String cp = buildSubprocessClasspath(classesDir, isShadow[0], true);
        String javaExe = Path.of(System.getProperty("java.home"), "bin", "java").toString();

        Pattern rawHexId = Pattern.compile("@[0-9a-fA-F]+");
        String[] details = new String[2];
        String[] failureMsgs = new String[2];
        String[] eventHashes = new String[2];

        for (int p = 0; p < 2; p++) {
            Path runDir = dir.resolve("sm-lambda-run-" + p);
            Files.createDirectories(runDir);
            Path cfgFile = dir.resolve("sm-lambda-cfg-" + p + ".json");
            String cfgJson = "{"
                    + "\"runId\":\"sm-lambda-" + p + "\","
                    + "\"runDir\":\"" + escapeJson(runDir.toAbsolutePath().toString()) + "\","
                    + "\"mode\":\"run\","
                    + "\"strategy\":\"pct\","
                    + "\"seed\":1,"
                    + "\"target\":\"statmutlambda.LambdaPolluterTest\","
                    + "\"targetKind\":\"junit\""
                    + "}";
            Files.writeString(cfgFile, cfgJson, StandardCharsets.UTF_8);

            ProcessBuilder pb = new ProcessBuilder(
                    javaExe,
                    "-XX:+UseSerialGC",
                    "-XX:-UsePerfData",
                    "-javaagent:" + agentJar.toAbsolutePath(),
                    "-cp", cp,
                    "dev.rewind.agent.RewindRunner",
                    "--check-static-mutation",
                    "--config", cfgFile.toAbsolutePath().toString()
            );
            pb.redirectErrorStream(true);
            pb.environment().put("REWIND_HOME", dir.resolve("sm-lambda-home-" + p).toAbsolutePath().toString());
            Process proc = pb.start();
            String out;
            try (InputStream is = proc.getInputStream()) {
                out = new String(is.readAllBytes(), StandardCharsets.UTF_8);
            }
            int exit = proc.waitFor();
            assertNotEquals(0, exit, "Process " + p + " should fail static mutation check:\n" + out);

            Map<String, Object> result = RewindRunner.parseJsonObject(
                    Files.readString(runDir.resolve(".worker_result.json"), StandardCharsets.UTF_8));
            assertEquals("fail", result.get("status"));
            @SuppressWarnings("unchecked")
            Map<String, Object> failure = (Map<String, Object>) result.get("failure");
            assertNotNull(failure, "Expected failure info for process " + p);
            assertEquals("static_mutation", failure.get("kind"));

            String failureMsg = String.valueOf(failure.get("message"));
            assertFalse(rawHexId.matcher(failureMsg).find(),
                    "Raw identity hash leaked into failure.message: " + failureMsg);
            assertTrue(failureMsg.contains("CallbackHolder.CALLBACK"), failureMsg);
            assertTrue(failureMsg.contains("$$Lambda@<id>"), failureMsg);

            List<CanonicalEvent> mutEvents = readEventsByOp(runDir, "diag.static_mutation");
            assertEquals(1, mutEvents.size(), "Expected 1 diag.static_mutation event: " + mutEvents);
            String detail = mutEvents.get(0).detail;
            assertFalse(rawHexId.matcher(detail).find(),
                    "Raw identity hash leaked into diag.static_mutation detail: " + detail);
            assertTrue(detail.contains("CallbackHolder.CALLBACK"), detail);
            assertTrue(detail.contains("$$Lambda@<id>"), detail);

            details[p] = detail;
            failureMsgs[p] = failureMsg;
            eventHashes[p] = String.valueOf(result.get("eventHash"));
            assertFalse(eventHashes[p].isBlank());
        }

        assertEquals(details[0], details[1], "diag.static_mutation detail must be bit-identical across processes");
        assertEquals(failureMsgs[0], failureMsgs[1], "failure.message must be bit-identical across processes");
        assertEquals(eventHashes[0], eventHashes[1], "eventHash must be bit-identical across processes");
    }

    // -------------------------------------------------------------------------
    // 11. Warm Worker FORK + REPLAY + Full Session State Reset Parity
    // -------------------------------------------------------------------------

    @Test
    @SuppressWarnings("unchecked")
    void warmWorkerSupportsForkAndReplayAndResetsSessionStateCleanly(@TempDir Path dir) throws Exception {
        Path classesDir = dir.resolve("warm-fork-classes");
        String src = ""
                + "package warmfork;\n"
                + "import java.net.ServerSocket;\n"
                + "import java.util.concurrent.CompletableFuture;\n"
                + "import java.util.concurrent.ConcurrentHashMap;\n"
                + "public class WarmForkRaceTarget {\n"
                + "    public static volatile int sharedCounter = 0;\n"
                + "    public static volatile boolean tornObserved = false;\n"
                + "    public static final Object LOCK = new Object();\n"
                + "    public static void main(String[] args) throws Exception {\n"
                + "        ConcurrentHashMap<String, Integer> map = new ConcurrentHashMap<>();\n"
                + "        map.put(\"a\", 1);\n"
                + "        map.put(\"b\", 2);\n"
                + "        map.put(\"c\", 3);\n"
                + "        int[] mapSum = new int[1];\n"
                + "        map.forEach((k, v) -> mapSum[0] += v);\n"
                + "        if (mapSum[0] != 6) {\n"
                + "            throw new AssertionError(\"ConcurrentHashMap sum mismatch: \" + mapSum[0]);\n"
                + "        }\n"
                + "        CompletableFuture<Integer> asyncVal = CompletableFuture.supplyAsync(() -> {\n"
                + "            Thread.yield();\n"
                + "            return 10;\n"
                + "        });\n"
                + "        try (ServerSocket sock = new ServerSocket(0)) {\n"
                + "            if (sock.getLocalPort() <= 0) {\n"
                + "                throw new AssertionError(\"Invalid port: \" + sock.getLocalPort());\n"
                + "            }\n"
                + "        }\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            int cur = sharedCounter;\n"
                + "            Thread.yield();\n"
                + "            sharedCounter = cur + 1;\n"
                + "            int check = sharedCounter;\n"
                + "            if (check != cur + 1) {\n"
                + "                tornObserved = true;\n"
                + "            }\n"
                + "            synchronized (LOCK) {\n"
                + "                map.put(\"t1\", check);\n"
                + "            }\n"
                + "        }, \"fork-t1\");\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            int cur = sharedCounter;\n"
                + "            Thread.yield();\n"
                + "            sharedCounter = cur + 1;\n"
                + "            int check = sharedCounter;\n"
                + "            if (check != cur + 1) {\n"
                + "                tornObserved = true;\n"
                + "            }\n"
                + "            synchronized (LOCK) {\n"
                + "                map.put(\"t2\", check);\n"
                + "            }\n"
                + "        }, \"fork-t2\");\n"
                + "        t1.start();\n"
                + "        t2.start();\n"
                + "        t1.join();\n"
                + "        t2.join();\n"
                + "        int total = asyncVal.get() + sharedCounter;\n"
                + "        if (total != 12 || tornObserved) {\n"
                + "            throw new AssertionError(\"Race detected: sharedCounter=\" + sharedCounter\n"
                + "                    + \" tornObserved=\" + tornObserved);\n"
                + "        }\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Map.of("warmfork/WarmForkRaceTarget.java", src));

        boolean[] isShadow = new boolean[1];
        Path agentJar = resolveAgentJar(dir, isShadow);
        String cp = buildSubprocessClasspath(classesDir, isShadow[0], false);
        String javaExe = Path.of(System.getProperty("java.home"), "bin", "java").toString();
        Path warmHome = dir.resolve("warm-fork-home");

        ProcessBuilder serverPb = new ProcessBuilder(
                javaExe,
                "-XX:+UseSerialGC",
                "-XX:-UsePerfData",
                "-javaagent:" + agentJar.toAbsolutePath(),
                "-cp", cp,
                "dev.rewind.agent.RewindRunner",
                "--server"
        );
        serverPb.redirectError(dir.resolve("warm-fork-server.stderr.log").toFile());
        serverPb.environment().put("REWIND_HOME", warmHome.toAbsolutePath().toString());
        Process serverProc = serverPb.start();

        long failingSeed = -1L;
        Path failRunDir = null;
        String failEventHash = null;
        long failSteps = -1L;
        Path parentSchedulePath;

        long forkFromStep;
        long forcedStep;
        int forcedTid;
        long turboPrefixUntilStep;

        Map<String, Object> warmReplayInner;
        Map<String, Object> warmForkInner;
        Map<String, Object> warmResetRunInner;
        String replayCfgJson;
        String forkCfgJson;
        String resetRunCfgJson;

        try {
            try (BufferedWriter stdin = new BufferedWriter(
                    new OutputStreamWriter(serverProc.getOutputStream(), StandardCharsets.UTF_8));
                 BufferedReader stdout = new BufferedReader(
                         new InputStreamReader(serverProc.getInputStream(), StandardCharsets.UTF_8))) {

            stdin.write("{\"op\":\"ping\"}\n");
            stdin.flush();
            Map<String, Object> pong = RewindRunner.parseFlatJsonObject(assertNonNullLine(stdout.readLine(), "pong"));
            assertEquals("pong", pong.get("op"));
            assertEquals(Boolean.TRUE, pong.get("ok"));

            // 1) mode="run" -> find a failing seed producing schedule.bin + branch_points.json
            for (long seed = 1L; seed <= 16L; seed++) {
                Path runDir = dir.resolve("wf-run-" + seed);
                Files.createDirectories(runDir);
                String runCfg = "{"
                        + "\"runId\":\"wf-run-" + seed + "\","
                        + "\"runDir\":\"" + escapeJson(runDir.toAbsolutePath().toString()) + "\","
                        + "\"mode\":\"run\","
                        + "\"strategy\":\"random\","
                        + "\"seed\":" + seed + ","
                        + "\"maxSteps\":10000,"
                        + "\"collectionShuffle\":true,"
                        + "\"recordBranchPoints\":true,"
                        + "\"portIsolation\":true,"
                        + "\"portRangeStart\":20000,"
                        + "\"portRangeEnd\":20999,"
                        + "\"target\":\"warmfork.WarmForkRaceTarget\","
                        + "\"targetKind\":\"main\""
                        + "}";
                stdin.write("{\"op\":\"run\",\"config\":" + runCfg + ",\"env\":{}}\n");
                stdin.flush();
                Map<String, Object> resp = RewindRunner.parseJsonObject(
                        readRpcMessage(stdout, "wf-run-" + seed));
                assertEquals("result", resp.get("op"));
                assertEquals(Boolean.TRUE, resp.get("ok"));
                Map<String, Object> inner = (Map<String, Object>) resp.get("result");
                if ("fail".equals(inner.get("status"))) {
                    failingSeed = seed;
                    failRunDir = runDir;
                    failEventHash = String.valueOf(inner.get("eventHash"));
                    failSteps = ((Number) inner.get("steps")).longValue();
                    break;
                }
            }
            assertTrue(failingSeed > 0L && failRunDir != null,
                    "Expected failing interleaving within seeds 1..16");
            parentSchedulePath = failRunDir.resolve("schedule.bin");
            assertTrue(Files.isRegularFile(parentSchedulePath), "Missing schedule.bin in " + failRunDir);
            Path bpFile = failRunDir.resolve("branch_points.json");
            assertTrue(Files.isRegularFile(bpFile), "Missing branch_points.json in " + failRunDir);

            Map<String, Object> bpJson = RewindRunner.parseJsonObject(
                    Files.readString(bpFile, StandardCharsets.UTF_8));
            List<Object> branchPoints = (List<Object>) bpJson.get("branchPoints");
            assertNotNull(branchPoints);
            assertFalse(branchPoints.isEmpty(), "Expected recorded branch points");

            Map<String, Object> chosenBp = null;
            int altTid = -1;
            for (Object item : branchPoints) {
                Map<String, Object> bp = (Map<String, Object>) item;
                long stepVal = ((Number) bp.get("step")).longValue();
                int chosenTid = ((Number) bp.get("chosenTid")).intValue();
                List<Object> alts = (List<Object>) bp.get("alternatives");
                if (alts != null && alts.size() >= 2 && stepVal >= 2L) {
                    for (Object a : alts) {
                        int cand = ((Number) a).intValue();
                        if (cand != chosenTid) {
                            chosenBp = bp;
                            altTid = cand;
                            break;
                        }
                    }
                    if (chosenBp != null) {
                        break;
                    }
                }
            }
            assertNotNull(chosenBp, "Expected a multi-alternative branch point at step >= 2");
            long bpStep = ((Number) chosenBp.get("step")).longValue();
            forkFromStep = Math.max(0L, bpStep - 1L);
            forcedStep = bpStep;
            forcedTid = altTid;
            turboPrefixUntilStep = Math.max(0L, bpStep - 2L);

            // 2) mode="replay" (parentSchedulePath, passFast=true)
            Path warmReplayDir = dir.resolve("wf-warm-replay");
            Files.createDirectories(warmReplayDir);
            replayCfgJson = "{"
                    + "\"runId\":\"wf-replay\","
                    + "\"runDir\":\"" + escapeJson(warmReplayDir.toAbsolutePath().toString()) + "\","
                    + "\"mode\":\"replay\","
                    + "\"strategy\":\"random\","
                    + "\"seed\":" + failingSeed + ","
                    + "\"maxSteps\":10000,"
                    + "\"parentSchedulePath\":\"" + escapeJson(parentSchedulePath.toAbsolutePath().toString()) + "\","
                    + "\"passFast\":true,"
                    + "\"collectionShuffle\":true,"
                    + "\"portIsolation\":true,"
                    + "\"portRangeStart\":20000,"
                    + "\"portRangeEnd\":20999,"
                    + "\"target\":\"warmfork.WarmForkRaceTarget\","
                    + "\"targetKind\":\"main\""
                    + "}";
            stdin.write("{\"op\":\"run\",\"config\":" + replayCfgJson + ",\"env\":{}}\n");
            stdin.flush();
            Map<String, Object> replayResp = RewindRunner.parseJsonObject(
                    readRpcMessage(stdout, "wf-warm-replay"));
            assertEquals("result", replayResp.get("op"));
            assertEquals(Boolean.TRUE, replayResp.get("ok"));
            warmReplayInner = (Map<String, Object>) replayResp.get("result");
            assertEquals("fail", warmReplayInner.get("status"));
            assertEquals(failSteps, ((Number) warmReplayInner.get("steps")).longValue());
            assertEquals(failEventHash, String.valueOf(warmReplayInner.get("eventHash")));

            // 3) mode="fork" (parentSchedulePath, forkFromStep, forcedStep, forcedTid, forcedHoldSteps=3, turboPrefixUntilStep)
            Path warmForkDir = dir.resolve("wf-warm-fork");
            Files.createDirectories(warmForkDir);
            forkCfgJson = "{"
                    + "\"runId\":\"wf-fork\","
                    + "\"runDir\":\"" + escapeJson(warmForkDir.toAbsolutePath().toString()) + "\","
                    + "\"mode\":\"fork\","
                    + "\"strategy\":\"random\","
                    + "\"seed\":" + (failingSeed + 100L) + ","
                    + "\"maxSteps\":10000,"
                    + "\"parentSchedulePath\":\"" + escapeJson(parentSchedulePath.toAbsolutePath().toString()) + "\","
                    + "\"forkFromStep\":" + forkFromStep + ","
                    + "\"forcedStep\":" + forcedStep + ","
                    + "\"forcedTid\":" + forcedTid + ","
                    + "\"forcedHoldSteps\":3,"
                    + "\"turboPrefixUntilStep\":" + turboPrefixUntilStep + ","
                    + "\"collectionShuffle\":true,"
                    + "\"portIsolation\":true,"
                    + "\"portRangeStart\":20000,"
                    + "\"portRangeEnd\":20999,"
                    + "\"target\":\"warmfork.WarmForkRaceTarget\","
                    + "\"targetKind\":\"main\""
                    + "}";
            stdin.write("{\"op\":\"run\",\"config\":" + forkCfgJson + ",\"env\":{}}\n");
            stdin.flush();
            Map<String, Object> forkResp = RewindRunner.parseJsonObject(
                    readRpcMessage(stdout, "wf-warm-fork"));
            assertEquals("result", forkResp.get("op"));
            assertEquals(Boolean.TRUE, forkResp.get("ok"));
            warmForkInner = (Map<String, Object>) forkResp.get("result");
            assertNotEquals("divergence", warmForkInner.get("status"),
                    "Warm fork diverged: " + warmForkInner);

            // 4) Subsequent mode="run" with a different seed -> clean reset of all boundaries/scheduler
            Path warmResetDir = dir.resolve("wf-warm-reset-run");
            Files.createDirectories(warmResetDir);
            resetRunCfgJson = "{"
                    + "\"runId\":\"wf-reset\","
                    + "\"runDir\":\"" + escapeJson(warmResetDir.toAbsolutePath().toString()) + "\","
                    + "\"mode\":\"run\","
                    + "\"strategy\":\"random\","
                    + "\"seed\":" + (failingSeed + 200L) + ","
                    + "\"maxSteps\":10000,"
                    + "\"collectionShuffle\":true,"
                    + "\"portIsolation\":true,"
                    + "\"portRangeStart\":20000,"
                    + "\"portRangeEnd\":20999,"
                    + "\"target\":\"warmfork.WarmForkRaceTarget\","
                    + "\"targetKind\":\"main\""
                    + "}";
            stdin.write("{\"op\":\"run\",\"config\":" + resetRunCfgJson + ",\"env\":{}}\n");
            stdin.flush();
            Map<String, Object> resetResp = RewindRunner.parseJsonObject(
                    readRpcMessage(stdout, "wf-warm-reset-run"));
            assertEquals("result", resetResp.get("op"));
            assertEquals(Boolean.TRUE, resetResp.get("ok"));
            warmResetRunInner = (Map<String, Object>) resetResp.get("result");
            for (CanonicalEvent ev : EventLog.readAll(warmResetDir.resolve("events.jsonl"))) {
                assertNotEquals(EventKind.UNMANAGED, ev.kind, "Unexpected unmanaged event: " + ev.detail);
            }

            stdin.write("{\"op\":\"shutdown\"}\n");
            stdin.flush();
            Map<String, Object> shut = RewindRunner.parseFlatJsonObject(
                    assertNonNullLine(stdout.readLine(), "shutdown"));
            assertEquals("shutdown", shut.get("op"));
            assertEquals(Boolean.TRUE, shut.get("ok"));
        }
            assertTrue(serverProc.waitFor(15, TimeUnit.SECONDS), "Warm worker did not exit cleanly");
            assertEquals(0, serverProc.exitValue());
        } finally {
            if (serverProc.isAlive()) {
                serverProc.destroyForcibly();
            }
        }

        // Cold RewindRunner parity checks for replay, fork, and subsequent run
        Path coldReplayDir = dir.resolve("wf-cold-replay");
        Files.createDirectories(coldReplayDir);
        Map<String, Object> coldReplay = runColdRunnerConfig(
                javaExe, agentJar, cp, warmHome,
                dir.resolve("wf-cold-replay.json"),
                replayCfgJson.replace(
                        escapeJson(dir.resolve("wf-warm-replay").toAbsolutePath().toString()),
                        escapeJson(coldReplayDir.toAbsolutePath().toString())),
                coldReplayDir, false);
        assertEquals(warmReplayInner.get("status"), coldReplay.get("status"));
        assertEquals(((Number) warmReplayInner.get("steps")).longValue(),
                ((Number) coldReplay.get("steps")).longValue());
        assertEquals(String.valueOf(warmReplayInner.get("eventHash")),
                String.valueOf(coldReplay.get("eventHash")));

        Path coldForkDir = dir.resolve("wf-cold-fork");
        Files.createDirectories(coldForkDir);
        Map<String, Object> coldFork = runColdRunnerConfig(
                javaExe, agentJar, cp, warmHome,
                dir.resolve("wf-cold-fork.json"),
                forkCfgJson.replace(
                        escapeJson(dir.resolve("wf-warm-fork").toAbsolutePath().toString()),
                        escapeJson(coldForkDir.toAbsolutePath().toString())),
                coldForkDir, true);
        assertEquals(warmForkInner.get("status"), coldFork.get("status"),
                "Warm vs cold fork status mismatch");
        assertEquals(((Number) warmForkInner.get("steps")).longValue(),
                ((Number) coldFork.get("steps")).longValue(),
                "Warm vs cold fork steps mismatch");
        assertEquals(String.valueOf(warmForkInner.get("eventHash")),
                String.valueOf(coldFork.get("eventHash")),
                "Warm vs cold fork eventHash mismatch");

        Path coldResetDir = dir.resolve("wf-cold-reset-run");
        Files.createDirectories(coldResetDir);
        Map<String, Object> coldReset = runColdRunnerConfig(
                javaExe, agentJar, cp, warmHome,
                dir.resolve("wf-cold-reset.json"),
                resetRunCfgJson.replace(
                        escapeJson(dir.resolve("wf-warm-reset-run").toAbsolutePath().toString()),
                        escapeJson(coldResetDir.toAbsolutePath().toString())),
                coldResetDir, true);
        assertEquals(warmResetRunInner.get("status"), coldReset.get("status"),
                "Warm vs cold reset run status mismatch");
        assertEquals(((Number) warmResetRunInner.get("steps")).longValue(),
                ((Number) coldReset.get("steps")).longValue(),
                "Warm vs cold reset run steps mismatch");
        assertEquals(String.valueOf(warmResetRunInner.get("eventHash")),
                String.valueOf(coldReset.get("eventHash")),
                "Warm vs cold reset run eventHash mismatch (possible leaked boundary state)");
    }

    private static Map<String, Object> runColdRunnerConfig(
            String javaExe,
            Path agentJar,
            String cp,
            Path rewindHome,
            Path cfgFile,
            String cfgJson,
            Path runDir,
            boolean allowNonZeroExit,
            String... extraArgs) throws Exception {
        Files.writeString(cfgFile, cfgJson, StandardCharsets.UTF_8);
        List<String> cmd = new ArrayList<>();
        cmd.add(javaExe);
        cmd.add("-XX:+UseSerialGC");
        cmd.add("-XX:-UsePerfData");
        cmd.add("-javaagent:" + agentJar.toAbsolutePath());
        cmd.add("-cp");
        cmd.add(cp);
        cmd.add("dev.rewind.agent.RewindRunner");
        for (String extra : extraArgs) {
            cmd.add(extra);
        }
        cmd.add("--config");
        cmd.add(cfgFile.toAbsolutePath().toString());
        ProcessBuilder pb = new ProcessBuilder(cmd);
        pb.redirectErrorStream(true);
        pb.environment().put("REWIND_HOME", rewindHome.toAbsolutePath().toString());
        Process proc = pb.start();
        String output;
        try (InputStream is = proc.getInputStream()) {
            output = new String(is.readAllBytes(), StandardCharsets.UTF_8);
        }
        int exit = proc.waitFor();
        if (!allowNonZeroExit) {
            assertTrue(exit == 0 || exit == 1, "Unexpected cold RewindRunner exit=" + exit + ":\n" + output);
        }
        Path resPath = runDir.resolve(".worker_result.json");
        assertTrue(Files.isRegularFile(resPath), "Missing .worker_result.json in " + runDir + ":\n" + output);
        return RewindRunner.parseJsonObject(Files.readString(resPath, StandardCharsets.UTF_8));
    }

    // -------------------------------------------------------------------------
    // 12. --shared-fields-only CLI & Warmup Step Reduction E2E
    // -------------------------------------------------------------------------

    @Test
    @SuppressWarnings("unchecked")
    void sharedFieldsOnlyCliAndWarmupReductionE2E(@TempDir Path dir) throws Exception {
        Path classesDir = dir.resolve("shared-fields-classes");
        String src = ""
                + "package fieldred;\n"
                + "public class SharedFieldsOnlyTarget {\n"
                + "    private static int warmupAcc = 0;\n"
                + "    private static final int[] warmupArr = new int[64];\n"
                + "    private static int localB = 1;\n"
                + "    private static int localC = 2;\n"
                + "    private static int localD = 3;\n"
                + "    private static int localE = 4;\n"
                + "    public static int sharedCounter = 0;\n"
                + "    public static void main(String[] args) throws InterruptedException {\n"
                + "        warmupAcc = 0;\n"
                + "        localB = 1;\n"
                + "        localC = 2;\n"
                + "        localD = 3;\n"
                + "        localE = 4;\n"
                + "        sharedCounter = 0;\n"
                + "        Thread tWarm = new Thread(() -> {\n"
                + "            for (int i = 0; i < 10_000; i++) { warmupAcc += warmupArr[i & 63] + localB + localC + localD + localE; }\n"
                + "            if (warmupAcc == -1) {\n"
                + "                throw new AssertionError(\"Impossible warmupAcc\");\n"
                + "            }\n"
                + "        }, \"warmup-loop\");\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            int cur = sharedCounter;\n"
                + "            Thread.yield();\n"
                + "            sharedCounter = cur + 1;\n"
                + "        }, \"race-1\");\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            int cur = sharedCounter;\n"
                + "            Thread.yield();\n"
                + "            sharedCounter = cur + 1;\n"
                + "        }, \"race-2\");\n"
                + "        tWarm.start();\n"
                + "        t1.start();\n"
                + "        t2.start();\n"
                + "        tWarm.join();\n"
                + "        t1.join();\n"
                + "        t2.join();\n"
                + "        if (sharedCounter != 2) {\n"
                + "            throw new AssertionError(\"Shared-field race lost update: sharedCounter=\" + sharedCounter);\n"
                + "        }\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Map.of("fieldred/SharedFieldsOnlyTarget.java", src));

        boolean[] isShadow = new boolean[1];
        Path agentJar = resolveAgentJar(dir, isShadow);
        String cp = buildSubprocessClasspath(classesDir, isShadow[0], false);
        String javaExe = Path.of(System.getProperty("java.home"), "bin", "java").toString();
        Path home = dir.resolve("shared-fields-home");

        // Run seed=1 WITHOUT --shared-fields-only
        Path withoutDir = dir.resolve("sfo-without-1");
        Files.createDirectories(withoutDir);
        String withoutCfg = "{"
                + "\"runId\":\"sfo-without\","
                + "\"runDir\":\"" + escapeJson(withoutDir.toAbsolutePath().toString()) + "\","
                + "\"mode\":\"run\","
                + "\"strategy\":\"random\","
                + "\"seed\":1,"
                + "\"maxSteps\":200000,"
                + "\"target\":\"fieldred.SharedFieldsOnlyTarget\","
                + "\"targetKind\":\"main\""
                + "}";
        Map<String, Object> withoutRes = runColdRunnerConfig(
                javaExe, agentJar, cp, home,
                dir.resolve("sfo-without-cfg.json"), withoutCfg, withoutDir, true);
        long stepsWithout = ((Number) withoutRes.get("steps")).longValue();
        assertTrue(stepsWithout >= 50_000L,
                "Expected >= 50,000 steps without --shared-fields-only, got " + stepsWithout);
        long localFieldEventsWithout = 0L;
        for (CanonicalEvent ev : EventLog.readAll(withoutDir.resolve("events.jsonl"))) {
            if ((ev.kind == EventKind.MEM_READ || ev.kind == EventKind.MEM_WRITE)
                    && (ev.res.endsWith(".warmupAcc")
                    || ev.res.endsWith(".warmupArr")
                    || ev.res.endsWith(".localB")
                    || ev.res.endsWith(".localC")
                    || ev.res.endsWith(".localD")
                    || ev.res.endsWith(".localE"))) {
                localFieldEventsWithout++;
            }
        }
        assertTrue(localFieldEventsWithout >= 50_000L,
                "Expected >= 50,000 thread-local field events without --shared-fields-only, got "
                        + localFieldEventsWithout);

        // Run WITH --shared-fields-only across seeds 1..8: verify huge step reduction & race detection
        long stepsWithSeed1 = -1L;
        long failingSeed = -1L;
        String failingHash = null;
        long failingSteps = -1L;
        for (long seed = 1L; seed <= 8L; seed++) {
            Path withDir = dir.resolve("sfo-with-" + seed);
            Files.createDirectories(withDir);
            String withCfg = "{"
                    + "\"runId\":\"sfo-with-" + seed + "\","
                    + "\"runDir\":\"" + escapeJson(withDir.toAbsolutePath().toString()) + "\","
                    + "\"mode\":\"run\","
                    + "\"strategy\":\"random\","
                    + "\"seed\":" + seed + ","
                    + "\"maxSteps\":200000,"
                    + "\"target\":\"fieldred.SharedFieldsOnlyTarget\","
                    + "\"targetKind\":\"main\""
                    + "}";
            Map<String, Object> withRes = runColdRunnerConfig(
                    javaExe, agentJar, cp, home,
                    dir.resolve("sfo-with-cfg-" + seed + ".json"), withCfg, withDir, true,
                    "--shared-fields-only");
            long stepsWith = ((Number) withRes.get("steps")).longValue();
            if (seed == 1L) {
                stepsWithSeed1 = stepsWith;
            }
            assertTrue(stepsWith < 11_000L,
                    "Expected < 11,000 steps with --shared-fields-only on seed=" + seed + ", got " + stepsWith);
            assertTrue(stepsWith * 4L < stepsWithout,
                    "Expected >4x step reduction: with=" + stepsWith + " vs without=" + stepsWithout);

            boolean sawSharedFieldEvent = false;
            for (CanonicalEvent ev : EventLog.readAll(withDir.resolve("events.jsonl"))) {
                if (ev.kind == EventKind.MEM_READ || ev.kind == EventKind.MEM_WRITE) {
                    assertFalse(ev.res.endsWith(".warmupAcc")
                                    || ev.res.endsWith(".warmupArr")
                                    || ev.res.endsWith(".localB")
                                    || ev.res.endsWith(".localC")
                                    || ev.res.endsWith(".localD")
                                    || ev.res.endsWith(".localE"),
                            "Unexpected thread-local field event under --shared-fields-only: " + ev.res);
                    if (ev.res.endsWith(".sharedCounter")) {
                        sawSharedFieldEvent = true;
                    }
                }
            }
            assertTrue(sawSharedFieldEvent,
                    "Expected sharedCounter MEM_READ/MEM_WRITE events under --shared-fields-only on seed=" + seed);

            if ("fail".equals(withRes.get("status"))) {
                Map<String, Object> failure = (Map<String, Object>) withRes.get("failure");
                assertNotNull(failure);
                assertEquals("assertion", failure.get("kind"));
                assertTrue(String.valueOf(failure.get("message")).contains("Shared-field race lost update"));
                failingSeed = seed;
                failingHash = String.valueOf(withRes.get("eventHash"));
                failingSteps = stepsWith;
                break;
            }
        }
        assertTrue(stepsWithSeed1 > 0L && stepsWithSeed1 * 4L < stepsWithout);
        assertTrue(failingSeed > 0L,
                "Expected --shared-fields-only to still expose shared-field race within seeds 1..8");

        // Re-run the failing seed with --shared-fields-only to verify deterministic replay/hash
        Path repDir = dir.resolve("sfo-with-rep");
        Files.createDirectories(repDir);
        String repCfg = "{"
                + "\"runId\":\"sfo-with-rep\","
                + "\"runDir\":\"" + escapeJson(repDir.toAbsolutePath().toString()) + "\","
                + "\"mode\":\"run\","
                + "\"strategy\":\"random\","
                + "\"seed\":" + failingSeed + ","
                + "\"maxSteps\":200000,"
                + "\"target\":\"fieldred.SharedFieldsOnlyTarget\","
                + "\"targetKind\":\"main\""
                + "}";
        Map<String, Object> repRes = runColdRunnerConfig(
                javaExe, agentJar, cp, home,
                dir.resolve("sfo-with-rep-cfg.json"), repCfg, repDir, true,
                "--shared-fields-only");
        assertEquals("fail", repRes.get("status"));
        assertEquals(failingSteps, ((Number) repRes.get("steps")).longValue());
        assertEquals(failingHash, String.valueOf(repRes.get("eventHash")));
    }
}
