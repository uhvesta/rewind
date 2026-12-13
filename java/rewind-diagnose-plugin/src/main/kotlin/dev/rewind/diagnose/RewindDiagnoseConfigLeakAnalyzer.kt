package dev.rewind.diagnose

import org.gradle.api.Project
import org.gradle.api.Task
import org.gradle.api.artifacts.ExternalModuleDependency
import org.gradle.api.artifacts.repositories.ArtifactRepository
import org.gradle.api.artifacts.repositories.IvyArtifactRepository
import org.gradle.api.artifacts.repositories.MavenArtifactRepository
import org.gradle.api.file.Directory
import org.gradle.api.file.FileCollection
import org.gradle.api.file.FileSystemLocation
import org.gradle.api.file.RegularFile
import org.gradle.api.internal.AbstractTask
import org.gradle.api.internal.TaskInputsInternal
import org.gradle.api.internal.TaskInternal
import org.gradle.api.internal.TaskOutputsInternal
import org.gradle.api.internal.tasks.DefaultTaskInputs
import org.gradle.api.internal.tasks.TaskPropertyUtils
import org.gradle.api.invocation.Gradle
import org.gradle.api.provider.Provider
import org.gradle.api.services.BuildServiceRegistration
import org.gradle.api.services.internal.BuildServiceProvider
import org.gradle.api.tasks.AbstractCopyTask
import org.gradle.api.tasks.CacheableTask
import org.gradle.api.tasks.Delete
import org.gradle.api.tasks.JavaExec
import org.gradle.api.tasks.diagnostics.AbstractReportTask
import org.gradle.api.tasks.testing.Test
import org.gradle.api.tasks.wrapper.Wrapper
import org.gradle.internal.execution.model.InputNormalizer
import org.gradle.internal.fingerprint.DirectorySensitivity
import org.gradle.internal.fingerprint.FileNormalizer
import org.gradle.internal.fingerprint.LineEndingSensitivity
import org.gradle.internal.properties.InputBehavior
import org.gradle.internal.properties.InputFilePropertyType
import org.gradle.internal.properties.PropertyValue
import org.gradle.internal.properties.PropertyVisitor
import org.gradle.internal.properties.bean.PropertyWalker
import org.gradle.tooling.events.OperationCompletionListener
import java.io.File
import java.io.Serializable
import java.lang.reflect.Field
import java.lang.reflect.Method
import java.lang.reflect.Modifier
import java.nio.file.Path
import java.time.LocalDate
import java.util.ArrayDeque
import java.util.Properties
import java.util.function.BiConsumer
import java.util.function.BiFunction
import java.util.function.Function
import java.util.TreeMap
import java.util.concurrent.ConcurrentHashMap
import kotlin.math.abs

/**
 * Pure Gradle API configuration-time, task-input normalizer, property-tracking,
 * wiring, build-service, and configuration-I/O leak analyzer for
 * `-Prewind.auditConfigLeaks=true` and `-Prewind.auditConfigIo=true`.
 */
internal object RewindDiagnoseConfigLeakAnalyzer {

    private val BUILTIN_GRADLE_TASK_NAMES = setOf(
        "clean",
        "help",
        "tasks",
        "projects",
        "properties",
        "dependencies",
        "dependencyInsight",
        "buildEnvironment",
        "components",
        "dependentComponents",
        "model",
        "outgoingVariants",
        "resolvableConfigurations",
        "init",
        "wrapper",
        "prepareKotlinBuildScriptModel",
        "kotlinDslAccessorsReport",
        "checkKotlinGradlePluginConfigurationErrors",
        "javaToolchains",
        "updateDaemonJvm"
    )

    private val IGNORED_TASK_GROUPS = setOf("help", "build setup", "IDE")

    internal val STANDARD_JAVA_TASK_NAMES = setOf(
        "compileJava",
        "compileTestJava",
        "compileTestFixturesJava",
        "processResources",
        "processTestResources",
        "processTestFixturesResources",
        "jar",
        "test",
        "classes",
        "testClasses"
    )

    private val COMPILE_DATA_EXTENSIONS = setOf(
        "json", "yaml", "yml", "proto", "sql", "properties", "xml"
    )

    private val RUNTIME_DATA_EXTENSIONS = setOf(
        "json", "yaml", "yml", "proto", "sql", "txt", "whl", "tar", "tgz", "gz", "csv"
    )

    private val TRACKED_PROPERTY_ANNOTATION_NAMES = setOf(
        "org.gradle.api.tasks.Input",
        "org.gradle.api.tasks.InputFile",
        "org.gradle.api.tasks.InputFiles",
        "org.gradle.api.tasks.InputDirectory",
        "org.gradle.api.tasks.Nested",
        "org.gradle.api.tasks.Classpath",
        "org.gradle.api.tasks.CompileClasspath",
        "org.gradle.api.tasks.OutputFile",
        "org.gradle.api.tasks.OutputFiles",
        "org.gradle.api.tasks.OutputDirectory",
        "org.gradle.api.tasks.OutputDirectories",
        "org.gradle.api.tasks.Destroys",
        "org.gradle.api.tasks.LocalState",
        "org.gradle.api.tasks.Internal",
        "org.gradle.api.tasks.Console",
        "org.gradle.api.model.ReplacedBy",
        "org.gradle.api.services.ServiceReference",
        "javax.inject.Inject",
        "jakarta.inject.Inject",
        "org.gradle.api.tasks.options.Option"
    )

    private val IGNORED_GETTER_NAMES = setOf(
        "getMetaClass",
        "getProperty",
        "getClass",
        "getDeclaringClass"
    )

    private val STANDARD_JAVA_INTERNAL_PROPERTY_PREFIXES = listOf(
        "options.",
        "modularity.",
        "debugOptions.",
        "forkOptions.",
        "testFramework.",
        "reports.",
        "archive",
        "destination",
        "manifest"
    )

    private val STANDARD_JAVA_INTERNAL_PROPERTY_EXACT = setOf(
        "sourceCompatibility",
        "targetCompatibility",
        "duplicatesStrategy",
        "filteringCharset",
        "includeEmptyDirs",
        "caseSensitive",
        "reproducibleFileOrder",
        "preserveFileTimestamps",
        "dirMode",
        "fileMode"
    )

    private val IDENTITY_HASH_FULL_REGEX = Regex("^.+@[0-9a-fA-F]{4,16}$")
    private val EPOCH_MILLIS_REGEX = Regex("^1[6-9]\\d{11}$")
    private val EPOCH_SECONDS_REGEX = Regex("^1[6-9]\\d{8}$")
    private val ISO_DATE_TIME_REGEX = Regex(".*\\b(\\d{4}-\\d{2}-\\d{2})[T ]\\d{2}:\\d{2}:\\d{2}.*")

    private val IGNORED_SYSPROP_PREFIXES = listOf(
        "java.", "jdk.", "sun.", "os.", "file.", "awt.", "javax.",
        "gradle.", "org.gradle.", "kotlin.", "kotlinx.", "org.jetbrains.", "idea.",
        "rewind.", "dev.rewind.", "groovy.", "jna.", "jansi.", "library.jansi.", "library.jna.",
        "http.", "https.", "ftp.", "socks", "apple.", "com.apple.",
        "user.language", "user.country", "user.variant", "user.script", "user.timezone"
    )

    private val IGNORED_SYSPROP_EXACT = setOf(
        "line.separator",
        "path.separator",
        "native.encoding",
        "stdout.encoding",
        "stderr.encoding",
        "gopherProxySet",
        "user.dir"
    )

    private val INFRASTRUCTURE_CALLER_PREFIXES = listOf(
        "org.gradle.",
        "org.jetbrains.",
        "kotlinx.",
        "kotlin.",
        "org.codehaus.groovy.",
        "org.codehaus.",
        "groovy.",
        "dev.rewind.",
        "java.",
        "javax.",
        "sun.",
        "jdk.",
        "com.sun.",
        "worker.org.gradle.",
        "org.apache.",
        "org.slf4j.",
        "ch.qos.logback.",
        "com.google.common.",
        "org.objectweb.asm.",
        "net.rubygrapefruit.",
        "io.netty.",
        "org.junit.",
        "org.testng.",
        "org.opentest4j."
    )

    private val REWIND_ORIGIN_TRACE_MARKERS = listOf(
        "dev.rewind.gradle.",
        "dev.rewind.diagnose",
        "dev.rewind.agent.",
        "dev.rewind.rt.",
        "dev.rewind.jvm",
        "rewind-init.gradle",
        "rewind-diagnose-init.gradle",
        "rewind-profile-init.gradle",
        "rewind-gradle-plugin",
        "rewind-diagnose-plugin"
    )

    private val GENERIC_USERNAMES = setOf("root", "user", "test", "java", "main", "build", "admin", "runner")

    data class ConfigLeakFinding(
        val kind: String,
        val severity: String,
        val projectPath: String,
        val taskPath: String? = null,
        val configurationName: String? = null,
        val propertyKey: String? = null,
        val dependency: String? = null,
        val matchedKind: String? = null,
        val detail: String,
        val remediation: String
    ) {
        fun dedupKey(): String = dedupKeyFor(
            kind = kind,
            projectPath = projectPath,
            taskPath = taskPath,
            configurationName = configurationName,
            propertyKey = propertyKey,
            dependency = dependency,
            matchedKind = matchedKind
        )

        fun toJson(): String {
            val sb = StringBuilder(256)
            sb.append("{\n")
            sb.append("  \"kind\": ").append(RewindDiagnoseService.jsonStringOrNull(kind)).append(",\n")
            sb.append("  \"severity\": ").append(RewindDiagnoseService.jsonStringOrNull(severity)).append(",\n")
            sb.append("  \"projectPath\": ").append(RewindDiagnoseService.jsonStringOrNull(projectPath)).append(",\n")
            sb.append("  \"taskPath\": ").append(RewindDiagnoseService.jsonStringOrNull(taskPath)).append(",\n")
            sb.append("  \"configurationName\": ").append(RewindDiagnoseService.jsonStringOrNull(configurationName)).append(",\n")
            sb.append("  \"propertyKey\": ").append(RewindDiagnoseService.jsonStringOrNull(propertyKey)).append(",\n")
            sb.append("  \"dependency\": ").append(RewindDiagnoseService.jsonStringOrNull(dependency)).append(",\n")
            sb.append("  \"matchedKind\": ").append(RewindDiagnoseService.jsonStringOrNull(matchedKind)).append(",\n")
            sb.append("  \"detail\": ").append(RewindDiagnoseService.jsonStringOrNull(detail)).append(",\n")
            sb.append("  \"remediation\": ").append(RewindDiagnoseService.jsonStringOrNull(remediation)).append("\n")
            sb.append("}")
            return sb.toString()
        }
    }

    data class ConfigIoFinding(
        val kind: String,
        val severity: String,
        val projectPath: String,
        val taskPath: String? = null,
        val propertyKey: String? = null,
        val matchedKind: String? = null,
        val detail: String,
        val remediation: String
    ) {
        fun dedupKey(): String = "$kind|$projectPath|$taskPath|$propertyKey|$matchedKind"

        fun toJson(): String {
            val sb = StringBuilder(256)
            sb.append("{\n")
            sb.append("  \"kind\": ").append(RewindDiagnoseService.jsonStringOrNull(kind)).append(",\n")
            sb.append("  \"severity\": ").append(RewindDiagnoseService.jsonStringOrNull(severity)).append(",\n")
            sb.append("  \"projectPath\": ").append(RewindDiagnoseService.jsonStringOrNull(projectPath)).append(",\n")
            sb.append("  \"taskPath\": ").append(RewindDiagnoseService.jsonStringOrNull(taskPath)).append(",\n")
            sb.append("  \"propertyKey\": ").append(RewindDiagnoseService.jsonStringOrNull(propertyKey)).append(",\n")
            sb.append("  \"matchedKind\": ").append(RewindDiagnoseService.jsonStringOrNull(matchedKind)).append(",\n")
            sb.append("  \"detail\": ").append(RewindDiagnoseService.jsonStringOrNull(detail)).append(",\n")
            sb.append("  \"remediation\": ").append(RewindDiagnoseService.jsonStringOrNull(remediation)).append("\n")
            sb.append("}")
            return sb.toString()
        }
    }

    internal fun dedupKeyFor(
        kind: String,
        projectPath: String,
        taskPath: String?,
        configurationName: String?,
        propertyKey: String?,
        dependency: String?,
        matchedKind: String?
    ): String = when (kind) {
        "dynamic_dependency_version", "snapshot_dependency_version" -> "$kind|$projectPath|$dependency"
        "up_to_date_disabled", "missing_task_outputs" -> "$kind|$taskPath"
        "maven_local_repository" -> "$kind|$projectPath|$configurationName|$propertyKey"
        "unscoped_multi_repo_shadowing" -> "$kind|$projectPath"
        "ignored_classpath_resource_read" -> "$kind|$projectPath|$propertyKey|$matchedKind"
        "broken_provider_task_wiring" -> "$kind|$taskPath|$propertyKey|$matchedKind"
        "unsynchronized_shared_build_service" -> "$kind|$projectPath|$taskPath|$propertyKey|$matchedKind"
        "absolute_path_input_property",
        "missing_path_sensitivity",
        "misdeclared_compile_classpath",
        "misdeclared_classpath_on_data",
        "file_declared_as_value_input",
        "over_normalized_path_sensitivity",
        "untracked_task_property",
        "non_deterministic_input_value",
        "internal_property_read_by_action" -> "$kind|$taskPath|$propertyKey"
        else -> "$kind|$projectPath|$taskPath|$configurationName|$propertyKey|$dependency|$matchedKind"
    }

