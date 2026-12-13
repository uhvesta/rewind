package dev.rewind.gradle

import org.gradle.api.Project
import org.gradle.api.file.DirectoryProperty
import org.gradle.api.file.RegularFileProperty
import org.gradle.api.provider.Property
import org.gradle.testfixtures.ProjectBuilder
import org.gradle.testkit.runner.GradleRunner
import org.gradle.testkit.runner.TaskOutcome
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNotNull
import org.junit.jupiter.api.Assertions.assertNull
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import java.io.File

class Wave34SnapshotAndRepoAuditTest {

    @Suppress("UNCHECKED_CAST")
    private fun configureSnapshotServiceParams(
        params: Any,
        alwaysOnMode: Boolean,
        explainCacheMode: Boolean,
        project: Project,
        attributionFile: File
    ) {
        val buildDir = project.layout.buildDirectory.get().asFile
        for (method in params.javaClass.methods) {
            if (method.parameterCount != 0) continue
            val target = runCatching { method.invoke(params) }.getOrNull() ?: continue
            when (method.name) {
                "getAlwaysOnMode", "getAlwaysOn" ->
                    (target as? Property<Boolean>)?.set(alwaysOnMode)
                "getExplainCacheMode", "getExplainCache" ->
                    (target as? Property<Boolean>)?.set(explainCacheMode)
                "getAttributionFile", "getReportFile", "getOutputFile" ->
                    (target as? RegularFileProperty)?.set(attributionFile)
                "getAttributionFilePath", "getReportFilePath", "getOutputFilePath" ->
                    (target as? Property<String>)?.set(attributionFile.absolutePath)
                "getBuildDir", "getBuildDirectory" ->
                    (target as? DirectoryProperty)?.set(buildDir)
                "getBuildDirPath" ->
                    (target as? Property<String>)?.set(buildDir.absolutePath)
                "getRootDir", "getProjectDir" ->
                    (target as? DirectoryProperty)?.set(project.projectDir)
                "getRootDirPath", "getProjectDirPath" ->
                    (target as? Property<String>)?.set(project.projectDir.absolutePath)
            }
        }
    }

    private fun parseTaskOrderPaths(orderFile: File): List<String> {
        assertTrue(orderFile.isFile, "Expected task-order.txt at ${orderFile.absolutePath}")
        return orderFile.readLines()
            .map { it.trim() }
            .filter { it.isNotEmpty() && !it.startsWith("#") }
            .mapNotNull { line -> line.split('\t').firstOrNull()?.trim() }
    }

    private fun collectTaskJsonObjects(node: Any?, taskPath: String, out: MutableList<Map<String, Any?>>) {
        when (node) {
            is Map<*, *> -> {
                val obj = RewindJson.asObject(node)
                if (RewindJson.asString(obj["taskPath"]) == taskPath) {
                    out.add(obj)
                }
                val keyed = obj[taskPath]
                if (keyed is Map<*, *>) {
                    out.add(RewindJson.asObject(keyed))
                }
                for (value in obj.values) {
                    collectTaskJsonObjects(value, taskPath, out)
                }
            }
            is List<*> -> {
                for (item in node) {
                    collectTaskJsonObjects(item, taskPath, out)
                }
            }
        }
    }

