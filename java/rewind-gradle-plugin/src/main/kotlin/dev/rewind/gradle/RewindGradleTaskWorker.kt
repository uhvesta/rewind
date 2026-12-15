package dev.rewind.gradle

import org.gradle.api.Action
import org.gradle.api.GradleException
import org.gradle.api.Task
import org.gradle.api.file.DirectoryProperty
import org.gradle.api.provider.Provider
import org.gradle.api.services.BuildService
import org.gradle.api.services.BuildServiceParameters
import org.gradle.api.tasks.JavaExec
import org.gradle.api.tasks.TaskAction
import org.gradle.api.tasks.compile.JavaCompile
import org.gradle.api.tasks.testing.Test
import org.gradle.tooling.Failure
import org.gradle.tooling.events.FinishEvent
import org.gradle.tooling.events.OperationCompletionListener
import org.gradle.tooling.events.task.TaskFailureResult
import org.gradle.tooling.events.task.TaskFinishEvent
import org.gradle.workers.WorkAction
import java.io.BufferedReader
import java.io.ByteArrayInputStream
import java.io.ByteArrayOutputStream
import java.io.File
import java.io.InputStreamReader
import java.io.OutputStreamWriter
import java.io.PrintStream
import java.io.PrintWriter
import java.lang.reflect.InvocationTargetException
import java.lang.reflect.Method
import java.lang.reflect.Modifier
import java.net.URLClassLoader
import java.nio.charset.Charset
import java.nio.charset.StandardCharsets
import java.nio.file.AtomicMoveNotSupportedException
import java.nio.file.Files
import java.nio.file.LinkOption
import java.nio.file.Path
import java.nio.file.Paths
import java.nio.file.StandardCopyOption
import java.util.Collections
import java.util.IdentityHashMap
import java.util.Locale
import java.util.concurrent.ConcurrentHashMap
import javax.tools.Diagnostic
import javax.tools.DiagnosticCollector
import javax.tools.JavaFileObject
import javax.tools.StandardLocation
import javax.tools.ToolProvider

/**
 * Isolated non-test Gradle task bundle capture and `<160 ms` persistent warm-JVM replay worker.
 *
 * Supports `JavaCompile` (in-process `javax.tools.ToolProvider`), `JavaExec` (in-process
 * `URLClassLoader` or forked `ProcessBuilder`), and custom `@TaskAction` / `WorkAction` tasks,
 * plus an NDJSON stdio server mode (`serve`) for persistent warm-JVM reuse.
 */
object RewindGradleTaskWorker {

    const val BUNDLE_SCHEMA_VERSION = "rewind-task-bundle/v1"
    const val KIND_JAVA_COMPILE = "java_compile"
    const val KIND_JAVA_EXEC = "java_exec"
    const val KIND_CUSTOM_TASK_ACTION = "custom_task_action"

    const val REDACTED_PLACEHOLDER = "[REDACTED]"

    private val SENSITIVE_KEY_TOKENS = listOf(
        "token",
        "secret",
        "password",
        "passwd",
        "pwd",
        "key",
        "credential",
        "auth"
    )

    private val URL_USERINFO_REGEX = Regex("([a-zA-Z][a-zA-Z0-9+.-]*://)([^/@\\s:]+:[^/@\\s]+)@")
    private val UNCAUGHT_JVM_EXCEPTION_REGEX =
        Regex("""^Exception in thread "[^"]+" ([^\s:]+)(?::\s*(.*))?$""")

    data class ReplayResult(
        val ok: Boolean,
        val status: String,
        val exitCode: Int,
        val durationMs: Long,
        val failureClass: String? = null,
        val failureMessage: String? = null
    ) {
        fun toCompactJson(): String {
            val sb = StringBuilder(160)
            sb.append('{')
            sb.append("\"ok\":").append(ok)
            sb.append(",\"status\":").append(RewindJson.quote(status))
            sb.append(",\"exitCode\":").append(exitCode)
            sb.append(",\"durationMs\":").append(durationMs)
            sb.append(",\"failureClass\":").append(failureClass?.let { RewindJson.quote(it) } ?: "null")
            sb.append(",\"failureMessage\":").append(failureMessage?.let { RewindJson.quote(it) } ?: "null")
            sb.append('}')
            return sb.toString()
        }
    }

    /**
     * Captures a self-contained replay bundle for non-`Test` [task] into [bundleDir].
     * Returns `null` when [task] is a `Test` task.
     */
    fun captureTaskBundle(task: Task, bundleDir: File, failure: Throwable? = null): File? {
        if (task is Test) return null
        val slug = RewindPlugin.sanitizeTaskPathForFile(task.path)
        if (!bundleDir.exists()) {
            bundleDir.mkdirs()
        }
        val projectDirPath = runCatching { task.project.projectDir.absolutePath }.getOrNull()
        val (payload, argfileContent) = buildTaskBundlePayload(
            task = task,
            bundleDir = bundleDir,
            projectDirPath = projectDirPath,
            failure = failure
        ) ?: return null

        if (argfileContent != null) {
            atomicWriteText(File(bundleDir, "$slug.argfile"), argfileContent)
        }
        val bundleFile = File(bundleDir, "$slug.json")
        atomicWriteText(bundleFile, RewindJson.write(payload))
        return bundleFile
    }

