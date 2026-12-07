package dev.rewind.gradle

import org.gradle.testkit.runner.GradleRunner
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import java.io.File

class RewindPluginTest {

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
}
