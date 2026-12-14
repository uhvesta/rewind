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
import org.gradle.build.event.BuildEventsListenerRegistry
import org.gradle.tooling.events.FinishEvent
import org.gradle.tooling.events.OperationCompletionListener
import org.gradle.tooling.events.task.TaskFailureResult
import org.gradle.tooling.events.task.TaskFinishEvent
import org.gradle.tooling.events.task.TaskSuccessResult
import java.io.BufferedOutputStream
import java.io.ByteArrayInputStream
import java.io.DataInputStream
import java.io.DataOutputStream
import java.io.File
import java.io.FileOutputStream
import java.nio.ByteBuffer
import java.nio.charset.CodingErrorAction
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
        val controlFileExplicit: Property<Boolean>
        val taskOrderControlRequested: Property<Boolean>
        val outputFile: RegularFileProperty
        val defaultSeed: Property<Long>
        val autoSeed: Property<Boolean>
        val seedConfigured: Property<Boolean>
        val gateTimeoutMs: Property<Long>
        val swapTaskPair: Property<String>
        val forceTaskOrder: Property<String>
        val strictOrdering: Property<Boolean>
        val strictCleanStaleOutputs: Property<Boolean>
        val cleanedStaleOutputsToken: Property<String>
        val cleanStaleOutputsExpected: Property<Boolean>
        val cleanStaleOutputsUnperformedReason: Property<String>
        val logSeedOnFailure: Property<Boolean>
        val plannedTaskPaths: ListProperty<String>
        val plannedPredecessorsJson: Property<String>
    }

    internal data class GateTurnOutcome(
        val enforced: Boolean,
        val orderFailure: String? = null,
        val cleanFailure: String? = null
    ) {
        val hasOrderFailure: Boolean get() = orderFailure != null
        val hasCleanFailure: Boolean get() = cleanFailure != null
    }

    private val lock = ReentrantLock()
    private val condition = lock.newCondition()
    private val specLock = Any()

    @Volatile
    private var cachedSpec: ActiveTaskOrderSpec? = null

    @Volatile
    private var specFromControlFile: Boolean = false

    @Volatile
    private var controlHasExplicitSeed: Boolean = false

    @Volatile
    private var sawUpToDateOrFromCache: Boolean = false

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
    private val strictOrderFailureThrown = AtomicBoolean(false)
    private val closed = AtomicBoolean(false)

    @Volatile
    private var orderEnforced = true

    @Volatile
    private var seedOrderNotEnforcedReason: String? = null

    @Volatile
    private var computedSeededOrder: List<String> = emptyList()

    @Volatile
    private var resolvedExplicitOrder: List<String> = emptyList()

    @Volatile
    private var orderResolutionError: String? = null

    @Volatile
    private var controlFileError: String? = null

    @Volatile
    private var unresolvedOrderTokens: List<String> = emptyList()

    @Volatile
    private var rejectedOrderConstraints: List<String> = emptyList()

    private val autoGeneratedSeed: Long by lazy { RewindTaskSupport.nextRandom63BitSeed() }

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
            controlFileError = null
            controlHasExplicitSeed = false
            rejectedOrderConstraints = emptyList()
            val loaded = loadSpecFromParams()
            cachedSpec = loaded
            return loaded
        }
    }

    private fun loadSpecFromParams(): ActiveTaskOrderSpec {
        val explicitControlRequested = parameters.controlFileExplicit.orNull ?: parameters.controlFile.isPresent
        val taskOrderControlRequested = parameters.taskOrderControlRequested.getOrElse(false)
        val configuredFile = parameters.controlFile.orNull?.asFile
            ?: parameters.controlFilePath.orNull?.trim()?.takeIf { it.isNotEmpty() }?.let(::File)

        val targetFile: File? = when {
            configuredFile == null -> null
            explicitControlRequested -> configuredFile
            configuredFile.exists() -> configuredFile
            taskOrderControlRequested -> {
                val parent = configuredFile.parentFile
                listOfNotNull(
                    configuredFile,
                    parent?.let { File(it, "active-task-order.json") },
                    parent?.let { File(it, "active-task-order.txt") }
                ).firstOrNull { it.exists() } ?: configuredFile
            }
            else -> null
        }

        if (targetFile != null) {
            val outcome = readControlFileOutcome(targetFile)
            if (outcome.spec != null) {
                controlFileError = null
                specFromControlFile = true
                controlHasExplicitSeed = outcome.hasExplicitSeed
                return outcome.spec
            }
            if (explicitControlRequested || taskOrderControlRequested || targetFile.exists()) {
                controlFileError = outcome.error ?: "invalid_control_file:${targetFile.absolutePath}"
            }
        } else if (explicitControlRequested || taskOrderControlRequested) {
            val hasFallback = !parameters.forceTaskOrder.orNull.isNullOrBlank() ||
                !parameters.swapTaskPair.orNull.isNullOrBlank() ||
                parameters.defaultSeed.isPresent ||
                parameters.autoSeed.getOrElse(false)
            if (explicitControlRequested || !hasFallback) {
                controlFileError = "missing_control_file"
            }
        }

        specFromControlFile = false
        controlHasExplicitSeed = false
        val ordered = RewindTaskOrderService.parseTaskListProp(parameters.forceTaskOrder.orNull)
        val swap = RewindTaskOrderService.parseSwapTaskPairProp(parameters.swapTaskPair.orNull)
        val defaultSeed = if (
            parameters.autoSeed.getOrElse(false) &&
            !parameters.defaultSeed.isPresent &&
            ordered.isEmpty() &&
            swap == null
        ) {
            autoGeneratedSeed
        } else {
            parameters.defaultSeed.getOrElse(0L)
        }
        return ActiveTaskOrderSpec(
            seed = defaultSeed,
            orderedTasks = ordered,
            swapTaskPair = swap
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
            resolvedExplicitOrder = emptyList()
            orderResolutionError = null
            unresolvedOrderTokens = emptyList()
            rejectedOrderConstraints = emptyList()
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
                plannedPredecessors[taskPath] = preds
            }
        }
    }

    private fun isSeedOnlyRequested(spec: ActiveTaskOrderSpec): Boolean {
        if (spec.orderedTasks.isNotEmpty() || spec.swapTaskPair != null) return false
        if (specFromControlFile && controlHasExplicitSeed) return true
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
        val isFromControl = synchronized(specLock) {
            specFromControlFile && spec == cachedSpec
        }
        val rawSwapProp = if (isFromControl) null else parameters.swapTaskPair.orNull
        val hasRawMalformedSwap = !isFromControl &&
            !rawSwapProp.isNullOrBlank() &&
            spec.swapTaskPair == null &&
            spec.orderedTasks.isEmpty()

        val seedOnly = if (hasRawMalformedSwap) false else isSeedOnlyRequested(spec)
        return lock.withLock {
            ensurePlannedLoadedLocked()
            val cfErr = controlFileError
            if (cfErr != null) {
                orderResolutionError = cfErr
                unresolvedOrderTokens = emptyList()
                rejectedOrderConstraints = emptyList()
                resolvedExplicitOrder = emptyList()
                recordViolationLocked("controlFile", cfErr)
                return@withLock emptyList()
            }
            if (spec.orderedTasks.isNotEmpty() || spec.swapTaskPair != null || hasRawMalformedSwap) {
                val resolution = RewindTaskOrderService.resolveConfiguredOrder(
                    orderedTokens = spec.orderedTasks,
                    swapPair = spec.swapTaskPair,
                    plannedTasks = plannedTasks,
                    fromControlFile = isFromControl,
                    rawSwapPair = rawSwapProp
                )
                if (resolution.unresolvedTokens.isNotEmpty()) {
                    val err = resolution.reason ?: "unresolved_order_tokens"
                    orderResolutionError = err
                    unresolvedOrderTokens = resolution.unresolvedTokens
                    rejectedOrderConstraints = emptyList()
                    resolvedExplicitOrder = emptyList()
                    recordViolationLocked(
                        "orderResolution",
                        "$err: ${resolution.unresolvedTokens.joinToString(", ")}"
                    )
                    return@withLock emptyList()
                }
                orderResolutionError = null
                unresolvedOrderTokens = emptyList()
                if (plannedTasks.isNotEmpty()) {
                    val baseOrder = computeSeededOrder(spec.seed, plannedTasks, plannedPredecessors)
                    val reordered = if (spec.orderedTasks.isEmpty() &&
                        spec.swapTaskPair != null &&
                        resolution.resolvedOrder.size == 2
                    ) {
                        RewindTaskOrderService.reorderWithSwapTaskPairDetailed(
                            baseOrder = baseOrder,
                            firstTask = resolution.resolvedOrder[0],
                            secondTask = resolution.resolvedOrder[1],
                            predecessors = plannedPredecessors
                        )
                    } else {
                        RewindTaskOrderService.reorderWithForceTaskOrderDetailed(
                            baseOrder = baseOrder,
                            forcedOrder = resolution.resolvedOrder,
                            predecessors = plannedPredecessors
                        )
                    }
                    if (reordered.rejectedConstraints.isNotEmpty()) {
                        val formatted = reordered.rejectedConstraints.map { it.format() }
                        rejectedOrderConstraints = formatted
                        for (c in formatted) {
                            recordViolationLocked(
                                "forcedOrderConstraint:$c",
                                "rejected forced-order constraint contradicting hard task dependency: $c"
                            )
                        }
                        val fullRejectedOrder = reordered.orderedPaths.distinct()
                        resolvedExplicitOrder = fullRejectedOrder
                        return@withLock fullRejectedOrder
                    }
                    rejectedOrderConstraints = emptyList()
                    val fullOrder = reordered.orderedPaths.distinct()
                    resolvedExplicitOrder = fullOrder
                    return@withLock fullOrder
                }
                rejectedOrderConstraints = emptyList()
                val explicitOnly = resolution.resolvedOrder.distinct()
                resolvedExplicitOrder = explicitOnly
                return@withLock explicitOnly
            }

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
        val explicitOrControlRequested =
            (parameters.controlFileExplicit.orNull ?: parameters.controlFile.isPresent) ||
                parameters.taskOrderControlRequested.getOrElse(false)
        if (controlFileError != null && explicitOrControlRequested) {
            return true
        }
        return spec.orderedTasks.isNotEmpty() ||
            spec.swapTaskPair != null ||
            !parameters.swapTaskPair.orNull.isNullOrBlank() ||
            !parameters.forceTaskOrder.orNull.isNullOrBlank()
    }

    fun shouldFailOnCleanViolation(): Boolean = parameters.strictCleanStaleOutputs.getOrElse(false)

    fun isOrderEnforced(): Boolean = lock.withLock {
        orderEnforced &&
            seedOrderNotEnforcedReason == null &&
            orderResolutionError == null &&
            controlFileError == null &&
            orderViolations.isEmpty() &&
            rejectedOrderConstraints.isEmpty()
    }

    fun recordedViolations(): List<String> = lock.withLock {
        orderViolations.toList()
    }

    fun isSeedOrderNotEnforced(): Boolean = lock.withLock {
        seedOrderNotEnforcedReason != null
    }

    fun orderResolutionFailure(): String? = lock.withLock {
        controlFileError ?: orderResolutionError
    }

    fun rejectedOrderFailure(): List<String> = lock.withLock {
        rejectedOrderConstraints
    }

    fun cleanUnperformedFailure(): String? {
        val token = parameters.cleanedStaleOutputsToken.orNull?.trim()?.takeIf { it.isNotEmpty() } ?: return null
        return RewindStaleOutputCleaner.peekUnperformedReason(token)
    }

    fun cleanIncompleteFailure(): String? {
        val token = parameters.cleanedStaleOutputsToken.orNull?.trim()?.takeIf { it.isNotEmpty() } ?: return null
        return RewindStaleOutputCleaner.peekIncompleteReason(token)
    }

    /**
     * Pre-execution validation invoked by [RewindValidateTaskOrderTask] strictly before any
     * participating task's `doFirst` (including late-registered `doFirst` actions) can run.
     */
    fun validatePreExecution() {
        val spec = activeSpec()
        effectiveOrderedTasks(spec)
        if (!shouldFailOnOrderViolation()) return
        val resolutionErr = orderResolutionFailure()
        val rejected = rejectedOrderFailure()
        val detail = when {
            resolutionErr != null -> "$resolutionErr (${recordedViolations().joinToString("; ")})"
            rejected.isNotEmpty() ->
                "rejected forced-order constraint(s): ${rejected.joinToString("; ")}"
            isSeedOrderNotEnforced() ->
                "no planned-task execution list is available to enforce seeded task order."
            else -> null
        }
        if (detail != null) {
            strictOrderFailureThrown.set(true)
            throw GradleException(
                "[rewind] Strict task ordering could not be enforced: $detail"
            )
        }
    }

    internal fun markStrictOrderFailureThrown() {
        strictOrderFailureThrown.set(true)
    }

    /**
     * Blocks until all planned predecessors of [taskPath] in the active order have completed,
     * a task failure occurs, the service closes, or [Params.gateTimeoutMs] elapses.
     *
     * Returns `true` if all required predecessors completed cleanly before proceeding, or `false`
     * if unblocked early due to failure, service closure, interrupt, or timeout.
     */
    fun awaitTurn(taskPath: String): Boolean = awaitTurnDetailed(taskPath).enforced

    internal fun awaitTurnDetailed(taskPath: String): GateTurnOutcome {
        val spec = activeSpec()
        val ordered = effectiveOrderedTasks(spec)
        val idx = ordered.indexOf(taskPath)
        val cleanUnperformed = cleanUnperformedFailure()
        val cleanIncomplete = cleanIncompleteFailure()
        val cleanFailure: String? = when {
            cleanUnperformed != null -> {
                lock.withLock {
                    recordViolationLocked("$taskPath:cleanStaleOutputs", "cleanStaleOutputs unperformed: $cleanUnperformed")
                }
                "cleanStaleOutputs unperformed: $cleanUnperformed"
            }
            cleanIncomplete != null -> {
                lock.withLock {
                    recordViolationLocked("$taskPath:cleanStaleOutputs", "cleanStaleOutputs incomplete: $cleanIncomplete")
                }
                "cleanStaleOutputs incomplete: $cleanIncomplete"
            }
            else -> null
        }
        if (cleanFailure != null && shouldFailOnCleanViolation()) {
            return GateTurnOutcome(enforced = false, cleanFailure = cleanFailure)
        }
        val currentResolutionError = controlFileError ?: orderResolutionError
        if (currentResolutionError != null) {
            val detail = if (unresolvedOrderTokens.isNotEmpty()) {
                "$currentResolutionError: ${unresolvedOrderTokens.joinToString(", ")}"
            } else {
                currentResolutionError
            }
            lock.withLock {
                recordViolationLocked(taskPath, detail)
            }
            return GateTurnOutcome(enforced = false, orderFailure = detail, cleanFailure = cleanFailure)
        }
        if (rejectedOrderConstraints.isNotEmpty() && shouldFailOnOrderViolation()) {
            val detail = "rejected forced-order constraint(s): ${rejectedOrderConstraints.joinToString("; ")}"
            return GateTurnOutcome(enforced = false, orderFailure = detail, cleanFailure = cleanFailure)
        }
        if (idx < 0) {
            return lock.withLock {
                ensurePlannedLoadedLocked()
                if (isSeedOnlyRequested(spec) && (plannedTasks.isEmpty() || seedOrderNotEnforcedReason != null)) {
                    val reason = seedOrderNotEnforcedReason ?: "no_planned_tasks_registered"
                    val detail = "seeded task order (seed=${spec.seed}) could not be enforced: $reason"
                    recordViolationLocked(taskPath, detail)
                    GateTurnOutcome(enforced = false, orderFailure = detail, cleanFailure = cleanFailure)
                } else {
                    GateTurnOutcome(enforced = cleanFailure == null, cleanFailure = cleanFailure)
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

            var idleDeadlineNs = 0L
            var idleObservedCompletions = -1
            try {
                while (!anyFailed.get() && !closed.get()) {
                    val pending = pendingPredecessors()
                    if (pending.isEmpty()) {
                        return GateTurnOutcome(enforced = cleanFailure == null, cleanFailure = cleanFailure)
                    }
                    val remainingNs = deadlineNs - System.nanoTime()
                    if (remainingNs <= 0L) {
                        val msg = "timeout after ${timeoutMs}ms waiting for predecessors $pending"
                        Logging.getLogger(RewindIsolatedOrderGateService::class.java).warn(
                            "[rewind] Isolated order gate timed out after ${timeoutMs}ms waiting for $taskPath predecessors: $pending"
                        )
                        recordViolationLocked(taskPath, msg)
                        return GateTurnOutcome(enforced = false, orderFailure = msg, cleanFailure = cleanFailure)
                    }
                    waitingByRank[idx] = taskPath
                    val hasPlan = plannedTasks.isNotEmpty()
                    try {
                        if (!hasPlan && runningTasks.isEmpty() && waitingByRank.isNotEmpty() && waitingByRank.firstKey() == idx) {
                            val graceNs = minOf(remainingNs, IDLE_FRONTIER_GRACE_NS)
                            val nowNs = System.nanoTime()
                            if (idleDeadlineNs == 0L || completedTasks.size != idleObservedCompletions) {
                                idleObservedCompletions = completedTasks.size
                                idleDeadlineNs = nowNs + graceNs
                            }
                            val waitNs = minOf(remainingNs, (idleDeadlineNs - nowNs).coerceAtLeast(1L))
                            condition.awaitNanos(waitNs)
                            val missingAfterGrace = pendingPredecessors()
                            if (!anyFailed.get() &&
                                !closed.get() &&
                                plannedTasks.isEmpty() &&
                                runningTasks.isEmpty() &&
                                waitingByRank.isNotEmpty() &&
                                waitingByRank.firstKey() == idx &&
                                completedTasks.size == idleObservedCompletions &&
                                System.nanoTime() >= idleDeadlineNs &&
                                missingAfterGrace.isNotEmpty()
                            ) {
                                Logging.getLogger(RewindIsolatedOrderGateService::class.java).warn(
                                    "[rewind] Isolated order gate idle-frontier released $taskPath before predecessors completed: $missingAfterGrace"
                                )
                                val msg = "idle_frontier_release waiting for predecessors $missingAfterGrace"
                                recordViolationLocked(taskPath, msg)
                                return GateTurnOutcome(enforced = false, orderFailure = msg, cleanFailure = cleanFailure)
                            }
                        } else {
                            idleDeadlineNs = 0L
                            condition.awaitNanos(remainingNs)
                        }
                    } catch (_: InterruptedException) {
                        Thread.currentThread().interrupt()
                        val msg = "interrupted waiting for predecessors ${pendingPredecessors()}"
                        recordViolationLocked(taskPath, msg)
                        return GateTurnOutcome(enforced = false, orderFailure = msg, cleanFailure = cleanFailure)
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
                    return GateTurnOutcome(enforced = false, orderFailure = reason, cleanFailure = cleanFailure)
                }
                return GateTurnOutcome(enforced = cleanFailure == null, cleanFailure = cleanFailure)
            } finally {
                waitingByRank.remove(idx, taskPath)
                runningTasks.add(taskPath)
            }
        }
    }

    fun markTaskAborted(taskPath: String) {
        lock.withLock {
            runningTasks.remove(taskPath)
            condition.signalAll()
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
        val result = event.result
        if (result is TaskFailureResult) {
            anyFailed.set(true)
        }
        val leafName = taskPath.substringAfterLast(':')
        if (leafName == RewindStaleOutputCleaner.CLEAN_TASK_NAME ||
            leafName == RewindOrderGateValidator.VALIDATE_TASK_NAME
        ) {
            return
        }
        if (result is TaskSuccessResult && (result.isUpToDate || result.isFromCache)) {
            sawUpToDateOrFromCache = true
        }
        val entry = RewindTaskOrderService.formatTaskOrderEntry(
            taskPath,
            result.javaClass.simpleName
        )
        val outcome = entry.substringAfter('\t', "Unknown")
        val failed = result is TaskFailureResult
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

        val out = parameters.outputFile.orNull?.asFile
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
        val cleanToken = parameters.cleanedStaleOutputsToken.orNull?.trim()?.takeIf { it.isNotEmpty() }
        val cleanSkippedNotRerun = cleanToken?.let { RewindStaleOutputCleaner.takeSkippedNotRerun(it) } == true
        val cleanedCount = cleanToken?.let { RewindStaleOutputCleaner.takeCleanedCount(it) }
        val cleanUnperformed = cleanToken?.let { RewindStaleOutputCleaner.takeUnperformedReason(it) }
        val cleanIncomplete = cleanToken?.let { RewindStaleOutputCleaner.takeIncompleteReason(it) }
        val cleanExpected = parameters.cleanStaleOutputsExpected.getOrElse(false)
        val effectiveCleanUnperformed = when {
            cleanSkippedNotRerun -> null
            cleanUnperformed != null -> cleanUnperformed
            cleanExpected && cleanIncomplete == null && cleanedCount == null -> {
                if (sawUpToDateOrFromCache) {
                    Logging.getLogger(RewindIsolatedOrderGateService::class.java).lifecycle(
                        "[rewind] cleanStaleOutputs: skipped because --rerun-tasks is not set " +
                            "(deleting outputs without it would silently force tasks to re-execute)"
                    )
                    null
                } else {
                    parameters.cleanStaleOutputsUnperformedReason.orNull?.takeIf { it.isNotBlank() }
                        ?: "cleanup_not_executed"
                }
            }
            else -> null
        }

        val (plannedSnapshot, recordedEnforced, notEnforcedReason, seededOrder, explicitOrder, resolutionErr, recordedViolations, executedSnapshot, outcomesSnapshot) = lock.withLock {
            Tuple9(
                plannedTasks.toSet(),
                orderEnforced &&
                    seedOrderNotEnforcedReason == null &&
                    orderResolutionError == null &&
                    controlFileError == null &&
                    orderViolations.isEmpty() &&
                    rejectedOrderConstraints.isEmpty(),
                seedOrderNotEnforcedReason,
                computedSeededOrder.toList(),
                resolvedExplicitOrder.toList(),
                controlFileError ?: orderResolutionError,
                orderViolations.toList(),
                executedOrder.toList(),
                HashMap(executedOutcomes)
            )
        }
        val rejectedSnapshot = rejectedOrderConstraints
        val expectedOrder = explicitOrder.ifEmpty { seededOrder }
        val violations = ArrayList(recordedViolations)
        val orderFailureReasons = ArrayList<String>()
        for (v in recordedViolations) {
            if (!v.contains(":cleanStaleOutputs:") && !v.startsWith("cleanStaleOutputs:")) {
                orderFailureReasons.add(v)
            }
        }
        var enforced = recordedEnforced
        var effectiveNotEnforcedReason = notEnforcedReason
        val isFromControl = synchronized(specLock) {
            specFromControlFile && spec == cachedSpec
        }
        if (!isFromControl && (spec.orderedTasks.isNotEmpty() || spec.swapTaskPair != null)) {
            val requestedTokens = if (spec.orderedTasks.isNotEmpty()) {
                spec.orderedTasks
            } else {
                listOfNotNull(spec.swapTaskPair?.first, spec.swapTaskPair?.second)
            }
            val missingEndpoints = if (plannedSnapshot.isNotEmpty()) {
                RewindTaskOrderService.resolveConfiguredOrder(
                    orderedTokens = spec.orderedTasks,
                    swapPair = spec.swapTaskPair,
                    plannedTasks = plannedSnapshot,
                    fromControlFile = false
                ).unresolvedTokens
            } else {
                val executedSet = executedSnapshot.toHashSet()
                requestedTokens.filter { tok ->
                    RewindTaskOrderService.resolveTaskPath(tok, executedSet) == null
                }
            }
            if (missingEndpoints.isNotEmpty()) {
                enforced = false
                effectiveNotEnforcedReason = effectiveNotEnforcedReason ?: "unresolved_order_tokens"
                val msg = "orderEndpoints: requested task order endpoint(s) not present in scheduled graph: ${missingEndpoints.joinToString(", ")}"
                violations.add(msg)
                orderFailureReasons.add(msg)
            }
        }
        if (effectiveCleanUnperformed != null) {
            enforced = false
            violations.add("cleanStaleOutputs: unperformed ($effectiveCleanUnperformed)")
            lines.add("# rewind cleanedStaleOutputs=unperformed")
            lines.add("# rewind cleanStaleOutputsUnperformed=$effectiveCleanUnperformed")
        } else if (cleanIncomplete != null) {
            enforced = false
            violations.add("cleanStaleOutputs: incomplete ($cleanIncomplete)")
            lines.add("# rewind cleanedStaleOutputs=incomplete")
            lines.add("# rewind cleanStaleOutputsIncomplete=$cleanIncomplete")
        } else if (cleanedCount != null) {
            lines.add("# rewind cleanedStaleOutputs=$cleanedCount")
        }
        if (resolutionErr != null) {
            enforced = false
            orderFailureReasons.add(resolutionErr)
        }
        if (rejectedSnapshot.isNotEmpty()) {
            enforced = false
            orderFailureReasons.add("rejected forced-order constraint(s): ${rejectedSnapshot.joinToString("; ")}")
        }
        if (effectiveNotEnforcedReason != null && orderFailureReasons.isEmpty()) {
            orderFailureReasons.add(effectiveNotEnforcedReason)
        }
        if (plannedSnapshot.isNotEmpty() && expectedOrder.isNotEmpty()) {
            val expectedSet = expectedOrder.toHashSet()
            val missingPlanned = plannedSnapshot.filter { it !in expectedSet }.sorted()
            if (missingPlanned.isNotEmpty()) {
                enforced = false
                val msg = "plannedOrder: missing scheduled orderable task(s): ${missingPlanned.joinToString(", ")}"
                violations.add(msg)
                orderFailureReasons.add(msg)
            }
        }
        if (executedSnapshot.isEmpty()) {
            enforced = false
            val msg = "executedTasks: no tasks executed or recorded to verify order"
            violations.add(msg)
            orderFailureReasons.add(msg)
        } else if (expectedOrder.isNotEmpty()) {
            val mismatches = RewindTaskOrderService.findCompletionOrderViolations(expectedOrder, executedSnapshot)
            if (mismatches.isNotEmpty()) {
                enforced = false
                violations.addAll(mismatches)
                orderFailureReasons.addAll(mismatches)
            }
        }
        val dedupedViolations = violations.distinct()
        if (dedupedViolations.isNotEmpty()) {
            enforced = false
        }
        if (seededOrder.isNotEmpty()) {
            lines.add("# rewind seededTaskOrder=${seededOrder.joinToString(",")}")
        } else if (explicitOrder.isNotEmpty() && resolutionErr == null && (spec.orderedTasks.isNotEmpty() || spec.swapTaskPair != null)) {
            lines.add("# rewind resolvedTaskOrder=${explicitOrder.joinToString(",")}")
        }
        if (effectiveNotEnforcedReason != null) {
            lines.add("# rewind seedOrderNotEnforced=$effectiveNotEnforcedReason")
        } else if (!enforced && resolutionErr != null) {
            lines.add("# rewind seedOrderNotEnforced=$resolutionErr")
        } else if (!enforced && rejectedSnapshot.isNotEmpty()) {
            lines.add("# rewind seedOrderNotEnforced=conflicting_forced_task_order")
        }
        lines.add("# rewind taskOrderEnforced=$enforced")
        if (dedupedViolations.isNotEmpty()) {
            lines.add("# rewind orderViolations=${dedupedViolations.size}")
            for (v in dedupedViolations) {
                lines.add("# rewind orderViolation=$v")
            }
        }
        for (taskPath in executedSnapshot) {
            val outcome = outcomesSnapshot[taskPath] ?: "Executed"
            lines.add("$taskPath\t$outcome")
        }
        if (out != null) {
            out.parentFile?.mkdirs()
            out.writeText(lines.joinToString("\n", postfix = "\n"))
        }
        if (!anyFailed.get() && !strictOrderFailureThrown.get() && shouldFailOnOrderViolation()) {
            val detail = orderFailureReasons.distinct().joinToString("; ").takeIf { it.isNotEmpty() }
            if (detail != null) {
                throw GradleException(
                    "[rewind] Strict task ordering could not be enforced: $detail"
                )
            }
        }
    }

    private data class Tuple9<A, B, C, D, E, F, G, H, I>(
        val first: A,
        val second: B,
        val third: C,
        val fourth: D,
        val fifth: E,
        val sixth: F,
        val seventh: G,
        val eighth: H,
        val ninth: I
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

        internal data class ControlFileOutcome(
            val spec: ActiveTaskOrderSpec?,
            val error: String? = null,
            val hasExplicitSeed: Boolean = false
        )

        /**
         * Reads an [ActiveTaskOrderSpec] from binary `"RWTO0001"`, legacy `"RWTO"`, JSON, or text
         * fallback format. Returns `null` when missing, empty, or corrupt.
         */
        fun readControlFile(file: File): ActiveTaskOrderSpec? = readControlFileOutcome(file).spec

        internal fun readControlFileOutcome(file: File): ControlFileOutcome {
            if (!file.isFile) {
                return ControlFileOutcome(null, "missing_control_file: control file does not exist: ${file.absolutePath}")
            }
            if (file.length() == 0L) {
                return ControlFileOutcome(null, "empty_control_file: control file is empty: ${file.absolutePath}")
            }
            val bytes = runCatching { file.readBytes() }.getOrElse { ex ->
                return ControlFileOutcome(null, "unreadable_control_file: ${ex.message ?: ex.javaClass.simpleName}")
            }
            if (bytes.isEmpty()) {
                return ControlFileOutcome(null, "empty_control_file: control file is empty: ${file.absolutePath}")
            }

            val hasRwtoPrefix = bytes.size >= 4 &&
                bytes[0] == MAGIC_R &&
                bytes[1] == MAGIC_W &&
                bytes[2] == MAGIC_T &&
                bytes[3] == MAGIC_O

            if (hasRwtoPrefix) {
                val isVersionedRwtoMagic = bytes.size >= 8 && (4..7).all { idx ->
                    val b = bytes[idx].toInt() and 0xFF
                    b in '0'.code..'9'.code
                }
                if (isVersionedRwtoMagic) {
                    val magic = String(bytes, 0, 8, Charsets.US_ASCII)
                    if (magic == RewindTaskOrderService.ACTIVE_TASK_ORDER_MAGIC) {
                        return runCatching {
                            val ctrl = RewindTaskOrderService.decodeActiveTaskOrderBin(bytes)
                            if (ctrl.taskOrder.isEmpty() && ctrl.swapPair == null && !ctrl.hasSeed && ctrl.seed == 0L) {
                                throw IllegalArgumentException(
                                    "Binary active task order control file has empty order and no seed"
                                )
                            }
                            ActiveTaskOrderSpec(
                                seed = ctrl.seed,
                                orderedTasks = ctrl.taskOrder,
                                swapTaskPair = ctrl.swapPair,
                                flags = 0
                            )
                        }.fold(
                            onSuccess = { ControlFileOutcome(it, hasExplicitSeed = it.seed != 0L) },
                            onFailure = { ex ->
                                ControlFileOutcome(
                                    null,
                                    "invalid_rwto0001_control_file: ${ex.message ?: ex.javaClass.simpleName}"
                                )
                            }
                        )
                    }
                    return ControlFileOutcome(
                        null,
                        "unsupported_control_file_magic: '$magic' in ${file.absolutePath}"
                    )
                }
                return decodeLegacyBinaryControlOutcome(bytes)
            }

            if (file.name.endsWith(".bin", ignoreCase = true)) {
                return ControlFileOutcome(
                    null,
                    "invalid_binary_control_file: missing RWTO/RWTO0001 header in ${file.absolutePath}"
                )
            }

            val text = runCatching { decodeStrictUtf8(bytes) }.getOrElse { ex ->
                return ControlFileOutcome(
                    null,
                    "invalid_control_file_encoding: ${ex.message ?: ex.javaClass.simpleName}"
                )
            }
            if (text.indexOf('\u0000') >= 0) {
                return ControlFileOutcome(
                    null,
                    "invalid_control_file: unexpected NUL byte in ${file.absolutePath}"
                )
            }

            val trimmed = text.trimStart()
            if (file.name.endsWith(".json", ignoreCase = true) ||
                trimmed.startsWith("{") ||
                trimmed.startsWith("[")
            ) {
                return runCatching {
                    val ctrl = RewindTaskOrderService.decodeJsonControlMap(text)
                    ActiveTaskOrderSpec(
                        seed = ctrl.seed,
                        orderedTasks = ctrl.taskOrder,
                        swapTaskPair = ctrl.swapPair,
                        flags = 0
                    ) to ctrl.hasSeed
                }.fold(
                    onSuccess = { (spec, hasExplicitSeed) ->
                        ControlFileOutcome(spec, hasExplicitSeed = hasExplicitSeed)
                    },
                    onFailure = { ex ->
                        ControlFileOutcome(
                            null,
                            "invalid_json_control_file: ${ex.message ?: ex.javaClass.simpleName}"
                        )
                    }
                )
            }

            return decodeTextControlOutcome(text, file.absolutePath)
        }

        private fun decodeStrictUtf8(bytes: ByteArray): String {
            val decoder = Charsets.UTF_8.newDecoder()
                .onMalformedInput(CodingErrorAction.REPORT)
                .onUnmappableCharacter(CodingErrorAction.REPORT)
            return decoder.decode(ByteBuffer.wrap(bytes)).toString()
        }

        private fun decodeLegacyBinaryControlOutcome(bytes: ByteArray): ControlFileOutcome {
            return runCatching {
                DataInputStream(ByteArrayInputStream(bytes)).use { input ->
                    if (input.readByte() != MAGIC_R ||
                        input.readByte() != MAGIC_W ||
                        input.readByte() != MAGIC_T ||
                        input.readByte() != MAGIC_O
                    ) {
                        throw IllegalArgumentException("Invalid legacy RWTO magic")
                    }
                    val version = input.readShort()
                    if (version != FORMAT_VERSION) {
                        throw IllegalArgumentException("Unsupported legacy RWTO version: $version")
                    }
                    val flags = input.readShort().toInt() and 0xFFFF
                    val seed = input.readLong()
                    val taskCount = input.readInt()
                    if (taskCount < 0 || taskCount > MAX_TASKS) {
                        throw IllegalArgumentException("Invalid legacy RWTO taskCount: $taskCount")
                    }
                    val tasks = ArrayList<String>(taskCount)
                    for (i in 0 until taskCount) {
                        val len = input.readInt()
                        if (len < 0 || len > bytes.size) {
                            throw IllegalArgumentException("Invalid legacy RWTO task length $len at index $i")
                        }
                        val buf = ByteArray(len)
                        input.readFully(buf)
                        tasks.add(decodeStrictUtf8(buf))
                    }
                    val swapCount = input.readInt()
                    val swapPair = when (swapCount) {
                        0 -> null
                        2 -> {
                            val pairItems = ArrayList<String>(2)
                            for (i in 0 until 2) {
                                val len = input.readInt()
                                if (len < 0 || len > bytes.size) {
                                    throw IllegalArgumentException("Invalid legacy RWTO swap length $len at index $i")
                                }
                                val buf = ByteArray(len)
                                input.readFully(buf)
                                pairItems.add(decodeStrictUtf8(buf))
                            }
                            pairItems[0] to pairItems[1]
                        }
                        else -> throw IllegalArgumentException("Invalid legacy RWTO swapCount: $swapCount")
                    }
                    if (input.available() != 0) {
                        throw IllegalArgumentException("Unexpected trailing ${input.available()} byte(s) in legacy RWTO binary")
                    }
                    if (tasks.isEmpty() && swapPair == null && seed == 0L) {
                        throw IllegalArgumentException(
                            "Legacy RWTO binary control file has empty order, no swapPair, and seed=0"
                        )
                    }
                    ActiveTaskOrderSpec(
                        seed = seed,
                        orderedTasks = tasks,
                        swapTaskPair = swapPair,
                        flags = flags
                    )
                }
            }.fold(
                onSuccess = { ControlFileOutcome(it, hasExplicitSeed = it.seed != 0L) },
                onFailure = { ex ->
                    ControlFileOutcome(
                        null,
                        "invalid_legacy_binary_control_file: ${ex.message ?: ex.javaClass.simpleName}"
                    )
                }
            )
        }

        private fun decodeTextControlOutcome(text: String, path: String): ControlFileOutcome {
            var seed = 0L
            var sawSeed = false
            var swapPair: Pair<String, String>? = null
            val orderedTasks = ArrayList<String>()
            for (rawLine in text.lineSequence()) {
                val line = rawLine.trim()
                if (line.isEmpty() || line.startsWith("#")) continue
                when {
                    line.startsWith("seed=") -> {
                        val parsedSeed = line.removePrefix("seed=").trim().toLongOrNull()
                            ?: return ControlFileOutcome(null, "invalid_text_control_file: invalid seed directive '$line' in $path")
                        seed = parsedSeed
                        sawSeed = true
                    }
                    line.startsWith("swap=") -> {
                        val parsedSwap = RewindTaskOrderService.parseSwapTaskPairProp(line.removePrefix("swap="))
                            ?: return ControlFileOutcome(null, "invalid_text_control_file: invalid swap directive '$line' in $path")
                        swapPair = parsedSwap
                    }
                    line.contains('=') -> {
                        return ControlFileOutcome(null, "invalid_text_control_file: unsupported directive '$line' in $path")
                    }
                    else -> orderedTasks.add(line)
                }
            }
            if (!sawSeed && swapPair == null && orderedTasks.isEmpty()) {
                return ControlFileOutcome(null, "empty_control_file: no directives in $path")
            }
            return ControlFileOutcome(
                ActiveTaskOrderSpec(
                    seed = seed,
                    orderedTasks = orderedTasks,
                    swapTaskPair = swapPair
                ),
                hasExplicitSeed = sawSeed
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
            predecessors: Map<String, Set<String>> = emptyMap(),
            fromControlFile: Boolean = false
        ): List<String> {
            if (spec.orderedTasks.isNotEmpty() || spec.swapTaskPair != null) {
                val planSet = plannedTasks.toSet()
                val resolution = RewindTaskOrderService.resolveConfiguredOrder(
                    orderedTokens = spec.orderedTasks,
                    swapPair = spec.swapTaskPair,
                    plannedTasks = planSet,
                    fromControlFile = fromControlFile
                )
                if (resolution.unresolvedTokens.isNotEmpty()) {
                    return emptyList()
                }
                if (planSet.isNotEmpty()) {
                    val baseOrder = computeSeededOrder(spec.seed, planSet, predecessors)
                    val reordered = if (spec.orderedTasks.isEmpty() &&
                        spec.swapTaskPair != null &&
                        resolution.resolvedOrder.size == 2
                    ) {
                        RewindTaskOrderService.reorderWithSwapTaskPairDetailed(
                            baseOrder = baseOrder,
                            firstTask = resolution.resolvedOrder[0],
                            secondTask = resolution.resolvedOrder[1],
                            predecessors = predecessors
                        )
                    } else {
                        RewindTaskOrderService.reorderWithForceTaskOrderDetailed(
                            baseOrder = baseOrder,
                            forcedOrder = resolution.resolvedOrder,
                            predecessors = predecessors
                        )
                    }
                    return reordered.orderedPaths.distinct()
                }
                return resolution.resolvedOrder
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
            plannedPredecessorsJson: Provider<String>? = null,
            autoSeed: Boolean = false,
            cleanedStaleOutputsToken: String? = null,
            cleanStaleOutputsExpected: Boolean = false,
            cleanStaleOutputsUnperformedReason: String? = null,
            strictCleanStaleOutputs: Boolean? = null,
            taskOrderControlRequested: Boolean = false,
            listenerRegistry: BuildEventsListenerRegistry? = null
        ): Provider<RewindIsolatedOrderGateService> {
            val rootDirFile = if (project.path == ":") {
                project.layout.projectDirectory.asFile
            } else {
                runCatching { project.isolated.rootProject.projectDirectory.asFile }
                    .getOrElse { project.rootDir }
            }
            val resolvedControlFile = when {
                controlFile == null -> File(rootDirFile, ".rewind/active-task-order.bin")
                controlFile.isAbsolute -> controlFile
                else -> File(rootDirFile, controlFile.path)
            }
            val isolatedProjects = RewindPlugin.isIsolatedProjectsEnabled(project)
            val isNewRegistration = project.gradle.sharedServices.registrations.findByName(SERVICE_NAME) == null

            val provider = project.gradle.sharedServices.registerIfAbsent(
                SERVICE_NAME,
                RewindIsolatedOrderGateService::class.java
            ) {
                parameters.controlFile.set(resolvedControlFile)
                parameters.controlFilePath.set(resolvedControlFile.absolutePath)
                parameters.controlFileExplicit.set(controlFile != null)
                parameters.taskOrderControlRequested.set(taskOrderControlRequested)
                if (outputFile != null) {
                    parameters.outputFile.set(outputFile)
                } else if (project.path == ":") {
                    parameters.outputFile.set(project.layout.buildDirectory.file("reports/rewind/task-order.txt"))
                } else if (!isolatedProjects) {
                    parameters.outputFile.set(project.rootProject.layout.buildDirectory.file("reports/rewind/task-order.txt"))
                } else {
                    parameters.outputFile.set(File(rootDirFile, "build/reports/rewind/task-order.txt"))
                }
                if (autoSeed) {
                    parameters.autoSeed.set(true)
                } else {
                    parameters.defaultSeed.set(seed)
                }
                parameters.seedConfigured.set(seedConfigured || autoSeed)
                parameters.gateTimeoutMs.set(gateTimeoutMs)
                parameters.logSeedOnFailure.set(logSeedOnFailure)
                if (strictOrdering != null) {
                    parameters.strictOrdering.set(strictOrdering)
                }
                if (strictCleanStaleOutputs != null) {
                    parameters.strictCleanStaleOutputs.set(strictCleanStaleOutputs)
                }
                if (!cleanedStaleOutputsToken.isNullOrBlank()) {
                    parameters.cleanedStaleOutputsToken.set(cleanedStaleOutputsToken)
                }
                if (cleanStaleOutputsExpected) {
                    parameters.cleanStaleOutputsExpected.set(true)
                }
                if (!cleanStaleOutputsUnperformedReason.isNullOrBlank()) {
                    parameters.cleanStaleOutputsUnperformedReason.set(cleanStaleOutputsUnperformedReason)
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
            if (isNewRegistration) {
                val effectiveRegistry: BuildEventsListenerRegistry? = listenerRegistry
                    ?: ((project as? org.gradle.api.internal.project.ProjectInternal)
                        ?.services
                        ?.find(BuildEventsListenerRegistry::class.java) as? BuildEventsListenerRegistry)
                effectiveRegistry?.onTaskCompletion(provider)
            }
            return provider
        }

        /**
         * Attaches Isolated-Projects-safe enter barrier actions to tasks in [project] only,
         * capturing only the [serviceProvider] and string `task.path`. Completion is tracked
         * authoritatively via [onFinish] (`OperationCompletionListener`) after all task actions finish.
         */
        fun configureProjectIsolated(
            project: Project,
            serviceProvider: Provider<RewindIsolatedOrderGateService>,
            cleanerServiceProvider: Provider<RewindStaleOutputCleanerService>? = null,
            validateTaskProvider: Provider<out Task>? = null,
            taskFilter: (Task) -> Boolean = { true }
        ) {
            project.tasks.configureEach {
                if (!taskFilter(this)) return@configureEach
                usesService(serviceProvider)
                if (cleanerServiceProvider != null) {
                    usesService(cleanerServiceProvider)
                }
                if (validateTaskProvider != null) {
                    dependsOn(validateTaskProvider)
                }
                val taskPath = path
                doFirst(RewindIsolatedOrderGateEnterAction(serviceProvider, taskPath, cleanerServiceProvider))
            }
        }
    }
}

/**
 * Configuration-Cache-serializable `doFirst` barrier action that waits for active predecessors.
 */
class RewindIsolatedOrderGateEnterAction(
    private val serviceProvider: Provider<RewindIsolatedOrderGateService>,
    private val taskPath: String,
    private val cleanerServiceProvider: Provider<RewindStaleOutputCleanerService>? = null
) : Action<Task> {
    override fun execute(task: Task) {
        val cleaner = cleanerServiceProvider?.orNull
        cleaner?.cleanOnce(RewindStaleOutputCleaner.isRerunTasksAtExecutionTime(task))
        cleaner?.verifyTaskOutputsCovered(task, throwOnStrictFailure = false)
        val service = serviceProvider.get()
        val outcome = service.awaitTurnDetailed(taskPath)
        if (!outcome.enforced) {
            if (outcome.hasCleanFailure && service.shouldFailOnCleanViolation()) {
                service.markTaskAborted(taskPath)
                val reason = outcome.cleanFailure ?: "cleanStaleOutputs failed"
                val prefix = if (reason.contains("incomplete", ignoreCase = true)) {
                    "[rewind] Strict cleanStaleOutputs was incomplete before $taskPath"
                } else {
                    "[rewind] Strict cleanStaleOutputs could not be performed before $taskPath"
                }
                throw GradleException("$prefix: $reason")
            }
            if (outcome.hasOrderFailure && service.shouldFailOnOrderViolation()) {
                service.markTaskAborted(taskPath)
                val resolutionErr = service.orderResolutionFailure()
                val rejectedConstraints = service.rejectedOrderFailure()
                val detail = when {
                    resolutionErr != null -> "$resolutionErr (${service.recordedViolations().joinToString("; ")})"
                    rejectedConstraints.isNotEmpty() ->
                        "rejected forced-order constraint(s): ${rejectedConstraints.joinToString("; ")}"
                    service.isSeedOrderNotEnforced() ->
                        "no planned-task execution list is available to enforce seeded task order."
                    else -> outcome.orderFailure ?: "required predecessors did not complete cleanly."
                }
                service.markStrictOrderFailureThrown()
                throw GradleException(
                    "[rewind] Strict task ordering could not be enforced before $taskPath: $detail"
                )
            }
        }
    }
}
