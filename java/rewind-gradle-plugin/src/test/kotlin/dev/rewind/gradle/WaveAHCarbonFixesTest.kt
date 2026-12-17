package dev.rewind.gradle

import dev.rewind.gradle.tracer.RewindTaskIoFileSystemProvider
import org.gradle.api.tasks.Exec
import org.gradle.testfixtures.ProjectBuilder
import org.gradle.testkit.runner.GradleRunner
import org.gradle.testkit.runner.TaskOutcome
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNull
import org.junit.jupiter.api.Assertions.assertThrows
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import java.io.File
import java.net.URLClassLoader
import java.nio.charset.StandardCharsets
import java.nio.file.FileSystems
import java.nio.file.Files
import java.nio.file.LinkOption
import java.nio.file.NoSuchFileException
import java.nio.file.Path
import java.nio.file.attribute.BasicFileAttributeView
import java.nio.file.attribute.BasicFileAttributes
import java.util.Properties
import javax.tools.ToolProvider

class WaveAHCarbonFixesTest {

    // -------------------------------------------------------------------------
    // AH-GBN-01: RewindTracingProperties.getProperty(key, null) nullable return
    // -------------------------------------------------------------------------

    @Test
    fun `AH-GBN-01 RewindTracingProperties getProperty with null default returns null without NPE from Java and Kotlin`(
        @TempDir tempDir: File
    ) {
        val originalProps = System.getProperties()
        val javaSrc = File(tempDir, "SysPropProbe.java").apply {
            writeText(
                """
                public class SysPropProbe {
                    public static String readMissingWithNullDefault(String key) {
                        return System.getProperty(key, null);
                    }
                    public static String readWithFallback(String key, String fallback) {
                        return System.getProperty(key, fallback);
                    }
                }
                """.trimIndent() + "\n"
            )
        }
        val compiler = ToolProvider.getSystemJavaCompiler()
        assertEquals(0, compiler.run(null, null, null, javaSrc.path))

        val loader = URLClassLoader(arrayOf(tempDir.toURI().toURL()), javaClass.classLoader)
        val probeCls = Class.forName("SysPropProbe", true, loader)
        val readMissing = probeCls.getMethod("readMissingWithNullDefault", String::class.java)
        val readFallback = probeCls.getMethod("readWithFallback", String::class.java, String::class.java)

        val backing = Properties()
        backing.putAll(originalProps)
        backing.setProperty("ah01.present.key", "present-value")
        val wrapper = RewindTracingProperties(backing, recordTaskReads = false, recordConfigReads = true)
        System.setProperties(wrapper)
        try {
            assertNull(wrapper.getProperty("ah01.unknown.kotlin", null))
            assertNull(readMissing.invoke(null, "ah01.unknown.java"))
            assertEquals("fallback-val", readFallback.invoke(null, "ah01.unknown.fallback", "fallback-val"))
            assertEquals("present-value", readMissing.invoke(null, "ah01.present.key"))

            val reads = wrapper.snapshotConfigReads()
            assertTrue("ah01.unknown.kotlin" in reads, reads.toString())
            assertTrue("ah01.unknown.java" in reads, reads.toString())
            assertTrue("ah01.unknown.fallback" in reads, reads.toString())
            assertTrue("ah01.present.key" in reads, reads.toString())
        } finally {
            RewindTracingProperties.restoreIfInstalled(wrapper)
            System.setProperties(originalProps)
        }
    }

    // -------------------------------------------------------------------------
    // AH-GBN-04: Non-executed Exec tasks must not trigger undeclared_executable_input
    // -------------------------------------------------------------------------

