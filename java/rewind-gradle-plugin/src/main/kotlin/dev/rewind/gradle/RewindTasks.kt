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

    /** `rewindjvm check --jobs` (parallel worker JVMs); does not change results, so not an input. */
    @get:Internal
    abstract val jobs: Property<Int>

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

    @get:Input
    @get:Optional
    abstract val collectionShuffle: Property<Boolean>

    @get:Input
    @get:Optional
    abstract val checkStaticMutation: Property<Boolean>

    @get:Input
    @get:Optional
    abstract val detectPortLeaks: Property<Boolean>

    @get:Input
    @get:Optional
    abstract val detectCheckThenAct: Property<Boolean>

    @get:Input
    @get:Optional
    abstract val detectFragileAsserts: Property<Boolean>

    @get:Input
    @get:Optional
    abstract val shuffleClasspath: Property<Boolean>

    @get:Input
    @get:Optional
    abstract val workerSeed: Property<Long>

    @get:Internal
    abstract val declaredTestInputsFile: RegularFileProperty

    @get:Internal
    abstract val declaredTestInputPaths: ListProperty<String>

    /**
     * Input files of the test task rewindCheck mirrors. Not fingerprinted, but a task dependency
     * (see init): the producers of the test task's inputs (e.g. Spring AOT `aotTestClasses`,
     * generated fixtures) must run before rewindCheck reads the collection (F-FRAME-05).
     */
    @get:Internal
    abstract val declaredTestInputFiles: ConfigurableFileCollection

    init {
        dependsOn(declaredTestInputFiles)
    }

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
        RewindTaskSupport.logResolvedBinary(bin, logger)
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
        RewindTaskSupport.ensureSelfIgnoringRewindDir(store)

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
        // Without --jobs the CLI starts one worker JVM per CPU; follow Gradle's --max-workers instead.
        jobs.orNull?.takeIf { it > 0 }?.let { baseCmd.addAll(listOf("--jobs", it.toString())) }
        if (debug.get()) baseCmd.add("--debug")
        baseCmd.addAll(listOf("--keep-passing", if (keepPassing.getOrElse(false)) "1" else "0"))
        if (collectionShuffle.getOrElse(false)) baseCmd.add("--collection-shuffle")
        if (checkStaticMutation.getOrElse(false)) baseCmd.add("--check-static-mutation")
        if (detectPortLeaks.getOrElse(false)) baseCmd.add("--detect-port-leaks")
        if (detectCheckThenAct.getOrElse(false)) baseCmd.add("--detect-check-then-act")
        if (detectFragileAsserts.getOrElse(false)) baseCmd.add("--detect-fragile-asserts")
        if (shuffleClasspath.getOrElse(false)) baseCmd.add("--shuffle-classpath")
        // JVM args always start with '-': `rewindjvm` (clap) rejects them as a separate token
        // after `--jvm-arg`, so they are passed as one `--jvm-arg=<value>` token.
        workerSeed.orNull?.let { baseCmd.add(RewindTaskSupport.jvmArgToken("-Drewind.workerSeed=$it")) }
        for (arg in jvmArgs.getOrElse(emptyList())) {
            baseCmd.add(RewindTaskSupport.jvmArgToken(arg))
        }

        val configuredJavaHome = javaHomeProp.orNull?.takeIf { it.isNotBlank() }
        val declaredInputsManifestPath: String? = if (declaredTestInputsFile.isPresent) {
            val manifest = declaredTestInputsFile.get().asFile
            val declaredPaths = linkedSetOf<String>()
            fun addNormalizedPath(file: File?) {
                if (file == null) return
                val normalized = runCatching { file.canonicalFile.toPath().normalize().toString() }
                    .getOrElse { file.toPath().normalize().toAbsolutePath().toString() }
                if (normalized.isNotBlank()) {
                    declaredPaths.add(normalized)
                }
            }
            testClassesDirs.files.forEach(::addNormalizedPath)
            testClasspath.files.forEach(::addNormalizedPath)
            declaredTestInputFiles.files.forEach(::addNormalizedPath)
            declaredTestInputPaths.getOrElse(emptyList())
                .filter { it.isNotBlank() }
                .forEach { addNormalizedPath(File(it)) }
            (configuredJavaHome ?: System.getProperty("java.home"))
                ?.takeIf { it.isNotBlank() }
                ?.let { addNormalizedPath(File(it)) }
            manifest.parentFile?.mkdirs()
            manifest.writeText(
                declaredPaths.sorted().joinToString("\n", postfix = if (declaredPaths.isEmpty()) "" else "\n")
            )
            baseCmd.add(RewindTaskSupport.jvmArgToken("-Drewind.declaredTestInputs=${manifest.absolutePath}"))
            manifest.absolutePath
        } else {
            null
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
            if (declaredInputsManifestPath != null) {
                pb.environment()["REWIND_DECLARED_TEST_INPUTS"] = declaredInputsManifestPath
            }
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
            val capture = RewindTaskSupport.runProcessWithOutputDetailed(proc)
            val exitCode = capture.exitCode
            val stdout = capture.stdout
            val stderr = capture.stderr

            if (stderr.isNotBlank()) {
                logger.warn(stderr.trim())
            }
            val result = RewindTaskSupport.TargetCheckResult(target, exitCode, stdout, stderr)
            logger.lifecycle("[rewind] check $target -> ${RewindTaskSupport.statusLabel(result)}")
            if (stdout.isNotBlank()) {
                logger.lifecycle(stdout)
            }
            results.add(result)
        }

        val reportFile = reportHtml.get().asFile
        RewindTaskSupport.writeCombinedHtmlReport(reportFile, store, results)
        logger.lifecycle("[rewind] HTML report: file://${reportFile.absolutePath}")

        val verdicts = results.associateWith { RewindTaskSupport.classifyCheckResult(it) }
        val testFailures = results.filter { verdicts[it]?.kind == RewindTaskSupport.CheckKind.TEST_FAILURE }
        val notRun = results.filter { verdicts[it]?.kind == RewindTaskSupport.CheckKind.NOT_RUN }
        val passedCount = results.size - testFailures.size - notRun.size
        logger.lifecycle(
            "[rewind] rewindCheck summary: passed=$passedCount/${results.size}, " +
                "failed=${testFailures.size}/${results.size}, errors=${notRun.size}/${results.size}"
        )

        if (testFailures.isNotEmpty() || notRun.isNotEmpty()) {
            if (useAutoSeed && effectiveSeed != null) {
                for (fail in testFailures) {
                    logger.lifecycle("[rewind] Reproduce with: ./gradlew $path -Prewind.test=${fail.target} -Prewind.seed=$effectiveSeed")
                }
            }
            val parts = mutableListOf<String>()
            if (testFailures.isNotEmpty()) {
                val failSummary = testFailures.joinToString(", ") { "${it.target} (exitCode=${it.exitCode})" }
                parts.add("rewindCheck detected concurrency failures in ${testFailures.size}/${results.size} target(s): $failSummary")
            }
            if (notRun.isNotEmpty()) {
                val errSummary = notRun.joinToString("; ") { "${it.target} (${verdicts[it]?.reason})" }
                parts.add(
                    "rewindCheck: rewind could not run ${notRun.size}/${results.size} target(s) " +
                        "(tool or harness error, not a test failure): $errSummary"
                )
            }
            throw GradleException(parts.joinToString(". ") + ". Report: file://${reportFile.absolutePath}")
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
        val exitCode = RewindTaskSupport.waitForInheritedProcess(proc)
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
        val exitCode = RewindTaskSupport.waitForInheritedProcess(proc)
        if (exitCode != 0) {
            throw GradleException("rewindFork exited with code $exitCode for runId=$id from=$from")
        }
    }
}

/**
 * Runs a list of Gradle build tasks across multiple task-order seeds to detect missing task
 * dependencies and flaky build failures, emitting `build-flakiness.json`.
 */
abstract class RewindCheckBuildTask : DefaultTask(), RewindNestedBuildTask {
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

    init {
        taskOrderFile.convention(project.layout.buildDirectory.file("reports/rewind/task-order.txt"))
    }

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

    @get:Input
    @get:Optional
    abstract val auditOutputs: Property<Boolean>

    @get:Input
    @get:Optional
    abstract val outputFiles: Property<String>

    @get:Input
    @get:Optional
    abstract val workerSeed: Property<Long>

    @get:Internal
    abstract val gradleHomeDir: DirectoryProperty

    @get:Internal
    abstract val hermeticityReportJson: RegularFileProperty

    @get:OutputFile
    abstract val reportJson: RegularFileProperty

    internal data class SeedRun(
        val seed: Long,
        val passed: Boolean,
        val exitCode: Int,
        val taskOrder: List<String>,
        val errorSummary: String?,
        val orderEnforced: Boolean = true,
        val orderViolations: List<String> = emptyList(),
        val seedOrderNotEnforcedReason: String? = null
    ) {
        val pos: Map<String, Int> = taskOrder.withIndex().associate { (idx, path) -> path to idx }
    }

    internal data class ParsedTaskOrder(
        val taskOrder: List<String>,
        val orderEnforced: Boolean = false,
        val orderViolations: List<String> = emptyList(),
        val seedOrderNotEnforcedReason: String? = null
    )

    internal data class ConflictingTaskPair(
        val earlierInPass: String,
        val laterInPass: String,
        val passingCount: Int,
        val failingCount: Int
    )

