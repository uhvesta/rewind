package dev.rewind.diagnose

import org.gradle.api.Project
import org.gradle.api.Task
import org.gradle.api.artifacts.Configuration
import org.gradle.api.provider.Provider
import org.gradle.api.tasks.testing.Test
import java.io.File
import java.nio.file.Path
import java.security.MessageDigest
import java.util.TreeMap

/**
 * Pure Kotlin + JDK + Gradle API task input-fingerprint snapshotter, absolute-path leak
 * detector, fingerprint differ, and lightweight dependency-free JSON parser for
 * `-Prewind.explainCache=true`.
 */
internal object RewindCacheExplainAnalyzer {

    internal const val FINGERPRINTS_SCHEMA_VERSION = "rewind-cache-fingerprints/v1"
    internal const val EXPLAIN_SCHEMA_VERSION = "rewind-cache-explain/v1"
    private const val MAX_PROVIDER_UNWRAP_DEPTH = 6
    private val IDENTITY_HASH_REGEX = Regex(
        """(?<![A-Za-z0-9_$])([A-Za-z_][A-Za-z0-9_$]*(?:\.[A-Za-z_][A-Za-z0-9_$]*)+|\[+L[A-Za-z0-9_/.$]+;|[A-Za-z_][A-Za-z0-9_]*\$[A-Za-z0-9_$]+)@[0-9a-fA-F]{4,16}\b"""
    )
    private val REWIND_AGENT_ARG_REGEX = Regex("-javaagent:[^\\s,\\]\"]+")
    private val REWIND_REWIND_AGENT_ARG_REGEX = Regex("-javaagent:[^\\s,\\]\"]*rewind[^\\s,\\]\"]*\\.jar")
    private val REWIND_BOOTCLASSPATH_ARG_REGEX =
        Regex("-Xbootclasspath/a:(?:(?![\\r\\n,\\]\"]|\\s-).)*?rewind-io-tracer\\.jar")
    private val REWIND_SYSPROP_ARG_REGEX = Regex("-Drewind\\.[A-Za-z0-9_.-]+=[^\\s,\\]}\"']+")
    private val REWIND_MAP_PROP_REGEX =
        Regex("(?:^|(?<=[\\s,{\\[(\"']))rewind\\.[A-Za-z0-9_.-]+=[^\\s,\\]}\"']+")
    private val REWIND_FS_PROVIDER_SYSPROP_REGEX =
        Regex("-Djava\\.nio\\.file\\.spi\\.DefaultFileSystemProvider=dev\\.rewind\\.[^\\s,\\]}\"']+")
    private val REWIND_FS_PROVIDER_MAP_PROP_REGEX =
        Regex("(?:^|(?<=[\\s,{\\[(\"']))java\\.nio\\.file\\.spi\\.DefaultFileSystemProvider=dev\\.rewind\\.[^\\s,\\]}\"']+")
    private val WORKER_TMPDIR_SYSPROP_REGEX =
        Regex("-Dorg\\.gradle\\.internal\\.worker\\.tmpdir=[^\\s,\\]}\"']+")
    private val WORKER_TMPDIR_MAP_PROP_REGEX =
        Regex("(?:^|(?<=[\\s,{\\[(\"']))org\\.gradle\\.internal\\.worker\\.tmpdir=[^\\s,\\]}\"']+")
    private val STANDALONE_TMP_PATH_REGEX = Regex("(?:^|[\\s=,:;\"'\\[{(])/tmp(?:/|$|[\\s,:;\"'\\]})])")

    data class InputFileFingerprint(
        val path: String,
        val size: Long,
        val mtimeMillis: Long,
        val sha256: String
    )

    data class AbsolutePathLeak(
        val propertyKey: String,
        val value: String,
        val matchedKind: String
    )

    data class TaskFingerprintSnapshot(
        val taskPath: String,
        val hasActions: Boolean,
        val inputFiles: List<InputFileFingerprint>,
        val inputProperties: Map<String, String>,
        val absolutePathLeaks: List<AbsolutePathLeak>
    )

    data class TaskFingerprintRecord(
        val taskPath: String,
        val hasActions: Boolean,
        val outcome: String,
        val executionReasons: List<String>,
        val inputFiles: List<InputFileFingerprint>,
        val inputProperties: Map<String, String>,
        val absolutePathLeaks: List<AbsolutePathLeak>
    )

    data class ChangedInputFile(
        val path: String,
        val changeKind: String,
        val previousSha256: String?,
        val currentSha256: String?,
        val previousSize: Long?,
        val currentSize: Long?,
        val previousMtimeMillis: Long?,
        val currentMtimeMillis: Long?
    )

    data class ChangedInputProperty(
        val key: String,
        val changeKind: String,
        val previousValue: String?,
        val currentValue: String?
    )

    data class CacheMissExplanation(
        val taskPath: String,
        val outcome: String,
        val missKind: String,
        val executionReasons: List<String>,
        val changedInputFiles: List<ChangedInputFile>,
        val changedInputProperties: List<ChangedInputProperty>,
        val absolutePathLeaks: List<AbsolutePathLeak>
    ) {
        val summary: String get() = buildString {
            append("Task '$taskPath' cache miss ($missKind): ")
            append("${changedInputFiles.size} file changes")
            if (changedInputFiles.isNotEmpty()) {
                append(changedInputFiles.joinToString(", ", " [", "]", limit = 3) { it.path + " (" + it.changeKind + ")" })
            }
            append(", ${changedInputProperties.size} property changes")
            if (absolutePathLeaks.isNotEmpty()) append(", ${absolutePathLeaks.size} absolute path leaks")
            executionReasons.firstOrNull()?.let { append(". ").append(it) }
        }
    }

    data class ChangedDependency(
        val coordinate: String,
        val changeKind: String,
        val previousSha256: String?,
        val currentSha256: String?
    )

    data class FingerprintsDocument(
        val tasks: Map<String, TaskFingerprintRecord>,
        val dependencyHashes: Map<String, String>
    )

