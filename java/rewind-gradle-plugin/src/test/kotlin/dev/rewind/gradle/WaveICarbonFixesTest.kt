package dev.rewind.gradle

import org.gradle.api.GradleException
import org.gradle.testfixtures.ProjectBuilder
import org.gradle.testkit.runner.GradleRunner
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertThrows
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import java.io.File
import java.nio.file.Files
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean

class WaveICarbonFixesTest {

    private fun parseTaskOrderPaths(orderFile: File): List<String> {
        assertTrue(orderFile.isFile, "Expected task-order.txt at ${orderFile.absolutePath}")
        return orderFile.readLines()
            .map { it.trim() }
            .filter { it.isNotEmpty() && !it.startsWith("#") }
            .mapNotNull { line -> line.substringBefore('\t').trim().takeIf { it.isNotEmpty() } }
    }

    // -------------------------------------------------------------------------
    // I-GBN-01: RewindTaskOrderService enforcement result + strict throw + report parsing
    // -------------------------------------------------------------------------

    @Test
    fun `I-GBN-01 RewindTaskOrderService records forced release interrupt timeout and validates report affirmatively`(
        @TempDir tempDir: File
    ) {
        // 1. Forced idle-frontier release returns false from awaitTurn and emits taskOrderEnforced=false
        val ctrlFile = File(tempDir, ".rewind/active-task-order.bin").apply {
            parentFile.mkdirs()
            writeBytes(RewindTaskOrderService.encodeActiveTaskOrderBin(11L, listOf(":missing", ":target")))
        }
        val dir1 = File(tempDir, "forced-release").apply { mkdirs() }
        val proj1 = ProjectBuilder.builder().withProjectDir(dir1).build()
        val out1 = File(dir1, "build/reports/rewind/task-order.txt")
        val svc1Provider = proj1.gradle.sharedServices.registerIfAbsent(
            "taskOrderForcedRelease",
            RewindTaskOrderService::class.java
        ) {
            parameters.outputFile.set(out1)
            parameters.projectDirPath.set(tempDir.absolutePath)
            parameters.controlFilePath.set(ctrlFile.absolutePath)
            parameters.maxWorkers.set(2)
            parameters.controlTimeoutMs.set(5_000L)
            parameters.strictOrdering.set(true)
        }
        val svc1 = svc1Provider.get()
        val task1 = proj1.tasks.register("target").get()
        assertThrows(GradleException::class.java) {
            RewindTaskOrderGateAction(svc1Provider, ":target").execute(task1)
        }
        assertFalse(svc1.isOrderEnforced())
        assertTrue(svc1.recordedViolations().isNotEmpty())
        svc1.close()
        val lines1 = out1.readLines()
        assertTrue(lines1.contains("# rewind taskOrderEnforced=false"), "Lines: $lines1")
        assertTrue(lines1.any { it.startsWith("# rewind orderViolation=") }, "Lines: $lines1")

        // 2. Interruption during awaitTurn returns false, records interruption violation, and preserves interrupt flag
        val dir2 = File(tempDir, "interrupted").apply { mkdirs() }
        val proj2 = ProjectBuilder.builder().withProjectDir(dir2).build()
        val out2 = File(dir2, "build/reports/rewind/task-order.txt")
        val svc2 = proj2.gradle.sharedServices.registerIfAbsent(
            "taskOrderInterrupt",
            RewindTaskOrderService::class.java
        ) {
            parameters.outputFile.set(out2)
            parameters.projectDirPath.set(tempDir.absolutePath)
            parameters.controlFilePath.set(ctrlFile.absolutePath)
            parameters.maxWorkers.set(2)
            parameters.controlTimeoutMs.set(10_000L)
        }.get()
        svc2.registerPlannedTasks(listOf(":missing", ":target"))
        val interruptedResult = AtomicBoolean(true)
        val worker = Thread {
            Thread.currentThread().interrupt()
            interruptedResult.set(svc2.awaitTurn(":target"))
            Thread.interrupted() // clear before thread exit
        }
        worker.start()
        worker.join(3_000L)
        assertFalse(interruptedResult.get(), "Interrupted awaitTurn must return false")
        svc2.markTaskFinished(":target")
        svc2.close()
        assertFalse(svc2.isOrderEnforced())
        assertTrue(out2.readLines().contains("# rewind taskOrderEnforced=false"))

        // 3. parseTaskOrderReport requires affirmative # rewind taskOrderEnforced=true
        val missingHeader = File(tempDir, "missing-header.txt").apply {
            writeText("# rewind task order seed=0\n:assemble\tSuccess\n")
        }
        val parsedMissing = RewindCheckBuildTask.parseTaskOrderReport(missingHeader)
        assertFalse(parsedMissing.orderEnforced)
        assertEquals("missing_task_order_enforced_header", parsedMissing.seedOrderNotEnforcedReason)

        val unperformedClean = File(tempDir, "unperformed-clean.txt").apply {
            writeText(
                "# rewind task order seed=0\n" +
                    "# rewind taskOrderEnforced=true\n" +
                    "# rewind cleanStaleOutputsUnperformed=isolated_projects_unsupported\n" +
                    ":assemble\tSuccess\n"
            )
        }
        val parsedUnperformed = RewindCheckBuildTask.parseTaskOrderReport(unperformedClean)
        assertFalse(parsedUnperformed.orderEnforced)

        val validReport = File(tempDir, "valid.txt").apply {
            writeText("# rewind task order seed=0\n# rewind taskOrderEnforced=true\n:assemble\tSuccess\n")
        }
        assertTrue(RewindCheckBuildTask.parseTaskOrderReport(validReport).orderEnforced)
    }

