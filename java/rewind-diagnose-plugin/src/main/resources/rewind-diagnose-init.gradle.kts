// Standalone Gradle init script for zero-overhead failure diagnosis:
//   gradle test -I /path/to/rewind-diagnose-init.gradle.kts
//   gradle build -I /path/to/rewind-diagnose-init.gradle.kts -Drewind.diagnosePluginJar=/path/to/rewind-diagnose-plugin.jar

initscript {
    val pluginJarProp = System.getProperty("rewind.diagnosePluginJar")
        ?: runCatching { gradle.startParameter.systemPropertiesArgs["rewind.diagnosePluginJar"] }.getOrNull()
        ?: System.getenv("REWIND_DIAGNOSE_PLUGIN_JAR")
    if (pluginJarProp != null && file(pluginJarProp).isFile) {
        dependencies {
            classpath(files(pluginJarProp))
        }
    } else {
        val scriptDir = sourceFile?.parentFile
        val rewindHome = System.getenv("REWIND_HOME")?.takeIf { it.isNotBlank() }
            ?: "${System.getProperty("user.home")}/.rewind"
        val candidates = listOfNotNull(
            scriptDir?.let { File(it, "../lib/rewind-diagnose-plugin.jar") },
            scriptDir?.let { File(it, "../libs/rewind-diagnose-plugin-0.1.0.jar") },
            scriptDir?.let { File(it, "../../../build/libs/rewind-diagnose-plugin-0.1.0.jar") },
            File(rewindHome, "lib/rewind-diagnose-plugin.jar")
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
val diagnosePluginClass: Class<out org.gradle.api.Plugin<*>>? = runCatching {
    Class.forName("dev.rewind.diagnose.RewindDiagnosePlugin", true, initScriptLoader)
        .asSubclass(org.gradle.api.Plugin::class.java) as Class<out org.gradle.api.Plugin<*>>
}.getOrNull()

if (gradle.parent == null && diagnosePluginClass != null) {
    gradle.beforeProject {
        if (!plugins.hasPlugin(diagnosePluginClass)) {
            plugins.apply(diagnosePluginClass)
        }
    }
}
