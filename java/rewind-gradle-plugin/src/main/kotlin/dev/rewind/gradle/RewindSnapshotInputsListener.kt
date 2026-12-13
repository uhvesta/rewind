package dev.rewind.gradle

import org.gradle.api.Project
import org.gradle.api.file.Directory
import org.gradle.api.file.RegularFileProperty
import org.gradle.api.provider.Property
import org.gradle.api.provider.Provider
import org.gradle.api.services.BuildService
import org.gradle.api.services.BuildServiceParameters
import org.gradle.build.event.BuildEventsListenerRegistry
import org.gradle.tooling.events.FinishEvent
import org.gradle.tooling.events.OperationCompletionListener
import org.gradle.tooling.events.task.TaskFailureResult
import org.gradle.tooling.events.task.TaskFinishEvent
import org.gradle.tooling.events.task.TaskSkippedResult
import org.gradle.tooling.events.task.TaskSuccessResult
import java.io.File
import java.lang.reflect.InvocationHandler
import java.lang.reflect.Method
import java.lang.reflect.Proxy
import java.nio.charset.StandardCharsets
import java.nio.file.AtomicMoveNotSupportedException
import java.nio.file.Files
import java.nio.file.StandardCopyOption
import java.util.TreeMap
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference

data class SnapshotInputFileEntry(
    val path: String,
    val hashHex: String
)

data class SnapshotInputFileProperty(
    val propertyName: String,
    val normalizationStrategy: String?,
    val propertyHashHex: String?,
    val files: List<SnapshotInputFileEntry>
)

data class TaskInputSnapshotRecord(
    val taskPath: String,
    val buildCacheKeyHex: String?,
    val classLoaderHashHex: String?,
    val actionClassLoaderHashesHex: List<String>,
    val actionClassNames: List<String>,
    val inputValueHashesHex: Map<String, String>,
    val inputFileProperties: Map<String, SnapshotInputFileProperty>,
    val unknownClassLoaderProperties: List<String>,
    val outputPropertyNames: List<String>,
    val capturedAtEpochMs: Long = System.currentTimeMillis()
)

data class SnapshotHashChange(
    val category: String,
    val key: String,
    val changeKind: String,
    val previousHash: String?,
    val currentHash: String?
)

data class TaskSnapshotAttribution(
    val taskPath: String,
    val outcome: String,
    val buildCacheKeyChanged: Boolean,
    val previousBuildCacheKey: String?,
    val currentBuildCacheKey: String?,
    val changes: List<SnapshotHashChange>,
    val summary: String
)

/**
 * In-memory BuildService capturing Gradle `SnapshotTaskInputsBuildOperationType$Result`
 * hashes and attributing cache misses or task failures against a prior baseline without
 * writing to disk on clean passes.
 */
