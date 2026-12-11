package dev.rewind.gradle

import org.gradle.api.tasks.testing.TestDescriptor
import org.gradle.api.tasks.testing.TestResult
import org.gradle.testfixtures.ProjectBuilder
import org.gradle.testkit.runner.GradleRunner
import org.gradle.testkit.runner.TaskOutcome
import org.gradle.tooling.Failure
import org.gradle.tooling.events.task.TaskFailureResult
import org.gradle.tooling.events.task.TaskFinishEvent
import org.gradle.tooling.events.task.TaskOperationDescriptor
import org.gradle.tooling.events.task.TaskSuccessResult
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNotNull
import org.junit.jupiter.api.Assertions.assertNull
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import java.io.File
import java.lang.reflect.Proxy
import java.nio.charset.StandardCharsets
import java.util.Locale
import java.util.concurrent.TimeUnit
import java.util.jar.JarEntry
import java.util.jar.JarFile
import java.util.jar.JarOutputStream

class RewindProfileBuildServiceTest {

    private fun buildPluginJar(target: File): File {
        val pluginClasspath = GradleRunner.create().withPluginClasspath().pluginClasspath
        JarOutputStream(target.outputStream()).use { jarOut ->
            val seen = HashSet<String>()
            if (seen.add("META-INF/MANIFEST.MF")) {
                jarOut.putNextEntry(JarEntry("META-INF/MANIFEST.MF"))
                jarOut.write("Manifest-Version: 1.0\n".toByteArray(StandardCharsets.UTF_8))
                jarOut.closeEntry()
            }

            fun copyDirectoryEntries(dir: File) {
                if (!dir.isDirectory) return
                dir.walkTopDown().filter { it.isFile }.forEach { file ->
                    val relPath = file.relativeTo(dir).invariantSeparatorsPath
                    if (relPath.equals("META-INF/MANIFEST.MF", ignoreCase = true)) {
                        return@forEach
                    }
                    if (seen.add(relPath)) {
                        jarOut.putNextEntry(JarEntry(relPath))
                        file.inputStream().use { it.copyTo(jarOut) }
                        jarOut.closeEntry()
                    }
                }
            }

            for (entry in pluginClasspath) {
                if (entry.isDirectory) {
                    copyDirectoryEntries(entry)
                } else if (entry.isFile && entry.name.endsWith(".jar")) {
                    JarFile(entry).use { srcJar ->
                        val entries = srcJar.entries()
                        while (entries.hasMoreElements()) {
                            val srcEntry = entries.nextElement()
                            val name = srcEntry.name
                            if (srcEntry.isDirectory) continue
                            val upper = name.uppercase(Locale.ROOT)
                            if (upper == "META-INF/MANIFEST.MF" ||
                                upper == "META-INF/INDEX.LIST" ||
                                upper == "MODULE-INFO.CLASS" ||
                                upper.endsWith("/MODULE-INFO.CLASS") ||
                                (upper.startsWith("META-INF/") && (
                                    upper.endsWith(".SF") ||
                                        upper.endsWith(".DSA") ||
                                        upper.endsWith(".RSA") ||
                                        upper.endsWith(".EC") ||
                                        upper.startsWith("META-INF/SIG-")
                                    ))
                            ) {
                                continue
                            }
                            if (seen.add(name)) {
                                jarOut.putNextEntry(JarEntry(name))
                                srcJar.getInputStream(srcEntry).use { it.copyTo(jarOut) }
                                jarOut.closeEntry()
                            }
                        }
                    }
                }
            }

            val descriptorPath = "META-INF/gradle-plugins/dev.rewind.jvm.properties"
            if (seen.add(descriptorPath)) {
                jarOut.putNextEntry(JarEntry(descriptorPath))
                val descriptorFile = File("build/pluginDescriptors/dev.rewind.jvm.properties")
                if (descriptorFile.isFile) {
                    descriptorFile.inputStream().use { it.copyTo(jarOut) }
                } else {
                    jarOut.write("implementation-class=dev.rewind.gradle.RewindPlugin\n".toByteArray(StandardCharsets.UTF_8))
                }
                jarOut.closeEntry()
            }

            if ("dev/rewind/gradle/RewindPlugin.class" !in seen) {
                copyDirectoryEntries(File("build/classes/kotlin/main"))
            }
            check("dev/rewind/gradle/RewindPlugin.class" in seen) {
                "Incomplete plugin JAR built at ${target.absolutePath}: missing dev/rewind/gradle/RewindPlugin.class"
            }
            check("dev/rewind/gradle/RewindProfilePlugin.class" in seen) {
                "Incomplete plugin JAR built at ${target.absolutePath}: missing dev/rewind/gradle/RewindProfilePlugin.class"
            }
        }
        return target
    }

    private fun resolveJunitJarsFromClasspath(): List<File> {
        val files = LinkedHashSet<File>()
        val probeClasses = listOf(
            "org.junit.jupiter.api.Test",
            "org.junit.jupiter.engine.JupiterTestEngine",
            "org.junit.jupiter.params.ParameterizedTest",
            "org.junit.platform.commons.JUnitException",
            "org.junit.platform.engine.TestEngine",
            "org.junit.platform.launcher.Launcher",
            "org.opentest4j.AssertionFailedError",
            "org.apiguardian.api.API"
        )
        for (clsName in probeClasses) {
            runCatching {
                val cls = Class.forName(clsName)
                val loc = cls.protectionDomain?.codeSource?.location
                if (loc != null) {
                    val f = File(loc.toURI())
                    if (f.exists()) files.add(f.canonicalFile)
                }
            }
        }
        val cp = System.getProperty("java.class.path").orEmpty()
        for (entry in cp.split(File.pathSeparator)) {
            if (entry.isBlank()) continue
            val f = File(entry)
            if (!f.isFile || !f.name.endsWith(".jar")) continue
            if (f.name.startsWith("junit-") ||
                f.name.startsWith("opentest4j-") ||
                f.name.startsWith("apiguardian-api-")
            ) {
                files.add(f.canonicalFile)
            }
        }
        check(files.isNotEmpty()) { "Could not resolve local JUnit 5 jars from test classpath" }
        return files.sortedBy { it.name }
    }

    private fun junitFilesKotlinDslLiteral(jars: List<File>): String {
        return jars.joinToString(", ") { jar ->
            val escaped = jar.absolutePath.replace("\\", "\\\\").replace("\"", "\\\"")
            "\"$escaped\""
        }
    }

    private fun writeProfileInitScript(tempDir: File, fileName: String = "rewind-profile-init.gradle.kts"): File {
        val text = checkNotNull(
            javaClass.classLoader.getResource("rewind-profile-init.gradle.kts")
        ) { "rewind-profile-init.gradle.kts resource missing" }.readText()
        return File(tempDir, fileName).apply { writeText(text) }
    }

