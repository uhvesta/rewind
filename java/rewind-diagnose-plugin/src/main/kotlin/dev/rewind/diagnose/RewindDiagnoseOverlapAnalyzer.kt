package dev.rewind.diagnose

import org.gradle.api.Task
import org.gradle.api.execution.TaskExecutionGraph
import org.gradle.api.tasks.compile.AbstractCompile
import org.gradle.api.tasks.testing.Test
import java.io.File
import java.nio.file.Path
import java.util.ArrayDeque
import java.util.BitSet

/**
 * Pure Gradle API static task-graph I/O overlap analyzer inspecting [TaskExecutionGraph].
 *
 * Detects self read/write overlaps, write/write output collisions, unordered read/write
 * overlaps, and read-before-write inverted dependencies using only declared hard/ordering
 * dependencies (`taskDependencies`, `inputs.files.buildDependencies`, `classpath.buildDependencies`,
 * `mustRunAfter`, and acyclic `finalizedBy`). `shouldRunAfter` is never treated as a dependency.
 */
internal object RewindDiagnoseOverlapAnalyzer {

    data class OverlapFinding(
        val kind: String,
        val severity: String,
        val producerTask: String,
        val consumerTask: String,
        val overlappingPaths: List<String>,
        val orderedBy: String,
        val message: String,
        val remediation: String
    ) {
        fun toJson(): String {
            val sb = StringBuilder(256)
            sb.append("{\n")
            sb.append("  \"kind\": ").append(RewindDiagnoseService.jsonStringOrNull(kind)).append(",\n")
            sb.append("  \"severity\": ").append(RewindDiagnoseService.jsonStringOrNull(severity)).append(",\n")
            sb.append("  \"producerTask\": ").append(RewindDiagnoseService.jsonStringOrNull(producerTask)).append(",\n")
            sb.append("  \"consumerTask\": ").append(RewindDiagnoseService.jsonStringOrNull(consumerTask)).append(",\n")
            sb.append("  \"overlappingPaths\": ")
            RewindDiagnoseService.appendStringArray(sb, overlappingPaths, indent = "  ")
            sb.append(",\n")
            sb.append("  \"orderedBy\": ").append(RewindDiagnoseService.jsonStringOrNull(orderedBy)).append(",\n")
            sb.append("  \"message\": ").append(RewindDiagnoseService.jsonStringOrNull(message)).append(",\n")
            sb.append("  \"remediation\": ").append(RewindDiagnoseService.jsonStringOrNull(remediation)).append("\n")
            sb.append("}")
            return sb.toString()
        }
    }

