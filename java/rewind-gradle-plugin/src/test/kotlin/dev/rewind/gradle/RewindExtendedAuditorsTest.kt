package dev.rewind.gradle

import org.gradle.testkit.runner.GradleRunner
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNotEquals
import org.junit.jupiter.api.Assertions.assertNotNull
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import java.io.File
import java.nio.charset.StandardCharsets
import java.nio.file.Files
import java.nio.file.attribute.FileTime
import java.util.jar.JarEntry
import java.util.jar.JarFile
import java.util.jar.JarOutputStream

class RewindExtendedAuditorsTest {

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
                            val upper = name.uppercase(java.util.Locale.ROOT)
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
        }
        return target
    }

    private fun prepareInitAndPluginJar(tempDir: File): Pair<File, File> {
        val initScriptText = checkNotNull(
            javaClass.classLoader.getResource("rewind-init.gradle.kts")
        ) { "rewind-init.gradle.kts resource missing" }.readText()
        val initScriptFile = File(tempDir, "rewind-init.gradle.kts").apply {
            writeText(initScriptText)
        }
        val pluginJar = buildPluginJar(File(tempDir, "rewind-gradle-plugin.jar"))
        return initScriptFile to pluginJar
    }

    private fun writeJar(target: File, classBytesByEntry: Map<String, ByteArray>) {
        target.parentFile.mkdirs()
        JarOutputStream(target.outputStream()).use { jarOut ->
            for ((name, bytes) in classBytesByEntry) {
                val entry = JarEntry(name)
                entry.time = 0L
                jarOut.putNextEntry(entry)
                jarOut.write(bytes)
                jarOut.closeEntry()
            }
        }
    }

    @Test
    fun `WorkspaceIoTracer skips redundant sha256 outside 2000ms window and rehashes inside window`(@TempDir tempDir: File) {
        val workspace = File(tempDir, "ws").apply { mkdirs() }
        val fileCount = 25
        val files = (1..fileCount).map { idx ->
            File(workspace, "src/file-$idx.txt").apply {
                parentFile.mkdirs()
                writeText("content-$idx")
                Files.setLastModifiedTime(toPath(), FileTime.fromMillis(1_000_000L))
            }
        }

        val tracer = RewindHermeticityAuditor.WorkspaceIoTracer(workspace, listOf(workspace))

        // Scan 1 at t = 1_010_000 (10s after mtime -> outside 2000ms window)
        val snap1 = tracer.scanWorkspace(
            previousSnapshot = null,
            scanStartedMillis = 1_010_000L,
            previousScanMillis = 0L
        )
        assertEquals(fileCount, snap1.size)
        assertEquals(fileCount, tracer.lastScanHashesComputed)
        assertEquals(0, tracer.lastScanHashesReused)

        // Scan 2 at t = 1_020_000 with no changes -> 100% hash reuse
        val snap2 = tracer.scanWorkspace(
            previousSnapshot = snap1,
            scanStartedMillis = 1_020_000L,
            previousScanMillis = 1_010_000L
        )
        assertEquals(0, tracer.lastScanHashesComputed)
        assertEquals(fileCount, tracer.lastScanHashesReused)
        assertEquals(snap1, snap2)

        // Modify file 1 in-place with SAME size, while mtime is within 2000ms of scanStartedMillis -> must rehash!
        val targetFile = files.first()
        targetFile.writeText("CHANGED-1")
        Files.setLastModifiedTime(targetFile.toPath(), FileTime.fromMillis(1_025_500L))
        val snap3 = tracer.scanWorkspace(
            previousSnapshot = snap2,
            scanStartedMillis = 1_026_000L,
            previousScanMillis = 1_020_000L
        )
        assertEquals(1, tracer.lastScanHashesComputed)
        assertEquals(fileCount - 1, tracer.lastScanHashesReused)
        assertNotEquals(
            snap2[targetFile.canonicalFile.toPath().normalize()]?.contentSha256,
            snap3[targetFile.canonicalFile.toPath().normalize()]?.contentSha256
        )

        // Now modify file 1 in-place with SAME size AND SAME mtime, while previousScanMillis was within 2000ms of mtime!
        targetFile.writeText("MUTATED-1")
        Files.setLastModifiedTime(targetFile.toPath(), FileTime.fromMillis(1_025_500L))
        val snap4 = tracer.scanWorkspace(
            previousSnapshot = snap3,
            scanStartedMillis = 1_050_000L,
            previousScanMillis = 1_026_000L // abs(1_026_000 - 1_025_500) = 500ms <= 2000ms!
        )
        assertEquals(1, tracer.lastScanHashesComputed)
        assertEquals(fileCount - 1, tracer.lastScanHashesReused)
        assertNotEquals(
            snap3[targetFile.canonicalFile.toPath().normalize()]?.contentSha256,
            snap4[targetFile.canonicalFile.toPath().normalize()]?.contentSha256
        )
        assertEquals(fileCount + 2, tracer.totalHashesComputed)
        assertEquals((fileCount * 3) - 2, tracer.totalHashesReused)
    }

    @Test
    fun `RewindTaskIoObserver tracks nested task stack, listeners, env, sysprops, and single-pass overlap`(@TempDir tempDir: File) {
        RewindTaskIoObserver.clear()
        val observedEvents = mutableListOf<String>()
        val listener = object : RewindTaskIoObserver.Listener {
            override fun onFileRead(taskPath: String, path: java.nio.file.Path) {
                observedEvents.add("file:$taskPath:${path.fileName}")
            }

            override fun onEnvRead(taskPath: String, key: String) {
                observedEvents.add("env:$taskPath:$key")
            }

            override fun onSysPropRead(taskPath: String, key: String) {
                observedEvents.add("prop:$taskPath:$key")
            }
        }
        RewindTaskIoObserver.addListener(listener)
        try {
            val fOuter = File(tempDir, "outer.txt").apply { writeText("o") }
            val fInner = File(tempDir, "inner.txt").apply { writeText("i") }

            RewindTaskIoObserver.withTask(":outer") {
                assertEquals(":outer", RewindTaskIoObserver.currentTask())
                RewindTaskIoObserver.recordRead(fOuter)
                RewindTaskIoObserver.recordEnvRead("OUTER_ENV")
                RewindTaskIoObserver.withTask(":inner") {
                    assertEquals(":inner", RewindTaskIoObserver.currentTask())
                    RewindTaskIoObserver.recordRead(fInner.toPath())
                    RewindTaskIoObserver.recordSysPropRead("inner.prop")
                }
                assertEquals(":outer", RewindTaskIoObserver.currentTask())
            }
            assertEquals(null, RewindTaskIoObserver.currentTask())

            val inputsMap = RewindTaskIoObserver.observedInputs()
            assertEquals(setOf(fOuter.canonicalFile.toPath().normalize()), inputsMap[":outer"])
            assertEquals(setOf(fInner.canonicalFile.toPath().normalize()), inputsMap[":inner"])
            assertEquals(setOf("OUTER_ENV"), RewindTaskIoObserver.observedEnvReads()[":outer"])
            assertEquals(setOf("inner.prop"), RewindTaskIoObserver.observedSysPropReads()[":inner"])
            assertTrue("file::outer:outer.txt" in observedEvents)
            assertTrue("file::inner:inner.txt" in observedEvents)
            assertTrue("env::outer:OUTER_ENV" in observedEvents)
            assertTrue("prop::inner:inner.prop" in observedEvents)
        } finally {
            RewindTaskIoObserver.removeListener(listener)
            RewindTaskIoObserver.clear()
        }
    }

    @Test
    fun `traceTaskIo traces JavaExec NIO reads, manifests, single-pass RAW, env, sysprop, unused, and executable inputs`(@TempDir tempDir: File) {
        val projectDir = File(tempDir, "trace-io-dirty").apply { mkdirs() }
        val homeLeakFile = File(projectDir, "workspace-secret.txt").apply { writeText("secret-payload\n") }
        File(projectDir, "unused-declared.txt").apply { writeText("unused\n") }
        File(projectDir, "used-declared.txt").apply { writeText("used\n") }

        File(projectDir, "src/main/java/demo/ReaderApp.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package demo;
                import java.nio.file.Files;
                import java.nio.file.Path;
                public class ReaderApp {
                    public static void main(String[] args) throws Exception {
                        for (String arg : args) {
                            System.out.println("READ=" + Files.readString(Path.of(arg)).trim());
                        }
                    }
                }
                """.trimIndent()
            )
        }
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"trace-io-dirty\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            import dev.rewind.gradle.RewindTaskIoObserver

            plugins {
                java
                id("dev.rewind.jvm")
            }

            val producer by tasks.registering {
                val out = layout.buildDirectory.file("generated/produced.txt")
                outputs.file(out)
                doLast {
                    out.get().asFile.apply { parentFile.mkdirs(); writeText("from-producer\n") }
                }
            }

            val readerJavaExec by tasks.registering(JavaExec::class) {
                dependsOn("classes")
                classpath = sourceSets["main"].runtimeClasspath
                mainClass.set("demo.ReaderApp")
                val producedPath = layout.buildDirectory.file("generated/produced.txt").get().asFile.absolutePath
                args(
                    file("workspace-secret.txt").absolutePath,
                    producedPath
                )
            }

            val customTask by tasks.registering {
                inputs.file("used-declared.txt")
                inputs.file("unused-declared.txt")
                val out = layout.buildDirectory.file("custom/out.txt")
                outputs.file(out)
                doLast {
                    RewindTaskIoObserver.recordRead(file("used-declared.txt"))
                    RewindTaskIoObserver.recordEnvRead("APP_TEST_UNDECLARED_ENV")
                    val propVal = System.getProperty("app.test.undeclared.sysprop", "default")
                    out.get().asFile.apply { parentFile.mkdirs(); writeText(propVal) }
                }
            }

            val externalExec by tasks.registering(Exec::class) {
                commandLine("sh", "-c", "echo exec-ok")
            }

            val workerTask by tasks.registering {
                val out = layout.buildDirectory.file("worker/out.txt")
                outputs.file(out)
                doLast {
                    out.get().asFile.apply { parentFile.mkdirs(); writeText("worker-ok") }
                }
            }
            """.trimIndent()
        )

        // Pre-populate synthetic worker manifests in all 3 supported JSON shapes
        val taskIoDir = File(projectDir, "build/reports/rewind/task-io").apply { mkdirs() }
        File(taskIoDir, "synthetic-array.json").writeText(
            """
            [
              {
                "taskPath": ":workerTask",
                "observedInputs": ["${homeLeakFile.absolutePath.replace("\\", "\\\\")}"],
                "readEnv": ["WORKER_SECRET_ENV"],
                "readSysProps": ["worker.secret.prop"]
              }
            ]
            """.trimIndent()
        )

        val beforeProps = System.getProperties()
        GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "producer",
                "readerJavaExec",
                "customTask",
                "externalExec",
                "workerTask",
                "-Prewind.traceTaskIo=true",
                "-Prewind.failOnHermeticityViolation=false"
            )
            .build()
        assertTrue(System.getProperties() === beforeProps, "System.getProperties() must remain clean in test runner")

        val expectedReaderPrefix = "${RewindPlugin.sanitizeTaskPathForFile(":readerJavaExec")}-pid"
        assertTrue(taskIoDir.listFiles().orEmpty().any {
            it.isFile && it.name.startsWith(expectedReaderPrefix) && it.extension == "json"
        }, "Expected per-process JavaExec manifest starting with $expectedReaderPrefix in $taskIoDir")

        val reportFile = File(projectDir, "build/reports/rewind/hermeticity-report.json")
        assertTrue(reportFile.isFile, "Expected hermeticity-report.json")
        val reportText = reportFile.readText()
        val report = RewindJson.asObject(RewindJson.parse(reportText))
        assertEquals("violations_found", RewindJson.asString(report["status"]), reportText)

        val overlaps = RewindJson.asArray(report["taskOverlaps"]).map { RewindJson.asObject(it) }
        assertTrue(
            overlaps.any {
                RewindJson.asString(it["kind"]) == "read_write_unordered_overlap" &&
                    RewindJson.asString(it["taskA"]) == ":readerJavaExec" &&
                    RewindJson.asString(it["taskB"]) == ":producer"
            },
            "Expected single-pass RAW overlap for :readerJavaExec -> :producer in $reportText"
        )

        val undeclaredInputs = RewindJson.asArray(report["undeclaredInputs"]).map { RewindJson.asObject(it) }
        val summary = RewindJson.asObject(report["summary"])
        assertEquals(undeclaredInputs.size, RewindJson.asInt(summary["undeclaredInputs"]), reportText)

        assertTrue(
            undeclaredInputs.any {
                RewindJson.asString(it["kind"]) == "undeclared_file_input" &&
                    RewindJson.asString(it["taskPath"]) == ":readerJavaExec" &&
                    RewindJson.asString(it["inputPath"]) == "workspace-secret.txt"
            },
            "Expected undeclared_file_input on :readerJavaExec in $reportText"
        )
        assertTrue(
            undeclaredInputs.any {
                RewindJson.asString(it["kind"]) == "undeclared_file_input" &&
                    RewindJson.asString(it["taskPath"]) == ":workerTask" &&
                    RewindJson.asString(it["inputPath"]) == "workspace-secret.txt"
            },
            "Expected ingested manifest undeclared_file_input on :workerTask in $reportText"
        )
        assertTrue(
            undeclaredInputs.any {
                RewindJson.asString(it["kind"]) == "unused_declared_input" &&
                    RewindJson.asString(it["taskPath"]) == ":customTask" &&
                    RewindJson.asString(it["inputPath"]) == "unused-declared.txt"
            },
            "Expected unused_declared_input on :customTask in $reportText"
        )
        assertFalse(
            undeclaredInputs.any {
                RewindJson.asString(it["kind"]) == "unused_declared_input" &&
                    RewindJson.asString(it["taskPath"]) in setOf(":compileJava", ":processResources", ":jar", ":readerJavaExec")
            },
            "Built-in tasks must not produce unused_declared_input in $reportText"
        )
        assertTrue(
            undeclaredInputs.any {
                RewindJson.asString(it["kind"]) == "undeclared_env_input" &&
                    RewindJson.asString(it["taskPath"]) == ":customTask" &&
                    RewindJson.asString(it["propertyKey"]) == "APP_TEST_UNDECLARED_ENV"
            },
            "Expected undeclared_env_input on :customTask in $reportText"
        )
        assertTrue(
            undeclaredInputs.any {
                RewindJson.asString(it["kind"]) == "undeclared_sysprop_input" &&
                    RewindJson.asString(it["taskPath"]) == ":customTask" &&
                    RewindJson.asString(it["propertyKey"]) == "app.test.undeclared.sysprop"
            },
            "Expected undeclared_sysprop_input on :customTask via Properties wrapper in $reportText"
        )
        assertTrue(
            undeclaredInputs.any {
                RewindJson.asString(it["kind"]) == "undeclared_sysprop_input" &&
                    RewindJson.asString(it["taskPath"]) == ":workerTask" &&
                    RewindJson.asString(it["propertyKey"]) == "worker.secret.prop"
            },
            "Expected ingested manifest undeclared_sysprop_input on :workerTask in $reportText"
        )
        assertTrue(
            undeclaredInputs.any {
                RewindJson.asString(it["kind"]) == "undeclared_executable_input" &&
                    RewindJson.asString(it["taskPath"]) == ":externalExec"
            },
            "Expected undeclared_executable_input on :externalExec in $reportText"
        )

        // Clean fixed project with traceTaskIo=true must report 0 findings
        val cleanDir = File(tempDir, "trace-io-clean").apply { mkdirs() }
        File(cleanDir, "used.txt").writeText("ok\n")
        File(cleanDir, "src/main/java/demo/CleanApp.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package demo;
                import java.nio.file.Files;
                import java.nio.file.Path;
                public class CleanApp {
                    public static void main(String[] args) throws Exception {
                        System.out.println(Files.readString(Path.of(args[0])).trim());
                    }
                }
                """.trimIndent()
            )
        }
        File(cleanDir, "settings.gradle.kts").writeText("rootProject.name = \"trace-io-clean\"\n")
        File(cleanDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }

            val runClean by tasks.registering(JavaExec::class) {
                dependsOn("classes")
                classpath = sourceSets["main"].runtimeClasspath
                mainClass.set("demo.CleanApp")
                inputs.file("used.txt")
                args(file("used.txt").absolutePath)
            }

            val trackedExec by tasks.registering(Exec::class) {
                inputs.property("toolVersion", "posix-sh-1")
                commandLine("sh", "-c", "echo tracked")
            }
            """.trimIndent()
        )

        GradleRunner.create()
            .withProjectDir(cleanDir)
            .withPluginClasspath()
            .withArguments(
                "runClean",
                "trackedExec",
                "-Prewind.traceTaskIo=true",
                "-Prewind.failOnHermeticityViolation=true"
            )
            .build()

        val cleanReport = RewindJson.asObject(
            RewindJson.parse(File(cleanDir, "build/reports/rewind/hermeticity-report.json").readText())
        )
        assertEquals("clean", RewindJson.asString(cleanReport["status"]))
        assertEquals(0, RewindJson.asInt(cleanReport["totalFindings"]))
    }

    @Test
    fun `extended Deliverable 3 config leak auditors detect all 11 violation types and pass cleanly when fixed`(@TempDir tempDir: File) {
        val dirtyDir = File(tempDir, "dirty-extended-leaks").apply { mkdirs() }
        File(dirtyDir, "data/config.json").apply { parentFile.mkdirs(); writeText("{}\n") }
        File(dirtyDir, "data/dataset.csv").apply { parentFile.mkdirs(); writeText("a,b\n1,2\n") }
        File(dirtyDir, "nested/sub/dup.txt").apply { parentFile.mkdirs(); writeText("one") }
        File(dirtyDir, "nested/dup.txt").apply { parentFile.mkdirs(); writeText("two") }
        File(dirtyDir, "multi/a.txt").apply { parentFile.mkdirs(); writeText("a") }
        File(dirtyDir, "multi/b.txt").apply { parentFile.mkdirs(); writeText("b") }
        File(dirtyDir, "internal-secret.txt").apply { writeText("secret") }
        File(dirtyDir, "src/main/java/demo/Main.java").apply {
            parentFile.mkdirs()
            writeText("package demo; public class Main { public static void main(String[] args) {} }\n")
        }

        File(dirtyDir, "settings.gradle.kts").writeText("rootProject.name = \"dirty-extended-leaks\"\n")
        File(dirtyDir, "build.gradle.kts").writeText(
            """
            import org.gradle.api.DefaultTask
            import org.gradle.api.file.DirectoryProperty
            import org.gradle.api.file.RegularFileProperty
            import org.gradle.api.provider.Property
            import org.gradle.api.tasks.*
            import java.io.File
            import java.io.Serializable

            plugins {
                java
                id("dev.rewind.jvm")
            }

            repositories {
                mavenLocal()
            }

            normalization {
                runtimeClasspath {
                    ignore("META-INF/services/**")
                }
            }

            data class LeakyBean(val name: String, @Transient val volatileState: String) : Serializable
            class RawIdentityObj(val label: String)

            abstract class CustomLeakyTask : DefaultTask() {
                @get:InputFile
                abstract val missingSensitivityFile: RegularFileProperty

                @get:CompileClasspath
                abstract val badCompileCp: org.gradle.api.file.ConfigurableFileCollection

                @get:Classpath
                abstract val badDataCp: org.gradle.api.file.ConfigurableFileCollection

                @get:Input
                abstract val valueFileProp: Property<File>

                @get:InputDirectory
                @get:PathSensitive(PathSensitivity.NAME_ONLY)
                abstract val nestedNameOnlyDir: DirectoryProperty

                @get:InputFiles
                @get:PathSensitive(PathSensitivity.NONE)
                abstract val ignoredMultiFiles: org.gradle.api.file.ConfigurableFileCollection

                @get:Internal
                abstract val internalWorkspaceFile: RegularFileProperty

                @get:OutputFile
                abstract val outFile: RegularFileProperty

                @TaskAction
                fun run() {
                    outFile.get().asFile.apply { parentFile.mkdirs(); writeText("ok") }
                }
            }

            val leakyCustom by tasks.registering(CustomLeakyTask::class) {
                outputs.cacheIf { true }
                missingSensitivityFile.set(file("data/config.json"))
                badCompileCp.from(file("data/config.json"))
                badDataCp.from(file("data/dataset.csv"))
                valueFileProp.set(file("data/config.json"))
                nestedNameOnlyDir.set(file("nested"))
                ignoredMultiFiles.from(file("multi/a.txt"), file("multi/b.txt"))
                internalWorkspaceFile.set(file("internal-secret.txt"))
                outFile.set(layout.buildDirectory.file("custom/out.txt"))
            }

            val badJavaExec by tasks.registering(JavaExec::class) {
                dependsOn("classes")
                classpath = sourceSets["main"].runtimeClasspath
                mainClass.set("demo.Main")
                inputs.files(file("data/config.json")).withNormalizer(CompileClasspathNormalizer::class)
                inputs.property("transientBean", LeakyBean("k", "v"))
                inputs.property("rawIdentity", RawIdentityObj("id"))
                inputs.property("lambdaInput", Runnable { })
            }

            val producer by tasks.registering {
                val out = layout.buildDirectory.file("generated/wired.txt")
                outputs.file(out)
                doLast {
                    out.get().asFile.apply { parentFile.mkdirs(); writeText("ok") }
                }
            }

            val brokenConsumer by tasks.registering {
                inputs.file(layout.buildDirectory.file("generated/wired.txt"))
                mustRunAfter(producer)
                val out = layout.buildDirectory.file("consumer/done.txt")
                outputs.file(out)
                doLast {
                    out.get().asFile.apply { parentFile.mkdirs(); writeText("ok") }
                }
            }
            """.trimIndent()
        )

        GradleRunner.create()
            .withProjectDir(dirtyDir)
            .withPluginClasspath()
            .withArguments(
                "leakyCustom",
                "badJavaExec",
                "producer",
                "brokenConsumer",
                "-Prewind.auditConfigLeaks=true",
                "-Prewind.failOnHermeticityViolation=false"
            )
            .build()

        val reportFile = File(dirtyDir, "build/reports/rewind/hermeticity-report.json")
        val reportText = reportFile.readText()
        val report = RewindJson.asObject(RewindJson.parse(reportText))
        val leaks = RewindJson.asArray(report["configLeaks"]).map { RewindJson.asObject(it) }
        val kinds = leaks.mapNotNull { RewindJson.asString(it["kind"]) }.toSet()

        val expectedKinds = setOf(
            "maven_local_repository",
            "ignored_classpath_resource_read",
            "missing_path_sensitivity",
            "misdeclared_compile_classpath",
            "misdeclared_classpath_on_data",
            "file_declared_as_value_input",
            "over_normalized_path_sensitivity",
            "non_deterministic_input_value",
            "internal_property_read_by_action",
            "broken_provider_task_wiring"
        )
        for (expected in expectedKinds) {
            assertTrue(expected in kinds, "Missing configLeak kind '$expected' in $kinds.\nReport:\n$reportText")
        }

        // Verify untracked_task_property, @CacheableTask missing_path_sensitivity, and deduplicateConfigLeaks on custom Task subclasses
        @org.gradle.api.tasks.CacheableTask
        abstract class UntrackedAndCacheableTestTask : org.gradle.api.DefaultTask() {
            @get:org.gradle.api.tasks.InputFile
            abstract val cacheableInput: org.gradle.api.file.RegularFileProperty

            fun getUntrackedFoo(): String = "a"
            fun getUntrackedBar(): String = "b"
        }
        val pbProj = org.gradle.testfixtures.ProjectBuilder.builder().withProjectDir(dirtyDir).build()
        val untrackedTask = pbProj.tasks.register("untrackedSample", UntrackedAndCacheableTestTask::class.java) {
            cacheableInput.set(File(dirtyDir, "data/config.json"))
        }.get()
        val untrackedLeaks = RewindHermeticityAuditor.deduplicateConfigLeaks(
            RewindHermeticityAuditor.collectTaskConfigLeaks(untrackedTask, ":", dirtyDir, dirtyDir)
        )
        val untrackedProps = untrackedLeaks
            .filter { it.kind == "untracked_task_property" && it.taskPath == ":untrackedSample" }
            .mapNotNull { it.propertyKey }
            .toSet()
        assertEquals(setOf("untrackedFoo", "untrackedBar"), untrackedProps, "$untrackedLeaks")
        assertTrue(
            untrackedLeaks.any { it.kind == "missing_path_sensitivity" && it.propertyKey == "cacheableInput" },
            "$untrackedLeaks"
        )

        val nonDetProps = leaks
            .filter { RewindJson.asString(it["kind"]) == "non_deterministic_input_value" && RewindJson.asString(it["taskPath"]) == ":badJavaExec" }
            .mapNotNull { RewindJson.asString(it["propertyKey"]) }
            .toSet()
        assertEquals(setOf("transientBean", "rawIdentity", "lambdaInput"), nonDetProps, reportText)

        // Verify rewindAuditBuild ALSO emits Deliverable 3 configLeaks via run-0/config-leaks.json
        val buildKtsFile = File(dirtyDir, "build.gradle.kts")
        buildKtsFile.writeText(buildKtsFile.readText().replace("id(\"dev.rewind.jvm\")", ""))
        val (initScriptFile, pluginJar) = prepareInitAndPluginJar(tempDir)
        val auditBuildFail = GradleRunner.create()
            .withProjectDir(dirtyDir)
            .withArguments(
                "rewindAuditBuild",
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Prewind.buildTasks=leakyCustom,badJavaExec,producer,brokenConsumer",
                "-Prewind.seeds=1",
                "-Dorg.gradle.daemon=false"
            )
            .buildAndFail()
        assertTrue(auditBuildFail.output.contains("configLeaks="), auditBuildFail.output)
        val auditReport = RewindJson.asObject(RewindJson.parse(reportFile.readText()))
        val auditLeaks = RewindJson.asArray(auditReport["configLeaks"]).map { RewindJson.asObject(it) }
        assertTrue(
            auditLeaks.any { RewindJson.asString(it["kind"]) == "broken_provider_task_wiring" },
            reportFile.readText()
        )
        assertTrue(
            auditLeaks.any { RewindJson.asString(it["kind"]) == "maven_local_repository" },
            reportFile.readText()
        )

        // Verify a clean Java project including `test` task passes with 0 findings under auditConfigLeaks AND rewindAuditBuild
        val cleanDir = File(tempDir, "clean-java-with-test").apply { mkdirs() }
        File(cleanDir, "settings.gradle.kts").writeText("rootProject.name = \"clean-java-with-test\"\n")
        File(cleanDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }
            tasks.withType<AbstractArchiveTask>().configureEach {
                isPreserveFileTimestamps = false
                isReproducibleFileOrder = true
            }
            """.trimIndent()
        )
        File(cleanDir, "src/main/java/demo/App.java").apply {
            parentFile.mkdirs()
            writeText("package demo; public class App { public static int v() { return 42; } }\n")
        }
        File(cleanDir, "src/main/resources/app.properties").apply {
            parentFile.mkdirs()
            writeText("app.v=42\n")
        }
        File(cleanDir, "src/test/java/demo/AppTest.java").apply {
            parentFile.mkdirs()
            writeText("package demo; public class AppTest {}\n")
        }

        GradleRunner.create()
            .withProjectDir(cleanDir)
            .withPluginClasspath()
            .withArguments(
                "assemble",
                "compileTestJava",
                "-Prewind.auditConfigLeaks=true",
                "-Prewind.failOnHermeticityViolation=true"
            )
            .build()

        val cleanReport = RewindJson.asObject(
            RewindJson.parse(File(cleanDir, "build/reports/rewind/hermeticity-report.json").readText())
        )
        assertEquals("clean", RewindJson.asString(cleanReport["status"]))
        assertEquals(0, RewindJson.asInt(cleanReport["totalFindings"]))
    }

    @Test
    fun `unsynchronized_shared_build_service detects missing usesService or maxParallelUsages and passes when fixed`(@TempDir tempDir: File) {
        val dirtyDir = File(tempDir, "dirty-service").apply { mkdirs() }
        File(dirtyDir, "settings.gradle.kts").writeText("rootProject.name = \"dirty-service\"\n")
        File(dirtyDir, "build.gradle.kts").writeText(
            """
            import org.gradle.api.services.BuildService
            import org.gradle.api.services.BuildServiceParameters

            plugins {
                java
                id("dev.rewind.jvm")
            }

            abstract class CounterService : BuildService<BuildServiceParameters.None> {
                var count = 0
            }

            val counterProvider = gradle.sharedServices.registerIfAbsent("sharedCounter", CounterService::class) {}

            val taskA by tasks.registering {
                val out = layout.buildDirectory.file("a.txt")
                outputs.file(out)
                doLast {
                    counterProvider.get().count++
                    out.get().asFile.apply { parentFile.mkdirs(); writeText("a") }
                }
            }
            """.trimIndent()
        )

        GradleRunner.create()
            .withProjectDir(dirtyDir)
            .withPluginClasspath()
            .withArguments("taskA", "-Prewind.auditConfigLeaks=true", "-Prewind.failOnHermeticityViolation=false")
            .build()

        val dirtyReport = File(dirtyDir, "build/reports/rewind/hermeticity-report.json").readText()
        val dirtyLeaks = RewindJson.asArray(RewindJson.asObject(RewindJson.parse(dirtyReport))["configLeaks"])
            .map { RewindJson.asObject(it) }
        assertTrue(
            dirtyLeaks.any {
                RewindJson.asString(it["kind"]) == "unsynchronized_shared_build_service" &&
                    RewindJson.asString(it["propertyKey"]) == "sharedCounter"
            },
            "Expected unsynchronized_shared_build_service in $dirtyReport"
        )

        // Fixed with usesService + maxParallelUsages = 1
        val fixedDir = File(tempDir, "fixed-service").apply { mkdirs() }
        File(fixedDir, "settings.gradle.kts").writeText("rootProject.name = \"fixed-service\"\n")
        File(fixedDir, "build.gradle.kts").writeText(
            """
            import org.gradle.api.services.BuildService
            import org.gradle.api.services.BuildServiceParameters

            plugins {
                java
                id("dev.rewind.jvm")
            }

            abstract class CounterService : BuildService<BuildServiceParameters.None> {
                var count = 0
            }

            val counterProvider = gradle.sharedServices.registerIfAbsent("sharedCounter", CounterService::class) {
                maxParallelUsages.set(1)
            }

            val taskA by tasks.registering {
                usesService(counterProvider)
                val out = layout.buildDirectory.file("a.txt")
                outputs.file(out)
                doLast {
                    counterProvider.get().count++
                    out.get().asFile.apply { parentFile.mkdirs(); writeText("a") }
                }
            }
            """.trimIndent()
        )

        GradleRunner.create()
            .withProjectDir(fixedDir)
            .withPluginClasspath()
            .withArguments("taskA", "-Prewind.auditConfigLeaks=true", "-Prewind.failOnHermeticityViolation=true")
            .build()

        val fixedReport = RewindJson.asObject(
            RewindJson.parse(File(fixedDir, "build/reports/rewind/hermeticity-report.json").readText())
        )
        assertEquals("clean", RewindJson.asString(fixedReport["status"]))
        assertEquals(0, RewindJson.asInt(fixedReport["totalFindings"]))
    }

    @Test
    fun `auditConfigIo ingests CC HTML report, catches direct config leaks, and passes on clean project`(@TempDir tempDir: File) {
        val dirtyDir = File(tempDir, "dirty-config-io").apply { mkdirs() }
        File(dirtyDir, "settings.gradle.kts").writeText("rootProject.name = \"dirty-config-io\"\n")
        File(dirtyDir, "cc-report-fixture.html").writeText(
            """
            <html><body>
            <script>
            // begin-report-data
            {
              "diagnostics": [
                {
                  "problem": [{"text": "invocation of 'Task.project' at execution time is unsupported."}],
                  "trace": [{"kind": "Task", "path": ":sample"}]
                },
                {
                  "input": [{"text": "environment variable 'HOST_SECRET_TOKEN'"}],
                  "trace": [{"kind": "BuildLogic", "location": "build.gradle.kts"}]
                }
              ]
            }
            // end-report-data
            </script>
            </body></html>
            """.trimIndent()
        )
        File(dirtyDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }

            val directSysProp = System.getProperty("app.test.config.host.key", "unset")
            extra["hostLeakPath"] = "/tmp/config-io-leak-dir"

            val sample by tasks.registering {
                inputs.property("cfgProp", directSysProp)
                inputs.property("projAbsLeak", project.projectDir.absolutePath + "/src")
                val out = layout.buildDirectory.file("sample.txt")
                val ccFixture = layout.projectDirectory.file("cc-report-fixture.html")
                val ccReportFile = layout.buildDirectory.file("reports/configuration-cache/abc/def/configuration-cache-report.html")
                outputs.file(out)
                doLast {
                    out.get().asFile.apply { parentFile.mkdirs(); writeText("ok") }
                    ccReportFile.get().asFile.apply {
                        parentFile.mkdirs()
                        writeText(ccFixture.asFile.readText())
                    }
                }
            }
            """.trimIndent()
        )

        GradleRunner.create()
            .withProjectDir(dirtyDir)
            .withPluginClasspath()
            .withArguments(
                "sample",
                "-Prewind.auditConfigIo=true",
                "-Prewind.failOnHermeticityViolation=false"
            )
            .build()

        val reportFile = File(dirtyDir, "build/reports/rewind/hermeticity-report.json")
        val reportText = reportFile.readText()
        val report = RewindJson.asObject(RewindJson.parse(reportText))
        assertEquals("violations_found", RewindJson.asString(report["status"]), reportText)
        val configIoFindings = RewindJson.asArray(report["configIoFindings"]).map { RewindJson.asObject(it) }
        val summary = RewindJson.asObject(report["summary"])
        assertEquals(configIoFindings.size, RewindJson.asInt(summary["configIoFindings"]), reportText)

        val kinds = configIoFindings.mapNotNull { RewindJson.asString(it["kind"]) }.toSet()
        assertTrue("cc_report_problem" in kinds, reportText)
        assertTrue("cc_report_host_input" in kinds, reportText)
        assertTrue("config_time_sysprop_read" in kinds, reportText)
        assertTrue("config_extra_property_host_leak" in kinds, reportText)
        assertTrue("config_task_input_host_leak" in kinds, reportText)

        // Clean pass
        val cleanDir = File(tempDir, "clean-config-io").apply { mkdirs() }
        File(cleanDir, "settings.gradle.kts").writeText("rootProject.name = \"clean-config-io\"\n")
        File(cleanDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }
            """.trimIndent()
        )
        File(cleanDir, "src/main/java/demo/Clean.java").apply {
            parentFile.mkdirs()
            writeText("package demo; public class Clean {}\n")
        }

        GradleRunner.create()
            .withProjectDir(cleanDir)
            .withPluginClasspath()
            .withArguments(
                "assemble",
                "-Prewind.auditConfigIo=true",
                "-Prewind.failOnHermeticityViolation=true"
            )
            .build()

        val cleanReport = RewindJson.asObject(
            RewindJson.parse(File(cleanDir, "build/reports/rewind/hermeticity-report.json").readText())
        )
        assertEquals("clean", RewindJson.asString(cleanReport["status"]))
        assertEquals(0, RewindJson.asInt(cleanReport["totalFindings"]))
    }

    @Test
    fun `workerSeed produces deterministic orders and forwards through plugin and init script fallback`(@TempDir tempDir: File) {
        val f1 = File(tempDir, "b.txt").apply { writeText("b") }
        val f2 = File(tempDir, "a.txt").apply { writeText("a") }
        val f3 = File(tempDir, "c.txt").apply { writeText("c") }
        val f4 = File(tempDir, "d.txt").apply { writeText("d") }

        val orderA = RewindWorkerSeedSupport.seededOrderFiles(listOf(f1, f2, f3, f4), 12345L)
        val orderB = RewindWorkerSeedSupport.seededOrderFiles(listOf(f4, f3, f2, f1), 12345L)
        assertEquals(orderA, orderB, "Seeded order must be independent of input iteration order")

        val itemsA = RewindWorkerSeedSupport.seededWorkerSubmissionOrder(listOf("w1", "w2", "w3", "w4", "w5"), 99L)
        val itemsB = RewindWorkerSeedSupport.seededWorkerSubmissionOrder(listOf("w1", "w2", "w3", "w4", "w5"), 99L)
        assertEquals(itemsA, itemsB)
        assertEquals(RewindWorkerSeedSupport.workerMetadata(99L), RewindWorkerSeedSupport.workerMetadata(99L))
        assertNotEquals(RewindWorkerSeedSupport.workerMetadata(99L), RewindWorkerSeedSupport.workerMetadata(100L))

        val projectDir = File(tempDir, "worker-seed-proj").apply { mkdirs() }
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"worker-seed-proj\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }

            val execTask by tasks.registering(JavaExec::class) {
                mainClass.set("demo.Fake")
            }

            tasks.register("printTestArgs") {
                val testArgs = tasks.test.map { it.allJvmArgs.joinToString("|") }
                val execArgs = execTask.map { (it.allJvmArgs + it.jvmArgs.orEmpty()).joinToString("|") }
                doLast {
                    println("TEST_ARGS=" + testArgs.get())
                    println("EXEC_ARGS=" + execArgs.get())
                }
            }
            """.trimIndent()
        )

        val pluginRes = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("printTestArgs", "-Prewind.workerSeed=777")
            .build()
        assertTrue(pluginRes.output.contains("-Drewind.workerSeed=777"), pluginRes.output)
        assertTrue(pluginRes.output.substringAfter("EXEC_ARGS=").contains("-Drewind.workerSeed=777"), pluginRes.output)

        val initScriptText = checkNotNull(
            javaClass.classLoader.getResource("rewind-init.gradle.kts")
        ) { "rewind-init.gradle.kts resource missing" }.readText()
        val fallbackInitFile = File(tempDir, "rewind-init-fallback.gradle.kts").apply {
            writeText(
                initScriptText.replace(
                    "\"dev.rewind.gradle.RewindPlugin\"",
                    "\"dev.rewind.gradle.NonExistentPlugin\""
                )
            )
        }
        val fakeAgent = File(tempDir, "fake-agent.jar").apply { writeText("stub") }
        val fbDir = File(tempDir, "worker-seed-fallback").apply { mkdirs() }
        File(fbDir, "settings.gradle.kts").writeText("rootProject.name = \"worker-seed-fallback\"\n")
        File(fbDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
            }
            val execTask by tasks.registering(JavaExec::class) {
                mainClass.set("demo.Fake")
            }
            tasks.register("verifyFallback") {
                val testArgs = tasks.test.map { it.allJvmArgs.joinToString("|") }
                val execArgs = execTask.map { (it.allJvmArgs + it.jvmArgs.orEmpty()).joinToString("|") }
                doLast {
                    println("FB_TEST=" + testArgs.get())
                    println("FB_EXEC=" + execArgs.get())
                }
            }
            """.trimIndent()
        )

        val fbRes = GradleRunner.create()
            .withProjectDir(fbDir)
            .withArguments(
                "verifyFallback",
                "-I", fallbackInitFile.absolutePath,
                "-Prewind.enabled=true",
                "-Prewind.agentJar=${fakeAgent.absolutePath}",
                "-Prewind.workerSeed=888"
            )
            .build()
        assertTrue(fbRes.output.contains("-Drewind.workerSeed=888"), fbRes.output)
        assertTrue(fbRes.output.substringAfter("FB_EXEC=").contains("-Drewind.workerSeed=888"), fbRes.output)
    }

    @Test
    fun `explainCache records dependencyHashes and diffs changedDependencies across green vs red runs`(@TempDir tempDir: File) {
        val mavenRepo = File(tempDir, "local-maven").apply { mkdirs() }
        val depDir = File(mavenRepo, "com/example/dep-lib/1.0.0").apply { mkdirs() }
        val depJar = File(depDir, "dep-lib-1.0.0.jar")
        val depPom = File(depDir, "dep-lib-1.0.0.pom")
        depPom.writeText(
            """
            <project xmlns="http://maven.apache.org/POM/4.0.0">
              <modelVersion>4.0.0</modelVersion>
              <groupId>com.example</groupId>
              <artifactId>dep-lib</artifactId>
              <version>1.0.0</version>
            </project>
            """.trimIndent()
        )
        writeJar(depJar, mapOf("demo/Lib.class" to byteArrayOf(1, 2, 3, 4)))

        val projectDir = File(tempDir, "dep-explain").apply { mkdirs() }
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"dep-explain\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }

            repositories {
                maven { url = uri("${mavenRepo.toURI()}") }
            }

            dependencies {
                implementation("com.example:dep-lib:1.0.0")
            }
            """.trimIndent()
        )
        File(projectDir, "src/main/java/demo/App.java").apply {
            parentFile.mkdirs()
            writeText("package demo; public class App { public static int one() { return 1; } }\n")
        }

        // Run 1 (green baseline)
        GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("compileJava", "-Prewind.explainCache=true")
            .build()

        val fpFile = File(projectDir, "build/reports/rewind/cache-fingerprints.json")
        val explainFile = File(projectDir, "build/reports/rewind/cache-explain.json")
        assertTrue(fpFile.isFile, "Expected cache-fingerprints.json")
        val fp1 = RewindJson.asObject(RewindJson.parse(fpFile.readText()))
        assertEquals(RewindCacheExplainSupport.SCHEMA_FINGERPRINTS, RewindJson.asString(fp1["schemaVersion"]))
        val compileTask1 = RewindJson.asArray(fp1["tasks"]).map { RewindJson.asObject(it) }
            .first { RewindJson.asString(it["taskPath"]) == ":compileJava" }
        val depHashes1 = RewindJson.asStringMap(compileTask1["dependencyHashes"])
        val hash1 = depHashes1["com.example:dep-lib:1.0.0"]
        assertNotNull(hash1, "Expected com.example:dep-lib:1.0.0 in dependencyHashes: $compileTask1")

        // Mutate the resolved dependency JAR bytes at the same coordinate (cache miss / red run)
        writeJar(depJar, mapOf("demo/Lib.class" to byteArrayOf(9, 8, 7, 6, 5)))
        GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("compileJava", "-Prewind.explainCache=true", "--refresh-dependencies")
            .build()

        assertTrue(explainFile.isFile, "Expected cache-explain.json after run 2")
        val explainText = explainFile.readText()
        val explainObj = RewindJson.asObject(RewindJson.parse(explainText))
        assertEquals(RewindCacheExplainSupport.SCHEMA_EXPLAIN, RewindJson.asString(explainObj["schemaVersion"]))
        val summary = RewindJson.asObject(explainObj["summary"])
        assertTrue(RewindJson.asInt(summary["changedDependenciesCount"]) >= 1, explainText)

        val misses = RewindJson.asArray(explainObj["cacheMisses"]).map { RewindJson.asObject(it) }
        val compileMiss = misses.firstOrNull { RewindJson.asString(it["taskPath"]) == ":compileJava" }
        assertNotNull(compileMiss, "Expected :compileJava in cacheMisses: $explainText")
        assertEquals("input_changed", RewindJson.asString(compileMiss!!["missKind"]), explainText)
        val changedDeps = RewindJson.asArray(compileMiss["changedDependencies"]).map { RewindJson.asObject(it) }
        val depDiff = changedDeps.firstOrNull { RewindJson.asString(it["coordinate"]) == "com.example:dep-lib:1.0.0" }
        assertNotNull(depDiff, "Expected com.example:dep-lib:1.0.0 in changedDependencies: $explainText")
        assertEquals("changed", RewindJson.asString(depDiff!!["changeKind"]), explainText)
        assertEquals(hash1, RewindJson.asString(depDiff["previousSha256"]), explainText)
        assertNotEquals(hash1, RewindJson.asString(depDiff["currentSha256"]), explainText)
    }
}
