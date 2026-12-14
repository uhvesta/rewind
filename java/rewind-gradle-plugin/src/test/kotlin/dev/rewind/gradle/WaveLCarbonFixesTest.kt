package dev.rewind.gradle

import org.gradle.api.GradleException
import org.gradle.testfixtures.ProjectBuilder
import org.gradle.testkit.runner.GradleRunner
import org.gradle.testkit.runner.TaskOutcome
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNotEquals
import org.junit.jupiter.api.Assertions.assertNotNull
import org.junit.jupiter.api.Assertions.assertThrows
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Assumptions.assumeTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import java.io.ByteArrayInputStream
import java.io.File
import java.io.InputStream
import java.io.OutputStream
import java.nio.charset.StandardCharsets
import java.nio.file.Files
import java.nio.file.attribute.PosixFilePermission
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference

class WaveLCarbonFixesTest {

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
    // L-GBN-01: Empty predecessor sets in plannedPredecessorsJson must be
    //           preserved across Configuration Cache reuse and the ordering
    //           branch must depend on plannedTasks.isNotEmpty(), not edges.
    // -------------------------------------------------------------------------

    @Test
    fun `L-GBN-01 independent task graph preserves all tasks under partial explicit order across CC reuse`(
        @TempDir tempDir: File
    ) {
        // 1. Unit check: RewindTaskOrderService & RewindIsolatedOrderGateService hydrated from CC params
        //    with independent tasks (empty predecessor lists in JSON AND without edges).
        val unitCtrl = File(tempDir, "unit-ctrl.json").apply {
            writeText("""{"seed": 17, "order": [":subC:work", ":subA:work"]}""")
        }
        val emptyPredsJson = """{":subA:work": [], ":subB:work": [], ":subC:work": []}"""
        val plannedList = listOf(":subA:work", ":subB:work", ":subC:work")

        val unitDir1 = File(tempDir, "unit-noniso").apply { mkdirs() }
        val proj1 = ProjectBuilder.builder().withProjectDir(unitDir1).build()
        val out1 = File(unitDir1, "build/reports/rewind/task-order.txt")
        val svcNonIso = proj1.gradle.sharedServices.registerIfAbsent(
            "lgbn01NonIso",
            RewindTaskOrderService::class.java
        ) {
            parameters.outputFile.set(out1)
            parameters.projectDirPath.set(tempDir.absolutePath)
            parameters.controlFilePath.set(unitCtrl.absolutePath)
            parameters.controlFileExplicit.set(true)
            parameters.taskOrderControlRequested.set(true)
            parameters.plannedTaskPaths.set(plannedList)
            parameters.plannedPredecessorsJson.set(emptyPredsJson)
            parameters.controlTimeoutMs.set(5_000L)
        }.get()
        // Wait: :subB:work must NOT be dropped; verify all three tasks are ordered and tracked
        assertTrue(svcNonIso.awaitTurn(":subC:work"))
        svcNonIso.markTaskFinished(":subC:work")
        assertTrue(svcNonIso.awaitTurn(":subA:work"))
        svcNonIso.markTaskFinished(":subA:work")
        assertTrue(svcNonIso.awaitTurn(":subB:work"))
        svcNonIso.markTaskFinished(":subB:work")
        svcNonIso.close()
        assertTrue(svcNonIso.isOrderEnforced())
        val activeHeaderNonIso = headersOf(out1).firstOrNull { it.startsWith("# rewind activeTaskOrder=") }
        assertNotNull(activeHeaderNonIso, out1.readText())
        val activeTasksNonIso = activeHeaderNonIso!!.removePrefix("# rewind activeTaskOrder=").split(",")
        assertEquals(plannedList.toSet(), activeTasksNonIso.toSet(), out1.readText())
        assertTrue(activeTasksNonIso.indexOf(":subC:work") < activeTasksNonIso.indexOf(":subA:work"))

        // Also verify when plannedPredecessorsJson is completely omitted (plannedTasks.isNotEmpty() still used)
        val unitDir2 = File(tempDir, "unit-iso-no-preds").apply { mkdirs() }
        val proj2 = ProjectBuilder.builder().withProjectDir(unitDir2).build()
        val out2 = File(unitDir2, "build/reports/rewind/task-order.txt")
        val svcIso = RewindIsolatedOrderGateService.registerService(
            project = proj2,
            controlFile = unitCtrl,
            outputFile = out2,
            plannedTaskPaths = proj2.providers.provider { plannedList },
            plannedPredecessorsJson = proj2.providers.provider { emptyPredsJson },
            taskOrderControlRequested = true
        ).get()
        val effectiveIso = svcIso.effectiveOrderedTasks()
        assertEquals(plannedList.toSet(), effectiveIso.toSet(), "Expected :subB:work preserved: $effectiveIso")
        assertTrue(effectiveIso.indexOf(":subC:work") < effectiveIso.indexOf(":subA:work"))

        val unitDir3 = File(tempDir, "unit-iso-empty-json").apply { mkdirs() }
        val proj3 = ProjectBuilder.builder().withProjectDir(unitDir3).build()
        val svcIsoNoJson = RewindIsolatedOrderGateService.registerService(
            project = proj3,
            controlFile = unitCtrl,
            outputFile = File(unitDir3, "build/reports/rewind/task-order.txt"),
            plannedTaskPaths = proj3.providers.provider { plannedList },
            taskOrderControlRequested = true
        ).get()
        val effectiveNoJson = svcIsoNoJson.effectiveOrderedTasks()
        assertEquals(plannedList.toSet(), effectiveNoJson.toSet(), "Must base branch on plannedTasks.isNotEmpty(): $effectiveNoJson")
        assertTrue(effectiveNoJson.indexOf(":subC:work") < effectiveNoJson.indexOf(":subA:work"))

        // 2. End-to-end Gradle TestKit: independent tasks across subprojects + partial control list
        //    under --configuration-cache for BOTH non-isolated and isolatedOrderGate.
        val e2eDir = File(tempDir, "e2e-lgbn01").apply { mkdirs() }
        File(e2eDir, "settings.gradle.kts").writeText(
            """
            rootProject.name = "lgbn01-independent"
            include(":subA", ":subB", ":subC")
            """.trimIndent() + "\n"
        )
        File(e2eDir, "build.gradle.kts").writeText("""plugins { id("dev.rewind.jvm") }""")
        for (sub in listOf("subA", "subB", "subC")) {
            File(e2eDir, sub).mkdirs()
            File(e2eDir, "$sub/build.gradle.kts").writeText(
                """
                tasks.register("work") {
                    doLast { println("RAN :$sub:work") }
                }
                """.trimIndent() + "\n"
            )
        }
        val ctrlFile = File(e2eDir, RewindTaskOrderService.ACTIVE_TASK_ORDER_JSON_REL).apply {
            parentFile.mkdirs()
            writeText("""{"seed": 23, "order": [":subC:work", ":subA:work"]}""")
        }
        val orderReport = File(e2eDir, "build/reports/rewind/task-order.txt")

        for (useIso in listOf(false, true)) {
            ctrlFile.writeText("""{"seed": 23, "order": [":subC:work", ":subA:work"]}""")
            val baseArgs = buildList {
                add(":subA:work")
                add(":subB:work")
                add(":subC:work")
                add("--configuration-cache")
                add("--parallel")
                add("--rerun-tasks")
                add("--max-workers=3")
                if (useIso) add("-Prewind.isolatedOrderGate=true")
                add("-Prewind.taskOrderControl=true")
                add("-Prewind.strictTaskOrder=true")
            }

            val storeRun = GradleRunner.create().withProjectDir(e2eDir).withPluginClasspath().withArguments(baseArgs).build()
            val run1Order = parseTaskOrderPaths(orderReport)
            assertEquals(plannedList.toSet(), run1Order.toSet(), "iso=$useIso\n${storeRun.output}")
            assertTrue(run1Order.indexOf(":subC:work") < run1Order.indexOf(":subA:work"))
            assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=true"), orderReport.readText())

            // Run 2 reuses CC with same control -> must produce IDENTICAL complete order (including :subB:work)
            val reuseSame = GradleRunner.create().withProjectDir(e2eDir).withPluginClasspath().withArguments(baseArgs).build()
            assertTrue(reuseSame.output.contains("Reusing configuration cache."), "iso=$useIso\n${reuseSame.output}")
            val run2Order = parseTaskOrderPaths(orderReport)
            assertEquals(run1Order, run2Order, "CC reuse must not drop :subB:work or diverge (iso=$useIso):\n${orderReport.readText()}")
            assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=true"), orderReport.readText())

            // Run 3 reuses CC with swapped partial explicit order -> still retains :subB:work
            ctrlFile.writeText("""{"seed": 23, "order": [":subA:work", ":subC:work"]}""")
            val reuseFlipped = GradleRunner.create().withProjectDir(e2eDir).withPluginClasspath().withArguments(baseArgs).build()
            assertTrue(reuseFlipped.output.contains("Reusing configuration cache."), reuseFlipped.output)
            val run3Order = parseTaskOrderPaths(orderReport)
            assertEquals(plannedList.toSet(), run3Order.toSet(), orderReport.readText())
            assertTrue(run3Order.indexOf(":subA:work") < run3Order.indexOf(":subC:work"), "$run3Order")
            assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=true"), orderReport.readText())
        }
    }

