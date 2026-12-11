package dev.rewind.gradle

import org.gradle.api.file.RegularFileProperty
import org.gradle.api.logging.Logging
import org.gradle.api.provider.Property
import org.gradle.api.services.BuildService
import org.gradle.api.services.BuildServiceParameters
import org.gradle.tooling.events.FinishEvent
import org.gradle.tooling.events.OperationCompletionListener
import org.gradle.tooling.events.task.TaskFailureResult
import org.gradle.tooling.events.task.TaskFinishEvent
import java.util.Collections
import java.util.concurrent.atomic.AtomicBoolean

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
    }

    private val executedTasks: MutableList<String> = Collections.synchronizedList(mutableListOf())
    private val anyFailed = AtomicBoolean(false)

    override fun onFinish(event: FinishEvent) {
        if (event is TaskFinishEvent) {
            executedTasks.add(
                formatTaskOrderEntry(event.descriptor.taskPath, event.result.javaClass.simpleName)
            )
            if (event.result is TaskFailureResult && anyFailed.compareAndSet(false, true)) {
                if (parameters.logSeedOnFailure.getOrElse(false)) {
                    val seedVal = parameters.seed.getOrElse(0L)
                    Logging.getLogger(RewindTaskOrderService::class.java).lifecycle(
                        "[rewind] Task order seed: $seedVal (reproduce with -Prewind.taskOrderSeed=$seedVal)"
                    )
                }
            }
        }
    }

    internal companion object {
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
         */
        internal fun synthesizeSafeMustRunAfterPairs(
            orderedPaths: List<String>,
            basePredecessors: Map<String, Set<String>>,
            onAddMustRunAfter: (prevPath: String, nextPath: String) -> Unit
        ) {
            if (orderedPaths.size <= 1) return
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

        internal fun reorderWithForceTaskOrder(
            baseOrder: List<String>,
            forcedOrder: List<String>,
            predecessors: Map<String, Set<String>>
        ): List<String> {
            if (baseOrder.size <= 1) return baseOrder
            val baseSet = baseOrder.toHashSet()
            val effectiveForced = forcedOrder.filter { it in baseSet }.distinct()
            if (effectiveForced.size <= 1) return baseOrder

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

            for (i in 0 until effectiveForced.size - 1) {
                val u = effectiveForced[i]
                val v = effectiveForced[i + 1]
                if (u != v && !reachesTask(augPredecessors, u, v)) {
                    augPredecessors.getValue(v).add(u)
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
            return result
        }

        internal fun reorderWithSwapTaskPair(
            baseOrder: List<String>,
            firstTask: String,
            secondTask: String,
            predecessors: Map<String, Set<String>>
        ): List<String> {
            if (firstTask == secondTask) return baseOrder
            val idxFirst = baseOrder.indexOf(firstTask)
            val idxSecond = baseOrder.indexOf(secondTask)
            if (idxFirst < 0 || idxSecond < 0) return baseOrder
            if (reachesTask(predecessors, firstTask, secondTask)) {
                return reorderWithForceTaskOrder(baseOrder, listOf(firstTask, secondTask), predecessors)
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
                return reorderWithForceTaskOrder(baseOrder, listOf(firstTask, secondTask), predecessors)
            }

            val preferredSlot = minOf(idxFirst, idxSecond).coerceIn(minSlot, maxSlot)
            val out = ArrayList<String>(baseOrder.size)
            out.addAll(others.subList(0, preferredSlot))
            out.add(firstTask)
            out.add(secondTask)
            out.addAll(others.subList(preferredSlot, others.size))
            return out
        }
    }

    override fun close() {
        val out = parameters.outputFile.asFile.get()
        out.parentFile.mkdirs()
        val seedVal = parameters.seed.getOrElse(0L)
        val swapVal = parameters.swapTaskPair.orNull?.trim()?.takeIf { it.isNotEmpty() }
        val forceVal = parameters.forceTaskOrder.orNull?.trim()?.takeIf { it.isNotEmpty() }
        val lines = buildList {
            add("# rewind task order seed=$seedVal")
            if (swapVal != null) {
                add("# rewind swapTaskPair=$swapVal")
            }
            if (forceVal != null) {
                add("# rewind forceTaskOrder=$forceVal")
            }
            synchronized(executedTasks) {
                addAll(executedTasks)
            }
        }
        out.writeText(lines.joinToString("\n", postfix = "\n"))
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
