package dev.rewind.gradle

import org.gradle.api.DefaultTask
import org.gradle.api.GradleException
import org.gradle.api.file.ConfigurableFileCollection
import org.gradle.api.file.DirectoryProperty
import org.gradle.api.file.RegularFileProperty
import org.gradle.api.provider.ListProperty
import org.gradle.api.provider.Property
import org.gradle.api.tasks.Classpath
import org.gradle.api.tasks.Input
import org.gradle.api.tasks.InputFile
import org.gradle.api.tasks.InputFiles
import org.gradle.api.tasks.Internal
import org.gradle.api.tasks.Optional
import org.gradle.api.tasks.OutputDirectory
import org.gradle.api.tasks.OutputFile
import org.gradle.api.tasks.TaskAction
import java.io.File

/**
 * Gradle task invoking `rewindjvm check` over compiled test classes and runtime classpath,
 * producing an HTML report with clickable file:// links.
 */
abstract class RewindCheckTask : DefaultTask() {
    @get:InputFiles
    @get:Classpath
    abstract val testClasspath: ConfigurableFileCollection

    @get:InputFiles
    abstract val testClassesDirs: ConfigurableFileCollection

    @get:InputFile
    abstract val agentJar: RegularFileProperty

    @get:Input
    abstract val rewindBinary: Property<String>

    @get:Input
    abstract val seeds: Property<Int>

    @get:Input
    abstract val strategy: Property<String>

    @get:Input
    abstract val depth: Property<Int>

    @get:Input
    abstract val maxSteps: Property<Long>

    @get:Input
    abstract val timeoutVirtual: Property<String>

    @get:Input
    @get:Optional
    abstract val granularity: Property<String>

    @get:Input
    @get:Optional
    abstract val autoSeed: Property<Boolean>

    @get:Input
    abstract val debug: Property<Boolean>

    @get:Input
    abstract val keepPassing: Property<Boolean>

    @get:Input
    @get:Optional
    abstract val targetFilter: Property<String>

    @get:Input
    @get:Optional
    abstract val baseSeed: Property<Long>

    @get:Input
    @get:Optional
    abstract val jvmArgs: ListProperty<String>

    @get:Internal
    abstract val javaHomeProp: Property<String>

    @get:OutputDirectory
    abstract val storeDir: DirectoryProperty

    @get:OutputFile
    abstract val reportHtml: RegularFileProperty

    @get:Internal
    abstract val projectDirProp: DirectoryProperty

    @get:Internal
    abstract val projectRootDir: DirectoryProperty

