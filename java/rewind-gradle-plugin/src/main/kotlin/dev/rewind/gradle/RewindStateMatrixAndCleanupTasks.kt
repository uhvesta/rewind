package dev.rewind.gradle

import org.gradle.api.DefaultTask
import org.gradle.api.GradleException
import org.gradle.api.file.DirectoryProperty
import org.gradle.api.file.RegularFileProperty
import org.gradle.api.provider.ListProperty
import org.gradle.api.provider.Property
import org.gradle.api.tasks.Input
import org.gradle.api.tasks.Internal
import org.gradle.api.tasks.Optional
import org.gradle.api.tasks.OutputFile
import org.gradle.api.tasks.TaskAction
import java.io.File
import java.nio.charset.StandardCharsets
import java.nio.file.FileVisitResult
import java.nio.file.Files
import java.nio.file.LinkOption
import java.nio.file.Path
import java.nio.file.Paths
import java.nio.file.SimpleFileVisitor
import java.nio.file.StandardCopyOption
import java.nio.file.attribute.BasicFileAttributes
import java.security.MessageDigest

/**
 * Executes target build tasks across a 7-cell orthogonal state matrix covering:
 * 1) clean vs incremental, 2) build cache off vs store vs hit,
 * 3) no-daemon vs daemon, 4) configuration cache off vs store vs reuse.
 */
abstract class RewindStateMatrixTask : DefaultTask(), RewindNestedBuildTask {
    @get:Internal
    abstract val projectBuildDirs: ListProperty<File>

    init {
        if (RewindPlugin.isIsolatedProjectsEnabled(project)) {
            projectBuildDirs.add(project.layout.buildDirectory.map { it.asFile })
        } else {
            project.rootProject.allprojects.forEach { subproject ->
                projectBuildDirs.add(subproject.layout.buildDirectory.map { it.asFile })
            }
        }
    }

    @get:Input
    @get:Optional
    abstract val buildTasks: Property<String>

    @get:Input
    abstract val defaultAssembleAvailable: Property<Boolean>

    @get:Input
    abstract val defaultClassesAvailable: Property<Boolean>

    @get:Input
    abstract val cleanTaskAvailable: Property<Boolean>

    @get:Input
    @get:Optional
    abstract val outputFiles: Property<String>

    @get:Input
    abstract val failOnViolation: Property<Boolean>

    @get:Input
    @get:Optional
    abstract val maxWorkers: Property<Int>

    @get:Input
    @get:Optional
    abstract val workerSeed: Property<Long>

    @get:Internal
    abstract val initScripts: ListProperty<String>

    @get:Internal
    abstract val pluginJarProp: Property<String>

    @get:Internal
    abstract val gradleHomeDir: DirectoryProperty

    @get:Internal
    abstract val projectRootDir: DirectoryProperty

    @get:OutputFile
    abstract val reportJson: RegularFileProperty

    internal data class MatrixCellSpec(
        val cellId: String,
        val clean: Boolean,
        val buildCache: Boolean,
        val daemon: Boolean,
        val configurationCache: Boolean,
        val clearConfigurationCache: Boolean
    )

    internal data class MatrixCellResult(
        val spec: MatrixCellSpec,
        val passed: Boolean,
        val exitCode: Int,
        val durationMs: Long,
        val outputsSignatureSha256: String,
        val outputFilesMap: Map<String, String>,
        val ccOutcome: String,
        val cacheHitTasks: List<String>,
        val errorSummary: String?
    )

    private data class MatrixOutputVariant(
        val variantIndex: Int,
        val cells: MutableList<String>,
        val outputsSignatureSha256: String,
        val files: Map<String, String>
    )

    internal data class AxisFlip(
        val axis: String,
        val baselineCell: String,
        val comparedCell: String,
        val passFailFlipped: Boolean,
        val outputHashFlipped: Boolean,
        val differingArtifacts: List<String>
    )

