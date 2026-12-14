package dev.rewind.diagnose

import org.gradle.testkit.runner.GradleRunner
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNotEquals
import org.junit.jupiter.api.Assertions.assertNotNull
import org.junit.jupiter.api.Assertions.assertNull
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import java.io.File
import java.util.jar.JarEntry
import java.util.jar.JarOutputStream

class RewindDiagnoseExtendedAuditorsTest {

    @Test
    fun `standard java project with all audit flags and configuration cache reports clean with zero false positives`(@TempDir projectDir: File) {
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"all-audits-clean-java\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.diagnose")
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
        File(projectDir, "src/main/java/sample/Calc.java").apply {
            parentFile.mkdirs()
            writeText("package sample; public class Calc { public int add(int a, int b) { return a + b; } }\n")
        }
        File(projectDir, "src/main/resources/app.properties").apply {
            parentFile.mkdirs()
            writeText("mode=prod\n")
        }
        File(projectDir, "src/test/java/sample/CalcTest.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package sample;
                import org.junit.jupiter.api.Test;
                import static org.junit.jupiter.api.Assertions.assertEquals;
                public class CalcTest {
                    @Test
                    void adds() {
                        assertEquals(5, new Calc().add(2, 3));
                    }
                }
                """.trimIndent()
            )
        }

        val hermeticityFile = File(projectDir, "build/reports/rewind/hermeticity-report.json")
        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "classes",
                "testClasses",
                "jar",
                "test",
                "--configuration-cache",
                "-Prewind.auditConfigLeaks=true",
                "-Prewind.auditConfigIo=true",
                "-Prewind.traceTaskIo=true",
                "-Prewind.auditTaskOverlap=true",
                "-Prewind.auditCache=true"
            )
            .build()

        assertTrue(hermeticityFile.isFile, "Expected hermeticity-report.json\n${result.output}")
        val json = parseJsonObject(hermeticityFile.readText())
        assertEquals("clean", json["status"], "Expected clean status on standard java build: $json")

        @Suppress("UNCHECKED_CAST")
        val summary = json["summary"] as Map<String, Any?>
        assertEquals(0L, summary["totalFindings"], "summary=$summary")
        assertEquals(0L, summary["configLeaks"], "configLeaks=${json["configLeaks"]}")
        assertEquals(0L, summary["configIoFindings"], "configIoFindings=${json["configIoFindings"]}")
        assertEquals(0L, summary["undeclaredInputs"], "undeclaredInputs=${json["undeclaredInputs"]}")
        assertEquals(0L, summary["taskOverlaps"], "taskOverlaps=${json["taskOverlaps"]}")

        // Re-run without CC to verify TaskExecutionListener path also yields zero false positives
        assertTrue(hermeticityFile.delete())
        val nonCc = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "jar",
                "test",
                "--rerun-tasks",
                "-Prewind.auditConfigLeaks=true",
                "-Prewind.auditConfigIo=true",
                "-Prewind.traceTaskIo=true",
                "-Prewind.auditTaskOverlap=true"
            )
            .build()
        assertTrue(hermeticityFile.isFile, nonCc.output)
        val nonCcJson = parseJsonObject(hermeticityFile.readText())
        assertEquals("clean", nonCcJson["status"], "Expected clean non-CC status: $nonCcJson")
    }

    @Test
    fun `detects missing_path_sensitivity and over_normalized_path_sensitivity and passes when fixed`(@TempDir projectDir: File) {
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"path-sensitivity-audit\"\n")
        File(projectDir, "inputs/single.txt").apply { parentFile.mkdirs(); writeText("one") }
        File(projectDir, "inputs/multi/a.txt").apply { parentFile.mkdirs(); writeText("a") }
        File(projectDir, "inputs/multi/b.txt").apply { parentFile.mkdirs(); writeText("b") }
        File(projectDir, "inputs/nested/sub/leaf.txt").apply { parentFile.mkdirs(); writeText("leaf") }
        File(projectDir, "inputs/flat/f1.txt").apply { parentFile.mkdirs(); writeText("f1") }
        File(projectDir, "inputs/flat/f2.txt").apply { parentFile.mkdirs(); writeText("f2") }

        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                id("dev.rewind.diagnose")
            }

            @CacheableTask
            abstract class BadCacheableTask : DefaultTask() {
                @get:InputFile
                abstract val missingSensitivityFile: RegularFileProperty

                @get:InputDirectory
                @get:PathSensitive(PathSensitivity.NONE)
                abstract val ignoreDir: DirectoryProperty

                @get:InputFiles
                @get:PathSensitive(PathSensitivity.NONE)
                abstract val ignoreMultiFiles: ConfigurableFileCollection

                @get:InputDirectory
                @get:PathSensitive(PathSensitivity.NAME_ONLY)
                abstract val nestedNameOnlyDir: DirectoryProperty

                @get:OutputFile
                abstract val outFile: RegularFileProperty

                @TaskAction
                fun run() {
                    outFile.get().asFile.apply { parentFile.mkdirs(); writeText("ok") }
                }
            }

            @CacheableTask
            abstract class CleanCacheableTask : DefaultTask() {
                @get:InputFile
                @get:PathSensitive(PathSensitivity.NONE)
                abstract val singleIgnoreFile: RegularFileProperty

                @get:InputDirectory
                @get:PathSensitive(PathSensitivity.NAME_ONLY)
                abstract val flatNameOnlyDir: DirectoryProperty

                @get:InputDirectory
                @get:PathSensitive(PathSensitivity.RELATIVE)
                abstract val nestedRelDir: DirectoryProperty

                @get:OutputFile
                abstract val outFile: RegularFileProperty

                @TaskAction
                fun run() {
                    outFile.get().asFile.apply { parentFile.mkdirs(); writeText("ok") }
                }
            }

            val badTask = tasks.register<BadCacheableTask>("badTask") {
                missingSensitivityFile.set(layout.projectDirectory.file("inputs/single.txt"))
                ignoreDir.set(layout.projectDirectory.dir("inputs/multi"))
                ignoreMultiFiles.from(file("inputs/multi/a.txt"), file("inputs/multi/b.txt"))
                nestedNameOnlyDir.set(layout.projectDirectory.dir("inputs/nested"))
                outFile.set(layout.buildDirectory.file("bad/out.txt"))
            }

            val adHocCacheable = tasks.register("adHocCacheable") {
                outputs.cacheIf { true }
                inputs.file(layout.projectDirectory.file("inputs/single.txt"))
                outputs.file(layout.buildDirectory.file("adhoc/out.txt"))
                doLast {
                    layout.buildDirectory.file("adhoc/out.txt").get().asFile.apply { parentFile.mkdirs(); writeText("ok") }
                }
            }

            val cleanTask = tasks.register<CleanCacheableTask>("cleanTask") {
                singleIgnoreFile.set(layout.projectDirectory.file("inputs/single.txt"))
                flatNameOnlyDir.set(layout.projectDirectory.dir("inputs/flat"))
                nestedRelDir.set(layout.projectDirectory.dir("inputs/nested"))
                outFile.set(layout.buildDirectory.file("clean/out.txt"))
            }

            tasks.register("runBad") {
                dependsOn(badTask, adHocCacheable)
            }

            tasks.register("runClean") {
                dependsOn(cleanTask)
            }
            """.trimIndent()
        )