    /**
     * Re-entrancy-safe delegating [Properties] wrapper that observes non-infrastructure
     * `System.getProperty(...)` lookups without mutating or copying the underlying [Properties].
     */
    internal class TrackingPropertiesWrapper(
        @Volatile private var delegate: Properties,
        @Volatile private var onPropertyRead: ((String) -> Unit)?
    ) : Properties() {

        private val inHook = ThreadLocal<Boolean>()
        val active: Boolean get() = onPropertyRead != null

        fun deactivate() { onPropertyRead = null }

        fun unlink(wrapper: TrackingPropertiesWrapper) {
            val next = delegate
            if (next === wrapper) delegate = wrapper.unwrap()
            else if (next is TrackingPropertiesWrapper) next.unlink(wrapper)
        }

        private fun recordIfRelevant(key: String?) {
            if (!active || key.isNullOrBlank() || inHook.get() == true || isIgnoredSystemPropertyKey(key)) return
            inHook.set(true)
            try {
                if (isNonInfrastructureCaller()) {
                    onPropertyRead?.invoke(key)
                }
            } finally {
                inHook.remove()
            }
        }

        override fun getProperty(key: String): String? {
            recordIfRelevant(key)
            return delegate.getProperty(key)
        }

        override fun getProperty(key: String, defaultValue: String): String {
            recordIfRelevant(key)
            return delegate.getProperty(key, defaultValue)
        }

        override fun get(key: Any?): Any? {
            if (key is String) recordIfRelevant(key)
            return delegate[key]
        }

        override fun getOrDefault(key: Any?, defaultValue: Any?): Any? {
            if (key is String) recordIfRelevant(key)
            return delegate.getOrDefault(key, defaultValue)
        }

        override fun setProperty(key: String, value: String): Any? = delegate.setProperty(key, value)
        override fun put(key: Any, value: Any): Any? = delegate.put(key, value)
        override fun putAll(from: Map<out Any?, Any?>) = delegate.putAll(from)
        override fun remove(key: Any): Any? = delegate.remove(key)
        override fun clear() = delegate.clear()
        override fun forEach(action: BiConsumer<in Any, in Any>) = delegate.forEach(action)
        override fun computeIfAbsent(key: Any, fn: Function<in Any, out Any>): Any? =
            delegate.computeIfAbsent(key, fn)
        override fun computeIfPresent(key: Any, fn: BiFunction<in Any, in Any, out Any?>): Any? =
            delegate.computeIfPresent(key, fn)
        override fun compute(key: Any, fn: BiFunction<in Any, in Any?, out Any?>): Any? =
            delegate.compute(key, fn)
        override fun putIfAbsent(key: Any, value: Any): Any? = delegate.putIfAbsent(key, value)
        override fun replace(key: Any, value: Any): Any? = delegate.replace(key, value)
        override fun replace(key: Any, oldValue: Any, newValue: Any) = delegate.replace(key, oldValue, newValue)
        override fun replaceAll(fn: BiFunction<in Any, in Any, out Any>) = delegate.replaceAll(fn)
        override fun merge(key: Any, value: Any, fn: BiFunction<in Any, in Any, out Any?>): Any? =
            delegate.merge(key, value, fn)
        override fun remove(key: Any, value: Any) = delegate.remove(key, value)
        public override fun clone(): Any = delegate.clone()
        override fun contains(value: Any?): Boolean = delegate.contains(value)
        override fun containsKey(key: Any?): Boolean = delegate.containsKey(key)
        override fun containsValue(value: Any?): Boolean = delegate.containsValue(value)
        override fun elements(): java.util.Enumeration<Any> = delegate.elements()
        override fun keys(): java.util.Enumeration<Any> = delegate.keys()
        override fun propertyNames(): java.util.Enumeration<*> = delegate.propertyNames()
        override fun stringPropertyNames(): MutableSet<String> = delegate.stringPropertyNames()
        override val entries: MutableSet<MutableMap.MutableEntry<Any, Any>> get() = delegate.entries
        override val keys: MutableSet<Any> get() = delegate.keys
        override val values: MutableCollection<Any> get() = delegate.values
        override val size: Int get() = delegate.size
        override fun isEmpty(): Boolean = delegate.isEmpty()
        override fun toString(): String = delegate.toString()
        override fun equals(other: Any?): Boolean = delegate == other
        override fun hashCode(): Int = delegate.hashCode()

        fun unwrap(): Properties = delegate
    }

    internal fun isIgnoredSystemPropertyKey(key: String): Boolean {
        if (key in IGNORED_SYSPROP_EXACT) return true
        return IGNORED_SYSPROP_PREFIXES.any { key.startsWith(it) }
    }

    private fun isNonInfrastructureCaller(): Boolean {
        val walker = runCatching { StackWalker.getInstance() }.getOrNull()
        if (walker != null) {
            return walker.walk { stream ->
                val frames = stream.limit(24)
                var result = false
                val it = frames.iterator()
                while (it.hasNext()) {
                    val clsName = it.next().className
                    if (clsName.startsWith("dev.rewind.diagnose.RewindDiagnoseConfigLeakAnalyzer") ||
                        clsName.startsWith("java.lang.System") ||
                        clsName.startsWith("java.util.Properties") ||
                        clsName.startsWith("java.util.Hashtable") ||
                        clsName.startsWith("org.gradle.internal.classpath.Instrumented")
                    ) {
                        continue
                    }
                    result = INFRASTRUCTURE_CALLER_PREFIXES.none { clsName.startsWith(it) }
                    break
                }
                result
            }
        }
        return false
    }

    @Synchronized
    internal fun installPropertiesWrapper(onPropertyRead: (String) -> Unit): TrackingPropertiesWrapper? =
        runCatching {
            val current = System.getProperties()
            val wrapper = TrackingPropertiesWrapper(current, onPropertyRead)
            System.setProperties(wrapper)
            wrapper
        }.getOrNull()

    @Synchronized
    internal fun uninstallPropertiesWrapper(wrapper: TrackingPropertiesWrapper?) {
        if (wrapper == null) return
        wrapper.deactivate()
        runCatching {
            val current = System.getProperties()
            if (current === wrapper) {
                System.setProperties(wrapper.unwrap())
            } else if (current is TrackingPropertiesWrapper) {
                current.unlink(wrapper)
            }
        }
    }

    private data class DynamicDepKey(
        val projectPath: String,
        val group: String,
        val name: String,
        val version: String
    )

    /**
     * Inspects resolvable configurations in [project] for dynamic or `-SNAPSHOT` external
     * module dependency versions without resolving any configuration.
     */
    fun inspectDynamicDependencies(project: Project): List<ConfigLeakFinding> {
        val projectPath = project.path
        val grouped = LinkedHashMap<DynamicDepKey, LinkedHashSet<String>>()

        for (cfg in project.configurations) {
            val canResolve = runCatching { cfg.isCanBeResolved }.getOrDefault(false)
            if (!canResolve) continue

            val extDeps = runCatching {
                cfg.allDependencies.withType(ExternalModuleDependency::class.java).toList()
            }.getOrDefault(emptyList())

            for (dep in extDeps) {
                val dynamicVersion = findDynamicVersion(dep) ?: continue
                val key = DynamicDepKey(
                    projectPath = projectPath,
                    group = dep.group.orEmpty(),
                    name = dep.name,
                    version = dynamicVersion
                )
                grouped.getOrPut(key) { LinkedHashSet() }.add(cfg.name)
            }
        }

        return grouped.entries
            .sortedWith(
                compareBy<Map.Entry<DynamicDepKey, LinkedHashSet<String>>>(
                    { it.key.projectPath },
                    { it.key.group },
                    { it.key.name },
                    { it.key.version }
                )
            )
            .flatMap { (key, configs) ->
                val coord = if (key.group.isNotEmpty()) {
                    "${key.group}:${key.name}:${key.version}"
                } else {
                    "${key.name}:${key.version}"
                }
                val configSummary = configs.sorted().joinToString(", ")
                val matchedKind = classifyDynamicVersionKind(key.version)
                val dynamicFinding = ConfigLeakFinding(
                    kind = "dynamic_dependency_version",
                    severity = "error",
                    projectPath = key.projectPath,
                    configurationName = configSummary,
                    dependency = coord,
                    matchedKind = matchedKind,
                    detail = "Non-deterministic dependency version '$coord' declared in resolvable configuration(s): $configSummary.",
                    remediation = "Pin '$coord' to an exact immutable release version (or use a Gradle version catalog / dependency locking)."
                )
                if (matchedKind == "snapshot") {
                    listOf(
                        dynamicFinding,
                        ConfigLeakFinding(
                            kind = "snapshot_dependency_version",
                            severity = "error",
                            projectPath = key.projectPath,
                            configurationName = configSummary,
                            dependency = coord,
                            matchedKind = "snapshot",
                            detail = "Configuration '$configSummary' in project '${key.projectPath}' declares mutable SNAPSHOT dependency '$coord', which can silently change across builds.",
                            remediation = "Pin '$coord' to an immutable release version or enable Gradle dependency locking (dependencyLocking { lockAllConfigurations() }) with a pinned release coordinate."
                        )
                    )
                } else {
                    listOf(dynamicFinding)
                }
            }
    }

    internal fun findDynamicVersion(dep: ExternalModuleDependency): String? {
        val candidates = listOfNotNull(
            dep.version,
            runCatching { dep.versionConstraint.requiredVersion }.getOrNull(),
            runCatching { dep.versionConstraint.preferredVersion }.getOrNull(),
            runCatching { dep.versionConstraint.strictVersion }.getOrNull()
        )
        for (raw in candidates) {
            val v = raw.trim()
            if (v.isNotEmpty() && isDynamicVersion(v)) {
                return v
            }
        }
        return null
    }

    internal fun isVersionRange(version: String): Boolean {
        val v = version.trim()
        if (v.length < 4) return false
        val first = v.first()
        val last = v.last()
        return (first == '[' || first == '(' || first == ']') &&
            (last == ']' || last == ')' || last == '[') &&
            v.contains(',')
    }

    internal fun isDynamicVersion(version: String): Boolean {
        val v = version.trim()
        if (v.isEmpty()) return false
        return v == "+" ||
            v.endsWith("+") ||
            v.equals("latest.release", ignoreCase = true) ||
            v.equals("latest.integration", ignoreCase = true) ||
            v.endsWith("-SNAPSHOT", ignoreCase = true) ||
            isVersionRange(v)
    }

    private fun classifyDynamicVersionKind(version: String): String {
        val v = version.trim()
        return when {
            v.endsWith("-SNAPSHOT", ignoreCase = true) -> "snapshot"
            v.equals("latest.release", ignoreCase = true) ||
                v.equals("latest.integration", ignoreCase = true) -> "latest"
            isVersionRange(v) -> "version_range"
            else -> "plus_range"
        }
    }

    /**
     * Flags `mavenLocal()` repositories on [project].
     */
    fun inspectMavenLocalRepositories(project: Project): List<ConfigLeakFinding> {
        val findings = ArrayList<ConfigLeakFinding>()
        for (repo in project.repositories) {
            if (repo.javaClass.name.contains("MavenLocal") || repo.name == "MavenLocal") {
                findings.add(
                    ConfigLeakFinding(
                        kind = "maven_local_repository",
                        severity = "warning",
                        projectPath = project.path,
                        configurationName = repo.name,
                        propertyKey = repo.name,
                        matchedKind = "maven_local",
                        detail = "Project ${project.path} declares mavenLocal() repository '${repo.name}', which leaks machine-local ~/.m2/repository state.",
                        remediation = "Remove mavenLocal() and resolve dependencies from deterministic remote or project-local repositories."
                    )
                )
            }
        }
        findings.addAll(inspectUnscopedMultiRepoShadowing(project))
        return findings
    }

    /**
     * Detects projects declaring multiple remote repositories without `content { ... }`
     * or `exclusiveContent { ... }` scoping, which risks cross-repository shadowing.
     */
    fun inspectUnscopedMultiRepoShadowing(project: Project): List<ConfigLeakFinding> {
        val repos = runCatching { project.repositories.toList() }.getOrDefault(emptyList())
        val remoteRepos = repos.filter(::isRemoteRepository)
        if (remoteRepos.size < 2) return emptyList()
        if (hasExclusiveContentConfigured(project.repositories)) return emptyList()
        if (remoteRepos.any(::hasRepositoryContentScoping)) return emptyList()

        val repoNames = remoteRepos.map { it.name }
        val repoSummary = repoNames.joinToString(", ")
        return listOf(
            ConfigLeakFinding(
                kind = "unscoped_multi_repo_shadowing",
                severity = "warning",
                projectPath = project.path,
                configurationName = repoSummary,
                propertyKey = repoSummary,
                matchedKind = "unscoped_multi_repo",
                detail = "Project '${project.path}' declares ${remoteRepos.size} remote repositories ($repoSummary) with no content { ... } or exclusiveContent { ... } scoping, risking cross-repository dependency shadowing and non-deterministic resolution.",
                remediation = "Scope each repository using Gradle exclusiveContent { forRepository { ... }; filter { includeGroup(\"com.example\") } } or content { includeGroupByRegex(\"...\") } so each coordinate resolves from a single authoritative repository."
            )
        )
    }

