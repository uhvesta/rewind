package dev.rewind.diagnose

import org.gradle.api.file.DirectoryProperty
import org.gradle.api.file.RegularFileProperty
import org.gradle.api.provider.ListProperty
import org.gradle.api.provider.Property
import org.gradle.api.services.BuildService
import org.gradle.api.services.BuildServiceParameters
import org.gradle.tooling.Failure
import org.gradle.tooling.events.FinishEvent
import org.gradle.tooling.events.OperationCompletionListener
import org.gradle.tooling.events.task.TaskFailureResult
import org.gradle.tooling.events.task.TaskFinishEvent
import org.gradle.tooling.events.task.TaskOperationResult
import org.gradle.tooling.events.task.TaskSkippedResult
import org.gradle.tooling.events.task.TaskSuccessResult
import java.io.File
import java.nio.file.Path
import java.util.ArrayDeque
import java.util.TreeMap
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.ConcurrentLinkedQueue

/**
 * Thread-local + cross-task ledger for execution-time I/O tracing (`-Prewind.traceTaskIo=true`).
 */
internal object RewindDiagnoseTaskIoObserver {

    data class TaskObservedIo(
        val readFiles: MutableSet<String> = ConcurrentHashMap.newKeySet(),
        val readEnv: MutableSet<String> = ConcurrentHashMap.newKeySet(),
        val readSysProps: MutableSet<String> = ConcurrentHashMap.newKeySet(),
        @Volatile var hasFileTrace: Boolean = false
    )

    data class TaskDeclaredIoSnapshot(
        val taskPath: String,
        val declaredInputFiles: List<String>,
        val declaredInputLeafFiles: List<String>,
        val declaredClasspathFiles: List<String>,
        val declaredOutputFiles: List<String>,
        val declaredInputPropertyKeys: Set<String>,
        val temporaryDirPath: String?,
        val isBuiltinTask: Boolean
    ) {
        fun toJson(): String {
            val sb = StringBuilder(256)
            sb.append("{\n")
            sb.append("  \"taskPath\": ").append(RewindDiagnoseService.jsonStringOrNull(taskPath)).append(",\n")
            sb.append("  \"declaredInputFiles\": ")
            RewindDiagnoseService.appendStringArray(sb, declaredInputFiles, indent = "  ")
            sb.append(",\n")
            sb.append("  \"declaredInputLeafFiles\": ")
            RewindDiagnoseService.appendStringArray(sb, declaredInputLeafFiles, indent = "  ")
            sb.append(",\n")
            sb.append("  \"declaredClasspathFiles\": ")
            RewindDiagnoseService.appendStringArray(sb, declaredClasspathFiles, indent = "  ")
            sb.append(",\n")
            sb.append("  \"declaredOutputFiles\": ")
            RewindDiagnoseService.appendStringArray(sb, declaredOutputFiles, indent = "  ")
            sb.append(",\n")
            sb.append("  \"declaredInputPropertyKeys\": ")
            RewindDiagnoseService.appendStringArray(sb, declaredInputPropertyKeys.sorted(), indent = "  ")
            sb.append(",\n")
            sb.append("  \"temporaryDirPath\": ").append(RewindDiagnoseService.jsonStringOrNull(temporaryDirPath)).append(",\n")
            sb.append("  \"isBuiltinTask\": ").append(isBuiltinTask).append("\n")
            sb.append("}")
            return sb.toString()
        }
    }

    private val activeTaskStack: ThreadLocal<ArrayDeque<String>> =
        ThreadLocal.withInitial { ArrayDeque() }

    private val observedByTask: ConcurrentHashMap<String, TaskObservedIo> = ConcurrentHashMap()
    private val declaredByTask: ConcurrentHashMap<String, TaskDeclaredIoSnapshot> = ConcurrentHashMap()
    private val undeclaredExecutables: ConcurrentLinkedQueue<RewindDiagnoseService.UndeclaredInputFinding> =
        ConcurrentLinkedQueue()

    @Volatile
    private var activeSysPropWrapper: RewindDiagnoseConfigLeakAnalyzer.TrackingPropertiesWrapper? = null

    fun enterTask(taskPath: String) {
        activeTaskStack.get().push(taskPath)
    }

    fun exitTask(taskPath: String) {
        val stack = activeTaskStack.get()
        if (stack.isEmpty()) return
        if (stack.peek() == taskPath) {
            stack.pop()
        } else {
            stack.remove(taskPath)
        }
    }

    fun currentTaskPath(): String? = activeTaskStack.get().peek()

    fun recordReadFile(path: String, taskPath: String? = currentTaskPath()) {
        val target = taskPath ?: return
        val entry = observedByTask.computeIfAbsent(target) { TaskObservedIo() }
        entry.hasFileTrace = true
        entry.readFiles.add(path)
    }

    fun recordReadEnv(name: String, taskPath: String? = currentTaskPath()) {
        val target = taskPath ?: return
        observedByTask.computeIfAbsent(target) { TaskObservedIo() }.readEnv.add(name)
    }

    fun recordReadSysProp(key: String, taskPath: String? = currentTaskPath()) {
        val target = taskPath ?: return
        observedByTask.computeIfAbsent(target) { TaskObservedIo() }.readSysProps.add(key)
    }

    fun recordTaskDeclaredSnapshot(snapshot: TaskDeclaredIoSnapshot) {
        declaredByTask[snapshot.taskPath] = snapshot
    }

    fun recordUndeclaredExecutable(finding: RewindDiagnoseService.UndeclaredInputFinding) {
        undeclaredExecutables.add(finding)
    }

    fun installExecutionSysPropWrapper() {
        if (activeSysPropWrapper != null) return
        synchronized(this) {
            if (activeSysPropWrapper == null) {
                activeSysPropWrapper = RewindDiagnoseConfigLeakAnalyzer.installPropertiesWrapper { key ->
                    val currentTask = currentTaskPath()
                    if (currentTask != null) {
                        recordReadSysProp(key, currentTask)
                    }
                }
            }
        }
    }

    fun uninstallExecutionSysPropWrapper() {
        synchronized(this) {
            RewindDiagnoseConfigLeakAnalyzer.uninstallPropertiesWrapper(activeSysPropWrapper)
            activeSysPropWrapper = null
        }
    }

    fun snapshotObserved(): Map<String, TaskObservedIo> =
        observedByTask.entries.associate { (k, v) ->
            k to TaskObservedIo(
                readFiles = v.readFiles.toMutableSet(),
                readEnv = v.readEnv.toMutableSet(),
                readSysProps = v.readSysProps.toMutableSet(),
                hasFileTrace = v.hasFileTrace
            )
        }

    fun snapshotDeclared(): Map<String, TaskDeclaredIoSnapshot> = HashMap(declaredByTask)

    fun snapshotUndeclaredExecutables(): List<RewindDiagnoseService.UndeclaredInputFinding> =
        undeclaredExecutables.toList()

    fun clear() {
        observedByTask.clear()
        declaredByTask.clear()
        undeclaredExecutables.clear()
        activeTaskStack.get().clear()
    }

    fun parseDeclaredTaskIoSnapshot(rawJson: String): TaskDeclaredIoSnapshot? = runCatching {
        val obj = RewindCacheExplainAnalyzer.parseJsonObject(rawJson)
        val taskPath = obj["taskPath"] as? String ?: return@runCatching null
        fun strList(key: String): List<String> =
            (obj[key] as? List<*>).orEmpty().mapNotNull { it as? String }
        TaskDeclaredIoSnapshot(
            taskPath = taskPath,
            declaredInputFiles = strList("declaredInputFiles"),
            declaredInputLeafFiles = strList("declaredInputLeafFiles"),
            declaredClasspathFiles = strList("declaredClasspathFiles"),
            declaredOutputFiles = strList("declaredOutputFiles"),
            declaredInputPropertyKeys = strList("declaredInputPropertyKeys").toSet(),
            temporaryDirPath = obj["temporaryDirPath"] as? String,
            isBuiltinTask = (obj["isBuiltinTask"] as? Boolean) ?: false
        )
    }.getOrNull()
}

/**
 * Zero-overhead BuildService that collects executed/failed tasks and failed tests,
 * emitting `build/reports/rewind/failure-report.json` only when a build fails, and
 * optionally emitting `build/reports/rewind/hermeticity-report.json` when passive
 * cache, task-overlap, config-leak, config-io, or task-io auditing is opted in.
 */
