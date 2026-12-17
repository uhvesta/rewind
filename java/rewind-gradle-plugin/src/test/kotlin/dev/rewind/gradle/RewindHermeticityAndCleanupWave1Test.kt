package dev.rewind.gradle

import org.gradle.api.DefaultTask
import org.gradle.api.Task
import org.gradle.api.file.ConfigurableFileTree
import org.gradle.api.file.DirectoryProperty
import org.gradle.api.model.ReplacedBy
import org.gradle.api.services.ServiceReference
import org.gradle.api.tasks.Exec
import org.gradle.api.tasks.Input
import org.gradle.api.tasks.InputDirectory
import org.gradle.api.tasks.InputFiles
import org.gradle.api.tasks.Internal
import org.gradle.api.tasks.OutputDirectory
import org.gradle.api.tasks.PathSensitive
import org.gradle.api.tasks.PathSensitivity
import org.gradle.testfixtures.ProjectBuilder
import org.junit.jupiter.api.Assertions.*
import org.junit.jupiter.api.Assumptions.assumeTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import java.io.File
import java.nio.file.Files
import java.nio.file.Path
import java.util.Properties

class RewindHermeticityAndCleanupWave1Test {
    @TempDir lateinit var temp: File
    private val root by lazy { temp.resolve("workspace").apply { mkdirs() }.canonicalFile }
    private val project by lazy { ProjectBuilder.builder().withProjectDir(root).build() }
    private val auditor = RewindHermeticityAuditor

    private fun write(path: String) = root.resolve(path).apply {
        parentFile.mkdirs()
        writeText(path)
    }

    @Test fun cleanupAndCopyRespectSourceBoundaries() {
        val source = "module/src/main/java/com/acme/build/Keep.java"
        val keep = write(source)
        write("module/src/main/java/com/acme/build.gradle")
        write("module/build.gradle.kts")
        val unrelated = write("assets/build/data")
        val outside = write("../outside/data")
        val cache = write(".gradle/cache")
        val custom = write("custom/data")
        val outputs = listOf(write("build/a.jar"), write("module/build/b.jar"))
        Files.createSymbolicLink(root.resolve("build/link").toPath(), outside.parentFile.toPath())
        val support = RewindMatrixAndCleanupSupport
        val copy = temp.resolve("copy")
        support.copyWorkspace(root, copy, true, listOf(custom.parentFile, keep.parentFile))
        assertTrue(copy.resolve(source).isFile)
        assertTrue(copy.resolve("assets/build/data").isFile)
        for (dir in listOf("build", "module/build", ".gradle", "custom")) assertFalse(copy.resolve(dir).exists())
        val snapshot = temp.resolve("snapshot")
        support.snapshotBuildOutputs(root, snapshot)
        assertFalse(snapshot.resolve(source).exists())
        assertFalse(source in support.hashBuildOutputs(root, listOf("**/*")))
        support.deleteBuildDirectories(root, listOf(root, outside.parentFile, keep.parentFile, custom.parentFile, outputs.last().parentFile))
        assertFalse(custom.exists())
        assertFalse(outputs.last().exists())
        assertTrue(outputs.first().exists())
        write("module/build/b.jar")
        support.deleteBuildDirectories(root)
        outputs.forEach { assertFalse(it.parentFile.exists()) }
        listOf(keep, outside, cache, unrelated).forEach { assertTrue(it.isFile, it.path) }
    }

    private fun findings(task: Task, paths: Set<Path> = emptySet()) = auditor.analyzeUndeclaredInputs(
        listOf(task), root, mapOf(task.path to paths), emptyMap(), emptyMap(),
        mapOf(task.path to RewindHermeticityAuditor.CacheTaskOutcome(task.path, "EXECUTED", false, emptyList()))
    )

    @Test fun unusedInputsRequirePositiveTraceEvidence() {
        val task = project.tasks.register("reader").get()
        val used = write("used")
        task.inputs.files(used, write("unused"))
        task.doLast {}
        assertFalse(findings(task).any { it.kind == "unused_declared_input" })
        assertEquals(listOf("unused"), findings(task, setOf(used.toPath()))
            .filter { it.kind == "unused_declared_input" }.map { it.inputPath })
    }

    @Test fun propertiesDelegateAndDeactivate() {
        val original = System.getProperties()
        val props = Properties().apply { setProperty("example.key", "a") }
        val wrapper = RewindTracingProperties(props, true, true)
        try {
            assertEquals("a", wrapper.getOrDefault("example.key", "fallback"))
            assertTrue("example.key" in wrapper.snapshotConfigReads())
            assertEquals("b", wrapper.computeIfAbsent("other") { "b" })
            assertEquals("b", wrapper.putIfAbsent("other", "x"))
            assertEquals("b", wrapper.replace("other", "c"))
            assertTrue(wrapper.replace("other", "c", "d"))
            assertEquals("de", wrapper.merge("other", "e") { a, b -> "$a$b" })
            wrapper.computeIfPresent("other") { _, v -> "$v!" }
            wrapper.compute("extra") { _, _ -> "extra" }
            assertTrue(wrapper.remove("extra", "extra"))
            wrapper.replaceAll { _, v -> "$v." }
            val seen = mutableMapOf<Any, Any>()
            wrapper.forEach { k, v -> seen[k] = v }
            assertEquals(mapOf("example.key" to "a.", "other" to "de!."), seen)
            assertTrue(wrapper.containsKey("other"))
            assertEquals(2, wrapper.size)
            assertFalse(wrapper.isEmpty())
            assertEquals(props, wrapper.clone())
            assertNotSame(props, wrapper.clone())
            val inner = RewindTracingProperties.install(recordTaskReads = true, recordConfigReads = true)
            val outer = RewindTracingProperties(inner)
            System.setProperties(outer)
            RewindTracingProperties.restoreIfInstalled(inner)
            assertFalse(inner.recordConfigReads || inner.recordTaskReads)
            assertFalse(outer.recordConfigReads || outer.recordTaskReads)
            assertSame(original, System.getProperties())
        } finally {
            System.setProperties(original)
        }
    }

    interface Annotated { @get:Input val inherited: String }
    interface Indirect : Annotated
    open class ExampleTask : DefaultTask(), Indirect {
        override val inherited = "ok"
        @field:Internal val isFoo = true
        @get:ServiceReference val service get() = "service"
        @get:ReplacedBy("inherited") val legacy get() = "old"
        val missing get() = "flag me"
    }

    @Test fun annotationsFollowInterfacesAndBooleanFields() {
        val task = project.tasks.register("example", ExampleTask::class.java).get()
        val untracked = auditor.collectTaskConfigLeaks(task, ":", root, root)
            .filter { it.kind == "untracked_task_property" }.map { it.propertyKey }
        assertEquals(listOf("missing"), untracked)
    }

    @Test fun normalizationCanStillBeConfiguredAfterInspection() {
        val runtime = project.normalization.runtimeClasspath
        runtime.ignore("META-INF/services/**")
        assertTrue("META-INF/services/**" in auditor.collectRuntimeClasspathIgnorePatterns(project))
        auditor.collectProjectConfigLeaks(project)
        runtime.ignore("more/**")
        assertTrue("more/**" in auditor.collectRuntimeClasspathIgnorePatterns(project))
    }

    @Test fun overlapIncludesEveryPath() {
        val tasks = listOf("firstWriter", "secondWriter").map { name ->
            project.tasks.register(name).get().apply {
                outputs.files(root.resolve("one"), root.resolve("two"))
                doLast {}
            }
        }
        assertEquals(setOf("one", "two"), auditor.analyzeTaskGraphOverlaps(tasks, root)
            .filter { it.kind == "write_write_overlap" }.map { it.overlappingPath }.toSet())
    }

    @Test fun executableTrackingIsToolSpecific() {
        val task = project.tasks.register("shell", Exec::class.java).get()
        task.commandLine("/bin/sh", "-c", "true")
        for (key in listOf("apiVersion", "schemaVersion", "version", "releaseVersion", "appVersion")) {
            task.inputs.property(key, "1")
        }
        assertTrue(findings(task).any { it.kind == "undeclared_executable_input" })
        task.inputs.property("toolVersion", "1")
        assertFalse(findings(task).any { it.kind == "undeclared_executable_input" })
    }

    @Test fun forksWriteSeparateManifestsAndMergeAllReadKinds() {
        val jar = temp.resolve("tracer.jar")
        javaClass.getResourceAsStream("/rewind-io-tracer.jar")!!.use { input ->
            jar.outputStream().use { input.copyTo(it) }
        }
        val provider = "dev.rewind.gradle.tracer.RewindTaskIoFileSystemProvider"
        val probe = write("Probe.java")
        probe.writeText("""
            import $provider;
            public class Probe {
                public static void main(String[] args) throws Exception {
                    RewindTaskIoFileSystemProvider.recordEnvRead("ENV_" + args[0]);
                    RewindTaskIoFileSystemProvider.recordSysPropRead("prop." + args[0]);
                    java.nio.file.Files.readAllBytes(java.nio.file.Paths.get(args[0]));
                }
            }
        """.trimIndent())
        val compiler = javax.tools.ToolProvider.getSystemJavaCompiler()
        assertEquals(0, compiler.run(null, null, null, "-cp", jar.path, probe.path))
        val manifests = temp.resolve("task-io")
        val files = listOf(write("a"), write("b"))
        val forks = files.map { file ->
            // The provider must be on the boot class path, as RewindPlugin injects it: on `-cp`
            // the app loader opens the jar via ZipFile -> File.toPath() -> FileSystems.getDefault(),
            // which needs the provider from that same unopened jar (ClassNotFoundException, JDK 9+).
            ProcessBuilder(
                File(System.getProperty("java.home"), "bin/java").path,
                "-Xbootclasspath/a:" + jar.path,
                "-cp", root.path,
                "-Djava.nio.file.spi.DefaultFileSystemProvider=$provider",
                "-Drewind.taskIoManifest=$manifests/reader.json", "-Drewind.taskIoTaskPath=:reader",
                "Probe", file.name
            ).directory(root).redirectErrorStream(true).start()
        }
        forks.forEach { assertEquals(0, it.waitFor(), it.inputStream.bufferedReader().readText()) }
        val names = manifests.list().orEmpty()
        assertEquals(2, names.size)
        assertTrue(names.all { it.matches(Regex("reader-pid[0-9]+[.]json")) })
        val merged = auditor.ingestTaskIoManifests(listOf(manifests), root)
        assertTrue(merged.filesByTask.getValue(":reader").containsAll(files.map { it.toPath() }))
        assertEquals(setOf("ENV_a", "ENV_b"), merged.envByTask[":reader"])
        assertEquals(setOf("prop.a", "prop.b"), merged.sysPropsByTask[":reader"])
    }

    @Test fun parallelWorkersExplainSkippedTracing() {
        val report = root.resolve("hermeticity-report.json")
        val service = project.gradle.sharedServices.registerIfAbsent("audit", RewindAuditService::class.java) {
            parameters.rootDir.set(root)
            parameters.reportFile.set(report)
            parameters.passiveMode.set(true)
            parameters.traceIo.set(true)
            parameters.maxWorkerCount.set(2)
        }.get()
        service.attachToTaskGraph(project.gradle.taskGraph, listOf(root))
        service.close()
        assertEquals("parallel_workers", RewindJson.asObject(RewindJson.parse(report.readText()))["ioTraceSkippedReason"])
    }