    private fun isRemoteRepository(repo: ArtifactRepository): Boolean {
        if (repo.javaClass.name.contains("MavenLocal", ignoreCase = true) || repo.name == "MavenLocal") {
            return false
        }
        return when (repo) {
            is MavenArtifactRepository -> {
                val scheme = runCatching { repo.url?.scheme?.lowercase() }.getOrNull()
                scheme == "http" || scheme == "https"
            }
            is IvyArtifactRepository -> {
                val scheme = runCatching { repo.url?.scheme?.lowercase() }.getOrNull()
                scheme == "http" || scheme == "https"
            }
            else -> false
        }
    }

    private fun readRepoFieldInHierarchy(target: Any, fieldName: String): Any? = reflectSafely {
        val field = findFieldInHierarchy(target.javaClass, fieldName) ?: return@reflectSafely null
        field.isAccessible = true
        field.get(target)
    }.getOrNull()

    private fun invokeRepoNoArgMethod(target: Any, methodName: String): Any? {
        var cls: Class<*>? = target.javaClass
        while (cls != null && cls != Any::class.java) {
            val current = cls
            val method = reflectSafely { current.getDeclaredMethod(methodName) }.getOrNull()
            if (method != null && method.parameterCount == 0) {
                return reflectSafely {
                    method.isAccessible = true
                    method.invoke(target)
                }.getOrNull()
            }
            cls = cls.superclass
        }
        return reflectSafely {
            target.javaClass.methods.firstOrNull { it.name == methodName && it.parameterCount == 0 }?.invoke(target)
        }.getOrNull()
    }

    private fun isNonEmptyCollectionOrMap(value: Any?): Boolean = when (value) {
        is Collection<*> -> value.isNotEmpty()
        is Map<*, *> -> value.isNotEmpty()
        else -> false
    }

    private fun hasExclusiveContentConfigured(repositories: Any): Boolean =
        readRepoFieldInHierarchy(repositories, "exclusiveContentInUse") == true

    private fun hasRepositoryContentScoping(repo: ArtifactRepository): Boolean {
        val descriptor = readRepoFieldInHierarchy(repo, "repositoryContentDescriptor")
            ?: invokeRepoNoArgMethod(repo, "getRepositoryDescriptorCopy")

        if (descriptor != null) {
            val descriptorChecks = listOf(
                "getIncludeSpecs" to "includeSpecs",
                "getExcludeSpecs" to "excludeSpecs",
                "getIncludedConfigurations" to "includedConfigurations",
                "getExcludedConfigurations" to "excludedConfigurations",
                "getRequiredAttributes" to "requiredAttributes"
            )
            for ((getter, field) in descriptorChecks) {
                if (isNonEmptyCollectionOrMap(invokeRepoNoArgMethod(descriptor, getter)) ||
                    isNonEmptyCollectionOrMap(readRepoFieldInHierarchy(descriptor, field))
                ) {
                    return true
                }
            }

            if (readRepoFieldInHierarchy(descriptor, "includeReleases") == false ||
                readRepoFieldInHierarchy(descriptor, "includeSnapshots") == false ||
                readRepoFieldInHierarchy(descriptor, "snapshotsOnly") == true ||
                readRepoFieldInHierarchy(descriptor, "releasesOnly") == true
            ) {
                return true
            }
        }

        val repoChecks = listOf(
            "getIncludedConfigurations" to "includedConfigurations",
            "getExcludedConfigurations" to "excludedConfigurations",
            "getRequiredAttributes" to "requiredAttributes"
        )
        for ((getter, field) in repoChecks) {
            if (isNonEmptyCollectionOrMap(invokeRepoNoArgMethod(repo, getter)) ||
                isNonEmptyCollectionOrMap(readRepoFieldInHierarchy(repo, field))
            ) {
                return true
            }
        }

        return false
    }

    /**
     * Safely reads `project.normalization.runtimeClasspath` ignore patterns without prematurely
     * locking `EvaluatableFilter`.
     */
    @Suppress("UNCHECKED_CAST")
    fun extractRuntimeClasspathIgnorePatterns(project: Project): List<String> = reflectSafely {
        val norm = project.normalization.runtimeClasspath
        val rfField = findFieldInHierarchy(norm.javaClass, "resourceFilter") ?: return@reflectSafely emptyList()
        rfField.isAccessible = true
        val rf = rfField.get(norm) ?: return@reflectSafely emptyList()

        val valueField = findFieldInHierarchy(rf.javaClass, "value")
        val evaluated = valueField?.apply { isAccessible = true }?.get(rf)
        if (evaluated != null) {
            val ignoresField = findFieldInHierarchy(evaluated.javaClass, "ignores")
            val ignores = ignoresField?.apply { isAccessible = true }?.get(evaluated) as? Set<*>
            if (ignores != null) {
                return@reflectSafely ignores.mapNotNull { it as? String }.sorted()
            }
            val getStateMethod = rf.javaClass.declaredMethods.firstOrNull { it.name == "getState" && it.parameterCount == 0 }
            if (getStateMethod != null) {
                getStateMethod.isAccessible = true
                val state = getStateMethod.invoke(rf) as? Set<*>
                if (state != null) {
                    return@reflectSafely state.mapNotNull { it as? String }.sorted()
                }
            }
            return@reflectSafely emptyList()
        }

        val builderField = findFieldInHierarchy(rf.javaClass, "builder")
        val builder = builderField?.apply { isAccessible = true }?.get(rf)
        if (builder != null) {
            val buildMethod = builder.javaClass.methods.firstOrNull { it.name == "build" && it.parameterCount == 0 }
            val built = buildMethod?.invoke(builder) as? Collection<*>
            if (built != null) {
                return@reflectSafely built.mapNotNull { it as? String }.sorted()
            }
        }
        emptyList()
    }.getOrDefault(emptyList())

    /**
     * Flags `runtimeClasspath` normalization ignore patterns that hide `META-INF/services`.
     */
    fun inspectRuntimeClasspathNormalization(project: Project): List<ConfigLeakFinding> {
        val patterns = extractRuntimeClasspathIgnorePatterns(project)
        if (patterns.isEmpty()) return emptyList()
        val findings = ArrayList<ConfigLeakFinding>()
        for (pattern in patterns) {
            if (patternMatchesMetaInfServices(pattern)) {
                findings.add(
                    ConfigLeakFinding(
                        kind = "ignored_classpath_resource_read",
                        severity = "error",
                        projectPath = project.path,
                        propertyKey = pattern,
                        matchedKind = "meta_inf_services",
                        detail = "Project ${project.path} ignores classpath resource pattern '$pattern' which hides META-INF/services provider files from cache keys.",
                        remediation = "Narrow runtimeClasspath.ignore(...) so META-INF/services/** remains part of task input fingerprints."
                    )
                )
            }
        }
        return findings
    }

    internal fun patternMatchesMetaInfServices(pattern: String): Boolean {
        val norm = pattern.replace('\\', '/').trimStart('/')
        if (norm.contains("META-INF/services", ignoreCase = true)) return true
        return globMatchesResource(norm, "META-INF/services/com.example.Service") ||
            globMatchesResource(norm, "META-INF/services/Service")
    }

    internal fun globMatchesResource(pattern: String, candidatePath: String): Boolean {
        val normPattern = pattern.replace('\\', '/').trimStart('/')
        val normCandidate = candidatePath.replace('\\', '/').trimStart('/')
        if (normPattern.isEmpty() || normCandidate.isEmpty()) return false
        val regex = antGlobToRegex(normPattern)
        if (regex.matches(normCandidate)) return true
        // Also match relative suffix after build/resources/<sourceSet>/ or jar root
        val idxResources = normCandidate.indexOf("/build/resources/")
        if (idxResources >= 0) {
            val after = normCandidate.substring(idxResources + "/build/resources/".length)
            val slash = after.indexOf('/')
            if (slash >= 0) {
                val resRel = after.substring(slash + 1)
                if (regex.matches(resRel)) return true
            }
        }
        val fileName = normCandidate.substringAfterLast('/')
        if (!normPattern.contains('/') && regex.matches(fileName)) return true
        return false
    }

    private fun antGlobToRegex(glob: String): Regex {
        val sb = StringBuilder("^")
        var i = 0
        while (i < glob.length) {
            when {
                i + 2 < glob.length && glob[i] == '*' && glob[i + 1] == '*' && glob[i + 2] == '/' -> {
                    sb.append("(?:.*/)?")
                    i += 3
                }
                i + 1 < glob.length && glob[i] == '*' && glob[i + 1] == '*' -> {
                    sb.append(".*")
                    i += 2
                }
                glob[i] == '*' -> {
                    sb.append("[^/]*")
                    i++
                }
                glob[i] == '?' -> {
                    sb.append("[^/]")
                    i++
                }
                else -> {
                    sb.append(Regex.escape(glob[i].toString()))
                    i++
                }
            }
        }
        sb.append("$")
        return Regex(sb.toString())
    }

    /**
     * Inspects `task.inputs.properties` for host-specific absolute path leaks.
     */
    fun inspectTaskInputProperties(task: Task, rootDir: File): List<ConfigLeakFinding> {
        if (task.name.startsWith("rewind")) return emptyList()
        val inputProps = RewindCacheExplainAnalyzer.snapshotInputProperties(task)
        if (inputProps.isEmpty()) return emptyList()

        val leaks = RewindCacheExplainAnalyzer.detectAbsolutePathLeaks(
            task = task,
            inputProperties = inputProps,
            projectDir = task.project.projectDir,
            rootDir = rootDir
        )
        if (leaks.isEmpty()) return emptyList()

        val projectPath = task.project.path
        val isStandardJavaTask = task.name in STANDARD_JAVA_TASK_NAMES
        return leaks.mapNotNull { leak ->
            if (RewindCacheExplainAnalyzer.isRewindInternalPropertyKey(leak.propertyKey) ||
                RewindCacheExplainAnalyzer.isRewindInternalMapEntry(leak.propertyKey, leak.value) ||
                RewindCacheExplainAnalyzer.isJavaToolchainProperty(leak.propertyKey) ||
                (isStandardJavaTask && isStandardJavaInternalProperty(leak.propertyKey))
            ) {
                return@mapNotNull null
            }
            ConfigLeakFinding(
                kind = "absolute_path_input_property",
                severity = "error",
                projectPath = projectPath,
                taskPath = task.path,
                propertyKey = leak.propertyKey,
                matchedKind = leak.matchedKind,
                detail = "Task ${task.path} input property '${leak.propertyKey}' embeds host-specific ${leak.matchedKind} path: ${leak.value}",
                remediation = "Replace absolute path input '${leak.propertyKey}' with a relative path, @InputFile/@InputDirectory with PathSensitivity.RELATIVE, or a normalized value."
            )
        }
    }

    internal fun isStandardJavaInternalProperty(propertyKey: String): Boolean =
        propertyKey in STANDARD_JAVA_INTERNAL_PROPERTY_EXACT ||
            STANDARD_JAVA_INTERNAL_PROPERTY_PREFIXES.any { propertyKey.startsWith(it) } ||
            propertyKey.startsWith("options.sourcepath") ||
            propertyKey.startsWith("options.generatedSourceOutputDirectory") ||
            propertyKey.startsWith("rootSpec$") ||
            propertyKey.startsWith("mainSpec$")

