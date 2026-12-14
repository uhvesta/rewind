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

class WaveOCarbonFixesTest {

    private fun headersOf(orderFile: File): List<String> {
        assertTrue(orderFile.isFile, "Expected task-order.txt at ${orderFile.absolutePath}")
        return orderFile.readLines().map { it.trim() }.filter { it.startsWith("#") }
    }

    private fun parseTaskOrderPaths(orderFile: File): List<String> {
        assertTrue(orderFile.isFile, "Expected task-order.txt at ${orderFile.absolutePath}")
        return orderFile.readLines()
            .map { it.trim() }
            .filter { it.isNotEmpty() && !it.startsWith("#") }
            .mapNotNull { line -> line.substringBefore('\t').trim().takeIf { it.isNotEmpty() } }
    }

    // -------------------------------------------------------------------------
    // O-GBN-01: Late whenReady output declarations must be included in stale
    //           output cleanup across non-CC, CC store, and CC reuse, and
    //           incomplete capture/coverage must fail strict cleanStaleOutputs.
    // -------------------------------------------------------------------------

    @Test
    fun `O-GBN-01 late whenReady output declarations are cleaned under non-CC and CC store and reuse`(
        @TempDir tempDir: File
    ) {
        fun setupProject(dir: File) {
            dir.mkdirs()
            File(dir, "settings.gradle.kts").writeText("rootProject.name = \"ogbn01-late-whenready\"\n")
            File(dir, "in.txt").writeText("v1\n")
            File(dir, "build.gradle.kts").writeText(
                """
                plugins { id("dev.rewind.jvm") }

                val lateFile = layout.buildDirectory.file("late.txt")
                val lateDir = layout.buildDirectory.dir("late-dir")
                val inputMarker = layout.projectDirectory.file("in.txt")

                tasks.register("producer") {
                    inputs.file(inputMarker)
                    val outFileProp = lateFile
                    val outDirProp = lateDir
                    doLast {
                        val f = outFileProp.get().asFile
                        f.parentFile.mkdirs()
                        f.writeText("produced-late-file\n")
                        val d = outDirProp.get().asFile
                        d.mkdirs()
                        d.resolve("item.txt").writeText("produced-late-dir-item\n")
                        println("RAN :producer")
                    }
                }

                tasks.register("consumer") {
                    val checkFileProp = lateFile
                    val checkDirProp = lateDir
                    doLast {
                        println("CONSUMER_LATE_FILE_EXISTS=" + checkFileProp.get().asFile.exists())
                        println("CONSUMER_LATE_DIR_FILE_EXISTS=" + checkDirProp.get().asFile.resolve("item.txt").exists())
                        println("RAN :consumer")
                    }
                }

                // Register late taskGraph.whenReady inside projectsEvaluated so it runs strictly AFTER
                // RewindPlugin's own taskGraph.whenReady callback.
                gradle.projectsEvaluated {
                    gradle.taskGraph.whenReady {
                        allTasks.firstOrNull { it.path == ":producer" }?.let { t ->
                            t.outputs.file(lateFile)
                            t.outputs.dir(lateDir)
                        }
                    }
                }
                """.trimIndent() + "\n"
            )
        }

        fun seedStaleOutputs(dir: File) {
            val lateFile = File(dir, "build/late.txt")
            lateFile.parentFile.mkdirs()
            lateFile.writeText("stale-late-file\n")
            val lateDirItem = File(dir, "build/late-dir/item.txt")
            lateDirItem.parentFile.mkdirs()
            lateDirItem.writeText("stale-late-dir-item\n")
        }

        // 1. Non-CC (--no-configuration-cache) across normal Level 2 and isolatedOrderGate
        for (useIso in listOf(false, true)) {
            val nonCcDir = File(tempDir, "noncc-iso-$useIso")
            setupProject(nonCcDir)
            seedStaleOutputs(nonCcDir)
            val orderReport = File(nonCcDir, "build/reports/rewind/task-order.txt")

            val args = buildList {
                add("consumer")
                add("producer")
                add("--no-configuration-cache")
                add("--rerun-tasks")
                add("--max-workers=2")
                if (useIso) add("-Prewind.isolatedOrderGate=true")
                add("-Prewind.taskOrder=:consumer,:producer")
                add("-Prewind.cleanStaleOutputs=true")
                add("-Prewind.strictCleanStaleOutputs=true")
            }
            val res = GradleRunner.create().withProjectDir(nonCcDir).withPluginClasspath().withArguments(args).build()
            assertTrue(res.output.contains("CONSUMER_LATE_FILE_EXISTS=false"), "Non-CC missed late file (iso=$useIso):\n${res.output}")
            assertTrue(res.output.contains("CONSUMER_LATE_DIR_FILE_EXISTS=false"), "Non-CC missed late dir (iso=$useIso):\n${res.output}")
            assertEquals(listOf(":consumer", ":producer"), parseTaskOrderPaths(orderReport), res.output)
            assertTrue(headersOf(orderReport).contains("# rewind cleanedStaleOutputs=2"), orderReport.readText())
            assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=true"), orderReport.readText())
        }

        // 2. Configuration Cache store AND reuse across Level 2, isolatedOrderGate, and Wave H CC autoSeed
        val modes = listOf(
            "level2" to listOf("-Prewind.taskOrder=:consumer,:producer"),
            "isolated" to listOf("-Prewind.isolatedOrderGate=true", "-Prewind.taskOrder=:consumer,:producer"),
            "autoseed" to emptyList()
        )
        for ((modeName, extraArgs) in modes) {
            val ccDir = File(tempDir, "cc-$modeName")
            setupProject(ccDir)
            if (modeName == "autoseed") {
                File(ccDir, "gradle.properties").writeText("rewind.autoSeed=true\n")
            }
            seedStaleOutputs(ccDir)
            val orderReport = File(ccDir, "build/reports/rewind/task-order.txt")

            val ccRerunArgs = buildList {
                add("consumer")
                add("producer")
                add("--configuration-cache")
                add("--rerun-tasks")
                add("--max-workers=2")
                addAll(extraArgs)
                add("-Prewind.preserveCache=true")
                add("-Prewind.cleanStaleOutputs=true")
                add("-Prewind.strictCleanStaleOutputs=true")
            }

            // Run 1: CC store
            val storeRes = GradleRunner.create().withProjectDir(ccDir).withPluginClasspath().withArguments(ccRerunArgs).build()
            assertTrue(storeRes.output.contains("Configuration cache entry stored."), storeRes.output)
            if (modeName != "autoseed") {
                assertTrue(storeRes.output.contains("CONSUMER_LATE_FILE_EXISTS=false"), storeRes.output)
                assertTrue(storeRes.output.contains("CONSUMER_LATE_DIR_FILE_EXISTS=false"), storeRes.output)
            } else {
                // Even if producer ran first under autoSeed, cleaner itself logged removing both stale paths.
                assertTrue(
                    storeRes.output.contains("[rewind] cleanStaleOutputs: removed 2 stale output path(s)"),
                    storeRes.output
                )
            }
            assertTrue(headersOf(orderReport).contains("# rewind cleanedStaleOutputs=2"), orderReport.readText())
            assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=true"), orderReport.readText())

            // Run 2: CC reuse with --rerun-tasks (Run 1's :producer wrote build/late.txt and build/late-dir/item.txt)
            assertTrue(File(ccDir, "build/late.txt").isFile)
            assertTrue(File(ccDir, "build/late-dir/item.txt").isFile)
            val reuseRes = GradleRunner.create().withProjectDir(ccDir).withPluginClasspath().withArguments(ccRerunArgs).build()
            assertTrue(reuseRes.output.contains("Reusing configuration cache."), reuseRes.output)
            if (modeName != "autoseed") {
                assertTrue(reuseRes.output.contains("CONSUMER_LATE_FILE_EXISTS=false"), "CC reuse missed late file ($modeName):\n${reuseRes.output}")
                assertTrue(reuseRes.output.contains("CONSUMER_LATE_DIR_FILE_EXISTS=false"), "CC reuse missed late dir ($modeName):\n${reuseRes.output}")
            } else {
                assertTrue(
                    reuseRes.output.contains("[rewind] cleanStaleOutputs: removed 2 stale output path(s)"),
                    reuseRes.output
                )
            }
            assertTrue(headersOf(orderReport).contains("# rewind cleanedStaleOutputs=2"), orderReport.readText())
            assertTrue(headersOf(orderReport).contains("# rewind taskOrderEnforced=true"), orderReport.readText())

            // Run 3: CC reuse WITHOUT --rerun-tasks skips cleanup cleanly and keeps producer UP-TO-DATE
            val ccNoRerunArgs = ccRerunArgs.filter { it != "--rerun-tasks" }
            val noRerunRes = GradleRunner.create().withProjectDir(ccDir).withPluginClasspath().withArguments(ccNoRerunArgs).build()
            assertTrue(noRerunRes.output.contains("Reusing configuration cache."), noRerunRes.output)
            assertEquals(TaskOutcome.UP_TO_DATE, noRerunRes.task(":producer")?.outcome, noRerunRes.output)
            assertTrue(
                noRerunRes.output.contains("[rewind] cleanStaleOutputs: skipped because --rerun-tasks is not set"),
                noRerunRes.output
            )
            assertTrue(File(ccDir, "build/late.txt").isFile)
        }
    }

