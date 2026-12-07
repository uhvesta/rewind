package dev.rewind.gradle

import org.gradle.testfixtures.ProjectBuilder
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
                "-ea",
                "-enableassertions",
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
        assertTrue(forwardedPairs.contains("-ea"), "Missing -ea in $lines")
        assertTrue(forwardedPairs.contains("--add-opens=java.base/java.lang=ALL-UNNAMED"), "Missing --add-opens in $lines")
        assertTrue(forwardedPairs.contains("--add-exports=java.base/sun.nio.ch=ALL-UNNAMED"), "Missing --add-exports in $lines")
        assertTrue(forwardedPairs.contains("-Dexample.custom.prop=propVal"), "Missing -D prop in $lines")
        assertFalse(forwardedPairs.any { it.startsWith("-Xmx") || it.startsWith("-Xms") || it.startsWith("-javaagent:") }, "Unexpected excluded arg in $forwardedPairs")
    }

    @Test
    fun `RewindTaskOrderService formats tab-delimited entries`(@TempDir projectDir: File) {
        assertEquals(
            ":sub:compileJava\tSuccess",
            RewindTaskOrderService.formatTaskOrderEntry(":sub:compileJava", "DefaultTaskSuccessResult")
        )
        assertEquals(
            ":sub:test\tUnknown",
            RewindTaskOrderService.formatTaskOrderEntry(":sub:test", "DefaultTaskResult")
        )

        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"task-order-delim-test\"")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }

            tasks.register("alpha") {
                doLast { println("ran alpha") }
            }

            tasks.register("beta") {
                doLast { println("ran beta") }
            }
            """.trimIndent()
        )

        GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("alpha", "beta", "-Prewind.taskOrderSeed=7")
            .build()

        val orderFile = File(projectDir, "build/reports/rewind/task-order.txt")
        assertTrue(orderFile.isFile, "Expected task-order.txt to be written")
        val taskLines = orderFile.readLines().filter { it.isNotBlank() && !it.startsWith("#") }
        assertTrue(taskLines.isNotEmpty(), "Expected recorded task lines")
        assertTrue(taskLines.all { line ->
            val parts = line.split('\t')
            parts.size == 2 && parts[0].startsWith(":") && parts[1].isNotBlank()
        }, "Expected tab-delimited <taskPath>\\t<outcome> lines, got: $taskLines")
    }

    @Test
    fun `tasks inject configuration-cache project directories and checkBuild forwards initScripts and pluginJar`(@TempDir tempDir: File) {
        val rootDir = File(tempDir, "root").apply { mkdirs() }
        val subDir = File(rootDir, "sub").apply { mkdirs() }
        val rootProject = ProjectBuilder.builder().withProjectDir(rootDir).build()
        val subProject = ProjectBuilder.builder().withName("sub").withParent(rootProject).withProjectDir(subDir).build()

        rootProject.plugins.apply(RewindPlugin::class.java)
        subProject.plugins.apply("java")
        subProject.plugins.apply(RewindPlugin::class.java)

        val checkTask = subProject.tasks.getByName("rewindCheck") as RewindCheckTask
        assertEquals(subDir.canonicalFile, checkTask.projectDirProp.get().asFile.canonicalFile)
        assertEquals(rootDir.canonicalFile, checkTask.projectRootDir.get().asFile.canonicalFile)

        val replayTask = subProject.tasks.getByName("rewindReplay") as RewindReplayTask
        assertEquals(subDir.canonicalFile, replayTask.projectDirProp.get().asFile.canonicalFile)
        assertEquals(rootDir.canonicalFile, replayTask.projectRootDir.get().asFile.canonicalFile)

        val forkTask = subProject.tasks.getByName("rewindFork") as RewindForkTask
        assertEquals(subDir.canonicalFile, forkTask.projectDirProp.get().asFile.canonicalFile)
        assertEquals(rootDir.canonicalFile, forkTask.projectRootDir.get().asFile.canonicalFile)

        val checkBuildTask = rootProject.tasks.getByName("rewindCheckBuild") as RewindCheckBuildTask
        assertEquals(rootDir.canonicalFile, checkBuildTask.projectRootDir.get().asFile.canonicalFile)
        assertTrue(checkBuildTask.initScripts.isPresent)
    }

    @Test
    fun `discoverTargets prefers test-suffixed concrete classes when filter is unset`(@TempDir classesDir: File) {
        fun writeClassHeader(pkgPath: String, name: String, accessFlags: Int) {
            val file = File(classesDir, "$pkgPath/$name.class").apply { parentFile.mkdirs() }
            file.writeBytes(
                byteArrayOf(
                    0xCA.toByte(), 0xFE.toByte(), 0xBA.toByte(), 0xBE.toByte(),
                    0x00, 0x00,
                    0x00, 0x3D,
                    0x00, 0x01,
                    ((accessFlags ushr 8) and 0xFF).toByte(),
                    (accessFlags and 0xFF).toByte()
                )
            )
        }

        writeClassHeader("com/example", "Helper", 0x0021)
        writeClassHeader("com/example", "AbstractFooTest", 0x0421)
        writeClassHeader("com/example", "FooTest", 0x0021)
        writeClassHeader("com/example", "BarTests", 0x0021)
        writeClassHeader("com/example", "BazSpec", 0x0021)
        writeClassHeader("com/example", "QuxIT", 0x0021)
        writeClassHeader("com/example", "FooTest\$Inner", 0x0021)

        assertEquals(
            listOf("com.example.BarTests", "com.example.BazSpec", "com.example.FooTest", "com.example.QuxIT"),
            RewindTaskSupport.discoverTargets(listOf(classesDir), null)
        )
        assertEquals(
            listOf("com.example.Helper"),
            RewindTaskSupport.discoverTargets(listOf(classesDir), "Helper")
        )

        val fallbackDir = File(classesDir.parentFile, "fallback").apply { mkdirs() }
        File(fallbackDir, "com/example/OnlyRunner.class").apply {
            parentFile.mkdirs()
            writeBytes(
                byteArrayOf(
                    0xCA.toByte(), 0xFE.toByte(), 0xBA.toByte(), 0xBE.toByte(),
                    0x00, 0x00, 0x00, 0x3D, 0x00, 0x01, 0x00, 0x21
                )
            )
        }
        assertEquals(
            listOf("com.example.OnlyRunner"),
            RewindTaskSupport.discoverTargets(listOf(fallbackDir), null)
        )
    }

    @Test
    fun `rewindCheckBuild forwards init-script and rewind pluginJar to child gradlew`(@TempDir projectDir: File) {
        val initScriptFile = File(projectDir, "custom-init.gradle.kts").apply {
            writeText("// empty test init script\n")
        }
        val fakePluginJar = File(projectDir, "fake-plugin.jar").apply {
            writeText("not-a-real-jar-just-for-prop")
        }
        val capturedChildArgs = File(projectDir, "child-args.txt")

        File(projectDir, "gradlew").apply {
            writeText(
                """
                #!/usr/bin/env sh
                printf '%s\n' "$@" > "${capturedChildArgs.absolutePath}"
                mkdir -p build/reports/rewind
                printf '# rewind task order seed=0\n:assemble\tSuccess\n' > build/reports/rewind/task-order.txt
                """.trimIndent()
            )
            setExecutable(true)
        }
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"check-build-forward-test\"")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }
            """.trimIndent()
        )

        GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${fakePluginJar.absolutePath}",
                "rewindCheckBuild",
                "-Prewind.buildTasks=assemble",
                "-Prewind.seeds=1"
            )
            .build()

        assertTrue(capturedChildArgs.isFile, "Expected fake gradlew to run and write child-args.txt")
        val childArgs = capturedChildArgs.readLines()
        val initScriptPairs = childArgs.zipWithNext().filter { it.first == "-I" }.map { it.second }
        assertTrue(
            initScriptPairs.any { File(it).canonicalFile == initScriptFile.canonicalFile },
            "Expected -I ${initScriptFile.absolutePath} in child args: $childArgs"
        )
        assertTrue(
            childArgs.contains("-Drewind.pluginJar=${fakePluginJar.absolutePath}"),
            "Expected -Drewind.pluginJar=${fakePluginJar.absolutePath} in child args: $childArgs"
        )
    }
}