    @Test fun injectiveTaskPathEncodingAndPidMergeTaskPathVerification() {
        val slugColon = RewindPlugin.sanitizeTaskPathForFile(":app:test")
        val slugUnderscore = RewindPlugin.sanitizeTaskPathForFile(":app_test")
        assertNotEquals(slugColon, slugUnderscore)
        assertNotEquals(RewindPlugin.sanitizeTaskPathForFile(":"), RewindPlugin.sanitizeTaskPathForFile(":root"))
        assertNotEquals(RewindPlugin.sanitizeTaskPathForFile(":a/b"), RewindPlugin.sanitizeTaskPathForFile(":a:b"))
        assertTrue(Regex("^app_test_[0-9a-f]{12}$").matches(slugColon), "Unexpected slug: $slugColon")
        assertTrue(Regex("^app_test_[0-9a-f]{12}$").matches(slugUnderscore), "Unexpected slug: $slugUnderscore")

        val taskIoDir = temp.resolve("task-io-collision").apply { mkdirs() }
        val colonManifest = File(taskIoDir, "$slugColon.json")
        val underManifest = File(taskIoDir, "$slugUnderscore.json")
        val colonPid1 = File(taskIoDir, "$slugColon-pid100.json").apply {
            writeText("""{"taskPath":":app:test","readFiles":["/p/colon.txt"],"readEnv":["ENV_COLON"],"readSysProps":["prop.colon"]}""")
        }
        // Plant a spoofed PID file matching colon's prefix whose embedded taskPath belongs to :app_test
        val colonMismatchedPid = File(taskIoDir, "$slugColon-pid101.json").apply {
            writeText("""{"taskPath":":app_test","readFiles":["/p/spoofed.txt"],"readEnv":["ENV_SPOOF"],"readSysProps":["prop.spoof"]}""")
        }
        val underPid = File(taskIoDir, "$slugUnderscore-pid200.json").apply {
            writeText("""{"taskPath":":app_test","readFiles":["/p/under.txt"],"readEnv":["ENV_UNDER"],"readSysProps":["prop.under"]}""")
        }

        val dummyTask = project.tasks.register("dummyIo").get()
        RewindMergeTaskIoManifestsAction(colonManifest, ":app:test").execute(dummyTask)
        assertTrue(colonManifest.isFile)
        val mergedObj = RewindJson.asObject(RewindJson.parse(colonManifest.readText()))
        assertEquals(":app:test", RewindJson.asString(mergedObj["taskPath"]))
        assertEquals(listOf("/p/colon.txt"), RewindJson.asStringList(mergedObj["readFiles"]))
        assertEquals(listOf("ENV_COLON"), RewindJson.asStringList(mergedObj["readEnv"]))
        assertEquals(listOf("prop.colon"), RewindJson.asStringList(mergedObj["readSysProps"]))

        // Clearing :app:test manifests must NOT touch :app_test manifests
        RewindClearTaskIoManifestsAction(colonManifest).execute(dummyTask)
        assertFalse(colonManifest.exists())
        assertFalse(colonPid1.exists())
        assertFalse(colonMismatchedPid.exists())
        assertTrue(underPid.isFile, "Clearing :app:test must preserve :app_test PID file")
        assertFalse(underManifest.exists())

        // Merging when only mismatched PID files exist must not write an empty/forged manifest
        val spoofOnlyManifest = File(taskIoDir, "$slugUnderscore.json")
        File(taskIoDir, "$slugUnderscore-pid201.json").apply {
            writeText("""{"taskPath":":other:test","readFiles":["/p/other.txt"]}""")
        }
        RewindMergeTaskIoManifestsAction(spoofOnlyManifest, ":nonexistent:task").execute(dummyTask)
        assertFalse(spoofOnlyManifest.exists())
    }

    @Test fun `U-GBN-02 cache-fingerprints records outputFiles outputDirs and dependsOn`() {
        val producerOut = write("build/gen/generated.txt")
        val producerDirFile = write("build/genDir/nested.txt")
        val producerDir = producerDirFile.parentFile
        val helperOut = write("build/helper/side-effect.txt")

        val producer = project.tasks.register("producer").get().apply {
            outputs.file(producerOut)
            outputs.dir(producerDir)
            doLast {}
        }
        val helper = project.tasks.register("helper").get().apply {
            outputs.file(helperOut)
            doLast {}
        }
        val consumer = project.tasks.register("consumer").get().apply {
            dependsOn(helper)
            inputs.files(producer.outputs.files)
            doLast {}
        }

        val initialProducer = RewindCacheExplainSupport.captureTaskFingerprint(producer, root, root)
        val initialConsumer = RewindCacheExplainSupport.captureTaskFingerprint(
            consumer,
            root,
            root,
            precomputedDependsOn = listOf(helper.path, producer.path, ":rewindAuditInputs")
        )
        val updatedProducer = RewindCacheExplainSupport.mergePostExecutionOutputsAndDeps(
            initialProducer,
            producer,
            root,
            listOf(":rewindDummy")
        )

        val fingerprintsFile = root.resolve("build/reports/rewind/cache-fingerprints.json")
        fingerprintsFile.parentFile.mkdirs()
        fingerprintsFile.writeText(
            RewindCacheExplainSupport.serializeFingerprintsJson(
                root,
                listOf(consumer.path),
                listOf(updatedProducer, initialConsumer)
            )
        )

        val parsed = RewindCacheExplainSupport.readFingerprintsFile(fingerprintsFile).associateBy { it.taskPath }
        val producerFp = parsed.getValue(producer.path)
        assertTrue("build/gen/generated.txt" in producerFp.outputFiles, "${producerFp.outputFiles}")
        assertTrue("build/genDir/nested.txt" in producerFp.outputFiles, "${producerFp.outputFiles}")
        assertTrue("build/genDir" in producerFp.outputDirs, "${producerFp.outputDirs}")

        val consumerFp = parsed.getValue(consumer.path)
        assertEquals(listOf(":helper", ":producer"), consumerFp.dependsOn)

        val prodEntry = auditor.collectTaskManifestEntry(
            producer,
            producer.state,
            root,
            includeTestReports = false
        )
        val consEntry = auditor.collectTaskManifestEntry(
            consumer,
            consumer.state,
            root,
            includeTestReports = false,
            precomputedDependsOn = listOf(helper.path, producer.path)
        )
        val roundtrip = auditor.deserializeTaskManifest(auditor.serializeTaskManifest(listOf(prodEntry, consEntry)))
            .associateBy { it.taskPath }
        assertTrue("build/genDir" in roundtrip.getValue(producer.path).outputDirs)
        assertEquals(listOf(":helper", ":producer"), roundtrip.getValue(consumer.path).dependsOn)
    }

    @Test fun `U-GBN-03 auditor does not collapse symlink parent traversal to declared input`() {
        val declared = write("data")
        val hiddenSub = root.resolve("hidden/sub").apply { mkdirs() }
        write("hidden/data")
        val symLink = root.resolve("link").toPath()
        Files.createSymbolicLink(symLink, hiddenSub.toPath())

        val dangling = root.resolve("dangling").toPath()
        Files.createSymbolicLink(dangling, root.resolve("nonexistent/sub").toPath())

        val task = project.tasks.register("reader").get().apply {
            inputs.files(declared)
            doLast {}
        }

        val ioDir = temp.resolve("task-io-trav").apply { mkdirs() }
        ioDir.resolve("reader.json").writeText(
            RewindJson.write(
                mapOf(
                    "taskPath" to task.path,
                    "readFiles" to listOf(
                        symLink.resolve("..").resolve("data").toString(),
                        dangling.resolve("..").resolve("data").toString(),
                        root.toPath().resolve("deletedLink/../data").toString()
                    )
                )
            )
        )
        val ingested = auditor.ingestTaskIoManifests(listOf(ioDir), root)
        val undeclaredFindings = findings(task, ingested.filesByTask.getValue(task.path))
        val undeclaredPaths = undeclaredFindings.filter { it.kind == "undeclared_file_input" }.map { it.inputPath }.toSet()
        val unusedPaths = undeclaredFindings.filter { it.kind == "unused_declared_input" }.map { it.inputPath }

        assertTrue("hidden/data" in undeclaredPaths, "Expected hidden/data in $undeclaredPaths")
        assertTrue("dangling/../data" in undeclaredPaths, "Expected dangling/../data in $undeclaredPaths")
        assertTrue("deletedLink/../data" in undeclaredPaths, "Expected deletedLink/../data in $undeclaredPaths")
        assertEquals(
            listOf("data"),
            unusedPaths,
            "Symlink traversal to hidden/data must not count declared 'data' as read"
        )
    }

    @Test fun `W-GBN-04 declared symlink inputs preserve un-canonicalized paths alongside targets`() {
        val internalTarget = write("shared/real.txt")
        val externalTarget = temp.resolve("outside/ext.txt").apply {
            parentFile.mkdirs()
            writeText("external-content")
        }
        val symDirTargetFile = write("shared/dir/nested.txt")
        val symDirTarget = symDirTargetFile.parentFile

        val internalLink = root.resolve("src/data/internal-link.txt").apply { parentFile.mkdirs() }
        val externalLink = root.resolve("src/data/external-link.txt").apply { parentFile.mkdirs() }
        val symDir = root.resolve("src/symdir").apply { parentFile.mkdirs() }
        Files.createSymbolicLink(internalLink.toPath(), internalTarget.toPath())
        Files.createSymbolicLink(externalLink.toPath(), externalTarget.toPath())
        Files.createSymbolicLink(symDir.toPath(), symDirTarget.toPath())

        val task = project.tasks.register("symConsumer").get().apply {
            inputs.files(internalLink, externalLink)
            inputs.dir(symDir)
            doLast {}
        }

        val fp = RewindCacheExplainSupport.captureTaskFingerprint(task, root, root)
        val fpFile = root.resolve("build/reports/rewind/cache-fingerprints.json").apply {
            parentFile.mkdirs()
            writeText(RewindCacheExplainSupport.serializeFingerprintsJson(root, listOf(task.path), listOf(fp)))
        }
        val parsedFp = RewindCacheExplainSupport.readFingerprintsFile(fpFile).single()
        val fpInputPaths = parsedFp.inputFiles.map { it.path }.toSet()
        assertTrue("src/data/internal-link.txt" in fpInputPaths, "$fpInputPaths")
        assertTrue("src/data/external-link.txt" in fpInputPaths, "$fpInputPaths")
        assertTrue("src/symdir/nested.txt" in fpInputPaths, "$fpInputPaths")
        assertTrue("shared/real.txt" in fpInputPaths, "$fpInputPaths")
        assertTrue("shared/dir/nested.txt" in fpInputPaths, "$fpInputPaths")
        assertTrue(parsedFp.inputDirs.isEmpty(), "inputs.dir must not emit unrestricted inputDirs: ${parsedFp.inputDirs}")

        val entry = auditor.collectTaskManifestEntry(task, task.state, root, includeTestReports = false)
        val roundtrip = auditor.deserializeTaskManifest(auditor.serializeTaskManifest(listOf(entry))).single()
        assertTrue("src/data/internal-link.txt" in roundtrip.inputFiles.keys, "${roundtrip.inputFiles.keys}")
        assertTrue("src/data/external-link.txt" in roundtrip.inputFiles.keys, "${roundtrip.inputFiles.keys}")
        assertTrue("src/symdir/nested.txt" in roundtrip.inputFiles.keys, "${roundtrip.inputFiles.keys}")
        assertTrue("shared/real.txt" in roundtrip.inputFiles.keys, "${roundtrip.inputFiles.keys}")
        assertTrue("shared/dir/nested.txt" in roundtrip.inputFiles.keys, "${roundtrip.inputFiles.keys}")
        assertTrue(roundtrip.inputDirs.isEmpty(), "inputs.dir must not emit unrestricted inputDirs: ${roundtrip.inputDirs}")
    }

