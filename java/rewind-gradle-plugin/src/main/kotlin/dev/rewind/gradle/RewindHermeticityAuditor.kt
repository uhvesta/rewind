package dev.rewind.gradle

import org.gradle.api.GradleException
import org.gradle.api.Project
import org.gradle.api.Task
import org.gradle.api.artifacts.ExternalModuleDependency
import org.gradle.api.execution.TaskExecutionGraph
import org.gradle.api.file.DirectoryProperty
import org.gradle.api.file.RegularFileProperty
import org.gradle.api.internal.TaskInternal
import org.gradle.api.internal.TaskOutputsInternal
import org.gradle.api.provider.ListProperty
import org.gradle.api.provider.MapProperty
import org.gradle.api.provider.Property
import org.gradle.api.services.BuildService
import org.gradle.api.services.BuildServiceParameters
import org.gradle.api.tasks.Delete
import org.gradle.api.tasks.TaskState
import org.gradle.api.tasks.compile.AbstractCompile
import org.gradle.api.tasks.diagnostics.AbstractReportTask
import org.gradle.api.tasks.testing.Test
import org.gradle.api.tasks.wrapper.Wrapper
import org.gradle.tooling.events.FinishEvent
import org.gradle.tooling.events.OperationCompletionListener
import org.gradle.tooling.events.task.TaskExecutionResult
import org.gradle.tooling.events.task.TaskFailureResult
import org.gradle.tooling.events.task.TaskFinishEvent
import org.gradle.tooling.events.task.TaskSkippedResult
import org.gradle.tooling.events.task.TaskSuccessResult
import java.io.File
import java.nio.file.FileVisitResult
import java.nio.file.Files
import java.nio.file.Path
import java.nio.file.SimpleFileVisitor
import java.nio.file.StandardCopyOption
import java.nio.file.attribute.BasicFileAttributes
import java.util.Collections
import java.util.concurrent.ConcurrentHashMap

/**
 * Minimal dependency-free JSON serializer and recursive-descent parser for Rewind audit reports.
 */
internal object RewindJson {
    fun parse(text: String): Any? {
        val parser = Parser(text)
        val value = parser.parseValue()
        parser.skipWhitespace()
        if (!parser.isAtEnd()) {
            throw IllegalArgumentException("Unexpected trailing JSON content at index ${parser.pos}")
        }
        return value
    }

    @Suppress("UNCHECKED_CAST")
    fun asObject(value: Any?): Map<String, Any?> =
        (value as? Map<String, Any?>).orEmpty()

    @Suppress("UNCHECKED_CAST")
    fun asArray(value: Any?): List<Any?> =
        (value as? List<Any?>).orEmpty()

    fun asString(value: Any?): String? = value as? String

    fun asBoolean(value: Any?, default: Boolean = false): Boolean =
        (value as? Boolean) ?: default

    fun asLong(value: Any?, default: Long = 0L): Long = when (value) {
        is Long -> value
        is Int -> value.toLong()
        is Double -> value.toLong()
        is Number -> value.toLong()
        else -> default
    }

    fun asInt(value: Any?, default: Int = 0): Int = asLong(value, default.toLong()).toInt()

    fun asStringList(value: Any?): List<String> =
        asArray(value).mapNotNull { it as? String }

    fun asStringMap(value: Any?): Map<String, String> {
        val out = LinkedHashMap<String, String>()
        for ((k, v) in asObject(value)) {
            if (v is String) {
                out[k] = v
            } else if (v != null) {
                out[k] = v.toString()
            }
        }
        return out
    }

    fun write(value: Any?, indentSpaces: Int = 2): String {
        val sb = StringBuilder()
        appendValue(sb, value, 0, indentSpaces)
        sb.append('\n')
        return sb.toString()
    }

    fun quote(value: String): String {
        val sb = StringBuilder(value.length + 2)
        sb.append('"')
        for (ch in value) {
            when (ch) {
                '\\' -> sb.append("\\\\")
                '"' -> sb.append("\\\"")
                '\b' -> sb.append("\\b")
                '\u000C' -> sb.append("\\f")
                '\n' -> sb.append("\\n")
                '\r' -> sb.append("\\r")
                '\t' -> sb.append("\\t")
                else -> {
                    if (ch.code < 0x20) {
                        sb.append("\\u%04x".format(ch.code))
                    } else {
                        sb.append(ch)
                    }
                }
            }
        }
        sb.append('"')
        return sb.toString()
    }

    private fun appendValue(sb: StringBuilder, value: Any?, depth: Int, indentSpaces: Int) {
        when (value) {
            null -> sb.append("null")
            is Boolean -> sb.append(value)
            is Number -> sb.append(value)
            is String -> sb.append(quote(value))
            is Map<*, *> -> {
                if (value.isEmpty()) {
                    sb.append("{}")
                    return
                }
                sb.append("{\n")
                val entries = value.entries.toList()
                val childPad = " ".repeat((depth + 1) * indentSpaces)
                val closePad = " ".repeat(depth * indentSpaces)
                entries.forEachIndexed { idx, (k, v) ->
                    sb.append(childPad).append(quote(k.toString())).append(": ")
                    appendValue(sb, v, depth + 1, indentSpaces)
                    if (idx + 1 < entries.size) sb.append(',')
                    sb.append('\n')
                }
                sb.append(closePad).append('}')
            }
            is Iterable<*> -> {
                val items = value.toList()
                if (items.isEmpty()) {
                    sb.append("[]")
                    return
                }
                sb.append("[\n")
                val childPad = " ".repeat((depth + 1) * indentSpaces)
                val closePad = " ".repeat(depth * indentSpaces)
                items.forEachIndexed { idx, item ->
                    sb.append(childPad)
                    appendValue(sb, item, depth + 1, indentSpaces)
                    if (idx + 1 < items.size) sb.append(',')
                    sb.append('\n')
                }
                sb.append(closePad).append(']')
            }
            is Array<*> -> appendValue(sb, value.toList(), depth, indentSpaces)
            else -> sb.append(quote(value.toString()))
        }
    }

    private class Parser(private val text: String) {
        var pos: Int = 0

        fun isAtEnd(): Boolean = pos >= text.length

        fun skipWhitespace() {
            while (pos < text.length && text[pos] in charArrayOf(' ', '\t', '\r', '\n')) {
                pos++
            }
        }

        fun parseValue(): Any? {
            skipWhitespace()
            if (isAtEnd()) throw IllegalArgumentException("Unexpected end of JSON at index $pos")
            return when (val c = text[pos]) {
                '{' -> parseObject()
                '[' -> parseArray()
                '"' -> parseString()
                't' -> parseLiteral("true", true)
                'f' -> parseLiteral("false", false)
                'n' -> parseLiteral("null", null)
                '-', in '0'..'9' -> parseNumber()
                else -> throw IllegalArgumentException("Unexpected character '$c' at index $pos")
            }
        }

        private fun parseObject(): Map<String, Any?> {
            expect('{')
            val map = LinkedHashMap<String, Any?>()
            skipWhitespace()
            if (peek('}')) {
                pos++
                return map
            }
            while (true) {
                skipWhitespace()
                val key = parseString()
                skipWhitespace()
                expect(':')
                val value = parseValue()
                map[key] = value
                skipWhitespace()
                if (peek(',')) {
                    pos++
                } else if (peek('}')) {
                    pos++
                    return map
                } else {
                    throw IllegalArgumentException("Expected ',' or '}' at index $pos")
                }
            }
        }

        private fun parseArray(): List<Any?> {
            expect('[')
            val list = ArrayList<Any?>()
            skipWhitespace()
            if (peek(']')) {
                pos++
                return list
            }
            while (true) {
                val value = parseValue()
                list.add(value)
                skipWhitespace()
                if (peek(',')) {
                    pos++
                } else if (peek(']')) {
                    pos++
                    return list
                } else {
                    throw IllegalArgumentException("Expected ',' or ']' at index $pos")
                }
            }
        }

        private fun parseString(): String {
            expect('"')
            val sb = StringBuilder()
            while (pos < text.length) {
                val ch = text[pos++]
                when (ch) {
                    '"' -> return sb.toString()
                    '\\' -> {
                        if (isAtEnd()) throw IllegalArgumentException("Unterminated escape at index $pos")
                        when (val esc = text[pos++]) {
                            '"' -> sb.append('"')
                            '\\' -> sb.append('\\')
                            '/' -> sb.append('/')
                            'b' -> sb.append('\b')
                            'f' -> sb.append('\u000C')
                            'n' -> sb.append('\n')
                            'r' -> sb.append('\r')
                            't' -> sb.append('\t')
                            'u' -> {
                                if (pos + 4 > text.length) {
                                    throw IllegalArgumentException("Incomplete unicode escape at index $pos")
                                }
                                val hex = text.substring(pos, pos + 4)
                                pos += 4
                                sb.append(hex.toInt(16).toChar())
                            }
                            else -> throw IllegalArgumentException("Invalid escape '\\$esc' at index ${pos - 1}")
                        }
                    }
                    else -> sb.append(ch)
                }
            }
            throw IllegalArgumentException("Unterminated string literal")
        }

        private fun parseLiteral(expected: String, result: Any?): Any? {
            if (!text.startsWith(expected, pos)) {
                throw IllegalArgumentException("Expected '$expected' at index $pos")
            }
            pos += expected.length
            return result
        }

        private fun parseNumber(): Number {
            val start = pos
            if (peek('-')) pos++
            while (pos < text.length && text[pos] in '0'..'9') pos++
            var isFloat = false
            if (peek('.')) {
                isFloat = true
                pos++
                while (pos < text.length && text[pos] in '0'..'9') pos++
            }
            if (pos < text.length && (text[pos] == 'e' || text[pos] == 'E')) {
                isFloat = true
                pos++
                if (pos < text.length && (text[pos] == '+' || text[pos] == '-')) pos++
                while (pos < text.length && text[pos] in '0'..'9') pos++
            }
            val raw = text.substring(start, pos)
            return if (isFloat) {
                raw.toDouble()
            } else {
                raw.toLongOrNull() ?: raw.toDouble()
            }
        }

        private fun peek(c: Char): Boolean = pos < text.length && text[pos] == c

        private fun expect(c: Char) {
            if (pos >= text.length || text[pos] != c) {
                val found = if (pos < text.length) "'${text[pos]}'" else "EOF"
                throw IllegalArgumentException("Expected '$c' but found $found at index $pos")
            }
            pos++
        }
    }
}

/**
 * Core hermeticity analyzers, serialized workspace I/O tracer, and `rewind-hermeticity/v1` report builders.
 */
internal object RewindHermeticityAuditor {
    const val SCHEMA_VERSION = "rewind-hermeticity/v1"
    private const val MAX_SHA256_BYTES = 512L * 1024L

