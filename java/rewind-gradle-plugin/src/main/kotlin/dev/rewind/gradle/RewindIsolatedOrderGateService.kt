package dev.rewind.gradle

import org.gradle.api.Action
import org.gradle.api.Project
import org.gradle.api.Task
import org.gradle.api.file.RegularFileProperty
import org.gradle.api.logging.Logging
import org.gradle.api.provider.Property
import org.gradle.api.provider.Provider
import org.gradle.api.services.BuildService
import org.gradle.api.services.BuildServiceParameters
import org.gradle.tooling.events.FinishEvent
import org.gradle.tooling.events.OperationCompletionListener
import org.gradle.tooling.events.task.TaskFailureResult
import org.gradle.tooling.events.task.TaskFinishEvent
import java.io.BufferedOutputStream
import java.io.ByteArrayInputStream
import java.io.DataInputStream
import java.io.DataOutputStream
import java.io.File
import java.io.FileOutputStream
import java.nio.file.AtomicMoveNotSupportedException
import java.nio.file.Files
import java.nio.file.StandardCopyOption
import java.util.TreeMap
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.locks.ReentrantLock
import kotlin.concurrent.withLock

/**
 * Execution-time task order specification decoded lazily from the binary or text control file,
 * or synthesized from fallback BuildService parameters.
 */
data class ActiveTaskOrderSpec(
    val seed: Long,
    val orderedTasks: List<String>,
    val swapTaskPair: Pair<String, String>? = null,
    val flags: Int = 0
)

/**
 * Configuration-Cache and Gradle Isolated-Projects safe [BuildService] that coordinates
 * parallel task execution order at execution time without cross-project configuration coupling.
 */
