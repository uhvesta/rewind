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

val initScriptLoader = initscript.classLoader
@Suppress("UNCHECKED_CAST")
val rewindPluginClass: Class<out org.gradle.api.Plugin<*>>? = runCatching {
    Class.forName("dev.rewind.gradle.RewindPlugin", true, initScriptLoader)
        .asSubclass(org.gradle.api.Plugin::class.java) as Class<out org.gradle.api.Plugin<*>>
}.getOrNull()

if (gradle.parent == null) {
    gradle.beforeProject {
        if (rewindPluginClass != null) {
            if (path == ":") {
                if (!plugins.hasPlugin(rewindPluginClass)) {
                    plugins.apply(rewindPluginClass)
                }
            } else {
                val applyRewind = org.gradle.api.Action<org.gradle.api.plugins.AppliedPlugin> {
                    if (!plugins.hasPlugin(rewindPluginClass)) {
                        plugins.apply(rewindPluginClass)
                    }
                }
                pluginManager.withPlugin("java", applyRewind)
                pluginManager.withPlugin("org.jetbrains.kotlin.multiplatform", applyRewind)
            }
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
                        if (task.jvmArgs.orEmpty().none { it.startsWith(prefix) } &&
                            !task.systemProperties.containsKey(propName)
                        ) {
                            task.jvmArgs("$prefix$value")
                        }
                    }

                    // Fallback direct Test instrumentation if plugin jar was not on initscript classpath
                    val enabled = providers.gradleProperty("rewind.enabled").orNull?.toBoolean() == true
                    val agentJar = providers.gradleProperty("rewind.agentJar").orNull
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
                                addTestListener(object : org.gradle.api.tasks.testing.TestListener {
                                    override fun beforeSuite(suite: org.gradle.api.tasks.testing.TestDescriptor) {}
                                    override fun beforeTest(testDescriptor: org.gradle.api.tasks.testing.TestDescriptor) {}
                                    override fun afterSuite(suite: org.gradle.api.tasks.testing.TestDescriptor, result: org.gradle.api.tasks.testing.TestResult) {}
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
                        "rewind.collectionShuffle",
                        "rewind.checkStaticMutation",
                        "rewind.detectPortLeaks",
                        "rewind.detectCheckThenAct",
                        "rewind.detectFragileAsserts",
                        "rewind.shuffleClasspath"
                    ).mapNotNull { propName ->
                        providers.gradleProperty(propName).orNull?.trim()?.takeIf { it.isNotEmpty() }?.let { propName to it }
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
            pluginManager.withPlugin("java", applyFallback)
            pluginManager.withPlugin("org.jetbrains.kotlin.multiplatform", applyFallback)
        }
    }
}