    @TaskAction
    fun runStateMatrix() {
        val parsedTasks = RewindCheckBuildTask.parseBuildTasks(buildTasks.orNull)
        val tasks = when {
            parsedTasks.isNotEmpty() -> parsedTasks
            defaultAssembleAvailable.getOrElse(false) -> listOf("assemble")
            defaultClassesAvailable.getOrElse(false) -> listOf("classes")
            else -> throw GradleException(
                "rewindStateMatrix requires -Prewind.buildTasks=<task1,task2,...> " +
                    "(no 'assemble' or 'classes' task found)."
            )
        }

        val rootDir = projectRootDir.get().asFile
        val reportFile = reportJson.get().asFile
        val gradleCmd = RewindTaskSupport.resolveGradleCommand(rootDir, gradleHomeDir.orNull?.asFile)
        val explicitPatterns = RewindCheckBuildTask.parseBuildTasks(outputFiles.orNull)
        val hasCleanTask = cleanTaskAvailable.getOrElse(true)
        val ws = workerSeed.orNull
        val configuredBuildDirs = projectBuildDirs.get()
        val relativeBuildDirs = RewindMatrixAndCleanupSupport.toWorkspaceRelativeBuildDirs(rootDir, configuredBuildDirs)

        val tempWorkDir = Files.createTempDirectory("rewind-state-matrix-").toFile()
        try {
            val workRoot = File(tempWorkDir, "workspace")
            RewindMatrixAndCleanupSupport.copyWorkspace(
                srcDir = rootDir,
                destDir = workRoot,
                excludeBuildAndGradle = true,
                excludedBuildDirs = configuredBuildDirs,
                excludedRelativeBuildDirs = relativeBuildDirs
            )
            val localCacheDir = File(tempWorkDir, "local-build-cache").apply { mkdirs() }
            val cacheInitScript = File(tempWorkDir, "rewind-matrix-cache.init.gradle")
            val escapedCachePath = localCacheDir.absolutePath
                .replace("\\", "\\\\")
                .replace("\"", "\\\"")
            cacheInitScript.writeText(
                """
                gradle.settingsEvaluated { settings ->
                    settings.buildCache {
                        local {
                            enabled = true
                            directory = new File("$escapedCachePath")
                        }
                    }
                }
                """.trimIndent() + "\n"
            )

            val cellSpecs = defaultCellSpecs()

            val allInitScripts = initScripts.getOrElse(emptyList()) + listOf(cacheInitScript.absolutePath)
            val cellResults = mutableListOf<MatrixCellResult>()

            for (spec in cellSpecs) {
                if (spec.clearConfigurationCache) {
                    RewindStaleOutputCleaner.deleteWithoutFollowingLinks(
                        File(workRoot, ".gradle/configuration-cache").toPath()
                    )
                }
                if (spec.clean && !hasCleanTask) {
                    RewindMatrixAndCleanupSupport.deleteBuildDirectories(
                        rootDir = workRoot,
                        relativeBuildDirs = relativeBuildDirs,
                        includeConventionBuildDirs = true
                    )
                }

                val cellTasks = if (spec.clean && hasCleanTask) {
                    listOf("clean") + tasks
                } else {
                    tasks
                }

                val cmd = RewindTaskSupport.buildChildGradleBaseCommand(
                    gradleCmd = gradleCmd,
                    tasks = cellTasks,
                    initScripts = allInitScripts,
                    pluginJar = pluginJarProp.orNull,
                    noDaemon = !spec.daemon,
                    maxWorkers = maxWorkers.orNull ?: 2,
                    workerSeed = ws,
                    forwardedArgs = RewindNestedBuildSupport.stripStateAxisArgs(
                        RewindNestedBuildSupport.forwardedArgs(this@RewindStateMatrixTask)
                    )
                ) + buildList {
                    add(if (spec.buildCache) "--build-cache" else "--no-build-cache")
                    add(if (spec.daemon) "--daemon" else "--no-daemon")
                    if (spec.daemon) {
                        add("-Dorg.gradle.daemon.idletimeout=10000")
                    }
                    add(if (spec.configurationCache) "--configuration-cache" else "--no-configuration-cache")
                    add("-Prewind.preserveCache=true")
                    add("-Prewind.autoSeed=false")
                    add("--console=plain")
                }

                val startNs = System.nanoTime()
                val proc = ProcessBuilder(cmd)
                    .directory(workRoot)
                    .redirectErrorStream(true)
                    .start()
                val output = proc.inputStream.bufferedReader().readText()
                val exitCode = proc.waitFor()
                val durationMs = (System.nanoTime() - startNs) / 1_000_000L
                val passed = exitCode == 0
                val errorSummary = if (passed) null else RewindTaskSupport.extractFailureLine(output)

                val filesMap = RewindMatrixAndCleanupSupport.hashBuildOutputs(
                    rootDir = workRoot,
                    explicitPatterns = explicitPatterns,
                    relativeBuildDirs = relativeBuildDirs
                )
                val sigSha = RewindMatrixAndCleanupSupport.signatureSha256(filesMap)
                val ccOutcome = parseCcOutcome(spec.configurationCache, output)
                val cacheHits = parseCacheHitTasks(output)

                cellResults.add(
                    MatrixCellResult(
                        spec = spec,
                        passed = passed,
                        exitCode = exitCode,
                        durationMs = durationMs,
                        outputsSignatureSha256 = sigSha,
                        outputFilesMap = filesMap,
                        ccOutcome = ccOutcome,
                        cacheHitTasks = cacheHits,
                        errorSummary = errorSummary
                    )
                )
                logger.lifecycle(
                    "[rewind] rewindStateMatrix cell=${spec.cellId} -> ${if (passed) "PASS" else "FAIL"} " +
                        "(files=${filesMap.size}, cc=$ccOutcome, cacheHits=${cacheHits.size})"
                )
            }

            val variantsBySig = LinkedHashMap<String, MatrixOutputVariant>()
            for (r in cellResults) {
                val existing = variantsBySig[r.outputsSignatureSha256]
                if (existing != null) {
                    existing.cells.add(r.spec.cellId)
                } else {
                    variantsBySig[r.outputsSignatureSha256] = MatrixOutputVariant(
                        variantIndex = variantsBySig.size,
                        cells = mutableListOf(r.spec.cellId),
                        outputsSignatureSha256 = r.outputsSignatureSha256,
                        files = r.outputFilesMap
                    )
                }
            }
            val outputVariants = variantsBySig.values.toList()

            val axisFlips = computeAxisFlips(cellResults)

            val anyCellFailed = cellResults.any { !it.passed }
            val examinedArtifacts = cellResults.flatMapTo(LinkedHashSet()) { it.outputFilesMap.keys }.size
            val noArtifactsExamined = examinedArtifacts <= 0
            val status = when {
                anyCellFailed -> "failed"
                outputVariants.size > 1 -> "state_matrix_drift"
                noArtifactsExamined -> "inconclusive"
                else -> "clean"
            }

            reportFile.parentFile.mkdirs()
            val reportPayload = linkedMapOf<String, Any?>(
                "schemaVersion" to "rewind-state-matrix/v1",
                "status" to status,
                "buildTasks" to tasks,
                "anyCellFailed" to anyCellFailed,
                "examinedArtifacts" to examinedArtifacts,
                "outputVariantCount" to outputVariants.size,
                "cells" to cellResults.map { r ->
                    linkedMapOf(
                        "cellId" to r.spec.cellId,
                        "clean" to r.spec.clean,
                        "buildCache" to r.spec.buildCache,
                        "daemon" to r.spec.daemon,
                        "configurationCache" to r.spec.configurationCache,
                        "passed" to r.passed,
                        "exitCode" to r.exitCode,
                        "durationMs" to r.durationMs,
                        "outputsSignatureSha256" to r.outputsSignatureSha256,
                        "outputFileCount" to r.outputFilesMap.size,
                        "ccOutcome" to r.ccOutcome,
                        "cacheHitTasks" to r.cacheHitTasks,
                        "errorSummary" to r.errorSummary
                    )
                },
                "outputVariants" to outputVariants.map { v ->
                    linkedMapOf(
                        "variantIndex" to v.variantIndex,
                        "cells" to v.cells,
                        "outputsSignatureSha256" to v.outputsSignatureSha256,
                        "fileCount" to v.files.size,
                        "files" to v.files
                    )
                },
                "axisFlips" to axisFlips.map { f ->
                    linkedMapOf(
                        "axis" to f.axis,
                        "baselineCell" to f.baselineCell,
                        "comparedCell" to f.comparedCell,
                        "passFailFlipped" to f.passFailFlipped,
                        "outputHashFlipped" to f.outputHashFlipped,
                        "differingArtifacts" to f.differingArtifacts
                    )
                }
            )
            if (noArtifactsExamined) {
                reportPayload["inconclusiveReason"] = if (explicitPatterns.isNotEmpty()) {
                    "Explicit outputFiles patterns (${explicitPatterns.joinToString(", ")}) matched zero files across all matrix cells."
                } else {
                    "Zero build artifacts were found across all ${cellResults.size} state matrix cells (examinedArtifacts=0)."
                }
            }
            reportFile.writeText(RewindJson.write(reportPayload))

            if (noArtifactsExamined && !anyCellFailed && outputVariants.size <= 1) {
                val scopeDetail = if (explicitPatterns.isNotEmpty()) {
                    "explicit outputFiles patterns (${explicitPatterns.joinToString(", ")}) matched zero files"
                } else {
                    "zero build artifacts were examined across ${cellResults.size} matrix cell(s)"
                }
                logger.warn(
                    "[rewind] rewindStateMatrix: $scopeDetail; reporting status=inconclusive."
                )
            }

            logger.lifecycle(
                "[rewind] rewindStateMatrix summary: status=$status, cells=${cellResults.size}, " +
                    "failedCells=${cellResults.count { !it.passed }}, outputVariants=${outputVariants.size}, " +
                    "examinedArtifacts=$examinedArtifacts"
            )
            logger.lifecycle("[rewind] State matrix report: file://${reportFile.absolutePath}")

            if (failOnViolation.getOrElse(true) && (anyCellFailed || outputVariants.size > 1)) {
                throw GradleException(
                    "rewindStateMatrix detected build inconsistency (status=$status, " +
                        "failedCells=${cellResults.count { !it.passed }}, outputVariants=${outputVariants.size}). " +
                        "Report: file://${reportFile.absolutePath}"
                )
            }
        } finally {
            runCatching { RewindStaleOutputCleaner.deleteWithoutFollowingLinks(tempWorkDir.toPath()) }
        }
    }

