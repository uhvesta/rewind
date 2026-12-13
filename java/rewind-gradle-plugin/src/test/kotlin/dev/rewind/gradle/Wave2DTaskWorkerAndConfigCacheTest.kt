package dev.rewind.gradle

import org.gradle.api.tasks.TaskAction
import org.gradle.testkit.runner.GradleRunner
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNotNull
import org.junit.jupiter.api.Assertions.assertNull
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import java.io.BufferedReader
import java.io.File
import java.io.PrintWriter
import java.io.StringReader
import java.io.StringWriter
import java.nio.charset.StandardCharsets
import java.util.Locale
import javax.tools.DiagnosticCollector
import javax.tools.JavaFileObject
import javax.tools.ToolProvider

class Wave2DTaskWorkerAndConfigCacheTest {

    private fun parseTaskOrderFile(orderFile: File): List<String> {
        assertTrue(orderFile.isFile, "Expected task-order.txt at ${orderFile.absolutePath}")
        return orderFile.readLines()
            .map { it.trim() }
            .filter { it.isNotEmpty() && !it.startsWith("#") }
            .mapNotNull { line -> line.split(Regex("\\s+")).firstOrNull() }
    }

    @Test
    fun `javaCompile bundle replays in-process passing and failing compilations with clean outputDir reset`(
        @TempDir tempDir: File
    ) {
        val projectDir = File(tempDir, "proj").apply { mkdirs() }
        val srcDir = File(projectDir, "src/main/java/demo").apply { mkdirs() }
        val javaFile = File(srcDir, "Hello.java")
        javaFile.writeText(
            """
            package demo;

            public class Hello {
                public static String greet() {
                    return "hello";
                }
            }
            """.trimIndent()
        )

        val destDir = File(projectDir, "build/classes/java/main").apply { mkdirs() }
        val staleMarker = File(destDir, "stale.txt").apply { writeText("stale") }
        assertTrue(staleMarker.isFile)

        val bundleFile = File(projectDir, "build/bundles/compileJava.json")
        RewindGradleTaskWorker.writeJavaCompileBundle(
            bundleFile = bundleFile,
            taskPath = ":compileJava",
            projectDir = projectDir,
            destinationDir = destDir,
            classpath = emptyList(),
            sourceFiles = listOf(javaFile.absolutePath)
        )
        assertTrue(bundleFile.isFile)

        val passResult = RewindGradleTaskWorker.replayBundle(bundleFile)
        assertTrue(passResult.ok, "Expected compilation pass: $passResult")
        assertEquals("pass", passResult.status)
        assertEquals(0, passResult.exitCode)
        assertNull(passResult.failureClass)
        assertFalse(staleMarker.exists(), "Expected resetOutputs to remove stale marker in destinationDir")
        assertTrue(File(destDir, "demo/Hello.class").isFile, "Expected compiled class output")

        // Guard check: resetOutputDirs must never delete projectDir or its ancestors
        RewindGradleTaskWorker.resetOutputDirs(
            listOf(projectDir.absolutePath, projectDir.parentFile.absolutePath),
            projectDir.absolutePath
        )
        assertTrue(javaFile.isFile, "Source file inside projectDir must remain untouched")

        // Break Java syntax and verify in-process failure diagnostics
        javaFile.writeText(
            """
            package demo;

            public class Hello {
                broken syntax here
            }
            """.trimIndent()
        )
        val failResult = RewindGradleTaskWorker.replayBundle(bundleFile)
        assertFalse(failResult.ok)
        assertEquals("fail", failResult.status)
        assertEquals(1, failResult.exitCode)
        assertEquals("CompilationFailedException", failResult.failureClass)
        assertFalse(failResult.failureMessage.isNullOrBlank())
    }

