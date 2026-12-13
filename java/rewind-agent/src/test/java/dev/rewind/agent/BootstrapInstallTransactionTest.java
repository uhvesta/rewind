package dev.rewind.agent;

import org.junit.jupiter.api.Test;
import org.junit.jupiter.api.io.TempDir;

import javax.tools.JavaCompiler;
import javax.tools.ToolProvider;
import java.io.File;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.concurrent.TimeUnit;
import java.util.stream.Stream;

import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertTrue;
import static org.junit.jupiter.api.Assertions.fail;

/**
 * A1:CL-02: when the runtime cannot be installed as the single bootstrap copy, premain must not
 * register the class transformer (a plain {@code -javaagent} launch is left untouched), must say so in
 * one {@code [rewind-agent] disabled:} line, and every session entry point must refuse to start.
 */
public class BootstrapInstallTransactionTest {
    private static final String MAIN_SRC = String.join("\n",
            "import java.lang.reflect.InvocationTargetException;",
            "import java.util.concurrent.atomic.AtomicLong;",
            "public class InstallProbe {",
            "    static int counter;",
            "    static synchronized void inc() { counter++; }",
            "    public static void main(String[] a) throws Exception {",
            "        inc();",
            "        Class<?> t = Class.forName(\"dev.rewind.agent.RewindClassTransformer\");",
            "        long n = ((AtomicLong) t.getField(\"COMPUTE_MAXS_COUNT\").get(null)).get()",
            "                + ((AtomicLong) t.getField(\"COMPUTE_FRAMES_COUNT\").get(null)).get();",
            "        Class<?> ag = Class.forName(\"dev.rewind.agent.RewindAgent\");",
            "        Object state = ag.getMethod(\"getInstallationState\").invoke(null);",
            "        String refused = \"no\";",
            "        if (\"disabled\".equals(state)) {",
            "            Class<?> s = Class.forName(\"dev.rewind.rt.RewindScheduler\");",
            "            Class<?> c = Class.forName(\"dev.rewind.rt.RewindScheduler$SessionConfig\");",
            "            try {",
            "                s.getMethod(\"startSession\", c).invoke(null, c.getConstructor().newInstance());",
            "            } catch (InvocationTargetException e) {",
            "                refused = String.valueOf(e.getCause().getMessage()).startsWith(\"[rewind-agent] disabled:\")",
            "                        ? \"yes\" : \"other:\" + e.getCause();",
            "            }",
            "        }",
            "        System.out.println(\"PROBE transformed=\" + n + \" state=\" + state + \" refused=\" + refused",
            "                + \" prop=\" + (System.getProperty(\"rewind.agent.disabled\") != null));",
            "    }",
            "}",
            "");

    private static Path locateShadowAgentJar() throws Exception {
        for (String d : new String[]{"build/libs", "rewind-agent/build/libs", "java/rewind-agent/build/libs"}) {
            Path dir = Path.of(d);
            if (!Files.isDirectory(dir)) {
                continue;
            }
            try (Stream<Path> s = Files.list(dir)) {
                Path jar = s.filter(p -> {
                    String n = p.getFileName().toString();
                    return n.startsWith("rewind-agent") && n.endsWith("-all.jar");
                }).sorted().findFirst().orElse(null);
                if (jar != null) {
                    return jar.toAbsolutePath();
                }
            }
        }
        return null;
    }

    private static String runProbe(Path agentJar, Path classes, Map<String, String> env, List<String> jvmArgs)
            throws Exception {
        List<String> cmd = new ArrayList<>();
        cmd.add(Path.of(System.getProperty("java.home"), "bin", "java").toString());
        cmd.addAll(jvmArgs);
        cmd.add("-javaagent:" + agentJar);
        cmd.add("-cp");
        cmd.add(agentJar + File.pathSeparator + classes);
        cmd.add("InstallProbe");
        ProcessBuilder pb = new ProcessBuilder(cmd).redirectErrorStream(true);
        pb.environment().putAll(env);
        Path log = Files.createTempFile("rewind-install-probe-", ".log");
        pb.redirectOutput(log.toFile());
        Process p = pb.start();
        try {
            if (!p.waitFor(60, TimeUnit.SECONDS)) {
                p.destroyForcibly();
                fail("probe timed out:\n" + Files.readString(log));
            }
            String out = Files.readString(log, StandardCharsets.UTF_8);
            assertEquals(0, p.exitValue(), out);
            return out;
        } finally {
            Files.deleteIfExists(log);
        }
    }

    @Test
    void bootstrapAppendFailureRegistersNoTransformerAndRefusesSessions(@TempDir Path tmp) throws Exception {
        Path agentJar = locateShadowAgentJar();
        assertNotNull(agentJar, "rewind-agent-all.jar must be built (tasks.test depends on shadowJar)");
        Path src = tmp.resolve("src/InstallProbe.java");
        Files.createDirectories(src.getParent());
        Files.writeString(src, MAIN_SRC, StandardCharsets.UTF_8);
        Path classes = Files.createDirectories(tmp.resolve("classes"));
        JavaCompiler javac = ToolProvider.getSystemJavaCompiler();
        assertEquals(0, javac.run(null, null, null, "-d", classes.toString(), src.toString()));

        // Control: a healthy install instruments the probe.
        Path home = Files.createDirectories(tmp.resolve("rewind-home"));
        String ok = runProbe(agentJar, classes, Map.of("REWIND_HOME", home.toString()), List.of());
        assertTrue(ok.contains("state=installed"), ok);
        assertTrue(!ok.contains("transformed=0 "), ok);
        assertTrue(!ok.contains("[rewind-agent] disabled:"), ok);

        // Bootstrap append fails: REWIND_HOME is a regular file and java.io.tmpdir does not exist, so
        // the runtime jar cannot be extracted and dev.rewind.rt would resolve from the system loader.
        Path notADir = Files.writeString(tmp.resolve("not-a-dir"), "x");
        String broken = runProbe(agentJar, classes, Map.of("REWIND_HOME", notADir.toString()),
                List.of("-Djava.io.tmpdir=" + tmp.resolve("missing-tmp")));
        assertTrue(broken.contains("PROBE transformed=0 state=disabled refused=yes prop=true"), broken);
        long disabledLines = broken.lines().filter(l -> l.startsWith("[rewind-agent] disabled: ")).count();
        assertEquals(1L, disabledLines, broken);
        assertTrue(broken.contains("bootstrap_classload_error"), broken);
    }
}