abstract class RewindSnapshotInputsBuildService :
    BuildService<RewindSnapshotInputsBuildService.Params>,
    OperationCompletionListener,
    AutoCloseable {

    interface Params : BuildServiceParameters {
        val attributionFile: RegularFileProperty
        val baselineFile: RegularFileProperty
        val explainCacheMode: Property<Boolean>
        val alwaysOnMode: Property<Boolean>
        val bufferToken: Property<String>
    }

    companion object {
        const val MAX_TASKS = 2048
    }

    private val snapshots = ConcurrentHashMap<String, TaskInputSnapshotRecord>()
    private val taskOutcomes = ConcurrentHashMap<String, String>()
    private val anyFailure = AtomicBoolean(false)
    private val anyCacheMiss = AtomicBoolean(false)
    private val baselineOverride = AtomicReference<Map<String, TaskInputSnapshotRecord>?>(null)
    private val attachedListenerHandle = AtomicReference<Pair<Any, Any>?>(null)
    private val bufferEnsured = AtomicBoolean(false)

    init {
        ensureBufferAttachedIfNeeded()
    }

    private fun ensureBufferAttachedIfNeeded() {
        if (bufferEnsured.get()) return
        val token = runCatching { parameters.bufferToken.orNull }.getOrNull() ?: return
        if (bufferEnsured.compareAndSet(false, true)) {
            RewindSnapshotInputsListener.ensureBufferAttached(token, this)
        }
    }

    fun attachListenerHandle(manager: Any, proxy: Any) {
        if (attachedListenerHandle.compareAndSet(null, manager to proxy)) {
            return
        }
        val existing = attachedListenerHandle.get()
        if (existing != null && existing.second !== proxy) {
            removeListenerReflective(manager, proxy)
        }
    }

    fun detachBuildOperationListener() {
        val handle = attachedListenerHandle.getAndSet(null) ?: return
        parameters.bufferToken.orNull?.let { token ->
            RewindSnapshotInputsListener.peekBuffer(token)?.listenerHandle?.compareAndSet(handle, null)
        }
        removeListenerReflective(handle.first, handle.second)
    }

    fun recordSnapshot(record: TaskInputSnapshotRecord) {
        if (snapshots.size < MAX_TASKS || snapshots.containsKey(record.taskPath)) {
            snapshots[record.taskPath] = record
        }
    }

    fun snapshotFor(taskPath: String): TaskInputSnapshotRecord? {
        drainBufferedSnapshots()
        return snapshots[taskPath]
    }

    fun capturedSnapshots(): Map<String, TaskInputSnapshotRecord> {
        drainBufferedSnapshots()
        return TreeMap(snapshots)
    }

    private fun drainBufferedSnapshots() {
        ensureBufferAttachedIfNeeded()
        val token = parameters.bufferToken.orNull ?: return
        val buffer = RewindSnapshotInputsListener.peekBuffer(token) ?: return
        for ((path, record) in buffer.snapshots) {
            recordSnapshot(record)
        }
    }

    fun recordTaskOutcome(taskPath: String, outcome: String, failed: Boolean = false) {
        taskOutcomes[taskPath] = outcome
        if (failed) {
            anyFailure.set(true)
        }
        if (outcome == "EXECUTED") {
            anyCacheMiss.set(true)
        }
    }

    fun hasFailure(): Boolean = anyFailure.get()

    fun hasCacheMiss(): Boolean = anyCacheMiss.get()

    fun setBaselineSnapshots(baseline: Map<String, TaskInputSnapshotRecord>) {
        baselineOverride.set(baseline)
    }

    fun computeAttributions(baseline: Map<String, TaskInputSnapshotRecord>): List<TaskSnapshotAttribution> {
        val explainMode = parameters.explainCacheMode.getOrElse(false)
        val failedBuild = hasFailure()
        val attributions = ArrayList<TaskSnapshotAttribution>()
        for (path in snapshots.keys.sorted()) {
            val current = snapshots[path] ?: continue
            val outcome = taskOutcomes[path] ?: "EXECUTED"
            val attribution = RewindSnapshotInputsListener.diffSnapshots(
                previous = baseline[path],
                current = current,
                outcome = outcome
            )
            val taskFailed = outcome == "FAILED"
            val executedMiss = outcome == "EXECUTED"
            if (taskFailed ||
                attribution.buildCacheKeyChanged ||
                attribution.changes.isNotEmpty() ||
                ((explainMode || failedBuild) && executedMiss)
            ) {
                attributions.add(attribution)
            }
        }
        return attributions
    }

    override fun onFinish(event: FinishEvent) {
        ensureBufferAttachedIfNeeded()
        if (event !is TaskFinishEvent) return
        val taskPath = event.descriptor.taskPath
        val result = event.result
        val outcome = when (result) {
            is TaskFailureResult -> "FAILED"
            is TaskSkippedResult -> "SKIPPED"
            is TaskSuccessResult -> when {
                result.isFromCache -> "FROM-CACHE"
                result.isUpToDate -> "UP-TO-DATE"
                else -> "EXECUTED"
            }
            else -> "EXECUTED"
        }
        recordTaskOutcome(taskPath, outcome, result is TaskFailureResult)
    }

    fun flushAttributionIfNeeded(): File? {
        val explainMode = parameters.explainCacheMode.getOrElse(false)
        val failed = hasFailure()
        val cacheMiss = hasCacheMiss()
        val baselineFile = parameters.baselineFile.asFile.orNull
        val attributionFile = parameters.attributionFile.asFile.orNull

        val baseline: Map<String, TaskInputSnapshotRecord> = baselineOverride.get()
            ?: if (explainMode || failed || (cacheMiss && baselineFile != null && baselineFile.isFile)) {
                if (baselineFile != null && baselineFile.isFile) {
                    runCatching {
                        RewindSnapshotInputsListener.parseSnapshotsFromBaselineJson(
                            baselineFile.readText(StandardCharsets.UTF_8)
                        )
                    }.getOrElse { emptyMap() }
                } else {
                    emptyMap()
                }
            } else {
                emptyMap()
            }

        val captured = capturedSnapshots()
        val attributions = computeAttributions(baseline)
        val hasChanges = attributions.any { it.changes.isNotEmpty() || it.buildCacheKeyChanged }

        if (!failed && !explainMode) {
            if (baseline.isEmpty() || !hasChanges) {
                return null
            }
        }

        if (explainMode && baselineFile != null && captured.isNotEmpty()) {
            val baselineJson = RewindSnapshotInputsListener.serializeBaselineJson(captured)
            writeAtomic(baselineFile, baselineJson)
        }

        val shouldWriteAttribution = if (explainMode) {
            failed || cacheMiss || hasChanges
        } else {
            failed || (baseline.isNotEmpty() && hasChanges)
        }

        if (!shouldWriteAttribution || attributionFile == null) {
            return null
        }

        val status = when {
            failed -> "failed"
            hasChanges -> "cache_miss_attributed"
            cacheMiss -> "cache_miss"
            else -> "ok"
        }
        val trigger = when {
            failed -> "failure"
            explainMode -> "explain_cache"
            else -> "baseline_diff"
        }
        val json = RewindSnapshotInputsListener.serializeAttributionJson(
            status = status,
            trigger = trigger,
            attributions = attributions,
            snapshots = captured
        )
        writeAtomic(attributionFile, json)
        return attributionFile
    }

    override fun close() {
        try {
            drainBufferedSnapshots()
            flushAttributionIfNeeded()
        } finally {
            detachBuildOperationListener()
            parameters.bufferToken.orNull?.let { RewindSnapshotInputsListener.releaseBuffer(it) }
        }
    }

    private fun removeListenerReflective(manager: Any, proxy: Any) {
        RewindSnapshotInputsListener.removeListenerReflective(manager, proxy)
    }

    private fun writeAtomic(target: File, content: String) {
        val parent = target.parentFile
        if (parent != null && !parent.exists()) {
            parent.mkdirs()
        }
        val tmp = File.createTempFile(".rewind-snapshot-", ".tmp", parent)
        try {
            tmp.writeText(content, StandardCharsets.UTF_8)
            try {
                Files.move(
                    tmp.toPath(),
                    target.toPath(),
                    StandardCopyOption.REPLACE_EXISTING,
                    StandardCopyOption.ATOMIC_MOVE
                )
            } catch (_: AtomicMoveNotSupportedException) {
                Files.move(
                    tmp.toPath(),
                    target.toPath(),
                    StandardCopyOption.REPLACE_EXISTING
                )
            }
        } finally {
            if (tmp.exists()) {
                tmp.delete()
            }
        }
    }
}

