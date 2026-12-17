package dev.rewind.gradle

import dev.rewind.gradle.tracer.RewindTaskIoFileSystemProvider
import org.gradle.api.DefaultTask
import org.gradle.api.file.ConfigurableFileCollection
import org.gradle.api.file.DirectoryProperty
import org.gradle.api.file.RegularFileProperty
import org.gradle.api.tasks.Exec
import org.gradle.api.tasks.InputDirectory
import org.gradle.api.tasks.InputFile
import org.gradle.api.tasks.InputFiles
import org.gradle.api.tasks.OutputDirectory
import org.gradle.api.tasks.OutputFile
import org.gradle.api.tasks.TaskAction
import org.gradle.testfixtures.ProjectBuilder
import org.gradle.testkit.runner.GradleRunner
import org.gradle.testkit.runner.TaskOutcome
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNotEquals
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import java.io.File
import java.nio.charset.StandardCharsets
import java.nio.file.FileSystems
import java.nio.file.Files
import java.nio.file.Path
import java.nio.file.StandardOpenOption
import java.nio.file.attribute.BasicFileAttributeView
import java.nio.file.attribute.BasicFileAttributes
import java.nio.file.attribute.FileOwnerAttributeView
import java.nio.file.attribute.FileTime
import java.nio.file.attribute.PosixFileAttributeView
import java.nio.file.attribute.PosixFilePermission
import javax.tools.ToolProvider

class WaveAGCarbonFixesTest {

    private fun extractIoTracerJar(destDir: File): File {
        val jar = File(destDir, "rewind-io-tracer.jar")
        javaClass.getResourceAsStream("/rewind-io-tracer.jar")!!.use { input ->
            jar.outputStream().use { input.copyTo(it) }
        }
        return jar
    }

    // -------------------------------------------------------------------------
    // AG-GBN-01, AG-GBN-06, AG-GBN-07: WorkspaceIoTracer FROM-CACHE baseline
    // refresh, skipped read_after_undeclared_write, overwrite & delete cleanup
    // -------------------------------------------------------------------------

    @Test
    fun `AG-GBN-01 FROM-CACHE restoration refreshes WorkspaceIoTracer baseline without blaming next executing task`(
        @TempDir tempDir: File
    ) {
        val projectDir = tempDir.canonicalFile.resolve("ag01").apply { mkdirs() }
        projectDir.resolve("settings.gradle.kts").writeText(
            """
            rootProject.name = "ag01-from-cache"
            buildCache {
                local {
                    directory = file("local-cache")
                }
            }
            """.trimIndent() + "\n"
        )
        projectDir.resolve("build.gradle.kts").writeText(
            """
            plugins {
                id("dev.rewind.jvm")
            }

            val cachedProducer by tasks.registering {
                inputs.property("version", "1")
                val outDir = layout.buildDirectory.dir("cached-gen")
                outputs.dir(outDir)
                outputs.cacheIf { true }
                doLast {
                    val dir = outDir.get().asFile
                    dir.mkdirs()
                    dir.resolve("item.txt").writeText("cached-payload\n")
                }
            }

            val nextExecutor by tasks.registering {
                mustRunAfter(cachedProducer)
                val nextOut = layout.buildDirectory.file("next/result.txt")
                outputs.file(nextOut)
                doLast {
                    val f = nextOut.get().asFile
                    f.parentFile.mkdirs()
                    f.writeText("executed-next\n")
                }
            }
            """.trimIndent() + "\n"
        )

        // Warm up local build cache
        val warm = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("cachedProducer", "--build-cache", "--no-configuration-cache")
            .build()
        assertEquals(TaskOutcome.SUCCESS, warm.task(":cachedProducer")?.outcome)

        // Wipe build/ and run with traceIo + local build cache so :cachedProducer restores FROM-CACHE before :nextExecutor runs
        assertTrue(projectDir.resolve("build").deleteRecursively())
        val traced = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "cachedProducer",
                "nextExecutor",
                "--build-cache",
                "--no-configuration-cache",
                "--max-workers=1",
                "-Prewind.auditOutputs=true",
                "-Prewind.failOnHermeticityViolation=false"
            )
            .build()
        assertEquals(TaskOutcome.FROM_CACHE, traced.task(":cachedProducer")?.outcome, traced.output)
        assertEquals(TaskOutcome.SUCCESS, traced.task(":nextExecutor")?.outcome, traced.output)