    internal data class OutputVariant(
        val variantIndex: Int,
        val seeds: MutableList<Long>,
        val files: Map<String, String>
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
        val gradleCmd = RewindTaskSupport.resolveGradleCommand(rootDir, gradleHomeDir.orNull?.asFile)

        val explicitPatterns = parseBuildTasks(outputFiles.orNull)
        val shouldAuditOutputs = auditOutputs.getOrElse(false) || explicitPatterns.isNotEmpty()
        val buildRoot = reportFile.parentFile?.parentFile?.parentFile ?: rootDir
        val captureBaseDir = File(buildRoot, "tmp/rewind-check-build")
        if (shouldAuditOutputs) {
            val trustedRoot = RewindStaleOutputCleaner.selectTrustedRoot(rootDir.toPath(), buildRoot.toPath())
            RewindStaleOutputCleaner.prepareCleanDirectoryWithoutFollowingLinks(
                dir = captureBaseDir.toPath(),
                trustedRoot = trustedRoot
            )
        }

        val runs = mutableListOf<SeedRun>()
        val forwardedArgs = RewindNestedBuildSupport.forwardedArgs(this)
        var lastNestedCommand: List<String> = emptyList()
        for (i in 0 until numSeeds) {
            val seed = startSeed + i
            if (orderFile.exists()) {
                orderFile.delete()
            }

            val extraArgs = buildList {
                addAll(forwardedArgs)
                if (shouldAuditOutputs) {
                    val seedCaptureDir = File(captureBaseDir, "seed-$seed")
                    add("--no-configuration-cache")
                    add("-Prewind.auditCaptureDir=${seedCaptureDir.absolutePath}")
                }
                workerSeed.orNull?.let { add("-Prewind.workerSeed=$it") }
            }

            val cmd = buildGradleCommand(
                gradleCmd = gradleCmd,
                tasks = tasks,
                initScripts = initScripts.getOrElse(emptyList()),
                pluginJar = pluginJarProp.orNull,
                seed = seed,
                noDaemon = noDaemon.getOrElse(false),
                maxWorkers = maxWorkers.orNull,
                extraArgs = extraArgs
            )
            lastNestedCommand = cmd

            val pb = ProcessBuilder(cmd)
                .directory(rootDir)
                .redirectErrorStream(true)
            val proc = pb.start()
            val output = proc.inputStream.bufferedReader().readText()
            val exitCode = proc.waitFor()
            val passed = exitCode == 0

            val parsedOrder = parseTaskOrderReport(orderFile)
            val taskOrder = parsedOrder.taskOrder
            val errorSummary = if (passed) null else extractFailureLine(output)
            runs.add(
                SeedRun(
                    seed = seed,
                    passed = passed,
                    exitCode = exitCode,
                    taskOrder = taskOrder,
                    errorSummary = errorSummary,
                    orderEnforced = parsedOrder.orderEnforced,
                    orderViolations = parsedOrder.orderViolations,
                    seedOrderNotEnforcedReason = parsedOrder.seedOrderNotEnforcedReason
                )
            )

            val status = when {
                !passed && !parsedOrder.orderEnforced -> "FAIL_UNENFORCED"
                !passed -> "FAIL"
                !parsedOrder.orderEnforced -> "UNENFORCED"
                else -> "PASS"
            }
            logger.lifecycle(
                "[rewind] rewindCheckBuild seed=$seed -> $status (tasks=${taskOrder.size}, orderEnforced=${parsedOrder.orderEnforced})"
            )
        }

        val passingRuns = runs.filter { it.passed && isEnforcedWithEvidence(it) }
        val unenforcedRuns = runs.filter { it.passed && !isEnforcedWithEvidence(it) }
        val enforcedFailingRuns = runs.filter { !it.passed && isEnforcedWithEvidence(it) }
        val unenforcedFailingRuns = runs.filter { !it.passed && !isEnforcedWithEvidence(it) }
        val failingRuns = runs.filter { !it.passed }
        val passingTaskSet = passingRuns.flatMapTo(HashSet()) { it.taskOrder }
        val comparableFailingRuns = enforcedFailingRuns.filter { f ->
            f.taskOrder.any { it in passingTaskSet }
        }
        val flaky = passingRuns.isNotEmpty() && comparableFailingRuns.isNotEmpty()

        // Every seed failed with the same error: the build does not run under the harness at all, which says
        // nothing about task order (F-BUILD-22). Report harness_error instead of an order finding.
        val harnessError = RewindNestedBuildSupport.uniformFailure(runs)
        if (harnessError != null) {
            val nestedCommand = RewindNestedBuildSupport.formatCommand(lastNestedCommand)
            reportFile.parentFile.mkdirs()
            reportFile.writeText(
                formatFlakinessJson(
                    buildTasks = tasks,
                    baseSeed = startSeed,
                    runs = runs,
                    flaky = false,
                    conflictingPairs = emptyList(),
                    harnessError = harnessError,
                    nestedCommand = nestedCommand
                )
            )
            throw GradleException(
                "rewindCheckBuild: harness_error: all $numSeeds nested build(s) failed with the same error, so this " +
                    "is not a task-order finding; the build does not run under the harness. Nested error: " +
                    "$harnessError. Nested command: $nestedCommand. Report: file://${reportFile.absolutePath}"
            )
        }

        val outputVariants = if (shouldAuditOutputs) {
            collectOutputVariants(captureBaseDir, runs, explicitPatterns)
        } else {
            emptyList()
        }
        val examinedArtifacts = if (shouldAuditOutputs) {
            outputVariants.flatMapTo(LinkedHashSet()) { it.files.keys }.size
        } else {
            0
        }

        val artifactDiffs = mutableListOf<RewindArtifactAuditor.NonReproducibleArtifactReport>()
        if (outputVariants.size > 1) {
            val baseVariant = outputVariants.first()
            val baseSeed = baseVariant.seeds.first()
            val baseCaptureDir = File(captureBaseDir, "seed-$baseSeed")
            val taskByPath = loadTaskByPathFromManifest(File(baseCaptureDir, "task-io-manifest.json"))
            for (vIdx in 1 until outputVariants.size) {
                val variant = outputVariants[vIdx]
                val cmpSeed = variant.seeds.first()
                val cmpCaptureDir = File(captureBaseDir, "seed-$cmpSeed")
                val unionPaths = (baseVariant.files.keys + variant.files.keys).toSortedSet()
                for (relPath in unionPaths) {
                    val report = RewindArtifactAuditor.diffArtifacts(
                        baselineFile = File(File(baseCaptureDir, "outputs"), relPath),
                        comparedFile = File(File(cmpCaptureDir, "outputs"), relPath),
                        artifactPath = relPath,
                        taskPath = taskByPath[relPath],
                        baselineLabel = "seed-$baseSeed",
                        comparedLabel = "seed-$cmpSeed"
                    )
                    if (report != null) {
                        artifactDiffs.add(report)
                    }
                }
            }
        }

        val conflictingPairs = when {
            comparableFailingRuns.isNotEmpty() -> computeConflictingPairs(passingRuns, comparableFailingRuns)
            outputVariants.size > 1 -> {
                val baselineSeeds = outputVariants.first().seeds.toSet()
                val baseRuns = runs.filter { it.seed in baselineSeeds && isEnforcedWithEvidence(it) }
                val diffRuns = runs.filter { it.seed !in baselineSeeds && isEnforcedWithEvidence(it) }
                computeConflictingPairs(baseRuns, diffRuns)
            }
            else -> emptyList()
        }

        reportFile.parentFile.mkdirs()
        reportFile.writeText(
            formatFlakinessJson(
                buildTasks = tasks,
                baseSeed = startSeed,
                runs = runs,
                flaky = flaky,
                conflictingPairs = conflictingPairs,
                outputVariants = outputVariants,
                artifactDiffs = artifactDiffs,
                auditOutputsRequested = shouldAuditOutputs,
                examinedArtifacts = examinedArtifacts
            )
        )

        if (outputVariants.size > 1) {
            val hermFile = hermeticityReportJson.orNull?.asFile
                ?: File(reportFile.parentFile, "hermeticity-report.json")
            hermFile.parentFile.mkdirs()
            hermFile.writeText(
                RewindHermeticityAuditor.buildHermeticityReportJson(
                    mode = "check_build",
                    buildTasks = tasks,
                    seeds = numSeeds,
                    baseSeed = startSeed,
                    taskOverlaps = emptyList(),
                    undeclaredOutputs = emptyList(),
                    cachePoisoningRisks = emptyList(),
                    cacheAudit = RewindHermeticityAuditor.emptyCacheAudit(),
                    nonReproducibleArtifacts = artifactDiffs,
                    orderDependentFailures = RewindHermeticityAuditor.OrderDependentSummary(
                        passedSeeds = passingRuns.map { it.seed },
                        failedSeeds = enforcedFailingRuns.map { it.seed },
                        flaky = flaky,
                        conflictingTaskPairs = conflictingPairs,
                        runs = runs.map {
                            RewindHermeticityAuditor.OrderRunRecord(
                                seed = it.seed,
                                passed = it.passed && isEnforcedWithEvidence(it),
                                exitCode = it.exitCode,
                                errorSummary = it.errorSummary,
                                orderEnforced = it.orderEnforced,
                                buildPassed = it.passed,
                                orderViolations = it.orderViolations,
                                seedOrderNotEnforcedReason = it.seedOrderNotEnforcedReason
                            )
                        },
                        unenforcedSeeds = (unenforcedRuns + unenforcedFailingRuns).map { it.seed }
                    )
                )
            )
            logger.lifecycle("[rewind] Hermeticity report: file://${hermFile.absolutePath}")
        }

        logger.lifecycle(
            "[rewind] rewindCheckBuild summary: passed=${passingRuns.size}/$numSeeds, " +
                "unenforced=${unenforcedRuns.size}/$numSeeds, " +
                "failed=${failingRuns.size}/$numSeeds, " +
                "enforcedFailed=${enforcedFailingRuns.size}/$numSeeds, " +
                "unenforcedFailed=${unenforcedFailingRuns.size}/$numSeeds, " +
                "flaky=$flaky, outputVariants=${outputVariants.size}" +
                if (shouldAuditOutputs) ", examinedArtifacts=$examinedArtifacts" else ""
        )
        if (unenforcedFailingRuns.isNotEmpty() && enforcedFailingRuns.isEmpty()) {
            logger.warn(
                "[rewind] rewindCheckBuild: ${unenforcedFailingRuns.size}/$numSeeds seeded run(s) failed without " +
                    "enforced task ordering or execution evidence; reporting as inconclusive/harness failure " +
                    "instead of a task-order flake."
            )
        } else if (unenforcedRuns.isNotEmpty() && failingRuns.isEmpty() && outputVariants.size <= 1) {
            logger.warn(
                "[rewind] rewindCheckBuild: ${unenforcedRuns.size}/$numSeeds seeded run(s) had taskOrderEnforced=false; " +
                    "reporting status=inconclusive instead of counting unenforced runs as passing."
            )
        } else if (shouldAuditOutputs && examinedArtifacts <= 0 && failingRuns.isEmpty() && outputVariants.size <= 1) {
            logger.warn(
                "[rewind] rewindCheckBuild: output reproducibility audit examined 0 artifacts across $numSeeds run(s); " +
                    "reporting status=inconclusive instead of clean."
            )
        }
        for (pair in conflictingPairs) {
            logger.lifecycle(
                "[rewind] Conflicting task pair: (${pair.earlierInPass}, ${pair.laterInPass}) " +
                    "[passed ${pair.passingCount}x in order, failed ${pair.failingCount}x when flipped]"
            )
        }
        for (diff in artifactDiffs) {
            logger.lifecycle(
                "[rewind] Non-reproducible output '${diff.artifactPath}' " +
                    "(${diff.baselineLabel} vs ${diff.comparedLabel}): ${diff.summaryKinds.joinToString(", ")}"
            )
        }
        logger.lifecycle("[rewind] Build flakiness report: file://${reportFile.absolutePath}")

        if (failingRuns.isNotEmpty()) {
            val failureMessage = if (enforcedFailingRuns.isEmpty()) {
                "rewindCheckBuild: inconclusive/harness failure (${unenforcedFailingRuns.size}/$numSeeds seed(s) " +
                    "failed without enforced task ordering or execution evidence). Report: file://${reportFile.absolutePath}"
            } else {
                "rewindCheckBuild detected build failures (${failingRuns.size}/$numSeeds seeds failed; " +
                    "enforced=${enforcedFailingRuns.size}, unenforced=${unenforcedFailingRuns.size}). " +
                    "Report: file://${reportFile.absolutePath}"
            }
            throw GradleException(failureMessage)
        }
        if (outputVariants.size > 1) {
            throw GradleException(
                "rewindCheckBuild detected ${outputVariants.size} distinct output variants across $numSeeds seeds " +
                    "(${artifactDiffs.size} artifact diff(s)). Report: file://${reportFile.absolutePath}"
            )
        }
    }

    private fun collectOutputVariants(
        captureBaseDir: File,
        runs: List<SeedRun>,
        explicitPatterns: List<String>
    ): List<OutputVariant> {
        val variantsBySignature = LinkedHashMap<Map<String, String>, OutputVariant>()
        for (run in runs) {
            val seedOutputsDir = File(File(captureBaseDir, "seed-${run.seed}"), "outputs")
            val filesMap = LinkedHashMap<String, String>()
            if (seedOutputsDir.isDirectory) {
                val rootPath = seedOutputsDir.canonicalFile.toPath().normalize()
                val collected = mutableListOf<Pair<String, File>>()
                java.nio.file.Files.walk(rootPath).use { stream ->
                    stream.filter { java.nio.file.Files.isRegularFile(it) }.forEach { p ->
                        val rel = rootPath.relativize(p).toString().replace(File.separatorChar, '/')
                        if (!RewindArtifactAuditor.isExcludedArtifactPath(rel, includeTestReports = false)) {
                            if (explicitPatterns.isEmpty() || RewindArtifactAuditor.matchesAnyPattern(rel, explicitPatterns)) {
                                collected.add(rel to p.toFile())
                            }
                        }
                    }
                }
                for ((rel, file) in collected.sortedBy { it.first }) {
                    filesMap[rel] = RewindArtifactAuditor.artifactSignature(file)
                }
            }
            val existing = variantsBySignature[filesMap]
            if (existing != null) {
                existing.seeds.add(run.seed)
            } else {
                variantsBySignature[filesMap] = OutputVariant(
                    variantIndex = variantsBySignature.size,
                    seeds = mutableListOf(run.seed),
                    files = filesMap
                )
            }
        }
        return variantsBySignature.values.toList()
    }

    private fun loadTaskByPathFromManifest(manifestFile: File): Map<String, String> {
        if (!manifestFile.isFile) return emptyMap()
        return runCatching {
            val root = RewindJson.asObject(RewindJson.parse(manifestFile.readText()))
            val entries = RewindHermeticityAuditor.deserializeTaskManifest(RewindJson.asArray(root["tasks"]))
            val map = LinkedHashMap<String, String>()
            for (e in entries) {
                for (path in e.outputFiles.keys) {
                    map[path] = e.taskPath
                }
            }
            map
        }.getOrDefault(emptyMap())
    }

    private fun parseTaskOrder(orderFile: File): List<String> =
        parseTaskOrderReport(orderFile).taskOrder

    private fun extractFailureLine(output: String): String? = RewindNestedBuildSupport.extractFailureSummary(output)

