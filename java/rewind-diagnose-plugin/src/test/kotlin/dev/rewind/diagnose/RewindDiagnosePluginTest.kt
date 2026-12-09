package dev.rewind.diagnose

import org.gradle.testkit.runner.GradleRunner
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNotNull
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
