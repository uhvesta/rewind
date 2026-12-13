package dev.rewind.agent;

import dev.rewind.rt.EventLog;
import dev.rewind.rt.EventLog.CanonicalEvent;
import dev.rewind.rt.RewindCompletableFuture;
import dev.rewind.rt.RewindExecutor;
import dev.rewind.rt.RewindHooks;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindScheduler.Mode;
import dev.rewind.rt.RewindScheduler.SessionConfig;
import dev.rewind.rt.RewindScheduler.SessionResult;
import dev.rewind.rt.RewindThread;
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
import java.net.URI;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.LinkedHashMap;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicReference;
import java.util.jar.Attributes;
import java.util.jar.JarEntry;
import java.util.jar.JarOutputStream;
import java.util.jar.Manifest;
import java.util.stream.Stream;

import static org.junit.jupiter.api.Assertions.*;

/**
 * End-to-end and runtime verification of managed async boundaries:
 * external pre-created pool adoption + queue delay + session reuse,
 * CompletableFuture missing combinators/timeouts + canonical CF_* events,
 * Mockito observation points, and custom executor descriptors (JSON + .properties).
 */
class ManagedAsyncBoundaryTest {

    // -------------------------------------------------------------------------
    // Compilation, agent jar, classpath, and warm/cold runner helpers
    // -------------------------------------------------------------------------