/**
 * Registers and bridges Gradle's internal `SnapshotTaskInputsBuildOperationType$Result`
 * operation events into [RewindSnapshotInputsBuildService] via reflection while keeping
 * Configuration Cache and Isolated Projects intact.
 */
object RewindSnapshotInputsListener {
    const val SERVICE_NAME = "rewindSnapshotInputsBuildService"
    const val SCHEMA_VERSION = "rewind-snapshot-cache-attribution/v1"
    const val ATTRIBUTION_REL_PATH = "reports/rewind/snapshot-cache-attribution.json"
    const val BASELINE_REL_PATH = "reports/rewind/snapshot-cache-baseline.json"

    private const val MAX_FILES_PER_PROPERTY = 256
    private const val MAX_PARENT_HOPS = 16
    private const val MAX_TRACKED_OPS = 65536
    private const val MAX_ACTIVE_BUFFERS = 64
    private val HEX_CHARS = "0123456789abcdef".toCharArray()

    internal class InMemoryBuildBuffer {
        val snapshots = ConcurrentHashMap<String, TaskInputSnapshotRecord>()
        val listenerHandle = AtomicReference<Pair<Any, Any>?>(null)

        fun record(record: TaskInputSnapshotRecord) {
            if (snapshots.size < RewindSnapshotInputsBuildService.MAX_TASKS || snapshots.containsKey(record.taskPath)) {
                snapshots[record.taskPath] = record
            }
        }

        fun detachListener() {
            val handle = listenerHandle.getAndSet(null) ?: return
            removeListenerReflective(handle.first, handle.second)
        }
    }

    private val activeBuffers = ConcurrentHashMap<String, InMemoryBuildBuffer>()
    internal val lastListenerManagerRef = AtomicReference<Any?>(null)

    internal fun peekBuffer(token: String): InMemoryBuildBuffer? = activeBuffers[token]

    internal fun releaseBuffer(token: String) {
        val buf = activeBuffers.remove(token) ?: return
        buf.detachListener()
        buf.snapshots.clear()
    }

    internal fun ensureBufferAttached(token: String, service: RewindSnapshotInputsBuildService) {
        val existing = activeBuffers[token]
        if (existing != null) {
            existing.listenerHandle.get()?.let { (manager, proxy) ->
                service.attachListenerHandle(manager, proxy)
            }
            return
        }
        if (activeBuffers.size >= MAX_ACTIVE_BUFFERS) {
            activeBuffers.keys.firstOrNull()?.let { releaseBuffer(it) }
        }
        val candidate = InMemoryBuildBuffer()
        val prev = activeBuffers.putIfAbsent(token, candidate)
        val buffer = prev ?: candidate
        if (prev == null) {
            val manager = lastListenerManagerRef.get()
            if (manager != null) {
                attachListenerToManager(manager, buffer)
            }
        }
        buffer.listenerHandle.get()?.let { (manager, proxy) ->
            service.attachListenerHandle(manager, proxy)
        }
    }

    fun register(
        project: Project,
        listenerRegistry: BuildEventsListenerRegistry,
        alwaysOn: Boolean,
        explainCache: Boolean
    ): Provider<RewindSnapshotInputsBuildService>? {
        if (!alwaysOn && !explainCache) return null

        val existing = project.gradle.sharedServices.registrations.findByName(SERVICE_NAME)
        if (existing != null) {
            val params = existing.parameters as? RewindSnapshotInputsBuildService.Params ?: return null
            if (explainCache) {
                runCatching { params.explainCacheMode.set(true) }
            }
            if (alwaysOn) {
                runCatching { params.alwaysOnMode.set(true) }
            }
        }

        val rootDirProp: Directory = if (project.path == ":") {
            project.layout.projectDirectory
        } else {
            runCatching { project.isolated.rootProject.projectDirectory }
                .getOrElse { project.rootProject.layout.projectDirectory }
        }
        val configuredRootBuildDir = project.providers.gradleProperty("rewind.rootBuildDir").orNull
            ?.trim()?.takeIf { it.isNotEmpty() }
            ?: project.providers.systemProperty("rewind.rootBuildDir").orNull
                ?.trim()?.takeIf { it.isNotEmpty() }
        val buildDir = when {
            project.path == ":" -> project.layout.buildDirectory
            !RewindPlugin.isIsolatedProjectsEnabled(project) -> project.rootProject.layout.buildDirectory
            configuredRootBuildDir != null -> {
                val f = File(configuredRootBuildDir)
                if (f.isAbsolute) {
                    project.objects.directoryProperty().fileValue(f)
                } else {
                    project.objects.directoryProperty().value(rootDirProp.dir(configuredRootBuildDir))
                }
            }
            else -> project.objects.directoryProperty().value(rootDirProp.dir("build"))
        }

        val bufferToken = if (existing == null) {
            if (activeBuffers.size >= MAX_ACTIVE_BUFFERS) {
                activeBuffers.keys.firstOrNull()?.let { releaseBuffer(it) }
            }
            java.util.UUID.randomUUID().toString()
        } else {
            null
        }
        val buildBuffer = bufferToken?.let { token ->
            InMemoryBuildBuffer().also { activeBuffers[token] = it }
        }

        val serviceProvider = project.gradle.sharedServices.registerIfAbsent(
            SERVICE_NAME,
            RewindSnapshotInputsBuildService::class.java
        ) {
            parameters.attributionFile.set(buildDir.file(ATTRIBUTION_REL_PATH))
            parameters.baselineFile.set(buildDir.file(BASELINE_REL_PATH))
            parameters.explainCacheMode.set(explainCache)
            parameters.alwaysOnMode.set(alwaysOn)
            if (bufferToken != null) {
                parameters.bufferToken.set(bufferToken)
            }
        }

        if (existing == null) {
            listenerRegistry.onTaskCompletion(serviceProvider)
            if (buildBuffer != null) {
                attachBuildOperationListener(project, buildBuffer)
            }
        }

        return serviceProvider
    }

