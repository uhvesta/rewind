package dev.rewind.gradle

import org.gradle.api.Action
import org.gradle.api.Plugin
import org.gradle.api.Project
import org.gradle.api.Task
import org.gradle.api.file.Directory
import org.gradle.api.file.DirectoryProperty
import org.gradle.api.file.RegularFileProperty
import org.gradle.api.provider.ListProperty
import org.gradle.api.provider.Property
import org.gradle.api.provider.Provider
import org.gradle.api.services.BuildService
import org.gradle.api.services.BuildServiceParameters
import org.gradle.api.tasks.Internal
import org.gradle.api.tasks.testing.Test
import org.gradle.api.tasks.testing.TestDescriptor
import org.gradle.api.tasks.testing.TestListener
import org.gradle.api.tasks.testing.TestResult
import org.gradle.build.event.BuildEventsListenerRegistry
import org.gradle.process.CommandLineArgumentProvider
import org.gradle.tooling.Failure
import org.gradle.tooling.events.FinishEvent
import org.gradle.tooling.events.OperationCompletionListener
import org.gradle.tooling.events.task.TaskFailureResult
import org.gradle.tooling.events.task.TaskFinishEvent
import org.gradle.tooling.events.task.TaskSkippedResult
import org.gradle.tooling.events.task.TaskSuccessResult
import java.io.File
import java.lang.management.ManagementFactory
import java.nio.charset.StandardCharsets
import java.nio.file.Files
import java.nio.file.Paths
import java.nio.file.StandardCopyOption
import java.security.MessageDigest
import java.time.Instant
import java.util.Collections
import java.util.IdentityHashMap
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import javax.inject.Inject

/**
 * Tier 0 always-on Gradle build recorder BuildService that buffers build/test telemetry
 * strictly in bounded in-memory ring buffers and persists `capsule-v1.json` ONLY on failure.
 */