    @Test fun `W-GBN-05 empty declared input directories are recorded in fingerprints and manifests`() {
        val emptyDir = root.resolve("src/empty-inputs").apply { mkdirs() }
        val nestedDir = root.resolve("src/nested-inputs").apply { mkdirs() }
        root.resolve("src/nested-inputs/sub-empty").mkdirs()
        val emptyTarget = root.resolve("shared/empty-target").apply { mkdirs() }
        val symEmpty = root.resolve("src/sym-empty").apply { parentFile.mkdirs() }
        Files.createSymbolicLink(symEmpty.toPath(), emptyTarget.toPath())

        val task = project.tasks.register("emptyDirConsumer").get().apply {
            inputs.dir(emptyDir)
            inputs.dir(nestedDir)
            inputs.dir(symEmpty)
            doLast {}
        }
        val rootInputTask = project.tasks.register("rootInputConsumer").get().apply {
            inputs.dir(root)
            doLast {}
        }

        val fp = RewindCacheExplainSupport.captureTaskFingerprint(task, root, root)
        val fpRoot = RewindCacheExplainSupport.captureTaskFingerprint(rootInputTask, root, root)
        val fpFile = root.resolve("build/reports/rewind/cache-fingerprints.json").apply {
            parentFile.mkdirs()
            writeText(
                RewindCacheExplainSupport.serializeFingerprintsJson(
                    root,
                    listOf(task.path, rootInputTask.path),
                    listOf(fp, fpRoot)
                )
            )
        }
        val parsedByPath = RewindCacheExplainSupport.readFingerprintsFile(fpFile).associateBy { it.taskPath }
        val parsedFp = parsedByPath.getValue(task.path)
        assertTrue(parsedFp.inputFiles.isEmpty(), "Expected no regular files, got ${parsedFp.inputFiles}")
        assertTrue(parsedFp.inputDirs.isEmpty(), "Expected no unrestricted inputDirs, got ${parsedFp.inputDirs}")
        for (expectedDir in listOf(
            "src/empty-inputs",
            "src/nested-inputs",
            "src/nested-inputs/sub-empty",
            "src/sym-empty",
            "shared/empty-target"
        )) {
            assertTrue(expectedDir in parsedFp.emptyInputDirs, "Missing '$expectedDir' in ${parsedFp.emptyInputDirs}")
        }
        val parsedRootFp = parsedByPath.getValue(rootInputTask.path)
        assertFalse("." in parsedRootFp.inputDirs, "Root '.' must never be recorded")
        assertFalse("." in parsedRootFp.emptyInputDirs, "Root '.' must never be recorded")

        val entry = auditor.collectTaskManifestEntry(task, task.state, root, includeTestReports = false)
        val rootEntry = auditor.collectTaskManifestEntry(rootInputTask, rootInputTask.state, root, includeTestReports = false)
        val roundtripByPath = auditor.deserializeTaskManifest(auditor.serializeTaskManifest(listOf(entry, rootEntry)))
            .associateBy { it.taskPath }
        val roundtrip = roundtripByPath.getValue(task.path)
        assertTrue(roundtrip.inputDirs.isEmpty(), "Expected no unrestricted inputDirs, got ${roundtrip.inputDirs}")
        for (expectedDir in listOf(
            "src/empty-inputs",
            "src/nested-inputs",
            "src/nested-inputs/sub-empty",
            "src/sym-empty",
            "shared/empty-target"
        )) {
            assertTrue(expectedDir in roundtrip.emptyInputDirs, "Missing '$expectedDir' in ${roundtrip.emptyInputDirs}")
        }
        val roundtripRoot = roundtripByPath.getValue(rootInputTask.path)
        assertFalse("." in roundtripRoot.inputDirs, "Root '.' must never be recorded")
        assertFalse("." in roundtripRoot.emptyInputDirs, "Root '.' must never be recorded")
    }

    open class FilteredTreeTask : DefaultTask() {
        @get:InputFiles
        @get:PathSensitive(PathSensitivity.RELATIVE)
        val filteredTree: ConfigurableFileTree = project.fileTree("data").apply {
            include("*.txt")
        }
    }

    @Test fun `AA-GBN-01 filtered and unfiltered fileTrees never emit DirectoryTree roots into inputDirs`() {
        write("data/in.txt")
        write("data/secret.json")
        write("data/sub/nested.txt")
        write("data/sub/nested.secret")
        root.resolve("data/empty-sub").mkdirs()
        write("extra.txt")
        write("unfiltered/u.txt")
        write("unfiltered/.gitignore")
        write("unfiltered/excluded-only-sub/.gitignore")
        root.resolve("unfiltered/empty-sub").mkdirs()
        write("empty-only-tree/.gitignore")
        write("unfiltered-dir/d.txt")
        root.resolve("unfiltered-dir/empty-sub").mkdirs()

        val includeTask = project.tasks.register("filteredInclude").get().apply {
            inputs.files(project.fileTree("data") { include("*.txt") })
            doLast {}
        }
        val excludeTask = project.tasks.register("filteredExclude").get().apply {
            inputs.files(project.fileTree("data") { exclude("**/*.json", "**/*.secret") })
            doLast {}
        }
        val matchingTask = project.tasks.register("filteredMatching").get().apply {
            inputs.files(project.fileTree("data").matching { include("*.txt") })
            doLast {}
        }
        val cfcTask = project.tasks.register("filteredCfc").get().apply {
            inputs.files(project.objects.fileCollection().from(project.fileTree("data") { include("*.txt") }))
            doLast {}
        }
        val multiArgTask = project.tasks.register("filteredMultiArg").get().apply {
            inputs.files(project.fileTree("data") { include("*.txt") }, root.resolve("extra.txt"))
            doLast {}
        }
        val beanTask = project.tasks.register("filteredBean", FilteredTreeTask::class.java).get().apply {
            doLast {}
        }
        val unfilteredTreeTask = project.tasks.register("unfilteredTree").get().apply {
            inputs.files(project.fileTree("unfiltered"))
            doLast {}
        }
        val unfilteredCfcTreeTask = project.tasks.register("unfilteredCfcTree").get().apply {
            inputs.files(project.objects.fileCollection().from(project.fileTree("unfiltered")))
            doLast {}
        }
        val emptyOnlyTreeTask = project.tasks.register("emptyOnlyTree").get().apply {
            inputs.files(project.fileTree("empty-only-tree"))
            doLast {}
        }
        val unfilteredDirTask = project.tasks.register("unfilteredDir").get().apply {
            inputs.dir(root.resolve("unfiltered-dir"))
            doLast {}
        }

        val filteredTasks = listOf(includeTask, excludeTask, matchingTask, cfcTask, multiArgTask, beanTask)
        val allTasks = filteredTasks + listOf(
            unfilteredTreeTask,
            unfilteredCfcTreeTask,
            emptyOnlyTreeTask,
            unfilteredDirTask
        )
        val fps = allTasks.map { RewindCacheExplainSupport.captureTaskFingerprint(it, root, root) }
        val fpFile = root.resolve("build/reports/rewind/cache-fingerprints.json").apply {
            parentFile.mkdirs()
            writeText(RewindCacheExplainSupport.serializeFingerprintsJson(root, allTasks.map { it.path }, fps))
        }
        val parsedByPath = RewindCacheExplainSupport.readFingerprintsFile(fpFile).associateBy { it.taskPath }

        for (t in filteredTasks) {
            val fp = parsedByPath.getValue(t.path)
            assertTrue(
                fp.inputDirs.isEmpty(),
                "Filtered tree task ${t.path} must not record inputDirs, got ${fp.inputDirs}"
            )
            val filePaths = fp.inputFiles.map { it.path }.toSet()
            assertTrue("data/in.txt" in filePaths, "${t.path} missing data/in.txt in $filePaths")
            assertFalse("data/secret.json" in filePaths, "${t.path} leaked data/secret.json in $filePaths")
            assertFalse("data/sub/nested.secret" in filePaths, "${t.path} leaked data/sub/nested.secret in $filePaths")

            val entry = auditor.collectTaskManifestEntry(t, t.state, root, includeTestReports = false)
            val roundtrip = auditor.deserializeTaskManifest(auditor.serializeTaskManifest(listOf(entry))).single()
            assertTrue(
                roundtrip.inputDirs.isEmpty(),
                "Filtered tree task ${t.path} manifest must not record inputDirs, got ${roundtrip.inputDirs}"
            )
            assertTrue("data/in.txt" in roundtrip.inputFiles.keys, "${t.path} manifest missing data/in.txt")
            assertFalse("data/secret.json" in roundtrip.inputFiles.keys, "${t.path} manifest leaked data/secret.json")
        }

        val multiFiles = parsedByPath.getValue(multiArgTask.path).inputFiles.map { it.path }.toSet()
        assertEquals(setOf("data/in.txt", "extra.txt"), multiFiles)

        for (treeTask in listOf(unfilteredTreeTask, unfilteredCfcTreeTask)) {
            val unfilteredFp = parsedByPath.getValue(treeTask.path)
            assertTrue(
                unfilteredFp.inputDirs.isEmpty(),
                "Unfiltered fileTree ${treeTask.path} must not emit root into inputDirs: ${unfilteredFp.inputDirs}"
            )
            val fpFiles = unfilteredFp.inputFiles.map { it.path }.toSet()
            assertTrue("unfiltered/u.txt" in fpFiles, "$fpFiles")
            assertFalse("unfiltered/.gitignore" in fpFiles, "Default-excluded .gitignore leaked: $fpFiles")
            assertFalse("unfiltered/excluded-only-sub/.gitignore" in fpFiles, "Default-excluded .gitignore leaked: $fpFiles")
            assertTrue("unfiltered/empty-sub" in unfilteredFp.emptyInputDirs, "${unfilteredFp.emptyInputDirs}")
            assertTrue("unfiltered/excluded-only-sub" in unfilteredFp.emptyInputDirs, "${unfilteredFp.emptyInputDirs}")

            val unfilteredEntry = auditor.collectTaskManifestEntry(
                treeTask,
                treeTask.state,
                root,
                includeTestReports = false
            )
            val unfilteredRoundtrip = auditor.deserializeTaskManifest(
                auditor.serializeTaskManifest(listOf(unfilteredEntry))
            ).single()
            assertTrue(
                unfilteredRoundtrip.inputDirs.isEmpty(),
                "Unfiltered fileTree ${treeTask.path} manifest must not emit root into inputDirs: ${unfilteredRoundtrip.inputDirs}"
            )
            assertTrue("unfiltered/u.txt" in unfilteredRoundtrip.inputFiles.keys, "${unfilteredRoundtrip.inputFiles}")
            assertFalse("unfiltered/.gitignore" in unfilteredRoundtrip.inputFiles.keys, "${unfilteredRoundtrip.inputFiles}")
            assertTrue("unfiltered/empty-sub" in unfilteredRoundtrip.emptyInputDirs, "${unfilteredRoundtrip.emptyInputDirs}")
            assertTrue("unfiltered/excluded-only-sub" in unfilteredRoundtrip.emptyInputDirs, "${unfilteredRoundtrip.emptyInputDirs}")
        }

        val emptyTreeFp = parsedByPath.getValue(emptyOnlyTreeTask.path)
        assertTrue(emptyTreeFp.inputDirs.isEmpty(), "${emptyTreeFp.inputDirs}")
        assertTrue(emptyTreeFp.inputFiles.isEmpty(), "${emptyTreeFp.inputFiles}")
        assertTrue("empty-only-tree" in emptyTreeFp.emptyInputDirs, "${emptyTreeFp.emptyInputDirs}")

        val dirFp = parsedByPath.getValue(unfilteredDirTask.path)
        assertTrue(dirFp.inputDirs.isEmpty(), "inputs.dir must not emit unrestricted inputDirs: ${dirFp.inputDirs}")
        assertTrue("unfiltered-dir/d.txt" in dirFp.inputFiles.map { it.path }, "${dirFp.inputFiles}")
        assertTrue("unfiltered-dir/empty-sub" in dirFp.emptyInputDirs, "${dirFp.emptyInputDirs}")
    }

    abstract class AnnotatedDirTask : DefaultTask() {
        @get:InputDirectory
        @get:PathSensitive(PathSensitivity.RELATIVE)
        abstract val inputDir: DirectoryProperty
    }

