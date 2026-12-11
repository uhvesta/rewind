// Always-on Tier 0/1/2 Gradle build profiler init script (failure-only capsule-v1.json & tier1/tier2 persistence).
// Configure tier with -Prewind.profile=tier0|tier1|tier2, -Prewind.profileTier=..., or REWIND_PROFILE / REWIND_PROFILE_TIER.
// Disable with -Prewind.profile=off or REWIND_PROFILE=off.

initscript {
    fun isOffValue(raw: String?): Boolean {
        val v = raw?.trim() ?: return false
        return v.equals("off", ignoreCase = true) ||
            v.equals("false", ignoreCase = true) ||
            v.equals("0", ignoreCase = true) ||
            v.equals("disabled", ignoreCase = true)
    }

    val rawProfile = runCatching { gradle.startParameter.projectProperties["rewind.profile"] }.getOrNull()
        ?.takeIf { it.trim().isNotEmpty() }
        ?: System.getProperty("rewind.profile")?.takeIf { it.trim().isNotEmpty() }
        ?: runCatching { gradle.startParameter.systemPropertiesArgs["rewind.profile"] }.getOrNull()
            ?.takeIf { it.trim().isNotEmpty() }
        ?: System.getenv("REWIND_PROFILE")?.takeIf { it.trim().isNotEmpty() }

    if (!isOffValue(rawProfile)) {
        val pluginJarProp = System.getProperty("rewind.pluginJar")?.takeIf { it.trim().isNotEmpty() }
            ?: runCatching { gradle.startParameter.systemPropertiesArgs["rewind.pluginJar"] }.getOrNull()
                ?.takeIf { it.trim().isNotEmpty() }
            ?: runCatching { gradle.startParameter.projectProperties["rewind.pluginJar"] }.getOrNull()
                ?.takeIf { it.trim().isNotEmpty() }
            ?: System.getenv("REWIND_PLUGIN_JAR")?.takeIf { it.trim().isNotEmpty() }

        if (pluginJarProp != null && file(pluginJarProp).isFile) {
            dependencies {
                classpath(files(pluginJarProp))
            }
        } else {
            val scriptDir = sourceFile?.parentFile
            val rewindHome = System.getenv("REWIND_HOME")?.takeIf { it.isNotBlank() }
            val userRewindHome = "${System.getProperty("user.home")}/.rewind"
            val candidates = listOfNotNull(
                scriptDir?.let { File(it, "../lib/rewind-gradle-plugin.jar") },
                scriptDir?.let { File(it, "../libs/rewind-gradle-plugin-0.1.0.jar") },
                scriptDir?.let { File(it, "../../../build/libs/rewind-gradle-plugin-0.1.0.jar") },
                rewindHome?.let { File(it, "lib/rewind-gradle-plugin.jar") },
                File(userRewindHome, "lib/rewind-gradle-plugin.jar")
            )
            val found = candidates.firstOrNull { it.isFile }
            if (found != null) {
                dependencies {
                    classpath(files(found))
                }
            }
        }
    }
}

if (gradle.parent == null) {
    fun isProfileOffValue(raw: String?): Boolean {
        val v = raw?.trim() ?: return false
        return v.equals("off", ignoreCase = true) ||
            v.equals("false", ignoreCase = true) ||
            v.equals("0", ignoreCase = true) ||
            v.equals("disabled", ignoreCase = true)
    }

    val rawInitProfile = runCatching { gradle.startParameter.projectProperties["rewind.profile"] }.getOrNull()
        ?.takeIf { it.trim().isNotEmpty() }
        ?: System.getProperty("rewind.profile")?.takeIf { it.trim().isNotEmpty() }
        ?: runCatching { gradle.startParameter.systemPropertiesArgs["rewind.profile"] }.getOrNull()
            ?.takeIf { it.trim().isNotEmpty() }
        ?: System.getenv("REWIND_PROFILE")?.takeIf { it.trim().isNotEmpty() }

    if (!isProfileOffValue(rawInitProfile)) {
        val initScriptLoader = initscript.classLoader
        @Suppress("UNCHECKED_CAST")
        val profilePluginClass: Class<out org.gradle.api.Plugin<*>>? = runCatching {
            Class.forName("dev.rewind.gradle.RewindProfilePlugin", true, initScriptLoader)
                .asSubclass(org.gradle.api.Plugin::class.java) as Class<out org.gradle.api.Plugin<*>>
        }.getOrNull()

        if (profilePluginClass != null) {
            gradle.beforeProject {
                runCatching {
                    val propVal = providers.gradleProperty("rewind.profile").orNull?.takeIf { it.trim().isNotEmpty() }
                        ?: runCatching { gradle.startParameter.projectProperties["rewind.profile"] }.getOrNull()
                            ?.takeIf { it.trim().isNotEmpty() }
                        ?: System.getProperty("rewind.profile")?.takeIf { it.trim().isNotEmpty() }
                        ?: runCatching { gradle.startParameter.systemPropertiesArgs["rewind.profile"] }.getOrNull()
                            ?.takeIf { it.trim().isNotEmpty() }
                        ?: providers.environmentVariable("REWIND_PROFILE").orNull?.takeIf { it.trim().isNotEmpty() }
                        ?: System.getenv("REWIND_PROFILE")?.takeIf { it.trim().isNotEmpty() }

                    if (!isProfileOffValue(propVal) && !plugins.hasPlugin(profilePluginClass)) {
                        plugins.apply(profilePluginClass)
                    }
                }
            }
        }
    }
}