    @Test
    fun `warm NDJSON server replays javaExec and custom TaskAction bundles without Gradle`(
        @TempDir tempDir: File
    ) {
        val projectDir = File(tempDir, "proj").apply { mkdirs() }
        val srcFile = File(projectDir, "src/demo/SampleAction.java").apply {
            parentFile.mkdirs()
        }
        srcFile.writeText(
            """
            package demo;

            import org.gradle.api.tasks.TaskAction;
            import java.io.File;
            import java.nio.charset.StandardCharsets;
            import java.nio.file.Files;

            public class SampleAction {
                private String mode = "pass";
                private String outFile;

                public void setMode(String mode) {
                    this.mode = mode;
                }

                public void setOutFile(String outFile) {
                    this.outFile = outFile;
                }

                @TaskAction
                public void execute() throws Exception {
                    if ("fail".equals(mode)) {
                        throw new IllegalStateException("boom");
                    }
                    if (outFile != null) {
                        File f = new File(outFile);
                        if (f.getParentFile() != null) {
                            f.getParentFile().mkdirs();
                        }
                        Files.write(f.toPath(), "action-ok".getBytes(StandardCharsets.UTF_8));
                    }
                }

                public static void main(String[] args) throws Exception {
                    if (args.length > 0 && "fail".equals(args[0])) {
                        throw new IllegalStateException("boom");
                    }
                    if (args.length > 1) {
                        File f = new File(args[1]);
                        if (f.getParentFile() != null) {
                            f.getParentFile().mkdirs();
                        }
                        Files.write(f.toPath(), "exec-ok".getBytes(StandardCharsets.UTF_8));
                    }
                }
            }
            """.trimIndent()
        )

        val classesDir = File(projectDir, "classes").apply { mkdirs() }
        val gradleApiCp = File(TaskAction::class.java.protectionDomain.codeSource.location.toURI()).absolutePath
        val compiler = ToolProvider.getSystemJavaCompiler()
        assertNotNull(compiler, "JDK compiler must be available")
        val diagnostics = DiagnosticCollector<JavaFileObject>()
        val compiled = compiler!!.getStandardFileManager(diagnostics, Locale.ROOT, StandardCharsets.UTF_8).use { fm ->
            val units = fm.getJavaFileObjectsFromFiles(listOf(srcFile))
            val opts = listOf("-d", classesDir.absolutePath, "-cp", gradleApiCp)
            compiler.getTask(null, fm, diagnostics, opts, null, units).call() == true
        }
        assertTrue(compiled) {
            diagnostics.diagnostics.joinToString("\n") { it.getMessage(Locale.ROOT) }
        }

        val execOut = File(projectDir, "out/exec.txt")
        val actionOut = File(projectDir, "out/action.txt")

        val execPassBundle = RewindGradleTaskWorker.writeJavaExecBundle(
            bundleFile = File(projectDir, "bundles/exec-pass.json"),
            taskPath = ":runPass",
            projectDir = projectDir,
            workingDir = projectDir,
            mainClass = "demo.SampleAction",
            args = listOf("pass", execOut.absolutePath),
            classpath = listOf(classesDir.absolutePath)
        )
        val execFailBundle = RewindGradleTaskWorker.writeJavaExecBundle(
            bundleFile = File(projectDir, "bundles/exec-fail.json"),
            taskPath = ":runFail",
            projectDir = projectDir,
            workingDir = projectDir,
            mainClass = "demo.SampleAction",
            args = listOf("fail"),
            classpath = listOf(classesDir.absolutePath)
        )
        val actionPassBundle = RewindGradleTaskWorker.writeCustomActionBundle(
            bundleFile = File(projectDir, "bundles/action-pass.json"),
            taskPath = ":customPass",
            projectDir = projectDir,
            actionClass = "demo.SampleAction",
            actionMethod = "execute",
            actionClasspath = listOf(classesDir.absolutePath),
            inputProperties = mapOf("mode" to "pass", "outFile" to actionOut.absolutePath)
        )
        val actionFailBundle = RewindGradleTaskWorker.writeCustomActionBundle(
            bundleFile = File(projectDir, "bundles/action-fail.json"),
            taskPath = ":customFail",
            projectDir = projectDir,
            actionClass = "demo.SampleAction",
            actionMethod = "execute",
            actionClasspath = listOf(classesDir.absolutePath),
            inputProperties = mapOf("mode" to "fail")
        )

        val ndjsonInput = listOf(
            """{"cmd":"ping"}""",
            """{"bundlePath":${RewindJson.quote(execPassBundle.absolutePath)}}""",
            """{"bundlePath":${RewindJson.quote(execFailBundle.absolutePath)}}""",
            """{"bundlePath":${RewindJson.quote(actionPassBundle.absolutePath)}}""",
            """{"bundlePath":${RewindJson.quote(actionFailBundle.absolutePath)}}""",
            """{"cmd":"shutdown"}"""
        ).joinToString("\n", postfix = "\n")

        val outputWriter = StringWriter()
        RewindGradleTaskWorker.serve(
            BufferedReader(StringReader(ndjsonInput)),
            PrintWriter(outputWriter, true)
        )

        val lines = outputWriter.toString().lines().filter { it.isNotBlank() }
        assertEquals(6, lines.size, "Expected 6 NDJSON response lines, got:\n$outputWriter")

        val expectedKeys = setOf("ok", "status", "exitCode", "durationMs", "failureClass", "failureMessage")
        val parsed = lines.map { line ->
            val obj = RewindJson.asObject(RewindJson.parse(line))
            assertEquals(expectedKeys, obj.keys, "Unexpected keys in line: $line")
            obj
        }

        // 0: ping -> pong
        assertEquals(true, RewindJson.asBoolean(parsed[0]["ok"]))
        assertEquals("pong", RewindJson.asString(parsed[0]["status"]))
        assertEquals(0, RewindJson.asInt(parsed[0]["exitCode"]))

        // 1: javaExec pass
        assertEquals(true, RewindJson.asBoolean(parsed[1]["ok"]))
        assertEquals("pass", RewindJson.asString(parsed[1]["status"]))
        assertEquals(0, RewindJson.asInt(parsed[1]["exitCode"]))
        assertEquals("exec-ok", execOut.readText())

        // 2: javaExec fail
        assertEquals(false, RewindJson.asBoolean(parsed[2]["ok"]))
        assertEquals("fail", RewindJson.asString(parsed[2]["status"]))
        assertEquals(1, RewindJson.asInt(parsed[2]["exitCode"]))
        assertEquals("java.lang.IllegalStateException", RewindJson.asString(parsed[2]["failureClass"]))
        assertEquals("boom", RewindJson.asString(parsed[2]["failureMessage"]))

        // 3: custom TaskAction pass
        assertEquals(true, RewindJson.asBoolean(parsed[3]["ok"]))
        assertEquals("pass", RewindJson.asString(parsed[3]["status"]))
        assertEquals(0, RewindJson.asInt(parsed[3]["exitCode"]))
        assertEquals("action-ok", actionOut.readText())

        // 4: custom TaskAction fail
        assertEquals(false, RewindJson.asBoolean(parsed[4]["ok"]))
        assertEquals("fail", RewindJson.asString(parsed[4]["status"]))
        assertEquals(1, RewindJson.asInt(parsed[4]["exitCode"]))
        assertEquals("java.lang.IllegalStateException", RewindJson.asString(parsed[4]["failureClass"]))
        assertEquals("boom", RewindJson.asString(parsed[4]["failureMessage"]))

        // 5: shutdown
        assertEquals(true, RewindJson.asBoolean(parsed[5]["ok"]))
        assertEquals("shutdown", RewindJson.asString(parsed[5]["status"]))
        assertEquals(0, RewindJson.asInt(parsed[5]["exitCode"]))
    }

