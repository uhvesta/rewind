package dev.rewind.gradle

import org.gradle.api.GradleException
import org.gradle.testfixtures.ProjectBuilder
import org.gradle.testkit.runner.GradleRunner
import org.gradle.testkit.runner.TaskOutcome
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNotNull
import org.junit.jupiter.api.Assertions.assertNull
import org.junit.jupiter.api.Assertions.assertThrows
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import java.io.File
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.nio.charset.StandardCharsets
import java.nio.file.Files
import java.nio.file.attribute.PosixFilePermission

class WaveJCarbonFixesTest {

    private fun parseTaskOrderPaths(orderFile: File): List<String> {
        assertTrue(orderFile.isFile, "Expected task-order.txt at ${orderFile.absolutePath}")
        return orderFile.readLines()
            .map { it.trim() }
            .filter { it.isNotEmpty() && !it.startsWith("#") }
            .mapNotNull { line -> line.substringBefore('\t').trim().takeIf { it.isNotEmpty() } }
    }

    private fun headersOf(orderFile: File): List<String> {
        assertTrue(orderFile.isFile, "Expected task-order.txt at ${orderFile.absolutePath}")
        return orderFile.readLines().map { it.trim() }.filter { it.startsWith("#") }
    }

    // -------------------------------------------------------------------------
    // J-GBN-01: RWTO0001 dispatch in RewindIsolatedOrderGateService, legacy
    //           decoder preserved, and malformed/unsupported explicit control
    //           files rejected (taskOrderEnforced=false, throw if strict).
    // -------------------------------------------------------------------------

    @Test
    fun `J-GBN-01 isolated gate decodes RWTO0001 and legacy RWTO and rejects malformed explicit control files`(
        @TempDir tempDir: File
    ) {
        // 1. RWTO0001 binary payload decoded via RewindTaskOrderService.decodeActiveTaskOrderBin
        val rwto0001File = File(tempDir, "rwto0001.bin")
        val rwto0001Bytes = RewindTaskOrderService.encodeActiveTaskOrderBin(
            42L,
            listOf(":subC:work", ":subA:work", ":subB:work")
        )
        rwto0001File.writeBytes(rwto0001Bytes)
        val decoded0001 = RewindIsolatedOrderGateService.readControlFile(rwto0001File)
        assertEquals(
            ActiveTaskOrderSpec(
                seed = 42L,
                orderedTasks = listOf(":subC:work", ":subA:work", ":subB:work"),
                swapTaskPair = null,
                flags = 0
            ),
            decoded0001
        )

        // 2. Legacy RWTO binary payload remains supported separately
        val legacyFile = File(tempDir, "legacy.bin")
        val legacySpec = ActiveTaskOrderSpec(
            seed = 77L,
            orderedTasks = listOf(":a", ":b"),
            swapTaskPair = ":a" to ":b",
            flags = 5
        )
        RewindIsolatedOrderGateService.writeControlFileBinary(legacyFile, legacySpec)
        assertEquals(legacySpec, RewindIsolatedOrderGateService.readControlFile(legacyFile))

        // 3. Unsupported RWTO0002 / corrupt / invalid JSON / missing explicit control file rejected
        val rwto0002File = File(tempDir, "rwto0002.bin").apply {
            val bad = rwto0001Bytes.copyOf()
            bad[7] = '2'.code.toByte()
            writeBytes(bad)
        }
        assertNull(RewindIsolatedOrderGateService.readControlFile(rwto0002File))

        val corruptBinFile = File(tempDir, "corrupt.bin").apply {
            writeBytes("NOT_RWTO_GARBAGE".toByteArray(StandardCharsets.UTF_8))
        }
        assertNull(RewindIsolatedOrderGateService.readControlFile(corruptBinFile))

        val badJsonFile = File(tempDir, "bad.json").apply {
            writeText("{not valid json")
        }
        assertNull(RewindIsolatedOrderGateService.readControlFile(badJsonFile))

        // 4. End-to-end Gradle TestKit: RWTO0001 control file enforced by isolatedOrderGate
        val projDir = File(tempDir, "e2e-j-gbn-01").apply { mkdirs() }
        File(projDir, "settings.gradle.kts").writeText(
            """
            rootProject.name = "j-gbn-01-test"
            include(":subA", ":subB", ":subC")
            """.trimIndent()
        )
        File(projDir, "build.gradle.kts").writeText(
            """
            plugins { id("dev.rewind.jvm") }
            """.trimIndent()
        )
        for (sub in listOf("subA", "subB", "subC")) {
            File(projDir, sub).mkdirs()
            File(projDir, "$sub/build.gradle.kts").writeText(
                """
                plugins { id("dev.rewind.jvm") }
                tasks.register("work") {
                    doLast { println("RAN :$sub:work") }
                }
                """.trimIndent()
            )
        }

        val orderReport = File(projDir, "build/reports/rewind/task-order.txt")
        val validCtrl = File(projDir, ".rewind/active-task-order.bin").apply {
            parentFile.mkdirs()
            writeBytes(rwto0001Bytes)
        }
        val okRes = GradleRunner.create()
            .withProjectDir(projDir)
            .withPluginClasspath()
            .withArguments(
                ":subA:work", ":subB:work", ":subC:work",
                "-Prewind.isolatedOrderGate=true",
                "-Prewind.taskOrderControl=true",
                "-Prewind.taskOrderControlFile=${validCtrl.absolutePath}",
                "--parallel",
                "--max-workers=3"
            )
            .build()
        assertEquals(
            listOf(":subC:work", ":subA:work", ":subB:work"),
            parseTaskOrderPaths(orderReport),
            okRes.output
        )
        assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=true"), orderReport.readText())

        // Non-strict mode with unsupported RWTO0002 records taskOrderEnforced=false
        GradleRunner.create()
            .withProjectDir(projDir)
            .withPluginClasspath()
            .withArguments(
                ":subA:work", ":subB:work",
                "-Prewind.isolatedOrderGate=true",
                "-Prewind.taskOrderControlFile=${rwto0002File.absolutePath}",
                "-Prewind.strictTaskOrder=false",
                "--parallel",
                "--max-workers=2"
            )
            .build()
        assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=false"), orderReport.readText())
        assertTrue(
            headersOf(orderReport).any { it.startsWith("# rewind orderViolation=") },
            orderReport.readText()
        )

        // Strict mode with unsupported RWTO0002 fails before executing task body
        val strictIsoFail = GradleRunner.create()
            .withProjectDir(projDir)
            .withPluginClasspath()
            .withArguments(
                ":subA:work", ":subB:work",
                "-Prewind.isolatedOrderGate=true",
                "-Prewind.taskOrderControlFile=${rwto0002File.absolutePath}",
                "-Prewind.strictTaskOrder=true"
            )
            .buildAndFail()
        assertFalse(strictIsoFail.output.contains("RAN :subA:work"), strictIsoFail.output)
        assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=false"), orderReport.readText())

        // Non-isolated RewindTaskOrderService also rejects corrupt explicit control file (even without taskOrderControl=true)
        GradleRunner.create()
            .withProjectDir(projDir)
            .withPluginClasspath()
            .withArguments(
                ":subA:work", ":subB:work",
                "-Prewind.taskOrderControlFile=${corruptBinFile.absolutePath}",
                "-Prewind.strictTaskOrder=false"
            )
            .build()
        assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=false"), orderReport.readText())

        val strictNonIsoFail = GradleRunner.create()
            .withProjectDir(projDir)
            .withPluginClasspath()
            .withArguments(
                ":subA:work", ":subB:work",
                "-Prewind.taskOrderControlFile=${corruptBinFile.absolutePath}",
                "-Prewind.strictTaskOrder=true"
            )
            .buildAndFail()
        assertFalse(strictNonIsoFail.output.contains("RAN :subA:work"), strictNonIsoFail.output)
        assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=false"), orderReport.readText())

        // Missing explicit control file is also rejected in strict mode
        val missingCtrl = File(projDir, ".rewind/does-not-exist.bin")
        GradleRunner.create()
            .withProjectDir(projDir)
            .withPluginClasspath()
            .withArguments(
                ":subA:work",
                "-Prewind.isolatedOrderGate=true",
                "-Prewind.taskOrderControlFile=${missingCtrl.absolutePath}",
                "-Prewind.strictTaskOrder=true"
            )
            .buildAndFail()
        assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=false"), orderReport.readText())
    }

