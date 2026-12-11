package dev.rewind.agent;

import dev.rewind.rt.EventLog;
import dev.rewind.rt.EventLog.CanonicalEvent;
import dev.rewind.rt.RewindScheduler;
import dev.rewind.rt.RewindScheduler.SessionConfig;
import dev.rewind.rt.RewindScheduler.SessionResult;
import org.jacoco.agent.AgentJar;
import org.jacoco.core.analysis.Analyzer;
import org.jacoco.core.analysis.CoverageBuilder;
import org.jacoco.core.analysis.IClassCoverage;
import org.jacoco.core.data.ExecutionData;
import org.jacoco.core.data.ExecutionDataStore;
import org.jacoco.core.tools.ExecFileLoader;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import javax.tools.JavaCompiler;
import javax.tools.StandardJavaFileManager;
import javax.tools.ToolProvider;
import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStreamWriter;
import java.lang.instrument.IllegalClassFormatException;
import java.net.URI;
import java.net.URL;
import java.net.URLClassLoader;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.security.CodeSource;
import java.security.PermissionCollection;
import java.security.Permissions;
import java.security.ProtectionDomain;
import java.security.cert.Certificate;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collections;
import java.util.Enumeration;
import java.util.HashMap;
import java.util.HashSet;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.TreeMap;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.concurrent.atomic.AtomicInteger;
import java.util.jar.Attributes;
import java.util.jar.JarEntry;
import java.util.jar.JarFile;
import java.util.jar.JarOutputStream;
import java.util.jar.Manifest;
import java.util.stream.Stream;

import static org.junit.jupiter.api.Assertions.*;

/**
 * Comprehensive Track A coexistence, isolation, caller-sensitivity, and protocol test suite.
 */
public class AgentCoexistenceTest {

    // -------------------------------------------------------------------------
    // Shared helpers
    // -------------------------------------------------------------------------

    private static final class ProcessResult {
        final int exitCode;
        final String output;

        ProcessResult(int exitCode, String output) {
            this.exitCode = exitCode;
            this.output = output;
        }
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

    private static Path extractJacocoAgentJar(Path dir) throws IOException {
        Path out = dir.resolve("jacocoagent.jar");
        if (Files.isRegularFile(out)) {
            return out;
        }
        try (InputStream in = AgentJar.getResourceAsStream()) {
            if (in != null) {
                Files.copy(in, out);
                return out;
            }
        }
        try (InputStream in = AgentJar.class.getResourceAsStream("/jacocoagent.jar")) {
            assertNotNull(in, "jacocoagent.jar resource must exist on test classpath");
            Files.copy(in, out);
            return out;
        }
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

    private static String findSingleClasspathJar(String prefix) {
        List<String> found = findClasspathJars(prefix);
        assertFalse(found.isEmpty(), "Expected jar matching prefix '" + prefix + "' on classpath");
        return found.get(0);
    }

    private static String joinCp(List<String> entries) {
        return String.join(File.pathSeparator, entries);
    }

    private static String buildRunnerClasspath(boolean isShadowJar, Path classesDir, List<String> extraCpEntries) {
        List<String> entries = new ArrayList<>();
        entries.add(classesDir.toAbsolutePath().toString());
        if (extraCpEntries != null) {
            entries.addAll(extraCpEntries);
        }
        if (!isShadowJar) {
            entries.add(System.getProperty("java.class.path"));
        }
        return joinCp(entries);
    }

    private static void compileSources(
            Path classesDir,
            Map<String, String> sources,
            String release,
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
            opts.add(release);
            opts.add("-g");
            if (extraClasspath != null && !extraClasspath.isEmpty()) {
                opts.add("-cp");
                opts.add(joinCp(extraClasspath));
            }
            opts.add("-d");
            opts.add(classesDir.toAbsolutePath().toString());
            boolean ok = compiler.getTask(
                    new OutputStreamWriter(errBuf, StandardCharsets.UTF_8), fm, null, opts, null, units
            ).call();
            assertTrue(ok, "Compilation failed:\n" + errBuf.toString(StandardCharsets.UTF_8));
        }
    }

