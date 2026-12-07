package dev.rewind.gradle

import org.gradle.testkit.runner.GradleRunner
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import java.io.File
import java.util.jar.JarEntry
import java.util.jar.JarOutputStream

class RewindPluginTest {

    @Test
    fun `init script skips nested includeBuild and buildSrc`(@TempDir tempDir: File) {
        val initScriptText = checkNotNull(
            javaClass.classLoader.getResource("rewind-init.gradle.kts")
        ) { "rewind-init.gradle.kts resource missing" }.readText()
        val initScriptFile = File(tempDir, "rewind-init.gradle.kts").apply {
            writeText(initScriptText)
        }

        val pluginJar = File(tempDir, "rewind-gradle-plugin.jar")
        val pluginClasspath = GradleRunner.create().withPluginClasspath().pluginClasspath
        JarOutputStream(pluginJar.outputStream()).use { jarOut ->
            val seen = HashSet<String>()
            for (entry in pluginClasspath) {
                if (entry.isDirectory) {
                    entry.walkTopDown().filter { it.isFile }.forEach { file ->
                        val relPath = file.relativeTo(entry).invariantSeparatorsPath
                        if (seen.add(relPath)) {
                            jarOut.putNextEntry(JarEntry(relPath))
                            file.inputStream().use { it.copyTo(jarOut) }
                            jarOut.closeEntry()
                        }
                    }
                }
            }
        }

        val projectDir = File(tempDir, "root-project").apply { mkdirs() }

        // buildSrc using kotlin-dsl precompiled script plugin
        val buildSrcDir = File(projectDir, "buildSrc").apply { mkdirs() }
        File(buildSrcDir, "build.gradle.kts").writeText(
            """
            plugins {
                `kotlin-dsl`
            }
            repositories {
                gradlePluginPortal()
            }
            afterEvaluate {
                check(!plugins.hasPlugin("dev.rewind.jvm")) {
                    "RewindPlugin must NOT be applied to buildSrc"
                }
            }
            """.trimIndent()
        )
        File(buildSrcDir, "src/main/kotlin/my-buildsrc-convention.gradle.kts").apply {
            parentFile.mkdirs()
            writeText(
                """
                plugins {
                    java
                }
                """.trimIndent()
            )
        }

        // Included build using kotlin-dsl precompiled script plugin
        val includedDir = File(projectDir, "build-logic").apply { mkdirs() }
        File(includedDir, "settings.gradle.kts").writeText(
            """
            rootProject.name = "build-logic"
            """.trimIndent()
        )
        File(includedDir, "build.gradle.kts").writeText(
            """
            plugins {
                `kotlin-dsl`
            }
            repositories {
                gradlePluginPortal()
            }
            afterEvaluate {
                check(!plugins.hasPlugin("dev.rewind.jvm")) {
                    "RewindPlugin must NOT be applied to included builds"
                }
            }
            """.trimIndent()
        )
        File(includedDir, "src/main/kotlin/my-included-convention.gradle.kts").apply {
            parentFile.mkdirs()
            writeText(
                """
                plugins {
                    java
                }
                """.trimIndent()
            )
        }

        File(projectDir, "settings.gradle.kts").writeText(
            """
            pluginManagement {
                includeBuild("build-logic")
            }
            rootProject.name = "nested-builds-test"
            """.trimIndent()
        )
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                `my-buildsrc-convention`
                id("my-included-convention")
            }
            tasks.register("verifyRewindApplied") {
                doLast {
                    check(project.plugins.hasPlugin("dev.rewind.jvm")) {
                        "Expected dev.rewind.jvm on rootProject"
                    }
                    println("VERIFIED_ROOT_HAS_REWIND")
                }
            }
            """.trimIndent()
        )

        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withArguments(
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "verifyRewindApplied"
            )
            .build()

        assertTrue(result.output.contains("VERIFIED_ROOT_HAS_REWIND"))
    }

    @Test
    fun `deterministic task ordering skips unrequested lazy tasks whose realization throws`(@TempDir projectDir: File) {
        File(projectDir, "settings.gradle.kts").writeText(
            """
            rootProject.name = "lazy-task-test"
            """.trimIndent()
        )
        File(projectDir, "build.gradle.kts").writeText(
            """
            import org.gradle.api.GradleException