    /**
     * Collects resolved dependency artifact SHA-256 hashes from already-resolved
     * configurations in [project] (never forcing resolution of unresolved configurations).
     */
    fun collectResolvedDependencyHashes(project: Project): Map<String, String> {
        val hashes = TreeMap<String, String>()
        val fileHashCache = HashMap<File, String>()
        for (cfg in project.configurations) {
            val state = runCatching { cfg.state }.getOrNull() ?: continue
            if (state != Configuration.State.RESOLVED) continue
            val artifacts = runCatching {
                cfg.resolvedConfiguration.lenientConfiguration.artifacts
            }.getOrNull() ?: continue
            for (artifact in artifacts) {
                val file = runCatching { artifact.file }.getOrNull() ?: continue
                if (!file.isFile) continue
                val id = runCatching { artifact.moduleVersion.id }.getOrNull() ?: continue
                val group = id.group.orEmpty()
                val name = id.name
                val version = id.version.orEmpty()
                if (name.isBlank()) continue
                val baseCoord = if (group.isNotEmpty()) "$group:$name:$version" else "$name:$version"
                val classifier = runCatching { artifact.classifier }.getOrNull()?.takeIf { it.isNotBlank() }
                val coord = if (classifier != null) "$baseCoord:$classifier" else baseCoord
                if (hashes.containsKey(coord)) continue
                val sha = fileHashCache.getOrPut(file) { "sha256:${sha256Hex(file)}" }
                hashes[coord] = sha
            }
        }
        return hashes
    }

    fun mergeDependencyHashes(
        previous: Map<String, String>,
        current: Map<String, String>,
        activeDependencyKeys: Set<String>? = null,
        maxEntries: Int = Int.MAX_VALUE
    ): Map<String, String> {
        val merged = retainedHistory(previous, current.keys, activeDependencyKeys, maxEntries)
        merged.putAll(current)
        return merged
    }

    fun diffDependencyHashes(
        previous: Map<String, String>,
        current: Map<String, String>
    ): List<ChangedDependency> {
        val allCoords = (previous.keys + current.keys).toSortedSet()
        val changes = ArrayList<ChangedDependency>()
        for (coord in allCoords) {
            val prev = previous[coord]
            val curr = current[coord]
            when {
                prev == null && curr != null -> changes.add(
                    ChangedDependency(
                        coordinate = coord,
                        changeKind = "added",
                        previousSha256 = null,
                        currentSha256 = curr
                    )
                )
                prev != null && curr == null -> changes.add(
                    ChangedDependency(
                        coordinate = coord,
                        changeKind = "removed",
                        previousSha256 = prev,
                        currentSha256 = null
                    )
                )
                prev != null && curr != null && prev != curr -> changes.add(
                    ChangedDependency(
                        coordinate = coord,
                        changeKind = "changed",
                        previousSha256 = prev,
                        currentSha256 = curr
                    )
                )
            }
        }
        return changes
    }

    /**
     * Captures the sorted input files, safely stringified input properties, and any
     * absolute-path leaks for [task].
     */
    fun snapshotTask(task: Task, rootDir: File): TaskFingerprintSnapshot {
        val canonicalRoot = normalizePath(rootDir)
        val inputFiles = snapshotInputFiles(task, canonicalRoot)
        val inputProperties = snapshotInputProperties(task)
        val leaks = detectAbsolutePathLeaks(
            task = task,
            inputProperties = inputProperties,
            projectDir = task.project.projectDir,
            rootDir = rootDir
        )
        return TaskFingerprintSnapshot(
            taskPath = task.path,
            hasActions = task.actions.isNotEmpty(),
            inputFiles = inputFiles,
            inputProperties = inputProperties,
            absolutePathLeaks = leaks
        )
    }

    /**
     * Detects `inputProperties` values that embed host-specific absolute paths
     * (`project_dir`, `user_home`, or `tmp_dir`), excluding Rewind's own `-javaagent:` and
     * `-Drewind.storeDir=` flags on [Test] tasks.
     */
    fun detectAbsolutePathLeaks(
        task: Task,
        inputProperties: Map<String, String>,
        projectDir: File,
        rootDir: File
    ): List<AbsolutePathLeak> = detectAbsolutePathLeaksForValues(
        isTestTask = task is Test,
        properties = inputProperties,
        projectDir = projectDir,
        rootDir = rootDir
    )

    fun detectAbsolutePathLeaksForValues(
        isTestTask: Boolean,
        properties: Map<String, String>,
        projectDir: File,
        rootDir: File
    ): List<AbsolutePathLeak> {
        if (properties.isEmpty()) return emptyList()

        val projectDirCandidates = collectPathCandidates(projectDir, rootDir)
        val userHome = System.getProperty("user.home")?.takeIf { it.isNotBlank() }
        val userHomeCandidates = if (userHome != null && userHome.length >= 5) {
            collectPathCandidates(File(userHome)).filter { it.length >= 5 }
        } else {
            emptyList()
        }
        val tmpDir = System.getProperty("java.io.tmpdir")?.takeIf { it.isNotBlank() }
        val tmpDirCandidates = if (tmpDir != null && tmpDir.length >= 4) {
            collectPathCandidates(File(tmpDir)).filter { it.length >= 4 }
        } else {
            emptyList()
        }

        val leaks = ArrayList<AbsolutePathLeak>()

        for ((key, rawValue) in properties) {
            if (isRewindInternalMapEntry(key, rawValue) || isJavaToolchainProperty(key)) continue
            val sanitized = sanitizeForLeakCheck(rawValue, isTestTask)
            if (sanitized.isBlank()) continue

            val matchedKind = when {
                projectDirCandidates.any { containsPathSegment(sanitized, it) } -> "project_dir"
                tmpDirCandidates.any { containsPathSegment(sanitized, it) } ||
                    STANDALONE_TMP_PATH_REGEX.containsMatchIn(sanitized) -> "tmp_dir"
                userHomeCandidates.any { containsPathSegment(sanitized, it) } -> "user_home"
                else -> null
            }
            if (matchedKind != null) {
                leaks.add(
                    AbsolutePathLeak(
                        propertyKey = key,
                        value = rawValue,
                        matchedKind = matchedKind
                    )
                )
            }
        }
        return leaks
    }

    /**
     * Safely resolves and stringifies `task.inputs.properties`, sorted by property key.
     */
    fun snapshotInputProperties(task: Task): Map<String, String> {
        val rawProps = runCatching { task.inputs.properties }.getOrNull() ?: return emptyMap()
        if (rawProps.isEmpty()) return emptyMap()

        val sorted = TreeMap<String, String>()
        for (key in rawProps.keys.sorted()) {
            val rawValue = runCatching { rawProps[key] }.getOrNull()
            sorted[key] = stringifyPropertyValue(rawValue)
        }
        return sorted
    }