        val hermeticityFile = File(projectDir, "build/reports/rewind/hermeticity-report.json")
        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("runBad", "-Prewind.auditConfigLeaks=true")
            .buildAndFail()
        assertTrue(hermeticityFile.isFile, result.output)

        val json = parseJsonObject(hermeticityFile.readText())
        @Suppress("UNCHECKED_CAST")
        val leaks = json["configLeaks"] as List<Map<String, Any?>>

        val missingSens = leaks.filter { it["kind"] == "missing_path_sensitivity" }
        assertTrue(
            missingSens.any { it["taskPath"] == ":badTask" && it["propertyKey"] == "missingSensitivityFile" },
            "missingSens=$missingSens"
        )
        assertTrue(
            missingSens.any { it["taskPath"] == ":adHocCacheable" },
            "Expected adHocCacheable missing_path_sensitivity in $missingSens"
        )

        val overNorm = leaks.filter { it["kind"] == "over_normalized_path_sensitivity" }
        val overProps = overNorm.map { "${it["taskPath"]}:${it["propertyKey"]}" }.toSet()
        assertTrue(":badTask:ignoreDir" in overProps, "overNorm=$overNorm")
        assertTrue(":badTask:ignoreMultiFiles" in overProps, "overNorm=$overNorm")
        assertTrue(":badTask:nestedNameOnlyDir" in overProps, "overNorm=$overNorm")

