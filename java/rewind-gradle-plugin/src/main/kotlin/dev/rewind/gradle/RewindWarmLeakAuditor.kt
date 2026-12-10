package dev.rewind.gradle

import org.gradle.api.GradleException
import org.gradle.api.Project
import org.gradle.api.file.DirectoryProperty
import org.gradle.api.file.RegularFileProperty
import org.gradle.api.provider.Property
import org.gradle.api.services.BuildService
import org.gradle.api.services.BuildServiceParameters
import org.gradle.tooling.events.FinishEvent
import org.gradle.tooling.events.OperationCompletionListener
import java.io.File
import java.lang.management.ManagementFactory
import java.lang.ref.WeakReference
import java.lang.reflect.Array as JArray
import java.lang.reflect.Field
import java.lang.reflect.Modifier
import java.net.URLClassLoader
import java.nio.charset.StandardCharsets
import java.nio.file.Files
import java.nio.file.Path
import java.security.MessageDigest
import java.util.BitSet
import java.util.Calendar
import java.util.Date
import java.util.Dictionary
import java.util.IdentityHashMap
import java.util.Properties
import java.util.UUID
import java.util.concurrent.ConcurrentHashMap
import java.util.jar.JarFile

/**
 * Inspects static fields in `buildSrc`, convention-plugin, and buildscript classloaders across
 * consecutive builds in the same Gradle daemon to detect warm-daemon state leaks.
 */
internal object RewindWarmLeakAuditor {

    internal data class DaemonIdentity(
        val pid: Long,
        val startTimeMs: Long
    )

    internal data class StaticFieldSnapshot(
        val className: String,
        val fieldName: String,
        val fieldType: String,
        val isFinal: Boolean,
        val valueFingerprint: String,
        val valueSummary: String,
        val classLoaderTag: String
    ) {
        val key: String get() = "$className#$fieldName"
    }

    internal data class WarmLeakFinding(
        val kind: String = "warm_classloader_static_leak",
        val className: String,
        val fieldName: String,
        val fieldType: String,
        val isFinal: Boolean,
        val previousFingerprint: String,
        val currentFingerprint: String,
        val previousSummary: String,
        val currentSummary: String,
        val detail: String,
        val remediation: String
    )

    internal data class WarmLeakReport(
        val schemaVersion: String = "rewind-warm-leaks/v1",
        val daemonPid: Long,
        val daemonStartTimeMs: Long,
        val sameDaemonPreviousFound: Boolean,
        val inspectedClassCount: Int,
        val inspectedFieldCount: Int,
        val findings: List<WarmLeakFinding>
    )

    private const val MAX_TRAVERSAL_DEPTH = 4
    private const val MAX_COLLECTION_ELEMENTS = 256

    private val SKIPPED_FIELD_NAMES = setOf(
        "INSTANCE",
        "Companion",
        "serialVersionUID",
        "\$VALUES",
        "\$ENTRIES",
        "WhenMappings",
        "\$assertionsDisabled"
    )

    private val INFRA_CLASS_PREFIXES = listOf(
        "java.",
        "javax.",
        "sun.",
        "jdk.",
        "com.sun.",
        "org.gradle.",
        "worker.org.gradle.",
        "kotlin.",
        "kotlinx.",
        "groovy.",
        "org.codehaus.groovy.",
        "dev.rewind.",
        "org.slf4j.",
        "org.apache.",
        "com.google.",
        "io.netty.",
        "org.objectweb.asm.",
        "org.junit.",
        "junit."
    )

    private val daemonEndSnapshots = ConcurrentHashMap<String, Map<String, StaticFieldSnapshot>>()
    private val registeredClassLoaders = ConcurrentHashMap<String, List<WeakReference<ClassLoader>>>()

    internal fun currentDaemonIdentity(): DaemonIdentity {
        val mx = ManagementFactory.getRuntimeMXBean()
        val pid = runCatching { mx.pid }.getOrElse { ProcessHandle.current().pid() }
        val startTime = runCatching { mx.startTime }.getOrDefault(0L)
        return DaemonIdentity(pid = pid, startTimeMs = startTime)
    }

