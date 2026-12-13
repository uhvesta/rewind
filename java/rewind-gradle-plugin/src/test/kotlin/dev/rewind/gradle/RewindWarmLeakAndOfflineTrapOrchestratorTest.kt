package dev.rewind.gradle

import org.gradle.testkit.runner.GradleRunner
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import java.io.File

class RewindWarmLeakAndOfflineTrapOrchestratorTest {

    private class WarmLeakTestHolder {
        companion object {
            @JvmField
            val CACHE: MutableMap<String, String> = HashMap()

            @JvmField
            var counter: Int = 0
        }
    }

    // -------------------------------------------------------------------------
    // RewindWarmLeakAuditor & -Prewind.auditWarmLeaks=true
    // -------------------------------------------------------------------------

    @Test
    fun `RewindWarmLeakAuditor snapshots diffs and roundtrips JSON accurately`() {
        WarmLeakTestHolder.CACHE.clear()
        WarmLeakTestHolder.counter = 10

        val snap1 = RewindWarmLeakAuditor.snapshotClasses(listOf(WarmLeakTestHolder::class.java))
        assertTrue(snap1.isNotEmpty(), "Expected snapshots for WarmLeakTestHolder fields")
        assertTrue(RewindWarmLeakAuditor.diffSnapshots(snap1, snap1).isEmpty())

        val jsonRoundtrip = RewindWarmLeakAuditor.serializeSnapshotsJson(snap1)
        val restored = RewindWarmLeakAuditor.deserializeSnapshotsJson(jsonRoundtrip)
        assertEquals(snap1, restored)

        WarmLeakTestHolder.CACHE["leakKey"] = "leakVal"
        WarmLeakTestHolder.counter = 99

        val snap2 = RewindWarmLeakAuditor.snapshotClasses(listOf(WarmLeakTestHolder::class.java))
        val findings = RewindWarmLeakAuditor.diffSnapshots(snap1, snap2)
        assertEquals(2, findings.size, "Expected findings for CACHE and counter: $findings")
        assertTrue(findings.all { it.kind == "warm_classloader_static_leak" })
        assertEquals(setOf("CACHE", "counter"), findings.map { it.fieldName }.toSet())
    }

    @Test
    fun `auditWarmLeaks detects buildSrc static mutation across consecutive warm daemon builds`(@TempDir tempDir: File) {
        val leakyDir = File(tempDir, "warm-leaky").apply { mkdirs() }
        val leakyBuildSrc = File(leakyDir, "buildSrc").apply { mkdirs() }
        File(leakyBuildSrc, "build.gradle.kts").writeText("plugins { java }\n")
        File(leakyBuildSrc, "src/main/java/sample/buildsrc/BuildSrcLeakCache.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package sample.buildsrc;

                import java.util.HashMap;
                import java.util.Map;

                public class BuildSrcLeakCache {
                    public static final Map<String, String> STATE = new HashMap<>();
                    public static int invocations = 0;

                    public static void touch() {
                        invocations++;
                        STATE.put("build-" + invocations, "val-" + invocations);
                    }
                }
                """.trimIndent()
            )
        }
        File(leakyDir, "settings.gradle.kts").writeText("rootProject.name = \"warm-leaky\"\n")
        File(leakyDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }

            sample.buildsrc.BuildSrcLeakCache.touch()
            """.trimIndent()
        )
        File(leakyDir, "src/main/java/demo/App.java").apply {
            parentFile.mkdirs()
            writeText("package demo; public class App {}\n")
        }

        try {
            val build1 = GradleRunner.create()
                .withProjectDir(leakyDir)
                .withPluginClasspath()
                .withArguments(
                    "assemble",
                    "-Prewind.auditWarmLeaks=true",
                    "-Prewind.failOnHermeticityViolation=false",
                    "-Dorg.gradle.daemon=true",
                    "-Dorg.gradle.daemon.idletimeout=10000",
                    "--max-workers=2"
                )
                .build()

            val reportFile = File(leakyDir, "build/reports/rewind/warm-leaks.json")
            assertTrue(reportFile.isFile, "Expected warm-leaks.json after build 1:\n${build1.output}")
            val report1 = RewindJson.asObject(RewindJson.parse(reportFile.readText()))
            assertEquals("rewind-warm-leaks/v1", RewindJson.asString(report1["schemaVersion"]))
            assertFalse(RewindJson.asBoolean(report1["sameDaemonPreviousFound"]), reportFile.readText())
            assertEquals(0, RewindJson.asInt(report1["leakCount"]), reportFile.readText())

            val build2 = GradleRunner.create()
                .withProjectDir(leakyDir)
                .withPluginClasspath()
                .withArguments(
                    "assemble",
                    "-Prewind.auditWarmLeaks=true",
                    "-Prewind.failOnHermeticityViolation=true",
                    "-Dorg.gradle.daemon=true",
                    "-Dorg.gradle.daemon.idletimeout=10000",
                    "--max-workers=2"
                )
                .buildAndFail()

            assertTrue(reportFile.isFile, "Expected warm-leaks.json after build 2:\n${build2.output}")
            val report2 = RewindJson.asObject(RewindJson.parse(reportFile.readText()))
            assertTrue(RewindJson.asBoolean(report2["sameDaemonPreviousFound"]), reportFile.readText())
            assertTrue(
                RewindJson.asInt(report2["leakCount"]) >= 1,
                "Expected leakCount >= 1 on warm daemon build 2: ${reportFile.readText()}"
            )
            val findings2 = RewindJson.asArray(report2["findings"]).map { RewindJson.asObject(it) }
            assertTrue(
                findings2.any {
                    RewindJson.asString(it["kind"]) == "warm_classloader_static_leak" &&
                        RewindJson.asString(it["className"]) == "sample.buildsrc.BuildSrcLeakCache"
                },
                "Expected BuildSrcLeakCache finding in ${reportFile.readText()}"
            )
        } finally {
            runCatching {
                GradleRunner.create()
                    .withProjectDir(leakyDir)
                    .withArguments("--stop")
                    .build()
            }
        }
    }