    @TaskAction
    fun runCheck() {
        val bin = RewindTaskSupport.resolveRewindBinary(rewindBinary.get(), projectRootDir.get().asFile)
        val cpEntries = (testClassesDirs.files + testClasspath.files)
            .filter { it.exists() }
            .joinToString(File.pathSeparator) { it.absolutePath }

        val targets = discoverTargets()
        if (targets.isEmpty()) {
            logger.lifecycle("[rewind] No test targets found.")
            return
        }

        val store = storeDir.get().asFile
        store.mkdirs()

        val effectiveGranularity = granularity.orNull?.takeIf { it.isNotBlank() } ?: "full"
        val useAutoSeed = autoSeed.getOrElse(false)
        val effectiveSeed: Long? = baseSeed.orNull ?: if (useAutoSeed) {
            RewindTaskSupport.nextRandom63BitSeed()
        } else {
            null
        }

        val baseCmd = mutableListOf(
            bin, "check",
            "--cp", cpEntries,
            "--agent-jar", agentJar.get().asFile.absolutePath,
            "--junit",
            "--seeds", seeds.get().toString(),
            "--strategy", strategy.get(),
            "--depth", depth.get().toString(),
            "--max-steps", maxSteps.get().toString(),
            "--timeout-virtual", timeoutVirtual.get(),
            "--granularity", effectiveGranularity,
            "--store", store.absolutePath,
            "--json"
        )
        if (effectiveSeed != null) {
            baseCmd.addAll(listOf("--seed", effectiveSeed.toString()))
        }
        if (debug.get()) baseCmd.add("--debug")
        if (keepPassing.get()) baseCmd.addAll(listOf("--keep-passing", "1"))
        for (arg in jvmArgs.getOrElse(emptyList())) {
            baseCmd.addAll(listOf("--jvm-arg", arg))
        }

        val results = mutableListOf<RewindTaskSupport.TargetCheckResult>()
        for (target in targets) {
            val cmd = ArrayList<String>(baseCmd.size + 2).apply {
                addAll(baseCmd)
                add("--")
                add(target)
            }
            val pb = ProcessBuilder(cmd)
            pb.directory(projectDirProp.get().asFile)
            val configuredJavaHome = javaHomeProp.orNull?.takeIf { it.isNotBlank() }
            if (configuredJavaHome != null) {
                val env = pb.environment()
                env["JAVA_HOME"] = configuredJavaHome
                val binDir = File(configuredJavaHome, "bin").absolutePath
                val existingPath = env["PATH"] ?: System.getenv("PATH") ?: ""
                env["PATH"] = if (existingPath.isNotBlank()) {
                    "$binDir${File.pathSeparator}$existingPath"
                } else {
                    binDir
                }
            }
            val proc = pb.start()
            val stdout = proc.inputStream.bufferedReader().readText()
            val stderr = proc.errorStream.bufferedReader().readText()
            val exitCode = proc.waitFor()

            if (stderr.isNotBlank()) {
                logger.warn(stderr.trim())
            }
            val statusLabel = if (exitCode == 0) "PASS" else "FAIL (exit=$exitCode)"
            logger.lifecycle("[rewind] check $target -> $statusLabel")
            if (stdout.isNotBlank()) {
                logger.lifecycle(stdout)
            }
            results.add(RewindTaskSupport.TargetCheckResult(target, exitCode, stdout, stderr))
        }

        val reportFile = reportHtml.get().asFile
        RewindTaskSupport.writeCombinedHtmlReport(reportFile, store, results)
        logger.lifecycle("[rewind] HTML report: file://${reportFile.absolutePath}")

        val failed = results.filter { it.exitCode != 0 }
        val passedCount = results.size - failed.size
        logger.lifecycle("[rewind] rewindCheck summary: passed=$passedCount/${results.size}, failed=${failed.size}/${results.size}")

        if (failed.isNotEmpty()) {
            if (useAutoSeed && effectiveSeed != null) {
                for (fail in failed) {
                    logger.lifecycle("[rewind] Reproduce with: ./gradlew $path -Prewind.test=${fail.target} -Prewind.seed=$effectiveSeed")
                }
            }
            val failSummary = failed.joinToString(", ") { "${it.target} (exitCode=${it.exitCode})" }
            throw GradleException(
                "rewindCheck detected concurrency failures in ${failed.size}/${results.size} target(s): " +
                    "$failSummary. Report: file://${reportFile.absolutePath}"
            )
        }
    }

    private fun discoverTargets(): List<String> =
        RewindTaskSupport.discoverTargets(testClassesDirs.files, targetFilter.orNull)
}

abstract class RewindReplayTask : DefaultTask() {
    @get:Input
    abstract val rewindBinary: Property<String>

    @get:Input
    @get:Optional
    abstract val runId: Property<String>

    @get:Input
    @get:Optional
    abstract val granularity: Property<String>

    @get:Input
    @get:Optional
    abstract val autoSeed: Property<Boolean>

    @get:Input
    abstract val debug: Property<Boolean>

    @get:OutputDirectory
    abstract val storeDir: DirectoryProperty

    @get:Internal
    abstract val projectDirProp: DirectoryProperty

    @get:Internal
    abstract val projectRootDir: DirectoryProperty

    @TaskAction
    fun runReplay() {
        val id = runId.orNull?.takeIf { it.isNotBlank() }
            ?: throw GradleException("rewindReplay requires -Prewind.runId=<run_id>")
        val bin = RewindTaskSupport.resolveRewindBinary(rewindBinary.get(), projectRootDir.get().asFile)
        val cmd = mutableListOf(bin, "replay", "--store", storeDir.get().asFile.absolutePath)
        if (debug.get()) cmd.add("--debug")
        cmd.add(id)

        val proc = ProcessBuilder(cmd).directory(projectDirProp.get().asFile).inheritIO().start()
        val exitCode = proc.waitFor()
        if (exitCode != 0) {
            throw GradleException("rewindReplay exited with code $exitCode for runId=$id")
        }
    }
}

abstract class RewindForkTask : DefaultTask() {
    @get:Input
    abstract val rewindBinary: Property<String>

