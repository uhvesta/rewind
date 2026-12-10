package dev.rewind.diagnose

import java.lang.management.ManagementFactory
import java.lang.management.ThreadInfo

/**
 * Pure-JVM thread dump parser, live thread dump capturer, and deterministic lock-cycle detector.
 * Zero dependencies outside the JDK and Kotlin standard library.
 */
internal object RewindDiagnoseHangAnalyzer {

    data class ThreadLockInfo(
        val lockId: String,
        val lockType: String?
    )

    data class ThreadDumpThread(
        val name: String,
        val state: String,
        val heldLocks: List<ThreadLockInfo>,
        val waitingOn: ThreadLockInfo?,
        val stackFrames: List<String>
    )

    data class LockCycleEdge(
        val threadName: String,
        val waitingOnLock: String,
        val lockType: String?,
        val heldLocks: List<String>,
        val topFrame: String?
    )

    data class LockCycle(
        val edges: List<LockCycleEdge>
    )

    data class ThreadDumpAnalysis(
        val hungOnLockCycle: Boolean,
        val threadCount: Int,
        val blockedThreads: List<ThreadDumpThread>,
        val deadlockCycles: List<LockCycle>,
        val threads: List<ThreadDumpThread>,
        val summary: String
    ) {
        fun toJson(): String {
            val sb = StringBuilder(512)
            sb.append("{\n")
            sb.append("  \"hungOnLockCycle\": ").append(hungOnLockCycle).append(",\n")
            sb.append("  \"threadCount\": ").append(threadCount).append(",\n")
            sb.append("  \"blockedThreads\": ")
            appendThreadsArray(sb, blockedThreads, indent = "  ")
            sb.append(",\n")
            sb.append("  \"deadlockCycles\": ")
            appendLockCyclesArray(sb, deadlockCycles, indent = "  ")
            sb.append(",\n")
            sb.append("  \"threads\": ")
            appendThreadsArray(sb, threads, indent = "  ")
            sb.append(",\n")
            sb.append("  \"summary\": ").append(jsonStringOrNull(summary)).append("\n")
            sb.append("}")
            return sb.toString()
        }
    }

    private val THREAD_HEADER_REGEX = Regex(
        """^"(.+?)"\s+(.*)$"""
    )
    private val THREAD_HEADER_ATTR_REGEX = Regex(
        """(?:#\d+|\b(?:daemon|prio=|os_prio=|tid=|nid=|cpu=|elapsed=|runnable|waiting|blocked|sleeping)\b|\[0x|in Object\.wait)"""
    )
    private val THREAD_STATE_REGEX = Regex(
        """^java\.lang\.Thread\.State:\s*([A-Z_]+)(?:\s+.*)?$"""
    )
    private val WAITING_TO_LOCK_REGEX = Regex(
        """^-\s*waiting to lock\s+<((?:0x)?[0-9a-fA-F]+)>\s*(?:\(a\s+([^)]+)\))?.*$"""
    )
    private val WAITING_TO_RELOCK_REGEX = Regex(
        """^-\s*waiting to re-lock in wait\(\)\s+<((?:0x)?[0-9a-fA-F]+)>\s*(?:\(a\s+([^)]+)\))?.*$"""
    )
    private val PARKING_TO_WAIT_REGEX = Regex(
        """^-\s*parking to wait for\s+<((?:0x)?[0-9a-fA-F]+)>\s*(?:\(a\s+([^)]+)\))?.*$"""
    )
    private val LOCKED_MONITOR_REGEX = Regex(
        """^-\s*locked\s+<((?:0x)?[0-9a-fA-F]+)>\s*(?:\(a\s+([^)]+)\))?.*$"""
    )
    private val OWNABLE_SYNC_LOCK_REGEX = Regex(
        """^-\s*<((?:0x)?[0-9a-fA-F]+)>\s*(?:\(a\s+([^)]+)\))?.*$"""
    )
    private val DEADLOCK_FOOTER_START_REGEX = Regex(
        """^(?:Found\s+(?:one|\d+)\s+Java-level deadlock|Found\s+\d+\s+deadlock|Java stack information for the threads listed above|JNI global ref|Threads class SMR info:)"""
    )