    internal fun buildTaskBundlePayload(
        task: Task,
        bundleDir: File,
        projectDirPath: String?,
        failure: Throwable?
    ): Pair<Map<String, Any?>, String?>? {
        if (task is Test) return null
        val slug = RewindPlugin.sanitizeTaskPathForFile(task.path)
        val unwrapped = unwrapFailure(failure)
        val outputFiles = runCatching {
            task.outputs.files.files.map { it.absolutePath }.sorted()
        }.getOrDefault(emptyList())
        val defaultOutputDirs = runCatching {
            task.outputs.files.files.filter { it.isDirectory }.map { it.absolutePath }.sorted()
        }.getOrDefault(emptyList())

        val payload = LinkedHashMap<String, Any?>()
        payload["schemaVersion"] = BUNDLE_SCHEMA_VERSION

        var argfileContent: String? = null
        when (task) {
            is JavaCompile -> {
                val destinationDir = runCatching { task.destinationDirectory.asFile.orNull?.absolutePath }.getOrNull()
                val classpath = runCatching { task.classpath.files.map { it.absolutePath } }.getOrDefault(emptyList())
                val sourceFiles = runCatching {
                    task.source.files.filter { it.isFile && it.name.endsWith(".java") }.map { it.absolutePath }.sorted()
                }.getOrDefault(emptyList())
                val compilerArgs = runCatching { task.options.allCompilerArgs.toList() }.getOrDefault(emptyList())
                val encoding = runCatching { task.options.encoding }.getOrNull()
                val release = runCatching { task.options.release.orNull }.getOrNull()
                val sourceCompat = runCatching { task.sourceCompatibility }.getOrNull()
                val targetCompat = runCatching { task.targetCompatibility }.getOrNull()
                val argfile = File(bundleDir, "$slug.argfile")

                argfileContent = formatJavaCompileArgfile(
                    destinationDir = destinationDir,
                    classpath = classpath,
                    compilerArgs = compilerArgs,
                    sourceFiles = sourceFiles,
                    release = release,
                    encoding = encoding,
                    sourceCompatibility = sourceCompat,
                    targetCompatibility = targetCompat
                )

                payload["bundleKind"] = KIND_JAVA_COMPILE
                payload["taskPath"] = task.path
                payload["taskName"] = task.name
                payload["taskClass"] = task.javaClass.name
                payload["projectDir"] = projectDirPath
                payload["workingDir"] = projectDirPath
                payload["outputDirs"] = listOfNotNull(destinationDir)
                payload["outputFiles"] = outputFiles
                payload["destinationDir"] = destinationDir
                payload["classpath"] = classpath
                payload["sourceFiles"] = sourceFiles
                payload["compilerArgs"] = compilerArgs
                payload["encoding"] = encoding
                payload["release"] = release
                payload["sourceCompatibility"] = sourceCompat
                payload["targetCompatibility"] = targetCompat
                payload["argfilePath"] = argfile.absolutePath
            }

            is JavaExec -> {
                val mainClass = runCatching { task.mainClass.orNull }.getOrNull()
                val args = runCatching { task.args.orEmpty().toList() }.getOrDefault(emptyList())
                val allArgs = runCatching { task.allJvmArgs.orEmpty().toList() }
                    .getOrElse { runCatching { task.jvmArgs.orEmpty().toList() }.getOrDefault(emptyList()) }
                    .map { redactSensitiveJvmArg(it) }
                val explicitJvmArgs = runCatching { task.jvmArgs.orEmpty().toList() }
                    .getOrDefault(emptyList())
                    .map { redactSensitiveJvmArg(it) }
                val minHeapArg = runCatching { task.minHeapSize }
                    .getOrNull()
                    ?.trim()
                    ?.takeIf { it.isNotEmpty() }
                    ?.let { if (it.startsWith("-Xms")) it else "-Xms$it" }
                val maxHeapArg = runCatching { task.maxHeapSize }
                    .getOrNull()
                    ?.trim()
                    ?.takeIf { it.isNotEmpty() }
                    ?.let { if (it.startsWith("-Xmx")) it else "-Xmx$it" }
                val jvmArgs = ArrayList<String>().apply {
                    if (minHeapArg != null && allArgs.none { it.startsWith("-Xms") }) {
                        add(minHeapArg)
                    }
                    if (maxHeapArg != null && allArgs.none { it.startsWith("-Xmx") }) {
                        add(maxHeapArg)
                    }
                    addAll(allArgs)
                    val present = this.toHashSet()
                    for (arg in explicitJvmArgs) {
                        if (arg !in present) {
                            add(arg)
                            present.add(arg)
                        }
                    }
                }
                val classpath = runCatching { task.classpath.files.map { it.absolutePath } }.getOrDefault(emptyList())
                val workingDir = runCatching { task.workingDir.absolutePath }.getOrNull() ?: projectDirPath
                val executable = runCatching { task.executable }.getOrNull()
                val environment = runCatching {
                    val out = LinkedHashMap<String, String>()
                    for ((k, v) in task.environment) {
                        if (v != null && !isSensitiveEnvKey(k)) {
                            out[k] = scrubUrlUserinfo(v.toString())
                        }
                    }
                    out
                }.getOrNull()
                val systemProperties = runCatching {
                    val out = LinkedHashMap<String, String>()
                    for ((k, v) in task.systemProperties) {
                        if (v != null) {
                            out[k] = redactSystemPropertyValue(k, v.toString())
                        }
                    }
                    out
                }.getOrDefault(emptyMap())

                payload["bundleKind"] = KIND_JAVA_EXEC
                payload["taskPath"] = task.path
                payload["taskName"] = task.name
                payload["taskClass"] = task.javaClass.name
                payload["projectDir"] = projectDirPath
                payload["workingDir"] = workingDir
                payload["outputDirs"] = defaultOutputDirs
                payload["outputFiles"] = outputFiles
                payload["mainClass"] = mainClass
                payload["args"] = args
                payload["jvmArgs"] = jvmArgs
                payload["classpath"] = classpath
                payload["executable"] = executable
                payload["environment"] = environment
                payload["systemProperties"] = systemProperties
            }

            else -> {
                val taskActionMethod = findTaskActionMethod(task.javaClass)
                val targetClass = taskActionMethod?.declaringClass ?: unwrapDecoratedClass(task.javaClass)
                val workActionClass = findWorkActionClass(task)
                val actionClasspath = collectActionClasspath(targetClass)
                val inputProperties = runCatching {
                    val out = LinkedHashMap<String, String>()
                    for ((k, v) in task.inputs.properties) {
                        if (v != null) {
                            out[k] = redactSystemPropertyValue(k, v.toString())
                        }
                    }
                    out
                }.getOrDefault(emptyMap())
                val inputFiles = runCatching {
                    task.inputs.files.files.map { it.absolutePath }.sorted()
                }.getOrDefault(emptyList())

                payload["bundleKind"] = KIND_CUSTOM_TASK_ACTION
                payload["taskPath"] = task.path
                payload["taskName"] = task.name
                payload["taskClass"] = task.javaClass.name
                payload["projectDir"] = projectDirPath
                payload["workingDir"] = projectDirPath
                payload["outputDirs"] = defaultOutputDirs
                payload["outputFiles"] = outputFiles
                payload["actionClass"] = targetClass.name
                payload["actionMethod"] = taskActionMethod?.name
                payload["workActionClass"] = workActionClass
                payload["actionClasspath"] = actionClasspath
                payload["inputProperties"] = inputProperties
                payload["inputFiles"] = inputFiles
            }
        }

        payload["failureClass"] = unwrapped?.javaClass?.name
        payload["failureMessage"] = unwrapped?.let { it.message ?: it.toString() }
        payload["capturedAtEpochMs"] = System.currentTimeMillis()
        return payload to argfileContent
    }

    fun writeJavaCompileBundle(
        bundleFile: File,
        taskPath: String,
        projectDir: File,
        destinationDir: File,
        classpath: List<String>,
        sourceFiles: List<String>,
        compilerArgs: List<String> = emptyList(),
        release: Int? = null,
        encoding: String? = null,
        sourceCompatibility: String? = null,
        targetCompatibility: String? = null
    ): File {
        bundleFile.parentFile?.mkdirs()
        val argfile = File(bundleFile.parentFile, "${bundleFile.nameWithoutExtension}.argfile")
        val argfileContent = formatJavaCompileArgfile(
            destinationDir = destinationDir.absolutePath,
            classpath = classpath,
            compilerArgs = compilerArgs,
            sourceFiles = sourceFiles,
            release = release,
            encoding = encoding,
            sourceCompatibility = sourceCompatibility,
            targetCompatibility = targetCompatibility
        )
        atomicWriteText(argfile, argfileContent)

        val payload = linkedMapOf<String, Any?>(
            "schemaVersion" to BUNDLE_SCHEMA_VERSION,
            "bundleKind" to KIND_JAVA_COMPILE,
            "taskPath" to taskPath,
            "taskName" to taskPath.substringAfterLast(':').ifEmpty { taskPath },
            "taskClass" to JavaCompile::class.java.name,
            "projectDir" to projectDir.absolutePath,
            "workingDir" to projectDir.absolutePath,
            "outputDirs" to listOf(destinationDir.absolutePath),
            "outputFiles" to emptyList<String>(),
            "destinationDir" to destinationDir.absolutePath,
            "classpath" to classpath,
            "sourceFiles" to sourceFiles,
            "compilerArgs" to compilerArgs,
            "encoding" to encoding,
            "release" to release,
            "sourceCompatibility" to sourceCompatibility,
            "targetCompatibility" to targetCompatibility,
            "argfilePath" to argfile.absolutePath,
            "failureClass" to null,
            "failureMessage" to null,
            "capturedAtEpochMs" to System.currentTimeMillis()
        )
        atomicWriteText(bundleFile, RewindJson.write(payload))
        return bundleFile
    }

    fun writeJavaExecBundle(
        bundleFile: File,
        taskPath: String,
        projectDir: File,
        workingDir: File,
        mainClass: String,
        args: List<String>,
        classpath: List<String>,
        environment: Map<String, String>? = null,
        systemProperties: Map<String, String> = emptyMap(),
        outputDirs: List<String> = emptyList(),
        jvmArgs: List<String> = emptyList()
    ): File {
        bundleFile.parentFile?.mkdirs()
        val redactedJvmArgs = jvmArgs.map { redactSensitiveJvmArg(it) }
        val filteredEnvironment = environment?.let { env ->
            LinkedHashMap<String, String>().apply {
                for ((k, v) in env) {
                    if (!isSensitiveEnvKey(k)) {
                        put(k, scrubUrlUserinfo(v))
                    }
                }
            }
        }
        val redactedSystemProperties = LinkedHashMap<String, String>().apply {
            for ((k, v) in systemProperties) {
                put(k, redactSystemPropertyValue(k, v))
            }
        }
        val payload = linkedMapOf<String, Any?>(
            "schemaVersion" to BUNDLE_SCHEMA_VERSION,
            "bundleKind" to KIND_JAVA_EXEC,
            "taskPath" to taskPath,
            "taskName" to taskPath.substringAfterLast(':').ifEmpty { taskPath },
            "taskClass" to JavaExec::class.java.name,
            "projectDir" to projectDir.absolutePath,
            "workingDir" to workingDir.absolutePath,
            "outputDirs" to outputDirs,
            "outputFiles" to emptyList<String>(),
            "mainClass" to mainClass,
            "args" to args,
            "jvmArgs" to redactedJvmArgs,
            "classpath" to classpath,
            "executable" to null,
            "environment" to filteredEnvironment,
            "systemProperties" to redactedSystemProperties,
            "failureClass" to null,
            "failureMessage" to null,
            "capturedAtEpochMs" to System.currentTimeMillis()
        )
        atomicWriteText(bundleFile, RewindJson.write(payload))
        return bundleFile
    }