        assertTrue(hermeticityFile.delete())
        val cleanRes = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("runClean", "-Prewind.auditConfigLeaks=true")
            .build()
        assertTrue(hermeticityFile.isFile, cleanRes.output)
        val cleanJson = parseJsonObject(hermeticityFile.readText())
        assertEquals("clean", cleanJson["status"], "Clean task must report clean: $cleanJson")
        @Suppress("UNCHECKED_CAST")
        val cleanLeaks = cleanJson["configLeaks"] as List<Map<String, Any?>>
        assertTrue(
            cleanLeaks.isEmpty(),
            "Clean task must have zero findings, got: $cleanLeaks"
        )
    }

    @Test
    fun `detects misdeclared_compile_classpath and misdeclared_classpath_on_data with zero false positives when fixed`(@TempDir projectDir: File) {
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"classpath-audit\"\n")
        File(projectDir, "data/schema.json").apply { parentFile.mkdirs(); writeText("{}") }
        File(projectDir, "data/pkg.whl").apply { parentFile.mkdirs(); writeText("wheel") }

        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.diagnose")
            }

            abstract class BadCompileCpTask : DefaultTask() {
                @get:CompileClasspath
                abstract val dataCp: ConfigurableFileCollection

                @get:Classpath
                abstract val rawDataCp: ConfigurableFileCollection

                @get:OutputFile
                abstract val outFile: RegularFileProperty

                @TaskAction
                fun run() {
                    outFile.get().asFile.apply { parentFile.mkdirs(); writeText("ok") }
                }
            }

            abstract class CleanDataTask : DefaultTask() {
                @get:InputFile
                @get:PathSensitive(PathSensitivity.RELATIVE)
                abstract val schemaFile: RegularFileProperty

                @get:OutputFile
                abstract val outFile: RegularFileProperty

                @TaskAction
                fun run() {
                    outFile.get().asFile.apply { parentFile.mkdirs(); writeText("ok") }
                }
            }

            val badCpTask = tasks.register<BadCompileCpTask>("badCpTask") {
                dataCp.from(file("data/schema.json"))
                rawDataCp.from(file("data/pkg.whl"))
                outFile.set(layout.buildDirectory.file("badcp/out.txt"))
            }

            val badTestTask = tasks.register<JavaExec>("badExecTask") {
                mainClass.set("Main")
                inputs.files(file("data/schema.json")).withNormalizer(CompileClasspathNormalizer::class.java)
                outputs.file(layout.buildDirectory.file("badexec/out.txt"))
                actions.clear()
                doLast {
                    layout.buildDirectory.file("badexec/out.txt").get().asFile.apply { parentFile.mkdirs(); writeText("ok") }
                }
            }

            val cleanDataTask = tasks.register<CleanDataTask>("cleanDataTask") {
                schemaFile.set(layout.projectDirectory.file("data/schema.json"))
                outFile.set(layout.buildDirectory.file("cleandata/out.txt"))
            }

            tasks.register("runAll") {
                dependsOn(badCpTask, badTestTask, cleanDataTask)
            }
            """.trimIndent()
        )

        val hermeticityFile = File(projectDir, "build/reports/rewind/hermeticity-report.json")
        GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("runAll", "-Prewind.auditConfigLeaks=true")
            .build()

        val json = parseJsonObject(hermeticityFile.readText())
        @Suppress("UNCHECKED_CAST")
        val leaks = json["configLeaks"] as List<Map<String, Any?>>

        val compileCpLeaks = leaks.filter { it["kind"] == "misdeclared_compile_classpath" }
        assertTrue(compileCpLeaks.any { it["taskPath"] == ":badCpTask" && it["propertyKey"] == "dataCp" }, "compileCpLeaks=$compileCpLeaks")
        assertTrue(compileCpLeaks.any { it["taskPath"] == ":badExecTask" }, "compileCpLeaks=$compileCpLeaks")

        val dataCpLeaks = leaks.filter { it["kind"] == "misdeclared_classpath_on_data" }
        assertTrue(dataCpLeaks.any { it["taskPath"] == ":badCpTask" && it["propertyKey"] == "rawDataCp" }, "dataCpLeaks=$dataCpLeaks")

        assertTrue(leaks.none { it["taskPath"] == ":cleanDataTask" }, "cleanDataTask must not be flagged: $leaks")
    }

    @Test
    fun `detects file_declared_as_value_input, untracked_task_property, non_deterministic_input_value, and internal_property_read_by_action`(@TempDir projectDir: File) {
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"task-props-audit\"\n")
        File(projectDir, "data/config.txt").apply { parentFile.mkdirs(); writeText("cfg") }
        File(projectDir, "data/secret.txt").apply { parentFile.mkdirs(); writeText("sec") }

        File(projectDir, "build.gradle.kts").writeText(
            """
            import java.io.File
            import java.io.Serializable
            import org.gradle.api.tasks.options.Option

            plugins {
                id("dev.rewind.diagnose")
            }

            class BadIdentityBean(val x: Int)
            class TransientBean(val name: String, @Transient val secret: String) : Serializable {
                override fun toString(): String = "TransientBean(${'$'}name)"
            }

            abstract class LeakyCustomTask : DefaultTask() {
                @get:Input
                abstract val fileValueProp: Property<File>

                @get:Internal
                abstract val internalExistingFile: RegularFileProperty

                val untrackedValue: String = "untracked"

                @get:OutputFile
                abstract val outFile: RegularFileProperty

                @TaskAction
                fun run() {
                    outFile.get().asFile.apply { parentFile.mkdirs(); writeText("ok") }
                }
            }

            abstract class CleanCustomTask : DefaultTask() {
                @get:InputFile
                @get:PathSensitive(PathSensitivity.RELATIVE)
                abstract val cfgFile: RegularFileProperty

                @get:Input
                @set:Option(option = "flag", description = "flag")
                var optionFlag: String = "default"

                @get:Internal
                val note: String = "not a file"

                @get:OutputFile
                abstract val outFile: RegularFileProperty

                @TaskAction
                fun run() {
                    outFile.get().asFile.apply { parentFile.mkdirs(); writeText("ok") }
                }
            }

            val leaky = tasks.register<LeakyCustomTask>("leakyCustom") {
                fileValueProp.set(file("data/config.txt"))
                internalExistingFile.set(layout.projectDirectory.file("data/secret.txt"))
                inputs.property("relFileStr", "data/config.txt")
                inputs.property("relDirStr", "data/")
                inputs.property("lambdaInput", Runnable { })
                inputs.property("badBean", BadIdentityBean(1))
                inputs.property("transientBean", TransientBean("a", "b"))
                outFile.set(layout.buildDirectory.file("leaky/out.txt"))
            }

            val clean = tasks.register<CleanCustomTask>("cleanCustom") {
                cfgFile.set(layout.projectDirectory.file("data/config.txt"))
                inputs.property("plainList", arrayListOf("a", "b"))
                inputs.property("plainMap", hashMapOf("k" to "v"))
                outFile.set(layout.buildDirectory.file("clean/out.txt"))
            }

            tasks.register("runLeaky") {
                dependsOn(leaky)
            }

            tasks.register("runClean") {
                dependsOn(clean)
            }
            """.trimIndent()
        )

        val hermeticityFile = File(projectDir, "build/reports/rewind/hermeticity-report.json")
        val leakyRes = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("runLeaky", "-Prewind.auditConfigLeaks=true")
            .buildAndFail()

        assertTrue(hermeticityFile.isFile, "Expected hermeticity-report.json after validation/task failure\n${leakyRes.output}")
        val json = parseJsonObject(hermeticityFile.readText())
        @Suppress("UNCHECKED_CAST")
        val leaks = json["configLeaks"] as List<Map<String, Any?>>

        val fileValues = leaks.filter { it["kind"] == "file_declared_as_value_input" }.map { it["propertyKey"] }.toSet()
        assertTrue("fileValueProp" in fileValues, "fileValues=$fileValues")
        assertTrue("relFileStr" in fileValues, "fileValues=$fileValues")
        assertTrue("relDirStr" in fileValues, "fileValues=$fileValues")

        val untracked = leaks.filter { it["kind"] == "untracked_task_property" }
        assertTrue(untracked.any { it["taskPath"] == ":leakyCustom" && it["propertyKey"] == "untrackedValue" }, "untracked=$untracked")

        val internalRead = leaks.filter { it["kind"] == "internal_property_read_by_action" }
        assertTrue(internalRead.any { it["taskPath"] == ":leakyCustom" && it["propertyKey"] == "internalExistingFile" }, "internalRead=$internalRead")

        val nonDet = leaks.filter { it["kind"] == "non_deterministic_input_value" }.map { it["propertyKey"] }.toSet()
        assertTrue("lambdaInput" in nonDet, "nonDet=$nonDet")
        assertTrue("badBean" in nonDet, "nonDet=$nonDet")
        assertTrue("transientBean" in nonDet, "nonDet=$nonDet")

        assertTrue(hermeticityFile.delete())
        GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("runClean", "-Prewind.auditConfigLeaks=true")
            .build()
        val cleanJson = parseJsonObject(hermeticityFile.readText())
        assertEquals("clean", cleanJson["status"], "Clean custom task must report clean: $cleanJson")
        @Suppress("UNCHECKED_CAST")
        val cleanLeaks = cleanJson["configLeaks"] as List<Map<String, Any?>>
        assertTrue(cleanLeaks.isEmpty(), "Clean custom task must not be flagged: $cleanLeaks")
    }

    @Test
    fun `detects broken_provider_task_wiring, ignored_classpath_resource_read, maven_local_repository, and unsynchronized_shared_build_service`(@TempDir projectDir: File) {
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"wiring-and-services-audit\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            import org.gradle.api.services.BuildService
            import org.gradle.api.services.BuildServiceParameters

            plugins {
                java
                id("dev.rewind.diagnose")
            }

            repositories {
                mavenLocal()
                mavenCentral()
            }

            normalization {
                runtimeClasspath {
                    ignore("**/META-INF/services/**")
                    ignore("META-INF/MANIFEST.MF")
                }
            }

            abstract class SharedCounterService : BuildService<BuildServiceParameters.None>

            val unannotatedSvc = gradle.sharedServices.registerIfAbsent("unannotatedSvc", SharedCounterService::class.java) {}
            val unboundedSharedSvc = gradle.sharedServices.registerIfAbsent("unboundedSharedSvc", SharedCounterService::class.java) {}
            val boundedSvc = gradle.sharedServices.registerIfAbsent("boundedSvc", SharedCounterService::class.java) {
                maxParallelUsages.set(1)
            }

            abstract class ServiceTask : DefaultTask() {
                @get:Internal
                abstract val svc: Property<SharedCounterService>
                @get:OutputFile
                abstract val outFile: RegularFileProperty
                @TaskAction
                fun run() {
                    outFile.get().asFile.apply { parentFile.mkdirs(); writeText("ok") }
                }
            }

            // Producer is NOT requested by 'checkTarget', yet consumer reads its build/ output without wiring!
            val lazyProducer = tasks.register("lazyProducer") {
                val out = layout.buildDirectory.file("gen/generated.txt")
                outputs.file(out)
                doLast {
                    out.get().asFile.apply { parentFile.mkdirs(); writeText("gen") }
                }
            }

            val brokenUnrequestedLazy = tasks.register("brokenUnrequestedLazy") {
                if (project.hasProperty("explodeLazy")) error("boom")
                inputs.property("never", provider { error("broken lazy input") })
            }

            val brokenConsumer = tasks.register("brokenConsumer") {
                inputs.file(layout.buildDirectory.file("gen/generated.txt"))
                outputs.file(layout.buildDirectory.file("consumed/res.txt"))
                doLast {
                    layout.buildDirectory.file("consumed/res.txt").get().asFile.apply { parentFile.mkdirs(); writeText("ok") }
                }
            }

            val wiredProducer = tasks.register("wiredProducer") {
                val out = layout.buildDirectory.file("wired/out.txt")
                outputs.file(out)
                doLast { out.get().asFile.apply { parentFile.mkdirs(); writeText("w") } }
            }

            val wiredConsumer = tasks.register("wiredConsumer") {
                inputs.file(wiredProducer.map { it.outputs.files.singleFile })
                outputs.file(layout.buildDirectory.file("wired-out/res.txt"))
                doLast {
                    layout.buildDirectory.file("wired-out/res.txt").get().asFile.apply { parentFile.mkdirs(); writeText("ok") }
                }
            }

            val svcMissingUses = tasks.register<ServiceTask>("svcMissingUses") {
                svc.set(unannotatedSvc)
                outFile.set(layout.buildDirectory.file("svc1/out.txt"))
            }

            val svcSharedA = tasks.register<ServiceTask>("svcSharedA") {
                usesService(unboundedSharedSvc)
                svc.set(unboundedSharedSvc)
                outFile.set(layout.buildDirectory.file("svc2a/out.txt"))
            }
            val svcSharedB = tasks.register<ServiceTask>("svcSharedB") {
                usesService(unboundedSharedSvc)
                svc.set(unboundedSharedSvc)
                outFile.set(layout.buildDirectory.file("svc2b/out.txt"))
            }

            val svcBoundedA = tasks.register<ServiceTask>("svcBoundedA") {
                usesService(boundedSvc)
                svc.set(boundedSvc)
                outFile.set(layout.buildDirectory.file("svc3a/out.txt"))
            }
            val svcBoundedB = tasks.register<ServiceTask>("svcBoundedB") {
                usesService(boundedSvc)
                svc.set(boundedSvc)
                outFile.set(layout.buildDirectory.file("svc3b/out.txt"))
            }

            tasks.register("checkTarget") {
                dependsOn(brokenConsumer, wiredConsumer, svcMissingUses, svcSharedA, svcSharedB, svcBoundedA, svcBoundedB)
            }
            """.trimIndent()
        )
        // Create generated.txt so @InputFile validation passes during execution
        File(projectDir, "build/gen/generated.txt").apply { parentFile.mkdirs(); writeText("pre") }

        val hermeticityFile = File(projectDir, "build/reports/rewind/hermeticity-report.json")
        GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("checkTarget", "-Prewind.auditConfigLeaks=true")
            .build()

        val json = parseJsonObject(hermeticityFile.readText())
        @Suppress("UNCHECKED_CAST")
        val leaks = json["configLeaks"] as List<Map<String, Any?>>

        assertTrue(
            leaks.any {
                it["kind"] == "broken_provider_task_wiring" &&
                    it["taskPath"] == ":brokenConsumer" &&
                    it["matchedKind"] == ":lazyProducer"
            },
            "Expected broken_provider_task_wiring in $leaks"
        )
        assertTrue(
            leaks.none { it["kind"] == "broken_provider_task_wiring" && it["taskPath"] == ":wiredConsumer" },
            "Wired consumer must not be flagged: $leaks"
        )

        val normLeaks = leaks.filter { it["kind"] == "ignored_classpath_resource_read" }
        assertEquals(1, normLeaks.size, "Expected only META-INF/services ignore flagged: $normLeaks")
        assertEquals("**/META-INF/services/**", normLeaks[0]["propertyKey"])

        assertTrue(leaks.any { it["kind"] == "maven_local_repository" }, "Expected maven_local_repository in $leaks")

        val svcLeaks = leaks.filter { it["kind"] == "unsynchronized_shared_build_service" }
        assertTrue(
            svcLeaks.any { it["propertyKey"] == "unannotatedSvc" && it["matchedKind"] == "missing_uses_service" },
            "svcLeaks=$svcLeaks"
        )
        assertTrue(
            svcLeaks.any { it["propertyKey"] == "unboundedSharedSvc" && it["matchedKind"] == "missing_max_parallel_usages" },
            "svcLeaks=$svcLeaks"
        )
        assertTrue(
            svcLeaks.none { it["propertyKey"] == "boundedSvc" },
            "boundedSvc with maxParallelUsages=1 must not be flagged: $svcLeaks"
        )
    }

    @Test
    fun `auditConfigIo detects configuration sysprop reads, extra property leaks, and CC report problems and host inputs`(@TempDir projectDir: File) {
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"config-io-audit\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                id("dev.rewind.diagnose")
            }

            val cfgSysProp = System.getProperty("custom.config.flag")
            ext["leakedWorkspacePath"] = projectDir.absolutePath
            ext["leakedEpoch"] = System.currentTimeMillis().toString()

            tasks.register("noop") {
                doLast {
                    val cc = file("build/reports/configuration-cache/abc123/configuration-cache-report.html")
                    if (cc.isFile) {
                        cc.setLastModified(System.currentTimeMillis())
                    }
                    println("done: " + cfgSysProp)
                }
            }
            """.trimIndent()
        )

        // Plant a simulated Gradle configuration-cache HTML report with problem + host inputs + normal build script input
        val ccHtmlFile = File(projectDir, "build/reports/configuration-cache/abc123/configuration-cache-report.html")
        ccHtmlFile.parentFile.mkdirs()
        ccHtmlFile.writeText(
            """
            <html><body><script>
            // begin-report-data
            {
              "diagnostics": [
                {
                  "problem": "Task `:noop` references Project object at execution time",
                  "severity": "error",
                  "trace": [{"kind": "Task", "location": ":noop"}]
                },
                {
                  "input": "environment variable 'CI_SECRET_TOKEN'",
                  "trace": [{"kind": "Project", "location": "build.gradle.kts"}]
                },
                {
                  "input": "file 'build.gradle.kts'",
                  "trace": [{"kind": "Project", "location": "build.gradle.kts"}]
                }
              ]
            }
            // end-report-data
            </script></body></html>
            """.trimIndent()
        )

        val hermeticityFile = File(projectDir, "build/reports/rewind/hermeticity-report.json")
        GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("noop", "-Prewind.auditConfigIo=true")
            .build()

        val json = parseJsonObject(hermeticityFile.readText())
        assertEquals("violations_found", json["status"], "json=$json")

        @Suppress("UNCHECKED_CAST")
        val configIoFindings = json["configIoFindings"] as List<Map<String, Any?>>
        assertTrue(
            configIoFindings.any { it["kind"] == "config_sysprop_read" && it["propertyKey"] == "custom.config.flag" },
            "configIoFindings=$configIoFindings"
        )
        assertTrue(
            configIoFindings.any { it["kind"] == "config_host_state_leak" && it["propertyKey"] == "ext.leakedWorkspacePath" },
            "configIoFindings=$configIoFindings"
        )
        assertTrue(
            configIoFindings.any { it["kind"] == "config_host_state_leak" && it["propertyKey"] == "ext.leakedEpoch" },
            "configIoFindings=$configIoFindings"
        )
        assertTrue(
            configIoFindings.any { it["kind"] == "cc_report_problem" },
            "configIoFindings=$configIoFindings"
        )
        assertTrue(
            configIoFindings.any { it["kind"] == "cc_report_host_input" && it["matchedKind"] == "environment_variable" },
            "configIoFindings=$configIoFindings"
        )
        assertTrue(
            configIoFindings.none { (it["detail"] as? String).orEmpty().contains("build.gradle.kts") && it["matchedKind"] == "external_file" },
            "Build script file must not be flagged as external_file: $configIoFindings"
        )

        @Suppress("UNCHECKED_CAST")
        val summary = json["summary"] as Map<String, Any?>
        assertEquals(configIoFindings.size.toLong(), summary["configIoFindings"])
        assertTrue((summary["totalFindings"] as Long) >= configIoFindings.size.toLong())
    }

    @Test
    fun `traceTaskIo ingests manifests, detects undeclared inputs, sysprop reads, Exec tools, and single-pass Read-After-Write overlap`(@TempDir projectDir: File) {
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"trace-task-io\"\n")
        File(projectDir, "data/used.txt").apply { parentFile.mkdirs(); writeText("used") }
        File(projectDir, "data/unused.txt").apply { parentFile.mkdirs(); writeText("unused") }
        File(projectDir, "data/undeclared.txt").apply { parentFile.mkdirs(); writeText("undeclared") }
        File(projectDir, "src/main/resources/ignored-cfg.properties").apply { parentFile.mkdirs(); writeText("x=1") }

        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                id("dev.rewind.diagnose")
            }

            normalization {
                runtimeClasspath {
                    ignore("**/ignored-cfg.properties")
                }
            }

            val producer = tasks.register("producerTask") {
                val out = layout.buildDirectory.file("produced/secret.txt")
                outputs.file(out)
                doLast {
                    out.get().asFile.apply { parentFile.mkdirs(); writeText("secret") }
                }
            }

            val consumer = tasks.register("consumerTask") {
                inputs.file(layout.projectDirectory.file("data/used.txt"))
                inputs.file(layout.projectDirectory.file("data/unused.txt"))
                outputs.file(layout.buildDirectory.file("consumed/out.txt"))
                doLast {
                    // Runtime system property reads: custom one (undeclared) + java.version (ignored standard)
                    val custom = System.getProperty("custom.exec.prop", "none")
                    val jv = System.getProperty("java.version")
                    layout.buildDirectory.file("consumed/out.txt").get().asFile.apply {
                        parentFile.mkdirs()
                        writeText("${'$'}custom:${'$'}jv")
                    }
                }
            }

            val badExec = tasks.register<Exec>("badExec") {
                commandLine("/bin/echo", "hi")
                outputs.file(layout.buildDirectory.file("exec1/out.txt"))
            }

            val goodExec = tasks.register<Exec>("goodExec") {
                commandLine("/bin/echo", "hi")
                inputs.property("toolVersion", "1.0")
                outputs.file(layout.buildDirectory.file("exec2/out.txt"))
            }

            tasks.register("runAll") {
                dependsOn(producer, consumer, badExec, goodExec)
            }
            """.trimIndent()
        )

        // Plant worker task-io manifest under build/reports/rewind/task-io/worker.json
        val manifestFile = File(projectDir, "build/reports/rewind/task-io/worker.json")
        manifestFile.parentFile.mkdirs()
        manifestFile.writeText(
            """
            {
              "tasks": [
                {
                  "taskPath": ":consumerTask",
                  "readFiles": [
                    "data/used.txt",
                    "data/undeclared.txt",
                    "build/produced/secret.txt",
                    "src/main/resources/ignored-cfg.properties"
                  ],
                  "readEnv": ["MY_SECRET_ENV", "PATH"]
                }
              ]
            }
            """.trimIndent()
        )

        val hermeticityFile = File(projectDir, "build/reports/rewind/hermeticity-report.json")
        val result = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("runAll", "-Prewind.traceTaskIo=true", "-Prewind.auditConfigLeaks=true")
            .build()

        assertTrue(hermeticityFile.isFile, result.output)
        val json = parseJsonObject(hermeticityFile.readText())
        assertEquals("violations_found", json["status"], "json=$json")

        @Suppress("UNCHECKED_CAST")
        val undeclaredInputs = json["undeclaredInputs"] as List<Map<String, Any?>>

        assertTrue(
            undeclaredInputs.any { it["kind"] == "undeclared_file_input" && it["taskPath"] == ":consumerTask" && it["path"] == "data/undeclared.txt" },
            "undeclaredInputs=$undeclaredInputs"
        )
        assertTrue(
            undeclaredInputs.any { it["kind"] == "unused_declared_input" && it["taskPath"] == ":consumerTask" && it["path"] == "data/unused.txt" },
            "undeclaredInputs=$undeclaredInputs"
        )
        assertTrue(
            undeclaredInputs.any { it["kind"] == "undeclared_env_input" && it["taskPath"] == ":consumerTask" && it["key"] == "MY_SECRET_ENV" },
            "undeclaredInputs=$undeclaredInputs"
        )
        assertTrue(
            undeclaredInputs.none { it["kind"] == "undeclared_env_input" && it["key"] == "PATH" },
            "Standard PATH env var must not be flagged: $undeclaredInputs"
        )
        assertTrue(
            undeclaredInputs.any { it["kind"] == "undeclared_sysprop_input" && it["taskPath"] == ":consumerTask" && it["key"] == "custom.exec.prop" },
            "undeclaredInputs=$undeclaredInputs"
        )
        assertTrue(
            undeclaredInputs.none { it["kind"] == "undeclared_sysprop_input" && it["key"] == "java.version" },
            "Standard java.version must not be flagged: $undeclaredInputs"
        )
        assertTrue(
            undeclaredInputs.any { it["kind"] == "undeclared_executable_input" && it["taskPath"] == ":badExec" },
            "undeclaredInputs=$undeclaredInputs"
        )
        assertTrue(
            undeclaredInputs.none { it["kind"] == "undeclared_executable_input" && it["taskPath"] == ":goodExec" },
            "goodExec with toolVersion property must not be flagged: $undeclaredInputs"
        )

        // Single-pass Read-After-Write overlap caught in taskOverlaps
        @Suppress("UNCHECKED_CAST")
        val overlaps = json["taskOverlaps"] as List<Map<String, Any?>>
        assertTrue(
            overlaps.any {
                it["kind"] == "read_write_unordered_overlap" &&
                    it["producerTask"] == ":producerTask" &&
                    it["consumerTask"] == ":consumerTask"
            },
            "Expected undeclared Read-After-Write overlap in taskOverlaps=$overlaps"
        )

        // Cross-check ignored classpath resource read against observed read
        @Suppress("UNCHECKED_CAST")
        val configLeaks = json["configLeaks"] as List<Map<String, Any?>>
        assertTrue(
            configLeaks.any {
                it["kind"] == "ignored_classpath_resource_read" &&
                    it["propertyKey"] == "**/ignored-cfg.properties" &&
                    it["matchedKind"] == "observed_resource_read"
            },
            "Expected observed ignored_classpath_resource_read in $configLeaks"
        )
    }

    @Test
    fun `crash harvester populates crashDiagnostics on exit 137 with hs_err_pid log and leaves null on normal failure`(@TempDir projectDir: File) {
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"crash-harvester\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                id("dev.rewind.diagnose")
            }
            tasks.register<Exec>("oomKillTask") {
                commandLine("sh", "-c", "exit 137")
            }
            tasks.register("normalFailTask") {
                doLast {
                    throw org.gradle.api.GradleException("normal failure")
                }
            }
            """.trimIndent()
        )

        val hsErrFile = File(projectDir, "hs_err_pid77777.log")
        hsErrFile.writeText(
            """
            # A fatal error has been detected by the Java Runtime Environment:
            #  SIGSEGV (0xb) at pc=0x0000000100000000, pid=77777
            """.trimIndent()
        )

        val reportFile = File(projectDir, "build/reports/rewind/failure-report.json")
        val crashRes = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("oomKillTask")
            .buildAndFail()

        assertTrue(reportFile.isFile, crashRes.output)
        val crashJson = parseJsonObject(reportFile.readText())
        assertEquals("rewind-diagnose/v1", crashJson["schemaVersion"])

        @Suppress("UNCHECKED_CAST")
        val crashDiag = crashJson["crashDiagnostics"] as? Map<String, Any?>
        assertNotNull(crashDiag, "Expected crashDiagnostics on exit 137 failure: $crashJson")
        assertEquals("oom_kill", crashDiag!!["crashKind"])
        assertEquals(137L, crashDiag["exitCode"])
        assertEquals("SIGKILL (OOM/kill -9)", crashDiag["signal"])

        @Suppress("UNCHECKED_CAST")
        val hsErrLogs = crashDiag["hsErrLogs"] as List<String>
        assertTrue(hsErrLogs.any { it.endsWith("hs_err_pid77777.log") }, "hsErrLogs=$hsErrLogs")
        assertTrue((crashDiag["hsErrExcerpt"] as? String).orEmpty().contains("SIGSEGV"))

        // Remove hs_err_pid and verify normal failure leaves crashDiagnostics == null
        assertTrue(hsErrFile.delete())
        val normalRes = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("normalFailTask")
            .buildAndFail()

        assertTrue(reportFile.isFile, normalRes.output)
        val normalJson = parseJsonObject(reportFile.readText())
        assertEquals("rewind-diagnose/v1", normalJson["schemaVersion"])
        assertTrue(normalJson.containsKey("crashDiagnostics"))
        assertNull(normalJson["crashDiagnostics"], "Expected null crashDiagnostics for normal failure: $normalJson")
    }

    @Test
    fun `explainCache records dependencyHashes and diffs changedDependencies across runs`(@TempDir projectDir: File) {
        val repoDir = File(projectDir, "local-repo")
        val artifactDir = File(repoDir, "com/acme/helper/1.0").apply { mkdirs() }
        val jarFile = File(artifactDir, "helper-1.0.jar")
        writeMinimalJar(jarFile, "v1")
        File(artifactDir, "helper-1.0.pom").writeText(
            """
            <project>
              <modelVersion>4.0.0</modelVersion>
              <groupId>com.acme</groupId>
              <artifactId>helper</artifactId>
              <version>1.0</version>
            </project>
            """.trimIndent()
        )

        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"dep-hashes-explain\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.diagnose")
            }
            repositories {
                maven { url = uri("${repoDir.toURI()}") }
            }
            dependencies {
                implementation("com.acme:helper:1.0")
            }
            """.trimIndent()
        )
        File(projectDir, "src/main/java/sample/UseHelper.java").apply {
            parentFile.mkdirs()
            writeText("package sample; public class UseHelper { public String s() { return \"ok\"; } }\n")
        }

        val reportsDir = File(projectDir, "build/reports/rewind")
        val fpFile = File(reportsDir, "cache-fingerprints.json")
        val explainFile = File(reportsDir, "cache-explain.json")

        // Run 1: initial fingerprint
        GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("compileJava", "-Prewind.explainCache=true")
            .build()

        assertTrue(fpFile.isFile)
        val fp1 = parseJsonObject(fpFile.readText())
        @Suppress("UNCHECKED_CAST")
        val depHashes1 = fp1["dependencyHashes"] as Map<String, Any?>
        val hashV1 = depHashes1["com.acme:helper:1.0"] as? String
        assertNotNull(hashV1, "Expected com.acme:helper:1.0 in dependencyHashes=$depHashes1")
        assertTrue(hashV1!!.startsWith("sha256:"))

        // Run 2 (clean, unchanged): changedDependenciesCount == 0
        GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("compileJava", "-Prewind.explainCache=true")
            .build()

        assertTrue(explainFile.isFile)
        val explainClean = parseJsonObject(explainFile.readText())
        assertEquals("clean", explainClean["status"])
        @Suppress("UNCHECKED_CAST")
        val cleanSummary = explainClean["summary"] as Map<String, Any?>
        assertEquals(0L, cleanSummary["changedDependenciesCount"])
        @Suppress("UNCHECKED_CAST")
        assertTrue((explainClean["changedDependencies"] as List<Any?>).isEmpty())

        // Mutate JAR in local Maven repo to simulate changing dependency bytes under same coordinate
        writeMinimalJar(jarFile, "v2-mutated-payload")

        GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("compileJava", "--refresh-dependencies", "-Prewind.explainCache=true")
            .build()

        val explainChanged = parseJsonObject(explainFile.readText())
        @Suppress("UNCHECKED_CAST")
        val changedSummary = explainChanged["summary"] as Map<String, Any?>
        assertEquals(1L, changedSummary["changedDependenciesCount"], "explainChanged=$explainChanged")

        @Suppress("UNCHECKED_CAST")
        val changedDeps = explainChanged["changedDependencies"] as List<Map<String, Any?>>
        assertEquals(1, changedDeps.size)
        assertEquals("com.acme:helper:1.0", changedDeps[0]["coordinate"])
        assertEquals("changed", changedDeps[0]["changeKind"])
        assertEquals(hashV1, changedDeps[0]["previousSha256"])
        assertNotEquals(hashV1, changedDeps[0]["currentSha256"])
    }

    @Test
    fun `hang analyzer detects AB-BA monitor deadlock, ReentrantLock parking cycle, non-cyclic blocks, and live thread dumps`() {
        // 1. AB-BA monitor deadlock (including HotSpot footer that must not corrupt parsed threads)
        val abBaDump = """
            Full thread dump OpenJDK 64-Bit Server VM (17.0.5+8 mixed mode):

            "Thread-B" #22 prio=5 os_prio=0 tid=0x0000000100002000 nid=0x2 waiting for monitor entry [0x000000016b000000]
               java.lang.Thread.State: BLOCKED (on object monitor)
            	at app.DeadlockDemo.stepB(DeadlockDemo.java:24)
            	- waiting to lock <0x0000000700001111> (a java.lang.Object)
            	- locked <0x0000000700002222> (a java.lang.Object)

            "Thread-A" #21 prio=5 os_prio=0 tid=0x0000000100001000 nid=0x1 waiting for monitor entry [0x000000016a000000]
               java.lang.Thread.State: BLOCKED (on object monitor)
            	at app.DeadlockDemo.stepA(DeadlockDemo.java:14)
            	- waiting to lock <0x0000000700002222> (a java.lang.Object)
            	- locked <0x0000000700001111> (a java.lang.Object)

            "Thread-Observer" #23 prio=5 os_prio=0 tid=0x0000000100003000 nid=0x3 waiting for monitor entry [0x000000016c000000]
               java.lang.Thread.State: BLOCKED (on object monitor)
            	at app.DeadlockDemo.observe(DeadlockDemo.java:35)
            	- waiting to lock <0x0000000700001111> (a java.lang.Object)

            Found one Java-level deadlock:
            =============================
            "Thread-B":
              waiting to lock monitor 0x0000000100009000 (object 0x0000000700001111, a java.lang.Object),
              which is held by "Thread-A"
            "Thread-A":
              waiting to lock monitor 0x0000000100008000 (object 0x0000000700002222, a java.lang.Object),
              which is held by "Thread-B"
        """.trimIndent()

        val abBa = RewindDiagnoseHangAnalyzer.analyzeThreadDump(abBaDump)
        assertTrue(abBa.hungOnLockCycle)
        assertEquals(3, abBa.threadCount)
        assertEquals(3, abBa.blockedThreads.size)
        assertEquals(1, abBa.deadlockCycles.size)
        val cycleEdges = abBa.deadlockCycles[0].edges
        assertEquals(listOf("Thread-A", "Thread-B"), cycleEdges.map { it.threadName })
        assertEquals("0x0000000700002222", cycleEdges[0].waitingOnLock)
        assertEquals("java.lang.Object", cycleEdges[0].lockType)
        assertEquals("app.DeadlockDemo.stepA(DeadlockDemo.java:14)", cycleEdges[0].topFrame)
        assertEquals(listOf("0x0000000700001111"), cycleEdges[0].heldLocks)

        val parsedAbBaJson = parseJsonObject(abBa.toJson())
        assertEquals(true, parsedAbBaJson["hungOnLockCycle"])
        assertEquals(3L, parsedAbBaJson["threadCount"])

        // 2. ReentrantLock parking + Locked ownable synchronizers deadlock
        val reentrantDump = """
            "LockWorker-1" #31 prio=5 tid=0x1 nid=0x1 waiting on condition
               java.lang.Thread.State: WAITING (parking)
            	at jdk.internal.misc.Unsafe.park(Native Method)
            	- parking to wait for  <0x00000007aaaa0002> (a java.util.concurrent.locks.ReentrantLock${'$'}NonfairSync)
            	at java.util.concurrent.locks.LockSupport.park(LockSupport.java:211)
            	at app.LockCycle.work1(LockCycle.java:18)

               Locked ownable synchronizers:
            	- <0x00000007aaaa0001> (a java.util.concurrent.locks.ReentrantLock${'$'}NonfairSync)

            "LockWorker-2" #32 prio=5 tid=0x2 nid=0x2 waiting on condition
               java.lang.Thread.State: WAITING (parking)
            	at jdk.internal.misc.Unsafe.park(Native Method)
            	- parking to wait for  <0x00000007aaaa0001> (a java.util.concurrent.locks.ReentrantLock${'$'}NonfairSync)
            	at java.util.concurrent.locks.LockSupport.park(LockSupport.java:211)
            	at app.LockCycle.work2(LockCycle.java:29)

               Locked ownable synchronizers:
            	- <0x00000007aaaa0002> (a java.util.concurrent.locks.ReentrantLock${'$'}NonfairSync)
        """.trimIndent()

        val reentrant = RewindDiagnoseHangAnalyzer.analyzeThreadDump(reentrantDump)
        assertTrue(reentrant.hungOnLockCycle)
        assertEquals(2, reentrant.threadCount)
        assertEquals(2, reentrant.blockedThreads.size)
        assertEquals(1, reentrant.deadlockCycles.size)
        assertEquals(listOf("LockWorker-1", "LockWorker-2"), reentrant.deadlockCycles[0].edges.map { it.threadName })

        // 3. Non-cyclic blocked dump (holder is RUNNABLE, waiters blocked without cycle)
        val nonCyclicDump = """
            "Holder" #41 prio=5 tid=0x11 nid=0x11 runnable
               java.lang.Thread.State: RUNNABLE
            	at app.SlowWork.compute(SlowWork.java:10)
            	- locked <0x00000007bbbb1111> (a java.lang.Object)

            "Waiter-1" #42 prio=5 tid=0x12 nid=0x12 waiting for monitor entry
               java.lang.Thread.State: BLOCKED (on object monitor)
            	at app.SlowWork.read(SlowWork.java:20)
            	- waiting to lock <0x00000007bbbb1111> (a java.lang.Object)

            "Waiter-2" #43 prio=5 tid=0x13 nid=0x13 waiting for monitor entry
               java.lang.Thread.State: BLOCKED (on object monitor)
            	at app.SlowWork.read(SlowWork.java:21)
            	- waiting to lock <0x00000007bbbb1111> (a java.lang.Object)
        """.trimIndent()

        val nonCyclic = RewindDiagnoseHangAnalyzer.analyzeThreadDump(nonCyclicDump)
        assertFalse(nonCyclic.hungOnLockCycle)
        assertEquals(3, nonCyclic.threadCount)
        assertEquals(2, nonCyclic.blockedThreads.size)
        assertTrue(nonCyclic.deadlockCycles.isEmpty())
        assertTrue(nonCyclic.summary.contains("2 blocked thread(s)"))

        // 4. Extract embedded dump from noisy logs + waiting to re-lock in wait()
        val noisyLog = """
            2026-12-10T04:00:00Z [INFO] Build started
            2026-12-10T04:00:01Z [WARN] Still running...
            $abBaDump
            FAILURE: Build failed with an exception.
        """.trimIndent()
        val extracted = RewindDiagnoseHangAnalyzer.extractThreadDumpFromLogs(noisyLog)
        assertNotNull(extracted)
        val extractedAnalysis = RewindDiagnoseHangAnalyzer.analyzeThreadDump(extracted!!)
        assertTrue(extractedAnalysis.hungOnLockCycle)
        assertEquals(1, extractedAnalysis.deadlockCycles.size)

        // 5. Live thread dump capture
        val liveText = RewindDiagnoseHangAnalyzer.formatLiveThreadDumpText()
        assertTrue(liveText.contains("java.lang.Thread.State:"), liveText)
        val liveAnalysis = RewindDiagnoseHangAnalyzer.captureLiveThreadDump()
        assertTrue(liveAnalysis.threadCount > 0)
        assertTrue(liveAnalysis.threads.isNotEmpty())
        assertTrue(liveAnalysis.summary.isNotBlank())
        val liveJson = parseJsonObject(liveAnalysis.toJson())
        assertEquals(liveAnalysis.threadCount.toLong(), liveJson["threadCount"])
    }

    @Test
    fun `failure-report populates hangAnalysis when failure contains timeout or deadlock thread dump`(@TempDir projectDir: File) {
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"hang-analysis-test\"\n")
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                id("dev.rewind.diagnose")
            }
            tasks.register("deadlockDumpFail") {
                doLast {
                    val dump = ${"\"\"\""}
                        Task timed out after 5000ms. Full thread dump Java HotSpot(TM) 64-Bit Server VM:
                        "Worker-A" #10 prio=5 tid=0x1 nid=0x1 waiting for monitor entry
                           java.lang.Thread.State: BLOCKED (on object monitor)
                        ${"\t"}at sample.Hang.a(Hang.java:11)
                        ${"\t"}- waiting to lock <0x0000000711112222> (a java.lang.Object)
                        ${"\t"}- locked <0x0000000733334444> (a java.lang.Object)

                        "Worker-B" #11 prio=5 tid=0x2 nid=0x2 waiting for monitor entry
                           java.lang.Thread.State: BLOCKED (on object monitor)
                        ${"\t"}at sample.Hang.b(Hang.java:22)
                        ${"\t"}- waiting to lock <0x0000000733334444> (a java.lang.Object)
                        ${"\t"}- locked <0x0000000711112222> (a java.lang.Object)
                    ${"\"\"\""}.trimIndent()
                    throw org.gradle.api.GradleException(dump)
                }
            }
            tasks.register("workspaceDumpFail") {
                doLast {
                    throw org.gradle.api.GradleException("normal task failure with workspace threaddump")
                }
            }
            """.trimIndent()
        )

        val reportFile = File(projectDir, "build/reports/rewind/failure-report.json")
        val embeddedRes = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("deadlockDumpFail")
            .buildAndFail()

        assertTrue(reportFile.isFile, embeddedRes.output)
        val embeddedJson = parseJsonObject(reportFile.readText())
        assertEquals("rewind-diagnose/v1", embeddedJson["schemaVersion"])
        @Suppress("UNCHECKED_CAST")
        val hangAnalysis = embeddedJson["hangAnalysis"] as? Map<String, Any?>
        assertNotNull(hangAnalysis, "Expected hangAnalysis for embedded deadlock dump: $embeddedJson")
        assertEquals(true, hangAnalysis!!["hungOnLockCycle"])
        assertEquals(2L, hangAnalysis["threadCount"])
        @Suppress("UNCHECKED_CAST")
        val cycles = hangAnalysis["deadlockCycles"] as List<Map<String, Any?>>
        assertEquals(1, cycles.size)
        @Suppress("UNCHECKED_CAST")
        val edges = cycles[0]["edges"] as List<Map<String, Any?>>
        assertEquals(listOf("Worker-A", "Worker-B"), edges.map { it["threadName"] })

        // Also verify workspace threaddump*.txt pickup
        assertTrue(reportFile.delete())
        File(projectDir, "threaddump-worker.txt").writeText(
            """
            "LockThread-1" #50 prio=5 tid=0x5 nid=0x5 waiting on condition
               java.lang.Thread.State: WAITING (parking)
            	at jdk.internal.misc.Unsafe.park(Native Method)
            	- parking to wait for  <0x0000000799990002> (a java.util.concurrent.locks.ReentrantLock${'$'}NonfairSync)

               Locked ownable synchronizers:
            	- <0x0000000799990001> (a java.util.concurrent.locks.ReentrantLock${'$'}NonfairSync)

            "LockThread-2" #51 prio=5 tid=0x6 nid=0x6 waiting on condition
               java.lang.Thread.State: WAITING (parking)
            	at jdk.internal.misc.Unsafe.park(Native Method)
            	- parking to wait for  <0x0000000799990001> (a java.util.concurrent.locks.ReentrantLock${'$'}NonfairSync)

               Locked ownable synchronizers:
            	- <0x0000000799990002> (a java.util.concurrent.locks.ReentrantLock${'$'}NonfairSync)
            """.trimIndent()
        )
        val workspaceRes = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("workspaceDumpFail")
            .buildAndFail()

        assertTrue(reportFile.isFile, workspaceRes.output)
        val workspaceJson = parseJsonObject(reportFile.readText())
        @Suppress("UNCHECKED_CAST")
        val wsHang = workspaceJson["hangAnalysis"] as? Map<String, Any?>
        assertNotNull(wsHang, "Expected hangAnalysis from workspace threaddump*.txt: $workspaceJson")
        assertEquals(true, wsHang!!["hungOnLockCycle"])
        assertEquals(2L, wsHang["threadCount"])
    }

    private fun writeMinimalJar(target: File, markerContent: String) {
        JarOutputStream(target.outputStream()).use { jar ->
            jar.putNextEntry(JarEntry("com/acme/HelperMarker.txt"))
            jar.write(markerContent.toByteArray())
            jar.closeEntry()
        }
    }

    @Suppress("UNCHECKED_CAST")
    private fun parseJsonObject(text: String): Map<String, Any?> =
        RewindCacheExplainAnalyzer.parseJsonObject(text)
}