    // -------------------------------------------------------------------------
    // I-GBN-02: Isolated order gate resolves unqualified & rejects unresolved/ambiguous tokens
    // -------------------------------------------------------------------------

    @Test
    fun `I-GBN-02 RewindIsolatedOrderGateService resolves unqualified task names and rejects unresolved or ambiguous tokens`(
        @TempDir tempDir: File
    ) {
        // 1. Unit: unqualified "beta,alpha" resolves to [":beta", ":alpha"] and blocks :alpha until :beta finishes
        val dir1 = File(tempDir, "unit-ok").apply { mkdirs() }
        val proj1 = ProjectBuilder.builder().withProjectDir(dir1).build()
        val out1 = File(dir1, "build/reports/rewind/task-order.txt")
        val svcOk = RewindIsolatedOrderGateService.registerService(
            project = proj1,
            seed = 0L,
            outputFile = out1,
            forceTaskOrder = "beta,alpha",
            gateTimeoutMs = 5_000L
        ).get()
        svcOk.registerPlannedTasks(listOf(":alpha", ":beta"))
        assertEquals(listOf(":beta", ":alpha"), svcOk.effectiveOrderedTasks())

        val orderObserved = java.util.Collections.synchronizedList(mutableListOf<String>())
        val alphaEntered = CountDownLatch(1)
        val alphaThread = Thread {
            alphaEntered.countDown()
            assertTrue(svcOk.awaitTurn(":alpha"))
            orderObserved.add(":alpha")
            svcOk.markCompleted(":alpha")
        }
        alphaThread.start()
        assertTrue(alphaEntered.await(2_000L, TimeUnit.MILLISECONDS))
        Thread.sleep(30L)
        assertTrue(svcOk.awaitTurn(":beta"))
        orderObserved.add(":beta")
        svcOk.markCompleted(":beta")
        alphaThread.join(3_000L)
        assertEquals(listOf(":beta", ":alpha"), orderObserved)
        svcOk.close()
        assertTrue(out1.readLines().contains("# rewind taskOrderEnforced=true"), out1.readText())

        // 2. Unit: unresolved token ("beta,missing") fails strict mode and marks taskOrderEnforced=false when non-strict
        val strictDir = File(tempDir, "unit-unresolved-strict").apply { mkdirs() }
        val strictProj = ProjectBuilder.builder().withProjectDir(strictDir).build()
        val strictOut = File(strictDir, "build/reports/rewind/task-order.txt")
        val strictProvider = RewindIsolatedOrderGateService.registerService(
            project = strictProj,
            outputFile = strictOut,
            forceTaskOrder = "beta,missing"
        )
        strictProvider.get().registerPlannedTasks(listOf(":alpha", ":beta"))
        val dummyTask = strictProj.tasks.register("beta").get()
        assertThrows(GradleException::class.java) {
            RewindIsolatedOrderGateEnterAction(strictProvider, ":beta").execute(dummyTask)
        }
        strictProvider.get().close()
        assertTrue(strictOut.readLines().contains("# rewind taskOrderEnforced=false"), strictOut.readText())

        // 3. Unit: ambiguous unqualified token ("work,other") across subprojects is rejected
        val ambDir = File(tempDir, "unit-ambiguous").apply { mkdirs() }
        val ambProj = ProjectBuilder.builder().withProjectDir(ambDir).build()
        val ambOut = File(ambDir, "build/reports/rewind/task-order.txt")
        val ambProvider = RewindIsolatedOrderGateService.registerService(
            project = ambProj,
            outputFile = ambOut,
            forceTaskOrder = "work,other",
            strictOrdering = false
        )
        val ambSvc = ambProvider.get()
        ambSvc.registerPlannedTasks(listOf(":subA:work", ":subB:work", ":other"))
        assertFalse(ambSvc.awaitTurn(":other"))
        ambSvc.markCompleted(":other")
        ambSvc.close()
        assertTrue(ambOut.readLines().contains("# rewind taskOrderEnforced=false"), ambOut.readText())
        assertTrue(ambOut.readLines().any { it.startsWith("# rewind orderViolation=") }, ambOut.readText())

        // 4. End-to-end Gradle TestKit: -Prewind.isolatedOrderGate=true -Prewind.forceTaskOrder=beta,alpha enforces order
        val e2eDir = File(tempDir, "e2e-unqualified").apply { mkdirs() }
        File(e2eDir, "settings.gradle.kts").writeText("rootProject.name = \"unqualified-gate\"\n")
        File(e2eDir, "build.gradle.kts").writeText(
            """
            plugins { id("dev.rewind.jvm") }
            tasks.register("alpha") { doLast { println("RUN :alpha") } }
            tasks.register("beta") { doLast { println("RUN :beta") } }
            """.trimIndent()
        )
        val okRes = GradleRunner.create()
            .withProjectDir(e2eDir)
            .withPluginClasspath()
            .withArguments(
                "alpha", "beta",
                "-Prewind.isolatedOrderGate=true",
                "-Prewind.forceTaskOrder=beta,alpha",
                "--parallel",
                "--max-workers=2"
            )
            .build()
        val reportFile = File(e2eDir, "build/reports/rewind/task-order.txt")
        assertEquals(listOf(":beta", ":alpha"), parseTaskOrderPaths(reportFile), okRes.output)
        assertTrue(reportFile.readLines().contains("# rewind taskOrderEnforced=true"), reportFile.readText())

        // Unresolved token in strict isolated gate must fail the build
        GradleRunner.create()
            .withProjectDir(e2eDir)
            .withPluginClasspath()
            .withArguments(
                "alpha", "beta",
                "-Prewind.isolatedOrderGate=true",
                "-Prewind.forceTaskOrder=beta,noSuchTask"
            )
            .buildAndFail()
        assertTrue(reportFile.readLines().contains("# rewind taskOrderEnforced=false"), reportFile.readText())
    }

