package dev.rewind.gradle

import org.gradle.api.GradleException
import org.gradle.api.Project
import org.gradle.api.Task
import org.gradle.api.artifacts.ExternalModuleDependency
import org.gradle.api.artifacts.repositories.ArtifactRepository
import org.gradle.api.artifacts.repositories.IvyArtifactRepository
import org.gradle.api.artifacts.repositories.MavenArtifactRepository
import org.gradle.api.execution.TaskExecutionGraph
import org.gradle.api.file.Directory
import org.gradle.api.file.DirectoryProperty
import org.gradle.api.file.FileCollection
import org.gradle.api.file.FileTreeElement
import org.gradle.api.file.RegularFile
import org.gradle.api.file.RegularFileProperty
import org.gradle.api.file.RelativePath
import org.gradle.api.internal.TaskInputsInternal
import org.gradle.api.internal.TaskInternal
import org.gradle.api.internal.TaskOutputsInternal
import org.gradle.api.internal.file.FileCollectionInternal
import org.gradle.api.internal.file.FileCollectionStructureVisitor
import org.gradle.api.internal.file.FileTreeInternal
import org.gradle.api.internal.file.collections.FileSystemMirroringFileTree
import org.gradle.api.internal.tasks.DefaultTaskInputs
import org.gradle.api.internal.tasks.DefaultTaskOutputs
import org.gradle.api.internal.tasks.TaskPropertyUtils
import org.gradle.api.internal.tasks.TaskRequiredServices
import org.gradle.internal.properties.bean.PropertyWalker
import org.gradle.api.provider.ListProperty
import org.gradle.api.provider.MapProperty
import org.gradle.api.provider.Property
import org.gradle.api.provider.Provider
import org.gradle.api.services.BuildService
import org.gradle.api.services.BuildServiceParameters
import org.gradle.api.services.internal.BuildServiceProvider
import org.gradle.api.tasks.AbstractCopyTask
import org.gradle.api.tasks.AbstractExecTask
import org.gradle.api.tasks.CacheableTask
import org.gradle.api.tasks.Delete
import org.gradle.api.tasks.Exec
import org.gradle.api.tasks.Internal
import org.gradle.api.tasks.JavaExec
import org.gradle.api.tasks.TaskState
import org.gradle.api.tasks.bundling.AbstractArchiveTask
import org.gradle.api.tasks.compile.AbstractCompile
import org.gradle.api.tasks.diagnostics.AbstractReportTask
import org.gradle.api.tasks.javadoc.Javadoc
import org.gradle.api.tasks.testing.Test
import org.gradle.api.tasks.util.PatternSet
import org.gradle.api.tasks.util.internal.IntersectionPatternSet
import org.gradle.api.tasks.wrapper.Wrapper
import org.gradle.internal.execution.model.InputNormalizer
import org.gradle.internal.fingerprint.DirectorySensitivity
import org.gradle.internal.fingerprint.FileNormalizer
import org.gradle.internal.fingerprint.LineEndingSensitivity
import org.gradle.internal.properties.InputBehavior
import org.gradle.internal.properties.InputFilePropertyType
import org.gradle.internal.properties.OutputFilePropertyType
import org.gradle.internal.properties.PropertyValue
import org.gradle.internal.properties.PropertyVisitor
import org.gradle.internal.file.TreeType
import org.gradle.language.jvm.tasks.ProcessResources
import org.gradle.tooling.events.FinishEvent
import org.gradle.tooling.events.OperationCompletionListener
import org.gradle.tooling.events.task.TaskExecutionResult
import org.gradle.tooling.events.task.TaskFailureResult
import org.gradle.tooling.events.task.TaskFinishEvent
import org.gradle.tooling.events.task.TaskSkippedResult
import org.gradle.tooling.events.task.TaskSuccessResult
import java.io.File
import java.io.Serializable
import java.lang.reflect.Modifier
import java.nio.file.FileVisitResult
import java.nio.file.Files
import java.nio.file.LinkOption
import java.nio.file.Path
import java.nio.file.SimpleFileVisitor
import java.nio.file.StandardCopyOption
import java.nio.file.attribute.BasicFileAttributes
import java.nio.file.attribute.FileTime
import java.time.Instant
import java.util.Collections
import java.util.Properties
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.CopyOnWriteArrayList
import kotlin.math.abs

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
 * Public thread-scoped observer for live per-task file, environment variable, and system property reads.
 */
object RewindTaskIoObserver {
    interface Listener {
        fun onFileRead(taskPath: String, path: Path) {}
        fun onFileReadRecord(taskPath: String, path: Path, isDirectory: Boolean) {
            onFileRead(taskPath, path)
        }
        fun onDirEnumeration(taskPath: String, path: Path) {}
        fun onEnvRead(taskPath: String, key: String) {}
        fun onSysPropRead(taskPath: String, key: String) {}
    }

    private val taskStack: ThreadLocal<java.util.ArrayDeque<String>> =
        ThreadLocal.withInitial { java.util.ArrayDeque() }
    private val fileReadsByTask = ConcurrentHashMap<String, MutableSet<Path>>()
    private val fileReadDirFlagsByTask = ConcurrentHashMap<String, ConcurrentHashMap<Path, Boolean>>()
    private val dirEnumerationsByTask = ConcurrentHashMap<String, MutableSet<Path>>()
    private val envReadsByTask = ConcurrentHashMap<String, MutableSet<String>>()
    private val sysPropReadsByTask = ConcurrentHashMap<String, MutableSet<String>>()
    private val listeners = CopyOnWriteArrayList<Listener>()

    fun enterTask(taskPath: String) {
        taskStack.get().addLast(taskPath)
    }

    fun exitTask() {
        val stack = taskStack.get()
        if (!stack.isEmpty()) {
            stack.removeLast()
        }
        if (stack.isEmpty()) taskStack.remove()
    }

    fun currentTask(): String? = taskStack.get().peekLast() ?: run { taskStack.remove(); null }

    fun <T> withTask(taskPath: String, block: () -> T): T {
        enterTask(taskPath)
        try {
            return block()
        } finally {
            exitTask()
        }
    }

    fun recordRead(file: File) {
        recordRead(file.toPath())
    }

    fun recordRead(path: Path) {
        currentTask()?.let { recordRead(it, path) }
    }

    fun recordRead(taskPath: String, path: Path) {
        val norm = normalizeObservedPath(path)
        val isDir = !RewindHermeticityAuditor.hasParentSegment(norm) && Files.isDirectory(norm)
        fileReadsByTask.computeIfAbsent(taskPath) { Collections.synchronizedSet(LinkedHashSet()) }.add(norm)
        fileReadDirFlagsByTask.computeIfAbsent(taskPath) { ConcurrentHashMap() }
            .merge(norm, isDir) { a, b -> a && b }
        for (l in listeners) {
            l.onFileReadRecord(taskPath, norm, isDir)
        }
    }

    fun recordDirEnumeration(dir: File) {
        recordDirEnumeration(dir.toPath())
    }

    fun recordDirEnumeration(path: Path) {
        currentTask()?.let { recordDirEnumeration(it, path) }
    }

    fun recordDirEnumeration(taskPath: String, path: Path) {
        val norm = normalizeObservedPath(path)
        fileReadsByTask.computeIfAbsent(taskPath) { Collections.synchronizedSet(LinkedHashSet()) }.add(norm)
        fileReadDirFlagsByTask.computeIfAbsent(taskPath) { ConcurrentHashMap() }
            .merge(norm, true) { a, b -> a && b }
        dirEnumerationsByTask.computeIfAbsent(taskPath) { Collections.synchronizedSet(LinkedHashSet()) }.add(norm)
        for (l in listeners) {
            l.onFileReadRecord(taskPath, norm, true)
            l.onDirEnumeration(taskPath, norm)
        }
    }

    fun recordEnvRead(key: String) {
        currentTask()?.let { recordEnvRead(it, key) }
    }

    fun recordEnvRead(taskPath: String, key: String) {
        if (key.isEmpty()) return
        envReadsByTask.computeIfAbsent(taskPath) { Collections.synchronizedSet(LinkedHashSet()) }.add(key)
        for (l in listeners) {
            l.onEnvRead(taskPath, key)
        }
    }

    fun recordSysPropRead(key: String) {
        currentTask()?.let { recordSysPropRead(it, key) }
    }

    fun recordSysPropRead(taskPath: String, key: String) {
        if (key.isEmpty()) return
        sysPropReadsByTask.computeIfAbsent(taskPath) { Collections.synchronizedSet(LinkedHashSet()) }.add(key)
        for (l in listeners) {
            l.onSysPropRead(taskPath, key)
        }
    }

    fun observedInputs(): Map<String, Set<Path>> =
        fileReadsByTask.mapValues { (_, set) -> synchronized(set) { set.toSet() } }

    internal fun observedReadDirFlags(): Map<String, Map<Path, Boolean>> =
        fileReadDirFlagsByTask.mapValues { (_, m) -> LinkedHashMap(m) }

    fun observedDirEnumerations(): Map<String, Set<Path>> =
        dirEnumerationsByTask.mapValues { (_, set) -> synchronized(set) { set.toSet() } }

    fun observedEnvReads(): Map<String, Set<String>> =
        envReadsByTask.mapValues { (_, set) -> synchronized(set) { set.toSet() } }

    fun observedSysPropReads(): Map<String, Set<String>> =
        sysPropReadsByTask.mapValues { (_, set) -> synchronized(set) { set.toSet() } }

    fun clear() {
        taskStack.remove()
        fileReadsByTask.clear()
        fileReadDirFlagsByTask.clear()
        dirEnumerationsByTask.clear()
        envReadsByTask.clear()
        sysPropReadsByTask.clear()
    }

    fun addListener(listener: Listener) {
        listeners.addIfAbsent(listener)
    }

    fun removeListener(listener: Listener) {
        listeners.remove(listener)
    }

    private fun normalizeObservedPath(path: Path): Path =
        RewindHermeticityAuditor.resolvePathPreservingSymlinks(path)
}

/**
 * Deterministic SplitMix64 helpers for `-Prewind.workerSeed=N` (`FileTree` ordering and worker metadata).
 */
object RewindWorkerSeedSupport {
    fun seededOrderFiles(files: Iterable<File>, seed: Long): List<File> {
        val list = files.sortedBy { it.invariantSeparatorsPath }.toMutableList()
        val rng = TaskOrderSplitMix64(seed)
        for (i in list.lastIndex downTo 1) {
            val j = rng.nextIntBound(i + 1)
            val tmp = list[i]
            list[i] = list[j]
            list[j] = tmp
        }
        return list
    }

    fun seededFileTreeOrder(fileTree: org.gradle.api.file.FileTree, seed: Long): List<File> =
        seededOrderFiles(fileTree.files, seed)

    fun <T> seededWorkerSubmissionOrder(items: Iterable<T>, seed: Long): List<T> {
        val list = items.toMutableList()
        val rng = TaskOrderSplitMix64(seed)
        for (i in list.lastIndex downTo 1) {
            val j = rng.nextIntBound(i + 1)
            val tmp = list[i]
            list[i] = list[j]
            list[j] = tmp
        }
        return list
    }

    fun workerMetadata(seed: Long): Map<String, String> {
        val rng = TaskOrderSplitMix64(seed)
        val nonce = java.lang.Long.toUnsignedString(rng.nextU64())
        return linkedMapOf(
            "rewind.workerSeed" to seed.toString(),
            "rewind.workerPrng" to "splitmix64",
            "rewind.workerNonce" to nonce
        )
    }
}

/**
 * Re-entrancy-safe `System.getProperties()` wrapper that attributes non-JDK/non-Gradle reads
 * to either the active task in `RewindTaskIoObserver` or the configuration-phase tracker.
 */
