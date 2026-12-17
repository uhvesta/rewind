package dev.rewind.gradle

import org.gradle.api.Task
import org.gradle.api.artifacts.Configuration
import org.gradle.api.internal.TaskOutputsInternal
import org.gradle.api.internal.tasks.DefaultTaskOutputs
import org.gradle.api.tasks.JavaExec
import org.gradle.api.tasks.compile.AbstractCompile
import org.gradle.api.tasks.testing.Test
import org.gradle.internal.file.TreeType
import org.gradle.internal.properties.OutputFilePropertyType
import org.gradle.internal.properties.PropertyValue
import org.gradle.internal.properties.PropertyVisitor
import java.io.File
import java.nio.file.Files
import java.nio.file.StandardCopyOption
import java.util.TreeMap
import java.util.TreeSet
import java.util.concurrent.ConcurrentHashMap

/**
 * Task input-fingerprint snapshotting and diffing for `#16` (`-Prewind.explainCache=true` / `rewindExplainCache`).
 */
internal object RewindCacheExplainSupport {
    const val SCHEMA_FINGERPRINTS = "rewind-cache-fingerprints/v1"
    const val SCHEMA_EXPLAIN = "rewind-cache-explain/v1"

    internal data class InputFileFingerprint(
        val path: String,
        val size: Long,
        val mtimeMillis: Long,
        val sha256: String?
    )

    internal data class TaskFingerprint(
        val taskPath: String,
        val hasActions: Boolean,
        val isTestTask: Boolean,
        val outcome: String,
        val isIncremental: Boolean,
        val executionReasons: List<String>,
        val inputProperties: Map<String, String>,
        val inputFiles: List<InputFileFingerprint>,
        val absolutePathLeaks: List<RewindHermeticityAuditor.AbsolutePathLeak>,
        val dependencyHashes: Map<String, String> = emptyMap(),
        val outputFiles: List<String> = emptyList(),
        val outputDirs: List<String> = emptyList(),
        val dependsOn: List<String> = emptyList(),
        val inputDirs: List<String> = emptyList(),
        val emptyInputDirs: List<String> = emptyList()
    )

    internal data class ChangedInputFile(
        val path: String,
        val changeKind: String,
        val previousSha256: String?,
        val currentSha256: String?,
        val previousSize: Long?,
        val currentSize: Long?,
        val previousMtimeMillis: Long?,
        val currentMtimeMillis: Long?
    )

    internal data class ChangedInputProperty(
        val key: String,
        val changeKind: String,
        val previousValue: String?,
        val currentValue: String?
    )

    internal data class ChangedDependency(
        val coordinate: String,
        val changeKind: String,
        val previousSha256: String?,
        val currentSha256: String?
    )

    internal data class ChangedInputDir(
        val path: String,
        val changeKind: String
    )

    internal data class CacheMissExplanation(
        val taskPath: String,
        val outcome: String,
        val missKind: String,
        val hadPreviousFingerprint: Boolean,
        val isTestTask: Boolean,
        val executionReasons: List<String>,
        val changedInputFiles: List<ChangedInputFile>,
        val changedInputProperties: List<ChangedInputProperty>,
        val absolutePathLeaks: List<RewindHermeticityAuditor.AbsolutePathLeak>,
        val changedDependencies: List<ChangedDependency> = emptyList(),
        val changedInputDirs: List<ChangedInputDir> = emptyList(),
        val summary: String
    )

    internal data class CacheExplainSummary(
        val totalTasks: Int,
        val upToDateCount: Int,
        val fromCacheCount: Int,
        val executedCount: Int,
        val explainedMissCount: Int,
        val changedInputFilesCount: Int,
        val changedInputPropertiesCount: Int,
        val absolutePathLeaksCount: Int,
        val changedDependenciesCount: Int = 0,
        val changedInputDirsCount: Int = 0
    )

    internal data class CacheExplainReport(
        val schemaVersion: String,
        val status: String,
        val baselineLabel: String,
        val currentLabel: String,
        val summary: CacheExplainSummary,
        val cacheMisses: List<CacheMissExplanation>
    )

    private fun isRewindInternalTaskPath(taskPath: String): Boolean {
        val name = taskPath.substringAfterLast(':')
        return name.startsWith("rewind")
    }

    internal data class TaskOutputsAndDeps(
        val outputFiles: List<String>,
        val outputDirs: List<String>,
        val dependsOn: List<String>
    )

