package dev.rewind.gradle

import org.gradle.api.Action
import org.gradle.api.GradleException
import org.gradle.api.Project
import org.gradle.api.Task
import org.gradle.api.file.RegularFileProperty
import org.gradle.api.logging.Logging
import org.gradle.api.provider.ListProperty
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
        val seedConfigured: Property<Boolean>
        val gateTimeoutMs: Property<Long>
        val swapTaskPair: Property<String>
        val forceTaskOrder: Property<String>
        val strictOrdering: Property<Boolean>
        val logSeedOnFailure: Property<Boolean>
        val plannedTaskPaths: ListProperty<String>
        val plannedPredecessorsJson: Property<String>
    }

    private val lock = ReentrantLock()
    private val condition = lock.newCondition()
    private val specLock = Any()

    @Volatile
    private var cachedSpec: ActiveTaskOrderSpec? = null

    private val plannedTasks = HashSet<String>()
    private val plannedPredecessors = HashMap<String, Set<String>>()
    private var plannedLoadedFromParams = false
    private val completedTasks = HashSet<String>()
    private val runningTasks = HashSet<String>()
    private val waitingByRank = TreeMap<Int, String>()
    private val executedOrder = ArrayList<String>()
    private val executedOutcomes = LinkedHashMap<String, String>()
    private val orderViolations = ArrayList<String>()
    private val orderViolationKeys = HashSet<String>()
    private val anyFailed = AtomicBoolean(false)
    private val seedLoggedOnFailure = AtomicBoolean(false)
    private val seedNotEnforcedLogged = AtomicBoolean(false)
    private val closed = AtomicBoolean(false)

    @Volatile
    private var orderEnforced = true

    @Volatile
    private var seedOrderNotEnforcedReason: String? = null

    @Volatile
    private var computedSeededOrder: List<String> = emptyList()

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
        registerPlannedTasks(taskPaths, emptyMap())
    }

    /**
     * Records scheduled task paths and their dependency predecessors so seeded ordering
     * respects task graph edges.
     */
    fun registerPlannedTasks(
        taskPaths: Collection<String>,
        predecessors: Map<String, Set<String>>
    ) {
        lock.withLock {
            plannedLoadedFromParams = true
            plannedTasks.clear()
            plannedTasks.addAll(taskPaths)
            plannedPredecessors.clear()
            for ((k, v) in predecessors) {
                plannedPredecessors[k] = v.toSet()
            }
            seedOrderNotEnforcedReason = null
            computedSeededOrder = emptyList()
            condition.signalAll()
        }
    }

    private fun ensurePlannedLoadedLocked() {
        if (plannedLoadedFromParams) return
        plannedLoadedFromParams = true
        if (plannedTasks.isNotEmpty()) return
        val paramPaths = parameters.plannedTaskPaths.getOrElse(emptyList())
        if (paramPaths.isEmpty()) return
        plannedTasks.addAll(paramPaths)
        val predsJson = parameters.plannedPredecessorsJson.orNull?.takeIf { it.isNotBlank() } ?: return
        runCatching {
            val obj = RewindJson.asObject(RewindJson.parse(predsJson))
            for ((taskPath, rawList) in obj) {
                val preds = RewindJson.asStringList(rawList).toSet()
                if (preds.isNotEmpty()) {
                    plannedPredecessors[taskPath] = preds
                }
            }
        }
    }

    private fun isSeedOnlyRequested(spec: ActiveTaskOrderSpec): Boolean {
        if (spec.orderedTasks.isNotEmpty() || spec.swapTaskPair != null) return false
        val paramConfigured = parameters.seedConfigured.orNull
        if (paramConfigured != null) {
            return paramConfigured || spec.seed != 0L
        }
        return spec.seed != 0L || parameters.logSeedOnFailure.getOrElse(false)
    }

    /**
     * Resolves the effective task order for [spec] against registered planned tasks and dependencies.
     * When only a seed is configured without an explicit order or swap pair, computes a
     * deterministic seeded topological order over registered planned tasks; if none are available,
     * logs and records that seed ordering was not enforced.
     */
    fun effectiveOrderedTasks(spec: ActiveTaskOrderSpec = activeSpec()): List<String> {
        if (spec.orderedTasks.isNotEmpty()) {
            return spec.orderedTasks
        }
        spec.swapTaskPair?.let { return listOf(it.first, it.second) }

        val seedOnly = isSeedOnlyRequested(spec)
        return lock.withLock {
            ensurePlannedLoadedLocked()
            if (!seedOnly) {
                return@withLock emptyList()
            }
            if (plannedTasks.isEmpty()) {
                seedOrderNotEnforcedReason = "no_planned_tasks_registered"
                orderEnforced = false
                computedSeededOrder = emptyList()
                if (seedNotEnforcedLogged.compareAndSet(false, true)) {
                    Logging.getLogger(RewindIsolatedOrderGateService::class.java).warn(
                        "[rewind] Seeded task ordering (seed=${spec.seed}) was NOT enforced: " +
                            "no planned tasks were registered."
                    )
                }
                return@withLock emptyList()
            }
            val cached = computedSeededOrder
            if (cached.isNotEmpty() && seedOrderNotEnforcedReason == null) {
                return@withLock cached
            }
            val seeded = computeSeededOrder(spec.seed, plannedTasks, plannedPredecessors)
            seedOrderNotEnforcedReason = null
            computedSeededOrder = seeded
            seeded
        }
    }

    private fun recordViolationLocked(taskPath: String, reason: String) {
        orderEnforced = false
        if (orderViolationKeys.add(taskPath)) {
            orderViolations.add("$taskPath: $reason")
        }
    }

    /**
     * Records an ordering-enforcement violation detected for [taskPath].
     */
    fun recordEnforcementViolation(taskPath: String, reason: String) {
        lock.withLock {
            recordViolationLocked(taskPath, reason)
        }
    }

    /**
     * Returns `true` when strict explicit ordering (`orderedTasks`/`forceTaskOrder` or `swapTaskPair`,
     * or `-Prewind.strictTaskOrder=true`) is active and an enforcement failure should fail the task.
     */
    fun shouldFailOnOrderViolation(): Boolean {
        val explicitStrict = parameters.strictOrdering.orNull
        if (explicitStrict != null) {
            return explicitStrict
        }
        val spec = activeSpec()
        return spec.orderedTasks.isNotEmpty() || spec.swapTaskPair != null
    }

    fun isOrderEnforced(): Boolean = lock.withLock {
        orderEnforced && seedOrderNotEnforcedReason == null && orderViolations.isEmpty()
    }

    fun recordedViolations(): List<String> = lock.withLock {
        orderViolations.toList()
    }

    fun isSeedOrderNotEnforced(): Boolean = lock.withLock {
        seedOrderNotEnforcedReason != null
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
            return lock.withLock {
                ensurePlannedLoadedLocked()
                if (isSeedOnlyRequested(spec) && (plannedTasks.isEmpty() || seedOrderNotEnforcedReason != null)) {
                    val reason = seedOrderNotEnforcedReason ?: "no_planned_tasks_registered"
                    recordViolationLocked(
                        taskPath,
                        "seeded task order (seed=${spec.seed}) could not be enforced: $reason"
                    )
                    false
                } else {
                    true
                }
            }
        }

        val timeoutMs = parameters.gateTimeoutMs.getOrElse(DEFAULT_TIMEOUT_MS).coerceAtLeast(0L)
        val deadlineNs = System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(timeoutMs)

        lock.withLock {
            ensurePlannedLoadedLocked()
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
                        val msg = "timeout after ${timeoutMs}ms waiting for predecessors $pending"
                        Logging.getLogger(RewindIsolatedOrderGateService::class.java).warn(
                            "[rewind] Isolated order gate timed out after ${timeoutMs}ms waiting for $taskPath predecessors: $pending"
                        )
                        recordViolationLocked(taskPath, msg)
                        return false
                    }
                    waitingByRank[idx] = taskPath
                    val hasPlan = plannedTasks.isNotEmpty()
                    try {
                        if (!hasPlan && runningTasks.isEmpty() && waitingByRank.isNotEmpty()) {
                            val graceNs = minOf(remainingNs, IDLE_FRONTIER_GRACE_NS)
                            condition.awaitNanos(graceNs)
                            val missingAfterGrace = pendingPredecessors()
                            if (!anyFailed.get() &&
                                !closed.get() &&
                                plannedTasks.isEmpty() &&
                                runningTasks.isEmpty() &&
                                waitingByRank.isNotEmpty() &&
                                waitingByRank.firstKey() == idx &&
                                missingAfterGrace.isNotEmpty()
                            ) {
                                Logging.getLogger(RewindIsolatedOrderGateService::class.java).warn(
                                    "[rewind] Isolated order gate idle-frontier released $taskPath before predecessors completed: $missingAfterGrace"
                                )
                                recordViolationLocked(
                                    taskPath,
                                    "idle_frontier_release waiting for predecessors $missingAfterGrace"
                                )
                                return false
                            }
                        } else {
                            condition.awaitNanos(remainingNs)
                        }
                    } catch (_: InterruptedException) {
                        Thread.currentThread().interrupt()
                        recordViolationLocked(
                            taskPath,
                            "interrupted waiting for predecessors ${pendingPredecessors()}"
                        )
                        return false
                    }
                }
                val pending = pendingPredecessors()
                val ok = pending.isEmpty() && !anyFailed.get()
                if (!ok) {
                    val reason = if (anyFailed.get()) {
                        "aborted_due_to_failed_predecessor (pending=$pending)"
                    } else {
                        "service_closed waiting for predecessors $pending"
                    }
                    recordViolationLocked(taskPath, reason)
                }
                return ok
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
                val spec = activeSpec()
                val seedVal = spec.seed
                effectiveOrderedTasks(spec)
                if (isSeedOrderNotEnforced()) {
                    Logging.getLogger(RewindIsolatedOrderGateService::class.java).lifecycle(
                        "[rewind] Task order seed: $seedVal (seed ordering was NOT enforced: no planned tasks available)"
                    )
                } else {
                    Logging.getLogger(RewindIsolatedOrderGateService::class.java).lifecycle(
                        "[rewind] Task order seed: $seedVal (reproduce with -Prewind.taskOrderSeed=$seedVal)"
                    )
                }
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
        val spec = activeSpec()
        effectiveOrderedTasks(spec)
        if (!closed.compareAndSet(false, true)) {
            return
        }
        lock.withLock {
            condition.signalAll()
        }

        val out = parameters.outputFile.orNull?.asFile ?: return
        out.parentFile?.mkdirs()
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
        val (enforced, notEnforcedReason, seededOrder, violations, executedSnapshot, outcomesSnapshot) = lock.withLock {
            Tuple6(
                orderEnforced && seedOrderNotEnforcedReason == null && orderViolations.isEmpty(),
                seedOrderNotEnforcedReason,
                computedSeededOrder.toList(),
                orderViolations.toList(),
                executedOrder.toList(),
                HashMap(executedOutcomes)
            )
        }
        if (seededOrder.isNotEmpty()) {
            lines.add("# rewind seededTaskOrder=${seededOrder.joinToString(",")}")
        }
        if (notEnforcedReason != null) {
            lines.add("# rewind seedOrderNotEnforced=$notEnforcedReason")
        }
        lines.add("# rewind taskOrderEnforced=$enforced")
        if (violations.isNotEmpty()) {
            lines.add("# rewind orderViolations=${violations.size}")
            for (v in violations) {
                lines.add("# rewind orderViolation=$v")
            }
        }
        for (taskPath in executedSnapshot) {
            val outcome = outcomesSnapshot[taskPath] ?: "Executed"
            lines.add("$taskPath\t$outcome")
        }
        out.writeText(lines.joinToString("\n", postfix = "\n"))
    }

    private data class Tuple6<A, B, C, D, E, F>(
        val first: A,
        val second: B,
        val third: C,
        val fourth: D,
        val fifth: E,
        val sixth: F
    )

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
         * Computes a deterministic dependency-respecting topological order over [plannedTasks]
         * using [computeSeededPriority] as the tie-breaking priority key.
         */
        fun computeSeededOrder(
            seed: Long,
            plannedTasks: Collection<String>,
            predecessors: Map<String, Set<String>> = emptyMap()
        ): List<String> {
            val tasks = plannedTasks.distinct().sorted()
            if (tasks.isEmpty()) return emptyList()
            val taskSet = tasks.toHashSet()
            val priorities = HashMap<String, Long>(tasks.size)
            for (t in tasks) {
                priorities[t] = computeSeededPriority(seed, t)
            }
            val inDegree = HashMap<String, Int>(tasks.size)
            val dependents = HashMap<String, MutableList<String>>(tasks.size)
            val effectivePreds = HashMap<String, MutableSet<String>>(tasks.size)
            for (t in tasks) {
                dependents[t] = ArrayList()
                effectivePreds[t] = LinkedHashSet()
            }
            for (t in tasks) {
                for (pred in predecessors[t].orEmpty()) {
                    if (pred != t && pred in taskSet && effectivePreds.getValue(t).add(pred)) {
                        dependents.getValue(pred).add(t)
                    }
                }
            }
            for (t in tasks) {
                inDegree[t] = effectivePreds.getValue(t).size
            }
            val comparator = Comparator<String> { a, b ->
                val cmp = java.lang.Long.compareUnsigned(priorities.getValue(a), priorities.getValue(b))
                if (cmp != 0) cmp else a.compareTo(b)
            }
            val ready = java.util.PriorityQueue(comparator)
            for (t in tasks) {
                if (inDegree.getValue(t) == 0) {
                    ready.add(t)
                }
            }
            val ordered = ArrayList<String>(tasks.size)
            while (ready.isNotEmpty()) {
                val cur = ready.poll()
                ordered.add(cur)
                for (dep in dependents.getValue(cur)) {
                    val next = inDegree.getValue(dep) - 1
                    inDegree[dep] = next
                    if (next == 0) {
                        ready.add(dep)
                    }
                }
            }
            if (ordered.size < tasks.size) {
                val seen = ordered.toHashSet()
                tasks.filter { it !in seen }.sortedWith(comparator).forEach { ordered.add(it) }
            }
            return ordered
        }

        /**
         * Returns the effective task sequence enforced by [spec], deriving a two-element sequence
         * from [ActiveTaskOrderSpec.swapTaskPair] when [ActiveTaskOrderSpec.orderedTasks] is empty,
         * or a deterministic dependency-respecting seeded order over [plannedTasks] when only a seed
         * is configured.
         */
        fun effectiveOrderedTasks(
            spec: ActiveTaskOrderSpec,
            plannedTasks: Collection<String> = emptyList(),
            predecessors: Map<String, Set<String>> = emptyMap()
        ): List<String> {
            if (spec.orderedTasks.isNotEmpty()) {
                return spec.orderedTasks
            }
            val pair = spec.swapTaskPair
            if (pair != null) {
                return listOf(pair.first, pair.second)
            }
            return computeSeededOrder(spec.seed, plannedTasks, predecessors)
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
            logSeedOnFailure: Boolean = false,
            seedConfigured: Boolean = (seed != 0L),
            strictOrdering: Boolean? = null,
            plannedTaskPaths: Provider<List<String>>? = null,
            plannedPredecessorsJson: Provider<String>? = null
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
                parameters.seedConfigured.set(seedConfigured)
                parameters.gateTimeoutMs.set(gateTimeoutMs)
                parameters.logSeedOnFailure.set(logSeedOnFailure)
                if (strictOrdering != null) {
                    parameters.strictOrdering.set(strictOrdering)
                }
                if (!forceTaskOrder.isNullOrBlank()) {
                    parameters.forceTaskOrder.set(forceTaskOrder)
                }
                if (!swapTaskPair.isNullOrBlank()) {
                    parameters.swapTaskPair.set(swapTaskPair)
                }
                if (plannedTaskPaths != null) {
                    parameters.plannedTaskPaths.set(plannedTaskPaths)
                }
                if (plannedPredecessorsJson != null) {
                    parameters.plannedPredecessorsJson.set(plannedPredecessorsJson)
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
        val service = serviceProvider.get()
        val enforced = service.awaitTurn(taskPath)
        if (!enforced) {
            service.recordEnforcementViolation(
                taskPath,
                "awaitTurn returned false for $taskPath"
            )
            if (service.shouldFailOnOrderViolation()) {
                val detail = if (service.isSeedOrderNotEnforced()) {
                    "no planned-task execution list is available to enforce seeded task order."
                } else {
                    "required predecessors did not complete cleanly."
                }
                throw GradleException(
                    "[rewind] Strict task ordering could not be enforced before $taskPath: $detail"
                )
            }
        }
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