    // -------------------------------------------------------------------------
    // I-GBN-03: CLI --configuration-cache / --no-configuration-cache overrides gradle.properties
    // -------------------------------------------------------------------------

    @Test
    fun `I-GBN-03 CLI configuration-cache flag overrides gradle properties in isConfigurationCacheRequested`(
        @TempDir projectDir: File
    ) {
        // 1. gradle.properties sets false, CLI passes --configuration-cache -> CC auto-seed branch activates
        File(projectDir, "settings.gradle.kts").writeText(
            """
            rootProject.name = "cc-precedence"
            include(":subA", ":subB")
            """.trimIndent()
        )
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins { id("dev.rewind.jvm") }
            rewind { autoSeed.set(true) }
            """.trimIndent()
        )
        for (sub in listOf("subA", "subB")) {
            val subDir = File(projectDir, sub).apply { mkdirs() }
            File(subDir, "build.gradle.kts").writeText(
                """
                tasks.register("work") {
                    doLast { println("RAN :$sub:work") }
                }
                """.trimIndent()
            )
        }
        File(projectDir, "build.gradle.kts").appendText(
            "\ntasks.register(\"inspectMra\") {\n" +
                "    val a = project(\":subA\").tasks.named(\"work\")\n" +
                "    val b = project(\":subB\").tasks.named(\"work\")\n" +
                "    dependsOn(a, b)\n" +
                "    doLast {\n" +
                "        val cnt = a.get().mustRunAfter.getDependencies(a.get()).size + b.get().mustRunAfter.getDependencies(b.get()).size\n" +
                "        println(\"MRA_COUNT=\" + cnt)\n" +
                "    }\n" +
                "}\n"
        )
        File(projectDir, "gradle.properties").writeText("org.gradle.configuration-cache=false\n")
        val orderReport = File(projectDir, "build/reports/rewind/task-order.txt")
        val cliOn = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(":subA:work", ":subB:work", "--configuration-cache", "--parallel", "--max-workers=2")
            .build()
        assertTrue(cliOn.output.contains("Configuration cache entry stored."), cliOn.output)
        assertTrue(orderReport.readLines().any { it.startsWith("# rewind seededTaskOrder=") }, orderReport.readText())

        // 2. gradle.properties sets true, CLI passes --no-configuration-cache -> non-CC Branch 2 runs (adds mustRunAfter)
        File(projectDir, "gradle.properties").writeText("org.gradle.configuration-cache=true\n")
        val cliOff = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("inspectMra", "--no-configuration-cache", "--max-workers=2")
            .build()
        assertFalse(cliOff.output.contains("Configuration cache entry"), cliOff.output)
        assertTrue(cliOff.output.contains("MRA_COUNT=1"), "Expected non-CC mustRunAfter edge when --no-configuration-cache overrides gradle.properties:\n${cliOff.output}")
    }

    // -------------------------------------------------------------------------
    // I-GBN-04: cleanStaleOutputs works across CC reuse & Wave H CC autoSeed branch,
    //           and reports unperformed / rejects strict clean under isolated-projects
    // -------------------------------------------------------------------------

    @Test
    fun `I-GBN-04 cleanStaleOutputs runs on configuration cache reuse and Wave H autoSeed branch and rejects strict IP`(
        @TempDir projectDir: File
    ) {
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"cc-clean-stale\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins { id("dev.rewind.jvm") }

            val staleFile = layout.buildDirectory.file("geninfo/data.txt")
            tasks.register("prepare") {
                val outProp = staleFile
                outputs.file(outProp)
                doLast {
                    val f = outProp.get().asFile
                    f.parentFile.mkdirs()
                    f.writeText("stale-v0\n")
                }
            }
            tasks.register("producer") {
                val outProp = staleFile
                outputs.file(outProp)
                doLast {
                    val f = outProp.get().asFile
                    f.parentFile.mkdirs()
                    f.writeText("produced-fresh\n")
                }
            }
            tasks.register("consumer") {
                val fProp = staleFile
                doLast {
                    println("CONSUMER_STALE_EXISTS=" + fProp.get().asFile.exists())
                }
            }
            """.trimIndent()
        )
        val orderReport = File(projectDir, "build/reports/rewind/task-order.txt")
        GradleRunner.create().withProjectDir(projectDir).withPluginClasspath().withArguments("prepare").build()

