package dev.rewind.diagnose

import org.gradle.testfixtures.ProjectBuilder
import org.gradle.testkit.runner.GradleRunner
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNotNull
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import java.io.File

class RewindDiagnoseCcSoundnessTest {

    @Test
    fun `declaredTaskIoSnapshotRoundTripPreventsFalsePositivesUnderCc`(@TempDir rootDir: File) {
        val declaredFile = File(rootDir, "src/main/resources/app.properties").apply {
            parentFile.mkdirs()
            writeText("env=prod\n")
        }
        val classpathJar = File(rootDir, "libs/dep.jar").apply {
            parentFile.mkdirs()
            writeText("jar")
        }
        val outputFile = File(rootDir, "build/test-results/test/out.xml").apply {
            parentFile.mkdirs()
            writeText("<testsuite/>")
        }
        val tempDir = File(rootDir, "build/tmp/test").apply { mkdirs() }
        val undeclaredFile = File(rootDir, "data/undeclared.txt").apply {
            parentFile.mkdirs()
            writeText("secret")
        }

        val snapshot = RewindDiagnoseTaskIoObserver.TaskDeclaredIoSnapshot(
            taskPath = ":app:test",
            declaredInputFiles = listOf(declaredFile.absolutePath),
            declaredInputLeafFiles = listOf(declaredFile.absolutePath),
            declaredClasspathFiles = listOf(classpathJar.absolutePath),
            declaredOutputFiles = listOf(outputFile.absolutePath),
            declaredInputPropertyKeys = setOf("declaredProp", "env.DECLARED_ENV"),
            temporaryDirPath = tempDir.absolutePath,
            isBuiltinTask = true
        )

        val serialized = snapshot.toJson()
        val parsed = RewindDiagnoseTaskIoObserver.parseDeclaredTaskIoSnapshot(serialized)
        assertNotNull(parsed)
        assertEquals(snapshot, parsed)

        val observed = mapOf(
            ":app:test" to RewindDiagnoseTaskIoObserver.TaskObservedIo(
                readFiles = linkedSetOf(
                    declaredFile.absolutePath,
                    classpathJar.absolutePath,
                    outputFile.absolutePath,
                    File(tempDir, "worker.tmp").absolutePath,
                    undeclaredFile.absolutePath
                ),
                readEnv = linkedSetOf("DECLARED_ENV"),
                readSysProps = linkedSetOf("declaredProp"),
                hasFileTrace = true
            )
        )

        val skippedAuditors = sortedSetOf<String>()
        val findings = RewindDiagnoseService.computeUndeclaredInputs(
            rootDir = rootDir,
            observedByTask = observed,
            auditRecords = emptyList(),
            declaredByTask = mapOf(parsed!!.taskPath to parsed),
            skippedAuditors = skippedAuditors
        )

        assertTrue(skippedAuditors.isEmpty(), "Expected no skippedAuditors when snapshot present: $skippedAuditors")
        assertEquals(1, findings.size, "Expected only undeclared.txt to be flagged: $findings")
        assertEquals("undeclared_file_input", findings[0].kind)
        assertEquals(":app:test", findings[0].taskPath)
        assertEquals("data/undeclared.txt", findings[0].path)

        // Missing declared snapshot (declared == null) must fail closed without false-positive storm
        val missingObserved = mapOf(
            ":isolated:test" to RewindDiagnoseTaskIoObserver.TaskObservedIo(
                readFiles = linkedSetOf(declaredFile.absolutePath, undeclaredFile.absolutePath),
                readEnv = linkedSetOf("SOME_ENV"),
                readSysProps = linkedSetOf("some.prop"),
                hasFileTrace = true
            )
        )
        val missingSkipped = sortedSetOf<String>()
        val missingFindings = RewindDiagnoseService.computeUndeclaredInputs(
            rootDir = rootDir,
            observedByTask = missingObserved,
            auditRecords = emptyList(),
            declaredByTask = emptyMap(),
            skippedAuditors = missingSkipped
        )

        assertTrue(
            missingFindings.isEmpty(),
            "Expected zero false positives when declared == null: $missingFindings"
        )
        assertTrue("traceTaskIo" in missingSkipped, "Expected traceTaskIo in skippedAuditors: $missingSkipped")

        val reportJson = RewindCacheExplainAnalyzer.parseJsonObject(
            RewindDiagnoseService.formatHermeticityReportJson(
                gradleVersion = "8.10",
                javaVersion = "17",
                osName = "Mac OS X",
                osArch = "aarch64",
                buildTasks = listOf("test"),
                taskOverlapJsonObjects = emptyList(),
                auditRecords = emptyList(),
                cacheMissTasks = emptyList(),
                undeclaredInputJsonObjects = missingFindings.map { it.toJson() },
                skippedAuditors = missingSkipped.toList()
            )
        )
        assertEquals("inconclusive", reportJson["status"])
        assertEquals(listOf("traceTaskIo"), reportJson["skippedAuditors"])
    }

