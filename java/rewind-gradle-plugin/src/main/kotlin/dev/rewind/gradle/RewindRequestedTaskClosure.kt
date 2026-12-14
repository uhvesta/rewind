package dev.rewind.gradle

import org.gradle.api.Project
import org.gradle.api.Task
import java.util.Collections
import java.util.IdentityHashMap
import java.util.regex.Pattern

/**
 * Computes the set of tasks a Gradle invocation will actually schedule (the transitive closure of the
 * requested tasks over `taskDependencies` and `finalizedBy`) without realizing unrelated tasks.
 *
 * Seeded task ordering must only look at this set: realizing and resolving every task of the build
 * (for example publish tasks that are not requested) makes Gradle treat their repository credentials as
 * required and defeats configuration avoidance (F-BUILD-05).
 */
internal object RewindRequestedTaskClosure {

    /**
     * Returns the tasks reachable from the requested task names (or the default project's
     * `defaultTasks` when none were given) plus any explicitly requested [extraTokens], restricted to
     * [allowedProjects] of this build and sorted by path. Tasks excluded with `-x` are neither roots
     * nor traversed. Names that cannot be resolved are skipped (Gradle itself reports them); nothing
     * falls back to realizing every task.
     *
     * Callers computing the scheduled closure for ordering constraints (`forceTaskOrder` /
     * `swapTaskPair`) must NOT pass those constraint endpoints as [extraTokens], because unscheduled
     * endpoints must not be pulled into the scheduled task set.
     */
    fun compute(
        rootProject: Project,
        allowedProjects: Collection<Project>,
        extraTokens: Collection<String> = emptyList(),
        isExcluded: (Task) -> Boolean
    ): List<Task> {
        val defaultProject = findDefaultProject(rootProject)
        val requested = rootProject.gradle.startParameter.taskNames
            .map { it.trim() }
            .filter { it.isNotEmpty() && !it.startsWith("-") }
        val tokens = (if (requested.isEmpty()) defaultProject.defaultTasks.toList() else requested) + extraTokens
        val allowedPaths = allowedProjects.mapTo(HashSet()) { it.path }

        fun belongsToBuild(task: Task): Boolean = runCatching {
            task.project.rootProject === rootProject && task.project.path in allowedPaths
        }.getOrDefault(false)

        val visited = LinkedHashMap<String, Task>()
        val queue = ArrayDeque<Task>()
        fun offer(task: Task) {
            if (!belongsToBuild(task) || runCatching { isExcluded(task) }.getOrDefault(false)) return
            if (visited.putIfAbsent(task.path, task) == null) {
                queue.add(task)
            }
        }
        for (token in tokens) {
            val resolved = runCatching { resolveRequestedName(rootProject, defaultProject, token, allowedPaths) }
                .getOrDefault(emptyList())
            resolved.forEach(::offer)
        }
        while (queue.isNotEmpty()) {
            val task = queue.removeFirst()
            scheduledDependencies(task).forEach(::offer)
            scheduledFinalizers(task).forEach(::offer)
        }
        return visited.values.sortedBy { it.path }
    }

    /** The project Gradle resolves unqualified and relative task names against (`currentDir`, else root). */
    fun findDefaultProject(rootProject: Project): Project {
        val currentDir = runCatching { rootProject.gradle.startParameter.currentDir.canonicalFile }.getOrNull()
            ?: return rootProject
        return rootProject.allprojects.firstOrNull { p ->
            runCatching { p.projectDir.canonicalFile == currentDir }.getOrDefault(false)
        } ?: rootProject
    }

    /**
     * Resolves one requested task name the way Gradle selects tasks: `:a:b:name` (or `a:name` relative to
     * [defaultProject]) selects that project's task; an unqualified `name` selects the task of that name in
     * [defaultProject] and every project below it. Project and task segments may be abbreviated
     * ([matchName]). Only the matched tasks are realized.
     */
    fun resolveRequestedName(
        rootProject: Project,
        defaultProject: Project,
        rawToken: String,
        allowedPaths: Set<String>? = null
    ): List<Task> {
        val token = rawToken.trim()
        if (token.isEmpty() || token.startsWith("-")) return emptyList()
        if (token.contains(':')) {
            val projectPart = token.substringBeforeLast(':')
            val taskPart = token.substringAfterLast(':')
            if (taskPart.isEmpty()) return emptyList()
            var project: Project = if (projectPart.startsWith(":") || projectPart.isEmpty()) rootProject else defaultProject
            for (segment in projectPart.split(':').filter { it.isNotEmpty() }) {
                val childName = matchName(segment, project.childProjects.keys) ?: return emptyList()
                project = project.childProjects.getValue(childName)
            }
            if (allowedPaths != null && project.path !in allowedPaths) return emptyList()
            val taskName = matchName(taskPart, project.tasks.names) ?: return emptyList()
            return listOfNotNull(runCatching { project.tasks.named(taskName).get() }.getOrNull())
        }
        val projects = defaultProject.allprojects
            .filter { allowedPaths == null || it.path in allowedPaths }
            .sortedBy { it.path }
        val allNames = projects.flatMapTo(HashSet()) { it.tasks.names }
        val taskName = matchName(token, allNames) ?: return emptyList()
        return projects.mapNotNull { p ->
            if (taskName in p.tasks.names) runCatching { p.tasks.named(taskName).get() }.getOrNull() else null
        }
    }

