package dev.rewind.gradle

import org.gradle.testkit.runner.GradleRunner
import org.junit.jupiter.api.Assertions.assertNotNull
import org.junit.jupiter.api.Assertions.assertNull
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import java.io.File

/**
 * `rewind.cleanStaleOutputs` never touches a project whose build directory is not strictly inside its project
 * directory (`buildDir = projectDir`, a shared/external directory, an ancestor of the root project).
 */
class RewindStaleOutputCleanerGuardTest {

    @Test
    fun `unsafeBuildDirReason accepts only build dirs strictly inside the project dir`() {
        val root = File("/w/repo").toPath()
        val sub = File("/w/repo/sub").toPath()
        assertNull(RewindStaleOutputCleaner.unsafeBuildDirReason(File("/w/repo/build").toPath(), root, root))
        assertNull(RewindStaleOutputCleaner.unsafeBuildDirReason(File("/w/repo/sub/out/b").toPath(), sub, root))
        assertNotNull(RewindStaleOutputCleaner.unsafeBuildDirReason(root, root, root), "buildDir = projectDir")
        assertNotNull(RewindStaleOutputCleaner.unsafeBuildDirReason(File("/w").toPath(), root, root), "ancestor")
        assertNotNull(RewindStaleOutputCleaner.unsafeBuildDirReason(root, sub, root), "ancestor of sub and = root")
        assertNotNull(RewindStaleOutputCleaner.unsafeBuildDirReason(File("/w/shared-build").toPath(), root, root), "external")
        assertNotNull(RewindStaleOutputCleaner.unsafeBuildDirReason(File("/w/repo/build").toPath(), sub, root), "sibling of sub")
    }

    private fun runner(projectDir: File, vararg args: String): GradleRunner =
        GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(*args, "--max-workers=2", "--stacktrace")

    private fun writeBuild(projectDir: File, buildDirLine: String, outputExpr: String) {
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"guard-test\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                id("dev.rewind.jvm")
            }
            $buildDirLine

            val out = $outputExpr
            // Created through Gradle so Gradle's own stale-output cleanup leaves it alone.
            tasks.register("prepare") {
                outputs.file(out)
                doLast { out.parentFile.mkdirs(); out.writeText("keep") }
            }
            tasks.register("owner") {
                outputs.file(out)
                doLast { println("RAN :owner") }
            }
            tasks.register("other") {
                doLast { println("RAN :other") }
            }
            """.trimIndent()
        )
    }

    @Test
    fun `buildDir equal to projectDir is skipped and its declared outputs survive`(@TempDir projectDir: File) {
        writeBuild(projectDir, "layout.buildDirectory.set(layout.projectDirectory)", "file(\"gen/out.txt\")")
        val out = File(projectDir, "gen/out.txt")
        runner(projectDir, "prepare").build()
        assertTrue(out.isFile)

        val result = runner(
            projectDir, "owner", "other", "--rerun-tasks", "-Prewind.taskOrderSeed=2", "-Prewind.cleanStaleOutputs=true"
        ).build()
        assertTrue(out.isFile, "declared output under buildDir = projectDir must survive\n${result.output}")
        assertTrue(
            result.output.contains("[rewind] cleanStaleOutputs: skipped project ':': its build directory"),
            result.output
        )
        assertTrue(result.output.contains("removed 0 stale output path(s)"), result.output)
    }

    @Test
    fun `build dir outside the project dir is skipped and its declared outputs survive`(@TempDir tempDir: File) {
        val projectDir = File(tempDir, "proj").apply { mkdirs() }
        writeBuild(
            projectDir,
            "layout.buildDirectory.set(file(\"../shared-build\"))",
            "layout.buildDirectory.file(\"gen/out.txt\").get().asFile"
        )
        val out = File(tempDir, "shared-build/gen/out.txt")
        runner(projectDir, "prepare").build()
        assertTrue(out.isFile)

        val result = runner(
            projectDir, "owner", "other", "--rerun-tasks", "-Prewind.taskOrderSeed=2", "-Prewind.cleanStaleOutputs=true"
        ).build()
        assertTrue(out.isFile, "declared output in an external build dir must survive\n${result.output}")
        assertTrue(result.output.contains("is outside the project directory"), result.output)
        assertTrue(result.output.contains("removed 0 stale output path(s)"), result.output)
    }
}