abstract class RewindProfileBuildService :
    BuildService<RewindProfileBuildService.Params>,
    OperationCompletionListener,
    AutoCloseable {

    interface Params : BuildServiceParameters {
        val capsuleFile: RegularFileProperty
        val rootDir: DirectoryProperty
        val profileEnabled: Property<Boolean>
        val profileTier: Property<String>
        val requestedTasks: ListProperty<String>
        val internalFaultTest: Property<String>
        val buildStartEpochMs: Property<Long>
    }

    private data class TaskRecord(
        val order: Int,
        val taskPath: String,
        val startMs: Long,
        val durationMs: Long,
        val outcome: String,
        val failureSummary: String?,
        val exceptionChain: List<Map<String, Any?>>
    )

    private data class RawTestLaunchSpec(
        val taskPath: String,
        val jdkVersion: String?,
        val jdkHome: String?,
        val executable: String?,
        val jvmArgs: List<String>,
        val classpathPaths: List<String>,
        val systemProperties: Map<String, String>,
        val envVars: Map<String, String>,
        val workingDir: String?,
        val maxParallelForks: Int,
        val forkEvery: Long
    )

    private data class TestRunRecord(
        val order: Int,
        val taskPath: String,
        val className: String?,
        val methodName: String,
        val displayName: String,
        val outcome: String,
        val startMs: Long,
        val durationMs: Long,
        val fork: String?,
        val failureMessage: String?,
        val failureStack: List<String>,
        val exceptionChain: List<Map<String, Any?>>
    )

    private data class FailureRecord(
        val kind: String,
        val taskPath: String,
        val className: String?,
        val methodName: String?,
        val fork: String?,
        val summary: String?,
        val exceptionChain: List<Map<String, Any?>>
    )

    private data class GitState(
        val available: Boolean,
        val headSha: String?,
        val branch: String?,
        val dirty: Boolean?
    )

    private data class RecordedTaskArtifacts(
        val taskPath: String,
        val tier1EventsPath: String?,
        val tier2SketchPath: String?
    )

    private data class Snapshot(
        val tasks: List<TaskRecord>,
        val testLaunches: List<RawTestLaunchSpec>,
        val testRuns: List<TestRunRecord>,
        val failures: List<FailureRecord>,
        val recordedArtifacts: List<RecordedTaskArtifacts>,
        val tasksDropped: Int,
        val testLaunchesDropped: Int,
        val testRunsDropped: Int,
        val failuresDropped: Int
    )

    private data class ClasspathMetadata(
        val kind: String,
        val sha256: String?,
        val sizeBytes: Long?
    )

    private val lock = Any()
    private val anyFailure = AtomicBoolean(false)
    private val disabledDueToError = AtomicBoolean(false)
    private val serviceStartEpochMs = System.currentTimeMillis()

    private var nextTaskOrder = 0
    private var nextTestOrder = 0
    private val testStartOrders = LinkedHashMap<String, Int>()

    private val tasks = java.util.ArrayDeque<TaskRecord>()
    private val testLaunches = java.util.ArrayDeque<RawTestLaunchSpec>()
    private val testRuns = java.util.ArrayDeque<TestRunRecord>()
    private val failures = java.util.ArrayDeque<FailureRecord>()
    private val recordedTaskArtifacts = LinkedHashMap<String, RecordedTaskArtifacts>()

    private var tasksDropped = 0
    private var testLaunchesDropped = 0
    private var testRunsDropped = 0
    private var failuresDropped = 0

    internal fun isEnabled(): Boolean =
        !disabledDueToError.get() && parameters.profileEnabled.getOrElse(true)

    internal fun hasFailure(): Boolean = anyFailure.get()

    internal fun isDisabledDueToError(): Boolean = disabledDueToError.get()

    internal fun disableOnError() {
        disabledDueToError.set(true)
    }

    private fun maybeInjectFault(hookName: String) {
        if (parameters.internalFaultTest.orNull == hookName) {
            throw IllegalStateException("Injected internal fault test in $hookName")
        }
    }

    override fun onFinish(event: FinishEvent) {
        try {
            if (!isEnabled()) return
            maybeInjectFault("onFinish")
            if (event !is TaskFinishEvent) return

            val result = event.result
            val taskPath = event.descriptor.taskPath
            val startMs = result.startTime
            val durationMs = (result.endTime - startMs).coerceAtLeast(0L)
            val outcome = when (result) {
                is TaskSuccessResult -> when {
                    result.isFromCache -> "FROM-CACHE"
                    result.isUpToDate -> "UP-TO-DATE"
                    else -> "EXECUTED"
                }
                is TaskSkippedResult -> "SKIPPED"
                is TaskFailureResult -> "FAILED"
                else -> "UNKNOWN"
            }

            var failureSummary: String? = null
            var exceptionChain: List<Map<String, Any?>> = emptyList()
            if (result is TaskFailureResult) {
                anyFailure.set(true)
                val extracted = extractTaskFailureInfo(result.failures)
                failureSummary = extracted.first
                exceptionChain = extracted.second
            }

            synchronized(lock) {
                val order = nextTaskOrder++
                appendBounded(
                    tasks,
                    MAX_TASKS,
                    TaskRecord(
                        order = order,
                        taskPath = taskPath,
                        startMs = startMs,
                        durationMs = durationMs,
                        outcome = outcome,
                        failureSummary = failureSummary,
                        exceptionChain = exceptionChain
                    )
                ) { tasksDropped++ }

                if (result is TaskFailureResult) {
                    appendBounded(
                        failures,
                        MAX_FAILURES,
                        FailureRecord(
                            kind = "task_failure",
                            taskPath = taskPath,
                            className = null,
                            methodName = null,
                            fork = null,
                            summary = failureSummary,
                            exceptionChain = exceptionChain
                        )
                    ) { failuresDropped++ }
                }
            }
        } catch (_: Throwable) {
            disabledDueToError.set(true)
        }
    }

    fun recordTestLaunchSpec(taskPath: String, testTask: Test) {
        try {
            if (!isEnabled()) return
            maybeInjectFault("recordTestLaunchSpec")

            val launcherMeta = runCatching { testTask.javaLauncher.orNull?.metadata }.getOrNull()
            val executable = runCatching { testTask.executable }.getOrNull()
            val currentJavaHome = System.getProperty("java.home")
            val jdkHome = launcherMeta?.installationPath?.asFile?.absolutePath
                ?: executable?.let { exe ->
                    val exeFile = File(exe)
                    if (exeFile.parentFile?.name == "bin") exeFile.parentFile?.parentFile?.absolutePath else null
                }
                ?: currentJavaHome
            val jdkVersion = launcherMeta?.languageVersion?.toString()
                ?: if (jdkHome == currentJavaHome) System.getProperty("java.version") else null

            val rawJvmArgs = runCatching { testTask.allJvmArgs }
                .getOrElse { runCatching { testTask.jvmArgs.orEmpty() }.getOrDefault(emptyList()) }
            val redactedJvmArgs = rawJvmArgs.take(MAX_JVM_ARGS).map { redactJvmArg(it) }

            // Store paths only during doFirst; defer all classpath SHA-256 hashing until close() on failure.
            val classpathPaths = runCatching {
                testTask.classpath.files.take(MAX_CLASSPATH_ENTRIES).map { it.absolutePath }
            }.getOrDefault(emptyList())

            val sysProps = LinkedHashMap<String, String>()
            val rawSysProps = runCatching { testTask.systemProperties }.getOrDefault(emptyMap())
            for ((k, v) in rawSysProps) {
                if (sysProps.size >= MAX_SYS_PROPS) break
                val strVal = v?.toString() ?: ""
                sysProps[k] = if (isSecretKey(k)) {
                    sha256Text(strVal)
                } else {
                    truncate(strVal, MAX_PROP_VALUE_LENGTH)
                }
            }

            // Hash ALL environment variable values immediately so plaintext env values are never retained.
            val hashedEnvVars = LinkedHashMap<String, String>()
            val rawEnv = runCatching { testTask.environment }.getOrDefault(emptyMap())
            for ((k, v) in rawEnv) {
                if (hashedEnvVars.size >= MAX_ENV_VARS) break
                val strVal = v?.toString() ?: ""
                hashedEnvVars[k] = sha256Text(strVal)
            }

            val workingDir = runCatching { testTask.workingDir.absolutePath }.getOrNull()
            val maxParallelForks = runCatching { testTask.maxParallelForks }.getOrDefault(1)
            val forkEvery = runCatching { testTask.forkEvery }.getOrDefault(0L)

            val spec = RawTestLaunchSpec(
                taskPath = taskPath,
                jdkVersion = jdkVersion,
                jdkHome = jdkHome,
                executable = executable,
                jvmArgs = redactedJvmArgs,
                classpathPaths = classpathPaths,
                systemProperties = sysProps,
                envVars = hashedEnvVars,
                workingDir = workingDir,
                maxParallelForks = maxParallelForks,
                forkEvery = forkEvery
            )

            synchronized(lock) {
                appendBounded(testLaunches, MAX_TEST_LAUNCHES, spec) { testLaunchesDropped++ }
            }
        } catch (_: Throwable) {
            disabledDueToError.set(true)
        }
    }

    fun recordTestArtifacts(taskPath: String, tier1EventsPath: String?, tier2SketchPath: String?) {
        try {
            if (!isEnabled()) return
            if (tier1EventsPath.isNullOrBlank() && tier2SketchPath.isNullOrBlank()) return
            synchronized(lock) {
                if (recordedTaskArtifacts.containsKey(taskPath) || recordedTaskArtifacts.size < MAX_TEST_LAUNCHES) {
                    recordedTaskArtifacts[taskPath] = RecordedTaskArtifacts(
                        taskPath = taskPath,
                        tier1EventsPath = tier1EventsPath?.takeIf { it.isNotBlank() },
                        tier2SketchPath = tier2SketchPath?.takeIf { it.isNotBlank() }
                    )
                }
            }
        } catch (_: Throwable) {
            disabledDueToError.set(true)
        }
    }

    fun onTestStart(taskPath: String, descriptor: TestDescriptor) {
        try {
            if (!isEnabled()) return
            val key = descriptorKey(taskPath, descriptor)
            synchronized(lock) {
                if (!testStartOrders.containsKey(key)) {
                    if (testStartOrders.size >= MAX_TEST_RUNS) {
                        val eldest = testStartOrders.entries.iterator()
                        if (eldest.hasNext()) {
                            eldest.next()
                            eldest.remove()
                        }
                    }
                    testStartOrders[key] = nextTestOrder++
                }
            }
        } catch (_: Throwable) {
            disabledDueToError.set(true)
        }
    }

    fun onTestFinish(taskPath: String, descriptor: TestDescriptor, result: TestResult) {
        try {
            if (!isEnabled()) return
            maybeInjectFault("onTestFinish")

            val className = descriptor.className
            val methodName = descriptor.name.substringBefore('(').trim()
            val displayName = descriptor.displayName
            val outcome = result.resultType.name
            val startMs = result.startTime
            val durationMs = (result.endTime - startMs).coerceAtLeast(0L)
            val fork = extractForkName(descriptor)

            val isFailure = result.resultType == TestResult.ResultType.FAILURE
            var failureMessage: String? = null
            var failureStack: List<String> = emptyList()
            var exceptionChain: List<Map<String, Any?>> = emptyList()

            if (isFailure) {
                anyFailure.set(true)
                val roots = collectThrowables(result)
                val primary = roots.firstOrNull()
                failureMessage = primary?.let {
                    truncate(it.message ?: it.toString(), MAX_MESSAGE_LENGTH)
                }
                failureStack = extractStackFrames(primary)
                exceptionChain = extractThrowableChain(roots)
            }

            val key = descriptorKey(taskPath, descriptor)
            synchronized(lock) {
                val order = testStartOrders.remove(key) ?: nextTestOrder++
                appendBounded(
                    testRuns,
                    MAX_TEST_RUNS,
                    TestRunRecord(
                        order = order,
                        taskPath = taskPath,
                        className = className,
                        methodName = methodName,
                        displayName = displayName,
                        outcome = outcome,
                        startMs = startMs,
                        durationMs = durationMs,
                        fork = fork,
                        failureMessage = failureMessage,
                        failureStack = failureStack,
                        exceptionChain = exceptionChain
                    )
                ) { testRunsDropped++ }

                if (isFailure) {
                    val isSyntheticSuiteFailure = methodName == "initializationError" ||
                        methodName == "classMethod" ||
                        methodName == "executionError"
                    appendBounded(
                        failures,
                        MAX_FAILURES,
                        FailureRecord(
                            kind = if (isSyntheticSuiteFailure) "test_suite_failure" else "test_failure",
                            taskPath = taskPath,
                            className = className,
                            methodName = methodName,
                            fork = fork,
                            summary = failureMessage,
                            exceptionChain = exceptionChain
                        )
                    ) { failuresDropped++ }
                }
            }
        } catch (_: Throwable) {
            disabledDueToError.set(true)
        }
    }

    fun onSuiteFinish(taskPath: String, suite: TestDescriptor, result: TestResult) {
        try {
            if (!isEnabled()) return
            if (result.resultType == TestResult.ResultType.FAILURE) {
                anyFailure.set(true)
                val roots = collectThrowables(result)
                if (roots.isNotEmpty()) {
                    val primary = roots.first()
                    val summary = truncate(primary.message ?: primary.toString(), MAX_MESSAGE_LENGTH)
                    val exceptionChain = extractThrowableChain(roots)
                    val fork = extractForkName(suite)
                    val className = suite.className
                    val methodName = suite.name.takeIf { it.isNotBlank() }

                    synchronized(lock) {
                        appendBounded(
                            failures,
                            MAX_FAILURES,
                            FailureRecord(
                                kind = "test_suite_failure",
                                taskPath = taskPath,
                                className = className,
                                methodName = methodName,
                                fork = fork,
                                summary = summary,
                                exceptionChain = exceptionChain
                            )
                        ) { failuresDropped++ }
                    }
                }
            }
        } catch (_: Throwable) {
            disabledDueToError.set(true)
        }
    }

    override fun close() {
        try {
            if (!isEnabled()) return
            maybeInjectFault("close")
            if (!anyFailure.get()) return
            writeCapsule()
        } catch (_: Throwable) {
            disabledDueToError.set(true)
        }
    }

    private fun writeCapsule() {
        val target = parameters.capsuleFile.asFile.orNull ?: return
        val snapshot = synchronized(lock) {
            Snapshot(
                tasks = tasks.toList(),
                testLaunches = testLaunches.toList(),
                testRuns = testRuns.toList(),
                failures = failures.toList(),
                recordedArtifacts = recordedTaskArtifacts.values.toList(),
                tasksDropped = tasksDropped,
                testLaunchesDropped = testLaunchesDropped,
                testRunsDropped = testRunsDropped,
                failuresDropped = failuresDropped
            )
        }

        val classpathMetaCache = HashMap<String, ClasspathMetadata>()
        val serializedLaunches = snapshot.testLaunches.map { launch ->
            val classpathEntries = launch.classpathPaths.map { path ->
                val meta = classpathMetaCache.getOrPut(path) {
                    computeClasspathMetadata(File(path))
                }
                linkedMapOf<String, Any?>(
                    "path" to path,
                    "kind" to meta.kind,
                    "sha256" to meta.sha256,
                    "sizeBytes" to meta.sizeBytes
                )
            }
            linkedMapOf<String, Any?>(
                "taskPath" to launch.taskPath,
                "jdkVersion" to launch.jdkVersion,
                "jdkHome" to launch.jdkHome,
                "executable" to launch.executable,
                "jvmArgs" to launch.jvmArgs,
                "classpath" to classpathEntries,
                "systemProperties" to launch.systemProperties,
                "envVars" to launch.envVars,
                "workingDir" to launch.workingDir,
                "maxParallelForks" to launch.maxParallelForks,
                "forkEvery" to launch.forkEvery
            )
        }

        val serializedTasks = snapshot.tasks.map { t ->
            linkedMapOf<String, Any?>(
                "order" to t.order,
                "taskPath" to t.taskPath,
                "startMs" to t.startMs,
                "durationMs" to t.durationMs,
                "outcome" to t.outcome,
                "failureSummary" to t.failureSummary,
                "exceptionChain" to t.exceptionChain
            )
        }

        val serializedTestRuns = snapshot.testRuns
            .sortedBy { it.order }
            .map { r ->
                linkedMapOf<String, Any?>(
                    "order" to r.order,
                    "taskPath" to r.taskPath,
                    "className" to r.className,
                    "methodName" to r.methodName,
                    "displayName" to r.displayName,
                    "outcome" to r.outcome,
                    "startMs" to r.startMs,
                    "durationMs" to r.durationMs,
                    "fork" to r.fork,
                    "failureMessage" to r.failureMessage,
                    "failureStack" to r.failureStack,
                    "exceptionChain" to r.exceptionChain
                )
            }

        val serializedFailures = snapshot.failures.map { f ->
            linkedMapOf<String, Any?>(
                "kind" to f.kind,
                "taskPath" to f.taskPath,
                "className" to f.className,
                "methodName" to f.methodName,
                "fork" to f.fork,
                "summary" to f.summary,
                "exceptionChain" to f.exceptionChain
            )
        }

        val rootDirFile = parameters.rootDir.asFile.orNull
        val git = captureGitState(rootDirFile)
        val host = captureHostInfo()
        val tier = parameters.profileTier.getOrElse("tier0")
        val failedTaskPaths = LinkedHashSet<String>().apply {
            for (f in snapshot.failures) add(f.taskPath)
            for (t in snapshot.tasks) {
                if (t.outcome == "FAILED") add(t.taskPath)
            }
        }
        val minModifiedMs = serviceStartEpochMs
        val tier1EventsPath = if (tier == "tier1" || tier == "tier2") {
            resolveRecordedArtifactPath(
                artifacts = snapshot.recordedArtifacts,
                failedTaskPaths = failedTaskPaths,
                rootDir = rootDirFile,
                minModifiedMs = minModifiedMs
            ) { it.tier1EventsPath }
        } else {
            null
        }
        val tier2SketchPath = if (tier == "tier2") {
            resolveRecordedArtifactPath(
                artifacts = snapshot.recordedArtifacts,
                failedTaskPaths = failedTaskPaths,
                rootDir = rootDirFile,
                minModifiedMs = minModifiedMs
            ) { it.tier2SketchPath }
        } else {
            null
        }

        val capsule = linkedMapOf<String, Any?>(
            "schemaVersion" to SCHEMA_VERSION,
            "createdAt" to Instant.now().toString(),
            "profileTier" to tier,
            "requestedTasks" to parameters.requestedTasks.getOrElse(emptyList()),
            "buildOutcome" to "FAILED",
            "host" to host,
            "git" to linkedMapOf<String, Any?>(
                "available" to git.available,
                "headSha" to git.headSha,
                "branch" to git.branch,
                "dirty" to git.dirty
            ),
            "tasks" to serializedTasks,
            "testLaunches" to serializedLaunches,
            "testRuns" to serializedTestRuns,
            "failures" to serializedFailures,
            "tier1EventsPath" to tier1EventsPath,
            "tier2SketchPath" to tier2SketchPath,
            "truncation" to linkedMapOf<String, Any?>(
                "tasksDropped" to snapshot.tasksDropped,
                "testLaunchesDropped" to snapshot.testLaunchesDropped,
                "testRunsDropped" to snapshot.testRunsDropped,
                "failuresDropped" to snapshot.failuresDropped
            )
        )

        val json = RewindJson.write(capsule)
        writeAtomically(target, json)
    }

    private fun resolveRecordedArtifactPath(
        artifacts: List<RecordedTaskArtifacts>,
        failedTaskPaths: Set<String>,
        rootDir: File?,
        minModifiedMs: Long,
        selector: (RecordedTaskArtifacts) -> String?
    ): String? {
        if (artifacts.isEmpty()) return null
        val ordered = ArrayList<RecordedTaskArtifacts>(artifacts.size)
        for (a in artifacts) {
            if (a.taskPath in failedTaskPaths) ordered.add(a)
        }
        for (a in artifacts) {
            if (a.taskPath !in failedTaskPaths) ordered.add(a)
        }
        for (entry in ordered) {
            val rawPath = selector(entry)?.takeIf { it.isNotBlank() } ?: continue
            val file = File(rawPath)
            if (!file.isFile || file.length() <= 0L) continue
            val lastModified = runCatching { Files.getLastModifiedTime(file.toPath()).toMillis() }.getOrDefault(0L)
            if (minModifiedMs > 0L && lastModified < minModifiedMs - 1000L) continue
            return toRootRelativePath(rootDir, file)
        }
        return null
    }

    private fun toRootRelativePath(rootDir: File?, file: File): String {
        if (rootDir != null) {
            val rel = runCatching {
                rootDir.toPath().toAbsolutePath().normalize()
                    .relativize(file.toPath().toAbsolutePath().normalize())
                    .toString()
                    .replace('\\', '/')
            }.getOrNull()
            if (!rel.isNullOrBlank() && !rel.startsWith("..")) {
                return rel
            }
            val realRel = runCatching {
                rootDir.toPath().toRealPath()
                    .relativize(file.toPath().toRealPath())
                    .toString()
                    .replace('\\', '/')
            }.getOrNull()
            if (!realRel.isNullOrBlank() && !realRel.startsWith("..")) {
                return realRel
            }
        }
        return file.invariantSeparatorsPath
    }

    private fun captureHostInfo(): Map<String, Any?> {
        val rawLoad = runCatching {
            ManagementFactory.getOperatingSystemMXBean().systemLoadAverage
        }.getOrDefault(-1.0)
        val loadAvg: Double? = if (rawLoad.isFinite()) rawLoad else null
        return linkedMapOf(
            "os" to System.getProperty("os.name"),
            "osVersion" to System.getProperty("os.version"),
            "arch" to System.getProperty("os.arch"),
            "availableProcessors" to Runtime.getRuntime().availableProcessors(),
            "jvmVersion" to System.getProperty("java.version"),
            "hostLoadAverage" to loadAvg
        )
    }

    private fun captureGitState(rootDir: File?): GitState {
        if (rootDir == null || !rootDir.isDirectory) {
            return GitState(available = false, headSha = null, branch = null, dirty = null)
        }
        val inTree = runGitCommand(rootDir, "rev-parse", "--is-inside-work-tree")
        if (inTree == null || !inTree.trim().equals("true", ignoreCase = true)) {
            return GitState(available = false, headSha = null, branch = null, dirty = null)
        }
        val headSha = runGitCommand(rootDir, "rev-parse", "HEAD")?.trim()?.ifEmpty { null }
        val branch = runGitCommand(rootDir, "rev-parse", "--abbrev-ref", "HEAD")?.trim()?.ifEmpty { null }
        val status = runGitCommand(rootDir, "status", "--porcelain")
        val dirty = status?.let { it.isNotBlank() }
        return GitState(available = true, headSha = headSha, branch = branch, dirty = dirty)
    }

    private fun runGitCommand(workDir: File, vararg args: String): String? {
        return runCatching {
            val cmd = ArrayList<String>(args.size + 1)
            cmd.add("git")
            cmd.addAll(args)
            val process = ProcessBuilder(cmd)
                .directory(workDir)
                .redirectErrorStream(true)
                .start()
            val outBuffer = StringBuilder()
            val readerThread = Thread {
                runCatching {
                    process.inputStream.bufferedReader(StandardCharsets.UTF_8).use { reader ->
                        val buf = CharArray(4096)
                        var total = 0
                        while (total < 65536) {
                            val n = reader.read(buf)
                            if (n <= 0) break
                            val toAppend = minOf(n, 65536 - total)
                            outBuffer.append(buf, 0, toAppend)
                            total += toAppend
                        }
                    }
                }
            }.apply {
                isDaemon = true
                start()
            }
            val finished = process.waitFor(2, TimeUnit.SECONDS)
            if (!finished) {
                process.destroyForcibly()
                readerThread.join(200)
                return@runCatching null
            }
            readerThread.join(500)
            if (process.exitValue() == 0) outBuffer.toString() else null
        }.getOrNull()
    }

    private fun writeAtomically(target: File, content: String) {
        val parent = target.parentFile
        if (parent != null && !parent.exists() && !parent.mkdirs() && !parent.isDirectory) {
            return
        }
        val tmp = File(parent, "${target.name}.tmp-${ProcessHandle.current().pid()}-${Thread.currentThread().id}")
        try {
            tmp.writeText(content, StandardCharsets.UTF_8)
            try {
                Files.move(
                    tmp.toPath(),
                    target.toPath(),
                    StandardCopyOption.REPLACE_EXISTING,
                    StandardCopyOption.ATOMIC_MOVE
                )
            } catch (_: Exception) {
                Files.move(tmp.toPath(), target.toPath(), StandardCopyOption.REPLACE_EXISTING)
            }
        } finally {
            if (tmp.exists()) {
                runCatching { tmp.delete() }
            }
        }
    }

    internal companion object {
        const val SCHEMA_VERSION = "rewind-capsule/v1"
        const val SERVICE_NAME = "rewindProfileBuildService"

        const val MAX_TASKS = 1024
        const val MAX_TEST_LAUNCHES = 64
        const val MAX_TEST_RUNS = 4096
        const val MAX_FAILURES = 128
        const val MAX_STACK_FRAMES = 64
        const val MAX_EXCEPTION_CHAIN_DEPTH = 8
        const val MAX_JVM_ARGS = 256
        const val MAX_CLASSPATH_ENTRIES = 2048
        const val MAX_SYS_PROPS = 512
        const val MAX_ENV_VARS = 512
        const val MAX_MESSAGE_LENGTH = 2048
        const val MAX_PROP_VALUE_LENGTH = 512
        const val MAX_DIR_HASH_FILES = 4096

        private val SECRET_KEY_TOKENS = listOf(
            "secret",
            "token",
            "password",
            "passwd",
            "pwd",
            "api_key",
            "apikey",
            "api-key",
            "access_key",
            "accesskey",
            "private_key",
            "privatekey",
            "signing_key",
            "signingkey",
            "encryption_key",
            "encryptionkey",
            "auth",
            "credential",
            "bearer",
            "jwt",
            "cookie",
            "session",
            "keystore",
            "truststore"
        )

        private fun <T> appendBounded(
            deque: java.util.ArrayDeque<T>,
            maxSize: Int,
            item: T,
            onDrop: () -> Unit
        ) {
            if (deque.size >= maxSize) {
                deque.removeFirst()
                onDrop()
            }
            deque.addLast(item)
        }

        internal fun truncate(value: String?, maxLen: Int): String {
            if (value == null) return ""
            if (value.length <= maxLen) return value
            return value.substring(0, maxLen)
        }

        internal fun isSecretKey(key: String): Boolean {
            if (key.isBlank()) return false
            val lower = key.lowercase()
            return SECRET_KEY_TOKENS.any { token -> lower.contains(token) }
        }

        internal fun redactJvmArg(arg: String): String {
            if (!arg.startsWith("-D") || arg.length <= 2) return arg
            val eqIdx = arg.indexOf('=')
            if (eqIdx <= 2) return arg
            val key = arg.substring(2, eqIdx)
            if (!isSecretKey(key)) return arg
            val rawVal = arg.substring(eqIdx + 1)
            return "-D$key=${sha256Text(rawVal)}"
        }

        internal fun sha256Text(text: String): String {
            val digest = MessageDigest.getInstance("SHA-256")
            digest.update(text.toByteArray(StandardCharsets.UTF_8))
            return "sha256:" + toLowerHex(digest.digest())
        }

        internal fun computeClasspathEntrySha256(file: File): String? {
            return runCatching {
                when {
                    file.isFile -> RewindArtifactAuditor.sha256(file)
                    file.isDirectory -> hashDirectoryDeterministic(file)
                    else -> null
                }
            }.getOrNull()
        }

        private fun computeClasspathMetadata(file: File): ClasspathMetadata {
            return runCatching {
                when {
                    file.isFile -> ClasspathMetadata(
                        kind = "file",
                        sha256 = runCatching { RewindArtifactAuditor.sha256(file) }.getOrNull(),
                        sizeBytes = runCatching { file.length() }.getOrNull()
                    )
                    file.isDirectory -> ClasspathMetadata(
                        kind = "directory",
                        sha256 = runCatching { hashDirectoryDeterministic(file) }.getOrNull(),
                        sizeBytes = null
                    )
                    else -> ClasspathMetadata(
                        kind = "missing",
                        sha256 = null,
                        sizeBytes = null
                    )
                }
            }.getOrElse {
                ClasspathMetadata(kind = "missing", sha256 = null, sizeBytes = null)
            }
        }

        internal fun hashDirectoryDeterministic(dir: File): String {
            val rootPath = dir.toPath().toAbsolutePath().normalize()
            val relFiles = ArrayList<Pair<String, File>>()
            Files.walk(rootPath).use { stream ->
                val iter = stream.iterator()
                while (iter.hasNext()) {
                    val p = iter.next()
                    if (Files.isRegularFile(p)) {
                        val rel = rootPath.relativize(p).toString().replace('\\', '/')
                        relFiles.add(rel to p.toFile())
                    }
                }
            }
            relFiles.sortBy { it.first }
            val truncated = relFiles.size > MAX_DIR_HASH_FILES
            val bounded = if (truncated) relFiles.subList(0, MAX_DIR_HASH_FILES) else relFiles

            val digest = MessageDigest.getInstance("SHA-256")
            val buffer = ByteArray(8192)
            for ((rel, f) in bounded) {
                digest.update(rel.toByteArray(StandardCharsets.UTF_8))
                digest.update(0.toByte())
                digest.update(f.length().toString().toByteArray(StandardCharsets.UTF_8))
                digest.update(0.toByte())
                f.inputStream().buffered().use { input ->
                    while (true) {
                        val read = input.read(buffer)
                        if (read <= 0) break
                        digest.update(buffer, 0, read)
                    }
                }
                digest.update(0.toByte())
            }
            if (truncated) {
                digest.update("truncated:${relFiles.size}".toByteArray(StandardCharsets.UTF_8))
            }
            return "sha256:" + toLowerHex(digest.digest())
        }

        private fun toLowerHex(bytes: ByteArray): String {
            val hexChars = CharArray(bytes.size * 2)
            val digits = "0123456789abcdef"
            for (i in bytes.indices) {
                val v = bytes[i].toInt() and 0xFF
                hexChars[i * 2] = digits[v ushr 4]
                hexChars[i * 2 + 1] = digits[v and 0x0F]
            }
            return String(hexChars)
        }

        private fun descriptorKey(taskPath: String, descriptor: TestDescriptor): String {
            val idStr = runCatching {
                descriptor.javaClass.getMethod("getId").invoke(descriptor)?.toString()
            }.getOrNull()
            return if (!idStr.isNullOrBlank()) {
                "$taskPath\u0000$idStr"
            } else {
                "$taskPath\u0000${descriptor.className ?: ""}\u0000${descriptor.name}\u0000${descriptor.displayName}"
            }
        }

        internal fun extractForkName(descriptor: TestDescriptor): String? {
            var cur: TestDescriptor? = descriptor
            var compositeChildOfRoot: String? = null
            while (cur != null) {
                val name = cur.name
                val simpleClassName = cur.javaClass.simpleName
                if (name.startsWith("Gradle Test Executor", ignoreCase = true) ||
                    simpleClassName.contains("WorkerTestSuiteDescriptor", ignoreCase = true) ||
                    simpleClassName.contains("Worker", ignoreCase = true)
                ) {
                    return name
                }
                val parent = cur.parent
                if (parent != null && parent.parent == null && cur.isComposite) {
                    compositeChildOfRoot = name
                }
                cur = parent
            }
            return compositeChildOfRoot
        }

        private fun collectThrowables(result: TestResult): List<Throwable> {
            val list = result.exceptions
            if (list.isNotEmpty()) return list
            val single = result.exception
            return if (single != null) listOf(single) else emptyList()
        }

        private fun extractStackFrames(throwable: Throwable?): List<String> {
            if (throwable == null) return emptyList()
            val frames = throwable.stackTrace
            val effective = if (frames.isNotEmpty()) frames else throwable.cause?.stackTrace ?: emptyArray()
            if (effective.isEmpty()) return emptyList()
            val limit = minOf(effective.size, MAX_STACK_FRAMES)
            val out = ArrayList<String>(limit)
            for (i in 0 until limit) {
                out.add(effective[i].toString())
            }
            return out
        }

        private fun extractThrowableChain(roots: List<Throwable>): List<Map<String, Any?>> {
            if (roots.isEmpty()) return emptyList()
            val out = ArrayList<Map<String, Any?>>()
            val seen = Collections.newSetFromMap(IdentityHashMap<Throwable, Boolean>())
            val queue = java.util.ArrayDeque<Throwable>()
            for (root in roots) {
                if (seen.add(root)) queue.addLast(root)
            }
            while (queue.isNotEmpty() && out.size < MAX_EXCEPTION_CHAIN_DEPTH) {
                val t = queue.removeFirst()
                out.add(
                    linkedMapOf(
                        "type" to t.javaClass.name,
                        "message" to t.message?.let { truncate(it, MAX_MESSAGE_LENGTH) }
                    )
                )
                val cause = t.cause
                if (cause != null && seen.add(cause)) {
                    queue.addLast(cause)
                }
            }
            return out
        }

        private fun extractTaskFailureInfo(failures: List<Failure>): Pair<String?, List<Map<String, Any?>>> {
            if (failures.isEmpty()) return null to emptyList()
            val first = failures.first()
            val rawSummary = first.message?.takeIf { it.isNotBlank() }
                ?: firstNonBlankLine(first.description)
            val summary = rawSummary?.let { truncate(it, MAX_MESSAGE_LENGTH) }

            val chain = ArrayList<Map<String, Any?>>()
            val seen = Collections.newSetFromMap(IdentityHashMap<Failure, Boolean>())
            val queue = java.util.ArrayDeque<Failure>()
            for (f in failures) {
                if (seen.add(f)) queue.addLast(f)
            }
            while (queue.isNotEmpty() && chain.size < MAX_EXCEPTION_CHAIN_DEPTH) {
                val f = queue.removeFirst()
                val firstLine = firstNonBlankLine(f.description)
                val type = parseExceptionTypeFromLine(firstLine)
                val msg = (f.message?.takeIf { it.isNotBlank() } ?: firstLine)
                    ?.let { truncate(it, MAX_MESSAGE_LENGTH) }
                chain.add(
                    linkedMapOf(
                        "type" to type,
                        "message" to msg
                    )
                )
                for (c in f.causes) {
                    if (seen.add(c)) queue.addLast(c)
                }
            }
            return summary to chain
        }

        private fun firstNonBlankLine(text: String?): String? {
            if (text.isNullOrBlank()) return null
            for (line in text.lineSequence()) {
                val trimmed = line.trim()
                if (trimmed.isNotEmpty()) return trimmed
            }
            return null
        }

        private fun parseExceptionTypeFromLine(line: String?): String? {
            if (line.isNullOrBlank()) return null
            val candidate = line.substringBefore(':').trim()
            if (candidate.isEmpty() || candidate.contains(' ')) return null
            return if (candidate.endsWith("Exception") ||
                candidate.endsWith("Error") ||
                candidate.endsWith("Throwable")
            ) {
                candidate
            } else {
                null
            }
        }
    }
}