    private data class MutableParsedThread(
        val name: String,
        var state: String = "UNKNOWN",
        val heldLocks: LinkedHashMap<String, ThreadLockInfo> = LinkedHashMap(),
        var waitingOn: ThreadLockInfo? = null,
        var waitingIsReLock: Boolean = false,
        val stackFrames: ArrayList<String> = ArrayList()
    ) {
        fun freeze(): ThreadDumpThread {
            val filteredHeld = if (waitingIsReLock && waitingOn != null) {
                val waitKey = canonicalLockKey(waitingOn!!.lockId)
                heldLocks.entries
                    .filter { canonicalLockKey(it.key) != waitKey }
                    .map { it.value }
            } else {
                heldLocks.values.toList()
            }
            return ThreadDumpThread(
                name = name,
                state = state,
                heldLocks = filteredHeld,
                waitingOn = waitingOn,
                stackFrames = stackFrames.toList()
            )
        }
    }

    fun captureLiveThreadDump(includeLockedMonitorsAndSynchronizers: Boolean = true): ThreadDumpAnalysis =
        analyzeThreadDump(formatLiveThreadDumpText(includeLockedMonitorsAndSynchronizers))

    fun formatLiveThreadDumpText(includeLockedMonitorsAndSynchronizers: Boolean = true): String {
        val bean = ManagementFactory.getThreadMXBean()
        val monitors = includeLockedMonitorsAndSynchronizers && bean.isObjectMonitorUsageSupported
        val synchronizers = includeLockedMonitorsAndSynchronizers && bean.isSynchronizerUsageSupported
        val infos: Array<ThreadInfo> = bean.dumpAllThreads(monitors, synchronizers)

        val sb = StringBuilder(4096)
        sb.append("Full thread dump Java VM:\n\n")
        for (info in infos) {
            sb.append('"').append(info.threadName).append("\" #").append(info.threadId)
            if (info.isDaemon) {
                sb.append(" daemon")
            }
            sb.append(" prio=").append(info.priority)
            sb.append('\n')

            val lockInfo = info.lockInfo
            val stack = info.stackTrace
            val topFrame = stack.firstOrNull()
            val isParking = (info.threadState == Thread.State.WAITING || info.threadState == Thread.State.TIMED_WAITING) &&
                topFrame?.methodName == "park" &&
                (topFrame.className.endsWith("Unsafe") || topFrame.className.endsWith("LockSupport"))
            val stateDetail = when (info.threadState) {
                Thread.State.BLOCKED -> if (lockInfo != null) " (on object monitor)" else ""
                Thread.State.WAITING, Thread.State.TIMED_WAITING -> when {
                    isParking -> " (parking)"
                    lockInfo != null -> " (on object monitor)"
                    else -> ""
                }
                else -> ""
            }
            sb.append("   java.lang.Thread.State: ").append(info.threadState.name).append(stateDetail).append('\n')

            val monitorsByDepth = info.lockedMonitors.groupBy { it.lockedStackDepth }
            if (stack.isEmpty() && lockInfo != null && info.threadState == Thread.State.BLOCKED) {
                val hex = formatIdentityHex(lockInfo.identityHashCode)
                sb.append("\t- waiting to lock <").append(hex).append("> (a ").append(lockInfo.className).append(")\n")
            }
            stack.forEachIndexed { idx, frame ->
                sb.append("\tat ").append(frame.toString()).append('\n')
                if (idx == 0 && lockInfo != null) {
                    val hex = formatIdentityHex(lockInfo.identityHashCode)
                    when (info.threadState) {
                        Thread.State.BLOCKED -> {
                            sb.append("\t- waiting to lock <").append(hex).append("> (a ").append(lockInfo.className).append(")\n")
                        }
                        Thread.State.WAITING, Thread.State.TIMED_WAITING -> {
                            if (isParking) {
                                sb.append("\t- parking to wait for  <").append(hex).append("> (a ").append(lockInfo.className).append(")\n")
                            } else {
                                sb.append("\t- waiting on <").append(hex).append("> (a ").append(lockInfo.className).append(")\n")
                            }
                        }
                        else -> {}
                    }
                }
                monitorsByDepth[idx].orEmpty().forEach { monitor ->
                    val hex = formatIdentityHex(monitor.identityHashCode)
                    sb.append("\t- locked <").append(hex).append("> (a ").append(monitor.className).append(")\n")
                }
            }
            info.lockedMonitors
                .filter { it.lockedStackDepth < 0 || it.lockedStackDepth >= stack.size }
                .forEach { monitor ->
                    val hex = formatIdentityHex(monitor.identityHashCode)
                    sb.append("\t- locked <").append(hex).append("> (a ").append(monitor.className).append(")\n")
                }
            sb.append('\n')

            val syncs = info.lockedSynchronizers
            if (syncs.isNotEmpty()) {
                sb.append("   Locked ownable synchronizers:\n")
                for (sync in syncs) {
                    val hex = formatIdentityHex(sync.identityHashCode)
                    sb.append("\t- <").append(hex).append("> (a ").append(sync.className).append(")\n")
                }
                sb.append('\n')
            }
        }
        return sb.toString()
    }