    fun writeCustomActionBundle(
        bundleFile: File,
        taskPath: String,
        projectDir: File,
        actionClass: String,
        actionMethod: String,
        actionClasspath: List<String>,
        inputProperties: Map<String, String> = emptyMap(),
        outputDirs: List<String> = emptyList()
    ): File {
        bundleFile.parentFile?.mkdirs()
        val redactedInputProperties = LinkedHashMap<String, String>().apply {
            for ((k, v) in inputProperties) {
                put(k, redactSystemPropertyValue(k, v))
            }
        }
        val payload = linkedMapOf<String, Any?>(
            "schemaVersion" to BUNDLE_SCHEMA_VERSION,
            "bundleKind" to KIND_CUSTOM_TASK_ACTION,
            "taskPath" to taskPath,
            "taskName" to taskPath.substringAfterLast(':').ifEmpty { taskPath },
            "taskClass" to actionClass,
            "projectDir" to projectDir.absolutePath,
            "workingDir" to projectDir.absolutePath,
            "outputDirs" to outputDirs,
            "outputFiles" to emptyList<String>(),
            "actionClass" to actionClass,
            "actionMethod" to actionMethod,
            "workActionClass" to null,
            "actionClasspath" to actionClasspath,
            "inputProperties" to redactedInputProperties,
            "inputFiles" to emptyList<String>(),
            "failureClass" to null,
            "failureMessage" to null,
            "capturedAtEpochMs" to System.currentTimeMillis()
        )
        atomicWriteText(bundleFile, RewindJson.write(payload))
        return bundleFile
    }

    /**
     * Safely clears and recreates declared [outputDirs], refusing to touch blank paths,
     * filesystem roots, missing/blank [projectDir], [projectDir] itself, the worker's CWD,
     * any ancestor of [projectDir] or the worker's CWD, or paths that traverse symlinks
     * outside [projectDir] / under [projectDir]. If an output dir itself is a symlink,
     * only the symlink itself is removed (or refused) without deleting its target.
     */
    fun resetOutputDirs(outputDirs: List<String>, projectDir: String?) {
        if (projectDir.isNullOrBlank()) return
        val projectFile = File(projectDir)
        val projectPath = normalizePath(projectFile)
        if (!Files.isDirectory(projectPath)) return
        val projectRaw = projectFile.toPath().toAbsolutePath().normalize()
        val projectCanonFile = projectPath.toFile()

        val cwdFile = File(".")
        val cwdRaw = cwdFile.toPath().toAbsolutePath().normalize()
        val cwdPath = normalizePath(cwdFile)

        for (rawDir in outputDirs) {
            if (rawDir.isEmpty()) continue
            val rawFile = File(rawDir).let { f ->
                if (f.isAbsolute) f else File(projectCanonFile, rawDir)
            }
            val rawPath = rawFile.toPath().toAbsolutePath()
            if (rawPath.nameCount == 0 || rawPath.parent == null) continue

            val (safeRawPath, underProjectRoot) = resolveUnfollowedOutputPath(rawPath, projectRaw, projectPath)
                ?: continue
            if (!underProjectRoot) continue
            if (safeRawPath.nameCount == 0 || safeRawPath.parent == null) continue
            if (projectRaw.startsWith(safeRawPath) ||
                projectPath.startsWith(safeRawPath) ||
                cwdRaw.startsWith(safeRawPath) ||
                cwdPath.startsWith(safeRawPath)
            ) {
                // Refuses raw/canonical projectDir, worker CWD, and any ancestor of either
                continue
            }

            if (Files.isSymbolicLink(safeRawPath)) {
                val symTargetCanon = normalizePath(safeRawPath.toFile())
                if (symTargetCanon.nameCount == 0 ||
                    symTargetCanon.parent == null ||
                    projectPath.startsWith(symTargetCanon) ||
                    cwdPath.startsWith(symTargetCanon)
                ) {
                    continue
                }
                Files.deleteIfExists(safeRawPath)
                Files.createDirectories(safeRawPath)
                continue
            }

            val normDir = normalizePath(safeRawPath.toFile())
            if (normDir.nameCount == 0 || normDir.parent == null) continue
            if (projectPath.startsWith(normDir) ||
                cwdPath.startsWith(normDir) ||
                !normDir.startsWith(projectPath)
            ) {
                // Refuses projectDir, worker CWD, any ancestor of either, and paths outside canonical projectDir
                continue
            }
            if (Files.isDirectory(safeRawPath, LinkOption.NOFOLLOW_LINKS)) {
                Files.list(safeRawPath).use { children ->
                    children.forEach { child -> deleteRecursivelySafe(child) }
                }
            } else if (Files.exists(safeRawPath, LinkOption.NOFOLLOW_LINKS)) {
                Files.deleteIfExists(safeRawPath)
                Files.createDirectories(safeRawPath)
            } else {
                Files.createDirectories(safeRawPath)
            }
        }
    }

    private fun isKnownSystemSymlinkPrefix(path: Path): Boolean {
        if (!Files.isSymbolicLink(path)) return false
        val osName = System.getProperty("os.name").orEmpty().lowercase(Locale.ROOT)
        if (!osName.contains("mac") && !osName.contains("darwin")) return false
        val rawStr = path.toAbsolutePath().toString()
        return rawStr == "/var" || rawStr == "/tmp" || rawStr == "/etc"
    }

    private fun isAllowedAncestorSymlink(path: Path, projectRaw: Path?, projectCanon: Path?): Boolean {
        if (projectRaw != null && path != projectRaw && projectRaw.startsWith(path)) return true
        if (projectCanon != null && path != projectCanon && projectCanon.startsWith(path)) return true
        return isKnownSystemSymlinkPrefix(path)
    }

    private fun resolveUnfollowedOutputPath(
        rawPath: Path,
        projectRaw: Path?,
        projectCanon: Path?
    ): Pair<Path, Boolean>? {
        val root = rawPath.root ?: return null
        val parts = mutableListOf<String>()
        for (i in 0 until rawPath.nameCount) {
            val part = rawPath.getName(i).toString()
            if (part.isNotEmpty() && part != ".") {
                parts.add(part)
            }
        }
        if (parts.isEmpty()) return null

        var cur = root
        var underProjectRoot = false
        for (i in parts.indices) {
            val part = parts[i]
            val isLast = (i == parts.lastIndex)
            if (part == "..") {
                if (Files.isSymbolicLink(cur)) {
                    return null
                }
                if (underProjectRoot && ((projectRaw != null && cur == projectRaw) ||
                        (projectCanon != null && normalizePath(cur.toFile()) == projectCanon))) {
                    return null
                }
                val parent = cur.parent ?: return null
                cur = parent
                continue
            }

            cur = cur.resolve(part)
            val matchesRawProject = projectRaw != null && cur == projectRaw
            val matchesCanonProject = !underProjectRoot && projectCanon != null && normalizePath(cur.toFile()) == projectCanon
            if (!underProjectRoot && (matchesRawProject || matchesCanonProject)) {
                if (!matchesRawProject && Files.isSymbolicLink(cur)) {
                    // External symlink pointing to projectDir itself
                    return null
                }
                if (matchesRawProject && projectCanon != null) {
                    cur = projectCanon
                }
                underProjectRoot = true
                if (isLast) {
                    // Output dir IS the project root
                    return null
                }
                continue
            }

            if (!isLast && Files.isSymbolicLink(cur)) {
                if (underProjectRoot || !isAllowedAncestorSymlink(cur, projectRaw, projectCanon)) {
                    return null
                }
            }
        }
        if (!underProjectRoot) return null
        return cur to true
    }

    private fun isSupportedBundleKind(bundleKind: String): Boolean =
        bundleKind == KIND_JAVA_COMPILE ||
            bundleKind == KIND_JAVA_EXEC ||
            bundleKind == KIND_CUSTOM_TASK_ACTION