        val reportObj = RewindJson.asObject(
            RewindJson.parse(projectDir.resolve("build/reports/rewind/hermeticity-report.json").readText())
        )
        val undeclaredOutputs = RewindJson.asArray(reportObj["undeclaredOutputs"]).map { RewindJson.asObject(it) }
        assertTrue(
            undeclaredOutputs.isEmpty(),
            "FROM-CACHE restoration by :cachedProducer must not be attributed to :nextExecutor: $undeclaredOutputs"
        )
    }

    @Test
    fun `AG-GBN-06 and AG-GBN-07 skipped reader guard, declared overwrite, and deleted undeclared file cleanup`(
        @TempDir tempDir: File
    ) {
        val projectDir = tempDir.canonicalFile.resolve("ag06-07").apply { mkdirs() }
        projectDir.resolve("settings.gradle.kts").writeText("rootProject.name = \"ag06-07\"\n")
        projectDir.resolve("build.gradle.kts").writeText(
            """
            plugins {
                id("dev.rewind.jvm")
            }

            val triggerDeleted by tasks.registering {
                doLast {
                    val f = layout.buildDirectory.file("undeclared/ephemeral.txt").get().asFile
                    f.parentFile.mkdirs()
                    f.writeText("ephemeral\n")
                }
            }

            val deleter by tasks.registering {
                mustRunAfter(triggerDeleted)
                doLast {
                    layout.buildDirectory.file("undeclared/ephemeral.txt").get().asFile.delete()
                }
            }

            val readDeleted by tasks.registering {
                mustRunAfter(deleter)
                inputs.files(layout.buildDirectory.file("undeclared/ephemeral.txt"))
                outputs.file(layout.buildDirectory.file("out/read-deleted.txt"))
                doLast {
                    outputs.files.singleFile.apply { parentFile.mkdirs(); writeText("ok") }
                }
            }

            val leakBeforeOverwrite by tasks.registering {
                doLast {
                    val f = layout.buildDirectory.file("shared/reclaimed.txt").get().asFile
                    f.parentFile.mkdirs()
                    f.writeText("undeclared-v1\n")
                }
            }

            val declaredOverwriter by tasks.registering {
                mustRunAfter(leakBeforeOverwrite)
                val out = layout.buildDirectory.file("shared/reclaimed.txt")
                outputs.file(out)
                doLast {
                    out.get().asFile.writeText("declared-v2\n")
                }
            }

            val readOverwritten by tasks.registering {
                mustRunAfter(declaredOverwriter)
                inputs.files(layout.buildDirectory.file("shared/reclaimed.txt"))
                outputs.file(layout.buildDirectory.file("out/read-overwritten.txt"))
                doLast {
                    outputs.files.singleFile.apply { parentFile.mkdirs(); writeText("ok") }
                }
            }

            val activeLeak by tasks.registering {
                doLast {
                    val f = layout.buildDirectory.file("undeclared/still-there.txt").get().asFile
                    f.parentFile.mkdirs()
                    f.writeText("still-there\n")
                }
            }

            val skippedReader by tasks.registering {
                mustRunAfter(activeLeak)
                onlyIf { false }
                inputs.files(layout.buildDirectory.file("undeclared/still-there.txt"))
                doLast {}
            }

            val executedReader by tasks.registering {
                mustRunAfter(skippedReader)
                inputs.files(layout.buildDirectory.file("undeclared/still-there.txt"))
                outputs.file(layout.buildDirectory.file("out/read-active.txt"))
                doLast {
                    outputs.files.singleFile.apply { parentFile.mkdirs(); writeText("ok") }
                }
            }

            tasks.register("verifyAll") {
                dependsOn(
                    triggerDeleted,
                    deleter,
                    readDeleted,
                    leakBeforeOverwrite,
                    declaredOverwriter,
                    readOverwritten,
                    activeLeak,
                    skippedReader,
                    executedReader
                )
            }
            """.trimIndent() + "\n"
        )

        val res = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "verifyAll",
                "--no-configuration-cache",
                "--max-workers=1",
                "-Prewind.auditOutputs=true",
                "-Prewind.failOnHermeticityViolation=false"
            )
            .build()
        assertEquals(TaskOutcome.SKIPPED, res.task(":skippedReader")?.outcome, res.output)

        val reportObj = RewindJson.asObject(
            RewindJson.parse(projectDir.resolve("build/reports/rewind/hermeticity-report.json").readText())
        )
        val rawFindings = RewindJson.asArray(reportObj["undeclaredOutputs"])
            .map { RewindJson.asObject(it) }
            .filter { RewindJson.asString(it["kind"]) == "read_after_undeclared_write" }
            .map { RewindJson.asString(it["taskPath"]) to RewindJson.asString(it["filePath"]) }

        assertFalse(
            rawFindings.any { it.first == ":skippedReader" },
            "AG-GBN-06 skipped task must never emit read_after_undeclared_write: $rawFindings"
        )
        assertTrue(
            rawFindings.any { it.first == ":executedReader" && it.second == "build/undeclared/still-there.txt" },
            "Executed reader of undeclared file must still emit read_after_undeclared_write: $rawFindings"
        )
        assertFalse(
            rawFindings.any { it.first == ":readDeleted" },
            "AG-GBN-07 deleted undeclared file must be pruned from writer maps: $rawFindings"
        )
        assertFalse(
            rawFindings.any { it.first == ":readOverwritten" },
            "AG-GBN-07 declared overwrite must clear stale undeclaredWriters entry: $rawFindings"
        )
    }

    // -------------------------------------------------------------------------
    // AG-GBN-08: WorkspaceIoTracer same-size preserved-mtime edits outside window
    // -------------------------------------------------------------------------

    @Test
    fun `AG-GBN-08 WorkspaceIoTracer detects same-size preserved-mtime edits outside 2s window and supports strict hashing`(
        @TempDir tempDir: File
    ) {
        val workspace = File(tempDir, "ws").canonicalFile.apply { mkdirs() }
        val target = File(workspace, "src/data.txt").apply {
            parentFile.mkdirs()
            writeText("AAAA1111")
            Files.setLastModifiedTime(toPath(), FileTime.fromMillis(1_000_000L))
        }
        val untouched = File(workspace, "src/untouched.txt").apply {
            writeText("UNCHANGED")
            Files.setLastModifiedTime(toPath(), FileTime.fromMillis(1_000_000L))
        }

        val tracer = RewindHermeticityAuditor.WorkspaceIoTracer(workspace, listOf(workspace))
        val snap1 = tracer.scanWorkspace(
            previousSnapshot = null,
            scanStartedMillis = 1_010_000L,
            previousScanMillis = 0L
        )
        assertEquals(2, tracer.lastScanHashesComputed)

        // Ensure ctime advances, then overwrite target with same byte length and restore exact original mtime.
        Thread.sleep(15)
        target.writeText("BBBB2222")
        Files.setLastModifiedTime(target.toPath(), FileTime.fromMillis(1_000_000L))

        val snap2 = tracer.scanWorkspace(
            previousSnapshot = snap1,
            scanStartedMillis = 1_050_000L,
            previousScanMillis = 1_010_000L // 40 seconds outside the 2000ms window!
        )
        val normTarget = target.canonicalFile.toPath().normalize()
        val normUntouched = untouched.canonicalFile.toPath().normalize()
        assertNotEquals(snap1[normTarget]?.contentSha256, snap2[normTarget]?.contentSha256)
        assertNotEquals(snap1[normTarget], snap2[normTarget])
        assertEquals(snap1[normUntouched], snap2[normUntouched])
        assertEquals(1, tracer.lastScanHashesComputed)
        assertEquals(1, tracer.lastScanHashesReused)

        val strictTracer = RewindHermeticityAuditor.WorkspaceIoTracer(workspace, listOf(workspace), strictHashing = true)
        val strict1 = strictTracer.scanWorkspace(previousSnapshot = null, scanStartedMillis = 1_010_000L, previousScanMillis = 0L)
        assertEquals(2, strictTracer.lastScanHashesComputed)
        val strict2 = strictTracer.scanWorkspace(previousSnapshot = strict1, scanStartedMillis = 1_050_000L, previousScanMillis = 1_010_000L)
        assertEquals(strict1, strict2)
        assertEquals(2, strictTracer.lastScanHashesComputed)
        assertEquals(0, strictTracer.lastScanHashesReused)
    }

    // -------------------------------------------------------------------------
    // AG-GBN-02 & AG-GBN-09: Configuration-cache input root / FileTree & Exec
    // auditing under CC store and CC reuse
    // -------------------------------------------------------------------------

    abstract class GenTreeProducerTask : DefaultTask() {
        @get:OutputFile
        abstract val outFile: RegularFileProperty

        @get:OutputDirectory
        abstract val treeDir: DirectoryProperty

        @get:OutputDirectory
        abstract val dirOut: DirectoryProperty

        @TaskAction
        fun run() {
            outFile.get().asFile.apply { parentFile.mkdirs(); writeText("generated-file\n") }
            val td = treeDir.get().asFile.apply { mkdirs() }
            td.resolve("keep.json").writeText("{\"ok\":true}\n")
            td.resolve("skip").apply { mkdirs() }.resolve("secret.json").writeText("{\"secret\":1}\n")
            td.resolve("other.txt").writeText("other-ext\n")
            td.resolve(".gitignore").writeText("*.tmp\n")
            dirOut.get().asFile.apply { mkdirs() }.resolve("item.txt").writeText("dir-item\n")
        }
    }

    @Test
    fun `AG-GBN-02 and AG-GBN-09 configuration cache preserves nonexistent upstream input roots, FileTree filters, and Exec auditing across CC store and reuse`(
        @TempDir tempDir: File
    ) {
        val projectDir = tempDir.canonicalFile.resolve("ag02-09-cc").apply { mkdirs() }
        projectDir.resolve("settings.gradle.kts").writeText("rootProject.name = \"ag02-09-cc\"\n")
        projectDir.resolve("scripts").apply { mkdirs() }.resolve("local-tool.sh").apply {
            writeText("#!/bin/sh\necho local-tool-ok\n")
            setExecutable(true)
        }
        projectDir.resolve("src/main/java/demo/CcReader.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package demo;
                import java.nio.file.Files;
                import java.nio.file.Path;
                import java.nio.file.Paths;
                import java.util.stream.Stream;
                public class CcReader {
                    public static void main(String[] args) throws Exception {
                        boolean readExcluded = Boolean.parseBoolean(args[0]);
                        Path buildDir = Paths.get(args[1]);
                        Files.readAllBytes(buildDir.resolve("gen/declared.txt"));
                        Files.readAllBytes(buildDir.resolve("gen/tree/keep.json"));
                        Files.readAllBytes(buildDir.resolve("gen/dir-out/item.txt"));
                        try (Stream<Path> s = Files.list(buildDir.resolve("gen/tree"))) {
                            s.count();
                        }
                        if (readExcluded) {
                            Files.readAllBytes(buildDir.resolve("gen/tree/skip/secret.json"));
                            Files.readAllBytes(buildDir.resolve("gen/tree/other.txt"));
                            Files.readAllBytes(buildDir.resolve("gen/tree/.gitignore"));
                        }
                    }
                }
                """.trimIndent() + "\n"
            )
        }

        // First compile classes cleanly (or let consumer depend on classes)
        projectDir.resolve("build.gradle.kts").writeText(
            """
            import org.gradle.api.DefaultTask
            import org.gradle.api.file.DirectoryProperty
            import org.gradle.api.file.RegularFileProperty
            import org.gradle.api.tasks.Exec
            import org.gradle.api.tasks.JavaExec
            import org.gradle.api.tasks.OutputDirectory
            import org.gradle.api.tasks.OutputFile
            import org.gradle.api.tasks.TaskAction

            plugins {
                java
                id("dev.rewind.jvm")
            }

            abstract class ProducerTask : DefaultTask() {
                @get:OutputFile
                abstract val outFile: RegularFileProperty

                @get:OutputDirectory
                abstract val treeDir: DirectoryProperty

                @get:OutputDirectory
                abstract val dirOut: DirectoryProperty

                @TaskAction
                fun generate() {
                    outFile.get().asFile.apply { parentFile.mkdirs(); writeText("generated-file\n") }
                    val td = treeDir.get().asFile.apply { mkdirs() }
                    td.resolve("keep.json").writeText("{\"ok\":true}\n")
                    td.resolve("skip").apply { mkdirs() }.resolve("secret.json").writeText("{\"secret\":1}\n")
                    td.resolve("other.txt").writeText("other-ext\n")
                    td.resolve(".gitignore").writeText("*.tmp\n")
                    dirOut.get().asFile.apply { mkdirs() }.resolve("item.txt").writeText("dir-item\n")
                }
            }

            val gen by tasks.registering(ProducerTask::class) {
                outFile.set(layout.buildDirectory.file("gen/declared.txt"))
                treeDir.set(layout.buildDirectory.dir("gen/tree"))
                dirOut.set(layout.buildDirectory.dir("gen/dir-out"))
            }

            val readForbidden = providers.gradleProperty("test.readExcluded").getOrElse("false")
            val consumeClean by tasks.registering(JavaExec::class) {
                dependsOn("classes", gen)
                classpath = sourceSets["main"].runtimeClasspath
                mainClass.set("demo.CcReader")
                inputs.file(gen.flatMap { it.outFile })
                inputs.files(fileTree(gen.flatMap { it.treeDir }) {
                    include("**/*.json")
                    exclude("**/skip/**")
                })
                inputs.dir(gen.flatMap { it.dirOut })
                outputs.file(layout.buildDirectory.file("consumer-out.txt"))
                args(readForbidden, layout.buildDirectory.get().asFile.absolutePath)
                doLast {
                    outputs.files.singleFile.writeText("done")
                }
            }

            val badExec by tasks.registering(Exec::class) {
                commandLine("sh", "-c", "true")
            }

            val goodWorkingDirExec by tasks.registering(Exec::class) {
                workingDir = file("scripts")
                commandLine("./local-tool.sh")
            }

            val goodPropExec by tasks.registering(Exec::class) {
                inputs.property("toolVersion", "1.0")
                commandLine("sh", "-c", "true")
            }

            tasks.register("allCcTargets") {
                dependsOn(consumeClean, badExec, goodWorkingDirExec, goodPropExec)
            }
            """.trimIndent() + "\n"
        )

        // Pre-build classes so runtime classpath exists, while keeping build/gen COMPLETELY nonexistent!
        GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("classes")
            .build()
        assertFalse(projectDir.resolve("build/gen").exists())

        val ccReport = projectDir.resolve("build/reports/rewind/hermeticity-report.json")

        // 1. CC Store with only declared generated inputs read
        val storeClean = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "allCcTargets",
                "--configuration-cache",
                "-Prewind.traceTaskIo=true",
                "-Prewind.failOnHermeticityViolation=false"
            )
            .build()
        assertTrue(storeClean.output.contains("Configuration cache entry stored."), storeClean.output)

        val r1 = RewindJson.asObject(RewindJson.parse(ccReport.readText()))
        val r1Findings = RewindJson.asArray(r1["undeclaredInputs"]).map { RewindJson.asObject(it) }
        assertFalse(
            r1Findings.any {
                RewindJson.asString(it["taskPath"]) == ":consumeClean" &&
                    RewindJson.asString(it["kind"]) == "undeclared_file_input"
            },
            "CC store must respect generated upstream inputs and matching FileTree: $r1Findings"
        )
        assertTrue(
            r1Findings.any {
                RewindJson.asString(it["taskPath"]) == ":badExec" &&
                    RewindJson.asString(it["kind"]) == "undeclared_executable_input"
            },
            "AG-GBN-09 CC store must report undeclared_executable_input for :badExec: $r1Findings"
        )
        assertFalse(
            r1Findings.any {
                RewindJson.asString(it["taskPath"]) in setOf(":goodWorkingDirExec", ":goodPropExec") &&
                    RewindJson.asString(it["kind"]) == "undeclared_executable_input"
            },
            "AG-GBN-09 must allow workspace-relative workingDir script and tracked prop Exec under CC store: $r1Findings"
        )

        // 2. CC Reuse with --rerun-tasks (delete build/gen so upstream :gen regenerates it again!)
        assertTrue(projectDir.resolve("build/gen").deleteRecursively())
        val reuseClean = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "allCcTargets",
                "--rerun-tasks",
                "--configuration-cache",
                "-Prewind.traceTaskIo=true",
                "-Prewind.failOnHermeticityViolation=false"
            )
            .build()
        assertTrue(reuseClean.output.contains("Reusing configuration cache."), reuseClean.output)
        val r2 = RewindJson.asObject(RewindJson.parse(ccReport.readText()))
        val r2Findings = RewindJson.asArray(r2["undeclaredInputs"]).map { RewindJson.asObject(it) }
        assertFalse(
            r2Findings.any {
                RewindJson.asString(it["taskPath"]) == ":consumeClean" &&
                    RewindJson.asString(it["kind"]) == "undeclared_file_input"
            },
            "CC reuse must respect generated upstream inputs and matching FileTree: $r2Findings"
        )
        assertTrue(
            r2Findings.any {
                RewindJson.asString(it["taskPath"]) == ":badExec" &&
                    RewindJson.asString(it["kind"]) == "undeclared_executable_input"
            },
            "AG-GBN-09 CC reuse must report undeclared_executable_input for :badExec: $r2Findings"
        )
        assertFalse(
            r2Findings.any {
                RewindJson.asString(it["taskPath"]) in setOf(":goodWorkingDirExec", ":goodPropExec") &&
                    RewindJson.asString(it["kind"]) == "undeclared_executable_input"
            },
            "AG-GBN-09 must allow workspace-relative workingDir script and tracked prop Exec under CC reuse: $r2Findings"
        )

        // 3. Also verify excluded/unmatched reads inside generated FileTree ARE caught under CC!
        val storeBadRead = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "consumeClean",
                "--rerun-tasks",
                "--configuration-cache",
                "-Ptest.readExcluded=true",
                "-Prewind.traceTaskIo=true",
                "-Prewind.failOnHermeticityViolation=false"
            )
            .build()
        val r3 = RewindJson.asObject(RewindJson.parse(ccReport.readText()))
        val r3BadPaths = RewindJson.asArray(r3["undeclaredInputs"])
            .map { RewindJson.asObject(it) }
            .filter {
                RewindJson.asString(it["taskPath"]) == ":consumeClean" &&
                    RewindJson.asString(it["kind"]) == "undeclared_file_input"
            }
            .mapNotNull { RewindJson.asString(it["inputPath"]) }
            .toSet()
        assertTrue("build/gen/tree/skip/secret.json" in r3BadPaths, "Expected excluded tree file flagged: $r3BadPaths\n${storeBadRead.output}")
        assertTrue("build/gen/tree/other.txt" in r3BadPaths, "Expected non-included extension flagged: $r3BadPaths")
        assertTrue("build/gen/tree/.gitignore" in r3BadPaths, "Expected default-excluded .gitignore flagged: $r3BadPaths")
        assertFalse("build/gen/tree/keep.json" in r3BadPaths, "$r3BadPaths")
        assertFalse("build/gen/declared.txt" in r3BadPaths, "$r3BadPaths")
    }

    @Test
    fun `AG-GBN-02 unit capture preserves IntersectionPatternSet FileTree filters and collection outputDir roots`(
        @TempDir tempDir: File
    ) {
        val rootDir = tempDir.canonicalFile.resolve("ws").apply { mkdirs() }
        val project = ProjectBuilder.builder().withProjectDir(rootDir).build()

        val treeRoot = rootDir.resolve("build/gen-tree")
        val outputDirProducer = project.tasks.register("genColl", GenTreeProducerTask::class.java).get().apply {
            outFile.set(rootDir.resolve("build/unused-single.txt"))
            treeDir.set(rootDir.resolve("build/gen-coll-unused-tree"))
            dirOut.set(rootDir.resolve("build/gen-coll-dir"))
        }

        val consumer = project.tasks.register("treeConsumer").get().apply {
            val baseTree = project.fileTree(treeRoot) {
                include("**/*.txt")
            }.matching {
                exclude("**/ignored/**")
            }
            inputs.files(baseTree)
            inputs.files(outputDirProducer)
            doLast {}
        }

        @Suppress("UNCHECKED_CAST")
        val graphProxy = java.lang.reflect.Proxy.newProxyInstance(
            org.gradle.api.execution.TaskExecutionGraph::class.java.classLoader,
            arrayOf(org.gradle.api.execution.TaskExecutionGraph::class.java)
        ) { _, method, _ ->
            when (method.name) {
                "getAllTasks" -> listOf(outputDirProducer, consumer)
                "getDependencies" -> emptySet<org.gradle.api.Task>()
                else -> emptySet<org.gradle.api.Task>()
            }
        } as org.gradle.api.execution.TaskExecutionGraph

        val json = RewindHermeticityAuditor.captureSerializedTaskGraph(graphProxy, rootDir)
        val nodes = RewindHermeticityAuditor.parseSerializedTaskGraph(json)

        // Materialize files AFTER graph capture (simulating upstream execution after CC capture)
        val allowedTree = treeRoot.resolve("sub/good.txt").apply { parentFile.mkdirs(); writeText("ok") }
        val excludedTree = treeRoot.resolve("ignored/bad.txt").apply { parentFile.mkdirs(); writeText("bad") }
        val wrongExt = treeRoot.resolve("sub/bad.md").apply { writeText("md") }
        val collOk = rootDir.resolve("build/gen-coll-dir/nested/ok.dat").apply { parentFile.mkdirs(); writeText("dat") }
        val collGitignore = rootDir.resolve("build/gen-coll-dir/.gitignore").apply { writeText("ignore") }

        val findings = RewindHermeticityAuditor.analyzeSerializedUndeclaredInputs(
            nodes = nodes,
            rootDir = rootDir,
            tracedFiles = mapOf(
                consumer.path to setOf(
                    allowedTree.toPath(),
                    excludedTree.toPath(),
                    wrongExt.toPath(),
                    collOk.toPath(),
                    collGitignore.toPath()
                )
            ),
            tracedEnv = emptyMap(),
            tracedSysProps = emptyMap(),
            taskOutcomes = mapOf(
                consumer.path to RewindHermeticityAuditor.CacheTaskOutcome(consumer.path, "EXECUTED", false, emptyList())
            )
        )
        val undeclared = findings.filter { it.kind == "undeclared_file_input" }.mapNotNull { it.inputPath }.toSet()
        assertFalse("build/gen-tree/sub/good.txt" in undeclared, "$undeclared")
        assertFalse("build/gen-coll-dir/nested/ok.dat" in undeclared, "$undeclared")
        assertTrue("build/gen-tree/ignored/bad.txt" in undeclared, "IntersectionPatternSet exclude must hold: $undeclared")
        assertTrue("build/gen-tree/sub/bad.md" in undeclared, "PatternSet include must hold: $undeclared")
        assertTrue("build/gen-coll-dir/.gitignore" in undeclared, "Collection dir must still enforce default excludes: $undeclared")
    }

    // -------------------------------------------------------------------------
    // AG-GBN-10, AG-GBN-11, AG-GBN-12: Directory enumeration vs metadata probes,
    // `-pid` in task names, and FileAttributeView wrapping
    // -------------------------------------------------------------------------

    @Test
    fun `AG-GBN-10 distinguishes directory enumeration from metadata probes across forked manifests, observer, and CC`(
        @TempDir tempDir: File
    ) {
        val rootDir = tempDir.canonicalFile.resolve("ag10").apply { mkdirs() }
        val tracerJar = extractIoTracerJar(tempDir)
        val project = ProjectBuilder.builder().withProjectDir(rootDir).build()

        val declaredDir = rootDir.resolve("declared-dir").apply {
            mkdirs()
            resolve("sub").mkdirs()
            resolve("excluded").mkdirs()
        }
        val probedOnlyDir = rootDir.resolve("probed-only-dir").apply { mkdirs() }
        val enumeratedSecretDir = rootDir.resolve("secret-enum-dir").apply {
            mkdirs()
            resolve("entry.txt").writeText("secret")
        }

        val probeSrc = tempDir.resolve("Ag10Probe.java")
        probeSrc.writeText(
            """
            import java.nio.file.DirectoryStream;
            import java.nio.file.Files;
            import java.nio.file.Path;
            import java.nio.file.Paths;
            import java.nio.file.attribute.BasicFileAttributes;
            import java.util.stream.Stream;
            public class Ag10Probe {
                public static void main(String[] args) throws Exception {
                    Path declaredSub = Paths.get(args[0]);
                    Path declaredExcluded = Paths.get(args[1]);
                    Path probedOnly = Paths.get(args[2]);
                    Path secretEnum = Paths.get(args[3]);
                    // Incidental metadata probes on unlisted directory: must NOT trigger undeclared finding
                    Files.exists(probedOnly);
                    Files.isDirectory(probedOnly);
                    Files.readAttributes(probedOnly, BasicFileAttributes.class);
                    // Declared subtree enumeration: allowed
                    try (DirectoryStream<Path> ds = Files.newDirectoryStream(declaredSub)) {
                        for (Path p : ds) {}
                    }
                    // Excluded subtree enumeration: flagged
                    try (Stream<Path> s = Files.list(declaredExcluded)) {
                        s.count();
                    }
                    // Undeclared directory enumeration: flagged
                    try (Stream<Path> s = Files.list(secretEnum)) {
                        s.count();
                    }
                }
            }
            """.trimIndent() + "\n"
        )
        val compiler = ToolProvider.getSystemJavaCompiler()
        assertEquals(0, compiler.run(null, null, null, "-cp", tracerJar.path, probeSrc.path))

        val ioDir = tempDir.resolve("ag10-io").apply { mkdirs() }
        val rawManifest = ioDir.resolve("${RewindPlugin.sanitizeTaskPathForFile(":enumTask")}.json")
        val proc = ProcessBuilder(
            File(System.getProperty("java.home"), "bin/java").path,
            "-Xbootclasspath/a:${tracerJar.path}",
            "-cp", tempDir.path,
            "-Djava.nio.file.spi.DefaultFileSystemProvider=dev.rewind.gradle.tracer.RewindTaskIoFileSystemProvider",
            "-Drewind.taskIoManifest=${rawManifest.absolutePath}",
            "-Drewind.taskIoTaskPath=:enumTask",
            "-Drewind.taskIoInvocationId=inv-ag10",
            "Ag10Probe",
            declaredDir.resolve("sub").absolutePath,
            declaredDir.resolve("excluded").absolutePath,
            probedOnlyDir.absolutePath,
            enumeratedSecretDir.absolutePath
        ).directory(rootDir).redirectErrorStream(true).start()
        val out = proc.inputStream.bufferedReader().readText()
        assertEquals(0, proc.waitFor(), out)

        // Merge PID manifests via RewindMergeTaskIoManifestsAction and ensure enumeratedDirs are preserved
        RewindMergeTaskIoManifestsAction(rawManifest, ":enumTask", null).execute(
            project.tasks.register("dummyMerge").get()
        )
        assertTrue(rawManifest.isFile, "Expected merged manifest at ${rawManifest.absolutePath}")

        val enumTask = project.tasks.register("enumTask").get().apply {
            inputs.files(project.fileTree(declaredDir) { exclude("excluded/**") })
            doLast {}
        }
        val ingested = RewindHermeticityAuditor.ingestTaskIoManifests(listOf(ioDir), rootDir, expectedInvocationId = "inv-ag10")
        assertTrue(
            ingested.enumeratedDirsByTask[":enumTask"].orEmpty().any { it.endsWith("secret-enum-dir") },
            "Expected enumeratedDirs ingested: ${ingested.enumeratedDirsByTask}"
        )

        val liveFindings = RewindHermeticityAuditor.analyzeUndeclaredInputs(
            tasks = listOf(enumTask),
            rootDir = rootDir,
            tracedFiles = ingested.filesByTask,
            tracedEnv = ingested.envByTask,
            tracedSysProps = ingested.sysPropsByTask,
            taskOutcomes = mapOf(":enumTask" to RewindHermeticityAuditor.CacheTaskOutcome(":enumTask", "EXECUTED", false, emptyList())),
            tracedFileIsDir = ingested.fileIsDirByTask,
            tracedEnumeratedDirs = ingested.enumeratedDirsByTask
        )
        val livePaths = liveFindings.filter { it.kind == "undeclared_file_input" }.mapNotNull { it.inputPath }.toSet()
        assertTrue("secret-enum-dir" in livePaths, "Expected undeclared dir enumeration flagged: $livePaths")
        assertTrue("declared-dir/excluded" in livePaths, "Expected excluded tree dir enumeration flagged: $livePaths")
        assertFalse("probed-only-dir" in livePaths, "Incidental dir metadata probes must NOT be flagged: $livePaths")
        assertFalse("declared-dir/sub" in livePaths, "Allowed subtree enumeration must NOT be flagged: $livePaths")

        // Verify parity in CC serialized mode
        @Suppress("UNCHECKED_CAST")
        val graphProxy = java.lang.reflect.Proxy.newProxyInstance(
            org.gradle.api.execution.TaskExecutionGraph::class.java.classLoader,
            arrayOf(org.gradle.api.execution.TaskExecutionGraph::class.java)
        ) { _, method, _ ->
            when (method.name) {
                "getAllTasks" -> listOf(enumTask)
                else -> emptySet<org.gradle.api.Task>()
            }
        } as org.gradle.api.execution.TaskExecutionGraph
        val serNodes = RewindHermeticityAuditor.parseSerializedTaskGraph(
            RewindHermeticityAuditor.captureSerializedTaskGraph(graphProxy, rootDir)
        )
        val serFindings = RewindHermeticityAuditor.analyzeSerializedUndeclaredInputs(
            nodes = serNodes,
            rootDir = rootDir,
            tracedFiles = ingested.filesByTask,
            tracedEnv = ingested.envByTask,
            tracedSysProps = ingested.sysPropsByTask,
            taskOutcomes = mapOf(":enumTask" to RewindHermeticityAuditor.CacheTaskOutcome(":enumTask", "EXECUTED", false, emptyList())),
            tracedFileIsDir = ingested.fileIsDirByTask,
            tracedEnumeratedDirs = ingested.enumeratedDirsByTask
        )
        val serPaths = serFindings.filter { it.kind == "undeclared_file_input" }.mapNotNull { it.inputPath }.toSet()
        assertEquals(livePaths, serPaths, "CC serialized path must match live path for directory enumerations")
    }

    @Test
    fun `AG-GBN-11 task names containing -pid keep per-worker PID manifest suffix end-to-end`(
        @TempDir tempDir: File
    ) {
        val projectDir = tempDir.canonicalFile.resolve("ag11").apply { mkdirs() }
        val secretFile = projectDir.resolve("secret-pid.txt").apply { writeText("secret\n") }
        projectDir.resolve("src/main/java/demo/PidApp.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package demo;
                import java.nio.file.Files;
                import java.nio.file.Paths;
                public class PidApp {
                    public static void main(String[] args) throws Exception {
                        Files.readAllBytes(Paths.get(args[0]));
                    }
                }
                """.trimIndent() + "\n"
            )
        }
        projectDir.resolve("settings.gradle.kts").writeText("rootProject.name = \"ag11\"\n")
        projectDir.resolve("build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }

            tasks.register<JavaExec>("test-pid-reuse") {
                dependsOn("classes")
                classpath = sourceSets["main"].runtimeClasspath
                mainClass.set("demo.PidApp")
                args("${secretFile.invariantSeparatorsPath}")
                outputs.file(layout.buildDirectory.file("pid-task-out.txt"))
                doLast {
                    outputs.files.singleFile.writeText("ok")
                }
            }
            """.trimIndent() + "\n"
        )

        GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "test-pid-reuse",
                "-Prewind.traceTaskIo=true",
                "-Prewind.failOnHermeticityViolation=false"
            )
            .build()

        val taskIoDir = projectDir.resolve("build/reports/rewind/task-io")
        val sanitized = RewindPlugin.sanitizeTaskPathForFile(":test-pid-reuse")
        val canonical = taskIoDir.resolve("$sanitized.json")
        val pidFiles = pidManifestFilesFor(canonical)
        assertTrue(
            pidFiles.isNotEmpty() && pidFiles.all { it.name.matches(Regex("${Regex.escape(sanitized)}-pid[0-9]+\\.json")) },
            "Expected terminal -pid<digits>.json manifest(s) for :test-pid-reuse in ${taskIoDir.list()?.toList()}"
        )
        assertTrue(canonical.isFile, "Expected merged canonical manifest for :test-pid-reuse")

        val reportObj = RewindJson.asObject(
            RewindJson.parse(projectDir.resolve("build/reports/rewind/hermeticity-report.json").readText())
        )
        val undeclared = RewindJson.asArray(reportObj["undeclaredInputs"]).map { RewindJson.asObject(it) }
        assertTrue(
            undeclared.any {
                RewindJson.asString(it["taskPath"]) == ":test-pid-reuse" &&
                    RewindJson.asString(it["kind"]) == "undeclared_file_input" &&
                    RewindJson.asString(it["inputPath"]) == "secret-pid.txt"
            },
            "Expected undeclared_file_input attributed to :test-pid-reuse: $undeclared"
        )
    }

    @Test
    fun `AG-GBN-12 getFileAttributeView wraps views so reads record and write-only setters do not`(
        @TempDir tempDir: File
    ) {
        val prevManifest = System.getProperty("rewind.taskIoManifest")
        val manifestPath = tempDir.toPath().resolve("ag12-manifest.json").toAbsolutePath().normalize().toString()
        System.setProperty("rewind.taskIoManifest", manifestPath)
        RewindTaskIoFileSystemProvider.clearRecordedStateForTesting()
        try {
            val provider = RewindTaskIoFileSystemProvider(FileSystems.getDefault().provider())
            val readTarget = tempDir.toPath().resolve("attr-read.txt").also {
                Files.write(it, "read".toByteArray(StandardCharsets.UTF_8))
            }
            val writeOnlyTarget = tempDir.toPath().resolve("attr-write-only.txt").also {
                Files.write(it, "write".toByteArray(StandardCharsets.UTF_8))
            }
            val ownerReadTarget = tempDir.toPath().resolve("owner-read.txt").also {
                Files.write(it, "owner".toByteArray(StandardCharsets.UTF_8))
            }
            val posixWriteTarget = tempDir.toPath().resolve("posix-write-only.txt").also {
                Files.write(it, "posix".toByteArray(StandardCharsets.UTF_8))
            }

            // Read via BasicFileAttributeView.readAttributes()
            val basicReadView = provider.getFileAttributeView(
                provider.getPath(readTarget.toUri()),
                BasicFileAttributeView::class.java
            )
            assertEquals("basic", basicReadView.name())
            assertTrue(
                RewindTaskIoFileSystemProvider.snapshotRecordedReadsForTesting().isEmpty(),
                "Calling view.name() must not record a read"
            )
            assertTrue(basicReadView.readAttributes().isRegularFile)

            // Write-only via BasicFileAttributeView.setTimes()
            val basicWriteView = provider.getFileAttributeView(
                provider.getPath(writeOnlyTarget.toUri()),
                BasicFileAttributeView::class.java
            )
            basicWriteView.setTimes(FileTime.fromMillis(1_500_000L), null, null)

            // Read via FileOwnerAttributeView.getOwner()
            val ownerView = provider.getFileAttributeView(
                provider.getPath(ownerReadTarget.toUri()),
                FileOwnerAttributeView::class.java
            )
            if (ownerView != null) {
                ownerView.owner
            }

            // Write-only via PosixFileAttributeView.setPermissions()
            val posixView = provider.getFileAttributeView(
                provider.getPath(posixWriteTarget.toUri()),
                PosixFileAttributeView::class.java
            )
            if (posixView != null) {
                posixView.setPermissions(
                    setOf(PosixFilePermission.OWNER_READ, PosixFilePermission.OWNER_WRITE)
                )
            }

            val reads = RewindTaskIoFileSystemProvider.snapshotRecordedReadsForTesting()
            fun norm(p: Path) = p.toAbsolutePath().normalize().toString()
            assertTrue(norm(readTarget) in reads, "view.readAttributes() must record read: $reads")
            assertFalse(norm(writeOnlyTarget) in reads, "view.setTimes() must NOT record read: $reads")
            if (ownerView != null) {
                assertTrue(norm(ownerReadTarget) in reads, "ownerView.getOwner() must record read: $reads")
            }
            if (posixView != null) {
                assertFalse(norm(posixWriteTarget) in reads, "posixView.setPermissions() must NOT record read: $reads")
            }
        } finally {
            RewindTaskIoFileSystemProvider.clearRecordedStateForTesting()
            if (prevManifest == null) {
                System.clearProperty("rewind.taskIoManifest")
            } else {
                System.setProperty("rewind.taskIoManifest", prevManifest)
            }
        }
    }
}
