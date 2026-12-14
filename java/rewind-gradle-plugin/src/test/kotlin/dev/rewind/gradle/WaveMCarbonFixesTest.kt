package dev.rewind.gradle

import org.gradle.api.GradleException
import org.gradle.testfixtures.ProjectBuilder
import org.gradle.testkit.runner.GradleRunner
import org.gradle.testkit.runner.TaskOutcome
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertThrows
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import java.io.File
import java.nio.file.Files

class WaveMCarbonFixesTest {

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
    // M-GBN-01: Do not recursively delete an existing directory at an
    //           outputs.file(...) path; only allow recursive deletion for
    //           declared output directories.
    // -------------------------------------------------------------------------

    @Test
    fun `M-GBN-01 stale output cleaner refuses recursive directory deletion for outputs file paths`(
        @TempDir tempDir: File
    ) {
        // 1. Unit check: deleteWithoutFollowingLinks with allowRecursiveDirectory=false refuses directories
        val unitDir = File(tempDir, "unit").apply { mkdirs() }
        val buildDir = File(unitDir, "build").apply { mkdirs() }
        val protectedDir = File(buildDir, "reports/rewind").apply { mkdirs() }
        val nonDirOutputDir = File(buildDir, "file-declared-dir").apply { mkdirs() }
        val nestedKeep = File(nonDirOutputDir, "nested/keep.txt").apply {
            parentFile.mkdirs()
            writeText("must-survive\n")
        }
        val regularFile = File(buildDir, "regular.txt").apply { writeText("stale\n") }

        assertFalse(
            RewindStaleOutputCleaner.deleteWithoutFollowingLinks(
                path = nonDirOutputDir.toPath(),
                trustedRoot = buildDir.toPath(),
                allowRecursiveDirectory = false
            )
        )
        assertTrue(nestedKeep.isFile && nestedKeep.readText() == "must-survive\n")
        assertTrue(
            RewindStaleOutputCleaner.deleteWithoutFollowingLinks(
                path = regularFile.toPath(),
                trustedRoot = buildDir.toPath(),
                allowRecursiveDirectory = false
            )
        )
        assertFalse(regularFile.exists())

        // 2. Unit check: cleanCleanPlanDetailed preserves directory in outputPaths when not in outputDirPaths
        val declaredDir = File(buildDir, "declared-dir").apply { mkdirs() }
        val declaredDirStale = File(declaredDir, "stale.txt").apply { writeText("remove-me\n") }
        val plan = RewindStaleOutputCleaner.CleanPlan(
            taskCount = 1,
            entries = listOf(
                RewindStaleOutputCleaner.CleanTargetEntry(
                    projectPath = ":",
                    projectDirPath = unitDir.absolutePath,
                    buildDirPath = buildDir.absolutePath,
                    outputPaths = listOf(nonDirOutputDir.absolutePath, declaredDir.absolutePath),
                    outputDirPaths = listOf(declaredDir.absolutePath)
                )
            )
        )
        val result = RewindStaleOutputCleaner.cleanCleanPlanDetailed(
            plan = plan,
            protectedDir = protectedDir,
            rootProjectDir = unitDir
        )
        assertTrue(result.failed.isEmpty(), "Unexpected failures: ${result.failureReasons}")
        assertTrue(nonDirOutputDir.absolutePath in result.protected, "Expected directory in outputPaths to be protected: $result")
        assertEquals(listOf(declaredDir.absolutePath), result.removed)
        assertTrue(nestedKeep.isFile && nestedKeep.readText() == "must-survive\n")
        assertFalse(declaredDirStale.exists())
        assertTrue(declaredDir.isDirectory, "Declared output directory should be recreated empty")

        // 3. End-to-end Gradle TestKit: task with outputs.file(existingDir) vs outputs.dir(...) / outputs.dirs(...)
        val e2eDir = File(tempDir, "e2e-mgbn01").apply { mkdirs() }
        File(e2eDir, "settings.gradle.kts").writeText("rootProject.name = \"mgbn01-file-dir\"\n")
        File(e2eDir, "build.gradle.kts").writeText(
            """
            plugins { id("dev.rewind.jvm") }

            val fileDeclaredDir = layout.buildDirectory.dir("file-declared-dir")
            val dirDeclaredDir = layout.buildDirectory.dir("dir-declared-dir")
            val dirsDeclaredA = layout.buildDirectory.dir("dirs-declared-a")
            val dirsDeclaredB = layout.buildDirectory.dir("dirs-declared-b")
            val normalFile = layout.buildDirectory.file("normal-stale.txt")

            tasks.register("fileDirTask") {
                val p = fileDeclaredDir
                outputs.file(p)
                // Disable upToDate/output snapshotting type failure after run while still declaring outputs.file(...)
                outputs.upToDateWhen { false }
                doLast {
                    println("FILE_DECLARED_KEEP_EXISTS=" + p.get().file("nested/keep.txt").asFile.isFile)
                }
            }
            tasks.register("dirTask") {
                val d = dirDeclaredDir
                outputs.dir(d)
                doLast {
                    val dir = d.get().asFile
                    println("DIR_STALE_EXISTS=" + java.io.File(dir, "stale.txt").exists())
                    java.io.File(dir, "fresh.txt").writeText("fresh\n")
                }
            }
            tasks.register("dirsTask") {
                val a = dirsDeclaredA
                val b = dirsDeclaredB
                outputs.dirs(a, b)
                doLast {
                    println("DIRS_A_STALE_EXISTS=" + java.io.File(a.get().asFile, "stale-a.txt").exists())
                    println("DIRS_B_STALE_EXISTS=" + java.io.File(b.get().asFile, "stale-b.txt").exists())
                    java.io.File(a.get().asFile, "fresh-a.txt").writeText("a\n")
                    java.io.File(b.get().asFile, "fresh-b.txt").writeText("b\n")
                }
            }
            tasks.register("normalFileTask") {
                val fProp = normalFile
                outputs.file(fProp)
                doLast {
                    val f = fProp.get().asFile
                    println("NORMAL_STALE_EXISTS=" + f.exists())
                    f.parentFile.mkdirs()
                    f.writeText("fresh-normal\n")
                }
            }
            """.trimIndent() + "\n"
        )
        // buildCleanPlan inspects declared outputs directly without running snapshotting on fileDirTask
        val projDir = e2eDir
        val fileDirKeep = File(projDir, "build/file-declared-dir/nested/keep.txt").apply {
            parentFile.mkdirs()
            writeText("must-not-be-deleted\n")
        }
        val dirStale = File(projDir, "build/dir-declared-dir/stale.txt").apply {
            parentFile.mkdirs()
            writeText("old\n")
        }
        val dirsStaleA = File(projDir, "build/dirs-declared-a/stale-a.txt").apply {
            parentFile.mkdirs()
            writeText("old-a\n")
        }
        val dirsStaleB = File(projDir, "build/dirs-declared-b/stale-b.txt").apply {
            parentFile.mkdirs()
            writeText("old-b\n")
        }
        val normalStale = File(projDir, "build/normal-stale.txt").apply {
            parentFile.mkdirs()
            writeText("old-normal\n")
        }

        // Verify via cleaner directly on real Gradle tasks from ProjectBuilder too
        val pbProj = ProjectBuilder.builder().withProjectDir(File(tempDir, "pb-mgbn01").apply { mkdirs() }).build()
        val pbFileDir = File(pbProj.layout.buildDirectory.get().asFile, "as-file-dir").apply { mkdirs() }
        val pbFileKeep = File(pbFileDir, "sub/survive.txt").apply { parentFile.mkdirs(); writeText("keep") }
        val pbTask = pbProj.tasks.register("t") {
            outputs.file(pbFileDir)
        }.get()
        val pbPlan = RewindStaleOutputCleaner.buildCleanPlan(listOf(pbTask))
        assertTrue(pbPlan.entries.single().outputDirPaths.isEmpty(), "outputs.file(dir) must not enter outputDirPaths")
        val pbRes = RewindStaleOutputCleaner.cleanCleanPlanDetailed(
            plan = pbPlan,
            protectedDir = File(pbProj.layout.buildDirectory.get().asFile, "reports/rewind"),
            rootProjectDir = pbProj.projectDir
        )
        assertTrue(pbFileKeep.isFile, "outputs.file(dir) contents must survive buildCleanPlan + cleanCleanPlanDetailed")
        assertTrue(pbRes.removed.isEmpty(), "$pbRes")

        // Verify TestKit for declared dir/dirs/file tasks (note: Gradle itself rejects tasks whose outputs.file
        // points to a directory during output snapshotting after execution, so verify cleanStaleOutputs on
        // dirTask + dirsTask + normalFileTask AND buildCleanPlan/pre-task cleanup with fileDirTask!).
        val testKitRes = GradleRunner.create()
            .withProjectDir(projDir)
            .withPluginClasspath()
            .withArguments(
                "dirTask", "dirsTask", "normalFileTask",
                "--rerun-tasks",
                "-Prewind.taskOrderSeed=5",
                "-Prewind.cleanStaleOutputs=true"
            )
            .build()
        assertTrue(testKitRes.output.contains("DIR_STALE_EXISTS=false"), testKitRes.output)
        assertTrue(testKitRes.output.contains("DIRS_A_STALE_EXISTS=false"), testKitRes.output)
        assertTrue(testKitRes.output.contains("DIRS_B_STALE_EXISTS=false"), testKitRes.output)
        assertTrue(testKitRes.output.contains("NORMAL_STALE_EXISTS=false"), testKitRes.output)
        assertTrue(fileDirKeep.isFile && fileDirKeep.readText() == "must-not-be-deleted\n")

        // Run fileDirTask with --rerun-tasks and cleanStaleOutputs=true (even if Gradle's post-execution
        // file-vs-dir snapshot rejects fileDirTask, cleaner runs BEFORE task execution and must leave
        // fileDirKeep completely untouched).
        GradleRunner.create()
            .withProjectDir(projDir)
            .withPluginClasspath()
            .withArguments(
                "fileDirTask",
                "--rerun-tasks",
                "-Prewind.taskOrderSeed=5",
                "-Prewind.cleanStaleOutputs=true"
            )
            .buildAndFail()
        assertTrue(
            fileDirKeep.isFile && fileDirKeep.readText() == "must-not-be-deleted\n",
            "Cleaner must never recursively delete existing directory at outputs.file(...) path"
        )
        assertFalse(dirStale.exists())
        assertFalse(dirsStaleA.exists())
        assertFalse(dirsStaleB.exists())
        assertEquals("fresh-normal\n", normalStale.readText())
    }

