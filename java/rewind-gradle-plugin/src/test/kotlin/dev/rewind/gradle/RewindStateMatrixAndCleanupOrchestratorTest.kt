package dev.rewind.gradle

import org.gradle.api.GradleException
import org.gradle.testkit.runner.GradleRunner
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNotEquals
import org.junit.jupiter.api.Assertions.assertNotNull
import org.junit.jupiter.api.Assertions.assertNull
import org.junit.jupiter.api.Assertions.assertThrows
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import java.io.File
import java.nio.file.Files
import java.nio.file.LinkOption
import java.nio.file.attribute.PosixFilePermission

class RewindStateMatrixAndCleanupOrchestratorTest {

    // -------------------------------------------------------------------------
    // RewindStateMatrixTask (rewindStateMatrix)
    // -------------------------------------------------------------------------

    @Test
    fun `rewindStateMatrix passes on clean reproducible jar with 7 orthogonal cells`(@TempDir tempDir: File) {
        val (initScriptFile, pluginJar) = RewindBuildOrchestratorsTestSupport.prepareInitAndPluginJar(tempDir)

        val cleanDir = File(tempDir, "matrix-clean").apply { mkdirs() }
        File(cleanDir, "settings.gradle.kts").writeText("rootProject.name = \"matrix-clean\"\n")
        File(cleanDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
            }

            tasks.named<Jar>("jar") {
                isPreserveFileTimestamps = false
                isReproducibleFileOrder = true
            }
            """.trimIndent()
        )
        File(cleanDir, "src/main/java/demo/Clean.java").apply {
            parentFile.mkdirs()
            writeText("package demo; public class Clean { public static int v() { return 1; } }\n")
        }

        val cleanResult = GradleRunner.create()
            .withProjectDir(cleanDir)
            .withArguments(
                "rewindStateMatrix",
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Prewind.buildTasks=jar",
                "--max-workers=2",
                "-Dorg.gradle.daemon=false"
            )
            .build()

        val cleanReportFile = File(cleanDir, "build/reports/rewind/state-matrix.json")
        assertTrue(cleanReportFile.isFile, "Expected state-matrix.json:\n${cleanResult.output}")
        val cleanReport = RewindJson.asObject(RewindJson.parse(cleanReportFile.readText()))
        assertEquals("rewind-state-matrix/v1", RewindJson.asString(cleanReport["schemaVersion"]))
        assertEquals("clean", RewindJson.asString(cleanReport["status"]), cleanReportFile.readText())

        val cells = RewindJson.asArray(cleanReport["cells"]).map { RewindJson.asObject(it) }
        assertEquals(7, cells.size, cleanReportFile.readText())
        val cellIds = cells.mapNotNull { RewindJson.asString(it["cellId"]) }
        assertTrue(
            cellIds.contains("clean_nocache_daemon_nocc"),
            "Expected clean_nocache_daemon_nocc in cells: $cellIds"
        )

        assertEquals(1, RewindJson.asArray(cleanReport["outputVariants"]).size, cleanReportFile.readText())

        val cleanFlips = RewindJson.asArray(cleanReport["axisFlips"]).map { RewindJson.asObject(it) }
        assertEquals(4, cleanFlips.size, cleanReportFile.readText())
        assertTrue(
            cleanFlips.none {
                RewindJson.asBoolean(it["passFailFlipped"]) || RewindJson.asBoolean(it["outputHashFlipped"])
            },
            "Expected no flipped axes on clean project: ${cleanReportFile.readText()}"
        )

        val flipsByAxis = cleanFlips.associateBy { RewindJson.asString(it["axis"]) }
        val daemonFlip = checkNotNull(flipsByAxis["daemon"]) { "Missing daemon axis flip: $cleanFlips" }
        assertEquals("clean_nocache_nodaemon_nocc", RewindJson.asString(daemonFlip["baselineCell"]))
        assertEquals("clean_nocache_daemon_nocc", RewindJson.asString(daemonFlip["comparedCell"]))

        val buildCacheFlip = checkNotNull(flipsByAxis["build_cache"]) { "Missing build_cache axis flip: $cleanFlips" }
        assertEquals("clean_nocache_daemon_nocc", RewindJson.asString(buildCacheFlip["baselineCell"]))
        assertEquals("clean_cache_hit_daemon_nocc", RewindJson.asString(buildCacheFlip["comparedCell"]))

        val ccFlip = checkNotNull(flipsByAxis["configuration_cache"]) {
            "Missing configuration_cache axis flip: $cleanFlips"
        }
        assertEquals("clean_nocache_daemon_nocc", RewindJson.asString(ccFlip["baselineCell"]))
        assertEquals("clean_nocache_daemon_cc_reuse", RewindJson.asString(ccFlip["comparedCell"]))
    }

    @Test
    fun `rewindStateMatrix fails on incremental drift`(@TempDir tempDir: File) {
        val (initScriptFile, pluginJar) = RewindBuildOrchestratorsTestSupport.prepareInitAndPluginJar(tempDir)

        val driftDir = File(tempDir, "matrix-drift").apply { mkdirs() }
        File(driftDir, "settings.gradle.kts").writeText("rootProject.name = \"matrix-drift\"\n")
        File(driftDir, "build.gradle.kts").writeText(
            """
            plugins {
                base
            }

            val drift by tasks.registering {
                val outFile = layout.buildDirectory.file("drift/out.txt")
                outputs.file(outFile)
                outputs.upToDateWhen { false }
                doLast {
                    val f = outFile.get().asFile
                    f.parentFile.mkdirs()
                    val prev = if (f.exists()) f.readText() else ""
                    f.writeText(prev + "line\n")
                }
            }
            """.trimIndent()
        )

        val driftResult = GradleRunner.create()
            .withProjectDir(driftDir)
            .withArguments(
                "rewindStateMatrix",
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Prewind.buildTasks=drift",
                "--max-workers=2",
                "-Dorg.gradle.daemon=false"
            )
            .buildAndFail()

        val driftReportFile = File(driftDir, "build/reports/rewind/state-matrix.json")
        assertTrue(driftReportFile.isFile, "Expected state-matrix.json on drift:\n${driftResult.output}")
        val driftReport = RewindJson.asObject(RewindJson.parse(driftReportFile.readText()))
        assertEquals("rewind-state-matrix/v1", RewindJson.asString(driftReport["schemaVersion"]))
        assertEquals("state_matrix_drift", RewindJson.asString(driftReport["status"]), driftReportFile.readText())
        assertTrue(
            RewindJson.asArray(driftReport["outputVariants"]).size >= 2,
            "Expected >= 2 outputVariants: ${driftReportFile.readText()}"
        )
        val driftFlips = RewindJson.asArray(driftReport["axisFlips"]).map { RewindJson.asObject(it) }
        val cleanVsInc = driftFlips.firstOrNull { RewindJson.asString(it["axis"]) == "clean_vs_incremental" }
        assertNotNull(cleanVsInc, "Missing clean_vs_incremental axis flip: ${driftReportFile.readText()}")
        assertTrue(
            RewindJson.asBoolean(cleanVsInc!!["outputHashFlipped"]),
            "Expected clean_vs_incremental outputHashFlipped=true: ${driftReportFile.readText()}"
        )
    }

    // -------------------------------------------------------------------------
    // RewindCheckIncrementalCleanupTask (rewindCheckIncrementalCleanup)
    // -------------------------------------------------------------------------

    @Test
    fun `rewindCheckIncrementalCleanup detects stale Copy output`(@TempDir tempDir: File) {
        val (initScriptFile, pluginJar) = RewindBuildOrchestratorsTestSupport.prepareInitAndPluginJar(tempDir)

        val copyDir = File(tempDir, "inc-copy").apply { mkdirs() }
        File(copyDir, "settings.gradle.kts").writeText("rootProject.name = \"inc-copy\"\n")
        File(copyDir, "build.gradle.kts").writeText(
            """
            import org.gradle.api.DefaultTask
            import org.gradle.api.file.DirectoryProperty
            import org.gradle.api.file.FileType
            import org.gradle.api.tasks.InputDirectory
            import org.gradle.api.tasks.OutputDirectory
            import org.gradle.api.tasks.TaskAction
            import org.gradle.work.ChangeType
            import org.gradle.work.Incremental
            import org.gradle.work.InputChanges

            plugins {
                base
            }

            abstract class BuggyIncrementalCopyTask : DefaultTask() {
                @get:Incremental
                @get:InputDirectory
                abstract val srcDir: DirectoryProperty

                @get:OutputDirectory
                abstract val outDir: DirectoryProperty

                @TaskAction
                fun copyFiles(inputChanges: InputChanges) {
                    val destRoot = outDir.get().asFile
                    destRoot.mkdirs()
                    inputChanges.getFileChanges(srcDir).forEach { change ->
                        if (change.fileType == FileType.FILE && change.changeType != ChangeType.REMOVED) {
                            change.file.copyTo(java.io.File(destRoot, change.file.name), overwrite = true)
                        }
                    }
                }
            }

            tasks.register<BuggyIncrementalCopyTask>("copyData") {
                srcDir.set(layout.projectDirectory.dir("src/data"))
                outDir.set(layout.buildDirectory.dir("copied"))
            }
            """.trimIndent()
        )
        File(copyDir, "src/data/a.txt").apply { parentFile.mkdirs(); writeText("alpha\n") }
        File(copyDir, "src/data/b.txt").apply { parentFile.mkdirs(); writeText("beta\n") }

        val copyResult = GradleRunner.create()
            .withProjectDir(copyDir)
            .withArguments(
                "rewindCheckIncrementalCleanup",
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Prewind.buildTasks=copyData",
                "-Prewind.inputFile=src/data/a.txt",
                "-Prewind.mutation=delete",
                "--max-workers=2",
                "-Dorg.gradle.daemon=false"
            )
            .buildAndFail()

        val copyReportFile = File(copyDir, "build/reports/rewind/incremental-cleanup.json")
        assertTrue(copyReportFile.isFile, "Expected incremental-cleanup.json:\n${copyResult.output}")
        val copyReport = RewindJson.asObject(RewindJson.parse(copyReportFile.readText()))
        assertEquals("rewind-incremental-cleanup/v1", RewindJson.asString(copyReport["schemaVersion"]))
        assertEquals(
            "missing_incremental_cleanup",
            RewindJson.asString(copyReport["status"]),
            copyReportFile.readText()
        )
        val findings = RewindJson.asArray(copyReport["findings"]).map { RewindJson.asObject(it) }
        assertTrue(
            findings.any {
                RewindJson.asString(it["kind"]) == "missing_incremental_cleanup" &&
                    RewindJson.asBoolean(it["staleInIncremental"]) &&
                    RewindJson.asString(it["artifactPath"])?.contains("a.txt") == true
            },
            "Expected stale a.txt finding in ${copyReportFile.readText()}"
        )
    }

    @Test
    fun `rewindCheckIncrementalCleanup passes with Sync`(@TempDir tempDir: File) {
        val (initScriptFile, pluginJar) = RewindBuildOrchestratorsTestSupport.prepareInitAndPluginJar(tempDir)

        val syncDir = File(tempDir, "inc-sync").apply { mkdirs() }
        File(syncDir, "settings.gradle.kts").writeText("rootProject.name = \"inc-sync\"\n")
        File(syncDir, "build.gradle.kts").writeText(
            """
            plugins {
                base
            }

            tasks.register<Sync>("copyData") {
                from("src/data")
                into(layout.buildDirectory.dir("copied"))
            }
            """.trimIndent()
        )
        File(syncDir, "src/data/a.txt").apply { parentFile.mkdirs(); writeText("alpha\n") }
        File(syncDir, "src/data/b.txt").apply { parentFile.mkdirs(); writeText("beta\n") }

        val syncResult = GradleRunner.create()
            .withProjectDir(syncDir)
            .withArguments(
                "rewindCheckIncrementalCleanup",
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Prewind.buildTasks=copyData",
                "-Prewind.inputFile=src/data/a.txt",
                "-Prewind.mutation=delete",
                "--max-workers=2",
                "-Dorg.gradle.daemon=false"
            )
            .build()

        val syncReportFile = File(syncDir, "build/reports/rewind/incremental-cleanup.json")
        assertTrue(syncReportFile.isFile, "Expected clean incremental-cleanup.json:\n${syncResult.output}")
        val syncReport = RewindJson.asObject(RewindJson.parse(syncReportFile.readText()))
        assertEquals("rewind-incremental-cleanup/v1", RewindJson.asString(syncReport["schemaVersion"]))
        assertEquals("clean", RewindJson.asString(syncReport["status"]), syncReportFile.readText())
        assertEquals(0, RewindJson.asArray(syncReport["findings"]).size, syncReportFile.readText())
    }

    // -------------------------------------------------------------------------
    // RW-01: Candidate path validation & mutation failure propagation
    // -------------------------------------------------------------------------

    @Test
    fun `selectCandidateInputs and applyMutation validate workspace containment and propagate failures`(@TempDir tempDir: File) {
        val rootDir = File(tempDir, "root").apply { mkdirs() }
        val workspace = File(tempDir, "workspace").apply { mkdirs() }
        val outsideFile = File(tempDir, "outside.txt").apply { writeText("secret\n") }
        val validFile = File(workspace, "src/data/a.txt").apply {
            parentFile.mkdirs()
            writeText("alpha\n")
        }
        File(rootDir, "src/data/a.txt").apply {
            parentFile.mkdirs()
            writeText("alpha\n")
        }
        val symlinkInside = File(workspace, "src/data/escape.txt").toPath()
        Files.createSymbolicLink(symlinkInside, outsideFile.toPath())

        // 1. Explicit inputs with traversal / root prefixes / outside symlinks are rejected
        for (bad in listOf("../outside.txt", "src/../../outside.txt", "/etc/passwd", "\\outside.txt", "C:/outside.txt", "src/data/escape.txt")) {
            assertThrows(GradleException::class.java) {
                RewindCheckIncrementalCleanupTask.selectCandidateInputs(
                    rootDir = rootDir,
                    baselineDir = workspace,
                    explicitInput = bad,
                    manifest = emptyList(),
                    maxInputs = 5
                )
            }
        }

        // Valid relative path with '.' normalizes cleanly
        assertEquals(
            listOf("src/data/a.txt"),
            RewindCheckIncrementalCleanupTask.selectCandidateInputs(
                rootDir = rootDir,
                baselineDir = workspace,
                explicitInput = "src/./data/a.txt",
                manifest = emptyList(),
                maxInputs = 5
            )
        )

        // 2. Manifest-derived inputs with '..' or root prefixes are ignored while valid ones stay
        val manifest = listOf(
            RewindHermeticityAuditor.TaskIoManifestEntry(
                taskPath = ":compile",
                didWork = true,
                skipped = false,
                isTestTask = false,
                hasActions = true,
                inputProperties = emptyMap(),
                inputFiles = linkedMapOf(
                    "../outside.txt" to "h1",
                    "/outside.txt" to "h2",
                    "src/../../outside.txt" to "h3",
                    "src/data/escape.txt" to "h4",
                    "src/data/a.txt" to "h5"
                ),
                outputFiles = emptyMap()
            )
        )
        assertEquals(
            listOf("src/data/a.txt"),
            RewindCheckIncrementalCleanupTask.selectCandidateInputs(
                rootDir = rootDir,
                baselineDir = workspace,
                explicitInput = null,
                manifest = manifest,
                maxInputs = 5
            )
        )
        assertTrue(outsideFile.isFile, "Outside file must remain untouched")

        // 3. applyMutation validates path containment before delete/rename
        for (bad in listOf("../outside.txt", "src/../../outside.txt", "/etc/passwd", "src/data/escape.txt")) {
            assertThrows(GradleException::class.java) {
                RewindCheckIncrementalCleanupTask.applyMutation(workspace, bad, "delete")
            }
            assertThrows(GradleException::class.java) {
                RewindCheckIncrementalCleanupTask.applyMutation(workspace, bad, "rename")
            }
        }
        assertTrue(outsideFile.isFile, "Outside file must never be mutated")

        // 4. applyMutation propagates failed delete() (non-empty directory cannot be deleted via File.delete())
        val nonEmptyDirRel = "src/nonempty"
        File(workspace, "$nonEmptyDirRel/child.txt").apply {
            parentFile.mkdirs()
            writeText("keep\n")
        }
        assertThrows(GradleException::class.java) {
            RewindCheckIncrementalCleanupTask.applyMutation(workspace, nonEmptyDirRel, "delete")
        }

        // 5. applyMutation propagates failed renameTo() when destination is a non-empty directory
        val collisionRenamed = File(workspace, "src/data/a.txt.renamed/nested.txt").apply {
            parentFile.mkdirs()
            writeText("blocker\n")
        }
        assertTrue(collisionRenamed.isFile)
        assertThrows(GradleException::class.java) {
            RewindCheckIncrementalCleanupTask.applyMutation(workspace, "src/data/a.txt", "rename")
        }
        assertTrue(validFile.isFile)
    }

    // -------------------------------------------------------------------------
    // RW-09: Custom projectBuildDirs & inconclusive explicit outputFiles
    // -------------------------------------------------------------------------

    @Test
    fun `rewindStateMatrix and rewindCheckIncrementalCleanup handle custom layout buildDirectory and inconclusive outputFiles`(
        @TempDir tempDir: File
    ) {
        val (initScriptFile, pluginJar) = RewindBuildOrchestratorsTestSupport.prepareInitAndPluginJar(tempDir)

        // 1. Custom buildDirectory in RewindMatrixAndCleanupSupport
        val customWs = File(tempDir, "custom-ws").apply { mkdirs() }
        val customOut = File(customWs, "custom-out").apply { mkdirs() }
        val subTarget = File(customWs, "sub/target").apply { mkdirs() }
        File(customOut, "libs/app.jar").apply { parentFile.mkdirs(); writeText("jar1") }
        File(subTarget, "classes/Main.class").apply { parentFile.mkdirs(); writeText("cls1") }
        File(customOut, "reports/rewind/ignore.json").apply { parentFile.mkdirs(); writeText("{}") }
        File(customWs, "src/main/Keep.java").apply { parentFile.mkdirs(); writeText("class Keep {}") }

        val relDirs = RewindMatrixAndCleanupSupport.toWorkspaceRelativeBuildDirs(
            customWs,
            listOf(customOut, subTarget)
        )
        assertEquals(listOf("custom-out", "sub/target"), relDirs)

        val hashed = RewindMatrixAndCleanupSupport.hashBuildOutputs(
            rootDir = customWs,
            explicitPatterns = emptyList(),
            relativeBuildDirs = relDirs
        )
        assertEquals(
            setOf("custom-out/libs/app.jar", "sub/target/classes/Main.class"),
            hashed.keys
        )

        val snap = File(tempDir, "custom-snap")
        RewindMatrixAndCleanupSupport.snapshotBuildOutputs(
            projectDir = customWs,
            destSnapDir = snap,
            relativeBuildDirs = relDirs
        )
        assertTrue(File(snap, "custom-out/libs/app.jar").isFile)
        assertTrue(File(snap, "sub/target/classes/Main.class").isFile)
        assertFalse(File(snap, "custom-out/reports/rewind/ignore.json").exists())

        RewindMatrixAndCleanupSupport.deleteBuildDirectories(
            rootDir = customWs,
            relativeBuildDirs = relDirs,
            includeConventionBuildDirs = true
        )
        assertFalse(customOut.exists())
        assertFalse(subTarget.exists())
        assertTrue(File(customWs, "src/main/Keep.java").isFile)

        // 2. End-to-end rewindStateMatrix with custom layout.buildDirectory ("custom-out") & no clean task
        val matrixDir = File(tempDir, "custom-matrix").apply { mkdirs() }
        File(matrixDir, "settings.gradle.kts").writeText("rootProject.name = \"custom-matrix\"\n")
        File(matrixDir, "build.gradle.kts").writeText(
            """
            layout.buildDirectory.set(layout.projectDirectory.dir("custom-out"))

            val gen by tasks.registering {
                val outFile = layout.buildDirectory.file("generated/out.txt")
                outputs.file(outFile)
                doLast {
                    val f = outFile.get().asFile
                    f.parentFile.mkdirs()
                    f.writeText("deterministic\n")
                }
            }
            """.trimIndent()
        )

        val matrixResult = GradleRunner.create()
            .withProjectDir(matrixDir)
            .withArguments(
                "rewindStateMatrix",
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Prewind.buildTasks=gen",
                "-Prewind.outputFiles=custom-out/generated/*.txt",
                "--max-workers=2",
                "-Dorg.gradle.daemon=false"
            )
            .build()

        val matrixReportFile = File(matrixDir, "custom-out/reports/rewind/state-matrix.json")
        assertTrue(matrixReportFile.isFile, "Expected custom-out state-matrix.json:\n${matrixResult.output}")
        val matrixReport = RewindJson.asObject(RewindJson.parse(matrixReportFile.readText()))
        assertEquals("clean", RewindJson.asString(matrixReport["status"]), matrixReportFile.readText())
        val variants = RewindJson.asArray(matrixReport["outputVariants"]).map { RewindJson.asObject(it) }
        assertEquals(1, variants.size)
        val hashedFiles = RewindJson.asObject(variants[0]["files"])
        assertTrue(
            hashedFiles.containsKey("custom-out/generated/out.txt"),
            "Expected custom-out/generated/out.txt in hashed outputs: $hashedFiles"
        )

        // 3. Explicit outputFiles matching zero files reports inconclusive (never clean)
        val inconclusiveResult = GradleRunner.create()
            .withProjectDir(matrixDir)
            .withArguments(
                "rewindStateMatrix",
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Prewind.buildTasks=gen",
                "-Prewind.outputFiles=custom-out/does-not-exist/*.jar",
                "--max-workers=2",
                "-Dorg.gradle.daemon=false"
            )
            .build()
        val inconclusiveReport = RewindJson.asObject(RewindJson.parse(matrixReportFile.readText()))
        assertEquals(
            "inconclusive",
            RewindJson.asString(inconclusiveReport["status"]),
            "Expected inconclusive status when explicit outputFiles matched 0 files:\n${inconclusiveResult.output}\n${matrixReportFile.readText()}"
        )

        // 4. End-to-end rewindCheckIncrementalCleanup detects stale outputs under custom-out
        val incCustomDir = File(tempDir, "custom-inc").apply { mkdirs() }
        File(incCustomDir, "settings.gradle.kts").writeText("rootProject.name = \"custom-inc\"\n")
        File(incCustomDir, "build.gradle.kts").writeText(
            """
            import org.gradle.api.DefaultTask
            import org.gradle.api.file.DirectoryProperty
            import org.gradle.api.file.FileType
            import org.gradle.api.tasks.InputDirectory
            import org.gradle.api.tasks.OutputDirectory
            import org.gradle.api.tasks.TaskAction
            import org.gradle.work.ChangeType
            import org.gradle.work.Incremental
            import org.gradle.work.InputChanges

            layout.buildDirectory.set(layout.projectDirectory.dir("custom-out"))

            abstract class BuggyCustomOutTask : DefaultTask() {
                @get:Incremental
                @get:InputDirectory
                abstract val srcDir: DirectoryProperty

                @get:OutputDirectory
                abstract val outDir: DirectoryProperty

                @TaskAction
                fun copyFiles(inputChanges: InputChanges) {
                    val destRoot = outDir.get().asFile
                    destRoot.mkdirs()
                    inputChanges.getFileChanges(srcDir).forEach { change ->
                        if (change.fileType == FileType.FILE && change.changeType != ChangeType.REMOVED) {
                            change.file.copyTo(java.io.File(destRoot, change.file.name), overwrite = true)
                        }
                    }
                }
            }

            tasks.register<BuggyCustomOutTask>("copyData") {
                srcDir.set(layout.projectDirectory.dir("src/data"))
                outDir.set(layout.buildDirectory.dir("copied"))
            }
            """.trimIndent()
        )
        File(incCustomDir, "src/data/a.txt").apply { parentFile.mkdirs(); writeText("alpha\n") }
        File(incCustomDir, "src/data/b.txt").apply { parentFile.mkdirs(); writeText("beta\n") }

        GradleRunner.create()
            .withProjectDir(incCustomDir)
            .withArguments(
                "rewindCheckIncrementalCleanup",
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Prewind.buildTasks=copyData",
                "-Prewind.inputFile=src/data/a.txt",
                "-Prewind.mutation=delete",
                "--max-workers=2",
                "-Dorg.gradle.daemon=false"
            )
            .buildAndFail()

        val incReportFile = File(incCustomDir, "custom-out/reports/rewind/incremental-cleanup.json")
        assertTrue(incReportFile.isFile)
        val incReport = RewindJson.asObject(RewindJson.parse(incReportFile.readText()))
        assertEquals("missing_incremental_cleanup", RewindJson.asString(incReport["status"]), incReportFile.readText())
        val incFindings = RewindJson.asArray(incReport["findings"]).map { RewindJson.asObject(it) }
        assertTrue(
            incFindings.any { RewindJson.asString(it["artifactPath"]) == "custom-out/copied/a.txt" },
            "Expected stale finding inside custom-out/copied/a.txt: ${incReportFile.readText()}"
        )
    }

    @Test
    fun `temp workspace cleanup does not follow directory symlinks`(@TempDir tempDir: File) {
        val externalTarget = File(tempDir, "external-ws-target").apply { mkdirs() }
        val survivor = File(externalTarget, "keep.txt").apply { writeText("keep-me\n") }

        val tempWorkDir = Files.createTempDirectory("rewind-ws-test-").toFile()
        val workspace = File(tempWorkDir, "workspace").apply { mkdirs() }
        File(workspace, "build/out.txt").apply { parentFile.mkdirs(); writeText("out") }
        val linkPath = File(workspace, "build/ext-link").toPath()
        Files.createSymbolicLink(linkPath, externalTarget.toPath())

        // Deleting tempWorkDir via deleteWithoutFollowingLinks must unlink the symlink without touching externalTarget
        assertTrue(RewindStaleOutputCleaner.deleteWithoutFollowingLinks(tempWorkDir.toPath()))
        assertFalse(tempWorkDir.exists())
        assertTrue(externalTarget.isDirectory)
        assertTrue(survivor.isFile && survivor.readText() == "keep-me\n")

        // RewindMatrixAndCleanupSupport.copyWorkspace & snapshotBuildOutputs pre-clean dest dirs without following symlinks
        val src = File(tempDir, "src-ws").apply { mkdirs() }
        File(src, "build/a.txt").apply { parentFile.mkdirs(); writeText("a\n") }
        val dest = File(tempDir, "dest-ws").apply { mkdirs() }
        Files.createSymbolicLink(File(dest, "linked").toPath(), externalTarget.toPath())
        RewindMatrixAndCleanupSupport.copyWorkspace(src, dest, excludeBuildAndGradle = true)
        assertFalse(Files.exists(File(dest, "linked").toPath(), LinkOption.NOFOLLOW_LINKS))
        assertTrue(survivor.isFile && survivor.readText() == "keep-me\n")

        val snap = File(tempDir, "snap-ws").apply { mkdirs() }
        Files.createSymbolicLink(File(snap, "linked").toPath(), externalTarget.toPath())
        RewindMatrixAndCleanupSupport.snapshotBuildOutputs(src, snap)
        assertFalse(Files.exists(File(snap, "linked").toPath(), LinkOption.NOFOLLOW_LINKS))
        assertTrue(survivor.isFile && survivor.readText() == "keep-me\n")
    }

    @Test
    fun `rewindCheckIncrementalCleanup classifies empty candidates and paired failures as inconclusive`(@TempDir tempDir: File) {
        // 1. Unit tests on classifyOutcome
        val emptyClass = RewindCheckIncrementalCleanupTask.classifyOutcome(emptyList(), emptyList())
        assertEquals("inconclusive", emptyClass.status)
        assertEquals(0, emptyClass.successfulComparisons)
        assertNotNull(emptyClass.inconclusiveReason)

        val pairedFailClass = RewindCheckIncrementalCleanupTask.classifyOutcome(
            testedInputs = listOf(
                RewindCheckIncrementalCleanupTask.TestedInputRecord(
                    inputPath = "src/main/java/Dep.java",
                    incPassed = false,
                    incExitCode = 1,
                    cleanPassed = false,
                    cleanExitCode = 1,
                    findingCount = 0,
                    incErrorSummary = "compile error",
                    cleanErrorSummary = "compile error",
                    compared = false
                )
            ),
            findings = emptyList()
        )
        assertEquals("inconclusive", pairedFailClass.status)
        assertEquals(0, pairedFailClass.successfulComparisons)
        assertNotNull(pairedFailClass.inconclusiveReason)

        val mismatchClass = RewindCheckIncrementalCleanupTask.classifyOutcome(
            testedInputs = listOf(
                RewindCheckIncrementalCleanupTask.TestedInputRecord(
                    inputPath = "src/main/java/Dep.java",
                    incPassed = false,
                    incExitCode = 1,
                    cleanPassed = true,
                    cleanExitCode = 0,
                    findingCount = 0,
                    incErrorSummary = "inc failed",
                    cleanErrorSummary = null,
                    compared = false
                )
            ),
            findings = emptyList()
        )
        assertEquals("failed", mismatchClass.status)

        val cleanClass = RewindCheckIncrementalCleanupTask.classifyOutcome(
            testedInputs = listOf(
                RewindCheckIncrementalCleanupTask.TestedInputRecord(
                    inputPath = "src/data/a.txt",
                    incPassed = true,
                    incExitCode = 0,
                    cleanPassed = true,
                    cleanExitCode = 0,
                    findingCount = 0,
                    incErrorSummary = null,
                    cleanErrorSummary = null,
                    compared = true,
                    examinedArtifacts = 2
                )
            ),
            findings = emptyList()
        )
        assertEquals("clean", cleanClass.status)
        assertEquals(1, cleanClass.successfulComparisons)
        assertEquals(2, cleanClass.examinedArtifacts)

        val zeroArtifactsClass = RewindCheckIncrementalCleanupTask.classifyOutcome(
            testedInputs = listOf(
                RewindCheckIncrementalCleanupTask.TestedInputRecord(
                    inputPath = "src/data/a.txt",
                    incPassed = true,
                    incExitCode = 0,
                    cleanPassed = true,
                    cleanExitCode = 0,
                    findingCount = 0,
                    incErrorSummary = null,
                    cleanErrorSummary = null,
                    compared = true,
                    examinedArtifacts = 0
                )
            ),
            findings = emptyList()
        )
        assertEquals("inconclusive", zeroArtifactsClass.status)
        assertEquals(1, zeroArtifactsClass.successfulComparisons)
        assertEquals(0, zeroArtifactsClass.examinedArtifacts)
        assertNotNull(zeroArtifactsClass.inconclusiveReason)

        val (initScriptFile, pluginJar) = RewindBuildOrchestratorsTestSupport.prepareInitAndPluginJar(tempDir)

        // 2. End-to-end: empty candidate coverage (no declared input files) -> inconclusive
        val emptyCandidatesDir = File(tempDir, "inc-empty-candidates").apply { mkdirs() }
        File(emptyCandidatesDir, "settings.gradle.kts").writeText("rootProject.name = \"inc-empty\"\n")
        File(emptyCandidatesDir, "build.gradle.kts").writeText(
            """
            plugins {
                base
            }

            val gen by tasks.registering {
                inputs.property("msg", "hello")
                val outFile = layout.buildDirectory.file("gen/out.txt")
                outputs.file(outFile)
                doLast {
                    val f = outFile.get().asFile
                    f.parentFile.mkdirs()
                    f.writeText("hello\n")
                }
            }
            """.trimIndent()
        )

        val emptyRes = GradleRunner.create()
            .withProjectDir(emptyCandidatesDir)
            .withArguments(
                "rewindCheckIncrementalCleanup",
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Prewind.buildTasks=gen",
                "--max-workers=2",
                "-Dorg.gradle.daemon=false"
            )
            .build()

        val emptyReportFile = File(emptyCandidatesDir, "build/reports/rewind/incremental-cleanup.json")
        assertTrue(emptyReportFile.isFile, emptyRes.output)
        val emptyReport = RewindJson.asObject(RewindJson.parse(emptyReportFile.readText()))
        assertEquals("inconclusive", RewindJson.asString(emptyReport["status"]), emptyReportFile.readText())
        assertEquals(0, RewindJson.asInt(emptyReport["successfulComparisons"]), emptyReportFile.readText())
        assertNotNull(RewindJson.asString(emptyReport["inconclusiveReason"]), emptyReportFile.readText())

        // 3. End-to-end: paired build failures (deleting Helper.java breaks both incremental and clean compileJava) -> inconclusive
        val pairedFailDir = File(tempDir, "inc-paired-fail").apply { mkdirs() }
        File(pairedFailDir, "settings.gradle.kts").writeText("rootProject.name = \"inc-paired-fail\"\n")
        File(pairedFailDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
            }
            """.trimIndent()
        )
        File(pairedFailDir, "src/main/java/demo/Helper.java").apply {
            parentFile.mkdirs()
            writeText("package demo; public class Helper { public static int v() { return 1; } }\n")
        }
        File(pairedFailDir, "src/main/java/demo/App.java").apply {
            parentFile.mkdirs()
            writeText("package demo; public class App { public static int run() { return Helper.v(); } }\n")
        }