    internal fun stringifyPropertyValue(value: Any?, depth: Int = 0): String {
        val resolved = unwrapProvider(value, depth)
        val rawText = when (resolved) {
            null -> "null"
            is String -> if (isRewindInternalInjectedArg(resolved)) "" else resolved
            is Boolean, is Number, is Char, is Enum<*> -> resolved.toString()
            is File -> resolved.path.replace('\\', '/')
            is Path -> resolved.toString().replace('\\', '/')
            is Map<*, *> -> {
                if (depth >= MAX_PROVIDER_UNWRAP_DEPTH) {
                    "{...}"
                } else {
                    resolved.entries
                        .asSequence()
                        .filterNot { (k, v) ->
                            isRewindInternalMapEntry(k, v) || (v is String && isRewindInternalInjectedArg(v))
                        }
                        .map { (k, v) ->
                            val keyText = stringifyPropertyValue(k, depth + 1)
                            val valText = stringifyPropertyValue(v, depth + 1)
                            keyText to valText
                        }
                        .sortedBy { it.first }
                        .joinToString(prefix = "{", postfix = "}", separator = ", ") { (k, v) -> "$k=$v" }
                }
            }
            is Iterable<*> -> {
                if (depth >= MAX_PROVIDER_UNWRAP_DEPTH) {
                    "[...]"
                } else {
                    resolved.asSequence()
                        .filterNot { it is String && isRewindInternalInjectedArg(it) }
                        .joinToString(prefix = "[", postfix = "]", separator = ", ") {
                            stringifyPropertyValue(it, depth + 1)
                        }
                }
            }
            is Array<*> -> {
                if (depth >= MAX_PROVIDER_UNWRAP_DEPTH) {
                    "[...]"
                } else {
                    resolved.asSequence()
                        .filterNot { it is String && isRewindInternalInjectedArg(it) }
                        .joinToString(prefix = "[", postfix = "]", separator = ", ") {
                            stringifyPropertyValue(it, depth + 1)
                        }
                }
            }
            is ByteArray -> resolved.contentToString()
            is IntArray -> resolved.contentToString()
            is LongArray -> resolved.contentToString()
            is BooleanArray -> resolved.contentToString()
            is DoubleArray -> resolved.contentToString()
            is FloatArray -> resolved.contentToString()
            is ShortArray -> resolved.contentToString()
            is CharArray -> resolved.contentToString()
            else -> runCatching { resolved.toString() }.getOrElse { "<unresolvable:${resolved.javaClass.name}>" }
        }
        return normalizeIdentityHashes(rawText)
    }

    internal fun unwrapProvider(value: Any?, depth: Int = 0): Any? {
        var current = value
        var remaining = MAX_PROVIDER_UNWRAP_DEPTH - depth
        while (remaining > 0) {
            val provider = current as? Provider<*> ?: break
            current = runCatching { provider.orNull }.getOrNull()
            remaining--
        }
        return current
    }

    internal fun normalizeIdentityHashes(text: String): String =
        IDENTITY_HASH_REGEX.replace(text, "$1@<id>")

    private fun snapshotInputFiles(task: Task, canonicalRoot: Path): List<InputFileFingerprint> {
        val rawFiles = runCatching { task.inputs.files.files }.getOrNull() ?: return emptyList()
        if (rawFiles.isEmpty()) return emptyList()

        val byPath = TreeMap<String, InputFileFingerprint>()
        for (entry in rawFiles) {
            if (entry.isFile) {
                addFileFingerprint(entry, canonicalRoot, byPath)
            } else if (entry.isDirectory) {
                entry.walkTopDown().filter { it.isFile }.forEach { child ->
                    addFileFingerprint(child, canonicalRoot, byPath)
                }
            }
        }
        return byPath.values.toList()
    }

    private fun addFileFingerprint(
        file: File,
        canonicalRoot: Path,
        target: MutableMap<String, InputFileFingerprint>
    ) {
        val normPath = normalizePath(file)
        val displayPath = toDisplayPath(normPath, canonicalRoot)
        if (target.containsKey(displayPath)) return
        val size = runCatching { file.length() }.getOrDefault(0L)
        val mtimeMillis = runCatching { file.lastModified() }.getOrDefault(0L)
        val sha256 = "sha256:${sha256Hex(file)}"
        target[displayPath] = InputFileFingerprint(
            path = displayPath,
            size = size,
            mtimeMillis = mtimeMillis,
            sha256 = sha256
        )
    }

    private fun sha256Hex(file: File): String = runCatching {
        val digest = MessageDigest.getInstance("SHA-256")
        val buffer = ByteArray(8192)
        file.inputStream().use { input ->
            while (true) {
                val read = input.read(buffer)
                if (read <= 0) break
                digest.update(buffer, 0, read)
            }
        }
        digest.digest().joinToString("") { "%02x".format(it) }
    }.getOrDefault("unreadable")

    private fun normalizePath(file: File): Path =
        runCatching { file.canonicalFile }.getOrElse { file.absoluteFile }.toPath().normalize()

    private fun toDisplayPath(path: Path, canonicalRoot: Path): String {
        val raw = if (path.startsWith(canonicalRoot)) {
            canonicalRoot.relativize(path).toString().ifEmpty { "." }
        } else {
            path.toString()
        }
        return raw.replace(File.separatorChar, '/')
    }

    private fun collectPathCandidates(vararg files: File): List<String> {
        val out = LinkedHashSet<String>()
        for (file in files) {
            val raw = file.absolutePath.replace('\\', '/').trimEnd('/')
            if (raw.length >= 2) out.add(raw)
            val canonical = runCatching { file.canonicalFile.absolutePath }.getOrNull()
                ?.replace('\\', '/')
                ?.trimEnd('/')
            if (canonical != null && canonical.length >= 2) out.add(canonical)
        }
        return out.toList()
    }

    internal fun isRewindInternalInjectedArg(value: String): Boolean {
        val trimmed = value.trim().replace('\\', '/')
        return (trimmed.startsWith("-javaagent:") && trimmed.contains("rewind")) ||
            (trimmed.startsWith("-Xbootclasspath/a:") && trimmed.endsWith("rewind-io-tracer.jar")) ||
            trimmed.startsWith("-Drewind.") ||
            trimmed.startsWith("-Djava.nio.file.spi.DefaultFileSystemProvider=dev.rewind.") ||
            trimmed.startsWith("java.nio.file.spi.DefaultFileSystemProvider=dev.rewind.") ||
            trimmed.startsWith("-Dorg.gradle.internal.worker.tmpdir=") ||
            trimmed.startsWith("org.gradle.internal.worker.tmpdir=")
    }