    @Test fun `AC-GBN-01 inputs dir and InputDirectory emit matched inputFiles and emptyInputDirs without inputDirs`() {
        write("ac01/keep.txt")
        write("ac01/.gitignore")
        write("ac01/.git/HEAD")
        write("ac01/sub/nested.txt")
        write("ac01/sub/.gitignore")
        write("ac01/excluded-only-sub/.gitignore")
        root.resolve("ac01/empty-sub").mkdirs()

        write("ac01-excluded-only/.gitignore")
        root.resolve("ac01-nested-empty/sub-a").mkdirs()
        write("ac01-nested-empty/sub-b/.gitignore")

        write("ac01-shared/sym-dir-target/sym.txt")
        write("ac01-shared/sym-dir-target/.gitignore")
        root.resolve("ac01-shared/sym-dir-target/sym-empty-sub").mkdirs()
        val symDir = root.resolve("ac01-sym").toPath()
        Files.createSymbolicLink(symDir, root.resolve("ac01-shared/sym-dir-target").toPath())

        val dirTask = project.tasks.register("ac01InputsDir").get().apply {
            inputs.dir(root.resolve("ac01"))
            inputs.dir(root.resolve("ac01-excluded-only"))
            inputs.dir(root.resolve("ac01-nested-empty"))
            inputs.dir(symDir.toFile())
            doLast {}
        }
        val filesDirTask = project.tasks.register("ac01InputsFilesDir").get().apply {
            inputs.files(root.resolve("ac01"))
            doLast {}
        }
        val beanDirTask = project.tasks.register("ac01AnnotatedDir", AnnotatedDirTask::class.java).get().apply {
            inputDir.set(root.resolve("ac01"))
            doLast {}
        }

        val allTasks = listOf(dirTask, filesDirTask, beanDirTask)
        val fps = allTasks.map { RewindCacheExplainSupport.captureTaskFingerprint(it, root, root) }
        val fpFile = root.resolve("build/reports/rewind/ac01-fingerprints.json").apply {
            parentFile.mkdirs()
            writeText(RewindCacheExplainSupport.serializeFingerprintsJson(root, allTasks.map { it.path }, fps))
        }
        val parsedFps = RewindCacheExplainSupport.readFingerprintsFile(fpFile).associateBy { it.taskPath }

        for (t in allTasks) {
            val fp = parsedFps.getValue(t.path)
            assertTrue(fp.inputDirs.isEmpty(), "${t.path} must not emit inputDirs: ${fp.inputDirs}")
            val fpPaths = fp.inputFiles.map { it.path }.toSet()
            assertTrue("ac01/keep.txt" in fpPaths, "${t.path} missing ac01/keep.txt in $fpPaths")
            assertTrue("ac01/sub/nested.txt" in fpPaths, "${t.path} missing ac01/sub/nested.txt in $fpPaths")
            assertFalse(fpPaths.any { it.endsWith(".gitignore") || it.contains("/.git/") }, "${t.path} leaked default-excluded file: $fpPaths")
            assertTrue("ac01/empty-sub" in fp.emptyInputDirs, "${t.path} missing ac01/empty-sub in ${fp.emptyInputDirs}")
            assertTrue("ac01/excluded-only-sub" in fp.emptyInputDirs, "${t.path} missing ac01/excluded-only-sub in ${fp.emptyInputDirs}")
            assertFalse(fp.emptyInputDirs.any { it == "ac01/.git" || it.contains("/.git") }, "${t.path} leaked .git dir: ${fp.emptyInputDirs}")

            val entry = auditor.collectTaskManifestEntry(t, t.state, root, includeTestReports = false)
            val roundtrip = auditor.deserializeTaskManifest(auditor.serializeTaskManifest(listOf(entry))).single()
            assertTrue(roundtrip.inputDirs.isEmpty(), "${t.path} manifest must not emit inputDirs: ${roundtrip.inputDirs}")
            assertTrue("ac01/keep.txt" in roundtrip.inputFiles.keys, "${t.path} manifest missing ac01/keep.txt")
            assertTrue("ac01/sub/nested.txt" in roundtrip.inputFiles.keys, "${t.path} manifest missing ac01/sub/nested.txt")
            assertFalse(roundtrip.inputFiles.keys.any { it.endsWith(".gitignore") || it.contains("/.git/") }, "${t.path} manifest leaked default-excluded file")
            assertTrue("ac01/empty-sub" in roundtrip.emptyInputDirs, "${t.path} manifest missing ac01/empty-sub")
            assertTrue("ac01/excluded-only-sub" in roundtrip.emptyInputDirs, "${t.path} manifest missing ac01/excluded-only-sub")
        }

        val dirFp = parsedFps.getValue(dirTask.path)
        val dirFpFiles = dirFp.inputFiles.map { it.path }.toSet()
        assertTrue("ac01-sym/sym.txt" in dirFpFiles, "$dirFpFiles")
        assertTrue("ac01-shared/sym-dir-target/sym.txt" in dirFpFiles, "$dirFpFiles")
        for (expectedEmpty in listOf(
            "ac01-excluded-only",
            "ac01-nested-empty",
            "ac01-nested-empty/sub-a",
            "ac01-nested-empty/sub-b",
            "ac01-sym/sym-empty-sub",
            "ac01-shared/sym-dir-target/sym-empty-sub"
        )) {
            assertTrue(expectedEmpty in dirFp.emptyInputDirs, "Missing '$expectedEmpty' in ${dirFp.emptyInputDirs}")
        }
    }

    @Test fun `AC-GBN-05 explainCache classifies added and removed emptyInputDirs as input_changed`() {
        write("ac05/data/in.txt")
        write("ac05/data/.gitignore")
        val removedEmpty = root.resolve("ac05/data/removed-empty").apply { mkdirs() }

        val task = project.tasks.register("ac05Task").get().apply {
            inputs.dir(root.resolve("ac05/data"))
            doLast {}
        }

        val baselineFp = RewindCacheExplainSupport.captureTaskFingerprint(task, root, root)
            .copy(outcome = "EXECUTED")

        // Adding/removing empty directories while regular files & properties stay identical
        assertTrue(removedEmpty.delete())
        root.resolve("ac05/data/added-empty").mkdirs()
        write("ac05/data/added-excluded-only/.gitignore")

        val currentFp = RewindCacheExplainSupport.captureTaskFingerprint(task, root, root)
            .copy(outcome = "EXECUTED", executionReasons = listOf("Input property 'dir' file ... has changed"))

        val report = RewindCacheExplainSupport.diffFingerprints(
            baselineTasks = listOf(baselineFp),
            currentTasks = listOf(currentFp)
        )
        assertEquals("cache_misses_explained", report.status)
        assertEquals(1, report.summary.explainedMissCount)
        assertEquals(0, report.summary.changedInputFilesCount)
        assertEquals(3, report.summary.changedInputDirsCount)

        val miss = report.cacheMisses.single()
        assertEquals("input_changed", miss.missKind)
        assertTrue(miss.changedInputFiles.isEmpty())
        assertEquals(
            listOf(
                RewindCacheExplainSupport.ChangedInputDir("ac05/data/added-empty", "added"),
                RewindCacheExplainSupport.ChangedInputDir("ac05/data/added-excluded-only", "added"),
                RewindCacheExplainSupport.ChangedInputDir("ac05/data/removed-empty", "removed")
            ),
            miss.changedInputDirs
        )
        assertTrue(miss.summary.contains("changed input directory(ies)"), miss.summary)
        assertTrue(miss.summary.contains("ac05/data/added-empty (added)"), miss.summary)

        val explainFile = root.resolve("build/reports/rewind/ac05-explain.json").apply {
            parentFile.mkdirs()
            writeText(RewindCacheExplainSupport.serializeExplainReportJson(report))
        }
        val explainObj = RewindJson.asObject(RewindJson.parse(explainFile.readText()))
        val summaryObj = RewindJson.asObject(explainObj["summary"])
        assertEquals(3, RewindJson.asInt(summaryObj["changedInputDirsCount"]))
        val missObj = RewindJson.asArray(explainObj["cacheMisses"]).single().let { RewindJson.asObject(it) }
        assertEquals("input_changed", RewindJson.asString(missObj["missKind"]))
        val jsonChangedDirs = RewindJson.asArray(missObj["changedInputDirs"]).map { RewindJson.asObject(it) }
        assertEquals(3, jsonChangedDirs.size)
        assertEquals("ac05/data/added-empty", RewindJson.asString(jsonChangedDirs[0]["path"]))
        assertEquals("added", RewindJson.asString(jsonChangedDirs[0]["changeKind"]))
    }

    private fun attachServiceToMockGraph(
        service: RewindAuditService,
        tasks: List<Task>
    ): List<org.gradle.api.execution.TaskExecutionListener> {
        var readyAction: org.gradle.api.Action<in org.gradle.api.execution.TaskExecutionGraph>? = null
        val listeners = mutableListOf<org.gradle.api.execution.TaskExecutionListener>()
        @Suppress("UNCHECKED_CAST")
        val proxyGraph = java.lang.reflect.Proxy.newProxyInstance(
            org.gradle.api.execution.TaskExecutionGraph::class.java.classLoader,
            arrayOf(org.gradle.api.execution.TaskExecutionGraph::class.java)
        ) { _, method, args ->
            when (method.name) {
                "whenReady" -> {
                    when (val arg = args?.get(0)) {
                        is org.gradle.api.Action<*> -> readyAction =
                            arg as org.gradle.api.Action<in org.gradle.api.execution.TaskExecutionGraph>
                        is groovy.lang.Closure<*> -> readyAction =
                            org.gradle.api.Action { arg.call(this) }
                    }
                    null
                }
                "addTaskExecutionListener" -> {
                    (args?.get(0) as? org.gradle.api.execution.TaskExecutionListener)?.let {
                        listeners.add(it)
                    }
                    null
                }
                "getAllTasks" -> tasks
                else -> emptySet<Task>()
            }
        } as org.gradle.api.execution.TaskExecutionGraph

        service.attachToTaskGraph(proxyGraph, listOf(root))
        readyAction?.execute(proxyGraph)
        return listeners
    }

    @Test fun `AD-GBN-03 captures task manifest inputs and properties in beforeExecute and merges post-execution outputs`() {
        val keepFile = root.resolve("input-tree/keep.txt").apply {
            parentFile.mkdirs()
            writeText("before-content")
        }
        val deletedFile = root.resolve("input-tree/deleted.txt").apply {
            parentFile.mkdirs()
            writeText("will-be-deleted")
        }
        val emptySub = root.resolve("input-tree/empty-sub").apply { mkdirs() }
        val outFile = root.resolve("build/ad03/out.txt")

        var currentProp = "pre-exec-value"
        val captureDir = temp.resolve("ad03-capture")
        val reportFile = temp.resolve("ad03-report.json")

        val task = project.tasks.register("ad03MutatingTask").get().apply {
            inputs.property("mode", project.providers.provider { currentProp })
            inputs.dir(root.resolve("input-tree"))
            outputs.dir(outFile.parentFile)
            doLast {
                keepFile.writeText("mutated-during-exec")
                assertTrue(deletedFile.delete())
                emptySub.resolve("populated.txt").writeText("created-during-exec")
                currentProp = "post-exec-value"
                outFile.parentFile.mkdirs()
                outFile.writeText("produced-output")
            }
        }

        val service = project.gradle.sharedServices.registerIfAbsent("auditAd03", RewindAuditService::class.java) {
            parameters.rootDir.set(root)
            parameters.reportFile.set(reportFile)
            parameters.auditCaptureDir.set(captureDir.absolutePath)
            parameters.passiveMode.set(false)
        }.get()

        val listeners = attachServiceToMockGraph(service, listOf(task))
        assertTrue(listeners.isNotEmpty(), "Expected TaskExecutionListener registered on graph")

        listeners.forEach { it.beforeExecute(task) }
        task.actions.forEach { it.execute(task) }
        listeners.forEach { it.afterExecute(task, task.state) }
        service.close()

        val manifestFile = captureDir.resolve("task-io-manifest.json")
        assertTrue(manifestFile.isFile, "Expected task-io-manifest.json at $manifestFile")
        val manifestObj = RewindJson.asObject(RewindJson.parse(manifestFile.readText()))
        val parsed = auditor.deserializeTaskManifest(RewindJson.asArray(manifestObj["tasks"])).single()

        assertEquals("pre-exec-value", parsed.inputProperties["mode"])
        val expectedKeepHash = RewindArtifactAuditor.sha256(
            temp.resolve("expected-keep.txt").apply { writeText("before-content") }
        )
        val expectedDeletedHash = RewindArtifactAuditor.sha256(
            temp.resolve("expected-del.txt").apply { writeText("will-be-deleted") }
        )
        assertEquals(expectedKeepHash, parsed.inputFiles["input-tree/keep.txt"])
        assertEquals(expectedDeletedHash, parsed.inputFiles["input-tree/deleted.txt"])
        assertTrue(
            "input-tree/empty-sub" in parsed.emptyInputDirs,
            "Pre-execution emptyInputDirs must survive task populating the dir: ${parsed.emptyInputDirs}"
        )
        assertTrue("build/ad03/out.txt" in parsed.outputFiles.keys, "${parsed.outputFiles}")
        assertTrue("build/ad03" in parsed.outputDirs, "${parsed.outputDirs}")
        assertTrue(captureDir.resolve("outputs/build/ad03/out.txt").isFile)
    }

