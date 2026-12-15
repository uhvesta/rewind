package dev.rewind.gradle

import org.gradle.StartParameter
import org.gradle.api.Task
import org.gradle.api.provider.ListProperty
import org.gradle.api.tasks.Input
import org.gradle.api.tasks.Optional
import java.util.Collections
import java.util.WeakHashMap

/**
 * Rewind tasks that launch nested Gradle builds (`rewindCheckBuild`, `rewindAuditBuild`, `rewindExplainCache`,
 * `rewindAuditCodegen`, `rewindStateMatrix`, `rewindCheckIncrementalCleanup`). The outer invocation's
 * forwardable `-P`/`-D` properties and `--offline` are resolved from the live execution-time [StartParameter]
 * (with configuration-time fallback for non-Gradle unit tests) and appended to every nested command line (F-BUILD-22).
 */
interface RewindNestedBuildTask {
    /** Arguments copied from the outer invocation onto every nested Gradle command line. */
    @get:Input
    @get:Optional
    val forwardedBuildArgs: ListProperty<String>

    /** Names (never values) of outer properties withheld from nested builds because they look sensitive. */
    @get:Input
    @get:Optional
    val withheldPropertyKeys: ListProperty<String>
}

internal object RewindNestedBuildSupport {
    internal data class Forwarding(val args: List<String>, val withheldKeys: List<String>)

    /**
     * Arguments that reproduce the outer invocation in a nested build: every `-D` (system) and `-P` (project)
     * property given on the outer command line as `-Dk=v` / `-Pk=v`, sorted by key, plus `--offline`.
     * Skipped: `rewind.*` keys (control properties; each nested command sets its own) and keys that look
     * sensitive ([RewindPlugin.isSensitiveUserPropertyKey]); the latter are returned in [Forwarding.withheldKeys]
     * so the task can say which keys it did not forward. Init scripts, `--no-daemon` and `--max-workers` are
     * forwarded separately by the command builders.
     */
    fun computeForwarding(
        projectProperties: Map<String, String>,
        systemProperties: Map<String, String>,
        offline: Boolean
    ): Forwarding {
        val args = mutableListOf<String>()
        val withheld = sortedSetOf<String>()
        fun add(flag: String, props: Map<String, String>) {
            for ((key, value) in props.toSortedMap()) {
                if (key.isBlank() || key.startsWith("rewind.")) continue
                if (RewindPlugin.isSensitiveUserPropertyKey(key)) {
                    withheld.add(key)
                    continue
                }
                args.add("$flag$key=$value")
            }
        }
        add("-D", systemProperties)
        add("-P", projectProperties)
        if (offline) args.add("--offline")
        return Forwarding(args, withheld.toList())
    }

    private val customConfiguredTasks: MutableSet<Task> =
        Collections.synchronizedSet(Collections.newSetFromMap(WeakHashMap()))

    internal fun resolveExecutionStartParameter(task: Task): StartParameter? =
        runCatching {
            var cls: Class<*>? = task.javaClass
            while (cls != null) {
                val method = cls.declaredMethods.firstOrNull {
                    it.name == "getServices" && it.parameterCount == 0
                }
                if (method != null) {
                    method.isAccessible = true
                    val services = method.invoke(task) ?: return@runCatching null
                    val lookupMethod = services.javaClass.methods.firstOrNull {
                        it.name == "find" && it.parameterCount == 1 && it.parameterTypes[0] == Class::class.java
                    } ?: services.javaClass.methods.firstOrNull {
                        it.name == "get" && it.parameterCount == 1 && it.parameterTypes[0] == Class::class.java
                    } ?: return@runCatching null
                    return@runCatching lookupMethod.invoke(services, StartParameter::class.java) as? StartParameter
                }
                cls = cls.superclass
            }
            null
        }.getOrNull()

    fun configure(task: RewindNestedBuildTask, startParameter: StartParameter) {
        val fwd = computeForwarding(
            projectProperties = startParameter.projectProperties,
            systemProperties = startParameter.systemPropertiesArgs,
            offline = startParameter.isOffline
        )
        task.forwardedBuildArgs.set(fwd.args)
        task.withheldPropertyKeys.set(fwd.withheldKeys)
        if (task is Task) {
            val liveSp = resolveExecutionStartParameter(task)
            if (liveSp !== null && liveSp !== startParameter) {
                customConfiguredTasks.add(task)
            } else {
                customConfiguredTasks.remove(task)
            }
        }
    }

    private val withheldLogged: MutableSet<Task> = Collections.synchronizedSet(Collections.newSetFromMap(WeakHashMap()))