    @Test
    fun `stalePidManifestCleanerRemovesOldPidFilesBeforeTaskRuns`(@TempDir projectDir: File) {
        val taskIoDir = File(projectDir, "build/reports/rewind/task-io").apply { mkdirs() }
        val mainManifest = File(taskIoDir, "app_test.json").apply { writeText("{}") }
        val pid1 = File(taskIoDir, "app_test-pid12345.json").apply { writeText("{}") }
        val pid2 = File(taskIoDir, "app_test-pid67890.json").apply { writeText("{}") }
        val siblingMain = File(taskIoDir, "other_test.json").apply { writeText("{}") }
        val siblingPid = File(taskIoDir, "other_test-pid12345.json").apply { writeText("{}") }

        val project = ProjectBuilder.builder().withProjectDir(projectDir).build()
        val dummyTask = project.tasks.register("dummyTask").get()

        RewindDiagnosePlugin.RewindDiagnoseClearTaskIoManifestsAction(mainManifest).execute(dummyTask)

        assertFalse(mainManifest.exists(), "Expected <slug>.json to be deleted")
        assertFalse(pid1.exists(), "Expected <slug>-pid12345.json to be deleted")
        assertFalse(pid2.exists(), "Expected <slug>-pid67890.json to be deleted")
        assertTrue(siblingMain.isFile, "Sibling task manifest must be preserved")
        assertTrue(siblingPid.isFile, "Sibling task pid manifest must be preserved")

        // Also verify timestamp-based stale PID filtering in collectTaskIoManifestsFromDirs
        val stalePid = File(taskIoDir, "unit_test-pid111.json").apply {
            writeText("""{"taskPath":":unitTest","readFiles":["stale-file.txt"]}""")
            setLastModified(90_000L)
        }
        val freshPid = File(taskIoDir, "unit_test-pid222.json").apply {
            writeText("""{"taskPath":":unitTest","readFiles":["fresh-file.txt"]}""")
            setLastModified(100_500L)
        }
        val nonPidManifest = File(taskIoDir, "worker.json").apply {
            writeText("""{"taskPath":":worker","readFiles":["worker-file.txt"]}""")
            setLastModified(90_000L)
        }
        assertTrue(stalePid.isFile && freshPid.isFile && nonPidManifest.isFile)

        val collected = LinkedHashMap<String, RewindDiagnoseTaskIoObserver.TaskObservedIo>()
        RewindDiagnoseService.collectTaskIoManifestsFromDirs(
            manifestDirs = listOf(taskIoDir),
            buildStartTimeMillis = 100_000L,
            target = collected
        )
        val unitReads = collected[":unitTest"]?.readFiles.orEmpty()
        assertFalse("stale-file.txt" in unitReads, "Stale -pid manifest must be ignored: $unitReads")
        assertTrue("fresh-file.txt" in unitReads, "Fresh -pid manifest must be ingested: $unitReads")
        assertTrue(
            "worker-file.txt" in collected[":worker"]?.readFiles.orEmpty(),
            "Non-pid manifest must still be ingested regardless of timestamp"
        )
    }