    private fun attachBuildOperationListener(
        project: Project,
        buildBuffer: InMemoryBuildBuffer
    ) {
        runCatching {
            val gradleServices = project.gradle.javaClass.getMethod("getServices").invoke(project.gradle)
            val listenerManagerClass = Class.forName("org.gradle.internal.operations.BuildOperationListenerManager")
            val manager = gradleServices.javaClass.getMethod("get", Class::class.java)
                .invoke(gradleServices, listenerManagerClass) ?: return
            lastListenerManagerRef.set(manager)
            attachListenerToManager(manager, buildBuffer)
        }
    }

    internal fun attachListenerToManager(
        manager: Any,
        buildBuffer: InMemoryBuildBuffer
    ) {
        runCatching {
            val listenerManagerClass = runCatching {
                Class.forName("org.gradle.internal.operations.BuildOperationListenerManager")
            }.getOrNull()
            val addMethod = if (listenerManagerClass != null && listenerManagerClass.isInstance(manager)) {
                val listenerInterface = Class.forName("org.gradle.internal.operations.BuildOperationListener")
                listenerManagerClass.getMethod("addListener", listenerInterface)
            } else {
                findMethod(manager.javaClass, "addListener", 1)
            } ?: return
            val listenerInterface = addMethod.parameterTypes[0].takeIf { it.isInterface }
                ?: Class.forName("org.gradle.internal.operations.BuildOperationListener")

            val activeTaskByOpId = ConcurrentHashMap<Any, String>()
            val parentByOpId = ConcurrentHashMap<Any, Any>()
            val rootOpIdRef = AtomicReference<Any?>(null)

            val handler = InvocationHandler { proxy, method, args ->
                when (method.name) {
                    "equals" -> proxy === args?.firstOrNull()
                    "hashCode" -> System.identityHashCode(proxy)
                    "toString" -> "RewindSnapshotInputsBuildOperationListener"
                    "started" -> {
                        val descriptor = args?.getOrNull(0)
                        if (descriptor != null) {
                            val id = invokeNoArg(descriptor, "getId")
                            val parentId = invokeNoArg(descriptor, "getParentId")
                            if (id != null && parentId == null) {
                                rootOpIdRef.compareAndSet(null, id)
                            }
                            if (id != null && parentId != null && parentByOpId.size < MAX_TRACKED_OPS) {
                                parentByOpId[id] = parentId
                            }
                            val details = invokeNoArg(descriptor, "getDetails")
                            if (details != null && id != null && activeTaskByOpId.size < MAX_TRACKED_OPS) {
                                val taskPath = invokeNoArg(details, "getTaskPath") as? String
                                if (!taskPath.isNullOrEmpty()) {
                                    activeTaskByOpId[id] = taskPath
                                }
                            }
                        }
                        null
                    }
                    "finished" -> {
                        val descriptor = args?.getOrNull(0)
                        val finishEvent = args?.getOrNull(1)
                        val id = descriptor?.let { invokeNoArg(it, "getId") }
                        val parentId = descriptor?.let { invokeNoArg(it, "getParentId") }
                        try {
                            val result = finishEvent?.let { invokeNoArg(it, "getResult") }
                            if (result != null && isSnapshotTaskInputsResult(result)) {
                                val taskPath = resolveTaskPath(id, descriptor, activeTaskByOpId, parentByOpId)
                                if (taskPath != null) {
                                    extractSnapshotFromOperationResult(taskPath, result)?.let { record ->
                                        buildBuffer.record(record)
                                    }
                                }
                            }
                        } finally {
                            if (id != null) {
                                activeTaskByOpId.remove(id)
                                parentByOpId.remove(id)
                            }
                            if (isRootBuildOperationFinish(id, parentId, descriptor, rootOpIdRef)) {
                                buildBuffer.detachListener()
                            }
                        }
                        null
                    }
                    else -> null
                }
            }

            val proxy = Proxy.newProxyInstance(
                listenerInterface.classLoader,
                arrayOf(listenerInterface),
                handler
            )
            buildBuffer.listenerHandle.set(manager to proxy)
            makeAccessible(addMethod, manager)
            addMethod.invoke(manager, proxy)
        }
    }

    internal fun removeListenerReflective(manager: Any, proxy: Any) {
        runCatching {
            val listenerManagerClass = runCatching {
                Class.forName("org.gradle.internal.operations.BuildOperationListenerManager")
            }.getOrNull()
            val method = if (listenerManagerClass != null && listenerManagerClass.isInstance(manager)) {
                val listenerInterface = Class.forName("org.gradle.internal.operations.BuildOperationListener")
                listenerManagerClass.getMethod("removeListener", listenerInterface)
            } else {
                findMethod(manager.javaClass, "removeListener", 1)
            } ?: return
            makeAccessible(method, manager)
            method.invoke(manager, proxy)
        }
    }

