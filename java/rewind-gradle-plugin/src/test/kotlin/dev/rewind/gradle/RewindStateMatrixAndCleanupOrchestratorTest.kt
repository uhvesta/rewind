package dev.rewind.gradle

import org.gradle.testkit.runner.GradleRunner
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertNotNull
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import java.io.File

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
}
