package dev.rewind.agent;

import org.junit.jupiter.api.Assumptions;
import org.junit.jupiter.api.DynamicContainer;
import org.junit.jupiter.api.DynamicNode;
import org.junit.jupiter.api.DynamicTest;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.TestFactory;
import org.opentest4j.AssertionFailedError;

import java.io.File;
import java.io.IOException;
import java.io.InputStream;
import java.net.JarURLConnection;
import java.net.URISyntaxException;
import java.net.URL;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.security.CodeSource;
import java.util.ArrayList;
import java.util.Collections;
import java.util.Comparator;
import java.util.Enumeration;
import java.util.LinkedHashMap;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.TreeMap;
import java.util.TreeSet;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.atomic.AtomicReference;
import java.util.jar.JarEntry;
import java.util.jar.JarFile;
import java.util.regex.Matcher;
import java.util.regex.Pattern;
import java.util.stream.Stream;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;
import static org.junit.jupiter.api.Assertions.fail;

/**
 * Differential semantics harness: every fixture in {@code semdiff/*.java} (test resources) is compiled with each
 * available JDK's own {@code javac} and run without the agent ({@code none}), with {@code -javaagent} only
 * ({@code inactive}), and under {@link RewindRunner} with the scheduler active ({@code active}, {@code active-stale},
 * {@code active-race}), or with the tier2 sync-sketch profile agent attached as RewindProfilePlugin does
 * ({@code profile}: observation only). The {@code SEMDIFF } stdout lines of every agent mode must equal the
 * {@code none} run's; {@code inactive} and {@code profile} must also keep its exit code, active modes must end with
 * worker status {@code pass}.
 *
 * <p>Fixture convention: default-package {@code public class <Name>} with {@code main}; optional comment directives
 * {@code // semdiff-min-jdk: N} (default 8), {@code // semdiff-modes: a,b} (default {@code inactive,active}),
 * {@code // semdiff-hidden: <Name>.hidden} (sources in {@code semdiff/<Name>.hidden/*.java} are compiled, with the
 * fixture classes on their compile classpath, into a directory that is NOT on the run classpath; its path is passed
 * as {@code -Dsemdiff.hidden=<dir>}).
 *
 * <p>Environment: {@code SEMDIFF_FIXTURE=<substring>[,<substring>...]} and {@code SEMDIFF_JDKS=8,17} narrow the matrix;
 * {@code REWIND_TEST_JDK_HOMES=<home>:<home>} adds JDKs.
 */
public class SemanticsDifferentialTest {

    private static final String RESOURCE_DIR = "semdiff";
    private static final String LINE_PREFIX = "SEMDIFF ";
    private static final long CHILD_TIMEOUT_SECONDS = 60;
    private static final int TAIL_LINES = 40;
    /**
     * Highest major picked up by directory scanning: the agent runtime supports Java 8 through 25 (its ASM rejects
     * newer class files with "Unsupported class file major version"). Newer JDKs run only when named explicitly in
     * REWIND_TEST_JDK_HOMES (or when they are the running JVM).
     */
    private static final int MAX_SCANNED_MAJOR = 25;
    private static final List<String> ALL_AGENT_MODES =
            List.of("inactive", "active", "active-stale", "active-race", "profile");
    private static final List<String> DEFAULT_AGENT_MODES = List.of("inactive", "active");
    private static final List<String> FORBIDDEN_IN_AGENT_MODES = List.of(
            "VerifyError",
            "NoSuchMethodError",
            "ClassFormatError",
            "IncompatibleClassChangeError",
            "[rewind-agent] Warning: failed to transform");
    private static final Pattern DIRECTIVE =
            Pattern.compile("^\\s*//\\s*semdiff-([a-z-]+)\\s*:\\s*(.*?)\\s*$");

    /** Majors actually exercised by a completed (fixture x JDK) test, for the final matrix line. */
    private static final Set<Integer> EXERCISED_MAJORS = Collections.synchronizedSet(new TreeSet<>());
    private static final List<String> MATRIX = Collections.synchronizedList(new ArrayList<>());

    // -------------------------------------------------------------------------
    // Model
    // -------------------------------------------------------------------------

    private static final class Fixture {
        final String name;
        final String source;
        final int minJdk;
        final List<String> modes;
        final String hiddenDirName;
        /** file name -> source, for the hidden directory (empty when none). */
        final Map<String, String> hiddenSources;

        Fixture(String name, String source, int minJdk, List<String> modes, String hiddenDirName,
                Map<String, String> hiddenSources) {
            this.name = name;
            this.source = source;
            this.minJdk = minJdk;
            this.modes = modes;
            this.hiddenDirName = hiddenDirName;
            this.hiddenSources = hiddenSources;
        }
    }

