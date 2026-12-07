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
                        tasks.withType(org.gradle.api.tasks.testing.Test::class.java).configureEach {
                            forkEvery = 1
                            maxParallelForks = 1
                            outputs.upToDateWhen { false }
                            outputs.cacheIf { false }
                            jvmArgs(
                                "-javaagent:${file(agentJar).absolutePath}",
                                "-Djunit.jupiter.extensions.autodetection.enabled=true",
                                "-Drewind.active=true",
                                "-Drewind.strategy=${findProperty("rewind.strategy") ?: "pct"}",
                                "-Drewind.seed=${findProperty("rewind.seed") ?: "0"}",
                                "-Drewind.depth=${findProperty("rewind.depth") ?: "3"}"
                            )
                        }
                    }
                }
            }
        }
    }
}