        val pairedRes = GradleRunner.create()
            .withProjectDir(pairedFailDir)
            .withArguments(
                "rewindCheckIncrementalCleanup",
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Prewind.buildTasks=compileJava",
                "-Prewind.inputFile=src/main/java/demo/Helper.java",
                "-Prewind.mutation=delete",
                "--max-workers=2",
                "-Dorg.gradle.daemon=false"
            )
            .build()

        val pairedReportFile = File(pairedFailDir, "build/reports/rewind/incremental-cleanup.json")
        assertTrue(pairedReportFile.isFile, pairedRes.output)
        val pairedReport = RewindJson.asObject(RewindJson.parse(pairedReportFile.readText()))
        assertEquals("inconclusive", RewindJson.asString(pairedReport["status"]), pairedReportFile.readText())
        assertEquals(0, RewindJson.asInt(pairedReport["successfulComparisons"]), pairedReportFile.readText())
        assertNotNull(RewindJson.asString(pairedReport["inconclusiveReason"]), pairedReportFile.readText())
        val testedInputs = RewindJson.asArray(pairedReport["testedInputs"]).map { RewindJson.asObject(it) }
        assertEquals(1, testedInputs.size, pairedReportFile.readText())
        assertFalse(RewindJson.asBoolean(testedInputs[0]["incPassed"]), pairedReportFile.readText())
        assertFalse(RewindJson.asBoolean(testedInputs[0]["cleanPassed"]), pairedReportFile.readText())
        assertFalse(RewindJson.asBoolean(testedInputs[0]["compared"]), pairedReportFile.readText())
    }

    @Test
    fun `diffDirectories returns examinedArtifacts and rewindCheckIncrementalCleanup marks zero examined artifacts as inconclusive`(
        @TempDir tempDir: File
    ) {
        // 1. diffDirectories returns examinedArtifacts count alongside differences
        val dirA = File(tempDir, "dirA").apply { mkdirs() }
        val dirB = File(tempDir, "dirB").apply { mkdirs() }
        val emptyDiff = RewindArtifactAuditor.diffDirectories(dirA, dirB, "A", "B")
        assertEquals(0, emptyDiff.examinedArtifacts)
        assertTrue(emptyDiff.differences.isEmpty())

        File(dirA, "build/tmp/excluded.txt").apply { parentFile.mkdirs(); writeText("ignored") }
        File(dirB, "build/tmp/excluded.txt").apply { parentFile.mkdirs(); writeText("ignored-2") }
        val excludedOnlyDiff = RewindArtifactAuditor.diffDirectories(dirA, dirB, "A", "B")
        assertEquals(0, excludedOnlyDiff.examinedArtifacts)
        assertTrue(excludedOnlyDiff.differences.isEmpty())

        File(dirA, "build/out/one.txt").apply { parentFile.mkdirs(); writeText("same") }
        File(dirB, "build/out/one.txt").apply { parentFile.mkdirs(); writeText("same") }
        File(dirA, "build/out/two.txt").apply { parentFile.mkdirs(); writeText("a") }
        File(dirB, "build/out/two.txt").apply { parentFile.mkdirs(); writeText("b") }
        val twoDiff = RewindArtifactAuditor.diffDirectories(dirA, dirB, "A", "B")
        assertEquals(2, twoDiff.examinedArtifacts)
        assertEquals(1, twoDiff.differences.size)

        // 2. End-to-end: when both incremental & clean builds succeed but emit 0 non-excluded artifacts, report inconclusive
        val (initScriptFile, pluginJar) = RewindBuildOrchestratorsTestSupport.prepareInitAndPluginJar(tempDir)
        val zeroArtifactsDir = File(tempDir, "inc-zero-artifacts").apply { mkdirs() }
        File(zeroArtifactsDir, "settings.gradle.kts").writeText("rootProject.name = \"inc-zero-artifacts\"\n")
        File(zeroArtifactsDir, "build.gradle.kts").writeText(
            """
            val tmpOnly by tasks.registering {
                val src = layout.projectDirectory.file("src/data/in.txt")
                val out = layout.buildDirectory.file("tmp/scratch/out.txt")
                inputs.files(src)
                outputs.file(out)
                doLast {
                    val f = out.get().asFile
                    f.parentFile.mkdirs()
                    f.writeText("ok\n")
                }
            }
            """.trimIndent()
        )
        File(zeroArtifactsDir, "src/data/in.txt").apply { parentFile.mkdirs(); writeText("hello\n") }

        val res = GradleRunner.create()
            .withProjectDir(zeroArtifactsDir)
            .withArguments(
                "rewindCheckIncrementalCleanup",
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Prewind.buildTasks=tmpOnly",
                "-Prewind.inputFile=src/data/in.txt",
                "-Prewind.mutation=delete",
                "--max-workers=2",
                "-Dorg.gradle.daemon=false"
            )
            .build()

        val reportFile = File(zeroArtifactsDir, "build/reports/rewind/incremental-cleanup.json")
        assertTrue(reportFile.isFile, res.output)
        val report = RewindJson.asObject(RewindJson.parse(reportFile.readText()))
        assertEquals("inconclusive", RewindJson.asString(report["status"]), reportFile.readText())
        assertEquals(1, RewindJson.asInt(report["successfulComparisons"]), reportFile.readText())
        assertEquals(0, RewindJson.asInt(report["examinedArtifacts"]), reportFile.readText())
        assertNotNull(RewindJson.asString(report["inconclusiveReason"]), reportFile.readText())
    }

    @Test
    fun `W-GBN-07 artifact reproducibility checks and state matrix detect POSIX executable permission parity`(
        @TempDir tempDir: File
    ) {
        // 1. RewindArtifactAuditor.diffArtifacts / diffDirectories / diffRoots detect 0755 vs 0644 parity
        val dirA = File(tempDir, "perm-a").apply { mkdirs() }
        val dirB = File(tempDir, "perm-b").apply { mkdirs() }
        val scriptA = File(dirA, "bin/run.sh").apply {
            parentFile.mkdirs()
            writeText("#!/bin/sh\necho ok\n")
        }
        val scriptB = File(dirB, "bin/run.sh").apply {
            parentFile.mkdirs()
            writeText("#!/bin/sh\necho ok\n")
        }
        Files.setPosixFilePermissions(
            scriptA.toPath(),
            setOf(
                PosixFilePermission.OWNER_READ,
                PosixFilePermission.OWNER_WRITE,
                PosixFilePermission.OWNER_EXECUTE,
                PosixFilePermission.GROUP_READ,
                PosixFilePermission.GROUP_EXECUTE,
                PosixFilePermission.OTHERS_READ,
                PosixFilePermission.OTHERS_EXECUTE
            )
        )
        Files.setPosixFilePermissions(
            scriptB.toPath(),
            setOf(
                PosixFilePermission.OWNER_READ,
                PosixFilePermission.OWNER_WRITE,
                PosixFilePermission.GROUP_READ,
                PosixFilePermission.OTHERS_READ
            )
        )

        val singleDiff = RewindArtifactAuditor.diffArtifacts(
            scriptA, scriptB, "bin/run.sh", ":makeScript", "run-0", "run-1"
        )
        assertNotNull(singleDiff, "Expected permission diff for 0755 vs 0644")
        assertEquals("file_permission_diff", singleDiff!!.kind)
        assertEquals(listOf("permission_difference"), singleDiff.summaryKinds)
        assertTrue(
            singleDiff.entryDiffs.single().detail.contains("0755") &&
                singleDiff.entryDiffs.single().detail.contains("0644"),
            singleDiff.entryDiffs.single().detail
        )

        val dirDiff = RewindArtifactAuditor.diffDirectories(dirA, dirB, "A", "B")
        assertEquals(1, dirDiff.examinedArtifacts)
        assertEquals(1, dirDiff.differences.size)
        assertEquals("bin/run.sh", dirDiff.differences.single().artifactPath)

        val rootsDiff = RewindArtifactAuditor.diffRoots(scriptA, scriptB, "A", "B")
        assertEquals(1, rootsDiff.differences.size)
        assertEquals(listOf("permission_difference"), rootsDiff.differences.single().summaryKinds)

        // Matching 0755 vs 0755 or umask-only non-exec 0644 vs 0664 must NOT flag a diff
        Files.setPosixFilePermissions(scriptB.toPath(), Files.getPosixFilePermissions(scriptA.toPath()))
        assertNull(
            RewindArtifactAuditor.diffArtifacts(scriptA, scriptB, "bin/run.sh", ":makeScript", "run-0", "run-1")
        )
        Files.setPosixFilePermissions(
            scriptA.toPath(),
            setOf(PosixFilePermission.OWNER_READ, PosixFilePermission.OWNER_WRITE, PosixFilePermission.GROUP_READ, PosixFilePermission.OTHERS_READ)
        )
        Files.setPosixFilePermissions(
            scriptB.toPath(),
            setOf(
                PosixFilePermission.OWNER_READ,
                PosixFilePermission.OWNER_WRITE,
                PosixFilePermission.GROUP_READ,
                PosixFilePermission.GROUP_WRITE,
                PosixFilePermission.OTHERS_READ
            )
        )
        assertNull(
            RewindArtifactAuditor.diffArtifacts(scriptA, scriptB, "bin/run.sh", ":makeScript", "run-0", "run-1")
        )

        // 2. RewindMatrixAndCleanupSupport.hashBuildOutputs & snapshotBuildOutputs reflect executable parity
        val wsExec = File(tempDir, "ws-exec").apply { mkdirs() }
        val wsNonExec = File(tempDir, "ws-nonexec").apply { mkdirs() }
        val outExec = File(wsExec, "build/bin/tool.sh").apply {
            parentFile.mkdirs()
            writeText("#!/bin/sh\necho tool\n")
            setExecutable(true, false)
        }
        val outNonExec = File(wsNonExec, "build/bin/tool.sh").apply {
            parentFile.mkdirs()
            writeText("#!/bin/sh\necho tool\n")
            setExecutable(false, false)
        }
        assertTrue(outExec.canExecute())
        assertFalse(outNonExec.canExecute())
        val mapExec = RewindMatrixAndCleanupSupport.hashBuildOutputs(wsExec, emptyList())
        val mapNonExec = RewindMatrixAndCleanupSupport.hashBuildOutputs(wsNonExec, emptyList())
        assertNotEquals(mapExec["build/bin/tool.sh"], mapNonExec["build/bin/tool.sh"])
        assertNotEquals(
            RewindMatrixAndCleanupSupport.signatureSha256(mapExec),
            RewindMatrixAndCleanupSupport.signatureSha256(mapNonExec)
        )

        val snapExec = File(tempDir, "snap-exec")
        RewindMatrixAndCleanupSupport.snapshotBuildOutputs(wsExec, snapExec)
        assertTrue(Files.isExecutable(File(snapExec, "build/bin/tool.sh").toPath()))

        // 3. End-to-end rewindDiffArtifacts & rewindStateMatrix fail when executable permissions drift
        val (initScriptFile, pluginJar) = RewindBuildOrchestratorsTestSupport.prepareInitAndPluginJar(tempDir)
        val diffProj = File(tempDir, "diff-perm-proj").apply { mkdirs() }
        File(diffProj, "settings.gradle.kts").writeText("rootProject.name = \"diff-perm\"\n")
        File(diffProj, "build.gradle.kts").writeText("")
        val diffFailResult = GradleRunner.create()
            .withProjectDir(diffProj)
            .withArguments(
                "rewindDiffArtifacts",
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Prewind.artifactA=${outExec.absolutePath}",
                "-Prewind.artifactB=${outNonExec.absolutePath}",
                "--max-workers=2",
                "-Dorg.gradle.daemon=false"
            )
            .buildAndFail()
        assertTrue(diffFailResult.output.contains("permission_difference"), diffFailResult.output)

        val matrixProj = File(tempDir, "matrix-perm-proj").apply { mkdirs() }
        File(matrixProj, "settings.gradle.kts").writeText("rootProject.name = \"matrix-perm\"\n")
        File(matrixProj, "build.gradle.kts").writeText(
            """
            plugins {
                base
            }

            val genScript by tasks.registering {
                val outFile = layout.buildDirectory.file("bin/run.sh")
                outputs.file(outFile)
                outputs.upToDateWhen { false }
                doLast {
                    val f = outFile.get().asFile
                    val existed = f.exists()
                    f.parentFile.mkdirs()
                    f.writeText("#!/bin/sh\necho identical-bytes\n")
                    f.setExecutable(!existed, false)
                }
            }
            """.trimIndent()
        )
        val matrixResult = GradleRunner.create()
            .withProjectDir(matrixProj)
            .withArguments(
                "rewindStateMatrix",
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Prewind.buildTasks=genScript",
                "-Prewind.outputFiles=build/bin/*.sh",
                "--max-workers=2",
                "-Dorg.gradle.daemon=false"
            )
            .buildAndFail()
        val matrixReportFile = File(matrixProj, "build/reports/rewind/state-matrix.json")
        assertTrue(matrixReportFile.isFile, matrixResult.output)
        val matrixReport = RewindJson.asObject(RewindJson.parse(matrixReportFile.readText()))
        assertEquals("state_matrix_drift", RewindJson.asString(matrixReport["status"]), matrixReportFile.readText())
        val flips = RewindJson.asArray(matrixReport["axisFlips"]).map { RewindJson.asObject(it) }
        val cleanVsInc = flips.first { RewindJson.asString(it["axis"]) == "clean_vs_incremental" }
        assertTrue(RewindJson.asBoolean(cleanVsInc["outputHashFlipped"]), matrixReportFile.readText())
        assertTrue(
            "build/bin/run.sh" in RewindJson.asStringList(cleanVsInc["differingArtifacts"]),
            matrixReportFile.readText()
        )
    }
}
