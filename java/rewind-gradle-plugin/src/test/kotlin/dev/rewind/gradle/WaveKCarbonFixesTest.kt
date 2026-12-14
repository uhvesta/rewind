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
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import java.io.File
import java.nio.charset.StandardCharsets
import java.security.MessageDigest

class WaveKCarbonFixesTest {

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

    private fun sha256Hex(bytes: ByteArray): String {
        val digest = MessageDigest.getInstance("SHA-256").digest(bytes)
        return digest.joinToString("") { "%02x".format(it) }
    }

    // -------------------------------------------------------------------------
    // K-GBN-01: isRerunTasks must not be cached into Configuration Cache across
    //           --rerun-tasks -> non-rerun AND non-rerun -> --rerun-tasks runs.
    // -------------------------------------------------------------------------

    @Test
    fun `K-GBN-01 cleanStaleOutputs respects live isRerunTasks on CC reuse in both directions`(
        @TempDir tempDir: File
    ) {
        // Direction 1: Run 1 WITH --rerun-tasks (stores CC), Run 2 WITHOUT --rerun-tasks (reuses CC).
        // UP-TO-DATE :producer outputs must NOT be deleted on Run 2!
        val dir1 = File(tempDir, "dir-rerun-to-normal").apply { mkdirs() }
        File(dir1, "settings.gradle.kts").writeText("rootProject.name = \"kgbn01-dir1\"\n")
        File(dir1, "build.gradle.kts").writeText(
            """
            plugins { id("dev.rewind.jvm") }
            val inputMarker = layout.projectDirectory.file("in.txt")
            val producedFile = layout.buildDirectory.file("gen/data.txt")
            tasks.register("producer") {
                val outProp = producedFile
                inputs.file(inputMarker)
                outputs.file(outProp)
                doLast {
                    val f = outProp.get().asFile
                    f.parentFile.mkdirs()
                    f.writeText("fresh-from-producer\n")
                }
            }
            tasks.register("consumer") {
                // Intentionally no declared outputs so consumer runs every build while :producer is UP-TO-DATE
                val fProp = producedFile
                doLast {
                    val f = fProp.get().asFile
                    println("CONSUMER_EXISTS=" + f.isFile)
                    if (!f.isFile) {
                        throw GradleException("Stale output cleaner wiped UP-TO-DATE producer output!")
                    }
                }
            }
            """.trimIndent() + "\n"
        )
        File(dir1, "in.txt").writeText("v1\n")
        val dataFile1 = File(dir1, "build/gen/data.txt").apply {
            parentFile.mkdirs()
            writeText("stale-v0\n")
        }
        val orderReport1 = File(dir1, "build/reports/rewind/task-order.txt")

        val rerunStore = GradleRunner.create()
            .withProjectDir(dir1)
            .withPluginClasspath()
            .withArguments(
                "producer", "consumer",
                "--configuration-cache",
                "--rerun-tasks",
                "--max-workers=2",
                "-Prewind.isolatedOrderGate=true",
                "-Prewind.preserveCache=true",
                "-Prewind.taskOrder=:producer,:consumer",
                "-Prewind.cleanStaleOutputs=true"
            )
            .build()
        assertTrue(rerunStore.output.contains("Configuration cache entry stored."), rerunStore.output)
        assertTrue(rerunStore.output.contains("CONSUMER_EXISTS=true"), rerunStore.output)
        assertTrue(dataFile1.isFile)
        assertTrue(headersOf(orderReport1).contains("# rewind cleanedStaleOutputs=1"), orderReport1.readText())

        // Run 2 WITHOUT --rerun-tasks: reuses CC, :producer is UP-TO-DATE, output MUST survive!
        val reuseWithoutRerun = GradleRunner.create()
            .withProjectDir(dir1)
            .withPluginClasspath()
            .withArguments(
                "producer", "consumer",
                "--configuration-cache",
                "--max-workers=2",
                "-Prewind.isolatedOrderGate=true",
                "-Prewind.preserveCache=true",
                "-Prewind.taskOrder=:producer,:consumer",
                "-Prewind.cleanStaleOutputs=true"
            )
            .build()
        assertTrue(reuseWithoutRerun.output.contains("Reusing configuration cache."), reuseWithoutRerun.output)
        assertEquals(TaskOutcome.UP_TO_DATE, reuseWithoutRerun.task(":producer")?.outcome, reuseWithoutRerun.output)
        assertTrue(reuseWithoutRerun.output.contains("CONSUMER_EXISTS=true"), reuseWithoutRerun.output)
        assertTrue(dataFile1.isFile, "Output of UP-TO-DATE :producer must survive")
        assertTrue(
            reuseWithoutRerun.output.contains("[rewind] cleanStaleOutputs: skipped because --rerun-tasks is not set"),
            reuseWithoutRerun.output
        )
        assertTrue(headersOf(orderReport1).contains("# rewind taskOrderEnforced=true"), orderReport1.readText())
        assertFalse(
            headersOf(orderReport1).any { it.startsWith("# rewind cleanedStaleOutputs=") },
            orderReport1.readText()
        )

        // Direction 2: Run 1 WITHOUT --rerun-tasks (stores CC), Run 2 WITH --rerun-tasks (reuses CC).
        // Run 2 MUST clean stale outputs even when CC was stored without --rerun-tasks!
        val dir2 = File(tempDir, "dir-normal-to-rerun").apply { mkdirs() }
        File(dir2, "settings.gradle.kts").writeText("rootProject.name = \"kgbn01-dir2\"\n")
        File(dir2, "build.gradle.kts").writeText(
            """
            plugins { id("dev.rewind.jvm") }
            val producedFile = layout.buildDirectory.file("gen/data.txt")
            tasks.register("prepare") {
                val outProp = producedFile
                outputs.file(outProp)
                doLast {
                    val f = outProp.get().asFile
                    f.parentFile.mkdirs()
                    f.writeText("stale-v0\n")
                }
            }
            tasks.register("producer") {
                val outProp = producedFile
                outputs.file(outProp)
                doLast {
                    val f = outProp.get().asFile
                    f.parentFile.mkdirs()
                    f.writeText("produced-fresh\n")
                }
            }
            tasks.register("consumer") {
                val fProp = producedFile
                doLast {
                    println("CONSUMER_STALE_EXISTS=" + fProp.get().asFile.isFile)
                }
            }
            """.trimIndent() + "\n"
        )
        GradleRunner.create().withProjectDir(dir2).withPluginClasspath().withArguments("prepare").build()
        val dataFile2 = File(dir2, "build/gen/data.txt")
        val orderReport2 = File(dir2, "build/reports/rewind/task-order.txt")
        assertTrue(dataFile2.isFile)

        // Run 1 WITHOUT --rerun-tasks stores CC and skips cleanup
        val storeWithoutRerun = GradleRunner.create()
            .withProjectDir(dir2)
            .withPluginClasspath()
            .withArguments(
                "consumer", "producer",
                "--configuration-cache",
                "--max-workers=2",
                "-Prewind.isolatedOrderGate=true",
                "-Prewind.taskOrder=:consumer,:producer",
                "-Prewind.cleanStaleOutputs=true"
            )
            .build()
        assertTrue(storeWithoutRerun.output.contains("Configuration cache entry stored."), storeWithoutRerun.output)
        assertTrue(storeWithoutRerun.output.contains("CONSUMER_STALE_EXISTS=true"), storeWithoutRerun.output)
        assertTrue(headersOf(orderReport2).contains("# rewind taskOrderEnforced=true"), orderReport2.readText())
        assertFalse(
            headersOf(orderReport2).any { it.startsWith("# rewind cleanedStaleOutputs=") },
            orderReport2.readText()
        )

        // Run 2 WITH --rerun-tasks reuses CC and MUST clean stale output before :consumer runs!
        val reuseWithRerun = GradleRunner.create()
            .withProjectDir(dir2)
            .withPluginClasspath()
            .withArguments(
                "consumer", "producer",
                "--configuration-cache",
                "--rerun-tasks",
                "--max-workers=2",
                "-Prewind.isolatedOrderGate=true",
                "-Prewind.taskOrder=:consumer,:producer",
                "-Prewind.cleanStaleOutputs=true"
            )
            .build()
        assertTrue(reuseWithRerun.output.contains("Reusing configuration cache."), reuseWithRerun.output)
        assertTrue(
            reuseWithRerun.output.contains("CONSUMER_STALE_EXISTS=false"),
            "CC reuse with --rerun-tasks must clean stale outputs:\n${reuseWithRerun.output}"
        )
        assertTrue(headersOf(orderReport2).contains("# rewind cleanedStaleOutputs=1"), orderReport2.readText())

        // Direction 1b: ALL tasks UP-TO-DATE on Run 2 (no doFirst runs at all) must preserve outputs & report enforced
        val dir3 = File(tempDir, "dir-all-uptodate").apply { mkdirs() }
        File(dir3, "settings.gradle.kts").writeText("rootProject.name = \"kgbn01-all-uptodate\"\n")
        File(dir3, "build.gradle.kts").writeText(
            """
            plugins { id("dev.rewind.jvm") }
            val outA = layout.buildDirectory.file("gen/a.txt")
            val outB = layout.buildDirectory.file("gen/b.txt")
            tasks.register("producer") {
                val outProp = outA
                inputs.property("v", "1")
                outputs.file(outProp)
                doLast {
                    val f = outProp.get().asFile
                    f.parentFile.mkdirs()
                    f.writeText("a\n")
                }
            }
            tasks.register("consumer") {
                val inProp = outA
                val outProp = outB
                inputs.file(inProp)
                outputs.file(outProp)
                doLast {
                    val f = outProp.get().asFile
                    f.parentFile.mkdirs()
                    f.writeText("b:" + inProp.get().asFile.readText())
                }
            }
            """.trimIndent() + "\n"
        )
        val outA3 = File(dir3, "build/gen/a.txt")
        val orderReport3 = File(dir3, "build/reports/rewind/task-order.txt")
        GradleRunner.create()
            .withProjectDir(dir3)
            .withPluginClasspath()
            .withArguments(
                "producer", "consumer",
                "--configuration-cache",
                "--rerun-tasks",
                "--max-workers=2",
                "-Prewind.isolatedOrderGate=true",
                "-Prewind.preserveCache=true",
                "-Prewind.taskOrder=:producer,:consumer",
                "-Prewind.cleanStaleOutputs=true"
            )
            .build()
        val allUpToDate = GradleRunner.create()
            .withProjectDir(dir3)
            .withPluginClasspath()
            .withArguments(
                "producer", "consumer",
                "--configuration-cache",
                "--max-workers=2",
                "-Prewind.isolatedOrderGate=true",
                "-Prewind.preserveCache=true",
                "-Prewind.taskOrder=:producer,:consumer",
                "-Prewind.cleanStaleOutputs=true"
            )
            .build()
        assertTrue(allUpToDate.output.contains("Reusing configuration cache."), allUpToDate.output)
        assertEquals(TaskOutcome.UP_TO_DATE, allUpToDate.task(":producer")?.outcome)
        assertEquals(TaskOutcome.UP_TO_DATE, allUpToDate.task(":consumer")?.outcome)
        assertTrue(outA3.isFile)
        assertTrue(headersOf(orderReport3).contains("# rewind taskOrderEnforced=true"), orderReport3.readText())
        assertFalse(
            headersOf(orderReport3).any { it.startsWith("# rewind cleanedStaleOutputs=") },
            orderReport3.readText()
        )

        // Direction 3: Non-isolated RewindTaskOrderService (-Prewind.taskOrderControl=true --configuration-cache)
        val dir4 = File(tempDir, "dir-non-isolated-cc").apply { mkdirs() }
        File(dir4, "settings.gradle.kts").writeText(
            """
            rootProject.name = "kgbn01-non-iso"
            include(":subA", ":subB")
            """.trimIndent() + "\n"
        )
        File(dir4, "build.gradle.kts").writeText("""plugins { id("dev.rewind.jvm") }""")
        File(dir4, "in.txt").writeText("v1\n")
        File(dir4, "subA").mkdirs()
        File(dir4, "subA/build.gradle.kts").writeText(
            """
            val inFile = rootProject.layout.projectDirectory.file("in.txt")
            val producedFile = layout.buildDirectory.file("gen/subA.txt")
            tasks.register("producer") {
                val outProp = producedFile
                inputs.file(inFile)
                outputs.file(outProp)
                doLast {
                    val f = outProp.get().asFile
                    f.parentFile.mkdirs()
                    f.writeText("subA-fresh\n")
                }
            }
            """.trimIndent() + "\n"
        )
        File(dir4, "subB").mkdirs()
        File(dir4, "subB/build.gradle.kts").writeText(
            """
            val producedFile = project(":subA").layout.buildDirectory.file("gen/subA.txt")
            tasks.register("consumer") {
                val fProp = producedFile
                doLast {
                    println("NON_ISO_EXISTS=" + fProp.get().asFile.isFile)
                }
            }
            """.trimIndent() + "\n"
        )
        File(dir4, ".rewind/active-task-order.json").apply {
            parentFile.mkdirs()
            writeText("""{"order": [":subA:producer", ":subB:consumer"]}""")
        }
        val orderReport4 = File(dir4, "build/reports/rewind/task-order.txt")
        val subAOut4 = File(dir4, "subA/build/gen/subA.txt").apply {
            parentFile.mkdirs()
            writeText("stale-subA\n")
        }

        GradleRunner.create()
            .withProjectDir(dir4)
            .withPluginClasspath()
            .withArguments(
                ":subA:producer", ":subB:consumer",
                "--configuration-cache",
                "--rerun-tasks",
                "--parallel",
                "--max-workers=2",
                "-Prewind.taskOrderControl=true",
                "-Prewind.cleanStaleOutputs=true"
            )
            .build()
        assertTrue(subAOut4.isFile)
        assertTrue(headersOf(orderReport4).contains("# rewind cleanedStaleOutputs=1"), orderReport4.readText())

        val nonIsoNoRerun = GradleRunner.create()
            .withProjectDir(dir4)
            .withPluginClasspath()
            .withArguments(
                ":subA:producer", ":subB:consumer",
                "--configuration-cache",
                "--parallel",
                "--max-workers=2",
                "-Prewind.taskOrderControl=true",
                "-Prewind.cleanStaleOutputs=true"
            )
            .build()
        assertTrue(nonIsoNoRerun.output.contains("Reusing configuration cache."), nonIsoNoRerun.output)
        assertEquals(TaskOutcome.UP_TO_DATE, nonIsoNoRerun.task(":subA:producer")?.outcome, nonIsoNoRerun.output)
        assertTrue(nonIsoNoRerun.output.contains("NON_ISO_EXISTS=true"), nonIsoNoRerun.output)
        assertTrue(subAOut4.isFile)
        assertTrue(headersOf(orderReport4).contains("# rewind taskOrderEnforced=true"), orderReport4.readText())
        assertFalse(
            headersOf(orderReport4).any { it.startsWith("# rewind cleanedStaleOutputs=") },
            orderReport4.readText()
        )
    }