abstract class RewindDiagnoseService :
    BuildService<RewindDiagnoseService.Params>,
    OperationCompletionListener,
    AutoCloseable {

    interface Params : BuildServiceParameters {
        val outputFile: RegularFileProperty
        val rootDir: DirectoryProperty
        val gradleUserHomeDir: DirectoryProperty
        val buildStartTimeMillis: Property<Long>
        val gradleVersion: Property<String>
        val javaVersion: Property<String>
        val taskOrderSeed: Property<String>
        val rewindSeed: Property<String>
        val auditCache: Property<Boolean>
        val auditTaskOverlap: Property<Boolean>
        val auditConfigLeaks: Property<Boolean>
        val auditConfigIo: Property<Boolean>
        val traceTaskIo: Property<Boolean>
        val explainCache: Property<Boolean>
        val configurationCacheRequested: Property<Boolean>
        val isolatedProjectsRequested: Property<Boolean>
        val explainCacheRequested: Property<Boolean>
        val declaredTaskIoSnapshotsJson: ListProperty<String>
        val hermeticityOutputFile: RegularFileProperty
        val cacheFingerprintsFile: RegularFileProperty
        val cacheFingerprintsPrevFile: RegularFileProperty
        val cacheExplainOutputFile: RegularFileProperty
        val staticOverlapFindingsJson: ListProperty<String>
        val staticConfigLeakFindingsJson: ListProperty<String>
        val staticConfigIoFindingsJson: ListProperty<String>
        val taskGraphNodesJson: ListProperty<String>
        val forkedProcessMetadataJson: ListProperty<String>
        val runtimeClasspathIgnorePatterns: ListProperty<String>
        val projectDirs: ListProperty<String>
        val knownTestTaskPaths: ListProperty<String>
        val buildTasks: ListProperty<String>
        val osName: Property<String>
        val osArch: Property<String>
        val skipHermeticityReport: Property<Boolean>
    }

    data class FailureDetail(
        val message: String?,
        val description: String?,
        val causes: List<FailureDetail>
    )

    data class FailedTaskRecord(
        val taskPath: String,
        val durationMs: Long,
        val failures: List<FailureDetail>
    )

    data class FailedTestRecord(
        val taskPath: String,
        val className: String?,
        val methodName: String,
        val exceptionClass: String?,
        val message: String?,
        val stackTraceTop: List<String>,
        val junitXmlPath: String?,
        internal val junitXmlDir: File? = null
    )

    data class TaskAuditRecord(
        val taskPath: String,
        val outcome: String,
        val durationMs: Long,
        val isIncremental: Boolean,
        val executionReasons: List<String>
    )

    data class CrashDiagnostics(
        val crashKind: String,
        val exitCode: Int?,
        val signal: String?,
        val hsErrLogs: List<String>,
        val hsErrExcerpt: String?,
        val stderrTail: List<String>
    )

    data class TaskOutcomeRecord(
        val taskPath: String,
        val outcome: String,
        val failed: Boolean,
        val durationMs: Long
    )

    data class ForkedProcessMetadata(
        val taskPath: String,
        val taskType: String?,
        val argv: List<String>,
        val cwd: String?
    )

    data class ProcessLedgerEntry(
        val taskPath: String,
        val taskType: String?,
        val argv: List<String>,
        val cwd: String?,
        val exitCode: Int?,
        val signal: String?,
        val failed: Boolean,
        val durationMs: Long,
        val stderrTail: List<String>
    )

    data class UndeclaredInputFinding(
        val kind: String,
        val severity: String,
        val taskPath: String,
        val path: String? = null,
        val key: String? = null,
        val detail: String,
        val remediation: String
    ) {
        fun dedupKey(): String = "$kind|$taskPath|$path|$key"

        fun toJson(): String {
            val sb = StringBuilder(256)
            sb.append("{\n")
            sb.append("  \"kind\": ").append(jsonStringOrNull(kind)).append(",\n")
            sb.append("  \"severity\": ").append(jsonStringOrNull(severity)).append(",\n")
            sb.append("  \"taskPath\": ").append(jsonStringOrNull(taskPath)).append(",\n")
            sb.append("  \"path\": ").append(jsonStringOrNull(path)).append(",\n")
            sb.append("  \"key\": ").append(jsonStringOrNull(key)).append(",\n")
            sb.append("  \"detail\": ").append(jsonStringOrNull(detail)).append(",\n")
            sb.append("  \"remediation\": ").append(jsonStringOrNull(remediation)).append("\n")
            sb.append("}")
            return sb.toString()
        }
    }

    private val serviceInitTimeMillis = System.currentTimeMillis()
    val executedTasks: ConcurrentLinkedQueue<String> = ConcurrentLinkedQueue()
    val failedTasks: ConcurrentLinkedQueue<FailedTaskRecord> = ConcurrentLinkedQueue()
    val failedTests: ConcurrentLinkedQueue<FailedTestRecord> = ConcurrentLinkedQueue()
    val taskAuditRecords: ConcurrentLinkedQueue<TaskAuditRecord> = ConcurrentLinkedQueue()
    val taskOutcomes: ConcurrentLinkedQueue<TaskOutcomeRecord> = ConcurrentLinkedQueue()
    private val taskFingerprints: ConcurrentHashMap<String, RewindCacheExplainAnalyzer.TaskFingerprintSnapshot> =
        ConcurrentHashMap()
    private val resolvedDependencyHashes: ConcurrentHashMap<String, String> = ConcurrentHashMap()
    private val runtimeConfigLeakFindings: ConcurrentHashMap<String, RewindDiagnoseConfigLeakAnalyzer.ConfigLeakFinding> =
        ConcurrentHashMap()
    private val inspectedInputTaskPaths: MutableSet<String> = ConcurrentHashMap.newKeySet()

    @Volatile
    private var configSysPropWrapper: RewindDiagnoseConfigLeakAnalyzer.TrackingPropertiesWrapper? = null

    internal fun setConfigSysPropWrapper(wrapper: RewindDiagnoseConfigLeakAnalyzer.TrackingPropertiesWrapper?) {
        configSysPropWrapper = wrapper
    }

    internal fun recordTaskFingerprint(snapshot: RewindCacheExplainAnalyzer.TaskFingerprintSnapshot) {
        taskFingerprints[snapshot.taskPath] = snapshot
    }

    internal fun hasTaskFingerprint(taskPath: String): Boolean = taskFingerprints.containsKey(taskPath)

    internal fun recordDependencyHashes(hashes: Map<String, String>) {
        if (hashes.isNotEmpty()) {
            resolvedDependencyHashes.putAll(hashes)
        }
    }

    internal fun recordConfigLeakFinding(finding: RewindDiagnoseConfigLeakAnalyzer.ConfigLeakFinding) {
        runtimeConfigLeakFindings.putIfAbsent(finding.dedupKey(), finding)
    }

    internal fun markTaskInputsInspected(taskPath: String): Boolean = inspectedInputTaskPaths.add(taskPath)

    override fun onFinish(event: FinishEvent) {
        if (event is TaskFinishEvent) {
            val taskPath = event.descriptor.taskPath
            executedTasks.add(taskPath)
            val result = event.result
            val durationMs = (result.endTime - result.startTime).coerceAtLeast(0L)
            val outcome = when (result) {
                is TaskSuccessResult -> when {
                    result.isFromCache -> "FROM-CACHE"
                    result.isUpToDate -> "UP-TO-DATE"
                    else -> "EXECUTED"
                }
                is TaskFailureResult -> "FAILED"
                is TaskSkippedResult -> result.skipMessage.ifBlank { "SKIPPED" }
                else -> "UNKNOWN"
            }
            taskOutcomes.add(
                TaskOutcomeRecord(
                    taskPath = taskPath,
                    outcome = outcome,
                    failed = result is TaskFailureResult,
                    durationMs = durationMs
                )
            )
            if (result is TaskFailureResult) {
                val failures = result.failures.map { toFailureDetail(it) }
                failedTasks.add(
                    FailedTaskRecord(
                        taskPath = taskPath,
                        durationMs = durationMs,
                        failures = failures
                    )
                )
            }
            val auditCache = parameters.auditCache.getOrElse(false)
            val auditTaskOverlap = parameters.auditTaskOverlap.getOrElse(false)
            val auditConfigLeaks = parameters.auditConfigLeaks.getOrElse(false)
            val auditConfigIo = parameters.auditConfigIo.getOrElse(false)
            val traceTaskIo = parameters.traceTaskIo.getOrElse(false)
            val explainCache = parameters.explainCache.getOrElse(false)
            if (auditCache || auditTaskOverlap || auditConfigLeaks || auditConfigIo || traceTaskIo || explainCache) {
                recordTaskAudit(taskPath, result)
            }
            if (auditConfigLeaks) {
                recordConfigLeakFromEvent(taskPath, result)
            }
        }
    }

    private fun recordConfigLeakFromEvent(taskPath: String, result: TaskOperationResult) {
        val simpleName = taskPath.substringAfterLast(':')
        if (simpleName.startsWith("rewind")) return
        val knownTests = parameters.knownTestTaskPaths.orNull.orEmpty()
        if (taskPath in knownTests) return
        val reasons = when (result) {
            is TaskSuccessResult -> runCatching { result.executionReasons.orEmpty() }.getOrDefault(emptyList())
            is TaskFailureResult -> runCatching { result.executionReasons.orEmpty() }.getOrDefault(emptyList())
            else -> emptyList()
        }
        if (reasons.any { it.contains("upToDateWhen is false", ignoreCase = true) }) {
            val projectPath = taskPath.substringBeforeLast(':', "").ifEmpty { ":" }
            recordConfigLeakFinding(
                RewindDiagnoseConfigLeakAnalyzer.createUpToDateDisabledFinding(
                    projectPath = projectPath,
                    taskPath = taskPath
                )
            )
        }
    }

    private fun recordTaskAudit(taskPath: String, result: TaskOperationResult) {
        val durationMs = (result.endTime - result.startTime).coerceAtLeast(0L)
        when (result) {
            is TaskSuccessResult -> {
                val outcome = when {
                    result.isFromCache -> "FROM-CACHE"
                    result.isUpToDate -> "UP-TO-DATE"
                    else -> "EXECUTED"
                }
                val reasons = runCatching { result.executionReasons.orEmpty() }.getOrDefault(emptyList())
                val incremental = runCatching { result.isIncremental }.getOrDefault(false)
                taskAuditRecords.add(
                    TaskAuditRecord(
                        taskPath = taskPath,
                        outcome = outcome,
                        durationMs = durationMs,
                        isIncremental = incremental,
                        executionReasons = reasons
                    )
                )
            }
            is TaskFailureResult -> {
                val reasons = runCatching { result.executionReasons.orEmpty() }.getOrDefault(emptyList())
                val incremental = runCatching { result.isIncremental }.getOrDefault(false)
                taskAuditRecords.add(
                    TaskAuditRecord(
                        taskPath = taskPath,
                        outcome = "FAILED",
                        durationMs = durationMs,
                        isIncremental = incremental,
                        executionReasons = reasons
                    )
                )
            }
            is TaskSkippedResult -> {
                val skipOutcome = result.skipMessage.ifBlank { "SKIPPED" }
                taskAuditRecords.add(
                    TaskAuditRecord(
                        taskPath = taskPath,
                        outcome = skipOutcome,
                        durationMs = durationMs,
                        isIncremental = false,
                        executionReasons = emptyList()
                    )
                )
            }
            else -> {
                taskAuditRecords.add(
                    TaskAuditRecord(
                        taskPath = taskPath,
                        outcome = "UNKNOWN",
                        durationMs = durationMs,
                        isIncremental = false,
                        executionReasons = emptyList()
                    )
                )
            }
        }
    }

    fun recordFailedTest(
        taskPath: String,
        className: String?,
        methodName: String,
        exceptionClass: String?,
        message: String?,
        stackTraceTop: List<String>,
        junitXmlDir: File?
    ) {
        val xmlPath = resolveJunitXmlPath(className, junitXmlDir)
        failedTests.add(
            FailedTestRecord(
                taskPath = taskPath,
                className = className,
                methodName = methodName,
                exceptionClass = exceptionClass,
                message = message,
                stackTraceTop = stackTraceTop.take(MAX_STACK_FRAMES),
                junitXmlPath = xmlPath,
                junitXmlDir = junitXmlDir
            )
        )
    }

    override fun close() {
        RewindDiagnoseConfigLeakAnalyzer.uninstallPropertiesWrapper(configSysPropWrapper)
        configSysPropWrapper = null
        RewindDiagnoseTaskIoObserver.uninstallExecutionSysPropWrapper()

        try {
            writeOrCleanFailureReport()

            val auditCache = parameters.auditCache.getOrElse(false)
            val auditTaskOverlap = parameters.auditTaskOverlap.getOrElse(false)
            val auditConfigLeaks = parameters.auditConfigLeaks.getOrElse(false)
            val auditConfigIo = parameters.auditConfigIo.getOrElse(false)
            val traceTaskIo = parameters.traceTaskIo.getOrElse(false)
            val explainCache = parameters.explainCache.getOrElse(false)
            val skipHermeticity = parameters.skipHermeticityReport.getOrElse(false)

            if ((auditCache || auditTaskOverlap || auditConfigLeaks || auditConfigIo || traceTaskIo) && !skipHermeticity) {
                writeHermeticityReport(
                    auditCache = auditCache,
                    auditTaskOverlap = auditTaskOverlap,
                    auditConfigLeaks = auditConfigLeaks,
                    auditConfigIo = auditConfigIo,
                    traceTaskIo = traceTaskIo
                )
            }
            if (explainCache && !skipHermeticity) {
                writeCacheExplainReports()
            }
        } finally {
            RewindDiagnoseConfigLeakAnalyzer.drainJpmsDiagnosticNotes()
            RewindDiagnoseTaskIoObserver.clear()
        }
    }

    private fun writeOrCleanFailureReport() {
        val out = parameters.outputFile.asFile.get()
        if (failedTasks.isEmpty() && failedTests.isEmpty()) {
            if (out.exists()) {
                out.delete()
            }
            return
        }

        val resolvedTests = failedTests.map { record ->
            val xmlPath = record.junitXmlPath ?: resolveJunitXmlPath(record.className, record.junitXmlDir)
            if (xmlPath == record.junitXmlPath) record else record.copy(junitXmlPath = xmlPath)
        }

        val rootDir = parameters.rootDir.asFile.orNull ?: out.parentFile?.parentFile?.parentFile?.parentFile
        val gradleVersion = parameters.gradleVersion.orNull?.takeIf { it.isNotBlank() }
        val gradleUserHome = parameters.gradleUserHomeDir.asFile.orNull
        val paramStart = parameters.buildStartTimeMillis.orNull
        val effectiveStart = if (paramStart != null && paramStart > 0L) {
            minOf(paramStart, serviceInitTimeMillis)
        } else {
            serviceInitTimeMillis
        }

        val failedTasksList = failedTasks.toList()
        val crashDiagnostics = harvestCrashDiagnostics(
            failedTasks = failedTasksList,
            failedTests = resolvedTests,
            rootDir = rootDir,
            gradleUserHomeDir = gradleUserHome,
            gradleVersion = gradleVersion,
            buildStartTimeMillis = effectiveStart
        )
        val metadataByTask = parseForkedProcessMetadata(parameters.forkedProcessMetadataJson.orNull.orEmpty())
        val processLedger = buildProcessLedger(
            taskOutcomes = taskOutcomes.toList(),
            failedTasks = failedTasksList,
            failedTests = resolvedTests,
            metadataByTask = metadataByTask,
            gradleUserHomeDir = gradleUserHome,
            gradleVersion = gradleVersion,
            minModifiedMillis = effectiveStart - 5000L
        )
        val hangAnalysis = harvestHangAnalysis(
            failedTasks = failedTasksList,
            failedTests = resolvedTests,
            rootDir = rootDir,
            gradleUserHomeDir = gradleUserHome,
            gradleVersion = gradleVersion,
            minModifiedMillis = effectiveStart - 5000L
        )

        val kind = if (resolvedTests.isNotEmpty()) "test_failure" else "task_failure"
        val json = formatFailureReportJson(
            kind = kind,
            gradleVersion = gradleVersion,
            javaVersion = parameters.javaVersion.orNull?.takeIf { it.isNotBlank() },
            taskOrderSeed = parameters.taskOrderSeed.orNull?.takeIf { it.isNotBlank() },
            rewindSeed = parameters.rewindSeed.orNull?.takeIf { it.isNotBlank() },
            executedTasks = executedTasks.toList(),
            failedTasks = failedTasksList,
            failedTests = resolvedTests,
            crashDiagnostics = crashDiagnostics,
            processLedger = processLedger,
            hangAnalysis = hangAnalysis
        )

        out.parentFile?.mkdirs()
        out.writeText(json)
        System.err.println("[rewind-diagnose] Failure report: file://${out.absolutePath}")
    }

    private fun writeHermeticityReport(
        auditCache: Boolean,
        auditTaskOverlap: Boolean,
        auditConfigLeaks: Boolean,
        auditConfigIo: Boolean,
        traceTaskIo: Boolean
    ) {
        val out = parameters.hermeticityOutputFile.asFile.orNull ?: return
        val rootDir = parameters.rootDir.asFile.orNull
            ?: out.parentFile?.parentFile?.parentFile?.parentFile
            ?: File(".")

        val observedByTask = if (traceTaskIo) {
            collectMergedObservedTaskIo(rootDir)
        } else {
            emptyMap()
        }

        val overlapJsonList = if (auditTaskOverlap || traceTaskIo) {
            collectMergedOverlapJsonList(
                auditTaskOverlap = auditTaskOverlap,
                traceTaskIo = traceTaskIo,
                rootDir = rootDir,
                observedByTask = observedByTask
            )
        } else {
            emptyList()
        }

        if (auditConfigLeaks && traceTaskIo && observedByTask.isNotEmpty()) {
            val ignorePatterns = parameters.runtimeClasspathIgnorePatterns.orNull.orEmpty()
            for (pattern in ignorePatterns) {
                for ((taskPath, obs) in observedByTask) {
                    val matched = obs.readFiles.firstOrNull { readPath ->
                        RewindDiagnoseConfigLeakAnalyzer.globMatchesResource(pattern, readPath)
                    }
                    if (matched != null) {
                        val projectPath = taskPath.substringBeforeLast(':', "").ifEmpty { ":" }
                        recordConfigLeakFinding(
                            RewindDiagnoseConfigLeakAnalyzer.ConfigLeakFinding(
                                kind = "ignored_classpath_resource_read",
                                severity = "error",
                                projectPath = projectPath,
                                taskPath = taskPath,
                                propertyKey = pattern,
                                matchedKind = "observed_resource_read",
                                detail = "Ignored classpath resource pattern '$pattern' matched file '$matched' read by $taskPath.",
                                remediation = "Remove or narrow runtimeClasspath.ignore('$pattern') because $taskPath reads matching resource '$matched'."
                            )
                        )
                    }
                }
            }
        }

        val configLeakJsonList = RewindDiagnoseConfigLeakAnalyzer.drainJpmsDiagnosticNotes().map { it.toJson() } + if (auditConfigLeaks) {
            collectMergedConfigLeakJsonList()
        } else {
            emptyList()
        }

        val configIoJsonList = if (auditConfigIo) {
            collectMergedConfigIoJsonList(rootDir)
        } else {
            emptyList()
        }

        val ccRequested = parameters.configurationCacheRequested.getOrElse(false)
        val isolatedProjects = parameters.isolatedProjectsRequested.getOrElse(false)
        val explainCacheRequested = parameters.explainCacheRequested.getOrElse(false)
        val skippedAuditors = sortedSetOf<String>()
        if (explainCacheRequested && ccRequested) {
            skippedAuditors.add("explainCache")
        }
        if (auditTaskOverlap && isolatedProjects) {
            skippedAuditors.add("auditTaskOverlap")
        }
        if (traceTaskIo && isolatedProjects) {
            skippedAuditors.add("traceTaskIo")
        }

        val auditList = taskAuditRecords.toList()
        val undeclaredInputJsonList = if (traceTaskIo) {
            computeUndeclaredInputs(
                rootDir = rootDir,
                observedByTask = observedByTask,
                auditRecords = auditList,
                skippedAuditors = skippedAuditors
            ).map { it.toJson() }
        } else {
            emptyList()
        }

        val cacheMissTasks = if (auditCache) {
            auditList.filter { record ->
                record.outcome == "EXECUTED" &&
                    record.executionReasons.any { isCacheMissDiagnosticReason(it) }
            }
        } else {
            emptyList()
        }

        val json = formatHermeticityReportJson(
            gradleVersion = parameters.gradleVersion.orNull?.takeIf { it.isNotBlank() },
            javaVersion = parameters.javaVersion.orNull?.takeIf { it.isNotBlank() },
            osName = parameters.osName.orNull?.takeIf { it.isNotBlank() },
            osArch = parameters.osArch.orNull?.takeIf { it.isNotBlank() },
            buildTasks = parameters.buildTasks.orNull.orEmpty(),
            taskOverlapJsonObjects = overlapJsonList,
            auditRecords = auditList,
            cacheMissTasks = cacheMissTasks,
            configLeakJsonObjects = configLeakJsonList,
            configIoJsonObjects = configIoJsonList,
            undeclaredInputJsonObjects = undeclaredInputJsonList,
            skippedAuditors = skippedAuditors.toList()
        )

        out.parentFile?.mkdirs()
        out.writeText(json)
        System.err.println("[rewind-diagnose] Hermeticity report: file://${out.absolutePath}")
    }

    private fun collectMergedOverlapJsonList(
        auditTaskOverlap: Boolean,
        traceTaskIo: Boolean,
        rootDir: File,
        observedByTask: Map<String, RewindDiagnoseTaskIoObserver.TaskObservedIo>
    ): List<String> {
        val byKey = TreeMap<String, String>()
        if (auditTaskOverlap) {
            for (rawJson in parameters.staticOverlapFindingsJson.orNull.orEmpty()) {
                val key = extractOverlapDedupKey(rawJson) ?: rawJson
                byKey.putIfAbsent(key, rawJson)
            }
        }
        if (traceTaskIo) {
            val nodes = parameters.taskGraphNodesJson.orNull.orEmpty()
                .mapNotNull { RewindDiagnoseOverlapAnalyzer.parseNodeSnapshot(it) }
            if (nodes.isNotEmpty()) {
                val observedInputsMap = observedByTask.mapValues { (_, v) -> v.readFiles.toSet() }
                val dynamicFindings = RewindDiagnoseOverlapAnalyzer.analyzeSnapshot(nodes, rootDir, observedInputsMap)
                for (finding in dynamicFindings) {
                    val key = "${finding.kind}|${finding.producerTask}|${finding.consumerTask}"
                    byKey[key] = finding.toJson()
                }
            }
        }
        return byKey.values.toList()
    }

    private fun extractOverlapDedupKey(rawJson: String): String? = runCatching {
        val obj = RewindCacheExplainAnalyzer.parseJsonObject(rawJson)
        val kind = obj["kind"] as? String ?: return@runCatching null
        val producer = obj["producerTask"] as? String ?: ""
        val consumer = obj["consumerTask"] as? String ?: ""
        "$kind|$producer|$consumer"
    }.getOrNull()

    private fun collectMergedConfigLeakJsonList(): List<String> {
        val byKey = TreeMap<String, String>()
        for (rawJson in parameters.staticConfigLeakFindingsJson.orNull.orEmpty()) {
            val key = extractConfigLeakDedupKey(rawJson) ?: rawJson
            byKey.putIfAbsent(key, rawJson)
        }
        for ((key, finding) in runtimeConfigLeakFindings) {
            byKey.putIfAbsent(key, finding.toJson())
        }
        return byKey.values.toList()
    }

    private fun extractConfigLeakDedupKey(rawJson: String): String? = runCatching {
        val obj = RewindCacheExplainAnalyzer.parseJsonObject(rawJson)
        val kind = obj["kind"] as? String ?: return@runCatching null
        val projectPath = obj["projectPath"] as? String ?: ""
        val taskPath = obj["taskPath"] as? String
        val configurationName = obj["configurationName"] as? String
        val propertyKey = obj["propertyKey"] as? String
        val dependency = obj["dependency"] as? String
        val matchedKind = obj["matchedKind"] as? String
        RewindDiagnoseConfigLeakAnalyzer.dedupKeyFor(
            kind = kind,
            projectPath = projectPath,
            taskPath = taskPath,
            configurationName = configurationName,
            propertyKey = propertyKey,
            dependency = dependency,
            matchedKind = matchedKind
        )
    }.getOrNull()

    private fun collectMergedConfigIoJsonList(rootDir: File): List<String> {
        val byKey = TreeMap<String, String>()
        for (rawJson in parameters.staticConfigIoFindingsJson.orNull.orEmpty()) {
            val key = extractConfigIoDedupKey(rawJson) ?: rawJson
            byKey.putIfAbsent(key, rawJson)
        }
        val minLastModifiedMs = (parameters.buildStartTimeMillis.orNull ?: 0L)
            .let { if (it > 0L) it - 1000L else 0L }
        for (finding in RewindDiagnoseConfigLeakAnalyzer.inspectConfigurationCacheReports(rootDir, minLastModifiedMs)) {
            byKey.putIfAbsent(finding.dedupKey(), finding.toJson())
        }
        return byKey.values.toList()
    }

    private fun extractConfigIoDedupKey(rawJson: String): String? = runCatching {
        val obj = RewindCacheExplainAnalyzer.parseJsonObject(rawJson)
        val kind = obj["kind"] as? String ?: return@runCatching null
        val projectPath = obj["projectPath"] as? String ?: ""
        val taskPath = obj["taskPath"] as? String
        val propertyKey = obj["propertyKey"] as? String
        val matchedKind = obj["matchedKind"] as? String
        "$kind|$projectPath|$taskPath|$propertyKey|$matchedKind"
    }.getOrNull()

    private fun collectMergedObservedTaskIo(
        rootDir: File
    ): Map<String, RewindDiagnoseTaskIoObserver.TaskObservedIo> {
        val merged = TreeMap<String, RewindDiagnoseTaskIoObserver.TaskObservedIo>()
        for ((taskPath, obs) in RewindDiagnoseTaskIoObserver.snapshotObserved()) {
            val target = merged.getOrPut(taskPath) { RewindDiagnoseTaskIoObserver.TaskObservedIo() }
            target.readFiles.addAll(obs.readFiles)
            target.readEnv.addAll(obs.readEnv)
            target.readSysProps.addAll(obs.readSysProps)
            if (obs.hasFileTrace) target.hasFileTrace = true
        }

        val manifestDirs = LinkedHashSet<File>()
        manifestDirs.add(File(rootDir, "build/reports/rewind/task-io"))
        for (projDirStr in parameters.projectDirs.orNull.orEmpty()) {
            manifestDirs.add(File(File(projDirStr), "build/reports/rewind/task-io"))
        }

        collectTaskIoManifestsFromDirs(
            manifestDirs = manifestDirs,
            buildStartTimeMillis = parameters.buildStartTimeMillis.orNull,
            target = merged
        )
        return merged
    }

    private fun computeUndeclaredInputs(
        rootDir: File,
        observedByTask: Map<String, RewindDiagnoseTaskIoObserver.TaskObservedIo>,
        auditRecords: List<TaskAuditRecord>,
        skippedAuditors: MutableSet<String>
    ): List<UndeclaredInputFinding> {
        val declaredByTask = HashMap<String, RewindDiagnoseTaskIoObserver.TaskDeclaredIoSnapshot>()
        for (rawJson in parameters.declaredTaskIoSnapshotsJson.orNull.orEmpty()) {
            RewindDiagnoseTaskIoObserver.parseDeclaredTaskIoSnapshot(rawJson)?.let { snapshot ->
                declaredByTask[snapshot.taskPath] = snapshot
            }
        }
        declaredByTask.putAll(RewindDiagnoseTaskIoObserver.snapshotDeclared())

        return Companion.computeUndeclaredInputs(
            rootDir = rootDir,
            observedByTask = observedByTask,
            auditRecords = auditRecords,
            declaredByTask = declaredByTask,
            gradleUserHomeDir = parameters.gradleUserHomeDir.asFile.orNull,
            undeclaredExecutables = RewindDiagnoseTaskIoObserver.snapshotUndeclaredExecutables(),
            skippedAuditors = skippedAuditors
        )
    }

    private fun writeCacheExplainReports() {
        val fingerprintsFile = parameters.cacheFingerprintsFile.asFile.orNull ?: return
        val prevFile = parameters.cacheFingerprintsPrevFile.asFile.orNull
        val explainFile = parameters.cacheExplainOutputFile.asFile.orNull

        val previousText = if (fingerprintsFile.isFile) {
            runCatching { fingerprintsFile.readText() }.getOrNull()
        } else {
            null
        }
        val previousDoc = if (previousText != null) {
            runCatching { RewindCacheExplainAnalyzer.parseFingerprintsDocument(previousText) }
                .getOrDefault(RewindCacheExplainAnalyzer.FingerprintsDocument(emptyMap(), emptyMap()))
        } else {
            RewindCacheExplainAnalyzer.FingerprintsDocument(emptyMap(), emptyMap())
        }
        val previousRecords = previousDoc.tasks
        val previousDepHashes = previousDoc.dependencyHashes

        if (previousText != null && prevFile != null) {
            prevFile.parentFile?.mkdirs()
            prevFile.writeText(previousText)
        }

        val auditList = taskAuditRecords.toList()
        val auditByPath = auditList.associateBy { it.taskPath }
        val currentRecords = taskFingerprints.values
            .filter { it.hasActions && it.taskPath.substringAfterLast(':') != "rewindExplainCache" }
            .sortedBy { it.taskPath }
            .map { snapshot ->
                val audit = auditByPath[snapshot.taskPath]
                RewindCacheExplainAnalyzer.TaskFingerprintRecord(
                    taskPath = snapshot.taskPath,
                    hasActions = snapshot.hasActions,
                    outcome = audit?.outcome ?: "UNKNOWN",
                    executionReasons = audit?.executionReasons ?: emptyList(),
                    inputFiles = snapshot.inputFiles,
                    inputProperties = snapshot.inputProperties,
                    absolutePathLeaks = snapshot.absolutePathLeaks
                )
            }

        val currentDepHashes = TreeMap(resolvedDependencyHashes)
        val mergedRecords = RewindCacheExplainAnalyzer.mergeFingerprints(previousRecords, currentRecords, maxEntries = 500)
        val mergedDepHashes = RewindCacheExplainAnalyzer.mergeDependencyHashes(previousDepHashes, currentDepHashes, maxEntries = 500)
        val gradleVersion = parameters.gradleVersion.orNull?.takeIf { it.isNotBlank() }
        val javaVersion = parameters.javaVersion.orNull?.takeIf { it.isNotBlank() }

        fingerprintsFile.parentFile?.mkdirs()
        fingerprintsFile.writeText(
            RewindCacheExplainAnalyzer.formatFingerprintsJson(
                gradleVersion = gradleVersion,
                javaVersion = javaVersion,
                records = mergedRecords,
                dependencyHashes = mergedDepHashes
            )
        )

        if (previousText != null && explainFile != null) {
            val cacheMisses = RewindCacheExplainAnalyzer.diffAgainstPrevious(previousRecords, currentRecords)
            val changedDependencies = RewindCacheExplainAnalyzer.diffDependencyHashes(
                previous = previousDepHashes,
                current = currentDepHashes
            )
            val explainJson = RewindCacheExplainAnalyzer.formatCacheExplainJson(
                gradleVersion = gradleVersion,
                javaVersion = javaVersion,
                currentRecords = currentRecords,
                cacheMisses = cacheMisses,
                changedDependencies = changedDependencies
            )
            explainFile.parentFile?.mkdirs()
            explainFile.writeText(explainJson)
            System.err.println("[rewind-diagnose] Cache explain report: file://${explainFile.absolutePath}")
        }
    }

    private fun resolveJunitXmlPath(className: String?, junitXmlDir: File?): String? {
        if (className.isNullOrBlank() || junitXmlDir == null) return null
        val candidate = File(junitXmlDir, "TEST-$className.xml")
        return if (candidate.isFile) candidate.absolutePath else null
    }

    private fun toFailureDetail(failure: Failure, depth: Int = 0): FailureDetail {
        val causes = if (depth < MAX_CAUSE_DEPTH) {
            failure.causes.map { toFailureDetail(it, depth + 1) }
        } else {
            emptyList()
        }
        return FailureDetail(
            message = failure.message,
            description = failure.description,
            causes = causes
        )
    }

    internal companion object {
        private const val MAX_STACK_FRAMES = 20
        private const val MAX_CAUSE_DEPTH = 16
        private const val MAX_STDERR_TAIL_LINES = 30
        private const val MAX_HS_ERR_EXCERPT_LINES = 30

        private val EXIT_CODE_REGEX = Regex(
            "(?:exit(?:ed with)?\\s*(?:value|code)?\\s*:?\\s*|finished with non-zero exit value\\s*)(137|134|139|143)\\b",
            RegexOption.IGNORE_CASE
        )
        private val ANY_EXIT_CODE_REGEX = Regex(
            "(?:finished with non-zero exit value|exit(?:ed)?(?:\\s+with)?\\s*(?:value|code|status))\\s*:?\\s*(-?\\d+)\\b",
            RegexOption.IGNORE_CASE
        )
        private val TIMEOUT_OR_HANG_REGEX = Regex(
            "(?:\\btimed\\s*out\\b|\\btimeout\\b|TimeoutException|TestTimedOutException|\\bdeadlock\\b|\\bthread\\s*dump\\b)",
            RegexOption.IGNORE_CASE
        )

        private val PID_MANIFEST_REGEX = Regex(".*-pid\\d+\\.json$", RegexOption.IGNORE_CASE)

        private val STANDARD_ENV_VARS = setOf(
            "PATH", "HOME", "USER", "LOGNAME", "SHELL", "TERM", "LANG", "LC_ALL", "LC_CTYPE",
            "TMPDIR", "TEMP", "TMP", "PWD", "OLDPWD", "JAVA_HOME", "JRE_HOME", "JDK_HOME",
            "GRADLE_HOME", "GRADLE_USER_HOME", "GRADLE_OPTS", "JAVA_OPTS", "REWIND_HOME",
            "REWIND_DIAGNOSE_PLUGIN_JAR", "CI", "COLORTERM", "TERM_PROGRAM", "XPC_FLAGS",
            "XPC_SERVICE_NAME", "SHLVL", "MallocNanoZone", "__CF_USER_TEXT_ENCODING",
            "SystemRoot", "WINDIR", "COMSPEC", "PATHEXT", "APPDATA", "LOCALAPPDATA",
            "USERPROFILE", "OS", "PROCESSOR_ARCHITECTURE", "NUMBER_OF_PROCESSORS"
        )

        private val STANDARD_ENV_PREFIXES = listOf("REWIND_", "LC_", "XDG_", "SSH_", "DYLD_", "LD_")

        internal fun parseDeclaredTaskIoSnapshot(rawJson: String): RewindDiagnoseTaskIoObserver.TaskDeclaredIoSnapshot? =
            RewindDiagnoseTaskIoObserver.parseDeclaredTaskIoSnapshot(rawJson)

        internal fun collectTaskIoManifestsFromDirs(
            manifestDirs: Collection<File>,
            buildStartTimeMillis: Long?,
            target: MutableMap<String, RewindDiagnoseTaskIoObserver.TaskObservedIo>
        ) {
            val buildStartMs = buildStartTimeMillis ?: 0L
            for (dir in manifestDirs) {
                if (!dir.isDirectory) continue
                val files = dir.listFiles { f -> f.isFile && f.extension.equals("json", true) }
                    ?.sortedBy { it.name }
                    ?: continue
                for (file in files) {
                    if (buildStartMs > 0L &&
                        PID_MANIFEST_REGEX.matches(file.name) &&
                        file.lastModified() < buildStartMs - 1000L
                    ) {
                        continue
                    }
                    val text = runCatching { file.readText() }.getOrNull() ?: continue
                    ingestTaskIoManifestJson(text, target)
                }
            }
        }

        internal fun ingestTaskIoManifestJson(
            text: String,
            target: MutableMap<String, RewindDiagnoseTaskIoObserver.TaskObservedIo>
        ) {
            val parsed = runCatching { RewindCacheExplainAnalyzer.parseJsonValue(text) }.getOrNull() ?: return
            @Suppress("UNCHECKED_CAST")
            val entries: List<Map<String, Any?>> = when (parsed) {
                is List<*> -> parsed.mapNotNull { it as? Map<String, Any?> }
                is Map<*, *> -> {
                    val root = parsed as Map<String, Any?>
                    val nestedTasks = root["tasks"] as? List<*>
                    if (nestedTasks != null) {
                        nestedTasks.mapNotNull { it as? Map<String, Any?> }
                    } else {
                        listOf(root)
                    }
                }
                else -> emptyList()
            }

            for (obj in entries) {
                val taskPath = obj["taskPath"] as? String ?: continue
                val entry = target.getOrPut(taskPath) { RewindDiagnoseTaskIoObserver.TaskObservedIo() }
                val hasReadFilesField = obj.containsKey("readFiles") || obj.containsKey("observedInputs")
                if (hasReadFilesField) {
                    entry.hasFileTrace = true
                }
                (obj["readFiles"] as? List<*>).orEmpty().mapNotNull { it as? String }.forEach {
                    entry.readFiles.add(it)
                }
                (obj["observedInputs"] as? List<*>).orEmpty().mapNotNull { it as? String }.forEach {
                    entry.readFiles.add(it)
                }
                (obj["readEnv"] as? List<*>).orEmpty().mapNotNull { it as? String }.forEach {
                    entry.readEnv.add(it)
                }
                (obj["readSysProps"] as? List<*>).orEmpty().mapNotNull { it as? String }.forEach {
                    entry.readSysProps.add(it)
                }
            }
        }

        private fun isStandardEnvVar(name: String): Boolean {
            if (name in STANDARD_ENV_VARS) return true
            return STANDARD_ENV_PREFIXES.any { name.startsWith(it) }
        }

        internal fun computeUndeclaredInputs(
            rootDir: File,
            observedByTask: Map<String, RewindDiagnoseTaskIoObserver.TaskObservedIo>,
            auditRecords: List<TaskAuditRecord>,
            declaredByTask: Map<String, RewindDiagnoseTaskIoObserver.TaskDeclaredIoSnapshot>,
            gradleUserHomeDir: File? = null,
            undeclaredExecutables: List<UndeclaredInputFinding> = emptyList(),
            skippedAuditors: MutableSet<String>? = null
        ): List<UndeclaredInputFinding> {
            val byKey = TreeMap<String, UndeclaredInputFinding>()
            for (execFinding in undeclaredExecutables) {
                byKey.putIfAbsent(execFinding.dedupKey(), execFinding)
            }

            val canonicalRoot = RewindDiagnoseOverlapAnalyzer.normalizePath(rootDir)
            val canonicalUserHome = System.getProperty("user.home")?.takeIf { it.isNotBlank() }
                ?.let { RewindDiagnoseOverlapAnalyzer.normalizePath(File(it)) }
            val canonicalJavaHome = System.getProperty("java.home")?.takeIf { it.isNotBlank() }
                ?.let { RewindDiagnoseOverlapAnalyzer.normalizePath(File(it)) }
            val canonicalGradleUserHome = gradleUserHomeDir
                ?.let { RewindDiagnoseOverlapAnalyzer.normalizePath(it) }

            for ((taskPath, obs) in observedByTask) {
                if (taskPath.substringAfterLast(':').startsWith("rewind")) continue
                val declared = declaredByTask[taskPath]
                if (declared == null) {
                    skippedAuditors?.add("traceTaskIo")
                    continue
                }
                val declaredInputs = declared.declaredInputFiles
                    .map { RewindDiagnoseOverlapAnalyzer.normalizePath(File(it)) }
                val declaredClasspath = declared.declaredClasspathFiles
                    .map { RewindDiagnoseOverlapAnalyzer.normalizePath(File(it)) }
                val declaredOutputs = declared.declaredOutputFiles
                    .map { RewindDiagnoseOverlapAnalyzer.normalizePath(File(it)) }
                val tempDirNorm = declared.temporaryDirPath?.let { RewindDiagnoseOverlapAnalyzer.normalizePath(File(it)) }
                val declaredPropKeys = declared.declaredInputPropertyKeys

                // 1. undeclared_file_input
                for (rawFile in obs.readFiles) {
                    val f = File(rawFile)
                    val norm = RewindDiagnoseOverlapAnalyzer.normalizePath(if (f.isAbsolute) f else File(rootDir, rawFile))
                    val inWorkspaceOrHome = norm.startsWith(canonicalRoot) ||
                        (canonicalUserHome != null && norm.startsWith(canonicalUserHome))
                    if (!inWorkspaceOrHome) continue

                    val normStr = norm.toString().replace('\\', '/')
                    if (canonicalJavaHome != null && norm.startsWith(canonicalJavaHome)) continue
                    if (canonicalGradleUserHome != null && norm.startsWith(canonicalGradleUserHome)) continue
                    if (normStr.contains("/.gradle/") || normStr.endsWith("/.gradle")) continue
                    if (normStr.contains("/build/tmp/") || normStr.contains("/build/reports/rewind/")) continue
                    if (tempDirNorm != null && norm.startsWith(tempDirNorm)) continue
                    if (declaredInputs.any { RewindDiagnoseOverlapAnalyzer.pathsOverlap(it, norm) }) continue
                    if (declaredClasspath.any { RewindDiagnoseOverlapAnalyzer.pathsOverlap(it, norm) }) continue
                    if (declaredOutputs.any { RewindDiagnoseOverlapAnalyzer.pathsOverlap(it, norm) }) continue

                    val displayPath = RewindDiagnoseOverlapAnalyzer.toDisplayPath(norm, canonicalRoot)
                    val finding = UndeclaredInputFinding(
                        kind = "undeclared_file_input",
                        severity = "error",
                        taskPath = taskPath,
                        path = displayPath,
                        detail = "Task $taskPath read file '$displayPath' during execution without declaring it in inputs or classpath.",
                        remediation = "Declare '$displayPath' as a task input via @InputFile/@InputDirectory (with PathSensitivity.RELATIVE) or inputs.file(...)."
                    )
                    byKey.putIfAbsent(finding.dedupKey(), finding)
                }

                // 2. undeclared_env_input
                for (envName in obs.readEnv) {
                    if (isStandardEnvVar(envName)) continue
                    val isDeclared = envName in declaredPropKeys ||
                        "env.$envName" in declaredPropKeys ||
                        "environment.$envName" in declaredPropKeys
                    if (!isDeclared) {
                        val finding = UndeclaredInputFinding(
                            kind = "undeclared_env_input",
                            severity = "error",
                            taskPath = taskPath,
                            key = envName,
                            detail = "Task $taskPath read environment variable '$envName' without declaring it in task.inputs.properties.",
                            remediation = "Pass '$envName' via providers.environmentVariable('$envName') into a task @Input property."
                        )
                        byKey.putIfAbsent(finding.dedupKey(), finding)
                    }
                }

                // 3. undeclared_sysprop_input
                for (propKey in obs.readSysProps) {
                    if (RewindDiagnoseConfigLeakAnalyzer.isIgnoredSystemPropertyKey(propKey)) continue
                    val isDeclared = propKey in declaredPropKeys ||
                        "sysProp.$propKey" in declaredPropKeys ||
                        "systemProperty.$propKey" in declaredPropKeys ||
                        "systemProperties.$propKey" in declaredPropKeys
                    if (!isDeclared) {
                        val finding = UndeclaredInputFinding(
                            kind = "undeclared_sysprop_input",
                            severity = "error",
                            taskPath = taskPath,
                            key = propKey,
                            detail = "Task $taskPath read system property '$propKey' without declaring it in task.inputs.properties.",
                            remediation = "Pass '$propKey' via providers.systemProperty('$propKey') into a task @Input property."
                        )
                        byKey.putIfAbsent(finding.dedupKey(), finding)
                    }
                }
            }

            // 4. unused_declared_input (on non-incremental EXECUTED custom tasks with active file trace)
            val auditByPath = auditRecords.associateBy { it.taskPath }
            for ((taskPath, obs) in observedByTask) {
                if (!obs.hasFileTrace) continue
                val audit = auditByPath[taskPath] ?: continue
                if (audit.outcome != "EXECUTED" || audit.isIncremental) continue
                val declared = declaredByTask[taskPath] ?: continue
                if (declared.isBuiltinTask) continue
                if (taskPath.substringAfterLast(':').startsWith("rewind")) continue

                val observedNorms = obs.readFiles.map { raw ->
                    val f = File(raw)
                    RewindDiagnoseOverlapAnalyzer.normalizePath(if (f.isAbsolute) f else File(rootDir, raw))
                }.toSet()

                for (leafStr in declared.declaredInputLeafFiles) {
                    val leafNorm = RewindDiagnoseOverlapAnalyzer.normalizePath(File(leafStr))
                    if (leafNorm !in observedNorms) {
                        val displayPath = RewindDiagnoseOverlapAnalyzer.toDisplayPath(leafNorm, canonicalRoot)
                        val finding = UndeclaredInputFinding(
                            kind = "unused_declared_input",
                            severity = "warning",
                            taskPath = taskPath,
                            path = displayPath,
                            detail = "Custom task $taskPath declared input '$displayPath' which was not read during execution.",
                            remediation = "Narrow inputs on $taskPath so unused file '$displayPath' does not cause unnecessary cache misses."
                        )
                        byKey.putIfAbsent(finding.dedupKey(), finding)
                    }
                }
            }

            return byKey.values.toList()
        }

        private fun collectFailureLines(failures: List<FailureDetail>): List<String> {
            val out = ArrayList<String>()
            fun collectDetail(d: FailureDetail) {
                d.message?.let { out.add(it) }
                d.description?.let { out.addAll(it.lines()) }
                d.causes.forEach(::collectDetail)
            }
            failures.forEach(::collectDetail)
            return out
        }

        internal fun harvestCrashDiagnostics(
            failedTasks: List<FailedTaskRecord>,
            failedTests: List<FailedTestRecord>,
            rootDir: File?,
            gradleUserHomeDir: File?,
            gradleVersion: String?,
            buildStartTimeMillis: Long
        ): CrashDiagnostics? {
            val allFailureLines = ArrayList<String>()
            for (ft in failedTasks) {
                allFailureLines.addAll(collectFailureLines(ft.failures))
            }
            // Test messages are user data. Only a directly thrown VM error is evidence.
            val daemonTail = collectDaemonLogTail(
                gradleUserHomeDir, gradleVersion, buildStartTimeMillis, 4000
            )
            // A reused daemon also logs earlier builds and JVM flags such as MaxMetaspaceSize.
            val buildMarker = daemonTail.indexOfLast { it.contains("The daemon has started executing the build") }
            val daemonLines = daemonTail.drop(buildMarker + 1).filterNot {
                it.contains("DefaultDaemonContext[") || it.contains("GradleDaemon ") || it.contains("-XX:")
            }
            val joinedFailureText = (allFailureLines + daemonLines)
                .flatMap { it.lines() }
                .filterNot { ASSERTION_LINE.containsMatchIn(it) }
                .joinToString("\n")
            val exitCode = extractCrashExitCode(joinedFailureText)
            val signal = decodeExitSignal(exitCode)
            val hsErrFiles = findRecentHsErrLogs(
                rootDir = rootDir,
                gradleUserHomeDir = gradleUserHomeDir,
                gradleVersion = gradleVersion,
                minModifiedMillis = buildStartTimeMillis - 5000L
            )

            val isDaemonDisappeared = joinedFailureText.contains("daemon disappeared", ignoreCase = true) ||
                joinedFailureText.contains("daemon has disappeared", ignoreCase = true) ||
                joinedFailureText.contains("daemon process was killed", ignoreCase = true)
            val isOom = failedTests.any { it.exceptionClass == "java.lang.OutOfMemoryError" } ||
                joinedFailureText.contains("OutOfMemoryError", ignoreCase = true) ||
                joinedFailureText.contains("Java heap space", ignoreCase = true) ||
                joinedFailureText.contains("GC overhead limit exceeded", ignoreCase = true) ||
                joinedFailureText.lineSequence().any { it.trim().equals("Metaspace", ignoreCase = true) } ||
                joinedFailureText.contains("Direct buffer memory", ignoreCase = true)
            val isCompilerCrash = joinedFailureText.contains("An exception has occurred in the compiler", ignoreCase = true) ||
                joinedFailureText.contains("Internal compiler error", ignoreCase = true) ||
                joinedFailureText.contains("javac crashed", ignoreCase = true) ||
                joinedFailureText.contains("A fatal error has been detected by the Java Runtime Environment", ignoreCase = true)
            val isNativeSignalText = joinedFailureText.contains("SIGSEGV", ignoreCase = true) ||
                joinedFailureText.contains("SIGABRT", ignoreCase = true) ||
                joinedFailureText.contains("SIGKILL", ignoreCase = true)

            val hasCrashIndicator = exitCode != null ||
                hsErrFiles.isNotEmpty() ||
                isDaemonDisappeared ||
                isOom ||
                isCompilerCrash ||
                isNativeSignalText

            if (!hasCrashIndicator) return null

            val crashKind = when {
                exitCode == 137 || isOom -> "oom_kill"
                exitCode == 139 || exitCode == 134 || hsErrFiles.isNotEmpty() || isNativeSignalText -> "native_crash"
                exitCode == 143 -> "sigterm"
                isDaemonDisappeared -> "daemon_disappeared"
                isCompilerCrash -> "compiler_crash"
                else -> "worker_crash"
            }

            val hsErrExcerpt = hsErrFiles.firstOrNull()?.let { file ->
                runCatching {
                    file.useLines { lines ->
                        lines.take(MAX_HS_ERR_EXCERPT_LINES).joinToString("\n")
                    }
                }.getOrNull()
            }

            val stderrTail = (daemonLines + allFailureLines).filter { it.isNotBlank() }.takeLast(MAX_STDERR_TAIL_LINES)

            return CrashDiagnostics(
                crashKind = crashKind,
                exitCode = exitCode,
                signal = signal,
                hsErrLogs = hsErrFiles.map { it.absolutePath },
                hsErrExcerpt = hsErrExcerpt,
                stderrTail = stderrTail
            )
        }

        private fun extractCrashExitCode(text: String): Int? =
            EXIT_CODE_REGEX.find(text)?.groupValues?.getOrNull(1)?.toIntOrNull()

        internal fun extractAnyExitCode(text: String): Int? =
            ANY_EXIT_CODE_REGEX.find(text)?.groupValues?.getOrNull(1)?.toIntOrNull()

        internal fun decodeExitSignal(exitCode: Int?): String? = when (exitCode) {
            130 -> "SIGINT"
            131 -> "SIGQUIT"
            134 -> "SIGABRT"
            137 -> "SIGKILL (OOM/kill -9)"
            138 -> "SIGBUS"
            139 -> "SIGSEGV"
            141 -> "SIGPIPE"
            143 -> "SIGTERM"
            else -> null
        }

        internal fun parseForkedProcessMetadata(rawJsonItems: List<String>): Map<String, ForkedProcessMetadata> {
            val map = LinkedHashMap<String, ForkedProcessMetadata>()
            for (rawJson in rawJsonItems) {
                val obj = runCatching { RewindCacheExplainAnalyzer.parseJsonObject(rawJson) }.getOrNull() ?: continue
                val taskPath = obj["taskPath"] as? String ?: continue
                val taskType = obj["taskType"] as? String
                val argv = (obj["argv"] as? List<*>).orEmpty().mapNotNull { it as? String }
                val cwd = obj["cwd"] as? String
                map[taskPath] = ForkedProcessMetadata(
                    taskPath = taskPath,
                    taskType = taskType,
                    argv = argv,
                    cwd = cwd
                )
            }
            return map
        }

        private fun collectConciseFailureMessages(failures: List<FailureDetail>): List<String> {
            val out = ArrayList<String>()
            fun collectDetail(d: FailureDetail) {
                d.message?.let { msg ->
                    msg.lineSequence().map { it.trimEnd() }.filter { it.isNotBlank() }.forEach { out.add(it) }
                }
                if (d.message.isNullOrBlank()) {
                    d.description?.lineSequence()
                        ?.map { it.trimEnd() }
                        ?.filter { it.isNotBlank() && !it.trimStart().startsWith("at org.gradle.") }
                        ?.take(10)
                        ?.forEach { out.add(it) }
                }
                d.causes.forEach(::collectDetail)
            }
            failures.forEach(::collectDetail)
            return out
        }

        internal fun buildProcessLedger(
            taskOutcomes: List<TaskOutcomeRecord>,
            failedTasks: List<FailedTaskRecord>,
            failedTests: List<FailedTestRecord>,
            metadataByTask: Map<String, ForkedProcessMetadata>,
            gradleUserHomeDir: File?,
            gradleVersion: String?,
            minModifiedMillis: Long
        ): List<ProcessLedgerEntry> {
            val failedTaskByPath = failedTasks.associateBy { it.taskPath }
            val failedTestsByTask = failedTests.groupBy { it.taskPath }
            val outcomeByPath = LinkedHashMap<String, TaskOutcomeRecord>()
            for (rec in taskOutcomes) {
                outcomeByPath[rec.taskPath] = rec
            }
            for (ft in failedTasks) {
                outcomeByPath.putIfAbsent(
                    ft.taskPath,
                    TaskOutcomeRecord(
                        taskPath = ft.taskPath,
                        outcome = "FAILED",
                        failed = true,
                        durationMs = ft.durationMs
                    )
                )
            }

            val entries = ArrayList<ProcessLedgerEntry>()
            for ((taskPath, outcomeRec) in outcomeByPath) {
                val meta = metadataByTask[taskPath]
                val failedTask = failedTaskByPath[taskPath]
                val failureLines = if (failedTask != null) collectFailureLines(failedTask.failures) else emptyList()
                val conciseFailureLines = if (failedTask != null) {
                    collectConciseFailureMessages(failedTask.failures)
                } else {
                    emptyList()
                }
                val reportedExitCode = if (failureLines.isNotEmpty()) {
                    extractAnyExitCode(failureLines.joinToString("\n"))
                } else {
                    null
                }
                val isExecutedForked = meta != null &&
                    (outcomeRec.outcome == "EXECUTED" || outcomeRec.outcome == "FAILED")
                val isFailedWithExitCode = failedTask != null && reportedExitCode != null

                if (!isExecutedForked && !isFailedWithExitCode) {
                    continue
                }

                val exitCode = when {
                    !outcomeRec.failed -> 0
                    reportedExitCode != null -> reportedExitCode
                    else -> null
                }
                val signal = decodeExitSignal(exitCode)
                val stderrTail = if (outcomeRec.failed) {
                    collectProcessStderrTail(
                        failureLines = conciseFailureLines,
                        taskFailedTests = failedTestsByTask[taskPath].orEmpty(),
                        gradleUserHomeDir = gradleUserHomeDir,
                        gradleVersion = gradleVersion,
                        minModifiedMillis = minModifiedMillis
                    )
                } else {
                    emptyList()
                }

                entries.add(
                    ProcessLedgerEntry(
                        taskPath = taskPath,
                        taskType = meta?.taskType,
                        argv = meta?.argv ?: emptyList(),
                        cwd = meta?.cwd,
                        exitCode = exitCode,
                        signal = signal,
                        failed = outcomeRec.failed,
                        durationMs = outcomeRec.durationMs,
                        stderrTail = stderrTail
                    )
                )
            }
            return entries
        }

        private fun collectProcessStderrTail(
            failureLines: List<String>,
            taskFailedTests: List<FailedTestRecord>,
            gradleUserHomeDir: File?,
            gradleVersion: String?,
            minModifiedMillis: Long
        ): List<String> {
            val collected = ArrayList<String>()
            val xmlFiles = LinkedHashSet<File>()
            for (test in taskFailedTests) {
                test.junitXmlPath?.let { path ->
                    val f = File(path)
                    if (f.isFile) xmlFiles.add(f)
                }
            }
            if (xmlFiles.isEmpty()) {
                for (test in taskFailedTests) {
                    val dir = test.junitXmlDir
                    if (dir != null && dir.isDirectory) {
                        dir.listFiles { f -> f.isFile && f.name.startsWith("TEST-") && f.extension.equals("xml", true) }
                            ?.sortedBy { it.name }
                            ?.let { xmlFiles.addAll(it) }
                    }
                }
            }
            for (line in failureLines) {
                val trimmed = line.trimEnd()
                if (trimmed.isNotBlank()) {
                    collected.add(trimmed)
                }
            }
            for (xmlFile in xmlFiles) {
                val xmlText = runCatching { xmlFile.readText() }.getOrNull() ?: continue
                collected.addAll(extractXmlTagContents(xmlText, "system-err"))
            }
            if (collected.isNotEmpty()) {
                return collected.takeLast(MAX_STDERR_TAIL_LINES)
            }
            return collectDaemonLogTail(
                gradleUserHomeDir = gradleUserHomeDir,
                gradleVersion = gradleVersion,
                minModifiedMillis = minModifiedMillis,
                maxLines = MAX_STDERR_TAIL_LINES
            )
        }

        internal fun extractXmlTagContents(xmlText: String, tagName: String): List<String> {
            val tagRegex = Regex(
                "<$tagName\\b[^>]*>(.*?)</$tagName>",
                setOf(RegexOption.DOT_MATCHES_ALL)
            )
            val lines = ArrayList<String>()
            for (match in tagRegex.findAll(xmlText)) {
                var body = match.groupValues[1]
                body = body.replace("]]]]><![CDATA[>", "]]>")
                body = body.replace("<![CDATA[", "").replace("]]>", "")
                body = body
                    .replace("&lt;", "<")
                    .replace("&gt;", ">")
                    .replace("&quot;", "\"")
                    .replace("&apos;", "'")
                    .replace("&#10;", "\n")
                    .replace("&#13;", "\r")
                    .replace("&amp;", "&")
                for (line in body.lineSequence()) {
                    val trimmed = line.trimEnd()
                    if (trimmed.isNotBlank()) {
                        lines.add(trimmed)
                    }
                }
            }
            return lines
        }

        internal fun harvestHangAnalysis(
            failedTasks: List<FailedTaskRecord>,
            failedTests: List<FailedTestRecord>,
            rootDir: File?,
            gradleUserHomeDir: File?,
            gradleVersion: String?,
            minModifiedMillis: Long
        ): RewindDiagnoseHangAnalyzer.ThreadDumpAnalysis? {
            val failureTextLines = ArrayList<String>()
            for (ft in failedTasks) {
                failureTextLines.addAll(collectFailureLines(ft.failures))
            }
            for (test in failedTests) {
                test.exceptionClass?.let { failureTextLines.add(it) }
                test.message?.let { failureTextLines.add(it) }
                failureTextLines.addAll(test.stackTraceTop)
                test.junitXmlPath?.let { path ->
                    val f = File(path)
                    if (f.isFile) {
                        val xmlText = runCatching { f.readText() }.getOrNull()
                        if (xmlText != null) {
                            failureTextLines.addAll(extractXmlTagContents(xmlText, "system-out"))
                            failureTextLines.addAll(extractXmlTagContents(xmlText, "system-err"))
                        }
                    }
                }
            }

            val joinedFailureText = failureTextLines.joinToString("\n")
            RewindDiagnoseHangAnalyzer.extractThreadDumpFromLogs(joinedFailureText)?.let { dump ->
                val analysis = RewindDiagnoseHangAnalyzer.analyzeThreadDump(dump)
                if (analysis.threads.isNotEmpty()) {
                    return analysis
                }
            }

            val threadDumpFiles = findRecentThreadDumpFiles(rootDir, minModifiedMillis)
            for (file in threadDumpFiles) {
                val text = runCatching { file.readText() }.getOrNull() ?: continue
                val dump = RewindDiagnoseHangAnalyzer.extractThreadDumpFromLogs(text) ?: text
                val analysis = RewindDiagnoseHangAnalyzer.analyzeThreadDump(dump)
                if (analysis.threads.isNotEmpty()) {
                    return analysis
                }
            }

            if (TIMEOUT_OR_HANG_REGEX.containsMatchIn(joinedFailureText)) {
                val daemonLogLines = collectDaemonLogTail(
                    gradleUserHomeDir = gradleUserHomeDir,
                    gradleVersion = gradleVersion,
                    minModifiedMillis = minModifiedMillis,
                    maxLines = 4000
                )
                if (daemonLogLines.isNotEmpty()) {
                    val daemonText = daemonLogLines.joinToString("\n")
                    RewindDiagnoseHangAnalyzer.extractThreadDumpFromLogs(daemonText)?.let { dump ->
                        val analysis = RewindDiagnoseHangAnalyzer.analyzeThreadDump(dump)
                        if (analysis.threads.isNotEmpty()) {
                            return analysis
                        }
                    }
                }
                // close() runs in the daemon after the test fork has exited.
            }

            return null
        }

        private fun findRecentThreadDumpFiles(rootDir: File?, minModifiedMillis: Long): List<File> {
            if (rootDir == null || !rootDir.isDirectory) return emptyList()
            val candidates = LinkedHashSet<File>()
            fun isMatchingThreadDump(f: File): Boolean =
                f.isFile &&
                    f.name.startsWith("threaddump", ignoreCase = true) &&
                    f.name.endsWith(".txt", ignoreCase = true) &&
                    f.lastModified() >= minModifiedMillis

            rootDir.listFiles()?.filter(::isMatchingThreadDump)?.let { candidates.addAll(it) }
            val buildDir = File(rootDir, "build")
            if (buildDir.isDirectory) {
                buildDir.walkTopDown().maxDepth(4).filter(::isMatchingThreadDump).forEach { candidates.add(it) }
            }
            return candidates.sortedByDescending { it.lastModified() }
        }

        private fun findRecentHsErrLogs(
            rootDir: File?,
            gradleUserHomeDir: File?,
            gradleVersion: String?,
            minModifiedMillis: Long
        ): List<File> {
            val candidates = LinkedHashSet<File>()
            if (rootDir != null && rootDir.isDirectory) {
                rootDir.listFiles()?.filter { isMatchingHsErr(it, minModifiedMillis) }?.let { candidates.addAll(it) }
                val buildDir = File(rootDir, "build")
                if (buildDir.isDirectory) {
                    buildDir.walkTopDown().maxDepth(4).filter { isMatchingHsErr(it, minModifiedMillis) }
                        .forEach { candidates.add(it) }
                }
            }
            val daemonDirs = LinkedHashSet<File>()
            if (gradleUserHomeDir != null && !gradleVersion.isNullOrBlank()) {
                daemonDirs.add(File(gradleUserHomeDir, "daemon/$gradleVersion"))
            }
            System.getProperty("user.home")?.takeIf { it.isNotBlank() }?.let { home ->
                if (!gradleVersion.isNullOrBlank()) {
                    daemonDirs.add(File(home, ".gradle/daemon/$gradleVersion"))
                }
            }
            for (dDir in daemonDirs) {
                if (dDir.isDirectory) {
                    dDir.listFiles()?.filter { isMatchingHsErr(it, minModifiedMillis) }?.let { candidates.addAll(it) }
                }
            }
            System.getProperty("java.io.tmpdir")?.takeIf { it.isNotBlank() }?.let { tmp ->
                val tmpDir = File(tmp)
                if (tmpDir.isDirectory) {
                    tmpDir.listFiles()?.filter { isMatchingHsErr(it, minModifiedMillis) }?.let { candidates.addAll(it) }
                }
            }
            return candidates.sortedByDescending { it.lastModified() }
        }

        private fun isMatchingHsErr(file: File, minModifiedMillis: Long): Boolean =
            file.isFile &&
                file.name.startsWith("hs_err_pid") &&
                file.name.endsWith(".log") &&
                file.lastModified() >= minModifiedMillis

        private val ASSERTION_LINE = Regex("Assertion(?:Failed)?Error|ComparisonFailure|assertThrows|assertEquals")

        internal fun readTailLines(file: File, maxBytes: Long = 64L * 1024L, maxLines: Int): List<String> =
            java.io.RandomAccessFile(file, "r").use { input ->
                val length = input.length()
                val start = maxOf(0L, length - maxBytes)
                input.seek(start)
                val bytes = ByteArray((length - start).toInt())
                input.readFully(bytes)
                val text = bytes.toString(Charsets.UTF_8)
                val complete = if (start == 0L) text else text.substringAfter('\n', "")
                complete.lines().filter { it.isNotBlank() }.takeLast(maxLines)
            }

        private fun collectDaemonLogTail(
            gradleUserHomeDir: File?,
            gradleVersion: String?,
            minModifiedMillis: Long,
            maxLines: Int
        ): List<String> {
            if (gradleVersion.isNullOrBlank()) return emptyList()
            val daemonDirs = LinkedHashSet<File>()
            if (gradleUserHomeDir != null) {
                daemonDirs.add(File(gradleUserHomeDir, "daemon/$gradleVersion"))
            }
            System.getProperty("user.home")?.takeIf { it.isNotBlank() }?.let { home ->
                daemonDirs.add(File(home, ".gradle/daemon/$gradleVersion"))
            }
            val latestLog = daemonDirs
                .filter { it.isDirectory }
                .flatMap { dir ->
                    dir.listFiles { f ->
                        f.isFile && f.name.startsWith("daemon-") && f.name.endsWith(".out.log") &&
                            f.lastModified() >= minModifiedMillis
                    }?.toList().orEmpty()
                }
                .maxByOrNull { it.lastModified() }
                ?: return emptyList()

            return runCatching {
                readTailLines(latestLog, maxLines = maxLines)
            }.getOrDefault(emptyList())
        }

        internal fun formatFailureReportJson(
            kind: String,
            gradleVersion: String?,
            javaVersion: String?,
            taskOrderSeed: String?,
            rewindSeed: String?,
            executedTasks: List<String>,
            failedTasks: List<FailedTaskRecord>,
            failedTests: List<FailedTestRecord>,
            crashDiagnostics: CrashDiagnostics? = null,
            processLedger: List<ProcessLedgerEntry> = emptyList(),
            hangAnalysis: RewindDiagnoseHangAnalyzer.ThreadDumpAnalysis? = null
        ): String {
            val sb = StringBuilder(512)
            sb.append("{\n")
            sb.append("  \"schemaVersion\": \"rewind-diagnose/v1\",\n")
            sb.append("  \"status\": \"failed\",\n")
            sb.append("  \"kind\": ").append(jsonStringOrNull(kind)).append(",\n")
            sb.append("  \"gradleVersion\": ").append(jsonStringOrNull(gradleVersion)).append(",\n")
            sb.append("  \"javaVersion\": ").append(jsonStringOrNull(javaVersion)).append(",\n")
            sb.append("  \"taskOrderSeed\": ").append(jsonStringOrNull(taskOrderSeed)).append(",\n")
            sb.append("  \"rewindSeed\": ").append(jsonStringOrNull(rewindSeed)).append(",\n")
            sb.append("  \"executedTasks\": ")
            appendStringArray(sb, executedTasks, indent = "  ")
            sb.append(",\n")
            sb.append("  \"failedTasks\": ")
            appendFailedTasksArray(sb, failedTasks)
            sb.append(",\n")
            sb.append("  \"failedTests\": ")
            appendFailedTestsArray(sb, failedTests)
            sb.append(",\n")
            sb.append("  \"crashDiagnostics\": ")
            appendCrashDiagnostics(sb, crashDiagnostics)
            sb.append(",\n")
            sb.append("  \"processLedger\": ")
            appendProcessLedgerArray(sb, processLedger)
            sb.append(",\n")
            sb.append("  \"hangAnalysis\": ")
            if (hangAnalysis == null) {
                sb.append("null")
            } else {
                val lines = hangAnalysis.toJson().trim().lines()
                lines.forEachIndexed { idx, line ->
                    if (idx > 0) sb.append("  ")
                    sb.append(line)
                    if (idx + 1 < lines.size) sb.append("\n")
                }
            }
            sb.append("\n}\n")
            return sb.toString()
        }

        private fun appendProcessLedgerArray(sb: StringBuilder, entries: List<ProcessLedgerEntry>) {
            if (entries.isEmpty()) {
                sb.append("[]")
                return
            }
            sb.append("[\n")
            entries.forEachIndexed { idx, entry ->
                sb.append("    {\n")
                sb.append("      \"taskPath\": ").append(jsonStringOrNull(entry.taskPath)).append(",\n")
                sb.append("      \"taskType\": ").append(jsonStringOrNull(entry.taskType)).append(",\n")
                sb.append("      \"argv\": ")
                appendStringArray(sb, entry.argv, indent = "      ")
                sb.append(",\n")
                sb.append("      \"cwd\": ").append(jsonStringOrNull(entry.cwd)).append(",\n")
                sb.append("      \"exitCode\": ").append(entry.exitCode?.toString() ?: "null").append(",\n")
                sb.append("      \"signal\": ").append(jsonStringOrNull(entry.signal)).append(",\n")
                sb.append("      \"failed\": ").append(entry.failed).append(",\n")
                sb.append("      \"durationMs\": ").append(entry.durationMs).append(",\n")
                sb.append("      \"stderrTail\": ")
                appendStringArray(sb, entry.stderrTail, indent = "      ")
                sb.append("\n    }")
                if (idx + 1 < entries.size) sb.append(",")
                sb.append("\n")
            }
            sb.append("  ]")
        }

        private fun appendCrashDiagnostics(sb: StringBuilder, crash: CrashDiagnostics?) {
            if (crash == null) {
                sb.append("null")
                return
            }
            sb.append("{\n")
            sb.append("    \"crashKind\": ").append(jsonStringOrNull(crash.crashKind)).append(",\n")
            sb.append("    \"exitCode\": ").append(crash.exitCode?.toString() ?: "null").append(",\n")
            sb.append("    \"signal\": ").append(jsonStringOrNull(crash.signal)).append(",\n")
            sb.append("    \"hsErrLogs\": ")
            appendStringArray(sb, crash.hsErrLogs, indent = "    ")
            sb.append(",\n")
            sb.append("    \"hsErrExcerpt\": ").append(jsonStringOrNull(crash.hsErrExcerpt)).append(",\n")
            sb.append("    \"stderrTail\": ")
            appendStringArray(sb, crash.stderrTail, indent = "    ")
            sb.append("\n  }")
        }

        internal fun isCacheMissDiagnosticReason(reason: String): Boolean {
            if (reason.isBlank()) return false
            if (reason.contains("No history is available", ignoreCase = true)) return false
            if (reason.contains("has not declared any outputs", ignoreCase = true)) return false
            if (reason.contains("Task has failed previously", ignoreCase = true)) return false
            return reason.contains("has changed", ignoreCase = true) ||
                reason.contains("have changed", ignoreCase = true) ||
                reason.contains("upToDateWhen is false", ignoreCase = true) ||
                reason.contains("Caching has been disabled", ignoreCase = true) ||
                reason.contains("has been removed", ignoreCase = true) ||
                reason.contains("has been modified", ignoreCase = true) ||
                reason.contains("has been added", ignoreCase = true) ||
                reason.contains("was modified", ignoreCase = true)
        }

        internal fun formatHermeticityReportJson(
            gradleVersion: String?,
            javaVersion: String?,
            osName: String?,
            osArch: String?,
            buildTasks: List<String>,
            taskOverlapJsonObjects: List<String>,
            auditRecords: List<TaskAuditRecord>,
            cacheMissTasks: List<TaskAuditRecord>,
            configLeakJsonObjects: List<String> = emptyList(),
            configIoJsonObjects: List<String> = emptyList(),
            undeclaredInputJsonObjects: List<String> = emptyList(),
            skippedAuditors: List<String> = emptyList()
        ): String {
            val executedCount = auditRecords.count { it.outcome == "EXECUTED" }
            val upToDateCount = auditRecords.count { it.outcome == "UP-TO-DATE" }
            val fromCacheCount = auditRecords.count { it.outcome == "FROM-CACHE" }
            val failedCount = auditRecords.count { it.outcome == "FAILED" }
            val skippedCount = auditRecords.size - executedCount - upToDateCount - fromCacheCount - failedCount

            val taskOverlapsCount = taskOverlapJsonObjects.size
            val cacheMissDiagnosticsCount = cacheMissTasks.size
            val configLeaksCount = configLeakJsonObjects.size
            val configIoFindingsCount = configIoJsonObjects.size
            val undeclaredInputsCount = undeclaredInputJsonObjects.size
            val totalFindings = taskOverlapsCount + cacheMissDiagnosticsCount + configLeaksCount +
                configIoFindingsCount + undeclaredInputsCount
            val status = when {
                failedCount > 0 -> "failed"
                totalFindings > 0 -> "violations_found"
                skippedAuditors.isNotEmpty() -> "inconclusive"
                else -> "clean"
            }

            val sb = StringBuilder(1024)
            sb.append("{\n")
            sb.append("  \"schemaVersion\": \"rewind-hermeticity/v1\",\n")
            sb.append("  \"status\": ").append(jsonStringOrNull(status)).append(",\n")
            if (skippedAuditors.isNotEmpty()) {
                sb.append("  \"skippedAuditors\": ")
                appendStringArray(sb, skippedAuditors, indent = "  ")
                sb.append(",\n")
            }
            sb.append("  \"mode\": \"passive\",\n")
            sb.append("  \"gradleVersion\": ").append(jsonStringOrNull(gradleVersion)).append(",\n")
            sb.append("  \"javaVersion\": ").append(jsonStringOrNull(javaVersion)).append(",\n")
            sb.append("  \"osName\": ").append(jsonStringOrNull(osName)).append(",\n")
            sb.append("  \"osArch\": ").append(jsonStringOrNull(osArch)).append(",\n")
            sb.append("  \"buildTasks\": ")
            appendStringArray(sb, buildTasks, indent = "  ")
            sb.append(",\n")
            sb.append("  \"summary\": {\n")
            sb.append("    \"totalFindings\": ").append(totalFindings).append(",\n")
            sb.append("    \"taskOverlaps\": ").append(taskOverlapsCount).append(",\n")
            sb.append("    \"undeclaredOutputs\": 0,\n")
            sb.append("    \"undeclaredInputs\": ").append(undeclaredInputsCount).append(",\n")
            sb.append("    \"cachePoisoningRisks\": 0,\n")
            sb.append("    \"cacheMissDiagnostics\": ").append(cacheMissDiagnosticsCount).append(",\n")
            sb.append("    \"configLeaks\": ").append(configLeaksCount).append(",\n")
            sb.append("    \"configIoFindings\": ").append(configIoFindingsCount).append(",\n")
            sb.append("    \"nonReproducibleArtifacts\": 0,\n")
            sb.append("    \"orderDependentFailures\": 0\n")
            sb.append("  },\n")
            sb.append("  \"taskOverlaps\": ")
            appendRawJsonObjectsArray(sb, taskOverlapJsonObjects)
            sb.append(",\n")
            sb.append("  \"configLeaks\": ")
            appendRawJsonObjectsArray(sb, configLeakJsonObjects)
            sb.append(",\n")
            sb.append("  \"configIoFindings\": ")
            appendRawJsonObjectsArray(sb, configIoJsonObjects)
            sb.append(",\n")
            sb.append("  \"undeclaredInputs\": ")
            appendRawJsonObjectsArray(sb, undeclaredInputJsonObjects)
            sb.append(",\n")
            sb.append("  \"undeclaredOutputs\": [],\n")
            sb.append("  \"cachePoisoningRisks\": [],\n")
            sb.append("  \"cacheAudit\": {\n")
            sb.append("    \"executedCount\": ").append(executedCount).append(",\n")
            sb.append("    \"upToDateCount\": ").append(upToDateCount).append(",\n")
            sb.append("    \"fromCacheCount\": ").append(fromCacheCount).append(",\n")
            sb.append("    \"skippedCount\": ").append(skippedCount).append(",\n")
            sb.append("    \"failedCount\": ").append(failedCount).append(",\n")
            sb.append("    \"notUpToDateOnRerun\": ")
            appendTaskAuditArray(sb, cacheMissTasks, indent = "    ")
            sb.append(",\n")
            sb.append("    \"cacheMissDiagnostics\": ")
            appendTaskAuditArray(sb, cacheMissTasks, indent = "    ")
            sb.append(",\n")
            sb.append("    \"tasks\": ")
            appendTaskAuditArray(sb, auditRecords, indent = "    ")
            sb.append("\n  },\n")
            sb.append("  \"nonReproducibleArtifacts\": [],\n")
            sb.append("  \"orderDependentFailures\": null\n")
            sb.append("}\n")
            return sb.toString()
        }

        private fun appendRawJsonObjectsArray(sb: StringBuilder, items: List<String>) {
            if (items.isEmpty()) {
                sb.append("[]")
                return
            }
            sb.append("[\n")
            items.forEachIndexed { idx, rawJson ->
                val indented = rawJson.trim().lines().joinToString("\n") { "    $it" }
                sb.append(indented)
                if (idx + 1 < items.size) sb.append(",")
                sb.append("\n")
            }
            sb.append("  ]")
        }

        private fun appendTaskAuditArray(sb: StringBuilder, records: List<TaskAuditRecord>, indent: String) {
            if (records.isEmpty()) {
                sb.append("[]")
                return
            }
            val inner = "$indent  "
            sb.append("[\n")
            records.forEachIndexed { idx, record ->
                sb.append(inner).append("{\n")
                sb.append(inner).append("  \"taskPath\": ").append(jsonStringOrNull(record.taskPath)).append(",\n")
                sb.append(inner).append("  \"outcome\": ").append(jsonStringOrNull(record.outcome)).append(",\n")
                sb.append(inner).append("  \"durationMs\": ").append(record.durationMs).append(",\n")
                sb.append(inner).append("  \"isIncremental\": ").append(record.isIncremental).append(",\n")
                sb.append(inner).append("  \"executionReasons\": ")
                appendStringArray(sb, record.executionReasons, indent = "$inner  ")
                sb.append("\n").append(inner).append("}")
                if (idx + 1 < records.size) sb.append(",")
                sb.append("\n")
            }
            sb.append(indent).append("]")
        }

        internal fun appendStringArray(sb: StringBuilder, items: List<String>, indent: String) {
            if (items.isEmpty()) {
                sb.append("[]")
                return
            }
            sb.append("[\n")
            items.forEachIndexed { idx, item ->
                sb.append(indent).append("  ").append(jsonStringOrNull(item))
                if (idx + 1 < items.size) sb.append(",")
                sb.append("\n")
            }
            sb.append(indent).append("]")
        }

        private fun appendFailedTasksArray(sb: StringBuilder, tasks: List<FailedTaskRecord>) {
            if (tasks.isEmpty()) {
                sb.append("[]")
                return
            }
            sb.append("[\n")
            tasks.forEachIndexed { idx, task ->
                sb.append("    {\n")
                sb.append("      \"taskPath\": ").append(jsonStringOrNull(task.taskPath)).append(",\n")
                sb.append("      \"durationMs\": ").append(task.durationMs).append(",\n")
                sb.append("      \"failures\": ")
                appendFailureDetailsArray(sb, task.failures, indent = "      ")
                sb.append("\n    }")
                if (idx + 1 < tasks.size) sb.append(",")
                sb.append("\n")
            }
            sb.append("  ]")
        }

        private fun appendFailureDetailsArray(sb: StringBuilder, details: List<FailureDetail>, indent: String) {
            if (details.isEmpty()) {
                sb.append("[]")
                return
            }
            val inner = "$indent  "
            sb.append("[\n")
            details.forEachIndexed { idx, detail ->
                sb.append(inner).append("{\n")
                sb.append(inner).append("  \"message\": ").append(jsonStringOrNull(detail.message)).append(",\n")
                sb.append(inner).append("  \"description\": ").append(jsonStringOrNull(detail.description)).append(",\n")
                sb.append(inner).append("  \"causes\": ")
                appendFailureDetailsArray(sb, detail.causes, indent = "$inner  ")
                sb.append("\n").append(inner).append("}")
                if (idx + 1 < details.size) sb.append(",")
                sb.append("\n")
            }
            sb.append(indent).append("]")
        }

        private fun appendFailedTestsArray(sb: StringBuilder, tests: List<FailedTestRecord>) {
            if (tests.isEmpty()) {
                sb.append("[]")
                return
            }
            sb.append("[\n")
            tests.forEachIndexed { idx, test ->
                sb.append("    {\n")
                sb.append("      \"taskPath\": ").append(jsonStringOrNull(test.taskPath)).append(",\n")
                sb.append("      \"className\": ").append(jsonStringOrNull(test.className)).append(",\n")
                sb.append("      \"methodName\": ").append(jsonStringOrNull(test.methodName)).append(",\n")
                sb.append("      \"exceptionClass\": ").append(jsonStringOrNull(test.exceptionClass)).append(",\n")
                sb.append("      \"message\": ").append(jsonStringOrNull(test.message)).append(",\n")
                sb.append("      \"stackTraceTop\": ")
                appendStringArray(sb, test.stackTraceTop, indent = "      ")
                sb.append(",\n")
                sb.append("      \"junitXmlPath\": ").append(jsonStringOrNull(test.junitXmlPath)).append("\n")
                sb.append("    }")
                if (idx + 1 < tests.size) sb.append(",")
                sb.append("\n")
            }
            sb.append("  ]")
        }

        internal fun jsonStringOrNull(value: String?): String {
            if (value == null) return "null"
            val sb = StringBuilder(value.length + 2)
            sb.append('"')
            for (ch in value) {
                when (ch) {
                    '"' -> sb.append("\\\"")
                    '\\' -> sb.append("\\\\")
                    '\b' -> sb.append("\\b")
                    '\u000C' -> sb.append("\\f")
                    '\n' -> sb.append("\\n")
                    '\r' -> sb.append("\\r")
                    '\t' -> sb.append("\\t")
                    else -> if (ch.code < 0x20) {
                        sb.append("\\u%04x".format(ch.code))
                    } else {
                        sb.append(ch)
                    }
                }
            }
            sb.append('"')
            return sb.toString()
        }
    }
}