    private static final class Jdk {
        final int major;
        final Path home;

        Jdk(int major, Path home) {
            this.major = major;
            this.home = home;
        }

        Path java() {
            return home.resolve("bin").resolve("java");
        }

        Path javac() {
            return home.resolve("bin").resolve("javac");
        }
    }

    private static final class ChildResult {
        final int exitCode;
        final String stdout;
        final String stderr;

        ChildResult(int exitCode, String stdout, String stderr) {
            this.exitCode = exitCode;
            this.stdout = stdout;
            this.stderr = stderr;
        }

        String combined() {
            return "--- stdout ---\n" + stdout + "\n--- stderr ---\n" + stderr;
        }

        List<String> semdiffLines() {
            List<String> out = new ArrayList<>();
            for (String line : stdout.split("\\R", -1)) {
                if (line.startsWith(LINE_PREFIX)) {
                    out.add(line);
                }
            }
            return out;
        }
    }

    // -------------------------------------------------------------------------
    // Factory
    // -------------------------------------------------------------------------

    @TestFactory
    List<DynamicNode> semanticsAreUnchangedByTheAgent() throws Exception {
        Map<String, String> resources = loadSemdiffResources();
        List<Fixture> fixtures = parseFixtures(resources);
        String fixtureFilter = System.getenv("SEMDIFF_FIXTURE");
        if (fixtureFilter != null && !fixtureFilter.isBlank()) {
            List<String> wanted = new ArrayList<>();
            for (String s : fixtureFilter.split(",")) {
                if (!s.isBlank()) {
                    wanted.add(s.trim());
                }
            }
            fixtures.removeIf(f -> wanted.stream().noneMatch(f.name::contains));
        }
        Map<Integer, Jdk> jdks = discoverJdks();
        String jdkFilter = System.getenv("SEMDIFF_JDKS");
        if (jdkFilter != null && !jdkFilter.isBlank()) {
            Set<Integer> wanted = new TreeSet<>();
            for (String s : jdkFilter.split(",")) {
                if (!s.isBlank()) {
                    wanted.add(Integer.parseInt(s.trim()));
                }
            }
            jdks.keySet().retainAll(wanted);
        }
        System.out.println("semdiff fixtures: " + fixtures.stream().map(f -> f.name).toList()
                + " jdks: " + describeJdks(jdks));

        List<DynamicNode> tests = new ArrayList<>();
        if (fixtures.isEmpty()) {
            tests.add(DynamicTest.dynamicTest("no fixtures", () ->
                    fail("No semdiff fixture found on the test classpath"
                            + (fixtureFilter != null ? " matching SEMDIFF_FIXTURE=" + fixtureFilter : ""))));
            return tests;
        }
        if (jdks.isEmpty()) {
            tests.add(DynamicTest.dynamicTest("no jdks", () ->
                    fail("No JDK with bin/javac found" + (jdkFilter != null ? " for SEMDIFF_JDKS=" + jdkFilter : ""))));
            return tests;
        }
        for (Fixture fx : fixtures) {
            for (Jdk jdk : jdks.values()) {
                if (jdk.major < fx.minJdk) {
                    continue;
                }
                // One container per fixture x JDK; one test per mode, so reports name fixture, JDK and mode.
                // JUnit runs a container's children in order: "none" compiles and records the reference.
                String id = fx.name + " jdk" + jdk.major;
                AtomicReference<FixtureRun> ref = new AtomicReference<>();
                List<DynamicTest> children = new ArrayList<>();
                children.add(DynamicTest.dynamicTest(id + " none", () -> {
                    FixtureRun run = FixtureRun.prepare(fx, jdk);
                    ref.set(run);
                    if (fx.modes.isEmpty()) {
                        run.finish();
                    }
                }));
                for (int i = 0; i < fx.modes.size(); i++) {
                    String mode = fx.modes.get(i);
                    boolean last = i == fx.modes.size() - 1;
                    children.add(DynamicTest.dynamicTest(id + " " + mode, () -> {
                        FixtureRun run = ref.get();
                        if (run == null) {
                            fail("Not run: the no-agent reference run (" + id + " none) failed");
                        }
                        String failure;
                        try {
                            failure = run.check(mode);
                        } finally {
                            if (last) {
                                run.finish();
                            }
                        }
                        if (failure != null) {
                            fail("Agent changed program semantics:\n\n" + failure);
                        }
                    }));
                }
                tests.add(DynamicContainer.dynamicContainer(id, children));
            }
        }
        tests.add(DynamicTest.dynamicTest("matrix summary", () -> {
            System.out.println("semdiff matrix: " + MATRIX.size() + " runs; JDK majors exercised: " + EXERCISED_MAJORS);
        }));
        return tests;
    }