    @Test
    fun `auditWarmLeaks reports zero leaks for immutable buildSrc across warm daemon builds`(@TempDir tempDir: File) {
        val cleanDir = File(tempDir, "warm-clean").apply { mkdirs() }
        val cleanBuildSrc = File(cleanDir, "buildSrc").apply { mkdirs() }
        File(cleanBuildSrc, "build.gradle.kts").writeText("plugins { java }\n")
        File(cleanBuildSrc, "src/main/java/sample/buildsrc/CleanHelper.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package sample.buildsrc;

                public class CleanHelper {
                    public static final String CONSTANT = "immutable";
                }
                """.trimIndent()
            )
        }
        File(cleanDir, "settings.gradle.kts").writeText("rootProject.name = \"warm-clean\"\n")
        File(cleanDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }

            val label = sample.buildsrc.CleanHelper.CONSTANT
            """.trimIndent()
        )
        File(cleanDir, "src/main/java/demo/App.java").apply {
            parentFile.mkdirs()
            writeText("package demo; public class App {}\n")
        }

        try {
            GradleRunner.create()
                .withProjectDir(cleanDir)
                .withPluginClasspath()
                .withArguments(
                    "assemble",
                    "-Prewind.auditWarmLeaks=true",
                    "-Dorg.gradle.daemon=true",
                    "-Dorg.gradle.daemon.idletimeout=10000",
                    "--max-workers=2"
                )
                .build()
            GradleRunner.create()
                .withProjectDir(cleanDir)
                .withPluginClasspath()
                .withArguments(
                    "assemble",
                    "-Prewind.auditWarmLeaks=true",
                    "-Dorg.gradle.daemon=true",
                    "-Dorg.gradle.daemon.idletimeout=10000",
                    "--max-workers=2"
                )
                .build()

            val cleanReportFile = File(cleanDir, "build/reports/rewind/warm-leaks.json")
            assertTrue(cleanReportFile.isFile)
            val cleanReport2 = RewindJson.asObject(RewindJson.parse(cleanReportFile.readText()))
            assertTrue(RewindJson.asBoolean(cleanReport2["sameDaemonPreviousFound"]), cleanReportFile.readText())
            assertEquals(0, RewindJson.asInt(cleanReport2["leakCount"]), cleanReportFile.readText())
        } finally {
            runCatching {
                GradleRunner.create()
                    .withProjectDir(cleanDir)
                    .withArguments("--stop")
                    .build()
            }
        }
    }

    // -------------------------------------------------------------------------
    // Post-Warmup Offline Build Network Trap (-Prewind.offlineTrap=true)
    // -------------------------------------------------------------------------

