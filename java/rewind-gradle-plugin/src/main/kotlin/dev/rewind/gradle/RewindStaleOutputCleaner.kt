package dev.rewind.gradle

import org.gradle.api.Action
import org.gradle.api.DefaultTask
import org.gradle.api.GradleException
import org.gradle.api.Project
import org.gradle.api.Task
import org.gradle.api.execution.TaskExecutionGraph
import org.gradle.api.logging.Logging
import org.gradle.api.provider.Property
import org.gradle.api.provider.Provider
import org.gradle.api.services.BuildService
import org.gradle.api.services.BuildServiceParameters
import org.gradle.api.tasks.Internal
import org.gradle.api.tasks.TaskAction
import org.gradle.api.tasks.TaskProvider
import java.io.File
import java.io.IOException
import java.lang.ref.WeakReference
import java.nio.file.FileVisitResult
import java.nio.file.Files
import java.nio.file.LinkOption
import java.nio.file.Path
import java.nio.file.Paths
import java.nio.file.SimpleFileVisitor
import java.nio.file.attribute.BasicFileAttributes
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicReference
import java.util.concurrent.locks.ReentrantLock
import kotlin.concurrent.withLock

/**
 * `-Prewind.cleanStaleOutputs=true` (F-BUILD-04): before a seeded / explicitly ordered run, delete the
 * declared outputs of every scheduled task that lie strictly inside its project's build directory, so a
 * consumer that runs before its (undeclared) producer cannot read the producer's output left over from a
 * previous seed and mask a missing task dependency.
 *
 * Configuration cache: scheduled-task output metadata is captured into CC-serializable parameters of
 * [RewindStaleOutputCleanerService] and executed at task execution phase via [RewindCleanStaleOutputsAction]
 * before any task action runs, so both configuration cache store and reuse perform stale cleanup.
 */
internal object RewindStaleOutputCleaner {
    internal const val PROPERTY = "rewind.cleanStaleOutputs"
    internal const val STRICT_PROPERTY = "rewind.strictCleanStaleOutputs"
    internal const val SERVICE_NAME = "rewindStaleOutputCleanerService"
    internal const val CLEAN_TASK_NAME = "rewindCleanStaleOutputs"

    private val cleanedCountByToken = ConcurrentHashMap<String, Int>()
    private val unperformedReasonByToken = ConcurrentHashMap<String, String>()
    private val incompleteReasonByToken = ConcurrentHashMap<String, String>()
    private val skippedNotRerunByToken = ConcurrentHashMap<String, Boolean>()

    internal data class CleanTargetEntry(
        val projectPath: String,
        val projectDirPath: String,
        val buildDirPath: String,
        val outputPaths: List<String>,
        val outputDirPaths: List<String> = emptyList(),
        val taskPath: String = ""
    )

    internal data class CleanPlan(
        val taskCount: Int,
        val entries: List<CleanTargetEntry>,
        val captureErrors: List<String> = emptyList()
    )

    internal data class TaskOutputsCapture(
        val outputPaths: List<String>,
        val outputDirPaths: List<String>,
        val captureErrors: List<String> = emptyList()
    )

    internal data class CleanResult(
        val removed: List<String>,
        val absent: List<String>,
        val protected: List<String>,
        val failed: List<String>,
        val failureReasons: Map<String, String> = emptyMap(),
        val survivingProtected: List<String> = emptyList()
    ) {
        val removedCount: Int get() = removed.size
        val isComplete: Boolean get() = failed.isEmpty()
    }

    private data class ApprovedBuildDir(
        val buildLex: Path,
        val buildCanon: Path,
        val trustedRoot: Path,
        val ancestorResolvedBuildLex: Path?
    )

    /** Count recorded for this build's [token] by execution cleanup; removed on read. */
    internal fun takeCleanedCount(token: String): Int? = cleanedCountByToken.remove(token)

    /** Non-destructive view of the cleaned count for [token]. */
    internal fun peekCleanedCount(token: String): Int? = cleanedCountByToken[token]

    /** Reason recorded when expected cleanup could not be performed for [token]; removed on read. */
    internal fun takeUnperformedReason(token: String): String? = unperformedReasonByToken.remove(token)

    /** Non-destructive view of any recorded cleanup-unperformed reason for [token]. */
    internal fun peekUnperformedReason(token: String): String? = unperformedReasonByToken[token]

    /** Reason recorded when cleanup left one or more eligible existing outputs undeleted; removed on read. */
    internal fun takeIncompleteReason(token: String): String? = incompleteReasonByToken.remove(token)

    /** Non-destructive view of any recorded incomplete-cleanup reason for [token]. */
    internal fun peekIncompleteReason(token: String): String? = incompleteReasonByToken[token]

    /** True if cleanup for [token] was skipped at execution time because `--rerun-tasks` was not set. */
    internal fun takeSkippedNotRerun(token: String): Boolean = skippedNotRerunByToken.remove(token) == true

    /** Non-destructive view of whether cleanup for [token] was skipped because `--rerun-tasks` was not set. */
    internal fun peekSkippedNotRerun(token: String): Boolean = skippedNotRerunByToken[token] == true

    internal fun recordCleanedCount(token: String, count: Int) {
        unperformedReasonByToken.remove(token)
        incompleteReasonByToken.remove(token)
        skippedNotRerunByToken.remove(token)
        cleanedCountByToken[token] = count
    }

    internal fun recordUnperformedReason(token: String, reason: String) {
        cleanedCountByToken.remove(token)
        incompleteReasonByToken.remove(token)
        skippedNotRerunByToken.remove(token)
        unperformedReasonByToken[token] = reason
    }

    internal fun recordIncompleteCleanup(token: String, removedCount: Int, reason: String) {
        unperformedReasonByToken.remove(token)
        skippedNotRerunByToken.remove(token)
        cleanedCountByToken[token] = removedCount
        incompleteReasonByToken[token] = reason
    }

    internal fun recordSkippedNotRerun(token: String) {
        cleanedCountByToken.remove(token)
        unperformedReasonByToken.remove(token)
        incompleteReasonByToken.remove(token)
        skippedNotRerunByToken[token] = true
    }