    @get:Input
    @get:Optional
    abstract val runId: Property<String>

    @get:Input
    @get:Optional
    abstract val fromStep: Property<Long>

    @get:Input
    @get:Optional
    abstract val seed: Property<Long>

    @get:Input
    abstract val strategy: Property<String>

    @get:Input
    abstract val depth: Property<Int>

    @get:Input
    @get:Optional
    abstract val granularity: Property<String>

    @get:Input
    @get:Optional
    abstract val autoSeed: Property<Boolean>

    @get:Input
    abstract val debug: Property<Boolean>

    @get:OutputDirectory
    abstract val storeDir: DirectoryProperty

    @get:Internal
    abstract val projectDirProp: DirectoryProperty

    @get:Internal
    abstract val projectRootDir: DirectoryProperty

    @TaskAction
    fun runFork() {
        val id = runId.orNull?.takeIf { it.isNotBlank() }
            ?: throw GradleException("rewindFork requires -Prewind.runId=<run_id>")
        val from = fromStep.orNull
            ?: throw GradleException("rewindFork requires -Prewind.from=<step>")
        val bin = RewindTaskSupport.resolveRewindBinary(rewindBinary.get(), projectRootDir.get().asFile)
        val cmd = mutableListOf(
            bin, "fork", id,
            "--from", from.toString(),
            "--strategy", strategy.get(),
            "--depth", depth.get().toString(),
            "--store", storeDir.get().asFile.absolutePath
        )
        if (seed.isPresent) cmd.addAll(listOf("--seed", seed.get().toString()))
        if (debug.get()) cmd.add("--debug")

        val proc = ProcessBuilder(cmd).directory(projectDirProp.get().asFile).inheritIO().start()
        val exitCode = proc.waitFor()
        if (exitCode != 0) {
            throw GradleException("rewindFork exited with code $exitCode for runId=$id from=$from")
        }
    }
}

/**
 * Runs a list of Gradle build tasks across multiple task-order seeds to detect missing task
 * dependencies and flaky build failures, emitting `build-flakiness.json`.
 */
abstract class RewindCheckBuildTask : DefaultTask() {
    @get:Input
    @get:Optional
    abstract val buildTasks: Property<String>

    @get:Input
    abstract val seeds: Property<Int>

    @get:Input
    abstract val baseSeed: Property<Long>

    @get:Internal
    abstract val projectRootDir: DirectoryProperty

    @get:Internal
    abstract val taskOrderFile: RegularFileProperty

    @get:Internal
    abstract val initScripts: ListProperty<String>

    @get:Internal
    abstract val pluginJarProp: Property<String>

    @get:Input
    @get:Optional
    abstract val noDaemon: Property<Boolean>

    @get:Input
    @get:Optional
    abstract val maxWorkers: Property<Int>

    @get:OutputFile
    abstract val reportJson: RegularFileProperty

    internal data class SeedRun(
        val seed: Long,
        val passed: Boolean,
        val exitCode: Int,
        val taskOrder: List<String>,
        val errorSummary: String?
    ) {
        val pos: Map<String, Int> = taskOrder.withIndex().associate { (idx, path) -> path to idx }
    }

    internal data class ConflictingTaskPair(
        val earlierInPass: String,
        val laterInPass: String,
        val passingCount: Int,
        val failingCount: Int
    )

