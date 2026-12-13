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
 * F-BUILD-05: seeded task ordering only touches tasks reachable from the requested tasks.
 * F-BUILD-04: `rewind.cleanStaleOutputs` removes stale declared outputs before a seeded run.
 */
class RewindRequestedTaskClosureAndStaleOutputsTest {

    private fun executedOrder(projectDir: File): List<String> {
        val orderFile = File(projectDir, "build/reports/rewind/task-order.txt")
        assertTrue(orderFile.isFile, "Expected task-order.txt at ${orderFile.absolutePath}")
        return orderFile.readLines()
            .map { it.trim() }
            .filter { it.isNotEmpty() && !it.startsWith("#") }
            .mapNotNull { line -> line.split(Regex("\\s+")).firstOrNull() }
    }

    private fun runner(projectDir: File, vararg args: String): GradleRunner =
        GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(*args, "--max-workers=2", "--stacktrace")

    @Test
    fun `matchName follows Gradle exact camel-case and case-insensitive rules`() {
        val names = listOf("compileJava", "compileTestJava", "classes", "jar", "javadoc", "zebraFirst")
        assertEquals("jar", RewindRequestedTaskClosure.matchName("jar", names))
        assertEquals("compileJava", RewindRequestedTaskClosure.matchName("cJ", names))
        assertEquals("compileTestJava", RewindRequestedTaskClosure.matchName("cTJ", names))
        assertEquals("compileJava", RewindRequestedTaskClosure.matchName("compJ", names))
        assertEquals("zebraFirst", RewindRequestedTaskClosure.matchName("ZEBRAFIRST", names))
        assertEquals("zebraFirst", RewindRequestedTaskClosure.matchName("zF", names))
        assertEquals("javadoc", RewindRequestedTaskClosure.matchName("javad", names))
        assertNull(RewindRequestedTaskClosure.matchName("comp", names), "ambiguous prefix must not resolve")
        assertNull(RewindRequestedTaskClosure.matchName("missing", names))
    }

    @Test
    fun `seeded order does not realize tasks outside the requested closure`(@TempDir projectDir: File) {
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"closure-test\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                id("dev.rewind.jvm")
            }

