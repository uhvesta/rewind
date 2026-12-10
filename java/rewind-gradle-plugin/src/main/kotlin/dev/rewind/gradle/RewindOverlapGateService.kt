package dev.rewind.gradle

import org.gradle.api.Task
import org.gradle.api.file.RegularFileProperty
import org.gradle.api.provider.MapProperty
import org.gradle.api.provider.Property
import org.gradle.api.services.BuildService
import org.gradle.api.services.BuildServiceParameters
import org.gradle.api.tasks.compile.AbstractCompile
import org.gradle.api.tasks.testing.Test
import org.gradle.tooling.events.FinishEvent
import org.gradle.tooling.events.OperationCompletionListener
import org.gradle.tooling.events.task.TaskFailureResult
import org.gradle.tooling.events.task.TaskFinishEvent
import org.gradle.tooling.events.task.TaskSkippedResult
import org.gradle.tooling.events.task.TaskSuccessResult
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.locks.ReentrantLock
import kotlin.concurrent.withLock

/**
 * Level 2 BuildService that synchronizes mutually independent parallel-ready tasks at a short
 * bounded barrier (`awaitGate`) to amplify parallel write-write / shared-resource race bugs
 * in `--parallel` Gradle builds without ever deadlocking.
 */
abstract class RewindOverlapGateService :
    BuildService<RewindOverlapGateService.Params>,
    OperationCompletionListener,
    AutoCloseable {

    interface Params : BuildServiceParameters {
        val seed: Property<Long>
        val timeoutMs: Property<Long>
        val groupByTask: MapProperty<String, String>
        val groupSizeByGroup: MapProperty<String, Int>
        val staggerMsByTask: MapProperty<String, Long>
        val reportFile: RegularFileProperty
    }

    internal data class OverlapGatePlan(
        val groupByTask: Map<String, String>,
        val groupSizeByGroup: Map<String, Int>,
        val staggerMsByTask: Map<String, Long>,
        val groups: Map<String, List<String>>
    ) : java.io.Serializable

    private class GroupState(
        val groupId: String,
        var expectedCount: Int
    ) {
        val lock = ReentrantLock()
        val condition = lock.newCondition()
        var arrivedCount: Int = 0
        var releasedAll: Boolean = false
        val arrivedTasks = LinkedHashSet<String>()
        val skippedTasks = LinkedHashSet<String>()
        val completedTasks = LinkedHashSet<String>()
    }

    private data class GateRecord(
        val taskPath: String,
        val groupId: String,
        val expectedCount: Int,
        val arrivedAtMs: Long,
        val releasedAtMs: Long,
        val synchronizedRelease: Boolean,
        val timedOut: Boolean,
        val staggerMs: Long
    )

    private data class TaskTiming(
        val taskPath: String,
        val startTimeMs: Long,
        val endTimeMs: Long,
        val outcome: String,
        val executed: Boolean
    )

    private data class OverlappedPair(
        val taskA: String,
        val taskB: String,
        var reason: String,
        var groupId: String?,
        var overlapMs: Long
    )

    private val closed = AtomicBoolean(false)
    private val groupsState = ConcurrentHashMap<String, GroupState>()
    private val gateRecords = ConcurrentHashMap<String, GateRecord>()
    private val taskTimings = ConcurrentHashMap<String, TaskTiming>()

    /**
     * Blocks until all expected peers in [taskPath]'s gate group arrive, [timeoutMs] expires,
     * remaining peers are skipped/completed, or the service closes. Never deadlocks.
     */
    fun awaitGate(taskPath: String) {
        if (closed.get()) return
        val groupByTask = parameters.groupByTask.getOrElse(emptyMap())
        val groupId = groupByTask[taskPath] ?: return
        val expectedInitial = parameters.groupSizeByGroup.getOrElse(emptyMap())[groupId] ?: 0
        if (expectedInitial <= 1) return

        val timeoutMs = parameters.timeoutMs.getOrElse(DEFAULT_TIMEOUT_MS).coerceAtLeast(0L)
        val staggerMs = parameters.staggerMsByTask.getOrElse(emptyMap())[taskPath] ?: 0L
        val state = groupsState.computeIfAbsent(groupId) { GroupState(groupId, expectedInitial) }

        val arrivedAtMs = System.currentTimeMillis()
        var synchronizedRelease = false
        var timedOut = false

        state.lock.withLock {
            if (state.arrivedTasks.add(taskPath)) {
                state.arrivedCount = state.arrivedTasks.size
            }
            if (state.completedTasks.isNotEmpty() && !state.releasedAll) {
                // A peer already finished without synchronizing; release immediately.
                synchronizedRelease = false
                timedOut = false
            } else if (state.arrivedCount >= state.expectedCount) {
                if (state.arrivedCount >= 2) {
                    state.releasedAll = true
                }
                state.condition.signalAll()
                synchronizedRelease = state.releasedAll && state.arrivedCount >= 2
            } else if (timeoutMs > 0L && !closed.get()) {
                val deadlineNs = System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(timeoutMs)
                while (!state.releasedAll &&
                    !closed.get() &&
                    state.arrivedCount < state.expectedCount &&
                    state.completedTasks.isEmpty()
                ) {
                    val remainingNs = deadlineNs - System.nanoTime()
                    if (remainingNs <= 0L) {
                        break
                    }
                    try {
                        state.condition.awaitNanos(remainingNs)
                    } catch (_: InterruptedException) {
                        Thread.currentThread().interrupt()
                        break
                    }
                }
                if (state.arrivedCount >= state.expectedCount && state.arrivedCount >= 2) {
                    state.releasedAll = true
                }
                synchronizedRelease = state.releasedAll && state.arrivedCount >= 2
                timedOut = !synchronizedRelease &&
                    !closed.get() &&
                    state.arrivedCount < state.expectedCount &&
                    state.completedTasks.isEmpty()
            } else {
                timedOut = state.arrivedCount < state.expectedCount
            }
        }

        val releasedAtMs = System.currentTimeMillis()
        var appliedStaggerMs = 0L
        if (synchronizedRelease && staggerMs > 0L && !closed.get()) {
            try {
                Thread.sleep(staggerMs)
                appliedStaggerMs = staggerMs
            } catch (_: InterruptedException) {
                Thread.currentThread().interrupt()
            }
        }

        gateRecords[taskPath] = GateRecord(
            taskPath = taskPath,
            groupId = groupId,
            expectedCount = expectedInitial,
            arrivedAtMs = arrivedAtMs,
            releasedAtMs = releasedAtMs,
            synchronizedRelease = synchronizedRelease,
            timedOut = timedOut,
            staggerMs = appliedStaggerMs
        )
    }

    override fun onFinish(event: FinishEvent) {
        if (event !is TaskFinishEvent) return
        val taskPath = event.descriptor.taskPath
        val result = event.result
        val isSkippedOrCached = result is TaskSkippedResult ||
            (result is TaskSuccessResult && (result.isUpToDate || result.isFromCache))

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

        taskTimings[taskPath] = TaskTiming(
            taskPath = taskPath,
            startTimeMs = result.startTime,
            endTimeMs = result.endTime,
            outcome = outcome,
            executed = !isSkippedOrCached
        )

        val groupId = parameters.groupByTask.getOrElse(emptyMap())[taskPath] ?: return
        val expectedInitial = parameters.groupSizeByGroup.getOrElse(emptyMap())[groupId] ?: 0
        val state = groupsState.computeIfAbsent(groupId) { GroupState(groupId, expectedInitial) }

        state.lock.withLock {
            if (isSkippedOrCached && taskPath !in state.arrivedTasks) {
                if (state.skippedTasks.add(taskPath)) {
                    state.expectedCount = (state.expectedCount - 1).coerceAtLeast(0)
                    if (state.arrivedCount >= state.expectedCount && state.arrivedCount >= 2) {
                        state.releasedAll = true
                    }
                    state.condition.signalAll()
                }
            } else {
                state.completedTasks.add(taskPath)
                state.condition.signalAll()
            }
        }
    }

    override fun close() {
        closed.set(true)
        for (state in groupsState.values) {
            state.lock.withLock {
                state.condition.signalAll()
            }
        }

        val groupByTask = parameters.groupByTask.getOrElse(emptyMap())
        val groupSizeByGroup = parameters.groupSizeByGroup.getOrElse(emptyMap())

        val tasksByGroup = linkedMapOf<String, MutableList<String>>()
        for ((taskPath, groupId) in groupByTask) {
            tasksByGroup.computeIfAbsent(groupId) { mutableListOf() }.add(taskPath)
        }
        for (list in tasksByGroup.values) {
            list.sort()
        }

        val synchronizedGroupIds = sortedSetOf<String>()
        val groupSummaries = mutableListOf<Map<String, Any?>>()
        val allGroupIds = (groupSizeByGroup.keys + groupsState.keys).toSortedSet()
        for (groupId in allGroupIds) {
            val state = groupsState[groupId]
            val plannedTasks = tasksByGroup[groupId].orEmpty()
            val expectedCount = groupSizeByGroup[groupId] ?: plannedTasks.size
            val arrivedTasks = state?.lock?.withLock { state.arrivedTasks.toList().sorted() }.orEmpty()
            val skippedTasks = state?.lock?.withLock { state.skippedTasks.toList().sorted() }.orEmpty()
            val releasedSync = state?.lock?.withLock { state.releasedAll && state.arrivedTasks.size >= 2 } ?: false
            if (releasedSync) {
                synchronizedGroupIds.add(groupId)
            }
            groupSummaries.add(
                linkedMapOf(
                    "groupId" to groupId,
                    "tasks" to plannedTasks,
                    "expectedCount" to expectedCount,
                    "arrivedCount" to arrivedTasks.size,
                    "arrivedTasks" to arrivedTasks,
                    "skippedTasks" to skippedTasks,
                    "synchronized" to releasedSync
                )
            )
        }

        val pairMap = linkedMapOf<Pair<String, String>, OverlappedPair>()
        for (groupId in synchronizedGroupIds) {
            val syncedTasks = gateRecords.values
                .filter { it.groupId == groupId && it.synchronizedRelease }
                .map { it.taskPath }
                .distinct()
                .sorted()
            for (i in syncedTasks.indices) {
                for (j in (i + 1) until syncedTasks.size) {
                    val key = syncedTasks[i] to syncedTasks[j]
                    pairMap[key] = OverlappedPair(
                        taskA = key.first,
                        taskB = key.second,
                        reason = "synchronized_gate",
                        groupId = groupId,
                        overlapMs = 0L
                    )
                }
            }
        }

        val executedTimings = taskTimings.values
            .filter { it.executed }
            .sortedBy { it.taskPath }
        for (i in executedTimings.indices) {
            val a = executedTimings[i]
            for (j in (i + 1) until executedTimings.size) {
                val b = executedTimings[j]
                if (maxOf(a.startTimeMs, b.startTimeMs) <= minOf(a.endTimeMs, b.endTimeMs)) {
                    val overlapMs = (minOf(a.endTimeMs, b.endTimeMs) - maxOf(a.startTimeMs, b.startTimeMs))
                        .coerceAtLeast(0L)
                    val key = a.taskPath to b.taskPath
                    val existing = pairMap[key]
                    if (existing != null) {
                        existing.reason = "both"
                        existing.overlapMs = overlapMs
                    } else {
                        val sameGroup = groupByTask[a.taskPath]?.takeIf { it == groupByTask[b.taskPath] }
                        pairMap[key] = OverlappedPair(
                            taskA = key.first,
                            taskB = key.second,
                            reason = "interval_overlap",
                            groupId = sameGroup,
                            overlapMs = overlapMs
                        )
                    }
                }
            }
        }

        val allRecordedTasks = (gateRecords.keys + taskTimings.keys + groupByTask.keys).toSortedSet()
        val taskEntries = allRecordedTasks.map { taskPath ->
            val gate = gateRecords[taskPath]
            val timing = taskTimings[taskPath]
            val durationMs = if (timing != null) (timing.endTimeMs - timing.startTimeMs).coerceAtLeast(0L) else null
            linkedMapOf(
                "taskPath" to taskPath,
                "groupId" to (gate?.groupId ?: groupByTask[taskPath]),
                "startTimeMs" to timing?.startTimeMs,
                "endTimeMs" to timing?.endTimeMs,
                "durationMs" to durationMs,
                "outcome" to timing?.outcome,
                "arrivedAtGate" to (gate != null),
                "arrivedAtMs" to gate?.arrivedAtMs,
                "releasedAtMs" to gate?.releasedAtMs,
                "synchronizedRelease" to (gate?.synchronizedRelease ?: false),
                "timedOut" to (gate?.timedOut ?: false),
                "staggerMs" to (gate?.staggerMs ?: 0L)
            )
        }

        val reportOut = parameters.reportFile.orNull?.asFile ?: return
        reportOut.parentFile.mkdirs()
        reportOut.writeText(
            RewindJson.write(
                linkedMapOf(
                    "schemaVersion" to "rewind-overlap-gate/v1",
                    "seed" to parameters.seed.getOrElse(0L),
                    "groups" to groupSummaries,
                    "synchronizedGroups" to synchronizedGroupIds.toList(),
                    "overlappedTaskPairs" to pairMap.values
                        .sortedWith(compareBy<OverlappedPair> { it.taskA }.thenBy { it.taskB })
                        .map { p ->
                            linkedMapOf(
                                "taskA" to p.taskA,
                                "taskB" to p.taskB,
                                "reason" to p.reason,
                                "groupId" to p.groupId,
                                "overlapMs" to p.overlapMs
                            )
                        },
                    "tasks" to taskEntries
                )
            )
        )
    }

    internal companion object {
        internal const val DEFAULT_TIMEOUT_MS = 200L

        internal fun computeOverlapPlan(
            tasks: List<Task>,
            seed: Long,
            maxWorkers: Int
        ): OverlapGatePlan {
            val actionable = tasks
                .filter { t -> t.actions.isNotEmpty() && !t.name.startsWith("rewind") && t.name != "clean" }
                .sortedBy { it.path }
            if (actionable.size < 2) {
                return OverlapGatePlan(emptyMap(), emptyMap(), emptyMap(), emptyMap())
            }

            val allByPath = tasks.associateBy { it.path }
            val predecessors = HashMap<String, MutableSet<String>>(tasks.size)
            for (t in tasks) {
                predecessors[t.path] = linkedSetOf()
            }
            for (t in tasks) {
                val deps = runCatching { t.taskDependencies.getDependencies(t) }.getOrDefault(emptySet())
                val inputDeps = runCatching { t.inputs.files.buildDependencies.getDependencies(t) }.getOrDefault(emptySet())
                val classpathDeps = when (t) {
                    is AbstractCompile ->
                        runCatching { t.classpath.buildDependencies.getDependencies(t) }.getOrDefault(emptySet())
                    is Test ->
                        runCatching { t.classpath.buildDependencies.getDependencies(t) }.getOrDefault(emptySet())
                    else -> emptySet()
                }
                val mra = runCatching { t.mustRunAfter.getDependencies(t) }.getOrDefault(emptySet())
                val preds = predecessors.getValue(t.path)
                for (d in deps + inputDeps + classpathDeps + mra) {
                    if (d.path != t.path && d.path in allByPath) {
                        preds.add(d.path)
                    }
                }
            }
            for (t in tasks) {
                val finals = runCatching { t.finalizedBy.getDependencies(t) }.getOrDefault(emptySet())
                for (f in finals) {
                    if (f.path != t.path && f.path in allByPath && !reaches(predecessors, t.path, f.path)) {
                        predecessors.getValue(f.path).add(t.path)
                    }
                }
            }

            val ancestors = HashMap<String, Set<String>>(tasks.size)
            for (t in tasks) {
                ancestors[t.path] = collectAncestors(predecessors, t.path)
            }

            fun areReachable(a: String, b: String): Boolean {
                return b in ancestors[a].orEmpty() || a in ancestors[b].orEmpty()
            }

            val rng = TaskOrderSplitMix64(seed)
            val shuffled = actionable.map { it.path }.toMutableList()
            for (i in shuffled.size - 1 downTo 1) {
                val j = rng.nextIntBound(i + 1)
                val tmp = shuffled[i]
                shuffled[i] = shuffled[j]
                shuffled[j] = tmp
            }

            val maxGroupSize = maxOf(2, minOf(maxWorkers, 3))
            val assigned = HashSet<String>()
            val formedGroups = mutableListOf<List<String>>()

            // Pass 1: strongly prioritize pairing mutually unreachable tasks from different subprojects.
            for (seedPath in shuffled) {
                if (seedPath in assigned) continue
                val seedProj = projectPathOf(seedPath)
                val group = mutableListOf(seedPath)
                val groupProjs = mutableSetOf(seedProj)

                for (cand in shuffled) {
                    if (group.size >= maxGroupSize) break
                    if (cand in assigned || cand == seedPath) continue
                    val candProj = projectPathOf(cand)
                    if (candProj in groupProjs) continue
                    if (group.none { m -> areReachable(m, cand) }) {
                        group.add(cand)
                        groupProjs.add(candProj)
                    }
                }

                if (group.size >= 2) {
                    assigned.addAll(group)
                    formedGroups.add(group)
                }
            }

            // Pass 2: greedily pair any remaining mutually unreachable tasks.
            for (seedPath in shuffled) {
                if (seedPath in assigned) continue
                val group = mutableListOf(seedPath)
                for (cand in shuffled) {
                    if (group.size >= maxGroupSize) break
                    if (cand in assigned || cand == seedPath) continue
                    if (group.none { m -> areReachable(m, cand) }) {
                        group.add(cand)
                    }
                }
                if (group.size >= 2) {
                    assigned.addAll(group)
                    formedGroups.add(group)
                }
            }

            val groupByTask = LinkedHashMap<String, String>()
            val groupSizeByGroup = LinkedHashMap<String, Int>()
            val staggerMsByTask = LinkedHashMap<String, Long>()
            val groups = LinkedHashMap<String, List<String>>()

            formedGroups.forEachIndexed { idx, members ->
                val groupId = "gate-$idx"
                groups[groupId] = members.toList()
                groupSizeByGroup[groupId] = members.size
                for (taskPath in members) {
                    groupByTask[taskPath] = groupId
                    staggerMsByTask[taskPath] = rng.nextIntBound(3).toLong()
                }
            }

            return OverlapGatePlan(
                groupByTask = groupByTask,
                groupSizeByGroup = groupSizeByGroup,
                staggerMsByTask = staggerMsByTask,
                groups = groups
            )
        }

        private fun projectPathOf(taskPath: String): String {
            val idx = taskPath.lastIndexOf(':')
            return if (idx <= 0) ":" else taskPath.substring(0, idx)
        }

        private fun reaches(predecessors: Map<String, Set<String>>, start: String, target: String): Boolean {
            val visited = HashSet<String>()
            val stack = ArrayDeque<String>()
            stack.addLast(start)
            while (stack.isNotEmpty()) {
                val cur = stack.removeLast()
                if (!visited.add(cur)) continue
                for (pred in predecessors[cur].orEmpty()) {
                    if (pred == target) return true
                    stack.addLast(pred)
                }
            }
            return false
        }

        private fun collectAncestors(predecessors: Map<String, Set<String>>, start: String): Set<String> {
            val visited = HashSet<String>()
            val stack = ArrayDeque<String>()
            for (pred in predecessors[start].orEmpty()) {
                stack.addLast(pred)
            }
            while (stack.isNotEmpty()) {
                val cur = stack.removeLast()
                if (!visited.add(cur)) continue
                for (pred in predecessors[cur].orEmpty()) {
                    stack.addLast(pred)
                }
            }
            return visited
        }
    }
}