    internal data class TaskOverlapFinding(
        val kind: String,
        val taskA: String,
        val taskB: String,
        val pathA: String,
        val pathB: String,
        val overlappingPath: String,
        val severity: String,
        val detail: String,
        val remediation: String
    )

    internal data class UndeclaredOutputFinding(
        val kind: String,
        val taskPath: String,
        val writerTaskPath: String?,
        val filePath: String,
        val changeType: String,
        val detail: String,
        val remediation: String
    )

    internal data class CachePoisoningRisk(
        val kind: String,
        val taskPath: String,
        val otherTaskPath: String?,
        val detail: String,
        val affectedPaths: List<String>,
        val remediation: String
    )

    internal data class CacheTaskOutcome(
        val taskPath: String,
        val outcome: String,
        val isIncremental: Boolean,
        val executionReasons: List<String>,
        val detail: String = "",
        val remediation: String = ""
    )

    internal data class CacheAuditSummary(
        val executed: Boolean,
        val totalTasks: Int,
        val upToDateCount: Int,
        val fromCacheCount: Int,
        val skippedCount: Int,
        val executedCount: Int,
        val notUpToDateOnRerun: List<CacheTaskOutcome>
    )

    internal data class OrderRunRecord(
        val seed: Long,
        val passed: Boolean,
        val exitCode: Int,
        val errorSummary: String?
    )

    internal data class OrderDependentSummary(
        val passedSeeds: List<Long>,
        val failedSeeds: List<Long>,
        val flaky: Boolean,
        val conflictingTaskPairs: List<RewindCheckBuildTask.ConflictingTaskPair>,
        val runs: List<OrderRunRecord>
    )

    internal data class TaskIoManifestEntry(
        val taskPath: String,
        val didWork: Boolean,
        val skipped: Boolean,
        val isTestTask: Boolean,
        val hasActions: Boolean,
        val inputProperties: Map<String, String>,
        val inputFiles: Map<String, String>,
        val outputFiles: Map<String, String>
    )

    internal data class FileStamp(
        val size: Long,
        val lastModifiedMillis: Long,
        val contentSha256: String?
    )

    internal data class AbsolutePathLeak(
        val propertyKey: String,
        val matchedKind: String,
        val value: String
    )

    internal data class ConfigLeakFinding(
        val kind: String,
        val severity: String,
        val projectPath: String,
        val taskPath: String? = null,
        val configurationName: String? = null,
        val propertyKey: String? = null,
        val dependency: String? = null,
        val matchedKind: String? = null,
        val detail: String,
        val remediation: String
    )

    internal fun pathsOverlap(p1: Path, p2: Path): Boolean {
        val n1 = p1.normalize()
        val n2 = p2.normalize()
        return n1 == n2 || n2.startsWith(n1) || n1.startsWith(n2)
    }

    internal fun overlappingPath(p1: Path, p2: Path): Path {
        val n1 = p1.normalize()
        val n2 = p2.normalize()
        return when {
            n1 == n2 -> n1
            n2.startsWith(n1) -> n2
            else -> n1
        }
    }

    internal fun displayPath(path: Path, rootPath: Path): String {
        val norm = path.normalize()
        val normRoot = rootPath.normalize()
        return if (norm.startsWith(normRoot)) {
            val rel = normRoot.relativize(norm).toString().replace(File.separatorChar, '/')
            if (rel.isEmpty()) "." else rel
        } else {
            norm.toString().replace(File.separatorChar, '/')
        }
    }

    internal fun analyzeTaskGraphOverlaps(
        tasks: List<Task>,
        rootDir: File,
        observedInputs: Map<String, Set<Path>> = emptyMap(),
        observedOutputs: Map<String, Set<Path>> = emptyMap()
    ): List<TaskOverlapFinding> {
        val activeTasks = tasks.filter { it.actions.isNotEmpty() }.sortedBy { it.path }
        if (activeTasks.isEmpty()) return emptyList()

        val rootPath = rootDir.canonicalFile.toPath().normalize()
        val byPath = activeTasks.associateBy { it.path }

        // Collect hard ordering edges ONLY (never shouldRunAfter!)
        val predecessors = LinkedHashMap<String, MutableSet<String>>(activeTasks.size)
        for (t in activeTasks) {
            predecessors[t.path] = linkedSetOf()
        }
        for (t in tasks) {
            val preds = predecessors[t.path] ?: continue
            val deps = runCatching { t.taskDependencies.getDependencies(t) }.getOrDefault(emptySet())
            val inputDeps = runCatching { t.inputs.files.buildDependencies.getDependencies(t) }.getOrDefault(emptySet())
            val compileDeps = when (t) {
                is AbstractCompile -> runCatching { t.classpath.buildDependencies.getDependencies(t) }.getOrDefault(emptySet())
                is Test -> runCatching { t.classpath.buildDependencies.getDependencies(t) }.getOrDefault(emptySet())
                else -> emptySet()
            }
            val mra = runCatching { t.mustRunAfter.getDependencies(t) }.getOrDefault(emptySet())
            for (d in deps + inputDeps + compileDeps + mra) {
                if (d.path != t.path && d.path in byPath) {
                    preds.add(d.path)
                }
            }
        }
        // Also propagate transitive ordering through zero-action lifecycle tasks
        val allByPath = tasks.associateBy { it.path }
        val fullPreds = LinkedHashMap<String, MutableSet<String>>(tasks.size)
        for (t in tasks) {
            fullPreds[t.path] = linkedSetOf()
        }
        for (t in tasks) {
            val preds = fullPreds.getValue(t.path)
            val deps = runCatching { t.taskDependencies.getDependencies(t) }.getOrDefault(emptySet())
            val inputDeps = runCatching { t.inputs.files.buildDependencies.getDependencies(t) }.getOrDefault(emptySet())
            val compileDeps = when (t) {
                is AbstractCompile -> runCatching { t.classpath.buildDependencies.getDependencies(t) }.getOrDefault(emptySet())
                is Test -> runCatching { t.classpath.buildDependencies.getDependencies(t) }.getOrDefault(emptySet())
                else -> emptySet()
            }
            val mra = runCatching { t.mustRunAfter.getDependencies(t) }.getOrDefault(emptySet())
            for (d in deps + inputDeps + compileDeps + mra) {
                if (d.path != t.path && d.path in allByPath) {
                    preds.add(d.path)
                }
            }
        }
        for (t in tasks) {
            val finals = runCatching { t.finalizedBy.getDependencies(t) }.getOrDefault(emptySet())
            for (f in finals) {
                if (f.path != t.path && f.path in allByPath && !reachesNode(fullPreds, t.path, f.path)) {
                    fullPreds.getValue(f.path).add(t.path)
                }
            }
        }

        // Precompute ancestors(node): set of tasks that MUST run before `node`
        val ancestors = HashMap<String, Set<String>>(allByPath.size)
        for (t in activeTasks) {
            ancestors[t.path] = collectAncestors(fullPreds, t.path)
        }

        fun mustRunBefore(earlier: String, later: String): Boolean {
            return earlier in ancestors[later].orEmpty()
        }

        // Collect normalized input/output paths per active task
        val taskInputs = LinkedHashMap<String, List<Path>>(activeTasks.size)
        val taskOutputs = LinkedHashMap<String, List<Path>>(activeTasks.size)
        for (t in activeTasks) {
            val inSet = LinkedHashSet<Path>()
            runCatching { t.inputs.files.files }.getOrDefault(emptySet()).forEach { f ->
                inSet.add(f.canonicalFile.toPath().normalize())
            }
            observedInputs[t.path].orEmpty().forEach { inSet.add(it.normalize()) }
            taskInputs[t.path] = inSet.toList()

            val outSet = LinkedHashSet<Path>()
            runCatching { t.outputs.files.files }.getOrDefault(emptySet()).forEach { f ->
                outSet.add(f.canonicalFile.toPath().normalize())
            }
            observedOutputs[t.path].orEmpty().forEach { outSet.add(it.normalize()) }
            taskOutputs[t.path] = outSet.toList()
        }

        val findings = mutableListOf<TaskOverlapFinding>()
        val seenKeys = HashSet<String>()

        fun addFinding(finding: TaskOverlapFinding) {
            val key = "${finding.kind}|${finding.taskA}|${finding.taskB}"
            if (seenKeys.add(key)) {
                findings.add(finding)
            }
        }

        // 1. Self read/write overlap
        for (t in activeTasks) {
            val ins = taskInputs.getValue(t.path)
            val outs = taskOutputs.getValue(t.path)
            for (inP in ins) {
                for (outP in outs) {
                    if (pathsOverlap(inP, outP)) {
                        val ov = displayPath(overlappingPath(inP, outP), rootPath)
                        val dIn = displayPath(inP, rootPath)
                        val dOut = displayPath(outP, rootPath)
                        addFinding(
                            TaskOverlapFinding(
                                kind = "self_read_write_overlap",
                                taskA = t.path,
                                taskB = t.path,
                                pathA = dIn,
                                pathB = dOut,
                                overlappingPath = ov,
                                severity = "error",
                                detail = "Task '${t.path}' declares overlapping input ('$dIn') and output ('$dOut') at '$ov'.",
                                remediation = "Separate input and output directories/files for '${t.path}' so the task does not mutate its own declared inputs."
                            )
                        )
                    }
                }
            }
        }

        // 2. Write-write overlap between distinct tasks
        for (i in activeTasks.indices) {
            val tA = activeTasks[i]
            val outsA = taskOutputs.getValue(tA.path)
            if (outsA.isEmpty()) continue
            for (j in (i + 1) until activeTasks.size) {
                val tB = activeTasks[j]
                val outsB = taskOutputs.getValue(tB.path)
                if (outsB.isEmpty()) continue
                for (oA in outsA) {
                    for (oB in outsB) {
                        if (pathsOverlap(oA, oB)) {
                            val ov = displayPath(overlappingPath(oA, oB), rootPath)
                            val dA = displayPath(oA, rootPath)
                            val dB = displayPath(oB, rootPath)
                            addFinding(
                                TaskOverlapFinding(
                                    kind = "write_write_overlap",
                                    taskA = tA.path,
                                    taskB = tB.path,
                                    pathA = dA,
                                    pathB = dB,
                                    overlappingPath = ov,
                                    severity = "error",
                                    detail = "Tasks '${tA.path}' ('$dA') and '${tB.path}' ('$dB') declare overlapping outputs at '$ov'.",
                                    remediation = "Assign distinct output directories/files to '${tA.path}' and '${tB.path}' (e.g. separate subdirectories under build/)."
                                )
                            )
                        }
                    }
                }
            }
        }

        // 3. Read-write unordered & read-before-write overlaps between distinct tasks
        for (reader in activeTasks) {
            val ins = taskInputs.getValue(reader.path)
            if (ins.isEmpty()) continue
            for (writer in activeTasks) {
                if (reader.path == writer.path) continue
                val outs = taskOutputs.getValue(writer.path)
                if (outs.isEmpty()) continue

                if (mustRunBefore(writer.path, reader.path)) {
                    // Valid producer -> consumer hard dependency
                    continue
                }

                for (inP in ins) {
                    for (outP in outs) {
                        if (pathsOverlap(inP, outP)) {
                            val ov = displayPath(overlappingPath(inP, outP), rootPath)
                            val dIn = displayPath(inP, rootPath)
                            val dOut = displayPath(outP, rootPath)
                            if (mustRunBefore(reader.path, writer.path)) {
                                addFinding(
                                    TaskOverlapFinding(
                                        kind = "read_before_write_overlap",
                                        taskA = reader.path,
                                        taskB = writer.path,
                                        pathA = dIn,
                                        pathB = dOut,
                                        overlappingPath = ov,
                                        severity = "error",
                                        detail = "Task '${reader.path}' reads '$dIn' which is produced by '${writer.path}' ('$dOut'), " +
                                            "but task ordering requires '${reader.path}' to run BEFORE '${writer.path}'.",
                                        remediation = "Fix inverted task dependency: '${reader.path}' should depend on or run after '${writer.path}' (or stop reading '$ov')."
                                    )
                                )
                            } else {
                                addFinding(
                                    TaskOverlapFinding(
                                        kind = "read_write_unordered_overlap",
                                        taskA = reader.path,
                                        taskB = writer.path,
                                        pathA = dIn,
                                        pathB = dOut,
                                        overlappingPath = ov,
                                        severity = "error",
                                        detail = "Task '${reader.path}' reads '$dIn' overlapping output '$dOut' of '${writer.path}' without a hard ordering edge (dependsOn/mustRunAfter).",
                                        remediation = "Declare a task dependency or `mustRunAfter` edge so '${reader.path}' runs after '${writer.path}', or wire via a TaskProvider output."
                                    )
                                )
                            }
                        }
                    }
                }
            }
        }

        return findings
    }

