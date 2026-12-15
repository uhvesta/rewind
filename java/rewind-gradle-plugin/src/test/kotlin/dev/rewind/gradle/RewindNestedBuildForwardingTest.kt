package dev.rewind.gradle

import org.gradle.testkit.runner.GradleRunner
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNull
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import java.io.File

/**
 * F-BUILD-22: nested builds of rewindCheckBuild/rewindAuditBuild/... receive the outer -P/-D/--offline,
 * the failure summary never returns a "* Try:" hint, and identical failures on every seed are a harness error.
 */
class RewindNestedBuildForwardingTest {

    @Test
    fun `computeForwarding forwards user properties and withholds rewind and sensitive keys`() {
        val fwd = RewindNestedBuildSupport.computeForwarding(
            projectProperties = mapOf(
                "inj" to "envinput",
                "release" to "true",
                "rewind.seeds" to "3",
                "mavenCentralPassword" to "hunter2",
                "apiToken" to "abc"
            ),
            systemProperties = mapOf("env" to "ci", "rewind.pluginJar" to "/p.jar", "signing.secretKeyRingFile" to "/k"),
            offline = true
        )
        assertEquals(listOf("-Denv=ci", "-Pinj=envinput", "-Prelease=true", "--offline"), fwd.args)
        assertEquals(listOf("apiToken", "mavenCentralPassword", "signing.secretKeyRingFile"), fwd.withheldKeys)
        assertFalse(fwd.args.any { it.contains("hunter2") || it.contains("rewind.") }, "${fwd.args}")

        val none = RewindNestedBuildSupport.computeForwarding(emptyMap(), emptyMap(), offline = false)
        assertEquals(emptyList<String>(), none.args)
        assertEquals(emptyList<String>(), none.withheldKeys)
    }

    @Test
    fun `formatCommand never shows user property values but keeps rewind arguments readable`() {
        val fwd = RewindNestedBuildSupport.computeForwarding(
            projectProperties = mapOf("repoUser" to "alice", "nexus.url" to "https://u:pw@host/r", "deployToken" to "t0k"),
            systemProperties = mapOf("http.proxyUser" to "bob"),
            offline = false
        )
        assertFalse(fwd.args.any { it.contains("t0k") }, "sensitive key must not be forwarded: ${fwd.args}")
        assertEquals(listOf("deployToken"), fwd.withheldKeys)
        val cmd = listOf("./gradlew", "genConfig", "-Drewind.pluginJar=/p.jar") + fwd.args +
            listOf("-Prewind.taskOrderSeed=3", "--console=plain")
        val shown = RewindNestedBuildSupport.formatCommand(cmd)
        for (secret in listOf("alice", "u:pw", "bob", "t0k")) {
            assertFalse(shown.contains(secret), "value '$secret' leaked into: $shown")
        }
        assertEquals(
            "./gradlew genConfig -Drewind.pluginJar=/p.jar -Dhttp.proxyUser=<forwarded> " +
                "-Pnexus.url=<forwarded> -PrepoUser=<forwarded> -Prewind.taskOrderSeed=3 --console=plain",
            shown
        )
    }

    @Test
    fun `buildChildGradleBaseCommand appends forwarded args`() {
        val cmd = RewindTaskSupport.buildChildGradleBaseCommand(
            gradleCmd = "./gradlew",
            tasks = listOf("genConfig"),
            initScripts = listOf("/init.gradle.kts"),
            pluginJar = null,
            noDaemon = true,
            maxWorkers = 2,
            forwardedArgs = listOf("-Pinj=envinput", "--offline")
        )
        assertEquals(
            listOf("./gradlew", "genConfig", "-I", "/init.gradle.kts", "--no-daemon", "--max-workers=2", "-Pinj=envinput", "--offline"),
            cmd
        )
    }

