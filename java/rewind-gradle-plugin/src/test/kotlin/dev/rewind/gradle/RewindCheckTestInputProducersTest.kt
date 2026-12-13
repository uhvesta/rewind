package dev.rewind.gradle

import org.gradle.testkit.runner.GradleRunner
import org.gradle.testkit.runner.TaskOutcome
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import java.io.File

/**
 * F-FRAME-05: `rewindCheck` mirrors the test task's declared inputs. When one of those inputs is
 * produced by a task nothing else depends on (Spring Boot AOT `aotTestClasses`, generated
 * fixtures), rewindCheck must schedule the producer first instead of failing with
 * "Querying the mapped value of provider ... before task ... has completed".
 */
class RewindCheckTestInputProducersTest {

    @Test
    fun `rewindCheck runs producers of the test task inputs and lists them in the declared-inputs manifest`(
        @TempDir projectDir: File
    ) {
        val argsFile = File(projectDir, "captured-args.txt")
        val fakeRewindBin = File(projectDir, "fake-rewindjvm.sh").apply {
            writeText(
                """
                #!/usr/bin/env sh
                printf '%s\n' "$@" > "${argsFile.absolutePath}"
                echo '{"status":"pass"}'
                """.trimIndent()
            )
            setExecutable(true)
        }
        File(projectDir, "src/test/java/sample/SampleTest.java").apply {
            parentFile.mkdirs()
            writeText("package sample; public class SampleTest { public void ok() {} }\n")
        }
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"input-producers\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }

            val produceFixture = tasks.register("produceFixture") {
                val outDir = layout.buildDirectory.dir("generated/fixture")
                outputs.dir(outDir)
                doLast {
                    val dir = outDir.get().asFile
                    dir.mkdirs()
                    File(dir, "data.txt").writeText("fixture")
                }
            }

            tasks.test {
                inputs.files(produceFixture).withPropertyName("fixture")
            }
            """.trimIndent()
        )

        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("rewindCheck", "-Prewind.rewindBinary=${fakeRewindBin.absolutePath}")
            .build()

        assertEquals(TaskOutcome.SUCCESS, result.task(":rewindCheck")?.outcome, result.output)
        assertEquals(TaskOutcome.SUCCESS, result.task(":produceFixture")?.outcome, result.output)
        val manifest = File(projectDir, "build/reports/rewind/test-inputs/test.txt")
        assertTrue(manifest.isFile, "Expected declared-inputs manifest at $manifest\n${result.output}")
        val fixtureDir = File(projectDir, "build/generated/fixture").canonicalFile.toPath().normalize().toString()
        assertTrue(
            manifest.readLines().contains(fixtureDir),
            "Expected $fixtureDir in ${manifest.readText()}"
        )

        // The dependency wiring must stay configuration-cache compatible (store, then reuse).
        File(projectDir, "build").deleteRecursively()
        for (attempt in 1..2) {
            val cc = GradleRunner.create()
                .withProjectDir(projectDir)
                .withPluginClasspath()
                .withArguments(
                    "rewindCheck",
                    "--configuration-cache",
                    "-Prewind.rewindBinary=${fakeRewindBin.absolutePath}"
                )
                .build()
            assertTrue(
                cc.task(":rewindCheck")?.outcome in setOf(TaskOutcome.SUCCESS, TaskOutcome.UP_TO_DATE),
                "attempt $attempt:\n${cc.output}"
            )
            assertTrue(manifest.readLines().contains(fixtureDir), "attempt $attempt: ${manifest.readText()}")
        }
    }
}