    internal fun buildDaemonKey(daemon: DaemonIdentity, rootDir: File): String {
        val canon = runCatching { rootDir.canonicalPath }.getOrElse { rootDir.absolutePath }
        return "${daemon.pid}:${daemon.startTimeMs}:$canon"
    }

    internal fun registerCandidateClassLoaders(registryKey: String, loaders: Collection<ClassLoader>) {
        registeredClassLoaders[registryKey] = loaders.map { WeakReference(it) }
    }

    internal fun getRegisteredClassLoaders(registryKey: String): List<ClassLoader> {
        val refs = registeredClassLoaders[registryKey].orEmpty()
        val seen = IdentityHashMap<ClassLoader, Boolean>()
        val out = mutableListOf<ClassLoader>()
        for (ref in refs) {
            val cl = ref.get() ?: continue
            if (seen.put(cl, true) == null) {
                out.add(cl)
            }
        }
        return out
    }

    internal fun getInMemoryBaseline(daemonKey: String): Map<String, StaticFieldSnapshot>? =
        daemonEndSnapshots[daemonKey]

    internal fun putInMemoryBaseline(daemonKey: String, snapshot: Map<String, StaticFieldSnapshot>) {
        daemonEndSnapshots[daemonKey] = snapshot
    }

    internal fun clearInMemoryStateForTests() {
        daemonEndSnapshots.clear()
        registeredClassLoaders.clear()
    }

    internal fun discoverCandidateClassLoaders(project: Project): List<ClassLoader> {
        val seenVisited = IdentityHashMap<ClassLoader, Boolean>()
        val seenResult = IdentityHashMap<ClassLoader, Boolean>()
        val result = mutableListOf<ClassLoader>()
        val systemLoader = runCatching { ClassLoader.getSystemClassLoader() }.getOrNull()
        val platformLoader = runCatching { ClassLoader.getPlatformClassLoader() }.getOrNull()
        val rootDirPath = runCatching {
            project.rootProject.projectDir.canonicalPath.replace(File.separatorChar, '/')
        }.getOrNull()

        val queue = ArrayDeque<Pair<ClassLoader, Boolean>>()
        fun enqueue(loader: ClassLoader?, isDirectBuildscript: Boolean) {
            if (loader == null) return
            if (loader === systemLoader || loader === platformLoader) return
            if (seenVisited.put(loader, true) == null) {
                queue.addLast(loader to isDirectBuildscript)
            }
        }

        enqueue(runCatching { project.buildscript.classLoader }.getOrNull(), true)
        enqueue(runCatching { project.rootProject.buildscript.classLoader }.getOrNull(), true)
        for (plugin in runCatching { project.plugins.toList() }.getOrDefault(emptyList())) {
            enqueue(runCatching { plugin.javaClass.classLoader }.getOrNull(), false)
        }
        enqueue(runCatching { Thread.currentThread().contextClassLoader }.getOrNull(), false)

        var steps = 0
        while (queue.isNotEmpty() && steps < 256) {
            steps++
            val (cur, isDirectBuildscript) = queue.removeFirst()
            if (!isCoreOrGradleInfraLoader(cur, isDirectBuildscript, rootDirPath)) {
                if (seenResult.put(cur, true) == null) {
                    result.add(cur)
                }
            }
            enqueue(runCatching { cur.parent }.getOrNull(), false)
            for (linked in extractLinkedClassLoaders(cur)) {
                enqueue(linked, false)
            }
        }
        return result
    }

    private fun extractLinkedClassLoaders(loader: ClassLoader): List<ClassLoader> {
        val out = mutableListOf<ClassLoader>()
        var cls: Class<*>? = loader.javaClass
        while (cls != null && cls != ClassLoader::class.java && cls != Any::class.java) {
            val node = cls
            val clsName = node.name
            if (clsName.startsWith("java.") || clsName.startsWith("jdk.") || clsName.startsWith("sun.")) {
                break
            }
            val fields = runCatching { node.declaredFields }.getOrDefault(emptyArray())
            for (f in fields) {
                if (Modifier.isStatic(f.modifiers)) continue
                val ok = runCatching {
                    f.isAccessible = true
                    true
                }.getOrDefault(false)
                if (!ok) continue
                val value = runCatching { f.get(loader) }.getOrNull() ?: continue
                when (value) {
                    is ClassLoader -> out.add(value)
                    is Collection<*> -> {
                        for (elem in value) {
                            if (elem is ClassLoader) out.add(elem)
                        }
                    }
                    is Array<*> -> {
                        for (elem in value) {
                            if (elem is ClassLoader) out.add(elem)
                        }
                    }
                }
            }
            cls = cls.superclass
        }
        return out
    }