    @Test
    fun `ccReportIngestionFiltersStaleReportsAndRewindOriginTraces`(@TempDir rootDir: File) {
        val ccDir = File(rootDir, "build/reports/configuration-cache").apply { mkdirs() }

        val staleHtml = File(ccDir, "stale/configuration-cache-report.html").apply {
            parentFile.mkdirs()
            writeText(
                """
                <html><body><script>
                // begin-report-data
                {
                  "diagnostics": [
                    {
                      "problem": "Stale problem from previous build",
                      "severity": "error",
                      "trace": [{"kind": "Task", "location": ":staleTask"}]
                    }
                  ]
                }
                // end-report-data
                </script></body></html>
                """.trimIndent()
            )
            setLastModified(10_000L)
        }

        val freshHtml = File(ccDir, "fresh/configuration-cache-report.html").apply {
            parentFile.mkdirs()
            writeText(
                """
                <html><body><script>
                // begin-report-data
                {
                  "diagnostics": [
                    {
                      "problem": "Self-diagnostic from RewindDiagnosePlugin",
                      "severity": "error",
                      "trace": [{"kind": "Class", "location": "dev.rewind.diagnose.RewindDiagnosePlugin"}]
                    },
                    {
                      "problem": "User task `:app:run` references Project at execution time",
                      "severity": "error",
                      "trace": [{"kind": "Task", "location": ":app:run"}]
                    }
                  ],
                  "problems": [
                    {
                      "problem": "Init script property read",
                      "trace": [{"kind": "InitScript", "location": "/tmp/.rewind/rewind-diagnose-init.gradle.kts"}]
                    }
                  ],
                  "inputs": [
                    {
                      "input": "environment variable 'REWIND_INTERNAL_TOKEN'",
                      "trace": [
                        {"kind": "Task", "location": ":test"},
                        {"kind": "Method", "location": "dev.rewind.gradle.RewindPlugin.apply"}
                      ]
                    },
                    {
                      "input": "environment variable 'MY_APP_API_KEY'",
                      "trace": [{"kind": "Project", "location": "build.gradle.kts"}]
                    }
                  ]
                }
                // end-report-data
                </script></body></html>
                """.trimIndent()
            )
            setLastModified(100_000L)
        }
        assertTrue(staleHtml.isFile && freshHtml.isFile)

        val findings = RewindDiagnoseConfigLeakAnalyzer.inspectConfigurationCacheReports(
            rootDir = rootDir,
            minLastModifiedMs = 50_000L
        )

        assertTrue(
            findings.none { it.detail.contains("Stale problem from previous build") },
            "Stale CC HTML report older than minLastModifiedMs must be skipped: $findings"
        )
        assertTrue(
            findings.none {
                it.detail.contains("RewindDiagnosePlugin") ||
                    it.detail.contains("Init script property read") ||
                    it.detail.contains("REWIND_INTERNAL_TOKEN")
            },
            "Rewind-origin traces must be filtered: $findings"
        )
        assertEquals(2, findings.size, "Expected only the 2 real user findings: $findings")
        assertTrue(
            findings.any { it.kind == "cc_report_problem" && it.detail.contains(":app:run") },
            "Expected user problem finding: $findings"
        )
        assertTrue(
            findings.any { it.kind == "cc_report_host_input" && it.detail.contains("MY_APP_API_KEY") },
            "Expected user host input finding: $findings"
        )
    }

    @Test
    fun `formatHermeticityReportJsonReportsInconclusiveWhenAuditorsSkipped`() {
        val inconclusiveJson = RewindCacheExplainAnalyzer.parseJsonObject(
            RewindDiagnoseService.formatHermeticityReportJson(
                gradleVersion = "8.10",
                javaVersion = "17",
                osName = "Mac OS X",
                osArch = "aarch64",
                buildTasks = listOf("test"),
                taskOverlapJsonObjects = emptyList(),
                auditRecords = emptyList(),
                cacheMissTasks = emptyList(),
                skippedAuditors = listOf("explainCache", "traceTaskIo")
            )
        )
        assertEquals("inconclusive", inconclusiveJson["status"])
        assertEquals(listOf("explainCache", "traceTaskIo"), inconclusiveJson["skippedAuditors"])

        val cleanJson = RewindCacheExplainAnalyzer.parseJsonObject(
            RewindDiagnoseService.formatHermeticityReportJson(
                gradleVersion = "8.10",
                javaVersion = "17",
                osName = "Mac OS X",
                osArch = "aarch64",
                buildTasks = listOf("test"),
                taskOverlapJsonObjects = emptyList(),
                auditRecords = emptyList(),
                cacheMissTasks = emptyList(),
                skippedAuditors = emptyList()
            )
        )
        assertEquals("clean", cleanJson["status"])
        assertFalse(cleanJson.containsKey("skippedAuditors"))

        val violationLeak = RewindDiagnoseConfigLeakAnalyzer.ConfigLeakFinding(
            kind = "maven_local_repository",
            severity = "warning",
            projectPath = ":",
            detail = "mavenLocal() declared",
            remediation = "Remove mavenLocal()"
        ).toJson()
        val violationsJson = RewindCacheExplainAnalyzer.parseJsonObject(
            RewindDiagnoseService.formatHermeticityReportJson(
                gradleVersion = "8.10",
                javaVersion = "17",
                osName = "Mac OS X",
                osArch = "aarch64",
                buildTasks = listOf("test"),
                taskOverlapJsonObjects = emptyList(),
                auditRecords = emptyList(),
                cacheMissTasks = emptyList(),
                configLeakJsonObjects = listOf(violationLeak),
                skippedAuditors = listOf("traceTaskIo")
            )
        )
        assertEquals("violations_found", violationsJson["status"])
        assertEquals(listOf("traceTaskIo"), violationsJson["skippedAuditors"])
    }