    /**
     * The harness itself must fail, with a readable line diff, when an agent mode prints different SEMDIFF lines.
     * The probe's output legitimately depends on the agent being attached (the rewind runtime becomes loadable).
     */
    @Test
    void harnessReportsDivergenceAsReadableDiff() throws Exception {
        Path home = Path.of(System.getProperty("java.home"));
        if (!Files.isExecutable(home.resolve("bin").resolve("javac")) && home.getParent() != null) {
            home = home.getParent(); // JDK 8 style java.home ending in /jre
        }
        Assumptions.assumeTrue(Files.isExecutable(home.resolve("bin").resolve("javac")),
                "running JVM has no javac: " + home);
        Jdk jdk = new Jdk(probeMajor(home.resolve("bin").resolve("java")), home);
        String probe = ""
                + "public class SemdiffHarnessSelfTestProbe {\n"
                + "    public static void main(String[] args) {\n"
                + "        System.out.println(\"SEMDIFF stable line\");\n"
                + "        boolean rt;\n"
                + "        try { Class.forName(\"dev.rewind.rt.RewindHooks\"); rt = true; }\n"
                + "        catch (Throwable t) { rt = false; }\n"
                + "        System.out.println(\"SEMDIFF rewind runtime visible \" + rt);\n"
                + "    }\n"
                + "}\n";
        Fixture fx = new Fixture("SemdiffHarnessSelfTestProbe", probe, 8, List.of("inactive"), null, Map.of());
        AssertionFailedError err = assertThrows(AssertionFailedError.class, () -> runFixture(fx, jdk));
        String msg = err.getMessage();
        assertTrue(msg.contains("fixture=SemdiffHarnessSelfTestProbe jdk=" + jdk.major), msg);
        assertTrue(msg.contains("mode=inactive"), msg);
        assertTrue(msg.contains("first difference at SEMDIFF line 2"), msg);
        assertTrue(msg.contains("  - SEMDIFF rewind runtime visible false"), msg);
        assertTrue(msg.contains("  + SEMDIFF rewind runtime visible true"), msg);
        assertTrue(msg.contains("last " + TAIL_LINES + " lines of inactive output"), msg);
    }

    private static String describeJdks(Map<Integer, Jdk> jdks) {
        StringBuilder sb = new StringBuilder("{");
        for (Jdk j : jdks.values()) {
            if (sb.length() > 1) {
                sb.append(", ");
            }
            sb.append(j.major).append('=').append(j.home);
        }
        return sb.append('}').toString();
    }

    // -------------------------------------------------------------------------
    // One fixture x JDK
    // -------------------------------------------------------------------------

    /** Runs every declared mode of one fixture on one JDK and fails with all divergences (used by the self-test). */
    private static void runFixture(Fixture fx, Jdk jdk) throws Exception {
        FixtureRun run = FixtureRun.prepare(fx, jdk);
        List<String> failures = new ArrayList<>();
        try {
            for (String mode : fx.modes) {
                String failure = run.check(mode);
                if (failure != null) {
                    failures.add(failure);
                }
            }
        } finally {
            run.finish();
        }
        if (!failures.isEmpty()) {
            fail("Agent changed program semantics:\n\n" + String.join("\n\n", failures));
        }
    }

    /** State of one fixture x JDK: compiled classes and the no-agent reference run. */
    private static final class FixtureRun {
        final Fixture fx;
        final Jdk jdk;
        final Path agentJar;
        final Path work;
        final Path classes;
        final Path hidden;
        final Path rewindHome;
        final ChildResult ref;
        final List<String> refLines;
        boolean anyFailed;

        private FixtureRun(Fixture fx, Jdk jdk, Path agentJar, Path work, Path classes, Path hidden, Path rewindHome,
                           ChildResult ref) {
            this.fx = fx;
            this.jdk = jdk;
            this.agentJar = agentJar;
            this.work = work;
            this.classes = classes;
            this.hidden = hidden;
            this.rewindHome = rewindHome;
            this.ref = ref;
            this.refLines = ref.semdiffLines();
        }