    private fun isCoreOrGradleInfraLoader(
        loader: ClassLoader,
        isDirectBuildscript: Boolean,
        rootDirPath: String?
    ): Boolean {
        val clsName = loader.javaClass.name
        if (clsName.startsWith("jdk.internal.") ||
            clsName.startsWith("sun.misc.") ||
            clsName.startsWith("java.lang.") ||
            clsName.contains("FilteringClassLoader") ||
            clsName.contains("MultiParentClassLoader") ||
            clsName.contains("CachingClassLoader")
        ) {
            return true
        }
        val desc = loader.toString()
        if (desc.contains("FilteringClassLoader") ||
            desc.contains("Gradle API", ignoreCase = true) ||
            desc.contains("gradle-core", ignoreCase = true)
        ) {
            return true
        }
        if (desc.contains("buildSrc", ignoreCase = true) || desc.contains("build-logic", ignoreCase = true)) {
            return false
        }
        if (desc.contains("ant-", ignoreCase = true) || desc.contains("groovy", ignoreCase = true)) {
            return true
        }
        if (loader is URLClassLoader) {
            val urls = runCatching { loader.urLs }.getOrNull().orEmpty()
            if (urls.isEmpty()) return true
            val hasUserArtifact = urls.any { url ->
                val s = url.toString()
                !isGradleOrJdkDistPath(s) && (
                    s.contains("buildSrc") ||
                        s.contains("build-logic") ||
                        s.contains("/build/classes/") ||
                        s.contains("/build/libs/") ||
                        s.contains("cp_proj") ||
                        s.contains("cp_dsl") ||
                        s.contains("scripts/") ||
                        (rootDirPath != null && s.contains(rootDirPath))
                    )
            }
            if (hasUserArtifact) return false
        }
        return !isDirectBuildscript
    }

    private fun isGradleOrJdkDistPath(pathOrUrl: String): Boolean {
        return pathOrUrl.contains("/wrapper/dists/") ||
            pathOrUrl.contains("/caches/modules-2/") ||
            pathOrUrl.contains("gradle-api-") ||
            pathOrUrl.contains("/Contents/Home/")
    }

    internal fun discoverLoadedClasses(loaders: Collection<ClassLoader>): List<Class<*>> {
        val discovered = LinkedHashSet<Class<*>>()
        val classesField = runCatching {
            ClassLoader::class.java.getDeclaredField("classes").apply { isAccessible = true }
        }.getOrNull()
        val findLoadedMethod = runCatching {
            ClassLoader::class.java.getDeclaredMethod("findLoadedClass", String::class.java).apply {
                isAccessible = true
            }
        }.getOrNull()

        for (loader in loaders) {
            val loadedFromField: List<Class<*>>? = if (classesField != null) {
                runCatching {
                    val raw = classesField.get(loader)
                    if (raw is Collection<*>) {
                        synchronized(raw) {
                            raw.filterIsInstance<Class<*>>()
                        }
                    } else {
                        null
                    }
                }.getOrNull()
            } else {
                null
            }

            if (loadedFromField != null) {
                for (cls in loadedFromField) {
                    if (isCandidateClass(cls)) {
                        discovered.add(cls)
                    }
                }
            } else if (loader is URLClassLoader) {
                val classNames = scanUrlClassLoaderNames(loader)
                for (name in classNames) {
                    if (isInfrastructureClassName(name)) continue
                    val cls = if (findLoadedMethod != null) {
                        runCatching { findLoadedMethod.invoke(loader, name) as? Class<*> }.getOrNull()
                    } else {
                        runCatching { Class.forName(name, false, loader) }.getOrNull()
                    }
                    if (cls != null && isCandidateClass(cls)) {
                        discovered.add(cls)
                    }
                }
            }
        }

        return discovered.sortedBy { it.name }
    }