    private fun isRootBuildOperationFinish(
        id: Any?,
        parentId: Any?,
        descriptor: Any?,
        rootOpIdRef: AtomicReference<Any?>
    ): Boolean {
        val rootId = rootOpIdRef.get()
        if (rootId != null && id != null && id == rootId) {
            return true
        }
        if (parentId != null || descriptor == null) {
            return false
        }
        val name = invokeNoArg(descriptor, "getName") as? String
        val displayName = invokeNoArg(descriptor, "getDisplayName") as? String
        return name == "Run build" || displayName == "Run build"
    }

    private fun resolveTaskPath(
        opId: Any?,
        descriptor: Any?,
        activeTaskByOpId: Map<Any, String>,
        parentByOpId: Map<Any, Any>
    ): String? {
        var cur: Any? = opId
        var hops = 0
        while (cur != null && hops < MAX_PARENT_HOPS) {
            val found = activeTaskByOpId[cur]
            if (found != null) return found
            cur = parentByOpId[cur]
            hops++
        }
        val displayName = descriptor?.let { invokeNoArg(it, "getDisplayName") as? String }
        return parseTaskPathFromDisplayName(displayName)
    }

    private fun parseTaskPathFromDisplayName(displayName: String?): String? {
        if (displayName.isNullOrBlank()) return null
        val quotedStart = displayName.indexOf("':")
        if (quotedStart >= 0) {
            val quotedEnd = displayName.indexOf('\'', quotedStart + 1)
            if (quotedEnd > quotedStart + 1) {
                return displayName.substring(quotedStart + 1, quotedEnd)
            }
        }
        val colonIdx = displayName.indexOf(':')
        if (colonIdx >= 0) {
            val end = displayName.indexOfAny(charArrayOf(' ', '\'', '"', ')'), colonIdx)
            val candidate = if (end > colonIdx) displayName.substring(colonIdx, end) else displayName.substring(colonIdx)
            if (candidate.length > 1) return candidate
        }
        return null
    }

    internal fun isSnapshotTaskInputsResult(result: Any): Boolean {
        val visited = HashSet<Class<*>>()
        val queue = ArrayDeque<Class<*>>()
        queue.add(result.javaClass)
        while (queue.isNotEmpty()) {
            val cls = queue.removeFirst()
            if (!visited.add(cls)) continue
            if (cls.name.contains("SnapshotTaskInputsBuildOperationType\$Result")) {
                return true
            }
            cls.superclass?.let { queue.add(it) }
            for (iface in cls.interfaces) {
                queue.add(iface)
            }
        }
        val methods = result.javaClass.methods
        var hasHashBytes = false
        var hasInputValueHashesBytes = false
        for (m in methods) {
            if (m.parameterCount == 0) {
                if (m.name == "getHashBytes") hasHashBytes = true
                if (m.name == "getInputValueHashesBytes") hasInputValueHashesBytes = true
            }
        }
        return hasHashBytes && hasInputValueHashesBytes
    }

    fun extractSnapshotFromOperationResult(taskPath: String, resultObj: Any): TaskInputSnapshotRecord? {
        return runCatching {
            val buildCacheKeyHex = bytesToHex(invokeNoArg(resultObj, "getHashBytes") as? ByteArray)
            val classLoaderHashHex = bytesToHex(invokeNoArg(resultObj, "getClassLoaderHashBytes") as? ByteArray)

            val actionClassLoaderHashesHex = (invokeNoArg(resultObj, "getActionClassLoaderHashesBytes") as? Collection<*>)
                .orEmpty()
                .map { bytesToHex(it as? ByteArray) ?: "null" }

            val actionClassNames = (invokeNoArg(resultObj, "getActionClassNames") as? Collection<*>)
                .orEmpty()
                .mapNotNull { it?.toString() }

            val inputValueHashesHex = TreeMap<String, String>()
            val rawInputValues = invokeNoArg(resultObj, "getInputValueHashesBytes") as? Map<*, *>
            if (rawInputValues != null) {
                for ((k, v) in rawInputValues) {
                    val key = k?.toString() ?: continue
                    val hex = bytesToHex(v as? ByteArray) ?: continue
                    inputValueHashesHex[key] = hex
                }
            }

            val unknownClassLoaderProperties = (invokeNoArg(resultObj, "getInputPropertiesLoadedByUnknownClassLoader") as? Collection<*>)
                .orEmpty()
                .mapNotNull { it?.toString() }
                .sorted()

            val outputPropertyNames = (invokeNoArg(resultObj, "getOutputPropertyNames") as? Collection<*>)
                .orEmpty()
                .mapNotNull { it?.toString() }
                .sorted()

            val inputFileProperties = extractInputFileProperties(resultObj)

            TaskInputSnapshotRecord(
                taskPath = taskPath,
                buildCacheKeyHex = buildCacheKeyHex,
                classLoaderHashHex = classLoaderHashHex,
                actionClassLoaderHashesHex = actionClassLoaderHashesHex,
                actionClassNames = actionClassNames,
                inputValueHashesHex = inputValueHashesHex,
                inputFileProperties = inputFileProperties,
                unknownClassLoaderProperties = unknownClassLoaderProperties,
                outputPropertyNames = outputPropertyNames
            )
        }.getOrNull()
    }