    @Test
    fun `configuration cache cold and warm traceTaskIo preserves declared inputs and ignores stale pid manifests`(@TempDir projectDir: File) {
        File(projectDir, "settings.gradle.kts").writeText("rootProject.name = \"cc-trace-soundness\"\n")
        val declaredInput = File(projectDir, "declared.txt").apply { writeText("v1") }
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                id("dev.rewind.diagnose")
            }

            abstract class TraceSimTask : DefaultTask() {
                @get:InputFile
                @get:PathSensitive(PathSensitivity.RELATIVE)
                abstract val inFile: RegularFileProperty

                @get:OutputFile
                abstract val outFile: RegularFileProperty

                @get:Internal
                abstract val manifestFile: RegularFileProperty

                @TaskAction
                fun run() {
                    val text = inFile.get().asFile.readText()
                    outFile.get().asFile.apply {
                        parentFile.mkdirs()
                        writeText(text)
                    }
                    manifestFile.get().asFile.apply {
                        parentFile.mkdirs()
                        writeText("{\"taskPath\": \":simTask\", \"readFiles\": [\"declared.txt\"]}")
                    }
                }
            }

            tasks.register<TraceSimTask>("simTask") {
                inFile.set(layout.projectDirectory.file("declared.txt"))
                outFile.set(layout.buildDirectory.file("sim/out.txt"))
                manifestFile.set(layout.buildDirectory.file("reports/rewind/task-io/simTask.json"))
            }
            """.trimIndent()
        )

        val hermeticityFile = File(projectDir, "build/reports/rewind/hermeticity-report.json")
        val cold = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("simTask", "--configuration-cache", "-Prewind.traceTaskIo=true")
            .build()
        assertTrue(cold.output.contains("Configuration cache entry stored."), cold.output)
        assertTrue(hermeticityFile.isFile, cold.output)
        val coldJson = RewindCacheExplainAnalyzer.parseJsonObject(hermeticityFile.readText())
        assertEquals("clean", coldJson["status"], "Expected clean on CC store: $coldJson")

        // Plant stale -pid manifest from a "previous" run and mutate declared.txt to trigger task execution on CC replay
        assertTrue(hermeticityFile.delete())
        File(projectDir, "build/reports/rewind/task-io/simTask-pid99999.json").apply {
            parentFile.mkdirs()
            writeText("""{"taskPath": ":simTask", "readFiles": ["stale-ghost.txt"]}""")
            setLastModified(System.currentTimeMillis() - 120_000L)
        }
        declaredInput.writeText("v2")

        val warm = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("simTask", "--configuration-cache", "-Prewind.traceTaskIo=true")
            .build()
        assertTrue(warm.output.contains("Reusing configuration cache."), warm.output)
        assertTrue(hermeticityFile.isFile, warm.output)
        val warmJson = RewindCacheExplainAnalyzer.parseJsonObject(hermeticityFile.readText())
        assertEquals("clean", warmJson["status"], "Expected clean on CC replay: $warmJson")

        // Verify explainCache + auditCache under CC marks explainCache as skipped (inconclusive)
        assertTrue(hermeticityFile.delete())
        val explainCc = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "simTask",
                "--configuration-cache",
                "-Prewind.auditCache=true",
                "-Prewind.explainCache=true"
            )
            .build()
        assertTrue(hermeticityFile.isFile, explainCc.output)
        val explainJson = RewindCacheExplainAnalyzer.parseJsonObject(hermeticityFile.readText())
        assertEquals("inconclusive", explainJson["status"], "Expected inconclusive when explainCache skipped under CC: $explainJson")
        assertEquals(listOf("explainCache"), explainJson["skippedAuditors"])
    }
}