    private fun scanUrlClassLoaderNames(loader: URLClassLoader): List<String> {
        val names = LinkedHashSet<String>()
        val urls = runCatching { loader.urLs }.getOrNull().orEmpty()
        for (url in urls) {
            if (!url.protocol.equals("file", ignoreCase = true)) continue
            val file = runCatching { File(url.toURI()) }.getOrNull() ?: continue
            val pathStr = file.absolutePath.replace(File.separatorChar, '/')
            if (isGradleOrJdkDistPath(pathStr)) continue

            if (file.isDirectory) {
                val rootPath = file.toPath().normalize()
                runCatching {
                    Files.walk(rootPath).use { stream ->
                        stream.filter { Files.isRegularFile(it) && it.fileName.toString().endsWith(".class") }
                            .forEach { p ->
                                val rel = rootPath.relativize(p).toString().replace(File.separatorChar, '/')
                                toBinaryClassName(rel)?.let { names.add(it) }
                            }
                    }
                }
            } else if (file.isFile && file.name.endsWith(".jar", ignoreCase = true)) {
                runCatching {
                    JarFile(file).use { jar ->
                        val entries = jar.entries()
                        while (entries.hasMoreElements()) {
                            val entry = entries.nextElement()
                            if (!entry.isDirectory && entry.name.endsWith(".class")) {
                                toBinaryClassName(entry.name)?.let { names.add(it) }
                            }
                        }
                    }
                }
            }
        }
        return names.toList()
    }

    private fun toBinaryClassName(entryPath: String): String? {
        if (!entryPath.endsWith(".class")) return null
        if (entryPath == "module-info.class" || entryPath.endsWith("/module-info.class")) return null
        if (entryPath == "package-info.class" || entryPath.endsWith("/package-info.class")) return null
        if (entryPath.startsWith("META-INF/")) return null
        return entryPath.removeSuffix(".class").replace('/', '.')
    }

    private fun isCandidateClass(cls: Class<*>): Boolean {
        if (cls.isPrimitive || cls.isArray || cls.isAnnotation) return false
        return !isInfrastructureClassName(cls.name)
    }

    private fun isInfrastructureClassName(name: String): Boolean {
        if (name.isBlank()) return true
        return INFRA_CLASS_PREFIXES.any { name.startsWith(it) }
    }

    internal fun snapshotClasses(classes: Collection<Class<*>>): Map<String, StaticFieldSnapshot> {
        val out = LinkedHashMap<String, StaticFieldSnapshot>()
        val sortedClasses = classes.sortedBy { it.name }
        for (cls in sortedClasses) {
            val fields = runCatching { cls.declaredFields }.getOrDefault(emptyArray())
                .sortedBy { it.name }
            val loaderTag = runCatching {
                val cl = cls.classLoader
                if (cl == null) "bootstrap" else "${cl.javaClass.simpleName}@${System.identityHashCode(cl)}"
            }.getOrDefault("unknown")

            for (field in fields) {
                if (!shouldInspectField(field)) continue
                val accessible = runCatching {
                    field.isAccessible = true
                    true
                }.getOrDefault(false)
                if (!accessible) continue

                val value = try {
                    field.get(null)
                } catch (_: Throwable) {
                    continue
                }
                val isFinal = Modifier.isFinal(field.modifiers)
                if (isFinal && !isMutableContainerType(field.type) &&
                    (value == null || !isMutableContainerType(value.javaClass))
                ) {
                    continue
                }

                val visited = IdentityHashMap<Any, Int>()
                val rawDesc = describeValue(value, visited, 0)
                val fingerprint = sha256Text(rawDesc)
                val summary = summarizeValue(value)

                val snap = StaticFieldSnapshot(
                    className = cls.name,
                    fieldName = field.name,
                    fieldType = field.type.name,
                    isFinal = isFinal,
                    valueFingerprint = fingerprint,
                    valueSummary = summary,
                    classLoaderTag = loaderTag
                )
                out[snap.key] = snap
            }
        }
        return out
    }