    fun replayBundle(
        bundleFile: File,
        resetOutputs: Boolean = true,
        overrideArgs: List<String>? = null,
        overrideEnv: Map<String, String>? = null,
        fork: Boolean = true
    ): ReplayResult {
        val startNs = System.nanoTime()
        fun elapsedMs(): Long = ((System.nanoTime() - startNs) / 1_000_000L).coerceAtLeast(0L)

        if (!bundleFile.isFile) {
            return ReplayResult(
                ok = false,
                status = "error",
                exitCode = 2,
                durationMs = elapsedMs(),
                failureClass = "java.io.FileNotFoundException",
                failureMessage = "Bundle file not found: ${bundleFile.absolutePath}"
            )
        }

        val obj = try {
            RewindJson.asObject(RewindJson.parse(bundleFile.readText(StandardCharsets.UTF_8)))
        } catch (t: Throwable) {
            return ReplayResult(
                ok = false,
                status = "error",
                exitCode = 2,
                durationMs = elapsedMs(),
                failureClass = t.javaClass.name,
                failureMessage = t.message ?: t.toString()
            )
        }

        val bundleKind = RewindJson.asString(obj["bundleKind"]).orEmpty()
        if (!isSupportedBundleKind(bundleKind)) {
            return ReplayResult(
                ok = false,
                status = "error",
                exitCode = 2,
                durationMs = elapsedMs(),
                failureClass = "IllegalArgumentException",
                failureMessage = "Unsupported bundleKind: '$bundleKind'"
            )
        }

        validateRequiredBundleFields(bundleKind, obj, ::elapsedMs)?.let { return it }

        val projectDir = RewindJson.asString(obj["projectDir"])
        val outputDirs = RewindJson.asStringList(obj["outputDirs"])
        if (resetOutputs && outputDirs.isNotEmpty()) {
            try {
                resetOutputDirs(outputDirs, projectDir)
            } catch (t: Throwable) {
                return ReplayResult(
                    ok = false,
                    status = "error",
                    exitCode = 2,
                    durationMs = elapsedMs(),
                    failureClass = t.javaClass.name,
                    failureMessage = t.message ?: t.toString()
                )
            }
        }

        return when (bundleKind) {
            KIND_JAVA_COMPILE -> replayJavaCompile(obj, ::elapsedMs)
            KIND_JAVA_EXEC -> replayJavaExec(obj, projectDir, overrideArgs, overrideEnv, fork, ::elapsedMs)
            KIND_CUSTOM_TASK_ACTION -> replayCustomTaskAction(obj, ::elapsedMs)
            else -> throw AssertionError("Unreachable bundleKind: $bundleKind")
        }
    }

    private fun validateRequiredBundleFields(
        bundleKind: String,
        obj: Map<String, Any?>,
        elapsedMs: () -> Long
    ): ReplayResult? = when (bundleKind) {
        KIND_JAVA_COMPILE -> {
            val (sourceFiles, _) = resolveJavaCompileSourcesAndArgs(obj)
            if (sourceFiles.isEmpty()) {
                ReplayResult(
                    ok = false,
                    status = "error",
                    exitCode = 2,
                    durationMs = elapsedMs(),
                    failureClass = "IllegalArgumentException",
                    failureMessage = "No Java source files specified in bundle"
                )
            } else {
                null
            }
        }

        KIND_JAVA_EXEC -> {
            val mainClassName = RewindJson.asString(obj["mainClass"])?.trim()?.takeIf { it.isNotEmpty() }
            if (mainClassName == null) {
                ReplayResult(
                    ok = false,
                    status = "error",
                    exitCode = 2,
                    durationMs = elapsedMs(),
                    failureClass = "IllegalArgumentException",
                    failureMessage = "Missing mainClass in java_exec bundle"
                )
            } else {
                null
            }
        }

        KIND_CUSTOM_TASK_ACTION -> {
            val actionClassName = RewindJson.asString(obj["actionClass"])?.trim()?.takeIf { it.isNotEmpty() }
            if (actionClassName == null) {
                ReplayResult(
                    ok = false,
                    status = "error",
                    exitCode = 2,
                    durationMs = elapsedMs(),
                    failureClass = "IllegalArgumentException",
                    failureMessage = "Missing actionClass in custom_task_action bundle"
                )
            } else if (obj.containsKey("actionMethod") && obj["actionMethod"] != null) {
                val explicitMethod = RewindJson.asString(obj["actionMethod"])?.trim()?.takeIf { it.isNotEmpty() }
                if (explicitMethod == null) {
                    ReplayResult(
                        ok = false,
                        status = "error",
                        exitCode = 2,
                        durationMs = elapsedMs(),
                        failureClass = "IllegalArgumentException",
                        failureMessage = "Invalid blank actionMethod in custom_task_action bundle"
                    )
                } else {
                    null
                }
            } else {
                null
            }
        }

        else -> null
    }

    fun serve(reader: BufferedReader, writer: PrintWriter) {
        while (true) {
            val line = reader.readLine() ?: break
            if (line.isBlank()) continue
            var shouldBreak = false
            val response = try {
                val parsed = RewindJson.parse(line)
                @Suppress("UNCHECKED_CAST")
                val req = (parsed as? Map<String, Any?>)
                    ?: throw IllegalArgumentException("NDJSON request must be a JSON object")
                when (RewindJson.asString(req["cmd"])) {
                    "ping" -> ReplayResult(ok = true, status = "pong", exitCode = 0, durationMs = 0L)
                    "shutdown" -> {
                        shouldBreak = true
                        ReplayResult(ok = true, status = "shutdown", exitCode = 0, durationMs = 0L)
                    }
                    else -> {
                        val bundlePath = RewindJson.asString(req["bundlePath"])
                            ?.takeIf { it.isNotEmpty() }
                            ?: throw IllegalArgumentException("Missing required field: bundlePath")
                        val resetOutputs = if (req.containsKey("resetOutputs") && req["resetOutputs"] != null) {
                            RewindJson.asBoolean(req["resetOutputs"], true)
                        } else {
                            true
                        }
                        val overrideArgs = if (req.containsKey("overrideArgs") && req["overrideArgs"] != null) {
                            RewindJson.asStringList(req["overrideArgs"])
                        } else {
                            null
                        }
                        val overrideEnv = if (req.containsKey("overrideEnv") && req["overrideEnv"] != null) {
                            RewindJson.asStringMap(req["overrideEnv"])
                        } else {
                            null
                        }
                        val fork = RewindJson.asBoolean(req["fork"], true)
                        replayBundle(
                            bundleFile = File(bundlePath),
                            resetOutputs = resetOutputs,
                            overrideArgs = overrideArgs,
                            overrideEnv = overrideEnv,
                            fork = fork
                        )
                    }
                }
            } catch (t: Throwable) {
                ReplayResult(
                    ok = false,
                    status = "error",
                    exitCode = 2,
                    durationMs = 0L,
                    failureClass = t.javaClass.name,
                    failureMessage = t.message ?: t.toString()
                )
            }

            writer.print(response.toCompactJson())
            writer.print('\n')
            writer.flush()
            if (shouldBreak) break
        }
    }

    @JvmStatic
    fun main(args: Array<String>) {
        if (args.size >= 2 && args[0] == "--once") {
            val result = replayBundle(File(args[1]))
            println(result.toCompactJson())
            System.exit(result.exitCode)
            return
        }
        val protocolOut = System.out
        val reader = BufferedReader(InputStreamReader(System.`in`, StandardCharsets.UTF_8))
        val writer = PrintWriter(OutputStreamWriter(protocolOut, StandardCharsets.UTF_8), true)
        serve(reader, writer)
    }