    @Test
    fun `failure summary is bounded by the next section and never returns the Try hint`() {
        val taskNotFound = """
            FAILURE: Build failed with an exception.

            * What went wrong:
            Task 'genConfig' not found in root project 'disruptor'.

            * Try:
            > Run gradlew tasks to get a list of available tasks.
            > For more on name expansion, please refer to https://docs.gradle.org/8.10/userguide/command_line_interface.html#sec:name_abbreviation in the Gradle documentation.
            > Run with --stacktrace option to get the stack trace.

            BUILD FAILED in 1s
        """.trimIndent()
        assertEquals(
            "Task 'genConfig' not found in root project 'disruptor'.",
            RewindNestedBuildSupport.extractFailureSummary(taskNotFound)
        )
        assertEquals(
            "Task 'genConfig' not found in root project 'disruptor'.",
            RewindTaskSupport.extractFailureLine(taskNotFound)
        )

        val withCause = """
            * What went wrong:
            Execution failed for task ':consumer'.
            > consumer: build-info.properties missing

            * Try:
            > Run with --info or --debug option to get more log output.
        """.trimIndent()
        assertEquals(
            "Execution failed for task ':consumer'. > consumer: build-info.properties missing",
            RewindNestedBuildSupport.extractFailureSummary(withCause)
        )

        val long = "* What went wrong:\n" + "x".repeat(500) + "\n* Try:\n> hint"
        val capped = RewindNestedBuildSupport.extractFailureSummary(long)!!
        assertEquals(300, capped.length)
        assertTrue(capped.endsWith("..."))

        assertEquals("> boom", RewindNestedBuildSupport.extractFailureSummary("> Task :a FAILED\n> boom\n"))
    }

    @Test
    fun `uniformFailure classifies identical failures on every seed as a harness error`() {
        fun run(seed: Long, passed: Boolean, err: String?) =
            RewindCheckBuildTask.SeedRun(seed, passed, if (passed) 0 else 1, emptyList(), err)
        val notFound = "Task 'genConfig' not found in root project 'x'."
        assertEquals(notFound, RewindNestedBuildSupport.uniformFailure(listOf(run(0, false, notFound), run(1, false, notFound))))
        assertNull(RewindNestedBuildSupport.uniformFailure(listOf(run(0, true, null), run(1, false, notFound))))
        assertNull(RewindNestedBuildSupport.uniformFailure(listOf(run(0, false, "a"), run(1, false, "b"))))
        assertNull(RewindNestedBuildSupport.uniformFailure(emptyList()))
    }