    @Test
    fun `RewindSnapshotInputsListener diff attribution pinpoints exact property, file, and classloader hash changes`() {
        assertNull(RewindSnapshotInputsListener.bytesToHex(null))
        assertEquals("0aff00", RewindSnapshotInputsListener.bytesToHex(byteArrayOf(0x0a, 0xff.toByte(), 0x00)))

        val baseline = TaskInputSnapshotRecord(
            taskPath = ":app:compileJava",
            buildCacheKeyHex = "cache-key-0001",
            classLoaderHashHex = "cl-hash-old",
            actionClassLoaderHashesHex = listOf("act-cl-1"),
            actionClassNames = listOf("org.gradle.api.tasks.compile.JavaCompile"),
            inputValueHashesHex = mapOf("mode" to "hash-dev"),
            inputFileProperties = mapOf(
                "sources" to SnapshotInputFileProperty(
                    propertyName = "sources",
                    normalizationStrategy = "RELATIVE_PATH",
                    propertyHashHex = "prop-sources-old",
                    files = listOf(SnapshotInputFileEntry(path = "src/Main.java", hashHex = "file-main-old"))
                )
            ),
            unknownClassLoaderProperties = emptyList(),
            outputPropertyNames = listOf("destinationDirectory"),
            capturedAtEpochMs = 1_700_000_000_000L
        )

        val current = TaskInputSnapshotRecord(
            taskPath = ":app:compileJava",
            buildCacheKeyHex = "cache-key-0002",
            classLoaderHashHex = "cl-hash-new",
            actionClassLoaderHashesHex = listOf("act-cl-1"),
            actionClassNames = listOf("org.gradle.api.tasks.compile.JavaCompile"),
            inputValueHashesHex = mapOf("mode" to "hash-prod", "env" to "hash-ci"),
            inputFileProperties = mapOf(
                "sources" to SnapshotInputFileProperty(
                    propertyName = "sources",
                    normalizationStrategy = "RELATIVE_PATH",
                    propertyHashHex = "prop-sources-new",
                    files = listOf(SnapshotInputFileEntry(path = "src/Main.java", hashHex = "file-main-new"))
                )
            ),
            unknownClassLoaderProperties = emptyList(),
            outputPropertyNames = listOf("destinationDirectory"),
            capturedAtEpochMs = 1_700_000_001_000L
        )

        val attribution = RewindSnapshotInputsListener.diffSnapshots(baseline, current)
        assertEquals(":app:compileJava", attribution.taskPath)
        assertEquals("EXECUTED", attribution.outcome)
        assertTrue(attribution.buildCacheKeyChanged)
        assertEquals("cache-key-0001", attribution.previousBuildCacheKey)
        assertEquals("cache-key-0002", attribution.currentBuildCacheKey)
        assertTrue(attribution.summary.isNotBlank())

        val changes = attribution.changes
        assertTrue(
            changes.any {
                it.category == "build_cache_key" &&
                    it.changeKind == "changed" &&
                    it.previousHash == "cache-key-0001" &&
                    it.currentHash == "cache-key-0002"
            },
            "Expected build_cache_key change in $changes"
        )
        assertTrue(
            changes.any {
                it.category == "implementation_classloader" &&
                    it.changeKind == "changed" &&
                    it.previousHash == "cl-hash-old" &&
                    it.currentHash == "cl-hash-new"
            },
            "Expected implementation_classloader change in $changes"
        )
        assertTrue(
            changes.any {
                it.category == "input_value_property" &&
                    it.key == "mode" &&
                    it.changeKind == "changed" &&
                    it.previousHash == "hash-dev" &&
                    it.currentHash == "hash-prod"
            },
            "Expected input_value_property change for 'mode' in $changes"
        )
        assertTrue(
            changes.any {
                it.category == "input_value_property" &&
                    it.key == "env" &&
                    it.changeKind == "added" &&
                    it.previousHash == null &&
                    it.currentHash == "hash-ci"
            },
            "Expected input_value_property addition for 'env' in $changes"
        )
        assertTrue(
            changes.any {
                it.category == "input_file_property" &&
                    it.key == "sources" &&
                    it.changeKind == "changed" &&
                    it.previousHash == "prop-sources-old" &&
                    it.currentHash == "prop-sources-new"
            },
            "Expected input_file_property change for 'sources' in $changes"
        )
        assertTrue(
            changes.any {
                it.category == "input_file" &&
                    (it.key == "src/Main.java" || it.key == "sources:src/Main.java" || it.key == "sources/src/Main.java") &&
                    it.changeKind == "changed" &&
                    it.previousHash == "file-main-old" &&
                    it.currentHash == "file-main-new"
            },
            "Expected input_file change for 'src/Main.java' in $changes"
        )
    }

