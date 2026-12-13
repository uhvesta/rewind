package dev.rewind.agent;

import org.junit.jupiter.api.BeforeAll;
import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import javax.tools.JavaCompiler;
import javax.tools.StandardJavaFileManager;
import javax.tools.ToolProvider;
import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.IOException;
import java.io.OutputStreamWriter;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Enumeration;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.concurrent.TimeUnit;
import java.util.jar.JarEntry;
import java.util.jar.JarFile;
import java.util.regex.Matcher;
import java.util.regex.Pattern;
import java.util.stream.Stream;

import static org.junit.jupiter.api.Assertions.*;

/**
 * A1:FW-01..03 regression: an agent-only launch with exactly the JVM flags {@code rewind bazel-wrap}
 * injects ({@code -javaagent:rewind-agent-all.jar -Drewind.active=true -Drewind.seed -Drewind.strategy})
 * must run JUnit 4, JUnit Jupiter and TestNG tests inside a {@code RewindScheduler} session, and must
 * report (never silently pass) a test driven by a custom JUnit 4 {@code Runner} that bypasses
 * {@code ParentRunner.runLeaf}. Each fixture probes {@code RewindScheduler.isActive()} from inside the
 * test body; the per-process {@code -Drewind.sessionReport} handshake is checked as well.
 */
public class AgentOnlyAutoSessionTest {

    private static final String PROBE = "package fx;\n"
            + "public final class Probe {\n"
            + "  public static void record(String fw) {\n"
            + "    boolean active;\n"
            + "    try {\n"
            + "      active = (Boolean) Class.forName(\"dev.rewind.rt.RewindScheduler\").getMethod(\"isActive\").invoke(null);\n"
            + "    } catch (Throwable t) { active = false; }\n"
            + "    System.out.println(\"REWIND-PROBE \" + fw + \" active=\" + active);\n"
            + "  }\n"
            + "}\n";

    private static final String MAIN = "package fx;\n"
            + "public class Main {\n"
            + "  public static void main(String[] a) throws Exception {\n"
            + "    boolean ok;\n"
            + "    switch (a[0]) {\n"
            + "      case \"junit4\": ok = org.junit.runner.JUnitCore.runClasses(J4Test.class).wasSuccessful(); break;\n"
            + "      case \"custom\": ok = org.junit.runner.JUnitCore.runClasses(CustomTest.class).wasSuccessful(); break;\n"
            + "      case \"jupiter\": {\n"
            + "        org.junit.platform.launcher.listeners.SummaryGeneratingListener l =\n"
            + "            new org.junit.platform.launcher.listeners.SummaryGeneratingListener();\n"
            + "        org.junit.platform.launcher.core.LauncherFactory.create().execute(\n"
            + "            org.junit.platform.launcher.core.LauncherDiscoveryRequestBuilder.request()\n"
            + "                .selectors(org.junit.platform.engine.discovery.DiscoverySelectors.selectClass(JupiterTest.class))\n"
            + "                .build(), l);\n"
            + "        ok = l.getSummary().getTotalFailureCount() == 0 && l.getSummary().getTestsSucceededCount() == 1;\n"
            + "        break;\n"
            + "      }\n"
            + "      default: {\n"
            + "        org.testng.TestNG ng = new org.testng.TestNG();\n"
            + "        ng.setUseDefaultListeners(false);\n"
            + "        ng.setTestClasses(new Class[]{NgTest.class});\n"
            + "        ng.run();\n"
            + "        ok = !ng.hasFailure();\n"
            + "      }\n"
            + "    }\n"
            + "    System.out.println(\"RESULT \" + a[0] + \" success=\" + ok);\n"
            + "    System.exit(ok ? 0 : 1);\n"
            + "  }\n"
            + "}\n";

    private static final String CUSTOM_RUNNER = "package fx;\n"
            + "import org.junit.runner.Description;\n"
            + "import org.junit.runner.Runner;\n"
            + "import org.junit.runner.notification.Failure;\n"
            + "import org.junit.runner.notification.RunNotifier;\n"
            + "public class CustomRunner extends Runner {\n"
            + "  private final Class<?> k;\n"
            + "  public CustomRunner(Class<?> k) { this.k = k; }\n"
            + "  @Override public Description getDescription() {\n"
            + "    Description d = Description.createSuiteDescription(k);\n"
            + "    d.addChild(Description.createTestDescription(k, \"t\"));\n"
            + "    return d;\n"
            + "  }\n"
            + "  @Override public void run(RunNotifier n) {\n"
            + "    Description d = Description.createTestDescription(k, \"t\");\n"
            + "    n.fireTestStarted(d);\n"
            + "    try { k.getMethod(\"t\").invoke(k.getDeclaredConstructor().newInstance()); }\n"
            + "    catch (Throwable e) { n.fireTestFailure(new Failure(d, e)); }\n"
            + "    finally { n.fireTestFinished(d); }\n"
            + "  }\n"
            + "}\n";