    private fun runGit(workDir: File, vararg args: String) {
        val cmd = listOf("git") + args.toList()
        val proc = ProcessBuilder(cmd)
            .directory(workDir)
            .redirectErrorStream(true)
            .start()
        val output = proc.inputStream.bufferedReader(StandardCharsets.UTF_8).readText()
        assertTrue(proc.waitFor(10, TimeUnit.SECONDS), "git ${args.joinToString(" ")} timed out")
        assertEquals(0, proc.exitValue(), "git ${args.joinToString(" ")} failed:\n$output")
    }

    private fun cleanProfileEnv(extra: Map<String, String> = emptyMap()): Map<String, String> {
        val env = System.getenv().toMutableMap()
        env.remove("REWIND_PROFILE")
        env.remove("REWIND_PROFILE_TIER")
        env.remove("REWIND_PLUGIN_JAR")
        env.remove("REWIND_SKETCH_SAMPLE_RATE")
        env.remove("REWIND_PROFILE_JFR")
        env.putAll(extra)
        return env
    }

    private fun writeSimpleJavaProject(
        projectDir: File,
        applyRewindPlugin: Boolean,
        testJavaSource: String,
        extraTestConfig: String = "",
        extraBuildContent: String = ""
    ) {
        val junitLiteral = junitFilesKotlinDslLiteral(resolveJunitJarsFromClasspath())
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"profile-test-project\"\n")
        val pluginLine = if (applyRewindPlugin) "    id(\"dev.rewind.jvm\")\n" else ""
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
            $pluginLine}

            dependencies {
                testImplementation(files($junitLiteral))
            }

            tasks.test {
                useJUnitPlatform()
            $extraTestConfig
            }
            $extraBuildContent
            """.trimIndent()
        )
        File(projectDir, "src/main/java/demo/App.java").apply {
            parentFile.mkdirs()
            writeText("package demo;\npublic class App {\n    public static int value() { return 42; }\n}\n")
        }
        File(projectDir, "src/test/java/demo/AppTest.java").apply {
            parentFile.mkdirs()
            writeText(testJavaSource)
        }
    }

    private val passingTestSource = """
        package demo;
        import org.junit.jupiter.api.Test;
        import static org.junit.jupiter.api.Assertions.assertEquals;
        public class AppTest {
            @Test
            void passes() {
                assertEquals(42, App.value());
            }
        }
    """.trimIndent()

    private val failingTestSource = """
        package demo;
        import org.junit.jupiter.api.Test;
        import static org.junit.jupiter.api.Assertions.fail;
        public class AppTest {
            @Test
            void fails() {
                fail("expected failure");
            }
        }
    """.trimIndent()

    // -------------------------------------------------------------------------
    // 1. Passing build zero disk writes
    // -------------------------------------------------------------------------

    @Test
    fun `passing build with dev rewind jvm performs zero capsule disk writes`(@TempDir projectDir: File) {
        writeSimpleJavaProject(projectDir, applyRewindPlugin = true, testJavaSource = passingTestSource)

        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("test")
            .build()

        assertEquals(TaskOutcome.SUCCESS, result.task(":test")?.outcome)
        assertFalse(File(projectDir, "build/reports/rewind/capsule-v1.json").exists())
        assertFalse(File(projectDir, "build/reports/rewind").exists())
    }

    @Test
    fun `passing build with init script does not write capsule or add rewind tasks`(@TempDir tempDir: File) {
        val initScript = writeProfileInitScript(tempDir)
        val pluginJar = buildPluginJar(File(tempDir, "rewind-gradle-plugin.jar"))
        val projectDir = File(tempDir, "user-project").apply { mkdirs() }

        writeSimpleJavaProject(
            projectDir,
            applyRewindPlugin = false,
            testJavaSource = passingTestSource,
            extraBuildContent = """
                tasks.register("verifyNoRewindPluginTasks") {
                    val hasPlugin = plugins.hasPlugin("dev.rewind.jvm")
                    val hasRewindCheck = tasks.names.contains("rewindCheck")
                    val hasRewindTaskOrder = tasks.names.contains("rewindTaskOrder")
                    doLast {
                        check(!hasPlugin) { "dev.rewind.jvm must NOT be applied by rewind-profile-init" }
                        check(!hasRewindCheck) { "rewindCheck task must NOT be added by rewind-profile-init" }
                        check(!hasRewindTaskOrder) { "rewindTaskOrder task must NOT be added by rewind-profile-init" }
                        println("VERIFIED_NO_REWIND_PLUGIN_TASKS")
                    }
                }
            """.trimIndent()
        )

        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withArguments(
                "-I", initScript.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "test",
                "verifyNoRewindPluginTasks"
            )
            .build()

        assertEquals(TaskOutcome.SUCCESS, result.task(":test")?.outcome)
        assertTrue(result.output.contains("VERIFIED_NO_REWIND_PLUGIN_TASKS"), result.output)
        assertFalse(File(projectDir, "build/reports/rewind/capsule-v1.json").exists())
        assertFalse(File(projectDir, "build/reports/rewind").exists())
    }

    // -------------------------------------------------------------------------
    // 2. Failing test captures complete rewind-capsule/v1 capsule
    // -------------------------------------------------------------------------

    @Test
    fun `failing test captures complete redacted rewind-capsule-v1 with git host launch and test metadata`(@TempDir projectDir: File) {
        val multiTestSource = """
            package demo;
            import org.junit.jupiter.api.MethodOrderer;
            import org.junit.jupiter.api.Order;
            import org.junit.jupiter.api.Test;
            import org.junit.jupiter.api.TestMethodOrder;
            import static org.junit.jupiter.api.Assertions.assertEquals;

            @TestMethodOrder(MethodOrderer.OrderAnnotation.class)
            public class AppTest {
                @Test
                @Order(1)
                void firstPassingTest() {
                    assertEquals(42, App.value());
                }

                @Test
                @Order(2)
                void secondNestedFailureTest() {
                    throw new IllegalStateException("outer", new IllegalArgumentException("inner-root"));
                }
            }
        """.trimIndent()

        writeSimpleJavaProject(
            projectDir,
            applyRewindPlugin = true,
            testJavaSource = multiTestSource,
            extraTestConfig = """
                jvmArgs("-Xmx256m", "-Dapi.secret=my-jvm-secret-xyz")
                systemProperty("safe.prop", "hello")
                systemProperty("db.password", "super-secret-db-pass")
                environment("CUSTOM_API_TOKEN", "raw-secret-env-token-999")
                environment("PLAIN_ENV_KEY", "raw-plain-env-val-888")
            """.trimIndent()
        )

        runGit(projectDir, "init")
        runGit(projectDir, "config", "user.name", "Rewind Test")
        runGit(projectDir, "config", "user.email", "rewind@example.com")
        runGit(projectDir, "add", ".")
        runGit(projectDir, "commit", "-m", "initial commit")
        File(projectDir, "dirty-untracked.txt").writeText("untracked dirty state\n")

        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("test")
            .buildAndFail()

        assertEquals(TaskOutcome.FAILED, result.task(":test")?.outcome)

        val capsuleFile = File(projectDir, "build/reports/rewind/capsule-v1.json")
        assertTrue(capsuleFile.isFile, "Expected capsule-v1.json to exist on failure")
        val rawText = capsuleFile.readText(StandardCharsets.UTF_8)

        assertFalse(rawText.contains("raw-secret-env-token-999"), "Raw secret env token leaked")
        assertFalse(rawText.contains("raw-plain-env-val-888"), "Raw plain env value leaked")
        assertFalse(rawText.contains("super-secret-db-pass"), "Raw secret system property leaked")
        assertFalse(rawText.contains("my-jvm-secret-xyz"), "Raw secret jvmArg leaked")

        val capsule = RewindJson.asObject(RewindJson.parse(rawText))
        assertEquals("rewind-capsule/v1", RewindJson.asString(capsule["schemaVersion"]))
        assertFalse(RewindJson.asString(capsule["createdAt"]).isNullOrBlank())
        assertEquals("FAILED", RewindJson.asString(capsule["buildOutcome"]))
        assertEquals("tier0", RewindJson.asString(capsule["profileTier"]))
        assertTrue(RewindJson.asStringList(capsule["requestedTasks"]).contains("test"))

        val host = RewindJson.asObject(capsule["host"])
        assertFalse(RewindJson.asString(host["os"]).isNullOrBlank())
        assertFalse(RewindJson.asString(host["arch"]).isNullOrBlank())
        assertTrue(RewindJson.asInt(host["availableProcessors"]) > 0)
        assertFalse(RewindJson.asString(host["jvmVersion"]).isNullOrBlank())
        assertTrue(host.containsKey("hostLoadAverage"))

        val git = RewindJson.asObject(capsule["git"])
        assertTrue(RewindJson.asBoolean(git["available"]))
        val headSha = RewindJson.asString(git["headSha"]).orEmpty()
        assertTrue(headSha.matches(Regex("^[0-9a-f]{40}$")), "Expected 40-char hex SHA, got: $headSha")
        assertFalse(RewindJson.asString(git["branch"]).isNullOrBlank())
        assertEquals(true, git["dirty"])

        val tasks = RewindJson.asArray(capsule["tasks"]).map { RewindJson.asObject(it) }
        val taskPaths = tasks.map { RewindJson.asString(it["taskPath"]) }
        assertTrue(taskPaths.contains(":compileJava"))
        assertTrue(taskPaths.contains(":compileTestJava"))
        assertTrue(taskPaths.contains(":test"))
        assertTrue(
            taskPaths.indexOf(":compileJava") < taskPaths.indexOf(":test") &&
                taskPaths.indexOf(":compileTestJava") < taskPaths.indexOf(":test"),
            "Expected compile tasks before :test, got $taskPaths"
        )
        for (t in tasks) {
            assertTrue(RewindJson.asLong(t["startMs"]) > 0L)
            assertTrue(RewindJson.asLong(t["durationMs"], -1L) >= 0L)
        }
        val testTaskRecord = tasks.first { RewindJson.asString(it["taskPath"]) == ":test" }
        assertEquals("FAILED", RewindJson.asString(testTaskRecord["outcome"]))
        assertFalse(RewindJson.asString(testTaskRecord["failureSummary"]).isNullOrBlank())
        assertTrue(RewindJson.asArray(testTaskRecord["exceptionChain"]).isNotEmpty())
        val compileJavaRecord = tasks.first { RewindJson.asString(it["taskPath"]) == ":compileJava" }
        assertEquals("EXECUTED", RewindJson.asString(compileJavaRecord["outcome"]))

        val testLaunches = RewindJson.asArray(capsule["testLaunches"]).map { RewindJson.asObject(it) }
        assertEquals(1, testLaunches.size)
        val launch = testLaunches.first()
        assertEquals(":test", RewindJson.asString(launch["taskPath"]))
        assertFalse(RewindJson.asString(launch["jdkVersion"]).isNullOrBlank())
        assertFalse(RewindJson.asString(launch["jdkHome"]).isNullOrBlank())
        assertFalse(RewindJson.asString(launch["workingDir"]).isNullOrBlank())

        val jvmArgs = RewindJson.asStringList(launch["jvmArgs"])
        assertTrue(jvmArgs.contains("-Xmx256m"), "Expected -Xmx256m in $jvmArgs")
        assertTrue(jvmArgs.any { it.startsWith("-Dapi.secret=sha256:") }, "Expected redacted -Dapi.secret in $jvmArgs")

        val cpEntries = RewindJson.asArray(launch["classpath"]).map { RewindJson.asObject(it) }
        assertTrue(cpEntries.isNotEmpty())
        for (entry in cpEntries) {
            assertTrue(entry.containsKey("path"))
            assertTrue(entry.containsKey("kind"))
            assertTrue(entry.containsKey("sha256"))
            assertTrue(entry.containsKey("sizeBytes"))
        }
        val jarEntries = cpEntries.filter {
            RewindJson.asString(it["kind"]) == "file" &&
                RewindJson.asString(it["path"]).orEmpty().endsWith(".jar")
        }
        assertTrue(jarEntries.isNotEmpty(), "Expected jar file classpath entries")
        assertTrue(jarEntries.all {
            RewindJson.asString(it["sha256"]).orEmpty().startsWith("sha256:") &&
                RewindJson.asLong(it["sizeBytes"]) > 0L
        })
        val dirEntries = cpEntries.filter { RewindJson.asString(it["kind"]) == "directory" }
        assertTrue(dirEntries.isNotEmpty(), "Expected classes directory classpath entries")
        assertTrue(dirEntries.all {
            RewindJson.asString(it["sha256"]).orEmpty().startsWith("sha256:") &&
                it["sizeBytes"] == null
        })

        val sysProps = RewindJson.asStringMap(launch["systemProperties"])
        assertEquals("hello", sysProps["safe.prop"])
        assertTrue(sysProps["db.password"].orEmpty().startsWith("sha256:"))

        val envVars = RewindJson.asStringMap(launch["envVars"])
        assertTrue(envVars["CUSTOM_API_TOKEN"].orEmpty().startsWith("sha256:"))
        assertTrue(envVars["PLAIN_ENV_KEY"].orEmpty().startsWith("sha256:"))

        val testRuns = RewindJson.asArray(capsule["testRuns"]).map { RewindJson.asObject(it) }
        assertEquals(2, testRuns.size)
        assertEquals(0, RewindJson.asInt(testRuns[0]["order"]))
        assertEquals(1, RewindJson.asInt(testRuns[1]["order"]))
        assertEquals("firstPassingTest", RewindJson.asString(testRuns[0]["methodName"]))
        assertEquals("SUCCESS", RewindJson.asString(testRuns[0]["outcome"]))
        assertEquals("secondNestedFailureTest", RewindJson.asString(testRuns[1]["methodName"]))
        assertEquals("FAILURE", RewindJson.asString(testRuns[1]["outcome"]))
        assertFalse(RewindJson.asString(testRuns[1]["fork"]).isNullOrBlank())
        assertTrue(RewindJson.asString(testRuns[1]["failureMessage"]).orEmpty().contains("outer"))
        assertTrue(RewindJson.asStringList(testRuns[1]["failureStack"]).isNotEmpty())
        val runExChain = RewindJson.asArray(testRuns[1]["exceptionChain"]).map { RewindJson.asObject(it) }
        val exTypes = runExChain.mapNotNull { RewindJson.asString(it["type"]) }
        assertTrue(exTypes.contains("java.lang.IllegalStateException"), "Expected IllegalStateException in $exTypes")
        assertTrue(exTypes.contains("java.lang.IllegalArgumentException"), "Expected IllegalArgumentException in $exTypes")

        val failures = RewindJson.asArray(capsule["failures"]).map { RewindJson.asObject(it) }
        assertTrue(failures.isNotEmpty())
        assertTrue(failures.any {
            RewindJson.asString(it["kind"]) == "test_failure" &&
                RewindJson.asArray(it["exceptionChain"]).isNotEmpty()
        })

        assertTrue(capsule.containsKey("tier1EventsPath"))
        assertNull(capsule["tier1EventsPath"])
        assertTrue(capsule.containsKey("tier2SketchPath"))
        assertNull(capsule["tier2SketchPath"])
    }

    // -------------------------------------------------------------------------
    // 3. Failing non-test task & suite-level failure (@BeforeAll)
    // -------------------------------------------------------------------------

    @Test
    fun `failing non-test task writes capsule with task_failure`(@TempDir projectDir: File) {
        writeSimpleJavaProject(
            projectDir,
            applyRewindPlugin = true,
            testJavaSource = passingTestSource,
            extraBuildContent = """
                tasks.register("boom") {
                    doLast {
                        error("boom failure")
                    }
                }
            """.trimIndent()
        )

        GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("boom")
            .buildAndFail()

        val capsuleFile = File(projectDir, "build/reports/rewind/capsule-v1.json")
        assertTrue(capsuleFile.isFile)
        val capsule = RewindJson.asObject(RewindJson.parse(capsuleFile.readText()))
        val tasks = RewindJson.asArray(capsule["tasks"]).map { RewindJson.asObject(it) }
        val boomTask = tasks.firstOrNull { RewindJson.asString(it["taskPath"]) == ":boom" }
        assertNotNull(boomTask)
        assertEquals("FAILED", RewindJson.asString(boomTask!!["outcome"]))

        val failures = RewindJson.asArray(capsule["failures"]).map { RewindJson.asObject(it) }
        assertTrue(
            failures.any {
                RewindJson.asString(it["kind"]) == "task_failure" &&
                    RewindJson.asString(it["taskPath"]) == ":boom"
            },
            "Expected task_failure for :boom in $failures"
        )
    }

    @Test
    fun `junit BeforeAll failure records test_suite_failure in capsule`(@TempDir projectDir: File) {
        val beforeAllFailSource = """
            package demo;
            import org.junit.jupiter.api.BeforeAll;
            import org.junit.jupiter.api.Test;
            public class AppTest {
                @BeforeAll
                static void setup() {
                    throw new IllegalStateException("beforeAll failure");
                }

                @Test
                void neverReached() {}
            }
        """.trimIndent()

        writeSimpleJavaProject(projectDir, applyRewindPlugin = true, testJavaSource = beforeAllFailSource)

        GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("test")
            .buildAndFail()

        val capsuleFile = File(projectDir, "build/reports/rewind/capsule-v1.json")
        assertTrue(capsuleFile.isFile)
        val capsule = RewindJson.asObject(RewindJson.parse(capsuleFile.readText()))
        val failures = RewindJson.asArray(capsule["failures"]).map { RewindJson.asObject(it) }
        assertTrue(
            failures.any {
                RewindJson.asString(it["kind"]) == "test_suite_failure" &&
                    RewindJson.asString(it["summary"]).orEmpty().contains("beforeAll failure")
            },
            "Expected test_suite_failure in $failures"
        )
    }

    // -------------------------------------------------------------------------
    // 4. Always-on init script failure capture, tier forwarding, and coexistence
    // -------------------------------------------------------------------------

    @Test
    fun `init script captures capsule on failure and forwards tier1 and tier2`(@TempDir tempDir: File) {
        val initScript = writeProfileInitScript(tempDir)
        val pluginJar = buildPluginJar(File(tempDir, "rewind-gradle-plugin.jar"))
        val projectDir = File(tempDir, "init-fail-proj").apply { mkdirs() }
        writeSimpleJavaProject(projectDir, applyRewindPlugin = false, testJavaSource = failingTestSource)

        // Default tier0
        GradleRunner.create()
            .withProjectDir(projectDir)
            .withArguments("-I", initScript.absolutePath, "-Drewind.pluginJar=${pluginJar.absolutePath}", "test")
            .buildAndFail()

        val capsuleFile = File(projectDir, "build/reports/rewind/capsule-v1.json")
        assertTrue(capsuleFile.isFile)
        val tier0Capsule = RewindJson.asObject(RewindJson.parse(capsuleFile.readText()))
        assertEquals("rewind-capsule/v1", RewindJson.asString(tier0Capsule["schemaVersion"]))
        assertEquals("tier0", RewindJson.asString(tier0Capsule["profileTier"]))
        assertTrue(RewindJson.asArray(tier0Capsule["testRuns"]).isNotEmpty())

        // Tier 1 via -Prewind.profile=tier1
        assertTrue(capsuleFile.delete())
        GradleRunner.create()
            .withProjectDir(projectDir)
            .withArguments(
                "-I", initScript.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Prewind.profile=tier1",
                "test", "--rerun-tasks"
            )
            .buildAndFail()

        val tier1Capsule = RewindJson.asObject(RewindJson.parse(capsuleFile.readText()))
        assertEquals("tier1", RewindJson.asString(tier1Capsule["profileTier"]))
        assertEquals("build/reports/rewind/tier1-events.json", RewindJson.asString(tier1Capsule["tier1EventsPath"]))
        assertNull(tier1Capsule["tier2SketchPath"])
        val initTier1Events = File(projectDir, "build/reports/rewind/tier1-events.json")
        assertTrue(initTier1Events.isFile, "Expected tier1-events.json on Tier 1 init script failure")
        val initTier1Json = RewindJson.asObject(RewindJson.parse(initTier1Events.readText()))
        assertEquals("rewind-tier1-events/v1", RewindJson.asString(initTier1Json["schemaVersion"]))

        // Tier 2 via REWIND_PROFILE_TIER=tier2
        assertTrue(capsuleFile.delete())
        assertTrue(initTier1Events.delete())
        GradleRunner.create()
            .withProjectDir(projectDir)
            .withEnvironment(cleanProfileEnv(mapOf("REWIND_PROFILE_TIER" to "tier2")))
            .withArguments(
                "-I", initScript.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "test", "--rerun-tasks"
            )
            .buildAndFail()

        val tier2Capsule = RewindJson.asObject(RewindJson.parse(capsuleFile.readText()))
        assertEquals("tier2", RewindJson.asString(tier2Capsule["profileTier"]))
        assertEquals("build/reports/rewind/tier1-events.json", RewindJson.asString(tier2Capsule["tier1EventsPath"]))
        assertEquals("build/reports/rewind/tier2-sketch.json", RewindJson.asString(tier2Capsule["tier2SketchPath"]))
        val initTier2Sketch = File(projectDir, "build/reports/rewind/tier2-sketch.json")
        assertTrue(initTier2Sketch.isFile, "Expected tier2-sketch.json on Tier 2 init script failure")
        val initTier2Json = RewindJson.asObject(RewindJson.parse(initTier2Sketch.readText()))
        assertEquals("rewind-sync-sketch/v1", RewindJson.asString(initTier2Json["schemaVersion"]))
    }

    @Test
    fun `init script and dev rewind jvm coexist cleanly without classloader clash or duplicate entries`(@TempDir tempDir: File) {
        val initScript = writeProfileInitScript(tempDir)
        val pluginJar = buildPluginJar(File(tempDir, "rewind-gradle-plugin.jar"))
        val projectDir = File(tempDir, "coexist-proj").apply { mkdirs() }
        writeSimpleJavaProject(projectDir, applyRewindPlugin = true, testJavaSource = failingTestSource)

        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("-I", initScript.absolutePath, "-Drewind.pluginJar=${pluginJar.absolutePath}", "test")
            .buildAndFail()

        assertEquals(TaskOutcome.FAILED, result.task(":test")?.outcome)
        val capsuleFile = File(projectDir, "build/reports/rewind/capsule-v1.json")
        assertTrue(capsuleFile.isFile)
        val capsule = RewindJson.asObject(RewindJson.parse(capsuleFile.readText()))

        val launches = RewindJson.asArray(capsule["testLaunches"]).map { RewindJson.asObject(it) }
        assertEquals(1, launches.size, "Expected no duplicate testLaunches: $launches")

        val testRuns = RewindJson.asArray(capsule["testRuns"]).map { RewindJson.asObject(it) }
        assertEquals(1, testRuns.size, "Expected no duplicate testRuns: $testRuns")

        val tasks = RewindJson.asArray(capsule["tasks"]).map { RewindJson.asObject(it) }
        assertEquals(1, tasks.count { RewindJson.asString(it["taskPath"]) == ":test" })
    }

    // -------------------------------------------------------------------------
    // 5. Kill switches
    // -------------------------------------------------------------------------

    @Test
    fun `kill switches -Prewind profile=off and REWIND_PROFILE=off suppress capsule on plugin and init script`(@TempDir tempDir: File) {
        val initScript = writeProfileInitScript(tempDir)
        val pluginJar = buildPluginJar(File(tempDir, "rewind-gradle-plugin.jar"))

        // With dev.rewind.jvm + -Prewind.profile=off
        val pluginProj = File(tempDir, "plugin-kill").apply { mkdirs() }
        writeSimpleJavaProject(pluginProj, applyRewindPlugin = true, testJavaSource = failingTestSource)
        GradleRunner.create()
            .withProjectDir(pluginProj)
            .withPluginClasspath()
            .withArguments("-Prewind.profile=off", "test")
            .buildAndFail()
        assertFalse(File(pluginProj, "build/reports/rewind/capsule-v1.json").exists())

        // With dev.rewind.jvm + REWIND_PROFILE=off
        GradleRunner.create()
            .withProjectDir(pluginProj)
            .withPluginClasspath()
            .withEnvironment(cleanProfileEnv(mapOf("REWIND_PROFILE" to "off")))
            .withArguments("test", "--rerun-tasks")
            .buildAndFail()
        assertFalse(File(pluginProj, "build/reports/rewind/capsule-v1.json").exists())

        // With init script + -Prewind.profile=off
        val initProj = File(tempDir, "init-kill").apply { mkdirs() }
        writeSimpleJavaProject(initProj, applyRewindPlugin = false, testJavaSource = failingTestSource)
        GradleRunner.create()
            .withProjectDir(initProj)
            .withArguments(
                "-I", initScript.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Prewind.profile=off",
                "test"
            )
            .buildAndFail()
        assertFalse(File(initProj, "build/reports/rewind/capsule-v1.json").exists())

        // With init script + REWIND_PROFILE=off
        GradleRunner.create()
            .withProjectDir(initProj)
            .withEnvironment(cleanProfileEnv(mapOf("REWIND_PROFILE" to "off")))
            .withArguments(
                "-I", initScript.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "test", "--rerun-tasks"
            )
            .buildAndFail()
        assertFalse(File(initProj, "build/reports/rewind/capsule-v1.json").exists())
    }

    // -------------------------------------------------------------------------
    // 6. Configuration cache & Isolated Projects
    // -------------------------------------------------------------------------

    @Test
    fun `configuration cache cold store warm hit and failure capsule with dev rewind jvm`(@TempDir projectDir: File) {
        writeSimpleJavaProject(projectDir, applyRewindPlugin = true, testJavaSource = passingTestSource)

        val cold = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("--configuration-cache", "test")
            .build()
        assertTrue(cold.output.contains("Configuration cache entry stored"), cold.output)
        assertFalse(File(projectDir, "build/reports/rewind/capsule-v1.json").exists())

        val warmPass = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("--configuration-cache", "test")
            .build()
        assertTrue(warmPass.output.contains("Reusing configuration cache"), warmPass.output)
        assertFalse(File(projectDir, "build/reports/rewind/capsule-v1.json").exists())

        File(projectDir, "src/test/java/demo/AppTest.java").writeText(failingTestSource)
        val warmFail = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("--configuration-cache", "test")
            .buildAndFail()
        assertTrue(warmFail.output.contains("Reusing configuration cache"), warmFail.output)

        val capsuleFile = File(projectDir, "build/reports/rewind/capsule-v1.json")
        assertTrue(capsuleFile.isFile, "Expected capsule-v1.json on configuration-cache hit failure")
        val capsule = RewindJson.asObject(RewindJson.parse(capsuleFile.readText()))
        assertTrue(RewindJson.asArray(capsule["tasks"]).isNotEmpty())
        assertTrue(RewindJson.asArray(capsule["testLaunches"]).isNotEmpty())
        assertTrue(RewindJson.asArray(capsule["testRuns"]).isNotEmpty())
        assertTrue(RewindJson.asArray(capsule["failures"]).isNotEmpty())
    }

    @Test
    fun `init script works cleanly with configuration cache cold store and warm reuse`(@TempDir tempDir: File) {
        val initScript = writeProfileInitScript(tempDir)
        val pluginJar = buildPluginJar(File(tempDir, "rewind-gradle-plugin.jar"))
        val projectDir = File(tempDir, "cc-init-proj").apply { mkdirs() }
        writeSimpleJavaProject(projectDir, applyRewindPlugin = false, testJavaSource = passingTestSource)

        val cold = GradleRunner.create()
            .withProjectDir(projectDir)
            .withArguments(
                "-I", initScript.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "--configuration-cache",
                "test"
            )
            .build()
        assertTrue(cold.output.contains("Configuration cache entry stored"), cold.output)
        assertFalse(File(projectDir, "build/reports/rewind/capsule-v1.json").exists())

        val warm = GradleRunner.create()
            .withProjectDir(projectDir)
            .withArguments(
                "-I", initScript.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "--configuration-cache",
                "test"
            )
            .build()
        assertTrue(warm.output.contains("Reusing configuration cache"), warm.output)
        assertFalse(File(projectDir, "build/reports/rewind/capsule-v1.json").exists())

        File(projectDir, "src/test/java/demo/AppTest.java").writeText(failingTestSource)
        val warmFail = GradleRunner.create()
            .withProjectDir(projectDir)
            .withArguments(
                "-I", initScript.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "--configuration-cache",
                "test"
            )
            .buildAndFail()
        assertTrue(warmFail.output.contains("Reusing configuration cache"), warmFail.output)
        assertTrue(File(projectDir, "build/reports/rewind/capsule-v1.json").isFile)
    }

    @Test
    fun `isolated projects multi-project failing subproject test writes root capsule without violations`(@TempDir projectDir: File) {
        val junitLiteral = junitFilesKotlinDslLiteral(resolveJunitJarsFromClasspath())
        File(projectDir, "settings.gradle.kts").writeText(
            """
            rootProject.name = "iso-profile-root"
            include(":sub")
            """.trimIndent()
        )
        File(projectDir, "build.gradle.kts").writeText("// root without java plugin\n")
        val subDir = File(projectDir, "sub").apply { mkdirs() }
        File(subDir, "build.gradle.kts").writeText(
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
            """.trimIndent()
        )
        File(subDir, "src/test/java/demo/AppTest.java").apply {
            parentFile.mkdirs()
            writeText(failingTestSource)
        }

        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("-Dorg.gradle.unsafe.isolated-projects=true", ":sub:test")
            .buildAndFail()

        assertFalse(result.output.contains("Project access is forbidden"), result.output)
        assertFalse(result.output.contains("Isolated projects violation"), result.output)
        assertEquals(TaskOutcome.FAILED, result.task(":sub:test")?.outcome, result.output)

        val capsuleFile = File(projectDir, "build/reports/rewind/capsule-v1.json")
        assertTrue(capsuleFile.isFile, "Expected capsule-v1.json in root build dir; output:\n${result.output}")
        val capsule = RewindJson.asObject(RewindJson.parse(capsuleFile.readText()))
        val failures = RewindJson.asArray(capsule["failures"]).map { RewindJson.asObject(it) }
        assertTrue(failures.any { RewindJson.asString(it["taskPath"]) == ":sub:test" })
    }

    // -------------------------------------------------------------------------
    // 7. Fail-safe & Bounded memory
    // -------------------------------------------------------------------------

    @Test
    fun `internal fault injection disables recorder without failing build`(@TempDir projectDir: File) {
        writeSimpleJavaProject(projectDir, applyRewindPlugin = true, testJavaSource = passingTestSource)

        val faultOnFinish = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("-Prewind.profileInternalFaultTest=onFinish", "test")
            .build()
        assertEquals(TaskOutcome.SUCCESS, faultOnFinish.task(":test")?.outcome)
        assertFalse(File(projectDir, "build/reports/rewind/capsule-v1.json").exists())

        val faultLaunch = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("-Prewind.profileInternalFaultTest=recordTestLaunchSpec", "test", "--rerun-tasks")
            .build()
        assertEquals(TaskOutcome.SUCCESS, faultLaunch.task(":test")?.outcome)
        assertFalse(File(projectDir, "build/reports/rewind/capsule-v1.json").exists())
    }

    @Test
    fun `pre-existing non-empty directory at capsule path does not pollute test failure`(@TempDir projectDir: File) {
        writeSimpleJavaProject(projectDir, applyRewindPlugin = true, testJavaSource = failingTestSource)
        val capsuleDir = File(projectDir, "build/reports/rewind/capsule-v1.json").apply { mkdirs() }
        File(capsuleDir, "dummy.txt").writeText("keep-me\n")

        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("test")
            .buildAndFail()

        assertEquals(TaskOutcome.FAILED, result.task(":test")?.outcome)
        assertFalse(result.output.contains("RewindProfileBuildService"), result.output)
        assertFalse(result.output.contains("DirectoryNotEmptyException"), result.output)
    }

    @Test
    fun `bounded ring buffers drop oldest records and close does nothing without failure`(@TempDir tempDir: File) {
        val project = ProjectBuilder.builder().withProjectDir(tempDir).build()
        val capsuleFile = File(tempDir, "build/reports/rewind/capsule-v1.json")
        val serviceProvider = project.gradle.sharedServices.registerIfAbsent(
            "testBoundedRewindProfileService",
            RewindProfileBuildService::class.java
        ) {
            parameters.capsuleFile.set(capsuleFile)
            parameters.rootDir.set(tempDir)
            parameters.profileEnabled.set(true)
            parameters.profileTier.set("tier0")
            parameters.requestedTasks.set(listOf("test"))
        }
        val service = serviceProvider.get()

        // Feed passing tasks/tests and close() -> must NOT write capsule
        service.onFinish(mockTaskFinishEvent(":passTask", failed = false))
        val passDesc = mockTestDescriptor("pass-id", "passTest")
        service.onTestStart(":test", passDesc)
        service.onTestFinish(":test", passDesc, mockTestResult(failed = false))
        service.close()
        assertFalse(service.hasFailure())
        assertFalse(capsuleFile.exists())

        // Feed > MAX_TASKS tasks and > MAX_TEST_RUNS tests (including un-finished starts to exercise testStartOrders bound)
        val extraTasks = 25
        for (i in 0 until (RewindProfileBuildService.MAX_TASKS + extraTasks - 1)) {
            service.onFinish(mockTaskFinishEvent(":t$i", failed = false))
        }
        val extraTests = 30
        for (i in 0 until (RewindProfileBuildService.MAX_TEST_RUNS + extraTests)) {
            service.onTestStart(":test", mockTestDescriptor("orphan-$i", "orphan$i"))
        }
        for (i in 0 until (RewindProfileBuildService.MAX_TEST_RUNS + extraTests - 1)) {
            val d = mockTestDescriptor("run-$i", "run$i")
            service.onTestStart(":test", d)
            service.onTestFinish(":test", d, mockTestResult(failed = (i == RewindProfileBuildService.MAX_TEST_RUNS + extraTests - 2)))
        }
        service.close()

        assertTrue(service.hasFailure())
        assertTrue(capsuleFile.isFile)
        val capsule = RewindJson.asObject(RewindJson.parse(capsuleFile.readText()))
        val truncation = RewindJson.asObject(capsule["truncation"])
        assertTrue(RewindJson.asInt(truncation["tasksDropped"]) >= extraTasks, "Expected tasksDropped >= $extraTasks, got $truncation")
        assertTrue(RewindJson.asInt(truncation["testRunsDropped"]) >= extraTests, "Expected testRunsDropped >= $extraTests, got $truncation")

        val tasks = RewindJson.asArray(capsule["tasks"]).map { RewindJson.asObject(it) }
        assertEquals(RewindProfileBuildService.MAX_TASKS, tasks.size)
        assertFalse(tasks.any { RewindJson.asString(it["taskPath"]) == ":passTask" })

        val testRuns = RewindJson.asArray(capsule["testRuns"]).map { RewindJson.asObject(it) }
        assertEquals(RewindProfileBuildService.MAX_TEST_RUNS, testRuns.size)
        assertFalse(testRuns.any { RewindJson.asString(it["methodName"]) == "passTest" })
    }

    private fun mockTaskFinishEvent(taskPath: String, failed: Boolean): TaskFinishEvent {
        val descriptor = Proxy.newProxyInstance(
            TaskOperationDescriptor::class.java.classLoader,
            arrayOf(TaskOperationDescriptor::class.java)
        ) { _, method, _ ->
            when (method.name) {
                "getTaskPath" -> taskPath
                "getName", "getDisplayName" -> taskPath
                else -> null
            }
        } as TaskOperationDescriptor

        val resultIface = if (failed) TaskFailureResult::class.java else TaskSuccessResult::class.java
        val result = Proxy.newProxyInstance(
            resultIface.classLoader,
            arrayOf(resultIface)
        ) { _, method, _ ->
            when (method.name) {
                "getStartTime" -> 1000L
                "getEndTime" -> 1010L
                "isFromCache", "isUpToDate" -> false
                "getFailures" -> emptyList<Failure>()
                else -> null
            }
        }

        return Proxy.newProxyInstance(
            TaskFinishEvent::class.java.classLoader,
            arrayOf(TaskFinishEvent::class.java)
        ) { _, method, _ ->
            when (method.name) {
                "getDescriptor" -> descriptor
                "getResult" -> result
                "getEventTime" -> 1010L
                "getDisplayName" -> "Task $taskPath"
                else -> null
            }
        } as TaskFinishEvent
    }

    private fun mockTestDescriptor(id: String, methodName: String): TestDescriptor {
        return Proxy.newProxyInstance(
            TestDescriptor::class.java.classLoader,
            arrayOf(TestDescriptor::class.java)
        ) { _, method, _ ->
            when (method.name) {
                "getId" -> id
                "getClassName" -> "demo.SyntheticTest"
                "getName" -> methodName
                "getDisplayName" -> "$methodName()"
                "getParent" -> null
                "isComposite" -> false
                "toString" -> "TestDescriptor($id)"
                else -> null
            }
        } as TestDescriptor
    }

    private fun mockTestResult(failed: Boolean): TestResult {
        val exceptions = if (failed) listOf(IllegalStateException("synthetic failure")) else emptyList()
        return Proxy.newProxyInstance(
            TestResult::class.java.classLoader,
            arrayOf(TestResult::class.java)
        ) { _, method, _ ->
            when (method.name) {
                "getResultType" -> if (failed) TestResult.ResultType.FAILURE else TestResult.ResultType.SUCCESS
                "getStartTime" -> 2000L
                "getEndTime" -> 2005L
                "getExceptions" -> exceptions
                "getException" -> exceptions.firstOrNull()
                else -> null
            }
        } as TestResult
    }

    // -------------------------------------------------------------------------
    // 8. Tier 1 and Tier 2 profiling integration (failure-only & CC-safe)
    // -------------------------------------------------------------------------

    private val concurrentFailingTestSource = """
        package demo;
        import org.junit.jupiter.api.Test;
        import java.util.concurrent.CompletableFuture;
        import java.util.concurrent.ExecutorService;
        import java.util.concurrent.Executors;
        import java.util.concurrent.TimeUnit;
        import java.util.concurrent.locks.ReentrantLock;
        import static org.junit.jupiter.api.Assertions.fail;

        public class AppTest {
            private final Object monitor = new Object();
            private final ReentrantLock lock = new ReentrantLock();

            @Test
            void concurrentFailure() throws Exception {
                ExecutorService pool = Executors.newFixedThreadPool(2);
                try {
                    CompletableFuture<Void> f1 = CompletableFuture.runAsync(() -> {
                        synchronized (monitor) {
                            lock.lock();
                            try {
                                Thread.yield();
                            } finally {
                                lock.unlock();
                            }
                        }
                    }, pool);
                    Thread t = new Thread(() -> {
                        lock.lock();
                        try {
                            synchronized (monitor) {
                                Thread.yield();
                            }
                        } finally {
                            lock.unlock();
                        }
                    }, "worker-thread");
                    t.start();
                    f1.get(5, TimeUnit.SECONDS);
                    t.join(5000);
                } finally {
                    pool.shutdownNow();
                }
                fail("concurrent test failure");
            }
        }
    """.trimIndent()

    @Test
    fun `tier1 passing build performs zero disk writes`(@TempDir projectDir: File) {
        writeSimpleJavaProject(projectDir, applyRewindPlugin = true, testJavaSource = passingTestSource)

        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("-Prewind.profile=tier1", "test")
            .build()

        assertEquals(TaskOutcome.SUCCESS, result.task(":test")?.outcome)
        assertFalse(File(projectDir, "build/reports/rewind/capsule-v1.json").exists())
        assertFalse(File(projectDir, "build/reports/rewind/tier1-events.json").exists())
        assertFalse(File(projectDir, "build/reports/rewind/tier2-sketch.json").exists())
        assertFalse(File(projectDir, "build/reports/rewind").exists())
    }

    @Test
    fun `tier1 failing junit5 test writes capsule and tier1 events`(@TempDir projectDir: File) {
        writeSimpleJavaProject(projectDir, applyRewindPlugin = true, testJavaSource = failingTestSource)

        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("-Prewind.profile=tier1", "test")
            .buildAndFail()

        assertEquals(TaskOutcome.FAILED, result.task(":test")?.outcome)

        val capsuleFile = File(projectDir, "build/reports/rewind/capsule-v1.json")
        val tier1File = File(projectDir, "build/reports/rewind/tier1-events.json")
        assertTrue(capsuleFile.isFile, "Expected capsule-v1.json to exist on Tier 1 failure")
        assertTrue(tier1File.isFile, "Expected tier1-events.json to exist on Tier 1 failure")
        assertFalse(File(projectDir, "build/reports/rewind/tier2-sketch.json").exists())

        val capsule = RewindJson.asObject(RewindJson.parse(capsuleFile.readText()))
        assertEquals("tier1", RewindJson.asString(capsule["profileTier"]))
        assertEquals("build/reports/rewind/tier1-events.json", RewindJson.asString(capsule["tier1EventsPath"]))
        assertNull(capsule["tier2SketchPath"])

        val tier1 = RewindJson.asObject(RewindJson.parse(tier1File.readText()))
        assertEquals("rewind-tier1-events/v1", RewindJson.asString(tier1["schemaVersion"]))
        assertTrue(RewindJson.asArray(tier1["events"]).isNotEmpty())
    }

    @Test
    fun `tier2 passing build performs zero disk writes`(@TempDir projectDir: File) {
        writeSimpleJavaProject(projectDir, applyRewindPlugin = true, testJavaSource = passingTestSource)

        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("-Prewind.profile=tier2", "test")
            .build()

        assertEquals(TaskOutcome.SUCCESS, result.task(":test")?.outcome)
        assertFalse(File(projectDir, "build/reports/rewind/capsule-v1.json").exists())
        assertFalse(File(projectDir, "build/reports/rewind/tier1-events.json").exists())
        assertFalse(File(projectDir, "build/reports/rewind/tier2-sketch.json").exists())
        assertFalse(File(projectDir, "build/reports/rewind").exists())
    }

    @Test
    fun `tier2 failing concurrent junit5 test writes capsule tier2 sketch and tier1 events`(@TempDir projectDir: File) {
        writeSimpleJavaProject(projectDir, applyRewindPlugin = true, testJavaSource = concurrentFailingTestSource)

        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("-Prewind.profile=tier2", "-Prewind.sketchSampleRate=1", "test")
            .buildAndFail()

        assertEquals(TaskOutcome.FAILED, result.task(":test")?.outcome)

        val capsuleFile = File(projectDir, "build/reports/rewind/capsule-v1.json")
        val tier1File = File(projectDir, "build/reports/rewind/tier1-events.json")
        val tier2File = File(projectDir, "build/reports/rewind/tier2-sketch.json")
        assertTrue(capsuleFile.isFile, "Expected capsule-v1.json to exist on Tier 2 failure")
        assertTrue(tier1File.isFile, "Expected tier1-events.json to exist on Tier 2 failure")
        assertTrue(tier2File.isFile, "Expected tier2-sketch.json to exist on Tier 2 failure")

        val capsule = RewindJson.asObject(RewindJson.parse(capsuleFile.readText()))
        assertEquals("tier2", RewindJson.asString(capsule["profileTier"]))
        assertEquals("build/reports/rewind/tier1-events.json", RewindJson.asString(capsule["tier1EventsPath"]))
        assertEquals("build/reports/rewind/tier2-sketch.json", RewindJson.asString(capsule["tier2SketchPath"]))

        val tier1 = RewindJson.asObject(RewindJson.parse(tier1File.readText()))
        assertEquals("rewind-tier1-events/v1", RewindJson.asString(tier1["schemaVersion"]))

        val sketch = RewindJson.asObject(RewindJson.parse(tier2File.readText()))
        assertEquals("rewind-sync-sketch/v1", RewindJson.asString(sketch["schemaVersion"]))
        val events = RewindJson.asArray(sketch["events"])
        assertTrue(events.isNotEmpty(), "Expected sync sketch events to be recorded")
        val edges = RewindJson.asArray(sketch["edges"])
        assertTrue(edges.isNotEmpty(), "Expected happens-before/ordering edges in concurrent test sketch")
        assertNotNull(sketch["failureSeq"], "Expected non-null failureSeq in sync sketch")
        assertTrue(RewindJson.asLong(sketch["failureSeq"]) >= 0L)
    }

    @Test
    fun `configuration cache with tier2 cold store warm hit and failure capsule works cleanly`(@TempDir projectDir: File) {
        writeSimpleJavaProject(projectDir, applyRewindPlugin = true, testJavaSource = passingTestSource)

        val coldPass = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("-Prewind.profile=tier2", "--configuration-cache", "test")
            .build()
        assertTrue(coldPass.output.contains("Configuration cache entry stored"), coldPass.output)
        assertFalse(File(projectDir, "build/reports/rewind/capsule-v1.json").exists())
        assertFalse(File(projectDir, "build/reports/rewind/tier1-events.json").exists())
        assertFalse(File(projectDir, "build/reports/rewind/tier2-sketch.json").exists())

        val warmPass = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("-Prewind.profile=tier2", "--configuration-cache", "test")
            .build()
        assertTrue(warmPass.output.contains("Reusing configuration cache"), warmPass.output)
        assertFalse(File(projectDir, "build/reports/rewind/capsule-v1.json").exists())
        assertFalse(File(projectDir, "build/reports/rewind/tier1-events.json").exists())
        assertFalse(File(projectDir, "build/reports/rewind/tier2-sketch.json").exists())

        File(projectDir, "src/test/java/demo/AppTest.java").writeText(concurrentFailingTestSource)
        val warmFail = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("-Prewind.profile=tier2", "--configuration-cache", "test")
            .buildAndFail()
        assertTrue(warmFail.output.contains("Reusing configuration cache"), warmFail.output)
        assertEquals(TaskOutcome.FAILED, warmFail.task(":test")?.outcome)

        val capsuleFile = File(projectDir, "build/reports/rewind/capsule-v1.json")
        val tier1File = File(projectDir, "build/reports/rewind/tier1-events.json")
        val tier2File = File(projectDir, "build/reports/rewind/tier2-sketch.json")
        assertTrue(capsuleFile.isFile)
        assertTrue(tier1File.isFile)
        assertTrue(tier2File.isFile)

        val capsule = RewindJson.asObject(RewindJson.parse(capsuleFile.readText()))
        assertEquals("tier2", RewindJson.asString(capsule["profileTier"]))
        assertEquals("build/reports/rewind/tier1-events.json", RewindJson.asString(capsule["tier1EventsPath"]))
        assertEquals("build/reports/rewind/tier2-sketch.json", RewindJson.asString(capsule["tier2SketchPath"]))

        val sketch = RewindJson.asObject(RewindJson.parse(tier2File.readText()))
        assertEquals("rewind-sync-sketch/v1", RewindJson.asString(sketch["schemaVersion"]))
        assertTrue(RewindJson.asArray(sketch["events"]).isNotEmpty())
        assertTrue(RewindJson.asArray(sketch["edges"]).isNotEmpty())
        assertNotNull(sketch["failureSeq"])
    }

    @Test
    fun `tier1 and tier2 skip duplicate agent when rewindCheck active mode is enabled`(@TempDir projectDir: File) {
        writeSimpleJavaProject(projectDir, applyRewindPlugin = true, testJavaSource = passingTestSource)

        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("-Prewind.enabled=true", "-Prewind.profile=tier2", "test")
            .build()

        assertEquals(TaskOutcome.SUCCESS, result.task(":test")?.outcome)
        assertFalse(File(projectDir, "build/reports/rewind/capsule-v1.json").exists())
        assertFalse(File(projectDir, "build/reports/rewind/tier2-sketch.json").exists())
    }
}
