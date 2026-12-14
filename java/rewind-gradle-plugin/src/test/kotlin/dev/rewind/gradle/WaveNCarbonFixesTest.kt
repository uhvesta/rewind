package dev.rewind.gradle

import org.gradle.api.GradleException
import org.gradle.testfixtures.ProjectBuilder
import org.gradle.testkit.runner.GradleRunner
import org.gradle.testkit.runner.TaskOutcome
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNull
import org.junit.jupiter.api.Assertions.assertThrows
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import java.io.File
import java.nio.file.Files
import java.nio.file.LinkOption

class WaveNCarbonFixesTest {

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
    // N-GBN-01: localOrGradleProperty resolves -D system properties via
    //           providers.systemProperty(...) so Configuration Cache invalidates
    //           when -Drewind.forceTaskOrder (or other -Drewind.*) changes.
    // -------------------------------------------------------------------------

    @Test
    fun `N-GBN-01 localOrGradleProperty uses providers systemProperty and CC invalidates on -Drewind forceTaskOrder reversal`(
        @TempDir tempDir: File
    ) {
        // 1. Unit check: localOrGradleProperty resolves system properties via providers.systemProperty
        //    and preserves extraProperties > gradleProperty > systemProperty > startParameter fallback.
        val unitProj = ProjectBuilder.builder().withProjectDir(File(tempDir, "unit-ngbn01").apply { mkdirs() }).build()
        val propKey = "rewind.ngbn01.unitProp"
        val prevVal = System.getProperty(propKey)
        try {
            System.clearProperty(propKey)
            assertNull(RewindPlugin.localOrGradleProperty(unitProj, propKey))

            unitProj.gradle.startParameter.systemPropertiesArgs = mapOf(propKey to "fromStartParam")
            assertEquals("fromStartParam", RewindPlugin.localOrGradleProperty(unitProj, propKey))

            System.setProperty(propKey, "fromSysProp")
            assertEquals("fromSysProp", RewindPlugin.localOrGradleProperty(unitProj, propKey))

            unitProj.extensions.extraProperties.set(propKey, "fromExtra")
            assertEquals("fromExtra", RewindPlugin.localOrGradleProperty(unitProj, propKey))
        } finally {
            if (prevVal == null) System.clearProperty(propKey) else System.setProperty(propKey, prevVal)
        }

        // 2. End-to-end Gradle TestKit under --configuration-cache:
        //    Reversing -Drewind.forceTaskOrder invalidates CC instead of reusing obsolete task order.
        val projDir = File(tempDir, "e2e-ngbn01").apply { mkdirs() }
        File(projDir, "settings.gradle.kts").writeText("rootProject.name = \"ngbn01-cc-sysprop\"\n")
        File(projDir, "build.gradle.kts").writeText(
            """
            plugins { id("dev.rewind.jvm") }
            tasks.register("alpha") { doLast { println("RAN :alpha") } }
            tasks.register("beta") { doLast { println("RAN :beta") } }
            """.trimIndent() + "\n"
        )
        val orderReport = File(projDir, "build/reports/rewind/task-order.txt")

        // Run 1: Store CC with -Drewind.forceTaskOrder=:alpha,:beta
        val run1 = GradleRunner.create()
            .withProjectDir(projDir)
            .withPluginClasspath()
            .withArguments(
                ":alpha", ":beta",
                "--configuration-cache",
                "--max-workers=2",
                "-Drewind.forceTaskOrder=:alpha,:beta"
            )
            .build()
        assertTrue(run1.output.contains("Configuration cache entry stored."), run1.output)
        assertEquals(listOf(":alpha", ":beta"), parseTaskOrderPaths(orderReport), run1.output)
        assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=true"), orderReport.readText())

        // Run 2: Identical -Drewind.forceTaskOrder=:alpha,:beta hits CC
        val run2 = GradleRunner.create()
            .withProjectDir(projDir)
            .withPluginClasspath()
            .withArguments(
                ":alpha", ":beta",
                "--configuration-cache",
                "--max-workers=2",
                "-Drewind.forceTaskOrder=:alpha,:beta"
            )
            .build()
        assertTrue(run2.output.contains("Reusing configuration cache."), run2.output)
        assertEquals(listOf(":alpha", ":beta"), parseTaskOrderPaths(orderReport), run2.output)
        assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=true"), orderReport.readText())

        // Run 3: Reverse -Drewind.forceTaskOrder=:beta,:alpha -> MUST invalidate CC and execute :beta,:alpha
        val run3 = GradleRunner.create()
            .withProjectDir(projDir)
            .withPluginClasspath()
            .withArguments(
                ":alpha", ":beta",
                "--configuration-cache",
                "--max-workers=2",
                "-Drewind.forceTaskOrder=:beta,:alpha"
            )
            .build()
        assertFalse(
            run3.output.contains("Reusing configuration cache."),
            "Changing -Drewind.forceTaskOrder must invalidate configuration cache:\n${run3.output}"
        )
        assertEquals(listOf(":beta", ":alpha"), parseTaskOrderPaths(orderReport), run3.output)
        assertTrue(headersOf(orderReport).contains("# rewind forceTaskOrder=:beta,:alpha"), orderReport.readText())
        assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=true"), orderReport.readText())

        // Run 4: Identical reversed -Drewind.forceTaskOrder=:beta,:alpha reuses updated CC
        val run4 = GradleRunner.create()
            .withProjectDir(projDir)
            .withPluginClasspath()
            .withArguments(
                ":alpha", ":beta",
                "--configuration-cache",
                "--max-workers=2",
                "-Drewind.forceTaskOrder=:beta,:alpha"
            )
            .build()
        assertTrue(run4.output.contains("Reusing configuration cache."), run4.output)
        assertEquals(listOf(":beta", ":alpha"), parseTaskOrderPaths(orderReport), run4.output)
        assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=true"), orderReport.readText())

        // Run 5: Switch to -Drewind.swapTaskPair=:alpha,:beta (dropping -Drewind.forceTaskOrder) -> invalidates CC
        val run5 = GradleRunner.create()
            .withProjectDir(projDir)
            .withPluginClasspath()
            .withArguments(
                ":alpha", ":beta",
                "--configuration-cache",
                "--max-workers=2",
                "-Drewind.swapTaskPair=:alpha,:beta"
            )
            .build()
        assertFalse(
            run5.output.contains("Reusing configuration cache."),
            "Dropping -Drewind.forceTaskOrder must invalidate configuration cache:\n${run5.output}"
        )
        assertEquals(listOf(":alpha", ":beta"), parseTaskOrderPaths(orderReport), run5.output)
        assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=true"), orderReport.readText())

        // 3. Also verify -Drewind.forceTaskOrder reversal invalidates CC under isolatedOrderGate=true
        val isoDir = File(tempDir, "e2e-ngbn01-iso").apply { mkdirs() }
        projDir.copyRecursively(isoDir, overwrite = true)
        File(isoDir, ".gradle").deleteRecursively()
        val isoReport = File(isoDir, "build/reports/rewind/task-order.txt")

        val isoRun1 = GradleRunner.create()
            .withProjectDir(isoDir)
            .withPluginClasspath()
            .withArguments(
                ":alpha", ":beta",
                "--configuration-cache",
                "--parallel",
                "--max-workers=2",
                "-Prewind.isolatedOrderGate=true",
                "-Drewind.forceTaskOrder=:alpha,:beta"
            )
            .build()
        assertEquals(listOf(":alpha", ":beta"), parseTaskOrderPaths(isoReport), isoRun1.output)

        val isoRun2 = GradleRunner.create()
            .withProjectDir(isoDir)
            .withPluginClasspath()
            .withArguments(
                ":alpha", ":beta",
                "--configuration-cache",
                "--parallel",
                "--max-workers=2",
                "-Prewind.isolatedOrderGate=true",
                "-Drewind.forceTaskOrder=:beta,:alpha"
            )
            .build()
        assertFalse(isoRun2.output.contains("Reusing configuration cache."), isoRun2.output)
        assertEquals(listOf(":beta", ":alpha"), parseTaskOrderPaths(isoReport), isoRun2.output)
        assertTrue(headersOf(isoReport).contains("# rewind taskOrderEnforced=true"), isoReport.readText())
    }