    @Test fun `AD-GBN-04 live and serialized trace auditing use effective matched inputFiles without suppressing default-excluded reads`() {
        write("ac01/keep.txt")
        val gitignore = write("ac01/.gitignore")
        val gitHead = write("ac01/.git/HEAD")
        write("ac01/sub/nested.txt")
        val subExclOnlyGitignore = write("ac01/excluded-only-sub/.gitignore")
        root.resolve("ac01/empty-sub").mkdirs()

        val excludedOnlyGitignore = write("ac01-excluded-only/.gitignore")
        val symTarget = write("ac01-shared/sym-dir-target/sym.txt")
        write("ac01-shared/sym-dir-target/.gitignore")
        val symDir = root.resolve("ac01-sym").toPath()
        Files.createSymbolicLink(symDir, symTarget.parentFile.toPath())

        val dirTask = project.tasks.register("ad04InputsDir").get().apply {
            inputs.dir(root.resolve("ac01"))
            inputs.dir(root.resolve("ac01-excluded-only"))
            inputs.dir(symDir.toFile())
            doLast {}
        }
        val filesDirTask = project.tasks.register("ad04InputsFilesDir").get().apply {
            inputs.files(root.resolve("ac01"))
            doLast {}
        }
        val beanDirTask = project.tasks.register("ad04AnnotatedDir", AnnotatedDirTask::class.java).get().apply {
            inputDir.set(root.resolve("ac01"))
            doLast {}
        }

        val allTasks = listOf(dirTask, filesDirTask, beanDirTask)
        val keepFile = root.resolve("ac01/keep.txt")
        val nestedFile = root.resolve("ac01/sub/nested.txt")
        val symFileViaLink = root.resolve("ac01-sym/sym.txt")

        val ac01Traced = setOf(
            keepFile.toPath(),
            nestedFile.toPath(),
            gitignore.toPath(),
            gitHead.toPath(),
            subExclOnlyGitignore.toPath()
        )
        val tracedForAll = mapOf(
            dirTask.path to (ac01Traced + setOf(symFileViaLink.toPath(), excludedOnlyGitignore.toPath())),
            filesDirTask.path to ac01Traced,
            beanDirTask.path to ac01Traced
        )
        val outcomes = allTasks.associate { t ->
            t.path to RewindHermeticityAuditor.CacheTaskOutcome(t.path, "EXECUTED", false, emptyList())
        }

        // 1. Live trace auditing path must flag default-excluded reads instead of treating `ac01` as a dir allowlist.
        val liveFindings = auditor.analyzeUndeclaredInputs(
            tasks = allTasks,
            rootDir = root,
            tracedFiles = tracedForAll,
            tracedEnv = emptyMap(),
            tracedSysProps = emptyMap(),
            taskOutcomes = outcomes
        )
        for (t in allTasks) {
            val taskUndeclared = liveFindings
                .filter { it.taskPath == t.path && it.kind == "undeclared_file_input" }
                .mapNotNull { it.inputPath }
                .toSet()
            assertTrue("ac01/.gitignore" in taskUndeclared, "${t.path} suppressed ac01/.gitignore: $liveFindings")
            assertTrue("ac01/.git/HEAD" in taskUndeclared, "${t.path} suppressed ac01/.git/HEAD: $liveFindings")
            assertTrue(
                "ac01/excluded-only-sub/.gitignore" in taskUndeclared,
                "${t.path} suppressed ac01/excluded-only-sub/.gitignore: $liveFindings"
            )
            assertFalse("ac01/keep.txt" in taskUndeclared, "${t.path} falsely flagged ac01/keep.txt")
            assertFalse("ac01/sub/nested.txt" in taskUndeclared, "${t.path} falsely flagged ac01/sub/nested.txt")
            assertFalse(
                liveFindings.any {
                    it.taskPath == t.path &&
                        it.kind == "unused_declared_input" &&
                        (it.inputPath.orEmpty().endsWith(".gitignore") || it.inputPath.orEmpty().contains(".git/"))
                },
                "${t.path} leaked default-excluded file into unused_declared_input: $liveFindings"
            )
        }
        val dirTaskUndeclared = liveFindings
            .filter { it.taskPath == dirTask.path && it.kind == "undeclared_file_input" }
            .mapNotNull { it.inputPath }
            .toSet()
        assertFalse(
            "ac01-shared/sym-dir-target/sym.txt" in dirTaskUndeclared,
            "${dirTask.path} falsely flagged sym.txt: $dirTaskUndeclared"
        )
        assertTrue(
            "ac01-excluded-only/.gitignore" in dirTaskUndeclared,
            "excluded-only dir leaked .gitignore in live path: $dirTaskUndeclared"
        )

        // 2. Serialized task-graph auditing path (Configuration Cache mode) must share the exact same representation.
        val taskGraphProxy = java.lang.reflect.Proxy.newProxyInstance(
            org.gradle.api.execution.TaskExecutionGraph::class.java.classLoader,
            arrayOf(org.gradle.api.execution.TaskExecutionGraph::class.java)
        ) { _, method, _ ->
            when (method.name) {
                "getAllTasks" -> allTasks
                "getDependencies" -> emptySet<Task>()
                else -> emptySet<Task>()
            }
        } as org.gradle.api.execution.TaskExecutionGraph
        val serializedJson = auditor.captureSerializedTaskGraph(taskGraphProxy, root)
        val parsedNodes = auditor.parseSerializedTaskGraph(serializedJson)
        val dirNode = parsedNodes.single { it.taskPath == dirTask.path }
        assertTrue("ac01/excluded-only-sub" in dirNode.emptyInputDirs, "${dirNode.emptyInputDirs}")
        assertTrue("ac01-excluded-only" in dirNode.emptyInputDirs, "${dirNode.emptyInputDirs}")
        assertFalse(
            dirNode.declaredInputs.any { it.endsWith(".gitignore") || it.contains("/.git/") },
            "Serialized declaredInputs leaked default-excluded file: ${dirNode.declaredInputs}"
        )

        val serializedFindings = auditor.analyzeSerializedUndeclaredInputs(
            nodes = parsedNodes,
            rootDir = root,
            tracedFiles = tracedForAll,
            tracedEnv = emptyMap(),
            tracedSysProps = emptyMap(),
            taskOutcomes = outcomes
        )
        for (t in allTasks) {
            val serUndeclared = serializedFindings
                .filter { it.taskPath == t.path && it.kind == "undeclared_file_input" }
                .mapNotNull { it.inputPath }
                .toSet()
            assertTrue("ac01/.gitignore" in serUndeclared, "${t.path} CC suppressed ac01/.gitignore: $serializedFindings")
            assertTrue("ac01/.git/HEAD" in serUndeclared, "${t.path} CC suppressed ac01/.git/HEAD: $serializedFindings")
            assertTrue(
                "ac01/excluded-only-sub/.gitignore" in serUndeclared,
                "${t.path} CC suppressed ac01/excluded-only-sub/.gitignore: $serializedFindings"
            )
            assertFalse("ac01/keep.txt" in serUndeclared, "${t.path} CC falsely flagged ac01/keep.txt")
            assertFalse("ac01/sub/nested.txt" in serUndeclared, "${t.path} CC falsely flagged ac01/sub/nested.txt")
        }
        val dirSerUndeclared = serializedFindings
            .filter { it.taskPath == dirTask.path && it.kind == "undeclared_file_input" }
            .mapNotNull { it.inputPath }
            .toSet()
        assertFalse(
            "ac01-shared/sym-dir-target/sym.txt" in dirSerUndeclared,
            "${dirTask.path} CC falsely flagged sym.txt: $dirSerUndeclared"
        )
        assertTrue(
            "ac01-excluded-only/.gitignore" in dirSerUndeclared,
            "excluded-only dir suppressed .gitignore in CC path: $dirSerUndeclared"
        )

        // 3. Also verify end-to-end RewindAuditService live path (`traceTaskIo = true`) flags
        //    default-excluded `.gitignore` reads even if the task mutates `ac01` during execution.
        val serviceReport = temp.resolve("ad04-service-report.json")
        val traceTask = project.tasks.register("ad04LiveServiceTask").get().apply {
            inputs.dir(root.resolve("ac01"))
            doLast {
                RewindTaskIoObserver.recordRead(keepFile.toPath())
                RewindTaskIoObserver.recordRead(gitignore.toPath())
                root.resolve("ac01/created-during-exec.txt").writeText("created")
            }
        }
        val traceService = project.gradle.sharedServices.registerIfAbsent("auditAd04Live", RewindAuditService::class.java) {
            parameters.rootDir.set(root)
            parameters.reportFile.set(serviceReport)
            parameters.passiveMode.set(true)
            parameters.traceTaskIo.set(true)
            parameters.maxWorkerCount.set(1)
        }.get()
        val traceListeners = attachServiceToMockGraph(traceService, listOf(traceTask))
        assertTrue(traceListeners.isNotEmpty(), "Expected TaskExecutionListener registered for live traceTaskIo")

        traceListeners.forEach { it.beforeExecute(traceTask) }
        traceTask.actions.forEach { it.execute(traceTask) }
        traceListeners.forEach { it.afterExecute(traceTask, traceTask.state) }
        traceService.close()

        val reportObj = RewindJson.asObject(RewindJson.parse(serviceReport.readText()))
        val reportUndeclared = RewindJson.asArray(reportObj["undeclaredInputs"]).map { RewindJson.asObject(it) }
        assertTrue(
            reportUndeclared.any {
                RewindJson.asString(it["taskPath"]) == traceTask.path &&
                    RewindJson.asString(it["kind"]) == "undeclared_file_input" &&
                    RewindJson.asString(it["inputPath"]) == "ac01/.gitignore"
            },
            "RewindAuditService live traceTaskIo must flag ac01/.gitignore: $reportUndeclared"
        )
        assertFalse(
            reportUndeclared.any {
                RewindJson.asString(it["taskPath"]) == traceTask.path &&
                    RewindJson.asString(it["inputPath"]) == "ac01/keep.txt"
            },
            "RewindAuditService live traceTaskIo must allow matched ac01/keep.txt: $reportUndeclared"
        )
    }

    abstract class AnnotatedOutputDirTask : DefaultTask() {
        @get:OutputDirectory
        abstract val outDir: DirectoryProperty
    }

