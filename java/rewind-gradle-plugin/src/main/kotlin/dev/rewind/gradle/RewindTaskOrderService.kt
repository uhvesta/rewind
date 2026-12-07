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
    }

    override fun close() {
        val out = parameters.outputFile.asFile.get()
        out.parentFile.mkdirs()
        val seedVal = parameters.seed.getOrElse(0L)
        val lines = buildList {
            add("# rewind task order seed=$seedVal")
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