    private static void compileSources(Path classesDir, Map<String, String> sources, String extraClasspath)
            throws IOException {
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
            List<String> opts = new ArrayList<>(Arrays.asList(
                    "--release", "11", "-g", "-d", classesDir.toAbsolutePath().toString()
            ));
            if (extraClasspath != null && !extraClasspath.isEmpty()) {
                opts.add("-cp");
                opts.add(extraClasspath);
            }
            boolean ok = compiler.getTask(
                    new OutputStreamWriter(errBuf, StandardCharsets.UTF_8), fm, null, opts, null, units
            ).call();
            assertTrue(ok, "Compilation failed:\n" + errBuf.toString(StandardCharsets.UTF_8));
        }
    }

    private static Path locateShadowAgentJar() throws IOException {
        List<Path> dirs = Arrays.asList(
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

    private static String collectJarClasspathEntries() {
        List<String> jars = new ArrayList<>();
        for (String cpEntry : System.getProperty("java.class.path", "").split(File.pathSeparator)) {
            if (cpEntry != null && cpEntry.endsWith(".jar")) {
                String name = Path.of(cpEntry).getFileName().toString();
                if (!(name.startsWith("rewind-agent") && name.endsWith(".jar"))) {
                    jars.add(cpEntry);
                }
            }
        }
        return String.join(File.pathSeparator, jars);
    }

    private static String buildSubprocessClasspath(Path targetClassesDir, boolean shadowJarUsed) {
        List<String> entries = new ArrayList<>();
        entries.add(targetClassesDir.toAbsolutePath().toString());
        if (!shadowJarUsed) {
            entries.add(System.getProperty("java.class.path", ""));
        } else {
            String jars = collectJarClasspathEntries();
            if (!jars.isEmpty()) {
                entries.add(jars);
            }
        }
        return String.join(File.pathSeparator, entries);
    }

    private static String escapeJson(String s) {
        if (s == null) {
            return "";
        }
        StringBuilder sb = new StringBuilder(s.length() + 8);
        for (int i = 0; i < s.length(); i++) {
            char c = s.charAt(i);
            switch (c) {
                case '\\':
                    sb.append("\\\\");
                    break;
                case '"':
                    sb.append("\\\"");
                    break;
                case '\n':
                    sb.append("\\n");
                    break;
                case '\r':
                    sb.append("\\r");
                    break;
                case '\t':
                    sb.append("\\t");
                    break;
                default:
                    sb.append(c);
                    break;
            }
        }
        return sb.toString();
    }

    @SuppressWarnings("unchecked")
    private static Map<String, Object> sendWarmRun(
            BufferedWriter stdin,
            BufferedReader stdout,
            String configJson,
            String label
    ) throws IOException {
        stdin.write("{\"op\":\"run\",\"config\":" + configJson + ",\"env\":{}}\n");
        stdin.flush();
        String line = stdout.readLine();
        assertNotNull(line, "Expected JSON-RPC response for " + label + " but got EOF");
        Map<String, Object> resp = RewindRunner.parseJsonObject(line);
        assertEquals("result", resp.get("op"), "Unexpected RPC op for " + label + ": " + line);
        assertEquals(Boolean.TRUE, resp.get("ok"), "Warm run RPC failed for " + label + ": " + line);
        Object inner = resp.get("result");
        assertInstanceOf(Map.class, inner, "Missing result object for " + label + ": " + line);
        return (Map<String, Object>) inner;
    }

    private static Map<String, Object> readWorkerResult(Path runDir) throws IOException {
        Path resultFile = runDir.resolve(".worker_result.json");
        assertTrue(Files.isRegularFile(resultFile), "Missing .worker_result.json at " + resultFile);
        return RewindRunner.parseFlatJsonObject(Files.readString(resultFile, StandardCharsets.UTF_8));
    }

    private static Map<String, Object> runColdWorker(
            Path agentJar,
            String agentArgs,
            String classpath,
            Path runDir,
            Path homeDir,
            List<String> extraJvmArgs,
            String configJson
    ) throws Exception {
        Files.createDirectories(runDir);
        Files.createDirectories(homeDir);
        Path cfgFile = runDir.resolve("config.json");
        Files.writeString(cfgFile, configJson, StandardCharsets.UTF_8);

        String javaExe = Path.of(System.getProperty("java.home"), "bin", "java").toString();
        List<String> cmd = new ArrayList<>();
        cmd.add(javaExe);
        cmd.add("-XX:+UseSerialGC");
        cmd.add("-XX:-UsePerfData");
        String javaAgentFlag = "-javaagent:" + agentJar.toAbsolutePath()
                + (agentArgs != null && !agentArgs.isEmpty() ? "=" + agentArgs : "");
        cmd.add(javaAgentFlag);
        cmd.addAll(extraJvmArgs);
        cmd.add("-cp");
        cmd.add(classpath);
        cmd.add("dev.rewind.agent.RewindRunner");

        ProcessBuilder pb = new ProcessBuilder(cmd);
        pb.redirectErrorStream(true);
        pb.environment().put("REWIND_CONFIG", cfgFile.toAbsolutePath().toString());
        pb.environment().put("REWIND_HOME", homeDir.toAbsolutePath().toString());

        Process proc = pb.start();
        String output;
        try {
            try (InputStream is = proc.getInputStream()) {
                output = new String(is.readAllBytes(), StandardCharsets.UTF_8);
            }
            assertTrue(proc.waitFor(30, TimeUnit.SECONDS), "Cold worker timed out:\n" + output);
        } finally {
            if (proc.isAlive()) {
                proc.destroyForcibly();
            }
        }
        Path resultFile = runDir.resolve(".worker_result.json");
        assertTrue(Files.isRegularFile(resultFile),
                "Missing .worker_result.json (exit=" + proc.exitValue() + "):\n" + output);
        return RewindRunner.parseFlatJsonObject(Files.readString(resultFile, StandardCharsets.UTF_8));
    }

    // -------------------------------------------------------------------------
    // 1. Pre-created external pool adoption, queue delay, replay & session reuse
    // -------------------------------------------------------------------------

    @Test
    void preCreatedExternalPoolReproducesShortTimeoutWithAdoptQueueDelayAndReusesPoolAcrossSessions(
            @TempDir Path dir) throws Exception {
        String preCreatedPoolSrc = ""
                + "package extfw;\n"
                + "import java.util.concurrent.ExecutorService;\n"
                + "import java.util.concurrent.Executors;\n"
                + "public final class PreCreatedPool {\n"
                + "    public static final ExecutorService POOL = Executors.newFixedThreadPool(1, r -> {\n"
                + "        Thread t = new Thread(r, \"fw-precreated-worker\");\n"
                + "        t.setDaemon(true);\n"
                + "        return t;\n"
                + "    });\n"
                + "    public static String currentWorkerId() {\n"
                + "        Thread t = Thread.currentThread();\n"
                + "        return t.getName() + \"@\" + System.identityHashCode(t);\n"
                + "    }\n"
                + "    public static String warmUp() throws Exception {\n"
                + "        return POOL.submit(PreCreatedPool::currentWorkerId).get();\n"
                + "    }\n"
                + "}\n";

        String fixtureSrc = ""
                + "package app;\n"
                + "import java.nio.charset.StandardCharsets;\n"
                + "import java.nio.file.Files;\n"
                + "import java.nio.file.Paths;\n"
                + "public final class ShortTimeoutRaceFixture {\n"
                + "    public static volatile boolean published = false;\n"
                + "    public static volatile String lastWorkerId = null;\n"
                + "    public static void warmUpExternalPool() throws Exception {\n"
                + "        String workerId = extfw.PreCreatedPool.warmUp();\n"
                + "        lastWorkerId = workerId;\n"
                + "        String outFile = System.getProperty(\"test.worker1.file\");\n"
                + "        if (outFile != null && !outFile.isEmpty()) {\n"
                + "            Files.write(Paths.get(outFile), workerId.getBytes(StandardCharsets.UTF_8));\n"
                + "        }\n"
                + "        System.out.println(\"WORKER_1=\" + workerId);\n"
                + "    }\n"
                + "    public static void raceShortTimeout() throws Exception {\n"
                + "        published = false;\n"
                + "        extfw.PreCreatedPool.POOL.submit(() -> {\n"
                + "            lastWorkerId = extfw.PreCreatedPool.currentWorkerId();\n"
                + "            published = true;\n"
                + "        });\n"
                + "        Thread.sleep(30L);\n"
                + "        if (!published) {\n"
                + "            throw new AssertionError(\"missed deadline: published=\" + published);\n"
                + "        }\n"
                + "    }\n"
                + "    public static void zeroDelayCheck() throws Exception {\n"
                + "        published = false;\n"
                + "        extfw.PreCreatedPool.POOL.submit(() -> {\n"
                + "            lastWorkerId = extfw.PreCreatedPool.currentWorkerId();\n"
                + "            published = true;\n"
                + "        });\n"
                + "        Thread.sleep(30L);\n"
                + "        if (!published) {\n"
                + "            throw new AssertionError(\"zeroDelayCheck failed: published=\" + published);\n"
                + "        }\n"
                + "        String outFile = System.getProperty(\"test.worker4.file\");\n"
                + "        if (outFile != null && !outFile.isEmpty() && lastWorkerId != null) {\n"
                + "            Files.write(Paths.get(outFile), lastWorkerId.getBytes(StandardCharsets.UTF_8));\n"
                + "        }\n"
                + "        System.out.println(\"WORKER_ID=\" + lastWorkerId);\n"
                + "    }\n"
                + "}\n";

        // Keep extfw on bootclasspath (-Xbootclasspath/a) so ParentLastUserClassLoader does not
        // reload extfw.PreCreatedPool between warm sessions, while app.* stays in pool-classes.
        Path extfwClasses = dir.resolve("extfw-classes");
        Path poolClasses = dir.resolve("pool-classes");
        compileSources(extfwClasses, Map.of("extfw/PreCreatedPool.java", preCreatedPoolSrc), null);
        compileSources(poolClasses, Map.of("app/ShortTimeoutRaceFixture.java", fixtureSrc),
                extfwClasses.toAbsolutePath().toString());

        boolean[] isShadow = new boolean[1];
        Path agentJar = resolveAgentJar(dir, isShadow);
        String cp = buildSubprocessClasspath(poolClasses, isShadow[0]);
        String javaExe = Path.of(System.getProperty("java.home"), "bin", "java").toString();

        Path warmHome = dir.resolve("warm-home");
        Path worker1File = dir.resolve("worker1.txt");
        Path worker4File = dir.resolve("worker4.txt");
        Files.createDirectories(warmHome);

        List<String> serverCmd = Arrays.asList(
                javaExe,
                "-XX:+UseSerialGC",
                "-XX:-UsePerfData",
                "-Xbootclasspath/a:" + extfwClasses.toAbsolutePath(),
                "-javaagent:" + agentJar.toAbsolutePath() + "=exclude=extfw/",
                "-Drewind.unmanaged=adopt",
                "-Dtest.worker1.file=" + worker1File.toAbsolutePath(),
                "-Dtest.worker4.file=" + worker4File.toAbsolutePath(),
                "-cp", cp,
                "dev.rewind.agent.RewindRunner",
                "--server"
        );
        ProcessBuilder pb = new ProcessBuilder(serverCmd);
        pb.redirectError(dir.resolve("warm-server.stderr.log").toFile());
        pb.environment().put("REWIND_HOME", warmHome.toAbsolutePath().toString());
        Process proc = pb.start();

        try (BufferedWriter stdin = new BufferedWriter(
                     new OutputStreamWriter(proc.getOutputStream(), StandardCharsets.UTF_8));
             BufferedReader stdout = new BufferedReader(
                     new InputStreamReader(proc.getInputStream(), StandardCharsets.UTF_8))) {

            stdin.write("{\"op\":\"ping\"}\n");
            stdin.flush();
            String pongLine = stdout.readLine();
            assertNotNull(pongLine, "Expected pong response");
            assertEquals("pong", RewindRunner.parseFlatJsonObject(pongLine).get("op"));

            // Run 1: initialize PreCreatedPool outside instrumentation before Run 2 starts
            Path run1Dir = dir.resolve("run1-warmup");
            Files.createDirectories(run1Dir);
            String run1Cfg = "{"
                    + "\"protocolVersion\":1,"
                    + "\"runId\":\"pool-warmup\","
                    + "\"runDir\":\"" + escapeJson(run1Dir.toAbsolutePath().toString()) + "\","
                    + "\"mode\":\"run\","
                    + "\"strategy\":\"pct\","
                    + "\"seed\":1,"
                    + "\"depth\":3,"
                    + "\"maxSteps\":5000,"
                    + "\"queueDelayMaxMs\":0,"
                    + "\"unmanagedPolicy\":\"adopt\","
                    + "\"target\":\"app.ShortTimeoutRaceFixture#warmUpExternalPool\","
                    + "\"targetKind\":\"method\""
                    + "}";
            Map<String, Object> run1Res = sendWarmRun(stdin, stdout, run1Cfg, "run1-warmup");
            assertEquals("pass", run1Res.get("status"), "Warmup failed: " + run1Res);
            assertTrue(Files.isRegularFile(worker1File), "Warmup did not record WORKER_1");
            String worker1Id = Files.readString(worker1File, StandardCharsets.UTF_8).trim();
            assertTrue(worker1Id.startsWith("fw-precreated-worker@"), "Unexpected worker1Id: " + worker1Id);

            // Run 2: sweep seeds with queueDelayMaxMs=100 to observe both fail and pass without unmanaged_error
            Path failRunDir = null;
            long failSeed = -1L;
            String failHash = null;
            boolean sawPass = false;

            for (long seed = 1; seed <= 40; seed++) {
                Path seedDir = dir.resolve("run2-seed-" + seed);
                Files.createDirectories(seedDir);
                String run2Cfg = "{"
                        + "\"protocolVersion\":1,"
                        + "\"runId\":\"race-seed-" + seed + "\","
                        + "\"runDir\":\"" + escapeJson(seedDir.toAbsolutePath().toString()) + "\","
                        + "\"mode\":\"run\","
                        + "\"strategy\":\"pct\","
                        + "\"seed\":" + seed + ","
                        + "\"depth\":3,"
                        + "\"maxSteps\":5000,"
                        + "\"queueDelayMaxMs\":100,"
                        + "\"unmanagedPolicy\":\"adopt\","
                        + "\"target\":\"app.ShortTimeoutRaceFixture#raceShortTimeout\","
                        + "\"targetKind\":\"method\""
                        + "}";
                Map<String, Object> seedRes = sendWarmRun(stdin, stdout, run2Cfg, "seed-" + seed);
                String status = String.valueOf(seedRes.get("status"));
                assertNotEquals("unmanaged_error", status,
                        "Unexpected unmanaged_error on seed " + seed + ": " + seedRes);
                if ("fail".equals(status) && failRunDir == null) {
                    failRunDir = seedDir;
                    failSeed = seed;
                    failHash = String.valueOf(seedRes.get("eventHash"));
                } else if ("pass".equals(status)) {
                    sawPass = true;
                }
                if (failRunDir != null && sawPass && seed >= 10) {
                    break;
                }
            }

            assertNotNull(failRunDir, "Expected at least one fail run in seeds 1..40 with queueDelayMaxMs=100");
            assertTrue(sawPass, "Expected at least one pass run in seeds 1..40 with queueDelayMaxMs=100");

            Map<String, Object> failWorkerResult = readWorkerResult(failRunDir);
            assertEquals("fail", failWorkerResult.get("status"));
            assertEquals(0L, ((Number) failWorkerResult.get("unmanagedThreadsObserved")).longValue());
            assertTrue(((Number) failWorkerResult.get("adoptedThreadsCount")).intValue() >= 1,
                    "Expected adoptedThreadsCount >= 1: " + failWorkerResult);
            assertEquals(100L, ((Number) failWorkerResult.get("queueDelayMaxMs")).longValue());

            String failEventsRaw = Files.readString(failRunDir.resolve("events.jsonl"), StandardCharsets.UTF_8);
            assertTrue(failEventsRaw.contains("\"op\":\"ADOPT\""),
                    "Expected ADOPT in failing events.jsonl:\n" + failEventsRaw);
            assertTrue(failEventsRaw.contains("\"op\":\"QUEUE_DELAY\""),
                    "Expected QUEUE_DELAY in failing events.jsonl:\n" + failEventsRaw);
            assertTrue(failEventsRaw.contains("delay_ns="),
                    "Expected delay_ns= in failing events.jsonl:\n" + failEventsRaw);

            // Run 3: deterministic replay of the failing run
            Path replayDir = dir.resolve("run3-replay");
            Files.createDirectories(replayDir);
            Path failSched = failRunDir.resolve("schedule.bin");
            assertTrue(Files.isRegularFile(failSched), "Missing failing schedule.bin at " + failSched);
            String replayCfg = "{"
                    + "\"protocolVersion\":1,"
                    + "\"runId\":\"race-replay\","
                    + "\"runDir\":\"" + escapeJson(replayDir.toAbsolutePath().toString()) + "\","
                    + "\"mode\":\"replay\","
                    + "\"parentSchedulePath\":\"" + escapeJson(failSched.toAbsolutePath().toString()) + "\","
                    + "\"strategy\":\"pct\","
                    + "\"seed\":" + failSeed + ","
                    + "\"depth\":3,"
                    + "\"maxSteps\":5000,"
                    + "\"queueDelayMaxMs\":100,"
                    + "\"unmanagedPolicy\":\"adopt\","
                    + "\"target\":\"app.ShortTimeoutRaceFixture#raceShortTimeout\","
                    + "\"targetKind\":\"method\""
                    + "}";
            Map<String, Object> replayRes = sendWarmRun(stdin, stdout, replayCfg, "run3-replay");
            String replayEventsRaw = Files.readString(replayDir.resolve("events.jsonl"), StandardCharsets.UTF_8);
            assertEquals("fail", replayRes.get("status"),
                    "Replay failed with unexpected status: replayRes=" + replayRes
                            + "\nfailResult=" + failWorkerResult
                            + "\nfailEvents=\n" + failEventsRaw
                            + "\nreplayEvents=\n" + replayEventsRaw);
            assertEquals(failHash, String.valueOf(replayRes.get("eventHash")),
                    "Replay of failing queue-delayed run must produce identical eventHash");

            // Run 4: zeroDelayCheck reuses the exact same pre-created OS worker thread
            Path reuseDir = dir.resolve("run4-reuse");
            Files.createDirectories(reuseDir);
            String reuseCfg = "{"
                    + "\"protocolVersion\":1,"
                    + "\"runId\":\"pool-reuse\","
                    + "\"runDir\":\"" + escapeJson(reuseDir.toAbsolutePath().toString()) + "\","
                    + "\"mode\":\"run\","
                    + "\"strategy\":\"pct\","
                    + "\"seed\":1,"
                    + "\"depth\":3,"
                    + "\"maxSteps\":5000,"
                    + "\"queueDelayMaxMs\":0,"
                    + "\"unmanagedPolicy\":\"adopt\","
                    + "\"target\":\"app.ShortTimeoutRaceFixture#zeroDelayCheck\","
                    + "\"targetKind\":\"method\""
                    + "}";
            Map<String, Object> reuseRes = sendWarmRun(stdin, stdout, reuseCfg, "run4-reuse");
            assertEquals("pass", reuseRes.get("status"), "Reuse run failed: " + reuseRes);
            assertEquals(0L, ((Number) reuseRes.get("unmanagedThreadsObserved")).longValue());
            assertTrue(Files.isRegularFile(worker4File), "Reuse run did not record WORKER_ID");
            String worker4Id = Files.readString(worker4File, StandardCharsets.UTF_8).trim();
            assertEquals(worker1Id, worker4Id,
                    "Expected exact same pre-created pool OS worker thread to be reused across sessions");

            stdin.write("{\"op\":\"shutdown\"}\n");
            stdin.flush();
            String shutLine = stdout.readLine();
            assertNotNull(shutLine, "Expected shutdown response");
            assertEquals("shutdown", RewindRunner.parseFlatJsonObject(shutLine).get("op"));
            assertTrue(proc.waitFor(30, TimeUnit.SECONDS), "Warm server did not exit within timeout");
            assertEquals(0, proc.exitValue());
        } finally {
            if (proc.isAlive()) {
                proc.destroyForcibly();
            }
        }
    }

    // -------------------------------------------------------------------------
    // 2. CompletableFuture missing methods & canonical CF_* chain events
    // -------------------------------------------------------------------------

    @Test
    void completableFutureMissingMethodsAndCanonicalChainEvents(@TempDir Path dir) throws Exception {
        Path runDir = dir.resolve("cf-run");
        Path replayDir = dir.resolve("cf-replay");

        SessionResult runRes = executeCompletableFutureChainSession(runDir, Mode.RUN, null, null);
        assertEquals("pass", runRes.status,
                () -> "RUN failed: " + (runRes.failure != null ? runRes.failure.message : runRes.status));
        assertTrue(runRes.eventCount > 0);

        Path eventsPath = runDir.resolve("events.jsonl");
        String rawEvents = Files.readString(eventsPath, StandardCharsets.UTF_8);
        assertTrue(rawEvents.contains("\"op\":\"CF_REGISTER\""), "Missing CF_REGISTER in events.jsonl");
        assertTrue(rawEvents.contains("\"op\":\"CF_COMPLETE\""), "Missing CF_COMPLETE in events.jsonl");
        assertTrue(rawEvents.contains("\"op\":\"CF_CALLBACK_START\""), "Missing CF_CALLBACK_START in events.jsonl");
        assertTrue(rawEvents.contains("\"op\":\"CF_CALLBACK_END\""), "Missing CF_CALLBACK_END in events.jsonl");

        List<CanonicalEvent> events = EventLog.readAll(eventsPath);
        Map<String, Integer> registerIdx = new LinkedHashMap<>();
        Map<String, Integer> startIdx = new LinkedHashMap<>();
        Map<String, Integer> endIdx = new LinkedHashMap<>();
        Set<String> completedChains = new LinkedHashSet<>();

        for (int i = 0; i < events.size(); i++) {
            CanonicalEvent ev = events.get(i);
            if ("CF_REGISTER".equals(ev.op)) {
                assertTrue(ev.res.startsWith("chain=C"), "Expected chain=C... in CF_REGISTER res: " + ev.res);
                assertTrue(ev.detail.contains("reg_tid="), "Expected reg_tid= in CF_REGISTER detail: " + ev.detail);
                registerIdx.putIfAbsent(ev.res, i);
            } else if ("CF_COMPLETE".equals(ev.op)) {
                assertTrue(ev.res.startsWith("chain=C"), "Expected chain=C... in CF_COMPLETE res: " + ev.res);
                assertTrue(ev.detail.contains("complete_tid="), "Expected complete_tid= in CF_COMPLETE detail: " + ev.detail);
                completedChains.add(ev.res);
            } else if ("CF_CALLBACK_START".equals(ev.op)) {
                assertTrue(ev.res.startsWith("chain=C"), "Expected chain=C... in CF_CALLBACK_START res: " + ev.res);
                assertTrue(ev.detail.contains("reg_tid="), "Expected reg_tid= in CF_CALLBACK_START detail: " + ev.detail);
                assertTrue(ev.detail.contains("complete_tid="),
                        "Expected complete_tid= in CF_CALLBACK_START detail: " + ev.detail);
                assertTrue(ev.detail.contains("exec_tid="), "Expected exec_tid= in CF_CALLBACK_START detail: " + ev.detail);
                startIdx.putIfAbsent(ev.res, i);
            } else if ("CF_CALLBACK_END".equals(ev.op)) {
                assertTrue(ev.res.startsWith("chain=C"), "Expected chain=C... in CF_CALLBACK_END res: " + ev.res);
                assertTrue(ev.detail.contains("exec_tid="), "Expected exec_tid= in CF_CALLBACK_END detail: " + ev.detail);
                endIdx.putIfAbsent(ev.res, i);
            }
        }

        assertFalse(registerIdx.isEmpty(), "Expected CF_REGISTER chain entries");
        assertFalse(completedChains.isEmpty(), "Expected CF_COMPLETE chain entries");
        assertFalse(startIdx.isEmpty(), "Expected CF_CALLBACK_START chain entries");
        assertFalse(endIdx.isEmpty(), "Expected CF_CALLBACK_END chain entries");

        int matchedFullChains = 0;
        for (Map.Entry<String, Integer> entry : startIdx.entrySet()) {
            String chain = entry.getKey();
            Integer regPos = registerIdx.get(chain);
            Integer endPos = endIdx.get(chain);
            assertNotNull(regPos, "Missing CF_REGISTER for " + chain);
            assertNotNull(endPos, "Missing CF_CALLBACK_END for " + chain);
            assertTrue(regPos < entry.getValue(), "CF_REGISTER must precede CF_CALLBACK_START for " + chain);
            assertTrue(entry.getValue() < endPos, "CF_CALLBACK_START must precede CF_CALLBACK_END for " + chain);
            matchedFullChains++;
        }
        assertTrue(matchedFullChains >= 5, "Expected multiple canonical CF_* chains, got " + matchedFullChains);

        SessionResult replayRes = executeCompletableFutureChainSession(
                replayDir, Mode.REPLAY, runDir.resolve("schedule.bin"), eventsPath);
        assertEquals("pass", replayRes.status,
                () -> "REPLAY failed: " + (replayRes.failure != null ? replayRes.failure.message : replayRes.status));
        assertEquals(runRes.eventHash, replayRes.eventHash,
                "REPLAY of CompletableFuture combinators/timeouts must produce bit-identical eventHash");
    }

    private static SessionResult executeCompletableFutureChainSession(
            Path runDir,
            Mode mode,
            Path parentSchedule,
            Path parentEvents
    ) throws Exception {
        SessionConfig cfg = new SessionConfig();
        cfg.runDir = runDir;
        cfg.mode = mode;
        cfg.seed = 131L;
        cfg.unmanagedBlockMs = 500L;
        cfg.parentSchedulePath = parentSchedule;
        cfg.parentEventsPath = parentEvents;

        RewindScheduler sched = RewindScheduler.startSession(cfg);
        Throwable err = null;
        SessionResult res;
        try {
            RewindExecutor pool = new RewindExecutor(2, null);
            try {
                // 1) exceptionally / exceptionallyAsync / exceptionallyCompose
                RewindCompletableFuture<String> fEx = new RewindCompletableFuture<>();
                CompletableFuture<String> recovered = fEx.exceptionally(t -> "rec:" + t.getMessage());
                fEx.completeExceptionally(new IllegalStateException("boom"));
                assertEquals("rec:boom", recovered.join());

                RewindCompletableFuture<String> fExAsync = new RewindCompletableFuture<>();
                CompletableFuture<String> recoveredAsync =
                        fExAsync.exceptionallyAsync(t -> "async:" + t.getMessage(), pool);
                fExAsync.completeExceptionally(new RuntimeException("oops"));
                assertEquals("async:oops", recoveredAsync.join());

                RewindCompletableFuture<String> fExCompose = new RewindCompletableFuture<>();
                CompletableFuture<String> recoveredCompose =
                        fExCompose.exceptionallyCompose(t -> RewindHooks.cfCompletedFuture("comp:" + t.getMessage()));
                fExCompose.completeExceptionally(new RuntimeException("bad"));
                assertEquals("comp:bad", recoveredCompose.join());

                // 2) thenCombine / thenCombineAsync / thenAcceptBoth / runAfterBoth
                RewindCompletableFuture<String> c1 = new RewindCompletableFuture<>();
                RewindCompletableFuture<String> c2 = new RewindCompletableFuture<>();
                CompletableFuture<String> combinedWithCompleted =
                        c1.thenCombine(CompletableFuture.completedFuture("B"), (a, b) -> a + "+" + b);
                CompletableFuture<String> combinedAsync =
                        c1.thenCombineAsync(c2, (a, b) -> a + ":" + b, pool);
                AtomicReference<String> bothAccepted = new AtomicReference<>();
                CompletableFuture<Void> acceptBoth =
                        c1.thenAcceptBoth(c2, (a, b) -> bothAccepted.set(a + "&" + b));
                AtomicBoolean afterBothRan = new AtomicBoolean(false);
                CompletableFuture<Void> runAfterBoth =
                        c1.runAfterBoth(CompletableFuture.completedFuture("Z"), () -> afterBothRan.set(true));

                c1.complete("A");
                c2.complete("C");
                assertEquals("A+B", combinedWithCompleted.join());
                assertEquals("A:C", combinedAsync.join());
                acceptBoth.join();
                runAfterBoth.join();
                assertEquals("A&C", bothAccepted.get());
                assertTrue(afterBothRan.get());

                // 3) applyToEither / acceptEither / runAfterEither
                RewindCompletableFuture<String> e1 = new RewindCompletableFuture<>();
                RewindCompletableFuture<String> e2 = new RewindCompletableFuture<>();
                CompletableFuture<String> applyEither = e1.applyToEither(e2, v -> "win:" + v);
                AtomicReference<String> acceptEitherVal = new AtomicReference<>();
                CompletableFuture<Void> acceptEither = e1.acceptEither(e2, acceptEitherVal::set);
                AtomicBoolean runEitherFlag = new AtomicBoolean(false);
                CompletableFuture<Void> runEither = e1.runAfterEither(e2, () -> runEitherFlag.set(true));
                e1.complete("first");
                e2.complete("second");
                assertEquals("win:first", applyEither.join());
                acceptEither.join();
                runEither.join();
                assertEquals("first", acceptEitherVal.get());
                assertTrue(runEitherFlag.get());

                // 4) orTimeout expires with TimeoutException under virtual time
                RewindCompletableFuture<String> timedOut = new RewindCompletableFuture<>();
                timedOut.orTimeout(20L, TimeUnit.MILLISECONDS);
                ExecutionException timeoutEx = assertThrows(ExecutionException.class, timedOut::get);
                assertInstanceOf(TimeoutException.class, timeoutEx.getCause());

                // 5) orTimeout cancels cleanly when completed within 5ms virtual time
                RewindCompletableFuture<String> early = new RewindCompletableFuture<>();
                early.orTimeout(20L, TimeUnit.MILLISECONDS);
                RewindThread completer = new RewindThread(() -> {
                    try {
                        RewindHooks.threadSleep(5L, "ManagedAsyncBoundaryTest.java", 440);
                    } catch (InterruptedException ignored) {
                    }
                    early.complete("early-ok");
                });
                completer.start();
                assertEquals("early-ok", early.join());
                RewindHooks.threadJoin(completer, "ManagedAsyncBoundaryTest.java", 445);

                // 6) completeOnTimeout completes with fallback value under virtual time
                RewindCompletableFuture<String> fallback = new RewindCompletableFuture<>();
                fallback.completeOnTimeout("timed-out", 20L, TimeUnit.MILLISECONDS);
                assertEquals("timed-out", fallback.join());
            } finally {
                pool.shutdownNow();
            }
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            res = sched.endSession(err);
        }
        return res;
    }

    // -------------------------------------------------------------------------
    // 3. Mockito observation points reproduce verify() race & InOrder/Captor
    // -------------------------------------------------------------------------

    @Test
    void mockitoObservationPointsReproduceVerifyRace(@TempDir Path dir) throws Exception {
        String mockitoFixtureSrc = ""
                + "package app;\n"
                + "import org.mockito.ArgumentCaptor;\n"
                + "import org.mockito.InOrder;\n"
                + "import org.mockito.Mockito;\n"
                + "import java.util.Arrays;\n"
                + "import java.util.List;\n"
                + "import java.util.concurrent.CompletableFuture;\n"
                + "import java.util.concurrent.CountDownLatch;\n"
                + "import java.util.concurrent.ExecutorService;\n"
                + "import java.util.concurrent.Executors;\n"
                + "public final class MockitoRaceFixture {\n"
                + "    public interface Listener {\n"
                + "        void onEvent(String event);\n"
                + "    }\n"
                + "    public static void racingVerify() {\n"
                + "        Listener listener = Mockito.mock(Listener.class);\n"
                + "        ExecutorService pool = Executors.newSingleThreadExecutor();\n"
                + "        try {\n"
                + "            CompletableFuture<Void> f = CompletableFuture.runAsync(() -> {\n"
                + "                int work = 0;\n"
                + "                for (int i = 0; i < 4; i++) {\n"
                + "                    work += i;\n"
                + "                }\n"
                + "                if (work >= 0) {\n"
                + "                    listener.onEvent(\"done\");\n"
                + "                }\n"
                + "            }, pool);\n"
                + "            Mockito.verify(listener).onEvent(\"done\");\n"
                + "            f.join();\n"
                + "        } finally {\n"
                + "            pool.shutdownNow();\n"
                + "        }\n"
                + "    }\n"
                + "    public static void cleanObserveCheck() {\n"
                + "        Listener listener = Mockito.mock(Listener.class);\n"
                + "        ExecutorService pool = Executors.newFixedThreadPool(2);\n"
                + "        CountDownLatch hold = new CountDownLatch(1);\n"
                + "        try {\n"
                + "            CompletableFuture<Void> firstDone = CompletableFuture.runAsync(() -> {\n"
                + "                listener.onEvent(\"first\");\n"
                + "                listener.onEvent(\"second\");\n"
                + "            }, pool);\n"
                + "            firstDone.join();\n"
                + "            CompletableFuture<Void> bg = CompletableFuture.runAsync(() -> {\n"
                + "                try {\n"
                + "                    hold.await();\n"
                + "                } catch (InterruptedException ignored) {\n"
                + "                }\n"
                + "            }, pool);\n"
                + "            InOrder inOrder = Mockito.inOrder(listener);\n"
                + "            ArgumentCaptor<String> captor = ArgumentCaptor.forClass(String.class);\n"
                + "            inOrder.verify(listener, Mockito.times(2)).onEvent(captor.capture());\n"
                + "            List<String> values = captor.getAllValues();\n"
                + "            if (!Arrays.asList(\"first\", \"second\").equals(values)) {\n"
                + "                throw new AssertionError(\"Unexpected captured values: \" + values);\n"
                + "            }\n"
                + "            inOrder.verifyNoMoreInteractions();\n"
                + "            hold.countDown();\n"
                + "            bg.join();\n"
                + "        } finally {\n"
                + "            hold.countDown();\n"
                + "            pool.shutdownNow();\n"
                + "        }\n"
                + "    }\n"
                + "}\n";

        Path mockitoClasses = dir.resolve("mockito-classes");
        compileSources(mockitoClasses,
                Map.of("app/MockitoRaceFixture.java", mockitoFixtureSrc),
                collectJarClasspathEntries());

        boolean[] isShadow = new boolean[1];
        Path agentJar = resolveAgentJar(dir, isShadow);
        String cp = buildSubprocessClasspath(mockitoClasses, isShadow[0]);
        String javaExe = Path.of(System.getProperty("java.home"), "bin", "java").toString();

        Path warmHome = dir.resolve("mockito-warm-home");
        Files.createDirectories(warmHome);

        ProcessBuilder pb = new ProcessBuilder(
                javaExe,
                "-XX:+UseSerialGC",
                "-XX:-UsePerfData",
                "-javaagent:" + agentJar.toAbsolutePath(),
                "-cp", cp,
                "dev.rewind.agent.RewindRunner",
                "--server"
        );
        pb.environment().put("REWIND_HOME", warmHome.toAbsolutePath().toString());
        Process proc = pb.start();

        try (BufferedWriter stdin = new BufferedWriter(
                     new OutputStreamWriter(proc.getOutputStream(), StandardCharsets.UTF_8));
             BufferedReader stdout = new BufferedReader(
                     new InputStreamReader(proc.getInputStream(), StandardCharsets.UTF_8))) {

            stdin.write("{\"op\":\"ping\"}\n");
            stdin.flush();
            assertNotNull(stdout.readLine(), "Expected pong response");

            Path failDir = null;
            long failSeed = -1L;
            String failHash = null;
            boolean sawPass = false;
            boolean sawObserve = false;

            for (long seed = 1; seed <= 30; seed++) {
                Path runDir = dir.resolve("mockito-seed-" + seed);
                Files.createDirectories(runDir);
                String cfg = "{"
                        + "\"protocolVersion\":1,"
                        + "\"runId\":\"mockito-race-" + seed + "\","
                        + "\"runDir\":\"" + escapeJson(runDir.toAbsolutePath().toString()) + "\","
                        + "\"mode\":\"run\","
                        + "\"strategy\":\"pct\","
                        + "\"seed\":" + seed + ","
                        + "\"depth\":3,"
                        + "\"maxSteps\":10000,"
                        + "\"granularity\":\"full\","
                        + "\"preemptOn\":\"line\","
                        + "\"target\":\"app.MockitoRaceFixture#racingVerify\","
                        + "\"targetKind\":\"method\""
                        + "}";
                Map<String, Object> res = sendWarmRun(stdin, stdout, cfg, "mockito-seed-" + seed);
                String status = String.valueOf(res.get("status"));
                assertTrue("pass".equals(status) || "fail".equals(status),
                        "Unexpected status on mockito seed " + seed + ": " + res);
                Path evFile = runDir.resolve("events.jsonl");
                if (Files.isRegularFile(evFile)
                        && Files.readString(evFile, StandardCharsets.UTF_8).contains("\"op\":\"OBSERVE\"")) {
                    sawObserve = true;
                }
                if ("fail".equals(status) && failDir == null) {
                    failDir = runDir;
                    failSeed = seed;
                    failHash = String.valueOf(res.get("eventHash"));
                } else if ("pass".equals(status)) {
                    sawPass = true;
                }
                if (failDir != null && sawPass && sawObserve && seed >= 8) {
                    break;
                }
            }

            assertNotNull(failDir, "Expected Mockito verify() race to reproduce at least one fail in seeds 1..30");
            assertTrue(sawObserve, "Expected OBSERVE events in racingVerify events.jsonl");

            // Replay the failing run deterministically
            Path replayDir = dir.resolve("mockito-replay");
            Files.createDirectories(replayDir);
            String replayCfg = "{"
                    + "\"protocolVersion\":1,"
                    + "\"runId\":\"mockito-replay\","
                    + "\"runDir\":\"" + escapeJson(replayDir.toAbsolutePath().toString()) + "\","
                    + "\"mode\":\"replay\","
                    + "\"parentSchedulePath\":\"" + escapeJson(failDir.resolve("schedule.bin").toAbsolutePath().toString()) + "\","
                    + "\"strategy\":\"pct\","
                    + "\"seed\":" + failSeed + ","
                    + "\"depth\":3,"
                    + "\"maxSteps\":10000,"
                    + "\"granularity\":\"full\","
                    + "\"preemptOn\":\"line\","
                    + "\"target\":\"app.MockitoRaceFixture#racingVerify\","
                    + "\"targetKind\":\"method\""
                    + "}";
            Map<String, Object> replayRes = sendWarmRun(stdin, stdout, replayCfg, "mockito-replay");
            assertEquals("fail", replayRes.get("status"));
            assertEquals(failHash, String.valueOf(replayRes.get("eventHash")),
                    "Mockito verify() race replay must produce identical eventHash");

            // Verify InOrder + ArgumentCaptor observation points without breaking Mockito/ByteBuddy
            Path cleanDir = dir.resolve("mockito-clean-observe");
            Files.createDirectories(cleanDir);
            String cleanCfg = "{"
                    + "\"protocolVersion\":1,"
                    + "\"runId\":\"mockito-clean\","
                    + "\"runDir\":\"" + escapeJson(cleanDir.toAbsolutePath().toString()) + "\","
                    + "\"mode\":\"run\","
                    + "\"strategy\":\"pct\","
                    + "\"seed\":1,"
                    + "\"depth\":3,"
                    + "\"maxSteps\":10000,"
                    + "\"granularity\":\"full\","
                    + "\"preemptOn\":\"line\","
                    + "\"target\":\"app.MockitoRaceFixture#cleanObserveCheck\","
                    + "\"targetKind\":\"method\""
                    + "}";
            Map<String, Object> cleanRes = sendWarmRun(stdin, stdout, cleanCfg, "mockito-clean");
            assertEquals("pass", cleanRes.get("status"), "cleanObserveCheck failed: " + cleanRes);
            String cleanEvents = Files.readString(cleanDir.resolve("events.jsonl"), StandardCharsets.UTF_8);
            assertTrue(cleanEvents.contains("\"op\":\"OBSERVE\""),
                    "Expected OBSERVE events for InOrder/ArgumentCaptor:\n" + cleanEvents);
            assertTrue(cleanEvents.contains("mockito:InOrder.") || cleanEvents.contains("mockito:Mockito.inOrder"),
                    "Expected InOrder observation detail in events.jsonl");
            assertTrue(cleanEvents.contains("mockito:ArgumentCaptor."),
                    "Expected ArgumentCaptor observation detail in events.jsonl");

            stdin.write("{\"op\":\"shutdown\"}\n");
            stdin.flush();
            assertNotNull(stdout.readLine(), "Expected shutdown response");
            assertTrue(proc.waitFor(30, TimeUnit.SECONDS), "Mockito warm server did not exit within timeout");
            assertEquals(0, proc.exitValue());
        } finally {
            if (proc.isAlive()) {
                proc.destroyForcibly();
            }
        }
    }

    // -------------------------------------------------------------------------
    // 4. Custom executor descriptor JSON & .properties drive schedule points
    // -------------------------------------------------------------------------

    @Test
    void customExecutorDescriptorJsonAndPropertiesDriveDeterministicSchedulePoints(@TempDir Path dir)
            throws Exception {
        String rawStarterSrc = ""
                + "package customfw;\n"
                + "import java.util.concurrent.BlockingQueue;\n"
                + "import java.util.concurrent.LinkedBlockingQueue;\n"
                + "public final class RawWorkerStarter {\n"
                + "    private static final Object POISON = new Object();\n"
                + "    private final BlockingQueue<Object> queue = new LinkedBlockingQueue<>();\n"
                + "    private volatile boolean stopped = false;\n"
                + "    private final Thread worker;\n"
                + "    public RawWorkerStarter(final MyAsyncBus bus) {\n"
                + "        this.worker = new Thread(() -> {\n"
                + "            while (!stopped) {\n"
                + "                try {\n"
                + "                    Object item = queue.take();\n"
                + "                    if (item == POISON) {\n"
                + "                        break;\n"
                + "                    }\n"
                + "                    bus.dispatchOne((MyAsyncBus.Job) item);\n"
                + "                } catch (InterruptedException ignored) {\n"
                + "                    if (stopped) {\n"
                + "                        break;\n"
                + "                    }\n"
                + "                }\n"
                + "            }\n"
                + "        }, \"custom-bus-worker\");\n"
                + "        this.worker.setDaemon(true);\n"
                + "        this.worker.start();\n"
                + "    }\n"
                + "    public void offer(Object item) {\n"
                + "        queue.offer(item);\n"
                + "    }\n"
                + "    public void stop() {\n"
                + "        stopped = true;\n"
                + "        queue.offer(POISON);\n"
                + "    }\n"
                + "}\n";

        String myAsyncBusSrc = ""
                + "package customfw;\n"
                + "public final class MyAsyncBus {\n"
                + "    public static final class Job {\n"
                + "        public final Runnable task;\n"
                + "        public Job(Runnable task) {\n"
                + "            this.task = task;\n"
                + "        }\n"
                + "    }\n"
                + "    private final RawWorkerStarter starter;\n"
                + "    public MyAsyncBus() {\n"
                + "        this.starter = new RawWorkerStarter(this);\n"
                + "    }\n"
                + "    public void enqueue(Job job) {\n"
                + "        starter.offer(job);\n"
                + "    }\n"
                + "    public void dispatchOne(Job job) {\n"
                + "        job.task.run();\n"
                + "    }\n"
                + "    public void shutdown() {\n"
                + "        starter.stop();\n"
                + "    }\n"
                + "}\n";

        String fixtureSrc = ""
                + "package app;\n"
                + "import customfw.MyAsyncBus;\n"
                + "import java.util.concurrent.CountDownLatch;\n"
                + "import java.util.concurrent.atomic.AtomicInteger;\n"
                + "public final class CustomBusFixture {\n"
                + "    public static void runBus() throws Exception {\n"
                + "        MyAsyncBus bus = new MyAsyncBus();\n"
                + "        try {\n"
                + "            AtomicInteger completed = new AtomicInteger(0);\n"
                + "            for (int i = 0; i < 4; i++) {\n"
                + "                CountDownLatch latch = new CountDownLatch(1);\n"
                + "                bus.enqueue(new MyAsyncBus.Job(() -> {\n"
                + "                    completed.incrementAndGet();\n"
                + "                    latch.countDown();\n"
                + "                }));\n"
                + "                latch.await();\n"
                + "            }\n"
                + "            if (completed.get() != 4) {\n"
                + "                throw new AssertionError(\"Expected 4 completed jobs, got \" + completed.get());\n"
                + "            }\n"
                + "        } finally {\n"
                + "            bus.shutdown();\n"
                + "        }\n"
                + "    }\n"
                + "}\n";

        Path customClasses = dir.resolve("custom-classes");
        Map<String, String> sources = new LinkedHashMap<>();
        sources.put("customfw/RawWorkerStarter.java", rawStarterSrc);
        sources.put("customfw/MyAsyncBus.java", myAsyncBusSrc);
        sources.put("app/CustomBusFixture.java", fixtureSrc);
        compileSources(customClasses, sources, null);

        Path jsonDescFile = dir.resolve("custom-executors.json");
        String jsonDesc = "{\n"
                + "  \"version\": 1,\n"
                + "  \"executors\": [\n"
                + "    {\n"
                + "      \"id\": \"custom-async-bus\",\n"
                + "      \"owner\": \"customfw/MyAsyncBus\",\n"
                + "      \"matchSubclasses\": false,\n"
                + "      \"asyncDispatch\": true,\n"
                + "      \"submit\": [\"enqueue(Lcustomfw/MyAsyncBus$Job;)V\"],\n"
                + "      \"run\": [\"dispatchOne(Lcustomfw/MyAsyncBus$Job;)V\"]\n"
                + "    }\n"
                + "  ]\n"
                + "}\n";
        Files.writeString(jsonDescFile, jsonDesc, StandardCharsets.UTF_8);

        boolean[] isShadow = new boolean[1];
        Path agentJar = resolveAgentJar(dir, isShadow);
        String cp = buildSubprocessClasspath(customClasses, isShadow[0]);

        Path runDir = dir.resolve("custom-bus-run");
        Path homeDir = dir.resolve("custom-bus-home");
        String cfgJson = "{"
                + "\"protocolVersion\":1,"
                + "\"runId\":\"custom-bus-1\","
                + "\"runDir\":\"" + escapeJson(runDir.toAbsolutePath().toString()) + "\","
                + "\"mode\":\"run\","
                + "\"strategy\":\"pct\","
                + "\"seed\":7,"
                + "\"depth\":3,"
                + "\"maxSteps\":5000,"
                + "\"queueDelayMaxMs\":40,"
                + "\"unmanagedPolicy\":\"adopt\","
                + "\"target\":\"app.CustomBusFixture#runBus\","
                + "\"targetKind\":\"method\""
                + "}";

        // Exclude RawWorkerStarter so its background thread remains a real OS thread adopted at dispatchOne()
        Map<String, Object> result = runColdWorker(
                agentJar,
                "exclude=customfw/RawWorkerStarter",
                cp,
                runDir,
                homeDir,
                Collections.singletonList("-Drewind.executors=" + jsonDescFile.toAbsolutePath()),
                cfgJson
        );
        assertEquals("pass", result.get("status"), "Custom bus run failed: " + result);
        assertEquals(0L, ((Number) result.get("unmanagedThreadsObserved")).longValue());
        assertTrue(((Number) result.get("adoptedThreadsCount")).intValue() >= 1,
                "Expected adoptedThreadsCount >= 1: " + result);

        String eventsRaw = Files.readString(runDir.resolve("events.jsonl"), StandardCharsets.UTF_8);
        assertTrue(eventsRaw.contains("\"op\":\"ASYNC_ENQUEUE\""),
                "Missing ASYNC_ENQUEUE in events.jsonl:\n" + eventsRaw);
        assertTrue(eventsRaw.contains("\"op\":\"QUEUE_DELAY\""),
                "Missing QUEUE_DELAY in events.jsonl:\n" + eventsRaw);
        assertTrue(eventsRaw.contains("\"op\":\"ASYNC_DEQUEUE\""),
                "Missing ASYNC_DEQUEUE in events.jsonl:\n" + eventsRaw);
        assertTrue(eventsRaw.contains("\"op\":\"ADOPT\""),
                "Missing ADOPT in events.jsonl:\n" + eventsRaw);

        // Also test .properties custom descriptor loading and fingerprint change
        Path propsFile = dir.resolve("custom-executors.properties");
        String propsContent = ""
                + "custom-async-bus.owner=customfw/MyAsyncBus\n"
                + "custom-async-bus.matchSubclasses=false\n"
                + "custom-async-bus.asyncDispatch=true\n"
                + "custom-async-bus.submit=enqueue(Lcustomfw/MyAsyncBus$Job;)V\n"
                + "custom-async-bus.run=dispatchOne(Lcustomfw/MyAsyncBus$Job;)V\n";
        Files.writeString(propsFile, propsContent, StandardCharsets.UTF_8);

        ExecutorDescriptorRegistry baseline = ExecutorDescriptorRegistry.loadForTest(null);
        ExecutorDescriptorRegistry withProps = ExecutorDescriptorRegistry.loadForTest(propsFile);
        assertNotEquals(baseline.getFingerprint(), withProps.getFingerprint(),
                "Custom .properties descriptors must change registry fingerprint");
        assertNotNull(withProps.matchCallSite(
                "customfw/MyAsyncBus", "enqueue", "(Lcustomfw/MyAsyncBus$Job;)V", null));
        assertNotNull(withProps.matchMethodEntry(
                "customfw/MyAsyncBus", "dispatchOne", "(Lcustomfw/MyAsyncBus$Job;)V", null));
    }

    // -------------------------------------------------------------------------
    // 5. Executor submit tokens: rejection, nesting, external dispatch wait (A1:AS-02, A1:AS-03)
    // -------------------------------------------------------------------------

    private static final String SUBMIT_SITES_SRC = ""
            + "package asfix;\n"
            + "import java.util.concurrent.*;\n"
            + "public final class SubmitSites {\n"
            + "    public static void execute(Executor ex, Runnable r) { ex.execute(r); }\n"
            + "    public static boolean executeRejected(Executor ex, Runnable r) {\n"
            + "        try { ex.execute(r); return false; } catch (RejectedExecutionException e) { return true; }\n"
            + "    }\n"
            + "    public static final class Decorating implements Executor {\n"
            + "        private final Executor side;\n"
            + "        private final Executor target;\n"
            + "        public Decorating(Executor side, Executor target) { this.side = side; this.target = target; }\n"
            + "        public void execute(Runnable r) { side.execute(new Noop()); target.execute(r); }\n"
            + "    }\n"
            + "    static final class Noop implements Runnable { public void run() {} }\n"
            + "}\n";

    /** Loads fixture classes through {@link RewindClassTransformer}, like the agent does. */
    private static final class TransformingLoader extends java.net.URLClassLoader {
        private final RewindClassTransformer transformer = new RewindClassTransformer();

        TransformingLoader(Path classesDir) throws IOException {
            super(new java.net.URL[]{classesDir.toUri().toURL()}, ManagedAsyncBoundaryTest.class.getClassLoader());
        }

        @Override
        protected Class<?> findClass(String name) throws ClassNotFoundException {
            try (InputStream in = getResourceAsStream(name.replace('.', '/') + ".class")) {
                if (in == null) {
                    throw new ClassNotFoundException(name);
                }
                byte[] raw = in.readAllBytes();
                byte[] out = transformer.transform(this, name.replace('.', '/'), null, null, raw);
                byte[] bytes = out != null ? out : raw;
                return defineClass(name, bytes, 0, bytes.length);
            } catch (IOException e) {
                throw new ClassNotFoundException(name, e);
            }
        }
    }

    private static Class<?> loadSubmitSites(Path dir) throws Exception {
        Path classes = dir.resolve("submit-sites");
        compileSources(classes, Map.of("asfix/SubmitSites.java", SUBMIT_SITES_SRC), null);
        return new TransformingLoader(classes).loadClass("asfix.SubmitSites");
    }

    private static void submit(Class<?> sites, java.util.concurrent.Executor ex, Runnable task) throws Exception {
        try {
            sites.getMethod("execute", java.util.concurrent.Executor.class, Runnable.class).invoke(null, ex, task);
        } catch (java.lang.reflect.InvocationTargetException e) {
            throw e.getCause() instanceof Exception ? (Exception) e.getCause() : e;
        }
    }

    private static RewindScheduler startSubmitSession(Path runDir) throws IOException {
        SessionConfig cfg = new SessionConfig();
        cfg.runDir = runDir;
        cfg.seed = 7L;
        cfg.unmanagedBlockMs = 2000L;
        return RewindScheduler.startSession(cfg);
    }

    @Test
    void rejectedSubmissionLeavesNoPendingTokenAndNextSubmissionIsAttributedToItself(@TempDir Path dir)
            throws Exception {
        Class<?> sites = loadSubmitSites(dir);
        java.lang.reflect.Method executeRejected =
                sites.getMethod("executeRejected", java.util.concurrent.Executor.class, Runnable.class);

        java.util.concurrent.ThreadPoolExecutor shutDown = new java.util.concurrent.ThreadPoolExecutor(
                1, 1, 0L, TimeUnit.SECONDS, new java.util.concurrent.LinkedBlockingQueue<>());
        shutDown.shutdown();
        // Saturated pool (its only worker is parked outside the session) with a throwing handler.
        java.util.concurrent.CountDownLatch release = new java.util.concurrent.CountDownLatch(1);
        java.util.concurrent.ThreadPoolExecutor saturated = new java.util.concurrent.ThreadPoolExecutor(
                1, 1, 0L, TimeUnit.SECONDS, new java.util.concurrent.SynchronousQueue<>(),
                r -> {
                    Thread t = new Thread(r, "as02-saturated-worker");
                    t.setDaemon(true);
                    return t;
                },
                (r, pool) -> {
                    throw new java.util.concurrent.RejectedExecutionException("saturated");
                });
        java.util.concurrent.CountDownLatch parked = new java.util.concurrent.CountDownLatch(1);
        saturated.execute(() -> {
            parked.countDown();
            try {
                release.await();
            } catch (InterruptedException ignored) {
            }
        });
        assertTrue(parked.await(30, TimeUnit.SECONDS), "saturating task did not start");
        java.util.concurrent.Executor mockExecutor = org.mockito.Mockito.mock(java.util.concurrent.Executor.class);

        try {
            for (java.util.concurrent.Executor rejecting
                    : Arrays.<java.util.concurrent.Executor>asList(shutDown, saturated)) {
                RewindScheduler sched = startSubmitSession(dir.resolve("rej-" + System.identityHashCode(rejecting)));
                SessionResult res;
                Throwable err = null;
                try {
                    assertTrue((Boolean) executeRejected.invoke(null, rejecting, (Runnable) () -> { }));
                    assertFalse(sched.hasPendingAsyncWork(), "rejected submission must not stay pending");
                    // A submission whose before-hook creates no token (Mockito executor) must not inherit
                    // the rejected submission's token: that would leave a phantom pending task forever.
                    submit(sites, mockExecutor, () -> { });
                    assertFalse(sched.hasPendingAsyncWork(),
                            "a later submission picked up the rejected submission's token");
                    // A real following submission is tracked under its own token, and only until it runs.
                    List<Runnable> queued = new ArrayList<>();
                    AtomicBoolean ran = new AtomicBoolean(false);
                    submit(sites, queued::add, () -> ran.set(true));
                    assertEquals(1, queued.size());
                    assertTrue(sched.hasPendingAsyncWork(), "queued submission must be pending");
                    queued.get(0).run();
                    assertTrue(ran.get());
                    assertFalse(sched.hasPendingAsyncWork(), "no pending work once the queued task ran");
                } catch (Throwable t) {
                    err = t;
                    throw t;
                } finally {
                    res = sched.endSession(err);
                }
                assertEquals("pass", res.status, "session failed: "
                        + (res.failure != null ? res.failure.message : null));
            }
        } finally {
            release.countDown();
            saturated.shutdownNow();
        }
    }

    @Test
    void nestedSubmissionThroughDecoratingExecutorKeepsBothTokens(@TempDir Path dir) throws Exception {
        Class<?> sites = loadSubmitSites(dir);
        Class<?> decorating = sites.getClassLoader().loadClass("asfix.SubmitSites$Decorating");
        List<Runnable> sideQueue = new ArrayList<>();
        List<Runnable> targetQueue = new ArrayList<>();
        java.util.concurrent.Executor side = sideQueue::add;
        java.util.concurrent.Executor target = targetQueue::add;
        java.util.concurrent.Executor deco = (java.util.concurrent.Executor) decorating
                .getConstructor(java.util.concurrent.Executor.class, java.util.concurrent.Executor.class)
                .newInstance(side, target);

        RewindScheduler sched = startSubmitSession(dir.resolve("nested"));
        SessionResult res;
        Throwable err = null;
        AtomicBoolean ran = new AtomicBoolean(false);
        try {
            submit(sites, deco, () -> ran.set(true));
            assertEquals(1, sideQueue.size());
            assertEquals(1, targetQueue.size());
            sideQueue.get(0).run();
            // The inner side submission overwrote the outer token in the old single-slot design, so the
            // caller's task, still queued, was never counted as pending external work.
            assertTrue(sched.hasPendingAsyncWork(), "outer task is still queued and must stay pending");
            targetQueue.get(0).run();
            assertTrue(ran.get());
            assertFalse(sched.hasPendingAsyncWork(), "both tasks ran: nothing may stay pending");
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            res = sched.endSession(err);
        }
        assertEquals("pass", res.status, "session failed: "
                + (res.failure != null ? res.failure.message : null));
        List<CanonicalEvent> events = EventLog.readAll(dir.resolve("nested").resolve("events.jsonl"));
        assertEquals(2, events.stream().filter(e -> "ASYNC_ENQUEUE".equals(e.op)).count());
        assertEquals(2, events.stream().filter(e -> "ASYNC_DEQUEUE".equals(e.op)).count());
    }

    @Test
    void submissionQueuedBehindTrackedBusyWorkerDoesNotBurnExternalDispatchTimeout(@TempDir Path dir)
            throws Exception {
        Class<?> sites = loadSubmitSites(dir);
        // External pool (created outside instrumented code): core 1, max 4, unbounded queue, so it never
        // grows past one worker and later tasks queue behind the first.
        java.util.concurrent.ThreadPoolExecutor pool = new java.util.concurrent.ThreadPoolExecutor(
                1, 4, 60L, TimeUnit.SECONDS, new java.util.concurrent.LinkedBlockingQueue<>(),
                r -> {
                    Thread t = new Thread(r, "as03-external-worker");
                    t.setDaemon(true);
                    return t;
                });
        RewindScheduler sched = startSubmitSession(dir.resolve("queued")); // unmanagedBlockMs = 2000
        SessionResult res;
        Throwable err = null;
        long submitMs;
        int queuedBehind = 3;
        try {
            dev.rewind.rt.RewindCountDownLatch gate = new dev.rewind.rt.RewindCountDownLatch(1);
            dev.rewind.rt.RewindCountDownLatch done = new dev.rewind.rt.RewindCountDownLatch(queuedBehind + 1);
            long t0 = System.nanoTime();
            submit(sites, pool, () -> {
                try {
                    gate.await();
                } catch (InterruptedException e) {
                    throw new IllegalStateException(e);
                }
                done.countDown();
            });
            for (int i = 0; i < queuedBehind; i++) {
                submit(sites, pool, done::countDown);
            }
            submitMs = TimeUnit.NANOSECONDS.toMillis(System.nanoTime() - t0);
            gate.countDown();
            // Timed (virtual) polling wait rather than await(): see ledger F-NET-07 (false deadlock when the
            // only runnable work is a task the idling single worker will pick up next).
            for (int spins = 0; done.getCount() > 0 && spins < 100_000; spins++) {
                RewindHooks.threadSleep(1L, "ManagedAsyncBoundaryTest.java", 1);
            }
            assertEquals(0L, done.getCount(), "all queued tasks must run");
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            res = sched.endSession(err);
            pool.shutdownNow();
        }
        assertEquals("pass", res.status, "session failed: "
                + (res.failure != null ? res.failure.message : null));
        // Before the fix each queued submission waited the full 2000 ms for a dispatch that cannot happen
        // while the submitter holds the turn (measured: 0, 2005, 2000, 2000 ms). Now none of them waits.
        assertTrue(submitMs < 1500L, "queued submissions burned the external-dispatch timeout: " + submitMs + " ms");
    }

    @Test
    void payloadSubmitThroughDescriptorWithoutRunHookIsNeverCountedPending(@TempDir Path dir) throws Exception {
        // Shape of Vert.x runOnContext(Handler) / setTimer(long, Handler): a submit whose payload is neither a
        // Runnable nor a Callable and whose descriptor has no run hook, so no hook can ever enter its token.
        Path classes = dir.resolve("runless-bus");
        compileSources(classes, Map.of(
                "asfix/Bus.java", "package asfix;\npublic final class Bus {\n    public void post(Object job) { }\n}\n",
                "asfix/PostSite.java", "package asfix;\npublic final class PostSite {\n"
                        + "    public static void post(Bus bus, Object job) { bus.post(job); }\n}\n"), null);
        Path desc = dir.resolve("runless-executors.json");
        Files.writeString(desc, "{\"version\":1,\"executors\":[{\"id\":\"runless-bus\",\"owner\":\"asfix/Bus\","
                + "\"matchSubclasses\":false,\"asyncDispatch\":true,\"submit\":[\"post(Ljava/lang/Object;)V\"]}]}",
                StandardCharsets.UTF_8);
        String previous = System.setProperty(ExecutorDescriptorRegistry.PROP_EXECUTORS, desc.toString());
        Class<?> site;
        Class<?> bus;
        try {
            TransformingLoader loader = new TransformingLoader(classes);
            site = loader.loadClass("asfix.PostSite");
            bus = loader.loadClass("asfix.Bus");
        } finally {
            if (previous == null) {
                System.clearProperty(ExecutorDescriptorRegistry.PROP_EXECUTORS);
            } else {
                System.setProperty(ExecutorDescriptorRegistry.PROP_EXECUTORS, previous);
            }
        }
        RewindScheduler sched = startSubmitSession(dir.resolve("runless"));
        SessionResult res;
        Throwable err = null;
        try {
            site.getMethod("post", bus, Object.class).invoke(null, bus.getConstructor().newInstance(), new Object());
            assertFalse(sched.hasPendingAsyncWork(),
                    "a payload no run hook can enter must not stay pending (it disables deadlock detection)");
        } catch (Throwable t) {
            err = t;
            throw t;
        } finally {
            res = sched.endSession(err);
        }
        assertEquals("pass", res.status, "session failed: "
                + (res.failure != null ? res.failure.message : null));
        assertEquals(1, EventLog.readAll(dir.resolve("runless").resolve("events.jsonl")).stream()
                .filter(e -> "ASYNC_ENQUEUE".equals(e.op)).count(), "the submit site must still be instrumented");
    }
}
