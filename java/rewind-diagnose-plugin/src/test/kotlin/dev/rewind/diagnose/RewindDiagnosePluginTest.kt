package dev.rewind.diagnose

import org.gradle.api.tasks.testing.Test as GradleTestTask
import org.gradle.testfixtures.ProjectBuilder
import org.gradle.testkit.runner.GradleRunner
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNotNull
import org.junit.jupiter.api.Assertions.assertNull
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import java.io.File
import java.util.jar.JarEntry
import java.util.jar.JarFile
import java.util.jar.JarOutputStream

class RewindDiagnosePluginTest {

    @Test
    fun `passing build writes no failure report and deletes stale one`(@TempDir projectDir: File) {
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"passing-test\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.diagnose")
            }
            repositories {
                mavenCentral()
            }
            dependencies {
                testImplementation("org.junit.jupiter:junit-jupiter:5.11.3")
                testRuntimeOnly("org.junit.platform:junit-platform-launcher")
            }
            tasks.test {
                useJUnitPlatform()
            }
            """.trimIndent()
        )
        File(projectDir, "src/test/java/sample/PassingTest.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package sample;
                import org.junit.jupiter.api.Test;
                import static org.junit.jupiter.api.Assertions.assertEquals;
                public class PassingTest {
                    @Test
                    void ok() {
                        assertEquals(2, 1 + 1);
                    }
                }
                """.trimIndent()
            )
        }

        val reportFile = File(projectDir, "build/reports/rewind/failure-report.json")
        val first = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("test")
            .build()
        assertFalse(reportFile.exists(), "Passing build must not create failure-report.json\n${first.output}")
        assertFalse(first.output.contains("[rewind-diagnose] Failure report:"))

        // Plant a stale report and verify passing build removes it.
        reportFile.parentFile.mkdirs()
        reportFile.writeText("{\"stale\":true}\n")
        assertTrue(reportFile.exists())

        val second = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("test", "--rerun-tasks")
            .build()
        assertFalse(reportFile.exists(), "Passing build must delete stale failure-report.json\n${second.output}")
    }

    @Test
    fun `failing junit test writes structured test failure report`(@TempDir projectDir: File) {
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"failing-junit-test\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.diagnose")
            }
            repositories {
                mavenCentral()
            }
            dependencies {
                testImplementation("org.junit.jupiter:junit-jupiter:5.11.3")
                testRuntimeOnly("org.junit.platform:junit-platform-launcher")
            }
            tasks.test {
                useJUnitPlatform()
            }
            """.trimIndent()
        )
        File(projectDir, "src/test/java/sample/FailingTest.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package sample;
                import org.junit.jupiter.api.Test;
                import static org.junit.jupiter.api.Assertions.assertEquals;
                public class FailingTest {
                    @Test
                    void shouldFail() {
                        assertEquals(1, 2);
                    }
                }
                """.trimIndent()
            )
        }

        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("test", "-Prewind.seed=42", "-Prewind.taskOrderSeed=99")
            .buildAndFail()

        val reportFile = File(projectDir, "build/reports/rewind/failure-report.json")
        assertTrue(reportFile.isFile, "Expected failure-report.json to be written\n${result.output}")
        assertTrue(
            result.output.contains("[rewind-diagnose] Failure report: file://${reportFile.canonicalPath}"),
            result.output
        )

        val json = parseJsonObject(reportFile.readText())
        assertEquals("rewind-diagnose/v1", json["schemaVersion"])
        assertEquals("failed", json["status"])
        assertEquals("test_failure", json["kind"])
        assertEquals("99", json["taskOrderSeed"])
        assertEquals("42", json["rewindSeed"])
        assertNotNull(json["gradleVersion"])
        assertNotNull(json["javaVersion"])

        @Suppress("UNCHECKED_CAST")
        val executedTasks = json["executedTasks"] as List<String>
        assertTrue(executedTasks.contains(":test"), "executedTasks=$executedTasks")

        @Suppress("UNCHECKED_CAST")
        val failedTasks = json["failedTasks"] as List<Map<String, Any?>>
        assertEquals(1, failedTasks.size)
        assertEquals(":test", failedTasks[0]["taskPath"])

        @Suppress("UNCHECKED_CAST")
        val failedTests = json["failedTests"] as List<Map<String, Any?>>
        assertEquals(1, failedTests.size)
        val failedTest = failedTests[0]
        assertEquals(":test", failedTest["taskPath"])
        assertEquals("sample.FailingTest", failedTest["className"])
        assertEquals("shouldFail", failedTest["methodName"])
        assertEquals("org.opentest4j.AssertionFailedError", failedTest["exceptionClass"])
        val msg = failedTest["message"] as? String ?: ""
        assertTrue(msg.contains("expected: <1> but was: <2>"), "Unexpected message: $msg")

        @Suppress("UNCHECKED_CAST")
        val stack = failedTest["stackTraceTop"] as List<String>
        assertTrue(stack.isNotEmpty() && stack.size <= 20, "stackTraceTop=$stack")
        assertTrue(stack.any { it.contains("sample.FailingTest.shouldFail") }, "stackTraceTop=$stack")

        val xmlPath = failedTest["junitXmlPath"] as? String
        assertNotNull(xmlPath, "Expected junitXmlPath to be populated")
        assertTrue(File(xmlPath!!).isFile, "Expected junitXmlPath to exist: $xmlPath")
    }

    @Test
    fun `failing non-test task writes task failure report`(@TempDir projectDir: File) {
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"failing-task-test\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                id("dev.rewind.diagnose")
            }
            tasks.register("brokenTask") {
                doLast {
                    throw org.gradle.api.GradleException("boom from brokenTask")
                }
            }
            """.trimIndent()
        )

        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("brokenTask")
            .buildAndFail()

        val reportFile = File(projectDir, "build/reports/rewind/failure-report.json")
        assertTrue(reportFile.isFile, "Expected failure-report.json\n${result.output}")

        val json = parseJsonObject(reportFile.readText())
        assertEquals("rewind-diagnose/v1", json["schemaVersion"])
        assertEquals("failed", json["status"])
        assertEquals("task_failure", json["kind"])

        @Suppress("UNCHECKED_CAST")
        val failedTests = json["failedTests"] as List<Map<String, Any?>>
        assertTrue(failedTests.isEmpty())

        @Suppress("UNCHECKED_CAST")
        val failedTasks = json["failedTasks"] as List<Map<String, Any?>>
        assertEquals(1, failedTasks.size)
        assertEquals(":brokenTask", failedTasks[0]["taskPath"])

        @Suppress("UNCHECKED_CAST")
        val failures = failedTasks[0]["failures"] as List<Map<String, Any?>>
        assertTrue(failures.isNotEmpty())
        val allText = failures.toString()
        assertTrue(allText.contains("boom from brokenTask"), "failures=$failures")
    }

    @Test
    fun `works cleanly with configuration cache across cold and warm runs`(@TempDir projectDir: File) {
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"cc-test\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.diagnose")
            }
            repositories {
                mavenCentral()
            }
            dependencies {
                testImplementation("org.junit.jupiter:junit-jupiter:5.11.3")
                testRuntimeOnly("org.junit.platform:junit-platform-launcher")
            }
            tasks.test {
                useJUnitPlatform()
            }
            """.trimIndent()
        )
        File(projectDir, "src/test/java/sample/CacheFailTest.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package sample;
                import org.junit.jupiter.api.Test;
                import static org.junit.jupiter.api.Assertions.fail;
                public class CacheFailTest {
                    @Test
                    void failsUnderCache() {
                        fail("cc failure");
                    }
                }
                """.trimIndent()
            )
        }

        val reportFile = File(projectDir, "build/reports/rewind/failure-report.json")

        val cold = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("test", "--configuration-cache")
            .buildAndFail()
        assertTrue(cold.output.contains("Configuration cache entry stored."), cold.output)
        assertTrue(reportFile.isFile)
        val coldJson = parseJsonObject(reportFile.readText())
        assertEquals("test_failure", coldJson["kind"])

        assertTrue(reportFile.delete())

        val warm = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("test", "--configuration-cache", "--rerun-tasks")
            .buildAndFail()
        assertTrue(warm.output.contains("Reusing configuration cache."), warm.output)
        assertTrue(reportFile.isFile, "Warm configuration cache run must still emit failure-report.json\n${warm.output}")
        val warmJson = parseJsonObject(reportFile.readText())
        assertEquals("test_failure", warmJson["kind"])
        @Suppress("UNCHECKED_CAST")
        val warmFailedTests = warmJson["failedTests"] as List<Map<String, Any?>>
        assertEquals(1, warmFailedTests.size)
        assertEquals("sample.CacheFailTest", warmFailedTests[0]["className"])
        assertEquals("failsUnderCache", warmFailedTests[0]["methodName"])
    }

    @Test
    fun `standalone init script captures subproject failure under isolated projects`(@TempDir tempDir: File) {
        val initScriptText = checkNotNull(
            javaClass.classLoader.getResource("rewind-diagnose-init.gradle.kts")
        ) { "rewind-diagnose-init.gradle.kts resource missing" }.readText()
        val initScriptFile = File(tempDir, "rewind-diagnose-init.gradle.kts").apply {
            writeText(initScriptText)
        }

        val pluginJar = File(tempDir, "rewind-diagnose-plugin.jar")
        val pluginClasspath = GradleRunner.create().withPluginClasspath().pluginClasspath
        JarOutputStream(pluginJar.outputStream()).use { jarOut ->
            val seen = HashSet<String>()
            for (entry in pluginClasspath) {
                if (entry.isDirectory) {
                    entry.walkTopDown().filter { it.isFile }.forEach { file ->
                        val relPath = file.relativeTo(entry).invariantSeparatorsPath
                        if (seen.add(relPath)) {
                            jarOut.putNextEntry(JarEntry(relPath))
                            file.inputStream().use { it.copyTo(jarOut) }
                            jarOut.closeEntry()
                        }
                    }
                } else if (entry.isFile && entry.name.endsWith(".jar")) {
                    JarFile(entry).use { srcJar ->
                        val entries = srcJar.entries()
                        while (entries.hasMoreElements()) {
                            val srcEntry = entries.nextElement()
                            val name = srcEntry.name
                            if (srcEntry.isDirectory) continue
                            if (name.startsWith("META-INF/")
                                && (name.endsWith(".SF") || name.endsWith(".DSA") || name.endsWith(".RSA"))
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
        }

        val projectDir = File(tempDir, "iso-multi").apply { mkdirs() }
        File(projectDir, "gradle.properties").writeText("org.gradle.unsafe.isolated-projects=true\n")
        File(projectDir, "settings.gradle.kts").writeText(
            """
            rootProject.name = "iso-multi"
            include(":sub")
            """.trimIndent()
        )
        File(projectDir, "build.gradle.kts").writeText("// empty root\n")
        val subDir = File(projectDir, "sub").apply { mkdirs() }
        File(subDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
            }
            repositories {
                mavenCentral()
            }
            dependencies {
                testImplementation("org.junit.jupiter:junit-jupiter:5.11.3")
                testRuntimeOnly("org.junit.platform:junit-platform-launcher")
            }
            tasks.test {
                useJUnitPlatform()
            }
            """.trimIndent()
        )
        File(subDir, "src/test/java/sample/SubTest.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package sample;
                import org.junit.jupiter.api.Test;
                import static org.junit.jupiter.api.Assertions.fail;
                public class SubTest {
                    @Test
                    void subFailure() {
                        fail("subproject boom");
                    }
                }
                """.trimIndent()
            )
        }

        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withArguments(
                ":sub:test",
                "-I", initScriptFile.absolutePath,
                "-Drewind.diagnosePluginJar=${pluginJar.absolutePath}"
            )
            .buildAndFail()

        val reportFile = File(projectDir, "build/reports/rewind/failure-report.json")
        assertTrue(reportFile.isFile, "Expected root failure-report.json\n${result.output}")
        val json = parseJsonObject(reportFile.readText())
        assertEquals("test_failure", json["kind"])
        @Suppress("UNCHECKED_CAST")
        val failedTests = json["failedTests"] as List<Map<String, Any?>>
        assertEquals(1, failedTests.size)
        assertEquals(":sub:test", failedTests[0]["taskPath"])
        assertEquals("sample.SubTest", failedTests[0]["className"])
        assertEquals("subFailure", failedTests[0]["methodName"])
    }

    @Test
    fun `zero overhead leaves Test jvmArgs, fork settings, and caching untouched`(@TempDir projectDir: File) {
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"zero-overhead-test\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.diagnose")
            }
            tasks.test {
                forkEvery = 7
                maxParallelForks = 3
            }
            tasks.register("verifyZeroOverhead") {
                val jvmArgs = tasks.test.map { it.allJvmArgs }
                val forkEvery = tasks.test.map { it.forkEvery }
                val maxForks = tasks.test.map { it.maxParallelForks }
                doLast {
                    check(jvmArgs.get().none { it.contains("rewind-agent") || it.startsWith("-javaagent:") }) {
                        "Unexpected -javaagent in test jvmArgs: ${'$'}{jvmArgs.get()}"
                    }
                    check(forkEvery.get() == 7L) { "Expected forkEvery=7, got ${'$'}{forkEvery.get()}" }
                    check(maxForks.get() == 3) { "Expected maxParallelForks=3, got ${'$'}{maxForks.get()}" }
                    println("ZERO_OVERHEAD_OK")
                }
            }
            """.trimIndent()
        )
        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("verifyZeroOverhead")
            .build()
        assertTrue(result.output.contains("ZERO_OVERHEAD_OK"), result.output)
        val hermeticityReport = File(projectDir, "build/reports/rewind/hermeticity-report.json")
        assertFalse(hermeticityReport.exists(), "Default build must not create hermeticity-report.json")
    }

    @Test
    fun `standard java project with audit flags reports clean and zero task overlaps`(@TempDir projectDir: File) {
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"clean-java-audit\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.diagnose")
            }
            repositories {
                mavenCentral()
            }
            dependencies {
                testImplementation("org.junit.jupiter:junit-jupiter:5.11.3")
                testRuntimeOnly("org.junit.platform:junit-platform-launcher")
            }
            tasks.test {
                useJUnitPlatform()
            }
            """.trimIndent()
        )
        File(projectDir, "src/main/java/sample/Greeter.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package sample;
                public class Greeter {
                    public String greet() { return "hello"; }
                }
                """.trimIndent()
            )
        }
        File(projectDir, "src/main/resources/greeting.txt").apply {
            parentFile.mkdirs()
            writeText("hi\n")
        }
        File(projectDir, "src/test/java/sample/GreeterTest.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package sample;
                import org.junit.jupiter.api.Test;
                import static org.junit.jupiter.api.Assertions.assertEquals;
                public class GreeterTest {
                    @Test
                    void greets() {
                        assertEquals("hello", new Greeter().greet());
                    }
                }
                """.trimIndent()
            )
        }

        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("jar", "test", "-Prewind.auditTaskOverlap=true", "-Prewind.auditCache=true")
            .build()

        val hermeticityFile = File(projectDir, "build/reports/rewind/hermeticity-report.json")
        assertTrue(hermeticityFile.isFile, "Expected hermeticity-report.json\n${result.output}")
        assertTrue(
            result.output.contains("[rewind-diagnose] Hermeticity report: file://${hermeticityFile.canonicalPath}"),
            result.output
        )

        val json = parseJsonObject(hermeticityFile.readText())
        assertEquals("rewind-hermeticity/v1", json["schemaVersion"])
        assertEquals("clean", json["status"], "Expected clean status for standard java project: $json")
        assertEquals("passive", json["mode"])

        @Suppress("UNCHECKED_CAST")
        val summary = json["summary"] as Map<String, Any?>
        assertEquals(0L, summary["totalFindings"])
        assertEquals(0L, summary["taskOverlaps"])
        assertEquals(0L, summary["cacheMissDiagnostics"])
        assertEquals(0L, summary["undeclaredOutputs"])
        assertEquals(0L, summary["cachePoisoningRisks"])
        assertEquals(0L, summary["nonReproducibleArtifacts"])
        assertEquals(0L, summary["orderDependentFailures"])

        @Suppress("UNCHECKED_CAST")
        val taskOverlaps = json["taskOverlaps"] as List<Map<String, Any?>>
        assertTrue(taskOverlaps.isEmpty(), "Expected no taskOverlaps on standard Java build: $taskOverlaps")

        @Suppress("UNCHECKED_CAST")
        val cacheAudit = json["cacheAudit"] as Map<String, Any?>
        assertTrue((cacheAudit["executedCount"] as Long) > 0L, "cacheAudit=$cacheAudit")
        assertEquals(0L, cacheAudit["failedCount"])
    }

    @Test
    fun `detects read_write_unordered_overlap, write_write_overlap, self_read_write_overlap, and ignores sibling files`(@TempDir projectDir: File) {
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"overlap-audit\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                id("dev.rewind.diagnose")
            }

            val sharedDir = layout.buildDirectory.dir("shared")
            val siblingDir = layout.buildDirectory.dir("libs")
            val selfFile = layout.buildDirectory.file("self/data.txt")

            val producer = tasks.register("produceShared") {
                val outFile = sharedDir.map { it.file("payload.txt") }
                outputs.file(outFile)
                doLast {
                    val f = outFile.get().asFile
                    f.parentFile.mkdirs()
                    f.writeText("v1")
                }
            }

            // shouldRunAfter MUST NOT count as an ordering/dependency edge.
            val unorderedConsumer = tasks.register("consumeUnordered") {
                val inFile = sharedDir.map { it.file("payload.txt") }
                val outFile = layout.buildDirectory.file("consumed/out.txt")
                inputs.file(inFile)
                outputs.file(outFile)
                shouldRunAfter(producer)
                doLast {
                    val f = outFile.get().asFile
                    f.parentFile.mkdirs()
                    f.writeText(if (inFile.get().asFile.exists()) inFile.get().asFile.readText() else "missing")
                }
            }

            val writerA = tasks.register("writerAlpha") {
                val outDir = layout.buildDirectory.dir("collision")
                outputs.dir(outDir)
                doLast {
                    outDir.get().asFile.mkdirs()
                    outDir.get().file("a.txt").asFile.writeText("a")
                }
            }

            val writerB = tasks.register("writerBeta") {
                val outFile = layout.buildDirectory.file("collision/b.txt")
                outputs.file(outFile)
                mustRunAfter(writerA)
                doLast {
                    val f = outFile.get().asFile
                    f.parentFile.mkdirs()
                    f.writeText("b")
                }
            }

            val selfOverlap = tasks.register("selfMutate") {
                inputs.file(selfFile)
                outputs.file(selfFile)
                doLast {
                    val f = selfFile.get().asFile
                    f.parentFile.mkdirs()
                    f.writeText("self")
                }
            }

            // Sibling files in the same directory MUST NOT overlap.
            val siblingA = tasks.register("siblingA") {
                val out = siblingDir.map { it.file("a.jar") }
                outputs.file(out)
                doLast {
                    out.get().asFile.apply { parentFile.mkdirs(); writeText("a") }
                }
            }
            val siblingB = tasks.register("siblingB") {
                val out = siblingDir.map { it.file("b.jar") }
                outputs.file(out)
                doLast {
                    out.get().asFile.apply { parentFile.mkdirs(); writeText("b") }
                }
            }

            // Inverted dependency: reader runs BEFORE writer (read_before_write_overlap).
            val earlyReader = tasks.register("earlyReader") {
                val inFile = layout.buildDirectory.file("inverted/data.txt")
                val outFile = layout.buildDirectory.file("inverted-out/res.txt")
                inputs.file(inFile)
                outputs.file(outFile)
                doLast {
                    outFile.get().asFile.apply { parentFile.mkdirs(); writeText("read") }
                }
            }
            val lateWriter = tasks.register("lateWriter") {
                val outFile = layout.buildDirectory.file("inverted/data.txt")
                outputs.file(outFile)
                dependsOn(earlyReader)
                doLast {
                    outFile.get().asFile.apply { parentFile.mkdirs(); writeText("late") }
                }
            }

            tasks.register("auditAll") {
                dependsOn(producer, unorderedConsumer, writerA, writerB, selfOverlap, siblingA, siblingB, lateWriter)
            }
            """.trimIndent()
        )
        File(projectDir, "build/self/data.txt").apply {
            parentFile.mkdirs()
            writeText("init")
        }
        File(projectDir, "build/shared/payload.txt").apply {
            parentFile.mkdirs()
            writeText("init")
        }
        File(projectDir, "build/inverted/data.txt").apply {
            parentFile.mkdirs()
            writeText("init")
        }

        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("auditAll", "-Drewind.auditTaskOverlap=true")
            .buildAndFail()

        val hermeticityFile = File(projectDir, "build/reports/rewind/hermeticity-report.json")
        assertTrue(hermeticityFile.isFile, "Expected hermeticity-report.json\n${result.output}")
        val json = parseJsonObject(hermeticityFile.readText())
        assertEquals("failed", json["status"], "json=$json")

        @Suppress("UNCHECKED_CAST")
        val overlaps = json["taskOverlaps"] as List<Map<String, Any?>>

        val selfFinding = overlaps.firstOrNull { it["kind"] == "self_read_write_overlap" }
        assertNotNull(selfFinding, "Expected self_read_write_overlap in $overlaps")
        assertEquals(":selfMutate", selfFinding!!["producerTask"])
        assertEquals(":selfMutate", selfFinding["consumerTask"])
        assertEquals("self", selfFinding["orderedBy"])
        assertEquals(listOf("build/self/data.txt"), selfFinding["overlappingPaths"])

        val writeWriteFinding = overlaps.firstOrNull { it["kind"] == "write_write_overlap" }
        assertNotNull(writeWriteFinding, "Expected write_write_overlap in $overlaps")
        assertEquals(":writerAlpha", writeWriteFinding!!["producerTask"])
        assertEquals(":writerBeta", writeWriteFinding["consumerTask"])
        assertEquals("mustRunAfter_only", writeWriteFinding["orderedBy"])
        assertEquals(listOf("build/collision/b.txt"), writeWriteFinding["overlappingPaths"])

        val unorderedFinding = overlaps.firstOrNull { it["kind"] == "read_write_unordered_overlap" }
        assertNotNull(unorderedFinding, "Expected read_write_unordered_overlap in $overlaps")
        assertEquals(":produceShared", unorderedFinding!!["producerTask"])
        assertEquals(":consumeUnordered", unorderedFinding["consumerTask"])
        assertEquals("none", unorderedFinding["orderedBy"])
        assertEquals(listOf("build/shared/payload.txt"), unorderedFinding["overlappingPaths"])

        val readBeforeWriteFinding = overlaps.firstOrNull { it["kind"] == "read_before_write_overlap" }
        assertNotNull(readBeforeWriteFinding, "Expected read_before_write_overlap in $overlaps")
        assertEquals(":lateWriter", readBeforeWriteFinding!!["producerTask"])
        assertEquals(":earlyReader", readBeforeWriteFinding["consumerTask"])
        assertEquals("dependsOn", readBeforeWriteFinding["orderedBy"])
        assertEquals(listOf("build/inverted/data.txt"), readBeforeWriteFinding["overlappingPaths"])

        assertTrue(
            overlaps.none {
                it["producerTask"] == ":siblingA" || it["consumerTask"] == ":siblingA" ||
                    it["producerTask"] == ":siblingB" || it["consumerTask"] == ":siblingB"
            },
            "Sibling files in same dir must not be flagged: $overlaps"
        )
    }

    @Test
    fun `configuration cache cold and warm runs preserve overlaps and detect cache miss diagnostics`(@TempDir projectDir: File) {
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"cc-hermeticity\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                id("dev.rewind.diagnose")
            }

            abstract class DynamicInputTask : DefaultTask() {
                @get:InputFile
                abstract val inFile: RegularFileProperty

                @get:OutputFile
                abstract val outFile: RegularFileProperty

                @TaskAction
                fun run() {
                    val f = outFile.get().asFile
                    f.parentFile.mkdirs()
                    f.writeText(inFile.get().asFile.readText())
                }
            }

            val stable = tasks.register("stableTask") {
                val src = file("input.txt")
                val out = layout.buildDirectory.file("stable/out.txt")
                inputs.file(src)
                outputs.file(out)
                doLast {
                    out.get().asFile.apply { parentFile.mkdirs(); writeText(src.readText()) }
                }
            }

            val neverUpToDate = tasks.register("neverUpToDateTask") {
                val out = layout.buildDirectory.file("volatile/out.txt")
                outputs.file(out)
                outputs.upToDateWhen { false }
                doLast {
                    out.get().asFile.apply { parentFile.mkdirs(); writeText("volatile") }
                }
            }

            val changingInput = tasks.register<DynamicInputTask>("changingInputTask") {
                inFile.set(layout.projectDirectory.file("dynamic-input.txt"))
                outFile.set(layout.buildDirectory.file("dynamic/out.txt"))
            }

            val selfOverlap = tasks.register("selfOverlapTask") {
                val f = layout.buildDirectory.file("self/s.txt")
                inputs.file(f)
                outputs.file(f)
                doLast {
                    f.get().asFile.apply { parentFile.mkdirs(); writeText("x") }
                }
            }

            tasks.register("runAll") {
                dependsOn(stable, neverUpToDate, changingInput, selfOverlap)
            }
            """.trimIndent()
        )
        File(projectDir, "input.txt").writeText("hello")
        val dynamicInputFile = File(projectDir, "dynamic-input.txt").apply { writeText("v1") }
        File(projectDir, "build/self/s.txt").apply {
            parentFile.mkdirs()
            writeText("init")
        }

        val hermeticityFile = File(projectDir, "build/reports/rewind/hermeticity-report.json")

        val cold = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "runAll",
                "--configuration-cache",
                "-Prewind.auditTaskOverlap=true",
                "-Prewind.auditCache=true"
            )
            .build()
        assertTrue(cold.output.contains("Configuration cache entry stored."), cold.output)
        assertTrue(hermeticityFile.isFile)
        val coldJson = parseJsonObject(hermeticityFile.readText())
        assertEquals("violations_found", coldJson["status"])
        @Suppress("UNCHECKED_CAST")
        val coldOverlaps = coldJson["taskOverlaps"] as List<Map<String, Any?>>
        assertEquals(1, coldOverlaps.size)
        assertEquals("self_read_write_overlap", coldOverlaps[0]["kind"])

        assertTrue(hermeticityFile.delete())
        dynamicInputFile.writeText("v2")

        val warm = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "runAll",
                "--configuration-cache",
                "-Prewind.auditTaskOverlap=true",
                "-Prewind.auditCache=true"
            )
            .build()
        assertTrue(warm.output.contains("Reusing configuration cache."), warm.output)
        assertTrue(hermeticityFile.isFile, "Warm CC run must still emit hermeticity-report.json\n${warm.output}")

        val warmJson = parseJsonObject(hermeticityFile.readText())
        assertEquals("violations_found", warmJson["status"])

        @Suppress("UNCHECKED_CAST")
        val warmOverlaps = warmJson["taskOverlaps"] as List<Map<String, Any?>>
        assertEquals(1, warmOverlaps.size, "CC warm run must preserve taskOverlaps: $warmOverlaps")
        assertEquals("self_read_write_overlap", warmOverlaps[0]["kind"])
        assertEquals(":selfOverlapTask", warmOverlaps[0]["producerTask"])

        @Suppress("UNCHECKED_CAST")
        val cacheAudit = warmJson["cacheAudit"] as Map<String, Any?>
        @Suppress("UNCHECKED_CAST")
        val tasksList = cacheAudit["tasks"] as List<Map<String, Any?>>
        val stableRecord = tasksList.first { it["taskPath"] == ":stableTask" }
        assertEquals("UP-TO-DATE", stableRecord["outcome"])

        val neverRecord = tasksList.first { it["taskPath"] == ":neverUpToDateTask" }
        assertEquals("EXECUTED", neverRecord["outcome"])
        @Suppress("UNCHECKED_CAST")
        val neverReasons = neverRecord["executionReasons"] as List<String>
        assertTrue(neverReasons.any { it.contains("upToDateWhen is false") }, "reasons=$neverReasons")

        val dynamicRecord = tasksList.first { it["taskPath"] == ":changingInputTask" }
        assertEquals("EXECUTED", dynamicRecord["outcome"])
        @Suppress("UNCHECKED_CAST")
        val dynamicReasons = dynamicRecord["executionReasons"] as List<String>
        assertTrue(dynamicReasons.any { it.contains("has changed") }, "reasons=$dynamicReasons")

        @Suppress("UNCHECKED_CAST")
        val diagnostics = cacheAudit["notUpToDateOnRerun"] as List<Map<String, Any?>>
        val diagPaths = diagnostics.map { it["taskPath"] }.toSet()
        assertTrue(diagPaths.contains(":neverUpToDateTask"), "diagnostics=$diagnostics")
        assertTrue(diagPaths.contains(":changingInputTask"), "diagnostics=$diagnostics")
        assertFalse(diagPaths.contains(":stableTask"), "diagnostics=$diagnostics")

        @Suppress("UNCHECKED_CAST")
        val summary = warmJson["summary"] as Map<String, Any?>
        assertEquals(1L, summary["taskOverlaps"])
        assertTrue((summary["cacheMissDiagnostics"] as Long) >= 2L, "summary=$summary")
    }

    @Test
    fun `succeeding build with ordered overlaps reports violations_found and rewindAuditBuild skips report`(@TempDir projectDir: File) {
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"ordered-overlap\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                id("dev.rewind.diagnose")
            }

            val writerA = tasks.register("writerA") {
                val outDir = layout.buildDirectory.dir("shared-out")
                outputs.dir(outDir)
                doLast {
                    outDir.get().asFile.mkdirs()
                    outDir.get().file("a.txt").asFile.writeText("a")
                }
            }

            val writerB = tasks.register("writerB") {
                val outFile = layout.buildDirectory.file("shared-out/b.txt")
                outputs.file(outFile)
                mustRunAfter(writerA)
                doLast {
                    outFile.get().asFile.apply { parentFile.mkdirs(); writeText("b") }
                }
            }

            tasks.register("all") {
                dependsOn(writerA, writerB)
            }

            tasks.register("rewindAuditBuild") {
                doLast { println("AUDIT_TASK_OK") }
            }
            """.trimIndent()
        )

        val hermeticityFile = File(projectDir, "build/reports/rewind/hermeticity-report.json")
        val buildResult = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("all", "-Prewind.auditTaskOverlap=true")
            .build()
        assertTrue(hermeticityFile.isFile, buildResult.output)
        val json = parseJsonObject(hermeticityFile.readText())
        assertEquals("violations_found", json["status"])

        @Suppress("UNCHECKED_CAST")
        val overlaps = json["taskOverlaps"] as List<Map<String, Any?>>
        assertEquals(1, overlaps.size)
        assertEquals("write_write_overlap", overlaps[0]["kind"])
        assertEquals("mustRunAfter_only", overlaps[0]["orderedBy"])

        assertTrue(hermeticityFile.delete())
        val skipResult = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("rewindAuditBuild", "-Prewind.auditTaskOverlap=true", "-Prewind.auditCache=true")
            .build()
        assertTrue(skipResult.output.contains("AUDIT_TASK_OK"), skipResult.output)
        assertFalse(hermeticityFile.exists(), "rewindAuditBuild must skip passive hermeticity-report.json")
    }

    @Test
    fun `failing testng test writes structured test failure report`(@TempDir projectDir: File) {
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"failing-testng-test\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.diagnose")
            }
            repositories {
                mavenCentral()
            }
            dependencies {
                testImplementation("org.testng:testng:7.10.2")
            }
            tasks.test {
                useTestNG()
            }
            """.trimIndent()
        )
        File(projectDir, "src/test/java/sample/FailingTestNGTest.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package sample;
                import org.testng.annotations.Test;
                import static org.testng.Assert.assertEquals;
                public class FailingTestNGTest {
                    @Test
                    public void shouldFailTestNG() {
                        assertEquals(2, 1, "testng mismatch");
                    }
                }
                """.trimIndent()
            )
        }

        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("test", "-Prewind.seed=42")
            .buildAndFail()

        val reportFile = File(projectDir, "build/reports/rewind/failure-report.json")
        assertTrue(reportFile.isFile, "Expected failure-report.json to be written\n${result.output}")

        val json = parseJsonObject(reportFile.readText())
        assertEquals("rewind-diagnose/v1", json["schemaVersion"])
        assertEquals("failed", json["status"])
        assertEquals("test_failure", json["kind"])
        assertEquals("42", json["rewindSeed"])

        @Suppress("UNCHECKED_CAST")
        val failedTests = json["failedTests"] as List<Map<String, Any?>>
        assertEquals(1, failedTests.size)
        val failedTest = failedTests[0]
        assertEquals(":test", failedTest["taskPath"])
        assertEquals("sample.FailingTestNGTest", failedTest["className"])
        assertEquals("shouldFailTestNG", failedTest["methodName"])
        assertEquals("java.lang.AssertionError", failedTest["exceptionClass"])
        val msg = failedTest["message"] as? String ?: ""
        assertTrue(msg.contains("testng mismatch"), "Unexpected message: $msg")

        val xmlPath = failedTest["junitXmlPath"] as? String
        assertNotNull(xmlPath, "Expected junitXmlPath to be populated")
        assertTrue(File(xmlPath!!).isFile, "Expected junitXmlPath to exist: $xmlPath")
    }

    @Test
    fun `explainCache records fingerprints on run 1 and explains misses on run 2`(@TempDir projectDir: File) {
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"explain-cache-test\"\n")
        val modeFile = File(projectDir, "mode.txt").apply { writeText("v1") }
        val changingInput = File(projectDir, "inputs/changing.txt").apply {
            parentFile.mkdirs()
            writeText("alpha")
        }
        File(projectDir, "inputs/stable.txt").apply {
            parentFile.mkdirs()
            writeText("constant")
        }

        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                id("dev.rewind.diagnose")
            }

            tasks.register("stableTask") {
                val src = layout.projectDirectory.file("inputs/stable.txt")
                val out = layout.buildDirectory.file("stable/out.txt")
                inputs.file(src)
                inputs.property("mode", "fixed")
                outputs.file(out)
                doLast {
                    out.get().asFile.apply { parentFile.mkdirs(); writeText(src.asFile.readText()) }
                }
            }

            tasks.register("changingTask") {
                val src = layout.projectDirectory.file("inputs/changing.txt")
                val out = layout.buildDirectory.file("changing/out.txt")
                val currentMode = file("mode.txt").readText().trim()
                inputs.file(src)
                inputs.property("mode", currentMode)
                inputs.property("leakedProjectPath", projectDir.absolutePath)
                outputs.file(out)
                doLast {
                    out.get().asFile.apply {
                        parentFile.mkdirs()
                        writeText(src.asFile.readText() + ":" + currentMode)
                    }
                }
            }

            tasks.register("runAll") {
                dependsOn("stableTask", "changingTask")
            }
            """.trimIndent()
        )

        val reportsDir = File(projectDir, "build/reports/rewind")
        val fingerprintsFile = File(reportsDir, "cache-fingerprints.json")
        val fingerprintsPrevFile = File(reportsDir, "cache-fingerprints.prev.json")
        val explainFile = File(reportsDir, "cache-explain.json")
        val hermeticityFile = File(reportsDir, "hermeticity-report.json")

        val run1 = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("runAll", "-Prewind.explainCache=true")
            .build()

        assertTrue(fingerprintsFile.isFile, "Run 1 must write cache-fingerprints.json\n${run1.output}")
        assertFalse(explainFile.exists(), "Run 1 must NOT write cache-explain.json\n${run1.output}")
        assertFalse(fingerprintsPrevFile.exists(), "Run 1 must NOT write cache-fingerprints.prev.json")
        assertFalse(hermeticityFile.exists(), "explainCache alone must NOT write hermeticity-report.json")

        val fpJson = parseJsonObject(fingerprintsFile.readText())
        assertEquals("rewind-cache-fingerprints/v1", fpJson["schemaVersion"])
        @Suppress("UNCHECKED_CAST")
        val fpTasks = fpJson["tasks"] as List<Map<String, Any?>>
        val changingFp = fpTasks.first { it["taskPath"] == ":changingTask" }
        @Suppress("UNCHECKED_CAST")
        val fpInputFiles = changingFp["inputFiles"] as List<Map<String, Any?>>
        assertEquals(listOf("inputs/changing.txt"), fpInputFiles.map { it["path"] })
        assertTrue((fpInputFiles[0]["sha256"] as String).startsWith("sha256:"))
        @Suppress("UNCHECKED_CAST")
        val fpProps = changingFp["inputProperties"] as Map<String, Any?>
        assertEquals("v1", fpProps["mode"])

        // Modify input file and input property for Run 2; leave stableTask untouched.
        changingInput.writeText("beta")
        modeFile.writeText("v2")

        val run2 = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("runAll", "-Prewind.explainCache=true")
            .build()

        assertTrue(fingerprintsFile.isFile)
        assertTrue(fingerprintsPrevFile.isFile, "Run 2 must save cache-fingerprints.prev.json")
        assertTrue(explainFile.isFile, "Run 2 must write cache-explain.json\n${run2.output}")
        assertFalse(hermeticityFile.exists(), "explainCache alone must NOT write hermeticity-report.json")
        assertTrue(
            run2.output.contains("[rewind-diagnose] Cache explain report: file://${explainFile.canonicalPath}"),
            run2.output
        )

        val explainJson = parseJsonObject(explainFile.readText())
        assertEquals("rewind-cache-explain/v1", explainJson["schemaVersion"])
        assertEquals("cache_misses_explained", explainJson["status"])

        @Suppress("UNCHECKED_CAST")
        val summary = explainJson["summary"] as Map<String, Any?>
        assertEquals(1L, summary["upToDateCount"])
        assertEquals(1L, summary["executedCount"])
        assertEquals(1L, summary["explainedMissCount"])
        assertEquals(1L, summary["changedInputFilesCount"])
        assertEquals(1L, summary["changedInputPropertiesCount"])
        assertEquals(1L, summary["absolutePathLeaksCount"])

        @Suppress("UNCHECKED_CAST")
        val misses = explainJson["cacheMisses"] as List<Map<String, Any?>>
        assertEquals(1, misses.size, "UP-TO-DATE :stableTask must not appear in cacheMisses: $misses")
        val miss = misses[0]
        assertEquals(":changingTask", miss["taskPath"])
        assertEquals("EXECUTED", miss["outcome"])
        assertEquals("input_changed", miss["missKind"])

        @Suppress("UNCHECKED_CAST")
        val changedFiles = miss["changedInputFiles"] as List<Map<String, Any?>>
        assertEquals(1, changedFiles.size)
        assertEquals("inputs/changing.txt", changedFiles[0]["path"])
        assertEquals("content_changed", changedFiles[0]["changeKind"])

        @Suppress("UNCHECKED_CAST")
        val changedProps = miss["changedInputProperties"] as List<Map<String, Any?>>
        assertEquals(1, changedProps.size)
        assertEquals("mode", changedProps[0]["key"])
        assertEquals("changed", changedProps[0]["changeKind"])
        assertEquals("v1", changedProps[0]["previousValue"])
        assertEquals("v2", changedProps[0]["currentValue"])

        @Suppress("UNCHECKED_CAST")
        val leaks = miss["absolutePathLeaks"] as List<Map<String, Any?>>
        assertEquals(1, leaks.size)
        assertEquals("leakedProjectPath", leaks[0]["propertyKey"])
        assertEquals("project_dir", leaks[0]["matchedKind"])
    }

    @Test
    fun `auditConfigLeaks flags absolute path inputs, dynamic versions, disabled upToDateWhen, and missing outputs`(@TempDir projectDir: File) {
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"config-leaks-test\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.diagnose")
            }

            dependencies {
                implementation("com.example:plus-lib:1.+")
                implementation("com.example:latest-lib:latest.release")
                implementation("com.example:snap-lib:2.0.0-SNAPSHOT")
                implementation("com.example:pinned-semver:1.2.3+build.4")
            }

            tasks.register("leakyInputsTask") {
                val out = layout.buildDirectory.file("leaky/out.txt")
                inputs.property("projDir", projectDir.absolutePath)
                inputs.property("tmpDir", System.getProperty("java.io.tmpdir"))
                inputs.property("homeDir", System.getProperty("user.home"))
                outputs.file(out)
                doLast {
                    out.get().asFile.apply { parentFile.mkdirs(); writeText("ok") }
                }
            }

            tasks.register("disabledUpToDateTask") {
                val out = layout.buildDirectory.file("noupdate/out.txt")
                outputs.file(out)
                outputs.upToDateWhen { false }
                doLast {
                    out.get().asFile.apply { parentFile.mkdirs(); writeText("ok") }
                }
            }

            tasks.register("noOutputsTask") {
                doLast {
                    println("no outputs")
                }
            }

            tasks.register("auditLeaks") {
                dependsOn("leakyInputsTask", "disabledUpToDateTask", "noOutputsTask")
            }
            """.trimIndent()
        )

        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("auditLeaks", "-Prewind.auditConfigLeaks=true")
            .build()

        val hermeticityFile = File(projectDir, "build/reports/rewind/hermeticity-report.json")
        assertTrue(hermeticityFile.isFile, "Expected hermeticity-report.json\n${result.output}")

        val json = parseJsonObject(hermeticityFile.readText())
        assertEquals("violations_found", json["status"], "json=$json")

        @Suppress("UNCHECKED_CAST")
        val configLeaks = json["configLeaks"] as List<Map<String, Any?>>
        assertTrue(configLeaks.isNotEmpty(), "Expected configLeaks findings: $json")

        // 1. Dynamic dependency versions (and SemVer 1.2.3+build.4 must NOT be flagged)
        val depFindings = configLeaks.filter { it["kind"] == "dynamic_dependency_version" }
        val flaggedDeps = depFindings.map { it["dependency"] as String }.toSet()
        assertTrue(flaggedDeps.contains("com.example:plus-lib:1.+"), "depFindings=$depFindings")
        assertTrue(flaggedDeps.contains("com.example:latest-lib:latest.release"), "depFindings=$depFindings")
        assertTrue(flaggedDeps.contains("com.example:snap-lib:2.0.0-SNAPSHOT"), "depFindings=$depFindings")
        assertFalse(flaggedDeps.any { it.contains("pinned-semver") }, "SemVer +meta must not be flagged: $depFindings")

        // 2. Absolute path input properties
        val pathFindings = configLeaks.filter { it["kind"] == "absolute_path_input_property" }
        val pathKindsByProp = pathFindings.associate { it["propertyKey"] to it["matchedKind"] }
        assertEquals("project_dir", pathKindsByProp["projDir"], "pathFindings=$pathFindings")
        assertEquals("tmp_dir", pathKindsByProp["tmpDir"], "pathFindings=$pathFindings")
        assertEquals("user_home", pathKindsByProp["homeDir"], "pathFindings=$pathFindings")

        // 3. upToDateWhen disabled
        val upToDateFindings = configLeaks.filter { it["kind"] == "up_to_date_disabled" }
        assertEquals(1, upToDateFindings.size, "upToDateFindings=$upToDateFindings")
        assertEquals(":disabledUpToDateTask", upToDateFindings[0]["taskPath"])

        // 4. missing_task_outputs
        val missingOutFindings = configLeaks.filter { it["kind"] == "missing_task_outputs" }
        assertEquals(1, missingOutFindings.size, "missingOutFindings=$missingOutFindings")
        assertEquals(":noOutputsTask", missingOutFindings[0]["taskPath"])
        assertEquals("warning", missingOutFindings[0]["severity"])

        @Suppress("UNCHECKED_CAST")
        val summary = json["summary"] as Map<String, Any?>
        assertEquals(configLeaks.size.toLong(), summary["configLeaks"])
        assertTrue((summary["totalFindings"] as Long) >= configLeaks.size.toLong())
    }

    @Test
    fun `auditConfigLeaks on standard java project reports clean with zero false positives`(@TempDir projectDir: File) {
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"clean-config-leaks\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.diagnose")
            }
            repositories {
                mavenCentral()
            }
            dependencies {
                testImplementation("org.junit.jupiter:junit-jupiter:5.11.3")
                testRuntimeOnly("org.junit.platform:junit-platform-launcher")
            }
            tasks.test {
                useJUnitPlatform()
            }
            """.trimIndent()
        )
        File(projectDir, "src/main/java/sample/App.java").apply {
            parentFile.mkdirs()
            writeText("package sample; public class App { public int v() { return 1; } }\n")
        }
        File(projectDir, "src/main/resources/app.properties").apply {
            parentFile.mkdirs()
            writeText("k=v\n")
        }
        File(projectDir, "src/test/java/sample/AppTest.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package sample;
                import org.junit.jupiter.api.Test;
                import static org.junit.jupiter.api.Assertions.assertEquals;
                public class AppTest {
                    @Test
                    void ok() {
                        assertEquals(1, new App().v());
                    }
                }
                """.trimIndent()
            )
        }

        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("jar", "test", "-Prewind.auditConfigLeaks=true")
            .build()

        val hermeticityFile = File(projectDir, "build/reports/rewind/hermeticity-report.json")
        assertTrue(hermeticityFile.isFile, "Expected hermeticity-report.json\n${result.output}")

        val json = parseJsonObject(hermeticityFile.readText())
        assertEquals("clean", json["status"], "Expected clean status on standard java build: $json")
        @Suppress("UNCHECKED_CAST")
        val configLeaks = json["configLeaks"] as List<Map<String, Any?>>
        assertTrue(configLeaks.isEmpty(), "Expected zero configLeaks on standard Java build: $configLeaks")

        @Suppress("UNCHECKED_CAST")
        val summary = json["summary"] as Map<String, Any?>
        assertEquals(0L, summary["configLeaks"])
        assertEquals(0L, summary["totalFindings"])
    }

    @Test
    fun `auditConfigLeaks ignores Rewind injected properties and JavaToolchain properties while catching real leaks`(@TempDir projectDir: File) {
        val pbProject = ProjectBuilder.builder().withProjectDir(projectDir).build()
        val fakeJdkDir = File(System.getProperty("user.home"), ".gradle/jdks/temurin-17")
        val fakeManifest = File(projectDir, "build/reports/rewind/test-inputs/integrationTest.txt").apply {
            parentFile.mkdirs()
            writeText("/tmp/in\n")
        }
        val fakeIoOut = File(projectDir, "build/reports/rewind/task-io/integrationTest.json").apply {
            parentFile.mkdirs()
            writeText("{}\n")
        }
        val fakeTracerJar = File(projectDir, "build/rewind/rewind-io-tracer.jar").apply {
            parentFile.mkdirs()
            writeText("jar")
        }

        val testTask = pbProject.tasks.register("integrationTest", GradleTestTask::class.java) {
            jvmArgs(
                "-Xbootclasspath/a:${fakeTracerJar.absolutePath}",
                "-Drewind.declaredTestInputs=${fakeManifest.absolutePath}",
                "-Drewind.taskIoOutput=${fakeIoOut.absolutePath}",
                "-Drewind.taskIoManifest=${fakeIoOut.absolutePath}"
            )
            systemProperty("rewind.declaredTestInputs", fakeManifest.absolutePath)
            systemProperty("rewind.taskIoOutput", fakeIoOut.absolutePath)
            inputs.property("rewind.declaredTestInputs", fakeManifest.absolutePath)
            inputs.property("rewind.taskIoOutput", fakeIoOut.absolutePath)
            inputs.property("javaLauncher", "DefaultJavaLauncher(${fakeJdkDir.absolutePath})")
            inputs.property("javaLauncher.metadata.installationPath", pbProject.layout.projectDirectory.dir(fakeJdkDir.absolutePath))
            inputs.property("metadata.installationPath", fakeJdkDir.absolutePath)
            inputs.property("javaCompiler", "DefaultJavaCompiler(${fakeJdkDir.absolutePath})")
            inputs.property("javaCompiler.metadata.installationPath", fakeJdkDir.absolutePath)
        }.get()

        val cleanPropsFindings = RewindDiagnoseConfigLeakAnalyzer.inspectTaskInputProperties(testTask, projectDir)
        val cleanNormalizerFindings = RewindDiagnoseConfigLeakAnalyzer.inspectTaskInputNormalizersAndValues(testTask, projectDir)
        assertTrue(cleanPropsFindings.isEmpty(), "Expected no property leak findings: $cleanPropsFindings")
        assertTrue(cleanNormalizerFindings.isEmpty(), "Expected no normalizer/value leak findings: $cleanNormalizerFindings")

        val sanitizedExecArgs = RewindCacheExplainAnalyzer.sanitizeForLeakCheck(
            "[-Xbootclasspath/a:${fakeTracerJar.absolutePath}, -Drewind.declaredTestInputs=${fakeManifest.absolutePath}, -Drewind.taskIoOutput=${fakeIoOut.absolutePath}]",
            isTestTask = false
        )
        assertFalse(sanitizedExecArgs.contains(projectDir.absolutePath.replace('\\', '/')), "sanitized=$sanitizedExecArgs")

        // Real leak alongside Rewind flags must still be detected
        testTask.inputs.property("userLeak", projectDir.absolutePath)
        testTask.jvmArgs("-Duser.bad=/tmp/real-user-leak")
        val realFindings = RewindDiagnoseConfigLeakAnalyzer.inspectTaskInputProperties(testTask, projectDir)
        val flaggedKeys = realFindings.mapNotNull { it.propertyKey }.toSet()
        assertTrue("userLeak" in flaggedKeys, "Expected userLeak in $realFindings")
        assertTrue(
            "systemProperties" in flaggedKeys || "allJvmArgs" in flaggedKeys || "jvmArgs" in flaggedKeys,
            "Expected systemProperties/jvmArgs leak in $realFindings"
        )
        assertFalse("rewind.declaredTestInputs" in flaggedKeys, "Unexpected rewind key in $realFindings")
        assertFalse("javaLauncher.metadata.installationPath" in flaggedKeys, "Unexpected toolchain key in $realFindings")
    }

    @Test
    fun `auditConfigLeaks on Java project with toolchain reports clean with zero false positives`(@TempDir projectDir: File) {
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"toolchain-config-leaks\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.diagnose")
            }
            java {
                toolchain {
                    languageVersion.set(JavaLanguageVersion.of(17))
                }
            }
            repositories {
                mavenCentral()
            }
            dependencies {
                testImplementation("org.junit.jupiter:junit-jupiter:5.11.3")
                testRuntimeOnly("org.junit.platform:junit-platform-launcher")
            }
            tasks.test {
                useJUnitPlatform()
            }
            """.trimIndent()
        )
        File(projectDir, "src/main/java/sample/App.java").apply {
            parentFile.mkdirs()
            writeText("package sample; public class App { public int v() { return 1; } }\n")
        }
        File(projectDir, "src/test/java/sample/AppTest.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package sample;
                import org.junit.jupiter.api.Test;
                import static org.junit.jupiter.api.Assertions.assertEquals;
                public class AppTest {
                    @Test
                    void ok() {
                        assertEquals(1, new App().v());
                    }
                }
                """.trimIndent()
            )
        }

        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("jar", "test", "-Prewind.auditConfigLeaks=true")
            .build()

        val hermeticityFile = File(projectDir, "build/reports/rewind/hermeticity-report.json")
        assertTrue(hermeticityFile.isFile, "Expected hermeticity-report.json\n${result.output}")
        val json = parseJsonObject(hermeticityFile.readText())
        assertEquals("clean", json["status"], "Expected clean status on toolchain Java build: $json")
        @Suppress("UNCHECKED_CAST")
        val configLeaks = json["configLeaks"] as List<Map<String, Any?>>
        assertTrue(configLeaks.isEmpty(), "Expected zero configLeaks on toolchain Java build: $configLeaks")
    }

    @Test
    fun `auditConfigLeaks ignores worker tmpdir and Rewind DefaultFileSystemProvider while catching custom provider and real leaks`(@TempDir projectDir: File) {
        val pbProject = ProjectBuilder.builder().withProjectDir(projectDir).build()
        val workerTmpDir = File(projectDir, "build/tmp/test/work").apply { mkdirs() }
        val rewindProvider = "dev.rewind.gradle.tracer.RewindTaskIoFileSystemProvider"

        val testTask = pbProject.tasks.register("integrationTest", GradleTestTask::class.java) {
            jvmArgs(
                "-Dorg.gradle.internal.worker.tmpdir=${workerTmpDir.absolutePath}",
                "-Djava.nio.file.spi.DefaultFileSystemProvider=$rewindProvider"
            )
            systemProperty("org.gradle.internal.worker.tmpdir", workerTmpDir)
            systemProperty("java.nio.file.spi.DefaultFileSystemProvider", rewindProvider)
            inputs.property("org.gradle.internal.worker.tmpdir", workerTmpDir)
            inputs.property("systemProperties.org.gradle.internal.worker.tmpdir", workerTmpDir.absolutePath)
        }.get()

        val cleanPropsFindings = RewindDiagnoseConfigLeakAnalyzer.inspectTaskInputProperties(testTask, projectDir)
        val cleanNormalizerFindings = RewindDiagnoseConfigLeakAnalyzer.inspectTaskInputNormalizersAndValues(testTask, projectDir)
        assertTrue(cleanPropsFindings.isEmpty(), "Expected no property leak findings: $cleanPropsFindings")
        assertTrue(cleanNormalizerFindings.isEmpty(), "Expected no normalizer/value leak findings: $cleanNormalizerFindings")

        assertTrue(RewindCacheExplainAnalyzer.isRewindInternalPropertyKey("org.gradle.internal.worker.tmpdir"))
        assertTrue(RewindCacheExplainAnalyzer.isRewindInternalPropertyKey("systemProperties.org.gradle.internal.worker.tmpdir"))
        assertTrue(RewindCacheExplainAnalyzer.isRewindInternalMapEntry("java.nio.file.spi.DefaultFileSystemProvider", rewindProvider))
        assertFalse(RewindCacheExplainAnalyzer.isRewindInternalMapEntry("java.nio.file.spi.DefaultFileSystemProvider", "com.example.CustomFsProvider"))

        val sanitized = RewindCacheExplainAnalyzer.sanitizeForLeakCheck(
            "[-Dorg.gradle.internal.worker.tmpdir=${workerTmpDir.absolutePath}, -Djava.nio.file.spi.DefaultFileSystemProvider=$rewindProvider, {org.gradle.internal.worker.tmpdir=${workerTmpDir.absolutePath}, java.nio.file.spi.DefaultFileSystemProvider=$rewindProvider}]",
            isTestTask = true
        )
        assertFalse(sanitized.contains(projectDir.absolutePath.replace('\\', '/')), "sanitized=$sanitized")
        assertFalse(sanitized.contains("dev.rewind."), "sanitized=$sanitized")

        val customPreserved = RewindCacheExplainAnalyzer.sanitizeForLeakCheck(
            "[-Djava.nio.file.spi.DefaultFileSystemProvider=com.example.CustomFsProvider, -Duser.bad=/tmp/real-leak]",
            isTestTask = true
        )
        assertTrue(customPreserved.contains("com.example.CustomFsProvider"), "customPreserved=$customPreserved")
        assertTrue(customPreserved.contains("/tmp/real-leak"), "customPreserved=$customPreserved")

        // Real leak / custom non-Rewind provider alongside Rewind properties must still be caught
        testTask.systemProperty("java.nio.file.spi.DefaultFileSystemProvider", "com.example.CustomFsProvider")
        testTask.systemProperty("customLeak", workerTmpDir)
        val realPropFindings = RewindDiagnoseConfigLeakAnalyzer.inspectTaskInputProperties(testTask, projectDir)
        val realNormalizerFindings = RewindDiagnoseConfigLeakAnalyzer.inspectTaskInputNormalizersAndValues(testTask, projectDir)
        assertTrue(
            realPropFindings.any { it.kind == "absolute_path_input_property" && it.propertyKey == "systemProperties" },
            "Expected systemProperties leak in $realPropFindings"
        )
        assertTrue(
            realNormalizerFindings.any { it.kind == "file_declared_as_value_input" && it.propertyKey == "systemProperties" },
            "Expected file_declared_as_value_input for customLeak in $realNormalizerFindings"
        )
    }

    @Test
    fun `compiled plugin classes target Java 11 bytecode`() {
        val classes = listOf(
            RewindDiagnosePlugin::class.java,
            RewindDiagnoseService::class.java,
            RewindDiagnoseHangAnalyzer::class.java
        )
        for (clazz in classes) {
            val resName = clazz.simpleName + ".class"
            val bytes = clazz.getResourceAsStream(resName)?.use { it.readBytes() }
            assertNotNull(bytes, "Expected class bytes for ${clazz.name}")
            val raw = bytes!!
            assertTrue(raw.size >= 8, "Class file too small for ${clazz.name}")
            assertEquals(0xCA.toByte(), raw[0])
            assertEquals(0xFE.toByte(), raw[1])
            assertEquals(0xBA.toByte(), raw[2])
            assertEquals(0xBE.toByte(), raw[3])
            val majorVersion = ((raw[6].toInt() and 0xFF) shl 8) or (raw[7].toInt() and 0xFF)
            assertEquals(55, majorVersion, "Expected Java 11 (major 55) bytecode for ${clazz.name}, got $majorVersion")
        }
    }

    @Test
    fun `processLedger records Exec and Test tasks including under configuration cache`(@TempDir projectDir: File) {
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"process-ledger-test\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.diagnose")
            }
            repositories {
                mavenCentral()
            }
            dependencies {
                testImplementation("org.junit.jupiter:junit-jupiter:5.11.3")
                testRuntimeOnly("org.junit.platform:junit-platform-launcher")
            }
            tasks.test {
                useJUnitPlatform()
                jvmArgs("-Drewind.ledger.marker=yes")
            }
            val passExec = tasks.register<Exec>("passingExec") {
                commandLine("sh", "-c", "true")
            }
            tasks.register<Exec>("failingExec") {
                dependsOn(passExec)
                commandLine("sh", "-c", "exit 42")
            }
            """.trimIndent()
        )
        File(projectDir, "src/test/java/sample/LedgerFailTest.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package sample;
                import org.junit.jupiter.api.Test;
                import static org.junit.jupiter.api.Assertions.fail;
                public class LedgerFailTest {
                    @Test
                    void failsWithStderr() {
                        System.err.println("stderr marker from LedgerFailTest");
                        fail("ledger test boom");
                    }
                }
                """.trimIndent()
            )
        }

        val reportFile = File(projectDir, "build/reports/rewind/failure-report.json")

        // 1. Failing Exec task (with passingExec upstream)
        val execRes = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("failingExec")
            .buildAndFail()
        assertTrue(reportFile.isFile, execRes.output)
        val execJson = parseJsonObject(reportFile.readText())
        assertEquals("rewind-diagnose/v1", execJson["schemaVersion"])
        assertNull(execJson["hangAnalysis"], "Normal Exec failure must leave hangAnalysis null: $execJson")

        @Suppress("UNCHECKED_CAST")
        val execLedger = execJson["processLedger"] as List<Map<String, Any?>>
        val passEntry = execLedger.firstOrNull { it["taskPath"] == ":passingExec" }
        assertNotNull(passEntry, "Expected :passingExec in processLedger=$execLedger")
        assertEquals("Exec", passEntry!!["taskType"])
        assertEquals(0L, passEntry["exitCode"])
        assertEquals(false, passEntry["failed"])
        assertEquals(listOf("sh", "-c", "true"), passEntry["argv"])
        assertEquals(projectDir.canonicalPath, File(passEntry["cwd"] as String).canonicalPath)

        val failEntry = execLedger.firstOrNull { it["taskPath"] == ":failingExec" }
        assertNotNull(failEntry, "Expected :failingExec in processLedger=$execLedger")
        assertEquals("Exec", failEntry!!["taskType"])
        assertEquals(42L, failEntry["exitCode"])
        assertNull(failEntry["signal"])
        assertEquals(true, failEntry["failed"])
        assertEquals(listOf("sh", "-c", "exit 42"), failEntry["argv"])
        assertEquals(projectDir.canonicalPath, File(failEntry["cwd"] as String).canonicalPath)
        @Suppress("UNCHECKED_CAST")
        val execStderrTail = failEntry["stderrTail"] as List<String>
        assertTrue(execStderrTail.any { it.contains("42") }, "execStderrTail=$execStderrTail")

        // 2. Failing Test task under --configuration-cache (cold and warm)
        assertTrue(reportFile.delete())
        val coldTest = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("test", "--configuration-cache")
            .buildAndFail()
        assertTrue(coldTest.output.contains("Configuration cache entry stored."), coldTest.output)
        assertTrue(reportFile.isFile)
        val coldJson = parseJsonObject(reportFile.readText())
        @Suppress("UNCHECKED_CAST")
        val coldLedger = coldJson["processLedger"] as List<Map<String, Any?>>
        val coldTestEntry = coldLedger.firstOrNull { it["taskPath"] == ":test" }
        assertNotNull(coldTestEntry, "Expected :test in cold processLedger=$coldLedger")
        assertEquals("Test", coldTestEntry!!["taskType"])
        assertEquals(true, coldTestEntry["failed"])
        @Suppress("UNCHECKED_CAST")
        val coldArgv = coldTestEntry["argv"] as List<String>
        assertTrue(coldArgv.isNotEmpty() && coldArgv.size <= 32, "coldArgv=$coldArgv")
        assertTrue(coldArgv.contains("-Drewind.ledger.marker=yes"), "coldArgv=$coldArgv")
        assertFalse(coldArgv.contains("-cp") || coldArgv.contains("-classpath"), "coldArgv=$coldArgv")
        assertNotNull(coldTestEntry["cwd"])
        @Suppress("UNCHECKED_CAST")
        val coldStderr = coldTestEntry["stderrTail"] as List<String>
        assertTrue(coldStderr.any { it.contains("stderr marker from LedgerFailTest") }, "coldStderr=$coldStderr")

        assertTrue(reportFile.delete())
        val warmTest = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("test", "--configuration-cache", "--rerun-tasks")
            .buildAndFail()
        assertTrue(warmTest.output.contains("Reusing configuration cache."), warmTest.output)
        assertTrue(reportFile.isFile, warmTest.output)
        val warmJson = parseJsonObject(reportFile.readText())
        @Suppress("UNCHECKED_CAST")
        val warmLedger = warmJson["processLedger"] as List<Map<String, Any?>>
        val warmTestEntry = warmLedger.firstOrNull { it["taskPath"] == ":test" }
        assertNotNull(warmTestEntry, "Expected :test in warm processLedger=$warmLedger")
        assertEquals("Test", warmTestEntry!!["taskType"])
        assertEquals(true, warmTestEntry["failed"])
        @Suppress("UNCHECKED_CAST")
        val warmArgv = warmTestEntry["argv"] as List<String>
        assertTrue(warmArgv.contains("-Drewind.ledger.marker=yes"), "warmArgv=$warmArgv")
        @Suppress("UNCHECKED_CAST")
        val warmStderr = warmTestEntry["stderrTail"] as List<String>
        assertTrue(warmStderr.any { it.contains("stderr marker from LedgerFailTest") }, "warmStderr=$warmStderr")
        assertNull(warmJson["hangAnalysis"], "Normal Test failure must leave hangAnalysis null: $warmJson")
    }

    @Suppress("UNCHECKED_CAST")
    private fun parseJsonObject(text: String): Map<String, Any?> = JsonParser(text).parseObject()

    private class JsonParser(private val src: String) {
        private var pos = 0

        fun parseObject(): Map<String, Any?> {
            skipWs()
            expect('{')
            val map = LinkedHashMap<String, Any?>()
            skipWs()
            if (peek() == '}') {
                pos++
                return map
            }
            while (true) {
                skipWs()
                val key = parseString()
                skipWs()
                expect(':')
                skipWs()
                map[key] = parseValue()
                skipWs()
                when (peek()) {
                    ',' -> pos++
                    '}' -> {
                        pos++
                        return map
                    }
                    else -> error("Expected ',' or '}' at $pos in $src")
                }
            }
        }

        private fun parseArray(): List<Any?> {
            expect('[')
            val list = ArrayList<Any?>()
            skipWs()
            if (peek() == ']') {
                pos++
                return list
            }
            while (true) {
                skipWs()
                list.add(parseValue())
                skipWs()
                when (peek()) {
                    ',' -> pos++
                    ']' -> {
                        pos++
                        return list
                    }
                    else -> error("Expected ',' or ']' at $pos in $src")
                }
            }
        }

        private fun parseValue(): Any? {
            skipWs()
            return when (val ch = peek()) {
                '{' -> parseObject()
                '[' -> parseArray()
                '"' -> parseString()
                't' -> {
                    require(src.startsWith("true", pos))
                    pos += 4
                    true
                }
                'f' -> {
                    require(src.startsWith("false", pos))
                    pos += 5
                    false
                }
                'n' -> {
                    require(src.startsWith("null", pos))
                    pos += 4
                    null
                }
                '-', in '0'..'9' -> parseNumber()
                else -> error("Unexpected char '$ch' at $pos")
            }
        }

        private fun parseNumber(): Long {
            val start = pos
            if (src[pos] == '-') pos++
            while (pos < src.length && src[pos].isDigit()) pos++
            return src.substring(start, pos).toLong()
        }

        private fun parseString(): String {
            expect('"')
            val sb = StringBuilder()
            while (pos < src.length) {
                val ch = src[pos++]
                if (ch == '"') return sb.toString()
                if (ch == '\\') {
                    val esc = src[pos++]
                    when (esc) {
                        '"' -> sb.append('"')
                        '\\' -> sb.append('\\')
                        '/' -> sb.append('/')
                        'b' -> sb.append('\b')
                        'f' -> sb.append('\u000C')
                        'n' -> sb.append('\n')
                        'r' -> sb.append('\r')
                        't' -> sb.append('\t')
                        'u' -> {
                            val hex = src.substring(pos, pos + 4)
                            pos += 4
                            sb.append(hex.toInt(16).toChar())
                        }
                        else -> error("Unknown escape \\$esc")
                    }
                } else {
                    sb.append(ch)
                }
            }
            error("Unterminated string")
        }

        private fun skipWs() {
            while (pos < src.length && src[pos].isWhitespace()) pos++
        }

        private fun peek(): Char = src[pos]

        private fun expect(ch: Char) {
            require(src[pos] == ch) { "Expected '$ch' at $pos, got '${src[pos]}'" }
            pos++
        }
    }
}