    private fun replayJavaCompile(
        obj: Map<String, Any?>,
        elapsedMs: () -> Long
    ): ReplayResult {
        val compiler = ToolProvider.getSystemJavaCompiler()
            ?: return ReplayResult(
                ok = false,
                status = "error",
                exitCode = 2,
                durationMs = elapsedMs(),
                failureClass = "IllegalStateException",
                failureMessage = "System Java compiler unavailable (JRE without javac)"
            )

        val destinationDir = RewindJson.asString(obj["destinationDir"])?.takeIf { it.isNotEmpty() }
        if (destinationDir != null) {
            File(destinationDir).mkdirs()
        }
        val classpath = RewindJson.asStringList(obj["classpath"])
        val (sourceFiles, compilerArgs) = resolveJavaCompileSourcesAndArgs(obj)
        val encoding = RewindJson.asString(obj["encoding"])?.trim()?.takeIf { it.isNotEmpty() }
        val release = obj["release"]?.let { RewindJson.asInt(it, -1) }?.takeIf { it > 0 }
        val sourceCompatibility = RewindJson.asString(obj["sourceCompatibility"])?.trim()?.takeIf { it.isNotEmpty() }
        val targetCompatibility = RewindJson.asString(obj["targetCompatibility"])?.trim()?.takeIf { it.isNotEmpty() }

        if (sourceFiles.isEmpty()) {
            return ReplayResult(
                ok = false,
                status = "error",
                exitCode = 2,
                durationMs = elapsedMs(),
                failureClass = "IllegalArgumentException",
                failureMessage = "No Java source files specified in bundle"
            )
        }

        val options = buildJavaCompileOptions(
            destinationDir = destinationDir,
            classpath = classpath,
            compilerArgs = compilerArgs,
            release = release,
            encoding = encoding,
            sourceCompatibility = sourceCompatibility,
            targetCompatibility = targetCompatibility
        )

        val diagnostics = DiagnosticCollector<JavaFileObject>()
        val charset = encoding?.let { runCatching { Charset.forName(it) }.getOrNull() }
        return try {
            compiler.getStandardFileManager(diagnostics, Locale.ROOT, charset).use { fm ->
                if (classpath.isEmpty() && !hasExplicitClasspathArg(compilerArgs)) {
                    // Prevent javac from inheriting the worker JVM's application classpath or CWD.
                    fm.setLocation(StandardLocation.CLASS_PATH, emptyList())
                }
                val units = fm.getJavaFileObjectsFromStrings(sourceFiles)
                val ok = withRedirectedStdio {
                    val task = compiler.getTask(null, fm, diagnostics, options, null, units)
                    task.call() == true
                }
                if (ok) {
                    ReplayResult(ok = true, status = "pass", exitCode = 0, durationMs = elapsedMs())
                } else {
                    val errors = diagnostics.diagnostics
                        .filter { it.kind == Diagnostic.Kind.ERROR }
                        .ifEmpty { diagnostics.diagnostics }
                        .joinToString("; ") { diag ->
                            val src = diag.source?.name?.let { File(it).name } ?: "<unknown>"
                            "$src:${diag.lineNumber}: ${diag.getMessage(Locale.ROOT)}"
                        }
                    ReplayResult(
                        ok = false,
                        status = "fail",
                        exitCode = 1,
                        durationMs = elapsedMs(),
                        failureClass = "CompilationFailedException",
                        failureMessage = errors.ifBlank { "Compilation failed" }
                    )
                }
            }
        } catch (t: Throwable) {
            ReplayResult(
                ok = false,
                status = "error",
                exitCode = 2,
                durationMs = elapsedMs(),
                failureClass = t.javaClass.name,
                failureMessage = t.message ?: t.toString()
            )
        }
    }

    private fun replayJavaExec(
        obj: Map<String, Any?>,
        projectDir: String?,
        overrideArgs: List<String>?,
        overrideEnv: Map<String, String>?,
        fork: Boolean,
        elapsedMs: () -> Long
    ): ReplayResult {
        val mainClassName = RewindJson.asString(obj["mainClass"])?.trim()?.takeIf { it.isNotEmpty() }
            ?: return ReplayResult(
                ok = false,
                status = "error",
                exitCode = 2,
                durationMs = elapsedMs(),
                failureClass = "IllegalArgumentException",
                failureMessage = "Missing mainClass in java_exec bundle"
            )
        val classpath = RewindJson.asStringList(obj["classpath"])
        val execArgs = (overrideArgs ?: RewindJson.asStringList(obj["args"])).toTypedArray()
        val jvmArgs = RewindJson.asStringList(obj["jvmArgs"])
        val hasWorkingDirField = obj.containsKey("workingDir") && obj["workingDir"] != null
        val explicitWorkingDir = if (hasWorkingDirField) {
            RewindJson.asString(obj["workingDir"])?.takeIf { it.isNotEmpty() }
                ?: return ReplayResult(
                    ok = false,
                    status = "error",
                    exitCode = 2,
                    durationMs = elapsedMs(),
                    failureClass = "IllegalArgumentException",
                    failureMessage = "Invalid or empty workingDir in java_exec bundle"
                )
        } else {
            null
        }
        val rawWorkingDir = explicitWorkingDir ?: projectDir?.takeIf { it.isNotBlank() }
        val workingDirFile = rawWorkingDir?.let { wdPath ->
            File(wdPath).let { f ->
                if (f.isAbsolute || projectDir.isNullOrBlank()) f else File(File(projectDir), wdPath)
            }
        }
        if (workingDirFile != null && !workingDirFile.isDirectory) {
            return ReplayResult(
                ok = false,
                status = "error",
                exitCode = 2,
                durationMs = elapsedMs(),
                failureClass = "IllegalArgumentException",
                failureMessage = "JavaExec workingDir does not exist or is not a directory: ${workingDirFile.absolutePath}"
            )
        }
        val executable = RewindJson.asString(obj["executable"])?.takeIf { it.isNotEmpty() }
        val rawEnvironment = obj["environment"]
        val hasExplicitEnvironment = rawEnvironment is Map<*, *>
        val envMap = LinkedHashMap<String, String>().apply {
            putAll(RewindJson.asStringMap(rawEnvironment))
            if (overrideEnv != null) putAll(overrideEnv)
        }
        val sysProps = RewindJson.asStringMap(obj["systemProperties"])
        val hasCustomWorkingDir = workingDirFile != null &&
            normalizePath(workingDirFile) != normalizePath(File(".")) &&
            (projectDir.isNullOrBlank() || normalizePath(workingDirFile) != normalizePath(File(projectDir)))
        val useFork = fork ||
            hasExplicitEnvironment ||
            envMap.isNotEmpty() ||
            executable != null ||
            jvmArgs.isNotEmpty() ||
            hasCustomWorkingDir

        if (useFork) {
            return try {
                val cmd = ArrayList<String>()
                cmd.add(executable ?: currentJavaBin())
                cmd.addAll(jvmArgs)
                for ((k, v) in sysProps) {
                    val prefix = "-D$k="
                    if (jvmArgs.none { it.startsWith(prefix) }) {
                        cmd.add("$prefix$v")
                    }
                }
                if (classpath.isNotEmpty()) {
                    cmd.add("-cp")
                    cmd.add(classpath.joinToString(File.pathSeparator))
                }
                cmd.add(mainClassName)
                cmd.addAll(execArgs)

                val pb = ProcessBuilder(cmd)
                if (workingDirFile != null) {
                    pb.directory(workingDirFile)
                }
                if (hasExplicitEnvironment) {
                    pb.environment().clear()
                }
                if (envMap.isNotEmpty()) {
                    pb.environment().putAll(envMap)
                }
                pb.redirectErrorStream(true)
                val nullDevice = nullInputDevice()
                if (nullDevice != null) {
                    pb.redirectInput(ProcessBuilder.Redirect.from(nullDevice))
                }
                val proc = pb.start()
                runCatching { proc.outputStream.close() }
                val output = proc.inputStream.bufferedReader(StandardCharsets.UTF_8).readText()
                val exit = proc.waitFor()
                if (exit == 0) {
                    ReplayResult(ok = true, status = "pass", exitCode = 0, durationMs = elapsedMs())
                } else {
                    val (failureClass, failureMessage) = parseForkedFailure(output, exit)
                    ReplayResult(
                        ok = false,
                        status = "fail",
                        exitCode = exit,
                        durationMs = elapsedMs(),
                        failureClass = failureClass,
                        failureMessage = failureMessage
                    )
                }
            } catch (t: Throwable) {
                ReplayResult(
                    ok = false,
                    status = "error",
                    exitCode = 2,
                    durationMs = elapsedMs(),
                    failureClass = t.javaClass.name,
                    failureMessage = t.message ?: t.toString()
                )
            }
        }

        val urls = classpath.mapNotNull { path ->
            File(path).takeIf { it.exists() }?.toURI()?.toURL()
        }.toTypedArray()
        val loader = URLClassLoader(urls, RewindGradleTaskWorker::class.java.classLoader)
        val savedProps = LinkedHashMap<String, String?>()
        return try {
            for ((k, v) in sysProps) {
                savedProps[k] = System.getProperty(k)
                System.setProperty(k, v)
            }
            withRedirectedStdio {
                val cls = Class.forName(mainClassName, true, loader)
                val mainMethod = cls.getMethod("main", Array<String>::class.java)
                mainMethod.isAccessible = true
                mainMethod.invoke(null, execArgs as Any)
            }
            ReplayResult(ok = true, status = "pass", exitCode = 0, durationMs = elapsedMs())
        } catch (ite: InvocationTargetException) {
            val cause = ite.targetException ?: ite
            ReplayResult(
                ok = false,
                status = "fail",
                exitCode = 1,
                durationMs = elapsedMs(),
                failureClass = cause.javaClass.name,
                failureMessage = cause.message ?: cause.toString()
            )
        } catch (t: Throwable) {
            ReplayResult(
                ok = false,
                status = "error",
                exitCode = 2,
                durationMs = elapsedMs(),
                failureClass = t.javaClass.name,
                failureMessage = t.message ?: t.toString()
            )
        } finally {
            for ((k, prev) in savedProps) {
                if (prev == null) {
                    System.clearProperty(k)
                } else {
                    System.setProperty(k, prev)
                }
            }
            runCatching { loader.close() }
        }
    }