        // 1. CC store & CC reuse with isolatedOrderGate + cleanStaleOutputs + --rerun-tasks
        val ccArgs = listOf(
            "consumer", "producer",
            "--configuration-cache",
            "--rerun-tasks",
            "--max-workers=2",
            "-Prewind.isolatedOrderGate=true",
            "-Prewind.taskOrder=:consumer,:producer",
            "-Prewind.cleanStaleOutputs=true"
        )
        val run1 = GradleRunner.create().withProjectDir(projectDir).withPluginClasspath().withArguments(ccArgs).build()
        assertTrue(run1.output.contains("CONSUMER_STALE_EXISTS=false"), run1.output)
        assertTrue(orderReport.readLines().contains("# rewind cleanedStaleOutputs=1"), orderReport.readText())

        // Run 2 reuses CC while producer from Run 1 left build/geninfo/data.txt on disk; cleanup MUST run again!
        val run2 = GradleRunner.create().withProjectDir(projectDir).withPluginClasspath().withArguments(ccArgs).build()
        assertTrue(run2.output.contains("Reusing configuration cache."), run2.output)
        assertTrue(run2.output.contains("CONSUMER_STALE_EXISTS=false"), "Run 2 must clean stale output on CC reuse:\n${run2.output}")
        assertTrue(orderReport.readLines().contains("# rewind cleanedStaleOutputs=1"), orderReport.readText())

        // 2. Wave H CC autoSeed branch (autoSeed=true + --configuration-cache + --rerun-tasks + cleanStaleOutputs=true)
        File(projectDir, "gradle.properties").writeText("rewind.autoSeed=true\n")
        val autoSeedArgs = listOf(
            "consumer", "producer",
            "--configuration-cache",
            "--rerun-tasks",
            "--max-workers=2",
            "-Prewind.cleanStaleOutputs=true"
        )
        val autoRun1 = GradleRunner.create().withProjectDir(projectDir).withPluginClasspath().withArguments(autoSeedArgs).build()
        assertTrue(autoRun1.output.contains("[rewind] cleanStaleOutputs: removed 1 stale output path(s)"), autoRun1.output)
        assertTrue(orderReport.readLines().contains("# rewind cleanedStaleOutputs=1"), orderReport.readText())
        assertTrue(orderReport.readLines().any { it.startsWith("# rewind seededTaskOrder=") }, orderReport.readText())