    private static Path fixtureClasses;
    private static List<String> frameworkJars;
    private static Path agentJar;

    @BeforeAll
    static void compileFixtures(@TempDir Path dir) throws Exception {
        agentJar = locateJar("rewind-agent", "-all.jar");
        assertNotNull(agentJar, "rewind-agent-all.jar must be built (shadowJar) before this test");
        frameworkJars = thirdPartyClasspathJars();
        Map<String, String> sources = new LinkedHashMap<>();
        sources.put("fx/Probe.java", PROBE);
        sources.put("fx/Main.java", MAIN);
        sources.put("fx/CustomRunner.java", CUSTOM_RUNNER);
        sources.put("fx/J4Test.java", "package fx;\npublic class J4Test {\n"
                + "  @org.junit.Test public void t() { Probe.record(\"junit4\"); }\n}\n");
        sources.put("fx/CustomTest.java", "package fx;\n@org.junit.runner.RunWith(CustomRunner.class)\n"
                + "public class CustomTest { public void t() { Probe.record(\"custom-junit4-runner\"); } }\n");
        sources.put("fx/JupiterTest.java", "package fx;\npublic class JupiterTest {\n"
                + "  @org.junit.jupiter.api.Test void t() { Probe.record(\"jupiter\"); }\n}\n");
        sources.put("fx/NgTest.java", "package fx;\npublic class NgTest {\n"
                + "  @org.testng.annotations.Test public void t() { Probe.record(\"testng\"); }\n}\n");
        fixtureClasses = dir.resolve("classes");
        compile(dir, fixtureClasses, sources, frameworkJars);
    }

    @Test
    void junit4RunsInsideSession(@TempDir Path dir) throws Exception {
        Run r = runFixture(dir, "junit4", true, List.of());
        r.assertProbe("junit4", true);
        r.assertSessions(1, 0);
    }

    @Test
    void jupiterRunsInsideSession(@TempDir Path dir) throws Exception {
        Run r = runFixture(dir, "jupiter", true, List.of());
        r.assertProbe("jupiter", true);
        r.assertSessions(1, 0);
        assertTrue(r.report.contains("\"jupiter\":\"registered\""), r.describe());
    }

    @Test
    void jupiterWithAutodetectedRewindJunitJarStartsExactlyOneSession(@TempDir Path dir) throws Exception {
        Path junitJar = locateJar("rewind-junit", ".jar");
        assertNotNull(junitJar, "rewind-junit.jar must be built before this test");
        Run r = runFixture(dir, "jupiter", true, List.of(junitJar.toString()),
                "-Djunit.jupiter.extensions.autodetection.enabled=true");
        r.assertProbe("jupiter", true);
        r.assertSessions(1, 0);
    }

    @Test
    void testNgRunsInsideSession(@TempDir Path dir) throws Exception {
        Run r = runFixture(dir, "testng", true, List.of());
        r.assertProbe("testng", true);
        r.assertSessions(1, 0);
        assertTrue(r.report.contains("\"testng\":\"registered\""), r.describe());
    }

    @Test
    void customJUnit4RunnerIsReportedAsUnmanaged(@TempDir Path dir) throws Exception {
        Run r = runFixture(dir, "custom", true, List.of());
        r.assertProbe("custom-junit4-runner", false);
        r.assertSessions(0, 1);
        assertTrue(r.report.contains("fx.CustomTest"), r.describe());
        assertTrue(r.output.contains("test ran outside a Rewind scheduler session"), r.describe());
    }

    @Test
    void inactiveLaunchStartsNoSessionAndReportsNothingUnmanaged(@TempDir Path dir) throws Exception {
        Run r = runFixture(dir, "jupiter", false, List.of());
        r.assertProbe("jupiter", false);
        r.assertSessions(0, 0);
        assertTrue(r.report.contains("\"activationRequested\":false"), r.describe());
    }

    // ---------------------------------------------------------------------------------------------

    private static final class Run {
        final int exitCode;
        final String output;
        final String report;

        Run(int exitCode, String output, String report) {
            this.exitCode = exitCode;
            this.output = output;
            this.report = report;
        }

        String describe() {
            return "exit=" + exitCode + "\nreport=" + report + "\noutput:\n" + output;
        }

        void assertProbe(String framework, boolean expectedActive) {
            assertEquals(0, exitCode, describe());
            assertTrue(output.contains("REWIND-PROBE " + framework + " active=" + expectedActive), describe());
        }

        void assertSessions(long started, long unmanaged) {
            assertEquals(started, jsonLong("sessionsStarted"), describe());
            assertEquals(started, jsonLong("sessionsEnded"), describe());
            assertEquals(unmanaged, jsonLong("unmanagedTestStarts"), describe());
        }

        long jsonLong(String key) {
            Matcher m = Pattern.compile("\"" + key + "\":(\\d+)").matcher(report);
            assertTrue(m.find(), "missing " + key + " in session report\n" + describe());
            return Long.parseLong(m.group(1));
        }
    }

