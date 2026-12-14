package dev.rewind.gradle

import org.gradle.api.Project
import org.gradle.api.tasks.testing.Test as GradleTestTask
import org.gradle.testfixtures.ProjectBuilder
import org.gradle.testkit.runner.GradleRunner
import org.gradle.testkit.runner.TaskOutcome
import java.lang.reflect.InvocationTargetException
import java.lang.reflect.Proxy
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNotEquals
import org.junit.jupiter.api.Assertions.assertNotNull
import org.junit.jupiter.api.Assertions.assertNull
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import java.io.File
import java.nio.charset.StandardCharsets
import java.nio.file.attribute.FileTime
import java.util.jar.JarEntry
import java.util.jar.JarFile
import java.util.jar.JarOutputStream
import java.util.zip.ZipEntry
import java.util.zip.ZipOutputStream

class RewindPluginTest {

    private fun buildPluginJar(target: File): File {
        val pluginClasspath = GradleRunner.create().withPluginClasspath().pluginClasspath
        JarOutputStream(target.outputStream()).use { jarOut ->
            val seen = HashSet<String>()
            // Write a clean, unsealed manifest first so no upstream manifest/signature entries leak in
            if (seen.add("META-INF/MANIFEST.MF")) {
                jarOut.putNextEntry(JarEntry("META-INF/MANIFEST.MF"))
                jarOut.write("Manifest-Version: 1.0\n".toByteArray(StandardCharsets.UTF_8))
                jarOut.closeEntry()
            }

            fun copyDirectoryEntries(dir: File) {
                if (!dir.isDirectory) return
                dir.walkTopDown().filter { it.isFile }.forEach { file ->
                    val relPath = file.relativeTo(dir).invariantSeparatorsPath
                    if (relPath.equals("META-INF/MANIFEST.MF", ignoreCase = true)) {
                        return@forEach
                    }
                    if (seen.add(relPath)) {
                        jarOut.putNextEntry(JarEntry(relPath))
                        file.inputStream().use { it.copyTo(jarOut) }
                        jarOut.closeEntry()
                    }
                }
            }

            for (entry in pluginClasspath) {
                if (entry.isDirectory) {
                    copyDirectoryEntries(entry)
                } else if (entry.isFile && entry.name.endsWith(".jar")) {
                    JarFile(entry).use { srcJar ->
                        val entries = srcJar.entries()
                        while (entries.hasMoreElements()) {
                            val srcEntry = entries.nextElement()
                            val name = srcEntry.name
                            if (srcEntry.isDirectory) continue
                            val upper = name.uppercase(java.util.Locale.ROOT)
                            if (upper == "META-INF/MANIFEST.MF" ||
                                upper == "META-INF/INDEX.LIST" ||
                                upper == "MODULE-INFO.CLASS" ||
                                upper.endsWith("/MODULE-INFO.CLASS") ||
                                (upper.startsWith("META-INF/") && (
                                    upper.endsWith(".SF") ||
                                        upper.endsWith(".DSA") ||
                                        upper.endsWith(".RSA") ||
                                        upper.endsWith(".EC") ||
                                        upper.startsWith("META-INF/SIG-")
                                    ))
                            ) {
                                continue
                            }
                            if (seen.add(name)) {
                                jarOut.putNextEntry(JarEntry(name))
                                srcJar.getInputStream(srcEntry).use { it.copyTo(jarOut) }
                                jarOut.closeEntry()
                            }
                        }
                    }
                }
            }

            val descriptorPath = "META-INF/gradle-plugins/dev.rewind.jvm.properties"
            if (seen.add(descriptorPath)) {
                jarOut.putNextEntry(JarEntry(descriptorPath))
                val descriptorFile = File("build/pluginDescriptors/dev.rewind.jvm.properties")
                if (descriptorFile.isFile) {
                    descriptorFile.inputStream().use { it.copyTo(jarOut) }
                } else {
                    jarOut.write("implementation-class=dev.rewind.gradle.RewindPlugin\n".toByteArray(StandardCharsets.UTF_8))
                }
                jarOut.closeEntry()
            }

            if ("dev/rewind/gradle/RewindPlugin.class" !in seen) {
                copyDirectoryEntries(File("build/classes/kotlin/main"))
            }
            check("dev/rewind/gradle/RewindPlugin.class" in seen) {
                "Incomplete plugin JAR built at ${target.absolutePath}: missing dev/rewind/gradle/RewindPlugin.class (classpath=$pluginClasspath)"
            }
        }
        return target
    }

    @Test
    fun `init script skips nested includeBuild and buildSrc`(@TempDir tempDir: File) {
        val initScriptText = checkNotNull(
            javaClass.classLoader.getResource("rewind-init.gradle.kts")
        ) { "rewind-init.gradle.kts resource missing" }.readText()
        val initScriptFile = File(tempDir, "rewind-init.gradle.kts").apply {
            writeText(initScriptText)
        }

        val pluginJar = buildPluginJar(File(tempDir, "rewind-gradle-plugin.jar"))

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
        assertFalse(lines.contains("--jvm-arg"), "Bare --jvm-arg token (rejected by rewindjvm) in $lines")
        val forwardedPairs = lines.filter { it.startsWith("--jvm-arg=") }.map { it.removePrefix("--jvm-arg=") }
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
        writeClassHeader("com/example", "FooInterface", 0x0601)
        writeClassHeader("com/example", "FooTest", 0x0021)
        writeClassHeader("com/example", "BarTests", 0x0021)
        writeClassHeader("com/example", "BazSpec", 0x0021)
        writeClassHeader("com/example", "QuxIT", 0x0021)
        writeClassHeader("com/example", "FooTest\$Inner", 0x0021)
        writeClassHeader("com/other", "OtherTest", 0x0021)

        assertEquals(
            listOf("com.example.BarTests", "com.example.BazSpec", "com.example.FooTest", "com.example.QuxIT", "com.other.OtherTest"),
            RewindTaskSupport.discoverTargets(listOf(classesDir), null)
        )
        assertEquals(
            listOf("com.example.BarTests", "com.example.BazSpec", "com.example.FooTest", "com.example.QuxIT"),
            RewindTaskSupport.discoverTargets(listOf(classesDir), "com.example.")
        )
        assertEquals(
            listOf("com.example.FooTest"),
            RewindTaskSupport.discoverTargets(listOf(classesDir), "Foo")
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

    @Test
    fun `rewindCheck runs per target class collects failures and formats keep-passing with K`(@TempDir projectDir: File) {
        val invocationsFile = File(projectDir, "invocations.txt")
        val fakeRewindBin = File(projectDir, "fake-rewindjvm.sh").apply {
            writeText(
                """
                #!/usr/bin/env sh
                if [ "${'$'}1" = "--version" ]; then echo "rewindjvm fake"; exit 0; fi
                printf '%s\n' "$*" >> "${invocationsFile.absolutePath}"
                for arg in "$@"; do
                  if [ "${'$'}arg" = "sample.AlphaTest" ]; then
                    echo '{"status":"fail","target":"sample.AlphaTest"}'
                    exit 1
                  fi
                done
                echo '{"status":"pass"}'
                """.trimIndent()
            )
            setExecutable(true)
        }

        File(projectDir, "src/test/java/sample/AlphaTest.java").apply {
            parentFile.mkdirs()
            writeText("package sample;\npublic class AlphaTest { public void a() {} }\n")
        }
        File(projectDir, "src/test/java/sample/BetaTest.java").apply {
            parentFile.mkdirs()
            writeText("package sample;\npublic class BetaTest { public void b() {} }\n")
        }

        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"multi-target-test\"")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }
            """.trimIndent()
        )

        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "rewindCheck",
                "-Prewind.rewindBinary=${fakeRewindBin.absolutePath}",
                "-Prewind.keepPassing=true",
                "-Prewind.granularity=sync"
            )
            .buildAndFail()

        assertTrue(invocationsFile.isFile, "Expected fake rewindjvm invocations file")
        val calls = invocationsFile.readLines()
        assertEquals(2, calls.size, "Expected 1 CLI invocation per target class, got: $calls")
        assertTrue(calls[0].endsWith("-- sample.AlphaTest"), "Expected first call for AlphaTest: ${calls[0]}")
        assertTrue(calls[1].endsWith("-- sample.BetaTest"), "Expected second call for BetaTest: ${calls[1]}")
        assertTrue(calls.all { it.contains("--keep-passing 1") }, "Expected --keep-passing 1 in all calls: $calls")
        assertTrue(calls.all { it.contains("--granularity sync") }, "Expected --granularity sync in all calls: $calls")

        assertTrue(result.output.contains("passed=1/2, failed=1/2"), "Expected summary in output: ${result.output}")
        val reportHtml = File(projectDir, "build/reports/rewind/index.html")
        assertTrue(reportHtml.isFile, "Expected combined HTML report")
        val reportText = reportHtml.readText()
        assertTrue(reportText.contains("sample.AlphaTest"))
        assertTrue(reportText.contains("sample.BetaTest"))
    }

    @Test
    fun `tier presets and overrides resolve cleanly while preserving backward-compatible defaults`(@TempDir tempDir: File) {
        val defaultProj = ProjectBuilder.builder().withProjectDir(File(tempDir, "default").apply { mkdirs() }).build()
        defaultProj.plugins.apply(RewindPlugin::class.java)
        val defaultExt = defaultProj.extensions.getByType(RewindExtension::class.java)
        val defaultSettings = RewindPlugin.resolveEffectiveSettings(defaultProj, defaultExt)
        assertEquals("full", defaultSettings.granularity)
        assertEquals("always", defaultSettings.recordEvents)
        assertFalse(defaultSettings.reuseForks)
        assertFalse(defaultSettings.preserveCache)
        assertFalse(defaultSettings.autoSeed)

        val fastProj = ProjectBuilder.builder().withProjectDir(File(tempDir, "fast").apply { mkdirs() }).build()
        fastProj.plugins.apply(RewindPlugin::class.java)
        val fastExt = fastProj.extensions.getByType(RewindExtension::class.java)
        fastExt.tier.set("fast")
        val fastSettings = RewindPlugin.resolveEffectiveSettings(fastProj, fastExt)
        assertEquals("sync", fastSettings.granularity)
        assertEquals("onFailure", fastSettings.recordEvents)
        assertTrue(fastSettings.reuseForks)
        assertTrue(fastSettings.preserveCache)
        assertTrue(fastSettings.autoSeed)

        fastExt.reuseForks.set(false)
        assertFalse(RewindPlugin.resolveEffectiveSettings(fastProj, fastExt).reuseForks)

        val balancedProj = ProjectBuilder.builder().withProjectDir(File(tempDir, "balanced").apply { mkdirs() }).build()
        balancedProj.plugins.apply(RewindPlugin::class.java)
        val balancedExt = balancedProj.extensions.getByType(RewindExtension::class.java)
        balancedExt.tier.set("balanced")
        val balancedSettings = RewindPlugin.resolveEffectiveSettings(balancedProj, balancedExt)
        assertEquals("full", balancedSettings.granularity)
        assertEquals("onFailure", balancedSettings.recordEvents)
        assertTrue(balancedSettings.reuseForks)
        assertFalse(balancedSettings.preserveCache)
        assertTrue(balancedSettings.autoSeed)

        val compProj = ProjectBuilder.builder().withProjectDir(File(tempDir, "comp").apply { mkdirs() }).build()
        compProj.plugins.apply(RewindPlugin::class.java)
        val compExt = compProj.extensions.getByType(RewindExtension::class.java)
        compExt.tier.set("comprehensive")
        val compSettings = RewindPlugin.resolveEffectiveSettings(compProj, compExt)
        assertEquals("full", compSettings.granularity)
        assertEquals("always", compSettings.recordEvents)
        assertFalse(compSettings.reuseForks)
        assertFalse(compSettings.preserveCache)
        assertFalse(compSettings.autoSeed)

        // CLI -Prewind.tier overrides extension tier
        compProj.extensions.extraProperties.set("rewind.tier", "fast")
        val overridden = RewindPlugin.resolveEffectiveSettings(compProj, compExt)
        assertEquals("sync", overridden.granularity)
        assertTrue(overridden.reuseForks)
        assertTrue(overridden.preserveCache)
        assertTrue(overridden.autoSeed)
    }

    @Test
    fun `fast tier configures Test forks granularity recordEvents and autoSeed`(@TempDir projectDir: File) {
        val fakeAgent = File(projectDir, "fake-agent.jar").apply { writeText("stub") }
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"fast-tier-test\"")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }

            tasks.test {
                forkEvery = 10
                maxParallelForks = 4
            }

            rewind {
                tier.set("fast")
                agentJar.set(file("${fakeAgent.absolutePath}"))
            }

            tasks.register("inspectTestConfig") {
                doLast {
                    val t = tasks.test.get()
                    println("FORK_EVERY=" + t.forkEvery)
                    println("MAX_PARALLEL_FORKS=" + t.maxParallelForks)
                    println("JVM_ARGS=" + t.allJvmArgs.joinToString("|"))
                }
            }
            """.trimIndent()
        )

        val fastResult = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("inspectTestConfig", "-Prewind.enabled=true")
            .build()

        assertTrue(fastResult.output.contains("FORK_EVERY=10"), fastResult.output)
        assertTrue(fastResult.output.contains("MAX_PARALLEL_FORKS=4"), fastResult.output)
        assertTrue(fastResult.output.contains("-Drewind.granularity=sync"), fastResult.output)
        assertTrue(fastResult.output.contains("-Drewind.recordEvents=onFailure"), fastResult.output)
        assertTrue(
            Regex("""-Drewind\.seed=\d+""").containsMatchIn(fastResult.output),
            "Expected auto-generated -Drewind.seed in ${fastResult.output}"
        )

        val compResult = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("inspectTestConfig", "-Prewind.enabled=true", "-Prewind.tier=comprehensive")
            .build()

