package dev.rewind.agent;

import dev.rewind.junit4.RewindJUnit4Rule;
import dev.rewind.rt.RewindProfileRecorder;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindSyncSketchRecorder;
import dev.rewind.testng.RewindTestNGListener;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;
import org.junit.runner.Description;
import org.junit.runners.model.Statement;
import org.testng.TestNG;

import javax.tools.JavaCompiler;
import javax.tools.StandardJavaFileManager;
import javax.tools.ToolProvider;
import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStreamWriter;
import java.net.URI;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Collections;
import java.util.HashMap;
import java.util.HashSet;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.TimeUnit;
import java.util.jar.Attributes;
import java.util.jar.JarEntry;
import java.util.jar.JarOutputStream;
import java.util.jar.Manifest;
import java.util.stream.Stream;

import static org.junit.jupiter.api.Assertions.*;

/**
 * Tests for Roadmap Track E deliverables E3 (Tier 1 {@code mode=profile})
 * and E4 (Tier 2 {@code mode=profile,tier=tier2} sync-sketch).
 */
public class ProfileRecorderTest {

    private static final class ProcessResult {
        final int exitCode;
        final String output;

        ProcessResult(int exitCode, String output) {
            this.exitCode = exitCode;
            this.output = output;
        }
    }

    @AfterEach
    void cleanUpRecorders() {
        RewindSyncSketchRecorder.resetForTests();
        RewindProfileRecorder.resetForTests();
    }

    private static Path locateLibJar(String exactName) {
        List<Path> dirs = List.of(
                Path.of("build/libs"),
                Path.of("rewind-agent/build/libs"),
                Path.of("java/rewind-agent/build/libs")
        );
        for (Path d : dirs) {
            Path candidate = d.resolve(exactName);
            if (Files.isRegularFile(candidate)) {
                return candidate.toAbsolutePath();
            }
        }
        return null;
    }

    private static Path requireShadowAgentJar() {
        Path jar = locateLibJar("rewind-agent-all.jar");
        assertNotNull(jar, "Expected rewind-agent-all.jar in build/libs");
        return jar;
    }

    private static Path requireJunitJar() {
        Path jar = locateLibJar("rewind-junit.jar");
        assertNotNull(jar, "Expected rewind-junit.jar in build/libs");
        return jar;
    }

    private static String currentJavaExe() {
        return Path.of(System.getProperty("java.home"), "bin", "java").toString();
    }

