package dev.rewind.gradle

import org.gradle.api.Plugin
import org.gradle.api.Project
import org.gradle.api.Task
import org.gradle.api.file.Directory
import org.gradle.api.file.FileCollection
import org.gradle.api.invocation.Gradle
import org.gradle.api.logging.Logging
import org.gradle.api.plugins.JavaPlugin
import org.gradle.api.plugins.JavaPluginExtension
import org.gradle.api.provider.ListProperty
import org.gradle.api.provider.Property
import org.gradle.api.provider.Provider
import org.gradle.api.provider.SetProperty
import org.gradle.api.provider.ValueSource
import org.gradle.api.provider.ValueSourceParameters
import org.gradle.api.services.BuildService
import org.gradle.api.services.BuildServiceParameters
import org.gradle.api.tasks.Internal
import org.gradle.api.tasks.JavaExec
import org.gradle.api.tasks.testing.Test
import org.gradle.api.tasks.testing.TestDescriptor
import org.gradle.api.tasks.testing.TestListener
import org.gradle.api.tasks.testing.TestResult
import org.gradle.build.event.BuildEventsListenerRegistry
import org.gradle.process.CommandLineArgumentProvider
import org.gradle.tooling.events.FinishEvent
import org.gradle.tooling.events.OperationCompletionListener
import org.gradle.tooling.events.task.TaskFailureResult
import org.gradle.tooling.events.task.TaskFinishEvent
import java.io.File
import java.lang.ref.WeakReference
import java.nio.charset.StandardCharsets
import java.nio.file.Files
import java.nio.file.StandardCopyOption
import java.security.MessageDigest
import java.util.Collections
import java.util.IdentityHashMap
import java.util.Locale
import java.util.UUID
import java.util.WeakHashMap
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference
import javax.inject.Inject

/**
 * Lightweight BuildService that attributes task failures on forked `Test` and `JavaExec` tasks
 * when external HTTP/HTTPS calls are blocked via `-Prewind.offlineTrap=true`.
 */
abstract class RewindOfflineTrapService :
    BuildService<RewindOfflineTrapService.Params>,
    OperationCompletionListener {

    interface Params : BuildServiceParameters {
        val forkedTaskPaths: SetProperty<String>
    }

    private val log = Logging.getLogger(RewindOfflineTrapService::class.java)

    override fun onFinish(event: FinishEvent) {
        if (event !is TaskFinishEvent) return
        if (event.result !is TaskFailureResult) return
        val taskPath = event.descriptor.taskPath
        val tracked = parameters.forkedTaskPaths.getOrElse(emptySet())
        if (taskPath in tracked) {
            log.lifecycle(
                "[rewind] offlineTrap attribution: task $taskPath failed while external HTTP/HTTPS calls were blocked via 127.0.0.1:1 (-Prewind.offlineTrap=true)."
            )
        }
    }
}

/**
 * Gradle plugin `dev.rewind.jvm` providing:
 * - Level 1: Deterministic concurrency testing via `Test -Prewind.enabled=true` and `rewindCheck`/`rewindReplay`/`rewindFork`.
 * - Level 2: Deterministic task execution ordering via `RewindTaskOrderService` and `rewindTaskOrder`.
 */