    // -------------------------------------------------------------------------
    // K-GBN-02: Both order gates use onFinish(TaskFinishEvent) rather than doLast
    //           so later-appended doLast actions always complete before successors start.
    // -------------------------------------------------------------------------

    @Test
    fun `K-GBN-02 both order gates wait for later-appended doLast actions via TaskFinishEvent`(
        @TempDir projectDir: File
    ) {
        File(projectDir, "settings.gradle.kts").writeText(
            """
            rootProject.name = "kgbn02-dolast-test"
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
            val producer = tasks.register("producer") {
                doLast {
                    println("PRODUCER_FIRST_DOLAST")
                }
            }
            afterEvaluate {
                producer.configure {
                    doLast {
                        Thread.sleep(150L)
                        val marker = rootProject.layout.buildDirectory.file("kgbn02-marker.txt").get().asFile
                        marker.parentFile.mkdirs()
                        marker.writeText("late-dolast-finished\n")
                        println("PRODUCER_LATE_DOLAST_DONE")
                    }
                }
            }
            """.trimIndent() + "\n"
        )
        File(projectDir, "subB").mkdirs()
        File(projectDir, "subB/build.gradle.kts").writeText(
            """
            tasks.register("consumer") {
                doLast {
                    val marker = rootProject.layout.buildDirectory.file("kgbn02-marker.txt").get().asFile
                    println("CONSUMER_SAW_MARKER=" + marker.isFile)
                    if (!marker.isFile) {
                        throw GradleException("Successor ran before predecessor's later-appended doLast finished!")
                    }
                }
            }
            """.trimIndent() + "\n"
        )

        val markerFile = File(projectDir, "build/kgbn02-marker.txt")
        val orderReport = File(projectDir, "build/reports/rewind/task-order.txt")

        // 1. Isolated order gate
        if (markerFile.exists()) markerFile.delete()
        val isoRes = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                ":subB:consumer", ":subA:producer",
                "-Prewind.isolatedOrderGate=true",
                "-Prewind.forceTaskOrder=:subA:producer,:subB:consumer",
                "--parallel",
                "--max-workers=2"
            )
            .build()
        assertTrue(isoRes.output.contains("CONSUMER_SAW_MARKER=true"), isoRes.output)
        assertTrue(
            isoRes.output.indexOf("PRODUCER_LATE_DOLAST_DONE") < isoRes.output.indexOf("CONSUMER_SAW_MARKER=true"),
            isoRes.output
        )
        assertEquals(listOf(":subA:producer", ":subB:consumer"), parseTaskOrderPaths(orderReport), isoRes.output)
        assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=true"), orderReport.readText())

