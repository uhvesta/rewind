package dev.rewind.gradle

import org.gradle.testkit.runner.GradleRunner
import org.gradle.testkit.runner.TaskOutcome
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import java.io.File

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
}