    /**
     * Inspects [task] file input normalizers, input values, and custom task properties for:
     * - `missing_path_sensitivity`
     * - `misdeclared_compile_classpath`
     * - `misdeclared_classpath_on_data`
     * - `file_declared_as_value_input`
     * - `over_normalized_path_sensitivity`
     * - `non_deterministic_input_value`
     */
    fun inspectTaskInputNormalizersAndValues(task: Task, rootDir: File): List<ConfigLeakFinding> {
        if (task.name.startsWith("rewind")) return emptyList()
        val findings = ArrayList<ConfigLeakFinding>()
        val unwrappedClass = unwrapDecoratedClass(task.javaClass)
        val isGradleBuiltinTask = unwrappedClass.name.startsWith("org.gradle.")
        val isCacheable = isCacheableTask(task, unwrappedClass)
        val isStandardJavaTask = task.name in STANDARD_JAVA_TASK_NAMES
        val projectPath = task.project.path
        val projectDir = task.project.projectDir
        val processResourcesOutDirs = collectProcessResourcesOutputDirs(task.project)

        val visitedFileProps = LinkedHashSet<String>()
        val visitedValueProps = LinkedHashSet<String>()

        val visitor = object : PropertyVisitor {
            override fun visitInputFileProperty(
                propertyName: String,
                optional: Boolean,
                behavior: InputBehavior,
                directorySensitivity: DirectorySensitivity,
                lineEndingSensitivity: LineEndingSensitivity,
                fileNormalizer: FileNormalizer?,
                value: PropertyValue,
                filePropertyType: InputFilePropertyType
            ) {
                if (!visitedFileProps.add(propertyName)) return
                val normalizer = (fileNormalizer as? InputNormalizer) ?: InputNormalizer.ABSOLUTE_PATH
                val resolvedEntries by lazy { resolvePropertyValueFiles(value) }

                // 1. missing_path_sensitivity
                if (isCacheable && normalizer == InputNormalizer.ABSOLUTE_PATH) {
                    if (!(isGradleBuiltinTask && isKnownGradleInternalFileProperty(task, propertyName)) &&
                        !RewindCacheExplainAnalyzer.isRewindInternalPropertyKey(propertyName) &&
                        !RewindCacheExplainAnalyzer.isJavaToolchainProperty(propertyName)
                    ) {
                        findings.add(
                            ConfigLeakFinding(
                                kind = "missing_path_sensitivity",
                                severity = "error",
                                projectPath = projectPath,
                                taskPath = task.path,
                                propertyKey = propertyName,
                                matchedKind = filePropertyType.name.lowercase(),
                                detail = "Cacheable task ${task.path} input '${propertyName}' uses default PathSensitivity.ABSOLUTE.",
                                remediation = "Annotate '${propertyName}' with @PathSensitive(PathSensitivity.RELATIVE) or call withPathSensitivity(PathSensitivity.RELATIVE)."
                            )
                        )
                    }
                }

                // 2. misdeclared_compile_classpath
                if (normalizer == InputNormalizer.COMPILE_CLASSPATH) {
                    if (isCodeExecutingTask(task, unwrappedClass)) {
                        findings.add(
                            ConfigLeakFinding(
                                kind = "misdeclared_compile_classpath",
                                severity = "error",
                                projectPath = projectPath,
                                taskPath = task.path,
                                propertyKey = propertyName,
                                matchedKind = "code_executing_task",
                                detail = "Code-executing task ${task.path} uses @CompileClasspath on '${propertyName}', ignoring method bodies and runtime resources.",
                                remediation = "Replace @CompileClasspath / CompileClasspathNormalizer on '${propertyName}' with @Classpath / ClasspathNormalizer."
                            )
                        )
                    } else {
                        val badDataFile = findNonProcessResourcesDataFile(
                            entries = resolvedEntries,
                            extensions = COMPILE_DATA_EXTENSIONS,
                            processResourcesOutDirs = processResourcesOutDirs
                        )
                        if (badDataFile != null) {
                            findings.add(
                                ConfigLeakFinding(
                                    kind = "misdeclared_compile_classpath",
                                    severity = "error",
                                    projectPath = projectPath,
                                    taskPath = task.path,
                                    propertyKey = propertyName,
                                    matchedKind = "non_class_data_file",
                                    detail = "@CompileClasspath input '${propertyName}' on ${task.path} contains non-JVM data file '${badDataFile.name}' outside process*Resources outputs.",
                                    remediation = "Move data/config files out of @CompileClasspath into @InputFiles with PathSensitivity.RELATIVE or @Classpath."
                                )
                            )
                        }
                    }
                }

                // 3. misdeclared_classpath_on_data
                if (normalizer == InputNormalizer.RUNTIME_CLASSPATH) {
                    val badDataFile = findDataFileOutsideSourceSetBuildDirs(resolvedEntries, RUNTIME_DATA_EXTENSIONS)
                    if (badDataFile != null) {
                        findings.add(
                            ConfigLeakFinding(
                                kind = "misdeclared_classpath_on_data",
                                severity = "error",
                                projectPath = projectPath,
                                taskPath = task.path,
                                propertyKey = propertyName,
                                matchedKind = badDataFile.extension.lowercase(),
                                detail = "@Classpath input '${propertyName}' on ${task.path} contains raw data/archive file '${badDataFile.name}' outside build/classes or build/resources.",
                                remediation = "Replace @Classpath on '${propertyName}' with @InputFile/@InputFiles and @PathSensitive(PathSensitivity.RELATIVE)."
                            )
                        )
                    }
                }

                // 4. over_normalized_path_sensitivity
                if (normalizer == InputNormalizer.IGNORE_PATH) {
                    val isMultiOrDir = filePropertyType == InputFilePropertyType.DIRECTORY ||
                        (filePropertyType == InputFilePropertyType.FILES && isMultiFileOrDir(resolvedEntries))
                    if (isMultiOrDir) {
                        findings.add(
                            ConfigLeakFinding(
                                kind = "over_normalized_path_sensitivity",
                                severity = "error",
                                projectPath = projectPath,
                                taskPath = task.path,
                                propertyKey = propertyName,
                                matchedKind = "ignore_path",
                                detail = "Task ${task.path} uses PathSensitivity.NONE on ${filePropertyType.name.lowercase()} input '${propertyName}', risking cache collisions across paths.",
                                remediation = "Use PathSensitivity.RELATIVE on directory or multi-file input '${propertyName}'."
                            )
                        )
                    }
                } else if (normalizer == InputNormalizer.NAME_ONLY && filePropertyType == InputFilePropertyType.DIRECTORY) {
                    val dirIssue = inspectNameOnlyDirectory(resolvedEntries)
                    if (dirIssue != null) {
                        findings.add(
                            ConfigLeakFinding(
                                kind = "over_normalized_path_sensitivity",
                                severity = "error",
                                projectPath = projectPath,
                                taskPath = task.path,
                                propertyKey = propertyName,
                                matchedKind = dirIssue,
                                detail = "Task ${task.path} uses PathSensitivity.NAME_ONLY on nested/colliding directory input '${propertyName}' ($dirIssue).",
                                remediation = "Use PathSensitivity.RELATIVE on nested directory input '${propertyName}' so relative paths are preserved."
                            )
                        )
                    }
                }
            }

            override fun visitInputProperty(
                propertyName: String,
                value: PropertyValue,
                optional: Boolean
            ) {
                if (!visitedValueProps.add(propertyName)) return
                if (RewindCacheExplainAnalyzer.isRewindInternalPropertyKey(propertyName) ||
                    RewindCacheExplainAnalyzer.isJavaToolchainProperty(propertyName) ||
                    (isStandardJavaTask && isStandardJavaInternalProperty(propertyName))
                ) {
                    return
                }
                val rawValue = runCatching { value.call() }.getOrNull() ?: return
                if (RewindCacheExplainAnalyzer.isRewindInternalMapEntry(propertyName, rawValue)) return
                inspectSingleValueInput(
                    task = task,
                    propertyKey = propertyName,
                    rawValue = rawValue,
                    projectDir = projectDir,
                    rootDir = rootDir,
                    out = findings
                )
            }
        }

        visitTaskProperties(task, unwrappedClass, visitor)

        // Also inspect task.inputs.properties for any registered value properties not visited above
        val rawInputProps = runCatching { task.inputs.properties }.getOrNull().orEmpty()
        for ((key, rawVal) in rawInputProps) {
            if (!visitedValueProps.add(key)) continue
            if (RewindCacheExplainAnalyzer.isRewindInternalPropertyKey(key) ||
                RewindCacheExplainAnalyzer.isJavaToolchainProperty(key) ||
                (isStandardJavaTask && isStandardJavaInternalProperty(key))
            ) {
                continue
            }
            if (rawVal == null) continue
            if (RewindCacheExplainAnalyzer.isRewindInternalMapEntry(key, rawVal)) continue
            inspectSingleValueInput(
                task = task,
                propertyKey = key,
                rawValue = rawVal,
                projectDir = projectDir,
                rootDir = rootDir,
                out = findings
            )
        }

        return findings
    }

    private fun inspectSingleValueInput(
        task: Task,
        propertyKey: String,
        rawValue: Any?,
        projectDir: File,
        rootDir: File,
        out: MutableList<ConfigLeakFinding>
    ) {
        val unwrapped = RewindCacheExplainAnalyzer.unwrapProvider(rawValue) ?: return
        val fileValueReason = detectFileDeclaredAsValue(unwrapped, projectDir, rootDir)
        if (fileValueReason != null) {
            out.add(
                ConfigLeakFinding(
                    kind = "file_declared_as_value_input",
                    severity = "error",
                    projectPath = task.project.path,
                    taskPath = task.path,
                    propertyKey = propertyKey,
                    matchedKind = fileValueReason,
                    detail = "Task ${task.path} declares file/path value '$propertyKey' ($fileValueReason) via @Input instead of @InputFile/@InputDirectory.",
                    remediation = "Replace @Input / inputs.property('$propertyKey', ...) with @InputFile/@InputDirectory and PathSensitivity.RELATIVE."
                )
            )
        }

        val isGradleCopyInternalProp = task is AbstractCopyTask &&
            (propertyKey.startsWith("rootSpec$") || propertyKey.startsWith("mainSpec$"))
        val nonDetReason = if (isGradleCopyInternalProp) null else detectNonDeterministicInputValue(unwrapped)
        if (nonDetReason != null) {
            out.add(
                ConfigLeakFinding(
                    kind = "non_deterministic_input_value",
                    severity = "error",
                    projectPath = task.project.path,
                    taskPath = task.path,
                    propertyKey = propertyKey,
                    matchedKind = nonDetReason,
                    detail = "Task ${task.path} input property '$propertyKey' holds a non-deterministic value ($nonDetReason).",
                    remediation = "Replace '$propertyKey' with a deterministic Serializable/String/primitive value without lambdas, identity toString(), or transient fields."
                )
            )
        }
    }

    private fun detectFileDeclaredAsValue(
        value: Any,
        projectDir: File,
        rootDir: File,
        depth: Int = 0
    ): String? {
        if (depth > 4) return null
        val unwrapped = RewindCacheExplainAnalyzer.unwrapProvider(value) ?: return null
        when (unwrapped) {
            is File -> return "File"
            is Path -> return "Path"
            is RegularFile -> return "RegularFile"
            is Directory -> return "Directory"
            is String -> {
                if (RewindCacheExplainAnalyzer.isRewindInternalInjectedArg(unwrapped)) {
                    return null
                }
                val trimmed = unwrapped.trim()
                if (trimmed.isEmpty() || trimmed.length > 512 || trimmed.contains('\n') || trimmed.contains('\r')) {
                    return null
                }
                val hasSep = trimmed.contains('/') || trimmed.contains('\\')
                val candidates = if (File(trimmed).isAbsolute) {
                    listOf(File(trimmed))
                } else {
                    listOf(File(projectDir, trimmed), File(rootDir, trimmed))
                }
                for (cand in candidates) {
                    if (cand.isFile) return "existing_file_path"
                    if (hasSep && cand.isDirectory) return "existing_dir_path"
                }
                return null
            }
            is Iterable<*> -> {
                for (item in unwrapped) {
                    if (item is String && RewindCacheExplainAnalyzer.isRewindInternalInjectedArg(item)) continue
                    if (item != null) {
                        val hit = detectFileDeclaredAsValue(item, projectDir, rootDir, depth + 1)
                        if (hit != null) return hit
                    }
                }
            }
            is Map<*, *> -> {
                for ((k, v) in unwrapped) {
                    if (RewindCacheExplainAnalyzer.isRewindInternalMapEntry(k, v)) continue
                    if (v != null) {
                        val hit = detectFileDeclaredAsValue(v, projectDir, rootDir, depth + 1)
                        if (hit != null) return hit
                    }
                }
            }
            is Array<*> -> {
                for (item in unwrapped) {
                    if (item is String && RewindCacheExplainAnalyzer.isRewindInternalInjectedArg(item)) continue
                    if (item != null) {
                        val hit = detectFileDeclaredAsValue(item, projectDir, rootDir, depth + 1)
                        if (hit != null) return hit
                    }
                }
            }
        }
        return null
    }

    private fun detectNonDeterministicInputValue(value: Any, depth: Int = 0): String? {
        if (depth > 4) return null
        val unwrapped = RewindCacheExplainAnalyzer.unwrapProvider(value) ?: return null
        val cls = unwrapped.javaClass

        if (cls.name.contains("\$\$Lambda")) {
            return "lambda"
        }

        when (unwrapped) {
            is Iterable<*> -> {
                for (item in unwrapped) {
                    if (item != null) {
                        val hit = detectNonDeterministicInputValue(item, depth + 1)
                        if (hit != null) return hit
                    }
                }
                return null
            }
            is Map<*, *> -> {
                for ((k, v) in unwrapped) {
                    if (RewindCacheExplainAnalyzer.isRewindInternalMapEntry(k, v)) continue
                    if (v != null) {
                        val hit = detectNonDeterministicInputValue(v, depth + 1)
                        if (hit != null) return hit
                    }
                }
                return null
            }
            is Array<*> -> {
                for (item in unwrapped) {
                    if (item != null) {
                        val hit = detectNonDeterministicInputValue(item, depth + 1)
                        if (hit != null) return hit
                    }
                }
                return null
            }
        }

        if (isStandardJdkKotlinOrGradleType(cls)) return null
        if (unwrapped is FileSystemLocation) return null

        val hasObjectToString = runCatching {
            val m = cls.getMethod("toString")
            m.declaringClass == Any::class.java || m.declaringClass == java.lang.Object::class.java
        }.getOrDefault(false)
        if (hasObjectToString) {
            return "identity_toString"
        }

        val toStr = runCatching { unwrapped.toString() }.getOrNull()
        if (toStr != null && IDENTITY_HASH_FULL_REGEX.matches(toStr) && toStr.startsWith("${cls.name}@")) {
            return "identity_toString"
        }

        if (unwrapped is Serializable) {
            var cur: Class<*>? = cls
            while (cur != null && cur != Any::class.java && !isStandardJdkKotlinOrGradleType(cur)) {
                for (field in cur.declaredFields) {
                    if (Modifier.isStatic(field.modifiers)) continue
                    if (field.isSynthetic || field.name.startsWith("$") || field.name == "metaClass") continue
                    if (Modifier.isTransient(field.modifiers)) {
                        return "transient_field:${field.name}"
                    }
                }
                cur = cur.superclass
            }
        }
        return null
    }

    private fun isStandardJdkKotlinOrGradleType(cls: Class<*>): Boolean {
        if (cls.isPrimitive || cls.isArray || cls.isEnum) return true
        val n = cls.name
        return n.startsWith("java.") ||
            n.startsWith("javax.") ||
            n.startsWith("sun.") ||
            n.startsWith("jdk.") ||
            n.startsWith("kotlin.") ||
            n.startsWith("kotlinx.") ||
            n.startsWith("org.gradle.") ||
            n.startsWith("groovy.") ||
            n.startsWith("org.codehaus.groovy.")
    }