    private fun writeProject(projectDir: File, gradlewBody: String) {
        File(projectDir, "gradlew").apply {
            writeText("#!/usr/bin/env sh\n$gradlewBody\n")
            setExecutable(true)
        }
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"nested-forward-test\"")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                id("dev.rewind.jvm")
            }
            """.trimIndent()
        )
    }

    @Test
    fun `rewindCheckBuild forwards outer -P -D and offline and names withheld sensitive keys`(@TempDir projectDir: File) {
        val captured = File(projectDir, "child-args.txt")
        writeProject(
            projectDir,
            """
            printf '%s\n' "$@" > "${captured.absolutePath}"
            mkdir -p build/reports/rewind
            printf '# rewind task order seed=0\n:genConfig\tSuccess\n' > build/reports/rewind/task-order.txt
            """.trimIndent()
        )

        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "rewindCheckBuild",
                "-Prewind.buildTasks=genConfig",
                "-Prewind.seeds=1",
                "-Pinj=envinput",
                "-Denv=ci",
                "-PsigningPassword=hunter2",
                "--offline"
            )
            .build()

        val childArgs = captured.readLines()
        assertTrue(childArgs.contains("-Pinj=envinput"), "child args: $childArgs")
        assertTrue(childArgs.contains("-Denv=ci"), "child args: $childArgs")
        assertTrue(childArgs.contains("--offline"), "child args: $childArgs")
        assertFalse(childArgs.any { it.contains("hunter2") || it.contains("signingPassword") }, "child args: $childArgs")
        assertFalse(childArgs.any { it.startsWith("-Prewind.seeds") || it.startsWith("-Prewind.buildTasks") }, "child args: $childArgs")
        assertTrue(childArgs.contains("-Prewind.taskOrderSeed=0"), "child args: $childArgs")
        assertTrue(
            result.output.contains("[rewind] rewindCheckBuild: not forwarding sensitive properties to nested builds: signingPassword"),
            result.output
        )
    }

    @Test
    fun `rewindCheckBuild reports harness_error when every seed fails the same way`(@TempDir projectDir: File) {
        writeProject(
            projectDir,
            """
            echo "FAILURE: Build failed with an exception."
            echo
            echo "* What went wrong:"
            echo "Task 'genConfig' not found in root project 'nested-forward-test'."
            echo
            echo "* Try:"
            echo "> Run gradlew tasks to get a list of available tasks."
            exit 1
            """.trimIndent()
        )

        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "rewindCheckBuild", "-Prewind.buildTasks=genConfig", "-Prewind.seeds=2",
                "-PrepoUser=alice-not-a-secret-name", "-PsigningPassword=hunter2"
            )
            .buildAndFail()

        assertTrue(result.output.contains("harness_error"), result.output)
        assertTrue(result.output.contains("Nested error: Task 'genConfig' not found"), result.output)
        assertTrue(result.output.contains("Nested command: "), result.output)
        assertTrue(result.output.contains("-PrepoUser=<forwarded>"), result.output)
        assertTrue(result.output.contains("-Prewind.taskOrderSeed=1"), result.output)
        // Values of forwarded (innocuous-name) and withheld (sensitive-name) properties appear nowhere.
        assertFalse(result.output.contains("alice-not-a-secret-name"), result.output)
        assertFalse(result.output.contains("hunter2"), result.output)
        assertFalse(result.output.contains("detected build failures"), result.output)

        val reportText = File(projectDir, "build/reports/rewind/build-flakiness.json").readText()
        assertFalse(reportText.contains("alice-not-a-secret-name"), reportText)
        assertFalse(reportText.contains("hunter2"), reportText)
        assertTrue(reportText.contains("-PrepoUser=<forwarded>"), reportText)
        val report = RewindJson.asObject(RewindJson.parse(reportText))
        assertEquals("harness_error", RewindJson.asString(report["status"]))
        assertEquals(
            "Task 'genConfig' not found in root project 'nested-forward-test'.",
            RewindJson.asString(report["harness_error"])
        )
    }

    @Test
    fun `parseTaskOrderReport parses taskOrderEnforced and violation headers and classifies unenforced runs separately`(@TempDir tempDir: File) {
        val unenforcedFile = File(tempDir, "unenforced.txt").apply {
            writeText(
                """
                # rewind task order seed=11
                # rewind seedOrderNotEnforced=no_planned_tasks_registered
                # rewind taskOrderEnforced=false
                # rewind orderViolations=1
                # rewind orderViolation=:subA:work: seeded task order (seed=11) could not be enforced
                :subA:work	Executed
                :subB:work	Executed
                """.trimIndent() + "\n"
            )
        }
        val parsedUnenforced = RewindCheckBuildTask.parseTaskOrderReport(unenforcedFile)
        assertEquals(listOf(":subA:work", ":subB:work"), parsedUnenforced.taskOrder)
        assertFalse(parsedUnenforced.orderEnforced)
        assertEquals("no_planned_tasks_registered", parsedUnenforced.seedOrderNotEnforcedReason)
        assertEquals(
            listOf(":subA:work: seeded task order (seed=11) could not be enforced"),
            parsedUnenforced.orderViolations
        )

        val violationOnlyFile = File(tempDir, "violation-only.txt").apply {
            writeText(
                """
                # rewind task order seed=12
                # rewind orderViolation=:subB:work: idle_frontier_release
                :subB:work	Executed
                """.trimIndent() + "\n"
            )
        }
        val parsedViolationOnly = RewindCheckBuildTask.parseTaskOrderReport(violationOnlyFile)
        assertFalse(parsedViolationOnly.orderEnforced)
        assertEquals(listOf(":subB:work: idle_frontier_release"), parsedViolationOnly.orderViolations)

        val enforcedFile = File(tempDir, "enforced.txt").apply {
            writeText(
                """
                # rewind task order seed=13
                # rewind taskOrderEnforced=true
                :subA:work	Executed
                """.trimIndent() + "\n"
            )
        }
        val parsedEnforced = RewindCheckBuildTask.parseTaskOrderReport(enforcedFile)
        assertTrue(parsedEnforced.orderEnforced)
        assertEquals(listOf(":subA:work"), parsedEnforced.taskOrder)

        val runs = listOf(
            RewindCheckBuildTask.SeedRun(0L, true, 0, listOf(":a", ":b"), null, orderEnforced = true),
            RewindCheckBuildTask.SeedRun(
                1L,
                true,
                0,
                listOf(":a", ":b"),
                null,
                orderEnforced = false,
                orderViolations = listOf(":a: no_planned_tasks_registered"),
                seedOrderNotEnforcedReason = "no_planned_tasks_registered"
            ),
            RewindCheckBuildTask.SeedRun(2L, false, 1, listOf(":b"), "boom", orderEnforced = false)
        )
        val project = org.gradle.testfixtures.ProjectBuilder.builder().withProjectDir(tempDir).build()
        val task = project.tasks.register("checkBuildUnit", RewindCheckBuildTask::class.java).get()
        val json = RewindJson.asObject(
            RewindJson.parse(
                task.formatFlakinessJson(
                    buildTasks = listOf(":a", ":b"),
                    baseSeed = 0L,
                    runs = runs,
                    flaky = true,
                    conflictingPairs = emptyList()
                )
            )
        )
        assertEquals(3, RewindJson.asInt(json["seeds_run"]))
        assertEquals(1, RewindJson.asInt(json["passed"]))
        assertEquals(1, RewindJson.asInt(json["unenforced"]))
        assertEquals(1, RewindJson.asInt(json["failed"]))
        assertEquals(listOf(1L), RewindJson.asArray(json["unenforced_seeds"]).map { (it as Number).toLong() })

        val jsonRuns = RewindJson.asArray(json["runs"]).map { RewindJson.asObject(it) }
        assertEquals("passed", RewindJson.asString(jsonRuns[0]["classification"]))
        assertTrue(RewindJson.asBoolean(jsonRuns[0]["passed"]))
        assertEquals("unenforced", RewindJson.asString(jsonRuns[1]["classification"]))
        assertFalse(RewindJson.asBoolean(jsonRuns[1]["passed"]))
        assertTrue(RewindJson.asBoolean(jsonRuns[1]["build_passed"]))
        assertFalse(RewindJson.asBoolean(jsonRuns[1]["order_enforced"]))
        assertEquals("failed", RewindJson.asString(jsonRuns[2]["classification"]))

        // RewindHermeticityAuditor must also separate unenforcedSeeds and avoid reporting clean
        val hermJson = RewindJson.asObject(
            RewindJson.parse(
                RewindHermeticityAuditor.buildHermeticityReportJson(
                    mode = "audit_build",
                    buildTasks = listOf(":a"),
                    seeds = 2,
                    baseSeed = 0L,
                    taskOverlaps = emptyList(),
                    undeclaredOutputs = emptyList(),
                    cachePoisoningRisks = emptyList(),
                    cacheAudit = RewindHermeticityAuditor.emptyCacheAudit(),
                    nonReproducibleArtifacts = emptyList(),
                    orderDependentFailures = RewindHermeticityAuditor.OrderDependentSummary(
                        passedSeeds = emptyList(),
                        failedSeeds = emptyList(),
                        flaky = false,
                        conflictingTaskPairs = emptyList(),
                        runs = listOf(
                            RewindHermeticityAuditor.OrderRunRecord(
                                seed = 0L,
                                passed = false,
                                exitCode = 0,
                                errorSummary = null,
                                orderEnforced = false,
                                buildPassed = true,
                                orderViolations = listOf(":a: not enforced"),
                                seedOrderNotEnforcedReason = "no_planned_tasks_registered"
                            )
                        ),
                        unenforcedSeeds = listOf(0L)
                    )
                )
            )
        )
        assertEquals("inconclusive", RewindJson.asString(hermJson["status"]))
        val orderDep = RewindJson.asObject(hermJson["orderDependentFailures"])
        assertEquals(emptyList<Any?>(), RewindJson.asArray(orderDep["passedSeeds"]))
        assertEquals(listOf(0L), RewindJson.asArray(orderDep["unenforcedSeeds"]).map { (it as Number).toLong() })
    }

    @Test
    fun `rewindCheckBuild classifies unenforced taskOrderEnforced=false runs separately from passing runs`(@TempDir projectDir: File) {
        writeProject(
            projectDir,
            """
            mkdir -p build/reports/rewind
            cat > build/reports/rewind/task-order.txt << 'EOF'
            # rewind task order seed=0
            # rewind seedOrderNotEnforced=no_planned_tasks_registered
            # rewind taskOrderEnforced=false
            # rewind orderViolations=1
            # rewind orderViolation=:genConfig: seeded task order could not be enforced
            :genConfig	Executed
            EOF
            """.trimIndent()
        )

        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("rewindCheckBuild", "-Prewind.buildTasks=genConfig", "-Prewind.seeds=2")
            .build()

        assertTrue(result.output.contains("passed=0/2, unenforced=2/2, failed=0/2"), result.output)
        assertTrue(result.output.contains("reporting status=inconclusive"), result.output)

        val reportFile = File(projectDir, "build/reports/rewind/build-flakiness.json")
        assertTrue(reportFile.isFile, result.output)
        val report = RewindJson.asObject(RewindJson.parse(reportFile.readText()))
        assertEquals("inconclusive", RewindJson.asString(report["status"]), reportFile.readText())
        assertEquals(0, RewindJson.asInt(report["passed"]), reportFile.readText())
        assertEquals(2, RewindJson.asInt(report["unenforced"]), reportFile.readText())
        assertEquals(0, RewindJson.asInt(report["failed"]), reportFile.readText())
        assertEquals(listOf(0L, 1L), RewindJson.asArray(report["unenforced_seeds"]).map { (it as Number).toLong() })

        val runs = RewindJson.asArray(report["runs"]).map { RewindJson.asObject(it) }
        assertEquals(2, runs.size)
        for (r in runs) {
            assertFalse(RewindJson.asBoolean(r["passed"]), reportFile.readText())
            assertTrue(RewindJson.asBoolean(r["build_passed"]), reportFile.readText())
            assertFalse(RewindJson.asBoolean(r["order_enforced"]), reportFile.readText())
            assertEquals("unenforced", RewindJson.asString(r["classification"]), reportFile.readText())
            assertEquals("no_planned_tasks_registered", RewindJson.asString(r["seed_order_not_enforced"]), reportFile.readText())
        }
    }

    @Test
    fun `parseTaskOrderReport marks missing and empty task-order reports as orderEnforced=false and inconclusive`(@TempDir tempDir: File) {
        // 1. Unit tests: missing, empty, whitespace-only, and comment-only files
        val missing = File(tempDir, "missing-task-order.txt")
        val parsedMissing = RewindCheckBuildTask.parseTaskOrderReport(missing)
        assertFalse(parsedMissing.orderEnforced)
        assertTrue(parsedMissing.taskOrder.isEmpty())
        assertEquals("missing_task_order_report", parsedMissing.seedOrderNotEnforcedReason)

        val empty = File(tempDir, "empty-task-order.txt").apply { writeText("") }
        val parsedEmpty = RewindCheckBuildTask.parseTaskOrderReport(empty)
        assertFalse(parsedEmpty.orderEnforced)
        assertTrue(parsedEmpty.taskOrder.isEmpty())
        assertEquals("empty_task_order_report", parsedEmpty.seedOrderNotEnforcedReason)

        val whitespace = File(tempDir, "whitespace-task-order.txt").apply { writeText("   \n\t\n") }
        val parsedWhitespace = RewindCheckBuildTask.parseTaskOrderReport(whitespace)
        assertFalse(parsedWhitespace.orderEnforced)
        assertEquals("empty_task_order_report", parsedWhitespace.seedOrderNotEnforcedReason)

        val commentOnly = File(tempDir, "comment-only.txt").apply {
            writeText("# rewind task order seed=0\n")
        }
        val parsedCommentOnly = RewindCheckBuildTask.parseTaskOrderReport(commentOnly)
        assertFalse(parsedCommentOnly.orderEnforced)
        assertEquals("empty_task_order_report", parsedCommentOnly.seedOrderNotEnforcedReason)

        // 2. End-to-end rewindCheckBuild when child build produces no task-order.txt -> inconclusive (never clean)
        val missingProj = File(tempDir, "missing-report-proj").apply { mkdirs() }
        writeProject(missingProj, "echo 'child ok'")
        val missingRes = GradleRunner.create()
            .withProjectDir(missingProj)
            .withPluginClasspath()
            .withArguments("rewindCheckBuild", "-Prewind.buildTasks=genConfig", "-Prewind.seeds=2")
            .build()
        assertTrue(missingRes.output.contains("passed=0/2, unenforced=2/2, failed=0/2"), missingRes.output)
        val missingFlakiness = RewindJson.asObject(
            RewindJson.parse(File(missingProj, "build/reports/rewind/build-flakiness.json").readText())
        )
        assertEquals("inconclusive", RewindJson.asString(missingFlakiness["status"]))
        assertEquals(0, RewindJson.asInt(missingFlakiness["passed"]))
        assertEquals(2, RewindJson.asInt(missingFlakiness["unenforced"]))

        // 3. End-to-end rewindCheckBuild when child build writes an empty task-order.txt -> inconclusive
        val emptyProj = File(tempDir, "empty-report-proj").apply { mkdirs() }
        writeProject(
            emptyProj,
            """
            mkdir -p build/reports/rewind
            : > build/reports/rewind/task-order.txt
            """.trimIndent()
        )
        val emptyRes = GradleRunner.create()
            .withProjectDir(emptyProj)
            .withPluginClasspath()
            .withArguments("rewindCheckBuild", "-Prewind.buildTasks=genConfig", "-Prewind.seeds=2")
            .build()
        assertTrue(emptyRes.output.contains("passed=0/2, unenforced=2/2, failed=0/2"), emptyRes.output)
        val emptyFlakiness = RewindJson.asObject(
            RewindJson.parse(File(emptyProj, "build/reports/rewind/build-flakiness.json").readText())
        )
        assertEquals("inconclusive", RewindJson.asString(emptyFlakiness["status"]))
        assertEquals(0, RewindJson.asInt(emptyFlakiness["passed"]))
        assertEquals(2, RewindJson.asInt(emptyFlakiness["unenforced"]))
    }

    @Test
    fun `V-GBN-03 configuration cache reuse forwards current invocation system properties instead of stale snapshot`(
        @TempDir projectDir: File
    ) {
        val captured = File(projectDir, "child-args.txt")
        writeProject(
            projectDir,
            """
            printf '%s\n' "$@" > "${captured.absolutePath}"
            mkdir -p build/reports/rewind
            printf '# rewind task order seed=0\n:genConfig\tSuccess\n' > build/reports/rewind/task-order.txt
            """.trimIndent()
        )

        // Run 1: Store configuration cache with -DfixtureVariant=v1 and -DonlyRun1=one
        val run1 = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "rewindCheckBuild",
                "-Prewind.buildTasks=genConfig",
                "-Prewind.seeds=1",
                "-Pinj=envinput",
                "-DfixtureVariant=v1",
                "-DonlyRun1=one",
                "--offline",
                "--configuration-cache"
            )
            .build()
        assertTrue(run1.output.contains("Configuration cache entry stored."), run1.output)
        val args1 = captured.readLines()
        assertTrue(args1.contains("-DfixtureVariant=v1"), "Run 1 child args: $args1")
        assertTrue(args1.contains("-DonlyRun1=one"), "Run 1 child args: $args1")
        assertTrue(args1.contains("-Pinj=envinput"), "Run 1 child args: $args1")
        assertTrue(args1.contains("--offline"), "Run 1 child args: $args1")

        // Run 2: Reuse configuration cache with -DfixtureVariant=v2 and -DonlyRun2=two
        val run2 = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "rewindCheckBuild",
                "-Prewind.buildTasks=genConfig",
                "-Prewind.seeds=1",
                "-Pinj=envinput",
                "-DfixtureVariant=v2",
                "-DonlyRun2=two",
                "--offline",
                "--configuration-cache"
            )
            .build()
        assertTrue(run2.output.contains("Reusing configuration cache."), run2.output)
        val args2 = captured.readLines()
        assertTrue(args2.contains("-DfixtureVariant=v2"), "Run 2 must forward live -DfixtureVariant=v2: $args2")
        assertTrue(args2.contains("-DonlyRun2=two"), "Run 2 must forward new -DonlyRun2=two: $args2")
        assertFalse(args2.contains("-DfixtureVariant=v1"), "Run 2 must NOT forward obsolete -DfixtureVariant=v1: $args2")
        assertFalse(args2.contains("-DonlyRun1=one"), "Run 2 must NOT forward removed -DonlyRun1=one: $args2")
        assertTrue(args2.contains("-Pinj=envinput"), "Run 2 child args: $args2")
        assertTrue(args2.contains("--offline"), "Run 2 child args: $args2")

        // Run 3: Reuse configuration cache with NO -DfixtureVariant and NO -DonlyRun2 (keeping --offline)
        val run3 = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "rewindCheckBuild",
                "-Prewind.buildTasks=genConfig",
                "-Prewind.seeds=1",
                "-Pinj=envinput",
                "--offline",
                "--configuration-cache"
            )
            .build()
        assertTrue(run3.output.contains("Reusing configuration cache."), run3.output)
        val args3 = captured.readLines()
        assertFalse(args3.any { it.contains("fixtureVariant") }, "Run 3 must NOT forward removed fixtureVariant: $args3")
        assertFalse(args3.any { it.contains("onlyRun") }, "Run 3 must NOT forward removed onlyRun*: $args3")
        assertTrue(args3.contains("-Pinj=envinput"), "Run 3 child args: $args3")
        assertTrue(args3.contains("--offline"), "Run 3 child args: $args3")

        // Run 4: Changing --offline invalidates CC cleanly and stops forwarding --offline
        val run4 = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "rewindCheckBuild",
                "-Prewind.buildTasks=genConfig",
                "-Prewind.seeds=1",
                "-Pinj=envinput",
                "--configuration-cache"
            )
            .build()
        val args4 = captured.readLines()
        assertFalse(args4.contains("--offline"), "Run 4 must NOT forward removed --offline: $args4")
        assertTrue(args4.contains("-Pinj=envinput"), "Run 4 child args: $args4")
    }

    @Test
    fun `W-GBN-01 configure and forwardedArgs handle live and custom StartParameter references cleanly`(
        @TempDir projectDir: File
    ) {
        val project = org.gradle.testfixtures.ProjectBuilder.builder().withProjectDir(projectDir).build()
        val task = project.tasks.register("nestedCheck", RewindCheckBuildTask::class.java).get()

        project.gradle.startParameter.projectProperties = mapOf("projProp" to "fromProj")
        project.gradle.startParameter.systemPropertiesArgs = mapOf("sysProp" to "fromSys")
        project.gradle.startParameter.isOffline = true
        RewindNestedBuildSupport.configure(task, project.gradle.startParameter)

        val liveArgs = RewindNestedBuildSupport.forwardedArgs(task)
        assertEquals(listOf("-DsysProp=fromSys", "-PprojProp=fromProj", "--offline"), liveArgs)

        val customSp = org.gradle.StartParameter().apply {
            projectProperties = mapOf("customProp" to "customVal")
            systemPropertiesArgs = mapOf("customSys" to "sysVal")
            isOffline = false
        }
        RewindNestedBuildSupport.configure(task, customSp)
        val customArgs = RewindNestedBuildSupport.forwardedArgs(task)
        assertEquals(listOf("-DcustomSys=sysVal", "-PcustomProp=customVal"), customArgs)
    }
}