    private fun reachesNode(
        predecessors: Map<String, Set<String>>,
        start: String,
        target: String
    ): Boolean {
        val visited = HashSet<String>()
        val stack = ArrayDeque<String>()
        stack.add(start)
        while (stack.isNotEmpty()) {
            val cur = stack.removeLast()
            if (!visited.add(cur)) continue
            for (p in predecessors[cur].orEmpty()) {
                if (p == target) return true
                stack.add(p)
            }
        }
        return false
    }

    private fun collectAncestors(
        predecessors: Map<String, Set<String>>,
        start: String
    ): Set<String> {
        val visited = HashSet<String>()
        val stack = ArrayDeque<String>()
        for (p in predecessors[start].orEmpty()) {
            stack.add(p)
        }
        while (stack.isNotEmpty()) {
            val cur = stack.removeLast()
            if (visited.add(cur)) {
                for (p in predecessors[cur].orEmpty()) {
                    stack.add(p)
                }
            }
        }
        return visited
    }

    internal class WorkspaceIoTracer(
        private val rootDir: File,
        projectDirs: List<File>
    ) {
        private val rootPath: Path = rootDir.canonicalFile.toPath().normalize()
        private val scanRoots: List<Path> = deduplicateRoots(projectDirs + rootDir)

        private var currentSnapshot: MutableMap<Path, FileStamp>? = null
        private val fileWriters = LinkedHashMap<Path, String>()
        private val undeclaredWriters = LinkedHashMap<Path, String>()
        private val preexistingForeignByTask = LinkedHashMap<String, List<Pair<Path, String>>>()

        val undeclaredFindings = mutableListOf<UndeclaredOutputFinding>()
        val cachePoisoningRisks = mutableListOf<CachePoisoningRisk>()
        private val seenUndeclaredKeys = HashSet<String>()
        private val seenPoisonKeys = HashSet<String>()

        fun initializeBaselineIfNeeded() {
            if (currentSnapshot == null) {
                currentSnapshot = scanWorkspace()
            }
        }

        fun beforeTask(task: Task) {
            if (task.actions.isEmpty()) return
            initializeBaselineIfNeeded()

            val declaredFiles = expandDeclaredFiles(runCatching { task.outputs.files.files }.getOrDefault(emptySet()))
            val foreign = mutableListOf<Pair<Path, String>>()
            for (p in declaredFiles) {
                val writer = fileWriters[p]
                if (writer != null && writer != task.path) {
                    foreign.add(p to writer)
                }
            }
            if (foreign.isNotEmpty()) {
                preexistingForeignByTask[task.path] = foreign
            } else {
                preexistingForeignByTask.remove(task.path)
            }
        }

        fun afterTask(task: Task) {
            if (task.actions.isEmpty()) return
            val baseline = currentSnapshot ?: scanWorkspace()

            // Detect reading a file previously written as an undeclared output by another task
            val declaredInFiles = runCatching { task.inputs.files.files }.getOrDefault(emptySet())
            for (inFile in declaredInFiles) {
                val inPath = inFile.canonicalFile.toPath().normalize()
                for ((writtenPath, writer) in undeclaredWriters) {
                    if (writer != task.path && (writtenPath == inPath || writtenPath.startsWith(inPath))) {
                        val disp = displayPath(writtenPath, rootPath)
                        val key = "read_after_undeclared_write|${task.path}|$writer|$disp"
                        if (seenUndeclaredKeys.add(key)) {
                            undeclaredFindings.add(
                                UndeclaredOutputFinding(
                                    kind = "read_after_undeclared_write",
                                    taskPath = task.path,
                                    writerTaskPath = writer,
                                    filePath = disp,
                                    changeType = "read",
                                    detail = "Task '${task.path}' reads '$disp', which was written outside declared outputs by '$writer'.",
                                    remediation = "Declare '$disp' as an explicit @OutputFile/@OutputDirectory of '$writer' and wire it to '${task.path}' via a task dependency."
                                )
                            )
                        }
                    }
                }
            }

            if (!task.state.didWork || task.state.skipped) {
                preexistingForeignByTask.remove(task.path)
                return
            }

            val postSnapshot = scanWorkspace()
            val declaredOutputRoots = runCatching { task.outputs.files.files }
                .getOrDefault(emptySet())
                .map { it.canonicalFile.toPath().normalize() }
            val tempDirPath = runCatching { task.temporaryDir.canonicalFile.toPath().normalize() }.getOrNull()

            // Check preexisting foreign outputs that STILL exist inside task's outputs after task finished
            val foreignList = preexistingForeignByTask.remove(task.path).orEmpty()
            for ((foreignPath, foreignWriter) in foreignList) {
                if (Files.isRegularFile(foreignPath)) {
                    val stillInOutputs = declaredOutputRoots.any { outRoot ->
                        foreignPath == outRoot || foreignPath.startsWith(outRoot)
                    }
                    if (stillInOutputs) {
                        val disp = displayPath(foreignPath, rootPath)
                        val key = "preexisting_foreign_output|${task.path}|$foreignWriter|$disp"
                        if (seenPoisonKeys.add(key)) {
                            cachePoisoningRisks.add(
                                CachePoisoningRisk(
                                    kind = "preexisting_foreign_output",
                                    taskPath = task.path,
                                    otherTaskPath = foreignWriter,
                                    detail = "File '$disp' written by '$foreignWriter' remained inside '${task.path}' declared outputs after '${task.path}' completed.",
                                    affectedPaths = listOf(disp),
                                    remediation = "Use `Sync` or clean '${task.path}' output directory before execution, or separate output directories from '$foreignWriter'."
                                )
                            )
                        }
                    }
                }
            }

            for ((p, postStamp) in postSnapshot) {
                val preStamp = baseline[p]
                if (preStamp == null || preStamp != postStamp) {
                    val coveredByOutputs = declaredOutputRoots.any { outRoot ->
                        p == outRoot || p.startsWith(outRoot)
                    }
                    val inTempDir = tempDirPath != null && (p == tempDirPath || p.startsWith(tempDirPath))
                    if (!coveredByOutputs && !inTempDir) {
                        val disp = displayPath(p, rootPath)
                        val changeType = if (preStamp == null) "created" else "modified"
                        val key = "undeclared_output|${task.path}|$disp"
                        if (seenUndeclaredKeys.add(key)) {
                            undeclaredFindings.add(
                                UndeclaredOutputFinding(
                                    kind = "undeclared_output",
                                    taskPath = task.path,
                                    writerTaskPath = task.path,
                                    filePath = disp,
                                    changeType = changeType,
                                    detail = "Task '${task.path}' $changeType undeclared file '$disp' outside its declared @OutputFiles/@OutputDirectory.",
                                    remediation = "Register '$disp' as an explicit output of '${task.path}' (or move scratch files under `temporaryDir`)."
                                )
                            )
                        }
                        undeclaredWriters[p] = task.path
                        fileWriters[p] = task.path
                    } else if (coveredByOutputs) {
                        fileWriters[p] = task.path
                    }
                }
            }

            currentSnapshot = postSnapshot
        }

        private fun expandDeclaredFiles(roots: Set<File>): List<Path> {
            val files = mutableListOf<Path>()
            for (f in roots) {
                if (!f.exists()) continue
                val norm = f.canonicalFile.toPath().normalize()
                if (Files.isRegularFile(norm)) {
                    files.add(norm)
                } else if (Files.isDirectory(norm)) {
                    Files.walkFileTree(norm, object : SimpleFileVisitor<Path>() {
                        override fun preVisitDirectory(dir: Path, attrs: BasicFileAttributes): FileVisitResult {
                            return if (shouldPruneDir(dir)) FileVisitResult.SKIP_SUBTREE else FileVisitResult.CONTINUE
                        }

                        override fun visitFile(file: Path, attrs: BasicFileAttributes): FileVisitResult {
                            if (attrs.isRegularFile) {
                                files.add(file.normalize())
                            }
                            return FileVisitResult.CONTINUE
                        }
                    })
                }
            }
            return files
        }

        private fun scanWorkspace(): MutableMap<Path, FileStamp> {
            val result = LinkedHashMap<Path, FileStamp>()
            for (root in scanRoots) {
                if (!Files.isDirectory(root)) continue
                Files.walkFileTree(root, object : SimpleFileVisitor<Path>() {
                    override fun preVisitDirectory(dir: Path, attrs: BasicFileAttributes): FileVisitResult {
                        return if (shouldPruneDir(dir)) FileVisitResult.SKIP_SUBTREE else FileVisitResult.CONTINUE
                    }

                    override fun visitFile(file: Path, attrs: BasicFileAttributes): FileVisitResult {
                        if (!attrs.isRegularFile) return FileVisitResult.CONTINUE
                        val norm = file.normalize()
                        val size = attrs.size()
                        val mtime = attrs.lastModifiedTime().toMillis()
                        val needHash = size <= MAX_SHA256_BYTES || isUnderBuildDir(norm)
                        val hash = if (needHash) {
                            runCatching { RewindArtifactAuditor.sha256(norm.toFile()) }.getOrNull()
                        } else {
                            null
                        }
                        result[norm] = FileStamp(size, mtime, hash)
                        return FileVisitResult.CONTINUE
                    }
                })
            }
            return result
        }

        private fun shouldPruneDir(dir: Path): Boolean {
            val name = dir.fileName?.toString() ?: return false
            if (name == ".git" || name == ".gradle" || name == "node_modules" ||
                name == ".rewind" || name == ".rewind-rt"
            ) {
                return true
            }
            val parentName = dir.parent?.fileName?.toString()
            if ((name == "tmp" || name == "kotlin") && parentName == "build") {
                return true
            }
            if (name == "rewind" && parentName == "reports" &&
                dir.parent?.parent?.fileName?.toString() == "build"
            ) {
                return true
            }
            return false
        }

        private fun isUnderBuildDir(path: Path): Boolean {
            for (i in 0 until path.nameCount) {
                if (path.getName(i).toString() == "build") return true
            }
            return false
        }

        private fun deduplicateRoots(dirs: List<File>): List<Path> {
            val sorted = dirs.map { it.canonicalFile.toPath().normalize() }
                .distinct()
                .sortedBy { it.nameCount }
            val kept = mutableListOf<Path>()
            for (candidate in sorted) {
                if (kept.none { existing -> candidate.startsWith(existing) }) {
                    kept.add(candidate)
                }
            }
            return kept
        }
    }