    internal fun isRewindInternalPropertyKey(propertyKey: String): Boolean =
        propertyKey == "rewind.declaredTestInputs" ||
            propertyKey == "rewind.taskIoOutput" ||
            propertyKey == "rewind.taskIoManifest" ||
            propertyKey == "rewind.storeDir" ||
            propertyKey == "org.gradle.internal.worker.tmpdir" ||
            propertyKey == "systemProperties.org.gradle.internal.worker.tmpdir" ||
            propertyKey.startsWith("rewind.") ||
            propertyKey.startsWith("systemProperties.rewind.") ||
            propertyKey == "environment.REWIND_DECLARED_TEST_INPUTS"

    internal fun isRewindInternalMapEntry(key: Any?, value: Any?): Boolean {
        val keyStr = key?.toString() ?: return false
        if (isRewindInternalPropertyKey(keyStr)) return true
        if (keyStr == "java.nio.file.spi.DefaultFileSystemProvider" ||
            keyStr == "systemProperties.java.nio.file.spi.DefaultFileSystemProvider"
        ) {
            val resolved = unwrapProvider(value)
            return resolved?.toString()?.startsWith("dev.rewind.") == true
        }
        return false
    }

    internal fun isJavaToolchainProperty(propertyKey: String): Boolean =
        propertyKey == "javaLauncher" ||
            propertyKey.startsWith("javaLauncher.") ||
            propertyKey.contains(".javaLauncher.") ||
            propertyKey.endsWith(".javaLauncher") ||
            propertyKey == "javaCompiler" ||
            propertyKey.startsWith("javaCompiler.") ||
            propertyKey.contains(".javaCompiler.") ||
            propertyKey.endsWith(".javaCompiler") ||
            propertyKey == "javadocTool" ||
            propertyKey.startsWith("javadocTool.") ||
            propertyKey.contains(".javadocTool.") ||
            propertyKey.endsWith(".javadocTool") ||
            propertyKey == "metadata.installationPath" ||
            propertyKey.endsWith(".metadata.installationPath")

    internal fun sanitizeForLeakCheck(rawValue: String, isTestTask: Boolean): String {
        var text = rawValue.replace('\\', '/')
        text = if (isTestTask) {
            REWIND_AGENT_ARG_REGEX.replace(text, "")
        } else {
            REWIND_REWIND_AGENT_ARG_REGEX.replace(text, "")
        }
        text = REWIND_BOOTCLASSPATH_ARG_REGEX.replace(text, "")
        text = REWIND_SYSPROP_ARG_REGEX.replace(text, "")
        text = REWIND_MAP_PROP_REGEX.replace(text, "")
        text = REWIND_FS_PROVIDER_SYSPROP_REGEX.replace(text, "")
        text = REWIND_FS_PROVIDER_MAP_PROP_REGEX.replace(text, "")
        text = WORKER_TMPDIR_SYSPROP_REGEX.replace(text, "")
        text = WORKER_TMPDIR_MAP_PROP_REGEX.replace(text, "")
        return text
    }

    private fun containsPathSegment(text: String, prefix: String): Boolean {
        var idx = text.indexOf(prefix)
        while (idx >= 0) {
            val beforeOk = idx == 0 || isPathBoundary(text[idx - 1]) ||
                (prefix.startsWith('/') && idx >= 3 && text.startsWith("://", idx - 3))
            val afterIdx = idx + prefix.length
            val afterOk = afterIdx == text.length || isPathAfterBoundary(text[afterIdx])
            if (beforeOk && afterOk) return true
            idx = text.indexOf(prefix, idx + 1)
        }
        return false
    }

    private fun isPathBoundary(ch: Char): Boolean =
        ch.isWhitespace() || ch in setOf('=', ',', ':', ';', '"', '\'', '[', '{', '(')

    private fun isPathAfterBoundary(ch: Char): Boolean =
        ch == '/' || ch.isWhitespace() || ch in setOf(',', ':', ';', '"', '\'', ']', '}', ')')

    // Always keep the current invocation. Fill remaining slots deterministically from prior builds.
    private fun <T> retainedHistory(
        previous: Map<String, T>,
        current: Set<String>,
        active: Set<String>?,
        maxEntries: Int
    ): TreeMap<String, T> {
        val history = TreeMap<String, T>()
        for (key in previous.keys.sorted()) {
            if (history.size + current.size >= maxEntries) break
            if (key !in current && (active == null || key in active)) history[key] = previous.getValue(key)
        }
        return history
    }

    /**
     * Merges [previousRecords] with [currentRecords], updating any task present in the current
     * build while keeping unseen baselines from earlier runs.
     */
    fun mergeFingerprints(
        previousRecords: Map<String, TaskFingerprintRecord>,
        currentRecords: List<TaskFingerprintRecord>,
        activeTaskPaths: Set<String>? = null,
        maxEntries: Int = Int.MAX_VALUE
    ): List<TaskFingerprintRecord> {
        val currentKeys = currentRecords.mapTo(HashSet()) { it.taskPath }
        val merged = retainedHistory(previousRecords, currentKeys, activeTaskPaths, maxEntries)
        for (record in currentRecords) {
            merged[record.taskPath] = record
        }
        return merged.values.toList()
    }