    /**
     * Gradle-style name matching (mirrors `org.gradle.util.internal.NameMatcher`): an exact match wins;
     * otherwise a unique camel-case match (`cJ` -> `compileJava`, `compJ` -> `compileJava`); otherwise a
     * unique case-insensitive or case-insensitive camel-case prefix match. Ambiguous or absent -> null.
     */
    fun matchName(pattern: String, candidates: Collection<String>): String? {
        if (pattern.isEmpty()) return null
        if (pattern in candidates) return pattern
        val camel = camelCasePattern(pattern)
        val insensitive = Pattern.compile(camel.pattern(), Pattern.CASE_INSENSITIVE)
        val matches = sortedSetOf<String>()
        val caseInsensitiveMatches = sortedSetOf<String>()
        for (candidate in candidates) {
            if (candidate.equals(pattern, ignoreCase = true)) {
                caseInsensitiveMatches.add(candidate)
            }
            if (camel.matcher(candidate).matches()) {
                matches.add(candidate)
            } else if (insensitive.matcher(candidate).lookingAt()) {
                caseInsensitiveMatches.add(candidate)
            }
        }
        if (matches.size == 1) return matches.first()
        if (matches.isEmpty() && caseInsensitiveMatches.size == 1) return caseInsensitiveMatches.first()
        return null
    }

    private val BOUNDARY: Pattern =
        Pattern.compile("((^|\\p{Punct})\\p{javaLowerCase}+)|(\\p{javaUpperCase}\\p{javaLowerCase}*)")

    private fun camelCasePattern(name: String): Pattern {
        val matcher = BOUNDARY.matcher(name)
        var pos = 0
        val builder = StringBuilder()
        while (matcher.find()) {
            val prefix = name.substring(pos, matcher.start())
            if (prefix.isNotEmpty()) builder.append(Pattern.quote(prefix))
            builder.append(Pattern.quote(matcher.group()))
            builder.append("[\\p{javaLowerCase}\\p{Digit}]*")
            pos = matcher.end()
        }
        builder.append(Pattern.quote(name.substring(pos)))
        return Pattern.compile(builder.toString())
    }

    /**
     * The tasks Gradle schedules because of [task]: `taskDependencies` (which already covers input
     * files and classpath build dependencies). When that resolution fails in `projectsEvaluated` (for
     * example a `Javadoc` classpath touching a `Configuration` without the project lock), falls back to
     * walking the raw `dependsOn` entries plus input build dependencies so explicit edges are not lost.
     */
    fun scheduledDependencies(task: Task): Set<Task> {
        val deps = runCatching { task.taskDependencies.getDependencies(task) }.getOrNull()
        if (deps != null) return deps.filterTo(LinkedHashSet()) { it !== task }
        val out = LinkedHashSet<Task>()
        collectRaw(task, task.dependsOn, out, Collections.newSetFromMap(IdentityHashMap()))
        runCatching { task.inputs.files.buildDependencies.getDependencies(task) }.getOrNull()?.let { out.addAll(it) }
        out.remove(task)
        return out
    }

    fun scheduledFinalizers(task: Task): Set<Task> {
        val finals = runCatching { task.finalizedBy.getDependencies(task) }.getOrNull()
        if (finals != null) return finals.filterTo(LinkedHashSet()) { it !== task }
        val out = LinkedHashSet<Task>()
        collectRaw(task, task.finalizedBy, out, Collections.newSetFromMap(IdentityHashMap()))
        out.remove(task)
        return out
    }

    private fun collectRaw(owner: Task, raw: Any?, out: MutableSet<Task>, visited: MutableSet<Any>) {
        if (raw == null || !visited.add(raw)) return
        when (raw) {
            is Task -> out.add(raw)
            is org.gradle.api.tasks.TaskProvider<*> -> runCatching { raw.get() }.getOrNull()?.let { out.add(it) }
            is CharSequence -> {
                val token = raw.toString().trim()
                if (token.isNotEmpty()) {
                    val found = runCatching { owner.project.tasks.findByPath(token) }.getOrNull()
                        ?: if (token.startsWith(":")) {
                            runCatching { owner.project.rootProject.tasks.findByPath(token) }.getOrNull()
                        } else {
                            null
                        }
                    if (found != null) {
                        out.add(found)
                    }
                }
            }
            is org.gradle.api.tasks.TaskDependency ->
                runCatching { raw.getDependencies(owner) }.getOrNull()?.let { out.addAll(it) }
            is org.gradle.api.Buildable ->
                runCatching { raw.buildDependencies.getDependencies(owner) }.getOrNull()?.let { out.addAll(it) }
            is org.gradle.api.provider.Provider<*> -> collectRaw(owner, runCatching { raw.orNull }.getOrNull(), out, visited)
            is java.util.concurrent.Callable<*> -> collectRaw(owner, runCatching { raw.call() }.getOrNull(), out, visited)
            is Function0<*> -> collectRaw(owner, runCatching { raw.invoke() }.getOrNull(), out, visited)
            is Iterable<*> -> for (elem in raw) collectRaw(owner, elem, out, visited)
            is Array<*> -> for (elem in raw) collectRaw(owner, elem, out, visited)
        }
    }
}