    @Test
    fun `AH-GBN-04 non-executed Exec tasks skip collectExecutableInputFindings in live and serialized analyzers`(
        @TempDir tempDir: File
    ) {
        val rootDir = tempDir.canonicalFile.resolve("ah04-unit").apply { mkdirs() }
        val project = ProjectBuilder.builder().withProjectDir(rootDir).build()

        val outcomeNames = listOf("SKIPPED", "UP-TO-DATE", "FROM-CACHE", "NO-SOURCE")
        val tasks = outcomeNames.map { outcome ->
            val taskName = "exec${outcome.replace("-", "")}"
            project.tasks.register(taskName, Exec::class.java).get().apply {
                commandLine("sh", "-c", "true")
            }
        }
        val executedExec = project.tasks.register("execExecuted", Exec::class.java).get().apply {
            commandLine("sh", "-c", "true")
        }
        val allTasks = tasks + executedExec

        val outcomes = buildMap {
            tasks.forEachIndexed { idx, task ->
                put(
                    task.path,
                    RewindHermeticityAuditor.CacheTaskOutcome(task.path, outcomeNames[idx], false, emptyList())
                )
            }
            put(
                executedExec.path,
                RewindHermeticityAuditor.CacheTaskOutcome(executedExec.path, "EXECUTED", false, emptyList())
            )
        }

        val liveFindings = RewindHermeticityAuditor.analyzeUndeclaredInputs(
            tasks = allTasks,
            rootDir = rootDir,
            tracedFiles = emptyMap(),
            tracedEnv = emptyMap(),
            tracedSysProps = emptyMap(),
            taskOutcomes = outcomes
        )
        val liveExecTasks = liveFindings
            .filter { it.kind == "undeclared_executable_input" }
            .map { it.taskPath }
            .toSet()
        assertEquals(setOf(executedExec.path), liveExecTasks, "Only executed Exec task should emit finding: $liveFindings")

        @Suppress("UNCHECKED_CAST")
        val graphProxy = java.lang.reflect.Proxy.newProxyInstance(
            org.gradle.api.execution.TaskExecutionGraph::class.java.classLoader,
            arrayOf(org.gradle.api.execution.TaskExecutionGraph::class.java)
        ) { _, method, _ ->
            when (method.name) {
                "getAllTasks" -> allTasks
                else -> emptySet<org.gradle.api.Task>()
            }
        } as org.gradle.api.execution.TaskExecutionGraph

        val serializedNodes = RewindHermeticityAuditor.parseSerializedTaskGraph(
            RewindHermeticityAuditor.captureSerializedTaskGraph(graphProxy, rootDir)
        )
        val serializedFindings = RewindHermeticityAuditor.analyzeSerializedUndeclaredInputs(
            nodes = serializedNodes,
            rootDir = rootDir,
            tracedFiles = emptyMap(),
            tracedEnv = emptyMap(),
            tracedSysProps = emptyMap(),
            taskOutcomes = outcomes
        )
        val serializedExecTasks = serializedFindings
            .filter { it.kind == "undeclared_executable_input" }
            .map { it.taskPath }
            .toSet()
        assertEquals(setOf(executedExec.path), serializedExecTasks, "Serialized analyzer must match live: $serializedFindings")
    }