            tasks.register("boom") {
                // println: the old code swallowed realization failures with runCatching.
                println("boom was realized")
                throw GradleException("boom was realized")
            }
            val base = tasks.register("base") {
                doLast { println("RAN :base") }
            }
            tasks.register("a") {
                dependsOn(base)
                doLast { println("RAN :a") }
            }
            tasks.register("b") {
                doLast { println("RAN :b") }
            }
            """.trimIndent()
        )

        val result = runner(projectDir, "a", "b", "-Prewind.taskOrderSeed=3").build()
        assertFalse(result.output.contains("boom was realized"), result.output)
        val executed = executedOrder(projectDir)
        assertEquals(setOf(":base", ":a", ":b"), executed.toSet(), "Executed: $executed")
        assertTrue(executed.indexOf(":base") < executed.indexOf(":a"), "dependsOn must hold: $executed")
    }

    @Test
    fun `seeded order does not resolve credentials of unrequested publish repositories`(@TempDir projectDir: File) {
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"credentials-test\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                `maven-publish`
                id("dev.rewind.jvm")
            }

            group = "org.example"
            version = "1.0"

            publishing {
                publications {
                    create<MavenPublication>("maven") {
                        from(components["java"])
                    }
                }
                repositories {
                    maven {
                        name = "secure"
                        url = uri("https://repo.example.invalid/releases")
                        credentials(PasswordCredentials::class)
                    }
                }
            }

            tasks.register("someOtherTask") {
                doLast { println("RAN :someOtherTask") }
            }
            tasks.register("anotherTask") {
                doLast { println("RAN :anotherTask") }
            }
            """.trimIndent()
        )

        val result = runner(projectDir, "someOtherTask", "anotherTask", "-Prewind.taskOrderSeed=1").build()
        assertFalse(result.output.contains("Credentials required"), result.output)
        assertEquals(setOf(":someOtherTask", ":anotherTask"), executedOrder(projectDir).toSet())
    }

    private fun writeTwoProjectBuild(projectDir: File) {
        File(projectDir, "settings.gradle.kts").writeText(
            """
            rootProject.name = "resolution-test"
            include("sub")
            """.trimIndent()
        )
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                id("dev.rewind.jvm")
            }
            tasks.register("boom") {
                // println: the old code swallowed realization failures with runCatching.
                println("boom was realized")
                throw GradleException("boom was realized")
            }
            """.trimIndent()
        )
        File(projectDir, "sub").mkdirs()
        File(projectDir, "sub/build.gradle.kts").writeText(
            """
            tasks.register("subBoom") {
                println("subBoom was realized")
                throw GradleException("subBoom was realized")
            }
            tasks.register("zebraFirst") {
                doLast { println("RAN :sub:zebraFirst") }
            }
            tasks.register("zebraSecond") {
                doLast { println("RAN :sub:zebraSecond") }
            }
            """.trimIndent()
        )
    }

    @Test
    fun `abbreviated and qualified requested names are resolved and ordered`(@TempDir projectDir: File) {
        writeTwoProjectBuild(projectDir)

        val forward = runner(
            projectDir, "zF", ":sub:zebraSecond", "-Prewind.taskOrder=:sub:zebraFirst,:sub:zebraSecond"
        ).build()
        assertFalse(forward.output.contains("was realized"), forward.output)
        assertEquals(listOf(":sub:zebraFirst", ":sub:zebraSecond"), executedOrder(projectDir))

        val reverse = runner(
            projectDir, "zF", ":sub:zebraSecond", "-Prewind.taskOrder=:sub:zebraSecond,:sub:zebraFirst"
        ).build()
        assertFalse(reverse.output.contains("was realized"), reverse.output)
        assertEquals(listOf(":sub:zebraSecond", ":sub:zebraFirst"), executedOrder(projectDir))

        // Same seed and task set -> same order, run to run.
        runner(projectDir, "zF", ":sub:zebraSecond", "-Prewind.taskOrderSeed=11").build()
        val seeded1 = executedOrder(projectDir)
        runner(projectDir, "zF", ":sub:zebraSecond", "-Prewind.taskOrderSeed=11").build()
        assertEquals(seeded1, executedOrder(projectDir))
    }

    private fun taskOrderHeaders(projectDir: File): List<String> =
        File(projectDir, "build/reports/rewind/task-order.txt").readLines().filter { it.startsWith("#") }

    @Test
    fun `cleanStaleOutputs exposes a consumer that relies on a stale producer output`(@TempDir projectDir: File) {
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"stale-outputs-test\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                id("dev.rewind.jvm")
            }

            tasks.register("producer") {
                val out = layout.buildDirectory.file("geninfo/build-info.properties")
                outputs.file(out)
                doLast {
                    val f = out.get().asFile
                    f.parentFile.mkdirs()
                    f.writeText("version=1\n")
                }
            }
            // Missing dependency on :producer and no declared input: the bug check-build must expose.
            tasks.register("consumer") {
                val info = layout.buildDirectory.file("geninfo/build-info.properties")
                doLast {
                    if (!info.get().asFile.isFile) {
                        throw GradleException("consumer: build-info.properties missing")
                    }
                    println("RAN :consumer")
                }
            }
            """.trimIndent()
        )
        val staleFile = File(projectDir, "build/geninfo/build-info.properties")

        runner(projectDir, "producer", "consumer").build()
        assertTrue(staleFile.isFile)

        // Without cleaning, the previous run's output masks the consumer-before-producer order.
        val masked = runner(
            projectDir, "consumer", "producer", "--rerun-tasks", "-Prewind.taskOrder=:consumer,:producer"
        ).build()
        assertTrue(masked.output.contains("RAN :consumer"), masked.output)
        assertEquals(listOf(":consumer", ":producer"), executedOrder(projectDir))
        assertFalse(taskOrderHeaders(projectDir).any { it.startsWith("# rewind cleanedStaleOutputs=") })

        val exposed = runner(
            projectDir, "consumer", "producer", "--rerun-tasks", "-Prewind.taskOrder=:consumer,:producer",
            "-Prewind.cleanStaleOutputs=true"
        ).buildAndFail()
        assertTrue(exposed.output.contains("consumer: build-info.properties missing"), exposed.output)
        assertTrue(exposed.output.contains("Execution failed for task ':consumer'"), exposed.output)
        assertTrue(
            exposed.output.contains("[rewind] cleanStaleOutputs: removed 1 stale output path(s) of 2 scheduled task(s)"),
            exposed.output
        )
        assertTrue(
            taskOrderHeaders(projectDir).contains("# rewind cleanedStaleOutputs=1"),
            "headers: ${taskOrderHeaders(projectDir)}"
        )
    }

    @Test
    fun `cleanStaleOutputs never deletes the build dir, rewind reports, or paths outside the build dir`(
        @TempDir projectDir: File
    ) {
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"stale-safety-test\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                id("dev.rewind.jvm")
            }

            // Creates every file through Gradle so Gradle's own stale-output cleanup leaves them alone.
            tasks.register("prepare") {
                val files = listOf(
                    layout.projectDirectory.file("generated-src/x.txt"),
                    layout.buildDirectory.file("other/keep.txt").get(),
                    layout.buildDirectory.file("reports/rewind/keep.txt").get(),
                    layout.buildDirectory.file("inside/y.txt").get()
                )
                outputs.files(files)
                doLast {
                    files.forEach { f -> f.asFile.parentFile.mkdirs(); f.asFile.writeText("keep") }
                }
            }
            tasks.register("outsideWriter") {
                outputs.file(layout.projectDirectory.file("generated-src/x.txt"))
                doLast { println("RAN :outsideWriter") }
            }
            // Plain File outputs: declaring the layout.buildDirectory provider itself as an output makes Gradle's own
            // reserved-location registry query it "before task ':wholeBuildDir' has completed" and fail at startup.
            tasks.register("wholeBuildDir") {
                outputs.dir(layout.buildDirectory.get().asFile)
                doLast { println("RAN :wholeBuildDir") }
            }
            tasks.register("reportsWriter") {
                outputs.dir(layout.buildDirectory.dir("reports").get().asFile)
                doLast { println("RAN :reportsWriter") }
            }
            tasks.register("inside") {
                outputs.file(layout.buildDirectory.file("inside/y.txt"))
                doLast { println("RAN :inside") }
            }
            """.trimIndent()
        )
        val outside = File(projectDir, "generated-src/x.txt")
        val other = File(projectDir, "build/other/keep.txt")
        val rewindReport = File(projectDir, "build/reports/rewind/keep.txt")
        val inside = File(projectDir, "build/inside/y.txt")
        runner(projectDir, "prepare").build()
        listOf(outside, other, rewindReport, inside).forEach { assertTrue(it.isFile, "prepared $it") }

        val tasks = arrayOf("outsideWriter", "wholeBuildDir", "reportsWriter", "inside")

        // Without --rerun-tasks cleaning is skipped (it would silently force re-execution).
        val skipped = runner(projectDir, *tasks, "-Prewind.taskOrderSeed=5", "-Prewind.cleanStaleOutputs=true").build()
        assertTrue(skipped.output.contains("[rewind] cleanStaleOutputs: skipped because --rerun-tasks is not set"), skipped.output)
        assertTrue(inside.isFile)

        val cleaned = runner(
            projectDir, *tasks, "--rerun-tasks", "-Prewind.taskOrderSeed=5", "-Prewind.cleanStaleOutputs=true"
        ).build()
        assertTrue(
            cleaned.output.contains("[rewind] cleanStaleOutputs: removed 1 stale output path(s) of 4 scheduled task(s)"),
            cleaned.output
        )
        assertFalse(inside.exists(), "declared output strictly inside the build dir must be removed")
        assertTrue(outside.isFile, "output outside the build dir must survive")
        assertTrue(other.isFile, "outputs.dir(buildDirectory) must not wipe the build dir")
        assertTrue(rewindReport.isFile, "build/reports/rewind must survive")
        assertTrue(taskOrderHeaders(projectDir).contains("# rewind cleanedStaleOutputs=1"))
    }

    @Test
    fun `isSafeToDelete only accepts paths strictly inside the build dir and away from rewind reports`() {
        val build = File("/w/p/build").toPath()
        val protectedDir = File("/w/build/reports/rewind").toPath()
        val subProtected = File("/w/p/build/reports/rewind").toPath()
        assertTrue(RewindStaleOutputCleaner.isSafeToDelete(File("/w/p/build/classes").toPath(), build, protectedDir))
        assertFalse(RewindStaleOutputCleaner.isSafeToDelete(build, build, protectedDir))
        assertFalse(RewindStaleOutputCleaner.isSafeToDelete(File("/w/p/buildx/a").toPath(), build, protectedDir))
        assertFalse(RewindStaleOutputCleaner.isSafeToDelete(File("/w/p/src/a").toPath(), build, protectedDir))
        assertFalse(RewindStaleOutputCleaner.isSafeToDelete(File("/w/p/build/reports").toPath(), build, subProtected))
        assertFalse(RewindStaleOutputCleaner.isSafeToDelete(subProtected.resolve("x.txt"), build, subProtected))
    }
}