    companion object {
        internal fun defaultCellSpecs(): List<MatrixCellSpec> = listOf(
            MatrixCellSpec(
                cellId = "clean_nocache_nodaemon_nocc",
                clean = true,
                buildCache = false,
                daemon = false,
                configurationCache = false,
                clearConfigurationCache = false
            ),
            MatrixCellSpec(
                cellId = "incremental_nocache_nodaemon_nocc",
                clean = false,
                buildCache = false,
                daemon = false,
                configurationCache = false,
                clearConfigurationCache = false
            ),
            MatrixCellSpec(
                cellId = "clean_nocache_daemon_nocc",
                clean = true,
                buildCache = false,
                daemon = true,
                configurationCache = false,
                clearConfigurationCache = false
            ),
            MatrixCellSpec(
                cellId = "clean_cache_store_daemon_nocc",
                clean = true,
                buildCache = true,
                daemon = true,
                configurationCache = false,
                clearConfigurationCache = false
            ),
            MatrixCellSpec(
                cellId = "clean_cache_hit_daemon_nocc",
                clean = true,
                buildCache = true,
                daemon = true,
                configurationCache = false,
                clearConfigurationCache = false
            ),
            MatrixCellSpec(
                cellId = "clean_nocache_daemon_cc_store",
                clean = true,
                buildCache = false,
                daemon = true,
                configurationCache = true,
                clearConfigurationCache = true
            ),
            MatrixCellSpec(
                cellId = "clean_nocache_daemon_cc_reuse",
                clean = true,
                buildCache = false,
                daemon = true,
                configurationCache = true,
                clearConfigurationCache = false
            )
        )

        internal fun computeAxisFlips(cellResults: List<MatrixCellResult>): List<AxisFlip> {
            val byId = cellResults.associateBy { it.spec.cellId }
            return listOf(
                computeAxisFlip(
                    axis = "clean_vs_incremental",
                    baseline = byId.getValue("clean_nocache_nodaemon_nocc"),
                    compared = byId.getValue("incremental_nocache_nodaemon_nocc")
                ),
                computeBuildCacheAxisFlip(
                    noCacheCell = byId.getValue("clean_nocache_daemon_nocc"),
                    cacheStoreCell = byId.getValue("clean_cache_store_daemon_nocc"),
                    cacheHitCell = byId.getValue("clean_cache_hit_daemon_nocc")
                ),
                computeAxisFlip(
                    axis = "daemon",
                    baseline = byId.getValue("clean_nocache_nodaemon_nocc"),
                    compared = byId.getValue("clean_nocache_daemon_nocc")
                ),
                computeConfigCacheAxisFlip(
                    noCcCell = byId.getValue("clean_nocache_daemon_nocc"),
                    ccStoreCell = byId.getValue("clean_nocache_daemon_cc_store"),
                    ccReuseCell = byId.getValue("clean_nocache_daemon_cc_reuse")
                )
            )
        }

        private fun computeAxisFlip(
            axis: String,
            baseline: MatrixCellResult,
            compared: MatrixCellResult
        ): AxisFlip {
            val diffArtifacts = diffFileMaps(baseline.outputFilesMap, compared.outputFilesMap)
            return AxisFlip(
                axis = axis,
                baselineCell = baseline.spec.cellId,
                comparedCell = compared.spec.cellId,
                passFailFlipped = baseline.passed != compared.passed,
                outputHashFlipped = baseline.outputsSignatureSha256 != compared.outputsSignatureSha256,
                differingArtifacts = diffArtifacts
            )
        }

        private fun computeBuildCacheAxisFlip(
            noCacheCell: MatrixCellResult,
            cacheStoreCell: MatrixCellResult,
            cacheHitCell: MatrixCellResult
        ): AxisFlip {
            val storeVsHit = computeAxisFlip("build_cache", cacheStoreCell, cacheHitCell)
            if (storeVsHit.passFailFlipped || storeVsHit.outputHashFlipped) {
                return storeVsHit
            }
            val noCacheVsStore = computeAxisFlip("build_cache", noCacheCell, cacheStoreCell)
            if (noCacheVsStore.passFailFlipped || noCacheVsStore.outputHashFlipped) {
                return noCacheVsStore
            }
            return computeAxisFlip("build_cache", noCacheCell, cacheHitCell)
        }

        private fun computeConfigCacheAxisFlip(
            noCcCell: MatrixCellResult,
            ccStoreCell: MatrixCellResult,
            ccReuseCell: MatrixCellResult
        ): AxisFlip {
            val storeVsReuse = computeAxisFlip("configuration_cache", ccStoreCell, ccReuseCell)
            if (storeVsReuse.passFailFlipped || storeVsReuse.outputHashFlipped) {
                return storeVsReuse
            }
            val noCcVsStore = computeAxisFlip("configuration_cache", noCcCell, ccStoreCell)
            if (noCcVsStore.passFailFlipped || noCcVsStore.outputHashFlipped) {
                return noCcVsStore
            }
            return computeAxisFlip("configuration_cache", noCcCell, ccReuseCell)
        }

        private fun diffFileMaps(a: Map<String, String>, b: Map<String, String>): List<String> {
            return (a.keys + b.keys)
                .toSortedSet()
                .filter { k -> a[k] != b[k] }
        }
    }

    private fun parseCcOutcome(ccEnabled: Boolean, output: String): String {
        if (!ccEnabled) return "disabled"
        return when {
            output.contains("Configuration cache entry reused.") -> "reused"
            output.contains("Configuration cache entry stored.") -> "stored"
            output.contains("Configuration cache problems found") -> "problems"
            output.contains("Configuration cache entry discarded") -> "discarded"
            output.contains("Calculating task graph as no cached configuration is available") -> "miss"
            else -> "unknown"
        }
    }

    private fun parseCacheHitTasks(output: String): List<String> {
        val hits = sortedSetOf<String>()
        for (line in output.lines()) {
            val trimmed = line.trim()
            if (trimmed.startsWith("> Task ") && trimmed.endsWith(" FROM-CACHE")) {
                val taskPath = trimmed
                    .removePrefix("> Task ")
                    .removeSuffix(" FROM-CACHE")
                    .trim()
                if (taskPath.isNotEmpty()) {
                    hits.add(taskPath)
                }
            }
        }
        return hits.toList()
    }
}

/**
 * Checks whether deleting or renaming declared task inputs causes stale leftover files in
 * incremental `build/` outputs compared to a fresh clean build (`rewindCheckIncrementalCleanup`).
 */
abstract class RewindCheckIncrementalCleanupTask : DefaultTask(), RewindNestedBuildTask {
    @get:Internal
    abstract val projectBuildDirs: ListProperty<File>

    init {
        if (RewindPlugin.isIsolatedProjectsEnabled(project)) {
            projectBuildDirs.add(project.layout.buildDirectory.map { it.asFile })
        } else {
            project.rootProject.allprojects.forEach { subproject ->
                projectBuildDirs.add(subproject.layout.buildDirectory.map { it.asFile })
            }
        }
    }

    @get:Input
    @get:Optional
    abstract val buildTasks: Property<String>

    @get:Input
    abstract val defaultAssembleAvailable: Property<Boolean>

    @get:Input
    abstract val defaultClassesAvailable: Property<Boolean>

    @get:Input
    abstract val cleanTaskAvailable: Property<Boolean>

    @get:Input
    @get:Optional
    abstract val inputFile: Property<String>

    @get:Input
    abstract val mutation: Property<String>

    @get:Input
    abstract val maxInputs: Property<Int>

    @get:Input
    abstract val failOnViolation: Property<Boolean>

    @get:Input
    @get:Optional
    abstract val noDaemon: Property<Boolean>

    @get:Input
    @get:Optional
    abstract val maxWorkers: Property<Int>

    @get:Input
    @get:Optional
    abstract val workerSeed: Property<Long>

    @get:Internal
    abstract val initScripts: ListProperty<String>

    @get:Internal
    abstract val pluginJarProp: Property<String>

    @get:Internal
    abstract val gradleHomeDir: DirectoryProperty

    @get:Internal
    abstract val projectRootDir: DirectoryProperty

    @get:OutputFile
    abstract val reportJson: RegularFileProperty

    internal data class TestedInputRecord(
        val inputPath: String,
        val incPassed: Boolean,
        val incExitCode: Int,
        val cleanPassed: Boolean,
        val cleanExitCode: Int,
        val findingCount: Int,
        val incErrorSummary: String?,
        val cleanErrorSummary: String?,
        val compared: Boolean = incPassed && cleanPassed,
        val examinedArtifacts: Int = 0
    )