    @Test
    fun `AH-GBN-04 GradleRunner build passes with traceTaskIo when Exec tasks are SKIPPED, UP-TO-DATE, FROM-CACHE, or NO-SOURCE`(
        @TempDir tempDir: File
    ) {
        val projectDir = tempDir.canonicalFile.resolve("ah04-e2e").apply { mkdirs() }
        projectDir.resolve("settings.gradle.kts").writeText(
            """
            rootProject.name = "ah04-e2e"
            buildCache {
                local {
                    directory = file("local-cache")
                }
            }
            """.trimIndent() + "\n"
        )
        projectDir.resolve("in.txt").writeText("seed\n")
        projectDir.resolve("build.gradle.kts").writeText(
            """
            plugins {
                id("dev.rewind.jvm")
            }

            val skippedExec by tasks.registering(Exec::class) {
                onlyIf { false }
                commandLine("sh", "-c", "true")
            }

            val noSourceExec by tasks.registering(Exec::class) {
                inputs.files(fileTree("missing-src-dir")).skipWhenEmpty()
                commandLine("sh", "-c", "true")
            }

            val cacheableExec by tasks.registering(Exec::class) {
                val inputFile = layout.projectDirectory.file("in.txt")
                val outFile = layout.buildDirectory.file("exec-out/result.txt")
                inputs.file(inputFile).withPathSensitivity(PathSensitivity.RELATIVE)
                outputs.file(outFile)
                outputs.cacheIf { true }
                commandLine("sh", "-c", "mkdir -p build/exec-out && cp in.txt build/exec-out/result.txt")
            }

            tasks.register("checkAll") {
                dependsOn(skippedExec, noSourceExec, cacheableExec)
            }
            """.trimIndent() + "\n"
        )

        // 1. Warm local build cache for :cacheableExec (without traceTaskIo)
        val warm = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("cacheableExec", "--build-cache", "--no-configuration-cache")
            .build()
        assertEquals(TaskOutcome.SUCCESS, warm.task(":cacheableExec")?.outcome, warm.output)

        // 2. Re-run when :cacheableExec is UP-TO-DATE, :skippedExec is SKIPPED, :noSourceExec is NO-SOURCE
        val upToDateRun = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "checkAll",
                "--build-cache",
                "--no-configuration-cache",
                "-Prewind.traceTaskIo=true",
                "-Prewind.failOnHermeticityViolation=true"
            )
            .build()
        assertEquals(TaskOutcome.SKIPPED, upToDateRun.task(":skippedExec")?.outcome, upToDateRun.output)
        assertEquals(TaskOutcome.NO_SOURCE, upToDateRun.task(":noSourceExec")?.outcome, upToDateRun.output)
        assertEquals(TaskOutcome.UP_TO_DATE, upToDateRun.task(":cacheableExec")?.outcome, upToDateRun.output)