    internal fun collectTaskDependencies(
        task: Task,
        precomputedDependsOn: Collection<String> = emptyList()
    ): List<String> {
        val deps = TreeSet<String>()
        for (p in precomputedDependsOn) {
            if (p != task.path && !isRewindInternalTaskPath(p)) {
                deps.add(p)
            }
        }
        runCatching {
            for (d in task.taskDependencies.getDependencies(task)) {
                if (d.path != task.path && !isRewindInternalTaskPath(d.path)) {
                    deps.add(d.path)
                }
            }
        }
        runCatching {
            for (d in task.inputs.files.buildDependencies.getDependencies(task)) {
                if (d.path != task.path && !isRewindInternalTaskPath(d.path)) {
                    deps.add(d.path)
                }
            }
        }
        val cpDeps = when (task) {
            is AbstractCompile -> runCatching { task.classpath.buildDependencies.getDependencies(task) }.getOrDefault(emptySet())
            is Test -> runCatching { task.classpath.buildDependencies.getDependencies(task) }.getOrDefault(emptySet())
            is JavaExec -> runCatching { task.classpath.buildDependencies.getDependencies(task) }.getOrDefault(emptySet())
            else -> emptySet()
        }
        for (d in cpDeps) {
            if (d.path != task.path && !isRewindInternalTaskPath(d.path)) {
                deps.add(d.path)
            }
        }
        return deps.toList()
    }

    internal fun reconcileOutputFilesAndDirs(
        outputFiles: Collection<String>,
        outputDirs: Collection<String>
    ): Pair<List<String>, List<String>> {
        val dirs = TreeSet<String>()
        for (d in outputDirs) {
            if (d.isNotEmpty()) {
                dirs.add(d)
            }
        }
        val normalizedDirKeys = dirs.mapTo(HashSet()) { it.trimEnd('/') }
        val files = TreeSet<String>()
        for (f in outputFiles) {
            if (f !in dirs && f.trimEnd('/') !in normalizedDirKeys) {
                files.add(f)
            }
        }
        return files.toList() to dirs.toList()
    }

    internal fun collectTaskOutputsAndDependencies(
        task: Task,
        rootDir: File,
        precomputedDependsOn: Collection<String> = emptyList()
    ): TaskOutputsAndDeps {
        val rootPath = rootDir.canonicalFile.toPath().normalize()
        fun resolveSafe(p: java.nio.file.Path): java.nio.file.Path {
            val resolved = RewindHermeticityAuditor.resolvePathPreservingSymlinks(p)
            return if (RewindHermeticityAuditor.hasParentSegment(resolved)) resolved else resolved.normalize()
        }
        val tempDirPath = runCatching {
            resolveSafe(task.temporaryDir.toPath())
        }.getOrNull()
        val outputFiles = TreeSet<String>()
        val outputDirs = TreeSet<String>()

        fun formatPath(file: File): String {
            val p = resolveSafe(file.toPath())
            return if (p.startsWith(rootPath)) {
                RewindHermeticityAuditor.displayPath(p, rootPath)
            } else {
                p.toString().replace(File.separatorChar, '/')
            }
        }

        val declaredOutputs = LinkedHashMap<File, Boolean>()
        var unpackedFromMetadata = false
        val defaultOutputs = task.outputs as? DefaultTaskOutputs
        if (defaultOutputs != null) {
            runCatching {
                for (spec in defaultOutputs.fileProperties) {
                    val isDirByType = spec.outputType == TreeType.DIRECTORY
                    val files = runCatching { spec.propertyFiles.files }.getOrElse {
                        runCatching { listOf(spec.outputFile) }.getOrDefault(emptyList())
                    }
                    for (outFile in files) {
                        val isDir = isDirByType || outFile.isDirectory
                        declaredOutputs[outFile] = (declaredOutputs[outFile] == true) || isDir
                    }
                }
                unpackedFromMetadata = true
            }
        }
        if (!unpackedFromMetadata) {
            val outputsInternal = task.outputs as? TaskOutputsInternal
            if (outputsInternal != null) {
                runCatching {
                    outputsInternal.visitRegisteredProperties(object : PropertyVisitor {
                        override fun visitOutputFileProperty(
                            propertyName: String,
                            optional: Boolean,
                            value: PropertyValue,
                            filePropertyType: OutputFilePropertyType
                        ) {
                            val isDirByType = filePropertyType == OutputFilePropertyType.DIRECTORY ||
                                filePropertyType == OutputFilePropertyType.DIRECTORIES
                            val files = RewindHermeticityAuditor.resolvePropertyFiles(runCatching { value.call() }.getOrNull())
                            for (outFile in files) {
                                val isDir = isDirByType || outFile.isDirectory
                                declaredOutputs[outFile] = (declaredOutputs[outFile] == true) || isDir
                            }
                        }
                    })
                    unpackedFromMetadata = true
                }
            }
        }
        if (!unpackedFromMetadata) {
            declaredOutputs.clear()
            runCatching {
                for (outFile in task.outputs.files.files) {
                    declaredOutputs[outFile] = (declaredOutputs[outFile] == true) || outFile.isDirectory
                }
            }
        }

        for ((outFile, isDir) in declaredOutputs) {
            val p = resolveSafe(outFile.toPath())
            if (tempDirPath != null && (p == tempDirPath || p.startsWith(tempDirPath))) continue
            val formatted = formatPath(outFile)
            if (isDir) {
                outputDirs.add(formatted)
                if (outFile.isDirectory) {
                    for (child in RewindHermeticityAuditor.expandRegularFiles(setOf(outFile))) {
                        val cp = resolveSafe(child.toPath())
                        if (tempDirPath != null && (cp == tempDirPath || cp.startsWith(tempDirPath))) continue
                        outputFiles.add(formatPath(child))
                    }
                }
            } else {
                outputFiles.add(formatted)
            }
        }

        val (reconciledFiles, reconciledDirs) = reconcileOutputFilesAndDirs(outputFiles, outputDirs)
        return TaskOutputsAndDeps(
            outputFiles = reconciledFiles,
            outputDirs = reconciledDirs,
            dependsOn = collectTaskDependencies(task, precomputedDependsOn)
        )
    }