    @TaskAction
    fun runCheckBuild() {
        val tasks = parseBuildTasks(buildTasks.orNull)
        if (tasks.isEmpty()) {
            throw GradleException("rewindCheckBuild requires -Prewind.buildTasks=<task1,task2,...>")
        }

        val numSeeds = seeds.get()
        if (numSeeds <= 0) {
            throw GradleException("rewind.seeds must be > 0, got $numSeeds")
        }
        val startSeed = baseSeed.get()
        val rootDir = projectRootDir.get().asFile
        val orderFile = taskOrderFile.get().asFile
        val reportFile = reportJson.get().asFile
        val gradleCmd = RewindTaskSupport.resolveGradleCommand(rootDir)

        val runs = mutableListOf<SeedRun>()
        for (i in 0 until numSeeds) {
            val seed = startSeed + i
            if (orderFile.exists()) {
                orderFile.delete()
            }

            val cmd = buildGradleCommand(
                gradleCmd = gradleCmd,
                tasks = tasks,
                initScripts = initScripts.getOrElse(emptyList()),
                pluginJar = pluginJarProp.orNull,
                seed = seed,
                noDaemon = noDaemon.getOrElse(false),
                maxWorkers = maxWorkers.orNull
            )

            val pb = ProcessBuilder(cmd)
                .directory(rootDir)
                .redirectErrorStream(true)
            val proc = pb.start()
            val output = proc.inputStream.bufferedReader().readText()
            val exitCode = proc.waitFor()
            val passed = exitCode == 0

            val taskOrder = parseTaskOrder(orderFile)
            val errorSummary = if (passed) null else extractFailureLine(output)
            runs.add(SeedRun(seed, passed, exitCode, taskOrder, errorSummary))

            val status = if (passed) "PASS" else "FAIL"
            logger.lifecycle("[rewind] rewindCheckBuild seed=$seed -> $status (tasks=${taskOrder.size})")
        }

        val passingRuns = runs.filter { it.passed }
        val failingRuns = runs.filter { !it.passed }
        val flaky = passingRuns.isNotEmpty() && failingRuns.isNotEmpty()
        val conflictingPairs = computeConflictingPairs(passingRuns, failingRuns)

        reportFile.parentFile.mkdirs()
        reportFile.writeText(
            formatFlakinessJson(
                buildTasks = tasks,
                baseSeed = startSeed,
                runs = runs,
                flaky = flaky,
                conflictingPairs = conflictingPairs
            )
        )

        logger.lifecycle(
            "[rewind] rewindCheckBuild summary: passed=${passingRuns.size}/$numSeeds, " +
                "failed=${failingRuns.size}/$numSeeds, flaky=$flaky"
        )
        for (pair in conflictingPairs) {
            logger.lifecycle(
                "[rewind] Conflicting task pair: (${pair.earlierInPass}, ${pair.laterInPass}) " +
                    "[passed ${pair.passingCount}x in order, failed ${pair.failingCount}x when flipped]"
            )
        }
        logger.lifecycle("[rewind] Build flakiness report: file://${reportFile.absolutePath}")

        if (failingRuns.isNotEmpty()) {
            throw GradleException(
                "rewindCheckBuild detected build failures (${failingRuns.size}/$numSeeds seeds failed). " +
                    "Report: file://${reportFile.absolutePath}"
            )
        }
    }

    private fun parseTaskOrder(orderFile: File): List<String> {
        if (!orderFile.isFile) return emptyList()
        return orderFile.readLines()
            .asSequence()
            .map { it.trim() }
            .filter { it.isNotEmpty() && !it.startsWith("#") }
            .map { it.substringBefore('\t').trim() }
            .filter { it.isNotEmpty() }
            .toList()
    }

    private fun extractFailureLine(output: String): String? {
        val lines = output.lines().map { it.trim() }.filter { it.isNotEmpty() }
        val whatWentWrongIdx = lines.indexOfFirst { it.startsWith("* What went wrong:") }
        if (whatWentWrongIdx >= 0) {
            val section = lines.drop(whatWentWrongIdx + 1)
            return section.firstOrNull { it.startsWith("> ") }
                ?: section.firstOrNull { it.startsWith("Execution failed") }
                ?: section.firstOrNull()
        }
        return lines.firstOrNull { it.startsWith("> ") && !it.startsWith("> Task ") }
            ?: lines.lastOrNull { it.contains("FAILED") || it.contains("Exception") }
            ?: lines.lastOrNull()
    }

    private fun computeConflictingPairs(
        passingRuns: List<SeedRun>,
        failingRuns: List<SeedRun>
    ): List<ConflictingTaskPair> {
        if (passingRuns.isEmpty() || failingRuns.isEmpty()) return emptyList()

        val passingTasks = passingRuns.flatMap { it.taskOrder }.toSortedSet()
        val pairs = mutableListOf<ConflictingTaskPair>()
        for (a in passingTasks) {
            for (b in passingTasks) {
                if (a == b) continue
                val passAlwaysBefore = passingRuns.all { run ->
                    val ia = run.pos[a]
                    val ib = run.pos[b]
                    ia != null && ib != null && ia < ib
                }
                if (!passAlwaysBefore) continue

                val failFlippedCount = failingRuns.count { run ->
                    val ib = run.pos[b]
                    val ia = run.pos[a]
                    ib != null && (ia == null || ib < ia)
                }
                if (failFlippedCount > 0) {
                    pairs.add(
                        ConflictingTaskPair(
                            earlierInPass = a,
                            laterInPass = b,
                            passingCount = passingRuns.size,
                            failingCount = failFlippedCount
                        )
                    )
                }
            }
        }
        return pairs.sortedWith(
            compareByDescending<ConflictingTaskPair> { it.failingCount }
                .thenBy { it.earlierInPass }
                .thenBy { it.laterInPass }
        )
    }