    // -------------------------------------------------------------------------
    // N-GBN-02: Symlinked outputs.dir("build/alias") where alias -> actual must
    //           never authorize recursive deletion of outputs.file("build/actual").
    // -------------------------------------------------------------------------

    @Test
    fun `N-GBN-02 symlinked outputs dir alias never authorizes recursive deletion of outputs file target`(
        @TempDir tempDir: File
    ) {
        // 1. Unit check: outputs.dir(build/alias) + outputs.file(build/actual) where alias -> actual
        val unitDir = File(tempDir, "unit-ngbn02").apply { mkdirs() }
        val buildDir = File(unitDir, "build").apply { mkdirs() }
        val protectedDir = File(buildDir, "reports/rewind").apply { mkdirs() }
        val actualDir = File(buildDir, "actual").apply { mkdirs() }
        val keepFile = File(actualDir, "nested/keep.txt").apply {
            parentFile.mkdirs()
            writeText("must-survive\n")
        }
        val aliasLink = File(buildDir, "alias").toPath()
        Files.createSymbolicLink(aliasLink, actualDir.toPath())

        val aliasAndFilePlan = RewindStaleOutputCleaner.CleanPlan(
            taskCount = 1,
            entries = listOf(
                RewindStaleOutputCleaner.CleanTargetEntry(
                    projectPath = ":",
                    projectDirPath = unitDir.absolutePath,
                    buildDirPath = buildDir.absolutePath,
                    outputPaths = listOf(aliasLink.toAbsolutePath().toString(), actualDir.absolutePath),
                    outputDirPaths = listOf(aliasLink.toAbsolutePath().toString())
                )
            )
        )
        val res1 = RewindStaleOutputCleaner.cleanCleanPlanDetailed(
            plan = aliasAndFilePlan,
            protectedDir = protectedDir,
            rootProjectDir = unitDir
        )
        assertTrue(res1.failed.isEmpty(), "Unexpected failures: ${res1.failureReasons}")
        assertTrue(actualDir.absolutePath in res1.protected, "Expected actualDir in protectedPaths: $res1")
        assertEquals(listOf(aliasLink.toAbsolutePath().toString()), res1.removed)
        assertFalse(Files.exists(aliasLink, LinkOption.NOFOLLOW_LINKS), "Symlink leaf alias should be unlinked")
        assertFalse(aliasLink.toFile().isDirectory, "Unlinked symlink alias must not be recreated as a directory")
        assertTrue(keepFile.isFile && keepFile.readText() == "must-survive\n")

        // 2. Unit check: chained symlinks alias2 -> alias1 -> actual + regular file declared as outputs.dir
        val alias1 = File(buildDir, "alias1").toPath()
        val alias2 = File(buildDir, "alias2").toPath()
        Files.createSymbolicLink(alias1, actualDir.toPath())
        Files.createSymbolicLink(alias2, alias1)
        val regularFile = File(buildDir, "plain-file.txt").apply { writeText("plain\n") }

        val chainedPlan = RewindStaleOutputCleaner.CleanPlan(
            taskCount = 1,
            entries = listOf(
                RewindStaleOutputCleaner.CleanTargetEntry(
                    projectPath = ":",
                    projectDirPath = unitDir.absolutePath,
                    buildDirPath = buildDir.absolutePath,
                    outputPaths = listOf(
                        alias2.toAbsolutePath().toString(),
                        actualDir.absolutePath,
                        regularFile.absolutePath
                    ),
                    outputDirPaths = listOf(
                        alias2.toAbsolutePath().toString(),
                        regularFile.absolutePath
                    )
                )
            )
        )
        val res2 = RewindStaleOutputCleaner.cleanCleanPlanDetailed(
            plan = chainedPlan,
            protectedDir = protectedDir,
            rootProjectDir = unitDir
        )
        assertTrue(res2.failed.isEmpty(), "Unexpected failures: ${res2.failureReasons}")
        assertTrue(actualDir.absolutePath in res2.protected, "Expected actualDir protected under chained symlink: $res2")
        assertTrue(keepFile.isFile && keepFile.readText() == "must-survive\n")
        assertFalse(regularFile.exists(), "Regular file should be removed non-recursively")
        assertFalse(regularFile.isDirectory, "Regular file at outputs.dir must not be recreated as directory")

        // 3. Unit check: OS-ancestor symlink alias above projectDir keeps file-only declarations non-recursive
        //    even when outputs.dir(aliasProj/build/alias) targets realActual.
        val realContainer = File(tempDir, "real-container").apply { mkdirs() }
        val realProj = File(realContainer, "proj").apply { mkdirs() }
        val realBuild = File(realProj, "build").apply { mkdirs() }
        val realProtected = File(realBuild, "reports/rewind").apply { mkdirs() }
        val realActual = File(realBuild, "actual").apply { mkdirs() }
        val realKeep = File(realActual, "nested/keep.txt").apply {
            parentFile.mkdirs()
            writeText("ancestor-alias-keep\n")
        }
        val realAlias = File(realBuild, "alias").toPath()
        Files.createSymbolicLink(realAlias, realActual.toPath())
        val containerAlias = File(tempDir, "alias-container").toPath()
        Files.createSymbolicLink(containerAlias, realContainer.toPath())
        val aliasProj = containerAlias.resolve("proj")
        val aliasProjBuild = aliasProj.resolve("build")

        val ancestorAliasPlan = RewindStaleOutputCleaner.CleanPlan(
            taskCount = 1,
            entries = listOf(
                RewindStaleOutputCleaner.CleanTargetEntry(
                    projectPath = ":",
                    projectDirPath = aliasProj.toString(),
                    buildDirPath = aliasProjBuild.toString(),
                    outputPaths = listOf(
                        aliasProjBuild.resolve("alias").toString(),
                        realActual.absolutePath,
                        aliasProjBuild.resolve("actual").toString()
                    ),
                    outputDirPaths = listOf(aliasProjBuild.resolve("alias").toString())
                )
            )
        )
        val res3 = RewindStaleOutputCleaner.cleanCleanPlanDetailed(
            plan = ancestorAliasPlan,
            protectedDir = realProtected,
            rootProjectDir = aliasProj.toFile()
        )
        assertTrue(res3.failed.isEmpty(), "Unexpected failures: ${res3.failureReasons}")
        assertTrue(realKeep.isFile && realKeep.readText() == "ancestor-alias-keep\n")
        assertFalse(Files.exists(realAlias, LinkOption.NOFOLLOW_LINKS))
        assertTrue(realActual.absolutePath in res3.protected, "Expected realActual protected: $res3")

        // 4. Unit check: validated non-symlink outputs.dir("build/actual") + outputs.file("build/alias")
        //    cleans actual recursively and unlinks alias.
        val realDirBuild = File(tempDir, "real-dir-unit/build").apply { mkdirs() }
        val realDirProj = realDirBuild.parentFile
        val realDirTarget = File(realDirBuild, "actual").apply { mkdirs() }
        val staleInTarget = File(realDirTarget, "stale.txt").apply { writeText("stale\n") }
        val realDirAlias = File(realDirBuild, "alias").toPath()
        Files.createSymbolicLink(realDirAlias, realDirTarget.toPath())

        val validDirPlan = RewindStaleOutputCleaner.CleanPlan(
            taskCount = 1,
            entries = listOf(
                RewindStaleOutputCleaner.CleanTargetEntry(
                    projectPath = ":",
                    projectDirPath = realDirProj.absolutePath,
                    buildDirPath = realDirBuild.absolutePath,
                    outputPaths = listOf(realDirAlias.toString(), realDirTarget.absolutePath),
                    outputDirPaths = listOf(realDirTarget.absolutePath)
                )
            )
        )
        val res4 = RewindStaleOutputCleaner.cleanCleanPlanDetailed(
            plan = validDirPlan,
            protectedDir = File(realDirBuild, "reports/rewind"),
            rootProjectDir = realDirProj
        )
        assertTrue(res4.failed.isEmpty(), "Unexpected failures: ${res4.failureReasons}")
        assertFalse(staleInTarget.exists())
        assertTrue(realDirTarget.isDirectory)
        assertFalse(Files.exists(realDirAlias, LinkOption.NOFOLLOW_LINKS))

        // 5. ProjectBuilder + End-to-end Gradle TestKit with real Gradle tasks:
        //    (a) ProjectBuilder task declaring outputs.dir(build/alias) and outputs.file(build/actual)
        val pbDir = File(tempDir, "pb-ngbn02").apply { mkdirs() }
        val pbProj = ProjectBuilder.builder().withProjectDir(pbDir).build()
        val pbBuild = pbProj.layout.buildDirectory.get().asFile.apply { mkdirs() }
        val pbActual = File(pbBuild, "actual").apply { mkdirs() }
        val pbKeep = File(pbActual, "nested/keep.txt").apply {
            parentFile.mkdirs()
            writeText("pb-must-survive\n")
        }
        val pbAlias = File(pbBuild, "alias").toPath()
        Files.createSymbolicLink(pbAlias, pbActual.toPath())
        val pbTask = pbProj.tasks.register("aliasAndFile") {
            outputs.dir(pbAlias.toFile())
            outputs.file(pbActual)
        }.get()
        val pbPlan = RewindStaleOutputCleaner.buildCleanPlan(listOf(pbTask))
        val pbRes = RewindStaleOutputCleaner.cleanCleanPlanDetailed(
            plan = pbPlan,
            protectedDir = File(pbBuild, "reports/rewind"),
            rootProjectDir = pbProj.projectDir
        )
        assertTrue(pbRes.failed.isEmpty(), "Unexpected failures: ${pbRes.failureReasons}")
        assertTrue(pbActual.absolutePath in pbRes.protected, "Expected pbActual protected: $pbRes")
        assertTrue(pbKeep.isFile && pbKeep.readText() == "pb-must-survive\n")
        assertFalse(Files.exists(pbAlias, LinkOption.NOFOLLOW_LINKS))

        //    (b) End-to-end Gradle TestKit: outputs.dir(build/alias) unlinks alias and preserves target,
        //        and combined outputs.dir(build/alias) + outputs.file(build/actual) removes only alias (1 path).
        val e2eDir = File(tempDir, "e2e-ngbn02").apply { mkdirs() }
        File(e2eDir, "settings.gradle.kts").writeText("rootProject.name = \"ngbn02-symlink-alias\"\n")
        File(e2eDir, "build.gradle.kts").writeText(
            """
            plugins { id("dev.rewind.jvm") }

            val aliasDir = layout.buildDirectory.dir("alias")
            val actualPath = layout.buildDirectory.file("actual")

            tasks.register("aliasOnlyDirTask") {
                outputs.dir(aliasDir)
                doLast {
                    val actualKeep = actualPath.get().asFile.resolve("nested/keep.txt")
                    println("ALIAS_ONLY_KEEP_EXISTS=" + actualKeep.isFile)
                    println("ALIAS_ONLY_IS_SYMLINK=" + java.nio.file.Files.isSymbolicLink(
                        aliasDir.get().asFile.toPath()
                    ))
                }
            }

            tasks.register("aliasAndFileTask") {
                outputs.dir(aliasDir)
                outputs.file(actualPath)
                outputs.upToDateWhen { false }
                doLast {}
            }
            """.trimIndent() + "\n"
        )
        val e2eActual = File(e2eDir, "build/actual").apply { mkdirs() }
        val e2eKeep = File(e2eActual, "nested/keep.txt").apply {
            parentFile.mkdirs()
            writeText("e2e-must-survive\n")
        }
        val e2eAlias = File(e2eDir, "build/alias").toPath()
        Files.createSymbolicLink(e2eAlias, e2eActual.toPath())

        val aliasOnlyRes = GradleRunner.create()
            .withProjectDir(e2eDir)
            .withPluginClasspath()
            .withArguments(
                "aliasOnlyDirTask",
                "--rerun-tasks",
                "-Prewind.taskOrderSeed=5",
                "-Prewind.cleanStaleOutputs=true"
            )
            .build()
        assertTrue(aliasOnlyRes.output.contains("ALIAS_ONLY_KEEP_EXISTS=true"), aliasOnlyRes.output)
        assertTrue(aliasOnlyRes.output.contains("ALIAS_ONLY_IS_SYMLINK=false"), aliasOnlyRes.output)
        assertTrue(e2eKeep.isFile && e2eKeep.readText() == "e2e-must-survive\n")
        assertFalse(Files.isSymbolicLink(e2eAlias))

        // Recreate symlink alias and run combined outputs.dir(alias) + outputs.file(actual).
        // Cleaner runs in :rewindCleanStaleOutputs before Gradle's own pre-task outputs.file validation:
        // verify it removes only 1 path (alias) and leaves actual/nested/keep.txt completely intact.
        e2eAlias.toFile().deleteRecursively()
        Files.createSymbolicLink(e2eAlias, e2eActual.toPath())
        val combinedRes = GradleRunner.create()
            .withProjectDir(e2eDir)
            .withPluginClasspath()
            .withArguments(
                "aliasAndFileTask",
                "--rerun-tasks",
                "-Prewind.taskOrderSeed=5",
                "-Prewind.cleanStaleOutputs=true"
            )
            .buildAndFail()
        assertTrue(
            combinedRes.output.contains("removed 1 stale output path(s)"),
            "Expected only the symlink leaf to be removed:\n${combinedRes.output}"
        )
        assertTrue(e2eKeep.isFile && e2eKeep.readText() == "e2e-must-survive\n")
        assertFalse(Files.exists(e2eAlias, LinkOption.NOFOLLOW_LINKS))
    }

