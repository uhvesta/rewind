package dev.rewind.gradle

import org.gradle.testfixtures.ProjectBuilder
import org.gradle.testkit.runner.GradleRunner
import org.gradle.testkit.runner.TaskOutcome
import org.junit.jupiter.api.Assertions.*
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import java.io.File
import java.nio.charset.StandardCharsets
import java.util.Locale
import java.util.jar.JarEntry
import java.util.jar.JarFile
import java.util.jar.JarOutputStream

class RewindProfileAndPluginWave1Test {
    @TempDir lateinit var dir: File

    private fun runner(vararg args: String) = GradleRunner.create()
        .withProjectDir(dir).withPluginClasspath().withArguments("--max-workers=2", *args)

    @Test
    fun passingCleanup() {
        val project = ProjectBuilder.builder().withProjectDir(dir).build()
        val reports = dir.resolve("out/reports/rewind")
        val v1 = reports.resolve("capsule-v1.json")
        val v2 = reports.resolve("capsule-v2.json")
        val service = project.gradle.sharedServices.registerIfAbsent("cleanup", RewindProfileBuildService::class.java) {
            parameters.capsuleFile.set(v1)
            parameters.profileEnabled.set(true)
        }.get()
        service.close()
        assertFalse(dir.resolve("out").exists())
        reports.mkdirs()
        v1.writeText("old")
        v2.writeText("old")
        service.close()
        assertFalse(v1.exists() || v2.exists())
        v1.mkdir()
        v2.writeText("old")
        service.close()
        assertTrue(v1.isDirectory)
        assertFalse(v2.exists())
    }

    @Test
    fun jvmKotlinOrdering() {
        for (name in listOf("kotlinCompile", "kotlinJvmTest")) assertFalse(RewindPlugin.shouldSkipTaskForOrdering(name))
        for (name in listOf("kotlinNodeJsSetup", "kotlinYarnSetup", "kotlinWasmCompile", "kotlinNativeCompile")) {
            assertTrue(RewindPlugin.shouldSkipTaskForOrdering(name))
        }
    }

    private fun fixture() {
        val jars = listOf(
            "org.junit.jupiter.api.Test", "org.junit.jupiter.engine.JupiterTestEngine",
            "org.junit.platform.commons.JUnitException", "org.junit.platform.engine.TestEngine",
            "org.junit.platform.launcher.Launcher", "org.opentest4j.AssertionFailedError"
        ).joinToString { "'${File(Class.forName(it).protectionDomain.codeSource.location.toURI()).invariantSeparatorsPath}'" }
        dir.resolve("settings.gradle").writeText("rootProject.name='wave'\nbuildCache { local { directory = file('cache') } }")
        dir.resolve("build.gradle").writeText("""
            plugins { id 'java'; id 'dev.rewind.jvm' }
            layout.buildDirectory.set(file('out'))
            dependencies { testImplementation files($jars) }
            test {
                useJUnitPlatform()
                environment 'WAVE_ENV', 'secret-value'
                systemProperty 'wave.password', 'hidden-value'
            }
        """.trimIndent())
        dir.resolve("src/test/java").mkdirs()
        dir.resolve("src/test/java/WaveTest.java").writeText("class WaveTest { @org.junit.jupiter.api.Test void pass() {} }")
    }

    @Test
    fun tierOneRestoresUnprofiledCacheEntry() {
        fixture()
        assertEquals(TaskOutcome.SUCCESS, runner("test", "--build-cache").build().task(":test")?.outcome)
        val result = runner("clean", "test", "--build-cache", "-Prewind.profile=tier1").build()
        assertEquals(TaskOutcome.FROM_CACHE, result.task(":test")?.outcome)
    }

    @Test
    fun javaBaseCustomTest() {
        dir.resolve("settings.gradle").writeText("rootProject.name='wave'")
        dir.resolve("build.gradle").writeText("""
            plugins { id 'java-base'; id 'dev.rewind.jvm' }
            tasks.register('testDebugUnitTest', Test)
            tasks.register('verifyAgent') {
                doLast {
                    def t = tasks.testDebugUnitTest
                    assert t.systemProperties['rewind.active'] == 'true'
                    assert t.systemProperties['rewind.portIsolation'] == 'true'
                    assert t.jvmArgs.any { it.startsWith('-javaagent:') }
                }
            }
        """.trimIndent())
        runner("verifyAgent", "-Prewind.enabled=true", "-Prewind.portIsolation=true").build()
    }

    @Test
    fun failureHashesSecretsAndRetainsBothForks() {
        fixture()
        dir.resolve("build.gradle").appendText("\ntest { forkEvery = 1 }")
        for (name in listOf("OneTest", "TwoTest")) {
            dir.resolve("src/test/java/$name.java").writeText(
                "class $name { @org.junit.jupiter.api.Test void fail() { throw new AssertionError(); } }"
            )
        }
        val result = runner("test", "-Prewind.profile=tier2", "--configuration-cache").buildAndFail()
        assertEquals(TaskOutcome.FAILED, result.task(":test")?.outcome, result.output)
        val json = dir.resolve("out/reports/rewind/capsule-v1.json").readText()
        for (secret in listOf("secret-value", "hidden-value")) {
            assertFalse(json.contains(secret))
            assertTrue(json.contains(RewindProfileBuildService.sha256Text(secret)))
        }
        val capsule = RewindJson.asObject(RewindJson.parse(json))
        for (key in listOf("tier1EventsPaths", "tier2SketchPaths")) {
            val paths = RewindJson.asArray(capsule[key])
            assertEquals(2, paths.distinct().size, key)
            paths.forEach { assertTrue(dir.resolve(it.toString()).isFile) }
        }
    }