    fun analyzeThreadDump(dumpText: String): ThreadDumpAnalysis {
        val parsedThreads = parseThreads(dumpText)
        val blockedThreads = parsedThreads.filter { it.waitingOn != null || it.state == "BLOCKED" }
        val deadlockCycles = detectLockCycles(parsedThreads)
        val hungOnLockCycle = deadlockCycles.isNotEmpty()
        val summary = buildSummary(parsedThreads, blockedThreads, deadlockCycles)

        return ThreadDumpAnalysis(
            hungOnLockCycle = hungOnLockCycle,
            threadCount = parsedThreads.size,
            blockedThreads = blockedThreads,
            deadlockCycles = deadlockCycles,
            threads = parsedThreads,
            summary = summary
        )
    }

    fun extractThreadDumpFromLogs(text: String): String? {
        if (text.isBlank()) return null
        val lines = text.lines()
        val candidateBlocks = ArrayList<String>()
        var i = 0
        while (i < lines.size) {
            val raw = lines[i]
            val fullDumpIdx = raw.indexOf("Full thread dump ")
            val trimmed = raw.trim()
            val isBlockStart = fullDumpIdx >= 0 || (
                isThreadHeaderLine(trimmed) && hasThreadStateShortlyAfter(lines, i)
            )
            if (!isBlockStart) {
                i++
                continue
            }

            val blockLines = ArrayList<String>()
            if (fullDumpIdx >= 0) {
                blockLines.add(raw.substring(fullDumpIdx))
            } else {
                blockLines.add(raw)
            }
            var j = i + 1
            var inFooter = false
            while (j < lines.size) {
                val nextRaw = lines[j]
                val nextTrimmed = nextRaw.trim()
                if (DEADLOCK_FOOTER_START_REGEX.containsMatchIn(nextTrimmed)) {
                    inFooter = true
                    blockLines.add(nextRaw)
                    j++
                    continue
                }
                if (nextTrimmed.isEmpty()) {
                    blockLines.add(nextRaw)
                    j++
                    continue
                }
                if (isDumpContinuationLine(nextTrimmed, inFooter)) {
                    if (isThreadHeaderLine(nextTrimmed)) {
                        inFooter = false
                    }
                    blockLines.add(nextRaw)
                    j++
                } else {
                    break
                }
            }
            val blockText = blockLines.joinToString("\n").trimEnd()
            val parsed = parseThreads(blockText)
            if (parsed.isNotEmpty()) {
                candidateBlocks.add(blockText)
            }
            i = j
        }
        return candidateBlocks.lastOrNull()
    }