        // 2. Non-isolated RewindTaskOrderService gate via control file
        if (markerFile.exists()) markerFile.delete()
        val ctrlJson = File(projectDir, ".rewind/active-task-order.json").apply {
            parentFile.mkdirs()
            writeText("""{"order": [":subA:producer", ":subB:consumer"]}""")
        }
        val nonIsoRes = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                ":subB:consumer", ":subA:producer",
                "-Prewind.taskOrderControl=true",
                "-Prewind.taskOrderControlFile=${ctrlJson.absolutePath}",
                "--parallel",
                "--max-workers=2"
            )
            .build()
        assertTrue(nonIsoRes.output.contains("CONSUMER_SAW_MARKER=true"), nonIsoRes.output)
        assertTrue(
            nonIsoRes.output.indexOf("PRODUCER_LATE_DOLAST_DONE") < nonIsoRes.output.indexOf("CONSUMER_SAW_MARKER=true"),
            nonIsoRes.output
        )
        assertEquals(listOf(":subA:producer", ":subB:consumer"), parseTaskOrderPaths(orderReport), nonIsoRes.output)
        assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=true"), orderReport.readText())
    }

    // -------------------------------------------------------------------------
    // K-GBN-03: Non-isolated RewindTaskOrderService enforces seed-only control
    //           files using scheduled task graph and rejects empty controls ({}).
    // -------------------------------------------------------------------------

    @Test
    fun `K-GBN-03 non-isolated RewindTaskOrderService enforces seed-only controls and rejects empty controls`(
        @TempDir tempDir: File
    ) {
        // 1. Unit: decodeJsonControlMap rejects {} and {"order":[]}, accepts {"seed":42} and {"seed":0}
        assertThrows(IllegalArgumentException::class.java) {
            RewindTaskOrderService.decodeJsonControlMap("{}")
        }
        assertThrows(IllegalArgumentException::class.java) {
            RewindTaskOrderService.decodeJsonControlMap("""{"order": []}""")
        }
        assertThrows(IllegalArgumentException::class.java) {
            RewindTaskOrderService.decodeJsonControlMap("""{"seed": null}""")
        }
        val seedOnly42 = RewindTaskOrderService.decodeJsonControlMap("""{"seed": 42}""")
        assertEquals(42L, seedOnly42.seed)
        assertTrue(seedOnly42.hasSeed)
        assertTrue(seedOnly42.taskOrder.isEmpty())

        val seedOnly0 = RewindTaskOrderService.decodeJsonControlMap("""{"seed": 0}""")
        assertEquals(0L, seedOnly0.seed)
        assertTrue(seedOnly0.hasSeed)

        // 2. Unit: seed-only control without planned tasks fails strict mode and marks taskOrderEnforced=false
        val noPlanDir = File(tempDir, "no-plan").apply { mkdirs() }
        val seedCtrlFile = File(noPlanDir, "seed42.json").apply { writeText("""{"seed": 42}""") }
        val noPlanProj = ProjectBuilder.builder().withProjectDir(noPlanDir).build()
        val noPlanOut = File(noPlanDir, "build/reports/rewind/task-order.txt")
        val noPlanProvider = noPlanProj.gradle.sharedServices.registerIfAbsent(
            "nonIsoNoPlanSeed",
            RewindTaskOrderService::class.java
        ) {
            parameters.outputFile.set(noPlanOut)
            parameters.projectDirPath.set(noPlanDir.absolutePath)
            parameters.controlFilePath.set(seedCtrlFile.absolutePath)
            parameters.controlFileExplicit.set(true)
            parameters.taskOrderControlRequested.set(true)
            parameters.strictOrdering.set(true)
        }
        val dummyTask = noPlanProj.tasks.register("work").get()
        assertThrows(GradleException::class.java) {
            RewindTaskOrderGateAction(noPlanProvider, ":work").execute(dummyTask)
        }
        val noPlanSvc = noPlanProvider.get()
        assertFalse(noPlanSvc.isOrderEnforced())
        noPlanSvc.close()
        assertTrue(headersOf(noPlanOut).contains("# rewind taskOrderEnforced=false"), noPlanOut.readText())
        assertTrue(
            headersOf(noPlanOut).contains("# rewind seedOrderNotEnforced=no_planned_tasks_registered"),
            noPlanOut.readText()
        )

        // 3. End-to-end Gradle TestKit: seed-only {"seed": seed} produces identical dependency-respecting
        //    order as RewindIsolatedOrderGateService across CC store & reuse, and rejects {} / {"order":[]}.
        val projDir = File(tempDir, "e2e-k-gbn-03").apply { mkdirs() }
        File(projDir, "settings.gradle.kts").writeText(
            """
            rootProject.name = "kgbn03-test"
            include(":subA", ":subB", ":subC", ":subD")
            """.trimIndent() + "\n"
        )
        File(projDir, "build.gradle.kts").writeText("""plugins { id("dev.rewind.jvm") }""")
        for (sub in listOf("subA", "subB", "subC")) {
            File(projDir, sub).mkdirs()
            File(projDir, "$sub/build.gradle.kts").writeText(
                """
                tasks.register("work") {
                    doLast { println("RAN :$sub:work") }
                }
                """.trimIndent() + "\n"
            )
        }
        File(projDir, "subD").mkdirs()
        File(projDir, "subD/build.gradle.kts").writeText(
            """
            tasks.register("work") {
                dependsOn(":subA:work")
                doLast { println("RAN :subD:work") }
            }
            """.trimIndent() + "\n"
        )

        val scheduled = listOf(":subA:work", ":subB:work", ":subC:work", ":subD:work")
        val preds = mapOf(":subD:work" to setOf(":subA:work"))
        val expectedSeed1 = RewindIsolatedOrderGateService.computeSeededOrder(11L, scheduled, preds)
        val distinctSeed2 = (12L..200L).first {
            RewindIsolatedOrderGateService.computeSeededOrder(it, scheduled, preds) != expectedSeed1
        }
        val expectedSeed2 = RewindIsolatedOrderGateService.computeSeededOrder(distinctSeed2, scheduled, preds)
        assertNotEquals(expectedSeed1, expectedSeed2)
        assertTrue(expectedSeed1.indexOf(":subA:work") < expectedSeed1.indexOf(":subD:work"))
        assertTrue(expectedSeed2.indexOf(":subA:work") < expectedSeed2.indexOf(":subD:work"))

        val ctrlFile = File(projDir, ".rewind/active-task-order.json").apply {
            parentFile.mkdirs()
            writeText("""{"seed": 11}""")
        }
        val orderReport = File(projDir, "build/reports/rewind/task-order.txt")
        val args = listOf(
            ":subA:work", ":subB:work", ":subC:work", ":subD:work",
            "--configuration-cache",
            "--parallel",
            "--rerun-tasks",
            "--max-workers=4",
            "-Prewind.taskOrderControl=true",
            "-Prewind.strictTaskOrder=true"
        )

        val run1 = GradleRunner.create().withProjectDir(projDir).withPluginClasspath().withArguments(args).build()
        assertEquals(expectedSeed1, parseTaskOrderPaths(orderReport), run1.output)
        assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=true"), orderReport.readText())
        assertTrue(headersOf(orderReport).contains("# rewind task order seed=11"), orderReport.readText())

        // Swap to distinctSeed2 while reusing Configuration Cache!
        ctrlFile.writeText("""{"seed": $distinctSeed2}""")
        val run2 = GradleRunner.create().withProjectDir(projDir).withPluginClasspath().withArguments(args).build()
        assertTrue(run2.output.contains("Reusing configuration cache."), run2.output)
        assertEquals(expectedSeed2, parseTaskOrderPaths(orderReport), run2.output)
        assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=true"), orderReport.readText())
        assertTrue(headersOf(orderReport).contains("# rewind task order seed=$distinctSeed2"), orderReport.readText())

        // Empty JSON {} and {"order":[]} MUST be rejected in both non-strict and strict modes
        for (badJson in listOf("{}", """{"order": []}""")) {
            val badFile = File(projDir, "bad-ctrl.json").apply { writeText(badJson) }

            GradleRunner.create()
                .withProjectDir(projDir)
                .withPluginClasspath()
                .withArguments(
                    ":subA:work", ":subB:work",
                    "-Prewind.taskOrderControlFile=${badFile.absolutePath}",
                    "-Prewind.strictTaskOrder=false",
                    "--parallel",
                    "--max-workers=2"
                )
                .build()
            assertTrue(
                headersOf(orderReport).contains("# rewind taskOrderEnforced=false"),
                "Expected taskOrderEnforced=false for $badJson:\n${orderReport.readText()}"
            )

            val strictFail = GradleRunner.create()
                .withProjectDir(projDir)
                .withPluginClasspath()
                .withArguments(
                    ":subA:work", ":subB:work",
                    "-Prewind.taskOrderControlFile=${badFile.absolutePath}",
                    "-Prewind.strictTaskOrder=true",
                    "--parallel",
                    "--max-workers=2"
                )
                .buildAndFail()
            assertFalse(strictFail.output.contains("RAN :subA:work"), strictFail.output)
            assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=false"), orderReport.readText())
        }
    }

    // -------------------------------------------------------------------------
    // K-GBN-09: Unenforced failures (config failure / strict gate failure before
    //           target ran) must not be classified as task-order flakes.
    // -------------------------------------------------------------------------

    @Test
    fun `K-GBN-09 unenforced failures are reported separately and never classified as task-order flakes`(
        @TempDir tempDir: File
    ) {
        val project = ProjectBuilder.builder().withProjectDir(tempDir).build()
        val task = project.tasks.register("checkBuildUnit", RewindCheckBuildTask::class.java).get()

        val enforcedPass = RewindCheckBuildTask.SeedRun(
            seed = 0L,
            passed = true,
            exitCode = 0,
            taskOrder = listOf(":producer", ":consumer"),
            errorSummary = null,
            orderEnforced = true
        )
        val configFailUnenforced = RewindCheckBuildTask.SeedRun(
            seed = 1L,
            passed = false,
            exitCode = 1,
            taskOrder = emptyList(),
            errorSummary = "Could not configure root project",
            orderEnforced = false,
            seedOrderNotEnforcedReason = "missing_task_order_report"
        )
        val strictGateFailUnenforced = RewindCheckBuildTask.SeedRun(
            seed = 2L,
            passed = false,
            exitCode = 1,
            taskOrder = listOf(":consumer"),
            errorSummary = "Strict task ordering could not be enforced",
            orderEnforced = false,
            orderViolations = listOf(":consumer: no_planned_tasks_registered")
        )
        val enforcedFail = RewindCheckBuildTask.SeedRun(
            seed = 3L,
            passed = false,
            exitCode = 1,
            taskOrder = listOf(":consumer"),
            errorSummary = "consumer failed: missing file",
            orderEnforced = true
        )

        // 1. computeConflictingPairs ignores unenforced failing runs
        assertTrue(
            RewindCheckBuildTask.computeConflictingPairs(
                listOf(enforcedPass),
                listOf(configFailUnenforced, strictGateFailUnenforced)
            ).isEmpty()
        )
        val pairsWithMixed = RewindCheckBuildTask.computeConflictingPairs(
            listOf(enforcedPass),
            listOf(configFailUnenforced, strictGateFailUnenforced, enforcedFail)
        )
        assertEquals(1, pairsWithMixed.size)
        assertEquals(":producer", pairsWithMixed[0].earlierInPass)
        assertEquals(":consumer", pairsWithMixed[0].laterInPass)
        assertEquals(1, pairsWithMixed[0].failingCount)

        // 2. formatFlakinessJson reports unenforced failure separately as inconclusive (never flaky=true)
        val inconclusiveJson = RewindJson.asObject(
            RewindJson.parse(
                task.formatFlakinessJson(
                    buildTasks = listOf("producer", "consumer"),
                    baseSeed = 0L,
                    runs = listOf(enforcedPass, configFailUnenforced, strictGateFailUnenforced),
                    flaky = true,
                    conflictingPairs = emptyList()
                )
            )
        )
        assertEquals("inconclusive", RewindJson.asString(inconclusiveJson["status"]))
        assertFalse(RewindJson.asBoolean(inconclusiveJson["flaky"]))
        assertEquals(0, RewindJson.asInt(inconclusiveJson["enforced_failed"]))
        assertEquals(2, RewindJson.asInt(inconclusiveJson["unenforced_failed"]))
        assertEquals(
            listOf(1L, 2L),
            RewindJson.asArray(inconclusiveJson["unenforced_failed_seeds"]).map { (it as Number).toLong() }
        )

        // 2b. With enforced pass + enforced fail + unenforced fail, flaky=true and conflicting pairs only use enforced fail
        val mixedFlakyJson = RewindJson.asObject(
            RewindJson.parse(
                task.formatFlakinessJson(
                    buildTasks = listOf("producer", "consumer"),
                    baseSeed = 0L,
                    runs = listOf(enforcedPass, configFailUnenforced, enforcedFail),
                    flaky = true,
                    conflictingPairs = pairsWithMixed
                )
            )
        )
        assertEquals("flaky", RewindJson.asString(mixedFlakyJson["status"]))
        assertTrue(RewindJson.asBoolean(mixedFlakyJson["flaky"]))
        assertEquals(1, RewindJson.asInt(mixedFlakyJson["enforced_failed"]))
        assertEquals(1, RewindJson.asInt(mixedFlakyJson["unenforced_failed"]))
        assertEquals(1, RewindJson.asArray(mixedFlakyJson["conflicting_task_pairs"]).size)

        // 3. End-to-end Gradle TestKit rewindCheckBuild: seed 0 enforced pass, seed 1 config failure
        val projDir = File(tempDir, "e2e-checkbuild").apply { mkdirs() }
        File(projDir, "settings.gradle.kts").writeText("rootProject.name = \"kgbn09-e2e\"\n")
        File(projDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }
            """.trimIndent() + "\n"
        )
        File(projDir, "gradlew").apply {
            writeText(
                """
                #!/usr/bin/env sh
                SEED=""
                for arg in "${'$'}@"; do
                  case "${'$'}arg" in
                    -Prewind.taskOrderSeed=*) SEED="${'$'}{arg#-Prewind.taskOrderSeed=}" ;;
                  esac
                done
                if [ "${'$'}SEED" = "0" ]; then
                  mkdir -p build/reports/rewind
                  cat > build/reports/rewind/task-order.txt << 'EOF'
                # rewind task order seed=0
                # rewind taskOrderEnforced=true
                :producer	Success
                :consumer	Success
                EOF
                  exit 0
                fi
                echo "* What went wrong:"
                echo "A problem occurred evaluating root project."
                echo "> Simulated configuration failure on seed ${'$'}SEED"
                exit 1
                """.trimIndent() + "\n"
            )
            setExecutable(true)
        }

        val checkBuildFail = GradleRunner.create()
            .withProjectDir(projDir)
            .withPluginClasspath()
            .withArguments(
                "rewindCheckBuild",
                "-Prewind.buildTasks=producer,consumer",
                "-Prewind.seeds=2"
            )
            .buildAndFail()
        assertTrue(checkBuildFail.output.contains("inconclusive/harness failure"), checkBuildFail.output)

        val reportFile = File(projDir, "build/reports/rewind/build-flakiness.json")
        assertTrue(reportFile.isFile, checkBuildFail.output)
        val report = RewindJson.asObject(RewindJson.parse(reportFile.readText()))
        assertEquals("inconclusive", RewindJson.asString(report["status"]), reportFile.readText())
        assertFalse(RewindJson.asBoolean(report["flaky"]), reportFile.readText())
        assertTrue(RewindJson.asArray(report["conflicting_task_pairs"]).isEmpty(), reportFile.readText())
        assertEquals(1, RewindJson.asInt(report["passed"]), reportFile.readText())
        assertEquals(0, RewindJson.asInt(report["enforced_failed"]), reportFile.readText())
        assertEquals(1, RewindJson.asInt(report["unenforced_failed"]), reportFile.readText())
        assertEquals(
            listOf(1L),
            RewindJson.asArray(report["unenforced_failed_seeds"]).map { (it as Number).toLong() },
            reportFile.readText()
        )
    }

    // -------------------------------------------------------------------------
    // K-GBN-10: Bundled JAR extraction verifies SHA-256 digest instead of trusting mtime.
    // -------------------------------------------------------------------------

    @Test
    fun `K-GBN-10 resolveBundledJar replaces mismatched jar even with newer mtime and uses content-addressed fallback`(
        @TempDir tempDir: File
    ) {
        val resourceBytes = RewindPlugin::class.java.getResourceAsStream("/rewind-agent-all.jar")?.use {
            it.readBytes()
        }
        assertNotNull(resourceBytes, "Expected /rewind-agent-all.jar on plugin classpath")
        val expectedSha = sha256Hex(resourceBytes!!)

        // 1. Pre-populate primary .gradle/rewind/rewind-agent-all.jar with stale/wrong bytes AND future mtime
        val rootDir = File(tempDir, "repo-primary").apply { mkdirs() }
        val primaryTarget = File(rootDir, ".gradle/rewind/rewind-agent-all.jar").apply {
            parentFile.mkdirs()
            writeBytes("newer-version-agent-bytes".toByteArray(StandardCharsets.UTF_8))
            setLastModified(System.currentTimeMillis() + 86_400_000L)
        }
        val resolvedPrimary = RewindPlugin.resolveBundledJar(
            rootDir = rootDir,
            resourcePath = "/rewind-agent-all.jar",
            fileName = "rewind-agent-all.jar"
        )
        assertNotNull(resolvedPrimary)
        assertEquals(primaryTarget.canonicalFile, resolvedPrimary!!.canonicalFile)
        assertEquals(
            expectedSha,
            sha256Hex(resolvedPrimary.readBytes()),
            "Existing JAR with mismatched digest and newer mtime must be replaced"
        )

        // 2. When .gradle/rewind is blocked, fallback path is content-addressed by SHA-256
        val blockedRoot = File(tempDir, "repo-fallback").apply { mkdirs() }
        File(blockedRoot, ".gradle/rewind").apply {
            parentFile.mkdirs()
            writeText("not-a-directory")
        }
        val resolvedFallback = RewindPlugin.resolveBundledJar(
            rootDir = blockedRoot,
            resourcePath = "/rewind-agent-all.jar",
            fileName = "rewind-agent-all.jar"
        )
        assertNotNull(resolvedFallback)
        assertTrue(resolvedFallback!!.isFile)
        assertEquals(expectedSha, sha256Hex(resolvedFallback.readBytes()))
        assertTrue(
            resolvedFallback.parentFile.name == expectedSha,
            "Expected content-addressed fallback parent directory $expectedSha, got: ${resolvedFallback.absolutePath}"
        )
    }
}