/**
 * Lightweight Gradle plugin applied by `rewind-profile-init.gradle.kts` to attach
 * Tier 0 always-on build profiling without pulling in the rest of `RewindPlugin`.
 */
abstract class RewindProfilePlugin @Inject constructor(
    private val listenerRegistry: BuildEventsListenerRegistry
) : Plugin<Project> {
    override fun apply(project: Project) {
        RewindProfileRegistrar.register(project, listenerRegistry)
    }
}

private class RewindProfileJvmArgsProvider(
    @get:Internal val args: List<String>
) : CommandLineArgumentProvider {
    override fun asArguments(): Iterable<String> = args
}

private class RewindTestProfileAction(
    private val serviceProvider: Provider<RewindProfileBuildService>,
    private val taskPath: String,
    private val tier1EventsPathProvider: Provider<String>?,
    private val tier2SketchPathProvider: Provider<String>?
) : Action<Task> {
    override fun execute(task: Task) {
        try {
            val testTask = task as? Test ?: return
            val service = runCatching { serviceProvider.get() }.getOrNull() ?: return
            val tier1Path = tier1EventsPathProvider?.orNull?.takeIf { it.isNotBlank() }
            val tier2Path = tier2SketchPathProvider?.orNull?.takeIf { it.isNotBlank() }
            deleteIfExistsSilently(tier1Path)
            deleteIfExistsSilently(tier2Path)
            service.recordTestArtifacts(taskPath, tier1Path, tier2Path)
            service.recordTestLaunchSpec(taskPath, testTask)
            if (!service.isEnabled()) return
            val listener = object : TestListener {
                override fun beforeSuite(suite: TestDescriptor) {}

                override fun beforeTest(testDescriptor: TestDescriptor) {
                    service.onTestStart(taskPath, testDescriptor)
                }

                override fun afterTest(testDescriptor: TestDescriptor, result: TestResult) {
                    service.onTestFinish(taskPath, testDescriptor, result)
                }

                override fun afterSuite(suite: TestDescriptor, result: TestResult) {
                    service.onSuiteFinish(taskPath, suite, result)
                    if (suite.parent == null) {
                        runCatching { testTask.removeTestListener(this) }
                    }
                }
            }
            testTask.addTestListener(listener)
        } catch (_: Throwable) {
            runCatching { serviceProvider.get().disableOnError() }
        }
    }

    private fun deleteIfExistsSilently(path: String?) {
        if (path.isNullOrBlank()) return
        runCatching {
            val p = Paths.get(path)
            if (Files.isRegularFile(p)) {
                Files.deleteIfExists(p)
            }
        }
    }
}