            plugins {
                java
                id("dev.rewind.jvm")
            }

            tasks.register("brokenLazyTask") {
                throw GradleException("Simulated Spotless ratchetFrom failure when .git is absent")
            }

            tasks.register("alpha") {
                doLast { println("ran alpha") }
            }

            tasks.register("beta") {
                doLast { println("ran beta") }
            }
            """.trimIndent()
        )

        val noSeedResult = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("alpha")
            .build()
        assertTrue(noSeedResult.output.contains("ran alpha"))

        val seededResult = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("alpha", "beta", "-Prewind.taskOrderSeed=42")
            .build()
        assertTrue(seededResult.output.contains("ran alpha"))
        assertTrue(seededResult.output.contains("ran beta"))
    }

    @Test
    fun `rewindCheck forwards add-opens add-exports and -D jvmArgs while filtering duplicates`(@TempDir projectDir: File) {
        val collected = RewindPlugin.collectForwardedTestJvmArgs(
            listOf(
                "-javaagent:/tmp/agent.jar",
                "-Xmx512m",
                "-Xms64m",
                "-ea",
                "-enableassertions",
                "--add-opens=java.base/java.lang=ALL-UNNAMED",
                "--add-opens",
                "java.base/java.util=ALL-UNNAMED",
                "--add-exports=java.base/sun.nio.ch=ALL-UNNAMED",
                "--add-exports",
                "java.base/jdk.internal.misc=ALL-UNNAMED",
                "-Dcustom.key=value1",
                "-Dcustom.key=value1",
                "-Drewind.active=true",
                "-Dorg.gradle.internal.worker=1"
            )
        )
        assertEquals(
            listOf(
                "--add-opens=java.base/java.lang=ALL-UNNAMED",
                "--add-opens=java.base/java.util=ALL-UNNAMED",
                "--add-exports=java.base/sun.nio.ch=ALL-UNNAMED",
                "--add-exports=java.base/jdk.internal.misc=ALL-UNNAMED",
                "-Dcustom.key=value1"
            ),
            collected
        )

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

        val testSrc = File(projectDir, "src/test/java/sample/SampleTest.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package sample;
                public class SampleTest {
                    public void dummy() {}
                }
                """.trimIndent()
            )
        }
        assertTrue(testSrc.isFile)

        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"jvm-args-forward-test\"")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }

            tasks.test {
                jvmArgs(
                    "--add-opens=java.base/java.lang=ALL-UNNAMED",
                    "--add-exports=java.base/sun.nio.ch=ALL-UNNAMED",
                    "-Xmx512m",
                    "-Xms64m",
                    "-ea",
                    "-javaagent:/tmp/some-other-agent.jar"
                )
                systemProperty("example.custom.prop", "propVal")
            }
            """.trimIndent()
        )

        GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "rewindCheck",
                "-Prewind.rewindBinary=${fakeRewindBin.absolutePath}"
            )
            .build()

        assertTrue(argsFile.isFile)
        val lines = argsFile.readLines()
        val forwardedPairs = lines.zipWithNext().filter { it.first == "--jvm-arg" }.map { it.second }
        assertTrue(forwardedPairs.contains("--add-opens=java.base/java.lang=ALL-UNNAMED"), "Missing --add-opens in $lines")
        assertTrue(forwardedPairs.contains("--add-exports=java.base/sun.nio.ch=ALL-UNNAMED"), "Missing --add-exports in $lines")
        assertTrue(forwardedPairs.contains("-Dexample.custom.prop=propVal"), "Missing -D prop in $lines")
        assertFalse(forwardedPairs.any { it.startsWith("-Xmx") || it.startsWith("-Xms") || it == "-ea" || it.startsWith("-javaagent:") }, "Unexpected excluded arg in $forwardedPairs")
    }
}