    internal data class CleanupFinding(
        val kind: String = "missing_incremental_cleanup",
        val mutatedInput: String,
        val mutation: String,
        val artifactPath: String,
        val staleInIncremental: Boolean,
        val missingInIncremental: Boolean,
        val cleanSha256: String?,
        val incrementalSha256: String?,
        val summaryKinds: List<String>,
        val detail: String,
        val remediation: String
    )

    internal data class CleanupClassification(
        val status: String,
        val anyMismatchFailure: Boolean,
        val successfulComparisons: Int,
        val inconclusiveReason: String?,
        val examinedArtifacts: Int = 0
    )

    @TaskAction
    fun runCheckIncrementalCleanup() {
        val parsedTasks = RewindCheckBuildTask.parseBuildTasks(buildTasks.orNull)
        val tasks = when {
            parsedTasks.isNotEmpty() -> parsedTasks
            defaultAssembleAvailable.getOrElse(false) -> listOf("assemble")
            defaultClassesAvailable.getOrElse(false) -> listOf("classes")
            else -> throw GradleException(
                "rewindCheckIncrementalCleanup requires -Prewind.buildTasks=<task1,task2,...> " +
                    "(no 'assemble' or 'classes' task found)."
            )
        }

        val effectiveMutation = mutation.getOrElse("delete").trim().lowercase()
        if (effectiveMutation != "delete" && effectiveMutation != "rename") {
            throw GradleException(
                "rewind.mutation must be 'delete' or 'rename', got '$effectiveMutation'"
            )
        }
        val effectiveMaxInputs = maxInputs.getOrElse(3).coerceAtLeast(1)
        val rootDir = projectRootDir.get().asFile
        val reportFile = reportJson.get().asFile
        val gradleCmd = RewindTaskSupport.resolveGradleCommand(rootDir, gradleHomeDir.orNull?.asFile)

        val tempWorkDir = Files.createTempDirectory("rewind-inc-cleanup-").toFile()
        try {
            val configuredBuildDirs = projectBuildDirs.get()
            val relativeBuildDirs = RewindMatrixAndCleanupSupport.toWorkspaceRelativeBuildDirs(rootDir, configuredBuildDirs)
            val captureDir = File(tempWorkDir, "baseline-capture")
            val sourceCopyDir = File(tempWorkDir, "clean-source")
            RewindMatrixAndCleanupSupport.copyWorkspace(
                srcDir = rootDir,
                excludedBuildDirs = configuredBuildDirs,
                excludedRelativeBuildDirs = relativeBuildDirs,
                destDir = sourceCopyDir,
                excludeBuildAndGradle = true
            )

            val explicitInputRaw = inputFile.orNull?.trim()?.takeIf { it.isNotEmpty() }
            val manifest = if (explicitInputRaw == null) {
                val probeDir = File(tempWorkDir, "probe-manifest")
                RewindMatrixAndCleanupSupport.copyWorkspace(
                    srcDir = sourceCopyDir,
                    destDir = probeDir,
                    excludeBuildAndGradle = true,
                    excludedRelativeBuildDirs = relativeBuildDirs
                )
                val probeRes = runBuild(
                    gradleCmd = gradleCmd,
                    workDir = probeDir,
                    tasks = tasks,
                    extraArgs = listOf("-Prewind.auditCaptureDir=${captureDir.absolutePath}")
                )
                if (!probeRes.first) {
                    val errLine = probeRes.third ?: "exitCode=${probeRes.second}"
                    writeReport(
                        reportFile = reportFile,
                        status = "baseline_failed",
                        tasks = tasks,
                        mutation = effectiveMutation,
                        testedInputs = emptyList(),
                        findings = emptyList()
                    )
                    throw GradleException(
                        "rewindCheckIncrementalCleanup baseline build failed ($errLine). " +
                            "Report: file://${reportFile.absolutePath}"
                    )
                }
                val manifestFile = File(captureDir, "task-io-manifest.json")
                if (manifestFile.isFile) {
                    runCatching {
                        val obj = RewindJson.asObject(RewindJson.parse(manifestFile.readText()))
                        RewindHermeticityAuditor.deserializeTaskManifest(RewindJson.asArray(obj["tasks"]))
                    }.getOrDefault(emptyList())
                } else {
                    emptyList()
                }
            } else {
                emptyList()
            }

            val candidates = selectCandidateInputs(
                rootDir = rootDir,
                baselineDir = sourceCopyDir,
                explicitInput = explicitInputRaw,
                manifest = manifest,
                maxInputs = effectiveMaxInputs,
                excludedRelativeBuildDirs = relativeBuildDirs
            )

            val testedInputs = mutableListOf<TestedInputRecord>()
            val findings = mutableListOf<CleanupFinding>()

            candidates.forEachIndexed { idx, relInput ->
                val incDir = File(tempWorkDir, "inc-$idx")
                val cleanDir = File(tempWorkDir, "clean-$idx")
                RewindMatrixAndCleanupSupport.copyWorkspace(
                    srcDir = sourceCopyDir,
                    destDir = incDir,
                    excludeBuildAndGradle = true,
                    excludedRelativeBuildDirs = relativeBuildDirs
                )
                RewindMatrixAndCleanupSupport.copyWorkspace(
                    srcDir = sourceCopyDir,
                    destDir = cleanDir,
                    excludeBuildAndGradle = true,
                    excludedRelativeBuildDirs = relativeBuildDirs
                )

                // Run the baseline build directly inside incDir so Gradle's executionHistory
                // keeps identical project/workspace paths for the subsequent incremental build.
                val incBaselineRes = runBuild(gradleCmd, incDir, tasks)
                if (!incBaselineRes.first) {
                    val errLine = incBaselineRes.third ?: "exitCode=${incBaselineRes.second}"
                    writeReport(
                        reportFile = reportFile,
                        status = "baseline_failed",
                        tasks = tasks,
                        mutation = effectiveMutation,
                        testedInputs = testedInputs,
                        findings = findings
                    )
                    throw GradleException(
                        "rewindCheckIncrementalCleanup baseline build failed ($errLine). " +
                            "Report: file://${reportFile.absolutePath}"
                    )
                }

                applyMutation(incDir, relInput, effectiveMutation)
                applyMutation(cleanDir, relInput, effectiveMutation)

                val incRes = runBuild(gradleCmd, incDir, tasks)
                val cleanRes = runBuild(gradleCmd, cleanDir, tasks)

                val inputFindings = mutableListOf<CleanupFinding>()
                val compared = incRes.first && cleanRes.first
                var examinedForInput = 0
                if (compared) {
                    val cleanSnap = File(tempWorkDir, "snap-clean-$idx")
                    val incSnap = File(tempWorkDir, "snap-inc-$idx")
                    RewindMatrixAndCleanupSupport.snapshotBuildOutputs(
                        projectDir = cleanDir,
                        destSnapDir = cleanSnap,
                        relativeBuildDirs = relativeBuildDirs
                    )
                    RewindMatrixAndCleanupSupport.snapshotBuildOutputs(
                        projectDir = incDir,
                        destSnapDir = incSnap,
                        relativeBuildDirs = relativeBuildDirs
                    )

                    val diffResult = RewindArtifactAuditor.diffDirectories(
                        baselineDir = cleanSnap,
                        comparedDir = incSnap,
                        baselineLabel = "clean",
                        comparedLabel = "incremental",
                        includeTestReports = false
                    )
                    examinedForInput = diffResult.examinedArtifacts
                    val diffs = diffResult.differences

                    for (diff in diffs) {
                        val staleInInc = diff.baselineSha256 == null && diff.comparedSha256 != null
                        val missingInInc = diff.baselineSha256 != null && diff.comparedSha256 == null
                        val detail = when {
                            staleInInc ->
                                "After $effectiveMutation of input '$relInput', stale artifact '${diff.artifactPath}' " +
                                    "remained in incremental build/ outputs but was absent in a fresh clean build."
                            missingInInc ->
                                "After $effectiveMutation of input '$relInput', artifact '${diff.artifactPath}' " +
                                    "was present in clean build/ outputs but missing after incremental build."
                            else ->
                                "After $effectiveMutation of input '$relInput', artifact '${diff.artifactPath}' " +
                                    "differed between incremental and clean builds (${diff.summaryKinds.joinToString(", ")})."
                        }
                        inputFindings.add(
                            CleanupFinding(
                                kind = "missing_incremental_cleanup",
                                mutatedInput = relInput,
                                mutation = effectiveMutation,
                                artifactPath = diff.artifactPath,
                                staleInIncremental = staleInInc,
                                missingInIncremental = missingInInc,
                                cleanSha256 = diff.baselineSha256,
                                incrementalSha256 = diff.comparedSha256,
                                summaryKinds = diff.summaryKinds,
                                detail = detail,
                                remediation = "Ensure the producing task removes stale outputs when inputs are " +
                                    "deleted/renamed (use @OutputDirectory / @OutputFiles cleanly or Gradle Worker/IncrementalTaskInputs cleanup)."
                            )
                        )
                    }
                }

                findings.addAll(inputFindings)
                testedInputs.add(
                    TestedInputRecord(
                        inputPath = relInput,
                        incPassed = incRes.first,
                        incExitCode = incRes.second,
                        cleanPassed = cleanRes.first,
                        cleanExitCode = cleanRes.second,
                        findingCount = inputFindings.size,
                        incErrorSummary = incRes.third,
                        cleanErrorSummary = cleanRes.third,
                        compared = compared,
                        examinedArtifacts = examinedForInput
                    )
                )
                logger.lifecycle(
                    "[rewind] rewindCheckIncrementalCleanup input='$relInput' ($effectiveMutation) -> " +
                        "inc=${if (incRes.first) "PASS" else "FAIL"}, " +
                        "clean=${if (cleanRes.first) "PASS" else "FAIL"}, " +
                        "examinedArtifacts=$examinedForInput, findings=${inputFindings.size}"
                )
            }

            val classification = classifyOutcome(testedInputs, findings)
            val anyMismatchFailure = classification.anyMismatchFailure
            val status = classification.status

            writeReport(
                reportFile = reportFile,
                status = status,
                tasks = tasks,
                mutation = effectiveMutation,
                testedInputs = testedInputs,
                findings = findings,
                successfulComparisons = classification.successfulComparisons,
                examinedArtifacts = classification.examinedArtifacts,
                inconclusiveReason = classification.inconclusiveReason
            )

            if (status == "inconclusive" && classification.inconclusiveReason != null) {
                logger.warn("[rewind] rewindCheckIncrementalCleanup: ${classification.inconclusiveReason} Reporting status=inconclusive.")
            }
            logger.lifecycle(
                "[rewind] rewindCheckIncrementalCleanup summary: status=$status, " +
                    "testedInputs=${testedInputs.size}, successfulComparisons=${classification.successfulComparisons}, " +
                    "examinedArtifacts=${classification.examinedArtifacts}, findings=${findings.size}"
            )
            logger.lifecycle("[rewind] Incremental cleanup report: file://${reportFile.absolutePath}")

            if (failOnViolation.getOrElse(true) && (findings.isNotEmpty() || anyMismatchFailure)) {
                val msg = if (findings.isNotEmpty()) {
                    "rewindCheckIncrementalCleanup detected ${findings.size} missing incremental cleanup finding(s). " +
                        "Report: file://${reportFile.absolutePath}"
                } else {
                    "rewindCheckIncrementalCleanup detected incremental vs clean build outcome mismatch(es). " +
                        "Report: file://${reportFile.absolutePath}"
                }
                throw GradleException(msg)
            }
        } finally {
            runCatching { RewindStaleOutputCleaner.deleteWithoutFollowingLinks(tempWorkDir.toPath()) }
        }
    }