    /**
     * The forwarded arguments of [task]; resolves live execution-time [StartParameter] when running
     * under Gradle so Configuration Cache reuse reflects the current invocation's `-D`/`-P`/`--offline`
     * instead of configuration-time snapshots, and logs withheld sensitive keys once per task execution.
     */
    fun forwardedArgs(task: Task): List<String> {
        val nested = task as? RewindNestedBuildTask ?: return emptyList()
        val liveSp = if (task !in customConfiguredTasks) resolveExecutionStartParameter(task) else null
        val fwd = if (liveSp !== null) {
            computeForwarding(
                projectProperties = liveSp.projectProperties,
                systemProperties = liveSp.systemPropertiesArgs,
                offline = liveSp.isOffline
            )
        } else {
            Forwarding(
                args = nested.forwardedBuildArgs.getOrElse(emptyList()),
                withheldKeys = nested.withheldPropertyKeys.getOrElse(emptyList())
            )
        }
        if (fwd.withheldKeys.isNotEmpty() && withheldLogged.add(task)) {
            task.logger.lifecycle(
                "[rewind] ${task.name}: not forwarding sensitive properties to nested builds: " +
                    "${fwd.withheldKeys.joinToString(", ")} (names contain password/secret/token/key/auth). If the nested " +
                    "build needs them, provide them via gradle.properties or ORG_GRADLE_PROJECT_<name> environment variables."
            )
        }
        return fwd.args
    }

    private val STATE_AXIS_SYS_PROPS = setOf(
        "org.gradle.daemon",
        "org.gradle.caching",
        "org.gradle.configuration-cache",
        "org.gradle.unsafe.isolated-projects"
    )

    private val STATE_AXIS_CLI_FLAGS = setOf(
        "--daemon",
        "--no-daemon",
        "--build-cache",
        "--no-build-cache",
        "--configuration-cache",
        "--no-configuration-cache"
    )

    /**
     * Strips outer state-axis flags (`-Dorg.gradle.{daemon,caching,configuration-cache,unsafe.isolated-projects}`
     * and `--{no-,}{daemon,build-cache,configuration-cache}`) so explicit matrix cell axes never collide with
     * forwarded outer properties.
     */
    fun stripStateAxisArgs(args: List<String>): List<String> =
        args.filterNot { arg ->
            if (arg in STATE_AXIS_CLI_FLAGS) {
                true
            } else if (arg.startsWith("-D")) {
                val propKey = arg.removePrefix("-D").substringBefore('=')
                propKey in STATE_AXIS_SYS_PROPS
            } else {
                false
            }
        }

    /**
     * The failure of a Gradle run: the "* What went wrong:" section bounded at the next `* ` header (so
     * "* Try:" hints are never returned), as its first line plus its `> ` detail lines joined with spaces,
     * capped at [maxChars]. Without such a section, falls back to the first `> ` line, then the last line
     * mentioning FAILED/Exception, then the last line.
     */
    fun extractFailureSummary(output: String, maxChars: Int = 300): String? {
        val raw = output.lines()
        val idx = raw.indexOfFirst { it.trim().startsWith("* What went wrong:") }
        if (idx >= 0) {
            val section = mutableListOf<String>()
            for (line in raw.subList(idx + 1, raw.size)) {
                val t = line.trim()
                if (t.startsWith("* ")) break
                if (t.isNotEmpty()) section.add(t)
            }
            if (section.isNotEmpty()) {
                val details = section.drop(1).filter { it.startsWith("> ") }
                return cap((listOf(section.first()) + details).joinToString(" "), maxChars)
            }
        }
        val lines = raw.map { it.trim() }.filter { it.isNotEmpty() }
        val fallback = lines.firstOrNull { it.startsWith("> ") && !it.startsWith("> Task ") }
            ?: lines.lastOrNull { it.contains("FAILED") || it.contains("Exception") }
            ?: lines.lastOrNull()
        return fallback?.let { cap(it, maxChars) }
    }

    private fun cap(s: String, maxChars: Int): String =
        if (s.length <= maxChars) s else s.take(maxChars - 3) + "..."

    /**
     * Non-null when every nested run failed with the same error: the audited build does not run under the
     * harness at all (missing property, unknown task, broken configuration), which is a harness error and
     * not an order-dependence or hermeticity finding. Returns that shared error.
     */
    fun uniformFailure(runs: List<RewindCheckBuildTask.SeedRun>): String? {
        if (runs.isEmpty() || runs.any { it.passed }) return null
        val summaries = runs.map { it.errorSummary ?: "exitCode=${it.exitCode}" }.distinct()
        return summaries.singleOrNull()
    }

    private val PROPERTY_ARG = Regex("^-([PD])([^=]+)=(.*)$", RegexOption.DOT_MATCHES_ALL)

    /** Placeholder shown instead of a user property value in anything printed, logged or persisted. */
    internal const val REDACTED_VALUE = "<forwarded>"

    /**
     * Display form of a nested command line for messages and reports. Values of user `-Pk=v` / `-Dk=v`
     * arguments are replaced by [REDACTED_VALUE] (the key-name sensitivity filter is only a heuristic, so a
     * credential under an innocuous name must never reach logs or reports); rewind's own `-Prewind.*` /
     * `-Drewind.*` arguments, task names and flags stay readable so the user can rerun. Only the real
     * process argv carries the values.
     */
    fun formatCommand(cmd: List<String>): String =
        cmd.joinToString(" ") { raw ->
            val m = PROPERTY_ARG.matchEntire(raw)
            val arg = if (m != null && !m.groupValues[2].startsWith("rewind.")) {
                "-${m.groupValues[1]}${m.groupValues[2]}=$REDACTED_VALUE"
            } else {
                raw
            }
            if (arg.isEmpty() || arg.any { it.isWhitespace() }) "'$arg'" else arg
        }
}