    private static Path buildAgentJar(
            Path jarPath,
            Path classesDir,
            String premainClass,
            Map<String, String> extraManifestAttrs
    ) throws IOException {
        Manifest manifest = new Manifest();
        Attributes attrs = manifest.getMainAttributes();
        attrs.put(Attributes.Name.MANIFEST_VERSION, "1.0");
        attrs.put(new Attributes.Name("Premain-Class"), premainClass);
        if (extraManifestAttrs != null) {
            for (Map.Entry<String, String> e : extraManifestAttrs.entrySet()) {
                attrs.put(new Attributes.Name(e.getKey()), e.getValue());
            }
        }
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

    private static ProcessResult runSubprocess(List<String> cmd, Path workDir, Map<String, String> env)
            throws Exception {
        ProcessBuilder pb = new ProcessBuilder(cmd);
        if (workDir != null) {
            pb.directory(workDir.toFile());
        }
        pb.redirectErrorStream(true);
        Path outFile = Files.createTempFile("rewind-coexist-test-", ".log");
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

    private static String currentJavaExe() {
        return Path.of(System.getProperty("java.home"), "bin", "java").toString();
    }

    private static String escapeJson(String s) {
        return s.replace("\\", "\\\\").replace("\"", "\\\"");
    }

    private static Path writeConfigJson(
            Path cfgPath,
            Path runDir,
            String target,
            String targetKind,
            long seed,
            Integer protocolVersion,
            boolean checkStaticMutation
    ) throws IOException {
        Files.createDirectories(runDir);
        StringBuilder sb = new StringBuilder();
        sb.append("{");
        sb.append("\"runId\":\"coex-run\",");
        sb.append("\"runDir\":\"").append(escapeJson(runDir.toAbsolutePath().toString())).append("\",");
        sb.append("\"mode\":\"run\",");
        sb.append("\"strategy\":\"pct\",");
        sb.append("\"seed\":").append(seed).append(",");
        sb.append("\"depth\":3,");
        sb.append("\"maxSteps\":20000,");
        sb.append("\"target\":\"").append(escapeJson(target)).append("\",");
        sb.append("\"targetKind\":\"").append(escapeJson(targetKind)).append("\"");
        if (protocolVersion != null) {
            sb.append(",\"protocolVersion\":").append(protocolVersion.intValue());
        }
        if (checkStaticMutation) {
            sb.append(",\"checkStaticMutation\":true");
        }
        sb.append("}");
        Files.writeString(cfgPath, sb.toString(), StandardCharsets.UTF_8);
        return cfgPath;
    }

    private static Map<String, Object> readWorkerResult(Path runDir) throws IOException {
        Path resFile = runDir.resolve(".worker_result.json");
        assertTrue(Files.isRegularFile(resFile), "Expected .worker_result.json at " + resFile);
        return RewindRunner.parseJsonObject(Files.readString(resFile, StandardCharsets.UTF_8));
    }

    private static void assertNoCircularityOrIllegalLookup(String output) {
        assertFalse(output.contains("illegal lookupClass"),
                "Unexpected illegal lookupClass in output:\n" + output);
        assertFalse(output.contains("ClassCircularityError"),
                "Unexpected ClassCircularityError in output:\n" + output);
    }

    private static void restoreProp(String key, String prev) {
        if (prev == null) {
            System.clearProperty(key);
        } else {
            System.setProperty(key, prev);
        }
    }

    private static final class TransformingDirClassLoader extends URLClassLoader {
        private final List<Path> classDirs;
        private final RewindClassTransformer transformer;

        TransformingDirClassLoader(List<Path> classDirs, ClassLoader parent) throws IOException {
            super(toUrls(classDirs), parent);
            this.classDirs = classDirs;
            this.transformer = new RewindClassTransformer();
        }

        private static URL[] toUrls(List<Path> dirs) throws IOException {
            URL[] urls = new URL[dirs.size()];
            for (int i = 0; i < dirs.size(); i++) {
                urls[i] = dirs.get(i).toUri().toURL();
            }
            return urls;
        }

        @Override
        protected Class<?> loadClass(String name, boolean resolve) throws ClassNotFoundException {
            synchronized (getClassLoadingLock(name)) {
                Class<?> existing = findLoadedClass(name);
                if (existing != null) {
                    return existing;
                }
                String rel = name.replace('.', '/') + ".class";
                for (Path dir : classDirs) {
                    Path classFile = dir.resolve(rel);
                    if (Files.isRegularFile(classFile)) {
                        try {
                            byte[] raw = Files.readAllBytes(classFile);
                            byte[] transformed = transformer.transform(
                                    this, name.replace('.', '/'), null, null, raw);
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
                }
                return super.loadClass(name, resolve);
            }
        }
    }

    private static final class JacocoReport {
        final long id;
        final int probeCount;
        final int hitCount;
        final int lineCovered;
        final int lineTotal;
        final int branchCovered;
        final int branchTotal;

        JacocoReport(
                long id,
                int probeCount,
                int hitCount,
                int lineCovered,
                int lineTotal,
                int branchCovered,
                int branchTotal
        ) {
            this.id = id;
            this.probeCount = probeCount;
            this.hitCount = hitCount;
            this.lineCovered = lineCovered;
            this.lineTotal = lineTotal;
            this.branchCovered = branchCovered;
            this.branchTotal = branchTotal;
        }
    }

    private static JacocoReport inspectJacocoExec(Path execFile, Path classFile, String vmClassName)
            throws IOException {
        assertTrue(Files.isRegularFile(execFile), "Expected JaCoCo exec file: " + execFile);
        ExecFileLoader loader = new ExecFileLoader();
        loader.load(execFile.toFile());
        ExecutionDataStore store = loader.getExecutionDataStore();
        ExecutionData targetData = null;
        for (ExecutionData ed : store.getContents()) {
            if (vmClassName.equals(ed.getName())) {
                targetData = ed;
                break;
            }
        }
        assertNotNull(targetData, "Expected ExecutionData for " + vmClassName + " in " + execFile);
        int hit = 0;
        boolean[] probes = targetData.getProbes();
        for (boolean p : probes) {
            if (p) {
                hit++;
            }
        }
        CoverageBuilder cb = new CoverageBuilder();
        Analyzer analyzer = new Analyzer(store, cb);
        analyzer.analyzeClass(Files.readAllBytes(classFile), vmClassName);
        IClassCoverage cov = null;
        for (IClassCoverage cc : cb.getClasses()) {
            if (vmClassName.equals(cc.getName())) {
                cov = cc;
                break;
            }
        }
        assertNotNull(cov, "Expected IClassCoverage for " + vmClassName);
        return new JacocoReport(
                targetData.getId(),
                probes.length,
                hit,
                cov.getLineCounter().getCoveredCount(),
                cov.getLineCounter().getTotalCount(),
                cov.getBranchCounter().getCoveredCount(),
                cov.getBranchCounter().getTotalCount()
        );
    }

    // -------------------------------------------------------------------------
    // A) JaCoCo coexistence in both agent orders
    // -------------------------------------------------------------------------

    @Test
    void jacocoCoexistenceBothAgentOrdersPreservesCoverageAndZeroCrashes(@TempDir Path dir) throws Exception {
        Path classesDir = dir.resolve("classes");
        String src = ""
                + "package coex;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.util.concurrent.atomic.AtomicInteger;\n"
                + "public class JacocoSampleTarget {\n"
                + "    private static final Object LOCK = new Object();\n"
                + "    private static final AtomicInteger COUNTER = new AtomicInteger(0);\n"
                + "    public static synchronized int classify(int x) {\n"
                + "        if (x > 0) {\n"
                + "            return x * 2;\n"
                + "        } else {\n"
                + "            return -x;\n"
                + "        }\n"
                + "    }\n"
                + "    public static void main(String[] args) throws Exception {\n"
                + "        Class<?> direct = MethodHandles.lookup().lookupClass();\n"
                + "        if (direct != JacocoSampleTarget.class) {\n"
                + "            throw new AssertionError(\"Direct lookup mismatch: \" + direct);\n"
                + "        }\n"
                + "        MethodHandles.Lookup reflected = (MethodHandles.Lookup) MethodHandles.class\n"
                + "                .getMethod(\"lookup\").invoke(null);\n"
                + "        if (reflected.lookupClass() != JacocoSampleTarget.class) {\n"
                + "            throw new AssertionError(\"Reflective lookup mismatch: \" + reflected.lookupClass());\n"
                + "        }\n"
                + "        int a = classify(5);\n"
                + "        int b = classify(-3);\n"
                + "        synchronized (LOCK) {\n"
                + "            COUNTER.addAndGet(a + b);\n"
                + "        }\n"
                + "        Thread t = new Thread(new Runnable() {\n"
                + "            @Override\n"
                + "            public void run() {\n"
                + "                COUNTER.addAndGet(classify(2));\n"
                + "            }\n"
                + "        });\n"
                + "        t.start();\n"
                + "        t.join();\n"
                + "        if (COUNTER.get() != 17) {\n"
                + "            throw new AssertionError(\"Unexpected counter: \" + COUNTER.get());\n"
                + "        }\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Map.of("coex/JacocoSampleTarget.java", src), "11", null);

        boolean[] isShadow = new boolean[1];
        Path rewindJar = resolveAgentJar(dir, isShadow);
        Path jacocoJar = extractJacocoAgentJar(dir);
        Path rewindHome = dir.resolve("rewind-home");
        Map<String, String> env = Map.of("REWIND_HOME", rewindHome.toAbsolutePath().toString());
        String cp = buildRunnerClasspath(isShadow[0], classesDir, null);
        String javaExe = currentJavaExe();
        Path classFile = classesDir.resolve("coex/JacocoSampleTarget.class");

        // 1. JaCoCo alone
        Path aloneExec = dir.resolve("alone.exec");
        ProcessResult aloneRes = runSubprocess(List.of(
                javaExe,
                "-javaagent:" + jacocoJar.toAbsolutePath() + "=destfile=" + aloneExec.toAbsolutePath(),
                "-cp", classesDir.toAbsolutePath().toString(),
                "coex.JacocoSampleTarget"
        ), dir, env);
        assertEquals(0, aloneRes.exitCode, "JaCoCo alone failed:\n" + aloneRes.output);
        assertNoCircularityOrIllegalLookup(aloneRes.output);
        JacocoReport aloneCov = inspectJacocoExec(aloneExec, classFile, "coex/JacocoSampleTarget");
        assertTrue(aloneCov.hitCount > 0);

        // 2. Order 1: JaCoCo first -> Rewind second (run twice with seed=7)
        String[] order1Hashes = new String[2];
        JacocoReport[] order1Covs = new JacocoReport[2];
        for (int i = 0; i < 2; i++) {
            Path runDir = dir.resolve("order1-run-" + i);
            Path cfg = writeConfigJson(
                    dir.resolve("order1-cfg-" + i + ".json"),
                    runDir, "coex.JacocoSampleTarget", "main", 7L, null, false);
            Path exec = dir.resolve("order1-" + i + ".exec");
            ProcessResult res = runSubprocess(List.of(
                    javaExe,
                    "-javaagent:" + jacocoJar.toAbsolutePath() + "=destfile=" + exec.toAbsolutePath(),
                    "-javaagent:" + rewindJar.toAbsolutePath(),
                    "-cp", cp,
                    "dev.rewind.agent.RewindRunner",
                    "--config", cfg.toAbsolutePath().toString()
            ), dir, env);
            assertEquals(0, res.exitCode, "Order 1 run " + i + " failed:\n" + res.output);
            assertNoCircularityOrIllegalLookup(res.output);
            Map<String, Object> wr = readWorkerResult(runDir);
            assertEquals("pass", wr.get("status"));
            assertEquals(Boolean.TRUE, wr.get("targetReached"));
            order1Hashes[i] = String.valueOf(wr.get("eventHash"));
            order1Covs[i] = inspectJacocoExec(exec, classFile, "coex/JacocoSampleTarget");
        }
        assertEquals(order1Hashes[0], order1Hashes[1], "Order 1 seed=7 must have deterministic eventHash");
        assertEquals(aloneCov.id, order1Covs[0].id, "Order 1 JaCoCo classId must match JaCoCo alone");
        assertEquals(aloneCov.probeCount, order1Covs[0].probeCount, "Order 1 probes.length must match JaCoCo alone");
        assertEquals(aloneCov.hitCount, order1Covs[0].hitCount, "Order 1 hit probe count must match JaCoCo alone");
        assertEquals(aloneCov.lineCovered, order1Covs[0].lineCovered, "Order 1 lineCovered must match");
        assertEquals(aloneCov.lineTotal, order1Covs[0].lineTotal, "Order 1 lineTotal must match");
        assertEquals(aloneCov.branchCovered, order1Covs[0].branchCovered, "Order 1 branchCovered must match");
        assertEquals(aloneCov.branchTotal, order1Covs[0].branchTotal, "Order 1 branchTotal must match");

        // 3. Rewind alone (seed=7) for eventHash comparison with Order 2
        Path rewindAloneDir = dir.resolve("rewind-alone");
        Path rewindAloneCfg = writeConfigJson(
                dir.resolve("rewind-alone.json"),
                rewindAloneDir, "coex.JacocoSampleTarget", "main", 7L, null, false);
        ProcessResult rewindAloneRes = runSubprocess(List.of(
                javaExe,
                "-javaagent:" + rewindJar.toAbsolutePath(),
                "-cp", cp,
                "dev.rewind.agent.RewindRunner",
                "--config", rewindAloneCfg.toAbsolutePath().toString()
        ), dir, env);
        assertEquals(0, rewindAloneRes.exitCode, "Rewind alone failed:\n" + rewindAloneRes.output);
        Map<String, Object> rewindAloneWr = readWorkerResult(rewindAloneDir);
        assertEquals("pass", rewindAloneWr.get("status"));
        String rewindAloneHash = String.valueOf(rewindAloneWr.get("eventHash"));

        // 4. Order 2: Rewind first -> JaCoCo second (run twice with seed=7)
        for (int i = 0; i < 2; i++) {
            Path runDir = dir.resolve("order2-run-" + i);
            Path cfg = writeConfigJson(
                    dir.resolve("order2-cfg-" + i + ".json"),
                    runDir, "coex.JacocoSampleTarget", "main", 7L, null, false);
            Path exec = dir.resolve("order2-" + i + ".exec");
            ProcessResult res = runSubprocess(List.of(
                    javaExe,
                    "-javaagent:" + rewindJar.toAbsolutePath(),
                    "-javaagent:" + jacocoJar.toAbsolutePath() + "=destfile=" + exec.toAbsolutePath(),
                    "-cp", cp,
                    "dev.rewind.agent.RewindRunner",
                    "--config", cfg.toAbsolutePath().toString()
            ), dir, env);
            assertEquals(0, res.exitCode, "Order 2 run " + i + " failed:\n" + res.output);
            assertNoCircularityOrIllegalLookup(res.output);
            Map<String, Object> wr = readWorkerResult(runDir);
            assertEquals("pass", wr.get("status"));
            assertEquals(Boolean.TRUE, wr.get("targetReached"));
            assertEquals(rewindAloneHash, String.valueOf(wr.get("eventHash")),
                    "Order 2 eventHash must equal Rewind-alone eventHash");
            assertTrue(Files.isRegularFile(exec), "Order 2 .exec must exist");
            ExecFileLoader loader = new ExecFileLoader();
            loader.load(exec.toFile());
            ExecutionData found = null;
            for (ExecutionData ed : loader.getExecutionDataStore().getContents()) {
                if ("coex/JacocoSampleTarget".equals(ed.getName())) {
                    found = ed;
                    break;
                }
            }
            assertNotNull(found, "Order 2 .exec must contain coex/JacocoSampleTarget");
            int hit = 0;
            for (boolean b : found.getProbes()) {
                if (b) hit++;
            }
            assertTrue(hit > 0, "Order 2 .exec must record hit probes > 0");
        }

        // 5. Order 2 with -Drewind.exclude=coex/ -> id and probes.length match JaCoCo alone
        Path order2ExclDir = dir.resolve("order2-excl");
        Path order2ExclCfg = writeConfigJson(
                dir.resolve("order2-excl.json"),
                order2ExclDir, "coex.JacocoSampleTarget", "main", 7L, null, false);
        Path order2ExclExec = dir.resolve("order2-excl.exec");
        ProcessResult exclRes = runSubprocess(List.of(
                javaExe,
                "-Drewind.exclude=coex/",
                "-javaagent:" + rewindJar.toAbsolutePath(),
                "-javaagent:" + jacocoJar.toAbsolutePath() + "=destfile=" + order2ExclExec.toAbsolutePath(),
                "-cp", cp,
                "dev.rewind.agent.RewindRunner",
                "--config", order2ExclCfg.toAbsolutePath().toString()
        ), dir, env);
        assertEquals(0, exclRes.exitCode, "Order 2 excluded failed:\n" + exclRes.output);
        assertNoCircularityOrIllegalLookup(exclRes.output);
        JacocoReport exclCov = inspectJacocoExec(order2ExclExec, classFile, "coex/JacocoSampleTarget");
        assertEquals(aloneCov.id, exclCov.id, "Excluded coex/ in Order 2 must match JaCoCo alone classId");
        assertEquals(aloneCov.probeCount, exclCov.probeCount,
                "Excluded coex/ in Order 2 must match JaCoCo alone probes.length");
    }

    // -------------------------------------------------------------------------
    // B) Synthetic foreign coverage agent exclusion in both orders
    // -------------------------------------------------------------------------

    @Test
    void syntheticForeignCoverageAgentIsExcludedInBothOrders(@TempDir Path dir) throws Exception {
        Path agentClasses = dir.resolve("foreign-classes");
        String foreignHelperSrc = ""
                + "package com.foreign.agent;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.util.concurrent.locks.ReentrantLock;\n"
                + "public class ForeignHelper {\n"
                + "    private static volatile String lastSeen = \"\";\n"
                + "    public static void onTransform(String name) {\n"
                + "        lastSeen = name;\n"
                + "    }\n"
                + "    public static void verifyUninstrumented() throws Exception {\n"
                + "        MethodHandles.Lookup lk = (MethodHandles.Lookup) MethodHandles.class\n"
                + "                .getMethod(\"lookup\").invoke(null);\n"
                + "        if (lk.lookupClass() != ForeignHelper.class) {\n"
                + "            throw new AssertionError(\"Wrong lookupClass: \" + lk.lookupClass());\n"
                + "        }\n"
                + "        Thread t = new Thread(new Runnable() { public void run() {} });\n"
                + "        if (!\"java.lang.Thread\".equals(t.getClass().getName())) {\n"
                + "            throw new AssertionError(\"ForeignHelper Thread was rewritten: \" + t.getClass().getName());\n"
                + "        }\n"
                + "        ReentrantLock lock = new ReentrantLock();\n"
                + "        if (!\"java.util.concurrent.locks.ReentrantLock\".equals(lock.getClass().getName())) {\n"
                + "            throw new AssertionError(\"ForeignHelper Lock was rewritten: \" + lock.getClass().getName());\n"
                + "        }\n"
                + "        if (lastSeen == null || lastSeen.isEmpty()) {\n"
                + "            throw new AssertionError(\"Foreign transformer did not observe coex target\");\n"
                + "        }\n"
                + "    }\n"
                + "}\n";
        String foreignAgentSrc = ""
                + "package com.foreign.agent;\n"
                + "import java.lang.instrument.ClassFileTransformer;\n"
                + "import java.lang.instrument.Instrumentation;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.security.ProtectionDomain;\n"
                + "public class ForeignAgent {\n"
                + "    public static void premain(String args, Instrumentation inst) throws Exception {\n"
                + "        MethodHandles.Lookup lk = (MethodHandles.Lookup) MethodHandles.class\n"
                + "                .getMethod(\"lookup\").invoke(null);\n"
                + "        if (lk.lookupClass() != ForeignAgent.class) {\n"
                + "            throw new AssertionError(\"Premain lookup mismatch: \" + lk.lookupClass());\n"
                + "        }\n"
                + "        inst.addTransformer(new ClassFileTransformer() {\n"
                + "            @Override\n"
                + "            public byte[] transform(ClassLoader l, String name, Class<?> c,\n"
                + "                    ProtectionDomain pd, byte[] bytes) {\n"
                + "                if (name != null && name.startsWith(\"coex/\")) {\n"
                + "                    ForeignHelper.onTransform(name);\n"
                + "                }\n"
                + "                return null;\n"
                + "            }\n"
                + "        }, false);\n"
                + "    }\n"
                + "}\n";
        compileSources(agentClasses, Map.of(
                "com/foreign/agent/ForeignHelper.java", foreignHelperSrc,
                "com/foreign/agent/ForeignAgent.java", foreignAgentSrc
        ), "11", null);
        Path foreignJar = buildAgentJar(
                dir.resolve("foreign-agent.jar"),
                agentClasses,
                "com.foreign.agent.ForeignAgent",
                Map.of("Can-Redefine-Classes", "false", "Can-Retransform-Classes", "false")
        );

        Path targetClasses = dir.resolve("target-classes");
        String targetSrc = ""
                + "package coex;\n"
                + "public class SimpleForeignCoexTarget {\n"
                + "    public static void main(String[] args) throws Exception {\n"
                + "        Class.forName(\"com.foreign.agent.ForeignHelper\")\n"
                + "                .getMethod(\"verifyUninstrumented\")\n"
                + "                .invoke(null);\n"
                + "    }\n"
                + "}\n";
        compileSources(targetClasses, Map.of("coex/SimpleForeignCoexTarget.java", targetSrc), "11", null);

        boolean[] isShadow = new boolean[1];
        Path rewindJar = resolveAgentJar(dir, isShadow);
        Path rewindHome = dir.resolve("rewind-home");
        Map<String, String> env = Map.of("REWIND_HOME", rewindHome.toAbsolutePath().toString());
        String cp = buildRunnerClasspath(isShadow[0], targetClasses, null);
        String javaExe = currentJavaExe();

        for (boolean foreignFirst : new boolean[]{true, false}) {
            Path runDir = dir.resolve(foreignFirst ? "foreign-first" : "rewind-first");
            Path cfg = writeConfigJson(
                    dir.resolve((foreignFirst ? "ff" : "rf") + "-cfg.json"),
                    runDir, "coex.SimpleForeignCoexTarget", "main", 5L, null, false);
            List<String> cmd = new ArrayList<>();
            cmd.add(javaExe);
            cmd.add("-Drewind.include=com/foreign/");
            if (foreignFirst) {
                cmd.add("-javaagent:" + foreignJar.toAbsolutePath());
                cmd.add("-javaagent:" + rewindJar.toAbsolutePath());
            } else {
                cmd.add("-javaagent:" + rewindJar.toAbsolutePath());
                cmd.add("-javaagent:" + foreignJar.toAbsolutePath());
            }
            cmd.add("-cp");
            cmd.add(cp);
            cmd.add("dev.rewind.agent.RewindRunner");
            cmd.add("--config");
            cmd.add(cfg.toAbsolutePath().toString());

            ProcessResult res = runSubprocess(cmd, dir, env);
            assertEquals(0, res.exitCode, "Foreign agent coexistence failed (foreignFirst=" + foreignFirst + "):\n"
                    + res.output);
            assertNoCircularityOrIllegalLookup(res.output);
            Map<String, Object> wr = readWorkerResult(runDir);
            assertEquals("pass", wr.get("status"));
            assertEquals(Boolean.TRUE, wr.get("targetReached"));
        }

        // Direct unit verification: foreign-agent ProtectionDomain cannot be overridden by rewind.include
        String foreignNorm = foreignJar.toRealPath().normalize().toString();
        RewindClassTransformer transformer = new RewindClassTransformer(
                Set.of(foreignNorm), "", "com/foreign/");
        CodeSource cs = new CodeSource(foreignJar.toUri().toURL(), (Certificate[]) null);
        ProtectionDomain pd = new ProtectionDomain(cs, new Permissions());
        assertTrue(transformer.isExcluded("com/foreign/agent/ForeignHelper", pd));
        byte[] raw = Files.readAllBytes(agentClasses.resolve("com/foreign/agent/ForeignHelper.class"));
        assertNull(transformer.transform(
                getClass().getClassLoader(), "com/foreign/agent/ForeignHelper", null, pd, raw));
    }

    // -------------------------------------------------------------------------
    // C) Mockito + ByteBuddy inline agent coexistence
    // -------------------------------------------------------------------------

    @Test
    void mockitoByteBuddyInlineAgentCoexistence(@TempDir Path dir) throws Exception {
        String byteBuddyAgentJar = findSingleClasspathJar("byte-buddy-agent-");
        List<String> mockitoDeps = findClasspathJars("mockito-core-", "byte-buddy-", "objenesis-");

        Path classesDir = dir.resolve("classes");
        String src = ""
                + "package coex;\n"
                + "import org.mockito.Mockito;\n"
                + "import java.util.concurrent.atomic.AtomicInteger;\n"
                + "public class MockitoTarget {\n"
                + "    public static class Greeter {\n"
                + "        public final String greet(String name) {\n"
                + "            return \"raw:\" + name;\n"
                + "        }\n"
                + "    }\n"
                + "    public static void main(String[] args) throws Exception {\n"
                + "        final Greeter mock = Mockito.mock(Greeter.class);\n"
                + "        Mockito.when(mock.greet(\"world\")).thenReturn(\"hello world\");\n"
                + "        final AtomicInteger okCount = new AtomicInteger(0);\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            if (\"hello world\".equals(mock.greet(\"world\"))) {\n"
                + "                okCount.incrementAndGet();\n"
                + "            }\n"
                + "        });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            if (\"hello world\".equals(mock.greet(\"world\"))) {\n"
                + "                okCount.incrementAndGet();\n"
                + "            }\n"
                + "        });\n"
                + "        t1.start(); t2.start();\n"
                + "        t1.join(); t2.join();\n"
                + "        if (okCount.get() != 2) {\n"
                + "            throw new AssertionError(\"Expected 2 mock hits, got \" + okCount.get());\n"
                + "        }\n"
                + "        Mockito.verify(mock, Mockito.times(2)).greet(\"world\");\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Map.of("coex/MockitoTarget.java", src), "11", mockitoDeps);

        boolean[] isShadow = new boolean[1];
        Path rewindJar = resolveAgentJar(dir, isShadow);
        Path rewindHome = dir.resolve("rewind-home");
        Map<String, String> env = Map.of("REWIND_HOME", rewindHome.toAbsolutePath().toString());
        String cp = buildRunnerClasspath(isShadow[0], classesDir, mockitoDeps);
        String javaExe = currentJavaExe();

        for (boolean byteBuddyFirst : new boolean[]{true, false}) {
            Path runDir = dir.resolve(byteBuddyFirst ? "bb-first" : "rewind-first");
            Path cfg = writeConfigJson(
                    dir.resolve((byteBuddyFirst ? "bb" : "rw") + "-cfg.json"),
                    runDir, "coex.MockitoTarget", "main", 11L, null, false);
            List<String> cmd = new ArrayList<>();
            cmd.add(javaExe);
            if (byteBuddyFirst) {
                cmd.add("-javaagent:" + byteBuddyAgentJar);
                cmd.add("-javaagent:" + rewindJar.toAbsolutePath());
            } else {
                cmd.add("-javaagent:" + rewindJar.toAbsolutePath());
                cmd.add("-javaagent:" + byteBuddyAgentJar);
            }
            cmd.add("-cp");
            cmd.add(cp);
            cmd.add("dev.rewind.agent.RewindRunner");
            cmd.add("--config");
            cmd.add(cfg.toAbsolutePath().toString());

            ProcessResult res = runSubprocess(cmd, dir, env);
            assertEquals(0, res.exitCode, "Mockito coexistence failed (byteBuddyFirst=" + byteBuddyFirst + "):\n"
                    + res.output);
            assertNoCircularityOrIllegalLookup(res.output);
            Map<String, Object> wr = readWorkerResult(runDir);
            assertEquals("pass", wr.get("status"));
            assertEquals(Boolean.TRUE, wr.get("targetReached"));
        }
    }

    // -------------------------------------------------------------------------
    // D) Log4j2 + SLF4J coexistence & RewindLoc circularity guard
    // -------------------------------------------------------------------------

    @Test
    void log4j2AndSlf4jCoexistenceZeroCircularityAndDeterministic(@TempDir Path dir) throws Exception {
        List<String> logDeps = findClasspathJars("log4j-api-", "log4j-core-", "log4j-slf4j2-impl-", "slf4j-api-");

        Path classesDir = dir.resolve("classes");
        String targetSrc = ""
                + "package coex;\n"
                + "import org.apache.logging.log4j.LogManager;\n"
                + "import org.apache.logging.log4j.Logger;\n"
                + "import org.slf4j.LoggerFactory;\n"
                + "import java.util.concurrent.atomic.AtomicInteger;\n"
                + "public class Log4j2Target {\n"
                + "    private static final Logger LOG4J = LogManager.getLogger(Log4j2Target.class);\n"
                + "    private static final org.slf4j.Logger SLF4J = LoggerFactory.getLogger(Log4j2Target.class);\n"
                + "    public static void main(String[] args) throws Exception {\n"
                + "        LOG4J.error(\"main log4j message {}\", 1);\n"
                + "        SLF4J.error(\"main slf4j message {}\", 2);\n"
                + "        final AtomicInteger done = new AtomicInteger(0);\n"
                + "        Thread t1 = new Thread(() -> {\n"
                + "            LOG4J.error(\"worker1 log4j\");\n"
                + "            done.incrementAndGet();\n"
                + "        });\n"
                + "        Thread t2 = new Thread(() -> {\n"
                + "            SLF4J.error(\"worker2 slf4j\");\n"
                + "            done.incrementAndGet();\n"
                + "        });\n"
                + "        t1.start(); t2.start();\n"
                + "        t1.join(); t2.join();\n"
                + "        if (done.get() != 2) {\n"
                + "            throw new AssertionError(\"Expected 2 worker logs\");\n"
                + "        }\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Map.of("coex/Log4j2Target.java", targetSrc), "11", logDeps);

        // Custom agent that initializes Log4j2 and calls RewindLoc.normalizeLoc inside its transformer
        Path agentClasses = dir.resolve("log-agent-classes");
        String logAgentSrc = ""
                + "package coex.logagent;\n"
                + "import org.apache.logging.log4j.LogManager;\n"
                + "import org.apache.logging.log4j.Logger;\n"
                + "import java.lang.instrument.ClassFileTransformer;\n"
                + "import java.lang.instrument.Instrumentation;\n"
                + "import java.lang.reflect.Method;\n"
                + "import java.security.ProtectionDomain;\n"
                + "public class Log4jTransformerAgent {\n"
                + "    public static void premain(String args, Instrumentation inst) {\n"
                + "        inst.addTransformer(new ClassFileTransformer() {\n"
                + "            @Override\n"
                + "            public byte[] transform(ClassLoader l, String name, Class<?> c,\n"
                + "                    ProtectionDomain pd, byte[] bytes) {\n"
                + "                if (name != null && name.startsWith(\"coex/\")) {\n"
                + "                    Logger log = LogManager.getLogger(\"coex.Log4jTransformerAgent\");\n"
                + "                    log.debug(\"transform {}\", name);\n"
                + "                    try {\n"
                + "                        Class<?> locCls = Class.forName(\"dev.rewind.rt.RewindLoc\", true, null);\n"
                + "                        Method m = locCls.getMethod(\"normalizeLoc\", String.class, String.class, int.class);\n"
                + "                        Object normalized = m.invoke(null, name, \"Sample.java\", 42);\n"
                + "                        if (normalized == null) {\n"
                + "                            throw new AssertionError(\"normalizeLoc returned null\");\n"
                + "                        }\n"
                + "                    } catch (Throwable t) {\n"
                + "                        throw new RuntimeException(t);\n"
                + "                    }\n"
                + "                }\n"
                + "                return null;\n"
                + "            }\n"
                + "        }, false);\n"
                + "    }\n"
                + "}\n";
        compileSources(agentClasses, Map.of("coex/logagent/Log4jTransformerAgent.java", logAgentSrc), "11", logDeps);
        Path logAgentJar = buildAgentJar(
                dir.resolve("log4j-agent.jar"),
                agentClasses,
                "coex.logagent.Log4jTransformerAgent",
                null
        );

        boolean[] isShadow = new boolean[1];
        Path rewindJar = resolveAgentJar(dir, isShadow);
        Path rewindHome = dir.resolve("rewind-home");
        Map<String, String> env = Map.of("REWIND_HOME", rewindHome.toAbsolutePath().toString());
        String cp = buildRunnerClasspath(isShadow[0], classesDir, logDeps);
        String javaExe = currentJavaExe();

        String[] hashes = new String[2];
        for (int i = 0; i < 2; i++) {
            Path runDir = dir.resolve("log4j-run-" + i);
            Path cfg = writeConfigJson(
                    dir.resolve("log4j-cfg-" + i + ".json"),
                    runDir, "coex.Log4j2Target", "main", 13L, null, true);
            ProcessResult res = runSubprocess(List.of(
                    javaExe,
                    "-javaagent:" + rewindJar.toAbsolutePath(),
                    "-cp", cp,
                    "dev.rewind.agent.RewindRunner",
                    "--check-static-mutation",
                    "--config", cfg.toAbsolutePath().toString()
            ), dir, env);
            assertEquals(0, res.exitCode, "Log4j2Target run " + i + " failed:\n" + res.output);
            assertNoCircularityOrIllegalLookup(res.output);
            Map<String, Object> wr = readWorkerResult(runDir);
            assertEquals("pass", wr.get("status"));
            assertEquals(Boolean.TRUE, wr.get("targetReached"));
            hashes[i] = String.valueOf(wr.get("eventHash"));
        }
        assertEquals(hashes[0], hashes[1], "Log4j2Target seed=13 must yield identical eventHash");

        // Run with custom Log4j2 ClassFileTransformer invoking RewindLoc.normalizeLoc while RewindAgent is active
        Path agentRunDir = dir.resolve("log4j-agent-run");
        Path agentCfg = writeConfigJson(
                dir.resolve("log4j-agent-cfg.json"),
                agentRunDir, "coex.Log4j2Target", "main", 13L, null, true);
        ProcessResult agentRes = runSubprocess(List.of(
                javaExe,
                "-javaagent:" + rewindJar.toAbsolutePath(),
                "-javaagent:" + logAgentJar.toAbsolutePath(),
                "-cp", cp,
                "dev.rewind.agent.RewindRunner",
                "--check-static-mutation",
                "--config", agentCfg.toAbsolutePath().toString()
        ), dir, env);
        assertEquals(0, agentRes.exitCode, "Log4jTransformerAgent coexistence failed:\n" + agentRes.output);
        assertNoCircularityOrIllegalLookup(agentRes.output);
        Map<String, Object> agentWr = readWorkerResult(agentRunDir);
        assertEquals("pass", agentWr.get("status"));
        assertEquals(Boolean.TRUE, agentWr.get("targetReached"));
    }

    // -------------------------------------------------------------------------
    // E) Eager preload manifest & bootstrap classloader verification before main()
    // -------------------------------------------------------------------------

    @Test
    void eagerPreloadPopulatesManifestAndLoadsAllRtClassesInBootstrapBeforeMain(@TempDir Path dir) throws Exception {
        boolean[] isShadow = new boolean[1];
        Path rewindJar = resolveAgentJar(dir, isShadow);

        Set<String> manifestClasses = new HashSet<>();
        Set<String> jarRtClasses = new HashSet<>();
        try (JarFile jf = new JarFile(rewindJar.toFile())) {
            JarEntry manifestEntry = jf.getJarEntry("META-INF/rewind-rt-classes.txt");
            assertNotNull(manifestEntry, "META-INF/rewind-rt-classes.txt must exist in " + rewindJar);
            try (InputStream in = jf.getInputStream(manifestEntry)) {
                String text = new String(in.readAllBytes(), StandardCharsets.UTF_8);
                for (String line : text.split("\\R")) {
                    String trimmed = line.trim();
                    if (!trimmed.isEmpty()) {
                        manifestClasses.add(trimmed);
                    }
                }
            }
            Enumeration<JarEntry> entries = jf.entries();
            while (entries.hasMoreElements()) {
                JarEntry je = entries.nextElement();
                if (je.isDirectory()) {
                    continue;
                }
                String name = je.getName();
                if (name.startsWith("META-INF/versions/")) {
                    int idx = name.indexOf('/', "META-INF/versions/".length());
                    if (idx > 0) {
                        name = name.substring(idx + 1);
                    }
                }
                if (name.startsWith("dev/rewind/rt/") && name.endsWith(".class") && !name.endsWith("module-info.class")) {
                    String binaryName = name.substring(0, name.length() - ".class".length()).replace('/', '.');
                    jarRtClasses.add(binaryName);
                }
            }
        }
        assertFalse(manifestClasses.isEmpty(), "META-INF/rewind-rt-classes.txt must not be empty");
        assertTrue(manifestClasses.contains("dev.rewind.rt.RewindLoc$OwnerEntry"));
        assertTrue(manifestClasses.contains("dev.rewind.rt.RewindHooks"));
        assertTrue(manifestClasses.contains("dev.rewind.rt.RewindScheduler"));
        assertTrue(manifestClasses.contains("dev.rewind.rt.RewindAbortError"));
        for (String rtClass : jarRtClasses) {
            assertTrue(manifestClasses.contains(rtClass),
                    "META-INF/rewind-rt-classes.txt missing RT class: " + rtClass);
        }

        // Diagnostic second agent placed AFTER rewind-agent-all.jar checks getAllLoadedClasses() in premain()
        Path diagClasses = dir.resolve("diag-agent-classes");
        String diagSrc = ""
                + "package coex.diag;\n"
                + "import java.lang.instrument.Instrumentation;\n"
                + "import java.util.HashMap;\n"
                + "import java.util.Map;\n"
                + "public class PreloadCheckAgent {\n"
                + "    public static void premain(String args, Instrumentation inst) {\n"
                + "        Map<String, Class<?>> loaded = new HashMap<>();\n"
                + "        for (Class<?> c : inst.getAllLoadedClasses()) {\n"
                + "            loaded.put(c.getName(), c);\n"
                + "        }\n"
                + "        String[] required = {\n"
                + "            \"dev.rewind.rt.RewindLoc$OwnerEntry\",\n"
                + "            \"dev.rewind.rt.RewindLoc\",\n"
                + "            \"dev.rewind.rt.RewindHooks\",\n"
                + "            \"dev.rewind.rt.RewindScheduler\",\n"
                + "            \"dev.rewind.rt.RewindAbortError\"\n"
                + "        };\n"
                + "        for (String req : required) {\n"
                + "            Class<?> cls = loaded.get(req);\n"
                + "            if (cls == null) {\n"
                + "                throw new AssertionError(\"Missing preloaded RT class before main: \" + req);\n"
                + "            }\n"
                + "            if (cls.getClassLoader() != null) {\n"
                + "                throw new AssertionError(\"RT class not on bootstrap loader: \" + req + \" -> \" + cls.getClassLoader());\n"
                + "            }\n"
                + "        }\n"
                + "        for (Map.Entry<String, Class<?>> e : loaded.entrySet()) {\n"
                + "            if (e.getKey().startsWith(\"dev.rewind.rt.\") && e.getValue().getClassLoader() != null) {\n"
                + "                throw new AssertionError(\"Non-bootstrap dev.rewind.rt class: \" + e.getKey());\n"
                + "            }\n"
                + "        }\n"
                + "        System.out.println(\"PRELOAD_VERIFIED=true\");\n"
                + "    }\n"
                + "}\n";
        compileSources(diagClasses, Map.of("coex/diag/PreloadCheckAgent.java", diagSrc), "11", null);
        Path diagJar = buildAgentJar(
                dir.resolve("preload-check-agent.jar"),
                diagClasses,
                "coex.diag.PreloadCheckAgent",
                null
        );

        Path targetClasses = dir.resolve("target-classes");
        String mainSrc = ""
                + "package coex;\n"
                + "public class NoopMain {\n"
                + "    public static void main(String[] args) {\n"
                + "        System.out.println(\"MAIN_EXECUTED=true\");\n"
                + "    }\n"
                + "}\n";
        compileSources(targetClasses, Map.of("coex/NoopMain.java", mainSrc), "11", null);

        Path rewindHome = dir.resolve("rewind-home");
        ProcessResult res = runSubprocess(List.of(
                currentJavaExe(),
                "-javaagent:" + rewindJar.toAbsolutePath(),
                "-javaagent:" + diagJar.toAbsolutePath(),
                "-cp", buildRunnerClasspath(isShadow[0], targetClasses, null),
                "coex.NoopMain"
        ), dir, Map.of("REWIND_HOME", rewindHome.toAbsolutePath().toString()));
        assertEquals(0, res.exitCode, "Preload check agent failed:\n" + res.output);
        assertTrue(res.output.contains("PRELOAD_VERIFIED=true"), "Missing PRELOAD_VERIFIED=true:\n" + res.output);
        assertTrue(res.output.contains("MAIN_EXECUTED=true"), "Missing MAIN_EXECUTED=true:\n" + res.output);
    }

    // -------------------------------------------------------------------------
    // F) Transformer re-entrancy guard prevents recursive transform
    // -------------------------------------------------------------------------

    @Test
    void transformerReentrancyGuardPreventsRecursiveTransform(@TempDir Path dir) throws Exception {
        String suffix = Long.toUnsignedString(System.nanoTime());
        String baseName = "ReentrancyBase" + suffix;
        String childName = "ReentrancyChild" + suffix;
        String otherName = "ReentrancyOther" + suffix;

        Path classesDir = dir.resolve("classes");
        compileSources(classesDir, Map.of(
                "coex/" + baseName + ".java",
                "package coex; public class " + baseName + " { public int ping() { return 1; } }\n",
                "coex/" + childName + ".java",
                "package coex; public class " + childName + " extends " + baseName + " {\n"
                        + "    public int work() { return ping() + 2; }\n"
                        + "}\n",
                "coex/" + otherName + ".java",
                "package coex; public class " + otherName + " { public int val() { return 42; } }\n"
        ), "11", null);

        byte[] childBytes = Files.readAllBytes(classesDir.resolve("coex/" + childName + ".class"));
        byte[] otherBytes = Files.readAllBytes(classesDir.resolve("coex/" + otherName + ".class"));

        RewindClassTransformer transformer = new RewindClassTransformer(Collections.emptySet(), "", "");
        AtomicInteger innerCalls = new AtomicInteger(0);
        AtomicBoolean innerReturnedNull = new AtomicBoolean(false);

        ClassLoader reentrantLoader = new URLClassLoader(
                new URL[]{classesDir.toUri().toURL()},
                AgentCoexistenceTest.class.getClassLoader()
        ) {
            @Override
            public InputStream getResourceAsStream(String name) {
                if (("coex/" + baseName + ".class").equals(name) && innerCalls.incrementAndGet() == 1) {
                    byte[] nested = transformer.transform(
                            this, "coex/" + otherName, null, null, otherBytes);
                    innerReturnedNull.set(nested == null);
                }
                return super.getResourceAsStream(name);
            }
        };

        byte[] outerTransformed = transformer.transform(
                reentrantLoader, "coex/" + childName, null, null, childBytes);
        assertTrue(innerCalls.get() >= 1, "Expected getResourceAsStream to trigger re-entrant transform");
        assertTrue(innerReturnedNull.get(), "Re-entrant transform on same thread must return null");
        assertNotNull(outerTransformed, "Outer transform must still succeed with transformed bytecode");

        byte[] subsequent = transformer.transform(
                reentrantLoader, "coex/" + otherName, null, null, otherBytes);
        assertNotNull(subsequent, "IN_TRANSFORM must reset in finally so subsequent transforms succeed");
    }

    // -------------------------------------------------------------------------
    // G) Exclude/include system properties and agentArgs
    // -------------------------------------------------------------------------

    @Test
    void excludeAndIncludeSystemPropertiesAndAgentArgs(@TempDir Path dir) throws Exception {
        Path classesDir = dir.resolve("classes");
        compileSources(classesDir, Map.of(
                "coex/Sample.java", "package coex; public class Sample { public int x() { return 1; } }\n",
                "coex/excluded/ExcludedProbe.java",
                "package coex.excluded;\n"
                        + "public class ExcludedProbe {\n"
                        + "    public static String threadClassName() {\n"
                        + "        return new Thread(() -> {}).getClass().getName();\n"
                        + "    }\n"
                        + "}\n",
                "org/slf4j/custom/IncludedProbe.java",
                "package org.slf4j.custom;\n"
                        + "public class IncludedProbe {\n"
                        + "    public static String threadClassName() {\n"
                        + "        return new Thread(() -> {}).getClass().getName();\n"
                        + "    }\n"
                        + "}\n",
                "coex/AgentArgsTarget.java",
                "package coex;\n"
                        + "public class AgentArgsTarget {\n"
                        + "    public static void main(String[] args) {\n"
                        + "        String excl = coex.excluded.ExcludedProbe.threadClassName();\n"
                        + "        if (!\"java.lang.Thread\".equals(excl)) {\n"
                        + "            throw new AssertionError(\"ExcludedProbe was unexpectedly instrumented: \" + excl);\n"
                        + "        }\n"
                        + "        String incl = org.slf4j.custom.IncludedProbe.threadClassName();\n"
                        + "        if (!\"dev.rewind.rt.RewindThread\".equals(incl)) {\n"
                        + "            throw new AssertionError(\"IncludedProbe was not instrumented: \" + incl);\n"
                        + "        }\n"
                        + "    }\n"
                        + "}\n"
        ), "11", null);

        byte[] sampleBytes = Files.readAllBytes(classesDir.resolve("coex/Sample.class"));
        byte[] includedBytes = Files.readAllBytes(classesDir.resolve("org/slf4j/custom/IncludedProbe.class"));
        ClassLoader cl = AgentCoexistenceTest.class.getClassLoader();
        RewindClassTransformer transformer = new RewindClassTransformer(Collections.emptySet(), "", "");

        String prevExcl = System.getProperty("rewind.exclude");
        String prevIncl = System.getProperty("rewind.include");
        try {
            System.clearProperty("rewind.exclude");
            System.clearProperty("rewind.include");

            // Default exclusions
            for (String defExcl : new String[]{
                    "org/jacoco/agent/rt/internal/Offline",
                    "com/vladium/emma/rt/RT",
                    "org/apache/logging/log4j/LogManager",
                    "ch/qos/logback/classic/Logger",
                    "org/slf4j/LoggerFactory",
                    "org/apache/log4j/Logger",
                    "java/util/logging/Logger"
            }) {
                assertTrue(RewindClassTransformer.isExcluded(defExcl), "Expected default exclude: " + defExcl);
                assertNull(transformer.transform(cl, defExcl, null, null, sampleBytes));
            }

            // rewind.exclude (slash and dot notation)
            System.setProperty("rewind.exclude", "coex/Sample");
            assertTrue(RewindClassTransformer.isExcluded("coex/Sample"));
            assertNull(transformer.transform(cl, "coex/Sample", null, null, sampleBytes));

            System.setProperty("rewind.exclude", "coex.");
            assertTrue(RewindClassTransformer.isExcluded("coex/Sample"));
            assertNull(transformer.transform(cl, "coex/Sample", null, null, sampleBytes));
            System.clearProperty("rewind.exclude");

            // rewind.include overrides default exclusions
            System.setProperty("rewind.include", "org/slf4j/custom/,kotlin/collections/");
            assertFalse(RewindClassTransformer.isExcluded("org/slf4j/custom/IncludedProbe"));
            assertFalse(RewindClassTransformer.isExcluded("kotlin/collections/Foo"));
            assertNotNull(transformer.transform(cl, "org/slf4j/custom/IncludedProbe", null, null, includedBytes));

            // rewind.include CANNOT override rewind internals, java/lang/, or foreign-agent ProtectionDomain
            System.setProperty("rewind.include", "dev/rewind/rt/,dev/rewind/agent/,java/lang/,com/foreign/");
            assertTrue(RewindClassTransformer.isExcluded("dev/rewind/rt/RewindHooks"));
            assertTrue(RewindClassTransformer.isExcluded("dev/rewind/agent/RewindAgent"));
            assertTrue(RewindClassTransformer.isExcluded("java/lang/String"));
            Path fakeForeign = dir.resolve("foreign.jar");
            Files.writeString(fakeForeign, "stub", StandardCharsets.UTF_8);
            RewindClassTransformer withForeign = new RewindClassTransformer(
                    Set.of(fakeForeign.toRealPath().normalize().toString()), "", "");
            ProtectionDomain foreignPd = new ProtectionDomain(
                    new CodeSource(fakeForeign.toUri().toURL(), (Certificate[]) null), new Permissions());
            assertTrue(withForeign.isExcluded("com/foreign/Foo", foreignPd));
        } finally {
            restoreProp("rewind.exclude", prevExcl);
            restoreProp("rewind.include", prevIncl);
        }

        // End-to-end subprocess test via -javaagent:rewind-agent-all.jar=exclude=...;include=...
        boolean[] isShadow = new boolean[1];
        Path rewindJar = resolveAgentJar(dir, isShadow);
        Path rewindHome = dir.resolve("rewind-home");
        Path runDir = dir.resolve("agent-args-run");
        Path cfg = writeConfigJson(
                dir.resolve("agent-args-cfg.json"),
                runDir, "coex.AgentArgsTarget", "main", 3L, null, false);
        ProcessResult res = runSubprocess(List.of(
                currentJavaExe(),
                "-javaagent:" + rewindJar.toAbsolutePath() + "=exclude=coex/excluded/;include=org/slf4j/custom/",
                "-cp", buildRunnerClasspath(isShadow[0], classesDir, null),
                "dev.rewind.agent.RewindRunner",
                "--config", cfg.toAbsolutePath().toString()
        ), dir, Map.of("REWIND_HOME", rewindHome.toAbsolutePath().toString()));
        assertEquals(0, res.exitCode, "AgentArgs subprocess failed:\n" + res.output);
        Map<String, Object> wr = readWorkerResult(runDir);
        assertEquals("pass", wr.get("status"));
        assertEquals(Boolean.TRUE, wr.get("targetReached"));
    }

    // -------------------------------------------------------------------------
    // H) Caller-sensitive methods preserve caller frame
    // -------------------------------------------------------------------------

    @Test
    void callerSensitiveMethodsPreserveCallerFrame(@TempDir Path dir) throws Exception {
        Path mainClasses = dir.resolve("main-classes");
        Path loaderOnlyClasses = dir.resolve("loader-only-classes");

        compileSources(loaderOnlyClasses, Map.of(
                "coex/LoaderOnlyHelper.java",
                "package coex;\n"
                        + "public class LoaderOnlyHelper {\n"
                        + "    public static int value() { return 77; }\n"
                        + "}\n"
        ), "11", null);

        String stackHelperSrc = ""
                + "package coex;\n"
                + "public class StackWalkerHelper {\n"
                + "    public static Class<?> getCaller() {\n"
                + "        return StackWalker.getInstance(StackWalker.Option.RETAIN_CLASS_REFERENCE)\n"
                + "                .walk(s -> s.skip(1).findFirst().orElseThrow().getDeclaringClass());\n"
                + "    }\n"
                + "}\n";
        String targetSrc = ""
                + "package coex;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "import java.lang.reflect.Field;\n"
                + "import java.lang.reflect.Method;\n"
                + "import java.util.concurrent.ExecutorService;\n"
                + "import java.util.concurrent.Executors;\n"
                + "public class CallerSensitiveTarget {\n"
                + "    public static int PUBLIC_FIELD = 1;\n"
                + "    private static int PRIVATE_FIELD = 2;\n"
                + "    public static final Class<?> CLINIT_LOOKUP_CLASS;\n"
                + "    static {\n"
                + "        try {\n"
                + "            MethodHandles.Lookup lk = (MethodHandles.Lookup) MethodHandles.class\n"
                + "                    .getMethod(\"lookup\").invoke(null);\n"
                + "            CLINIT_LOOKUP_CLASS = lk.lookupClass();\n"
                + "        } catch (Throwable t) {\n"
                + "            throw new ExceptionInInitializerError(t);\n"
                + "        }\n"
                + "    }\n"
                + "    public static void verifyAll() throws Throwable {\n"
                + "        if (CLINIT_LOOKUP_CLASS != CallerSensitiveTarget.class) {\n"
                + "            throw new AssertionError(\"clinit lookup mismatch: \" + CLINIT_LOOKUP_CLASS);\n"
                + "        }\n"
                + "        Class<?> direct = MethodHandles.lookup().lookupClass();\n"
                + "        if (direct != CallerSensitiveTarget.class) {\n"
                + "            throw new AssertionError(\"direct lookup mismatch: \" + direct);\n"
                + "        }\n"
                + "        MethodHandles.Lookup refl = (MethodHandles.Lookup) MethodHandles.class\n"
                + "                .getMethod(\"lookup\").invoke(null);\n"
                + "        if (refl.lookupClass() != CallerSensitiveTarget.class) {\n"
                + "            throw new AssertionError(\"reflective lookup mismatch: \" + refl.lookupClass());\n"
                + "        }\n"
                + "        Class<?> loaderOnly = (Class<?>) Class.class\n"
                + "                .getMethod(\"forName\", String.class)\n"
                + "                .invoke(null, \"coex.LoaderOnlyHelper\");\n"
                + "        int val = (Integer) loaderOnly.getMethod(\"value\").invoke(null);\n"
                + "        if (val != 77) {\n"
                + "            throw new AssertionError(\"Unexpected LoaderOnlyHelper value: \" + val);\n"
                + "        }\n"
                + "        Class<?> walkerCaller = (Class<?>) StackWalkerHelper.class\n"
                + "                .getMethod(\"getCaller\").invoke(null);\n"
                + "        if (walkerCaller != CallerSensitiveTarget.class) {\n"
                + "            throw new AssertionError(\"StackWalker caller mismatch: \" + walkerCaller);\n"
                + "        }\n"
                + "        Method[] dm = CallerSensitiveTarget.class.getDeclaredMethods();\n"
                + "        Method[] pm = CallerSensitiveTarget.class.getMethods();\n"
                + "        Field[] df = CallerSensitiveTarget.class.getDeclaredFields();\n"
                + "        Field[] pf = CallerSensitiveTarget.class.getFields();\n"
                + "        if (dm.length < 1 || pm.length < 1 || df.length < 3 || pf.length < 2) {\n"
                + "            throw new AssertionError(\"Unexpected reflection member counts\");\n"
                + "        }\n"
                + "        ExecutorService exec = (ExecutorService) Executors.class\n"
                + "                .getMethod(\"newSingleThreadExecutor\").invoke(null);\n"
                + "        try {\n"
                + "            if (!exec.getClass().getName().startsWith(\"dev.rewind.rt.\")) {\n"
                + "                throw new AssertionError(\"Reflective Executors not intercepted: \" + exec.getClass());\n"
                + "            }\n"
                + "        } finally {\n"
                + "            exec.shutdown();\n"
                + "        }\n"
                + "    }\n"
                + "}\n";
        compileSources(mainClasses, Map.of(
                "coex/StackWalkerHelper.java", stackHelperSrc,
                "coex/CallerSensitiveTarget.java", targetSrc
        ), "11", null);

        for (boolean shuffle : new boolean[]{false, true}) {
            TransformingDirClassLoader loader = new TransformingDirClassLoader(
                    List.of(mainClasses, loaderOnlyClasses),
                    AgentCoexistenceTest.class.getClassLoader());
            SessionConfig cfg = new SessionConfig();
            cfg.runDir = dir.resolve("caller-sens-" + shuffle);
            cfg.seed = 23L;
            cfg.collectionShuffle = shuffle;
            ClassLoader prevTccl = Thread.currentThread().getContextClassLoader();
            Thread.currentThread().setContextClassLoader(loader);
            RewindScheduler sched = RewindScheduler.startSession(cfg);
            Throwable err = null;
            try {
                Class<?> cls = Class.forName("coex.CallerSensitiveTarget", true, loader);
                cls.getMethod("verifyAll").invoke(null);
            } catch (Throwable t) {
                err = t;
            } finally {
                Thread.currentThread().setContextClassLoader(prevTccl);
                loader.close();
            }
            SessionResult res = sched.endSession(err);
            assertEquals("pass", res.status, "CallerSensitiveTarget failed (shuffle=" + shuffle + "): "
                    + (res.failure != null ? res.failure.message : ""));
        }
    }

    // -------------------------------------------------------------------------
    // I) targetReached and harness_error protocol signals
    // -------------------------------------------------------------------------

    @Test
    void targetReachedAndHarnessErrorProtocolSignals(@TempDir Path dir) throws Exception {
        List<String> testFrameworkJars = findClasspathJars(
                "junit-", "hamcrest-", "testng-", "jcommander-", "slf4j-", "opentest4j-", "apiguardian-");
        Path classesDir = dir.resolve("classes");
        compileSources(classesDir, Map.of(
                "coex/PassMainTarget.java",
                "package coex;\n"
                        + "public class PassMainTarget {\n"
                        + "    public static void main(String[] args) {\n"
                        + "        System.out.println(\"hello\");\n"
                        + "    }\n"
                        + "}\n",
                "coex/PassJUnit5Test.java",
                "package coex;\n"
                        + "import org.junit.jupiter.api.Test;\n"
                        + "import static org.junit.jupiter.api.Assertions.assertEquals;\n"
                        + "public class PassJUnit5Test {\n"
                        + "    @Test\n"
                        + "    void ok() {\n"
                        + "        assertEquals(2, 1 + 1);\n"
                        + "    }\n"
                        + "}\n",
                "coex/DisabledJUnit5Test.java",
                "package coex;\n"
                        + "import org.junit.jupiter.api.Disabled;\n"
                        + "import org.junit.jupiter.api.Test;\n"
                        + "@Disabled(\"skipped for protocol test\")\n"
                        + "public class DisabledJUnit5Test {\n"
                        + "    @Test\n"
                        + "    void skipped() {}\n"
                        + "}\n",
                "coex/PassJUnit4Test.java",
                "package coex;\n"
                        + "import org.junit.Test;\n"
                        + "import static org.junit.Assert.assertEquals;\n"
                        + "public class PassJUnit4Test {\n"
                        + "    @Test\n"
                        + "    public void ok() {\n"
                        + "        assertEquals(2, 1 + 1);\n"
                        + "    }\n"
                        + "}\n",
                "coex/IgnoredJUnit4Test.java",
                "package coex;\n"
                        + "import org.junit.Ignore;\n"
                        + "import org.junit.Test;\n"
                        + "public class IgnoredJUnit4Test {\n"
                        + "    @Ignore(\"skipped for protocol test\")\n"
                        + "    @Test\n"
                        + "    public void skipped() {}\n"
                        + "}\n",
                "coex/PassTestNGTest.java",
                "package coex;\n"
                        + "import org.testng.annotations.Test;\n"
                        + "import static org.testng.Assert.assertEquals;\n"
                        + "public class PassTestNGTest {\n"
                        + "    @Test\n"
                        + "    public void ok() {\n"
                        + "        assertEquals(1 + 1, 2);\n"
                        + "    }\n"
                        + "}\n"
        ), "11", testFrameworkJars);

        boolean[] isShadow = new boolean[1];
        Path rewindJar = resolveAgentJar(dir, isShadow);
        Path rewindHome = dir.resolve("rewind-home");
        Map<String, String> env = Map.of("REWIND_HOME", rewindHome.toAbsolutePath().toString());
        String cp = buildRunnerClasspath(isShadow[0], classesDir, testFrameworkJars);
        String javaExe = currentJavaExe();

        // 1. Passing main, JUnit5, JUnit4, and TestNG @Test -> targetReached=true + TARGET_START / TARGET_END
        for (String[] spec : new String[][]{
                {"pass-main", "coex.PassMainTarget", "main"},
                {"pass-junit5", "coex.PassJUnit5Test", "junit"},
                {"pass-junit4", "coex.PassJUnit4Test", "junit"},
                {"pass-testng", "coex.PassTestNGTest", "junit"}
        }) {
            Path runDir = dir.resolve(spec[0]);
            Path cfg = writeConfigJson(dir.resolve(spec[0] + ".json"), runDir, spec[1], spec[2], 1L, null, false);
            ProcessResult res = runSubprocess(List.of(
                    javaExe,
                    "-javaagent:" + rewindJar.toAbsolutePath(),
                    "-cp", cp,
                    "dev.rewind.agent.RewindRunner",
                    "--config", cfg.toAbsolutePath().toString()
            ), dir, env);
            assertEquals(0, res.exitCode, spec[0] + " failed:\n" + res.output);
            Map<String, Object> wr = readWorkerResult(runDir);
            assertEquals("pass", wr.get("status"));
            assertEquals(Boolean.TRUE, wr.get("targetReached"));
            assertEquals(spec[1], wr.get("targetName"));
            boolean sawStart = false;
            boolean sawEnd = false;
            for (CanonicalEvent ev : EventLog.readAll(runDir.resolve("events.jsonl"))) {
                if ("TARGET_START".equals(ev.op)) sawStart = true;
                if ("TARGET_END".equals(ev.op)) sawEnd = true;
            }
            assertTrue(sawStart, spec[0] + " missing TARGET_START event");
            assertTrue(sawEnd, spec[0] + " missing TARGET_END event");
        }

        // 2. Missing class, missing method, @Disabled JUnit5, and @Ignore JUnit4 -> targetReached=false & no TARGET_START
        for (String[] spec : new String[][]{
                {"missing-class", "coex.DoesNotExist", "main"},
                {"missing-method", "coex.PassMainTarget#noSuchMethod", "auto"},
                {"disabled-junit", "coex.DisabledJUnit5Test", "junit"},
                {"ignored-junit4", "coex.IgnoredJUnit4Test", "junit"}
        }) {
            Path runDir = dir.resolve(spec[0]);
            Path cfg = writeConfigJson(dir.resolve(spec[0] + ".json"), runDir, spec[1], spec[2], 1L, null, false);
            runSubprocess(List.of(
                    javaExe,
                    "-javaagent:" + rewindJar.toAbsolutePath(),
                    "-cp", cp,
                    "dev.rewind.agent.RewindRunner",
                    "--config", cfg.toAbsolutePath().toString()
            ), dir, env);
            Map<String, Object> wr = readWorkerResult(runDir);
            assertEquals(Boolean.FALSE, wr.get("targetReached"), spec[0] + " expected targetReached=false");
            assertEquals(spec[1], wr.get("targetName"));
            Path eventsFile = runDir.resolve("events.jsonl");
            if (Files.isRegularFile(eventsFile)) {
                for (CanonicalEvent ev : EventLog.readAll(eventsFile)) {
                    assertNotEquals("TARGET_START", ev.op, spec[0] + " must not emit TARGET_START");
                }
            }
        }

        // 3. Protocol mismatch (env & config) -> exit 2, harness_error, protocol_mismatch
        Path protoEnvRun = dir.resolve("proto-env");
        Path protoEnvCfg = writeConfigJson(
                dir.resolve("proto-env.json"), protoEnvRun, "coex.PassMainTarget", "main", 1L, null, false);
        Map<String, String> protoEnv = new HashMap<>(env);
        protoEnv.put("REWIND_CLI_PROTOCOL_VERSION", "99");
        ProcessResult protoEnvRes = runSubprocess(List.of(
                javaExe,
                "-javaagent:" + rewindJar.toAbsolutePath(),
                "-cp", cp,
                "dev.rewind.agent.RewindRunner",
                "--config", protoEnvCfg.toAbsolutePath().toString()
        ), dir, protoEnv);
        assertEquals(2, protoEnvRes.exitCode);
        assertHarnessError(readWorkerResult(protoEnvRun), "protocol_mismatch");

        Path protoCfgRun = dir.resolve("proto-cfg");
        Path protoCfg = writeConfigJson(
                dir.resolve("proto-cfg.json"), protoCfgRun, "coex.PassMainTarget", "main", 1L, 99, false);
        ProcessResult protoCfgRes = runSubprocess(List.of(
                javaExe,
                "-javaagent:" + rewindJar.toAbsolutePath(),
                "-cp", cp,
                "dev.rewind.agent.RewindRunner",
                "--config", protoCfg.toAbsolutePath().toString()
        ), dir, env);
        assertEquals(2, protoCfgRes.exitCode);
        assertHarnessError(readWorkerResult(protoCfgRun), "protocol_mismatch");

        // 4. Bootstrap conflict: agent JAR missing META-INF/rewind-rt-classes.txt -> bootstrap_classload_error
        Path strippedAgent = dir.resolve("stripped-agent.jar");
        try (JarFile srcJar = new JarFile(rewindJar.toFile());
             JarOutputStream jos = new JarOutputStream(Files.newOutputStream(strippedAgent), srcJar.getManifest())) {
            Enumeration<JarEntry> entries = srcJar.entries();
            while (entries.hasMoreElements()) {
                JarEntry je = entries.nextElement();
                String name = je.getName();
                if ("META-INF/MANIFEST.MF".equals(name) || "META-INF/rewind-rt-classes.txt".equals(name)) {
                    continue;
                }
                jos.putNextEntry(new JarEntry(name));
                if (!je.isDirectory()) {
                    try (InputStream in = srcJar.getInputStream(je)) {
                        in.transferTo(jos);
                    }
                }
                jos.closeEntry();
            }
        }
        Path bootRun = dir.resolve("boot-conflict");
        Path bootCfg = writeConfigJson(
                dir.resolve("boot-conflict.json"), bootRun, "coex.PassMainTarget", "main", 1L, null, false);
        ProcessResult bootRes = runSubprocess(List.of(
                javaExe,
                "-javaagent:" + strippedAgent.toAbsolutePath(),
                "-cp", cp,
                "dev.rewind.agent.RewindRunner",
                "--config", bootCfg.toAbsolutePath().toString()
        ), dir, env);
        assertEquals(2, bootRes.exitCode, "Expected exit 2 for bootstrap conflict:\n" + bootRes.output);
        assertHarnessError(readWorkerResult(bootRun), "bootstrap_classload_error");

        // 5. Invalid config JSON with REWIND_RUN_DIR set -> exit 2, config_error
        Path invalidCfgRun = dir.resolve("invalid-cfg-run");
        Files.createDirectories(invalidCfgRun);
        Path invalidCfg = dir.resolve("invalid.json");
        Files.writeString(invalidCfg, "{not valid json", StandardCharsets.UTF_8);
        Map<String, String> invalidEnv = new HashMap<>(env);
        invalidEnv.put("REWIND_RUN_DIR", invalidCfgRun.toAbsolutePath().toString());
        ProcessResult invalidRes = runSubprocess(List.of(
                javaExe,
                "-javaagent:" + rewindJar.toAbsolutePath(),
                "-cp", cp,
                "dev.rewind.agent.RewindRunner",
                "--config", invalidCfg.toAbsolutePath().toString()
        ), dir, invalidEnv);
        assertEquals(2, invalidRes.exitCode);
        assertHarnessError(readWorkerResult(invalidCfgRun), "config_error");
    }

    @SuppressWarnings("unchecked")
    private static void assertHarnessError(Map<String, Object> wr, String expectedCause) {
        assertEquals("harness_error", wr.get("status"));
        assertEquals(expectedCause, wr.get("conflictCause"));
        assertEquals(Boolean.FALSE, wr.get("targetReached"));
        Map<String, Object> failure = (Map<String, Object>) wr.get("failure");
        assertNotNull(failure, "Expected failure object in harness_error result");
        assertEquals(expectedCause, failure.get("kind"));
    }

    // -------------------------------------------------------------------------
    // J) Multi-JDK coexistence and caller-sensitive smoke (Java 8 through 25+)
    // -------------------------------------------------------------------------

    @Test
    void multiJdkCoexistenceAndCallerSensitiveSmoke(@TempDir Path dir) throws Exception {
        Path classesDir = dir.resolve("java8-classes");
        String src = ""
                + "package coex;\n"
                + "import java.lang.invoke.MethodHandles;\n"
                + "public class Java8LookupTarget {\n"
                + "    public static void main(String[] args) throws Exception {\n"
                + "        MethodHandles.Lookup direct = MethodHandles.lookup();\n"
                + "        if (direct.lookupClass() != Java8LookupTarget.class) {\n"
                + "            throw new AssertionError(\"Direct mismatch: \" + direct.lookupClass());\n"
                + "        }\n"
                + "        MethodHandles.Lookup refl = (MethodHandles.Lookup) MethodHandles.class\n"
                + "                .getMethod(\"lookup\").invoke(null);\n"
                + "        if (refl.lookupClass() != Java8LookupTarget.class) {\n"
                + "            throw new AssertionError(\"Reflective mismatch: \" + refl.lookupClass());\n"
                + "        }\n"
                + "    }\n"
                + "}\n";
        compileSources(classesDir, Map.of("coex/Java8LookupTarget.java", src), "8", null);

        boolean[] isShadow = new boolean[1];
        Path rewindJar = resolveAgentJar(dir, isShadow);
        Path jacocoJar = extractJacocoAgentJar(dir);
        Path rewindHome = dir.resolve("rewind-home");
        Map<String, String> env = Map.of("REWIND_HOME", rewindHome.toAbsolutePath().toString());
        String cp = buildRunnerClasspath(isShadow[0], classesDir, null);

        Map<Integer, Path> jdksByMajor = discoverAvailableJdks();
        assertFalse(jdksByMajor.isEmpty(), "Expected at least current JDK");

        for (Map.Entry<Integer, Path> entry : jdksByMajor.entrySet()) {
            int major = entry.getKey();
            String javaBin = entry.getValue().toAbsolutePath().toString();
            Path runDir = dir.resolve("jdk-" + major + "-run");
            Path cfg = writeConfigJson(
                    dir.resolve("jdk-" + major + ".json"),
                    runDir, "coex.Java8LookupTarget", "main", 31L, null, false);

            List<String> cmd = new ArrayList<>();
            cmd.add(javaBin);
            cmd.add("-javaagent:" + rewindJar.toAbsolutePath());
            if (major <= 23) {
                Path exec = dir.resolve("jdk-" + major + ".exec");
                cmd.add("-javaagent:" + jacocoJar.toAbsolutePath() + "=destfile=" + exec.toAbsolutePath());
            }
            cmd.add("-cp");
            cmd.add(cp);
            cmd.add("dev.rewind.agent.RewindRunner");
            cmd.add("--config");
            cmd.add(cfg.toAbsolutePath().toString());

            ProcessResult res = runSubprocess(cmd, dir, env);
            assertEquals(0, res.exitCode, "JDK " + major + " (" + javaBin + ") failed:\n" + res.output);
            assertNoCircularityOrIllegalLookup(res.output);
            Map<String, Object> wr = readWorkerResult(runDir);
            assertEquals("pass", wr.get("status"), "JDK " + major + " status mismatch");
            assertEquals(Boolean.TRUE, wr.get("targetReached"), "JDK " + major + " targetReached mismatch");
        }
        System.out.println("Tested coexistence JDK majors: " + jdksByMajor.keySet());
    }

    private static Map<Integer, Path> discoverAvailableJdks() {
        List<Path> candidates = new ArrayList<>();
        candidates.add(Path.of(System.getProperty("java.home"), "bin", "java"));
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
        if (userHome != null) {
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
            if (major >= 8 && !byMajor.containsKey(major)) {
                byMajor.put(major, javaBin);
            }
        }
        return byMajor;
    }

    private static int probeJavaMajor(Path javaBin) {
        try {
            ProcessResult res = runSubprocess(List.of(javaBin.toAbsolutePath().toString(), "-version"), null, null);
            if (res.exitCode != 0) {
                return -1;
            }
            for (String line : res.output.split("\\R")) {
                int q1 = line.indexOf('"');
                int q2 = q1 >= 0 ? line.indexOf('"', q1 + 1) : -1;
                if (q1 >= 0 && q2 > q1) {
                    String ver = line.substring(q1 + 1, q2);
                    if (ver.startsWith("1.")) {
                        ver = ver.substring(2);
                    }
                    int dot = ver.indexOf('.');
                    int dash = ver.indexOf('-');
                    int end = ver.length();
                    if (dot >= 0) end = Math.min(end, dot);
                    if (dash >= 0) end = Math.min(end, dash);
                    return Integer.parseInt(ver.substring(0, end));
                }
            }
        } catch (Throwable ignored) {
        }
        return -1;
    }
}