    internal fun captureTaskFingerprint(
        task: Task,
        projectDir: File,
        rootDir: File,
        fileHashCache: ConcurrentHashMap<String, String>? = null,
        precomputedDependsOn: Collection<String> = emptyList(),
        precomputedEffectiveInputs: RewindHermeticityAuditor.EffectiveTaskInputs? = null
    ): TaskFingerprint {
        val rootPath = rootDir.canonicalFile.toPath().normalize()
        val inputProps = RewindHermeticityAuditor.collectTaskInputPropertiesPreservingPaths(task)
        val absLeaks = RewindHermeticityAuditor.detectAbsolutePathLeaks(task, projectDir, rootDir)
        val depHashes = collectResolvedDependencyHashes(task, fileHashCache)
        val outputsAndDeps = collectTaskOutputsAndDependencies(task, rootDir, precomputedDependsOn)

        val byPath = TreeMap<String, InputFileFingerprint>()
        val emptyInputDirs = TreeSet<String>()
        runCatching {
            val effectiveInputs = precomputedEffectiveInputs
                ?: RewindHermeticityAuditor.collectEffectiveTaskInputs(task)
            val snapshots = RewindHermeticityAuditor.snapshotMatchedInputFiles(
                effectiveInputs.matchedFiles,
                rootDir,
                rootPath
            )
            for ((keyPath, snap) in snapshots) {
                val p = snap.canonicalPath
                val f = snap.file
                val size = if (Files.isRegularFile(p)) f.length() else 0L
                val mtime = if (Files.exists(p)) f.lastModified() else 0L
                val hash = if (Files.isRegularFile(p)) {
                    runCatching { RewindArtifactAuditor.sha256(p.toFile()) }.getOrNull()
                } else {
                    null
                }
                byPath[keyPath] = InputFileFingerprint(keyPath, size, mtime, hash)
            }
            emptyInputDirs.addAll(
                RewindHermeticityAuditor.collectFormattedDirectoryPaths(
                    effectiveInputs.emptyInputDirs,
                    rootDir,
                    rootPath
                )
            )
        }

        return TaskFingerprint(
            taskPath = task.path,
            hasActions = task.actions.isNotEmpty(),
            isTestTask = task is Test,
            outcome = "UNKNOWN",
            isIncremental = false,
            executionReasons = emptyList(),
            inputProperties = inputProps,
            inputFiles = byPath.values.toList(),
            absolutePathLeaks = absLeaks,
            dependencyHashes = depHashes,
            outputFiles = outputsAndDeps.outputFiles,
            outputDirs = outputsAndDeps.outputDirs,
            dependsOn = outputsAndDeps.dependsOn,
            inputDirs = emptyList(),
            emptyInputDirs = emptyInputDirs.toList()
        )
    }

    fun mergePostExecutionOutputsAndDeps(
        existing: TaskFingerprint,
        task: Task,
        rootDir: File,
        precomputedDependsOn: Collection<String> = emptyList()
    ): TaskFingerprint {
        val fresh = collectTaskOutputsAndDependencies(task, rootDir, precomputedDependsOn)
        val (mergedFiles, mergedDirs) = reconcileOutputFilesAndDirs(
            fresh.outputFiles,
            fresh.outputDirs
        )
        val mergedDeps = (existing.dependsOn + fresh.dependsOn).toSortedSet().toList()
        return existing.copy(
            outputFiles = mergedFiles,
            outputDirs = mergedDirs,
            dependsOn = mergedDeps
        )
    }

