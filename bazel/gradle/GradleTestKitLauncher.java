package dev.rewind.build;

import java.io.File;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.util.ArrayList;
import java.util.List;

/**
 * Hermetic Gradle TestKit launcher for Bazel java_test targets.
 *
 * Writes `plugin-under-test-metadata.properties` pointing to the Bazel-built plugin JAR,
 * isolates GRADLE_USER_HOME inside TEST_TMPDIR, and launches JUnit 5 ConsoleLauncher.
 */
public final class GradleTestKitLauncher {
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
        String javaHome = System.getProperty("java.home");
        pb.environment().put("JAVA_HOME", javaHome);
        String existingPath = pb.environment().getOrDefault("PATH", "/usr/bin:/bin");
        pb.environment().put("PATH", Paths.get(javaHome, "bin").toString() + File.pathSeparator + existingPath);
        pb.inheritIO();
        Process proc = pb.start();
        System.exit(proc.waitFor());
    }
}