    private fun replayCustomTaskAction(
        obj: Map<String, Any?>,
        elapsedMs: () -> Long
    ): ReplayResult {
        val actionClassName = RewindJson.asString(obj["actionClass"])?.trim()?.takeIf { it.isNotEmpty() }
            ?: return ReplayResult(
                ok = false,
                status = "error",
                exitCode = 2,
                durationMs = elapsedMs(),
                failureClass = "IllegalArgumentException",
                failureMessage = "Missing actionClass in custom_task_action bundle"
            )
        val actionMethodName = if (obj.containsKey("actionMethod") && obj["actionMethod"] != null) {
            RewindJson.asString(obj["actionMethod"])?.trim()?.takeIf { it.isNotEmpty() }
                ?: return ReplayResult(
                    ok = false,
                    status = "error",
                    exitCode = 2,
                    durationMs = elapsedMs(),
                    failureClass = "IllegalArgumentException",
                    failureMessage = "Invalid blank actionMethod in custom_task_action bundle"
                )
        } else {
            null
        }
        val actionClasspath = RewindJson.asStringList(obj["actionClasspath"])
        val inputProperties = RewindJson.asStringMap(obj["inputProperties"])

        val ownedLoader = if (actionClasspath.isNotEmpty()) {
            val urls = actionClasspath.mapNotNull { path ->
                File(path).takeIf { it.exists() }?.toURI()?.toURL()
            }.toTypedArray()
            URLClassLoader(urls, RewindGradleTaskWorker::class.java.classLoader)
        } else {
            null
        }
        val loader = ownedLoader ?: RewindGradleTaskWorker::class.java.classLoader

        return try {
            withRedirectedStdio {
                val cls = Class.forName(actionClassName, true, loader)
                val method = resolveCustomActionMethod(cls, actionMethodName)
                    ?: return@withRedirectedStdio ReplayResult(
                        ok = false,
                        status = "error",
                        exitCode = 2,
                        durationMs = elapsedMs(),
                        failureClass = "NoSuchMethodException",
                        failureMessage = if (actionMethodName != null) {
                            "Specified actionMethod '$actionMethodName()' (0-arg) not found on $actionClassName"
                        } else {
                            "No matching 0-arg @TaskAction / action method on $actionClassName"
                        }
                    )
                method.isAccessible = true
                if (Modifier.isStatic(method.modifiers)) {
                    method.invoke(null)
                } else {
                    if (Modifier.isAbstract(cls.modifiers)) {
                        return@withRedirectedStdio ReplayResult(
                            ok = false,
                            status = "error",
                            exitCode = 2,
                            durationMs = elapsedMs(),
                            failureClass = "InstantiationException",
                            failureMessage = "Cannot instantiate abstract Gradle task class $actionClassName in-process"
                        )
                    }
                    val ctor = cls.getDeclaredConstructor()
                    ctor.isAccessible = true
                    val instance = ctor.newInstance()
                    applyInputProperties(cls, instance, inputProperties)
                    method.invoke(instance)
                }
                ReplayResult(ok = true, status = "pass", exitCode = 0, durationMs = elapsedMs())
            }
        } catch (ite: InvocationTargetException) {
            val cause = ite.targetException ?: ite
            ReplayResult(
                ok = false,
                status = "fail",
                exitCode = 1,
                durationMs = elapsedMs(),
                failureClass = cause.javaClass.name,
                failureMessage = cause.message ?: cause.toString()
            )
        } catch (t: Throwable) {
            ReplayResult(
                ok = false,
                status = "error",
                exitCode = 2,
                durationMs = elapsedMs(),
                failureClass = t.javaClass.name,
                failureMessage = t.message ?: t.toString()
            )
        } finally {
            runCatching { ownedLoader?.close() }
        }
    }

    private inline fun <T> withRedirectedStdio(block: () -> T): T {
        val savedIn = System.`in`
        val savedOut = System.out
        val savedErr = System.err
        val emptyIn = ByteArrayInputStream(ByteArray(0))
        val outBuf = ByteArrayOutputStream()
        val errBuf = ByteArrayOutputStream()
        val redirectOut = PrintStream(outBuf, true, StandardCharsets.UTF_8.name())
        val redirectErr = PrintStream(errBuf, true, StandardCharsets.UTF_8.name())
        return try {
            System.setIn(emptyIn)
            System.setOut(redirectOut)
            System.setErr(redirectErr)
            block()
        } finally {
            System.setIn(savedIn)
            System.setOut(savedOut)
            System.setErr(savedErr)
            runCatching { emptyIn.close() }
            runCatching { redirectOut.close() }
            runCatching { redirectErr.close() }
        }
    }

    private fun resolveJavaCompileSourcesAndArgs(obj: Map<String, Any?>): Pair<List<String>, List<String>> {
        var sourceFiles = RewindJson.asStringList(obj["sourceFiles"])
        var compilerArgs = RewindJson.asStringList(obj["compilerArgs"])
        val argfilePath = RewindJson.asString(obj["argfilePath"])?.takeIf { it.isNotEmpty() }
        if (sourceFiles.isEmpty() && argfilePath != null) {
            val argfile = File(argfilePath)
            if (argfile.isFile) {
                val tokens = parseArgfileTokens(argfile)
                val parsedSources = mutableListOf<String>()
                val parsedOpts = mutableListOf<String>()
                for (tok in tokens) {
                    if (!tok.startsWith("-") && tok.endsWith(".java")) {
                        parsedSources.add(tok)
                    } else {
                        parsedOpts.add(tok)
                    }
                }
                sourceFiles = parsedSources
                if (compilerArgs.isEmpty()) {
                    compilerArgs = parsedOpts
                }
            }
        }
        return sourceFiles to compilerArgs
    }

    private fun parseForkedFailure(output: String, exitCode: Int): Pair<String, String> {
        val trimmed = output.trim().take(2000)
        for (line in output.lineSequence()) {
            val match = UNCAUGHT_JVM_EXCEPTION_REGEX.matchEntire(line.trimEnd())
            if (match != null) {
                val exClass = match.groupValues[1]
                val exMsg = match.groupValues[2].trim()
                return exClass to exMsg.ifBlank { trimmed.ifBlank { exClass } }
            }
        }
        return "ProcessExitException" to trimmed.ifBlank { "Process exited with code $exitCode" }
    }

    private fun nullInputDevice(): File? {
        val isWin = System.getProperty("os.name").orEmpty().lowercase(Locale.ROOT).contains("win")
        val f = File(if (isWin) "NUL" else "/dev/null")
        return f.takeIf { it.exists() }
    }

    private fun resolveCustomActionMethod(cls: Class<*>, requestedName: String?): Method? {
        if (requestedName != null) {
            return findZeroArgMethod(cls, requestedName)
        }
        var cur: Class<*>? = cls
        while (cur != null && cur != Any::class.java) {
            for (m in cur.declaredMethods) {
                if (m.parameterCount == 0 && hasTaskActionAnnotation(m)) {
                    return m
                }
            }
            cur = cur.superclass
        }
        findZeroArgMethod(cls, "execute")?.let { return it }
        return findZeroArgMethod(cls, "run")
    }

    private fun findZeroArgMethod(cls: Class<*>, name: String): Method? {
        var cur: Class<*>? = cls
        while (cur != null && cur != Any::class.java) {
            val direct = cur.declaredMethods.firstOrNull {
                it.name == name && it.parameterCount == 0 && !it.isBridge && !it.isSynthetic
            }
            if (direct != null) return direct
            cur.declaredMethods.firstOrNull { it.name == name && it.parameterCount == 0 }?.let { return it }
            cur = cur.superclass
        }
        return null
    }

    private fun hasTaskActionAnnotation(method: Method): Boolean {
        if (runCatching { method.isAnnotationPresent(TaskAction::class.java) }.getOrDefault(false)) {
            return true
        }
        return method.annotations.any { it.annotationClass.java.name == TaskAction::class.java.name }
    }