    internal fun collectResolvedDependencyHashes(
        task: Task,
        fileHashCache: ConcurrentHashMap<String, String>? = null
    ): Map<String, String> {
        val result = TreeMap<String, String>()
        runCatching {
            val configs = task.project.configurations.toList()
            for (cfg in configs) {
                if (cfg.state != Configuration.State.RESOLVED) continue
                val artifacts = runCatching {
                    cfg.resolvedConfiguration.lenientConfiguration.artifacts
                }.getOrElse {
                    runCatching { cfg.resolvedConfiguration.resolvedArtifacts }.getOrDefault(emptySet())
                }
                for (artifact in artifacts) {
                    val mv = runCatching { artifact.moduleVersion.id }.getOrNull() ?: continue
                    val group = mv.group.orEmpty()
                    val name = mv.name.orEmpty()
                    val version = mv.version.orEmpty()
                    if (name.isEmpty()) continue
                    val classifier = runCatching { artifact.classifier }.getOrNull()?.takeIf { it.isNotBlank() }
                    val coord = buildString {
                        if (group.isNotEmpty()) {
                            append(group).append(':')
                        }
                        append(name).append(':').append(version)
                        if (classifier != null) {
                            append(':').append(classifier)
                        }
                    }
                    val file = runCatching { artifact.file }.getOrNull() ?: continue
                    if (!file.isFile) continue
                    val cacheKey = "${file.absolutePath}|${file.length()}|${file.lastModified()}"
                    val sha = fileHashCache?.get(cacheKey) ?: runCatching {
                        RewindArtifactAuditor.sha256(file)
                    }.getOrNull()?.also { computed ->
                        fileHashCache?.putIfAbsent(cacheKey, computed)
                    }
                    if (sha != null) {
                        result[coord] = sha
                    }
                }
            }
        }
        return result
    }

    fun mergeOutcomes(
        captured: Map<String, TaskFingerprint>,
        outcomes: List<RewindHermeticityAuditor.CacheTaskOutcome>,
        precomputedOutputsAndDeps: Map<String, TaskOutputsAndDeps> = emptyMap()
    ): List<TaskFingerprint> {
        val outcomeByPath = outcomes.associateBy { it.taskPath }
        val allPaths = (captured.keys + outcomeByPath.keys + precomputedOutputsAndDeps.keys)
            .filterNot { it == ":rewindExplainCache" || it.endsWith(":rewindExplainCache") || isRewindInternalTaskPath(it) }
            .toSortedSet()
        val merged = mutableListOf<TaskFingerprint>()
        for (path in allPaths) {
            val snap = captured[path]
            val out = outcomeByPath[path]
            val pre = precomputedOutputsAndDeps[path]
            if (snap != null) {
                val (mergedOutFiles, mergedOutDirs) = if (pre != null) {
                    val authoritativeDirPrefixes = snap.outputDirs.mapNotNull { dir ->
                        val norm = dir.trimEnd('/')
                        if (norm.isEmpty()) null else "$norm/"
                    }
                    val filteredPreFiles = pre.outputFiles.filterNot { preFile ->
                        authoritativeDirPrefixes.any { prefix -> preFile.startsWith(prefix) }
                    }
                    reconcileOutputFilesAndDirs(
                        snap.outputFiles + filteredPreFiles,
                        snap.outputDirs + pre.outputDirs
                    )
                } else {
                    reconcileOutputFilesAndDirs(snap.outputFiles, snap.outputDirs)
                }
                val mergedDeps = if (pre != null) (snap.dependsOn + pre.dependsOn).toSortedSet().toList() else snap.dependsOn
                merged.add(
                    snap.copy(
                        outcome = out?.outcome ?: snap.outcome,
                        isIncremental = out?.isIncremental ?: snap.isIncremental,
                        executionReasons = out?.executionReasons ?: snap.executionReasons,
                        outputFiles = mergedOutFiles,
                        outputDirs = mergedOutDirs,
                        dependsOn = mergedDeps
                    )
                )
            } else if (out != null) {
                val (reconciledOutFiles, reconciledOutDirs) = reconcileOutputFilesAndDirs(
                    pre?.outputFiles.orEmpty(),
                    pre?.outputDirs.orEmpty()
                )
                merged.add(
                    TaskFingerprint(
                        taskPath = path,
                        hasActions = true,
                        isTestTask = false,
                        outcome = out.outcome,
                        isIncremental = out.isIncremental,
                        executionReasons = out.executionReasons,
                        inputProperties = emptyMap(),
                        inputFiles = emptyList(),
                        absolutePathLeaks = emptyList(),
                        outputFiles = reconciledOutFiles,
                        outputDirs = reconciledOutDirs,
                        dependsOn = pre?.dependsOn.orEmpty()
                    )
                )
            }
        }
        return merged
    }

    fun mergeFingerprints(
        previousRecords: List<TaskFingerprint>,
        currentRecords: List<TaskFingerprint>
    ): List<TaskFingerprint> {
        val merged = TreeMap<String, TaskFingerprint>()
        for (rec in previousRecords) {
            merged[rec.taskPath] = rec
        }
        for (rec in currentRecords) {
            merged[rec.taskPath] = rec
        }
        return merged.values.toList()
    }