    @Test fun `AE-GBN-01 pre-execution input snapshots survive symlink retargeting, deletion, and file-to-dir mutation`() {
        val usedFile = write("ae01/used.txt")
        val allowedTarget = write("ae01/allowed.txt")
        val secretTarget = write("ae01-secret/secret.txt")
        val deletedInput = write("ae01/will-delete.txt")
        val fileToDirInput = write("ae01/file-to-dir")

        val symInput = root.resolve("ae01/link.txt").apply { parentFile.mkdirs() }
        Files.createSymbolicLink(symInput.toPath(), allowedTarget.toPath())

        val task = project.tasks.register("ae01MutateTask").get().apply {
            inputs.files(usedFile, symInput, deletedInput, fileToDirInput)
            doLast {}
        }

        // Capture immutable pre-execution snapshot before execution mutates the filesystem.
        val preSnapshot = auditor.collectEffectiveTaskInputs(task)

        // Mutate inputs mid-execution:
        // 1) Retarget declared symlink input from allowed.txt -> secret.txt
        Files.delete(symInput.toPath())
        Files.createSymbolicLink(symInput.toPath(), secretTarget.toPath())
        // 2) Delete declared unused input file
        assertTrue(deletedInput.delete())
        // 3) Replace declared regular file with a directory containing an undeclared child
        assertTrue(fileToDirInput.delete())
        assertTrue(fileToDirInput.mkdirs())
        val spawnedSecretChild = fileToDirInput.resolve("spawned.txt").apply { writeText("hidden-in-dir") }

        val outcomes = mapOf(
            task.path to RewindHermeticityAuditor.CacheTaskOutcome(task.path, "EXECUTED", false, emptyList())
        )
        RewindTaskIoObserver.clear()
        val capturedReads = try {
            RewindTaskIoObserver.withTask(task.path) {
                RewindTaskIoObserver.recordRead(usedFile.toPath())
                RewindTaskIoObserver.recordRead(symInput.toPath())
                RewindTaskIoObserver.recordRead(spawnedSecretChild.toPath())
            }
            RewindTaskIoObserver.observedInputs() to RewindTaskIoObserver.observedReadDirFlags()
        } finally {
            RewindTaskIoObserver.clear()
        }
        val findingsList = auditor.analyzeUndeclaredInputs(
            tasks = listOf(task),
            rootDir = root,
            tracedFiles = capturedReads.first,
            tracedEnv = emptyMap(),
            tracedSysProps = emptyMap(),
            taskOutcomes = outcomes,
            precomputedEffectiveInputs = mapOf(task.path to preSnapshot),
            tracedFileIsDir = capturedReads.second
        )

        val undeclared = findingsList.filter { it.kind == "undeclared_file_input" }.mapNotNull { it.inputPath }.toSet()
        val unused = findingsList.filter { it.kind == "unused_declared_input" }.mapNotNull { it.inputPath }.toSet()

        assertTrue("ae01-secret/secret.txt" in undeclared, "Expected retargeted symlink secret in $undeclared")
        assertTrue("ae01/file-to-dir/spawned.txt" in undeclared, "Expected file-to-dir child in $undeclared")
        assertFalse("ae01/used.txt" in undeclared, "Used declared input must not be flagged: $undeclared")
        assertTrue("ae01/allowed.txt" in unused, "Original symlink target must be unused in $unused")
        assertTrue("ae01/will-delete.txt" in unused, "Deleted declared input must still be reported unused in $unused")
        assertTrue("ae01/file-to-dir" in unused, "File replaced by dir must still be reported unused in $unused")

        // Also verify end-to-end RewindAuditService captures pre-execution snapshots in beforeExecute.
        val used2 = write("ae01-svc/used.txt")
        val allowed2 = write("ae01-svc/allowed.txt")
        val secret2 = write("ae01-svc-secret/secret.txt")
        val fileToDir2 = write("ae01-svc/file-to-dir")
        val sym2 = root.resolve("ae01-svc/link.txt").apply { parentFile.mkdirs() }
        Files.createSymbolicLink(sym2.toPath(), allowed2.toPath())

        val svcReport = temp.resolve("ae01-service-report.json")
        val svcTask = project.tasks.register("ae01ServiceMutateTask").get().apply {
            inputs.files(used2, sym2, fileToDir2)
            doLast {
                RewindTaskIoObserver.recordRead(used2.toPath())
                Files.delete(sym2.toPath())
                Files.createSymbolicLink(sym2.toPath(), secret2.toPath())
                RewindTaskIoObserver.recordRead(sym2.toPath())
                assertTrue(fileToDir2.delete())
                assertTrue(fileToDir2.mkdirs())
                val child2 = fileToDir2.resolve("child.txt").apply { writeText("secret") }
                RewindTaskIoObserver.recordRead(child2.toPath())
            }
        }
        val service = project.gradle.sharedServices.registerIfAbsent("auditAe01", RewindAuditService::class.java) {
            parameters.rootDir.set(root)
            parameters.reportFile.set(svcReport)
            parameters.passiveMode.set(true)
            parameters.traceTaskIo.set(true)
            parameters.maxWorkerCount.set(1)
        }.get()
        val listeners = attachServiceToMockGraph(service, listOf(svcTask))
        listeners.forEach { it.beforeExecute(svcTask) }
        svcTask.actions.forEach { it.execute(svcTask) }
        listeners.forEach { it.afterExecute(svcTask, svcTask.state) }
        service.close()

        val reportObj = RewindJson.asObject(RewindJson.parse(svcReport.readText()))
        val reportUndeclared = RewindJson.asArray(reportObj["undeclaredInputs"]).map { RewindJson.asObject(it) }
        val svcUndeclaredPaths = reportUndeclared
            .filter {
                RewindJson.asString(it["taskPath"]) == svcTask.path &&
                    RewindJson.asString(it["kind"]) == "undeclared_file_input"
            }
            .mapNotNull { RewindJson.asString(it["inputPath"]) }
            .toSet()
        assertTrue("ae01-svc-secret/secret.txt" in svcUndeclaredPaths, "$svcUndeclaredPaths")
        assertTrue("ae01-svc/file-to-dir/child.txt" in svcUndeclaredPaths, "$svcUndeclaredPaths")
        assertFalse("ae01-svc/used.txt" in svcUndeclaredPaths, "$svcUndeclaredPaths")
    }

    @Test fun `AE-GBN-02 backslash filenames containing dot-gradle or dot-rewind are not suppressed on Unix`() {
        assumeTrue(File.separatorChar == '/', "Literal backslash path components are Unix-specific")

        val used = write("src/used.txt")
        val backslashGradleSecret = write("src/.gradle\\secret.txt")
        val backslashRewindSecret = write("src/.rewind\\secret.txt")
        val backslashBuildTmpSecret = write("src/build\\tmp.txt")

        // Real excluded Gradle / Rewind / build temp directories must remain excluded.
        val realGradleCache = write(".gradle/caches/entry.bin")
        val realRewindRun = write(".rewind-rt/runs/run.json")
        val realBuildTmp = write("build/tmp/compile/tmp.txt")
        val realBuildKotlin = write("sub/build/kotlin/k.bin")
        val realBuildReports = write("build/reports/rewind/report.json")
        val realBuildRewind = write("build/rewind/meta.json")

        val task = project.tasks.register("ae02BackslashTask").get().apply {
            inputs.files(used)
            doLast {}
        }

        val traced = setOf(
            used.toPath(),
            backslashGradleSecret.toPath(),
            backslashRewindSecret.toPath(),
            backslashBuildTmpSecret.toPath(),
            realGradleCache.toPath(),
            realRewindRun.toPath(),
            realBuildTmp.toPath(),
            realBuildKotlin.toPath(),
            realBuildReports.toPath(),
            realBuildRewind.toPath()
        )
        val undeclared = findings(task, traced)
            .filter { it.kind == "undeclared_file_input" }
            .mapNotNull { it.inputPath }
            .toSet()

        assertTrue("src/.gradle\\secret.txt" in undeclared, "Expected src/.gradle\\secret.txt flagged: $undeclared")
        assertTrue("src/.rewind\\secret.txt" in undeclared, "Expected src/.rewind\\secret.txt flagged: $undeclared")
        assertTrue("src/build\\tmp.txt" in undeclared, "Expected src/build\\tmp.txt flagged: $undeclared")
        assertFalse(".gradle/caches/entry.bin" in undeclared, "$undeclared")
        assertFalse(".rewind-rt/runs/run.json" in undeclared, "$undeclared")
        assertFalse("build/tmp/compile/tmp.txt" in undeclared, "$undeclared")
        assertFalse("sub/build/kotlin/k.bin" in undeclared, "$undeclared")
        assertFalse("build/reports/rewind/report.json" in undeclared, "$undeclared")
        assertFalse("build/rewind/meta.json" in undeclared, "$undeclared")
    }

    @Test fun `AE-GBN-04 non-existent output directories classify from metadata and reconcile outputFiles vs outputDirs`() {
        val annotatedDir = root.resolve("build/ae04-annotated-dir")
        val outputsDir = root.resolve("build/ae04-outputs-dir")
        val declaredOutFile = root.resolve("build/ae04-declared-file.txt")
        assertFalse(annotatedDir.exists())
        assertFalse(outputsDir.exists())
        assertFalse(declaredOutFile.exists())

        val dirTask = project.tasks.register("ae04AnnotatedDirTask", AnnotatedOutputDirTask::class.java).get().apply {
            outDir.set(annotatedDir)
            doLast {}
        }
        val apiTask = project.tasks.register("ae04OutputsApiTask").get().apply {
            outputs.dir(outputsDir)
            outputs.file(declaredOutFile)
            doLast {}
        }

        // Pre-execution: directories do not yet exist on disk, so classification must use Gradle metadata.
        val preAnnotated = RewindCacheExplainSupport.captureTaskFingerprint(dirTask, root, root)
        assertEquals(listOf("build/ae04-annotated-dir"), preAnnotated.outputDirs)
        assertTrue(preAnnotated.outputFiles.isEmpty(), "Expected no outputFiles pre-exec: ${preAnnotated.outputFiles}")

        val preApi = RewindCacheExplainSupport.captureTaskFingerprint(apiTask, root, root)
        assertEquals(listOf("build/ae04-outputs-dir"), preApi.outputDirs)
        assertEquals(listOf("build/ae04-declared-file.txt"), preApi.outputFiles)

        // Post-execution: newly created output dirs must not duplicate into outputFiles when merged/serialized.
        annotatedDir.mkdirs()
        annotatedDir.resolve("generated.txt").writeText("a")
        outputsDir.mkdirs()
        outputsDir.resolve("item.txt").writeText("b")
        declaredOutFile.parentFile.mkdirs()
        declaredOutFile.writeText("c")

        val postAnnotated = RewindCacheExplainSupport.mergePostExecutionOutputsAndDeps(preAnnotated, dirTask, root)
        assertEquals(listOf("build/ae04-annotated-dir"), postAnnotated.outputDirs)
        assertEquals(listOf("build/ae04-annotated-dir/generated.txt"), postAnnotated.outputFiles)

        val postApi = RewindCacheExplainSupport.mergePostExecutionOutputsAndDeps(preApi, apiTask, root)
        assertEquals(listOf("build/ae04-outputs-dir"), postApi.outputDirs)
        assertEquals(
            listOf("build/ae04-declared-file.txt", "build/ae04-outputs-dir/item.txt"),
            postApi.outputFiles
        )

        // Even if an earlier snapshot misclassified a dir in outputFiles, reconciliation strips it on merge/serialize.
        val stalePre = preApi.copy(
            outputFiles = listOf("build/ae04-outputs-dir", "build/ae04-outputs-dir/", "build/ae04-declared-file.txt"),
            outputDirs = emptyList()
        )
        val mergedFromOutcomes = RewindCacheExplainSupport.mergeOutcomes(
            captured = mapOf(apiTask.path to stalePre),
            outcomes = listOf(RewindHermeticityAuditor.CacheTaskOutcome(apiTask.path, "EXECUTED", false, emptyList())),
            precomputedOutputsAndDeps = mapOf(
                apiTask.path to RewindCacheExplainSupport.TaskOutputsAndDeps(
                    outputFiles = postApi.outputFiles,
                    outputDirs = listOf("build/ae04-outputs-dir"),
                    dependsOn = emptyList()
                )
            )
        ).single()
        assertEquals(listOf("build/ae04-outputs-dir"), mergedFromOutcomes.outputDirs)
        assertEquals(
            listOf("build/ae04-declared-file.txt", "build/ae04-outputs-dir/item.txt"),
            mergedFromOutcomes.outputFiles
        )

        val serialized = RewindCacheExplainSupport.serializeFingerprintsJson(
            rootDir = root,
            requestedTasks = listOf(dirTask.path, apiTask.path),
            tasks = listOf(
                postAnnotated,
                postApi.copy(outputFiles = postApi.outputFiles + "build/ae04-outputs-dir")
            )
        )
        val fpFile = root.resolve("build/reports/rewind/ae04-fingerprints.json").apply {
            parentFile.mkdirs()
            writeText(serialized)
        }
        val parsed = RewindCacheExplainSupport.readFingerprintsFile(fpFile).associateBy { it.taskPath }
        for (fp in parsed.values) {
            assertTrue(
                fp.outputFiles.intersect(fp.outputDirs.toSet()).isEmpty(),
                "outputFiles and outputDirs must be disjoint for ${fp.taskPath}: files=${fp.outputFiles}, dirs=${fp.outputDirs}"
            )
        }
        assertEquals(listOf("build/ae04-outputs-dir"), parsed.getValue(apiTask.path).outputDirs)
        assertEquals(
            listOf("build/ae04-declared-file.txt", "build/ae04-outputs-dir/item.txt"),
            parsed.getValue(apiTask.path).outputFiles
        )

        val manifestEntry = auditor.collectTaskManifestEntry(apiTask, apiTask.state, root, includeTestReports = false)
        assertTrue(
            manifestEntry.outputFiles.keys.intersect(manifestEntry.outputDirs.toSet()).isEmpty(),
            "Manifest outputFiles and outputDirs must be disjoint: ${manifestEntry.outputFiles.keys} vs ${manifestEntry.outputDirs}"
        )
    }