    internal fun serializeTaskOverlaps(findings: List<TaskOverlapFinding>): List<Map<String, Any?>> =
        findings.map { f ->
            linkedMapOf(
                "kind" to f.kind,
                "taskA" to f.taskA,
                "taskB" to f.taskB,
                "pathA" to f.pathA,
                "pathB" to f.pathB,
                "overlappingPath" to f.overlappingPath,
                "severity" to f.severity,
                "detail" to f.detail,
                "remediation" to f.remediation
            )
        }

    internal fun deserializeTaskOverlaps(rawList: List<Any?>): List<TaskOverlapFinding> =
        rawList.mapNotNull { item ->
            val obj = item as? Map<*, *> ?: return@mapNotNull null
            TaskOverlapFinding(
                kind = RewindJson.asString(obj["kind"]) ?: return@mapNotNull null,
                taskA = RewindJson.asString(obj["taskA"]) ?: return@mapNotNull null,
                taskB = RewindJson.asString(obj["taskB"]) ?: return@mapNotNull null,
                pathA = RewindJson.asString(obj["pathA"]).orEmpty(),
                pathB = RewindJson.asString(obj["pathB"]).orEmpty(),
                overlappingPath = RewindJson.asString(obj["overlappingPath"]).orEmpty(),
                severity = RewindJson.asString(obj["severity"]) ?: "error",
                detail = RewindJson.asString(obj["detail"]).orEmpty(),
                remediation = RewindJson.asString(obj["remediation"]).orEmpty()
            )
        }

    internal fun serializeUndeclaredOutputs(findings: List<UndeclaredOutputFinding>): List<Map<String, Any?>> =
        findings.map { f ->
            linkedMapOf(
                "kind" to f.kind,
                "taskPath" to f.taskPath,
                "writerTaskPath" to f.writerTaskPath,
                "filePath" to f.filePath,
                "changeType" to f.changeType,
                "detail" to f.detail,
                "remediation" to f.remediation
            )
        }

    internal fun deserializeUndeclaredOutputs(rawList: List<Any?>): List<UndeclaredOutputFinding> =
        rawList.mapNotNull { item ->
            val obj = item as? Map<*, *> ?: return@mapNotNull null
            UndeclaredOutputFinding(
                kind = RewindJson.asString(obj["kind"]) ?: return@mapNotNull null,
                taskPath = RewindJson.asString(obj["taskPath"]) ?: return@mapNotNull null,
                writerTaskPath = RewindJson.asString(obj["writerTaskPath"]),
                filePath = RewindJson.asString(obj["filePath"]).orEmpty(),
                changeType = RewindJson.asString(obj["changeType"]).orEmpty(),
                detail = RewindJson.asString(obj["detail"]).orEmpty(),
                remediation = RewindJson.asString(obj["remediation"]).orEmpty()
            )
        }

    internal fun serializeCachePoisoningRisks(risks: List<CachePoisoningRisk>): List<Map<String, Any?>> =
        risks.map { r ->
            linkedMapOf(
                "kind" to r.kind,
                "taskPath" to r.taskPath,
                "otherTaskPath" to r.otherTaskPath,
                "detail" to r.detail,
                "affectedPaths" to r.affectedPaths,
                "remediation" to r.remediation
            )
        }

    internal fun deserializeCachePoisoningRisks(rawList: List<Any?>): List<CachePoisoningRisk> =
        rawList.mapNotNull { item ->
            val obj = item as? Map<*, *> ?: return@mapNotNull null
            CachePoisoningRisk(
                kind = RewindJson.asString(obj["kind"]) ?: return@mapNotNull null,
                taskPath = RewindJson.asString(obj["taskPath"]) ?: return@mapNotNull null,
                otherTaskPath = RewindJson.asString(obj["otherTaskPath"]),
                detail = RewindJson.asString(obj["detail"]).orEmpty(),
                affectedPaths = RewindJson.asStringList(obj["affectedPaths"]),
                remediation = RewindJson.asString(obj["remediation"]).orEmpty()
            )
        }

    internal fun serializeTaskManifest(entries: List<TaskIoManifestEntry>): List<Map<String, Any?>> =
        entries.map { e ->
            linkedMapOf(
                "taskPath" to e.taskPath,
                "didWork" to e.didWork,
                "skipped" to e.skipped,
                "isTestTask" to e.isTestTask,
                "hasActions" to e.hasActions,
                "inputProperties" to e.inputProperties,
                "inputFiles" to e.inputFiles,
                "outputFiles" to e.outputFiles
            )
        }

    internal fun deserializeTaskManifest(rawList: List<Any?>): List<TaskIoManifestEntry> =
        rawList.mapNotNull { item ->
            val obj = item as? Map<*, *> ?: return@mapNotNull null
            TaskIoManifestEntry(
                taskPath = RewindJson.asString(obj["taskPath"]) ?: return@mapNotNull null,
                didWork = RewindJson.asBoolean(obj["didWork"]),
                skipped = RewindJson.asBoolean(obj["skipped"]),
                isTestTask = RewindJson.asBoolean(obj["isTestTask"]),
                hasActions = RewindJson.asBoolean(obj["hasActions"], default = true),
                inputProperties = RewindJson.asStringMap(obj["inputProperties"]),
                inputFiles = RewindJson.asStringMap(obj["inputFiles"]),
                outputFiles = RewindJson.asStringMap(obj["outputFiles"])
            )
        }

    internal fun serializeArtifactReports(
        reports: List<RewindArtifactAuditor.NonReproducibleArtifactReport>
    ): List<Map<String, Any?>> =
        reports.map { r ->
            linkedMapOf(
                "artifactPath" to r.artifactPath,
                "taskPath" to r.taskPath,
                "kind" to r.kind,
                "baselineLabel" to r.baselineLabel,
                "comparedLabel" to r.comparedLabel,
                "baselineSha256" to r.baselineSha256,
                "comparedSha256" to r.comparedSha256,
                "baselineSize" to r.baselineSize,
                "comparedSize" to r.comparedSize,
                "summaryKinds" to r.summaryKinds,
                "entryDiffs" to r.entryDiffs.map { d ->
                    linkedMapOf(
                        "kind" to d.kind,
                        "entryName" to d.entryName,
                        "occurrenceIndex" to d.occurrenceIndex,
                        "detail" to d.detail,
                        "baselineSha256" to d.baselineSha256,
                        "comparedSha256" to d.comparedSha256,
                        "baselineSize" to d.baselineSize,
                        "comparedSize" to d.comparedSize,
                        "baselineTimeMillis" to d.baselineTimeMillis,
                        "comparedTimeMillis" to d.comparedTimeMillis,
                        "baselineIndex" to d.baselineIndex,
                        "comparedIndex" to d.comparedIndex
                    )
                },
                "remediation" to r.remediation
            )
        }

    internal fun serializeConfigLeaks(findings: List<ConfigLeakFinding>): List<Map<String, Any?>> =
        findings.map { f ->
            linkedMapOf(
                "kind" to f.kind,
                "severity" to f.severity,
                "projectPath" to f.projectPath,
                "taskPath" to f.taskPath,
                "configurationName" to f.configurationName,
                "propertyKey" to f.propertyKey,
                "dependency" to f.dependency,
                "matchedKind" to f.matchedKind,
                "detail" to f.detail,
                "remediation" to f.remediation
            )
        }

    internal fun deserializeConfigLeaks(rawList: List<Any?>): List<ConfigLeakFinding> =
        rawList.mapNotNull { item ->
            val obj = item as? Map<*, *> ?: return@mapNotNull null
            ConfigLeakFinding(
                kind = RewindJson.asString(obj["kind"]) ?: return@mapNotNull null,
                severity = RewindJson.asString(obj["severity"]) ?: "error",
                projectPath = RewindJson.asString(obj["projectPath"]).orEmpty(),
                taskPath = RewindJson.asString(obj["taskPath"]),
                configurationName = RewindJson.asString(obj["configurationName"]),
                propertyKey = RewindJson.asString(obj["propertyKey"]),
                dependency = RewindJson.asString(obj["dependency"]),
                matchedKind = RewindJson.asString(obj["matchedKind"]),
                detail = RewindJson.asString(obj["detail"]).orEmpty(),
                remediation = RewindJson.asString(obj["remediation"]).orEmpty()
            )
        }