    private fun shouldInspectField(field: Field): Boolean {
        if (!Modifier.isStatic(field.modifiers) || field.isSynthetic) return false
        val name = field.name
        if (name in SKIPPED_FIELD_NAMES) return false
        if (name.startsWith("\$SwitchMap\$") ||
            name.startsWith("\$\$delegatedProperties") ||
            name.startsWith("class\$")
        ) {
            return false
        }
        return true
    }

    private fun isMutableContainerType(type: Class<*>): Boolean {
        if (type.isArray) return true
        if (Map::class.java.isAssignableFrom(type) ||
            Collection::class.java.isAssignableFrom(type) ||
            Dictionary::class.java.isAssignableFrom(type) ||
            Properties::class.java.isAssignableFrom(type)
        ) {
            return true
        }
        val name = type.name
        if (name.startsWith("java.util.concurrent.atomic.")) return true
        if (type == StringBuilder::class.java ||
            type == StringBuffer::class.java ||
            type == BitSet::class.java ||
            type == Date::class.java ||
            Calendar::class.java.isAssignableFrom(type) ||
            ThreadLocal::class.java.isAssignableFrom(type)
        ) {
            return true
        }
        return false
    }

    private fun describeValue(value: Any?, visited: IdentityHashMap<Any, Int>, depth: Int): String {
        if (value == null) return "null"
        when (value) {
            is Boolean, is Byte, is Short, is Int, is Long, is Float, is Double, is Char ->
                return "${value.javaClass.name}:$value"
            is String -> return "String(${value.length}):${sha256Text(value)}"
            is Enum<*> -> return "Enum(${value.javaClass.name}):${value.name}"
            is Class<*> -> return "Class:${value.name}"
            is File -> return "File:${value.path}"
            is Path -> return "Path:$value"
            is UUID -> return "UUID:$value"
            is CharSequence -> return "${value.javaClass.name}(${value.length}):${sha256Text(value.toString())}"
            is Date -> return "Date:${value.time}"
            is BitSet -> return "BitSet:${value}"
        }

        val existingId = visited[value]
        if (existingId != null) {
            return "cycle#$existingId"
        }
        if (depth >= MAX_TRAVERSAL_DEPTH) {
            return "depthCap(${value.javaClass.name})"
        }
        val id = visited.size
        visited[value] = id

        val cls = value.javaClass
        if (cls.isArray) {
            val len = JArray.getLength(value)
            val limit = minOf(len, MAX_COLLECTION_ELEMENTS)
            val sb = StringBuilder()
            sb.append("arr(").append(cls.componentType.name).append(",len=").append(len).append(")[")
            for (i in 0 until limit) {
                if (i > 0) sb.append(',')
                sb.append(describeValue(JArray.get(value, i), visited, depth + 1))
            }
            sb.append(']')
            return sb.toString()
        }

        if (value is Map<*, *>) {
            val entries = runCatching {
                value.entries.take(MAX_COLLECTION_ELEMENTS).map { (k, v) ->
                    describeValue(k, visited, depth + 1) to describeValue(v, visited, depth + 1)
                }.sortedBy { it.first }
            }.getOrElse {
                return "mapErr(${cls.name})"
            }
            return "map(${cls.name},size=${value.size}){" +
                entries.joinToString(",") { "${it.first}=>${it.second}" } + "}"
        }

        if (value is Collection<*>) {
            val items = runCatching {
                val raw = value.take(MAX_COLLECTION_ELEMENTS).map { describeValue(it, visited, depth + 1) }
                if (value is Set<*>) raw.sorted() else raw
            }.getOrElse {
                return "colErr(${cls.name})"
            }
            return "col(${cls.name},size=${value.size})[" + items.joinToString(",") + "]"
        }

        val clsName = cls.name
        if (clsName.startsWith("java.util.concurrent.atomic.")) {
            val inner = runCatching {
                val getMethod = cls.getMethod("get")
                describeValue(getMethod.invoke(value), visited, depth + 1)
            }.getOrElse { value.toString() }
            return "atomic($clsName)=$inner"
        }

        if (clsName.startsWith("org.gradle.") ||
            clsName.startsWith("java.lang.ClassLoader") ||
            clsName.startsWith("java.lang.Thread")
        ) {
            return "external($clsName)"
        }

        // General POJO / mutable holder: inspect non-static, non-synthetic fields deterministically
        val objFields = collectInstanceFields(cls)
        if (objFields.isEmpty()) {
            return "obj($clsName)"
        }
        val parts = mutableListOf<String>()
        for (f in objFields.take(64)) {
            val ok = runCatching {
                f.isAccessible = true
                true
            }.getOrDefault(false)
            if (!ok) continue
            val fv = try {
                f.get(value)
            } catch (_: Throwable) {
                continue
            }
            parts.add("${f.name}=${describeValue(fv, visited, depth + 1)}")
        }
        return "obj($clsName){${parts.joinToString(",")}}"
    }