    /**
     * Diffs every current build task with `hasActions == true` (excluding `rewindExplainCache`)
     * whose outcome is `"EXECUTED"` or `"FAILED"` against [previousRecords].
     */
    fun diffAgainstPrevious(
        previousRecords: Map<String, TaskFingerprintRecord>,
        currentRecords: List<TaskFingerprintRecord>
    ): List<CacheMissExplanation> {
        val misses = ArrayList<CacheMissExplanation>()
        for (current in currentRecords) {
            if (!current.hasActions) continue
            val simpleName = current.taskPath.substringAfterLast(':')
            if (simpleName == "rewindExplainCache") continue
            if (current.outcome != "EXECUTED" && current.outcome != "FAILED") continue

            val prev = previousRecords[current.taskPath]
            if (prev == null) {
                misses.add(
                    CacheMissExplanation(
                        taskPath = current.taskPath,
                        outcome = current.outcome,
                        missKind = "no_previous_fingerprint",
                        executionReasons = current.executionReasons,
                        changedInputFiles = emptyList(),
                        changedInputProperties = emptyList(),
                        absolutePathLeaks = current.absolutePathLeaks
                    )
                )
                continue
            }

            val changedFiles = diffInputFiles(prev.inputFiles, current.inputFiles)
            val changedProps = diffInputProperties(prev.inputProperties, current.inputProperties)
            val isForcedRerun = current.executionReasons.any {
                it.contains("--rerun-tasks", ignoreCase = true)
            }
            val missKind = when {
                changedFiles.any { it.changeKind != "metadata_only_changed" } || changedProps.isNotEmpty() -> "input_changed"
                isForcedRerun -> "forced_rerun"
                else -> "execution_reason_only"
            }
            misses.add(
                CacheMissExplanation(
                    taskPath = current.taskPath,
                    outcome = current.outcome,
                    missKind = missKind,
                    executionReasons = current.executionReasons,
                    changedInputFiles = changedFiles,
                    changedInputProperties = changedProps,
                    absolutePathLeaks = current.absolutePathLeaks
                )
            )
        }
        return misses.sortedBy { it.taskPath }
    }

    private fun diffInputFiles(
        prevFiles: List<InputFileFingerprint>,
        currFiles: List<InputFileFingerprint>
    ): List<ChangedInputFile> {
        val prevMap = prevFiles.associateBy { it.path }
        val currMap = currFiles.associateBy { it.path }
        val allPaths = (prevMap.keys + currMap.keys).toSortedSet()
        val changes = ArrayList<ChangedInputFile>()
        for (path in allPaths) {
            val prev = prevMap[path]
            val curr = currMap[path]
            when {
                prev == null && curr != null -> changes.add(
                    ChangedInputFile(
                        path = path,
                        changeKind = "added",
                        previousSha256 = null,
                        currentSha256 = curr.sha256,
                        previousSize = null,
                        currentSize = curr.size,
                        previousMtimeMillis = null,
                        currentMtimeMillis = curr.mtimeMillis
                    )
                )
                prev != null && curr == null -> changes.add(
                    ChangedInputFile(
                        path = path,
                        changeKind = "removed",
                        previousSha256 = prev.sha256,
                        currentSha256 = null,
                        previousSize = prev.size,
                        currentSize = null,
                        previousMtimeMillis = prev.mtimeMillis,
                        currentMtimeMillis = null
                    )
                )
                prev != null && curr != null -> {
                    if (prev.sha256 != curr.sha256) {
                        changes.add(
                            ChangedInputFile(
                                path = path,
                                changeKind = "content_changed",
                                previousSha256 = prev.sha256,
                                currentSha256 = curr.sha256,
                                previousSize = prev.size,
                                currentSize = curr.size,
                                previousMtimeMillis = prev.mtimeMillis,
                                currentMtimeMillis = curr.mtimeMillis
                            )
                        )
                    } else if (prev.size != curr.size || prev.mtimeMillis != curr.mtimeMillis) {
                        changes.add(
                            ChangedInputFile(
                                path = path,
                                changeKind = "metadata_only_changed",
                                previousSha256 = prev.sha256,
                                currentSha256 = curr.sha256,
                                previousSize = prev.size,
                                currentSize = curr.size,
                                previousMtimeMillis = prev.mtimeMillis,
                                currentMtimeMillis = curr.mtimeMillis
                            )
                        )
                    }
                }
            }
        }
        return changes
    }

    private fun diffInputProperties(
        prevProps: Map<String, String>,
        currProps: Map<String, String>
    ): List<ChangedInputProperty> {
        val allKeys = (prevProps.keys + currProps.keys).toSortedSet()
        val changes = ArrayList<ChangedInputProperty>()
        for (key in allKeys) {
            val prevVal = prevProps[key]
            val currVal = currProps[key]
            when {
                prevVal == null && currVal != null -> changes.add(
                    ChangedInputProperty(
                        key = key,
                        changeKind = "added",
                        previousValue = null,
                        currentValue = currVal
                    )
                )
                prevVal != null && currVal == null -> changes.add(
                    ChangedInputProperty(
                        key = key,
                        changeKind = "removed",
                        previousValue = prevVal,
                        currentValue = null
                    )
                )
                prevVal != null && currVal != null && prevVal != currVal -> changes.add(
                    ChangedInputProperty(
                        key = key,
                        changeKind = "changed",
                        previousValue = prevVal,
                        currentValue = currVal
                    )
                )
            }
        }
        return changes
    }

    fun formatFingerprintsJson(
        gradleVersion: String?,
        javaVersion: String?,
        records: List<TaskFingerprintRecord>,
        dependencyHashes: Map<String, String> = emptyMap()
    ): String {
        val sb = StringBuilder(1024)
        sb.append("{\n")
        sb.append("  \"schemaVersion\": ").append(RewindDiagnoseService.jsonStringOrNull(FINGERPRINTS_SCHEMA_VERSION)).append(",\n")
        sb.append("  \"gradleVersion\": ").append(RewindDiagnoseService.jsonStringOrNull(gradleVersion)).append(",\n")
        sb.append("  \"javaVersion\": ").append(RewindDiagnoseService.jsonStringOrNull(javaVersion)).append(",\n")
        sb.append("  \"dependencyHashes\": ")
        appendStringMap(sb, dependencyHashes.toSortedMap(), indent = "  ")
        sb.append(",\n")
        sb.append("  \"tasks\": ")
        if (records.isEmpty()) {
            sb.append("[]")
        } else {
            sb.append("[\n")
            records.forEachIndexed { idx, record ->
                sb.append("    {\n")
                sb.append("      \"taskPath\": ").append(RewindDiagnoseService.jsonStringOrNull(record.taskPath)).append(",\n")
                sb.append("      \"hasActions\": ").append(record.hasActions).append(",\n")
                sb.append("      \"outcome\": ").append(RewindDiagnoseService.jsonStringOrNull(record.outcome)).append(",\n")
                sb.append("      \"executionReasons\": ")
                RewindDiagnoseService.appendStringArray(sb, record.executionReasons, indent = "      ")
                sb.append(",\n")
                sb.append("      \"inputFiles\": ")
                appendInputFilesArray(sb, record.inputFiles, indent = "      ")
                sb.append(",\n")
                sb.append("      \"inputProperties\": ")
                appendStringMap(sb, record.inputProperties, indent = "      ")
                sb.append(",\n")
                sb.append("      \"absolutePathLeaks\": ")
                appendAbsolutePathLeaksArray(sb, record.absolutePathLeaks, indent = "      ")
                sb.append("\n    }")
                if (idx + 1 < records.size) sb.append(",")
                sb.append("\n")
            }
            sb.append("  ]")
        }
        sb.append("\n}\n")
        return sb.toString()
    }

