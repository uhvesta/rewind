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

                        fun parseStrictBool(raw: String?): Boolean? {
                            val v = raw?.trim() ?: return null
                            return when {
                                v.equals("true", ignoreCase = true) -> true
                                v.equals("false", ignoreCase = true) -> false
                                else -> null
                            }
                        }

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
                                "rewind.testngGroups",
                                "rewind.testngExcludedGroups"
                            )
                            for (propName in optionalForwardedProps) {
                                val value = providers.gradleProperty(propName).orNull?.trim()?.takeIf { it.isNotEmpty() }
                                if (value != null) {
                                    jvmArgs("-D$propName=$value")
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
                    if (workerSeedFallback != null) {
                        afterEvaluate {
                            tasks.withType(org.gradle.api.tasks.testing.Test::class.java).configureEach {
                                if (jvmArgs.orEmpty().none { it.startsWith("-Drewind.workerSeed=") } &&
                                    !systemProperties.containsKey("rewind.workerSeed")
                                ) {
                                    jvmArgs("-Drewind.workerSeed=$workerSeedFallback")
                                }
                            }
                            tasks.withType(org.gradle.api.tasks.JavaExec::class.java).configureEach {
                                if (jvmArgs.orEmpty().none { it.startsWith("-Drewind.workerSeed=") } &&
                                    !systemProperties.containsKey("rewind.workerSeed")
                                ) {
                                    jvmArgs("-Drewind.workerSeed=$workerSeedFallback")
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