    @Test fun `AF-GBN-01 preserves access-time observed read identities across post-access mutations`() {
        val allowed = write("af01/allowed.txt")
        val secretDirect = write("af01/secret-direct.txt")
        val secretViaLink = write("af01/secret-via-link.txt")
        val secretReplacedByDir = write("af01/secret-became-dir")
        val accessLink = root.resolve("af01/access-link.txt").apply { parentFile.mkdirs() }
        Files.createSymbolicLink(accessLink.toPath(), secretViaLink.toPath())

        // Also test Read-After-Write overlap survival in analyzeSerializedTaskGraphOverlaps
        val unorderedOut = write("af01/produced.txt")

        val producerTask = project.tasks.register("af01Producer").get().apply {
            outputs.file(unorderedOut)
            doLast {}
        }
        val svcReport = temp.resolve("af01-service-report.json")
        val consumerTask = project.tasks.register("af01Consumer").get().apply {
            inputs.files(allowed)
            doLast {
                RewindTaskIoObserver.recordRead(allowed.toPath())
                RewindTaskIoObserver.recordRead(secretDirect.toPath())
                RewindTaskIoObserver.recordRead(accessLink.toPath())
                RewindTaskIoObserver.recordRead(secretReplacedByDir.toPath())
                RewindTaskIoObserver.recordRead(unorderedOut.toPath())

                // Mutate filesystem AFTER reads were captured:
                // 1) Replace secretDirect with symlink -> allowed
                assertTrue(secretDirect.delete())
                Files.createSymbolicLink(secretDirect.toPath(), allowed.toPath())
                // 2) Repoint accessLink -> allowed and replace secretViaLink -> allowed
                Files.delete(accessLink.toPath())
                Files.createSymbolicLink(accessLink.toPath(), allowed.toPath())
                assertTrue(secretViaLink.delete())
                Files.createSymbolicLink(secretViaLink.toPath(), allowed.toPath())
                // 3) Replace secretReplacedByDir with a directory
                assertTrue(secretReplacedByDir.delete())
                assertTrue(secretReplacedByDir.mkdirs())
                // 4) Replace unorderedOut with symlink -> allowed
                assertTrue(unorderedOut.delete())
                Files.createSymbolicLink(unorderedOut.toPath(), allowed.toPath())
            }
        }

        val service = project.gradle.sharedServices.registerIfAbsent("auditAf01", RewindAuditService::class.java) {
            parameters.rootDir.set(root)
            parameters.reportFile.set(svcReport)
            parameters.passiveMode.set(true)
            parameters.analyzeOverlaps.set(true)
            parameters.traceTaskIo.set(true)
            parameters.maxWorkerCount.set(1)
        }.get()
        val listeners = attachServiceToMockGraph(service, listOf(producerTask, consumerTask))
        listeners.forEach { it.beforeExecute(consumerTask) }
        consumerTask.actions.forEach { it.execute(consumerTask) }
        listeners.forEach { it.afterExecute(consumerTask, consumerTask.state) }

        // Keep copies of captured observer state before close() clears it, to also verify direct auditor APIs.
        val capturedFiles = RewindTaskIoObserver.observedInputs()
        val capturedFlags = RewindTaskIoObserver.observedReadDirFlags()
        service.close()

        val reportObj = RewindJson.asObject(RewindJson.parse(svcReport.readText()))
        val reportUndeclared = RewindJson.asArray(reportObj["undeclaredInputs"])
            .map { RewindJson.asObject(it) }
            .filter { RewindJson.asString(it["kind"]) == "undeclared_file_input" }
            .mapNotNull { RewindJson.asString(it["inputPath"]) }
            .toSet()
        assertTrue("af01/secret-direct.txt" in reportUndeclared, "Lost secret-direct.txt: $reportUndeclared")
        assertTrue("af01/secret-via-link.txt" in reportUndeclared, "Lost secret-via-link.txt: $reportUndeclared")
        assertTrue("af01/secret-became-dir" in reportUndeclared, "Suppressed secret-became-dir: $reportUndeclared")
        assertFalse("af01/allowed.txt" in reportUndeclared, "$reportUndeclared")

        // Verify direct analyzeSerializedUndeclaredInputs and analyzeSerializedTaskGraphOverlaps do not re-canonicalize.
        val serializedNodes = listOf(
            RewindHermeticityAuditor.SerializedTaskMetadata(
                taskPath = producerTask.path,
                hasActions = true,
                isTest = false,
                isExcludedBuiltin = false,
                predecessors = emptyList(),
                declaredInputs = emptyList(),
                declaredOutputs = listOf(unorderedOut.absolutePath),
                classpathRoots = emptyList(),
                tempDirPath = null,
                inputPropKeys = emptyList()
            ),
            RewindHermeticityAuditor.SerializedTaskMetadata(
                taskPath = consumerTask.path,
                hasActions = true,
                isTest = false,
                isExcludedBuiltin = false,
                predecessors = emptyList(),
                declaredInputs = listOf(allowed.absolutePath),
                declaredOutputs = emptyList(),
                classpathRoots = emptyList(),
                tempDirPath = null,
                inputPropKeys = emptyList()
            )
        )
        val serFindings = auditor.analyzeSerializedUndeclaredInputs(
            nodes = serializedNodes,
            rootDir = root,
            tracedFiles = capturedFiles,
            tracedEnv = emptyMap(),
            tracedSysProps = emptyMap(),
            taskOutcomes = mapOf(consumerTask.path to RewindHermeticityAuditor.CacheTaskOutcome(consumerTask.path, "EXECUTED", false, emptyList())),
            tracedFileIsDir = capturedFlags
        )
        val serPaths = serFindings.filter { it.kind == "undeclared_file_input" }.mapNotNull { it.inputPath }.toSet()
        assertTrue("af01/secret-direct.txt" in serPaths, "$serPaths")
        assertTrue("af01/secret-via-link.txt" in serPaths, "$serPaths")
        assertTrue("af01/secret-became-dir" in serPaths, "$serPaths")

        val serOverlaps = auditor.analyzeSerializedTaskGraphOverlaps(
            nodes = serializedNodes,
            rootDir = root,
            observedInputs = capturedFiles
        )
        assertTrue(
            serOverlaps.any { it.kind == "read_write_unordered_overlap" && it.overlappingPath == "af01/produced.txt" },
            "Expected read_write_unordered_overlap preserved across post-read symlink swap: $serOverlaps"
        )

        // Forked JVM + manifest ingestion must also preserve access-time resolved paths & file-vs-dir status.
        val jar = temp.resolve("af01-tracer.jar")
        javaClass.getResourceAsStream("/rewind-io-tracer.jar")!!.use { input ->
            jar.outputStream().use { input.copyTo(it) }
        }
        val probeSrc = write("Af01Probe.java")
        probeSrc.writeText(
            """
            import java.nio.file.Files;
            import java.nio.file.Path;
            import java.nio.file.Paths;
            public class Af01Probe {
                public static void main(String[] args) throws Exception {
                    Path allowedLink = Paths.get(args[0]);
                    Path secretFile = Paths.get(args[1]);
                    Path dirReplaced = Paths.get(args[2]);
                    Path fabricatedTarget = Paths.get(args[3]);
                    Path declaredAllowed = Paths.get(args[4]);
                    Files.readAllBytes(allowedLink);
                    Files.readAllBytes(secretFile);
                    Files.readAllBytes(dirReplaced);
                    // Mutate after access, before JVM exit:
                    Files.delete(allowedLink);
                    Files.createSymbolicLink(allowedLink, fabricatedTarget);
                    Files.delete(secretFile);
                    Files.createSymbolicLink(secretFile, declaredAllowed);
                    Files.delete(dirReplaced);
                    Files.createDirectories(dirReplaced);
                }
            }
            """.trimIndent()
        )
        val compiler = javax.tools.ToolProvider.getSystemJavaCompiler()
        assertEquals(0, compiler.run(null, null, null, "-cp", jar.path, probeSrc.path))
        val forkAllowedLink = root.resolve("af01-fork/allowed-link.txt").apply { parentFile.mkdirs() }
        val forkSecret = write("af01-fork/secret.txt")
        val forkBecameDir = write("af01-fork/became-dir")
        val forkFabricated = write("af01-fork/fabricated.txt")
        Files.createSymbolicLink(forkAllowedLink.toPath(), allowed.toPath())

        val forkManifests = temp.resolve("af01-fork-io").apply { mkdirs() }
        val forkManifest = forkManifests.resolve("reader.json")
        val proc = ProcessBuilder(
            File(System.getProperty("java.home"), "bin/java").path,
            "-Xbootclasspath/a:${jar.path}",
            "-cp", root.path,
            "-Djava.nio.file.spi.DefaultFileSystemProvider=dev.rewind.gradle.tracer.RewindTaskIoFileSystemProvider",
            "-Drewind.taskIoManifest=${forkManifest.absolutePath}",
            "-Drewind.taskIoTaskPath=:af01Fork",
            "-Drewind.taskIoInvocationId=inv-af01",
            "Af01Probe",
            forkAllowedLink.absolutePath,
            forkSecret.absolutePath,
            forkBecameDir.absolutePath,
            forkFabricated.absolutePath,
            allowed.absolutePath
        ).directory(root).redirectErrorStream(true).start()
        val procOut = proc.inputStream.bufferedReader().readText()
        assertEquals(0, proc.waitFor(), procOut)

        val forkTask = project.tasks.register("af01Fork").get().apply {
            inputs.files(allowed, forkAllowedLink)
            doLast {}
        }
        val ingested = auditor.ingestTaskIoManifests(listOf(forkManifests), root, expectedInvocationId = "inv-af01")
        val forkFindings = auditor.analyzeUndeclaredInputs(
            tasks = listOf(forkTask),
            rootDir = root,
            tracedFiles = ingested.filesByTask,
            tracedEnv = ingested.envByTask,
            tracedSysProps = ingested.sysPropsByTask,
            taskOutcomes = mapOf(forkTask.path to RewindHermeticityAuditor.CacheTaskOutcome(forkTask.path, "EXECUTED", false, emptyList())),
            tracedFileIsDir = ingested.fileIsDirByTask
        ).filter { it.kind == "undeclared_file_input" }.mapNotNull { it.inputPath }.toSet()

        assertTrue("af01-fork/secret.txt" in forkFindings, "Lost af01-fork/secret.txt: $forkFindings")
        assertTrue("af01-fork/became-dir" in forkFindings, "Suppressed af01-fork/became-dir: $forkFindings")
        assertFalse("af01-fork/fabricated.txt" in forkFindings, "Must not fabricate post-access link target: $forkFindings")
    }