        assertTrue(compResult.output.contains("FORK_EVERY=1"), compResult.output)
        assertTrue(compResult.output.contains("MAX_PARALLEL_FORKS=1"), compResult.output)
        assertTrue(compResult.output.contains("-Drewind.granularity=full"), compResult.output)
        assertTrue(compResult.output.contains("-Drewind.recordEvents=always"), compResult.output)
        assertTrue(compResult.output.contains("-Drewind.seed=0"), compResult.output)
    }

    @Test
    fun `autoSeed logs taskOrderSeed reproducer on Level 2 build failure`(@TempDir projectDir: File) {
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"autoseed-level2-test\"")
        File(projectDir, "build.gradle.kts").writeText(
            """
            import org.gradle.api.GradleException

            plugins {
                java
                id("dev.rewind.jvm")
            }

            rewind {
                autoSeed.set(true)
                preserveCache.set(true)
            }

            tasks.register("boom") {
                doLast { throw GradleException("simulated build failure") }
            }
            """.trimIndent()
        )

        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("boom")
            .buildAndFail()

        assertTrue(
            Regex("""\[rewind] Task order seed: \d+ \(reproduce with -Prewind\.taskOrderSeed=\d+\)""")
                .containsMatchIn(result.output),
            "Expected taskOrderSeed reproducer in output: ${result.output}"
        )
    }

    @Test
    fun `rewindEnabled disables junit5 parallel execution on Test jvmArgs`(@TempDir projectDir: File) {
        val fakeAgent = File(projectDir, "fake-agent.jar").apply { writeText("stub") }
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"junit-parallel-disable-test\"")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }

            tasks.test {
                systemProperty("junit.jupiter.execution.parallel.enabled", "true")
            }

            rewind {
                agentJar.set(file("${fakeAgent.absolutePath}"))
            }

            tasks.register("inspectParallelProp") {
                doLast {
                    val t = tasks.test.get()
                    println("RAW_JVM_ARGS=" + t.jvmArgs.orEmpty().joinToString("|"))
                    println("ALL_JVM_ARGS=" + t.allJvmArgs.joinToString("|"))
                    println("SYS_PROP=" + t.systemProperties["junit.jupiter.execution.parallel.enabled"])
                }
            }
            """.trimIndent()
        )

        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("inspectParallelProp", "-Prewind.enabled=true")
            .build()

        assertTrue(
            result.output.contains("RAW_JVM_ARGS=") &&
                result.output.contains("-Djunit.jupiter.execution.parallel.enabled=false"),
            "Expected -Djunit.jupiter.execution.parallel.enabled=false in Test.jvmArgs: ${result.output}"
        )
        assertTrue(
            result.output.contains("SYS_PROP=false"),
            "Expected overridden systemProperty junit.jupiter.execution.parallel.enabled=false: ${result.output}"
        )
    }

    @Test
    fun `init script configures multi-project build cleanly under isolated projects`(@TempDir tempDir: File) {
        val initScriptText = checkNotNull(
            javaClass.classLoader.getResource("rewind-init.gradle.kts")
        ) { "rewind-init.gradle.kts resource missing" }.readText()
        val initScriptFile = File(tempDir, "rewind-init.gradle.kts").apply {
            writeText(initScriptText)
        }

        val pluginJar = buildPluginJar(File(tempDir, "rewind-gradle-plugin.jar"))

        val fakeAgent = File(tempDir, "fake-agent.jar").apply { writeText("stub") }
        val projectDir = File(tempDir, "multi-isolated").apply { mkdirs() }
        File(projectDir, "settings.gradle.kts").writeText(
            """
            rootProject.name = "multi-isolated"
            include(":lib", ":app")
            """.trimIndent()
        )
        File(projectDir, "gradle.properties").writeText("org.gradle.unsafe.isolated-projects=true\n")
        File(projectDir, "build.gradle.kts").writeText("// root project without java plugin\n")

        val libDir = File(projectDir, "lib").apply { mkdirs() }
        File(libDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
            }
            """.trimIndent()
        )

        val appDir = File(projectDir, "app").apply { mkdirs() }
        File(appDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
            }
            dependencies {
                implementation(project(":lib"))
            }
            tasks.register("verifySubprojectConfigured") {
                val hasRewind = plugins.hasPlugin("dev.rewind.jvm")
                val testJvmArgs = tasks.test.map { it.allJvmArgs.joinToString("|") }
                doLast {
                    println("APP_HAS_REWIND=" + hasRewind)
                    println("APP_TEST_JVM_ARGS=" + testJvmArgs.get())
                }
            }
            """.trimIndent()
        )

        // 1. With plugin jar on initscript classpath under isolated-projects=true
        val withPlugin = GradleRunner.create()
            .withProjectDir(projectDir)
            .withArguments(
                ":app:verifySubprojectConfigured",
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Prewind.enabled=true",
                "-Prewind.agentJar=${fakeAgent.absolutePath}",
                "-Prewind.seed=7"
            )
            .build()

        assertTrue(withPlugin.output.contains("APP_HAS_REWIND=true"), withPlugin.output)
        assertTrue(withPlugin.output.contains("-Drewind.active=true"), withPlugin.output)
        assertTrue(withPlugin.output.contains("-Drewind.seed=7"), withPlugin.output)

        // 2. Fallback path (no plugin jar on initscript classpath) under isolated-projects=true
        val fallbackInitFile = File(tempDir, "rewind-init-nojar.gradle.kts").apply {
            writeText(
                initScriptText.replace(
                    "\"dev.rewind.gradle.RewindPlugin\"",
                    "\"dev.rewind.gradle.NonExistentPlugin\""
                )
            )
        }
        val fallback = GradleRunner.create()
            .withProjectDir(projectDir)
            .withArguments(
                ":app:verifySubprojectConfigured",
                "-I", fallbackInitFile.absolutePath,
                "-Prewind.enabled=true",
                "-Prewind.agentJar=${fakeAgent.absolutePath}",
                "-Prewind.seed=9"
            )
            .build()

        assertTrue(fallback.output.contains("APP_HAS_REWIND=false"), fallback.output)
        assertTrue(fallback.output.contains("-Drewind.active=true"), fallback.output)
        assertTrue(fallback.output.contains("-Drewind.seed=9"), fallback.output)
    }

    @Test
    fun `system property overrides gradle property for isolated-projects`(@TempDir tempDir: File) {
        val prevUnsafe = System.getProperty("org.gradle.unsafe.isolated-projects")
        val prevIso = System.getProperty("org.gradle.isolated-projects")
        try {
            val project = ProjectBuilder.builder().withProjectDir(tempDir).build()
            project.extensions.extraProperties.set("org.gradle.unsafe.isolated-projects", "true")

            System.clearProperty("org.gradle.unsafe.isolated-projects")
            System.clearProperty("org.gradle.isolated-projects")
            assertTrue(RewindPlugin.isIsolatedProjectsEnabled(project))

            System.setProperty("org.gradle.isolated-projects", "false")
            assertFalse(RewindPlugin.isIsolatedProjectsEnabled(project))

            System.clearProperty("org.gradle.isolated-projects")
            System.setProperty("org.gradle.unsafe.isolated-projects", "false")
            assertFalse(RewindPlugin.isIsolatedProjectsEnabled(project))
        } finally {
            if (prevUnsafe == null) {
                System.clearProperty("org.gradle.unsafe.isolated-projects")
            } else {
                System.setProperty("org.gradle.unsafe.isolated-projects", prevUnsafe)
            }
            if (prevIso == null) {
                System.clearProperty("org.gradle.isolated-projects")
            } else {
                System.setProperty("org.gradle.isolated-projects", prevIso)
            }
        }
    }

    @Test
    fun `rewindCheck sets JAVA_HOME and PATH from Test javaLauncher`(@TempDir projectDir: File) {
        val envFile = File(projectDir, "captured-env.txt")
        val fakeRewindBin = File(projectDir, "fake-rewindjvm.sh").apply {
            writeText(
                """
                #!/usr/bin/env sh
                printf 'JAVA_HOME=%s\nPATH=%s\n' "${'$'}JAVA_HOME" "${'$'}PATH" > "${envFile.absolutePath}"
                echo '{"status":"pass"}'
                """.trimIndent()
            )
            setExecutable(true)
        }
        val fakeAgent = File(projectDir, "fake-agent.jar").apply { writeText("stub") }
        File(projectDir, "src/test/java/sample/ToolchainSampleTest.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package sample;
                public class ToolchainSampleTest {
                    public void ok() {}
                }
                """.trimIndent()
            )
        }
        val currentFeature = Runtime.version().feature()
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"toolchain-java-home-test\"")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }
            java {
                toolchain {
                    languageVersion.set(JavaLanguageVersion.of($currentFeature))
                }
            }
            val expectedJavaHome = project.layout.buildDirectory.file("expected-java-home.txt")
            tasks.register("recordExpectedHome") {
                val out = expectedJavaHome
                val testTask = tasks.named<Test>("test")
                doLast {
                    val home = testTask.get().javaLauncher.get().metadata.installationPath.asFile.absolutePath
                    out.get().asFile.apply { parentFile.mkdirs(); writeText(home) }
                }
            }
            tasks.named("rewindCheck") {
                dependsOn("recordExpectedHome")
            }
            rewind {
                agentJar.set(file("${fakeAgent.absolutePath}"))
                rewindBinary.set("${fakeRewindBin.absolutePath}")
            }
            """.trimIndent()
        )

        GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("rewindCheck")
            .build()

        val expectedHome = File(projectDir, "build/expected-java-home.txt").readText().trim()
        assertTrue(expectedHome.isNotBlank())
        val envLines = envFile.readLines()
        val javaHomeLine = envLines.first { it.startsWith("JAVA_HOME=") }.removePrefix("JAVA_HOME=")
        val pathLine = envLines.first { it.startsWith("PATH=") }.removePrefix("PATH=")
        assertEquals(expectedHome, javaHomeLine)
        assertTrue(
            pathLine.startsWith(File(expectedHome, "bin").absolutePath),
            "Expected PATH to start with ${File(expectedHome, "bin").absolutePath}, got $pathLine"
        )
    }

    @Test
    fun `kotlin multiplatform plugin hooks instrument jvmTest and register rewindCheck`(@TempDir tempDir: File) {
        val initScriptText = checkNotNull(
            javaClass.classLoader.getResource("rewind-init.gradle.kts")
        ) { "rewind-init.gradle.kts resource missing" }.readText()
        val initScriptFile = File(tempDir, "rewind-init.gradle.kts").apply {
            writeText(initScriptText)
        }

        val pluginJar = buildPluginJar(File(tempDir, "rewind-gradle-plugin.jar"))

        val projectDir = File(tempDir, "kmp-project").apply { mkdirs() }
        val buildSrcDir = File(projectDir, "buildSrc").apply { mkdirs() }
        File(buildSrcDir, "build.gradle.kts").writeText(
            """
            plugins {
                `kotlin-dsl`
            }
            repositories {
                gradlePluginPortal()
            }
            """.trimIndent()
        )
        File(buildSrcDir, "src/main/kotlin/org.jetbrains.kotlin.multiplatform.gradle.kts").apply {
            parentFile.mkdirs()
            writeText(
                """
                val classesDir = layout.buildDirectory.dir("classes/kotlin/jvm/test")
                val jvmTestClasses by tasks.registering {
                    val outDir = classesDir
                    doLast {
                        val pkg = File(outDir.get().asFile, "sample")
                        pkg.mkdirs()
                        // Minimal valid classfile header (ACC_PUBLIC) for KmpSampleTest
                        File(pkg, "KmpSampleTest.class").writeBytes(
                            byteArrayOf(
                                0xCA.toByte(), 0xFE.toByte(), 0xBA.toByte(), 0xBE.toByte(),
                                0x00, 0x00, 0x00, 0x3D, 0x00, 0x01, 0x00, 0x21
                            )
                        )
                    }
                }
                val jvmTest by tasks.registering(Test::class) {
                    dependsOn(jvmTestClasses)
                    testClassesDirs = files(classesDir).builtBy(jvmTestClasses)
                    classpath = files(classesDir)
                }
                """.trimIndent()
            )
        }

        val fakeAgent = File(tempDir, "fake-agent.jar").apply { writeText("stub") }
        val argsFile = File(tempDir, "kmp-captured-args.txt")
        val fakeRewindBin = File(tempDir, "fake-rewindjvm.sh").apply {
            writeText(
                """
                #!/usr/bin/env sh
                printf '%s\n' "$@" > "${argsFile.absolutePath}"
                echo '{"status":"pass"}'
                """.trimIndent()
            )
            setExecutable(true)
        }

        File(projectDir, "settings.gradle.kts").writeText(
            """
            rootProject.name = "kmp-sample"
            include(":kmp-lib")
            """.trimIndent()
        )
        File(projectDir, "build.gradle.kts").writeText("// root project\n")
        val subDir = File(projectDir, "kmp-lib").apply { mkdirs() }
        File(subDir, "build.gradle.kts").writeText(
            """
            plugins {
                id("org.jetbrains.kotlin.multiplatform")
            }
            tasks.register("inspectKmpJvmTest") {
                val jvmArgsProvider = tasks.named<Test>("jvmTest").map { it.allJvmArgs.joinToString("|") }
                doLast {
                    println("KMP_JVM_ARGS=" + jvmArgsProvider.get())
                }
            }
            """.trimIndent()
        )

        // 1) Init script + RewindPlugin: instruments jvmTest and registers rewindCheck wired to jvmTest
        val kmpInspect = GradleRunner.create()
            .withProjectDir(projectDir)
            .withArguments(
                ":kmp-lib:inspectKmpJvmTest",
                ":kmp-lib:rewindCheck",
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Prewind.enabled=true",
                "-Prewind.agentJar=${fakeAgent.absolutePath}",
                "-Prewind.rewindBinary=${fakeRewindBin.absolutePath}",
                "-Prewind.seed=11"
            )
            .build()

        assertTrue(kmpInspect.output.contains("-Drewind.active=true"), kmpInspect.output)
        assertTrue(kmpInspect.output.contains("-Drewind.seed=11"), kmpInspect.output)
        assertTrue(argsFile.isFile, "Expected rewindCheck to execute on KMP subproject")
        val capturedArgs = argsFile.readLines()
        assertTrue(capturedArgs.contains("sample.KmpSampleTest"), "Expected KmpSampleTest target in $capturedArgs")

        // 2) Fallback path in rewind-init.gradle.kts also instruments KMP jvmTest
        val fallbackInit = File(tempDir, "rewind-init-kmp-fallback.gradle.kts").apply {
            writeText(
                initScriptText.replace(
                    "\"dev.rewind.gradle.RewindPlugin\"",
                    "\"dev.rewind.gradle.NonExistentPlugin\""
                )
            )
        }
        val fallbackRun = GradleRunner.create()
            .withProjectDir(projectDir)
            .withArguments(
                ":kmp-lib:inspectKmpJvmTest",
                "-I", fallbackInit.absolutePath,
                "-Prewind.enabled=true",
                "-Prewind.agentJar=${fakeAgent.absolutePath}",
                "-Prewind.seed=19"
            )
            .build()

        assertTrue(fallbackRun.output.contains("-Drewind.active=true"), fallbackRun.output)
        assertTrue(fallbackRun.output.contains("-Drewind.seed=19"), fallbackRun.output)
    }

    @Test
    fun `applyDeterministicTaskOrder scopes large monorepos and skips native js publish tasks`(@TempDir tempDir: File) {
        assertTrue(RewindPlugin.shouldSkipTaskForOrdering("publishAllPublicationsToMavenRepository"))
        assertTrue(RewindPlugin.shouldSkipTaskForOrdering("signJvmPublication"))
        assertTrue(RewindPlugin.shouldSkipTaskForOrdering("spotlessCheck"))
        assertTrue(RewindPlugin.shouldSkipTaskForOrdering("dokkaHtml"))
        assertTrue(RewindPlugin.shouldSkipTaskForOrdering("javadoc"))
        assertTrue(RewindPlugin.shouldSkipTaskForOrdering("jsBrowserTest"))
        assertTrue(RewindPlugin.shouldSkipTaskForOrdering("wasmJsTest"))
        assertTrue(RewindPlugin.shouldSkipTaskForOrdering("iosArm64Test"))
        assertTrue(RewindPlugin.shouldSkipTaskForOrdering("macosArm64Test"))
        assertTrue(RewindPlugin.shouldSkipTaskForOrdering("linuxX64Test"))
        assertTrue(RewindPlugin.shouldSkipTaskForOrdering("mingwX64Test"))
        assertTrue(RewindPlugin.shouldSkipTaskForOrdering("nativeTest"))
        assertTrue(RewindPlugin.shouldSkipTaskForOrdering("linkDebugTestLinuxX64"))
        assertTrue(RewindPlugin.shouldSkipTaskForOrdering("cinteropMyLib"))
        assertTrue(RewindPlugin.shouldSkipTaskForOrdering("compileKotlinJs"))
        assertTrue(RewindPlugin.shouldSkipTaskForOrdering("compileTestKotlinJs"))
        assertTrue(RewindPlugin.shouldSkipTaskForOrdering("compileKotlinWasmJs"))
        assertTrue(RewindPlugin.shouldSkipTaskForOrdering("compileTestKotlinWasmJs"))
        assertTrue(RewindPlugin.shouldSkipTaskForOrdering("kotlinNodeJsSetup"))
        assertTrue(RewindPlugin.shouldSkipTaskForOrdering("kotlinNpmInstall"))
        assertTrue(RewindPlugin.shouldSkipTaskForOrdering("tvosArm64Test"))
        assertTrue(RewindPlugin.shouldSkipTaskForOrdering("watchosArm64Test"))
        assertTrue(RewindPlugin.shouldSkipTaskForOrdering("embedAndSignAppleFrameworkForXcode"))
        assertTrue(RewindPlugin.shouldSkipTaskForOrdering("podInstall"))
        assertFalse(RewindPlugin.shouldSkipTaskForOrdering("jvmTest"))
        assertFalse(RewindPlugin.shouldSkipTaskForOrdering("compileKotlinJvm"))
        assertFalse(RewindPlugin.shouldSkipTaskForOrdering("compileTestKotlinJvm"))
        assertFalse(RewindPlugin.shouldSkipTaskForOrdering("compileKotlin"))
        assertFalse(RewindPlugin.shouldSkipTaskForOrdering("test"))
        assertFalse(RewindPlugin.shouldSkipTaskForOrdering("check"))

        // ProjectBuilder check with > 20 subprojects: selectProjectsToOrder includes all eligible projects
        // (without dropping cross-project dependsOn/finalizedBy targets) while closure discovery remains lazy.
        val rootDir = File(tempDir, "pb-mono").apply { mkdirs() }
        val rootProject = ProjectBuilder.builder().withProjectDir(rootDir).build()
        val subs = (1..22).map { i ->
            val dir = File(rootDir, "sub$i").apply { mkdirs() }
            val sub = ProjectBuilder.builder().withName("sub$i").withParent(rootProject).withProjectDir(dir).build()
            sub.plugins.apply("java")
            sub
        }
        subs[4].dependencies.add("implementation", subs[1]) // :sub5 depends on :sub2
        rootProject.gradle.startParameter.setTaskNames(listOf(":sub5:testClasses"))
        val selected = RewindPlugin.selectProjectsToOrder(rootProject).map { it.path }.toSet()
        assertEquals((listOf(":") + (1..22).map { ":sub$it" }).toSet(), selected)

        // End-to-end GradleRunner check: >20 subprojects where unrelated subprojects have throwing lazy tasks
        val monoDir = File(tempDir, "runner-mono").apply { mkdirs() }
        val includes = (1..22).joinToString(", ") { "\":sub$it\"" }
        File(monoDir, "settings.gradle.kts").writeText(
            """
            rootProject.name = "mono-test"
            include($includes)
            """.trimIndent()
        )
        File(monoDir, "build.gradle.kts").writeText(
            """
            plugins {
                id("dev.rewind.jvm")
            }
            """.trimIndent()
        )
        for (i in 1..22) {
            val sDir = File(monoDir, "sub$i").apply { mkdirs() }
            val extra = if (i == 5) {
                """
                dependencies {
                    implementation(project(":sub2"))
                }
                tasks.register("alpha") {
                    doLast { println("RAN_SUB5_ALPHA") }
                }
                tasks.register("iosArm64Test") {
                    throw org.gradle.api.GradleException("Must skip ios* task realization")
                }
                """.trimIndent()
            } else if (i == 2) {
                """
                tasks.register("helper") {
                    doLast { println("RAN_SUB2_HELPER") }
                }
                """.trimIndent()
            } else {
                """
                tasks.register("unrelatedBrokenTask") {
                    throw org.gradle.api.GradleException("Must not realize unrelated subproject sub$i")
                }
                """.trimIndent()
            }
            File(sDir, "build.gradle.kts").writeText(
                """
                plugins {
                    java
                }
                $extra
                """.trimIndent()
            )
        }

        val monoResult = GradleRunner.create()
            .withProjectDir(monoDir)
            .withPluginClasspath()
            .withArguments(":sub5:alpha", "-Prewind.taskOrderSeed=42")
            .build()
        assertTrue(monoResult.output.contains("RAN_SUB5_ALPHA"), monoResult.output)
    }

    @Test
    fun `rewindCheckBuild splits space and comma buildTasks and forwards no-daemon and max-workers`(@TempDir tempDir: File) {
        assertEquals(listOf(":a:test", ":b:test"), RewindCheckBuildTask.parseBuildTasks(":a:test,:b:test"))
        assertEquals(listOf(":a:test", ":b:test"), RewindCheckBuildTask.parseBuildTasks("  :a:test   :b:test  "))
        assertEquals(
            listOf(":a:test", ":b:test", ":c:check"),
            RewindCheckBuildTask.parseBuildTasks(":a:test, :b:test  :c:check")
        )

        val cmd = RewindCheckBuildTask.buildGradleCommand(
            gradleCmd = "./gradlew",
            tasks = listOf(":a:test", ":b:test"),
            initScripts = listOf("/tmp/init.gradle.kts"),
            pluginJar = "/tmp/plugin.jar",
            seed = 12L,
            noDaemon = true,
            maxWorkers = 2
        )
        assertTrue(cmd.contains("--no-daemon"), "Expected --no-daemon in $cmd")
        assertTrue(cmd.contains("--max-workers=2"), "Expected --max-workers=2 in $cmd")
        assertTrue(cmd.containsAll(listOf(":a:test", ":b:test")))

        // Verify plugin wires noDaemon and maxWorkers from startParameter / properties onto RewindCheckBuildTask
        val rootDir = File(tempDir, "checkbuild-root").apply { mkdirs() }
        val rootProject = ProjectBuilder.builder().withProjectDir(rootDir).build()
        rootProject.gradle.startParameter.maxWorkerCount = 2
        rootProject.extensions.extraProperties.set("org.gradle.daemon", "false")
        rootProject.plugins.apply(RewindPlugin::class.java)
        val task = rootProject.tasks.getByName("rewindCheckBuild") as RewindCheckBuildTask
        assertTrue(task.noDaemon.getOrElse(false))
        assertEquals(2, task.maxWorkers.orNull)
    }

    @Test
    fun `rewind enabled preserves ConfigurableFileCollection on Test classpath`(@TempDir projectDir: File) {
        File(projectDir, "settings.gradle.kts").writeText(
            """
            rootProject.name = "armeria-classpath-test"
            """.trimIndent()
        )
        File(projectDir, "build.gradle.kts").writeText(
            """
            import org.gradle.api.file.ConfigurableFileCollection

            plugins {
                java
                id("dev.rewind.jvm")
            }

            tasks.register("verifyClasspathType") {
                doLast {
                    val testTask = tasks.named("test", Test::class.java).get()
                    val cp = testTask.classpath
                    check(cp is ConfigurableFileCollection) {
                        "Expected Test.classpath to remain ConfigurableFileCollection, got ${'$'}{cp::class.java.name}"
                    }
                    check(cp.files.any { it.name.contains("rewind-junit") }) {
                        "Expected rewind-junit.jar in Test.classpath: ${'$'}{cp.files}"
                    }
                    println("VERIFIED_CONFIGURABLE_CP")
                }
            }
            """.trimIndent()
        )

        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("verifyClasspathType", "-Prewind.enabled=true")
            .build()
        assertTrue(result.output.contains("VERIFIED_CONFIGURABLE_CP"), result.output)
    }

    @Test
    fun `deterministic task ordering excludes CLI -x tasks without DetermineExecutionPlanAction NPE`(@TempDir projectDir: File) {
        File(projectDir, "settings.gradle.kts").writeText(
            """
            rootProject.name = "excluded-task-order-test"
            include(":sub1", ":sub2")
            """.trimIndent()
        )
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                id("dev.rewind.jvm")
            }
            tasks.register("rootTask") {
                dependsOn(":sub1:check", ":sub2:check")
                doLast { println("RAN_ROOT_TASK") }
            }
            """.trimIndent()
        )
        for (sub in listOf("sub1", "sub2")) {
            val subDir = File(projectDir, sub).apply { mkdirs() }
            File(subDir, "build.gradle.kts").writeText(
                """
                plugins {
                    java
                }
                tasks.named("check") {
                    doLast { println("RAN_${sub.uppercase()}_CHECK") }
                }
                """.trimIndent()
            )
        }

        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("rootTask", "-x", ":sub1:check", "-x", "test", "-Prewind.taskOrderSeed=42")
            .build()
        assertTrue(result.output.contains("RAN_ROOT_TASK"), result.output)
        assertTrue(result.output.contains("RAN_SUB2_CHECK"), result.output)
        assertFalse(result.output.contains("RAN_SUB1_CHECK"), result.output)
        assertTrue(RewindPlugin.isTaskExcludedByCli("check", ":sub1:check", setOf(":sub1:check")))
        assertTrue(RewindPlugin.isTaskExcludedByCli("check", ":sub1:check", setOf("sub1:check")))
        assertTrue(RewindPlugin.isTaskExcludedByCli("test", ":sub1:test", setOf("test")))
        assertFalse(RewindPlugin.isTaskExcludedByCli("check", ":sub2:check", setOf(":sub1:check")))
    }

    @Test
    fun `deterministic task ordering preserves Test classpath buildDependencies edges without cycles`(@TempDir projectDir: File) {
        File(projectDir, "settings.gradle.kts").writeText(
            """
            rootProject.name = "test-classpath-dag-test"
            include(":api", ":core")
            """.trimIndent()
        )
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                id("dev.rewind.jvm")
            }
            """.trimIndent()
        )
        val apiDir = File(projectDir, "api").apply { mkdirs() }
        File(apiDir, "build.gradle.kts").writeText(
            """
            plugins {
                `java-library`
            }
            val testArtifacts by configurations.creating
            val testJar by tasks.registering(Jar::class) {
                archiveClassifier.set("tests")
                from(sourceSets["test"].output)
                doLast { println("RAN_API_TEST_JAR") }
            }
            artifacts {
                add("testArtifacts", testJar)
            }
            """.trimIndent()
        )
        File(apiDir, "src/test/java/api/ApiHelper.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package api;
                public class ApiHelper {
                    public static int answer() { return 42; }
                }
                """.trimIndent()
            )
        }
        val coreDir = File(projectDir, "core").apply { mkdirs() }
        File(coreDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
            }
            repositories { mavenCentral() }
            dependencies {
                testImplementation(project(":api"))
                testRuntimeOnly(project(path = ":api", configuration = "testArtifacts"))
            }
            tasks.named<Test>("test") {
                doFirst { println("RUNNING_CORE_TEST") }
            }
            """.trimIndent()
        )
        File(coreDir, "src/test/java/core/CoreTest.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package core;
                public class CoreTest {
                    public static void main(String[] args) {}
                }
                """.trimIndent()
            )
        }

        // Run across multiple seeds to ensure :api:testJar -> :core:test is never inverted into a cycle
        for (seed in listOf(1L, 2L, 7L, 42L, 99L)) {
            val result = GradleRunner.create()
                .withProjectDir(projectDir)
                .withPluginClasspath()
                .withArguments(":core:test", "-Prewind.taskOrderSeed=$seed", "--rerun-tasks")
                .build()
            val jarIdx = result.output.indexOf("RAN_API_TEST_JAR")
            val testIdx = result.output.indexOf("RUNNING_CORE_TEST")
            assertTrue(jarIdx >= 0 && testIdx > jarIdx, "Expected :api:testJar before :core:test for seed=$seed:\n${result.output}")
        }
    }

    @Test
    fun `internalBuildNames excludes kotlin and testFixtures tasks from artificial pairwise ordering`(@TempDir projectDir: File) {
        File(projectDir, "settings.gradle.kts").writeText(
            """
            rootProject.name = "kotlin-testfixtures-order-test"
            """.trimIndent()
        )
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }

            val internalNames = listOf(
                "compileKotlin",
                "compileTestKotlin",
                "compileTestFixturesJava",
                "compileTestFixturesKotlin",
                "processTestFixturesResources",
                "testFixturesClasses"
            )
            for (n in internalNames) {
                tasks.register(n) {
                    doLast { println("RAN_" + name) }
                }
            }
            tasks.register("alpha") {
                doLast { println("RAN_alpha") }
            }
            tasks.register("verifyNoArtificialEdges") {
                doLast {
                    val alphaTask = tasks.getByName("alpha")
                    for (n in internalNames) {
                        val t = tasks.getByName(n)
                        val tSra = t.shouldRunAfter.getDependencies(t).map { it.name }
                        val alphaSra = alphaTask.shouldRunAfter.getDependencies(alphaTask).map { it.name }
                        check("alpha" !in tSra) { "Unexpected shouldRunAfter edge alpha -> ${'$'}n: ${'$'}tSra" }
                        check(n !in alphaSra) { "Unexpected shouldRunAfter edge ${'$'}n -> alpha: ${'$'}alphaSra" }
                    }
                    println("VERIFIED_NO_ARTIFICIAL_EDGES")
                }
            }
            """.trimIndent()
        )

        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("verifyNoArtificialEdges", "-Prewind.taskOrderSeed=17")
            .build()
        assertTrue(result.output.contains("VERIFIED_NO_ARTIFICIAL_EDGES"), result.output)
    }

    @Test
    fun `rewind-init script avoids Kotlin 1_5 APIs and parses fallback properties`(@TempDir tempDir: File) {
        val initScriptText = checkNotNull(
            javaClass.classLoader.getResource("rewind-init.gradle.kts")
        ) { "rewind-init.gradle.kts resource missing" }.readText()

        assertFalse(initScriptText.contains(".lowercase("), "Must avoid Kotlin 1.5+ lowercase() for Gradle 7.4");
        assertFalse(initScriptText.contains(".toLowerCase("), "Must avoid deprecated toLowerCase() for Gradle 9.4+ / Kotlin 2.3+")
        assertFalse(initScriptText.contains("toBooleanStrictOrNull"), "Must avoid Kotlin 1.5+ toBooleanStrictOrNull() for Gradle 7.4")
        assertTrue(initScriptText.contains("setForkEvery(1L)"), "Must use setForkEvery(1L) for Gradle 7.4 compatibility")

        val fallbackInitFile = File(tempDir, "rewind-init-fallback.gradle.kts").apply {
            writeText(
                initScriptText.replace(
                    "\"dev.rewind.gradle.RewindPlugin\"",
                    "\"dev.rewind.gradle.NonExistentPlugin\""
                )
            )
        }
        val fakeAgent = File(tempDir, "fake-agent.jar").apply { writeText("stub") }
        val projectDir = File(tempDir, "fallback-props").apply { mkdirs() }
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"fallback-props\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
            }
            tasks.register("verifyFallbackProps") {
                val forkEveryProp = tasks.test.map { it.forkEvery }
                val jvmArgsProp = tasks.test.map { it.allJvmArgs.joinToString("|") }
                doLast {
                    println("FORK_EVERY=" + forkEveryProp.get())
                    println("JVM_ARGS=" + jvmArgsProp.get())
                }
            }
            """.trimIndent()
        )

        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withArguments(
                "verifyFallbackProps",
                "-I", fallbackInitFile.absolutePath,
                "-Prewind.enabled=true",
                "-Prewind.agentJar=${fakeAgent.absolutePath}",
                "-Prewind.tier=FAST",
                "-Prewind.reuseForks=FALSE",
                "-Prewind.preserveCache=False",
                "-Prewind.autoSeed=FALSE"
            )
            .build()

        assertTrue(result.output.contains("FORK_EVERY=1"), result.output)
        assertTrue(result.output.contains("-Drewind.granularity=sync"), result.output)
        assertTrue(result.output.contains("-Drewind.recordEvents=onFailure"), result.output)
        assertTrue(result.output.contains("-Drewind.seed=0"), result.output)
    }

    private fun writeJarWithEntries(
        target: File,
        entries: List<Triple<String, ByteArray, Pair<Long, ByteArray?>>>
    ) {
        target.parentFile.mkdirs()
        ZipOutputStream(target.outputStream()).use { zos ->
            for ((name, bytes, meta) in entries) {
                val (timeMillis, extra) = meta
                val entry = ZipEntry(name)
                entry.lastModifiedTime = FileTime.fromMillis(timeMillis)
                if (extra != null) {
                    entry.extra = extra
                }
                zos.putNextEntry(entry)
                zos.write(bytes)
                zos.closeEntry()
            }
        }
    }

    private fun prepareInitAndPluginJar(tempDir: File): Pair<File, File> {
        val initScriptText = checkNotNull(
            javaClass.classLoader.getResource("rewind-init.gradle.kts")
        ) { "rewind-init.gradle.kts resource missing" }.readText()
        val initScriptFile = File(tempDir, "rewind-init.gradle.kts").apply {
            writeText(initScriptText)
        }
        val pluginJar = buildPluginJar(File(tempDir, "rewind-gradle-plugin.jar"))
        return initScriptFile to pluginJar
    }

    @Test
    fun `RewindArtifactAuditor detects reproducible, timestamp, order, combined, extra, and text diffs`(@TempDir tempDir: File) {
        val fixedTime = 1_700_000_000_000L
        val otherTime = 1_700_000_120_000L
        val manifestV1 = "Manifest-Version: 1.0\nBuilt-By: alice\n".toByteArray(StandardCharsets.UTF_8)
        val manifestV2 = "Manifest-Version: 1.0\nBuilt-By: bob\n".toByteArray(StandardCharsets.UTF_8)
        val propsBytes = "version=1.0.0\n".toByteArray(StandardCharsets.UTF_8)
        val classBytes = byteArrayOf(0xCA.toByte(), 0xFE.toByte(), 0xBA.toByte(), 0xBE.toByte(), 1, 2, 3, 4)

        // 1. Identical reproducible JARs -> null (0 diffs)
        val jarReproA = File(tempDir, "repro-a.jar")
        val jarReproB = File(tempDir, "repro-b.jar")
        writeJarWithEntries(
            jarReproA,
            listOf(
                Triple("META-INF/MANIFEST.MF", manifestV1, fixedTime to null),
                Triple("app.properties", propsBytes, fixedTime to null),
                Triple("pkg/Main.class", classBytes, fixedTime to null)
            )
        )
        writeJarWithEntries(
            jarReproB,
            listOf(
                Triple("META-INF/MANIFEST.MF", manifestV1, fixedTime to null),
                Triple("app.properties", propsBytes, fixedTime to null),
                Triple("pkg/Main.class", classBytes, fixedTime to null)
            )
        )
        assertNull(
            RewindArtifactAuditor.diffArtifacts(
                jarReproA, jarReproB, "build/libs/app.jar", ":jar", "run-0", "run-1"
            )
        )

        // 2. Timestamp + 0x5455 Info-ZIP extended timestamp extra field difference ONLY
        val extTsA = byteArrayOf(
            0x55, 0x54, 0x05, 0x00, 0x01,
            0x10, 0x20, 0x30, 0x40
        )
        val extTsB = byteArrayOf(
            0x55, 0x54, 0x05, 0x00, 0x01,
            0x50, 0x60, 0x70, 0x71
        )
        val jarTsA = File(tempDir, "ts-a.jar")
        val jarTsB = File(tempDir, "ts-b.jar")
        writeJarWithEntries(
            jarTsA,
            listOf(
                Triple("META-INF/MANIFEST.MF", manifestV1, fixedTime to extTsA),
                Triple("pkg/Main.class", classBytes, fixedTime to null)
            )
        )
        writeJarWithEntries(
            jarTsB,
            listOf(
                Triple("META-INF/MANIFEST.MF", manifestV1, otherTime to extTsB),
                Triple("pkg/Main.class", classBytes, otherTime to null)
            )
        )
        val tsReport = RewindArtifactAuditor.diffArtifacts(
            jarTsA, jarTsB, "build/libs/app.jar", ":jar", "run-0", "run-1"
        )
        assertNotNull(tsReport)
        assertEquals(listOf("timestamp_difference"), tsReport!!.summaryKinds)
        assertTrue(tsReport.remediation.contains("isPreserveFileTimestamps = false"))

        // 3. Entry order difference only
        val jarOrderB = File(tempDir, "order-b.jar")
        writeJarWithEntries(
            jarOrderB,
            listOf(
                Triple("pkg/Main.class", classBytes, fixedTime to null),
                Triple("app.properties", propsBytes, fixedTime to null),
                Triple("META-INF/MANIFEST.MF", manifestV1, fixedTime to null)
            )
        )
        val orderReport = RewindArtifactAuditor.diffArtifacts(
            jarReproA, jarOrderB, "build/libs/app.jar", ":jar", "run-0", "run-1"
        )
        assertNotNull(orderReport)
        assertEquals(listOf("entry_order_difference"), orderReport!!.summaryKinds)
        assertTrue(orderReport.remediation.contains("isReproducibleFileOrder = true"))

        // 4. Adding 1 extra entry at index 0 must emit ONLY extra_entry (no false entry_order_difference!)
        val jarExtra = File(tempDir, "extra.jar")
        writeJarWithEntries(
            jarExtra,
            listOf(
                Triple("EXTRA.txt", "extra\n".toByteArray(StandardCharsets.UTF_8), fixedTime to null),
                Triple("META-INF/MANIFEST.MF", manifestV1, fixedTime to null),
                Triple("app.properties", propsBytes, fixedTime to null),
                Triple("pkg/Main.class", classBytes, fixedTime to null)
            )
        )
        val extraReport = RewindArtifactAuditor.diffArtifacts(
            jarReproA, jarExtra, "build/libs/app.jar", ":jar", "run-0", "run-1"
        )
        assertNotNull(extraReport)
        assertEquals(listOf("extra_entry"), extraReport!!.summaryKinds)

        // 5. Combined timestamp AND entry order difference preserves BOTH
        val jarBoth = File(tempDir, "both.jar")
        writeJarWithEntries(
            jarBoth,
            listOf(
                Triple("pkg/Main.class", classBytes, otherTime to null),
                Triple("app.properties", propsBytes, otherTime to null),
                Triple("META-INF/MANIFEST.MF", manifestV1, otherTime to null)
            )
        )
        val bothReport = RewindArtifactAuditor.diffArtifacts(
            jarReproA, jarBoth, "build/libs/app.jar", ":jar", "run-0", "run-1"
        )
        assertNotNull(bothReport)
        assertTrue("timestamp_difference" in bothReport!!.summaryKinds, "${bothReport.summaryKinds}")
        assertTrue("entry_order_difference" in bothReport.summaryKinds, "${bothReport.summaryKinds}")

        // 6. Text content difference reports 1-based line diff detail
        val jarTextB = File(tempDir, "text-b.jar")
        writeJarWithEntries(
            jarTextB,
            listOf(
                Triple("META-INF/MANIFEST.MF", manifestV2, fixedTime to null),
                Triple("app.properties", propsBytes, fixedTime to null),
                Triple("pkg/Main.class", classBytes, fixedTime to null)
            )
        )
        val textReport = RewindArtifactAuditor.diffArtifacts(
            jarReproA, jarTextB, "build/libs/app.jar", ":jar", "run-0", "run-1"
        )
        assertNotNull(textReport)
        assertEquals(listOf("content_difference"), textReport!!.summaryKinds)
        val diffDetail = textReport.entryDiffs.first().detail
        assertTrue(diffDetail.contains("line 2"), "Expected line 2 in $diffDetail")
        assertTrue(diffDetail.contains("alice") && diffDetail.contains("bob"), "Expected snippet in $diffDetail")
    }

    @Test
    fun `RewindJson and analyzeTaskGraphOverlaps handle sibling paths, shouldRunAfter, and all overlap kinds`(@TempDir tempDir: File) {
        val sampleJson = RewindJson.write(
            linkedMapOf(
                "schemaVersion" to RewindHermeticityAuditor.SCHEMA_VERSION,
                "count" to 3,
                "flag" to true,
                "items" to listOf("a", "b\"c\nd"),
                "nested" to linkedMapOf("k" to null)
            )
        )
        val parsed = RewindJson.asObject(RewindJson.parse(sampleJson))
        assertEquals(RewindHermeticityAuditor.SCHEMA_VERSION, RewindJson.asString(parsed["schemaVersion"]))
        assertEquals(3, RewindJson.asInt(parsed["count"]))
        assertTrue(RewindJson.asBoolean(parsed["flag"]))
        assertEquals(listOf("a", "b\"c\nd"), RewindJson.asStringList(parsed["items"]))

        val project = ProjectBuilder.builder().withProjectDir(tempDir).build()
        val fooFile = File(tempDir, "build/foo")
        val foobarFile = File(tempDir, "build/foobar")
        val sharedOut = File(tempDir, "build/shared")
        val selfDir = File(tempDir, "build/self").apply { mkdirs(); File(this, "data.txt").writeText("self") }
        val unorderedDir = File(tempDir, "build/unordered").apply { mkdirs(); File(this, "data.txt").writeText("unord") }
        val invertedDir = File(tempDir, "build/inverted").apply { mkdirs(); File(this, "data.txt").writeText("inv") }

        val tSiblingA = project.tasks.register("siblingA") {
            outputs.file(fooFile)
            doLast {}
        }.get()
        val tSiblingB = project.tasks.register("siblingB") {
            inputs.file(foobarFile)
            doLast {}
        }.get()

        val tSelf = project.tasks.register("selfOverlap") {
            inputs.dir(selfDir)
            outputs.dir(selfDir)
            doLast {}
        }.get()

        val tWrite1 = project.tasks.register("writeOne") {
            outputs.dir(sharedOut)
            doLast {}
        }.get()
        val tWrite2 = project.tasks.register("writeTwo") {
            outputs.dir(File(sharedOut, "sub/out.txt"))
            doLast {}
        }.get()

        val tUnorderedWriter = project.tasks.register("unorderedWriter") {
            outputs.dir(unorderedDir)
            doLast {}
        }.get()
        val tUnorderedReader = project.tasks.register("unorderedReader") {
            inputs.dir(unorderedDir)
            shouldRunAfter(tUnorderedWriter) // shouldRunAfter must NOT suppress overlap!
            doLast {}
        }.get()

        val tInvertedReader = project.tasks.register("invertedReader") {
            inputs.dir(invertedDir)
            doLast {}
        }.get()
        val tInvertedWriter = project.tasks.register("invertedWriter") {
            outputs.dir(invertedDir)
            mustRunAfter(tInvertedReader) // inverted: reader must run before writer!
            doLast {}
        }.get()

        val overlaps = RewindHermeticityAuditor.analyzeTaskGraphOverlaps(
            tasks = listOf(
                tSiblingA, tSiblingB, tSelf, tWrite1, tWrite2,
                tUnorderedWriter, tUnorderedReader, tInvertedReader, tInvertedWriter
            ),
            rootDir = tempDir
        )

        assertFalse(overlaps.any { it.taskA == ":siblingA" || it.taskB == ":siblingA" })
        assertTrue(overlaps.any { it.kind == "self_read_write_overlap" && it.taskA == ":selfOverlap" })
        assertTrue(overlaps.any { it.kind == "write_write_overlap" && it.taskA == ":writeOne" && it.taskB == ":writeTwo" })
        assertTrue(overlaps.any { it.kind == "read_write_unordered_overlap" && it.taskA == ":unorderedReader" && it.taskB == ":unorderedWriter" })
        assertTrue(overlaps.any { it.kind == "read_before_write_overlap" && it.taskA == ":invertedReader" && it.taskB == ":invertedWriter" })
    }

    @Test
    fun `rewindAuditBuild passes cleanly with zero false positives on hermetic java project`(@TempDir tempDir: File) {
        val (initScriptFile, pluginJar) = prepareInitAndPluginJar(tempDir)
        val projectDir = File(tempDir, "clean-java").apply { mkdirs() }
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"clean-java\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
            }
            tasks.withType<AbstractArchiveTask>().configureEach {
                isPreserveFileTimestamps = false
                isReproducibleFileOrder = true
            }
            """.trimIndent()
        )
        File(projectDir, "src/main/java/demo/Hello.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package demo;
                public class Hello {
                    public static String greet() { return "hello"; }
                }
                """.trimIndent()
            )
        }
        File(projectDir, "src/main/resources/app.properties").apply {
            parentFile.mkdirs()
            writeText("app.name=clean-java\n")
        }

        val runner = GradleRunner.create()
            .withProjectDir(projectDir)
            .withArguments(
                "rewindAuditBuild",
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Prewind.seeds=3",
                "-Dorg.gradle.daemon=false"
            )
        val reportFile = File(projectDir, "build/reports/rewind/hermeticity-report.json")
        val result = try {
            runner.build()
        } catch (e: Throwable) {
            val reportDump = if (reportFile.isFile) reportFile.readText() else "<missing>"
            throw AssertionError("rewindAuditBuild failed on clean project. Report:\n$reportDump", e)
        }
        assertTrue(reportFile.isFile, "Expected hermeticity-report.json:\n${result.output}")
        val report = RewindJson.asObject(RewindJson.parse(reportFile.readText()))
        assertEquals("rewind-hermeticity/v1", RewindJson.asString(report["schemaVersion"]))
        assertEquals("audit_build", RewindJson.asString(report["mode"]))
        assertEquals("clean", RewindJson.asString(report["status"]), reportFile.readText())
        assertEquals(0, RewindJson.asInt(report["totalFindings"]), reportFile.readText())
    }

    @Test
    fun `rewindAuditBuild catches undeclared I O, foreign output poisoning, volatile inputs, cache misses, and non-reproducible JARs`(@TempDir tempDir: File) {
        val (initScriptFile, pluginJar) = prepareInitAndPluginJar(tempDir)
        val projectDir = File(tempDir, "dirty-build").apply { mkdirs() }
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"dirty-build\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            import java.util.UUID

            plugins {
                java
            }

            // Undeclared writer + reader
            val undeclaredWriter by tasks.registering {
                doLast {
                    val out = project.layout.buildDirectory.file("undeclared/secret.txt").get().asFile
                    out.parentFile.mkdirs()
                    out.writeText("secret-value\n")
                }
            }
            val undeclaredReader by tasks.registering {
                mustRunAfter(undeclaredWriter)
                val secretIn = project.layout.buildDirectory.file("undeclared/secret.txt")
                val readerOut = project.layout.buildDirectory.file("reader/copied.txt")
                inputs.file(secretIn).optional()
                outputs.file(readerOut)
                doLast {
                    val dest = readerOut.get().asFile
                    dest.parentFile.mkdirs()
                    val src = secretIn.get().asFile
                    dest.writeText(if (src.isFile) src.readText() else "missing")
                }
            }

            // Preexisting foreign output inside another task's @OutputDirectory
            val foreignDropper by tasks.registering {
                val dropFile = project.layout.buildDirectory.file("sharedOut/foreign.txt")
                outputs.file(dropFile)
                doLast {
                    val f = dropFile.get().asFile
                    f.parentFile.mkdirs()
                    f.writeText("foreign-poison\n")
                }
            }
            val sharedConsumer by tasks.registering {
                dependsOn(foreignDropper)
                val outDir = project.layout.buildDirectory.dir("sharedOut")
                outputs.dir(outDir)
                doLast {
                    val f = outDir.get().file("mine.txt").asFile
                    f.parentFile.mkdirs()
                    f.writeText("mine\n")
                }
            }

            // Volatile @Input property + upToDateWhen { false }
            val volatileTask by tasks.registering {
                val stampProp = System.nanoTime().toString()
                inputs.property("buildNonce", stampProp)
                outputs.upToDateWhen { false }
                val outFile = project.layout.buildDirectory.file("volatile/out.txt")
                outputs.file(outFile)
                doLast {
                    val f = outFile.get().asFile
                    f.parentFile.mkdirs()
                    f.writeText("stable-content\n")
                }
            }

            // Non-deterministic output with identical inputs
            val nondetTask by tasks.registering {
                inputs.property("stableKey", "constant")
                val outFile = project.layout.buildDirectory.file("nondet/random.txt")
                outputs.file(outFile)
                doLast {
                    val f = outFile.get().asFile
                    f.parentFile.mkdirs()
                    f.writeText("id=" + UUID.randomUUID().toString() + "\n")
                }
            }

            // Non-reproducible JAR (timestamps + volatile resource entry)
            val genProps by tasks.registering {
                outputs.upToDateWhen { false }
                val propFile = project.layout.buildDirectory.file("generated-res/build-info.properties")
                outputs.file(propFile)
                doLast {
                    val f = propFile.get().asFile
                    f.parentFile.mkdirs()
                    f.writeText("build.id=" + UUID.randomUUID().toString() + "\n")
                }
            }
            tasks.named<Jar>("jar") {
                dependsOn(genProps)
                isPreserveFileTimestamps = true
                from(genProps.map { it.outputs.files })
            }

            val auditTarget by tasks.registering {
                dependsOn("jar", undeclaredWriter, undeclaredReader, sharedConsumer, volatileTask, nondetTask)
            }
            """.trimIndent()
        )
        File(projectDir, "src/main/java/demo/App.java").apply {
            parentFile.mkdirs()
            writeText("package demo; public class App {}\n")
        }

        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withArguments(
                "rewindAuditBuild",
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Prewind.buildTasks=auditTarget",
                "-Prewind.seeds=2",
                "-Dorg.gradle.daemon=false"
            )
            .buildAndFail()

        val reportFile = File(projectDir, "build/reports/rewind/hermeticity-report.json")
        assertTrue(reportFile.isFile, "Expected hermeticity-report.json:\n${result.output}")
        val reportText = reportFile.readText()
        val report = RewindJson.asObject(RewindJson.parse(reportText))
        assertEquals("violations_found", RewindJson.asString(report["status"]), reportText)

        val undeclared = RewindJson.asArray(report["undeclaredOutputs"]).map { RewindJson.asObject(it) }
        assertTrue(
            undeclared.any { RewindJson.asString(it["kind"]) == "undeclared_output" && RewindJson.asString(it["taskPath"]) == ":undeclaredWriter" },
            "Expected undeclared_output for :undeclaredWriter in $reportText"
        )
        assertTrue(
            undeclared.any { RewindJson.asString(it["kind"]) == "read_after_undeclared_write" && RewindJson.asString(it["taskPath"]) == ":undeclaredReader" },
            "Expected read_after_undeclared_write for :undeclaredReader in $reportText"
        )

        val poison = RewindJson.asArray(report["cachePoisoningRisks"]).map { RewindJson.asObject(it) }
        assertTrue(
            poison.any { RewindJson.asString(it["kind"]) == "preexisting_foreign_output" && RewindJson.asString(it["taskPath"]) == ":sharedConsumer" },
            "Expected preexisting_foreign_output for :sharedConsumer in $reportText"
        )
        assertTrue(
            poison.any { RewindJson.asString(it["kind"]) == "volatile_input_property" && RewindJson.asString(it["taskPath"]) == ":volatileTask" },
            "Expected volatile_input_property for :volatileTask in $reportText"
        )
        assertTrue(
            poison.any { RewindJson.asString(it["kind"]) == "nondeterministic_output_with_identical_inputs" && RewindJson.asString(it["taskPath"]) == ":nondetTask" },
            "Expected nondeterministic_output_with_identical_inputs for :nondetTask in $reportText"
        )

        val cacheAudit = RewindJson.asObject(report["cacheAudit"])
        val notUpToDate = RewindJson.asArray(cacheAudit["notUpToDateOnRerun"]).map { RewindJson.asObject(it) }
        assertTrue(
            notUpToDate.any { RewindJson.asString(it["taskPath"]) == ":volatileTask" },
            "Expected :volatileTask in notUpToDateOnRerun in $reportText"
        )

        val artifacts = RewindJson.asArray(report["nonReproducibleArtifacts"]).map { RewindJson.asObject(it) }
        val jarDiff = artifacts.firstOrNull { RewindJson.asString(it["artifactPath"])?.endsWith(".jar") == true }
        assertNotNull(jarDiff, "Expected JAR diff in $reportText")
        val jarSummaryKinds = RewindJson.asStringList(jarDiff!!["summaryKinds"])
        assertTrue("content_difference" in jarSummaryKinds, "Expected content_difference in $jarSummaryKinds")
    }

    @Test
    fun `rewindCheckBuild with auditOutputs and rewindDiffArtifacts detect non-reproducible JARs`(@TempDir tempDir: File) {
        val (initScriptFile, pluginJar) = prepareInitAndPluginJar(tempDir)
        val projectDir = File(tempDir, "check-outputs").apply { mkdirs() }
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"check-outputs\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            import java.util.UUID

            plugins {
                java
            }

            val genInfo by tasks.registering {
                outputs.upToDateWhen { false }
                val out = project.layout.buildDirectory.file("gen/info.properties")
                outputs.file(out)
                doLast {
                    val f = out.get().asFile
                    f.parentFile.mkdirs()
                    f.writeText("seed.run=" + UUID.randomUUID().toString() + "\n")
                }
            }
            tasks.named<Jar>("jar") {
                dependsOn(genInfo)
                isPreserveFileTimestamps = false
                isReproducibleFileOrder = true
                from(genInfo.map { it.outputs.files })
            }
            """.trimIndent()
        )
        File(projectDir, "src/main/java/demo/Sample.java").apply {
            parentFile.mkdirs()
            writeText("package demo; public class Sample {}\n")
        }

        val checkBuildResult = GradleRunner.create()
            .withProjectDir(projectDir)
            .withArguments(
                "rewindCheckBuild",
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Prewind.buildTasks=jar",
                "-Prewind.seeds=2",
                "-Prewind.auditOutputs=true",
                "-Dorg.gradle.daemon=false"
            )
            .buildAndFail()

        val flakinessFile = File(projectDir, "build/reports/rewind/build-flakiness.json")
        assertTrue(flakinessFile.isFile, "Expected build-flakiness.json:\n${checkBuildResult.output}")
        val flakiness = RewindJson.asObject(RewindJson.parse(flakinessFile.readText()))
        val variants = RewindJson.asArray(flakiness["output_variants"])
        assertEquals(2, variants.size, flakinessFile.readText())
        val artifactDiffs = RewindJson.asArray(flakiness["artifact_diffs"]).map { RewindJson.asObject(it) }
        assertTrue(artifactDiffs.isNotEmpty(), flakinessFile.readText())

        // Also test rewindDiffArtifacts on two directories/JARs
        val dirA = File(tempDir, "cmp-a").apply { mkdirs() }
        val dirB = File(tempDir, "cmp-b").apply { mkdirs() }
        writeJarWithEntries(
            File(dirA, "libs/demo.jar"),
            listOf(Triple("info.properties", "k=v1\n".toByteArray(), 1_700_000_000_000L to null))
        )
        writeJarWithEntries(
            File(dirB, "libs/demo.jar"),
            listOf(Triple("info.properties", "k=v2\n".toByteArray(), 1_700_000_000_000L to null))
        )

        val diffFail = GradleRunner.create()
            .withProjectDir(projectDir)
            .withArguments(
                "rewindDiffArtifacts",
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Prewind.artifactA=${dirA.absolutePath}",
                "-Prewind.artifactB=${dirB.absolutePath}"
            )
            .buildAndFail()

        val hermFile = File(projectDir, "build/reports/rewind/hermeticity-report.json")
        assertTrue(hermFile.isFile, diffFail.output)
        val herm = RewindJson.asObject(RewindJson.parse(hermFile.readText()))
        assertEquals("compare_outputs", RewindJson.asString(herm["mode"]))
        val nonRepro = RewindJson.asArray(herm["nonReproducibleArtifacts"])
        assertEquals(1, nonRepro.size, hermFile.readText())
    }

    @Test
    fun `passive auditTaskOverlap and auditOutputs compareDir detect violations on single build`(@TempDir tempDir: File) {
        val (initScriptFile, pluginJar) = prepareInitAndPluginJar(tempDir)
        val projectDir = File(tempDir, "passive-audit").apply { mkdirs() }
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"passive-audit\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
            }

            val sharedOutDir = project.layout.buildDirectory.dir("shared")
            val producerTask by tasks.registering {
                outputs.dir(sharedOutDir)
                doLast {
                    val f = sharedOutDir.get().file("data.txt").asFile
                    f.parentFile.mkdirs()
                    f.writeText("current-data\n")
                }
            }
            val unorderedConsumer by tasks.registering {
                inputs.dir(sharedOutDir)
                shouldRunAfter(producerTask)
                doLast {
                    println("READ_SHARED")
                }
            }
            val passiveTarget by tasks.registering {
                dependsOn(producerTask, unorderedConsumer)
            }
            """.trimIndent()
        )

        val baselineDir = File(tempDir, "passive-baseline").apply { mkdirs() }
        File(baselineDir, "build/shared/data.txt").apply {
            parentFile.mkdirs()
            writeText("previous-data\n")
        }

        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withArguments(
                "passiveTarget",
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Prewind.auditTaskOverlap=true",
                "-Prewind.auditOutputs=true",
                "-Prewind.compareDir=${baselineDir.absolutePath}",
                "-Prewind.failOnHermeticityViolation=true",
                "--max-workers=1"
            )
            .buildAndFail()

        val hermFile = File(projectDir, "build/reports/rewind/hermeticity-report.json")
        assertTrue(hermFile.isFile, "Expected hermeticity-report.json:\n${result.output}")
        val hermText = hermFile.readText()
        val herm = RewindJson.asObject(RewindJson.parse(hermText))
        assertEquals("passive", RewindJson.asString(herm["mode"]))
        assertEquals("violations_found", RewindJson.asString(herm["status"]))

        val overlaps = RewindJson.asArray(herm["taskOverlaps"]).map { RewindJson.asObject(it) }
        assertTrue(
            overlaps.any { RewindJson.asString(it["kind"]) == "read_write_unordered_overlap" },
            "Expected read_write_unordered_overlap in $hermText"
        )
        val diffs = RewindJson.asArray(herm["nonReproducibleArtifacts"]).map { RewindJson.asObject(it) }
        assertTrue(
            diffs.any { RewindJson.asString(it["artifactPath"]) == "build/shared/data.txt" },
            "Expected build/shared/data.txt diff vs compareDir in $hermText"
        )
    }

    @Test
    fun `kmp project with JavaPluginExtension prefers jvmTest and jvmTestClasses over missing testClasses`(@TempDir tempDir: File) {
        val (initScriptFile, pluginJar) = prepareInitAndPluginJar(tempDir)
        val projectDir = File(tempDir, "kmp-java-ext").apply { mkdirs() }
        val buildSrcDir = File(projectDir, "buildSrc").apply { mkdirs() }
        File(buildSrcDir, "build.gradle.kts").writeText(
            """
            plugins {
                `kotlin-dsl`
            }
            repositories {
                gradlePluginPortal()
            }
            """.trimIndent()
        )
        // Simulate KMP with JavaPluginExtension registered (e.g. jvm { withJava() }) where jvmTest / jvmTestClasses exist, not testClasses
        File(buildSrcDir, "src/main/kotlin/org.jetbrains.kotlin.multiplatform.gradle.kts").apply {
            parentFile.mkdirs()
            writeText(
                """
                plugins {
                    `java-base`
                }
                val classesDir = layout.buildDirectory.dir("classes/kotlin/jvm/test")
                val jvmTestClasses by tasks.registering {
                    val outDir = classesDir
                    doLast {
                        val pkg = File(outDir.get().asFile, "sample")
                        pkg.mkdirs()
                        File(pkg, "KmpWithJavaTest.class").writeBytes(
                            byteArrayOf(
                                0xCA.toByte(), 0xFE.toByte(), 0xBA.toByte(), 0xBE.toByte(),
                                0x00, 0x00, 0x00, 0x3D, 0x00, 0x01, 0x00, 0x21
                            )
                        )
                    }
                }
                val jvmTest by tasks.registering(Test::class) {
                    dependsOn(jvmTestClasses)
                    testClassesDirs = files(classesDir).builtBy(jvmTestClasses)
                    classpath = files(classesDir)
                }
                """.trimIndent()
            )
        }

        val fakeAgent = File(tempDir, "fake-agent.jar").apply { writeText("stub") }
        val argsFile = File(tempDir, "kmp-java-ext-args.txt")
        val fakeRewindBin = File(tempDir, "fake-rewindjvm.sh").apply {
            writeText(
                """
                #!/usr/bin/env sh
                printf '%s\n' "$@" > "${argsFile.absolutePath}"
                echo '{"status":"pass"}'
                """.trimIndent()
            )
            setExecutable(true)
        }

        File(projectDir, "settings.gradle.kts").writeText(
            """
            dependencyResolutionManagement {
                repositoriesMode.set(RepositoriesMode.PREFER_PROJECT)
            }
            rootProject.name = "kmp-java-ext"
            """.trimIndent()
        )
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                id("org.jetbrains.kotlin.multiplatform")
            }
            tasks.register("compileKotlinJs") {
                throw org.gradle.api.GradleException("Must not realize compileKotlinJs")
            }
            tasks.register("compileKotlinWasmJs") {
                throw org.gradle.api.GradleException("Must not realize compileKotlinWasmJs")
            }
            tasks.register("kotlinNodeJsSetup") {
                throw org.gradle.api.GradleException("Must not realize kotlinNodeJsSetup")
            }
            tasks.register("tvosArm64Test") {
                throw org.gradle.api.GradleException("Must not realize tvosArm64Test")
            }
            tasks.register("watchosArm64Test") {
                throw org.gradle.api.GradleException("Must not realize watchosArm64Test")
            }
            tasks.register("embedAndSignAppleFrameworkForXcode") {
                throw org.gradle.api.GradleException("Must not realize embedAndSignAppleFrameworkForXcode")
            }
            tasks.register("podInstall") {
                throw org.gradle.api.GradleException("Must not realize podInstall")
            }
            """.trimIndent()
        )

        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withArguments(
                "rewindCheck",
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Prewind.agentJar=${fakeAgent.absolutePath}",
                "-Prewind.rewindBinary=${fakeRewindBin.absolutePath}",
                "-Prewind.taskOrderSeed=42"
            )
            .build()

        assertTrue(argsFile.isFile, "Expected rewindCheck to run via jvmTest/jvmTestClasses: ${result.output}")
        val captured = argsFile.readLines()
        assertTrue(captured.contains("sample.KmpWithJavaTest"), "Expected KmpWithJavaTest in $captured")
    }

    @Test
    fun `useTestNG auto-wires RewindTestNGListener, forces sequential execution, and writes run artifacts`(
        @TempDir projectDir: File
    ) {
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"testng-project\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            import org.gradle.api.tasks.testing.testng.TestNGOptions

            plugins {
                java
                id("dev.rewind.jvm")
            }
            repositories {
                mavenCentral()
            }
            dependencies {
                testImplementation("org.testng:testng:7.10.2")
            }
            tasks.test {
                useTestNG {
                    parallel = "methods"
                    threadCount = 4
                }
            }
            tasks.register("inspectTestNGConfig") {
                val listenersProp = tasks.test.map { (it.options as TestNGOptions).listeners.toList() }
                val parallelProp = tasks.test.map { (it.options as TestNGOptions).parallel }
                val threadCountProp = tasks.test.map { (it.options as TestNGOptions).threadCount }
                val jvmArgsProp = tasks.test.map { it.allJvmArgs.joinToString("|") }
                doLast {
                    println("TESTNG_LISTENERS=" + listenersProp.get())
                    println("TESTNG_PARALLEL=" + parallelProp.get())
                    println("TESTNG_THREAD_COUNT=" + threadCountProp.get())
                    println("TESTNG_JVM_ARGS=" + jvmArgsProp.get())
                }
            }
            """.trimIndent()
        )
        File(projectDir, "src/test/java/sample/ConcurrentTestNGTest.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package sample;

                import org.testng.annotations.Test;
                import java.util.concurrent.atomic.AtomicInteger;
                import java.util.concurrent.locks.ReentrantLock;
                import static org.testng.Assert.assertEquals;

                public class ConcurrentTestNGTest {
                    @Test(groups = "core")
                    public void deterministicWork() throws InterruptedException {
                        AtomicInteger total = new AtomicInteger(0);
                        ReentrantLock lock = new ReentrantLock();
                        Thread t1 = new Thread(() -> {
                            lock.lock();
                            try {
                                total.addAndGet(15);
                            } finally {
                                lock.unlock();
                            }
                        });
                        Thread t2 = new Thread(() -> {
                            lock.lock();
                            try {
                                total.addAndGet(27);
                            } finally {
                                lock.unlock();
                            }
                        });
                        t1.start();
                        t2.start();
                        t1.join();
                        t2.join();
                        assertEquals(total.get(), 42);
                    }
                }
                """.trimIndent()
            )
        }

        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "inspectTestNGConfig",
                "test",
                "-Prewind.enabled=true",
                "-Prewind.seed=42",
                "-Prewind.testOrderSeed=7",
                "-Prewind.testngGroups=core",
                "-Prewind.checkStateLeak=true"
            )
            .build()

        assertTrue(result.output.contains("TESTNG_LISTENERS=[dev.rewind.testng.RewindTestNGListener]"), result.output)
        assertTrue(result.output.contains("TESTNG_PARALLEL=none"), result.output)
        assertTrue(result.output.contains("TESTNG_THREAD_COUNT=1"), result.output)
        assertTrue(result.output.contains("-Drewind.seeds=1"), result.output)
        assertTrue(result.output.contains("-Drewind.testOrderSeed=7"), result.output)
        assertTrue(result.output.contains("-Drewind.testngGroups=core"), result.output)
        assertTrue(result.output.contains("-Drewind.checkStateLeak=true"), result.output)

        val runDir = File(projectDir, "build/reports/rewind/runs/sample.ConcurrentTestNGTest_deterministicWork_seed42")
        val eventsFile = File(runDir, "events.jsonl")
        val schedFile = File(runDir, "schedule.bin")
        assertTrue(eventsFile.isFile && eventsFile.length() > 0L, "Expected non-empty events.jsonl at $eventsFile")
        assertTrue(schedFile.isFile && schedFile.length() > 0L, "Expected non-empty schedule.bin at $schedFile")

        val reportHtml = File(projectDir, "build/reports/rewind/index.html")
        assertTrue(reportHtml.isFile, "Expected report HTML at $reportHtml")
        val html = reportHtml.readText()
        assertTrue(html.contains("sample.ConcurrentTestNGTest#deterministicWork"), html)
    }

    @Test
    fun `useTestNG with -Prewind seeds explores multiple schedules and catches race`(@TempDir projectDir: File) {
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"testng-multiseed\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }
            repositories {
                mavenCentral()
            }
            dependencies {
                testImplementation("org.testng:testng:7.10.2")
            }
            tasks.test {
                useTestNG()
                testLogging {
                    showStandardStreams = true
                }
                providers.gradleProperty("assertOrderAB").orNull?.let {
                    systemProperty("assertOrderAB", it)
                }
            }
            """.trimIndent()
        )
        File(projectDir, "src/test/java/sample/RacyTestNGTest.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package sample;

                import org.testng.annotations.Test;
                import static org.testng.Assert.assertEquals;

                public class RacyTestNGTest {
                    private static StringBuilder shared;

                    @Test
                    public void observeOrder() throws InterruptedException {
                        shared = new StringBuilder();
                        Thread t1 = new Thread(() -> {
                            Thread.yield();
                            synchronized (RacyTestNGTest.class) {
                                shared.append("A");
                            }
                        });
                        Thread t2 = new Thread(() -> {
                            Thread.yield();
                            synchronized (RacyTestNGTest.class) {
                                shared.append("B");
                            }
                        });
                        t1.start();
                        t2.start();
                        t1.join();
                        t2.join();
                        if ("true".equals(System.getProperty("assertOrderAB"))) {
                            assertEquals(shared.toString(), "AB");
                        }
                    }
                }
                """.trimIndent()
            )
        }

        // 1) Passing run with -Prewind.seeds=5 creates all 5 seed run directories
        val passResult = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "test",
                "-Prewind.enabled=true",
                "-Prewind.seed=42",
                "-Prewind.seeds=5",
                "-Prewind.strategy=random"
            )
            .build()

        for (i in 0 until 5) {
            val seedDir = File(projectDir, "build/reports/rewind/runs/sample.RacyTestNGTest_observeOrder_seed${42 + i}")
            assertTrue(File(seedDir, "events.jsonl").isFile, "Missing events.jsonl for seed ${42 + i}\n${passResult.output}")
            assertTrue(File(seedDir, "schedule.bin").isFile, "Missing schedule.bin for seed ${42 + i}\n${passResult.output}")
        }

        // 2) Racy assertion fails under -Prewind.seeds=16
        val failResult = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "test",
                "-PassertOrderAB=true",
                "-Prewind.enabled=true",
                "-Prewind.seed=42",
                "-Prewind.seeds=16",
                "-Prewind.strategy=random"
            )
            .buildAndFail()

        assertTrue(failResult.output.contains("[rewind] FAIL sample.RacyTestNGTest#observeOrder"), failResult.output)
    }

    @Test
    fun `init script fallback configures TestNGOptions when plugin jar is absent`(@TempDir tempDir: File) {
        val initScriptText = checkNotNull(
            javaClass.classLoader.getResource("rewind-init.gradle.kts")
        ) { "rewind-init.gradle.kts resource missing" }.readText()
        val fallbackInitFile = File(tempDir, "rewind-init-fallback.gradle.kts").apply {
            writeText(
                initScriptText.replace(
                    "\"dev.rewind.gradle.RewindPlugin\"",
                    "\"dev.rewind.gradle.NonExistentPlugin\""
                )
            )
        }
        val fakeAgent = File(tempDir, "fake-agent.jar").apply { writeText("stub") }
        val projectDir = File(tempDir, "testng-fallback").apply { mkdirs() }
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"testng-fallback\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            import org.gradle.api.tasks.testing.testng.TestNGOptions

            plugins {
                java
            }
            tasks.test {
                useTestNG {
                    parallel = "methods"
                    threadCount = 4
                }
            }
            tasks.register("verifyFallbackTestNG") {
                val listenersProp = tasks.test.map { (it.options as TestNGOptions).listeners.toList() }
                val parallelProp = tasks.test.map { (it.options as TestNGOptions).parallel }
                val threadCountProp = tasks.test.map { (it.options as TestNGOptions).threadCount }
                val jvmArgsProp = tasks.test.map { it.allJvmArgs.joinToString("|") }
                doLast {
                    println("FB_LISTENERS=" + listenersProp.get())
                    println("FB_PARALLEL=" + parallelProp.get())
                    println("FB_THREAD_COUNT=" + threadCountProp.get())
                    println("FB_JVM_ARGS=" + jvmArgsProp.get())
                }
            }
            """.trimIndent()
        )

        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withArguments(
                "verifyFallbackTestNG",
                "-I", fallbackInitFile.absolutePath,
                "-Prewind.enabled=true",
                "-Prewind.agentJar=${fakeAgent.absolutePath}",
                "-Prewind.seeds=3"
            )
            .build()

        assertTrue(result.output.contains("FB_LISTENERS=[dev.rewind.testng.RewindTestNGListener]"), result.output)
        assertTrue(result.output.contains("FB_PARALLEL=none"), result.output)
        assertTrue(result.output.contains("FB_THREAD_COUNT=1"), result.output)
        assertTrue(result.output.contains("-Drewind.seeds=3"), result.output)
    }

    @Test
    fun `forwards new agent flags, seeds, and strategy via RewindPlugin and init script fallback`(@TempDir tempDir: File) {
        val pluginProjectDir = File(tempDir, "plugin-flags").apply { mkdirs() }
        File(pluginProjectDir, "settings.gradle.kts").writeText("rootProject.name = \"plugin-flags\"\n")
        File(pluginProjectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }
            tasks.register("printTestJvmArgs") {
                val argsProp = tasks.test.map { it.allJvmArgs.joinToString("|") }
                doLast {
                    println("JVM_ARGS=" + argsProp.get())
                }
            }
            """.trimIndent()
        )

        for (strategyName in listOf("pct-sync", "wakeup", "conflict", "starve")) {
            val res = GradleRunner.create()
                .withProjectDir(pluginProjectDir)
                .withPluginClasspath()
                .withArguments(
                    "printTestJvmArgs",
                    "-Prewind.enabled=true",
                    "-Prewind.seeds=7",
                    "-Prewind.strategy=$strategyName",
                    "-Prewind.detectLockCycles=true",
                    "-Prewind.detectRaces=true",
                    "-Prewind.checkResourceLeaks=true",
                    "-Prewind.seedEntropy=true",
                    "-Prewind.spuriousWakeups=true",
                    "-Prewind.staleReads=true",
                    "-Prewind.timeoutChaos=true",
                    "-Prewind.interruptChaos=true"
                )
                .build()
            assertTrue(res.output.contains("-Drewind.seeds=7"), res.output)
            assertTrue(res.output.contains("-Drewind.strategy=$strategyName"), res.output)
            assertTrue(res.output.contains("-Drewind.detectLockCycles=true"), res.output)
            assertTrue(res.output.contains("-Drewind.detectRaces=true"), res.output)
            assertTrue(res.output.contains("-Drewind.checkResourceLeaks=true"), res.output)
            assertTrue(res.output.contains("-Drewind.seedEntropy=true"), res.output)
            assertTrue(res.output.contains("-Drewind.spuriousWakeups=true"), res.output)
            assertTrue(res.output.contains("-Drewind.staleReads=true"), res.output)
            assertTrue(res.output.contains("-Drewind.timeoutChaos=true"), res.output)
            assertTrue(res.output.contains("-Drewind.interruptChaos=true"), res.output)
        }

        // Fallback init script path (when plugin JAR is absent)
        val initScriptText = checkNotNull(
            javaClass.classLoader.getResource("rewind-init.gradle.kts")
        ) { "rewind-init.gradle.kts resource missing" }.readText()
        val fallbackInitFile = File(tempDir, "rewind-init-fallback.gradle.kts").apply {
            writeText(
                initScriptText.replace(
                    "\"dev.rewind.gradle.RewindPlugin\"",
                    "\"dev.rewind.gradle.NonExistentPlugin\""
                )
            )
        }
        val fakeAgent = File(tempDir, "fake-agent.jar").apply { writeText("stub") }
        val fallbackProjectDir = File(tempDir, "fallback-flags").apply { mkdirs() }
        File(fallbackProjectDir, "settings.gradle.kts").writeText("rootProject.name = \"fallback-flags\"\n")
        File(fallbackProjectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
            }
            tasks.register("printFallbackJvmArgs") {
                val argsProp = tasks.test.map { it.allJvmArgs.joinToString("|") }
                doLast {
                    println("FB_JVM_ARGS=" + argsProp.get())
                }
            }
            """.trimIndent()
        )

        val fbRes = GradleRunner.create()
            .withProjectDir(fallbackProjectDir)
            .withArguments(
                "printFallbackJvmArgs",
                "-I", fallbackInitFile.absolutePath,
                "-Prewind.enabled=true",
                "-Prewind.agentJar=${fakeAgent.absolutePath}",
                "-Prewind.seeds=7",
                "-Prewind.strategy=starve",
                "-Prewind.detectLockCycles=true",
                "-Prewind.detectRaces=true",
                "-Prewind.checkResourceLeaks=true",
                "-Prewind.seedEntropy=true",
                "-Prewind.spuriousWakeups=true",
                "-Prewind.staleReads=true",
                "-Prewind.timeoutChaos=true",
                "-Prewind.interruptChaos=true"
            )
            .build()

        assertTrue(fbRes.output.contains("-Drewind.seeds=7"), fbRes.output)
        assertTrue(fbRes.output.contains("-Drewind.strategy=starve"), fbRes.output)
        assertTrue(fbRes.output.contains("-Drewind.detectLockCycles=true"), fbRes.output)
        assertTrue(fbRes.output.contains("-Drewind.detectRaces=true"), fbRes.output)
        assertTrue(fbRes.output.contains("-Drewind.checkResourceLeaks=true"), fbRes.output)
        assertTrue(fbRes.output.contains("-Drewind.seedEntropy=true"), fbRes.output)
        assertTrue(fbRes.output.contains("-Drewind.spuriousWakeups=true"), fbRes.output)
        assertTrue(fbRes.output.contains("-Drewind.staleReads=true"), fbRes.output)
        assertTrue(fbRes.output.contains("-Drewind.timeoutChaos=true"), fbRes.output)
        assertTrue(fbRes.output.contains("-Drewind.interruptChaos=true"), fbRes.output)
    }

    @Test
    fun `explainCache and rewindExplainCache pinpoint changed input file, changed input property, and absolute path leak`(
        @TempDir tempDir: File
    ) {
        val projectDir = File(tempDir, "explain-cache").apply { mkdirs() }
        val inputFile = File(projectDir, "src/data/input.txt").apply {
            parentFile.mkdirs()
            writeText("v1-content\n")
        }
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"explain-cache\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }

            val genTag = providers.gradleProperty("genTag").orElse("v1")
            val genData by tasks.registering {
                inputs.file("src/data/input.txt")
                inputs.property("tag", genTag)
                inputs.property("absLeakProp", project.projectDir.absolutePath + "/src/data")
                val outFile = layout.buildDirectory.file("generated-data/out.txt")
                outputs.file(outFile)
                doLast {
                    val f = outFile.get().asFile
                    f.parentFile.mkdirs()
                    f.writeText(file("src/data/input.txt").readText() + ":" + genTag.get())
                }
            }
            """.trimIndent()
        )

        // Run 1: baseline fingerprint, must NOT create hermeticity-report.json
        GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("genData", "-Prewind.explainCache=true", "-PgenTag=v1")
            .build()

        val fpFile = File(projectDir, "build/reports/rewind/cache-fingerprints.json")
        val prevFpFile = File(projectDir, "build/reports/rewind/cache-fingerprints.prev.json")
        val explainFile = File(projectDir, "build/reports/rewind/cache-explain.json")
        val hermFile = File(projectDir, "build/reports/rewind/hermeticity-report.json")

        assertTrue(fpFile.isFile, "Expected cache-fingerprints.json after run 1")
        assertFalse(explainFile.exists(), "cache-explain.json should not exist on first run without baseline")
        assertFalse(hermFile.exists(), "hermeticity-report.json must NOT be written when only explainCache=true")

        val fpRoot = RewindJson.asObject(RewindJson.parse(fpFile.readText()))
        assertEquals("rewind-cache-fingerprints/v1", RewindJson.asString(fpRoot["schemaVersion"]))
        val fpTasks = RewindJson.asArray(fpRoot["tasks"]).map { RewindJson.asObject(it) }
        val fpGenTask = fpTasks.first { RewindJson.asString(it["taskPath"]) == ":genData" }
        assertTrue(fpGenTask["inputFiles"] is List<*>, "Expected inputFiles as JSON array in $fpGenTask")

        // Modify input file and input property for Run 2
        inputFile.writeText("v2-content-changed\n")
        GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("genData", "-Prewind.explainCache=true", "-PgenTag=v2")
            .build()

        assertTrue(prevFpFile.isFile, "Expected cache-fingerprints.prev.json")
        assertTrue(explainFile.isFile, "Expected cache-explain.json after run 2")
        assertFalse(hermFile.exists(), "hermeticity-report.json must NOT be written when only explainCache=true")

        val explainObj = RewindJson.asObject(RewindJson.parse(explainFile.readText()))
        assertEquals("rewind-cache-explain/v1", RewindJson.asString(explainObj["schemaVersion"]))
        assertEquals("cache_misses_explained", RewindJson.asString(explainObj["status"]))
        val explainSummary = RewindJson.asObject(explainObj["summary"])
        assertEquals(1, RewindJson.asInt(explainSummary["explainedMissCount"]), explainFile.readText())
        assertEquals(1, RewindJson.asInt(explainSummary["changedInputFilesCount"]), explainFile.readText())
        assertEquals(1, RewindJson.asInt(explainSummary["changedInputPropertiesCount"]), explainFile.readText())
        assertEquals(1, RewindJson.asInt(explainSummary["absolutePathLeaksCount"]), explainFile.readText())

        val misses = RewindJson.asArray(explainObj["cacheMisses"]).map { RewindJson.asObject(it) }
        val genMiss = misses.firstOrNull { RewindJson.asString(it["taskPath"]) == ":genData" }
        assertNotNull(genMiss, "Expected :genData in cacheMisses: ${explainFile.readText()}")
        assertEquals("input_changed", RewindJson.asString(genMiss!!["missKind"]))

        val changedFiles = RewindJson.asArray(genMiss["changedInputFiles"]).map { RewindJson.asObject(it) }
        assertTrue(
            changedFiles.any {
                RewindJson.asString(it["path"]) == "src/data/input.txt" &&
                    RewindJson.asString(it["changeKind"]) == "content_changed"
            },
            "Expected content_changed src/data/input.txt in $changedFiles"
        )
        val changedProps = RewindJson.asArray(genMiss["changedInputProperties"]).map { RewindJson.asObject(it) }
        assertTrue(
            changedProps.any {
                RewindJson.asString(it["key"]) == "tag" &&
                    RewindJson.asString(it["changeKind"]) == "changed" &&
                    RewindJson.asString(it["previousValue"]) == "v1" &&
                    RewindJson.asString(it["currentValue"]) == "v2"
            },
            "Expected changed tag property in $changedProps"
        )
        val absLeaks = RewindJson.asArray(genMiss["absolutePathLeaks"]).map { RewindJson.asObject(it) }
        assertTrue(
            absLeaks.any {
                RewindJson.asString(it["propertyKey"]) == "absLeakProp" &&
                    RewindJson.asString(it["matchedKind"]) == "project_dir"
            },
            "Expected absLeakProp project_dir leak in $absLeaks"
        )

        // Direct diff mode via rewindExplainCache -Prewind.baselineFingerprints & -Prewind.currentFingerprints
        explainFile.delete()
        val directResult = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "rewindExplainCache",
                "-Prewind.baselineFingerprints=${prevFpFile.absolutePath}",
                "-Prewind.currentFingerprints=${fpFile.absolutePath}"
            )
            .build()
        assertTrue(explainFile.isFile, "Expected cache-explain.json from direct diff mode")
        assertTrue(directResult.output.contains("Cache explain report: file://"), directResult.output)

        // Orchestrator rewindExplainCache running target tasks twice without --rerun-tasks
        val (initScriptFile, pluginJar) = prepareInitAndPluginJar(tempDir)
        val orchDir = File(tempDir, "explain-orch").apply { mkdirs() }
        File(orchDir, "settings.gradle.kts").writeText("rootProject.name = \"explain-orch\"\n")
        File(orchDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
            }
            tasks.register("stableTask") {
                inputs.property("fixed", "constant")
                val out = layout.buildDirectory.file("stable/out.txt")
                outputs.file(out)
                doLast {
                    out.get().asFile.apply { parentFile.mkdirs(); writeText("ok") }
                }
            }
            tasks.register("volatileTask") {
                inputs.property("ts", System.nanoTime().toString())
                val out = layout.buildDirectory.file("volatile/out.txt")
                outputs.file(out)
                doLast {
                    out.get().asFile.apply { parentFile.mkdirs(); writeText("ok") }
                }
            }
            """.trimIndent()
        )
        val orchResult = GradleRunner.create()
            .withProjectDir(orchDir)
            .withArguments(
                "rewindExplainCache",
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Prewind.buildTasks=stableTask,volatileTask",
                "-Dorg.gradle.daemon=false"
            )
            .build()

        val orchExplainFile = File(orchDir, "build/reports/rewind/cache-explain.json")
        assertTrue(orchExplainFile.isFile, "Expected cache-explain.json from orchestrator:\n${orchResult.output}")
        val orchObj = RewindJson.asObject(RewindJson.parse(orchExplainFile.readText()))
        val orchSummary = RewindJson.asObject(orchObj["summary"])
        assertEquals(1, RewindJson.asInt(orchSummary["upToDateCount"]), orchExplainFile.readText())
        val orchMisses = RewindJson.asArray(orchObj["cacheMisses"]).map { RewindJson.asObject(it) }
        assertTrue(
            orchMisses.any { RewindJson.asString(it["taskPath"]) == ":volatileTask" },
            "Expected :volatileTask in cacheMisses: ${orchExplainFile.readText()}"
        )
        assertFalse(
            orchMisses.any { RewindJson.asString(it["taskPath"]) == ":stableTask" },
            ":stableTask should be UP-TO-DATE, not a cache miss: ${orchExplainFile.readText()}"
        )
    }

    @Test
    fun `auditConfigLeaks catches dynamic versions, absolute path leaks, upToDateWhen false, and missing outputs while clean project passes`(
        @TempDir tempDir: File
    ) {
        // 1) Clean Java project reports 0 leaks
        val cleanDir = File(tempDir, "clean-config-project").apply { mkdirs() }
        File(cleanDir, "settings.gradle.kts").writeText("rootProject.name = \"clean-config-project\"\n")
        File(cleanDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }
            """.trimIndent()
        )
        File(cleanDir, "src/main/java/demo/CleanApp.java").apply {
            parentFile.mkdirs()
            writeText("package demo; public class CleanApp { public static int one() { return 1; } }\n")
        }

        GradleRunner.create()
            .withProjectDir(cleanDir)
            .withPluginClasspath()
            .withArguments(
                "assemble",
                "-Prewind.auditConfigLeaks=true",
                "-Prewind.failOnHermeticityViolation=true"
            )
            .build()

        val cleanReportFile = File(cleanDir, "build/reports/rewind/hermeticity-report.json")
        assertTrue(cleanReportFile.isFile, "Expected hermeticity-report.json on clean build")
        val cleanReport = RewindJson.asObject(RewindJson.parse(cleanReportFile.readText()))
        val cleanSummary = RewindJson.asObject(cleanReport["summary"])
        assertEquals(0, RewindJson.asInt(cleanSummary["configLeaks"]), cleanReportFile.readText())
        assertEquals(0, RewindJson.asInt(cleanReport["totalFindings"]), cleanReportFile.readText())
        assertTrue(RewindJson.asArray(cleanReport["configLeaks"]).isEmpty(), cleanReportFile.readText())

        // 2) Dirty project with all 4 leak kinds
        val dirtyDir = File(tempDir, "dirty-config-project").apply { mkdirs() }
        File(dirtyDir, "settings.gradle.kts").writeText("rootProject.name = \"dirty-config-project\"\n")
        File(dirtyDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }

            dependencies {
                implementation("com.example:lib-snap:1.0-SNAPSHOT")
                implementation("com.example:lib-plus:1.+")
                testImplementation("com.example:lib-latest:latest.release")
            }

            tasks.register("leakyTask") {
                inputs.property("projDirLeak", project.projectDir.absolutePath + "/src")
                inputs.property("tmpLeak", "/tmp/leaky-cache-dir")
                outputs.upToDateWhen { false }
                val out = layout.buildDirectory.file("leaky/out.txt")
                outputs.file(out)
                doLast {
                    out.get().asFile.apply { parentFile.mkdirs(); writeText("ok") }
                }
            }

            tasks.register("noOutputTask") {
                doLast {
                    println("running custom task without outputs")
                }
            }
            """.trimIndent()
        )

        GradleRunner.create()
            .withProjectDir(dirtyDir)
            .withPluginClasspath()
            .withArguments(
                "leakyTask",
                "noOutputTask",
                "-Prewind.auditConfigLeaks=true",
                "-Prewind.failOnHermeticityViolation=false"
            )
            .build()

        val dirtyReportFile = File(dirtyDir, "build/reports/rewind/hermeticity-report.json")
        assertTrue(dirtyReportFile.isFile, "Expected hermeticity-report.json on dirty build")
        val dirtyReport = RewindJson.asObject(RewindJson.parse(dirtyReportFile.readText()))
        val leaks = RewindJson.asArray(dirtyReport["configLeaks"]).map { RewindJson.asObject(it) }
        val dirtySummary = RewindJson.asObject(dirtyReport["summary"])
        assertEquals(leaks.size, RewindJson.asInt(dirtySummary["configLeaks"]), dirtyReportFile.readText())

        assertTrue(
            leaks.any {
                RewindJson.asString(it["kind"]) == "dynamic_dependency_version" &&
                    RewindJson.asString(it["dependency"]) == "com.example:lib-snap:1.0-SNAPSHOT"
            },
            "Expected -SNAPSHOT finding in $leaks"
        )
        assertTrue(
            leaks.any {
                RewindJson.asString(it["kind"]) == "dynamic_dependency_version" &&
                    RewindJson.asString(it["dependency"]) == "com.example:lib-plus:1.+"
            },
            "Expected + finding in $leaks"
        )
        assertTrue(
            leaks.any {
                RewindJson.asString(it["kind"]) == "dynamic_dependency_version" &&
                    RewindJson.asString(it["dependency"]) == "com.example:lib-latest:latest.release"
            },
            "Expected latest.release finding in $leaks"
        )
        assertTrue(
            leaks.any {
                RewindJson.asString(it["kind"]) == "absolute_path_input_property" &&
                    RewindJson.asString(it["taskPath"]) == ":leakyTask" &&
                    RewindJson.asString(it["propertyKey"]) == "projDirLeak" &&
                    RewindJson.asString(it["matchedKind"]) == "project_dir"
            },
            "Expected projDirLeak finding in $leaks"
        )
        assertTrue(
            leaks.any {
                RewindJson.asString(it["kind"]) == "absolute_path_input_property" &&
                    RewindJson.asString(it["taskPath"]) == ":leakyTask" &&
                    RewindJson.asString(it["propertyKey"]) == "tmpLeak" &&
                    RewindJson.asString(it["matchedKind"]) == "tmp_dir"
            },
            "Expected tmpLeak finding in $leaks"
        )
        assertTrue(
            leaks.any {
                RewindJson.asString(it["kind"]) == "up_to_date_disabled" &&
                    RewindJson.asString(it["taskPath"]) == ":leakyTask" &&
                    RewindJson.asString(it["severity"]) == "error"
            },
            "Expected up_to_date_disabled finding in $leaks"
        )
        assertTrue(
            leaks.any {
                RewindJson.asString(it["kind"]) == "missing_task_outputs" &&
                    RewindJson.asString(it["taskPath"]) == ":noOutputTask" &&
                    RewindJson.asString(it["severity"]) == "warning"
            },
            "Expected missing_task_outputs finding in $leaks"
        )

        // Configuration-cache compatibility check for auditConfigLeaks (CC miss + CC hit)
        for (ccPass in 0..1) {
            dirtyReportFile.delete()
            GradleRunner.create()
                .withProjectDir(dirtyDir)
                .withPluginClasspath()
                .withArguments(
                    "leakyTask",
                    "noOutputTask",
                    "--configuration-cache",
                    "-Prewind.auditConfigLeaks=true",
                    "-Prewind.failOnHermeticityViolation=false"
                )
                .build()
            assertTrue(dirtyReportFile.isFile, "Expected hermeticity-report.json on CC pass $ccPass")
            val ccLeaks = RewindJson.asArray(
                RewindJson.asObject(RewindJson.parse(dirtyReportFile.readText()))["configLeaks"]
            ).map { RewindJson.asObject(it) }
            assertTrue(
                ccLeaks.any { RewindJson.asString(it["kind"]) == "dynamic_dependency_version" },
                "Expected dynamic_dependency_version under CC pass $ccPass in $ccLeaks"
            )
            assertTrue(
                ccLeaks.any { RewindJson.asString(it["kind"]) == "absolute_path_input_property" },
                "Expected absolute_path_input_property under CC pass $ccPass in $ccLeaks"
            )
            assertTrue(
                ccLeaks.any { RewindJson.asString(it["kind"]) == "missing_task_outputs" },
                "Expected missing_task_outputs under CC pass $ccPass in $ccLeaks"
            )
        }

        // Fail when failOnHermeticityViolation=true
        val failRes = GradleRunner.create()
            .withProjectDir(dirtyDir)
            .withPluginClasspath()
            .withArguments(
                "leakyTask",
                "-Prewind.auditConfigLeaks=true",
                "-Prewind.failOnHermeticityViolation=true"
            )
            .buildAndFail()
        assertTrue(failRes.output.contains("configLeaks="), failRes.output)
    }

    @Test
    fun `rewindAuditCodegen passes on deterministic compilation and catches nondeterministic codegen`(
        @TempDir tempDir: File
    ) {
        val (initScriptFile, pluginJar) = prepareInitAndPluginJar(tempDir)

        // 1) Clean deterministic Java project
        val cleanDir = File(tempDir, "det-codegen").apply { mkdirs() }
        File(cleanDir, "settings.gradle.kts").writeText("rootProject.name = \"det-codegen\"\n")
        File(cleanDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
            }
            """.trimIndent()
        )
        File(cleanDir, "src/main/java/demo/Deterministic.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package demo;
                public class Deterministic {
                    public static int add(int a, int b) { return a + b; }
                }
                """.trimIndent()
            )
        }

        val cleanRes = GradleRunner.create()
            .withProjectDir(cleanDir)
            .withArguments(
                "rewindAuditCodegen",
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Dorg.gradle.daemon=false"
            )
            .build()

        val cleanReportFile = File(cleanDir, "build/reports/rewind/codegen-audit.json")
        assertTrue(cleanReportFile.isFile, "Expected codegen-audit.json:\n${cleanRes.output}")
        val cleanReport = RewindJson.asObject(RewindJson.parse(cleanReportFile.readText()))
        assertEquals("rewind-codegen-audit/v1", RewindJson.asString(cleanReport["schemaVersion"]))
        assertEquals("clean", RewindJson.asString(cleanReport["status"]), cleanReportFile.readText())
        assertEquals(0, RewindJson.asInt(cleanReport["nondeterministicCount"]), cleanReportFile.readText())
        assertTrue(RewindJson.asInt(cleanReport["filesCompared"]) >= 1, cleanReportFile.readText())

        // 2) Nondeterministic codegen task producing BuildInfo.java with System.nanoTime()
        val nondetDir = File(tempDir, "nondet-codegen").apply { mkdirs() }
        File(nondetDir, "settings.gradle.kts").writeText("rootProject.name = \"nondet-codegen\"\n")
        File(nondetDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
            }

            val generatedJavaDir = layout.buildDirectory.dir("generated/sources/buildinfo/java/main")
            val generateBuildInfo by tasks.registering {
                outputs.dir(generatedJavaDir)
                doLast {
                    val out = generatedJavaDir.get().file("demo/BuildInfo.java").asFile
                    out.parentFile.mkdirs()
                    out.writeText(
                        "package demo;\n" +
                            "public class BuildInfo {\n" +
                            "    public static final long STAMP = " + System.nanoTime() + "L;\n" +
                            "}\n"
                    )
                }
            }

            sourceSets.named("main") {
                java.srcDir(generatedJavaDir)
            }
            tasks.named("compileJava") {
                dependsOn(generateBuildInfo)
            }
            """.trimIndent()
        )

        val failRes = GradleRunner.create()
            .withProjectDir(nondetDir)
            .withArguments(
                "rewindAuditCodegen",
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Prewind.codegenTasks=compileJava",
                "-Dorg.gradle.daemon=false"
            )
            .buildAndFail()

        val nondetReportFile = File(nondetDir, "build/reports/rewind/codegen-audit.json")
        assertTrue(nondetReportFile.isFile, "Expected codegen-audit.json:\n${failRes.output}")
        val nondetReport = RewindJson.asObject(RewindJson.parse(nondetReportFile.readText()))
        assertEquals("rewind-codegen-audit/v1", RewindJson.asString(nondetReport["schemaVersion"]))
        assertEquals("nondeterministic_codegen", RewindJson.asString(nondetReport["status"]), nondetReportFile.readText())
        assertTrue(RewindJson.asInt(nondetReport["nondeterministicCount"]) >= 2, nondetReportFile.readText())
        val diffFiles = RewindJson.asArray(nondetReport["nondeterministicFiles"]).map { RewindJson.asObject(it) }
        assertTrue(
            diffFiles.any { RewindJson.asString(it["artifactPath"])?.endsWith("BuildInfo.java") == true },
            "Expected BuildInfo.java in $diffFiles"
        )
        assertTrue(
            diffFiles.any { RewindJson.asString(it["artifactPath"])?.endsWith("BuildInfo.class") == true },
            "Expected BuildInfo.class in $diffFiles"
        )
    }

    @Test
    fun `safeRootProjectDirectory falls back when Project getIsolated throws NoSuchMethodError`(@TempDir tempDir: File) {
        val rootProject = ProjectBuilder.builder().withProjectDir(tempDir).build()
        val subDir = File(tempDir, "sub").apply { mkdirs() }
        val subProject = ProjectBuilder.builder().withProjectDir(subDir).withParent(rootProject).build()

        val proxyProject = Proxy.newProxyInstance(
            Project::class.java.classLoader,
            arrayOf(Project::class.java)
        ) { _, method, args ->
            if (method.name == "getIsolated") {
                throw NoSuchMethodError("org.gradle.api.Project.getIsolated()")
            }
            try {
                if (args == null) method.invoke(subProject) else method.invoke(subProject, *args)
            } catch (e: InvocationTargetException) {
                throw e.targetException
            }
        } as Project

        val plugin = rootProject.plugins.apply(RewindPlugin::class.java)
        val resolvedDir = plugin.safeRootProjectDirectory(proxyProject).asFile.canonicalFile
        assertEquals(rootProject.projectDir.canonicalFile, resolvedDir)
    }

    @Test
    fun `auditConfigLeaks ignores Rewind injected flags and JavaToolchain properties on toolchain builds`(@TempDir tempDir: File) {
        val pbProject = ProjectBuilder.builder().withProjectDir(tempDir).build()
        val fakeJdkDir = File(System.getProperty("user.home"), ".gradle/jdks/temurin-17")
        val fakeManifest = File(tempDir, "build/reports/rewind/test-inputs/integrationTest.txt").apply {
            parentFile.mkdirs()
            writeText("/tmp/in\n")
        }
        val fakeIoOut = File(tempDir, "build/reports/rewind/task-io/integrationTest.json").apply {
            parentFile.mkdirs()
            writeText("{}\n")
        }
        val fakeTracerJar = File(tempDir, "build/rewind/rewind-io-tracer.jar").apply {
            parentFile.mkdirs()
            writeText("jar")
        }

        val integrationTest = pbProject.tasks.register("integrationTest", GradleTestTask::class.java) {
            jvmArgs(
                "-Xbootclasspath/a:${fakeTracerJar.absolutePath}",
                "-Drewind.declaredTestInputs=${fakeManifest.absolutePath}",
                "-Drewind.taskIoOutput=${fakeIoOut.absolutePath}",
                "-Drewind.taskIoManifest=${fakeIoOut.absolutePath}"
            )
            systemProperty("rewind.declaredTestInputs", fakeManifest.absolutePath)
            systemProperty("rewind.taskIoOutput", fakeIoOut.absolutePath)
            inputs.property("rewind.declaredTestInputs", fakeManifest.absolutePath)
            inputs.property("rewind.taskIoOutput", fakeIoOut.absolutePath)
            inputs.property("javaLauncher", "DefaultJavaLauncher(${fakeJdkDir.absolutePath})")
            inputs.property("javaLauncher.metadata.installationPath", pbProject.layout.projectDirectory.dir(fakeJdkDir.absolutePath))
            inputs.property("metadata.installationPath", fakeJdkDir.absolutePath)
            inputs.property("javaCompiler", "DefaultJavaCompiler(${fakeJdkDir.absolutePath})")
            inputs.property("javaCompiler.metadata.installationPath", fakeJdkDir.absolutePath)
        }.get()

        val cleanLeaks = RewindHermeticityAuditor.collectTaskConfigLeaks(
            integrationTest,
            ":",
            tempDir,
            tempDir
        )
        assertTrue(cleanLeaks.isEmpty(), "Expected 0 leaks for Rewind/JavaToolchain props, got: $cleanLeaks")

        // Real leak must still be flagged
        integrationTest.inputs.property("realLeak", tempDir.absolutePath)
        val realLeaks = RewindHermeticityAuditor.collectTaskConfigLeaks(
            integrationTest,
            ":",
            tempDir,
            tempDir
        )
        assertTrue(
            realLeaks.any { it.kind == "absolute_path_input_property" && it.propertyKey == "realLeak" },
            "Expected realLeak in $realLeaks"
        )

        // End-to-end Gradle build with java toolchain + traceTaskIo + auditConfigLeaks
        val projectDir = File(tempDir, "toolchain-trace-project").apply { mkdirs() }
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"toolchain-trace-project\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }
            java {
                toolchain {
                    languageVersion.set(JavaLanguageVersion.of(17))
                }
            }
            repositories {
                mavenCentral()
            }
            dependencies {
                testImplementation("org.junit.jupiter:junit-jupiter:5.11.3")
                testRuntimeOnly("org.junit.platform:junit-platform-launcher")
            }
            tasks.test {
                useJUnitPlatform()
            }
            """.trimIndent()
        )
        File(projectDir, "src/main/java/demo/App.java").apply {
            parentFile.mkdirs()
            writeText("package demo; public class App { public static int one() { return 1; } }\n")
        }
        File(projectDir, "src/test/java/demo/AppTest.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package demo;
                import org.junit.jupiter.api.Test;
                import static org.junit.jupiter.api.Assertions.assertEquals;
                public class AppTest {
                    @Test
                    void ok() {
                        assertEquals(1, App.one());
                    }
                }
                """.trimIndent()
            )
        }

        GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "test",
                "-Prewind.traceTaskIo=true",
                "-Prewind.auditConfigLeaks=true",
                "-Prewind.failOnHermeticityViolation=true"
            )
            .build()

        val reportFile = File(projectDir, "build/reports/rewind/hermeticity-report.json")
        assertTrue(reportFile.isFile, "Expected hermeticity-report.json")
        val report = RewindJson.asObject(RewindJson.parse(reportFile.readText()))
        assertEquals(0, RewindJson.asInt(RewindJson.asObject(report["summary"])["configLeaks"]), reportFile.readText())
        assertTrue(RewindJson.asArray(report["configLeaks"]).isEmpty(), reportFile.readText())
    }

    @Test
    fun `auditConfigLeaks ignores worker tmpdir and Rewind DefaultFileSystemProvider while flagging custom provider`(@TempDir tempDir: File) {
        val pbProject = ProjectBuilder.builder().withProjectDir(tempDir).build()
        val workerTmpDir = File(tempDir, "build/tmp/test/work").apply { mkdirs() }
        val rewindProvider = "dev.rewind.gradle.tracer.RewindTaskIoFileSystemProvider"

        val integrationTest = pbProject.tasks.register("integrationTest", GradleTestTask::class.java) {
            jvmArgs(
                "-Dorg.gradle.internal.worker.tmpdir=${workerTmpDir.absolutePath}",
                "-Djava.nio.file.spi.DefaultFileSystemProvider=$rewindProvider"
            )
            systemProperty("org.gradle.internal.worker.tmpdir", workerTmpDir)
            systemProperty("java.nio.file.spi.DefaultFileSystemProvider", rewindProvider)
            inputs.property("org.gradle.internal.worker.tmpdir", workerTmpDir)
            inputs.property("systemProperties.org.gradle.internal.worker.tmpdir", workerTmpDir.absolutePath)
        }.get()

        val cleanLeaks = RewindHermeticityAuditor.collectTaskConfigLeaks(
            integrationTest,
            ":",
            tempDir,
            tempDir
        )
        assertTrue(cleanLeaks.isEmpty(), "Expected 0 leaks for worker.tmpdir & Rewind FS provider, got: $cleanLeaks")

        assertTrue(RewindHermeticityAuditor.isRewindInternalPropertyKey("org.gradle.internal.worker.tmpdir"))
        assertTrue(RewindHermeticityAuditor.isRewindInternalPropertyKey("systemProperties.org.gradle.internal.worker.tmpdir"))
        assertTrue(RewindHermeticityAuditor.isRewindInternalMapEntry("java.nio.file.spi.DefaultFileSystemProvider", rewindProvider))
        assertFalse(RewindHermeticityAuditor.isRewindInternalMapEntry("java.nio.file.spi.DefaultFileSystemProvider", "com.example.CustomFsProvider"))

        val sanitized = RewindHermeticityAuditor.sanitizeForLeakCheck(
            "[-Dorg.gradle.internal.worker.tmpdir=${workerTmpDir.absolutePath}, -Djava.nio.file.spi.DefaultFileSystemProvider=$rewindProvider, {org.gradle.internal.worker.tmpdir=${workerTmpDir.absolutePath}, java.nio.file.spi.DefaultFileSystemProvider=$rewindProvider}]",
            isTestTask = true
        )
        assertFalse(sanitized.contains(tempDir.absolutePath.replace('\\', '/')), "sanitized=$sanitized")
        assertFalse(sanitized.contains("dev.rewind."), "sanitized=$sanitized")

        val customPreserved = RewindHermeticityAuditor.sanitizeForLeakCheck(
            "[-Djava.nio.file.spi.DefaultFileSystemProvider=com.example.CustomFsProvider, -Duser.leak=${tempDir.absolutePath}]",
            isTestTask = true
        )
        assertTrue(customPreserved.contains("com.example.CustomFsProvider"), "customPreserved=$customPreserved")
        assertTrue(customPreserved.contains(tempDir.absolutePath.replace('\\', '/')), "customPreserved=$customPreserved")

        // Non-Rewind provider with a path leak or separate user leak must still be caught
        integrationTest.systemProperty("java.nio.file.spi.DefaultFileSystemProvider", "com.example.CustomFsProvider")
        integrationTest.systemProperty("customLeakPath", File(tempDir, "custom-leak.txt"))
        val realLeaks = RewindHermeticityAuditor.collectTaskConfigLeaks(
            integrationTest,
            ":",
            tempDir,
            tempDir
        )
        assertTrue(
            realLeaks.any { it.kind == "absolute_path_input_property" && it.propertyKey == "systemProperties" },
            "Expected customLeakPath leak in $realLeaks"
        )
    }

    private fun localJunit5Jars(): List<File> {
        val out = LinkedHashSet<File>()
        val probeClasses = listOf(
            "org.junit.jupiter.api.Test",
            "org.junit.jupiter.api.Assertions",
            "org.junit.jupiter.engine.JupiterTestEngine",
            "org.junit.platform.engine.TestEngine",
            "org.junit.platform.commons.JUnitException",
            "org.junit.platform.launcher.Launcher",
            "org.opentest4j.AssertionFailedError",
            "org.apiguardian.api.API"
        )
        for (clsName in probeClasses) {
            runCatching {
                Class.forName(clsName).protectionDomain?.codeSource?.location?.toURI()?.let { File(it) }
            }.getOrNull()?.takeIf { it.isFile }?.let { out.add(it) }
        }
        System.getProperty("java.class.path")
            ?.split(File.pathSeparator)
            ?.map { File(it) }
            ?.filter { f ->
                f.isFile && f.name.endsWith(".jar") && (
                    f.name.contains("junit") ||
                        f.name.contains("opentest4j") ||
                        f.name.contains("apiguardian")
                    )
            }
            ?.forEach { out.add(it) }
        return out.toList()
    }

    @Test
    fun `custom integrationTest sourceSet and task selection routes rewindCheck to integrationTestClasses instead of testClasses`(
        @TempDir tempDir: File
    ) {
        // Unit checks for task path normalization and classes task derivation
        val rootProj = ProjectBuilder.builder().withProjectDir(tempDir).build()
        val subProj = ProjectBuilder.builder().withProjectDir(File(tempDir, "sub").apply { mkdirs() })
            .withParent(rootProj)
            .withName("sub")
            .build()
        assertEquals("integrationTest", RewindPlugin.normalizeRequestedTestTaskName(rootProj, "integrationTest"))
        assertEquals("integrationTest", RewindPlugin.normalizeRequestedTestTaskName(rootProj, ":integrationTest"))
        assertNull(RewindPlugin.normalizeRequestedTestTaskName(subProj, ":integrationTest"))
        assertEquals("integrationTest", RewindPlugin.normalizeRequestedTestTaskName(subProj, ":sub:integrationTest"))
        assertEquals("integrationTest", RewindPlugin.normalizeRequestedTestTaskName(subProj, "sub:integrationTest"))
        assertNull(RewindPlugin.normalizeRequestedTestTaskName(rootProj, ":sub:integrationTest"))
        assertNull(RewindPlugin.normalizeRequestedTestTaskName(rootProj, "  "))

        val projectDir = File(tempDir, "custom-sourceset-project").apply { mkdirs() }
        val argsFile = File(tempDir, "custom-sourceset-args.txt")
        val fakeRewindBin = File(tempDir, "fake-rewindjvm.sh").apply {
            writeText(
                """
                #!/usr/bin/env sh
                printf '%s\n' "$@" > "${argsFile.absolutePath}"
                echo '{"status":"pass"}'
                """.trimIndent()
            )
            setExecutable(true)
        }

        File(projectDir, "src/test/java/sample/UnitOnlyTest.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package sample;
                public class UnitOnlyTest {
                    public void dummy() {}
                }
                """.trimIndent()
            )
        }
        File(projectDir, "src/integrationTest/java/sample/IntegrationOnlyTest.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package sample;
                public class IntegrationOnlyTest {
                    public void dummy() {}
                }
                """.trimIndent()
            )
        }
        File(projectDir, "src/integrationTest/resources/integration-marker.txt").apply {
            parentFile.mkdirs()
            writeText("integration-classpath-marker\n")
        }

        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"custom-sourceset-project\"\n")
        val baseBuildScript = """
            plugins {
                java
                id("dev.rewind.jvm")
            }

            val integrationTestSourceSet = sourceSets.create("integrationTest") {
                compileClasspath += sourceSets.main.get().output
                runtimeClasspath += sourceSets.main.get().output
            }

            tasks.register<Test>("integrationTest") {
                testClassesDirs = integrationTestSourceSet.output.classesDirs
                classpath = integrationTestSourceSet.runtimeClasspath
            }
        """.trimIndent()
        File(projectDir, "build.gradle.kts").writeText(baseBuildScript)

        // 1) -Prewind.testTask=integrationTest defers registration and runs :integrationTestClasses without :testClasses
        val propResult = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "rewindCheck",
                "-Prewind.testTask=integrationTest",
                "-Prewind.rewindBinary=${fakeRewindBin.absolutePath}"
            )
            .build()

        assertEquals(TaskOutcome.SUCCESS, propResult.task(":integrationTestClasses")?.outcome, propResult.output)
        assertNull(propResult.task(":testClasses"), "Expected :testClasses not to run:\n${propResult.output}")
        assertTrue(argsFile.isFile, "Expected fake-rewindjvm args file")
        val propLines = argsFile.readLines()
        assertTrue(propLines.contains("sample.IntegrationOnlyTest"), "Expected IntegrationOnlyTest in $propLines")
        assertFalse(propLines.contains("sample.UnitOnlyTest"), "Did not expect UnitOnlyTest in $propLines")
        val cpIdx = propLines.indexOf("--cp")
        assertTrue(cpIdx >= 0 && cpIdx + 1 < propLines.size, "Missing --cp in $propLines")
        assertTrue(
            propLines[cpIdx + 1].replace('\\', '/').contains("integrationTest"),
            "Expected integrationTest classes & runtime classpath in --cp: ${propLines[cpIdx + 1]}"
        )

        // 2) -Drewind.testTask=integrationTest works identically via startParameter.systemPropertiesArgs
        argsFile.delete()
        val sysPropResult = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "clean",
                "rewindCheck",
                "-Drewind.testTask=integrationTest",
                "-Prewind.rewindBinary=${fakeRewindBin.absolutePath}"
            )
            .build()

        assertEquals(TaskOutcome.SUCCESS, sysPropResult.task(":integrationTestClasses")?.outcome, sysPropResult.output)
        assertNull(sysPropResult.task(":testClasses"), "Expected :testClasses not to run:\n${sysPropResult.output}")
        val sysPropLines = argsFile.readLines()
        assertTrue(sysPropLines.contains("sample.IntegrationOnlyTest"), "Expected IntegrationOnlyTest in $sysPropLines")
        assertFalse(sysPropLines.contains("sample.UnitOnlyTest"), "Did not expect UnitOnlyTest in $sysPropLines")

        // 3) rewind { testTask.set("integrationTest") } reconfigures eagerly registered rewindCheck in afterEvaluate
        File(projectDir, "build.gradle.kts").writeText(
            baseBuildScript + "\n\nrewind {\n    testTask.set(\"integrationTest\")\n}\n"
        )
        argsFile.delete()
        val dslResult = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "clean",
                "rewindCheck",
                "-Prewind.rewindBinary=${fakeRewindBin.absolutePath}"
            )
            .build()

        assertEquals(TaskOutcome.SUCCESS, dslResult.task(":integrationTestClasses")?.outcome, dslResult.output)
        assertNull(dslResult.task(":testClasses"), "Expected :testClasses not to run:\n${dslResult.output}")
        val dslLines = argsFile.readLines()
        assertTrue(dslLines.contains("sample.IntegrationOnlyTest"), "Expected IntegrationOnlyTest in $dslLines")
        assertFalse(dslLines.contains("sample.UnitOnlyTest"), "Did not expect UnitOnlyTest in $dslLines")
    }

    @Test
    fun `user -P and -D properties are forwarded to custom integrationTest Test task and rewindCheck without clobbering build script systemProperty`(
        @TempDir tempDir: File
    ) {
        assertFalse(RewindPlugin.isForwardableUserProperty("rewind.testTask"))
        assertFalse(RewindPlugin.isForwardableUserProperty("org.gradle.daemon"))
        assertFalse(RewindPlugin.isForwardableUserProperty("java.home"))
        assertFalse(RewindPlugin.isForwardableUserProperty("jdk.module.path"))
        assertFalse(RewindPlugin.isForwardableUserProperty("sun.arch.data.model"))
        assertFalse(RewindPlugin.isForwardableUserProperty("os.name"))
        assertFalse(RewindPlugin.isForwardableUserProperty("user.dir"))
        assertFalse(RewindPlugin.isForwardableUserProperty("file.encoding"))
        assertFalse(RewindPlugin.isForwardableUserProperty("line.separator"))
        assertFalse(RewindPlugin.isForwardableUserProperty("path.separator"))
        assertFalse(RewindPlugin.isForwardableUserProperty("awt.toolkit"))
        assertFalse(RewindPlugin.isForwardableUserProperty("apple.laf.useScreenMenuBar"))
        assertFalse(RewindPlugin.isForwardableUserProperty("com.sun.management.jmxremote"))
        assertFalse(RewindPlugin.isForwardableUserProperty("gradle.user.home"))
        assertFalse(RewindPlugin.isForwardableUserProperty("kotlin.daemon.jvm.options"))
        assertFalse(RewindPlugin.isForwardableUserProperty("android.useAndroidX"))
        assertFalse(RewindPlugin.isForwardableUserProperty("signing.gnupg.executable"))
        assertFalse(RewindPlugin.isForwardableUserProperty("maven.repo.local"))
        assertFalse(RewindPlugin.isForwardableUserProperty("sonatype.profileId"))
        assertFalse(RewindPlugin.isForwardableUserProperty("publish.dryRun"))
        assertFalse(RewindPlugin.isForwardableUserProperty("javax.xml.parsers.DocumentBuilderFactory"))
        assertFalse(RewindPlugin.isForwardableUserProperty("http.proxyHost"))
        assertFalse(RewindPlugin.isForwardableUserProperty("https.proxyHost"))
        assertFalse(RewindPlugin.isForwardableUserProperty("systemProp.custom"))
        assertFalse(RewindPlugin.isForwardableUserProperty("db.password"))
        assertFalse(RewindPlugin.isForwardableUserProperty("MY_PASSWORD"))
        assertFalse(RewindPlugin.isForwardableUserProperty("apiSecret"))
        assertFalse(RewindPlugin.isForwardableUserProperty("SECRET_VALUE"))
        assertFalse(RewindPlugin.isForwardableUserProperty("oauthToken"))
        assertFalse(RewindPlugin.isForwardableUserProperty("GITHUB_TOKEN"))
        assertFalse(RewindPlugin.isForwardableUserProperty("signingKey"))
        assertFalse(RewindPlugin.isForwardableUserProperty("API_KEY"))
        assertFalse(RewindPlugin.isForwardableUserProperty("basicAuth"))
        assertFalse(RewindPlugin.isForwardableUserProperty("AUTH_HEADER"))
        assertFalse(RewindPlugin.isForwardableUserProperty(""))
        assertTrue(RewindPlugin.isForwardableUserProperty("customProjectProp"))
        assertTrue(RewindPlugin.isForwardableUserProperty("customSysProp"))
        assertTrue(RewindPlugin.isForwardableUserProperty("feature.flag"))

        val junitJars = localJunit5Jars()
        assertTrue(junitJars.isNotEmpty(), "Expected local JUnit 5 jars on test classpath")
        val junitFilesExpr = junitJars.joinToString(",\n                ") {
            "\"${it.absolutePath.replace("\\", "\\\\")}\""
        }

        val projectDir = File(tempDir, "prop-forward-project").apply { mkdirs() }
        val argsFile = File(tempDir, "prop-forward-args.txt")
        val fakeRewindBin = File(tempDir, "fake-rewindjvm.sh").apply {
            writeText(
                """
                #!/usr/bin/env sh
                printf '%s\n' "$@" > "${argsFile.absolutePath}"
                echo '{"status":"pass"}'
                """.trimIndent()
            )
            setExecutable(true)
        }

        File(projectDir, "src/integrationTest/java/sample/IntegrationPropsTest.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package sample;

                import org.junit.jupiter.api.Test;
                import static org.junit.jupiter.api.Assertions.assertEquals;
                import static org.junit.jupiter.api.Assertions.assertNull;

                public class IntegrationPropsTest {
                    @Test
                    void receivesForwardedCliPropertiesWithoutClobberingBuildScript() {
                        assertEquals("fromP", System.getProperty("customProjectProp"));
                        assertEquals("fromD", System.getProperty("customSysProp"));
                        assertEquals("fromD", System.getProperty("bothOverrideProp"));
                        assertEquals("fromBuildScript", System.getProperty("buildScriptWins"));
                        assertNull(System.getProperty("rewind.customInternal"));
                    }
                }
                """.trimIndent()
            )
        }

        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"prop-forward-project\"\n")
        fun renderBuildScript(includePlugin: Boolean): String {
            val pluginLine = if (includePlugin) "id(\"dev.rewind.jvm\")" else ""
            return """
                plugins {
                    java
                    $pluginLine
                }

                val integrationTestSourceSet = sourceSets.create("integrationTest") {
                    compileClasspath += sourceSets.main.get().output
                    runtimeClasspath += sourceSets.main.get().output
                }

                val localJunit = files(
                    $junitFilesExpr
                )

                dependencies {
                    "integrationTestImplementation"(localJunit)
                    "integrationTestRuntimeOnly"(localJunit)
                }

                tasks.register<Test>("integrationTest") {
                    testClassesDirs = integrationTestSourceSet.output.classesDirs
                    classpath = integrationTestSourceSet.runtimeClasspath
                    useJUnitPlatform()
                    systemProperty("buildScriptWins", "fromBuildScript")
                }
            """.trimIndent()
        }
        File(projectDir, "build.gradle.kts").writeText(renderBuildScript(includePlugin = true))

        // 1) Running integrationTest with -Prewind.enabled=true forwards -P and -D props into the real JUnit JVM
        val testResult = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "integrationTest",
                "-Prewind.enabled=true",
                "-PcustomProjectProp=fromP",
                "-DcustomSysProp=fromD",
                "-PbothOverrideProp=fromP",
                "-DbothOverrideProp=fromD",
                "-PbuildScriptWins=fromP",
                "-DbuildScriptWins=fromD",
                "-Prewind.customInternal=skipMe"
            )
            .build()

        assertEquals(TaskOutcome.SUCCESS, testResult.task(":integrationTest")?.outcome, testResult.output)

        // 2) Running rewindCheck -Prewind.testTask=integrationTest forwards -P and -D props as --jvm-arg
        val checkResult = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "rewindCheck",
                "-Prewind.testTask=integrationTest",
                "-Prewind.rewindBinary=${fakeRewindBin.absolutePath}",
                "-PcustomProjectProp=fromP",
                "-DcustomSysProp=fromD",
                "-PbothOverrideProp=fromP",
                "-DbothOverrideProp=fromD",
                "-PbuildScriptWins=fromP",
                "-DbuildScriptWins=fromD",
                "-Prewind.customInternal=skipMe"
            )
            .build()

        assertEquals(TaskOutcome.SUCCESS, checkResult.task(":rewindCheck")?.outcome, checkResult.output)
        val capturedLines = argsFile.readLines()
        assertTrue(capturedLines.contains("sample.IntegrationPropsTest"), "Expected IntegrationPropsTest in $capturedLines")
        assertFalse(capturedLines.contains("--jvm-arg"), "Bare --jvm-arg token (rejected by rewindjvm) in $capturedLines")
        val forwardedJvmArgs = capturedLines.filter { it.startsWith("--jvm-arg=") }.map { it.removePrefix("--jvm-arg=") }
        assertTrue(forwardedJvmArgs.contains("-DcustomProjectProp=fromP"), "Missing -P prop in $forwardedJvmArgs")
        assertTrue(forwardedJvmArgs.contains("-DcustomSysProp=fromD"), "Missing -D prop in $forwardedJvmArgs")
        assertTrue(forwardedJvmArgs.contains("-DbothOverrideProp=fromD"), "Expected -D to win in $forwardedJvmArgs")
        assertFalse(forwardedJvmArgs.contains("-DbothOverrideProp=fromP"), "Duplicate -P prop in $forwardedJvmArgs")
        assertTrue(
            forwardedJvmArgs.contains("-DbuildScriptWins=fromBuildScript"),
            "Expected build script systemProperty to win in $forwardedJvmArgs"
        )
        assertFalse(forwardedJvmArgs.contains("-DbuildScriptWins=fromP"), "Clobbered build script prop in $forwardedJvmArgs")
        assertFalse(forwardedJvmArgs.contains("-DbuildScriptWins=fromD"), "Clobbered build script prop in $forwardedJvmArgs")
        assertFalse(
            forwardedJvmArgs.any { it.startsWith("-Drewind.customInternal=") },
            "Expected internal rewind.* property not to be forwarded: $forwardedJvmArgs"
        )

        // 3) Init script fallback path also forwards -P and -D properties into integrationTest without clobbering
        val initScriptText = checkNotNull(
            javaClass.classLoader.getResource("rewind-init.gradle.kts")
        ) { "rewind-init.gradle.kts resource missing" }.readText()
        val fallbackInit = File(tempDir, "rewind-init-props-fallback.gradle.kts").apply {
            writeText(
                initScriptText.replace(
                    "\"dev.rewind.gradle.RewindPlugin\"",
                    "\"dev.rewind.gradle.NonExistentPlugin\""
                )
            )
        }
        File(projectDir, "build.gradle.kts").writeText(renderBuildScript(includePlugin = false))

        val fallbackResult = GradleRunner.create()
            .withProjectDir(projectDir)
            .withArguments(
                "integrationTest",
                "--rerun-tasks",
                "-I", fallbackInit.absolutePath,
                "-PcustomProjectProp=fromP",
                "-DcustomSysProp=fromD",
                "-PbothOverrideProp=fromP",
                "-DbothOverrideProp=fromD",
                "-PbuildScriptWins=fromP",
                "-DbuildScriptWins=fromD",
                "-Prewind.customInternal=skipMe"
            )
            .build()

        assertEquals(TaskOutcome.SUCCESS, fallbackResult.task(":integrationTest")?.outcome, fallbackResult.output)
    }

    @Test
    fun `isForwardableUserProperty blocks denylisted prefixes and sensitive substrings case-insensitively and fallback respects denylist`(
        @TempDir tempDir: File
    ) {
        val blockedPrefixes = listOf(
            "kotlin.code.style",
            "android.enableJetifier",
            "signing.useGpgCmd",
            "maven.repo.local",
            "sonatype.stagingProfileId",
            "publish.dryRun",
            "javax.net.debug",
            "http.proxyHost",
            "https.proxyPort",
            "systemProp.http.nonProxyHosts"
        )
        for (prop in blockedPrefixes) {
            assertFalse(RewindPlugin.isForwardableUserProperty(prop), "Expected prefix denylist to block $prop")
        }

        val sensitiveKeys = listOf(
            "password",
            "db.Password",
            "USER_PASSWORD",
            "secret",
            "clientSecret",
            "WEBHOOK_SECRET",
            "token",
            "bearerToken",
            "CI_JOB_TOKEN",
            "key",
            "encryptionKey",
            "ACCESS_KEY_ID",
            "auth",
            "oauthMode",
            "PROXY_AUTH"
        )
        for (prop in sensitiveKeys) {
            assertFalse(RewindPlugin.isForwardableUserProperty(prop), "Expected sensitive substring filter to block $prop")
        }

        // Verify rewindCheck also omits denylisted prefixes and sensitive substrings
        val projectDir = File(tempDir, "denylist-project").apply { mkdirs() }
        val argsFile = File(tempDir, "denylist-args.txt")
        val fakeRewindBin = File(tempDir, "fake-rewindjvm.sh").apply {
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
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"denylist-project\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }
            """.trimIndent()
        )

        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "rewindCheck",
                "-Prewind.rewindBinary=${fakeRewindBin.absolutePath}",
                "-PallowedProp=ok",
                "-Pkotlin.incremental=false",
                "-Ppublish.dryRun=true",
                "-Psonatype.profileId=123",
                "-PdbPassword=supersecret",
                "-PAPI_TOKEN=tok123",
                "-PsigningKey=key123",
                "-PbasicAuth=user:pass",
                "-Dhttp.proxyHost=10.0.0.1",
                "-DsystemProp.custom=val"
            )
            .build()

        assertEquals(TaskOutcome.SUCCESS, result.task(":rewindCheck")?.outcome, result.output)
        val forwardedJvmArgs = argsFile.readLines().filter { it.startsWith("--jvm-arg=") }.map { it.removePrefix("--jvm-arg=") }
        assertTrue(forwardedJvmArgs.contains("-DallowedProp=ok"), "Expected allowedProp in $forwardedJvmArgs")
        for (blocked in listOf(
            "kotlin.incremental",
            "publish.dryRun",
            "sonatype.profileId",
            "dbPassword",
            "API_TOKEN",
            "signingKey",
            "basicAuth",
            "http.proxyHost",
            "systemProp.custom"
        )) {
            assertFalse(
                forwardedJvmArgs.any { it.startsWith("-D$blocked=") || it == "-D$blocked" },
                "Did not expect blocked property $blocked in $forwardedJvmArgs"
            )
        }
    }

    @Test
    fun `user -P and -D properties are not forwarded to Test task when rewind is disabled`(
        @TempDir tempDir: File
    ) {
        val junitJars = localJunit5Jars()
        assertTrue(junitJars.isNotEmpty(), "Expected local JUnit 5 jars on test classpath")
        val junitFilesExpr = junitJars.joinToString(",\n                ") {
            "\"${it.absolutePath.replace("\\", "\\\\")}\""
        }

        val projectDir = File(tempDir, "disabled-prop-forward").apply { mkdirs() }
        File(projectDir, "src/test/java/sample/DisabledForwardingTest.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package sample;

                import org.junit.jupiter.api.Test;
                import static org.junit.jupiter.api.Assertions.assertNull;

                public class DisabledForwardingTest {
                    @Test
                    void doesNotReceiveCliPropertiesWhenRewindDisabled() {
                        assertNull(System.getProperty("customProjectProp"));
                        assertNull(System.getProperty("customSysProp"));
                    }
                }
                """.trimIndent()
            )
        }
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"disabled-prop-forward\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }

            val localJunit = files(
                $junitFilesExpr
            )

            dependencies {
                testImplementation(localJunit)
                testRuntimeOnly(localJunit)
            }

            tasks.test {
                useJUnitPlatform()
            }
            """.trimIndent()
        )

        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "test",
                "-PcustomProjectProp=fromP",
                "-DcustomSysProp=fromD"
            )
            .build()

        assertEquals(TaskOutcome.SUCCESS, result.task(":test")?.outcome, result.output)
    }

    @Test
    fun `autoSeed generates fresh Test JVM seed and task-order seed on Configuration Cache reuse`(
        @TempDir tempDir: File
    ) {
        val junitJars = localJunit5Jars()
        assertTrue(junitJars.isNotEmpty(), "Expected local JUnit 5 jars on test classpath")
        val junitFilesExpr = junitJars.joinToString(",\n                ") {
            "\"${it.absolutePath.replace("\\", "\\\\")}\""
        }

        // 1. Level 1 Test JVM seed with -Prewind.enabled=true -Prewind.autoSeed=true --configuration-cache
        val testProjDir = File(tempDir, "cc-autoseed-test").apply { mkdirs() }
        val capturedSeedFile = File(testProjDir, "build/captured-seed.txt")
        val escapedSeedFile = capturedSeedFile.absolutePath.replace("\\", "\\\\")
        File(testProjDir, "src/test/java/sample/CaptureSeedTest.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package sample;

                import org.junit.jupiter.api.Test;
                import java.nio.charset.StandardCharsets;
                import java.nio.file.Files;
                import java.nio.file.Paths;
                import static org.junit.jupiter.api.Assertions.assertNotNull;

                public class CaptureSeedTest {
                    @Test
                    void capturesRuntimeSeed() throws Exception {
                        String seed = System.getProperty("rewind.seed");
                        assertNotNull(seed);
                        Files.createDirectories(Paths.get("$escapedSeedFile").getParent());
                        Files.write(Paths.get("$escapedSeedFile"), seed.getBytes(StandardCharsets.UTF_8));
                    }
                }
                """.trimIndent()
            )
        }
        File(testProjDir, "settings.gradle.kts").writeText("rootProject.name = \"cc-autoseed-test\"\n")
        File(testProjDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }

            val localJunit = files(
                $junitFilesExpr
            )

            dependencies {
                testImplementation(localJunit)
                testRuntimeOnly(localJunit)
            }

            tasks.test {
                useJUnitPlatform()
            }
            """.trimIndent()
        )

        val run1 = GradleRunner.create()
            .withProjectDir(testProjDir)
            .withPluginClasspath()
            .withArguments(
                "test",
                "-Prewind.enabled=true",
                "-Prewind.autoSeed=true",
                "--configuration-cache"
            )
            .build()
        assertEquals(TaskOutcome.SUCCESS, run1.task(":test")?.outcome, run1.output)
        assertTrue(capturedSeedFile.isFile, run1.output)
        val seed1 = capturedSeedFile.readText().trim()
        assertNotNull(seed1.toLongOrNull(), "Expected numeric rewind.seed in Run 1, got '$seed1'")

        val reportHtmlFile = File(testProjDir, "build/reports/rewind/index.html")
        assertTrue(reportHtmlFile.isFile, run1.output)
        assertTrue(reportHtmlFile.readText().contains("Seed: <code>$seed1</code>"), reportHtmlFile.readText())

        capturedSeedFile.delete()
        val run2 = GradleRunner.create()
            .withProjectDir(testProjDir)
            .withPluginClasspath()
            .withArguments(
                "test",
                "-Prewind.enabled=true",
                "-Prewind.autoSeed=true",
                "--configuration-cache"
            )
            .build()
        assertTrue(
            run2.output.contains("Reusing configuration cache."),
            "Expected Configuration Cache reuse in Run 2:\n${run2.output}"
        )
        assertEquals(TaskOutcome.SUCCESS, run2.task(":test")?.outcome, run2.output)
        assertTrue(capturedSeedFile.isFile, run2.output)
        val seed2 = capturedSeedFile.readText().trim()
        assertNotNull(seed2.toLongOrNull(), "Expected numeric rewind.seed in Run 2, got '$seed2'")
        assertNotEquals(seed1, seed2, "Expected fresh execution-time rewind.seed on CC reuse (both were $seed1)")
        assertTrue(reportHtmlFile.readText().contains("Seed: <code>$seed2</code>"), reportHtmlFile.readText())

        // 2. Level 2 task ordering with -Prewind.autoSeed=true --configuration-cache (default and isolatedOrderGate)
        for (isolatedGate in listOf(false, true)) {
            val orderProjDir = File(tempDir, "cc-autoseed-order-$isolatedGate").apply { mkdirs() }
            File(orderProjDir, "settings.gradle.kts").writeText(
                """
                rootProject.name = "cc-autoseed-order"
                include(":subA", ":subB", ":subC")
                """.trimIndent()
            )
            File(orderProjDir, "build.gradle.kts").writeText(
                """
                plugins {
                    id("dev.rewind.jvm")
                }
                """.trimIndent()
            )
            for (sub in listOf("subA", "subB", "subC")) {
                val subDir = File(orderProjDir, sub).apply { mkdirs() }
                File(subDir, "build.gradle.kts").writeText(
                    """
                    tasks.register("work") {
                        doLast { println("EXECUTED :$sub:work") }
                    }
                    """.trimIndent()
                )
            }

            val orderArgs = buildList {
                add(":subA:work")
                add(":subB:work")
                add(":subC:work")
                add("-Prewind.autoSeed=true")
                if (isolatedGate) {
                    add("-Prewind.isolatedOrderGate=true")
                }
                add("--configuration-cache")
                add("--parallel")
                add("--max-workers=3")
            }

            val orderFile = File(orderProjDir, "build/reports/rewind/task-order.txt")
            GradleRunner.create()
                .withProjectDir(orderProjDir)
                .withPluginClasspath()
                .withArguments(orderArgs)
                .build()
            assertTrue(orderFile.isFile, "Expected task-order.txt after Run 1")
            val orderSeed1 = orderFile.readLines()
                .firstOrNull { it.startsWith("# rewind task order seed=") }
                ?.removePrefix("# rewind task order seed=")
                ?.trim()
            assertNotNull(orderSeed1?.toLongOrNull(), orderFile.readText())

            val orderRun2 = GradleRunner.create()
                .withProjectDir(orderProjDir)
                .withPluginClasspath()
                .withArguments(orderArgs)
                .build()
            assertTrue(
                orderRun2.output.contains("Reusing configuration cache."),
                "Expected Configuration Cache reuse (isolatedGate=$isolatedGate):\n${orderRun2.output}"
            )
            val orderSeed2 = orderFile.readLines()
                .firstOrNull { it.startsWith("# rewind task order seed=") }
                ?.removePrefix("# rewind task order seed=")
                ?.trim()
            assertNotNull(orderSeed2?.toLongOrNull(), orderFile.readText())
            assertNotEquals(
                orderSeed1,
                orderSeed2,
                "Expected fresh task-order seed on CC reuse (isolatedGate=$isolatedGate, both were $orderSeed1)"
            )
        }
    }
}