    /**
     * Reads `StartParameter.isRerunTasks` from the live execution-time service registry of [task]
     * so Configuration Cache reuse never relies on a stale configuration-time `isRerunTasks` value.
     */
    internal fun isRerunTasksAtExecutionTime(task: Task): Boolean? {
        val fromServices = runCatching {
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
                    val startParam = lookupMethod.invoke(services, org.gradle.StartParameter::class.java)
                        as? org.gradle.StartParameter
                    return@runCatching startParam?.isRerunTasks
                }
                cls = cls.superclass
            }
            null
        }.getOrNull()
        if (fromServices != null) return fromServices
        return runCatching { task.project.gradle.startParameter.isRerunTasks }.getOrNull()
    }

    internal fun install(
        rootProject: Project,
        token: String,
        projectsToAttach: Collection<Project> = emptyList(),
        externalCleanPlanRef: AtomicReference<String>? = null,
        externalCleanPlanTasksRef: AtomicReference<WeakReference<List<Task>>?>? = null,
        unperformedReason: String? = null,
        strictClean: Boolean = false
    ): Provider<RewindStaleOutputCleanerService> {
        val cleanPlanRef = externalCleanPlanRef ?: AtomicReference("")
        val cleanPlanTasksRef = externalCleanPlanTasksRef ?: AtomicReference<WeakReference<List<Task>>?>(null)
        val protectedDir = rootProject.layout.buildDirectory.dir("reports/rewind").get().asFile
        val rootProjectDir = rootProject.projectDir
        val serviceProvider = registerService(
            project = rootProject,
            token = token,
            protectedDir = protectedDir,
            rootProjectDir = rootProjectDir,
            rerunTasks = rootProject.gradle.startParameter.isRerunTasks,
            cleanPlanJson = rootProject.providers.provider {
                val explicit = cleanPlanRef.get()
                if (explicit.isNotBlank()) {
                    explicit
                } else {
                    val rawTasks = cleanPlanTasksRef.getAndSet(null)?.get()
                    if (rawTasks == null) {
                        ""
                    } else {
                        val nonRewindTasks = rawTasks.filter { !RewindPlugin.isRewindOwnTaskName(it.name) }
                        val serialized = serializeCleanPlan(buildCleanPlan(nonRewindTasks))
                        cleanPlanRef.set(serialized)
                        serialized
                    }
                }
            },
            unperformedReason = unperformedReason,
            strictClean = strictClean
        )
        if (unperformedReason == null && externalCleanPlanRef == null && externalCleanPlanTasksRef == null) {
            rootProject.gradle.taskGraph.whenReady(
                object : Action<TaskExecutionGraph> {
                    override fun execute(graph: TaskExecutionGraph) {
                        cleanPlanTasksRef.set(WeakReference(graph.allTasks))
                    }
                }
            )
        }
        for (proj in projectsToAttach) {
            attachToProject(proj, serviceProvider)
        }
        return serviceProvider
    }

    internal fun registerService(
        project: Project,
        token: String,
        protectedDir: File,
        rootProjectDir: File,
        rerunTasks: Boolean,
        cleanPlanJson: Provider<String>,
        unperformedReason: String? = null,
        strictClean: Boolean = false
    ): Provider<RewindStaleOutputCleanerService> {
        return project.gradle.sharedServices.registerIfAbsent(
            SERVICE_NAME,
            RewindStaleOutputCleanerService::class.java
        ) {
            parameters.token.set(token)
            parameters.protectedDirPath.set(protectedDir.absolutePath)
            parameters.rootProjectDirPath.set(rootProjectDir.absolutePath)
            parameters.rerunTasks.set(rerunTasks)
            parameters.cleanPlanJson.set(cleanPlanJson)
            parameters.strictClean.set(strictClean)
            if (!unperformedReason.isNullOrBlank()) {
                parameters.unperformedReason.set(unperformedReason)
            }
        }
    }

    internal fun ensureCleanTask(
        hostProject: Project,
        serviceProvider: Provider<RewindStaleOutputCleanerService>
    ): TaskProvider<RewindCleanStaleOutputsTask> {
        val configureTask: (RewindCleanStaleOutputsTask) -> Unit = { task ->
            task.group = "verification"
            task.description = "Cleans stale declared outputs before participating task actions execute."
            task.cleanerService.set(serviceProvider)
            task.usesService(serviceProvider)
            task.outputs.upToDateWhen { false }
            task.outputs.cacheIf { false }
        }
        return if (CLEAN_TASK_NAME in hostProject.tasks.names) {
            hostProject.tasks.named(CLEAN_TASK_NAME, RewindCleanStaleOutputsTask::class.java).apply {
                configure(configureTask)
            }
        } else {
            hostProject.tasks.register(CLEAN_TASK_NAME, RewindCleanStaleOutputsTask::class.java) {
                configureTask(this)
            }
        }
    }

    internal fun attachToProject(
        project: Project,
        serviceProvider: Provider<RewindStaleOutputCleanerService>,
        cleanTaskProvider: Provider<out Task>? = null
    ) {
        val resolvedCleanTask: Provider<out Task> = cleanTaskProvider ?: run {
            val hostProject = if (RewindPlugin.isIsolatedProjectsEnabled(project)) {
                project
            } else {
                project.rootProject
            }
            ensureCleanTask(hostProject, serviceProvider)
        }
        project.tasks.configureEach(
            object : Action<Task> {
                override fun execute(task: Task) {
                    if (RewindPlugin.isRewindOwnTaskName(task.name)) return
                    task.usesService(serviceProvider)
                    task.dependsOn(resolvedCleanTask)
                    task.doFirst(RewindVerifyCleanedOutputsAction(serviceProvider))
                }
            }
        )
    }

    internal fun normalizePathKey(rawPath: String): String =
        runCatching { Paths.get(rawPath).toAbsolutePath().normalize().toString() }
            .getOrDefault(rawPath)

    internal fun captureTaskDeclaredOutputs(task: Task): TaskOutputsCapture {
        val (outputDirPaths, dirErrors) = extractDeclaredOutputDirPathsDetailed(task)
        val errors = ArrayList<String>(dirErrors.size + 1)
        errors.addAll(dirErrors)
        val baseOutputPaths = runCatching {
            task.outputs.files.files.map { it.absolutePath }
        }.getOrElse { ex ->
            errors.add("outputs.files failed: ${ex.message ?: ex.javaClass.simpleName}")
            emptyList()
        }
        val outputPaths = (baseOutputPaths + outputDirPaths).distinct()
        return TaskOutputsCapture(
            outputPaths = outputPaths,
            outputDirPaths = outputDirPaths,
            captureErrors = errors
        )
    }

    internal fun buildCleanPlan(tasks: Collection<Task>): CleanPlan {
        val entries = ArrayList<CleanTargetEntry>(tasks.size)
        val captureErrors = ArrayList<String>()
        for (task in tasks) {
            val taskPath = try {
                task.path
            } catch (ex: Throwable) {
                captureErrors.add("<unknown>: failed to resolve task.path (${ex.message ?: ex.javaClass.simpleName})")
                continue
            }
            val projectPath = try {
                task.project.path
            } catch (ex: Throwable) {
                captureErrors.add("$taskPath: failed to resolve task.project.path (${ex.message ?: ex.javaClass.simpleName})")
                continue
            }
            val projectDirPath = try {
                task.project.projectDir.absolutePath
            } catch (ex: Throwable) {
                captureErrors.add("$taskPath: failed to resolve projectDir (${ex.message ?: ex.javaClass.simpleName})")
                continue
            }
            val buildDirPath = try {
                task.project.layout.buildDirectory.get().asFile.absolutePath
            } catch (ex: Throwable) {
                captureErrors.add("$taskPath: failed to resolve buildDirectory (${ex.message ?: ex.javaClass.simpleName})")
                continue
            }
            val capture = captureTaskDeclaredOutputs(task)
            for (err in capture.captureErrors) {
                captureErrors.add("$taskPath: $err")
            }
            entries.add(
                CleanTargetEntry(
                    projectPath = projectPath,
                    projectDirPath = projectDirPath,
                    buildDirPath = buildDirPath,
                    outputPaths = capture.outputPaths,
                    outputDirPaths = capture.outputDirPaths,
                    taskPath = taskPath
                )
            )
        }
        return CleanPlan(
            taskCount = tasks.size,
            entries = entries,
            captureErrors = captureErrors
        )
    }

    private fun extractDeclaredOutputDirPathsDetailed(task: Task): Pair<List<String>, List<String>> {
        val errors = ArrayList<String>()
        val hasDeclaredOutputs = runCatching { task.outputs.hasOutput }.getOrElse { ex ->
            errors.add("outputs.hasOutput failed: ${ex.message ?: ex.javaClass.simpleName}")
            true
        }
        if (!hasDeclaredOutputs) {
            return emptyList<String>() to errors
        }
        val dirs = LinkedHashSet<String>()
        try {
            val outputs = task.outputs
            val loader = outputs.javaClass.classLoader
            val outputSpecClass = Class.forName(
                "org.gradle.api.internal.tasks.properties.OutputFilePropertySpec",
                false,
                loader
            )
            val fileSpecClass = Class.forName(
                "org.gradle.api.internal.tasks.properties.FilePropertySpec",
                false,
                loader
            )
            val getFileProperties = outputs.javaClass.getMethod("getFileProperties")
            val getOutputType = outputSpecClass.getMethod("getOutputType")
            val getOutputFile = outputSpecClass.getMethod("getOutputFile")
            val getPropertyFiles = fileSpecClass.getMethod("getPropertyFiles")
            val specs = getFileProperties.invoke(outputs) as? Iterable<*>
            if (specs == null) {
                errors.add("outputs.getFileProperties() returned null")
                return emptyList<String>() to errors
            }
            for (spec in specs) {
                if (spec == null || !outputSpecClass.isInstance(spec)) continue
                val outputType = runCatching { getOutputType.invoke(spec)?.toString() }.getOrElse { ex ->
                    errors.add("outputType failed: ${ex.message ?: ex.javaClass.simpleName}")
                    null
                }
                if (outputType == "DIRECTORY") {
                    val propFilesResult = runCatching {
                        (getPropertyFiles.invoke(spec) as? org.gradle.api.file.FileCollection)?.files
                    }
                    val propFiles = propFilesResult.getOrNull()
                    if (propFilesResult.isFailure) {
                        val ex = propFilesResult.exceptionOrNull()
                        errors.add("outputDir propertyFiles failed: ${ex?.message ?: ex?.javaClass?.simpleName}")
                    }
                    if (propFiles != null && propFiles.isNotEmpty()) {
                        for (f in propFiles) {
                            dirs.add(f.absolutePath)
                        }
                    } else if (propFilesResult.isSuccess) {
                        val singleResult = runCatching { getOutputFile.invoke(spec) as? File }
                        if (singleResult.isFailure) {
                            val ex = singleResult.exceptionOrNull()
                            errors.add("outputDir outputFile failed: ${ex?.message ?: ex?.javaClass?.simpleName}")
                        } else {
                            singleResult.getOrNull()?.let { dirs.add(it.absolutePath) }
                        }
                    }
                }
            }
        } catch (ex: Throwable) {
            val rootEx = (ex as? java.lang.reflect.InvocationTargetException)?.targetException ?: ex
            errors.add(rootEx.message ?: rootEx.javaClass.simpleName)
        }
        return dirs.toList() to errors
    }

    internal fun serializeCleanPlan(plan: CleanPlan): String {
        val payload = linkedMapOf<String, Any?>(
            "taskCount" to plan.taskCount,
            "entries" to plan.entries.map { entry ->
                linkedMapOf<String, Any?>(
                    "projectPath" to entry.projectPath,
                    "projectDirPath" to entry.projectDirPath,
                    "buildDirPath" to entry.buildDirPath,
                    "outputPaths" to entry.outputPaths,
                    "outputDirPaths" to entry.outputDirPaths
                ).apply {
                    if (entry.taskPath.isNotBlank()) {
                        put("taskPath", entry.taskPath)
                    }
                }
            }
        ).apply {
            if (plan.captureErrors.isNotEmpty()) {
                put("captureErrors", plan.captureErrors)
            }
        }
        return RewindJson.write(payload)
    }

    internal fun deserializeCleanPlan(json: String?): CleanPlan? {
        if (json.isNullOrBlank()) return null
        return runCatching {
            val root = RewindJson.asObject(RewindJson.parse(json))
            val taskCount = RewindJson.asInt(root["taskCount"])
            val entries = RewindJson.asArray(root["entries"]).mapNotNull { item ->
                val obj = item as? Map<*, *> ?: return@mapNotNull null
                val projectPath = RewindJson.asString(obj["projectPath"]) ?: return@mapNotNull null
                val projectDirPath = RewindJson.asString(obj["projectDirPath"]) ?: return@mapNotNull null
                val buildDirPath = RewindJson.asString(obj["buildDirPath"]) ?: return@mapNotNull null
                val outputPaths = RewindJson.asStringList(obj["outputPaths"])
                val outputDirPaths = RewindJson.asStringList(obj["outputDirPaths"])
                val taskPath = RewindJson.asString(obj["taskPath"]).orEmpty()
                CleanTargetEntry(
                    projectPath = projectPath,
                    projectDirPath = projectDirPath,
                    buildDirPath = buildDirPath,
                    outputPaths = outputPaths,
                    outputDirPaths = outputDirPaths,
                    taskPath = taskPath
                )
            }
            val captureErrors = RewindJson.asStringList(root["captureErrors"])
            CleanPlan(taskCount = taskCount, entries = entries, captureErrors = captureErrors)
        }.getOrNull()
    }

    /**
     * Deletes the safe declared outputs of [tasks]; returns how many existing output paths were removed.
     * Projects whose build directory fails [unsafeBuildDirReason] are skipped entirely and reported once
     * through [onSkippedProject].
     */
    internal fun cleanDeclaredOutputs(
        tasks: Collection<Task>,
        protectedDir: File,
        rootProjectDir: File,
        onSkippedProject: (String) -> Unit = {}
    ): Int = cleanDeclaredOutputsDetailed(tasks, protectedDir, rootProjectDir, onSkippedProject).removedCount

    internal fun cleanDeclaredOutputsDetailed(
        tasks: Collection<Task>,
        protectedDir: File,
        rootProjectDir: File,
        onSkippedProject: (String) -> Unit = {}
    ): CleanResult {
        return cleanCleanPlanDetailed(
            plan = buildCleanPlan(tasks),
            protectedDir = protectedDir,
            rootProjectDir = rootProjectDir,
            onSkippedProject = onSkippedProject
        )
    }

    internal fun cleanCleanPlan(
        plan: CleanPlan,
        protectedDir: File,
        rootProjectDir: File,
        onSkippedProject: (String) -> Unit = {}
    ): Int = cleanCleanPlanDetailed(plan, protectedDir, rootProjectDir, onSkippedProject).removedCount

    internal fun cleanCleanPlanDetailed(
        plan: CleanPlan,
        protectedDir: File,
        rootProjectDir: File,
        onSkippedProject: (String) -> Unit = {}
    ): CleanResult {
        val protectedLex = protectedDir.toPath().toAbsolutePath().normalize()
        val protectedCanon = canonicalPath(protectedDir)
        val rootCanon = canonicalPath(rootProjectDir)
        val removed = ArrayList<String>()
        val absent = ArrayList<String>()
        val protectedPaths = ArrayList<String>()
        val failed = ArrayList<String>()
        val failureReasons = LinkedHashMap<String, String>()

        if (protectedCanon == null || rootCanon == null) {
            for (entry in plan.entries) {
                for (rawPath in (entry.outputPaths + entry.outputDirPaths).distinct()) {
                    failed.add(rawPath)
                    failureReasons[rawPath] = "unable to canonicalize protectedDir or rootProjectDir"
                }
            }
            return CleanResult(removed, absent, protectedPaths, failed, failureReasons)
        }

        val approvedByProject = HashMap<String, ApprovedBuildDir?>()
        val seenTargets = HashSet<Path>()
        val deletedLexPaths = HashSet<Path>()
        val safeDeclaredOutputDirs = LinkedHashSet<Pair<Path, ApprovedBuildDir>>()

        for (entry in plan.entries) {
            if (!approvedByProject.containsKey(entry.projectPath)) {
                approvedByProject[entry.projectPath] = validateProjectBuildDir(
                    entry = entry,
                    rootCanon = rootCanon,
                    onSkippedProject = onSkippedProject
                )
            }
            val allEntryPaths = (entry.outputPaths + entry.outputDirPaths).distinct()
            val approved = approvedByProject[entry.projectPath]
            if (approved == null) {
                protectedPaths.addAll(allEntryPaths)
                continue
            }
            val declaredDirLexSet = HashSet<Path>()
            val declaredDirCanonSet = HashSet<Path>()
            for (rawDirPath in entry.outputDirPaths) {
                val validatedDir = validateSafeOutputDir(rawDirPath, approved, protectedLex, protectedCanon)
                if (validatedDir != null) {
                    safeDeclaredOutputDirs.add(validatedDir.dirLex to approved)
                    if (validatedDir.dirCanon != null &&
                        !Files.isSymbolicLink(validatedDir.dirLex) &&
                        Files.isDirectory(validatedDir.dirLex, LinkOption.NOFOLLOW_LINKS)
                    ) {
                        declaredDirLexSet.add(validatedDir.dirLex)
                        declaredDirCanonSet.add(validatedDir.dirCanon)
                    }
                }
            }
            for (rawOutputPath in allEntryPaths) {
                cleanSingleOutput(
                    rawOutputPath = rawOutputPath,
                    declaredDirLexSet = declaredDirLexSet,
                    declaredDirCanonSet = declaredDirCanonSet,
                    approved = approved,
                    protectedLex = protectedLex,
                    protectedCanon = protectedCanon,
                    seenTargets = seenTargets,
                    deletedLexPaths = deletedLexPaths,
                    removed = removed,
                    absent = absent,
                    protectedPaths = protectedPaths,
                    failed = failed,
                    failureReasons = failureReasons
                )
            }
        }

        for ((dirLex, approved) in safeDeclaredOutputDirs) {
            if (isPathOrAncestorDeleted(dirLex, deletedLexPaths, approved) &&
                !Files.exists(dirLex, LinkOption.NOFOLLOW_LINKS)
            ) {
                val intermediateReason = unsafeIntermediatePathReason(dirLex, approved.buildLex)
                if (intermediateReason == null) {
                    runCatching {
                        Files.createDirectories(dirLex)
                    }.onFailure { ex ->
                        val key = dirLex.toString()
                        failed.add(key)
                        failureReasons[key] = "recreate_output_dir_failed: ${ex.message ?: ex.javaClass.simpleName}"
                    }
                }
            }
        }

        val survivingProtected = protectedPaths
            .distinct()
            .filter { rawPath ->
                val p = runCatching { Paths.get(rawPath) }.getOrNull() ?: return@filter false
                Files.exists(p, LinkOption.NOFOLLOW_LINKS) || Files.exists(p)
            }

        return CleanResult(
            removed = removed,
            absent = absent,
            protected = protectedPaths,
            failed = failed,
            failureReasons = failureReasons,
            survivingProtected = survivingProtected
        )
    }

    private fun isPathOrAncestorDeleted(
        dirLex: Path,
        deletedLexPaths: Set<Path>,
        approved: ApprovedBuildDir
    ): Boolean {
        if (dirLex in deletedLexPaths) return true
        var cur: Path? = dirLex.parent
        while (cur != null && cur != approved.buildLex && cur != approved.ancestorResolvedBuildLex) {
            if (cur in deletedLexPaths) return true
            if (!isLexicallyInsideApprovedBuild(cur, approved)) break
            cur = cur.parent
        }
        return false
    }

    private data class ValidatedOutputDir(
        val dirLex: Path,
        val dirCanon: Path?
    )

    private fun validateSafeOutputDir(
        rawDirPath: String,
        approved: ApprovedBuildDir,
        protectedLex: Path,
        protectedCanon: Path
    ): ValidatedOutputDir? {
        val rawPath = runCatching { Paths.get(rawDirPath) }.getOrNull() ?: return null
        if (containsDotDotSegment(rawPath)) return null
        val dirLex = rawPath.toAbsolutePath().normalize()
        if (!isLexicallyInsideApprovedBuild(dirLex, approved)) return null
        if (unsafeIntermediatePathReason(dirLex, approved.buildLex) != null) return null
        if (isProtectedOrAncestor(dirLex, protectedLex)) return null
        // Never treat a symlink leaf or non-directory path as a directory declaration.
        if (Files.isSymbolicLink(dirLex)) return null
        val existsNoFollow = Files.exists(dirLex, LinkOption.NOFOLLOW_LINKS)
        val isActualDir = existsNoFollow && Files.isDirectory(dirLex, LinkOption.NOFOLLOW_LINKS)
        if (existsNoFollow && !isActualDir) return null
        val parent = dirLex.parent ?: return null
        val parentCanon = runCatching { parent.toRealPath().normalize() }.getOrNull()
        var validatedCanon: Path? = null
        if (parentCanon != null) {
            if (parentCanon != approved.buildCanon && !parentCanon.startsWith(approved.buildCanon)) {
                return null
            }
            val canonCheck = parentCanon.resolve(dirLex.fileName)
            if (!isSafeToDelete(canonCheck, approved.buildCanon, protectedCanon)) {
                return null
            }
            if (isActualDir && !Files.isSymbolicLink(dirLex) && Files.isDirectory(dirLex, LinkOption.NOFOLLOW_LINKS)) {
                validatedCanon = canonCheck
            }
        }
        return ValidatedOutputDir(dirLex = dirLex, dirCanon = validatedCanon)
    }

    internal fun unsafeProjectBuildDirReason(
        projectDir: File,
        buildDir: File,
        rootProjectDir: File
    ): String? {
        val buildLex = buildDir.toPath().toAbsolutePath().normalize()
        val projLex = projectDir.toPath().toAbsolutePath().normalize()
        val buildCanon = canonicalPath(buildDir)
        val projCanon = canonicalPath(projectDir)
        val rootCanon = canonicalPath(rootProjectDir)
        return when {
            buildCanon == null || projCanon == null || rootCanon == null ->
                "its project or build directory could not be resolved"
            Files.isSymbolicLink(buildLex) ->
                "its build directory $buildLex is a symbolic link"
            else -> {
                unsafeBuildDirReason(buildCanon, projCanon, rootCanon) ?: run {
                    val rootForBuild = selectTrustedRoot(projLex, buildLex)
                    unsafeIntermediatePathReason(buildLex, rootForBuild)
                }
            }
        }
    }

    private fun validateProjectBuildDir(
        entry: CleanTargetEntry,
        rootCanon: Path,
        onSkippedProject: (String) -> Unit
    ): ApprovedBuildDir? {
        val buildFile = File(entry.buildDirPath)
        val projectFile = File(entry.projectDirPath)
        val buildLex = buildFile.toPath().toAbsolutePath().normalize()
        val projLex = projectFile.toPath().toAbsolutePath().normalize()
        val buildCanon = canonicalPath(buildFile)
        val projCanon = canonicalPath(projectFile)

        val reason = when {
            buildCanon == null || projCanon == null ->
                "its project or build directory could not be resolved"
            Files.isSymbolicLink(buildLex) ->
                "its build directory $buildLex is a symbolic link"
            else -> {
                unsafeBuildDirReason(buildCanon, projCanon, rootCanon) ?: run {
                    val rootForBuild = selectTrustedRoot(projLex, buildLex)
                    unsafeIntermediatePathReason(buildLex, rootForBuild)
                }
            }
        }
        if (reason != null) {
            onSkippedProject("[rewind] cleanStaleOutputs: skipped project '${entry.projectPath}': $reason")
            return null
        }

        val trustedRoot = selectTrustedRoot(projLex, buildLex)
        val ancestorResolvedBuildLex = computeAncestorResolvedBuildLex(projLex, buildLex, buildCanon!!)
        return ApprovedBuildDir(
            buildLex = buildLex,
            buildCanon = buildCanon,
            trustedRoot = trustedRoot,
            ancestorResolvedBuildLex = ancestorResolvedBuildLex
        )
    }

    private fun computeAncestorResolvedBuildLex(projLex: Path, buildLex: Path, buildCanon: Path): Path? {
        if (Files.isSymbolicLink(projLex)) return null
        val projReal = runCatching { projLex.toRealPath().normalize() }.getOrNull() ?: return null
        if (buildLex != projLex && buildLex.startsWith(projLex)) {
            val expected = projReal.resolve(projLex.relativize(buildLex)).normalize()
            return if (expected == buildCanon) buildCanon else null
        }
        if (buildLex != projReal && buildLex.startsWith(projReal) && buildLex == buildCanon) {
            val uncanonical = projLex.resolve(projReal.relativize(buildLex)).normalize()
            val realOfUncanon = runCatching { uncanonical.toRealPath().normalize() }.getOrNull()
            return if (realOfUncanon == buildCanon) uncanonical else null
        }
        return null
    }

    private fun isLexicallyInsideApprovedBuild(targetLex: Path, approved: ApprovedBuildDir): Boolean {
        if (targetLex != approved.buildLex && targetLex.startsWith(approved.buildLex)) {
            return true
        }
        val alt = approved.ancestorResolvedBuildLex
        return alt != null && targetLex != alt && targetLex.startsWith(alt)
    }

    private fun isProtectedOrAncestor(path: Path, protectedPath: Path): Boolean {
        return protectedPath.startsWith(path) || path.startsWith(protectedPath)
    }

    private fun containsDotDotSegment(path: Path): Boolean {
        for (i in 0 until path.nameCount) {
            if (path.getName(i).toString() == "..") return true
        }
        return false
    }

    private fun cleanSingleOutput(
        rawOutputPath: String,
        declaredDirLexSet: Set<Path>,
        declaredDirCanonSet: Set<Path>,
        approved: ApprovedBuildDir,
        protectedLex: Path,
        protectedCanon: Path,
        seenTargets: MutableSet<Path>,
        deletedLexPaths: MutableSet<Path>,
        removed: MutableList<String>,
        absent: MutableList<String>,
        protectedPaths: MutableList<String>,
        failed: MutableList<String>,
        failureReasons: MutableMap<String, String>
    ) {
        val rawPath = runCatching { Paths.get(rawOutputPath) }.getOrElse { ex ->
            failed.add(rawOutputPath)
            failureReasons[rawOutputPath] = ex.message ?: "invalid_path"
            return
        }
        if (containsDotDotSegment(rawPath)) {
            protectedPaths.add(rawOutputPath)
            return
        }
        val outputLex = rawPath.toAbsolutePath().normalize()

        // Both lexical containment inside the approved build dir and intermediate component safety
        // are mandatory before anything (even a leaf symlink) is considered.
        if (!isLexicallyInsideApprovedBuild(outputLex, approved) ||
            unsafeIntermediatePathReason(outputLex, approved.buildLex) != null ||
            isProtectedOrAncestor(outputLex, protectedLex)
        ) {
            protectedPaths.add(rawOutputPath)
            return
        }

        if (Files.isSymbolicLink(outputLex)) {
            val parent = outputLex.parent
            if (parent == null) {
                protectedPaths.add(rawOutputPath)
                return
            }
            val parentCanon = runCatching { parent.toRealPath().normalize() }.getOrNull()
            if (parentCanon == null ||
                (parentCanon != approved.buildCanon && !parentCanon.startsWith(approved.buildCanon))
            ) {
                protectedPaths.add(rawOutputPath)
                return
            }
            val actualLinkPath = parentCanon.resolve(outputLex.fileName)
            if (actualLinkPath == approved.buildCanon || isProtectedOrAncestor(actualLinkPath, protectedCanon)) {
                protectedPaths.add(rawOutputPath)
                return
            }
            if (!seenTargets.add(actualLinkPath)) return
            try {
                if (Files.deleteIfExists(outputLex)) {
                    removed.add(rawOutputPath)
                    deletedLexPaths.add(outputLex)
                } else {
                    absent.add(rawOutputPath)
                }
            } catch (ex: Exception) {
                failed.add(rawOutputPath)
                failureReasons[rawOutputPath] = ex.message ?: ex.javaClass.simpleName
            }
            return
        }

        val outputCanon = canonicalPath(outputLex.toFile())
        if (outputCanon == null) {
            failed.add(rawOutputPath)
            failureReasons[rawOutputPath] = "unable to canonicalize output path"
            return
        }
        if (!isSafeToDelete(outputCanon, approved.buildCanon, protectedCanon)) {
            protectedPaths.add(rawOutputPath)
            return
        }
        if (!Files.exists(outputLex, LinkOption.NOFOLLOW_LINKS)) {
            absent.add(rawOutputPath)
            return
        }
        val isDeclaredOutputDir = !Files.isSymbolicLink(outputLex) &&
            Files.isDirectory(outputLex, LinkOption.NOFOLLOW_LINKS) &&
            (outputLex in declaredDirLexSet || outputCanon in declaredDirCanonSet)
        if (Files.isDirectory(outputLex, LinkOption.NOFOLLOW_LINKS) && !isDeclaredOutputDir) {
            protectedPaths.add(rawOutputPath)
            return
        }
        if (!seenTargets.add(outputCanon)) return
        try {
            val deleted = deleteWithoutFollowingLinks(
                path = outputLex,
                trustedRoot = approved.buildLex,
                allowRecursiveDirectory = isDeclaredOutputDir
            )
            if (deleted && !Files.exists(outputLex, LinkOption.NOFOLLOW_LINKS)) {
                removed.add(rawOutputPath)
                deletedLexPaths.add(outputLex)
            } else if (Files.exists(outputLex, LinkOption.NOFOLLOW_LINKS)) {
                failed.add(rawOutputPath)
                failureReasons[rawOutputPath] = "path still exists after deletion attempt"
            } else {
                absent.add(rawOutputPath)
            }
        } catch (ex: Exception) {
            failed.add(rawOutputPath)
            failureReasons[rawOutputPath] = ex.message ?: ex.javaClass.simpleName
        }
    }

    /**
     * Null when [buildDir] is strictly inside [projectDir] and is neither equal to nor an ancestor of
     * [projectDir] or [rootProjectDir] (all canonical). Otherwise the reason the project must be skipped:
     * a build with `buildDir = projectDir`, or one sharing an external/parent directory, must never have its
     * declared outputs deleted by rewind.
     */
    internal fun unsafeBuildDirReason(buildDir: Path, projectDir: Path, rootProjectDir: Path): String? = when {
        projectDir.startsWith(buildDir) ->
            "its build directory $buildDir is the project directory or one of its ancestors"
        rootProjectDir.startsWith(buildDir) ->
            "its build directory $buildDir is the root project directory or one of its ancestors"
        !buildDir.startsWith(projectDir) ->
            "its build directory $buildDir is outside the project directory $projectDir"
        else -> null
    }

    /**
     * True only for a canonical [path] strictly inside the canonical [buildDir] that is neither equal to,
     * an ancestor of, nor inside the rewind reports directory [protectedDir].
     */
    internal fun isSafeToDelete(path: Path, buildDir: Path, protectedDir: Path): Boolean {
        if (path == buildDir || !path.startsWith(buildDir)) return false
        if (protectedDir.startsWith(path) || path.startsWith(protectedDir)) return false
        return true
    }

    private fun canonicalPath(file: File): Path? = runCatching { file.canonicalFile.toPath().normalize() }.getOrNull()

    /**
     * Selects the trusted root for validating intermediate components of [buildRoot]:
     * returns [projectRoot] when [buildRoot] is strictly inside [projectRoot] so symlinked
     * `build/` or `build/tmp/` components are both caught, otherwise returns [buildRoot].
     */
    internal fun selectTrustedRoot(projectRoot: Path, buildRoot: Path): Path {
        val projAbs = projectRoot.toAbsolutePath().normalize()
        val buildAbs = buildRoot.toAbsolutePath().normalize()
        if (buildAbs != projAbs && buildAbs.startsWith(projAbs)) {
            return projAbs
        }
        if (!Files.isSymbolicLink(projAbs)) {
            val projReal = runCatching { projAbs.toRealPath() }.getOrNull()
            if (projReal != null && buildAbs != projReal && buildAbs.startsWith(projReal)) {
                return projReal
            }
        }
        return buildAbs
    }

    /**
     * Returns `null` when [path] is strictly inside [trustedRoot] with no `..` traversal,
     * [trustedRoot] itself is not a symbolic link, and every intermediate path component strictly
     * between [trustedRoot] and [path] is a non-symlink directory (or absent).
     */
    internal fun unsafeIntermediatePathReason(path: Path, trustedRoot: Path): String? {
        for (i in 0 until path.nameCount) {
            if (path.getName(i).toString() == "..") {
                return "path '$path' contains '..' traversal"
            }
        }
        val targetAbs = path.toAbsolutePath().normalize()
        val rootAbs = trustedRoot.toAbsolutePath().normalize()
        if (Files.isSymbolicLink(rootAbs)) {
            return "trusted root '$rootAbs' is a symbolic link"
        }
        val rootReal = runCatching { rootAbs.toRealPath() }.getOrNull()

        val base: Path
        val rel: Path
        if (targetAbs.startsWith(rootAbs)) {
            if (targetAbs == rootAbs) {
                return "target path '$targetAbs' equals trusted root '$rootAbs'"
            }
            base = rootAbs
            rel = rootAbs.relativize(targetAbs)
        } else if (rootReal != null && targetAbs.startsWith(rootReal)) {
            if (targetAbs == rootReal) {
                return "target path '$targetAbs' equals trusted root '$rootReal'"
            }
            base = rootReal
            rel = rootReal.relativize(targetAbs)
        } else if (rootReal != null) {
            // Handle OS ancestor symlinks above trustedRoot (e.g. macOS /var -> /private/var)
            // when trustedRoot is canonical and targetAbs is uncanonical.
            var matchedAncestor: Path? = null
            for (i in 1 until targetAbs.nameCount) {
                val prefix = targetAbs.root?.resolve(targetAbs.subpath(0, i)) ?: continue
                if (!Files.isSymbolicLink(prefix) && runCatching { prefix.toRealPath() }.getOrNull() == rootReal) {
                    matchedAncestor = prefix
                    break
                }
            }
            if (matchedAncestor == null) {
                return "target path '$targetAbs' is outside trusted root '$rootAbs'"
            }
            base = matchedAncestor
            rel = matchedAncestor.relativize(targetAbs)
        } else {
            return "target path '$targetAbs' is outside trusted root '$rootAbs'"
        }

        if (Files.isSymbolicLink(base)) {
            return "trusted root '$base' is a symbolic link"
        }

        var current = base
        for (i in 0 until rel.nameCount - 1) {
            current = current.resolve(rel.getName(i))
            if (Files.isSymbolicLink(current)) {
                return "intermediate path component '$current' is a symbolic link"
            }
            if (Files.exists(current, LinkOption.NOFOLLOW_LINKS) &&
                !Files.isDirectory(current, LinkOption.NOFOLLOW_LINKS)
            ) {
                return "intermediate path component '$current' is not a directory"
            }
        }
        return null
    }

    /**
     * Deletes [path] (recursively for a directory when [allowRecursiveDirectory] is true) without
     * following symbolic links; false if absent, rejected by [trustedRoot] intermediate-component
     * validation, or if [path] is a directory while [allowRecursiveDirectory] is false.
     */
    internal fun deleteWithoutFollowingLinks(
        path: Path,
        trustedRoot: Path? = null,
        allowRecursiveDirectory: Boolean = true
    ): Boolean {
        if (trustedRoot != null && unsafeIntermediatePathReason(path, trustedRoot) != null) {
            return false
        }
        if (!Files.exists(path, LinkOption.NOFOLLOW_LINKS)) return false
        if (!Files.isDirectory(path, LinkOption.NOFOLLOW_LINKS)) {
            Files.delete(path)
            return true
        }
        if (!allowRecursiveDirectory) {
            return false
        }
        // walkFileTree without FOLLOW_LINKS reports symlinks through visitFile, so only the link is removed.
        Files.walkFileTree(
            path,
            object : SimpleFileVisitor<Path>() {
                override fun preVisitDirectory(dir: Path, attrs: BasicFileAttributes): FileVisitResult {
                    if (attrs.isSymbolicLink || Files.isSymbolicLink(dir)) {
                        return FileVisitResult.SKIP_SUBTREE
                    }
                    return FileVisitResult.CONTINUE
                }

                override fun visitFile(file: Path, attrs: BasicFileAttributes): FileVisitResult {
                    Files.delete(file)
                    return FileVisitResult.CONTINUE
                }

                override fun postVisitDirectory(dir: Path, exc: IOException?): FileVisitResult {
                    if (exc != null) throw exc
                    Files.delete(dir)
                    return FileVisitResult.CONTINUE
                }
            }
        )
        return true
    }

    /**
     * Validates all intermediate components from [trustedRoot] down to [dir], removes any existing
     * content at [dir] without following links, and recreates [dir] safely.
     */
    internal fun prepareCleanDirectoryWithoutFollowingLinks(dir: Path, trustedRoot: Path) {
        val reason = unsafeIntermediatePathReason(dir, trustedRoot)
        if (reason != null) {
            throw GradleException("Refusing to clean or create directory '$dir': $reason.")
        }
        deleteWithoutFollowingLinks(dir, trustedRoot)
        val postDeleteReason = unsafeIntermediatePathReason(dir, trustedRoot)
        if (postDeleteReason != null) {
            throw GradleException("Refusing to create directory '$dir': $postDeleteReason.")
        }
        Files.createDirectories(dir)
    }
}