internal object RewindProfileRegistrar {
    internal data class ProfileSettings(
        val enabled: Boolean,
        val tier: String,
        val internalFaultTest: String?,
        val jfr: String? = null,
        val sketchSampleRate: String? = null
    )

    internal fun isKillSwitchValue(raw: String?): Boolean {
        val v = raw?.trim() ?: return false
        return v.equals("off", ignoreCase = true) ||
            v.equals("false", ignoreCase = true) ||
            v.equals("0", ignoreCase = true) ||
            v.equals("disabled", ignoreCase = true)
    }

    private fun normalizeTier(raw: String?): String {
        val v = raw?.trim()?.lowercase() ?: return "tier0"
        return when (v) {
            "tier0", "tier1", "tier2" -> v
            else -> "tier0"
        }
    }

    private fun isTierValue(raw: String): Boolean {
        val v = raw.trim().lowercase()
        return v == "tier0" || v == "tier1" || v == "tier2"
    }

    internal fun resolveProfileSettings(project: Project): ProfileSettings {
        val providers = project.providers
        val startSysProps = runCatching { project.gradle.startParameter.systemPropertiesArgs }.getOrDefault(emptyMap())
        val startProjProps = runCatching { project.gradle.startParameter.projectProperties }.getOrDefault(emptyMap())

        val gradleProfileProp = (providers.gradleProperty("rewind.profile").orNull
            ?: startProjProps["rewind.profile"])?.trim()?.takeIf { it.isNotEmpty() }
        val cliSysProfileProp = startSysProps["rewind.profile"]?.trim()?.takeIf { it.isNotEmpty() }
        val envProfileProp = providers.environmentVariable("REWIND_PROFILE").orNull?.trim()?.takeIf { it.isNotEmpty() }
        val sysProfileProp = providers.systemProperty("rewind.profile").orNull?.trim()?.takeIf { it.isNotEmpty() }
        val profileProp = gradleProfileProp ?: cliSysProfileProp ?: envProfileProp ?: sysProfileProp

        if (profileProp != null && isKillSwitchValue(profileProp)) {
            return ProfileSettings(enabled = false, tier = "tier0", internalFaultTest = null)
        }

        val gradleTierProp = (providers.gradleProperty("rewind.profileTier").orNull
            ?: startProjProps["rewind.profileTier"])?.trim()?.takeIf { it.isNotEmpty() }
        val cliSysTierProp = startSysProps["rewind.profileTier"]?.trim()?.takeIf { it.isNotEmpty() }
        val envTierProp = providers.environmentVariable("REWIND_PROFILE_TIER").orNull?.trim()?.takeIf { it.isNotEmpty() }
        val sysTierProp = providers.systemProperty("rewind.profileTier").orNull?.trim()?.takeIf { it.isNotEmpty() }

        val tierProp = gradleTierProp
            ?: cliSysTierProp
            ?: gradleProfileProp?.takeIf { isTierValue(it) }
            ?: cliSysProfileProp?.takeIf { isTierValue(it) }
            ?: envTierProp
            ?: envProfileProp?.takeIf { isTierValue(it) }
            ?: sysTierProp
            ?: sysProfileProp?.takeIf { isTierValue(it) }

        val tier = normalizeTier(tierProp)
        val faultTest = providers.gradleProperty("rewind.profileInternalFaultTest").orNull?.trim()
            ?.takeIf { it.isNotEmpty() }
            ?: providers.systemProperty("rewind.profileInternalFaultTest").orNull?.trim()?.takeIf { it.isNotEmpty() }
            ?: providers.gradleProperty("rewind.internalFaultTest").orNull?.trim()?.takeIf { it.isNotEmpty() }
            ?: providers.systemProperty("rewind.internalFaultTest").orNull?.trim()?.takeIf { it.isNotEmpty() }

        val jfr = (providers.gradleProperty("rewind.profile.jfr").orNull
            ?: startProjProps["rewind.profile.jfr"]
            ?: startSysProps["rewind.profile.jfr"]
            ?: providers.systemProperty("rewind.profile.jfr").orNull
            ?: providers.environmentVariable("REWIND_PROFILE_JFR").orNull)
            ?.trim()?.takeIf { it.isNotEmpty() }

        val sketchSampleRate = (providers.gradleProperty("rewind.sketchSampleRate").orNull
            ?: startProjProps["rewind.sketchSampleRate"]
            ?: startSysProps["rewind.sketchSampleRate"]
            ?: providers.systemProperty("rewind.sketchSampleRate").orNull
            ?: providers.environmentVariable("REWIND_SKETCH_SAMPLE_RATE").orNull)
            ?.trim()?.takeIf { it.isNotEmpty() }

        return ProfileSettings(
            enabled = true,
            tier = tier,
            internalFaultTest = faultTest,
            jfr = jfr,
            sketchSampleRate = sketchSampleRate
        )
    }