    internal fun buildHermeticityReportJson(
        mode: String,
        buildTasks: List<String>,
        seeds: Int,
        baseSeed: Long,
        taskOverlaps: List<TaskOverlapFinding>,
        undeclaredOutputs: List<UndeclaredOutputFinding>,
        cachePoisoningRisks: List<CachePoisoningRisk>,
        cacheAudit: CacheAuditSummary,
        nonReproducibleArtifacts: List<RewindArtifactAuditor.NonReproducibleArtifactReport>,
        orderDependentFailures: OrderDependentSummary,
        configLeaks: List<ConfigLeakFinding> = emptyList()
    ): String {
        val failureCount = if (orderDependentFailures.failedSeeds.isNotEmpty()) {
            maxOf(1, orderDependentFailures.conflictingTaskPairs.size)
        } else {
            0
        }
        val totalFindings = taskOverlaps.size +
            undeclaredOutputs.size +
            cachePoisoningRisks.size +
            cacheAudit.notUpToDateOnRerun.size +
            nonReproducibleArtifacts.size +
            failureCount +
            configLeaks.size

        val status = if (totalFindings == 0) "clean" else "violations_found"

        val rootObj = linkedMapOf<String, Any?>(
            "schemaVersion" to SCHEMA_VERSION,
            "mode" to mode,
            "status" to status,
            "buildTasks" to buildTasks,
            "seeds" to seeds,
            "baseSeed" to baseSeed,
            "totalFindings" to totalFindings,
            "summary" to linkedMapOf(
                "taskOverlaps" to taskOverlaps.size,
                "undeclaredOutputs" to undeclaredOutputs.size,
                "cachePoisoningRisks" to cachePoisoningRisks.size,
                "notUpToDateOnRerun" to cacheAudit.notUpToDateOnRerun.size,
                "nonReproducibleArtifacts" to nonReproducibleArtifacts.size,
                "orderDependentFailures" to failureCount,
                "configLeaks" to configLeaks.size
            ),
            "taskOverlaps" to serializeTaskOverlaps(taskOverlaps),
            "undeclaredOutputs" to serializeUndeclaredOutputs(undeclaredOutputs),
            "cachePoisoningRisks" to serializeCachePoisoningRisks(cachePoisoningRisks),
            "configLeaks" to serializeConfigLeaks(configLeaks),
            "cacheAudit" to linkedMapOf(
                "executed" to cacheAudit.executed,
                "totalTasks" to cacheAudit.totalTasks,
                "upToDateCount" to cacheAudit.upToDateCount,
                "fromCacheCount" to cacheAudit.fromCacheCount,
                "skippedCount" to cacheAudit.skippedCount,
                "executedCount" to cacheAudit.executedCount,
                "notUpToDateOnRerun" to cacheAudit.notUpToDateOnRerun.map { t ->
                    linkedMapOf(
                        "taskPath" to t.taskPath,
                        "outcome" to t.outcome,
                        "isIncremental" to t.isIncremental,
                        "executionReasons" to t.executionReasons,
                        "detail" to t.detail,
                        "remediation" to t.remediation
                    )
                }
            ),
            "nonReproducibleArtifacts" to serializeArtifactReports(nonReproducibleArtifacts),
            "orderDependentFailures" to linkedMapOf(
                "passedSeeds" to orderDependentFailures.passedSeeds,
                "failedSeeds" to orderDependentFailures.failedSeeds,
                "flaky" to orderDependentFailures.flaky,
                "conflictingTaskPairs" to orderDependentFailures.conflictingTaskPairs.map { p ->
                    linkedMapOf(
                        "earlierInPass" to p.earlierInPass,
                        "laterInPass" to p.laterInPass,
                        "passingCount" to p.passingCount,
                        "failingCount" to p.failingCount
                    )
                },
                "runs" to orderDependentFailures.runs.map { r ->
                    linkedMapOf(
                        "seed" to r.seed,
                        "passed" to r.passed,
                        "exitCode" to r.exitCode,
                        "errorSummary" to r.errorSummary
                    )
                }
            )
        )
        return RewindJson.write(rootObj)
    }

    internal fun emptyCacheAudit(): CacheAuditSummary = CacheAuditSummary(
        executed = false,
        totalTasks = 0,
        upToDateCount = 0,
        fromCacheCount = 0,
        skippedCount = 0,
        executedCount = 0,
        notUpToDateOnRerun = emptyList()
    )

    internal fun emptyOrderSummary(): OrderDependentSummary = OrderDependentSummary(
        passedSeeds = emptyList(),
        failedSeeds = emptyList(),
        flaky = false,
        conflictingTaskPairs = emptyList(),
        runs = emptyList()
    )

    internal fun collectTaskManifestEntry(
        task: Task,
        state: TaskState,
        rootDir: File,
        includeTestReports: Boolean
    ): TaskIoManifestEntry {
        val rootPath = rootDir.canonicalFile.toPath().normalize()
        val inputProps = LinkedHashMap<String, String>()
        runCatching {
            val rawProps = task.inputs.properties
            for (key in rawProps.keys.sorted()) {
                inputProps[key] = stringifyPropertyValue(rawProps[key], rootPath)
            }
        }

        val inputFiles = LinkedHashMap<String, String>()
        runCatching {
            val files = expandRegularFiles(task.inputs.files.files)
            for (file in files.sortedBy { it.canonicalFile.toPath().normalize().toString() }) {
                val p = file.canonicalFile.toPath().normalize()
                if (p.startsWith(rootPath)) {
                    val rel = displayPath(p, rootPath)
                    inputFiles[rel] = runCatching { RewindArtifactAuditor.sha256(p.toFile()) }.getOrElse { "unreadable" }
                } else {
                    val key = p.toString().replace(File.separatorChar, '/')
                    inputFiles[key] = if (Files.isRegularFile(p)) {
                        "${file.length()}:${file.lastModified()}"
                    } else {
                        "missing"
                    }
                }
            }
        }

        val tempDirPath = runCatching { task.temporaryDir.canonicalFile.toPath().normalize() }.getOrNull()
        val outputFiles = LinkedHashMap<String, String>()
        runCatching {
            val files = expandRegularFiles(task.outputs.files.files)
            for (file in files.sortedBy { it.canonicalFile.toPath().normalize().toString() }) {
                val p = file.canonicalFile.toPath().normalize()
                if (tempDirPath != null && (p == tempDirPath || p.startsWith(tempDirPath))) continue
                if (p.startsWith(rootPath)) {
                    val rel = displayPath(p, rootPath)
                    if (!RewindArtifactAuditor.isExcludedArtifactPath(rel, includeTestReports)) {
                        outputFiles[rel] = runCatching { RewindArtifactAuditor.sha256(p.toFile()) }.getOrElse { "unreadable" }
                    }
                }
            }
        }

        return TaskIoManifestEntry(
            taskPath = task.path,
            didWork = state.didWork,
            skipped = state.skipped,
            isTestTask = task is Test,
            hasActions = task.actions.isNotEmpty(),
            inputProperties = inputProps,
            inputFiles = inputFiles,
            outputFiles = outputFiles
        )
    }

    internal fun expandRegularFiles(roots: Set<File>): List<File> {
        val out = LinkedHashSet<File>()
        for (f in roots) {
            if (!f.exists()) continue
            if (f.isFile) {
                out.add(f)
            } else if (f.isDirectory) {
                f.walkTopDown().filter { it.isFile }.forEach { out.add(it) }
            }
        }
        return out.toList()
    }

    private val QUALIFIED_IDENTITY_REGEX = Regex("([A-Za-z0-9_$.]+\\.[A-Za-z0-9_$.]+)@[0-9a-fA-F]{4,}(?=\\b|$)")
    private val STANDALONE_TMP_REGEX = Regex("(^|[^A-Za-z0-9_./-])/tmp(/|$)")
    private val BUILTIN_NO_OUTPUT_TASK_NAMES = setOf(
        "clean", "help", "tasks", "projects", "properties", "dependencies", "dependencyInsight",
        "buildEnvironment", "components", "dependentComponents", "model", "outgoingVariants",
        "resolvableConfigurations", "init", "wrapper", "prepareKotlinBuildScriptModel",
        "kotlinDslAccessorsReport", "checkKotlinGradlePluginConfigurationErrors",
        "javaToolchains", "updateDaemonJvm"
    )
    private val EXCLUDED_NO_OUTPUT_GROUPS = setOf("help", "build setup", "IDE")
    private val STANDARD_JVM_LEAK_EXEMPT_TASKS = setOf(
        "compileJava", "compileTestJava", "processResources", "processTestResources", "jar", "test"
    )

    private fun normalizeIdentityHashes(raw: String): String =
        QUALIFIED_IDENTITY_REGEX.replace(raw, "$1@<id>")

    internal fun stringifyPropertyValue(
        value: Any?,
        rootPath: Path?,
        filterTestInternalArgs: Boolean = false,
        depth: Int = 0
    ): String {
        if (depth > 8) return "..."
        if (value is org.gradle.api.provider.Provider<*>) {
            val resolved = runCatching { value.orNull }.getOrNull()
            return if (resolved == null) {
                "provider:absent"
            } else {
                stringifyPropertyValue(resolved, rootPath, filterTestInternalArgs, depth + 1)
            }
        }
        return when (value) {
            null -> "null"
            is String -> {
                if (filterTestInternalArgs && isRewindInternalTestArg(value)) {
                    ""
                } else {
                    normalizeIdentityHashes(value)
                }
            }
            is Number, is Boolean, is Char, is Enum<*> -> value.toString()
            is File -> {
                if (rootPath != null) {
                    displayPath(value.canonicalFile.toPath().normalize(), rootPath)
                } else {
                    value.absolutePath.replace(File.separatorChar, '/')
                }
            }
            is Path -> {
                if (rootPath != null) {
                    displayPath(value.normalize(), rootPath)
                } else {
                    value.toString().replace(File.separatorChar, '/')
                }
            }
            is ByteArray -> "bytes(${value.size}):" + value.joinToString("") { "%02x".format(it.toInt() and 0xFF) }
            is Array<*> -> value.asSequence()
                .filterNot { filterTestInternalArgs && it is String && isRewindInternalTestArg(it) }
                .joinToString(",", prefix = "[", postfix = "]") {
                    stringifyPropertyValue(it, rootPath, filterTestInternalArgs, depth + 1)
                }
            is Iterable<*> -> value.asSequence()
                .filterNot { filterTestInternalArgs && it is String && isRewindInternalTestArg(it) }
                .joinToString(",", prefix = "[", postfix = "]") {
                    stringifyPropertyValue(it, rootPath, filterTestInternalArgs, depth + 1)
                }
            is Map<*, *> -> value.entries
                .asSequence()
                .filterNot { (k, v) ->
                    filterTestInternalArgs &&
                        (k?.toString() == "rewind.storeDir" || (v is String && isRewindInternalTestArg(v)))
                }
                .sortedBy { it.key.toString() }
                .joinToString(",", prefix = "{", postfix = "}") { (k, v) ->
                    "$k=${stringifyPropertyValue(v, rootPath, filterTestInternalArgs, depth + 1)}"
                }
            else -> {
                val overridesToString = runCatching {
                    value.javaClass.getMethod("toString").declaringClass != Any::class.java
                }.getOrDefault(false)
                if (!overridesToString) {
                    "object:${value.javaClass.name}"
                } else {
                    normalizeIdentityHashes(value.toString())
                }
            }
        }
    }