    private fun formatFlakinessJson(
        buildTasks: List<String>,
        baseSeed: Long,
        runs: List<SeedRun>,
        flaky: Boolean,
        conflictingPairs: List<ConflictingTaskPair>
    ): String {
        val passedCount = runs.count { it.passed }
        val failedCount = runs.size - passedCount
        val sb = StringBuilder()
        sb.append("{\n")
        sb.append("  \"build_tasks\": [${buildTasks.joinToString(", ") { jsonString(it) }}],\n")
        sb.append("  \"base_seed\": $baseSeed,\n")
        sb.append("  \"seeds_run\": ${runs.size},\n")
        sb.append("  \"passed\": $passedCount,\n")
        sb.append("  \"failed\": $failedCount,\n")
        sb.append("  \"flaky\": $flaky,\n")
        sb.append("  \"conflicting_task_pairs\": [")
        if (conflictingPairs.isEmpty()) {
            sb.append("],\n")
        } else {
            sb.append("\n")
            conflictingPairs.forEachIndexed { idx, p ->
                val comma = if (idx + 1 < conflictingPairs.size) "," else ""
                sb.append("    {\n")
                sb.append("      \"earlier_in_pass\": ${jsonString(p.earlierInPass)},\n")
                sb.append("      \"later_in_pass\": ${jsonString(p.laterInPass)},\n")
                sb.append("      \"passing_count\": ${p.passingCount},\n")
                sb.append("      \"failing_count\": ${p.failingCount}\n")
                sb.append("    }$comma\n")
            }
            sb.append("  ],\n")
        }
        sb.append("  \"output_variants\": [],\n")
        sb.append("  \"runs\": [")
        if (runs.isEmpty()) {
            sb.append("]\n")
        } else {
            sb.append("\n")
            runs.forEachIndexed { idx, r ->
                val comma = if (idx + 1 < runs.size) "," else ""
                sb.append("    {\n")
                sb.append("      \"seed\": ${r.seed},\n")
                sb.append("      \"passed\": ${r.passed},\n")
                sb.append("      \"exit_code\": ${r.exitCode},\n")
                sb.append("      \"task_order\": [${r.taskOrder.joinToString(", ") { jsonString(it) }}],\n")
                sb.append("      \"error_summary\": ${r.errorSummary?.let { jsonString(it) } ?: "null"}\n")
                sb.append("    }$comma\n")
            }
            sb.append("  ]\n")
        }
        sb.append("}\n")
        return sb.toString()
    }

    private fun jsonString(value: String): String {
        val out = StringBuilder(value.length + 2)
        out.append('"')
        for (ch in value) {
            when (ch) {
                '\\' -> out.append("\\\\")
                '"' -> out.append("\\\"")
                '\n' -> out.append("\\n")
                '\r' -> out.append("\\r")
                '\t' -> out.append("\\t")
                else -> {
                    if (ch.code < 0x20) {
                        out.append("\\u%04x".format(ch.code))
                    } else {
                        out.append(ch)
                    }
                }
            }
        }
        out.append('"')
        return out.toString()
    }

    internal companion object {
        private val TASK_SPLIT_REGEX = Regex("[,\\s]+")

        internal fun parseBuildTasks(raw: String?): List<String> {
            return raw
                ?.trim()
                ?.split(TASK_SPLIT_REGEX)
                ?.filter { it.isNotEmpty() }
                .orEmpty()
        }

        internal fun buildGradleCommand(
            gradleCmd: String,
            tasks: List<String>,
            initScripts: List<String>,
            pluginJar: String?,
            seed: Long,
            noDaemon: Boolean,
            maxWorkers: Int?
        ): List<String> {
            val cmd = mutableListOf(gradleCmd)
            cmd.addAll(tasks)
            for (scriptPath in initScripts) {
                cmd.add("-I")
                cmd.add(scriptPath)
            }
            pluginJar?.takeIf { it.isNotBlank() }?.let { pj ->
                cmd.add("-Drewind.pluginJar=$pj")
            }
            if (noDaemon) {
                cmd.add("--no-daemon")
            }
            if (maxWorkers != null && maxWorkers > 0) {
                cmd.add("--max-workers=$maxWorkers")
            }
            cmd.addAll(
                listOf(
                    "--rerun-tasks",
                    "--no-build-cache",
                    "-Prewind.taskOrderSeed=$seed",
                    "--console=plain"
                )
            )
            return cmd
        }
    }
}