    internal fun formatFlakinessJson(
        buildTasks: List<String>,
        baseSeed: Long,
        runs: List<SeedRun>,
        flaky: Boolean,
        conflictingPairs: List<ConflictingTaskPair>,
        outputVariants: List<OutputVariant> = emptyList(),
        artifactDiffs: List<RewindArtifactAuditor.NonReproducibleArtifactReport> = emptyList(),
        harnessError: String? = null,
        nestedCommand: String? = null,
        auditOutputsRequested: Boolean = false,
        examinedArtifacts: Int = 0
    ): String {
        val passedRuns = runs.filter { it.passed && isEnforcedWithEvidence(it) }
        val unenforcedRuns = runs.filter { it.passed && !isEnforcedWithEvidence(it) }
        val enforcedFailingRuns = runs.filter { !it.passed && isEnforcedWithEvidence(it) }
        val unenforcedFailingRuns = runs.filter { !it.passed && !isEnforcedWithEvidence(it) }
        val failedRuns = runs.filter { !it.passed }
        val passingTaskSet = passedRuns.flatMapTo(HashSet()) { it.taskOrder }
        val hasComparableEnforcedFailure = enforcedFailingRuns.any { f -> f.taskOrder.any { it in passingTaskSet } }
        val effectiveFlaky = flaky && passedRuns.isNotEmpty() && hasComparableEnforcedFailure
        val zeroExaminedOutputs = auditOutputsRequested && examinedArtifacts <= 0
        val status = when {
            harnessError != null -> "harness_error"
            enforcedFailingRuns.isNotEmpty() -> if (effectiveFlaky) "flaky" else "failed"
            outputVariants.size > 1 -> "nondeterministic_outputs"
            unenforcedFailingRuns.isNotEmpty() -> "inconclusive"
            unenforcedRuns.isNotEmpty() -> "inconclusive"
            zeroExaminedOutputs -> "inconclusive"
            else -> "clean"
        }
        val root = linkedMapOf<String, Any?>(
            "status" to status,
            "build_tasks" to buildTasks,
            "base_seed" to baseSeed,
            "seeds_run" to runs.size,
            "passed" to passedRuns.size,
            "unenforced" to unenforcedRuns.size,
            "failed" to failedRuns.size,
            "enforced_failed" to enforcedFailingRuns.size,
            "unenforced_failed" to unenforcedFailingRuns.size,
            "unenforced_seeds" to unenforcedRuns.map { it.seed },
            "enforced_failed_seeds" to enforcedFailingRuns.map { it.seed },
            "unenforced_failed_seeds" to unenforcedFailingRuns.map { it.seed },
            "flaky" to effectiveFlaky,
            "examined_artifacts" to examinedArtifacts,
            "conflicting_task_pairs" to conflictingPairs.map { p ->
                linkedMapOf(
                    "earlier_in_pass" to p.earlierInPass,
                    "later_in_pass" to p.laterInPass,
                    "passing_count" to p.passingCount,
                    "failing_count" to p.failingCount
                )
            },
            "output_variants" to outputVariants.map { v ->
                linkedMapOf(
                    "variant_index" to v.variantIndex,
                    "seeds" to v.seeds,
                    "files" to v.files
                )
            }
        )
        if (artifactDiffs.isNotEmpty()) {
            root["artifact_diffs"] = RewindHermeticityAuditor.serializeArtifactReports(artifactDiffs)
        }
        if (status == "inconclusive") {
            root["inconclusive_reason"] = when {
                unenforcedFailingRuns.isNotEmpty() && unenforcedRuns.isNotEmpty() ->
                    "${unenforcedFailingRuns.size}/${runs.size} seeded run(s) failed without enforced task ordering or execution evidence (harness/inconclusive failure) and ${unenforcedRuns.size}/${runs.size} exited 0 without task-order enforcement."
                unenforcedFailingRuns.isNotEmpty() ->
                    "${unenforcedFailingRuns.size}/${runs.size} seeded run(s) failed without enforced task ordering or execution evidence (harness/inconclusive failure, not a task-order flake)."
                unenforcedRuns.isNotEmpty() ->
                    "${unenforcedRuns.size}/${runs.size} seeded run(s) exited 0 without task-order enforcement (taskOrderEnforced=false)."
                else ->
                    "Output reproducibility audit examined 0 artifacts across ${runs.size} seeded run(s)."
            }
        }
        if (harnessError != null) {
            root["harness_error"] = harnessError
            root["nested_command"] = nestedCommand
        }
        root["runs"] = runs.map { r ->
            val enforcedWithEvidence = isEnforcedWithEvidence(r)
            linkedMapOf<String, Any?>(
                "seed" to r.seed,
                "passed" to (r.passed && enforcedWithEvidence),
                "build_passed" to r.passed,
                "exit_code" to r.exitCode,
                "order_enforced" to r.orderEnforced,
                "classification" to when {
                    !r.passed -> "failed"
                    !enforcedWithEvidence -> "unenforced"
                    else -> "passed"
                },
                "task_order" to r.taskOrder,
                "error_summary" to r.errorSummary
            ).apply {
                if (!r.passed) {
                    put("failure_classification", if (enforcedWithEvidence) "enforced" else "unenforced_harness")
                }
                if (r.seedOrderNotEnforcedReason != null) {
                    put("seed_order_not_enforced", r.seedOrderNotEnforcedReason)
                }
                if (r.orderViolations.isNotEmpty()) {
                    put("order_violations", r.orderViolations)
                }
            }
        }
        return RewindJson.write(root)
    }