    private fun applyInputProperties(cls: Class<*>, instance: Any, props: Map<String, String>) {
        if (props.isEmpty()) return
        for ((propName, rawValue) in props) {
            val cap = if (propName.isEmpty()) "" else {
                propName.substring(0, 1).uppercase(Locale.ROOT) + propName.substring(1)
            }
            val setterName = "set$cap"
            val setter = findMatchingSetter(cls, setterName)
            if (setter != null) {
                val converted = convertStringValue(rawValue, setter.parameterTypes[0])
                if (converted != null || !setter.parameterTypes[0].isPrimitive) {
                    setter.isAccessible = true
                    runCatching { setter.invoke(instance, converted) }
                    continue
                }
            }
            var cur: Class<*>? = cls
            while (cur != null && cur != Any::class.java) {
                val field = cur.declaredFields.firstOrNull { it.name == propName }
                if (field != null && !Modifier.isFinal(field.modifiers)) {
                    val converted = convertStringValue(rawValue, field.type)
                    if (converted != null || !field.type.isPrimitive) {
                        field.isAccessible = true
                        runCatching { field.set(instance, converted) }
                    }
                    break
                }
                cur = cur.superclass
            }
        }
    }

    private fun findMatchingSetter(cls: Class<*>, setterName: String): Method? {
        val candidates = mutableListOf<Method>()
        var cur: Class<*>? = cls
        while (cur != null && cur != Any::class.java) {
            for (m in cur.declaredMethods) {
                if (m.name == setterName && m.parameterCount == 1) {
                    candidates.add(m)
                }
            }
            cur = cur.superclass
        }
        return candidates.firstOrNull { it.parameterTypes[0] == String::class.java }
            ?: candidates.firstOrNull { it.parameterTypes[0] == File::class.java }
            ?: candidates.firstOrNull { isSupportedScalarType(it.parameterTypes[0]) }
    }

    private fun isSupportedScalarType(type: Class<*>): Boolean =
        type == String::class.java ||
            type == File::class.java ||
            type == Path::class.java ||
            type == Boolean::class.javaPrimitiveType ||
            type == java.lang.Boolean::class.java ||
            type == Int::class.javaPrimitiveType ||
            type == java.lang.Integer::class.java ||
            type == Long::class.javaPrimitiveType ||
            type == java.lang.Long::class.java

    private fun convertStringValue(raw: String, targetType: Class<*>): Any? = when (targetType) {
        String::class.java -> raw
        File::class.java -> File(raw)
        Path::class.java -> Paths.get(raw)
        Boolean::class.javaPrimitiveType, java.lang.Boolean::class.java -> raw.toBoolean()
        Int::class.javaPrimitiveType, java.lang.Integer::class.java -> raw.toIntOrNull()
        Long::class.javaPrimitiveType, java.lang.Long::class.java -> raw.toLongOrNull()
        else -> null
    }

    private fun hasExplicitLanguageLevelArg(compilerArgs: List<String>): Boolean =
        compilerArgs.any { arg ->
            arg == "--release" ||
                arg.startsWith("--release=") ||
                arg == "-source" ||
                arg == "--source" ||
                arg.startsWith("--source=") ||
                arg == "-target" ||
                arg == "--target" ||
                arg.startsWith("--target=")
        }

    private fun hasExplicitClasspathArg(compilerArgs: List<String>): Boolean =
        compilerArgs.any { arg ->
            arg == "-cp" ||
                arg == "-classpath" ||
                arg == "--class-path" ||
                arg.startsWith("--class-path=")
        }

    private fun buildJavaCompileOptions(
        destinationDir: String?,
        classpath: List<String>,
        compilerArgs: List<String>,
        release: Int?,
        encoding: String?,
        sourceCompatibility: String?,
        targetCompatibility: String?
    ): MutableList<String> {
        val args = ArrayList<String>()
        if (!destinationDir.isNullOrBlank()) {
            args.add("-d")
            args.add(destinationDir)
        }
        if (classpath.isNotEmpty()) {
            args.add("-cp")
            args.add(classpath.joinToString(File.pathSeparator))
        }
        if (release != null) {
            args.add("--release")
            args.add(release.toString())
        } else if (!hasExplicitLanguageLevelArg(compilerArgs)) {
            if (!sourceCompatibility.isNullOrBlank()) {
                args.add("-source")
                args.add(sourceCompatibility.trim())
            }
            if (!targetCompatibility.isNullOrBlank()) {
                args.add("-target")
                args.add(targetCompatibility.trim())
            }
        }
        if (!encoding.isNullOrBlank()) {
            args.add("-encoding")
            args.add(encoding)
        }
        appendFilteredCompilerArgs(
            target = args,
            rawArgs = compilerArgs,
            skipDest = !destinationDir.isNullOrBlank(),
            skipCp = classpath.isNotEmpty(),
            skipRelease = release != null,
            skipEncoding = !encoding.isNullOrBlank()
        )
        return args
    }

    private fun formatJavaCompileArgfile(
        destinationDir: String?,
        classpath: List<String>,
        compilerArgs: List<String>,
        sourceFiles: List<String>,
        release: Int?,
        encoding: String?,
        sourceCompatibility: String? = null,
        targetCompatibility: String? = null
    ): String {
        val args = buildJavaCompileOptions(
            destinationDir = destinationDir,
            classpath = classpath,
            compilerArgs = compilerArgs,
            release = release,
            encoding = encoding,
            sourceCompatibility = sourceCompatibility,
            targetCompatibility = targetCompatibility
        )
        args.addAll(sourceFiles)
        return args.joinToString(separator = "\n", postfix = "\n") { escapeArgfileToken(it) }
    }

    private fun appendFilteredCompilerArgs(
        target: MutableList<String>,
        rawArgs: List<String>,
        skipDest: Boolean,
        skipCp: Boolean,
        skipRelease: Boolean,
        skipEncoding: Boolean
    ) {
        var i = 0
        while (i < rawArgs.size) {
            val arg = rawArgs[i]
            if ((skipRelease && arg.startsWith("--release=")) ||
                (skipCp && arg.startsWith("--class-path="))
            ) {
                i++
                continue
            }
            val skipTwo = when (arg) {
                "-d" -> skipDest
                "-cp", "-classpath", "--class-path" -> skipCp
                "--release" -> skipRelease
                "-encoding" -> skipEncoding
                else -> false
            }
            if (skipTwo) {
                i += 2
                continue
            }
            target.add(arg)
            i++
        }
    }

    private fun escapeArgfileToken(token: String): String {
        if (token.isEmpty()) return "\"\""
        val needsQuote = token.any { it.isWhitespace() || it == '"' || it == '\'' || it == '\\' || it == '#' }
        if (!needsQuote) return token
        val sb = StringBuilder(token.length + 4)
        sb.append('"')
        for (ch in token) {
            when (ch) {
                '\\' -> sb.append("\\\\")
                '"' -> sb.append("\\\"")
                '\n' -> sb.append("\\n")
                '\r' -> sb.append("\\r")
                '\t' -> sb.append("\\t")
                else -> sb.append(ch)
            }
        }
        sb.append('"')
        return sb.toString()
    }

    private fun parseArgfileTokens(file: File): List<String> {
        val text = file.readText(StandardCharsets.UTF_8)
        val tokens = ArrayList<String>()
        val current = StringBuilder()
        var inQuotes = false
        var quoteChar = '"'
        var hasToken = false
        var i = 0
        while (i < text.length) {
            val ch = text[i]
            if (inQuotes) {
                if (ch == '\\' && i + 1 < text.length) {
                    val next = text[++i]
                    when (next) {
                        'n' -> current.append('\n')
                        'r' -> current.append('\r')
                        't' -> current.append('\t')
                        else -> current.append(next)
                    }
                } else if (ch == quoteChar) {
                    inQuotes = false
                } else {
                    current.append(ch)
                }
            } else {
                when {
                    ch == '#' && !hasToken -> {
                        while (i < text.length && text[i] != '\n') i++
                    }
                    ch == '"' || ch == '\'' -> {
                        inQuotes = true
                        quoteChar = ch
                        hasToken = true
                    }
                    ch.isWhitespace() -> {
                        if (hasToken) {
                            tokens.add(current.toString())
                            current.setLength(0)
                            hasToken = false
                        }
                    }
                    else -> {
                        current.append(ch)
                        hasToken = true
                    }
                }
            }
            i++
        }
        if (hasToken) {
            tokens.add(current.toString())
        }
        return tokens
    }

    private fun findTaskActionMethod(taskClass: Class<*>): Method? {
        var cur: Class<*>? = taskClass
        while (cur != null && cur != Any::class.java) {
            for (m in cur.declaredMethods) {
                if (hasTaskActionAnnotation(m)) {
                    return m
                }
            }
            cur = cur.superclass
        }
        return null
    }