internal object RewindTaskSupport {
    private val PREFERRED_TEST_SUFFIXES = listOf("Test", "Tests", "Spec", "IT")

    internal data class TargetCheckResult(
        val target: String,
        val exitCode: Int,
        val stdout: String,
        val stderr: String
    )

    fun nextRandom63BitSeed(): Long =
        java.util.concurrent.ThreadLocalRandom.current().nextLong(0L, Long.MAX_VALUE)

    fun discoverTargets(testClassesDirs: Iterable<File>, targetFilter: String?): List<String> {
        val filter = targetFilter?.takeIf { it.isNotBlank() }
        if (filter != null && filter.contains("#")) {
            return listOf(filter)
        }
        val discovered = mutableListOf<String>()
        for (dir in testClassesDirs) {
            if (!dir.isDirectory) continue
            dir.walkTopDown()
                .filter { it.isFile && it.name.endsWith(".class") && !it.name.contains('$') }
                .sortedBy { it.relativeTo(dir).path }
                .forEach { clsFile ->
                    val rel = clsFile.relativeTo(dir).path.removeSuffix(".class").replace(File.separatorChar, '.')
                    if (!isAbstractOrInterfaceClass(clsFile)) {
                        if (filter == null || rel.contains(filter)) {
                            discovered.add(rel)
                        }
                    }
                }
        }
        if (filter != null && !filter.endsWith(".")) {
            return discovered
        }
        val preferred = discovered.filter { fqn ->
            val simpleName = fqn.substringAfterLast('.')
            PREFERRED_TEST_SUFFIXES.any { simpleName.endsWith(it) }
        }
        return preferred.ifEmpty { discovered }
    }

    internal fun isAbstractOrInterfaceClass(clsFile: File): Boolean {
        return runCatching {
            java.io.DataInputStream(clsFile.inputStream().buffered()).use { dis ->
                val magic = dis.readInt()
                if (magic != 0xCAFEBABE.toInt()) {
                    return false
                }
                dis.readUnsignedShort() // minor_version
                dis.readUnsignedShort() // major_version
                val cpCount = dis.readUnsignedShort()
                var i = 1
                while (i < cpCount) {
                    when (dis.readUnsignedByte()) {
                        1 -> skipFully(dis, dis.readUnsignedShort())
                        3, 4, 9, 10, 11, 12, 17, 18 -> skipFully(dis, 4)
                        5, 6 -> {
                            skipFully(dis, 8)
                            i++
                        }
                        7, 8, 16, 19, 20 -> skipFully(dis, 2)
                        15 -> skipFully(dis, 3)
                        else -> return false
                    }
                    i++
                }
                val accessFlags = dis.readUnsignedShort()
                (accessFlags and 0x0600) != 0
            }
        }.getOrDefault(false)
    }

    private fun skipFully(dis: java.io.DataInputStream, bytes: Int) {
        var remaining = bytes
        while (remaining > 0) {
            val skipped = dis.skipBytes(remaining)
            if (skipped <= 0) {
                dis.readByte()
                remaining--
            } else {
                remaining -= skipped
            }
        }
    }

