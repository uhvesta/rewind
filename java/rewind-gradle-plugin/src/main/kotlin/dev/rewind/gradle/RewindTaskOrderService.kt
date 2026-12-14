package dev.rewind.gradle

import org.gradle.api.Action
import org.gradle.api.DefaultTask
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
import org.gradle.api.tasks.Internal
import org.gradle.api.tasks.TaskAction
import org.gradle.api.tasks.TaskProvider
import org.gradle.tooling.events.FinishEvent
import org.gradle.tooling.events.OperationCompletionListener
import org.gradle.tooling.events.task.TaskFailureResult
import org.gradle.tooling.events.task.TaskFinishEvent
import org.gradle.tooling.events.task.TaskSuccessResult
import java.io.File
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.nio.charset.CodingErrorAction
import java.nio.charset.StandardCharsets
import java.util.Collections
import java.util.TreeMap
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.locks.ReentrantLock
import kotlin.concurrent.withLock

/**
 * Level 2 BuildService recording observed task execution order when rewindTaskOrder / taskOrderSeed is active.
 */
abstract class RewindTaskOrderService :
    BuildService<RewindTaskOrderService.Params>,
    OperationCompletionListener,
    AutoCloseable {

    interface Params : BuildServiceParameters {
        val outputFile: RegularFileProperty
        val seed: Property<Long>
        val logSeedOnFailure: Property<Boolean>
        val swapTaskPair: Property<String>
        val forceTaskOrder: Property<String>
        val projectDirPath: Property<String>
        val controlFilePath: Property<String>
        val controlFileExplicit: Property<Boolean>
        val maxWorkers: Property<Int>
        val controlTimeoutMs: Property<Long>
        /** Per-build key of the `rewind.cleanStaleOutputs` count recorded by [RewindStaleOutputCleaner]. */
        val cleanedStaleOutputsToken: Property<String>
        val cleanStaleOutputsExpected: Property<Boolean>
        val strictCleanStaleOutputs: Property<Boolean>
        val strictOrdering: Property<Boolean>
        val taskOrderControlRequested: Property<Boolean>
        val plannedTaskPaths: ListProperty<String>
        val plannedPredecessorsJson: Property<String>
        val expectedOrderableTargetPaths: ListProperty<String>
        val expectedOrderableTargetsPopulated: Property<Boolean>
        val plannedTaskOrder: ListProperty<String>
        val plannedOrderComputed: Property<Boolean>
        val unresolvedOrderTokens: ListProperty<String>
        val rejectedOrderConstraints: ListProperty<String>
    }

    internal data class TurnGateOutcome(
        val enforced: Boolean,
        val orderFailure: String? = null,
        val cleanFailure: String? = null
    ) {
        val hasOrderFailure: Boolean get() = orderFailure != null
        val hasCleanFailure: Boolean get() = cleanFailure != null
    }

    private val executedOrder = ArrayList<String>()
    private val executedOutcomes = LinkedHashMap<String, String>()
    private val anyFailed = AtomicBoolean(false)
    private val seedLoggedOnFailure = AtomicBoolean(false)
    private val closed = AtomicBoolean(false)

    @Volatile
    private var sawUpToDateOrFromCache = false

    private val gateLock = ReentrantLock()
    private val gateCond = gateLock.newCondition()
    private var controlLoaded = false
    private var plannedLoadedFromParams = false
    private var activeControl: ActiveTaskOrderControl? = null
    private var activeOrder: List<String> = emptyList()
    private val activeRankByPath = HashMap<String, Int>()
    private val plannedTasks = HashSet<String>()
    private val plannedPredecessors = HashMap<String, Set<String>>()
    private val expectedTargetTasks = LinkedHashSet<String>()
    private var expectedTargetsPopulated = false
    private val completedTasks = HashSet<String>()
    private val runningTasks = HashSet<String>()
    private val waitingByRank = TreeMap<Int, String>()
    private val forceReleasedRanks = HashSet<Int>()
    private var orderEnforced = true
    private var notEnforcedReason: String? = null
    private var controlResolutionError: String? = null
    private val rejectedControlConstraints = ArrayList<String>()
    private val orderViolations = ArrayList<String>()
    private val orderViolationKeys = HashSet<String>()

    fun registerPlannedTasks(taskPaths: Collection<String>) {
        registerPlannedTasks(taskPaths, emptyMap())
    }

    fun registerPlannedTasks(
        taskPaths: Collection<String>,
        predecessors: Map<String, Set<String>>
    ) {
        registerPlannedTasks(taskPaths, predecessors, emptyList(), false)
    }

    fun registerPlannedTasks(
        taskPaths: Collection<String>,
        predecessors: Map<String, Set<String>>,
        expectedOrderableTargets: Collection<String>,
        expectedTargetsExplicitlyPopulated: Boolean = true
    ) {
        gateLock.withLock {
            plannedLoadedFromParams = true
            plannedTasks.clear()
            plannedTasks.addAll(taskPaths)
            plannedPredecessors.clear()
            for ((k, v) in predecessors) {
                plannedPredecessors[k] = v.toSet()
            }
            expectedTargetTasks.clear()
            expectedTargetTasks.addAll(expectedOrderableTargets)
            expectedTargetsPopulated = expectedTargetsExplicitlyPopulated
            if (controlLoaded) {
                controlLoaded = false
                activeControl = null
                activeOrder = emptyList()
                activeRankByPath.clear()
                controlResolutionError = null
                rejectedControlConstraints.clear()
            }
            gateCond.signalAll()
        }
    }

    private fun ensurePlannedLoadedLocked() {
        if (plannedLoadedFromParams) return
        plannedLoadedFromParams = true
        if (plannedTasks.isNotEmpty()) return
        if (!expectedTargetsPopulated && parameters.expectedOrderableTargetsPopulated.getOrElse(false)) {
            expectedTargetTasks.clear()
            expectedTargetTasks.addAll(parameters.expectedOrderableTargetPaths.getOrElse(emptyList()))
            expectedTargetsPopulated = true
        }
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

    private fun ensureControlLoadedLocked() {
        ensurePlannedLoadedLocked()
        if (controlLoaded) return
        controlLoaded = true
        val projPath = parameters.projectDirPath.orNull?.trim()?.takeIf { it.isNotEmpty() }
        val overridePath = parameters.controlFilePath.orNull?.trim()?.takeIf { it.isNotEmpty() }
        val explicitControl = parameters.controlFileExplicit.getOrElse(false)
        if (projPath == null && overridePath == null) {
            if (explicitControl) {
                controlResolutionError = "missing_control_file"
                notEnforcedReason = notEnforcedReason ?: "missing_control_file"
                recordViolationLocked("controlFile", "explicitly requested control file path is missing")
            }
            return
        }
        val baseDir = File(projPath ?: ".")
        val outcome = readActiveTaskOrderControlOutcome(baseDir, overridePath, explicitControl)
        if (outcome.error != null) {
            controlResolutionError = outcome.error
            notEnforcedReason = notEnforcedReason ?: outcome.error
            recordViolationLocked("controlFile", outcome.detail ?: outcome.error)
            activeOrder = emptyList()
            return
        }
        val loaded = outcome.control ?: return
        activeControl = loaded
        if (loaded.taskOrder.isEmpty() && loaded.swapPair == null) {
            if (!loaded.hasSeed && loaded.seed == 0L) {
                controlResolutionError = "invalid_control_file"
                notEnforcedReason = notEnforcedReason ?: "invalid_control_file"
                recordViolationLocked(
                    "controlFile",
                    "control file specifies neither an explicit order, swapPair, nor valid seed"
                )
                activeOrder = emptyList()
                return
            }
            if (plannedTasks.isEmpty()) {
                notEnforcedReason = notEnforcedReason ?: "no_planned_tasks_registered"
                controlResolutionError = "no_planned_tasks_registered"
                recordViolationLocked(
                    "seedOrder",
                    "seeded task order (seed=${loaded.seed}) could not be enforced: no_planned_tasks_registered"
                )
                activeOrder = emptyList()
                return
            }
            val seeded = RewindIsolatedOrderGateService.computeSeededOrder(
                seed = loaded.seed,
                plannedTasks = plannedTasks,
                predecessors = plannedPredecessors
            )
            activeOrder = seeded
            seeded.forEachIndexed { idx, path ->
                activeRankByPath[path] = idx
            }
            return
        }

        val resolution = resolveConfiguredOrder(
            orderedTokens = loaded.taskOrder,
            swapPair = loaded.swapPair,
            plannedTasks = plannedTasks,
            fromControlFile = true
        )
        if (resolution.unresolvedTokens.isNotEmpty()) {
            notEnforcedReason = notEnforcedReason ?: resolution.reason
            controlResolutionError = resolution.reason ?: "unresolved_order_tokens"
            recordViolationLocked(
                "controlOrder",
                "unresolved or ambiguous control task token(s): ${resolution.unresolvedTokens.joinToString(", ")}"
            )
            activeOrder = emptyList()
            return
        }
        val finalOrder = if (plannedTasks.isNotEmpty()) {
            val baseOrder = RewindIsolatedOrderGateService.computeSeededOrder(
                seed = loaded.seed,
                plannedTasks = plannedTasks,
                predecessors = plannedPredecessors
            )
            val reordered = if (loaded.taskOrder.isEmpty() &&
                loaded.swapPair != null &&
                resolution.resolvedOrder.size == 2
            ) {
                reorderWithSwapTaskPairDetailed(
                    baseOrder = baseOrder,
                    firstTask = resolution.resolvedOrder[0],
                    secondTask = resolution.resolvedOrder[1],
                    predecessors = plannedPredecessors
                )
            } else {
                reorderWithForceTaskOrderDetailed(
                    baseOrder = baseOrder,
                    forcedOrder = resolution.resolvedOrder,
                    predecessors = plannedPredecessors
                )
            }
            if (reordered.rejectedConstraints.isNotEmpty()) {
                val formatted = reordered.rejectedConstraints.map { it.format() }
                rejectedControlConstraints.addAll(formatted)
                notEnforcedReason = notEnforcedReason ?: "conflicting_forced_task_order"
                for (c in formatted) {
                    recordViolationLocked(
                        "forcedOrderConstraint:$c",
                        "rejected forced-order constraint contradicting hard task dependency: $c"
                    )
                }
            }
            reordered.orderedPaths.distinct()
        } else {
            resolution.resolvedOrder.distinct()
        }
        activeOrder = finalOrder
        finalOrder.forEachIndexed { idx, path ->
            activeRankByPath[path] = idx
        }
    }

    private fun recordViolationLocked(key: String, reason: String) {
        orderEnforced = false
        if (orderViolationKeys.add(key)) {
            orderViolations.add("$key: $reason")
        }
    }

    fun recordEnforcementViolation(taskPath: String, reason: String) {
        gateLock.withLock {
            recordViolationLocked(taskPath, reason)
        }
    }

    fun shouldFailOnOrderViolation(): Boolean = parameters.strictOrdering.getOrElse(false)

    fun shouldFailOnCleanViolation(): Boolean = parameters.strictCleanStaleOutputs.getOrElse(false)

    private fun validateExplicitOrderParamsLocked(
        candidateTasks: Set<String> = plannedTasks
    ): Pair<String?, List<String>> {
        if (activeControl != null) return null to emptyList()
        val rawForce = parameters.forceTaskOrder.orNull?.trim()?.takeIf { it.isNotEmpty() }
        val rawSwap = parameters.swapTaskPair.orNull?.trim()?.takeIf { it.isNotEmpty() }
        if (rawForce == null && rawSwap == null) return null to emptyList()
        val forcedTokens = parseTaskListProp(rawForce)
        val swapPair = parseSwapTaskPairProp(rawSwap)
        if (forcedTokens.isEmpty() && swapPair == null && rawSwap != null) {
            val rawTokens = parseTaskListProp(rawSwap).ifEmpty { listOf(rawSwap) }
            return "invalid_swap_task_pair" to rawTokens
        }
        if (candidateTasks.isEmpty()) {
            return null to emptyList()
        }
        val resolution = resolveConfiguredOrder(
            orderedTokens = forcedTokens,
            swapPair = swapPair,
            plannedTasks = candidateTasks,
            fromControlFile = false,
            rawSwapPair = rawSwap
        )
        return if (resolution.unresolvedTokens.isNotEmpty()) {
            (resolution.reason ?: "unresolved_order_tokens") to resolution.unresolvedTokens
        } else {
            null to emptyList()
        }
    }

    private fun missingPlannedOrderTasksLocked(): List<String> {
        if (activeControl != null) {
            if (plannedTasks.isNotEmpty() && activeOrder.isNotEmpty()) {
                val activeSet = activeOrder.toHashSet()
                return plannedTasks.filter { it !in activeSet }.sorted()
            }
            return emptyList()
        }
        if (!parameters.plannedOrderComputed.getOrElse(false)) {
            return emptyList()
        }
        val expectedTargets = when {
            expectedTargetsPopulated -> expectedTargetTasks.toList()
            parameters.expectedOrderableTargetsPopulated.getOrElse(false) ->
                parameters.expectedOrderableTargetPaths.getOrElse(emptyList())
            plannedTasks.isNotEmpty() -> plannedTasks.sorted()
            else -> emptyList()
        }
        if (expectedTargets.isEmpty()) return emptyList()
        val plannedOrderSet = parameters.plannedTaskOrder.getOrElse(emptyList()).toHashSet()
        return expectedTargets.filter { it !in plannedOrderSet }.distinct()
    }

    fun isOrderEnforced(): Boolean = gateLock.withLock {
        ensurePlannedLoadedLocked()
        ensureControlLoadedLocked()
        val (_, explicitUnresolved) = validateExplicitOrderParamsLocked()
        orderEnforced &&
            notEnforcedReason == null &&
            controlResolutionError == null &&
            orderViolations.isEmpty() &&
            rejectedControlConstraints.isEmpty() &&
            parameters.rejectedOrderConstraints.getOrElse(emptyList()).isEmpty() &&
            parameters.unresolvedOrderTokens.getOrElse(emptyList()).isEmpty() &&
            explicitUnresolved.isEmpty() &&
            missingPlannedOrderTasksLocked().isEmpty()
    }

    fun recordedViolations(): List<String> = gateLock.withLock {
        orderViolations.toList()
    }

    /**
     * Pre-execution validation invoked by [RewindValidateTaskOrderTask] strictly before any
     * participating task's `doFirst` (including late-registered `doFirst` actions) can run.
     */
    fun validatePreExecution() {
        val failureMessage: String? = gateLock.withLock {
            ensurePlannedLoadedLocked()
            ensureControlLoadedLocked()
            val (explicitReason, explicitUnresolved) = validateExplicitOrderParamsLocked()
            val controlErr = controlResolutionError
            val rejectedConstraints = (rejectedControlConstraints + parameters.rejectedOrderConstraints.getOrElse(emptyList())).distinct()
            val unresolved = (parameters.unresolvedOrderTokens.getOrElse(emptyList()) + explicitUnresolved).distinct()
            val missingPlanned = missingPlannedOrderTasksLocked()
            val missingControl = parameters.taskOrderControlRequested.getOrElse(false) &&
                activeControl == null &&
                !parameters.plannedOrderComputed.getOrElse(false)

            if (rejectedConstraints.isNotEmpty()) {
                notEnforcedReason = notEnforcedReason ?: "conflicting_forced_task_order"
                for (constraint in rejectedConstraints) {
                    recordViolationLocked(
                        "forcedOrderConstraint:$constraint",
                        "rejected forced-order constraint contradicting hard task dependency: $constraint"
                    )
                }
            }
            if (unresolved.isNotEmpty()) {
                notEnforcedReason = notEnforcedReason ?: (explicitReason ?: "unresolved_order_tokens")
                recordViolationLocked(
                    "orderResolution",
                    "unresolved or ambiguous task order token(s): ${unresolved.joinToString(", ")}"
                )
            }
            if (missingPlanned.isNotEmpty()) {
                notEnforcedReason = notEnforcedReason ?: "incomplete_planned_task_order"
                recordViolationLocked(
                    "plannedOrder",
                    "plannedOrder missing scheduled orderable task(s): ${missingPlanned.joinToString(", ")}"
                )
            }
            if (missingControl) {
                notEnforcedReason = notEnforcedReason ?: "missing_task_order_control"
                recordViolationLocked(
                    "taskOrderControl",
                    "taskOrderControl enabled without an active control file or planned order"
                )
            }

            if (!shouldFailOnOrderViolation()) {
                null
            } else {
                when {
                    controlErr != null ->
                        orderViolations.joinToString("; ").ifBlank { "control order resolution failed: $controlErr" }
                    rejectedConstraints.isNotEmpty() ->
                        "rejected forced-order constraint(s): ${rejectedConstraints.joinToString("; ")}"
                    unresolved.isNotEmpty() ->
                        "unresolved or ambiguous task order token(s): ${unresolved.joinToString(", ")}"
                    missingPlanned.isNotEmpty() ->
                        "plannedOrder missing scheduled orderable task(s): ${missingPlanned.joinToString(", ")}"
                    missingControl ->
                        "taskOrderControl enabled without an active control file or planned order"
                    else -> null
                }
            }
        }
        if (failureMessage != null) {
            throw GradleException(
                "[rewind] Strict task ordering could not be enforced: $failureMessage"
            )
        }
    }

    fun awaitTurn(taskPath: String): Boolean = awaitTurnDetailed(taskPath).enforced

    internal fun awaitTurnDetailed(taskPath: String): TurnGateOutcome {
        gateLock.withLock {
            ensurePlannedLoadedLocked()
            ensureControlLoadedLocked()
            val cleanToken = parameters.cleanedStaleOutputsToken.orNull?.trim()?.takeIf { it.isNotEmpty() }
            val cleanUnperformed = cleanToken?.let { RewindStaleOutputCleaner.peekUnperformedReason(it) }
            val cleanIncomplete = cleanToken?.let { RewindStaleOutputCleaner.peekIncompleteReason(it) }
            val cleanFailure: String? = when {
                cleanUnperformed != null -> {
                    notEnforcedReason = notEnforcedReason ?: "clean_stale_outputs_unperformed:$cleanUnperformed"
                    recordViolationLocked(
                        "$taskPath:cleanStaleOutputs",
                        "cleanStaleOutputs unperformed: $cleanUnperformed"
                    )
                    "cleanStaleOutputs unperformed: $cleanUnperformed"
                }
                cleanIncomplete != null -> {
                    notEnforcedReason = notEnforcedReason ?: "clean_stale_outputs_incomplete:$cleanIncomplete"
                    recordViolationLocked(
                        "$taskPath:cleanStaleOutputs",
                        "cleanStaleOutputs incomplete: $cleanIncomplete"
                    )
                    "cleanStaleOutputs incomplete: $cleanIncomplete"
                }
                else -> null
            }
            if (cleanFailure != null && shouldFailOnCleanViolation()) {
                return TurnGateOutcome(enforced = false, cleanFailure = cleanFailure)
            }
            if (controlResolutionError != null) {
                val msg = "control order resolution failed: $controlResolutionError"
                recordViolationLocked(taskPath, msg)
                return TurnGateOutcome(enforced = false, orderFailure = msg, cleanFailure = cleanFailure)
            }
            val rejectedConstraints = (rejectedControlConstraints + parameters.rejectedOrderConstraints.getOrElse(emptyList())).distinct()
            if (rejectedConstraints.isNotEmpty()) {
                notEnforcedReason = notEnforcedReason ?: "conflicting_forced_task_order"
                for (constraint in rejectedConstraints) {
                    recordViolationLocked(
                        "forcedOrderConstraint:$constraint",
                        "rejected forced-order constraint contradicting hard task dependency: $constraint"
                    )
                }
                val msg = "rejected forced-order constraint(s): ${rejectedConstraints.joinToString("; ")}"
                return TurnGateOutcome(enforced = false, orderFailure = msg, cleanFailure = cleanFailure)
            }
            val (explicitReason, explicitUnresolved) = validateExplicitOrderParamsLocked()
            val unresolved = (parameters.unresolvedOrderTokens.getOrElse(emptyList()) + explicitUnresolved).distinct()
            if (unresolved.isNotEmpty()) {
                notEnforcedReason = notEnforcedReason ?: (explicitReason ?: "unresolved_order_tokens")
                val msg = "unresolved or ambiguous task order token(s): ${unresolved.joinToString(", ")}"
                recordViolationLocked(taskPath, msg)
                return TurnGateOutcome(enforced = false, orderFailure = msg, cleanFailure = cleanFailure)
            }
            val missingPlanned = missingPlannedOrderTasksLocked()
            if (missingPlanned.isNotEmpty()) {
                notEnforcedReason = notEnforcedReason ?: "incomplete_planned_task_order"
                val msg = "plannedOrder missing scheduled orderable task(s): ${missingPlanned.joinToString(", ")}"
                recordViolationLocked("plannedOrder", msg)
                return TurnGateOutcome(enforced = false, orderFailure = msg, cleanFailure = cleanFailure)
            }
            if (parameters.taskOrderControlRequested.getOrElse(false) &&
                activeControl == null &&
                !parameters.plannedOrderComputed.getOrElse(false)
            ) {
                notEnforcedReason = "missing_task_order_control"
                val msg = "taskOrderControl enabled without an active control file or planned order"
                recordViolationLocked(taskPath, msg)
                return TurnGateOutcome(enforced = false, orderFailure = msg, cleanFailure = cleanFailure)
            }
            val myRank = activeRankByPath[taskPath]
                ?: return TurnGateOutcome(enforced = cleanFailure == null, cleanFailure = cleanFailure)
            val timeoutMs = parameters.controlTimeoutMs.getOrElse(10_000L).coerceAtLeast(1L)
            val deadlineNs = System.nanoTime() + timeoutMs * 1_000_000L
            val workers = parameters.maxWorkers.getOrElse(2).coerceAtLeast(1)

            var idleDeadlineNs = 0L
            var idleObservedCompletions = -1
            try {
                while (!anyFailed.get() && !closed.get()) {
                    val pending = pendingEarlierTasksLocked(myRank)
                    if (pending.isEmpty()) {
                        return TurnGateOutcome(enforced = cleanFailure == null, cleanFailure = cleanFailure)
                    }
                    if (myRank in forceReleasedRanks) {
                        val msg = "forced_release waiting for predecessors $pending"
                        recordViolationLocked(taskPath, msg)
                        return TurnGateOutcome(enforced = false, orderFailure = msg, cleanFailure = cleanFailure)
                    }
                    waitingByRank[myRank] = taskPath
                    val remainingNs = deadlineNs - System.nanoTime()
                    if (remainingNs <= 0L) {
                        val msg = "timeout after ${timeoutMs}ms waiting for predecessors $pending"
                        Logging.getLogger(RewindTaskOrderService::class.java).warn(
                            "[rewind] Task order gate timed out after ${timeoutMs}ms waiting for $taskPath predecessors: $pending"
                        )
                        recordViolationLocked(taskPath, msg)
                        return TurnGateOutcome(enforced = false, orderFailure = msg, cleanFailure = cleanFailure)
                    }
                    if (runningTasks.isEmpty() && waitingByRank.isNotEmpty() && waitingByRank.firstKey() == myRank) {
                        val graceNs = minOf(
                            remainingNs,
                            if (waitingByRank.size >= workers) 100_000_000L else 1_000_000_000L
                        )
                        val nowNs = System.nanoTime()
                        if (idleDeadlineNs == 0L || completedTasks.size != idleObservedCompletions) {
                            idleObservedCompletions = completedTasks.size
                            idleDeadlineNs = nowNs + graceNs
                        }
                        val waitNs = minOf(remainingNs, (idleDeadlineNs - nowNs).coerceAtLeast(1L))
                        gateCond.awaitNanos(waitNs)
                        val pendingAfterGrace = pendingEarlierTasksLocked(myRank)
                        if (!anyFailed.get() &&
                            !closed.get() &&
                            pendingAfterGrace.isNotEmpty() &&
                            runningTasks.isEmpty() &&
                            waitingByRank.isNotEmpty() &&
                            waitingByRank.firstKey() == myRank &&
                            completedTasks.size == idleObservedCompletions &&
                            System.nanoTime() >= idleDeadlineNs
                        ) {
                            forceReleasedRanks.add(myRank)
                            Logging.getLogger(RewindTaskOrderService::class.java).warn(
                                "[rewind] Task order gate idle-frontier released $taskPath before predecessors completed: $pendingAfterGrace"
                            )
                            val msg = "idle_frontier_release waiting for predecessors $pendingAfterGrace"
                            recordViolationLocked(taskPath, msg)
                            return TurnGateOutcome(enforced = false, orderFailure = msg, cleanFailure = cleanFailure)
                        }
                    } else {
                        idleDeadlineNs = 0L
                        gateCond.awaitNanos(minOf(remainingNs, 50_000_000L))
                    }
                }
                val pending = pendingEarlierTasksLocked(myRank)
                if (pending.isEmpty() && !anyFailed.get()) {
                    return TurnGateOutcome(enforced = cleanFailure == null, cleanFailure = cleanFailure)
                }
                val reason = when {
                    anyFailed.get() -> "aborted_due_to_failed_predecessor (pending=$pending)"
                    closed.get() -> "service_closed waiting for predecessors $pending"
                    else -> "predecessors did not complete cleanly (pending=$pending)"
                }
                recordViolationLocked(taskPath, reason)
                return TurnGateOutcome(enforced = false, orderFailure = reason, cleanFailure = cleanFailure)
            } catch (_: InterruptedException) {
                Thread.currentThread().interrupt()
                val pending = pendingEarlierTasksLocked(myRank)
                val msg = "interrupted waiting for predecessors $pending"
                recordViolationLocked(taskPath, msg)
                return TurnGateOutcome(enforced = false, orderFailure = msg, cleanFailure = cleanFailure)
            } finally {
                waitingByRank.remove(myRank, taskPath)
                runningTasks.add(taskPath)
            }
        }
    }

    private fun pendingEarlierTasksLocked(myRank: Int): List<String> {
        val hasPlan = plannedTasks.isNotEmpty()
        val missing = ArrayList<String>()
        for (idx in 0 until myRank) {
            val earlier = activeOrder[idx]
            if (hasPlan && earlier !in plannedTasks) {
                continue
            }
            if (earlier !in completedTasks) {
                missing.add(earlier)
            }
        }
        return missing
    }

    fun markTaskAborted(taskPath: String) {
        gateLock.withLock {
            runningTasks.remove(taskPath)
            gateCond.signalAll()
        }
    }

    fun markTaskFinished(taskPath: String, outcome: String = "Executed", failed: Boolean = false) {
        gateLock.withLock {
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
            gateCond.signalAll()
        }
    }

    override fun onFinish(event: FinishEvent) {
        if (event is TaskFinishEvent) {
            val taskPath = event.descriptor.taskPath
            val leafName = taskPath.substringAfterLast(':')
            if (leafName == RewindStaleOutputCleaner.CLEAN_TASK_NAME ||
                leafName == RewindOrderGateValidator.VALIDATE_TASK_NAME
            ) {
                return
            }
            val result = event.result
            if (result is TaskSuccessResult && (result.isUpToDate || result.isFromCache)) {
                sawUpToDateOrFromCache = true
            }
            val entry = formatTaskOrderEntry(taskPath, result.javaClass.simpleName)
            val outcome = entry.substringAfter('\t', "Unknown")
            val failed = result is TaskFailureResult
            markTaskFinished(taskPath, outcome = outcome, failed = failed)
            if (failed && seedLoggedOnFailure.compareAndSet(false, true)) {
                if (parameters.logSeedOnFailure.getOrElse(false)) {
                    val seedVal = parameters.seed.orNull ?: activeControl?.seed ?: 0L
                    Logging.getLogger(RewindTaskOrderService::class.java).lifecycle(
                        "[rewind] Task order seed: $seedVal (reproduce with -Prewind.taskOrderSeed=$seedVal)"
                    )
                }
            }
        }
    }

    internal companion object {
        internal const val ACTIVE_TASK_ORDER_MAGIC = "RWTO0001"
        internal const val ACTIVE_TASK_ORDER_VERSION = 1
        internal const val ACTIVE_TASK_ORDER_BIN_REL = ".rewind/active-task-order.bin"
        internal const val ACTIVE_TASK_ORDER_JSON_REL = ".rewind/active-task-order.json"
        internal const val ADJACENT_MUST_RUN_AFTER_THRESHOLD = 200

        internal data class ActiveTaskOrderControl(
            val seed: Long,
            val taskOrder: List<String>,
            val swapPair: Pair<String, String>? = null,
            val sourcePath: String? = null,
            val hasSeed: Boolean = false
        )

        internal data class ControlLoadOutcome(
            val control: ActiveTaskOrderControl? = null,
            val error: String? = null,
            val detail: String? = null
        )

        internal data class ForcedOrderConstraintRejection(
            val earlierTask: String,
            val laterTask: String,
            val reason: String
        ) {
            fun format(): String = "$earlierTask -> $laterTask ($reason)"
        }

        internal data class ReorderedTaskOrderResult(
            val orderedPaths: List<String>,
            val rejectedConstraints: List<ForcedOrderConstraintRejection> = emptyList()
        )

        internal data class ResolvedTaskOrderSpec(
            val resolvedOrder: List<String>,
            val unresolvedTokens: List<String>,
            val reason: String? = null
        )

        internal fun resolveConfiguredOrder(
            orderedTokens: List<String>,
            swapPair: Pair<String, String>?,
            plannedTasks: Set<String>,
            fromControlFile: Boolean,
            rawSwapPair: String? = null
        ): ResolvedTaskOrderSpec {
            if (!fromControlFile && !rawSwapPair.isNullOrBlank() && swapPair == null) {
                val rawTokens = parseTaskListProp(rawSwapPair).ifEmpty { listOf(rawSwapPair.trim()) }
                return ResolvedTaskOrderSpec(
                    resolvedOrder = emptyList(),
                    unresolvedTokens = rawTokens,
                    reason = "invalid_swap_task_pair"
                )
            }
            val isSwap = orderedTokens.isEmpty() && swapPair != null
            val rawTokens = when {
                orderedTokens.isNotEmpty() -> orderedTokens
                swapPair != null -> listOf(swapPair.first, swapPair.second)
                else -> return ResolvedTaskOrderSpec(emptyList(), emptyList(), null)
            }

            if (plannedTasks.isEmpty()) {
                val trimmedTokens = rawTokens.map { it.trim() }.filter { it.isNotEmpty() }
                val unqualified = trimmedTokens.filter { !it.startsWith(":") }
                if (unqualified.isNotEmpty()) {
                    return ResolvedTaskOrderSpec(
                        resolvedOrder = emptyList(),
                        unresolvedTokens = unqualified,
                        reason = "unresolvable_unqualified_tokens_without_planned_tasks"
                    )
                }
                if (isSwap && trimmedTokens.size == 2 && trimmedTokens[0] == trimmedTokens[1]) {
                    return ResolvedTaskOrderSpec(
                        resolvedOrder = emptyList(),
                        unresolvedTokens = listOf("${trimmedTokens[0]},${trimmedTokens[1]}"),
                        reason = "swap_pair_resolved_to_same_task"
                    )
                }
                return ResolvedTaskOrderSpec(
                    resolvedOrder = trimmedTokens,
                    unresolvedTokens = emptyList(),
                    reason = null
                )
            }

            val resolved = ArrayList<String>(rawTokens.size)
            val unresolved = ArrayList<String>()
            for (rawTok in rawTokens) {
                val tok = rawTok.trim()
                if (tok.isEmpty()) continue
                val match = resolveTaskPath(tok, plannedTasks)
                if (match != null) {
                    resolved.add(match)
                } else if (fromControlFile && tok.startsWith(":")) {
                    resolved.add(tok)
                } else {
                    unresolved.add(tok)
                }
            }
            if (unresolved.isNotEmpty()) {
                return ResolvedTaskOrderSpec(
                    resolvedOrder = emptyList(),
                    unresolvedTokens = unresolved,
                    reason = "unresolved_or_ambiguous_order_tokens"
                )
            }
            if (isSwap && resolved.size == 2 && resolved[0] == resolved[1]) {
                return ResolvedTaskOrderSpec(
                    resolvedOrder = emptyList(),
                    unresolvedTokens = listOf("${resolved[0]},${resolved[1]}"),
                    reason = "swap_pair_resolved_to_same_task"
                )
            }
            return ResolvedTaskOrderSpec(
                resolvedOrder = resolved,
                unresolvedTokens = emptyList(),
                reason = null
            )
        }

        internal fun encodeActiveTaskOrderBin(seed: Long, taskOrder: List<String>): ByteArray {
            val encodedPaths = taskOrder.map { it.toByteArray(StandardCharsets.UTF_8) }
            val bodyBytes = encodedPaths.sumOf { 4 + it.size }
            val totalBytes = 8 + 4 + 4 + 8 + 4 + bodyBytes
            val buf = ByteBuffer.allocate(totalBytes).order(ByteOrder.LITTLE_ENDIAN)
            buf.put(ACTIVE_TASK_ORDER_MAGIC.toByteArray(StandardCharsets.US_ASCII))
            buf.putInt(ACTIVE_TASK_ORDER_VERSION)
            buf.putInt(0)
            buf.putLong(seed)
            buf.putInt(encodedPaths.size)
            for (pathBytes in encodedPaths) {
                buf.putInt(pathBytes.size)
                buf.put(pathBytes)
            }
            return buf.array()
        }

        internal fun decodeActiveTaskOrderBin(bytes: ByteArray): ActiveTaskOrderControl {
            if (bytes.size < 28) {
                throw IllegalArgumentException("Active task order binary too short: ${bytes.size} bytes")
            }
            val magic = String(bytes, 0, 8, StandardCharsets.US_ASCII)
            if (magic != ACTIVE_TASK_ORDER_MAGIC) {
                throw IllegalArgumentException("Invalid active task order magic: '$magic'")
            }
            val buf = ByteBuffer.wrap(bytes).order(ByteOrder.LITTLE_ENDIAN)
            buf.position(8)
            val version = buf.getInt()
            if (version != ACTIVE_TASK_ORDER_VERSION) {
                throw IllegalArgumentException("Unsupported active task order version: $version")
            }
            buf.getInt() // reserved flags
            val seed = buf.getLong()
            val count = buf.getInt()
            if (count < 0 || count > 1_000_000) {
                throw IllegalArgumentException("Invalid task count in active task order binary: $count")
            }
            val tasks = ArrayList<String>(count)
            for (i in 0 until count) {
                if (buf.remaining() < 4) {
                    throw IllegalArgumentException("Truncated task length at index $i")
                }
                val len = buf.getInt()
                if (len < 0 || len > buf.remaining()) {
                    throw IllegalArgumentException("Invalid task string length $len at index $i")
                }
                val strBytes = ByteArray(len)
                buf.get(strBytes)
                tasks.add(decodeStrictUtf8(strBytes))
            }
            if (buf.hasRemaining()) {
                throw IllegalArgumentException(
                    "Unexpected trailing ${buf.remaining()} byte(s) in active task order binary"
                )
            }
            return ActiveTaskOrderControl(seed = seed, taskOrder = tasks, hasSeed = seed != 0L)
        }

        internal fun decodeStrictUtf8(bytes: ByteArray): String {
            val decoder = StandardCharsets.UTF_8.newDecoder()
                .onMalformedInput(CodingErrorAction.REPORT)
                .onUnmappableCharacter(CodingErrorAction.REPORT)
            return decoder.decode(ByteBuffer.wrap(bytes)).toString()
        }

        internal fun readActiveTaskOrderControlOutcome(
            projectDir: File,
            overridePath: String? = null,
            explicitControlRequested: Boolean = false
        ): ControlLoadOutcome {
            val explicitFile = overridePath
                ?.trim()
                ?.takeIf { it.isNotEmpty() }
                ?.let { raw ->
                    val f = File(raw)
                    if (f.isAbsolute) f else File(projectDir, raw)
                }
            if (explicitFile != null) {
                if (!explicitFile.isFile) {
                    return ControlLoadOutcome(
                        error = "missing_control_file",
                        detail = "explicitly requested control file does not exist: ${explicitFile.absolutePath}"
                    )
                }
                if (explicitFile.length() == 0L) {
                    return ControlLoadOutcome(
                        error = "empty_control_file",
                        detail = "explicitly requested control file is empty: ${explicitFile.absolutePath}"
                    )
                }
                return runCatching { decodeControlFile(explicitFile) }.fold(
                    onSuccess = { ControlLoadOutcome(control = it) },
                    onFailure = { ex ->
                        ControlLoadOutcome(
                            error = "invalid_control_file",
                            detail = "malformed or unsupported control file '${explicitFile.absolutePath}': " +
                                (ex.message ?: ex.javaClass.simpleName)
                        )
                    }
                )
            }
            if (explicitControlRequested) {
                return ControlLoadOutcome(
                    error = "missing_control_file",
                    detail = "controlFileExplicit set without controlFilePath"
                )
            }
            val binFile = File(projectDir, ACTIVE_TASK_ORDER_BIN_REL)
            if (binFile.exists()) {
                if (!binFile.isFile || binFile.length() == 0L) {
                    return ControlLoadOutcome(
                        error = "empty_control_file",
                        detail = "control file is empty or unreadable: ${binFile.absolutePath}"
                    )
                }
                return runCatching { decodeControlFile(binFile) }.fold(
                    onSuccess = { ControlLoadOutcome(control = it) },
                    onFailure = { ex ->
                        ControlLoadOutcome(
                            error = "invalid_control_file",
                            detail = "malformed or unsupported control file '${binFile.absolutePath}': " +
                                (ex.message ?: ex.javaClass.simpleName)
                        )
                    }
                )
            }
            val jsonFile = File(projectDir, ACTIVE_TASK_ORDER_JSON_REL)
            if (jsonFile.exists()) {
                if (!jsonFile.isFile || jsonFile.length() == 0L) {
                    return ControlLoadOutcome(
                        error = "empty_control_file",
                        detail = "control file is empty or unreadable: ${jsonFile.absolutePath}"
                    )
                }
                return runCatching { decodeControlFile(jsonFile) }.fold(
                    onSuccess = { ControlLoadOutcome(control = it) },
                    onFailure = { ex ->
                        ControlLoadOutcome(
                            error = "invalid_control_file",
                            detail = "malformed or unsupported control file '${jsonFile.absolutePath}': " +
                                (ex.message ?: ex.javaClass.simpleName)
                        )
                    }
                )
            }
            return ControlLoadOutcome()
        }

        internal fun readActiveTaskOrderControl(
            projectDir: File,
            overridePath: String? = null
        ): ActiveTaskOrderControl? {
            val explicitFile = overridePath
                ?.trim()
                ?.takeIf { it.isNotEmpty() }
                ?.let { raw ->
                    val f = File(raw)
                    if (f.isAbsolute) f else File(projectDir, raw)
                }
            if (explicitFile != null) {
                return if (explicitFile.isFile) decodeControlFile(explicitFile) else null
            }
            val binFile = File(projectDir, ACTIVE_TASK_ORDER_BIN_REL)
            if (binFile.isFile) {
                return decodeControlFile(binFile)
            }
            val jsonFile = File(projectDir, ACTIVE_TASK_ORDER_JSON_REL)
            if (jsonFile.isFile) {
                return decodeControlFile(jsonFile)
            }
            return null
        }

        internal fun decodeJsonControlMap(text: String): ActiveTaskOrderControl {
            val parsed = RewindJson.parse(text)
            val obj = parsed as? Map<*, *>
                ?: throw IllegalArgumentException("Active task order JSON root must be an object")
            val hasSeedKey = obj.containsKey("seed")
            val rawSeed = obj["seed"]
            if (hasSeedKey) {
                if (rawSeed !is Number) {
                    throw IllegalArgumentException("Invalid 'seed' in active task order JSON")
                }
                if (rawSeed is Double && (!rawSeed.isFinite() || rawSeed != rawSeed.toLong().toDouble())) {
                    throw IllegalArgumentException("Invalid non-integer 'seed' in active task order JSON")
                }
                if (rawSeed is Float && (!rawSeed.isFinite() || rawSeed != rawSeed.toLong().toFloat())) {
                    throw IllegalArgumentException("Invalid non-integer 'seed' in active task order JSON")
                }
            }
            val seed = (rawSeed as? Number)?.toLong() ?: 0L
            val rawOrder = if (obj.containsKey("order")) obj["order"] else obj["taskOrder"]
            val order = if (rawOrder != null) {
                val list = rawOrder as? List<*>
                    ?: throw IllegalArgumentException("Invalid 'order' array in active task order JSON")
                list.map { item ->
                    val str = item as? String
                        ?: throw IllegalArgumentException("Non-string task entry in active task order JSON")
                    if (str.isBlank()) {
                        throw IllegalArgumentException("Blank task entry in active task order JSON")
                    }
                    str
                }
            } else {
                emptyList()
            }
            val rawSwap = obj["swapPair"]
            val swapPair = if (rawSwap != null) {
                val list = rawSwap as? List<*>
                    ?: throw IllegalArgumentException("Invalid 'swapPair' array in active task order JSON")
                if (list.size != 2 || list.any { it !is String || it.isBlank() } || list[0] == list[1]) {
                    throw IllegalArgumentException("Invalid 'swapPair' entries in active task order JSON")
                }
                (list[0] as String) to (list[1] as String)
            } else {
                null
            }
            if (!hasSeedKey && order.isEmpty() && swapPair == null) {
                throw IllegalArgumentException(
                    "Active task order JSON must specify a non-empty 'order', 'swapPair', or 'seed'"
                )
            }
            return ActiveTaskOrderControl(
                seed = seed,
                taskOrder = order,
                swapPair = swapPair,
                hasSeed = hasSeedKey
            )
        }

        private fun decodeControlFile(file: File): ActiveTaskOrderControl {
            val bytes = file.readBytes()
            if (bytes.isEmpty()) {
                throw IllegalArgumentException("Active task order control file is empty: ${file.absolutePath}")
            }
            val hasRwtoPrefix = bytes.size >= 4 &&
                bytes[0] == 'R'.code.toByte() &&
                bytes[1] == 'W'.code.toByte() &&
                bytes[2] == 'T'.code.toByte() &&
                bytes[3] == 'O'.code.toByte()
            if (hasRwtoPrefix || file.name.endsWith(".bin", ignoreCase = true)) {
                val ctrl = decodeActiveTaskOrderBin(bytes).copy(sourcePath = file.absolutePath)
                if (ctrl.taskOrder.isEmpty() && ctrl.swapPair == null && !ctrl.hasSeed && ctrl.seed == 0L) {
                    throw IllegalArgumentException(
                        "Binary active task order control file has empty order and no seed: ${file.absolutePath}"
                    )
                }
                return ctrl
            }
            val text = decodeStrictUtf8(bytes)
            val trimmed = text.trimStart()
            if (file.name.endsWith(".txt", ignoreCase = true) && !trimmed.startsWith("{") && !trimmed.startsWith("[")) {
                val isoOutcome = RewindIsolatedOrderGateService.readControlFileOutcome(file)
                val spec = isoOutcome.spec
                    ?: throw IllegalArgumentException(isoOutcome.error ?: "Invalid text control file: ${file.absolutePath}")
                return ActiveTaskOrderControl(
                    seed = spec.seed,
                    taskOrder = spec.orderedTasks,
                    swapPair = spec.swapTaskPair,
                    sourcePath = file.absolutePath,
                    hasSeed = isoOutcome.hasExplicitSeed
                )
            }
            return decodeJsonControlMap(text).copy(sourcePath = file.absolutePath)
        }

        internal fun formatTaskOrderEntry(taskPath: String, resultClassSimpleName: String): String {
            val result = resultClassSimpleName
                .removePrefix("DefaultTask")
                .removeSuffix("Result")
                .ifEmpty { "Unknown" }
            return "$taskPath\t$result"
        }

        internal fun parseTaskListProp(raw: String?): List<String> {
            if (raw.isNullOrBlank()) return emptyList()
            return raw.split(',')
                .map { it.trim() }
                .filter { it.isNotEmpty() }
        }

        internal fun parseSwapTaskPairProp(raw: String?): Pair<String, String>? {
            val tokens = parseTaskListProp(raw)
            if (tokens.size != 2 || tokens[0] == tokens[1]) return null
            return tokens[0] to tokens[1]
        }

        internal fun resolveTaskPath(token: String, availablePaths: Set<String>): String? {
            val trimmed = token.trim()
            if (trimmed.isEmpty()) return null
            if (trimmed in availablePaths) return trimmed
            val normalized = if (trimmed.startsWith(":")) trimmed else ":$trimmed"
            if (normalized in availablePaths) return normalized
            if (!trimmed.contains(':')) {
                val suffix = ":$trimmed"
                val matches = availablePaths.filter { it.endsWith(suffix) }
                if (matches.size == 1) return matches[0]
            }
            return null
        }

        internal fun reachesTask(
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
                for (pred in predecessors[cur].orEmpty()) {
                    if (pred == target) return true
                    stack.add(pred)
                }
            }
            return false
        }

        /**
         * Collects direct predecessor task paths from [task] (`taskDependencies`, `inputs`,
         * `AbstractCompile`/`Test` classpath, `mustRunAfter`). When `taskDependencies.getDependencies`
         * fails in `projectsEvaluated` (for example on `Javadoc` tasks whose classpath touches a
         * `Configuration` without holding the project state lock), falls back to resolving
         * `task.dependsOn` entries individually so explicit `dependsOn` edges are never lost.
         */
        internal fun collectTaskPredecessorPaths(
            task: org.gradle.api.Task,
            byPath: Map<String, org.gradle.api.Task>
        ): Set<String> {
            val out = linkedSetOf<String>()
            val deps = runCatching { task.taskDependencies.getDependencies(task) }.getOrNull()
            if (deps != null) {
                for (d in deps) {
                    if (d.path != task.path && d.path in byPath) {
                        out.add(d.path)
                    }
                }
            } else {
                collectRawDepEntries(
                    task,
                    task.dependsOn,
                    byPath,
                    out,
                    Collections.newSetFromMap(java.util.IdentityHashMap())
                )
            }
            val inputDeps = runCatching { task.inputs.files.buildDependencies.getDependencies(task) }
                .getOrDefault(emptySet())
            val compileDeps = when (task) {
                is org.gradle.api.tasks.compile.AbstractCompile ->
                    runCatching { task.classpath.buildDependencies.getDependencies(task) }.getOrDefault(emptySet())
                is org.gradle.api.tasks.testing.Test ->
                    runCatching { task.classpath.buildDependencies.getDependencies(task) }.getOrDefault(emptySet())
                else -> emptySet()
            }
            val mra = runCatching { task.mustRunAfter.getDependencies(task) }.getOrDefault(emptySet())
            for (d in inputDeps + compileDeps + mra) {
                if (d.path != task.path && d.path in byPath) {
                    out.add(d.path)
                }
            }
            return out
        }

        private fun collectRawDepEntries(
            owner: org.gradle.api.Task,
            raw: Any?,
            byPath: Map<String, org.gradle.api.Task>,
            out: MutableSet<String>,
            visited: MutableSet<Any>
        ) {
            if (raw == null || !visited.add(raw)) return
            when (raw) {
                is org.gradle.api.Task -> {
                    if (raw.path != owner.path && raw.path in byPath) {
                        out.add(raw.path)
                    }
                }
                is org.gradle.api.tasks.TaskProvider<*> -> {
                    val projPath = owner.project.path
                    val candidatePath = if (projPath == ":") ":${raw.name}" else "$projPath:${raw.name}"
                    if (candidatePath != owner.path && candidatePath in byPath) {
                        out.add(candidatePath)
                    } else {
                        val resolved = runCatching { raw.get() }.getOrNull()
                        if (resolved != null && resolved.path != owner.path && resolved.path in byPath) {
                            out.add(resolved.path)
                        }
                    }
                }
                is CharSequence -> {
                    val token = raw.toString().trim()
                    if (token.isNotEmpty()) {
                        val projPath = owner.project.path
                        val candidatePath = when {
                            token.startsWith(":") -> token
                            token.contains(':') -> ":$token"
                            projPath == ":" -> ":$token"
                            else -> "$projPath:$token"
                        }
                        if (candidatePath != owner.path && candidatePath in byPath) {
                            out.add(candidatePath)
                        }
                    }
                }
                is org.gradle.api.tasks.TaskDependency -> {
                    val resolved = runCatching { raw.getDependencies(owner) }.getOrNull() ?: return
                    for (d in resolved) {
                        if (d.path != owner.path && d.path in byPath) {
                            out.add(d.path)
                        }
                    }
                }
                is org.gradle.api.Buildable -> {
                    val resolved = runCatching { raw.buildDependencies.getDependencies(owner) }.getOrNull() ?: return
                    for (d in resolved) {
                        if (d.path != owner.path && d.path in byPath) {
                            out.add(d.path)
                        }
                    }
                }
                is org.gradle.api.provider.Provider<*> -> {
                    val resolved = runCatching { raw.orNull }.getOrNull()
                    if (resolved != null) {
                        collectRawDepEntries(owner, resolved, byPath, out, visited)
                    }
                }
                is java.util.concurrent.Callable<*> -> {
                    val resolved = runCatching { raw.call() }.getOrNull()
                    if (resolved != null) {
                        collectRawDepEntries(owner, resolved, byPath, out, visited)
                    }
                }
                is Function0<*> -> {
                    val resolved = runCatching { raw.invoke() }.getOrNull()
                    if (resolved != null) {
                        collectRawDepEntries(owner, resolved, byPath, out, visited)
                    }
                }
                is Iterable<*> -> {
                    for (elem in raw) {
                        collectRawDepEntries(owner, elem, byPath, out, visited)
                    }
                }
                is Array<*> -> {
                    for (elem in raw) {
                        collectRawDepEntries(owner, elem, byPath, out, visited)
                    }
                }
            }
        }

        /**
         * Records `finalizedBy` ordering edges (`task -> finalizer`, meaning `task` precedes
         * `finalizer` in execution order) into [predecessors] without introducing cycles.
         */
        internal fun addFinalizedByPredecessors(
            predecessors: MutableMap<String, MutableSet<String>>,
            finalizedByByTask: Map<String, Collection<String>>
        ) {
            if (finalizedByByTask.isEmpty()) return
            for (taskPath in finalizedByByTask.keys.sorted()) {
                val finalizers = finalizedByByTask[taskPath].orEmpty()
                for (finalizerPath in finalizers.sorted()) {
                    if (finalizerPath == taskPath) continue
                    if (!reachesTask(predecessors, taskPath, finalizerPath)) {
                        predecessors.getOrPut(finalizerPath) { linkedSetOf() }.add(taskPath)
                    }
                }
            }
        }

        /**
         * Emits `prev -> next` `mustRunAfter` pairs along [orderedPaths] while maintaining a
         * working predecessor graph so cycle-creating edges and already-enforced edges
         * (including `dependsOn`, `mustRunAfter`, and `finalizedBy`) are skipped.
         *
         * Above [ADJACENT_MUST_RUN_AFTER_THRESHOLD], emits adjacent O(N) edges instead of O(N^2)
         * all-pairs edges so large builds retain the complete topological order without quadratic blowup.
         */
        internal fun synthesizeSafeMustRunAfterPairs(
            orderedPaths: List<String>,
            basePredecessors: Map<String, Set<String>>,
            onAddMustRunAfter: (prevPath: String, nextPath: String) -> Unit
        ) {
            if (orderedPaths.size <= 1) return
            if (orderedPaths.size > ADJACENT_MUST_RUN_AFTER_THRESHOLD) {
                synthesizeAdjacentMustRunAfterPairs(orderedPaths, basePredecessors, onAddMustRunAfter)
                return
            }
            val effectivePredecessors = HashMap<String, MutableSet<String>>(basePredecessors.size + orderedPaths.size)
            for ((node, preds) in basePredecessors) {
                effectivePredecessors[node] = LinkedHashSet(preds)
            }
            for (path in orderedPaths) {
                effectivePredecessors.computeIfAbsent(path) { linkedSetOf() }
            }

            for (i in 0 until orderedPaths.size) {
                val prevPath = orderedPaths[i]
                for (j in (i + 1) until orderedPaths.size) {
                    val nextPath = orderedPaths[j]
                    if (prevPath == nextPath) continue
                    if (reachesTask(effectivePredecessors, prevPath, nextPath) ||
                        reachesTask(effectivePredecessors, nextPath, prevPath)
                    ) {
                        continue
                    }
                    onAddMustRunAfter(prevPath, nextPath)
                    effectivePredecessors.getOrPut(nextPath) { linkedSetOf() }.add(prevPath)
                }
            }
        }

        private fun synthesizeAdjacentMustRunAfterPairs(
            orderedPaths: List<String>,
            basePredecessors: Map<String, Set<String>>,
            onAddMustRunAfter: (prevPath: String, nextPath: String) -> Unit
        ) {
            val deduped = orderedPaths.distinct()
            if (deduped.size <= 1) return

            val posByPath = HashMap<String, Int>(deduped.size)
            deduped.forEachIndexed { idx, path -> posByPath[path] = idx }

            if (isTopologicallyConsistent(deduped, posByPath, basePredecessors)) {
                for (i in 0 until deduped.size - 1) {
                    val prevPath = deduped[i]
                    val nextPath = deduped[i + 1]
                    if (prevPath in basePredecessors[nextPath].orEmpty()) {
                        continue
                    }
                    onAddMustRunAfter(prevPath, nextPath)
                }
                return
            }

            val effectivePredecessors = HashMap<String, MutableSet<String>>(basePredecessors.size + deduped.size)
            for ((node, preds) in basePredecessors) {
                effectivePredecessors[node] = LinkedHashSet(preds)
            }
            for (path in deduped) {
                effectivePredecessors.computeIfAbsent(path) { linkedSetOf() }
            }
            for (i in 0 until deduped.size - 1) {
                val prevPath = deduped[i]
                val nextPath = deduped[i + 1]
                if (prevPath == nextPath) continue
                if (reachesTask(effectivePredecessors, prevPath, nextPath) ||
                    reachesTask(effectivePredecessors, nextPath, prevPath)
                ) {
                    continue
                }
                onAddMustRunAfter(prevPath, nextPath)
                effectivePredecessors.getOrPut(nextPath) { linkedSetOf() }.add(prevPath)
            }
        }

        private fun isTopologicallyConsistent(
            orderedPaths: List<String>,
            posByPath: Map<String, Int>,
            basePredecessors: Map<String, Set<String>>
        ): Boolean {
            val color = HashMap<String, Int>(basePredecessors.size + orderedPaths.size)
            val maxStrictAncestorPos = HashMap<String, Int>(basePredecessors.size + orderedPaths.size)
            class Frame(val node: String, val iter: Iterator<String>)
            val stack = ArrayDeque<Frame>()

            for (start in orderedPaths) {
                if ((color[start] ?: 0) != 0) continue
                color[start] = 1
                stack.addLast(Frame(start, basePredecessors[start].orEmpty().iterator()))
                while (stack.isNotEmpty()) {
                    val top = stack.last()
                    if (top.iter.hasNext()) {
                        val pred = top.iter.next()
                        if (pred == top.node) continue
                        when (color[pred] ?: 0) {
                            1 -> return false
                            0 -> {
                                color[pred] = 1
                                stack.addLast(Frame(pred, basePredecessors[pred].orEmpty().iterator()))
                            }
                        }
                    } else {
                        stack.removeLast()
                        var best = -1
                        for (pred in basePredecessors[top.node].orEmpty()) {
                            if (pred == top.node) continue
                            val predPos = posByPath[pred] ?: -1
                            if (predPos > best) best = predPos
                            val predAncPos = maxStrictAncestorPos[pred] ?: -1
                            if (predAncPos > best) best = predAncPos
                        }
                        maxStrictAncestorPos[top.node] = best
                        color[top.node] = 2
                        val myPos = posByPath[top.node]
                        if (myPos != null && best >= myPos) {
                            return false
                        }
                    }
                }
            }
            return true
        }

        internal fun reorderWithForceTaskOrder(
            baseOrder: List<String>,
            forcedOrder: List<String>,
            predecessors: Map<String, Set<String>>
        ): List<String> = reorderWithForceTaskOrderDetailed(baseOrder, forcedOrder, predecessors).orderedPaths

        internal fun reorderWithForceTaskOrderDetailed(
            baseOrder: List<String>,
            forcedOrder: List<String>,
            predecessors: Map<String, Set<String>>
        ): ReorderedTaskOrderResult {
            if (baseOrder.size <= 1) return ReorderedTaskOrderResult(baseOrder)
            val baseSet = baseOrder.toHashSet()
            val effectiveForced = forcedOrder.filter { it in baseSet }.distinct()
            if (effectiveForced.size <= 1) return ReorderedTaskOrderResult(baseOrder)

            val augPredecessors = HashMap<String, MutableSet<String>>(baseOrder.size)
            for (t in baseOrder) {
                val predsInBase = linkedSetOf<String>()
                val visited = HashSet<String>()
                val stack = ArrayDeque<String>()
                stack.add(t)
                while (stack.isNotEmpty()) {
                    val cur = stack.removeLast()
                    if (!visited.add(cur)) continue
                    for (pred in predecessors[cur].orEmpty()) {
                        if (pred != t && pred in baseSet) {
                            predsInBase.add(pred)
                        }
                        stack.add(pred)
                    }
                }
                augPredecessors[t] = predsInBase
            }
            val hardPredecessors = augPredecessors.mapValues { it.value.toSet() }
            val rejectedConstraints = ArrayList<ForcedOrderConstraintRejection>()

            for (i in 0 until effectiveForced.size - 1) {
                val u = effectiveForced[i]
                val v = effectiveForced[i + 1]
                if (u != v) {
                    if (!reachesTask(augPredecessors, u, v)) {
                        augPredecessors.getValue(v).add(u)
                    } else {
                        val reason = if (reachesTask(hardPredecessors, u, v)) {
                            "contradicts hard task dependency ($v -> ... -> $u)"
                        } else {
                            "contradicts prior constraint/dependency ($v -> ... -> $u)"
                        }
                        rejectedConstraints.add(ForcedOrderConstraintRejection(u, v, reason))
                    }
                }
            }

            val baseIndex = HashMap<String, Int>(baseOrder.size)
            baseOrder.forEachIndexed { idx, path -> baseIndex[path] = idx }

            val inDegree = HashMap<String, Int>(baseOrder.size)
            val dependents = HashMap<String, MutableList<String>>(baseOrder.size)
            for (t in baseOrder) {
                dependents[t] = mutableListOf()
            }
            for ((node, preds) in augPredecessors) {
                inDegree[node] = preds.size
                for (p in preds) {
                    dependents.getValue(p).add(node)
                }
            }

            val ready = java.util.PriorityQueue<String>(Comparator { a, b ->
                baseIndex.getValue(a).compareTo(baseIndex.getValue(b))
            })
            for (t in baseOrder) {
                if (inDegree.getValue(t) == 0) {
                    ready.add(t)
                }
            }

            val result = ArrayList<String>(baseOrder.size)
            while (ready.isNotEmpty()) {
                val cur = ready.poll()
                result.add(cur)
                for (dep in dependents.getValue(cur)) {
                    val nextDeg = inDegree.getValue(dep) - 1
                    inDegree[dep] = nextDeg
                    if (nextDeg == 0) {
                        ready.add(dep)
                    }
                }
            }
            if (result.size < baseOrder.size) {
                val seen = result.toHashSet()
                for (t in baseOrder) {
                    if (seen.add(t)) {
                        result.add(t)
                    }
                }
            }
            return ReorderedTaskOrderResult(result, rejectedConstraints)
        }

        internal fun reorderWithSwapTaskPair(
            baseOrder: List<String>,
            firstTask: String,
            secondTask: String,
            predecessors: Map<String, Set<String>>
        ): List<String> = reorderWithSwapTaskPairDetailed(baseOrder, firstTask, secondTask, predecessors).orderedPaths

        internal fun reorderWithSwapTaskPairDetailed(
            baseOrder: List<String>,
            firstTask: String,
            secondTask: String,
            predecessors: Map<String, Set<String>>
        ): ReorderedTaskOrderResult {
            if (firstTask == secondTask) return ReorderedTaskOrderResult(baseOrder)
            val idxFirst = baseOrder.indexOf(firstTask)
            val idxSecond = baseOrder.indexOf(secondTask)
            if (idxFirst < 0 || idxSecond < 0) return ReorderedTaskOrderResult(baseOrder)
            if (reachesTask(predecessors, firstTask, secondTask)) {
                return reorderWithForceTaskOrderDetailed(baseOrder, listOf(firstTask, secondTask), predecessors)
            }

            val others = baseOrder.filter { it != firstTask && it != secondTask }
            val ancestorsOfPair = others.filterTo(HashSet()) { o ->
                reachesTask(predecessors, firstTask, o) || reachesTask(predecessors, secondTask, o)
            }
            val descendantsOfPair = others.filterTo(HashSet()) { o ->
                reachesTask(predecessors, o, firstTask) || reachesTask(predecessors, o, secondTask)
            }
            val minSlot = others.indexOfLast { it in ancestorsOfPair } + 1
            val maxSlotRaw = others.indexOfFirst { it in descendantsOfPair }
            val maxSlot = if (maxSlotRaw < 0) others.size else maxSlotRaw
            if (minSlot > maxSlot) {
                return reorderWithForceTaskOrderDetailed(baseOrder, listOf(firstTask, secondTask), predecessors)
            }

            val preferredSlot = minOf(idxFirst, idxSecond).coerceIn(minSlot, maxSlot)
            val out = ArrayList<String>(baseOrder.size)
            out.addAll(others.subList(0, preferredSlot))
            out.add(firstTask)
            out.add(secondTask)
            out.addAll(others.subList(preferredSlot, others.size))
            return ReorderedTaskOrderResult(out)
        }

        /**
         * Verifies that every executed task in [plannedOrder] that appears in [observedPaths]
         * completed in the relative order specified by [plannedOrder].
         */
        internal fun findCompletionOrderViolations(
            plannedOrder: List<String>,
            observedPaths: List<String>
        ): List<String> {
            if (plannedOrder.size <= 1 || observedPaths.isEmpty()) return emptyList()
            val observedIndex = HashMap<String, Int>(observedPaths.size)
            observedPaths.forEachIndexed { idx, path ->
                observedIndex.putIfAbsent(path, idx)
            }
            val activePlanned = plannedOrder.distinct().filter { it in observedIndex }
            if (activePlanned.size <= 1) return emptyList()
            val violations = ArrayList<String>()
            for (i in 0 until activePlanned.size - 1) {
                val earlier = activePlanned[i]
                val later = activePlanned[i + 1]
                if (observedIndex.getValue(later) < observedIndex.getValue(earlier)) {
                    violations.add("$earlier -> $later (observed $later before $earlier)")
                }
            }
            return violations
        }
    }

    override fun close() {
        val ctrl: ActiveTaskOrderControl?
        val resolvedActiveOrder: List<String>
        val ctrlResError: String?
        val recordedViolations: List<String>
        val recordedEnforced: Boolean
        val recordedReason: String?
        val missingPlannedTasks: List<String>
        val explicitParamUnresolvedReason: String?
        val explicitParamUnresolvedTokens: List<String>
        val observedPaths: List<String>
        val executedSnapshot: List<String>
        gateLock.withLock {
            ensurePlannedLoadedLocked()
            ensureControlLoadedLocked()
            closed.set(true)
            gateCond.signalAll()
            ctrl = activeControl
            resolvedActiveOrder = activeOrder.toList()
            ctrlResError = controlResolutionError
            recordedViolations = orderViolations.toList()
            recordedEnforced = orderEnforced
            recordedReason = notEnforcedReason
            missingPlannedTasks = missingPlannedOrderTasksLocked()
            observedPaths = executedOrder.toList()
            val candidateTasks = if (plannedTasks.isNotEmpty()) plannedTasks else observedPaths.toSet()
            val (explicitReason, explicitUnresolved) = validateExplicitOrderParamsLocked(candidateTasks)
            explicitParamUnresolvedReason = explicitReason
            explicitParamUnresolvedTokens = explicitUnresolved
            executedSnapshot = executedOrder.map { tp -> "$tp\t${executedOutcomes[tp] ?: "Executed"}" }
        }

        val out = parameters.outputFile.asFile.get()
        out.parentFile.mkdirs()
        val seedVal = parameters.seed.orNull ?: ctrl?.seed ?: 0L
        val swapVal = parameters.swapTaskPair.orNull?.trim()?.takeIf { it.isNotEmpty() }
        val forceVal = parameters.forceTaskOrder.orNull?.trim()?.takeIf { it.isNotEmpty() }

        val cleanToken = parameters.cleanedStaleOutputsToken.orNull?.trim()?.takeIf { it.isNotEmpty() }
        val cleanSkippedNotRerun = cleanToken?.let { RewindStaleOutputCleaner.takeSkippedNotRerun(it) } == true
        val cleanedCount = cleanToken?.let { RewindStaleOutputCleaner.takeCleanedCount(it) }
        val cleanUnperformedReason = cleanToken?.let { RewindStaleOutputCleaner.takeUnperformedReason(it) }
        val cleanIncompleteReason = cleanToken?.let { RewindStaleOutputCleaner.takeIncompleteReason(it) }
        val cleanExpected = parameters.cleanStaleOutputsExpected.getOrElse(false)
        val effectiveCleanUnperformed = when {
            cleanSkippedNotRerun -> null
            cleanUnperformedReason != null -> cleanUnperformedReason
            cleanExpected && cleanIncompleteReason == null && cleanedCount == null -> {
                if (sawUpToDateOrFromCache) {
                    Logging.getLogger(RewindTaskOrderService::class.java).lifecycle(
                        "[rewind] cleanStaleOutputs: skipped because --rerun-tasks is not set " +
                            "(deleting outputs without it would silently force tasks to re-execute)"
                    )
                    null
                } else {
                    "cleanup_not_executed"
                }
            }
            else -> null
        }

        val allViolations = ArrayList(recordedViolations)
        var finalEnforced = recordedEnforced
        var finalReason = recordedReason

        if (effectiveCleanUnperformed != null) {
            finalEnforced = false
            finalReason = finalReason ?: "clean_stale_outputs_unperformed:$effectiveCleanUnperformed"
            allViolations.add("cleanStaleOutputs: unperformed ($effectiveCleanUnperformed)")
        } else if (cleanIncompleteReason != null) {
            finalEnforced = false
            finalReason = finalReason ?: "clean_stale_outputs_incomplete:$cleanIncompleteReason"
            allViolations.add("cleanStaleOutputs: incomplete ($cleanIncompleteReason)")
        }

        if (ctrlResError != null) {
            finalEnforced = false
            finalReason = finalReason ?: ctrlResError
        }

        val rejectedConstraints = (rejectedControlConstraints + parameters.rejectedOrderConstraints.getOrElse(emptyList())).distinct()
        if (rejectedConstraints.isNotEmpty()) {
            finalEnforced = false
            finalReason = finalReason ?: "conflicting_forced_task_order"
            for (c in rejectedConstraints) {
                allViolations.add(
                    "forcedOrderConstraint: rejected forced-order constraint contradicting hard task dependency: $c"
                )
            }
        }

        val unresolvedTokens = (parameters.unresolvedOrderTokens.getOrElse(emptyList()) + explicitParamUnresolvedTokens).distinct()
        if (unresolvedTokens.isNotEmpty()) {
            finalEnforced = false
            finalReason = finalReason ?: (explicitParamUnresolvedReason ?: "unresolved_order_tokens")
            allViolations.add("unresolvedOrderTokens: ${unresolvedTokens.joinToString(", ")}")
        }

        val plannedOrder = parameters.plannedTaskOrder.getOrElse(emptyList())
        val plannedComputed = parameters.plannedOrderComputed.getOrElse(false)
        val controlRequested = parameters.taskOrderControlRequested.getOrElse(false)
        if (controlRequested && ctrl == null && !plannedComputed) {
            finalEnforced = false
            finalReason = finalReason ?: "missing_task_order_control"
            allViolations.add("taskOrderControl: no active control file or planned order available")
        }

        if (missingPlannedTasks.isNotEmpty()) {
            finalEnforced = false
            finalReason = finalReason ?: "incomplete_planned_task_order"
            allViolations.add(
                "plannedOrder: missing scheduled orderable task(s): ${missingPlannedTasks.joinToString(", ")}"
            )
        }

        val expectedOrder = when {
            resolvedActiveOrder.isNotEmpty() -> resolvedActiveOrder
            ctrl != null && ctrl.taskOrder.isNotEmpty() -> ctrl.taskOrder
            plannedComputed && plannedOrder.isNotEmpty() -> plannedOrder
            else -> emptyList()
        }

        if (observedPaths.isEmpty()) {
            finalEnforced = false
            finalReason = finalReason ?: "no_executed_tasks_recorded"
            allViolations.add("executedTasks: no tasks executed or recorded to verify order")
        } else if (expectedOrder.isNotEmpty()) {
            val mismatches = findCompletionOrderViolations(expectedOrder, observedPaths)
            if (mismatches.isNotEmpty()) {
                finalEnforced = false
                finalReason = finalReason ?: "observed_completion_order_mismatch"
                allViolations.addAll(mismatches)
            }
        }

        val dedupedViolations = allViolations.distinct()
        if (dedupedViolations.isNotEmpty()) {
            finalEnforced = false
        }

        val lines = buildList {
            add("# rewind task order seed=$seedVal")
            if (swapVal != null) {
                add("# rewind swapTaskPair=$swapVal")
            }
            if (forceVal != null) {
                add("# rewind forceTaskOrder=$forceVal")
            }
            if (effectiveCleanUnperformed != null) {
                add("# rewind cleanedStaleOutputs=unperformed")
                add("# rewind cleanStaleOutputsUnperformed=$effectiveCleanUnperformed")
            } else if (cleanIncompleteReason != null) {
                add("# rewind cleanedStaleOutputs=incomplete")
                add("# rewind cleanStaleOutputsIncomplete=$cleanIncompleteReason")
            } else if (cleanedCount != null) {
                add("# rewind cleanedStaleOutputs=$cleanedCount")
            }
            if (ctrl != null) {
                ctrl.sourcePath?.let { add("# rewind activeTaskOrderSource=$it") }
                val activeDisplay = resolvedActiveOrder.ifEmpty { ctrl.taskOrder }
                if (activeDisplay.isNotEmpty()) {
                    add("# rewind activeTaskOrder=${activeDisplay.joinToString(",")}")
                    if (ctrl.taskOrder.isEmpty() && ctrl.swapPair == null) {
                        add("# rewind seededTaskOrder=${activeDisplay.joinToString(",")}")
                    }
                }
            } else if (plannedOrder.isNotEmpty()) {
                add("# rewind seededTaskOrder=${plannedOrder.joinToString(",")}")
            }
            if (!finalEnforced && finalReason != null) {
                add("# rewind seedOrderNotEnforced=$finalReason")
            }
            add("# rewind taskOrderEnforced=$finalEnforced")
            add("# rewind orderViolations=${dedupedViolations.size}")
            for (v in dedupedViolations) {
                add("# rewind orderViolation=$v")
            }
            addAll(executedSnapshot)
        }
        out.writeText(lines.joinToString("\n", postfix = "\n"))
    }
}