    private fun parseThreads(dumpText: String): List<ThreadDumpThread> {
        val threads = ArrayList<ThreadDumpThread>()
        var current: MutableParsedThread? = null
        var inOwnableSynchronizers = false
        var stoppedByFooter = false

        fun flushCurrent() {
            current?.let {
                threads.add(it.freeze())
            }
            current = null
            inOwnableSynchronizers = false
        }

        for (rawLine in dumpText.lineSequence()) {
            val trimmed = rawLine.trim()
            if (trimmed.isEmpty()) {
                inOwnableSynchronizers = false
                continue
            }

            if (DEADLOCK_FOOTER_START_REGEX.containsMatchIn(trimmed)) {
                flushCurrent()
                stoppedByFooter = true
                continue
            }

            val headerMatch = THREAD_HEADER_REGEX.matchEntire(trimmed)
            if (headerMatch != null && isThreadHeaderMatch(trimmed, headerMatch)) {
                stoppedByFooter = false
                flushCurrent()
                val name = headerMatch.groupValues[1]
                val attrs = headerMatch.groupValues[2]
                val initialState = if (attrs.contains("runnable", ignoreCase = true)) "RUNNABLE" else "UNKNOWN"
                current = MutableParsedThread(name = name, state = initialState)
                continue
            }

            if (stoppedByFooter) {
                continue
            }

            val active = current ?: continue

            val stateMatch = THREAD_STATE_REGEX.matchEntire(trimmed)
            if (stateMatch != null) {
                inOwnableSynchronizers = false
                active.state = stateMatch.groupValues[1].trim()
                continue
            }

            if (trimmed == "Locked ownable synchronizers:") {
                inOwnableSynchronizers = true
                continue
            }

            if (inOwnableSynchronizers) {
                if (trimmed.startsWith("- None", ignoreCase = true)) {
                    inOwnableSynchronizers = false
                    continue
                }
                val syncMatch = OWNABLE_SYNC_LOCK_REGEX.matchEntire(trimmed)
                if (syncMatch != null) {
                    val lockId = normalizeLockId(syncMatch.groupValues[1])
                    val lockType = syncMatch.groupValues[2].takeIf { it.isNotBlank() }
                    active.heldLocks.putIfAbsent(lockId, ThreadLockInfo(lockId = lockId, lockType = lockType))
                    continue
                }
                inOwnableSynchronizers = false
            }

            val waitMatch = WAITING_TO_LOCK_REGEX.matchEntire(trimmed)
            if (waitMatch != null) {
                val lockId = normalizeLockId(waitMatch.groupValues[1])
                val lockType = waitMatch.groupValues[2].takeIf { it.isNotBlank() }
                active.waitingOn = ThreadLockInfo(lockId = lockId, lockType = lockType)
                active.waitingIsReLock = false
                continue
            }

            val relockMatch = WAITING_TO_RELOCK_REGEX.matchEntire(trimmed)
            if (relockMatch != null) {
                val lockId = normalizeLockId(relockMatch.groupValues[1])
                val lockType = relockMatch.groupValues[2].takeIf { it.isNotBlank() }
                active.waitingOn = ThreadLockInfo(lockId = lockId, lockType = lockType)
                active.waitingIsReLock = true
                continue
            }

            val parkMatch = PARKING_TO_WAIT_REGEX.matchEntire(trimmed)
            if (parkMatch != null) {
                val lockId = normalizeLockId(parkMatch.groupValues[1])
                val lockType = parkMatch.groupValues[2].takeIf { it.isNotBlank() }
                active.waitingOn = ThreadLockInfo(lockId = lockId, lockType = lockType)
                active.waitingIsReLock = false
                continue
            }

            val lockedMatch = LOCKED_MONITOR_REGEX.matchEntire(trimmed)
            if (lockedMatch != null) {
                val lockId = normalizeLockId(lockedMatch.groupValues[1])
                val lockType = lockedMatch.groupValues[2].takeIf { it.isNotBlank() }
                active.heldLocks.putIfAbsent(lockId, ThreadLockInfo(lockId = lockId, lockType = lockType))
                continue
            }

            if (trimmed.startsWith("at ")) {
                active.stackFrames.add(trimmed.removePrefix("at ").trim())
            }
        }
        flushCurrent()
        return threads
    }