    fun resolveGradleCommand(rootDir: File): String {
        val isWindows = System.getProperty("os.name").lowercase().contains("win")
        val wrapperName = if (isWindows) "gradlew.bat" else "gradlew"
        val wrapper = File(rootDir, wrapperName)
        if (wrapper.isFile && (isWindows || wrapper.canExecute())) {
            return wrapper.absolutePath
        }
        return if (isWindows) "gradle.bat" else "gradle"
    }
    fun resolveRewindBinary(configured: String, rootDir: File): String {
        val explicit = File(configured)
        if (explicit.isFile && explicit.canExecute()) {
            return explicit.absolutePath
        }
        val pathDirs = (System.getenv("PATH") ?: "").split(File.pathSeparator)
        for (dir in pathDirs) {
            if (dir.isBlank()) continue
            val candidate = File(dir, configured)
            if (candidate.isFile && candidate.canExecute()) {
                return candidate.absolutePath
            }
        }
        val searchRoots = listOfNotNull(rootDir, rootDir.parentFile, rootDir.parentFile?.parentFile)
        for (root in searchRoots) {
            for (rel in listOf("target/release/rewindjvm", "target/debug/rewindjvm")) {
                val candidate = File(root, rel)
                if (candidate.isFile && candidate.canExecute()) {
                    return candidate.absolutePath
                }
            }
        }
        throw GradleException(
            "Could not locate '$configured' binary on PATH or under target/{release,debug}/rewindjvm. " +
                "Build Rust CLI with `cargo build --release` or run `./gradlew test -Prewind.enabled=true`."
        )
    }

    fun writeHtmlReport(reportFile: File, storeDir: File, targets: List<String>, jsonOutput: String, exitCode: Int) {
        val results = targets.map { target ->
            TargetCheckResult(target = target, exitCode = exitCode, stdout = jsonOutput, stderr = "")
        }
        writeCombinedHtmlReport(reportFile, storeDir, results)
    }

    fun writeCombinedHtmlReport(reportFile: File, storeDir: File, results: List<TargetCheckResult>) {
        reportFile.parentFile.mkdirs()
        val anyFailed = results.any { it.exitCode != 0 }
        val passedCount = results.count { it.exitCode == 0 }
        val statusClass = if (!anyFailed) "status-pass" else "status-fail"
        val statusText = if (!anyFailed) {
            "PASS ($passedCount/${results.size} targets)"
        } else {
            "FAIL (${results.size - passedCount}/${results.size} targets failed)"
        }

        val runLinks = storeDir.listFiles()
            ?.filter { it.isDirectory }
            ?.sortedBy { it.name }
            ?.joinToString("\n") { runDir ->
                val runJson = File(runDir, "run.json")
                val eventsJsonl = File(runDir, "events.jsonl")
                val runJsonLink = if (runJson.exists()) "<a href=\"file://${runJson.absolutePath}\">run.json</a>" else ""
                val eventsLink = if (eventsJsonl.exists()) "<a href=\"file://${eventsJsonl.absolutePath}\">events.jsonl</a>" else ""
                "<li><strong>${escapeHtml(runDir.name)}</strong>: $runJsonLink $eventsLink</li>"
            } ?: ""

        val targetItems = results.joinToString("\n") { res ->
            val cls = if (res.exitCode == 0) "status-pass" else "status-fail"
            val label = if (res.exitCode == 0) "PASS" else "FAIL (exit=${res.exitCode})"
            "<li><code>${escapeHtml(res.target)}</code> — <strong class=\"$cls\">$label</strong></li>"
        }

        val rawOutputs = results.joinToString("\n") { res ->
            val cls = if (res.exitCode == 0) "status-pass" else "status-fail"
            val label = if (res.exitCode == 0) "PASS" else "FAIL (exit=${res.exitCode})"
            "<h3><code>${escapeHtml(res.target)}</code> (<span class=\"$cls\">$label</span>)</h3>\n" +
                "<pre>${escapeHtml(res.stdout)}</pre>"
        }

        val html = """
            <!DOCTYPE html>
            <html lang="en">
            <head>
              <meta charset="UTF-8"/>
              <title>RewindJVM Report</title>
              <style>
                body { font-family: -apple-system, BlinkMacSystemFont, sans-serif; margin: 2rem; color: #1f2328; }
                code, pre { background: #f6f8fa; padding: 0.25rem 0.5rem; border-radius: 4px; }
                .status-pass { color: #1a7f37; }
                .status-fail { color: #cf222e; }
              </style>
            </head>
            <body>
              <h1>RewindJVM Deterministic Concurrency Report</h1>
              <p>Status: <strong class="$statusClass">$statusText</strong></p>
              <h2>Targets</h2>
              <ul>$targetItems</ul>
              <h2>Stored Runs</h2>
              <ul>$runLinks</ul>
              <h2>Raw Output</h2>
              $rawOutputs
            </body>
            </html>
        """.trimIndent()
        reportFile.writeText(html)
    }

    private fun escapeHtml(s: String): String =
        s.replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;")
}