    @Test
    fun `activeTaskOrder binary and json control file roundtrip`(@TempDir tempDir: File) {
        val seed = 123456789L
        val order = listOf(":sub:tC", ":tA", ":sub:tB")
        val encoded = RewindTaskOrderService.encodeActiveTaskOrderBin(seed, order)
        assertEquals(
            RewindTaskOrderService.ACTIVE_TASK_ORDER_MAGIC,
            String(encoded, 0, 8, StandardCharsets.US_ASCII)
        )

        val decoded = RewindTaskOrderService.decodeActiveTaskOrderBin(encoded)
        assertEquals(seed, decoded.seed)
        assertEquals(order, decoded.taskOrder)

        val jsonFile = File(tempDir, RewindTaskOrderService.ACTIVE_TASK_ORDER_JSON_REL).apply {
            parentFile.mkdirs()
        }
        jsonFile.writeText(
            """{"seed": 7, "order": [":tA", ":tB"], "swapPair": [":tA", ":tB"]}"""
        )

        val binFile = File(tempDir, RewindTaskOrderService.ACTIVE_TASK_ORDER_BIN_REL).apply {
            parentFile.mkdirs()
        }
        binFile.writeBytes(encoded)

        val preferred = RewindTaskOrderService.readActiveTaskOrderControl(tempDir)
        assertNotNull(preferred)
        assertEquals(seed, preferred!!.seed)
        assertEquals(order, preferred.taskOrder)
        assertEquals(binFile.absolutePath, preferred.sourcePath)

        assertTrue(binFile.delete())
        val fallback = RewindTaskOrderService.readActiveTaskOrderControl(tempDir)
        assertNotNull(fallback)
        assertEquals(7L, fallback!!.seed)
        assertEquals(listOf(":tA", ":tB"), fallback.taskOrder)
        assertEquals(":tA" to ":tB", fallback.swapPair)
        assertEquals(jsonFile.absolutePath, fallback.sourcePath)
    }