    private fun detectLockCycles(threads: List<ThreadDumpThread>): List<LockCycle> {
        if (threads.isEmpty()) return emptyList()

        val sortedThreads = threads.sortedBy { it.name }
        val lockOwners = HashMap<String, ThreadDumpThread>()
        for (thread in sortedThreads) {
            for (held in thread.heldLocks) {
                lockOwners.putIfAbsent(canonicalLockKey(held.lockId), thread)
            }
        }

        // Wait-for graph: threadName -> LockCycleEdge + targetThreadName
        data class WaitEdge(
            val edge: LockCycleEdge,
            val targetName: String
        )

        val outgoing = LinkedHashMap<String, WaitEdge>()
        for (thread in sortedThreads) {
            val waiting = thread.waitingOn ?: continue
            val owner = lockOwners[canonicalLockKey(waiting.lockId)] ?: continue
            outgoing[thread.name] = WaitEdge(
                edge = LockCycleEdge(
                    threadName = thread.name,
                    waitingOnLock = waiting.lockId,
                    lockType = waiting.lockType,
                    heldLocks = thread.heldLocks.map { it.lockId },
                    topFrame = thread.stackFrames.firstOrNull()
                ),
                targetName = owner.name
            )
        }

        val visitedGlobal = HashSet<String>()
        val canonicalCycles = LinkedHashMap<String, LockCycle>()

        for (startName in outgoing.keys.sorted()) {
            if (startName in visitedGlobal) continue
            val pathNodes = ArrayList<String>()
            val pathEdges = ArrayList<LockCycleEdge>()
            val pathIndex = HashMap<String, Int>()

            fun dfs(current: String) {
                val idx = pathNodes.size
                pathNodes.add(current)
                pathIndex[current] = idx
                val wait = outgoing[current]
                if (wait != null) {
                    val next = wait.targetName
                    val cycleStart = pathIndex[next]
                    if (cycleStart != null) {
                        val rawCycleEdges = pathEdges.subList(cycleStart, pathEdges.size).toMutableList()
                        rawCycleEdges.add(wait.edge)
                        val rotated = canonicalizeCycle(rawCycleEdges)
                        val key = rotated.edges.joinToString("->") { it.threadName }
                        canonicalCycles.putIfAbsent(key, rotated)
                    } else if (next !in visitedGlobal) {
                        pathEdges.add(wait.edge)
                        dfs(next)
                        pathEdges.removeAt(pathEdges.lastIndex)
                    }
                }
                pathIndex.remove(current)
                pathNodes.removeAt(pathNodes.lastIndex)
                visitedGlobal.add(current)
            }

            dfs(startName)
        }

        return canonicalCycles.values.sortedBy { it.edges.firstOrNull()?.threadName.orEmpty() }
    }

    private fun canonicalizeCycle(edges: List<LockCycleEdge>): LockCycle {
        if (edges.size <= 1) return LockCycle(edges.toList())
        var minIdx = 0
        for (i in 1 until edges.size) {
            if (edges[i].threadName < edges[minIdx].threadName) {
                minIdx = i
            }
        }
        if (minIdx == 0) return LockCycle(edges.toList())
        val rotated = ArrayList<LockCycleEdge>(edges.size)
        for (offset in edges.indices) {
            rotated.add(edges[(minIdx + offset) % edges.size])
        }
        return LockCycle(rotated)
    }

    private fun buildSummary(
        threads: List<ThreadDumpThread>,
        blockedThreads: List<ThreadDumpThread>,
        deadlockCycles: List<LockCycle>
    ): String {
        if (deadlockCycles.isNotEmpty()) {
            val cycleThreadCount = deadlockCycles.sumOf { it.edges.size }
            val desc = deadlockCycles.joinToString("; ") { cycle ->
                cycle.edges.joinToString(" -> ") { edge ->
                    "${edge.threadName} (waiting on ${edge.waitingOnLock})"
                }
            }
            return "Detected ${deadlockCycles.size} deadlock cycle(s) involving $cycleThreadCount thread(s) " +
                "(${blockedThreads.size} blocked/${threads.size} total threads): $desc"
        }
        if (blockedThreads.isNotEmpty()) {
            return "No lock cycle detected; ${blockedThreads.size} blocked thread(s) out of ${threads.size} total thread(s)."
        }
        return "No lock cycle or blocked threads detected (${threads.size} total thread(s))."
    }