    // -------------------------------------------------------------------------
    // M-GBN-02: forceTaskOrder / swapTaskPair with an unscheduled endpoint
    //           (e.g. :unused,:solo) must report taskOrderEnforced=false (or
    //           fail in strict mode) instead of pulling :unused into closure.
    // -------------------------------------------------------------------------

    @Test
    fun `M-GBN-02 forceTaskOrder and swapTaskPair with unscheduled endpoint never report taskOrderEnforced=true`(
        @TempDir tempDir: File
    ) {
        // 1. Unit check: RewindTaskOrderService catches unscheduled forceTaskOrder endpoint
        val unitDir = File(tempDir, "unit-mgbn02").apply { mkdirs() }
        val unitProj = ProjectBuilder.builder().withProjectDir(unitDir).build()
        val unitOut = File(unitDir, "build/reports/rewind/task-order.txt")
        val unitProvider = unitProj.gradle.sharedServices.registerIfAbsent(
            "mgbn02Unit",
            RewindTaskOrderService::class.java
        ) {
            parameters.outputFile.set(unitOut)
            parameters.projectDirPath.set(unitDir.absolutePath)
            parameters.forceTaskOrder.set(":unused,:solo")
            parameters.strictOrdering.set(true)
        }
        val unitSvc = unitProvider.get()
        unitSvc.registerPlannedTasks(listOf(":solo"))
        assertFalse(unitSvc.isOrderEnforced())
        assertFalse(unitSvc.awaitTurn(":solo"))
        assertThrows(GradleException::class.java) {
            unitSvc.validatePreExecution()
        }
        unitSvc.close()
        assertTrue(headersOf(unitOut).contains("# rewind taskOrderEnforced=false"), unitOut.readText())

        // 2. Unit check: RewindIsolatedOrderGateService in IP-like empty-plan mode detects unexecuted endpoint
        val isoUnitDir = File(tempDir, "iso-unit-mgbn02").apply { mkdirs() }
        val isoProj = ProjectBuilder.builder().withProjectDir(isoUnitDir).build()
        val isoOut = File(isoUnitDir, "build/reports/rewind/task-order.txt")
        val isoSvc = RewindIsolatedOrderGateService.registerService(
            project = isoProj,
            outputFile = isoOut,
            forceTaskOrder = ":solo,:unused",
            strictOrdering = false
        ).get()
        assertTrue(isoSvc.awaitTurn(":solo"))
        isoSvc.markCompleted(":solo")
        isoSvc.close()
        assertTrue(headersOf(isoOut).contains("# rewind taskOrderEnforced=false"), isoOut.readText())

        // 3. End-to-end Gradle TestKit across normal Level 2, isolatedOrderGate, and isolated-projects
        val e2eDir = File(tempDir, "e2e-mgbn02").apply { mkdirs() }
        File(e2eDir, "settings.gradle.kts").writeText("rootProject.name = \"mgbn02-unscheduled\"\n")
        File(e2eDir, "build.gradle.kts").writeText(
            """
            plugins { id("dev.rewind.jvm") }
            tasks.register("solo") {
                doLast { println("RAN :solo") }
            }
            tasks.register("unused") {
                println("UNUSED_REALIZED=true")
                throw GradleException("Must not realize unscheduled :unused")
            }
            """.trimIndent() + "\n"
        )
        val orderReport = File(e2eDir, "build/reports/rewind/task-order.txt")

        // Non-strict forceTaskOrder (:unused,:solo and :solo,:unused) and swapTaskPair (:unused,:solo)
        for (prop in listOf(
            "-Prewind.forceTaskOrder=:unused,:solo",
            "-Prewind.forceTaskOrder=:solo,:unused",
            "-Prewind.swapTaskPair=:unused,:solo"
        )) {
            val res = GradleRunner.create()
                .withProjectDir(e2eDir)
                .withPluginClasspath()
                .withArguments(":solo", prop)
                .build()
            assertFalse(res.output.contains("UNUSED_REALIZED=true"), "Unscheduled :unused must not be realized ($prop):\n${res.output}")
            assertTrue(res.output.contains("RAN :solo"), res.output)
            assertTrue(
                headersOf(orderReport).contains("# rewind taskOrderEnforced=false"),
                "Expected taskOrderEnforced=false for $prop:\n${orderReport.readText()}"
            )
        }

        // Strict forceTaskOrder -> fails before :solo runs and writes taskOrderEnforced=false
        val strictFail = GradleRunner.create()
            .withProjectDir(e2eDir)
            .withPluginClasspath()
            .withArguments(":solo", "-Prewind.forceTaskOrder=:unused,:solo", "-Prewind.strictTaskOrder=true")
            .buildAndFail()
        assertFalse(strictFail.output.contains("RAN :solo"), strictFail.output)
        assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=false"), orderReport.readText())

        // Isolated order gate (strict default -> fails; strictTaskOrder=false -> succeeds with taskOrderEnforced=false)
        val isoStrictFail = GradleRunner.create()
            .withProjectDir(e2eDir)
            .withPluginClasspath()
            .withArguments(":solo", "-Prewind.isolatedOrderGate=true", "-Prewind.forceTaskOrder=:unused,:solo")
            .buildAndFail()
        assertFalse(isoStrictFail.output.contains("RAN :solo"), isoStrictFail.output)
        assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=false"), orderReport.readText())

        for (prop in listOf("-Prewind.forceTaskOrder=:unused,:solo", "-Prewind.swapTaskPair=:unused,:solo")) {
            val isoRelaxed = GradleRunner.create()
                .withProjectDir(e2eDir)
                .withPluginClasspath()
                .withArguments(":solo", "-Prewind.isolatedOrderGate=true", prop, "-Prewind.strictTaskOrder=false")
                .build()
            assertTrue(isoRelaxed.output.contains("RAN :solo"), isoRelaxed.output)
            assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=false"), orderReport.readText())
        }

        // Isolated Projects mode with :solo,:unused (where :unused is trailing and never runs)
        val ipRelaxed = GradleRunner.create()
            .withProjectDir(e2eDir)
            .withPluginClasspath()
            .withArguments(
                ":solo",
                "-Dorg.gradle.unsafe.isolated-projects=true",
                "-Prewind.forceTaskOrder=:solo,:unused",
                "-Prewind.strictTaskOrder=false"
            )
            .build()
        assertTrue(ipRelaxed.output.contains("RAN :solo"), ipRelaxed.output)
        assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=false"), orderReport.readText())
    }

