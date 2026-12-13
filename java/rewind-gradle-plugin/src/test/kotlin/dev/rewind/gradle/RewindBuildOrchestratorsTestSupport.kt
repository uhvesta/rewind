package dev.rewind.gradle

import org.gradle.testkit.runner.GradleRunner
import java.io.ByteArrayInputStream
import java.io.DataInputStream
import java.io.File
import java.nio.charset.StandardCharsets
import java.util.Locale
import java.util.jar.JarEntry
import java.util.jar.JarFile
import java.util.jar.JarOutputStream

internal object RewindBuildOrchestratorsTestSupport {

    fun buildPluginJar(target: File): File {
        val pluginClasspath = GradleRunner.create().withPluginClasspath().pluginClasspath
        JarOutputStream(target.outputStream()).use { jarOut ->
            val seen = HashSet<String>()
            if (seen.add("META-INF/MANIFEST.MF")) {
                jarOut.putNextEntry(JarEntry("META-INF/MANIFEST.MF"))
                jarOut.write("Manifest-Version: 1.0\n".toByteArray(StandardCharsets.UTF_8))
                jarOut.closeEntry()
            }

            fun copyDirectoryEntries(dir: File) {
                if (!dir.isDirectory) return
                dir.walkTopDown().filter { it.isFile }.forEach { file ->
                    val relPath = file.relativeTo(dir).invariantSeparatorsPath
                    if (relPath.equals("META-INF/MANIFEST.MF", ignoreCase = true)) {
                        return@forEach
                    }
                    if (seen.add(relPath)) {
                        jarOut.putNextEntry(JarEntry(relPath))
                        file.inputStream().use { it.copyTo(jarOut) }
                        jarOut.closeEntry()
                    }
                }
            }

            for (entry in pluginClasspath) {
                if (entry.isDirectory) {
                    copyDirectoryEntries(entry)
                } else if (entry.isFile && entry.name.endsWith(".jar")) {
                    JarFile(entry).use { srcJar ->
                        val entries = srcJar.entries()
                        while (entries.hasMoreElements()) {
                            val srcEntry = entries.nextElement()
                            val name = srcEntry.name
                            if (srcEntry.isDirectory) continue
                            val upper = name.uppercase(Locale.ROOT)
                            if (upper == "META-INF/MANIFEST.MF" ||
                                upper == "META-INF/INDEX.LIST" ||
                                upper == "MODULE-INFO.CLASS" ||
                                upper.endsWith("/MODULE-INFO.CLASS") ||
                                (upper.startsWith("META-INF/") && (
                                    upper.endsWith(".SF") ||
                                        upper.endsWith(".DSA") ||
                                        upper.endsWith(".RSA") ||
                                        upper.endsWith(".EC") ||
                                        upper.startsWith("META-INF/SIG-")
                                    ))
                            ) {
                                continue
                            }
                            if (seen.add(name)) {
                                jarOut.putNextEntry(JarEntry(name))
                                srcJar.getInputStream(srcEntry).use { it.copyTo(jarOut) }
                                jarOut.closeEntry()
                            }
                        }
                    }
                }
            }

            val descriptorPath = "META-INF/gradle-plugins/dev.rewind.jvm.properties"
            if (seen.add(descriptorPath)) {
                jarOut.putNextEntry(JarEntry(descriptorPath))
                val descriptorFile = File("build/pluginDescriptors/dev.rewind.jvm.properties")
                if (descriptorFile.isFile) {
                    descriptorFile.inputStream().use { it.copyTo(jarOut) }
                } else {
                    jarOut.write("implementation-class=dev.rewind.gradle.RewindPlugin\n".toByteArray(StandardCharsets.UTF_8))
                }
                jarOut.closeEntry()
            }
            if ("dev/rewind/gradle/RewindPlugin.class" !in seen) {
                copyDirectoryEntries(File("build/classes/kotlin/main"))
            }
        }
        return target
    }

    fun prepareInitAndPluginJar(tempDir: File): Pair<File, File> {
        val initScriptText = checkNotNull(
            javaClass.classLoader.getResource("rewind-init.gradle.kts")
        ) { "rewind-init.gradle.kts resource missing" }.readText()
        val initScriptFile = File(tempDir, "rewind-init.gradle.kts").apply {
            writeText(initScriptText)
        }
        val pluginJar = buildPluginJar(File(tempDir, "rewind-gradle-plugin.jar"))
        return initScriptFile to pluginJar
    }

    fun resolveJunitJarsFromClasspath(): List<File> {
        val files = LinkedHashSet<File>()
        val probeClasses = listOf(
            "org.junit.jupiter.api.Test",
            "org.junit.jupiter.engine.JupiterTestEngine",
            "org.junit.jupiter.params.ParameterizedTest",
            "org.junit.platform.commons.JUnitException",
            "org.junit.platform.engine.TestEngine",
            "org.junit.platform.launcher.Launcher",
            "org.opentest4j.AssertionFailedError",
            "org.apiguardian.api.API"
        )
        for (clsName in probeClasses) {
            runCatching {
                val cls = Class.forName(clsName)
                val loc = cls.protectionDomain?.codeSource?.location
                if (loc != null) {
                    val f = File(loc.toURI())
                    if (f.exists()) files.add(f.canonicalFile)
                }
            }
        }
        val cp = System.getProperty("java.class.path").orEmpty()
        for (entry in cp.split(File.pathSeparator)) {
            if (entry.isBlank()) continue
            val f = File(entry)
            if (!f.isFile || !f.name.endsWith(".jar")) continue
            if (f.name.startsWith("junit-") ||
                f.name.startsWith("opentest4j-") ||
                f.name.startsWith("apiguardian-api-")
            ) {
                files.add(f.canonicalFile)
            }
        }
        check(files.isNotEmpty()) { "Could not resolve local JUnit 5 jars from test classpath" }
        return files.sortedBy { it.name }
    }

    fun junitFilesKotlinDslLiteral(jars: List<File>): String {
        return jars.joinToString(", ") { jar ->
            val escaped = jar.absolutePath.replace("\\", "\\\\").replace("\"", "\\\"")
            "\"$escaped\""
        }
    }

    fun createStubJar(target: File): File {
        target.parentFile.mkdirs()
        JarOutputStream(target.outputStream()).use { jarOut ->
            jarOut.putNextEntry(JarEntry("META-INF/MANIFEST.MF"))
            jarOut.write("Manifest-Version: 1.0\n".toByteArray(StandardCharsets.UTF_8))
            jarOut.closeEntry()
        }
        return target
    }

    fun readClassfileMagicAndMajor(bytes: ByteArray): Pair<Int, Int> {
        DataInputStream(ByteArrayInputStream(bytes)).use { dis ->
            val magic = dis.readInt()
            dis.readUnsignedShort() // minor_version
            val major = dis.readUnsignedShort()
            return magic to major
        }
    }

    fun resolveForkedManifest(dir: File, requested: File): File {
        if (requested.isFile) return requested
        val prefix = requested.nameWithoutExtension + "-pid"
        return dir.listFiles { f ->
            f.isFile &&
                f.name.startsWith(prefix) &&
                f.name.endsWith(".json") &&
                f.name.removePrefix(prefix).removeSuffix(".json").toLongOrNull() != null
        }.orEmpty().sortedBy { it.name }.singleOrNull() ?: requested
    }
}