    fun writeFingerprintsAndExplain(
        rootDir: File,
        requestedTasks: List<String>,
        tasks: List<TaskFingerprint>,
        fingerprintsFile: File,
        prevFingerprintsFile: File,
        explainFile: File
    ): CacheExplainReport? {
        fingerprintsFile.parentFile.mkdirs()

        var previousTasks: List<TaskFingerprint>? = null
        if (fingerprintsFile.isFile) {
            Files.copy(
                fingerprintsFile.toPath(),
                prevFingerprintsFile.toPath(),
                StandardCopyOption.REPLACE_EXISTING
            )
            previousTasks = runCatching { readFingerprintsFile(prevFingerprintsFile) }.getOrNull()
        }

        val mergedForStore = if (previousTasks != null) {
            mergeFingerprints(previousTasks, tasks)
        } else {
            tasks
        }
        fingerprintsFile.writeText(serializeFingerprintsJson(rootDir, requestedTasks, mergedForStore))

        if (previousTasks == null) {
            return null
        }

        val report = diffFingerprints(
            baselineTasks = previousTasks,
            currentTasks = tasks,
            baselineLabel = prevFingerprintsFile.name,
            currentLabel = fingerprintsFile.name
        )
        explainFile.parentFile.mkdirs()
        explainFile.writeText(serializeExplainReportJson(report))
        return report
    }

    fun diffFingerprintsFiles(
        baselineFile: File,
        currentFile: File,
        explainFile: File
    ): CacheExplainReport {
        val baselineTasks = readFingerprintsFile(baselineFile)
        val currentTasks = readFingerprintsFile(currentFile)
        val report = diffFingerprints(
            baselineTasks = baselineTasks,
            currentTasks = currentTasks,
            baselineLabel = baselineFile.name,
            currentLabel = currentFile.name
        )
        explainFile.parentFile.mkdirs()
        explainFile.writeText(serializeExplainReportJson(report))
        return report
    }

    fun diffFingerprints(
        baselineTasks: List<TaskFingerprint>,
        currentTasks: List<TaskFingerprint>,
        baselineLabel: String = "previous",
        currentLabel: String = "current"
    ): CacheExplainReport {
        val prevByPath = baselineTasks.associateBy { it.taskPath }
        val misses = mutableListOf<CacheMissExplanation>()

        for (cur in currentTasks.sortedBy { it.taskPath }) {
            if (!cur.hasActions) continue
            if (cur.taskPath.substringAfterLast(':') == "rewindExplainCache") continue
            if (cur.outcome != "EXECUTED" && cur.outcome != "FAILED") continue

            val prev = prevByPath[cur.taskPath]
            if (prev == null) {
                val noPrevSummary = buildMissSummary(
                    taskPath = cur.taskPath,
                    outcome = cur.outcome,
                    hadPrev = false,
                    changedFiles = emptyList(),
                    changedProps = emptyList(),
                    absLeaks = cur.absolutePathLeaks,
                    reasons = cur.executionReasons
                )
                misses.add(
                    CacheMissExplanation(
                        taskPath = cur.taskPath,
                        outcome = cur.outcome,
                        missKind = "no_previous_fingerprint",
                        hadPreviousFingerprint = false,
                        isTestTask = cur.isTestTask,
                        executionReasons = cur.executionReasons,
                        changedInputFiles = emptyList(),
                        changedInputProperties = emptyList(),
                        absolutePathLeaks = cur.absolutePathLeaks,
                        summary = noPrevSummary
                    )
                )
                continue
            }

            val changedFiles = diffInputFiles(prev.inputFiles, cur.inputFiles)
            val changedDirs = diffInputDirs(prev, cur)
            val changedProps = diffInputProperties(prev.inputProperties, cur.inputProperties)
            val changedDeps = diffDependencyHashes(prev.dependencyHashes, cur.dependencyHashes)
            val isForcedRerun = cur.executionReasons.any {
                it.contains("--rerun-tasks", ignoreCase = true)
            }
            val missKind = when {
                changedFiles.isNotEmpty() ||
                    changedDirs.isNotEmpty() ||
                    changedProps.isNotEmpty() ||
                    changedDeps.isNotEmpty() -> "input_changed"
                isForcedRerun -> "forced_rerun"
                else -> "execution_reason_only"
            }

            misses.add(
                CacheMissExplanation(
                    taskPath = cur.taskPath,
                    outcome = cur.outcome,
                    missKind = missKind,
                    hadPreviousFingerprint = true,
                    isTestTask = cur.isTestTask,
                    executionReasons = cur.executionReasons,
                    changedInputFiles = changedFiles,
                    changedInputProperties = changedProps,
                    absolutePathLeaks = cur.absolutePathLeaks,
                    changedDependencies = changedDeps,
                    changedInputDirs = changedDirs,
                    summary = buildMissSummary(
                        taskPath = cur.taskPath,
                        outcome = cur.outcome,
                        hadPrev = true,
                        changedFiles = changedFiles,
                        changedProps = changedProps,
                        absLeaks = cur.absolutePathLeaks,
                        changedDeps = changedDeps,
                        changedDirs = changedDirs,
                        reasons = cur.executionReasons
                    )
                )
            )
        }

        val relevant = currentTasks.filter {
            it.hasActions && it.taskPath.substringAfterLast(':') != "rewindExplainCache"
        }
        val summary = CacheExplainSummary(
            totalTasks = relevant.size,
            upToDateCount = relevant.count { it.outcome == "UP-TO-DATE" },
            fromCacheCount = relevant.count { it.outcome == "FROM-CACHE" },
            executedCount = relevant.count { it.outcome == "EXECUTED" },
            explainedMissCount = misses.size,
            changedInputFilesCount = misses.sumOf { it.changedInputFiles.size },
            changedInputPropertiesCount = misses.sumOf { it.changedInputProperties.size },
            absolutePathLeaksCount = misses.sumOf { it.absolutePathLeaks.size },
            changedDependenciesCount = misses.sumOf { it.changedDependencies.size },
            changedInputDirsCount = misses.sumOf { it.changedInputDirs.size }
        )

        val status = if (misses.isEmpty()) "clean" else "cache_misses_explained"
        return CacheExplainReport(
            schemaVersion = SCHEMA_EXPLAIN,
            status = status,
            baselineLabel = baselineLabel,
            currentLabel = currentLabel,
            summary = summary,
            cacheMisses = misses
        )
    }