internal object RewindOrderGateValidator {
    internal const val VALIDATE_TASK_NAME = "rewindValidateTaskOrder"

    internal fun ensureValidateTask(
        hostProject: Project,
        taskOrderServiceProvider: Provider<RewindTaskOrderService>? = null,
        isolatedOrderGateServiceProvider: Provider<RewindIsolatedOrderGateService>? = null,
        cleanTaskProvider: TaskProvider<out Task>? = null
    ): TaskProvider<RewindValidateTaskOrderTask> {
        val configureTask: (RewindValidateTaskOrderTask) -> Unit = { task ->
            task.group = "verification"
            task.description = "Validates task-order control configuration before participating task actions execute."
            if (taskOrderServiceProvider != null) {
                task.taskOrderService.set(taskOrderServiceProvider)
                task.usesService(taskOrderServiceProvider)
            }
            if (isolatedOrderGateServiceProvider != null) {
                task.isolatedOrderGateService.set(isolatedOrderGateServiceProvider)
                task.usesService(isolatedOrderGateServiceProvider)
            }
            task.outputs.upToDateWhen { false }
            task.outputs.cacheIf { false }
        }
        val provider = if (VALIDATE_TASK_NAME in hostProject.tasks.names) {
            hostProject.tasks.named(VALIDATE_TASK_NAME, RewindValidateTaskOrderTask::class.java).apply {
                configure(configureTask)
            }
        } else {
            hostProject.tasks.register(VALIDATE_TASK_NAME, RewindValidateTaskOrderTask::class.java) {
                configureTask(this)
            }
        }
        if (cleanTaskProvider != null) {
            cleanTaskProvider.configure {
                mustRunAfter(provider)
            }
        } else if (RewindStaleOutputCleaner.CLEAN_TASK_NAME in hostProject.tasks.names) {
            hostProject.tasks.named(RewindStaleOutputCleaner.CLEAN_TASK_NAME).configure {
                mustRunAfter(provider)
            }
        }
        return provider
    }
}