        // 3. Delete build/ so :cacheableExec restores FROM-CACHE under --configuration-cache + traceTaskIo
        assertTrue(projectDir.resolve("build").deleteRecursively())
        val fromCacheStore = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "checkAll",
                "--build-cache",
                "--configuration-cache",
                "-Prewind.traceTaskIo=true",
                "-Prewind.failOnHermeticityViolation=true"
            )
            .build()
        assertEquals(TaskOutcome.FROM_CACHE, fromCacheStore.task(":cacheableExec")?.outcome, fromCacheStore.output)
        assertEquals(TaskOutcome.SKIPPED, fromCacheStore.task(":skippedExec")?.outcome, fromCacheStore.output)
        assertEquals(TaskOutcome.NO_SOURCE, fromCacheStore.task(":noSourceExec")?.outcome, fromCacheStore.output)

        // 4. CC reuse with FROM-CACHE after wiping build/ again
        assertTrue(projectDir.resolve("build").deleteRecursively())
        val fromCacheReuse = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "checkAll",
                "--build-cache",
                "--configuration-cache",
                "-Prewind.traceTaskIo=true",
                "-Prewind.failOnHermeticityViolation=true"
            )
            .build()
        assertTrue(fromCacheReuse.output.contains("Reusing configuration cache."), fromCacheReuse.output)
        assertEquals(TaskOutcome.FROM_CACHE, fromCacheReuse.task(":cacheableExec")?.outcome, fromCacheReuse.output)
    }

    // -------------------------------------------------------------------------
    // AH-GBN-05: CC reuse must establish fresh execution-time report cutoff
    // -------------------------------------------------------------------------

    @Test
    fun `AH-GBN-05 configuration cache reuse ignores CC reports created between store and reuse while ingesting current reports`(
        @TempDir tempDir: File
    ) {
        val projectDir = tempDir.canonicalFile.resolve("ah05-cc-reuse").apply { mkdirs() }
        projectDir.resolve("settings.gradle.kts").writeText("rootProject.name = \"ah05-cc-reuse\"\n")
        val triggerFile = projectDir.resolve("emit-fresh-cc.flag")
        projectDir.resolve("fresh-cc-fixture.html").writeText(
            """
            <html><body><script>
            // begin-report-data
            {
              "diagnostics": [
                {
                  "input": [{"text": "environment variable 'FRESH_CC_REUSE_VAR'"}],
                  "trace": [{"kind": "BuildLogic", "location": "build.gradle.kts"}]
                }
              ]
            }
            // end-report-data
            </script></body></html>
            """.trimIndent() + "\n"
        )
        projectDir.resolve("build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }

            tasks.register("work") {
                val trigger = layout.projectDirectory.file("emit-fresh-cc.flag").asFile
                val fixture = layout.projectDirectory.file("fresh-cc-fixture.html").asFile
                val freshOut = layout.buildDirectory.file("reports/configuration-cache/exec-fresh/configuration-cache-report.html").get().asFile
                doLast {
                    if (trigger.isFile) {
                        freshOut.parentFile.mkdirs()
                        freshOut.writeText(fixture.readText())
                    }
                }
            }
            """.trimIndent() + "\n"
        )

        // 1. CC Store (clean)
        val storeResult = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "work",
                "--configuration-cache",
                "-Prewind.auditConfigIo=true",
                "-Prewind.failOnHermeticityViolation=true"
            )
            .build()
        assertTrue(storeResult.output.contains("Configuration cache entry stored."), storeResult.output)

        // 2. Write an unrelated CC report BETWEEN original CC store and CC reuse
        Thread.sleep(35)
        val betweenReport = projectDir.resolve("build/reports/configuration-cache/unrelated-between/configuration-cache-report.html")
        betweenReport.parentFile.mkdirs()
        betweenReport.writeText(
            """
            <html><body><script>
            // begin-report-data
            {
              "diagnostics": [
                {
                  "input": [{"text": "environment variable 'UNRELATED_BETWEEN_VAR'"}],
                  "trace": [{"kind": "BuildLogic", "location": "build.gradle.kts"}]
                }
              ]
            }
            // end-report-data
            </script></body></html>
            """.trimIndent() + "\n"
        )
        Thread.sleep(35)

        // 3. CC Reuse must ignore the between-invocation CC report and pass cleanly
        val reuseClean = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "work",
                "--configuration-cache",
                "-Prewind.auditConfigIo=true",
                "-Prewind.failOnHermeticityViolation=true"
            )
            .build()
        assertTrue(reuseClean.output.contains("Reusing configuration cache."), reuseClean.output)
        val reportFile = projectDir.resolve("build/reports/rewind/hermeticity-report.json")
        val cleanReport = RewindJson.asObject(RewindJson.parse(reportFile.readText()))
        assertEquals("clean", RewindJson.asString(cleanReport["status"]), reportFile.readText())
        assertTrue(RewindJson.asArray(cleanReport["configIoFindings"]).isEmpty(), reportFile.readText())

        // 4. CC Reuse when a fresh CC report IS created during the current execution still ingests ONLY the fresh one
        // Keep identical -P flags so Gradle reuses the configuration cache entry.
        triggerFile.writeText("1")
        val reuseWithFresh = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "work",
                "--configuration-cache",
                "-Prewind.auditConfigIo=true",
                "-Prewind.failOnHermeticityViolation=true"
            )
            .buildAndFail()
        assertTrue(reuseWithFresh.output.contains("Reusing configuration cache."), reuseWithFresh.output)
        val freshReportObj = RewindJson.asObject(RewindJson.parse(reportFile.readText()))
        val details = RewindJson.asArray(freshReportObj["configIoFindings"])
            .map { RewindJson.asString(RewindJson.asObject(it)["detail"]).orEmpty() }
        assertTrue(details.any { "FRESH_CC_REUSE_VAR" in it }, "Expected current-invocation report ingested: $details")
        assertFalse(details.any { "UNRELATED_BETWEEN_VAR" in it }, "Must not ingest between-run report: $details")

        // 5. Verify CC store itself still catches config-time CC reports created before the first task executes/finishes
        val ccStoreReportDir = tempDir.canonicalFile.resolve("ah05-cc-store-report").apply { mkdirs() }
        ccStoreReportDir.resolve("settings.gradle.kts").writeText("rootProject.name = \"ah05-cc-store-report\"\n")
        ccStoreReportDir.resolve("build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }

            val cfgReport = layout.buildDirectory.file("reports/configuration-cache/cfg-time/configuration-cache-report.html").get().asFile
            cfgReport.parentFile.mkdirs()
            cfgReport.writeText(
                ${'"'}""
                <html><body><script>
                // begin-report-data
                {
                  "diagnostics": [
                    {
                      "input": [{"text": "environment variable 'AH05_CC_STORE_ENV'"}],
                      "trace": [{"kind": "BuildLogic", "location": "build.gradle.kts"}]
                    }
                  ]
                }
                // end-report-data
                </script></body></html>
                ${'"'}"".trimIndent()
            )

            tasks.register("slowWork") {
                doLast {
                    Thread.sleep(60)
                }
            }
            """.trimIndent() + "\n"
        )
        GradleRunner.create()
            .withProjectDir(ccStoreReportDir)
            .withPluginClasspath()
            .withArguments(
                "slowWork",
                "--configuration-cache",
                "-Prewind.auditConfigIo=true",
                "-Prewind.failOnHermeticityViolation=false"
            )
            .build()
        val storeReportText = ccStoreReportDir.resolve("build/reports/rewind/hermeticity-report.json").readText()
        val storeReportObj = RewindJson.asObject(RewindJson.parse(storeReportText))
        val storeDetails = RewindJson.asArray(storeReportObj["configIoFindings"])
            .map { RewindJson.asString(RewindJson.asObject(it)["detail"]).orEmpty() }
        assertTrue(
            storeDetails.any { "AH05_CC_STORE_ENV" in it },
            "CC store must still ingest config-time CC reports even when tasks finish later: $storeDetails\n$storeReportText"
        )
    }

    // -------------------------------------------------------------------------
    // AH-GBN-06: providers.systemProperty(...) must not flag config_time_sysprop_read
    // -------------------------------------------------------------------------

    @Test
    fun `AH-GBN-06 providers systemProperty is not flagged as config_time_sysprop_read while direct reads still are`(
        @TempDir tempDir: File
    ) {
        val cleanDir = tempDir.canonicalFile.resolve("ah06-clean").apply { mkdirs() }
        cleanDir.resolve("settings.gradle.kts").writeText("rootProject.name = \"ah06-clean\"\n")
        cleanDir.resolve("build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }

            val fromProvider = providers.systemProperty("acme.fromProvider").orNull
            val mappedProvider = providers.systemProperty("acme.mappedProvider").map { it.trim() }.orElse("default").get()

            tasks.register("ok") {
                inputs.property("p1", fromProvider ?: "unset")
                inputs.property("p2", mappedProvider)
                doLast {}
            }
            """.trimIndent() + "\n"
        )

        for (ccFlag in listOf("--no-configuration-cache", "--configuration-cache")) {
            val res = GradleRunner.create()
                .withProjectDir(cleanDir)
                .withPluginClasspath()
                .withArguments(
                    "ok",
                    ccFlag,
                    "-Dacme.fromProvider=hello",
                    "-Dacme.mappedProvider= world ",
                    "-Prewind.auditConfigIo=true",
                    "-Prewind.failOnHermeticityViolation=true"
                )
                .build()
            assertEquals(TaskOutcome.SUCCESS, res.task(":ok")?.outcome, res.output)
            val report = RewindJson.asObject(
                RewindJson.parse(cleanDir.resolve("build/reports/rewind/hermeticity-report.json").readText())
            )
            assertEquals("clean", RewindJson.asString(report["status"]), report.toString())
            assertTrue(RewindJson.asArray(report["configIoFindings"]).isEmpty(), report.toString())
        }

        // Mixed build: providers.systemProperty(...) alongside direct System.getProperty(...)
        val mixedDir = tempDir.canonicalFile.resolve("ah06-mixed").apply { mkdirs() }
        mixedDir.resolve("settings.gradle.kts").writeText("rootProject.name = \"ah06-mixed\"\n")
        mixedDir.resolve("build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }

            val safeProp = providers.systemProperty("acme.fromProvider").orNull
            val directProp = System.getProperty("acme.directRead")
            val wrappedDirect = providers.provider { System.getProperty("acme.wrappedDirect") }.orNull

            tasks.register("inspect") {
                inputs.property("safeProp", safeProp ?: "unset")
                inputs.property("directProp", directProp ?: "unset")
                inputs.property("wrappedDirect", wrappedDirect ?: "unset")
                doLast {}
            }
            """.trimIndent() + "\n"
        )

        GradleRunner.create()
            .withProjectDir(mixedDir)
            .withPluginClasspath()
            .withArguments(
                "inspect",
                "--no-configuration-cache",
                "-Dacme.fromProvider=safe",
                "-Dacme.directRead=bad1",
                "-Dacme.wrappedDirect=bad2",
                "-Prewind.auditConfigIo=true",
                "-Prewind.failOnHermeticityViolation=false"
            )
            .build()

        val mixedReport = RewindJson.asObject(
            RewindJson.parse(mixedDir.resolve("build/reports/rewind/hermeticity-report.json").readText())
        )
        val sysPropKeys = RewindJson.asArray(mixedReport["configIoFindings"])
            .map { RewindJson.asObject(it) }
            .filter { RewindJson.asString(it["kind"]) == "config_time_sysprop_read" }
            .mapNotNull { RewindJson.asString(it["propertyKey"]) }
            .toSet()
        assertFalse("acme.fromProvider" in sysPropKeys, "providers.systemProperty must not be flagged: $sysPropKeys")
        assertTrue("acme.directRead" in sysPropKeys, "Direct System.getProperty must be flagged: $sysPropKeys")
        assertTrue("acme.wrappedDirect" in sysPropKeys, "Direct read inside providers.provider must be flagged: $sysPropKeys")
    }

    // -------------------------------------------------------------------------
    // AH-GBN-07 & AH-GBN-08: isSameFile() operands and negative exists/attribute probes
    // -------------------------------------------------------------------------

    @Test
    fun `AH-GBN-07 and AH-GBN-08 provider records isSameFile operands and negative checkAccess or readAttributes probes`(
        @TempDir tempDir: File
    ) {
        val prevManifest = System.getProperty("rewind.taskIoManifest")
        val manifestPath = tempDir.toPath().resolve("ah07-08-manifest.json").toAbsolutePath().normalize().toString()
        System.setProperty("rewind.taskIoManifest", manifestPath)
        RewindTaskIoFileSystemProvider.clearRecordedStateForTesting()
        try {
            val baseProvider = FileSystems.getDefault().provider()
            val provider = RewindTaskIoFileSystemProvider(baseProvider)
            val root = tempDir.toPath().toRealPath()

            val fileA = root.resolve("file-a.txt").also { Files.write(it, "a".toByteArray(StandardCharsets.UTF_8)) }
            val fileB = root.resolve("file-b.txt").also { Files.write(it, "b".toByteArray(StandardCharsets.UTF_8)) }
            val targetC = root.resolve("target-c.txt").also { Files.write(it, "c".toByteArray(StandardCharsets.UTF_8)) }
            val linkC = Files.createSymbolicLink(root.resolve("link-c.txt"), targetC)

            fun norm(p: Path) = p.toAbsolutePath().normalize().toString()

            // 1. Trivially equal paths must NOT record reads
            assertTrue(provider.isSameFile(provider.getPath(fileA.toUri()), provider.getPath(fileA.toUri())))
            assertTrue(provider.isSameFile(provider.getPath(fileA.toUri()), fileA))
            assertTrue(
                RewindTaskIoFileSystemProvider.snapshotRecordedReadsForTesting().isEmpty(),
                "Trivially equal isSameFile operands must not record reads"
            )

            // 2. Distinct operands (including symlink following) record both operands and target
            assertFalse(provider.isSameFile(provider.getPath(fileA.toUri()), provider.getPath(fileB.toUri())))
            assertTrue(provider.isSameFile(provider.getPath(linkC.toUri()), provider.getPath(targetC.toUri())))

            val sameFileReads = RewindTaskIoFileSystemProvider.snapshotRecordedReadsForTesting()
            assertTrue(norm(fileA) in sameFileReads, sameFileReads.toString())
            assertTrue(norm(fileB) in sameFileReads, sameFileReads.toString())
            assertTrue(norm(linkC) in sameFileReads, sameFileReads.toString())
            assertTrue(norm(targetC) in sameFileReads, sameFileReads.toString())

            // 3. Missing operand in isSameFile throws NoSuchFileException and still records both operands
            RewindTaskIoFileSystemProvider.clearRecordedStateForTesting()
            val missingSame = root.resolve("missing-same.txt")
            assertThrows(NoSuchFileException::class.java) {
                provider.isSameFile(provider.getPath(fileA.toUri()), provider.getPath(missingSame.toUri()))
            }
            val missingSameReads = RewindTaskIoFileSystemProvider.snapshotRecordedReadsForTesting()
            assertTrue(norm(fileA) in missingSameReads, missingSameReads.toString())
            assertTrue(norm(missingSame) in missingSameReads, missingSameReads.toString())

            // 4. Negative checkAccess() and readAttributes() probes record missing paths
            RewindTaskIoFileSystemProvider.clearRecordedStateForTesting()
            val missingCheck = root.resolve("missing-check-access.txt")
            val missingAttrFollow = root.resolve("missing-attr-follow.txt")
            val missingAttrNoFollow = root.resolve("missing-attr-nofollow.txt")
            val missingAttrString = root.resolve("missing-attr-string.txt")
            val missingAttrView = root.resolve("missing-attr-view.txt")

            assertThrows(NoSuchFileException::class.java) {
                provider.checkAccess(provider.getPath(missingCheck.toUri()))
            }
            assertThrows(NoSuchFileException::class.java) {
                provider.readAttributes(provider.getPath(missingAttrFollow.toUri()), BasicFileAttributes::class.java)
            }
            assertThrows(NoSuchFileException::class.java) {
                provider.readAttributes(
                    provider.getPath(missingAttrNoFollow.toUri()),
                    BasicFileAttributes::class.java,
                    LinkOption.NOFOLLOW_LINKS
                )
            }
            assertThrows(NoSuchFileException::class.java) {
                provider.readAttributes(provider.getPath(missingAttrString.toUri()), "basic:size")
            }
            val view = provider.getFileAttributeView(
                provider.getPath(missingAttrView.toUri()),
                BasicFileAttributeView::class.java
            )
            assertThrows(NoSuchFileException::class.java) {
                view.readAttributes()
            }

            val negReads = RewindTaskIoFileSystemProvider.snapshotRecordedReadsForTesting()
            assertTrue(norm(missingCheck) in negReads, "Missing checkAccess probe must be recorded: $negReads")
            assertTrue(norm(missingAttrFollow) in negReads, "Missing readAttributes(Class) must be recorded: $negReads")
            assertTrue(norm(missingAttrNoFollow) in negReads, "Missing readAttributes(NOFOLLOW) must be recorded: $negReads")
            assertTrue(norm(missingAttrString) in negReads, "Missing readAttributes(String) must be recorded: $negReads")
            assertTrue(norm(missingAttrView) in negReads, "Missing view.readAttributes() must be recorded: $negReads")
        } finally {
            RewindTaskIoFileSystemProvider.clearRecordedStateForTesting()
            if (prevManifest == null) {
                System.clearProperty("rewind.taskIoManifest")
            } else {
                System.setProperty("rewind.taskIoManifest", prevManifest)
            }
        }
    }

    @Test
    fun `AH-GBN-07 and AH-GBN-08 end-to-end JavaExec flags missing Files exists probes and Files isSameFile operands`(
        @TempDir tempDir: File
    ) {
        val projectDir = tempDir.canonicalFile.resolve("ah07-08-e2e").apply { mkdirs() }
        projectDir.resolve("settings.gradle.kts").writeText("rootProject.name = \"ah07-08-e2e\"\n")
        val sameA = projectDir.resolve("secret-same-a.txt").apply { writeText("same\n") }
        val sameB = projectDir.resolve("secret-same-b.txt").apply { writeText("same\n") }
        val missingExists = projectDir.resolve("missing-exists.txt")
        val missingIsRegular = projectDir.resolve("missing-regular.txt")

        projectDir.resolve("src/main/java/demo/ProbeApp.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package demo;
                import java.nio.file.Files;
                import java.nio.file.LinkOption;
                import java.nio.file.Paths;
                public class ProbeApp {
                    public static void main(String[] args) throws Exception {
                        Files.isSameFile(Paths.get(args[0]), Paths.get(args[1]));
                        if (Files.exists(Paths.get(args[2]))) {
                            throw new AssertionError("missing-exists should not exist");
                        }
                        if (Files.isRegularFile(Paths.get(args[3]), LinkOption.NOFOLLOW_LINKS)) {
                            throw new AssertionError("missing-regular should not exist");
                        }
                    }
                }
                """.trimIndent() + "\n"
            )
        }
        projectDir.resolve("build.gradle.kts").writeText(
            """
            plugins {
                java
                id("dev.rewind.jvm")
            }

            tasks.register<JavaExec>("probeIo") {
                dependsOn("classes")
                classpath = sourceSets["main"].runtimeClasspath
                mainClass.set("demo.ProbeApp")
                args(
                    "${sameA.invariantSeparatorsPath}",
                    "${sameB.invariantSeparatorsPath}",
                    "${missingExists.invariantSeparatorsPath}",
                    "${missingIsRegular.invariantSeparatorsPath}"
                )
                outputs.file(layout.buildDirectory.file("probe-out.txt"))
                doLast {
                    outputs.files.singleFile.apply { parentFile.mkdirs(); writeText("ok") }
                }
            }
            """.trimIndent() + "\n"
        )

        GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                "probeIo",
                "-Prewind.traceTaskIo=true",
                "-Prewind.failOnHermeticityViolation=false"
            )
            .build()

        val reportObj = RewindJson.asObject(
            RewindJson.parse(projectDir.resolve("build/reports/rewind/hermeticity-report.json").readText())
        )
        val undeclaredPaths = RewindJson.asArray(reportObj["undeclaredInputs"])
            .map { RewindJson.asObject(it) }
            .filter {
                RewindJson.asString(it["taskPath"]) == ":probeIo" &&
                    RewindJson.asString(it["kind"]) == "undeclared_file_input"
            }
            .mapNotNull { RewindJson.asString(it["inputPath"]) }
            .toSet()

        assertTrue("secret-same-a.txt" in undeclaredPaths, "isSameFile arg0 must be flagged: $undeclaredPaths")
        assertTrue("secret-same-b.txt" in undeclaredPaths, "isSameFile arg1 must be flagged: $undeclaredPaths")
        assertTrue("missing-exists.txt" in undeclaredPaths, "Negative Files.exists probe must be flagged: $undeclaredPaths")
        assertTrue("missing-regular.txt" in undeclaredPaths, "Negative Files.isRegularFile probe must be flagged: $undeclaredPaths")
    }
}