    private static Run runFixture(Path dir, String which, boolean active, List<String> extraCp, String... jvmArgs)
            throws Exception {
        Path report = dir.resolve("session-report.json");
        List<String> cp = new ArrayList<>();
        cp.add(fixtureClasses.toString());
        cp.addAll(extraCp);
        cp.addAll(frameworkJars);
        List<String> cmd = new ArrayList<>();
        cmd.add(Path.of(System.getProperty("java.home"), "bin", "java").toString());
        // Exactly the flags `rewind bazel-wrap` injects for a JVM target, plus the session handshake.
        cmd.add("-javaagent:" + agentJar);
        cmd.add("-Drewind.active=" + active);
        cmd.add("-Drewind.seed=7");
        cmd.add("-Drewind.strategy=pct");
        cmd.add("-Drewind.sessionReport=" + report);
        cmd.addAll(List.of(jvmArgs));
        cmd.add("-cp");
        cmd.add(String.join(File.pathSeparator, cp));
        cmd.add("fx.Main");
        cmd.add(which);
        ProcessBuilder pb = new ProcessBuilder(cmd).directory(dir.toFile()).redirectErrorStream(true);
        pb.environment().remove("REWIND_ACTIVE");
        pb.environment().remove("JAVA_TOOL_OPTIONS");
        Path log = dir.resolve("out.log");
        pb.redirectOutput(log.toFile());
        Process p = pb.start();
        if (!p.waitFor(120, TimeUnit.SECONDS)) {
            p.destroyForcibly();
            p.waitFor(5, TimeUnit.SECONDS);
            fail("fixture timed out:\n" + Files.readString(log, StandardCharsets.UTF_8));
        }
        String out = Files.readString(log, StandardCharsets.UTF_8);
        assertTrue(Files.isRegularFile(report), "agent wrote no session report\n" + out);
        return new Run(p.exitValue(), out, Files.readString(report, StandardCharsets.UTF_8));
    }

    private static Path locateJar(String prefix, String suffix) throws IOException {
        for (String d : new String[]{"build/libs", "rewind-agent/build/libs", "java/rewind-agent/build/libs"}) {
            Path dir = Path.of(d);
            if (!Files.isDirectory(dir)) {
                continue;
            }
            try (Stream<Path> s = Files.list(dir)) {
                List<Path> matches = s.filter(Files::isRegularFile)
                        .filter(p -> {
                            String n = p.getFileName().toString();
                            return n.startsWith(prefix) && n.endsWith(suffix)
                                    && (suffix.endsWith("-all.jar") || !n.endsWith("-all.jar"));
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

    /** Test-classpath jars that are not Rewind's own outputs (JUnit 4, Jupiter, Platform, TestNG, ...). */
    private static List<String> thirdPartyClasspathJars() throws IOException {
        List<String> jars = new ArrayList<>();
        for (String entry : System.getProperty("java.class.path", "").split(File.pathSeparator)) {
            if (entry.isEmpty() || !entry.endsWith(".jar") || !Files.isRegularFile(Path.of(entry))) {
                continue;
            }
            boolean rewindOwned = false;
            try (JarFile jf = new JarFile(entry)) {
                Enumeration<JarEntry> en = jf.entries();
                while (en.hasMoreElements()) {
                    if (en.nextElement().getName().startsWith("dev/rewind/")) {
                        rewindOwned = true;
                        break;
                    }
                }
            }
            if (!rewindOwned) {
                jars.add(Path.of(entry).toAbsolutePath().toString());
            }
        }
        return jars;
    }

    private static void compile(Path work, Path out, Map<String, String> sources, List<String> cp) throws IOException {
        Files.createDirectories(out);
        Path srcRoot = Files.createDirectories(work.resolve("src"));
        List<Path> files = new ArrayList<>();
        for (Map.Entry<String, String> e : sources.entrySet()) {
            Path p = srcRoot.resolve(e.getKey());
            Files.createDirectories(p.getParent());
            Files.writeString(p, e.getValue(), StandardCharsets.UTF_8);
            files.add(p);
        }
        JavaCompiler compiler = ToolProvider.getSystemJavaCompiler();
        assertNotNull(compiler, "JDK JavaCompiler must be available");
        ByteArrayOutputStream err = new ByteArrayOutputStream();
        try (StandardJavaFileManager fm = compiler.getStandardFileManager(null, null, StandardCharsets.UTF_8)) {
            List<String> opts = List.of("--release", "11", "-cp", String.join(File.pathSeparator, cp),
                    "-d", out.toString());
            boolean ok = compiler.getTask(new OutputStreamWriter(err, StandardCharsets.UTF_8), fm, null, opts, null,
                    fm.getJavaFileObjectsFromPaths(files)).call();
            assertTrue(ok, "fixture compilation failed:\n" + err.toString(StandardCharsets.UTF_8));
        }
    }
}