    @Test
    fun `O-GBN-01 incomplete output capture and uncaptured beforeTask outputs fail strict cleanStaleOutputs`(
        @TempDir tempDir: File
    ) {
        // 1. Unit check: buildCleanPlan records captureErrors instead of silently returning empty outputs
        val unitDir = File(tempDir, "unit-incomplete").apply { mkdirs() }
        val unitProj = ProjectBuilder.builder().withProjectDir(unitDir).build()
        val brokenTask = unitProj.tasks.register("broken") {
            outputs.files(unitProj.providers.provider {
                throw IllegalStateException("boom-resolving-outputs")
                @Suppress("UNREACHABLE_CODE")
                unitProj.files()
            })
        }.get()
        val plan = RewindStaleOutputCleaner.buildCleanPlan(listOf(brokenTask))
        assertEquals(1, plan.taskCount)
        assertTrue(plan.captureErrors.isNotEmpty(), "Expected captureErrors when outputs.files fails")
        val roundTripped = RewindStaleOutputCleaner.deserializeCleanPlan(
            RewindStaleOutputCleaner.serializeCleanPlan(plan)
        )!!
        assertEquals(plan.captureErrors, roundTripped.captureErrors)
        assertEquals(listOf(":broken"), roundTripped.entries.map { it.taskPath })

        val token = "ogbn01-unit-capture-error"
        val svc = RewindStaleOutputCleaner.registerService(
            project = unitProj,
            token = token,
            protectedDir = File(unitProj.layout.buildDirectory.get().asFile, "reports/rewind"),
            rootProjectDir = unitDir,
            rerunTasks = true,
            cleanPlanJson = unitProj.providers.provider { RewindStaleOutputCleaner.serializeCleanPlan(plan) },
            strictClean = true
        ).get()
        val strictEx = assertThrows(GradleException::class.java) {
            svc.cleanOnce(executionRerunTasks = true)
        }
        assertTrue(
            strictEx.message?.contains("Strict cleanStaleOutputs was incomplete") == true,
            strictEx.message
        )
        assertTrue(RewindStaleOutputCleaner.takeIncompleteReason(token) != null)

        // 2. End-to-end TestKit: output declared in taskGraph.beforeTask (after rewindCleanStaleOutputs ran)
        //    is caught at execution time before the task body executes.
        val e2eDir = File(tempDir, "e2e-before-task").apply { mkdirs() }
        File(e2eDir, "settings.gradle.kts").writeText("rootProject.name = \"ogbn01-before-task\"\n")
        File(e2eDir, "build.gradle.kts").writeText(
            """
            plugins { id("dev.rewind.jvm") }

            val tooLateFile = layout.buildDirectory.file("too-late.txt")
            tasks.register("producer") {
                doLast {
                    println("RAN_PRODUCER_BODY")
                }
            }

            gradle.taskGraph.beforeTask(org.gradle.api.Action<Task> {
                if (path == ":producer") {
                    outputs.file(tooLateFile)
                }
            })
            """.trimIndent() + "\n"
        )
        val orderReport = File(e2eDir, "build/reports/rewind/task-order.txt")

        // Non-strict mode records incomplete cleanup and taskOrderEnforced=false
        for (useIso in listOf(false, true)) {
            val relaxedArgs = buildList {
                add("producer")
                add("--no-configuration-cache")
                add("--rerun-tasks")
                if (useIso) add("-Prewind.isolatedOrderGate=true")
                add("-Prewind.taskOrderSeed=5")
                add("-Prewind.cleanStaleOutputs=true")
                add("-Prewind.strictCleanStaleOutputs=false")
            }
            val relaxed = GradleRunner.create().withProjectDir(e2eDir).withPluginClasspath().withArguments(relaxedArgs).build()
            assertTrue(relaxed.output.contains("RAN_PRODUCER_BODY"), relaxed.output)
            val headers = headersOf(orderReport)
            assertTrue(headers.contains("# rewind cleanedStaleOutputs=incomplete"), orderReport.readText())
            assertTrue(headers.any { it.startsWith("# rewind cleanStaleOutputsIncomplete=") }, orderReport.readText())
            assertTrue(headers.contains("# rewind taskOrderEnforced=false"), orderReport.readText())
        }

        // Strict mode fails BEFORE :producer's body runs
        for (useIso in listOf(false, true)) {
            val strictArgs = buildList {
                add("producer")
                add("--no-configuration-cache")
                add("--rerun-tasks")
                if (useIso) add("-Prewind.isolatedOrderGate=true")
                add("-Prewind.taskOrderSeed=5")
                add("-Prewind.cleanStaleOutputs=true")
                add("-Prewind.strictCleanStaleOutputs=true")
            }
            val strictFail = GradleRunner.create().withProjectDir(e2eDir).withPluginClasspath().withArguments(strictArgs).buildAndFail()
            assertFalse(
                strictFail.output.contains("RAN_PRODUCER_BODY"),
                "Task body must not run when strict cleanStaleOutputs detects uncleaned output (iso=$useIso):\n${strictFail.output}"
            )
            assertTrue(
                strictFail.output.contains("Strict cleanStaleOutputs was incomplete"),
                "Expected strict incomplete error (iso=$useIso):\n${strictFail.output}"
            )
            val headers = headersOf(orderReport)
            assertTrue(headers.contains("# rewind cleanedStaleOutputs=incomplete"), orderReport.readText())
            assertTrue(headers.contains("# rewind taskOrderEnforced=false"), orderReport.readText())
        }
    }
}