    private fun selectCandidateInputs(
        rootDir: File,
        baselineDir: File,
        explicitInput: String?,
        manifest: List<RewindHermeticityAuditor.TaskIoManifestEntry>,
        maxInputs: Int,
        excludedRelativeBuildDirs: List<String> = emptyList()
    ): List<String> = Companion.selectCandidateInputs(
        rootDir = rootDir,
        baselineDir = baselineDir,
        explicitInput = explicitInput,
        manifest = manifest,
        maxInputs = maxInputs,
        excludedRelativeBuildDirs = excludedRelativeBuildDirs
    )

    private fun isCodeFile(relPath: String): Boolean {
        val ext = relPath.substringAfterLast('.', "").lowercase()
        return ext in CODE_EXTENSIONS
    }

    private fun applyMutation(projectDir: File, relInput: String, mutation: String) {
        Companion.applyMutation(projectDir, relInput, mutation)
    }

    private fun runBuild(
        gradleCmd: String,
        workDir: File,
        tasks: List<String>,
        extraArgs: List<String> = emptyList()
    ): Triple<Boolean, Int, String?> {
        val cmd = RewindTaskSupport.buildChildGradleBaseCommand(
            gradleCmd = gradleCmd,
            tasks = tasks,
            initScripts = initScripts.getOrElse(emptyList()),
            pluginJar = pluginJarProp.orNull,
            // Force --no-daemon so .gradle/executionHistory locks flush cleanly before workspace copying.
            noDaemon = true,
            maxWorkers = maxWorkers.orNull,
            workerSeed = workerSeed.orNull,
            forwardedArgs = RewindNestedBuildSupport.forwardedArgs(this@RewindCheckIncrementalCleanupTask)
        ) + listOf(
            "--no-build-cache",
            "--no-configuration-cache",
            "-Prewind.preserveCache=true",
            "-Prewind.autoSeed=false",
            "--console=plain"
        ) + extraArgs

        val proc = ProcessBuilder(cmd)
            .directory(workDir)
            .redirectErrorStream(true)
            .start()
        val output = proc.inputStream.bufferedReader().readText()
        val exitCode = proc.waitFor()
        val passed = exitCode == 0
        val errorSummary = if (passed) null else RewindTaskSupport.extractFailureLine(output)
        return Triple(passed, exitCode, errorSummary)
    }

    private fun writeReport(
        reportFile: File,
        status: String,
        tasks: List<String>,
        mutation: String,
        testedInputs: List<TestedInputRecord>,
        findings: List<CleanupFinding>,
        successfulComparisons: Int = testedInputs.count { it.compared },
        examinedArtifacts: Int = testedInputs.filter { it.compared }.sumOf { it.examinedArtifacts },
        inconclusiveReason: String? = null
    ) {
        reportFile.parentFile.mkdirs()
        val payload = linkedMapOf<String, Any?>(
            "schemaVersion" to "rewind-incremental-cleanup/v1",
            "status" to status,
            "buildTasks" to tasks,
            "mutation" to mutation,
            "findingCount" to findings.size,
            "successfulComparisons" to successfulComparisons,
            "examinedArtifacts" to examinedArtifacts,
            "testedInputs" to testedInputs.map { t ->
                linkedMapOf(
                    "inputPath" to t.inputPath,
                    "incPassed" to t.incPassed,
                    "incExitCode" to t.incExitCode,
                    "cleanPassed" to t.cleanPassed,
                    "cleanExitCode" to t.cleanExitCode,
                    "compared" to t.compared,
                    "examinedArtifacts" to t.examinedArtifacts,
                    "findingCount" to t.findingCount,
                    "incErrorSummary" to t.incErrorSummary,
                    "cleanErrorSummary" to t.cleanErrorSummary
                )
            },
            "findings" to findings.map { f ->
                linkedMapOf(
                    "kind" to f.kind,
                    "mutatedInput" to f.mutatedInput,
                    "mutation" to f.mutation,
                    "artifactPath" to f.artifactPath,
                    "staleInIncremental" to f.staleInIncremental,
                    "missingInIncremental" to f.missingInIncremental,
                    "cleanSha256" to f.cleanSha256,
                    "incrementalSha256" to f.incrementalSha256,
                    "summaryKinds" to f.summaryKinds,
                    "detail" to f.detail,
                    "remediation" to f.remediation
                )
            }
        )
        if (inconclusiveReason != null) {
            payload["inconclusiveReason"] = inconclusiveReason
        }
        reportFile.writeText(RewindJson.write(payload))
    }