    private fun extractInputFileProperties(resultObj: Any): Map<String, SnapshotInputFileProperty> {
        val fileProps = TreeMap<String, SnapshotInputFileProperty>()
        val visitMethod = findMethod(resultObj.javaClass, "visitInputFileProperties", 1) ?: return fileProps
        val visitorInterface = visitMethod.parameterTypes[0]
        if (!visitorInterface.isInterface) return fileProps

        var currentPropName: String? = null
        var currentNorm: String? = null
        var currentPropHashHex: String? = null
        var currentFiles = ArrayList<SnapshotInputFileEntry>()

        val visitorHandler = InvocationHandler { proxy, method, args ->
            when (method.name) {
                "equals" -> proxy === args?.firstOrNull()
                "hashCode" -> System.identityHashCode(proxy)
                "toString" -> "RewindInputFilePropertyVisitor"
                "preProperty" -> {
                    val state = args?.getOrNull(0)
                    if (state != null) {
                        currentPropName = (invokeNoArg(state, "getPropertyName") as? String) ?: "unknown"
                        currentNorm = invokeNoArg(state, "getPropertyNormalizationStrategyName") as? String
                        currentPropHashHex = bytesToHex(invokeNoArg(state, "getPropertyHashBytes") as? ByteArray)
                        currentFiles = ArrayList()
                    }
                    null
                }
                "file" -> {
                    val state = args?.getOrNull(0)
                    if (state != null && currentFiles.size < MAX_FILES_PER_PROPERTY) {
                        val path = (invokeNoArg(state, "getPath") as? String)
                            ?: (invokeNoArg(state, "getName") as? String)
                        val hashHex = bytesToHex(invokeNoArg(state, "getHashBytes") as? ByteArray)
                        if (path != null && hashHex != null) {
                            currentFiles.add(SnapshotInputFileEntry(path = path, hashHex = hashHex))
                        }
                    }
                    null
                }
                "postProperty" -> {
                    val propName = currentPropName
                    if (propName != null) {
                        fileProps[propName] = SnapshotInputFileProperty(
                            propertyName = propName,
                            normalizationStrategy = currentNorm,
                            propertyHashHex = currentPropHashHex,
                            files = currentFiles.sortedBy { it.path }
                        )
                    }
                    currentPropName = null
                    currentNorm = null
                    currentPropHashHex = null
                    currentFiles = ArrayList()
                    null
                }
                else -> null
            }
        }

        runCatching {
            val visitorProxy = Proxy.newProxyInstance(
                visitorInterface.classLoader,
                arrayOf(visitorInterface),
                visitorHandler
            )
            makeAccessible(visitMethod, resultObj)
            visitMethod.invoke(resultObj, visitorProxy)
        }
        return fileProps
    }

    fun diffSnapshots(
        previous: TaskInputSnapshotRecord?,
        current: TaskInputSnapshotRecord,
        outcome: String = "EXECUTED"
    ): TaskSnapshotAttribution {
        if (previous == null) {
            return TaskSnapshotAttribution(
                taskPath = current.taskPath,
                outcome = outcome,
                buildCacheKeyChanged = false,
                previousBuildCacheKey = null,
                currentBuildCacheKey = current.buildCacheKeyHex,
                changes = emptyList(),
                summary = "No baseline snapshot for ${current.taskPath} (outcome=$outcome, buildCacheKey=${current.buildCacheKeyHex ?: "none"})"
            )
        }

        val changes = ArrayList<SnapshotHashChange>()
        val buildCacheKeyChanged = previous.buildCacheKeyHex != current.buildCacheKeyHex
        if (buildCacheKeyChanged) {
            changes.add(
                SnapshotHashChange(
                    category = "build_cache_key",
                    key = "buildCacheKey",
                    changeKind = changeKindFor(previous.buildCacheKeyHex, current.buildCacheKeyHex),
                    previousHash = previous.buildCacheKeyHex,
                    currentHash = current.buildCacheKeyHex
                )
            )
        }

        if (previous.classLoaderHashHex != current.classLoaderHashHex) {
            changes.add(
                SnapshotHashChange(
                    category = "implementation_classloader",
                    key = "classLoaderHash",
                    changeKind = changeKindFor(previous.classLoaderHashHex, current.classLoaderHashHex),
                    previousHash = previous.classLoaderHashHex,
                    currentHash = current.classLoaderHashHex
                )
            )
        }

        val maxActions = maxOf(previous.actionClassLoaderHashesHex.size, current.actionClassLoaderHashesHex.size)
        for (i in 0 until maxActions) {
            val prevHash = previous.actionClassLoaderHashesHex.getOrNull(i)
            val currHash = current.actionClassLoaderHashesHex.getOrNull(i)
            if (prevHash != currHash) {
                changes.add(
                    SnapshotHashChange(
                        category = "action_classloader",
                        key = "action[$i]",
                        changeKind = changeKindFor(prevHash, currHash),
                        previousHash = prevHash,
                        currentHash = currHash
                    )
                )
            }
        }

        val valueKeys = (previous.inputValueHashesHex.keys + current.inputValueHashesHex.keys).sorted()
        for (propName in valueKeys) {
            val prevHash = previous.inputValueHashesHex[propName]
            val currHash = current.inputValueHashesHex[propName]
            if (prevHash != currHash) {
                changes.add(
                    SnapshotHashChange(
                        category = "input_value_property",
                        key = propName,
                        changeKind = changeKindFor(prevHash, currHash),
                        previousHash = prevHash,
                        currentHash = currHash
                    )
                )
            }
        }

        val filePropNames = (previous.inputFileProperties.keys + current.inputFileProperties.keys).sorted()
        for (propName in filePropNames) {
            val prevProp = previous.inputFileProperties[propName]
            val currProp = current.inputFileProperties[propName]
            if (prevProp == null) {
                changes.add(
                    SnapshotHashChange(
                        category = "input_file_property",
                        key = propName,
                        changeKind = "added",
                        previousHash = null,
                        currentHash = currProp?.propertyHashHex
                    )
                )
            } else if (currProp == null) {
                changes.add(
                    SnapshotHashChange(
                        category = "input_file_property",
                        key = propName,
                        changeKind = "removed",
                        previousHash = prevProp.propertyHashHex,
                        currentHash = null
                    )
                )
            } else if (prevProp.propertyHashHex != currProp.propertyHashHex) {
                changes.add(
                    SnapshotHashChange(
                        category = "input_file_property",
                        key = propName,
                        changeKind = "changed",
                        previousHash = prevProp.propertyHashHex,
                        currentHash = currProp.propertyHashHex
                    )
                )
            }

            val prevFiles = prevProp?.files.orEmpty().associateBy({ it.path }, { it.hashHex })
            val currFiles = currProp?.files.orEmpty().associateBy({ it.path }, { it.hashHex })
            val allFilePaths = (prevFiles.keys + currFiles.keys).sorted()
            for (filePath in allFilePaths) {
                val prevFileHash = prevFiles[filePath]
                val currFileHash = currFiles[filePath]
                if (prevFileHash != currFileHash) {
                    changes.add(
                        SnapshotHashChange(
                            category = "input_file",
                            key = "$propName:$filePath",
                            changeKind = changeKindFor(prevFileHash, currFileHash),
                            previousHash = prevFileHash,
                            currentHash = currFileHash
                        )
                    )
                }
            }
        }

        val summary = if (changes.isEmpty()) {
            "No input snapshot hash changes detected"
        } else {
            val rootCauses = changes.filter { it.category != "build_cache_key" }
            if (buildCacheKeyChanged) {
                if (rootCauses.isNotEmpty()) {
                    val labels = rootCauses.take(5).joinToString(", ") { "${it.category}:${it.key}" }
                    val suffix = if (rootCauses.size > 5) " (+${rootCauses.size - 5} more)" else ""
                    "Build cache key changed due to: $labels$suffix"
                } else {
                    "Build cache key changed (build_cache_key:buildCacheKey)"
                }
            } else {
                val labels = changes.take(5).joinToString(", ") { "${it.category}:${it.key}" }
                val suffix = if (changes.size > 5) " (+${changes.size - 5} more)" else ""
                "Input snapshot changes detected: $labels$suffix"
            }
        }

        return TaskSnapshotAttribution(
            taskPath = current.taskPath,
            outcome = outcome,
            buildCacheKeyChanged = buildCacheKeyChanged,
            previousBuildCacheKey = previous.buildCacheKeyHex,
            currentBuildCacheKey = current.buildCacheKeyHex,
            changes = changes,
            summary = summary
        )
    }