    @Test
    fun snapshotDefersHashingAndIsReleased() {
        val project = ProjectBuilder.builder().withProjectDir(dir).build()
        project.plugins.apply("java")
        val task = project.tasks.getByName("test") as org.gradle.api.tasks.testing.Test
        task.environment("WAVE_ENV", "raw")
        val service = project.gradle.sharedServices.registerIfAbsent("snapshot", RewindProfileBuildService::class.java) {
            parameters.profileEnabled.set(true)
        }.get()
        service.recordTestLaunchSpec(task.path, task)
        val field = RewindProfileBuildService::class.java.getDeclaredField("testLaunches").apply { isAccessible = true }
        val launches = field.get(service) as Collection<*>
        val launch = requireNotNull(launches.single())
        val env = launch.javaClass.getDeclaredField("rawEnvVars").apply { isAccessible = true }
        assertEquals("raw", (env.get(launch) as Map<*, *>)["WAVE_ENV"])
        service.close()
        assertTrue(launches.isEmpty())
    }

    private fun readInitScriptText(name: String): String {
        val stream = javaClass.classLoader.getResourceAsStream(name)
        if (stream != null) {
            return stream.bufferedReader(StandardCharsets.UTF_8).use { it.readText() }
        }
        return File("src/main/resources/$name").readText(StandardCharsets.UTF_8)
    }

    private fun buildPluginJar(target: File): File {
        val pluginClasspath = GradleRunner.create().withPluginClasspath().pluginClasspath
        JarOutputStream(target.outputStream()).use { out ->
            val seen = HashSet<String>()
            if (seen.add("META-INF/MANIFEST.MF")) {
                out.putNextEntry(JarEntry("META-INF/MANIFEST.MF"))
                out.write("Manifest-Version: 1.0\n".toByteArray(StandardCharsets.UTF_8))
                out.closeEntry()
            }
            fun copyDir(base: File) {
                if (!base.isDirectory) return
                base.walkTopDown().filter { it.isFile }.forEach { f ->
                    val rel = f.relativeTo(base).invariantSeparatorsPath
                    if (!rel.equals("META-INF/MANIFEST.MF", ignoreCase = true) && seen.add(rel)) {
                        out.putNextEntry(JarEntry(rel))
                        f.inputStream().use { it.copyTo(out) }
                        out.closeEntry()
                    }
                }
            }
            for (entry in pluginClasspath) {
                if (entry.isDirectory) {
                    copyDir(entry)
                } else if (entry.isFile && entry.name.endsWith(".jar")) {
                    JarFile(entry).use { src ->
                        val entries = src.entries()
                        while (entries.hasMoreElements()) {
                            val e = entries.nextElement()
                            if (e.isDirectory) continue
                            val upper = e.name.uppercase(Locale.ROOT)
                            if (upper == "META-INF/MANIFEST.MF" ||
                                upper == "META-INF/INDEX.LIST" ||
                                upper == "MODULE-INFO.CLASS" ||
                                upper.endsWith("/MODULE-INFO.CLASS") ||
                                (upper.startsWith("META-INF/") && (
                                    upper.endsWith(".SF") || upper.endsWith(".DSA") ||
                                        upper.endsWith(".RSA") || upper.endsWith(".EC") ||
                                        upper.startsWith("META-INF/SIG-")
                                    ))
                            ) {
                                continue
                            }
                            if (seen.add(e.name)) {
                                out.putNextEntry(JarEntry(e.name))
                                src.getInputStream(e).use { it.copyTo(out) }
                                out.closeEntry()
                            }
                        }
                    }
                }
            }
            if ("dev/rewind/gradle/RewindProfilePlugin.class" !in seen) {
                copyDir(File("build/classes/kotlin/main"))
            }
            check("dev/rewind/gradle/RewindProfilePlugin.class" in seen) {
                "Incomplete plugin JAR built at ${target.absolutePath}"
            }
        }
        return target
    }

    @Test
    fun includedBuildRecordsItsOwnFailure() {
        val profileText = readInitScriptText("rewind-profile-init.gradle.kts")
        val initText = readInitScriptText("rewind-init.gradle.kts")
        assertFalse(profileText.contains("gradle.parent == null"))
        assertFalse(initText.contains("gradle.parent == null"))
        val diagnoseInit = File("../rewind-diagnose-plugin/src/main/resources/rewind-diagnose-init.gradle.kts")
        if (diagnoseInit.isFile) {
            assertFalse(diagnoseInit.readText().contains("gradle.parent == null"))
        }
        val profile = dir.resolve("rewind-profile-init.gradle.kts").apply { writeText(profileText) }
        val jar = buildPluginJar(dir.resolve("plugin.jar"))
        dir.resolve("settings.gradle").writeText("rootProject.name='wave'\nincludeBuild('child')")
        val child = dir.resolve("child").apply { mkdirs() }
        child.resolve("settings.gradle").writeText("rootProject.name='child'")
        child.resolve("build.gradle").writeText("tasks.register('broken') { doLast { throw new GradleException('child failure') } }")
        val result = runner("-I", profile.path, "-Drewind.pluginJar=$jar", ":child:broken").buildAndFail()
        assertTrue(result.output.contains("child failure"), result.output)
        assertTrue(child.resolve("build/reports/rewind/capsule-v1.json").readText().contains("includedBuildRoot"))
    }
}
