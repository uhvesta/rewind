package dev.rewind.gradle

import org.gradle.testkit.runner.GradleRunner
import org.gradle.testkit.runner.TaskOutcome
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertTimeoutPreemptively
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.function.ThrowingSupplier
import org.junit.jupiter.api.io.TempDir
import java.io.File
import java.time.Duration

/**
 * Contract between `rewindCheck` and the `rewindjvm check` command line it builds. The fake
 * binaries mirror the real clap parser where it matters (a bare `--jvm-arg` followed by a token
 * starting with '-' is a usage error, exit 2), so the task-level outcome is asserted too.
 */
class RewindCheckCliContractTest {

    private fun writeSampleProject(projectDir: File, extraBuildScript: String = "") {
        File(projectDir, "src/test/java/sample/SampleTest.java").apply {
            parentFile.mkdirs()
            writeText("package sample; public class SampleTest { public void ok() {} }\n")
        }
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"cli-contract\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }

            tasks.test {
                jvmArgs("-ea")
                systemProperty("example.custom.prop", "propVal")
            }
            $extraBuildScript
            """.trimIndent()
        )
    }

    /** Records argv, then rejects `--jvm-arg -X...` (two tokens) like clap without allow_hyphen_values. */
    private fun writeStrictFakeRewindjvm(dir: File, argsFile: File): File =
        File(dir, "fake-rewindjvm.sh").apply {
            writeText(
                """
                #!/usr/bin/env sh
                printf '%s\n' "$@" > "${argsFile.absolutePath}"
                prev=""
                for a in "$@"; do
                  if [ "${'$'}a" = "--" ]; then break; fi
                  if [ "${'$'}prev" = "--jvm-arg" ]; then
                    case "${'$'}a" in
                      -*) echo "error: unexpected argument '${'$'}a' found" >&2; exit 2 ;;
                    esac
                  fi
                  prev="${'$'}a"
                done
                echo '{"status":"pass"}'
                """.trimIndent()
            )
            setExecutable(true)
        }

    @Test
    fun `rewindCheck passes jvm args as single --jvm-arg= tokens accepted by the rewindjvm parser`(@TempDir projectDir: File) {
        val argsFile = File(projectDir, "captured-args.txt")
        val fakeRewindBin = writeStrictFakeRewindjvm(projectDir, argsFile)
        writeSampleProject(projectDir, "rewind { workerSeed.set(7L) }")

        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("rewindCheck", "-Prewind.rewindBinary=${fakeRewindBin.absolutePath}")
            .build()

        assertEquals(TaskOutcome.SUCCESS, result.task(":rewindCheck")?.outcome, result.output)
        val argv = argsFile.readLines()
        val beforeSeparator = argv.takeWhile { it != "--" }
        assertFalse(beforeSeparator.contains("--jvm-arg"), "Bare --jvm-arg token (rejected by rewindjvm) in $argv")
        assertTrue(
            beforeSeparator.any { it.startsWith("--jvm-arg=-Drewind.declaredTestInputs=") },
            "Missing --jvm-arg=-Drewind.declaredTestInputs=... in $argv"
        )
        assertTrue(beforeSeparator.contains("--jvm-arg=-Drewind.workerSeed=7"), "Missing workerSeed in $argv")
        assertTrue(beforeSeparator.contains("--jvm-arg=-ea"), "Missing forwarded -ea in $argv")
        assertTrue(beforeSeparator.contains("--jvm-arg=-Dexample.custom.prop=propVal"), "Missing -D prop in $argv")
        assertEquals("sample.SampleTest", argv.last(), "Target must follow the -- separator in $argv")
    }

    private fun writeFakeRewindjvm(dir: File, body: String): File =
        File(dir, "fake-rewindjvm.sh").apply {
            writeText("#!/usr/bin/env sh\n" + body.trimIndent() + "\n")
            setExecutable(true)
        }

    private fun runCheck(projectDir: File, fakeRewindBin: File, vararg extra: String) =
        GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(listOf("rewindCheck", "-Prewind.rewindBinary=${fakeRewindBin.absolutePath}") + extra)

    @Test
    fun `rewindCheck reports a usage error exit 2 as a tool error with the CLI stderr line, not as concurrency failures`(
        @TempDir projectDir: File
    ) {
        writeSampleProject(projectDir)
        val fakeRewindBin = writeFakeRewindjvm(
            projectDir,
            """
            echo "error: unexpected argument '-D' found" >&2
            echo "Usage: rewindjvm check [OPTIONS] [TARGET]..." >&2
            exit 2
            """
        )

        val result = runCheck(projectDir, fakeRewindBin).buildAndFail()

        assertEquals(TaskOutcome.FAILED, result.task(":rewindCheck")?.outcome, result.output)
        assertTrue(result.output.contains("rewind could not run 1/1 target(s)"), result.output)
        assertTrue(result.output.contains("usage error, exit=2"), result.output)
        assertTrue(result.output.contains("stderr: error: unexpected argument '-D' found"), result.output)
        assertTrue(result.output.contains("sample.SampleTest -> ERROR"), result.output)
        assertFalse(result.output.contains("concurrency failures"), result.output)
        assertFalse(result.output.contains("FAIL (exit=2"), result.output)
    }

    @Test
    fun `rewindCheck reports environment failures with zero failing runs as un-run targets and keeps the build failing`(
        @TempDir projectDir: File
    ) {
        writeSampleProject(projectDir)
        val fakeRewindBin = writeFakeRewindjvm(
            projectDir,
            """
            echo "worker JVM could not bind port 8080" >&2
            echo '{"validRuns":0,"failed":0,"harnessErrors":0,"outcomeBreakdown":{"targetPass":0,"targetFailure":0,"environmentFailure":3}}'
            exit 1
            """
        )

        val result = runCheck(projectDir, fakeRewindBin).buildAndFail()

        assertEquals(TaskOutcome.FAILED, result.task(":rewindCheck")?.outcome, result.output)
        assertTrue(result.output.contains("rewind could not run 1/1 target(s)"), result.output)
        assertTrue(result.output.contains("environment_failure=3"), result.output)
        assertTrue(result.output.contains("stderr: worker JVM could not bind port 8080"), result.output)
        assertFalse(result.output.contains("concurrency failures"), result.output)
    }

    @Test
    fun `rewindCheck still reports concurrency failures when the JSON has failing valid runs`(@TempDir projectDir: File) {
        writeSampleProject(projectDir)
        val fakeRewindBin = writeFakeRewindjvm(
            projectDir,
            """
            echo '{"validRuns":3,"passed":1,"failed":2,"harnessErrors":0,"outcomeBreakdown":{"targetPass":1,"targetFailure":2}}'
            exit 1
            """
        )

        val result = runCheck(projectDir, fakeRewindBin).buildAndFail()

        assertEquals(TaskOutcome.FAILED, result.task(":rewindCheck")?.outcome, result.output)
        assertTrue(
            result.output.contains("rewindCheck detected concurrency failures in 1/1 target(s): sample.SampleTest (exitCode=1)"),
            result.output
        )
        assertTrue(result.output.contains("sample.SampleTest -> FAIL (exit=1, 2 failing schedule(s))"), result.output)
        assertFalse(result.output.contains("could not run"), result.output)
    }

    @Test
    fun `rewindCheck drains a chatty stderr concurrently with stdout`(@TempDir projectDir: File) {
        writeSampleProject(projectDir)
        // 300 KB on stderr before anything on stdout: more than any pipe buffer, so reading stdout to
        // EOF before stderr blocks the child forever.
        val fakeRewindBin = writeFakeRewindjvm(
            projectDir,
            """
            head -c 300000 /dev/zero | tr '\0' 'x' >&2
            echo '{"status":"pass"}'
            """
        )

        val result = assertTimeoutPreemptively(Duration.ofMinutes(3), ThrowingSupplier {
            runCheck(projectDir, fakeRewindBin).build()
        })
        assertEquals(TaskOutcome.SUCCESS, result.task(":rewindCheck")?.outcome)
    }

    @Test
    fun `rewindCheck auto-discovery skips abstract classes and interfaces but passes an explicitly named one`(
        @TempDir projectDir: File
    ) {
        val src = File(projectDir, "src/test/java/sample").apply { mkdirs() }
        File(src, "AbstractBaseTest.java").writeText("package sample; public abstract class AbstractBaseTest { public void ok() {} }\n")
        File(src, "SomeIT.java").writeText("package sample; public interface SomeIT { default void ok() {} }\n")
        File(src, "MarkerTest.java").writeText("package sample; public @interface MarkerTest {}\n")
        File(src, "ModeTest.java").writeText("package sample; public enum ModeTest { A }\n")
        File(src, "ConcreteTest.java").writeText("package sample; public class ConcreteTest extends AbstractBaseTest implements SomeIT {}\n")
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"discovery\"\n")
        File(projectDir, "build.gradle.kts").writeText("plugins {\n    java\n    id(\"dev.rewind.jvm\")\n}\n")
        val targetsFile = File(projectDir, "targets.txt")
        val fakeRewindBin = writeFakeRewindjvm(
            projectDir,
            """
            if [ "${'$'}1" = "--version" ]; then echo "rewindjvm fake"; exit 0; fi
            for a in "$@"; do last="${'$'}a"; done
            printf '%s\n' "${'$'}last" >> "${targetsFile.absolutePath}"
            echo '{"status":"pass"}'
            """
        )

        runCheck(projectDir, fakeRewindBin).build()
        assertEquals(listOf("sample.ConcreteTest"), targetsFile.readLines())

        targetsFile.delete()
        runCheck(projectDir, fakeRewindBin, "-Prewind.test=sample.AbstractBaseTest").build()
        assertEquals(listOf("sample.AbstractBaseTest"), targetsFile.readLines())
    }
}