        /** Compiles the fixture (and hidden sources) with the JDK's own javac and runs it without the agent. */
        static FixtureRun prepare(Fixture fx, Jdk jdk) throws Exception {
            Path agentJar = locateAgentJar();
            assertTrue(agentJar != null, "rewind-agent-all.jar not found (run :rewind-agent:shadowJar, or under "
                    + "Bazel depend on :rewind_agent_shadow as data)");
            Path work = Files.createTempDirectory("semdiff-" + fx.name + "-jdk" + jdk.major + "-");
            boolean ok = false;
            try {
                Path src = work.resolve("src");
                Path classes = work.resolve("classes");
                Path hidden = work.resolve("hidden");
                Files.createDirectories(src);
                Files.createDirectories(classes);
                Files.createDirectories(hidden);
                Path srcFile = src.resolve(fx.name + ".java");
                Files.writeString(srcFile, fx.source, StandardCharsets.UTF_8);
                compile(jdk, classes, null, List.of(srcFile), fx.name);
                if (!fx.hiddenSources.isEmpty()) {
                    Path hiddenSrc = work.resolve("hidden-src");
                    Files.createDirectories(hiddenSrc);
                    List<Path> files = new ArrayList<>();
                    for (Map.Entry<String, String> e : fx.hiddenSources.entrySet()) {
                        Path f = hiddenSrc.resolve(e.getKey());
                        Files.writeString(f, e.getValue(), StandardCharsets.UTF_8);
                        files.add(f);
                    }
                    compile(jdk, hidden, classes, files, fx.name + " (" + fx.hiddenDirName + ")");
                }
                Path rewindHome = work.resolve("rewind-home");
                Files.createDirectories(rewindHome);
                ChildResult ref = runChild(jdk, fx, "none", work, classes, hidden, rewindHome, agentJar);
                List<String> refLines = ref.semdiffLines();
                if (ref.exitCode != 0 || refLines.isEmpty()) {
                    fail("Fixture " + fx.name + " is broken on JDK " + jdk.major + ": the no-agent run must exit 0 and"
                            + " print at least one '" + LINE_PREFIX + "' line (exit=" + ref.exitCode + ", lines="
                            + refLines.size() + ")\n" + tail(ref.combined()));
                }
                EXERCISED_MAJORS.add(jdk.major);
                ok = true;
                return new FixtureRun(fx, jdk, agentJar, work, classes, hidden, rewindHome, ref);
            } finally {
                if (!ok) {
                    System.out.println("semdiff work dir kept: " + work);
                }
            }
        }

        /** Runs one agent mode; returns null when it matches the reference, else a readable failure report. */
        String check(String mode) throws Exception {
            ChildResult res = runChild(jdk, fx, mode, work, classes, hidden, rewindHome, agentJar);
            List<String> lines = res.semdiffLines();
            List<String> problems = new ArrayList<>();
            if (!lines.equals(refLines)) {
                problems.add("SEMDIFF lines differ\n" + diff(refLines, lines));
            }
            if ((mode.equals("inactive") || mode.equals("profile")) && res.exitCode != ref.exitCode) {
                problems.add("exit code " + res.exitCode + " != no-agent exit code " + ref.exitCode);
            }
            if (mode.startsWith("active")) {
                String status = workerStatus(work.resolve("run-" + mode));
                if (!"pass".equals(status)) {
                    problems.add("worker status " + status + " (expected pass)");
                }
            }
            String refCombined = ref.combined();
            for (String bad : FORBIDDEN_IN_AGENT_MODES) {
                if (res.combined().contains(bad) && !refCombined.contains(bad)) {
                    problems.add("output contains '" + bad + "'");
                }
            }
            boolean same = problems.isEmpty();
            String summary = "semdiff " + fx.name + " jdk" + jdk.major + " " + mode + " " + (same ? "SAME" : "DIFF");
            System.out.println(summary);
            MATRIX.add(summary);
            if (same) {
                return null;
            }
            anyFailed = true;
            return "fixture=" + fx.name + " jdk=" + jdk.major + " (" + jdk.home + ") mode=" + mode + "\n"
                    + String.join("\n", problems) + "\n"
                    + "expected (none): " + refLines + "\n"
                    + "actual (" + mode + "): " + lines + "\n"
                    + "last " + TAIL_LINES + " lines of " + mode + " output:\n" + tail(res.combined());
        }

        /** Deletes the work dir when every mode matched; keeps (and prints) it otherwise. */
        void finish() {
            if (anyFailed) {
                System.out.println("semdiff work dir kept: " + work);
            } else {
                deleteRecursively(work);
            }
        }
    }