    fun formatCacheExplainJson(
        gradleVersion: String?,
        javaVersion: String?,
        currentRecords: List<TaskFingerprintRecord>,
        cacheMisses: List<CacheMissExplanation>,
        changedDependencies: List<ChangedDependency> = emptyList()
    ): String {
        val relevant = currentRecords.filter {
            it.hasActions && it.taskPath.substringAfterLast(':') != "rewindExplainCache"
        }
        val totalTasks = relevant.size
        val upToDateCount = relevant.count { it.outcome == "UP-TO-DATE" }
        val fromCacheCount = relevant.count { it.outcome == "FROM-CACHE" }
        val executedCount = relevant.count { it.outcome == "EXECUTED" }
        val explainedMissCount = cacheMisses.size
        val changedInputFilesCount = cacheMisses.sumOf { it.changedInputFiles.size }
        val changedInputPropertiesCount = cacheMisses.sumOf { it.changedInputProperties.size }
        val absolutePathLeaksCount = cacheMisses.sumOf { it.absolutePathLeaks.size }
        val changedDependenciesCount = changedDependencies.size
        val status = if (cacheMisses.isEmpty()) "clean" else "cache_misses_explained"

        val sb = StringBuilder(1024)
        sb.append("{\n")
        sb.append("  \"schemaVersion\": ").append(RewindDiagnoseService.jsonStringOrNull(EXPLAIN_SCHEMA_VERSION)).append(",\n")
        sb.append("  \"status\": ").append(RewindDiagnoseService.jsonStringOrNull(status)).append(",\n")
        sb.append("  \"gradleVersion\": ").append(RewindDiagnoseService.jsonStringOrNull(gradleVersion)).append(",\n")
        sb.append("  \"javaVersion\": ").append(RewindDiagnoseService.jsonStringOrNull(javaVersion)).append(",\n")
        sb.append("  \"summary\": {\n")
        sb.append("    \"totalTasks\": ").append(totalTasks).append(",\n")
        sb.append("    \"upToDateCount\": ").append(upToDateCount).append(",\n")
        sb.append("    \"fromCacheCount\": ").append(fromCacheCount).append(",\n")
        sb.append("    \"executedCount\": ").append(executedCount).append(",\n")
        sb.append("    \"explainedMissCount\": ").append(explainedMissCount).append(",\n")
        sb.append("    \"changedInputFilesCount\": ").append(changedInputFilesCount).append(",\n")
        sb.append("    \"changedInputPropertiesCount\": ").append(changedInputPropertiesCount).append(",\n")
        sb.append("    \"absolutePathLeaksCount\": ").append(absolutePathLeaksCount).append(",\n")
        sb.append("    \"changedDependenciesCount\": ").append(changedDependenciesCount).append("\n")
        sb.append("  },\n")
        sb.append("  \"changedDependencies\": ")
        appendChangedDependenciesArray(sb, changedDependencies, indent = "  ")
        sb.append(",\n")
        sb.append("  \"cacheMisses\": ")
        if (cacheMisses.isEmpty()) {
            sb.append("[]")
        } else {
            sb.append("[\n")
            cacheMisses.forEachIndexed { idx, miss ->
                sb.append("    {\n")
                sb.append("      \"taskPath\": ").append(RewindDiagnoseService.jsonStringOrNull(miss.taskPath)).append(",\n")
                sb.append("      \"outcome\": ").append(RewindDiagnoseService.jsonStringOrNull(miss.outcome)).append(",\n")
                sb.append("      \"missKind\": ").append(RewindDiagnoseService.jsonStringOrNull(miss.missKind)).append(",\n")
                sb.append("      \"summary\": ").append(RewindDiagnoseService.jsonStringOrNull(miss.summary)).append(",\n")
                sb.append("      \"executionReasons\": ")
                RewindDiagnoseService.appendStringArray(sb, miss.executionReasons, indent = "      ")
                sb.append(",\n")
                sb.append("      \"changedInputFiles\": ")
                appendChangedInputFilesArray(sb, miss.changedInputFiles, indent = "      ")
                sb.append(",\n")
                sb.append("      \"changedInputProperties\": ")
                appendChangedInputPropertiesArray(sb, miss.changedInputProperties, indent = "      ")
                sb.append(",\n")
                sb.append("      \"absolutePathLeaks\": ")
                appendAbsolutePathLeaksArray(sb, miss.absolutePathLeaks, indent = "      ")
                sb.append("\n    }")
                if (idx + 1 < cacheMisses.size) sb.append(",")
                sb.append("\n")
            }
            sb.append("  ]")
        }
        sb.append("\n}\n")
        return sb.toString()
    }

    fun parseFingerprintsJson(text: String): Map<String, TaskFingerprintRecord> =
        parseFingerprintsDocument(text).tasks