    @Test fun `AF-GBN-03 scopes forked manifests by invocationId and excludes non-executed task observations`() {
        val allowed = write("af03/allowed.txt")
        val secret = write("af03/secret.txt")
        val ioDir = temp.resolve("af03-io").apply { mkdirs() }
        ioDir.resolve("stale-no-inv-pid1.json").writeText(
            """{"taskPath":":taskA","readFiles":["${secret.absolutePath}"],"readEntries":[{"path":"${secret.absolutePath}","isDirectory":false}]}"""
        )
        ioDir.resolve("stale-wrong-inv-pid2.json").writeText(
            """{"taskPath":":taskA","invocationId":"old-inv","readFiles":["${secret.absolutePath}"],"readEntries":[{"path":"${secret.absolutePath}","isDirectory":false}]}"""
        )
        ioDir.resolve("fresh-pid3.json").writeText(
            """{"taskPath":":taskB","invocationId":"cur-inv","readFiles":["${secret.absolutePath}"],"readEntries":[{"path":"${secret.absolutePath}","isDirectory":false}]}"""
        )

        val ingested = auditor.ingestTaskIoManifests(listOf(ioDir), root, expectedInvocationId = "cur-inv")
        assertFalse(":taskA" in ingested.filesByTask, "Stale/missing invocationId manifest must be rejected: ${ingested.filesByTask}")
        assertTrue(":taskB" in ingested.filesByTask, "Matching invocationId manifest must be accepted: ${ingested.filesByTask}")

        // Direct live & serialized analyzers must exclude SKIPPED, UP-TO-DATE, FROM-CACHE, NO-SOURCE observations.
        val taskA = project.tasks.register("taskA").get().apply {
            inputs.files(allowed)
            doLast {}
        }
        val nodes = listOf(
            RewindHermeticityAuditor.SerializedTaskMetadata(
                taskPath = taskA.path,
                hasActions = true,
                isTest = false,
                isExcludedBuiltin = false,
                predecessors = emptyList(),
                declaredInputs = listOf(allowed.absolutePath),
                declaredOutputs = emptyList(),
                classpathRoots = emptyList(),
                tempDirPath = null,
                inputPropKeys = emptyList()
            )
        )
        for (nonExecutedOutcome in listOf("SKIPPED", "UP-TO-DATE", "FROM-CACHE", "NO-SOURCE")) {
            val outcomes = mapOf(
                taskA.path to RewindHermeticityAuditor.CacheTaskOutcome(taskA.path, nonExecutedOutcome, false, emptyList())
            )
            val live = auditor.analyzeUndeclaredInputs(
                tasks = listOf(taskA),
                rootDir = root,
                tracedFiles = mapOf(taskA.path to setOf(secret.toPath())),
                tracedEnv = mapOf(taskA.path to setOf("STALE_ENV")),
                tracedSysProps = mapOf(taskA.path to setOf("stale.prop")),
                taskOutcomes = outcomes
            )
            assertTrue(live.isEmpty(), "Expected no findings for $nonExecutedOutcome task in live mode, got: $live")

            val serialized = auditor.analyzeSerializedUndeclaredInputs(
                nodes = nodes,
                rootDir = root,
                tracedFiles = mapOf(taskA.path to setOf(secret.toPath())),
                tracedEnv = mapOf(taskA.path to setOf("STALE_ENV")),
                tracedSysProps = mapOf(taskA.path to setOf("stale.prop")),
                taskOutcomes = outcomes
            )
            assertTrue(serialized.isEmpty(), "Expected no findings for $nonExecutedOutcome task in CC mode, got: $serialized")
        }

        // End-to-end GradleRunner with JavaExec, SKIPPED, NO-SOURCE, UP-TO-DATE, and --configuration-cache.
        val e2eDir = temp.resolve("af03-e2e").apply { mkdirs() }
        e2eDir.resolve("settings.gradle.kts").writeText("rootProject.name = \"af03-e2e\"\n")
        e2eDir.resolve("src/main/java/demo/App.java").apply {
            parentFile.mkdirs()
            writeText(
                """
                package demo;
                import java.nio.file.Files;
                import java.nio.file.Paths;
                public class App {
                    public static void main(String[] args) throws Exception {
                        for (String arg : args) {
                            Files.readAllBytes(Paths.get(arg));
                        }
                    }
                }
                """.trimIndent()
            )
        }
        val e2eAllowed = e2eDir.resolve("allowed.txt").apply { writeText("ok\n") }
        val e2eSecret = e2eDir.resolve("secret.txt").apply { writeText("secret\n") }
        e2eDir.resolve("build.gradle.kts").writeText(
            """
            import org.gradle.api.DefaultTask
            import org.gradle.api.file.ConfigurableFileCollection
            import org.gradle.api.tasks.InputFiles
            import org.gradle.api.tasks.OutputFile
            import org.gradle.api.tasks.SkipWhenEmpty
            import org.gradle.api.tasks.TaskAction
            import org.gradle.api.tasks.JavaExec

            plugins {
                java
                id("dev.rewind.jvm")
            }

            abstract class NoSourceTask : DefaultTask() {
                @get:InputFiles
                @get:SkipWhenEmpty
                abstract val sources: ConfigurableFileCollection
                @TaskAction
                fun run() {}
            }

            val readerExec by tasks.registering(JavaExec::class) {
                val outFile = layout.buildDirectory.file("out.txt")
                dependsOn("classes")
                classpath = sourceSets["main"].runtimeClasspath
                mainClass.set("demo.App")
                inputs.file("${e2eAllowed.invariantSeparatorsPath}")
                outputs.file(outFile)
                args("${e2eSecret.invariantSeparatorsPath}")
                doLast {
                    outFile.get().asFile.apply { parentFile.mkdirs(); writeText("done") }
                }
            }

            val skippedTask by tasks.registering {
                onlyIf { false }
                doLast {}
            }

            val noSourceTask by tasks.registering(NoSourceTask::class) {
                // empty sources -> NO-SOURCE
            }
            """.trimIndent()
        )

        // Pre-compile classes so build/classes/java/main already exists before CC store.
        org.gradle.testkit.runner.GradleRunner.create()
            .withProjectDir(e2eDir)
            .withPluginClasspath()
            .withArguments("classes")
            .build()

        // Build 1: store configuration cache + execute :readerExec
        org.gradle.testkit.runner.GradleRunner.create()
            .withProjectDir(e2eDir)
            .withPluginClasspath()
            .withArguments(
                "readerExec",
                "skippedTask",
                "noSourceTask",
                "--configuration-cache",
                "-Prewind.traceTaskIo=true",
                "-Prewind.failOnHermeticityViolation=false"
            )
            .build()

        val reportFile = e2eDir.resolve("build/reports/rewind/hermeticity-report.json")
        val r1 = RewindJson.asObject(RewindJson.parse(reportFile.readText()))
        val r1Undeclared = RewindJson.asArray(r1["undeclaredInputs"]).map { RewindJson.asObject(it) }
        val taskIoDir = e2eDir.resolve("build/reports/rewind/task-io")
        assertTrue(
            r1Undeclared.any {
                RewindJson.asString(it["taskPath"]) == ":readerExec" &&
                    RewindJson.asString(it["kind"]) == "undeclared_file_input" &&
                    RewindJson.asString(it["inputPath"]) == "secret.txt"
            },
            "Build 1 should flag :readerExec undeclared secret.txt under CC: $r1Undeclared"
        )
        val mergedManifest = taskIoDir.resolve("${RewindPlugin.sanitizeTaskPathForFile(":readerExec")}.json")
        assertTrue(mergedManifest.isFile, "Expected merged manifest for :readerExec")
        val mergedObj = RewindJson.asObject(RewindJson.parse(mergedManifest.readText()))
        val firstInvId = RewindJson.asString(mergedObj["invocationId"])
        assertTrue(!firstInvId.isNullOrBlank(), "Merged manifest must record non-blank invocationId: $mergedObj")

        // Plant stale manifests for :skippedTask and :noSourceTask alongside Build 1's stale :readerExec manifest.
        taskIoDir.resolve("stale-skipped.json").writeText(
            """{"taskPath":":skippedTask","invocationId":"$firstInvId","readFiles":["${e2eSecret.absolutePath}"],"readEntries":[{"path":"${e2eSecret.absolutePath}","isDirectory":false}]}"""
        )
        taskIoDir.resolve("stale-nosource.json").writeText(
            """{"taskPath":":noSourceTask","readEnv":["STALE_NOSOURCE_ENV"],"observedInputs":["${e2eSecret.absolutePath}"]}"""
        )

        // Build 2: CC hit, :readerExec is UP-TO-DATE, :skippedTask is SKIPPED, :noSourceTask is NO-SOURCE.
        val build2 = org.gradle.testkit.runner.GradleRunner.create()
            .withProjectDir(e2eDir)
            .withPluginClasspath()
            .withArguments(
                "readerExec",
                "skippedTask",
                "noSourceTask",
                "--configuration-cache",
                "-Prewind.traceTaskIo=true",
                "-Prewind.failOnHermeticityViolation=false"
            )
            .build()
        assertTrue(build2.output.contains("Reusing configuration cache"), "Expected CC reuse on Build 2:\n${build2.output}")

        val r2 = RewindJson.asObject(RewindJson.parse(reportFile.readText()))
        val r2Undeclared = RewindJson.asArray(r2["undeclaredInputs"]).map { RewindJson.asObject(it) }
        assertTrue(
            r2Undeclared.none {
                RewindJson.asString(it["taskPath"]) in setOf(":readerExec", ":skippedTask", ":noSourceTask")
            },
            "Build 2 UP-TO-DATE / SKIPPED / NO-SOURCE tasks must exclude stale observations: $r2Undeclared"
        )

        // Build 3: CC hit + --rerun-tasks executes :readerExec again and produces a fresh invocationId.
        org.gradle.testkit.runner.GradleRunner.create()
            .withProjectDir(e2eDir)
            .withPluginClasspath()
            .withArguments(
                "readerExec",
                "--rerun-tasks",
                "--configuration-cache",
                "-Prewind.traceTaskIo=true",
                "-Prewind.failOnHermeticityViolation=false"
            )
            .build()
        val thirdInvId = RewindJson.asString(RewindJson.asObject(RewindJson.parse(mergedManifest.readText()))["invocationId"])
        assertTrue(!thirdInvId.isNullOrBlank() && thirdInvId != firstInvId, "Expected new invocationId on Build 3 CC hit ($firstInvId vs $thirdInvId)")
        val r3 = RewindJson.asObject(RewindJson.parse(reportFile.readText()))
        val r3Undeclared = RewindJson.asArray(r3["undeclaredInputs"]).map { RewindJson.asObject(it) }
        assertTrue(
            r3Undeclared.any {
                RewindJson.asString(it["taskPath"]) == ":readerExec" &&
                    RewindJson.asString(it["inputPath"]) == "secret.txt"
            },
            "Build 3 rerun under CC hit must flag :readerExec secret.txt: $r3Undeclared"
        )
    }

    @Test fun `AF-GBN-04 post-execution outputDir enumeration is authoritative and drops deleted pre-execution descendants`() {
        val outDir = root.resolve("build/af04-out").apply { mkdirs() }
        val staleDescendant = outDir.resolve("stale-pre.txt").apply { writeText("stale") }
        val freshDescendant = outDir.resolve("fresh-post.txt")

        val task = project.tasks.register("af04SyncTask").get().apply {
            outputs.dir(outDir)
            doLast {
                assertTrue(staleDescendant.delete())
                freshDescendant.writeText("fresh")
            }
        }

        // Direct mergePostExecutionOutputsAndDeps check
        val preFp = RewindCacheExplainSupport.captureTaskFingerprint(task, root, root)
        assertTrue("build/af04-out/stale-pre.txt" in preFp.outputFiles, "${preFp.outputFiles}")
        val preMetadata = RewindCacheExplainSupport.collectTaskOutputsAndDependencies(task, root)

        task.actions.forEach { it.execute(task) }

        val postFp = RewindCacheExplainSupport.mergePostExecutionOutputsAndDeps(preFp, task, root)
        assertEquals(listOf("build/af04-out"), postFp.outputDirs)
        assertEquals(listOf("build/af04-out/fresh-post.txt"), postFp.outputFiles)

        // Direct mergeOutcomes check when whenReady precomputed metadata still holds deleted pre-exec descendant
        val mergedOutcomes = RewindCacheExplainSupport.mergeOutcomes(
            captured = mapOf(task.path to postFp),
            outcomes = listOf(RewindHermeticityAuditor.CacheTaskOutcome(task.path, "EXECUTED", false, emptyList())),
            precomputedOutputsAndDeps = mapOf(task.path to preMetadata)
        ).single()
        assertEquals(listOf("build/af04-out"), mergedOutcomes.outputDirs)
        assertEquals(listOf("build/af04-out/fresh-post.txt"), mergedOutcomes.outputFiles)

        // End-to-end RewindAuditService explainCache run
        val e2eDir = temp.resolve("af04-e2e").apply { mkdirs() }
        val e2eOutDir = e2eDir.resolve("build/gen").apply { mkdirs() }
        e2eOutDir.resolve("deleted-before.txt").writeText("old")
        e2eDir.resolve("settings.gradle.kts").writeText("rootProject.name = \"af04-e2e\"\n")
        e2eDir.resolve("build.gradle.kts").writeText(
            """
            plugins {
                id("dev.rewind.jvm")
            }
            val gen by tasks.registering {
                val outDir = layout.buildDirectory.dir("gen")
                outputs.dir(outDir)
                doLast {
                    val dir = outDir.get().asFile
                    dir.resolve("deleted-before.txt").delete()
                    dir.resolve("created-after.txt").writeText("new")
                }
            }
            """.trimIndent()
        )
        org.gradle.testkit.runner.GradleRunner.create()
            .withProjectDir(e2eDir)
            .withPluginClasspath()
            .withArguments("gen", "-Prewind.explainCache=true")
            .build()

        val fps = RewindCacheExplainSupport.readFingerprintsFile(
            e2eDir.resolve("build/reports/rewind/cache-fingerprints.json")
        ).associateBy { it.taskPath }
        val genFp = fps.getValue(":gen")
        assertEquals(listOf("build/gen"), genFp.outputDirs)
        assertEquals(listOf("build/gen/created-after.txt"), genFp.outputFiles)
    }
}
