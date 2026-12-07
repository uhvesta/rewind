// Standalone Gradle init script for running RewindJVM on external Gradle builds:
//   gradle rewindCheck -I /path/to/rewind-init.gradle.kts
//   gradle test -Prewind.enabled=true -I /path/to/rewind-init.gradle.kts

initscript {
    val pluginJarProp = System.getProperty("rewind.pluginJar") ?: System.getenv("REWIND_PLUGIN_JAR")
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
    allprojects {
        if (rewindPluginClass != null) {
            if (this == rootProject) {
                if (!plugins.hasPlugin(rewindPluginClass)) {
                    plugins.apply(rewindPluginClass)
                }
            } else {
                afterEvaluate {
                    if (plugins.hasPlugin("java") && !plugins.hasPlugin(rewindPluginClass)) {
                        plugins.apply(rewindPluginClass)
                    }
                }
            }
        } else {
            afterEvaluate {
                if (plugins.hasPlugin("java") && !plugins.hasPlugin("dev.rewind.jvm")) {
                    // Fallback direct Test instrumentation if plugin jar was not on initscript classpath
                    val enabled = findProperty("rewind.enabled")?.toString()?.toBoolean() == true
                    val agentJar = findProperty("rewind.agentJar")?.toString()
                        ?: System.getenv("REWIND_AGENT_JAR")
                    if (enabled && agentJar != null && file(agentJar).isFile) {
                        val tier = findProperty("rewind.tier")?.toString()?.trim()?.lowercase()
                        val defaultGranularity = if (tier == "fast") "sync" else "full"
                        val defaultRecordEvents = if (tier == "fast" || tier == "balanced") "onFailure" else "always"
                        val defaultReuseForks = (tier == "fast" || tier == "balanced")
                        val defaultPreserveCache = (tier == "fast")
                        val defaultAutoSeed = (tier == "fast" || tier == "balanced")

                        val granularity = findProperty("rewind.granularity")?.toString()?.trim()?.takeIf { it.isNotEmpty() } ?: defaultGranularity
                        val recordEvents = findProperty("rewind.recordEvents")?.toString()?.trim()?.takeIf { it.isNotEmpty() } ?: defaultRecordEvents
                        val reuseForks = findProperty("rewind.reuseForks")?.toString()?.trim()?.toBooleanStrictOrNull() ?: defaultReuseForks
                        val preserveCache = findProperty("rewind.preserveCache")?.toString()?.trim()?.toBooleanStrictOrNull() ?: defaultPreserveCache
                        val autoSeed = findProperty("rewind.autoSeed")?.toString()?.trim()?.toBooleanStrictOrNull() ?: defaultAutoSeed
                        val seed = findProperty("rewind.seed")?.toString()?.takeIf { it.isNotBlank() }
                            ?: if (autoSeed) java.util.concurrent.ThreadLocalRandom.current().nextLong(0L, Long.MAX_VALUE).toString() else "0"

                        tasks.withType(org.gradle.api.tasks.testing.Test::class.java).configureEach {
                            val testTask = this
                            if (!reuseForks) {
                                forkEvery = 1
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
                                "-javaagent:${file(agentJar).absolutePath}",
                                "-Djunit.jupiter.extensions.autodetection.enabled=true",
                                "-Djunit.jupiter.execution.parallel.enabled=false",
                                "-Drewind.active=true",
                                "-Drewind.strategy=${findProperty("rewind.strategy") ?: "pct"}",
                                "-Drewind.seed=$seed",
                                "-Drewind.depth=${findProperty("rewind.depth") ?: "3"}",
                                "-Drewind.granularity=$granularity",
                                "-Drewind.recordEvents=$recordEvents"
                            )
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
                    }
                }
            }
        }
    }
}