    // -------------------------------------------------------------------------
    // L-GBN-02: >20-project builds traverse cross-project dependsOn/finalizedBy
    //           lazily, attach execution-time gates lazily across eligible
    //           projects, and validate plannedOrder against scheduled tasks.
    // -------------------------------------------------------------------------

    @Test
    fun `L-GBN-02 over-20-project builds include cross-project dependsOn and finalizedBy lazily and validate planned order`(
        @TempDir tempDir: File
    ) {
        // 1. Unit check: RewindTaskOrderService rejects incomplete plannedTaskOrder against scheduled orderable targets
        val unitDir = File(tempDir, "unit-incomplete-plan").apply { mkdirs() }
        val unitProj = ProjectBuilder.builder().withProjectDir(unitDir).build()
        val unitOut = File(unitDir, "build/reports/rewind/task-order.txt")
        val unitProvider = unitProj.gradle.sharedServices.registerIfAbsent(
            "lgbn02IncompletePlan",
            RewindTaskOrderService::class.java
        ) {
            parameters.outputFile.set(unitOut)
            parameters.seed.set(7L)
            parameters.plannedTaskPaths.set(listOf(":sub0:consume", ":sub22:produce"))
            parameters.expectedOrderableTargetPaths.set(listOf(":sub0:consume", ":sub22:produce"))
            parameters.expectedOrderableTargetsPopulated.set(true)
            parameters.plannedTaskOrder.set(listOf(":sub0:consume"))
            parameters.plannedOrderComputed.set(true)
            parameters.strictOrdering.set(true)
        }
        val unitTask = unitProj.tasks.register("consume").get()
        assertThrows(GradleException::class.java) {
            RewindTaskOrderGateAction(unitProvider, ":sub0:consume").execute(unitTask)
        }
        val unitSvc = unitProvider.get()
        assertFalse(unitSvc.isOrderEnforced())
        unitSvc.close()
        assertTrue(headersOf(unitOut).contains("# rewind taskOrderEnforced=false"), unitOut.readText())
        assertTrue(
            headersOf(unitOut).contains("# rewind seedOrderNotEnforced=incomplete_planned_task_order"),
            unitOut.readText()
        )
        assertTrue(
            headersOf(unitOut).any { it.startsWith("# rewind orderViolation=plannedOrder:") && it.contains(":sub22:produce") },
            unitOut.readText()
        )

        // 2. End-to-end Gradle TestKit: 23 subprojects (:sub0..:sub22), NO ProjectDependency edges.
        //    :sub0:consume dependsOn :sub21:stepA and :sub22:stepB, and is finalizedBy :sub20:afterAll.
        //    Unrelated subprojects have throwing lazy tasks that must never be realized.
        val e2eDir = File(tempDir, "e2e-lgbn02").apply { mkdirs() }
        val subs = (0..22).map { "sub$it" }
        File(e2eDir, "settings.gradle.kts").writeText(
            "rootProject.name = \"lgbn02-mono\"\ninclude(${subs.joinToString(", ") { "\"$it\"" }})\n"
        )
        File(e2eDir, "build.gradle.kts").writeText("""plugins { id("dev.rewind.jvm") }""")
        for (sub in subs) {
            File(e2eDir, sub).mkdirs()
            val body = when (sub) {
                "sub0" -> """
                    tasks.register("consume") {
                        dependsOn(":sub21:stepA", ":sub22:stepB")
                        finalizedBy(":sub20:afterAll")
                        doLast { println("RAN :sub0:consume") }
                    }
                    tasks.register("work") {
                        doLast { println("RAN :sub0:work") }
                    }
                """.trimIndent()
                "sub20" -> """
                    tasks.register("afterAll") {
                        doLast { println("RAN :sub20:afterAll") }
                    }
                """.trimIndent()
                "sub21" -> """
                    tasks.register("stepA") {
                        doLast { println("RAN :sub21:stepA") }
                    }
                """.trimIndent()
                "sub22" -> """
                    tasks.register("stepB") {
                        doLast { println("RAN :sub22:stepB") }
                    }
                    tasks.register("work") {
                        doLast { println("RAN :sub22:work") }
                    }
                """.trimIndent()
                else -> """
                    tasks.register("unrelatedBrokenTask") {
                        throw GradleException("Must not realize unrelated task in $sub")
                    }
                """.trimIndent()
            }
            File(e2eDir, "$sub/build.gradle.kts").writeText(body + "\n")
        }

        val orderReport = File(e2eDir, "build/reports/rewind/task-order.txt")
        val targetSet = setOf(":sub21:stepA", ":sub22:stepB", ":sub0:consume", ":sub20:afterAll")
        val seedFirstA = (1L..500L).first { seed ->
            java.lang.Long.compareUnsigned(
                RewindIsolatedOrderGateService.computeSeededPriority(seed, ":sub21:stepA"),
                RewindIsolatedOrderGateService.computeSeededPriority(seed, ":sub22:stepB")
            ) < 0
        }
        val seedFirstB = (1L..500L).first { seed ->
            java.lang.Long.compareUnsigned(
                RewindIsolatedOrderGateService.computeSeededPriority(seed, ":sub22:stepB"),
                RewindIsolatedOrderGateService.computeSeededPriority(seed, ":sub21:stepA")
            ) < 0
        }

        val runA = GradleRunner.create()
            .withProjectDir(e2eDir)
            .withPluginClasspath()
            .withArguments(":sub0:consume", "-Prewind.taskOrderSeed=$seedFirstA", "--max-workers=2")
            .build()
        val executedA = parseTaskOrderPaths(orderReport)
        assertEquals(targetSet, executedA.toSet(), runA.output)
        assertTrue(executedA.indexOf(":sub21:stepA") < executedA.indexOf(":sub22:stepB"), "$executedA")
        assertTrue(executedA.indexOf(":sub22:stepB") < executedA.indexOf(":sub0:consume"), "$executedA")
        assertTrue(executedA.indexOf(":sub0:consume") < executedA.indexOf(":sub20:afterAll"), "$executedA")
        assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=true"), orderReport.readText())
        val seededHeaderA = headersOf(orderReport).first { it.startsWith("# rewind seededTaskOrder=") }
            .removePrefix("# rewind seededTaskOrder=").split(",").toSet()
        assertEquals(targetSet, seededHeaderA, orderReport.readText())

        val runB = GradleRunner.create()
            .withProjectDir(e2eDir)
            .withPluginClasspath()
            .withArguments(":sub0:consume", "-Prewind.taskOrderSeed=$seedFirstB", "--max-workers=2")
            .build()
        val executedB = parseTaskOrderPaths(orderReport)
        assertEquals(targetSet, executedB.toSet(), runB.output)
        assertTrue(executedB.indexOf(":sub22:stepB") < executedB.indexOf(":sub21:stepA"), "$executedB")
        assertTrue(executedB.indexOf(":sub21:stepA") < executedB.indexOf(":sub0:consume"), "$executedB")
        assertTrue(executedB.indexOf(":sub0:consume") < executedB.indexOf(":sub20:afterAll"), "$executedB")
        assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=true"), orderReport.readText())

        // 3. IsolatedOrderGate applied only to rootProject lazily gates independent tasks in >20 projects
        //    under Configuration Cache without realizing unrelatedBrokenTask.
        val isoControl = File(e2eDir, ".rewind/active-task-order.json").apply {
            parentFile.mkdirs()
            writeText("""{"order": [":sub22:work", ":sub0:work"]}""")
        }
        val isoArgs = listOf(
            ":sub0:work", ":sub22:work",
            "--configuration-cache",
            "--parallel",
            "--max-workers=2",
            "-Prewind.isolatedOrderGate=true",
            "-Prewind.taskOrderControl=true",
            "-Prewind.strictTaskOrder=true"
        )
        val isoRun1 = GradleRunner.create().withProjectDir(e2eDir).withPluginClasspath().withArguments(isoArgs).build()
        assertEquals(listOf(":sub22:work", ":sub0:work"), parseTaskOrderPaths(orderReport), isoRun1.output)
        assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=true"), orderReport.readText())

        isoControl.writeText("""{"order": [":sub0:work", ":sub22:work"]}""")
        val isoRun2 = GradleRunner.create().withProjectDir(e2eDir).withPluginClasspath().withArguments(isoArgs).build()
        assertTrue(isoRun2.output.contains("Reusing configuration cache."), isoRun2.output)
        assertEquals(listOf(":sub0:work", ":sub22:work"), parseTaskOrderPaths(orderReport), isoRun2.output)
        assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=true"), orderReport.readText())
    }

    // -------------------------------------------------------------------------
    // L-GBN-03: Cleanup runs in dedicated prerequisite task before ANY
    //           participating task's actions (including late-registered doFirst),
    //           preserving execution-time --rerun-tasks checking & safeguards.
    // -------------------------------------------------------------------------

    @Test
    fun `L-GBN-03 prerequisite clean task runs before late-registered doFirst actions while preserving rerun-tasks checks`(
        @TempDir projectDir: File
    ) {
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"lgbn03-late-dofirst\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins { id("dev.rewind.jvm") }

            val producerOut = layout.buildDirectory.file("gen/producer-out.txt")
            val staleOtherOut = layout.buildDirectory.file("gen/other-stale.txt")
            val inputMarker = layout.projectDirectory.file("in.txt")

            val producer = tasks.register("producer") {
                val outProp = producerOut
                inputs.file(inputMarker)
                outputs.file(outProp)
                doLast {
                    val f = outProp.get().asFile
                    println("PRODUCER_DOLAST_EXISTS=" + f.isFile)
                    if (!f.isFile) {
                        throw GradleException("Late doFirst output was wiped by cleaner!")
                    }
                    f.appendText("dolast-ok\n")
                }
            }

            tasks.register("other") {
                val outProp = staleOtherOut
                inputs.file(inputMarker)
                outputs.file(outProp)
                doLast {
                    val f = outProp.get().asFile
                    println("OTHER_STALE_PRE_EXISTS=" + f.isFile)
                    f.parentFile.mkdirs()
                    f.writeText("fresh-other\n")
                }
            }

            // Late-registered doFirst added in taskGraph.whenReady (runs after plugin projectsEvaluated).
            class LateDoFirstAction(private val targetFile: java.io.File) : org.gradle.api.Action<Task> {
                override fun execute(task: Task) {
                    targetFile.parentFile.mkdirs()
                    targetFile.writeText("generated-in-late-dofirst\n")
                    println("PRODUCER_LATE_DOFIRST_WROTE=true")
                }
            }
            val lateOutFile = producerOut.get().asFile
            val lateAction = LateDoFirstAction(lateOutFile)
            gradle.taskGraph.whenReady {
                allTasks.firstOrNull { it.path == ":producer" }?.doFirst(lateAction)
            }
            """.trimIndent() + "\n"
        )
        File(projectDir, "in.txt").writeText("v1\n")
        val producerFile = File(projectDir, "build/gen/producer-out.txt")
        val otherStaleFile = File(projectDir, "build/gen/other-stale.txt")
        val orderReport = File(projectDir, "build/reports/rewind/task-order.txt")

        for (useIso in listOf(false, true)) {
            producerFile.parentFile.mkdirs()
            producerFile.writeText("old-stale-producer\n")
            otherStaleFile.writeText("old-stale-other\n")

            val rerunArgs = buildList {
                add("producer")
                add("other")
                add("--configuration-cache")
                add("--rerun-tasks")
                add("--max-workers=2")
                if (useIso) add("-Prewind.isolatedOrderGate=true")
                add("-Prewind.preserveCache=true")
                add("-Prewind.taskOrderSeed=5")
                add("-Prewind.cleanStaleOutputs=true")
            }
            val resRerun = GradleRunner.create().withProjectDir(projectDir).withPluginClasspath().withArguments(rerunArgs).build()
            assertTrue(resRerun.output.contains("PRODUCER_LATE_DOFIRST_WROTE=true"), resRerun.output)
            assertTrue(resRerun.output.contains("PRODUCER_DOLAST_EXISTS=true"), resRerun.output)
            assertTrue(resRerun.output.contains("OTHER_STALE_PRE_EXISTS=false"), resRerun.output)
            assertTrue(producerFile.isFile)
            assertTrue(producerFile.readText().contains("generated-in-late-dofirst"))
            assertTrue(producerFile.readText().contains("dolast-ok"))
            assertFalse(
                parseTaskOrderPaths(orderReport).any { it.endsWith(RewindStaleOutputCleaner.CLEAN_TASK_NAME) },
                "Clean helper task must not appear in task-order.txt: ${orderReport.readText()}"
            )
            assertTrue(headersOf(orderReport).contains("# rewind cleanedStaleOutputs=2"), orderReport.readText())

            // Run 2 WITHOUT --rerun-tasks reuses CC: cleanup is skipped at execution time and UP-TO-DATE outputs survive
            val noRerunArgs = rerunArgs.filter { it != "--rerun-tasks" }
            val resNoRerun = GradleRunner.create().withProjectDir(projectDir).withPluginClasspath().withArguments(noRerunArgs).build()
            assertTrue(resNoRerun.output.contains("Reusing configuration cache."), resNoRerun.output)
            assertEquals(TaskOutcome.UP_TO_DATE, resNoRerun.task(":producer")?.outcome, resNoRerun.output)
            assertEquals(TaskOutcome.UP_TO_DATE, resNoRerun.task(":other")?.outcome, resNoRerun.output)
            assertTrue(
                resNoRerun.output.contains("[rewind] cleanStaleOutputs: skipped because --rerun-tasks is not set"),
                resNoRerun.output
            )
            assertTrue(producerFile.isFile)
            assertTrue(otherStaleFile.isFile)

            // Run 3 WITH --rerun-tasks again reuses CC, cleans stale outputs, and preserves late-doFirst fresh output
            otherStaleFile.writeText("stale-before-cc-rerun\n")
            val resCcRerun = GradleRunner.create().withProjectDir(projectDir).withPluginClasspath().withArguments(rerunArgs).build()
            assertTrue(resCcRerun.output.contains("Reusing configuration cache."), resCcRerun.output)
            assertTrue(resCcRerun.output.contains("OTHER_STALE_PRE_EXISTS=false"), resCcRerun.output)
            assertTrue(resCcRerun.output.contains("PRODUCER_DOLAST_EXISTS=true"), resCcRerun.output)
            assertTrue(headersOf(orderReport).contains("# rewind cleanedStaleOutputs=2"), orderReport.readText())
        }
    }

    // -------------------------------------------------------------------------
    // L-GBN-04: Distinguish cleanup failures from ordering failures so
    //           strictCleanStaleOutputs and strictTaskOrder apply strictly to
    //           their own failure category.
    // -------------------------------------------------------------------------

    @Test
    fun `L-GBN-04 strictCleanStaleOutputs and strictTaskOrder apply exclusively to their own failure categories`(
        @TempDir tempDir: File
    ) {
        // 1. Unit: strictCleanStaleOutputs=true + strictTaskOrder=false must NOT throw on pure ordering failure
        val unitDir = File(tempDir, "unit-strict-split").apply { mkdirs() }
        val unitCtrl = File(unitDir, "ctrl.json").apply {
            writeText("""{"order": [":missing", ":target"]}""")
        }
        val unitProj = ProjectBuilder.builder().withProjectDir(unitDir).build()
        val unitOut = File(unitDir, "build/reports/rewind/task-order.txt")
        val unitProvider = unitProj.gradle.sharedServices.registerIfAbsent(
            "lgbn04StrictCleanOnly",
            RewindTaskOrderService::class.java
        ) {
            parameters.outputFile.set(unitOut)
            parameters.projectDirPath.set(unitDir.absolutePath)
            parameters.controlFilePath.set(unitCtrl.absolutePath)
            parameters.controlFileExplicit.set(true)
            parameters.taskOrderControlRequested.set(true)
            parameters.strictOrdering.set(false)
            parameters.strictCleanStaleOutputs.set(true)
            parameters.controlTimeoutMs.set(500L)
        }
        val unitTask = unitProj.tasks.register("target").get()
        // Pure ordering failure (idle-frontier release / missing predecessor) must NOT throw when strictTaskOrder=false
        RewindTaskOrderGateAction(unitProvider, ":target").execute(unitTask)
        val unitSvc = unitProvider.get()
        assertFalse(unitSvc.isOrderEnforced())
        unitSvc.markTaskFinished(":target")
        unitSvc.close()
        assertTrue(headersOf(unitOut).contains("# rewind taskOrderEnforced=false"), unitOut.readText())
        assertTrue(headersOf(unitOut).any { it.startsWith("# rewind orderViolation=") }, unitOut.readText())

        // 2. Unit converse: strictTaskOrder=true + strictCleanStaleOutputs=false must NOT throw on pure cleanup failure
        val unitCleanFailDir = File(tempDir, "unit-clean-fail").apply { mkdirs() }
        val unitCleanProj = ProjectBuilder.builder().withProjectDir(unitCleanFailDir).build()
        val unitCleanOut = File(unitCleanFailDir, "build/reports/rewind/task-order.txt")
        val cleanToken = "lgbn04-unit-token"
        RewindStaleOutputCleaner.recordIncompleteCleanup(cleanToken, 0, "failed_to_delete_1_output(s): locked.txt")
        val cleanFailProvider = unitCleanProj.gradle.sharedServices.registerIfAbsent(
            "lgbn04StrictOrderOnly",
            RewindTaskOrderService::class.java
        ) {
            parameters.outputFile.set(unitCleanOut)
            parameters.projectDirPath.set(unitCleanFailDir.absolutePath)
            parameters.strictOrdering.set(true)
            parameters.strictCleanStaleOutputs.set(false)
            parameters.cleanedStaleOutputsToken.set(cleanToken)
            parameters.cleanStaleOutputsExpected.set(true)
        }
        val cleanTask = unitCleanProj.tasks.register("work").get()
        RewindTaskOrderGateAction(cleanFailProvider, ":work").execute(cleanTask)
        val cleanSvc = cleanFailProvider.get()
        cleanSvc.markTaskFinished(":work")
        cleanSvc.close()
        assertTrue(headersOf(unitCleanOut).contains("# rewind cleanedStaleOutputs=incomplete"), unitCleanOut.readText())
        assertTrue(headersOf(unitCleanOut).contains("# rewind taskOrderEnforced=false"), unitCleanOut.readText())

        // 3. End-to-end Gradle TestKit:
        val e2eDir = File(tempDir, "e2e-lgbn04").apply { mkdirs() }
        File(e2eDir, "settings.gradle.kts").writeText("rootProject.name = \"lgbn04-strict\"\n")
        File(e2eDir, "build.gradle.kts").writeText(
            """
            plugins { id("dev.rewind.jvm") }
            val lockedOut = layout.buildDirectory.file("locked/stuck.txt")
            val producer = tasks.register("producer") {
                outputs.file(lockedOut)
                doLast { println("RAN_PRODUCER") }
            }
            tasks.register("consumer") {
                dependsOn(producer)
                doLast { println("RAN_CONSUMER") }
            }
            """.trimIndent() + "\n"
        )
        val orderReport = File(e2eDir, "build/reports/rewind/task-order.txt")

        // 3a. Pure ordering violation (contradicting forceTaskOrder) with strictCleanStaleOutputs=true, strictTaskOrder=false -> SUCCEEDS!
        for (useIso in listOf(false, true)) {
            val args = buildList {
                add("consumer")
                add("--rerun-tasks")
                if (useIso) add("-Prewind.isolatedOrderGate=true")
                add("-Prewind.forceTaskOrder=:consumer,:producer")
                add("-Prewind.cleanStaleOutputs=true")
                add("-Prewind.strictCleanStaleOutputs=true")
                add("-Prewind.strictTaskOrder=false")
                add("--max-workers=2")
            }
            val res = GradleRunner.create().withProjectDir(e2eDir).withPluginClasspath().withArguments(args).build()
            assertTrue(res.output.contains("RAN_PRODUCER"), res.output)
            assertTrue(res.output.contains("RAN_CONSUMER"), res.output)
            assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=false"), orderReport.readText())
            assertTrue(
                headersOf(orderReport).any { it.startsWith("# rewind orderViolation=") && it.contains(":consumer -> :producer") },
                orderReport.readText()
            )
        }

        // 3b. Pure cleanup failure (locked output dir) with strictTaskOrder=true, strictCleanStaleOutputs=false -> SUCCEEDS!
        val lockedParent = File(e2eDir, "build/locked").apply { mkdirs() }
        val stuckFile = File(lockedParent, "stuck.txt").apply { writeText("locked\n") }
        val origPerms = Files.getPosixFilePermissions(lockedParent.toPath())
        try {
            Files.setPosixFilePermissions(
                lockedParent.toPath(),
                setOf(PosixFilePermission.OWNER_READ, PosixFilePermission.OWNER_EXECUTE)
            )
            for (useIso in listOf(false, true)) {
                val args = buildList {
                    add("consumer")
                    add("--rerun-tasks")
                    if (useIso) add("-Prewind.isolatedOrderGate=true")
                    add("-Prewind.taskOrder=:producer,:consumer")
                    add("-Prewind.cleanStaleOutputs=true")
                    add("-Prewind.strictCleanStaleOutputs=false")
                    add("-Prewind.strictTaskOrder=true")
                    add("--max-workers=2")
                }
                val res = GradleRunner.create().withProjectDir(e2eDir).withPluginClasspath().withArguments(args).build()
                assertTrue(res.output.contains("RAN_PRODUCER"), res.output)
                assertTrue(res.output.contains("RAN_CONSUMER"), res.output)
                assertTrue(headersOf(orderReport).contains("# rewind cleanedStaleOutputs=incomplete"), orderReport.readText())
                assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=false"), orderReport.readText())
            }

            // 3c. Cleanup failure with strictCleanStaleOutputs=true, strictTaskOrder=false -> FAILS!
            val cleanFail = GradleRunner.create()
                .withProjectDir(e2eDir)
                .withPluginClasspath()
                .withArguments(
                    "consumer",
                    "--rerun-tasks",
                    "-Prewind.taskOrder=:producer,:consumer",
                    "-Prewind.cleanStaleOutputs=true",
                    "-Prewind.strictCleanStaleOutputs=true",
                    "-Prewind.strictTaskOrder=false"
                )
                .buildAndFail()
            assertFalse(cleanFail.output.contains("RAN_PRODUCER"), cleanFail.output)
            assertTrue(cleanFail.output.contains("Strict cleanStaleOutputs was incomplete"), cleanFail.output)
        } finally {
            Files.setPosixFilePermissions(lockedParent.toPath(), origPerms)
            stuckFile.delete()
        }
    }

    // -------------------------------------------------------------------------
    // L-GBN-05: runProcessWithOutput checks isAlive after bounded reader joins,
    //           closes streams & reports incomplete capture on timeout, and
    //           preserves interruption status instead of swallowing it.
    // -------------------------------------------------------------------------

    @Test
    fun `L-GBN-05 runProcessWithOutput closes timed-out streams reports incomplete capture and preserves interrupt`(
        @TempDir tempDir: File
    ) {
        val isWindows = System.getProperty("os.name").lowercase().contains("win")
        val shell = File("/bin/sh")
        assumeTrue(!isWindows && shell.canExecute(), "/bin/sh required")

        // 1. Subprocess holds stdout pipe open via a detached grandchild after the shell exits.
        //    Synchronize on stdin (`read ignored`) until the reader thread is blocked inside the
        //    underlying PipeInputStream/FileInputStream read so ProcessPipeInputStream.processExited()
        //    cannot drain-and-close the pipe before the reader blocks on slower Linux CI runners.
        val pidFile = File(tempDir, "bg.pid")
        val realProc = ProcessBuilder(
            shell.absolutePath,
            "-c",
            "sleep 30 </dev/null & echo ${'$'}! > \"${'$'}1\"; echo partial-stdout-line; read ignored; exit 0",
            "sh",
            pidFile.absolutePath
        ).start()
        val sawNewline = AtomicBoolean(false)
        val blockingReadEntered = CountDownLatch(1)
        val stdoutReaderThread = AtomicReference<Thread?>(null)
        val wrappedInStream = object : InputStream() {
            private val delegate = realProc.inputStream

            private fun markReadAttempt() {
                if (sawNewline.get()) {
                    stdoutReaderThread.set(Thread.currentThread())
                    blockingReadEntered.countDown()
                }
            }

            private fun inspectBytes(buf: ByteArray, off: Int, count: Int) {
                if (count > 0) {
                    for (i in 0 until count) {
                        if (buf[off + i] == '\n'.code.toByte()) {
                            sawNewline.set(true)
                            break
                        }
                    }
                }
            }

            override fun read(): Int {
                markReadAttempt()
                val b = delegate.read()
                if (b == '\n'.code) {
                    sawNewline.set(true)
                }
                return b
            }

            override fun read(b: ByteArray, off: Int, len: Int): Int {
                markReadAttempt()
                val n = delegate.read(b, off, len)
                inspectBytes(b, off, n)
                return n
            }

            override fun available(): Int = delegate.available()
            override fun close() = delegate.close()
        }
        val proc = object : Process() {
            override fun getOutputStream(): OutputStream = realProc.outputStream
            override fun getInputStream(): InputStream = wrappedInStream
            override fun getErrorStream(): InputStream = realProc.errorStream
            override fun waitFor(): Int {
                assertTrue(
                    blockingReadEntered.await(5, TimeUnit.SECONDS),
                    "Reader thread did not enter blocking post-line read in time"
                )
                val reader = stdoutReaderThread.get()!!
                val deadlineNs = System.nanoTime() + TimeUnit.SECONDS.toNanos(5)
                while (System.nanoTime() < deadlineNs) {
                    val inPipeRead = reader.stackTrace.any { frame ->
                        frame.className == "java.io.FileInputStream" ||
                            frame.className.contains("PipeInputStream")
                    }
                    if (inPipeRead) break
                    Thread.onSpinWait()
                }
                runCatching { realProc.outputStream.close() }
                return realProc.waitFor()
            }

            override fun exitValue(): Int = realProc.exitValue()
            override fun destroy() = realProc.destroy()
            override fun destroyForcibly(): Process = realProc.destroyForcibly()
            override fun isAlive(): Boolean = realProc.isAlive
            override fun toHandle(): ProcessHandle = realProc.toHandle()
        }

        var bgPid: Long? = null
        try {
            val result = RewindTaskSupport.runProcessWithOutputDetailed(proc, readerJoinTimeoutMs = 200L)
            if (pidFile.isFile) {
                bgPid = pidFile.readText().trim().toLongOrNull()
            }
            assertEquals(0, result.exitCode)
            assertTrue(result.stdout.contains("partial-stdout-line"), "Partial stdout lost: '${result.stdout}'")
            assertTrue(result.stdoutIncomplete, "Expected stdoutIncomplete=true")
            assertFalse(result.isCaptureComplete)
            assertNotNull(result.captureIncompleteReason)
            assertTrue(
                result.stderr.contains("incomplete process output capture"),
                "Expected explicit incomplete capture notice in stderr: '${result.stderr}'"
            )
        } finally {
            if (realProc.isAlive) realProc.destroyForcibly()
            bgPid?.let { pid ->
                ProcessHandle.of(pid).ifPresent { if (it.isAlive) it.destroyForcibly() }
            }
        }

        // 2. Interruption during reader-thread join (after proc.waitFor() has already returned) must NOT
        //    be swallowed by runCatching: it must close streams, preserve interrupt status, and rethrow.
        val stdoutClosed = AtomicBoolean(false)
        val stderrClosed = AtomicBoolean(false)
        val readEntered = CountDownLatch(1)
        val waitForCalled = CountDownLatch(1)
        val unblockRead = CountDownLatch(1)
        val blockingProc = object : Process() {
            private val inStream = object : InputStream() {
                override fun read(): Int {
                    readEntered.countDown()
                    try {
                        unblockRead.await(10, TimeUnit.SECONDS)
                    } catch (_: InterruptedException) {
                    }
                    return -1
                }

                override fun close() {
                    stdoutClosed.set(true)
                    unblockRead.countDown()
                }
            }
            private val errStream = object : InputStream() {
                override fun read(): Int = -1
                override fun close() {
                    stderrClosed.set(true)
                }
            }
            private val outStream = OutputStream.nullOutputStream()

            override fun getOutputStream(): OutputStream = outStream
            override fun getInputStream(): InputStream = inStream
            override fun getErrorStream(): InputStream = errStream
            override fun waitFor(): Int {
                waitForCalled.countDown()
                return 0
            }

            override fun exitValue(): Int = 0
            override fun destroy() {}
        }

        val interruptedThrown = AtomicBoolean(false)
        val interruptFlagPreserved = AtomicBoolean(false)
        val worker = Thread({
            try {
                RewindTaskSupport.runProcessWithOutput(blockingProc)
            } catch (_: InterruptedException) {
                interruptedThrown.set(true)
                interruptFlagPreserved.set(Thread.currentThread().isInterrupted)
            } finally {
                Thread.interrupted()
            }
        }, "lgbn05-interrupt-join")
        worker.start()
        assertTrue(readEntered.await(2, TimeUnit.SECONDS))
        assertTrue(waitForCalled.await(2, TimeUnit.SECONDS))
        val joinDeadlineNs = System.nanoTime() + TimeUnit.SECONDS.toNanos(2)
        while (System.nanoTime() < joinDeadlineNs && worker.state != Thread.State.TIMED_WAITING) {
            Thread.onSpinWait()
        }
        worker.interrupt()
        worker.join(3_000L)
        assertFalse(worker.isAlive, "Worker thread must exit promptly when interrupted during reader join")
        assertTrue(interruptedThrown.get(), "InterruptedException during reader join must not be swallowed")
        assertTrue(interruptFlagPreserved.get(), "Thread interruption status must be preserved")
        assertTrue(stdoutClosed.get(), "stdout stream must be closed on reader join interruption")
        assertTrue(stderrClosed.get(), "stderr stream must be closed on reader join interruption")

        // 3. Timeout on blocking custom InputStream (where waitFor() finishes immediately) closes stream via isAlive check
        val timeoutStreamClosed = AtomicBoolean(false)
        val timeoutProc = object : Process() {
            private val release = CountDownLatch(1)
            private val inStream = object : InputStream() {
                override fun read(): Int {
                    try {
                        release.await(10, TimeUnit.SECONDS)
                    } catch (_: InterruptedException) {
                    }
                    return -1
                }

                override fun close() {
                    timeoutStreamClosed.set(true)
                    release.countDown()
                }
            }
            private val errStream = ByteArrayInputStream(ByteArray(0))
            private val outStream = OutputStream.nullOutputStream()

            override fun getOutputStream(): OutputStream = outStream
            override fun getInputStream(): InputStream = inStream
            override fun getErrorStream(): InputStream = errStream
            override fun waitFor(): Int = 0
            override fun exitValue(): Int = 0
            override fun destroy() {}
        }

        val timeoutDetailed = RewindTaskSupport.runProcessWithOutputDetailed(timeoutProc, readerJoinTimeoutMs = 150L)
        assertTrue(timeoutStreamClosed.get(), "Timed-out reader stream must be closed after isAlive check")
        assertTrue(timeoutDetailed.stdoutIncomplete)
        assertTrue(timeoutDetailed.stderr.contains("incomplete process output capture"))
    }
}
