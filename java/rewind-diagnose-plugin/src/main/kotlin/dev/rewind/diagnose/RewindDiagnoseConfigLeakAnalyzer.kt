package dev.rewind.diagnose

import org.gradle.api.Project
import org.gradle.api.Task
import org.gradle.api.artifacts.ExternalModuleDependency
import org.gradle.api.internal.TaskInternal
import org.gradle.api.internal.TaskOutputsInternal
import org.gradle.api.tasks.Delete
import org.gradle.api.tasks.diagnostics.AbstractReportTask
import org.gradle.api.tasks.testing.Test
import org.gradle.api.tasks.wrapper.Wrapper
import java.io.File

/**
 * Pure Gradle API configuration-time and task-output leak analyzer for
 * `-Prewind.auditConfigLeaks=true` / `-Drewind.auditConfigLeaks=true`.
 *
 * Detects:
 * - `dynamic_dependency_version`: `+`, `1.+`, `latest.release`, `latest.integration`, `-SNAPSHOT`
 *   in resolvable configurations without resolving them at configuration time.
 * - `absolute_path_input_property`: host-specific paths in `task.inputs.properties`.
 * - `up_to_date_disabled`: `outputs.upToDateWhen { false }` on non-Test tasks.
 * - `missing_task_outputs`: custom non-lifecycle tasks with actions and no declared outputs.
 */
internal object RewindDiagnoseConfigLeakAnalyzer {

    private val BUILTIN_GRADLE_TASK_NAMES = setOf(
        "clean",
        "help",
        "tasks",
        "projects",
        "properties",
        "dependencies",
        "dependencyInsight",
        "buildEnvironment",
        "components",
        "dependentComponents",
        "model",
        "outgoingVariants",
        "resolvableConfigurations",
        "init",
        "wrapper",
        "prepareKotlinBuildScriptModel",
        "kotlinDslAccessorsReport",
        "checkKotlinGradlePluginConfigurationErrors",
        "javaToolchains",
        "updateDaemonJvm"
    )

    private val IGNORED_TASK_GROUPS = setOf("help", "build setup", "IDE")

    private val STANDARD_JAVA_TASK_NAMES = setOf(
        "compileJava",
        "compileTestJava",
        "processResources",
        "processTestResources",
        "jar",
        "test"
    )

    data class ConfigLeakFinding(
        val kind: String,
        val severity: String,
        val projectPath: String,
        val taskPath: String? = null,
        val configurationName: String? = null,
        val propertyKey: String? = null,
        val dependency: String? = null,
        val matchedKind: String? = null,
        val detail: String,
        val remediation: String
    ) {
        fun dedupKey(): String = when (kind) {
            "dynamic_dependency_version" -> "$kind|$projectPath|$dependency"
            "absolute_path_input_property" -> "$kind|$taskPath|$propertyKey"
            "up_to_date_disabled", "missing_task_outputs" -> "$kind|$taskPath"
            else -> "$kind|$projectPath|$taskPath|$propertyKey|$dependency"
        }

        fun toJson(): String {
            val sb = StringBuilder(256)
            sb.append("{\n")
            sb.append("  \"kind\": ").append(RewindDiagnoseService.jsonStringOrNull(kind)).append(",\n")
            sb.append("  \"severity\": ").append(RewindDiagnoseService.jsonStringOrNull(severity)).append(",\n")
            sb.append("  \"projectPath\": ").append(RewindDiagnoseService.jsonStringOrNull(projectPath)).append(",\n")
            sb.append("  \"taskPath\": ").append(RewindDiagnoseService.jsonStringOrNull(taskPath)).append(",\n")
            sb.append("  \"configurationName\": ").append(RewindDiagnoseService.jsonStringOrNull(configurationName)).append(",\n")
            sb.append("  \"propertyKey\": ").append(RewindDiagnoseService.jsonStringOrNull(propertyKey)).append(",\n")
            sb.append("  \"dependency\": ").append(RewindDiagnoseService.jsonStringOrNull(dependency)).append(",\n")
            sb.append("  \"matchedKind\": ").append(RewindDiagnoseService.jsonStringOrNull(matchedKind)).append(",\n")
            sb.append("  \"detail\": ").append(RewindDiagnoseService.jsonStringOrNull(detail)).append(",\n")
            sb.append("  \"remediation\": ").append(RewindDiagnoseService.jsonStringOrNull(remediation)).append("\n")
            sb.append("}")
            return sb.toString()
        }
    }

