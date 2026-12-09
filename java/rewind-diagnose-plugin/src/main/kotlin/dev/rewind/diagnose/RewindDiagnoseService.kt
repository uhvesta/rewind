package dev.rewind.diagnose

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
import java.util.TreeMap
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.ConcurrentLinkedQueue

/**
 * Zero-overhead BuildService that collects executed/failed tasks and failed tests,
 * emitting `build/reports/rewind/failure-report.json` only when a build fails, and
 * optionally emitting `build/reports/rewind/hermeticity-report.json` when passive
 * cache or task-overlap auditing is opted in.
 */
abstract class RewindDiagnoseService :
    BuildService<RewindDiagnoseService.Params>,
    OperationCompletionListener,
    AutoCloseable {

    interface Params : BuildServiceParameters {
        val outputFile: RegularFileProperty
        val gradleVersion: Property<String>
        val javaVersion: Property<String>
        val taskOrderSeed: Property<String>
        val rewindSeed: Property<String>
        val auditCache: Property<Boolean>
        val auditTaskOverlap: Property<Boolean>
        val auditConfigLeaks: Property<Boolean>
        val explainCache: Property<Boolean>
        val hermeticityOutputFile: RegularFileProperty
        val cacheFingerprintsFile: RegularFileProperty
        val cacheFingerprintsPrevFile: RegularFileProperty
        val cacheExplainOutputFile: RegularFileProperty
        val staticOverlapFindingsJson: ListProperty<String>
        val staticConfigLeakFindingsJson: ListProperty<String>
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

    val executedTasks: ConcurrentLinkedQueue<String> = ConcurrentLinkedQueue()
    val failedTasks: ConcurrentLinkedQueue<FailedTaskRecord> = ConcurrentLinkedQueue()
    val failedTests: ConcurrentLinkedQueue<FailedTestRecord> = ConcurrentLinkedQueue()
    val taskAuditRecords: ConcurrentLinkedQueue<TaskAuditRecord> = ConcurrentLinkedQueue()
    private val taskFingerprints: ConcurrentHashMap<String, RewindCacheExplainAnalyzer.TaskFingerprintSnapshot> =
        ConcurrentHashMap()
    private val runtimeConfigLeakFindings: ConcurrentHashMap<String, RewindDiagnoseConfigLeakAnalyzer.ConfigLeakFinding> =
        ConcurrentHashMap()
    private val inspectedInputTaskPaths: MutableSet<String> = ConcurrentHashMap.newKeySet()

    internal fun recordTaskFingerprint(snapshot: RewindCacheExplainAnalyzer.TaskFingerprintSnapshot) {
        taskFingerprints[snapshot.taskPath] = snapshot
    }

    internal fun hasTaskFingerprint(taskPath: String): Boolean = taskFingerprints.containsKey(taskPath)

    internal fun recordConfigLeakFinding(finding: RewindDiagnoseConfigLeakAnalyzer.ConfigLeakFinding) {
        runtimeConfigLeakFindings.putIfAbsent(finding.dedupKey(), finding)
    }

    internal fun markTaskInputsInspected(taskPath: String): Boolean = inspectedInputTaskPaths.add(taskPath)

    override fun onFinish(event: FinishEvent) {
        if (event is TaskFinishEvent) {
            val taskPath = event.descriptor.taskPath
            executedTasks.add(taskPath)
            val result = event.result
            if (result is TaskFailureResult) {
                val durationMs = (result.endTime - result.startTime).coerceAtLeast(0L)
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
            val explainCache = parameters.explainCache.getOrElse(false)
            if (auditCache || auditTaskOverlap || auditConfigLeaks || explainCache) {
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
        writeOrCleanFailureReport()

        val auditCache = parameters.auditCache.getOrElse(false)
        val auditTaskOverlap = parameters.auditTaskOverlap.getOrElse(false)
        val auditConfigLeaks = parameters.auditConfigLeaks.getOrElse(false)
        val explainCache = parameters.explainCache.getOrElse(false)
        val skipHermeticity = parameters.skipHermeticityReport.getOrElse(false)
        if ((auditCache || auditTaskOverlap || auditConfigLeaks) && !skipHermeticity) {
            writeHermeticityReport(
                auditCache = auditCache,
                auditTaskOverlap = auditTaskOverlap,
                auditConfigLeaks = auditConfigLeaks
            )
        }
        if (explainCache && !skipHermeticity) {
            writeCacheExplainReports()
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

        val kind = if (resolvedTests.isNotEmpty()) "test_failure" else "task_failure"
        val json = formatFailureReportJson(
            kind = kind,
            gradleVersion = parameters.gradleVersion.orNull?.takeIf { it.isNotBlank() },
            javaVersion = parameters.javaVersion.orNull?.takeIf { it.isNotBlank() },
            taskOrderSeed = parameters.taskOrderSeed.orNull?.takeIf { it.isNotBlank() },
            rewindSeed = parameters.rewindSeed.orNull?.takeIf { it.isNotBlank() },
            executedTasks = executedTasks.toList(),
            failedTasks = failedTasks.toList(),
            failedTests = resolvedTests
        )

        out.parentFile?.mkdirs()
        out.writeText(json)
        System.err.println("[rewind-diagnose] Failure report: file://${out.absolutePath}")
    }

    private fun writeHermeticityReport(
        auditCache: Boolean,
        auditTaskOverlap: Boolean,
        auditConfigLeaks: Boolean
    ) {
        val out = parameters.hermeticityOutputFile.asFile.orNull ?: return
        val overlapJsonList = if (auditTaskOverlap) {
            parameters.staticOverlapFindingsJson.orNull.orEmpty()
        } else {
            emptyList()
        }
        val configLeakJsonList = if (auditConfigLeaks) {
            collectMergedConfigLeakJsonList()
        } else {
            emptyList()
        }
        val auditList = taskAuditRecords.toList()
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
            configLeakJsonObjects = configLeakJsonList
        )

        out.parentFile?.mkdirs()
        out.writeText(json)
        System.err.println("[rewind-diagnose] Hermeticity report: file://${out.absolutePath}")
    }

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
        val propertyKey = obj["propertyKey"] as? String
        val dependency = obj["dependency"] as? String
        when (kind) {
            "dynamic_dependency_version" -> "$kind|$projectPath|$dependency"
            "absolute_path_input_property" -> "$kind|$taskPath|$propertyKey"
            "up_to_date_disabled", "missing_task_outputs" -> "$kind|$taskPath"
            else -> "$kind|$projectPath|$taskPath|$propertyKey|$dependency"
        }
    }.getOrNull()

    private fun writeCacheExplainReports() {
        val fingerprintsFile = parameters.cacheFingerprintsFile.asFile.orNull ?: return
        val prevFile = parameters.cacheFingerprintsPrevFile.asFile.orNull
        val explainFile = parameters.cacheExplainOutputFile.asFile.orNull

        val previousText = if (fingerprintsFile.isFile) {
            runCatching { fingerprintsFile.readText() }.getOrNull()
        } else {
            null
        }
        val previousRecords = if (previousText != null) {
            runCatching { RewindCacheExplainAnalyzer.parseFingerprintsJson(previousText) }
                .getOrDefault(emptyMap())
        } else {
            emptyMap()
        }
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

        val mergedRecords = RewindCacheExplainAnalyzer.mergeFingerprints(previousRecords, currentRecords)
        val gradleVersion = parameters.gradleVersion.orNull?.takeIf { it.isNotBlank() }
        val javaVersion = parameters.javaVersion.orNull?.takeIf { it.isNotBlank() }

        fingerprintsFile.parentFile?.mkdirs()
        fingerprintsFile.writeText(
            RewindCacheExplainAnalyzer.formatFingerprintsJson(
                gradleVersion = gradleVersion,
                javaVersion = javaVersion,
                records = mergedRecords
            )
        )

        if (previousText != null && explainFile != null) {
            val cacheMisses = RewindCacheExplainAnalyzer.diffAgainstPrevious(previousRecords, currentRecords)
            val explainJson = RewindCacheExplainAnalyzer.formatCacheExplainJson(
                gradleVersion = gradleVersion,
                javaVersion = javaVersion,
                currentRecords = currentRecords,
                cacheMisses = cacheMisses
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

        internal fun formatFailureReportJson(
            kind: String,
            gradleVersion: String?,
            javaVersion: String?,
            taskOrderSeed: String?,
            rewindSeed: String?,
            executedTasks: List<String>,
            failedTasks: List<FailedTaskRecord>,
            failedTests: List<FailedTestRecord>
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
            sb.append("\n}\n")
            return sb.toString()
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
            configLeakJsonObjects: List<String> = emptyList()
        ): String {
            val executedCount = auditRecords.count { it.outcome == "EXECUTED" }
            val upToDateCount = auditRecords.count { it.outcome == "UP-TO-DATE" }
            val fromCacheCount = auditRecords.count { it.outcome == "FROM-CACHE" }
            val failedCount = auditRecords.count { it.outcome == "FAILED" }
            val skippedCount = auditRecords.size - executedCount - upToDateCount - fromCacheCount - failedCount

            val taskOverlapsCount = taskOverlapJsonObjects.size
            val cacheMissDiagnosticsCount = cacheMissTasks.size
            val configLeaksCount = configLeakJsonObjects.size
            val totalFindings = taskOverlapsCount + cacheMissDiagnosticsCount + configLeaksCount
            val status = when {
                failedCount > 0 -> "failed"
                totalFindings == 0 -> "clean"
                else -> "violations_found"
            }

            val sb = StringBuilder(1024)
            sb.append("{\n")
            sb.append("  \"schemaVersion\": \"rewind-hermeticity/v1\",\n")
            sb.append("  \"status\": ").append(jsonStringOrNull(status)).append(",\n")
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
            sb.append("    \"cachePoisoningRisks\": 0,\n")
            sb.append("    \"cacheMissDiagnostics\": ").append(cacheMissDiagnosticsCount).append(",\n")
            sb.append("    \"configLeaks\": ").append(configLeaksCount).append(",\n")
            sb.append("    \"nonReproducibleArtifacts\": 0,\n")
            sb.append("    \"orderDependentFailures\": 0\n")
            sb.append("  },\n")
            sb.append("  \"taskOverlaps\": ")
            appendRawJsonObjectsArray(sb, taskOverlapJsonObjects)
            sb.append(",\n")
            sb.append("  \"configLeaks\": ")
            appendRawJsonObjectsArray(sb, configLeakJsonObjects)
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