    private fun isThreadHeaderLine(trimmed: String): Boolean {
        val match = THREAD_HEADER_REGEX.matchEntire(trimmed) ?: return false
        return isThreadHeaderMatch(trimmed, match)
    }

    private fun isThreadHeaderMatch(trimmed: String, match: MatchResult): Boolean {
        if (trimmed.endsWith(":")) return false
        val attrs = match.groupValues[2]
        return THREAD_HEADER_ATTR_REGEX.containsMatchIn(attrs)
    }

    private fun hasThreadStateShortlyAfter(lines: List<String>, startIdx: Int): Boolean {
        val end = minOf(lines.lastIndex, startIdx + 3)
        for (k in (startIdx + 1)..end) {
            val t = lines[k].trim()
            if (t.startsWith("java.lang.Thread.State:")) return true
        }
        return false
    }

    private fun isDumpContinuationLine(trimmed: String, inFooter: Boolean): Boolean {
        if (isThreadHeaderLine(trimmed)) return true
        if (trimmed.startsWith("java.lang.Thread.State:")) return true
        if (trimmed.startsWith("at ")) return true
        if (trimmed == "Locked ownable synchronizers:") return true
        if (trimmed.startsWith("- ")) return true
        if (trimmed.startsWith("... ")) return true
        if (trimmed.startsWith("Carrying virtual thread") || trimmed.startsWith("Mounted virtual thread")) return true
        if (inFooter) {
            if (trimmed.startsWith("===") || trimmed.startsWith("---")) return true
            if (trimmed.startsWith("\"") && trimmed.endsWith(":")) return true
            if (trimmed.startsWith("waiting to lock") || trimmed.startsWith("which is held by")) return true
            if (trimmed.startsWith("waiting for ownable synchronizer")) return true
            if (trimmed.startsWith("0x") || trimmed.startsWith("_java_thread_list") || trimmed == "}" || trimmed == "{") return true
        }
        return false
    }

    private fun normalizeLockId(raw: String): String =
        if (raw.startsWith("0x", ignoreCase = true)) {
            "0x" + raw.substring(2).lowercase()
        } else {
            "0x" + raw.lowercase()
        }

    private fun canonicalLockKey(lockId: String): String =
        lockId.lowercase().removePrefix("0x").trimStart('0').ifEmpty { "0" }

    private fun formatIdentityHex(identityHashCode: Int): String =
        "0x" + Integer.toHexString(identityHashCode).padStart(8, '0')

    private fun appendThreadsArray(sb: StringBuilder, items: List<ThreadDumpThread>, indent: String) {
        if (items.isEmpty()) {
            sb.append("[]")
            return
        }
        val inner = "$indent  "
        sb.append("[\n")
        items.forEachIndexed { idx, thread ->
            sb.append(inner).append("{\n")
            sb.append(inner).append("  \"name\": ").append(jsonStringOrNull(thread.name)).append(",\n")
            sb.append(inner).append("  \"state\": ").append(jsonStringOrNull(thread.state)).append(",\n")
            sb.append(inner).append("  \"heldLocks\": ")
            appendLockInfoArray(sb, thread.heldLocks, "$inner  ")
            sb.append(",\n")
            sb.append(inner).append("  \"waitingOn\": ")
            appendLockInfoOrNull(sb, thread.waitingOn, "$inner  ")
            sb.append(",\n")
            sb.append(inner).append("  \"stackFrames\": ")
            appendStringArray(sb, thread.stackFrames, "$inner  ")
            sb.append("\n").append(inner).append("}")
            if (idx + 1 < items.size) sb.append(",")
            sb.append("\n")
        }
        sb.append(indent).append("]")
    }

