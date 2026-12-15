package dev.rewind.gradle

import org.gradle.api.GradleException
import org.gradle.testkit.runner.GradleRunner
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNotNull
import org.junit.jupiter.api.Assertions.assertNull
import org.junit.jupiter.api.Assertions.assertThrows
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import java.io.File
import java.nio.file.Files
import java.nio.file.LinkOption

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

    @Test
    fun `deleteWithoutFollowingLinks and prepareCleanDirectory reject symlinked intermediate directory components`(@TempDir tempDir: File) {
        val externalShared = File(tempDir, "external-shared").apply { mkdirs() }
        val externalWorkDir = File(externalShared, "rewind-check-build").apply { mkdirs() }
        val externalKeepFile = File(externalWorkDir, "keep.txt").apply { writeText("must-not-delete\n") }

        val projectDir = File(tempDir, "proj").apply { mkdirs() }
        val buildDir = File(projectDir, "build").apply { mkdirs() }
        val symlinkTmp = File(buildDir, "tmp").toPath()
        Files.createSymbolicLink(symlinkTmp, externalShared.toPath())

        val targetThroughSymlink = File(projectDir, "build/tmp/rewind-check-build").toPath()
        assertFalse(
            RewindStaleOutputCleaner.deleteWithoutFollowingLinks(targetThroughSymlink, projectDir.toPath()),
            "deleteWithoutFollowingLinks must reject symlinked intermediate build/tmp component"
        )
        assertTrue(externalKeepFile.isFile && externalKeepFile.readText() == "must-not-delete\n")

        // Missing subdir under symlinked build/tmp must also be rejected before mkdirs() can create it
        val missingThroughSymlink = File(projectDir, "build/tmp/rewind-audit-build").toPath()
        assertThrows(GradleException::class.java) {
            RewindStaleOutputCleaner.prepareCleanDirectoryWithoutFollowingLinks(
                missingThroughSymlink,
                projectDir.toPath()
            )
        }
        assertFalse(File(externalShared, "rewind-audit-build").exists())

        // Symlinked build/ itself is also rejected when projectDir is the trusted root
        val symBuildProject = File(tempDir, "sym-build-proj").apply { mkdirs() }
        Files.createSymbolicLink(File(symBuildProject, "build").toPath(), externalShared.toPath())
        assertFalse(
            RewindStaleOutputCleaner.deleteWithoutFollowingLinks(
                File(symBuildProject, "build/tmp/rewind-check-build").toPath(),
                symBuildProject.toPath()
            )
        )
        assertTrue(externalKeepFile.isFile)

        // Traversing through a symlink via '..' segments is also rejected
        assertFalse(
            RewindStaleOutputCleaner.deleteWithoutFollowingLinks(
                projectDir.toPath().resolve("build/tmp/../other"),
                projectDir.toPath()
            )
        )

        // OS ancestor symlinks above trustedRoot (like macOS /var -> /private/var) are tolerated
        val realRootContainer = File(tempDir, "real-container").apply { mkdirs() }
        val realProj = File(realRootContainer, "real-proj").apply { mkdirs() }
        val realTarget = File(realProj, "build/tmp/rewind-check-build").apply {
            mkdirs()
            File(this, "stale.txt").writeText("stale")
        }
        val aliasContainer = File(tempDir, "alias-container").toPath()
        Files.createSymbolicLink(aliasContainer, realRootContainer.toPath())
        val aliasProj = aliasContainer.resolve("real-proj")
        val aliasTarget = aliasProj.resolve("build/tmp/rewind-check-build")
        assertTrue(RewindStaleOutputCleaner.deleteWithoutFollowingLinks(aliasTarget, realProj.toPath()))
        assertFalse(realTarget.exists())
    }

    @Test
    fun `rewindCheckBuild rewindAuditBuild and rewindAuditCodegen refuse symlinked build tmp intermediate directory`(@TempDir tempDir: File) {
        val (initScriptFile, pluginJar) = RewindBuildOrchestratorsTestSupport.prepareInitAndPluginJar(tempDir)
        val externalShared = File(tempDir, "external-shared").apply { mkdirs() }
        val externalSurvivor = File(externalShared, "rewind-check-build/keep.txt").apply {
            parentFile.mkdirs()
            writeText("preserve\n")
        }

        val projectDir = File(tempDir, "symlink-tmp-proj").apply { mkdirs() }
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"symlink-tmp-proj\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
            }
            """.trimIndent()
        )
        File(projectDir, "src/main/java/demo/Sample.java").apply {
            parentFile.mkdirs()
            writeText("package demo; public class Sample {}\n")
        }

        val buildDir = File(projectDir, "build").apply { mkdirs() }
        Files.createSymbolicLink(File(buildDir, "tmp").toPath(), externalShared.toPath())

        // 1. rewindCheckBuild with auditOutputs=true refuses symlinked build/tmp
        val checkBuildFail = GradleRunner.create()
            .withProjectDir(projectDir)
            .withArguments(
                "rewindCheckBuild",
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Prewind.buildTasks=compileJava",
                "-Prewind.seeds=1",
                "-Prewind.auditOutputs=true",
                "-Dorg.gradle.daemon=false"
            )
            .buildAndFail()
        assertTrue(checkBuildFail.output.contains("symbolic link"), checkBuildFail.output)
        assertTrue(externalSurvivor.isFile && externalSurvivor.readText() == "preserve\n")
        assertTrue(Files.isSymbolicLink(File(buildDir, "tmp").toPath()))

        // 2. rewindAuditBuild refuses symlinked build/tmp without creating external rewind-audit-build
        val auditBuildFail = GradleRunner.create()
            .withProjectDir(projectDir)
            .withArguments(
                "rewindAuditBuild",
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Prewind.buildTasks=compileJava",
                "-Prewind.seeds=1",
                "-Dorg.gradle.daemon=false"
            )
            .buildAndFail()
        assertTrue(auditBuildFail.output.contains("symbolic link"), auditBuildFail.output)
        assertFalse(Files.exists(File(externalShared, "rewind-audit-build").toPath(), LinkOption.NOFOLLOW_LINKS))

        // 3. rewindAuditCodegen refuses symlinked build/tmp without creating external rewind-codegen-audit
        val auditCodegenFail = GradleRunner.create()
            .withProjectDir(projectDir)
            .withArguments(
                "rewindAuditCodegen",
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Prewind.codegenTasks=compileJava",
                "-Dorg.gradle.daemon=false"
            )
            .buildAndFail()
        assertTrue(auditCodegenFail.output.contains("symbolic link"), auditCodegenFail.output)
        assertFalse(Files.exists(File(externalShared, "rewind-codegen-audit").toPath(), LinkOption.NOFOLLOW_LINKS))
    }

    @Test
    fun `V-GBN-02 strict cleanStaleOutputs fails when protected or symlink-skipped producer outputs survive`(
        @TempDir tempDir: File
    ) {
        // 1. Producer output traverses an intermediate symlink inside build/ -> survives cleanup -> strict fails!
        val externalTarget = File(tempDir, "external-symlink-target").apply { mkdirs() }
        val survivingViaSymlink = File(externalTarget, "producer.txt").apply { writeText("stale-via-symlink\n") }

        val symProj = File(tempDir, "sym-strict-proj").apply { mkdirs() }
        File(symProj, "settings.gradle.kts").writeText("rootProject.name = \"vgbn02-sym-strict\"\n")
        File(symProj, "build.gradle.kts").writeText(
            """
            plugins { id("dev.rewind.jvm") }

            val symOut = layout.buildDirectory.file("sym-dir/producer.txt")
            tasks.register("producer") {
                outputs.file(symOut)
                doLast { println("RAN_PRODUCER") }
            }
            tasks.register("consumer") {
                doLast { println("RAN_CONSUMER") }
            }
            """.trimIndent() + "\n"
        )
        val symDirLink = File(symProj, "build/sym-dir").apply { parentFile.mkdirs() }.toPath()
        Files.createSymbolicLink(symDirLink, externalTarget.toPath())

        // Non-strict keeps existing behavior (survives safely without breaking non-strict builds)
        val nonStrictSym = runner(
            symProj,
            "consumer", "producer",
            "--rerun-tasks",
            "-Prewind.taskOrder=:consumer,:producer",
            "-Prewind.cleanStaleOutputs=true"
        ).build()
        assertTrue(nonStrictSym.output.contains("RAN_CONSUMER"), nonStrictSym.output)
        assertTrue(survivingViaSymlink.isFile)

        // Strict mode MUST fail before any task action executes when protected symlink output survives
        val strictSymFail = runner(
            symProj,
            "consumer", "producer",
            "--rerun-tasks",
            "-Prewind.taskOrder=:consumer,:producer",
            "-Prewind.cleanStaleOutputs=true",
            "-Prewind.strictCleanStaleOutputs=true"
        ).buildAndFail()
        assertFalse(strictSymFail.output.contains("RAN_CONSUMER"), strictSymFail.output)
        assertFalse(strictSymFail.output.contains("RAN_PRODUCER"), strictSymFail.output)
        assertTrue(
            strictSymFail.output.contains("Strict cleanStaleOutputs was incomplete"),
            strictSymFail.output
        )
        assertTrue(
            strictSymFail.output.contains("protected_surviving_1_output(s)"),
            strictSymFail.output
        )
        assertTrue(survivingViaSymlink.isFile, "External symlink target must never be deleted")

        val orderHeaders = File(symProj, "build/reports/rewind/task-order.txt").readLines()
        assertTrue(orderHeaders.contains("# rewind cleanedStaleOutputs=incomplete"), orderHeaders.joinToString("\n"))
        assertTrue(orderHeaders.contains("# rewind taskOrderEnforced=false"), orderHeaders.joinToString("\n"))

        // 2. Producer output outside build/ (protected) surviving on disk also fails strict mode
        val outsideProj = File(tempDir, "outside-strict-proj").apply { mkdirs() }
        File(outsideProj, "settings.gradle.kts").writeText("rootProject.name = \"vgbn02-outside-strict\"\n")
        File(outsideProj, "build.gradle.kts").writeText(
            """
            plugins { id("dev.rewind.jvm") }

            tasks.register("producer") {
                outputs.file(layout.projectDirectory.file("generated-outside/stale.txt"))
                doLast { println("RAN_OUTSIDE_PRODUCER") }
            }
            """.trimIndent() + "\n"
        )
        val outsideStale = File(outsideProj, "generated-outside/stale.txt").apply {
            parentFile.mkdirs()
            writeText("stale-outside\n")
        }
        val strictOutsideFail = runner(
            outsideProj,
            "producer",
            "--rerun-tasks",
            "-Prewind.taskOrderSeed=3",
            "-Prewind.cleanStaleOutputs=true",
            "-Prewind.strictCleanStaleOutputs=true"
        ).buildAndFail()
        assertFalse(strictOutsideFail.output.contains("RAN_OUTSIDE_PRODUCER"), strictOutsideFail.output)
        assertTrue(
            strictOutsideFail.output.contains("Strict cleanStaleOutputs was incomplete"),
            strictOutsideFail.output
        )
        assertTrue(outsideStale.isFile, "Protected file outside build/ must never be deleted")
    }
}