    private fun collectInstanceFields(cls: Class<*>): List<Field> {
        val result = mutableListOf<Field>()
        var cur: Class<*>? = cls
        while (cur != null && cur != Any::class.java) {
            val node = cur
            if (node.name.startsWith("java.") || node.name.startsWith("org.gradle.")) break
            val declared = runCatching { node.declaredFields }.getOrDefault(emptyArray())
                .filter { !Modifier.isStatic(it.modifiers) && !it.isSynthetic }
                .sortedBy { it.name }
            result.addAll(declared)
            cur = node.superclass
        }
        return result
    }

    private fun summarizeValue(value: Any?): String {
        if (value == null) return "null"
        return when (value) {
            is Boolean, is Byte, is Short, is Int, is Long, is Float, is Double, is Char -> value.toString()
            is String -> "String(len=${value.length})"
            is Enum<*> -> "${value.javaClass.simpleName}.${value.name}"
            is Class<*> -> "Class(${value.name})"
            is Map<*, *> -> "${value.javaClass.simpleName}(size=${value.size})"
            is Collection<*> -> "${value.javaClass.simpleName}(size=${value.size})"
            is CharSequence -> "${value.javaClass.simpleName}(len=${value.length})"
            else -> if (value.javaClass.isArray) {
                "${value.javaClass.componentType.simpleName}[${JArray.getLength(value)}]"
            } else {
                value.javaClass.simpleName
            }
        }
    }

    internal fun diffSnapshots(
        previous: Map<String, StaticFieldSnapshot>,
        current: Map<String, StaticFieldSnapshot>
    ): List<WarmLeakFinding> {
        val findings = mutableListOf<WarmLeakFinding>()
        val sharedKeys = (previous.keys intersect current.keys).toSortedSet()
        for (key in sharedKeys) {
            val prev = previous.getValue(key)
            val cur = current.getValue(key)
            if (prev.valueFingerprint != cur.valueFingerprint) {
                findings.add(
                    WarmLeakFinding(
                        kind = "warm_classloader_static_leak",
                        className = cur.className,
                        fieldName = cur.fieldName,
                        fieldType = cur.fieldType,
                        isFinal = cur.isFinal,
                        previousFingerprint = prev.valueFingerprint,
                        currentFingerprint = cur.valueFingerprint,
                        previousSummary = prev.valueSummary,
                        currentSummary = cur.valueSummary,
                        detail = "Static field '${cur.className}.${cur.fieldName}' mutated in warm daemon classloader " +
                            "(${prev.valueSummary} [${prev.valueFingerprint.take(18)}] -> " +
                            "${cur.valueSummary} [${cur.valueFingerprint.take(18)}]).",
                        remediation = "Move mutable state out of static/object fields in buildSrc or convention plugins " +
                            "into Gradle BuildServices or task-scoped instances so warm daemon builds remain isolated."
                    )
                )
            }
        }
        return findings
    }

    internal fun serializeSnapshots(snapshots: Map<String, StaticFieldSnapshot>): List<Map<String, Any?>> {
        return snapshots.values
            .sortedBy { it.key }
            .map { s ->
                linkedMapOf(
                    "className" to s.className,
                    "fieldName" to s.fieldName,
                    "fieldType" to s.fieldType,
                    "isFinal" to s.isFinal,
                    "valueFingerprint" to s.valueFingerprint,
                    "valueSummary" to s.valueSummary,
                    "classLoaderTag" to s.classLoaderTag
                )
            }
    }