    private fun appendLockInfoArray(sb: StringBuilder, locks: List<ThreadLockInfo>, indent: String) {
        if (locks.isEmpty()) {
            sb.append("[]")
            return
        }
        val inner = "$indent  "
        sb.append("[\n")
        locks.forEachIndexed { idx, lock ->
            sb.append(inner).append("{\n")
            sb.append(inner).append("  \"lockId\": ").append(jsonStringOrNull(lock.lockId)).append(",\n")
            sb.append(inner).append("  \"lockType\": ").append(jsonStringOrNull(lock.lockType)).append("\n")
            sb.append(inner).append("}")
            if (idx + 1 < locks.size) sb.append(",")
            sb.append("\n")
        }
        sb.append(indent).append("]")
    }

    private fun appendLockInfoOrNull(sb: StringBuilder, lock: ThreadLockInfo?, indent: String) {
        if (lock == null) {
            sb.append("null")
            return
        }
        sb.append("{\n")
        sb.append(indent).append("  \"lockId\": ").append(jsonStringOrNull(lock.lockId)).append(",\n")
        sb.append(indent).append("  \"lockType\": ").append(jsonStringOrNull(lock.lockType)).append("\n")
        sb.append(indent).append("}")
    }

    private fun appendLockCyclesArray(sb: StringBuilder, cycles: List<LockCycle>, indent: String) {
        if (cycles.isEmpty()) {
            sb.append("[]")
            return
        }
        val inner = "$indent  "
        sb.append("[\n")
        cycles.forEachIndexed { idx, cycle ->
            sb.append(inner).append("{\n")
            sb.append(inner).append("  \"edges\": ")
            appendLockCycleEdgesArray(sb, cycle.edges, "$inner  ")
            sb.append("\n").append(inner).append("}")
            if (idx + 1 < cycles.size) sb.append(",")
            sb.append("\n")
        }
        sb.append(indent).append("]")
    }

    private fun appendLockCycleEdgesArray(sb: StringBuilder, edges: List<LockCycleEdge>, indent: String) {
        if (edges.isEmpty()) {
            sb.append("[]")
            return
        }
        val inner = "$indent  "
        sb.append("[\n")
        edges.forEachIndexed { idx, edge ->
            sb.append(inner).append("{\n")
            sb.append(inner).append("  \"threadName\": ").append(jsonStringOrNull(edge.threadName)).append(",\n")
            sb.append(inner).append("  \"waitingOnLock\": ").append(jsonStringOrNull(edge.waitingOnLock)).append(",\n")
            sb.append(inner).append("  \"lockType\": ").append(jsonStringOrNull(edge.lockType)).append(",\n")
            sb.append(inner).append("  \"heldLocks\": ")
            appendStringArray(sb, edge.heldLocks, "$inner  ")
            sb.append(",\n")
            sb.append(inner).append("  \"topFrame\": ").append(jsonStringOrNull(edge.topFrame)).append("\n")
            sb.append(inner).append("}")
            if (idx + 1 < edges.size) sb.append(",")
            sb.append("\n")
        }
        sb.append(indent).append("]")
    }

    private fun appendStringArray(sb: StringBuilder, items: List<String>, indent: String) {
        if (items.isEmpty()) {
            sb.append("[]")
            return
        }
        sb.append("[\n")
        items.forEachIndexed { idx, item ->
            sb.append(indent).append("  ").append(jsonStringOrNull(item))
            if (idx + 1 < items.size) sb.append(",")
            sb.append("\n")
        }
        sb.append(indent).append("]")
    }

    private fun jsonStringOrNull(value: String?): String {
        if (value == null) return "null"
        val sb = StringBuilder(value.length + 2)
        sb.append('"')
        for (ch in value) {
            when (ch) {
                '"' -> sb.append("\\\"")
                '\\' -> sb.append("\\\\")
                '\b' -> sb.append("\\b")
                '\u000C' -> sb.append("\\f")
                '\n' -> sb.append("\\n")
                '\r' -> sb.append("\\r")
                '\t' -> sb.append("\\t")
                else -> if (ch.code < 0x20) {
                    sb.append("\\u%04x".format(ch.code))
                } else {
                    sb.append(ch)
                }
            }
        }
        sb.append('"')
        return sb.toString()
    }
}