    fun bytesToHex(bytes: ByteArray?): String? {
        if (bytes == null) return null
        val chars = CharArray(bytes.size * 2)
        for (i in bytes.indices) {
            val v = bytes[i].toInt() and 0xFF
            chars[i * 2] = HEX_CHARS[v ushr 4]
            chars[i * 2 + 1] = HEX_CHARS[v and 0x0F]
        }
        return String(chars)
    }

    fun serializeBaselineJson(snapshots: Map<String, TaskInputSnapshotRecord>): String {
        val root = LinkedHashMap<String, Any?>()
        root["schemaVersion"] = SCHEMA_VERSION
        root["generatedAtEpochMs"] = System.currentTimeMillis()
        root["taskCount"] = snapshots.size
        root["snapshots"] = serializeSnapshotsMap(snapshots)
        return RewindJson.write(root)
    }

    fun serializeAttributionJson(
        status: String,
        trigger: String,
        attributions: List<TaskSnapshotAttribution>,
        snapshots: Map<String, TaskInputSnapshotRecord>
    ): String {
        val root = LinkedHashMap<String, Any?>()
        root["schemaVersion"] = SCHEMA_VERSION
        root["status"] = status
        root["trigger"] = trigger
        root["generatedAtEpochMs"] = System.currentTimeMillis()
        root["taskCount"] = snapshots.size
        root["attributionCount"] = attributions.size
        root["attributions"] = attributions.map { attr ->
            LinkedHashMap<String, Any?>().apply {
                put("taskPath", attr.taskPath)
                put("outcome", attr.outcome)
                put("buildCacheKeyChanged", attr.buildCacheKeyChanged)
                put("previousBuildCacheKey", attr.previousBuildCacheKey)
                put("currentBuildCacheKey", attr.currentBuildCacheKey)
                put("summary", attr.summary)
                put(
                    "changes",
                    attr.changes.map { change ->
                        LinkedHashMap<String, Any?>().apply {
                            put("category", change.category)
                            put("key", change.key)
                            put("changeKind", change.changeKind)
                            put("previousHash", change.previousHash)
                            put("currentHash", change.currentHash)
                        }
                    }
                )
            }
        }
        root["snapshots"] = serializeSnapshotsMap(snapshots)
        return RewindJson.write(root)
    }