    internal fun serializeSnapshotsJson(snapshots: Map<String, StaticFieldSnapshot>): String =
        RewindJson.write(serializeSnapshots(snapshots))

    internal fun deserializeSnapshots(rawList: List<Any?>): Map<String, StaticFieldSnapshot> {
        val out = LinkedHashMap<String, StaticFieldSnapshot>()
        for (item in rawList) {
            val obj = item as? Map<*, *> ?: continue
            val className = RewindJson.asString(obj["className"]) ?: continue
            val fieldName = RewindJson.asString(obj["fieldName"]) ?: continue
            val snap = StaticFieldSnapshot(
                className = className,
                fieldName = fieldName,
                fieldType = RewindJson.asString(obj["fieldType"]).orEmpty(),
                isFinal = RewindJson.asBoolean(obj["isFinal"]),
                valueFingerprint = RewindJson.asString(obj["valueFingerprint"]).orEmpty(),
                valueSummary = RewindJson.asString(obj["valueSummary"]).orEmpty(),
                classLoaderTag = RewindJson.asString(obj["classLoaderTag"]).orEmpty()
            )
            out[snap.key] = snap
        }
        return out
    }

    internal fun deserializeSnapshotsJson(jsonText: String?): Map<String, StaticFieldSnapshot> {
        if (jsonText.isNullOrBlank()) return emptyMap()
        return runCatching {
            deserializeSnapshots(RewindJson.asArray(RewindJson.parse(jsonText)))
        }.getOrDefault(emptyMap())
    }

    internal fun readBaselineIfSameDaemon(baselineFile: File, daemon: DaemonIdentity): Map<String, StaticFieldSnapshot>? {
        if (!baselineFile.isFile) return null
        return runCatching {
            val root = RewindJson.asObject(RewindJson.parse(baselineFile.readText()))
            val pid = RewindJson.asLong(root["daemonPid"], -1L)
            val startTime = RewindJson.asLong(root["daemonStartTimeMs"], -1L)
            if (pid == daemon.pid && startTime == daemon.startTimeMs) {
                deserializeSnapshots(RewindJson.asArray(root["snapshots"]))
            } else {
                null
            }
        }.getOrNull()
    }

    internal fun writeBaselineFile(
        baselineFile: File,
        daemon: DaemonIdentity,
        snapshots: Map<String, StaticFieldSnapshot>
    ) {
        baselineFile.parentFile.mkdirs()
        baselineFile.writeText(
            RewindJson.write(
                linkedMapOf(
                    "schemaVersion" to "rewind-warm-leak-baseline/v1",
                    "daemonPid" to daemon.pid,
                    "daemonStartTimeMs" to daemon.startTimeMs,
                    "snapshots" to serializeSnapshots(snapshots)
                )
            )
        )
    }

    internal fun writeReportFile(reportFile: File, report: WarmLeakReport) {
        reportFile.parentFile.mkdirs()
        reportFile.writeText(
            RewindJson.write(
                linkedMapOf(
                    "schemaVersion" to report.schemaVersion,
                    "daemonPid" to report.daemonPid,
                    "daemonStartTimeMs" to report.daemonStartTimeMs,
                    "sameDaemonPreviousFound" to report.sameDaemonPreviousFound,
                    "inspectedClassCount" to report.inspectedClassCount,
                    "inspectedFieldCount" to report.inspectedFieldCount,
                    "leakCount" to report.findings.size,
                    "findings" to report.findings.map { f ->
                        linkedMapOf(
                            "kind" to f.kind,
                            "className" to f.className,
                            "fieldName" to f.fieldName,
                            "fieldType" to f.fieldType,
                            "isFinal" to f.isFinal,
                            "previousFingerprint" to f.previousFingerprint,
                            "currentFingerprint" to f.currentFingerprint,
                            "previousSummary" to f.previousSummary,
                            "currentSummary" to f.currentSummary,
                            "detail" to f.detail,
                            "remediation" to f.remediation
                        )
                    }
                )
            )
        )
    }