abstract class RewindIsolatedOrderGateService :
    BuildService<RewindIsolatedOrderGateService.Params>,
    OperationCompletionListener,
    AutoCloseable {

    interface Params : BuildServiceParameters {
        val controlFile: RegularFileProperty
        val controlFilePath: Property<String>
        val outputFile: RegularFileProperty
        val defaultSeed: Property<Long>
        val gateTimeoutMs: Property<Long>
        val swapTaskPair: Property<String>
        val forceTaskOrder: Property<String>
        val logSeedOnFailure: Property<Boolean>
    }

    private val lock = ReentrantLock()
    private val condition = lock.newCondition()
    private val specLock = Any()

    @Volatile
    private var cachedSpec: ActiveTaskOrderSpec? = null

    private val plannedTasks = HashSet<String>()
    private val completedTasks = HashSet<String>()
    private val runningTasks = HashSet<String>()
    private val waitingByRank = TreeMap<Int, String>()
    private val executedOrder = ArrayList<String>()
    private val executedOutcomes = LinkedHashMap<String, String>()
    private val anyFailed = AtomicBoolean(false)
    private val seedLoggedOnFailure = AtomicBoolean(false)
    private val closed = AtomicBoolean(false)

    /**
     * Returns the lazily loaded [ActiveTaskOrderSpec] from the control file, falling back to
     * service parameters when the control file is missing, empty, or invalid.
     */
    fun activeSpec(): ActiveTaskOrderSpec {
        cachedSpec?.let { return it }
        synchronized(specLock) {
            cachedSpec?.let { return it }
            val loaded = loadSpecFromParams()
            cachedSpec = loaded
            return loaded
        }
    }

    /**
     * Clears the cached spec and re-reads the control file (primarily for unit tests).
     */
    fun reloadControlFile(): ActiveTaskOrderSpec {
        synchronized(specLock) {
            val loaded = loadSpecFromParams()
            cachedSpec = loaded
            return loaded
        }
    }

    private fun loadSpecFromParams(): ActiveTaskOrderSpec {
        val file = parameters.controlFile.orNull?.asFile
            ?: parameters.controlFilePath.orNull?.trim()?.takeIf { it.isNotEmpty() }?.let(::File)
        val parsed = if (file != null) readControlFile(file) else null
        if (parsed != null) {
            return parsed
        }
        return ActiveTaskOrderSpec(
            seed = parameters.defaultSeed.getOrElse(0L),
            orderedTasks = RewindTaskOrderService.parseTaskListProp(parameters.forceTaskOrder.orNull),
            swapTaskPair = RewindTaskOrderService.parseSwapTaskPairProp(parameters.swapTaskPair.orNull)
        )
    }

    /**
     * Records the set of task paths known to be scheduled for this build so subset invocations
     * do not block waiting on unscheduled predecessors.
     */
    fun registerPlannedTasks(taskPaths: Collection<String>) {
        lock.withLock {
            plannedTasks.clear()
            plannedTasks.addAll(taskPaths)
            condition.signalAll()
        }
    }

    /**
     * Blocks until all planned predecessors of [taskPath] in the active order have completed,
     * a task failure occurs, the service closes, or [Params.gateTimeoutMs] elapses.
     *
     * Returns `true` if all required predecessors completed cleanly before proceeding, or `false`
     * if unblocked early due to failure, service closure, interrupt, or timeout.
     */
    fun awaitTurn(taskPath: String): Boolean {
        val spec = activeSpec()
        val ordered = effectiveOrderedTasks(spec)
        val idx = ordered.indexOf(taskPath)
        if (idx < 0) {
            return true
        }

        val timeoutMs = parameters.gateTimeoutMs.getOrElse(DEFAULT_TIMEOUT_MS).coerceAtLeast(0L)
        val deadlineNs = System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(timeoutMs)

        lock.withLock {
            fun pendingPredecessors(): List<String> {
                val hasPlan = plannedTasks.isNotEmpty()
                val missing = ArrayList<String>()
                for (i in 0 until idx) {
                    val pred = ordered[i]
                    if (pred == taskPath) continue
                    if (hasPlan && pred !in plannedTasks) continue
                    if (pred !in completedTasks) {
                        missing.add(pred)
                    }
                }
                return missing
            }

            try {
                while (!anyFailed.get() && !closed.get()) {
                    val pending = pendingPredecessors()
                    if (pending.isEmpty()) {
                        return true
                    }
                    val remainingNs = deadlineNs - System.nanoTime()
                    if (remainingNs <= 0L) {
                        Logging.getLogger(RewindIsolatedOrderGateService::class.java).warn(
                            "[rewind] Isolated order gate timed out after ${timeoutMs}ms waiting for $taskPath predecessors: $pending"
                        )
                        return false
                    }
                    waitingByRank[idx] = taskPath
                    val hasPlan = plannedTasks.isNotEmpty()
                    try {
                        if (!hasPlan && runningTasks.isEmpty() && waitingByRank.isNotEmpty()) {
                            val graceNs = minOf(remainingNs, IDLE_FRONTIER_GRACE_NS)
                            condition.awaitNanos(graceNs)
                            if (!anyFailed.get() &&
                                !closed.get() &&
                                plannedTasks.isEmpty() &&
                                runningTasks.isEmpty() &&
                                waitingByRank.isNotEmpty() &&
                                waitingByRank.firstKey() == idx &&
                                pendingPredecessors().isNotEmpty()
                            ) {
                                return false
                            }
                        } else {
                            condition.awaitNanos(remainingNs)
                        }
                    } catch (_: InterruptedException) {
                        Thread.currentThread().interrupt()
                        return false
                    }
                }
                return pendingPredecessors().isEmpty() && !anyFailed.get()
            } finally {
                waitingByRank.remove(idx, taskPath)
                runningTasks.add(taskPath)
            }
        }
    }

    /**
     * Records completion of [taskPath], deduplicating repeated exit/listener notifications while
     * preserving first-observed execution order and waking waiting downstream tasks.
     */
    fun markCompleted(taskPath: String, outcome: String = "Executed", failed: Boolean = false) {
        lock.withLock {
            runningTasks.remove(taskPath)
            if (!executedOutcomes.containsKey(taskPath)) {
                executedOrder.add(taskPath)
                executedOutcomes[taskPath] = outcome
            } else if (failed || outcome != "Executed") {
                executedOutcomes[taskPath] = outcome
            }
            completedTasks.add(taskPath)
            if (failed) {
                anyFailed.set(true)
            }
            condition.signalAll()
        }
    }

    override fun onFinish(event: FinishEvent) {
        if (event !is TaskFinishEvent) return
        val taskPath = event.descriptor.taskPath
        val entry = RewindTaskOrderService.formatTaskOrderEntry(
            taskPath,
            event.result.javaClass.simpleName
        )
        val outcome = entry.substringAfter('\t', "Unknown")
        val failed = event.result is TaskFailureResult
        if (failed && seedLoggedOnFailure.compareAndSet(false, true)) {
            if (parameters.logSeedOnFailure.getOrElse(false)) {
                val seedVal = activeSpec().seed
                Logging.getLogger(RewindIsolatedOrderGateService::class.java).lifecycle(
                    "[rewind] Task order seed: $seedVal (reproduce with -Prewind.taskOrderSeed=$seedVal)"
                )
            }
        }
        markCompleted(taskPath, outcome, failed)
    }

    /**
     * Returns a snapshot of executed task paths in first-observed execution order.
     */
    fun recordedOrder(): List<String> = lock.withLock {
        executedOrder.toList()
    }

    override fun close() {
        if (!closed.compareAndSet(false, true)) {
            return
        }
        lock.withLock {
            condition.signalAll()
        }

        val out = parameters.outputFile.orNull?.asFile ?: return
        out.parentFile?.mkdirs()
        val spec = activeSpec()
        val lines = ArrayList<String>()
        lines.add("# rewind task order seed=${spec.seed}")
        val swapVal = parameters.swapTaskPair.orNull?.trim()?.takeIf { it.isNotEmpty() }
            ?: spec.swapTaskPair?.let { "${it.first},${it.second}" }
        if (swapVal != null) {
            lines.add("# rewind swapTaskPair=$swapVal")
        }
        val forceVal = parameters.forceTaskOrder.orNull?.trim()?.takeIf { it.isNotEmpty() }
            ?: spec.orderedTasks.takeIf { it.isNotEmpty() }?.joinToString(",")
        if (forceVal != null) {
            lines.add("# rewind forceTaskOrder=$forceVal")
        }
        lock.withLock {
            for (taskPath in executedOrder) {
                val outcome = executedOutcomes[taskPath] ?: "Executed"
                lines.add("$taskPath\t$outcome")
            }
        }
        out.writeText(lines.joinToString("\n", postfix = "\n"))
    }

    companion object {
        const val SERVICE_NAME = "rewindIsolatedOrderGate"
        const val DEFAULT_TIMEOUT_MS = 30_000L
        private const val IDLE_FRONTIER_GRACE_NS = 150_000_000L

        private const val MAGIC_R = 0x52.toByte()
        private const val MAGIC_W = 0x57.toByte()
        private const val MAGIC_T = 0x54.toByte()
        private const val MAGIC_O = 0x4F.toByte()
        private const val FORMAT_VERSION: Short = 1
        private const val MAX_TASKS = 1_000_000
        private const val FNV1A_OFFSET_BASIS = -0x340d631b7bdddcdbL
        private const val FNV1A_PRIME = 0x100000001b3L

        /**
         * Atomically writes [spec] in the `"RWTO"` binary control format.
         */
        fun writeControlFileBinary(file: File, spec: ActiveTaskOrderSpec) {
            val parent = file.parentFile
            if (parent != null) {
                parent.mkdirs()
            }
            val tmp = File.createTempFile(".active-task-order-", ".tmp", parent)
            try {
                DataOutputStream(BufferedOutputStream(FileOutputStream(tmp))).use { out ->
                    out.writeByte(MAGIC_R.toInt())
                    out.writeByte(MAGIC_W.toInt())
                    out.writeByte(MAGIC_T.toInt())
                    out.writeByte(MAGIC_O.toInt())
                    out.writeShort(FORMAT_VERSION.toInt())
                    out.writeShort(spec.flags)
                    out.writeLong(spec.seed)
                    out.writeInt(spec.orderedTasks.size)
                    for (taskPath in spec.orderedTasks) {
                        val bytes = taskPath.toByteArray(Charsets.UTF_8)
                        out.writeInt(bytes.size)
                        out.write(bytes)
                    }
                    val pair = spec.swapTaskPair
                    if (pair != null) {
                        out.writeInt(2)
                        for (item in listOf(pair.first, pair.second)) {
                            val bytes = item.toByteArray(Charsets.UTF_8)
                            out.writeInt(bytes.size)
                            out.write(bytes)
                        }
                    } else {
                        out.writeInt(0)
                    }
                    out.flush()
                }
                try {
                    Files.move(
                        tmp.toPath(),
                        file.toPath(),
                        StandardCopyOption.REPLACE_EXISTING,
                        StandardCopyOption.ATOMIC_MOVE
                    )
                } catch (_: AtomicMoveNotSupportedException) {
                    Files.move(
                        tmp.toPath(),
                        file.toPath(),
                        StandardCopyOption.REPLACE_EXISTING
                    )
                }
            } finally {
                if (tmp.exists()) {
                    tmp.delete()
                }
            }
        }

        /**
         * Reads an [ActiveTaskOrderSpec] from binary `"RWTO"` or text fallback format.
         * Returns `null` when missing, empty, or corrupt.
         */
        fun readControlFile(file: File): ActiveTaskOrderSpec? {
            if (!file.isFile || file.length() == 0L) {
                return null
            }
            val bytes = runCatching { file.readBytes() }.getOrNull() ?: return null
            if (bytes.isEmpty()) {
                return null
            }
            if (bytes.size >= 4 &&
                bytes[0] == MAGIC_R &&
                bytes[1] == MAGIC_W &&
                bytes[2] == MAGIC_T &&
                bytes[3] == MAGIC_O
            ) {
                return decodeBinaryControl(bytes)
            }
            return decodeTextControl(String(bytes, Charsets.UTF_8))
        }

        private fun decodeBinaryControl(bytes: ByteArray): ActiveTaskOrderSpec? = runCatching {
            DataInputStream(ByteArrayInputStream(bytes)).use { input ->
                if (input.readByte() != MAGIC_R ||
                    input.readByte() != MAGIC_W ||
                    input.readByte() != MAGIC_T ||
                    input.readByte() != MAGIC_O
                ) {
                    return null
                }
                val version = input.readShort()
                if (version != FORMAT_VERSION) {
                    return null
                }
                val flags = input.readShort().toInt() and 0xFFFF
                val seed = input.readLong()
                val taskCount = input.readInt()
                if (taskCount < 0 || taskCount > MAX_TASKS) {
                    return null
                }
                val tasks = ArrayList<String>(taskCount)
                for (i in 0 until taskCount) {
                    val len = input.readInt()
                    if (len < 0 || len > bytes.size) {
                        return null
                    }
                    val buf = ByteArray(len)
                    input.readFully(buf)
                    tasks.add(String(buf, Charsets.UTF_8))
                }
                val swapCount = input.readInt()
                val swapPair = when (swapCount) {
                    0 -> null
                    2 -> {
                        val pairItems = ArrayList<String>(2)
                        for (i in 0 until 2) {
                            val len = input.readInt()
                            if (len < 0 || len > bytes.size) {
                                return null
                            }
                            val buf = ByteArray(len)
                            input.readFully(buf)
                            pairItems.add(String(buf, Charsets.UTF_8))
                        }
                        pairItems[0] to pairItems[1]
                    }
                    else -> return null
                }
                ActiveTaskOrderSpec(
                    seed = seed,
                    orderedTasks = tasks,
                    swapTaskPair = swapPair,
                    flags = flags
                )
            }
        }.getOrNull()

        private fun decodeTextControl(text: String): ActiveTaskOrderSpec {
            var seed = 0L
            var swapPair: Pair<String, String>? = null
            val orderedTasks = ArrayList<String>()
            for (rawLine in text.lineSequence()) {
                val line = rawLine.trim()
                if (line.isEmpty() || line.startsWith("#")) continue
                when {
                    line.startsWith("seed=") -> {
                        line.removePrefix("seed=").trim().toLongOrNull()?.let { seed = it }
                    }
                    line.startsWith("swap=") -> {
                        swapPair = RewindTaskOrderService.parseSwapTaskPairProp(line.removePrefix("swap="))
                    }
                    else -> orderedTasks.add(line)
                }
            }
            return ActiveTaskOrderSpec(
                seed = seed,
                orderedTasks = orderedTasks,
                swapTaskPair = swapPair
            )
        }

        /**
         * Computes a deterministic 64-bit priority key by mixing [seed] with FNV-1a over the UTF-8
         * bytes of [taskPath] and passing the result through [TaskOrderSplitMix64].
         */
        fun computeSeededPriority(seed: Long, taskPath: String): Long {
            var hash = FNV1A_OFFSET_BASIS xor seed
            for (b in taskPath.toByteArray(Charsets.UTF_8)) {
                hash = (hash xor (b.toLong() and 0xFFL)) * FNV1A_PRIME
            }
            return TaskOrderSplitMix64(hash).nextU64()
        }

        /**
         * Returns the effective task sequence enforced by [spec], deriving a two-element sequence
         * from [ActiveTaskOrderSpec.swapTaskPair] when [ActiveTaskOrderSpec.orderedTasks] is empty.
         */
        fun effectiveOrderedTasks(spec: ActiveTaskOrderSpec): List<String> {
            if (spec.orderedTasks.isNotEmpty()) {
                return spec.orderedTasks
            }
            val pair = spec.swapTaskPair ?: return emptyList()
            return listOf(pair.first, pair.second)
        }

        /**
         * Registers (or retrieves) the build-scoped [RewindIsolatedOrderGateService] without
         * touching cross-project mutable state, keeping Gradle Isolated Projects and
         * Configuration Cache intact.
         */
        fun registerService(
            project: Project,
            seed: Long = 0L,
            controlFile: File? = null,
            outputFile: File? = null,
            gateTimeoutMs: Long = DEFAULT_TIMEOUT_MS,
            forceTaskOrder: String? = null,
            swapTaskPair: String? = null,
            logSeedOnFailure: Boolean = false
        ): Provider<RewindIsolatedOrderGateService> {
            val rootDirFile = if (project.path == ":") {
                project.layout.projectDirectory.asFile
            } else {
                runCatching { project.isolated.rootProject.projectDirectory.asFile }
                    .getOrElse { project.rootDir }
            }
            val resolvedControlFile = controlFile ?: File(rootDirFile, ".rewind/active-task-order.bin")
            val resolvedOutputFile = outputFile ?: File(rootDirFile, "build/reports/rewind/task-order.txt")

            return project.gradle.sharedServices.registerIfAbsent(
                SERVICE_NAME,
                RewindIsolatedOrderGateService::class.java
            ) {
                parameters.controlFile.set(resolvedControlFile)
                parameters.controlFilePath.set(resolvedControlFile.absolutePath)
                parameters.outputFile.set(resolvedOutputFile)
                parameters.defaultSeed.set(seed)
                parameters.gateTimeoutMs.set(gateTimeoutMs)
                parameters.logSeedOnFailure.set(logSeedOnFailure)
                if (!forceTaskOrder.isNullOrBlank()) {
                    parameters.forceTaskOrder.set(forceTaskOrder)
                }
                if (!swapTaskPair.isNullOrBlank()) {
                    parameters.swapTaskPair.set(swapTaskPair)
                }
            }
        }

        /**
         * Attaches Isolated-Projects-safe enter/exit barrier actions to tasks in [project] only,
         * capturing only the [serviceProvider] and string `task.path`.
         */
        fun configureProjectIsolated(
            project: Project,
            serviceProvider: Provider<RewindIsolatedOrderGateService>,
            taskFilter: (Task) -> Boolean = { true }
        ) {
            project.tasks.configureEach {
                if (!taskFilter(this)) return@configureEach
                usesService(serviceProvider)
                val taskPath = path
                doFirst(RewindIsolatedOrderGateEnterAction(serviceProvider, taskPath))
                doLast(RewindIsolatedOrderGateExitAction(serviceProvider, taskPath))
            }
        }
    }
}

/**
 * Configuration-Cache-serializable `doFirst` barrier action that waits for active predecessors.
 */
class RewindIsolatedOrderGateEnterAction(
    private val serviceProvider: Provider<RewindIsolatedOrderGateService>,
    private val taskPath: String
) : Action<Task> {
    override fun execute(task: Task) {
        serviceProvider.get().awaitTurn(taskPath)
    }
}

/**
 * Configuration-Cache-serializable `doLast` barrier action that records completion and unblocks successors.
 */
class RewindIsolatedOrderGateExitAction(
    private val serviceProvider: Provider<RewindIsolatedOrderGateService>,
    private val taskPath: String
) : Action<Task> {
    override fun execute(task: Task) {
        serviceProvider.get().markCompleted(taskPath, "Executed", false)
    }
}