    internal companion object {
        private val TASK_SPLIT_REGEX = Regex("[,\\s]+")

        internal fun parseTaskOrderReport(orderFile: File): ParsedTaskOrder {
            if (!orderFile.isFile) {
                return ParsedTaskOrder(
                    taskOrder = emptyList(),
                    orderEnforced = false,
                    seedOrderNotEnforcedReason = "missing_task_order_report"
                )
            }
            var hasNonEmptyContent = false
            var explicitEnforced: Boolean? = null
            var notEnforcedReason: String? = null
            var reportedViolationCount: Int? = null
            val violations = mutableListOf<String>()
            val taskOrder = mutableListOf<String>()
            for (rawLine in orderFile.readLines()) {
                val line = rawLine.trim()
                if (line.isEmpty()) continue
                hasNonEmptyContent = true
                if (line.startsWith("#")) {
                    val body = line.removePrefix("#").trim()
                    val header = if (body.startsWith("rewind ")) body.removePrefix("rewind ").trim() else body
                    when {
                        header.startsWith("taskOrderEnforced=") -> {
                            val raw = header.removePrefix("taskOrderEnforced=").trim()
                            if (raw.equals("false", ignoreCase = true)) {
                                explicitEnforced = false
                            } else if (raw.equals("true", ignoreCase = true) && explicitEnforced == null) {
                                explicitEnforced = true
                            }
                        }
                        header.startsWith("seedOrderNotEnforced=") -> {
                            val reason = header.removePrefix("seedOrderNotEnforced=").trim()
                            if (reason.isNotEmpty()) {
                                notEnforcedReason = reason
                            }
                        }
                        header.startsWith("orderViolations=") -> {
                            reportedViolationCount = header.removePrefix("orderViolations=").trim().toIntOrNull()
                        }
                        header.startsWith("orderViolation=") -> {
                            val violation = header.removePrefix("orderViolation=").trim()
                            if (violation.isNotEmpty()) {
                                violations.add(violation)
                            }
                        }
                        header == "cleanedStaleOutputs=unperformed" -> {
                            explicitEnforced = false
                            if (notEnforcedReason == null) {
                                notEnforcedReason = "clean_stale_outputs_unperformed"
                            }
                        }
                        header.startsWith("cleanStaleOutputsUnperformed=") -> {
                            val reason = header.removePrefix("cleanStaleOutputsUnperformed=").trim()
                            explicitEnforced = false
                            if (reason.isNotEmpty()) {
                                notEnforcedReason = "clean_stale_outputs_unperformed:$reason"
                                violations.add("cleanStaleOutputs unperformed: $reason")
                            }
                        }
                        header == "cleanedStaleOutputs=incomplete" -> {
                            explicitEnforced = false
                            if (notEnforcedReason == null) {
                                notEnforcedReason = "clean_stale_outputs_incomplete"
                            }
                        }
                        header.startsWith("cleanStaleOutputsIncomplete=") -> {
                            val reason = header.removePrefix("cleanStaleOutputsIncomplete=").trim()
                            explicitEnforced = false
                            if (reason.isNotEmpty()) {
                                notEnforcedReason = "clean_stale_outputs_incomplete:$reason"
                                violations.add("cleanStaleOutputs incomplete: $reason")
                            }
                        }
                    }
                    continue
                }
                val taskPath = line.substringBefore('\t').trim()
                if (taskPath.isNotEmpty()) {
                    taskOrder.add(taskPath)
                }
            }
            if (!hasNonEmptyContent) {
                return ParsedTaskOrder(
                    taskOrder = emptyList(),
                    orderEnforced = false,
                    seedOrderNotEnforcedReason = "empty_task_order_report"
                )
            }
            if (taskOrder.isEmpty() && explicitEnforced != true && notEnforcedReason == null) {
                notEnforcedReason = "empty_task_order_report"
            } else if (explicitEnforced == null && notEnforcedReason == null) {
                notEnforcedReason = "missing_task_order_enforced_header"
            }
            val dedupedViolations = violations.distinct()
            val enforced = explicitEnforced == true &&
                taskOrder.isNotEmpty() &&
                notEnforcedReason == null &&
                dedupedViolations.isEmpty() &&
                (reportedViolationCount == null || reportedViolationCount <= 0)
            return ParsedTaskOrder(
                taskOrder = taskOrder,
                orderEnforced = enforced,
                orderViolations = dedupedViolations,
                seedOrderNotEnforcedReason = notEnforcedReason
            )
        }

        internal fun parseBuildTasks(raw: String?): List<String> {
            return raw
                ?.trim()
                ?.split(TASK_SPLIT_REGEX)
                ?.filter { it.isNotEmpty() }
                .orEmpty()
        }

        internal fun isEnforcedWithEvidence(run: SeedRun): Boolean =
            run.orderEnforced &&
                run.orderViolations.isEmpty() &&
                run.seedOrderNotEnforcedReason == null &&
                run.taskOrder.isNotEmpty()

        internal fun computeConflictingPairs(
            passingRuns: List<SeedRun>,
            failingRuns: List<SeedRun>
        ): List<ConflictingTaskPair> {
            val validPassing = passingRuns.filter(::isEnforcedWithEvidence)
            val validFailing = failingRuns.filter(::isEnforcedWithEvidence)
            if (validPassing.isEmpty() || validFailing.isEmpty()) return emptyList()

            val passingTasks = validPassing.flatMap { it.taskOrder }.toSortedSet()
            val pairs = mutableListOf<ConflictingTaskPair>()
            for (a in passingTasks) {
                for (b in passingTasks) {
                    if (a == b) continue
                    val passAlwaysBefore = validPassing.all { run ->
                        val ia = run.pos[a]
                        val ib = run.pos[b]
                        ia != null && ib != null && ia < ib
                    }
                    if (!passAlwaysBefore) continue

                    val failFlippedCount = validFailing.count { run ->
                        val ib = run.pos[b]
                        val ia = run.pos[a]
                        ib != null && (ia == null || ib < ia)
                    }
                    if (failFlippedCount > 0) {
                        pairs.add(
                            ConflictingTaskPair(
                                earlierInPass = a,
                                laterInPass = b,
                                passingCount = validPassing.size,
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

        internal fun buildGradleCommand(
            gradleCmd: String,
            tasks: List<String>,
            initScripts: List<String>,
            pluginJar: String?,
            seed: Long,
            noDaemon: Boolean,
            maxWorkers: Int?,
            extraArgs: List<String> = emptyList()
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
            cmd.addAll(extraArgs)
            return cmd
        }
    }
}

/**
 * Full build hermeticity, cache-poisoning, and output reproducibility auditor (`rewindAuditBuild`).
 */
abstract class RewindAuditBuildTask : DefaultTask(), RewindNestedBuildTask {
    @get:Input
    @get:Optional
    abstract val buildTasks: Property<String>

    @get:Input
    abstract val defaultAssembleAvailable: Property<Boolean>

    @get:Input
    abstract val seeds: Property<Int>

    @get:Input
    abstract val baseSeed: Property<Long>

    @get:Input
    @get:Optional
    abstract val outputFiles: Property<String>

    @get:Input
    @get:Optional
    abstract val compareDir: Property<String>

    @get:Input
    abstract val auditCache: Property<Boolean>

    @get:Input
    abstract val auditOutputs: Property<Boolean>

    @get:Input
    abstract val auditTaskOverlap: Property<Boolean>

    @get:Input
    @get:Optional
    abstract val auditConfigLeaks: Property<Boolean>

    @get:Input
    abstract val auditIncludeTestReports: Property<Boolean>

    @get:Input
    abstract val failOnViolation: Property<Boolean>

    @get:Input
    @get:Optional
    abstract val noDaemon: Property<Boolean>

    @get:Input
    @get:Optional
    abstract val maxWorkers: Property<Int>

    @get:Input
    @get:Optional
    abstract val workerSeed: Property<Long>

    @get:Internal
    abstract val initScripts: ListProperty<String>

    @get:Internal
    abstract val pluginJarProp: Property<String>

    @get:Internal
    abstract val gradleHomeDir: DirectoryProperty

    @get:Internal
    abstract val projectRootDir: DirectoryProperty

    @get:Internal
    abstract val taskOrderFile: RegularFileProperty

    init {
        taskOrderFile.convention(project.layout.buildDirectory.file("reports/rewind/task-order.txt"))
    }

    @get:OutputFile
    abstract val reportJson: RegularFileProperty

    @TaskAction
    fun runAuditBuild() {
        val parsedTasks = RewindCheckBuildTask.parseBuildTasks(buildTasks.orNull)
        val tasks = when {
            parsedTasks.isNotEmpty() -> parsedTasks
            defaultAssembleAvailable.getOrElse(false) -> listOf("assemble")
            else -> throw GradleException(
                "rewindAuditBuild requires -Prewind.buildTasks=<task1,task2,...> (no 'assemble' task found)."
            )
        }

        val numSeeds = seeds.get()
        if (numSeeds <= 0) {
            throw GradleException("rewind.seeds must be > 0, got $numSeeds")
        }

        val startSeed = baseSeed.get()
        val rootDir = projectRootDir.get().asFile
        val orderFile = taskOrderFile.get().asFile
        val reportFile = reportJson.get().asFile
        val gradleCmd = RewindTaskSupport.resolveGradleCommand(rootDir, gradleHomeDir.orNull?.asFile)

        val buildRoot = reportFile.parentFile?.parentFile?.parentFile ?: rootDir
        val workDir = File(buildRoot, "tmp/rewind-audit-build")
        RewindStaleOutputCleaner.prepareCleanDirectoryWithoutFollowingLinks(
            dir = workDir.toPath(),
            trustedRoot = RewindStaleOutputCleaner.selectTrustedRoot(rootDir.toPath(), buildRoot.toPath())
        )

        val includeTestReports = auditIncludeTestReports.getOrElse(false)
        val doOverlap = auditTaskOverlap.getOrElse(true)
        val doOutputs = auditOutputs.getOrElse(true)
        val doCache = auditCache.getOrElse(true)
        val doConfigLeaks = auditConfigLeaks.getOrElse(true)
        val ws = workerSeed.orNull

        // Run 0: Serialized (--max-workers=1) full trace + task overlap + I/O manifest
        val run0Dir = File(workDir, "run-0")
        val run0Extra = mutableListOf(
            "--no-configuration-cache",
            "-Prewind.auditCaptureDir=${run0Dir.absolutePath}",
            "-Prewind.auditTraceIo=${doOverlap || doOutputs}",
            "-Prewind.auditTaskOverlap=$doOverlap",
            "-Prewind.auditConfigLeaks=$doConfigLeaks"
        )
        if (ws != null) {
            run0Extra.add("-Prewind.workerSeed=$ws")
        }
        if (includeTestReports) {
            run0Extra.add("-Prewind.auditIncludeTestReports=true")
        }
        val run0 = executeSeedBuild(
            gradleCmd = gradleCmd,
            rootDir = rootDir,
            orderFile = orderFile,
            tasks = tasks,
            seed = startSeed,
            maxWorkersOverride = 1,
            extraArgs = run0Extra
        )
        logger.lifecycle("[rewind] rewindAuditBuild run-0 (seed=$startSeed, max-workers=1) -> ${if (run0.passed) "PASS" else "FAIL"}")

        // Cache / Up-to-date Pass (no --rerun-tasks)
        val run0Manifest = readManifest(File(run0Dir, "task-io-manifest.json"))
        val cacheAudit = if (doCache && run0.passed) {
            val cachePassFile = File(workDir, "cache-pass.json")
            val cacheCmd = buildBaseGradleCommand(
                gradleCmd = gradleCmd,
                tasks = tasks,
                noDaemon = noDaemon.getOrElse(false),
                maxWorkers = maxWorkers.orNull
            ) + buildList {
                add("--no-build-cache")
                add("--no-configuration-cache")
                add("-Prewind.preserveCache=true")
                add("-Prewind.autoSeed=false")
                add("-Prewind.auditCacheCaptureFile=${cachePassFile.absolutePath}")
                if (ws != null) {
                    add("-Prewind.workerSeed=$ws")
                }
                add("--console=plain")
            }
            val proc = ProcessBuilder(cacheCmd).directory(rootDir).redirectErrorStream(true).start()
            proc.inputStream.bufferedReader().readText()
            proc.waitFor()
            analyzeCachePass(cachePassFile, run0Manifest)
        } else {
            RewindHermeticityAuditor.emptyCacheAudit()
        }

        // Runs 1 .. numSeeds - 1 across shuffled task-order seeds
        val runs = mutableListOf(run0)
        val extraRunManifests = mutableListOf<Pair<Int, List<RewindHermeticityAuditor.TaskIoManifestEntry>>>()
        for (i in 1 until numSeeds) {
            val seed = startSeed + i
            val runIDir = File(workDir, "run-$i")
            val extra = mutableListOf(
                "--no-configuration-cache",
                "-Prewind.auditCaptureDir=${runIDir.absolutePath}"
            )
            if (ws != null) {
                extra.add("-Prewind.workerSeed=$ws")
            }
            if (includeTestReports) {
                extra.add("-Prewind.auditIncludeTestReports=true")
            }
            val runI = executeSeedBuild(
                gradleCmd = gradleCmd,
                rootDir = rootDir,
                orderFile = orderFile,
                tasks = tasks,
                seed = seed,
                maxWorkersOverride = maxWorkers.orNull,
                extraArgs = extra
            )
            runs.add(runI)
            extraRunManifests.add(i to readManifest(File(runIDir, "task-io-manifest.json")))
            logger.lifecycle("[rewind] rewindAuditBuild run-$i (seed=$seed) -> ${if (runI.passed) "PASS" else "FAIL"}")
        }

        val taskOverlaps = if (doOverlap) {
            readOverlaps(File(run0Dir, "task-overlaps.json"))
        } else {
            emptyList()
        }
        val configLeaks = if (doConfigLeaks) {
            readConfigLeaks(File(run0Dir, "config-leaks.json"))
        } else {
            emptyList()
        }
        val (undeclaredOutputs, tracerPoisonRisks) = readIoTrace(File(run0Dir, "io-trace.json"))

        val cachePoisoningRisks = buildCachePoisoningRisks(
            tracerPoisonRisks = tracerPoisonRisks,
            taskOverlaps = taskOverlaps,
            run0Manifest = run0Manifest,
            extraRunManifests = extraRunManifests
        )

        val nonReproArtifacts = if (doOutputs) {
            analyzeOutputDiffs(
                workDir = workDir,
                rootDir = rootDir,
                numSeeds = numSeeds,
                run0Manifest = run0Manifest,
                explicitOutputPatterns = RewindCheckBuildTask.parseBuildTasks(outputFiles.orNull),
                compareDirPath = compareDir.orNull,
                includeTestReports = includeTestReports
            )
        } else {
            emptyList()
        }

        val passingRuns = runs.filter { it.passed && RewindCheckBuildTask.isEnforcedWithEvidence(it) }
        val unenforcedRuns = runs.filter { it.passed && !RewindCheckBuildTask.isEnforcedWithEvidence(it) }
        val enforcedFailingRuns = runs.filter { !it.passed && RewindCheckBuildTask.isEnforcedWithEvidence(it) }
        val unenforcedFailingRuns = runs.filter { !it.passed && !RewindCheckBuildTask.isEnforcedWithEvidence(it) }
        val failingRuns = runs.filter { !it.passed }
        val passingTaskSet = passingRuns.flatMapTo(HashSet()) { it.taskOrder }
        val comparableFailingRuns = enforcedFailingRuns.filter { f -> f.taskOrder.any { it in passingTaskSet } }
        val flaky = passingRuns.isNotEmpty() && comparableFailingRuns.isNotEmpty()
        val conflictingPairs = RewindCheckBuildTask.computeConflictingPairs(passingRuns, comparableFailingRuns)
        // All seeds failed identically: the build does not run under the harness (F-BUILD-22).
        val harnessError = RewindNestedBuildSupport.uniformFailure(runs)
        val orderSummary = RewindHermeticityAuditor.OrderDependentSummary(
            passedSeeds = passingRuns.map { it.seed },
            failedSeeds = enforcedFailingRuns.map { it.seed },
            flaky = flaky,
            conflictingTaskPairs = conflictingPairs,
            runs = runs.map {
                RewindHermeticityAuditor.OrderRunRecord(
                    seed = it.seed,
                    passed = it.passed && RewindCheckBuildTask.isEnforcedWithEvidence(it),
                    exitCode = it.exitCode,
                    errorSummary = it.errorSummary,
                    orderEnforced = it.orderEnforced,
                    buildPassed = it.passed,
                    orderViolations = it.orderViolations,
                    seedOrderNotEnforcedReason = it.seedOrderNotEnforcedReason
                )
            },
            unenforcedSeeds = (unenforcedRuns + unenforcedFailingRuns).map { it.seed }
        )

        val reportText = RewindHermeticityAuditor.buildHermeticityReportJson(
            mode = "audit_build",
            buildTasks = tasks,
            seeds = numSeeds,
            baseSeed = startSeed,
            taskOverlaps = taskOverlaps,
            undeclaredOutputs = undeclaredOutputs,
            cachePoisoningRisks = cachePoisoningRisks,
            cacheAudit = cacheAudit,
            nonReproducibleArtifacts = nonReproArtifacts,
            orderDependentFailures = orderSummary,
            configLeaks = configLeaks,
            harnessError = harnessError,
            skippedAuditors = if (unenforcedRuns.isNotEmpty() || unenforcedFailingRuns.isNotEmpty()) {
                listOf("taskOrderEnforcement")
            } else {
                emptyList()
            }
        )
        reportFile.parentFile.mkdirs()
        reportFile.writeText(reportText)

        val totalFindings = taskOverlaps.size +
            undeclaredOutputs.size +
            cachePoisoningRisks.size +
            cacheAudit.notUpToDateOnRerun.size +
            nonReproArtifacts.size +
            configLeaks.size +
            (if (enforcedFailingRuns.isNotEmpty() && harnessError == null) maxOf(1, conflictingPairs.size) else 0)

        if (harnessError != null && totalFindings == 0) {
            logger.lifecycle("[rewind] Hermeticity report: file://${reportFile.absolutePath}")
            throw GradleException(
                "rewindAuditBuild: harness_error: all $numSeeds nested build(s) failed with the same error, so this " +
                    "is not a hermeticity finding; the audited build does not run under the harness. Nested error: " +
                    "$harnessError. Nested command: ${RewindNestedBuildSupport.formatCommand(lastNestedCommand)}. " +
                    "Report: file://${reportFile.absolutePath}"
            )
        }

        logger.lifecycle(
            "[rewind] rewindAuditBuild summary: totalFindings=$totalFindings, " +
                "overlaps=${taskOverlaps.size}, undeclaredOutputs=${undeclaredOutputs.size}, " +
                "cachePoisoningRisks=${cachePoisoningRisks.size}, notUpToDate=${cacheAudit.notUpToDateOnRerun.size}, " +
                "nonReproducibleArtifacts=${nonReproArtifacts.size}, configLeaks=${configLeaks.size}, failedSeeds=${failingRuns.size}/$numSeeds"
        )
        logger.lifecycle("[rewind] Hermeticity report: file://${reportFile.absolutePath}")

        if (failOnViolation.getOrElse(true) && (totalFindings > 0 || failingRuns.isNotEmpty())) {
            throw GradleException(
                "rewindAuditBuild detected $totalFindings hermeticity finding(s) " +
                    "(overlaps=${taskOverlaps.size}, undeclared=${undeclaredOutputs.size}, " +
                    "poisoning=${cachePoisoningRisks.size}, notUpToDate=${cacheAudit.notUpToDateOnRerun.size}, " +
                    "nonRepro=${nonReproArtifacts.size}, configLeaks=${configLeaks.size}, failedSeeds=${failingRuns.size}). " +
                    "Report: file://${reportFile.absolutePath}"
            )
        }
    }

    private fun buildBaseGradleCommand(
        gradleCmd: String,
        tasks: List<String>,
        noDaemon: Boolean,
        maxWorkers: Int?
    ): MutableList<String> {
        val cmd = mutableListOf(gradleCmd)
        cmd.addAll(tasks)
        for (scriptPath in initScripts.getOrElse(emptyList())) {
            cmd.add("-I")
            cmd.add(scriptPath)
        }
        pluginJarProp.orNull?.takeIf { it.isNotBlank() }?.let { pj ->
            cmd.add("-Drewind.pluginJar=$pj")
        }
        if (noDaemon) {
            cmd.add("--no-daemon")
        }
        if (maxWorkers != null && maxWorkers > 0) {
            cmd.add("--max-workers=$maxWorkers")
        }
        cmd.addAll(RewindNestedBuildSupport.forwardedArgs(this))
        return cmd
    }

    /** Last nested seed command line, quoted in the harness_error message. */
    private var lastNestedCommand: List<String> = emptyList()

    private fun executeSeedBuild(
        gradleCmd: String,
        rootDir: File,
        orderFile: File,
        tasks: List<String>,
        seed: Long,
        maxWorkersOverride: Int?,
        extraArgs: List<String>
    ): RewindCheckBuildTask.SeedRun {
        if (orderFile.exists()) {
            orderFile.delete()
        }
        val cmd = RewindCheckBuildTask.buildGradleCommand(
            gradleCmd = gradleCmd,
            tasks = tasks,
            initScripts = initScripts.getOrElse(emptyList()),
            pluginJar = pluginJarProp.orNull,
            seed = seed,
            noDaemon = noDaemon.getOrElse(false),
            maxWorkers = maxWorkersOverride,
            extraArgs = RewindNestedBuildSupport.forwardedArgs(this) + extraArgs
        )
        lastNestedCommand = cmd
        val proc = ProcessBuilder(cmd)
            .directory(rootDir)
            .redirectErrorStream(true)
            .start()
        val output = proc.inputStream.bufferedReader().readText()
        val exitCode = proc.waitFor()
        val passed = exitCode == 0
        val parsedOrder = RewindCheckBuildTask.parseTaskOrderReport(orderFile)
        val errorSummary = if (passed) null else extractFailureLine(output)
        return RewindCheckBuildTask.SeedRun(
            seed = seed,
            passed = passed,
            exitCode = exitCode,
            taskOrder = parsedOrder.taskOrder,
            errorSummary = errorSummary,
            orderEnforced = parsedOrder.orderEnforced,
            orderViolations = parsedOrder.orderViolations,
            seedOrderNotEnforcedReason = parsedOrder.seedOrderNotEnforcedReason
        )
    }

    private fun extractFailureLine(output: String): String? = RewindNestedBuildSupport.extractFailureSummary(output)

    private fun readManifest(file: File): List<RewindHermeticityAuditor.TaskIoManifestEntry> {
        if (!file.isFile) return emptyList()
        return runCatching {
            val obj = RewindJson.asObject(RewindJson.parse(file.readText()))
            RewindHermeticityAuditor.deserializeTaskManifest(RewindJson.asArray(obj["tasks"]))
        }.getOrDefault(emptyList())
    }

    private fun readOverlaps(file: File): List<RewindHermeticityAuditor.TaskOverlapFinding> {
        if (!file.isFile) return emptyList()
        return runCatching {
            val obj = RewindJson.asObject(RewindJson.parse(file.readText()))
            RewindHermeticityAuditor.deserializeTaskOverlaps(RewindJson.asArray(obj["taskOverlaps"]))
        }.getOrDefault(emptyList())
    }

    private fun readConfigLeaks(file: File): List<RewindHermeticityAuditor.ConfigLeakFinding> {
        if (!file.isFile) return emptyList()
        return runCatching {
            val obj = RewindJson.asObject(RewindJson.parse(file.readText()))
            RewindHermeticityAuditor.deserializeConfigLeaks(RewindJson.asArray(obj["configLeaks"]))
        }.getOrDefault(emptyList())
    }

    private fun readIoTrace(
        file: File
    ): Pair<List<RewindHermeticityAuditor.UndeclaredOutputFinding>, List<RewindHermeticityAuditor.CachePoisoningRisk>> {
        if (!file.isFile) return emptyList<RewindHermeticityAuditor.UndeclaredOutputFinding>() to emptyList()
        return runCatching {
            val obj = RewindJson.asObject(RewindJson.parse(file.readText()))
            val undeclared = RewindHermeticityAuditor.deserializeUndeclaredOutputs(
                RewindJson.asArray(obj["undeclaredOutputs"])
            )
            val poison = RewindHermeticityAuditor.deserializeCachePoisoningRisks(
                RewindJson.asArray(obj["cachePoisoningRisks"])
            )
            undeclared to poison
        }.getOrDefault(emptyList<RewindHermeticityAuditor.UndeclaredOutputFinding>() to emptyList())
    }

    private fun analyzeCachePass(
        cachePassFile: File,
        run0Manifest: List<RewindHermeticityAuditor.TaskIoManifestEntry>
    ): RewindHermeticityAuditor.CacheAuditSummary {
        if (!cachePassFile.isFile) return RewindHermeticityAuditor.emptyCacheAudit()
        val obj = runCatching { RewindJson.asObject(RewindJson.parse(cachePassFile.readText())) }
            .getOrDefault(emptyMap())
        val rawTasks = RewindJson.asArray(obj["tasks"])
        val outcomes = rawTasks.mapNotNull { item ->
            val m = item as? Map<*, *> ?: return@mapNotNull null
            val path = RewindJson.asString(m["taskPath"]) ?: return@mapNotNull null
            val outcome = RewindJson.asString(m["outcome"]) ?: "UNKNOWN"
            val isInc = RewindJson.asBoolean(m["isIncremental"])
            val reasons = RewindJson.asStringList(m["executionReasons"])
            RewindHermeticityAuditor.CacheTaskOutcome(path, outcome, isInc, reasons)
        }
        val run0ByPath = run0Manifest.associateBy { it.taskPath }
        val notUpToDate = outcomes.filter { o ->
            if (o.outcome != "EXECUTED") return@filter false
            val meta = run0ByPath[o.taskPath]
            meta == null || (meta.hasActions && !meta.isTestTask)
        }.map { o ->
            val reasonText = if (o.executionReasons.isNotEmpty()) {
                o.executionReasons.joinToString("; ")
            } else {
                "Task executed again on immediate rerun"
            }
            o.copy(
                detail = "Task '${o.taskPath}' was EXECUTED on immediate rerun instead of UP-TO-DATE ($reasonText).",
                remediation = "Remove `upToDateWhen { false }`, declare task outputs, or stabilize volatile @Input properties/files on '${o.taskPath}'."
            )
        }
        return RewindHermeticityAuditor.CacheAuditSummary(
            executed = true,
            totalTasks = outcomes.size,
            upToDateCount = outcomes.count { it.outcome == "UP-TO-DATE" },
            fromCacheCount = outcomes.count { it.outcome == "FROM-CACHE" },
            skippedCount = outcomes.count { it.outcome == "SKIPPED" || it.outcome == "NO-SOURCE" },
            executedCount = outcomes.count { it.outcome == "EXECUTED" },
            notUpToDateOnRerun = notUpToDate
        )
    }

    private fun buildCachePoisoningRisks(
        tracerPoisonRisks: List<RewindHermeticityAuditor.CachePoisoningRisk>,
        taskOverlaps: List<RewindHermeticityAuditor.TaskOverlapFinding>,
        run0Manifest: List<RewindHermeticityAuditor.TaskIoManifestEntry>,
        extraRunManifests: List<Pair<Int, List<RewindHermeticityAuditor.TaskIoManifestEntry>>>
    ): List<RewindHermeticityAuditor.CachePoisoningRisk> {
        val risks = mutableListOf<RewindHermeticityAuditor.CachePoisoningRisk>()
        risks.addAll(tracerPoisonRisks)

        for (ov in taskOverlaps) {
            if (ov.kind == "write_write_overlap") {
                risks.add(
                    RewindHermeticityAuditor.CachePoisoningRisk(
                        kind = "write_write_overlap",
                        taskPath = ov.taskA,
                        otherTaskPath = ov.taskB,
                        detail = ov.detail,
                        affectedPaths = listOf(ov.overlappingPath),
                        remediation = ov.remediation
                    )
                )
            }
        }

        val seenVolatile = HashSet<String>()
        val seenNondet = HashSet<String>()

        for ((runIdx, runIManifest) in extraRunManifests) {
            val runIByTask = runIManifest.associateBy { it.taskPath }
            for (t0 in run0Manifest) {
                if (!t0.hasActions || !t0.didWork || t0.skipped) continue
                val ti = runIByTask[t0.taskPath] ?: continue
                if (!ti.didWork || ti.skipped) continue

                val changedProps = diffKeys(t0.inputProperties, ti.inputProperties)
                val changedInFiles = diffKeys(t0.inputFiles, ti.inputFiles)
                if (changedProps.isNotEmpty() || changedInFiles.isNotEmpty()) {
                    if (seenVolatile.add(t0.taskPath)) {
                        val affected = (changedProps.map { "property:$it" } + changedInFiles).take(10)
                        val sampleChange = changedProps.firstOrNull()?.let { k ->
                            " [$k: '${t0.inputProperties[k]}' -> '${ti.inputProperties[k]}']"
                        } ?: ""
                        risks.add(
                            RewindHermeticityAuditor.CachePoisoningRisk(
                                kind = "volatile_input_property",
                                taskPath = t0.taskPath,
                                otherTaskPath = null,
                                detail = "Task '${t0.taskPath}' inputs changed between run-0 and run-$runIdx " +
                                    "(properties=${changedProps.joinToString().ifEmpty { "none" }}, " +
                                    "files=${changedInFiles.joinToString().ifEmpty { "none" }})$sampleChange.",
                                affectedPaths = affected,
                                remediation = "Remove wall-clock timestamps, random values, or volatile environment data from @Input properties/files of '${t0.taskPath}'."
                            )
                        )
                    }
                } else if (t0.outputFiles != ti.outputFiles) {
                    if (seenNondet.add(t0.taskPath)) {
                        val changedOuts = diffKeys(t0.outputFiles, ti.outputFiles)
                        risks.add(
                            RewindHermeticityAuditor.CachePoisoningRisk(
                                kind = "nondeterministic_output_with_identical_inputs",
                                taskPath = t0.taskPath,
                                otherTaskPath = null,
                                detail = "Task '${t0.taskPath}' had identical inputs between run-0 and run-$runIdx " +
                                    "yet produced different outputs (${changedOuts.joinToString(", ")}).",
                                affectedPaths = changedOuts.take(10),
                                remediation = "Eliminate non-deterministic timestamps, map/directory iteration order, or unseeded randomness inside '${t0.taskPath}'."
                            )
                        )
                    }
                }
            }
        }
        return risks
    }

    private fun diffKeys(a: Map<String, String>, b: Map<String, String>): List<String> {
        val keys = (a.keys + b.keys).toSortedSet()
        return keys.filter { a[it] != b[it] }
    }

    private fun analyzeOutputDiffs(
        workDir: File,
        rootDir: File,
        numSeeds: Int,
        run0Manifest: List<RewindHermeticityAuditor.TaskIoManifestEntry>,
        explicitOutputPatterns: List<String>,
        compareDirPath: String?,
        includeTestReports: Boolean
    ): List<RewindArtifactAuditor.NonReproducibleArtifactReport> {
        val run0Outputs = File(File(workDir, "run-0"), "outputs")
        val taskByPath = LinkedHashMap<String, String>()
        for (e in run0Manifest) {
            for (rel in e.outputFiles.keys) {
                taskByPath[rel] = e.taskPath
            }
        }

        val reports = mutableListOf<RewindArtifactAuditor.NonReproducibleArtifactReport>()
        val seenSignatures = HashSet<String>()

        fun collectFromPair(
            baseDir: File,
            cmpDir: File,
            baseLabel: String,
            cmpLabel: String
        ) {
            val diffs = RewindArtifactAuditor.diffDirectories(
                baselineDir = baseDir,
                comparedDir = cmpDir,
                baselineLabel = baseLabel,
                comparedLabel = cmpLabel,
                includeTestReports = includeTestReports,
                taskByPath = taskByPath
            ).differences
            for (d in diffs) {
                if (explicitOutputPatterns.isNotEmpty() &&
                    !RewindArtifactAuditor.matchesAnyPattern(d.artifactPath, explicitOutputPatterns)
                ) {
                    continue
                }
                val sig = "${d.artifactPath}|${d.kind}|${d.baselineSha256}|${d.comparedSha256}"
                if (seenSignatures.add(sig)) {
                    reports.add(d)
                }
            }
        }

        for (i in 1 until numSeeds) {
            val runIOutputs = File(File(workDir, "run-$i"), "outputs")
            collectFromPair(run0Outputs, runIOutputs, "run-0", "run-$i")
        }

        if (!compareDirPath.isNullOrBlank()) {
            val cmpDir = File(compareDirPath).let { if (it.isAbsolute) it else File(rootDir, compareDirPath) }
            collectFromPair(cmpDir, run0Outputs, cmpDir.name, "run-0")
        }

        return reports
    }
}

/**
 * Compares two files or output directories using `RewindArtifactAuditor` and emits `hermeticity-report.json`.
 */
abstract class RewindDiffArtifactsTask : DefaultTask() {
    @get:Input
    @get:Optional
    abstract val artifactA: Property<String>

    @get:Input
    @get:Optional
    abstract val artifactB: Property<String>

    @get:Input
    abstract val includeTestReports: Property<Boolean>

    @get:Input
    abstract val failOnViolation: Property<Boolean>

    @get:Internal
    abstract val projectRootDir: DirectoryProperty

    @get:OutputFile
    abstract val reportJson: RegularFileProperty

    @TaskAction
    fun runDiffArtifacts() {
        val rawA = artifactA.orNull?.takeIf { it.isNotBlank() }
            ?: throw GradleException("rewindDiffArtifacts requires -Prewind.artifactA=<path>")
        val rawB = artifactB.orNull?.takeIf { it.isNotBlank() }
            ?: throw GradleException("rewindDiffArtifacts requires -Prewind.artifactB=<path>")

        val rootDir = projectRootDir.get().asFile
        val fileA = File(rawA).let { if (it.isAbsolute) it else File(rootDir, rawA) }
        val fileB = File(rawB).let { if (it.isAbsolute) it else File(rootDir, rawB) }

        if (!fileA.exists() && !fileB.exists()) {
            throw GradleException(
                "Neither artifactA ('${fileA.absolutePath}') nor artifactB ('${fileB.absolutePath}') exists."
            )
        }

        val diffs = RewindArtifactAuditor.diffRoots(
            baseline = fileA,
            compared = fileB,
            baselineLabel = fileA.name,
            comparedLabel = fileB.name,
            includeTestReports = includeTestReports.getOrElse(false)
        ).differences

        val reportFile = reportJson.get().asFile
        reportFile.parentFile.mkdirs()
        reportFile.writeText(
            RewindHermeticityAuditor.buildHermeticityReportJson(
                mode = "compare_outputs",
                buildTasks = emptyList(),
                seeds = 1,
                baseSeed = 0L,
                taskOverlaps = emptyList(),
                undeclaredOutputs = emptyList(),
                cachePoisoningRisks = emptyList(),
                cacheAudit = RewindHermeticityAuditor.emptyCacheAudit(),
                nonReproducibleArtifacts = diffs,
                orderDependentFailures = RewindHermeticityAuditor.emptyOrderSummary()
            )
        )

        logger.lifecycle("[rewind] rewindDiffArtifacts compared '${fileA.path}' vs '${fileB.path}': ${diffs.size} diff(s)")
        for (d in diffs) {
            logger.lifecycle("[rewind]   ${d.artifactPath}: ${d.summaryKinds.joinToString(", ")}")
        }
        logger.lifecycle("[rewind] Hermeticity report: file://${reportFile.absolutePath}")

        if (failOnViolation.getOrElse(true) && diffs.isNotEmpty()) {
            throw GradleException(
                "rewindDiffArtifacts found ${diffs.size} non-reproducible artifact diff(s). " +
                    "Report: file://${reportFile.absolutePath}"
            )
        }
    }
}

/**
 * Explains incremental/build-cache misses by snapshotting and diffing task input fingerprints (`rewindExplainCache`).
 */
abstract class RewindExplainCacheTask : DefaultTask(), RewindNestedBuildTask {
    @get:Input
    @get:Optional
    abstract val buildTasks: Property<String>

    @get:Input
    abstract val defaultAssembleAvailable: Property<Boolean>

    @get:Input
    abstract val defaultClassesAvailable: Property<Boolean>

    @get:Input
    @get:Optional
    abstract val baselineFingerprints: Property<String>

    @get:Input
    @get:Optional
    abstract val currentFingerprints: Property<String>

    @get:Input
    @get:Optional
    abstract val noDaemon: Property<Boolean>

    @get:Input
    @get:Optional
    abstract val maxWorkers: Property<Int>

    @get:Input
    @get:Optional
    abstract val workerSeed: Property<Long>

    @get:Internal
    abstract val initScripts: ListProperty<String>

    @get:Internal
    abstract val pluginJarProp: Property<String>

    @get:Internal
    abstract val gradleHomeDir: DirectoryProperty

    @get:Internal
    abstract val projectRootDir: DirectoryProperty

    @get:Internal
    abstract val fingerprintsJson: RegularFileProperty

    @get:Internal
    abstract val prevFingerprintsJson: RegularFileProperty

    @get:OutputFile
    abstract val reportJson: RegularFileProperty

    @TaskAction
    fun runExplainCache() {
        val rootDir = projectRootDir.get().asFile
        val explainFile = reportJson.get().asFile
        val rawBase = baselineFingerprints.orNull?.trim()?.takeIf { it.isNotEmpty() }
        val rawCur = currentFingerprints.orNull?.trim()?.takeIf { it.isNotEmpty() }

        if (rawBase != null || rawCur != null) {
            if (rawBase == null || rawCur == null) {
                throw GradleException(
                    "rewindExplainCache requires both -Prewind.baselineFingerprints and -Prewind.currentFingerprints."
                )
            }
            val baseFile = File(rawBase).let { if (it.isAbsolute) it else File(rootDir, rawBase) }
            val curFile = File(rawCur).let { if (it.isAbsolute) it else File(rootDir, rawCur) }
            if (!baseFile.isFile) {
                throw GradleException("Baseline fingerprints file not found: ${baseFile.absolutePath}")
            }
            if (!curFile.isFile) {
                throw GradleException("Current fingerprints file not found: ${curFile.absolutePath}")
            }
            val report = RewindCacheExplainSupport.diffFingerprintsFiles(baseFile, curFile, explainFile)
            logExplainSummary(report, explainFile)
            return
        }

        val parsedTasks = RewindCheckBuildTask.parseBuildTasks(buildTasks.orNull)
        val tasks = when {
            parsedTasks.isNotEmpty() -> parsedTasks
            defaultAssembleAvailable.getOrElse(false) -> listOf("assemble")
            defaultClassesAvailable.getOrElse(false) -> listOf("classes")
            else -> throw GradleException(
                "rewindExplainCache requires -Prewind.buildTasks=<task1,task2,...> (no 'assemble' or 'classes' task found)."
            )
        }

        val fingerprintsFile = fingerprintsJson.get().asFile
        val prevFile = prevFingerprintsJson.get().asFile
        if (fingerprintsFile.exists()) fingerprintsFile.delete()
        if (prevFile.exists()) prevFile.delete()
        if (explainFile.exists()) explainFile.delete()

        val gradleCmd = RewindTaskSupport.resolveGradleCommand(rootDir, gradleHomeDir.orNull?.asFile)
        val cmd = RewindTaskSupport.buildChildGradleBaseCommand(
            gradleCmd = gradleCmd,
            tasks = tasks,
            initScripts = initScripts.getOrElse(emptyList()),
            pluginJar = pluginJarProp.orNull,
            noDaemon = noDaemon.getOrElse(false),
            maxWorkers = maxWorkers.orNull,
            workerSeed = workerSeed.orNull,
            forwardedArgs = RewindNestedBuildSupport.forwardedArgs(this@RewindExplainCacheTask)
        ) + listOf(
            "--no-configuration-cache",
            "-Prewind.explainCache=true",
            "-Prewind.preserveCache=true",
            "-Prewind.autoSeed=false",
            "--console=plain"
        )

        for (runIdx in 0..1) {
            val proc = ProcessBuilder(cmd)
                .directory(rootDir)
                .redirectErrorStream(true)
                .start()
            val output = proc.inputStream.bufferedReader().readText()
            val exitCode = proc.waitFor()
            logger.lifecycle("[rewind] rewindExplainCache run-$runIdx -> ${if (exitCode == 0) "PASS" else "FAIL (exit=$exitCode)"}")
            if (exitCode != 0) {
                val errLine = RewindTaskSupport.extractFailureLine(output) ?: "exitCode=$exitCode"
                throw GradleException(
                    "rewindExplainCache run-$runIdx failed ($errLine). Report: file://${explainFile.absolutePath}"
                )
            }
        }

        if (!explainFile.isFile) {
            throw GradleException("rewindExplainCache did not produce ${explainFile.absolutePath}")
        }
        val parsed = RewindJson.asObject(RewindJson.parse(explainFile.readText()))
        val summaryObj = RewindJson.asObject(parsed["summary"])
        val misses = RewindJson.asArray(parsed["cacheMisses"])
        logger.lifecycle(
            "[rewind] rewindExplainCache summary: totalTasks=${RewindJson.asInt(summaryObj["totalTasks"])}, " +
                "explainedMisses=${RewindJson.asInt(summaryObj["explainedMissCount"])}, " +
                "upToDate=${RewindJson.asInt(summaryObj["upToDateCount"])}, " +
                "fromCache=${RewindJson.asInt(summaryObj["fromCacheCount"])}, " +
                "changedFiles=${RewindJson.asInt(summaryObj["changedInputFilesCount"])}, " +
                "changedProps=${RewindJson.asInt(summaryObj["changedInputPropertiesCount"])}, " +
                "absPathLeaks=${RewindJson.asInt(summaryObj["absolutePathLeaksCount"])}"
        )
        for (item in misses) {
            val m = RewindJson.asObject(item)
            logger.lifecycle(
                "[rewind]   cache miss ${RewindJson.asString(m["taskPath"])}: ${RewindJson.asString(m["summary"])}"
            )
        }
        logger.lifecycle("[rewind] Cache explain report: file://${explainFile.absolutePath}")
    }

    private fun logExplainSummary(report: RewindCacheExplainSupport.CacheExplainReport, explainFile: File) {
        val s = report.summary
        logger.lifecycle(
            "[rewind] rewindExplainCache summary: totalTasks=${s.totalTasks}, " +
                "explainedMisses=${s.explainedMissCount}, upToDate=${s.upToDateCount}, " +
                "fromCache=${s.fromCacheCount}, changedFiles=${s.changedInputFilesCount}, " +
                "changedProps=${s.changedInputPropertiesCount}, absPathLeaks=${s.absolutePathLeaksCount}"
        )
        for (m in report.cacheMisses) {
            logger.lifecycle("[rewind]   cache miss ${m.taskPath}: ${m.summary}")
        }
        logger.lifecycle("[rewind] Cache explain report: file://${explainFile.absolutePath}")
    }
}

/**
 * Audits code generation and compilation determinism across clean seeded runs (`rewindAuditCodegen`).
 */
abstract class RewindAuditCodegenTask : DefaultTask(), RewindNestedBuildTask {
    @get:Input
    @get:Optional
    abstract val codegenTasks: Property<String>

    @get:Input
    abstract val defaultCodegenTasks: ListProperty<String>

    @get:Input
    abstract val baseSeed: Property<Long>

    @get:Input
    abstract val failOnViolation: Property<Boolean>

    @get:Input
    @get:Optional
    abstract val noDaemon: Property<Boolean>

    @get:Input
    @get:Optional
    abstract val maxWorkers: Property<Int>

    @get:Input
    @get:Optional
    abstract val workerSeed: Property<Long>

    @get:Internal
    abstract val initScripts: ListProperty<String>

    @get:Internal
    abstract val pluginJarProp: Property<String>

    @get:Internal
    abstract val gradleHomeDir: DirectoryProperty

    @get:Internal
    abstract val projectRootDir: DirectoryProperty

    @get:Internal
    abstract val projectDirs: ListProperty<String>

    @get:Input
    @get:Optional
    abstract val projectBuildDirs: ListProperty<String>

    @get:OutputFile
    abstract val reportJson: RegularFileProperty

    private data class CodegenRunRecord(
        val runIndex: Int,
        val seed: Long,
        val passed: Boolean,
        val exitCode: Int,
        val filesCaptured: Int,
        val errorSummary: String?
    )

    @TaskAction
    fun runAuditCodegen() {
        val explicit = RewindCheckBuildTask.parseBuildTasks(codegenTasks.orNull)
        val tasks = if (explicit.isNotEmpty()) explicit else defaultCodegenTasks.getOrElse(emptyList())
        if (tasks.isEmpty()) {
            throw GradleException(
                "rewindAuditCodegen requires -Prewind.codegenTasks=<task1,task2,...> " +
                    "(no compileJava/compileKotlin/compileTestJava/compileTestKotlin tasks discovered)."
            )
        }

        val rootDir = projectRootDir.get().asFile
        val rootCanonPath = rootDir.canonicalFile.toPath().normalize()
        val reportFile = reportJson.get().asFile
        val buildRoot = reportFile.parentFile?.parentFile?.parentFile ?: rootDir
        val workDir = File(buildRoot, "tmp/rewind-codegen-audit")
        RewindStaleOutputCleaner.prepareCleanDirectoryWithoutFollowingLinks(
            dir = workDir.toPath(),
            trustedRoot = RewindStaleOutputCleaner.selectTrustedRoot(rootDir.toPath(), buildRoot.toPath())
        )

        val projDirFiles = projectDirs.getOrElse(listOf(rootDir.absolutePath)).map { File(it) }
        val configuredBuildDirs = projectBuildDirs.orNull.orEmpty().map { File(it) }
        val projectBuildPairs = resolveProjectBuildPairs(projDirFiles, configuredBuildDirs)
        val gradleCmd = RewindTaskSupport.resolveGradleCommand(rootDir, gradleHomeDir.orNull?.asFile)
        val startSeed = baseSeed.get()

        val runRecords = mutableListOf<CodegenRunRecord>()
        val capturedSets = mutableListOf<Set<String>>()
        val seeds = mutableListOf<Long>()

        for (runIndex in 0..1) {
            val seed = startSeed + runIndex
            seeds.add(seed)

            // Clean ONLY <proj>/build/classes and <proj>/build/generated* before each run
            cleanCodegenDirsWithBuildDirs(
                projectBuildPairs = projectBuildPairs,
                rootProjectDir = rootDir
            ) { msg ->
                logger.warn(msg)
            }

            val cmd = RewindTaskSupport.buildChildGradleBaseCommand(
                gradleCmd = gradleCmd,
                tasks = tasks,
                initScripts = initScripts.getOrElse(emptyList()),
                pluginJar = pluginJarProp.orNull,
                noDaemon = noDaemon.getOrElse(false),
                maxWorkers = maxWorkers.orNull,
                workerSeed = workerSeed.orNull,
                forwardedArgs = RewindNestedBuildSupport.forwardedArgs(this@RewindAuditCodegenTask)
            ) + listOf(
                "--rerun-tasks",
                "--no-build-cache",
                "--no-configuration-cache",
                "-Prewind.seed=$seed",
                "-Prewind.taskOrderSeed=$seed",
                "--console=plain"
            )

            val proc = ProcessBuilder(cmd)
                .directory(rootDir)
                .redirectErrorStream(true)
                .start()
            val output = proc.inputStream.bufferedReader().readText()
            val exitCode = proc.waitFor()
            val passed = exitCode == 0
            val errorSummary = if (passed) null else RewindTaskSupport.extractFailureLine(output)

            val snapDir = File(workDir, "run-$runIndex")
            val captured = snapshotCodegenOutputsWithBuildDirs(projectBuildPairs, rootDir, rootCanonPath, snapDir)
            capturedSets.add(captured)
            runRecords.add(
                CodegenRunRecord(
                    runIndex = runIndex,
                    seed = seed,
                    passed = passed,
                    exitCode = exitCode,
                    filesCaptured = captured.size,
                    errorSummary = errorSummary
                )
            )
            logger.lifecycle(
                "[rewind] rewindAuditCodegen run-$runIndex (seed=$seed) -> " +
                    "${if (passed) "PASS" else "FAIL"} (files=${captured.size})"
            )
        }

        val filesCompared = (capturedSets[0] + capturedSets[1]).size
        val diffs = RewindArtifactAuditor.diffDirectories(
            baselineDir = File(workDir, "run-0"),
            comparedDir = File(workDir, "run-1"),
            baselineLabel = "run-0-seed-${seeds[0]}",
            comparedLabel = "run-1-seed-${seeds[1]}",
            includeTestReports = false
        ).differences

        val anyFailed = runRecords.any { !it.passed }
        val status = when {
            anyFailed -> "failed"
            diffs.isNotEmpty() -> "nondeterministic_codegen"
            filesCompared == 0 -> "inconclusive"
            else -> "clean"
        }

        reportFile.parentFile.mkdirs()
        val reportPayload = linkedMapOf<String, Any?>(
            "schemaVersion" to "rewind-codegen-audit/v1",
            "status" to status,
            "codegenTasks" to tasks,
            "seeds" to seeds,
            "filesCompared" to filesCompared,
            "nondeterministicCount" to diffs.size,
            "runs" to runRecords.map { r ->
                linkedMapOf(
                    "runIndex" to r.runIndex,
                    "seed" to r.seed,
                    "passed" to r.passed,
                    "exitCode" to r.exitCode,
                    "filesCaptured" to r.filesCaptured,
                    "errorSummary" to r.errorSummary
                )
            },
            "nondeterministicFiles" to RewindHermeticityAuditor.serializeArtifactReports(diffs)
        )
        if (status == "inconclusive") {
            reportPayload["inconclusiveReason"] =
                "No compiled or generated files were found under configured project build directories (filesCompared=0)."
            logger.warn(
                "[rewind] rewindAuditCodegen: examined 0 files (filesCompared=0); reporting status=inconclusive."
            )
        }
        reportFile.writeText(RewindJson.write(reportPayload))

        logger.lifecycle(
            "[rewind] rewindAuditCodegen summary: status=$status, filesCompared=$filesCompared, " +
                "nondeterministicCount=${diffs.size}"
        )
        for (d in diffs) {
            logger.lifecycle("[rewind]   nondeterministic file: ${d.artifactPath} (${d.summaryKinds.joinToString(", ")})")
        }
        logger.lifecycle("[rewind] Codegen audit report: file://${reportFile.absolutePath}")

        if (anyFailed) {
            val detail = runRecords.firstOrNull { !it.passed }?.errorSummary ?: "compilation failed"
            throw GradleException(
                "rewindAuditCodegen compilation run failed ($detail). Report: file://${reportFile.absolutePath}"
            )
        }
        if (failOnViolation.getOrElse(true) && diffs.isNotEmpty()) {
            throw GradleException(
                "rewindAuditCodegen detected ${diffs.size} nondeterministic compiled/generated file(s). " +
                    "Report: file://${reportFile.absolutePath}"
            )
        }
    }

    private fun cleanCodegenDirs(projDirs: List<File>) {
        Companion.cleanCodegenDirs(projDirs)
    }

    internal companion object {
        internal fun resolveProjectBuildPairs(
            projDirs: List<File>,
            buildDirs: List<File>
        ): List<Pair<File, File>> {
            val paired = if (buildDirs.size == projDirs.size && buildDirs.isNotEmpty()) {
                projDirs.zip(buildDirs)
            } else {
                projDirs.map { it to File(it, "build") }
            }
            return paired.distinctBy { (projDir, buildDir) ->
                val projKey = runCatching { projDir.canonicalFile }.getOrDefault(projDir.absoluteFile)
                val buildKey = runCatching { buildDir.canonicalFile }.getOrDefault(buildDir.absoluteFile)
                projKey to buildKey
            }
        }

        internal fun cleanCodegenDirs(projDirs: List<File>) {
            cleanCodegenDirsWithBuildDirs(projDirs.map { it to File(it, "build") })
        }

        /**
         * Removes `<buildDir>/classes` and `<buildDir>/generated*` without following symlinks,
         * unlinking symlinks directly so external symlink targets survive cleanup. Refuses any
         * build directory that fails canonical project/root safety validation (`unsafeBuildDirReason`
         * or symlink/intermediate-path checks) before enumerating or deleting children.
         */
        internal fun cleanCodegenDirsWithBuildDirs(
            projectBuildPairs: List<Pair<File, File>>,
            rootProjectDir: File? = null,
            onSkippedProject: (String) -> Unit = {}
        ) {
            for ((projDir, buildDir) in projectBuildPairs) {
                val effectiveRoot = rootProjectDir ?: projDir
                val unsafeReason = RewindStaleOutputCleaner.unsafeProjectBuildDirReason(
                    projectDir = projDir,
                    buildDir = buildDir,
                    rootProjectDir = effectiveRoot
                )
                if (unsafeReason != null) {
                    onSkippedProject(
                        "[rewind] rewindAuditCodegen: skipped unsafe build directory '${buildDir.absolutePath}' " +
                            "for project '${projDir.absolutePath}': $unsafeReason"
                    )
                    continue
                }
                if (!java.nio.file.Files.isDirectory(buildDir.toPath(), java.nio.file.LinkOption.NOFOLLOW_LINKS)) {
                    continue
                }
                val trustedRoot = RewindStaleOutputCleaner.selectTrustedRoot(projDir.toPath(), buildDir.toPath())
                buildDir.listFiles()?.forEach { child ->
                    val childPath = child.toPath()
                    val isDirOrLink = java.nio.file.Files.isDirectory(childPath, java.nio.file.LinkOption.NOFOLLOW_LINKS) ||
                        java.nio.file.Files.isSymbolicLink(childPath)
                    if (isDirOrLink && (child.name == "classes" || child.name.startsWith("generated"))) {
                        RewindStaleOutputCleaner.deleteWithoutFollowingLinks(childPath, trustedRoot)
                    }
                }
            }
        }
    }

    private fun snapshotCodegenOutputsWithBuildDirs(
        projectBuildPairs: List<Pair<File, File>>,
        rootDir: File,
        rootCanonPath: java.nio.file.Path,
        destDir: File
    ): Set<String> {
        destDir.mkdirs()
        val captured = LinkedHashSet<String>()
        for ((projDir, buildDir) in projectBuildPairs) {
            if (RewindStaleOutputCleaner.unsafeProjectBuildDirReason(projDir, buildDir, rootDir) != null) {
                continue
            }
            if (!java.nio.file.Files.isDirectory(buildDir.toPath(), java.nio.file.LinkOption.NOFOLLOW_LINKS)) {
                continue
            }
            val projCanonPath = projDir.canonicalFile.toPath().normalize()
            val buildCanonPath = buildDir.canonicalFile.toPath().normalize()
            buildDir.listFiles()?.forEach { child ->
                if (child.isDirectory && (child.name == "classes" || child.name.startsWith("generated"))) {
                    val childPath = child.canonicalFile.toPath().normalize()
                    java.nio.file.Files.walk(childPath).use { stream ->
                        stream.filter { java.nio.file.Files.isRegularFile(it) }.forEach { filePath ->
                            val rel = when {
                                filePath.startsWith(rootCanonPath) ->
                                    rootCanonPath.relativize(filePath).toString().replace(File.separatorChar, '/')
                                filePath.startsWith(projCanonPath) -> {
                                    val projRel = projCanonPath.relativize(filePath).toString().replace(File.separatorChar, '/')
                                    "${projDir.name}/$projRel"
                                }
                                else -> {
                                    val buildRel = buildCanonPath.relativize(filePath).toString().replace(File.separatorChar, '/')
                                    "${projDir.name}/${buildDir.name}/$buildRel"
                                }
                            }
                            if (captured.add(rel)) {
                                val dest = File(destDir, rel)
                                dest.parentFile.mkdirs()
                                java.nio.file.Files.copy(
                                    filePath,
                                    dest.toPath(),
                                    java.nio.file.StandardCopyOption.REPLACE_EXISTING,
                                    java.nio.file.StandardCopyOption.COPY_ATTRIBUTES
                                )
                            }
                        }
                    }
                }
            }
        }
        return captured
    }
}

internal object RewindTaskSupport {
    private val PREFERRED_TEST_SUFFIXES = listOf("Test", "Tests", "Spec", "IT")

    fun buildChildGradleBaseCommand(
        gradleCmd: String,
        tasks: List<String>,
        initScripts: List<String>,
        pluginJar: String?,
        noDaemon: Boolean,
        maxWorkers: Int?,
        workerSeed: Long? = null,
        forwardedArgs: List<String> = emptyList()
    ): MutableList<String> {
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
        if (workerSeed != null) {
            cmd.add("-Prewind.workerSeed=$workerSeed")
        }
        cmd.addAll(forwardedArgs)
        return cmd
    }

    fun extractFailureLine(output: String): String? = RewindNestedBuildSupport.extractFailureSummary(output)

    internal data class TargetCheckResult(
        val target: String,
        val exitCode: Int,
        val stdout: String,
        val stderr: String
    )

    internal enum class CheckKind { PASS, TEST_FAILURE, NOT_RUN }

    internal data class CheckVerdict(val kind: CheckKind, val reason: String)

    /**
     * What a `rewindjvm check --json` result means. Exit 0 is a pass; a non-zero exit is a test
     * failure only when the JSON reports failing valid runs (`outcomeBreakdown.targetFailure` /
     * `failed`). Everything else (usage error exit 2, harness/environment errors, target not
     * reached, crashes without JSON) means rewind could not run the target.
     */
    fun classifyCheckResult(res: TargetCheckResult): CheckVerdict {
        if (res.exitCode == 0) return CheckVerdict(CheckKind.PASS, "pass")
        val json = parseCheckJson(res.stdout)
        val breakdown = RewindJson.asObject(json?.get("outcomeBreakdown"))
        val failedRuns = maxOf(
            RewindJson.asLong(breakdown["targetFailure"]),
            RewindJson.asLong(json?.get("failed"))
        )
        if (failedRuns > 0) {
            return CheckVerdict(CheckKind.TEST_FAILURE, "$failedRuns failing schedule(s)")
        }
        // JSON without the check counters (another tool or an older output format): no evidence
        // either way, so keep the historical reading of a non-usage non-zero exit as a failure.
        if (res.exitCode != 2 && json != null && !json.containsKey("outcomeBreakdown") && !json.containsKey("failed")) {
            return CheckVerdict(CheckKind.TEST_FAILURE, "no check counters in output")
        }
        val details = mutableListOf<String>()
        details.add(if (res.exitCode == 2) "usage error, exit=2" else "exit=${res.exitCode}")
        if (json != null) {
            for ((key, label) in listOf(
                "harnessError" to "harness_error",
                "environmentFailure" to "environment_failure",
                "instrumentationAbort" to "instrumentation_abort",
                "targetNotReached" to "target_not_reached",
                "stepBudgetExhausted" to "step_budget_exhausted"
            )) {
                val n = RewindJson.asLong(breakdown[key])
                if (n > 0) details.add("$label=$n")
            }
            details.add("failing valid runs=0")
        } else {
            details.add("no check result")
        }
        firstMeaningfulStderrLine(res.stderr)?.let { details.add("stderr: $it") }
        return CheckVerdict(CheckKind.NOT_RUN, details.joinToString(", "))
    }

    fun statusLabel(res: TargetCheckResult): String {
        val verdict = classifyCheckResult(res)
        return when (verdict.kind) {
            CheckKind.PASS -> "PASS"
            CheckKind.TEST_FAILURE -> "FAIL (exit=${res.exitCode}, ${verdict.reason})"
            CheckKind.NOT_RUN -> "ERROR (rewind could not run the target: ${verdict.reason})"
        }
    }

    private fun parseCheckJson(stdout: String): Map<String, Any?>? {
        val start = stdout.indexOf('{')
        val end = stdout.lastIndexOf('}')
        if (start < 0 || end <= start) return null
        return runCatching { RewindJson.asObject(RewindJson.parse(stdout.substring(start, end + 1))) }
            .getOrNull()
            ?.takeIf { it.isNotEmpty() }
    }

    /** First `error`-like stderr line, else the first non-blank one, trimmed to one readable line. */
    fun firstMeaningfulStderrLine(stderr: String): String? {
        val lines = stderr.lines().map { it.trim() }.filter { it.isNotEmpty() }
        val line = lines.firstOrNull { it.lowercase().let { l -> l.startsWith("error") || l.contains("exception") } }
            ?: lines.firstOrNull()
            ?: return null
        return if (line.length > 300) line.take(300) + "..." else line
    }

    /** Reads stdout on the caller's thread and stderr on a helper thread so neither pipe can fill up and block the child. */
    fun drainProcessOutput(proc: Process): Pair<String, String> {
        var stderrText = ""
        val stderrThread = Thread({
            stderrText = proc.errorStream.bufferedReader().readText()
        }, "rewind-check-stderr").apply {
            isDaemon = true
            start()
        }
        val stdoutText = proc.inputStream.bufferedReader().readText()
        stderrThread.join()
        return stdoutText to stderrText
    }

    /** Ensures `.rewind` / `.rewind-rt` directories contain a self-ignoring `.gitignore` without clobbering existing files. */
    fun ensureSelfIgnoringRewindDir(dir: File) {
        for (candidate in listOfNotNull(dir, dir.parentFile)) {
            if (candidate.name == ".rewind" || candidate.name == ".rewind-rt") {
                runCatching {
                    candidate.mkdirs()
                    val gitignore = File(candidate, ".gitignore")
                    if (!gitignore.exists()) {
                        gitignore.writeText("# Automatically created by RewindJVM.\n*\n")
                    }
                }
            }
        }
    }

    /** Terminates [proc] and all of its descendants gracefully, falling back to forcible destruction after 2s. */
    fun destroyProcessTree(proc: Process) {
        val descendants: List<ProcessHandle> = runCatching {
            proc.toHandle().descendants().use { stream ->
                stream.collect(java.util.stream.Collectors.toList())
            }
        }.getOrElse { emptyList() }

        for (child in descendants.asReversed()) {
            runCatching { child.destroy() }
        }
        runCatching { proc.destroy() }

        val deadlineNs = System.nanoTime() + java.util.concurrent.TimeUnit.SECONDS.toNanos(2L)
        var interrupted = false
        try {
            while (System.nanoTime() < deadlineNs) {
                val anyAlive = runCatching { proc.isAlive }.getOrDefault(false) ||
                    descendants.any { runCatching { it.isAlive }.getOrDefault(false) }
                if (!anyAlive) break
                try {
                    Thread.sleep(25L)
                } catch (_: InterruptedException) {
                    interrupted = true
                    break
                }
            }
        } finally {
            if (interrupted) {
                Thread.currentThread().interrupt()
            }
        }

        for (child in descendants.asReversed()) {
            runCatching {
                if (child.isAlive) child.destroyForcibly()
            }
        }
        runCatching {
            if (proc.isAlive) proc.destroyForcibly()
        }
    }

    internal const val DEFAULT_READER_JOIN_TIMEOUT_MS = 5_000L

    internal data class ProcessOutputResult(
        val exitCode: Int,
        val stdout: String,
        val stderr: String,
        val stdoutIncomplete: Boolean = false,
        val stderrIncomplete: Boolean = false,
        val captureIncompleteReason: String? = null
    ) {
        val isCaptureComplete: Boolean get() = !stdoutIncomplete && !stderrIncomplete && captureIncompleteReason == null
    }

    private fun drainStreamInto(stream: java.io.InputStream, buffer: java.io.ByteArrayOutputStream, lock: Any) {
        val chunk = ByteArray(4096)
        runCatching {
            stream.use { input ->
                while (true) {
                    val read = input.read(chunk)
                    if (read < 0) break
                    if (read > 0) {
                        synchronized(lock) {
                            buffer.write(chunk, 0, read)
                        }
                    }
                }
            }
        }
    }

    /**
     * Drains stdout and stderr concurrently while blocking in `proc.waitFor()`, ensuring child and
     * descendant processes are destroyed on Gradle cancellation, interruption, or JVM shutdown.
     */
    fun runProcessWithOutput(proc: Process): Triple<Int, String, String> {
        val detailed = runProcessWithOutputDetailed(proc)
        return Triple(detailed.exitCode, detailed.stdout, detailed.stderr)
    }

    internal fun runProcessWithOutputDetailed(
        proc: Process,
        readerJoinTimeoutMs: Long = DEFAULT_READER_JOIN_TIMEOUT_MS
    ): ProcessOutputResult {
        val shutdownHook = Thread({ destroyProcessTree(proc) }, "rewind-proc-shutdown")
        runCatching { Runtime.getRuntime().addShutdownHook(shutdownHook) }

        val stdoutBuf = java.io.ByteArrayOutputStream()
        val stdoutLock = Any()
        val stderrBuf = java.io.ByteArrayOutputStream()
        val stderrLock = Any()

        val stdoutThread = Thread({
            drainStreamInto(proc.inputStream, stdoutBuf, stdoutLock)
        }, "rewind-check-stdout").apply {
            isDaemon = true
            start()
        }
        val stderrThread = Thread({
            drainStreamInto(proc.errorStream, stderrBuf, stderrLock)
        }, "rewind-check-stderr").apply {
            isDaemon = true
            start()
        }

        val exitCode = try {
            proc.waitFor()
        } catch (ie: InterruptedException) {
            destroyProcessTree(proc)
            runCatching { proc.inputStream.close() }
            runCatching { proc.errorStream.close() }
            stdoutThread.interrupt()
            stderrThread.interrupt()
            Thread.currentThread().interrupt()
            throw ie
        } catch (t: Throwable) {
            destroyProcessTree(proc)
            runCatching { proc.inputStream.close() }
            runCatching { proc.errorStream.close() }
            stdoutThread.interrupt()
            stderrThread.interrupt()
            throw t
        } finally {
            if (proc.isAlive) {
                destroyProcessTree(proc)
            }
            runCatching { Runtime.getRuntime().removeShutdownHook(shutdownHook) }
        }

        val boundedJoinMs = readerJoinTimeoutMs.coerceAtLeast(1L)

        fun joinAndCheckReader(
            thread: Thread,
            stream: java.io.InputStream
        ): Boolean {
            try {
                thread.join(boundedJoinMs)
            } catch (ie: InterruptedException) {
                Thread.currentThread().interrupt()
                runCatching { proc.inputStream.close() }
                runCatching { proc.errorStream.close() }
                stdoutThread.interrupt()
                stderrThread.interrupt()
                if (proc.isAlive) {
                    destroyProcessTree(proc)
                }
                throw ie
            }
            if (!thread.isAlive) {
                return false
            }
            runCatching { stream.close() }
            try {
                thread.join(250L)
            } catch (ie: InterruptedException) {
                Thread.currentThread().interrupt()
                runCatching { proc.inputStream.close() }
                runCatching { proc.errorStream.close() }
                stdoutThread.interrupt()
                stderrThread.interrupt()
                if (proc.isAlive) {
                    destroyProcessTree(proc)
                }
                throw ie
            }
            if (thread.isAlive) {
                thread.interrupt()
            }
            return true
        }

        val stdoutIncomplete = joinAndCheckReader(stdoutThread, proc.inputStream)
        val stderrIncomplete = joinAndCheckReader(stderrThread, proc.errorStream)

        val stdoutText = synchronized(stdoutLock) {
            stdoutBuf.toString(java.nio.charset.StandardCharsets.UTF_8.name())
        }
        val rawStderrText = synchronized(stderrLock) {
            stderrBuf.toString(java.nio.charset.StandardCharsets.UTF_8.name())
        }

        val incompleteStreams = buildList {
            if (stdoutIncomplete) add("stdout")
            if (stderrIncomplete) add("stderr")
        }
        val incompleteReason = if (incompleteStreams.isEmpty()) {
            null
        } else {
            "incomplete process output capture (${incompleteStreams.joinToString(", ")} reader timed out after ${boundedJoinMs}ms)"
        }
        val stderrText = if (incompleteReason == null) {
            rawStderrText
        } else {
            val warning = "[rewind] WARNING: $incompleteReason"
            org.gradle.api.logging.Logging.getLogger(RewindTaskSupport::class.java).warn(warning)
            when {
                rawStderrText.isEmpty() -> "$warning\n"
                rawStderrText.endsWith("\n") -> "$rawStderrText$warning\n"
                else -> "$rawStderrText\n$warning\n"
            }
        }
        return ProcessOutputResult(
            exitCode = exitCode,
            stdout = stdoutText,
            stderr = stderrText,
            stdoutIncomplete = stdoutIncomplete,
            stderrIncomplete = stderrIncomplete,
            captureIncompleteReason = incompleteReason
        )
    }

    /** Waits for an inherited-IO process while destroying its process tree on interruption or shutdown. */
    fun waitForInheritedProcess(proc: Process): Int {
        val shutdownHook = Thread({ destroyProcessTree(proc) }, "rewind-proc-shutdown")
        runCatching { Runtime.getRuntime().addShutdownHook(shutdownHook) }
        return try {
            proc.waitFor()
        } catch (ie: InterruptedException) {
            destroyProcessTree(proc)
            Thread.currentThread().interrupt()
            throw ie
        } catch (t: Throwable) {
            destroyProcessTree(proc)
            throw t
        } finally {
            if (proc.isAlive) {
                destroyProcessTree(proc)
            }
            runCatching { Runtime.getRuntime().removeShutdownHook(shutdownHook) }
        }
    }

    /**
     * One-token `--jvm-arg=<value>`: the value of a JVM arg starts with '-', which the
     * `rewindjvm`/`rewind` parsers reject as a separate token after `--jvm-arg`.
     */
    fun jvmArgToken(value: String): String = "--jvm-arg=$value"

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
                    // An exactly named class is passed through even if it cannot run, so the agent
                    // reports why (e.g. "X is an abstract class ... target a concrete subclass").
                    if (rel == filter || !isNonRunnableClass(clsFile)) {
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

    /**
     * Class files auto-discovery never offers as targets: abstract classes, interfaces, annotations,
     * enums, synthetic classes, `module-info` and `package-info`. Read from the class file header
     * (no class loading); unreadable or non-class files count as runnable.
     */
    internal fun isNonRunnableClass(clsFile: File): Boolean {
        val name = clsFile.name.removeSuffix(".class")
        if (name == "module-info" || name == "package-info") return true
        return hasAnyClassAccessFlag(clsFile, NON_RUNNABLE_CLASS_FLAGS)
    }

    // ACC_INTERFACE | ACC_ABSTRACT | ACC_SYNTHETIC | ACC_ANNOTATION | ACC_ENUM | ACC_MODULE
    private const val NON_RUNNABLE_CLASS_FLAGS = 0x0200 or 0x0400 or 0x1000 or 0x2000 or 0x4000 or 0x8000

    internal fun isAbstractOrInterfaceClass(clsFile: File): Boolean = hasAnyClassAccessFlag(clsFile, 0x0600)

    private fun hasAnyClassAccessFlag(clsFile: File, mask: Int): Boolean {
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
                (accessFlags and mask) != 0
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

    fun resolveGradleCommand(rootDir: File, gradleHomeDir: File? = null): String {
        val isWindows = System.getProperty("os.name").lowercase().contains("win")
        val wrapperName = if (isWindows) "gradlew.bat" else "gradlew"
        val wrapper = File(rootDir, wrapperName)
        if (wrapper.isFile && (isWindows || wrapper.canExecute())) {
            return wrapper.absolutePath
        }
        if (gradleHomeDir != null) {
            val binName = if (isWindows) "bin/gradle.bat" else "bin/gradle"
            val gradleBin = File(gradleHomeDir, binName)
            if (gradleBin.isFile && (isWindows || gradleBin.canExecute())) {
                return gradleBin.absolutePath
            }
        }
        return if (isWindows) "gradle.bat" else "gradle"
    }
    /** The plugin's own version (generated resource; null when built without it, e.g. by Bazel). */
    val pluginVersion: String? by lazy {
        RewindTaskSupport::class.java.getResource("/dev/rewind/gradle/rewind-plugin-version.txt")
            ?.readText()?.trim()?.takeIf { it.isNotEmpty() }
    }

    private val SEMVER = Regex("""\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.+-]*)?""")

    /**
     * Logs which binary rewindCheck drives and its `--version`; warns (does not fail) when that
     * version differs from the plugin's, since a stale `rewindjvm` first on PATH is used silently.
     */
    fun logResolvedBinary(bin: String, logger: org.gradle.api.logging.Logger) {
        val versionLine = runCatching {
            val proc = ProcessBuilder(bin, "--version").redirectErrorStream(true).start()
            proc.outputStream.close()
            val out = java.util.concurrent.CompletableFuture.supplyAsync {
                proc.inputStream.bufferedReader().readText()
            }
            if (!proc.waitFor(10, java.util.concurrent.TimeUnit.SECONDS)) {
                proc.destroyForcibly()
                null
            } else {
                out.get(5, java.util.concurrent.TimeUnit.SECONDS).lines().map { it.trim() }.firstOrNull { it.isNotEmpty() }
            }
        }.getOrNull()
        logger.lifecycle("[rewind] rewindjvm binary: $bin (${versionLine ?: "version unknown"})")
        val binaryVersion = versionLine?.let { SEMVER.find(it)?.value }
        val ours = pluginVersion
        if (binaryVersion != null && ours != null && binaryVersion != ours) {
            logger.warn(
                "[rewind] WARNING: $bin is version $binaryVersion, which differs from the rewind Gradle plugin " +
                    "($ours); set -Prewind.rewindBinary=<path> to the matching rewindjvm."
            )
        }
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
            val label = escapeHtml(statusLabel(res))
            "<li><code>${escapeHtml(res.target)}</code> — <strong class=\"$cls\">$label</strong></li>"
        }

        val rawOutputs = results.joinToString("\n") { res ->
            val cls = if (res.exitCode == 0) "status-pass" else "status-fail"
            val label = escapeHtml(statusLabel(res))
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
