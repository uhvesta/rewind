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
import org.gradle.api.tasks.AbstractCopyTask
import org.gradle.api.tasks.AbstractExecTask
import org.gradle.api.tasks.Delete
import org.gradle.api.tasks.JavaExec
import org.gradle.api.tasks.TaskState
import org.gradle.api.tasks.bundling.AbstractArchiveTask
import org.gradle.api.tasks.compile.AbstractCompile
import org.gradle.api.tasks.javadoc.Javadoc
import org.gradle.api.tasks.testing.Test
import org.gradle.api.tasks.testing.TestDescriptor
import org.gradle.api.tasks.testing.TestListener
import org.gradle.api.tasks.testing.TestResult
import org.gradle.api.tasks.wrapper.Wrapper
import org.gradle.build.event.BuildEventsListenerRegistry
import java.io.File
import java.nio.charset.StandardCharsets
import java.security.MessageDigest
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
 * When `-Prewind.auditCache=true`, `-Prewind.auditTaskOverlap=true`, `-Prewind.auditConfigLeaks=true`,
 * `-Prewind.auditConfigIo=true`, or `-Prewind.traceTaskIo=true` (or `-Drewind.*`) is passed, it
 * passively observes task outcomes, overlaps, configuration/input leaks, and execution-time I/O
 * and writes `build/reports/rewind/hermeticity-report.json`.
 */