    private fun buildMissSummary(
        taskPath: String,
        outcome: String,
        hadPrev: Boolean,
        changedFiles: List<ChangedInputFile>,
        changedProps: List<ChangedInputProperty>,
        absLeaks: List<RewindHermeticityAuditor.AbsolutePathLeak>,
        changedDeps: List<ChangedDependency> = emptyList(),
        changedDirs: List<ChangedInputDir> = emptyList(),
        reasons: List<String> = emptyList()
    ): String {
        val parts = mutableListOf<String>()
        if (changedFiles.isNotEmpty()) {
            parts.add(
                "${changedFiles.size} changed input file(s): " +
                    changedFiles.take(3).joinToString(", ") { "${it.path} (${it.changeKind})" }
            )
        }
        if (changedDirs.isNotEmpty()) {
            parts.add(
                "${changedDirs.size} changed input directory(ies): " +
                    changedDirs.take(3).joinToString(", ") { "${it.path} (${it.changeKind})" }
            )
        }
        if (changedProps.isNotEmpty()) {
            parts.add(
                "${changedProps.size} changed input property(ies): " +
                    changedProps.take(3).joinToString(", ") { "${it.key} (${it.changeKind})" }
            )
        }
        if (changedDeps.isNotEmpty()) {
            parts.add(
                "${changedDeps.size} changed dependency(ies): " +
                    changedDeps.take(3).joinToString(", ") { "${it.coordinate} (${it.changeKind})" }
            )
        }
        if (absLeaks.isNotEmpty()) {
            parts.add(
                "${absLeaks.size} absolute path leak(s): " +
                    absLeaks.take(3).joinToString(", ") { "${it.propertyKey} (${it.matchedKind})" }
            )
        }
        if (parts.isEmpty() && reasons.isNotEmpty()) {
            parts.add(reasons.joinToString("; "))
        }
        if (parts.isEmpty()) {
            parts.add(
                if (!hadPrev) "No previous fingerprint recorded for '$taskPath'."
                else "Task '$taskPath' re-executed ($outcome)."
            )
        }
        return parts.joinToString("; ")
    }

    private fun diffInputDirs(
        prev: TaskFingerprint,
        cur: TaskFingerprint
    ): List<ChangedInputDir> {
        val prevDirs = (prev.inputDirs + prev.emptyInputDirs).toSortedSet()
        val curDirs = (cur.inputDirs + cur.emptyInputDirs).toSortedSet()
        val allPaths = (prevDirs + curDirs).toSortedSet()
        val changed = mutableListOf<ChangedInputDir>()
        for (path in allPaths) {
            val inPrev = path in prevDirs
            val inCur = path in curDirs
            when {
                !inPrev && inCur -> changed.add(ChangedInputDir(path, "added"))
                inPrev && !inCur -> changed.add(ChangedInputDir(path, "removed"))
            }
        }
        return changed
    }

    private fun diffInputFiles(
        prevFiles: List<InputFileFingerprint>,
        currFiles: List<InputFileFingerprint>
    ): List<ChangedInputFile> {
        val prev = prevFiles.associateBy { it.path }
        val cur = currFiles.associateBy { it.path }
        val allPaths = (prev.keys + cur.keys).toSortedSet()
        val changed = mutableListOf<ChangedInputFile>()
        for (path in allPaths) {
            val p = prev[path]
            val c = cur[path]
            when {
                p == null && c != null -> changed.add(
                    ChangedInputFile(path, "added", null, c.sha256, null, c.size, null, c.mtimeMillis)
                )
                p != null && c == null -> changed.add(
                    ChangedInputFile(path, "removed", p.sha256, null, p.size, null, p.mtimeMillis, null)
                )
                p != null && c != null -> {
                    if (p.sha256 != c.sha256) {
                        changed.add(
                            ChangedInputFile(
                                path,
                                "content_changed",
                                p.sha256,
                                c.sha256,
                                p.size,
                                c.size,
                                p.mtimeMillis,
                                c.mtimeMillis
                            )
                        )
                    } else if (p.size != c.size || p.mtimeMillis != c.mtimeMillis) {
                        changed.add(
                            ChangedInputFile(
                                path,
                                "metadata_only_changed",
                                p.sha256,
                                c.sha256,
                                p.size,
                                c.size,
                                p.mtimeMillis,
                                c.mtimeMillis
                            )
                        )
                    }
                }
            }
        }
        return changed
    }