    private fun sha256Text(text: String): String {
        val digest = MessageDigest.getInstance("SHA-256")
        val bytes = digest.digest(text.toByteArray(StandardCharsets.UTF_8))
        val hexChars = CharArray(bytes.size * 2)
        val digits = "0123456789abcdef"
        for (i in bytes.indices) {
            val v = bytes[i].toInt() and 0xFF
            hexChars[i * 2] = digits[v ushr 4]
            hexChars[i * 2 + 1] = digits[v and 0x0F]
        }
        return "sha256:" + String(hexChars)
    }
}

/**
 * BuildService that audits `buildSrc` / convention-plugin / buildscript static fields at build
 * completion against both the build-start snapshot and any previous build in the same Gradle daemon.
 */
abstract class RewindWarmLeakService :
    BuildService<RewindWarmLeakService.Params>,
    OperationCompletionListener,
    AutoCloseable {

    interface Params : BuildServiceParameters {
        val startSnapshotJson: Property<String>
        val rootDir: DirectoryProperty
        val reportFile: RegularFileProperty
        val baselineFile: RegularFileProperty
        val failOnViolation: Property<Boolean>
        val registryKey: Property<String>
    }

    override fun onFinish(event: FinishEvent) {}

    override fun close() {
        val rootDirFile = parameters.rootDir.asFile.get()
        val reportFileOut = parameters.reportFile.asFile.get()
        val baselineFileOut = parameters.baselineFile.asFile.get()
        val daemon = RewindWarmLeakAuditor.currentDaemonIdentity()
        val daemonKey = RewindWarmLeakAuditor.buildDaemonKey(daemon, rootDirFile)
        val regKey = parameters.registryKey.orNull?.takeIf { it.isNotBlank() } ?: daemonKey

        val candidateLoaders = RewindWarmLeakAuditor.getRegisteredClassLoaders(regKey)
        val classes = RewindWarmLeakAuditor.discoverLoadedClasses(candidateLoaders)
        val endSnapshot = RewindWarmLeakAuditor.snapshotClasses(classes)

        val startSnapshot = RewindWarmLeakAuditor.deserializeSnapshotsJson(parameters.startSnapshotJson.orNull)
        val prevDaemonEndSnapshot = RewindWarmLeakAuditor.getInMemoryBaseline(daemonKey)
            ?: RewindWarmLeakAuditor.readBaselineIfSameDaemon(baselineFileOut, daemon)

        val combinedByKey = LinkedHashMap<String, RewindWarmLeakAuditor.WarmLeakFinding>()
        if (prevDaemonEndSnapshot != null) {
            for (f in RewindWarmLeakAuditor.diffSnapshots(prevDaemonEndSnapshot, endSnapshot)) {
                combinedByKey["${f.className}#${f.fieldName}"] = f
            }
        }
        for (f in RewindWarmLeakAuditor.diffSnapshots(startSnapshot, endSnapshot)) {
            combinedByKey.putIfAbsent("${f.className}#${f.fieldName}", f)
        }
        val findings = combinedByKey.values.sortedWith(
            compareBy<RewindWarmLeakAuditor.WarmLeakFinding> { it.className }.thenBy { it.fieldName }
        )

        RewindWarmLeakAuditor.putInMemoryBaseline(daemonKey, endSnapshot)
        RewindWarmLeakAuditor.writeBaselineFile(baselineFileOut, daemon, endSnapshot)

        val report = RewindWarmLeakAuditor.WarmLeakReport(
            daemonPid = daemon.pid,
            daemonStartTimeMs = daemon.startTimeMs,
            sameDaemonPreviousFound = prevDaemonEndSnapshot != null,
            inspectedClassCount = classes.size,
            inspectedFieldCount = endSnapshot.size,
            findings = findings
        )
        RewindWarmLeakAuditor.writeReportFile(reportFileOut, report)

        if (parameters.failOnViolation.getOrElse(false) && findings.isNotEmpty()) {
            throw GradleException(
                "Rewind warm-daemon leak audit detected ${findings.size} mutated static field(s) " +
                    "in buildSrc/buildscript classloaders. Report: file://${reportFileOut.absolutePath}"
            )
        }
    }
}
