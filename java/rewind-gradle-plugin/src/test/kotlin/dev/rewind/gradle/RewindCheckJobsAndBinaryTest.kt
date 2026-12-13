package dev.rewind.gradle

import org.gradle.testkit.runner.GradleRunner
import org.gradle.testkit.runner.TaskOutcome
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNotNull
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Assumptions.assumeTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import java.io.File
import java.util.concurrent.atomic.AtomicBoolean

/**
 * F-FRAME-03 items 1 and 2: `rewindCheck` caps `rewindjvm check --jobs` (default Gradle's
 * `--max-workers`, overridable by `-Prewind.jobs` / `rewind { jobs }`) and says which binary it runs,
 * warning when that binary's version differs from the plugin's.
 */
class RewindCheckJobsAndBinaryTest {

    private val pluginVersion: String =
        requireNotNull(RewindCheckJobsAndBinaryTest::class.java.getResource("/dev/rewind/gradle/rewind-plugin-version.txt")) {
            "generated plugin version resource missing"
        }.readText().trim()

    private fun writeProject(projectDir: File, extraBuildScript: String = "") {
        File(projectDir, "src/test/java/sample/SampleTest.java").apply {
            parentFile.mkdirs()
            writeText("package sample; public class SampleTest { public void ok() {} }\n")
        }
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"jobs-and-binary\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            "plugins {\n    java\n    id(\"dev.rewind.jvm\")\n}\n$extraBuildScript\n"
        )
    }

    /** `--version` prints [version]; a check run records its argv. */
    private fun writeFakeRewindjvm(dir: File, argsFile: File, version: String): File =
        File(dir, "fake-rewindjvm.sh").apply {
            writeText(
                """
                #!/usr/bin/env sh
                if [ "${'$'}1" = "--version" ]; then echo "rewind-cli-common $version"; exit 0; fi
                printf '%s\n' "$@" > "${argsFile.absolutePath}"
                echo '{"status":"pass"}'
                """.trimIndent()
            )
            setExecutable(true)
        }

    private fun jobsArg(argsFile: File): String? {
        val argv = argsFile.readLines()
        val idx = argv.indexOf("--jobs")
        return if (idx >= 0) argv.getOrNull(idx + 1) else null
    }

    private fun run(projectDir: File, bin: File, vararg extra: String) =
        GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(listOf("rewindCheck", "--rerun-tasks", "-Prewind.rewindBinary=${bin.absolutePath}") + extra)
            .build()

    @Test
    fun `rewindCheck passes --jobs from max-workers, rewind jobs property and extension`(@TempDir projectDir: File) {
        val argsFile = File(projectDir, "argv.txt")
        val bin = writeFakeRewindjvm(projectDir, argsFile, pluginVersion)
        writeProject(projectDir)

        run(projectDir, bin, "--max-workers=3")
        assertEquals("3", jobsArg(argsFile), "default --jobs must follow --max-workers: ${argsFile.readLines()}")

        run(projectDir, bin, "--max-workers=3", "-Prewind.jobs=2")
        assertEquals("2", jobsArg(argsFile), "-Prewind.jobs wins: ${argsFile.readLines()}")

        writeProject(projectDir, "rewind { jobs.set(1) }")
        run(projectDir, bin, "--max-workers=3")
        assertEquals("1", jobsArg(argsFile), "rewind { jobs } wins over --max-workers: ${argsFile.readLines()}")
    }

    @Test
    fun `rewindCheck logs the resolved binary and warns only when its version differs from the plugin`(@TempDir projectDir: File) {
        val argsFile = File(projectDir, "argv.txt")
        writeProject(projectDir)

        val matching = writeFakeRewindjvm(projectDir, argsFile, pluginVersion)
        val ok = run(projectDir, matching)
        assertEquals(TaskOutcome.SUCCESS, ok.task(":rewindCheck")?.outcome, ok.output)
        assertTrue(ok.output.contains("[rewind] rewindjvm binary: ${matching.absolutePath}"), ok.output)
        assertTrue(ok.output.contains("rewind-cli-common $pluginVersion"), ok.output)
        assertFalse(ok.output.contains("differs from the rewind Gradle plugin"), ok.output)

        val other = writeFakeRewindjvm(projectDir, argsFile, "97.98.99")
        val warned = run(projectDir, other)
        assertEquals(TaskOutcome.SUCCESS, warned.task(":rewindCheck")?.outcome, warned.output)
        val warning = warned.output.lines().singleOrNull { it.contains("differs from the rewind Gradle plugin") }
        assertNotNull(warning, warned.output)
        assertTrue(warning!!.contains("97.98.99") && warning.contains(pluginVersion), warning)
        assertTrue(warning.contains("-Prewind.rewindBinary=<path>"), warning)
        assertFalse(argsFile.readLines().contains("--version"), "version probe must not replace the check run")
    }

    @Test
    fun `rewindCheck writes a self-ignoring gitignore inside rewind dir without clobbering existing content`(@TempDir projectDir: File) {
        val argsFile = File(projectDir, "argv.txt")
        val bin = writeFakeRewindjvm(projectDir, argsFile, pluginVersion)
        writeProject(projectDir)

        val first = run(projectDir, bin)
        assertEquals(TaskOutcome.SUCCESS, first.task(":rewindCheck")?.outcome, first.output)

        val gitignore = File(projectDir, ".rewind/.gitignore")
        assertTrue(gitignore.isFile, ".rewind/.gitignore should be created")
        assertTrue(gitignore.readText().contains("*"), ".rewind/.gitignore should ignore contents: ${gitignore.readText()}")

        val customContent = "# custom\nruns/\n"
        gitignore.writeText(customContent)

        val second = run(projectDir, bin)
        assertEquals(TaskOutcome.SUCCESS, second.task(":rewindCheck")?.outcome, second.output)
        assertEquals(customContent, gitignore.readText(), "existing .rewind/.gitignore must not be overwritten")
    }

    @Test
    fun `runProcessWithOutput kills child and descendant subprocesses when interrupted`(@TempDir tempDir: File) {
        val isWindows = System.getProperty("os.name").lowercase().contains("win")
        val shell = File("/bin/sh")
        assumeTrue(!isWindows && shell.canExecute(), "/bin/sh required")

        val pidFile = File(tempDir, "child.pid")
        val proc = ProcessBuilder(
            shell.absolutePath,
            "-c",
            "sleep 60 & echo ${'$'}! > \"${'$'}1\"; wait",
            "sh",
            pidFile.absolutePath
        ).start()

        val interruptedObserved = AtomicBoolean(false)
        val worker = Thread({
            try {
                RewindTaskSupport.runProcessWithOutput(proc)
            } catch (_: InterruptedException) {
                interruptedObserved.set(true)
            }
        }, "test-run-process-worker").apply {
            isDaemon = true
            start()
        }

        var childPid: Long? = null
        try {
            val startDeadline = System.nanoTime() + 5_000_000_000L
            while (System.nanoTime() < startDeadline) {
                if (pidFile.isFile) {
                    val parsed = pidFile.readText().trim().toLongOrNull()
                    if (parsed != null && ProcessHandle.of(parsed).map { it.isAlive }.orElse(false)) {
                        childPid = parsed
                        break
                    }
                }
                Thread.sleep(25L)
            }
            assertNotNull(childPid, "descendant sleep process should have started and recorded PID")

            worker.interrupt()
            worker.join(5_000L)
            assertFalse(worker.isAlive, "worker thread should exit promptly after interruption")
            assertTrue(interruptedObserved.get(), "runProcessWithOutput should rethrow InterruptedException")

            val exitDeadline = System.nanoTime() + 5_000_000_000L
            while (System.nanoTime() < exitDeadline) {
                val parentAlive = proc.isAlive
                val childAlive = ProcessHandle.of(childPid!!).map { it.isAlive }.orElse(false)
                if (!parentAlive && !childAlive) break
                Thread.sleep(25L)
            }
            assertFalse(proc.isAlive, "parent process should be terminated on interrupt")
            assertFalse(
                ProcessHandle.of(childPid!!).map { it.isAlive }.orElse(false),
                "descendant sleep process ($childPid) should be terminated on interrupt"
            )
        } finally {
            if (proc.isAlive) proc.destroyForcibly()
            childPid?.let { pid ->
                ProcessHandle.of(pid).ifPresent { if (it.isAlive) it.destroyForcibly() }
            }
        }
    }
}