    private fun diffInputProperties(
        prev: Map<String, String>,
        cur: Map<String, String>
    ): List<ChangedInputProperty> {
        val allKeys = (prev.keys + cur.keys).toSortedSet()
        val changed = mutableListOf<ChangedInputProperty>()
        for (key in allKeys) {
            val p = prev[key]
            val c = cur[key]
            when {
                p == null && c != null -> changed.add(ChangedInputProperty(key, "added", null, c))
                p != null && c == null -> changed.add(ChangedInputProperty(key, "removed", p, null))
                p != null && c != null && p != c -> changed.add(ChangedInputProperty(key, "changed", p, c))
            }
        }
        return changed
    }

    private fun diffDependencyHashes(
        prev: Map<String, String>,
        cur: Map<String, String>
    ): List<ChangedDependency> {
        val allCoords = (prev.keys + cur.keys).toSortedSet()
        val changed = mutableListOf<ChangedDependency>()
        for (coord in allCoords) {
            val p = prev[coord]
            val c = cur[coord]
            when {
                p == null && c != null -> changed.add(ChangedDependency(coord, "added", null, c))
                p != null && c == null -> changed.add(ChangedDependency(coord, "removed", p, null))
                p != null && c != null && p != c -> changed.add(ChangedDependency(coord, "changed", p, c))
            }
        }
        return changed
    }

    fun serializeFingerprintsJson(
        rootDir: File,
        requestedTasks: List<String>,
        tasks: List<TaskFingerprint>
    ): String {
        val obj = linkedMapOf<String, Any?>(
            "schemaVersion" to SCHEMA_FINGERPRINTS,
            "rootDir" to rootDir.canonicalFile.absolutePath.replace(File.separatorChar, '/'),
            "requestedTasks" to requestedTasks,
            "tasks" to tasks.map { t ->
                val (reconciledOutFiles, reconciledOutDirs) = reconcileOutputFilesAndDirs(t.outputFiles, t.outputDirs)
                linkedMapOf(
                    "taskPath" to t.taskPath,
                    "hasActions" to t.hasActions,
                    "isTestTask" to t.isTestTask,
                    "outcome" to t.outcome,
                    "isIncremental" to t.isIncremental,
                    "executionReasons" to t.executionReasons,
                    "inputProperties" to t.inputProperties,
                    "inputFiles" to t.inputFiles.sortedBy { it.path }.map { f ->
                        linkedMapOf(
                            "path" to f.path,
                            "size" to f.size,
                            "mtimeMillis" to f.mtimeMillis,
                            "sha256" to f.sha256
                        )
                    },
                    "inputDirs" to t.inputDirs,
                    "emptyInputDirs" to t.emptyInputDirs,
                    "absolutePathLeaks" to t.absolutePathLeaks.map { l ->
                        linkedMapOf(
                            "propertyKey" to l.propertyKey,
                            "matchedKind" to l.matchedKind,
                            "value" to l.value
                        )
                    },
                    "dependencyHashes" to t.dependencyHashes,
                    "outputFiles" to reconciledOutFiles,
                    "outputDirs" to reconciledOutDirs,
                    "dependsOn" to t.dependsOn
                )
            }
        )
        return RewindJson.write(obj)
    }

    fun readFingerprintsFile(file: File): List<TaskFingerprint> {
        val root = RewindJson.asObject(RewindJson.parse(file.readText()))
        val rawTasks = RewindJson.asArray(root["tasks"])
        return rawTasks.mapNotNull { item ->
            val obj = item as? Map<*, *> ?: return@mapNotNull null
            val taskPath = RewindJson.asString(obj["taskPath"]) ?: return@mapNotNull null
            val inputFiles = parseInputFiles(obj["inputFiles"])
            val leaks = parseAbsolutePathLeaks(RewindJson.asArray(obj["absolutePathLeaks"]))
            val depHashes = RewindJson.asStringMap(obj["dependencyHashes"])
            TaskFingerprint(
                taskPath = taskPath,
                hasActions = RewindJson.asBoolean(obj["hasActions"], default = true),
                isTestTask = RewindJson.asBoolean(obj["isTestTask"]),
                outcome = RewindJson.asString(obj["outcome"]) ?: "UNKNOWN",
                isIncremental = RewindJson.asBoolean(obj["isIncremental"]),
                executionReasons = RewindJson.asStringList(obj["executionReasons"]),
                inputProperties = RewindJson.asStringMap(obj["inputProperties"]),
                inputFiles = inputFiles,
                absolutePathLeaks = leaks,
                dependencyHashes = depHashes,
                outputFiles = RewindJson.asStringList(obj["outputFiles"]),
                outputDirs = RewindJson.asStringList(obj["outputDirs"]),
                dependsOn = RewindJson.asStringList(obj["dependsOn"]),
                inputDirs = RewindJson.asStringList(obj["inputDirs"]),
                emptyInputDirs = RewindJson.asStringList(obj["emptyInputDirs"])
            )
        }
    }