    private fun isRewindInternalTestArg(value: String): Boolean {
        val trimmed = value.trim()
        return trimmed.startsWith("-javaagent:") || trimmed.startsWith("-Drewind.storeDir=")
    }

    internal fun collectTaskInputPropertiesPreservingPaths(task: Task): Map<String, String> {
        val inputProps = LinkedHashMap<String, String>()
        runCatching {
            val rawProps = task.inputs.properties
            for (key in rawProps.keys.sorted()) {
                inputProps[key] = stringifyPropertyValue(
                    value = rawProps[key],
                    rootPath = null,
                    filterTestInternalArgs = false
                )
            }
        }
        return inputProps
    }

    internal fun collectDynamicDependencyLeaks(project: Project): List<ConfigLeakFinding> {
        val findings = mutableListOf<ConfigLeakFinding>()
        val seen = HashSet<String>()
        for (cfg in project.configurations.toList()) {
            if (!cfg.isCanBeResolved) continue
            val deps = runCatching {
                cfg.allDependencies.withType(ExternalModuleDependency::class.java).toList()
            }.getOrDefault(emptyList())
            for (dep in deps) {
                val candidates = listOfNotNull(
                    dep.version,
                    runCatching { dep.versionConstraint.strictVersion }.getOrNull(),
                    runCatching { dep.versionConstraint.requiredVersion }.getOrNull(),
                    runCatching { dep.versionConstraint.preferredVersion }.getOrNull()
                )
                var matchedVersion: String? = null
                var matchedKind: String? = null
                for (cand in candidates) {
                    val kind = matchDynamicVersionKind(cand)
                    if (kind != null) {
                        matchedVersion = cand.trim()
                        matchedKind = kind
                        break
                    }
                }
                if (matchedVersion == null || matchedKind == null) continue
                val group = dep.group.orEmpty()
                val name = dep.name
                val dedupKey = "${project.path}|$group|$name|$matchedVersion"
                if (!seen.add(dedupKey)) continue
                val coord = if (group.isNotEmpty()) "$group:$name:$matchedVersion" else "$name:$matchedVersion"
                findings.add(
                    ConfigLeakFinding(
                        kind = "dynamic_dependency_version",
                        severity = "error",
                        projectPath = project.path,
                        taskPath = null,
                        configurationName = cfg.name,
                        propertyKey = null,
                        dependency = coord,
                        matchedKind = matchedKind,
                        detail = "Configuration '${cfg.name}' in project '${project.path}' declares non-hermetic dependency '$coord' ($matchedKind).",
                        remediation = "Pin '$coord' to an exact immutable version or use Gradle dependency locking instead of '$matchedVersion'."
                    )
                )
            }
        }
        return findings
    }

    private fun matchDynamicVersionKind(raw: String?): String? {
        val v = raw?.trim()?.takeIf { it.isNotEmpty() } ?: return null
        return when {
            v == "+" || v.endsWith("+") -> "dynamic_plus"
            v.equals("latest.release", ignoreCase = true) ||
                v.equals("latest.integration", ignoreCase = true) -> "dynamic_latest"
            v.endsWith("-SNAPSHOT", ignoreCase = true) -> "snapshot"
            else -> null
        }
    }

    internal fun detectAbsolutePathLeaks(
        task: Task,
        projectDir: File,
        rootDir: File
    ): List<AbsolutePathLeak> {
        if (task.name.startsWith("rewind")) return emptyList()
        val isTest = task is Test
        val leaks = mutableListOf<AbsolutePathLeak>()
        runCatching {
            val rawProps = task.inputs.properties
            for (key in rawProps.keys.sorted()) {
                if (shouldSkipStandardTaskPropertyForLeakCheck(task.name, key)) continue
                val strVal = stringifyPropertyValue(
                    value = rawProps[key],
                    rootPath = null,
                    filterTestInternalArgs = isTest
                )
                val matched = matchAbsolutePathLeakKind(strVal, projectDir, rootDir)
                if (matched != null) {
                    val preview = if (strVal.length > 240) strVal.take(240) + "..." else strVal
                    leaks.add(
                        AbsolutePathLeak(
                            propertyKey = key,
                            matchedKind = matched,
                            value = preview
                        )
                    )
                }
            }
        }
        return leaks
    }

    private fun shouldSkipStandardTaskPropertyForLeakCheck(taskName: String, propKey: String): Boolean {
        if (taskName !in STANDARD_JVM_LEAK_EXEMPT_TASKS) return false
        return propKey.startsWith("options.sourcepath") ||
            propKey.startsWith("options.generatedSourceOutputDirectory") ||
            propKey == "sourceCompatibility" ||
            propKey == "targetCompatibility"
    }

    internal fun matchAbsolutePathLeakKind(rawValue: String, projectDir: File, rootDir: File): String? {
        if (rawValue.isEmpty()) return null
        val norm = rawValue.replace('\\', '/')
        if (pathCandidates(projectDir).any { it.length >= 2 && containsPathToken(norm, it) } ||
            pathCandidates(rootDir).any { it.length >= 2 && containsPathToken(norm, it) }
        ) {
            return "project_dir"
        }
        val homeRaw = System.getProperty("user.home")?.trim()?.takeIf { it.isNotEmpty() }
        if (homeRaw != null) {
            if (pathCandidates(File(homeRaw)).any { it.length >= 5 && containsPathToken(norm, it) }) {
                return "user_home"
            }
        }
        val tmpRaw = System.getProperty("java.io.tmpdir")?.trim()?.takeIf { it.isNotEmpty() }
        if (tmpRaw != null) {
            if (pathCandidates(File(tmpRaw)).any { it.length >= 2 && containsPathToken(norm, it) }) {
                return "tmp_dir"
            }
        }
        if (STANDALONE_TMP_REGEX.containsMatchIn(norm)) {
            return "tmp_dir"
        }
        return null
    }

    private fun pathCandidates(dir: File): List<String> {
        val out = LinkedHashSet<String>()
        val raw = dir.absolutePath.replace('\\', '/').trimEnd('/')
        if (raw.isNotEmpty()) out.add(raw)
        runCatching { dir.canonicalFile.absolutePath.replace('\\', '/').trimEnd('/') }
            .getOrNull()
            ?.takeIf { it.isNotEmpty() }
            ?.let { out.add(it) }
        return out.toList()
    }

    private fun containsPathToken(haystack: String, needle: String): Boolean {
        var idx = haystack.indexOf(needle)
        while (idx >= 0) {
            val beforeOk = idx == 0 || !isPathIdentifierChar(haystack[idx - 1])
            val end = idx + needle.length
            val afterOk = end == haystack.length || haystack[end] == '/' || !isPathIdentifierChar(haystack[end])
            if (beforeOk && afterOk) return true
            idx = haystack.indexOf(needle, idx + 1)
        }
        return false
    }

    private fun isPathIdentifierChar(ch: Char): Boolean {
        return ch.isLetterOrDigit() || ch == '_' || ch == '.' || ch == '-'
    }

    internal fun isUpToDateDisabled(task: Task): Boolean {
        if (task.actions.isEmpty() || task is Test || task.name.startsWith("rewind")) return false
        val outputsInternal = task.outputs as? TaskOutputsInternal ?: return false
        val taskInternal = task as? TaskInternal ?: return false
        val spec = outputsInternal.upToDateSpec
        return !spec.isEmpty && !runCatching { spec.isSatisfiedBy(taskInternal) }.getOrDefault(true)
    }

    @Suppress("DEPRECATION")
    internal fun isMissingTaskOutputs(task: Task): Boolean {
        if (task.actions.isEmpty()) return false
        if (task is Test || task is Delete || task is Wrapper || task is AbstractReportTask) return false
        if (task.name.startsWith("rewind") || task.name in BUILTIN_NO_OUTPUT_TASK_NAMES) return false
        if (task.group in EXCLUDED_NO_OUTPUT_GROUPS) return false
        return runCatching { task.outputs.files.isEmpty || !task.outputs.hasOutput }.getOrDefault(false)
    }

    internal fun collectTaskConfigLeaks(
        task: Task,
        projectPath: String,
        projectDir: File,
        rootDir: File
    ): List<ConfigLeakFinding> {
        if (task.name.startsWith("rewind")) return emptyList()
        val findings = mutableListOf<ConfigLeakFinding>()

        for (leak in detectAbsolutePathLeaks(task, projectDir, rootDir)) {
            findings.add(
                ConfigLeakFinding(
                    kind = "absolute_path_input_property",
                    severity = "error",
                    projectPath = projectPath,
                    taskPath = task.path,
                    configurationName = null,
                    propertyKey = leak.propertyKey,
                    dependency = null,
                    matchedKind = leak.matchedKind,
                    detail = "Task '${task.path}' input property '${leak.propertyKey}' contains an absolute ${leak.matchedKind} path ('${leak.value}').",
                    remediation = "Replace absolute paths in @Input property '${leak.propertyKey}' with relative paths or @InputFile/@InputDirectory with @PathSensitive(PathSensitivity.RELATIVE)."
                )
            )
        }

        if (isUpToDateDisabled(task)) {
            findings.add(
                ConfigLeakFinding(
                    kind = "up_to_date_disabled",
                    severity = "error",
                    projectPath = projectPath,
                    taskPath = task.path,
                    configurationName = null,
                    propertyKey = null,
                    dependency = null,
                    matchedKind = "upToDateWhen",
                    detail = "Task '${task.path}' disables incremental/up-to-date checks via `upToDateWhen { false }`.",
                    remediation = "Remove `outputs.upToDateWhen { false }` from '${task.path}' and declare deterministic inputs and outputs instead."
                )
            )
        }

        if (isMissingTaskOutputs(task)) {
            findings.add(
                ConfigLeakFinding(
                    kind = "missing_task_outputs",
                    severity = "warning",
                    projectPath = projectPath,
                    taskPath = task.path,
                    configurationName = null,
                    propertyKey = null,
                    dependency = null,
                    matchedKind = "missing_outputs",
                    detail = "Task '${task.path}' defines actions without declaring any outputs.",
                    remediation = "Declare `@OutputFile`/`@OutputDirectory` or `outputs.file(...)`/`outputs.dir(...)` on '${task.path}' so Gradle can track up-to-date state and caching."
                )
            )
        }

        return findings
    }

