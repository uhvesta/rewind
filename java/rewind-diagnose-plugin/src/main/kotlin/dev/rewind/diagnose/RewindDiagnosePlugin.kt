package dev.rewind.diagnose

import org.gradle.api.Action
import org.gradle.api.Plugin
import org.gradle.api.Project
import org.gradle.api.Task
import org.gradle.api.execution.TaskExecutionGraph
import org.gradle.api.execution.TaskExecutionListener
import org.gradle.api.file.Directory
import org.gradle.api.invocation.Gradle
import org.gradle.api.provider.Provider
import org.gradle.api.tasks.TaskState
import org.gradle.api.tasks.testing.Test
import org.gradle.api.tasks.testing.TestDescriptor
import org.gradle.api.tasks.testing.TestListener
import org.gradle.api.tasks.testing.TestResult
import org.gradle.build.event.BuildEventsListenerRegistry
import java.util.Collections
import java.util.WeakHashMap
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.atomic.AtomicBoolean
import javax.inject.Inject

/**
 * Standalone, zero-overhead Gradle plugin `dev.rewind.diagnose` that captures task and test
 * failures into `build/reports/rewind/failure-report.json` without touching task caching,
 * JVM args, fork settings, or execution order.
 *
 * When `-Prewind.auditCache=true` or `-Prewind.auditTaskOverlap=true` (or `-Drewind.*`) is
 * passed, it passively observes task cache outcomes and/or static graph I/O overlaps and
 * writes `build/reports/rewind/hermeticity-report.json`.
 */