    internal companion object {
        private val CODE_EXTENSIONS = setOf("java", "kt", "kts", "groovy", "scala", "class")

        internal fun classifyOutcome(
            testedInputs: List<TestedInputRecord>,
            findings: List<CleanupFinding>
        ): CleanupClassification {
            val anyMismatchFailure = testedInputs.any { it.incPassed != it.cleanPassed }
            val successfulComparisons = testedInputs.count { it.compared }
            val examinedArtifacts = testedInputs.filter { it.compared }.sumOf { it.examinedArtifacts }
            val pairedFailures = testedInputs.count { !it.incPassed && !it.cleanPassed }
            val status = when {
                findings.isNotEmpty() -> "missing_incremental_cleanup"
                anyMismatchFailure -> "failed"
                successfulComparisons == 0 || examinedArtifacts <= 0 -> "inconclusive"
                else -> "clean"
            }
            val inconclusiveReason = if (status == "inconclusive") {
                when {
                    testedInputs.isEmpty() ->
                        "No candidate inputs were selected for incremental cleanup comparison."
                    successfulComparisons == 0 ->
                        "All ${testedInputs.size} candidate input mutation(s) resulted in paired build failures " +
                            "($pairedFailures failed in both incremental and clean builds); 0 artifact comparisons succeeded."
                    else ->
                        "Zero output artifacts were examined across $successfulComparisons successful build pair(s); " +
                            "cannot classify incremental cleanup as clean."
                }
            } else {
                null
            }
            return CleanupClassification(
                status = status,
                anyMismatchFailure = anyMismatchFailure,
                successfulComparisons = successfulComparisons,
                inconclusiveReason = inconclusiveReason,
                examinedArtifacts = examinedArtifacts
            )
        }

        internal fun validateWorkspaceRelativeInputPath(workspace: File, rawPath: String): String {
            val unified = rawPath.trim().replace('\\', '/')
            if (unified.isEmpty()) {
                throw GradleException("Candidate input path must not be empty.")
            }
            if (unified.startsWith("/")) {
                throw GradleException("Candidate input path '$rawPath' must be relative (root prefix rejected).")
            }
            if (unified.length >= 2 && unified[0].isLetter() && unified[1] == ':') {
                throw GradleException("Candidate input path '$rawPath' must be relative (drive prefix rejected).")
            }
            if (unified.split('/').any { it == ".." }) {
                throw GradleException("Candidate input path '$rawPath' must not contain '..' traversal.")
            }
            val rawAsPath = Paths.get(unified)
            if (rawAsPath.isAbsolute || rawAsPath.root != null) {
                throw GradleException("Candidate input path '$rawPath' must be relative (root prefix rejected).")
            }
            val normRel = rawAsPath.normalize()
            val normRelStr = normRel.toString().replace(File.separatorChar, '/')
            if (normRelStr.isEmpty() || normRelStr == "." || normRel.any { it.toString() == ".." }) {
                throw GradleException("Candidate input path '$rawPath' resolves outside workspace.")
            }
            val workspaceNorm = workspace.toPath().normalize()
            val target = File(workspace, normRelStr)
            val targetNorm = target.toPath().normalize()
            if (targetNorm == workspaceNorm || !targetNorm.startsWith(workspaceNorm)) {
                throw GradleException(
                    "Candidate input path '$rawPath' escapes workspace '${workspace.absolutePath}'."
                )
            }
            val workspaceCanon = workspace.canonicalFile.toPath().normalize()
            val targetCanon = target.canonicalFile.toPath().normalize()
            if (targetCanon == workspaceCanon || !targetCanon.startsWith(workspaceCanon)) {
                throw GradleException(
                    "Candidate input path '$rawPath' resolves outside workspace '${workspace.absolutePath}'."
                )
            }
            return normRelStr
        }

        internal fun selectCandidateInputs(
            rootDir: File,
            baselineDir: File,
            explicitInput: String?,
            manifest: List<RewindHermeticityAuditor.TaskIoManifestEntry>,
            maxInputs: Int,
            excludedRelativeBuildDirs: List<String> = emptyList()
        ): List<String> {
            val rawExplicit = explicitInput?.trim()?.takeIf { it.isNotEmpty() }
            if (rawExplicit != null) {
                val f = File(rawExplicit)
                val candidateRel = if (f.isAbsolute) {
                    val rootCanon = rootDir.canonicalFile.toPath().normalize()
                    val fCanon = f.canonicalFile.toPath().normalize()
                    if (fCanon != rootCanon && fCanon.startsWith(rootCanon)) {
                        rootCanon.relativize(fCanon).toString().replace(File.separatorChar, '/')
                    } else {
                        throw GradleException(
                            "rewind.inputFile '$rawExplicit' must be inside project root '${rootDir.absolutePath}'."
                        )
                    }
                } else {
                    rawExplicit
                }
                val rel = validateWorkspaceRelativeInputPath(baselineDir, candidateRel)
                val target = File(baselineDir, rel)
                if (!target.toPath().normalize().startsWith(baselineDir.toPath().normalize())) {
                    throw GradleException("rewind.inputFile '$rel' escapes baseline workspace.")
                }
                if (!target.isFile) {
                    throw GradleException("rewind.inputFile '$rel' does not exist as a regular file.")
                }
                return listOf(rel)
            }

            val candidates = LinkedHashSet<String>()
            val nonTestEntries = manifest.filter { it.hasActions && !it.isTestTask }
                .ifEmpty { manifest }
            for (entry in nonTestEntries) {
                for (relRaw in entry.inputFiles.keys) {
                    val norm = runCatching { validateWorkspaceRelativeInputPath(baselineDir, relRaw) }.getOrNull()
                        ?: continue
                    if (norm.startsWith("build/") || norm.contains("/build/") ||
                        norm.startsWith(".gradle/") || norm.startsWith(".git/") ||
                        excludedRelativeBuildDirs.any { b -> norm == b || norm.startsWith("$b/") }
                    ) {
                        continue
                    }
                    if (File(baselineDir, norm).isFile) {
                        candidates.add(norm)
                    }
                }
            }

            return candidates
                .sortedWith(
                    compareBy<String> { it.substringAfterLast('.', "").lowercase() in CODE_EXTENSIONS }
                        .thenBy { it }
                )
                .take(maxInputs)
        }

        internal fun applyMutation(projectDir: File, relInput: String, mutation: String) {
            val validatedRel = validateWorkspaceRelativeInputPath(projectDir, relInput)
            val workspaceNorm = projectDir.toPath().normalize()
            val workspaceCanon = projectDir.canonicalFile.toPath().normalize()
            val target = File(projectDir, validatedRel)
            val targetNorm = target.toPath().normalize()
            val targetCanon = target.canonicalFile.toPath().normalize()
            if (targetNorm == workspaceNorm || !targetNorm.startsWith(workspaceNorm) ||
                targetCanon == workspaceCanon || !targetCanon.startsWith(workspaceCanon)
            ) {
                throw GradleException(
                    "Refusing to mutate path outside workspace '${projectDir.absolutePath}': '$relInput'."
                )
            }
            if (!Files.exists(target.toPath(), LinkOption.NOFOLLOW_LINKS)) return
            when (mutation) {
                "delete" -> {
                    if (!target.delete()) {
                        throw GradleException(
                            "Failed to delete candidate input '${target.absolutePath}' during incremental cleanup check."
                        )
                    }
                }
                "rename" -> {
                    val renamed = File(target.parentFile, "${target.name}.renamed")
                    val renamedNorm = renamed.toPath().normalize()
                    val renamedCanon = renamed.canonicalFile.toPath().normalize()
                    if (renamedNorm == workspaceNorm || !renamedNorm.startsWith(workspaceNorm) ||
                        renamedCanon == workspaceCanon || !renamedCanon.startsWith(workspaceCanon)
                    ) {
                        throw GradleException("Refusing to rename outside workspace: '${renamed.absolutePath}'.")
                    }
                    if (!target.renameTo(renamed)) {
                        throw GradleException(
                            "Failed to rename candidate input '${target.absolutePath}' to '${renamed.absolutePath}'."
                        )
                    }
                }
                else -> throw GradleException("Unsupported mutation '$mutation' (expected 'delete' or 'rename').")
            }
        }
    }
}

