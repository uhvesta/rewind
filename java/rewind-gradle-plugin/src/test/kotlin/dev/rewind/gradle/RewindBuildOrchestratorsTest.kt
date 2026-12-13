package dev.rewind.gradle

import org.gradle.testfixtures.ProjectBuilder
import org.gradle.testkit.runner.GradleRunner
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNotNull
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import java.io.ByteArrayInputStream
import java.io.DataInputStream
import java.io.File
import java.nio.charset.StandardCharsets
import java.util.jar.JarEntry
import java.util.jar.JarFile
import java.util.jar.JarOutputStream

class RewindBuildOrchestratorsTest {

    private class WarmLeakTestHolder {
        companion object {
            @JvmField
            val CACHE: MutableMap<String, String> = HashMap()

            @JvmField
            var counter: Int = 0
        }
    }

    private fun buildPluginJar(target: File): File {
        val pluginClasspath = GradleRunner.create().withPluginClasspath().pluginClasspath
        JarOutputStream(target.outputStream()).use { jarOut ->
            val seen = HashSet<String>()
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
        }
        return target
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

    private fun readClassfileMagicAndMajor(bytes: ByteArray): Pair<Int, Int> {
        DataInputStream(ByteArrayInputStream(bytes)).use { dis ->
            val magic = dis.readInt()
            dis.readUnsignedShort() // minor_version
            val major = dis.readUnsignedShort()
            return magic to major
        }
    }

    private fun resolveJunitJarsFromClasspath(): List<File> {
        val files = LinkedHashSet<File>()
        val probeClasses = listOf(
            "org.junit.jupiter.api.Test",
            "org.junit.jupiter.engine.JupiterTestEngine",
            "org.junit.jupiter.params.ParameterizedTest",
            "org.junit.platform.commons.JUnitException",
            "org.junit.platform.engine.TestEngine",
            "org.junit.platform.launcher.Launcher",
            "org.opentest4j.AssertionFailedError",
            "org.apiguardian.api.API"
        )
        for (clsName in probeClasses) {
            runCatching {
                val cls = Class.forName(clsName)
                val loc = cls.protectionDomain?.codeSource?.location
                if (loc != null) {
                    val f = File(loc.toURI())
                    if (f.exists()) files.add(f.canonicalFile)
                }
            }
        }
        val cp = System.getProperty("java.class.path").orEmpty()
        for (entry in cp.split(File.pathSeparator)) {
            if (entry.isBlank()) continue
            val f = File(entry)
            if (!f.isFile || !f.name.endsWith(".jar")) continue
            if (f.name.startsWith("junit-") ||
                f.name.startsWith("opentest4j-") ||
                f.name.startsWith("apiguardian-api-")
            ) {
                files.add(f.canonicalFile)
            }
        }
        check(files.isNotEmpty()) { "Could not resolve local JUnit 5 jars from test classpath" }
        return files.sortedBy { it.name }
    }

    private fun junitFilesKotlinDslLiteral(jars: List<File>): String {
        return jars.joinToString(", ") { jar ->
            val escaped = jar.absolutePath.replace("\\", "\\\\").replace("\"", "\\\"")
            "\"$escaped\""
        }
    }

    private fun createStubJar(target: File): File {
        target.parentFile.mkdirs()
        JarOutputStream(target.outputStream()).use { jarOut ->
            jarOut.putNextEntry(JarEntry("META-INF/MANIFEST.MF"))
            jarOut.write("Manifest-Version: 1.0\n".toByteArray(StandardCharsets.UTF_8))
            jarOut.closeEntry()
        }
        return target
    }

    // -------------------------------------------------------------------------
    // 1. Multi-Java Bytecode Compatibility
    // -------------------------------------------------------------------------

    @Test
    fun `rewind-io-tracer jar is Java 8 bytecode and plugin classes are Java 11 bytecode`(@TempDir tempDir: File) {
        val loader = RewindPlugin::class.java.classLoader
        val tracerBytes = checkNotNull(
            loader.getResourceAsStream("rewind-io-tracer.jar")
        ) { "Expected rewind-io-tracer.jar resource on plugin classpath" }.use { it.readBytes() }

        val tracerJarFile = File(tempDir, "rewind-io-tracer.jar").apply { writeBytes(tracerBytes) }
        var tracerClassCount = 0
        JarFile(tracerJarFile).use { jar ->
            val entries = jar.entries()
            while (entries.hasMoreElements()) {
                val entry = entries.nextElement()
                if (!entry.isDirectory && entry.name.endsWith(".class")) {
                    tracerClassCount++
                    val classBytes = jar.getInputStream(entry).use { it.readBytes() }
                    val (magic, major) = readClassfileMagicAndMajor(classBytes)
                    assertEquals(0xCAFEBABE.toInt(), magic, "Invalid magic in ${entry.name}")
                    assertEquals(52, major, "Expected Java 8 (major 52) for tracer class ${entry.name}")
                }
            }
        }
        assertTrue(tracerClassCount > 0, "Expected at least one .class entry in rewind-io-tracer.jar")

        for (pluginClassEntry in listOf(
            "dev/rewind/gradle/RewindPlugin.class",
            "dev/rewind/gradle/RewindOverlapGateService.class"
        )) {
            val bytes = checkNotNull(loader.getResourceAsStream(pluginClassEntry)) {
                "Missing class resource $pluginClassEntry"
            }.use { it.readBytes() }
            val (magic, major) = readClassfileMagicAndMajor(bytes)
            assertEquals(0xCAFEBABE.toInt(), magic, "Invalid magic in $pluginClassEntry")
            assertEquals(55, major, "Expected Java 11 (major 55) for $pluginClassEntry")
        }

        val java8Bin = File("/Library/Java/JavaVirtualMachines/zulu-8.jdk/Contents/Home/bin/java")
        val java21Bin = File("/Library/Java/JavaVirtualMachines/openjdk-21.jdk/Contents/Home/bin/java")
        if (java8Bin.isFile && java21Bin.isFile) {
            val probeDir = File(tempDir, "probe").apply { mkdirs() }
            val probeSrc = File(probeDir, "IoProbe.java").apply {
                writeText(
                    """
                    import java.nio.file.Files;
                    import java.nio.file.Paths;

                    public class IoProbe {
                        public static void main(String[] args) throws Exception {
                            byte[] data = Files.readAllBytes(Paths.get(args[0]));
                            if (data.length == 0) {
                                throw new IllegalStateException("empty");
                            }
                        }
                    }
                    """.trimIndent()
                )
            }
            val classesDir = File(probeDir, "classes").apply { mkdirs() }
            val javac8 = File(java8Bin.parentFile, "javac")
            val compileCmd = if (javac8.isFile) {
                listOf(javac8.absolutePath, "-d", classesDir.absolutePath, probeSrc.absolutePath)
            } else {
                listOf(
                    File(java21Bin.parentFile, "javac").absolutePath,
                    "--release", "8",
                    "-d", classesDir.absolutePath,
                    probeSrc.absolutePath
                )
            }
            val compileProc = ProcessBuilder(compileCmd).redirectErrorStream(true).start()
            val compileOut = compileProc.inputStream.bufferedReader().readText()
            assertEquals(0, compileProc.waitFor(), "javac failed:\n$compileOut")

            val inputFile = File(probeDir, "sample-input.txt").apply { writeText("hello-tracer\n") }
            for ((label, javaBin) in listOf("java8" to java8Bin, "java21" to java21Bin)) {
                val manifestOut = File(probeDir, "task-io-$label.json")
                val runProc = ProcessBuilder(
                    javaBin.absolutePath,
                    "-Xbootclasspath/a:${tracerJarFile.absolutePath}",
                    "-Djava.nio.file.spi.DefaultFileSystemProvider=dev.rewind.gradle.tracer.RewindTaskIoFileSystemProvider",
                    "-Drewind.taskIoManifest=${manifestOut.absolutePath}",
                    "-Drewind.taskIoTaskPath=:probe",
                    "-cp", classesDir.absolutePath,
                    "IoProbe",
                    inputFile.absolutePath
                ).redirectErrorStream(true).start()
                val runOut = runProc.inputStream.bufferedReader().readText()
                assertEquals(0, runProc.waitFor(), "Execution failed on $label:\n$runOut")
                val actualManifest = resolveForkedManifest(probeDir, manifestOut)
                assertTrue(actualManifest.isFile && actualManifest.length() > 0L, "Expected non-empty manifest for $label")
                val parsed = RewindJson.asObject(RewindJson.parse(actualManifest.readText()))
                assertEquals(":probe", RewindJson.asString(parsed["taskPath"]))
                val readFiles = RewindJson.asStringList(parsed["readFiles"])
                val expectedNorm = inputFile.toPath().toAbsolutePath().normalize().toString()
                assertTrue(
                    readFiles.any { it == expectedNorm || File(it).canonicalFile == inputFile.canonicalFile },
                    "Expected $expectedNorm in $label readFiles: $readFiles"
                )
            }
        }
    }

    // -------------------------------------------------------------------------
    // 2. All New JVM/Test Flags & declaredTestInputs Manifest
    // -------------------------------------------------------------------------

    @Test
    fun `all 10 new flags forward via extension DSL and -Prewind properties without duplicates`(@TempDir tempDir: File) {
        val fakeAgent = createStubJar(File(tempDir, "fake-agent.jar"))

        // Case A: rewind { ... } extension DSL
        val dslDir = File(tempDir, "dsl-project").apply { mkdirs() }
        File(dslDir, "settings.gradle.kts").writeText("rootProject.name = \"dsl-flags\"\n")
        File(dslDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }

            rewind {
                agentJar.set(file("${fakeAgent.absolutePath.replace("\\", "\\\\")}"))
                collectionShuffle.set(true)
                checkStaticMutation.set(true)
                detectPortLeaks.set(true)
                detectCheckThenAct.set(true)
                detectFragileAsserts.set(true)
                shuffleClasspath.set(true)
                traceTaskIo.set(true)
                auditConfigIo.set(true)
                workerSeed.set(321L)
                overlapGateSeed.set(654L)
            }

            tasks.register("inspectTestJvmArgs") {
                doLast {
                    val t = tasks.test.get()
                    for (arg in t.allJvmArgs) {
                        println("ALL_JVM_ARG=" + arg)
                    }
                }
            }
            """.trimIndent()
        )

        val dslResult = GradleRunner.create()
            .withProjectDir(dslDir)
            .withPluginClasspath()
            .withArguments("inspectTestJvmArgs", "-Dorg.gradle.daemon=false", "--max-workers=2")
            .build()

        val dslArgs = dslResult.output.lines()
            .filter { it.startsWith("ALL_JVM_ARG=") }
            .map { it.removePrefix("ALL_JVM_ARG=") }

        val expectedProps = mapOf(
            "rewind.collectionShuffle" to "true",
            "rewind.checkStaticMutation" to "true",
            "rewind.detectPortLeaks" to "true",
            "rewind.detectCheckThenAct" to "true",
            "rewind.detectFragileAsserts" to "true",
            "rewind.shuffleClasspath" to "true",
            "rewind.traceTaskIo" to "true",
            "rewind.auditConfigIo" to "true",
            "rewind.workerSeed" to "321",
            "rewind.overlapGateSeed" to "654"
        )
        for ((prop, expectedVal) in expectedProps) {
            val prefix = "-D$prop="
            val matches = dslArgs.filter { it.startsWith(prefix) }
            assertEquals(1, matches.size, "Expected single $prefix via DSL, got $matches in $dslArgs")
            assertEquals("$prefix$expectedVal", matches.single())
        }

        // Case B: -Prewind.* properties + -Prewind.enabled=true (verifying workerSeed is not duplicated)
        val cliDir = File(tempDir, "cli-project").apply { mkdirs() }
        File(cliDir, "settings.gradle.kts").writeText("rootProject.name = \"cli-flags\"\n")
        File(cliDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }

            rewind {
                agentJar.set(file("${fakeAgent.absolutePath.replace("\\", "\\\\")}"))
            }

            tasks.register("inspectTestJvmArgs") {
                doLast {
                    val t = tasks.test.get()
                    for (arg in t.allJvmArgs) {
                        println("ALL_JVM_ARG=" + arg)
                    }
                }
            }
            """.trimIndent()
        )

        val cliResult = GradleRunner.create()
            .withProjectDir(cliDir)
            .withPluginClasspath()
            .withArguments(
                "inspectTestJvmArgs",
                "-Prewind.enabled=true",
                "-Prewind.collectionShuffle=true",
                "-Prewind.checkStaticMutation=true",
                "-Prewind.detectPortLeaks=true",
                "-Prewind.detectCheckThenAct=true",
                "-Prewind.detectFragileAsserts=true",
                "-Prewind.shuffleClasspath=true",
                "-Prewind.traceTaskIo=true",
                "-Prewind.auditConfigIo=true",
                "-Prewind.workerSeed=321",
                "-Prewind.overlapGateSeed=654",
                "-Dorg.gradle.daemon=false",
                "--max-workers=2"
            )
            .build()

        val cliArgs = cliResult.output.lines()
            .filter { it.startsWith("ALL_JVM_ARG=") }
            .map { it.removePrefix("ALL_JVM_ARG=") }

        for ((prop, expectedVal) in expectedProps) {
            val prefix = "-D$prop="
            val matches = cliArgs.filter { it.startsWith(prefix) }
            assertEquals(1, matches.size, "Expected single $prefix via -Prewind.*, got $matches in $cliArgs")
            assertEquals("$prefix$expectedVal", matches.single())
        }
    }

