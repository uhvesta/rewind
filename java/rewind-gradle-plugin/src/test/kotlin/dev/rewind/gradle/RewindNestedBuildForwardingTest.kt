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
}