    private fun hasRewindAgentConfigured(testTask: Test): Boolean {
        val hasJvmArg = testTask.jvmArgs.orEmpty().any { isRewindAgentOrActiveArg(it) }
        if (hasJvmArg) return true
        val activeProp = testTask.systemProperties["rewind.active"]?.toString()?.trim()
        if (activeProp.equals("true", ignoreCase = true)) return true
        return runCatching {
            testTask.jvmArgumentProviders.any { provider ->
                provider !is RewindProfileJvmArgsProvider &&
                    provider.asArguments().any { isRewindAgentOrActiveArg(it) }
            }
        }.getOrDefault(false)
    }

    private fun isRewindAgentOrActiveArg(arg: String): Boolean {
        val trimmed = arg.trim()
        if (trimmed.startsWith("-javaagent:") && trimmed.contains("rewind-agent")) {
            return true
        }
        return trimmed.equals("-Drewind.active=true", ignoreCase = true)
    }

    private fun hasSystemPropConfigured(testTask: Test, key: String): Boolean {
        if (testTask.systemProperties.containsKey(key)) return true
        val prefix = "-D$key="
        return testTask.jvmArgs.orEmpty().any { it.startsWith(prefix) }
    }

    private fun buildProfileJvmArgs(
        tier: String,
        agentJarPath: String,
        eventsOutPath: String,
        sketchOutPath: String,
        jfr: String?,
        sketchSampleRate: String?,
        testTask: Test
    ): List<String> {
        val args = ArrayList<String>(6)
        when (tier) {
            "tier1" -> {
                args.add("-javaagent:$agentJarPath=mode=profile,tier=tier1,eventsOut=$eventsOutPath")
                args.add("-Drewind.profile=tier1")
            }
            "tier2" -> {
                args.add("-javaagent:$agentJarPath=mode=profile,tier=tier2,eventsOut=$eventsOutPath,sketchOut=$sketchOutPath")
                args.add("-Drewind.profile=tier2")
                if (!sketchSampleRate.isNullOrBlank() && !hasSystemPropConfigured(testTask, "rewind.sketchSampleRate")) {
                    args.add("-Drewind.sketchSampleRate=$sketchSampleRate")
                }
            }
        }
        if (!jfr.isNullOrBlank() && !hasSystemPropConfigured(testTask, "rewind.profile.jfr")) {
            args.add("-Drewind.profile.jfr=$jfr")
        }
        if (!hasSystemPropConfigured(testTask, "junit.jupiter.extensions.autodetection.enabled")) {
            args.add("-Djunit.jupiter.extensions.autodetection.enabled=true")
        }
        return args
    }