    /**
     * Inspects custom non-`org.gradle.*` [Task] subclasses for:
     * - `untracked_task_property`
     * - `internal_property_read_by_action`
     */
    fun inspectCustomTaskClassProperties(task: Task, rootDir: File): List<ConfigLeakFinding> {
        if (task.name.startsWith("rewind")) return emptyList()
        val unwrappedClass = unwrapDecoratedClass(task.javaClass)
        if (unwrappedClass.name.startsWith("org.gradle.")) return emptyList()

        val findings = ArrayList<ConfigLeakFinding>()
        val projectPath = task.project.path
        val checkedProps = LinkedHashSet<String>()

        val canonicalRoot = RewindDiagnoseOverlapAnalyzer.normalizePath(rootDir)
        val inputPaths by lazy {
            runCatching { task.inputs.files.files.map { RewindDiagnoseOverlapAnalyzer.normalizePath(it) } }
                .getOrDefault(emptyList())
        }
        val outputPaths by lazy {
            runCatching { task.outputs.files.files.map { RewindDiagnoseOverlapAnalyzer.normalizePath(it) } }
                .getOrDefault(emptyList())
        }
        val tempDirNorm by lazy {
            runCatching { RewindDiagnoseOverlapAnalyzer.normalizePath(task.temporaryDir) }.getOrNull()
        }
        val projectBuildTmpNorm by lazy {
            runCatching {
                RewindDiagnoseOverlapAnalyzer.normalizePath(
                    task.project.layout.buildDirectory.dir("tmp").get().asFile
                )
            }.getOrNull()
        }
        val rootBuildTmpNorm = RewindDiagnoseOverlapAnalyzer.normalizePath(File(rootDir, "build/tmp"))

        var cur: Class<*>? = unwrappedClass
        while (cur != null && cur != Any::class.java && !cur.name.startsWith("org.gradle.")) {
            for (method in cur.declaredMethods) {
                if (!isInspectableGetter(method)) continue
                val propName = getterPropertyName(method.name)
                if (!checkedProps.add(propName)) continue
                if (overridesGradleOrJavaMethod(unwrappedClass, method.name)) continue

                val annotations = collectPropertyAnnotationNames(unwrappedClass, cur, method, propName)
                if (annotations.isEmpty()) {
                    findings.add(
                        ConfigLeakFinding(
                            kind = "untracked_task_property",
                            severity = "warning",
                            projectPath = projectPath,
                            taskPath = task.path,
                            propertyKey = propName,
                            matchedKind = "missing_annotation",
                            detail = "Custom task ${task.path} (${unwrappedClass.simpleName}) getter '${method.name}()' has no Gradle input/output/internal annotation.",
                            remediation = "Annotate '$propName' with @Input, @InputFile, @OutputFile, @Nested, @Internal, or @Inject."
                        )
                    )
                } else if ("org.gradle.api.tasks.Internal" in annotations) {
                    inspectInternalFileReference(
                        task = task,
                        propName = propName,
                        getter = method,
                        declaringClass = cur,
                        canonicalRoot = canonicalRoot,
                        inputPaths = inputPaths,
                        outputPaths = outputPaths,
                        tempDirNorm = tempDirNorm,
                        projectBuildTmpNorm = projectBuildTmpNorm,
                        rootBuildTmpNorm = rootBuildTmpNorm,
                        out = findings
                    )
                }
            }

            // Also inspect @Internal fields without getters
            for (field in cur.declaredFields) {
                if (Modifier.isStatic(field.modifiers) || field.isSynthetic) continue
                if (field.name.startsWith("$") || field.name == "metaClass") continue
                val hasInternal = field.annotations.any { it.annotationClass.qualifiedName == "org.gradle.api.tasks.Internal" }
                if (!hasInternal) continue
                if (!checkedProps.add(field.name)) continue
                inspectInternalFieldReference(
                    task = task,
                    field = field,
                    canonicalRoot = canonicalRoot,
                    inputPaths = inputPaths,
                    outputPaths = outputPaths,
                    tempDirNorm = tempDirNorm,
                    projectBuildTmpNorm = projectBuildTmpNorm,
                    rootBuildTmpNorm = rootBuildTmpNorm,
                    out = findings
                )
            }
            cur = cur.superclass
        }

        return findings
    }

    private fun inspectInternalFileReference(
        task: Task,
        propName: String,
        getter: Method,
        declaringClass: Class<*>,
        canonicalRoot: Path,
        inputPaths: List<Path>,
        outputPaths: List<Path>,
        tempDirNorm: Path?,
        projectBuildTmpNorm: Path?,
        rootBuildTmpNorm: Path,
        out: MutableList<ConfigLeakFinding>
    ) {
        val rawValue = reflectSafely {
            getter.isAccessible = true
            getter.invoke(task)
        }.getOrNull() ?: run {
            val field = findFieldInHierarchy(declaringClass, propName) ?: return
            reflectSafely {
                field.isAccessible = true
                field.get(task)
            }.getOrNull()
        } ?: return

        checkInternalFilesValue(
            task = task,
            propName = propName,
            rawValue = rawValue,
            canonicalRoot = canonicalRoot,
            inputPaths = inputPaths,
            outputPaths = outputPaths,
            tempDirNorm = tempDirNorm,
            projectBuildTmpNorm = projectBuildTmpNorm,
            rootBuildTmpNorm = rootBuildTmpNorm,
            out = out
        )
    }

    private fun inspectInternalFieldReference(
        task: Task,
        field: Field,
        canonicalRoot: Path,
        inputPaths: List<Path>,
        outputPaths: List<Path>,
        tempDirNorm: Path?,
        projectBuildTmpNorm: Path?,
        rootBuildTmpNorm: Path,
        out: MutableList<ConfigLeakFinding>
    ) {
        val rawValue = reflectSafely {
            field.isAccessible = true
            field.get(task)
        }.getOrNull() ?: return

        checkInternalFilesValue(
            task = task,
            propName = field.name,
            rawValue = rawValue,
            canonicalRoot = canonicalRoot,
            inputPaths = inputPaths,
            outputPaths = outputPaths,
            tempDirNorm = tempDirNorm,
            projectBuildTmpNorm = projectBuildTmpNorm,
            rootBuildTmpNorm = rootBuildTmpNorm,
            out = out
        )
    }

    private fun checkInternalFilesValue(
        task: Task,
        propName: String,
        rawValue: Any,
        canonicalRoot: Path,
        inputPaths: List<Path>,
        outputPaths: List<Path>,
        tempDirNorm: Path?,
        projectBuildTmpNorm: Path?,
        rootBuildTmpNorm: Path,
        out: MutableList<ConfigLeakFinding>
    ) {
        val files = extractFilesFromFileLikeValue(rawValue)
        if (files.isEmpty()) return

        for (file in files) {
            if (!file.exists()) continue
            val norm = RewindDiagnoseOverlapAnalyzer.normalizePath(file)
            if (!norm.startsWith(canonicalRoot)) continue
            if (inputPaths.any { RewindDiagnoseOverlapAnalyzer.pathsOverlap(it, norm) }) continue
            if (outputPaths.any { RewindDiagnoseOverlapAnalyzer.pathsOverlap(it, norm) }) continue
            if (tempDirNorm != null && norm.startsWith(tempDirNorm)) continue
            if (projectBuildTmpNorm != null && norm.startsWith(projectBuildTmpNorm)) continue
            if (norm.startsWith(rootBuildTmpNorm)) continue

            val displayPath = RewindDiagnoseOverlapAnalyzer.toDisplayPath(norm, canonicalRoot)
            out.add(
                ConfigLeakFinding(
                    kind = "internal_property_read_by_action",
                    severity = "error",
                    projectPath = task.project.path,
                    taskPath = task.path,
                    propertyKey = propName,
                    matchedKind = if (file.isDirectory) "directory" else "file",
                    detail = "Custom task ${task.path} marks file/directory property '$propName' ($displayPath) as @Internal instead of declaring it as an input/output.",
                    remediation = "Replace @Internal on '$propName' with @InputFile/@InputDirectory (with @PathSensitive) or @OutputFile/@OutputDirectory."
                )
            )
            return
        }
    }

    private fun extractFilesFromFileLikeValue(rawValue: Any?, depth: Int = 0): List<File> {
        if (rawValue == null || depth > 4) return emptyList()
        val unwrapped = RewindCacheExplainAnalyzer.unwrapProvider(rawValue) ?: return emptyList()
        return when (unwrapped) {
            is File -> listOf(unwrapped)
            is Path -> listOf(unwrapped.toFile())
            is FileSystemLocation -> listOf(unwrapped.asFile)
            is FileCollection -> runCatching { unwrapped.files.toList() }.getOrDefault(emptyList())
            is Iterable<*> -> unwrapped.flatMap { extractFilesFromFileLikeValue(it, depth + 1) }
            else -> emptyList()
        }
    }

    /**
     * Scans all registered tasks across [projects] (realized lazily inside `runCatching`)
     * for consumer tasks whose `build/` input overlaps a producer task's output without
     * `buildDependencies` or transitive hard `taskDependencies`.
     */
    fun inspectBrokenProviderTaskWiring(projects: List<Project>, rootDir: File): List<ConfigLeakFinding> {
        val tasks = ArrayList<Task>()
        val seenPaths = HashSet<String>()
        for (proj in projects) {
            val taskNames = runCatching { proj.tasks.names.toList() }.getOrDefault(emptyList())
            for (name in taskNames) {
                if (name.startsWith("rewind")) continue
                val task = runCatching { proj.tasks.named(name).get() }.getOrNull() ?: continue
                if (task is Delete || task is Wrapper || task is AbstractReportTask) continue
                if (seenPaths.add(task.path)) {
                    tasks.add(task)
                }
            }
        }
        if (tasks.isEmpty()) return emptyList()

        val canonicalRoot = RewindDiagnoseOverlapAnalyzer.normalizePath(rootDir)
        val buildDirs = LinkedHashSet<Path>()
        buildDirs.add(RewindDiagnoseOverlapAnalyzer.normalizePath(File(rootDir, "build")))
        for (proj in projects) {
            runCatching {
                RewindDiagnoseOverlapAnalyzer.normalizePath(proj.layout.buildDirectory.get().asFile)
            }.getOrNull()?.let { buildDirs.add(it) }
        }

        val taskByPath = tasks.associateBy { it.path }
        val hardDeps = HashMap<String, Set<String>>(tasks.size * 2)
        val producerOutputs = HashMap<String, List<Path>>(tasks.size * 2)
        val consumerBuildInputs = HashMap<String, List<Path>>(tasks.size * 2)

        for (task in tasks) {
            val deps = LinkedHashSet<String>()
            runCatching { task.taskDependencies.getDependencies(task) }.getOrNull()
                ?.forEach { deps.add(it.path) }
            runCatching { task.inputs.files.buildDependencies.getDependencies(task) }.getOrNull()
                ?.forEach { deps.add(it.path) }
            if (task is org.gradle.api.tasks.compile.AbstractCompile) {
                runCatching { task.classpath.buildDependencies.getDependencies(task) }.getOrNull()
                    ?.forEach { deps.add(it.path) }
            }
            if (task is Test) {
                runCatching { task.classpath.buildDependencies.getDependencies(task) }.getOrNull()
                    ?.forEach { deps.add(it.path) }
            }
            hardDeps[task.path] = deps

            val outs = runCatching {
                task.outputs.files.files
                    .map { RewindDiagnoseOverlapAnalyzer.normalizePath(it) }
                    .filter { p -> p !in buildDirs }
                    .distinct()
            }.getOrDefault(emptyList())
            if (outs.isNotEmpty()) {
                producerOutputs[task.path] = outs
            }

            val ins = collectTaskBuildInputPaths(task, buildDirs)
            if (ins.isNotEmpty()) {
                consumerBuildInputs[task.path] = ins
            }
        }

        val findings = ArrayList<ConfigLeakFinding>()
        for ((consumerPath, consumerIns) in consumerBuildInputs) {
            val consumerTask = taskByPath[consumerPath] ?: continue
            val reachable = collectTransitiveHardDeps(consumerPath, hardDeps)
            for ((producerPath, producerOuts) in producerOutputs) {
                if (producerPath == consumerPath) continue
                if (producerPath in reachable) continue

                val matchingPath = findFirstOverlappingPath(consumerIns, producerOuts) ?: continue
                val displayPath = RewindDiagnoseOverlapAnalyzer.toDisplayPath(matchingPath, canonicalRoot)
                findings.add(
                    ConfigLeakFinding(
                        kind = "broken_provider_task_wiring",
                        severity = "error",
                        projectPath = consumerTask.project.path,
                        taskPath = consumerPath,
                        propertyKey = displayPath,
                        matchedKind = producerPath,
                        detail = "Task $consumerPath consumes build path '$displayPath' produced by $producerPath without provider buildDependencies or transitive dependsOn wiring.",
                        remediation = "Wire $consumerPath directly to $producerPath's output Provider (e.g., producer.flatMap { ... }) instead of raw paths."
                    )
                )
            }
        }
        return findings
    }