    @Suppress("UNCHECKED_CAST")
    fun parseFingerprintsDocument(text: String): FingerprintsDocument {
        val root = parseJsonObject(text)
        val rawDepHashes = (root["dependencyHashes"] as? Map<String, Any?>).orEmpty()
        val dependencyHashes = TreeMap<String, String>()
        for ((k, v) in rawDepHashes) {
            val hash = v as? String ?: continue
            dependencyHashes[k] = hash
        }
        val rawTasks = root["tasks"] as? List<Any?> ?: return FingerprintsDocument(emptyMap(), dependencyHashes)
        val result = LinkedHashMap<String, TaskFingerprintRecord>()
        for (item in rawTasks) {
            val obj = item as? Map<String, Any?> ?: continue
            val taskPath = obj["taskPath"] as? String ?: continue
            val hasActions = obj["hasActions"] as? Boolean ?: true
            val outcome = obj["outcome"] as? String ?: "UNKNOWN"
            val executionReasons = (obj["executionReasons"] as? List<Any?>).orEmpty().mapNotNull { it as? String }
            val inputFiles = (obj["inputFiles"] as? List<Any?>).orEmpty().mapNotNull { rawFile ->
                val f = rawFile as? Map<String, Any?> ?: return@mapNotNull null
                val path = f["path"] as? String ?: return@mapNotNull null
                val size = (f["size"] as? Number)?.toLong() ?: 0L
                val mtime = (f["mtimeMillis"] as? Number)?.toLong() ?: 0L
                val sha = f["sha256"] as? String ?: ""
                InputFileFingerprint(path = path, size = size, mtimeMillis = mtime, sha256 = sha)
            }
            val rawProps = (obj["inputProperties"] as? Map<String, Any?>).orEmpty()
            val inputProperties = TreeMap<String, String>()
            for ((k, v) in rawProps) {
                inputProperties[k] = v?.toString() ?: "null"
            }
            val leaks = (obj["absolutePathLeaks"] as? List<Any?>).orEmpty().mapNotNull { rawLeak ->
                val l = rawLeak as? Map<String, Any?> ?: return@mapNotNull null
                val key = l["propertyKey"] as? String ?: return@mapNotNull null
                val value = l["value"] as? String ?: ""
                val matchedKind = l["matchedKind"] as? String ?: "unknown"
                AbsolutePathLeak(propertyKey = key, value = value, matchedKind = matchedKind)
            }
            result[taskPath] = TaskFingerprintRecord(
                taskPath = taskPath,
                hasActions = hasActions,
                outcome = outcome,
                executionReasons = executionReasons,
                inputFiles = inputFiles,
                inputProperties = inputProperties,
                absolutePathLeaks = leaks
            )
        }
        return FingerprintsDocument(tasks = result, dependencyHashes = dependencyHashes)
    }

    private fun appendChangedDependenciesArray(sb: StringBuilder, items: List<ChangedDependency>, indent: String) {
        if (items.isEmpty()) {
            sb.append("[]")
            return
        }
        val inner = "$indent  "
        sb.append("[\n")
        items.forEachIndexed { idx, item ->
            sb.append(inner).append("{\n")
            sb.append(inner).append("  \"coordinate\": ").append(RewindDiagnoseService.jsonStringOrNull(item.coordinate)).append(",\n")
            sb.append(inner).append("  \"changeKind\": ").append(RewindDiagnoseService.jsonStringOrNull(item.changeKind)).append(",\n")
            sb.append(inner).append("  \"previousSha256\": ").append(RewindDiagnoseService.jsonStringOrNull(item.previousSha256)).append(",\n")
            sb.append(inner).append("  \"currentSha256\": ").append(RewindDiagnoseService.jsonStringOrNull(item.currentSha256)).append("\n")
            sb.append(inner).append("}")
            if (idx + 1 < items.size) sb.append(",")
            sb.append("\n")
        }
        sb.append(indent).append("]")
    }

    private fun appendInputFilesArray(sb: StringBuilder, files: List<InputFileFingerprint>, indent: String) {
        if (files.isEmpty()) {
            sb.append("[]")
            return
        }
        val inner = "$indent  "
        sb.append("[\n")
        files.forEachIndexed { idx, file ->
            sb.append(inner).append("{\n")
            sb.append(inner).append("  \"path\": ").append(RewindDiagnoseService.jsonStringOrNull(file.path)).append(",\n")
            sb.append(inner).append("  \"size\": ").append(file.size).append(",\n")
            sb.append(inner).append("  \"mtimeMillis\": ").append(file.mtimeMillis).append(",\n")
            sb.append(inner).append("  \"sha256\": ").append(RewindDiagnoseService.jsonStringOrNull(file.sha256)).append("\n")
            sb.append(inner).append("}")
            if (idx + 1 < files.size) sb.append(",")
            sb.append("\n")
        }
        sb.append(indent).append("]")
    }

    private fun appendStringMap(sb: StringBuilder, map: Map<String, String>, indent: String) {
        if (map.isEmpty()) {
            sb.append("{}")
            return
        }
        val inner = "$indent  "
        sb.append("{\n")
        val entries = map.entries.toList()
        entries.forEachIndexed { idx, (k, v) ->
            sb.append(inner)
                .append(RewindDiagnoseService.jsonStringOrNull(k))
                .append(": ")
                .append(RewindDiagnoseService.jsonStringOrNull(v))
            if (idx + 1 < entries.size) sb.append(",")
            sb.append("\n")
        }
        sb.append(indent).append("}")
    }

    private fun appendAbsolutePathLeaksArray(sb: StringBuilder, leaks: List<AbsolutePathLeak>, indent: String) {
        if (leaks.isEmpty()) {
            sb.append("[]")
            return
        }
        val inner = "$indent  "
        sb.append("[\n")
        leaks.forEachIndexed { idx, leak ->
            sb.append(inner).append("{\n")
            sb.append(inner).append("  \"propertyKey\": ").append(RewindDiagnoseService.jsonStringOrNull(leak.propertyKey)).append(",\n")
            sb.append(inner).append("  \"value\": ").append(RewindDiagnoseService.jsonStringOrNull(leak.value)).append(",\n")
            sb.append(inner).append("  \"matchedKind\": ").append(RewindDiagnoseService.jsonStringOrNull(leak.matchedKind)).append("\n")
            sb.append(inner).append("}")
            if (idx + 1 < leaks.size) sb.append(",")
            sb.append("\n")
        }
        sb.append(indent).append("]")
    }

    private fun appendChangedInputFilesArray(sb: StringBuilder, items: List<ChangedInputFile>, indent: String) {
        if (items.isEmpty()) {
            sb.append("[]")
            return
        }
        val inner = "$indent  "
        sb.append("[\n")
        items.forEachIndexed { idx, item ->
            sb.append(inner).append("{\n")
            sb.append(inner).append("  \"path\": ").append(RewindDiagnoseService.jsonStringOrNull(item.path)).append(",\n")
            sb.append(inner).append("  \"changeKind\": ").append(RewindDiagnoseService.jsonStringOrNull(item.changeKind)).append(",\n")
            sb.append(inner).append("  \"previousSha256\": ").append(RewindDiagnoseService.jsonStringOrNull(item.previousSha256)).append(",\n")
            sb.append(inner).append("  \"currentSha256\": ").append(RewindDiagnoseService.jsonStringOrNull(item.currentSha256)).append(",\n")
            sb.append(inner).append("  \"previousSize\": ").append(item.previousSize?.toString() ?: "null").append(",\n")
            sb.append(inner).append("  \"currentSize\": ").append(item.currentSize?.toString() ?: "null").append(",\n")
            sb.append(inner).append("  \"previousMtimeMillis\": ").append(item.previousMtimeMillis?.toString() ?: "null").append(",\n")
            sb.append(inner).append("  \"currentMtimeMillis\": ").append(item.currentMtimeMillis?.toString() ?: "null").append("\n")
            sb.append(inner).append("}")
            if (idx + 1 < items.size) sb.append(",")
            sb.append("\n")
        }
        sb.append(indent).append("]")
    }