    @Test
    fun `activeTaskOrder control file swaps execution order while reusing Gradle configuration cache`(
        @TempDir projectDir: File
    ) {
        File(projectDir, "settings.gradle.kts").writeText(
            """
            rootProject.name = "wave2d-cc-order-test"
            include("subA", "subB", "subC")
            """.trimIndent() + "\n"
        )
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                id("dev.rewind.jvm")
            }
            """.trimIndent() + "\n"
        )
        for (sub in listOf("subA", "subB", "subC")) {
            val subDir = File(projectDir, sub).apply { mkdirs() }
            File(subDir, "build.gradle.kts").writeText(
                """
                tasks.register("work") {
                    doLast { println("RAN :$sub:work") }
                }
                """.trimIndent() + "\n"
            )
        }

        val controlBin = File(projectDir, RewindTaskOrderService.ACTIVE_TASK_ORDER_BIN_REL).apply {
            parentFile.mkdirs()
        }
        controlBin.writeBytes(
            RewindTaskOrderService.encodeActiveTaskOrderBin(1L, listOf(":subA:work", ":subB:work", ":subC:work"))
        )

        val args = listOf(
            "--configuration-cache",
            "--parallel",
            "--rerun-tasks",
            "--max-workers=4",
            "-Prewind.taskOrderControl=true",
            ":subA:work",
            ":subB:work",
            ":subC:work"
        )

        val run1 = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(args)
            .build()
        val orderFile = File(projectDir, "build/reports/rewind/task-order.txt")
        assertEquals(
            listOf(":subA:work", ":subB:work", ":subC:work"),
            parseTaskOrderFile(orderFile),
            "Run 1 output:\n${run1.output}"
        )

        // Overwrite the untracked binary control file with reversed order and re-run identical CLI args
        controlBin.writeBytes(
            RewindTaskOrderService.encodeActiveTaskOrderBin(2L, listOf(":subC:work", ":subB:work", ":subA:work"))
        )

        val run2 = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(args)
            .build()
        assertTrue(
            run2.output.contains("Reusing configuration cache."),
            "Expected configuration cache reuse, got:\n${run2.output}"
        )
        assertEquals(
            listOf(":subC:work", ":subB:work", ":subA:work"),
            parseTaskOrderFile(orderFile),
            "Run 2 output:\n${run2.output}"
        )
    }
}