    private fun parseInputFiles(rawFiles: Any?): List<InputFileFingerprint> {
        val byPath = TreeMap<String, InputFileFingerprint>()
        when (rawFiles) {
            is List<*> -> {
                for (item in rawFiles) {
                    val fObj = item as? Map<*, *> ?: continue
                    val path = RewindJson.asString(fObj["path"]) ?: continue
                    byPath[path] = InputFileFingerprint(
                        path = path,
                        size = RewindJson.asLong(fObj["size"]),
                        mtimeMillis = RewindJson.asLong(fObj["mtimeMillis"]),
                        sha256 = RewindJson.asString(fObj["sha256"])
                    )
                }
            }
            is Map<*, *> -> {
                for ((k, v) in rawFiles) {
                    val path = k?.toString() ?: continue
                    val fObj = v as? Map<*, *> ?: continue
                    byPath[path] = InputFileFingerprint(
                        path = path,
                        size = RewindJson.asLong(fObj["size"]),
                        mtimeMillis = RewindJson.asLong(fObj["mtimeMillis"]),
                        sha256 = RewindJson.asString(fObj["sha256"])
                    )
                }
            }
        }
        return byPath.values.toList()
    }

    private fun parseAbsolutePathLeaks(rawLeaks: List<Any?>): List<RewindHermeticityAuditor.AbsolutePathLeak> =
        rawLeaks.mapNotNull { lItem ->
            val lObj = lItem as? Map<*, *> ?: return@mapNotNull null
            val propKey = RewindJson.asString(lObj["propertyKey"]) ?: return@mapNotNull null
            RewindHermeticityAuditor.AbsolutePathLeak(
                propertyKey = propKey,
                matchedKind = RewindJson.asString(lObj["matchedKind"]).orEmpty(),
                value = RewindJson.asString(lObj["value"]).orEmpty()
            )
        }

    fun serializeExplainReportJson(report: CacheExplainReport): String {
        val root = linkedMapOf<String, Any?>(
            "schemaVersion" to report.schemaVersion,
            "status" to report.status,
            "baselineLabel" to report.baselineLabel,
            "currentLabel" to report.currentLabel,
            "summary" to linkedMapOf(
                "totalTasks" to report.summary.totalTasks,
                "upToDateCount" to report.summary.upToDateCount,
                "fromCacheCount" to report.summary.fromCacheCount,
                "executedCount" to report.summary.executedCount,
                "explainedMissCount" to report.summary.explainedMissCount,
                "changedInputFilesCount" to report.summary.changedInputFilesCount,
                "changedInputDirsCount" to report.summary.changedInputDirsCount,
                "changedInputPropertiesCount" to report.summary.changedInputPropertiesCount,
                "absolutePathLeaksCount" to report.summary.absolutePathLeaksCount,
                "changedDependenciesCount" to report.summary.changedDependenciesCount
            ),
            "cacheMisses" to report.cacheMisses.map { m ->
                linkedMapOf(
                    "taskPath" to m.taskPath,
                    "outcome" to m.outcome,
                    "missKind" to m.missKind,
                    "hadPreviousFingerprint" to m.hadPreviousFingerprint,
                    "isTestTask" to m.isTestTask,
                    "executionReasons" to m.executionReasons,
                    "changedInputFiles" to m.changedInputFiles.map { f ->
                        linkedMapOf(
                            "path" to f.path,
                            "changeKind" to f.changeKind,
                            "previousSha256" to f.previousSha256,
                            "currentSha256" to f.currentSha256,
                            "previousSize" to f.previousSize,
                            "currentSize" to f.currentSize,
                            "previousMtimeMillis" to f.previousMtimeMillis,
                            "currentMtimeMillis" to f.currentMtimeMillis
                        )
                    },
                    "changedInputDirs" to m.changedInputDirs.map { d ->
                        linkedMapOf(
                            "path" to d.path,
                            "changeKind" to d.changeKind
                        )
                    },
                    "changedInputProperties" to m.changedInputProperties.map { p ->
                        linkedMapOf(
                            "key" to p.key,
                            "changeKind" to p.changeKind,
                            "previousValue" to p.previousValue,
                            "currentValue" to p.currentValue
                        )
                    },
                    "changedDependencies" to m.changedDependencies.map { d ->
                        linkedMapOf(
                            "coordinate" to d.coordinate,
                            "changeKind" to d.changeKind,
                            "previousSha256" to d.previousSha256,
                            "currentSha256" to d.currentSha256
                        )
                    },
                    "absolutePathLeaks" to m.absolutePathLeaks.map { l ->
                        linkedMapOf(
                            "propertyKey" to l.propertyKey,
                            "matchedKind" to l.matchedKind,
                            "value" to l.value
                        )
                    },
                    "summary" to m.summary
                )
            }
        )
        return RewindJson.write(root)
    }
}