    fun parseSnapshotsFromBaselineJson(text: String): Map<String, TaskInputSnapshotRecord> {
        val root = RewindJson.asObject(RewindJson.parse(text))
        val snapshotsObj = RewindJson.asObject(root["snapshots"])
        val result = TreeMap<String, TaskInputSnapshotRecord>()
        for ((taskKey, rawRecord) in snapshotsObj) {
            val recObj = RewindJson.asObject(rawRecord)
            if (recObj.isEmpty()) continue
            val taskPath = RewindJson.asString(recObj["taskPath"]) ?: taskKey
            val buildCacheKeyHex = RewindJson.asString(recObj["buildCacheKeyHex"])
            val classLoaderHashHex = RewindJson.asString(recObj["classLoaderHashHex"])
            val actionClassLoaderHashesHex = RewindJson.asStringList(recObj["actionClassLoaderHashesHex"])
            val actionClassNames = RewindJson.asStringList(recObj["actionClassNames"])
            val inputValueHashesHex = TreeMap<String, String>().apply {
                putAll(RewindJson.asStringMap(recObj["inputValueHashesHex"]))
            }
            val inputFilePropsObj = RewindJson.asObject(recObj["inputFileProperties"])
            val inputFileProperties = TreeMap<String, SnapshotInputFileProperty>()
            for ((propKey, rawProp) in inputFilePropsObj) {
                val propObj = RewindJson.asObject(rawProp)
                val propName = RewindJson.asString(propObj["propertyName"]) ?: propKey
                val norm = RewindJson.asString(propObj["normalizationStrategy"])
                val propHash = RewindJson.asString(propObj["propertyHashHex"])
                val files = RewindJson.asArray(propObj["files"]).mapNotNull { rawEntry ->
                    val entryObj = RewindJson.asObject(rawEntry)
                    val path = RewindJson.asString(entryObj["path"]) ?: return@mapNotNull null
                    val hash = RewindJson.asString(entryObj["hashHex"]) ?: return@mapNotNull null
                    SnapshotInputFileEntry(path = path, hashHex = hash)
                }
                inputFileProperties[propName] = SnapshotInputFileProperty(
                    propertyName = propName,
                    normalizationStrategy = norm,
                    propertyHashHex = propHash,
                    files = files
                )
            }
            val unknownClassLoaderProperties = RewindJson.asStringList(recObj["unknownClassLoaderProperties"])
            val outputPropertyNames = RewindJson.asStringList(recObj["outputPropertyNames"])
            val capturedAtEpochMs = RewindJson.asLong(recObj["capturedAtEpochMs"], 0L)

            result[taskPath] = TaskInputSnapshotRecord(
                taskPath = taskPath,
                buildCacheKeyHex = buildCacheKeyHex,
                classLoaderHashHex = classLoaderHashHex,
                actionClassLoaderHashesHex = actionClassLoaderHashesHex,
                actionClassNames = actionClassNames,
                inputValueHashesHex = inputValueHashesHex,
                inputFileProperties = inputFileProperties,
                unknownClassLoaderProperties = unknownClassLoaderProperties,
                outputPropertyNames = outputPropertyNames,
                capturedAtEpochMs = capturedAtEpochMs
            )
        }
        return result
    }

    private fun serializeSnapshotsMap(
        snapshots: Map<String, TaskInputSnapshotRecord>
    ): Map<String, Any?> {
        val out = TreeMap<String, Any?>()
        for ((taskPath, rec) in snapshots) {
            out[taskPath] = LinkedHashMap<String, Any?>().apply {
                put("taskPath", rec.taskPath)
                put("buildCacheKeyHex", rec.buildCacheKeyHex)
                put("classLoaderHashHex", rec.classLoaderHashHex)
                put("actionClassLoaderHashesHex", rec.actionClassLoaderHashesHex)
                put("actionClassNames", rec.actionClassNames)
                put("inputValueHashesHex", TreeMap(rec.inputValueHashesHex))
                put(
                    "inputFileProperties",
                    TreeMap<String, Any?>().apply {
                        for ((propName, prop) in rec.inputFileProperties) {
                            put(
                                propName,
                                LinkedHashMap<String, Any?>().apply {
                                    put("propertyName", prop.propertyName)
                                    put("normalizationStrategy", prop.normalizationStrategy)
                                    put("propertyHashHex", prop.propertyHashHex)
                                    put(
                                        "files",
                                        prop.files.map { file ->
                                            LinkedHashMap<String, Any?>().apply {
                                                put("path", file.path)
                                                put("hashHex", file.hashHex)
                                            }
                                        }
                                    )
                                }
                            )
                        }
                    }
                )
                put("unknownClassLoaderProperties", rec.unknownClassLoaderProperties)
                put("outputPropertyNames", rec.outputPropertyNames)
                put("capturedAtEpochMs", rec.capturedAtEpochMs)
            }
        }
        return out
    }

    private fun changeKindFor(previous: String?, current: String?): String = when {
        previous == null && current != null -> "added"
        previous != null && current == null -> "removed"
        else -> "changed"
    }

    private fun invokeNoArg(target: Any, methodName: String): Any? {
        val method = findMethod(target.javaClass, methodName, 0) ?: return null
        return runCatching {
            makeAccessible(method, target)
            method.invoke(target)
        }.getOrNull()
    }

    private fun findMethod(cls: Class<*>, name: String, paramCount: Int): Method? {
        val visited = HashSet<Class<*>>()
        val queue = ArrayDeque<Class<*>>()
        queue.add(cls)
        while (queue.isNotEmpty()) {
            val cur = queue.removeFirst()
            if (!visited.add(cur)) continue
            if (java.lang.reflect.Modifier.isPublic(cur.modifiers)) {
                cur.declaredMethods.firstOrNull {
                    it.name == name &&
                        it.parameterCount == paramCount &&
                        java.lang.reflect.Modifier.isPublic(it.modifiers)
                }?.let { return it }
            }
            for (iface in cur.interfaces) {
                queue.add(iface)
            }
            cur.superclass?.let { queue.add(it) }
        }
        return cls.methods.firstOrNull { it.name == name && it.parameterCount == paramCount }
            ?: cls.declaredMethods.firstOrNull { it.name == name && it.parameterCount == paramCount }
    }

    private fun makeAccessible(method: Method, target: Any) {
        if (!method.canAccess(target)) {
            method.isAccessible = true
        }
    }
}