    private fun unwrapDecoratedClass(cls: Class<*>): Class<*> {
        var cur = cls
        while (cur.name.endsWith("_Decorated") && cur.superclass != null && cur.superclass != Any::class.java) {
            cur = cur.superclass
        }
        return cur
    }

    private fun findWorkActionClass(task: Task): String? {
        var cls: Class<*>? = task.javaClass
        while (cls != null && cls != Any::class.java) {
            for (field in cls.declaredFields) {
                if (WorkAction::class.java.isAssignableFrom(field.type)) {
                    return field.type.name
                }
                if (Class::class.java.isAssignableFrom(field.type)) {
                    val value = runCatching {
                        field.isAccessible = true
                        field.get(task) as? Class<*>
                    }.getOrNull()
                    if (value != null && WorkAction::class.java.isAssignableFrom(value)) {
                        return value.name
                    }
                }
            }
            cls = cls.superclass
        }
        return null
    }

    private fun collectActionClasspath(cls: Class<*>): List<String> {
        val paths = LinkedHashSet<String>()
        runCatching {
            cls.protectionDomain?.codeSource?.location?.let { url ->
                val f = File(url.toURI())
                if (f.exists()) paths.add(f.absolutePath)
            }
        }
        var loader: ClassLoader? = cls.classLoader
        val stopLoader = RewindGradleTaskWorker::class.java.classLoader
        val sysLoader = ClassLoader.getSystemClassLoader()
        while (loader != null && loader != stopLoader && loader != sysLoader) {
            if (loader is URLClassLoader) {
                for (url in loader.urLs) {
                    runCatching {
                        val f = File(url.toURI())
                        if (f.exists()) paths.add(f.absolutePath)
                    }
                }
            }
            loader = loader.parent
        }
        return paths.toList()
    }

    internal fun isSensitivePropertyKey(key: String): Boolean {
        if (key.isBlank()) return false
        val lower = key.lowercase(Locale.ROOT)
        return SENSITIVE_KEY_TOKENS.any { lower.contains(it) }
    }

    private fun isSensitiveEnvKey(key: String): Boolean = isSensitivePropertyKey(key)

    internal fun scrubUrlUserinfo(value: String): String =
        URL_USERINFO_REGEX.replace(value, "$1[REDACTED]@")

    internal fun redactSystemPropertyValue(key: String, value: String): String =
        if (isSensitivePropertyKey(key)) REDACTED_PLACEHOLDER else scrubUrlUserinfo(value)

    internal fun redactSensitiveJvmArg(arg: String): String {
        if (arg.startsWith("-D") && arg.length > 2) {
            val eqIdx = arg.indexOf('=')
            if (eqIdx > 2) {
                val propKey = arg.substring(2, eqIdx)
                if (isSensitivePropertyKey(propKey)) {
                    return "-D$propKey=$REDACTED_PLACEHOLDER"
                }
                val propVal = arg.substring(eqIdx + 1)
                return "-D$propKey=${scrubUrlUserinfo(propVal)}"
            }
        }
        return scrubUrlUserinfo(arg)
    }

    private fun unwrapFailure(failure: Throwable?): Throwable? {
        var cur = failure ?: return null
        val seen = Collections.newSetFromMap(IdentityHashMap<Throwable, Boolean>())
        while (cur is GradleException && cur.cause != null && seen.add(cur)) {
            cur = cur.cause!!
        }
        return cur
    }

    private fun currentJavaBin(): String {
        val javaHome = System.getProperty("java.home")
        val isWin = System.getProperty("os.name").orEmpty().lowercase(Locale.ROOT).contains("win")
        val binName = if (isWin) "java.exe" else "java"
        return File(File(javaHome, "bin"), binName).absolutePath
    }

    private fun normalizePath(file: File): Path =
        runCatching { file.canonicalFile.toPath().normalize() }
            .getOrElse { file.absoluteFile.toPath().normalize() }

    private fun deleteRecursivelySafe(path: Path) {
        if (Files.isSymbolicLink(path)) {
            Files.deleteIfExists(path)
            return
        }
        if (Files.isDirectory(path, LinkOption.NOFOLLOW_LINKS)) {
            Files.list(path).use { children ->
                children.forEach { deleteRecursivelySafe(it) }
            }
        }
        Files.deleteIfExists(path)
    }

    internal fun atomicWriteText(target: File, content: String) {
        val parent = target.parentFile
        if (parent != null && !parent.exists()) {
            parent.mkdirs()
        }
        val tmp = File(
            parent,
            ".${target.name}.tmp-${ProcessHandle.current().pid()}-${Thread.currentThread().id}-${System.nanoTime()}"
        )
        try {
            tmp.writeText(content, StandardCharsets.UTF_8)
            try {
                Files.move(
                    tmp.toPath(),
                    target.toPath(),
                    StandardCopyOption.ATOMIC_MOVE,
                    StandardCopyOption.REPLACE_EXISTING
                )
            } catch (_: AtomicMoveNotSupportedException) {
                Files.move(tmp.toPath(), target.toPath(), StandardCopyOption.REPLACE_EXISTING)
            }
        } finally {
            runCatching { Files.deleteIfExists(tmp.toPath()) }
        }
    }
}

/**
 * Configuration-cache-safe BuildService that stages non-test task bundles in memory during
 * task execution and persists them to disk ONLY when the task fails.
 */
abstract class RewindTaskBundleCaptureService :
    BuildService<RewindTaskBundleCaptureService.Params>,
    OperationCompletionListener,
    AutoCloseable {

    interface Params : BuildServiceParameters {
        val bundleOutputDir: DirectoryProperty
    }

    private val staged = ConcurrentHashMap<String, Pair<Map<String, Any?>, String?>>()

    internal fun outputDir(): File? = parameters.bundleOutputDir.asFile.orNull

    internal fun stageBundle(taskPath: String, payload: Map<String, Any?>, argfileContent: String?) {
        staged[taskPath] = payload to argfileContent
    }

    override fun onFinish(event: FinishEvent) {
        if (event !is TaskFinishEvent) return
        val taskPath = event.descriptor.taskPath
        val entry = staged.remove(taskPath) ?: return
        val result = event.result
        if (result !is TaskFailureResult) return

        val outDir = outputDir() ?: return
        if (!outDir.exists()) {
            outDir.mkdirs()
        }
        val slug = RewindPlugin.sanitizeTaskPathForFile(taskPath)
        val (failureClass, failureMessage) = extractFailureMeta(result.failures)
        val updatedPayload = LinkedHashMap(entry.first)
        if (failureClass != null) {
            updatedPayload["failureClass"] = failureClass
        }
        if (failureMessage != null) {
            updatedPayload["failureMessage"] = failureMessage
        }
        updatedPayload["capturedAtEpochMs"] = System.currentTimeMillis()

        val argfileContent = entry.second
        if (argfileContent != null) {
            RewindGradleTaskWorker.atomicWriteText(File(outDir, "$slug.argfile"), argfileContent)
        }
        RewindGradleTaskWorker.atomicWriteText(File(outDir, "$slug.json"), RewindJson.write(updatedPayload))
    }

    override fun close() {
        staged.clear()
    }

    private fun extractFailureMeta(failures: List<Failure>): Pair<String?, String?> {
        if (failures.isEmpty()) return null to null
        val first = failures.first()
        val firstLine = first.description
            ?.lineSequence()
            ?.map { it.trim() }
            ?.firstOrNull { it.isNotEmpty() }
        val failureClass = firstLine
            ?.substringBefore(':')
            ?.trim()
            ?.takeIf { it.isNotEmpty() }
        val failureMessage = first.message?.takeIf { it.isNotBlank() } ?: firstLine
        return failureClass to failureMessage
    }
}

/**
 * Configuration-cache-safe `doFirst` action capturing ONLY the service provider, project directory
 * path string, and task path string. Performs zero disk I/O during execution.
 */
internal class RewindStageTaskBundleAction(
    private val serviceProvider: Provider<RewindTaskBundleCaptureService>,
    private val projectDirPath: String,
    private val taskPath: String
) : Action<Task> {
    override fun execute(task: Task) {
        if (task is Test) return
        val service = serviceProvider.get()
        val outDir = service.outputDir() ?: return
        val built = RewindGradleTaskWorker.buildTaskBundlePayload(
            task = task,
            bundleDir = outDir,
            projectDirPath = projectDirPath,
            failure = null
        ) ?: return
        service.stageBundle(taskPath, built.first, built.second)
    }
}