abstract class RewindPlugin @Inject constructor(
    private val listenerRegistry: BuildEventsListenerRegistry
) : Plugin<Project> {

    override fun apply(project: Project) {
        val ext = project.extensions.create("rewind", RewindExtension::class.java)
        val isRoot = project.path == ":"
        val isolatedProjects = isIsolatedProjectsEnabled(project)
        if (!isRoot && !isolatedProjects) {
            project.rootProject.extensions.findByType(RewindExtension::class.java)?.let { rootExt ->
                ext.tier.convention(rootExt.tier)
                ext.traceTaskIo.convention(rootExt.traceTaskIo)
                ext.auditConfigIo.convention(rootExt.auditConfigIo)
                ext.workerSeed.convention(rootExt.workerSeed)
                ext.collectionShuffle.convention(rootExt.collectionShuffle)
                ext.checkStaticMutation.convention(rootExt.checkStaticMutation)
                ext.detectPortLeaks.convention(rootExt.detectPortLeaks)
                ext.detectCheckThenAct.convention(rootExt.detectCheckThenAct)
                ext.detectFragileAsserts.convention(rootExt.detectFragileAsserts)
                ext.shuffleClasspath.convention(rootExt.shuffleClasspath)
                ext.overlapGateSeed.convention(rootExt.overlapGateSeed)
                ext.offlineTrap.convention(rootExt.offlineTrap)
                ext.auditWarmLeaks.convention(rootExt.auditWarmLeaks)
            }
        }
        if (isRoot && parseBooleanProperty(project, "rewind.auditConfigIo") == true) {
            RewindTracingProperties.install(recordConfigReads = true)
        }

        val agentJarProvider = project.providers.provider {
            resolveAgentJar(project, ext)
        }

        // Level 1: configure Java / KMP test tasks and rewindCheck/rewindReplay/rewindFork tasks
        val level1Configured = AtomicBoolean(false)
        val configureLevel1 = {
            if (level1Configured.compareAndSet(false, true)) {
                configureTestIntegration(project, ext, agentJarProvider)
            }
        }
        project.plugins.withType(JavaPlugin::class.java) {
            configureLevel1()
        }
        project.plugins.withId("org.jetbrains.kotlin.multiplatform") {
            configureLevel1()
        }

        // Register the lazy Test hook outside task realization. Gradle forbids
        // registering verification tasks from within a configureEach callback.
        project.plugins.withId("com.android.application") { configureLevel1() }
        project.plugins.withId("com.android.library") { configureLevel1() }
        project.afterEvaluate { configureLevel1() }

        configureWorkerSeedAndTaskIoForwarding(project, ext, isolatedProjects)

        // Level 2: register BuildService + rewindTaskOrder on root project
        if (isRoot) {
            configureLevel2TaskOrdering(project, ext, isolatedProjects)
        }

        if (isIsolatedOrderGateEnabled(project)) {
            configureIsolatedOrderGate(project, ext)
        }

        // Tier 0 always-on build profile recorder & capsule-v1 writer (failure-only persistence)
        RewindProfileRegistrar.register(project, listenerRegistry)

        if (parseBooleanProperty(project, "rewind.snapshotInputsListener") != false) {
            val alwaysOn = RewindProfileRegistrar.resolveProfileSettings(project).enabled
            val explainCache = parseBooleanProperty(project, "rewind.explainCache") == true
            RewindSnapshotInputsListener.register(
                project = project,
                listenerRegistry = listenerRegistry,
                alwaysOn = alwaysOn,
                explainCache = explainCache
            )
            whenEvaluated(project) {
                if (ext.explainCache.get() && !explainCache) {
                    RewindSnapshotInputsListener.register(
                        project = project,
                        listenerRegistry = listenerRegistry,
                        alwaysOn = alwaysOn,
                        explainCache = true
                    )
                }
            }
        }
    }

    private fun resolveBooleanFlag(project: Project, extProp: Property<Boolean>, propName: String): Boolean =
        parseBooleanProperty(project, propName) ?: extProp.get()

    private fun appendSystemPropertyJvmArgIfAbsent(
        task: org.gradle.process.JavaForkOptions,
        propName: String,
        value: String
    ) {
        val prefix = "-D$propName="
        val bare = "-D$propName"
        if (task.jvmArgs.orEmpty().none { it.startsWith(prefix) || it == bare } &&
            !task.systemProperties.containsKey(propName)
        ) {
            task.jvmArgs("$prefix$value")
        }
    }

    private fun forwardUserCliProperties(project: Project, task: org.gradle.process.JavaForkOptions) {
        for ((key, value) in collectForwardableUserProperties(project)) {
            appendSystemPropertyJvmArgIfAbsent(task, key, value)
        }
    }

    private fun resolveRequestedTestTaskProperty(project: Project): String? =
        localOrGradleProperty(project, "rewind.testTask")?.trim()?.takeIf { it.isNotEmpty() }
            ?: localOrGradleProperty(project, "rewind.gradleTask")?.trim()?.takeIf { it.isNotEmpty() }
            ?: localOrGradleProperty(project, "rewind.sourceSet")?.trim()?.takeIf { it.isNotEmpty() }

    private fun nonEmptyFileCollectionOrNull(fc: FileCollection?): FileCollection? {
        if (fc == null) return null
        if (fc is org.gradle.api.file.ConfigurableFileCollection) {
            return if (fc.from.isNotEmpty()) fc else null
        }
        return fc
    }

    private fun resolveTargetTestTask(project: Project, preferredTestTaskName: String): Test? =
        (project.tasks.findByName(preferredTestTaskName) as? Test)
            ?: (project.tasks.findByName("test") as? Test)
            ?: (project.tasks.findByName("jvmTest") as? Test)

    private fun configureDeclaredTestInputs(project: Project, testTask: Test) {
        val testInputsFile = project.layout.buildDirectory
            .file("reports/rewind/test-inputs/${testTask.name}.txt")
            .get()
            .asFile
        appendSystemPropertyJvmArgIfAbsent(testTask, "rewind.declaredTestInputs", testInputsFile.absolutePath)
        if (!testTask.environment.containsKey("REWIND_DECLARED_TEST_INPUTS")) {
            testTask.environment("REWIND_DECLARED_TEST_INPUTS", testInputsFile.absolutePath)
        }
        val javaHomeStr = runCatching {
            testTask.javaLauncher.orNull?.metadata?.installationPath?.asFile?.absolutePath
        }.getOrNull() ?: System.getProperty("java.home")
        testTask.doFirst {
            val t = this as Test
            val paths = linkedSetOf<String>()
            fun addNormalized(file: File?) {
                if (file == null) return
                val normalized = runCatching { file.canonicalFile.toPath().normalize().toString() }
                    .getOrElse { file.toPath().normalize().toAbsolutePath().toString() }
                if (normalized.isNotBlank()) {
                    paths.add(normalized)
                }
            }
            t.inputs.files.files.forEach(::addNormalized)
            t.testClassesDirs.files.forEach(::addNormalized)
            t.classpath.files.forEach(::addNormalized)
            addNormalized(t.temporaryDir)
            if (!javaHomeStr.isNullOrBlank()) {
                addNormalized(File(javaHomeStr))
            }
            testInputsFile.parentFile?.mkdirs()
            testInputsFile.writeText(
                paths.sorted().joinToString("\n", postfix = if (paths.isEmpty()) "" else "\n")
            )
        }
    }

    private fun configureOfflineTrapJvmArgs(task: org.gradle.process.JavaForkOptions) {
        appendSystemPropertyJvmArgIfAbsent(task, "http.proxyHost", "127.0.0.1")
        appendSystemPropertyJvmArgIfAbsent(task, "http.proxyPort", "1")
        appendSystemPropertyJvmArgIfAbsent(task, "https.proxyHost", "127.0.0.1")
        appendSystemPropertyJvmArgIfAbsent(task, "https.proxyPort", "1")
        appendSystemPropertyJvmArgIfAbsent(task, "http.nonProxyHosts", "localhost|127.0.0.1")
        appendSystemPropertyJvmArgIfAbsent(task, "rewind.offlineTrap", "true")
    }

    private fun configureWorkerSeedAndTaskIoForwarding(
        project: Project,
        ext: RewindExtension,
        isolatedProjects: Boolean
    ) {
        project.afterEvaluate {
            val enabled = isRewindEnabled(project)
            val workerSeed = localOrGradleProperty(project, "rewind.workerSeed")?.trim()?.toLongOrNull()
                ?: ext.workerSeed.orNull
            val overlapGateSeed = localOrGradleProperty(project, "rewind.overlapGateSeed")?.trim()?.toLongOrNull()
                ?: ext.overlapGateSeed.orNull
            val traceTaskIo = resolveBooleanFlag(project, ext.traceTaskIo, "rewind.traceTaskIo")
            val auditConfigIo = resolveBooleanFlag(project, ext.auditConfigIo, "rewind.auditConfigIo")
            val offlineTrap = resolveBooleanFlag(project, ext.offlineTrap, "rewind.offlineTrap")

            if (enabled) {
                project.tasks.withType(Test::class.java).configureEach {
                    forwardUserCliProperties(project, this)
                }
            }

            val portOptions = listOf("rewind.portIsolation", "rewind.portIsolationBase", "rewind.portIsolationStride")
                .mapNotNull { key -> localOrGradleProperty(project, key)?.let { key to it } }
            if (portOptions.isNotEmpty()) {
                project.tasks.withType(Test::class.java).configureEach {
                    for ((key, value) in portOptions) appendSystemPropertyJvmArgIfAbsent(this, key, value)
                    val portIsolationEnabled =
                        systemProperties["rewind.portIsolation"]?.toString()?.equals("true", ignoreCase = true) == true ||
                            jvmArgs.orEmpty().any { it.equals("-Drewind.portIsolation=true", ignoreCase = true) } ||
                            portOptions.any { (k, v) -> k == "rewind.portIsolation" && v.equals("true", ignoreCase = true) }
                    if (portIsolationEnabled) {
                        doFirst(PortIsolationAction())
                    }
                }
            }

            if (workerSeed != null) {
                project.tasks.withType(Test::class.java).configureEach {
                    appendSystemPropertyJvmArgIfAbsent(this, "rewind.workerSeed", workerSeed.toString())
                }
                project.tasks.withType(JavaExec::class.java).configureEach {
                    appendSystemPropertyJvmArgIfAbsent(this, "rewind.workerSeed", workerSeed.toString())
                }
            }

            if (overlapGateSeed != null) {
                project.tasks.withType(Test::class.java).configureEach {
                    appendSystemPropertyJvmArgIfAbsent(this, "rewind.overlapGateSeed", overlapGateSeed.toString())
                }
            }

            if (traceTaskIo) {
                val ioTracerJar = resolveIoTracerJar(project)
                val taskIoDir = if (isolatedProjects) {
                    project.layout.buildDirectory.dir("reports/rewind/task-io").get().asFile
                } else {
                    project.rootProject.layout.buildDirectory.dir("reports/rewind/task-io").get().asFile
                }
                val attachDirectly = isOrchestratorInvocation(project) ||
                    (!isolatedProjects && !project.rootProject.plugins.hasPlugin(RewindPlugin::class.java))

                project.tasks.withType(JavaExec::class.java).configureEach {
                    configureForkedIoTracerArgs(this, ioTracerJar, taskIoDir, attachManifestActions = attachDirectly)
                }
                project.tasks.withType(Test::class.java).configureEach {
                    configureForkedIoTracerArgs(this, ioTracerJar, taskIoDir, attachManifestActions = attachDirectly)
                    appendSystemPropertyJvmArgIfAbsent(this, "rewind.traceTaskIo", "true")
                }
            }

            if (auditConfigIo) {
                project.tasks.withType(Test::class.java).configureEach {
                    appendSystemPropertyJvmArgIfAbsent(this, "rewind.auditConfigIo", "true")
                }
            }

            if (enabled || traceTaskIo) {
                project.tasks.withType(Test::class.java).configureEach {
                    configureDeclaredTestInputs(project, this)
                }
            }

            if (offlineTrap) {
                project.tasks.withType(Test::class.java).configureEach {
                    configureOfflineTrapJvmArgs(this)
                }
                project.tasks.withType(JavaExec::class.java).configureEach {
                    configureOfflineTrapJvmArgs(this)
                }
            }

            val agentBooleanFlags = listOf(
                "rewind.collectionShuffle" to ext.collectionShuffle,
                "rewind.checkStaticMutation" to ext.checkStaticMutation,
                "rewind.detectPortLeaks" to ext.detectPortLeaks,
                "rewind.detectCheckThenAct" to ext.detectCheckThenAct,
                "rewind.detectFragileAsserts" to ext.detectFragileAsserts,
                "rewind.shuffleClasspath" to ext.shuffleClasspath
            )
            val resolvedAgentBooleanFlags = agentBooleanFlags.mapNotNull { (propName, extProp) ->
                val explicit = parseBooleanProperty(project, propName)
                val effective = when {
                    explicit != null -> explicit
                    extProp.get() -> true
                    else -> null
                }
                effective?.let { propName to it.toString() }
            }
            if (resolvedAgentBooleanFlags.isNotEmpty()) {
                project.tasks.withType(Test::class.java).configureEach {
                    for ((propName, value) in resolvedAgentBooleanFlags) {
                        appendSystemPropertyJvmArgIfAbsent(this, propName, value)
                    }
                }
            }
        }
    }

    private fun configureForkedIoTracerArgs(
        task: org.gradle.process.JavaForkOptions,
        ioTracerJar: File,
        taskIoDir: File,
        attachManifestActions: Boolean = true
    ) {
        val hasProvider = task.allJvmArgs.any { it.contains("java.nio.file.spi.DefaultFileSystemProvider") } ||
            task.systemProperties.containsKey("java.nio.file.spi.DefaultFileSystemProvider")
        if (hasProvider) return
        val gradleTask = task as Task
        val taskPath = gradleTask.path
        val manifestFile = File(taskIoDir, "${sanitizeTaskPathForFile(taskPath)}.json")
        task.jvmArgs(
            "-Xbootclasspath/a:${ioTracerJar.absolutePath}",
            "-Djava.nio.file.spi.DefaultFileSystemProvider=dev.rewind.gradle.tracer.RewindTaskIoFileSystemProvider",
            "-Drewind.taskIoManifest=${manifestFile.absolutePath}",
            "-Drewind.taskIoTaskPath=$taskPath"
        )
        if (attachManifestActions) {
            gradleTask.doFirst(RewindClearTaskIoManifestsAction(manifestFile, null))
            gradleTask.doLast(RewindMergeTaskIoManifestsAction(manifestFile, taskPath, null))
        }
    }

    private fun attachTaskIoManifestActions(
        task: org.gradle.process.JavaForkOptions,
        taskIoDir: File,
        auditServiceProvider: Provider<RewindAuditService>
    ) {
        val hasIoManifest = task.systemProperties.containsKey("rewind.taskIoManifest") ||
            task.jvmArgs.orEmpty().any { it.startsWith("-Drewind.taskIoManifest=") }
        if (!hasIoManifest) return
        val gradleTask = task as Task
        val taskPath = gradleTask.path
        val manifestFile = File(taskIoDir, "${sanitizeTaskPathForFile(taskPath)}.json")
        gradleTask.usesService(auditServiceProvider)
        task.jvmArgumentProviders.add(RewindTaskIoInvocationJvmArgsProvider(auditServiceProvider))
        gradleTask.doFirst(RewindClearTaskIoManifestsAction(manifestFile, auditServiceProvider))
        gradleTask.doLast(RewindMergeTaskIoManifestsAction(manifestFile, taskPath, auditServiceProvider))
    }

    private fun whenEvaluated(project: Project, action: () -> Unit) {
        if (project.state.executed) action() else project.afterEvaluate { action() }
    }

    private fun configureTestIntegration(
        project: Project,
        ext: RewindExtension,
        agentJarProvider: org.gradle.api.provider.Provider<File>
    ) {
        val reportHtmlProp = project.layout.buildDirectory.file("reports/rewind/index.html")
        val testReportsRunsDir = project.layout.buildDirectory.dir("reports/rewind/runs")

        val enabled = isRewindEnabled(project)
        val propStrategy = localOrGradleProperty(project, "rewind.strategy")
        val propSeed = localOrGradleProperty(project, "rewind.seed")?.takeIf { it.isNotBlank() }
        val propSeeds = localOrGradleProperty(project, "rewind.seeds")?.trim()?.takeIf { it.isNotBlank() }
        val propDepth = localOrGradleProperty(project, "rewind.depth")

        if (enabled) {
            whenEvaluated(project) {
                val settings = resolveEffectiveSettings(project, ext)
                val autoSeedEnabled = propSeed == null && settings.autoSeed
                val staticSeed = if (autoSeedEnabled) null else (propSeed ?: "0")
                val autoSeedServiceProvider = if (autoSeedEnabled) {
                    project.gradle.sharedServices.registerIfAbsent(
                        "rewindAutoSeedService",
                        RewindAutoSeedService::class.java
                    ) {}
                } else {
                    null
                }
                project.tasks.withType(Test::class.java).configureEach {
                    val testTask = this
                    val agentFile = agentJarProvider.get()
                    val junitFile = resolveJunitJar(project)
                    val strategy = propStrategy ?: ext.strategy.get()
                    val depth = propDepth ?: ext.depth.get().toString()
                    val maxSteps = ext.maxSteps.get().toString()
                    val runsOutDir = testReportsRunsDir.get().asFile

                    if (!settings.reuseForks) {
                        testTask.forkEvery = 1
                        testTask.maxParallelForks = 1
                    }
                    if (!settings.preserveCache) {
                        disableTaskCache(testTask)
                    }
                    val cp = testTask.classpath
                    if (cp is org.gradle.api.file.ConfigurableFileCollection) {
                        cp.from(junitFile)
                    } else {
                        testTask.classpath = cp + project.files(junitFile)
                    }
                    val opts = testTask.options
                    if (opts is org.gradle.api.tasks.testing.testng.TestNGOptions) {
                        if (!opts.listeners.contains("dev.rewind.testng.RewindTestNGListener")) {
                            opts.listeners.add("dev.rewind.testng.RewindTestNGListener")
                        }
                        opts.parallel = "none"
                        opts.threadCount = 1
                        val testCp = testTask.classpath
                        if (testCp is org.gradle.api.file.ConfigurableFileCollection) {
                            testCp.from(agentFile)
                        } else {
                            testTask.classpath = testCp + project.files(agentFile)
                        }
                    }
                    if (testTask.systemProperties.containsKey("junit.jupiter.execution.parallel.enabled")) {
                        testTask.systemProperty("junit.jupiter.execution.parallel.enabled", "false")
                    }
                    testTask.jvmArgs(
                        "-javaagent:${agentFile.absolutePath}",
                        "-Djunit.jupiter.extensions.autodetection.enabled=true",
                        "-Djunit.jupiter.execution.parallel.enabled=false",
                        "-Drewind.active=true",
                        "-Drewind.strategy=$strategy",
                        "-Drewind.seeds=${propSeeds ?: "1"}",
                        "-Drewind.depth=$depth",
                        "-Drewind.maxSteps=$maxSteps",
                        "-Drewind.granularity=${settings.granularity}",
                        "-Drewind.recordEvents=${settings.recordEvents}",
                        "-Drewind.storeDir=${runsOutDir.absolutePath}"
                    )
                    if (staticSeed != null) {
                        testTask.jvmArgs("-Drewind.seed=$staticSeed")
                    } else {
                        testTask.usesService(autoSeedServiceProvider!!)
                        testTask.jvmArgumentProviders.add(
                            RewindAutoSeedJvmArgsProvider(
                                taskPath = testTask.path,
                                autoSeedService = autoSeedServiceProvider
                            )
                        )
                    }
                    val optionalForwardedProps = listOf(
                        "rewind.testOrderSeed",
                        "rewind.clockChaos",
                        "rewind.clockEpochPreset",
                        "rewind.listdirShuffle",
                        "rewind.hermeticFs",
                        "rewind.failOnUnhermeticFs",
                        "rewind.gcChaos",
                        "rewind.checkStateLeak",
                        "rewind.detectSubprocess",
                        "rewind.detectLockCycles",
                        "rewind.detectRaces",
                        "rewind.checkResourceLeaks",
                        "rewind.seedEntropy",
                        "rewind.spuriousWakeups",
                        "rewind.staleReads",
                        "rewind.timeoutChaos",
                        "rewind.interruptChaos",
                        "rewind.workerSeed",
                        "rewind.forcedStep",
                        "rewind.forcedTid",
                        "rewind.recordBranchPoints",
                        "rewind.testngGroups",
                        "rewind.testngExcludedGroups"
                    )
                    for (propName in optionalForwardedProps) {
                        val value = localOrGradleProperty(project, propName)?.trim()?.takeIf { it.isNotEmpty() }
                        if (value != null) {
                            appendSystemPropertyJvmArgIfAbsent(testTask, propName, value)
                        }
                    }
                    forwardUserCliProperties(project, testTask)

                    testTask.doFirst(RewindReportAction(
                        staticSeed, testTask.path, autoSeedServiceProvider,
                        strategy, depth, settings.granularity, settings.autoSeed,
                        runsOutDir, reportHtmlProp.get().asFile
                    ))
                }
            }
        }

        val isKmp = project.plugins.hasPlugin("org.jetbrains.kotlin.multiplatform")
        val javaExt = project.extensions.findByType(JavaPluginExtension::class.java)
        val hasJvmTest = project.tasks.names.contains("jvmTest")
        val hasTestClasses = project.tasks.names.contains("testClasses")
        val hasExplicitTaskProp = resolveRequestedTestTaskProperty(project) != null

        var eagerlyRegisteredForTest = false
        var eagerTestClassesDirs: FileCollection? = null

        if (javaExt != null && !isKmp && !hasJvmTest && hasTestClasses && !hasExplicitTaskProp) {
            val testSourceSet = javaExt.sourceSets.findByName("test")
            eagerTestClassesDirs = testSourceSet?.output?.classesDirs
            registerVerificationTasks(
                project = project,
                ext = ext,
                agentJarProvider = agentJarProvider,
                classesDirs = eagerTestClassesDirs,
                classpath = testSourceSet?.runtimeClasspath,
                preferredTestTaskName = "test",
                compileDependsOn = "testClasses"
            )
            eagerlyRegisteredForTest = true
        }

        whenEvaluated(project) {
            val rawRequested = resolveRequestedTestTaskProperty(project)
                ?: ext.testTask.orNull?.trim()?.takeIf { it.isNotEmpty() }
            val requestedTaskName = normalizeRequestedTestTaskName(project, rawRequested)
            val resolvedJavaExt = project.extensions.findByType(JavaPluginExtension::class.java)

            if ("rewindCheck" !in project.tasks.names) {
                val requestedTask = requestedTaskName?.let { project.tasks.findByName(it) as? Test }
                val targetTask = requestedTask
                    ?: (project.tasks.findByName("jvmTest") as? Test)
                    ?: (project.tasks.findByName("test") as? Test)
                if (targetTask != null) {
                    val targetSourceSet = resolvedJavaExt?.sourceSets?.findByName(targetTask.name)
                    val classesDirs = nonEmptyFileCollectionOrNull(targetTask.testClassesDirs)
                        ?: targetSourceSet?.output?.classesDirs
                        ?: targetTask.testClassesDirs
                    val classpath = nonEmptyFileCollectionOrNull(targetTask.classpath)
                        ?: targetSourceSet?.runtimeClasspath
                        ?: targetTask.classpath
                    val compileDep = deriveClassesTaskName(project, resolvedJavaExt, targetTask.name)
                    registerVerificationTasks(
                        project = project,
                        ext = ext,
                        agentJarProvider = agentJarProvider,
                        classesDirs = classesDirs,
                        classpath = classpath,
                        preferredTestTaskName = targetTask.name,
                        compileDependsOn = compileDep
                    )
                }
            } else if (eagerlyRegisteredForTest && requestedTaskName != null && requestedTaskName != "test") {
                val requestedTask = project.tasks.findByName(requestedTaskName) as? Test
                val targetSourceSet = resolvedJavaExt?.sourceSets?.findByName(requestedTaskName)
                if (requestedTask != null || targetSourceSet != null) {
                    val effectiveTaskName = requestedTask?.name ?: requestedTaskName
                    val newClassesDirs = nonEmptyFileCollectionOrNull(requestedTask?.testClassesDirs)
                        ?: targetSourceSet?.output?.classesDirs
                        ?: requestedTask?.testClassesDirs
                    val newClasspath = nonEmptyFileCollectionOrNull(requestedTask?.classpath)
                        ?: targetSourceSet?.runtimeClasspath
                        ?: requestedTask?.classpath
                    val newCompileDep = deriveClassesTaskName(project, resolvedJavaExt, effectiveTaskName)
                    project.tasks.named("rewindCheck", RewindCheckTask::class.java).configure {
                        configureRewindCheckTarget(
                            project = project,
                            task = this,
                            classesDirs = newClassesDirs,
                            classpath = newClasspath,
                            preferredTestTaskName = effectiveTaskName,
                            compileDependsOn = newCompileDep,
                            previousCompileDependsOn = "testClasses",
                            previousClassesDirs = eagerTestClassesDirs
                        )
                    }
                }
            }
        }
    }

    private fun configureRewindCheckTarget(
        project: Project,
        task: RewindCheckTask,
        classesDirs: FileCollection?,
        classpath: FileCollection?,
        preferredTestTaskName: String,
        compileDependsOn: String?,
        previousCompileDependsOn: String? = null,
        previousClassesDirs: FileCollection? = null
    ) {
        if (previousCompileDependsOn != null || previousClassesDirs != null) {
            val filteredDeps = task.dependsOn.filterNot { dep ->
                (previousCompileDependsOn != null && dep == previousCompileDependsOn) ||
                    (previousClassesDirs != null && dep === previousClassesDirs)
            }
            task.setDependsOn(filteredDeps)
        }
        if (compileDependsOn != null) {
            task.dependsOn(compileDependsOn)
        }
        if (classesDirs != null) {
            task.testClassesDirs.setFrom(classesDirs)
            task.dependsOn(classesDirs)
        } else {
            task.testClassesDirs.setFrom(emptyList<Any>())
        }
        if (classpath != null) {
            task.testClasspath.setFrom(classpath)
        } else {
            task.testClasspath.setFrom(emptyList<Any>())
        }
        val precomputedUserProps = collectForwardableUserProperties(project)
        val targetTestTask = resolveTargetTestTask(project, preferredTestTaskName)
        task.declaredTestInputsFile.set(
            project.layout.buildDirectory.file("reports/rewind/test-inputs/${preferredTestTaskName}.txt")
        )
        if (targetTestTask != null) {
            // A file collection (not a mapped `elements` provider): rewindCheck depends on it, so the
            // producers of the test task's inputs run first (F-FRAME-05).
            task.declaredTestInputFiles.setFrom(targetTestTask.inputs.files)
            task.declaredTestInputPaths.set(emptyList())
            val baseArgs = collectForwardedTestJvmArgs(targetTestTask.allJvmArgs)
            task.jvmArgs.set(mergeForwardedUserProperties(precomputedUserProps, baseArgs))
            val fallbackJavaHome = runCatching {
                val exe = targetTestTask.executable?.takeIf { it.isNotBlank() }
                val exeFile = exe?.let { File(it) }
                if (exeFile != null && exeFile.parentFile?.name == "bin") {
                    exeFile.parentFile.parentFile?.absolutePath ?: ""
                } else {
                    ""
                }
            }.getOrDefault("")
            task.javaHomeProp.set(
                targetTestTask.javaLauncher
                    .map { it.metadata.installationPath.asFile.absolutePath }
                    .orElse(fallbackJavaHome)
            )
        } else {
            task.declaredTestInputFiles.setFrom(emptyList<Any>())
            task.declaredTestInputPaths.set(emptyList())
            task.jvmArgs.set(mergeForwardedUserProperties(precomputedUserProps, emptyList()))
            task.javaHomeProp.set("")
        }
    }

    private fun registerVerificationTasks(
        project: Project,
        ext: RewindExtension,
        agentJarProvider: org.gradle.api.provider.Provider<File>,
        classesDirs: FileCollection?,
        classpath: FileCollection?,
        preferredTestTaskName: String,
        compileDependsOn: String?
    ) {
        val storeDirProp = project.layout.projectDirectory.dir(".rewind/runs")
        val reportHtmlProp = project.layout.buildDirectory.file("reports/rewind/index.html")
        val propRewindBinary = localOrGradleProperty(project, "rewind.rewindBinary")
            ?: localOrGradleProperty(project, "rewind.binary")

        project.tasks.register("rewindCheck", RewindCheckTask::class.java) {
            group = "verification"
            description = "Runs rewindjvm deterministic concurrency exploration over test targets."
            configureRewindCheckTarget(
                project = project,
                task = this,
                classesDirs = classesDirs,
                classpath = classpath,
                preferredTestTaskName = preferredTestTaskName,
                compileDependsOn = compileDependsOn
            )
            agentJar.set(project.layout.file(agentJarProvider))
            rewindBinary.set(propRewindBinary ?: ext.rewindBinary.get())
            seeds.set(localOrGradleProperty(project, "rewind.seeds")?.toIntOrNull() ?: ext.seeds.get())
            // -Prewind.jobs > rewind { jobs } > Gradle --max-workers (the CLI default is every CPU).
            val propJobs = localOrGradleProperty(project, "rewind.jobs")?.trim()?.toIntOrNull()?.takeIf { it > 0 }
            val maxWorkerCount = project.gradle.startParameter.maxWorkerCount
            jobs.set(
                project.providers.provider {
                    propJobs ?: ext.jobs.orNull?.takeIf { it > 0 } ?: maxWorkerCount
                }
            )
            strategy.set(localOrGradleProperty(project, "rewind.strategy") ?: ext.strategy.get())
            depth.set(localOrGradleProperty(project, "rewind.depth")?.toIntOrNull() ?: ext.depth.get())
            maxSteps.set(localOrGradleProperty(project, "rewind.maxSteps")?.toLongOrNull() ?: ext.maxSteps.get())
            timeoutVirtual.set(localOrGradleProperty(project, "rewind.timeoutVirtual") ?: ext.timeoutVirtual.get())
            granularity.set(project.providers.provider { resolveEffectiveSettings(project, ext).granularity })
            autoSeed.set(project.providers.provider { resolveEffectiveSettings(project, ext).autoSeed })
            debug.set(localOrGradleProperty(project, "rewind.debug")?.toBoolean() ?: ext.debug.get())
            keepPassing.set(localOrGradleProperty(project, "rewind.keepPassing")?.toBoolean() ?: ext.keepPassing.get())
            targetFilter.set(localOrGradleProperty(project, "rewind.test"))
            localOrGradleProperty(project, "rewind.seed")?.toLongOrNull()?.let { baseSeed.set(it) }
            collectionShuffle.set(
                project.providers.provider {
                    resolveBooleanFlag(project, ext.collectionShuffle, "rewind.collectionShuffle")
                }
            )
            checkStaticMutation.set(
                project.providers.provider {
                    resolveBooleanFlag(project, ext.checkStaticMutation, "rewind.checkStaticMutation")
                }
            )
            detectPortLeaks.set(
                project.providers.provider {
                    resolveBooleanFlag(project, ext.detectPortLeaks, "rewind.detectPortLeaks")
                }
            )
            detectCheckThenAct.set(
                project.providers.provider {
                    resolveBooleanFlag(project, ext.detectCheckThenAct, "rewind.detectCheckThenAct")
                }
            )
            detectFragileAsserts.set(
                project.providers.provider {
                    resolveBooleanFlag(project, ext.detectFragileAsserts, "rewind.detectFragileAsserts")
                }
            )
            shuffleClasspath.set(
                project.providers.provider {
                    resolveBooleanFlag(project, ext.shuffleClasspath, "rewind.shuffleClasspath")
                }
            )
            workerSeed.set(
                project.providers.provider {
                    localOrGradleProperty(project, "rewind.workerSeed")?.trim()?.toLongOrNull() ?: ext.workerSeed.orNull
                }
            )
            storeDir.set(storeDirProp)
            reportHtml.set(reportHtmlProp)
            projectDirProp.set(project.layout.projectDirectory)
            projectRootDir.set(safeRootProjectDirectory(project))
        }

        project.tasks.register("rewindReplay", RewindReplayTask::class.java) {
            group = "verification"
            description = "Replays a stored rewindjvm run deterministically."
            rewindBinary.set(propRewindBinary ?: ext.rewindBinary.get())
            runId.set(localOrGradleProperty(project, "rewind.runId"))
            debug.set(localOrGradleProperty(project, "rewind.debug")?.toBoolean() ?: ext.debug.get())
            storeDir.set(storeDirProp)
            projectDirProp.set(project.layout.projectDirectory)
            projectRootDir.set(safeRootProjectDirectory(project))
        }

        project.tasks.register("rewindFork", RewindForkTask::class.java) {
            group = "verification"
            description = "Forks execution from a specific step of a stored rewindjvm run."
            rewindBinary.set(propRewindBinary ?: ext.rewindBinary.get())
            runId.set(localOrGradleProperty(project, "rewind.runId"))
            localOrGradleProperty(project, "rewind.from")?.toLongOrNull()?.let { fromStep.set(it) }
            localOrGradleProperty(project, "rewind.seed")?.toLongOrNull()?.let { seed.set(it) }
            strategy.set(localOrGradleProperty(project, "rewind.strategy") ?: ext.strategy.get())
            depth.set(localOrGradleProperty(project, "rewind.depth")?.toIntOrNull() ?: ext.depth.get())
            debug.set(localOrGradleProperty(project, "rewind.debug")?.toBoolean() ?: ext.debug.get())
            storeDir.set(storeDirProp)
            projectDirProp.set(project.layout.projectDirectory)
            projectRootDir.set(safeRootProjectDirectory(project))
        }
    }

    private fun configureIsolatedOrderGate(project: Project, ext: RewindExtension) {
        whenEvaluated(project) {
            val explicitSeed = localOrGradleProperty(project, "rewind.taskOrderSeed")
                ?.trim()?.takeIf { it.isNotEmpty() }?.toLongOrNull()
                ?: ext.taskOrderSeed.orNull
            val swapTaskPairRaw = localOrGradleProperty(project, "rewind.swapTaskPair")
                ?.trim()?.takeIf { it.isNotEmpty() }
            val forceTaskOrderRaw = (localOrGradleProperty(project, "rewind.forceTaskOrder")
                ?.trim()?.takeIf { it.isNotEmpty() }
                ?: localOrGradleProperty(project, "rewind.taskOrder")?.trim()?.takeIf { it.isNotEmpty() })
            val taskOrderControlEnabled = parseBooleanProperty(project, "rewind.taskOrderControl") == true
            val taskOrderControlFile = localOrGradleProperty(project, "rewind.taskOrderControlFile")
                ?.trim()?.takeIf { it.isNotEmpty() }
            val requestedTaskOrder = project.gradle.startParameter.taskNames.any {
                it == "rewindTaskOrder" || it.endsWith(":rewindTaskOrder")
            }
            val settings = resolveEffectiveSettings(project, ext)
            val active = explicitSeed != null ||
                swapTaskPairRaw != null ||
                forceTaskOrderRaw != null ||
                taskOrderControlEnabled ||
                taskOrderControlFile != null ||
                requestedTaskOrder ||
                settings.autoSeed
            if (!active) return@whenEvaluated

            val autoSeedOrder = explicitSeed == null &&
                swapTaskPairRaw == null &&
                forceTaskOrderRaw == null &&
                !requestedTaskOrder &&
                settings.autoSeed
            val seedConfigured = explicitSeed != null || requestedTaskOrder || autoSeedOrder
            val activeSeed = explicitSeed ?: 0L
            val strictOrderingProp = parseBooleanProperty(project, "rewind.strictTaskOrder")
            val strictCleanProp = parseBooleanProperty(project, RewindStaleOutputCleaner.STRICT_PROPERTY) == true
            val cleanStaleOutputsRequested = parseBooleanProperty(project, RewindStaleOutputCleaner.PROPERTY) == true
            val cleanToken = if (cleanStaleOutputsRequested) {
                cleanStaleOutputsTokenFor(project.gradle)
            } else {
                null
            }
            val isolatedProjects = isIsolatedProjectsEnabled(project)
            val plannedPathsRef = AtomicReference<List<String>>(emptyList())
            val plannedPredsJsonRef = AtomicReference<String>("")
            val cleanPlanRef = cleanPlanRefFor(project.gradle)
            val cleanPlanTasksRef = cleanPlanTasksRefFor(project.gradle)
            val unperformedCleanReason = if (isolatedProjects) "isolated_projects_unsupported" else null

            val cleanerProvider = if (cleanToken != null) {
                RewindStaleOutputCleaner.install(
                    rootProject = project,
                    token = cleanToken,
                    projectsToAttach = emptyList(),
                    externalCleanPlanRef = cleanPlanRef,
                    externalCleanPlanTasksRef = cleanPlanTasksRef,
                    unperformedReason = unperformedCleanReason,
                    strictClean = strictCleanProp
                )
            } else {
                null
            }

            val cleanTaskProvider = if (cleanerProvider != null) {
                val hostProject = if (isolatedProjects) project else project.rootProject
                RewindStaleOutputCleaner.ensureCleanTask(hostProject, cleanerProvider)
            } else {
                null
            }
            val cliExcludedTasks = project.gradle.startParameter.excludedTaskNames.toSet()
            val isNewRegistration = project.gradle.sharedServices.registrations
                .findByName(RewindIsolatedOrderGateService.SERVICE_NAME) == null
            val gateProvider = RewindIsolatedOrderGateService.registerService(
                project = project,
                seed = activeSeed,
                controlFile = resolveControlFile(project, taskOrderControlFile),
                forceTaskOrder = forceTaskOrderRaw,
                swapTaskPair = swapTaskPairRaw,
                logSeedOnFailure = settings.autoSeed,
                seedConfigured = seedConfigured,
                strictOrdering = strictOrderingProp,
                plannedTaskPaths = if (!isolatedProjects) {
                    project.providers.provider { plannedPathsRef.get() }
                } else {
                    null
                },
                plannedPredecessorsJson = if (!isolatedProjects) {
                    project.providers.provider { plannedPredsJsonRef.get() }
                } else {
                    null
                },
                autoSeed = autoSeedOrder,
                cleanedStaleOutputsToken = cleanToken,
                cleanStaleOutputsExpected = cleanToken != null,
                cleanStaleOutputsUnperformedReason = if (cleanToken != null) unperformedCleanReason else null,
                strictCleanStaleOutputs = strictCleanProp,
                taskOrderControlRequested = taskOrderControlEnabled,
                listenerRegistry = listenerRegistry
            )
            val validateHostProject = if (isolatedProjects) project else project.rootProject
            val validateTaskProvider = RewindOrderGateValidator.ensureValidateTask(
                hostProject = validateHostProject,
                isolatedOrderGateServiceProvider = gateProvider,
                cleanTaskProvider = cleanTaskProvider
            )
            if (isNewRegistration && !isolatedProjects) {
                attachIsolatedOrderGateGraphCollector(
                    project = project,
                    gateProvider = gateProvider,
                    plannedPathsRef = plannedPathsRef,
                    plannedPredsJsonRef = plannedPredsJsonRef,
                    cliExcludedTasks = cliExcludedTasks,
                    cleanPlanTasksRef = cleanPlanTasksRef
                )
            }
            if (!isolatedProjects) {
                val root = project.rootProject
                if (cleanerProvider != null && cleanTaskProvider != null) {
                    for (cleanProj in selectProjectsToOrder(root)) {
                        attachCleanerOnce(cleanProj, cleanerProvider, cleanTaskProvider)
                    }
                }
                for (gateProj in selectProjectsToOrder(root)) {
                    attachIsolatedOrderGateOnce(
                        project = gateProj,
                        gateProvider = gateProvider,
                        cleanerProvider = cleanerProvider,
                        cliExcludedTasks = cliExcludedTasks,
                        validateTaskProvider = validateTaskProvider
                    )
                }
                if (isNewRegistration) {
                    project.gradle.projectsEvaluated {
                        val eligibleProjects = selectProjectsToOrder(root)
                        if (cleanerProvider != null && cleanTaskProvider != null) {
                            for (cleanProj in eligibleProjects) {
                                attachCleanerOnce(cleanProj, cleanerProvider, cleanTaskProvider)
                            }
                        }
                        for (gateProj in eligibleProjects) {
                            attachIsolatedOrderGateOnce(
                                project = gateProj,
                                gateProvider = gateProvider,
                                cleanerProvider = cleanerProvider,
                                cliExcludedTasks = cliExcludedTasks,
                                validateTaskProvider = validateTaskProvider
                            )
                        }
                    }
                }
            } else {
                if (cleanerProvider != null && cleanTaskProvider != null) {
                    attachCleanerOnce(project, cleanerProvider, cleanTaskProvider)
                }
                attachIsolatedOrderGateOnce(
                    project = project,
                    gateProvider = gateProvider,
                    cleanerProvider = cleanerProvider,
                    cliExcludedTasks = cliExcludedTasks,
                    validateTaskProvider = validateTaskProvider
                )
            }
            if (project.path == ":" && requestedTaskOrder) {
                project.tasks.named("rewindTaskOrder").configure {
                    dependsOn(validateTaskProvider)
                    if (isolatedProjects) {
                        val rewindTaskOrderPath = path
                        usesService(gateProvider)
                        doLast {
                            val service = gateProvider.get()
                            val ordered = service.effectiveOrderedTasks()
                            val resolutionErr = service.orderResolutionFailure()
                            if (resolutionErr != null) {
                                service.recordEnforcementViolation(rewindTaskOrderPath, resolutionErr)
                                if (service.shouldFailOnOrderViolation()) {
                                    throw org.gradle.api.GradleException(
                                        "[rewind] Strict task ordering could not be enforced for $rewindTaskOrderPath: $resolutionErr"
                                    )
                                }
                            } else if (ordered.isEmpty() && service.isSeedOrderNotEnforced()) {
                                service.recordEnforcementViolation(
                                    rewindTaskOrderPath,
                                    "seeded task order (seed=${service.activeSpec().seed}) could not be enforced: no_planned_tasks_registered"
                                )
                                if (service.shouldFailOnOrderViolation()) {
                                    throw org.gradle.api.GradleException(
                                        "[rewind] Strict task ordering could not be enforced for $rewindTaskOrderPath: " +
                                            "no planned-task execution list is available to enforce seeded task order."
                                    )
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    private fun configureLevel2TaskOrdering(rootProject: Project, ext: RewindExtension, isolatedProjects: Boolean) {
        val taskOrderProp = localOrGradleProperty(rootProject, "rewind.taskOrderSeed")?.toLongOrNull()
        val requestedTaskOrder = rootProject.gradle.startParameter.taskNames.any {
            it == "rewindTaskOrder" || it.endsWith(":rewindTaskOrder")
        }

        val taskOrderReportFile = rootProject.layout.buildDirectory.file("reports/rewind/task-order.txt")
        if (!isolatedProjects &&
            parseBooleanProperty(rootProject, RewindStaleOutputCleaner.PROPERTY) == true &&
            RewindStaleOutputCleaner.CLEAN_TASK_NAME !in rootProject.tasks.names
        ) {
            rootProject.tasks.register(
                RewindStaleOutputCleaner.CLEAN_TASK_NAME,
                RewindCleanStaleOutputsTask::class.java
            ) {
                group = "verification"
                description = "Cleans stale declared outputs before participating task actions execute."
                outputs.upToDateWhen { false }
                outputs.cacheIf { false }
            }
        }
        val rewindTaskOrderTask = rootProject.tasks.register("rewindTaskOrder") {
            group = "verification"
            description = "Runs verification tasks in a deterministic seed-shuffled topological order (Level 2)."
            doLast {
                val report = taskOrderReportFile.get().asFile
                logger.lifecycle("[rewind] Task execution order will be written to file://${report.absolutePath}")
            }
        }

        val detectedNoDaemon = isNoDaemonConfigured(rootProject)
        val detectedMaxWorkers = resolveConfiguredMaxWorkers(rootProject)
        val workerSeedProvider = rootProject.providers.provider {
            localOrGradleProperty(rootProject, "rewind.workerSeed")?.trim()?.toLongOrNull() ?: ext.workerSeed.orNull
        }

        val rewindCheckBuildTask = rootProject.tasks.register("rewindCheckBuild", RewindCheckBuildTask::class.java) {
            group = "verification"
            description = "Runs Gradle build tasks across multiple task-order seeds to detect flaky task dependencies."
            buildTasks.set(localOrGradleProperty(rootProject, "rewind.buildTasks"))
            seeds.set(localOrGradleProperty(rootProject, "rewind.seeds")?.toIntOrNull() ?: 10)
            baseSeed.set(localOrGradleProperty(rootProject, "rewind.seed")?.toLongOrNull() ?: 0L)
            auditOutputs.set(
                rootProject.providers.provider {
                    parseBooleanProperty(rootProject, "rewind.auditOutputs") ?: ext.auditOutputs.get()
                }
            )
            outputFiles.set(localOrGradleProperty(rootProject, "rewind.outputFiles"))
            workerSeed.set(workerSeedProvider)
            projectRootDir.set(rootProject.layout.projectDirectory)
            taskOrderFile.set(rootProject.layout.buildDirectory.file("reports/rewind/task-order.txt"))
            reportJson.set(rootProject.layout.buildDirectory.file("reports/rewind/build-flakiness.json"))
            hermeticityReportJson.set(rootProject.layout.buildDirectory.file("reports/rewind/hermeticity-report.json"))
            initScripts.set(rootProject.gradle.startParameter.initScripts.map { it.absolutePath })
            RewindNestedBuildSupport.configure(this, rootProject.gradle.startParameter)
            rootProject.gradle.gradleHomeDir?.let { gradleHomeDir.set(it) }
            if (detectedNoDaemon) {
                noDaemon.set(true)
            }
            if (detectedMaxWorkers != null) {
                maxWorkers.set(detectedMaxWorkers)
            }
            System.getProperty("rewind.pluginJar")?.takeIf { it.isNotBlank() }?.let { pluginJarProp.set(it) }
            outputs.upToDateWhen { false }
            outputs.cacheIf { false }
        }

        val rewindAuditBuildTask = rootProject.tasks.register("rewindAuditBuild", RewindAuditBuildTask::class.java) {
            group = "verification"
            description = "Audits task graph overlaps, undeclared I/O, cache poisoning, and artifact reproducibility."
            buildTasks.set(localOrGradleProperty(rootProject, "rewind.buildTasks"))
            defaultAssembleAvailable.set(
                rootProject.providers.provider {
                    if (isolatedProjects) {
                        "assemble" in rootProject.tasks.names
                    } else {
                        rootProject.allprojects.any { "assemble" in it.tasks.names }
                    }
                }
            )
            seeds.set(localOrGradleProperty(rootProject, "rewind.seeds")?.toIntOrNull() ?: 3)
            baseSeed.set(localOrGradleProperty(rootProject, "rewind.seed")?.toLongOrNull() ?: 0L)
            outputFiles.set(localOrGradleProperty(rootProject, "rewind.outputFiles"))
            compareDir.set(localOrGradleProperty(rootProject, "rewind.compareDir"))
            auditCache.set(parseBooleanProperty(rootProject, "rewind.auditCache") ?: true)
            auditOutputs.set(parseBooleanProperty(rootProject, "rewind.auditOutputs") ?: true)
            auditTaskOverlap.set(parseBooleanProperty(rootProject, "rewind.auditTaskOverlap") ?: true)
            auditConfigLeaks.set(parseBooleanProperty(rootProject, "rewind.auditConfigLeaks") ?: true)
            workerSeed.set(workerSeedProvider)
            auditIncludeTestReports.set(parseBooleanProperty(rootProject, "rewind.auditIncludeTestReports") ?: false)
            failOnViolation.set(parseBooleanProperty(rootProject, "rewind.failOnHermeticityViolation") ?: true)
            projectRootDir.set(rootProject.layout.projectDirectory)
            taskOrderFile.set(rootProject.layout.buildDirectory.file("reports/rewind/task-order.txt"))
            reportJson.set(rootProject.layout.buildDirectory.file("reports/rewind/hermeticity-report.json"))
            initScripts.set(rootProject.gradle.startParameter.initScripts.map { it.absolutePath })
            RewindNestedBuildSupport.configure(this, rootProject.gradle.startParameter)
            rootProject.gradle.gradleHomeDir?.let { gradleHomeDir.set(it) }
            if (detectedNoDaemon) {
                noDaemon.set(true)
            }
            if (detectedMaxWorkers != null) {
                maxWorkers.set(detectedMaxWorkers)
            }
            System.getProperty("rewind.pluginJar")?.takeIf { it.isNotBlank() }?.let { pluginJarProp.set(it) }
            outputs.upToDateWhen { false }
            outputs.cacheIf { false }
        }

        rootProject.tasks.register("rewindDiffArtifacts", RewindDiffArtifactsTask::class.java) {
            group = "verification"
            description = "Compares two files or output directories entry-by-entry using RewindArtifactAuditor."
            artifactA.set(localOrGradleProperty(rootProject, "rewind.artifactA"))
            artifactB.set(localOrGradleProperty(rootProject, "rewind.artifactB"))
            includeTestReports.set(parseBooleanProperty(rootProject, "rewind.auditIncludeTestReports") ?: false)
            failOnViolation.set(parseBooleanProperty(rootProject, "rewind.failOnHermeticityViolation") ?: true)
            projectRootDir.set(rootProject.layout.projectDirectory)
            reportJson.set(rootProject.layout.buildDirectory.file("reports/rewind/hermeticity-report.json"))
            outputs.upToDateWhen { false }
            outputs.cacheIf { false }
        }

        rootProject.tasks.register("rewindExplainCache", RewindExplainCacheTask::class.java) {
            group = "verification"
            description = "Snapshots and diffs task input fingerprints across runs to explain cache/up-to-date misses."
            buildTasks.set(localOrGradleProperty(rootProject, "rewind.buildTasks"))
            defaultAssembleAvailable.set(
                rootProject.providers.provider {
                    if (isolatedProjects) {
                        "assemble" in rootProject.tasks.names
                    } else {
                        rootProject.allprojects.any { "assemble" in it.tasks.names }
                    }
                }
            )
            defaultClassesAvailable.set(
                rootProject.providers.provider {
                    if (isolatedProjects) {
                        "classes" in rootProject.tasks.names
                    } else {
                        rootProject.allprojects.any { "classes" in it.tasks.names }
                    }
                }
            )
            baselineFingerprints.set(localOrGradleProperty(rootProject, "rewind.baselineFingerprints"))
            currentFingerprints.set(localOrGradleProperty(rootProject, "rewind.currentFingerprints"))
            workerSeed.set(workerSeedProvider)
            projectRootDir.set(rootProject.layout.projectDirectory)
            fingerprintsJson.set(rootProject.layout.buildDirectory.file("reports/rewind/cache-fingerprints.json"))
            prevFingerprintsJson.set(rootProject.layout.buildDirectory.file("reports/rewind/cache-fingerprints.prev.json"))
            reportJson.set(rootProject.layout.buildDirectory.file("reports/rewind/cache-explain.json"))
            initScripts.set(rootProject.gradle.startParameter.initScripts.map { it.absolutePath })
            RewindNestedBuildSupport.configure(this, rootProject.gradle.startParameter)
            rootProject.gradle.gradleHomeDir?.let { gradleHomeDir.set(it) }
            if (detectedNoDaemon) {
                noDaemon.set(true)
            }
            if (detectedMaxWorkers != null) {
                maxWorkers.set(detectedMaxWorkers)
            }
            System.getProperty("rewind.pluginJar")?.takeIf { it.isNotBlank() }?.let { pluginJarProp.set(it) }
            outputs.upToDateWhen { false }
            outputs.cacheIf { false }
        }

        rootProject.tasks.register("rewindAuditCodegen", RewindAuditCodegenTask::class.java) {
            group = "verification"
            description = "Audits code generation and compilation determinism across clean seeded runs."
            codegenTasks.set(localOrGradleProperty(rootProject, "rewind.codegenTasks"))
            defaultCodegenTasks.set(
                rootProject.providers.provider {
                    discoverDefaultCodegenTasks(rootProject, isolatedProjects)
                }
            )
            baseSeed.set(localOrGradleProperty(rootProject, "rewind.seed")?.toLongOrNull() ?: 0L)
            failOnViolation.set(parseBooleanProperty(rootProject, "rewind.failOnHermeticityViolation") ?: true)
            workerSeed.set(workerSeedProvider)
            projectRootDir.set(rootProject.layout.projectDirectory)
            projectDirs.set(
                rootProject.providers.provider {
                    if (isolatedProjects) {
                        listOf(rootProject.projectDir.absolutePath)
                    } else {
                        rootProject.allprojects.map { it.projectDir.absolutePath }
                    }
                }
            )
            projectBuildDirs.set(
                rootProject.providers.provider {
                    if (isolatedProjects) {
                        listOf(rootProject.layout.buildDirectory.get().asFile.absolutePath)
                    } else {
                        rootProject.allprojects.map { it.layout.buildDirectory.get().asFile.absolutePath }
                    }
                }
            )
            reportJson.set(rootProject.layout.buildDirectory.file("reports/rewind/codegen-audit.json"))
            initScripts.set(rootProject.gradle.startParameter.initScripts.map { it.absolutePath })
            RewindNestedBuildSupport.configure(this, rootProject.gradle.startParameter)
            rootProject.gradle.gradleHomeDir?.let { gradleHomeDir.set(it) }
            if (detectedNoDaemon) {
                noDaemon.set(true)
            }
            if (detectedMaxWorkers != null) {
                maxWorkers.set(detectedMaxWorkers)
            }
            System.getProperty("rewind.pluginJar")?.takeIf { it.isNotBlank() }?.let { pluginJarProp.set(it) }
            outputs.upToDateWhen { false }
            outputs.cacheIf { false }
        }

        val defaultAssembleAvailableProvider = rootProject.providers.provider {
            if (isolatedProjects) {
                "assemble" in rootProject.tasks.names
            } else {
                rootProject.allprojects.any { "assemble" in it.tasks.names }
            }
        }
        val defaultClassesAvailableProvider = rootProject.providers.provider {
            if (isolatedProjects) {
                "classes" in rootProject.tasks.names
            } else {
                rootProject.allprojects.any { "classes" in it.tasks.names }
            }
        }
        val cleanTaskAvailableProvider = rootProject.providers.provider {
            if (isolatedProjects) {
                "clean" in rootProject.tasks.names
            } else {
                rootProject.allprojects.any { "clean" in it.tasks.names }
            }
        }

        rootProject.tasks.register("rewindStateMatrix", RewindStateMatrixTask::class.java) {
            group = "verification"
            description = "Runs target build tasks across a 7-cell orthogonal state matrix (clean/incremental, cache, daemon, configuration cache)."
            buildTasks.set(localOrGradleProperty(rootProject, "rewind.buildTasks"))
            defaultAssembleAvailable.set(defaultAssembleAvailableProvider)
            defaultClassesAvailable.set(defaultClassesAvailableProvider)
            cleanTaskAvailable.set(cleanTaskAvailableProvider)
            outputFiles.set(localOrGradleProperty(rootProject, "rewind.outputFiles"))
            failOnViolation.set(parseBooleanProperty(rootProject, "rewind.failOnHermeticityViolation") ?: true)
            workerSeed.set(workerSeedProvider)
            projectRootDir.set(rootProject.layout.projectDirectory)
            reportJson.set(rootProject.layout.buildDirectory.file("reports/rewind/state-matrix.json"))
            initScripts.set(rootProject.gradle.startParameter.initScripts.map { it.absolutePath })
            RewindNestedBuildSupport.configure(this, rootProject.gradle.startParameter)
            rootProject.gradle.gradleHomeDir?.let { gradleHomeDir.set(it) }
            if (detectedMaxWorkers != null) {
                maxWorkers.set(detectedMaxWorkers)
            }
            System.getProperty("rewind.pluginJar")?.takeIf { it.isNotBlank() }?.let { pluginJarProp.set(it) }
            outputs.upToDateWhen { false }
            outputs.cacheIf { false }
        }

        rootProject.tasks.register("rewindCheckIncrementalCleanup", RewindCheckIncrementalCleanupTask::class.java) {
            group = "verification"
            description = "Checks whether mutating declared inputs leaves stale incremental outputs compared to a clean build."
            buildTasks.set(localOrGradleProperty(rootProject, "rewind.buildTasks"))
            defaultAssembleAvailable.set(defaultAssembleAvailableProvider)
            defaultClassesAvailable.set(defaultClassesAvailableProvider)
            cleanTaskAvailable.set(cleanTaskAvailableProvider)
            inputFile.set(localOrGradleProperty(rootProject, "rewind.inputFile")?.trim()?.takeIf { it.isNotEmpty() })
            mutation.set(
                localOrGradleProperty(rootProject, "rewind.mutation")?.trim()?.takeIf { it.isNotEmpty() } ?: "delete"
            )
            maxInputs.set(localOrGradleProperty(rootProject, "rewind.maxInputs")?.trim()?.toIntOrNull() ?: 3)
            failOnViolation.set(parseBooleanProperty(rootProject, "rewind.failOnHermeticityViolation") ?: true)
            workerSeed.set(workerSeedProvider)
            projectRootDir.set(rootProject.layout.projectDirectory)
            reportJson.set(rootProject.layout.buildDirectory.file("reports/rewind/incremental-cleanup.json"))
            initScripts.set(rootProject.gradle.startParameter.initScripts.map { it.absolutePath })
            RewindNestedBuildSupport.configure(this, rootProject.gradle.startParameter)
            rootProject.gradle.gradleHomeDir?.let { gradleHomeDir.set(it) }
            if (detectedNoDaemon) {
                noDaemon.set(true)
            }
            if (detectedMaxWorkers != null) {
                maxWorkers.set(detectedMaxWorkers)
            }
            System.getProperty("rewind.pluginJar")?.takeIf { it.isNotBlank() }?.let { pluginJarProp.set(it) }
            outputs.upToDateWhen { false }
            outputs.cacheIf { false }
        }

        configureHermeticityAuditing(rootProject, ext, isolatedProjects)

        if (isolatedProjects) {
            rootProject.afterEvaluate {
                rewindTaskOrderTask.configure {
                    rootProject.tasks.findByName("test")?.let { dependsOn(it) }
                }
                if (resolveBooleanFlag(rootProject, ext.offlineTrap, "rewind.offlineTrap")) {
                    registerOfflineTrapService(rootProject, listOf(rootProject))
                }
                configureTaskBundleCapture(rootProject, isolatedProjects = true)
            }
            return
        }

        rootProject.gradle.projectsEvaluated {
            val settings = resolveEffectiveSettings(rootProject, ext)

            if (!settings.preserveCache) {
                rewindTaskOrderTask.configure {
                    outputs.upToDateWhen { false }
                }
                rewindCheckBuildTask.configure {
                    outputs.upToDateWhen { false }
                    outputs.cacheIf { false }
                }
                rewindAuditBuildTask.configure {
                    outputs.upToDateWhen { false }
                    outputs.cacheIf { false }
                }
            }

            if (resolveBooleanFlag(rootProject, ext.offlineTrap, "rewind.offlineTrap")) {
                registerOfflineTrapService(rootProject, rootProject.allprojects.toList())
            }

            val overlapGateSeedVal = localOrGradleProperty(rootProject, "rewind.overlapGateSeed")?.trim()?.toLongOrNull()
                ?: ext.overlapGateSeed.orNull
            if (overlapGateSeedVal != null) {
                val cliExcludedTasks = rootProject.gradle.startParameter.excludedTaskNames.toSet()
                val allowedProjects = selectProjectsToOrder(rootProject)
                val allowedProjectPaths = allowedProjects.map { it.path }.toSet()
                val hasAnyCandidateTask = allowedProjects.any { proj ->
                    proj.tasks.names.any { name ->
                        val taskPath = if (proj.path == ":") ":$name" else "${proj.path}:$name"
                        !shouldSkipTaskForOrdering(name) &&
                            !isTaskExcludedByCli(name, taskPath, cliExcludedTasks) &&
                            !isRewindOwnTaskName(name)
                    }
                }

                if (hasAnyCandidateTask) {
                    val timeoutMsVal = localOrGradleProperty(rootProject, "rewind.overlapGateTimeoutMs")
                        ?.trim()?.toLongOrNull()
                        ?: RewindOverlapGateService.DEFAULT_TIMEOUT_MS
                    val maxWorkerCount = rootProject.gradle.startParameter.maxWorkerCount
                    val planRef = java.util.concurrent.atomic.AtomicReference<RewindOverlapGateService.OverlapGatePlan?>(null)
                    val gateProvider = rootProject.gradle.sharedServices.registerIfAbsent(
                        "rewindOverlapGateService",
                        RewindOverlapGateService::class.java
                    ) {
                        parameters.seed.set(overlapGateSeedVal)
                        parameters.timeoutMs.set(timeoutMsVal)
                        parameters.groupByTask.set(
                            rootProject.providers.provider { planRef.get()?.groupByTask ?: emptyMap() }
                        )
                        parameters.groupSizeByGroup.set(
                            rootProject.providers.provider { planRef.get()?.groupSizeByGroup ?: emptyMap() }
                        )
                        parameters.staggerMsByTask.set(
                            rootProject.providers.provider { planRef.get()?.staggerMsByTask ?: emptyMap() }
                        )
                        parameters.reportFile.set(
                            rootProject.layout.buildDirectory.file("reports/rewind/overlap-gate.json")
                        )
                    }
                    listenerRegistry.onTaskCompletion(gateProvider)
                    rootProject.gradle.taskGraph.whenReady(
                        object : org.gradle.api.Action<org.gradle.api.execution.TaskExecutionGraph> {
                            override fun execute(graph: org.gradle.api.execution.TaskExecutionGraph) {
                                val allGraphTasks = graph.allTasks
                                val scheduled = allGraphTasks.filter { task ->
                                    task.project.path in allowedProjectPaths &&
                                        !shouldSkipTaskForOrdering(task.name) &&
                                        !isTaskExcludedByCli(task.name, task.path, cliExcludedTasks) &&
                                        !isRewindOwnTaskName(task.name)
                                }
                                planRef.set(
                                    RewindOverlapGateService.computeOverlapPlan(
                                        tasks = scheduled,
                                        seed = overlapGateSeedVal,
                                        maxWorkers = maxWorkerCount,
                                        allGraphTasks = allGraphTasks
                                    )
                                )
                            }
                        }
                    )
                    for (proj in allowedProjects) {
                        proj.tasks.configureEach {
                            if (shouldSkipTaskForOrdering(name) ||
                                isTaskExcludedByCli(name, path, cliExcludedTasks) ||
                                isRewindOwnTaskName(name)
                            ) {
                                return@configureEach
                            }
                            val tp = path
                            usesService(gateProvider)
                            doFirst { gateProvider.get().awaitGate(tp) }
                        }
                    }
                }
            }

            val auditWarmLeaksEnabled = resolveBooleanFlag(rootProject, ext.auditWarmLeaks, "rewind.auditWarmLeaks")
            if (auditWarmLeaksEnabled && !isOrchestratorInvocation(rootProject)) {
                val loaderSeen = IdentityHashMap<ClassLoader, Boolean>()
                val candidateLoaders = mutableListOf<ClassLoader>()
                for (proj in rootProject.allprojects) {
                    for (cl in RewindWarmLeakAuditor.discoverCandidateClassLoaders(proj)) {
                        if (loaderSeen.put(cl, true) == null) {
                            candidateLoaders.add(cl)
                        }
                    }
                }
                val daemon = RewindWarmLeakAuditor.currentDaemonIdentity()
                val daemonKey = RewindWarmLeakAuditor.buildDaemonKey(daemon, rootProject.projectDir)
                RewindWarmLeakAuditor.registerCandidateClassLoaders(daemonKey, candidateLoaders)
                val initialClasses = RewindWarmLeakAuditor.discoverLoadedClasses(candidateLoaders)
                val startSnapshot = RewindWarmLeakAuditor.snapshotClasses(initialClasses)
                val startSnapshotJson = RewindWarmLeakAuditor.serializeSnapshotsJson(startSnapshot)

                val warmProvider = rootProject.gradle.sharedServices.registerIfAbsent(
                    "rewindWarmLeakService",
                    RewindWarmLeakService::class.java
                ) {
                    parameters.startSnapshotJson.set(startSnapshotJson)
                    parameters.rootDir.set(rootProject.layout.projectDirectory)
                    parameters.reportFile.set(
                        rootProject.layout.buildDirectory.file("reports/rewind/warm-leaks.json")
                    )
                    parameters.baselineFile.set(
                        rootProject.layout.buildDirectory.file("reports/rewind/warm-leak-baseline.json")
                    )
                    parameters.failOnViolation.set(
                        parseBooleanProperty(rootProject, "rewind.failOnHermeticityViolation")
                            ?: ext.failOnHermeticityViolation.get()
                    )
                    parameters.registryKey.set(daemonKey)
                }
                listenerRegistry.onTaskCompletion(warmProvider)
            }

            val explicitSeed = taskOrderProp ?: ext.taskOrderSeed.orNull
            val swapTaskPairRaw = localOrGradleProperty(rootProject, "rewind.swapTaskPair")
                ?.trim()?.takeIf { it.isNotEmpty() }
            val forceTaskOrderRaw = (localOrGradleProperty(rootProject, "rewind.forceTaskOrder")
                ?.trim()?.takeIf { it.isNotEmpty() }
                ?: localOrGradleProperty(rootProject, "rewind.taskOrder")?.trim()?.takeIf { it.isNotEmpty() })
            val parsedSwapPair = RewindTaskOrderService.parseSwapTaskPairProp(swapTaskPairRaw)
            val parsedForceOrder = RewindTaskOrderService.parseTaskListProp(forceTaskOrderRaw)
            val hasExplicitOrderOverride = parsedSwapPair != null ||
                parsedForceOrder.isNotEmpty() ||
                !swapTaskPairRaw.isNullOrBlank() ||
                !forceTaskOrderRaw.isNullOrBlank()
            val autoSeedOrder = explicitSeed == null && !hasExplicitOrderOverride && !requestedTaskOrder && settings.autoSeed

            // Wire rewindTaskOrder to depend on subproject verification/test tasks (or all test tasks)
            // lazily without realizing unrelated tasks such as Spotless ratchet tasks.
            rewindTaskOrderTask.configure {
                val subVerificationTasks = rootProject.subprojects.flatMap { sub ->
                    listOfNotNull(
                        runCatching { sub.tasks.findByName("test") }.getOrNull(),
                        runCatching { sub.tasks.findByName("check") }.getOrNull()
                    )
                }
                val targetTasks = if (subVerificationTasks.isNotEmpty()) {
                    subVerificationTasks
                } else {
                    rootProject.allprojects.mapNotNull { p ->
                        runCatching { p.tasks.findByName("test") }.getOrNull()
                    }
                }
                dependsOn(targetTasks)
            }

            val taskOrderControlEnabled = parseBooleanProperty(rootProject, "rewind.taskOrderControl") == true
            val taskOrderControlFile = localOrGradleProperty(rootProject, "rewind.taskOrderControlFile")
                ?.trim()?.takeIf { it.isNotEmpty() }
            val useIsolatedOrderGate = parseBooleanProperty(rootProject, "rewind.isolatedOrderGate") == true
            val ccRequested = isConfigurationCacheRequested(rootProject)
            val cleanStaleOutputsRequested = parseBooleanProperty(rootProject, RewindStaleOutputCleaner.PROPERTY) == true
            val strictCleanProp = parseBooleanProperty(rootProject, RewindStaleOutputCleaner.STRICT_PROPERTY) == true

            if (!useIsolatedOrderGate && !taskOrderControlEnabled && autoSeedOrder && ccRequested) {
                if (rootProject.gradle.sharedServices.registrations.findByName(RewindIsolatedOrderGateService.SERVICE_NAME) == null) {
                    val strictOrderingProp = parseBooleanProperty(rootProject, "rewind.strictTaskOrder")
                    val plannedPathsRef = AtomicReference<List<String>>(emptyList())
                    val plannedPredsJsonRef = AtomicReference<String>("")
                    val cleanPlanRef = cleanPlanRefFor(rootProject.gradle)
                    val cleanPlanTasksRef = cleanPlanTasksRefFor(rootProject.gradle)
                    val cleanToken = if (cleanStaleOutputsRequested) {
                        cleanStaleOutputsTokenFor(rootProject.gradle)
                    } else {
                        null
                    }
                    val projectsToOrder = selectProjectsToOrder(rootProject)
                    var cleanTaskProvider: org.gradle.api.tasks.TaskProvider<out Task>? = null
                    val cleanerProvider = if (cleanToken != null) {
                        RewindStaleOutputCleaner.install(
                            rootProject = rootProject,
                            token = cleanToken,
                            projectsToAttach = emptyList(),
                            externalCleanPlanRef = cleanPlanRef,
                            externalCleanPlanTasksRef = cleanPlanTasksRef,
                            strictClean = strictCleanProp
                        ).also { provider ->
                            val cleanTask = RewindStaleOutputCleaner.ensureCleanTask(rootProject, provider)
                            cleanTaskProvider = cleanTask
                            for (proj in projectsToOrder) {
                                attachCleanerOnce(proj, provider, cleanTask)
                            }
                        }
                    } else {
                        null
                    }
                    val gateProvider = RewindIsolatedOrderGateService.registerService(
                        project = rootProject,
                        seed = 0L,
                        controlFile = resolveControlFile(rootProject, taskOrderControlFile),
                        forceTaskOrder = forceTaskOrderRaw,
                        swapTaskPair = swapTaskPairRaw,
                        logSeedOnFailure = true,
                        seedConfigured = true,
                        strictOrdering = strictOrderingProp,
                        plannedTaskPaths = rootProject.providers.provider { plannedPathsRef.get() },
                        plannedPredecessorsJson = rootProject.providers.provider { plannedPredsJsonRef.get() },
                        autoSeed = true,
                        cleanedStaleOutputsToken = cleanToken,
                        cleanStaleOutputsExpected = cleanToken != null,
                        strictCleanStaleOutputs = strictCleanProp,
                        taskOrderControlRequested = taskOrderControlEnabled,
                        listenerRegistry = listenerRegistry
                    )
                    val validateTaskProvider = RewindOrderGateValidator.ensureValidateTask(
                        hostProject = rootProject,
                        isolatedOrderGateServiceProvider = gateProvider,
                        cleanTaskProvider = cleanTaskProvider
                    )
                    val cliExcludedTasks = rootProject.gradle.startParameter.excludedTaskNames.toSet()
                    attachIsolatedOrderGateGraphCollector(
                        project = rootProject,
                        gateProvider = gateProvider,
                        plannedPathsRef = plannedPathsRef,
                        plannedPredsJsonRef = plannedPredsJsonRef,
                        cliExcludedTasks = cliExcludedTasks,
                        cleanPlanTasksRef = if (cleanToken != null) cleanPlanTasksRef else null
                    )
                    val requestedNames = rootProject.gradle.startParameter.taskNames.toSet()
                    for (proj in projectsToOrder) {
                        attachIsolatedOrderGateOnce(
                            project = proj,
                            gateProvider = gateProvider,
                            cleanerProvider = cleanerProvider,
                            cliExcludedTasks = cliExcludedTasks,
                            validateTaskProvider = validateTaskProvider
                        )
                        if (!settings.preserveCache) {
                            proj.tasks.configureEach {
                                if (!shouldSkipTaskForOrdering(name) &&
                                    !isTaskExcludedByCli(name, path, cliExcludedTasks) &&
                                    !isRewindOwnTaskName(name) &&
                                    (this is Test || name == "check" || name.startsWith("verify") ||
                                        path in requestedNames || name in requestedNames)
                                ) {
                                    disableTaskCache(this)
                                }
                            }
                        }
                    }
                }
            } else {
                val activeSeed = explicitSeed ?: when {
                    hasExplicitOrderOverride -> 0L
                    requestedTaskOrder -> 0L
                    settings.autoSeed && !taskOrderControlEnabled && taskOrderControlFile == null ->
                        RewindTaskSupport.nextRandom63BitSeed()
                    else -> null
                }

                if (useIsolatedOrderGate && !taskOrderControlEnabled && taskOrderControlFile == null && activeSeed != null && (explicitSeed != null || hasExplicitOrderOverride)) {
                    val controlExists =
                        File(rootProject.projectDir, RewindTaskOrderService.ACTIVE_TASK_ORDER_BIN_REL).isFile ||
                            File(rootProject.projectDir, RewindTaskOrderService.ACTIVE_TASK_ORDER_JSON_REL).isFile ||
                            File(rootProject.projectDir, ".rewind/active-task-order.txt").isFile
                    if (!controlExists) {
                        val result = applyDeterministicTaskOrder(
                            rootProject = rootProject,
                            seed = activeSeed,
                            preserveCache = settings.preserveCache,
                            swapTaskPair = parsedSwapPair,
                            forceTaskOrder = parsedForceOrder,
                            rawSwapPair = swapTaskPairRaw
                        )
                        if (result.syntheticMustRunAfter.isNotEmpty()) {
                            recordSyntheticMustRunAfter(rootProject.gradle, result.syntheticMustRunAfter)
                        }
                    }
                } else if (!useIsolatedOrderGate && (activeSeed != null || taskOrderControlEnabled || taskOrderControlFile != null)) {
                    val orderFile = rootProject.layout.buildDirectory.file("reports/rewind/task-order.txt")
                    val rootProjectDirPath = rootProject.projectDir.absolutePath
                    val maxWorkersCount = rootProject.gradle.startParameter.maxWorkerCount
                    val strictOrderingProp = parseBooleanProperty(rootProject, "rewind.strictTaskOrder") == true
                    // F-BUILD-04: opt-in removal of stale declared outputs before a seeded/explicit order run.
                    val branchCleanActive = (activeSeed != null || taskOrderControlEnabled || taskOrderControlFile != null) &&
                        cleanStaleOutputsRequested
                    val cleanStaleOutputsToken = if (branchCleanActive) {
                        cleanStaleOutputsTokenFor(rootProject.gradle)
                    } else {
                        null
                    }
                    val cleanPlanRef = cleanPlanRefFor(rootProject.gradle)
                    val cleanPlanTasksRef = cleanPlanTasksRefFor(rootProject.gradle)
                    val plannedTaskPathsRef = AtomicReference<List<String>>(emptyList())
                    val plannedPredsJsonRef = AtomicReference<String>("")
                    val expectedOrderableTargetPathsRef = AtomicReference<List<String>>(emptyList())
                    val expectedOrderableTargetsPopulatedRef = AtomicReference<Boolean>(false)
                    val plannedOrderRef = AtomicReference<List<String>>(emptyList())
                    val plannedOrderComputedRef = AtomicReference<Boolean>(false)
                    val unresolvedOrderTokensRef = AtomicReference<List<String>>(emptyList())
                    val rejectedOrderConstraintsRef = AtomicReference<List<String>>(emptyList())

                    val serviceProvider = rootProject.gradle.sharedServices.registerIfAbsent(
                        "rewindTaskOrderService",
                        RewindTaskOrderService::class.java
                    ) {
                        parameters.outputFile.set(orderFile)
                        if (activeSeed != null) {
                            parameters.seed.set(activeSeed)
                            parameters.logSeedOnFailure.set(settings.autoSeed)
                        }
                        if (swapTaskPairRaw != null) {
                            parameters.swapTaskPair.set(swapTaskPairRaw)
                        }
                        if (forceTaskOrderRaw != null) {
                            parameters.forceTaskOrder.set(forceTaskOrderRaw)
                        }
                        parameters.projectDirPath.set(rootProjectDirPath)
                        parameters.maxWorkers.set(maxWorkersCount)
                        parameters.strictOrdering.set(strictOrderingProp)
                        parameters.strictCleanStaleOutputs.set(strictCleanProp)
                        parameters.taskOrderControlRequested.set(taskOrderControlEnabled)
                        parameters.controlFileExplicit.set(taskOrderControlFile != null)
                        parameters.plannedTaskPaths.set(rootProject.providers.provider { plannedTaskPathsRef.get() })
                        parameters.plannedPredecessorsJson.set(rootProject.providers.provider { plannedPredsJsonRef.get() })
                        parameters.expectedOrderableTargetPaths.set(
                            rootProject.providers.provider { expectedOrderableTargetPathsRef.get() }
                        )
                        parameters.expectedOrderableTargetsPopulated.set(
                            rootProject.providers.provider { expectedOrderableTargetsPopulatedRef.get() }
                        )
                        parameters.plannedTaskOrder.set(rootProject.providers.provider { plannedOrderRef.get() })
                        parameters.plannedOrderComputed.set(rootProject.providers.provider { plannedOrderComputedRef.get() })
                        parameters.unresolvedOrderTokens.set(rootProject.providers.provider { unresolvedOrderTokensRef.get() })
                        parameters.rejectedOrderConstraints.set(rootProject.providers.provider { rejectedOrderConstraintsRef.get() })
                        val resolvedNonIsoControlPath = resolveControlFile(rootProject, taskOrderControlFile)?.absolutePath
                        if (resolvedNonIsoControlPath != null) {
                            parameters.controlFilePath.set(resolvedNonIsoControlPath)
                        }
                        if (cleanStaleOutputsToken != null) {
                            parameters.cleanedStaleOutputsToken.set(cleanStaleOutputsToken)
                            parameters.cleanStaleOutputsExpected.set(true)
                        }
                    }
                    listenerRegistry.onTaskCompletion(serviceProvider)

                    var cleanTaskProvider: org.gradle.api.tasks.TaskProvider<out Task>? = null
                    val cleanerProvider = if (cleanStaleOutputsToken != null) {
                        RewindStaleOutputCleaner.install(
                            rootProject = rootProject,
                            token = cleanStaleOutputsToken,
                            projectsToAttach = emptyList(),
                            externalCleanPlanRef = cleanPlanRef,
                            externalCleanPlanTasksRef = cleanPlanTasksRef,
                            strictClean = strictCleanProp
                        ).also { provider ->
                            val cleanTask = RewindStaleOutputCleaner.ensureCleanTask(rootProject, provider)
                            cleanTaskProvider = cleanTask
                            for (proj in selectProjectsToOrder(rootProject)) {
                                attachCleanerOnce(proj, provider, cleanTask)
                            }
                        }
                    } else {
                        null
                    }

                    val deterministicResult = if (activeSeed != null) {
                        applyDeterministicTaskOrder(
                            rootProject = rootProject,
                            seed = activeSeed,
                            preserveCache = settings.preserveCache,
                            swapTaskPair = parsedSwapPair,
                            forceTaskOrder = parsedForceOrder,
                            rawSwapPair = swapTaskPairRaw
                        )
                    } else {
                        DeterministicOrderResult(
                            plannedOrder = emptyList(),
                            orderComputed = false,
                            unresolvedTokens = emptyList(),
                            syntheticMustRunAfter = emptyMap()
                        )
                    }
                    plannedOrderRef.set(deterministicResult.plannedOrder)
                    plannedOrderComputedRef.set(deterministicResult.orderComputed)
                    unresolvedOrderTokensRef.set(deterministicResult.unresolvedTokens)
                    rejectedOrderConstraintsRef.set(deterministicResult.rejectedConstraints)
                    if (deterministicResult.rejectedConstraints.isNotEmpty()) {
                        rootProject.logger.warn(
                            "[rewind] Rejected forced-order constraint(s) contradicting hard task dependencies: " +
                                deterministicResult.rejectedConstraints.joinToString("; ")
                        )
                    }
                    if (deterministicResult.syntheticMustRunAfter.isNotEmpty()) {
                        recordSyntheticMustRunAfter(rootProject.gradle, deterministicResult.syntheticMustRunAfter)
                    }

                    val attachGateActions = taskOrderControlEnabled ||
                        taskOrderControlFile != null ||
                        strictOrderingProp ||
                        strictCleanProp ||
                        deterministicResult.unresolvedTokens.isNotEmpty() ||
                        deterministicResult.rejectedConstraints.isNotEmpty()
                    val cliExcludedTasks = rootProject.gradle.startParameter.excludedTaskNames.toSet()
                    val requestedNames = rootProject.gradle.startParameter.taskNames.toSet()
                    rootProject.gradle.taskGraph.whenReady {
                        val snapshot = collectOrderableGraphSnapshot(
                            graph = this,
                            cliExcludedTasks = cliExcludedTasks,
                            cleanPlanRef = null,
                            requestedNames = requestedNames,
                            explicitOverridePaths = deterministicResult.explicitOverridePaths,
                            cleanPlanTasksRef = if (cleanStaleOutputsToken != null) cleanPlanTasksRef else null
                        )
                        plannedTaskPathsRef.set(snapshot.orderablePaths)
                        plannedPredsJsonRef.set(snapshot.predecessorsJson)
                        expectedOrderableTargetPathsRef.set(snapshot.expectedOrderableTargetPaths)
                        expectedOrderableTargetsPopulatedRef.set(true)
                        serviceProvider.get().registerPlannedTasks(
                            snapshot.orderablePaths,
                            snapshot.collapsedPredecessors,
                            snapshot.expectedOrderableTargetPaths,
                            expectedTargetsExplicitlyPopulated = true
                        )
                    }
                    if (attachGateActions) {
                        val validateTaskProvider = RewindOrderGateValidator.ensureValidateTask(
                            hostProject = rootProject,
                            taskOrderServiceProvider = serviceProvider,
                            cleanTaskProvider = cleanTaskProvider
                        )
                        if (requestedTaskOrder) {
                            rewindTaskOrderTask.configure {
                                dependsOn(validateTaskProvider)
                            }
                        }
                        for (proj in selectProjectsToOrder(rootProject)) {
                            proj.tasks.configureEach(
                                object : org.gradle.api.Action<Task> {
                                    override fun execute(task: Task) {
                                        if (shouldSkipTaskForOrdering(task.name) ||
                                            isTaskExcludedByCli(task.name, task.path, cliExcludedTasks) ||
                                            isRewindOwnTaskName(task.name)
                                        ) {
                                            return
                                        }
                                        val tp = task.path
                                        task.usesService(serviceProvider)
                                        task.dependsOn(validateTaskProvider)
                                        if (cleanerProvider != null) {
                                            task.usesService(cleanerProvider)
                                        }
                                        task.doFirst(RewindTaskOrderGateAction(serviceProvider, tp, cleanerProvider))
                                    }
                                }
                            )
                        }
                    }
                }
            }

            configureTaskBundleCapture(rootProject, isolatedProjects = false)
        }
    }

    private fun configureTaskBundleCapture(rootProject: Project, isolatedProjects: Boolean) {
        if (parseBooleanProperty(rootProject, "rewind.captureTaskBundles") != true) return
        val bundleService = rootProject.gradle.sharedServices.registerIfAbsent(
            "rewindTaskBundleCaptureService",
            RewindTaskBundleCaptureService::class.java
        ) {
            parameters.bundleOutputDir.set(
                rootProject.layout.buildDirectory.dir("reports/rewind/task-bundles")
            )
        }
        listenerRegistry.onTaskCompletion(bundleService)
        val projects = if (isolatedProjects) listOf(rootProject) else rootProject.allprojects.toList()
        for (proj in projects) {
            val projDirPath = proj.projectDir.absolutePath
            proj.tasks.configureEach(
                object : org.gradle.api.Action<Task> {
                    override fun execute(task: Task) {
                        if (task is Test || isRewindOwnTaskName(task.name)) return
                        val tp = task.path
                        task.usesService(bundleService)
                        task.doFirst(RewindStageTaskBundleAction(bundleService, projDirPath, tp))
                    }
                }
            )
        }
    }

    private fun registerOfflineTrapService(rootProject: Project, projects: List<Project>) {
        val forkedPaths = linkedSetOf<String>()
        for (p in projects) {
            p.tasks.withType(Test::class.java).forEach { forkedPaths.add(it.path) }
            p.tasks.withType(JavaExec::class.java).forEach { forkedPaths.add(it.path) }
        }
        val trapProvider = rootProject.gradle.sharedServices.registerIfAbsent(
            "rewindOfflineTrapService",
            RewindOfflineTrapService::class.java
        ) {
            parameters.forkedTaskPaths.set(forkedPaths)
        }
        listenerRegistry.onTaskCompletion(trapProvider)
    }

    private data class DeterministicOrderResult(
        val plannedOrder: List<String>,
        val orderComputed: Boolean,
        val unresolvedTokens: List<String>,
        val syntheticMustRunAfter: Map<String, Set<String>>,
        val rejectedConstraints: List<String> = emptyList(),
        val explicitOverridePaths: Set<String> = emptySet()
    )

    private fun applyDeterministicTaskOrder(
        rootProject: Project,
        seed: Long,
        preserveCache: Boolean,
        swapTaskPair: Pair<String, String>? = null,
        forceTaskOrder: List<String> = emptyList(),
        rawSwapPair: String? = null
    ): DeterministicOrderResult {
        val cliExcludedTasks = rootProject.gradle.startParameter.excludedTaskNames.toSet()
        val projectsToOrder = selectProjectsToOrder(rootProject)
        // Only the tasks this invocation will schedule: the closure of the requested tasks over
        // taskDependencies + finalizedBy, sorted by path. Never pull unscheduled forceTaskOrder or
        // swapTaskPair endpoints into the closure, so missing/unscheduled endpoints are caught instead
        // of masked (M-GBN-02), and unrelated publish repositories stay unrealized (F-BUILD-05).
        // Intermediate skipped tasks (e.g. javadoc) stay in the set so transitive edges are preserved.
        val allTasks = RewindRequestedTaskClosure.compute(
            rootProject,
            projectsToOrder,
            emptyList()
        ) { t ->
            t.name == RewindStaleOutputCleaner.CLEAN_TASK_NAME ||
                t.name == RewindOrderGateValidator.VALIDATE_TASK_NAME ||
                isTaskExcludedByCli(t.name, t.path, cliExcludedTasks)
        }

        val orderablePaths = allTasks
            .filter { t ->
                !shouldSkipTaskForOrdering(t.name) &&
                    !isTaskExcludedByCli(t.name, t.path, cliExcludedTasks) &&
                    !isRewindOwnTaskName(t.name)
            }
            .mapTo(LinkedHashSet()) { it.path }
        val resolution = RewindTaskOrderService.resolveConfiguredOrder(
            orderedTokens = forceTaskOrder,
            swapPair = swapTaskPair,
            plannedTasks = orderablePaths,
            fromControlFile = false,
            rawSwapPair = rawSwapPair
        )
        if (resolution.unresolvedTokens.isNotEmpty()) {
            return DeterministicOrderResult(
                plannedOrder = emptyList(),
                orderComputed = false,
                unresolvedTokens = resolution.unresolvedTokens,
                syntheticMustRunAfter = emptyMap()
            )
        }
        val forcedPaths = if (forceTaskOrder.isNotEmpty()) resolution.resolvedOrder.distinct() else emptyList()
        val resolvedSwapPair = if (forceTaskOrder.isEmpty() && swapTaskPair != null && resolution.resolvedOrder.size == 2) {
            resolution.resolvedOrder[0] to resolution.resolvedOrder[1]
        } else {
            null
        }
        val explicitOverridePaths = linkedSetOf<String>().apply {
            addAll(forcedPaths)
            if (resolvedSwapPair != null) {
                add(resolvedSwapPair.first)
                add(resolvedSwapPair.second)
            }
        }
        if (allTasks.size <= 1) {
            return DeterministicOrderResult(
                plannedOrder = orderablePaths.toList(),
                orderComputed = true,
                unresolvedTokens = emptyList(),
                syntheticMustRunAfter = emptyMap(),
                explicitOverridePaths = explicitOverridePaths
            )
        }

        val byPath = allTasks.associateBy { it.path }

        // Build full task DAG (dependsOn + mustRunAfter + finalizedBy) for cycle-free topological shuffle.
        val predecessors = HashMap<String, MutableSet<String>>(allTasks.size)
        for (t in allTasks) {
            predecessors[t.path] = linkedSetOf()
        }
        val finalizedByByTask = LinkedHashMap<String, List<String>>()
        for (t in allTasks) {
            predecessors.getValue(t.path).addAll(RewindTaskOrderService.collectTaskPredecessorPaths(t, byPath))
            val finals = runCatching { t.finalizedBy.getDependencies(t) }.getOrDefault(emptySet())
            val finalPaths = finals.mapNotNull { f ->
                if (f.path != t.path && f.path in byPath) f.path else null
            }
            if (finalPaths.isNotEmpty()) {
                finalizedByByTask[t.path] = finalPaths
            }
        }
        RewindTaskOrderService.addFinalizedByPredecessors(predecessors, finalizedByByTask)

        // Assign each task the same FNV-1a + SplitMix64 priority used by RewindIsolatedOrderGateService
        // so identical seeds produce the exact same priority order across both ordering implementations.
        val priorities = HashMap<String, Long>(allTasks.size)
        for (t in allTasks) {
            priorities[t.path] = RewindIsolatedOrderGateService.computeSeededPriority(seed, t.path)
        }

        val inDegree = HashMap<String, Int>(allTasks.size)
        val dependents = HashMap<String, MutableList<String>>(allTasks.size)
        for (t in allTasks) {
            dependents[t.path] = mutableListOf()
        }
        for ((node, preds) in predecessors) {
            inDegree[node] = preds.size
            for (p in preds) {
                dependents.getValue(p).add(node)
            }
        }

        val ready = java.util.PriorityQueue<Task>(Comparator { a, b ->
            val cmp = java.lang.Long.compareUnsigned(priorities.getValue(a.path), priorities.getValue(b.path))
            if (cmp != 0) cmp else a.path.compareTo(b.path)
        })
        for (t in allTasks) {
            if (inDegree.getValue(t.path) == 0) {
                ready.add(t)
            }
        }

        val topoOrder = ArrayList<Task>(allTasks.size)
        while (ready.isNotEmpty()) {
            val cur = ready.poll()
            topoOrder.add(cur)
            for (dep in dependents.getValue(cur.path)) {
                val nextDeg = inDegree.getValue(dep) - 1
                inDegree[dep] = nextDeg
                if (nextDeg == 0) {
                    ready.add(byPath.getValue(dep))
                }
            }
        }

        val requestedNames = rootProject.gradle.startParameter.taskNames.toSet()
        val targetTasks = topoOrder.filter { t ->
            isDeterministicOrderTargetTask(
                task = t,
                requestedNames = requestedNames,
                explicitOverridePaths = explicitOverridePaths,
                cliExcludedTasks = cliExcludedTasks
            )
        }

        // Retain the complete topological order across all target tasks (even >200 tasks);
        // synthesizeSafeMustRunAfterPairs switches to O(N) adjacent mustRunAfter edges above 200 tasks.
        val rawToOrder = targetTasks.filterNot { t -> isTaskExcludedByCli(t.name, t.path, cliExcludedTasks) }

        var orderedPaths = rawToOrder.map { it.path }
        val rejectedConstraints = ArrayList<String>()
        if (forcedPaths.isNotEmpty()) {
            val reordered = RewindTaskOrderService.reorderWithForceTaskOrderDetailed(
                orderedPaths,
                forcedPaths,
                predecessors
            )
            orderedPaths = reordered.orderedPaths
            reordered.rejectedConstraints.forEach { rejectedConstraints.add(it.format()) }
        }
        if (resolvedSwapPair != null) {
            val reordered = RewindTaskOrderService.reorderWithSwapTaskPairDetailed(
                orderedPaths,
                resolvedSwapPair.first,
                resolvedSwapPair.second,
                predecessors
            )
            orderedPaths = reordered.orderedPaths
            reordered.rejectedConstraints.forEach { rejectedConstraints.add(it.format()) }
        }
        val toOrder = orderedPaths.mapNotNull { byPath[it] }
        val finalOrderedPaths = toOrder.map { it.path }

        val syntheticEdges = LinkedHashMap<String, MutableSet<String>>()
        RewindTaskOrderService.synthesizeSafeMustRunAfterPairs(
            orderedPaths = finalOrderedPaths,
            basePredecessors = predecessors
        ) { prevPath, nextPath ->
            val prev = byPath[prevPath]
            val next = byPath[nextPath]
            if (prev != null && next != null) {
                next.mustRunAfter(prev)
                syntheticEdges.getOrPut(nextPath) { linkedSetOf() }.add(prevPath)
            }
        }

        // Disable up-to-date and caching on verification/requested/overridden tasks so task order is always exercised
        if (!preserveCache) {
            val noCacheTasks = targetTasks.filter { t ->
                t.path in explicitOverridePaths ||
                    t is Test || t.name == "check" || t.name.startsWith("verify") ||
                    t.path in requestedNames || t.name in requestedNames
            }
            for (t in noCacheTasks) {
                t.outputs.upToDateWhen { false }
                t.outputs.cacheIf { false }
            }
        }

        return DeterministicOrderResult(
            plannedOrder = finalOrderedPaths,
            orderComputed = true,
            unresolvedTokens = emptyList(),
            syntheticMustRunAfter = syntheticEdges.mapValues { it.value.toSet() },
            rejectedConstraints = rejectedConstraints,
            explicitOverridePaths = explicitOverridePaths
        )
    }

    internal companion object {
        internal fun localOrGradleProperty(project: Project, name: String): String? {
            val extra = project.extensions.extraProperties
            if (extra.has(name)) {
                return extra.get(name)?.toString()
            }
            return project.providers.gradleProperty(name).orNull
                ?: project.providers.systemProperty(name).orNull
                ?: project.gradle.startParameter.systemPropertiesArgs[name]
        }

        internal fun normalizeRequestedTestTaskName(project: Project, raw: String?): String? {
            val trimmed = raw?.trim()?.takeIf { it.isNotEmpty() } ?: return null
            if (!trimmed.contains(':')) {
                return trimmed
            }
            val leaf = trimmed.substringAfterLast(':').trim()
            if (leaf.isEmpty()) return null
            val rawProjectPath = trimmed.substringBeforeLast(':')
            val targetProjectPath = when {
                rawProjectPath.isEmpty() -> ":"
                rawProjectPath.startsWith(":") -> rawProjectPath
                else -> ":$rawProjectPath"
            }
            return if (targetProjectPath == project.path) leaf else null
        }

        private fun taskExists(project: Project, taskName: String): Boolean =
            taskName in project.tasks.names || project.tasks.findByName(taskName) != null

        internal fun deriveClassesTaskName(
            project: Project,
            javaExt: JavaPluginExtension?,
            taskName: String
        ): String? {
            val sourceSetClassesTask = javaExt?.sourceSets?.findByName(taskName)?.classesTaskName
            if (sourceSetClassesTask != null && taskExists(project, sourceSetClassesTask)) {
                return sourceSetClassesTask
            }
            val conventionalClassesTask = "${taskName}Classes"
            if (taskExists(project, conventionalClassesTask)) {
                return conventionalClassesTask
            }
            return null
        }

        private val NON_FORWARDABLE_USER_PROPERTY_PREFIXES = listOf(
            "rewind.",
            "org.gradle.",
            "java.",
            "jdk.",
            "sun.",
            "os.",
            "user.",
            "file.",
            "line.",
            "path.",
            "awt.",
            "apple.",
            "com.sun.",
            "gradle.",
            "kotlin.",
            "android.",
            "signing.",
            "maven.",
            "sonatype.",
            "publish.",
            "javax.",
            "http.",
            "https.",
            "systemProp."
        )

        private val SENSITIVE_USER_PROPERTY_SUBSTRINGS = listOf(
            "password",
            "secret",
            "token",
            "key",
            "auth"
        )

        internal fun isForwardableUserProperty(key: String): Boolean {
            if (key.isBlank()) return false
            if (NON_FORWARDABLE_USER_PROPERTY_PREFIXES.any { key.startsWith(it) }) return false
            val lower = key.lowercase(Locale.ROOT)
            return SENSITIVE_USER_PROPERTY_SUBSTRINGS.none { lower.contains(it) }
        }

        /** Keys never copied onto a nested Gradle command line (password/secret/token/key/auth). */
        internal fun isSensitiveUserPropertyKey(key: String): Boolean {
            val lower = key.lowercase(Locale.ROOT)
            return SENSITIVE_USER_PROPERTY_SUBSTRINGS.any { lower.contains(it) }
        }

        internal fun collectForwardableUserProperties(project: Project): List<Pair<String, String>> {
            val sp = project.gradle.startParameter
            val collected = ArrayList<Pair<String, String>>(
                sp.systemPropertiesArgs.size + sp.projectProperties.size
            )
            for ((key, value) in sp.systemPropertiesArgs) {
                if (isForwardableUserProperty(key)) {
                    collected.add(key to value)
                }
            }
            for ((key, value) in sp.projectProperties) {
                if (isForwardableUserProperty(key)) {
                    collected.add(key to value)
                }
            }
            return collected
        }

        internal fun mergeForwardedUserProperties(
            forwardedProperties: List<Pair<String, String>>,
            baseArgs: List<String>
        ): List<String> {
            val out = LinkedHashSet<String>(baseArgs)
            for ((key, value) in forwardedProperties) {
                if (!isForwardableUserProperty(key)) continue
                val prefix = "-D$key="
                val bare = "-D$key"
                if (out.none { it.startsWith(prefix) || it == bare }) {
                    out.add("$prefix$value")
                }
            }
            return out.toList()
        }

        internal fun mergeForwardedUserProperties(
            project: Project,
            baseArgs: List<String>
        ): List<String> = mergeForwardedUserProperties(collectForwardableUserProperties(project), baseArgs)

        internal fun resolveEffectiveSettings(project: Project, ext: RewindExtension): RewindEffectiveSettings {
            val propTier = localOrGradleProperty(project, "rewind.tier")?.trim()?.takeIf { it.isNotEmpty() }
            val cliPreset = propTier?.let { RewindTierPreset.fromName(it) }

            val propGranularity = localOrGradleProperty(project, "rewind.granularity")?.trim()?.takeIf { it.isNotEmpty() }
            val propRecordEvents = localOrGradleProperty(project, "rewind.recordEvents")?.trim()?.takeIf { it.isNotEmpty() }
            val propReuseForks = parseBooleanProperty(project, "rewind.reuseForks")
            val propPreserveCache = parseBooleanProperty(project, "rewind.preserveCache")
            val propAutoSeed = parseBooleanProperty(project, "rewind.autoSeed")

            val granularity = validateGranularity(propGranularity ?: cliPreset?.granularity ?: ext.granularity.get())
            val recordEvents = validateRecordEvents(propRecordEvents ?: cliPreset?.recordEvents ?: ext.recordEvents.get())
            val reuseForks = propReuseForks ?: cliPreset?.reuseForks ?: ext.reuseForks.get()
            val preserveCache = propPreserveCache ?: cliPreset?.preserveCache ?: ext.preserveCache.get()
            val autoSeed = propAutoSeed ?: cliPreset?.autoSeed ?: ext.autoSeed.get()

            return RewindEffectiveSettings(
                granularity = granularity,
                recordEvents = recordEvents,
                reuseForks = reuseForks,
                preserveCache = preserveCache,
                autoSeed = autoSeed
            )
        }

        private fun parseBooleanProperty(project: Project, propName: String): Boolean? {
            val raw = localOrGradleProperty(project, propName)?.trim()?.takeIf { it.isNotEmpty() } ?: return null
            return when (raw.lowercase()) {
                "true" -> true
                "false" -> false
                else -> throw org.gradle.api.GradleException(
                    "Invalid boolean value '$raw' for $propName (expected 'true' or 'false')."
                )
            }
        }

        internal fun validateGranularity(raw: String): String {
            val normalized = raw.trim().lowercase()
            if (normalized != "full" && normalized != "sync") {
                throw org.gradle.api.GradleException(
                    "Invalid rewind.granularity '$raw' (expected 'full' or 'sync')."
                )
            }
            return normalized
        }

        internal fun validateRecordEvents(raw: String): String {
            return when (raw.trim().lowercase()) {
                "always" -> "always"
                "onfailure", "on_failure" -> "onFailure"
                "never" -> "never"
                else -> throw org.gradle.api.GradleException(
                    "Invalid rewind.recordEvents '$raw' (expected 'always', 'onFailure', or 'never')."
                )
            }
        }

        internal fun collectForwardedTestJvmArgs(allJvmArgs: List<String>): List<String> {
            val out = LinkedHashSet<String>()
            var i = 0
            while (i < allJvmArgs.size) {
                val arg = allJvmArgs[i]
                when {
                    arg.startsWith("-javaagent:") ||
                        arg.startsWith("-Xmx") ||
                        arg.startsWith("-Xms") -> {
                        // Excluded duplicates / agent / heap
                    }
                    arg == "-ea" || arg == "-enableassertions" -> {
                        out.add(arg)
                    }
                    arg.startsWith("--add-opens=") || arg.startsWith("--add-exports=") -> {
                        out.add(arg)
                    }
                    (arg == "--add-opens" || arg == "--add-exports") && i + 1 < allJvmArgs.size -> {
                        out.add("$arg=${allJvmArgs[i + 1]}")
                        i++
                    }
                    arg.startsWith("-D") && arg.length > 2 -> {
                        if (!arg.startsWith("-Drewind.") && !arg.startsWith("-Dorg.gradle.")) {
                            out.add(arg)
                        }
                    }
                }
                i++
            }
            return out.toList()
        }
        internal fun isIsolatedProjectsEnabled(project: Project): Boolean {
            val prop = System.getProperty("org.gradle.unsafe.isolated-projects")
                ?: System.getProperty("org.gradle.isolated-projects")
                ?: localOrGradleProperty(project, "org.gradle.unsafe.isolated-projects")
                ?: localOrGradleProperty(project, "org.gradle.isolated-projects")
            return prop.equals("true", ignoreCase = true)
        }

        internal fun isIsolatedOrderGateEnabled(project: Project): Boolean =
            isIsolatedProjectsEnabled(project) || parseBooleanProperty(project, "rewind.isolatedOrderGate") == true

        private val SKIPPED_TASK_PREFIXES = listOf(
            "publish", "sign", "spotless", "dokka", "javadoc",
            "compileKotlinJs", "compileTestKotlinJs",
            "compileKotlinWasm", "compileTestKotlinWasm",
            "compileKotlinNative", "compileTestKotlinNative",
            "compileKotlinIos", "compileTestKotlinIos",
            "compileKotlinMacos", "compileTestKotlinMacos",
            "compileKotlinTvos", "compileTestKotlinTvos",
            "compileKotlinWatchos", "compileTestKotlinWatchos",
            "compileKotlinMingw", "compileTestKotlinMingw",
            "compileKotlinLinux", "compileTestKotlinLinux",
            "kotlinNodeJs", "kotlinYarn", "kotlinWasm", "kotlinNative", "kotlinNpm",
            "kotlinStoreYarnLock", "kotlinUpgradeYarnLock", "kotlinRestoreYarnLock",
            "js", "wasm", "ios", "macos", "tvos", "watchos",
            "linux", "mingw", "native", "link", "cinterop",
            "embedAndSign", "pod"
        )

        private val REWIND_OWN_TASK_NAMES = setOf(
            "rewindCheck",
            "rewindReplay",
            "rewindFork",
            "rewindTaskOrder",
            "rewindCheckBuild",
            "rewindAuditBuild",
            "rewindDiffArtifacts",
            "rewindExplainCache",
            "rewindAuditCodegen",
            "rewindStateMatrix",
            "rewindCheckIncrementalCleanup",
            "rewindAuditWarmLeaks",
            RewindStaleOutputCleaner.CLEAN_TASK_NAME,
            RewindOrderGateValidator.VALIDATE_TASK_NAME
        )

        private val EXCLUDED_ORDER_TASK_NAMES = setOf(
            "clean", "help", "tasks", "projects", "properties", "dependencies", "dependencyInsight",
            "components", "dependentComponents", "model", "outgoingVariants", "resolvableConfigurations",
            "buildEnvironment", "init", "wrapper", "prepareKotlinBuildScriptModel", "kotlinDslAccessorsReport",
            "rewindTaskOrder", "rewindCheckBuild", "rewindAuditBuild", "rewindDiffArtifacts",
            "rewindExplainCache", "rewindAuditCodegen",
            "rewindStateMatrix", "rewindCheckIncrementalCleanup", "rewindAuditWarmLeaks",
            "rewindCheck", "rewindReplay", "rewindFork",
            RewindStaleOutputCleaner.CLEAN_TASK_NAME,
            RewindOrderGateValidator.VALIDATE_TASK_NAME
        )
        private val EXCLUDED_ORDER_TASK_GROUPS = setOf("help", "build setup", "IDE")
        private val INTERNAL_BUILD_ORDER_TASK_NAMES = setOf(
            "compileJava", "compileKotlin", "processResources", "classes",
            "compileTestJava", "compileTestKotlin", "processTestResources", "testClasses",
            "compileTestFixturesJava", "compileTestFixturesKotlin", "processTestFixturesResources", "testFixturesClasses",
            "jar", "javadoc", "assemble", "build", "checkKotlinGradlePluginConfigurationErrors"
        )

        internal fun isDeterministicOrderTargetTask(
            task: Task,
            requestedNames: Set<String>,
            explicitOverridePaths: Set<String>,
            cliExcludedTasks: Set<String>
        ): Boolean {
            if (shouldSkipTaskForOrdering(task.name) ||
                isTaskExcludedByCli(task.name, task.path, cliExcludedTasks) ||
                isRewindOwnTaskName(task.name)
            ) {
                return false
            }
            if (task.path !in explicitOverridePaths &&
                (task.name in EXCLUDED_ORDER_TASK_NAMES || task.group in EXCLUDED_ORDER_TASK_GROUPS)
            ) {
                return false
            }
            return task.path in explicitOverridePaths ||
                task is Test ||
                task.name == "check" ||
                task.name.startsWith("verify") ||
                task.path in requestedNames ||
                task.name in requestedNames ||
                task.name !in INTERNAL_BUILD_ORDER_TASK_NAMES
        }

        internal fun isRewindOwnTaskName(name: String): Boolean = name in REWIND_OWN_TASK_NAMES

        internal fun shouldSkipTaskForOrdering(name: String): Boolean {
            return SKIPPED_TASK_PREFIXES.any { name.startsWith(it) }
        }

        internal fun isTaskExcludedByCli(
            taskName: String,
            taskPath: String,
            excludedTaskNames: Collection<String>
        ): Boolean {
            if (excludedTaskNames.isEmpty()) return false
            val trimmedPath = taskPath.removePrefix(":")
            return taskName in excludedTaskNames ||
                taskPath in excludedTaskNames ||
                trimmedPath in excludedTaskNames
        }

        internal fun selectProjectsToOrder(rootProject: Project): List<Project> {
            val allProjects = rootProject.allprojects.toList()
            val anyExecuted = allProjects.any { it.state.executed }
            return if (anyExecuted) {
                allProjects.filter { it.state.executed }
            } else {
                allProjects
            }
        }

        internal fun isNoDaemonConfigured(project: Project): Boolean {
            val sp = project.gradle.startParameter
            val prop = localOrGradleProperty(project, "org.gradle.daemon")
                ?: sp.systemPropertiesArgs["org.gradle.daemon"]
                ?: System.getProperty("org.gradle.daemon")
            if (prop != null) {
                return prop.equals("false", ignoreCase = true)
            }
            val cmd = System.getProperty("sun.java.command").orEmpty()
            return cmd.contains("--no-daemon") || (cmd.contains("GradleMain") && !cmd.contains("GradleDaemon"))
        }

        internal fun resolveConfiguredMaxWorkers(project: Project): Int? {
            val sp = project.gradle.startParameter
            val workers = sp.maxWorkerCount
            if (workers <= 0) return null
            val explicitlySet = workers != Runtime.getRuntime().availableProcessors() ||
                localOrGradleProperty(project, "org.gradle.workers.max") != null ||
                sp.systemPropertiesArgs.containsKey("org.gradle.workers.max") ||
                System.getProperty("org.gradle.workers.max") != null
            return if (explicitlySet) workers else null
        }

        internal fun isOrchestratorInvocation(rootProject: Project): Boolean {
            return rootProject.gradle.startParameter.taskNames.any { name ->
                val base = name.substringAfterLast(':')
                base == "rewindAuditBuild" ||
                    base == "rewindCheckBuild" ||
                    base == "rewindDiffArtifacts" ||
                    base == "rewindExplainCache" ||
                    base == "rewindAuditCodegen" ||
                    base == "rewindStateMatrix" ||
                    base == "rewindCheckIncrementalCleanup" ||
                    base == "rewindAuditWarmLeaks"
            }
        }

        private val cleanStaleOutputsTokenByGradle = Collections.synchronizedMap(WeakHashMap<Gradle, String>())
        private val cleanPlanRefByGradle = Collections.synchronizedMap(WeakHashMap<Gradle, AtomicReference<String>>())
        private val cleanPlanTasksRefByGradle = Collections.synchronizedMap(
            WeakHashMap<Gradle, AtomicReference<WeakReference<List<Task>>?>>()
        )
        private val cleanSkippedLoggedByGradle = Collections.synchronizedSet(Collections.newSetFromMap(WeakHashMap<Gradle, Boolean>()))
        private val attachedCleanerProjectsByGradle = Collections.synchronizedMap(WeakHashMap<Gradle, MutableSet<String>>())
        private val attachedIsolatedGateProjectsByGradle = Collections.synchronizedMap(WeakHashMap<Gradle, MutableSet<String>>())
        private val syntheticMustRunAfterByGradle = Collections.synchronizedMap(WeakHashMap<Gradle, Map<String, Set<String>>>())

        internal fun cleanStaleOutputsTokenFor(gradle: Gradle): String =
            cleanStaleOutputsTokenByGradle.computeIfAbsent(gradle) { UUID.randomUUID().toString() }

        internal fun cleanPlanRefFor(gradle: Gradle): AtomicReference<String> =
            cleanPlanRefByGradle.computeIfAbsent(gradle) { AtomicReference("") }

        internal fun cleanPlanTasksRefFor(gradle: Gradle): AtomicReference<WeakReference<List<Task>>?> =
            cleanPlanTasksRefByGradle.computeIfAbsent(gradle) { AtomicReference(null) }

        internal fun shouldLogCleanSkipped(gradle: Gradle): Boolean =
            cleanSkippedLoggedByGradle.add(gradle)

        internal fun attachCleanerOnce(
            project: Project,
            cleanerProvider: Provider<RewindStaleOutputCleanerService>,
            cleanTaskProvider: Provider<out Task>? = null
        ) {
            val seen = attachedCleanerProjectsByGradle.computeIfAbsent(project.gradle) {
                Collections.synchronizedSet(HashSet())
            }
            if (seen.add(project.path)) {
                RewindStaleOutputCleaner.attachToProject(project, cleanerProvider, cleanTaskProvider)
            }
        }

        internal fun attachIsolatedOrderGateOnce(
            project: Project,
            gateProvider: Provider<RewindIsolatedOrderGateService>,
            cleanerProvider: Provider<RewindStaleOutputCleanerService>?,
            cliExcludedTasks: Set<String>,
            validateTaskProvider: Provider<out Task>? = null
        ) {
            val seen = attachedIsolatedGateProjectsByGradle.computeIfAbsent(project.gradle) {
                Collections.synchronizedSet(HashSet())
            }
            if (seen.add(project.path)) {
                RewindIsolatedOrderGateService.configureProjectIsolated(
                    project = project,
                    serviceProvider = gateProvider,
                    cleanerServiceProvider = cleanerProvider,
                    validateTaskProvider = validateTaskProvider
                ) { task ->
                    !shouldSkipTaskForOrdering(task.name) &&
                        !isTaskExcludedByCli(task.name, task.path, cliExcludedTasks) &&
                        !isRewindOwnTaskName(task.name)
                }
            }
        }

        internal fun recordSyntheticMustRunAfter(gradle: Gradle, edges: Map<String, Set<String>>) {
            syntheticMustRunAfterByGradle[gradle] = edges
        }

        internal fun syntheticMustRunAfterFor(gradle: Gradle): Map<String, Set<String>> =
            syntheticMustRunAfterByGradle[gradle].orEmpty()

        internal fun isConfigurationCacheRequested(project: Project): Boolean {
            // 1. Supported BuildFeatures API (reflectively accessed for Gradle <8.5 compatibility):
            //    `configurationCache.requested` preserves CLI `--configuration-cache` / `--no-configuration-cache`
            //    precedence over gradle.properties, and `active == true` detects implicit CC activation (e.g. IP).
            val buildFeaturesReq = runCatching {
                val buildFeaturesClass = Class.forName("org.gradle.api.configuration.BuildFeatures")
                val projectInternal = project as? org.gradle.api.internal.project.ProjectInternal
                val bf = projectInternal?.services?.find(buildFeaturesClass)
                if (bf != null) {
                    val ccFeature = bf.javaClass.getMethod("getConfigurationCache").invoke(bf)
                    val requestedProvider = ccFeature.javaClass.getMethod("getRequested").invoke(ccFeature) as? Provider<*>
                    val requested = requestedProvider?.orNull as? Boolean
                    if (requested != null) {
                        requested
                    } else {
                        val activeProvider = ccFeature.javaClass.getMethod("getActive").invoke(ccFeature) as? Provider<*>
                        if (activeProvider?.orNull as? Boolean == true) true else null
                    }
                } else {
                    null
                }
            }.getOrNull()
            if (buildFeaturesReq != null) {
                return buildFeaturesReq
            }

            // 2. StartParameterInternal Option.Value<Boolean> when explicitly set on CLI / startParameter
            val sp = project.gradle.startParameter
            val explicitOption = runCatching {
                val m = sp.javaClass.methods.firstOrNull { it.name == "getConfigurationCache" && it.parameterCount == 0 }
                val opt = m?.invoke(sp)
                if (opt != null) {
                    val isExplicit = opt.javaClass.methods.firstOrNull { it.name == "isExplicit" && it.parameterCount == 0 }
                        ?.invoke(opt) as? Boolean
                    val value = opt.javaClass.methods.firstOrNull { it.name == "get" && it.parameterCount == 0 }
                        ?.invoke(opt) as? Boolean
                    if (isExplicit == true && value != null) value else null
                } else {
                    null
                }
            }.getOrNull()
            if (explicitOption != null) {
                return explicitOption
            }

            val req = runCatching {
                val m = sp.javaClass.methods.firstOrNull { it.name == "isConfigurationCacheRequested" && it.parameterCount == 0 }
                m?.invoke(sp) as? Boolean
            }.getOrNull()
            if (req == true) {
                return true
            }

            // 3. Raw property fallback for ProjectBuilder / older Gradle
            val prop = System.getProperty("org.gradle.configuration-cache")
                ?: localOrGradleProperty(project, "org.gradle.configuration-cache")
                ?: sp.systemPropertiesArgs["org.gradle.configuration-cache"]
            if (prop != null) {
                return prop.equals("true", ignoreCase = true)
            }
            val ccOpt = runCatching {
                val m = sp.javaClass.methods.firstOrNull { it.name == "getConfigurationCache" && it.parameterCount == 0 }
                val opt = m?.invoke(sp)
                val gm = opt?.javaClass?.methods?.firstOrNull { it.name == "get" && it.parameterCount == 0 }
                gm?.invoke(opt) as? Boolean
            }.getOrNull()
            return ccOpt == true
        }

        internal fun isRewindEnabled(project: Project): Boolean {
            val prop = localOrGradleProperty(project, "rewind.enabled")
            if (prop != null) {
                return prop.toBoolean()
            }
            val env = project.providers.environmentVariable("REWIND_ENABLED").orNull ?: System.getenv("REWIND_ENABLED")
            return env.equals("true", ignoreCase = true) || env == "1"
        }

        internal fun resolveAgentJar(project: Project, ext: RewindExtension? = null): File {
            val explicitCandidates = ArrayList<String>()
            if (ext != null && ext.agentJar.isPresent) {
                explicitCandidates.add(ext.agentJar.get().asFile.absolutePath)
            }
            (localOrGradleProperty(project, "rewind.agentJar")
                ?: project.providers.systemProperty("rewind.agentJar").orNull)?.let {
                explicitCandidates.add(it)
            }
            (project.providers.environmentVariable("REWIND_AGENT_JAR").orNull
                ?: System.getenv("REWIND_AGENT_JAR"))?.let {
                explicitCandidates.add(it)
            }
            val rootDir = safeRootProjectDirectory(project).asFile
            val path = project.providers.of(RewindJarLocationValueSource::class.java) {
                parameters.rootDirPath.set(rootDir.absolutePath)
                parameters.explicitPaths.set(explicitCandidates)
                parameters.relativeCandidates.set(
                    listOf(
                        "java/rewind-agent/build/libs/rewind-agent-all.jar",
                        "../../java/rewind-agent/build/libs/rewind-agent-all.jar",
                        "../rewind-agent/build/libs/rewind-agent-all.jar"
                    )
                )
                parameters.resourcePath.set("/rewind-agent-all.jar")
                parameters.fileName.set("rewind-agent-all.jar")
            }.orNull
            if (!path.isNullOrBlank()) {
                return File(path)
            }
            throw org.gradle.api.GradleException(
                "Unable to locate rewind-agent-all.jar. Set rewind.agentJar, -Prewind.agentJar, or REWIND_AGENT_JAR."
            )
        }

        internal fun resolveJunitJar(project: Project): File {
            val rootDir = safeRootProjectDirectory(project).asFile
            val path = project.providers.of(RewindJarLocationValueSource::class.java) {
                parameters.rootDirPath.set(rootDir.absolutePath)
                parameters.explicitPaths.set(emptyList())
                parameters.relativeCandidates.set(
                    listOf(
                        "java/rewind-agent/build/libs/rewind-junit.jar",
                        "../../java/rewind-agent/build/libs/rewind-junit.jar",
                        "../rewind-agent/build/libs/rewind-junit.jar"
                    )
                )
                parameters.resourcePath.set("/rewind-junit.jar")
                parameters.fileName.set("rewind-junit.jar")
            }.orNull
            if (!path.isNullOrBlank()) {
                return File(path)
            }
            throw org.gradle.api.GradleException("Unable to locate rewind-junit.jar.")
        }

        /**
         * Materializes a bundled jar resource outside `build/` (preferring `<rootDir>/.gradle/rewind/`,
         * falling back to a content-addressed temp dir) so `./gradlew clean ...` never removes it
         * mid-build and an existing file is only reused when its SHA-256 matches the bundled resource.
         */
        internal fun resolveBundledJar(rootDir: File, resourcePath: String, fileName: String): File? {
            val expectedDigest = RewindPlugin::class.java.getResourceAsStream(resourcePath)?.use(::sha256Hex)
                ?: return null
            val primary = File(rootDir, ".gradle/rewind/$fileName")
            val primaryFile = runCatching {
                extractBundledResourceIfDigestMismatch(resourcePath, expectedDigest, primary)
                primary.takeIf { it.isFile && it.length() > 0L }
            }.getOrNull()
            if (primaryFile != null) return primaryFile

            val fallback = File(
                File(System.getProperty("java.io.tmpdir"), "rewind-jars/$expectedDigest"),
                fileName
            )
            return runCatching {
                extractBundledResourceIfDigestMismatch(resourcePath, expectedDigest, fallback)
                fallback.takeIf { it.isFile && it.length() > 0L }
            }.getOrNull()
        }

        internal fun resolveControlFile(project: Project, rawPath: String?): File? {
            val trimmed = rawPath?.trim()?.takeIf { it.isNotEmpty() } ?: return null
            val candidate = File(trimmed)
            return if (candidate.isAbsolute) {
                candidate
            } else {
                File(safeRootProjectDirectory(project).asFile, trimmed)
            }
        }

        internal fun safeRootProjectDirectory(project: Project): Directory =
            runCatching { project.isolated.rootProject.projectDirectory }
                .getOrElse { project.rootProject.layout.projectDirectory }

        private fun disableTaskCache(task: Task) {
            task.outputs.upToDateWhen { false }
            task.outputs.cacheIf { false }
        }

        private data class OrderableGraphSnapshot(
            val orderablePaths: List<String>,
            val collapsedPredecessors: Map<String, Set<String>>,
            val predecessorsJson: String,
            val expectedOrderableTargetPaths: List<String> = emptyList()
        )

        private fun collectOrderableGraphSnapshot(
            graph: org.gradle.api.execution.TaskExecutionGraph,
            cliExcludedTasks: Set<String>,
            cleanPlanRef: AtomicReference<String>? = null,
            requestedNames: Set<String> = emptySet(),
            explicitOverridePaths: Set<String> = emptySet(),
            cleanPlanTasksRef: AtomicReference<WeakReference<List<Task>>?>? = null
        ): OrderableGraphSnapshot {
            val all = graph.allTasks
            if (cleanPlanTasksRef != null) {
                cleanPlanTasksRef.set(WeakReference(all))
            } else if (cleanPlanRef != null) {
                val nonRewindTasks = all.filter { !isRewindOwnTaskName(it.name) }
                cleanPlanRef.set(
                    RewindStaleOutputCleaner.serializeCleanPlan(
                        RewindStaleOutputCleaner.buildCleanPlan(nonRewindTasks)
                    )
                )
            }
            val byPath = all.associateBy { it.path }
            val fullPredecessors = HashMap<String, MutableSet<String>>(all.size)
            for (t in all) {
                fullPredecessors[t.path] = linkedSetOf()
            }
            val finalizedByByTask = LinkedHashMap<String, List<String>>()
            for (t in all) {
                val preds = fullPredecessors.getValue(t.path)
                val graphDeps = runCatching { graph.getDependencies(t) }.getOrDefault(emptySet())
                for (d in graphDeps) {
                    if (d.path != t.path && d.path in byPath) {
                        preds.add(d.path)
                    }
                }
                preds.addAll(RewindTaskOrderService.collectTaskPredecessorPaths(t, byPath))
                val finals = runCatching { t.finalizedBy.getDependencies(t) }.getOrDefault(emptySet())
                val finalPaths = finals.mapNotNull { f ->
                    if (f.path != t.path && f.path in byPath) f.path else null
                }
                if (finalPaths.isNotEmpty()) {
                    finalizedByByTask[t.path] = finalPaths
                }
            }
            RewindTaskOrderService.addFinalizedByPredecessors(fullPredecessors, finalizedByByTask)

            val orderablePaths = all
                .filter { t ->
                    !shouldSkipTaskForOrdering(t.name) &&
                        !isTaskExcludedByCli(t.name, t.path, cliExcludedTasks) &&
                        !isRewindOwnTaskName(t.name)
                }
                .map { it.path }
            val expectedOrderableTargetPaths = all
                .filter { t ->
                    isDeterministicOrderTargetTask(
                        task = t,
                        requestedNames = requestedNames,
                        explicitOverridePaths = explicitOverridePaths,
                        cliExcludedTasks = cliExcludedTasks
                    )
                }
                .map { it.path }
            val orderableSet = orderablePaths.toHashSet()
            val collapsedPredecessors = collapsePredecessorsOverSkipped(
                orderablePaths = orderablePaths,
                orderableSet = orderableSet,
                fullPredecessors = fullPredecessors
            )
            val predecessorsJson = RewindJson.write(collapsedPredecessors.mapValues { it.value.sorted() })
            return OrderableGraphSnapshot(
                orderablePaths = orderablePaths,
                collapsedPredecessors = collapsedPredecessors,
                predecessorsJson = predecessorsJson,
                expectedOrderableTargetPaths = expectedOrderableTargetPaths
            )
        }

        private fun attachIsolatedOrderGateGraphCollector(
            project: Project,
            gateProvider: Provider<RewindIsolatedOrderGateService>,
            plannedPathsRef: AtomicReference<List<String>>,
            plannedPredsJsonRef: AtomicReference<String>,
            cliExcludedTasks: Set<String>,
            cleanPlanRef: AtomicReference<String>? = null,
            cleanPlanTasksRef: AtomicReference<WeakReference<List<Task>>?>? = null
        ) {
            project.gradle.taskGraph.whenReady {
                val snapshot = collectOrderableGraphSnapshot(
                    graph = this,
                    cliExcludedTasks = cliExcludedTasks,
                    cleanPlanRef = cleanPlanRef,
                    cleanPlanTasksRef = cleanPlanTasksRef
                )
                plannedPathsRef.set(snapshot.orderablePaths)
                plannedPredsJsonRef.set(snapshot.predecessorsJson)
                gateProvider.get().registerPlannedTasks(snapshot.orderablePaths, snapshot.collapsedPredecessors)
            }
        }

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

        private fun collapsePredecessorsOverSkipped(
            orderablePaths: List<String>,
            orderableSet: Set<String>,
            fullPredecessors: Map<String, Set<String>>
        ): Map<String, Set<String>> {
            val out = LinkedHashMap<String, Set<String>>(orderablePaths.size)
            for (taskPath in orderablePaths) {
                val direct = LinkedHashSet<String>()
                val visited = HashSet<String>()
                val stack = ArrayDeque<String>()
                for (p in fullPredecessors[taskPath].orEmpty()) {
                    stack.addLast(p)
                }
                while (stack.isNotEmpty()) {
                    val cur = stack.removeLast()
                    if (cur == taskPath || !visited.add(cur)) continue
                    if (cur in orderableSet) {
                        direct.add(cur)
                    } else {
                        for (gp in fullPredecessors[cur].orEmpty()) {
                            stack.addLast(gp)
                        }
                    }
                }
                out[taskPath] = direct
            }
            return out
        }

        private fun sha256Hex(stream: java.io.InputStream): String {
            val digest = MessageDigest.getInstance("SHA-256")
            val buf = ByteArray(8192)
            while (true) {
                val read = stream.read(buf)
                if (read <= 0) break
                digest.update(buf, 0, read)
            }
            val bytes = digest.digest()
            val hex = CharArray(bytes.size * 2)
            for (i in bytes.indices) {
                val b = bytes[i].toInt() and 0xFF
                hex[i * 2] = TASK_PATH_HEX_DIGITS[b ushr 4]
                hex[i * 2 + 1] = TASK_PATH_HEX_DIGITS[b and 0x0F]
            }
            return String(hex)
        }

        private fun sha256Hex(file: File): String? =
            runCatching { file.inputStream().use(::sha256Hex) }.getOrNull()

        private fun extractBundledResourceIfDigestMismatch(
            resourcePath: String,
            expectedDigest: String,
            target: File
        ) {
            if (target.isFile && target.length() > 0L && sha256Hex(target) == expectedDigest) {
                return
            }
            val stream = RewindPlugin::class.java.getResourceAsStream(resourcePath) ?: return
            val parent = target.parentFile
            if (!parent.exists() && !parent.mkdirs() && !parent.isDirectory) {
                stream.close()
                throw java.io.IOException("Unable to create directory: ${parent.absolutePath}")
            }
            val tmpTarget = File(parent, "${target.name}.tmp-${ProcessHandle.current().pid()}-${Thread.currentThread().id}")
            try {
                val digest = MessageDigest.getInstance("SHA-256")
                val buf = ByteArray(8192)
                stream.use { input ->
                    tmpTarget.outputStream().use { output ->
                        while (true) {
                            val read = input.read(buf)
                            if (read <= 0) break
                            digest.update(buf, 0, read)
                            output.write(buf, 0, read)
                        }
                    }
                }
                val bytes = digest.digest()
                val hex = CharArray(bytes.size * 2)
                for (i in bytes.indices) {
                    val b = bytes[i].toInt() and 0xFF
                    hex[i * 2] = TASK_PATH_HEX_DIGITS[b ushr 4]
                    hex[i * 2 + 1] = TASK_PATH_HEX_DIGITS[b and 0x0F]
                }
                val writtenDigest = String(hex)
                if (writtenDigest != expectedDigest) {
                    throw java.io.IOException(
                        "Extracted resource $resourcePath digest mismatch: expected=$expectedDigest actual=$writtenDigest"
                    )
                }
                try {
                    Files.move(
                        tmpTarget.toPath(),
                        target.toPath(),
                        StandardCopyOption.REPLACE_EXISTING,
                        StandardCopyOption.ATOMIC_MOVE
                    )
                } catch (_: Exception) {
                    Files.move(tmpTarget.toPath(), target.toPath(), StandardCopyOption.REPLACE_EXISTING)
                }
            } finally {
                if (tmpTarget.exists()) {
                    tmpTarget.delete()
                }
            }
        }
    }

    private fun discoverDefaultCodegenTasks(rootProject: Project, isolatedProjects: Boolean): List<String> {
        val projects = if (isolatedProjects) listOf(rootProject) else rootProject.allprojects.toList()
        fun collectByNames(names: List<String>): List<String> {
            val found = mutableListOf<String>()
            for (p in projects) {
                for (name in names) {
                    if (name in p.tasks.names) {
                        val path = if (p.path == ":") ":$name" else "${p.path}:$name"
                        found.add(path)
                    }
                }
            }
            return found
        }
        val primary = collectByNames(listOf("compileJava", "compileKotlin"))
        return if (primary.isNotEmpty()) primary else collectByNames(listOf("compileTestJava", "compileTestKotlin"))
    }

    private fun configureHermeticityAuditing(
        rootProject: Project,
        ext: RewindExtension,
        isolatedProjects: Boolean
    ) {
        val buildStartEpochMs = System.currentTimeMillis()
        val registerAction: (Project) -> Unit = { _ ->
            val auditCaptureDir = localOrGradleProperty(rootProject, "rewind.auditCaptureDir")?.takeIf { it.isNotBlank() }
            val auditCacheCaptureFile = localOrGradleProperty(rootProject, "rewind.auditCacheCaptureFile")?.takeIf { it.isNotBlank() }
            val auditTraceIo = parseBooleanProperty(rootProject, "rewind.auditTraceIo") ?: false
            val auditIncludeTestReports = parseBooleanProperty(rootProject, "rewind.auditIncludeTestReports") ?: false
            val compareDir = localOrGradleProperty(rootProject, "rewind.compareDir")?.takeIf { it.isNotBlank() }
            val isOrchestratorInvocation = isOrchestratorInvocation(rootProject)

            val passiveOverlap = parseBooleanProperty(rootProject, "rewind.auditTaskOverlap") ?: ext.auditTaskOverlap.get()
            val passiveOutputs = parseBooleanProperty(rootProject, "rewind.auditOutputs") ?: ext.auditOutputs.get()
            val passiveCache = parseBooleanProperty(rootProject, "rewind.auditCache") ?: ext.auditCache.get()
            val passiveConfigLeaks = parseBooleanProperty(rootProject, "rewind.auditConfigLeaks") ?: ext.auditConfigLeaks.get()
            val passiveAuditConfigIo = parseBooleanProperty(rootProject, "rewind.auditConfigIo") ?: ext.auditConfigIo.get()
            val passiveTraceTaskIo = parseBooleanProperty(rootProject, "rewind.traceTaskIo") ?: ext.traceTaskIo.get()
            val explainCache = parseBooleanProperty(rootProject, "rewind.explainCache") ?: ext.explainCache.get()
            val failOnViolation = parseBooleanProperty(rootProject, "rewind.failOnHermeticityViolation")
                ?: ext.failOnHermeticityViolation.get()

            val passiveMode = !isOrchestratorInvocation &&
                auditCaptureDir == null &&
                auditCacheCaptureFile == null &&
                (passiveOverlap || passiveOutputs || passiveCache || passiveConfigLeaks || passiveAuditConfigIo || passiveTraceTaskIo || compareDir != null)
            val explainCacheActive = !isOrchestratorInvocation &&
                auditCaptureDir == null &&
                auditCacheCaptureFile == null &&
                explainCache

            val activeConfigWrapper = (System.getProperties() as? RewindTracingProperties)
                ?: RewindTracingProperties.activeInstance()
            val capturedConfigSysProps = if (activeConfigWrapper != null) {
                activeConfigWrapper.recordConfigReads = false
                val snap = activeConfigWrapper.snapshotConfigReads()
                if (!passiveTraceTaskIo) {
                    RewindTracingProperties.restoreIfInstalled(activeConfigWrapper)
                }
                snap
            } else {
                emptySet()
            }

            if (auditCaptureDir != null || auditCacheCaptureFile != null || passiveMode || explainCacheActive) {
                val ccRequested = isConfigurationCacheRequested(rootProject)
                val analyzeOverlaps = if (auditCaptureDir != null) {
                    parseBooleanProperty(rootProject, "rewind.auditTaskOverlap") ?: false
                } else {
                    passiveMode && (passiveOverlap || passiveTraceTaskIo)
                }
                val traceIo = if (auditCaptureDir != null) {
                    auditTraceIo
                } else {
                    passiveMode && (auditTraceIo || passiveOutputs)
                }
                val traceTaskIo = passiveMode && passiveTraceTaskIo
                val auditConfigIo = passiveMode && passiveAuditConfigIo
                val workerCount = rootProject.gradle.startParameter.maxWorkerCount
                val reportFile = rootProject.layout.buildDirectory.file("reports/rewind/hermeticity-report.json")
                val cacheFingerprintsFile = rootProject.layout.buildDirectory.file("reports/rewind/cache-fingerprints.json")
                val cachePrevFingerprintsFile = rootProject.layout.buildDirectory.file("reports/rewind/cache-fingerprints.prev.json")
                val cacheExplainFile = rootProject.layout.buildDirectory.file("reports/rewind/cache-explain.json")
                val requested = rootProject.gradle.startParameter.taskNames.toList()
                val projectsToInspect = if (isolatedProjects) listOf(rootProject) else rootProject.allprojects.toList()
                val projectDirsByPath = projectsToInspect.associate { it.path to it.projectDir.absolutePath }
                val taskIoDirsList = projectsToInspect.map {
                    it.layout.buildDirectory.dir("reports/rewind/task-io").get().asFile.absolutePath
                }.distinct()
                val collectConfigLeaks = (passiveMode || auditCaptureDir != null) && passiveConfigLeaks
                val runtimeClasspathIgnoresByProject = if (collectConfigLeaks) {
                    projectsToInspect.associate { p ->
                        p.path to RewindHermeticityAuditor.collectRuntimeClasspathIgnorePatterns(p)
                    }
                } else {
                    emptyMap()
                }
                val projectConfigLeaks = if (collectConfigLeaks) {
                    projectsToInspect.flatMap { p ->
                        RewindHermeticityAuditor.collectProjectConfigLeaks(p)
                    }
                } else {
                    emptyList()
                }
                val whenReadyConfigLeaks = java.util.Collections.synchronizedList(
                    mutableListOf<RewindHermeticityAuditor.ConfigLeakFinding>()
                )
                val rootDirFile = rootProject.projectDir
                if (collectConfigLeaks) {
                    rootProject.gradle.taskGraph.whenReady {
                        val graphLeaks = RewindHermeticityAuditor.collectGraphConfigLeaks(rootProject, projectsToInspect)
                        if (graphLeaks.isNotEmpty()) {
                            whenReadyConfigLeaks.addAll(graphLeaks)
                        }
                        if (ccRequested) {
                            val resDirs = allTasks
                                .filterIsInstance<org.gradle.language.jvm.tasks.ProcessResources>()
                                .mapNotNull { runCatching { it.destinationDir.canonicalFile.toPath().normalize() }.getOrNull() }
                                .toSet()
                            for (t in allTasks) {
                                val projPath = if (isolatedProjects) rootProject.path else t.project.path
                                val projDir = if (isolatedProjects) rootDirFile else t.project.projectDir
                                val leaks = RewindHermeticityAuditor.collectTaskConfigLeaks(
                                    task = t,
                                    projectPath = projPath,
                                    projectDir = projDir,
                                    rootDir = rootDirFile,
                                    processResourcesOutputDirs = resDirs
                                )
                                if (leaks.isNotEmpty()) {
                                    whenReadyConfigLeaks.addAll(leaks)
                                }
                            }
                        }
                    }
                }
                val configTimeLeaksProvider = rootProject.providers.provider {
                    if (!collectConfigLeaks) {
                        emptyList()
                    } else {
                        val combined = mutableListOf<RewindHermeticityAuditor.ConfigLeakFinding>()
                        combined.addAll(projectConfigLeaks)
                        synchronized(whenReadyConfigLeaks) {
                            combined.addAll(whenReadyConfigLeaks)
                        }
                        val deduped = RewindHermeticityAuditor.deduplicateConfigLeaks(combined)
                        if (deduped.isEmpty()) {
                            emptyList()
                        } else {
                            listOf(RewindJson.write(RewindHermeticityAuditor.serializeConfigLeaks(deduped)))
                        }
                    }
                }

                val directConfigIoFindings = if (auditConfigIo) {
                    val out = mutableListOf<RewindHermeticityAuditor.ConfigIoFinding>()
                    projectsToInspect.forEachIndexed { idx, p ->
                        val sysProps = if (idx == 0) capturedConfigSysProps else emptySet()
                        out.addAll(RewindHermeticityAuditor.collectDirectConfigIoLeaks(p, rootDirFile, sysProps))
                    }
                    out
                } else {
                    emptyList()
                }
                val whenReadyConfigIoFindings = java.util.Collections.synchronizedList(
                    mutableListOf<RewindHermeticityAuditor.ConfigIoFinding>()
                )
                if (auditConfigIo) {
                    rootProject.gradle.taskGraph.whenReady {
                        for (t in allTasks) {
                            val projPath = if (isolatedProjects) rootProject.path else t.project.path
                            val projDir = if (isolatedProjects) rootDirFile else t.project.projectDir
                            val findings = RewindHermeticityAuditor.collectTaskConfigIoLeaks(
                                task = t,
                                projectPath = projPath,
                                projectDir = projDir,
                                rootDir = rootDirFile
                            )
                            if (findings.isNotEmpty()) {
                                whenReadyConfigIoFindings.addAll(findings)
                            }
                        }
                    }
                }
                val configIoFindingsProvider = rootProject.providers.provider {
                    if (!auditConfigIo) {
                        emptyList()
                    } else {
                        val combined = mutableListOf<RewindHermeticityAuditor.ConfigIoFinding>()
                        combined.addAll(directConfigIoFindings)
                        synchronized(whenReadyConfigIoFindings) {
                            combined.addAll(whenReadyConfigIoFindings)
                        }
                        val deduped = RewindHermeticityAuditor.deduplicateConfigIoFindings(combined)
                        if (deduped.isEmpty()) {
                            emptyList()
                        } else {
                            listOf(RewindJson.write(RewindHermeticityAuditor.serializeConfigIoFindings(deduped)))
                        }
                    }
                }

                val serializedTaskGraphRef = java.util.concurrent.atomic.AtomicReference<String>("")
                if ((analyzeOverlaps || traceTaskIo) && !isolatedProjects) {
                    rootProject.gradle.taskGraph.whenReady {
                        serializedTaskGraphRef.set(
                            RewindHermeticityAuditor.captureSerializedTaskGraph(
                                this,
                                rootDirFile,
                                syntheticMustRunAfterFor(rootProject.gradle)
                            )
                        )
                    }
                }
                val serializedTaskGraphProvider = rootProject.providers.provider { serializedTaskGraphRef.get() }

                val serviceProvider = rootProject.gradle.sharedServices.registerIfAbsent(
                    "rewindAuditService",
                    RewindAuditService::class.java
                ) {
                    parameters.rootDir.set(rootProject.layout.projectDirectory)
                    parameters.reportFile.set(reportFile)
                    parameters.auditCaptureDir.set(auditCaptureDir)
                    parameters.auditCacheCaptureFile.set(auditCacheCaptureFile)
                    parameters.compareDir.set(compareDir)
                    parameters.analyzeOverlaps.set(analyzeOverlaps)
                    parameters.traceIo.set(traceIo)
                    parameters.traceTaskIo.set(traceTaskIo)
                    parameters.auditCache.set(passiveMode && passiveCache)
                    parameters.auditOutputs.set(passiveMode && passiveOutputs)
                    parameters.strictOutputHashing.set(
                        parseBooleanProperty(rootProject, "rewind.strictOutputHashing") ?: false
                    )
                    parameters.auditConfigLeaks.set(collectConfigLeaks)
                    parameters.auditConfigIo.set(auditConfigIo)
                    parameters.explainCache.set(explainCacheActive)
                    parameters.includeTestReports.set(auditIncludeTestReports)
                    parameters.failOnViolation.set(failOnViolation)
                    parameters.passiveMode.set(passiveMode)
                    parameters.configurationCacheRequested.set(ccRequested)
                    parameters.isolatedProjectsRequested.set(isolatedProjects)
                    parameters.serializedTaskGraphJson.set(serializedTaskGraphProvider)
                    parameters.maxWorkerCount.set(workerCount)
                    parameters.requestedTasks.set(requested)
                    parameters.configTimeLeaksJson.set(configTimeLeaksProvider)
                    parameters.configIoFindingsJson.set(configIoFindingsProvider)
                    parameters.projectDirsByPath.set(projectDirsByPath)
                    parameters.taskIoDirs.set(taskIoDirsList)
                    parameters.runtimeClasspathIgnoresByProject.set(runtimeClasspathIgnoresByProject)
                    parameters.cacheFingerprintsFile.set(cacheFingerprintsFile)
                    parameters.cachePrevFingerprintsFile.set(cachePrevFingerprintsFile)
                    parameters.cacheExplainFile.set(cacheExplainFile)
                    val configInvocationId = java.util.UUID.randomUUID().toString()
                    RewindHermeticityAuditor.registerConfigInvocationStart(configInvocationId, buildStartEpochMs)
                    parameters.configInvocationId.set(configInvocationId)
                }
                listenerRegistry.onTaskCompletion(serviceProvider)
                if (traceTaskIo) {
                    val sharedTaskIoDir = rootProject.layout.buildDirectory.dir("reports/rewind/task-io").get().asFile
                    for (p in projectsToInspect) {
                        val projectTaskIoDir = if (isolatedProjects) {
                            p.layout.buildDirectory.dir("reports/rewind/task-io").get().asFile
                        } else {
                            sharedTaskIoDir
                        }
                        p.tasks.withType(JavaExec::class.java).configureEach {
                            attachTaskIoManifestActions(this, projectTaskIoDir, serviceProvider)
                        }
                        p.tasks.withType(Test::class.java).configureEach {
                            attachTaskIoManifestActions(this, projectTaskIoDir, serviceProvider)
                        }
                    }
                }

                if (!ccRequested && auditCacheCaptureFile == null) {
                    val projectDirs = projectsToInspect.map { it.projectDir }
                    val service = serviceProvider.get()
                    service.attachToTaskGraph(
                        rootProject.gradle.taskGraph,
                        projectDirs,
                        syntheticMustRunAfterProvider = { syntheticMustRunAfterFor(rootProject.gradle) }
                    )
                    if (collectConfigLeaks || auditConfigIo) {
                        rootProject.gradle.taskGraph.whenReady {
                            if (collectConfigLeaks) {
                                synchronized(whenReadyConfigLeaks) {
                                    service.addConfigLeaks(whenReadyConfigLeaks.toList())
                                }
                            }
                            if (auditConfigIo) {
                                synchronized(whenReadyConfigIoFindings) {
                                    service.addConfigIoFindings(whenReadyConfigIoFindings.toList())
                                }
                            }
                        }
                    }
                }
            }
        }

        if (isolatedProjects) {
            rootProject.afterEvaluate { registerAction(this) }
        } else {
            rootProject.gradle.projectsEvaluated { registerAction(rootProject) }
        }
    }

    internal fun safeRootProjectDirectory(project: Project): Directory =
        Companion.safeRootProjectDirectory(project)

    private fun resolveIoTracerJar(project: Project): File {
        val rootDir = Companion.safeRootProjectDirectory(project).asFile
        val path = project.providers.of(RewindJarLocationValueSource::class.java) {
            parameters.rootDirPath.set(rootDir.absolutePath)
            parameters.explicitPaths.set(emptyList())
            parameters.relativeCandidates.set(
                listOf(
                    "java/rewind-gradle-plugin/build/libs/rewind-io-tracer.jar",
                    "java/rewind-gradle-plugin/build/resources/main/rewind-io-tracer.jar",
                    "../rewind-gradle-plugin/build/libs/rewind-io-tracer.jar",
                    "../rewind-gradle-plugin/build/resources/main/rewind-io-tracer.jar"
                )
            )
            parameters.resourcePath.set("/rewind-io-tracer.jar")
            parameters.fileName.set("rewind-io-tracer.jar")
        }.orNull
        if (!path.isNullOrBlank()) return File(path)
        throw org.gradle.api.GradleException("Unable to locate rewind-io-tracer.jar.")
    }
}

/**
 * Configuration-cache-safe ValueSource that resolves and extracts bundled agent/junit jars
 * without recording raw file-creation checks into Gradle's configuration cache input snapshot.
 */
internal abstract class RewindJarLocationValueSource :
    ValueSource<String, RewindJarLocationValueSource.Params> {

    interface Params : ValueSourceParameters {
        val rootDirPath: Property<String>
        val explicitPaths: ListProperty<String>
        val relativeCandidates: ListProperty<String>
        val resourcePath: Property<String>
        val fileName: Property<String>
    }

    override fun obtain(): String? {
        for (raw in parameters.explicitPaths.getOrElse(emptyList())) {
            if (raw.isBlank()) continue
            val f = File(raw)
            if (f.isFile) return f.absolutePath
        }
        val rootDir = File(parameters.rootDirPath.get())
        for (rel in parameters.relativeCandidates.getOrElse(emptyList())) {
            val c = File(rootDir, rel)
            if (c.isFile) return c.canonicalFile.absolutePath
        }
        val bundled = RewindPlugin.resolveBundledJar(
            rootDir = rootDir,
            resourcePath = parameters.resourcePath.get(),
            fileName = parameters.fileName.get()
        )
        return bundled?.absolutePath
    }
}


/**
 * Build-scoped per-invocation seed registry so `-Prewind.autoSeed=true` generates a fresh
 * random seed at execution time on every invocation, including Configuration Cache reuse.
 */
internal abstract class RewindAutoSeedService : BuildService<BuildServiceParameters.None> {
    private val seedByTaskPath = ConcurrentHashMap<String, String>()

    fun seedForTask(taskPath: String): String =
        seedByTaskPath.computeIfAbsent(taskPath) {
            RewindTaskSupport.nextRandom63BitSeed().toString()
        }
}

private class RewindAutoSeedJvmArgsProvider(
    @get:Internal val taskPath: String,
    @get:Internal val autoSeedService: Provider<RewindAutoSeedService>
) : CommandLineArgumentProvider {
    override fun asArguments(): Iterable<String> =
        listOf("-Drewind.seed=${autoSeedService.get().seedForTask(taskPath)}")
}

private class RewindReportAction(
    private val staticSeed: String?,
    private val taskPath: String,
    private val autoSeedService: Provider<RewindAutoSeedService>?,
    private val strategy: String,
    private val depth: String,
    private val granularity: String,
    private val autoSeed: Boolean,
    private val runsOutDir: File,
    private val htmlFile: File
) : org.gradle.api.Action<Task> {
    override fun execute(task: Task) {
        val testTask = task as Test
        val effectiveSeed = staticSeed ?: autoSeedService?.get()?.seedForTask(taskPath) ?: "0"
        val recordedTests = mutableListOf<String>()
        testTask.addTestListener(object : TestListener {
            override fun beforeSuite(suite: TestDescriptor) {}
            override fun beforeTest(testDescriptor: TestDescriptor) {}
            override fun afterTest(testDescriptor: TestDescriptor, result: TestResult) {
                val slug = "${testDescriptor.className}_${testDescriptor.name}_seed$effectiveSeed"
                val runDir = File(runsOutDir, slug)
                val eventsFile = File(runDir, "events.jsonl")
                val schedFile = File(runDir, "schedule.bin")
                recordedTests.add(
                    "<li><strong>${testDescriptor.className}#${testDescriptor.name}</strong> " +
                        "(${result.resultType}) " +
                        "<a href=\"file://${eventsFile.absolutePath}\">events.jsonl</a> " +
                        "<a href=\"file://${schedFile.absolutePath}\">schedule.bin</a></li>"
                )
                if (eventsFile.exists()) {
                    testTask.logger.lifecycle(
                        "[rewind] ${testDescriptor.className}#${testDescriptor.name} -> " +
                            "file://${eventsFile.absolutePath}"
                    )
                }
                if (autoSeed && result.resultType == TestResult.ResultType.FAILURE) {
                    val cls = testDescriptor.className
                    val method = testDescriptor.name.substringBefore('(').trim()
                    val targetFilter = if (!cls.isNullOrBlank() && method.isNotBlank()) {
                        "$cls.$method"
                    } else {
                        cls ?: testDescriptor.name
                    }
                    testTask.logger.lifecycle(
                        "[rewind] Reproduce with: ./gradlew ${testTask.path} --tests $targetFilter -Prewind.enabled=true -Prewind.seed=$effectiveSeed"
                    )
                }
            }

            override fun afterSuite(suite: TestDescriptor, result: TestResult) {
                if (suite.parent == null) {
                    testTask.removeTestListener(this)
                    htmlFile.parentFile.mkdirs()
                    val statusClass = if (result.resultType == TestResult.ResultType.SUCCESS) "pass" else "fail"
                    htmlFile.writeText(
                        """
                        <!DOCTYPE html>
                        <html><head><meta charset="UTF-8"/><title>RewindJVM Test Report</title></head>
                        <body>
                        <h1>RewindJVM Instrumented Gradle Test Report ($statusClass)</h1>
                        <p>Strategy: <code>$strategy</code>, Seed: <code>$effectiveSeed</code>, Depth: <code>$depth</code>, Granularity: <code>${granularity}</code></p>
                        <ul>${recordedTests.joinToString("\n")}</ul>
                        </body></html>
                        """.trimIndent()
                    )
                    testTask.logger.lifecycle("[rewind] Report: file://${htmlFile.absolutePath}")
                }
            }
        })
    }
}


private class PortIsolationAction : org.gradle.api.Action<Task> {
    override fun execute(task: Task) = installWorkerSetup(task as Test)
}

internal fun pidManifestFilesFor(canonical: File): List<File> {
    val parent = canonical.parentFile ?: return emptyList()
    if (!parent.isDirectory) return emptyList()
    val prefix = "${canonical.nameWithoutExtension}-pid"
    return parent.listFiles { f ->
        f.isFile &&
            f.name.startsWith(prefix) &&
            f.name.endsWith(".json") &&
            f.name.removePrefix(prefix).removeSuffix(".json").let { suffix ->
                suffix.isNotEmpty() && suffix.all { ch -> ch in '0'..'9' }
            }
    }.orEmpty().sortedBy { it.name }
}

private class RewindTaskIoInvocationJvmArgsProvider(
    @get:Internal val auditService: Provider<RewindAuditService>
) : CommandLineArgumentProvider {
    override fun asArguments(): Iterable<String> {
        val invId = auditService.orNull?.invocationId?.takeIf { it.isNotBlank() } ?: return emptyList()
        return listOf("-Drewind.taskIoInvocationId=$invId")
    }
}

internal class RewindClearTaskIoManifestsAction(
    private val manifestFile: File,
    private val auditService: Provider<RewindAuditService>? = null
) : org.gradle.api.Action<Task> {
    override fun execute(task: Task) {
        runCatching { Files.deleteIfExists(manifestFile.toPath()) }
        for (pidFile in pidManifestFilesFor(manifestFile)) {
            runCatching { Files.deleteIfExists(pidFile.toPath()) }
        }
    }
}

internal class RewindMergeTaskIoManifestsAction(
    private val manifestFile: File,
    private val taskPath: String,
    private val auditService: Provider<RewindAuditService>? = null
) : org.gradle.api.Action<Task> {
    override fun execute(task: Task) {
        val pidFiles = pidManifestFilesFor(manifestFile)
        if (pidFiles.isEmpty()) return
        val expectedInvocationId = auditService?.orNull?.invocationId?.takeIf { it.isNotBlank() }
        val readFiles = java.util.TreeSet<String>()
        val readEntries = java.util.TreeMap<String, Boolean>()
        var sawReadEntries = false
        val enumeratedDirs = java.util.TreeSet<String>()
        val readEnv = java.util.TreeSet<String>()
        val readSysProps = java.util.TreeSet<String>()
        var matchedAny = false
        for (file in pidFiles) {
            val parsed = runCatching { RewindJson.parse(file.readText()) }.getOrNull() as? Map<*, *> ?: continue
            val embeddedTaskPath = RewindJson.asString(parsed["taskPath"])
            if (embeddedTaskPath != taskPath) continue
            if (expectedInvocationId != null) {
                val pidInvocationId = RewindJson.asString(parsed["invocationId"])
                if (pidInvocationId != expectedInvocationId) continue
            }
            matchedAny = true
            readFiles.addAll(RewindJson.asStringList(parsed["readFiles"]))
            val rawEntries = parsed["readEntries"] as? List<*>
            if (rawEntries != null) {
                sawReadEntries = true
                for (item in rawEntries) {
                    val entryObj = item as? Map<*, *> ?: continue
                    val p = RewindJson.asString(entryObj["path"])?.takeIf { it.isNotBlank() } ?: continue
                    val isDir = RewindJson.asBoolean(entryObj["isDirectory"], default = false)
                    val prev = readEntries[p]
                    readEntries[p] = if (prev == null) isDir else (prev && isDir)
                }
            }
            enumeratedDirs.addAll(RewindJson.asStringList(parsed["enumeratedDirs"]))
            readEnv.addAll(RewindJson.asStringList(parsed["readEnv"]))
            readSysProps.addAll(RewindJson.asStringList(parsed["readSysProps"]))
        }
        if (!matchedAny) return
        val merged = linkedMapOf<String, Any?>(
            "taskPath" to taskPath
        )
        if (expectedInvocationId != null) {
            merged["invocationId"] = expectedInvocationId
        }
        merged["readFiles"] = readFiles.toList()
        if (sawReadEntries) {
            merged["readEntries"] = readEntries.entries.map { (p, isDir) ->
                linkedMapOf<String, Any?>(
                    "path" to p,
                    "isDirectory" to isDir
                )
            }
        }
        if (enumeratedDirs.isNotEmpty()) {
            merged["enumeratedDirs"] = enumeratedDirs.toList()
        }
        merged["readEnv"] = readEnv.toList()
        merged["readSysProps"] = readSysProps.toList()
        val parent = manifestFile.parentFile
        if (parent != null && !parent.exists()) {
            parent.mkdirs()
        }
        val tmp = File(parent, "${manifestFile.name}.tmp-${ProcessHandle.current().pid()}-${Thread.currentThread().id}")
        try {
            tmp.writeText(RewindJson.write(merged), java.nio.charset.StandardCharsets.UTF_8)
            Files.move(tmp.toPath(), manifestFile.toPath(), StandardCopyOption.REPLACE_EXISTING)
        } finally {
            runCatching { Files.deleteIfExists(tmp.toPath()) }
        }
    }
}