    // -------------------------------------------------------------------------
    // N-GBN-03: Strict ordering under Isolated Projects fails the build when
    //           requested endpoints are unscheduled (e.g. :alpha,:missing).
    // -------------------------------------------------------------------------

    @Test
    fun `N-GBN-03 strict task ordering fails the build when requested endpoints are unscheduled under Isolated Projects`(
        @TempDir tempDir: File
    ) {
        // 1. Unit check: RewindTaskOrderService.resolveConfiguredOrder rejects same-task swap without plannedTasks
        val sameSwap = RewindTaskOrderService.resolveConfiguredOrder(
            orderedTokens = emptyList(),
            swapPair = ":alpha" to ":alpha",
            plannedTasks = emptySet(),
            fromControlFile = false
        )
        assertEquals("swap_pair_resolved_to_same_task", sameSwap.reason)
        assertTrue(sameSwap.unresolvedTokens.isNotEmpty())

        // 2. Unit check: RewindIsolatedOrderGateService in IP-like empty-plan mode fails on close() in strict mode
        val strictUnitDir = File(tempDir, "unit-ngbn03-strict").apply { mkdirs() }
        val strictProj = ProjectBuilder.builder().withProjectDir(strictUnitDir).build()
        val strictOut = File(strictUnitDir, "build/reports/rewind/task-order.txt")
        val strictSvc = RewindIsolatedOrderGateService.registerService(
            project = strictProj,
            outputFile = strictOut,
            forceTaskOrder = ":alpha,:missing",
            strictOrdering = true
        ).get()
        assertTrue(strictSvc.awaitTurn(":alpha"))
        strictSvc.markCompleted(":alpha")
        val closeEx = assertThrows(GradleException::class.java) {
            strictSvc.close()
        }
        assertTrue(closeEx.message?.contains("Strict task ordering could not be enforced") == true, closeEx.message)
        assertTrue(closeEx.message?.contains(":missing") == true, closeEx.message)
        assertTrue(headersOf(strictOut).contains("# rewind taskOrderEnforced=false"), strictOut.readText())
        assertTrue(headersOf(strictOut).contains("# rewind orderViolations=1"), strictOut.readText())

        // 3. End-to-end Gradle TestKit under -Dorg.gradle.unsafe.isolated-projects=true
        val singleDir = File(tempDir, "e2e-ngbn03-single").apply { mkdirs() }
        File(singleDir, "settings.gradle.kts").writeText("rootProject.name = \"ngbn03-single-ip\"\n")
        File(singleDir, "build.gradle.kts").writeText(
            """
            plugins { id("dev.rewind.jvm") }
            tasks.register("alpha") { doLast { println("RAN :alpha") } }
            tasks.register("beta") { doLast { println("RAN :beta") } }
            """.trimIndent() + "\n"
        )
        val singleReport = File(singleDir, "build/reports/rewind/task-order.txt")

        // Strict forceTaskOrder=:alpha,:missing under IP -> MUST FAIL
        val failForce = GradleRunner.create()
            .withProjectDir(singleDir)
            .withPluginClasspath()
            .withArguments(
                ":alpha",
                "-Dorg.gradle.unsafe.isolated-projects=true",
                "-Prewind.strictTaskOrder=true",
                "-Prewind.forceTaskOrder=:alpha,:missing"
            )
            .buildAndFail()
        assertTrue(
            failForce.output.contains("Strict task ordering could not be enforced"),
            "Expected strict ordering failure for unscheduled :missing:\n${failForce.output}"
        )
        assertTrue(failForce.output.contains(":missing"), failForce.output)
        assertTrue(headersOf(singleReport).contains("# rewind taskOrderEnforced=false"), singleReport.readText())
        assertTrue(headersOf(singleReport).contains("# rewind orderViolations=1"), singleReport.readText())

        // Strict swapTaskPair=:alpha,:missing under IP -> MUST FAIL
        val failSwap = GradleRunner.create()
            .withProjectDir(singleDir)
            .withPluginClasspath()
            .withArguments(
                ":alpha",
                "-Dorg.gradle.unsafe.isolated-projects=true",
                "-Prewind.strictTaskOrder=true",
                "-Prewind.swapTaskPair=:alpha,:missing"
            )
            .buildAndFail()
        assertTrue(failSwap.output.contains("Strict task ordering could not be enforced"), failSwap.output)
        assertTrue(headersOf(singleReport).contains("# rewind taskOrderEnforced=false"), singleReport.readText())

        // Strict forceTaskOrder=:alpha,:missing + cleanStaleOutputs=true (non-strict clean) -> still MUST FAIL on missing endpoint
        val failForceWithNonStrictClean = GradleRunner.create()
            .withProjectDir(singleDir)
            .withPluginClasspath()
            .withArguments(
                ":alpha",
                "--rerun-tasks",
                "-Dorg.gradle.unsafe.isolated-projects=true",
                "-Prewind.strictTaskOrder=true",
                "-Prewind.forceTaskOrder=:alpha,:missing",
                "-Prewind.cleanStaleOutputs=true"
            )
            .buildAndFail()
        assertTrue(
            failForceWithNonStrictClean.output.contains("Strict task ordering could not be enforced"),
            failForceWithNonStrictClean.output
        )

        // Valid strict forceTaskOrder=:alpha with non-strict cleanStaleOutputs=true -> MUST SUCCEED
        // (cleanStaleOutputs unperformed must not falsely trigger strict-order failure when ordering succeeded)
        val okValidWithNonStrictClean = GradleRunner.create()
            .withProjectDir(singleDir)
            .withPluginClasspath()
            .withArguments(
                ":alpha",
                "--rerun-tasks",
                "-Dorg.gradle.unsafe.isolated-projects=true",
                "-Prewind.strictTaskOrder=true",
                "-Prewind.forceTaskOrder=:alpha",
                "-Prewind.cleanStaleOutputs=true"
            )
            .build()
        assertEquals(TaskOutcome.SUCCESS, okValidWithNonStrictClean.task(":alpha")?.outcome, okValidWithNonStrictClean.output)
        assertTrue(headersOf(singleReport).contains("# rewind cleanedStaleOutputs=unperformed"), singleReport.readText())
        assertTrue(headersOf(singleReport).contains("# rewind taskOrderEnforced=false"), singleReport.readText())

        // Relaxed mode (-Prewind.strictTaskOrder=false) with :alpha,:missing -> succeeds with taskOrderEnforced=false
        val relaxedRes = GradleRunner.create()
            .withProjectDir(singleDir)
            .withPluginClasspath()
            .withArguments(
                ":alpha",
                "-Dorg.gradle.unsafe.isolated-projects=true",
                "-Prewind.strictTaskOrder=false",
                "-Prewind.forceTaskOrder=:alpha,:missing"
            )
            .build()
        assertEquals(TaskOutcome.SUCCESS, relaxedRes.task(":alpha")?.outcome, relaxedRes.output)
        assertTrue(headersOf(singleReport).contains("# rewind taskOrderEnforced=false"), singleReport.readText())
        assertTrue(headersOf(singleReport).contains("# rewind orderViolations=1"), singleReport.readText())

        // 4. Multi-project Isolated Projects: valid cross-project order passes; missing cross-project endpoint fails
        val multiDir = File(tempDir, "e2e-ngbn03-multi").apply { mkdirs() }
        File(multiDir, "settings.gradle.kts").writeText(
            """
            rootProject.name = "ngbn03-multi-ip"
            include(":subA", ":subB")
            """.trimIndent() + "\n"
        )
        File(multiDir, "build.gradle.kts").writeText("""plugins { id("dev.rewind.jvm") apply false }""" + "\n")
        for (sub in listOf("subA", "subB")) {
            File(multiDir, sub).mkdirs()
            File(multiDir, "$sub/build.gradle.kts").writeText(
                """
                plugins { id("dev.rewind.jvm") }
                tasks.register("work") { doLast { println("RAN :$sub:work") } }
                """.trimIndent() + "\n"
            )
        }
        val multiReport = File(multiDir, "build/reports/rewind/task-order.txt")

        // Both endpoints scheduled -> succeeds and enforces :subB:work before :subA:work
        val multiOk = GradleRunner.create()
            .withProjectDir(multiDir)
            .withPluginClasspath()
            .withArguments(
                ":subA:work", ":subB:work",
                "--parallel",
                "--max-workers=2",
                "-Dorg.gradle.unsafe.isolated-projects=true",
                "-Prewind.strictTaskOrder=true",
                "-Prewind.forceTaskOrder=:subB:work,:subA:work"
            )
            .build()
        assertEquals(listOf(":subB:work", ":subA:work"), parseTaskOrderPaths(multiReport), multiOk.output)
        assertTrue(headersOf(multiReport).contains("# rewind taskOrderEnforced=true"), multiReport.readText())

        // Only :subA:work scheduled -> :subB:work missing -> MUST FAIL
        val multiFail = GradleRunner.create()
            .withProjectDir(multiDir)
            .withPluginClasspath()
            .withArguments(
                ":subA:work",
                "-Dorg.gradle.unsafe.isolated-projects=true",
                "-Prewind.strictTaskOrder=true",
                "-Prewind.forceTaskOrder=:subA:work,:subB:work"
            )
            .buildAndFail()
        assertTrue(multiFail.output.contains("Strict task ordering could not be enforced"), multiFail.output)
        assertTrue(multiFail.output.contains(":subB:work"), multiFail.output)
        assertTrue(headersOf(multiReport).contains("# rewind taskOrderEnforced=false"), multiReport.readText())
        assertTrue(headersOf(multiReport).contains("# rewind orderViolations=1"), multiReport.readText())
    }
}