/**
 * Configuration-Cache-serializable [BuildService] performing pre-task stale output cleanup at execution
 * time across both configuration cache store and reuse.
 */
abstract class RewindStaleOutputCleanerService :
    BuildService<RewindStaleOutputCleanerService.Params>,
    AutoCloseable {

    interface Params : BuildServiceParameters {
        val token: Property<String>
        val protectedDirPath: Property<String>
        val rootProjectDirPath: Property<String>
        val rerunTasks: Property<Boolean>
        val cleanPlanJson: Property<String>
        val unperformedReason: Property<String>
        val strictClean: Property<Boolean>
    }

    private val lock = ReentrantLock()
    private var completed = false
    private var planExecuted = false
    private var strictFailureMessage: String? = null
    private var lastRemovedCount = 0
    private var lastIncompleteReason: String? = null
    private var capturedOutputsByTask: Map<String, Set<String>> = emptyMap()
    private var fallbackCapturedOutputs: Set<String>? = null
    private val verifiedTaskPaths = HashSet<String>()

    fun cleanOnce(executionRerunTasks: Boolean? = null) {
        val failureToThrow: String? = lock.withLock {
            if (!completed) {
                completed = true
                val token = parameters.token.orNull?.takeIf { it.isNotBlank() }
                val effectiveRerunTasks = executionRerunTasks ?: parameters.rerunTasks.getOrElse(false)
                if (token != null && !effectiveRerunTasks) {
                    RewindStaleOutputCleaner.recordSkippedNotRerun(token)
                    Logging.getLogger(RewindStaleOutputCleanerService::class.java).lifecycle(
                        "[rewind] cleanStaleOutputs: skipped because --rerun-tasks is not set " +
                            "(deleting outputs without it would silently force tasks to re-execute)"
                    )
                } else if (token != null && effectiveRerunTasks) {
                    val logger = Logging.getLogger(RewindStaleOutputCleanerService::class.java)
                    val explicitUnperformed = parameters.unperformedReason.orNull?.takeIf { it.isNotBlank() }
                    var unperformedFailure: String? = null
                    var incompleteFailure: String? = null
                    if (explicitUnperformed != null) {
                        RewindStaleOutputCleaner.recordUnperformedReason(token, explicitUnperformed)
                        logger.warn("[rewind] cleanStaleOutputs: NOT performed ($explicitUnperformed)")
                        unperformedFailure = explicitUnperformed
                    } else {
                        val plan = RewindStaleOutputCleaner.deserializeCleanPlan(parameters.cleanPlanJson.orNull)
                        if (plan == null) {
                            RewindStaleOutputCleaner.recordUnperformedReason(token, "missing_clean_plan")
                            logger.warn("[rewind] cleanStaleOutputs: NOT performed (missing_clean_plan)")
                            unperformedFailure = "missing_clean_plan"
                        } else {
                            val protectedPath = parameters.protectedDirPath.orNull?.takeIf { it.isNotBlank() }
                            val rootPath = parameters.rootProjectDirPath.orNull?.takeIf { it.isNotBlank() }
                            if (protectedPath == null || rootPath == null) {
                                RewindStaleOutputCleaner.recordUnperformedReason(token, "missing_project_paths")
                                logger.warn("[rewind] cleanStaleOutputs: NOT performed (missing_project_paths)")
                                unperformedFailure = "missing_project_paths"
                            } else {
                                val result = RewindStaleOutputCleaner.cleanCleanPlanDetailed(
                                    plan = plan,
                                    protectedDir = File(protectedPath),
                                    rootProjectDir = File(rootPath)
                                ) { msg ->
                                    logger.lifecycle(msg)
                                }
                                planExecuted = true
                                lastRemovedCount = result.removedCount
                                val byTask = HashMap<String, MutableSet<String>>(plan.entries.size)
                                for (entry in plan.entries) {
                                    if (entry.taskPath.isNotBlank()) {
                                        val set = byTask.getOrPut(entry.taskPath) { HashSet() }
                                        for (p in entry.outputPaths) {
                                            set.add(RewindStaleOutputCleaner.normalizePathKey(p))
                                        }
                                        for (p in entry.outputDirPaths) {
                                            set.add(RewindStaleOutputCleaner.normalizePathKey(p))
                                        }
                                    }
                                }
                                capturedOutputsByTask = byTask
                                fallbackCapturedOutputs = if (
                                    plan.entries.isNotEmpty() &&
                                    plan.entries.all { it.taskPath.isBlank() }
                                ) {
                                    plan.entries.flatMap { it.outputPaths + it.outputDirPaths }
                                        .mapTo(HashSet()) { RewindStaleOutputCleaner.normalizePathKey(it) }
                                } else {
                                    null
                                }

                                val strictClean = parameters.strictClean.getOrElse(false)
                                val incompleteReasons = ArrayList<String>()
                                if (result.failed.isNotEmpty()) {
                                    val sample = result.failed.take(3).joinToString(", ") { p ->
                                        val err = result.failureReasons[p]
                                        if (err != null) "$p ($err)" else p
                                    }
                                    incompleteReasons.add("failed_to_delete_${result.failed.size}_output(s): $sample")
                                }
                                if (strictClean && result.survivingProtected.isNotEmpty()) {
                                    val sample = result.survivingProtected.take(3).joinToString(", ")
                                    incompleteReasons.add(
                                        "protected_surviving_${result.survivingProtected.size}_output(s): $sample"
                                    )
                                }
                                if (plan.captureErrors.isNotEmpty()) {
                                    val sample = plan.captureErrors.take(3).joinToString("; ")
                                    incompleteReasons.add(
                                        "incomplete_output_capture_${plan.captureErrors.size}_error(s): $sample"
                                    )
                                }
                                if (plan.entries.size < plan.taskCount) {
                                    incompleteReasons.add(
                                        "captured_${plan.entries.size}_of_${plan.taskCount}_scheduled_tasks"
                                    )
                                }

                                if (incompleteReasons.isNotEmpty()) {
                                    val reason = incompleteReasons.joinToString("; ")
                                    lastIncompleteReason = reason
                                    RewindStaleOutputCleaner.recordIncompleteCleanup(
                                        token = token,
                                        removedCount = result.removedCount,
                                        reason = reason
                                    )
                                    logger.warn(
                                        "[rewind] cleanStaleOutputs: INCOMPLETE " +
                                            "(removed ${result.removedCount}, $reason)"
                                    )
                                    incompleteFailure = reason
                                } else {
                                    RewindStaleOutputCleaner.recordCleanedCount(token, result.removedCount)
                                    logger.lifecycle(
                                        "[rewind] cleanStaleOutputs: removed ${result.removedCount} stale output path(s) of ${plan.taskCount} scheduled task(s)"
                                    )
                                }
                            }
                        }
                    }
                    if (parameters.strictClean.getOrElse(false)) {
                        strictFailureMessage = when {
                            unperformedFailure != null ->
                                "[rewind] Strict cleanStaleOutputs could not be performed: $unperformedFailure"
                            incompleteFailure != null ->
                                "[rewind] Strict cleanStaleOutputs was incomplete: $incompleteFailure"
                            else -> null
                        }
                    }
                }
            }
            strictFailureMessage
        }
        if (failureToThrow != null) {
            throw GradleException(failureToThrow)
        }
    }

    /**
     * Execution-time verification before [task] executes: confirms all final declared outputs of
     * [task] were captured in the executed clean plan, recording incomplete cleanup (and throwing
     * when [throwOnStrictFailure] and `strictClean` are true) if any output declaration was missed.
     */
    fun verifyTaskOutputsCovered(task: Task, throwOnStrictFailure: Boolean = true) {
        val taskPath = task.path
        val shouldCheck = lock.withLock {
            if (!completed || !planExecuted) return
            if (strictFailureMessage != null) {
                if (throwOnStrictFailure) {
                    throw GradleException(strictFailureMessage!!)
                }
                return
            }
            verifiedTaskPaths.add(taskPath)
        }
        if (!shouldCheck) return

        val capture = RewindStaleOutputCleaner.captureTaskDeclaredOutputs(task)
        val normalizedCurrent = capture.outputPaths.map { RewindStaleOutputCleaner.normalizePathKey(it) }

        val failureToThrow: String? = lock.withLock {
            if (!planExecuted) return@withLock null
            val issues = ArrayList<String>()
            if (capture.captureErrors.isNotEmpty()) {
                issues.add(
                    "incomplete_output_capture_before_${taskPath}: ${capture.captureErrors.take(3).joinToString("; ")}"
                )
            }
            val fallback = fallbackCapturedOutputs
            if (fallback != null) {
                val uncovered = normalizedCurrent.filter { it !in fallback }
                if (uncovered.isNotEmpty()) {
                    issues.add(
                        "uncleaned_late_outputs_for_${taskPath}: ${uncovered.take(3).joinToString(", ")}"
                    )
                }
            } else {
                val expectedForTask = capturedOutputsByTask[taskPath]
                if (expectedForTask == null) {
                    issues.add("task_missing_from_clean_plan:$taskPath")
                } else {
                    val uncovered = normalizedCurrent.filter { it !in expectedForTask }
                    if (uncovered.isNotEmpty()) {
                        issues.add(
                            "uncleaned_late_outputs_for_${taskPath}: ${uncovered.take(3).joinToString(", ")}"
                        )
                    }
                }
            }

            if (issues.isNotEmpty()) {
                val newReason = issues.joinToString("; ")
                val combinedReason = listOfNotNull(lastIncompleteReason, newReason)
                    .distinct()
                    .joinToString("; ")
                lastIncompleteReason = combinedReason
                val token = parameters.token.orNull?.takeIf { it.isNotBlank() }
                if (token != null) {
                    RewindStaleOutputCleaner.recordIncompleteCleanup(
                        token = token,
                        removedCount = lastRemovedCount,
                        reason = combinedReason
                    )
                }
                Logging.getLogger(RewindStaleOutputCleanerService::class.java).warn(
                    "[rewind] cleanStaleOutputs: INCOMPLETE before $taskPath ($newReason)"
                )
                if (parameters.strictClean.getOrElse(false)) {
                    val msg = "[rewind] Strict cleanStaleOutputs was incomplete before $taskPath: $combinedReason"
                    strictFailureMessage = msg
                    if (throwOnStrictFailure) msg else null
                } else {
                    null
                }
            } else {
                null
            }
        }
        if (failureToThrow != null) {
            throw GradleException(failureToThrow)
        }
    }

    override fun close() {
        // Execution-time skip vs cleanup tracking is recorded via cleanOnce() and evaluated
        // against observed task outcomes in RewindIsolatedOrderGateService/RewindTaskOrderService.
    }
}