/**
 * Dedicated prerequisite task validating task-order control files and constraints before any
 * participating task's actions (including late-registered `doFirst` blocks) can execute.
 */
abstract class RewindValidateTaskOrderTask : DefaultTask() {
    @get:Internal
    abstract val taskOrderService: Property<RewindTaskOrderService>

    @get:Internal
    abstract val isolatedOrderGateService: Property<RewindIsolatedOrderGateService>

    @TaskAction
    fun validateTaskOrder() {
        taskOrderService.orNull?.validatePreExecution()
        isolatedOrderGateService.orNull?.validatePreExecution()
    }
}

/**
 * Configuration-cache-safe `doFirst` gate action blocking until prior tasks in the runtime
 * active task order have completed (with worker-saturation and timeout deadlock guards).
 */
internal class RewindTaskOrderGateAction(
    private val serviceProvider: Provider<RewindTaskOrderService>,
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
                val cleanErr = outcome.cleanFailure ?: "cleanStaleOutputs failed"
                val prefix = if (cleanErr.contains("incomplete", ignoreCase = true)) {
                    "[rewind] Strict cleanStaleOutputs was incomplete before $taskPath"
                } else {
                    "[rewind] Strict cleanStaleOutputs could not be performed before $taskPath"
                }
                throw GradleException("$prefix: $cleanErr")
            }
            if (outcome.hasOrderFailure && service.shouldFailOnOrderViolation()) {
                service.markTaskAborted(taskPath)
                val violations = service.recordedViolations().joinToString("; ")
                    .ifBlank { outcome.orderFailure ?: "ordering constraint failed" }
                throw GradleException(
                    "[rewind] Strict task ordering could not be enforced before $taskPath: $violations"
                )
            }
        }
    }
}

/**
 * Bit-exact SplitMix64 helper for deterministic task order permutation in Kotlin.
 */
internal class TaskOrderSplitMix64(private var state: Long) {
    fun nextU64(): Long {
        val s = state + -0x61c8864680b583ebL // 0x9E3779B97F4A7C15L
        state = s
        var z = s
        z = (z xor (z ushr 30)) * -0x40a7b892e31b1a47L // 0xBF58476D1CE4E5B9L
        z = (z xor (z ushr 27)) * -0x6b2fb644ecceee15L // 0x94D049BB133111EBL
        return z xor (z ushr 31)
    }

    fun nextIntBound(bound: Int): Int {
        if (bound <= 1) return 0
        val b = bound.toLong()
        val threshold = java.lang.Long.remainderUnsigned(-b, b)
        while (true) {
            val r = nextU64()
            if (java.lang.Long.compareUnsigned(r, threshold) >= 0) {
                return java.lang.Long.remainderUnsigned(r, b).toInt()
            }
        }
    }
}