    fun register(project: Project, listenerRegistry: BuildEventsListenerRegistry) {
        val settings = resolveProfileSettings(project)
        if (!settings.enabled) return

        // Cross-classloader guard: avoid clash if initscript and project plugin load from distinct classloaders.
        val existing = project.gradle.sharedServices.registrations.findByName(RewindProfileBuildService.SERVICE_NAME)
        if (existing != null && existing.parameters !is RewindProfileBuildService.Params) {
            return
        }

        val rootDirProp: Directory = if (project.path == ":") {
            project.layout.projectDirectory
        } else {
            runCatching { project.isolated.rootProject.projectDirectory }
                .getOrElse { project.rootProject.layout.projectDirectory }
        }
        val requestedTasks = project.gradle.startParameter.taskNames.toList()
        val buildStartEpochMs = System.currentTimeMillis()

        val serviceProvider = project.gradle.sharedServices.registerIfAbsent(
            RewindProfileBuildService.SERVICE_NAME,
            RewindProfileBuildService::class.java
        ) {
            if (project.path == ":") {
                parameters.capsuleFile.set(project.layout.buildDirectory.file("reports/rewind/capsule-v1.json"))
            } else {
                parameters.capsuleFile.set(rootDirProp.file("build/reports/rewind/capsule-v1.json"))
            }
            parameters.rootDir.set(rootDirProp)
            parameters.profileEnabled.set(settings.enabled)
            parameters.profileTier.set(settings.tier)
            parameters.requestedTasks.set(requestedTasks)
            parameters.buildStartEpochMs.set(buildStartEpochMs)
            if (settings.internalFaultTest != null) {
                parameters.internalFaultTest.set(settings.internalFaultTest)
            }
        }

        if (existing == null) {
            listenerRegistry.onTaskCompletion(serviceProvider)
        }

        val isTier1Or2 = settings.tier == "tier1" || settings.tier == "tier2"

        project.tasks.withType(Test::class.java).configureEach {
            val testTask = this
            val extra = testTask.extensions.extraProperties
            if (extra.has("rewind.profileAttached")) return@configureEach
            extra.set("rewind.profileAttached", true)
            testTask.usesService(serviceProvider)

            val taskPath = testTask.path
            val suffix = if (taskPath == ":test") "" else "-" + RewindPlugin.sanitizeTaskPathForFile(taskPath)
            val tier1RelPath = "reports/rewind/tier1-events$suffix.json"
            val tier2RelPath = "reports/rewind/tier2-sketch$suffix.json"

            val tier1PathProvider: Provider<String>? = if (isTier1Or2) {
                if (project.path == ":") {
                    project.layout.buildDirectory.file(tier1RelPath).map { it.asFile.absolutePath }
                } else {
                    project.objects.property(String::class.java)
                        .value(rootDirProp.file("build/$tier1RelPath").asFile.absolutePath)
                }
            } else {
                null
            }
            val tier2PathProvider: Provider<String>? = if (settings.tier == "tier2") {
                if (project.path == ":") {
                    project.layout.buildDirectory.file(tier2RelPath).map { it.asFile.absolutePath }
                } else {
                    project.objects.property(String::class.java)
                        .value(rootDirProp.file("build/$tier2RelPath").asFile.absolutePath)
                }
            } else {
                null
            }

            testTask.doFirst(
                RewindTestProfileAction(
                    serviceProvider = serviceProvider,
                    taskPath = taskPath,
                    tier1EventsPathProvider = tier1PathProvider,
                    tier2SketchPathProvider = tier2PathProvider
                )
            )
        }

        if (isTier1Or2) {
            val attachAction: (Project) -> Unit = { evaluatedProject ->
                if (!RewindPlugin.isRewindEnabled(evaluatedProject)) {
                    evaluatedProject.tasks.withType(Test::class.java).configureEach {
                        val testTask = this
                        val extra = testTask.extensions.extraProperties
                        if (extra.has("rewind.profileTierAgentAttached")) return@configureEach
                        if (hasRewindAgentConfigured(testTask)) return@configureEach
                        extra.set("rewind.profileTierAgentAttached", true)

                        val ext = evaluatedProject.extensions.findByType(RewindExtension::class.java)
                        val agentJar = RewindPlugin.resolveAgentJar(evaluatedProject, ext)
                        val junitJar = RewindPlugin.resolveJunitJar(evaluatedProject)

                        val cp = testTask.classpath
                        if (cp is org.gradle.api.file.ConfigurableFileCollection) {
                            cp.from(junitJar)
                        } else {
                            testTask.classpath = cp + evaluatedProject.files(junitJar)
                        }

                        val taskPath = testTask.path
                        val suffix = if (taskPath == ":test") "" else "-" + RewindPlugin.sanitizeTaskPathForFile(taskPath)
                        val tier1RelPath = "reports/rewind/tier1-events$suffix.json"
                        val tier2RelPath = "reports/rewind/tier2-sketch$suffix.json"
                        val eventsOutFile = if (evaluatedProject.path == ":") {
                            evaluatedProject.layout.buildDirectory.file(tier1RelPath).get().asFile
                        } else {
                            rootDirProp.file("build/$tier1RelPath").asFile
                        }
                        val sketchOutFile = if (evaluatedProject.path == ":") {
                            evaluatedProject.layout.buildDirectory.file(tier2RelPath).get().asFile
                        } else {
                            rootDirProp.file("build/$tier2RelPath").asFile
                        }

                        val args = buildProfileJvmArgs(
                            tier = settings.tier,
                            agentJarPath = agentJar.absolutePath,
                            eventsOutPath = eventsOutFile.absolutePath,
                            sketchOutPath = sketchOutFile.absolutePath,
                            jfr = settings.jfr,
                            sketchSampleRate = settings.sketchSampleRate,
                            testTask = testTask
                        )
                        testTask.jvmArgumentProviders.add(RewindProfileJvmArgsProvider(args))
                    }
                }
            }
            if (project.state.executed) {
                attachAction(project)
            } else {
                project.afterEvaluate { attachAction(this) }
            }
        }
    }
}
