// Standalone Gradle init script for running RewindJVM on external Gradle builds:
//   gradle rewindCheck -I /path/to/rewind-init.gradle.kts
//   gradle test -Prewind.enabled=true -I /path/to/rewind-init.gradle.kts

initscript {
    val pluginJarProp = System.getProperty("rewind.pluginJar")
        ?: runCatching { gradle.startParameter.systemPropertiesArgs["rewind.pluginJar"] }.getOrNull()
        ?: System.getenv("REWIND_PLUGIN_JAR")
    if (pluginJarProp != null && file(pluginJarProp).isFile) {
        dependencies {
            classpath(files(pluginJarProp))
        }
    } else {
        val scriptDir = sourceFile?.parentFile
        val rewindHome = System.getenv("REWIND_HOME")?.takeIf { it.isNotBlank() }
            ?: "${System.getProperty("user.home")}/.rewind"
        val candidates = listOfNotNull(
            scriptDir?.let { File(it, "../lib/rewind-gradle-plugin.jar") },
            scriptDir?.let { File(it, "../libs/rewind-gradle-plugin-0.1.0.jar") },
            scriptDir?.let { File(it, "../../../build/libs/rewind-gradle-plugin-0.1.0.jar") },
            File(rewindHome, "lib/rewind-gradle-plugin.jar")
        )
        val found = candidates.firstOrNull { it.isFile }
        if (found != null) {
            dependencies {
                classpath(files(found))
            }
        }
    }
}

// The standalone fallback has no plugin classes on its classpath. Package only
// this JDK-only entry point so every fork leases a range before the agent starts.
class RewindPortAction : org.gradle.api.Action<org.gradle.api.Task> {
    object Worker {
        private var lease: java.nio.channels.FileLock? = null

        @JvmStatic
        fun premain(options: String?) {
            val base = Integer.getInteger("rewind.portIsolationBase", 20000).toInt()
            val stride = Integer.getInteger("rewind.portIsolationStride", 1000).toInt()
            if (base !in 1..65535 || stride !in 1..(65536 - base)) {
                throw IllegalArgumentException("Invalid Rewind port isolation base or stride")
            }
            val file = File(System.getProperty("java.io.tmpdir"), "rewind-port-ranges.lock")
            val channel = java.io.RandomAccessFile(file, "rw").channel
            var start = base
            while (start <= 65536 - stride) {
                lease = channel.tryLock(start.toLong(), stride.toLong(), false)
                if (lease != null) {
                    System.setProperty("rewind.portRangeStart", start.toString())
                    System.setProperty("rewind.portRangeEnd", (start + stride - 1).toString())
                    return
                }
                start += stride
            }
            throw IllegalStateException("No free Rewind worker port range")
        }
    }

    override fun execute(task: org.gradle.api.Task) {
        val test = task as org.gradle.api.tasks.testing.Test
        val jar = File(test.temporaryDir, "rewind-port-setup.jar")
        val type = Worker::class.java
        val manifest = java.util.jar.Manifest().apply {
            mainAttributes.putValue("Manifest-Version", "1.0")
            mainAttributes.putValue("Premain-Class", type.name)
        }
        java.util.jar.JarOutputStream(jar.outputStream(), manifest).use { out ->
            val name = type.name.replace('.', '/') + ".class"
            out.putNextEntry(java.util.jar.JarEntry(name))
            requireNotNull(type.classLoader.getResourceAsStream(name)).use { it.copyTo(out) }
        }
        test.jvmArgs = listOf("-javaagent:${jar.absolutePath}") + test.jvmArgs.orEmpty()
    }
}

class RewindSeedAction(private val seed: String) : org.gradle.api.Action<org.gradle.api.Task> {
    override fun execute(task: org.gradle.api.Task) {
        val testTask = task as org.gradle.api.tasks.testing.Test
        testTask.addTestListener(object : org.gradle.api.tasks.testing.TestListener {
            override fun beforeSuite(suite: org.gradle.api.tasks.testing.TestDescriptor) {}
            override fun beforeTest(testDescriptor: org.gradle.api.tasks.testing.TestDescriptor) {}
            override fun afterSuite(suite: org.gradle.api.tasks.testing.TestDescriptor, result: org.gradle.api.tasks.testing.TestResult) {
                if (suite.parent == null) testTask.removeTestListener(this)
            }
            override fun afterTest(testDescriptor: org.gradle.api.tasks.testing.TestDescriptor, result: org.gradle.api.tasks.testing.TestResult) {
                if (result.resultType == org.gradle.api.tasks.testing.TestResult.ResultType.FAILURE) {
                    val cls = testDescriptor.className
                    val method = testDescriptor.name.substringBefore('(').trim()
                    val target = if (!cls.isNullOrBlank() && method.isNotBlank()) "$cls.$method" else (cls ?: testDescriptor.name)
                    testTask.logger.lifecycle(
                        "[rewind] Reproduce with: ./gradlew ${testTask.path} --tests $target -Prewind.enabled=true -Prewind.seed=$seed"
                    )
                }
            }
        })
    }
}

val initScriptLoader = initscript.classLoader
@Suppress("UNCHECKED_CAST")
val rewindPluginClass: Class<out org.gradle.api.Plugin<*>>? = runCatching {
    Class.forName("dev.rewind.gradle.RewindPlugin", true, initScriptLoader)
        .asSubclass(org.gradle.api.Plugin::class.java) as Class<out org.gradle.api.Plugin<*>>
}.getOrNull()