    private fun collectTaskBuildInputPaths(task: Task, buildDirs: Set<Path>): List<Path> {
        val raw = LinkedHashSet<Path>()
        runCatching {
            for (f in task.inputs.files.files) {
                raw.add(RewindDiagnoseOverlapAnalyzer.normalizePath(f))
            }
        }
        val unwrappedClass = unwrapDecoratedClass(task.javaClass)
        visitTaskProperties(task, unwrappedClass, object : PropertyVisitor {
            override fun visitInputFileProperty(
                propertyName: String,
                optional: Boolean,
                behavior: InputBehavior,
                directorySensitivity: DirectorySensitivity,
                lineEndingSensitivity: LineEndingSensitivity,
                fileNormalizer: FileNormalizer?,
                value: PropertyValue,
                filePropertyType: InputFilePropertyType
            ) {
                if (filePropertyType == InputFilePropertyType.FILE || filePropertyType == InputFilePropertyType.DIRECTORY) {
                    val v = runCatching { value.call() }.getOrNull()
                    for (f in extractFilesFromFileLikeValue(v)) {
                        raw.add(RewindDiagnoseOverlapAnalyzer.normalizePath(f))
                    }
                }
            }
        })
        return raw.filter { p ->
            p !in buildDirs && buildDirs.any { b -> p.startsWith(b) }
        }
    }

    private fun collectTransitiveHardDeps(start: String, hardDeps: Map<String, Set<String>>): Set<String> {
        val visited = HashSet<String>()
        val queue = ArrayDeque<String>()
        queue.add(start)
        visited.add(start)
        while (queue.isNotEmpty()) {
            val cur = queue.removeFirst()
            for (dep in hardDeps[cur].orEmpty()) {
                if (visited.add(dep)) {
                    queue.add(dep)
                }
            }
        }
        visited.remove(start)
        return visited
    }

    private fun findFirstOverlappingPath(first: List<Path>, second: List<Path>): Path? {
        for (p1 in first) {
            for (p2 in second) {
                if (RewindDiagnoseOverlapAnalyzer.pathsOverlap(p1, p2)) {
                    return if (p2.startsWith(p1)) p2 else p1
                }
            }
        }
        return null
    }

    /**
     * Inspects custom `BuildService` registrations across [projects] for:
     * - tasks referencing the service via fields/properties without `usesService` / `@ServiceReference`
     * - >=2 tasks sharing a service when `maxParallelUsages` is unset (`null`).
     */
    fun inspectSharedBuildServices(gradle: Gradle, projects: List<Project>): List<ConfigLeakFinding> {
        val registrations = runCatching { gradle.sharedServices.registrations.toList() }.getOrDefault(emptyList())
        if (registrations.isEmpty()) return emptyList()

        val allTasks = ArrayList<Task>()
        val seenTasks = HashSet<String>()
        for (proj in projects) {
            val names = runCatching { proj.tasks.names.toList() }.getOrDefault(emptyList())
            for (name in names) {
                if (name.startsWith("rewind")) continue
                val t = runCatching { proj.tasks.named(name).get() }.getOrNull() ?: continue
                if (seenTasks.add(t.path)) {
                    allTasks.add(t)
                }
            }
        }

        val findings = ArrayList<ConfigLeakFinding>()
        for (reg in registrations) {
            if (shouldSkipBuildServiceRegistration(reg)) continue
            val serviceProvider = runCatching { reg.service }.getOrNull() ?: continue
            val serviceType = (serviceProvider as? BuildServiceProvider<*, *>)?.type

            val maxParallel = runCatching { reg.maxParallelUsages.orNull }.getOrNull()
            val declaredConsumers = LinkedHashSet<Task>()
            val undeclaredConsumers = LinkedHashSet<Task>()

            for (task in allTasks) {
                val declared = isServiceDeclaredOnTask(task, serviceProvider)
                if (declared) {
                    declaredConsumers.add(task)
                } else if (taskHoldsServiceReference(task, serviceProvider, serviceType)) {
                    undeclaredConsumers.add(task)
                }
            }

            for (task in undeclaredConsumers) {
                findings.add(
                    ConfigLeakFinding(
                        kind = "unsynchronized_shared_build_service",
                        severity = "error",
                        projectPath = task.project.path,
                        taskPath = task.path,
                        propertyKey = reg.name,
                        matchedKind = "missing_uses_service",
                        detail = "Task ${task.path} references shared BuildService '${reg.name}' without usesService(...) or @ServiceReference.",
                        remediation = "Declare usesService(${reg.name}) or annotate the service property with @ServiceReference(\"${reg.name}\")."
                    )
                )
            }

            val totalConsumers = declaredConsumers + undeclaredConsumers
            if (totalConsumers.size >= 2 && maxParallel == null) {
                val sortedPaths = totalConsumers.map { it.path }.sorted()
                findings.add(
                    ConfigLeakFinding(
                        kind = "unsynchronized_shared_build_service",
                        severity = "error",
                        projectPath = totalConsumers.first().project.path,
                        taskPath = sortedPaths.first(),
                        propertyKey = reg.name,
                        matchedKind = "missing_max_parallel_usages",
                        detail = "Shared BuildService '${reg.name}' is used by ${totalConsumers.size} tasks (${sortedPaths.joinToString(", ")}) without maxParallelUsages configured.",
                        remediation = "Configure maxParallelUsages.set(1) (or explicit concurrency bound) when registering '${reg.name}' if shared mutable state is accessed."
                    )
                )
            }
        }
        return findings
    }

    private fun shouldSkipBuildServiceRegistration(reg: BuildServiceRegistration<*, *>): Boolean {
        val name = reg.name
        if (name.startsWith("rewind") ||
            name.startsWith("org.gradle.") ||
            name.startsWith("org.jetbrains.kotlin.") ||
            name.startsWith("dev.rewind.")
        ) {
            return true
        }
        val provider = reg.service as? BuildServiceProvider<*, *>
        val type = provider?.type
        if (type != null) {
            val typeName = type.name
            if (typeName.startsWith("org.gradle.") ||
                typeName.startsWith("org.jetbrains.kotlin.") ||
                typeName.startsWith("dev.rewind.")
            ) {
                return true
            }
            if (OperationCompletionListener::class.java.isAssignableFrom(type)) {
                return true
            }
        }
        return false
    }

    private fun isServiceDeclaredOnTask(task: Task, serviceProvider: Provider<*>): Boolean {
        val taskInternal = task as? TaskInternal ?: return false
        val required = runCatching { taskInternal.requiredServices }.getOrNull() ?: return false
        @Suppress("UNCHECKED_CAST")
        val typedProvider = serviceProvider as? Provider<out org.gradle.api.services.BuildService<*>>
        if (typedProvider != null && runCatching { required.isServiceRequired(typedProvider) }.getOrDefault(false)) {
            return true
        }
        val elements = runCatching { required.elements }.getOrDefault(emptySet()) +
            runCatching { required.searchServices() }.getOrDefault(emptySet())
        return elements.any { el ->
            el === serviceProvider || isSameBuildService(el, serviceProvider)
        }
    }

    @Suppress("UNCHECKED_CAST")
    private fun isSameBuildService(a: Provider<*>, b: Provider<*>): Boolean {
        val ba = a as? Provider<out org.gradle.api.services.BuildService<*>> ?: return false
        val bb = b as? Provider<out org.gradle.api.services.BuildService<*>> ?: return false
        return runCatching { BuildServiceProvider.isSameService(ba, bb) }.getOrDefault(false)
    }

    private fun taskHoldsServiceReference(
        task: Task,
        serviceProvider: Provider<*>,
        serviceType: Class<*>?
    ): Boolean {
        val unwrappedClass = unwrapDecoratedClass(task.javaClass)
        if (!unwrappedClass.name.startsWith("org.gradle.")) {
            var cur: Class<*>? = unwrappedClass
            while (cur != null && cur != Any::class.java && !cur.name.startsWith("org.gradle.")) {
                for (field in cur.declaredFields) {
                    if (Modifier.isStatic(field.modifiers) || field.isSynthetic) continue
                    val value = reflectSafely {
                        field.isAccessible = true
                        field.get(task)
                    }.getOrNull() ?: continue
                    if (matchesBuildServiceValue(value, serviceProvider, serviceType)) return true
                }
                for (method in cur.declaredMethods) {
                    if (!isInspectableGetter(method)) continue
                    val value = reflectSafely {
                        method.isAccessible = true
                        method.invoke(task)
                    }.getOrNull() ?: continue
                    if (matchesBuildServiceValue(value, serviceProvider, serviceType)) return true
                }
                cur = cur.superclass
            }
        }
        val rawProps = runCatching { task.inputs.properties }.getOrNull().orEmpty()
        for (value in rawProps.values) {
            if (matchesBuildServiceValue(value, serviceProvider, serviceType)) return true
        }
        return false
    }

    private fun matchesBuildServiceValue(
        value: Any?,
        serviceProvider: Provider<*>,
        serviceType: Class<*>?
    ): Boolean {
        if (value == null) return false
        if (value === serviceProvider) return true
        if (value is Provider<*>) {
            if (isSameBuildService(value, serviceProvider)) return true
            val innerFromMethod = reflectSafely {
                val m = value.javaClass.getMethod("getProvider")
                m.invoke(value) as? Provider<*>
            }.getOrNull()
            if (innerFromMethod != null && isSameBuildService(innerFromMethod, serviceProvider)) {
                return true
            }
            val innerFromField = reflectSafely {
                val f = findFieldInHierarchy(value.javaClass, "value")
                    ?: findFieldInHierarchy(value.javaClass, "provider")
                f?.apply { isAccessible = true }?.get(value) as? Provider<*>
            }.getOrNull()
            if (innerFromField != null && isSameBuildService(innerFromField, serviceProvider)) {
                return true
            }
            return false
        }
        return serviceType != null && serviceType.isInstance(value)
    }

    /**
     * Checks whether [task] has `outputs.upToDateWhen` returning false at execution time.
     */
    fun inspectUpToDateDisabled(task: Task): ConfigLeakFinding? {
        if (task is Test) return null
        if (task.name.startsWith("rewind")) return null
        if (task.actions.isEmpty()) return null

        val outputsInternal = task.outputs as? TaskOutputsInternal ?: return null
        val taskInternal = task as? TaskInternal ?: return null
        val upToDateSpec = runCatching { outputsInternal.upToDateSpec }.getOrNull() ?: return null
        val disabled = runCatching { !upToDateSpec.isEmpty && !upToDateSpec.isSatisfiedBy(taskInternal) }.getOrDefault(false)
        if (!disabled) return null

        return createUpToDateDisabledFinding(projectPath = task.project.path, taskPath = task.path)
    }

    fun createUpToDateDisabledFinding(projectPath: String, taskPath: String): ConfigLeakFinding =
        ConfigLeakFinding(
            kind = "up_to_date_disabled",
            severity = "error",
            projectPath = projectPath,
            taskPath = taskPath,
            detail = "Task $taskPath disables incremental/up-to-date checks via outputs.upToDateWhen { false }.",
            remediation = "Remove outputs.upToDateWhen { false } on $taskPath and model all inputs/outputs declaratively."
        )

    /**
     * Checks custom non-lifecycle tasks with actions that declare no outputs.
     */
    fun inspectMissingTaskOutputs(task: Task): ConfigLeakFinding? {
        if (task.actions.isEmpty()) return null
        if (task is Test || task is Delete || task is Wrapper || task is AbstractReportTask) return null
        if (task.name.startsWith("rewind")) return null
        if (task.name in BUILTIN_GRADLE_TASK_NAMES) return null
        if (task.group in IGNORED_TASK_GROUPS) return null

        val filesEmpty = runCatching { task.outputs.files.isEmpty }.getOrDefault(false)
        val hasOutput = runCatching { task.outputs.hasOutput }.getOrDefault(true)
        if (!filesEmpty && hasOutput) return null

        return ConfigLeakFinding(
            kind = "missing_task_outputs",
            severity = "warning",
            projectPath = task.project.path,
            taskPath = task.path,
            detail = "Custom task ${task.path} defines actions without any declared outputs, preventing up-to-date and build-cache reuse.",
            remediation = "Declare outputs on ${task.path} using @OutputFile/@OutputDirectory or outputs.file(...)/outputs.dir(...)."
        )
    }

    // -------------------------------------------------------------------------
    // Configuration-phase Host-State Audit (-Prewind.auditConfigIo=true)
    // -------------------------------------------------------------------------

    /**
     * Ingests Gradle Configuration-Cache HTML/JSON reports under
     * `<rootDir>/build/reports/configuration-cache/` and extracts problems and
     * non-build-script host-state inputs.
     */
    fun inspectConfigurationCacheReports(rootDir: File, minLastModifiedMs: Long = 0L): List<ConfigIoFinding> {
        val ccDir = File(rootDir, "build/reports/configuration-cache")
        if (!ccDir.isDirectory) return emptyList()

        val findings = ArrayList<ConfigIoFinding>()
        val reportFiles = ccDir.walkTopDown()
            .filter { it.isFile && (it.extension.equals("html", true) || it.extension.equals("json", true)) }
            .filter { minLastModifiedMs <= 0L || it.lastModified() >= minLastModifiedMs }
            .sortedBy { it.absolutePath }
            .toList()

        for (file in reportFiles) {
            val rawText = runCatching { file.readText() }.getOrNull() ?: continue
            val jsonText = if (file.extension.equals("html", true)) {
                extractCcReportJsonFromHtml(rawText) ?: continue
            } else {
                rawText
            }
            val parsed = runCatching { RewindCacheExplainAnalyzer.parseJsonValue(jsonText) }.getOrNull() ?: continue
            extractCcReportFindings(parsed, file.name, findings)
        }
        return findings
    }