    private data class DynamicDepKey(
        val projectPath: String,
        val group: String,
        val name: String,
        val version: String
    )

    /**
     * Inspects resolvable configurations in [project] for dynamic or `-SNAPSHOT` external
     * module dependency versions without resolving any configuration.
     */
    fun inspectDynamicDependencies(project: Project): List<ConfigLeakFinding> {
        val projectPath = project.path
        val grouped = LinkedHashMap<DynamicDepKey, LinkedHashSet<String>>()

        for (cfg in project.configurations) {
            val canResolve = runCatching { cfg.isCanBeResolved }.getOrDefault(false)
            if (!canResolve) continue

            val extDeps = runCatching {
                cfg.allDependencies.withType(ExternalModuleDependency::class.java).toList()
            }.getOrDefault(emptyList())

            for (dep in extDeps) {
                val dynamicVersion = findDynamicVersion(dep) ?: continue
                val key = DynamicDepKey(
                    projectPath = projectPath,
                    group = dep.group.orEmpty(),
                    name = dep.name,
                    version = dynamicVersion
                )
                grouped.getOrPut(key) { LinkedHashSet() }.add(cfg.name)
            }
        }

        return grouped.entries
            .sortedWith(
                compareBy<Map.Entry<DynamicDepKey, LinkedHashSet<String>>>(
                    { it.key.projectPath },
                    { it.key.group },
                    { it.key.name },
                    { it.key.version }
                )
            )
            .map { (key, configs) ->
                val coord = if (key.group.isNotEmpty()) {
                    "${key.group}:${key.name}:${key.version}"
                } else {
                    "${key.name}:${key.version}"
                }
                val configSummary = configs.sorted().joinToString(", ")
                val matchedKind = classifyDynamicVersionKind(key.version)
                ConfigLeakFinding(
                    kind = "dynamic_dependency_version",
                    severity = "error",
                    projectPath = key.projectPath,
                    configurationName = configSummary,
                    dependency = coord,
                    matchedKind = matchedKind,
                    detail = "Non-deterministic dependency version '$coord' declared in resolvable configuration(s): $configSummary.",
                    remediation = "Pin '$coord' to an exact immutable release version (or use a Gradle version catalog / dependency locking)."
                )
            }
    }

    internal fun findDynamicVersion(dep: ExternalModuleDependency): String? {
        val candidates = listOfNotNull(
            dep.version,
            runCatching { dep.versionConstraint.requiredVersion }.getOrNull(),
            runCatching { dep.versionConstraint.preferredVersion }.getOrNull(),
            runCatching { dep.versionConstraint.strictVersion }.getOrNull()
        )
        for (raw in candidates) {
            val v = raw.trim()
            if (v.isNotEmpty() && isDynamicVersion(v)) {
                return v
            }
        }
        return null
    }

    internal fun isDynamicVersion(version: String): Boolean {
        val v = version.trim()
        if (v.isEmpty()) return false
        return v == "+" ||
            v.endsWith("+") ||
            v.equals("latest.release", ignoreCase = true) ||
            v.equals("latest.integration", ignoreCase = true) ||
            v.endsWith("-SNAPSHOT", ignoreCase = true)
    }

    private fun classifyDynamicVersionKind(version: String): String = when {
        version.endsWith("-SNAPSHOT", ignoreCase = true) -> "snapshot"
        version.equals("latest.release", ignoreCase = true) ||
            version.equals("latest.integration", ignoreCase = true) -> "latest"
        else -> "plus_range"
    }