    fun analyze(graph: TaskExecutionGraph, rootDir: File): List<OverlapFinding> {
        val tasks = graph.allTasks.distinct()
        if (tasks.isEmpty()) {
            return emptyList()
        }

        val canonicalRoot = normalizePath(rootDir)
        val n = tasks.size
        val taskIndex = HashMap<Task, Int>(n * 2)
        tasks.forEachIndexed { idx, task -> taskIndex[task] = idx }

        // Graph edge direction is execution order: before -> after.
        val hardAdj = Array(n) { LinkedHashSet<Int>() }
        val totalAdj = Array(n) { LinkedHashSet<Int>() }

        for (idx in 0 until n) {
            val task = tasks[idx]
            val hardDeps = LinkedHashSet<Task>()
            runCatching { task.taskDependencies.getDependencies(task) }.getOrNull()?.let { hardDeps.addAll(it) }
            runCatching { task.inputs.files.buildDependencies.getDependencies(task) }.getOrNull()?.let { hardDeps.addAll(it) }
            if (task is AbstractCompile) {
                runCatching { task.classpath.buildDependencies.getDependencies(task) }.getOrNull()?.let { hardDeps.addAll(it) }
            }
            if (task is Test) {
                runCatching { task.classpath.buildDependencies.getDependencies(task) }.getOrNull()?.let { hardDeps.addAll(it) }
            }

            for (dep in hardDeps) {
                val depIdx = taskIndex[dep] ?: continue
                if (depIdx != idx) {
                    hardAdj[depIdx].add(idx)
                    totalAdj[depIdx].add(idx)
                }
            }

            val mustRunAfterDeps = runCatching { task.mustRunAfter.getDependencies(task) }.getOrDefault(emptySet())
            for (dep in mustRunAfterDeps) {
                val depIdx = taskIndex[dep] ?: continue
                if (depIdx != idx) {
                    totalAdj[depIdx].add(idx)
                }
            }
        }

        // Add finalizedBy edges (task -> finalizer) only if doing so keeps the graph acyclic.
        for (idx in 0 until n) {
            val task = tasks[idx]
            val finalizers = runCatching { task.finalizedBy.getDependencies(task) }.getOrDefault(emptySet())
            for (finalizer in finalizers) {
                val finIdx = taskIndex[finalizer] ?: continue
                if (finIdx != idx && !canReach(totalAdj, start = finIdx, target = idx)) {
                    hardAdj[idx].add(finIdx)
                    totalAdj[idx].add(finIdx)
                }
            }
        }

        val hardReach = computeTransitiveClosure(hardAdj, n)
        val totalReach = computeTransitiveClosure(totalAdj, n)

        val taskInputs = Array(n) { idx -> collectNormalizedPaths(tasks[idx].inputs.files.files) }
        val taskOutputs = Array(n) { idx -> collectNormalizedPaths(tasks[idx].outputs.files.files) }

        val findings = ArrayList<OverlapFinding>()

        // 1. self_read_write_overlap
        for (idx in 0 until n) {
            val overlaps = computeOverlaps(taskInputs[idx], taskOutputs[idx], canonicalRoot)
            if (overlaps.isNotEmpty()) {
                val taskPath = tasks[idx].path
                findings.add(
                    OverlapFinding(
                        kind = "self_read_write_overlap",
                        severity = "error",
                        producerTask = taskPath,
                        consumerTask = taskPath,
                        overlappingPaths = overlaps,
                        orderedBy = "self",
                        message = "Task $taskPath both reads and writes overlapping path(s): ${overlaps.joinToString(", ")}",
                        remediation = "Separate input and output locations for $taskPath so it does not mutate its own declared inputs."
                    )
                )
            }
        }

        // 2. write_write_overlap (distinct pairs a, b with a.path < b.path)
        for (i in 0 until n) {
            if (taskOutputs[i].isEmpty()) continue
            for (j in (i + 1) until n) {
                if (taskOutputs[j].isEmpty()) continue
                val overlaps = computeOverlaps(taskOutputs[i], taskOutputs[j], canonicalRoot)
                if (overlaps.isEmpty()) continue

                val (firstIdx, secondIdx) = if (tasks[i].path <= tasks[j].path) i to j else j to i
                val firstPath = tasks[firstIdx].path
                val secondPath = tasks[secondIdx].path
                val orderedBy = classifyEdge(firstIdx, secondIdx, hardReach, totalReach)
                findings.add(
                    OverlapFinding(
                        kind = "write_write_overlap",
                        severity = "error",
                        producerTask = firstPath,
                        consumerTask = secondPath,
                        overlappingPaths = overlaps,
                        orderedBy = orderedBy,
                        message = "Tasks $firstPath and $secondPath declare overlapping outputs (orderedBy=$orderedBy): ${overlaps.joinToString(", ")}",
                        remediation = "Assign distinct output directories or files to $firstPath and $secondPath so Gradle caching and parallel execution stay hermetic."
                    )
                )
            }
        }

        // 3. read_write_unordered_overlap & 4. read_before_write_overlap
        for (producerIdx in 0 until n) {
            if (taskOutputs[producerIdx].isEmpty()) continue
            for (consumerIdx in 0 until n) {
                if (producerIdx == consumerIdx || taskInputs[consumerIdx].isEmpty()) continue
                val overlaps = computeOverlaps(taskOutputs[producerIdx], taskInputs[consumerIdx], canonicalRoot)
                if (overlaps.isEmpty()) continue

                val producerReachesConsumer = totalReach[producerIdx].get(consumerIdx)
                val consumerReachesProducer = totalReach[consumerIdx].get(producerIdx)
                val producerPath = tasks[producerIdx].path
                val consumerPath = tasks[consumerIdx].path

                if (!producerReachesConsumer && !consumerReachesProducer) {
                    findings.add(
                        OverlapFinding(
                            kind = "read_write_unordered_overlap",
                            severity = "error",
                            producerTask = producerPath,
                            consumerTask = consumerPath,
                            overlappingPaths = overlaps,
                            orderedBy = "none",
                            message = "Task $consumerPath reads output of $producerPath without a declared dependency or mustRunAfter ordering: ${overlaps.joinToString(", ")}",
                            remediation = "Wire $consumerPath to consume $producerPath's output provider or declare dependsOn/mustRunAfter ordering from $consumerPath to $producerPath."
                        )
                    )
                } else if (consumerReachesProducer) {
                    val orderedBy = if (hardReach[consumerIdx].get(producerIdx)) "dependsOn" else "mustRunAfter_only"
                    findings.add(
                        OverlapFinding(
                            kind = "read_before_write_overlap",
                            severity = "error",
                            producerTask = producerPath,
                            consumerTask = consumerPath,
                            overlappingPaths = overlaps,
                            orderedBy = orderedBy,
                            message = "Task $consumerPath is ordered before $producerPath ($orderedBy) but reads output written by $producerPath: ${overlaps.joinToString(", ")}",
                            remediation = "Reverse the dependency direction so $consumerPath runs after $producerPath instead of before it."
                        )
                    )
                }
            }
        }

        findings.sortWith(compareBy<OverlapFinding>({ it.kind }, { it.producerTask }, { it.consumerTask }))
        return findings
    }