    private static ChildResult runChild(Jdk jdk, Fixture fx, String mode, Path work, Path classes, Path hidden,
                                        Path rewindHome, Path agentJar) throws Exception {
        List<String> cmd = new ArrayList<>();
        cmd.add(jdk.java().toString());
        if (mode.equals("profile")) {
            // Exactly how RewindProfileBuildService.buildProfileJvmArgs attaches the tier2 sync-sketch agent
            // (sample rate left at its default of 1 = every event).
            Path profileDir = work.resolve("profile-out");
            Files.createDirectories(profileDir);
            cmd.add("-javaagent:" + agentJar + "=mode=profile,tier=tier2");
            cmd.add("-Drewind.sketchOut=" + profileDir.resolve("tier2-sketch.json").toAbsolutePath());
            cmd.add("-Drewind.profile=tier2");
            cmd.add("-Drewind.eventsOut=" + profileDir.resolve("events.jsonl").toAbsolutePath());
        } else if (!mode.equals("none")) {
            cmd.add("-javaagent:" + agentJar);
        }
        cmd.add("-Dsemdiff.hidden=" + hidden.toAbsolutePath());
        cmd.add("-cp");
        cmd.add(classes.toAbsolutePath().toString());
        if (mode.startsWith("active")) {
            Path runDir = work.resolve("run-" + mode);
            Files.createDirectories(runDir);
            Path cfg = work.resolve("config-" + mode + ".json");
            Files.writeString(cfg, configJson(runDir, fx.name, mode), StandardCharsets.UTF_8);
            cmd.add("dev.rewind.agent.RewindRunner");
            cmd.add("--config");
            cmd.add(cfg.toAbsolutePath().toString());
        } else {
            cmd.add(fx.name);
        }
        return exec(cmd, work, Map.of("REWIND_HOME", rewindHome.toAbsolutePath().toString()),
                fx.name + " jdk" + jdk.major + " " + mode);
    }

    /** Mirrors {@code write_config_json} in .github/workflows/multi-jdk-smoke.sh. */
    private static String configJson(Path runDir, String target, String mode) {
        StringBuilder sb = new StringBuilder("{");
        sb.append("\"runId\":\"semdiff-").append(mode).append("\",");
        sb.append("\"runDir\":\"").append(escapeJson(runDir.toAbsolutePath().toString())).append("\",");
        sb.append("\"mode\":\"run\",");
        sb.append("\"strategy\":\"pct\",");
        sb.append("\"seed\":7,");
        sb.append("\"depth\":3,");
        sb.append("\"maxSteps\":100000,");
        sb.append("\"timeoutVirtualNs\":30000000000,");
        sb.append("\"target\":\"").append(escapeJson(target)).append("\",");
        sb.append("\"targetKind\":\"main\",");
        sb.append("\"recordManifest\":true");
        if (mode.equals("active-stale")) {
            sb.append(",\"staleReads\":true");
        } else if (mode.equals("active-race")) {
            sb.append(",\"detectRaces\":true");
        }
        return sb.append('}').toString();
    }

    private static String workerStatus(Path runDir) throws IOException {
        Path res = runDir.resolve(".worker_result.json");
        if (!Files.isRegularFile(res)) {
            return "<missing " + res + ">";
        }
        Map<String, Object> wr = RewindRunner.parseJsonObject(Files.readString(res, StandardCharsets.UTF_8));
        Object status = wr.get("status");
        if ("pass".equals(status)) {
            return "pass";
        }
        return status + " failure=" + wr.get("failure");
    }

    private static void compile(Jdk jdk, Path outDir, Path classpath, List<Path> files, String label) throws Exception {
        List<String> cmd = new ArrayList<>();
        cmd.add(jdk.javac().toString());
        cmd.add("-nowarn");
        cmd.add("-encoding");
        cmd.add("UTF-8");
        cmd.add("-d");
        cmd.add(outDir.toAbsolutePath().toString());
        if (classpath != null) {
            cmd.add("-cp");
            cmd.add(classpath.toAbsolutePath().toString());
        }
        for (Path f : files) {
            cmd.add(f.toAbsolutePath().toString());
        }
        ChildResult res = exec(cmd, outDir.getParent(), Map.of(), "javac " + label + " jdk" + jdk.major);
        if (res.exitCode != 0) {
            fail("javac (JDK " + jdk.major + ") failed for " + label + ":\n" + res.combined());
        }
    }

    private static ChildResult exec(List<String> cmd, Path workDir, Map<String, String> env, String label)
            throws Exception {
        Path out = Files.createTempFile(workDir, "child-", ".out");
        Path err = Files.createTempFile(workDir, "child-", ".err");
        ProcessBuilder pb = new ProcessBuilder(cmd);
        pb.directory(workDir.toFile());
        pb.redirectOutput(out.toFile());
        pb.redirectError(err.toFile());
        pb.redirectInput(ProcessBuilder.Redirect.from(new File(isWindows() ? "NUL" : "/dev/null")));
        pb.environment().putAll(env);
        Process proc = pb.start();
        boolean finished = proc.waitFor(CHILD_TIMEOUT_SECONDS, TimeUnit.SECONDS);
        if (!finished) {
            proc.descendants().forEach(ProcessHandle::destroyForcibly);
            proc.destroyForcibly();
            proc.waitFor(10, TimeUnit.SECONDS);
        }
        ChildResult res = new ChildResult(finished ? proc.exitValue() : -1,
                Files.readString(out, StandardCharsets.UTF_8), Files.readString(err, StandardCharsets.UTF_8));
        if (!finished) {
            fail("Timed out after " + CHILD_TIMEOUT_SECONDS + " s: " + label + "\n" + String.join(" ", cmd) + "\n"
                    + tail(res.combined()));
        }
        return res;
    }