    @Test
    fun `RewindSnapshotInputsBuildService captures snapshots in memory with zero disk writes on pass and writes attribution on failure or cache miss`(
        @TempDir tempDir: File
    ) {
        val passDir = File(tempDir, "pass").apply { mkdirs() }
        val passProject = ProjectBuilder.builder().withProjectDir(passDir).build()
        val passAttributionFile = File(
            passProject.layout.buildDirectory.get().asFile,
            RewindSnapshotInputsListener.ATTRIBUTION_REL_PATH
        )

        val passService = passProject.gradle.sharedServices.registerIfAbsent(
            "snapshotPassService",
            RewindSnapshotInputsBuildService::class.java
        ) {
            configureSnapshotServiceParams(
                params = parameters,
                alwaysOnMode = true,
                explainCacheMode = false,
                project = passProject,
                attributionFile = passAttributionFile
            )
        }.get()

        val upToDateRecord = TaskInputSnapshotRecord(
            taskPath = ":genTask",
            buildCacheKeyHex = "cache-pass-1",
            classLoaderHashHex = "cl-pass-1",
            actionClassLoaderHashesHex = emptyList(),
            actionClassNames = listOf("GenTask"),
            inputValueHashesHex = mapOf("mode" to "val-dev"),
            inputFileProperties = emptyMap(),
            unknownClassLoaderProperties = emptyList(),
            outputPropertyNames = listOf("outFile")
        )
        passService.recordSnapshot(upToDateRecord)
        assertEquals(upToDateRecord, passService.snapshotFor(":genTask"))
        assertEquals(mapOf(":genTask" to upToDateRecord), passService.capturedSnapshots())
        passService.recordTaskOutcome(":genTask", "UP-TO-DATE", failed = false)
        (passService as AutoCloseable).close()

        assertFalse(passAttributionFile.exists(), "Zero disk writes expected on pass at ${passAttributionFile.absolutePath}")
        assertFalse(
            File(passDir, RewindSnapshotInputsListener.ATTRIBUTION_REL_PATH).exists(),
            "Zero disk writes expected in project root on pass"
        )

        val failDir = File(tempDir, "fail").apply { mkdirs() }
        val failProject = ProjectBuilder.builder().withProjectDir(failDir).build()
        val failAttributionFile = File(
            failProject.layout.buildDirectory.get().asFile,
            RewindSnapshotInputsListener.ATTRIBUTION_REL_PATH
        )

        val failService = failProject.gradle.sharedServices.registerIfAbsent(
            "snapshotFailService",
            RewindSnapshotInputsBuildService::class.java
        ) {
            configureSnapshotServiceParams(
                params = parameters,
                alwaysOnMode = true,
                explainCacheMode = false,
                project = failProject,
                attributionFile = failAttributionFile
            )
        }.get()

        val baseline = TaskInputSnapshotRecord(
            taskPath = ":genTask",
            buildCacheKeyHex = "cache-base-1",
            classLoaderHashHex = "cl-old-1",
            actionClassLoaderHashesHex = emptyList(),
            actionClassNames = listOf("GenTask"),
            inputValueHashesHex = mapOf("mode" to "val-dev"),
            inputFileProperties = emptyMap(),
            unknownClassLoaderProperties = emptyList(),
            outputPropertyNames = listOf("outFile")
        )
        val mutated = baseline.copy(
            buildCacheKeyHex = "cache-new-2",
            classLoaderHashHex = "cl-new-2",
            inputValueHashesHex = mapOf("mode" to "val-prod")
        )
        failService.setBaselineSnapshots(mapOf(":genTask" to baseline))
        failService.recordSnapshot(mutated)
        failService.recordTaskOutcome(":genTask", "FAILED", failed = true)
        (failService as AutoCloseable).close()

        assertTrue(failAttributionFile.isFile, "Expected attribution JSON at ${failAttributionFile.absolutePath}")
        val rawJson = failAttributionFile.readText()
        val root = RewindJson.asObject(RewindJson.parse(rawJson))
        assertEquals(RewindSnapshotInputsListener.SCHEMA_VERSION, RewindJson.asString(root["schemaVersion"]))
        assertTrue(rawJson.contains(":genTask"), "Expected :genTask in attribution JSON:\n$rawJson")
        assertTrue(rawJson.contains("mode"), "Expected changed property key 'mode' in attribution JSON:\n$rawJson")
        assertTrue(rawJson.contains("cl-new-2"), "Expected changed classloader hash 'cl-new-2' in attribution JSON:\n$rawJson")
        assertTrue(rawJson.contains("implementation_classloader"), "Expected implementation_classloader change:\n$rawJson")
        assertTrue(rawJson.contains("input_value_property"), "Expected input_value_property change:\n$rawJson")
    }