    private static void compileSources(
            Path classesDir,
            Map<String, String> sources,
            List<String> extraClasspath
    ) throws IOException {
        Files.createDirectories(classesDir);
        Path srcRoot = Files.createTempDirectory(classesDir.getParent(), "src-" + classesDir.getFileName() + "-");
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
            List<String> opts = new ArrayList<>();
            opts.add("--release");
            opts.add("11");
            opts.add("-g");
            if (extraClasspath != null && !extraClasspath.isEmpty()) {
                opts.add("-cp");
                opts.add(String.join(File.pathSeparator, extraClasspath));
            }
            opts.add("-d");
            opts.add(classesDir.toAbsolutePath().toString());
            boolean ok = compiler.getTask(
                    new OutputStreamWriter(errBuf, StandardCharsets.UTF_8), fm, null, opts, null, units
            ).call();
            assertTrue(ok, "Compilation failed:\n" + errBuf.toString(StandardCharsets.UTF_8));
        }
    }

    private static Path buildAgentJar(Path jarPath, Path classesDir, String premainClass) throws IOException {
        Manifest manifest = new Manifest();
        Attributes attrs = manifest.getMainAttributes();
        attrs.put(Attributes.Name.MANIFEST_VERSION, "1.0");
        attrs.put(new Attributes.Name("Premain-Class"), premainClass);
        try (JarOutputStream jos = new JarOutputStream(Files.newOutputStream(jarPath), manifest)) {
            try (Stream<Path> walk = Files.walk(classesDir)) {
                for (Path file : walk.filter(Files::isRegularFile).sorted().toList()) {
                    String entryName = classesDir.relativize(file).toString().replace('\\', '/');
                    jos.putNextEntry(new JarEntry(entryName));
                    jos.write(Files.readAllBytes(file));
                    jos.closeEntry();
                }
            }
        }
        return jarPath;
    }

    private static List<String> findClasspathJars(String... prefixes) {
        List<String> matches = new ArrayList<>();
        String cp = System.getProperty("java.class.path", "");
        for (String entry : cp.split(File.pathSeparator)) {
            if (entry == null || entry.isEmpty()) {
                continue;
            }
            Path p = Path.of(entry);
            if (!Files.isRegularFile(p)) {
                continue;
            }
            String fileName = p.getFileName().toString();
            if (!fileName.endsWith(".jar")) {
                continue;
            }
            String normalizedName = fileName.startsWith("processed_")
                    ? fileName.substring("processed_".length())
                    : fileName;
            for (String prefix : prefixes) {
                if (fileName.startsWith(prefix) || normalizedName.startsWith(prefix)) {
                    matches.add(p.toAbsolutePath().toString());
                    break;
                }
            }
        }
        return matches;
    }

    private static ProcessResult runSubprocess(List<String> cmd, Path workDir, Map<String, String> env)
            throws Exception {
        ProcessBuilder pb = new ProcessBuilder(cmd);
        if (workDir != null) {
            pb.directory(workDir.toFile());
        }
        pb.redirectErrorStream(true);
        Path outFile = Files.createTempFile("rewind-profile-test-", ".log");
        pb.redirectOutput(outFile.toFile());
        if (env != null) {
            pb.environment().putAll(env);
        }
        Process proc = pb.start();
        try {
            boolean finished = proc.waitFor(60, TimeUnit.SECONDS);
            String out = Files.exists(outFile) ? Files.readString(outFile, StandardCharsets.UTF_8) : "";
            if (!finished) {
                proc.destroyForcibly();
                proc.waitFor(5, TimeUnit.SECONDS);
                fail("Subprocess timed out: " + String.join(" ", cmd) + "\nOutput:\n" + out);
            }
            return new ProcessResult(proc.exitValue(), out);
        } finally {
            Files.deleteIfExists(outFile);
        }
    }

    @SuppressWarnings("unchecked")
    private static List<Map<String, Object>> asObjectList(Object obj) {
        assertInstanceOf(List.class, obj);
        List<?> raw = (List<?>) obj;
        List<Map<String, Object>> out = new ArrayList<>(raw.size());
        for (Object item : raw) {
            assertInstanceOf(Map.class, item);
            out.add((Map<String, Object>) item);
        }
        return out;
    }

    @SuppressWarnings("unchecked")
    private static Map<String, Object> asObjectMap(Object obj) {
        assertInstanceOf(Map.class, obj);
        return (Map<String, Object>) obj;
    }

    @Test
    void tier1PassingRunWritesZeroFiles(@TempDir Path tempDir) throws Exception {
        Path shadowJar = requireShadowAgentJar();
        Path appClasses = tempDir.resolve("app-classes");
        Map<String, String> sources = new HashMap<>();
        sources.put("sample/Tier1PassApp.java",
                "package sample;\n"
                        + "public class Tier1PassApp {\n"
                        + "    private static final Object LOCK = new Object();\n"
                        + "    public static void main(String[] args) throws Exception {\n"
                        + "        Thread t = new Thread(() -> {\n"
                        + "            synchronized (LOCK) { System.out.println(\"worker-ok\"); }\n"
                        + "        });\n"
                        + "        t.start();\n"
                        + "        t.join();\n"
                        + "        System.out.println(\"TIER1_PASS_DONE\");\n"
                        + "    }\n"
                        + "}\n");
        compileSources(appClasses, sources, null);

        Path nestedDir = tempDir.resolve("never-created-dir");
        Path eventsOut = nestedDir.resolve("tier1-events.json");

        List<String> cmd = List.of(
                currentJavaExe(),
                "-javaagent:" + shadowJar + "=mode=profile,eventsOut=" + eventsOut.toAbsolutePath(),
                "-cp", appClasses.toAbsolutePath().toString(),
                "sample.Tier1PassApp"
        );
        ProcessResult res = runSubprocess(cmd, tempDir, null);
        assertEquals(0, res.exitCode, "Expected pass exit 0:\n" + res.output);
        assertTrue(res.output.contains("TIER1_PASS_DONE"), res.output);
        assertFalse(Files.exists(eventsOut), "Tier 1 passing run must not write " + eventsOut);
        assertFalse(Files.exists(nestedDir), "Tier 1 passing run must not even create parent dir " + nestedDir);
    }

    @Test
    void tier1FailingRunWritesEventsForUncaughtExceptionAndJUnitTestFailure(@TempDir Path tempDir) throws Exception {
        Path shadowJar = requireShadowAgentJar();
        Path junitJar = requireJunitJar();

        // Part A: Uncaught exception
        Path appClasses = tempDir.resolve("uncaught-classes");
        Map<String, String> uncaughtSources = new HashMap<>();
        uncaughtSources.put("sample/Tier1UncaughtApp.java",
                "package sample;\n"
                        + "public class Tier1UncaughtApp {\n"
                        + "    public static void main(String[] args) {\n"
                        + "        throw new IllegalStateException(\"boom-uncaught\");\n"
                        + "    }\n"
                        + "}\n");
        compileSources(appClasses, uncaughtSources, null);

        Path eventsOut = tempDir.resolve("out/tier1-events.json");
        ProcessResult uncaughtRes = runSubprocess(List.of(
                currentJavaExe(),
                "-javaagent:" + shadowJar + "=mode=profile,eventsOut=" + eventsOut.toAbsolutePath(),
                "-cp", appClasses.toAbsolutePath().toString(),
                "sample.Tier1UncaughtApp"
        ), tempDir, null);
        assertNotEquals(0, uncaughtRes.exitCode);
        assertTrue(uncaughtRes.output.contains("boom-uncaught"),
                "Standard uncaught stderr print must be preserved:\n" + uncaughtRes.output);
        assertTrue(Files.isRegularFile(eventsOut), "Expected tier1-events.json on uncaught failure");

        Map<String, Object> json = RewindRunner.parseJsonObject(Files.readString(eventsOut, StandardCharsets.UTF_8));
        assertEquals("rewind-tier1-events/v1", json.get("schemaVersion"));
        assertEquals(Boolean.FALSE, json.get("jfrEnabled"),
                "Default auto JFR mode must stay lazy/disabled to avoid startup overhead");
        assertNotNull(json.get("createdAt"));
        assertTrue(String.valueOf(json.get("target")).contains("uncaught:"), String.valueOf(json));
        assertTrue(String.valueOf(json.get("failureMessage")).contains("boom-uncaught"), String.valueOf(json));

        List<Map<String, Object>> chain = asObjectList(json.get("exceptionChain"));
        assertFalse(chain.isEmpty());
        assertEquals("java.lang.IllegalStateException", chain.get(0).get("type"));

        Map<String, Object> host = asObjectMap(json.get("host"));
        assertNotNull(host.get("jvmVersion"));
        assertTrue(((Number) host.get("availableProcessors")).intValue() >= 1);
        assertTrue(((Number) host.get("gcCount")).longValue() >= 0L);

        List<Map<String, Object>> events = asObjectList(json.get("events"));
        assertTrue(events.stream().anyMatch(e -> "UNCAUGHT_EXCEPTION".equals(e.get("kind"))),
                "Expected UNCAUGHT_EXCEPTION event in " + events);
        List<Map<String, Object>> sampledThreads = asObjectList(json.get("sampledThreads"));
        assertFalse(sampledThreads.isEmpty(), "Expected captured thread stacks on failure");

        // Part B: Failing JUnit 5 test via RewindProfileTestExecutionListener
        Path junitClasses = tempDir.resolve("junit-classes");
        List<String> junitDeps = findClasspathJars("junit-", "opentest4j", "apiguardian");
        List<String> compileCp = new ArrayList<>(junitDeps);
        compileCp.add(junitJar.toString());

        Map<String, String> junitSources = new HashMap<>();
        junitSources.put("sample/FailingProfileJUnitTest.java",
                "package sample;\n"
                        + "import org.junit.jupiter.api.Assertions;\n"
                        + "import org.junit.jupiter.api.Test;\n"
                        + "public class FailingProfileJUnitTest {\n"
                        + "    @Test\n"
                        + "    void failsDeterministically() {\n"
                        + "        Assertions.fail(\"boom-junit\");\n"
                        + "    }\n"
                        + "}\n");
        junitSources.put("sample/RunJUnitHarness.java",
                "package sample;\n"
                        + "import org.junit.platform.engine.discovery.DiscoverySelectors;\n"
                        + "import org.junit.platform.launcher.Launcher;\n"
                        + "import org.junit.platform.launcher.LauncherDiscoveryRequest;\n"
                        + "import org.junit.platform.launcher.core.LauncherDiscoveryRequestBuilder;\n"
                        + "import org.junit.platform.launcher.core.LauncherFactory;\n"
                        + "import org.junit.platform.launcher.listeners.SummaryGeneratingListener;\n"
                        + "public class RunJUnitHarness {\n"
                        + "    public static void main(String[] args) {\n"
                        + "        LauncherDiscoveryRequest req = LauncherDiscoveryRequestBuilder.request()\n"
                        + "                .selectors(DiscoverySelectors.selectClass(FailingProfileJUnitTest.class))\n"
                        + "                .build();\n"
                        + "        Launcher launcher = LauncherFactory.create();\n"
                        + "        SummaryGeneratingListener summary = new SummaryGeneratingListener();\n"
                        + "        launcher.execute(req, summary);\n"
                        + "        System.out.println(\"FAILED_COUNT=\" + summary.getSummary().getTotalFailureCount());\n"
                        + "        System.exit(summary.getSummary().getTotalFailureCount() > 0 ? 2 : 0);\n"
                        + "    }\n"
                        + "}\n");
        compileSources(junitClasses, junitSources, compileCp);

        List<String> runCp = new ArrayList<>();
        runCp.add(junitClasses.toAbsolutePath().toString());
        runCp.add(junitJar.toAbsolutePath().toString());
        runCp.addAll(junitDeps);

        Path junitEventsOut = tempDir.resolve("out/junit-tier1-events.json");
        ProcessResult junitRes = runSubprocess(List.of(
                currentJavaExe(),
                "-javaagent:" + shadowJar + "=mode=profile,eventsOut=" + junitEventsOut.toAbsolutePath(),
                "-Djunit.jupiter.extensions.autodetection.enabled=true",
                "-cp", String.join(File.pathSeparator, runCp),
                "sample.RunJUnitHarness"
        ), tempDir, null);
        assertEquals(2, junitRes.exitCode, junitRes.output);
        assertFalse(junitRes.output.contains("[rewind] "),
                "Profile mode must not start RewindScheduler:\n" + junitRes.output);
        assertTrue(Files.isRegularFile(junitEventsOut), "Expected JUnit failure tier1-events.json");

        Map<String, Object> junitJson =
                RewindRunner.parseJsonObject(Files.readString(junitEventsOut, StandardCharsets.UTF_8));
        assertEquals("rewind-tier1-events/v1", junitJson.get("schemaVersion"));
        assertTrue(String.valueOf(junitJson.get("target")).contains("FailingProfileJUnitTest"),
                String.valueOf(junitJson));
        assertTrue(String.valueOf(junitJson.get("failureMessage")).contains("boom-junit"),
                String.valueOf(junitJson));
    }

    @Test
    void tier2PassingRunWritesZeroFiles(@TempDir Path tempDir) throws Exception {
        Path shadowJar = requireShadowAgentJar();
        Path appClasses = tempDir.resolve("tier2-pass-classes");
        Map<String, String> sources = new HashMap<>();
        sources.put("sample/Tier2PassApp.java",
                "package sample;\n"
                        + "import java.util.concurrent.*;\n"
                        + "import java.util.concurrent.locks.ReentrantLock;\n"
                        + "import java.util.function.Supplier;\n"
                        + "public class Tier2PassApp {\n"
                        + "    private final Object mon = new Object();\n"
                        + "    private final ReentrantLock lock = new ReentrantLock();\n"
                        + "    synchronized void syncMethod() {}\n"
                        + "    public static void main(String[] args) throws Exception {\n"
                        + "        Tier2PassApp app = new Tier2PassApp();\n"
                        + "        app.syncMethod();\n"
                        + "        synchronized (app.mon) {}\n"
                        + "        app.lock.lock();\n"
                        + "        try {} finally { app.lock.unlock(); }\n"
                        + "        Thread t = new Thread(new Runnable() { public void run() {} });\n"
                        + "        t.start();\n"
                        + "        t.join();\n"
                        + "        ExecutorService pool = Executors.newSingleThreadExecutor();\n"
                        + "        pool.submit(new Runnable() { public void run() {} }).get();\n"
                        + "        pool.shutdown();\n"
                        + "        CompletableFuture<String> cf = CompletableFuture.supplyAsync(new Supplier<String>() {\n"
                        + "            public String get() { return \"ok\"; }\n"
                        + "        });\n"
                        + "        cf.get();\n"
                        + "        System.out.println(\"TIER2_PASS_DONE\");\n"
                        + "    }\n"
                        + "}\n");
        compileSources(appClasses, sources, null);

        Path nestedDir = tempDir.resolve("tier2-never-created");
        Path sketchOut = nestedDir.resolve("tier2-sketch.json");
        ProcessResult res = runSubprocess(List.of(
                currentJavaExe(),
                "-javaagent:" + shadowJar + "=mode=profile,tier=tier2,sketchOut=" + sketchOut.toAbsolutePath(),
                "-cp", appClasses.toAbsolutePath().toString(),
                "sample.Tier2PassApp"
        ), tempDir, null);
        assertEquals(0, res.exitCode, "Expected Tier 2 pass exit 0:\n" + res.output);
        assertTrue(res.output.contains("TIER2_PASS_DONE"), res.output);
        assertFalse(Files.exists(sketchOut), "Tier 2 passing run must not write " + sketchOut);
        assertFalse(Files.exists(nestedDir), "Tier 2 passing run must not create parent dir " + nestedDir);
    }

    @Test
    void tier2FailingRunProducesSyncSketchWithAllKindsAndCrossThreadEdges(@TempDir Path tempDir) throws Exception {
        Path shadowJar = requireShadowAgentJar();
        Path appClasses = tempDir.resolve("tier2-fail-classes");
        Path childClasses = tempDir.resolve("tier2-child-classes");

        Map<String, String> childSources = new HashMap<>();
        childSources.put("childpkg/IsolatedLockWorker.java",
                "package childpkg;\n"
                        + "import java.util.concurrent.locks.ReentrantLock;\n"
                        + "public class IsolatedLockWorker implements Runnable {\n"
                        + "    private final ReentrantLock lock = new ReentrantLock();\n"
                        + "    public void run() {\n"
                        + "        lock.lock();\n"
                        + "        try {}\n"
                        + "        finally { lock.unlock(); }\n"
                        + "    }\n"
                        + "}\n");
        compileSources(childClasses, childSources, null);

        Map<String, String> appSources = new HashMap<>();
        appSources.put("sample/Tier2FailApp.java",
                "package sample;\n"
                        + "import java.net.URL;\n"
                        + "import java.net.URLClassLoader;\n"
                        + "import java.nio.file.Path;\n"
                        + "import java.util.concurrent.*;\n"
                        + "import java.util.concurrent.locks.ReentrantLock;\n"
                        + "import java.util.function.Supplier;\n"
                        + "public class Tier2FailApp {\n"
                        + "    private static final Object MON = new Object();\n"
                        + "    private static final ReentrantLock RLOCK = new ReentrantLock();\n"
                        + "    private synchronized void syncMethod() {}\n"
                        + "    public static void main(String[] args) throws Exception {\n"
                        + "        Tier2FailApp app = new Tier2FailApp();\n"
                        + "        app.syncMethod();\n"
                        + "        synchronized (MON) {\n"
                        + "            RLOCK.lock();\n"
                        + "            RLOCK.unlock();\n"
                        + "        }\n"
                        + "        Thread worker = new Thread(new Runnable() {\n"
                        + "            public void run() {\n"
                        + "                synchronized (MON) {\n"
                        + "                    RLOCK.lock();\n"
                        + "                    try {} finally { RLOCK.unlock(); }\n"
                        + "                }\n"
                        + "            }\n"
                        + "        }, \"child-worker\");\n"
                        + "        worker.start();\n"
                        + "        worker.join();\n"
                        + "\n"
                        + "        ExecutorService pool = Executors.newSingleThreadExecutor();\n"
                        + "        Future<?> fut = pool.submit(new Runnable() {\n"
                        + "            public void run() {\n"
                        + "                synchronized (MON) {}\n"
                        + "            }\n"
                        + "        });\n"
                        + "        fut.get();\n"
                        + "        pool.shutdown();\n"
                        + "        pool.awaitTermination(5, TimeUnit.SECONDS);\n"
                        + "\n"
                        + "        final CompletableFuture<String> manualCf = new CompletableFuture<>();\n"
                        + "        Thread completer = new Thread(new Runnable() {\n"
                        + "            public void run() { manualCf.complete(\"done\"); }\n"
                        + "        }, \"cf-completer\");\n"
                        + "        CompletableFuture<String> asyncCf = CompletableFuture.supplyAsync(new Supplier<String>() {\n"
                        + "            public String get() { return \"async-val\"; }\n"
                        + "        });\n"
                        + "        asyncCf.get();\n"
                        + "        completer.start();\n"
                        + "        completer.join();\n"
                        + "        manualCf.complete(\"done-2\");\n"
                        + "\n"
                        + "        URL childUrl = Path.of(args[0]).toUri().toURL();\n"
                        + "        try (URLClassLoader ucl = new URLClassLoader(new URL[]{childUrl}, ClassLoader.getPlatformClassLoader())) {\n"
                        + "            Runnable r = (Runnable) ucl.loadClass(\"childpkg.IsolatedLockWorker\").getDeclaredConstructor().newInstance();\n"
                        + "            r.run();\n"
                        + "        }\n"
                        + "        throw new RuntimeException(\"tier2-intentional-failure\");\n"
                        + "    }\n"
                        + "}\n");
        compileSources(appClasses, appSources, null);

        Path sketchOut = tempDir.resolve("out/tier2-sketch.json");
        ProcessResult res = runSubprocess(List.of(
                currentJavaExe(),
                "-javaagent:" + shadowJar + "=mode=profile,tier=tier2,sketchOut=" + sketchOut.toAbsolutePath(),
                "-cp", appClasses.toAbsolutePath().toString(),
                "sample.Tier2FailApp",
                childClasses.toAbsolutePath().toString()
        ), tempDir, null);
        assertNotEquals(0, res.exitCode, "Expected non-zero exit on uncaught failure:\n" + res.output);
        assertFalse(res.output.contains("VerifyError"), res.output);
        assertFalse(res.output.contains("NoClassDefFoundError"), res.output);
        assertTrue(Files.isRegularFile(sketchOut), "Expected tier2-sketch.json:\n" + res.output);

        Map<String, Object> sketch =
                RewindRunner.parseJsonObject(Files.readString(sketchOut, StandardCharsets.UTF_8));
        assertEquals("rewind-sync-sketch/v1", sketch.get("schemaVersion"));
        assertNotNull(sketch.get("failureSeq"), "Expected non-null failureSeq");
        assertEquals(64L, ((Number) sketch.get("windowSize")).longValue());

        List<Map<String, Object>> events = asObjectList(sketch.get("events"));
        assertFalse(events.isEmpty());
        Set<String> seenKinds = new HashSet<>();
        for (Map<String, Object> ev : events) {
            seenKinds.add(String.valueOf(ev.get("kind")));
            assertNotNull(ev.get("seq"));
            assertNotNull(ev.get("logicalClock"));
            assertNotNull(ev.get("tid"));
        }
        assertTrue(seenKinds.contains("THREAD_START"), "Missing THREAD_START in " + seenKinds);
        assertTrue(seenKinds.contains("THREAD_END"), "Missing THREAD_END in " + seenKinds);
        assertTrue(seenKinds.contains("LOCK_ACQUIRE"), "Missing LOCK_ACQUIRE in " + seenKinds);
        assertTrue(seenKinds.contains("LOCK_RELEASE"), "Missing LOCK_RELEASE in " + seenKinds);
        assertTrue(seenKinds.contains("EXECUTOR_ENQUEUE"), "Missing EXECUTOR_ENQUEUE in " + seenKinds);
        assertTrue(seenKinds.contains("EXECUTOR_DEQUEUE"), "Missing EXECUTOR_DEQUEUE in " + seenKinds);
        assertTrue(seenKinds.contains("FUTURE_REGISTER"), "Missing FUTURE_REGISTER in " + seenKinds);
        assertTrue(seenKinds.contains("FUTURE_COMPLETE"), "Missing FUTURE_COMPLETE in " + seenKinds);

        List<Map<String, Object>> edges = asObjectList(sketch.get("edges"));
        assertFalse(edges.isEmpty(), "Expected derived ordering edges");
        assertTrue(edges.stream().anyMatch(e -> !String.valueOf(e.get("fromTid")).equals(String.valueOf(e.get("toTid")))),
                "Expected cross-thread edges in " + edges);
        Set<String> edgeKinds = new HashSet<>();
        for (Map<String, Object> edge : edges) {
            edgeKinds.add(String.valueOf(edge.get("edgeKind")));
        }
        assertTrue(edgeKinds.contains("lock_handoff"), "Missing lock_handoff edge in " + edgeKinds);
        assertTrue(edgeKinds.contains("thread_start"), "Missing thread_start edge in " + edgeKinds);
        assertTrue(edgeKinds.contains("executor_handoff"), "Missing executor_handoff edge in " + edgeKinds);
    }

    @Test
    void samplingKnobAndAdaptiveAutoSamplingBoundEvents(@TempDir Path tempDir) throws Exception {
        Path shadowJar = requireShadowAgentJar();
        Path appClasses = tempDir.resolve("sampling-classes");
        Map<String, String> sources = new HashMap<>();
        sources.put("sample/HighContentionApp.java",
                "package sample;\n"
                        + "import java.util.concurrent.locks.ReentrantLock;\n"
                        + "public class HighContentionApp {\n"
                        + "    public static void main(String[] args) {\n"
                        + "        int iters = Integer.parseInt(args[0]);\n"
                        + "        ReentrantLock lock = new ReentrantLock();\n"
                        + "        for (int i = 0; i < iters; i++) {\n"
                        + "            lock.lock();\n"
                        + "            lock.unlock();\n"
                        + "        }\n"
                        + "        throw new RuntimeException(\"sampled-fail\");\n"
                        + "    }\n"
                        + "}\n");
        compileSources(appClasses, sources, null);

        // Part A: Explicit -Drewind.sketchSampleRate=4
        Path sampledOut = tempDir.resolve("out/sampled-rate4.json");
        ProcessResult sampledRes = runSubprocess(List.of(
                currentJavaExe(),
                "-javaagent:" + shadowJar + "=mode=profile,tier=tier2,sketchOut=" + sampledOut.toAbsolutePath(),
                "-Drewind.sketchSampleRate=4",
                "-cp", appClasses.toAbsolutePath().toString(),
                "sample.HighContentionApp",
                "200"
        ), tempDir, null);
        assertNotEquals(0, sampledRes.exitCode);
        assertTrue(Files.isRegularFile(sampledOut));
        Map<String, Object> sampledJson =
                RewindRunner.parseJsonObject(Files.readString(sampledOut, StandardCharsets.UTF_8));
        long dropped4 = ((Number) sampledJson.get("droppedEvents")).longValue();
        assertTrue(dropped4 > 0L, "Expected droppedEvents > 0 when sketchSampleRate=4: " + sampledJson);
        List<Map<String, Object>> events4 = asObjectList(sampledJson.get("events"));
        long lockAcquires = events4.stream().filter(e -> "LOCK_ACQUIRE".equals(e.get("kind"))).count();
        assertTrue(lockAcquires > 0 && lockAcquires < 100,
                "Expected ~50 sampled LOCK_ACQUIRE events, got " + lockAcquires);

        // Part B: Adaptive auto-sampling under high lock frequency (> 4096 in < 10ms)
        Path adaptiveOut = tempDir.resolve("out/adaptive-sketch.json");
        ProcessResult adaptiveRes = runSubprocess(List.of(
                currentJavaExe(),
                "-javaagent:" + shadowJar + "=mode=profile,tier=tier2,sketchOut=" + adaptiveOut.toAbsolutePath(),
                "-cp", appClasses.toAbsolutePath().toString(),
                "sample.HighContentionApp",
                "40000"
        ), tempDir, null);
        assertNotEquals(0, adaptiveRes.exitCode);
        assertTrue(Files.isRegularFile(adaptiveOut));
        Map<String, Object> adaptiveJson =
                RewindRunner.parseJsonObject(Files.readString(adaptiveOut, StandardCharsets.UTF_8));
        long adaptiveDropped = ((Number) adaptiveJson.get("droppedEvents")).longValue();
        assertTrue(adaptiveDropped > 0L, "Expected droppedEvents > 0 on high contention: " + adaptiveJson);
        List<Map<String, Object>> adaptiveEvents = asObjectList(adaptiveJson.get("events"));
        assertTrue(adaptiveEvents.size() <= 4096, "Expected bounded events <= 4096, got " + adaptiveEvents.size());
        assertTrue(adaptiveEvents.stream().anyMatch(e -> String.valueOf(e.get("detail")).startsWith("sampled@")),
                "Expected adaptive auto-sampling marker detail 'sampled@Nx' in events");
    }

    @Test
    void killSwitchPropAndEnvDisableBothTiersEvenOnFailure(@TempDir Path tempDir) throws Exception {
        Path shadowJar = requireShadowAgentJar();
        Path appClasses = tempDir.resolve("killswitch-classes");
        Map<String, String> sources = new HashMap<>();
        sources.put("sample/FailFastApp.java",
                "package sample;\n"
                        + "public class FailFastApp {\n"
                        + "    public static void main(String[] args) {\n"
                        + "        synchronized (FailFastApp.class) {\n"
                        + "            throw new IllegalStateException(\"intentional\");\n"
                        + "        }\n"
                        + "    }\n"
                        + "}\n");
        compileSources(appClasses, sources, null);

        Path tier1Out = tempDir.resolve("kill-tier1.json");
        ProcessResult res1 = runSubprocess(List.of(
                currentJavaExe(),
                "-javaagent:" + shadowJar + "=mode=profile,eventsOut=" + tier1Out.toAbsolutePath(),
                "-Drewind.profile=off",
                "-cp", appClasses.toAbsolutePath().toString(),
                "sample.FailFastApp"
        ), tempDir, null);
        assertNotEquals(0, res1.exitCode);
        assertFalse(Files.exists(tier1Out), "Kill switch -Drewind.profile=off must prevent tier1 output");

        Path tier2Out = tempDir.resolve("kill-tier2.json");
        Map<String, String> env = new HashMap<>();
        env.put("REWIND_PROFILE", "off");
        ProcessResult res2 = runSubprocess(List.of(
                currentJavaExe(),
                "-javaagent:" + shadowJar + "=mode=profile,tier=tier2,sketchOut=" + tier2Out.toAbsolutePath(),
                "-cp", appClasses.toAbsolutePath().toString(),
                "sample.FailFastApp"
        ), tempDir, env);
        assertNotEquals(0, res2.exitCode);
        assertFalse(Files.exists(tier2Out), "Kill switch REWIND_PROFILE=off must prevent tier2 output");
    }

    @Test
    void failSafeUnwritableOutputNeverBreaksUserCodeOrTests(@TempDir Path tempDir) throws Exception {
        Path shadowJar = requireShadowAgentJar();
        Path blocker = tempDir.resolve("regular-file-blocker");
        Files.writeString(blocker, "not-a-directory", StandardCharsets.UTF_8);
        Path impossibleTier1 = blocker.resolve("nested/tier1-events.json");
        Path impossibleTier2 = blocker.resolve("nested/tier2-sketch.json");

        // Direct unit fail-safe check on Tier 1 and Tier 2
        RewindProfileRecorder.configure(impossibleTier1, "false", 50L);
        RewindProfileRecorder.start();
        RewindProfileRecorder.recordEvent("TEST", "detail", "loc");
        RewindProfileRecorder.markFailure("unit-target", new RuntimeException("boom"));
        assertDoesNotThrow(RewindProfileRecorder::flushNow);
        assertFalse(RewindProfileRecorder.isEnabled(), "Unwritable flush must disable recorder cleanly");

        RewindSyncSketchRecorder.configure(impossibleTier2, 1, 64);
        RewindSyncSketchRecorder.start();
        RewindSyncSketchRecorder.onMonitorEnter(this, "ProfileRecorderTest.java:1");
        RewindSyncSketchRecorder.onMonitorExit(this, "ProfileRecorderTest.java:2");
        RewindSyncSketchRecorder.markFailure("unit-target", new RuntimeException("boom"));
        assertDoesNotThrow(RewindSyncSketchRecorder::flushNow);
        assertFalse(RewindSyncSketchRecorder.isEnabled(), "Unwritable flush must disable sketch recorder cleanly");

        // Subprocess check with unwritable path on passing run
        Path appClasses = tempDir.resolve("failsafe-classes");
        Map<String, String> sources = new HashMap<>();
        sources.put("sample/PassApp.java",
                "package sample;\n"
                        + "public class PassApp {\n"
                        + "    public static void main(String[] args) { System.out.println(\"FAILSAFE_OK\"); }\n"
                        + "}\n");
        compileSources(appClasses, sources, null);

        ProcessResult res = runSubprocess(List.of(
                currentJavaExe(),
                "-javaagent:" + shadowJar + "=mode=profile,eventsOut=" + impossibleTier1.toAbsolutePath(),
                "-cp", appClasses.toAbsolutePath().toString(),
                "sample.PassApp"
        ), tempDir, null);
        assertEquals(0, res.exitCode, res.output);
        assertTrue(res.output.contains("FAILSAFE_OK"), res.output);
    }

    @Test
    void coexistsWithPreloadedForeignAgentInTier2(@TempDir Path tempDir) throws Exception {
        Path shadowJar = requireShadowAgentJar();

        Path foreignClasses = tempDir.resolve("foreign-classes");
        Map<String, String> foreignSources = new HashMap<>();
        foreignSources.put("foreign/ForeignAgentHelper.java",
                "package foreign;\n"
                        + "import java.util.concurrent.locks.ReentrantLock;\n"
                        + "public class ForeignAgentHelper {\n"
                        + "    private static final ReentrantLock LOCK = new ReentrantLock();\n"
                        + "    public static void touch() {\n"
                        + "        synchronized (ForeignAgentHelper.class) {\n"
                        + "            LOCK.lock();\n"
                        + "            try {} finally { LOCK.unlock(); }\n"
                        + "        }\n"
                        + "    }\n"
                        + "}\n");
        foreignSources.put("foreign/ForeignDummyAgent.java",
                "package foreign;\n"
                        + "import java.lang.instrument.ClassFileTransformer;\n"
                        + "import java.lang.instrument.Instrumentation;\n"
                        + "import java.security.ProtectionDomain;\n"
                        + "public class ForeignDummyAgent {\n"
                        + "    public static void premain(String args, Instrumentation inst) {\n"
                        + "        inst.addTransformer(new ClassFileTransformer() {\n"
                        + "            public byte[] transform(ClassLoader l, String n, Class<?> c, ProtectionDomain pd, byte[] b) {\n"
                        + "                return null;\n"
                        + "            }\n"
                        + "        }, false);\n"
                        + "        ForeignAgentHelper.touch();\n"
                        + "    }\n"
                        + "}\n");
        compileSources(foreignClasses, foreignSources, null);
        Path foreignJar = buildAgentJar(tempDir.resolve("foreign-dummy-agent.jar"), foreignClasses, "foreign.ForeignDummyAgent");

        Path appClasses = tempDir.resolve("coex-app-classes");
        Map<String, String> appSources = new HashMap<>();
        appSources.put("sample/CoexUserApp.java",
                "package sample;\n"
                        + "public class CoexUserApp {\n"
                        + "    private static final Object USER_LOCK = new Object();\n"
                        + "    public static void main(String[] args) {\n"
                        + "        foreign.ForeignAgentHelper.touch();\n"
                        + "        synchronized (USER_LOCK) {\n"
                        + "            throw new IllegalStateException(\"coex-failure\");\n"
                        + "        }\n"
                        + "    }\n"
                        + "}\n");
        compileSources(appClasses, appSources, List.of(foreignJar.toString()));

        Path sketchOut = tempDir.resolve("out/coex-tier2.json");
        ProcessResult res = runSubprocess(List.of(
                currentJavaExe(),
                "-javaagent:" + foreignJar.toAbsolutePath(),
                "-javaagent:" + shadowJar + "=mode=profile,tier=tier2,sketchOut=" + sketchOut.toAbsolutePath(),
                "-cp", appClasses.toAbsolutePath().toString() + File.pathSeparator + foreignJar.toAbsolutePath(),
                "sample.CoexUserApp"
        ), tempDir, null);
        assertNotEquals(0, res.exitCode);
        assertFalse(res.output.contains("ClassCircularityError"), res.output);
        assertFalse(res.output.contains("VerifyError"), res.output);
        assertTrue(Files.isRegularFile(sketchOut), "Expected coex-tier2.json:\n" + res.output);

        String rawSketch = Files.readString(sketchOut, StandardCharsets.UTF_8);
        assertFalse(rawSketch.contains("ForeignAgentHelper"),
                "Foreign agent classes must be excluded from Tier 2 sketch:\n" + rawSketch);
        Map<String, Object> sketch = RewindRunner.parseJsonObject(rawSketch);
        List<Map<String, Object>> events = asObjectList(sketch.get("events"));
        assertTrue(events.stream().anyMatch(e -> "LOCK_ACQUIRE".equals(e.get("kind"))),
                "Expected user LOCK_ACQUIRE event in " + events);
    }

    public static class FailingTestNgProfileTarget {
        @org.testng.annotations.Test
        public void failsInProfileMode() {
            assertNull(RewindScheduler.current(), "Profile mode TestNG listener must not start RewindScheduler");
            throw new AssertionError("testng-boom");
        }
    }

    @Test
    void junit4RuleAndTestngListenerForwardFailuresInProfileModeWithoutScheduler(@TempDir Path tempDir)
            throws Throwable {
        Path eventsOut = tempDir.resolve("listener-events.json");
        Path sketchOut = tempDir.resolve("listener-sketch.json");
        RewindProfileRecorder.configure(eventsOut, "false", 100L);
        RewindProfileRecorder.start();
        RewindSyncSketchRecorder.configure(sketchOut, 1, 64);
        RewindSyncSketchRecorder.start();

        RewindJUnit4Rule rule = new RewindJUnit4Rule();
        Description desc = Description.createTestDescription(ProfileRecorderTest.class, "fakeJUnit4Test");
        Statement failingStmt = rule.apply(new Statement() {
            @Override
            public void evaluate() {
                assertNull(RewindScheduler.current(), "Profile mode must not start RewindScheduler");
                throw new AssertionError("junit4-boom");
            }
        }, desc);

        AssertionError caught = assertThrows(AssertionError.class, failingStmt::evaluate);
        assertEquals("junit4-boom", caught.getMessage());
        assertTrue(RewindProfileRecorder.hasFailure());
        assertTrue(RewindSyncSketchRecorder.hasFailure());

        // Reset and verify real TestNG + RewindTestNGListener forwarding
        RewindSyncSketchRecorder.resetForTests();
        RewindProfileRecorder.resetForTests();
        RewindProfileRecorder.configure(eventsOut, "false", 100L);
        RewindProfileRecorder.start();
        RewindSyncSketchRecorder.configure(sketchOut, 1, 64);
        RewindSyncSketchRecorder.start();

        TestNG testng = new TestNG();
        testng.setUseDefaultListeners(false);
        testng.setVerbose(0);
        testng.addListener(new RewindTestNGListener());
        testng.setTestClasses(new Class<?>[]{FailingTestNgProfileTarget.class});
        testng.run();

        assertTrue(testng.hasFailure(), "Expected TestNG test failure");
        assertNull(RewindScheduler.current(), "Profile mode TestNG listener must not start RewindScheduler");
        assertTrue(RewindProfileRecorder.hasFailure());
        assertTrue(RewindSyncSketchRecorder.hasFailure());
    }

    @Test
    void explicitJfrTrueEnablesJfrOnFailureAndWritesZeroFilesOnPass(@TempDir Path tempDir) throws Exception {
        Path shadowJar = requireShadowAgentJar();
        Path appClasses = tempDir.resolve("jfr-classes");
        Map<String, String> sources = new HashMap<>();
        sources.put("sample/JfrModeApp.java",
                "package sample;\n"
                        + "public class JfrModeApp {\n"
                        + "    public static void main(String[] args) {\n"
                        + "        if (args.length > 0 && \"fail\".equals(args[0])) {\n"
                        + "            throw new IllegalStateException(\"jfr-boom\");\n"
                        + "        }\n"
                        + "        System.out.println(\"JFR_PASS_OK\");\n"
                        + "    }\n"
                        + "}\n");
        compileSources(appClasses, sources, null);

        Path passDir = tempDir.resolve("jfr-pass-never-created");
        Path passOut = passDir.resolve("tier1-events.json");
        ProcessResult passRes = runSubprocess(List.of(
                currentJavaExe(),
                "-javaagent:" + shadowJar + "=mode=profile,eventsOut=" + passOut.toAbsolutePath(),
                "-Drewind.profile.jfr=true",
                "-cp", appClasses.toAbsolutePath().toString(),
                "sample.JfrModeApp",
                "pass"
        ), tempDir, null);
        assertEquals(0, passRes.exitCode, passRes.output);
        assertTrue(passRes.output.contains("JFR_PASS_OK"), passRes.output);
        assertFalse(Files.exists(passOut), "JFR pass run must write zero files");
        assertFalse(Files.exists(passDir), "JFR pass run must not create parent directory");

        Path failOut = tempDir.resolve("jfr-fail/tier1-events.json");
        ProcessResult failRes = runSubprocess(List.of(
                currentJavaExe(),
                "-javaagent:" + shadowJar + "=mode=profile,eventsOut=" + failOut.toAbsolutePath(),
                "-Drewind.profile.jfr=true",
                "-cp", appClasses.toAbsolutePath().toString(),
                "sample.JfrModeApp",
                "fail"
        ), tempDir, null);
        assertNotEquals(0, failRes.exitCode);
        assertTrue(Files.isRegularFile(failOut), "Expected tier1-events.json on JFR fail run");
        Map<String, Object> json = RewindRunner.parseJsonObject(Files.readString(failOut, StandardCharsets.UTF_8));
        assertEquals("rewind-tier1-events/v1", json.get("schemaVersion"));
        if (Runtime.version().feature() >= 11) {
            assertEquals(Boolean.TRUE, json.get("jfrEnabled"),
                    "Expected jfrEnabled=true when -Drewind.profile.jfr=true on JDK 11+: " + json);
        }
    }

    private static void awaitState(Thread t, Thread.State state) {
        long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(30);
        while (t.getState() != state) {
            assertTrue(System.nanoTime() < deadline, t.getName() + " never reached " + state);
            Thread.yield();
        }
    }

    private static List<Map<String, Object>> jsonEvents(Path out) throws IOException {
        Map<String, Object> json = RewindRunner.parseJsonObject(Files.readString(out, StandardCharsets.UTF_8));
        List<Map<String, Object>> events = new ArrayList<>();
        for (Object o : (List<?>) json.get("events")) {
            @SuppressWarnings("unchecked")
            Map<String, Object> ev = (Map<String, Object>) o;
            events.add(ev);
        }
        return events;
    }

    /**
     * A2:PROF-03: a tier1 recorder that stalls between taking its sequence number and publishing its
     * slot must not overwrite a newer event. Deterministic construction: hold the ring monitor, let a
     * second recorder block on it, record a full ring re-entrantly, release. The exported ring must be
     * the newest MAX_EVENTS sequence numbers without a gap, and must include the late event.
     */
    @Test
    void tier1StalledRecorderCannotOverwriteNewerEventWithOlderSequence(@TempDir Path tempDir) throws Exception {
        Path eventsOut = tempDir.resolve("tier1-late.json");
        RewindProfileRecorder.configure(eventsOut, "false", 3_600_000L);
        RewindProfileRecorder.start();
        java.lang.reflect.Field lockField = RewindProfileRecorder.class.getDeclaredField("RING_LOCK");
        lockField.setAccessible(true);
        Object ringLock = lockField.get(null);
        Thread late = new Thread(() -> RewindProfileRecorder.recordEvent("LATE", "late", null), "tier1-late");
        synchronized (ringLock) {
            late.start();
            awaitState(late, Thread.State.BLOCKED);
            for (int i = 0; i < RewindProfileRecorder.MAX_EVENTS; i++) {
                RewindProfileRecorder.recordEvent("FILL", "fill-" + i, null);
            }
        }
        late.join(TimeUnit.SECONDS.toMillis(30));
        assertFalse(late.isAlive());
        RewindProfileRecorder.markFailure("late-target", null);
        RewindProfileRecorder.flushNow();

        List<Map<String, Object>> events = jsonEvents(eventsOut);
        assertEquals(RewindProfileRecorder.MAX_EVENTS, events.size());
        boolean sawLate = false;
        long prev = -1L;
        for (Map<String, Object> ev : events) {
            long seq = ((Number) ev.get("seq")).longValue();
            if (prev >= 0L) {
                assertEquals(prev + 1L, seq, "ring must hold the newest sequence numbers without a gap");
            }
            prev = seq;
            sawLate |= "LATE".equals(ev.get("kind"));
        }
        assertTrue(sawLate, "the late event was published after the fill, so it is among the newest");
    }

    /**
     * A2:PROF-05: the tier2 export must not read a ring while its owner keeps wrapping it. A writer
     * hammers the recorder during flushNow(); the exported records of that thread must form one
     * contiguous window of its history (loc "L<i>" encodes the write index), not a mix of generations.
     */
    @Test
    void tier2FlushFreezesWritersSoExportedRingIsOneConsistentWindow(@TempDir Path tempDir) throws Exception {
        Path sketchOut = tempDir.resolve("tier2-race.json");
        RewindSyncSketchRecorder.configure(sketchOut, 1, 64);
        RewindSyncSketchRecorder.start();
        RewindSyncSketchRecorder.markFailure("race-target", null);
        Object future = new Object();
        java.util.concurrent.atomic.AtomicLong written = new java.util.concurrent.atomic.AtomicLong();
        java.util.concurrent.atomic.AtomicBoolean stop = new java.util.concurrent.atomic.AtomicBoolean();
        Thread writer = new Thread(() -> {
            long i = 0L;
            while (!stop.get()) {
                RewindSyncSketchRecorder.onFutureRegister(future, "L" + i);
                written.lazySet(++i);
            }
        }, "tier2-race-writer");
        writer.start();
        long deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(30);
        while (written.get() < 8L * RewindSyncSketchRecorder.PER_THREAD_CAP) {
            assertTrue(System.nanoTime() < deadline, "writer made no progress");
            Thread.yield();
        }
        try {
            RewindSyncSketchRecorder.flushNow();
        } finally {
            stop.set(true);
            writer.join(TimeUnit.SECONDS.toMillis(30));
        }

        String tid = "T" + writer.getId();
        List<Long> idx = new ArrayList<>();
        for (Map<String, Object> ev : jsonEvents(sketchOut)) {
            if (tid.equals(ev.get("tid"))) {
                idx.add(Long.parseLong(((String) ev.get("loc")).substring(1)));
            }
        }
        assertEquals(RewindSyncSketchRecorder.PER_THREAD_CAP - 1, idx.size(),
                "full ring minus the slot an in-flight writer may be overwriting");
        for (int k = 1; k < idx.size(); k++) {
            assertEquals(idx.get(k - 1) + 1L, (long) idx.get(k),
                    "exported records must be one contiguous window of the writer's history, at " + k);
        }
    }

    /**
     * A2:PROF-04: past the 4,096-ring limit, a new thread takes over the ring of an exited thread
     * (newest evidence retained) instead of being silently dropped; after a failure is marked, new
     * threads are excluded instead (post-failure teardown cannot evict pre-failure evidence) and the
     * exclusion is reported.
     */
    @Test
    void tier2RingRetentionKeepsNewestThreadsAndAccountsForExcludedOnes(@TempDir Path tempDir) throws Exception {
        Path sketchOut = tempDir.resolve("tier2-retention.json");
        RewindSyncSketchRecorder.configure(sketchOut, 1, 64);
        RewindSyncSketchRecorder.start();
        Object future = new Object();
        int threads = 4096 + 200;
        for (int i = 0; i < threads; i++) {
            String loc = "thread-" + i;
            Thread t = new Thread(() -> RewindSyncSketchRecorder.onFutureRegister(future, loc));
            t.start();
            t.join();
        }
        RewindSyncSketchRecorder.markFailure("retention-target", null);
        Thread post = new Thread(() -> RewindSyncSketchRecorder.onFutureRegister(future, "post-failure"));
        post.start();
        post.join();
        RewindSyncSketchRecorder.flushNow();

        Map<String, Object> json = RewindRunner.parseJsonObject(Files.readString(sketchOut, StandardCharsets.UTF_8));
        Set<Object> locs = new HashSet<>();
        for (Map<String, Object> ev : jsonEvents(sketchOut)) {
            locs.add(ev.get("loc"));
        }
        assertTrue(locs.contains("thread-" + (threads - 1)), "newest pre-failure thread must be retained");
        assertFalse(locs.contains("post-failure"));
        assertEquals(200L, ((Number) json.get("evictedThreadRings")).longValue());
        assertEquals(200L, ((Number) json.get("evictedEvents")).longValue());
        assertEquals(1L, ((Number) json.get("excludedThreads")).longValue());
        assertEquals(1L, ((Number) json.get("excludedEvents")).longValue());
        assertEquals(201L, ((Number) json.get("droppedEvents")).longValue());
    }

    /**
     * A2:PROF-04: the bounded export must keep exactly the window the sort-everything export kept:
     * the newest 4,096 events at or before the failure clock, or the oldest 4,096 when fewer than
     * that precede the failure.
     */
    @Test
    void tier2BoundedExportKeepsTheFailureAnchoredWindow(@TempDir Path tempDir) throws Exception {
        int cap = RewindSyncSketchRecorder.PER_THREAD_CAP;
        for (int failAfter : new int[]{9, 1}) {
            RewindSyncSketchRecorder.resetForTests();
            Path sketchOut = tempDir.resolve("tier2-window-" + failAfter + ".json");
            RewindSyncSketchRecorder.configure(sketchOut, 1, 64);
            RewindSyncSketchRecorder.start();
            Object future = new Object();
            for (int t = 0; t < 10; t++) {
                if (t == failAfter) {
                    RewindSyncSketchRecorder.markFailure("window-target", null);
                }
                Thread w = new Thread(() -> {
                    for (int i = 0; i < cap; i++) {
                        RewindSyncSketchRecorder.onFutureRegister(future, "w");
                    }
                });
                w.start();
                w.join();
            }
            RewindSyncSketchRecorder.flushNow();
            Map<String, Object> json =
                    RewindRunner.parseJsonObject(Files.readString(sketchOut, StandardCharsets.UTF_8));
            List<Map<String, Object>> events = jsonEvents(sketchOut);
            assertEquals(4096, events.size());
            long prev = 0L;
            for (Map<String, Object> ev : events) {
                long clock = ((Number) ev.get("logicalClock")).longValue();
                assertTrue(clock > prev, "events must be sorted by clock");
                prev = clock;
            }
            long failClock = (long) failAfter * cap;
            long first = ((Number) events.get(0).get("logicalClock")).longValue();
            long last = ((Number) events.get(events.size() - 1).get("logicalClock")).longValue();
            long failureSeq = ((Number) json.get("failureSeq")).longValue();
            if (failAfter == 9) {
                assertEquals(failClock, last, "window must end at the failure clock");
                assertEquals(4096L, failureSeq);
            } else {
                assertTrue(first <= 2L, "fewer than 4096 events precede the failure: keep the oldest");
                assertTrue(last > failClock);
                assertEquals(cap - 1L, failureSeq, "events at or before the failure clock in the window");
            }
            assertEquals(10L * cap - 4096L, ((Number) json.get("droppedEvents")).longValue());
        }
    }
}