internal class RewindTracingProperties(
    val delegate: Properties,
    @Volatile var recordTaskReads: Boolean = false,
    @Volatile var recordConfigReads: Boolean = false,
    private val configReads: MutableSet<String> = Collections.synchronizedSet(LinkedHashSet())
) : Properties() {
    @Volatile private var active = true
    private val inHook = ThreadLocal.withInitial { false }

    private fun disable() {
        active = false
        recordTaskReads = false
        recordConfigReads = false
    }

    fun snapshotConfigReads(): Set<String> = synchronized(configReads) { configReads.toSet() }

    private fun isGradleManagedSysPropProviderCall(): Boolean {
        return StackWalker.getInstance().walk { frames ->
            frames.limit(32).anyMatch { frame ->
                val cls = frame.className
                cls == "org.gradle.api.internal.provider.sources.SystemPropertyValueSource" ||
                    cls.startsWith("org.gradle.api.internal.provider.sources.SystemPropertyValueSource$") ||
                    cls == "org.gradle.api.internal.provider.sources.SystemPropertiesPrefixedByValueSource" ||
                    cls.startsWith("org.gradle.api.internal.provider.sources.SystemPropertiesPrefixedByValueSource$")
            }
        }
    }

    private fun recordKeyIfRelevant(key: String?) {
        if (!active || key == null || inHook.get()) return
        inHook.set(true)
        try {
            if (RewindHermeticityAuditor.isStandardSysPropKey(key)) return
            val activeTask = RewindTaskIoObserver.currentTask()
            if (activeTask != null) {
                if (recordTaskReads) {
                    RewindTaskIoObserver.recordSysPropRead(activeTask, key)
                }
            } else if (recordConfigReads && !isGradleManagedSysPropProviderCall()) {
                configReads.add(key)
            }
        } finally {
            inHook.remove()
        }
    }

    override fun getProperty(key: String): String? {
        recordKeyIfRelevant(key)
        return delegate.getProperty(key)
    }

    override fun getProperty(key: String, defaultValue: String?): String? {
        recordKeyIfRelevant(key)
        return delegate.getProperty(key, defaultValue)
    }

    override fun get(key: Any?): Any? {
        if (key is String) {
            recordKeyIfRelevant(key)
        }
        return delegate[key]
    }

    override fun getOrDefault(key: Any?, defaultValue: Any?): Any? {
        if (key is String) recordKeyIfRelevant(key)
        return delegate.getOrDefault(key, defaultValue)
    }

    override fun forEach(action: java.util.function.BiConsumer<in Any, in Any>) = delegate.forEach(action)
    override fun computeIfAbsent(key: Any, mappingFunction: java.util.function.Function<in Any, out Any>) =
        delegate.computeIfAbsent(key, mappingFunction)
    override fun computeIfPresent(key: Any, remappingFunction: java.util.function.BiFunction<in Any, in Any, out Any?>) =
        delegate.computeIfPresent(key, remappingFunction)
    override fun compute(key: Any, remappingFunction: java.util.function.BiFunction<in Any, in Any?, out Any?>) =
        delegate.compute(key, remappingFunction)
    override fun putIfAbsent(key: Any, value: Any) = delegate.putIfAbsent(key, value)
    override fun replace(key: Any, value: Any) = delegate.replace(key, value)
    override fun replace(key: Any, oldValue: Any, newValue: Any) = delegate.replace(key, oldValue, newValue)
    override fun replaceAll(function: java.util.function.BiFunction<in Any, in Any, out Any>) = delegate.replaceAll(function)
    override fun merge(key: Any, value: Any, remappingFunction: java.util.function.BiFunction<in Any, in Any, out Any?>) =
        delegate.merge(key, value, remappingFunction)
    override fun remove(key: Any?, value: Any?) = delegate.remove(key, value)
    public override fun clone(): Any = delegate.clone()
    override fun load(reader: java.io.Reader) = delegate.load(reader)
    override fun load(input: java.io.InputStream) = delegate.load(input)
    override fun loadFromXML(input: java.io.InputStream) = delegate.loadFromXML(input)
    @Suppress("DEPRECATION")
    override fun save(out: java.io.OutputStream, comments: String?) = delegate.save(out, comments)

    override fun setProperty(key: String?, value: String?): Any? = delegate.setProperty(key, value)
    override fun put(key: Any?, value: Any?): Any? = delegate.put(key, value)
    override fun putAll(from: Map<out Any?, Any?>) = delegate.putAll(from)
    override fun remove(key: Any?): Any? = delegate.remove(key)
    override fun clear() = delegate.clear()
    override fun containsKey(key: Any?): Boolean = delegate.containsKey(key)
    override fun containsValue(value: Any?): Boolean = delegate.containsValue(value)
    override fun contains(value: Any?): Boolean = delegate.contains(value)
    override val size: Int get() = delegate.size
    override fun isEmpty(): Boolean = delegate.isEmpty()
    override fun keys(): java.util.Enumeration<Any> = delegate.keys()
    override fun elements(): java.util.Enumeration<Any> = delegate.elements()
    override val keys: MutableSet<Any> get() = delegate.keys
    override val values: MutableCollection<Any> get() = delegate.values
    override val entries: MutableSet<MutableMap.MutableEntry<Any, Any>> get() = delegate.entries
    override fun propertyNames(): java.util.Enumeration<*> = delegate.propertyNames()
    override fun stringPropertyNames(): MutableSet<String> = delegate.stringPropertyNames()
    override fun store(out: java.io.OutputStream?, comments: String?) = delegate.store(out, comments)
    override fun store(writer: java.io.Writer?, comments: String?) = delegate.store(writer, comments)
    override fun storeToXML(os: java.io.OutputStream?, comment: String?) = delegate.storeToXML(os, comment)
    override fun storeToXML(os: java.io.OutputStream?, comment: String?, encoding: String?) =
        delegate.storeToXML(os, comment, encoding)
    override fun storeToXML(os: java.io.OutputStream?, comment: String?, charset: java.nio.charset.Charset?) =
        delegate.storeToXML(os, comment, charset)
    override fun list(out: java.io.PrintStream?) = delegate.list(out)
    override fun list(out: java.io.PrintWriter?) = delegate.list(out)
    override fun equals(other: Any?): Boolean = delegate == other
    override fun hashCode(): Int = delegate.hashCode()
    override fun toString(): String = delegate.toString()

    companion object {
        private val lock = Any()
        @Volatile
        private var activeWrapper: RewindTracingProperties? = null

        fun activeInstance(): RewindTracingProperties? = activeWrapper

        fun install(
            recordTaskReads: Boolean = false,
            recordConfigReads: Boolean = false
        ): RewindTracingProperties {
            synchronized(lock) {
                val current = System.getProperties()
                if (current is RewindTracingProperties && current.active) {
                    if (recordTaskReads) current.recordTaskReads = true
                    if (recordConfigReads) current.recordConfigReads = true
                    activeWrapper = current
                    return current
                }
                activeWrapper?.disable()
                val wrapper = RewindTracingProperties(
                    delegate = current,
                    recordTaskReads = recordTaskReads,
                    recordConfigReads = recordConfigReads
                )
                System.setProperties(wrapper)
                activeWrapper = wrapper
                return wrapper
            }
        }

        fun restoreIfInstalled(wrapper: RewindTracingProperties?) {
            val target = wrapper ?: activeWrapper ?: return
            synchronized(lock) {
                target.disable()
                // Unwind nested tracing wrappers together. A foreign wrapper may own
                // independent mutations, so leave it in place with tracing disabled.
                val current = System.getProperties()
                val chain = generateSequence(current as? RewindTracingProperties) {
                    it.delegate as? RewindTracingProperties
                }.toList()
                if (chain.any { it === target }) {
                    for (layer in chain) {
                        layer.disable()
                        if (activeWrapper === layer) activeWrapper = null
                        if (layer === target) break
                    }
                    var original = target.delegate
                    while (original is RewindTracingProperties && !original.active) original = original.delegate
                    System.setProperties(original)
                }
                if (activeWrapper === target) activeWrapper = null
            }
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
        val errorSummary: String?,
        val orderEnforced: Boolean = true,
        val buildPassed: Boolean = passed,
        val orderViolations: List<String> = emptyList(),
        val seedOrderNotEnforcedReason: String? = null
    )

    internal data class OrderDependentSummary(
        val passedSeeds: List<Long>,
        val failedSeeds: List<Long>,
        val flaky: Boolean,
        val conflictingTaskPairs: List<RewindCheckBuildTask.ConflictingTaskPair>,
        val runs: List<OrderRunRecord>,
        val unenforcedSeeds: List<Long> = emptyList()
    )

    internal data class TaskIoManifestEntry(
        val taskPath: String,
        val didWork: Boolean,
        val skipped: Boolean,
        val isTestTask: Boolean,
        val hasActions: Boolean,
        val inputProperties: Map<String, String>,
        val inputFiles: Map<String, String>,
        val outputFiles: Map<String, String>,
        val dependsOn: List<String> = emptyList(),
        val outputDirs: List<String> = emptyList(),
        val inputDirs: List<String> = emptyList(),
        val emptyInputDirs: List<String> = emptyList()
    )

    internal data class FileStamp(
        val size: Long,
        val lastModifiedMillis: Long,
        val contentSha256: String?,
        val changeTime: Instant? = null,
        val fileKey: Any? = null
    ) {
        override fun equals(other: Any?): Boolean {
            if (this === other) return true
            if (other !is FileStamp) return false
            if (size != other.size || lastModifiedMillis != other.lastModifiedMillis || contentSha256 != other.contentSha256) {
                return false
            }
            if (contentSha256 == null) {
                return changeTime == other.changeTime && fileKey == other.fileKey
            }
            return true
        }

        override fun hashCode(): Int {
            var result = size.hashCode()
            result = 31 * result + lastModifiedMillis.hashCode()
            result = 31 * result + (contentSha256?.hashCode() ?: 0)
            if (contentSha256 == null) {
                result = 31 * result + (changeTime?.hashCode() ?: 0)
                result = 31 * result + (fileKey?.hashCode() ?: 0)
            }
            return result
        }
    }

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

    internal data class UndeclaredInputFinding(
        val kind: String,
        val taskPath: String,
        val inputPath: String? = null,
        val propertyKey: String? = null,
        val executable: String? = null,
        val severity: String = "error",
        val detail: String,
        val remediation: String
    )

    internal data class ConfigIoFinding(
        val kind: String,
        val severity: String = "error",
        val projectPath: String,
        val taskPath: String? = null,
        val propertyKey: String? = null,
        val matchedKind: String? = null,
        val source: String,
        val detail: String,
        val remediation: String
    )

    internal data class SerializedInputSnapshot(
        val lexicalPath: String,
        val resolvedPath: String,
        val canonicalPath: String,
        val isRegularFile: Boolean
    )

    internal data class SerializedPatternLayer(
        val includes: List<String> = emptyList(),
        val excludes: List<String> = emptyList(),
        val caseSensitive: Boolean = true
    )

    internal data class SerializedInputTreeSpec(
        val lexicalDir: String,
        val resolvedDir: String,
        val canonicalDir: String,
        val layers: List<SerializedPatternLayer> = emptyList()
    )

    internal data class SerializedInputRoot(
        val lexicalPath: String,
        val resolvedPath: String,
        val canonicalPath: String
    )

    internal data class SerializedTaskMetadata(
        val taskPath: String,
        val hasActions: Boolean,
        val isTest: Boolean,
        val isExcludedBuiltin: Boolean,
        val predecessors: List<String>,
        val declaredInputs: List<String>,
        val declaredOutputs: List<String>,
        val classpathRoots: List<String>,
        val tempDirPath: String?,
        val inputPropKeys: List<String>,
        val emptyInputDirs: List<String> = emptyList(),
        val capturedMatchedInputs: List<SerializedInputSnapshot> = emptyList(),
        val inputTreeSpecs: List<SerializedInputTreeSpec> = emptyList(),
        val pendingFileRoots: List<SerializedInputRoot> = emptyList(),
        val pendingCollectionRoots: List<SerializedInputRoot> = emptyList(),
        val executableRaw: String? = null,
        val workingDirPath: String? = null,
        val resolvedExecutablePath: String? = null
    )

    internal data class CapturedEffectiveFile(
        val lexicalPath: Path,
        val resolvedPath: Path,
        val canonicalPath: Path,
        val isRegularFile: Boolean
    )

    internal data class CapturedEmptyDir(
        val lexicalPath: Path,
        val canonicalPath: Path
    )

    internal data class CapturedInputTreeSpec(
        val lexicalDir: Path,
        val resolvedDir: Path,
        val canonicalDir: Path,
        val layers: List<SerializedPatternLayer> = emptyList()
    )

    internal data class CapturedInputRoot(
        val lexicalPath: Path,
        val resolvedPath: Path,
        val canonicalPath: Path
    )

    internal data class EffectiveTaskInputs(
        val matchedFiles: List<CapturedEffectiveFile>,
        val emptyInputDirs: Set<CapturedEmptyDir>,
        val inputTreeSpecs: List<CapturedInputTreeSpec> = emptyList(),
        val pendingFileRoots: List<CapturedInputRoot> = emptyList(),
        val pendingCollectionRoots: List<CapturedInputRoot> = emptyList()
    )

    internal data class EffectiveInputFileSnapshot(
        val key: String,
        val insideRoot: Boolean,
        val file: File,
        val canonicalPath: Path
    )

    internal data class PreExecutionManifestSnapshot(
        val taskPath: String,
        val isTestTask: Boolean,
        val hasActions: Boolean,
        val inputProperties: Map<String, String>,
        val inputFiles: Map<String, String>,
        val emptyInputDirs: List<String>,
        val dependsOn: List<String>
    )

    internal fun hasParentSegment(path: Path): Boolean {
        for (i in 0 until path.nameCount) {
            if (path.getName(i).toString() == "..") {
                return true
            }
        }
        return false
    }

    internal fun resolvePathPreservingSymlinks(path: Path): Path {
        runCatching { return path.toRealPath() }
        val abs = path.toAbsolutePath()
        val root = abs.root ?: return abs
        var cur = root
        var unresolvedSegment = false
        val unresolvedSuffix = mutableListOf<String>()
        for (i in 0 until abs.nameCount) {
            val part = abs.getName(i).toString()
            if (part.isEmpty() || part == ".") continue
            if (unresolvedSegment) {
                unresolvedSuffix.add(part)
                continue
            }
            if (part == "..") {
                if (Files.isSymbolicLink(cur)) {
                    unresolvedSegment = true
                    unresolvedSuffix.add(part)
                } else {
                    cur = cur.parent ?: root
                }
                continue
            }
            val next = cur.resolve(part)
            if (Files.isSymbolicLink(next)) {
                val real = runCatching { next.toRealPath() }.getOrNull()
                if (real != null) {
                    cur = real
                } else {
                    unresolvedSegment = true
                    cur = next
                }
            } else if (Files.exists(next, LinkOption.NOFOLLOW_LINKS)) {
                cur = runCatching { next.toRealPath() }.getOrElse { next }
            } else {
                // Missing path component cannot safely collapse a following '..' lexically.
                unresolvedSegment = true
                cur = next
            }
        }
        for (part in unresolvedSuffix) {
            cur = cur.resolve(part)
        }
        return cur
    }

    private fun resolveNormalizedPath(raw: String, rootDir: File): Path {
        val f = File(raw).let { if (it.isAbsolute) it else File(rootDir, raw) }
        return resolvePathPreservingSymlinks(f.toPath())
    }

    private fun canonicalizePath(path: Path): Path =
        resolvePathPreservingSymlinks(path)

    private fun isBuiltinExcludedTask(task: Task): Boolean =
        task is AbstractCompile ||
            task is AbstractArchiveTask ||
            task is AbstractCopyTask ||
            task is Test ||
            task is Javadoc ||
            task is Delete ||
            task is Wrapper ||
            task is AbstractExecTask<*> ||
            task is JavaExec ||
            task is AbstractReportTask

    internal fun captureSerializedTaskGraph(
        taskGraph: TaskExecutionGraph,
        rootDir: File,
        syntheticMustRunAfter: Map<String, Set<String>> = emptyMap()
    ): String {
        val tasks = taskGraph.allTasks
        if (tasks.isEmpty()) return "[]"

        val allPaths = tasks.mapTo(HashSet()) { it.path }
        val fullPreds = LinkedHashMap<String, MutableSet<String>>(tasks.size)
        for (t in tasks) {
            fullPreds[t.path] = linkedSetOf()
        }
        for (t in tasks) {
            val preds = fullPreds.getValue(t.path)
            val syntheticForTask = syntheticMustRunAfter[t.path].orEmpty()
            val graphDeps = runCatching { taskGraph.getDependencies(t) }.getOrDefault(emptySet())
            val softDeps = runCatching { t.shouldRunAfter.getDependencies(t) }.getOrDefault(emptySet())
            val softPaths = softDeps.mapTo(HashSet()) { it.path }
            for (d in graphDeps) {
                if (d.path != t.path && d.path in allPaths && d.path !in softPaths && d.path !in syntheticForTask) {
                    preds.add(d.path)
                }
            }
            val directDeps = runCatching { t.taskDependencies.getDependencies(t) }.getOrDefault(emptySet())
            val inputDeps = runCatching { t.inputs.files.buildDependencies.getDependencies(t) }.getOrDefault(emptySet())
            val cpDeps = when (t) {
                is AbstractCompile -> runCatching { t.classpath.buildDependencies.getDependencies(t) }.getOrDefault(emptySet())
                is Test -> runCatching { t.classpath.buildDependencies.getDependencies(t) }.getOrDefault(emptySet())
                is JavaExec -> runCatching { t.classpath.buildDependencies.getDependencies(t) }.getOrDefault(emptySet())
                else -> emptySet()
            }
            val mra = runCatching { t.mustRunAfter.getDependencies(t) }.getOrDefault(emptySet())
                .filter { it.path !in syntheticForTask }
            for (d in directDeps + inputDeps + cpDeps + mra) {
                if (d.path != t.path && d.path in allPaths) {
                    preds.add(d.path)
                }
            }
        }
        for (t in tasks) {
            val finals = runCatching { t.finalizedBy.getDependencies(t) }.getOrDefault(emptySet())
            for (f in finals) {
                if (f.path != t.path && f.path in allPaths && !reachesNode(fullPreds, t.path, f.path)) {
                    fullPreds.getValue(f.path).add(t.path)
                }
            }
        }

        val rootPath = rootDir.canonicalFile.toPath().normalize()
        val knownDeclaredOutputDirs = collectKnownDeclaredOutputDirPaths(tasks)
        val nodes = tasks.sortedBy { it.path }.map { t ->
            val effectiveInputs = collectEffectiveTaskInputs(t, knownDeclaredOutputDirs)
            val declaredInputs = (
                effectiveInputs.matchedFiles.map { it.canonicalPath.toString() } +
                    effectiveInputs.pendingFileRoots.map { it.canonicalPath.toString() }
                ).distinct()
                .sorted()
            val capturedMatchedInputs = effectiveInputs.matchedFiles
                .map {
                    SerializedInputSnapshot(
                        lexicalPath = it.lexicalPath.toString(),
                        resolvedPath = it.resolvedPath.toString(),
                        canonicalPath = it.canonicalPath.toString(),
                        isRegularFile = it.isRegularFile
                    )
                }
                .distinct()
            val inputTreeSpecs = effectiveInputs.inputTreeSpecs
                .map { spec ->
                    SerializedInputTreeSpec(
                        lexicalDir = spec.lexicalDir.toString(),
                        resolvedDir = spec.resolvedDir.toString(),
                        canonicalDir = spec.canonicalDir.toString(),
                        layers = spec.layers
                    )
                }
                .distinct()
            val pendingFileRoots = effectiveInputs.pendingFileRoots
                .map { r ->
                    SerializedInputRoot(
                        lexicalPath = r.lexicalPath.toString(),
                        resolvedPath = r.resolvedPath.toString(),
                        canonicalPath = r.canonicalPath.toString()
                    )
                }
                .distinct()
            val pendingCollectionRoots = effectiveInputs.pendingCollectionRoots
                .map { r ->
                    SerializedInputRoot(
                        lexicalPath = r.lexicalPath.toString(),
                        resolvedPath = r.resolvedPath.toString(),
                        canonicalPath = r.canonicalPath.toString()
                    )
                }
                .distinct()
            val emptyInputDirs = collectFormattedDirectoryPaths(
                effectiveInputs.emptyInputDirs,
                rootDir,
                rootPath
            ).toList()
            val declaredOutputs = runCatching { t.outputs.files.files }.getOrDefault(emptySet())
                .map { it.canonicalFile.toPath().normalize().toString() }
                .distinct()
                .sorted()
            val classpathRoots = when (t) {
                is AbstractCompile -> runCatching { t.classpath.files }.getOrDefault(emptySet())
                is Test -> runCatching { t.classpath.files }.getOrDefault(emptySet())
                is JavaExec -> runCatching { t.classpath.files }.getOrDefault(emptySet())
                else -> emptySet()
            }.map { it.canonicalFile.toPath().normalize().toString() }
                .distinct()
                .sorted()
            val tempDirPath = runCatching { t.temporaryDir.canonicalFile.toPath().normalize().toString() }.getOrNull()
            val inputPropKeys = runCatching { t.inputs.properties.keys.toList().sorted() }.getOrDefault(emptyList())
            val executableRaw = if (t is AbstractExecTask<*> && t !is JavaExec) {
                runCatching {
                    t.executable?.takeIf { it.isNotBlank() }
                        ?: t.commandLine.firstOrNull()?.toString()?.takeIf { it.isNotBlank() }
                }.getOrNull()
            } else {
                null
            }
            val workingDirPath = if (t is AbstractExecTask<*> && t !is JavaExec) {
                runCatching { t.workingDir.canonicalFile.toPath().normalize().toString() }.getOrNull()
            } else {
                null
            }
            val resolvedExecutablePath = if (executableRaw != null) {
                val wd = workingDirPath?.let(::File) ?: rootDir
                resolveExecutableFile(executableRaw, wd)?.let { exeFile ->
                    runCatching { exeFile.canonicalFile.toPath().normalize().toString() }.getOrNull()
                }
            } else {
                null
            }

            SerializedTaskMetadata(
                taskPath = t.path,
                hasActions = t.actions.isNotEmpty(),
                isTest = t is Test,
                isExcludedBuiltin = isBuiltinExcludedTask(t),
                predecessors = fullPreds.getValue(t.path).toList().sorted(),
                declaredInputs = declaredInputs,
                declaredOutputs = declaredOutputs,
                classpathRoots = classpathRoots,
                tempDirPath = tempDirPath,
                inputPropKeys = inputPropKeys,
                emptyInputDirs = emptyInputDirs,
                capturedMatchedInputs = capturedMatchedInputs,
                inputTreeSpecs = inputTreeSpecs,
                pendingFileRoots = pendingFileRoots,
                pendingCollectionRoots = pendingCollectionRoots,
                executableRaw = executableRaw,
                workingDirPath = workingDirPath,
                resolvedExecutablePath = resolvedExecutablePath
            )
        }
        return serializeSerializedTaskGraph(nodes)
    }

    internal fun serializeSerializedTaskGraph(nodes: List<SerializedTaskMetadata>): String {
        val list = nodes.map { n ->
            linkedMapOf<String, Any?>(
                "taskPath" to n.taskPath,
                "hasActions" to n.hasActions,
                "isTest" to n.isTest,
                "isExcludedBuiltin" to n.isExcludedBuiltin,
                "predecessors" to n.predecessors,
                "declaredInputs" to n.declaredInputs,
                "declaredOutputs" to n.declaredOutputs,
                "classpathRoots" to n.classpathRoots,
                "tempDirPath" to n.tempDirPath,
                "inputPropKeys" to n.inputPropKeys,
                "emptyInputDirs" to n.emptyInputDirs,
                "capturedMatchedInputs" to n.capturedMatchedInputs.map { snap ->
                    linkedMapOf<String, Any?>(
                        "lexicalPath" to snap.lexicalPath,
                        "resolvedPath" to snap.resolvedPath,
                        "canonicalPath" to snap.canonicalPath,
                        "isRegularFile" to snap.isRegularFile
                    )
                },
                "inputTreeSpecs" to n.inputTreeSpecs.map { spec ->
                    linkedMapOf<String, Any?>(
                        "lexicalDir" to spec.lexicalDir,
                        "resolvedDir" to spec.resolvedDir,
                        "canonicalDir" to spec.canonicalDir,
                        "layers" to spec.layers.map { layer ->
                            linkedMapOf<String, Any?>(
                                "includes" to layer.includes,
                                "excludes" to layer.excludes,
                                "caseSensitive" to layer.caseSensitive
                            )
                        }
                    )
                },
                "pendingFileRoots" to n.pendingFileRoots.map { r ->
                    linkedMapOf<String, Any?>(
                        "lexicalPath" to r.lexicalPath,
                        "resolvedPath" to r.resolvedPath,
                        "canonicalPath" to r.canonicalPath
                    )
                },
                "pendingCollectionRoots" to n.pendingCollectionRoots.map { r ->
                    linkedMapOf<String, Any?>(
                        "lexicalPath" to r.lexicalPath,
                        "resolvedPath" to r.resolvedPath,
                        "canonicalPath" to r.canonicalPath
                    )
                },
                "executableRaw" to n.executableRaw,
                "workingDirPath" to n.workingDirPath,
                "resolvedExecutablePath" to n.resolvedExecutablePath
            )
        }
        return RewindJson.write(list)
    }

    internal fun parseSerializedTaskGraph(rawJson: String): List<SerializedTaskMetadata> {
        if (rawJson.isBlank()) return emptyList()
        val parsed = RewindJson.parse(rawJson)
        val arr = when (parsed) {
            is List<*> -> parsed
            is Map<*, *> -> RewindJson.asArray(parsed["tasks"])
            else -> emptyList()
        }
        fun parseInputRoots(raw: Any?): List<SerializedInputRoot> =
            RewindJson.asArray(raw).mapNotNull mapRoots@{ rawRoot ->
                val rootObj = rawRoot as? Map<*, *> ?: return@mapRoots null
                val lex = RewindJson.asString(rootObj["lexicalPath"])?.takeIf { it.isNotBlank() }
                    ?: return@mapRoots null
                val resolved = RewindJson.asString(rootObj["resolvedPath"])?.takeIf { it.isNotBlank() } ?: lex
                val canon = RewindJson.asString(rootObj["canonicalPath"])?.takeIf { it.isNotBlank() } ?: resolved
                SerializedInputRoot(
                    lexicalPath = lex,
                    resolvedPath = resolved,
                    canonicalPath = canon
                )
            }
        return arr.mapNotNull { item ->
            val obj = item as? Map<*, *> ?: return@mapNotNull null
            val taskPath = RewindJson.asString(obj["taskPath"])?.takeIf { it.isNotBlank() }
                ?: return@mapNotNull null
            val capturedMatchedInputs = RewindJson.asArray(obj["capturedMatchedInputs"]).mapNotNull mapSnaps@{ rawSnap ->
                val snapObj = rawSnap as? Map<*, *> ?: return@mapSnaps null
                val lex = RewindJson.asString(snapObj["lexicalPath"])?.takeIf { it.isNotBlank() }
                    ?: return@mapSnaps null
                val resolved = RewindJson.asString(snapObj["resolvedPath"])?.takeIf { it.isNotBlank() } ?: lex
                val canon = RewindJson.asString(snapObj["canonicalPath"])?.takeIf { it.isNotBlank() } ?: resolved
                SerializedInputSnapshot(
                    lexicalPath = lex,
                    resolvedPath = resolved,
                    canonicalPath = canon,
                    isRegularFile = RewindJson.asBoolean(snapObj["isRegularFile"], default = true)
                )
            }
            val inputTreeSpecs = RewindJson.asArray(obj["inputTreeSpecs"]).mapNotNull mapTrees@{ rawTree ->
                val treeObj = rawTree as? Map<*, *> ?: return@mapTrees null
                val lexDir = RewindJson.asString(treeObj["lexicalDir"])?.takeIf { it.isNotBlank() }
                    ?: return@mapTrees null
                val resolvedDir = RewindJson.asString(treeObj["resolvedDir"])?.takeIf { it.isNotBlank() } ?: lexDir
                val canonDir = RewindJson.asString(treeObj["canonicalDir"])?.takeIf { it.isNotBlank() } ?: resolvedDir
                val layers = RewindJson.asArray(treeObj["layers"]).mapNotNull mapLayers@{ rawLayer ->
                    val layerObj = rawLayer as? Map<*, *> ?: return@mapLayers null
                    SerializedPatternLayer(
                        includes = RewindJson.asStringList(layerObj["includes"]),
                        excludes = RewindJson.asStringList(layerObj["excludes"]),
                        caseSensitive = RewindJson.asBoolean(layerObj["caseSensitive"], default = true)
                    )
                }
                SerializedInputTreeSpec(
                    lexicalDir = lexDir,
                    resolvedDir = resolvedDir,
                    canonicalDir = canonDir,
                    layers = layers
                )
            }
            SerializedTaskMetadata(
                taskPath = taskPath,
                hasActions = RewindJson.asBoolean(obj["hasActions"], default = true),
                isTest = RewindJson.asBoolean(obj["isTest"], default = false),
                isExcludedBuiltin = RewindJson.asBoolean(obj["isExcludedBuiltin"], default = false),
                predecessors = RewindJson.asStringList(obj["predecessors"]),
                declaredInputs = RewindJson.asStringList(obj["declaredInputs"]),
                declaredOutputs = RewindJson.asStringList(obj["declaredOutputs"]),
                classpathRoots = RewindJson.asStringList(obj["classpathRoots"]),
                tempDirPath = RewindJson.asString(obj["tempDirPath"]),
                inputPropKeys = RewindJson.asStringList(obj["inputPropKeys"]),
                emptyInputDirs = RewindJson.asStringList(obj["emptyInputDirs"]),
                capturedMatchedInputs = capturedMatchedInputs,
                inputTreeSpecs = inputTreeSpecs,
                pendingFileRoots = parseInputRoots(obj["pendingFileRoots"]),
                pendingCollectionRoots = parseInputRoots(obj["pendingCollectionRoots"]),
                executableRaw = RewindJson.asString(obj["executableRaw"]),
                workingDirPath = RewindJson.asString(obj["workingDirPath"]),
                resolvedExecutablePath = RewindJson.asString(obj["resolvedExecutablePath"])
            )
        }
    }

    private val NON_EXECUTED_TASK_OUTCOMES = setOf("SKIPPED", "UP-TO-DATE", "FROM-CACHE", "NO-SOURCE")

    private fun alignKnownRootPrefix(
        path: Path,
        rootLex: Path?,
        rootPath: Path,
        userHomeLex: Path?,
        userHomePath: Path?
    ): Path {
        val abs = if (path.isAbsolute) path else rootPath.resolve(path)
        val effective = if (hasParentSegment(abs)) abs else abs.normalize()
        if (rootLex != null && rootLex != rootPath && effective.startsWith(rootLex)) {
            val suffix = rootLex.relativize(effective)
            return if (hasParentSegment(suffix)) rootPath.resolve(suffix) else rootPath.resolve(suffix).normalize()
        }
        val rootPathStr = rootPath.toString()
        if (rootPathStr.startsWith("/private/var/") || rootPathStr.startsWith("/private/tmp/")) {
            val nonPrivateRoot = File(rootPathStr.removePrefix("/private")).toPath()
            if (effective.startsWith(nonPrivateRoot)) {
                val suffix = nonPrivateRoot.relativize(effective)
                return if (hasParentSegment(suffix)) rootPath.resolve(suffix) else rootPath.resolve(suffix).normalize()
            }
        }
        if (userHomeLex != null && userHomePath != null && userHomeLex != userHomePath && effective.startsWith(userHomeLex)) {
            val suffix = userHomeLex.relativize(effective)
            return if (hasParentSegment(suffix)) userHomePath.resolve(suffix) else userHomePath.resolve(suffix).normalize()
        }
        return effective
    }

    private fun preserveObservedReadPath(
        path: Path,
        rootLex: Path?,
        rootPath: Path,
        userHomeLex: Path?,
        userHomePath: Path?
    ): Path {
        val effective = if (hasParentSegment(path)) path else path.normalize()
        return alignKnownRootPrefix(effective, rootLex, rootPath, userHomeLex, userHomePath)
    }

    private fun stringToPreservedPath(
        raw: String,
        rootDir: File,
        rootLex: Path?,
        rootPath: Path,
        userHomeLex: Path?,
        userHomePath: Path?
    ): Path {
        val f = File(raw).let { if (it.isAbsolute) it else File(rootDir, raw) }
        return alignKnownRootPrefix(f.toPath(), rootLex, rootPath, userHomeLex, userHomePath)
    }

    internal fun analyzeSerializedTaskGraphOverlaps(
        nodes: List<SerializedTaskMetadata>,
        rootDir: File,
        observedInputs: Map<String, Set<Path>> = emptyMap(),
        observedOutputs: Map<String, Set<Path>> = emptyMap()
    ): List<TaskOverlapFinding> {
        val activeNodes = nodes.filter { it.hasActions }.sortedBy { it.taskPath }
        if (activeNodes.isEmpty()) return emptyList()

        val rootPath = rootDir.canonicalFile.toPath().normalize()
        val rootLex = lexicalizePreservingSymlinks(rootDir.toPath())
        val userHomeRaw = System.getProperty("user.home")?.trim()?.takeIf { it.isNotEmpty() }
        val userHomeLex = userHomeRaw?.let { lexicalizePreservingSymlinks(File(it).toPath()) }
        val userHomePath = userHomeRaw?.let { runCatching { File(it).canonicalFile.toPath().normalize() }.getOrNull() }
        val allPaths = nodes.mapTo(HashSet()) { it.taskPath }
        val fullPreds = LinkedHashMap<String, MutableSet<String>>(nodes.size)
        for (n in nodes) {
            fullPreds[n.taskPath] = linkedSetOf()
        }
        for (n in nodes) {
            val preds = fullPreds.getValue(n.taskPath)
            for (p in n.predecessors) {
                if (p != n.taskPath && p in allPaths) {
                    preds.add(p)
                }
            }
        }

        val ancestors = HashMap<String, Set<String>>(activeNodes.size)
        val taskInputs = LinkedHashMap<String, List<Path>>(activeNodes.size)
        val taskOutputs = LinkedHashMap<String, List<Path>>(activeNodes.size)
        for (n in activeNodes) {
            ancestors[n.taskPath] = collectAncestors(fullPreds, n.taskPath)
            val inSet = LinkedHashSet<Path>()
            if (n.capturedMatchedInputs.isNotEmpty() ||
                n.pendingFileRoots.isNotEmpty() ||
                n.pendingCollectionRoots.isNotEmpty() ||
                n.inputTreeSpecs.isNotEmpty()
            ) {
                for (snap in n.capturedMatchedInputs) {
                    inSet.add(stringToPreservedPath(snap.canonicalPath, rootDir, rootLex, rootPath, userHomeLex, userHomePath))
                }
                for (r in n.pendingFileRoots) {
                    inSet.add(stringToPreservedPath(r.canonicalPath, rootDir, rootLex, rootPath, userHomeLex, userHomePath))
                }
                for (r in n.pendingCollectionRoots) {
                    inSet.add(stringToPreservedPath(r.canonicalPath, rootDir, rootLex, rootPath, userHomeLex, userHomePath))
                }
                for (spec in n.inputTreeSpecs) {
                    inSet.add(stringToPreservedPath(spec.canonicalDir, rootDir, rootLex, rootPath, userHomeLex, userHomePath))
                }
            } else {
                n.declaredInputs.forEach {
                    inSet.add(stringToPreservedPath(it, rootDir, rootLex, rootPath, userHomeLex, userHomePath))
                }
            }
            n.emptyInputDirs.forEach {
                inSet.add(stringToPreservedPath(it, rootDir, rootLex, rootPath, userHomeLex, userHomePath))
            }
            observedInputs[n.taskPath].orEmpty().forEach {
                inSet.add(preserveObservedReadPath(it, rootLex, rootPath, userHomeLex, userHomePath))
            }
            taskInputs[n.taskPath] = inSet.toList()

            val outSet = LinkedHashSet<Path>()
            n.declaredOutputs.forEach {
                outSet.add(stringToPreservedPath(it, rootDir, rootLex, rootPath, userHomeLex, userHomePath))
            }
            observedOutputs[n.taskPath].orEmpty().forEach {
                outSet.add(preserveObservedReadPath(it, rootLex, rootPath, userHomeLex, userHomePath))
            }
            taskOutputs[n.taskPath] = outSet.toList()
        }

        return computeTaskOverlapFindings(
            activeTaskPaths = activeNodes.map { it.taskPath },
            ancestors = ancestors,
            taskInputs = taskInputs,
            taskOutputs = taskOutputs,
            rootPath = rootPath
        )
    }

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

    private fun lexicalizePreservingSymlinks(path: Path): Path {
        val abs = path.toAbsolutePath()
        if (!hasParentSegment(abs)) {
            return abs.normalize()
        }
        val root = abs.root ?: return abs
        var cur = root
        var unresolved = false
        val suffix = mutableListOf<String>()
        for (i in 0 until abs.nameCount) {
            val part = abs.getName(i).toString()
            if (part.isEmpty() || part == ".") continue
            if (unresolved) {
                suffix.add(part)
                continue
            }
            if (part == "..") {
                if (Files.isSymbolicLink(cur)) {
                    val realParent = runCatching { cur.toRealPath().parent }.getOrNull()
                    if (realParent != null) {
                        cur = realParent
                    } else {
                        unresolved = true
                        suffix.add(part)
                    }
                } else {
                    cur = cur.parent ?: root
                }
            } else {
                cur = cur.resolve(part)
            }
        }
        for (part in suffix) {
            cur = cur.resolve(part)
        }
        return cur
    }

    internal fun displayPathPreservingSymlinks(
        lexicalPath: Path,
        rootDir: File,
        rootPath: Path
    ): Pair<String, Boolean> {
        val lex = lexicalizePreservingSymlinks(lexicalPath)
        if (lex.startsWith(rootPath)) {
            return displayPath(lex, rootPath) to true
        }
        val rootLex = lexicalizePreservingSymlinks(rootDir.toPath())
        if (lex.startsWith(rootLex)) {
            return displayPath(lex, rootLex) to true
        }
        var anc: Path? = lex
        val trailing = mutableListOf<String>()
        while (anc != null && anc.nameCount > 0) {
            val curAnc = anc
            val realAnc = runCatching { curAnc.toRealPath() }.getOrNull()
            if (realAnc == rootPath) {
                val rel = if (trailing.isEmpty()) "." else trailing.asReversed().joinToString("/")
                return rel to true
            }
            curAnc.fileName?.let { trailing.add(it.toString()) }
            anc = curAnc.parent
        }
        return lex.toString().replace(File.separatorChar, '/') to false
    }

    internal fun displayPathPreservingSymlinks(
        file: File,
        rootDir: File,
        rootPath: Path
    ): Pair<String, Boolean> = displayPathPreservingSymlinks(file.toPath(), rootDir, rootPath)

    internal fun displayPath(path: Path, rootPath: Path): String {
        val normRoot = rootPath.normalize()
        val effective = if (hasParentSegment(path)) path else path.normalize()
        return if (effective.startsWith(normRoot)) {
            if (hasParentSegment(effective)) {
                // Path.relativize() lexically collapses '..'; slice suffix directly when '..' is present.
                val parts = (normRoot.nameCount until effective.nameCount).map {
                    effective.getName(it).toString()
                }
                if (parts.isEmpty()) "." else parts.joinToString("/")
            } else {
                val rel = normRoot.relativize(effective).toString().replace(File.separatorChar, '/')
                if (rel.isEmpty()) "." else rel
            }
        } else {
            effective.toString().replace(File.separatorChar, '/')
        }
    }

    internal fun analyzeTaskGraphOverlaps(
        tasks: List<Task>,
        rootDir: File,
        observedInputs: Map<String, Set<Path>> = emptyMap(),
        observedOutputs: Map<String, Set<Path>> = emptyMap(),
        precomputedPredecessors: Map<String, Set<String>> = emptyMap(),
        syntheticMustRunAfter: Map<String, Set<String>> = emptyMap()
    ): List<TaskOverlapFinding> {
        val activeTasks = tasks.filter { it.actions.isNotEmpty() }.sortedBy { it.path }
        if (activeTasks.isEmpty()) return emptyList()

        val rootPath = rootDir.canonicalFile.toPath().normalize()
        val byPath = activeTasks.associateBy { it.path }

        // Collect hard ordering edges ONLY (never shouldRunAfter or Rewind's synthetic mustRunAfter!)
        val predecessors = LinkedHashMap<String, MutableSet<String>>(activeTasks.size)
        for (t in activeTasks) {
            predecessors[t.path] = linkedSetOf()
        }
        for (t in tasks) {
            val preds = predecessors[t.path] ?: continue
            val syntheticForTask = syntheticMustRunAfter[t.path].orEmpty()
            val deps = runCatching { t.taskDependencies.getDependencies(t) }.getOrDefault(emptySet())
            val inputDeps = runCatching { t.inputs.files.buildDependencies.getDependencies(t) }.getOrDefault(emptySet())
            val compileDeps = when (t) {
                is AbstractCompile -> runCatching { t.classpath.buildDependencies.getDependencies(t) }.getOrDefault(emptySet())
                is Test -> runCatching { t.classpath.buildDependencies.getDependencies(t) }.getOrDefault(emptySet())
                is JavaExec -> runCatching { t.classpath.buildDependencies.getDependencies(t) }.getOrDefault(emptySet())
                else -> emptySet()
            }
            val mra = runCatching { t.mustRunAfter.getDependencies(t) }.getOrDefault(emptySet())
                .filter { it.path !in syntheticForTask }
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
            val syntheticForTask = syntheticMustRunAfter[t.path].orEmpty()
            precomputedPredecessors[t.path].orEmpty().forEach { p ->
                if (p != t.path && p in allByPath) {
                    preds.add(p)
                }
            }
            val deps = runCatching { t.taskDependencies.getDependencies(t) }.getOrDefault(emptySet())
            val inputDeps = runCatching { t.inputs.files.buildDependencies.getDependencies(t) }.getOrDefault(emptySet())
            val compileDeps = when (t) {
                is AbstractCompile -> runCatching { t.classpath.buildDependencies.getDependencies(t) }.getOrDefault(emptySet())
                is Test -> runCatching { t.classpath.buildDependencies.getDependencies(t) }.getOrDefault(emptySet())
                is JavaExec -> runCatching { t.classpath.buildDependencies.getDependencies(t) }.getOrDefault(emptySet())
                else -> emptySet()
            }
            val mra = runCatching { t.mustRunAfter.getDependencies(t) }.getOrDefault(emptySet())
                .filter { it.path !in syntheticForTask }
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
            observedInputs[t.path].orEmpty().forEach {
                inSet.add(if (hasParentSegment(it)) it else it.normalize())
            }
            taskInputs[t.path] = inSet.toList()

            val outSet = LinkedHashSet<Path>()
            runCatching { t.outputs.files.files }.getOrDefault(emptySet()).forEach { f ->
                outSet.add(f.canonicalFile.toPath().normalize())
            }
            observedOutputs[t.path].orEmpty().forEach {
                outSet.add(if (hasParentSegment(it)) it else it.normalize())
            }
            taskOutputs[t.path] = outSet.toList()
        }

        return computeTaskOverlapFindings(
            activeTaskPaths = activeTasks.map { it.path },
            ancestors = ancestors,
            taskInputs = taskInputs,
            taskOutputs = taskOutputs,
            rootPath = rootPath
        )
    }

    private fun computeTaskOverlapFindings(
        activeTaskPaths: List<String>,
        ancestors: Map<String, Set<String>>,
        taskInputs: Map<String, List<Path>>,
        taskOutputs: Map<String, List<Path>>,
        rootPath: Path
    ): List<TaskOverlapFinding> {
        fun mustRunBefore(earlier: String, later: String): Boolean {
            return earlier in ancestors[later].orEmpty()
        }

        val findings = mutableListOf<TaskOverlapFinding>()
        val seenKeys = HashSet<String>()

        fun addFinding(finding: TaskOverlapFinding) {
            val key = "${finding.kind}|${finding.taskA}|${finding.taskB}|${finding.overlappingPath}"
            if (seenKeys.add(key)) {
                findings.add(finding)
            }
        }

        // 1. Self read/write overlap
        for (tPath in activeTaskPaths) {
            val ins = taskInputs.getValue(tPath)
            val outs = taskOutputs.getValue(tPath)
            for (inP in ins) {
                for (outP in outs) {
                    if (pathsOverlap(inP, outP)) {
                        val ov = displayPath(overlappingPath(inP, outP), rootPath)
                        val dIn = displayPath(inP, rootPath)
                        val dOut = displayPath(outP, rootPath)
                        addFinding(
                            TaskOverlapFinding(
                                kind = "self_read_write_overlap",
                                taskA = tPath,
                                taskB = tPath,
                                pathA = dIn,
                                pathB = dOut,
                                overlappingPath = ov,
                                severity = "error",
                                detail = "Task '$tPath' declares overlapping input ('$dIn') and output ('$dOut') at '$ov'.",
                                remediation = "Separate input and output directories/files for '$tPath' so the task does not mutate its own declared inputs."
                            )
                        )
                    }
                }
            }
        }

        // 2. Write-write overlap between distinct tasks
        for (i in activeTaskPaths.indices) {
            val tAPath = activeTaskPaths[i]
            val outsA = taskOutputs.getValue(tAPath)
            if (outsA.isEmpty()) continue
            for (j in (i + 1) until activeTaskPaths.size) {
                val tBPath = activeTaskPaths[j]
                val outsB = taskOutputs.getValue(tBPath)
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
                                    taskA = tAPath,
                                    taskB = tBPath,
                                    pathA = dA,
                                    pathB = dB,
                                    overlappingPath = ov,
                                    severity = "error",
                                    detail = "Tasks '$tAPath' ('$dA') and '$tBPath' ('$dB') declare overlapping outputs at '$ov'.",
                                    remediation = "Assign distinct output directories/files to '$tAPath' and '$tBPath' (e.g. separate subdirectories under build/)."
                                )
                            )
                        }
                    }
                }
            }
        }

        // 3. Read-write unordered & read-before-write overlaps between distinct tasks
        for (readerPath in activeTaskPaths) {
            val ins = taskInputs.getValue(readerPath)
            if (ins.isEmpty()) continue
            for (writerPath in activeTaskPaths) {
                if (readerPath == writerPath) continue
                val outs = taskOutputs.getValue(writerPath)
                if (outs.isEmpty()) continue

                if (mustRunBefore(writerPath, readerPath)) {
                    // Valid producer -> consumer hard dependency
                    continue
                }

                for (inP in ins) {
                    for (outP in outs) {
                        if (pathsOverlap(inP, outP)) {
                            val ov = displayPath(overlappingPath(inP, outP), rootPath)
                            val dIn = displayPath(inP, rootPath)
                            val dOut = displayPath(outP, rootPath)
                            if (mustRunBefore(readerPath, writerPath)) {
                                addFinding(
                                    TaskOverlapFinding(
                                        kind = "read_before_write_overlap",
                                        taskA = readerPath,
                                        taskB = writerPath,
                                        pathA = dIn,
                                        pathB = dOut,
                                        overlappingPath = ov,
                                        severity = "error",
                                        detail = "Task '$readerPath' reads '$dIn' which is produced by '$writerPath' ('$dOut'), " +
                                            "but task ordering requires '$readerPath' to run BEFORE '$writerPath'.",
                                        remediation = "Fix inverted task dependency: '$readerPath' should depend on or run after '$writerPath' (or stop reading '$ov')."
                                    )
                                )
                            } else {
                                addFinding(
                                    TaskOverlapFinding(
                                        kind = "read_write_unordered_overlap",
                                        taskA = readerPath,
                                        taskB = writerPath,
                                        pathA = dIn,
                                        pathB = dOut,
                                        overlappingPath = ov,
                                        severity = "error",
                                        detail = "Task '$readerPath' reads '$dIn' overlapping output '$dOut' of '$writerPath' without a hard ordering edge (dependsOn/mustRunAfter).",
                                        remediation = "Declare a task dependency or `mustRunAfter` edge so '$readerPath' runs after '$writerPath', or wire via a TaskProvider output."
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
        projectDirs: List<File>,
        private val strictHashing: Boolean = false
    ) {
        companion object {
            internal const val MTIME_GRANULARITY_WINDOW_MS = 2000L
        }

        private val rootPath: Path = rootDir.canonicalFile.toPath().normalize()
        private val scanRoots: List<Path> = deduplicateRoots(projectDirs + rootDir)

        private var currentSnapshot: MutableMap<Path, FileStamp>? = null
        internal var lastBaselineScanMillis: Long = 0L
            private set
        internal var lastScanHashesComputed: Int = 0
            private set
        internal var lastScanHashesReused: Int = 0
            private set
        internal var totalHashesComputed: Int = 0
            private set
        internal var totalHashesReused: Int = 0
            private set

        private val fileWriters = LinkedHashMap<Path, String>()
        private val undeclaredWriters = LinkedHashMap<Path, String>()
        private val preexistingForeignByTask = LinkedHashMap<String, List<Pair<Path, String>>>()

        val undeclaredFindings = mutableListOf<UndeclaredOutputFinding>()
        val cachePoisoningRisks = mutableListOf<CachePoisoningRisk>()
        private val seenUndeclaredKeys = HashSet<String>()
        private val seenPoisonKeys = HashSet<String>()

        fun initializeBaselineIfNeeded() {
            if (currentSnapshot == null) {
                currentSnapshot = scanWorkspace(
                    previousSnapshot = null,
                    scanStartedMillis = System.currentTimeMillis(),
                    previousScanMillis = 0L
                )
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
            val baseline = currentSnapshot ?: scanWorkspace(
                previousSnapshot = null,
                scanStartedMillis = System.currentTimeMillis(),
                previousScanMillis = 0L
            ).also { currentSnapshot = it }

            val nonExecuted = !task.state.didWork || task.state.skipped
            val postSnapshot = scanWorkspace(
                previousSnapshot = baseline,
                scanStartedMillis = System.currentTimeMillis(),
                previousScanMillis = lastBaselineScanMillis
            )

            // Prune deleted paths from writer maps so stale attributions cannot persist.
            for (p in baseline.keys) {
                if (!postSnapshot.containsKey(p)) {
                    fileWriters.remove(p)
                    undeclaredWriters.remove(p)
                }
            }

            val declaredOutputRoots = runCatching { task.outputs.files.files }
                .getOrDefault(emptySet())
                .map { it.canonicalFile.toPath().normalize() }

            if (nonExecuted) {
                preexistingForeignByTask.remove(task.path)
                val isFromCache = task.state.skipMessage.equals("FROM-CACHE", ignoreCase = true)
                for ((p, postStamp) in postSnapshot) {
                    val preStamp = baseline[p]
                    val coveredByOutputs = declaredOutputRoots.any { outRoot ->
                        p == outRoot || p.startsWith(outRoot)
                    }
                    if (coveredByOutputs && (isFromCache || preStamp == null || preStamp != postStamp)) {
                        fileWriters[p] = task.path
                        undeclaredWriters.remove(p)
                    }
                }
                currentSnapshot = postSnapshot
                return
            }

            // Detect reading a file previously written as an undeclared output by another task
            // (checked only when the task actually executed).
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
                        undeclaredWriters.remove(p)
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

        private fun readChangeTime(path: Path): Instant? =
            runCatching {
                (Files.getAttribute(path, "unix:ctime", LinkOption.NOFOLLOW_LINKS) as? FileTime)?.toInstant()
            }.getOrNull()

        internal fun scanWorkspace(
            previousSnapshot: Map<Path, FileStamp>? = currentSnapshot,
            scanStartedMillis: Long = System.currentTimeMillis(),
            previousScanMillis: Long = lastBaselineScanMillis
        ): MutableMap<Path, FileStamp> {
            val result = LinkedHashMap<Path, FileStamp>()
            var hashesComputed = 0
            var hashesReused = 0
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
                        val changeTime = readChangeTime(norm)
                        val fileKey = runCatching { attrs.fileKey() }.getOrNull()
                        val needHash = size <= MAX_SHA256_BYTES || isUnderBuildDir(norm)
                        val prev = previousSnapshot?.get(norm)
                        val ctimeMillis = changeTime?.toEpochMilli()
                        val prevCtimeMillis = prev?.changeTime?.toEpochMilli()
                        val withinWindow = if (prev != null) {
                            abs(previousScanMillis - prev.lastModifiedMillis) <= MTIME_GRANULARITY_WINDOW_MS ||
                                abs(scanStartedMillis - mtime) <= MTIME_GRANULARITY_WINDOW_MS ||
                                (prevCtimeMillis != null && abs(previousScanMillis - prevCtimeMillis) <= MTIME_GRANULARITY_WINDOW_MS) ||
                                (ctimeMillis != null && abs(scanStartedMillis - ctimeMillis) <= MTIME_GRANULARITY_WINDOW_MS)
                        } else {
                            false
                        }
                        val reliableChangeStampMatch = prev != null &&
                            changeTime != null &&
                            prev.changeTime != null &&
                            changeTime == prev.changeTime &&
                            fileKey != null &&
                            prev.fileKey != null &&
                            fileKey == prev.fileKey
                        val canReuse = !strictHashing &&
                            prev != null &&
                            prev.size == size &&
                            prev.lastModifiedMillis == mtime &&
                            reliableChangeStampMatch &&
                            !withinWindow &&
                            (!needHash || prev.contentSha256 != null)
                        val hash = if (!needHash) {
                            null
                        } else if (canReuse) {
                            hashesReused++
                            prev!!.contentSha256
                        } else {
                            hashesComputed++
                            runCatching { RewindArtifactAuditor.sha256(norm.toFile()) }.getOrNull()
                        }
                        result[norm] = FileStamp(size, mtime, hash, changeTime, fileKey)
                        return FileVisitResult.CONTINUE
                    }
                })
            }
            lastScanHashesComputed = hashesComputed
            lastScanHashesReused = hashesReused
            totalHashesComputed += hashesComputed
            totalHashesReused += hashesReused
            lastBaselineScanMillis = scanStartedMillis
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
                "inputDirs" to e.inputDirs,
                "emptyInputDirs" to e.emptyInputDirs,
                "outputFiles" to e.outputFiles,
                "outputDirs" to e.outputDirs,
                "dependsOn" to e.dependsOn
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
                outputFiles = RewindJson.asStringMap(obj["outputFiles"]),
                dependsOn = RewindJson.asStringList(obj["dependsOn"]),
                outputDirs = RewindJson.asStringList(obj["outputDirs"]),
                inputDirs = RewindJson.asStringList(obj["inputDirs"]),
                emptyInputDirs = RewindJson.asStringList(obj["emptyInputDirs"])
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

    internal fun serializeUndeclaredInputs(findings: List<UndeclaredInputFinding>): List<Map<String, Any?>> =
        findings.map { f ->
            linkedMapOf(
                "kind" to f.kind,
                "taskPath" to f.taskPath,
                "inputPath" to f.inputPath,
                "propertyKey" to f.propertyKey,
                "executable" to f.executable,
                "severity" to f.severity,
                "detail" to f.detail,
                "remediation" to f.remediation
            )
        }

    internal fun serializeConfigIoFindings(findings: List<ConfigIoFinding>): List<Map<String, Any?>> =
        findings.map { f ->
            linkedMapOf(
                "kind" to f.kind,
                "severity" to f.severity,
                "projectPath" to f.projectPath,
                "taskPath" to f.taskPath,
                "propertyKey" to f.propertyKey,
                "matchedKind" to f.matchedKind,
                "source" to f.source,
                "detail" to f.detail,
                "remediation" to f.remediation
            )
        }

    internal fun deserializeConfigIoFindings(rawList: List<Any?>): List<ConfigIoFinding> =
        rawList.mapNotNull { item ->
            val obj = item as? Map<*, *> ?: return@mapNotNull null
            ConfigIoFinding(
                kind = RewindJson.asString(obj["kind"]) ?: return@mapNotNull null,
                severity = RewindJson.asString(obj["severity"]) ?: "error",
                projectPath = RewindJson.asString(obj["projectPath"]).orEmpty(),
                taskPath = RewindJson.asString(obj["taskPath"]),
                propertyKey = RewindJson.asString(obj["propertyKey"]),
                matchedKind = RewindJson.asString(obj["matchedKind"]),
                source = RewindJson.asString(obj["source"]).orEmpty(),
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
        configLeaks: List<ConfigLeakFinding> = emptyList(),
        undeclaredInputs: List<UndeclaredInputFinding> = emptyList(),
        configIoFindings: List<ConfigIoFinding> = emptyList(),
        ioTraceSkippedReason: String? = null,
        harnessError: String? = null,
        skippedAuditors: List<String> = emptyList()
    ): String {
        // harnessError: every nested seed failed identically, so the failures are not order findings (F-BUILD-22).
        val failureCount = if (orderDependentFailures.failedSeeds.isNotEmpty() && harnessError == null) {
            maxOf(1, orderDependentFailures.conflictingTaskPairs.size)
        } else {
            0
        }
        val totalFindings = taskOverlaps.size +
            undeclaredOutputs.size +
            undeclaredInputs.size +
            cachePoisoningRisks.size +
            cacheAudit.notUpToDateOnRerun.size +
            nonReproducibleArtifacts.size +
            failureCount +
            configLeaks.size +
            configIoFindings.size

        val effectiveSkippedAuditors = if (orderDependentFailures.unenforcedSeeds.isNotEmpty() &&
            "taskOrderEnforcement" !in skippedAuditors
        ) {
            skippedAuditors + "taskOrderEnforcement"
        } else {
            skippedAuditors
        }
        val status = when {
            harnessError != null -> "harness_error"
            totalFindings > 0 -> "violations_found"
            effectiveSkippedAuditors.isNotEmpty() -> "inconclusive"
            else -> "clean"
        }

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
                "undeclaredInputs" to undeclaredInputs.size,
                "cachePoisoningRisks" to cachePoisoningRisks.size,
                "notUpToDateOnRerun" to cacheAudit.notUpToDateOnRerun.size,
                "nonReproducibleArtifacts" to nonReproducibleArtifacts.size,
                "orderDependentFailures" to failureCount,
                "configLeaks" to configLeaks.size,
                "configIoFindings" to configIoFindings.size
            ),
            "taskOverlaps" to serializeTaskOverlaps(taskOverlaps),
            "undeclaredOutputs" to serializeUndeclaredOutputs(undeclaredOutputs),
            "undeclaredInputs" to serializeUndeclaredInputs(undeclaredInputs),
            "cachePoisoningRisks" to serializeCachePoisoningRisks(cachePoisoningRisks),
            "configLeaks" to serializeConfigLeaks(configLeaks),
            "configIoFindings" to serializeConfigIoFindings(configIoFindings),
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
                "unenforcedSeeds" to orderDependentFailures.unenforcedSeeds,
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
                    linkedMapOf<String, Any?>(
                        "seed" to r.seed,
                        "passed" to (r.passed && r.orderEnforced),
                        "buildPassed" to r.buildPassed,
                        "exitCode" to r.exitCode,
                        "orderEnforced" to r.orderEnforced,
                        "errorSummary" to r.errorSummary
                    ).apply {
                        if (r.seedOrderNotEnforcedReason != null) {
                            put("seedOrderNotEnforced", r.seedOrderNotEnforcedReason)
                        }
                        if (r.orderViolations.isNotEmpty()) {
                            put("orderViolations", r.orderViolations)
                        }
                    }
                }
            )
        )
        if (ioTraceSkippedReason != null) rootObj["ioTraceSkippedReason"] = ioTraceSkippedReason
        if (harnessError != null) rootObj["harnessError"] = harnessError
        if (effectiveSkippedAuditors.isNotEmpty()) rootObj["skippedAuditors"] = effectiveSkippedAuditors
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

    private class PathFileTreeElement(
        private val targetFile: File,
        private val rel: RelativePath,
        private val dir: Boolean
    ) : FileTreeElement {
        override fun getFile(): File = targetFile
        override fun isDirectory(): Boolean = dir
        override fun getLastModified(): Long = 0L
        override fun getSize(): Long = 0L
        override fun open(): java.io.InputStream =
            throw UnsupportedOperationException("Metadata-only FileTreeElement")
        override fun copyTo(output: java.io.OutputStream) =
            throw UnsupportedOperationException("Metadata-only FileTreeElement")
        override fun copyTo(target: File): Boolean =
            throw UnsupportedOperationException("Metadata-only FileTreeElement")
        override fun getName(): String = rel.lastName
        override fun getPath(): String = rel.pathString
        override fun getRelativePath(): RelativePath = rel
        override fun getMode(): Int = if (dir) 493 else 420
        override fun getPermissions(): org.gradle.api.file.FilePermissions =
            throw UnsupportedOperationException("Metadata-only FileTreeElement")
    }

    private fun extractPatternLayers(patternSet: PatternSet): List<SerializedPatternLayer> {
        val out = mutableListOf<SerializedPatternLayer>()
        var cur: PatternSet? = patternSet
        val seen = Collections.newSetFromMap(java.util.IdentityHashMap<PatternSet, Boolean>())
        while (cur != null && seen.add(cur)) {
            val node = cur
            val includes = runCatching { node.includesView.toList() }.getOrElse { node.includes.toList() }
            val excludes = runCatching { node.excludesView.toList() }.getOrElse { node.excludes.toList() }
            out.add(
                SerializedPatternLayer(
                    includes = includes,
                    excludes = excludes,
                    caseSensitive = node.isCaseSensitive
                )
            )
            cur = (node as? IntersectionPatternSet)?.other
        }
        return if (out.isEmpty()) listOf(SerializedPatternLayer()) else out
    }

    private fun collectKnownDeclaredOutputDirPaths(tasks: Iterable<Task>): Set<Path> {
        val dirs = LinkedHashSet<Path>()
        fun recordDir(f: File) {
            val raw = f.toPath()
            dirs.add(lexicalizePreservingSymlinks(raw))
            dirs.add(resolvePathPreservingSymlinks(raw))
            runCatching { f.canonicalFile.toPath().normalize() }.getOrNull()?.let { dirs.add(it) }
        }
        for (t in tasks) {
            var unpacked = false
            val defaultOutputs = t.outputs as? DefaultTaskOutputs
            if (defaultOutputs != null) {
                runCatching {
                    for (spec in defaultOutputs.fileProperties) {
                        if (spec.outputType == TreeType.DIRECTORY) {
                            val files = runCatching { spec.propertyFiles.files }.getOrElse {
                                runCatching { listOf(spec.outputFile) }.getOrDefault(emptyList())
                            }
                            files.forEach(::recordDir)
                        }
                    }
                    unpacked = true
                }
            }
            if (!unpacked) {
                val outputsInternal = t.outputs as? TaskOutputsInternal
                if (outputsInternal != null) {
                    runCatching {
                        outputsInternal.visitRegisteredProperties(object : PropertyVisitor {
                            override fun visitOutputFileProperty(
                                propertyName: String,
                                optional: Boolean,
                                value: PropertyValue,
                                filePropertyType: OutputFilePropertyType
                            ) {
                                if (filePropertyType == OutputFilePropertyType.DIRECTORY ||
                                    filePropertyType == OutputFilePropertyType.DIRECTORIES
                                ) {
                                    resolvePropertyFiles(runCatching { value.call() }.getOrNull()).forEach(::recordDir)
                                }
                            }
                        })
                    }
                }
            }
        }
        return dirs
    }

    private fun toCapturedInputRoot(file: File): CapturedInputRoot {
        val rawPath = file.toPath()
        val lexical = lexicalizePreservingSymlinks(rawPath)
        val resolved = resolvePathPreservingSymlinks(rawPath)
        val canonical = runCatching { file.canonicalFile.toPath().normalize() }
            .getOrElse { resolved.normalize() }
        return CapturedInputRoot(
            lexicalPath = lexical,
            resolvedPath = resolved,
            canonicalPath = canonical
        )
    }

    private fun toCapturedTreeSpec(
        dir: File,
        layers: List<SerializedPatternLayer> = listOf(SerializedPatternLayer())
    ): CapturedInputTreeSpec {
        val rawPath = dir.toPath()
        val lexical = lexicalizePreservingSymlinks(rawPath)
        val resolved = resolvePathPreservingSymlinks(rawPath)
        val canonical = runCatching { dir.canonicalFile.toPath().normalize() }
            .getOrElse { resolved.normalize() }
        return CapturedInputTreeSpec(
            lexicalDir = lexical,
            resolvedDir = resolved,
            canonicalDir = canonical,
            layers = layers
        )
    }

    private data class CollectedInputStructure(
        val matchedFiles: List<File>,
        val inputTreeSpecs: List<CapturedInputTreeSpec>,
        val pendingFileRoots: List<CapturedInputRoot>,
        val pendingCollectionRoots: List<CapturedInputRoot>
    )

    private fun collectInputPropertyTypeHints(
        task: Task,
        exactOnlyFilePaths: MutableSet<Path>,
        knownDirRoots: MutableSet<Path>
    ) {
        fun addNormalizedPath(f: File, out: MutableSet<Path>) {
            val raw = f.toPath()
            out.add(lexicalizePreservingSymlinks(raw))
            out.add(resolvePathPreservingSymlinks(raw))
            runCatching { f.canonicalFile.toPath().normalize() }.getOrNull()?.let { out.add(it) }
        }

        fun inspectDirHintValue(raw: Any?, depth: Int = 0) {
            if (raw == null || depth > 4) return
            val unwrapped = unwrapProviderValue(raw) ?: return
            when (unwrapped) {
                is Directory -> addNormalizedPath(unwrapped.asFile, knownDirRoots)
                is org.gradle.api.file.DirectoryTree -> runCatching { unwrapped.dir }.getOrNull()?.let {
                    addNormalizedPath(it, knownDirRoots)
                }
                is org.gradle.api.file.ConfigurableFileCollection -> runCatching {
                    for (elem in unwrapped.from) {
                        inspectDirHintValue(elem, depth + 1)
                    }
                }
                is Array<*> -> for (elem in unwrapped) {
                    inspectDirHintValue(elem, depth + 1)
                }
                is Iterable<*> -> for (elem in unwrapped) {
                    inspectDirHintValue(elem, depth + 1)
                }
            }
        }

        if (task.inputs !is TaskInputsInternal) return
        runCatching {
            visitAllTaskProperties(task, object : PropertyVisitor {
                override fun visitInputFileProperty(
                    propertyName: String,
                    optional: Boolean,
                    behavior: InputBehavior,
                    directorySensitivity: DirectorySensitivity,
                    lineEndingSensitivity: LineEndingSensitivity,
                    fileNormalizer: FileNormalizer?,
                    value: PropertyValue,
                    filePropertyType: InputFilePropertyType
                ) {
                    val rawVal = runCatching { value.call() }.getOrNull() ?: return
                    if (optional && unwrapProviderValue(rawVal) == null) return
                    when (filePropertyType) {
                        InputFilePropertyType.FILE -> {
                            resolvePropertyFiles(rawVal).forEach { addNormalizedPath(it, exactOnlyFilePaths) }
                        }
                        InputFilePropertyType.DIRECTORY -> {
                            resolvePropertyFiles(rawVal).forEach { addNormalizedPath(it, knownDirRoots) }
                        }
                        InputFilePropertyType.FILES -> {
                            inspectDirHintValue(rawVal)
                        }
                    }
                }
            })
        }
    }

    private fun collectInputStructure(
        task: Task,
        knownDeclaredOutputDirs: Set<Path> = emptySet()
    ): CollectedInputStructure {
        val exactOnlyFilePaths = LinkedHashSet<Path>()
        val knownDirRoots = LinkedHashSet<Path>()
        collectInputPropertyTypeHints(task, exactOnlyFilePaths, knownDirRoots)

        val matchedFiles = LinkedHashSet<File>()
        val inputTreeSpecs = LinkedHashSet<CapturedInputTreeSpec>()
        val pendingFileRoots = LinkedHashSet<CapturedInputRoot>()
        val pendingCollectionRoots = LinkedHashSet<CapturedInputRoot>()

        fun handleCollectionFile(root: File) {
            if (root.isFile) {
                matchedFiles.add(root)
                return
            }
            if (root.isDirectory) {
                inputTreeSpecs.add(toCapturedTreeSpec(root))
                var visited = false
                runCatching {
                    task.project.fileTree(root).visit(object : org.gradle.api.file.FileVisitor {
                        override fun visitDir(dirDetails: org.gradle.api.file.FileVisitDetails) {}

                        override fun visitFile(fileDetails: org.gradle.api.file.FileVisitDetails) {
                            matchedFiles.add(fileDetails.file)
                        }
                    })
                    visited = true
                }
                if (!visited) {
                    matchedFiles.addAll(expandRegularFiles(setOf(root)))
                }
                return
            }
            val norm = runCatching { root.canonicalFile.toPath().normalize() }
                .getOrElse { resolvePathPreservingSymlinks(root.toPath()).normalize() }
            val lex = lexicalizePreservingSymlinks(root.toPath())
            val isKnownDir = norm in knownDirRoots ||
                lex in knownDirRoots ||
                norm in knownDeclaredOutputDirs ||
                lex in knownDeclaredOutputDirs
            val isExactFileOnly = !isKnownDir && (norm in exactOnlyFilePaths || lex in exactOnlyFilePaths)
            if (isKnownDir) {
                inputTreeSpecs.add(toCapturedTreeSpec(root))
            } else if (isExactFileOnly) {
                pendingFileRoots.add(toCapturedInputRoot(root))
            } else {
                pendingCollectionRoots.add(toCapturedInputRoot(root))
            }
        }

        val inputsFc = task.inputs.files as? FileCollectionInternal
        var structureVisited = false
        if (inputsFc != null) {
            structureVisited = runCatching {
                inputsFc.visitStructure(object : FileCollectionStructureVisitor {
                    override fun visitCollection(
                        source: FileCollectionInternal.Source,
                        contents: Iterable<File>
                    ) {
                        for (root in contents) {
                            handleCollectionFile(root)
                        }
                    }

                    override fun visitFileTree(
                        root: File,
                        patterns: PatternSet,
                        fileTree: FileTreeInternal
                    ) {
                        val layers = extractPatternLayers(patterns)
                        if (root.isFile) {
                            matchedFiles.add(root)
                        } else {
                            inputTreeSpecs.add(toCapturedTreeSpec(root, layers))
                            if (root.isDirectory) {
                                var visited = false
                                runCatching {
                                    fileTree.visit(object : org.gradle.api.file.FileVisitor {
                                        override fun visitDir(dirDetails: org.gradle.api.file.FileVisitDetails) {}

                                        override fun visitFile(fileDetails: org.gradle.api.file.FileVisitDetails) {
                                            matchedFiles.add(fileDetails.file)
                                        }
                                    })
                                    visited = true
                                }
                                if (!visited) {
                                    matchedFiles.addAll(expandRegularFiles(setOf(root)))
                                }
                            }
                        }
                    }

                    override fun visitFileTreeBackedByFile(
                        file: File,
                        fileTree: FileTreeInternal,
                        sourceTree: FileSystemMirroringFileTree
                    ) {
                        if (file.isFile) {
                            matchedFiles.add(file)
                        } else if (!file.exists()) {
                            pendingFileRoots.add(toCapturedInputRoot(file))
                        }
                    }
                })
                true
            }.getOrDefault(false)
        }

        if (!structureVisited) {
            val rawInputRoots = runCatching { task.inputs.files.files }.getOrDefault(emptySet())
            for (root in rawInputRoots) {
                handleCollectionFile(root)
            }
            for (dirPath in knownDirRoots) {
                inputTreeSpecs.add(toCapturedTreeSpec(dirPath.toFile()))
            }
            for (filePath in exactOnlyFilePaths) {
                val f = filePath.toFile()
                if (!f.exists()) {
                    pendingFileRoots.add(toCapturedInputRoot(f))
                } else if (f.isFile) {
                    matchedFiles.add(f)
                }
            }
        }

        return CollectedInputStructure(
            matchedFiles = matchedFiles.toList(),
            inputTreeSpecs = inputTreeSpecs.toList(),
            pendingFileRoots = pendingFileRoots.toList(),
            pendingCollectionRoots = pendingCollectionRoots.toList()
        )
    }

    internal fun collectEffectiveTaskInputs(
        task: Task,
        knownDeclaredOutputDirs: Set<Path> = emptySet()
    ): EffectiveTaskInputs {
        val structure = collectInputStructure(task, knownDeclaredOutputDirs)
        val matchedFiles = structure.matchedFiles.map { file ->
            val rawPath = file.toPath()
            val lexical = lexicalizePreservingSymlinks(rawPath)
            val resolved = resolvePathPreservingSymlinks(rawPath)
            val canonical = runCatching { file.canonicalFile.toPath().normalize() }
                .getOrElse { resolved.normalize() }
            val isRegular = Files.isRegularFile(resolved) ||
                Files.isRegularFile(canonical) ||
                Files.isRegularFile(rawPath)
            CapturedEffectiveFile(
                lexicalPath = lexical,
                resolvedPath = resolved,
                canonicalPath = canonical,
                isRegularFile = isRegular
            )
        }
        val emptyInputDirs = collectDeclaredEmptyInputDirs(task).mapTo(LinkedHashSet()) { dir ->
            val rawPath = dir.toPath()
            val lexical = lexicalizePreservingSymlinks(rawPath)
            val canonical = runCatching { dir.canonicalFile.toPath().normalize() }
                .getOrElse { resolvePathPreservingSymlinks(rawPath).normalize() }
            CapturedEmptyDir(
                lexicalPath = lexical,
                canonicalPath = canonical
            )
        }
        return EffectiveTaskInputs(
            matchedFiles = matchedFiles,
            emptyInputDirs = emptyInputDirs,
            inputTreeSpecs = structure.inputTreeSpecs,
            pendingFileRoots = structure.pendingFileRoots,
            pendingCollectionRoots = structure.pendingCollectionRoots
        )
    }

    internal fun snapshotMatchedInputFiles(
        matchedFiles: Iterable<CapturedEffectiveFile>,
        rootDir: File,
        rootPath: Path
    ): Map<String, EffectiveInputFileSnapshot> {
        val byKey = java.util.TreeMap<String, EffectiveInputFileSnapshot>()
        for (entry in matchedFiles) {
            val (rawKey, rawInside) = displayPathPreservingSymlinks(entry.lexicalPath, rootDir, rootPath)
            val p = entry.canonicalPath
            val canonInside = p.startsWith(rootPath)
            val canonKey = if (canonInside) {
                displayPath(p, rootPath)
            } else {
                p.toString().replace(File.separatorChar, '/')
            }
            if (!byKey.containsKey(rawKey)) {
                byKey[rawKey] = EffectiveInputFileSnapshot(
                    key = rawKey,
                    insideRoot = rawInside,
                    file = entry.lexicalPath.toFile(),
                    canonicalPath = p
                )
            }
            if (canonKey != rawKey && !byKey.containsKey(canonKey)) {
                byKey[canonKey] = EffectiveInputFileSnapshot(
                    key = canonKey,
                    insideRoot = canonInside,
                    file = p.toFile(),
                    canonicalPath = p
                )
            }
        }
        return byKey
    }

    internal fun captureTaskManifestInputs(
        task: Task,
        rootDir: File,
        precomputedDependsOn: Collection<String> = emptyList(),
        precomputedEffectiveInputs: EffectiveTaskInputs? = null
    ): PreExecutionManifestSnapshot {
        val rootPath = rootDir.canonicalFile.toPath().normalize()
        val inputProps = LinkedHashMap<String, String>()
        runCatching {
            val rawProps = task.inputs.properties
            for (key in rawProps.keys.sorted()) {
                inputProps[key] = stringifyPropertyValue(rawProps[key], rootPath)
            }
        }

        val inputFiles = LinkedHashMap<String, String>()
        val emptyInputDirs = java.util.TreeSet<String>()
        runCatching {
            val effectiveInputs = precomputedEffectiveInputs ?: collectEffectiveTaskInputs(task)
            val snapshots = snapshotMatchedInputFiles(effectiveInputs.matchedFiles, rootDir, rootPath)
            for ((key, snap) in snapshots) {
                val value = if (snap.insideRoot) {
                    runCatching { RewindArtifactAuditor.sha256(snap.file) }.getOrElse { "unreadable" }
                } else if (Files.isRegularFile(snap.canonicalPath)) {
                    "${snap.file.length()}:${snap.file.lastModified()}"
                } else {
                    "missing"
                }
                inputFiles[key] = value
            }

            emptyInputDirs.addAll(
                collectFormattedDirectoryPaths(
                    effectiveInputs.emptyInputDirs,
                    rootDir,
                    rootPath
                )
            )
        }

        val dependsOn = runCatching {
            RewindCacheExplainSupport.collectTaskDependencies(task, precomputedDependsOn)
        }.getOrElse {
            precomputedDependsOn.toSortedSet().toList()
        }

        return PreExecutionManifestSnapshot(
            taskPath = task.path,
            isTestTask = task is Test,
            hasActions = task.actions.isNotEmpty(),
            inputProperties = inputProps,
            inputFiles = inputFiles,
            emptyInputDirs = emptyInputDirs.toList(),
            dependsOn = dependsOn
        )
    }

    internal fun mergeTaskManifestOutputsAndOutcome(
        preCaptured: PreExecutionManifestSnapshot,
        task: Task,
        state: TaskState,
        rootDir: File,
        includeTestReports: Boolean,
        precomputedDependsOn: Collection<String> = emptyList()
    ): TaskIoManifestEntry {
        val rootPath = rootDir.canonicalFile.toPath().normalize()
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
                        outputFiles[rel] = runCatching { RewindArtifactAuditor.artifactSignature(p.toFile()) }.getOrElse { "unreadable" }
                    }
                }
            }
        }

        val outputsAndDeps = RewindCacheExplainSupport.collectTaskOutputsAndDependencies(
            task = task,
            rootDir = rootDir,
            precomputedDependsOn = precomputedDependsOn
        )
        val filteredOutputDirs = outputsAndDeps.outputDirs.filterNot {
            RewindArtifactAuditor.isExcludedArtifactPath(it, includeTestReports)
        }
        outputFiles.keys.removeAll(filteredOutputDirs.toSet())
        val mergedDependsOn = (preCaptured.dependsOn + outputsAndDeps.dependsOn).toSortedSet().toList()

        return TaskIoManifestEntry(
            taskPath = preCaptured.taskPath,
            didWork = state.didWork,
            skipped = state.skipped,
            isTestTask = preCaptured.isTestTask,
            hasActions = preCaptured.hasActions,
            inputProperties = preCaptured.inputProperties,
            inputFiles = preCaptured.inputFiles,
            outputFiles = outputFiles,
            dependsOn = mergedDependsOn,
            outputDirs = filteredOutputDirs,
            inputDirs = emptyList(),
            emptyInputDirs = preCaptured.emptyInputDirs
        )
    }

    internal fun collectTaskManifestEntry(
        task: Task,
        state: TaskState,
        rootDir: File,
        includeTestReports: Boolean,
        precomputedDependsOn: Collection<String> = emptyList()
    ): TaskIoManifestEntry {
        val preCaptured = captureTaskManifestInputs(
            task = task,
            rootDir = rootDir,
            precomputedDependsOn = precomputedDependsOn
        )
        return mergeTaskManifestOutputsAndOutcome(
            preCaptured = preCaptured,
            task = task,
            state = state,
            rootDir = rootDir,
            includeTestReports = includeTestReports,
            precomputedDependsOn = precomputedDependsOn
        )
    }

    internal fun collectMatchedInputFiles(task: Task): List<File> =
        collectInputStructure(task).matchedFiles

    internal fun expandRegularFiles(roots: Set<File>): List<File> {
        val out = LinkedHashSet<File>()
        fun walkFiles(dir: File, activeAncestors: MutableSet<Path>) {
            val canon = runCatching { dir.canonicalFile.toPath().normalize() }.getOrNull()
            if (canon != null && !activeAncestors.add(canon)) return
            try {
                val children = dir.listFiles() ?: return
                children.sortBy { it.name }
                for (child in children) {
                    if (child.isFile) {
                        out.add(child)
                    } else if (child.isDirectory) {
                        walkFiles(child, activeAncestors)
                    }
                }
            } finally {
                if (canon != null) activeAncestors.remove(canon)
            }
        }
        for (f in roots) {
            if (!f.exists()) continue
            if (f.isFile) {
                out.add(f)
            } else if (f.isDirectory) {
                walkFiles(f, HashSet())
            }
        }
        return out.toList()
    }

    internal fun collectFormattedDirectoryPaths(
        dirs: Iterable<CapturedEmptyDir>,
        rootDir: File,
        rootPath: Path
    ): Set<String> {
        val out = java.util.TreeSet<String>()
        for (dir in dirs) {
            val (rawKey, _) = displayPathPreservingSymlinks(dir.lexicalPath, rootDir, rootPath)
            if (rawKey != "." && rawKey.isNotEmpty()) {
                out.add(rawKey)
            }
            val p = dir.canonicalPath
            val canonKey = if (p.startsWith(rootPath)) {
                displayPath(p, rootPath)
            } else {
                p.toString().replace(File.separatorChar, '/')
            }
            if (canonKey != "." && canonKey.isNotEmpty() && canonKey != rawKey) {
                out.add(canonKey)
            }
        }
        return out
    }

    private fun extractEmptyDirsFromFileTree(
        tree: org.gradle.api.file.FileTree,
        out: MutableSet<File>
    ) {
        val visitedDirs = LinkedHashSet<File>()
        val matchedFiles = LinkedHashSet<File>()
        runCatching {
            tree.visit(object : org.gradle.api.file.FileVisitor {
                override fun visitDir(dirDetails: org.gradle.api.file.FileVisitDetails) {
                    visitedDirs.add(dirDetails.file)
                }

                override fun visitFile(fileDetails: org.gradle.api.file.FileVisitDetails) {
                    matchedFiles.add(fileDetails.file)
                }
            })
        }
        val nonEmptyAncestors = HashSet<Path>()
        for (f in matchedFiles) {
            var cur: Path? = f.toPath().toAbsolutePath().normalize().parent
            while (cur != null) {
                if (!nonEmptyAncestors.add(cur)) break
                cur = cur.parent
            }
            val canonParent = runCatching { f.canonicalFile.toPath().normalize().parent }.getOrNull()
            cur = canonParent
            while (cur != null) {
                if (!nonEmptyAncestors.add(cur)) break
                cur = cur.parent
            }
        }
        for (dir in visitedDirs) {
            val absNorm = dir.toPath().toAbsolutePath().normalize()
            val canonNorm = runCatching { dir.canonicalFile.toPath().normalize() }.getOrNull()
            if (absNorm !in nonEmptyAncestors && (canonNorm == null || canonNorm !in nonEmptyAncestors)) {
                out.add(dir)
            }
        }
        if (matchedFiles.isEmpty() && tree is org.gradle.api.file.DirectoryTree) {
            val treeDir = runCatching { tree.dir }.getOrNull()
            val patternsEmpty = runCatching { tree.patterns.isEmpty }.getOrDefault(false)
            if (patternsEmpty && treeDir != null && treeDir.isDirectory) {
                out.add(treeDir)
            }
        }
    }

    private fun extractEmptyInputDirsFromPropertyValue(
        raw: Any?,
        project: Project,
        out: MutableSet<File>,
        depth: Int = 0
    ) {
        if (raw == null || depth > 4) return
        val unwrapped = unwrapProviderValue(raw) ?: return
        when (unwrapped) {
            is org.gradle.api.file.FileTree -> extractEmptyDirsFromFileTree(unwrapped, out)
            is Directory -> unwrapped.asFile.takeIf { it.isDirectory }?.let { dir ->
                runCatching { extractEmptyDirsFromFileTree(project.fileTree(dir), out) }
            }
            is File -> if (unwrapped.isDirectory) {
                runCatching { extractEmptyDirsFromFileTree(project.fileTree(unwrapped), out) }
            }
            is Path -> unwrapped.toFile().takeIf { it.isDirectory }?.let { dir ->
                runCatching { extractEmptyDirsFromFileTree(project.fileTree(dir), out) }
            }
            is org.gradle.api.file.ConfigurableFileCollection -> {
                runCatching {
                    for (elem in unwrapped.from) {
                        extractEmptyInputDirsFromPropertyValue(elem, project, out, depth + 1)
                    }
                }
                runCatching {
                    for (f in unwrapped.files) {
                        if (f.isDirectory) {
                            extractEmptyDirsFromFileTree(project.fileTree(f), out)
                        }
                    }
                }
            }
            is FileCollection -> runCatching {
                for (f in unwrapped.files) {
                    if (f.isDirectory) {
                        extractEmptyDirsFromFileTree(project.fileTree(f), out)
                    }
                }
            }
            is Array<*> -> for (elem in unwrapped) {
                extractEmptyInputDirsFromPropertyValue(elem, project, out, depth + 1)
            }
            is Iterable<*> -> for (elem in unwrapped) {
                extractEmptyInputDirsFromPropertyValue(elem, project, out, depth + 1)
            }
        }
    }

    internal fun collectDeclaredEmptyInputDirs(task: Task): Set<File> {
        val out = LinkedHashSet<File>()
        runCatching {
            for (f in task.inputs.files.files) {
                if (f.isDirectory) {
                    extractEmptyDirsFromFileTree(task.project.fileTree(f), out)
                }
            }
        }
        if (task.inputs is TaskInputsInternal) {
            runCatching {
                visitAllTaskProperties(task, object : PropertyVisitor {
                    override fun visitInputFileProperty(
                        propertyName: String,
                        optional: Boolean,
                        behavior: InputBehavior,
                        directorySensitivity: DirectorySensitivity,
                        lineEndingSensitivity: LineEndingSensitivity,
                        fileNormalizer: FileNormalizer?,
                        value: PropertyValue,
                        filePropertyType: InputFilePropertyType
                    ) {
                        val rawVal = runCatching { value.call() }.getOrNull() ?: return
                        if (optional && unwrapProviderValue(rawVal) == null) return
                        extractEmptyInputDirsFromPropertyValue(rawVal, task.project, out)
                    }
                })
            }
        }
        return out
    }

    internal fun collectDeclaredInputDirectoryRoots(task: Task): Set<File> {
        // AC-GBN-01: Gradle directory inputs (inputs.dir, @InputDirectory, FileTree) apply default
        // exclusions such as .gitignore, so never emit their roots into unrestricted inputDirs.
        return emptySet()
    }

    internal fun expandDirectories(roots: Set<File>): List<File> {
        val out = LinkedHashSet<File>()
        fun walkDirs(dir: File, activeAncestors: MutableSet<Path>) {
            val canon = runCatching { dir.canonicalFile.toPath().normalize() }.getOrNull()
            if (canon != null && !activeAncestors.add(canon)) return
            try {
                out.add(dir)
                val children = dir.listFiles() ?: return
                children.sortBy { it.name }
                for (child in children) {
                    if (child.isDirectory) {
                        walkDirs(child, activeAncestors)
                    }
                }
            } finally {
                if (canon != null) activeAncestors.remove(canon)
            }
        }
        for (f in roots) {
            if (!f.exists() || !f.isDirectory) continue
            walkDirs(f, HashSet())
        }
        return out.toList()
    }

    private val QUALIFIED_IDENTITY_REGEX = Regex("([A-Za-z0-9_$.]+\\.[A-Za-z0-9_$.]+)@[0-9a-fA-F]{4,}(?=\\b|$)")
    private val STANDALONE_TMP_REGEX = Regex("(^|[^A-Za-z0-9_./-])/tmp(/|$)")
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
    private val STANDARD_SYSPROP_PREFIXES = listOf(
        "java.", "javax.", "jdk.", "sun.", "com.sun.", "os.", "file.", "path.", "line.",
        "awt.", "apple.", "org.gradle.", "gradle.", "rewind.", "kotlin.", "org.jetbrains.",
        "groovy.", "org.codehaus.groovy.", "org.slf4j.", "org.apache.", "jna.", "junit.",
        "org.junit.", "testng.", "net.bytebuddy.", "worker.org.gradle.", "polyglot.",
        "http.", "https.", "socks", "ftp.", "networkaddress.", "idea.", "zip.handler."
    )
    private val STANDARD_SYSPROP_EXACT = setOf(
        "user.language", "user.country", "user.script", "user.variant",
        "user.timezone", "user.dir", "user.home", "user.name", "user.region",
        "native.encoding", "stderr.encoding", "stdout.encoding"
    )
    private val STANDARD_ENV_EXACT = setOf(
        "PATH", "HOME", "USER", "LOGNAME", "SHELL", "TERM", "LANG", "TMPDIR", "TEMP", "TMP",
        "JAVA_HOME", "PWD", "OLDPWD", "SHLVL", "_", "HOSTNAME", "DISPLAY", "MallocNanoZone",
        "GRADLE_HOME", "GRADLE_USER_HOME", "JDK_HOME", "JRE_HOME"
    )
    private val STANDARD_ENV_PREFIXES = listOf("LC_", "GRADLE_", "REWIND_", "XDG_", "__CF_")
    private val COMPILE_CLASSPATH_DATA_EXTS = setOf("json", "yaml", "yml", "proto", "sql", "properties", "xml")
    private val RUNTIME_CLASSPATH_DATA_EXTS = setOf(
        "json", "yaml", "yml", "proto", "sql", "txt", "whl", "tar", "tgz", "gz", "csv"
    )
    private val PROPERTY_TOKEN_BOUNDARY = Regex("(?<=[a-z0-9])(?=[A-Z])|[^A-Za-z0-9]+")
    private val EXECUTABLE_TRACKED_PROP_TOKENS = setOf(
        "executable", "tool", "exe", "bin", "command", "cli", "compiler", "binary", "sdk"
    )
    private val STANDARD_TASK_GETTERS = setOf(
        "getActions", "getAnt", "getDependsOn", "getDescription", "getDestroyables",
        "getDidWork", "getEnabled", "getExtensions", "getFinalizedBy", "getGroup",
        "getHasCustomActions", "getIdentityPath", "getImpliesSubProjects", "getInputs",
        "getLifecycleDependencies", "getLocalState", "getLogger", "getLogging",
        "getMustRunAfter", "getName", "getOnlyIf", "getOutputs", "getPath", "getProject",
        "getReasonNotToTrackState", "getReasonTaskIsIncompatibleWithConfigurationCache",
        "getRequiredServices", "getServices", "getSharedResources", "getShouldRunAfter",
        "getStandardOutputCapture", "getState", "getTaskActions", "getTaskDependencies",
        "getTaskIdentity", "getTemporaryDir", "getTemporaryDirFactory", "getTimeout",
        "getMetaClass", "getProperty", "getClass", "isEnabled", "isHasCustomActions",
        "isCompatibleWithConfigurationCache"
    )

    internal fun isStandardSysPropKey(key: String): Boolean {
        if (key in STANDARD_SYSPROP_EXACT) return true
        return STANDARD_SYSPROP_PREFIXES.any { key.startsWith(it) }
    }

    internal fun isStandardEnvKey(key: String): Boolean {
        if (key in STANDARD_ENV_EXACT) return true
        return STANDARD_ENV_PREFIXES.any { key.startsWith(it) }
    }

    private fun normalizeIdentityHashes(raw: String): String =
        QUALIFIED_IDENTITY_REGEX.replace(raw, "$1@<id>")

    internal fun stringifyPropertyValue(
        value: Any?,
        rootPath: Path?,
        filterTestInternalArgs: Boolean = false,
        depth: Int = 0,
        filterRewindInternalArgs: Boolean = false
    ): String {
        if (depth > 8) return "..."
        if (value is org.gradle.api.provider.Provider<*>) {
            val resolved = runCatching { value.orNull }.getOrNull()
            return if (resolved == null) {
                "provider:absent"
            } else {
                stringifyPropertyValue(resolved, rootPath, filterTestInternalArgs, depth + 1, filterRewindInternalArgs)
            }
        }
        return when (value) {
            null -> "null"
            is String -> {
                if ((filterTestInternalArgs && isRewindInternalTestArg(value)) ||
                    (filterRewindInternalArgs && isRewindInternalInjectedArg(value))
                ) {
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
                .filterNot {
                    it is String &&
                        ((filterTestInternalArgs && isRewindInternalTestArg(it)) ||
                            (filterRewindInternalArgs && isRewindInternalInjectedArg(it)))
                }
                .joinToString(",", prefix = "[", postfix = "]") {
                    stringifyPropertyValue(it, rootPath, filterTestInternalArgs, depth + 1, filterRewindInternalArgs)
                }
            is Iterable<*> -> value.asSequence()
                .filterNot {
                    it is String &&
                        ((filterTestInternalArgs && isRewindInternalTestArg(it)) ||
                            (filterRewindInternalArgs && isRewindInternalInjectedArg(it)))
                }
                .joinToString(",", prefix = "[", postfix = "]") {
                    stringifyPropertyValue(it, rootPath, filterTestInternalArgs, depth + 1, filterRewindInternalArgs)
                }
            is Map<*, *> -> value.entries
                .asSequence()
                .filterNot { (k, v) ->
                    val keyStr = k?.toString()
                    (filterTestInternalArgs &&
                        (keyStr == "rewind.storeDir" || (v is String && isRewindInternalTestArg(v)))) ||
                        (filterRewindInternalArgs &&
                            (isRewindInternalMapEntry(k, v) ||
                                (v is String && isRewindInternalInjectedArg(v))))
                }
                .sortedBy { it.key.toString() }
                .joinToString(",", prefix = "{", postfix = "}") { (k, v) ->
                    "$k=${stringifyPropertyValue(v, rootPath, filterTestInternalArgs, depth + 1, filterRewindInternalArgs)}"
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
            val resolved = unwrapProviderValue(value)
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
                if (matchedKind == "snapshot") {
                    findings.add(
                        ConfigLeakFinding(
                            kind = "snapshot_dependency_version",
                            severity = "error",
                            projectPath = project.path,
                            taskPath = null,
                            configurationName = cfg.name,
                            propertyKey = null,
                            dependency = coord,
                            matchedKind = "snapshot",
                            detail = "Configuration '${cfg.name}' in project '${project.path}' declares mutable SNAPSHOT dependency '$coord', which can silently change across builds.",
                            remediation = "Pin '$coord' to an immutable release version or enable Gradle dependency locking (dependencyLocking { lockAllConfigurations() }) with a pinned release coordinate."
                        )
                    )
                }
            }
        }
        return findings
    }

    internal fun isVersionRange(version: String): Boolean {
        val v = version.trim()
        if (v.length < 4) return false
        val first = v.first()
        val last = v.last()
        return (first == '[' || first == '(' || first == ']') &&
            (last == ']' || last == ')' || last == '[') &&
            v.contains(',')
    }

    private fun matchDynamicVersionKind(raw: String?): String? {
        val v = raw?.trim()?.takeIf { it.isNotEmpty() } ?: return null
        return when {
            v == "+" || v.endsWith("+") -> "dynamic_plus"
            v.equals("latest.release", ignoreCase = true) ||
                v.equals("latest.integration", ignoreCase = true) -> "dynamic_latest"
            v.endsWith("-SNAPSHOT", ignoreCase = true) -> "snapshot"
            isVersionRange(v) -> "version_range"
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
                val rawVal = rawProps[key]
                if (isRewindInternalMapEntry(key, rawVal) ||
                    isJavaToolchainProperty(key) ||
                    shouldSkipStandardTaskPropertyForLeakCheck(task.name, key)
                ) {
                    continue
                }
                val strVal = sanitizeForLeakCheck(
                    stringifyPropertyValue(
                        value = rawVal,
                        rootPath = null,
                        filterTestInternalArgs = isTest,
                        filterRewindInternalArgs = true
                    ),
                    isTestTask = isTest
                )
                if (strVal.isBlank()) continue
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
        rootDir: File,
        processResourcesOutputDirs: Set<Path> = emptySet()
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

        collectInputPropertyAndNormalizerLeaks(
            task = task,
            projectPath = projectPath,
            projectDir = projectDir,
            rootDir = rootDir,
            processResourcesOutputDirs = processResourcesOutputDirs,
            out = findings
        )
        collectCustomTaskReflectionLeaks(
            task = task,
            projectPath = projectPath,
            rootDir = rootDir,
            out = findings
        )

        return findings
    }

    private fun isTaskCacheable(task: Task): Boolean {
        val outputsInternal = task.outputs as? TaskOutputsInternal
        if (outputsInternal != null && outputsInternal.cacheIfSpecs.isNotEmpty()) {
            return true
        }
        var cls: Class<*>? = unwrapGradleGeneratedClass(task.javaClass)
        while (cls != null && cls != Any::class.java) {
            if (cls.isAnnotationPresent(CacheableTask::class.java)) {
                return true
            }
            cls = cls.superclass
        }
        return false
    }

    private fun unwrapGradleGeneratedClass(cls: Class<*>): Class<*> {
        var cur: Class<*>? = cls
        while (cur != null && (cur.name.endsWith("_Decorated") || cur.name.contains("\$Subclass"))) {
            cur = cur.superclass
        }
        return cur ?: cls
    }

    private fun unwrapProviderValue(raw: Any?, depth: Int = 0): Any? {
        if (raw == null || depth > 4) return raw
        if (raw is Provider<*>) {
            val resolved = runCatching { raw.orNull }.getOrNull() ?: return null
            return unwrapProviderValue(resolved, depth + 1)
        }
        return raw
    }

    internal fun resolvePropertyFiles(raw: Any?): Set<File> {
        val unwrapped = unwrapProviderValue(raw) ?: return emptySet()
        return when (unwrapped) {
            is FileCollection -> runCatching { unwrapped.files }.getOrDefault(emptySet())
            is File -> setOf(unwrapped)
            is Path -> setOf(unwrapped.toFile())
            is RegularFile -> setOf(unwrapped.asFile)
            is Directory -> setOf(unwrapped.asFile)
            is Iterable<*> -> unwrapped.flatMapTo(LinkedHashSet()) { resolvePropertyFiles(it) }
            else -> emptySet()
        }
    }

    private val defaultTaskInputsPropertyWalkerField by lazy {
        runCatching {
            DefaultTaskInputs::class.java.getDeclaredField("propertyWalker").apply { isAccessible = true }
        }.getOrNull()
    }

    private fun visitAllTaskProperties(task: Task, visitor: PropertyVisitor) {
        val taskInternal = task as? TaskInternal
        val inputsInternal = task.inputs as? TaskInputsInternal
        if (taskInternal != null && inputsInternal is DefaultTaskInputs) {
            val walker = runCatching { defaultTaskInputsPropertyWalkerField?.get(inputsInternal) as? PropertyWalker }.getOrNull()
            if (walker != null) {
                TaskPropertyUtils.visitProperties(walker, taskInternal, visitor)
                return
            }
        }
        inputsInternal?.visitRegisteredProperties(visitor)
    }

    private fun collectInputPropertyAndNormalizerLeaks(
        task: Task,
        projectPath: String,
        projectDir: File,
        rootDir: File,
        processResourcesOutputDirs: Set<Path>,
        out: MutableList<ConfigLeakFinding>
    ) {
        if (task.inputs !is TaskInputsInternal) return
        val rootPath = rootDir.canonicalFile.toPath().normalize()
        val gradleUserHomePath = resolveGradleUserHomePath()
        val cacheable = isTaskCacheable(task)
        val isStandardExempt = task.name in STANDARD_JVM_LEAK_EXEMPT_TASKS

        runCatching {
            visitAllTaskProperties(task, object : PropertyVisitor {
                override fun visitInputFileProperty(
                    propertyName: String,
                    optional: Boolean,
                    behavior: InputBehavior,
                    directorySensitivity: DirectorySensitivity,
                    lineEndingSensitivity: LineEndingSensitivity,
                    fileNormalizer: FileNormalizer?,
                    value: PropertyValue,
                    filePropertyType: InputFilePropertyType
                ) {
                    val norm = fileNormalizer as? InputNormalizer
                    val rawVal = runCatching { value.call() }.getOrNull()
                    if (optional && unwrapProviderValue(rawVal) == null) return

                    if (cacheable && !isStandardExempt && !isRewindInternalPropertyKey(propertyName) &&
                        !isJavaToolchainProperty(propertyName) &&
                        (norm == null || norm == InputNormalizer.ABSOLUTE_PATH)
                    ) {
                        out.add(
                            ConfigLeakFinding(
                                kind = "missing_path_sensitivity",
                                severity = "error",
                                projectPath = projectPath,
                                taskPath = task.path,
                                propertyKey = propertyName,
                                matchedKind = norm?.name ?: "UNSPECIFIED",
                                detail = "Cacheable task '${task.path}' input property '$propertyName' uses default ABSOLUTE_PATH sensitivity.",
                                remediation = "Annotate '$propertyName' with `@PathSensitive(PathSensitivity.RELATIVE)` or `withPathSensitivity(PathSensitivity.RELATIVE)`."
                            )
                        )
                    }
                    if (norm == null) return

                    if (norm == InputNormalizer.COMPILE_CLASSPATH) {
                        if (task is Test || task is JavaExec) {
                            out.add(
                                ConfigLeakFinding(
                                    kind = "misdeclared_compile_classpath",
                                    severity = "error",
                                    projectPath = projectPath,
                                    taskPath = task.path,
                                    propertyKey = propertyName,
                                    matchedKind = "COMPILE_CLASSPATH_ON_RUNTIME_TASK",
                                    detail = "Task '${task.path}' uses @CompileClasspath (COMPILE_CLASSPATH) on '${task.javaClass.simpleName}' for '$propertyName'.",
                                    remediation = "Use `@Classpath` (RUNTIME_CLASSPATH) instead of `@CompileClasspath` on Test/JavaExec tasks."
                                )
                            )
                        } else {
                            val roots = resolvePropertyFiles(rawVal)
                            val nonAbiFiles = expandRegularFiles(roots).filter { f ->
                                val p = f.canonicalFile.toPath().normalize()
                                val ext = f.name.substringAfterLast('.', "").lowercase()
                                ext in COMPILE_CLASSPATH_DATA_EXTS &&
                                    !isUnderAnyDir(p, processResourcesOutputDirs) &&
                                    !isPathInBuildResources(p) &&
                                    (gradleUserHomePath == null || !p.startsWith(gradleUserHomePath))
                            }
                            if (nonAbiFiles.isNotEmpty()) {
                                val sample = displayPath(nonAbiFiles.first().canonicalFile.toPath().normalize(), rootPath)
                                out.add(
                                    ConfigLeakFinding(
                                        kind = "misdeclared_compile_classpath",
                                        severity = "error",
                                        projectPath = projectPath,
                                        taskPath = task.path,
                                        propertyKey = propertyName,
                                        matchedKind = "NON_ABI_DATA_ON_COMPILE_CLASSPATH",
                                        detail = "Task '${task.path}' @CompileClasspath property '$propertyName' contains data/config file '$sample' outside processResources outputs.",
                                        remediation = "Move non-ABI config/data files to a separate `@InputFiles` with `@PathSensitive(PathSensitivity.RELATIVE)` or `@Classpath`."
                                    )
                                )
                            }
                        }
                    }

                    if (norm == InputNormalizer.RUNTIME_CLASSPATH) {
                        val roots = resolvePropertyFiles(rawVal)
                        val dataFiles = expandRegularFiles(roots).filter { f ->
                            val p = f.canonicalFile.toPath().normalize()
                            val ext = f.name.substringAfterLast('.', "").lowercase()
                            ext in RUNTIME_CLASSPATH_DATA_EXTS &&
                                !isPathInBuildClassesOrResources(p) &&
                                (gradleUserHomePath == null || !p.startsWith(gradleUserHomePath))
                        }
                        if (dataFiles.isNotEmpty()) {
                            val sample = displayPath(dataFiles.first().canonicalFile.toPath().normalize(), rootPath)
                            out.add(
                                ConfigLeakFinding(
                                    kind = "misdeclared_classpath_on_data",
                                    severity = "error",
                                    projectPath = projectPath,
                                    taskPath = task.path,
                                    propertyKey = propertyName,
                                    matchedKind = "RUNTIME_CLASSPATH_ON_DATA",
                                    detail = "Task '${task.path}' @Classpath property '$propertyName' points to non-classpath data file '$sample' outside build/classes and build/resources.",
                                    remediation = "Replace `@Classpath` with `@InputFile`/`@InputFiles` and `@PathSensitive(PathSensitivity.RELATIVE)` for data inputs."
                                )
                            )
                        }
                    }

                    if (!isStandardExempt && norm == InputNormalizer.IGNORE_PATH) {
                        val roots = resolvePropertyFiles(rawVal)
                        val expandedCount = if (filePropertyType == InputFilePropertyType.FILES) {
                            expandRegularFiles(roots).size
                        } else {
                            0
                        }
                        if (filePropertyType == InputFilePropertyType.DIRECTORY || expandedCount > 1) {
                            out.add(
                                ConfigLeakFinding(
                                    kind = "over_normalized_path_sensitivity",
                                    severity = "error",
                                    projectPath = projectPath,
                                    taskPath = task.path,
                                    propertyKey = propertyName,
                                    matchedKind = "IGNORE_PATH",
                                    detail = "Task '${task.path}' input '$propertyName' uses PathSensitivity.NONE (IGNORE_PATH) on a directory or multi-file collection, collapsing relative paths.",
                                    remediation = "Use `PathSensitivity.RELATIVE` on multi-file `@InputFiles` and `@InputDirectory` properties."
                                )
                            )
                        }
                    }

                    if (!isStandardExempt && norm == InputNormalizer.NAME_ONLY &&
                        filePropertyType == InputFilePropertyType.DIRECTORY
                    ) {
                        val roots = resolvePropertyFiles(rawVal).filter { it.isDirectory }
                        var hasNestedOrDup = false
                        val seenBasenames = HashSet<String>()
                        for (dir in roots) {
                            val dirPath = dir.canonicalFile.toPath().normalize()
                            val files = expandRegularFiles(setOf(dir))
                            for (f in files) {
                                val rel = dirPath.relativize(f.canonicalFile.toPath().normalize())
                                if (rel.nameCount > 1 || !seenBasenames.add(f.name)) {
                                    hasNestedOrDup = true
                                    break
                                }
                            }
                            if (hasNestedOrDup) break
                        }
                        if (hasNestedOrDup) {
                            out.add(
                                ConfigLeakFinding(
                                    kind = "over_normalized_path_sensitivity",
                                    severity = "error",
                                    projectPath = projectPath,
                                    taskPath = task.path,
                                    propertyKey = propertyName,
                                    matchedKind = "NAME_ONLY",
                                    detail = "Task '${task.path}' @InputDirectory '$propertyName' uses PathSensitivity.NAME_ONLY on a directory with nested subdirectories or duplicate filenames.",
                                    remediation = "Use `PathSensitivity.RELATIVE` on `@InputDirectory` '$propertyName' so directory structure is preserved in fingerprinting."
                                )
                            )
                        }
                    }
                }

                override fun visitInputProperty(propertyName: String, value: PropertyValue, optional: Boolean) {
                    if (isRewindInternalPropertyKey(propertyName) || isJavaToolchainProperty(propertyName)) return
                    val rawVal = runCatching { value.call() }.getOrNull()
                    val unwrappedRaw = unwrapProviderValue(rawVal) ?: return
                    if (isRewindInternalMapEntry(propertyName, unwrappedRaw)) return
                    val unwrapped = when (unwrappedRaw) {
                        is Map<*, *> -> unwrappedRaw.entries
                            .filterNot { (k, v) -> isRewindInternalMapEntry(k, v) }
                            .associate { (k, v) -> k to v }
                        is Iterable<*> -> unwrappedRaw.filterNot { it is String && isRewindInternalInjectedArg(it) }
                        is Array<*> -> unwrappedRaw.filterNot { it is String && isRewindInternalInjectedArg(it) }
                        else -> unwrappedRaw
                    }

                    if (!shouldSkipStandardTaskPropertyForLeakCheck(task.name, propertyName) && !isStandardExempt) {
                        val isFileTyped = unwrapped is File || unwrapped is Path ||
                            unwrapped is RegularFile || unwrapped is Directory
                        val isWorkspaceFileString = unwrapped is String &&
                            (unwrapped.contains('/') || unwrapped.contains('\\')) &&
                            runCatching {
                                val candidate = File(unwrapped).let { f ->
                                    if (f.isAbsolute) f else File(projectDir, unwrapped)
                                }
                                val p = candidate.canonicalFile.toPath().normalize()
                                p.startsWith(rootPath) && Files.exists(p)
                            }.getOrDefault(false)

                        if (isFileTyped || isWorkspaceFileString) {
                            out.add(
                                ConfigLeakFinding(
                                    kind = "file_declared_as_value_input",
                                    severity = "error",
                                    projectPath = projectPath,
                                    taskPath = task.path,
                                    propertyKey = propertyName,
                                    matchedKind = unwrapped.javaClass.simpleName,
                                    detail = "Task '${task.path}' declares file/path value '$propertyName' as `@Input` instead of `@InputFile`/`@InputDirectory`.",
                                    remediation = "Replace `@Input` / `inputs.property` on '$propertyName' with `@InputFile`/`@InputDirectory` and `@PathSensitive(PathSensitivity.RELATIVE)`."
                                )
                            )
                        }
                    }

                    if (!shouldSkipStandardTaskPropertyForLeakCheck(task.name, propertyName) &&
                        !propertyName.startsWith("rootSpec$")
                    ) {
                        val nonDetReason = detectNonDeterministicValueReason(unwrapped)
                        if (nonDetReason != null) {
                            out.add(
                                ConfigLeakFinding(
                                    kind = "non_deterministic_input_value",
                                    severity = "error",
                                    projectPath = projectPath,
                                    taskPath = task.path,
                                    propertyKey = propertyName,
                                    matchedKind = nonDetReason,
                                    detail = "Task '${task.path}' @Input property '$propertyName' has a non-deterministic value ($nonDetReason).",
                                    remediation = "Pass deterministic primitive/String/Serializable values without lambdas, identity-hash toString(), or non-static transient fields."
                                )
                            )
                        }
                    }
                }
            })
        }
    }

    private fun detectNonDeterministicValueReason(unwrapped: Any): String? {
        val cls = unwrapped.javaClass
        val clsName = cls.name
        if (clsName.contains("\$\$Lambda")) {
            if (clsName.startsWith("org.gradle.")) return null
            return "lambda_value"
        }
        if (unwrapped is String) {
            if (unwrapped.contains("\$\$Lambda")) return "lambda_string"
            return null
        }
        if (unwrapped is Number || unwrapped is Boolean || unwrapped is Char || unwrapped is Enum<*> ||
            unwrapped is File || unwrapped is Path || unwrapped is RegularFile || unwrapped is Directory ||
            unwrapped is ByteArray
        ) {
            return null
        }
        if (unwrapped is Iterable<*>) {
            for (elem in unwrapped) {
                if (elem != null) {
                    val r = detectNonDeterministicValueReason(elem)
                    if (r != null) return r
                }
            }
            return null
        }
        if (unwrapped is Map<*, *>) {
            for ((k, v) in unwrapped) {
                if (isRewindInternalMapEntry(k, v)) continue
                if (k != null) {
                    val r = detectNonDeterministicValueReason(k)
                    if (r != null) return r
                }
                if (v != null) {
                    val r = detectNonDeterministicValueReason(v)
                    if (r != null) return r
                }
            }
            return null
        }
        if (unwrapped is Array<*>) {
            for (elem in unwrapped) {
                if (elem != null) {
                    val r = detectNonDeterministicValueReason(elem)
                    if (r != null) return r
                }
            }
            return null
        }

        if (unwrapped is Serializable &&
            !clsName.startsWith("java.") &&
            !clsName.startsWith("javax.") &&
            !clsName.startsWith("kotlin.") &&
            !clsName.startsWith("org.gradle.") &&
            !clsName.startsWith("groovy.") &&
            !clsName.startsWith("com.sun.") &&
            !clsName.startsWith("sun.") &&
            !clsName.startsWith("org.apache.") &&
            !clsName.startsWith("com.google.")
        ) {
            var cur: Class<*>? = cls
            while (cur != null && cur != Any::class.java &&
                !cur.name.startsWith("java.") &&
                !cur.name.startsWith("kotlin.") &&
                !cur.name.startsWith("org.gradle.")
            ) {
                for (field in cur.declaredFields) {
                    if (!field.isSynthetic &&
                        Modifier.isTransient(field.modifiers) &&
                        !Modifier.isStatic(field.modifiers)
                    ) {
                        return "serializable_transient_field:${field.name}"
                    }
                }
                cur = cur.superclass
            }
        }

        if (clsName.startsWith("org.gradle.") ||
            clsName.startsWith("java.") ||
            clsName.startsWith("javax.") ||
            clsName.startsWith("kotlin.") ||
            clsName.startsWith("groovy.")
        ) {
            return null
        }

        val overridesToString = runCatching {
            cls.getMethod("toString").declaringClass != Any::class.java
        }.getOrDefault(false)
        if (!overridesToString || QUALIFIED_IDENTITY_REGEX.containsMatchIn(unwrapped.toString())) {
            return "identity_hash_toString"
        }
        return null
    }

    private fun collectCustomTaskReflectionLeaks(
        task: Task,
        projectPath: String,
        rootDir: File,
        out: MutableList<ConfigLeakFinding>
    ) {
        val baseClass = unwrapGradleGeneratedClass(task.javaClass)
        val baseName = baseClass.name
        if (baseName.startsWith("org.gradle.") ||
            baseName.startsWith("org.jetbrains.kotlin.") ||
            baseName.startsWith("java.") ||
            baseName.startsWith("groovy.") ||
            task.name.startsWith("rewind")
        ) {
            return
        }

        val rootPath = rootDir.canonicalFile.toPath().normalize()
        val declaredInputPaths = runCatching { task.inputs.files.files }.getOrDefault(emptySet())
            .map { it.canonicalFile.toPath().normalize() }
        val declaredOutputPaths = runCatching { task.outputs.files.files }.getOrDefault(emptySet())
            .map { it.canonicalFile.toPath().normalize() }
        val tempDirPath = runCatching { task.temporaryDir.canonicalFile.toPath().normalize() }.getOrNull()
        val buildTmpPath = runCatching {
            task.project.layout.buildDirectory.dir("tmp").get().asFile.canonicalFile.toPath().normalize()
        }.getOrNull()

        var cls: Class<*>? = baseClass
        val checkedGetters = HashSet<String>()
        while (cls != null && cls != Any::class.java &&
            !cls.name.startsWith("org.gradle.")
        ) {
            for (method in cls.declaredMethods) {
                if (method.isSynthetic || method.isBridge) continue
                if (!Modifier.isPublic(method.modifiers) || Modifier.isStatic(method.modifiers)) continue
                if (method.parameterCount != 0 || method.returnType == Void.TYPE) continue

                val mName = method.name
                val isGetter = (mName.startsWith("get") && mName.length > 3 && mName[3].isUpperCase()) ||
                    (mName.startsWith("is") && mName.length > 2 && mName[2].isUpperCase() &&
                        (method.returnType == Boolean::class.javaPrimitiveType || method.returnType == Boolean::class.javaObjectType))
                if (!isGetter) continue
                if (mName in STANDARD_TASK_GETTERS || !checkedGetters.add(mName)) continue

                val propName = if (mName.startsWith("get")) {
                    mName[3].lowercaseChar() + mName.substring(4)
                } else {
                    mName[2].lowercaseChar() + mName.substring(3)
                }
                val annotations = buildList {
                    val visited = mutableSetOf<Class<*>>()
                    fun collect(type: Class<*>?) {
                        if (type == null || !visited.add(type)) return
                        type.declaredMethods.filter { it.name == mName && it.parameterCount == 0 }
                            .forEach { addAll(it.annotations) }
                        type.declaredFields.filter { it.name == propName || (mName.startsWith("is") && it.name == mName) }
                            .forEach { addAll(it.annotations) }
                        type.interfaces.forEach(::collect)
                        collect(type.superclass)
                    }
                    collect(cls)
                }

                val hasGradleAnnotation = annotations.any { ann ->
                    val annPkg = ann.annotationClass.java.packageName
                    annPkg.startsWith("org.gradle.api.tasks") ||
                        annPkg.startsWith("org.gradle.work") ||
                        ann.annotationClass.java.name == "org.gradle.api.services.ServiceReference" ||
                        ann.annotationClass.java.name == "org.gradle.api.model.ReplacedBy" ||
                        ann.annotationClass.java.name == "javax.inject.Inject" ||
                        ann.annotationClass.java.name == "jakarta.inject.Inject"
                }

                if (!hasGradleAnnotation) {
                    out.add(
                        ConfigLeakFinding(
                            kind = "untracked_task_property",
                            severity = "error",
                            projectPath = projectPath,
                            taskPath = task.path,
                            propertyKey = propName,
                            matchedKind = cls.simpleName,
                            detail = "Custom task '${task.path}' (${cls.simpleName}) exposes public getter '$mName()' without a Gradle property annotation (@Input, @InputFiles, @OutputDirectory, @Internal, etc.).",
                            remediation = "Annotate '$propName' with the appropriate Gradle task property annotation (or `@Internal` if non-input state)."
                        )
                    )
                    continue
                }

                val isInternal = annotations.any { it.annotationClass.java == Internal::class.java }
                if (isInternal) {
                    val rawVal = runCatching {
                        method.isAccessible = true
                        method.invoke(task)
                    }.getOrNull()
                    val files = resolvePropertyFiles(rawVal)
                    for (f in files) {
                        val p = f.canonicalFile.toPath().normalize()
                        if (!Files.exists(p) || !p.startsWith(rootPath)) continue
                        if (isUnderAnyDir(p, declaredInputPaths) || isUnderAnyDir(p, declaredOutputPaths)) continue
                        if (tempDirPath != null && (p == tempDirPath || p.startsWith(tempDirPath))) continue
                        if (buildTmpPath != null && (p == buildTmpPath || p.startsWith(buildTmpPath))) continue
                        val isDotGradle = (0 until p.nameCount).any { p.getName(it).toString() == ".gradle" }
                        if (isDotGradle) continue

                        val disp = displayPath(p, rootPath)
                        out.add(
                            ConfigLeakFinding(
                                kind = "internal_property_read_by_action",
                                severity = "error",
                                projectPath = projectPath,
                                taskPath = task.path,
                                propertyKey = propName,
                                matchedKind = disp,
                                detail = "Custom task '${task.path}' @Internal property '$propName' references existing workspace path '$disp' outside declared inputs/outputs.",
                                remediation = "Promote '$propName' from `@Internal` to `@InputFile`/`@InputDirectory` with `@PathSensitive(PathSensitivity.RELATIVE)`."
                            )
                        )
                        break
                    }
                }
            }
            cls = cls.superclass
        }
    }

    internal fun collectProjectConfigLeaks(project: Project): List<ConfigLeakFinding> {
        val findings = mutableListOf<ConfigLeakFinding>()
        findings.addAll(collectDynamicDependencyLeaks(project))

        runCatching {
            for (repo in project.repositories.toList()) {
                if (repo is MavenArtifactRepository &&
                    (repo.javaClass.name.contains("MavenLocal", ignoreCase = true) ||
                        repo.name == "MavenLocal")
                ) {
                    findings.add(
                        ConfigLeakFinding(
                            kind = "maven_local_repository",
                            severity = "error",
                            projectPath = project.path,
                            configurationName = repo.name,
                            matchedKind = "mavenLocal",
                            detail = "Project '${project.path}' declares `mavenLocal()` repository ('${repo.name}'), leaking user-home ~/.m2 artifacts into build resolution.",
                            remediation = "Remove `mavenLocal()` from `repositories { ... }` or restrict it with strict `content { includeGroup(...) }` and use immutable remote repositories."
                        )
                    )
                }
            }
        }

        findings.addAll(collectUnscopedMultiRepoShadowingLeaks(project))

        val ignorePatterns = collectRuntimeClasspathIgnorePatterns(project)
        if (ignorePatterns.isNotEmpty()) {
            val ignoresServiceLoader = ignorePatterns.any { pat ->
                pat.contains("META-INF/services", ignoreCase = true) ||
                    RewindArtifactAuditor.matchesAnyPattern("META-INF/services/com.example.Service", listOf(pat))
            }

            if (ignoresServiceLoader) {
                findings.add(
                    ConfigLeakFinding(
                        kind = "ignored_classpath_resource_read",
                        severity = "error",
                        projectPath = project.path,
                        propertyKey = ignorePatterns.firstOrNull { it.contains("META-INF/services", ignoreCase = true) }
                            ?: "META-INF/services/**",
                        matchedKind = "runtimeClasspath_ignore_service_loader",
                        detail = "Project '${project.path}' ignores ServiceLoader descriptors (`META-INF/services/**`) in `normalization.runtimeClasspath`, which can cause false cache hits.",
                        remediation = "Do not ignore `META-INF/services/**` in `normalization.runtimeClasspath`."
                    )
                )
            }
        }

        return findings
    }

    /**
     * Detects projects declaring multiple remote repositories without `content { ... }`
     * or `exclusiveContent { ... }` scoping, which risks cross-repository shadowing.
     */
    internal fun collectUnscopedMultiRepoShadowingLeaks(project: Project): List<ConfigLeakFinding> {
        val repos = runCatching { project.repositories.toList() }.getOrDefault(emptyList())
        val remoteRepos = repos.filter(::isRemoteRepository)
        if (remoteRepos.size < 2) return emptyList()
        if (hasExclusiveContentConfigured(project.repositories)) return emptyList()
        if (remoteRepos.any(::hasRepositoryContentScoping)) return emptyList()

        val repoNames = remoteRepos.map { it.name }
        val repoSummary = repoNames.joinToString(", ")
        return listOf(
            ConfigLeakFinding(
                kind = "unscoped_multi_repo_shadowing",
                severity = "warning",
                projectPath = project.path,
                configurationName = repoSummary,
                propertyKey = repoSummary,
                matchedKind = "unscoped_multi_repo",
                detail = "Project '${project.path}' declares ${remoteRepos.size} remote repositories ($repoSummary) with no content { ... } or exclusiveContent { ... } scoping, risking cross-repository dependency shadowing and non-deterministic resolution.",
                remediation = "Scope each repository using Gradle exclusiveContent { forRepository { ... }; filter { includeGroup(\"com.example\") } } or content { includeGroupByRegex(\"...\") } so each coordinate resolves from a single authoritative repository."
            )
        )
    }

    private fun isRemoteRepository(repo: ArtifactRepository): Boolean {
        if (repo.javaClass.name.contains("MavenLocal", ignoreCase = true) || repo.name == "MavenLocal") {
            return false
        }
        return when (repo) {
            is MavenArtifactRepository -> {
                val scheme = runCatching { repo.url?.scheme?.lowercase() }.getOrNull()
                scheme == "http" || scheme == "https"
            }
            is IvyArtifactRepository -> {
                val scheme = runCatching { repo.url?.scheme?.lowercase() }.getOrNull()
                scheme == "http" || scheme == "https"
            }
            else -> false
        }
    }

    private fun readRepoFieldInHierarchy(target: Any, fieldName: String): Any? {
        var cls: Class<*>? = target.javaClass
        while (cls != null && cls != Any::class.java) {
            val current = cls
            val field = runCatching { current.getDeclaredField(fieldName) }.getOrNull()
            if (field != null) {
                return runCatching {
                    field.isAccessible = true
                    field.get(target)
                }.getOrNull()
            }
            cls = cls.superclass
        }
        return null
    }

    private fun invokeRepoNoArgMethod(target: Any, methodName: String): Any? {
        var cls: Class<*>? = target.javaClass
        while (cls != null && cls != Any::class.java) {
            val current = cls
            val method = runCatching { current.getDeclaredMethod(methodName) }.getOrNull()
            if (method != null && method.parameterCount == 0) {
                return runCatching {
                    method.isAccessible = true
                    method.invoke(target)
                }.getOrNull()
            }
            cls = cls.superclass
        }
        return runCatching {
            target.javaClass.methods.firstOrNull { it.name == methodName && it.parameterCount == 0 }?.invoke(target)
        }.getOrNull()
    }

    private fun isNonEmptyCollectionOrMap(value: Any?): Boolean = when (value) {
        is Collection<*> -> value.isNotEmpty()
        is Map<*, *> -> value.isNotEmpty()
        else -> false
    }

    private fun hasExclusiveContentConfigured(repositories: Any): Boolean =
        readRepoFieldInHierarchy(repositories, "exclusiveContentInUse") == true

    private fun hasRepositoryContentScoping(repo: ArtifactRepository): Boolean {
        val descriptor = readRepoFieldInHierarchy(repo, "repositoryContentDescriptor")
            ?: invokeRepoNoArgMethod(repo, "getRepositoryDescriptorCopy")

        if (descriptor != null) {
            val descriptorChecks = listOf(
                "getIncludeSpecs" to "includeSpecs",
                "getExcludeSpecs" to "excludeSpecs",
                "getIncludedConfigurations" to "includedConfigurations",
                "getExcludedConfigurations" to "excludedConfigurations",
                "getRequiredAttributes" to "requiredAttributes"
            )
            for ((getter, field) in descriptorChecks) {
                if (isNonEmptyCollectionOrMap(invokeRepoNoArgMethod(descriptor, getter)) ||
                    isNonEmptyCollectionOrMap(readRepoFieldInHierarchy(descriptor, field))
                ) {
                    return true
                }
            }

            if (readRepoFieldInHierarchy(descriptor, "includeReleases") == false ||
                readRepoFieldInHierarchy(descriptor, "includeSnapshots") == false ||
                readRepoFieldInHierarchy(descriptor, "snapshotsOnly") == true ||
                readRepoFieldInHierarchy(descriptor, "releasesOnly") == true
            ) {
                return true
            }
        }

        val repoChecks = listOf(
            "getIncludedConfigurations" to "includedConfigurations",
            "getExcludedConfigurations" to "excludedConfigurations",
            "getRequiredAttributes" to "requiredAttributes"
        )
        for ((getter, field) in repoChecks) {
            if (isNonEmptyCollectionOrMap(invokeRepoNoArgMethod(repo, getter)) ||
                isNonEmptyCollectionOrMap(readRepoFieldInHierarchy(repo, field))
            ) {
                return true
            }
        }

        return false
    }

    // Reading classpathResourceFilter or EvaluatableFilter.getState() finalizes Gradle's filter and prevents subsequent ignore calls.
    internal fun collectRuntimeClasspathIgnorePatterns(project: Project): List<String> = runCatching {
        fun hierarchy(obj: Any) = generateSequence<Class<*>>(obj.javaClass) { it.superclass }
        fun field(obj: Any, name: String): Any? = hierarchy(obj)
            .flatMap { it.declaredFields.asSequence() }.firstOrNull { it.name == name }
            ?.apply { isAccessible = true }?.get(obj)

        val filter = field(project.normalization.runtimeClasspath, "resourceFilter") ?: return emptyList()
        val evaluated = field(filter, "value")
        val ignores = if (evaluated != null) {
            field(evaluated, "ignores") as? Collection<*>
                ?: (hierarchy(filter).flatMap { it.declaredMethods.asSequence() }
                    .firstOrNull { it.name == "getState" && it.parameterCount == 0 }
                    ?.apply { isAccessible = true }?.invoke(filter) as? Collection<*>)
        } else {
            field(filter, "builder")?.let { builder ->
                builder.javaClass.methods.firstOrNull { it.name == "build" && it.parameterCount == 0 }
                    ?.invoke(builder) as? Collection<*>
            }
        }
        ignores.orEmpty().filterIsInstance<String>().sorted()
    }.getOrDefault(emptyList())

    internal fun checkIgnoredClasspathReads(
        projectIgnores: Map<String, List<String>>,
        tracedReads: Map<String, Set<Path>>,
        rootDir: File
    ): List<ConfigLeakFinding> {
        if (projectIgnores.isEmpty() || tracedReads.isEmpty()) return emptyList()
        val rootPath = rootDir.canonicalFile.toPath().normalize()
        val findings = mutableListOf<ConfigLeakFinding>()
        for ((taskPath, paths) in tracedReads) {
            val projPath = taskPath.lastIndexOf(':').let { idx -> if (idx <= 0) ":" else taskPath.substring(0, idx) }
            val patterns = (projectIgnores[projPath].orEmpty() + projectIgnores[":"].orEmpty()).distinct()
            if (patterns.isEmpty()) continue
            for (p in paths) {
                val relCandidates = extractResourceRelativeCandidates(p, rootPath)
                val matchedPat = patterns.firstOrNull { pat ->
                    relCandidates.any { cand -> RewindArtifactAuditor.matchesAnyPattern(cand, listOf(pat)) }
                }
                if (matchedPat != null) {
                    val disp = displayPath(p, rootPath)
                    findings.add(
                        ConfigLeakFinding(
                            kind = "ignored_classpath_resource_read",
                            severity = "error",
                            projectPath = projPath,
                            taskPath = taskPath,
                            propertyKey = matchedPat,
                            matchedKind = disp,
                            detail = "Task '$taskPath' read '$disp', which matches `normalization.runtimeClasspath.ignore(\"$matchedPat\")`.",
                            remediation = "Remove '$matchedPat' from `normalization.runtimeClasspath.ignore(...)` because tasks read this resource at execution time."
                        )
                    )
                }
            }
        }
        return findings
    }

    private fun extractResourceRelativeCandidates(path: Path, rootPath: Path): List<String> {
        val norm = path.toString().replace('\\', '/')
        val out = LinkedHashSet<String>()
        out.add(displayPath(path, rootPath))
        for (marker in listOf("/build/resources/main/", "/build/resources/test/", "/src/main/resources/", "/src/test/resources/", "/resources/")) {
            val idx = norm.indexOf(marker)
            if (idx >= 0) {
                out.add(norm.substring(idx + marker.length))
            }
        }
        path.fileName?.toString()?.let { out.add(it) }
        return out.toList()
    }

    internal fun collectGraphConfigLeaks(
        rootProject: Project,
        projectsToInspect: List<Project>
    ): List<ConfigLeakFinding> {
        val findings = mutableListOf<ConfigLeakFinding>()
        val allTasks = mutableListOf<Task>()
        for (p in projectsToInspect) {
            for (name in p.tasks.names.toList()) {
                runCatching { p.tasks.getByName(name) }.getOrNull()?.let { allTasks.add(it) }
            }
        }
        val activeTasks = allTasks.filter { it.actions.isNotEmpty() && !it.name.startsWith("rewind") }

        // 1. broken_provider_task_wiring
        if (activeTasks.size > 1) {
            val allByPath = allTasks.associateBy { it.path }
            val hardPreds = LinkedHashMap<String, MutableSet<String>>(allTasks.size)
            for (t in allTasks) hardPreds[t.path] = linkedSetOf()
            for (t in allTasks) {
                val preds = hardPreds.getValue(t.path)
                val deps = runCatching { t.taskDependencies.getDependencies(t) }.getOrDefault(emptySet())
                val inputDeps = runCatching { t.inputs.files.buildDependencies.getDependencies(t) }.getOrDefault(emptySet())
                val cpDeps = when (t) {
                    is AbstractCompile -> runCatching { t.classpath.buildDependencies.getDependencies(t) }.getOrDefault(emptySet())
                    is Test -> runCatching { t.classpath.buildDependencies.getDependencies(t) }.getOrDefault(emptySet())
                    is JavaExec -> runCatching { t.classpath.buildDependencies.getDependencies(t) }.getOrDefault(emptySet())
                    else -> emptySet()
                }
                for (d in deps + inputDeps + cpDeps) {
                    if (d.path != t.path && d.path in allByPath) {
                        preds.add(d.path)
                    }
                }
            }

            val rootPath = rootProject.projectDir.canonicalFile.toPath().normalize()
            val producerOutputs = LinkedHashMap<String, List<Path>>()
            for (producer in activeTasks) {
                val outs = runCatching { producer.outputs.files.files }.getOrDefault(emptySet())
                    .map { it.canonicalFile.toPath().normalize() }
                    .filter { isUnderBuildDirExcludingTmp(it) }
                if (outs.isNotEmpty()) {
                    producerOutputs[producer.path] = outs
                }
            }

            for (consumer in activeTasks) {
                val ins = runCatching { consumer.inputs.files.files }.getOrDefault(emptySet())
                    .map { it.canonicalFile.toPath().normalize() }
                    .filter { isUnderBuildDirExcludingTmp(it) }
                if (ins.isEmpty()) continue
                val hardAncestors = collectAncestors(hardPreds, consumer.path)
                for ((producerPath, outPaths) in producerOutputs) {
                    if (producerPath == consumer.path || producerPath in hardAncestors) continue
                    for (inP in ins) {
                        val matchedOut = outPaths.firstOrNull { outP -> pathsOverlap(inP, outP) }
                        if (matchedOut != null) {
                            val disp = displayPath(overlappingPath(inP, matchedOut), rootPath)
                            findings.add(
                                ConfigLeakFinding(
                                    kind = "broken_provider_task_wiring",
                                    severity = "error",
                                    projectPath = consumer.project.path,
                                    taskPath = consumer.path,
                                    propertyKey = producerPath,
                                    matchedKind = disp,
                                    detail = "Task '${consumer.path}' consumes build path '$disp' produced by '$producerPath' without `buildDependencies` or `dependsOn` to '$producerPath'.",
                                    remediation = "Wire the input using a `TaskProvider` (e.g. `producerTask.flatMap { ... }`) or `dependsOn(\"$producerPath\")` instead of a raw `layout.buildDirectory` path."
                                )
                            )
                            break
                        }
                    }
                }
            }
        }

        // 2. unsynchronized_shared_build_service
        runCatching {
            val registrations = rootProject.gradle.sharedServices.registrations.toList()
            for (reg in registrations) {
                val serviceName = reg.name
                if (serviceName.startsWith("rewind", ignoreCase = true)) continue
                val serviceProvider = reg.service
                val serviceType = (serviceProvider as? BuildServiceProvider<*, *>)?.type ?: serviceProvider.javaClass
                val typeName = serviceType.name
                if (typeName.startsWith("org.gradle.") ||
                    typeName.startsWith("org.jetbrains.kotlin.") ||
                    typeName.startsWith("dev.rewind.")
                ) {
                    continue
                }
                if (OperationCompletionListener::class.java.isAssignableFrom(serviceType)) {
                    continue
                }

                val maxParallel = reg.maxParallelUsages.orNull
                val usingTasks = mutableListOf<String>()
                for (t in allTasks) {
                    val ti = t as? TaskInternal
                    val req = runCatching { ti?.requiredServices }.getOrNull()
                    val isRequired = req != null && (
                        runCatching { req.isServiceRequired(serviceProvider) }.getOrDefault(false) ||
                            runCatching {
                                req.elements.any { BuildServiceProvider.isSameService(it, serviceProvider) }
                            }.getOrDefault(false) ||
                            runCatching {
                                req.searchServices().any { BuildServiceProvider.isSameService(it, serviceProvider) }
                            }.getOrDefault(false)
                        )
                    var hasServiceRef = false
                    if (!isRequired) {
                        runCatching {
                            visitAllTaskProperties(t, object : PropertyVisitor {
                                override fun visitServiceReference(
                                    propertyName: String,
                                    optional: Boolean,
                                    value: PropertyValue,
                                    serviceNameRef: String?,
                                    serviceTypeRef: Class<out BuildService<*>>
                                ) {
                                    if (serviceNameRef == serviceName || serviceType.isAssignableFrom(serviceTypeRef)) {
                                        hasServiceRef = true
                                    }
                                }
                            })
                        }
                    }
                    if (isRequired || hasServiceRef) {
                        usingTasks.add(t.path)
                    }
                }

                if (usingTasks.isEmpty() || maxParallel == null) {
                    val missingParts = mutableListOf<String>()
                    if (usingTasks.isEmpty()) missingParts.add("`usesService(...)` / `@ServiceReference`")
                    if (maxParallel == null) missingParts.add("`maxParallelUsages`")
                    findings.add(
                        ConfigLeakFinding(
                            kind = "unsynchronized_shared_build_service",
                            severity = "error",
                            projectPath = rootProject.path,
                            taskPath = usingTasks.firstOrNull(),
                            propertyKey = serviceName,
                            matchedKind = typeName,
                            detail = "BuildService '$serviceName' ($typeName) is registered without ${missingParts.joinToString(" and ")}, risking concurrent unsynchronized access across workers.",
                            remediation = "Configure `maxParallelUsages.set(1)` (or appropriate concurrency limit) on '$serviceName' and declare `usesService(...)` or `@ServiceReference` on every consuming task."
                        )
                    )
                }
            }
        }

        return findings
    }

    private fun resolveGradleUserHomePath(): Path? {
        val env = System.getenv("GRADLE_USER_HOME")?.trim()?.takeIf { it.isNotEmpty() }
        val dir = if (env != null) {
            File(env)
        } else {
            val home = System.getProperty("user.home")?.trim()?.takeIf { it.isNotEmpty() } ?: return null
            File(home, ".gradle")
        }
        return runCatching { dir.canonicalFile.toPath().normalize() }.getOrNull()
    }

    private fun isPrefixUnder(path: Path, dir: Path): Boolean {
        if (hasParentSegment(path) || hasParentSegment(dir)) return false
        return path == dir || path.startsWith(dir)
    }

    private fun isUnderAnyDir(path: Path, dirs: Collection<Path>): Boolean {
        if (hasParentSegment(path)) return false
        return dirs.any { d -> !hasParentSegment(d) && (path == d || path.startsWith(d)) }
    }

    private fun isPathInBuildResources(path: Path): Boolean {
        val s = path.toString().replace('\\', '/')
        return s.contains("/build/resources/")
    }

    private fun isPathInBuildClassesOrResources(path: Path): Boolean {
        val s = path.toString().replace('\\', '/')
        return s.contains("/build/classes/") || s.contains("/build/resources/")
    }

    private fun isUnderBuildDirExcludingTmp(path: Path): Boolean {
        val s = path.toString().replace('\\', '/')
        val idx = s.indexOf("/build/")
        if (idx < 0) return false
        val after = s.substring(idx + "/build/".length)
        return !after.startsWith("tmp/") && after != "tmp" &&
            !after.startsWith("reports/rewind/") && after != "reports/rewind"
    }

    internal fun deduplicateConfigLeaks(findings: List<ConfigLeakFinding>): List<ConfigLeakFinding> {
        val seen = HashSet<String>()
        val result = mutableListOf<ConfigLeakFinding>()
        for (f in findings) {
            val key = when (f.kind) {
                "dynamic_dependency_version", "snapshot_dependency_version" -> "${f.kind}|${f.projectPath}|${f.dependency}"
                "unscoped_multi_repo_shadowing" -> "${f.kind}|${f.projectPath}"
                else -> "${f.kind}|${f.projectPath}|${f.taskPath}|${f.configurationName}|${f.propertyKey}|${f.dependency}|${f.matchedKind}"
            }
            if (seen.add(key)) {
                result.add(f)
            }
        }
        return result
    }

    internal data class TaskIoIngestResult(
        val filesByTask: Map<String, Set<Path>>,
        val envByTask: Map<String, Set<String>>,
        val sysPropsByTask: Map<String, Set<String>>,
        val fileIsDirByTask: Map<String, Map<Path, Boolean>> = emptyMap(),
        val enumeratedDirsByTask: Map<String, Set<Path>> = emptyMap()
    )

    private val FORKED_PID_MANIFEST_FILE_REGEX = Regex(".*-pid[0-9]+\\.json$")

    internal fun ingestTaskIoManifests(
        dirs: Collection<File>,
        rootDir: File,
        expectedInvocationId: String? = null
    ): TaskIoIngestResult {
        val filesByTask = LinkedHashMap<String, MutableSet<Path>>()
        val fileIsDirByTask = LinkedHashMap<String, MutableMap<Path, Boolean>>()
        val enumeratedDirsByTask = LinkedHashMap<String, MutableSet<Path>>()
        val envByTask = LinkedHashMap<String, MutableSet<String>>()
        val sysPropsByTask = LinkedHashMap<String, MutableSet<String>>()

        val rootPath = rootDir.canonicalFile.toPath().normalize()
        val rootLex = lexicalizePreservingSymlinks(rootDir.toPath())
        val userHomeRaw = System.getProperty("user.home")?.trim()?.takeIf { it.isNotEmpty() }
        val userHomeLex = userHomeRaw?.let { lexicalizePreservingSymlinks(File(it).toPath()) }
        val userHomePath = userHomeRaw?.let { runCatching { File(it).canonicalFile.toPath().normalize() }.getOrNull() }

        fun alignRawPath(raw: String, allowLegacyParentResolution: Boolean): Path {
            val f = File(raw).let { if (it.isAbsolute) it else File(rootDir, raw) }
            val rawPath = f.toPath()
            return if (allowLegacyParentResolution && hasParentSegment(rawPath)) {
                resolvePathPreservingSymlinks(rawPath)
            } else {
                alignKnownRootPrefix(rawPath, rootLex, rootPath, userHomeLex, userHomePath)
            }
        }

        fun addObservedFile(taskPath: String, raw: String, allowLegacyParentResolution: Boolean, isDirAtAccess: Boolean?) {
            if (raw.isBlank()) return
            val p = alignRawPath(raw, allowLegacyParentResolution)
            filesByTask.computeIfAbsent(taskPath) { LinkedHashSet() }.add(p)
            if (isDirAtAccess != null) {
                val map = fileIsDirByTask.computeIfAbsent(taskPath) { LinkedHashMap() }
                val prev = map[p]
                map[p] = if (prev == null) isDirAtAccess else (prev && isDirAtAccess)
            }
        }

        fun isForkedManifestEntry(obj: Map<*, *>, fileName: String, isContainerShape: Boolean): Boolean {
            if (!isContainerShape) return true
            if (FORKED_PID_MANIFEST_FILE_REGEX.matches(fileName)) return true
            return obj.containsKey("readFiles") || obj.containsKey("readEntries") || obj.containsKey("enumeratedDirs")
        }

        fun ingestEntry(obj: Map<*, *>, fileName: String, isContainerShape: Boolean) {
            if (expectedInvocationId != null) {
                val entryInvId = RewindJson.asString(obj["invocationId"])?.takeIf { it.isNotBlank() }
                if (entryInvId != null) {
                    if (entryInvId != expectedInvocationId) return
                } else if (isForkedManifestEntry(obj, fileName, isContainerShape)) {
                    return
                }
            }
            val taskPath = RewindJson.asString(obj["taskPath"])?.takeIf { it.isNotBlank() } ?: return
            val rawEntries = obj["readEntries"] as? List<*>
            if (rawEntries != null) {
                for (item in rawEntries) {
                    val entryObj = item as? Map<*, *> ?: continue
                    val pathStr = RewindJson.asString(entryObj["path"]) ?: continue
                    val isDir = RewindJson.asBoolean(entryObj["isDirectory"], default = false)
                    addObservedFile(taskPath, pathStr, allowLegacyParentResolution = false, isDirAtAccess = isDir)
                }
                for (raw in RewindJson.asStringList(obj["observedInputs"])) {
                    addObservedFile(taskPath, raw, allowLegacyParentResolution = false, isDirAtAccess = null)
                }
            } else {
                for (raw in RewindJson.asStringList(obj["readFiles"])) {
                    addObservedFile(taskPath, raw, allowLegacyParentResolution = true, isDirAtAccess = null)
                }
                for (raw in RewindJson.asStringList(obj["observedInputs"])) {
                    addObservedFile(taskPath, raw, allowLegacyParentResolution = true, isDirAtAccess = null)
                }
            }
            for (rawDir in RewindJson.asStringList(obj["enumeratedDirs"])) {
                if (rawDir.isNotBlank()) {
                    enumeratedDirsByTask.computeIfAbsent(taskPath) { LinkedHashSet() }
                        .add(alignRawPath(rawDir, allowLegacyParentResolution = false))
                }
            }
            for (k in RewindJson.asStringList(obj["readEnv"])) {
                if (k.isNotBlank()) envByTask.computeIfAbsent(taskPath) { LinkedHashSet() }.add(k)
            }
            for (k in RewindJson.asStringList(obj["readSysProps"])) {
                if (k.isNotBlank()) sysPropsByTask.computeIfAbsent(taskPath) { LinkedHashSet() }.add(k)
            }
        }

        val uniqueDirs = dirs.mapNotNull { runCatching { it.canonicalFile }.getOrNull() }.distinct()
        for (dir in uniqueDirs) {
            if (!dir.isDirectory) continue
            val files = dir.listFiles { f -> f.isFile && f.name.endsWith(".json") }
                ?.sortedBy { it.name }
                ?: continue
            for (file in files) {
                runCatching {
                    val parsed = RewindJson.parse(file.readText())
                    when (parsed) {
                        is List<*> -> {
                            for (item in parsed) {
                                (item as? Map<*, *>)?.let { ingestEntry(it, file.name, isContainerShape = true) }
                            }
                        }
                        is Map<*, *> -> {
                            val tasksArr = parsed["tasks"] as? List<*>
                            if (tasksArr != null) {
                                for (item in tasksArr) {
                                    (item as? Map<*, *>)?.let { ingestEntry(it, file.name, isContainerShape = true) }
                                }
                            } else {
                                ingestEntry(parsed, file.name, isContainerShape = false)
                            }
                        }
                    }
                }
            }
        }

        return TaskIoIngestResult(filesByTask, envByTask, sysPropsByTask, fileIsDirByTask, enumeratedDirsByTask)
    }

    private class CompiledTreeSpec(
        val tree: CapturedInputTreeSpec,
        private val specs: List<org.gradle.api.specs.Spec<FileTreeElement>>
    ) {
        private val candidateRoots: List<Path> = listOf(tree.lexicalDir, tree.resolvedDir, tree.canonicalDir)
            .distinct()
            .filter { !hasParentSegment(it) }

        fun matchesRegularFile(readPath: Path): Boolean {
            if (hasParentSegment(readPath)) return false
            for (root in candidateRoots) {
                if (readPath == root || !readPath.startsWith(root)) continue
                val rel = root.relativize(readPath)
                if (rel.nameCount == 0) continue
                val segs = Array(rel.nameCount) { idx -> rel.getName(idx).toString() }
                var allSatisfied = true
                for (spec in specs) {
                    var ancOk = true
                    for (i in 0 until (segs.size - 1)) {
                        val ancRel = RelativePath(false, *segs.copyOfRange(0, i + 1))
                        val ancElem = PathFileTreeElement(root.resolve(ancRel.pathString).toFile(), ancRel, dir = true)
                        if (!spec.isSatisfiedBy(ancElem)) {
                            ancOk = false
                            break
                        }
                    }
                    if (!ancOk) {
                        allSatisfied = false
                        break
                    }
                    val leafRel = RelativePath(true, *segs)
                    val leafElem = PathFileTreeElement(readPath.toFile(), leafRel, dir = false)
                    if (!spec.isSatisfiedBy(leafElem)) {
                        allSatisfied = false
                        break
                    }
                }
                if (allSatisfied) return true
            }
            return false
        }

        fun matchesEnumeratedDir(dirPath: Path): Boolean {
            if (hasParentSegment(dirPath)) return false
            for (root in candidateRoots) {
                if (dirPath == root) return true
                if (!dirPath.startsWith(root)) continue
                val rel = root.relativize(dirPath)
                if (rel.nameCount == 0) return true
                val segs = Array(rel.nameCount) { idx -> rel.getName(idx).toString() }
                var allSatisfied = true
                for (spec in specs) {
                    for (i in 0 until segs.size) {
                        val ancRel = RelativePath(false, *segs.copyOfRange(0, i + 1))
                        val ancElem = PathFileTreeElement(root.resolve(ancRel.pathString).toFile(), ancRel, dir = true)
                        if (!spec.isSatisfiedBy(ancElem)) {
                            allSatisfied = false
                            break
                        }
                    }
                    if (!allSatisfied) break
                }
                if (allSatisfied) return true
            }
            return false
        }
    }

    private fun compileTreeSpecs(treeSpecs: List<CapturedInputTreeSpec>): List<CompiledTreeSpec> =
        treeSpecs.map { tree ->
            val layers = if (tree.layers.isEmpty()) listOf(SerializedPatternLayer()) else tree.layers
            val specs = layers.map { layer ->
                PatternSet().apply {
                    isCaseSensitive = layer.caseSensitive
                    if (layer.includes.isNotEmpty()) setIncludes(layer.includes)
                    if (layer.excludes.isNotEmpty()) setExcludes(layer.excludes)
                }.asSpec
            }
            CompiledTreeSpec(tree, specs)
        }

    private fun collectExecutableInputFindings(
        taskPath: String,
        executableRaw: String?,
        workingDir: File,
        fallbackResolvedPath: Path?,
        inputPropKeys: Set<String>,
        declaredInputExactPaths: Set<Path>,
        compiledTrees: List<CompiledTreeSpec>,
        rootPath: Path,
        javaHomePath: Path?,
        emit: (UndeclaredInputFinding) -> Unit
    ) {
        if (executableRaw.isNullOrBlank()) return
        val resolvedExe = resolveExecutableFile(executableRaw, workingDir)
        val resolvedPath = resolvedExe?.let { runCatching { it.canonicalFile.toPath().normalize() }.getOrNull() }
            ?: fallbackResolvedPath
        val insideRoot = resolvedPath != null && resolvedPath.startsWith(rootPath)
        val insideJavaHome = resolvedPath != null && javaHomePath != null && resolvedPath.startsWith(javaHomePath)
        val inInputs = resolvedPath != null && (
            resolvedPath in declaredInputExactPaths ||
                compiledTrees.any { it.matchesRegularFile(resolvedPath) }
            )
        val executableName = File(executableRaw).nameWithoutExtension.lowercase()
        val hasTrackedToolProp = inputPropKeys.any { key ->
            if (key == "executable") return@any false
            val tokens = key.split(PROPERTY_TOKEN_BOUNDARY).map { it.lowercase() }
            tokens.any { it in EXECUTABLE_TRACKED_PROP_TOKENS || it == executableName }
        }
        if (!insideRoot && !insideJavaHome && !inInputs && !hasTrackedToolProp) {
            val disp = resolvedPath?.let { displayPath(it, rootPath) } ?: executableRaw
            emit(
                UndeclaredInputFinding(
                    kind = "undeclared_executable_input",
                    taskPath = taskPath,
                    inputPath = disp,
                    executable = executableRaw,
                    detail = "Exec task '$taskPath' invokes external executable '$executableRaw' ($disp) outside rootDir and `inputs.files` without a version/hash/executable property.",
                    remediation = "Declare the executable or its version/checksum in `inputs.file` or `inputs.property(\"toolVersion\", ...)` on '$taskPath'."
                )
            )
        }
    }

    internal fun analyzeSerializedUndeclaredInputs(
        nodes: List<SerializedTaskMetadata>,
        rootDir: File,
        tracedFiles: Map<String, Set<Path>>,
        tracedEnv: Map<String, Set<String>>,
        tracedSysProps: Map<String, Set<String>>,
        taskOutcomes: Map<String, CacheTaskOutcome>,
        tracedFileIsDir: Map<String, Map<Path, Boolean>> = emptyMap(),
        tracedEnumeratedDirs: Map<String, Set<Path>> = emptyMap()
    ): List<UndeclaredInputFinding> {
        val rootPath = rootDir.canonicalFile.toPath().normalize()
        val rootLex = lexicalizePreservingSymlinks(rootDir.toPath())
        val userHomeRaw = System.getProperty("user.home")?.trim()?.takeIf { it.isNotEmpty() }
        val userHomeLex = userHomeRaw?.let { lexicalizePreservingSymlinks(File(it).toPath()) }
        val userHomePath = userHomeRaw?.let { runCatching { File(it).canonicalFile.toPath().normalize() }.getOrNull() }
        val javaHomePath = System.getProperty("java.home")?.trim()?.takeIf { it.isNotEmpty() }
            ?.let { runCatching { File(it).canonicalFile.toPath().normalize() }.getOrNull() }
        val gradleUserHomePath = resolveGradleUserHomePath()
        val userJavaPrefsPath = userHomePath?.resolve(".java")

        val findings = mutableListOf<UndeclaredInputFinding>()
        val seen = HashSet<String>()

        fun emit(finding: UndeclaredInputFinding) {
            val key = "${finding.kind}|${finding.taskPath}|${finding.inputPath}|${finding.propertyKey}|${finding.executable}"
            if (seen.add(key)) {
                findings.add(finding)
            }
        }

        for (node in nodes.sortedBy { it.taskPath }) {
            val taskName = node.taskPath.substringAfterLast(':')
            if (!node.hasActions || taskName.startsWith("rewind")) continue

            val declaredInputExactPaths = LinkedHashSet<Path>()
            val declaredRegularFileSnapshots = mutableListOf<CapturedEffectiveFile>()
            val hasStructuredCapture = node.capturedMatchedInputs.isNotEmpty() ||
                node.inputTreeSpecs.isNotEmpty() ||
                node.pendingFileRoots.isNotEmpty() ||
                node.pendingCollectionRoots.isNotEmpty()
            if (hasStructuredCapture) {
                for (snap in node.capturedMatchedInputs) {
                    val lex = stringToPreservedPath(snap.lexicalPath, rootDir, rootLex, rootPath, userHomeLex, userHomePath)
                    val resolved = stringToPreservedPath(snap.resolvedPath, rootDir, rootLex, rootPath, userHomeLex, userHomePath)
                    val canon = stringToPreservedPath(snap.canonicalPath, rootDir, rootLex, rootPath, userHomeLex, userHomePath)
                    declaredInputExactPaths.add(lex)
                    declaredInputExactPaths.add(resolved)
                    declaredInputExactPaths.add(canon)
                    declaredRegularFileSnapshots.add(
                        CapturedEffectiveFile(
                            lexicalPath = lex,
                            resolvedPath = resolved,
                            canonicalPath = canon,
                            isRegularFile = snap.isRegularFile
                        )
                    )
                }
            } else {
                for (raw in node.declaredInputs) {
                    val preserved = stringToPreservedPath(raw, rootDir, rootLex, rootPath, userHomeLex, userHomePath)
                    declaredInputExactPaths.add(preserved)
                    declaredRegularFileSnapshots.add(
                        CapturedEffectiveFile(
                            lexicalPath = preserved,
                            resolvedPath = preserved,
                            canonicalPath = preserved,
                            isRegularFile = true
                        )
                    )
                }
            }
            val declaredInputTreeSpecs = node.inputTreeSpecs.map { spec ->
                CapturedInputTreeSpec(
                    lexicalDir = stringToPreservedPath(spec.lexicalDir, rootDir, rootLex, rootPath, userHomeLex, userHomePath),
                    resolvedDir = stringToPreservedPath(spec.resolvedDir, rootDir, rootLex, rootPath, userHomeLex, userHomePath),
                    canonicalDir = stringToPreservedPath(spec.canonicalDir, rootDir, rootLex, rootPath, userHomeLex, userHomePath),
                    layers = spec.layers
                )
            }
            val pendingFileRoots = node.pendingFileRoots.map { r ->
                CapturedInputRoot(
                    lexicalPath = stringToPreservedPath(r.lexicalPath, rootDir, rootLex, rootPath, userHomeLex, userHomePath),
                    resolvedPath = stringToPreservedPath(r.resolvedPath, rootDir, rootLex, rootPath, userHomeLex, userHomePath),
                    canonicalPath = stringToPreservedPath(r.canonicalPath, rootDir, rootLex, rootPath, userHomeLex, userHomePath)
                )
            }
            val pendingCollectionRoots = node.pendingCollectionRoots.map { r ->
                CapturedInputRoot(
                    lexicalPath = stringToPreservedPath(r.lexicalPath, rootDir, rootLex, rootPath, userHomeLex, userHomePath),
                    resolvedPath = stringToPreservedPath(r.resolvedPath, rootDir, rootLex, rootPath, userHomeLex, userHomePath),
                    canonicalPath = stringToPreservedPath(r.canonicalPath, rootDir, rootLex, rootPath, userHomeLex, userHomePath)
                )
            }

            val declaredOutputs = node.declaredOutputs.map {
                stringToPreservedPath(it, rootDir, rootLex, rootPath, userHomeLex, userHomePath)
            }
            val classpathRoots = node.classpathRoots.map {
                stringToPreservedPath(it, rootDir, rootLex, rootPath, userHomeLex, userHomePath)
            }
            val tempDirPath = node.tempDirPath?.takeIf { it.isNotBlank() }?.let {
                stringToPreservedPath(it, rootDir, rootLex, rootPath, userHomeLex, userHomePath)
            }
            val inputPropKeys = node.inputPropKeys.toSet()

            val outcome = taskOutcomes[node.taskPath]
            val taskDidNotExecute = outcome?.outcome in NON_EXECUTED_TASK_OUTCOMES
            val observedForTask = if (taskDidNotExecute) {
                emptySet()
            } else {
                tracedFiles[node.taskPath].orEmpty().mapTo(LinkedHashSet()) {
                    preserveObservedReadPath(it, rootLex, rootPath, userHomeLex, userHomePath)
                }
            }
            val observedDirFlags = if (taskDidNotExecute) {
                emptyMap()
            } else {
                val outFlags = LinkedHashMap<Path, Boolean>()
                tracedFileIsDir[node.taskPath].orEmpty().forEach { (rawP, isDir) ->
                    val aligned = preserveObservedReadPath(rawP, rootLex, rootPath, userHomeLex, userHomePath)
                    val prev = outFlags[aligned]
                    outFlags[aligned] = if (prev == null) isDir else (prev && isDir)
                }
                outFlags
            }
            val enumeratedDirsForTask = if (taskDidNotExecute) {
                emptySet()
            } else {
                tracedEnumeratedDirs[node.taskPath].orEmpty().mapTo(LinkedHashSet()) {
                    preserveObservedReadPath(it, rootLex, rootPath, userHomeLex, userHomePath)
                }
            }

            val compiledTrees = compileCommonUndeclaredInputFindings(
                taskPath = node.taskPath,
                isExcludedBuiltin = node.isExcludedBuiltin,
                declaredInputExactPaths = declaredInputExactPaths,
                declaredInputDirPaths = emptyList(),
                declaredInputTreeSpecs = declaredInputTreeSpecs,
                pendingFileRoots = pendingFileRoots,
                pendingCollectionRoots = pendingCollectionRoots,
                declaredRegularFileSnapshots = declaredRegularFileSnapshots,
                declaredOutputs = declaredOutputs,
                classpathRoots = classpathRoots,
                tempDirPath = tempDirPath,
                inputPropKeys = inputPropKeys,
                observedForTask = observedForTask,
                observedDirFlags = observedDirFlags,
                enumeratedDirsForTask = enumeratedDirsForTask,
                envKeys = if (taskDidNotExecute) emptySet() else tracedEnv[node.taskPath].orEmpty(),
                sysPropKeys = if (taskDidNotExecute) emptySet() else tracedSysProps[node.taskPath].orEmpty(),
                outcome = outcome,
                rootPath = rootPath,
                userHomePath = userHomePath,
                javaHomePath = javaHomePath,
                gradleUserHomePath = gradleUserHomePath,
                userJavaPrefsPath = userJavaPrefsPath,
                emit = ::emit
            )

            if (!taskDidNotExecute) {
                val workingDir = node.workingDirPath?.takeIf { it.isNotBlank() }?.let(::File) ?: rootDir
                val fallbackExePath = node.resolvedExecutablePath?.takeIf { it.isNotBlank() }?.let {
                    stringToPreservedPath(it, rootDir, rootLex, rootPath, userHomeLex, userHomePath)
                }
                val effectiveExactForExe = LinkedHashSet(declaredInputExactPaths).apply {
                    for (r in pendingFileRoots) {
                        add(r.lexicalPath)
                        add(r.resolvedPath)
                        add(r.canonicalPath)
                    }
                    for (r in pendingCollectionRoots) {
                        add(r.lexicalPath)
                        add(r.resolvedPath)
                        add(r.canonicalPath)
                    }
                }
                collectExecutableInputFindings(
                    taskPath = node.taskPath,
                    executableRaw = node.executableRaw,
                    workingDir = workingDir,
                    fallbackResolvedPath = fallbackExePath,
                    inputPropKeys = inputPropKeys,
                    declaredInputExactPaths = effectiveExactForExe,
                    compiledTrees = compiledTrees,
                    rootPath = rootPath,
                    javaHomePath = javaHomePath,
                    emit = ::emit
                )
            }
        }

        return findings
    }

    private fun compileCommonUndeclaredInputFindings(
        taskPath: String,
        isExcludedBuiltin: Boolean,
        declaredInputExactPaths: Set<Path>,
        declaredInputDirPaths: Collection<Path>,
        declaredInputTreeSpecs: List<CapturedInputTreeSpec> = emptyList(),
        pendingFileRoots: List<CapturedInputRoot> = emptyList(),
        pendingCollectionRoots: List<CapturedInputRoot> = emptyList(),
        declaredRegularFileSnapshots: List<CapturedEffectiveFile>,
        declaredOutputs: List<Path>,
        classpathRoots: List<Path>,
        tempDirPath: Path?,
        inputPropKeys: Set<String>,
        observedForTask: Set<Path>,
        observedDirFlags: Map<Path, Boolean>,
        enumeratedDirsForTask: Set<Path> = emptySet(),
        envKeys: Set<String>,
        sysPropKeys: Set<String>,
        outcome: CacheTaskOutcome?,
        rootPath: Path,
        userHomePath: Path?,
        javaHomePath: Path?,
        gradleUserHomePath: Path?,
        userJavaPrefsPath: Path?,
        emit: (UndeclaredInputFinding) -> Unit
    ): List<CompiledTreeSpec> {
        val effectiveExactPaths = LinkedHashSet(declaredInputExactPaths)
        val effectiveFileSnapshots = declaredRegularFileSnapshots.toMutableList()
        val seenSnapshotPaths = declaredRegularFileSnapshots.mapTo(HashSet()) { it.canonicalPath }
        for (r in pendingFileRoots) {
            effectiveExactPaths.add(r.lexicalPath)
            effectiveExactPaths.add(r.resolvedPath)
            effectiveExactPaths.add(r.canonicalPath)
            if (!hasParentSegment(r.canonicalPath) && Files.isRegularFile(r.canonicalPath) && seenSnapshotPaths.add(r.canonicalPath)) {
                effectiveFileSnapshots.add(
                    CapturedEffectiveFile(
                        lexicalPath = r.lexicalPath,
                        resolvedPath = r.resolvedPath,
                        canonicalPath = r.canonicalPath,
                        isRegularFile = true
                    )
                )
            }
        }
        val effectiveTreeSpecs = declaredInputTreeSpecs.toMutableList()
        for (r in pendingCollectionRoots) {
            val isNowDir = (!hasParentSegment(r.canonicalPath) && Files.isDirectory(r.canonicalPath)) ||
                (!hasParentSegment(r.resolvedPath) && Files.isDirectory(r.resolvedPath)) ||
                (!hasParentSegment(r.lexicalPath) && Files.isDirectory(r.lexicalPath))
            if (isNowDir) {
                effectiveTreeSpecs.add(
                    CapturedInputTreeSpec(
                        lexicalDir = r.lexicalPath,
                        resolvedDir = r.resolvedPath,
                        canonicalDir = r.canonicalPath
                    )
                )
            } else {
                effectiveExactPaths.add(r.lexicalPath)
                effectiveExactPaths.add(r.resolvedPath)
                effectiveExactPaths.add(r.canonicalPath)
            }
        }
        val compiledTrees = compileTreeSpecs(effectiveTreeSpecs)

        fun isExcludedBoundaryPath(path: Path): Boolean {
            val inWorkspace = path.startsWith(rootPath)
            val inHome = userHomePath != null && path.startsWith(userHomePath)
            if (!inWorkspace && !inHome) return true
            if (javaHomePath != null && isPrefixUnder(path, javaHomePath)) return true
            if (gradleUserHomePath != null && isPrefixUnder(path, gradleUserHomePath)) return true
            if (userJavaPrefsPath != null && isPrefixUnder(path, userJavaPrefsPath)) return true
            if (tempDirPath != null && isPrefixUnder(path, tempDirPath)) return true
            if (isExcludedReadTracePath(path)) return true
            return false
        }

        // 1. undeclared_file_input (regular file reads & non-directory reads)
        for (readPath in observedForTask) {
            val unresolvedParent = hasParentSegment(readPath)
            if (!unresolvedParent && observedDirFlags[readPath] == true) continue
            if (isExcludedBoundaryPath(readPath)) continue
            if (!unresolvedParent && readPath in effectiveExactPaths) continue
            if (isUnderAnyDir(readPath, declaredInputDirPaths)) continue
            if (!unresolvedParent && compiledTrees.any { it.matchesRegularFile(readPath) }) continue
            if (isUnderAnyDir(readPath, classpathRoots)) continue
            if (isUnderAnyDir(readPath, declaredOutputs)) continue

            val disp = displayPath(readPath, rootPath)
            emit(
                UndeclaredInputFinding(
                    kind = "undeclared_file_input",
                    taskPath = taskPath,
                    inputPath = disp,
                    detail = "Task '$taskPath' read '$disp' at execution time outside its declared inputs.files/classpath/outputs.",
                    remediation = "Declare '$disp' as an `@InputFile`/`@InputDirectory` or `inputs.file(...)` on '$taskPath'."
                )
            )
        }

        // 1b. undeclared_file_input (directory enumerations such as Files.list / newDirectoryStream)
        for (dirPath in enumeratedDirsForTask) {
            val unresolvedParent = hasParentSegment(dirPath)
            if (isExcludedBoundaryPath(dirPath)) continue
            if (!unresolvedParent && isUnderAnyDir(dirPath, declaredInputDirPaths)) continue
            if (!unresolvedParent && compiledTrees.any { it.matchesEnumeratedDir(dirPath) }) continue
            if (!unresolvedParent && isUnderAnyDir(dirPath, classpathRoots)) continue
            if (!unresolvedParent && isUnderAnyDir(dirPath, declaredOutputs)) continue

            val disp = displayPath(dirPath, rootPath)
            emit(
                UndeclaredInputFinding(
                    kind = "undeclared_file_input",
                    taskPath = taskPath,
                    inputPath = disp,
                    detail = "Task '$taskPath' enumerated directory '$disp' at execution time outside its declared `@InputDirectory`/`FileTree`/classpath/outputs.",
                    remediation = "Declare '$disp' as an `@InputDirectory` or `inputs.dir(...)` / `fileTree(...)` on '$taskPath'."
                )
            )
        }

        // 2. unused_declared_input
        val hasFileTrace = observedForTask.isNotEmpty() || enumeratedDirsForTask.isNotEmpty()
        if (hasFileTrace && !isExcludedBuiltin && outcome != null && outcome.outcome == "EXECUTED" && !outcome.isIncremental) {
            for (decl in effectiveFileSnapshots) {
                if (!decl.isRegularFile) continue
                val used = decl.canonicalPath in observedForTask ||
                    decl.resolvedPath in observedForTask
                if (!used) {
                    val disp = displayPath(decl.canonicalPath, rootPath)
                    emit(
                        UndeclaredInputFinding(
                            kind = "unused_declared_input",
                            taskPath = taskPath,
                            inputPath = disp,
                            severity = "warning",
                            detail = "Custom task '$taskPath' declared input '$disp' but did not read it during non-incremental execution.",
                            remediation = "Remove unused input '$disp' from '$taskPath' (or verify tracing coverage) to avoid spurious cache invalidations."
                        )
                    )
                }
            }
        }

        // 3. undeclared_env_input
        for (envKey in envKeys) {
            if (isStandardEnvKey(envKey) || envKey in inputPropKeys) continue
            emit(
                UndeclaredInputFinding(
                    kind = "undeclared_env_input",
                    taskPath = taskPath,
                    propertyKey = envKey,
                    detail = "Task '$taskPath' read environment variable '$envKey' without declaring it in `inputs.properties`.",
                    remediation = "Bind `providers.environmentVariable(\"$envKey\")` into `inputs.property(...)` on '$taskPath'."
                )
            )
        }

        // 4. undeclared_sysprop_input
        for (sysKey in sysPropKeys) {
            if (isStandardSysPropKey(sysKey) || sysKey in inputPropKeys) continue
            emit(
                UndeclaredInputFinding(
                    kind = "undeclared_sysprop_input",
                    taskPath = taskPath,
                    propertyKey = sysKey,
                    detail = "Task '$taskPath' read system property '$sysKey' without declaring it in `inputs.properties`.",
                    remediation = "Bind `providers.systemProperty(\"$sysKey\")` into `inputs.property(...)` on '$taskPath'."
                )
            )
        }

        return compiledTrees
    }

    private fun buildMatchedInputPathSet(matchedFiles: Iterable<CapturedEffectiveFile>): Set<Path> {
        val out = LinkedHashSet<Path>()
        for (entry in matchedFiles) {
            out.add(entry.lexicalPath)
            out.add(entry.resolvedPath)
            out.add(entry.canonicalPath)
        }
        return out
    }

    internal fun analyzeUndeclaredInputs(
        tasks: List<Task>,
        rootDir: File,
        tracedFiles: Map<String, Set<Path>>,
        tracedEnv: Map<String, Set<String>>,
        tracedSysProps: Map<String, Set<String>>,
        taskOutcomes: Map<String, CacheTaskOutcome>,
        precomputedEffectiveInputs: Map<String, EffectiveTaskInputs> = emptyMap(),
        tracedFileIsDir: Map<String, Map<Path, Boolean>> = emptyMap(),
        tracedEnumeratedDirs: Map<String, Set<Path>> = emptyMap()
    ): List<UndeclaredInputFinding> {
        val rootPath = rootDir.canonicalFile.toPath().normalize()
        val rootLex = lexicalizePreservingSymlinks(rootDir.toPath())
        val userHomeRaw = System.getProperty("user.home")?.trim()?.takeIf { it.isNotEmpty() }
        val userHomeLex = userHomeRaw?.let { lexicalizePreservingSymlinks(File(it).toPath()) }
        val userHomePath = userHomeRaw?.let { runCatching { File(it).canonicalFile.toPath().normalize() }.getOrNull() }
        val javaHomePath = System.getProperty("java.home")?.trim()?.takeIf { it.isNotEmpty() }
            ?.let { runCatching { File(it).canonicalFile.toPath().normalize() }.getOrNull() }
        val gradleUserHomePath = resolveGradleUserHomePath()
        val userJavaPrefsPath = userHomePath?.resolve(".java")

        val findings = mutableListOf<UndeclaredInputFinding>()
        val seen = HashSet<String>()

        fun emit(finding: UndeclaredInputFinding) {
            val key = "${finding.kind}|${finding.taskPath}|${finding.inputPath}|${finding.propertyKey}|${finding.executable}"
            if (seen.add(key)) {
                findings.add(finding)
            }
        }

        val knownDeclaredOutputDirs = collectKnownDeclaredOutputDirPaths(tasks)
        for (task in tasks.sortedBy { it.path }) {
            if (task.actions.isEmpty() || task.name.startsWith("rewind")) continue

            val effectiveInputs = precomputedEffectiveInputs[task.path]
                ?: collectEffectiveTaskInputs(task, knownDeclaredOutputDirs)
            val declaredInputExactPaths = buildMatchedInputPathSet(effectiveInputs.matchedFiles)
            val declaredOutputs = runCatching { task.outputs.files.files }.getOrDefault(emptySet())
                .map { it.canonicalFile.toPath().normalize() }
            val classpathRoots = when (task) {
                is AbstractCompile -> runCatching { task.classpath.files }.getOrDefault(emptySet())
                is Test -> runCatching { task.classpath.files }.getOrDefault(emptySet())
                is JavaExec -> runCatching { task.classpath.files }.getOrDefault(emptySet())
                else -> emptySet()
            }.map { it.canonicalFile.toPath().normalize() }
            val tempDirPath = runCatching { task.temporaryDir.canonicalFile.toPath().normalize() }.getOrNull()
            val inputPropKeys = runCatching { task.inputs.properties.keys }.getOrDefault(emptySet())

            val outcome = taskOutcomes[task.path]
            val taskDidNotExecute = outcome?.outcome in NON_EXECUTED_TASK_OUTCOMES
            val observedForTask = if (taskDidNotExecute) {
                emptySet()
            } else {
                tracedFiles[task.path].orEmpty().mapTo(LinkedHashSet()) {
                    preserveObservedReadPath(it, rootLex, rootPath, userHomeLex, userHomePath)
                }
            }
            val observedDirFlags = if (taskDidNotExecute) {
                emptyMap()
            } else {
                val outFlags = LinkedHashMap<Path, Boolean>()
                tracedFileIsDir[task.path].orEmpty().forEach { (rawP, isDir) ->
                    val aligned = preserveObservedReadPath(rawP, rootLex, rootPath, userHomeLex, userHomePath)
                    val prev = outFlags[aligned]
                    outFlags[aligned] = if (prev == null) isDir else (prev && isDir)
                }
                outFlags
            }
            val enumeratedDirsForTask = if (taskDidNotExecute) {
                emptySet()
            } else {
                tracedEnumeratedDirs[task.path].orEmpty().mapTo(LinkedHashSet()) {
                    preserveObservedReadPath(it, rootLex, rootPath, userHomeLex, userHomePath)
                }
            }

            val compiledTrees = compileCommonUndeclaredInputFindings(
                taskPath = task.path,
                isExcludedBuiltin = isBuiltinExcludedTask(task),
                declaredInputExactPaths = declaredInputExactPaths,
                declaredInputDirPaths = emptyList(),
                declaredInputTreeSpecs = effectiveInputs.inputTreeSpecs,
                pendingFileRoots = effectiveInputs.pendingFileRoots,
                pendingCollectionRoots = effectiveInputs.pendingCollectionRoots,
                declaredRegularFileSnapshots = effectiveInputs.matchedFiles,
                declaredOutputs = declaredOutputs,
                classpathRoots = classpathRoots,
                tempDirPath = tempDirPath,
                inputPropKeys = inputPropKeys,
                observedForTask = observedForTask,
                observedDirFlags = observedDirFlags,
                enumeratedDirsForTask = enumeratedDirsForTask,
                envKeys = if (taskDidNotExecute) emptySet() else tracedEnv[task.path].orEmpty(),
                sysPropKeys = if (taskDidNotExecute) emptySet() else tracedSysProps[task.path].orEmpty(),
                outcome = outcome,
                rootPath = rootPath,
                userHomePath = userHomePath,
                javaHomePath = javaHomePath,
                gradleUserHomePath = gradleUserHomePath,
                userJavaPrefsPath = userJavaPrefsPath,
                emit = ::emit
            )

            // 5. undeclared_executable_input
            if (!taskDidNotExecute && task is AbstractExecTask<*> && task !is JavaExec) {
                val exeRaw = runCatching {
                    task.executable?.takeIf { it.isNotBlank() }
                        ?: task.commandLine.firstOrNull()?.toString()?.takeIf { it.isNotBlank() }
                }.getOrNull()
                val workingDir = runCatching { task.workingDir }.getOrElse { rootDir }
                val effectiveExactForExe = LinkedHashSet(declaredInputExactPaths).apply {
                    for (r in effectiveInputs.pendingFileRoots) {
                        add(r.lexicalPath)
                        add(r.resolvedPath)
                        add(r.canonicalPath)
                    }
                    for (r in effectiveInputs.pendingCollectionRoots) {
                        add(r.lexicalPath)
                        add(r.resolvedPath)
                        add(r.canonicalPath)
                    }
                }
                collectExecutableInputFindings(
                    taskPath = task.path,
                    executableRaw = exeRaw,
                    workingDir = workingDir,
                    fallbackResolvedPath = null,
                    inputPropKeys = inputPropKeys,
                    declaredInputExactPaths = effectiveExactForExe,
                    compiledTrees = compiledTrees,
                    rootPath = rootPath,
                    javaHomePath = javaHomePath,
                    emit = ::emit
                )
            }
        }

        return findings
    }

    private fun hasComponentSubsequence(
        parts: List<String>,
        sequence: List<String>,
        requireTrailingChild: Boolean
    ): Boolean {
        if (sequence.isEmpty()) return false
        val maxStart = if (requireTrailingChild) {
            parts.size - sequence.size - 1
        } else {
            parts.size - sequence.size
        }
        if (maxStart < 0) return false
        for (start in 0..maxStart) {
            var matched = true
            for (offset in sequence.indices) {
                if (parts[start + offset] != sequence[offset]) {
                    matched = false
                    break
                }
            }
            if (matched) return true
        }
        return false
    }

    private fun isExcludedReadTracePath(path: Path): Boolean {
        if (hasParentSegment(path)) return false
        val parts = (0 until path.nameCount).map { path.getName(it).toString() }
        if (parts.isEmpty()) return false
        if (".gradle" in parts) return true
        if (hasComponentSubsequence(parts, listOf(".rewind"), requireTrailingChild = true)) return true
        if (hasComponentSubsequence(parts, listOf(".rewind-rt"), requireTrailingChild = true)) return true
        if (hasComponentSubsequence(parts, listOf("build", "tmp"), requireTrailingChild = true)) return true
        if (hasComponentSubsequence(parts, listOf("build", "kotlin"), requireTrailingChild = true)) return true
        if (hasComponentSubsequence(parts, listOf("build", "reports", "rewind"), requireTrailingChild = true)) return true
        if (hasComponentSubsequence(parts, listOf("build", "rewind"), requireTrailingChild = true)) return true
        return false
    }

    private fun resolveExecutableFile(exe: String, workingDir: File): File? {
        if (exe.contains('/') || exe.contains('\\')) {
            val f = File(exe).let { if (it.isAbsolute) it else File(workingDir, exe) }
            return if (f.exists()) f else null
        }
        val pathEnv = System.getenv("PATH") ?: return null
        val isWin = System.getProperty("os.name").orEmpty().lowercase().contains("win")
        val pathExts = if (isWin) {
            (System.getenv("PATHEXT") ?: ".EXE;.BAT;.CMD").split(';').filter { it.isNotBlank() }
        } else {
            emptyList()
        }
        for (dirStr in pathEnv.split(File.pathSeparator)) {
            if (dirStr.isBlank()) continue
            val direct = File(dirStr, exe)
            if (direct.isFile && (isWin || direct.canExecute())) return direct
            for (ext in pathExts) {
                val withExt = File(dirStr, "$exe$ext")
                if (withExt.isFile) return withExt
            }
        }
        return null
    }

    internal fun ingestConfigurationCacheReports(
        rootDir: File,
        minLastModifiedMs: Long = 0L
    ): List<ConfigIoFinding> {
        val ccReportsRoot = File(rootDir, "build/reports/configuration-cache")
        if (!ccReportsRoot.isDirectory) return emptyList()

        val findings = mutableListOf<ConfigIoFinding>()
        val reportFiles = ccReportsRoot.walkTopDown()
            .filter { it.isFile && (it.name.endsWith(".html") || it.name.endsWith(".json")) }
            .filter { minLastModifiedMs <= 0L || it.lastModified() >= minLastModifiedMs }
            .sortedBy { it.absolutePath }
            .toList()

        for (file in reportFiles) {
            val jsonText = if (file.name.endsWith(".html")) {
                extractCcReportJsonFromHtml(file.readText())
            } else {
                file.readText()
            } ?: continue

            runCatching {
                val rootObj = RewindJson.asObject(RewindJson.parse(jsonText))
                val diagnostics = RewindJson.asArray(rootObj["diagnostics"]) +
                    RewindJson.asArray(rootObj["problems"])
                for (item in diagnostics) {
                    val diag = item as? Map<*, *> ?: continue
                    val trace = RewindJson.asArray(diag["trace"])
                    if (isRewindOriginCcTrace(trace)) continue
                    val problemText = formatCcMessageFragments(diag["problem"])
                    val errorText = RewindJson.asString(diag["error"])
                    val inputText = formatCcMessageFragments(diag["input"])
                    val messageText = formatCcMessageFragments(diag["message"])
                        ?: RewindJson.asString(diag["message"])
                    val traceLoc = formatCcTrace(trace)

                    if (!problemText.isNullOrBlank() || !errorText.isNullOrBlank()) {
                        val msg = listOfNotNull(problemText, errorText, messageText).joinToString(": ")
                        findings.add(
                            ConfigIoFinding(
                                kind = "cc_report_problem",
                                severity = "error",
                                projectPath = ":",
                                matchedKind = traceLoc,
                                source = "cc_report",
                                detail = "Configuration-cache problem${traceLoc?.let { " at $it" } ?: ""}: $msg",
                                remediation = "Fix configuration-cache violation by using lazy `providers.*` APIs instead of eager host/project access."
                            )
                        )
                    } else if (!inputText.isNullOrBlank() && isHostStateCcInput(inputText)) {
                        findings.add(
                            ConfigIoFinding(
                                kind = "cc_report_host_input",
                                severity = "warning",
                                projectPath = ":",
                                matchedKind = traceLoc,
                                source = "cc_report",
                                detail = "Configuration phase read host input${traceLoc?.let { " at $it" } ?: ""}: $inputText",
                                remediation = "Verify host-state input '$inputText' is intentional or pass an explicit Gradle property."
                            )
                        )
                    }
                }
            }
        }
        return findings
    }

    private fun extractCcReportJsonFromHtml(html: String): String? {
        val startMarker = "// begin-report-data"
        val endMarker = "// end-report-data"
        val startIdx = html.indexOf(startMarker)
        if (startIdx < 0) return null
        val afterStart = startIdx + startMarker.length
        val endIdx = html.indexOf(endMarker, afterStart)
        if (endIdx < 0) return null
        return html.substring(afterStart, endIdx).trim().takeIf { it.isNotEmpty() }
    }

    private fun formatCcMessageFragments(raw: Any?): String? {
        return when (raw) {
            is String -> raw.takeIf { it.isNotBlank() }
            is List<*> -> raw.mapNotNull { frag ->
                when (frag) {
                    is Map<*, *> -> RewindJson.asString(frag["text"]) ?: RewindJson.asString(frag["name"])
                    is String -> frag
                    else -> null
                }
            }.joinToString("").takeIf { it.isNotBlank() }
            else -> null
        }
    }

    private fun formatCcTrace(trace: List<Any?>): String? {
        val parts = trace.mapNotNull { item ->
            val m = item as? Map<*, *> ?: return@mapNotNull null
            RewindJson.asString(m["location"])
                ?: RewindJson.asString(m["type"])
                ?: RewindJson.asString(m["class"])
                ?: RewindJson.asString(m["name"])
                ?: RewindJson.asString(m["path"])
                ?: RewindJson.asString(m["kind"])
        }
        return parts.takeIf { it.isNotEmpty() }?.joinToString(" -> ")
    }

    internal fun isRewindOriginCcTrace(trace: List<Any?>): Boolean {
        for (item in trace) {
            when (item) {
                is String -> if (isRewindOriginTraceText(item)) return true
                is Map<*, *> -> {
                    for (entryVal in item.values) {
                        val s = entryVal as? String ?: continue
                        if (isRewindOriginTraceText(s)) return true
                    }
                }
            }
        }
        return false
    }

    private fun isRewindOriginTraceText(value: String): Boolean {
        if (value.isBlank()) return false
        val lower = value.lowercase()
        if (lower.contains("rewind-init.gradle") ||
            lower.contains("rewind-diagnose-init.gradle") ||
            lower.contains("rewind-profile-init.gradle")
        ) {
            return true
        }
        return value.contains("dev.rewind.gradle.") ||
            value.contains("dev/rewind/gradle/") ||
            value.contains("dev.rewind.diagnose.") ||
            value.contains("dev/rewind/diagnose/") ||
            value.contains("dev.rewind.agent.") ||
            value.contains("dev/rewind/agent/") ||
            value.contains("dev.rewind.rt.") ||
            value.contains("dev/rewind/rt/") ||
            lower.contains("rewind-gradle-plugin") ||
            lower.contains("rewind-diagnose-plugin")
    }

    private fun isHostStateCcInput(inputText: String): Boolean {
        val lower = inputText.lowercase()
        if (lower.contains("'rewind.") || lower.contains("rewind_")) return false
        if (lower.startsWith("environment variable")) {
            val varName = inputText.substringAfter('\'', "").substringBefore('\'', "")
            return varName.isEmpty() || !isStandardEnvKey(varName)
        }
        if (lower.startsWith("system property")) {
            val propName = inputText.substringAfter('\'', "").substringBefore('\'', "")
            return propName.isEmpty() || !isStandardSysPropKey(propName)
        }
        if (lower.contains("external process") || lower.contains("value of external")) {
            return true
        }
        return false
    }

    internal fun collectDirectConfigIoLeaks(
        project: Project,
        rootDir: File,
        configSysProps: Set<String> = emptySet()
    ): List<ConfigIoFinding> {
        val findings = mutableListOf<ConfigIoFinding>()

        for (key in configSysProps.sorted()) {
            if (isStandardSysPropKey(key)) continue
            findings.add(
                ConfigIoFinding(
                    kind = "config_time_sysprop_read",
                    severity = "error",
                    projectPath = project.path,
                    propertyKey = key,
                    source = "config_sysprop",
                    detail = "Configuration phase read System.getProperty(\"$key\") directly instead of `providers.systemProperty(\"$key\")`.",
                    remediation = "Use `providers.systemProperty(\"$key\")` so configuration cache and fingerprinting track it safely."
                )
            )
        }

        runCatching {
            val extra = project.extensions.extraProperties.properties
            for ((k, v) in extra) {
                if (k.startsWith("rewind.") ||
                    k.startsWith("org.gradle.") ||
                    k.startsWith("kotlin.") ||
                    k.startsWith("gradleKotlinDsl.")
                ) continue
                val strVal = stringifyPropertyValue(v, rootPath = null)
                val matched = matchAbsolutePathLeakKind(strVal, project.projectDir, rootDir)
                if (matched != null) {
                    val preview = if (strVal.length > 200) strVal.take(200) + "..." else strVal
                    findings.add(
                        ConfigIoFinding(
                            kind = "config_extra_property_host_leak",
                            severity = "error",
                            projectPath = project.path,
                            propertyKey = k,
                            matchedKind = matched,
                            source = "extra_properties",
                            detail = "Project '${project.path}' extra property '$k' leaks host $matched path ('$preview') during configuration.",
                            remediation = "Avoid storing host-specific absolute paths in `extra[\"$k\"]`; use `layout.projectDirectory` / relative paths."
                        )
                    )
                }
            }
        }

        return findings
    }

    internal fun collectTaskConfigIoLeaks(
        task: Task,
        projectPath: String,
        projectDir: File,
        rootDir: File
    ): List<ConfigIoFinding> {
        if (task.name.startsWith("rewind")) return emptyList()
        return detectAbsolutePathLeaks(task, projectDir, rootDir).map { leak ->
            ConfigIoFinding(
                kind = "config_task_input_host_leak",
                severity = "error",
                projectPath = projectPath,
                taskPath = task.path,
                propertyKey = leak.propertyKey,
                matchedKind = leak.matchedKind,
                source = "task_input_property",
                detail = "Task '${task.path}' input property '${leak.propertyKey}' leaks host ${leak.matchedKind} path ('${leak.value}') during configuration.",
                remediation = "Replace host-specific absolute paths in '${leak.propertyKey}' with relative paths or `@InputFile`/`@InputDirectory`."
            )
        }
    }

    internal fun deduplicateConfigIoFindings(findings: List<ConfigIoFinding>): List<ConfigIoFinding> {
        val seen = HashSet<String>()
        val result = mutableListOf<ConfigIoFinding>()
        for (f in findings) {
            val key = "${f.kind}|${f.projectPath}|${f.taskPath}|${f.propertyKey}|${f.matchedKind}|${f.detail}"
            if (seen.add(key)) {
                result.add(f)
            }
        }
        return result
    }

    private const val MAX_PENDING_CONFIG_INVOCATION_STARTS = 256
    private val pendingConfigInvocationStarts = Collections.synchronizedMap(
        LinkedHashMap<String, Long>(16, 0.75f, false)
    )

    internal fun registerConfigInvocationStart(invocationId: String, startEpochMs: Long) {
        if (invocationId.isBlank() || startEpochMs <= 0L) return
        synchronized(pendingConfigInvocationStarts) {
            while (pendingConfigInvocationStarts.size >= MAX_PENDING_CONFIG_INVOCATION_STARTS) {
                val oldestKey = pendingConfigInvocationStarts.keys.firstOrNull() ?: break
                pendingConfigInvocationStarts.remove(oldestKey)
            }
            pendingConfigInvocationStarts[invocationId] = startEpochMs
        }
    }

    internal fun consumeConfigInvocationStart(invocationId: String?): Long? {
        if (invocationId.isNullOrBlank()) return null
        return synchronized(pendingConfigInvocationStarts) {
            pendingConfigInvocationStarts.remove(invocationId)
        }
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
        val traceTaskIo: Property<Boolean>
        val auditCache: Property<Boolean>
        val auditOutputs: Property<Boolean>
        val strictOutputHashing: Property<Boolean>
        val auditConfigLeaks: Property<Boolean>
        val auditConfigIo: Property<Boolean>
        val explainCache: Property<Boolean>
        val includeTestReports: Property<Boolean>
        val failOnViolation: Property<Boolean>
        val passiveMode: Property<Boolean>
        val configurationCacheRequested: Property<Boolean>
        val isolatedProjectsRequested: Property<Boolean>
        val serializedTaskGraphJson: Property<String>
        val maxWorkerCount: Property<Int>
        val requestedTasks: ListProperty<String>
        val configTimeLeaksJson: ListProperty<String>
        val configIoFindingsJson: ListProperty<String>
        val projectDirsByPath: MapProperty<String, String>
        val taskIoDirs: ListProperty<String>
        val runtimeClasspathIgnoresByProject: MapProperty<String, List<String>>
        val cacheFingerprintsFile: RegularFileProperty
        val cachePrevFingerprintsFile: RegularFileProperty
        val cacheExplainFile: RegularFileProperty
        val configInvocationId: Property<String>
    }

    internal val invocationId: String = java.util.UUID.randomUUID().toString()

    private val serviceStartEpochMs: Long = System.currentTimeMillis()
    private val configInvocationStartEpochMs: Long? =
        RewindHermeticityAuditor.consumeConfigInvocationStart(parameters.configInvocationId.orNull)
    private val earliestTaskStartEpochMs = java.util.concurrent.atomic.AtomicLong(Long.MAX_VALUE)

    private val graphTasks = Collections.synchronizedList(mutableListOf<Task>())
    private val testTaskPaths = ConcurrentHashMap<String, Boolean>()
    private val observedInputs = ConcurrentHashMap<String, MutableSet<Path>>()
    private val observedOutputs = ConcurrentHashMap<String, MutableSet<Path>>()
    private val tracedFileReads = ConcurrentHashMap<String, MutableSet<Path>>()
    private val tracedFileIsDir = ConcurrentHashMap<String, ConcurrentHashMap<Path, Boolean>>()
    private val tracedDirEnumerations = ConcurrentHashMap<String, MutableSet<Path>>()
    private val tracedEnvReads = ConcurrentHashMap<String, MutableSet<String>>()
    private val tracedSysPropReads = ConcurrentHashMap<String, MutableSet<String>>()
    private val executedTaskPaths = ConcurrentHashMap.newKeySet<String>()
    private val skippedByListenerTaskPaths = ConcurrentHashMap.newKeySet<String>()
    private val manifestEntries = Collections.synchronizedList(mutableListOf<RewindHermeticityAuditor.TaskIoManifestEntry>())
    private val cacheOutcomes = Collections.synchronizedList(mutableListOf<RewindHermeticityAuditor.CacheTaskOutcome>())
    private val capturedOutputFiles = ConcurrentHashMap<String, Pair<File, String>>() // relPath -> (file, taskPath)
    private val executionConfigLeaks = Collections.synchronizedList(mutableListOf<RewindHermeticityAuditor.ConfigLeakFinding>())
    private val executionConfigIoFindings = Collections.synchronizedList(mutableListOf<RewindHermeticityAuditor.ConfigIoFinding>())
    private val taskFingerprints = ConcurrentHashMap<String, RewindCacheExplainSupport.TaskFingerprint>()
    private val precomputedExplainMetadata = ConcurrentHashMap<String, RewindCacheExplainSupport.TaskOutputsAndDeps>()
    private val dependencyHashCache = ConcurrentHashMap<String, String>()
    private val processResourcesOutputDirs = Collections.synchronizedSet(LinkedHashSet<Path>())
    private val precomputedPredecessors = ConcurrentHashMap<String, Set<String>>()
    private val syntheticMustRunAfterEdges = ConcurrentHashMap<String, Set<String>>()
    private val preExecutionManifestInputs = ConcurrentHashMap<String, RewindHermeticityAuditor.PreExecutionManifestSnapshot>()
    private val preExecutionEffectiveInputs = ConcurrentHashMap<String, RewindHermeticityAuditor.EffectiveTaskInputs>()

    internal fun addConfigLeaks(leaks: List<RewindHermeticityAuditor.ConfigLeakFinding>) {
        if (leaks.isNotEmpty()) {
            executionConfigLeaks.addAll(leaks)
        }
    }

    internal fun addConfigIoFindings(findings: List<RewindHermeticityAuditor.ConfigIoFinding>) {
        if (findings.isNotEmpty()) {
            executionConfigIoFindings.addAll(findings)
        }
    }

    @Volatile
    private var ioTracer: RewindHermeticityAuditor.WorkspaceIoTracer? = null

    @Volatile
    private var sysPropWrapper: RewindTracingProperties? = null

    @Volatile
    private var ioObserverListener: RewindTaskIoObserver.Listener? = null

    @Volatile private var ioTraceSkippedReason: String? = null

    fun attachToTaskGraph(
        taskGraph: TaskExecutionGraph,
        projectDirs: List<File>,
        syntheticMustRunAfterProvider: () -> Map<String, Set<String>> = { emptyMap() }
    ) {
        if (parameters.traceIo.getOrElse(false) && parameters.maxWorkerCount.getOrElse(1) > 1) {
            ioTraceSkippedReason = "parallel_workers"
            org.gradle.api.logging.Logging.getLogger(RewindAuditService::class.java).warn(
                "Rewind skipped -Prewind.traceIo=true because parallel workers prevent reliable output attribution. " +
                    "Run with --max-workers=1 to trace undeclared outputs."
            )
        }
        if (parameters.configurationCacheRequested.getOrElse(false)) {
            return
        }
        val canTraceIo = parameters.traceIo.getOrElse(false) &&
            parameters.maxWorkerCount.getOrElse(1) == 1
        if (canTraceIo) {
            ioTracer = RewindHermeticityAuditor.WorkspaceIoTracer(
                rootDir = parameters.rootDir.get().asFile,
                projectDirs = projectDirs,
                strictHashing = parameters.strictOutputHashing.getOrElse(false)
            )
        }

        val traceTaskIo = parameters.traceTaskIo.getOrElse(false)
        if (traceTaskIo) {
            RewindTaskIoObserver.clear()
            val listener = object : RewindTaskIoObserver.Listener {
                override fun onFileRead(taskPath: String, path: Path) {
                    tracedFileReads.computeIfAbsent(taskPath) { Collections.synchronizedSet(LinkedHashSet()) }.add(path)
                }

                override fun onFileReadRecord(taskPath: String, path: Path, isDirectory: Boolean) {
                    tracedFileReads.computeIfAbsent(taskPath) { Collections.synchronizedSet(LinkedHashSet()) }.add(path)
                    tracedFileIsDir.computeIfAbsent(taskPath) { ConcurrentHashMap() }
                        .merge(path, isDirectory) { a, b -> a && b }
                }

                override fun onDirEnumeration(taskPath: String, path: Path) {
                    tracedDirEnumerations.computeIfAbsent(taskPath) { Collections.synchronizedSet(LinkedHashSet()) }.add(path)
                }

                override fun onEnvRead(taskPath: String, key: String) {
                    tracedEnvReads.computeIfAbsent(taskPath) { Collections.synchronizedSet(LinkedHashSet()) }.add(key)
                }

                override fun onSysPropRead(taskPath: String, key: String) {
                    tracedSysPropReads.computeIfAbsent(taskPath) { Collections.synchronizedSet(LinkedHashSet()) }.add(key)
                }
            }
            ioObserverListener = listener
            RewindTaskIoObserver.addListener(listener)
            sysPropWrapper = RewindTracingProperties.install(recordTaskReads = true)
        }

        taskGraph.whenReady {
            graphTasks.clear()
            graphTasks.addAll(allTasks)
            processResourcesOutputDirs.clear()
            precomputedPredecessors.clear()
            syntheticMustRunAfterEdges.clear()
            val syntheticMap = syntheticMustRunAfterProvider()
            syntheticMustRunAfterEdges.putAll(syntheticMap)
            val allPaths = allTasks.map { it.path }.toSet()
            for (t in allTasks) {
                testTaskPaths[t.path] = (t is Test)
                if (t is ProcessResources) {
                    runCatching { t.destinationDir.canonicalFile.toPath().normalize() }.getOrNull()?.let {
                        processResourcesOutputDirs.add(it)
                    }
                }
                val preds = LinkedHashSet<String>()
                val syntheticForTask = syntheticMap[t.path].orEmpty()
                val graphDeps = runCatching { getDependencies(t) }.getOrDefault(emptySet())
                val softDeps = runCatching { t.shouldRunAfter.getDependencies(t) }.getOrDefault(emptySet())
                val softPaths = softDeps.mapTo(HashSet()) { it.path }
                for (d in graphDeps) {
                    if (d.path != t.path && d.path in allPaths && d.path !in softPaths && d.path !in syntheticForTask) {
                        preds.add(d.path)
                    }
                }
                val directDeps = runCatching { t.taskDependencies.getDependencies(t) }.getOrDefault(emptySet())
                val inputDeps = runCatching { t.inputs.files.buildDependencies.getDependencies(t) }.getOrDefault(emptySet())
                val cpDeps = when (t) {
                    is AbstractCompile -> runCatching { t.classpath.buildDependencies.getDependencies(t) }.getOrDefault(emptySet())
                    is Test -> runCatching { t.classpath.buildDependencies.getDependencies(t) }.getOrDefault(emptySet())
                    is JavaExec -> runCatching { t.classpath.buildDependencies.getDependencies(t) }.getOrDefault(emptySet())
                    else -> emptySet()
                }
                val mra = runCatching { t.mustRunAfter.getDependencies(t) }.getOrDefault(emptySet())
                    .filter { it.path !in syntheticForTask }
                for (d in directDeps + inputDeps + cpDeps + mra) {
                    if (d.path != t.path && d.path in allPaths) {
                        preds.add(d.path)
                    }
                }
                precomputedPredecessors[t.path] = preds
                if (parameters.explainCache.getOrElse(false) && !t.name.startsWith("rewind")) {
                    precomputedExplainMetadata[t.path] = RewindCacheExplainSupport.collectTaskOutputsAndDependencies(
                        task = t,
                        rootDir = parameters.rootDir.get().asFile,
                        precomputedDependsOn = preds
                    )
                }
            }
            ioTracer?.initializeBaselineIfNeeded()
        }

        @Suppress("DEPRECATION")
        taskGraph.addTaskExecutionListener(object : org.gradle.api.execution.TaskExecutionListener {
            override fun beforeExecute(task: Task) {
                RewindTracingProperties.activeInstance()?.recordConfigReads = false
                testTaskPaths[task.path] = (task is Test)
                recordObservedIo(task)
                val captureManifest = shouldCaptureTaskManifest()
                val captureExplain = parameters.explainCache.getOrElse(false) &&
                    task.actions.isNotEmpty() && task.name != "rewindExplainCache"
                val effectiveInputs = if (captureManifest || captureExplain || traceTaskIo) {
                    RewindHermeticityAuditor.collectEffectiveTaskInputs(task)
                } else {
                    null
                }
                if (effectiveInputs != null && traceTaskIo) {
                    preExecutionEffectiveInputs[task.path] = effectiveInputs
                }
                if (effectiveInputs != null && captureManifest) {
                    preExecutionManifestInputs[task.path] = RewindHermeticityAuditor.captureTaskManifestInputs(
                        task = task,
                        rootDir = parameters.rootDir.get().asFile,
                        precomputedDependsOn = precomputedPredecessors[task.path].orEmpty(),
                        precomputedEffectiveInputs = effectiveInputs
                    )
                }
                captureExplainFingerprintIfEnabled(
                    task,
                    overwrite = true,
                    precomputedEffectiveInputs = effectiveInputs
                )
                ioTracer?.beforeTask(task)
                if (traceTaskIo) {
                    RewindTaskIoObserver.enterTask(task.path)
                }
            }

            override fun afterExecute(task: Task, state: TaskState) {
                if (traceTaskIo) {
                    RewindTaskIoObserver.exitTask()
                }
                if (state.skipped) {
                    skippedByListenerTaskPaths.add(task.path)
                } else {
                    executedTaskPaths.add(task.path)
                }
                testTaskPaths[task.path] = (task is Test)
                recordObservedIo(task)
                captureExplainFingerprintIfEnabled(task, overwrite = false)
                ioTracer?.afterTask(task)
                onTaskAfterExecute(task, state)
                collectTaskConfigLeaksIfEnabled(task)
            }
        })
    }

    private fun shouldCaptureTaskManifest(): Boolean {
        val captureDirPath = parameters.auditCaptureDir.orNull?.takeIf { it.isNotBlank() }
        val passiveOutputs = parameters.passiveMode.getOrElse(false) &&
            (parameters.auditOutputs.getOrElse(false) || !parameters.compareDir.orNull.isNullOrBlank())
        return captureDirPath != null || passiveOutputs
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

    private fun captureExplainFingerprintIfEnabled(
        task: Task,
        overwrite: Boolean,
        precomputedEffectiveInputs: RewindHermeticityAuditor.EffectiveTaskInputs? = null
    ) {
        if (!parameters.explainCache.getOrElse(false)) return
        if (task.actions.isEmpty() || task.name == "rewindExplainCache") return
        val rootDir = parameters.rootDir.get().asFile
        val projDir = projectDirOf(task.path, rootDir)
        val precomputedDeps = precomputedPredecessors[task.path].orEmpty()
        if (overwrite) {
            taskFingerprints[task.path] = RewindCacheExplainSupport.captureTaskFingerprint(
                task,
                projDir,
                rootDir,
                dependencyHashCache,
                precomputedDeps,
                precomputedEffectiveInputs
            )
        } else {
            val updated = taskFingerprints.compute(task.path) { _, existing ->
                if (existing == null) {
                    RewindCacheExplainSupport.captureTaskFingerprint(
                        task,
                        projDir,
                        rootDir,
                        dependencyHashCache,
                        precomputedDeps,
                        precomputedEffectiveInputs
                    )
                } else {
                    RewindCacheExplainSupport.mergePostExecutionOutputsAndDeps(
                        existing, task, rootDir, precomputedDeps
                    )
                }
            }
            if (updated != null) {
                precomputedExplainMetadata[task.path] = RewindCacheExplainSupport.TaskOutputsAndDeps(
                    outputFiles = updated.outputFiles,
                    outputDirs = updated.outputDirs,
                    dependsOn = updated.dependsOn
                )
            }
        }
    }

    private fun collectTaskConfigLeaksIfEnabled(task: Task) {
        if (!parameters.auditConfigLeaks.getOrElse(false)) return
        val rootDir = parameters.rootDir.get().asFile
        val projPath = projectPathOf(task.path)
        val projDir = projectDirOf(task.path, rootDir)
        val resDirs = synchronized(processResourcesOutputDirs) { processResourcesOutputDirs.toSet() }
        val leaks = RewindHermeticityAuditor.collectTaskConfigLeaks(
            task = task,
            projectPath = projPath,
            projectDir = projDir,
            rootDir = rootDir,
            processResourcesOutputDirs = resDirs
        )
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
        if (!shouldCaptureTaskManifest()) return

        val rootDir = parameters.rootDir.get().asFile
        val rootPath = rootDir.canonicalFile.toPath().normalize()
        val includeTestReports = parameters.includeTestReports.getOrElse(false)
        val precomputedDeps = precomputedPredecessors[task.path].orEmpty()

        val preCaptured = preExecutionManifestInputs.remove(task.path)
        val entry = if (preCaptured != null) {
            RewindHermeticityAuditor.mergeTaskManifestOutputsAndOutcome(
                preCaptured = preCaptured,
                task = task,
                state = state,
                rootDir = rootDir,
                includeTestReports = includeTestReports,
                precomputedDependsOn = precomputedDeps
            )
        } else {
            RewindHermeticityAuditor.collectTaskManifestEntry(
                task = task,
                state = state,
                rootDir = rootDir,
                includeTestReports = includeTestReports,
                precomputedDependsOn = precomputedDeps
            )
        }
        manifestEntries.add(entry)

        for (relPath in entry.outputFiles.keys) {
            val file = rootPath.resolve(relPath).toFile()
            if (file.isFile) {
                capturedOutputFiles[relPath] = file to task.path
                if (captureDirPath != null) {
                    val dest = File(File(captureDirPath, "outputs"), relPath)
                    dest.parentFile.mkdirs()
                    Files.copy(
                        file.toPath(),
                        dest.toPath(),
                        StandardCopyOption.REPLACE_EXISTING,
                        StandardCopyOption.COPY_ATTRIBUTES
                    )
                }
            }
        }
    }

    override fun onFinish(event: FinishEvent) {
        if (event !is TaskFinishEvent) return
        val taskStartMs = event.result.startTime
        if (taskStartMs > 0L) {
            earliestTaskStartEpochMs.accumulateAndGet(taskStartMs, ::minOf)
        }
        val cacheCapturePath = parameters.auditCacheCaptureFile.orNull?.takeIf { it.isNotBlank() }
        val passiveCache = parameters.passiveMode.getOrElse(false) && parameters.auditCache.getOrElse(false)
        val explainCache = parameters.explainCache.getOrElse(false)
        val auditConfigLeaks = parameters.auditConfigLeaks.getOrElse(false)
        val traceTaskIo = parameters.traceTaskIo.getOrElse(false)
        val overlapsWithCc = parameters.analyzeOverlaps.getOrElse(false) &&
            parameters.configurationCacheRequested.getOrElse(false)
        if (cacheCapturePath == null && !passiveCache && !explainCache && !auditConfigLeaks && !traceTaskIo && !overlapsWithCc) return

        val result = event.result
        val outcome = when (result) {
            is TaskSuccessResult -> when {
                result.isFromCache -> "FROM-CACHE"
                result.isUpToDate -> "UP-TO-DATE"
                else -> "EXECUTED"
            }
            is TaskSkippedResult -> if (result.skipMessage.equals("NO-SOURCE", ignoreCase = true)) {
                "NO-SOURCE"
            } else {
                "SKIPPED"
            }
            is TaskFailureResult -> "FAILED"
            else -> "UNKNOWN"
        }
        val isIncremental = (result as? TaskExecutionResult)?.isIncremental ?: false
        val reasons = (result as? TaskExecutionResult)?.executionReasons?.toList().orEmpty()
        val taskPath = event.descriptor.taskPath

        if (cacheCapturePath != null || passiveCache || explainCache || traceTaskIo || overlapsWithCc) {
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
        try {
            closeInternal()
        } finally {
            ioObserverListener?.let { RewindTaskIoObserver.removeListener(it) }
            ioObserverListener = null
            graphTasks.clear()
            testTaskPaths.clear()
            observedInputs.clear()
            observedOutputs.clear()
            tracedFileReads.clear()
            tracedFileIsDir.clear()
            tracedDirEnumerations.clear()
            tracedEnvReads.clear()
            tracedSysPropReads.clear()
            executedTaskPaths.clear()
            skippedByListenerTaskPaths.clear()
            manifestEntries.clear()
            cacheOutcomes.clear()
            capturedOutputFiles.clear()
            executionConfigLeaks.clear()
            executionConfigIoFindings.clear()
            taskFingerprints.clear()
            precomputedExplainMetadata.clear()
            dependencyHashCache.clear()
            processResourcesOutputDirs.clear()
            precomputedPredecessors.clear()
            preExecutionManifestInputs.clear()
            preExecutionEffectiveInputs.clear()
            ioTracer = null
            if (sysPropWrapper != null) RewindTaskIoObserver.clear()
            RewindTracingProperties.restoreIfInstalled(sysPropWrapper)
            sysPropWrapper = null
        }
    }

    private fun closeInternal() {
        val rootDir = parameters.rootDir.get().asFile
        val captureDirPath = parameters.auditCaptureDir.orNull?.takeIf { it.isNotBlank() }
        val cacheCapturePath = parameters.auditCacheCaptureFile.orNull?.takeIf { it.isNotBlank() }

        if (cacheCapturePath != null) {
            writeCacheCaptureFile(File(cacheCapturePath))
            return
        }

        val traceTaskIo = parameters.traceTaskIo.getOrElse(false)
        val mergedTracedFiles = LinkedHashMap<String, MutableSet<Path>>()
        val mergedTracedFileIsDir = LinkedHashMap<String, MutableMap<Path, Boolean>>()
        val mergedEnumeratedDirs = LinkedHashMap<String, MutableSet<Path>>()
        val mergedTracedEnv = LinkedHashMap<String, MutableSet<String>>()
        val mergedTracedSysProps = LinkedHashMap<String, MutableSet<String>>()
        val outcomeByPath = synchronized(cacheOutcomes) { cacheOutcomes.associateBy { it.taskPath } }
        val nonExecutedOutcomes = setOf("SKIPPED", "UP-TO-DATE", "FROM-CACHE", "NO-SOURCE")

        fun shouldIncludeTaskObservations(tp: String): Boolean {
            if (tp in skippedByListenerTaskPaths) return false
            val outcome = outcomeByPath[tp]?.outcome
            if (outcome != null) return outcome !in nonExecutedOutcomes
            if (outcomeByPath.isNotEmpty()) return tp in executedTaskPaths
            return true
        }

        if (traceTaskIo) {
            fun mergeFileDirFlag(tp: String, p: Path, isDir: Boolean) {
                val map = mergedTracedFileIsDir.computeIfAbsent(tp) { LinkedHashMap() }
                val prev = map[p]
                map[p] = if (prev == null) isDir else (prev && isDir)
            }

            for ((tp, set) in tracedFileReads) {
                synchronized(set) { mergedTracedFiles.computeIfAbsent(tp) { LinkedHashSet() }.addAll(set) }
            }
            for ((tp, flags) in tracedFileIsDir) {
                flags.forEach { (p, isDir) -> mergeFileDirFlag(tp, p, isDir) }
            }
            for ((tp, set) in RewindTaskIoObserver.observedInputs()) {
                mergedTracedFiles.computeIfAbsent(tp) { LinkedHashSet() }.addAll(set)
            }
            for ((tp, flags) in RewindTaskIoObserver.observedReadDirFlags()) {
                flags.forEach { (p, isDir) -> mergeFileDirFlag(tp, p, isDir) }
            }
            for ((tp, set) in tracedDirEnumerations) {
                synchronized(set) { mergedEnumeratedDirs.computeIfAbsent(tp) { LinkedHashSet() }.addAll(set) }
            }
            for ((tp, set) in RewindTaskIoObserver.observedDirEnumerations()) {
                mergedEnumeratedDirs.computeIfAbsent(tp) { LinkedHashSet() }.addAll(set)
            }
            for ((tp, set) in tracedEnvReads) {
                synchronized(set) { mergedTracedEnv.computeIfAbsent(tp) { LinkedHashSet() }.addAll(set) }
            }
            for ((tp, set) in RewindTaskIoObserver.observedEnvReads()) {
                mergedTracedEnv.computeIfAbsent(tp) { LinkedHashSet() }.addAll(set)
            }
            for ((tp, set) in tracedSysPropReads) {
                synchronized(set) { mergedTracedSysProps.computeIfAbsent(tp) { LinkedHashSet() }.addAll(set) }
            }
            for ((tp, set) in RewindTaskIoObserver.observedSysPropReads()) {
                mergedTracedSysProps.computeIfAbsent(tp) { LinkedHashSet() }.addAll(set)
            }

            val manifestDirs = LinkedHashSet<File>()
            manifestDirs.add(File(rootDir, "build/reports/rewind/task-io"))
            for (projDirStr in parameters.projectDirsByPath.orNull.orEmpty().values) {
                manifestDirs.add(File(projDirStr, "build/reports/rewind/task-io"))
            }
            for (dirStr in parameters.taskIoDirs.getOrElse(emptyList())) {
                manifestDirs.add(File(dirStr))
            }
            val expectedInvocationId = invocationId
            val ingested = RewindHermeticityAuditor.ingestTaskIoManifests(
                dirs = manifestDirs,
                rootDir = rootDir,
                expectedInvocationId = expectedInvocationId
            )
            for ((tp, set) in ingested.filesByTask) {
                mergedTracedFiles.computeIfAbsent(tp) { LinkedHashSet() }.addAll(set)
            }
            for ((tp, flags) in ingested.fileIsDirByTask) {
                flags.forEach { (p, isDir) -> mergeFileDirFlag(tp, p, isDir) }
            }
            for ((tp, set) in ingested.enumeratedDirsByTask) {
                mergedEnumeratedDirs.computeIfAbsent(tp) { LinkedHashSet() }.addAll(set)
            }
            for ((tp, set) in ingested.envByTask) {
                mergedTracedEnv.computeIfAbsent(tp) { LinkedHashSet() }.addAll(set)
            }
            for ((tp, set) in ingested.sysPropsByTask) {
                mergedTracedSysProps.computeIfAbsent(tp) { LinkedHashSet() }.addAll(set)
            }

            val excludedTasks = (
                mergedTracedFiles.keys +
                    mergedTracedFileIsDir.keys +
                    mergedEnumeratedDirs.keys +
                    mergedTracedEnv.keys +
                    mergedTracedSysProps.keys
                ).filterNot(::shouldIncludeTaskObservations)
            for (tp in excludedTasks) {
                mergedTracedFiles.remove(tp)
                mergedTracedFileIsDir.remove(tp)
                mergedEnumeratedDirs.remove(tp)
                mergedTracedEnv.remove(tp)
                mergedTracedSysProps.remove(tp)
            }

            // Feed live observed reads into observedInputs for single-pass Read-After-Write overlap detection
            for ((tp, set) in mergedTracedFiles) {
                observedInputs.computeIfAbsent(tp) { Collections.synchronizedSet(LinkedHashSet()) }.addAll(set)
            }
        }

        val tasksSnapshot = synchronized(graphTasks) { graphTasks.toList() }
        val serializedNodes = parameters.serializedTaskGraphJson.orNull
            ?.takeIf { it.isNotBlank() }
            ?.let { RewindHermeticityAuditor.parseSerializedTaskGraph(it) }
            .orEmpty()
        val skippedAuditors = linkedSetOf<String>()
        val ccRequested = parameters.configurationCacheRequested.getOrElse(false)
        val ipRequested = parameters.isolatedProjectsRequested.getOrElse(false)

        val overlaps = if (parameters.analyzeOverlaps.getOrElse(false)) {
            val inMap = observedInputs.mapValues { (_, v) -> synchronized(v) { v.toSet() } }
            val outMap = observedOutputs.mapValues { (_, v) -> synchronized(v) { v.toSet() } }
            if (tasksSnapshot.isNotEmpty()) {
                RewindHermeticityAuditor.analyzeTaskGraphOverlaps(
                    tasks = tasksSnapshot,
                    rootDir = rootDir,
                    observedInputs = inMap,
                    observedOutputs = outMap,
                    precomputedPredecessors = precomputedPredecessors.toMap(),
                    syntheticMustRunAfter = syntheticMustRunAfterEdges.toMap()
                )
            } else if (serializedNodes.isNotEmpty()) {
                RewindHermeticityAuditor.analyzeSerializedTaskGraphOverlaps(
                    nodes = serializedNodes,
                    rootDir = rootDir,
                    observedInputs = inMap,
                    observedOutputs = outMap
                )
            } else {
                skippedAuditors.add("auditTaskOverlap")
                emptyList()
            }
        } else {
            emptyList()
        }

        val undeclaredInputs = if (traceTaskIo) {
            if (tasksSnapshot.isNotEmpty()) {
                RewindHermeticityAuditor.analyzeUndeclaredInputs(
                    tasks = tasksSnapshot,
                    rootDir = rootDir,
                    tracedFiles = mergedTracedFiles,
                    tracedEnv = mergedTracedEnv,
                    tracedSysProps = mergedTracedSysProps,
                    taskOutcomes = outcomeByPath,
                    precomputedEffectiveInputs = preExecutionEffectiveInputs.toMap(),
                    tracedFileIsDir = mergedTracedFileIsDir,
                    tracedEnumeratedDirs = mergedEnumeratedDirs
                )
            } else if (serializedNodes.isNotEmpty()) {
                RewindHermeticityAuditor.analyzeSerializedUndeclaredInputs(
                    nodes = serializedNodes,
                    rootDir = rootDir,
                    tracedFiles = mergedTracedFiles,
                    tracedEnv = mergedTracedEnv,
                    tracedSysProps = mergedTracedSysProps,
                    taskOutcomes = outcomeByPath,
                    tracedFileIsDir = mergedTracedFileIsDir,
                    tracedEnumeratedDirs = mergedEnumeratedDirs
                )
            } else {
                skippedAuditors.add("traceTaskIo")
                emptyList()
            }
        } else {
            emptyList()
        }

        if (parameters.auditConfigLeaks.getOrElse(false) && traceTaskIo) {
            val ignores = parameters.runtimeClasspathIgnoresByProject.orNull.orEmpty()
            val ignoredReads = RewindHermeticityAuditor.checkIgnoredClasspathReads(ignores, mergedTracedFiles, rootDir)
            if (ignoredReads.isNotEmpty()) {
                executionConfigLeaks.addAll(ignoredReads)
            }
        }

        val tracer = ioTracer
        if (parameters.traceIo.getOrElse(false) && tracer == null) {
            if (ioTraceSkippedReason != "parallel_workers" && (ccRequested || ipRequested)) {
                if (ioTraceSkippedReason == null) {
                    ioTraceSkippedReason = if (ipRequested) "isolated_projects" else "configuration_cache"
                }
                skippedAuditors.add("traceIo")
            }
        }
        if (parameters.explainCache.getOrElse(false) && taskFingerprints.isEmpty() && (ccRequested || ipRequested)) {
            skippedAuditors.add("explainCache")
        }
        val undeclaredOutputs = tracer?.undeclaredFindings?.toList().orEmpty()
        val tracerPoisonRisks = tracer?.cachePoisoningRisks?.toList().orEmpty()

        if (captureDirPath != null) {
            val captureDir = File(captureDirPath)
            captureDir.mkdirs()

            val manifestSnapshot = synchronized(manifestEntries) { manifestEntries.toList() }
            val manifestJson = RewindJson.write(
                linkedMapOf(
                    "tasks" to RewindHermeticityAuditor.serializeTaskManifest(manifestSnapshot)
                )
            )
            File(captureDir, "task-io-manifest.json").writeText(manifestJson)
            val rootManifestFile = File(rootDir, "build/reports/rewind/task-io-manifest.json")
            rootManifestFile.parentFile.mkdirs()
            rootManifestFile.writeText(manifestJson)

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

            if (parameters.auditConfigLeaks.getOrElse(false)) {
                val leaks = collectCombinedConfigLeaks()
                File(captureDir, "config-leaks.json").writeText(
                    RewindJson.write(
                        linkedMapOf(
                            "configLeaks" to RewindHermeticityAuditor.serializeConfigLeaks(leaks)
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
                undeclaredInputs = undeclaredInputs,
                tracerPoisonRisks = tracerPoisonRisks,
                skippedAuditors = skippedAuditors.toList()
            )
        }
    }

    private fun collectCombinedConfigLeaks(): List<RewindHermeticityAuditor.ConfigLeakFinding> {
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
        return RewindHermeticityAuditor.deduplicateConfigLeaks(combined)
    }

    private fun emitCacheExplain(rootDir: File) {
        val outcomesSnapshot = synchronized(cacheOutcomes) { cacheOutcomes.toList() }
        val merged = RewindCacheExplainSupport.mergeOutcomes(
            taskFingerprints,
            outcomesSnapshot,
            precomputedExplainMetadata.toMap()
        )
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
        undeclaredInputs: List<RewindHermeticityAuditor.UndeclaredInputFinding>,
        tracerPoisonRisks: List<RewindHermeticityAuditor.CachePoisoningRisk>,
        skippedAuditors: List<String> = emptyList()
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

        val manifestSnapshot = synchronized(manifestEntries) { manifestEntries.toList() }
        val manifestMap = manifestSnapshot.associateBy { it.taskPath }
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
                skippedCount = outcomesSnapshot.count { it.outcome == "SKIPPED" || it.outcome == "NO-SOURCE" },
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
            collectCombinedConfigLeaks()
        } else {
            emptyList()
        }

        val configIoFindings = if (parameters.auditConfigIo.getOrElse(false)) {
            val combined = mutableListOf<RewindHermeticityAuditor.ConfigIoFinding>()
            for (jsonStr in parameters.configIoFindingsJson.getOrElse(emptyList())) {
                runCatching {
                    val parsed = RewindJson.asArray(RewindJson.parse(jsonStr))
                    combined.addAll(RewindHermeticityAuditor.deserializeConfigIoFindings(parsed))
                }
            }
            synchronized(executionConfigIoFindings) {
                combined.addAll(executionConfigIoFindings)
            }
            val earliestTaskMs = earliestTaskStartEpochMs.get()
            val executionStartEpochMs = if (earliestTaskMs in 1L until Long.MAX_VALUE) {
                minOf(earliestTaskMs, serviceStartEpochMs)
            } else {
                serviceStartEpochMs
            }
            val minCcReportLastModifiedMs = configInvocationStartEpochMs ?: executionStartEpochMs
            combined.addAll(
                RewindHermeticityAuditor.ingestConfigurationCacheReports(
                    rootDir,
                    minCcReportLastModifiedMs
                )
            )
            RewindHermeticityAuditor.deduplicateConfigIoFindings(combined)
        } else {
            emptyList()
        }

        val reportFile = parameters.reportFile.asFile.get()
        reportFile.parentFile.mkdirs()
        if (manifestSnapshot.isNotEmpty()) {
            val manifestFile = File(reportFile.parentFile, "task-io-manifest.json")
            manifestFile.parentFile.mkdirs()
            manifestFile.writeText(
                RewindJson.write(
                    linkedMapOf(
                        "tasks" to RewindHermeticityAuditor.serializeTaskManifest(manifestSnapshot)
                    )
                )
            )
        }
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
                configLeaks = configLeaks,
                undeclaredInputs = undeclaredInputs,
                configIoFindings = configIoFindings,
                ioTraceSkippedReason = ioTraceSkippedReason,
                skippedAuditors = skippedAuditors
            )
        )

        val totalFindings = overlaps.size +
            undeclaredOutputs.size +
            undeclaredInputs.size +
            poisonRisks.size +
            cacheAudit.notUpToDateOnRerun.size +
            nonReproArtifacts.size +
            configLeaks.size +
            configIoFindings.size

        if (parameters.failOnViolation.getOrElse(false) && totalFindings > 0) {
            throw GradleException(
                "Rewind hermeticity audit detected $totalFindings violation(s) " +
                    "(overlaps=${overlaps.size}, undeclaredOutputs=${undeclaredOutputs.size}, " +
                    "undeclaredInputs=${undeclaredInputs.size}, cachePoisoningRisks=${poisonRisks.size}, " +
                    "notUpToDate=${cacheAudit.notUpToDateOnRerun.size}, " +
                    "nonReproducibleArtifacts=${nonReproArtifacts.size}, configLeaks=${configLeaks.size}, " +
                    "configIoFindings=${configIoFindings.size}). " +
                    "Report: file://${reportFile.absolutePath}"
            )
        }
    }
}