    @Test
    fun `declaredTestInputs manifest is populated before JUnit5 test execution under traceTaskIo and enabled`(@TempDir tempDir: File) {
        val junitJars = resolveJunitJarsFromClasspath()
        val junitLiteral = junitFilesKotlinDslLiteral(junitJars)

        for (mode in listOf("traceTaskIo", "enabled")) {
            val projectDir = File(tempDir, "proj-$mode").apply { mkdirs() }
            val declaredFile = File(projectDir, "testdata/declared.txt").apply {
                parentFile.mkdirs()
                writeText("declared-data\n")
            }
            val undeclaredFile = File(projectDir, "testdata/undeclared.txt").apply {
                parentFile.mkdirs()
                writeText("undeclared-data\n")
            }

            File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"declared-inputs-$mode\"\n")
            File(projectDir, "build.gradle.kts").writeText(
                """
                plugins {
                    java
                    id("dev.rewind.jvm")
                }

                dependencies {
                    testImplementation(files($junitLiteral))
                }

                tasks.test {
                    useJUnitPlatform()
                    inputs.files("testdata/declared.txt")
                }
                """.trimIndent()
            )
            File(projectDir, "src/test/java/sample/InputsManifestTest.java").apply {
                parentFile.mkdirs()
                writeText(
                    """
                    package sample;

                    import org.junit.jupiter.api.Test;
                    import java.nio.file.Files;
                    import java.nio.file.Path;
                    import java.nio.file.Paths;
                    import static org.junit.jupiter.api.Assertions.*;

                    public class InputsManifestTest {
                        @Test
                        void manifestExistsAndMatchesEnv() throws Exception {
                            String propPath = System.getProperty("rewind.declaredTestInputs");
                            String envPath = System.getenv("REWIND_DECLARED_TEST_INPUTS");
                            assertNotNull(propPath, "Expected -Drewind.declaredTestInputs");
                            assertNotNull(envPath, "Expected REWIND_DECLARED_TEST_INPUTS");
                            assertEquals(propPath, envPath);
                            Path p = Paths.get(propPath);
                            assertTrue(Files.isRegularFile(p), "Expected manifest written before test execution: " + p);
                            String body = Files.readString(p);
                            assertTrue(body.contains("declared.txt"), "Missing declared.txt in manifest:\n" + body);
                        }
                    }
                    """.trimIndent()
                )
            }

            val flag = if (mode == "traceTaskIo") "-Prewind.traceTaskIo=true" else "-Prewind.enabled=true"
            val result = GradleRunner.create()
                .withProjectDir(projectDir)
                .withPluginClasspath()
                .withArguments(
                    "test",
                    flag,
                    "-Prewind.failOnHermeticityViolation=false",
                    "-Dorg.gradle.daemon=false",
                    "--max-workers=2"
                )
                .build()

            val manifestFile = File(projectDir, "build/reports/rewind/test-inputs/test.txt")
            assertTrue(manifestFile.isFile, "Expected test-inputs/test.txt for mode=$mode:\n${result.output}")
            val lines = manifestFile.readLines().filter { it.isNotBlank() }

            val expectedDeclared = declaredFile.canonicalFile.toPath().normalize().toString()
            val expectedTestClasses = File(projectDir, "build/classes/java/test").canonicalFile.toPath().normalize().toString()
            val expectedTempDir = File(projectDir, "build/tmp/test").canonicalFile.toPath().normalize().toString()
            val expectedUndeclared = undeclaredFile.canonicalFile.toPath().normalize().toString()

            assertTrue(lines.contains(expectedDeclared), "Expected $expectedDeclared in $lines")
            assertTrue(lines.contains(expectedTestClasses), "Expected testClassesDirs $expectedTestClasses in $lines")
            assertTrue(
                lines.any { it.contains("junit-") || it.endsWith("classes/java/main") },
                "Expected classpath entry in $lines"
            )
            assertTrue(lines.contains(expectedTempDir), "Expected temporaryDir $expectedTempDir in $lines")
            assertTrue(
                lines.any { it.contains("/Contents/Home") || it.contains("jdk") || it.contains("java") },
                "Expected javaHome entry in $lines"
            )
            assertFalse(lines.contains(expectedUndeclared), "Did not expect undeclared file $expectedUndeclared in $lines")
        }
    }

    @Test
    fun `rewind-init fallback without plugin jar forwards new flags and writes declaredTestInputs`(@TempDir tempDir: File) {
        val initScriptText = checkNotNull(
            javaClass.classLoader.getResource("rewind-init.gradle.kts")
        ) { "rewind-init.gradle.kts resource missing" }.readText()
        val initScriptDir = File(tempDir, "isolated-init").apply { mkdirs() }
        val initScriptFile = File(initScriptDir, "rewind-init.gradle.kts").apply {
            writeText(initScriptText)
        }
        val junitJars = resolveJunitJarsFromClasspath()
        val junitLiteral = junitFilesKotlinDslLiteral(junitJars)

        val projectDir = File(tempDir, "fallback-proj").apply { mkdirs() }
        val declaredFile = File(projectDir, "testdata/declared.txt").apply {
            parentFile.mkdirs()
            writeText("fallback-declared\n")
        }
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"init-fallback\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
            }

            dependencies {
                testImplementation(files($junitLiteral))
            }

            tasks.test {
                useJUnitPlatform()
                inputs.files("testdata/declared.txt")
                doFirst {
                    for (arg in allJvmArgs) {
                        println("FALLBACK_ARG=" + arg)
                    }
                }
            }
            """.trimIndent()
        )
        File(projectDir, "src/test/java/sample/FallbackTest.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package sample;

                import org.junit.jupiter.api.Test;
                import java.nio.file.Files;
                import java.nio.file.Paths;
                import static org.junit.jupiter.api.Assertions.*;

                public class FallbackTest {
                    @Test
                    void forwardsFlagsAndManifest() {
                        assertEquals("77", System.getProperty("rewind.workerSeed"));
                        assertEquals("88", System.getProperty("rewind.overlapGateSeed"));
                        assertEquals("true", System.getProperty("rewind.collectionShuffle"));
                        assertEquals("true", System.getProperty("rewind.checkStaticMutation"));
                        assertEquals("true", System.getProperty("rewind.detectPortLeaks"));
                        assertEquals("true", System.getProperty("rewind.detectCheckThenAct"));
                        assertEquals("true", System.getProperty("rewind.detectFragileAsserts"));
                        assertEquals("true", System.getProperty("rewind.shuffleClasspath"));
                        assertEquals("true", System.getProperty("rewind.traceTaskIo"));
                        assertEquals("true", System.getProperty("rewind.auditConfigIo"));
                        String manifest = System.getProperty("rewind.declaredTestInputs");
                        assertNotNull(manifest);
                        assertEquals(manifest, System.getenv("REWIND_DECLARED_TEST_INPUTS"));
                        assertTrue(Files.isRegularFile(Paths.get(manifest)));
                    }
                }
                """.trimIndent()
            )
        }

        val cleanEnv = HashMap(System.getenv()).apply {
            put("REWIND_HOME", File(tempDir, "nonexistent-rewind-home").absolutePath)
            remove("REWIND_PLUGIN_JAR")
        }
        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withEnvironment(cleanEnv)
            .withArguments(
                "-I", initScriptFile.absolutePath,
                "test",
                "-Prewind.traceTaskIo=true",
                "-Prewind.auditConfigIo=true",
                "-Prewind.workerSeed=77",
                "-Prewind.overlapGateSeed=88",
                "-Prewind.collectionShuffle=true",
                "-Prewind.checkStaticMutation=true",
                "-Prewind.detectPortLeaks=true",
                "-Prewind.detectCheckThenAct=true",
                "-Prewind.detectFragileAsserts=true",
                "-Prewind.shuffleClasspath=true",
                "-Dorg.gradle.daemon=false",
                "--max-workers=2"
            )
            .build()

        val manifestFile = File(projectDir, "build/reports/rewind/test-inputs/test.txt")
        assertTrue(manifestFile.isFile, "Expected fallback test-inputs/test.txt:\n${result.output}")
        val expectedDeclared = declaredFile.canonicalFile.toPath().normalize().toString()
        assertTrue(manifestFile.readLines().contains(expectedDeclared), "Expected $expectedDeclared in ${manifestFile.readText()}")
    }

    @Test
    fun `rewindCheck forwards all new CLI flags workerSeed and declaredTestInputs manifest`(@TempDir tempDir: File) {
        val projectDir = File(tempDir, "rewind-check-flags").apply { mkdirs() }
        val fakeAgent = createStubJar(File(projectDir, "fake-agent.jar"))
        val argsFile = File(projectDir, "captured-argv.txt")
        val envFile = File(projectDir, "captured-env.txt")
        val fakeRewindBin = File(projectDir, "fake-rewindjvm.sh").apply {
            writeText(
                """
                #!/usr/bin/env sh
                printf '%s\n' "$@" > "${argsFile.absolutePath}"
                printf '%s\n' "${'$'}REWIND_DECLARED_TEST_INPUTS" > "${envFile.absolutePath}"
                echo '{"status":"pass"}'
                """.trimIndent()
            )
            setExecutable(true)
        }

        val declaredFile = File(projectDir, "testdata/declared.txt").apply {
            parentFile.mkdirs()
            writeText("declared-for-check\n")
        }
        val undeclaredFile = File(projectDir, "testdata/undeclared.txt").apply {
            parentFile.mkdirs()
            writeText("undeclared-for-check\n")
        }
        File(projectDir, "src/test/java/sample/SampleTest.java").apply {
            parentFile.mkdirs()
            writeText("package sample; public class SampleTest { public void ok() {} }\n")
        }
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"check-flags\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }

            rewind {
                agentJar.set(file("${fakeAgent.absolutePath.replace("\\", "\\\\")}"))
                collectionShuffle.set(true)
                checkStaticMutation.set(true)
                detectPortLeaks.set(true)
                detectCheckThenAct.set(true)
                detectFragileAsserts.set(true)
                shuffleClasspath.set(true)
                workerSeed.set(321L)
            }

            tasks.test {
                inputs.files("testdata/declared.txt")
            }
            """.trimIndent()
        )

        GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "rewindCheck",
                "-Prewind.rewindBinary=${fakeRewindBin.absolutePath}",
                "-Dorg.gradle.daemon=false",
                "--max-workers=2"
            )
            .build()

        assertTrue(argsFile.isFile, "Expected fake-rewindjvm.sh to record argv")
        assertTrue(envFile.isFile, "Expected fake-rewindjvm.sh to record env")

        val argv = argsFile.readLines()
        for (expectedCliFlag in listOf(
            "--collection-shuffle",
            "--check-static-mutation",
            "--detect-port-leaks",
            "--detect-check-then-act",
            "--detect-fragile-asserts",
            "--shuffle-classpath"
        )) {
            assertTrue(argv.contains(expectedCliFlag), "Missing $expectedCliFlag in $argv")
        }

        val jvmArgsForwarded = argv.filter { it.startsWith("--jvm-arg=") }.map { it.removePrefix("--jvm-arg=") }
        val expectedManifest = File(projectDir, "build/reports/rewind/test-inputs/test.txt").canonicalFile
        assertTrue(
            jvmArgsForwarded.contains("-Drewind.workerSeed=321"),
            "Missing -Drewind.workerSeed=321 in $jvmArgsForwarded"
        )
        val forwardedManifestArg = jvmArgsForwarded.firstOrNull { it.startsWith("-Drewind.declaredTestInputs=") }
        assertNotNull(forwardedManifestArg, "Missing -Drewind.declaredTestInputs in $jvmArgsForwarded")
        assertEquals(
            expectedManifest,
            File(forwardedManifestArg!!.removePrefix("-Drewind.declaredTestInputs=")).canonicalFile
        )
        assertEquals(expectedManifest, File(envFile.readText().trim()).canonicalFile)

        assertTrue(expectedManifest.isFile, "Expected declaredTestInputs manifest at $expectedManifest")
        val manifestLines = expectedManifest.readLines()
        assertTrue(
            manifestLines.contains(declaredFile.canonicalFile.toPath().normalize().toString()),
            "Expected declared.txt in $manifestLines"
        )
        assertFalse(
            manifestLines.contains(undeclaredFile.canonicalFile.toPath().normalize().toString()),
            "Did not expect undeclared.txt in $manifestLines"
        )
    }

    // -------------------------------------------------------------------------
    // 3. RewindOverlapGateService (-Prewind.overlapGateSeed=N)
    // -------------------------------------------------------------------------

    @Test
    fun `RewindOverlapGateService computeOverlapPlan is deterministic respects precedence and pairs independent tasks`(@TempDir tempDir: File) {
        val root = ProjectBuilder.builder()
            .withProjectDir(File(tempDir, "root").apply { mkdirs() })
            .build()
        val subA = ProjectBuilder.builder()
            .withName("subA")
            .withParent(root)
            .withProjectDir(File(tempDir, "subA").apply { mkdirs() })
            .build()
        val subB = ProjectBuilder.builder()
            .withName("subB")
            .withParent(root)
            .withProjectDir(File(tempDir, "subB").apply { mkdirs() })
            .build()

        val noAction = subA.tasks.register("noAction").get()
        val cleanTask = subA.tasks.register("clean") { doLast { } }.get()
        val rewindTask = subA.tasks.register("rewindCustom") { doLast { } }.get()
        val workA = subA.tasks.register("work") { doLast { } }.get()
        val workB = subB.tasks.register("work") { doLast { } }.get()

        // < 2 actionable tasks -> empty plan
        assertTrue(
            RewindOverlapGateService.computeOverlapPlan(emptyList(), seed = 42L, maxWorkers = 2).groupByTask.isEmpty()
        )
        assertTrue(
            RewindOverlapGateService.computeOverlapPlan(
                listOf(workA, noAction, cleanTask, rewindTask),
                seed = 42L,
                maxWorkers = 2
            ).groupByTask.isEmpty()
        )

        // Independent tasks across subprojects are paired deterministically
        val plan1 = RewindOverlapGateService.computeOverlapPlan(
            listOf(workA, workB),
            seed = 42L,
            maxWorkers = 2
        )
        val plan2 = RewindOverlapGateService.computeOverlapPlan(
            listOf(workA, workB),
            seed = 42L,
            maxWorkers = 2
        )
        assertEquals(plan1, plan2)
        assertEquals(1, plan1.groups.size)
        val groupIdA = plan1.groupByTask[":subA:work"]
        val groupIdB = plan1.groupByTask[":subB:work"]
        assertNotNull(groupIdA)
        assertEquals(groupIdA, groupIdB)
        assertEquals(2, plan1.groupSizeByGroup[groupIdA])

        // Precedence via dependsOn must never be paired
        val depProducer = subA.tasks.register("depProducer") { doLast { } }.get()
        val depConsumer = subB.tasks.register("depConsumer") {
            dependsOn(depProducer)
            doLast { }
        }.get()
        assertTrue(
            RewindOverlapGateService.computeOverlapPlan(
                listOf(depProducer, depConsumer),
                seed = 42L,
                maxWorkers = 2
            ).groupByTask.isEmpty()
        )

        // Precedence via mustRunAfter must never be paired
        val mraFirst = subA.tasks.register("mraFirst") { doLast { } }.get()
        val mraSecond = subB.tasks.register("mraSecond") {
            mustRunAfter(mraFirst)
            doLast { }
        }.get()
        assertTrue(
            RewindOverlapGateService.computeOverlapPlan(
                listOf(mraFirst, mraSecond),
                seed = 42L,
                maxWorkers = 2
            ).groupByTask.isEmpty()
        )
    }

    @Test
    fun `overlapGateSeed synchronizes parallel tasks and never deadlocks with max-workers=1`(@TempDir tempDir: File) {
        val projectDir = File(tempDir, "overlap-gate-proj").apply { mkdirs() }
        File(projectDir, "settings.gradle.kts").writeText(
            """
            rootProject.name = "overlap-gate-test"
            include(":subA", ":subB")
            """.trimIndent()
        )
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                id("dev.rewind.jvm")
            }
            """.trimIndent()
        )
        for (sub in listOf("subA", "subB")) {
            File(projectDir, sub).mkdirs()
            File(projectDir, "$sub/build.gradle.kts").writeText(
                """
                tasks.register("work") {
                    doLast {
                        Thread.sleep(40L)
                        println("DONE_$sub")
                    }
                }
                """.trimIndent()
            )
        }

        val parallelResult = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                ":subA:work", ":subB:work",
                "--parallel",
                "--max-workers=2",
                "-Prewind.overlapGateSeed=42",
                "-Dorg.gradle.daemon=false"
            )
            .build()

        assertTrue(parallelResult.output.contains("DONE_subA"))
        assertTrue(parallelResult.output.contains("DONE_subB"))

        val reportFile = File(projectDir, "build/reports/rewind/overlap-gate.json")
        assertTrue(reportFile.isFile, "Expected overlap-gate.json:\n${parallelResult.output}")
        val report = RewindJson.asObject(RewindJson.parse(reportFile.readText()))
        assertEquals("rewind-overlap-gate/v1", RewindJson.asString(report["schemaVersion"]))
        assertEquals(42L, RewindJson.asLong(report["seed"]))
        val syncGroups = RewindJson.asStringList(report["synchronizedGroups"])
        assertTrue(syncGroups.isNotEmpty(), "Expected non-empty synchronizedGroups: ${reportFile.readText()}")
        val pairs = RewindJson.asArray(report["overlappedTaskPairs"]).map { RewindJson.asObject(it) }
        assertTrue(pairs.isNotEmpty(), "Expected non-empty overlappedTaskPairs: ${reportFile.readText()}")
        assertTrue(
            pairs.any {
                val a = RewindJson.asString(it["taskA"])
                val b = RewindJson.asString(it["taskB"])
                (a == ":subA:work" && b == ":subB:work") || (a == ":subB:work" && b == ":subA:work")
            },
            "Expected (:subA:work, :subB:work) in overlappedTaskPairs: ${reportFile.readText()}"
        )

        // Single-worker execution must complete cleanly with zero deadlock
        val singleWorkerResult = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                ":subA:work", ":subB:work",
                "--max-workers=1",
                "-Prewind.overlapGateSeed=42",
                "--rerun-tasks",
                "-Dorg.gradle.daemon=false"
            )
            .build()
        assertTrue(singleWorkerResult.output.contains("DONE_subA"))
        assertTrue(singleWorkerResult.output.contains("DONE_subB"))
    }

    // -------------------------------------------------------------------------
    // 4. RewindStateMatrixTask (rewindStateMatrix)
    // -------------------------------------------------------------------------

    @Test
    fun `rewindStateMatrix passes on clean reproducible jar and fails on incremental drift`(@TempDir tempDir: File) {
        val (initScriptFile, pluginJar) = prepareInitAndPluginJar(tempDir)

        // Clean reproducible project
        val cleanDir = File(tempDir, "matrix-clean").apply { mkdirs() }
        File(cleanDir, "settings.gradle.kts").writeText("rootProject.name = \"matrix-clean\"\n")
        File(cleanDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
            }

            tasks.named<Jar>("jar") {
                isPreserveFileTimestamps = false
                isReproducibleFileOrder = true
            }
            """.trimIndent()
        )
        File(cleanDir, "src/main/java/demo/Clean.java").apply {
            parentFile.mkdirs()
            writeText("package demo; public class Clean { public static int v() { return 1; } }\n")
        }

        val cleanResult = GradleRunner.create()
            .withProjectDir(cleanDir)
            .withArguments(
                "rewindStateMatrix",
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Prewind.buildTasks=jar",
                "--max-workers=2",
                "-Dorg.gradle.daemon=false"
            )
            .build()

        val cleanReportFile = File(cleanDir, "build/reports/rewind/state-matrix.json")
        assertTrue(cleanReportFile.isFile, "Expected state-matrix.json:\n${cleanResult.output}")
        val cleanReport = RewindJson.asObject(RewindJson.parse(cleanReportFile.readText()))
        assertEquals("rewind-state-matrix/v1", RewindJson.asString(cleanReport["schemaVersion"]))
        assertEquals("clean", RewindJson.asString(cleanReport["status"]), cleanReportFile.readText())
        assertEquals(6, RewindJson.asArray(cleanReport["cells"]).size, cleanReportFile.readText())
        assertEquals(1, RewindJson.asArray(cleanReport["outputVariants"]).size, cleanReportFile.readText())
        val cleanFlips = RewindJson.asArray(cleanReport["axisFlips"]).map { RewindJson.asObject(it) }
        assertTrue(
            cleanFlips.none {
                RewindJson.asBoolean(it["passFailFlipped"]) || RewindJson.asBoolean(it["outputHashFlipped"])
            },
            "Expected no flipped axes on clean project: ${cleanReportFile.readText()}"
        )

        // Drifting project (incremental build appends instead of cleanly recreating output)
        val driftDir = File(tempDir, "matrix-drift").apply { mkdirs() }
        File(driftDir, "settings.gradle.kts").writeText("rootProject.name = \"matrix-drift\"\n")
        File(driftDir, "build.gradle.kts").writeText(
            """
            plugins {
                base
            }

            val drift by tasks.registering {
                val outFile = layout.buildDirectory.file("drift/out.txt")
                outputs.file(outFile)
                outputs.upToDateWhen { false }
                doLast {
                    val f = outFile.get().asFile
                    f.parentFile.mkdirs()
                    val prev = if (f.exists()) f.readText() else ""
                    f.writeText(prev + "line\n")
                }
            }
            """.trimIndent()
        )

        val driftResult = GradleRunner.create()
            .withProjectDir(driftDir)
            .withArguments(
                "rewindStateMatrix",
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Prewind.buildTasks=drift",
                "--max-workers=2",
                "-Dorg.gradle.daemon=false"
            )
            .buildAndFail()

        val driftReportFile = File(driftDir, "build/reports/rewind/state-matrix.json")
        assertTrue(driftReportFile.isFile, "Expected state-matrix.json on drift:\n${driftResult.output}")
        val driftReport = RewindJson.asObject(RewindJson.parse(driftReportFile.readText()))
        assertEquals("rewind-state-matrix/v1", RewindJson.asString(driftReport["schemaVersion"]))
        assertEquals("state_matrix_drift", RewindJson.asString(driftReport["status"]), driftReportFile.readText())
        assertTrue(
            RewindJson.asArray(driftReport["outputVariants"]).size >= 2,
            "Expected >= 2 outputVariants: ${driftReportFile.readText()}"
        )
        val driftFlips = RewindJson.asArray(driftReport["axisFlips"]).map { RewindJson.asObject(it) }
        val cleanVsInc = driftFlips.firstOrNull { RewindJson.asString(it["axis"]) == "clean_vs_incremental" }
        assertNotNull(cleanVsInc, "Missing clean_vs_incremental axis flip: ${driftReportFile.readText()}")
        assertTrue(
            RewindJson.asBoolean(cleanVsInc!!["outputHashFlipped"]),
            "Expected clean_vs_incremental outputHashFlipped=true: ${driftReportFile.readText()}"
        )
    }

    // -------------------------------------------------------------------------
    // 5. RewindCheckIncrementalCleanupTask (rewindCheckIncrementalCleanup)
    // -------------------------------------------------------------------------

    @Test
    fun `rewindCheckIncrementalCleanup detects stale Copy output and passes with Sync`(@TempDir tempDir: File) {
        val (initScriptFile, pluginJar) = prepareInitAndPluginJar(tempDir)

        // Failing incremental InputChanges task that handles ADDED/MODIFIED but forgets REMOVED cleanup
        val copyDir = File(tempDir, "inc-copy").apply { mkdirs() }
        File(copyDir, "settings.gradle.kts").writeText("rootProject.name = \"inc-copy\"\n")
        File(copyDir, "build.gradle.kts").writeText(
            """
            import org.gradle.api.DefaultTask
            import org.gradle.api.file.DirectoryProperty
            import org.gradle.api.file.FileType
            import org.gradle.api.tasks.InputDirectory
            import org.gradle.api.tasks.OutputDirectory
            import org.gradle.api.tasks.TaskAction
            import org.gradle.work.ChangeType
            import org.gradle.work.Incremental
            import org.gradle.work.InputChanges

            plugins {
                base
            }

            abstract class BuggyIncrementalCopyTask : DefaultTask() {
                @get:Incremental
                @get:InputDirectory
                abstract val srcDir: DirectoryProperty

                @get:OutputDirectory
                abstract val outDir: DirectoryProperty

                @TaskAction
                fun copyFiles(inputChanges: InputChanges) {
                    val destRoot = outDir.get().asFile
                    destRoot.mkdirs()
                    inputChanges.getFileChanges(srcDir).forEach { change ->
                        if (change.fileType == FileType.FILE && change.changeType != ChangeType.REMOVED) {
                            change.file.copyTo(java.io.File(destRoot, change.file.name), overwrite = true)
                        }
                    }
                }
            }

            tasks.register<BuggyIncrementalCopyTask>("copyData") {
                srcDir.set(layout.projectDirectory.dir("src/data"))
                outDir.set(layout.buildDirectory.dir("copied"))
            }
            """.trimIndent()
        )
        File(copyDir, "src/data/a.txt").apply { parentFile.mkdirs(); writeText("alpha\n") }
        File(copyDir, "src/data/b.txt").apply { parentFile.mkdirs(); writeText("beta\n") }

        val copyResult = GradleRunner.create()
            .withProjectDir(copyDir)
            .withArguments(
                "rewindCheckIncrementalCleanup",
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Prewind.buildTasks=copyData",
                "-Prewind.inputFile=src/data/a.txt",
                "-Prewind.mutation=delete",
                "--max-workers=2",
                "-Dorg.gradle.daemon=false"
            )
            .buildAndFail()

        val copyReportFile = File(copyDir, "build/reports/rewind/incremental-cleanup.json")
        assertTrue(copyReportFile.isFile, "Expected incremental-cleanup.json:\n${copyResult.output}")
        val copyReport = RewindJson.asObject(RewindJson.parse(copyReportFile.readText()))
        assertEquals("rewind-incremental-cleanup/v1", RewindJson.asString(copyReport["schemaVersion"]))
        assertEquals(
            "missing_incremental_cleanup",
            RewindJson.asString(copyReport["status"]),
            copyReportFile.readText()
        )
        val findings = RewindJson.asArray(copyReport["findings"]).map { RewindJson.asObject(it) }
        assertTrue(
            findings.any {
                RewindJson.asString(it["kind"]) == "missing_incremental_cleanup" &&
                    RewindJson.asBoolean(it["staleInIncremental"]) &&
                    RewindJson.asString(it["artifactPath"])?.contains("a.txt") == true
            },
            "Expected stale a.txt finding in ${copyReportFile.readText()}"
        )

        // Clean Sync project
        val syncDir = File(tempDir, "inc-sync").apply { mkdirs() }
        File(syncDir, "settings.gradle.kts").writeText("rootProject.name = \"inc-sync\"\n")
        File(syncDir, "build.gradle.kts").writeText(
            """
            plugins {
                base
            }

            tasks.register<Sync>("copyData") {
                from("src/data")
                into(layout.buildDirectory.dir("copied"))
            }
            """.trimIndent()
        )
        File(syncDir, "src/data/a.txt").apply { parentFile.mkdirs(); writeText("alpha\n") }
        File(syncDir, "src/data/b.txt").apply { parentFile.mkdirs(); writeText("beta\n") }

        val syncResult = GradleRunner.create()
            .withProjectDir(syncDir)
            .withArguments(
                "rewindCheckIncrementalCleanup",
                "-I", initScriptFile.absolutePath,
                "-Drewind.pluginJar=${pluginJar.absolutePath}",
                "-Prewind.buildTasks=copyData",
                "-Prewind.inputFile=src/data/a.txt",
                "-Prewind.mutation=delete",
                "--max-workers=2",
                "-Dorg.gradle.daemon=false"
            )
            .build()

        val syncReportFile = File(syncDir, "build/reports/rewind/incremental-cleanup.json")
        assertTrue(syncReportFile.isFile, "Expected clean incremental-cleanup.json:\n${syncResult.output}")
        val syncReport = RewindJson.asObject(RewindJson.parse(syncReportFile.readText()))
        assertEquals("rewind-incremental-cleanup/v1", RewindJson.asString(syncReport["schemaVersion"]))
        assertEquals("clean", RewindJson.asString(syncReport["status"]), syncReportFile.readText())
        assertEquals(0, RewindJson.asArray(syncReport["findings"]).size, syncReportFile.readText())
    }

    // -------------------------------------------------------------------------
    // 6. RewindWarmLeakAuditor & -Prewind.auditWarmLeaks=true
    // -------------------------------------------------------------------------

    @Test
    fun `RewindWarmLeakAuditor snapshots diffs and roundtrips JSON accurately`() {
        WarmLeakTestHolder.CACHE.clear()
        WarmLeakTestHolder.counter = 10

        val snap1 = RewindWarmLeakAuditor.snapshotClasses(listOf(WarmLeakTestHolder::class.java))
        assertTrue(snap1.isNotEmpty(), "Expected snapshots for WarmLeakTestHolder fields")
        assertTrue(RewindWarmLeakAuditor.diffSnapshots(snap1, snap1).isEmpty())

        val jsonRoundtrip = RewindWarmLeakAuditor.serializeSnapshotsJson(snap1)
        val restored = RewindWarmLeakAuditor.deserializeSnapshotsJson(jsonRoundtrip)
        assertEquals(snap1, restored)

        WarmLeakTestHolder.CACHE["leakKey"] = "leakVal"
        WarmLeakTestHolder.counter = 99

        val snap2 = RewindWarmLeakAuditor.snapshotClasses(listOf(WarmLeakTestHolder::class.java))
        val findings = RewindWarmLeakAuditor.diffSnapshots(snap1, snap2)
        assertEquals(2, findings.size, "Expected findings for CACHE and counter: $findings")
        assertTrue(findings.all { it.kind == "warm_classloader_static_leak" })
        assertEquals(setOf("CACHE", "counter"), findings.map { it.fieldName }.toSet())
    }

    @Test
    fun `auditWarmLeaks detects buildSrc static mutation across consecutive warm daemon builds`(@TempDir tempDir: File) {
        // Project 1: buildSrc mutates static cache on every configuration
        val leakyDir = File(tempDir, "warm-leaky").apply { mkdirs() }
        val leakyBuildSrc = File(leakyDir, "buildSrc").apply { mkdirs() }
        File(leakyBuildSrc, "build.gradle.kts").writeText("plugins { java }\n")
        File(leakyBuildSrc, "src/main/java/sample/buildsrc/BuildSrcLeakCache.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package sample.buildsrc;

                import java.util.HashMap;
                import java.util.Map;

                public class BuildSrcLeakCache {
                    public static final Map<String, String> STATE = new HashMap<>();
                    public static int invocations = 0;

                    public static void touch() {
                        invocations++;
                        STATE.put("build-" + invocations, "val-" + invocations);
                    }
                }
                """.trimIndent()
            )
        }
        File(leakyDir, "settings.gradle.kts").writeText("rootProject.name = \"warm-leaky\"\n")
        File(leakyDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }

            sample.buildsrc.BuildSrcLeakCache.touch()
            """.trimIndent()
        )
        File(leakyDir, "src/main/java/demo/App.java").apply {
            parentFile.mkdirs()
            writeText("package demo; public class App {}\n")
        }

        try {
            val build1 = GradleRunner.create()
                .withProjectDir(leakyDir)
                .withPluginClasspath()
                .withArguments(
                    "assemble",
                    "-Prewind.auditWarmLeaks=true",
                    "-Prewind.failOnHermeticityViolation=false",
                    "-Dorg.gradle.daemon=true",
                    "-Dorg.gradle.daemon.idletimeout=10000",
                    "--max-workers=2"
                )
                .build()

            val reportFile = File(leakyDir, "build/reports/rewind/warm-leaks.json")
            assertTrue(reportFile.isFile, "Expected warm-leaks.json after build 1:\n${build1.output}")
            val report1 = RewindJson.asObject(RewindJson.parse(reportFile.readText()))
            assertEquals("rewind-warm-leaks/v1", RewindJson.asString(report1["schemaVersion"]))
            assertFalse(RewindJson.asBoolean(report1["sameDaemonPreviousFound"]), reportFile.readText())
            assertEquals(0, RewindJson.asInt(report1["leakCount"]), reportFile.readText())

            val build2 = GradleRunner.create()
                .withProjectDir(leakyDir)
                .withPluginClasspath()
                .withArguments(
                    "assemble",
                    "-Prewind.auditWarmLeaks=true",
                    "-Prewind.failOnHermeticityViolation=true",
                    "-Dorg.gradle.daemon=true",
                    "-Dorg.gradle.daemon.idletimeout=10000",
                    "--max-workers=2"
                )
                .buildAndFail()

            assertTrue(reportFile.isFile, "Expected warm-leaks.json after build 2:\n${build2.output}")
            val report2 = RewindJson.asObject(RewindJson.parse(reportFile.readText()))
            assertTrue(RewindJson.asBoolean(report2["sameDaemonPreviousFound"]), reportFile.readText())
            assertTrue(
                RewindJson.asInt(report2["leakCount"]) >= 1,
                "Expected leakCount >= 1 on warm daemon build 2: ${reportFile.readText()}"
            )
            val findings2 = RewindJson.asArray(report2["findings"]).map { RewindJson.asObject(it) }
            assertTrue(
                findings2.any {
                    RewindJson.asString(it["kind"]) == "warm_classloader_static_leak" &&
                        RewindJson.asString(it["className"]) == "sample.buildsrc.BuildSrcLeakCache"
                },
                "Expected BuildSrcLeakCache finding in ${reportFile.readText()}"
            )

            // Project 2: clean buildSrc produces leakCount=0 on build 2
            val cleanDir = File(tempDir, "warm-clean").apply { mkdirs() }
            val cleanBuildSrc = File(cleanDir, "buildSrc").apply { mkdirs() }
            File(cleanBuildSrc, "build.gradle.kts").writeText("plugins { java }\n")
            File(cleanBuildSrc, "src/main/java/sample/buildsrc/CleanHelper.java").apply {
                parentFile.mkdirs()
                writeText(
                    """
                    package sample.buildsrc;

                    public class CleanHelper {
                        public static final String CONSTANT = "immutable";
                    }
                    """.trimIndent()
                )
            }
            File(cleanDir, "settings.gradle.kts").writeText("rootProject.name = \"warm-clean\"\n")
            File(cleanDir, "build.gradle.kts").writeText(
                """
                plugins {
                    java
                    id("dev.rewind.jvm")
                }

                val label = sample.buildsrc.CleanHelper.CONSTANT
                """.trimIndent()
            )
            File(cleanDir, "src/main/java/demo/App.java").apply {
                parentFile.mkdirs()
                writeText("package demo; public class App {}\n")
            }

            GradleRunner.create()
                .withProjectDir(cleanDir)
                .withPluginClasspath()
                .withArguments(
                    "assemble",
                    "-Prewind.auditWarmLeaks=true",
                    "-Dorg.gradle.daemon=true",
                    "-Dorg.gradle.daemon.idletimeout=10000",
                    "--max-workers=2"
                )
                .build()
            GradleRunner.create()
                .withProjectDir(cleanDir)
                .withPluginClasspath()
                .withArguments(
                    "assemble",
                    "-Prewind.auditWarmLeaks=true",
                    "-Dorg.gradle.daemon=true",
                    "-Dorg.gradle.daemon.idletimeout=10000",
                    "--max-workers=2"
                )
                .build()

            val cleanReportFile = File(cleanDir, "build/reports/rewind/warm-leaks.json")
            assertTrue(cleanReportFile.isFile)
            val cleanReport2 = RewindJson.asObject(RewindJson.parse(cleanReportFile.readText()))
            assertTrue(RewindJson.asBoolean(cleanReport2["sameDaemonPreviousFound"]), cleanReportFile.readText())
            assertEquals(0, RewindJson.asInt(cleanReport2["leakCount"]), cleanReportFile.readText())
        } finally {
            runCatching {
                GradleRunner.create()
                    .withProjectDir(leakyDir)
                    .withArguments("--stop")
                    .build()
            }
        }
    }

    // -------------------------------------------------------------------------
    // 7. Post-Warmup Offline Build Network Trap (-Prewind.offlineTrap=true)
    // -------------------------------------------------------------------------

    @Test
    fun `offlineTrap blocks external HTTP on JavaExec and allows localhost on Test`(@TempDir tempDir: File) {
        val junitJars = resolveJunitJarsFromClasspath()
        val junitLiteral = junitFilesKotlinDslLiteral(junitJars)

        val projectDir = File(tempDir, "offline-trap-proj").apply { mkdirs() }
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"offline-trap-test\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }

            dependencies {
                testImplementation(files($junitLiteral))
            }

            tasks.test {
                useJUnitPlatform()
            }

            tasks.register<JavaExec>("probeExternalHttp") {
                dependsOn(tasks.classes)
                classpath = sourceSets["main"].runtimeClasspath
                mainClass.set("demo.ExternalHttpProbe")
            }
            """.trimIndent()
        )
        File(projectDir, "src/main/java/demo/ExternalHttpProbe.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package demo;

                import java.net.HttpURLConnection;
                import java.net.URL;

                public class ExternalHttpProbe {
                    public static void main(String[] args) throws Exception {
                        HttpURLConnection conn = (HttpURLConnection) new URL("http://192.0.2.1:80/test").openConnection();
                        conn.setConnectTimeout(3000);
                        conn.setReadTimeout(3000);
                        conn.getResponseCode();
                    }
                }
                """.trimIndent()
            )
        }
        File(projectDir, "src/test/java/demo/LocalLoopbackTest.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package demo;

                import org.junit.jupiter.api.Test;
                import java.io.InputStream;
                import java.io.OutputStream;
                import java.net.HttpURLConnection;
                import java.net.InetAddress;
                import java.net.ServerSocket;
                import java.net.Socket;
                import java.net.URL;
                import java.nio.charset.StandardCharsets;
                import static org.junit.jupiter.api.Assertions.*;

                public class LocalLoopbackTest {
                    @Test
                    void offlineTrapForwardsProxyPropertiesAndAllowsLoopback() throws Exception {
                        assertEquals("127.0.0.1", System.getProperty("http.proxyHost"));
                        assertEquals("1", System.getProperty("http.proxyPort"));
                        assertEquals("127.0.0.1", System.getProperty("https.proxyHost"));
                        assertEquals("1", System.getProperty("https.proxyPort"));
                        assertEquals("localhost|127.0.0.1", System.getProperty("http.nonProxyHosts"));
                        assertEquals("true", System.getProperty("rewind.offlineTrap"));

                        try (ServerSocket server = new ServerSocket(0, 1, InetAddress.getByName("127.0.0.1"))) {
                            int port = server.getLocalPort();
                            Thread t = new Thread(() -> {
                                try (Socket client = server.accept()) {
                                    OutputStream out = client.getOutputStream();
                                    out.write("HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".getBytes(StandardCharsets.UTF_8));
                                    out.flush();
                                } catch (Exception ignored) {
                                }
                            });
                            t.setDaemon(true);
                            t.start();

                            HttpURLConnection conn = (HttpURLConnection) new URL("http://127.0.0.1:" + port + "/ping").openConnection();
                            conn.setConnectTimeout(3000);
                            conn.setReadTimeout(3000);
                            assertEquals(200, conn.getResponseCode());
                            try (InputStream in = conn.getInputStream()) {
                                assertEquals("ok", new String(in.readAllBytes(), StandardCharsets.UTF_8));
                            }
                        }
                    }
                }
                """.trimIndent()
            )
        }

        // 1. JavaExec connecting to 192.0.2.1 fails fast with offlineTrap attribution
        val execFail = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "probeExternalHttp",
                "-Prewind.offlineTrap=true",
                "-Dorg.gradle.daemon=false",
                "--max-workers=2"
            )
            .buildAndFail()

        assertTrue(
            execFail.output.contains("ConnectException"),
            "Expected ConnectException in JavaExec output:\n${execFail.output}"
        )
        assertTrue(
            execFail.output.contains("[rewind] offlineTrap attribution:"),
            "Expected [rewind] offlineTrap attribution: log:\n${execFail.output}"
        )

        // 2. JUnit 5 test verifies forwarded proxy props + loopback 127.0.0.1 succeeds
        GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "test",
                "-Prewind.offlineTrap=true",
                "-Dorg.gradle.daemon=false",
                "--max-workers=2"
            )
            .build()
    }

    // -------------------------------------------------------------------------
    // 8. TracingPath.toFile() & clean + traceTaskIo Outside build/
    // -------------------------------------------------------------------------

    @Test
    fun `TracingPath toFile works under DefaultFileSystemProvider in forked JVM`(@TempDir tempDir: File) {
        val loader = RewindPlugin::class.java.classLoader
        val tracerBytes = checkNotNull(
            loader.getResourceAsStream("rewind-io-tracer.jar")
        ) { "Expected rewind-io-tracer.jar resource on plugin classpath" }.use { it.readBytes() }
        val tracerJarFile = File(tempDir, "rewind-io-tracer.jar").apply { writeBytes(tracerBytes) }

        val probeDir = File(tempDir, "tofile-probe").apply { mkdirs() }
        val probeSrc = File(probeDir, "ToFileProbe.java").apply {
            writeText(
                """
                import java.io.File;
                import java.nio.charset.StandardCharsets;
                import java.nio.file.Files;
                import java.nio.file.Path;
                import java.nio.file.Paths;

                public class ToFileProbe {
                    public static void main(String[] args) throws Exception {
                        Path tempFile = Files.createTempFile("rewind-tofile-", ".txt");
                        Files.write(tempFile, "hello".getBytes(StandardCharsets.UTF_8));
                        File f1 = tempFile.toFile();
                        if (!f1.isFile()) {
                            throw new AssertionError("Files.createTempFile().toFile() missing: " + f1);
                        }

                        Path p2 = Paths.get(args[0]);
                        File f2 = p2.toFile();
                        if (!f2.isFile()) {
                            throw new AssertionError("Paths.get().toFile() missing: " + f2);
                        }

                        File f3 = new File(args[0]).toPath().toFile();
                        if (!f3.isFile()) {
                            throw new AssertionError("new File().toPath().toFile() missing: " + f3);
                        }

                        byte[] read = Files.readAllBytes(p2);
                        if (read.length == 0) {
                            throw new AssertionError("Empty input file");
                        }
                        if (!f1.delete()) {
                            throw new AssertionError("Failed to delete temp file: " + f1);
                        }
                    }
                }
                """.trimIndent()
            )
        }
        val classesDir = File(probeDir, "classes").apply { mkdirs() }
        val javaHome = File(System.getProperty("java.home"))
        val javacBin = File(javaHome, "bin/javac")
        val javaBin = File(javaHome, "bin/java")
        assertTrue(javacBin.isFile, "Expected javac at ${javacBin.absolutePath}")
        assertTrue(javaBin.isFile, "Expected java at ${javaBin.absolutePath}")

        val javaMajor = System.getProperty("java.specification.version")
            ?.removePrefix("1.")
            ?.substringBefore('.')
            ?.toIntOrNull() ?: 11
        val compileCmd = if (javaMajor >= 9) {
            listOf(javacBin.absolutePath, "--release", "8", "-d", classesDir.absolutePath, probeSrc.absolutePath)
        } else {
            listOf(javacBin.absolutePath, "-d", classesDir.absolutePath, probeSrc.absolutePath)
        }
        val compileProc = ProcessBuilder(compileCmd).redirectErrorStream(true).start()
        val compileOut = compileProc.inputStream.bufferedReader().readText()
        assertEquals(0, compileProc.waitFor(), "javac failed:\n$compileOut")

        val inputFile = File(probeDir, "sample-input.txt").apply { writeText("tofile-tracer\n") }
        val manifestOut = File(probeDir, "task-io-tofile.json")
        val runProc = ProcessBuilder(
            javaBin.absolutePath,
            "-Xbootclasspath/a:${tracerJarFile.absolutePath}",
            "-Djava.nio.file.spi.DefaultFileSystemProvider=dev.rewind.gradle.tracer.RewindTaskIoFileSystemProvider",
            "-Drewind.taskIoManifest=${manifestOut.absolutePath}",
            "-Drewind.taskIoTaskPath=:toFileProbe",
            "-cp", classesDir.absolutePath,
            "ToFileProbe",
            inputFile.absolutePath
        ).redirectErrorStream(true).start()
        val runOut = runProc.inputStream.bufferedReader().readText()
        assertEquals(0, runProc.waitFor(), "ToFileProbe failed:\n$runOut")
        val actualManifest = resolveForkedManifest(probeDir, manifestOut)
        assertTrue(actualManifest.isFile && actualManifest.length() > 0L, "Expected non-empty manifest")
        val parsed = RewindJson.asObject(RewindJson.parse(actualManifest.readText()))
        assertEquals(":toFileProbe", RewindJson.asString(parsed["taskPath"]))
        val readFiles = RewindJson.asStringList(parsed["readFiles"])
        val expectedNorm = inputFile.toPath().toAbsolutePath().normalize().toString()
        assertTrue(
            readFiles.any { it == expectedNorm || File(it).canonicalFile == inputFile.canonicalFile },
            "Expected $expectedNorm in readFiles: $readFiles"
        )
    }

    private fun resolveForkedManifest(dir: File, requested: File): File {
        if (requested.isFile) return requested
        val prefix = requested.nameWithoutExtension + "-pid"
        return dir.listFiles { f ->
            f.isFile &&
                f.name.startsWith(prefix) &&
                f.name.endsWith(".json") &&
                f.name.removePrefix(prefix).removeSuffix(".json").toLongOrNull() != null
        }.orEmpty().sortedBy { it.name }.singleOrNull() ?: requested
    }

    @Test
    fun `clean test with traceTaskIo materializes rewind-io-tracer jar outside build directory`(@TempDir tempDir: File) {
        val junitJars = resolveJunitJarsFromClasspath()
        val junitLiteral = junitFilesKotlinDslLiteral(junitJars)

        val projectDir = File(tempDir, "clean-trace-io").apply { mkdirs() }
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"clean-trace-io\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }

            dependencies {
                testImplementation(files($junitLiteral))
            }

            tasks.test {
                useJUnitPlatform()
                doFirst {
                    val bootArg = allJvmArgs.firstOrNull { it.startsWith("-Xbootclasspath/a:") && it.endsWith("rewind-io-tracer.jar") }
                        ?: throw GradleException("Missing rewind-io-tracer.jar bootclasspath arg: " + allJvmArgs)
                    println("TRACER_JAR_PATH=" + bootArg.removePrefix("-Xbootclasspath/a:"))
                }
            }
            """.trimIndent()
        )
        val fixtureFile = File(projectDir, "testdata/input.txt").apply {
            parentFile.mkdirs()
            writeText("hello-clean-trace\n")
        }
        File(projectDir, "src/test/java/demo/CleanIoTest.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package demo;

                import org.junit.jupiter.api.Test;
                import java.io.File;
                import java.nio.file.Files;
                import java.nio.file.Paths;
                import static org.junit.jupiter.api.Assertions.assertTrue;

                public class CleanIoTest {
                    @Test
                    void readsFixtureAndUsesToFile() throws Exception {
                        byte[] bytes = Files.readAllBytes(Paths.get("${fixtureFile.absolutePath.replace("\\", "\\\\")}"));
                        assertTrue(bytes.length > 0);
                        File f = Files.createTempFile("clean-io-", ".txt").toFile();
                        assertTrue(f.isFile());
                        f.delete();
                    }
                }
                """.trimIndent()
            )
        }

        val buildDirPath = File(projectDir, "build").canonicalFile.toPath().normalize()
        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "clean",
                "test",
                "-Prewind.traceTaskIo=true",
                "-Dorg.gradle.daemon=false",
                "--max-workers=2"
            )
            .build()

        val tracerLine = result.output.lines().firstOrNull { it.startsWith("TRACER_JAR_PATH=") }
        assertNotNull(tracerLine, "Expected TRACER_JAR_PATH in output:\n${result.output}")
        val tracerFile = File(tracerLine!!.removePrefix("TRACER_JAR_PATH=")).canonicalFile
        assertTrue(tracerFile.isFile, "Expected tracer jar on disk: ${tracerFile.absolutePath}")
        assertFalse(
            tracerFile.toPath().normalize().startsWith(buildDirPath),
            "Tracer jar must not be inside build/: ${tracerFile.absolutePath}"
        )
        assertEquals(
            File(projectDir, ".gradle/rewind/rewind-io-tracer.jar").canonicalFile,
            tracerFile
        )
        assertTrue(
            File(projectDir, "build/reports/rewind/task-io/test.json").isFile,
            "Expected task-io/test.json after clean test"
        )

        // When .gradle/rewind is not writable, fallback to java.io.tmpdir/rewind-jars succeeds cleanly.
        val blockedDir = File(projectDir, ".gradle/rewind")
        blockedDir.deleteRecursively()
        blockedDir.parentFile.mkdirs()
        blockedDir.writeText("not-a-directory")
        val fallbackResult = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "clean",
                "test",
                "-Prewind.traceTaskIo=true",
                "-Dorg.gradle.daemon=false",
                "--max-workers=2"
            )
            .build()
        val fallbackLine = fallbackResult.output.lines().firstOrNull { it.startsWith("TRACER_JAR_PATH=") }
        assertNotNull(fallbackLine, "Expected fallback TRACER_JAR_PATH:\n${fallbackResult.output}")
        val fallbackFile = File(fallbackLine!!.removePrefix("TRACER_JAR_PATH=")).canonicalFile
        assertTrue(fallbackFile.isFile, "Expected fallback tracer jar on disk: ${fallbackFile.absolutePath}")
        assertFalse(
            fallbackFile.toPath().normalize().startsWith(buildDirPath),
            "Fallback tracer jar must not be inside build/: ${fallbackFile.absolutePath}"
        )
    }
}