/**
 * Dedicated prerequisite task performing pre-task stale output cleanup before any participating
 * task's actions (including late-registered `doFirst` blocks) can execute.
 */
abstract class RewindCleanStaleOutputsTask : DefaultTask() {
    @get:Internal
    abstract val cleanerService: Property<RewindStaleOutputCleanerService>

    @TaskAction
    fun cleanStaleOutputs() {
        cleanerService.get().cleanOnce(RewindStaleOutputCleaner.isRerunTasksAtExecutionTime(this))
    }
}

/**
 * Configuration-Cache-safe `doFirst` action invoking [RewindStaleOutputCleanerService.cleanOnce] before any
 * task body executes.
 */
internal class RewindCleanStaleOutputsAction(
    private val serviceProvider: Provider<RewindStaleOutputCleanerService>
) : Action<Task> {
    override fun execute(task: Task) {
        serviceProvider.get().cleanOnce(RewindStaleOutputCleaner.isRerunTasksAtExecutionTime(task))
    }
}

/**
 * Configuration-Cache-safe `doFirst` action verifying that a task's final declared outputs were
 * captured by [RewindStaleOutputCleanerService] before the task body executes.
 */
internal class RewindVerifyCleanedOutputsAction(
    private val serviceProvider: Provider<RewindStaleOutputCleanerService>
) : Action<Task> {
    override fun execute(task: Task) {
        serviceProvider.get().verifyTaskOutputsCovered(task, throwOnStrictFailure = true)
    }
}