    @Test
    fun `offlineTrap blocks external HTTP on JavaExec and allows localhost on Test`(@TempDir tempDir: File) {
        val junitJars = RewindBuildOrchestratorsTestSupport.resolveJunitJarsFromClasspath()
        val junitLiteral = RewindBuildOrchestratorsTestSupport.junitFilesKotlinDslLiteral(junitJars)

        val projectDir = File(tempDir, "offline-trap-proj").apply { mkdirs() }
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"offline-trap-test\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }

            dependencies {
                testImplementation(files($junitLiteral))
            }

            tasks.test {
                useJUnitPlatform()
            }

            tasks.register<JavaExec>("probeExternalHttp") {
                dependsOn(tasks.classes)
                classpath = sourceSets["main"].runtimeClasspath
                mainClass.set("demo.ExternalHttpProbe")
            }
            """.trimIndent()
        )
        File(projectDir, "src/main/java/demo/ExternalHttpProbe.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package demo;

                import java.net.HttpURLConnection;
                import java.net.URL;

                public class ExternalHttpProbe {
                    public static void main(String[] args) throws Exception {
                        HttpURLConnection conn = (HttpURLConnection) new URL("http://192.0.2.1:80/test").openConnection();
                        conn.setConnectTimeout(3000);
                        conn.setReadTimeout(3000);
                        conn.getResponseCode();
                    }
                }
                """.trimIndent()
            )
        }
        File(projectDir, "src/test/java/demo/LocalLoopbackTest.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package demo;

                import org.junit.jupiter.api.Test;
                import java.io.InputStream;
                import java.io.OutputStream;
                import java.net.HttpURLConnection;
                import java.net.InetAddress;
                import java.net.ServerSocket;
                import java.net.Socket;
                import java.net.URL;
                import java.nio.charset.StandardCharsets;
                import static org.junit.jupiter.api.Assertions.*;

                public class LocalLoopbackTest {
                    @Test
                    void offlineTrapForwardsProxyPropertiesAndAllowsLoopback() throws Exception {
                        assertEquals("127.0.0.1", System.getProperty("http.proxyHost"));
                        assertEquals("1", System.getProperty("http.proxyPort"));
                        assertEquals("127.0.0.1", System.getProperty("https.proxyHost"));
                        assertEquals("1", System.getProperty("https.proxyPort"));
                        assertEquals("localhost|127.0.0.1", System.getProperty("http.nonProxyHosts"));
                        assertEquals("true", System.getProperty("rewind.offlineTrap"));

                        try (ServerSocket server = new ServerSocket(0, 1, InetAddress.getByName("127.0.0.1"))) {
                            int port = server.getLocalPort();
                            Thread t = new Thread(() -> {
                                try (Socket client = server.accept()) {
                                    OutputStream out = client.getOutputStream();
                                    out.write("HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".getBytes(StandardCharsets.UTF_8));
                                    out.flush();
                                } catch (Exception ignored) {
                                }
                            });
                            t.setDaemon(true);
                            t.start();

                            HttpURLConnection conn = (HttpURLConnection) new URL("http://127.0.0.1:" + port + "/ping").openConnection();
                            conn.setConnectTimeout(3000);
                            conn.setReadTimeout(3000);
                            assertEquals(200, conn.getResponseCode());
                            try (InputStream in = conn.getInputStream()) {
                                assertEquals("ok", new String(in.readAllBytes(), StandardCharsets.UTF_8));
                            }
                        }
                    }
                }
                """.trimIndent()
            )
        }

        // 1. JavaExec connecting to 192.0.2.1 fails fast with offlineTrap attribution
        val execFail = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "probeExternalHttp",
                "-Prewind.offlineTrap=true",
                "-Dorg.gradle.daemon=false",
                "--max-workers=2"
            )
            .buildAndFail()

        assertTrue(
            execFail.output.contains("ConnectException"),
            "Expected ConnectException in JavaExec output:\n${execFail.output}"
        )
        assertTrue(
            execFail.output.contains("[rewind] offlineTrap attribution:"),
            "Expected [rewind] offlineTrap attribution: log:\n${execFail.output}"
        )

        // 2. JUnit 5 test verifies forwarded proxy props + loopback 127.0.0.1 succeeds
        GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "test",
                "-Prewind.offlineTrap=true",
                "-Dorg.gradle.daemon=false",
                "--max-workers=2"
            )
            .build()
    }
}