    private fun appendChangedInputPropertiesArray(sb: StringBuilder, items: List<ChangedInputProperty>, indent: String) {
        if (items.isEmpty()) {
            sb.append("[]")
            return
        }
        val inner = "$indent  "
        sb.append("[\n")
        items.forEachIndexed { idx, item ->
            sb.append(inner).append("{\n")
            sb.append(inner).append("  \"key\": ").append(RewindDiagnoseService.jsonStringOrNull(item.key)).append(",\n")
            sb.append(inner).append("  \"changeKind\": ").append(RewindDiagnoseService.jsonStringOrNull(item.changeKind)).append(",\n")
            sb.append(inner).append("  \"previousValue\": ").append(RewindDiagnoseService.jsonStringOrNull(item.previousValue)).append(",\n")
            sb.append(inner).append("  \"currentValue\": ").append(RewindDiagnoseService.jsonStringOrNull(item.currentValue)).append("\n")
            sb.append(inner).append("}")
            if (idx + 1 < items.size) sb.append(",")
            sb.append("\n")
        }
        sb.append(indent).append("]")
    }

    fun parseJsonObject(text: String): Map<String, Any?> {
        val value = parseJsonValue(text)
        @Suppress("UNCHECKED_CAST")
        return value as? Map<String, Any?> ?: error("Expected top-level JSON object")
    }

    fun parseJsonValue(text: String): Any? = JsonParser(text).parseRoot()

    private class JsonParser(private val src: String) {
        private var pos = 0

        fun parseRoot(): Any? {
            skipWs()
            val value = parseValue()
            skipWs()
            require(pos == src.length) { "Unexpected trailing content at $pos" }
            return value
        }

        private fun parseObject(): Map<String, Any?> {
            expect('{')
            val map = LinkedHashMap<String, Any?>()
            skipWs()
            if (peek() == '}') {
                pos++
                return map
            }
            while (true) {
                skipWs()
                val key = parseString()
                skipWs()
                expect(':')
                skipWs()
                map[key] = parseValue()
                skipWs()
                when (peek()) {
                    ',' -> pos++
                    '}' -> {
                        pos++
                        return map
                    }
                    else -> error("Expected ',' or '}' at $pos")
                }
            }
        }

        private fun parseArray(): List<Any?> {
            expect('[')
            val list = ArrayList<Any?>()
            skipWs()
            if (peek() == ']') {
                pos++
                return list
            }
            while (true) {
                skipWs()
                list.add(parseValue())
                skipWs()
                when (peek()) {
                    ',' -> pos++
                    ']' -> {
                        pos++
                        return list
                    }
                    else -> error("Expected ',' or ']' at $pos")
                }
            }
        }

        private fun parseValue(): Any? {
            skipWs()
            return when (val ch = peek()) {
                '{' -> parseObject()
                '[' -> parseArray()
                '"' -> parseString()
                't' -> {
                    require(src.startsWith("true", pos)) { "Invalid token at $pos" }
                    pos += 4
                    true
                }
                'f' -> {
                    require(src.startsWith("false", pos)) { "Invalid token at $pos" }
                    pos += 5
                    false
                }
                'n' -> {
                    require(src.startsWith("null", pos)) { "Invalid token at $pos" }
                    pos += 4
                    null
                }
                '-', in '0'..'9' -> parseNumber()
                else -> error("Unexpected char '$ch' at $pos")
            }
        }

        private fun parseNumber(): Number {
            val start = pos
            if (src[pos] == '-') pos++
            while (pos < src.length && src[pos].isDigit()) pos++
            var isFloat = false
            if (pos < src.length && src[pos] == '.') {
                isFloat = true
                pos++
                while (pos < src.length && src[pos].isDigit()) pos++
            }
            if (pos < src.length && (src[pos] == 'e' || src[pos] == 'E')) {
                isFloat = true
                pos++
                if (pos < src.length && (src[pos] == '+' || src[pos] == '-')) pos++
                while (pos < src.length && src[pos].isDigit()) pos++
            }
            val token = src.substring(start, pos)
            return if (isFloat) token.toDouble() else token.toLong()
        }

        private fun parseString(): String {
            expect('"')
            val sb = StringBuilder()
            while (pos < src.length) {
                val ch = src[pos++]
                if (ch == '"') return sb.toString()
                if (ch == '\\') {
                    require(pos < src.length) { "Unterminated escape at $pos" }
                    when (val esc = src[pos++]) {
                        '"' -> sb.append('"')
                        '\\' -> sb.append('\\')
                        '/' -> sb.append('/')
                        'b' -> sb.append('\b')
                        'f' -> sb.append('\u000C')
                        'n' -> sb.append('\n')
                        'r' -> sb.append('\r')
                        't' -> sb.append('\t')
                        'u' -> {
                            require(pos + 4 <= src.length) { "Invalid unicode escape at $pos" }
                            val hex = src.substring(pos, pos + 4)
                            pos += 4
                            sb.append(hex.toInt(16).toChar())
                        }
                        else -> error("Unknown escape \\$esc")
                    }
                } else {
                    sb.append(ch)
                }
            }
            error("Unterminated string")
        }

        private fun skipWs() {
            while (pos < src.length && src[pos].isWhitespace()) pos++
        }

        private fun peek(): Char {
            require(pos < src.length) { "Unexpected end of JSON input at $pos" }
            return src[pos]
        }

        private fun expect(ch: Char) {
            require(pos < src.length && src[pos] == ch) {
                "Expected '$ch' at $pos, got '${if (pos < src.length) src[pos] else "EOF"}'"
            }
            pos++
        }
    }
}