    /**
     * Inspects `task.inputs.properties` for host-specific absolute path leaks.
     */
    fun inspectTaskInputProperties(task: Task, rootDir: File): List<ConfigLeakFinding> {
        if (task.name.startsWith("rewind")) return emptyList()
        val inputProps = RewindCacheExplainAnalyzer.snapshotInputProperties(task)
        if (inputProps.isEmpty()) return emptyList()

        val leaks = RewindCacheExplainAnalyzer.detectAbsolutePathLeaks(
            task = task,
            inputProperties = inputProps,
            projectDir = task.project.projectDir,
            rootDir = rootDir
        )
        if (leaks.isEmpty()) return emptyList()

        val projectPath = task.project.path
        val isStandardJavaTask = task.name in STANDARD_JAVA_TASK_NAMES
        return leaks.mapNotNull { leak ->
            if (isStandardJavaTask && isStandardJavaInternalProperty(leak.propertyKey)) {
                return@mapNotNull null
            }
            ConfigLeakFinding(
                kind = "absolute_path_input_property",
                severity = "error",
                projectPath = projectPath,
                taskPath = task.path,
                propertyKey = leak.propertyKey,
                matchedKind = leak.matchedKind,
                detail = "Task ${task.path} input property '${leak.propertyKey}' embeds host-specific ${leak.matchedKind} path: ${leak.value}",
                remediation = "Replace absolute path input '${leak.propertyKey}' with a relative path, @InputFile/@InputDirectory with PathSensitivity.RELATIVE, or a normalized value."
            )
        }
    }

    private fun isStandardJavaInternalProperty(propertyKey: String): Boolean =
        propertyKey.startsWith("options.sourcepath") ||
            propertyKey.startsWith("options.generatedSourceOutputDirectory") ||
            propertyKey == "sourceCompatibility" ||
            propertyKey == "targetCompatibility"

    /**
     * Checks whether [task] has `outputs.upToDateWhen` returning false at execution time.
     */
    fun inspectUpToDateDisabled(task: Task): ConfigLeakFinding? {
        if (task is Test) return null
        if (task.name.startsWith("rewind")) return null
        if (task.actions.isEmpty()) return null

        val outputsInternal = task.outputs as? TaskOutputsInternal ?: return null
        val taskInternal = task as? TaskInternal ?: return null
        val upToDateSpec = runCatching { outputsInternal.upToDateSpec }.getOrNull() ?: return null
        val disabled = runCatching { !upToDateSpec.isEmpty && !upToDateSpec.isSatisfiedBy(taskInternal) }.getOrDefault(false)
        if (!disabled) return null

        return createUpToDateDisabledFinding(projectPath = task.project.path, taskPath = task.path)
    }

    /**
     * Builds an `up_to_date_disabled` finding from a task path (used both at `afterExecute` and
     * from `TaskFinishEvent.executionReasons` under Configuration Cache warm runs).
     */
    fun createUpToDateDisabledFinding(projectPath: String, taskPath: String): ConfigLeakFinding =
        ConfigLeakFinding(
            kind = "up_to_date_disabled",
            severity = "error",
            projectPath = projectPath,
            taskPath = taskPath,
            detail = "Task $taskPath disables incremental/up-to-date checks via outputs.upToDateWhen { false }.",
            remediation = "Remove outputs.upToDateWhen { false } on $taskPath and model all inputs/outputs declaratively."
        )

    /**
     * Checks custom non-lifecycle tasks with actions that declare no outputs.
     */
    fun inspectMissingTaskOutputs(task: Task): ConfigLeakFinding? {
        if (task.actions.isEmpty()) return null
        if (task is Test || task is Delete || task is Wrapper || task is AbstractReportTask) return null
        if (task.name.startsWith("rewind")) return null
        if (task.name in BUILTIN_GRADLE_TASK_NAMES) return null
        if (task.group in IGNORED_TASK_GROUPS) return null

        val filesEmpty = runCatching { task.outputs.files.isEmpty }.getOrDefault(false)
        val hasOutput = runCatching { task.outputs.hasOutput }.getOrDefault(true)
        if (!filesEmpty && hasOutput) return null

        return ConfigLeakFinding(
            kind = "missing_task_outputs",
            severity = "warning",
            projectPath = task.project.path,
            taskPath = task.path,
            detail = "Custom task ${task.path} defines actions without any declared outputs, preventing up-to-date and build-cache reuse.",
            remediation = "Declare outputs on ${task.path} using @OutputFile/@OutputDirectory or outputs.file(...)/outputs.dir(...)."
        )
    }
}