    // -------------------------------------------------------------------------
    // M-GBN-03: Strict order-gate validation runs in prerequisite task strictly
    //           before any target task's doFirst (including late doFirst).
    // -------------------------------------------------------------------------

    @Test
    fun `M-GBN-03 strict order validation runs before late-registered doFirst actions in both gates`(
        @TempDir tempDir: File
    ) {
        val projectDir = File(tempDir, "e2e-mgbn03").apply { mkdirs() }
        File(projectDir, "settings.gradle.kts").writeText(
            """
            rootProject.name = "mgbn03-late-dofirst"
            include(":subA", ":subB")
            """.trimIndent() + "\n"
        )
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins { id("dev.rewind.jvm") }
            """.trimIndent() + "\n"
        )
        File(projectDir, "subA").mkdirs()
        File(projectDir, "subA/build.gradle.kts").writeText(
            """
            val lateMarker = layout.buildDirectory.file("late-dofirst-marker.txt")
            val staleOut = layout.buildDirectory.file("stale.txt")
            tasks.register("work") {
                val markerFile = lateMarker.get().asFile
                outputs.file(staleOut)
                doLast {
                    println("RAN :subA:work")
                }
                val lateAction = org.gradle.api.Action<Task> {
                    markerFile.parentFile.mkdirs()
                    markerFile.writeText("late-dofirst-executed\n")
                    println("LATE_DOFIRST_EXECUTED=true")
                }
                project.gradle.taskGraph.whenReady {
                    allTasks.firstOrNull { it.path == ":subA:work" }?.doFirst(lateAction)
                }
            }
            """.trimIndent() + "\n"
        )
        File(projectDir, "subB").mkdirs()
        File(projectDir, "subB/build.gradle.kts").writeText(
            """
            tasks.register("work") {
                doLast { println("RAN :subB:work") }
            }
            """.trimIndent() + "\n"
        )

        val lateMarkerFile = File(projectDir, "subA/build/late-dofirst-marker.txt")
        val staleOutFile = File(projectDir, "subA/build/stale.txt")
        val orderReport = File(projectDir, "build/reports/rewind/task-order.txt")
        val missingCtrl = File(projectDir, "missing-control.json")

        for (useIso in listOf(false, true)) {
            if (lateMarkerFile.exists()) lateMarkerFile.delete()
            staleOutFile.parentFile.mkdirs()
            staleOutFile.writeText("preserve-before-failed-validation\n")

            val failRes = GradleRunner.create()
                .withProjectDir(projectDir)
                .withPluginClasspath()
                .withArguments(
                    buildList {
                        add(":subA:work")
                        add(":subB:work")
                        add("--rerun-tasks")
                        if (useIso) add("-Prewind.isolatedOrderGate=true")
                        add("-Prewind.taskOrderControlFile=${missingCtrl.absolutePath}")
                        add("-Prewind.strictTaskOrder=true")
                        add("-Prewind.cleanStaleOutputs=true")
                    }
                )
                .buildAndFail()

            assertFalse(
                failRes.output.contains("LATE_DOFIRST_EXECUTED=true"),
                "Late doFirst must not run when strict order validation rejects missing control file (iso=$useIso):\n${failRes.output}"
            )
            assertFalse(lateMarkerFile.exists(), "Late doFirst marker must not exist (iso=$useIso)")
            assertFalse(failRes.output.contains("RAN :subA:work"), failRes.output)
            assertTrue(
                staleOutFile.isFile,
                "Order validation must reject missing control file before cleanStaleOutputs wipes outputs (iso=$useIso)"
            )
            assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=false"), orderReport.readText())
        }

        // Configuration Cache reuse: store with valid control file, then delete it and verify CC reuse still
        // rejects before late doFirst runs!
        for (useIso in listOf(false, true)) {
            val ccDir = File(tempDir, "cc-mgbn03-$useIso").apply { mkdirs() }
            projectDir.copyRecursively(ccDir, overwrite = true)
            File(ccDir, ".gradle").deleteRecursively()
            File(ccDir, "subA/build").deleteRecursively()
            val ccMarker = File(ccDir, "subA/build/late-dofirst-marker.txt")
            val ccCtrl = File(ccDir, "ctrl.json").apply {
                writeText("""{"order": [":subB:work", ":subA:work"]}""")
            }
            val ccArgs = buildList {
                add(":subA:work")
                add(":subB:work")
                add("--configuration-cache")
                add("--rerun-tasks")
                add("--max-workers=2")
                if (useIso) add("-Prewind.isolatedOrderGate=true")
                add("-Prewind.taskOrderControlFile=${ccCtrl.absolutePath}")
                add("-Prewind.strictTaskOrder=true")
            }
            val storeRes = GradleRunner.create().withProjectDir(ccDir).withPluginClasspath().withArguments(ccArgs).build()
            assertTrue(storeRes.output.contains("Configuration cache entry stored."), storeRes.output)
            assertTrue(ccMarker.isFile)
            assertEquals(listOf(":subB:work", ":subA:work"), parseTaskOrderPaths(File(ccDir, "build/reports/rewind/task-order.txt")))

            assertTrue(ccCtrl.delete())
            assertTrue(ccMarker.delete())
            val reuseFail = GradleRunner.create().withProjectDir(ccDir).withPluginClasspath().withArguments(ccArgs).buildAndFail()
            assertTrue(reuseFail.output.contains("Reusing configuration cache."), reuseFail.output)
            assertFalse(
                reuseFail.output.contains("LATE_DOFIRST_EXECUTED=true"),
                "Late doFirst ran on CC reuse despite missing control file (iso=$useIso):\n${reuseFail.output}"
            )
            assertFalse(ccMarker.exists(), "Late doFirst marker must not exist on CC reuse (iso=$useIso)")
            assertTrue(
                headersOf(File(ccDir, "build/reports/rewind/task-order.txt")).contains("# rewind taskOrderEnforced=false")
            )
        }
    }

    // -------------------------------------------------------------------------
    // M-GBN-04: Builds with >200 orderable tasks retain complete topological
    //           order using O(N) adjacent mustRunAfter edges and pass strict mode.
    // -------------------------------------------------------------------------

    @Test
    fun `M-GBN-04 builds with over 200 orderable tasks retain complete seeded order with adjacent mustRunAfter edges`(
        @TempDir tempDir: File
    ) {
        // 1. Unit check: synthesizeSafeMustRunAfterPairs emits O(N) adjacent edges for >200 tasks
        val count = 250
        val order250 = (0 until count).map { ":task$it" }
        val preds250 = HashMap<String, Set<String>>(count).apply {
            for (t in order250) put(t, emptySet())
            put(":task1", setOf(":task0")) // direct edge already present -> skipped
        }
        val emitted = mutableListOf<Pair<String, String>>()
        RewindTaskOrderService.synthesizeSafeMustRunAfterPairs(
            orderedPaths = order250,
            basePredecessors = preds250
        ) { prev, next ->
            emitted.add(prev to next)
        }
        assertEquals(count - 2, emitted.size, "Expected adjacent O(N) edges minus 1 already-present edge, got ${emitted.size}")
        assertFalse((":task0" to ":task1") in emitted)
        assertTrue((":task1" to ":task2") in emitted)
        assertTrue((":task248" to ":task249") in emitted)

        // 2. End-to-end Gradle TestKit with 215 orderable tasks (including non-requested helper tasks via dependsOn)
        val e2eDir = File(tempDir, "e2e-mgbn04").apply { mkdirs() }
        File(e2eDir, "settings.gradle.kts").writeText("rootProject.name = \"mgbn04-over200\"\n")
        File(e2eDir, "build.gradle.kts").writeText(
            """
            plugins { id("dev.rewind.jvm") }

            val helpers = (0 until 15).map { idx ->
                tasks.register("helper" + idx) {
                    doLast { }
                }
            }
            val workers = (0 until 205).map { idx ->
                tasks.register("worker" + idx) {
                    if (idx < helpers.size) {
                        dependsOn(helpers[idx])
                    }
                    doLast { }
                }
            }
            tasks.register("hub") {
                dependsOn(workers)
                doLast { println("RAN_HUB") }
            }
            """.trimIndent() + "\n"
        )
        val expectedTasks = (0 until 15).map { ":helper$it" } + (0 until 205).map { ":worker$it" } + ":hub"
        val expectedPreds = HashMap<String, Set<String>>().apply {
            for (i in 0 until 15) put(":worker$i", setOf(":helper$i"))
            put(":hub", (0 until 205).mapTo(HashSet()) { ":worker$it" })
        }
        val seed1 = 17L
        val expectedOrder1 = RewindIsolatedOrderGateService.computeSeededOrder(seed1, expectedTasks, expectedPreds)
        val seed2 = (18L..500L).first {
            RewindIsolatedOrderGateService.computeSeededOrder(it, expectedTasks, expectedPreds) != expectedOrder1
        }
        val expectedOrder2 = RewindIsolatedOrderGateService.computeSeededOrder(seed2, expectedTasks, expectedPreds)

        val orderReport = File(e2eDir, "build/reports/rewind/task-order.txt")
        val res1 = GradleRunner.create()
            .withProjectDir(e2eDir)
            .withPluginClasspath()
            .withArguments("hub", "-Prewind.taskOrderSeed=$seed1", "-Prewind.strictTaskOrder=true", "--max-workers=4")
            .build()
        assertTrue(res1.output.contains("RAN_HUB"), res1.output)
        assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=true"), orderReport.readText())
        val actual1 = parseTaskOrderPaths(orderReport)
        assertEquals(221, actual1.size, "Expected all 221 orderable tasks retained: ${actual1.size}")
        assertEquals(expectedOrder1, actual1, "Executed order must match complete seeded topological order")

        val res2 = GradleRunner.create()
            .withProjectDir(e2eDir)
            .withPluginClasspath()
            .withArguments("hub", "-Prewind.taskOrderSeed=$seed2", "-Prewind.strictTaskOrder=true", "--max-workers=4")
            .build()
        assertTrue(res2.output.contains("RAN_HUB"), res2.output)
        assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=true"), orderReport.readText())
        assertEquals(expectedOrder2, parseTaskOrderPaths(orderReport))
    }

    // -------------------------------------------------------------------------
    // M-GBN-05: Relative -Prewind.taskOrderControlFile resolves against
    //           rootDirFile in isolated gate (and non-isolated gate).
    // -------------------------------------------------------------------------

    @Test
    fun `M-GBN-05 relative taskOrderControlFile resolves against rootDirFile across CC and subprojects`(
        @TempDir tempDir: File
    ) {
        // 1. Unit check: registerService resolves relative controlFile against rootDirFile even on subproject
        val unitRoot = File(tempDir, "unit-root").apply { mkdirs() }
        val unitSub = File(unitRoot, "sub").apply { mkdirs() }
        val rootProj = ProjectBuilder.builder().withProjectDir(unitRoot).build()
        val subProj = ProjectBuilder.builder().withName("sub").withParent(rootProj).withProjectDir(unitSub).build()
        val expectedCtrl = File(unitRoot, "configs/valid.json").apply {
            parentFile.mkdirs()
            writeText("""{"order": [":sub:work"]}""")
        }
        val svc = RewindIsolatedOrderGateService.registerService(
            project = subProj,
            controlFile = File("configs/valid.json")
        ).get()
        assertEquals(expectedCtrl.canonicalFile, svc.parameters.controlFile.get().asFile.canonicalFile)
        assertEquals(expectedCtrl.absolutePath, svc.parameters.controlFilePath.get())

        // 2. End-to-end Gradle TestKit with relative valid.json & configs/valid.json
        val e2eDir = File(tempDir, "e2e-mgbn05").apply { mkdirs() }
        File(e2eDir, "settings.gradle.kts").writeText(
            """
            rootProject.name = "mgbn05-rel-ctrl"
            include(":subA", ":subB")
            """.trimIndent() + "\n"
        )
        File(e2eDir, "build.gradle.kts").writeText("""plugins { id("dev.rewind.jvm") }""")
        for (sub in listOf("subA", "subB")) {
            File(e2eDir, sub).mkdirs()
            File(e2eDir, "$sub/build.gradle.kts").writeText(
                """
                plugins { id("dev.rewind.jvm") }
                tasks.register("work") {
                    doLast { println("RAN :$sub:work") }
                }
                """.trimIndent() + "\n"
            )
        }
        File(e2eDir, "valid.json").writeText("""{"order": [":subB:work", ":subA:work"]}""")
        File(e2eDir, "configs/nested.json").apply {
            parentFile.mkdirs()
            writeText("""{"order": [":subA:work", ":subB:work"]}""")
        }
        val orderReport = File(e2eDir, "build/reports/rewind/task-order.txt")

        // Isolated gate + CC store + CC reuse with relative valid.json
        val isoArgs = listOf(
            ":subA:work", ":subB:work",
            "--configuration-cache",
            "--parallel",
            "--rerun-tasks",
            "--max-workers=2",
            "-Prewind.isolatedOrderGate=true",
            "-Prewind.taskOrderControlFile=valid.json",
            "-Prewind.strictTaskOrder=true"
        )
        val isoStore = GradleRunner.create().withProjectDir(e2eDir).withPluginClasspath().withArguments(isoArgs).build()
        assertEquals(listOf(":subB:work", ":subA:work"), parseTaskOrderPaths(orderReport), isoStore.output)
        assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=true"), orderReport.readText())

        val isoReuse = GradleRunner.create().withProjectDir(e2eDir).withPluginClasspath().withArguments(isoArgs).build()
        assertTrue(isoReuse.output.contains("Reusing configuration cache."), isoReuse.output)
        assertEquals(listOf(":subB:work", ":subA:work"), parseTaskOrderPaths(orderReport), isoReuse.output)
        assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=true"), orderReport.readText())

        // Isolated Projects mode with relative nested path configs/nested.json
        val ipRes = GradleRunner.create()
            .withProjectDir(e2eDir)
            .withPluginClasspath()
            .withArguments(
                ":subA:work", ":subB:work",
                "--parallel",
                "--max-workers=2",
                "-Dorg.gradle.unsafe.isolated-projects=true",
                "-Prewind.taskOrderControlFile=configs/nested.json",
                "-Prewind.strictTaskOrder=true"
            )
            .build()
        assertEquals(listOf(":subA:work", ":subB:work"), parseTaskOrderPaths(orderReport), ipRes.output)
        assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=true"), orderReport.readText())

        // Non-isolated mode with relative valid.json
        val nonIsoRes = GradleRunner.create()
            .withProjectDir(e2eDir)
            .withPluginClasspath()
            .withArguments(
                ":subA:work", ":subB:work",
                "--parallel",
                "--max-workers=2",
                "-Prewind.taskOrderControlFile=valid.json",
                "-Prewind.strictTaskOrder=true"
            )
            .build()
        assertEquals(listOf(":subB:work", ":subA:work"), parseTaskOrderPaths(orderReport), nonIsoRes.output)
        assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=true"), orderReport.readText())
    }

    // -------------------------------------------------------------------------
    // M-GBN-06: RewindCheckTask explicitly passes --keep-passing 0 when
    //           keepPassing=false (since CLI defaults to 1).
    // -------------------------------------------------------------------------

    @Test
    fun `M-GBN-06 rewindCheck explicitly passes --keep-passing 0 when keepPassing is false and 1 when true`(
        @TempDir projectDir: File
    ) {
        val argsFile = File(projectDir, "captured-args.txt")
        val fakeRewindBin = File(projectDir, "fake-rewindjvm.sh").apply {
            writeText(
                """
                #!/usr/bin/env sh
                if [ "${'$'}1" = "--version" ]; then echo "rewindjvm fake"; exit 0; fi
                printf '%s\n' "$@" > "${argsFile.absolutePath}"
                echo '{"status":"pass"}'
                """.trimIndent() + "\n"
            )
            setExecutable(true)
        }
        File(projectDir, "src/test/java/sample/SampleTest.java").apply {
            parentFile.mkdirs()
            writeText("package sample; public class SampleTest { public void ok() {} }\n")
        }
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"mgbn06-keep-passing\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }
            """.trimIndent() + "\n"
        )

        fun assertKeepPassingArg(expectedValue: String, vararg extraArgs: String) {
            argsFile.delete()
            val res = GradleRunner.create()
                .withProjectDir(projectDir)
                .withPluginClasspath()
                .withArguments(
                    listOf("rewindCheck", "--rerun-tasks", "-Prewind.rewindBinary=${fakeRewindBin.absolutePath}") + extraArgs
                )
                .build()
            assertEquals(TaskOutcome.SUCCESS, res.task(":rewindCheck")?.outcome, res.output)
            val argv = argsFile.readLines()
            val idx = argv.indexOf("--keep-passing")
            assertTrue(idx >= 0 && idx + 1 < argv.size, "Expected --keep-passing in $argv")
            assertEquals(expectedValue, argv[idx + 1], "Unexpected --keep-passing value in $argv")
        }

        // Default keepPassing=false -> must explicitly pass --keep-passing 0
        assertKeepPassingArg("0")
        // Explicit keepPassing=false -> --keep-passing 0
        assertKeepPassingArg("0", "-Prewind.keepPassing=false")
        // Explicit keepPassing=true -> --keep-passing 1
        assertKeepPassingArg("1", "-Prewind.keepPassing=true")
    }
}