internal object RewindMatrixAndCleanupSupport {
    private val ALWAYS_SKIPPED_DIRS = setOf(".git", ".rewind", ".rewind-rt")

    private fun isSkippedDirName(name: String): Boolean =
        name in ALWAYS_SKIPPED_DIRS || name.startsWith("bazel-")

    private val scripts = listOf("build.gradle", "build.gradle.kts", "settings.gradle", "settings.gradle.kts")

    private fun isProjectBuild(root: Path, dir: Path): Boolean =
        dir.fileName.toString() == "build" &&
            root.relativize(dir).none { it.toString() == "src" } &&
            (dir.parent == root || scripts.any { Files.isRegularFile(dir.parent.resolve(it)) })

    internal fun toWorkspaceRelativeBuildDirs(rootDir: File, buildDirs: Collection<File>): List<String> {
        val rootCanon = rootDir.canonicalFile.toPath().normalize()
        val rootAbs = rootDir.absoluteFile.toPath().normalize()
        val result = LinkedHashSet<String>()
        for (dir in buildDirs) {
            val absPath = dir.absoluteFile.toPath().normalize()
            val canonPath = runCatching { dir.canonicalFile.toPath().normalize() }.getOrNull()
            val rel: Path? = when {
                canonPath != null && canonPath.startsWith(rootCanon) && canonPath != rootCanon -> {
                    if (absPath.startsWith(rootAbs)) {
                        val expectedCanon = rootCanon.resolve(rootAbs.relativize(absPath)).normalize()
                        if (canonPath == expectedCanon) rootCanon.relativize(canonPath) else null
                    } else {
                        rootCanon.relativize(canonPath)
                    }
                }
                absPath.startsWith(rootAbs) && absPath != rootAbs -> {
                    val expectedCanon = rootCanon.resolve(rootAbs.relativize(absPath)).normalize()
                    if (canonPath == null || canonPath == expectedCanon) rootAbs.relativize(absPath) else null
                }
                else -> null
            }
            if (rel == null) continue
            val relStr = rel.normalize().toString().replace(File.separatorChar, '/')
            if (relStr.isEmpty() || relStr == ".") continue
            val segments = relStr.split('/')
            if (segments.any { it == ".." || it == "src" }) continue
            result.add(relStr)
        }
        return result.toList()
    }

    private fun resolveWorkspaceRelativeDirs(rootDir: File, relativeBuildDirs: Collection<String>): Set<Path> {
        if (relativeBuildDirs.isEmpty()) return emptySet()
        val rootCanon = rootDir.canonicalFile.toPath().normalize()
        val out = LinkedHashSet<Path>()
        for (relRaw in relativeBuildDirs) {
            val unified = relRaw.trim().replace('\\', '/')
            if (unified.isEmpty() || unified.startsWith("/")) continue
            if (unified.length >= 2 && unified[0].isLetter() && unified[1] == ':') continue
            val segments = unified.split('/')
            if (segments.any { it == ".." || it == "src" }) continue
            val relPath = Paths.get(unified).normalize()
            if (relPath.isAbsolute || relPath.root != null) continue
            val candidate = rootCanon.resolve(relPath).normalize()
            if (candidate != rootCanon &&
                candidate.startsWith(rootCanon) &&
                candidate.toFile().canonicalFile.toPath().normalize() == candidate
            ) {
                out.add(candidate)
            }
        }
        return out
    }

    private fun safeBuildDirs(rootDir: File, dirs: Collection<File>): Set<Path> {
        val root = rootDir.canonicalFile.toPath().normalize()
        val original = rootDir.absoluteFile.toPath().normalize()
        return dirs.mapNotNull { file ->
            val path = file.absoluteFile.toPath().normalize()
            val candidate = if (path.startsWith(original)) root.resolve(original.relativize(path)).normalize() else path
            // Reject symlink aliases, including links to unrelated directories within this workspace.
            candidate.takeIf {
                it != root && it.startsWith(root) && root.relativize(it).none { part -> part.toString() == "src" } &&
                    it.toFile().canonicalFile.toPath().normalize() == it
            }
        }.toSet()
    }

    internal fun deleteBuildDirectories(
        rootDir: File,
        buildDirs: Collection<File> = emptyList(),
        relativeBuildDirs: Collection<String> = emptyList(),
        includeConventionBuildDirs: Boolean = false
    ) {
        val root = rootDir.canonicalFile.toPath().normalize()
        if (!Files.isDirectory(root)) return
        val targets = (safeBuildDirs(rootDir, buildDirs) + resolveWorkspaceRelativeDirs(rootDir, relativeBuildDirs)).toMutableSet()
        if ((buildDirs.isEmpty() && relativeBuildDirs.isEmpty()) || includeConventionBuildDirs) {
            Files.walkFileTree(root, object : SimpleFileVisitor<Path>() {
                override fun preVisitDirectory(dir: Path, attrs: BasicFileAttributes): FileVisitResult {
                    if (dir == root) return FileVisitResult.CONTINUE
                    val name = dir.fileName.toString()
                    if (isSkippedDirName(name) || name == ".gradle" || name == "src") {
                        return FileVisitResult.SKIP_SUBTREE
                    }
                    if (!isProjectBuild(root, dir)) return FileVisitResult.CONTINUE
                    targets.add(dir)
                    return FileVisitResult.SKIP_SUBTREE
                }
            })
        }
        for (target in targets) {
            if (!Files.isDirectory(target, LinkOption.NOFOLLOW_LINKS)) continue
            // walkFileTree does not follow links embedded in build outputs.
            Files.walkFileTree(target, object : SimpleFileVisitor<Path>() {
                override fun visitFile(file: Path, attrs: BasicFileAttributes): FileVisitResult {
                    Files.delete(file)
                    return FileVisitResult.CONTINUE
                }

                override fun postVisitDirectory(dir: Path, exc: java.io.IOException?): FileVisitResult {
                    if (exc != null) throw exc
                    Files.delete(dir)
                    return FileVisitResult.CONTINUE
                }
            })
        }
    }

