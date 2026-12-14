package dev.rewind.build;

import java.io.File;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.TimeUnit;
import java.util.stream.Collectors;

/**
 * Hermetic Gradle TestKit launcher for Bazel java_test targets.
 *
 * Writes `plugin-under-test-metadata.properties` pointing to the Bazel-built plugin JAR,
 * isolates GRADLE_USER_HOME inside TEST_TMPDIR, and launches JUnit 5 ConsoleLauncher.
 */
public final class GradleTestKitLauncher {
    private static final String DAEMON_IDLE_TIMEOUT_OPT = "-Dorg.gradle.daemon.idletimeout=10000";

    public static void main(String[] args) throws Exception {
        String pluginJarProp = System.getProperty("rewind.testkit.pluginJar");
        if (pluginJarProp == null || pluginJarProp.isBlank()) {
            throw new IllegalArgumentException("-Drewind.testkit.pluginJar is required");
        }
        Path pluginJar = Paths.get(pluginJarProp).toAbsolutePath().normalize();
        if (!Files.isRegularFile(pluginJar)) {
            throw new IllegalStateException("Plugin JAR not found: " + pluginJar);
        }

        String testTmp = System.getenv("TEST_TMPDIR");
        Path baseTmp = (testTmp != null && !testTmp.isBlank())
                ? Paths.get(testTmp).toAbsolutePath().normalize()
                : Files.createTempDirectory("rewind-testkit-");
        Path metaDir = Files.createTempDirectory(baseTmp, "plugin-meta-");
        Path gradleUserHome = Files.createDirectories(baseTmp.resolve("gradle-user-home"));
        Path gradleProps = gradleUserHome.resolve("gradle.properties");
        if (!Files.exists(gradleProps)) {
            String defaultProps = ""
                    + "org.gradle.daemon=false\n"
                    + "org.gradle.daemon.idletimeout=10000\n"
                    + "org.gradle.workers.max=2\n"
                    + "org.gradle.vfs.watch=false\n";
            Files.write(gradleProps, defaultProps.getBytes(StandardCharsets.UTF_8));
        }

        // Java .properties format escapes backslashes.
        String escapedJar = pluginJar.toString().replace("\\", "\\\\");
        Files.write(
                metaDir.resolve("plugin-under-test-metadata.properties"),
                ("implementation-classpath=" + escapedJar + "\n").getBytes(StandardCharsets.UTF_8)
        );

        String javaBin = Paths.get(System.getProperty("java.home"), "bin", "java").toString();
        String cp = metaDir.toString() + File.pathSeparator + pluginJar.toString()
                + File.pathSeparator + System.getProperty("java.class.path");

        List<String> cmd = new ArrayList<>();
        cmd.add(javaBin);
        cmd.add("--add-opens=java.base/java.lang=ALL-UNNAMED");
        cmd.add("--add-opens=java.base/java.util=ALL-UNNAMED");
        cmd.add("-Dgradle.user.home=" + gradleUserHome);
        cmd.add("-Djava.io.tmpdir=" + baseTmp);
        cmd.add("-Djunit.jupiter.execution.timeout.default=180s");
        cmd.add("-cp");
        cmd.add(cp);
        cmd.add("org.junit.platform.console.ConsoleLauncher");
        for (String a : args) {
            cmd.add(a);
        }

        ProcessBuilder pb = new ProcessBuilder(cmd);
        pb.environment().put("GRADLE_USER_HOME", gradleUserHome.toString());
        String existingGradleOpts = pb.environment().get("GRADLE_OPTS");
        String updatedGradleOpts = (existingGradleOpts == null || existingGradleOpts.isBlank())
                ? DAEMON_IDLE_TIMEOUT_OPT
                : existingGradleOpts + " " + DAEMON_IDLE_TIMEOUT_OPT;
        pb.environment().put("GRADLE_OPTS", updatedGradleOpts);
        String javaHome = System.getProperty("java.home");
        pb.environment().put("JAVA_HOME", javaHome);
        String existingPath = pb.environment().getOrDefault("PATH", "/usr/bin:/bin");
        pb.environment().put("PATH", Paths.get(javaHome, "bin").toString() + File.pathSeparator + existingPath);
        pb.inheritIO();
        Process proc = pb.start();
        Thread cleanupHook = new Thread(() -> destroyProcessTree(proc), "gradle-testkit-cleanup");
        Runtime.getRuntime().addShutdownHook(cleanupHook);
        int exitCode;
        try {
            exitCode = proc.waitFor();
        } finally {
            destroyProcessTree(proc);
            try {
                Runtime.getRuntime().removeShutdownHook(cleanupHook);
            } catch (IllegalStateException ignored) {
            }
        }
        System.exit(exitCode);
    }

    private static void destroyProcessTree(Process proc) {
        try {
            List<ProcessHandle> descendants = proc.toHandle().descendants().collect(Collectors.toList());
            if (!descendants.isEmpty()) {
                for (ProcessHandle ph : descendants) {
                    try {
                        ph.destroy();
                    } catch (Throwable ignored) {
                    }
                }
                long deadlineNanos = System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(250L);
                for (ProcessHandle ph : descendants) {
                    if (!ph.isAlive()) {
                        continue;
                    }
                    long remainingMs = TimeUnit.NANOSECONDS.toMillis(deadlineNanos - System.nanoTime());
                    if (remainingMs > 0L) {
                        try {
                            ph.onExit().get(remainingMs, TimeUnit.MILLISECONDS);
                        } catch (Throwable ignored) {
                        }
                    }
                    try {
                        if (ph.isAlive()) {
                            ph.destroyForcibly();
                        }
                    } catch (Throwable ignored) {
                    }
                }
            }
        } catch (Throwable ignored) {
        }
        try {
            if (proc.isAlive()) {
                proc.destroy();
                if (proc.isAlive()) {
                    proc.destroyForcibly();
                }
            }
        } catch (Throwable ignored) {
        }
    }
}
