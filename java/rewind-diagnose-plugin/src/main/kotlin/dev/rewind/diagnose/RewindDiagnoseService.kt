package dev.rewind.diagnose

import org.gradle.api.file.RegularFileProperty
import org.gradle.api.provider.Property
import org.gradle.api.services.BuildService
import org.gradle.api.services.BuildServiceParameters
import org.gradle.tooling.Failure
import org.gradle.tooling.events.FinishEvent
import org.gradle.tooling.events.OperationCompletionListener
import org.gradle.tooling.events.task.TaskFailureResult
import org.gradle.tooling.events.task.TaskFinishEvent
import java.io.File
import java.util.concurrent.ConcurrentLinkedQueue

/**
 * Zero-overhead BuildService that collects executed/failed tasks and failed tests,
 * emitting `build/reports/rewind/failure-report.json` only when a build fails.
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

    val executedTasks: ConcurrentLinkedQueue<String> = ConcurrentLinkedQueue()
    val failedTasks: ConcurrentLinkedQueue<FailedTaskRecord> = ConcurrentLinkedQueue()
    val failedTests: ConcurrentLinkedQueue<FailedTestRecord> = ConcurrentLinkedQueue()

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

        private fun appendStringArray(sb: StringBuilder, items: List<String>, indent: String) {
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