    internal fun hashBuildOutputs(
        rootDir: File,
        explicitPatterns: List<String>,
        buildDirs: Collection<File> = emptyList(),
        relativeBuildDirs: Collection<String> = emptyList()
    ): Map<String, String> {
        val rootPath = rootDir.canonicalFile.toPath().normalize()
        if (!Files.isDirectory(rootPath)) return emptyMap()
        val configuredBuildDirs = safeBuildDirs(rootDir, buildDirs) + resolveWorkspaceRelativeDirs(rootDir, relativeBuildDirs)
        val collected = mutableListOf<Pair<String, File>>()
        Files.walkFileTree(rootPath, object : SimpleFileVisitor<Path>() {
            override fun preVisitDirectory(dir: Path, attrs: BasicFileAttributes): FileVisitResult {
                val name = dir.fileName?.toString().orEmpty()
                if (dir != rootPath && (isSkippedDirName(name) || name == ".gradle")) {
                    return FileVisitResult.SKIP_SUBTREE
                }
                return FileVisitResult.CONTINUE
            }

            override fun visitFile(file: Path, attrs: BasicFileAttributes): FileVisitResult {
                if (!attrs.isRegularFile) return FileVisitResult.CONTINUE
                val matchedBuildDir = findEnclosingBuildDir(rootPath, file, configuredBuildDirs)
                    ?: return FileVisitResult.CONTINUE
                val rel = rootPath.relativize(file).toString().replace(File.separatorChar, '/')
                val subRel = matchedBuildDir.relativize(file).toString().replace(File.separatorChar, '/')
                if (RewindArtifactAuditor.isExcludedArtifactPath(rel, includeTestReports = false) ||
                    RewindArtifactAuditor.isExcludedArtifactPath("build/$subRel", includeTestReports = false)
                ) {
                    return FileVisitResult.CONTINUE
                }
                if (explicitPatterns.isNotEmpty() &&
                    !RewindArtifactAuditor.matchesAnyPattern(rel, explicitPatterns)
                ) {
                    return FileVisitResult.CONTINUE
                }
                collected.add(rel to file.toFile())
                return FileVisitResult.CONTINUE
            }
        })

        val out = LinkedHashMap<String, String>()
        for ((rel, file) in collected.sortedBy { it.first }) {
            out[rel] = RewindArtifactAuditor.artifactSignature(file)
        }
        return out
    }

    internal fun snapshotBuildOutputs(
        projectDir: File,
        destSnapDir: File,
        buildDirs: Collection<File> = emptyList(),
        relativeBuildDirs: Collection<String> = emptyList()
    ): Int {
        RewindStaleOutputCleaner.deleteWithoutFollowingLinks(destSnapDir.toPath())
        destSnapDir.mkdirs()
        val rootPath = projectDir.canonicalFile.toPath().normalize()
        if (!Files.isDirectory(rootPath)) return 0
        val configuredBuildDirs = safeBuildDirs(projectDir, buildDirs) + resolveWorkspaceRelativeDirs(projectDir, relativeBuildDirs)
        var copiedArtifacts = 0
        Files.walkFileTree(rootPath, object : SimpleFileVisitor<Path>() {
            override fun preVisitDirectory(dir: Path, attrs: BasicFileAttributes): FileVisitResult {
                val name = dir.fileName?.toString().orEmpty()
                if (dir != rootPath && (isSkippedDirName(name) || name == ".gradle")) {
                    return FileVisitResult.SKIP_SUBTREE
                }
                return FileVisitResult.CONTINUE
            }

            override fun visitFile(file: Path, attrs: BasicFileAttributes): FileVisitResult {
                if (!attrs.isRegularFile || attrs.isSymbolicLink) return FileVisitResult.CONTINUE
                val matchedBuildDir = findEnclosingBuildDir(rootPath, file, configuredBuildDirs)
                    ?: return FileVisitResult.CONTINUE
                val rel = rootPath.relativize(file).toString().replace(File.separatorChar, '/')
                val subRel = matchedBuildDir.relativize(file).toString().replace(File.separatorChar, '/')
                if (RewindArtifactAuditor.isExcludedArtifactPath(rel, includeTestReports = false) ||
                    RewindArtifactAuditor.isExcludedArtifactPath("build/$subRel", includeTestReports = false)
                ) {
                    return FileVisitResult.CONTINUE
                }
                val dest = File(destSnapDir, rel)
                dest.parentFile.mkdirs()
                Files.copy(
                    file,
                    dest.toPath(),
                    StandardCopyOption.REPLACE_EXISTING,
                    StandardCopyOption.COPY_ATTRIBUTES
                )
                copiedArtifacts++
                return FileVisitResult.CONTINUE
            }
        })
        return copiedArtifacts
    }

    internal fun copyWorkspace(
        srcDir: File,
        destDir: File,
        excludeBuildAndGradle: Boolean,
        excludedBuildDirs: Collection<File> = emptyList(),
        excludedRelativeBuildDirs: Collection<String> = emptyList()
    ) {
        RewindStaleOutputCleaner.deleteWithoutFollowingLinks(destDir.toPath())
        destDir.mkdirs()
        val srcRoot = srcDir.canonicalFile.toPath().normalize()
        val excluded = safeBuildDirs(srcDir, excludedBuildDirs) + resolveWorkspaceRelativeDirs(srcDir, excludedRelativeBuildDirs)
        val dstRoot = destDir.canonicalFile.toPath().normalize()
        Files.walkFileTree(srcRoot, object : SimpleFileVisitor<Path>() {
            override fun preVisitDirectory(dir: Path, attrs: BasicFileAttributes): FileVisitResult {
                val name = dir.fileName?.toString().orEmpty()
                if (dir != srcRoot) {
                    if (isSkippedDirName(name)) {
                        return FileVisitResult.SKIP_SUBTREE
                    }
                    if (excludeBuildAndGradle && (name == ".gradle" || dir in excluded || isProjectBuild(srcRoot, dir))) {
                        return FileVisitResult.SKIP_SUBTREE
                    }
                }
                val rel = srcRoot.relativize(dir)
                Files.createDirectories(dstRoot.resolve(rel))
                return FileVisitResult.CONTINUE
            }

            override fun visitFile(file: Path, attrs: BasicFileAttributes): FileVisitResult {
                val rel = srcRoot.relativize(file)
                val target = dstRoot.resolve(rel)
                Files.createDirectories(target.parent)
                Files.copy(
                    file,
                    target,
                    StandardCopyOption.REPLACE_EXISTING,
                    StandardCopyOption.COPY_ATTRIBUTES
                )
                return FileVisitResult.CONTINUE
            }
        })
    }

    internal fun signatureSha256(filesMap: Map<String, String>): String {
        val digest = MessageDigest.getInstance("SHA-256")
        for ((rel, hash) in filesMap.entries.sortedBy { it.key }) {
            digest.update("$rel=$hash\n".toByteArray(StandardCharsets.UTF_8))
        }
        val bytes = digest.digest()
        val hexChars = CharArray(bytes.size * 2)
        val digits = "0123456789abcdef"
        for (i in bytes.indices) {
            val v = bytes[i].toInt() and 0xFF
            hexChars[i * 2] = digits[v ushr 4]
            hexChars[i * 2 + 1] = digits[v and 0x0F]
        }
        return "sha256:" + String(hexChars)
    }

    private fun findEnclosingBuildDir(root: Path, file: Path, configuredBuildDirs: Set<Path>): Path? =
        generateSequence(file.parent) { it.parent }
            .takeWhile { it != root }
            .firstOrNull { it in configuredBuildDirs || isProjectBuild(root, it) }

    private fun isUnderBuildDir(root: Path, file: Path): Boolean =
        findEnclosingBuildDir(root, file, emptySet()) != null
}