        // 3. Isolated-projects mode cannot collect cross-project task graph: non-strict reports unperformed & unenforced
        File(projectDir, "gradle.properties").delete()
        val ipRelaxed = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "consumer", "producer",
                "-Dorg.gradle.unsafe.isolated-projects=true",
                "--rerun-tasks",
                "-Prewind.taskOrderSeed=7",
                "-Prewind.cleanStaleOutputs=true"
            )
            .build()
        val ipHeaders = orderReport.readLines()
        assertTrue(ipHeaders.contains("# rewind cleanedStaleOutputs=unperformed"), ipRelaxed.output + "\n" + orderReport.readText())
        assertTrue(
            ipHeaders.contains("# rewind cleanStaleOutputsUnperformed=isolated_projects_unsupported"),
            orderReport.readText()
        )
        assertTrue(ipHeaders.contains("# rewind taskOrderEnforced=false"), orderReport.readText())

        // Strict clean under IP must reject the run
        val ipStrict = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "consumer", "producer",
                "-Dorg.gradle.unsafe.isolated-projects=true",
                "--rerun-tasks",
                "-Prewind.taskOrderSeed=7",
                "-Prewind.cleanStaleOutputs=true",
                "-Prewind.strictCleanStaleOutputs=true"
            )
            .buildAndFail()
        assertTrue(ipStrict.output.contains("Strict cleanStaleOutputs could not be performed"), ipStrict.output)
    }

    // -------------------------------------------------------------------------
    // I-GBN-05: Stale cleaner lexical+canonical containment, leaf symlink handling & dedup
    // -------------------------------------------------------------------------

    @Test
    fun `I-GBN-05 stale cleaner ignores project-level symlinks into build and deduplicates targets`(
        @TempDir tempDir: File
    ) {
        val rootDir = File(tempDir, "repo").apply { mkdirs() }
        val projDir = rootDir
        val buildDir = File(projDir, "build").apply { mkdirs() }
        val protectedDir = File(buildDir, "reports/rewind").apply { mkdirs() }
        val insideFile = File(buildDir, "gen/output.txt").apply {
            parentFile.mkdirs()
            writeText("real-build-file\n")
        }
        val externalDir = File(tempDir, "external").apply { mkdirs() }
        val externalTarget = File(externalDir, "secret.txt").apply { writeText("keep-external\n") }

        // Project-level symlink outside build/ pointing into build/
        val projFileLink = File(projDir, "link-to-output").toPath()
        Files.createSymbolicLink(projFileLink, insideFile.toPath())

        // Project-level dir symlink outside build/ pointing into build/gen
        val projDirLink = File(projDir, "link-to-gen").toPath()
        Files.createSymbolicLink(projDirLink, File(buildDir, "gen").toPath())

        // Plan listing only the outside symlink and path through project symlink -> MUST remove 0
        val symlinkPlan = RewindStaleOutputCleaner.CleanPlan(
            taskCount = 1,
            entries = listOf(
                RewindStaleOutputCleaner.CleanTargetEntry(
                    projectPath = ":",
                    projectDirPath = projDir.absolutePath,
                    buildDirPath = buildDir.absolutePath,
                    outputPaths = listOf(
                        projFileLink.toAbsolutePath().toString(),
                        projDirLink.resolve("output.txt").toAbsolutePath().toString()
                    )
                )
            )
        )
        val removedFromProjectLinks = RewindStaleOutputCleaner.cleanCleanPlan(
            plan = symlinkPlan,
            protectedDir = protectedDir,
            rootProjectDir = rootDir
        )
        assertEquals(0, removedFromProjectLinks)
        assertTrue(Files.isSymbolicLink(projFileLink), "Project-level symlink must not be unlinked")
        assertTrue(insideFile.isFile, "Build output referenced via project-level symlink must survive")

        // Leaf symlink strictly inside build/ pointing outside + duplicate inside output path
        val buildLeafLink = File(buildDir, "leaf-link").toPath()
        Files.createSymbolicLink(buildLeafLink, externalTarget.toPath())

        val dedupPlan = RewindStaleOutputCleaner.CleanPlan(
            taskCount = 2,
            entries = listOf(
                RewindStaleOutputCleaner.CleanTargetEntry(
                    projectPath = ":",
                    projectDirPath = projDir.absolutePath,
                    buildDirPath = buildDir.absolutePath,
                    outputPaths = listOf(
                        insideFile.absolutePath,
                        File(buildDir, "gen/../gen/output.txt").absolutePath,
                        buildLeafLink.toAbsolutePath().toString(),
                        buildLeafLink.toAbsolutePath().toString()
                    )
                )
            )
        )
        val removedDedup = RewindStaleOutputCleaner.cleanCleanPlan(
            plan = dedupPlan,
            protectedDir = protectedDir,
            rootProjectDir = rootDir
        )
        assertEquals(2, removedDedup, "Duplicate deletion targets must be deduplicated")
        assertFalse(insideFile.exists())
        assertFalse(Files.exists(buildLeafLink, java.nio.file.LinkOption.NOFOLLOW_LINKS))
        assertTrue(externalTarget.isFile && externalTarget.readText() == "keep-external\n")
    }

    // -------------------------------------------------------------------------
    // I-GBN-07: Shared seeded priority algorithm across both ordering implementations
    // -------------------------------------------------------------------------

    @Test
    fun `I-GBN-07 normal seeded ordering and isolated gate produce identical order for the same seed`(
        @TempDir projectDir: File
    ) {
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"shared-seed-algo\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins { id("dev.rewind.jvm") }
            for (name in listOf("workA", "workB", "workC", "workD")) {
                tasks.register(name) { doLast { println("RUN :" + name) } }
            }
            """.trimIndent()
        )
        val reportFile = File(projectDir, "build/reports/rewind/task-order.txt")
        for (seed in listOf(7L, 42L, 99L)) {
            GradleRunner.create()
                .withProjectDir(projectDir)
                .withPluginClasspath()
                .withArguments("workA", "workB", "workC", "workD", "-Prewind.taskOrderSeed=$seed", "--max-workers=2")
                .build()
            val normalOrder = parseTaskOrderPaths(reportFile)

            GradleRunner.create()
                .withProjectDir(projectDir)
                .withPluginClasspath()
                .withArguments(
                    "workA", "workB", "workC", "workD",
                    "-Prewind.isolatedOrderGate=true",
                    "-Prewind.taskOrderSeed=$seed",
                    "--max-workers=2"
                )
                .build()
            val isolatedOrder = parseTaskOrderPaths(reportFile)

            assertEquals(isolatedOrder, normalOrder, "Orders diverged for seed=$seed")
        }
    }

    // -------------------------------------------------------------------------
    // I-GBN-08: Seeded ordering uses safe mustRunAfter, preserves overlap detection,
    //           and verifies observed completion order
    // -------------------------------------------------------------------------

    @Test
    fun `I-GBN-08 seeded ordering uses mustRunAfter without hiding overlap findings and checks observed order`(
        @TempDir tempDir: File
    ) {
        // 1. Unit check: RewindTaskOrderService validates observed completion order against plannedTaskOrder
        val svcDir = File(tempDir, "obs-mismatch").apply { mkdirs() }
        val proj = ProjectBuilder.builder().withProjectDir(svcDir).build()
        val orderOut = File(svcDir, "build/reports/rewind/task-order.txt")
        val svc = proj.gradle.sharedServices.registerIfAbsent(
            "obsMismatchService",
            RewindTaskOrderService::class.java
        ) {
            parameters.outputFile.set(orderOut)
            parameters.seed.set(5L)
            parameters.plannedTaskOrder.set(listOf(":a", ":b"))
            parameters.plannedOrderComputed.set(true)
        }.get()
        svc.markTaskFinished(":b", "Success", failed = false)
        svc.markTaskFinished(":a", "Success", failed = false)
        svc.close()
        val lines = orderOut.readLines()
        assertTrue(lines.contains("# rewind taskOrderEnforced=false"), "Lines: $lines")
        assertTrue(lines.any { it.contains(":a -> :b") && it.startsWith("# rewind orderViolation=") }, "Lines: $lines")

        // 2. End-to-end: seeded ordering attaches mustRunAfter edges, while rewindAuditBuild STILL detects raw/write overlap
        val (initScriptFile, pluginJar) = RewindBuildOrchestratorsTestSupport.prepareInitAndPluginJar(tempDir)
        val overlapDir = File(tempDir, "overlap-seeded").apply { mkdirs() }
        File(overlapDir, "settings.gradle.kts").writeText("rootProject.name = \"overlap-seeded\"\n")
        File(overlapDir, "build.gradle.kts").writeText(
            """
            plugins { base }
            val shared = layout.buildDirectory.dir("shared")
            val writer by tasks.registering {
                outputs.dir(shared)
                doLast {
                    val f = shared.get().file("data.txt").asFile
                    f.parentFile.mkdirs()
                    f.writeText("hello\n")
                }
            }
            val reader by tasks.registering {
                inputs.dir(shared)
                doLast { println("READ=" + shared.get().file("data.txt").asFile.exists()) }
            }
            val verifyMra by tasks.registering {
                dependsOn(writer, reader)
                doLast {
                    val wMra = writer.get().mustRunAfter.getDependencies(writer.get()).map { it.path }
                    val rMra = reader.get().mustRunAfter.getDependencies(reader.get()).map { it.path }
                    println("MRA_PRESENT=" + (wMra.isNotEmpty() || rMra.isNotEmpty()))
                }
            }
            """.trimIndent()
        )
        val mraRes = GradleRunner.create()
            .withProjectDir(overlapDir)
            .withArguments(
                "verifyMra",
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Prewind.taskOrderSeed=7"
            )
            .build()
        assertTrue(mraRes.output.contains("MRA_PRESENT=true"), mraRes.output)

        val auditFail = GradleRunner.create()
            .withProjectDir(overlapDir)
            .withArguments(
                "rewindAuditBuild",
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Prewind.buildTasks=writer,reader",
                "-Prewind.seeds=2",
                "-Prewind.auditOutputs=false",
                "-Prewind.auditCache=false",
                "-Prewind.auditConfigLeaks=false"
            )
            .buildAndFail()
        val hermFile = File(overlapDir, "build/reports/rewind/hermeticity-report.json")
        assertTrue(hermFile.isFile, auditFail.output)
        val hermJson = RewindJson.asObject(RewindJson.parse(hermFile.readText()))
        val overlaps = RewindJson.asArray(hermJson["taskOverlaps"]).map { RewindJson.asObject(it) }
        assertTrue(overlaps.isNotEmpty(), "Expected synthetic mustRunAfter not to hide overlap: ${hermFile.readText()}")
    }

    // -------------------------------------------------------------------------
    // I-GBN-09: rewindDiffArtifacts handles missing directories & file/directory mismatches
    // -------------------------------------------------------------------------

    @Test
    fun `I-GBN-09 rewindDiffArtifacts reports missing directory and type mismatch instead of zero diffs`(
        @TempDir tempDir: File
    ) {
        val dirA = File(tempDir, "dirA").apply { mkdirs() }
        File(dirA, "sub/file.txt").apply { parentFile.mkdirs(); writeText("payload") }
        val emptyDir = File(tempDir, "emptyDir").apply { mkdirs() }
        val missingPath = File(tempDir, "does-not-exist")
        val regularFile = File(tempDir, "regular.txt").apply { writeText("not-a-dir") }

        val nonEmptyVsMissing = RewindArtifactAuditor.diffRoots(dirA, missingPath, "dirA", "missing")
        assertTrue(nonEmptyVsMissing.differences.any { it.kind == "missing_artifact" })

        val emptyVsMissing = RewindArtifactAuditor.diffRoots(emptyDir, missingPath, "emptyDir", "missing")
        assertTrue(emptyVsMissing.differences.any { it.kind == "missing_artifact" })

        val dirVsFile = RewindArtifactAuditor.diffRoots(dirA, regularFile, "dirA", "regular")
        assertTrue(dirVsFile.differences.any { it.kind == "type_mismatch" })

        val projectDir = File(tempDir, "proj").apply { mkdirs() }
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"diff-roots\"\n")
        File(projectDir, "build.gradle.kts").writeText("plugins { id(\"dev.rewind.jvm\") }\n")
        val hermReport = File(projectDir, "build/reports/rewind/hermeticity-report.json")

        GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "rewindDiffArtifacts",
                "-Prewind.artifactA=${dirA.absolutePath}",
                "-Prewind.artifactB=${missingPath.absolutePath}"
            )
            .buildAndFail()
        val missingJson = RewindJson.asObject(RewindJson.parse(hermReport.readText()))
        assertTrue(RewindJson.asArray(missingJson["nonReproducibleArtifacts"]).isNotEmpty(), hermReport.readText())

        GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "rewindDiffArtifacts",
                "-Prewind.artifactA=${dirA.absolutePath}",
                "-Prewind.artifactB=${regularFile.absolutePath}"
            )
            .buildAndFail()
        val mismatchJson = RewindJson.asObject(RewindJson.parse(hermReport.readText()))
        val kinds = RewindJson.asArray(mismatchJson["nonReproducibleArtifacts"])
            .map { RewindJson.asString(RewindJson.asObject(it)["kind"]) }
        assertTrue("type_mismatch" in kinds, hermReport.readText())
    }

    // -------------------------------------------------------------------------
    // I-GBN-10: rewindAuditCodegen honors layout.buildDirectory & marks 0 filesCompared inconclusive
    // -------------------------------------------------------------------------

    @Test
    fun `I-GBN-10 rewindAuditCodegen uses custom layout buildDirectory and returns inconclusive when filesCompared is 0`(
        @TempDir tempDir: File
    ) {
        val (initScriptFile, pluginJar) = RewindBuildOrchestratorsTestSupport.prepareInitAndPluginJar(tempDir)

        // 1. Custom layout.buildDirectory with nondeterministic codegen MUST be detected
        val customDir = File(tempDir, "custom-codegen").apply { mkdirs() }
        File(customDir, "settings.gradle.kts").writeText("rootProject.name = \"custom-codegen\"\n")
        File(customDir, "build.gradle.kts").writeText(
            """
            plugins { java }
            layout.buildDirectory.set(layout.projectDirectory.dir("custom-out"))
            val genDir = layout.buildDirectory.dir("generated/sources/stamp/java/main")
            val genStamp by tasks.registering {
                outputs.dir(genDir)
                doLast {
                    val f = genDir.get().file("demo/Stamp.java").asFile
                    f.parentFile.mkdirs()
                    f.writeText("package demo; public class Stamp { public static final long V = " + System.nanoTime() + "L; }\n")
                }
            }
            sourceSets.named("main") { java.srcDir(genDir) }
            tasks.named("compileJava") { dependsOn(genStamp) }
            """.trimIndent()
        )
        GradleRunner.create()
            .withProjectDir(customDir)
            .withArguments(
                "rewindAuditCodegen",
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Prewind.codegenTasks=compileJava",
                "-Dorg.gradle.daemon=false"
            )
            .buildAndFail()
        val customReportFile = File(customDir, "custom-out/reports/rewind/codegen-audit.json")
        assertTrue(customReportFile.isFile, "Expected report at ${customReportFile.absolutePath}")
        val customReport = RewindJson.asObject(RewindJson.parse(customReportFile.readText()))
        assertEquals("nondeterministic_codegen", RewindJson.asString(customReport["status"]), customReportFile.readText())
        assertTrue(RewindJson.asInt(customReport["filesCompared"]) >= 1, customReportFile.readText())

        // 2. Zero files compared -> status="inconclusive" (never "clean")
        val emptyDir = File(tempDir, "empty-codegen").apply { mkdirs() }
        File(emptyDir, "settings.gradle.kts").writeText("rootProject.name = \"empty-codegen\"\n")
        File(emptyDir, "build.gradle.kts").writeText(
            """
            plugins { base }
            val noopCodegen by tasks.registering {
                doLast { println("NO_CLASSES_OR_GENERATED_OUTPUTS") }
            }
            """.trimIndent()
        )
        GradleRunner.create()
            .withProjectDir(emptyDir)
            .withArguments(
                "rewindAuditCodegen",
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Prewind.codegenTasks=noopCodegen",
                "-Dorg.gradle.daemon=false"
            )
            .build()
        val emptyReportFile = File(emptyDir, "build/reports/rewind/codegen-audit.json")
        val emptyReport = RewindJson.asObject(RewindJson.parse(emptyReportFile.readText()))
        assertEquals("inconclusive", RewindJson.asString(emptyReport["status"]), emptyReportFile.readText())
        assertEquals(0, RewindJson.asInt(emptyReport["filesCompared"]), emptyReportFile.readText())
    }

    // -------------------------------------------------------------------------
    // I-GBN-11: rewindCheckBuild & rewindStateMatrix track examinedArtifacts and return inconclusive when 0
    // -------------------------------------------------------------------------

    @Test
    fun `I-GBN-11 rewindCheckBuild and rewindStateMatrix return inconclusive when zero artifacts are examined`(
        @TempDir tempDir: File
    ) {
        val (initScriptFile, pluginJar) = RewindBuildOrchestratorsTestSupport.prepareInitAndPluginJar(tempDir)
        val projectDir = File(tempDir, "zero-artifacts").apply { mkdirs() }
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"zero-artifacts\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            tasks.register("noop") {
                doLast { println("NOOP_RAN") }
            }
            """.trimIndent()
        )

        // 1. rewindCheckBuild with auditOutputs=true and 0 outputs -> status="inconclusive"
        GradleRunner.create()
            .withProjectDir(projectDir)
            .withArguments(
                "rewindCheckBuild",
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Prewind.buildTasks=noop",
                "-Prewind.seeds=2",
                "-Prewind.auditOutputs=true",
                "-Dorg.gradle.daemon=false"
            )
            .build()
        val flakinessFile = File(projectDir, "build/reports/rewind/build-flakiness.json")
        val flakiness = RewindJson.asObject(RewindJson.parse(flakinessFile.readText()))
        assertEquals("inconclusive", RewindJson.asString(flakiness["status"]), flakinessFile.readText())
        assertEquals(0, RewindJson.asInt(flakiness["examined_artifacts"]), flakinessFile.readText())

        // 2. rewindStateMatrix without outputFiles pattern when 0 build artifacts exist -> status="inconclusive"
        GradleRunner.create()
            .withProjectDir(projectDir)
            .withArguments(
                "rewindStateMatrix",
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Prewind.buildTasks=noop",
                "--max-workers=2",
                "-Dorg.gradle.daemon=false"
            )
            .build()
        val matrixFile = File(projectDir, "build/reports/rewind/state-matrix.json")
        val matrix = RewindJson.asObject(RewindJson.parse(matrixFile.readText()))
        assertEquals("inconclusive", RewindJson.asString(matrix["status"]), matrixFile.readText())
        assertEquals(0, RewindJson.asInt(matrix["examinedArtifacts"]), matrixFile.readText())
    }
}