    @Test
    fun `Gradle TestKit end-to-end RewindSnapshotInputsListener captures real Gradle SnapshotTaskInputsBuildOperationType with zero disk writes on pass and emits attribution on failure`(
        @TempDir projectDir: File
    ) {
        File(projectDir, "settings.gradle.kts").writeText(
            """
            rootProject.name = "snapshot-inputs-e2e"
            buildCache {
                local {
                    directory = file("local-build-cache")
                }
            }
            """.trimIndent()
        )
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                id("dev.rewind.jvm")
            }

            val genOut = layout.buildDirectory.file("generated/out.txt")
            val modeProp = providers.gradleProperty("genMode").orElse("dev")

            tasks.register("genTask") {
                inputs.property("mode", modeProp)
                outputs.file(genOut)
                outputs.cacheIf { true }
                doLast {
                    val out = genOut.get().asFile
                    out.parentFile.mkdirs()
                    out.writeText("mode=${'$'}{modeProp.get()}\n")
                }
            }

            val shouldFailProp = providers.gradleProperty("shouldFail").map { it == "true" }.orElse(false)
            tasks.register("failTask") {
                doLast {
                    if (shouldFailProp.get()) {
                        throw GradleException("intentional build failure for snapshot attribution")
                    }
                }
            }
            """.trimIndent()
        )

        val attributionFile = File(projectDir, "build/${RewindSnapshotInputsListener.ATTRIBUTION_REL_PATH}")

        val passResult = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("genTask", "--build-cache", "--max-workers=2")
            .build()
        assertEquals(TaskOutcome.SUCCESS, passResult.task(":genTask")?.outcome)
        assertFalse(
            attributionFile.exists(),
            "Expected zero disk writes on clean pass, found ${attributionFile.absolutePath}"
        )

        val failResult = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments("genTask", "failTask", "-PshouldFail=true", "-PgenMode=prod", "--build-cache", "--max-workers=2")
            .buildAndFail()
        assertEquals(TaskOutcome.FAILED, failResult.task(":failTask")?.outcome)
        assertTrue(attributionFile.isFile, "Expected attribution JSON on failure at ${attributionFile.absolutePath}")

        val jsonText = attributionFile.readText()
        val parsed = RewindJson.asObject(RewindJson.parse(jsonText))
        assertEquals(RewindSnapshotInputsListener.SCHEMA_VERSION, RewindJson.asString(parsed["schemaVersion"]))

        val genTaskObjects = ArrayList<Map<String, Any?>>()
        collectTaskJsonObjects(parsed, ":genTask", genTaskObjects)
        assertTrue(genTaskObjects.isNotEmpty(), "Expected :genTask entry in attribution JSON:\n$jsonText")

        val hasBuildCacheKey = genTaskObjects.any { obj ->
            !RewindJson.asString(obj["buildCacheKeyHex"]).isNullOrBlank() ||
                !RewindJson.asString(obj["currentBuildCacheKey"]).isNullOrBlank()
        }
        assertTrue(hasBuildCacheKey, "Expected captured buildCacheKeyHex for :genTask in:\n$jsonText")

        val hasInputValueMode = genTaskObjects.any { obj ->
            val valueHashes = RewindJson.asObject(obj["inputValueHashesHex"])
            valueHashes.containsKey("mode") && !RewindJson.asString(valueHashes["mode"]).isNullOrBlank()
        }
        assertTrue(hasInputValueMode, "Expected captured inputValueHashesHex['mode'] for :genTask in:\n$jsonText")
    }

    @Test
    fun `SNAPSHOT, dynamic version ranges, and unscoped multi-repo shadowing detection with zero false positives for exclusiveContent and content scoping`(
        @TempDir tempDir: File
    ) {
        val dirtyProject = ProjectBuilder.builder().withProjectDir(File(tempDir, "dirty")).build()
        dirtyProject.configurations.create("deps").apply {
            isCanBeResolved = true
        }
        dirtyProject.dependencies.add("deps", "com.example:snap:1.0.0-SNAPSHOT")
        dirtyProject.dependencies.add("deps", "com.example:plus:1.+")
        dirtyProject.dependencies.add("deps", "com.example:range:[1.0,2.0)")
        dirtyProject.dependencies.add("deps", "com.example:latest:latest.release")
        dirtyProject.dependencies.add("deps", "com.example:pinned:1.2.3")
        dirtyProject.dependencies.add("deps", "com.example:semver:1.2.3+build.4")

        dirtyProject.repositories.mavenCentral()
        dirtyProject.repositories.maven {
            name = "customRemote"
            url = dirtyProject.uri("https://repo.example.com/maven")
        }

        val dirtyLeaks = RewindHermeticityAuditor.collectProjectConfigLeaks(dirtyProject)
        assertTrue(
            dirtyLeaks.any {
                it.kind == "snapshot_dependency_version" &&
                    it.dependency == "com.example:snap:1.0.0-SNAPSHOT"
            },
            "Expected snapshot_dependency_version for com.example:snap:1.0.0-SNAPSHOT in $dirtyLeaks"
        )
        assertTrue(
            dirtyLeaks.any {
                it.kind == "dynamic_dependency_version" &&
                    it.dependency == "com.example:plus:1.+"
            },
            "Expected dynamic_dependency_version for 1.+ in $dirtyLeaks"
        )
        assertTrue(
            dirtyLeaks.any {
                it.kind == "dynamic_dependency_version" &&
                    it.dependency == "com.example:range:[1.0,2.0)"
            },
            "Expected dynamic_dependency_version for [1.0,2.0) in $dirtyLeaks"
        )
        assertTrue(
            dirtyLeaks.any {
                it.kind == "dynamic_dependency_version" &&
                    it.dependency == "com.example:latest:latest.release"
            },
            "Expected dynamic_dependency_version for latest.release in $dirtyLeaks"
        )
        assertTrue(
            dirtyLeaks.none {
                it.dependency?.startsWith("com.example:pinned:") == true ||
                    it.dependency?.startsWith("com.example:semver:") == true
            },
            "Did not expect pinned or semver build metadata versions to be flagged in $dirtyLeaks"
        )

        val multiRepoLeaks = dirtyLeaks.filter { it.kind == "unscoped_multi_repo_shadowing" }
        assertTrue(multiRepoLeaks.isNotEmpty(), "Expected unscoped_multi_repo_shadowing in $dirtyLeaks")
        assertTrue(
            multiRepoLeaks.any { it.remediation.contains("exclusiveContent") },
            "Expected remediation mentioning exclusiveContent in $multiRepoLeaks"
        )

        val cleanProject1 = ProjectBuilder.builder().withProjectDir(File(tempDir, "clean-exclusive")).build()
        cleanProject1.configurations.create("deps").apply {
            isCanBeResolved = true
        }
        cleanProject1.dependencies.add("deps", "com.example:pinned:1.2.3")
        cleanProject1.repositories.mavenCentral()
        cleanProject1.repositories.exclusiveContent {
            forRepository {
                cleanProject1.repositories.maven {
                    url = cleanProject1.uri("https://repo.example.com/maven")
                }
            }
            filter {
                includeGroup("com.example")
            }
        }

        val clean1Leaks = RewindHermeticityAuditor.collectProjectConfigLeaks(cleanProject1)
        assertTrue(clean1Leaks.none { it.kind == "unscoped_multi_repo_shadowing" }, "Unexpected shadowing in $clean1Leaks")
        assertTrue(clean1Leaks.none { it.kind == "snapshot_dependency_version" }, "Unexpected snapshot in $clean1Leaks")
        assertTrue(clean1Leaks.none { it.kind == "dynamic_dependency_version" }, "Unexpected dynamic in $clean1Leaks")
        assertTrue(RewindHermeticityAuditor.collectUnscopedMultiRepoShadowingLeaks(cleanProject1).isEmpty())
        assertTrue(RewindHermeticityAuditor.collectDynamicDependencyLeaks(cleanProject1).isEmpty())

        val cleanProject2 = ProjectBuilder.builder().withProjectDir(File(tempDir, "clean-content")).build()
        cleanProject2.repositories.mavenCentral()
        cleanProject2.repositories.maven {
            url = cleanProject2.uri("https://repo.example.com/maven")
            content {
                includeGroup("com.example")
            }
        }

        val clean2Leaks = RewindHermeticityAuditor.collectProjectConfigLeaks(cleanProject2)
        assertTrue(clean2Leaks.none { it.kind == "unscoped_multi_repo_shadowing" }, "Unexpected shadowing in $clean2Leaks")
        assertTrue(RewindHermeticityAuditor.collectUnscopedMultiRepoShadowingLeaks(cleanProject2).isEmpty())

        assertTrue(RewindHermeticityAuditor.isVersionRange("[1.0,2.0)"))
        assertTrue(RewindHermeticityAuditor.isVersionRange("[1.0,)"))
        assertFalse(RewindHermeticityAuditor.isVersionRange("[1.0]"))
        assertFalse(RewindHermeticityAuditor.isVersionRange("1.2.3+build.4"))
    }

    @Test
    fun `RewindPlugin wires RewindIsolatedOrderGateService cleanly when isolatedOrderGate is active without allprojects`(
        @TempDir projectDir: File
    ) {
        val unitProbe = ProjectBuilder.builder().withProjectDir(File(projectDir, "probe")).build()
        assertFalse(RewindPlugin.isIsolatedOrderGateEnabled(unitProbe))
        unitProbe.extensions.extraProperties.set("rewind.isolatedOrderGate", "true")
        assertTrue(RewindPlugin.isIsolatedOrderGateEnabled(unitProbe))

        File(projectDir, "settings.gradle.kts").writeText(
            """
            rootProject.name = "plugin-isolated-order-gate-test"
            include(":subA", ":subB")
            """.trimIndent()
        )
        File(projectDir, "build.gradle.kts").writeText(
            """
            plugins {
                id("dev.rewind.jvm") apply false
            }
            """.trimIndent()
        )

        val subADir = File(projectDir, "subA").apply { mkdirs() }
        File(subADir, "build.gradle.kts").writeText(
            """
            plugins {
                id("dev.rewind.jvm")
            }
            tasks.register("work") {
                doLast {
                    println("EXECUTED :subA:work")
                }
            }
            """.trimIndent()
        )

        val subBDir = File(projectDir, "subB").apply { mkdirs() }
        File(subBDir, "build.gradle.kts").writeText(
            """
            plugins {
                id("dev.rewind.jvm")
            }
            tasks.register("work") {
                doLast {
                    println("EXECUTED :subB:work")
                }
            }
            """.trimIndent()
        )

        val controlFile = File(projectDir, ".rewind/active-task-order.bin")
        val orderReport = File(projectDir, "build/reports/rewind/task-order.txt")

        RewindIsolatedOrderGateService.writeControlFileBinary(
            controlFile,
            ActiveTaskOrderSpec(seed = 101L, orderedTasks = listOf(":subB:work", ":subA:work"))
        )

        val run1 = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                ":subA:work",
                ":subB:work",
                "-Prewind.isolatedOrderGate=true",
                "-Prewind.taskOrderControl=true",
                "--configuration-cache",
                "--parallel",
                "--max-workers=2"
            )
            .build()
        assertEquals(TaskOutcome.SUCCESS, run1.task(":subA:work")?.outcome)
        assertEquals(TaskOutcome.SUCCESS, run1.task(":subB:work")?.outcome)
        assertEquals(listOf(":subB:work", ":subA:work"), parseTaskOrderPaths(orderReport))

        RewindIsolatedOrderGateService.writeControlFileBinary(
            controlFile,
            ActiveTaskOrderSpec(seed = 202L, orderedTasks = listOf(":subA:work", ":subB:work"))
        )

        val run2 = GradleRunner.create()
            .withProjectDir(projectDir)
            .withPluginClasspath()
            .withArguments(
                ":subA:work",
                ":subB:work",
                "-Prewind.isolatedOrderGate=true",
                "-Prewind.taskOrderControl=true",
                "--configuration-cache",
                "--parallel",
                "--max-workers=2"
            )
            .build()
        assertTrue(
            run2.output.contains("Reusing configuration cache."),
            "Expected configuration cache reuse in Run 2:\n${run2.output}"
        )
        assertEquals(TaskOutcome.SUCCESS, run2.task(":subA:work")?.outcome)
        assertEquals(TaskOutcome.SUCCESS, run2.task(":subB:work")?.outcome)
        assertEquals(listOf(":subA:work", ":subB:work"), parseTaskOrderPaths(orderReport))
    }
}