    // -------------------------------------------------------------------------
    // J-GBN-02: RewindTaskOrderService serializes plannedTaskPaths and hydrates
    //           plannedTasks on Configuration Cache reuse before token resolution
    //           and unscheduled-predecessor skipping.
    // -------------------------------------------------------------------------

    @Test
    fun `J-GBN-02 RewindTaskOrderService hydrates plannedTaskPaths on CC reuse for unqualified tokens and subset runs`(
        @TempDir projectDir: File
    ) {
        // Unit check: service instantiated solely with plannedTaskPaths (simulating CC reuse)
        val unitCtrl = File(projectDir, "unit-ctrl.bin").apply {
            writeBytes(
                RewindTaskOrderService.encodeActiveTaskOrderBin(
                    5L,
                    listOf(":unscheduled:ghost", "stepB", "stepA")
                )
            )
        }
        val unitProj = ProjectBuilder.builder().withProjectDir(File(projectDir, "unit").apply { mkdirs() }).build()
        val unitOut = File(projectDir, "unit/build/reports/rewind/task-order.txt")
        val unitSvc = unitProj.gradle.sharedServices.registerIfAbsent(
            "unitPlannedHydrate",
            RewindTaskOrderService::class.java
        ) {
            parameters.outputFile.set(unitOut)
            parameters.projectDirPath.set(projectDir.absolutePath)
            parameters.controlFilePath.set(unitCtrl.absolutePath)
            parameters.controlFileExplicit.set(true)
            parameters.taskOrderControlRequested.set(true)
            parameters.plannedTaskPaths.set(listOf(":subA:stepA", ":subB:stepB"))
            parameters.controlTimeoutMs.set(5_000L)
        }.get()
        // Without hydrating plannedTaskPaths, unqualified "stepB" would fail to resolve and ":unscheduled:ghost" would stall!
        assertTrue(unitSvc.awaitTurn(":subB:stepB"))
        unitSvc.markTaskFinished(":subB:stepB")
        assertTrue(unitSvc.awaitTurn(":subA:stepA"))
        unitSvc.markTaskFinished(":subA:stepA")
        unitSvc.close()
        assertTrue(unitSvc.isOrderEnforced())
        assertTrue(headersOf(unitOut).contains("# rewind taskOrderEnforced=true"), unitOut.readText())

        // End-to-end Gradle Configuration Cache store & reuse with unqualified tokens & unscheduled predecessor
        val e2eDir = File(projectDir, "e2e").apply { mkdirs() }
        File(e2eDir, "settings.gradle.kts").writeText(
            """
            rootProject.name = "j-gbn-02-cc"
            include(":subA", ":subB", ":subC")
            """.trimIndent()
        )
        File(e2eDir, "build.gradle.kts").writeText("""plugins { id("dev.rewind.jvm") }""")
        File(e2eDir, "subA").mkdirs()
        File(e2eDir, "subA/build.gradle.kts").writeText(
            """tasks.register("alpha") { doLast { println("RAN :subA:alpha") } }"""
        )
        File(e2eDir, "subB").mkdirs()
        File(e2eDir, "subB/build.gradle.kts").writeText(
            """tasks.register("beta") { doLast { println("RAN :subB:beta") } }"""
        )
        File(e2eDir, "subC").mkdirs()
        File(e2eDir, "subC/build.gradle.kts").writeText(
            """tasks.register("gamma") { doLast { println("RAN :subC:gamma") } }"""
        )

        val ctrlBin = File(e2eDir, RewindTaskOrderService.ACTIVE_TASK_ORDER_BIN_REL).apply {
            parentFile.mkdirs()
            // Includes unscheduled :subC:gamma and unqualified tokens alpha/beta
            writeBytes(RewindTaskOrderService.encodeActiveTaskOrderBin(11L, listOf(":subC:gamma", "alpha", "beta")))
        }
        val orderFile = File(e2eDir, "build/reports/rewind/task-order.txt")
        val args = listOf(
            ":subA:alpha", ":subB:beta",
            "--configuration-cache",
            "--parallel",
            "--rerun-tasks",
            "--max-workers=2",
            "-Prewind.taskOrderControl=true",
            "-Prewind.strictTaskOrder=true"
        )

        // Run 1: CC store
        GradleRunner.create()
            .withProjectDir(e2eDir)
            .withPluginClasspath()
            .withArguments(args)
            .build()
        assertEquals(listOf(":subA:alpha", ":subB:beta"), parseTaskOrderPaths(orderFile))
        assertTrue(headersOf(orderFile).contains("# rewind taskOrderEnforced=true"), orderFile.readText())

        // Flip order in control file using unqualified names + unscheduled :subC:gamma, then reuse CC
        ctrlBin.writeBytes(
            RewindTaskOrderService.encodeActiveTaskOrderBin(12L, listOf(":subC:gamma", "beta", "alpha"))
        )
        val run2 = GradleRunner.create()
            .withProjectDir(e2eDir)
            .withPluginClasspath()
            .withArguments(args)
            .build()
        assertTrue(run2.output.contains("Reusing configuration cache."), run2.output)
        assertEquals(listOf(":subB:beta", ":subA:alpha"), parseTaskOrderPaths(orderFile), run2.output)
        assertTrue(headersOf(orderFile).contains("# rewind taskOrderEnforced=true"), orderFile.readText())
    }