    internal fun extractCcReportJsonFromHtml(html: String): String? {
        val beginMarker = "// begin-report-data"
        val endMarker = "// end-report-data"
        val startIdx = html.indexOf(beginMarker)
        if (startIdx < 0) return null
        val contentStart = startIdx + beginMarker.length
        val endIdx = html.indexOf(endMarker, contentStart)
        if (endIdx < 0) return null
        return html.substring(contentStart, endIdx).trim()
    }

    @Suppress("UNCHECKED_CAST")
    private fun extractCcReportFindings(
        parsed: Any?,
        reportName: String,
        out: MutableList<ConfigIoFinding>
    ) {
        val rootMap = parsed as? Map<String, Any?> ?: return
        val diagnostics = (rootMap["diagnostics"] as? List<Any?>).orEmpty()
        val problems = (rootMap["problems"] as? List<Any?>).orEmpty()
        val inputs = (rootMap["inputs"] as? List<Any?>).orEmpty()

        for (item in diagnostics) {
            val obj = item as? Map<String, Any?> ?: continue
            if (isRewindOriginTrace(obj)) continue
            val problemText = extractTextField(obj, "problem") ?: extractTextField(obj, "error")
            val messageText = extractTextField(obj, "message")
            val inputText = extractTextField(obj, "input")
            val severity = (obj["severity"] as? String).orEmpty()
            val traceText = extractTraceLocation(obj)

            if (problemText != null || severity.equals("error", true) || severity.equals("problem", true)) {
                val detailMsg = problemText ?: messageText ?: inputText ?: "Configuration cache problem in $reportName"
                out.add(
                    ConfigIoFinding(
                        kind = "cc_report_problem",
                        severity = "error",
                        projectPath = ":",
                        propertyKey = traceText ?: reportName,
                        matchedKind = "diagnostic_problem",
                        detail = "Configuration cache problem ($reportName): $detailMsg",
                        remediation = "Fix configuration-cache diagnostic reported in $reportName."
                    )
                )
            } else if (inputText != null || messageText != null) {
                val candidate = inputText ?: messageText!!
                classifyHostCcInput(candidate, traceText, reportName)?.let { out.add(it) }
            }
        }

        for (item in problems) {
            val obj = item as? Map<String, Any?> ?: continue
            if (isRewindOriginTrace(obj)) continue
            val problemText = extractTextField(obj, "problem")
                ?: extractTextField(obj, "error")
                ?: extractTextField(obj, "message")
                ?: continue
            val traceText = extractTraceLocation(obj)
            out.add(
                ConfigIoFinding(
                    kind = "cc_report_problem",
                    severity = "error",
                    projectPath = ":",
                    propertyKey = traceText ?: reportName,
                    matchedKind = "problem",
                    detail = "Configuration cache problem ($reportName): $problemText",
                    remediation = "Resolve configuration-cache problem reported in $reportName."
                )
            )
        }

        for (item in inputs) {
            val obj = item as? Map<String, Any?> ?: continue
            if (isRewindOriginTrace(obj)) continue
            val inputText = extractTextField(obj, "input")
                ?: extractTextField(obj, "message")
                ?: extractTextField(obj, "name")
                ?: continue
            val traceText = extractTraceLocation(obj)
            classifyHostCcInput(inputText, traceText, reportName)?.let { out.add(it) }
        }
    }

    private fun isRewindOriginTrace(obj: Map<String, Any?>): Boolean {
        val traceEntries: List<*> = when (val raw = obj["trace"]) {
            is List<*> -> raw
            is Map<*, *> -> listOf(raw)
            else -> return false
        }
        for (entry in traceEntries) {
            when (entry) {
                is String -> {
                    if (REWIND_ORIGIN_TRACE_MARKERS.any { entry.contains(it) }) return true
                }
                is Map<*, *> -> {
                    for (value in entry.values) {
                        val str = value as? String ?: continue
                        if (REWIND_ORIGIN_TRACE_MARKERS.any { str.contains(it) }) return true
                    }
                }
            }
        }
        return false
    }

    private fun extractTextField(obj: Map<String, Any?>, key: String): String? {
        val raw = obj[key] ?: return null
        return when (raw) {
            is String -> raw.takeIf { it.isNotBlank() }
            is List<*> -> raw.mapNotNull { part ->
                when (part) {
                    is String -> part
                    is Map<*, *> -> (part["text"] as? String) ?: (part["name"] as? String)
                    else -> null
                }
            }.joinToString("").takeIf { it.isNotBlank() }
            is Map<*, *> -> ((raw["text"] as? String) ?: (raw["name"] as? String))?.takeIf { it.isNotBlank() }
            else -> null
        }
    }

    private fun extractTraceLocation(obj: Map<String, Any?>): String? {
        val trace = obj["trace"] as? List<*> ?: return null
        for (entry in trace) {
            val m = entry as? Map<*, *> ?: continue
            val loc = (m["location"] as? String) ?: (m["kind"] as? String) ?: (m["name"] as? String)
            if (!loc.isNullOrBlank()) return loc
        }
        return null
    }

    private fun classifyHostCcInput(inputText: String, traceText: String?, reportName: String): ConfigIoFinding? {
        if (traceText != null && REWIND_ORIGIN_TRACE_MARKERS.any { traceText.contains(it) }) {
            return null
        }
        val lower = inputText.lowercase()
        val matchedKind = when {
            lower.contains("environment variable") -> "environment_variable"
            lower.contains("system property") -> "system_property"
            lower.contains("external process") || lower.contains("exec") -> "external_process"
            lower.contains("file ") || lower.startsWith("file:") -> {
                if (isStandardBuildConfigFileReference(lower)) return null
                if (!lower.contains("'") && !lower.contains("/") && !lower.contains("\\")) return null
                "external_file"
            }
            else -> return null
        }
        if (matchedKind == "system_property" && isSafeBuildScriptSysPropMention(lower)) {
            return null
        }
        if (matchedKind == "environment_variable" && isSafeBuildScriptEnvVarMention(lower)) {
            return null
        }
        if (matchedKind == "external_file" && isSafeBuildScriptExternalFileMention(lower)) {
            return null
        }
        return ConfigIoFinding(
            kind = "cc_report_host_input",
            severity = "warning",
            projectPath = ":",
            propertyKey = traceText ?: inputText.take(80),
            matchedKind = matchedKind,
            detail = "Configuration cache input ($matchedKind) in $reportName: $inputText",
            remediation = "Pass host configuration explicitly via providers.gradleProperty(...) or task runtime inputs instead of reading $matchedKind during configuration."
        )
    }

    private fun isStandardBuildConfigFileReference(lowerText: String): Boolean {
        val allowedMarkers = listOf(
            "build.gradle",
            "settings.gradle",
            "gradle.properties",
            "gradle-wrapper.properties",
            "libs.versions.toml",
            ".gradle/",
            ".gradle\\",
            "init.gradle"
        )
        return allowedMarkers.any { lowerText.contains(it) }
    }

    private fun isSafeBuildScriptEnvVarMention(lowerText: String): Boolean {
        val safeExact = listOf(
            "'java_home'", "\"java_home\"", "java_home",
            "'gradle_user_home'", "'gradle_home'", "'gradle_opts'",
            "'path'", "'home'", "'user'", "'tmpdir'", "'temp'", "'tmp'",
            "'term'", "'lang'", "'lc_all'", "'ci'", "'tz'",
            "'org_gradle_", "'rewind_", "'github_", "'runner_", "'java_home_"
        )
        return safeExact.any { lowerText.contains(it) }
    }

    private fun isSafeBuildScriptExternalFileMention(lowerText: String): Boolean {
        val safeMarkers = listOf(
            "/hostedtoolcache/",
            "/library/java/",
            "/usr/lib/jvm/",
            "/.gradle/",
            "\\hostedtoolcache\\"
        )
        return safeMarkers.any { lowerText.contains(it) }
    }

    private fun isSafeBuildScriptSysPropMention(lowerText: String): Boolean {
        if (lowerText.contains("rewind.") || lowerText.contains("org.gradle.")) return true
        val propMatch = Regex("system property\\s+'?([a-z0-9_.-]+)'?").find(lowerText)
            ?: return false
        val propName = propMatch.groupValues[1]
        return isIgnoredSystemPropertyKey(propName)
    }

    /**
     * Scans `project.extensions.extraProperties` and `task.inputs.properties` for
     * configuration-time host-state leaks (absolute host paths, volatile timestamps, `user.name`).
     */
    fun inspectConfigTimeHostStateLeaks(
        projects: List<Project>,
        rootDir: File,
        buildStartTimeMillis: Long,
        capturedSysProps: Set<String>
    ): List<ConfigIoFinding> {
        val findings = ArrayList<ConfigIoFinding>()

        for (propKey in capturedSysProps.sorted()) {
            findings.add(
                ConfigIoFinding(
                    kind = "config_sysprop_read",
                    severity = "warning",
                    projectPath = ":",
                    propertyKey = propKey,
                    matchedKind = "system_property",
                    detail = "Configuration phase read non-JDK/non-Gradle System.getProperty('$propKey').",
                    remediation = "Use providers.gradleProperty(...) or defer reading '$propKey' to task execution with proper input declaration."
                )
            )
        }

        val todayStr = LocalDate.now().toString()
        val userName = System.getProperty("user.name")?.takeIf {
            it.isNotBlank() && it.length >= 3 && it !in GENERIC_USERNAMES
        }

        for (proj in projects) {
            val extraProps = runCatching { proj.extensions.extraProperties.properties }.getOrNull().orEmpty()
            val stringifiedExtra = TreeMap<String, String>()
            for ((k, v) in extraProps) {
                if (k.startsWith("org.gradle.") ||
                    k.startsWith("kotlin.") ||
                    k.startsWith("org.jetbrains.kotlin.") ||
                    k.startsWith("gradleKotlinDsl.") ||
                    k.startsWith("rewind.")
                ) {
                    continue
                }
                val str = RewindCacheExplainAnalyzer.stringifyPropertyValue(v)
                stringifiedExtra[k] = str
            }
            val extraLeaks = RewindCacheExplainAnalyzer.detectAbsolutePathLeaksForValues(
                isTestTask = false,
                properties = stringifiedExtra,
                projectDir = proj.projectDir,
                rootDir = rootDir
            )
            for (leak in extraLeaks) {
                findings.add(
                    ConfigIoFinding(
                        kind = "config_host_state_leak",
                        severity = "error",
                        projectPath = proj.path,
                        propertyKey = "ext.${leak.propertyKey}",
                        matchedKind = leak.matchedKind,
                        detail = "Project ${proj.path} extra property '${leak.propertyKey}' embeds host-specific ${leak.matchedKind} path: ${leak.value}",
                        remediation = "Remove host-specific path from ext.${leak.propertyKey}."
                    )
                )
            }
            for ((k, str) in stringifiedExtra) {
                val volatileKind = classifyVolatileOrUserLeak(str, buildStartTimeMillis, todayStr, userName)
                if (volatileKind != null) {
                    findings.add(
                        ConfigIoFinding(
                            kind = "config_host_state_leak",
                            severity = "warning",
                            projectPath = proj.path,
                            propertyKey = "ext.$k",
                            matchedKind = volatileKind,
                            detail = "Project ${proj.path} extra property '$k' embeds configuration-time host state ($volatileKind): $str",
                            remediation = "Replace volatile timestamp or username in ext.$k with a deterministic value."
                        )
                    )
                }
            }

            val taskNames = runCatching { proj.tasks.names.toList() }.getOrDefault(emptyList())
            for (name in taskNames) {
                if (name.startsWith("rewind")) continue
                val task = runCatching { proj.tasks.named(name).get() }.getOrNull() ?: continue
                val isStandardJava = task.name in STANDARD_JAVA_TASK_NAMES
                val props = RewindCacheExplainAnalyzer.snapshotInputProperties(task)
                for ((k, str) in props) {
                    if (RewindCacheExplainAnalyzer.isRewindInternalPropertyKey(k) ||
                        RewindCacheExplainAnalyzer.isRewindInternalMapEntry(k, str) ||
                        RewindCacheExplainAnalyzer.isJavaToolchainProperty(k) ||
                        (isStandardJava && isStandardJavaInternalProperty(k))
                    ) {
                        continue
                    }
                    val sanitized = RewindCacheExplainAnalyzer.sanitizeForLeakCheck(str, task is Test)
                    if (sanitized.isBlank()) continue
                    val volatileKind = classifyVolatileOrUserLeak(sanitized, buildStartTimeMillis, todayStr, userName)
                    if (volatileKind != null) {
                        findings.add(
                            ConfigIoFinding(
                                kind = "config_host_state_leak",
                                severity = "warning",
                                projectPath = proj.path,
                                taskPath = task.path,
                                propertyKey = k,
                                matchedKind = volatileKind,
                                detail = "Task ${task.path} input property '$k' embeds configuration-time host state ($volatileKind): $str",
                                remediation = "Remove volatile timestamp or host username from input property '$k'."
                            )
                        )
                    }
                }
            }
        }
        return findings
    }

    private fun classifyVolatileOrUserLeak(
        value: String,
        buildStartTimeMillis: Long,
        todayIsoDate: String,
        userName: String?
    ): String? {
        val trimmed = value.trim()
        if (trimmed.isEmpty()) return null
        if (EPOCH_MILLIS_REGEX.matches(trimmed)) {
            val ts = trimmed.toLongOrNull()
            if (ts != null && abs(ts - buildStartTimeMillis) <= 30L * 24L * 3600L * 1000L) {
                return "epoch_millis"
            }
        }
        if (EPOCH_SECONDS_REGEX.matches(trimmed)) {
            val ts = trimmed.toLongOrNull()
            if (ts != null && abs(ts - (buildStartTimeMillis / 1000L)) <= 30L * 24L * 3600L) {
                return "epoch_seconds"
            }
        }
        val isoMatch = ISO_DATE_TIME_REGEX.matchEntire(trimmed)
        if (isoMatch != null && isoMatch.groupValues[1] == todayIsoDate) {
            return "iso_timestamp"
        }
        if (userName != null) {
            if (trimmed == userName ||
                trimmed.contains("/Users/$userName") ||
                trimmed.contains("/home/$userName") ||
                trimmed.contains("\\Users\\$userName")
            ) {
                return "user_name"
            }
        }
        return null
    }