    private static boolean isWindows() {
        return System.getProperty("os.name", "").toLowerCase().contains("win");
    }

    private static String tail(String text) {
        String[] lines = text.split("\\R", -1);
        int from = Math.max(0, lines.length - TAIL_LINES);
        StringBuilder sb = new StringBuilder();
        for (int i = from; i < lines.length; i++) {
            sb.append("    | ").append(lines[i]).append('\n');
        }
        return sb.toString();
    }

    /** Small line diff: common prefix, then the differing remainder of both sides. */
    private static String diff(List<String> expected, List<String> actual) {
        int i = 0;
        while (i < expected.size() && i < actual.size() && expected.get(i).equals(actual.get(i))) {
            i++;
        }
        StringBuilder sb = new StringBuilder();
        sb.append("  first difference at SEMDIFF line ").append(i + 1).append('\n');
        for (int k = i; k < expected.size(); k++) {
            sb.append("  - ").append(expected.get(k)).append('\n');
        }
        for (int k = i; k < actual.size(); k++) {
            sb.append("  + ").append(actual.get(k)).append('\n');
        }
        return sb.toString().stripTrailing();
    }

    private static String escapeJson(String s) {
        return s.replace("\\", "\\\\").replace("\"", "\\\"");
    }

    private static void deleteRecursively(Path root) {
        try (Stream<Path> walk = Files.walk(root)) {
            walk.sorted(Comparator.reverseOrder()).forEach(p -> {
                try {
                    Files.deleteIfExists(p);
                } catch (IOException ignored) {
                }
            });
        } catch (IOException ignored) {
        }
    }

    // -------------------------------------------------------------------------
    // Agent jar
    // -------------------------------------------------------------------------