    private fun classifyEdge(
        aIdx: Int,
        bIdx: Int,
        hardReach: Array<BitSet>,
        totalReach: Array<BitSet>
    ): String {
        if (hardReach[aIdx].get(bIdx) || hardReach[bIdx].get(aIdx)) {
            return "dependsOn"
        }
        if (totalReach[aIdx].get(bIdx) || totalReach[bIdx].get(aIdx)) {
            return "mustRunAfter_only"
        }
        return "none"
    }

    private fun canReach(adj: Array<LinkedHashSet<Int>>, start: Int, target: Int): Boolean {
        if (start == target) return true
        val visited = BooleanArray(adj.size)
        val queue = ArrayDeque<Int>()
        visited[start] = true
        queue.add(start)
        while (queue.isNotEmpty()) {
            val current = queue.removeFirst()
            for (next in adj[current]) {
                if (next == target) return true
                if (!visited[next]) {
                    visited[next] = true
                    queue.add(next)
                }
            }
        }
        return false
    }

    private fun computeTransitiveClosure(adj: Array<LinkedHashSet<Int>>, n: Int): Array<BitSet> {
        val reach = Array(n) { BitSet(n) }
        for (start in 0 until n) {
            val bits = reach[start]
            val queue = ArrayDeque<Int>()
            for (next in adj[start]) {
                if (!bits.get(next)) {
                    bits.set(next)
                    queue.add(next)
                }
            }
            while (queue.isNotEmpty()) {
                val current = queue.removeFirst()
                for (next in adj[current]) {
                    if (!bits.get(next)) {
                        bits.set(next)
                        queue.add(next)
                    }
                }
            }
        }
        return reach
    }

    private fun collectNormalizedPaths(files: Set<File>): List<Path> =
        files.map { normalizePath(it) }.distinct()

    internal fun normalizePath(file: File): Path =
        runCatching { file.canonicalFile }.getOrElse { file.absoluteFile }.toPath().normalize()

    internal fun toDisplayPath(path: Path, canonicalRoot: Path): String {
        val raw = if (path.startsWith(canonicalRoot)) {
            canonicalRoot.relativize(path).toString().ifEmpty { "." }
        } else {
            path.toString()
        }
        return raw.replace(File.separatorChar, '/')
    }

    internal fun pathsOverlap(p1: Path, p2: Path): Boolean =
        p1 == p2 || p2.startsWith(p1) || p1.startsWith(p2)

    private fun computeOverlaps(
        firstPaths: List<Path>,
        secondPaths: List<Path>,
        canonicalRoot: Path
    ): List<String> {
        if (firstPaths.isEmpty() || secondPaths.isEmpty()) return emptyList()
        val matched = LinkedHashSet<String>()
        for (p1 in firstPaths) {
            for (p2 in secondPaths) {
                if (pathsOverlap(p1, p2)) {
                    val intersection = if (p2.startsWith(p1)) p2 else p1
                    matched.add(toDisplayPath(intersection, canonicalRoot))
                }
            }
        }
        return matched.sorted()
    }
}