abstract class RewindDiagnosePlugin @Inject constructor(
    private val listenerRegistry: BuildEventsListenerRegistry
) : Plugin<Project> {

    private class ForkedMetadataState {
        val hooked = AtomicBoolean(false)
        val metadataByTaskPath = ConcurrentHashMap<String, String>()
    }

    private class BuildState {
        val buildStartTimeMillis = System.currentTimeMillis()
        val hasRewindJvm = AtomicBoolean(false)
        val rootRewindJvmHooked = AtomicBoolean(false)
        val overlapHooked = AtomicBoolean(false)
        val graphSnapshotHooked = AtomicBoolean(false)
        val graphConfigLeakHooked = AtomicBoolean(false)
        val configIoWrapperHooked = AtomicBoolean(false)
        val configIoHooked = AtomicBoolean(false)
        val taskListenerHooked = AtomicBoolean(false)
        val serviceRealizeHooked = AtomicBoolean(false)

        @Volatile
        var configIoSysPropWrapper: RewindDiagnoseConfigLeakAnalyzer.TrackingPropertiesWrapper? = null
        val capturedConfigSysProps: MutableSet<String> = ConcurrentHashMap.newKeySet()

        val overlapFindingsJson = CopyOnWriteArrayList<String>()
        val taskGraphNodesJson = CopyOnWriteArrayList<String>()
        val declaredTaskIoSnapshotsJson = CopyOnWriteArrayList<String>()
        val configLeakFindings = ConcurrentHashMap<String, RewindDiagnoseConfigLeakAnalyzer.ConfigLeakFinding>()
        val configIoFindings = ConcurrentHashMap<String, RewindDiagnoseConfigLeakAnalyzer.ConfigIoFinding>()
        val runtimeClasspathIgnorePatterns: MutableSet<String> = ConcurrentHashMap.newKeySet()
        val projectDirs: MutableSet<String> = ConcurrentHashMap.newKeySet()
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
        val auditConfigIo = isBooleanFlagEnabled(project, "rewind.auditConfigIo")
        val traceTaskIo = isBooleanFlagEnabled(project, "rewind.traceTaskIo")
        val explainCache = isBooleanFlagEnabled(project, "rewind.explainCache")
        val auditEnabled = auditCache || auditTaskOverlap || auditConfigLeaks || auditConfigIo || traceTaskIo || explainCache

        val isOrchestratorTask = project.gradle.startParameter.taskNames.any { taskName ->
            taskName.substringAfterLast(':') in ORCHESTRATOR_TASK_NAMES
        }

        val buildState = if (auditEnabled) stateFor(project.gradle) else null
        val forkedMetadataState = forkedMetadataStateFor(project.gradle)
        if (buildState != null) {
            buildState.projectDirs.add(project.projectDir.absolutePath)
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

            if (auditConfigIo && !isOrchestratorTask && buildState.configIoWrapperHooked.compareAndSet(false, true)) {
                val capturedSet = buildState.capturedConfigSysProps
                buildState.configIoSysPropWrapper =
                    RewindDiagnoseConfigLeakAnalyzer.installPropertiesWrapper { propKey ->
                        capturedSet.add(propKey)
                    }
            }

            if (auditConfigLeaks || isolatedProjects) {
                val configLeakMap = buildState.configLeakFindings
                val rootDirForEval = rootProjectDir.asFile
                val inspectProjectConfigs: (Project) -> Unit = { evaluatedProject ->
                    buildState.projectDirs.add(evaluatedProject.projectDir.absolutePath)
                    if (auditConfigLeaks) {
                        RewindDiagnoseConfigLeakAnalyzer.inspectDynamicDependencies(evaluatedProject)
                            .forEach { configLeakMap.putIfAbsent(it.dedupKey(), it) }
                        RewindDiagnoseConfigLeakAnalyzer.inspectMavenLocalRepositories(evaluatedProject)
                            .forEach { configLeakMap.putIfAbsent(it.dedupKey(), it) }
                        buildState.runtimeClasspathIgnorePatterns.addAll(
                            RewindDiagnoseConfigLeakAnalyzer.extractRuntimeClasspathIgnorePatterns(evaluatedProject)
                        )
                        if (isolatedProjects) {
                            RewindDiagnoseConfigLeakAnalyzer.inspectRuntimeClasspathNormalization(evaluatedProject)
                                .forEach { configLeakMap.putIfAbsent(it.dedupKey(), it) }
                            RewindDiagnoseConfigLeakAnalyzer.inspectBrokenProviderTaskWiring(
                                listOf(evaluatedProject),
                                rootDirForEval
                            ).forEach { configLeakMap.putIfAbsent(it.dedupKey(), it) }
                            RewindDiagnoseConfigLeakAnalyzer.inspectSharedBuildServices(
                                evaluatedProject.gradle,
                                listOf(evaluatedProject)
                            ).forEach { configLeakMap.putIfAbsent(it.dedupKey(), it) }
                        }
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
            parameters.rootDir.set(rootProjectDir)
            parameters.gradleUserHomeDir.set(project.gradle.gradleUserHomeDir)
            parameters.gradleVersion.set(project.gradle.gradleVersion)
            parameters.javaVersion.set(System.getProperty("java.version").orEmpty())
            parameters.taskOrderSeed.set(taskOrderSeedProvider)
            parameters.rewindSeed.set(rewindSeedProvider)
            parameters.auditCache.set(auditCache)
            parameters.auditTaskOverlap.set(auditTaskOverlap)
            parameters.auditConfigLeaks.set(auditConfigLeaks)
            parameters.auditConfigIo.set(auditConfigIo)
            parameters.traceTaskIo.set(traceTaskIo)
            parameters.explainCache.set(explainCache && !ccRequested)
            parameters.configurationCacheRequested.set(ccRequested)
            parameters.isolatedProjectsRequested.set(isolatedProjects)
            parameters.explainCacheRequested.set(explainCache)
            parameters.hermeticityOutputFile.set(hermeticityOutputFile)
            parameters.cacheFingerprintsFile.set(cacheFingerprintsFile)
            parameters.cacheFingerprintsPrevFile.set(cacheFingerprintsPrevFile)
            parameters.cacheExplainOutputFile.set(cacheExplainOutputFile)

            val forkedMetadataRef = forkedMetadataState.metadataByTaskPath
            parameters.forkedProcessMetadataJson.set(
                project.providers.provider {
                    forkedMetadataRef.entries
                        .sortedBy { it.key }
                        .map { it.value }
                }
            )

            if (buildState != null) {
                val hasRewindJvmRef = buildState.hasRewindJvm
                val overlapListRef = buildState.overlapFindingsJson
                val graphNodesListRef = buildState.taskGraphNodesJson
                val declaredTaskIoRef = buildState.declaredTaskIoSnapshotsJson
                val configLeakMapRef = buildState.configLeakFindings
                val configIoMapRef = buildState.configIoFindings
                val ignorePatternsRef = buildState.runtimeClasspathIgnorePatterns
                val projectDirsRef = buildState.projectDirs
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
                parameters.taskGraphNodesJson.set(
                    project.providers.provider { graphNodesListRef.toList() }
                )
                parameters.declaredTaskIoSnapshotsJson.set(
                    project.providers.provider { declaredTaskIoRef.toList() }
                )
                parameters.staticConfigLeakFindingsJson.set(
                    project.providers.provider {
                        configLeakMapRef.entries
                            .sortedBy { it.key }
                            .map { it.value.toJson() }
                    }
                )
                parameters.staticConfigIoFindingsJson.set(
                    project.providers.provider {
                        configIoMapRef.entries
                            .sortedBy { it.key }
                            .map { it.value.toJson() }
                    }
                )
                parameters.runtimeClasspathIgnorePatterns.set(
                    project.providers.provider { ignorePatternsRef.sorted() }
                )
                parameters.projectDirs.set(
                    project.providers.provider { projectDirsRef.sorted() }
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
                parameters.taskGraphNodesJson.set(emptyList())
                parameters.declaredTaskIoSnapshotsJson.set(emptyList())
                parameters.staticConfigLeakFindingsJson.set(emptyList())
                parameters.staticConfigIoFindingsJson.set(emptyList())
                parameters.runtimeClasspathIgnorePatterns.set(emptyList())
                parameters.projectDirs.set(emptyList())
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

            if (traceTaskIo && !isolatedProjects && !isOrchestratorTask &&
                buildState.graphSnapshotHooked.compareAndSet(false, true)
            ) {
                val tracer = locateIoTracer(project, rootDirForAnalysis)
                val graphNodesRef = buildState.taskGraphNodesJson
                val declaredTaskIoRef = buildState.declaredTaskIoSnapshotsJson
                val stateRef = buildState
                project.gradle.taskGraph.whenReady(
                    Action<TaskExecutionGraph> {
                        // Uninstall config-phase wrapper before installing execution-phase wrapper
                        RewindDiagnoseConfigLeakAnalyzer.uninstallPropertiesWrapper(stateRef.configIoSysPropWrapper)
                        stateRef.configIoSysPropWrapper = null

                        if (stateRef.hasRewindJvm.get()) return@Action
                        if (tracer != null) {
                            val dir = File(rootDirForAnalysis, "build/reports/rewind/task-io")
                            for (task in allTasks) {
                                if (task is Test || task is JavaExec) {
                                    configureIoTracer(task as org.gradle.process.JavaForkOptions, task.path, tracer, dir, serviceProvider)
                                }
                            }
                        }
                        val snapshots = RewindDiagnoseOverlapAnalyzer.captureGraphSnapshots(this)
                        graphNodesRef.clear()
                        snapshots.forEach { graphNodesRef.add(it.toJson()) }
                        declaredTaskIoRef.clear()
                        for (task in allTasks) {
                            val declaredSnapshot = buildTaskDeclaredIoSnapshot(task)
                            declaredTaskIoRef.add(declaredSnapshot.toJson())
                            if (!ccRequested) {
                                RewindDiagnoseTaskIoObserver.recordTaskDeclaredSnapshot(declaredSnapshot)
                            }
                        }
                        if (!ccRequested) {
                            RewindDiagnoseTaskIoObserver.installExecutionSysPropWrapper()
                        }
                    }
                )
            }

            if (auditConfigIo && !isOrchestratorTask && buildState.configIoHooked.compareAndSet(false, true)) {
                val stateRef = buildState
                val rootGradle = project.gradle
                project.gradle.taskGraph.whenReady(
                    Action<TaskExecutionGraph> {
                        RewindDiagnoseConfigLeakAnalyzer.uninstallPropertiesWrapper(stateRef.configIoSysPropWrapper)
                        stateRef.configIoSysPropWrapper = null
                        val projectsToScan = if (isolatedProjects) {
                            listOf(project)
                        } else {
                            runCatching { rootGradle.rootProject.allprojects.toList() }.getOrDefault(listOf(project))
                        }
                        val findings = RewindDiagnoseConfigLeakAnalyzer.inspectConfigTimeHostStateLeaks(
                            projects = projectsToScan,
                            rootDir = rootDirForAnalysis,
                            buildStartTimeMillis = stateRef.buildStartTimeMillis,
                            capturedSysProps = stateRef.capturedConfigSysProps.toSet()
                        )
                        findings.forEach { stateRef.configIoFindings.putIfAbsent(it.dedupKey(), it) }
                    }
                )
            }

            if (auditConfigLeaks && !isolatedProjects && !isOrchestratorTask &&
                buildState.graphConfigLeakHooked.compareAndSet(false, true)
            ) {
                val configLeakMapRef = buildState.configLeakFindings
                val ignorePatternsRef = buildState.runtimeClasspathIgnorePatterns
                val projectDirsRef = buildState.projectDirs
                val hasRewindJvmRef = buildState.hasRewindJvm
                val rootGradle = project.gradle
                project.gradle.taskGraph.whenReady(
                    Action<TaskExecutionGraph> {
                        if (hasRewindJvmRef.get()) return@Action
                        val allProjects = runCatching { rootGradle.rootProject.allprojects.toList() }
                            .getOrDefault(listOf(project))
                        for (p in allProjects) {
                            projectDirsRef.add(p.projectDir.absolutePath)
                            ignorePatternsRef.addAll(
                                RewindDiagnoseConfigLeakAnalyzer.extractRuntimeClasspathIgnorePatterns(p)
                            )
                            RewindDiagnoseConfigLeakAnalyzer.inspectRuntimeClasspathNormalization(p)
                                .forEach { configLeakMapRef.putIfAbsent(it.dedupKey(), it) }
                        }
                        RewindDiagnoseConfigLeakAnalyzer.inspectBrokenProviderTaskWiring(allProjects, rootDirForAnalysis)
                            .forEach { configLeakMapRef.putIfAbsent(it.dedupKey(), it) }
                        RewindDiagnoseConfigLeakAnalyzer.inspectSharedBuildServices(rootGradle, allProjects)
                            .forEach { configLeakMapRef.putIfAbsent(it.dedupKey(), it) }

                        for (task in allTasks) {
                            inspectAllTaskConfigLeaks(task, rootDirForAnalysis).forEach { finding ->
                                configLeakMapRef.putIfAbsent(finding.dedupKey(), finding)
                            }
                            if (ccRequested) {
                                RewindDiagnoseConfigLeakAnalyzer.inspectMissingTaskOutputs(task)
                                    ?.let { finding -> configLeakMapRef.putIfAbsent(finding.dedupKey(), finding) }
                            }
                        }
                    }
                )
            }

            if (!ccRequested && !isolatedProjects && !isOrchestratorTask &&
                (explainCache || auditConfigLeaks || traceTaskIo) &&
                buildState.taskListenerHooked.compareAndSet(false, true)
            ) {
                val hasRewindJvmRef = buildState.hasRewindJvm
                val stateRef = buildState
                project.gradle.taskGraph.addTaskExecutionListener(
                    object : TaskExecutionListener {
                        override fun beforeExecute(task: Task) {
                            if (hasRewindJvmRef.get()) return
                            if (task.name == "rewindExplainCache") return
                            val service = serviceProvider.get()
                            stateRef.configIoSysPropWrapper?.let { service.setConfigSysPropWrapper(it) }

                            if (explainCache && task.actions.isNotEmpty()) {
                                val snapshot = RewindCacheExplainAnalyzer.snapshotTask(task, rootDirForAnalysis)
                                service.recordTaskFingerprint(snapshot)
                            }
                            if (auditConfigLeaks && service.markTaskInputsInspected(task.path)) {
                                inspectAllTaskConfigLeaks(task, rootDirForAnalysis)
                                    .forEach { service.recordConfigLeakFinding(it) }
                            }
                            if (traceTaskIo) {
                                recordTaskDeclaredIo(task)
                                checkExecTaskUndeclaredExecutable(task, rootDirForAnalysis)
                                RewindDiagnoseTaskIoObserver.enterTask(task.path)
                            }
                        }

                        override fun afterExecute(task: Task, state: TaskState) {
                            if (traceTaskIo) {
                                RewindDiagnoseTaskIoObserver.exitTask(task.path)
                            }
                            if (hasRewindJvmRef.get()) return
                            if (task.name == "rewindExplainCache") return
                            val service = serviceProvider.get()
                            if (explainCache) {
                                if (task.actions.isNotEmpty() && !service.hasTaskFingerprint(task.path)) {
                                    val snapshot = RewindCacheExplainAnalyzer.snapshotTask(task, rootDirForAnalysis)
                                    service.recordTaskFingerprint(snapshot)
                                }
                                val depHashes = RewindCacheExplainAnalyzer.collectResolvedDependencyHashes(task.project)
                                service.recordDependencyHashes(depHashes)
                            }
                            if (auditConfigLeaks) {
                                if (service.markTaskInputsInspected(task.path)) {
                                    inspectAllTaskConfigLeaks(task, rootDirForAnalysis)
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

            if (!ccRequested && !isolatedProjects && !isOrchestratorTask &&
                buildState.serviceRealizeHooked.compareAndSet(false, true)
            ) {
                project.gradle.taskGraph.whenReady(
                    Action<TaskExecutionGraph> {
                        if (!buildState.hasRewindJvm.get()) {
                            serviceProvider.get()
                        }
                    }
                )
            }
        }

        if (!isolatedProjects && forkedMetadataState.hooked.compareAndSet(false, true)) {
            val forkedMetadataRef = forkedMetadataState.metadataByTaskPath
            project.gradle.taskGraph.whenReady(
                Action<TaskExecutionGraph> {
                    for (task in allTasks) {
                        captureForkedProcessMetadataJson(task)?.let { json ->
                            forkedMetadataRef[task.path] = json
                        }
                    }
                }
            )
        }

        listenerRegistry.onTaskCompletion(serviceProvider)

        project.tasks.withType(Test::class.java).configureEach {
            usesService(serviceProvider)
            val taskPath = path
            buildState?.knownTestTaskPaths?.add(taskPath)
            val junitXmlDirProvider = reports.junitXml.outputLocation
            addTestListener(DiagnoseTestListener(serviceProvider, taskPath, junitXmlDirProvider))
        }
        if (traceTaskIo && !isOrchestratorTask) {
            project.tasks.withType(JavaExec::class.java).configureEach {
                usesService(serviceProvider)
            }
        }
    }

    private fun locateIoTracer(project: Project, root: File): File? {
        val providers = project.providers
        val jar = "rewind-io-tracer.jar"
        val candidates = listOfNotNull(
            providers.systemProperty("rewind.ioTracerJar").orNull,
            providers.gradleProperty("rewind.ioTracerJar").orNull,
            providers.environmentVariable("REWIND_IO_TRACER_JAR").orNull,
            providers.environmentVariable("REWIND_HOME").orNull?.let { "$it/lib/$jar" },
            providers.systemProperty("user.home").orNull?.let { "$it/.rewind/lib/$jar" },
            "java/rewind-gradle-plugin/build/libs/$jar",
            "rewind-gradle-plugin/build/libs/$jar"
        )
        return candidates.asSequence().filter { it.isNotBlank() }.map { root.resolve(it) }
            .firstOrNull { it.isFile && it.canRead() }
    }

    private fun configureIoTracer(
        fork: org.gradle.process.JavaForkOptions,
        path: String,
        jar: File,
        dir: File,
        serviceProvider: Provider<RewindDiagnoseService>? = null
    ) {
        val provider = "java.nio.file.spi.DefaultFileSystemProvider"
        val existingArgs = runCatching { fork.allJvmArgs.filterNotNull() }.getOrDefault(emptyList())
        if (provider in fork.systemProperties || existingArgs.any { it.startsWith("-D$provider=") }) return
        val slug = sanitizeTaskPathForFile(path)
        val manifest = File(dir, "$slug.json")
        fork.jvmArgs("-Xbootclasspath/a:${jar.absolutePath}")
        fork.systemProperty(provider, "dev.rewind.gradle.tracer.RewindTaskIoFileSystemProvider")
        fork.systemProperty("rewind.taskIoManifest", manifest.absolutePath)
        fork.systemProperty("rewind.taskIoTaskPath", path)
        (fork as? Task)?.doFirst(RewindDiagnoseClearTaskIoManifestsAction(manifest, serviceProvider))
    }

    internal class RewindDiagnoseClearTaskIoManifestsAction(
        private val manifestFile: File,
        private val serviceProvider: Provider<RewindDiagnoseService>? = null
    ) : Action<Task> {
        override fun execute(task: Task) {
            serviceProvider?.get()
            runCatching {
                if (manifestFile.isFile) {
                    manifestFile.delete()
                }
                val parent = manifestFile.parentFile ?: return@runCatching
                if (!parent.isDirectory) return@runCatching
                val baseSlug = manifestFile.name.removeSuffix(".json")
                val pidPrefix = "$baseSlug-pid"
                parent.listFiles { file ->
                    file.isFile &&
                        file.name.startsWith(pidPrefix) &&
                        file.name.endsWith(".json") &&
                        file.name.removePrefix(pidPrefix).removeSuffix(".json").toLongOrNull() != null
                }?.forEach { stale ->
                    stale.delete()
                }
            }
        }
    }

    private fun inspectAllTaskConfigLeaks(
        task: Task,
        rootDir: File
    ): List<RewindDiagnoseConfigLeakAnalyzer.ConfigLeakFinding> {
        val out = ArrayList<RewindDiagnoseConfigLeakAnalyzer.ConfigLeakFinding>()
        out.addAll(RewindDiagnoseConfigLeakAnalyzer.inspectTaskInputProperties(task, rootDir))
        out.addAll(RewindDiagnoseConfigLeakAnalyzer.inspectTaskInputNormalizersAndValues(task, rootDir))
        out.addAll(RewindDiagnoseConfigLeakAnalyzer.inspectCustomTaskClassProperties(task, rootDir))
        return out
    }

    private fun buildTaskDeclaredIoSnapshot(task: Task): RewindDiagnoseTaskIoObserver.TaskDeclaredIoSnapshot {
        val inputFiles = runCatching { task.inputs.files.files.map { it.absolutePath } }.getOrDefault(emptyList())
        val inputLeafFiles = LinkedHashSet<String>()
        for (raw in inputFiles) {
            val f = File(raw)
            if (f.isFile) {
                inputLeafFiles.add(f.absolutePath)
            } else if (f.isDirectory) {
                f.walkTopDown().filter { it.isFile }.forEach { child ->
                    inputLeafFiles.add(child.absolutePath)
                }
            }
        }
        val classpathFiles = when (task) {
            is AbstractCompile -> runCatching { task.classpath.files.map { it.absolutePath } }.getOrDefault(emptyList())
            is Test -> runCatching { task.classpath.files.map { it.absolutePath } }.getOrDefault(emptyList())
            is JavaExec -> runCatching { task.classpath.files.map { it.absolutePath } }.getOrDefault(emptyList())
            else -> emptyList()
        }
        val outputFiles = runCatching { task.outputs.files.files.map { it.absolutePath } }.getOrDefault(emptyList())
        val propKeys = runCatching { task.inputs.properties.keys.toSet() }.getOrDefault(emptySet())
        val tempDirPath = runCatching { task.temporaryDir.absolutePath }.getOrNull()

        return RewindDiagnoseTaskIoObserver.TaskDeclaredIoSnapshot(
            taskPath = task.path,
            declaredInputFiles = inputFiles,
            declaredInputLeafFiles = inputLeafFiles.toList(),
            declaredClasspathFiles = classpathFiles,
            declaredOutputFiles = outputFiles,
            declaredInputPropertyKeys = propKeys,
            temporaryDirPath = tempDirPath,
            isBuiltinTask = isBuiltinTaskForUnusedInputAudit(task)
        )
    }

    private fun recordTaskDeclaredIo(task: Task) {
        RewindDiagnoseTaskIoObserver.recordTaskDeclaredSnapshot(buildTaskDeclaredIoSnapshot(task))
    }

    private fun isBuiltinTaskForUnusedInputAudit(task: Task): Boolean {
        if (task is AbstractCompile ||
            task is AbstractArchiveTask ||
            task is AbstractCopyTask ||
            task is Test ||
            task is Javadoc ||
            task is Delete ||
            task is Wrapper ||
            task is JavaExec ||
            task is AbstractExecTask<*>
        ) {
            return true
        }
        val unwrapped = RewindDiagnoseConfigLeakAnalyzer.unwrapDecoratedClass(task.javaClass)
        return unwrapped != org.gradle.api.DefaultTask::class.java && unwrapped.name.startsWith("org.gradle.")
    }

    private fun checkExecTaskUndeclaredExecutable(task: Task, rootDir: File) {
        if (task !is AbstractExecTask<*>) return
        if (task.name.startsWith("rewind")) return
        val rawExec = runCatching { task.executable }.getOrNull()?.takeIf { it.isNotBlank() }
            ?: runCatching { task.commandLine.firstOrNull() }.getOrNull()?.takeIf { it.isNotBlank() }
            ?: return

        val workingDir = runCatching { task.workingDir }.getOrNull() ?: task.project.projectDir
        val resolvedExecFile = resolveExecutableFile(rawExec, workingDir, task)
        val canonicalRoot = RewindDiagnoseOverlapAnalyzer.normalizePath(rootDir)
        val execNorm = RewindDiagnoseOverlapAnalyzer.normalizePath(resolvedExecFile)
        if (execNorm.startsWith(canonicalRoot)) return

        val declaredInputs = runCatching {
            task.inputs.files.files.map { RewindDiagnoseOverlapAnalyzer.normalizePath(it) }
        }.getOrDefault(emptyList())
        if (declaredInputs.any { RewindDiagnoseOverlapAnalyzer.pathsOverlap(it, execNorm) }) return

        val propKeys = runCatching { task.inputs.properties.keys }.getOrDefault(emptySet())
        val hasToolFingerprintProp = propKeys.any { key ->
            if (key == "executable") return@any false
            val lower = key.lowercase()
            lower.contains("version") ||
                lower.contains("hash") ||
                lower.contains("digest") ||
                lower.contains("checksum") ||
                lower.contains("executable") ||
                lower.contains("tool")
        }
        if (hasToolFingerprintProp) return

        RewindDiagnoseTaskIoObserver.recordUndeclaredExecutable(
            RewindDiagnoseService.UndeclaredInputFinding(
                kind = "undeclared_executable_input",
                severity = "error",
                taskPath = task.path,
                path = resolvedExecFile.absolutePath,
                key = rawExec,
                detail = "Exec task ${task.path} invokes external executable '$rawExec' (${resolvedExecFile.absolutePath}) outside rootDir without declaring it in inputs.files or a tool version/hash input property.",
                remediation = "Declare the tool executable in inputs.files or add a deterministic version/hash/digest input property on ${task.path}."
            )
        )
    }

    private fun resolveExecutableFile(rawExec: String, workingDir: File, task: AbstractExecTask<*>): File {
        if (rawExec.contains('/') || rawExec.contains('\\')) {
            val f = File(rawExec)
            return if (f.isAbsolute) f else File(workingDir, rawExec)
        }
        val pathEnv = runCatching { task.environment["PATH"]?.toString() }.getOrNull()
            ?: System.getenv("PATH")
            ?: ""
        for (dirStr in pathEnv.split(File.pathSeparatorChar)) {
            if (dirStr.isBlank()) continue
            val cand = File(dirStr, rawExec)
            if (cand.isFile) return cand
        }
        return File(rawExec)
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
        override fun beforeSuite(suite: TestDescriptor) {
            if (suite.parent == null) {
                serviceProvider.get()
            }
        }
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
        private fun captureForkedProcessMetadataJson(task: Task): String? {
            if (task.name.startsWith("rewind")) return null
            return when (task) {
                is Test -> {
                    val executable = runCatching { task.executable }.getOrNull()?.takeIf { it.isNotBlank() } ?: "java"
                    val rawJvmArgs = runCatching { task.allJvmArgs }.getOrNull()
                        ?: runCatching { task.jvmArgs.orEmpty() }.getOrDefault(emptyList())
                    val compactJvmArgs = filterNonClasspathArgs(rawJvmArgs)
                    val argv = (listOf(executable) + compactJvmArgs).take(MAX_FORKED_ARGV_ITEMS)
                    val cwd = runCatching { task.workingDir.absolutePath }.getOrNull()
                    formatForkedProcessMetadataJson(
                        taskPath = task.path,
                        taskType = "Test",
                        argv = argv,
                        cwd = cwd
                    )
                }
                is JavaExec -> {
                    val executable = runCatching { task.executable }.getOrNull()?.takeIf { it.isNotBlank() }
                    val mainClass = runCatching { task.mainClass.orNull }.getOrNull()?.takeIf { it.isNotBlank() }
                    val jvmArgs = filterNonClasspathArgs(
                        runCatching { task.jvmArgs.orEmpty() }.getOrDefault(emptyList())
                    )
                    val appArgs = runCatching { task.args.orEmpty() }.getOrDefault(emptyList())
                    val argv = if (executable != null || mainClass != null) {
                        val items = ArrayList<String>()
                        items.add(executable ?: "java")
                        items.addAll(jvmArgs)
                        if (mainClass != null) items.add(mainClass)
                        items.addAll(appArgs)
                        items.take(MAX_FORKED_ARGV_ITEMS)
                    } else {
                        filterNonClasspathArgs(runCatching { task.commandLine }.getOrDefault(emptyList()))
                            .take(MAX_FORKED_ARGV_ITEMS)
                    }
                    val cwd = runCatching { task.workingDir.absolutePath }.getOrNull()
                    formatForkedProcessMetadataJson(
                        taskPath = task.path,
                        taskType = "JavaExec",
                        argv = argv,
                        cwd = cwd
                    )
                }
                is AbstractExecTask<*> -> {
                    val cmd = runCatching { task.commandLine }.getOrDefault(emptyList())
                        .mapNotNull { it?.toString() }
                    val argv = if (cmd.isNotEmpty()) {
                        cmd.take(MAX_FORKED_ARGV_ITEMS)
                    } else {
                        val exec = runCatching { task.executable }.getOrNull()?.takeIf { it.isNotBlank() }
                        val args = runCatching { task.args.orEmpty() }.getOrDefault(emptyList())
                            .mapNotNull { it?.toString() }
                        (listOfNotNull(exec) + args).take(MAX_FORKED_ARGV_ITEMS)
                    }
                    val cwd = runCatching { task.workingDir.absolutePath }.getOrNull()
                    val taskType = RewindDiagnoseConfigLeakAnalyzer.unwrapDecoratedClass(task.javaClass)
                        .simpleName
                        .ifBlank { "Exec" }
                    formatForkedProcessMetadataJson(
                        taskPath = task.path,
                        taskType = taskType,
                        argv = argv,
                        cwd = cwd
                    )
                }
                else -> null
            }
        }

        private fun filterNonClasspathArgs(args: List<String?>): List<String> {
            val out = ArrayList<String>(args.size)
            var skipNext = false
            for (arg in args) {
                if (arg == null) continue
                if (skipNext) {
                    skipNext = false
                    continue
                }
                if (arg == "-cp" || arg == "-classpath" || arg == "--class-path") {
                    skipNext = true
                    continue
                }
                if (arg.startsWith("--class-path=") || arg.startsWith("-classpath=")) {
                    continue
                }
                out.add(arg)
            }
            return out
        }

        private fun formatForkedProcessMetadataJson(
            taskPath: String,
            taskType: String,
            argv: List<String>,
            cwd: String?
        ): String {
            val sb = StringBuilder(128)
            sb.append("{\n")
            sb.append("  \"taskPath\": ").append(RewindDiagnoseService.jsonStringOrNull(taskPath)).append(",\n")
            sb.append("  \"taskType\": ").append(RewindDiagnoseService.jsonStringOrNull(taskType)).append(",\n")
            sb.append("  \"argv\": ")
            RewindDiagnoseService.appendStringArray(sb, argv, indent = "  ")
            sb.append(",\n")
            sb.append("  \"cwd\": ").append(RewindDiagnoseService.jsonStringOrNull(cwd)).append("\n")
            sb.append("}")
            return sb.toString()
        }

        internal const val SERVICE_NAME = "rewindDiagnoseService"
        private const val MAX_STACK_FRAMES = 20
        private const val MAX_FORKED_ARGV_ITEMS = 32
        private val TASK_PATH_HEX_DIGITS = "0123456789abcdef".toCharArray()
        private val TASK_PATH_UNSAFE_CHARS = Regex("[^A-Za-z0-9_.-]")

        internal fun sanitizeTaskPathForFile(taskPath: String): String {
            val prefix = taskPath.removePrefix(":")
                .replace(TASK_PATH_UNSAFE_CHARS, "_")
                .ifEmpty { "root" }
                .take(120)
            val digest = MessageDigest.getInstance("SHA-256")
                .digest(taskPath.toByteArray(StandardCharsets.UTF_8))
            val hex = CharArray(12)
            for (i in 0 until 6) {
                val b = digest[i].toInt() and 0xFF
                hex[i * 2] = TASK_PATH_HEX_DIGITS[b ushr 4]
                hex[i * 2 + 1] = TASK_PATH_HEX_DIGITS[b and 0x0F]
            }
            return "${prefix}_${String(hex)}"
        }
        private val ORCHESTRATOR_TASK_NAMES = setOf(
            "rewindAuditBuild",
            "rewindAuditCodegen",
            "rewindCheckBuild",
            "rewindExplainCache",
            "rewindStateMatrix",
            "rewindCheckIncrementalCleanup",
            "rewindAuditWarmLeaks"
        )
        private val buildStates: MutableMap<Gradle, BuildState> =
            Collections.synchronizedMap(WeakHashMap<Gradle, BuildState>())
        private val forkedMetadataStates: MutableMap<Gradle, ForkedMetadataState> =
            Collections.synchronizedMap(WeakHashMap<Gradle, ForkedMetadataState>())

        private fun stateFor(gradle: Gradle): BuildState =
            synchronized(buildStates) {
                buildStates.getOrPut(gradle) { BuildState() }
            }

        private fun forkedMetadataStateFor(gradle: Gradle): ForkedMetadataState =
            synchronized(forkedMetadataStates) {
                forkedMetadataStates.getOrPut(gradle) { ForkedMetadataState() }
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