abstract class RewindDiagnosePlugin @Inject constructor(
    private val listenerRegistry: BuildEventsListenerRegistry
) : Plugin<Project> {

    private class BuildState {
        val hasRewindJvm = AtomicBoolean(false)
        val rootRewindJvmHooked = AtomicBoolean(false)
        val overlapHooked = AtomicBoolean(false)
        val ccConfigLeakHooked = AtomicBoolean(false)
        val taskListenerHooked = AtomicBoolean(false)
        val overlapFindingsJson = CopyOnWriteArrayList<String>()
        val configLeakFindings = ConcurrentHashMap<String, RewindDiagnoseConfigLeakAnalyzer.ConfigLeakFinding>()
        val knownTestTaskPaths: MutableSet<String> = ConcurrentHashMap.newKeySet()
    }

    override fun apply(project: Project) {
        val rootProjectDir = runCatching { project.isolated.rootProject.projectDirectory }
            .getOrElse { project.rootProject.layout.projectDirectory }
        val outputFile = rootProjectDir.file("build/reports/rewind/failure-report.json")
        val hermeticityOutputFile = rootProjectDir.file("build/reports/rewind/hermeticity-report.json")
        val cacheFingerprintsFile = rootProjectDir.file("build/reports/rewind/cache-fingerprints.json")
        val cacheFingerprintsPrevFile = rootProjectDir.file("build/reports/rewind/cache-fingerprints.prev.json")
        val cacheExplainOutputFile = rootProjectDir.file("build/reports/rewind/cache-explain.json")
        val taskOrderSeedProvider = project.providers.gradleProperty("rewind.taskOrderSeed")
            .orElse(project.providers.systemProperty("rewind.taskOrderSeed"))
        val rewindSeedProvider = project.providers.gradleProperty("rewind.seed")
            .orElse(project.providers.systemProperty("rewind.seed"))

        val isolatedProjects = isIsolatedProjectsEnabled(project)
        val ccRequested = isConfigurationCacheRequested(project) || isolatedProjects
        val auditCache = isBooleanFlagEnabled(project, "rewind.auditCache")
        val auditTaskOverlap = isBooleanFlagEnabled(project, "rewind.auditTaskOverlap")
        val auditConfigLeaks = isBooleanFlagEnabled(project, "rewind.auditConfigLeaks")
        val explainCache = isBooleanFlagEnabled(project, "rewind.explainCache")
        val auditEnabled = auditCache || auditTaskOverlap || auditConfigLeaks || explainCache

        val isOrchestratorTask = project.gradle.startParameter.taskNames.any { taskName ->
            taskName.substringAfterLast(':') in ORCHESTRATOR_TASK_NAMES
        }

        val buildState = if (auditEnabled) stateFor(project.gradle) else null
        if (buildState != null) {
            if (project.plugins.hasPlugin("dev.rewind.jvm")) {
                buildState.hasRewindJvm.set(true)
            }
            project.plugins.withId("dev.rewind.jvm") {
                buildState.hasRewindJvm.set(true)
            }
            if (!isolatedProjects && buildState.rootRewindJvmHooked.compareAndSet(false, true)) {
                if (project.rootProject.plugins.hasPlugin("dev.rewind.jvm")) {
                    buildState.hasRewindJvm.set(true)
                }
                project.rootProject.plugins.withId("dev.rewind.jvm") {
                    buildState.hasRewindJvm.set(true)
                }
            }
            if (auditConfigLeaks) {
                val configLeakMap = buildState.configLeakFindings
                val inspectProjectConfigs: (Project) -> Unit = { evaluatedProject ->
                    val findings = RewindDiagnoseConfigLeakAnalyzer.inspectDynamicDependencies(evaluatedProject)
                    findings.forEach { finding ->
                        configLeakMap.putIfAbsent(finding.dedupKey(), finding)
                    }
                }
                if (project.state.executed) {
                    inspectProjectConfigs(project)
                } else {
                    project.afterEvaluate(Action<Project> { inspectProjectConfigs(this) })
                }
            }
        }

        val serviceProvider = project.gradle.sharedServices.registerIfAbsent(
            SERVICE_NAME,
            RewindDiagnoseService::class.java
        ) {
            parameters.outputFile.set(outputFile)
            parameters.gradleVersion.set(project.gradle.gradleVersion)
            parameters.javaVersion.set(System.getProperty("java.version").orEmpty())
            parameters.taskOrderSeed.set(taskOrderSeedProvider)
            parameters.rewindSeed.set(rewindSeedProvider)
            parameters.auditCache.set(auditCache)
            parameters.auditTaskOverlap.set(auditTaskOverlap)
            parameters.auditConfigLeaks.set(auditConfigLeaks)
            parameters.explainCache.set(explainCache && !ccRequested)
            parameters.hermeticityOutputFile.set(hermeticityOutputFile)
            parameters.cacheFingerprintsFile.set(cacheFingerprintsFile)
            parameters.cacheFingerprintsPrevFile.set(cacheFingerprintsPrevFile)
            parameters.cacheExplainOutputFile.set(cacheExplainOutputFile)

            if (buildState != null) {
                val hasRewindJvmRef = buildState.hasRewindJvm
                val overlapListRef = buildState.overlapFindingsJson
                val configLeakMapRef = buildState.configLeakFindings
                val testPathsRef = buildState.knownTestTaskPaths

                parameters.buildTasks.set(project.gradle.startParameter.taskNames.toList())
                parameters.osName.set(System.getProperty("os.name").orEmpty())
                parameters.osArch.set(System.getProperty("os.arch").orEmpty())
                parameters.skipHermeticityReport.set(
                    project.providers.provider { isOrchestratorTask || hasRewindJvmRef.get() }
                )
                parameters.staticOverlapFindingsJson.set(
                    project.providers.provider { overlapListRef.toList() }
                )
                parameters.staticConfigLeakFindingsJson.set(
                    project.providers.provider {
                        configLeakMapRef.entries
                            .sortedBy { it.key }
                            .map { it.value.toJson() }
                    }
                )
                parameters.knownTestTaskPaths.set(
                    project.providers.provider { testPathsRef.toList() }
                )
            } else {
                parameters.buildTasks.set(emptyList())
                parameters.osName.set("")
                parameters.osArch.set("")
                parameters.skipHermeticityReport.set(true)
                parameters.staticOverlapFindingsJson.set(emptyList())
                parameters.staticConfigLeakFindingsJson.set(emptyList())
                parameters.knownTestTaskPaths.set(emptyList())
            }
        }

        if (buildState != null) {
            val rootDirForAnalysis = rootProjectDir.asFile
            if (auditTaskOverlap && !isolatedProjects && buildState.overlapHooked.compareAndSet(false, true)) {
                val overlapListRef = buildState.overlapFindingsJson
                project.gradle.taskGraph.whenReady(
                    Action<TaskExecutionGraph> {
                        val findings = RewindDiagnoseOverlapAnalyzer.analyze(this, rootDirForAnalysis)
                        overlapListRef.clear()
                        findings.forEach { finding ->
                            overlapListRef.add(finding.toJson())
                        }
                    }
                )
            }
            if (ccRequested && auditConfigLeaks && !isolatedProjects && !isOrchestratorTask &&
                buildState.ccConfigLeakHooked.compareAndSet(false, true)
            ) {
                val configLeakMapRef = buildState.configLeakFindings
                val hasRewindJvmRef = buildState.hasRewindJvm
                project.gradle.taskGraph.whenReady(
                    Action<TaskExecutionGraph> {
                        if (hasRewindJvmRef.get()) return@Action
                        for (task in allTasks) {
                            RewindDiagnoseConfigLeakAnalyzer.inspectTaskInputProperties(task, rootDirForAnalysis)
                                .forEach { finding -> configLeakMapRef.putIfAbsent(finding.dedupKey(), finding) }
                            RewindDiagnoseConfigLeakAnalyzer.inspectMissingTaskOutputs(task)
                                ?.let { finding -> configLeakMapRef.putIfAbsent(finding.dedupKey(), finding) }
                        }
                    }
                )
            }
            if (!ccRequested && !isolatedProjects && !isOrchestratorTask &&
                (explainCache || auditConfigLeaks) &&
                buildState.taskListenerHooked.compareAndSet(false, true)
            ) {
                val hasRewindJvmRef = buildState.hasRewindJvm
                project.gradle.taskGraph.addTaskExecutionListener(
                    object : TaskExecutionListener {
                        override fun beforeExecute(task: Task) {
                            if (hasRewindJvmRef.get()) return
                            if (task.name == "rewindExplainCache") return
                            val service = serviceProvider.get()
                            if (explainCache && task.actions.isNotEmpty()) {
                                val snapshot = RewindCacheExplainAnalyzer.snapshotTask(task, rootDirForAnalysis)
                                service.recordTaskFingerprint(snapshot)
                            }
                            if (auditConfigLeaks && service.markTaskInputsInspected(task.path)) {
                                RewindDiagnoseConfigLeakAnalyzer.inspectTaskInputProperties(task, rootDirForAnalysis)
                                    .forEach { service.recordConfigLeakFinding(it) }
                            }
                        }

                        override fun afterExecute(task: Task, state: TaskState) {
                            if (hasRewindJvmRef.get()) return
                            if (task.name == "rewindExplainCache") return
                            val service = serviceProvider.get()
                            if (explainCache && task.actions.isNotEmpty() && !service.hasTaskFingerprint(task.path)) {
                                val snapshot = RewindCacheExplainAnalyzer.snapshotTask(task, rootDirForAnalysis)
                                service.recordTaskFingerprint(snapshot)
                            }
                            if (auditConfigLeaks) {
                                if (service.markTaskInputsInspected(task.path)) {
                                    RewindDiagnoseConfigLeakAnalyzer.inspectTaskInputProperties(task, rootDirForAnalysis)
                                        .forEach { service.recordConfigLeakFinding(it) }
                                }
                                if (task.actions.isNotEmpty() && !state.skipped) {
                                    if (state.failure == null) {
                                        RewindDiagnoseConfigLeakAnalyzer.inspectUpToDateDisabled(task)
                                            ?.let { service.recordConfigLeakFinding(it) }
                                    }
                                    RewindDiagnoseConfigLeakAnalyzer.inspectMissingTaskOutputs(task)
                                        ?.let { service.recordConfigLeakFinding(it) }
                                }
                            }
                        }
                    }
                )
            }
        }

        listenerRegistry.onTaskCompletion(serviceProvider)

        project.tasks.withType(Test::class.java).configureEach {
            usesService(serviceProvider)
            val taskPath = path
            buildState?.knownTestTaskPaths?.add(taskPath)
            val junitXmlDirProvider = reports.junitXml.outputLocation
            addTestListener(DiagnoseTestListener(serviceProvider, taskPath, junitXmlDirProvider))
        }
    }

    private fun isBooleanFlagEnabled(project: Project, propertyName: String): Boolean {
        val value = project.providers.gradleProperty(propertyName)
            .orElse(project.providers.systemProperty(propertyName))
            .orNull
        return value.equals("true", ignoreCase = true)
    }

    private fun isIsolatedProjectsEnabled(project: Project): Boolean =
        isBooleanFlagEnabled(project, "org.gradle.unsafe.isolated-projects") ||
            isBooleanFlagEnabled(project, "org.gradle.isolated-projects")

    private fun isConfigurationCacheRequested(project: Project): Boolean {
        val startParam = project.gradle.startParameter
        val viaMethod = runCatching {
            startParam.javaClass.getMethod("isConfigurationCacheRequested").invoke(startParam) as? Boolean
        }.getOrNull()
        if (viaMethod != null) return viaMethod
        val viaOption = runCatching {
            val opt = startParam.javaClass.getMethod("getConfigurationCache").invoke(startParam)
            opt?.javaClass?.getMethod("get")?.invoke(opt) as? Boolean
        }.getOrNull()
        if (viaOption != null) return viaOption
        return isBooleanFlagEnabled(project, "org.gradle.configuration-cache") ||
            isBooleanFlagEnabled(project, "org.gradle.unsafe.configuration-cache")
    }

    private class DiagnoseTestListener(
        private val serviceProvider: Provider<RewindDiagnoseService>,
        private val taskPath: String,
        private val junitXmlDirProvider: Provider<Directory>
    ) : TestListener {
        override fun beforeSuite(suite: TestDescriptor) {}
        override fun afterSuite(suite: TestDescriptor, result: TestResult) {}
        override fun beforeTest(testDescriptor: TestDescriptor) {}

        override fun afterTest(testDescriptor: TestDescriptor, result: TestResult) {
            if (result.resultType != TestResult.ResultType.FAILURE) {
                return
            }
            val failure = result.failures.firstOrNull()
            val rawThrowable = failure?.rawFailure ?: result.exceptions.firstOrNull()
            val exceptionClass = failure?.details?.className?.takeIf { it.isNotBlank() }
                ?: extractExceptionClassName(rawThrowable)
            val message = failure?.details?.message ?: rawThrowable?.message
            val stackTraceTop = extractStackTraceTop(rawThrowable, failure?.details?.stacktrace)
            val methodName = testDescriptor.name.substringBefore('(').trim().ifEmpty { testDescriptor.name }
            val junitXmlDir = junitXmlDirProvider.orNull?.asFile

            serviceProvider.get().recordFailedTest(
                taskPath = taskPath,
                className = testDescriptor.className,
                methodName = methodName,
                exceptionClass = exceptionClass,
                message = message,
                stackTraceTop = stackTraceTop,
                junitXmlDir = junitXmlDir
            )
        }
    }

    internal companion object {
        internal const val SERVICE_NAME = "rewindDiagnoseService"
        private const val MAX_STACK_FRAMES = 20
        private val ORCHESTRATOR_TASK_NAMES = setOf(
            "rewindAuditBuild",
            "rewindAuditCodegen",
            "rewindCheckBuild",
            "rewindExplainCache"
        )
        private val buildStates: MutableMap<Gradle, BuildState> =
            Collections.synchronizedMap(WeakHashMap<Gradle, BuildState>())

        private fun stateFor(gradle: Gradle): BuildState =
            synchronized(buildStates) {
                buildStates.getOrPut(gradle) { BuildState() }
            }

        internal fun extractExceptionClassName(throwable: Throwable?): String? {
            if (throwable == null) return null
            val rawName = throwable.javaClass.name
            if (rawName.startsWith("org.gradle.internal.serialize.Placeholder")) {
                val original = runCatching {
                    throwable.javaClass.getMethod("getExceptionClassName").invoke(throwable) as? String
                }.getOrNull()
                if (!original.isNullOrBlank()) {
                    return original
                }
            }
            return rawName
        }

        internal fun extractStackTraceTop(throwable: Throwable?, formattedStacktrace: String?): List<String> {
            val frames = throwable?.stackTrace
            if (frames != null && frames.isNotEmpty()) {
                return frames.take(MAX_STACK_FRAMES).map { it.toString() }
            }
            if (formattedStacktrace.isNullOrBlank()) {
                return emptyList()
            }
            val parsed = formattedStacktrace
                .lineSequence()
                .map { it.trim() }
                .filter { it.startsWith("at ") }
                .map { it.removePrefix("at ").trim() }
                .take(MAX_STACK_FRAMES)
                .toList()
            if (parsed.isNotEmpty()) {
                return parsed
            }
            return formattedStacktrace
                .lineSequence()
                .map { it.trim() }
                .filter { it.isNotEmpty() }
                .take(MAX_STACK_FRAMES)
                .toList()
        }
    }
}