    internal fun deduplicateConfigLeaks(findings: List<ConfigLeakFinding>): List<ConfigLeakFinding> {
        val seen = HashSet<String>()
        val result = mutableListOf<ConfigLeakFinding>()
        for (f in findings) {
            val key = when (f.kind) {
                "dynamic_dependency_version" -> "${f.kind}|${f.projectPath}|${f.dependency}"
                "absolute_path_input_property" -> "${f.kind}|${f.taskPath}|${f.propertyKey}"
                else -> "${f.kind}|${f.taskPath}"
            }
            if (seen.add(key)) {
                result.add(f)
            }
        }
        return result
    }
}

/**
 * Gradle BuildService handling child audit capture, cache outcome capture, and passive hermeticity auditing.
 */
abstract class RewindAuditService :
    BuildService<RewindAuditService.Params>,
    OperationCompletionListener,
    AutoCloseable {

    interface Params : BuildServiceParameters {
        val rootDir: DirectoryProperty
        val reportFile: RegularFileProperty
        val auditCaptureDir: Property<String>
        val auditCacheCaptureFile: Property<String>
        val compareDir: Property<String>
        val analyzeOverlaps: Property<Boolean>
        val traceIo: Property<Boolean>
        val auditCache: Property<Boolean>
        val auditOutputs: Property<Boolean>
        val auditConfigLeaks: Property<Boolean>
        val explainCache: Property<Boolean>
        val includeTestReports: Property<Boolean>
        val failOnViolation: Property<Boolean>
        val passiveMode: Property<Boolean>
        val configurationCacheRequested: Property<Boolean>
        val maxWorkerCount: Property<Int>
        val requestedTasks: ListProperty<String>
        val configTimeLeaksJson: ListProperty<String>
        val projectDirsByPath: MapProperty<String, String>
        val cacheFingerprintsFile: RegularFileProperty
        val cachePrevFingerprintsFile: RegularFileProperty
        val cacheExplainFile: RegularFileProperty
    }

    private val graphTasks = Collections.synchronizedList(mutableListOf<Task>())
    private val testTaskPaths = ConcurrentHashMap<String, Boolean>()
    private val observedInputs = ConcurrentHashMap<String, MutableSet<Path>>()
    private val observedOutputs = ConcurrentHashMap<String, MutableSet<Path>>()
    private val manifestEntries = Collections.synchronizedList(mutableListOf<RewindHermeticityAuditor.TaskIoManifestEntry>())
    private val cacheOutcomes = Collections.synchronizedList(mutableListOf<RewindHermeticityAuditor.CacheTaskOutcome>())
    private val capturedOutputFiles = ConcurrentHashMap<String, Pair<File, String>>() // relPath -> (file, taskPath)
    private val executionConfigLeaks = Collections.synchronizedList(mutableListOf<RewindHermeticityAuditor.ConfigLeakFinding>())
    private val taskFingerprints = ConcurrentHashMap<String, RewindCacheExplainSupport.TaskFingerprint>()

    @Volatile
    private var ioTracer: RewindHermeticityAuditor.WorkspaceIoTracer? = null

    fun attachToTaskGraph(taskGraph: TaskExecutionGraph, projectDirs: List<File>) {
        if (parameters.configurationCacheRequested.getOrElse(false)) {
            return
        }
        val canTraceIo = parameters.traceIo.getOrElse(false) &&
            parameters.maxWorkerCount.getOrElse(1) == 1
        if (canTraceIo) {
            ioTracer = RewindHermeticityAuditor.WorkspaceIoTracer(
                rootDir = parameters.rootDir.get().asFile,
                projectDirs = projectDirs
            )
        }

        taskGraph.whenReady {
            graphTasks.clear()
            graphTasks.addAll(allTasks)
            for (t in allTasks) {
                testTaskPaths[t.path] = (t is Test)
            }
            ioTracer?.initializeBaselineIfNeeded()
        }

        @Suppress("DEPRECATION")
        taskGraph.addTaskExecutionListener(object : org.gradle.api.execution.TaskExecutionListener {
            override fun beforeExecute(task: Task) {
                testTaskPaths[task.path] = (task is Test)
                recordObservedIo(task)
                captureExplainFingerprintIfEnabled(task, overwrite = true)
                ioTracer?.beforeTask(task)
            }

            override fun afterExecute(task: Task, state: TaskState) {
                testTaskPaths[task.path] = (task is Test)
                recordObservedIo(task)
                captureExplainFingerprintIfEnabled(task, overwrite = false)
                ioTracer?.afterTask(task)
                onTaskAfterExecute(task, state)
                collectTaskConfigLeaksIfEnabled(task)
            }
        })
    }

    private fun projectPathOf(taskPath: String): String {
        val idx = taskPath.lastIndexOf(':')
        return if (idx <= 0) ":" else taskPath.substring(0, idx)
    }

    private fun projectDirOf(taskPath: String, rootDir: File): File {
        val projPath = projectPathOf(taskPath)
        val mapped = parameters.projectDirsByPath.orNull?.get(projPath)
        return if (!mapped.isNullOrBlank()) File(mapped) else rootDir
    }

    private fun captureExplainFingerprintIfEnabled(task: Task, overwrite: Boolean) {
        if (!parameters.explainCache.getOrElse(false)) return
        if (task.actions.isEmpty() || task.name == "rewindExplainCache") return
        val rootDir = parameters.rootDir.get().asFile
        val projDir = projectDirOf(task.path, rootDir)
        if (overwrite) {
            taskFingerprints[task.path] = RewindCacheExplainSupport.captureTaskFingerprint(task, projDir, rootDir)
        } else {
            taskFingerprints.computeIfAbsent(task.path) {
                RewindCacheExplainSupport.captureTaskFingerprint(task, projDir, rootDir)
            }
        }
    }

    private fun collectTaskConfigLeaksIfEnabled(task: Task) {
        if (!parameters.auditConfigLeaks.getOrElse(false)) return
        val rootDir = parameters.rootDir.get().asFile
        val projPath = projectPathOf(task.path)
        val projDir = projectDirOf(task.path, rootDir)
        val leaks = RewindHermeticityAuditor.collectTaskConfigLeaks(task, projPath, projDir, rootDir)
        if (leaks.isNotEmpty()) {
            executionConfigLeaks.addAll(leaks)
        }
    }

    private fun recordObservedIo(task: Task) {
        val inSet = observedInputs.computeIfAbsent(task.path) { Collections.synchronizedSet(LinkedHashSet()) }
        runCatching { task.inputs.files.files }.getOrDefault(emptySet()).forEach { f ->
            inSet.add(f.canonicalFile.toPath().normalize())
        }
        val outSet = observedOutputs.computeIfAbsent(task.path) { Collections.synchronizedSet(LinkedHashSet()) }
        runCatching { task.outputs.files.files }.getOrDefault(emptySet()).forEach { f ->
            outSet.add(f.canonicalFile.toPath().normalize())
        }
    }

    private fun onTaskAfterExecute(task: Task, state: TaskState) {
        val captureDirPath = parameters.auditCaptureDir.orNull?.takeIf { it.isNotBlank() }
        val passiveOutputs = parameters.passiveMode.getOrElse(false) &&
            (parameters.auditOutputs.getOrElse(false) || !parameters.compareDir.orNull.isNullOrBlank())
        if (captureDirPath == null && !passiveOutputs) return

        val rootDir = parameters.rootDir.get().asFile
        val rootPath = rootDir.canonicalFile.toPath().normalize()
        val includeTestReports = parameters.includeTestReports.getOrElse(false)

        val entry = RewindHermeticityAuditor.collectTaskManifestEntry(
            task = task,
            state = state,
            rootDir = rootDir,
            includeTestReports = includeTestReports
        )
        manifestEntries.add(entry)

        for (relPath in entry.outputFiles.keys) {
            val file = rootPath.resolve(relPath).toFile()
            if (file.isFile) {
                capturedOutputFiles[relPath] = file to task.path
                if (captureDirPath != null) {
                    val dest = File(File(captureDirPath, "outputs"), relPath)
                    dest.parentFile.mkdirs()
                    Files.copy(file.toPath(), dest.toPath(), StandardCopyOption.REPLACE_EXISTING)
                }
            }
        }
    }

    override fun onFinish(event: FinishEvent) {
        if (event !is TaskFinishEvent) return
        val cacheCapturePath = parameters.auditCacheCaptureFile.orNull?.takeIf { it.isNotBlank() }
        val passiveCache = parameters.passiveMode.getOrElse(false) && parameters.auditCache.getOrElse(false)
        val explainCache = parameters.explainCache.getOrElse(false)
        val auditConfigLeaks = parameters.auditConfigLeaks.getOrElse(false)
        if (cacheCapturePath == null && !passiveCache && !explainCache && !auditConfigLeaks) return

        val result = event.result
        val outcome = when (result) {
            is TaskSuccessResult -> when {
                result.isFromCache -> "FROM-CACHE"
                result.isUpToDate -> "UP-TO-DATE"
                else -> "EXECUTED"
            }
            is TaskSkippedResult -> "SKIPPED"
            is TaskFailureResult -> "FAILED"
            else -> "UNKNOWN"
        }
        val isIncremental = (result as? TaskExecutionResult)?.isIncremental ?: false
        val reasons = (result as? TaskExecutionResult)?.executionReasons?.toList().orEmpty()
        val taskPath = event.descriptor.taskPath

        if (cacheCapturePath != null || passiveCache || explainCache) {
            cacheOutcomes.add(
                RewindHermeticityAuditor.CacheTaskOutcome(
                    taskPath = taskPath,
                    outcome = outcome,
                    isIncremental = isIncremental,
                    executionReasons = reasons
                )
            )
        }

        if (auditConfigLeaks && reasons.any { it.contains("upToDateWhen is false", ignoreCase = true) }) {
            val taskName = taskPath.substringAfterLast(':')
            val isKnownTest = testTaskPaths[taskPath]
                ?: (taskName == "test" || taskName == "jvmTest")
            if (!isKnownTest && !taskName.startsWith("rewind")) {
                executionConfigLeaks.add(
                    RewindHermeticityAuditor.ConfigLeakFinding(
                        kind = "up_to_date_disabled",
                        severity = "error",
                        projectPath = projectPathOf(taskPath),
                        taskPath = taskPath,
                        configurationName = null,
                        propertyKey = null,
                        dependency = null,
                        matchedKind = "upToDateWhen",
                        detail = "Task '$taskPath' disables incremental/up-to-date checks via `upToDateWhen { false }`.",
                        remediation = "Remove `outputs.upToDateWhen { false }` from '$taskPath' and declare deterministic inputs and outputs instead."
                    )
                )
            }
        }
    }

    override fun close() {
        val rootDir = parameters.rootDir.get().asFile
        val captureDirPath = parameters.auditCaptureDir.orNull?.takeIf { it.isNotBlank() }
        val cacheCapturePath = parameters.auditCacheCaptureFile.orNull?.takeIf { it.isNotBlank() }

        if (cacheCapturePath != null) {
            writeCacheCaptureFile(File(cacheCapturePath))
            return
        }

        val overlaps = if (parameters.analyzeOverlaps.getOrElse(false) &&
            !parameters.configurationCacheRequested.getOrElse(false)
        ) {
            val tasksSnapshot = synchronized(graphTasks) { graphTasks.toList() }
            val inMap = observedInputs.mapValues { (_, v) -> synchronized(v) { v.toSet() } }
            val outMap = observedOutputs.mapValues { (_, v) -> synchronized(v) { v.toSet() } }
            RewindHermeticityAuditor.analyzeTaskGraphOverlaps(
                tasks = tasksSnapshot,
                rootDir = rootDir,
                observedInputs = inMap,
                observedOutputs = outMap
            )
        } else {
            emptyList()
        }

        val tracer = ioTracer
        val undeclaredOutputs = tracer?.undeclaredFindings?.toList().orEmpty()
        val tracerPoisonRisks = tracer?.cachePoisoningRisks?.toList().orEmpty()

        if (captureDirPath != null) {
            val captureDir = File(captureDirPath)
            captureDir.mkdirs()

            val manifestSnapshot = synchronized(manifestEntries) { manifestEntries.toList() }
            File(captureDir, "task-io-manifest.json").writeText(
                RewindJson.write(
                    linkedMapOf(
                        "tasks" to RewindHermeticityAuditor.serializeTaskManifest(manifestSnapshot)
                    )
                )
            )

            if (parameters.analyzeOverlaps.getOrElse(false)) {
                File(captureDir, "task-overlaps.json").writeText(
                    RewindJson.write(
                        linkedMapOf(
                            "taskOverlaps" to RewindHermeticityAuditor.serializeTaskOverlaps(overlaps)
                        )
                    )
                )
            }

            if (tracer != null) {
                File(captureDir, "io-trace.json").writeText(
                    RewindJson.write(
                        linkedMapOf(
                            "undeclaredOutputs" to RewindHermeticityAuditor.serializeUndeclaredOutputs(undeclaredOutputs),
                            "cachePoisoningRisks" to RewindHermeticityAuditor.serializeCachePoisoningRisks(tracerPoisonRisks)
                        )
                    )
                )
            }
            return
        }

        if (parameters.explainCache.getOrElse(false)) {
            emitCacheExplain(rootDir)
        }

        if (parameters.passiveMode.getOrElse(false)) {
            emitPassiveReport(
                rootDir = rootDir,
                overlaps = overlaps,
                undeclaredOutputs = undeclaredOutputs,
                tracerPoisonRisks = tracerPoisonRisks
            )
        }
    }

    private fun emitCacheExplain(rootDir: File) {
        val outcomesSnapshot = synchronized(cacheOutcomes) { cacheOutcomes.toList() }
        val merged = RewindCacheExplainSupport.mergeOutcomes(taskFingerprints, outcomesSnapshot)
        val fingerprintsFile = parameters.cacheFingerprintsFile.asFile.get()
        val prevFingerprintsFile = parameters.cachePrevFingerprintsFile.asFile.get()
        val explainFile = parameters.cacheExplainFile.asFile.get()
        RewindCacheExplainSupport.writeFingerprintsAndExplain(
            rootDir = rootDir,
            requestedTasks = parameters.requestedTasks.getOrElse(emptyList()),
            tasks = merged,
            fingerprintsFile = fingerprintsFile,
            prevFingerprintsFile = prevFingerprintsFile,
            explainFile = explainFile
        )
    }

    private fun writeCacheCaptureFile(outFile: File) {
        outFile.parentFile.mkdirs()
        val outcomesSnapshot = synchronized(cacheOutcomes) { cacheOutcomes.toList() }
        val json = RewindJson.write(
            linkedMapOf(
                "tasks" to outcomesSnapshot.map { o ->
                    linkedMapOf(
                        "taskPath" to o.taskPath,
                        "outcome" to o.outcome,
                        "isIncremental" to o.isIncremental,
                        "executionReasons" to o.executionReasons
                    )
                }
            )
        )
        outFile.writeText(json)
    }

    private fun emitPassiveReport(
        rootDir: File,
        overlaps: List<RewindHermeticityAuditor.TaskOverlapFinding>,
        undeclaredOutputs: List<RewindHermeticityAuditor.UndeclaredOutputFinding>,
        tracerPoisonRisks: List<RewindHermeticityAuditor.CachePoisoningRisk>
    ) {
        val poisonRisks = mutableListOf<RewindHermeticityAuditor.CachePoisoningRisk>()
        poisonRisks.addAll(tracerPoisonRisks)
        for (ov in overlaps) {
            if (ov.kind == "write_write_overlap") {
                poisonRisks.add(
                    RewindHermeticityAuditor.CachePoisoningRisk(
                        kind = "write_write_overlap",
                        taskPath = ov.taskA,
                        otherTaskPath = ov.taskB,
                        detail = ov.detail,
                        affectedPaths = listOf(ov.overlappingPath),
                        remediation = ov.remediation
                    )
                )
            }
        }

        val manifestMap = synchronized(manifestEntries) {
            manifestEntries.associateBy { it.taskPath }
        }
        val cacheAudit = if (parameters.auditCache.getOrElse(false)) {
            val outcomesSnapshot = synchronized(cacheOutcomes) { cacheOutcomes.toList() }
            val notUpToDate = outcomesSnapshot.filter { o ->
                if (o.outcome != "EXECUTED") return@filter false
                val meta = manifestMap[o.taskPath]
                if (meta != null && (!meta.hasActions || meta.isTestTask)) return@filter false
                val coldHistory = o.executionReasons.any { it.contains("No history is available", ignoreCase = true) }
                !coldHistory || o.executionReasons.any { it.contains("upToDateWhen", ignoreCase = true) }
            }.map { o ->
                o.copy(
                    detail = "Task '${o.taskPath}' executed instead of being UP-TO-DATE/FROM-CACHE (${o.executionReasons.joinToString("; ").ifEmpty { "executed" }}).",
                    remediation = "Ensure '${o.taskPath}' declares stable inputs/outputs and does not force `upToDateWhen { false }`."
                )
            }
            RewindHermeticityAuditor.CacheAuditSummary(
                executed = true,
                totalTasks = outcomesSnapshot.size,
                upToDateCount = outcomesSnapshot.count { it.outcome == "UP-TO-DATE" },
                fromCacheCount = outcomesSnapshot.count { it.outcome == "FROM-CACHE" },
                skippedCount = outcomesSnapshot.count { it.outcome == "SKIPPED" },
                executedCount = outcomesSnapshot.count { it.outcome == "EXECUTED" },
                notUpToDateOnRerun = notUpToDate
            )
        } else {
            RewindHermeticityAuditor.emptyCacheAudit()
        }

        val compareDirPath = parameters.compareDir.orNull?.takeIf { it.isNotBlank() }
        val nonReproArtifacts = if (compareDirPath != null) {
            val compareDir = File(compareDirPath).let { if (it.isAbsolute) it else File(rootDir, compareDirPath) }
            val includeTestReports = parameters.includeTestReports.getOrElse(false)
            val taskByPath = LinkedHashMap<String, String>()
            for ((rel, pair) in capturedOutputFiles) {
                taskByPath[rel] = pair.second
            }
            // Compare all captured outputs + any files present in compareDir against current rootDir outputs
            val candidatePaths = LinkedHashSet<String>()
            candidatePaths.addAll(capturedOutputFiles.keys)
            if (compareDir.isDirectory) {
                val cmpRoot = compareDir.canonicalFile.toPath().normalize()
                Files.walk(cmpRoot).use { stream ->
                    stream.filter { Files.isRegularFile(it) }.forEach { p ->
                        val rel = cmpRoot.relativize(p).toString().replace(File.separatorChar, '/')
                        if (!RewindArtifactAuditor.isExcludedArtifactPath(rel, includeTestReports)) {
                            candidatePaths.add(rel)
                        }
                    }
                }
            }
            candidatePaths.sorted().mapNotNull { rel ->
                RewindArtifactAuditor.diffArtifacts(
                    baselineFile = File(compareDir, rel),
                    comparedFile = File(rootDir, rel),
                    artifactPath = rel,
                    taskPath = taskByPath[rel],
                    baselineLabel = compareDir.name,
                    comparedLabel = "current"
                )
            }
        } else {
            emptyList()
        }

        val configLeaks = if (parameters.auditConfigLeaks.getOrElse(false)) {
            val combined = mutableListOf<RewindHermeticityAuditor.ConfigLeakFinding>()
            for (jsonStr in parameters.configTimeLeaksJson.getOrElse(emptyList())) {
                runCatching {
                    val parsed = RewindJson.asArray(RewindJson.parse(jsonStr))
                    combined.addAll(RewindHermeticityAuditor.deserializeConfigLeaks(parsed))
                }
            }
            synchronized(executionConfigLeaks) {
                combined.addAll(executionConfigLeaks)
            }
            RewindHermeticityAuditor.deduplicateConfigLeaks(combined)
        } else {
            emptyList()
        }

        val reportFile = parameters.reportFile.asFile.get()
        reportFile.parentFile.mkdirs()
        reportFile.writeText(
            RewindHermeticityAuditor.buildHermeticityReportJson(
                mode = "passive",
                buildTasks = parameters.requestedTasks.getOrElse(emptyList()),
                seeds = 1,
                baseSeed = 0L,
                taskOverlaps = overlaps,
                undeclaredOutputs = undeclaredOutputs,
                cachePoisoningRisks = poisonRisks,
                cacheAudit = cacheAudit,
                nonReproducibleArtifacts = nonReproArtifacts,
                orderDependentFailures = RewindHermeticityAuditor.emptyOrderSummary(),
                configLeaks = configLeaks
            )
        )

        val totalFindings = overlaps.size +
            undeclaredOutputs.size +
            poisonRisks.size +
            cacheAudit.notUpToDateOnRerun.size +
            nonReproArtifacts.size +
            configLeaks.size

        if (parameters.failOnViolation.getOrElse(false) && totalFindings > 0) {
            throw GradleException(
                "Rewind hermeticity audit detected $totalFindings violation(s) " +
                    "(overlaps=${overlaps.size}, undeclaredOutputs=${undeclaredOutputs.size}, " +
                    "cachePoisoningRisks=${poisonRisks.size}, notUpToDate=${cacheAudit.notUpToDateOnRerun.size}, " +
                    "nonReproducibleArtifacts=${nonReproArtifacts.size}, configLeaks=${configLeaks.size}). " +
                    "Report: file://${reportFile.absolutePath}"
            )
        }
    }
}