    /**
     * Same search as {@code AgentCoexistenceTest.locateShadowAgentJar}: Gradle runs tests from the project dir
     * ({@code build/libs}); Bazel runs from the runfiles root, where {@code :rewind_agent_shadow} (data) lives at
     * {@code java/rewind-agent/build/libs/rewind-agent-all.jar}.
     */
    private static Path locateAgentJar() throws IOException {
        for (String dir : new String[]{"build/libs", "rewind-agent/build/libs", "java/rewind-agent/build/libs"}) {
            Path d = Path.of(dir);
            if (!Files.isDirectory(d)) {
                continue;
            }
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
        return null;
    }

    // -------------------------------------------------------------------------
    // Fixture discovery (directory or jar on the test classpath)
    // -------------------------------------------------------------------------

    /** Returns resource path (relative to semdiff/, e.g. "Foo.java", "Foo.hidden/Bar.java") -> content. */
    private static Map<String, String> loadSemdiffResources() throws IOException {
        Map<String, String> out = new TreeMap<>();
        Set<String> roots = new LinkedHashSet<>();
        ClassLoader cl = SemanticsDifferentialTest.class.getClassLoader();
        for (String probe : new String[]{RESOURCE_DIR, RESOURCE_DIR + "/"}) {
            Enumeration<URL> urls = cl.getResources(probe);
            while (urls.hasMoreElements()) {
                addRootFromResourceUrl(urls.nextElement(), roots);
            }
        }
        CodeSource cs = SemanticsDifferentialTest.class.getProtectionDomain().getCodeSource();
        if (cs != null && cs.getLocation() != null) {
            try {
                roots.add(Path.of(cs.getLocation().toURI()).toString());
            } catch (URISyntaxException | IllegalArgumentException ignored) {
            }
        }
        String cp = System.getProperty("java.class.path", "");
        for (String entry : cp.split(File.pathSeparator)) {
            if (!entry.isBlank()) {
                roots.add(entry);
            }
        }
        for (String root : roots) {
            Path p = Path.of(root);
            if (Files.isDirectory(p)) {
                Path dir = p.resolve(RESOURCE_DIR);
                if (Files.isDirectory(dir)) {
                    try (Stream<Path> walk = Files.walk(dir)) {
                        for (Path f : walk.filter(Files::isRegularFile).toList()) {
                            String rel = dir.relativize(f).toString().replace('\\', '/');
                            if (rel.endsWith(".java")) {
                                out.putIfAbsent(rel, Files.readString(f, StandardCharsets.UTF_8));
                            }
                        }
                    }
                }
            } else if (Files.isRegularFile(p) && root.endsWith(".jar")) {
                try (JarFile jar = new JarFile(p.toFile())) {
                    Enumeration<JarEntry> entries = jar.entries();
                    while (entries.hasMoreElements()) {
                        JarEntry e = entries.nextElement();
                        String n = e.getName();
                        if (!e.isDirectory() && n.startsWith(RESOURCE_DIR + "/") && n.endsWith(".java")) {
                            try (InputStream in = jar.getInputStream(e)) {
                                out.putIfAbsent(n.substring(RESOURCE_DIR.length() + 1),
                                        new String(in.readAllBytes(), StandardCharsets.UTF_8));
                            }
                        }
                    }
                }
            }
        }
        return out;
    }

    private static void addRootFromResourceUrl(URL url, Set<String> roots) {
        try {
            if ("file".equals(url.getProtocol())) {
                Path dir = Path.of(url.toURI());
                Path parent = dir.getParent();
                if (parent != null) {
                    roots.add(parent.toString());
                }
            } else if ("jar".equals(url.getProtocol())) {
                JarURLConnection conn = (JarURLConnection) url.openConnection();
                roots.add(Path.of(conn.getJarFileURL().toURI()).toString());
            }
        } catch (Exception ignored) {
        }
    }

    private static List<Fixture> parseFixtures(Map<String, String> resources) {
        List<Fixture> fixtures = new ArrayList<>();
        for (Map.Entry<String, String> e : resources.entrySet()) {
            String rel = e.getKey();
            if (rel.contains("/")) {
                continue; // hidden sources, picked up through the owning fixture's directive
            }
            String name = rel.substring(0, rel.length() - ".java".length());
            int minJdk = 8;
            List<String> modes = DEFAULT_AGENT_MODES;
            String hiddenDir = null;
            for (String line : e.getValue().split("\\R")) {
                Matcher m = DIRECTIVE.matcher(line);
                if (!m.matches()) {
                    continue;
                }
                String key = m.group(1);
                String value = m.group(2);
                switch (key) {
                    case "min-jdk" -> minJdk = Integer.parseInt(value);
                    case "modes" -> {
                        List<String> parsed = new ArrayList<>();
                        for (String s : value.split(",")) {
                            String mode = s.trim();
                            if (mode.isEmpty()) {
                                continue;
                            }
                            if (!ALL_AGENT_MODES.contains(mode)) {
                                throw new IllegalArgumentException("semdiff/" + rel + ": unknown mode '" + mode
                                        + "' (allowed: " + ALL_AGENT_MODES + ")");
                            }
                            parsed.add(mode);
                        }
                        modes = List.copyOf(parsed);
                    }
                    case "hidden" -> hiddenDir = value;
                    default -> throw new IllegalArgumentException(
                            "semdiff/" + rel + ": unknown directive 'semdiff-" + key + "'");
                }
            }
            Map<String, String> hidden = new LinkedHashMap<>();
            if (hiddenDir != null) {
                String prefix = hiddenDir.endsWith("/") ? hiddenDir : hiddenDir + "/";
                for (Map.Entry<String, String> h : resources.entrySet()) {
                    if (h.getKey().startsWith(prefix)) {
                        hidden.put(h.getKey().substring(prefix.length()).replace('/', '_'), h.getValue());
                    }
                }
                if (hidden.isEmpty()) {
                    throw new IllegalArgumentException("semdiff/" + rel + ": semdiff-hidden directory semdiff/"
                            + hiddenDir + " has no .java files");
                }
            }
            fixtures.add(new Fixture(name, e.getValue(), minJdk, modes, hiddenDir, hidden));
        }
        return fixtures;
    }

    // -------------------------------------------------------------------------
    // JDK discovery
    // -------------------------------------------------------------------------

    /**
     * One JDK (with javac) per major: the running JVM first, then {@code REWIND_TEST_JDK_HOMES}, then the locations
     * the other multi-JDK tests scan plus {@code ~/Library/Java/JavaVirtualMachines} and {@code ~/.rewind/toolchains}
     * (scanned JDKs only up to {@link #MAX_SCANNED_MAJOR}).
     */
    private static Map<Integer, Jdk> discoverJdks() {
        List<Path> homes = new ArrayList<>();
        Path running = Path.of(System.getProperty("java.home"));
        homes.add(running);
        if (running.getFileName() != null && running.getFileName().toString().equals("jre")
                && running.getParent() != null) {
            homes.add(running.getParent());
        }
        String extra = System.getenv("REWIND_TEST_JDK_HOMES");
        if (extra != null) {
            for (String s : extra.split(File.pathSeparator)) {
                if (!s.isBlank()) {
                    homes.add(Path.of(s.trim()));
                    homes.add(Path.of(s.trim(), "Contents", "Home"));
                }
            }
        }
        // The running JVM and REWIND_TEST_JDK_HOMES are always used; scanned JDKs are limited to the supported range.
        int explicitCount = homes.size();
        List<Path> parents = new ArrayList<>();
        parents.add(Path.of("/Library/Java/JavaVirtualMachines"));
        parents.add(Path.of("/usr/lib/jvm"));
        String userHome = System.getProperty("user.home");
        if (userHome != null && !userHome.isBlank()) {
            parents.add(Path.of(userHome, "Library", "Java", "JavaVirtualMachines"));
            parents.add(Path.of(userHome, ".rewind", "toolchains"));
            parents.add(Path.of(userHome, ".gradle", "jdks"));
        }
        for (Path parent : parents) {
            for (Path child : listDirs(parent)) {
                homes.add(child);
                homes.add(child.resolve("Contents").resolve("Home"));
                if (parent.endsWith(Path.of(".gradle", "jdks"))) {
                    for (Path grandChild : listDirs(child)) {
                        homes.add(grandChild);
                        homes.add(grandChild.resolve("Contents").resolve("Home"));
                    }
                }
            }
        }

        Map<Integer, Jdk> byMajor = new TreeMap<>();
        Set<Path> seen = new LinkedHashSet<>();
        for (int i = 0; i < homes.size(); i++) {
            Path home = homes.get(i);
            int maxMajor = i < explicitCount ? Integer.MAX_VALUE : MAX_SCANNED_MAJOR;
            Path java = home.resolve("bin").resolve("java");
            Path javac = home.resolve("bin").resolve("javac");
            if (!Files.isExecutable(java) || !Files.isExecutable(javac)) {
                continue;
            }
            Path real;
            try {
                real = home.toRealPath();
            } catch (IOException e) {
                continue;
            }
            if (!seen.add(real)) {
                continue;
            }
            int hinted = majorFromReleaseFile(home);
            if (hinted > 0 && (byMajor.containsKey(hinted) || hinted > maxMajor)) {
                continue;
            }
            // Execute to confirm the binary runs on this machine (e.g. a linux toolchain on macOS does not).
            int major = probeMajor(java);
            if (major >= 8 && major <= maxMajor && !byMajor.containsKey(major)) {
                byMajor.put(major, new Jdk(major, home.toAbsolutePath()));
            }
        }
        return byMajor;
    }

    private static List<Path> listDirs(Path dir) {
        if (!Files.isDirectory(dir)) {
            return List.of();
        }
        try (Stream<Path> s = Files.list(dir)) {
            return s.filter(Files::isDirectory).sorted().toList();
        } catch (IOException e) {
            return List.of();
        }
    }

    private static int majorFromReleaseFile(Path home) {
        Path release = home.resolve("release");
        if (!Files.isRegularFile(release)) {
            return -1;
        }
        try {
            for (String line : Files.readAllLines(release, StandardCharsets.UTF_8)) {
                if (line.startsWith("JAVA_VERSION=")) {
                    return parseMajor(line.substring("JAVA_VERSION=".length()).replace("\"", "").trim());
                }
            }
        } catch (IOException | RuntimeException ignored) {
        }
        return -1;
    }

    private static int probeMajor(Path java) {
        try {
            ProcessBuilder pb = new ProcessBuilder(java.toString(), "-XshowSettings:properties", "-version");
            pb.redirectErrorStream(true);
            Process p = pb.start();
            byte[] bytes;
            try (InputStream in = p.getInputStream()) {
                bytes = in.readAllBytes();
            }
            if (!p.waitFor(30, TimeUnit.SECONDS) || p.exitValue() != 0) {
                p.destroyForcibly();
                return -1;
            }
            Matcher m = Pattern.compile("java\\.specification\\.version\\s*=\\s*(\\S+)")
                    .matcher(new String(bytes, StandardCharsets.UTF_8));
            return m.find() ? parseMajor(m.group(1)) : -1;
        } catch (Exception e) {
            return -1;
        }
    }

    private static int parseMajor(String version) {
        String v = version.startsWith("1.") ? version.substring(2) : version;
        int end = 0;
        while (end < v.length() && Character.isDigit(v.charAt(end))) {
            end++;
        }
        return end == 0 ? -1 : Integer.parseInt(v.substring(0, end));
    }
}