    // -------------------------------------------------------------------------
    // Shared reflection / Gradle property visiting helpers
    // -------------------------------------------------------------------------

    private val jpmsNotes = java.util.concurrent.ConcurrentHashMap.newKeySet<ConfigLeakFinding>()

    internal fun drainJpmsDiagnosticNotes(): List<ConfigLeakFinding> =
        jpmsNotes.toList().filter { jpmsNotes.remove(it) }.sortedBy { it.detail }

    private inline fun <T> reflectSafely(block: () -> T): Result<T> =
        runCatching(block).onFailure { failure ->
            val denied = generateSequence(failure) { it.cause }.take(8).firstOrNull {
                it is java.lang.reflect.InaccessibleObjectException || it is SecurityException
            } ?: return@onFailure
            jpmsNotes.add(ConfigLeakFinding(
                kind = "jpms_inaccessible",
                severity = "warning",
                projectPath = ":",
                detail = "Configuration inspection incomplete. ${denied.javaClass.name}: ${denied.message}",
                remediation = "Check the Gradle JVM module opens and reflection permissions for the denied member."
            ))
        }

    internal fun unwrapDecoratedClass(clazz: Class<*>): Class<*> {
        var cur: Class<*>? = clazz
        while (cur != null && (cur.name.endsWith("_Decorated") ||
                cur.name.contains("\$Subclass") || cur.name.contains("\$\$FastClassByGuice") ||
                cur.name.contains("\$\$EnhancerByGuice"))) {
            cur = cur.superclass
        }
        return cur ?: clazz
    }

    private fun isCacheableTask(task: Task, unwrappedClass: Class<*>): Boolean {
        var cur: Class<*>? = unwrappedClass
        while (cur != null && cur != Any::class.java) {
            if (cur.isAnnotationPresent(CacheableTask::class.java)) {
                return true
            }
            cur = cur.superclass
        }
        val outputsInternal = task.outputs as? TaskOutputsInternal ?: return false
        return runCatching { outputsInternal.cacheIfSpecs.isNotEmpty() }.getOrDefault(false)
    }

    private fun visitTaskProperties(
        task: Task,
        unwrappedClass: Class<*>,
        visitor: PropertyVisitor
    ) {
        val taskInternal = task as? TaskInternal
        val isGradleBuiltin = unwrappedClass.name.startsWith("org.gradle.")
        if (!isGradleBuiltin && taskInternal != null) {
            val walker = resolvePropertyWalker(task)
            if (walker != null) {
                reflectSafely {
                    TaskPropertyUtils.visitProperties(walker, taskInternal, visitor)
                }
                return
            }
        }
        val inputsInternal = task.inputs as? TaskInputsInternal ?: return
        reflectSafely { inputsInternal.visitRegisteredProperties(visitor) }
    }

    private fun resolvePropertyWalker(task: Task): PropertyWalker? {
        val inputs = task.inputs
        if (inputs is DefaultTaskInputs) {
            val walker = reflectSafely {
                val f = findFieldInHierarchy(DefaultTaskInputs::class.java, "propertyWalker")
                f?.apply { isAccessible = true }?.get(inputs) as? PropertyWalker
            }.getOrNull()
            if (walker != null) return walker
        }
        if (task is AbstractTask) {
            return reflectSafely {
                val m = AbstractTask::class.java.getDeclaredMethod("getServices")
                m.isAccessible = true
                val registry = m.invoke(task)
                val getMethod = registry.javaClass.getMethod("get", Class::class.java)
                getMethod.invoke(registry, PropertyWalker::class.java) as? PropertyWalker
            }.getOrNull()
        }
        return null
    }

    private fun isKnownGradleInternalFileProperty(task: Task, propertyName: String): Boolean {
        if (propertyName in setOf("stableSources", "options.sourcepath", "options.generatedSourceOutputDirectory")) {
            return true
        }
        // Check if property is declared on an org.gradle.* superclass rather than added via inputs.file/dir
        val unwrapped = unwrapDecoratedClass(task.javaClass)
        val getterName = "get" + propertyName.replaceFirstChar { it.uppercaseChar() }
        var cur: Class<*>? = unwrapped
        while (cur != null && cur != Any::class.java) {
            if (cur.name.startsWith("org.gradle.")) {
                if (cur.declaredMethods.any { it.name == getterName && it.parameterCount == 0 }) {
                    return true
                }
            }
            cur = cur.superclass
        }
        return false
    }

    private fun isCodeExecutingTask(task: Task, unwrappedClass: Class<*>): Boolean {
        if (task is Test || task is JavaExec) return true
        var cur: Class<*>? = unwrappedClass
        while (cur != null && cur != Any::class.java) {
            val n = cur.name
            if (n == "org.gradle.api.tasks.testing.Test" || n == "org.gradle.api.tasks.JavaExec") {
                return true
            }
            cur = cur.superclass
        }
        return false
    }

    private fun collectProcessResourcesOutputDirs(project: Project): List<Path> {
        val out = ArrayList<Path>()
        for (name in listOf("processResources", "processTestResources", "processTestFixturesResources")) {
            val t = runCatching { project.tasks.findByName(name) }.getOrNull() ?: continue
            runCatching {
                for (f in t.outputs.files.files) {
                    out.add(RewindDiagnoseOverlapAnalyzer.normalizePath(f))
                }
            }
        }
        return out
    }

    private fun resolvePropertyValueFiles(value: PropertyValue): List<File> {
        val raw = runCatching { value.call() }.getOrNull() ?: return emptyList()
        return extractFilesFromFileLikeValue(raw)
    }

    private fun findNonProcessResourcesDataFile(
        entries: List<File>,
        extensions: Set<String>,
        processResourcesOutDirs: List<Path>
    ): File? {
        for (entry in entries) {
            if (!entry.exists()) continue
            val filesToCheck = if (entry.isDirectory) {
                entry.walkTopDown().filter { it.isFile }
            } else {
                sequenceOf(entry)
            }
            for (file in filesToCheck) {
                val ext = file.extension.lowercase()
                if (ext !in extensions) continue
                val norm = RewindDiagnoseOverlapAnalyzer.normalizePath(file)
                val inProcessResourcesOut = processResourcesOutDirs.any { norm.startsWith(it) } ||
                    norm.toString().replace('\\', '/').contains("/build/resources/")
                if (!inProcessResourcesOut) {
                    return file
                }
            }
        }
        return null
    }

    private fun findDataFileOutsideSourceSetBuildDirs(entries: List<File>, extensions: Set<String>): File? {
        for (entry in entries) {
            if (!entry.exists()) continue
            val filesToCheck = if (entry.isDirectory) {
                entry.walkTopDown().filter { it.isFile }
            } else {
                sequenceOf(entry)
            }
            for (file in filesToCheck) {
                val ext = file.extension.lowercase()
                if (ext !in extensions) continue
                val normStr = RewindDiagnoseOverlapAnalyzer.normalizePath(file).toString().replace('\\', '/')
                if (!normStr.contains("/build/classes/") && !normStr.contains("/build/resources/")) {
                    return file
                }
            }
        }
        return null
    }

    private fun isMultiFileOrDir(entries: List<File>): Boolean {
        if (entries.size > 1) return true
        return entries.any { it.isDirectory }
    }

    private fun inspectNameOnlyDirectory(entries: List<File>): String? {
        for (dir in entries) {
            if (!dir.isDirectory) continue
            val seenBasenames = HashSet<String>()
            val dirPath = dir.toPath().normalize()
            for (file in dir.walkTopDown().filter { it.isFile }) {
                val rel = dirPath.relativize(file.toPath().normalize())
                if (rel.nameCount > 1) {
                    return "nested_directory_depth"
                }
                if (!seenBasenames.add(file.name)) {
                    return "duplicate_basename"
                }
            }
        }
        return null
    }

    private fun isInspectableGetter(method: Method): Boolean {
        if (!Modifier.isPublic(method.modifiers) || Modifier.isStatic(method.modifiers)) return false
        if (method.isSynthetic || method.isBridge || method.parameterCount != 0) return false
        val name = method.name
        if (name in IGNORED_GETTER_NAMES || name.contains("$")) return false
        return (name.startsWith("get") && name.length > 3 && name[3].isUpperCase()) ||
            (name.startsWith("is") && name.length > 2 && name[2].isUpperCase())
    }

    private fun getterPropertyName(methodName: String): String {
        val raw = if (methodName.startsWith("get")) {
            methodName.removePrefix("get")
        } else {
            methodName.removePrefix("is")
        }
        return raw.replaceFirstChar { it.lowercaseChar() }
    }

    private fun overridesGradleOrJavaMethod(startClass: Class<*>, methodName: String): Boolean {
        var cur: Class<*>? = startClass.superclass
        while (cur != null) {
            val n = cur.name
            if (cur == Any::class.java || n.startsWith("org.gradle.") || n.startsWith("groovy.lang.")) {
                if (cur.declaredMethods.any { it.name == methodName && it.parameterCount == 0 }) {
                    return true
                }
            }
            for (iface in cur.interfaces) {
                if (interfaceHierarchyDeclaresZeroArgMethod(iface, methodName)) return true
            }
            cur = cur.superclass
        }
        for (iface in startClass.interfaces) {
            if (interfaceHierarchyDeclaresZeroArgMethod(iface, methodName)) return true
        }
        return false
    }

    private fun interfaceHierarchyDeclaresZeroArgMethod(iface: Class<*>, methodName: String): Boolean {
        val n = iface.name
        if (n.startsWith("org.gradle.") || n.startsWith("groovy.lang.") || n.startsWith("java.")) {
            if (iface.declaredMethods.any { it.name == methodName && it.parameterCount == 0 }) return true
        }
        for (parent in iface.interfaces) {
            if (interfaceHierarchyDeclaresZeroArgMethod(parent, methodName)) return true
        }
        return false
    }

    private fun collectPropertyAnnotationNames(
        unwrappedClass: Class<*>,
        declaringClass: Class<*>,
        getter: Method,
        propName: String
    ): Set<String> {
        val found = LinkedHashSet<String>()
        fun addTrackedAnnotations(annotations: Array<Annotation>) {
            for (ann in annotations) {
                val qn = ann.annotationClass.qualifiedName ?: ann.annotationClass.java.name
                if (qn in TRACKED_PROPERTY_ANNOTATION_NAMES) {
                    found.add(qn)
                }
            }
        }

        // 1. Getter itself
        addTrackedAnnotations(getter.annotations)

        // 2. Overridden getters & interfaces
        var cur: Class<*>? = unwrappedClass
        while (cur != null && cur != Any::class.java) {
            val cls = cur
            reflectSafely { cls.getDeclaredMethod(getter.name) }.getOrNull()?.let { m ->
                addTrackedAnnotations(m.annotations)
            }
            for (iface in cls.interfaces) {
                collectInterfaceAnnotations(iface, getter.name, ::addTrackedAnnotations)
            }
            cur = cls.superclass
        }

        // 3. Backing field (propName or isPropName)
        val capName = propName.replaceFirstChar { it.uppercaseChar() }
        val fieldCandidates = listOf(propName, "is$capName")
        for (fieldName in fieldCandidates) {
            findFieldInHierarchy(declaringClass, fieldName)?.let { f ->
                addTrackedAnnotations(f.annotations)
            }
        }

        // 4. Kotlin synthetic $annotations method
        val synthNames = listOf("${getter.name}\$annotations", "get$capName\$annotations", "is$capName\$annotations")
        cur = unwrappedClass
        while (cur != null && cur != Any::class.java && !cur.name.startsWith("org.gradle.")) {
            for (m in cur.declaredMethods) {
                if (m.name in synthNames) {
                    addTrackedAnnotations(m.annotations)
                }
            }
            cur = cur.superclass
        }

        // 5. Matching setter (e.g. @Option)
        val setterName = "set$capName"
        cur = unwrappedClass
        while (cur != null && cur != Any::class.java && !cur.name.startsWith("org.gradle.")) {
            for (m in cur.declaredMethods) {
                if (m.name == setterName && m.parameterCount == 1) {
                    addTrackedAnnotations(m.annotations)
                }
            }
            cur = cur.superclass
        }

        return found
    }

    private fun collectInterfaceAnnotations(
        iface: Class<*>,
        methodName: String,
        sink: (Array<Annotation>) -> Unit
    ) {
        reflectSafely { iface.getDeclaredMethod(methodName) }.getOrNull()?.let { m ->
            sink(m.annotations)
        }
        for (parent in iface.interfaces) {
            collectInterfaceAnnotations(parent, methodName, sink)
        }
    }

    private fun findFieldInHierarchy(startClass: Class<*>, fieldName: String): Field? {
        var cur: Class<*>? = startClass
        while (cur != null && cur != Any::class.java) {
            val cls = cur
            val f = reflectSafely { cls.getDeclaredField(fieldName) }.getOrNull()
            if (f != null) return f
            cur = cls.superclass
        }
        return null
    }
}
