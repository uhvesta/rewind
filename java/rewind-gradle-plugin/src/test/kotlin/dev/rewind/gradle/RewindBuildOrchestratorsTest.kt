package dev.rewind.gradle

import org.gradle.testfixtures.ProjectBuilder
import org.gradle.testkit.runner.GradleRunner
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNotNull
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import java.io.File
import java.util.jar.JarFile

class RewindBuildOrchestratorsTest {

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
                    val (magic, major) = RewindBuildOrchestratorsTestSupport.readClassfileMagicAndMajor(classBytes)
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
            val (magic, major) = RewindBuildOrchestratorsTestSupport.readClassfileMagicAndMajor(bytes)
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
                val actualManifest = RewindBuildOrchestratorsTestSupport.resolveForkedManifest(probeDir, manifestOut)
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
        val fakeAgent = RewindBuildOrchestratorsTestSupport.createStubJar(File(tempDir, "fake-agent.jar"))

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
        val junitJars = RewindBuildOrchestratorsTestSupport.resolveJunitJarsFromClasspath()
        val junitLiteral = RewindBuildOrchestratorsTestSupport.junitFilesKotlinDslLiteral(junitJars)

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
        val junitJars = RewindBuildOrchestratorsTestSupport.resolveJunitJarsFromClasspath()
        val junitLiteral = RewindBuildOrchestratorsTestSupport.junitFilesKotlinDslLiteral(junitJars)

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
        val fakeAgent = RewindBuildOrchestratorsTestSupport.createStubJar(File(projectDir, "fake-agent.jar"))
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
    // 4. TracingPath.toFile() & clean + traceTaskIo Outside build/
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
        val actualManifest = RewindBuildOrchestratorsTestSupport.resolveForkedManifest(probeDir, manifestOut)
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

    @Test
    fun `clean test with traceTaskIo materializes rewind-io-tracer jar outside build directory`(@TempDir tempDir: File) {
        val junitJars = RewindBuildOrchestratorsTestSupport.resolveJunitJarsFromClasspath()
        val junitLiteral = RewindBuildOrchestratorsTestSupport.junitFilesKotlinDslLiteral(junitJars)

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
            File(
                projectDir,
                "build/reports/rewind/task-io/${RewindPlugin.sanitizeTaskPathForFile(":test")}.json"
            ).isFile,
            "Expected injective task-io manifest for :test after clean test"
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