run {
    gradle.beforeProject {
        if (rewindPluginClass != null) {
            // Nested build logic also needs failure recording. Avoid adding the
            // verification DSL to convention builds unless active mode is requested.
            val profileOnly = gradle.parent != null &&
                providers.gradleProperty("rewind.enabled").orNull?.toBoolean() != true &&
                gradle.startParameter.systemPropertiesArgs["rewind.enabled"]?.toBoolean() != true &&
                gradle.startParameter.taskNames.none { it.substringAfterLast(':').startsWith("rewind") }
            val plugin = if (profileOnly) {
                Class.forName("dev.rewind.gradle.RewindProfilePlugin", true, initScriptLoader)
                    .asSubclass(org.gradle.api.Plugin::class.java)
            } else rewindPluginClass
            if (!plugins.hasPlugin(plugin)) plugins.apply(plugin)
        } else {
            var fallbackConfigured = false
            val applyFallback = org.gradle.api.Action<org.gradle.api.plugins.AppliedPlugin> {
                if (!fallbackConfigured && !plugins.hasPlugin("dev.rewind.jvm")) {
                    fallbackConfigured = true
                    fun parseStrictBool(raw: String?): Boolean? {
                        val v = raw?.trim() ?: return null
                        return when {
                            v.equals("true", ignoreCase = true) -> true
                            v.equals("false", ignoreCase = true) -> false
                            else -> null
                        }
                    }

                    fun appendPropIfAbsent(task: org.gradle.process.JavaForkOptions, propName: String, value: String) {
                        val prefix = "-D$propName="
                        val bare = "-D$propName"
                        if (task.jvmArgs.orEmpty().none { it.startsWith(prefix) || it == bare } &&
                            !task.systemProperties.containsKey(propName)
                        ) {
                            task.jvmArgs("$prefix$value")
                        }
                    }

                    val nonForwardableUserPropertyPrefixes = listOf(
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
                    val sensitiveUserPropertySubstrings = listOf(
                        "password",
                        "secret",
                        "token",
                        "key",
                        "auth"
                    )
                    fun isForwardableUserProperty(key: String): Boolean {
                        if (key.isBlank()) return false
                        if (nonForwardableUserPropertyPrefixes.any { key.startsWith(it) }) return false
                        return sensitiveUserPropertySubstrings.none { key.contains(it, ignoreCase = true) }
                    }

                    // Fallback direct Test instrumentation if plugin jar was not on initscript classpath
                    val enabled = (providers.gradleProperty("rewind.enabled").orNull
                        ?: gradle.startParameter.systemPropertiesArgs["rewind.enabled"])?.toBoolean() == true
                    val agentJar = providers.gradleProperty("rewind.agentJar").orNull
                        ?: gradle.startParameter.systemPropertiesArgs["rewind.agentJar"]
                        ?: System.getenv("REWIND_AGENT_JAR")
                    if (enabled && agentJar != null && file(agentJar).isFile) {
                        val tierRaw = providers.gradleProperty("rewind.tier").orNull?.trim()
                        val isFast = tierRaw.equals("fast", ignoreCase = true)
                        val isBalanced = tierRaw.equals("balanced", ignoreCase = true)
                        val defaultGranularity = if (isFast) "sync" else "full"
                        val defaultRecordEvents = if (isFast || isBalanced) "onFailure" else "always"
                        val defaultReuseForks = (isFast || isBalanced)
                        val defaultPreserveCache = isFast
                        val defaultAutoSeed = (isFast || isBalanced)

                        val granularity = providers.gradleProperty("rewind.granularity").orNull?.trim()?.takeIf { it.isNotEmpty() } ?: defaultGranularity
                        val recordEvents = providers.gradleProperty("rewind.recordEvents").orNull?.trim()?.takeIf { it.isNotEmpty() } ?: defaultRecordEvents
                        val reuseForks = parseStrictBool(providers.gradleProperty("rewind.reuseForks").orNull) ?: defaultReuseForks
                        val preserveCache = parseStrictBool(providers.gradleProperty("rewind.preserveCache").orNull) ?: defaultPreserveCache
                        val autoSeed = parseStrictBool(providers.gradleProperty("rewind.autoSeed").orNull) ?: defaultAutoSeed
                        val seed = providers.gradleProperty("rewind.seed").orNull?.takeIf { it.isNotBlank() }
                            ?: if (autoSeed) java.util.concurrent.ThreadLocalRandom.current().nextLong(0L, Long.MAX_VALUE).toString() else "0"
                        val seeds = providers.gradleProperty("rewind.seeds").orNull?.trim()?.takeIf { it.isNotEmpty() } ?: "1"

                        val agentFileObj = file(agentJar)
                        tasks.withType(org.gradle.api.tasks.testing.Test::class.java).configureEach {
                            val testTask = this
                            if (!reuseForks) {
                                setForkEvery(1L)
                                maxParallelForks = 1
                            }
                            if (!preserveCache) {
                                outputs.upToDateWhen { false }
                                outputs.cacheIf { false }
                            }
                            if (systemProperties.containsKey("junit.jupiter.execution.parallel.enabled")) {
                                systemProperty("junit.jupiter.execution.parallel.enabled", "false")
                            }
                            jvmArgs(
                                "-javaagent:${agentFileObj.absolutePath}",
                                "-Djunit.jupiter.extensions.autodetection.enabled=true",
                                "-Djunit.jupiter.execution.parallel.enabled=false",
                                "-Drewind.active=true",
                                "-Drewind.strategy=${providers.gradleProperty("rewind.strategy").orNull?.trim()?.takeIf { it.isNotEmpty() } ?: "pct"}",
                                "-Drewind.seed=$seed",
                                "-Drewind.seeds=$seeds",
                                "-Drewind.depth=${providers.gradleProperty("rewind.depth").orNull ?: "3"}",
                                "-Drewind.granularity=$granularity",
                                "-Drewind.recordEvents=$recordEvents"
                            )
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
                                "rewind.overlapGateSeed",
                                "rewind.collectionShuffle",
                                "rewind.checkStaticMutation",
                                "rewind.detectPortLeaks",
                                "rewind.detectCheckThenAct",
                                "rewind.detectFragileAsserts",
                                "rewind.shuffleClasspath",
                                "rewind.traceTaskIo",
                                "rewind.auditConfigIo",
                                "rewind.testngGroups",
                                "rewind.testngExcludedGroups"
                            )
                            for (propName in optionalForwardedProps) {
                                val value = providers.gradleProperty(propName).orNull?.trim()?.takeIf { it.isNotEmpty() }
                                if (value != null) {
                                    appendPropIfAbsent(testTask, propName, value)
                                }
                            }
                            if (autoSeed) {
                                doFirst(RewindSeedAction(seed))
                            }
                        }
                        afterEvaluate {
                            tasks.withType(org.gradle.api.tasks.testing.Test::class.java).configureEach {
                                val opts = options
                                if (opts is org.gradle.api.tasks.testing.testng.TestNGOptions) {
                                    if (!opts.listeners.contains("dev.rewind.testng.RewindTestNGListener")) {
                                        opts.listeners.add("dev.rewind.testng.RewindTestNGListener")
                                    }
                                    opts.parallel = "none"
                                    opts.threadCount = 1
                                    val testCp = classpath
                                    if (testCp is org.gradle.api.file.ConfigurableFileCollection) {
                                        testCp.from(agentFileObj)
                                    } else {
                                        classpath = testCp + files(agentFileObj)
                                    }
                                }
                            }
                        }
                    }
                    val workerSeedFallback = providers.gradleProperty("rewind.workerSeed").orNull?.trim()?.takeIf { it.isNotEmpty() }
                    val overlapGateSeedFallback = providers.gradleProperty("rewind.overlapGateSeed").orNull?.trim()?.takeIf { it.isNotEmpty() }
                    val traceTaskIoFallback = parseStrictBool(providers.gradleProperty("rewind.traceTaskIo").orNull) == true
                    val auditConfigIoFallback = parseStrictBool(providers.gradleProperty("rewind.auditConfigIo").orNull) == true
                    val offlineTrapFallback = parseStrictBool(providers.gradleProperty("rewind.offlineTrap").orNull) == true
                    val fallbackBoolProps = listOf(
                        "rewind.portIsolation",
                        "rewind.portIsolationBase",
                        "rewind.portIsolationStride",
                        "rewind.collectionShuffle",
                        "rewind.checkStaticMutation",
                        "rewind.detectPortLeaks",
                        "rewind.detectCheckThenAct",
                        "rewind.detectFragileAsserts",
                        "rewind.shuffleClasspath"
                    ).mapNotNull { propName ->
                        (providers.gradleProperty(propName).orNull ?: gradle.startParameter.systemPropertiesArgs[propName])
                            ?.trim()?.takeIf { it.isNotEmpty() }?.let { propName to it }
                    }

                    afterEvaluate {
                        tasks.withType(org.gradle.api.tasks.testing.Test::class.java).configureEach {
                            val tTask = this
                            if (workerSeedFallback != null) {
                                appendPropIfAbsent(tTask, "rewind.workerSeed", workerSeedFallback)
                            }
                            if (overlapGateSeedFallback != null) {
                                appendPropIfAbsent(tTask, "rewind.overlapGateSeed", overlapGateSeedFallback)
                            }
                            for ((propName, propVal) in fallbackBoolProps) {
                                appendPropIfAbsent(tTask, propName, propVal)
                            }
                            if (tTask.systemProperties["rewind.portIsolation"].toString().toBoolean()) {
                                doFirst(RewindPortAction())
                            }
                            if (traceTaskIoFallback) {
                                appendPropIfAbsent(tTask, "rewind.traceTaskIo", "true")
                            }
                            if (auditConfigIoFallback) {
                                appendPropIfAbsent(tTask, "rewind.auditConfigIo", "true")
                            }
                            if (enabled || traceTaskIoFallback) {
                                val testInputsFile = layout.buildDirectory
                                    .file("reports/rewind/test-inputs/${tTask.name}.txt")
                                    .get()
                                    .asFile
                                appendPropIfAbsent(tTask, "rewind.declaredTestInputs", testInputsFile.absolutePath)
                                if (!tTask.environment.containsKey("REWIND_DECLARED_TEST_INPUTS")) {
                                    tTask.environment("REWIND_DECLARED_TEST_INPUTS", testInputsFile.absolutePath)
                                }
                                val javaHomeStr = runCatching {
                                    tTask.javaLauncher.orNull?.metadata?.installationPath?.asFile?.absolutePath
                                }.getOrNull() ?: System.getProperty("java.home")
                                tTask.doFirst {
                                    val testExec = this as org.gradle.api.tasks.testing.Test
                                    val paths = linkedSetOf<String>()
                                    fun addNormalized(file: java.io.File?) {
                                        if (file == null) return
                                        val normalized = runCatching { file.canonicalFile.toPath().normalize().toString() }
                                            .getOrElse { file.toPath().normalize().toAbsolutePath().toString() }
                                        if (normalized.isNotBlank()) {
                                            paths.add(normalized)
                                        }
                                    }
                                    testExec.inputs.files.files.forEach(::addNormalized)
                                    testExec.testClassesDirs.files.forEach(::addNormalized)
                                    testExec.classpath.files.forEach(::addNormalized)
                                    addNormalized(testExec.temporaryDir)
                                    if (!javaHomeStr.isNullOrBlank()) {
                                        addNormalized(java.io.File(javaHomeStr))
                                    }
                                    testInputsFile.parentFile?.mkdirs()
                                    testInputsFile.writeText(
                                        paths.sorted().joinToString("\n", postfix = if (paths.isEmpty()) "" else "\n")
                                    )
                                }
                            }
                            if (offlineTrapFallback) {
                                appendPropIfAbsent(tTask, "http.proxyHost", "127.0.0.1")
                                appendPropIfAbsent(tTask, "http.proxyPort", "1")
                                appendPropIfAbsent(tTask, "https.proxyHost", "127.0.0.1")
                                appendPropIfAbsent(tTask, "https.proxyPort", "1")
                                appendPropIfAbsent(tTask, "http.nonProxyHosts", "localhost|127.0.0.1")
                                appendPropIfAbsent(tTask, "rewind.offlineTrap", "true")
                            }
                            val spFallback = gradle.startParameter
                            for ((key, value) in spFallback.systemPropertiesArgs) {
                                if (isForwardableUserProperty(key)) {
                                    appendPropIfAbsent(tTask, key, value)
                                }
                            }
                            for ((key, value) in spFallback.projectProperties) {
                                if (isForwardableUserProperty(key)) {
                                    appendPropIfAbsent(tTask, key, value)
                                }
                            }
                        }
                        if (workerSeedFallback != null || offlineTrapFallback) {
                            tasks.withType(org.gradle.api.tasks.JavaExec::class.java).configureEach {
                                val execTask = this
                                if (workerSeedFallback != null) {
                                    appendPropIfAbsent(execTask, "rewind.workerSeed", workerSeedFallback)
                                }
                                if (offlineTrapFallback) {
                                    appendPropIfAbsent(execTask, "http.proxyHost", "127.0.0.1")
                                    appendPropIfAbsent(execTask, "http.proxyPort", "1")
                                    appendPropIfAbsent(execTask, "https.proxyHost", "127.0.0.1")
                                    appendPropIfAbsent(execTask, "https.proxyPort", "1")
                                    appendPropIfAbsent(execTask, "http.nonProxyHosts", "localhost|127.0.0.1")
                                    appendPropIfAbsent(execTask, "rewind.offlineTrap", "true")
                                }
                            }
                        }
                    }
                }
            }
            pluginManager.withPlugin("java-base", applyFallback)
            pluginManager.withPlugin("com.android.application", applyFallback)
            pluginManager.withPlugin("com.android.library", applyFallback)
            pluginManager.withPlugin("java", applyFallback)
            pluginManager.withPlugin("org.jetbrains.kotlin.multiplatform", applyFallback)

            if (path == ":") {
                val isolatedProp = System.getProperty("org.gradle.unsafe.isolated-projects")
                    ?: System.getProperty("org.gradle.isolated-projects")
                    ?: providers.gradleProperty("org.gradle.unsafe.isolated-projects").orNull
                    ?: providers.gradleProperty("org.gradle.isolated-projects").orNull
                val isIsolatedProjects = isolatedProp.equals("true", ignoreCase = true)
                val swapPropRaw = providers.gradleProperty("rewind.swapTaskPair").orNull?.trim()?.takeIf { it.isNotEmpty() }
                val forcePropRaw = (providers.gradleProperty("rewind.forceTaskOrder").orNull?.trim()?.takeIf { it.isNotEmpty() }
                    ?: providers.gradleProperty("rewind.taskOrder").orNull?.trim()?.takeIf { it.isNotEmpty() })
                if ((swapPropRaw != null || forcePropRaw != null) && !isIsolatedProjects) {
                    val seedVal = providers.gradleProperty("rewind.taskOrderSeed").orNull?.trim()?.toLongOrNull() ?: 0L
                    val preserveCache = providers.gradleProperty("rewind.preserveCache").orNull?.trim()
                        .equals("true", ignoreCase = true)
                    gradle.projectsEvaluated {
                        fun parseTaskListFallback(raw: String?): List<String> {
                            if (raw.isNullOrBlank()) return emptyList()
                            return raw.split(',').map { it.trim() }.filter { it.isNotEmpty() }
                        }

                        fun parseSwapPairFallback(raw: String?): Pair<String, String>? {
                            val tokens = parseTaskListFallback(raw)
                            if (tokens.size != 2 || tokens[0] == tokens[1]) return null
                            return tokens[0] to tokens[1]
                        }

                        fun resolveTaskPathFallback(token: String, availablePaths: Set<String>): String? {
                            val trimmed = token.trim()
                            if (trimmed.isEmpty()) return null
                            if (trimmed in availablePaths) return trimmed
                            val normalized = if (trimmed.startsWith(":")) trimmed else ":$trimmed"
                            if (normalized in availablePaths) return normalized
                            if (!trimmed.contains(':')) {
                                val suffix = ":$trimmed"
                                val matches = availablePaths.filter { it.endsWith(suffix) }
                                if (matches.size == 1) return matches[0]
                            }
                            return null
                        }

                        fun reachesTaskFallback(preds: Map<String, Set<String>>, start: String, target: String): Boolean {
                            val visited = HashSet<String>()
                            val stack = java.util.ArrayDeque<String>()
                            stack.addLast(start)
                            while (stack.isNotEmpty()) {
                                val cur = stack.removeLast()
                                if (!visited.add(cur)) continue
                                for (pred in preds[cur].orEmpty()) {
                                    if (pred == target) return true
                                    stack.addLast(pred)
                                }
                            }
                            return false
                        }

                        fun addFinalizedByPredecessorsFallback(
                            preds: MutableMap<String, MutableSet<String>>,
                            finalizedByByTask: Map<String, Collection<String>>
                        ) {
                            if (finalizedByByTask.isEmpty()) return
                            for (taskPath in finalizedByByTask.keys.sorted()) {
                                val finalizers = finalizedByByTask[taskPath].orEmpty()
                                for (finalizerPath in finalizers.sorted()) {
                                    if (finalizerPath == taskPath) continue
                                    if (!reachesTaskFallback(preds, taskPath, finalizerPath)) {
                                        preds.getOrPut(finalizerPath) { linkedSetOf() }.add(taskPath)
                                    }
                                }
                            }
                        }

                        fun synthesizeSafeMustRunAfterPairsFallback(
                            orderedPaths: List<String>,
                            basePreds: Map<String, Set<String>>,
                            onAddMustRunAfter: (prevPath: String, nextPath: String) -> Unit
                        ) {
                            if (orderedPaths.size <= 1) return
                            val effectivePreds = HashMap<String, MutableSet<String>>(basePreds.size + orderedPaths.size)
                            for ((node, nodePreds) in basePreds) {
                                effectivePreds[node] = LinkedHashSet(nodePreds)
                            }
                            for (p in orderedPaths) {
                                effectivePreds.computeIfAbsent(p) { linkedSetOf() }
                            }
                            for (i in 0 until orderedPaths.size) {
                                val prevPath = orderedPaths[i]
                                for (j in (i + 1) until orderedPaths.size) {
                                    val nextPath = orderedPaths[j]
                                    if (prevPath == nextPath) continue
                                    if (reachesTaskFallback(effectivePreds, prevPath, nextPath) ||
                                        reachesTaskFallback(effectivePreds, nextPath, prevPath)
                                    ) {
                                        continue
                                    }
                                    onAddMustRunAfter(prevPath, nextPath)
                                    effectivePreds.getOrPut(nextPath) { linkedSetOf() }.add(prevPath)
                                }
                            }
                        }

                        fun reorderForceFallback(
                            baseOrder: List<String>,
                            forcedOrder: List<String>,
                            preds: Map<String, Set<String>>
                        ): List<String> {
                            if (baseOrder.size <= 1) return baseOrder
                            val baseSet = baseOrder.toHashSet()
                            val effectiveForced = forcedOrder.filter { it in baseSet }.distinct()
                            if (effectiveForced.size <= 1) return baseOrder

                            val augPreds = HashMap<String, MutableSet<String>>(baseOrder.size)
                            for (t in baseOrder) {
                                val predsInBase = linkedSetOf<String>()
                                val visited = HashSet<String>()
                                val stack = java.util.ArrayDeque<String>()
                                stack.addLast(t)
                                while (stack.isNotEmpty()) {
                                    val cur = stack.removeLast()
                                    if (!visited.add(cur)) continue
                                    for (p in preds[cur].orEmpty()) {
                                        if (p != t && p in baseSet) {
                                            predsInBase.add(p)
                                        }
                                        stack.addLast(p)
                                    }
                                }
                                augPreds[t] = predsInBase
                            }
                            for (i in 0 until effectiveForced.size - 1) {
                                val u = effectiveForced[i]
                                val v = effectiveForced[i + 1]
                                if (u != v && !reachesTaskFallback(augPreds, u, v)) {
                                    augPreds.getValue(v).add(u)
                                }
                            }

                            val baseIndex = HashMap<String, Int>(baseOrder.size)
                            baseOrder.forEachIndexed { idx, p -> baseIndex[p] = idx }
                            val inDegree = HashMap<String, Int>(baseOrder.size)
                            val dependents = HashMap<String, MutableList<String>>(baseOrder.size)
                            for (t in baseOrder) {
                                dependents[t] = mutableListOf()
                            }
                            for ((node, nodePreds) in augPreds) {
                                inDegree[node] = nodePreds.size
                                for (p in nodePreds) {
                                    dependents.getValue(p).add(node)
                                }
                            }
                            val ready = java.util.PriorityQueue<String>(java.util.Comparator { a, b ->
                                baseIndex.getValue(a).compareTo(baseIndex.getValue(b))
                            })
                            for (t in baseOrder) {
                                if (inDegree.getValue(t) == 0) {
                                    ready.add(t)
                                }
                            }
                            val out = ArrayList<String>(baseOrder.size)
                            while (ready.isNotEmpty()) {
                                val cur = ready.poll()
                                out.add(cur)
                                for (dep in dependents.getValue(cur)) {
                                    val nextDeg = inDegree.getValue(dep) - 1
                                    inDegree[dep] = nextDeg
                                    if (nextDeg == 0) {
                                        ready.add(dep)
                                    }
                                }
                            }
                            if (out.size < baseOrder.size) {
                                val seen = out.toHashSet()
                                for (t in baseOrder) {
                                    if (seen.add(t)) out.add(t)
                                }
                            }
                            return out
                        }

                        fun reorderSwapFallback(
                            baseOrder: List<String>,
                            firstTask: String,
                            secondTask: String,
                            preds: Map<String, Set<String>>
                        ): List<String> {
                            if (firstTask == secondTask) return baseOrder
                            val idxFirst = baseOrder.indexOf(firstTask)
                            val idxSecond = baseOrder.indexOf(secondTask)
                            if (idxFirst < 0 || idxSecond < 0) return baseOrder
                            if (reachesTaskFallback(preds, firstTask, secondTask)) {
                                return reorderForceFallback(baseOrder, listOf(firstTask, secondTask), preds)
                            }
                            val others = baseOrder.filter { it != firstTask && it != secondTask }
                            val ancestorsOfPair = others.filterTo(HashSet()) { o ->
                                reachesTaskFallback(preds, firstTask, o) || reachesTaskFallback(preds, secondTask, o)
                            }
                            val descendantsOfPair = others.filterTo(HashSet()) { o ->
                                reachesTaskFallback(preds, o, firstTask) || reachesTaskFallback(preds, o, secondTask)
                            }
                            val minSlot = others.indexOfLast { it in ancestorsOfPair } + 1
                            val maxSlotRaw = others.indexOfFirst { it in descendantsOfPair }
                            val maxSlot = if (maxSlotRaw < 0) others.size else maxSlotRaw
                            if (minSlot > maxSlot) {
                                return reorderForceFallback(baseOrder, listOf(firstTask, secondTask), preds)
                            }
                            val preferredSlot = Math.max(minSlot, Math.min(maxSlot, Math.min(idxFirst, idxSecond)))
                            val out = ArrayList<String>(baseOrder.size)
                            out.addAll(others.subList(0, preferredSlot))
                            out.add(firstTask)
                            out.add(secondTask)
                            out.addAll(others.subList(preferredSlot, others.size))
                            return out
                        }

                        val parsedSwap = parseSwapPairFallback(swapPropRaw)
                        val parsedForce = parseTaskListFallback(forcePropRaw)
                        if (parsedSwap == null && parsedForce.isEmpty()) return@projectsEvaluated

                        val root = gradle.rootProject
                        val cliExcluded = gradle.startParameter.excludedTaskNames.toSet()
                        val skippedPrefixes = listOf(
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
                            "linux", "mingw", "native", "link", "cinterop", "embedAndSign", "pod"
                        )
                        val excludedNames = setOf(
                            "clean", "help", "tasks", "projects", "properties", "dependencies", "dependencyInsight",
                            "components", "dependentComponents", "model", "outgoingVariants", "resolvableConfigurations",
                            "buildEnvironment", "init", "wrapper", "prepareKotlinBuildScriptModel", "kotlinDslAccessorsReport",
                            "rewindTaskOrder", "rewindCheckBuild", "rewindAuditBuild", "rewindDiffArtifacts",
                            "rewindExplainCache", "rewindAuditCodegen", "rewindStateMatrix",
                            "rewindCheckIncrementalCleanup", "rewindAuditWarmLeaks",
                            "rewindCheck", "rewindReplay", "rewindFork"
                        )
                        val excludedGroups = setOf("help", "build setup", "IDE")
                        val internalBuildNames = setOf(
                            "compileJava", "compileKotlin", "processResources", "classes",
                            "compileTestJava", "compileTestKotlin", "processTestResources", "testClasses",
                            "compileTestFixturesJava", "compileTestFixturesKotlin", "processTestFixturesResources", "testFixturesClasses",
                            "jar", "javadoc", "assemble", "build", "checkKotlinGradlePluginConfigurationErrors"
                        )

                        fun isExcludedCli(taskName: String, taskPath: String): Boolean {
                            if (cliExcluded.isEmpty()) return false
                            val trimmedPath = taskPath.removePrefix(":")
                            return taskName in cliExcluded || taskPath in cliExcluded || trimmedPath in cliExcluded
                        }

                        val allTasks = root.allprojects.flatMap { proj ->
                            proj.tasks.names.toList().mapNotNull { name ->
                                runCatching { proj.tasks.getByName(name) }.getOrNull()
                            }
                        }.sortedBy { it.path }
                        if (allTasks.size <= 1) return@projectsEvaluated

                        val byPath = allTasks.associateBy { it.path }
                        val orderablePaths = allTasks
                            .filter { t -> skippedPrefixes.none { t.name.startsWith(it) } && !isExcludedCli(t.name, t.path) }
                            .mapTo(LinkedHashSet()) { it.path }
                        val forcedPaths = parsedForce.mapNotNull { resolveTaskPathFallback(it, orderablePaths) }.distinct()
                        val resolvedSwapPair = parsedSwap?.let { (a, b) ->
                            val pa = resolveTaskPathFallback(a, orderablePaths)
                            val pb = resolveTaskPathFallback(b, orderablePaths)
                            if (pa != null && pb != null && pa != pb) pa to pb else null
                        }
                        val explicitOverridePaths = linkedSetOf<String>()
                        explicitOverridePaths.addAll(forcedPaths)
                        if (resolvedSwapPair != null) {
                            explicitOverridePaths.add(resolvedSwapPair.first)
                            explicitOverridePaths.add(resolvedSwapPair.second)
                        }
                        if (explicitOverridePaths.isEmpty()) return@projectsEvaluated

                        fun collectRawDepEntriesFallback(
                            owner: org.gradle.api.Task,
                            raw: Any?,
                            byPathMap: Map<String, org.gradle.api.Task>,
                            out: MutableSet<String>,
                            visited: MutableSet<Any>
                        ) {
                            if (raw == null || !visited.add(raw)) return
                            when (raw) {
                                is org.gradle.api.Task -> {
                                    if (raw.path != owner.path && raw.path in byPathMap) {
                                        out.add(raw.path)
                                    }
                                }
                                is org.gradle.api.tasks.TaskProvider<*> -> {
                                    val projPath = owner.project.path
                                    val candidatePath = if (projPath == ":") ":${raw.name}" else "$projPath:${raw.name}"
                                    if (candidatePath != owner.path && candidatePath in byPathMap) {
                                        out.add(candidatePath)
                                    } else {
                                        val resolved = runCatching { raw.get() }.getOrNull()
                                        if (resolved != null && resolved.path != owner.path && resolved.path in byPathMap) {
                                            out.add(resolved.path)
                                        }
                                    }
                                }
                                is CharSequence -> {
                                    val token = raw.toString().trim()
                                    if (token.isNotEmpty()) {
                                        val projPath = owner.project.path
                                        val candidatePath = when {
                                            token.startsWith(":") -> token
                                            token.contains(':') -> ":$token"
                                            projPath == ":" -> ":$token"
                                            else -> "$projPath:$token"
                                        }
                                        if (candidatePath != owner.path && candidatePath in byPathMap) {
                                            out.add(candidatePath)
                                        }
                                    }
                                }
                                is org.gradle.api.tasks.TaskDependency -> {
                                    val resolved = runCatching { raw.getDependencies(owner) }.getOrNull() ?: return
                                    for (d in resolved) {
                                        if (d.path != owner.path && d.path in byPathMap) {
                                            out.add(d.path)
                                        }
                                    }
                                }
                                is org.gradle.api.Buildable -> {
                                    val resolved = runCatching { raw.buildDependencies.getDependencies(owner) }.getOrNull() ?: return
                                    for (d in resolved) {
                                        if (d.path != owner.path && d.path in byPathMap) {
                                            out.add(d.path)
                                        }
                                    }
                                }
                                is org.gradle.api.provider.Provider<*> -> {
                                    val resolved = runCatching { raw.orNull }.getOrNull()
                                    if (resolved != null) {
                                        collectRawDepEntriesFallback(owner, resolved, byPathMap, out, visited)
                                    }
                                }
                                is java.util.concurrent.Callable<*> -> {
                                    val resolved = runCatching { raw.call() }.getOrNull()
                                    if (resolved != null) {
                                        collectRawDepEntriesFallback(owner, resolved, byPathMap, out, visited)
                                    }
                                }
                                is Function0<*> -> {
                                    val resolved = runCatching { raw.invoke() }.getOrNull()
                                    if (resolved != null) {
                                        collectRawDepEntriesFallback(owner, resolved, byPathMap, out, visited)
                                    }
                                }
                                is Iterable<*> -> {
                                    for (elem in raw) {
                                        collectRawDepEntriesFallback(owner, elem, byPathMap, out, visited)
                                    }
                                }
                                is Array<*> -> {
                                    for (elem in raw) {
                                        collectRawDepEntriesFallback(owner, elem, byPathMap, out, visited)
                                    }
                                }
                            }
                        }

                        val predecessors = HashMap<String, MutableSet<String>>(allTasks.size)
                        for (t in allTasks) {
                            predecessors[t.path] = linkedSetOf()
                        }
                        val finalizedByByTask = LinkedHashMap<String, List<String>>()
                        for (t in allTasks) {
                            val preds = predecessors.getValue(t.path)
                            val deps = runCatching { t.taskDependencies.getDependencies(t) }.getOrNull()
                            if (deps != null) {
                                for (d in deps) {
                                    if (d.path != t.path && d.path in byPath) {
                                        preds.add(d.path)
                                    }
                                }
                            } else {
                                collectRawDepEntriesFallback(
                                    t,
                                    t.dependsOn,
                                    byPath,
                                    preds,
                                    java.util.Collections.newSetFromMap(java.util.IdentityHashMap())
                                )
                            }
                            val inputDeps = runCatching { t.inputs.files.buildDependencies.getDependencies(t) }.getOrDefault(emptySet())
                            val compileDeps = when (t) {
                                is org.gradle.api.tasks.compile.AbstractCompile ->
                                    runCatching { t.classpath.buildDependencies.getDependencies(t) }.getOrDefault(emptySet())
                                is org.gradle.api.tasks.testing.Test ->
                                    runCatching { t.classpath.buildDependencies.getDependencies(t) }.getOrDefault(emptySet())
                                else -> emptySet()
                            }
                            val mra = runCatching { t.mustRunAfter.getDependencies(t) }.getOrDefault(emptySet())
                            for (d in inputDeps + compileDeps + mra) {
                                if (d.path != t.path && d.path in byPath) {
                                    preds.add(d.path)
                                }
                            }
                            val finals = runCatching { t.finalizedBy.getDependencies(t) }.getOrDefault(emptySet())
                            val finalPaths = finals.mapNotNull { f ->
                                if (f.path != t.path && f.path in byPath) f.path else null
                            }
                            if (finalPaths.isNotEmpty()) {
                                finalizedByByTask[t.path] = finalPaths
                            }
                        }
                        addFinalizedByPredecessorsFallback(predecessors, finalizedByByTask)

                        val fnv1aOffsetBasis = -0x340d631b7bdddcdbL
                        val fnv1aPrime = 0x100000001b3L
                        fun computeSeededPriorityFallback(seed: Long, taskPath: String): Long {
                            var hash = fnv1aOffsetBasis xor seed
                            for (b in taskPath.toByteArray(java.nio.charset.StandardCharsets.UTF_8)) {
                                hash = (hash xor (b.toLong() and 0xFFL)) * fnv1aPrime
                            }
                            val s = hash + -0x61c8864680b583ebL
                            var z = s
                            z = (z xor (z ushr 30)) * -0x40a7b892e31b1a47L
                            z = (z xor (z ushr 27)) * -0x6b2fb644ecceee15L
                            return z xor (z ushr 31)
                        }
                        val priorities = HashMap<String, Long>(allTasks.size)
                        for (t in allTasks) {
                            priorities[t.path] = computeSeededPriorityFallback(seedVal, t.path)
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
                        val ready = java.util.PriorityQueue<org.gradle.api.Task>(java.util.Comparator { a, b ->
                            val cmp = java.lang.Long.compareUnsigned(priorities.getValue(a.path), priorities.getValue(b.path))
                            if (cmp != 0) cmp else a.path.compareTo(b.path)
                        })
                        for (t in allTasks) {
                            if (inDegree.getValue(t.path) == 0) {
                                ready.add(t)
                            }
                        }
                        val topoOrder = ArrayList<org.gradle.api.Task>(allTasks.size)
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

                        val candidates = topoOrder.filter { t ->
                            skippedPrefixes.none { t.name.startsWith(it) } &&
                                !isExcludedCli(t.name, t.path) &&
                                (t.path in explicitOverridePaths || (t.name !in excludedNames && t.group !in excludedGroups))
                        }
                        val requestedNames = gradle.startParameter.taskNames.toSet()
                        val targetTasks = candidates.filter { t ->
                            t.path in explicitOverridePaths ||
                                t is org.gradle.api.tasks.testing.Test || t.name == "check" || t.name.startsWith("verify") ||
                                t.path in requestedNames || t.name in requestedNames ||
                                t.name !in internalBuildNames
                        }
                        val rawToOrder = (if (targetTasks.size <= 200) {
                            targetTasks
                        } else {
                            targetTasks.filter { t ->
                                t.path in explicitOverridePaths ||
                                    t is org.gradle.api.tasks.testing.Test || t.name == "check" || t.name.startsWith("verify") ||
                                    t.path in requestedNames || t.name in requestedNames
                            }
                        }).filterNot { t -> isExcludedCli(t.name, t.path) }

                        var orderedPaths = rawToOrder.map { it.path }
                        if (forcedPaths.isNotEmpty()) {
                            orderedPaths = reorderForceFallback(orderedPaths, forcedPaths, predecessors)
                        }
                        if (resolvedSwapPair != null) {
                            orderedPaths = reorderSwapFallback(
                                orderedPaths,
                                resolvedSwapPair.first,
                                resolvedSwapPair.second,
                                predecessors
                            )
                        }
                        val toOrder = orderedPaths.mapNotNull { byPath[it] }
                        synthesizeSafeMustRunAfterPairsFallback(
                            orderedPaths = toOrder.map { it.path },
                            basePreds = predecessors
                        ) { prevPath, nextPath ->
                            val prev = byPath[prevPath]
                            val next = byPath[nextPath]
                            if (prev != null && next != null) {
                                next.mustRunAfter(prev)
                            }
                        }

                        val reportFile = root.layout.buildDirectory.file("reports/rewind/task-order.txt").get().asFile
                        val writeLock = Any()
                        val executedEntries = ArrayList<String>()
                        for (t in toOrder) {
                            if (!preserveCache) {
                                t.outputs.upToDateWhen { false }
                                t.outputs.cacheIf { false }
                            }
                            val taskPath = t.path
                            t.doFirst {
                                synchronized(writeLock) {
                                    executedEntries.add("$taskPath\tExecuted")
                                    reportFile.parentFile?.mkdirs()
                                    val lines = ArrayList<String>()
                                    lines.add("# rewind task order seed=$seedVal")
                                    if (swapPropRaw != null) {
                                        lines.add("# rewind swapTaskPair=$swapPropRaw")
                                    }
                                    if (forcePropRaw != null) {
                                        lines.add("# rewind forceTaskOrder=$forcePropRaw")
                                    }
                                    lines.addAll(executedEntries)
                                    reportFile.writeText(lines.joinToString("\n", postfix = "\n"))
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
