package dev.rewind.gradle

import org.gradle.testkit.runner.GradleRunner
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNotNull
import org.junit.jupiter.api.Assertions.assertNull
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import java.io.File
import java.nio.file.Files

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

    @Test
    fun `codegen cleanup and temp workspace deletion never follow directory symlinks`(@TempDir tempDir: File) {
        val externalTarget = File(tempDir, "external-keep").apply { mkdirs() }
        val externalFile = File(externalTarget, "important.txt").apply { writeText("must-survive\n") }

        // 1. Nested symlink inside build/generated* and direct symlink as build/generated-link
        val projDir = File(tempDir, "proj").apply { mkdirs() }
        val genDir = File(projDir, "build/generated/sources").apply { mkdirs() }
        File(genDir, "Generated.java").writeText("class Generated {}\n")
        val nestedLink = File(genDir, "linked-dir").toPath()
        Files.createSymbolicLink(nestedLink, externalTarget.toPath())

        val directLink = File(projDir, "build/generated-link").toPath()
        Files.createSymbolicLink(directLink, externalTarget.toPath())

        val classesDir = File(projDir, "build/classes/java/main").apply { mkdirs() }
        File(classesDir, "App.class").writeText("bytecode")
        Files.createSymbolicLink(File(classesDir, "link-out").toPath(), externalTarget.toPath())

        RewindAuditCodegenTask.cleanCodegenDirs(listOf(projDir))

        assertFalse(File(projDir, "build/generated").exists(), "build/generated must be cleaned")
        assertFalse(Files.exists(directLink, java.nio.file.LinkOption.NOFOLLOW_LINKS), "build/generated-link symlink must be unlinked")
        assertFalse(File(projDir, "build/classes").exists(), "build/classes must be cleaned")
        assertTrue(externalTarget.isDirectory, "External symlink target directory must survive codegen cleanup")
        assertTrue(externalFile.isFile && externalFile.readText() == "must-survive\n", "External target files must survive")

        // 2. Symlinked build directory itself must not be traversed
        val projSymlinkBuild = File(tempDir, "proj-sym-build").apply { mkdirs() }
        val externalBuildTarget = File(tempDir, "external-build-target").apply { mkdirs() }
        val externalClassesFile = File(externalBuildTarget, "classes/Keep.class").apply {
            parentFile.mkdirs()
            writeText("keep-class")
        }
        Files.createSymbolicLink(File(projSymlinkBuild, "build").toPath(), externalBuildTarget.toPath())

        RewindAuditCodegenTask.cleanCodegenDirs(listOf(projSymlinkBuild))
        assertTrue(externalClassesFile.isFile, "Target inside symlinked build dir must survive")

        // 3. Temp workspace cleanup via deleteWithoutFollowingLinks leaves external symlink target intact
        val tempWork = File(tempDir, "temp-work").apply { mkdirs() }
        File(tempWork, "nested/scratch.txt").apply { parentFile.mkdirs(); writeText("temp") }
        Files.createSymbolicLink(File(tempWork, "nested/ext-dir").toPath(), externalTarget.toPath())

        assertTrue(RewindStaleOutputCleaner.deleteWithoutFollowingLinks(tempWork.toPath()))
        assertFalse(tempWork.exists())
        assertTrue(externalFile.isFile && externalFile.readText() == "must-survive\n")
    }

    @Test
    fun `rewindAuditCodegen preserves symlinked external directory across clean runs`(@TempDir tempDir: File) {
        val (initScriptFile, pluginJar) = RewindBuildOrchestratorsTestSupport.prepareInitAndPluginJar(tempDir)
        val externalTarget = File(tempDir, "external-codegen-target").apply { mkdirs() }
        val survivor = File(externalTarget, "keep.txt").apply { writeText("do-not-delete\n") }

        val projectDir = File(tempDir, "codegen-symlink-e2e").apply { mkdirs() }
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"codegen-symlink-e2e\"\n")
        val escapedTarget = externalTarget.absolutePath.replace("\\", "\\\\").replace("\"", "\\\"")
        File(projectDir, "build.gradle.kts").writeText(
            """
            import java.nio.file.Files
            import java.nio.file.LinkOption
            import java.nio.file.Paths

            plugins {
                java
            }

            val linkTask by tasks.registering {
                val outDir = layout.buildDirectory.dir("generated/linked")
                outputs.dir(outDir)
                doLast {
                    val dir = outDir.get().asFile
                    dir.mkdirs()
                    val link = dir.toPath().resolve("ext")
                    if (!Files.exists(link, LinkOption.NOFOLLOW_LINKS)) {
                        Files.createSymbolicLink(link, Paths.get("$escapedTarget"))
                    }
                }
            }

            tasks.named("compileJava") {
                dependsOn(linkTask)
            }
            """.trimIndent()
        )
        File(projectDir, "src/main/java/demo/Sample.java").apply {
            parentFile.mkdirs()
            writeText("package demo; public class Sample { public static int v() { return 1; } }\n")
        }

        val res = GradleRunner.create()
            .withProjectDir(projectDir)
            .withArguments(
                "rewindAuditCodegen",
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Prewind.codegenTasks=compileJava",
                "-Dorg.gradle.daemon=false"
            )
            .build()

        assertTrue(survivor.isFile && survivor.readText() == "do-not-delete\n", "Symlink target must survive:\n${res.output}")
        val reportFile = File(projectDir, "build/reports/rewind/codegen-audit.json")
        assertTrue(reportFile.isFile, res.output)
        val report = RewindJson.asObject(RewindJson.parse(reportFile.readText()))
        assertEquals("clean", RewindJson.asString(report["status"]), reportFile.readText())
    }
}