    // -------------------------------------------------------------------------
    // J-GBN-03 & J-GBN-08: Cleanup attaches to ALL projects (>20 project builds)
    //                      and recreates declared outputs.dir(...) directories.
    // -------------------------------------------------------------------------

    @Test
    fun `J-GBN-03 and J-GBN-08 cleanStaleOutputs covers over-20-project tasks and keeps outputs dir present`(
        @TempDir projectDir: File
    ) {
        val subs = (0..22).map { "sub$it" }
        File(projectDir, "settings.gradle.kts").writeText(
            "rootProject.name = \"j-gbn-03-08\"\ninclude(${subs.joinToString(", ") { "\"$it\"" }})\n"
        )
        File(projectDir, "build.gradle.kts").writeText("""plugins { id("dev.rewind.jvm") }""")
        for (sub in subs) {
            File(projectDir, sub).mkdirs()
            val body = when (sub) {
                "sub22" -> """
                    import org.gradle.api.DefaultTask
                    import org.gradle.api.file.DirectoryProperty
                    import org.gradle.api.tasks.OutputDirectory
                    import org.gradle.api.tasks.TaskAction
                    import java.io.File

                    abstract class GenDirTask : DefaultTask() {
                        @get:OutputDirectory
                        abstract val outDir: DirectoryProperty

                        @TaskAction
                        fun generate() {
                            val dir = outDir.get().asFile
                            // Intentionally do NOT call dir.mkdirs(): rely on Gradle/cleaner keeping @OutputDirectory present
                            val stale = File(dir, "stale.txt")
                            println("PRODUCER_STALE_PRESENT=" + stale.exists())
                            println("PRODUCER_OUTDIR_EXISTS=" + dir.isDirectory)
                            File(dir, "fresh.txt").writeText("fresh-payload\n")
                        }
                    }

                    tasks.register("produce", GenDirTask::class.java) {
                        outDir.set(layout.buildDirectory.dir("gen-dir"))
                    }
                    tasks.register("produceAdhoc") {
                        val adhocDir = layout.buildDirectory.dir("adhoc-dir")
                        outputs.dir(adhocDir)
                        doLast {
                            val dir = adhocDir.get().asFile
                            println("ADHOC_STALE_PRESENT=" + File(dir, "stale.txt").exists())
                            println("ADHOC_OUTDIR_EXISTS=" + dir.isDirectory)
                            File(dir, "fresh.txt").writeText("adhoc-fresh\n")
                        }
                    }
                """.trimIndent()
                "sub0" -> """
                    tasks.register("consume") {
                        val producerOut = project(":sub22").layout.buildDirectory.file("gen-dir/fresh.txt")
                        val adhocOut = project(":sub22").layout.buildDirectory.file("adhoc-dir/fresh.txt")
                        dependsOn(":sub22:produce", ":sub22:produceAdhoc")
                        doLast {
                            val f = producerOut.get().asFile
                            val a = adhocOut.get().asFile
                            println("CONSUMER_FRESH_EXISTS=" + (f.isFile && a.isFile))
                            if (!f.isFile || !a.isFile) {
                                throw GradleException("Fresh producer output was deleted by late cleanup!")
                            }
                        }
                    }
                """.trimIndent()
                else -> """
                    tasks.register("noop") { doLast {} }
                """.trimIndent()
            }
            File(projectDir, "$sub/build.gradle.kts").writeText(body)
        }

        // Plant stale files inside :sub22:produce (@OutputDirectory) and :sub22:produceAdhoc (outputs.dir)
        val genDir = File(projectDir, "sub22/build/gen-dir").apply { mkdirs() }
        val staleFile = File(genDir, "stale.txt").apply { writeText("old-stale\n") }
        val adhocDir = File(projectDir, "sub22/build/adhoc-dir").apply { mkdirs() }
        val adhocStaleFile = File(adhocDir, "stale.txt").apply { writeText("old-adhoc-stale\n") }
        assertTrue(staleFile.isFile && adhocStaleFile.isFile)

        // Normal Level 2 branch (>20 projects; :sub22 reached via task dependsOn without ProjectDependency)
        val resNormal = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                ":sub0:consume",
                "--rerun-tasks",
                "-Prewind.taskOrderSeed=5",
                "-Prewind.cleanStaleOutputs=true",
                "--max-workers=2"
            )
            .build()
        assertTrue(resNormal.output.contains("PRODUCER_STALE_PRESENT=false"), resNormal.output)
        assertTrue(resNormal.output.contains("PRODUCER_OUTDIR_EXISTS=true"), resNormal.output)
        assertTrue(resNormal.output.contains("ADHOC_STALE_PRESENT=false"), resNormal.output)
        assertTrue(resNormal.output.contains("ADHOC_OUTDIR_EXISTS=true"), resNormal.output)
        assertTrue(resNormal.output.contains("CONSUMER_FRESH_EXISTS=true"), resNormal.output)
        assertFalse(staleFile.exists(), "Stale file must be removed before :sub22:produce runs")
        assertFalse(adhocStaleFile.exists(), "Stale file must be removed before :sub22:produceAdhoc runs")
        assertTrue(File(genDir, "fresh.txt").isFile, "Fresh producer output must survive")
        assertTrue(File(adhocDir, "fresh.txt").isFile, "Fresh adhoc output must survive")

        // Also test isolatedOrderGate + --configuration-cache store and reuse with outputs.dir(...)
        staleFile.writeText("stale-before-cc\n")
        adhocStaleFile.writeText("stale-adhoc-before-cc\n")
        val ccArgs = listOf(
            ":sub0:consume",
            "--configuration-cache",
            "--rerun-tasks",
            "-Prewind.isolatedOrderGate=true",
            "-Prewind.taskOrderSeed=9",
            "-Prewind.cleanStaleOutputs=true",
            "--max-workers=2"
        )
        val resCc1 = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(ccArgs)
            .build()
        assertTrue(resCc1.output.contains("PRODUCER_STALE_PRESENT=false"), resCc1.output)
        assertTrue(resCc1.output.contains("PRODUCER_OUTDIR_EXISTS=true"), resCc1.output)
        assertTrue(resCc1.output.contains("ADHOC_STALE_PRESENT=false"), resCc1.output)
        assertTrue(resCc1.output.contains("ADHOC_OUTDIR_EXISTS=true"), resCc1.output)
        assertTrue(resCc1.output.contains("CONSUMER_FRESH_EXISTS=true"), resCc1.output)

        // CC hit: plant stale file again and verify CC reuse cleans stale.txt while preserving gen-dir
        staleFile.writeText("stale-before-cc-hit\n")
        adhocStaleFile.writeText("stale-adhoc-before-cc-hit\n")
        val resCc2 = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(ccArgs)
            .build()
        assertTrue(resCc2.output.contains("Reusing configuration cache."), resCc2.output)
        assertTrue(resCc2.output.contains("PRODUCER_STALE_PRESENT=false"), resCc2.output)
        assertTrue(resCc2.output.contains("PRODUCER_OUTDIR_EXISTS=true"), resCc2.output)
        assertTrue(resCc2.output.contains("ADHOC_STALE_PRESENT=false"), resCc2.output)
        assertTrue(resCc2.output.contains("ADHOC_OUTDIR_EXISTS=true"), resCc2.output)
        assertTrue(resCc2.output.contains("CONSUMER_FRESH_EXISTS=true"), resCc2.output)
    }

    // -------------------------------------------------------------------------
    // J-GBN-04: cleanCodegenDirsWithBuildDirs validates canonical build dirs
    //           against both project and root project via unsafeBuildDirReason().
    // -------------------------------------------------------------------------

    @Test
    fun `J-GBN-04 cleanCodegenDirsWithBuildDirs refuses unsafe project and root build directories`(
        @TempDir tempDir: File
    ) {
        val rootDir = File(tempDir, "repo").apply { mkdirs() }
        val subDir = File(rootDir, "sub").apply { mkdirs() }
        val sharedExternalBuild = File(tempDir, "shared-external-build").apply { mkdirs() }

        // 1. layout.buildDirectory = layout.projectDirectory -> classes/ and generated/ must survive
        val rootClasses = File(rootDir, "classes/Keep.class").apply { parentFile.mkdirs(); writeText("keep") }
        val rootGenerated = File(rootDir, "generated-sources/Keep.java").apply { parentFile.mkdirs(); writeText("keep") }
        val skippedSelf = mutableListOf<String>()
        RewindAuditCodegenTask.cleanCodegenDirsWithBuildDirs(
            projectBuildPairs = listOf(rootDir to rootDir),
            rootProjectDir = rootDir
        ) { skippedSelf.add(it) }
        assertTrue(rootClasses.isFile, "classes/ under buildDir=projectDir must survive")
        assertTrue(rootGenerated.isFile, "generated-sources/ under buildDir=projectDir must survive")
        assertTrue(skippedSelf.isNotEmpty(), "Expected refusal log for buildDir=projectDir")

        // 2. External shared build directory -> classes/ and generated/ must survive
        val extClasses = File(sharedExternalBuild, "classes/Keep.class").apply { parentFile.mkdirs(); writeText("keep") }
        val extGenerated = File(sharedExternalBuild, "generated/Keep.java").apply { parentFile.mkdirs(); writeText("keep") }
        val skippedExt = mutableListOf<String>()
        RewindAuditCodegenTask.cleanCodegenDirsWithBuildDirs(
            projectBuildPairs = listOf(rootDir to sharedExternalBuild),
            rootProjectDir = rootDir
        ) { skippedExt.add(it) }
        assertTrue(extClasses.isFile, "classes/ in external shared buildDir must survive")
        assertTrue(extGenerated.isFile, "generated/ in external shared buildDir must survive")
        assertTrue(skippedExt.isNotEmpty(), "Expected refusal log for external shared buildDir")

        // 3. Subproject whose buildDir is rootDir -> refused against rootProjectDir
        val skippedRootAsSubBuild = mutableListOf<String>()
        RewindAuditCodegenTask.cleanCodegenDirsWithBuildDirs(
            projectBuildPairs = listOf(subDir to rootDir),
            rootProjectDir = rootDir
        ) { skippedRootAsSubBuild.add(it) }
        assertTrue(rootClasses.isFile)
        assertTrue(skippedRootAsSubBuild.isNotEmpty())

        // 4. Safe custom build directory strictly inside subDir -> cleaned normally
        val safeSubCustomBuild = File(subDir, "custom-out").apply { mkdirs() }
        val safeSubClasses = File(safeSubCustomBuild, "classes/Old.class").apply { parentFile.mkdirs(); writeText("old") }
        val safeSubGen = File(safeSubCustomBuild, "generated/Old.java").apply { parentFile.mkdirs(); writeText("old") }
        val skippedSafe = mutableListOf<String>()
        RewindAuditCodegenTask.cleanCodegenDirsWithBuildDirs(
            projectBuildPairs = listOf(subDir to safeSubCustomBuild),
            rootProjectDir = rootDir
        ) { skippedSafe.add(it) }
        assertFalse(safeSubClasses.exists())
        assertFalse(safeSubGen.exists())
        assertTrue(skippedSafe.isEmpty(), "Safe buildDir must not be skipped: $skippedSafe")

        // 5. End-to-end rewindAuditCodegen with layout.buildDirectory = layout.projectDirectory preserves classes/
        val e2eRepo = File(tempDir, "e2e-unsafe-codegen").apply { mkdirs() }
        val (initScriptFile, pluginJar) = RewindBuildOrchestratorsTestSupport.prepareInitAndPluginJar(tempDir)
        File(e2eRepo, "settings.gradle.kts").writeText("rootProject.name = \"unsafe-codegen-e2e\"\n")
        File(e2eRepo, "build.gradle.kts").writeText(
            """
            plugins { base }
            layout.buildDirectory.set(layout.projectDirectory)
            tasks.register("noopCodegen") { doLast { println("NOOP_RAN") } }
            """.trimIndent()
        )
        val userClassesFile = File(e2eRepo, "classes/ImportantFixture.txt").apply {
            parentFile.mkdirs()
            writeText("must-not-delete\n")
        }
        val userGenFile = File(e2eRepo, "generated/ImportantSource.java").apply {
            parentFile.mkdirs()
            writeText("class ImportantSource {}\n")
        }
        val auditRes = GradleRunner.create()
            .withProjectDir(e2eRepo)
            .withArguments(
                "rewindAuditCodegen",
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Prewind.codegenTasks=noopCodegen",
                "-Dorg.gradle.daemon=false"
            )
            .build()
        assertTrue(userClassesFile.isFile, "rewindAuditCodegen deleted classes/ under buildDir=projectDir!\n${auditRes.output}")
        assertTrue(userGenFile.isFile, "rewindAuditCodegen deleted generated/ under buildDir=projectDir!\n${auditRes.output}")
        assertTrue(auditRes.output.contains("skipped unsafe build directory"), auditRes.output)
    }

    // -------------------------------------------------------------------------
    // J-GBN-05: Structured CleanResult (removed, absent, protected, failed),
    //           cleanedStaleOutputs=incomplete, taskOrderEnforced=false,
    //           and strict failure before task actions execute.
    // -------------------------------------------------------------------------

    @Test
    fun `J-GBN-05 structured cleanup result preserves IO failures and reports incomplete or fails strict mode`(
        @TempDir tempDir: File
    ) {
        val repo = File(tempDir, "unit-clean").apply { mkdirs() }
        val buildDir = File(repo, "build").apply { mkdirs() }
        val protectedDir = File(buildDir, "reports/rewind").apply { mkdirs() }
        val removable = File(buildDir, "gen/ok.txt").apply { parentFile.mkdirs(); writeText("ok\n") }
        val absentFile = File(buildDir, "gen/missing.txt")
        val outsideFile = File(repo, "src/keep.txt").apply { parentFile.mkdirs(); writeText("keep\n") }
        val lockedParent = File(buildDir, "locked").apply { mkdirs() }
        val lockedFile = File(lockedParent, "stuck.txt").apply { writeText("locked\n") }

        val origPerms = Files.getPosixFilePermissions(lockedParent.toPath())
        try {
            // Make lockedParent read+execute only so deleting lockedFile throws AccessDeniedException
            Files.setPosixFilePermissions(
                lockedParent.toPath(),
                setOf(PosixFilePermission.OWNER_READ, PosixFilePermission.OWNER_EXECUTE)
            )

            val plan = RewindStaleOutputCleaner.CleanPlan(
                taskCount = 1,
                entries = listOf(
                    RewindStaleOutputCleaner.CleanTargetEntry(
                        projectPath = ":",
                        projectDirPath = repo.absolutePath,
                        buildDirPath = buildDir.absolutePath,
                        outputPaths = listOf(
                            removable.absolutePath,
                            absentFile.absolutePath,
                            outsideFile.absolutePath,
                            lockedFile.absolutePath
                        )
                    )
                )
            )
            val result = RewindStaleOutputCleaner.cleanCleanPlanDetailed(
                plan = plan,
                protectedDir = protectedDir,
                rootProjectDir = repo
            )
            assertEquals(listOf(removable.absolutePath), result.removed)
            assertEquals(listOf(absentFile.absolutePath), result.absent)
            assertEquals(listOf(outsideFile.absolutePath), result.protected)
            assertEquals(listOf(lockedFile.absolutePath), result.failed)
            assertFalse(result.isComplete)
            assertTrue(result.failureReasons.containsKey(lockedFile.absolutePath), "${result.failureReasons}")
            assertTrue(lockedFile.isFile)
            assertFalse(removable.exists())
        } finally {
            Files.setPosixFilePermissions(lockedParent.toPath(), origPerms)
        }

        // End-to-end Gradle TestKit: incomplete cleanup under non-strict vs strictCleanStaleOutputs=true
        val e2eDir = File(tempDir, "e2e-incomplete").apply { mkdirs() }
        File(e2eDir, "settings.gradle.kts").writeText("rootProject.name = \"j-gbn-05-e2e\"\n")
        File(e2eDir, "build.gradle.kts").writeText(
            """
            plugins { id("dev.rewind.jvm") }
            val lockedFile = layout.buildDirectory.file("locked/stuck.txt")
            tasks.register("consumer") {
                doLast { println("RAN_CONSUMER") }
            }
            tasks.register("producer") {
                outputs.file(lockedFile)
                doLast { println("RAN_PRODUCER") }
            }
            """.trimIndent()
        )
        val e2eLockedParent = File(e2eDir, "build/locked").apply { mkdirs() }
        val e2eLockedFile = File(e2eLockedParent, "stuck.txt").apply { writeText("locked\n") }
        val e2ePerms = Files.getPosixFilePermissions(e2eLockedParent.toPath())
        val orderReport = File(e2eDir, "build/reports/rewind/task-order.txt")
        try {
            Files.setPosixFilePermissions(
                e2eLockedParent.toPath(),
                setOf(PosixFilePermission.OWNER_READ, PosixFilePermission.OWNER_EXECUTE)
            )

            // Non-strict: records cleanedStaleOutputs=incomplete and taskOrderEnforced=false
            val relaxed = GradleRunner.create()
                .withProjectDir(e2eDir)
                .withPluginClasspath()
                .withArguments(
                    "consumer", "producer",
                    "--rerun-tasks",
                    "-Prewind.taskOrderSeed=3",
                    "-Prewind.cleanStaleOutputs=true",
                    "--max-workers=2"
                )
                .build()
            assertTrue(relaxed.output.contains("RAN_CONSUMER"), relaxed.output)
            val relaxedHeaders = headersOf(orderReport)
            assertTrue(relaxedHeaders.contains("# rewind cleanedStaleOutputs=incomplete"), orderReport.readText())
            assertTrue(relaxedHeaders.any { it.startsWith("# rewind cleanStaleOutputsIncomplete=") }, orderReport.readText())
            assertTrue(relaxedHeaders.contains("# rewind taskOrderEnforced=false"), orderReport.readText())

            // Strict mode: fails BEFORE executing ANY task action (both normal and isolatedOrderGate)
            for (useIso in listOf(false, true)) {
                val strictArgs = buildList {
                    add("consumer")
                    add("producer")
                    add("--rerun-tasks")
                    if (useIso) add("-Prewind.isolatedOrderGate=true")
                    add("-Prewind.taskOrderSeed=3")
                    add("-Prewind.cleanStaleOutputs=true")
                    add("-Prewind.strictCleanStaleOutputs=true")
                    add("--max-workers=2")
                }
                val strictFail = GradleRunner.create()
                    .withProjectDir(e2eDir)
                    .withPluginClasspath()
                    .withArguments(strictArgs)
                    .buildAndFail()
                assertFalse(strictFail.output.contains("RAN_CONSUMER"), "Task ran despite strict failure (iso=$useIso):\n${strictFail.output}")
                assertFalse(strictFail.output.contains("RAN_PRODUCER"), "Task ran despite strict failure (iso=$useIso):\n${strictFail.output}")
                assertTrue(
                    strictFail.output.contains("Strict cleanStaleOutputs was incomplete"),
                    "Missing strict incomplete error (iso=$useIso):\n${strictFail.output}"
                )
                val strictHeaders = headersOf(orderReport)
                assertTrue(strictHeaders.contains("# rewind cleanedStaleOutputs=incomplete"), orderReport.readText())
                assertTrue(strictHeaders.contains("# rewind taskOrderEnforced=false"), orderReport.readText())
            }
            assertTrue(e2eLockedFile.isFile)
        } finally {
            Files.setPosixFilePermissions(e2eLockedParent.toPath(), e2ePerms)
        }
    }

    // -------------------------------------------------------------------------
    // J-GBN-09: Contradicting forced-order constraints are explicitly recorded,
    //           valid topological order is preserved, taskOrderEnforced=false
    //           is emitted, and -Prewind.strictTaskOrder=true throws.
    // -------------------------------------------------------------------------

    @Test
    fun `J-GBN-09 contradicting forced order constraints record violations keep valid topological order and throw in strict mode`(
        @TempDir projectDir: File
    ) {
        // 1. Unit check on reorderWithForceTaskOrderDetailed & reorderWithSwapTaskPairDetailed
        val base = listOf(":producer", ":middle", ":consumer")
        val preds = mapOf(
            ":middle" to setOf(":producer"),
            ":consumer" to setOf(":middle")
        )
        val forcedRes = RewindTaskOrderService.reorderWithForceTaskOrderDetailed(
            baseOrder = base,
            forcedOrder = listOf(":consumer", ":producer"),
            predecessors = preds
        )
        assertTrue(
            forcedRes.orderedPaths.indexOf(":producer") < forcedRes.orderedPaths.indexOf(":consumer"),
            "Valid topological order must be preserved: ${forcedRes.orderedPaths}"
        )
        assertEquals(1, forcedRes.rejectedConstraints.size)
        assertEquals(":consumer", forcedRes.rejectedConstraints[0].earlierTask)
        assertEquals(":producer", forcedRes.rejectedConstraints[0].laterTask)

        val swapRes = RewindTaskOrderService.reorderWithSwapTaskPairDetailed(
            baseOrder = base,
            firstTask = ":consumer",
            secondTask = ":producer",
            predecessors = preds
        )
        assertTrue(swapRes.orderedPaths.indexOf(":producer") < swapRes.orderedPaths.indexOf(":consumer"))
        assertEquals(1, swapRes.rejectedConstraints.size)

        // 2. End-to-end Gradle TestKit: forceTaskOrder & swapTaskPair contradicting dependsOn
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"j-gbn-09-test\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins { id("dev.rewind.jvm") }
            val producer by tasks.registering {
                doLast { println("RAN :producer") }
            }
            val consumer by tasks.registering {
                dependsOn(producer)
                doLast { println("RAN :consumer") }
            }
            val other by tasks.registering {
                doLast { println("RAN :other") }
            }
            """.trimIndent()
        )
        val orderReport = File(projectDir, "build/reports/rewind/task-order.txt")

        // Non-strict forceTaskOrder contradicting dependsOn: keeps valid topological order, emits taskOrderEnforced=false
        val nonStrictForce = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "consumer", "other",
                "-Prewind.forceTaskOrder=:consumer,:producer",
                "--max-workers=2"
            )
            .build()
        val executedForce = parseTaskOrderPaths(orderReport)
        assertTrue(
            executedForce.indexOf(":producer") < executedForce.indexOf(":consumer"),
            "Topological order must hold: $executedForce\n${nonStrictForce.output}"
        )
        val forceHeaders = headersOf(orderReport)
        assertTrue(forceHeaders.contains("# rewind taskOrderEnforced=false"), orderReport.readText())
        assertTrue(
            forceHeaders.any { it.startsWith("# rewind orderViolation=") && it.contains(":consumer -> :producer") },
            orderReport.readText()
        )

        // Non-strict swapTaskPair contradicting dependsOn
        GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "consumer", "other",
                "-Prewind.swapTaskPair=:consumer,:producer",
                "--max-workers=2"
            )
            .build()
        val executedSwap = parseTaskOrderPaths(orderReport)
        assertTrue(executedSwap.indexOf(":producer") < executedSwap.indexOf(":consumer"))
        assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=false"), orderReport.readText())

        // Strict forceTaskOrder contradicting dependsOn throws BEFORE executing tasks
        val strictForceFail = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "consumer", "other",
                "-Prewind.forceTaskOrder=:consumer,:producer",
                "-Prewind.strictTaskOrder=true",
                "--max-workers=2"
            )
            .buildAndFail()
        assertFalse(strictForceFail.output.contains("RAN :producer"), strictForceFail.output)
        assertFalse(strictForceFail.output.contains("RAN :consumer"), strictForceFail.output)
        assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=false"), orderReport.readText())
        assertTrue(
            headersOf(orderReport).any { it.startsWith("# rewind orderViolation=") && it.contains(":consumer -> :producer") },
            orderReport.readText()
        )

        // Strict swapTaskPair contradicting dependsOn also throws
        val strictSwapFail = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "consumer", "other",
                "-Prewind.swapTaskPair=:consumer,:producer",
                "-Prewind.strictTaskOrder=true",
                "--max-workers=2"
            )
            .buildAndFail()
        assertFalse(strictSwapFail.output.contains("RAN :producer"), strictSwapFail.output)
        assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=false"), orderReport.readText())

        // Isolated order gate also handles contradicting forced order (non-strict preserves order + false, strict throws)
        val isoNonStrict = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "consumer", "other",
                "-Prewind.isolatedOrderGate=true",
                "-Prewind.forceTaskOrder=:consumer,:producer",
                "-Prewind.strictTaskOrder=false",
                "--max-workers=2"
            )
            .build()
        val isoOrder = parseTaskOrderPaths(orderReport)
        assertTrue(isoOrder.indexOf(":producer") < isoOrder.indexOf(":consumer"), isoNonStrict.output)
        assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=false"), orderReport.readText())

        val isoStrictFail = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "consumer", "other",
                "-Prewind.isolatedOrderGate=true",
                "-Prewind.forceTaskOrder=:consumer,:producer",
                "-Prewind.strictTaskOrder=true",
                "--max-workers=2"
            )
            .buildAndFail()
        assertFalse(isoStrictFail.output.contains("RAN :producer"), isoStrictFail.output)
        assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=false"), orderReport.readText())

        // finalizedBy contradiction: non-strict keeps finalized order + taskOrderEnforced=false; strict throws
        File(projectDir, "build.gradle.kts").appendText(
            "\n" + """
            val finTarget by tasks.registering {
                finalizedBy("finRunner")
                doLast { println("RAN :finTarget") }
            }
            val finRunner by tasks.registering {
                doLast { println("RAN :finRunner") }
            }
            """.trimIndent() + "\n"
        )
        GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "finTarget", "other",
                "-Prewind.forceTaskOrder=:finRunner,:finTarget",
                "--max-workers=2"
            )
            .build()
        val finOrder = parseTaskOrderPaths(orderReport)
        assertTrue(finOrder.indexOf(":finTarget") < finOrder.indexOf(":finRunner"), "finalizedBy order must hold: $finOrder")
        assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=false"), orderReport.readText())
        assertTrue(
            headersOf(orderReport).any { it.startsWith("# rewind orderViolation=") && it.contains(":finRunner -> :finTarget") },
            orderReport.readText()
        )

        val strictFinFail = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "finTarget", "other",
                "-Prewind.forceTaskOrder=:finRunner,:finTarget",
                "-Prewind.strictTaskOrder=true",
                "--max-workers=2"
            )
            .buildAndFail()
        assertFalse(strictFinFail.output.contains("RAN :finTarget"), strictFinFail.output)
        assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=false"), orderReport.readText())
    }
}
